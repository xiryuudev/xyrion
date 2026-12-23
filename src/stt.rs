//! Cloud speech-to-text: Google Gemini Transcribe 1 + Groq Whisper.
//!
//! Xyrion already records 16 kHz mono `f32` audio for local Whisper; this
//! module adds optional cloud STT on top of the same samples:
//!
//! * **Gemini Transcribe 1** (primary) — `POST {gemini_base_url}/v1beta/interactions`
//!   with the `x-goog-api-key` header and inline base64 WAV audio.
//! * **Groq Whisper** (backup) — `POST {groq_base_url}/audio/transcriptions`
//!   (OpenAI-compatible multipart form).
//!
//! Callers resolve API keys/base URLs from config/env first, build a
//! [`CloudSttConfig`], and call [`transcribe_cloud`]. Providers are tried in
//! [`cloud_plan`] order, the first success wins, and a [`CloudError`] records
//! every attempt. API keys are redacted from every stored error, so errors can
//! be logged or shown to the user safely.
//!
//! # Gemini request shape (verified against Google's docs)
//!
//! Sources checked while implementing:
//! * <https://ai.google.dev/gemini-api/docs/transcribe> (2026-12-19) — request
//!   examples (`input`, `generation_config.transcription_config.language_codes`,
//!   `custom_vocabulary`, `verbatim` default mode) and the raw REST response
//!   (`steps[0].content[0].text`; `output_text` in SDK responses).
//! * <https://ai.google.dev/api/interactions-api> (2026-12-19) — `Interaction`
//!   (`status`, `steps`, `errors`), `Step` (`model_output` with `content`),
//!   `TranscriptionConfig` and `AudioContent` (`{"type":"audio","data":...,
//!   "mime_type":"audio/wav"}`).
//! * <https://ai.google.dev/docs/file-input-methods> (2026-12-19) — inline
//!   `data` base64 inputs for the Interactions API.
//!
//! The request we send is:
//!
//! ```json
//! {
//!   "model": "gemini-transcribe-1",
//!   "input": [
//!     { "type": "audio", "data": "<base64 wav>", "mime_type": "audio/wav" }
//!   ],
//!   "generation_config": {
//!     "transcription_config": {
//!       "language_codes": ["id-ID"],
//!       "custom_vocabulary": ["Xyrion", "Ualmat"]
//!     }
//!   }
//! }
//! ```
//!
//! `mode` is intentionally omitted: `verbatim` is the default and is what the
//! assistant wants (exact spoken words, no filler removal). Gemini Transcribe 1
//! has no free-text prompt parameter, so [`CloudSttConfig::prompt`] is not sent
//! to Gemini; only `custom_vocabulary` (from [`CloudSttConfig::vocabulary`]) is.
//! The Groq Whisper backup does accept a prompt, so there the configured prompt
//! and vocabulary are combined (see the private `build_groq_prompt` helper).
//!
//! # Groq Whisper
//!
//! `POST {groq_base_url}/audio/transcriptions` with `Authorization: Bearer
//! <key>` and a hand-built `multipart/form-data` body (the crate's `reqwest`
//! build does not enable the `multipart` feature). Fields: `model` (default
//! [`DEFAULT_GROQ_MODEL`], `whisper-large-v3` for accuracy), `file`
//! (`audio.wav`, `audio/wav`), `response_format=json`, `temperature=0`, plus
//! optional `language` (`id`/`en`) and `prompt`. The JSON response
//! `{"text":"..."}` is trimmed and returned.

use base64::Engine as _;
use reqwest::blocking::Client;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

/// Default Gemini transcription model.
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-transcribe-1";
/// Default Gemini API base URL; `/v1beta/interactions` is appended.
pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// Default Groq Whisper model. `whisper-large-v3` is Groq's most accurate
/// Whisper endpoint, which matters more than latency for Xyrion's short,
/// jargon-heavy voice commands.
pub const DEFAULT_GROQ_MODEL: &str = "whisper-large-v3";
/// Default Groq OpenAI-compatible API base URL; `/audio/transcriptions` is appended.
pub const DEFAULT_GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";

/// Whole-request timeout: upload + inference + response (~30 s).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// TCP/TLS connect timeout (~10 s).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Gemini Transcribe 1 accepts at most 1,000 custom-vocabulary terms.
const MAX_GEMINI_VOCAB: usize = 1000;
/// Groq Whisper's `prompt` field is capped at ~900 characters.
const MAX_GROQ_PROMPT_CHARS: usize = 900;
/// Keep the vocabulary part of the Groq prompt bounded so a long prompt still
/// leaves room for it (the whole prompt is capped at [`MAX_GROQ_PROMPT_CHARS`]).
const MAX_GROQ_VOCAB_CHARS: usize = 600;
/// Maximum characters of provider response text included in an error string.
const MAX_ERROR_CHARS: usize = 600;

/// Resolved configuration for cloud speech-to-text.
///
/// The caller resolves API keys from config/environment before calling
/// [`transcribe_cloud`]; empty keys mean that provider is unavailable.
#[derive(Clone, Debug, Default)]
pub struct CloudSttConfig {
    /// `"auto"` | `"gemini"` | `"groq"` | `"local"` (other/empty behaves like local/none).
    pub provider: String,
    /// `"auto"` | `"id"` | `"en"` (may also arrive as BCP-47 like `"id-ID"`).
    pub language: String,
    /// Existing free-text STT prompt (e.g. "Halo, ini percakapan bahasa Indonesia dan Inggris.").
    pub prompt: String,
    /// Custom vocabulary terms for campus/jargon (e.g. `["Xyrion","Kealmatan","UAA009","G2-20"]`).
    pub vocabulary: Vec<String>,
    /// Resolved API keys (empty = unavailable; the caller resolves config/env before calling).
    pub gemini_key: String,
    /// Gemini transcription model; empty -> [`DEFAULT_GEMINI_MODEL`].
    pub gemini_model: String,
    /// Gemini API base URL; empty -> [`DEFAULT_GEMINI_BASE_URL`].
    pub gemini_base_url: String,
    /// Resolved Groq API key (empty = unavailable).
    pub groq_key: String,
    /// Groq Whisper model; empty -> [`DEFAULT_GROQ_MODEL`] (`whisper-large-v3`).
    pub groq_model: String,
    /// Groq OpenAI-compatible base URL; empty -> [`DEFAULT_GROQ_BASE_URL`].
    pub groq_base_url: String,
}

/// A successful cloud transcription.
#[derive(Clone, Debug)]
pub struct CloudTranscript {
    /// `"gemini"` or `"groq"`.
    pub provider: &'static str,
    /// Transcript text, trimmed.
    pub text: String,
}

/// Every cloud provider attempt failed (or none was configured).
///
/// `attempts` holds `(provider, human-readable error)` for each attempted
/// provider, in order. Errors are redacted before being stored here, so
/// `Display`/`Debug` never contain API keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudError {
    /// `(provider, human-readable error)` for each attempted provider, in order.
    pub attempts: Vec<(String, String)>,
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.attempts.is_empty() {
            return write!(f, "no cloud STT provider attempted");
        }
        write!(f, "cloud STT failed")?;
        for (index, (provider, message)) in self.attempts.iter().enumerate() {
            if index == 0 {
                write!(f, ": ")?;
            } else {
                write!(f, "; ")?;
            }
            write!(f, "{provider}: {message}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CloudError {}

/// Ordered cloud providers to try (v0.13).
///
/// * `"auto"` / empty -> Groq first when its key is present, then Gemini,
///   then local Whisper (handled by the caller). Groq is the fast path
///   (~0.4–0.6 s vs Gemini batch ~3 s in the v0.13 benchmark).
/// * explicit `"groq"` -> Groq first when its key is present, then Gemini
///   when available, then local.
/// * explicit `"gemini"` -> Gemini first when its key is present, then Groq
///   when available, then local.
/// * `"local"` or unknown -> `[]` (no cloud provider).
///
/// Provider names and keys are whitespace-trimmed; matching is ASCII
/// case-insensitive. A whitespace-only key counts as unavailable. An
/// explicit provider whose own key is missing falls through to the other
/// cloud provider (the configured fallback chain), never errors by itself.
pub fn cloud_plan(cfg: &CloudSttConfig) -> Vec<&'static str> {
    let has_gemini = !cfg.gemini_key.trim().is_empty();
    let has_groq = !cfg.groq_key.trim().is_empty();
    let provider = cfg.provider.trim().to_ascii_lowercase();
    let mut plan = Vec::with_capacity(2);
    match provider.as_str() {
        "auto" | "" => {
            if has_groq {
                plan.push("groq");
            }
            if has_gemini {
                plan.push("gemini");
            }
        }
        "groq" => {
            if has_groq {
                plan.push("groq");
            }
            if has_gemini {
                plan.push("gemini");
            }
        }
        "gemini" => {
            if has_gemini {
                plan.push("gemini");
            }
            if has_groq {
                plan.push("groq");
            }
        }
        _ => {}
    }
    plan
}

/// Encode 16 kHz mono `f32` samples as 16-bit PCM mono WAV bytes.
///
/// The RIFF header is correct (PCM format 1, 1 channel, 16,000 Hz, 16-bit
/// little-endian samples, block align 2, byte rate 32,000). Samples are
/// clamped/mapped as follows: `NaN` -> silence, `+inf`/values >= 1.0 ->
/// `i16::MAX`, `-inf`/values <= -1.0 -> `i16::MIN`, other values scaled by
/// 32768 and rounded. An empty slice produces a valid 44-byte WAV with zero
/// samples.
///
/// To cap absurd sizes safely, input is truncated to 8 hours at 16 kHz
/// (460,800,000 samples, matching Gemini Transcribe's per-request limit); that
/// also keeps the RIFF chunk/data length fields within `u32`.
pub fn wav_bytes_16k_mono(samples: &[f32]) -> Vec<u8> {
    let count = capped_sample_count(samples.len());
    let data_len = count * 2; // safe: capped_sample_count keeps this <= 921_600_000
    let riff_size = 36u32 + data_len as u32; // safe: 36 + 921_600_000 fits in u32
    let mut out = Vec::with_capacity(WAV_HEADER_LEN + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // audio format: PCM
    out.extend_from_slice(&WAV_CHANNELS.to_le_bytes());
    out.extend_from_slice(&WAV_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(
        &(WAV_SAMPLE_RATE * WAV_CHANNELS as u32 * (WAV_BITS as u32 / 8)).to_le_bytes(),
    );
    out.extend_from_slice(&(WAV_CHANNELS * (WAV_BITS / 8)).to_le_bytes());
    out.extend_from_slice(&WAV_BITS.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for &sample in &samples[..count] {
        out.extend_from_slice(&f32_to_i16(sample).to_le_bytes());
    }
    out
}

/// Try providers in [`cloud_plan`] order and return the first success.
///
/// If every provider fails (or none is configured), returns
/// [`CloudError`] with every attempt in order. Each HTTP request has a ~30 s
/// whole-request timeout and a ~10 s connect timeout. This function never
/// panics; transport, HTTP, JSON and empty-transcript failures all become
/// attempt errors. API keys are redacted from all stored errors.
pub fn transcribe_cloud(
    cfg: &CloudSttConfig,
    samples: &[f32],
) -> Result<CloudTranscript, CloudError> {
    let plan = cloud_plan(cfg);
    if plan.is_empty() {
        return Err(CloudError {
            attempts: Vec::new(),
        });
    }

    let raw_secrets = [
        cfg.gemini_key.as_str(),
        cfg.gemini_key.trim(),
        cfg.groq_key.as_str(),
        cfg.groq_key.trim(),
    ];
    let secrets: Vec<&str> = raw_secrets
        .into_iter()
        .filter(|secret| !secret.trim().is_empty())
        .collect();

    let wav = wav_bytes_16k_mono(samples);
    let vocabulary = normalize_vocabulary(&cfg.vocabulary);

    let client = match http_client() {
        Ok(client) => client,
        Err(message) => {
            let message = redact_secrets(&message, &secrets);
            let attempts = plan
                .iter()
                .map(|provider| ((*provider).to_string(), message.clone()))
                .collect();
            return Err(CloudError { attempts });
        }
    };

    let mut attempts: Vec<(String, String)> = Vec::with_capacity(plan.len());
    for provider in plan {
        let outcome = match provider {
            "gemini" => transcribe_with_gemini(client, cfg, &wav, &vocabulary),
            "groq" => transcribe_with_groq(client, cfg, &wav, &vocabulary),
            other => Err(format!("unknown provider `{other}`")),
        };
        match outcome {
            Ok(text) => {
                return Ok(CloudTranscript { provider, text });
            }
            Err(message) => {
                attempts.push((provider.to_string(), redact_secrets(&message, &secrets)));
            }
        }
    }
    Err(CloudError { attempts })
}

// ── WAV encoding ───────────────────────────────────────────────────────────

const WAV_SAMPLE_RATE: u32 = 16_000;
const WAV_CHANNELS: u16 = 1;
const WAV_BITS: u16 = 16;
/// 44-byte canonical RIFF/WAVE header for 16-bit PCM.
const WAV_HEADER_LEN: usize = 44;
/// 8 hours at 16 kHz = Gemini Transcribe's per-request audio limit and a safe
/// upper bound for the RIFF/u32 length fields (`36 + 2 * MAX_WAV_SAMPLES`).
const MAX_WAV_SAMPLES: usize = 8 * 60 * 60 * WAV_SAMPLE_RATE as usize;

fn capped_sample_count(length: usize) -> usize {
    length.min(MAX_WAV_SAMPLES)
}

fn f32_to_i16(sample: f32) -> i16 {
    // NaN -> silence; infinities and out-of-range values saturate.
    if sample.is_nan() {
        return 0;
    }
    if sample >= 1.0 {
        return i16::MAX;
    }
    if sample <= -1.0 {
        return i16::MIN;
    }
    (sample * 32768.0)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

// ── Language mapping ───────────────────────────────────────────────────────

/// Normalize a configured language hint into a BCP-47 tag for Gemini.
///
/// `auto`/empty (and `und`/`unknown`) -> `None` (automatic detection).
/// Indonesian (`id`, `id-ID`, `id_ID`) -> `id-ID`; English (`en`, `en-US`,
/// `en_us`, ...) -> `en-US` (or the explicit region, e.g. `en-GB`); other
/// tags are passed through with canonical casing (`jv-ID`, `cmn-Hans-CN`).
fn bcp47_language(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let lowered = raw.to_ascii_lowercase();
    if matches!(lowered.as_str(), "auto" | "und" | "unknown") {
        return None;
    }
    let parts: Vec<&str> = raw
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .collect();
    let language = parts.first()?.to_ascii_lowercase();
    if language.is_empty() {
        return None;
    }
    if language == "id" {
        return Some("id-ID".to_string());
    }
    if language == "en" {
        let region = parts
            .get(1)
            .filter(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_alphabetic()));
        return Some(match region {
            Some(region) => format!("en-{}", region.to_ascii_uppercase()),
            None => "en-US".to_string(),
        });
    }
    // Other language tags: canonicalize casing (language lower, 2-letter region
    // upper, 4-letter script title-case) and pass through as a hint.
    let mut out = Vec::with_capacity(parts.len());
    out.push(language);
    for (index, part) in parts.iter().enumerate().skip(1) {
        let alpha = part.chars().all(|c| c.is_ascii_alphabetic());
        if part.len() == 2 && alpha {
            out.push(part.to_ascii_uppercase());
        } else if index == 1 && part.len() == 4 && alpha {
            let mut script = part.to_ascii_lowercase();
            if let Some(first) = script.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            out.push(script);
        } else {
            out.push((*part).to_string());
        }
    }
    Some(out.join("-"))
}

/// Map the language hint to a Groq Whisper language code (ISO-639-1-ish).
///
/// `id`/`id-ID` -> `"id"`, `en`/`en-US` -> `"en"`, auto/empty -> `None` (omit
/// the `language` field so Whisper auto-detects). Other tags use their primary
/// subtag (`jv-ID` -> `"jv"`, `zh-CN` -> `"zh"`); `cmn-*` maps to `"zh"`.
fn groq_language(raw: &str) -> Option<String> {
    let tag = bcp47_language(raw)?;
    let primary = tag.split('-').next().unwrap_or("").to_ascii_lowercase();
    if primary.is_empty() {
        None
    } else if primary == "cmn" {
        Some("zh".to_string())
    } else {
        Some(primary)
    }
}

// ── Vocabulary and Groq prompt ─────────────────────────────────────────────

/// Trim terms, drop empties, dedupe case-insensitively (keeping the first
/// spelling) and cap at [`MAX_GEMINI_VOCAB`] terms.
fn normalize_vocabulary(raw: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for term in raw {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let key = term.to_lowercase();
        if seen.insert(key) {
            out.push(term.to_string());
            if out.len() >= MAX_GEMINI_VOCAB {
                break;
            }
        }
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Build `Istilah: term1, term2.` capped at [`MAX_GROQ_VOCAB_CHARS`] characters.
fn build_vocab_line(vocabulary: &[String]) -> Option<String> {
    const PREFIX: &str = "Istilah: ";
    // Leave room for the prefix and the trailing period.
    let budget = MAX_GROQ_VOCAB_CHARS.saturating_sub(PREFIX.chars().count() + 1);
    let mut terms = String::new();
    let mut used = 0usize;
    for term in vocabulary {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let term_len = term.chars().count();
        if terms.is_empty() {
            let cut = term_len.min(budget);
            if cut == 0 {
                break;
            }
            terms.push_str(&truncate_chars(term, cut));
            used += cut;
            if cut < term_len {
                break;
            }
        } else {
            let separator = 2; // ", "
            if used + separator + term_len > budget {
                break;
            }
            terms.push_str(", ");
            terms.push_str(term);
            used += separator + term_len;
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(format!("{PREFIX}{terms}."))
    }
}

/// Build the Groq Whisper `prompt`: the configured free-text prompt followed
/// by the vocabulary list (`Istilah: X, Y.`), capped at
/// [`MAX_GROQ_PROMPT_CHARS`] characters.
///
/// The vocabulary part is budgeted first (up to [`MAX_GROQ_VOCAB_CHARS`]) so a
/// long prompt cannot crowd out the jargon terms; the prompt is truncated at a
/// UTF-8 char boundary to fit. Returns `None` when both parts are empty.
fn build_groq_prompt(prompt: &str, vocabulary: &[String]) -> Option<String> {
    let prompt = prompt.trim();
    let vocab_line = build_vocab_line(vocabulary);
    match (prompt.is_empty(), vocab_line) {
        (true, None) => None,
        (false, None) => {
            let truncated = truncate_chars(prompt, MAX_GROQ_PROMPT_CHARS);
            let trimmed = truncated.trim_end();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        (true, Some(line)) => {
            let line = truncate_chars(&line, MAX_GROQ_PROMPT_CHARS);
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        (false, Some(line)) => {
            let line_len = line.chars().count();
            let remaining = MAX_GROQ_PROMPT_CHARS.saturating_sub(line_len + 1);
            if remaining == 0 {
                return Some(line);
            }
            let prompt_part = truncate_chars(prompt, remaining);
            let prompt_part = prompt_part.trim_end();
            if prompt_part.is_empty() {
                Some(line)
            } else {
                Some(format!("{prompt_part} {line}"))
            }
        }
    }
}

// ── Endpoints and requests ─────────────────────────────────────────────────

fn trimmed_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    let value = value.trim();
    if value.is_empty() {
        fallback
    } else {
        value
    }
}

/// True when the URL's path portion (after authority) ends with `tail`.
fn api_path_ends_with(base: &str, tail: &str) -> bool {
    let after_scheme = base.split_once("://").map(|(_, rest)| rest).unwrap_or(base);
    let Some((_, path)) = after_scheme.split_once('/') else {
        return false;
    };
    let normalized = format!("/{}", path.trim_end_matches('/'));
    let wanted = format!("/{}", tail.trim_matches('/'));
    normalized == wanted || normalized.ends_with(wanted.as_str())
}

/// `{gemini_base_url}/v1beta/interactions`, tolerating a base that already
/// includes `/v1beta`, `/v1` or the full `/interactions` endpoint.
fn gemini_url(cfg: &CloudSttConfig) -> String {
    let base = trimmed_or(&cfg.gemini_base_url, DEFAULT_GEMINI_BASE_URL);
    let base = base.trim_end_matches('/');
    if base.ends_with("/interactions") {
        base.to_string()
    } else if api_path_ends_with(base, "v1beta") || api_path_ends_with(base, "v1") {
        format!("{base}/interactions")
    } else {
        format!("{base}/v1beta/interactions")
    }
}

/// `{groq_base_url}/audio/transcriptions`, tolerating a base that already
/// includes the full endpoint.
fn groq_url(cfg: &CloudSttConfig) -> String {
    let base = trimmed_or(&cfg.groq_base_url, DEFAULT_GROQ_BASE_URL);
    let base = base.trim_end_matches('/');
    if base.ends_with("/audio/transcriptions") {
        base.to_string()
    } else {
        format!("{base}/audio/transcriptions")
    }
}

/// Build the Gemini Interactions request body.
///
/// Inline audio uses the verified `AudioContent` shape:
/// `{"type":"audio","data":"<base64>","mime_type":"audio/wav"}`. The
/// `.wav` bytes are standard base64 with padding. `language_codes` and
/// `custom_vocabulary` are omitted when unset; `mode` is omitted so verbatim
/// (the default) is used. There is no `prompt` field in this API.
fn build_gemini_request(cfg: &CloudSttConfig, wav: &[u8], vocabulary: &[String]) -> Value {
    let model = trimmed_or(&cfg.gemini_model, DEFAULT_GEMINI_MODEL);
    let audio = base64::engine::general_purpose::STANDARD.encode(wav);

    let mut transcription = Map::new();
    if let Some(language) = bcp47_language(&cfg.language) {
        transcription.insert("language_codes".to_string(), json!([language]));
    }
    if !vocabulary.is_empty() {
        let capped = &vocabulary[..vocabulary.len().min(MAX_GEMINI_VOCAB)];
        transcription.insert("custom_vocabulary".to_string(), json!(capped));
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(model));
    body.insert(
        "input".to_string(),
        json!([{
            "type": "audio",
            "data": audio,
            "mime_type": "audio/wav"
        }]),
    );
    if !transcription.is_empty() {
        let mut generation_config = Map::new();
        generation_config.insert(
            "transcription_config".to_string(),
            Value::Object(transcription),
        );
        body.insert(
            "generation_config".to_string(),
            Value::Object(generation_config),
        );
    }
    Value::Object(body)
}

/// Ordered multipart text fields for Groq's `/audio/transcriptions`.
fn groq_form_fields(cfg: &CloudSttConfig, vocabulary: &[String]) -> Vec<(&'static str, String)> {
    let model = trimmed_or(&cfg.groq_model, DEFAULT_GROQ_MODEL);
    let mut fields: Vec<(&'static str, String)> = vec![
        ("model", model.to_string()),
        ("response_format", "json".to_string()),
        ("temperature", "0".to_string()),
    ];
    if let Some(language) = groq_language(&cfg.language) {
        fields.push(("language", language));
    }
    if let Some(prompt) = build_groq_prompt(&cfg.prompt, vocabulary) {
        fields.push(("prompt", prompt));
    }
    fields
}

/// Hand-built `multipart/form-data` body (reqwest's `multipart` feature is not
/// enabled in this crate). `boundary` is a random per-request token; text
/// fields come first and the WAV file is the last part as `file`/`audio.wav`.
fn build_groq_multipart(boundary: &str, fields: &[(&'static str, String)], wav: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 512 + fields.len() * 128);
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

// ── HTTP transport ─────────────────────────────────────────────────────────

/// Shared blocking client (built lazily once) with the module's timeouts.
fn http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    let cached = CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))
    });
    match cached {
        Ok(client) => Ok(client),
        Err(message) => Err(message.clone()),
    }
}

fn transcribe_with_gemini(
    client: &Client,
    cfg: &CloudSttConfig,
    wav: &[u8],
    vocabulary: &[String],
) -> Result<String, String> {
    let url = gemini_url(cfg);
    let api_key = cfg.gemini_key.trim();
    let body = build_gemini_request(cfg, wav, vocabulary);
    let payload =
        serde_json::to_vec(&body).map_err(|e| format!("failed to encode request JSON: {e}"))?;
    let response = client
        .post(&url)
        .header("x-goog-api-key", api_key)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload)
        .send()
        .map_err(|e| format!("request to {url} failed: {e}"))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|e| format!("failed to read response body (HTTP {status}): {e}"))?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    parse_gemini_response(&text)
}

fn transcribe_with_groq(
    client: &Client,
    cfg: &CloudSttConfig,
    wav: &[u8],
    vocabulary: &[String],
) -> Result<String, String> {
    let url = groq_url(cfg);
    let api_key = cfg.groq_key.trim();
    let boundary = format!("xyrion-stt-{}", uuid::Uuid::new_v4().simple());
    let fields = groq_form_fields(cfg, vocabulary);
    let body = build_groq_multipart(&boundary, &fields, wav);
    let response = client
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .map_err(|e| format!("request to {url} failed: {e}"))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|e| format!("failed to read response body (HTTP {status}): {e}"))?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    parse_groq_response(&text)
}

// ── Error and response parsing ─────────────────────────────────────────────

/// Collapse control characters/whitespace and cap at `max_chars` (with `...`
/// appended when truncated) so errors stay single-line and bounded.
fn snippet(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn error_message_from(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        }
        Value::Object(map) => {
            let message = map
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let status = map
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let code = map.get("code").and_then(|code| match code {
                Value::String(text) => {
                    let text = text.trim();
                    if text.is_empty() {
                        None
                    } else {
                        Some(text.to_string())
                    }
                }
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
            match (message, status, code) {
                (Some(message), Some(status), _) => Some(format!("{status}: {message}")),
                (Some(message), None, _) => Some(message.to_string()),
                (None, Some(status), _) => Some(status.to_string()),
                (None, None, Some(code)) => Some(code),
                (None, None, None) => None,
            }
        }
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Extract a human-readable message from Google/OpenAI/Groq error JSON
/// (`{"error":{"message":...}}`, `{"error":"..."}`, `{"errors":[...]}`).
fn extract_error_message(value: &Value) -> Option<String> {
    if let Some(error) = value.get("error") {
        if let Some(message) = error_message_from(error) {
            return Some(message);
        }
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        let parts: Vec<String> = errors.iter().filter_map(error_message_from).collect();
        if !parts.is_empty() {
            return Some(parts.join("; "));
        }
    }
    None
}

fn has_error_field(value: &Value) -> bool {
    value.get("error").map(|e| !e.is_null()).unwrap_or(false)
}

/// `HTTP <status>: <provider message or truncated body>`.
fn http_error(status: reqwest::StatusCode, body: &str) -> String {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        extract_error_message(&value)
            .or_else(|| {
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                value
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    });
    match message {
        Some(message) if !message.trim().is_empty() => {
            format!("HTTP {status}: {}", snippet(&message, MAX_ERROR_CHARS))
        }
        _ => {
            let raw = snippet(body, MAX_ERROR_CHARS);
            if raw.is_empty() {
                format!("HTTP {status} (empty response body)")
            } else {
                format!("HTTP {status}: {raw}")
            }
        }
    }
}

/// Replace every secret occurrence with `[redacted]`, longest secrets first so
/// a shorter secret cannot leave fragments of a longer one behind.
fn redact_secrets(message: &str, secrets: &[&str]) -> String {
    let mut list: Vec<&str> = secrets
        .iter()
        .map(|secret| secret.trim())
        .filter(|secret| !secret.is_empty())
        .collect();
    list.sort_by(|a, b| b.len().cmp(&a.len()));
    list.dedup();
    let mut out = message.to_string();
    for secret in list {
        if out.contains(secret) {
            out = out.replace(secret, "[redacted]");
        }
    }
    out
}

/// Collect text from a step/output `content` value: an array/object of
/// `{"type":"text","text":"..."}` items (or bare strings). Non-text content
/// types are skipped.
fn collect_content_texts(content: Option<&Value>, out: &mut Vec<String>) {
    match content {
        Some(Value::String(text)) => {
            let text = text.trim();
            if !text.is_empty() {
                out.push(text.to_string());
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::String(text) => {
                        let text = text.trim();
                        if !text.is_empty() {
                            out.push(text.to_string());
                        }
                    }
                    Value::Object(map) => {
                        let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                        let is_text = kind.is_empty()
                            || kind.eq_ignore_ascii_case("text")
                            || kind.eq_ignore_ascii_case("output_text");
                        if !is_text {
                            continue;
                        }
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            let text = text.trim();
                            if !text.is_empty() {
                                out.push(text.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Value::Object(map)) => {
            let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
            let is_text = kind.is_empty()
                || kind.eq_ignore_ascii_case("text")
                || kind.eq_ignore_ascii_case("output_text");
            if is_text {
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    let text = text.trim();
                    if !text.is_empty() {
                        out.push(text.to_string());
                    }
                } else if let Some(inner) = map.get("content") {
                    collect_content_texts(Some(inner), out);
                }
            }
        }
        _ => {}
    }
}

/// Extract transcript text from a Gemini Interaction object (tolerantly):
///
/// 1. top-level `output_text`;
/// 2. raw REST `steps[].content[].text` (the verified raw response shape);
/// 3. `outputs[].content[].text` or `outputs[].text` (alternate shape);
/// 4. legacy `candidates[].content.parts[].text`.
///
/// Blank values are ignored so a later strategy can still supply the text.
/// A wrapped `{"interaction": {...}}` response is unwrapped automatically.
fn gemini_text_from_node(node: &Value) -> Option<String> {
    if let Some(text) = node.get("output_text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return Some(text.to_string());
        }
    }

    let mut collected: Vec<String> = Vec::new();
    if let Some(steps) = node.get("steps").and_then(Value::as_array) {
        for step in steps {
            collect_content_texts(step.get("content"), &mut collected);
        }
    }
    if !collected.is_empty() {
        return Some(collected.join("\n"));
    }

    let mut collected: Vec<String> = Vec::new();
    if let Some(outputs) = node.get("outputs").and_then(Value::as_array) {
        for output in outputs {
            let before = collected.len();
            if let Some(text) = output.get("text").and_then(Value::as_str) {
                let text = text.trim();
                if !text.is_empty() {
                    collected.push(text.to_string());
                }
            }
            if collected.len() == before {
                collect_content_texts(output.get("content"), &mut collected);
            }
        }
    }
    if !collected.is_empty() {
        return Some(collected.join("\n"));
    }

    let mut parts: Vec<String> = Vec::new();
    if let Some(candidates) = node.get("candidates").and_then(Value::as_array) {
        for candidate in candidates {
            let Some(candidate_parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for part in candidate_parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }
    if !parts.is_empty() {
        return Some(parts.join(""));
    }

    None
}

/// Parse a Gemini Interactions response body. Errors on API error JSON,
/// failed/cancelled interactions and empty transcripts.
fn parse_gemini_response(body: &str) -> Result<String, String> {
    let root: Value = serde_json::from_str(body).map_err(|e| {
        format!(
            "invalid JSON response: {e}; body: {}",
            snippet(body, MAX_ERROR_CHARS)
        )
    })?;
    let node = root
        .get("interaction")
        .filter(|value| value.is_object())
        .unwrap_or(&root);

    if has_error_field(node) {
        let message =
            extract_error_message(node).unwrap_or_else(|| "unknown API error".to_string());
        return Err(format!("API error: {}", snippet(&message, MAX_ERROR_CHARS)));
    }

    let status = node
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let status_lower = status.to_ascii_lowercase();
    if matches!(
        status_lower.as_str(),
        "failed" | "cancelled" | "requires_action"
    ) {
        let detail =
            extract_error_message(node).unwrap_or_else(|| "no details provided".to_string());
        return Err(format!(
            "interaction {status_lower}: {}",
            snippet(&detail, MAX_ERROR_CHARS)
        ));
    }

    if let Some(text) = gemini_text_from_node(node) {
        let text = text.trim();
        if !text.is_empty() {
            return Ok(text.to_string());
        }
    }

    if let Some(message) = extract_error_message(node) {
        return Err(format!("API error: {}", snippet(&message, MAX_ERROR_CHARS)));
    }
    if !status.is_empty() && status_lower != "completed" {
        return Err(format!(
            "interaction status `{status}` returned no transcript"
        ));
    }
    Err("empty transcript in Gemini response".to_string())
}

/// Parse a Groq `/audio/transcriptions` response body (`{"text":"..."}`).
fn parse_groq_response(body: &str) -> Result<String, String> {
    let root: Value = serde_json::from_str(body).map_err(|e| {
        format!(
            "invalid JSON response: {e}; body: {}",
            snippet(body, MAX_ERROR_CHARS)
        )
    })?;
    let has_errors_field = root
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| !errors.is_empty())
        .unwrap_or(false);
    if has_error_field(&root) || has_errors_field {
        let message =
            extract_error_message(&root).unwrap_or_else(|| "unknown API error".to_string());
        return Err(format!("API error: {}", snippet(&message, MAX_ERROR_CHARS)));
    }
    let Some(text) = root.get("text").and_then(Value::as_str) else {
        return Err(format!(
            "response has no `text` field: {}",
            snippet(body, MAX_ERROR_CHARS)
        ));
    };
    let text = text.trim();
    if text.is_empty() {
        return Err("empty transcript in Groq response".to_string());
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    const GEMINI_KEY: &str = "gm-test-secret-key-123";
    const GROQ_KEY: &str = "gsk-test-secret-key-456";
    const GEMINI_AUTH: &str = "gm-test-secret-key-123";
    const GROQ_AUTH: &str = "Bearer gsk-test-secret-key-456";

    fn base_cfg(port: u16) -> CloudSttConfig {
        CloudSttConfig {
            // v0.13: explicit gemini keeps the legacy mock tests' expected
            // request order; fallback to Groq still applies via cloud_plan.
            provider: "gemini".into(),
            language: "id".into(),
            prompt: "Halo, ini percakapan bahasa Indonesia dan Inggris.".into(),
            vocabulary: vec![
                "Xyrion".into(),
                "Kealmatan".into(),
                "UAA009".into(),
                "G2-20".into(),
            ],
            gemini_key: GEMINI_KEY.into(),
            gemini_model: String::new(),
            gemini_base_url: format!("http://127.0.0.1:{port}"),
            groq_key: GROQ_KEY.into(),
            groq_model: String::new(),
            groq_base_url: format!("http://127.0.0.1:{port}/openai/v1"),
        }
    }

    // ── tiny mock HTTP server (127.0.0.1:0, captures full requests) ─────────

    #[derive(Clone, Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("request body harus JSON valid")
        }

        fn body_text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    #[derive(Clone, Debug)]
    struct MockReply {
        status: u16,
        content_type: &'static str,
        body: String,
    }

    impl MockReply {
        fn json(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                content_type: "application/json",
                body: body.into(),
            }
        }

        fn status_json(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                content_type: "application/json",
                body: body.into(),
            }
        }
    }

    struct MockServer {
        port: u16,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&CapturedRequest, usize) -> MockReply + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let port = listener.local_addr().expect("local_addr").port();
            listener.set_nonblocking(true).ok();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_worker = stop.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_worker = requests.clone();
            let handler: Arc<dyn Fn(&CapturedRequest, usize) -> MockReply + Send + Sync> =
                Arc::new(handler);
            let handle = thread::spawn(move || {
                while !stop_worker.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let handler = handler.clone();
                            let requests = requests_worker.clone();
                            thread::spawn(move || handle_http(stream, handler, requests));
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn base_url(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.requests.lock().expect("requests lock").clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || haystack.len() < needle.len() {
            return None;
        }
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn handle_http(
        mut stream: TcpStream,
        handler: Arc<dyn Fn(&CapturedRequest, usize) -> MockReply + Send + Sync>,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 8192];
        let mut header_end: Option<usize> = None;
        while header_end.is_none() {
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    header_end = find_subslice(&buf, b"\r\n\r\n").map(|pos| pos + 4);
                }
                Err(_) => return,
            }
        }
        let header_end = header_end.unwrap_or(0);
        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut request_parts = request_line.split_whitespace();
        let method = request_parts.next().unwrap_or("").to_string();
        let path = request_parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let content_len = headers
            .iter()
            .find(|(key, _)| key == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let end = (header_end + content_len).min(buf.len());
        let request = CapturedRequest {
            method,
            path,
            headers,
            body: buf[header_end..end].to_vec(),
        };
        let index = {
            let mut guard = requests.lock().expect("requests lock");
            let index = guard.len();
            guard.push(request.clone());
            index
        };
        let reply = handler(&request, index);
        let reason = match reply.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            413 => "Payload Too Large",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            _ => "OK",
        };
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.status,
            reason,
            reply.content_type,
            reply.body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(reply.body.as_bytes());
        let _ = stream.flush();
    }

    // ── multipart parsing helpers ──────────────────────────────────────────

    #[derive(Debug)]
    struct FormPart {
        name: String,
        filename: Option<String>,
        content_type: Option<String>,
        data: Vec<u8>,
    }

    fn parse_multipart(content_type: &str, body: &[u8]) -> (String, Vec<FormPart>) {
        let boundary = content_type
            .split(';')
            .find_map(|part| part.trim().strip_prefix("boundary="))
            .expect("content-type harus punya boundary")
            .trim_matches('"')
            .to_string();
        let delimiter = format!("--{boundary}");
        let mut parts = Vec::new();
        let mut cursor = 0usize;
        while let Some(found) = find_subslice(&body[cursor..], delimiter.as_bytes()) {
            let after = cursor + found + delimiter.len();
            if body[after..].starts_with(b"--") {
                break;
            }
            let mut part_start = after;
            if body[part_start..].starts_with(b"\r\n") {
                part_start += 2;
            }
            let header_end = find_subslice(&body[part_start..], b"\r\n\r\n")
                .expect("part header end")
                + part_start;
            let header_text = String::from_utf8_lossy(&body[part_start..header_end]).into_owned();
            let data_start = header_end + 4;
            let next = find_subslice(&body[data_start..], delimiter.as_bytes())
                .expect("next boundary")
                + data_start;
            let data_end = if next >= 2 && &body[next - 2..next] == b"\r\n" {
                next - 2
            } else {
                next
            };
            let mut name = String::new();
            let mut filename = None;
            let mut part_content_type = None;
            for line in header_text.split("\r\n") {
                if let Some(rest) = line.strip_prefix("Content-Disposition:") {
                    for piece in rest.split(';') {
                        let piece = piece.trim();
                        if let Some(value) = piece.strip_prefix("name=") {
                            name = value.trim_matches('"').to_string();
                        } else if let Some(value) = piece.strip_prefix("filename=") {
                            filename = Some(value.trim_matches('"').to_string());
                        }
                    }
                } else if let Some(value) = line.strip_prefix("Content-Type:") {
                    part_content_type = Some(value.trim().to_string());
                }
            }
            parts.push(FormPart {
                name,
                filename,
                content_type: part_content_type,
                data: body[data_start..data_end].to_vec(),
            });
            cursor = next;
        }
        (boundary, parts)
    }

    fn multipart_parts(req: &CapturedRequest) -> Vec<FormPart> {
        let content_type = req.header("content-type").expect("content-type multipart");
        let (_, parts) = parse_multipart(content_type, &req.body);
        parts
    }

    fn part<'a>(parts: &'a [FormPart], name: &str) -> &'a FormPart {
        parts
            .iter()
            .find(|part| part.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "part `{name}` tidak ditemukan; part yang ada: {:?}",
                    parts
                        .iter()
                        .map(|part| part.name.as_str())
                        .collect::<Vec<_>>()
                )
            })
    }

    fn part_text(parts: &[FormPart], name: &str) -> String {
        String::from_utf8(part(parts, name).data.clone()).expect("part harus UTF-8")
    }

    // ── WAV encoding tests ─────────────────────────────────────────────────

    #[test]
    fn wav_header_and_pcm_roundtrip() {
        let samples: [f32; 10] = [
            0.0,
            0.5,
            -0.5,
            1.0,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            2.0,
            -2.0,
        ];
        let wav = wav_bytes_16k_mono(&samples);
        assert_eq!(wav.len(), 44 + samples.len() * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(wav[4..8].try_into().unwrap()),
            (36 + samples.len() * 2) as u32
        );
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()),
            (samples.len() * 2) as u32
        );

        let pcm: Vec<i16> = wav[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(
            pcm,
            vec![0, 16384, -16384, 32767, -32768, 0, 32767, -32768, 32767, -32768]
        );

        // Independent check: hound parses our header and yields the same PCM.
        let mut reader =
            hound::WavReader::new(std::io::Cursor::new(wav.as_slice())).expect("hound reader");
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(spec.sample_format, hound::SampleFormat::Int);
        let decoded: Vec<i16> = reader
            .samples::<i16>()
            .map(|sample| sample.expect("sample"))
            .collect();
        assert_eq!(decoded, pcm);
    }

    #[test]
    fn wav_float_roundtrip_within_tolerance() {
        let source = [0.0f32, 0.5, -0.5, 0.25, -0.75, 0.123, -0.999];
        let wav = wav_bytes_16k_mono(&source);
        let decoded: Vec<f32> = wav[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0)
            .collect();
        assert_eq!(decoded.len(), source.len());
        for (original, roundtrip) in source.iter().zip(decoded.iter()) {
            assert!(
                (original - roundtrip).abs() < 1e-4,
                "original={original} roundtrip={roundtrip}"
            );
        }
    }

    #[test]
    fn wav_empty_slice_has_valid_header() {
        let wav = wav_bytes_16k_mono(&[]);
        assert_eq!(wav.len(), 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
    }

    #[test]
    fn wav_caps_absurd_lengths_without_overflow() {
        assert_eq!(MAX_WAV_SAMPLES, 8 * 60 * 60 * 16_000);
        assert_eq!(capped_sample_count(0), 0);
        assert_eq!(capped_sample_count(MAX_WAV_SAMPLES), MAX_WAV_SAMPLES);
        assert_eq!(capped_sample_count(MAX_WAV_SAMPLES + 1), MAX_WAV_SAMPLES);
        assert_eq!(capped_sample_count(usize::MAX), MAX_WAV_SAMPLES);
        // Header lengths stay within u32 even at the cap.
        assert!(36 + MAX_WAV_SAMPLES * 2 <= u32::MAX as usize);
        assert!(MAX_WAV_SAMPLES * 2 <= u32::MAX as usize);
    }

    // ── plan / config tests ────────────────────────────────────────────────

    #[test]
    fn cloud_plan_auto_orders_groq_then_gemini() {
        let mut cfg = CloudSttConfig {
            provider: "auto".into(),
            gemini_key: "gemini-key".into(),
            groq_key: "groq-key".into(),
            ..Default::default()
        };
        assert_eq!(cloud_plan(&cfg), vec!["groq", "gemini"]);

        cfg.groq_key = "   ".into();
        assert_eq!(cloud_plan(&cfg), vec!["gemini"]);

        cfg.groq_key = "groq-key".into();
        cfg.gemini_key = String::new();
        assert_eq!(cloud_plan(&cfg), vec!["groq"]);

        cfg.gemini_key = " \t ".into();
        assert_eq!(cloud_plan(&cfg), vec!["groq"]);

        cfg.groq_key = "  ".into();
        assert!(cloud_plan(&cfg).is_empty());
    }

    #[test]
    fn cloud_plan_explicit_disabled_and_whitespace() {
        let base = CloudSttConfig {
            provider: "auto".into(),
            gemini_key: "gemini-key".into(),
            groq_key: "groq-key".into(),
            ..Default::default()
        };
        for (provider, expected) in [
            ("gemini", vec!["gemini", "groq"]),
            ("groq", vec!["groq", "gemini"]),
            ("  Groq  ", vec!["groq", "gemini"]),
            ("AUTO", vec!["groq", "gemini"]),
            (" Auto ", vec!["groq", "gemini"]),
            ("", vec!["groq", "gemini"]),
            ("local", vec![]),
            (" LOCAL ", vec![]),
            ("   ", vec!["groq", "gemini"]),
            ("azure", vec![]),
        ] {
            let mut cfg = base.clone();
            cfg.provider = provider.into();
            assert_eq!(cloud_plan(&cfg), expected, "provider={provider:?}");
        }

        // Explicit provider whose own key is missing falls through to the
        // other cloud provider (fallback chain), never hard-errors.
        let mut cfg = base.clone();
        cfg.provider = "gemini".into();
        cfg.gemini_key = String::new();
        assert_eq!(cloud_plan(&cfg), vec!["groq"], "gemini tanpa key -> groq");

        let mut cfg = base.clone();
        cfg.provider = "groq".into();
        cfg.groq_key = "  ".into();
        assert_eq!(cloud_plan(&cfg), vec!["gemini"], "groq tanpa key -> gemini");

        // Default config: no keys -> no cloud provider.
        assert!(cloud_plan(&CloudSttConfig::default()).is_empty());
    }

    #[test]
    fn language_mapping_for_gemini_and_groq() {
        for (raw, expected) in [
            ("auto", None),
            ("", None),
            ("   ", None),
            ("AUTO", None),
            ("und", None),
            ("id", Some("id-ID")),
            ("ID", Some("id-ID")),
            ("id-ID", Some("id-ID")),
            ("id_ID", Some("id-ID")),
            ("en", Some("en-US")),
            ("en-US", Some("en-US")),
            ("en_us", Some("en-US")),
            ("en-GB", Some("en-GB")),
            ("jv-ID", Some("jv-ID")),
            ("cmn-Hans-CN", Some("cmn-Hans-CN")),
        ] {
            assert_eq!(
                bcp47_language(raw).as_deref(),
                expected,
                "bcp47_language({raw:?})"
            );
        }
        for (raw, expected) in [
            ("auto", None),
            ("", None),
            ("id", Some("id")),
            ("id-ID", Some("id")),
            ("en", Some("en")),
            ("en-US", Some("en")),
            ("en-GB", Some("en")),
            ("jv-ID", Some("jv")),
            ("cmn-Hans-CN", Some("zh")),
        ] {
            assert_eq!(
                groq_language(raw).as_deref(),
                expected,
                "groq_language({raw:?})"
            );
        }
    }

    // ── vocabulary / prompt tests ──────────────────────────────────────────

    #[test]
    fn normalize_vocabulary_trims_dedupes_and_caps() {
        let raw: Vec<String> = [
            " Xyrion ",
            "",
            "   ",
            "xyrion",
            "Kealmatan",
            "UAA009",
            "Kealmatan ",
            "G2-20",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            normalize_vocabulary(&raw),
            vec!["Xyrion", "Kealmatan", "UAA009", "G2-20"]
        );

        // Unicode case-insensitive dedupe keeps the first spelling.
        assert_eq!(
            normalize_vocabulary(&["Éclair".into(), "éclair".into()]),
            vec!["Éclair"]
        );

        let many: Vec<String> = (0..1005).map(|i| format!("term-{i:04}")).collect();
        let capped = normalize_vocabulary(&many);
        assert_eq!(capped.len(), MAX_GEMINI_VOCAB);
        assert_eq!(capped[0], "term-0000");
        assert_eq!(capped[MAX_GEMINI_VOCAB - 1], "term-0999");
    }

    #[test]
    fn groq_prompt_combines_prompt_and_vocabulary() {
        let vocab = vec![
            "Xyrion".to_string(),
            "Kealmatan".to_string(),
            "UAA009".to_string(),
            "G2-20".to_string(),
        ];
        assert_eq!(
            build_groq_prompt(
                "Halo, ini percakapan bahasa Indonesia dan Inggris.",
                &vocab
            )
            .as_deref(),
            Some(
                "Halo, ini percakapan bahasa Indonesia dan Inggris. Istilah: Xyrion, Kealmatan, UAA009, G2-20."
            )
        );
        assert_eq!(
            build_groq_prompt("   ", &vocab).as_deref(),
            Some("Istilah: Xyrion, Kealmatan, UAA009, G2-20.")
        );
        assert_eq!(build_groq_prompt("  halo  ", &[]).as_deref(), Some("halo"));
        assert_eq!(build_groq_prompt("", &[]), None);
        assert_eq!(build_groq_prompt("   ", &["  ".into()]), None);
        // The helper assumes already-normalized vocabulary; dedupe happens in
        // normalize_vocabulary (exercised end-to-end by the mock tests).
        let normalized = normalize_vocabulary(&[" Xyrion ".into(), "xyrion".into()]);
        assert_eq!(
            build_groq_prompt("Halo", &normalized).as_deref(),
            Some("Halo Istilah: Xyrion.")
        );
    }

    #[test]
    fn groq_prompt_stays_within_limits() {
        // Long prompt: vocabulary is preserved, prompt is truncated to fit 900 chars.
        let long_prompt = "a".repeat(2000);
        let vocab = vec!["Xyrion".to_string(), "Kealmatan".to_string()];
        let prompt = build_groq_prompt(&long_prompt, &vocab).expect("prompt");
        assert_eq!(prompt.chars().count(), MAX_GROQ_PROMPT_CHARS);
        assert!(prompt.starts_with("aaa"));
        assert!(prompt.ends_with(" Istilah: Xyrion, Kealmatan."));
        assert!(!prompt.contains('b'));

        // Huge vocabulary is capped so the combined prompt stays <= 900 chars.
        let huge: Vec<String> = (0..1000).map(|i| format!("kata{i:04}")).collect();
        let prompt = build_groq_prompt("Halo", &huge).expect("prompt");
        assert!(prompt.chars().count() <= MAX_GROQ_PROMPT_CHARS);
        assert!(prompt.starts_with("Halo Istilah: kata0000, "));
        assert!(prompt.ends_with('.'));
        assert!(prompt.contains("kata0001"));
        assert!(!prompt.contains("kata0999"));

        // Very long single term / multibyte terms truncate at a char boundary.
        let multibyte = vec!["é".repeat(700), "ü".repeat(100)];
        let prompt = build_groq_prompt(&"x".repeat(1000), &multibyte).expect("prompt");
        assert!(prompt.chars().count() <= MAX_GROQ_PROMPT_CHARS);
        assert!(prompt.contains('é'));
        assert!(prompt.is_char_boundary(prompt.len()));

        // Prompt-only limit.
        let prompt = build_groq_prompt(&"z".repeat(5000), &[]).expect("prompt");
        assert_eq!(prompt.chars().count(), MAX_GROQ_PROMPT_CHARS);
        assert!(prompt.ends_with('z'));
    }

    // ── request builder / endpoint tests ───────────────────────────────────

    #[test]
    fn endpoint_builders_use_defaults_and_tolerate_suffixes() {
        let mut cfg = CloudSttConfig::default();
        assert_eq!(
            gemini_url(&cfg),
            "https://generativelanguage.googleapis.com/v1beta/interactions"
        );
        assert_eq!(
            groq_url(&cfg),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );

        cfg.gemini_base_url = "http://127.0.0.1:9999/".into();
        assert_eq!(
            gemini_url(&cfg),
            "http://127.0.0.1:9999/v1beta/interactions"
        );
        cfg.gemini_base_url = "http://127.0.0.1:9999/v1beta/".into();
        assert_eq!(
            gemini_url(&cfg),
            "http://127.0.0.1:9999/v1beta/interactions"
        );
        cfg.gemini_base_url = "http://127.0.0.1:9999/v1beta/interactions".into();
        assert_eq!(
            gemini_url(&cfg),
            "http://127.0.0.1:9999/v1beta/interactions"
        );
        cfg.gemini_base_url = "http://127.0.0.1:9999/v1/".into();
        assert_eq!(gemini_url(&cfg), "http://127.0.0.1:9999/v1/interactions");

        cfg.groq_base_url = "http://127.0.0.1:9999/openai/v1/".into();
        assert_eq!(
            groq_url(&cfg),
            "http://127.0.0.1:9999/openai/v1/audio/transcriptions"
        );
        cfg.groq_base_url = "http://127.0.0.1:9999/openai/v1/audio/transcriptions".into();
        assert_eq!(
            groq_url(&cfg),
            "http://127.0.0.1:9999/openai/v1/audio/transcriptions"
        );
    }

    #[test]
    fn gemini_request_shape_defaults_language_and_vocabulary() {
        let wav = wav_bytes_16k_mono(&[0.0, 0.5, -0.5]);
        let mut cfg = CloudSttConfig::default();

        // auto + no vocabulary: no generation_config, no mode; audio inline.
        cfg.language = "auto".into();
        let body = build_gemini_request(&cfg, &wav, &[]);
        assert_eq!(body["model"], "gemini-transcribe-1");
        assert_eq!(
            body["input"][0],
            json!({
                "type": "audio",
                "data": base64::engine::general_purpose::STANDARD.encode(&wav),
                "mime_type": "audio/wav"
            })
        );
        assert!(body.get("generation_config").is_none());
        assert!(body.get("prompt").is_none());
        assert!(body.get("mode").is_none());

        // id + deduped vocabulary -> language_codes + custom_vocabulary, mode omitted.
        let vocab = normalize_vocabulary(&[
            " Xyrion ".into(),
            "xyrion".into(),
            "Ualmat".into(),
            "".into(),
        ]);
        cfg.language = "id-ID".into();
        let body = build_gemini_request(&cfg, &wav, &vocab);
        let tc = &body["generation_config"]["transcription_config"];
        assert_eq!(tc["language_codes"], json!(["id-ID"]));
        assert_eq!(tc["custom_vocabulary"], json!(["Xyrion", "Ualmat"]));
        assert!(
            tc.get("mode").is_none(),
            "verbatim default: mode must be omitted"
        );
        assert!(body.get("prompt").is_none());

        // en -> en-US, no vocabulary key when empty.
        cfg.language = "en".into();
        let body = build_gemini_request(&cfg, &wav, &[]);
        let tc = &body["generation_config"]["transcription_config"];
        assert_eq!(tc["language_codes"], json!(["en-US"]));
        assert!(tc.get("custom_vocabulary").is_none());

        // auto + vocabulary: only custom_vocabulary, no language_codes.
        cfg.language = "auto".into();
        let body = build_gemini_request(&cfg, &wav, &vocab);
        let tc = &body["generation_config"]["transcription_config"];
        assert!(tc.get("language_codes").is_none());
        assert_eq!(tc["custom_vocabulary"], json!(["Xyrion", "Ualmat"]));

        // Custom model is respected.
        cfg.gemini_model = "  gemini-transcribe-custom  ".into();
        cfg.language = "auto".into();
        let body = build_gemini_request(&cfg, &wav, &[]);
        assert_eq!(body["model"], "gemini-transcribe-custom");
    }

    // ── Gemini mock end-to-end tests ───────────────────────────────────────

    #[test]
    fn gemini_mock_output_text_happy_path() {
        let samples = [0.0f32, 0.25, -0.5, 0.75, 1.0];
        let expected_wav = wav_bytes_16k_mono(&samples);
        let server = MockServer::start(|_req, _index| {
            MockReply::json(
                r#"{
                    "id": "interactions/abc",
                    "status": "completed",
                    "output_text": "  Halo dunia  ",
                    "steps": [{
                        "type": "model_output",
                        "content": [{"type": "text", "text": "ignored because output_text wins"}]
                    }]
                }"#,
            )
        });

        let cfg = base_cfg(server.port);
        let result = transcribe_cloud(&cfg, &samples).expect("gemini harus sukses");
        assert_eq!(result.provider, "gemini");
        assert_eq!(result.text, "Halo dunia");

        let requests = server.requests();
        assert_eq!(
            requests.len(),
            1,
            "Groq tidak boleh dipanggil bila Gemini sukses"
        );
        let req = &requests[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1beta/interactions");
        assert_eq!(req.header("x-goog-api-key"), Some(GEMINI_AUTH));
        assert!(req
            .header("content-type")
            .unwrap_or("")
            .starts_with("application/json"));

        let body = req.json();
        assert_eq!(body["model"], "gemini-transcribe-1");
        assert_eq!(body["input"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["input"][0]["type"], "audio");
        assert_eq!(body["input"][0]["mime_type"], "audio/wav");
        let audio_b64 = body["input"][0]["data"].as_str().expect("audio base64");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(audio_b64)
            .expect("base64 valid");
        assert_eq!(decoded, expected_wav);

        let tc = &body["generation_config"]["transcription_config"];
        assert_eq!(tc["language_codes"], json!(["id-ID"]));
        assert_eq!(
            tc["custom_vocabulary"],
            json!(["Xyrion", "Kealmatan", "UAA009", "G2-20"])
        );
        assert!(
            tc.get("mode").is_none(),
            "verbatim default: mode harus absen"
        );
        assert!(
            body.get("prompt").is_none(),
            "Gemini Transcribe tidak punya prompt"
        );
        assert!(
            !req.body_text().contains("Halo, ini percakapan"),
            "prompt Groq tidak boleh ikut ke Gemini"
        );
    }

    #[test]
    fn gemini_mock_steps_style_and_custom_model_and_base_url() {
        let server = MockServer::start(|_req, _index| {
            MockReply::json(
                r#"{
                    "id": "interactions/abc123xyz",
                    "status": "completed",
                    "steps": [{
                        "id": "step_001",
                        "type": "model_output",
                        "content": [{
                            "type": "text",
                            "text": "  Selamat pagi  ",
                            "annotations": [{
                                "type": "word_info",
                                "text": "Selamat",
                                "start_offset": "0.100s",
                                "end_offset": "0.400s"
                            }]
                        }]
                    }]
                }"#,
            )
        });

        let mut cfg = base_cfg(server.port);
        cfg.provider = "gemini".into(); // explicit: Groq key is present but must not be called
        cfg.gemini_model = "gemini-transcribe-1-custom".into();
        cfg.gemini_base_url = format!("{}/v1beta", server.base_url());
        cfg.language = "en-US".into();
        cfg.vocabulary.clear();
        let result = transcribe_cloud(&cfg, &[0.0; 8]).expect("gemini steps harus sukses");
        assert_eq!(result.provider, "gemini");
        assert_eq!(result.text, "Selamat pagi");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "explicit gemini tidak boleh ke Groq");
        assert_eq!(requests[0].path, "/v1beta/interactions");
        let body = requests[0].json();
        assert_eq!(body["model"], "gemini-transcribe-1-custom");
        let tc = &body["generation_config"]["transcription_config"];
        assert_eq!(tc["language_codes"], json!(["en-US"]));
        assert!(tc.get("custom_vocabulary").is_none());
    }

    #[test]
    fn gemini_failure_falls_back_to_groq() {
        for (status, error_body) in [
            (500u16, r#"{"error":{"code":500,"message":"gemini down"}}"#),
            (
                401u16,
                r#"{"error":{"code":401,"message":"API key not valid"}}"#,
            ),
        ] {
            let server = MockServer::start(move |_req, index| {
                if index == 0 {
                    MockReply::status_json(status, error_body)
                } else {
                    MockReply::json(r#"{"text":"Halo dari Groq"}"#)
                }
            });
            let cfg = base_cfg(server.port);
            let samples = [0.1f32, -0.2, 0.3];
            let result = transcribe_cloud(&cfg, &samples).expect("fallback ke Groq harus sukses");
            assert_eq!(result.provider, "groq", "status={status}");
            assert_eq!(result.text, "Halo dari Groq", "status={status}");

            let requests = server.requests();
            assert_eq!(requests.len(), 2, "status={status}");
            assert_eq!(requests[0].path, "/v1beta/interactions");
            assert_eq!(requests[1].path, "/openai/v1/audio/transcriptions");

            let groq_req = &requests[1];
            assert_eq!(groq_req.method, "POST");
            assert_eq!(groq_req.header("authorization"), Some(GROQ_AUTH));
            let parts = multipart_parts(groq_req);
            assert_eq!(part_text(&parts, "model"), "whisper-large-v3");
            assert_eq!(part_text(&parts, "language"), "id");
            assert_eq!(
                part_text(&parts, "prompt"),
                "Halo, ini percakapan bahasa Indonesia dan Inggris. Istilah: Xyrion, Kealmatan, UAA009, G2-20."
            );
            assert_eq!(part(&parts, "file").data, wav_bytes_16k_mono(&samples));
        }
    }

    #[test]
    fn gemini_empty_text_or_error_json_triggers_groq_fallback() {
        for gemini_body in [
            r#"{"id":"interactions/x","status":"completed","steps":[]}"#,
            r#"{"error":{"code":400,"message":"audio tidak bisa didecode"}}"#,
            r#"{"output_text":"   "}"#,
        ] {
            let server = MockServer::start(move |_req, index| {
                if index == 0 {
                    MockReply::json(gemini_body)
                } else {
                    MockReply::json(r#"{"text":"Dari Groq"}"#)
                }
            });
            let cfg = base_cfg(server.port);
            let result = transcribe_cloud(&cfg, &[0.0, 0.1]).expect("fallback Groq harus sukses");
            assert_eq!(result.provider, "groq", "body={gemini_body}");
            assert_eq!(result.text, "Dari Groq", "body={gemini_body}");
            assert_eq!(server.requests().len(), 2, "body={gemini_body}");
        }
    }

    #[test]
    fn gemini_only_failure_reports_http_status_and_error_json() {
        let server = MockServer::start(|_req, _index| {
            MockReply::status_json(500, r#"{"error":{"code":500,"message":"internal boom"}}"#)
        });
        let mut cfg = base_cfg(server.port);
        cfg.provider = "gemini".into();
        // Isolate Gemini: no Groq key so the v0.13 fallback chain stays local.
        cfg.groq_key.clear();
        let err = transcribe_cloud(&cfg, &[0.1]).expect_err("gemini harus gagal");
        assert_eq!(err.attempts.len(), 1);
        assert_eq!(err.attempts[0].0, "gemini");
        assert!(
            err.attempts[0].1.contains("HTTP 500"),
            "{}",
            err.attempts[0].1
        );
        assert!(
            err.attempts[0].1.contains("internal boom"),
            "{}",
            err.attempts[0].1
        );
        assert_eq!(
            server.requests().len(),
            1,
            "explicit gemini tidak boleh ke Groq"
        );
    }

    // ── Groq mock end-to-end tests ─────────────────────────────────────────

    #[test]
    fn groq_mock_multipart_fields_and_text_parse() {
        let samples = [0.0f32, 0.5, -0.25, 0.125];
        let expected_wav = wav_bytes_16k_mono(&samples);
        let server =
            MockServer::start(|_req, _index| MockReply::json(r#"{"text":"  Halo semua  "}"#));

        let mut cfg = base_cfg(server.port);
        cfg.provider = "groq".into(); // explicit: gemini key is present but must not be called
        let result = transcribe_cloud(&cfg, &samples).expect("groq harus sukses");
        assert_eq!(result.provider, "groq");
        assert_eq!(result.text, "Halo semua");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "explicit groq tidak boleh ke Gemini");
        let req = &requests[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/openai/v1/audio/transcriptions");
        assert_eq!(req.header("authorization"), Some(GROQ_AUTH));
        let content_type = req.header("content-type").expect("content-type multipart");
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "content-type={content_type}"
        );

        let (boundary, parts) = parse_multipart(content_type, &req.body);
        assert!(
            req.body.ends_with(format!("--{boundary}--\r\n").as_bytes()),
            "multipart harus ditutup boundary akhir"
        );
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        for expected in [
            "model",
            "file",
            "response_format",
            "temperature",
            "language",
            "prompt",
        ] {
            assert!(
                names.contains(&expected),
                "part `{expected}` hilang: {names:?}"
            );
        }
        assert_eq!(part_text(&parts, "model"), "whisper-large-v3");
        assert_eq!(part_text(&parts, "response_format"), "json");
        assert_eq!(part_text(&parts, "temperature"), "0");
        assert_eq!(part_text(&parts, "language"), "id");
        assert_eq!(
            part_text(&parts, "prompt"),
            "Halo, ini percakapan bahasa Indonesia dan Inggris. Istilah: Xyrion, Kealmatan, UAA009, G2-20."
        );
        let file = part(&parts, "file");
        assert_eq!(file.filename.as_deref(), Some("audio.wav"));
        assert_eq!(file.content_type.as_deref(), Some("audio/wav"));
        assert_eq!(file.data, expected_wav);
    }

    #[test]
    fn groq_omits_optional_fields_when_auto_and_empty() {
        let server = MockServer::start(|_req, _index| MockReply::json(r#"{"text":"ok"}"#));
        let mut cfg = base_cfg(server.port);
        cfg.provider = "groq".into();
        cfg.language = "auto".into();
        cfg.prompt = "   ".into();
        cfg.vocabulary = vec!["".into(), "  ".into()];
        cfg.groq_model = "whisper-large-v3-turbo".into();
        let result = transcribe_cloud(&cfg, &[0.0, 0.1]).expect("groq harus sukses");
        assert_eq!(result.provider, "groq");
        assert_eq!(result.text, "ok");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let parts = multipart_parts(&requests[0]);
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        assert!(names.contains(&"model"));
        assert!(names.contains(&"file"));
        assert!(names.contains(&"response_format"));
        assert!(names.contains(&"temperature"));
        assert!(!names.contains(&"language"), "auto harus omit language");
        assert!(!names.contains(&"prompt"), "kosong harus omit prompt");
        assert_eq!(part_text(&parts, "model"), "whisper-large-v3-turbo");
    }

    // ── failure / error / redaction tests ──────────────────────────────────

    #[test]
    fn all_providers_fail_lists_attempts_in_order() {
        let server = MockServer::start(|_req, index| {
            if index == 0 {
                MockReply::status_json(503, r#"{"error":{"code":503,"message":"gemini down"}}"#)
            } else {
                MockReply::status_json(429, r#"{"error":{"message":"rate limited"}}"#)
            }
        });
        let cfg = base_cfg(server.port);
        let err = transcribe_cloud(&cfg, &[0.1, -0.1]).expect_err("semua provider harus gagal");

        assert_eq!(err.attempts.len(), 2, "err={err}");
        assert_eq!(err.attempts[0].0, "gemini");
        assert!(err.attempts[0].1.contains("503"), "{}", err.attempts[0].1);
        assert!(
            err.attempts[0].1.contains("gemini down"),
            "{}",
            err.attempts[0].1
        );
        assert_eq!(err.attempts[1].0, "groq");
        assert!(err.attempts[1].1.contains("429"), "{}", err.attempts[1].1);
        assert!(
            err.attempts[1].1.contains("rate limited"),
            "{}",
            err.attempts[1].1
        );

        let display = err.to_string();
        assert!(display.contains("gemini"), "{display}");
        assert!(display.contains("groq"), "{display}");
        assert!(display.contains("gemini down"), "{display}");
        assert!(display.contains("rate limited"), "{display}");
        let debug = format!("{err:?}");
        for secret in [GEMINI_KEY, GROQ_KEY] {
            assert!(!display.contains(secret), "display bocor: {display}");
            assert!(!debug.contains(secret), "debug bocor: {debug}");
        }
        assert_eq!(server.requests().len(), 2);
        assert_eq!(server.requests()[0].path, "/v1beta/interactions");
        assert_eq!(server.requests()[1].path, "/openai/v1/audio/transcriptions");
    }

    #[test]
    fn no_provider_configured_returns_empty_attempts_without_network() {
        let server = MockServer::start(|_req, _index| MockReply::json(r#"{"text":"unused"}"#));

        let mut cfg = base_cfg(server.port);
        cfg.provider = "local".into();
        let err = transcribe_cloud(&cfg, &[0.0]).expect_err("local tidak boleh ke cloud");
        assert!(err.attempts.is_empty(), "attempts={:?}", err.attempts);
        assert!(err.to_string().contains("cloud STT"), "{err}");

        // auto without any key -> no provider.
        let mut cfg = base_cfg(server.port);
        cfg.gemini_key.clear();
        cfg.groq_key.clear();
        let err = transcribe_cloud(&cfg, &[0.0]).expect_err("tanpa key tidak boleh ke cloud");
        assert!(err.attempts.is_empty(), "attempts={:?}", err.attempts);

        // Explicit gemini with blank Gemini key and blank Groq key -> no provider.
        // (With a Groq key the v0.13 fallback chain would use Groq instead.)
        let mut cfg = base_cfg(server.port);
        cfg.provider = "gemini".into();
        cfg.gemini_key = "   ".into();
        cfg.groq_key.clear();
        let err = transcribe_cloud(&cfg, &[0.0]).expect_err("gemini tanpa key");
        assert!(err.attempts.is_empty(), "attempts={:?}", err.attempts);

        // default config -> no provider.
        let err = transcribe_cloud(&CloudSttConfig::default(), &[0.0]).expect_err("default");
        assert!(err.attempts.is_empty());
        assert!(server.requests().is_empty(), "tidak boleh ada request HTTP");
    }

    #[test]
    fn secrets_are_redacted_from_errors() {
        let server = MockServer::start(|_req, _index| {
            MockReply::status_json(
                401,
                format!(r#"{{"error":{{"message":"invalid key {GEMINI_KEY} and {GROQ_KEY}"}}}}"#),
            )
        });
        let cfg = base_cfg(server.port);
        let err = transcribe_cloud(&cfg, &[0.0]).expect_err("harus gagal");
        assert_eq!(err.attempts.len(), 2);
        for (provider, message) in &err.attempts {
            assert!(
                !message.contains(GEMINI_KEY),
                "{provider} bocor gemini key: {message}"
            );
            assert!(
                !message.contains(GROQ_KEY),
                "{provider} bocor groq key: {message}"
            );
            assert!(
                message.contains("[redacted]"),
                "{provider} harus meredaksi: {message}"
            );
        }
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(!display.contains(GEMINI_KEY), "{display}");
        assert!(!display.contains(GROQ_KEY), "{display}");
        assert!(!debug.contains(GEMINI_KEY), "{debug}");
        assert!(!debug.contains(GROQ_KEY), "{debug}");

        // Longest secret first: no fragment of the longer secret survives.
        assert_eq!(
            redact_secrets("prefix abcdef middle abc suffix", &["abc", "abcdef"]),
            "prefix [redacted] middle [redacted] suffix"
        );
        assert_eq!(
            redact_secrets("tanpa rahasia", &["", "  "]),
            "tanpa rahasia"
        );
    }

    #[test]
    fn transport_and_header_errors_do_not_panic_or_leak() {
        // Invalid base URL: immediate builder error, no network needed.
        let mut cfg = base_cfg(0);
        cfg.provider = "gemini".into();
        cfg.groq_key.clear();
        cfg.gemini_key = "gm-test-invalid-url-key".into();
        cfg.gemini_base_url = "not a valid url".into();
        let err = transcribe_cloud(&cfg, &[0.1]).expect_err("URL invalid harus error");
        assert_eq!(err.attempts.len(), 1);
        assert_eq!(err.attempts[0].0, "gemini");
        assert!(!err.attempts[0].1.is_empty());
        assert!(!err.attempts[0].1.contains("gm-test-invalid-url-key"));
        assert!(!err.to_string().contains("gm-test-invalid-url-key"));

        // Header-injection attempt in the API key: no panic, no request, no leak.
        let server = MockServer::start(|_req, _index| MockReply::json(r#"{"text":"unused"}"#));
        let mut cfg = base_cfg(server.port);
        cfg.provider = "gemini".into();
        cfg.groq_key.clear();
        cfg.gemini_key = "bad\nkey-secret".into();
        let err = transcribe_cloud(&cfg, &[0.1]).expect_err("header invalid harus error");
        assert_eq!(err.attempts.len(), 1);
        let message = &err.attempts[0].1;
        assert!(!message.contains("key-secret"), "msg={message}");
        assert!(!err.to_string().contains("key-secret"));
        assert!(
            server.requests().is_empty(),
            "header invalid tidak boleh mengirim request"
        );
    }

    // ── parser unit tests ──────────────────────────────────────────────────

    #[test]
    fn gemini_response_parser_is_tolerant_and_rejects_errors() {
        // 1. output_text
        assert_eq!(
            parse_gemini_response(r#"{"output_text":"  halo  "}"#),
            Ok("halo".to_string())
        );
        // Blank output_text falls through to steps.
        assert_eq!(
            parse_gemini_response(
                r#"{"output_text":"","steps":[{"type":"model_output","content":[{"type":"text","text":"  dari step  "}]}]}"#
            ),
            Ok("dari step".to_string())
        );
        // 2. steps[].content[].text, multiple blocks joined with newline.
        assert_eq!(
            parse_gemini_response(
                r#"{"steps":[
                    {"type":"model_output","content":[{"type":"text","text":"baris satu"}]},
                    {"type":"model_output","content":[{"type":"text","text":"baris dua"}]}
                ]}"#
            ),
            Ok("baris satu\nbaris dua".to_string())
        );
        // 3. outputs[].content[].text and outputs[].text.
        assert_eq!(
            parse_gemini_response(
                r#"{"outputs":[{"type":"text","content":[{"type":"text","text":"  dari outputs  "}]}]}"#
            ),
            Ok("dari outputs".to_string())
        );
        assert_eq!(
            parse_gemini_response(
                r#"{"outputs":[{"type":"text","text":"dari outputs langsung"}]}"#
            ),
            Ok("dari outputs langsung".to_string())
        );
        // 4. candidates[].content.parts[].text; thought parts are skipped.
        assert_eq!(
            parse_gemini_response(
                r#"{"candidates":[{"content":{"parts":[{"text":"Halo "},{"thought":true,"text":"internal"},{"text":"dunia"}]}}]}"#
            ),
            Ok("Halo dunia".to_string())
        );
        // Wrapped interaction object.
        assert_eq!(
            parse_gemini_response(
                r#"{"interaction":{"status":"completed","output_text":"dibungkus"}}"#
            ),
            Ok("dibungkus".to_string())
        );
        // incomplete with partial text is accepted.
        assert_eq!(
            parse_gemini_response(r#"{"status":"incomplete","output_text":" sebagian "}"#),
            Ok("sebagian".to_string())
        );

        // Empty text -> errors.
        for body in [
            r#"{"output_text":""}"#,
            r#"{"output_text":"   ","status":"completed","steps":[]}"#,
            r#"{"status":"completed"}"#,
            r#"{"status":"requires_continuation","steps":[]}"#,
        ] {
            let err = parse_gemini_response(body).expect_err("harus error");
            assert!(
                err.to_lowercase().contains("empty")
                    || err.to_lowercase().contains("no transcript"),
                "body={body} err={err}"
            );
        }

        // Error JSON.
        let err = parse_gemini_response(r#"{"error":{"code":400,"message":"bad audio"}}"#)
            .expect_err("error JSON harus error");
        assert!(err.contains("bad audio"), "{err}");
        // Failed interaction with errors[].
        let err = parse_gemini_response(
            r#"{"status":"failed","errors":[{"code":"DECODE","message":"decode failed"}]}"#,
        )
        .expect_err("failed harus error");
        assert!(err.contains("decode failed"), "{err}");
        assert!(err.to_lowercase().contains("failed"), "{err}");
        // Cancelled interaction.
        let err = parse_gemini_response(r#"{"status":"cancelled","steps":[]}"#)
            .expect_err("cancelled harus error");
        assert!(err.contains("cancelled"), "{err}");
        // Invalid JSON.
        let err = parse_gemini_response("not json at all").expect_err("JSON invalid");
        assert!(err.contains("invalid JSON"), "{err}");
    }

    #[test]
    fn groq_response_parser_handles_text_and_errors() {
        assert_eq!(
            parse_groq_response(r#"{"text":"  halo  "}"#),
            Ok("halo".to_string())
        );
        for body in [r#"{"text":""}"#, r#"{"text":"   "}"#] {
            let err = parse_groq_response(body).expect_err("empty harus error");
            assert!(
                err.to_lowercase().contains("empty"),
                "body={body} err={err}"
            );
        }
        let err = parse_groq_response(r#"{"foo":1}"#).expect_err("tanpa text");
        assert!(err.contains("`text`"), "{err}");
        let err = parse_groq_response(r#"{"error":{"message":"model not found"}}"#)
            .expect_err("error JSON");
        assert!(err.contains("model not found"), "{err}");
        let err = parse_groq_response("bukan json").expect_err("JSON invalid");
        assert!(err.contains("invalid JSON"), "{err}");
    }

    #[test]
    fn http_error_includes_status_and_truncates_body() {
        let long = "x".repeat(5000);
        let err = http_error(reqwest::StatusCode::BAD_REQUEST, &long);
        assert!(err.starts_with("HTTP 400 Bad Request: "), "{err}");
        assert!(err.ends_with("..."), "{err}");
        assert!(
            err.chars().count() <= MAX_ERROR_CHARS + 64,
            "len={}",
            err.chars().count()
        );

        let err = http_error(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"code":401,"message":"API key not valid"}}"#,
        );
        assert!(err.contains("HTTP 401"), "{err}");
        assert!(err.contains("API key not valid"), "{err}");

        let err = http_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "");
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(err.to_lowercase().contains("empty"), "{err}");

        let err = http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"rate limited"}}"#,
        );
        assert!(err.contains("429"), "{err}");
        assert!(err.contains("rate limited"), "{err}");

        // HTML error pages are collapsed to a single bounded line.
        let html = "<html>\n<body>  502 Bad Gateway</body>\n</html>";
        let err = http_error(reqwest::StatusCode::BAD_GATEWAY, html);
        assert!(err.contains("HTTP 502 Bad Gateway"), "{err}");
        assert!(!err.contains('\n'), "{err}");
    }
}
