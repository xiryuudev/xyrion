//! Voice I/O for Xyrion: microphone capture, local STT (whisper.cpp via `whisper-rs`)
//! and TTS. Speech output supports three providers — online `edge-tts` (`edge:*`),
//! free online Google Translate TTS (`google:*`) and local Piper (`piper:*` /
//! legacy `tts_model`) — tried in the order configured by `voice.tts_order`
//! (v0.14: `edge,google,piper` by default, see [`resolve_chain`]), with cpal
//! playback and a `pw-play`/`paplay`/`aplay` fallback.
//!
//! Public surface used by the backend worker:
//!
//! * [`record_utterance`] — records one spoken utterance (mono 16 kHz f32 samples) and
//!   drives `shared.level` with the microphone RMS while recording.
//! * [`transcribe`] — turns those 16 kHz samples into trimmed text using Whisper.
//! * [`speak`] — synthesises `text` with the configured TTS provider chain
//!   (`voice.tts_order`, falling back only while nothing has been played) and plays
//!   it, driving `shared.level` with the playback amplitude. Honours
//!   `shared.cancel` (barge-in / stop button).
//! * [`stt_model_path`], [`tts_model_path`], [`find_piper`] — path resolution helpers used
//!   by prompts, the settings UI and `xyrion selftest`.
//!
//! This module deliberately does not log activity, does not change `AssistantState` and
//! never clears `shared.cancel`; the backend owns those concerns. The only shared field
//! touched here is `shared.level` (the orb amplitude), together with reading `cancel`.

use crate::config::{AppPaths, AudioConfig, TtsProvider, VoiceConfig};
use crate::state::{
    with_shared, ActivityKind, AssistantState, BackendMsg, BackendTx, Shared, VoiceOption,
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Host, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// Sample rate expected by Whisper and produced by [`record_utterance`].
const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Give up listening when nobody starts speaking within this window.
const NO_SPEECH_TIMEOUT_MS: u64 = 10_000;
/// Hard safety cap for global hold-to-talk (ignores silence; release ends it).
const HOLD_MAX_RECORD_MS: u64 = 60_000;
/// Recording poll interval. Short enough for a responsive orb, long enough to keep
/// CPU and lock traffic negligible.
const RECORD_POLL_MS: u64 = 30;
/// Playback watcher poll interval.
const PLAYBACK_POLL_MS: u64 = 25;
/// How long to wait for the next output callback before declaring the stream stalled.
const PLAYBACK_STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Small drain window after the last sample was handed to the device, so the final
/// syllable is not cut off when the stream is dropped.
const PLAYBACK_DRAIN_GRACE: Duration = Duration::from_millis(120);
/// Hard cap for a single TTS playback (piper synthesis has its own budget).
const MAX_PLAYBACK_DURATION: Duration = Duration::from_secs(120);
/// Budget for one Piper synthesis attempt.
const PIPER_SYNTHESIS_TIMEOUT: Duration = Duration::from_secs(60);
/// Utterances shorter than this after trimming are treated as noise (0.3 s @ 16 kHz).
const MIN_UTTERANCE_SAMPLES: usize = 4_800;
/// Amplification applied to RMS before clamping to the orb's `0..=1` level range.
const LEVEL_GAIN: f32 = 6.0;

const PIPER_SEARCH_HINT: &str = "PATH, ~/.local/bin, ~/.cargo/bin, ~/.local/share/xyrion/piper-venv/bin and ~/.local/share/xyrion/bin";

// ---------------------------------------------------------------------------
// Adaptive noise floor VAD
// ---------------------------------------------------------------------------
//
// A fixed RMS threshold is fragile: mics with AGC or audible ambient noise can
// sit above `audio.vad_threshold` (default 0.02) all the time, so the wake
// listener treats noise as speech forever and push-to-talk never sees silence.
//
// Each capture starts with a ~240 ms calibration window whose two quietest
// chunks estimate the ambient noise floor; the effective threshold is
// `max(vad_threshold, low2avg * 1.8 + 0.005)` capped so a noisy calibration
// (e.g. speech already in progress) cannot hide the speech. The estimate adapts
// slowly while waiting and freezes once speech starts. The captured buffer
// always includes the calibration window, so speech that starts immediately is
// still transcribed.

/// Number of ~30 ms non-silent chunks used for the start-of-capture calibration window.
const CALIBRATION_CHUNKS: u32 = 8;
/// Upper bound (in polls) for calibration while the capture stream delivers
/// startup silence/zeros (e.g. 100–300 ms before PipeWire/ALSA starts flowing).
const CALIBRATION_MAX_CHUNKS: u32 = 40;
/// Chunks quieter than this during calibration are treated as stream startup /
/// digital silence rather than as an ambient measurement of zero.
const CALIBRATION_SILENCE_RMS: f32 = 0.0008;
/// Debug logging for recording/transcription latency when set to a non-zero value.
fn record_debug() -> bool {
    std::env::var("XYRION_VOICE_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Effective VAD threshold for a measured ambient noise floor. The configured
/// `vad_threshold` is treated as a minimum; the noise floor lifts it above the
/// ambient RMS while a cap keeps a noisy calibration chunk from drowning speech.
fn vad_threshold_for(base: f32, noise: Option<f32>) -> f32 {
    let base = if base.is_finite() {
        base.clamp(0.001, 1.0)
    } else {
        0.02
    };
    match noise {
        Some(n) if n.is_finite() && n > 0.0 => {
            let adaptive = n * 1.8 + 0.005;
            let cap = (base + 0.06).max(n * 1.35 + 0.004);
            base.max(adaptive.min(cap)).clamp(0.001, 1.0)
        }
        _ => base,
    }
}

/// Tracks the ambient noise floor for one capture. Each capture begins with a
/// ~240 ms calibration window whose lowest chunks estimate the noise floor; this
/// avoids both stale cached floors and a noisy calibration hiding speech. While
/// waiting for speech the estimate adapts slowly; once speech starts it freezes.
struct NoiseTracker {
    value: Option<f32>,
    samples: u32,
    seen: u32,
    lowest: [f32; 2],
    peak: f32,
}

impl NoiseTracker {
    fn new() -> Self {
        Self {
            value: None,
            samples: 0,
            seen: 0,
            lowest: [f32::INFINITY; 2],
            peak: 0.0,
        }
    }

    fn is_calibrating(&self) -> bool {
        self.value.is_none()
    }

    /// Peak chunk RMS seen during calibration (used to notice speech that began
    /// inside the calibration window; the captured buffer still contains it).
    fn calibration_peak(&self) -> f32 {
        self.peak
    }

    /// Accumulate the initial calibration chunks; returns true once calibrated.
    /// Startup silence/zeros are skipped so a new stream (whose audio takes a few
    /// polls to start flowing) does not calibrate the noise floor to zero; if the
    /// stream stays silent for `CALIBRATION_MAX_CHUNKS` we fall back to silence.
    fn calibrate(&mut self, rms: f32) -> bool {
        let rms = if rms.is_finite() { rms.max(0.0) } else { 0.0 };
        self.seen += 1;
        if rms >= CALIBRATION_SILENCE_RMS {
            self.samples += 1;
            self.peak = self.peak.max(rms);
            // Track the two quietest chunks; their average estimates the ambient floor
            // even when speech starts inside the calibration window.
            if rms < self.lowest[0] {
                self.lowest[1] = self.lowest[0];
                self.lowest[0] = rms;
            } else if rms < self.lowest[1] {
                self.lowest[1] = rms;
            }
        }
        if self.samples >= CALIBRATION_CHUNKS || self.seen >= CALIBRATION_MAX_CHUNKS {
            let (a, b) = (self.lowest[0], self.lowest[1]);
            let low = if b.is_finite() {
                (a + b) * 0.5
            } else if a.is_finite() {
                a
            } else {
                0.0005
            };
            let value = low.clamp(0.0005, 0.5);
            self.value = Some(value);
            true
        } else {
            false
        }
    }

    /// Feed a chunk measured while nobody is speaking.
    fn observe_ambient(&mut self, rms: f32) {
        if let Some(v) = self.value {
            let next = if rms < v {
                v * 0.6 + rms * 0.4
            } else {
                v * 0.96 + rms * 0.04
            };
            let next = next.clamp(0.0005, 0.5);
            self.value = Some(next);
        }
    }

    fn threshold(&self, base: f32) -> f32 {
        vad_threshold_for(base, self.value)
    }
}

// ===========================================================================
// Public API
// ===========================================================================

/// Record one utterance from the configured/default microphone.
///
/// The returned audio is mono, 16 kHz, `f32` in `[-1, 1]`, with leading/trailing
/// near-silence trimmed. Recording stops when:
///
/// * speech was detected and silence has lasted `audio.silence_ms`, or
/// * `audio.max_record_ms` has elapsed, or
/// * no speech started within ~10 seconds, or
/// * `shared.cancel` became set (stop button / barge-in).
///
/// `shared.level` is updated with the microphone RMS (`(rms * 6).clamp(0, 1)`)
/// while recording and reset to `0` before returning. An empty vector means
/// "nothing worth transcribing" and is not an error.
pub fn record_utterance(
    shared: &Shared,
    paths: &AppPaths,
    audio: &AudioConfig,
) -> Result<Vec<f32>, String> {
    record_utterance_until(shared, paths, audio, Arc::new(AtomicBool::new(false)))
}

/// Like [`record_utterance`], but stops early (keeping the audio captured so far)
/// when `finish` becomes true. Used by the backend's `FinishListening` message
/// (Enter/Send while still listening): recording ends, the recorded audio is
/// transcribed and sent automatically.
/// v0.15: record one utterance while teeing 16 kHz mono samples into `live_tx`.
///
/// Used by the Gemini Live brain: the model hears the microphone while the user
/// is still speaking, so the handshake and the first turn overlap with speech
/// instead of following it. VAD, trimming and the returned samples are identical
/// to [`record_utterance_until`], so the batch-STT fallback still works.
pub fn record_utterance_for_live(
    shared: &Shared,
    audio: &AudioConfig,
    finish: Arc<AtomicBool>,
    live_tx: mpsc::Sender<Vec<f32>>,
) -> Result<Vec<f32>, String> {
    let result =
        record_utterance_inner(shared, audio, Some(&finish), Some(live_tx), false, 0, false);
    set_level(shared, 0.0);
    result
}

pub fn record_utterance_until(
    shared: &Shared,
    paths: &AppPaths,
    audio: &AudioConfig,
    finish: Arc<AtomicBool>,
) -> Result<Vec<f32>, String> {
    // Kept for API symmetry with the other voice entry points; recording needs no paths.
    let _ = paths;
    let result = record_utterance_inner(shared, audio, Some(&finish), None, false, 0, false);
    // Always leave the orb at rest, including on errors and cancellation.
    set_level(shared, 0.0);
    result
}

/// v0.25 dictation: continuously record and tee 16 kHz mono chunks to
/// `live_tx` until `finish` is set, cancelled, or `max_ms` elapses. Unlike the
/// hold-to-talk recorder, this never stops on silence, never rejects audio
/// just because the VAD saw no speech (the Live stream may still have words),
/// and returns the captured audio for the batch-STT fallback.
pub fn record_dictation_until(
    shared: &Shared,
    audio: &AudioConfig,
    finish: Arc<AtomicBool>,
    live_tx: mpsc::Sender<Vec<f32>>,
    max_ms: u64,
) -> Result<Vec<f32>, String> {
    let max_ms = max_ms.max(5_000);
    let result = record_utterance_inner(
        shared,
        audio,
        Some(&finish),
        Some(live_tx),
        true,
        max_ms,
        true,
    );
    set_level(shared, 0.0);
    result
}

/// v0.13: split a Gemini Live transcript that contains the wake phrase (the
/// Live session is fed the pre-roll + command) into the command text. Returns
/// `Some((true, command))` when the wake phrase is present (command may be
/// empty for phrase-only activations), `None` when it is not. The same
/// phonetic/name-only matcher as the strict verifier is used, trying short
/// windows near the start so "Halo, Hei Xyrion, buka..." works too.
pub fn split_wake_command(text: &str, phrase: &str, threshold: f32) -> Option<(bool, String)> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let start_limit = tokens.len().min(6);
    for start in 0..start_limit {
        let max_len = (tokens.len() - start).min(5);
        // Shortest window first: the wake phrase must be found as a compact
        // span so "Hei Xyrion buka chat." yields the command, not an empty one.
        for len in 1..=max_len {
            let window = tokens[start..start + len].join(" ");
            if matches_wake_phrase(&window, phrase, threshold) {
                let command = tokens[start + len..].join(" ");
                return Some((true, command.trim().to_string()));
            }
        }
    }
    None
}

/// v0.13: result of a live-capable recording. `samples` is the same trimmed
/// 16 kHz command audio the batch path would use; `live` is the Gemini Live
/// final transcript when the session succeeded (`Err` on timeout/provider
/// error, never user-visible — the worker falls back to batch STT).
#[derive(Debug)]
pub struct LiveCapture {
    pub samples: Vec<f32>,
    pub live: Option<Result<String, String>>,
    pub live_ms: u64,
}

/// Resolve the Gemini Live config from `VoiceConfig`, or None when Live is
/// disabled/unavailable. `auto` enables Live only when a Gemini key exists.
pub fn live_stt_config_for(voice: &VoiceConfig) -> Option<crate::stt_live::LiveConfig> {
    let mode = voice.stt_live.trim().to_ascii_lowercase();
    if mode == "off" {
        return None;
    }
    let key = {
        let configured = voice.stt_gemini_api_key.trim();
        if !configured.is_empty() {
            configured.to_string()
        } else {
            env_first(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]).unwrap_or_default()
        }
    };
    if key.trim().is_empty() {
        return None;
    }
    let language = voice.stt_language.trim();
    let language_codes = match language.to_ascii_lowercase().as_str() {
        "" | "auto" => Vec::new(),
        "id" | "id-id" => vec!["id-ID".to_string()],
        "en" | "en-us" | "en-gb" => vec!["en-US".to_string()],
        other => vec![other.to_string()],
    };
    Some(crate::stt_live::LiveConfig {
        api_key: key,
        model: "gemini-transcribe-live-1".into(),
        language_codes,
        vocabulary: voice.stt_vocabulary.clone(),
        ws_url: None,
        setup_timeout: Duration::from_secs(10),
        final_timeout: Duration::from_secs(2),
    })
}

/// v0.13: record one utterance while streaming 100 ms chunks to Gemini Live in
/// a helper thread. `preroll` (wake pre-roll) is sent before the command audio.
/// Interim updates are written to `shared.voice_interim` and the orb caption;
/// the final Live transcript is returned for the worker to use (batch STT is
/// still the fallback). Recording itself is unchanged, including VAD.
pub fn record_utterance_live_until(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    finish: Arc<AtomicBool>,
    preroll: &[f32],
    hold: bool,
) -> Result<LiveCapture, String> {
    let _ = paths;
    let live_cfg = live_stt_config_for(voice);
    let Some(cfg) = live_cfg else {
        let samples = record_utterance_inner(
            shared,
            audio,
            Some(&finish),
            None,
            hold,
            HOLD_MAX_RECORD_MS,
            false,
        )?;
        set_level(shared, 0.0);
        return Ok(LiveCapture {
            samples,
            live: None,
            live_ms: 0,
        });
    };
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<f32>>();
    let (res_tx, res_rx) = mpsc::channel::<Result<String, String>>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_live = cancel.clone();
    let shared_live = shared.clone();
    let initial = preroll.to_vec();
    let live_started = Instant::now();
    let spawned = std::thread::Builder::new()
        .name("xyrion-live-stt".into())
        .spawn(move || {
            let mut last_partial = String::new();
            let mut on_interim = |text: &str| {
                if text == last_partial {
                    return;
                }
                last_partial = text.to_string();
                crate::state::with_shared(&shared_live, |s| {
                    s.voice_interim = text.to_string();
                });
                let _ = crate::overlay::orb_caption(&shared_live, "interim", text, Some(1800));
            };
            let r = crate::stt_live::transcribe_live(
                &cfg,
                &initial,
                pcm_rx,
                &mut on_interim,
                &cancel_live,
            );
            let _ = res_tx.send(r);
        });
    if spawned.is_err() {
        // Live thread could not start: record without it, batch STT still works.
        let samples = record_utterance_inner(
            shared,
            audio,
            Some(&finish),
            None,
            hold,
            HOLD_MAX_RECORD_MS,
            false,
        )?;
        set_level(shared, 0.0);
        return Ok(LiveCapture {
            samples,
            live: None,
            live_ms: 0,
        });
    }

    let recorded = record_utterance_inner(
        shared,
        audio,
        Some(&finish),
        Some(pcm_tx),
        hold,
        HOLD_MAX_RECORD_MS,
        false,
    );
    set_level(shared, 0.0);
    let samples = recorded?;
    if samples.is_empty() {
        // No speech (or cancelled): don't wait for a Live final that has no
        // command to carry; the thread exits when the PCM channel closes.
        cancel.store(true, Ordering::SeqCst);
        return Ok(LiveCapture {
            samples,
            live: None,
            live_ms: live_started.elapsed().as_millis() as u64,
        });
    }
    // Close the PCM channel so the live thread can finish and finalize.
    // (pcm_tx is moved into the recorder; when it returns, the sender is dropped.)
    let live = match res_rx.recv_timeout(Duration::from_millis(3500)) {
        Ok(r) => Some(r),
        Err(_) => {
            cancel.store(true, Ordering::SeqCst);
            Some(Err("Gemini Live timeout".to_string()))
        }
    };
    crate::state::with_shared(shared, |s| s.voice_interim.clear());
    Ok(LiveCapture {
        samples,
        live,
        live_ms: live_started.elapsed().as_millis() as u64,
    })
}

/// Result of one speech-to-text call, including which engine produced it.
#[derive(Clone, Debug)]
pub struct Transcript {
    pub text: String,
    /// "gemini", "groq" or "local".
    pub engine: String,
}

fn env_first(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(v) = std::env::var(name) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// Build the cloud-STT configuration from `VoiceConfig`, resolving API keys
/// from env when the config field is empty. `XYRION_STT_GEMINI_BASE_URL` /
/// `XYRION_STT_GROQ_BASE_URL` allow local mock servers in tests.
pub fn cloud_stt_config_for(voice: &VoiceConfig) -> crate::stt::CloudSttConfig {
    let gemini_key = {
        let configured = voice.stt_gemini_api_key.trim();
        if configured.is_empty() {
            env_first(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]).unwrap_or_default()
        } else {
            configured.to_string()
        }
    };
    let groq_key = {
        let configured = voice.stt_groq_api_key.trim();
        if configured.is_empty() {
            env_first(&["GROQ_API_KEY"]).unwrap_or_default()
        } else {
            configured.to_string()
        }
    };
    let gemini_model = voice.stt_gemini_model.trim();
    let groq_model = voice.stt_groq_model.trim();
    crate::stt::CloudSttConfig {
        provider: voice.stt_provider.trim().to_ascii_lowercase(),
        language: voice.stt_language.trim().to_string(),
        prompt: voice.stt_initial_prompt.trim().to_string(),
        vocabulary: voice.stt_vocabulary.clone(),
        gemini_key,
        gemini_model: if gemini_model.is_empty() {
            "gemini-transcribe-1".into()
        } else {
            gemini_model.to_string()
        },
        gemini_base_url: env_first(&["XYRION_STT_GEMINI_BASE_URL"])
            .or_else(|| Some(String::new()))
            .unwrap_or_default(),
        groq_key,
        groq_model: if groq_model.is_empty() {
            "whisper-large-v3".into()
        } else {
            groq_model.to_string()
        },
        groq_base_url: env_first(&["XYRION_STT_GROQ_BASE_URL"]).unwrap_or_default(),
    }
}

/// Transcribe 16 kHz mono `f32` audio, returning the text and the engine used.
///
/// Provider order comes from `voice.stt_provider`: `auto` tries Gemini
/// Transcribe 1 (when a Gemini key exists), then Groq Whisper (when a Groq key
/// exists), then local whisper-rs; `gemini`/`groq` pin one cloud provider and
/// still fall back to local on failure; `local` skips cloud entirely. Cloud
/// errors are logged (never including API keys) and the local model is the
/// safety net, so a network outage never breaks voice input.
pub fn transcribe_detailed(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    samples: &[f32],
) -> Result<Transcript, String> {
    // Transcription does not drive the orb; the backend owns state/activity logging.
    let _ = shared;
    let cfg = cloud_stt_config_for(voice);
    let plan = crate::stt::cloud_plan(&cfg);
    if !plan.is_empty() {
        match crate::stt::transcribe_cloud(&cfg, samples) {
            Ok(t) => {
                return Ok(Transcript {
                    text: t.text,
                    engine: t.provider.to_string(),
                });
            }
            Err(e) => {
                eprintln!("xyrion stt: cloud gagal ({}); fallback ke Whisper lokal", e);
            }
        }
    }
    let text = transcribe_inner(paths, voice, samples)?;
    Ok(Transcript {
        text,
        engine: "local".into(),
    })
}

/// Transcribe 16 kHz mono `f32` audio with the configured STT engine (cloud
/// Gemini/Groq with local Whisper fallback) and return trimmed text.
///
/// Language `"auto"` (or empty) lets the engine detect the language; any other
/// value is passed as a language code such as `"id"` or `"en"`. The local
/// Whisper context is cached per model path, so only the first call pays the
/// model-loading cost.
pub fn transcribe(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    samples: &[f32],
) -> Result<String, String> {
    transcribe_detailed(shared, paths, voice, samples).map(|t| t.text)
}

/// Text-to-speech with the configured voice and playback through cpal, falling
/// back to an external player (`pw-play`, `paplay`, `aplay`) when cpal playback
/// cannot be used.
///
/// Providers run in the order configured by `voice.tts_order` (v0.14 default
/// `edge,google,piper`, see [`resolve_chain`]). The next provider is only tried when
/// the previous one failed **before** any audio reached the device; once a reply
/// started playing, a later failure ends it instead of speaking it twice. Piper
/// receives `text` on
/// stdin and writes a temporary WAV (removed on every exit path). While the audio
/// plays, `shared.level` is updated from the output RMS so the orb reacts to speech;
/// it is reset to `0` before returning. `shared.cancel` is checked throughout
/// synthesis and playback: when set, the child process/stream is stopped promptly
/// and `Ok(())` is returned. `shared.cancel` is never cleared here — the backend
/// resets it at the start of the next turn.
pub fn speak(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    text: &str,
    language: &str,
) -> Result<(), String> {
    let result = speak_inner(shared, paths, voice, audio, text, language);
    // Always leave the orb at rest, including on errors and cancellation.
    set_level(shared, 0.0);
    result
}

/// Resolve the Whisper GGML model path (`voice.stt_model`, or the default under the
/// app data dir when the setting is empty). `~` is expanded.
pub fn stt_model_path(paths: &AppPaths, voice: &VoiceConfig) -> PathBuf {
    let raw = voice.stt_model.trim();
    if raw.is_empty() {
        paths.default_stt_model()
    } else {
        crate::config::expand_tilde(raw)
    }
}

/// Resolve the Piper `.onnx` voice path (`voice.tts_model`, or the default under the
/// app data dir when the setting is empty). `~` is expanded.
pub fn tts_model_path(paths: &AppPaths, voice: &VoiceConfig) -> PathBuf {
    let raw = voice.tts_model.trim();
    if raw.is_empty() {
        paths.default_tts_model()
    } else {
        crate::config::expand_tilde(raw)
    }
}

/// Locate the Piper executable.
///
/// * Empty or `"piper"` → search `PATH`, then `~/.local/bin`, `~/.cargo/bin`,
///   `~/.local/share/xyrion/piper-venv/bin`, `~/.local/share/xyrion/bin`.
/// * A value containing `/` (including `~/...`) → only that exact path is checked.
/// * Any other name → search `PATH` first, then the same extra directories.
///
/// Only regular executable files are returned.
pub fn find_piper(binary: &str) -> Option<PathBuf> {
    let raw = binary.trim();
    let name = if raw.is_empty() { "piper" } else { raw };
    let expanded = crate::config::expand_tilde(name);

    // An explicit path (absolute, relative with a slash, or tilde-prefixed) is used as-is.
    if name.contains('/') {
        return is_executable(&expanded).then_some(expanded);
    }

    if let Some(found) = find_in_path(name) {
        return Some(found);
    }

    let home = home_dir();
    let candidates = [
        home.join(".local/bin").join(name),
        home.join(".cargo/bin").join(name),
        home.join(".local/share/xyrion/piper-venv/bin").join(name),
        home.join(".local/share/xyrion/bin").join(name),
    ];
    candidates
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

// ===========================================================================
// Shared-state helpers
// ===========================================================================

/// Write `shared.level` (clamped to the orb's `0..=1` range) and request a repaint.
fn set_level(shared: &Shared, level: f32) {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    with_shared(shared, |state| {
        state.level = level;
    });
}

/// Set `shared.level` and read `shared.cancel` in one short critical section.
/// Returns `true` when cancellation was requested.
fn set_level_and_check_cancel(shared: &Shared, level: f32) -> bool {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    with_shared(shared, |state| {
        state.level = level;
        state.cancel.load(Ordering::Relaxed)
    })
}

/// Read `shared.cancel` without touching the level.
fn is_cancelled(shared: &Shared) -> bool {
    let guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.cancel.load(Ordering::Relaxed)
}

// ===========================================================================
// Audio device selection
// ===========================================================================

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Search `PATH` for an executable without applying the Piper-specific fallback dirs.
fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Human-readable name for a device. Never panics on backends whose `Display` fails.
fn device_label(device: &Device) -> String {
    match device.description() {
        Ok(desc) if !desc.name().trim().is_empty() => desc.name().to_string(),
        _ => match device.id() {
            Ok(id) => id.to_string(),
            Err(_) => "<unknown audio device>".to_string(),
        },
    }
}

/// Case-insensitive substring match against a device's name, manufacturer, driver,
/// interface address, extended description and ID. Including the ALSA PCM id in the
/// haystack lets settings like `"pipewire"`, `"default"` or `"hw:1"` match even when
/// the friendly name differs.
fn device_matches(device: &Device, wanted_lower: &str) -> bool {
    let mut haystack = String::new();
    if let Ok(desc) = device.description() {
        haystack.push_str(desc.name());
        haystack.push('\n');
        if let Some(manufacturer) = desc.manufacturer() {
            haystack.push_str(manufacturer);
            haystack.push('\n');
        }
        if let Some(driver) = desc.driver() {
            haystack.push_str(driver);
            haystack.push('\n');
        }
        if let Some(address) = desc.address() {
            haystack.push_str(address);
            haystack.push('\n');
        }
        for line in desc.extended() {
            haystack.push_str(line);
            haystack.push('\n');
        }
    }
    if let Ok(id) = device.id() {
        haystack.push_str(&id.to_string());
    }
    haystack.to_lowercase().contains(wanted_lower)
}

fn format_available(names: &[String]) -> String {
    if names.is_empty() {
        "(none found)".to_string()
    } else {
        names.join(", ")
    }
}

/// Pick the input device: default when `wanted` is empty, otherwise the first device
/// whose name/driver/id contains `wanted` (case-insensitive). A requested name that
/// does not exist is an error listing the available input devices.
fn select_input_device(host: &Host, wanted: &str) -> Result<Device, String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return host.default_input_device().ok_or_else(|| {
            "No microphone/input device is available. Connect a microphone or set \
             audio.input_device in ~/.config/xyrion/config.toml."
                .to_string()
        });
    }
    let wanted_lower = wanted.to_lowercase();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Could not list microphone/input devices: {e}"))?;
    let mut available: Vec<String> = Vec::new();
    let mut found: Option<Device> = None;
    for device in devices {
        let label = device_label(&device);
        if !available.contains(&label) {
            available.push(label);
        }
        if found.is_none() && device_matches(&device, &wanted_lower) {
            found = Some(device);
        }
    }
    found.ok_or_else(|| {
        format!(
            "Input device '{wanted}' was not found. Available input devices: {}. \
             Update audio.input_device in ~/.config/xyrion/config.toml or leave it empty for the default.",
            format_available(&available)
        )
    })
}

/// Pick the output device: default when `wanted` is empty, otherwise the first device
/// whose name/driver/id contains `wanted` (case-insensitive).
///
/// A requested name that does not exist is a fatal playback error (the external-player
/// fallback is not attempted, because playing through the default sink would silently
/// ignore the user's device choice). Missing default devices and stream failures are
/// recoverable and may fall back to `pw-play`/`paplay`/`aplay`.
fn select_output_device(host: &Host, wanted: &str) -> Result<Device, PlaybackError> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return host.default_output_device().ok_or_else(|| {
            PlaybackError::recoverable(
                "No audio output device is available (the system reports no default output device).",
            )
        });
    }
    let wanted_lower = wanted.to_lowercase();
    let devices = host
        .output_devices()
        .map_err(|e| PlaybackError::fatal(format!("Could not list audio output devices: {e}")))?;
    let mut available: Vec<String> = Vec::new();
    let mut found: Option<Device> = None;
    for device in devices {
        let label = device_label(&device);
        if !available.contains(&label) {
            available.push(label);
        }
        if found.is_none() && device_matches(&device, &wanted_lower) {
            found = Some(device);
        }
    }
    found.ok_or_else(|| {
        PlaybackError::fatal(format!(
            "Output device '{wanted}' was not found. Available output devices: {}. \
             Update audio.output_device in ~/.config/xyrion/config.toml or leave it empty for the default.",
            format_available(&available)
        ))
    })
}

// ===========================================================================
// DSP helpers (mono conversion, resampling, RMS, trimming)
// ===========================================================================

/// Map an RMS value into the orb's `0..=1` level range.
fn rms_to_level(rms: f32) -> f32 {
    if rms.is_finite() {
        (rms * LEVEL_GAIN).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// RMS of a slice of mono samples.
fn rms_slice(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut energy = 0.0f64;
    for &sample in samples {
        energy += (sample as f64) * (sample as f64);
    }
    (energy / samples.len() as f64).sqrt() as f32
}

/// RMS of interleaved multi-channel audio, downmixed by averaging channels per frame.
/// Only complete frames are considered.
fn rms_interleaved(interleaved: &[f32], channels: usize) -> f32 {
    if channels == 0 || interleaved.is_empty() {
        return 0.0;
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return 0.0;
    }
    let mut energy = 0.0f64;
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += interleaved[base + channel];
        }
        let mono = sum / channels as f32;
        energy += (mono as f64) * (mono as f64);
    }
    (energy / frames as f64).sqrt() as f32
}

/// Average interleaved channels down to mono. Only complete frames are kept.
fn downmix_interleaved(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels == 0 || interleaved.is_empty() {
        return Vec::new();
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return Vec::new();
    }
    if channels == 1 {
        return interleaved[..frames].to_vec();
    }
    let mut mono = Vec::with_capacity(frames);
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += interleaved[base + channel];
        }
        mono.push(sum / channels as f32);
    }
    mono
}

/// Resample mono audio between arbitrary sample rates.
///
/// * Downsampling: box-filter decimation — each output sample is the average of the
///   input span it covers, which suppresses aliasing before samples are dropped.
/// * Upsampling: linear interpolation between neighbouring input samples.
///
/// An empty/zero-rate input yields an empty vector. A non-empty input always yields
/// at least one output sample.
fn resample_audio(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * (to_rate as f64) / (from_rate as f64))
        .round()
        .max(1.0) as usize;

    if to_rate < from_rate {
        let step = from_rate as f64 / to_rate as f64;
        let mut out = Vec::with_capacity(out_len);
        for index in 0..out_len {
            let start = index as f64 * step;
            let end = ((index + 1) as f64 * step).min(input.len() as f64);
            let first = start.floor() as usize;
            let last = (end.ceil() as usize).min(input.len());
            if first >= last || first >= input.len() {
                out.push(0.0);
            } else {
                let sum: f32 = input[first..last].iter().sum();
                out.push(sum / (last - first) as f32);
            }
        }
        out
    } else {
        let ratio = from_rate as f64 / to_rate as f64;
        let last_index = input.len() - 1;
        let mut out = Vec::with_capacity(out_len);
        for index in 0..out_len {
            let position = index as f64 * ratio;
            let lower = position.floor() as usize;
            if lower >= last_index {
                out.push(input[last_index]);
            } else {
                let fraction = (position - lower as f64) as f32;
                let a = input[lower];
                let b = input[lower + 1];
                out.push(a + (b - a) * fraction);
            }
        }
        out
    }
}

/// Trim leading and trailing near-silence, keeping a short pre/post roll so word
/// onsets and tails are not clipped. `threshold` is an RMS value; frames are 20 ms.
/// Returns the input unchanged when no frame exceeds the threshold.
fn trim_near_silence(input: &[f32], sample_rate: u32, threshold: f32) -> Vec<f32> {
    if input.is_empty() || sample_rate == 0 {
        return input.to_vec();
    }
    let frame_len = ((sample_rate as usize) / 50).max(1); // 20 ms
    let threshold = if threshold.is_finite() {
        threshold.clamp(0.001, 1.0)
    } else {
        0.005
    };

    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    for (index, frame) in input.chunks(frame_len).enumerate() {
        if frame.is_empty() {
            continue;
        }
        if rms_slice(frame) > threshold {
            if first.is_none() {
                first = Some(index);
            }
            last = Some(index);
        }
    }
    let (Some(first), Some(last)) = (first, last) else {
        return input.to_vec();
    };

    let pre_roll = (sample_rate as usize) / 10; // 100 ms
    let post_roll = (sample_rate as usize) * 15 / 100; // 150 ms
    let start = first.saturating_mul(frame_len).saturating_sub(pre_roll);
    let end = ((last + 1) * frame_len + post_roll).min(input.len());
    if start < end {
        input[start..end].to_vec()
    } else {
        input.to_vec()
    }
}

fn normalize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

/// Keep at most the last `max` characters (adding a leading ellipsis when cut). Used for
/// child-process stderr, where the actual error is at the end of a Python traceback or
/// argparse message.
fn tail_chars(text: &str, max: usize) -> String {
    let text = text.trim();
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(chars[chars.len() - max..].iter());
    out
}

// ===========================================================================
// Recording
// ===========================================================================

/// Auto-stop decision for one recording poll. Hold-to-talk ignores silence and
/// the normal max_record_ms / no-speech timeouts; only its 60 s safety cap can
/// end it before key release.
fn record_should_stop(
    hold: bool,
    has_speech: bool,
    since_speech_ms: u64,
    elapsed_ms: u64,
    silence_ms: u64,
    max_record_ms: u64,
) -> bool {
    if hold {
        // Hold-to-talk ignores silence and audio.max_record_ms; it ends at
        // the fixed 60 s safety cap.
        return elapsed_ms >= HOLD_MAX_RECORD_MS;
    }
    (has_speech && since_speech_ms >= silence_ms)
        || elapsed_ms >= max_record_ms
        || (!has_speech && elapsed_ms >= NO_SPEECH_TIMEOUT_MS)
}

fn record_utterance_inner(
    shared: &Shared,
    audio: &AudioConfig,
    finish: Option<&AtomicBool>,
    live_tx: Option<mpsc::Sender<Vec<f32>>>,
    hold: bool,
    hold_max_ms: u64,
    dictation: bool,
) -> Result<Vec<f32>, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let label = device_label(&device);
    let supported = device.default_input_config().map_err(|e| {
        format!("Could not read the input configuration of microphone '{label}': {e}")
    })?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 {
        return Err(format!(
            "Microphone '{label}' reported zero channels; cannot record."
        ));
    }
    if input_rate == 0 {
        return Err(format!(
            "Microphone '{label}' reported a zero sample rate; cannot record."
        ));
    }

    // Interleaved f32 samples appended by the audio callback.
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(
        (input_rate as usize)
            .saturating_mul(channels)
            .min(2_000_000),
    )));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("Could not start microphone capture on '{label}': {e}"))?;

    let vad_base = if audio.vad_threshold.is_finite() {
        audio.vad_threshold.clamp(0.001, 1.0)
    } else {
        0.02
    };
    let silence_ms = audio.silence_ms;
    let max_record_ms = audio.max_record_ms;

    let started = Instant::now();
    let mut noise = NoiseTracker::new();
    let mut effective_threshold = noise.threshold(vad_base);
    let mut has_speech = false;
    let mut last_speech = started;
    let mut processed = 0usize;
    let mut last_measured_rms = 0.0f32;
    let mut smoothed_level = 0.0f32;
    let mut loop_error: Option<String> = None;
    let mut finish_requested = false;

    // The loop yields `true` when `shared.cancel` requested cancellation.
    let cancelled: bool = loop {
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));

        // Snapshot the new samples since the previous poll and compute their RMS.
        let (new_rms, total, new_samples) = {
            let guard = interleaved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let total = guard.len();
            let start = processed.min(total);
            let rms = rms_interleaved(&guard[start..total], channels);
            let fresh = guard[start..total].to_vec();
            (rms, total, fresh)
        };
        let got_new = total > processed;
        processed = total;
        // v0.13: tee fresh audio into the Gemini Live stream. Chunks are short
        // (~40 ms input); the live module accumulates 100 ms PCM frames. This
        // does not affect VAD, trimming, or the batch fallback samples.
        if let Some(tx) = live_tx.as_ref() {
            if !new_samples.is_empty() {
                let mono = downmix_interleaved(&new_samples, channels);
                if !mono.is_empty() {
                    let chunk = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
                    if !chunk.is_empty() {
                        let _ = tx.send(chunk);
                    }
                }
            }
        }

        let now = Instant::now();
        let elapsed = now.duration_since(started);

        // Speech detection uses only freshly arrived samples, so a stalled callback can
        // never keep resetting `last_speech`. Ambient noise raises the effective
        // threshold above the configured minimum.
        if got_new {
            if noise.is_calibrating() {
                if noise.calibrate(new_rms) {
                    effective_threshold = noise.threshold(vad_base);
                    // Speech may have started inside the calibration window; the
                    // captured buffer has it, so mark speech and let the silence
                    // timer run from here.
                    if noise.calibration_peak() > effective_threshold {
                        has_speech = true;
                        last_speech = now;
                    }
                    if record_debug() {
                        eprintln!(
                            "xyrion record: calibrated noise={:.4} threshold={:.4} peak={:.4} speech={} after {}ms",
                            noise.value.unwrap_or(0.0),
                            effective_threshold,
                            noise.calibration_peak(),
                            has_speech,
                            elapsed.as_millis()
                        );
                    }
                } else {
                    effective_threshold = noise.threshold(vad_base);
                }
            } else if !has_speech {
                noise.observe_ambient(new_rms);
                effective_threshold = noise.threshold(vad_base);
            }
        }
        if got_new && !noise.is_calibrating() && new_rms > effective_threshold {
            has_speech = true;
            last_speech = now;
        }

        // Smooth the orb level; between callbacks hold the last RMS (gently decaying)
        // instead of dropping to zero, which would make the orb flicker on devices with
        // long callback periods.
        if got_new {
            last_measured_rms = new_rms;
        } else {
            last_measured_rms *= 0.85;
        }
        let target = rms_to_level(last_measured_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            break true;
        }
        // "Finish listening" (Enter/Send while still listening): stop capturing but
        // keep the audio we already have; the caller transcribes & sends it.
        if finish.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            finish_requested = true;
            break false;
        }

        // Fatal stream errors are recorded by the error callback.
        let fatal = stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            loop_error = Some(err);
            break false;
        }

        let stop = if dictation {
            elapsed.as_millis() as u64 >= hold_max_ms
        } else {
            record_should_stop(
                hold,
                has_speech,
                now.duration_since(last_speech).as_millis() as u64,
                elapsed.as_millis() as u64,
                silence_ms,
                max_record_ms,
            )
        };
        if stop {
            break false;
        }
    };

    // Stop capture before taking the buffer so no callback can append afterwards.
    drop(stream);
    let interleaved_data = {
        let mut guard = interleaved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    };

    if record_debug() {
        eprintln!(
            "xyrion record: stop cancelled={} finish={} speech={} elapsed={}ms samples={} threshold={:.4}",
            cancelled,
            finish_requested,
            has_speech,
            started.elapsed().as_millis(),
            interleaved_data.len(),
            effective_threshold
        );
    }
    if let Some(err) = loop_error {
        return Err(format!("Microphone capture on '{label}' failed: {err}"));
    }
    // `finish_requested` only shortens a recording that already contains speech;
    // pressing Enter on a silent recording must not transcribe ambient noise.
    // Dictation keeps its audio regardless of VAD so the Live/batch fallback
    // still gets everything that was said.
    if cancelled || (!has_speech && !dictation) {
        return Ok(Vec::new());
    }

    // Downmix, resample to 16 kHz and trim near-silence.
    let mono = downmix_interleaved(&interleaved_data, channels);
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
    if mono_16k.is_empty() {
        return Ok(Vec::new());
    }
    let trim_threshold = (effective_threshold * 0.55).max(0.006);
    let trimmed = trim_near_silence(&mono_16k, TARGET_SAMPLE_RATE, trim_threshold);
    if trimmed.len() < MIN_UTTERANCE_SAMPLES && !dictation {
        return Ok(Vec::new());
    }
    Ok(trimmed)
}

/// Build the capture stream for the device's native sample format, converting every
/// sample to `f32` in the callback.
fn build_input_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    sink: Arc<Mutex<Vec<f32>>>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String> {
    match format {
        SampleFormat::F32 => build_input::<f32>(device, config, sink, err_slot),
        SampleFormat::F64 => build_input::<f64>(device, config, sink, err_slot),
        SampleFormat::I8 => build_input::<i8>(device, config, sink, err_slot),
        SampleFormat::I16 => build_input::<i16>(device, config, sink, err_slot),
        SampleFormat::I24 => build_input::<cpal::I24>(device, config, sink, err_slot),
        SampleFormat::I32 => build_input::<i32>(device, config, sink, err_slot),
        SampleFormat::I64 => build_input::<i64>(device, config, sink, err_slot),
        SampleFormat::U8 => build_input::<u8>(device, config, sink, err_slot),
        SampleFormat::U16 => build_input::<u16>(device, config, sink, err_slot),
        SampleFormat::U24 => build_input::<cpal::U24>(device, config, sink, err_slot),
        SampleFormat::U32 => build_input::<u32>(device, config, sink, err_slot),
        other => Err(format!(
            "Unsupported microphone sample format '{other}'. Set a different audio.input_device."
        )),
    }
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    sink: Arc<Mutex<Vec<f32>>>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let error_callback = make_stream_error_callback(err_slot);
    let data_callback = move |input: &[T], _: &cpal::InputCallbackInfo| {
        let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend(input.iter().map(|sample| f32::from_sample(*sample)));
    };
    device
        .build_input_stream::<T, _, _>(config.clone(), data_callback, error_callback, None)
        .map_err(|e| format!("Could not open microphone stream: {e}"))
}

/// Error callback shared by input and output streams. Transient events (xruns, denied
/// real-time promotion, automatic device rerouting) are ignored; everything else is
/// stored so the watcher loop can abort and fall back / report.
fn make_stream_error_callback(
    slot: Arc<Mutex<Option<String>>>,
) -> impl FnMut(cpal::Error) + Send + 'static {
    move |err: cpal::Error| {
        use cpal::ErrorKind;
        if matches!(
            err.kind(),
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
        ) {
            return;
        }
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(err.to_string());
        }
    }
}

// ===========================================================================
// Speech-to-text (whisper-rs)
// ===========================================================================

type WhisperCache = Mutex<HashMap<PathBuf, Arc<WhisperContext>>>;

/// Loaded Whisper contexts keyed by (canonical) model path. `WhisperContext` is
/// `Send + Sync` in whisper-rs 0.16 (the inner context is an `Arc`), so contexts can
/// be shared between calls/threads; each transcription creates its own state.
static WHISPER_CONTEXTS: OnceLock<WhisperCache> = OnceLock::new();

/// whisper.cpp's logging is redirected through whisper-rs' hooks once. Debug builds
/// of `whisper-rs-sys` compile whisper.cpp with `WHISPER_DEBUG`, which dumps every
/// decoder token to stderr and slows transcription; with neither `log_backend` nor
/// `tracing_backend` enabled the hooks simply silence that output. Error paths in
/// this module return human-readable messages, so nothing useful is hidden.
static WHISPER_LOGGING: Once = Once::new();

fn init_whisper_logging() {
    WHISPER_LOGGING.call_once(whisper_rs::install_logging_hooks);
}

fn whisper_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8) as i32
}

fn whisper_context_for(path: &Path) -> Result<Arc<WhisperContext>, String> {
    init_whisper_logging();
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let cache = WHISPER_CONTEXTS.get_or_init(|| Mutex::new(HashMap::new()));

    {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(context) = guard.get(&key) {
            return Ok(context.clone());
        }
    }

    // Load outside the lock so a slow first load does not block other model paths.
    let loaded = WhisperContext::new_with_params(&key, WhisperContextParameters::default())
        .map_err(|e| {
            format!(
                "Failed to load Whisper STT model at {}: {e}",
                path.display()
            )
        })?;
    let loaded = Arc::new(loaded);

    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Another thread may have finished loading the same model meanwhile; keep one.
    if let Some(existing) = guard.get(&key) {
        return Ok(existing.clone());
    }
    guard.insert(key, loaded.clone());
    Ok(loaded)
}

fn transcribe_inner(
    paths: &AppPaths,
    voice: &VoiceConfig,
    samples: &[f32],
) -> Result<String, String> {
    let model_path = stt_model_path(paths, voice);
    if !model_path.is_file() {
        let default_name = paths
            .default_stt_model()
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("ggml-small-q5_1.bin")
            .to_string();
        return Err(format!(
            "STT model not found at {}. Run ./install.sh or download {default_name} into ~/.local/share/xyrion/models/.",
            model_path.display()
        ));
    }
    if samples.is_empty() {
        return Ok(String::new());
    }

    // Whisper expects 16 kHz mono f32 in [-1, 1]. Sanitize so a stray NaN/inf or a
    // slightly over-driven resampled sample cannot poison the decoder.
    let audio: Vec<f32> = samples
        .iter()
        .map(|&sample| {
            if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    if audio.len() < 800 {
        // < 50 ms: nothing Whisper could meaningfully transcribe.
        return Ok(String::new());
    }

    let context = whisper_context_for(&model_path)?;
    let mut state = context
        .create_state()
        .map_err(|e| format!("Failed to create Whisper decoder state: {e}"))?;

    let language = voice.stt_language.trim().to_string();
    // `best_of: 1` keeps the temperature-fallback path cheap (greedy decoding at
    // temperature 0 always uses one decoder; with higher fallback temperatures a
    // larger `best_of` would run that many decoders in parallel for no real gain).
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(whisper_threads());
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_single_segment(true);

    if language.is_empty() || language.eq_ignore_ascii_case("auto") {
        // `set_language(None)` makes whisper.cpp auto-detect the language and then
        // continue transcribing. Do NOT also call `set_detect_language(true)`:
        // in whisper.cpp that flag means "detect the language and return immediately",
        // which would silently produce an empty transcript.
        params.set_language(None);
    } else {
        params.set_language(Some(language.as_str()));
    }

    let prompt = voice.stt_initial_prompt.trim();
    if !prompt.is_empty() {
        // NUL bytes would make whisper-rs panic when building the C string.
        let prompt = prompt.replace('\0', " ");
        params.set_initial_prompt(&prompt);
    }

    state
        .full(params, &audio)
        .map_err(|e| format!("Whisper transcription failed: {e}"))?;

    let segment_count = state.full_n_segments();
    let mut parts: Vec<String> = Vec::new();
    for index in 0..segment_count {
        let Some(segment) = state.get_segment(index) else {
            continue;
        };
        let text = segment
            .to_str_lossy()
            .map_err(|e| format!("Failed to read Whisper transcript segment {index}: {e}"))?;
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }

    // Join segments and normalise whitespace; the backend receives clean single-line text.
    let joined = parts.join(" ");
    Ok(joined.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ===========================================================================
// Text-to-speech (Piper + playback)
// ===========================================================================

/// Temporary file that removes itself on drop (every `speak` exit path, including
/// errors and panics).
struct TempPath(PathBuf);

impl TempPath {
    fn new(prefix: &str, extension: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "{prefix}-{}-{nanos}-{counter}.{extension}",
            std::process::id()
        );
        Self(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Cached playback state shared with the audio callback: mono samples (already
/// resampled to the device rate and scaled by `voice.volume`) plus the cursor.
struct PlaybackState {
    samples: Vec<f32>,
    pos: usize,
    /// `true` once no more samples will be appended: static playback sets it up
    /// front, streaming playback only when the producer has finished. Until then
    /// `pos >= samples.len()` just means the callback outputs silence while the
    /// next chunk is still downloading; it does not signal completion.
    finished: bool,
}

enum PlaybackOutcome {
    /// Playback ran to completion (including the drain grace period).
    Completed,
    /// `shared.cancel` fired; playback was stopped promptly.
    Cancelled,
}

/// Error from the cpal playback path. `allow_fallback` says whether an external player
/// (`pw-play`, ...) should be tried; a configured-but-missing output device is fatal
/// so a typo in the settings cannot silently play through a different sink.
struct PlaybackError {
    message: String,
    allow_fallback: bool,
}

impl PlaybackError {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            allow_fallback: false,
        }
    }

    fn recoverable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            allow_fallback: true,
        }
    }
}

fn piper_missing_message(binary: &str) -> String {
    let requested = binary.trim();
    let requested = if requested.is_empty() {
        "piper"
    } else {
        requested
    };
    format!(
        "Piper TTS binary '{requested}' was not found. Searched {PIPER_SEARCH_HINT}. \
         Run ./install.sh or set voice.tts_binary in ~/.config/xyrion/config.toml."
    )
}

fn tts_model_missing_message(model: &Path) -> String {
    format!(
        "TTS model not found at {}. Run ./install.sh or place a Piper voice (.onnx and matching .onnx.json) in ~/.local/share/xyrion/models/piper/ and set voice.tts_model in ~/.config/xyrion/config.toml.",
        model.display()
    )
}

fn companion_config_path(model: &Path) -> PathBuf {
    let mut path = model.as_os_str().to_os_string();
    path.push(".json");
    PathBuf::from(path)
}

/// Piper needs a `.onnx.json` config next to the `.onnx` model. Used only to enrich
/// error messages; normal synthesis lets Piper itself decide.
fn piper_missing_config_hint(model: &Path) -> Option<String> {
    let config = companion_config_path(model);
    if config.is_file() {
        None
    } else {
        Some(format!(
            "Piper voice config '{}' is missing next to the model; the .onnx file needs a matching .onnx.json in the same folder.",
            config.display()
        ))
    }
}

fn speak_inner(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    text: &str,
    language: &str,
) -> Result<(), String> {
    // NUL bytes cannot go through TTS text handling safely; other control
    // characters are left to the engine's text normalizer.
    let clean_text = text.replace('\0', " ");
    let clean_text = clean_text.trim();
    if clean_text.is_empty() {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }

    // v0.14: walk `voice.tts_order` (default edge → google → piper). A provider is
    // skipped only when it failed before producing any audio; once audio reached the
    // device, a later failure ends the reply instead of speaking it a second time.
    let started = Instant::now();
    let chain = resolve_chain(voice, paths, language);
    if chain.is_empty() {
        return Err(
            "No TTS provider is configured (voice.tts_order is empty). Set it to e.g. \
             \"edge,google,piper\"."
                .into(),
        );
    }
    let total = chain.len();
    let mut failures: Vec<String> = Vec::new();

    for (index, resolved) in chain.iter().enumerate() {
        if is_cancelled(shared) {
            return Ok(());
        }
        let provider = resolved.provider();
        let voice_label = resolved.describe();
        let attempt = provider_attempt(shared, paths, voice, audio, clean_text, language, resolved);
        match attempt.outcome {
            Ok(()) => {
                if tts_debug() {
                    eprintln!(
                        "xyrion tts: provider {} produced audio (+{}ms, {}, {}/{})",
                        provider.as_str(),
                        started.elapsed().as_millis(),
                        voice_label,
                        index + 1,
                        total
                    );
                }
                // Keep the v0.12 info toast when the local Piper voice rescued a reply
                // that an online provider could not speak.
                if index > 0 && provider == TtsProvider::Piper {
                    crate::state::with_shared(shared, |s| {
                        s.toast("TTS online gagal; beralih ke suara lokal Piper", false);
                    });
                }
                return Ok(());
            }
            Err(err) => {
                if is_cancelled(shared) {
                    return Ok(());
                }
                log_provider_failure(paths, provider, &voice_label, &err);
                failures.push(format!(
                    "{} {}: {err}",
                    provider_label(provider),
                    voice_label
                ));
                if attempt.played {
                    // Audio already played: replaying the reply through the next
                    // provider would double-speak it, so surface the failure instead.
                    let message = format!(
                        "{} playback failed after audio started; not replaying the reply \
                         through another provider: {err}",
                        provider_label(provider)
                    );
                    if tts_debug() {
                        eprintln!("xyrion tts: {message}");
                    }
                    crate::backend::log_tool_error(paths, "tts-fallback-failed", &message);
                    return Err(message);
                }
                if !should_try_next(attempt.played, index + 1) {
                    break;
                }
                if tts_debug() {
                    eprintln!(
                        "xyrion tts: provider {} failed before audio started ({}): {err}; trying the next provider",
                        provider.as_str(),
                        voice_label
                    );
                }
            }
        }
    }

    let combined = format!("Semua provider TTS gagal — {}", failures.join(" | "));
    crate::backend::log_tool_error(paths, "tts-fallback-failed", &combined);
    Err(combined)
}

/// One provider attempt inside [`speak_inner`]'s chain walk.
struct ProviderAttempt {
    /// `Err` means this provider could not speak the text.
    outcome: Result<(), String>,
    /// `true` once audio from this provider reached the output device. A failure
    /// after that point stops the chain so the reply is never spoken twice.
    ///
    /// The streaming providers report this exactly: Google through
    /// [`GoogleSpeakError::played`] (from the streaming playback attempt, which
    /// knows how many samples the device consumed) and Edge by contract — its
    /// `Err` means the *first* chunk failed, because a failure after audio started
    /// is reported as `Ok(())`. Piper synthesises the whole reply to a WAV before
    /// playing it, so an `Err` there means nothing was audible.
    played: bool,
}

/// Whether the chain should move on to the next provider.
///
/// Retrying is only safe while nothing has been spoken: once any audio played, the
/// next provider must not repeat the reply. `attempted` is the number of providers
/// already tried (always at least 1 while walking a chain).
fn should_try_next(played: bool, attempted: usize) -> bool {
    !played && attempted > 0
}

/// Run one resolved voice and report whether it produced audio.
fn provider_attempt(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    language: &str,
    resolved: &ResolvedVoice,
) -> ProviderAttempt {
    match resolved {
        ResolvedVoice::Piper(model) => ProviderAttempt {
            outcome: speak_piper(shared, voice, audio, clean_text, model),
            played: false,
        },
        ResolvedVoice::Google(fixed_lang) => {
            let google_lang = google_language_for(fixed_lang.as_deref(), language);
            match speak_google(shared, paths, voice, audio, clean_text, &google_lang) {
                Ok(()) => ProviderAttempt {
                    outcome: Ok(()),
                    played: true,
                },
                Err(err) => ProviderAttempt {
                    played: err.played,
                    outcome: Err(err.message),
                },
            }
        }
        ResolvedVoice::Edge(name) => ProviderAttempt {
            outcome: speak_edge(shared, paths, voice, audio, clean_text, name),
            played: false,
        },
    }
}

/// Short user-facing provider name for errors and debug lines.
fn provider_label(provider: TtsProvider) -> &'static str {
    match provider {
        TtsProvider::Edge => "Edge TTS",
        TtsProvider::Google => "Google TTS",
        TtsProvider::Piper => "Piper TTS",
    }
}

/// Record a per-provider failure in the backend error log, keeping the v0.13 keys
/// (`tts-edge-failed`, `tts-google-failed`) so existing logs/greps keep working.
fn log_provider_failure(paths: &AppPaths, provider: TtsProvider, voice_label: &str, err: &str) {
    let kind = match provider {
        TtsProvider::Edge => "tts-edge-failed",
        TtsProvider::Google => "tts-google-failed",
        // Piper was already logged through the combined `tts-fallback-failed`
        // entry; keep the error log free of a new key.
        TtsProvider::Piper => return,
    };
    crate::backend::log_tool_error(paths, kind, &format!("{voice_label}: {err}"));
}

fn speak_piper(
    shared: &Shared,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    model: &Path,
) -> Result<(), String> {
    // --- Resolve the pipeline -------------------------------------------------
    let piper =
        find_piper(&voice.tts_binary).ok_or_else(|| piper_missing_message(&voice.tts_binary))?;
    if !model.is_file() {
        return Err(tts_model_missing_message(model));
    }

    // `tts_speed` is a speed multiplier (2.0 = twice as fast). Piper's `--length_scale`
    // is the inverse: larger values lengthen each phoneme and slow speech down.
    let speed = if voice.tts_speed.is_finite() && voice.tts_speed > 0.0 {
        voice.tts_speed
    } else {
        1.0
    };
    let length_scale = if (speed - 1.0).abs() > 0.01 {
        Some((1.0 / speed).clamp(0.25, 4.0))
    } else {
        None
    };

    // --- Synthesise to a temporary WAV ---------------------------------------
    // The guard removes the WAV on every exit path below (including `?` returns).
    let wav = TempPath::new("xyrion-tts", "wav");
    let attempts = piper_attempt_commands(model, wav.path(), length_scale);
    let mut produced = false;
    let mut failure: Option<String> = None;

    for args in &attempts {
        match run_piper_attempt(
            shared,
            &piper,
            args,
            clean_text,
            wav.path(),
            PIPER_SYNTHESIS_TIMEOUT,
        ) {
            Ok(()) => {
                produced = true;
                break;
            }
            Err(PiperAttemptError::Cancelled) => return Ok(()),
            Err(PiperAttemptError::Timeout(message)) => {
                return Err(format!(
                    "TTS synthesis failed: {message}. The Piper voice may be slow to load; check the voice files or try a smaller model."
                ));
            }
            Err(PiperAttemptError::Spawn(message)) => {
                return Err(format!("TTS synthesis failed: {message}"));
            }
            Err(PiperAttemptError::Failed { retryable, detail }) => {
                failure = Some(detail);
                if !retryable {
                    // A real Piper/runtime failure (e.g. missing voice config); retrying
                    // the alternate CLI spelling would only repeat the same error.
                    break;
                }
            }
        }
    }

    if !produced {
        let mut message = format!(
            "TTS synthesis failed: {}.",
            failure.unwrap_or_else(|| "Piper exited without producing audio".to_string())
        );
        if let Some(hint) = piper_missing_config_hint(model) {
            message.push(' ');
            message.push_str(&hint);
        }
        return Err(message);
    }

    if is_cancelled(shared) {
        return Ok(());
    }

    // --- Decode the WAV and play it ------------------------------------------
    let (mono, wav_rate) = decode_wav_mono(wav.path()).map_err(|e| {
        format!(
            "Piper produced an unreadable WAV file at {}: {e}. Run ./install.sh to reinstall Piper.",
            wav.path().display()
        )
    })?;
    if mono.is_empty() || wav_rate == 0 {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    play_mono_with_fallback(
        shared,
        audio,
        wav.path(),
        &mono,
        wav_rate,
        normalize_volume(voice.volume),
    )
}

/// Play already-decoded mono audio through cpal, falling back to an external
/// player (`pw-play`/`paplay`/`aplay`) pointing at `wav_path` when cpal fails.
fn play_mono_with_fallback(
    shared: &Shared,
    audio: &AudioConfig,
    wav_path: &Path,
    mono: &[f32],
    sample_rate: u32,
    volume: f32,
) -> Result<(), String> {
    match play_samples_via_cpal(shared, audio, mono, sample_rate, volume) {
        Ok(PlaybackOutcome::Completed) | Ok(PlaybackOutcome::Cancelled) => Ok(()),
        Err(error) => {
            if !error.allow_fallback {
                return Err(format!("TTS audio playback failed: {}", error.message));
            }
            // cpal could not play (no usable ALSA output stream, busy device, stall, ...):
            // try the external players, which route through PipeWire/PulseAudio directly.
            match play_via_external(shared, wav_path, mono, sample_rate, volume) {
                Ok(()) => Ok(()),
                Err(fallback_error) => Err(format!(
                    "TTS audio playback failed: {} External player fallback also failed: {fallback_error}.",
                    error.message
                )),
            }
        }
    }
}

// ===========================================================================
// Multi-provider voice resolution (Piper local / edge-tts online / Google TTS)
// ===========================================================================

/// One resolved TTS voice (public because [`resolve_chain`] returns a list of
/// them so callers/tests can inspect which voices a chain would use).
pub enum ResolvedVoice {
    Piper(PathBuf),
    Edge(String),
    /// Google Translate TTS. `Some(tl)` is a fixed Google language code
    /// (`google:id-ID` → `id`, `google:en-US` → `en`); `None` is `google:auto`,
    /// which follows the reply language at speak time.
    Google(Option<String>),
}

/// Resolve the single voice `voice.default_voice` / `language_voices` selects
/// (the pre-v0.14 single-provider path). Kept for the resolution tests; actual
/// speech goes through [`resolve_chain`], which resolves one voice per provider.
#[cfg(test)]
fn resolve_voice(voice: &VoiceConfig, paths: &AppPaths, language: &str) -> ResolvedVoice {
    let lang = language.trim().to_ascii_lowercase();
    let short = lang.split(['-', '_']).next().unwrap_or("");
    let mut id = String::new();
    if !lang.is_empty() {
        if let Some(v) = voice.language_voices.get(&lang) {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() && !short.is_empty() {
        if let Some(v) = voice.language_voices.get(short) {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() {
        if let Some(v) = voice.language_voices.get("*") {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() {
        id = voice.default_voice.trim().to_string();
    }
    if id.is_empty() {
        return ResolvedVoice::Piper(tts_model_path(paths, voice));
    }
    parse_voice_id(&id, paths)
}

fn parse_voice_id(id: &str, paths: &AppPaths) -> ResolvedVoice {
    let id = id.trim();
    if let Some(spec) = id.strip_prefix("google:") {
        return parse_google_voice_id(spec);
    }
    if let Some(name) = id.strip_prefix("edge:") {
        return ResolvedVoice::Edge(name.trim().to_string());
    }
    if let Some(name) = id.strip_prefix("piper:") {
        return ResolvedVoice::Piper(piper_voice_path(paths, name));
    }
    // A bare id (absolute/relative path, `~/...`, `*.onnx` or a known voice name)
    // is treated as a Piper voice.
    ResolvedVoice::Piper(piper_voice_path(paths, id))
}

/// Parse the part after `google:`. `auto` (or an empty suffix) follows the reply
/// language; anything else pins a Google Translate `tl` code normalized by
/// [`normalize_google_language`] (`google:id-ID` → `id`, `google:en-US` → `en`,
/// `google:zh-CN` / `google:zh-TW` preserved).
fn parse_google_voice_id(spec: &str) -> ResolvedVoice {
    let spec = spec.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("auto") {
        ResolvedVoice::Google(None)
    } else {
        ResolvedVoice::Google(Some(normalize_google_language(spec)))
    }
}

/// Resolve the ordered provider chain for `language`, sharing the same
/// [`ResolvedVoice`] type the single-provider path (`resolve_voice`) uses.
///
/// The order comes from [`VoiceConfig::effective_tts_order`] (v0.14 default:
/// `edge,google,piper`). Each provider gets a voice for the language being spoken:
///
/// * a `default_voice` pinned to that provider (`edge:…`, `google:…`, `piper:…`)
///   wins, so the user's chosen voice is used wherever its provider is tried;
/// * otherwise a `language_voices` override for the language, when it targets that
///   provider (`language_voices = { en = "edge:en-US-GuyNeural" }`);
/// * otherwise the provider's language default: [`edge_default_voice`] for Edge,
///   `google:<normalized language>` for Google, and the configured Piper model
///   (`tts_model`, else the default model) for Piper.
///
/// Providers are never dropped here: a missing binary/model is reported at speak
/// time by that provider, which lets the chain fall through in order.
pub fn resolve_chain(voice: &VoiceConfig, paths: &AppPaths, language: &str) -> Vec<ResolvedVoice> {
    voice
        .effective_tts_order()
        .into_iter()
        .map(|provider| match provider {
            TtsProvider::Edge => ResolvedVoice::Edge(edge_voice_for(voice, language)),
            TtsProvider::Google => google_voice_for(voice, language),
            TtsProvider::Piper => ResolvedVoice::Piper(piper_model_for(voice, paths, language)),
        })
        .collect()
}

/// Raw `language_voices` entry for `language`, using the same precedence as
/// `resolve_voice`: exact tag (`id-id`), then base language (`id`), then `*`.
fn language_voice_id<'a>(voice: &'a VoiceConfig, language: &str) -> Option<&'a str> {
    let lang = language.trim().to_ascii_lowercase();
    let short = lang.split(['-', '_']).next().unwrap_or("");
    let mut id = "";
    if !lang.is_empty() {
        if let Some(v) = voice.language_voices.get(&lang) {
            id = v.trim();
        }
    }
    if id.is_empty() && !short.is_empty() {
        if let Some(v) = voice.language_voices.get(short) {
            id = v.trim();
        }
    }
    if id.is_empty() {
        if let Some(v) = voice.language_voices.get("*") {
            id = v.trim();
        }
    }
    (!id.is_empty()).then_some(id)
}

/// The Edge voice for `language` inside the chain: a pinned `edge:` default voice,
/// else a `language_voices` override that targets Edge, else [`edge_default_voice`].
fn edge_voice_for(voice: &VoiceConfig, language: &str) -> String {
    if let Some(name) = pinned_voice_name(voice.default_voice.trim(), "edge:") {
        return name;
    }
    if let Some(id) = language_voice_id(voice, language) {
        if let Some(name) = pinned_voice_name(id, "edge:") {
            return name;
        }
    }
    edge_default_voice(language)
}

/// The Google voice for `language`: a pinned `google:` default voice, else a
/// `language_voices` override that targets Google, else `google:<language>`.
fn google_voice_for(voice: &VoiceConfig, language: &str) -> ResolvedVoice {
    if voice.default_voice.trim().starts_with("google:") {
        return parse_google_voice_id(&voice.default_voice.trim()["google:".len()..]);
    }
    if let Some(id) = language_voice_id(voice, language) {
        if let Some(spec) = id.strip_prefix("google:") {
            return parse_google_voice_id(spec);
        }
    }
    // Same normalization `google:auto` applies at speak time, resolved eagerly for
    // the reply language (unknown/empty languages follow the `id` default).
    ResolvedVoice::Google(Some(normalize_google_language(language)))
}

/// The Piper model path for `language` inside the chain: a `piper:` default voice,
/// a bare Piper voice id/path in `default_voice` (legacy configs), a `piper:`
/// `language_voices` override, else the configured/default model (`tts_model`).
fn piper_model_for(voice: &VoiceConfig, paths: &AppPaths, language: &str) -> PathBuf {
    let default = voice.default_voice.trim();
    if let Some(name) = pinned_voice_name(default, "piper:") {
        return piper_voice_path(paths, &name);
    }
    // A bare id (path, `~/...`, `*.onnx` or voice name) is a Piper voice, exactly as
    // `parse_voice_id` treats it; online ids belong to their own provider.
    if !default.is_empty()
        && !default.starts_with("edge:")
        && !default.starts_with("google:")
        && !default.starts_with("piper:")
    {
        if let ResolvedVoice::Piper(model) = parse_voice_id(default, paths) {
            return model;
        }
    }
    if let Some(id) = language_voice_id(voice, language) {
        if let Some(name) = pinned_voice_name(id, "piper:") {
            return piper_voice_path(paths, &name);
        }
    }
    tts_model_path(paths, voice)
}

/// Trimmed voice name after `prefix`, when non-empty.
fn pinned_voice_name(id: &str, prefix: &str) -> Option<String> {
    let name = id.strip_prefix(prefix)?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

impl ResolvedVoice {
    /// The provider this voice belongs to (used for logging and chains).
    fn provider(&self) -> TtsProvider {
        match self {
            ResolvedVoice::Piper(_) => TtsProvider::Piper,
            ResolvedVoice::Edge(_) => TtsProvider::Edge,
            ResolvedVoice::Google(_) => TtsProvider::Google,
        }
    }

    /// Compact `provider:voice` label for debug/error lines.
    fn describe(&self) -> String {
        match self {
            ResolvedVoice::Piper(model) => format!("piper:{}", model.display()),
            ResolvedVoice::Edge(name) => format!("edge:{name}"),
            ResolvedVoice::Google(Some(lang)) => format!("google:{lang}"),
            ResolvedVoice::Google(None) => "google:auto".to_string(),
        }
    }
}

/// True when `name` should be used verbatim as a path instead of being looked up
/// inside [`AppPaths::piper_voices_dir`].
fn voice_name_is_path(name: &str) -> bool {
    name.starts_with('~') || name.contains('/') || Path::new(name).is_absolute()
}

fn piper_voice_path(paths: &AppPaths, name: &str) -> PathBuf {
    let name = name.trim();
    if voice_name_is_path(name) {
        return crate::config::expand_tilde(name);
    }
    if name.to_ascii_lowercase().ends_with(".onnx") {
        return paths.piper_voices_dir().join(name);
    }
    paths.piper_voices_dir().join(format!("{name}.onnx"))
}

enum PolledCommandError {
    Cancelled,
    Failed(String),
}

/// Run a short-lived helper process (edge-tts / ffmpeg) with timeout and cancel polling.
fn run_polled_command(
    shared: &Shared,
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    label: &str,
) -> Result<(), PolledCommandError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        PolledCommandError::Failed(format!(
            "could not start {label} ({}): {e}",
            program.display()
        ))
    })?;

    // Drain stderr on a helper thread so a chatty edge-tts/ffmpeg can never block on
    // a full pipe while the wait loop polls for exit, timeout and cancellation.
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer);
            String::from_utf8_lossy(&buffer).into_owned()
        })
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PolledCommandError::Failed(format!(
                    "{label} wait failed: {e}"
                )));
            }
        }
        if is_cancelled(shared) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PolledCommandError::Cancelled);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PolledCommandError::Failed(format!(
                "{label} timed out after {}s",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let stderr = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    if !status.success() {
        let detail: String = stderr
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(PolledCommandError::Failed(format!(
            "{label} exited with {status}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Persistent edge-tts helper
// ---------------------------------------------------------------------------
//
// The `edge-tts` CLI is a Python program whose import (~1.5 s here) dominates
// latency: the actual Edge synthesis round-trip is only ~0.5–0.9 s. Keeping one
// Python process alive that imports `edge_tts` once and synthesizes requests
// from stdin removes that startup cost. The CLI remains the fallback whenever
// the helper cannot be started (non-script install, missing module, crash).

const EDGE_BRIDGE_SCRIPT: &str = r#"
import asyncio, json, os, sys
try:
    import edge_tts
except Exception as e:
    print(json.dumps({"ok": False, "error": "import failed: %s" % e}), flush=True)
    raise SystemExit(1)
async def _synth(req):
    text = req.get("text") or ""
    voice = req.get("voice") or ""
    out = req.get("out") or ""
    rate = req.get("rate")  # optional, e.g. "+10%"
    kwargs = {}
    if rate:
        kwargs["rate"] = rate
    comm = edge_tts.Communicate(text, voice, **kwargs)
    # Streaming API: the blocking save() helper stalls (measured 32.31 s once).
    # Writing each audio chunk as it arrives keeps the first audio latency ~1 s.
    with open(out, "wb") as f:
        async for chunk in comm.stream():
            if chunk.get("type") == "audio" and chunk.get("data"):
                f.write(chunk["data"])
                f.flush()
    if not os.path.getsize(out):
        raise RuntimeError("empty audio")
async def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            # One attempt, hard 15 s budget: a stalled socket is reported fast so the
            # Rust side can fall back to the one-shot CLI instead of waiting 20+ s.
            await asyncio.wait_for(_synth(json.loads(line)), timeout=15)
            print(json.dumps({"ok": True}), flush=True)
        except Exception as e:
            print(json.dumps({"ok": False, "error": "%s: %s" % (type(e).__name__, e)}), flush=True)
asyncio.run(main())
"#;

struct EdgeBridge {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<Result<String, String>>,
}

/// One persistent helper process. Guarded by a mutex because TTS requests are
/// serialized anyway; the lock also protects the request/response pairing.
static EDGE_BRIDGE: Mutex<Option<EdgeBridge>> = Mutex::new(None);

fn tts_debug() -> bool {
    std::env::var("XYRION_TTS_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Resolve the Python interpreter from an `edge-tts` script's shebang (uv/pipx
/// installs put it in a dedicated venv). Returns `None` for non-Python launchers
/// (shell wrappers, binaries) so we go straight to the CLI fallback instead of
/// feeding Python code to the wrong interpreter.
fn edge_python_for(edge_bin: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(edge_bin).unwrap_or_else(|_| edge_bin.to_path_buf());
    let content = fs::read_to_string(&resolved).ok()?;
    let first = content.lines().next()?;
    let shebang = first.strip_prefix("#!")?.trim();
    let parts: Vec<&str> = shebang.split_whitespace().collect();
    let (prog, extra) = (parts.first()?, parts.get(1).copied());
    let name = Path::new(prog).file_name()?.to_string_lossy();
    let is_python = |s: &str| {
        let base = Path::new(s)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        base.starts_with("python")
    };
    if name == "env" || name.starts_with("env") {
        // Skip `env -S` style flags to find the interpreter token.
        let py = parts
            .iter()
            .skip(1)
            .find(|p| !p.starts_with('-'))
            .copied()?;
        if !is_python(py) {
            return None;
        }
        return find_in_path(py).or_else(|| Some(PathBuf::from(py)));
    }
    let _ = extra;
    if !is_python(prog) {
        return None;
    }
    Some(PathBuf::from(prog))
}

/// Budget for one helper request. The helper makes a single attempt with a 15 s
/// `asyncio.wait_for` timeout; this leaves a little slack for reading the reply.
/// One sentence chunk (~180 chars, ~0.4–0.8 s of synthesis) never gets close.
const EDGE_HELPER_TIMEOUT: Duration = Duration::from_secs(15);
/// Budget for the one-shot `edge-tts` CLI fallback. It is tried whenever the
/// helper failed (including a timeout): with short per-sentence chunks the CLI's
/// Python import cost is acceptable, and a stuck helper must not lose the reply.
const EDGE_CLI_TIMEOUT: Duration = Duration::from_secs(15);

fn spawn_edge_bridge(python: &Path) -> Result<EdgeBridge, String> {
    let mut child = Command::new(python)
        .args(["-u", "-c", EDGE_BRIDGE_SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "could not start edge-tts helper ({}): {e}",
                python.display()
            )
        })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "edge-tts helper has no stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "edge-tts helper has no stdout".to_string())?;
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    std::thread::Builder::new()
        .name("xyrion-edge-reader".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err("edge-tts helper exited".into()));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(line.trim_end().to_string())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("edge-tts helper read failed: {e}")));
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("could not start edge-tts reader thread: {e}"))?;
    Ok(EdgeBridge { child, stdin, rx })
}

fn ensure_edge_bridge(python: &Path) -> Result<(), String> {
    let mut guard = EDGE_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    let alive = guard
        .as_mut()
        .map(|b| b.child.try_wait().ok().flatten().is_none())
        .unwrap_or(false);
    if alive {
        return Ok(());
    }
    *guard = None;
    *guard = Some(spawn_edge_bridge(python)?);
    Ok(())
}

/// Synthesize with the persistent helper. `Err(Cancelled)` means the caller
/// asked to stop; `Err(Failed)` lets `speak_edge` fall back to the CLI.
///
/// `shared` is `None` for the prewarm request: there is no session to cancel and
/// nothing to interrupt, so the recv loop simply waits out the timeout.
fn edge_bridge_synth(
    shared: Option<&Shared>,
    python: &Path,
    voice: &str,
    text: &str,
    rate: &str,
    out: &Path,
    timeout: Duration,
) -> Result<(), PolledCommandError> {
    let req = serde_json::json!({
        "voice": voice,
        "text": text,
        "out": out.to_string_lossy(),
        "rate": rate,
    });
    let mut guard = EDGE_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    let alive = guard
        .as_mut()
        .map(|b| b.child.try_wait().ok().flatten().is_none())
        .unwrap_or(false);
    if !alive {
        *guard = None;
        match spawn_edge_bridge(python) {
            Ok(b) => *guard = Some(b),
            Err(e) => return Err(PolledCommandError::Failed(e)),
        }
    }
    let bridge = guard.as_mut().expect("bridge just ensured");
    let write_result = writeln!(bridge.stdin, "{req}").and_then(|_| bridge.stdin.flush());
    if let Err(e) = write_result {
        *guard = None;
        return Err(PolledCommandError::Failed(format!(
            "edge-tts helper write failed: {e}"
        )));
    }
    let started = Instant::now();
    loop {
        match bridge.rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(line)) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&line);
                match parsed {
                    Ok(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => {
                        return Ok(());
                    }
                    Ok(v) => {
                        let err = v
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("unknown error")
                            .to_string();
                        // The helper loop stays alive after a failed synthesis (it already
                        // retried transient service errors), so the next spoken reply can
                        // reuse the warm process. Import failures are fatal to the helper.
                        if err.starts_with("import failed") {
                            *guard = None;
                        }
                        return Err(PolledCommandError::Failed(format!(
                            "edge-tts helper error: {err}"
                        )));
                    }
                    Err(e) => {
                        *guard = None;
                        return Err(PolledCommandError::Failed(format!(
                            "edge-tts helper returned invalid JSON: {e}"
                        )));
                    }
                }
            }
            Ok(Err(e)) => {
                *guard = None;
                return Err(PolledCommandError::Failed(e));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if shared.is_some_and(is_cancelled) {
                    if let Some(mut b) = guard.take() {
                        let _ = b.child.kill();
                        let _ = b.child.wait();
                    }
                    return Err(PolledCommandError::Cancelled);
                }
                if started.elapsed() >= timeout {
                    if let Some(mut b) = guard.take() {
                        let _ = b.child.kill();
                        let _ = b.child.wait();
                    }
                    return Err(PolledCommandError::Failed(format!(
                        "edge-tts helper timed out after {}s",
                        timeout.as_secs()
                    )));
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                *guard = None;
                return Err(PolledCommandError::Failed(
                    "edge-tts helper disconnected".into(),
                ));
            }
        }
    }
}

/// Maximum characters per Edge TTS helper request. Edge tolerates long input,
/// but short chunks are what makes streaming possible: the first sentence is
/// synthesized and played while the rest is still being synthesized.
const EDGE_TTS_MAX_CHARS: usize = 180;
/// Edge returns 24 kHz mono MP3; ffmpeg resamples every chunk to this rate.
const EDGE_TTS_SAMPLE_RATE: u32 = 22_050;
/// Budget for ffmpeg decoding one chunk (measured 0.17–0.18 s warm).
const EDGE_TTS_DECODE_TIMEOUT: Duration = Duration::from_secs(15);

/// Convert `voice.tts_speed` into the Edge TTS `rate` string.
///
/// Edge takes a percentage delta from normal speed (`"+0%"`, `"+10%"`, `"-10%"`).
/// The speed multiplier is clamped to 0.5..=2.0 and rounded to whole percent, so
/// `1.0 → "+0%"`, `1.1 → "+10%"`, `0.9 → "-10%"`, `2.0 → "+100%"`.
fn edge_rate_for_speed(speed: f32) -> String {
    let speed = if speed.is_finite() && speed > 0.0 {
        speed.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let pct = ((speed - 1.0) * 100.0).round() as i32;
    format!("{pct:+}%")
}

/// Chunks for Edge TTS (<= [`EDGE_TTS_MAX_CHARS`] chars each).
fn split_edge_tts_chunks(text: &str) -> Vec<String> {
    split_tts_chunks(text, EDGE_TTS_MAX_CHARS)
}

/// One decoded Edge chunk: mono samples at `rate` plus timing metadata for the
/// `XYRION_TTS_DEBUG` log lines.
struct EdgeChunkAudio {
    chars: usize,
    samples: Vec<f32>,
    rate: u32,
    synth_ms: u128,
    decode_ms: u128,
    ready_at_ms: u128,
}

enum EdgeChunkMsg {
    Audio(EdgeChunkAudio),
    Failed {
        index: usize,
        chars: usize,
        error: String,
    },
}

/// A chunk failure observed after playback already started.
struct EdgeChunkFailure {
    index: usize,
    chars: usize,
    error: String,
}

/// Synthesise one sentence chunk into `mp3`.
///
/// Order: persistent helper → one-shot `edge-tts` CLI. The CLI is always tried
/// when the helper fails (including a timeout): chunks are short, so the CLI's
/// import cost is cheap compared to losing the reply. Only a missing Python
/// interpreter skips the helper (the CLI is the only option then).
fn edge_synth_chunk(
    shared: &Shared,
    edge_bin: &Path,
    python: Option<&Path>,
    edge_voice: &str,
    rate: &str,
    text: &str,
    mp3: &Path,
) -> Result<(), PolledCommandError> {
    let _ = fs::remove_file(mp3);
    let mut bridge_failure: Option<String> = None;
    if let Some(py) = python {
        match edge_bridge_synth(
            Some(shared),
            py,
            edge_voice,
            text,
            rate,
            mp3,
            EDGE_HELPER_TIMEOUT,
        ) {
            Ok(()) => return Ok(()),
            Err(PolledCommandError::Cancelled) => return Err(PolledCommandError::Cancelled),
            Err(PolledCommandError::Failed(e)) => {
                if tts_debug() {
                    eprintln!("xyrion tts: edge helper failed ({e}); trying edge-tts CLI");
                }
                bridge_failure = Some(e);
            }
        }
    }

    let txt = TempPath::new("xyrion-edge", "txt");
    fs::write(txt.path(), text)
        .map_err(|e| PolledCommandError::Failed(format!("could not write edge-tts text: {e}")))?;
    let _ = fs::remove_file(mp3);
    let edge_args: Vec<OsString> = vec![
        "-v".into(),
        edge_voice.into(),
        "-f".into(),
        txt.path().as_os_str().to_os_string(),
        "--write-media".into(),
        mp3.as_os_str().to_os_string(),
        "--rate".into(),
        rate.into(),
        "--no-progress".into(),
    ];
    match run_polled_command(shared, edge_bin, &edge_args, EDGE_CLI_TIMEOUT, "edge-tts") {
        Ok(()) => Ok(()),
        Err(PolledCommandError::Cancelled) => Err(PolledCommandError::Cancelled),
        Err(PolledCommandError::Failed(e)) => {
            let detail = match bridge_failure {
                Some(bridge) => format!("helper: {bridge}; CLI: {e}"),
                None => format!("CLI: {e}"),
            };
            Err(PolledCommandError::Failed(detail))
        }
    }
}

/// Fetch + decode one Edge chunk: helper/CLI MP3 → temp file → ffmpeg mono WAV →
/// samples. Runs on the producer thread, never after the first audio started.
fn edge_chunk_audio(
    shared: &Shared,
    edge_bin: &Path,
    python: Option<&Path>,
    ffmpeg: &Path,
    edge_voice: &str,
    rate: &str,
    text: &str,
    started: Instant,
) -> Result<EdgeChunkAudio, PolledCommandError> {
    let chunk_started = Instant::now();
    let mp3 = TempPath::new("xyrion-edge", "mp3");
    let wav = TempPath::new("xyrion-edge", "wav");
    edge_synth_chunk(shared, edge_bin, python, edge_voice, rate, text, mp3.path())?;
    let synth_ms = chunk_started.elapsed().as_millis();
    if is_cancelled(shared) {
        return Err(PolledCommandError::Cancelled);
    }
    let written = fs::metadata(mp3.path())
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    if !written {
        return Err(PolledCommandError::Failed(format!(
            "edge-tts produced no audio for voice '{edge_voice}'"
        )));
    }

    let decode_started = Instant::now();
    let ff_args: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        mp3.path().as_os_str().to_os_string(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        EDGE_TTS_SAMPLE_RATE.to_string().into(),
        "-f".into(),
        "wav".into(),
        wav.path().as_os_str().to_os_string(),
    ];
    match run_polled_command(shared, ffmpeg, &ff_args, EDGE_TTS_DECODE_TIMEOUT, "ffmpeg") {
        Ok(()) => {}
        Err(PolledCommandError::Cancelled) => return Err(PolledCommandError::Cancelled),
        Err(PolledCommandError::Failed(e)) => {
            return Err(PolledCommandError::Failed(format!(
                "ffmpeg could not decode edge-tts audio: {e}"
            )));
        }
    }
    let (samples, chunk_rate) = decode_wav_mono(wav.path()).map_err(|e| {
        PolledCommandError::Failed(format!(
            "edge-tts audio could not be decoded after ffmpeg: {e}"
        ))
    })?;
    if samples.is_empty() || chunk_rate == 0 {
        return Err(PolledCommandError::Failed(
            "edge-tts returned an empty audio chunk".to_string(),
        ));
    }
    Ok(EdgeChunkAudio {
        chars: text.chars().count(),
        samples,
        rate: chunk_rate,
        synth_ms,
        decode_ms: decode_started.elapsed().as_millis(),
        ready_at_ms: started.elapsed().as_millis(),
    })
}

/// Spawn the producer that synthesises + decodes Edge chunks sequentially and
/// sends each decoded chunk as soon as it is ready. On the first failure it
/// sends `Failed` and stops, so nothing after a gap is spoken.
fn spawn_edge_producer(
    shared: Shared,
    edge_bin: PathBuf,
    python: Option<PathBuf>,
    ffmpeg: PathBuf,
    edge_voice: String,
    rate: String,
    chunks: Vec<String>,
    started: Instant,
) -> Result<mpsc::Receiver<EdgeChunkMsg>, String> {
    let (tx, rx) = mpsc::channel::<EdgeChunkMsg>();
    let total = chunks.len();
    std::thread::Builder::new()
        .name("xyrion-edge-tts".into())
        .spawn(move || {
            for (index, chunk) in chunks.into_iter().enumerate() {
                if is_cancelled(&shared) {
                    return;
                }
                let chars = chunk.chars().count();
                match edge_chunk_audio(
                    &shared,
                    &edge_bin,
                    python.as_deref(),
                    &ffmpeg,
                    &edge_voice,
                    &rate,
                    &chunk,
                    started,
                ) {
                    Ok(audio) => {
                        if tts_debug() {
                            eprintln!(
                                "xyrion tts: edge chunk {}/{}: {} chars, synth {}ms, decode {}ms, {:.2}s audio, ready at +{}ms",
                                index + 1,
                                total,
                                chars,
                                audio.synth_ms,
                                audio.decode_ms,
                                audio.samples.len() as f64 / audio.rate as f64,
                                audio.ready_at_ms
                            );
                        }
                        if tx.send(EdgeChunkMsg::Audio(audio)).is_err() {
                            return; // consumer stopped (cancel / playback error)
                        }
                    }
                    Err(PolledCommandError::Cancelled) => return,
                    Err(PolledCommandError::Failed(error)) => {
                        if tts_debug() {
                            eprintln!(
                                "xyrion tts: edge chunk {}/{} ({} chars) failed at +{}ms: {}",
                                index + 1,
                                total,
                                chars,
                                started.elapsed().as_millis(),
                                error
                            );
                        }
                        let _ = tx.send(EdgeChunkMsg::Failed {
                            index,
                            chars,
                            error,
                        });
                        return;
                    }
                }
            }
        })
        .map_err(|e| format!("could not start edge-tts worker thread: {e}"))?;
    Ok(rx)
}

/// One streaming Edge playback attempt over cpal. Mirrors `StreamAttempt` for
/// Google: `samples`/`rate` hold every chunk decoded so far for the external
/// player fallback, and `played` says whether audio reached the device.
struct EdgeStreamAttempt {
    outcome: Result<PlaybackOutcome, PlaybackError>,
    samples: Vec<f32>,
    rate: u32,
    received: usize,
    producer_done: bool,
    played: bool,
    later_failure: Option<EdgeChunkFailure>,
}

/// Stream Edge TTS chunks through a single cpal output stream.
///
/// The first chunk starts playing immediately; later chunks are appended to the
/// same playback buffer while the previous sentence plays, so there is no pause
/// or stream restart between sentences. A later-chunk failure ends playback
/// gracefully once the chunks already received have been spoken.
fn play_edge_stream_via_cpal(
    shared: &Shared,
    audio: &AudioConfig,
    volume: f32,
    rx: &mpsc::Receiver<EdgeChunkMsg>,
    first: EdgeChunkAudio,
    total_chunks: usize,
    started: Instant,
) -> EdgeStreamAttempt {
    let volume = normalize_volume(volume);
    let first_rate = first.rate.max(1);
    let total_chunks = total_chunks.max(1);
    let mut collected = Vec::with_capacity(first.samples.len());
    collected.extend_from_slice(&first.samples);

    let session =
        match open_output_session(audio, first_rate, volume, &first.samples, total_chunks <= 1) {
            Ok(session) => session,
            Err(error) => {
                return EdgeStreamAttempt {
                    outcome: Err(error),
                    samples: collected,
                    rate: first_rate,
                    received: 1,
                    producer_done: total_chunks <= 1,
                    played: false,
                    later_failure: None,
                };
            }
        };

    let mut received = 1usize;
    let mut producer_done = total_chunks <= 1;
    let mut later_failure: Option<EdgeChunkFailure> = None;
    let mut cancelled = false;
    let mut outcome: Result<PlaybackOutcome, PlaybackError> = Ok(PlaybackOutcome::Completed);
    let mut last_pos = 0usize;
    let mut last_progress = Instant::now();
    let mut done_at: Option<Instant> = None;
    let mut smoothed_level = 0.0f32;

    if tts_debug() {
        eprintln!(
            "xyrion tts: edge playback started at +{}ms (device {}Hz, {} chunk(s), {:.2}s buffered)",
            started.elapsed().as_millis(),
            session.device_rate,
            total_chunks,
            first.samples.len() as f64 / first_rate as f64
        );
    }

    loop {
        // Append any chunks that finished decoding while the previous buffer plays.
        while !producer_done {
            match rx.try_recv() {
                Ok(EdgeChunkMsg::Audio(chunk)) => {
                    if chunk.rate == 0 || chunk.samples.is_empty() {
                        continue;
                    }
                    append_playback_samples(
                        &session.state,
                        &chunk.samples,
                        chunk.rate,
                        session.device_rate,
                        volume,
                    );
                    collected.extend_from_slice(&chunk.samples);
                    received += 1;
                    if tts_debug() {
                        eprintln!(
                            "xyrion tts: edge chunk {}/{} appended to playback at +{}ms ({:.2}s audio, synth {}ms, decode {}ms)",
                            received,
                            total_chunks,
                            started.elapsed().as_millis(),
                            chunk.samples.len() as f64 / chunk.rate as f64,
                            chunk.synth_ms,
                            chunk.decode_ms
                        );
                    }
                    if received >= total_chunks {
                        producer_done = true;
                        break;
                    }
                }
                Ok(EdgeChunkMsg::Failed {
                    index,
                    chars,
                    error,
                }) => {
                    producer_done = true;
                    later_failure = Some(EdgeChunkFailure {
                        index,
                        chars,
                        error,
                    });
                    if tts_debug() {
                        eprintln!(
                            "xyrion tts: edge chunk {}/{} failed at +{}ms after playback started; ending after the already-received audio",
                            index + 1,
                            total_chunks,
                            started.elapsed().as_millis()
                        );
                    }
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    producer_done = true;
                    if later_failure.is_none() && received < total_chunks {
                        later_failure = Some(EdgeChunkFailure {
                            index: received,
                            chars: 0,
                            error: "edge-tts worker stopped unexpectedly".to_string(),
                        });
                    }
                    break;
                }
            }
        }

        if producer_done {
            let mut guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.finished = true;
        }

        // Orb level from the RMS of the last output block; smoothed for a nicer pulse.
        let block_rms = f32::from_bits(session.level_bits.load(Ordering::Relaxed));
        let target = rms_to_level(block_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            cancelled = true;
            break;
        }

        let fatal = session
            .stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            outcome = Err(PlaybackError::recoverable(format!(
                "audio output stream error: {err}"
            )));
            break;
        }

        let (pos_now, total_frames, finished) = {
            let guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (guard.pos, guard.samples.len(), guard.finished)
        };
        if pos_now > last_pos {
            last_pos = pos_now;
            last_progress = Instant::now();
        }
        if done_at.is_none() && finished && pos_now >= total_frames {
            done_at = Some(Instant::now());
        }
        if let Some(drained_at) = done_at {
            // Keep the stream alive briefly so the device can flush its queued buffer.
            if drained_at.elapsed() >= PLAYBACK_DRAIN_GRACE {
                break;
            }
        }

        // Budget: audio buffered so far plus 45 s of slack, capped at 600 s. Each
        // Edge chunk is bounded by EDGE_HELPER_TIMEOUT/EDGE_CLI_TIMEOUT + decode.
        let audio_secs = total_frames as f64 / session.device_rate.max(1) as f64;
        let budget = (audio_secs.ceil() as u64).saturating_add(45).clamp(15, 600);
        if started.elapsed() >= Duration::from_secs(budget) {
            outcome = Err(PlaybackError::fatal(format!(
                "audio playback timed out after {budget}s"
            )));
            break;
        }
        if finished && done_at.is_none() && last_progress.elapsed() >= PLAYBACK_STALL_TIMEOUT {
            outcome = Err(PlaybackError::recoverable(
                "audio playback stalled: the output device consumed no audio",
            ));
            break;
        }

        std::thread::sleep(Duration::from_millis(PLAYBACK_POLL_MS));
    }

    let played = {
        let guard = session
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pos > 0
    };
    // Dropping the session stops the audio thread.
    drop(session);
    if cancelled {
        outcome = Ok(PlaybackOutcome::Cancelled);
    }
    EdgeStreamAttempt {
        outcome,
        samples: collected,
        rate: first_rate,
        received,
        producer_done,
        played,
        later_failure,
    }
}

/// Speak `clean_text` with Edge TTS: split into sentence chunks, synthesise +
/// decode them in a producer thread, and stream them through one continuous cpal
/// output stream. The first sentence starts playing as soon as it is ready.
///
/// Returns `Err` (meaning "nothing was played, fall back to the next provider")
/// only when the *first* chunk fails; a failure after audio started ends
/// playback gracefully with `Ok(())` so the reply is never spoken twice.
fn speak_edge(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    edge_voice: &str,
) -> Result<(), String> {
    if edge_voice.is_empty() {
        return Err("No edge-tts voice name was configured (voice id must look like edge:id-ID-GadisNeural).".into());
    }
    let requested = if voice.edge_binary.trim().is_empty() {
        "edge-tts"
    } else {
        voice.edge_binary.trim()
    };
    let edge_bin = find_piper(requested).ok_or_else(|| {
        format!(
            "edge-tts binary '{requested}' was not found. Run ./install.sh (it installs edge-tts via uv/pip) or set voice.edge_binary in ~/.config/xyrion/config.toml."
        )
    })?;
    let chunks = split_edge_tts_chunks(clean_text);
    if chunks.is_empty() {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    let ffmpeg = find_piper("ffmpeg").ok_or_else(|| {
        "ffmpeg was not found; it is needed to decode edge-tts MP3 audio. Install ffmpeg (./install.sh can do it) and retry.".to_string()
    })?;

    let started = Instant::now();
    let python = edge_python_for(&edge_bin);
    let rate = edge_rate_for_speed(voice.tts_speed);
    let total = chunks.len();
    let total_chars: usize = chunks.iter().map(|c| c.chars().count()).sum();
    if tts_debug() {
        let sizes: Vec<String> = chunks
            .iter()
            .map(|c| c.chars().count().to_string())
            .collect();
        eprintln!(
            "xyrion tts: edge: voice={edge_voice}, rate={rate}, {total_chars} chars in {total} chunk(s) [{}]",
            sizes.join(", ")
        );
    }
    let rx = spawn_edge_producer(
        shared.clone(),
        edge_bin,
        python,
        ffmpeg,
        edge_voice.to_string(),
        rate,
        chunks,
        started,
    )?;

    // Wait for the first decoded chunk. Nothing has been played before this point,
    // so an error here is safe to fall back on (the caller moves to the next
    // provider in the chain).
    let first = loop {
        if is_cancelled(shared) {
            return Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(EdgeChunkMsg::Audio(chunk)) => break chunk,
            Ok(EdgeChunkMsg::Failed {
                index,
                chars,
                error,
            }) => {
                return Err(format!(
                    "edge-tts failed on chunk {}/{} ({} chars): {error}. Check the internet connection and the voice name '{edge_voice}'.",
                    index + 1,
                    total,
                    chars
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if is_cancelled(shared) {
                    return Ok(());
                }
                return Err(format!(
                    "edge-tts stopped before producing audio (chunk 1/{total})"
                ));
            }
        }
    };
    if is_cancelled(shared) {
        return Ok(());
    }
    if tts_debug() {
        eprintln!(
            "xyrion tts: edge first audio ready at +{}ms (chunk 1/{total}, {} chars, {:.2}s audio, synth {}ms, decode {}ms)",
            started.elapsed().as_millis(),
            first.chars,
            first.samples.len() as f64 / first.rate.max(1) as f64,
            first.synth_ms,
            first.decode_ms
        );
    }

    // Play the first chunk immediately; later chunks are appended to the same
    // output stream as they finish decoding.
    let attempt =
        play_edge_stream_via_cpal(shared, audio, voice.volume, &rx, first, total, started);
    let cancelled = matches!(&attempt.outcome, Ok(PlaybackOutcome::Cancelled));
    let mut samples = attempt.samples;
    let mut received = attempt.received;
    let rate = attempt.rate;
    let producer_done = attempt.producer_done;
    let mut later_failure = attempt.later_failure;
    let played_before_fallback = attempt.played;

    let outcome: Result<PlaybackOutcome, String> = match attempt.outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            // cpal could not play (or stopped mid-stream). When the external player
            // fallback is allowed, collect any remaining chunks first so it gets the
            // whole reply, then replay the combined buffer through pw-play/paplay/aplay.
            if error.allow_fallback && !producer_done {
                loop {
                    if is_cancelled(shared) {
                        return Ok(());
                    }
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(EdgeChunkMsg::Audio(chunk)) => {
                            if chunk.rate != 0 && !chunk.samples.is_empty() {
                                samples.extend_from_slice(&chunk.samples);
                                received += 1;
                            }
                        }
                        Ok(EdgeChunkMsg::Failed {
                            index,
                            chars,
                            error,
                        }) => {
                            later_failure = Some(EdgeChunkFailure {
                                index,
                                chars,
                                error,
                            });
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
            if !error.allow_fallback {
                Err(format!(
                    "TTS audio playback failed (after {} chunk(s) received): {}",
                    received, error.message
                ))
            } else {
                if tts_debug() {
                    eprintln!(
                        "xyrion tts: edge cpal playback failed: {}; replaying the collected audio via external player",
                        error.message
                    );
                }
                let wav = TempPath::new("xyrion-edge", "wav");
                let volume = normalize_volume(voice.volume);
                rewrite_wav_mono16(wav.path(), &samples, rate, volume).map_err(|e| {
                    format!("could not write Edge TTS WAV for external playback: {e}")
                })?;
                match play_via_external(shared, wav.path(), &samples, rate, 1.0) {
                    Ok(()) => {
                        if tts_debug() {
                            eprintln!("xyrion tts: edge external player fallback OK");
                        }
                        Ok(PlaybackOutcome::Completed)
                    }
                    Err(fallback_error) => Err(format!(
                        "TTS audio playback failed: {} External player fallback also failed: {fallback_error}.",
                        error.message
                    )),
                }
            }
        }
    };

    if !cancelled {
        if let Some(failure) = &later_failure {
            let detail = format!(
                "chunk {}/{} ({} chars) failed after playback started; ended gracefully without replaying earlier chunks: {}",
                failure.index + 1,
                total,
                failure.chars,
                failure.error
            );
            if tts_debug() {
                eprintln!("xyrion tts: edge {detail}");
            }
            crate::backend::log_tool_error(paths, "tts-edge-failed", &detail);
        }
    }
    // A failure after audio reached the device must not be reported as "nothing
    // played", or the caller would replay the same reply with another provider.
    // It is still logged so a broken output device is diagnosable.
    if played_before_fallback && outcome.is_err() {
        if let Err(error) = &outcome {
            if tts_debug() {
                eprintln!(
                    "xyrion tts: edge playback failed after audio started; not falling back: {error}"
                );
            }
            crate::backend::log_tool_error(
                paths,
                "tts-edge-failed",
                &format!("playback failed after {received} chunk(s) played: {error}"),
            );
            return Ok(());
        }
    }
    match outcome {
        Ok(PlaybackOutcome::Cancelled) => Ok(()),
        Ok(PlaybackOutcome::Completed) => {
            if tts_debug() {
                eprintln!(
                    "xyrion tts: edge done at +{}ms ({} chunk(s) played, {:.2}s audio, {} chars requested)",
                    started.elapsed().as_millis(),
                    received,
                    samples.len() as f64 / rate.max(1) as f64,
                    total_chars
                );
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Start the persistent edge-tts helper in the background at app start (and
/// after settings changes) so the first spoken reply does not pay Python's
/// import cost. Safe to call repeatedly; does nothing when the configured provider
/// chain (v0.14 `voice.tts_order`) does not include Edge or the edge binary is
/// unavailable.
///
/// The helper is also warmed when a `google:*` voice is selected with Edge in the
/// chain: Google is a primary online voice and Edge is its fallback, so a warm
/// helper keeps the fallback fast. Google itself needs no prewarm (the HTTP client
/// is built lazily and its connection is reused across chunks/replies).
pub fn prewarm_edge(voice: &VoiceConfig) {
    if !voice.enabled {
        return;
    }
    // v0.14: only warm the helper when the configured chain can actually reach Edge
    // (a `piper`-only or `google,piper` order must not spawn Python at all).
    let chain = voice.effective_tts_order();
    if !chain.contains(&TtsProvider::Edge) {
        return;
    }
    let wanted = if voice.edge_binary.trim().is_empty() {
        "edge-tts"
    } else {
        voice.edge_binary.trim()
    };
    let Some(edge_bin) = find_piper(wanted) else {
        return;
    };
    let Some(python) = edge_python_for(&edge_bin) else {
        return;
    };
    // Warm with the voice a real reply would use: the configured `edge:*` default
    // when present, else the Indonesian locale default ("Halo." is Indonesian).
    let warm_voice = if let Some(name) = voice.default_voice.trim().strip_prefix("edge:") {
        name.trim().to_string()
    } else {
        edge_default_voice("id")
    };
    let _ = std::thread::Builder::new()
        .name("xyrion-edge-prewarm".into())
        .spawn(move || {
            if let Err(e) = ensure_edge_bridge(&python) {
                if tts_debug() {
                    eprintln!("xyrion tts: edge prewarm failed: {e}");
                }
                return;
            }
            // Warm the TLS/WSS session too: the first real request otherwise pays
            // 1.7–4 s of connection setup. Throwaway text, temp file, all errors
            // ignored (a warm process is still a win even when this fails).
            let out = TempPath::new("xyrion-edge-prewarm", "mp3");
            let started = Instant::now();
            if let Err(e) = edge_bridge_synth(
                None,
                &python,
                &warm_voice,
                "Halo.",
                "+0%",
                out.path(),
                EDGE_HELPER_TIMEOUT,
            ) {
                if tts_debug() {
                    match e {
                        PolledCommandError::Cancelled => {
                            eprintln!("xyrion tts: edge prewarm synthesis cancelled")
                        }
                        PolledCommandError::Failed(detail) => {
                            eprintln!("xyrion tts: edge prewarm synthesis skipped: {detail}")
                        }
                    }
                }
            } else if tts_debug() {
                eprintln!(
                    "xyrion tts: edge prewarm synthesis warm in +{}ms",
                    started.elapsed().as_millis()
                );
            }
        });
}

/// Build the ordered Piper command lines to try:
///
/// 1. new Piper CLI (`-m MODEL -f WAV`), with `--length_scale` first when a speed is set;
/// 2. same without `--length_scale` (in case a Piper build rejects the flag);
/// 3. old Piper CLI (`--model MODEL --output_file WAV`), with/without `--length_scale`.
fn piper_attempt_commands(
    model: &Path,
    wav: &Path,
    length_scale: Option<f32>,
) -> Vec<Vec<OsString>> {
    let new_style = |scale: Option<f32>| {
        let mut args = vec![
            OsString::from("-m"),
            model.as_os_str().to_os_string(),
            OsString::from("-f"),
            wav.as_os_str().to_os_string(),
        ];
        if let Some(scale) = scale {
            args.push(OsString::from("--length_scale"));
            args.push(OsString::from(format!("{scale:.3}")));
        }
        args
    };
    let old_style = |scale: Option<f32>| {
        let mut args = vec![
            OsString::from("--model"),
            model.as_os_str().to_os_string(),
            OsString::from("--output_file"),
            wav.as_os_str().to_os_string(),
        ];
        if let Some(scale) = scale {
            args.push(OsString::from("--length_scale"));
            args.push(OsString::from(format!("{scale:.3}")));
        }
        args
    };

    match length_scale {
        Some(scale) => vec![
            new_style(Some(scale)),
            new_style(None),
            old_style(Some(scale)),
            old_style(None),
        ],
        None => vec![new_style(None), old_style(None)],
    }
}

enum PiperAttemptError {
    /// `shared.cancel` was observed; the child was killed.
    Cancelled,
    Timeout(String),
    /// Could not spawn the child or wait for it.
    Spawn(String),
    /// Ran but failed or produced no WAV. `retryable` means the failure looks like a
    /// CLI-spelling/option mismatch, so the next variant is worth trying.
    Failed {
        retryable: bool,
        detail: String,
    },
}

fn is_piper_cli_rejection(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "unrecognized arguments",
        "unrecognized option",
        "unknown option",
        "unknown argument",
        "no such option",
        "invalid option",
        "unexpected argument",
        "error: argument",
        // argparse reports a missing required option when an alternate CLI spelling
        // (e.g. `-m` on an old Piper that only knows `--model`) was rejected.
        "the following arguments are required",
        "required: --",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Run one Piper attempt, feeding `text` on stdin, with timeout and cancel polling.
fn run_piper_attempt(
    shared: &Shared,
    piper: &Path,
    args: &[OsString],
    text: &str,
    wav: &Path,
    timeout: Duration,
) -> Result<(), PiperAttemptError> {
    // Make sure a stale file from a previous attempt cannot be mistaken for output.
    let _ = fs::remove_file(wav);

    let mut command = Command::new(piper);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        PiperAttemptError::Spawn(format!("could not start Piper ({}): {e}", piper.display()))
    })?;

    // Feed the text and close stdin so Piper sees EOF and finishes the WAV.
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = String::with_capacity(text.len() + 1);
        payload.push_str(text);
        payload.push('\n');
        // A broken pipe simply means Piper already exited; the wait loop below reports why.
        let _ = stdin.write_all(payload.as_bytes());
        let _ = stdin.flush();
    }

    // Drain stderr on a helper thread so a chatty Piper can never block on a full pipe.
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer);
            String::from_utf8_lossy(&buffer).into_owned()
        })
    });

    let started = Instant::now();
    let mut cancelled = false;
    let mut timed_out = false;
    let mut wait_error: Option<String> = None;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                wait_error = Some(e.to_string());
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        if is_cancelled(shared) {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let stderr = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    if cancelled {
        return Err(PiperAttemptError::Cancelled);
    }
    if timed_out {
        return Err(PiperAttemptError::Timeout(format!(
            "Piper did not finish within {}s",
            timeout.as_secs()
        )));
    }
    if let Some(error) = wait_error {
        return Err(PiperAttemptError::Spawn(format!(
            "failed while waiting for Piper: {error}"
        )));
    }
    let Some(status) = status else {
        return Err(PiperAttemptError::Spawn(
            "Piper exited unexpectedly before a status was available".to_string(),
        ));
    };

    let written = fs::metadata(wav)
        .map(|metadata| metadata.is_file() && metadata.len() > 44)
        .unwrap_or(false);

    if status.success() && written {
        return Ok(());
    }

    let stderr_trimmed = tail_chars(&stderr, 700);
    let detail = if status.success() {
        format!(
            "Piper finished but did not write a WAV file at {}",
            wav.display()
        )
    } else if stderr_trimmed.is_empty() {
        format!("Piper failed ({status})")
    } else {
        format!("Piper failed ({status}): {stderr_trimmed}")
    };
    let retryable = status.success() || is_piper_cli_rejection(&stderr);
    Err(PiperAttemptError::Failed { retryable, detail })
}

/// Decode a WAV file to mono `f32` samples in `[-1, 1]`, returning `(samples, rate)`.
/// Supports integer PCM at 8/16/24/32 bits and 32-bit float, any channel count.
fn decode_wav_mono(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("cannot open WAV: {e}"))?;
    let spec = reader.spec();
    if spec.channels == 0 {
        return Err("WAV reports zero channels".to_string());
    }
    if spec.sample_rate == 0 {
        return Err("WAV reports a zero sample rate".to_string());
    }

    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(format!(
                    "unsupported floating-point WAV bit depth: {} bits (only 32-bit float is supported)",
                    spec.bits_per_sample
                ));
            }
            reader
                .samples::<f32>()
                .map(|sample| sample.map_err(|e| format!("invalid WAV sample: {e}")))
                .collect::<Result<Vec<f32>, String>>()?
        }
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample;
            if bits == 0 || bits > 32 {
                return Err(format!("unsupported integer WAV bit depth: {bits} bits"));
            }
            let scale = (1u64 << (bits - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / scale)
                        .map_err(|e| format!("invalid WAV sample: {e}"))
                })
                .collect::<Result<Vec<f32>, String>>()?
        }
    };

    let channels = spec.channels as usize;
    let mono = if channels == 1 {
        raw
    } else {
        let frames = raw.len() / channels;
        let mut out = Vec::with_capacity(frames);
        for frame in 0..frames {
            let base = frame * channels;
            let sum: f32 = raw[base..base + channels].iter().sum();
            out.push(sum / channels as f32);
        }
        out
    };
    Ok((mono, spec.sample_rate))
}

/// Rewrite the temporary WAV as mono 16-bit PCM with `volume` applied, so external
/// players (`pw-play`, `paplay`, `aplay`) respect `voice.volume` just like cpal does.
fn rewrite_wav_mono16(
    path: &Path,
    mono: &[f32],
    sample_rate: u32,
    volume: f32,
) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sample_rate.max(1),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| e.to_string())?;
    for &sample in mono {
        let scaled = (sample * volume).clamp(-1.0, 1.0);
        let quantized = (scaled * i16::MAX as f32).round() as i16;
        writer.write_sample(quantized).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

/// Append decoded mono `samples` to the playback buffer, resampled to the output
/// device rate and scaled by `volume`.
fn append_playback_samples(
    state: &Arc<Mutex<PlaybackState>>,
    samples: &[f32],
    source_rate: u32,
    device_rate: u32,
    volume: f32,
) {
    let mut play: Vec<f32> = resample_audio(samples, source_rate, device_rate);
    for sample in &mut play {
        let scaled = *sample * volume;
        *sample = if scaled.is_finite() {
            scaled.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
    if play.is_empty() {
        return;
    }
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    guard.samples.extend_from_slice(&play);
}

/// An opened cpal output stream together with the shared playback state and
/// orb-level slots. Holding it keeps the stream alive; dropping it stops audio.
struct OutputSession {
    _stream: Stream,
    state: Arc<Mutex<PlaybackState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    stream_error: Arc<Mutex<Option<String>>>,
    device_rate: u32,
}

/// Open a cpal output stream at the device's default format and start playing
/// `initial` (resampled to the device rate and scaled by `volume`).
///
/// `initial_finished` marks the buffer as complete up front for static playback;
/// streaming playback passes `false` and flips `finished` once the producer has
/// appended its last chunk.
fn open_output_session(
    audio: &AudioConfig,
    source_rate: u32,
    volume: f32,
    initial: &[f32],
    initial_finished: bool,
) -> Result<OutputSession, PlaybackError> {
    let host = cpal::default_host();
    let device = select_output_device(&host, &audio.output_device)?;
    let supported = device.default_output_config().map_err(|e| {
        PlaybackError::recoverable(format!(
            "could not open the output device's default configuration: {e}"
        ))
    })?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let device_rate = supported.sample_rate();
    if channels == 0 || device_rate == 0 {
        return Err(PlaybackError::recoverable(
            "the output device reported an invalid channel count or sample rate",
        ));
    }
    let stream_config = supported.config();

    let state = Arc::new(Mutex::new(PlaybackState {
        samples: Vec::new(),
        pos: 0,
        finished: initial_finished,
    }));
    append_playback_samples(&state, initial, source_rate, device_rate, volume);
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.samples.is_empty() {
            // Nothing to play at all: complete immediately.
            guard.finished = true;
        }
    }
    let done = Arc::new(AtomicBool::new(false));
    let level_bits = Arc::new(AtomicU32::new(0));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stream = build_output_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        channels,
        state.clone(),
        done.clone(),
        level_bits.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| PlaybackError::recoverable(format!("could not start audio playback: {e}")))?;
    Ok(OutputSession {
        _stream: stream,
        state,
        done,
        level_bits,
        stream_error,
        device_rate,
    })
}

/// Play decoded mono samples through cpal, updating `shared.level` from the actual
/// output block RMS while the stream is running.
fn play_samples_via_cpal(
    shared: &Shared,
    audio: &AudioConfig,
    samples: &[f32],
    source_rate: u32,
    volume: f32,
) -> Result<PlaybackOutcome, PlaybackError> {
    if samples.is_empty() {
        return Ok(PlaybackOutcome::Completed);
    }
    let session = open_output_session(audio, source_rate, volume, samples, true)?;
    let total_frames = {
        let guard = session
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.samples.len()
    };
    if total_frames == 0 {
        return Ok(PlaybackOutcome::Completed);
    }

    // Allow a little extra time beyond the audio length for device latency, capped at 120 s.
    let audio_secs = total_frames as f64 / session.device_rate as f64;
    let timeout = Duration::from_secs(
        (audio_secs.ceil() as u64)
            .saturating_add(15)
            .clamp(15, MAX_PLAYBACK_DURATION.as_secs()),
    );

    let started = Instant::now();
    let mut last_pos = 0usize;
    let mut last_progress = Instant::now();
    let mut done_at: Option<Instant> = None;
    let mut smoothed_level = 0.0f32;
    let mut outcome: Result<PlaybackOutcome, PlaybackError> = Ok(PlaybackOutcome::Completed);
    let mut cancelled = false;

    loop {
        // Orb level from the RMS of the last output block; smoothed for a nicer pulse.
        let block_rms = f32::from_bits(session.level_bits.load(Ordering::Relaxed));
        let target = rms_to_level(block_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            cancelled = true;
            break;
        }

        // Fatal output stream errors (busy/disconnected device, ...) abort playback so
        // the external-player fallback can take over.
        let fatal = session
            .stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            outcome = Err(PlaybackError::recoverable(format!(
                "audio output stream error: {err}"
            )));
            break;
        }

        let pos_now = session
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pos;
        if pos_now > last_pos {
            last_pos = pos_now;
            last_progress = Instant::now();
        }
        let finished = session.done.load(Ordering::Acquire) || pos_now >= total_frames;
        if done_at.is_none() && finished {
            done_at = Some(Instant::now());
        }
        if let Some(drained_at) = done_at {
            // Keep the stream alive briefly so the device can flush its queued buffer.
            if drained_at.elapsed() >= PLAYBACK_DRAIN_GRACE {
                break;
            }
        }
        if started.elapsed() >= timeout {
            outcome = Err(PlaybackError::fatal(format!(
                "audio playback timed out after {}s",
                timeout.as_secs()
            )));
            break;
        }
        // A stream that starts but never consumes anything is stuck; let the fallback try.
        if done_at.is_none() && last_progress.elapsed() >= PLAYBACK_STALL_TIMEOUT {
            outcome = Err(PlaybackError::recoverable(
                "audio playback stalled: the output device consumed no audio",
            ));
            break;
        }

        std::thread::sleep(Duration::from_millis(PLAYBACK_POLL_MS));
    }

    // Dropping the session stops the audio thread; then hand back the outcome.
    drop(session);
    if cancelled {
        return Ok(PlaybackOutcome::Cancelled);
    }
    outcome
}

fn build_output_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    channels: usize,
    state: Arc<Mutex<PlaybackState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, PlaybackError> {
    let build = |result: Result<Stream, String>| result.map_err(PlaybackError::recoverable);
    match format {
        SampleFormat::F32 => build(build_output::<f32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::F64 => build(build_output::<f64>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I8 => build(build_output::<i8>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I16 => build(build_output::<i16>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I24 => build(build_output::<cpal::I24>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I32 => build(build_output::<i32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I64 => build(build_output::<i64>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U8 => build(build_output::<u8>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U16 => build(build_output::<u16>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U24 => build(build_output::<cpal::U24>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U32 => build(build_output::<u32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        other => Err(PlaybackError::recoverable(format!(
            "unsupported output sample format '{other}'"
        ))),
    }
}

fn build_output<T>(
    device: &Device,
    config: &StreamConfig,
    channels: usize,
    state: Arc<Mutex<PlaybackState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = channels.max(1);
    let error_callback = make_stream_error_callback(err_slot);
    let data_callback = move |output: &mut [T], _: &cpal::OutputCallbackInfo| {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = guard.samples.len();
        let finished = guard.finished;
        let mut pos = guard.pos;
        let mut energy = 0.0f64;
        let mut frames = 0usize;

        for frame in output.chunks_mut(channels) {
            let value = if pos < total {
                let value = guard.samples[pos];
                pos += 1;
                value
            } else {
                0.0
            };
            energy += (value as f64) * (value as f64);
            frames += 1;
            let out = T::from_sample(value);
            for slot in frame.iter_mut() {
                *slot = out;
            }
        }

        guard.pos = pos;
        if finished && pos >= total {
            done.store(true, Ordering::Release);
        }
        let rms = if frames > 0 {
            (energy / frames as f64).sqrt() as f32
        } else {
            0.0
        };
        level_bits.store(rms.to_bits(), Ordering::Relaxed);
    };

    device
        .build_output_stream::<T, _, _>(config.clone(), data_callback, error_callback, None)
        .map_err(|e| format!("could not open audio output stream: {e}"))
}

/// Fallback playback through an external command (`pw-play`, `paplay`, `aplay`).
///
/// The external player has no decoded stream to analyse, so the orb level follows a
/// smooth synthetic oscillation while the child runs. Cancellation kills the child
/// promptly; if a player is missing or fails, the next one is tried.
fn play_via_external(
    shared: &Shared,
    wav_path: &Path,
    mono: &[f32],
    wav_rate: u32,
    volume: f32,
) -> Result<(), String> {
    // Bake `voice.volume` into the WAV so the fallback is as loud (or quiet) as cpal would be.
    if (volume - 1.0).abs() > 1e-3 {
        rewrite_wav_mono16(wav_path, mono, wav_rate, volume).map_err(|e| {
            format!("could not apply volume to the temporary WAV for fallback playback: {e}")
        })?;
    }

    // (binary, extra arguments placed before the WAV path)
    let candidates: [(&str, &[&str]); 3] = [("pw-play", &[]), ("paplay", &[]), ("aplay", &["-q"])];
    let duration_secs = mono.len() as f64 / wav_rate.max(1) as f64;
    let timeout = Duration::from_secs(
        (duration_secs.ceil() as u64)
            .saturating_add(15)
            .clamp(15, MAX_PLAYBACK_DURATION.as_secs()),
    );

    let mut errors: Vec<String> = Vec::new();
    let mut any_found = false;

    for (name, extra_args) in candidates {
        let Some(player) = find_in_path(name) else {
            continue;
        };
        any_found = true;

        let mut command = Command::new(&player);
        command
            .args(extra_args)
            .arg(wav_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };

        let stderr_reader = child.stderr.take().map(|mut stderr| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = stderr.read_to_end(&mut buffer);
                String::from_utf8_lossy(&buffer).into_owned()
            })
        });

        let started = Instant::now();
        let mut smoothed_level = 0.42f32;
        let mut killed_for_cancel = false;
        let mut timed_out = false;
        let mut wait_error: Option<String> = None;

        let status = loop {
            // Synthetic "speaking" level: 0.42 .. 0.76, smooth enough for the orb.
            let t = started.elapsed().as_secs_f32();
            let target = 0.42 + 0.34 * ((t * 9.0).sin().abs());
            smoothed_level = smoothed_level * 0.6 + target * 0.4;
            if set_level_and_check_cancel(shared, smoothed_level) {
                killed_for_cancel = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(e) => {
                    wait_error = Some(e.to_string());
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(30));
        };

        let stderr = stderr_reader
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();

        if killed_for_cancel {
            return Ok(());
        }
        if timed_out {
            errors.push(format!("{name}: timed out after {}s", timeout.as_secs()));
            continue;
        }
        if let Some(error) = wait_error {
            errors.push(format!("{name}: {error}"));
            continue;
        }
        match status {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                let detail = tail_chars(&stderr, 400);
                if detail.is_empty() {
                    errors.push(format!("{name}: {status}"));
                } else {
                    errors.push(format!("{name}: {status}: {detail}"));
                }
            }
            None => errors.push(format!("{name}: did not start")),
        }
    }

    if !any_found {
        Err("no external audio player was found in PATH (tried pw-play, paplay, aplay)".to_string())
    } else {
        Err(errors.join("; "))
    }
}

// ===========================================================================
// Google Translate TTS (free online voice; chunked download + streamed playback)
// ===========================================================================
//
// Google's public `translate_tts` endpoint speaks one short phrase per request
// (empirically at most 200 characters; 201 returns HTTP 400). Longer replies are
// split into <= 180-character sentence/word chunks. A producer thread fetches
// and decodes each chunk (MP3 → ffmpeg → mono WAV) in order while the first
// decoded chunk is already playing through one continuous cpal stream, so later
// chunks arrive while the current audio plays and there is no download pause
// between chunks. `google:auto` maps the answer's language to the Google `tl`
// code; a failure before any audio is spoken lets [`resolve_chain`]'s next
// provider take over.

/// Maximum characters per Google Translate TTS request. The endpoint accepts up
/// to 200; 180 leaves headroom and lets whole short sentences be packed.
const GOOGLE_TTS_MAX_CHARS: usize = 180;
/// Public Google Translate TTS endpoint (no API key; `client=tw-ob` returns MP3).
const GOOGLE_TTS_ENDPOINT: &str = "https://translate.google.com/translate_tts";
/// Browser-like User-Agent: the endpoint rejects or throttles bare HTTP clients.
const GOOGLE_TTS_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
/// Whole-request budget for one chunk (a chunk takes ~0.2–1 s in practice).
const GOOGLE_TTS_TIMEOUT: Duration = Duration::from_secs(8);
/// Connection/TLS budget for one chunk.
const GOOGLE_TTS_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// Outer deadline for waiting on a chunk download. The blocking request runs on a
/// helper thread so cancellation is observed every 25 ms; this bounds the wait if
/// the helper wedges (reqwest's own timeout is 8 s).
const GOOGLE_TTS_FETCH_DEADLINE: Duration = Duration::from_secs(10);
/// Budget for ffmpeg decoding one chunk.
const GOOGLE_TTS_DECODE_TIMEOUT: Duration = Duration::from_secs(15);
/// Google Translate TTS returns 24 kHz mono MP3; ffmpeg resamples to this rate.
const GOOGLE_TTS_SAMPLE_RATE: u32 = 24_000;

/// Curated Google Translate TTS voices: (id, label, catalog language).
/// `google:auto` follows the reply language at speak time; the explicit voices pin
/// Indonesian / English. All are online-only (`installed = true`, nothing to
/// download).
const GOOGLE_VOICES: &[(&str, &str, &str)] = &[
    (
        "google:auto",
        "Google Translate Auto — follows reply language (female)",
        "id",
    ),
    (
        "google:id-ID",
        "Google Translate — Indonesian (female)",
        "id",
    ),
    ("google:en-US", "Google Translate — English (female)", "en"),
];

/// Normalize a reply/locale language tag into a Google Translate `tl` code.
///
/// * `id-ID` / `id_*` → `id`; `en-US` / `en_GB` → `en`
/// * `zh-CN` and `zh-TW` are preserved (Google distinguishes Simplified and
///   Traditional); any other Chinese region falls back to `zh`
/// * any other region/locale falls back to its base language (`ja-JP` → `ja`)
/// * empty, `auto`, `und`, `unknown` → `id` (Xyrion's primary language)
fn normalize_google_language(language: &str) -> String {
    let raw = language.trim();
    if raw.is_empty() {
        return "id".into();
    }
    let cleaned = raw.replace('_', "-");
    let mut parts = cleaned.split('-');
    let base = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if base.is_empty() || matches!(base.as_str(), "auto" | "und" | "unknown" | "c") {
        return "id".into();
    }
    // Legacy ISO 639-1 code for Indonesian; Google expects `id`.
    if base == "in" {
        return "id".into();
    }
    if base == "zh" {
        let region = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        return match region.as_str() {
            "CN" => "zh-CN".into(),
            "TW" => "zh-TW".into(),
            _ => "zh".into(),
        };
    }
    base
}

/// `google:auto` follows the reply language; explicit `google:<lang>` voices pin
/// their own normalized language.
fn google_language_for(fixed_lang: Option<&str>, reply_language: &str) -> String {
    match fixed_lang {
        Some(lang) => normalize_google_language(lang),
        None => normalize_google_language(reply_language),
    }
}

/// The Edge voice used when the chain reaches the Edge provider for `language`:
/// curated picks for the spoken language (`id`/`id-ID` → Ardi, `en` → Aria),
/// otherwise the first matching entry in [`EDGE_VOICES`] for the language prefix,
/// and English (Aria) when the language has no curated voice.
pub fn edge_default_voice(language: &str) -> String {
    let tl = normalize_google_language(language);
    match tl.as_str() {
        "id" => return "id-ID-ArdiNeural".to_string(),
        "en" => return "en-US-AriaNeural".to_string(),
        _ => {}
    }
    let base = tl.split('-').next().unwrap_or("").to_ascii_lowercase();
    EDGE_VOICES
        .iter()
        .find(|(_, _, lang)| *lang == base)
        .map(|(name, _, _)| (*name).to_string())
        .unwrap_or_else(|| "en-US-AriaNeural".to_string())
}

/// Normalize text for speech: collapse any whitespace run (newlines, tabs,
/// multiple spaces) into one space and trim the ends.
fn normalize_tts_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_sentence_end(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？')
}

/// Closing punctuation that stays attached to the sentence it closes.
fn is_closing_punct(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '”' | '’' | ')' | ']' | '»' | '」' | '』' | '》' | '）'
    )
}

/// Split normalized text into sentence-ish units, keeping terminal punctuation
/// (and any closing quotes/brackets) attached. Boundaries only occur at a
/// whitespace position, so joining the units with one space reproduces the text.
fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if is_sentence_end(chars[i]) {
            let mut end = i + 1;
            while end < chars.len() && (is_sentence_end(chars[end]) || is_closing_punct(chars[end]))
            {
                end += 1;
            }
            // Only break when followed by whitespace or the end of the text; this
            // keeps decimals ("3.14") and other unspaced punctuation intact.
            if end >= chars.len() || chars[end].is_whitespace() {
                let sentence: String = chars[start..end].iter().collect();
                let sentence = sentence.trim();
                if !sentence.is_empty() {
                    sentences.push(sentence.to_string());
                }
                start = end;
                i = end;
                continue;
            }
            i = end;
            continue;
        }
        i += 1;
    }
    if start < chars.len() {
        let sentence: String = chars[start..].iter().collect();
        let sentence = sentence.trim();
        if !sentence.is_empty() {
            sentences.push(sentence.to_string());
        }
    }
    sentences
}

/// Split one over-long sentence at word boundaries into pieces <= `max_chars`
/// characters. Returns every finished piece plus the final piece so the caller
/// can pack a following short sentence into it. A single token longer than
/// `max_chars` is hard-split on UTF-8 char boundaries.
fn split_long_sentence(sentence: &str, max_chars: usize) -> (Vec<String>, String) {
    let max_chars = max_chars.max(1);
    let mut finished: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    let flush = |finished: &mut Vec<String>, current: &mut String, current_len: &mut usize| {
        if !current.is_empty() {
            finished.push(std::mem::take(current));
            *current_len = 0;
        }
    };
    for word in sentence.split(' ') {
        if word.is_empty() {
            continue;
        }
        let word_len = word.chars().count();
        if word_len > max_chars {
            // A single token longer than the request limit: flush what we have and
            // hard-split the token at char boundaries (UTF-8 safe).
            flush(&mut finished, &mut current, &mut current_len);
            let mut piece = String::new();
            let mut piece_len = 0usize;
            for ch in word.chars() {
                if piece_len == max_chars {
                    finished.push(std::mem::take(&mut piece));
                    piece_len = 0;
                }
                piece.push(ch);
                piece_len += 1;
            }
            current = piece;
            current_len = piece_len;
            continue;
        }
        if current.is_empty() {
            current.push_str(word);
            current_len = word_len;
        } else if current_len + 1 + word_len <= max_chars {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
        } else {
            flush(&mut finished, &mut current, &mut current_len);
            current.push_str(word);
            current_len = word_len;
        }
    }
    (finished, current)
}

/// Split `text` into chunks of at most `max_chars` characters for one TTS request.
///
/// The text is whitespace-normalized first. Sentence boundaries (`. ! ? …` and
/// CJK `。！？`, plus closing quotes/brackets) are preferred; short sentences are
/// packed together up to the limit and over-long sentences are broken at word
/// boundaries. Lengths count Unicode scalar values, so multi-byte text
/// (accented Indonesian, Chinese, emoji) is never split mid-codepoint. Joining
/// the returned chunks with one space reproduces the normalized text, except
/// when a single token is longer than `max_chars` (it is hard-split; for such a
/// token, concatenating the chunks reproduces it).
fn split_tts_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let normalized = normalize_tts_text(text);
    if normalized.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    let flush = |chunks: &mut Vec<String>, current: &mut String, current_len: &mut usize| {
        if !current.is_empty() {
            chunks.push(std::mem::take(current));
            *current_len = 0;
        }
    };
    for sentence in split_sentences(&normalized) {
        let sentence_len = sentence.chars().count();
        if sentence_len > max_chars {
            flush(&mut chunks, &mut current, &mut current_len);
            let (finished, tail) = split_long_sentence(&sentence, max_chars);
            chunks.extend(finished);
            current = tail;
            current_len = current.chars().count();
            continue;
        }
        if current.is_empty() {
            current = sentence;
            current_len = sentence_len;
        } else if current_len + 1 + sentence_len <= max_chars {
            current.push(' ');
            current.push_str(&sentence);
            current_len += 1 + sentence_len;
        } else {
            flush(&mut chunks, &mut current, &mut current_len);
            current = sentence;
            current_len = sentence_len;
        }
    }
    flush(&mut chunks, &mut current, &mut current_len);
    chunks
}

/// Chunks for Google Translate TTS (<= [`GOOGLE_TTS_MAX_CHARS`] chars each).
fn split_google_tts_chunks(text: &str) -> Vec<String> {
    split_tts_chunks(text, GOOGLE_TTS_MAX_CHARS)
}

/// Build the Google Translate TTS request URL. `textlen` is the character count;
/// the endpoint accepts up to 200 characters per request.
fn google_tts_url(lang: &str, text: &str) -> String {
    let mut url = reqwest::Url::parse(GOOGLE_TTS_ENDPOINT).expect("valid Google TTS endpoint URL");
    url.query_pairs_mut()
        .append_pair("ie", "UTF-8")
        .append_pair("client", "tw-ob")
        .append_pair("tl", lang)
        .append_pair("q", text)
        .append_pair("total", "1")
        .append_pair("idx", "0")
        .append_pair("textlen", &text.chars().count().to_string())
        .append_pair("ttsspeed", "1");
    url.to_string()
}

fn is_audio_mpeg_content_type(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.starts_with("audio/mpeg") || ct.starts_with("audio/mp3") || ct.contains("mpeg")
}

/// MP3 streams start with an ID3 tag or an MPEG audio frame sync (`0xFFEx`).
fn looks_like_mp3(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"ID3") {
        return true;
    }
    bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0
}

/// Short printable snippet of a non-audio response body (e.g. Google's HTML
/// error page) for debug logging and the tool-error log.
fn response_snippet(bytes: &[u8]) -> String {
    let body = String::from_utf8_lossy(bytes);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "<empty>".to_string()
    } else {
        tail_chars(trimmed, 160)
    }
}

/// Shared blocking HTTP client for Google Translate TTS. Cached so the TLS
/// connection to `translate.google.com` can be reused across chunks and replies
/// instead of paying a handshake on every spoken answer.
fn google_tts_client() -> Result<&'static reqwest::blocking::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(GOOGLE_TTS_TIMEOUT)
                .connect_timeout(GOOGLE_TTS_CONNECT_TIMEOUT)
                .user_agent(GOOGLE_TTS_USER_AGENT)
                .build()
                .map_err(|e| format!("could not build the Google TTS HTTP client: {e}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// Download the MP3 bytes for one chunk. Requires HTTP 200 and a non-empty
/// `audio/mpeg` payload starting with MP3 frame data; HTTP errors (e.g. 400 for
/// a >200-char request) and HTML error pages are reported with a short snippet.
fn google_fetch_mp3(
    client: &reqwest::blocking::Client,
    lang: &str,
    text: &str,
) -> Result<Vec<u8>, String> {
    let url = google_tts_url(lang, text);
    let response = client
        .get(&url)
        .send()
        .map_err(|e| format!("request failed: {e}"))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = response
        .bytes()
        .map_err(|e| format!("could not read response body: {e}"))?;
    let content_type_label = if content_type.is_empty() {
        "?"
    } else {
        content_type.as_str()
    };
    if status != reqwest::StatusCode::OK {
        return Err(format!(
            "HTTP {status} (content-type: {content_type_label}; {} chars; body: {})",
            text.chars().count(),
            response_snippet(&bytes)
        ));
    }
    if bytes.is_empty() {
        return Err(format!(
            "empty response body (content-type: {content_type_label})"
        ));
    }
    let audio_type = is_audio_mpeg_content_type(&content_type);
    if !audio_type && !looks_like_mp3(&bytes) {
        return Err(format!(
            "unexpected response (content-type: {content_type_label}; {} bytes; body: {})",
            bytes.len(),
            response_snippet(&bytes)
        ));
    }
    if audio_type && !looks_like_mp3(&bytes) {
        return Err(format!(
            "response was not MP3 audio (content-type: {content_type_label}; {} bytes; body: {})",
            bytes.len(),
            response_snippet(&bytes)
        ));
    }
    Ok(bytes.to_vec())
}

enum GoogleChunkError {
    Cancelled,
    Failed(String),
}

/// Download one chunk while staying responsive to `shared.cancel`: the blocking
/// reqwest call runs on a short-lived helper thread and is polled every 25 ms.
/// Cancelling abandons the helper (its request still times out within 8 s).
fn google_fetch_chunk_cancellable(
    shared: &Shared,
    client: &reqwest::blocking::Client,
    lang: &str,
    text: &str,
) -> Result<Vec<u8>, GoogleChunkError> {
    let fetch_client = client.clone();
    let fetch_lang = lang.to_string();
    let fetch_text = text.to_string();
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("xyrion-google-fetch".into())
        .spawn(move || {
            let result = google_fetch_mp3(&fetch_client, &fetch_lang, &fetch_text);
            let _ = tx.send(result);
        });
    if let Err(e) = spawned {
        if tts_debug() {
            eprintln!("xyrion tts: google fetch thread spawn failed ({e}); fetching inline");
        }
        let result = google_fetch_mp3(client, lang, text).map_err(GoogleChunkError::Failed)?;
        if is_cancelled(shared) {
            return Err(GoogleChunkError::Cancelled);
        }
        return Ok(result);
    }
    let wait_started = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(result) => {
                if is_cancelled(shared) {
                    return Err(GoogleChunkError::Cancelled);
                }
                return result.map_err(GoogleChunkError::Failed);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if is_cancelled(shared) {
                    return Err(GoogleChunkError::Cancelled);
                }
                if wait_started.elapsed() >= GOOGLE_TTS_FETCH_DEADLINE {
                    return Err(GoogleChunkError::Failed(format!(
                        "Google TTS request timed out after {}s",
                        GOOGLE_TTS_FETCH_DEADLINE.as_secs()
                    )));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(GoogleChunkError::Failed(
                    "Google TTS request thread stopped unexpectedly".to_string(),
                ));
            }
        }
    }
}

/// One decoded Google TTS chunk: mono samples at `rate` plus timing metadata for
/// the `XYRION_TTS_DEBUG` log lines.
struct GoogleChunkAudio {
    chars: usize,
    samples: Vec<f32>,
    rate: u32,
    download_ms: u128,
    decode_ms: u128,
    ready_at_ms: u128,
}

enum GoogleChunkMsg {
    Audio(GoogleChunkAudio),
    Failed {
        index: usize,
        chars: usize,
        error: String,
    },
}

/// A chunk failure observed after playback already started.
struct GoogleChunkFailure {
    index: usize,
    chars: usize,
    error: String,
}

/// Fetch + decode one chunk: HTTP MP3 → temp file → ffmpeg mono WAV → samples.
fn google_chunk_audio(
    shared: &Shared,
    client: &reqwest::blocking::Client,
    ffmpeg: &Path,
    lang: &str,
    text: &str,
    started: Instant,
) -> Result<GoogleChunkAudio, GoogleChunkError> {
    let chunk_started = Instant::now();
    let mp3_bytes = google_fetch_chunk_cancellable(shared, client, lang, text)?;
    let download_ms = chunk_started.elapsed().as_millis();
    if is_cancelled(shared) {
        return Err(GoogleChunkError::Cancelled);
    }

    let decode_started = Instant::now();
    let mp3 = TempPath::new("xyrion-google", "mp3");
    let wav = TempPath::new("xyrion-google", "wav");
    fs::write(mp3.path(), &mp3_bytes)
        .map_err(|e| GoogleChunkError::Failed(format!("could not write temp MP3: {e}")))?;
    let ff_args: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        mp3.path().as_os_str().to_os_string(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        GOOGLE_TTS_SAMPLE_RATE.to_string().into(),
        "-f".into(),
        "wav".into(),
        wav.path().as_os_str().to_os_string(),
    ];
    match run_polled_command(
        shared,
        ffmpeg,
        &ff_args,
        GOOGLE_TTS_DECODE_TIMEOUT,
        "ffmpeg",
    ) {
        Ok(()) => {}
        Err(PolledCommandError::Cancelled) => return Err(GoogleChunkError::Cancelled),
        Err(PolledCommandError::Failed(e)) => {
            return Err(GoogleChunkError::Failed(format!(
                "ffmpeg could not decode Google TTS audio: {e}"
            )));
        }
    }
    let (samples, rate) = decode_wav_mono(wav.path()).map_err(|e| {
        GoogleChunkError::Failed(format!(
            "Google TTS audio could not be decoded after ffmpeg: {e}"
        ))
    })?;
    if samples.is_empty() || rate == 0 {
        return Err(GoogleChunkError::Failed(
            "Google TTS returned an empty audio chunk".to_string(),
        ));
    }
    Ok(GoogleChunkAudio {
        chars: text.chars().count(),
        samples,
        rate,
        download_ms,
        decode_ms: decode_started.elapsed().as_millis(),
        ready_at_ms: started.elapsed().as_millis(),
    })
}

/// Spawn the producer that fetches + decodes chunks sequentially and sends each
/// decoded chunk as soon as it is ready. On the first failure it sends `Failed`
/// and stops, so nothing after a gap is spoken.
fn spawn_google_producer(
    shared: Shared,
    client: reqwest::blocking::Client,
    ffmpeg: PathBuf,
    lang: String,
    chunks: Vec<String>,
    started: Instant,
) -> Result<mpsc::Receiver<GoogleChunkMsg>, String> {
    let (tx, rx) = mpsc::channel::<GoogleChunkMsg>();
    let total = chunks.len();
    std::thread::Builder::new()
        .name("xyrion-google-tts".into())
        .spawn(move || {
            for (index, chunk) in chunks.into_iter().enumerate() {
                if is_cancelled(&shared) {
                    return;
                }
                let chars = chunk.chars().count();
                match google_chunk_audio(&shared, &client, &ffmpeg, &lang, &chunk, started) {
                    Ok(audio) => {
                        if tts_debug() {
                            eprintln!(
                                "xyrion tts: google chunk {}/{}: {} chars, download {}ms, decode {}ms, {:.2}s audio, ready at +{}ms",
                                index + 1,
                                total,
                                chars,
                                audio.download_ms,
                                audio.decode_ms,
                                audio.samples.len() as f64 / audio.rate as f64,
                                audio.ready_at_ms
                            );
                        }
                        if tx.send(GoogleChunkMsg::Audio(audio)).is_err() {
                            return; // consumer stopped (cancel / playback error)
                        }
                    }
                    Err(GoogleChunkError::Cancelled) => return,
                    Err(GoogleChunkError::Failed(error)) => {
                        if tts_debug() {
                            eprintln!(
                                "xyrion tts: google chunk {}/{} ({} chars) failed at +{}ms: {}",
                                index + 1,
                                total,
                                chars,
                                started.elapsed().as_millis(),
                                error
                            );
                        }
                        let _ = tx.send(GoogleChunkMsg::Failed {
                            index,
                            chars,
                            error,
                        });
                        return;
                    }
                }
            }
        })
        .map_err(|e| format!("could not start Google TTS worker thread: {e}"))?;
    Ok(rx)
}

/// One streaming playback attempt over cpal. `samples`/`rate` hold every chunk
/// decoded so far (at the source rate) so the external-player fallback can play
/// the combined reply when cpal is unavailable.
struct StreamAttempt {
    outcome: Result<PlaybackOutcome, PlaybackError>,
    samples: Vec<f32>,
    rate: u32,
    received: usize,
    producer_done: bool,
    /// `true` when some audio reached the output device (used to avoid replays).
    played: bool,
    later_failure: Option<GoogleChunkFailure>,
}

/// Stream Google TTS chunks through a single cpal output stream.
///
/// The first chunk starts playing immediately; chunks arriving from the producer
/// are appended to the same playback buffer while the previous audio plays, so
/// there is no pause or stream restart between chunks. A later-chunk failure ends
/// playback gracefully once the chunks already received have been spoken.
fn play_google_stream_via_cpal(
    shared: &Shared,
    audio: &AudioConfig,
    volume: f32,
    rx: &mpsc::Receiver<GoogleChunkMsg>,
    first: GoogleChunkAudio,
    total_chunks: usize,
    started: Instant,
) -> StreamAttempt {
    let volume = normalize_volume(volume);
    let first_rate = first.rate.max(1);
    let total_chunks = total_chunks.max(1);
    let mut collected = Vec::with_capacity(first.samples.len());
    collected.extend_from_slice(&first.samples);

    let session =
        match open_output_session(audio, first_rate, volume, &first.samples, total_chunks <= 1) {
            Ok(session) => session,
            Err(error) => {
                return StreamAttempt {
                    outcome: Err(error),
                    samples: collected,
                    rate: first_rate,
                    received: 1,
                    producer_done: total_chunks <= 1,
                    played: false,
                    later_failure: None,
                };
            }
        };

    let mut received = 1usize;
    let mut producer_done = total_chunks <= 1;
    let mut later_failure: Option<GoogleChunkFailure> = None;
    let mut cancelled = false;
    let mut outcome: Result<PlaybackOutcome, PlaybackError> = Ok(PlaybackOutcome::Completed);
    let mut last_pos = 0usize;
    let mut last_progress = Instant::now();
    let mut done_at: Option<Instant> = None;
    let mut smoothed_level = 0.0f32;

    if tts_debug() {
        eprintln!(
            "xyrion tts: google playback started at +{}ms (device {}Hz, {} chunk(s), {:.2}s buffered)",
            started.elapsed().as_millis(),
            session.device_rate,
            total_chunks,
            first.samples.len() as f64 / first_rate as f64
        );
    }

    loop {
        // Append any chunks that finished decoding while the previous buffer plays.
        while !producer_done {
            match rx.try_recv() {
                Ok(GoogleChunkMsg::Audio(chunk)) => {
                    if chunk.rate == 0 || chunk.samples.is_empty() {
                        continue;
                    }
                    append_playback_samples(
                        &session.state,
                        &chunk.samples,
                        chunk.rate,
                        session.device_rate,
                        volume,
                    );
                    collected.extend_from_slice(&chunk.samples);
                    received += 1;
                    if tts_debug() {
                        eprintln!(
                            "xyrion tts: google chunk {}/{} appended to playback at +{}ms ({:.2}s audio, download {}ms, decode {}ms)",
                            received,
                            total_chunks,
                            started.elapsed().as_millis(),
                            chunk.samples.len() as f64 / chunk.rate as f64,
                            chunk.download_ms,
                            chunk.decode_ms
                        );
                    }
                    if received >= total_chunks {
                        producer_done = true;
                        break;
                    }
                }
                Ok(GoogleChunkMsg::Failed {
                    index,
                    chars,
                    error,
                }) => {
                    producer_done = true;
                    later_failure = Some(GoogleChunkFailure {
                        index,
                        chars,
                        error,
                    });
                    if tts_debug() {
                        eprintln!(
                            "xyrion tts: google chunk {}/{} failed at +{}ms after playback started; ending after the already-received audio",
                            index + 1,
                            total_chunks,
                            started.elapsed().as_millis()
                        );
                    }
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    producer_done = true;
                    if later_failure.is_none() && received < total_chunks {
                        later_failure = Some(GoogleChunkFailure {
                            index: received,
                            chars: 0,
                            error: "Google TTS worker stopped unexpectedly".to_string(),
                        });
                    }
                    break;
                }
            }
        }

        if producer_done {
            let mut guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.finished = true;
        }

        // Orb level from the RMS of the last output block; smoothed for a nicer pulse.
        let block_rms = f32::from_bits(session.level_bits.load(Ordering::Relaxed));
        let target = rms_to_level(block_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            cancelled = true;
            break;
        }

        // Fatal output stream errors (busy/disconnected device, ...) abort playback so
        // the external-player fallback can take over.
        let fatal = session
            .stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            outcome = Err(PlaybackError::recoverable(format!(
                "audio output stream error: {err}"
            )));
            break;
        }

        let (pos_now, total_frames, finished) = {
            let guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (guard.pos, guard.samples.len(), guard.finished)
        };
        if pos_now > last_pos {
            last_pos = pos_now;
            last_progress = Instant::now();
        }
        if done_at.is_none() && finished && pos_now >= total_frames {
            done_at = Some(Instant::now());
        }
        if let Some(drained_at) = done_at {
            // Keep the stream alive briefly so the device can flush its queued buffer.
            if drained_at.elapsed() >= PLAYBACK_DRAIN_GRACE {
                break;
            }
        }

        // Budget: the audio buffered so far plus 45 s of slack (growing as later
        // chunks arrive), capped at 600 s. The slack covers the first-chunk download
        // and slow later chunks (each fetch/decode is bounded by ~8 s/15 s); a stuck
        // output device is caught separately by the stall check once the producer is
        // done, so this only guards against a wedged stream.
        let audio_secs = total_frames as f64 / session.device_rate.max(1) as f64;
        let budget = (audio_secs.ceil() as u64).saturating_add(45).clamp(15, 600);
        if started.elapsed() >= Duration::from_secs(budget) {
            outcome = Err(PlaybackError::fatal(format!(
                "audio playback timed out after {budget}s"
            )));
            break;
        }
        // Once the producer is done, a stream that consumes nothing is stuck; let
        // the fallback try. While chunks are still downloading, waiting is expected.
        if finished && done_at.is_none() && last_progress.elapsed() >= PLAYBACK_STALL_TIMEOUT {
            outcome = Err(PlaybackError::recoverable(
                "audio playback stalled: the output device consumed no audio",
            ));
            break;
        }

        std::thread::sleep(Duration::from_millis(PLAYBACK_POLL_MS));
    }

    let played = {
        let guard = session
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pos > 0
    };
    // Dropping the session stops the audio thread.
    drop(session);
    if cancelled {
        outcome = Ok(PlaybackOutcome::Cancelled);
    }
    StreamAttempt {
        outcome,
        samples: collected,
        rate: first_rate,
        received,
        producer_done,
        played,
        later_failure,
    }
}

/// Error from [`speak_google`]. `played == true` means audio already reached the
/// output device, so the caller must not replay the reply through another
/// provider (that would double-speak it).
struct GoogleSpeakError {
    message: String,
    played: bool,
}

impl GoogleSpeakError {
    fn before_playback(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            played: false,
        }
    }
}

impl From<String> for GoogleSpeakError {
    fn from(message: String) -> Self {
        Self::before_playback(message)
    }
}

/// Speak `clean_text` with Google Translate TTS: chunk → fetch/decode in a
/// producer thread → stream the chunks through one cpal output stream.
fn speak_google(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    lang: &str,
) -> Result<(), GoogleSpeakError> {
    let started = Instant::now();
    let lang = normalize_google_language(lang);
    let chunks = split_google_tts_chunks(clean_text);
    if chunks.is_empty() {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    let ffmpeg = find_piper("ffmpeg").ok_or_else(|| {
        "ffmpeg was not found; it is needed to decode Google Translate TTS MP3 audio. Install ffmpeg (./install.sh can do it) and retry.".to_string()
    })?;
    let client = google_tts_client()?;
    let total = chunks.len();
    let total_chars: usize = chunks.iter().map(|c| c.chars().count()).sum();
    if tts_debug() {
        let sizes: Vec<String> = chunks
            .iter()
            .map(|c| c.chars().count().to_string())
            .collect();
        eprintln!(
            "xyrion tts: google: lang={lang}, {total_chars} chars in {total} chunk(s) [{}]",
            sizes.join(", ")
        );
    }
    let rx = spawn_google_producer(
        shared.clone(),
        client.clone(),
        ffmpeg,
        lang,
        chunks,
        started,
    )?;

    // Wait for the first decoded chunk. Nothing has been played before this point,
    // so an error here is safe to fall back on (Google → Edge → Piper).
    let first = loop {
        if is_cancelled(shared) {
            return Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(GoogleChunkMsg::Audio(audio)) => break audio,
            Ok(GoogleChunkMsg::Failed {
                index,
                chars,
                error,
            }) => {
                return Err(GoogleSpeakError::before_playback(format!(
                    "Google TTS failed on chunk {}/{} ({} chars): {error}",
                    index + 1,
                    total,
                    chars
                )));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if is_cancelled(shared) {
                    return Ok(());
                }
                return Err(GoogleSpeakError::before_playback(format!(
                    "Google TTS stopped before producing audio (chunk 1/{total})"
                )));
            }
        }
    };
    if is_cancelled(shared) {
        return Ok(());
    }
    if tts_debug() {
        eprintln!(
            "xyrion tts: google first audio ready at +{}ms (chunk 1/{total}, {} chars, {:.2}s audio, download {}ms, decode {}ms)",
            started.elapsed().as_millis(),
            first.chars,
            first.samples.len() as f64 / first.rate.max(1) as f64,
            first.download_ms,
            first.decode_ms
        );
    }

    // Play the first chunk immediately; later chunks are appended to the same
    // output stream as they finish decoding.
    let attempt =
        play_google_stream_via_cpal(shared, audio, voice.volume, &rx, first, total, started);
    let cancelled = matches!(&attempt.outcome, Ok(PlaybackOutcome::Cancelled));
    let mut samples = attempt.samples;
    let mut received = attempt.received;
    let rate = attempt.rate;
    let producer_done = attempt.producer_done;
    let mut later_failure = attempt.later_failure;
    let played_before_fallback = attempt.played;

    let outcome: Result<PlaybackOutcome, GoogleSpeakError> = match attempt.outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            // cpal could not play (or stopped mid-stream). When the external player
            // fallback is allowed, collect any remaining chunks first so it gets the
            // whole reply, then replay the combined buffer through pw-play/paplay/aplay.
            if error.allow_fallback && !producer_done {
                loop {
                    if is_cancelled(shared) {
                        return Ok(());
                    }
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(GoogleChunkMsg::Audio(audio)) => {
                            if audio.rate != 0 && !audio.samples.is_empty() {
                                samples.extend_from_slice(&audio.samples);
                                received += 1;
                            }
                        }
                        Ok(GoogleChunkMsg::Failed {
                            index,
                            chars,
                            error,
                        }) => {
                            later_failure = Some(GoogleChunkFailure {
                                index,
                                chars,
                                error,
                            });
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
            if !error.allow_fallback {
                Err(GoogleSpeakError {
                    message: format!("TTS audio playback failed: {}", error.message),
                    played: played_before_fallback,
                })
            } else {
                if tts_debug() {
                    eprintln!(
                        "xyrion tts: google cpal playback failed: {}; replaying the collected audio via external player",
                        error.message
                    );
                }
                let wav = TempPath::new("xyrion-google", "wav");
                let volume = normalize_volume(voice.volume);
                rewrite_wav_mono16(wav.path(), &samples, rate, volume).map_err(|e| {
                    GoogleSpeakError {
                        message: format!(
                            "could not write Google TTS WAV for external playback: {e}"
                        ),
                        played: played_before_fallback,
                    }
                })?;
                match play_via_external(shared, wav.path(), &samples, rate, 1.0) {
                    Ok(()) => {
                        if tts_debug() {
                            eprintln!("xyrion tts: google external player fallback OK");
                        }
                        Ok(PlaybackOutcome::Completed)
                    }
                    Err(fallback_error) => Err(GoogleSpeakError {
                        message: format!(
                            "TTS audio playback failed: {} External player fallback also failed: {fallback_error}.",
                            error.message
                        ),
                        played: played_before_fallback,
                    }),
                }
            }
        }
    };

    if !cancelled {
        if let Some(failure) = &later_failure {
            let detail = format!(
                "chunk {}/{} ({} chars) failed after playback started; ended gracefully without replaying earlier chunks: {}",
                failure.index + 1,
                total,
                failure.chars,
                failure.error
            );
            if tts_debug() {
                eprintln!("xyrion tts: google {detail}");
            }
            crate::backend::log_tool_error(paths, "tts-google-failed", &detail);
        }
    }
    match outcome {
        Ok(PlaybackOutcome::Cancelled) => Ok(()),
        Ok(PlaybackOutcome::Completed) => {
            if tts_debug() {
                eprintln!(
                    "xyrion tts: google done at +{}ms ({} chunk(s) played, {:.2}s audio, {} chars requested)",
                    started.elapsed().as_millis(),
                    received,
                    samples.len() as f64 / rate.max(1) as f64,
                    total_chars
                );
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

// ===========================================================================
// Tests (pure helpers only; no microphone, speaker or model required)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioConfig, Config, VoiceConfig};

    fn temp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "xyrion-voice-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&base).expect("create temp dir");
        base
    }

    fn temp_paths(tag: &str) -> (AppPaths, PathBuf) {
        let base = temp_dir(tag);
        let paths = AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        };
        (paths, base)
    }

    #[test]
    fn resample_same_rate_is_identity() {
        let input = vec![0.1, -0.2, 0.3, -0.4];
        assert_eq!(resample_audio(&input, 16_000, 16_000), input);
        assert!(resample_audio(&[], 16_000, 16_000).is_empty());
        assert!(resample_audio(&input, 0, 16_000).is_empty());
    }

    #[test]
    fn resample_decimates_48k_to_16k_by_averaging() {
        // 30 ms at 48 kHz = 1440 input samples -> 480 output samples.
        let mut input = vec![0.25f32; 1440];
        // Make every third frame different so averaging is observable.
        for (i, sample) in input.iter_mut().enumerate() {
            *sample = match i % 3 {
                0 => 0.0,
                1 => 0.3,
                _ => 0.6,
            };
        }
        let out = resample_audio(&input, 48_000, 16_000);
        assert_eq!(out.len(), 480);
        for (i, value) in out.iter().enumerate() {
            let expected = (input[i * 3] + input[i * 3 + 1] + input[i * 3 + 2]) / 3.0;
            assert!(
                (value - expected).abs() < 1e-6,
                "sample {i}: {value} vs {expected}"
            );
        }
        // Box filtering suppresses a Nyquist-rate alternating signal.
        let alternating: Vec<f32> = (0..1440)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let down = resample_audio(&alternating, 48_000, 16_000);
        assert!(
            down.iter().all(|v| v.abs() < 0.5),
            "aliasing was not suppressed: {:?}",
            &down[..8]
        );
    }

    #[test]
    fn resample_44k1_to_16k_has_expected_length() {
        let input = vec![0.5f32; 44_100];
        let out = resample_audio(&input, 44_100, 16_000);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|v| (*v - 0.5).abs() < 1e-4));
    }

    #[test]
    fn resample_upsamples_22k05_to_48k_with_linear_interpolation() {
        let input: Vec<f32> = (0..100).map(|i| i as f32 / 100.0).collect();
        let out = resample_audio(&input, 22_050, 48_000);
        let expected_len = ((100.0f64 * 48_000.0 / 22_050.0).round()) as usize;
        assert_eq!(out.len(), expected_len);
        assert!((out[0] - 0.0).abs() < 1e-6);
        // The last output lands at or past the final input sample and is clamped to it.
        assert!((out[out.len() - 1] - 0.99).abs() < 1e-5);
        // Monotonic ramp stays monotonic after interpolation.
        assert!(out.windows(2).all(|pair| pair[1] >= pair[0] - 1e-6));
    }

    #[test]
    fn rms_and_level_helpers() {
        assert_eq!(rms_slice(&[]), 0.0);
        assert!((rms_slice(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-6);
        assert_eq!(rms_to_level(0.0), 0.0);
        assert_eq!(rms_to_level(0.1), 0.6);
        assert_eq!(rms_to_level(1.0), 1.0);
        assert_eq!(rms_to_level(f32::NAN), 0.0);

        // Interleaved stereo: [L, R] averaged to mono before RMS.
        let interleaved = [1.0f32, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]; // 4 frames, each -> 0.5
        assert!((rms_interleaved(&interleaved, 2) - 0.5).abs() < 1e-6);
        assert_eq!(rms_interleaved(&[], 2), 0.0);
        assert_eq!(rms_interleaved(&[1.0, 2.0], 0), 0.0);

        let mono = downmix_interleaved(&[1.0, 0.0, 0.0, 1.0, 0.5, 0.5], 2);
        assert_eq!(mono, vec![0.5, 0.5, 0.5]);
        assert_eq!(downmix_interleaved(&[0.2, 0.4, 0.6], 2), vec![0.3]); // partial frame dropped
        assert!(downmix_interleaved(&[0.2], 0).is_empty());
    }

    #[test]
    fn hold_recording_ignores_silence_and_stops_only_at_safety_cap() {
        // Normal recording stops after silence_ms once speech happened.
        assert!(record_should_stop(false, true, 800, 2_000, 800, 15_000));
        assert!(!record_should_stop(false, true, 100, 2_000, 800, 15_000));
        // Hold-to-talk ignores mid-speech silence and the 15 s max_record_ms.
        assert!(!record_should_stop(true, true, 5_000, 2_000, 450, 15_000));
        assert!(!record_should_stop(true, false, 0, 20_000, 450, 15_000));
        assert!(!record_should_stop(true, true, 0, 59_000, 450, 15_000));
        // 60 s safety cap still ends a stuck key.
        assert!(record_should_stop(true, true, 0, 60_000, 450, 15_000));
        assert!(record_should_stop(true, false, 0, 60_000, 450, 15_000));
    }

    #[test]
    fn trim_near_silence_keeps_speech_with_padding() {
        let rate = 16_000u32;
        let half_sec = rate as usize / 2;
        // 0.5 s silence, 0.5 s loud tone, 0.8 s silence.
        let mut audio = vec![0.0f32; half_sec];
        for i in 0..half_sec {
            let t = i as f32 / rate as f32;
            audio.push(0.4 * (2.0 * std::f32::consts::PI * 220.0 * t).sin());
        }
        audio.extend(std::iter::repeat(0.0).take((rate as usize * 8) / 10));
        let trimmed = trim_near_silence(&audio, rate, 0.02);

        // 100 ms pre-roll + 500 ms tone + 150 ms post-roll = 750 ms (frame-aligned).
        let pre_roll = rate as usize / 10;
        let post_roll = (rate as usize * 15) / 100;
        let expected = pre_roll + half_sec + post_roll;
        assert!(
            (trimmed.len() as i64 - expected as i64).abs() <= 320,
            "expected ~{expected} samples, got {}",
            trimmed.len()
        );

        let hundred_ms = rate as usize / 10;
        let fifty_ms = rate as usize / 20;
        // The 100 ms pre-roll is silence, then the tone starts.
        assert_eq!(rms_slice(&trimmed[..hundred_ms]), 0.0);
        let early_tone = rms_slice(&trimmed[hundred_ms..hundred_ms + fifty_ms]);
        assert!(
            early_tone > 0.05,
            "tone onset was trimmed, rms={early_tone}"
        );
        // The tone is kept to its end, and the clip ends with the short silent post-roll.
        let tone_end = trimmed.len() - post_roll;
        let late_tone = rms_slice(&trimmed[tone_end - fifty_ms..tone_end]);
        assert!(late_tone > 0.05, "tone tail was trimmed, rms={late_tone}");
        assert!(
            rms_slice(&trimmed[trimmed.len() - fifty_ms..]) < 0.01,
            "post-roll should be silence"
        );

        // Pure silence is returned unchanged (caller decides what to do with it).
        let silence = vec![0.0f32; 1000];
        assert_eq!(trim_near_silence(&silence, rate, 0.02), silence);
    }

    #[test]
    fn decode_wav_mono_handles_16bit_stereo_and_float() {
        let dir = temp_dir("wav");
        let stereo_path = dir.join("stereo16.wav");
        {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 22_050,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&stereo_path, spec).unwrap();
            // Frames: (1.0, 0.0), (0.5, 0.5), (-1.0, 0.0)
            for value in [i16::MAX, 0, 16_384, 16_384, i16::MIN, 0] {
                writer.write_sample(value).unwrap();
            }
            writer.finalize().unwrap();
        }
        let (mono, rate) = decode_wav_mono(&stereo_path).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.5).abs() < 0.01, "frame 0: {}", mono[0]);
        assert!((mono[1] - 0.5).abs() < 0.01, "frame 1: {}", mono[1]);
        assert!((mono[2] + 0.5).abs() < 0.01, "frame 2: {}", mono[2]);

        let float_path = dir.join("mono32f.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(&float_path, spec).unwrap();
            for value in [0.25f32, -0.5, 0.0] {
                writer.write_sample(value).unwrap();
            }
            writer.finalize().unwrap();
        }
        let (mono, rate) = decode_wav_mono(&float_path).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.25).abs() < 1e-6);
        assert!((mono[1] + 0.5).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_wav_mono16_applies_volume_and_roundtrips() {
        let dir = temp_dir("rewrite");
        let path = dir.join("scaled.wav");
        let mono = vec![1.0f32, -1.0, 0.5, 0.0];
        rewrite_wav_mono16(&path, &mono, 22_050, 0.5).unwrap();
        let (decoded, rate) = decode_wav_mono(&path).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(decoded.len(), 4);
        assert!((decoded[0] - 0.5).abs() < 0.001);
        assert!((decoded[1] + 0.5).abs() < 0.001);
        assert!((decoded[2] - 0.25).abs() < 0.001);
        assert!(decoded[3].abs() < 0.001);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_paths_default_and_custom() {
        let (paths, base) = temp_paths("modelpaths");
        let voice = VoiceConfig::default();
        assert_eq!(stt_model_path(&paths, &voice), paths.default_stt_model());
        assert_eq!(tts_model_path(&paths, &voice), paths.default_tts_model());
        assert!(stt_model_path(&paths, &voice).ends_with("ggml-small-q5_1.bin"));
        assert!(tts_model_path(&paths, &voice).ends_with("id_ID-news_tts-medium.onnx"));

        let mut custom = VoiceConfig::default();
        custom.stt_model = "  /opt/models/ggml-tiny.bin  ".into();
        custom.tts_model = "/opt/voices/en_US-lessac-medium.onnx".into();
        assert_eq!(
            stt_model_path(&paths, &custom),
            PathBuf::from("/opt/models/ggml-tiny.bin")
        );
        assert_eq!(
            tts_model_path(&paths, &custom),
            PathBuf::from("/opt/voices/en_US-lessac-medium.onnx")
        );

        // Tilde expansion respects HOME.
        let home = home_dir();
        custom.stt_model = "~/models/stt.bin".into();
        assert_eq!(stt_model_path(&paths, &custom), home.join("models/stt.bin"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn find_piper_checks_explicit_path() {
        let dir = temp_dir("piper");
        let binary = dir.join("my-piper");
        fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(find_piper(binary.to_str().unwrap()), Some(binary.clone()));

        // Non-executable files are rejected.
        let plain = dir.join("not-executable");
        fs::write(&plain, "plain").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(find_piper(plain.to_str().unwrap()), None);
        assert_eq!(find_piper("/definitely/not/here/piper"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn piper_attempt_commands_order() {
        let model = Path::new("/models/voice.onnx");
        let wav = Path::new("/tmp/out.wav");

        let plain = piper_attempt_commands(model, wav, None);
        assert_eq!(plain.len(), 2);
        assert_eq!(
            plain[0],
            vec![
                OsString::from("-m"),
                OsString::from("/models/voice.onnx"),
                OsString::from("-f"),
                OsString::from("/tmp/out.wav"),
            ]
        );
        assert_eq!(
            plain[1],
            vec![
                OsString::from("--model"),
                OsString::from("/models/voice.onnx"),
                OsString::from("--output_file"),
                OsString::from("/tmp/out.wav"),
            ]
        );

        let with_speed = piper_attempt_commands(model, wav, Some(0.8));
        assert_eq!(with_speed.len(), 4);
        assert!(
            with_speed[0].ends_with(&[OsString::from("--length_scale"), OsString::from("0.800")])
        );
        // The no-speed retry still exists in case a Piper build rejects the flag.
        assert!(!with_speed[1].contains(&OsString::from("--length_scale")));
        assert!(with_speed[2].contains(&OsString::from("--output_file")));
        assert!(with_speed[3].ends_with(&[
            OsString::from("--output_file"),
            OsString::from("/tmp/out.wav")
        ]));
    }

    #[test]
    fn piper_cli_rejection_detection() {
        assert!(is_piper_cli_rejection(
            "piper: error: unrecognized arguments: -m x -f y"
        ));
        assert!(is_piper_cli_rejection(
            "piper: error: argument --output_file: ignored"
        ));
        // Old argparse reports a missing required long option when `-m` is unknown.
        assert!(is_piper_cli_rejection(
            "usage: piper [-h] --model MODEL\npiper: error: the following arguments are required: --model"
        ));
        assert!(!is_piper_cli_rejection(
            "ValueError: Unable to find voice: /models/missing.onnx"
        ));
        assert!(!is_piper_cli_rejection(
            "Traceback (most recent call last):\n  File ...\nOSError: config missing"
        ));
        assert!(!is_piper_cli_rejection(""));
    }

    #[test]
    fn volume_and_error_helpers() {
        assert_eq!(normalize_volume(1.0), 1.0);
        assert_eq!(normalize_volume(0.25), 0.25);
        assert_eq!(normalize_volume(-1.0), 0.0);
        assert_eq!(normalize_volume(9.0), 2.0);
        assert_eq!(normalize_volume(f32::NAN), 1.0);

        assert_eq!(tail_chars("0123456789", 4), "…6789");
        assert_eq!(tail_chars("short", 10), "short");
        assert_eq!(tail_chars("abc", 0), "");

        assert_eq!(
            companion_config_path(Path::new("/models/voice.onnx")),
            PathBuf::from("/models/voice.onnx.json")
        );
        assert_eq!(
            piper_missing_config_hint(Path::new("/models/voice.onnx")),
            Some(
                "Piper voice config '/models/voice.onnx.json' is missing next to the model; the .onnx file needs a matching .onnx.json in the same folder.".to_string()
            )
        );
    }

    #[test]
    fn audio_config_defaults_are_usable() {
        let audio = AudioConfig::default();
        assert_eq!(audio.vad_threshold, 0.02);
        assert_eq!(audio.silence_ms, 800);
        assert_eq!(audio.max_record_ms, 15_000);
        // Default config used by the backend (sanity check for the constants above).
        let cfg = Config::default();
        assert!(cfg.voice.enabled);
        assert_eq!(cfg.voice.stt_language, "auto");
    }

    #[test]
    fn google_chunk_split_respects_limit_and_roundtrips() {
        // Short text stays in one chunk and keeps its punctuation intact.
        let short = "Halo! Apa kabar? Saya baik.";
        assert_eq!(
            split_google_tts_chunks(short),
            vec!["Halo! Apa kabar? Saya baik.".to_string()]
        );
        assert!(split_google_tts_chunks("").is_empty());
        assert!(split_google_tts_chunks("   \n\t ").is_empty());

        // Short sentences are packed together up to the limit.
        assert_eq!(
            split_tts_chunks("Satu. Dua. Tiga.", 20),
            vec!["Satu. Dua. Tiga.".to_string()]
        );
        assert_eq!(
            split_tts_chunks("Halo! Apa kabar? Saya baik.", 20),
            vec!["Halo! Apa kabar?".to_string(), "Saya baik.".to_string()]
        );

        // A multi-sentence Indonesian reply over 180 chars splits at sentence
        // boundaries, every chunk fits, and joining with spaces restores the text.
        let long = "Halo, saya Xyrion, asisten suara kamu. Hari ini saya sudah membantumu mengerjakan beberapa tugas penting. \
                    Jangan lupa istirahat dan minum air putih ya! Kalau ada pertanyaan lain, tanyakan saja kapan pun. Terima kasih sudah mengobrol.";
        let chunks = split_google_tts_chunks(long);
        assert!(chunks.len() >= 2, "expected split, got {chunks:?}");
        for chunk in &chunks {
            assert!(!chunk.is_empty());
            assert!(
                chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS,
                "chunk too long ({}): {chunk}",
                chunk.chars().count()
            );
        }
        assert_eq!(chunks.join(" "), normalize_tts_text(long));
        // Everything except the tail keeps its sentence punctuation at the end.
        for chunk in &chunks[..chunks.len() - 1] {
            let last = chunk.chars().last().unwrap();
            assert!(
                matches!(last, '.' | '!' | '?' | '"' | ')' | ']'),
                "chunk does not end on punctuation: {chunk:?}"
            );
        }

        // Whitespace (newlines, tabs, repeated spaces) is normalized before splitting.
        let multiline = "Halo!\n\n  Apa kabar?\tSaya   baik.  ";
        let normalized = normalize_tts_text(multiline);
        assert_eq!(normalized, "Halo! Apa kabar? Saya baik.");
        assert_eq!(split_google_tts_chunks(multiline).join(" "), normalized);

        // An over-long sentence without punctuation wraps at word boundaries.
        let no_punct = "kata ".repeat(80);
        let chunks = split_google_tts_chunks(&no_punct);
        assert!(
            chunks.len() >= 3,
            "expected 3+ chunks, got {}",
            chunks.len()
        );
        for chunk in &chunks {
            assert!(chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS);
            assert!(!chunk.starts_with(' ') && !chunk.ends_with(' '));
        }
        assert_eq!(chunks.join(" "), normalize_tts_text(&no_punct));

        // Closing quotes/brackets stay attached to their sentence and no break is
        // introduced inside a decimal.
        let quoted = "Dia bilang, \"Halo!\" lalu pergi. Nilainya 3.14 poin. (Selesai.)";
        let chunks = split_tts_chunks(quoted, 30);
        assert_eq!(
            chunks,
            vec![
                "Dia bilang, \"Halo!\"".to_string(),
                "lalu pergi.".to_string(),
                "Nilainya 3.14 poin. (Selesai.)".to_string(),
            ]
        );
        assert_eq!(chunks.join(" "), quoted);
    }

    #[test]
    fn google_chunk_split_is_utf8_safe() {
        // Multibyte Chinese without spaces: the whole reply is one "token", so it
        // is hard-split on char boundaries (never mid-codepoint); concatenating the
        // chunks reproduces the original text exactly.
        let chinese = "你好，世界！这是一个测试句子。".repeat(13);
        assert_eq!(chinese.chars().count(), 195);
        let chunks = split_google_tts_chunks(&chinese);
        assert!(chunks.len() >= 2, "expected split, got {}", chunks.len());
        for chunk in &chunks {
            assert!(!chunk.is_empty());
            assert!(chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS);
            assert!(!chunk.contains('\u{FFFD}'));
        }
        assert_eq!(chunks.concat(), chinese);
        assert_eq!(chunks[0].chars().count(), GOOGLE_TTS_MAX_CHARS);

        // Chinese with spaces after sentences splits at sentence boundaries and
        // round-trips through the normalized text.
        let chinese_spaced = "你好，世界！ 这是一个测试句子。 ".repeat(12);
        let chunks = split_google_tts_chunks(&chinese_spaced);
        assert!(chunks.len() >= 2, "expected split, got {}", chunks.len());
        for chunk in &chunks {
            assert!(chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS);
        }
        assert_eq!(chunks.join(" "), normalize_tts_text(&chinese_spaced));

        // Accents and emoji in Indonesian/English text.
        let accented = "Halo, dunia! Ini tes suara dengan aksen é, à, ü, ñ, dan emoji 😀🎉 yang panjang sekali. ".repeat(5);
        let chunks = split_google_tts_chunks(&accented);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS);
        }
        assert_eq!(chunks.join(" "), normalize_tts_text(&accented));

        // A single multibyte token longer than the limit is hard-split on char
        // boundaries (no panic, no mid-codepoint slicing).
        let token = "é".repeat(400);
        let chunks = split_google_tts_chunks(&token);
        assert!(chunks.len() >= 3);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= GOOGLE_TTS_MAX_CHARS);
        }
        assert_eq!(chunks.concat(), token);

        let emoji = "😀".repeat(200);
        let chunks = split_google_tts_chunks(&emoji);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].chars().count(), 180);
        assert_eq!(chunks[1].chars().count(), 20);
        assert_eq!(chunks.concat(), emoji);
        assert!(chunks.iter().all(|c| !c.contains('\u{FFFD}')));
    }

    #[test]
    fn google_language_normalization_and_fallbacks() {
        assert_eq!(normalize_google_language("id-ID"), "id");
        assert_eq!(normalize_google_language("id_ID"), "id");
        assert_eq!(normalize_google_language("  ID-id  "), "id");
        assert_eq!(normalize_google_language("id"), "id");
        assert_eq!(normalize_google_language("en-US"), "en");
        assert_eq!(normalize_google_language("en_GB"), "en");
        assert_eq!(normalize_google_language("zh-CN"), "zh-CN");
        assert_eq!(normalize_google_language("zh-TW"), "zh-TW");
        assert_eq!(normalize_google_language("zh-HK"), "zh");
        assert_eq!(normalize_google_language("ja-JP"), "ja");
        assert_eq!(normalize_google_language("ms-MY"), "ms");
        assert_eq!(normalize_google_language(""), "id");
        assert_eq!(normalize_google_language("   "), "id");
        assert_eq!(normalize_google_language("und"), "id");
        assert_eq!(normalize_google_language("auto"), "id");

        // google:auto follows the reply language; explicit voices pin theirs.
        assert_eq!(google_language_for(None, "id-ID"), "id");
        assert_eq!(google_language_for(None, "en-US"), "en");
        assert_eq!(google_language_for(None, "zh-CN"), "zh-CN");
        assert_eq!(google_language_for(None, "zh-TW"), "zh-TW");
        assert_eq!(google_language_for(None, "und"), "id");
        assert_eq!(google_language_for(Some("id"), "en-US"), "id");
        assert_eq!(google_language_for(Some("en-US"), "id-ID"), "en");

        // Edge picks a curated voice per reply language.
        assert_eq!(edge_default_voice("id"), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("id-ID"), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("en"), "en-US-AriaNeural");
        assert_eq!(edge_default_voice("en-US"), "en-US-AriaNeural");
        assert_eq!(edge_default_voice("ja-JP"), "ja-JP-NanamiNeural");
        assert_eq!(edge_default_voice("zh-CN"), "zh-CN-XiaoxiaoNeural");
        assert_eq!(edge_default_voice("zh-TW"), "zh-CN-XiaoxiaoNeural");
        assert_eq!(edge_default_voice("ms-MY"), "ms-MY-YasminNeural");
        assert_eq!(edge_default_voice(""), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("und"), "id-ID-ArdiNeural");
        // Every mapped reply language picks a real curated Edge voice.
        for lang in [
            "id", "en", "ja", "zh-CN", "zh-TW", "ko", "fr", "de", "es", "ru", "pt", "hi", "th",
            "vi", "ar", "tr", "ms",
        ] {
            let voice = edge_default_voice(lang);
            assert!(
                EDGE_VOICES.iter().any(|(name, _, _)| *name == voice),
                "{lang} -> {voice}"
            );
        }
    }

    #[test]
    fn google_request_url_encodes_text_and_validation_helpers() {
        let text = "Halo, apa kabar? 100% & selesai — ya!";
        let url = google_tts_url("id", text);
        assert!(url.starts_with("https://translate.google.com/translate_tts?"));
        assert!(!url.contains(' '));
        let pairs: HashMap<String, String> = reqwest::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(pairs.get("ie").map(String::as_str), Some("UTF-8"));
        assert_eq!(pairs.get("client").map(String::as_str), Some("tw-ob"));
        assert_eq!(pairs.get("tl").map(String::as_str), Some("id"));
        assert_eq!(pairs.get("q").map(String::as_str), Some(text));
        assert_eq!(pairs.get("total").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("idx").map(String::as_str), Some("0"));
        assert_eq!(
            pairs.get("textlen"),
            Some(&text.chars().count().to_string())
        );
        assert_eq!(pairs.get("ttsspeed").map(String::as_str), Some("1"));

        // Multibyte text: `textlen` is the character count, not bytes.
        let zh = google_tts_url("zh-CN", "你好世界");
        let zh_pairs: HashMap<String, String> = reqwest::Url::parse(&zh)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(zh_pairs.get("tl").map(String::as_str), Some("zh-CN"));
        assert_eq!(zh_pairs.get("q").map(String::as_str), Some("你好世界"));
        assert_eq!(zh_pairs.get("textlen").map(String::as_str), Some("4"));

        // MP3 / content-type validation rejects HTML error pages.
        assert!(looks_like_mp3(&[0xFF, 0xF3, 0x84, 0xC4, 0x00]));
        assert!(looks_like_mp3(b"ID3\x04\x00\x00"));
        assert!(!looks_like_mp3(b"<html><body>error</body></html>"));
        assert!(!looks_like_mp3(&[0xFF]));
        assert!(!looks_like_mp3(&[]));
        assert!(is_audio_mpeg_content_type("audio/mpeg"));
        assert!(is_audio_mpeg_content_type("audio/mpeg; charset=utf-8"));
        assert!(is_audio_mpeg_content_type("audio/mp3"));
        assert!(!is_audio_mpeg_content_type("text/html; charset=utf-8"));
        assert!(!is_audio_mpeg_content_type(""));
        assert_eq!(response_snippet(b"  \n\t "), "<empty>");
        assert!(response_snippet(b"<html>bad request</html>").contains("bad request"));
    }

    #[test]
    fn google_voice_ids_resolve_and_language_overrides_work() {
        let (paths, base) = temp_paths("googlevoice");
        assert!(matches!(
            parse_voice_id("google:auto", &paths),
            ResolvedVoice::Google(None)
        ));
        assert!(matches!(
            parse_voice_id("google:", &paths),
            ResolvedVoice::Google(None)
        ));
        assert!(matches!(
            parse_voice_id(" google:AUTO ", &paths),
            ResolvedVoice::Google(None)
        ));
        for (id, expected) in [
            ("google:id-ID", "id"),
            ("google:en-US", "en"),
            ("google:zh-CN", "zh-CN"),
            ("google:zh-TW", "zh-TW"),
            ("google:ja-JP", "ja"),
        ] {
            match parse_voice_id(id, &paths) {
                ResolvedVoice::Google(Some(lang)) => assert_eq!(lang, expected, "{id}"),
                _ => panic!("expected Google voice for {id}"),
            }
        }
        // Existing providers still parse as before.
        assert!(matches!(
            parse_voice_id("edge:id-ID-ArdiNeural", &paths),
            ResolvedVoice::Edge(name) if name == "id-ID-ArdiNeural"
        ));
        match parse_voice_id("piper:indo_goreng", &paths) {
            ResolvedVoice::Piper(path) => {
                assert_eq!(path, paths.piper_voices_dir().join("indo_goreng.onnx"))
            }
            _ => panic!("expected Piper"),
        }

        // Default `google:auto` follows the reply language; per-language overrides
        // still win for their language and the default is used otherwise.
        let mut voice = VoiceConfig::default();
        voice.default_voice = "google:auto".into();
        assert!(matches!(
            resolve_voice(&voice, &paths, "id-ID"),
            ResolvedVoice::Google(None)
        ));
        assert!(matches!(
            resolve_voice(&voice, &paths, ""),
            ResolvedVoice::Google(None)
        ));
        voice
            .language_voices
            .insert("en".into(), "google:en-US".into());
        match resolve_voice(&voice, &paths, "en-US") {
            ResolvedVoice::Google(Some(lang)) => assert_eq!(lang, "en"),
            _ => panic!("expected google:en-US override"),
        }
        assert!(matches!(
            resolve_voice(&voice, &paths, "id-ID"),
            ResolvedVoice::Google(None)
        ));
        // A mapping can still route a language to Piper or Edge (catch-all `*`).
        voice
            .language_voices
            .insert("id".into(), "piper:id_ID-news_tts-medium".into());
        assert!(matches!(
            resolve_voice(&voice, &paths, "id-ID"),
            ResolvedVoice::Piper(_)
        ));
        voice
            .language_voices
            .insert("*".into(), "edge:id-ID-ArdiNeural".into());
        assert!(matches!(
            resolve_voice(&voice, &paths, "ja-JP"),
            ResolvedVoice::Edge(name) if name == "id-ID-ArdiNeural"
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn catalog_includes_google_voices_near_top_for_id_and_en() {
        let (paths, base) = temp_paths("googlecatalog");
        let voice = VoiceConfig::default();
        let cat = catalog(&paths, &voice);

        for (id, lang) in [
            ("google:auto", "id"),
            ("google:id-ID", "id"),
            ("google:en-US", "en"),
        ] {
            let found = cat
                .iter()
                .find(|v| v.id == id)
                .unwrap_or_else(|| panic!("missing catalog entry for {id}"));
            assert_eq!(found.provider, "google", "{id}");
            assert_eq!(found.language, lang, "{id}");
            assert!(found.installed, "{id} should be installed");
            assert!(!found.downloadable, "{id} should not be downloadable");
            assert!(found.label.contains("Google Translate"), "{}", found.label);
        }

        // Google entries sit at the top of the Indonesian and English groups,
        // ahead of Edge and Piper voices.
        assert_eq!(cat.first().map(|v| v.id.as_str()), Some("google:auto"));
        let id_group: Vec<&str> = cat
            .iter()
            .filter(|v| v.language == "id")
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(&id_group[..2], &["google:auto", "google:id-ID"]);
        let en_group: Vec<&str> = cat
            .iter()
            .filter(|v| v.language == "en")
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(en_group.first().copied(), Some("google:en-US"));
        // Existing providers are still present in the catalog.
        assert!(cat
            .iter()
            .any(|v| v.id == "edge:id-ID-ArdiNeural" && v.provider == "edge"));
        assert!(cat
            .iter()
            .any(|v| v.id == "piper:id_ID-news_tts-medium" && v.provider == "piper"));
        assert!(cat.iter().any(|v| v.id == "edge:en-US-AriaNeural"));
        assert!(cat.iter().any(|v| v.id == "piper:en_US-lessac-medium"));

        // `google:auto` needs no download and is accepted by download_voice.
        let shared = crate::state::new_shared(Config::default());
        assert!(download_voice(&shared, &paths, &voice, "google:auto").is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    // ── v0.14 provider chain ───────────────────────────────────────────────

    #[test]
    fn edge_default_voice_maps_known_languages() {
        // Curated picks: Indonesian → Ardi (male), English → Aria.
        assert_eq!(edge_default_voice("id"), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("id-ID"), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("id_ID"), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("  ID-id  "), "id-ID-ArdiNeural");
        assert_eq!(edge_default_voice("en"), "en-US-AriaNeural");
        assert_eq!(edge_default_voice("en-US"), "en-US-AriaNeural");
        assert_eq!(edge_default_voice("en-GB"), "en-US-AriaNeural");
        // Other languages use the first EDGE_VOICES entry for the language prefix.
        assert_eq!(edge_default_voice("ja-JP"), "ja-JP-NanamiNeural");
        assert_eq!(edge_default_voice("ms"), "ms-MY-YasminNeural");
        // Unknown / unmapped languages fall back to English Aria (not Ardi).
        assert_eq!(edge_default_voice("xx-YY"), "en-US-AriaNeural");
        assert_eq!(edge_default_voice("tlh"), "en-US-AriaNeural");
        // Languages without a curated pick use the first EDGE_VOICES entry for the
        // language prefix (`id`/`en` are the two with curated picks above).
        for (name, _, lang) in EDGE_VOICES {
            let got = edge_default_voice(lang);
            assert!(
                EDGE_VOICES.iter().any(|(n, _, _)| *n == got),
                "{lang} -> {got} is not a curated Edge voice"
            );
            if *lang != "id" && *lang != "en" {
                assert_eq!(&got, name, "{lang} should use the first entry");
            }
        }
        // `id`/`en` deliberately prefer the curated pick over the first entry
        // (`id-ID-GadisNeural` / `en-US-GuyNeural` respectively are not used).
        assert_eq!(edge_default_voice("id"), EDGE_VOICES[1].0);
        assert_eq!(edge_default_voice("en"), "en-US-AriaNeural");
    }

    #[test]
    fn resolve_chain_follows_tts_order() {
        let (paths, base) = temp_paths("chain-order");
        let providers = |voice: &VoiceConfig| -> Vec<&'static str> {
            resolve_chain(voice, &paths, "id-ID")
                .iter()
                .map(|v| v.provider().as_str())
                .collect()
        };

        // Default config: edge → google → piper, in that order.
        let mut voice = VoiceConfig::default();
        assert_eq!(voice.tts_order.as_deref(), Some("edge,google,piper"));
        assert_eq!(providers(&voice), vec!["edge", "google", "piper"]);

        // Explicit single provider.
        voice.tts_order = Some("piper".into());
        assert_eq!(providers(&voice), vec!["piper"]);

        // Two-provider order is preserved exactly.
        voice.tts_order = Some("google,piper".into());
        assert_eq!(providers(&voice), vec!["google", "piper"]);

        // Unknown/duplicate values are dropped, order kept.
        voice.tts_order = Some(" Google , nope, piper,google ".into());
        assert_eq!(providers(&voice), vec!["google", "piper"]);

        // Empty/unparseable order falls back to the v0.14 default.
        voice.tts_order = Some("nope".into());
        assert_eq!(providers(&voice), vec!["edge", "google", "piper"]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_chain_none_order_piper_voice_is_piper_only() {
        let (paths, base) = temp_paths("chain-none");
        let mut voice = VoiceConfig::default();
        // Pre-v0.14 config: no tts_order, user clearly pinned a local Piper voice.
        voice.tts_order = None;
        voice.default_voice = "piper:foo".into();
        let chain = resolve_chain(&voice, &paths, "id-ID");
        assert_eq!(
            chain
                .iter()
                .map(|v| v.provider().as_str())
                .collect::<Vec<_>>(),
            vec!["piper"]
        );
        match &chain[0] {
            ResolvedVoice::Piper(model) => {
                assert_eq!(model, &paths.piper_voices_dir().join("foo.onnx"))
            }
            _ => panic!("expected Piper voice"),
        }

        // A pre-v0.14 config with an online default voice migrates to the default
        // chain (the migration itself happens in Config::migrate, but the resolver
        // must already behave correctly before that runs).
        voice.default_voice = "google:auto".into();
        assert_eq!(
            resolve_chain(&voice, &paths, "id-ID")
                .iter()
                .map(|v| v.provider().as_str())
                .collect::<Vec<_>>(),
            vec!["edge", "google", "piper"]
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_chain_picks_a_voice_per_provider() {
        let (paths, base) = temp_paths("chain-voices");
        let mut voice = VoiceConfig::default();
        voice.default_voice = "google:auto".into();

        // Edge gets the curated default for the reply language.
        let chain = resolve_chain(&voice, &paths, "id-ID");
        match &chain[0] {
            ResolvedVoice::Edge(name) => assert_eq!(name, "id-ID-ArdiNeural"),
            other => panic!("expected Edge, got {}", other.describe()),
        }
        // `default_voice = google:auto` pins Google to auto, i.e. it follows the
        // reply language at speak time (`Google(None)`).
        assert!(
            matches!(&chain[1], ResolvedVoice::Google(None)),
            "google:auto should stay auto, got {}",
            chain[1].describe()
        );
        assert_eq!(chain[1].describe(), "google:auto");

        // Without a Google-pinned default voice, Google gets an eagerly normalized
        // `google:<language>` for the reply language.
        voice.default_voice = "piper:en_US-amy-medium".into();
        match &resolve_chain(&voice, &paths, "id-ID")[1] {
            ResolvedVoice::Google(Some(lang)) => assert_eq!(lang, "id"),
            other => panic!("expected Google(id), got {}", other.describe()),
        }
        assert_eq!(
            resolve_chain(&voice, &paths, "en-US")[1].describe(),
            "google:en"
        );
        assert_eq!(
            resolve_chain(&voice, &paths, "zh-TW")[1].describe(),
            "google:zh-TW"
        );
        assert_eq!(
            resolve_chain(&voice, &paths, "und")[1].describe(),
            "google:id"
        );
        // Piper uses the configured/default model.
        match &chain[2] {
            ResolvedVoice::Piper(model) => assert_eq!(model, &tts_model_path(&paths, &voice)),
            other => panic!("expected Piper, got {}", other.describe()),
        }

        // A default voice pinned to one provider is used for that provider only;
        // the others still get their own language defaults.
        voice.default_voice = "edge:en-US-GuyNeural".into();
        let chain = resolve_chain(&voice, &paths, "id-ID");
        assert_eq!(chain[0].describe(), "edge:en-US-GuyNeural");
        assert_eq!(chain[1].describe(), "google:id", "google still follows id");
        voice.default_voice = "piper:en_US-amy-medium".into();
        let chain = resolve_chain(&voice, &paths, "id-ID");
        assert_eq!(
            chain[2].describe(),
            format!(
                "piper:{}",
                paths
                    .piper_voices_dir()
                    .join("en_US-amy-medium.onnx")
                    .display()
            )
        );

        // Per-language overrides only apply to the provider they target.
        voice.default_voice = "piper:en_US-amy-medium".into();
        voice
            .language_voices
            .insert("en".into(), "edge:en-US-GuyNeural".into());
        let en = resolve_chain(&voice, &paths, "en-US");
        assert_eq!(en[0].describe(), "edge:en-US-GuyNeural");
        assert_eq!(en[1].describe(), "google:en");
        // `id` has no override: both providers use their curated defaults.
        let id = resolve_chain(&voice, &paths, "id-ID");
        assert_eq!(id[0].describe(), "edge:id-ID-ArdiNeural");
        assert_eq!(id[1].describe(), "google:id");

        // A `google:` override for a language pins Google's voice there.
        voice
            .language_voices
            .insert("ja".into(), "google:ja-JP".into());
        assert_eq!(
            resolve_chain(&voice, &paths, "ja-JP")[1].describe(),
            "google:ja"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn should_try_next_only_before_audio_played() {
        // Nothing played and at least one provider tried → keep walking.
        assert!(should_try_next(false, 1));
        assert!(should_try_next(false, 2));
        // Audio already reached the device → never replay through the next provider.
        assert!(!should_try_next(true, 1));
        assert!(!should_try_next(true, 3));
        // Defensive: a chain walk always has attempted >= 1 provider.
        assert!(!should_try_next(false, 0));
    }
}

// ===========================================================================
// Voice catalog, downloads, speech sanitizer and wake-word listener (v0.2)
// ===========================================================================

struct PiperCatalogEntry {
    id: &'static str,
    label: &'static str,
    language: &'static str,
    onnx_url: &'static str,
    json_url: &'static str,
    onnx_file: &'static str,
    json_file: &'static str,
}

const PIPER_CATALOG: &[PiperCatalogEntry] = &[
    PiperCatalogEntry {
        id: "piper:id_ID-news_tts-medium",
        label: "News TTS — Indonesian (female)",
        language: "id",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx.json",
        onnx_file: "id_ID-news_tts-medium.onnx",
        json_file: "id_ID-news_tts-medium.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:indo_goreng",
        label: "Indo Goreng — Indonesian (male)",
        language: "id",
        onnx_url: "https://huggingface.co/psilab/piper-tts-finetune/resolve/main/tts-model/id/indo_goreng.onnx",
        json_url: "https://huggingface.co/psilab/piper-tts-finetune/resolve/main/tts-model/id/indo_goreng.onnx.json",
        onnx_file: "indo_goreng.onnx",
        json_file: "indo_goreng.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:en_US-lessac-medium",
        label: "Lessac — English (female)",
        language: "en",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/lessac/medium/en_US-lessac-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/lessac/medium/en_US-lessac-medium.onnx.json",
        onnx_file: "en_US-lessac-medium.onnx",
        json_file: "en_US-lessac-medium.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:en_US-amy-medium",
        label: "Amy — English (female)",
        language: "en",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/amy/medium/en_US-amy-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/amy/medium/en_US-amy-medium.onnx.json",
        onnx_file: "en_US-amy-medium.onnx",
        json_file: "en_US-amy-medium.onnx.json",
    },
];

/// (voice name, label, language)
const EDGE_VOICES: &[(&str, &str, &str)] = &[
    ("id-ID-GadisNeural", "Gadis — Indonesian (female)", "id"),
    ("id-ID-ArdiNeural", "Ardi — Indonesian (male)", "id"),
    ("en-US-AriaNeural", "Aria — English US (female)", "en"),
    ("en-US-GuyNeural", "Guy — English US (male)", "en"),
    ("en-GB-SoniaNeural", "Sonia — English UK (female)", "en"),
    ("ja-JP-NanamiNeural", "Nanami — Japanese (female)", "ja"),
    ("zh-CN-XiaoxiaoNeural", "Xiaoxiao — Chinese (female)", "zh"),
    ("ko-KR-SunHiNeural", "SunHi — Korean (female)", "ko"),
    ("ms-MY-YasminNeural", "Yasmin — Malay (female)", "ms"),
    ("fr-FR-DeniseNeural", "Denise — French (female)", "fr"),
    ("de-DE-KatjaNeural", "Katja — German (female)", "de"),
    ("es-ES-ElviraNeural", "Elvira — Spanish (female)", "es"),
    ("ru-RU-SvetlanaNeural", "Svetlana — Russian (female)", "ru"),
    (
        "pt-BR-FranciscaNeural",
        "Francisca — Portuguese BR (female)",
        "pt",
    ),
    ("hi-IN-SwaraNeural", "Swara — Hindi (female)", "hi"),
    ("th-TH-PremwadeeNeural", "Premwadee — Thai (female)", "th"),
    ("vi-VN-HoaiMyNeural", "HoaiMy — Vietnamese (female)", "vi"),
    ("ar-SA-ZariyahNeural", "Zariyah — Arabic (female)", "ar"),
    ("tr-TR-EmelNeural", "Emel — Turkish (female)", "tr"),
];

fn edge_available(voice: &VoiceConfig) -> bool {
    let wanted = voice.edge_binary.trim();
    let wanted = if wanted.is_empty() {
        "edge-tts"
    } else {
        wanted
    };
    find_piper(wanted).is_some()
}

fn guess_language_from_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for prefix in ["id_id", "ind", "indonesia", "id-", "id_"] {
        if lower.starts_with(prefix) {
            return "id".into();
        }
    }
    for prefix in ["en_us", "en_gb", "en-", "en_", "english"] {
        if lower.starts_with(prefix) {
            return "en".into();
        }
    }
    for (prefix, lang) in [
        ("ja", "ja"),
        ("zh", "zh"),
        ("ko", "ko"),
        ("fr", "fr"),
        ("de", "de"),
        ("es", "es"),
        ("ru", "ru"),
        ("pt", "pt"),
        ("ar", "ar"),
        ("hi", "hi"),
        ("th", "th"),
        ("vi", "vi"),
        ("ms", "ms"),
        ("tr", "tr"),
    ] {
        if lower.starts_with(prefix) {
            return lang.into();
        }
    }
    "und".into()
}

/// List all selectable voices: curated downloadable Piper voices, any Piper voice
/// files installed locally, and the curated edge-tts online voices.
pub fn catalog(paths: &AppPaths, voice: &VoiceConfig) -> Vec<VoiceOption> {
    let dir = paths.piper_voices_dir();
    let mut out: Vec<VoiceOption> = Vec::new();
    let mut known_files: Vec<String> = Vec::new();

    for entry in PIPER_CATALOG {
        let installed = dir.join(entry.onnx_file).is_file();
        known_files.push(entry.onnx_file.to_string());
        out.push(VoiceOption {
            id: entry.id.to_string(),
            label: entry.label.to_string(),
            language: entry.language.to_string(),
            provider: "piper".into(),
            installed,
            downloadable: true,
        });
    }

    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("onnx") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if known_files.iter().any(|k| k == file_name) {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("voice")
                .to_string();
            out.push(VoiceOption {
                id: format!("piper:{stem}"),
                label: format!("{stem} — Piper (local)"),
                language: guess_language_from_name(&stem),
                provider: "piper".into(),
                installed: true,
                downloadable: false,
            });
        }
    }

    let edge_ok = edge_available(voice);
    for (id, label, lang) in GOOGLE_VOICES {
        out.push(VoiceOption {
            id: (*id).to_string(),
            label: (*label).to_string(),
            language: (*lang).to_string(),
            provider: "google".into(),
            // Online Google Translate voices need no installation; ffmpeg + internet
            // are checked at speak time.
            installed: true,
            downloadable: false,
        });
    }
    for (name, label, lang) in EDGE_VOICES {
        out.push(VoiceOption {
            id: format!("edge:{name}"),
            label: format!("{label} — Edge online"),
            language: (*lang).to_string(),
            provider: "edge".into(),
            installed: edge_ok,
            downloadable: false,
        });
    }

    out.sort_by(|a, b| {
        let rank = |l: &str| {
            if l == "id" {
                0
            } else if l == "en" {
                1
            } else {
                2
            }
        };
        // Within a language, online voices come first in fallback order: Google
        // (default), then Edge, then local Piper. This puts `google:auto` at the
        // top of the Indonesian group and `google:en-US` at the top of English.
        let provider_rank = |p: &str| match p {
            "google" => 0,
            "edge" => 1,
            "piper" => 2,
            _ => 3,
        };
        rank(&a.language)
            .cmp(&rank(&b.language))
            .then_with(|| provider_rank(&a.provider).cmp(&provider_rank(&b.provider)))
            .then_with(|| a.language.cmp(&b.language))
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    out
}

fn voice_download_urls(id: &str) -> Option<&'static PiperCatalogEntry> {
    PIPER_CATALOG.iter().find(|e| e.id == id)
}

fn download_file(client: &reqwest::blocking::Client, url: &str, dest: &Path) -> Result<(), String> {
    if dest.is_file() && dest.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let response = client
        .get(url)
        .send()
        .map_err(|e| format!("download {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("download {url}: HTTP {}", response.status()));
    }
    let bytes = response
        .bytes()
        .map_err(|e| format!("download {url}: {e}"))?;
    let tmp = dest.with_extension(format!(
        "{}.download",
        dest.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
    Ok(())
}

/// Download a curated Piper voice (`.onnx` + `.onnx.json`) into the local voice
/// directory. For edge voices this only checks that the `edge-tts` binary exists.
pub fn download_voice(
    _shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    voice_id: &str,
) -> Result<(), String> {
    let id = voice_id.trim();
    if let Some(entry) = voice_download_urls(id) {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .user_agent(concat!("xyrion/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let dir = paths.piper_voices_dir();
        download_file(&client, entry.onnx_url, &dir.join(entry.onnx_file))?;
        download_file(&client, entry.json_url, &dir.join(entry.json_file))?;
        return Ok(());
    }
    if id.starts_with("google:") {
        // Google voices are online-only; the catalog marks them installed=true and
        // downloadable=false, so there is nothing to fetch (safety net only).
        return Ok(());
    }
    if id.starts_with("edge:") {
        if edge_available(voice) {
            return Ok(());
        }
        return Err("edge-tts belum terpasang. Jalankan ./install.sh atau `uv tool install edge-tts` lalu simpan symlink edge-tts di ~/.local/bin.".into());
    }
    Err(format!(
        "Voice '{id}' tidak dikenal atau tidak punya URL unduhan."
    ))
}

// ---------------------------------------------------------------------------
// Speech sanitizer (fallback when the model does not return clean `speech`)
// ---------------------------------------------------------------------------

fn parse_markdown_link(chars: &[char], open: usize) -> Option<(String, usize)> {
    let close = chars.get(open)?;
    if *close != '[' {
        return None;
    }
    let label_end = chars[open + 1..].iter().position(|&c| c == ']')? + open + 1;
    if chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let url_end = chars[label_end + 2..].iter().position(|&c| c == ')')? + label_end + 2;
    let label: String = chars[open + 1..label_end].iter().collect();
    Some((label, url_end + 1))
}

fn strip_inline_markdown(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '!' && chars.get(i + 1) == Some(&'[') {
            if let Some((label, next)) = parse_markdown_link(&chars, i + 1) {
                out.push_str(&label);
                i = next;
                continue;
            }
        }
        if c == '[' {
            if let Some((label, next)) = parse_markdown_link(&chars, i) {
                out.push_str(&label);
                i = next;
                continue;
            }
        }
        if c == '<' {
            if let Some(end) = chars[i..].iter().position(|&x| x == '>') {
                // HTML tag or autolink: drop it entirely (URLs are not read aloud).
                i += end + 1;
                continue;
            }
        }
        if c == '`' || c == '*' || c == '~' || c == '_' {
            i += 1;
            continue;
        }
        if c == '\\' {
            if let Some(next) = chars.get(i + 1) {
                out.push(*next);
                i += 2;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Convert Markdown/rich text into clean, speakable plain text. Used only as a
/// fallback (the primary speech text comes from the model's structured answer).
pub fn sanitize_for_tts(text: &str) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut in_table = false;
    let mut code_noted = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_fence {
                in_fence = false;
                if !code_noted {
                    pieces.push("Kode sudah ditampilkan di layar.".into());
                    code_noted = true;
                }
            } else {
                in_fence = true;
                code_noted = false;
            }
            continue;
        }
        if in_fence {
            continue;
        }
        let is_separator = trimmed.contains('|')
            && !trimmed.is_empty()
            && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
        let is_table_row = trimmed.matches('|').count() >= 2
            && (trimmed.starts_with('|') || trimmed.ends_with('|') || trimmed.contains(" | "));
        if is_separator || is_table_row {
            in_table = true;
            continue;
        }
        if in_table {
            in_table = false;
            pieces.push("Tabel sudah ditampilkan di layar.".into());
        }

        let mut line = trimmed.to_string();
        while line.starts_with('#') {
            line.remove(0);
        }
        line = line.trim_start().to_string();
        loop {
            let before = line.clone();
            for prefix in ["> ", "- ", "* ", "+ ", "• "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    line = rest.trim_start().to_string();
                }
            }
            let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let rest = &line[digits.len()..];
                if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                    line = r.trim_start().to_string();
                }
            }
            for prefix in ["[ ] ", "[x] ", "[X] "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    line = rest.to_string();
                }
            }
            if line == before {
                break;
            }
        }
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line.len() >= 3 && line.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
            continue;
        }
        pieces.push(line);
    }
    if in_table {
        pieces.push("Tabel sudah ditampilkan di layar.".into());
    }

    let joined = pieces.join(" ");
    let mut replaced = joined
        .replace("->", " menjadi ")
        .replace("=>", " menjadi ")
        .replace('\u{2014}', ", ")
        .replace('\u{2013}', ", ");
    let stripped = strip_inline_markdown(&replaced);
    replaced.clear();

    let mut spoken = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            '&' => spoken.push_str(" dan "),
            '%' => spoken.push_str(" persen "),
            '→' => spoken.push_str(" menjadi "),
            '≈' => spoken.push_str(" sekitar "),
            '±' => spoken.push_str(" kurang lebih "),
            '×' => spoken.push_str(" kali "),
            '°' => spoken.push_str(" derajat "),
            '#' => spoken.push_str(" nomor "),
            '+' => spoken.push_str(" plus "),
            '=' => spoken.push_str(" sama dengan "),
            '/' | '|' => spoken.push(' '),
            '\n' | '\t' | '\r' => spoken.push(' '),
            c if c.is_alphanumeric() || c.is_whitespace() => spoken.push(c),
            c if ".,!?;:'\"()".contains(c) => spoken.push(c),
            _ => spoken.push(' '),
        }
    }
    let cleaned = spoken
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" ,", ",")
        .replace(" .", ".")
        .replace(" !", "!")
        .replace(" ?", "?")
        .replace(" ;", ";")
        .replace(" :", ":");
    cleaned.trim().to_string()
}

// ---------------------------------------------------------------------------
// Wake-word listener: VAD-gated Whisper tiny + fuzzy phrase match
// ---------------------------------------------------------------------------

/// Hidden debugging aid: `XYRION_WAKE_DEBUG=1 xyrion` logs wake capture VAD
/// levels and Whisper transcripts to stderr without changing behavior.
fn wake_debug() -> bool {
    std::env::var("XYRION_WAKE_DEBUG")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes" || v == "on"
        })
        .unwrap_or(false)
}

fn wake_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

fn levenshtein_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn word_similarity(a: &str, b: &str) -> f32 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let max_len = ac.len().max(bc.len());
    if max_len == 0 {
        return 1.0;
    }
    let dist = levenshtein_chars(&ac, &bc);
    1.0 - (dist as f32 / max_len as f32)
}

/// Rough phonetic consonant skeleton for wake-name matching (v0.12).
/// Whisper transcribes the invented name "Xyrion" very differently across
/// languages ("Seryjan", "Sirions", "Zedion", "Sepion", "Serion"); raw
/// Levenshtein rejects those because vowels/transpositions dominate.
/// Mapping keeps only consonant sounds: x/z -> s, j -> y (then y is dropped as
/// a vowel), c/q -> k, v -> f, ph -> f; vowels + y are removed. Examples:
/// xyrion -> srn, seryjan -> srn, sirions -> srns, zedion -> sdn, sepion -> spn,
/// jarvis -> rvs (rejected), gentlemen -> gntlmn (rejected).
fn wake_fold_char(c: char) -> char {
    // Fold common Latin diacritics so Spanish/Portuguese Whisper output such
    // as "serían" matches the same phonetic skeleton as "serian".
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ñ' => 'n',
        'ç' => 's',
        other => other,
    }
}

fn wake_fold_text(s: &str) -> String {
    s.to_lowercase().chars().map(wake_fold_char).collect()
}

fn wake_phonetic_skeleton(word: &str) -> String {
    let mut out = String::new();
    let lower = wake_fold_text(word);
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == 'p' && i + 1 < chars.len() && chars[i + 1] == 'h' {
            out.push('f');
            i += 2;
            continue;
        }
        let mapped = match c {
            'x' | 'z' | 's' => 's',
            'j' => 'y',
            'c' | 'q' | 'k' => 'k',
            'v' => 'f',
            other => other,
        };
        if !matches!(mapped, 'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'w' | 'h') {
            out.push(mapped);
        }
        i += 1;
    }
    out
}

/// Name token acceptance for the v0.12 fuzzy wake-phrase fallback. Requires a
/// reasonably long token (so "Siri"/"hey siri" cannot match "Xyrion") whose
/// consonant skeleton is close to the expected wake name. Greeting matching is
/// handled separately and must also pass.
fn wake_name_fuzzy_match(candidate: &str, expected: &str) -> bool {
    if candidate.chars().count() < 5 {
        return false;
    }
    let cs = wake_phonetic_skeleton(candidate);
    let es = wake_phonetic_skeleton(expected);
    if cs.len() >= 2 && es.len() >= 2 && word_similarity(&cs, &es) >= 0.6 {
        return true;
    }
    // Fallback for names where the skeleton is too short/degenerate: require
    // a genuinely close raw spelling, not a vague similarity.
    candidate.chars().count() >= 5 && word_similarity(candidate, expected) >= 0.6
}

/// Name-only variant for when Whisper drops the greeting entirely, e.g. the
/// real pre-roll transcript "¡Qué serían!" for "Hei Xyrion". Stricter than the
/// greeting+name branch so ordinary words cannot ride on a loose skeleton:
/// the consonant skeleton must be nearly identical (or the folded raw spelling
/// very close), and the token must still be long enough. "serious" (srs != srn),
/// "gentlemen", "semuanya", "Jarvis", "Siri" are rejected.
fn wake_name_only_match(candidate: &str, expected: &str) -> bool {
    let cand = wake_fold_text(candidate);
    let exp = wake_fold_text(expected);
    if cand.chars().count() < 5 {
        return false;
    }
    let cs = wake_phonetic_skeleton(&cand);
    let es = wake_phonetic_skeleton(&exp);
    if cs.len() >= 2 && es.len() >= 2 && word_similarity(&cs, &es) >= 0.8 {
        return true;
    }
    word_similarity(&cand, &exp) >= 0.6
}

fn wake_greeting_fuzzy_match(candidate: &str, expected: &str) -> bool {
    // "hei"/"hey"/"hai"/"hi"/"hero" match; "halo" and unrelated words do not.
    word_similarity(&wake_fold_text(candidate), &wake_fold_text(expected)) >= 0.4
}

/// Fuzzy wake-phrase matcher: normalises to lower-case alphanumeric words and
/// compares candidate word windows against the configured phrase. Every phrase
/// word must be reasonably similar (so "hey jarvis" does not match "hey xiryuu"
/// at loose thresholds), and the combined similarity must reach `threshold`.
/// Speech-energy check for wake-origin turns whose transcript does not contain

// ---------------------------------------------------------------------------
// Wake capture ring buffer, helper detection parsing, clip saving, wake log
// ---------------------------------------------------------------------------

/// Default length of the wake capture ring buffer (seconds of 16 kHz mono audio).
pub const WAKE_RING_DEFAULT_SECONDS: f32 = 15.0;
/// Trailing seconds saved by manual "wrong"/"miss" actions (capped by the ring).
pub const WAKE_SAVE_CLIP_SECONDS: f32 = 10.0;
/// Manual "wrong" pauses wake listening for this long (plan §3.6).
pub const WAKE_WRONG_PAUSE_SECONDS: u64 = 60;
/// Max lines kept in `logs/wake.jsonl`.
const WAKE_LOG_MAX_LINES: usize = 2000;
/// When over the cap, trim the log to this many newest lines.
const WAKE_LOG_TRIM_TO: usize = 1500;
/// File size threshold above which the log line count is checked (the check is
/// cheap and events are rare, so the log never exceeds `WAKE_LOG_MAX_LINES`).
const WAKE_LOG_CHECK_BYTES: u64 = 64 * 1024;

/// One detection reported by a wake helper (`wake_custom.py` / `wake_kws.py`).
#[derive(Clone, Debug, PartialEq)]
pub struct HelperDetection {
    /// KWS label (`HEY_XIRYUU`) or `"WAKE"` for the custom-model helper.
    pub label: String,
    /// Model score (0 for legacy `DETECTED` lines without numbers).
    pub score: f32,
    /// Trailing window RMS (0 when the helper did not report it).
    pub rms: f32,
    /// Energy-gate result reported by the helper (`true` for legacy lines).
    pub gate: bool,
}

/// Parse a wake helper stdout line. Handles:
/// * `DETECTED WAKE <score> <rms> <energy_gate_ok>` (v0.10 custom helper)
/// * `DETECTED WAKE` (legacy custom helper, no numbers -> score=0, rms=0, gate=true)
/// * `DETECTED <LABEL>` (sherpa KWS helper)
/// * `READY`, `SCORE ...`, debug/other lines -> `None`
///
/// Malformed numeric fields fall back to `0.0`/gate-ok instead of failing, so a
/// truncated line never suppresses a real detection.
pub fn parse_helper_detection(line: &str) -> Option<HelperDetection> {
    let rest = line.trim().strip_prefix("DETECTED ")?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let mut toks = rest.split_whitespace();
    let first = toks.next()?;
    if first == "WAKE" {
        let num = |tok: Option<&str>| -> f32 {
            tok.and_then(|t| t.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .max(0.0)
        };
        let score = num(toks.next());
        let rms = num(toks.next());
        let gate = match toks.next() {
            Some("0") | Some("false") | Some("False") | Some("FALSE") | Some("no") | Some("NO") => {
                false
            }
            _ => true,
        };
        Some(HelperDetection {
            label: "WAKE".into(),
            score,
            rms,
            gate,
        })
    } else {
        Some(HelperDetection {
            label: first.to_string(),
            score: 0.0,
            rms: 0.0,
            gate: true,
        })
    }
}

/// Fixed-capacity mono 16 kHz wake audio ring buffer, plus the most recent
/// detection metadata (used by the manual "wrong" capture). Thread-safe and
/// bounded: old audio is dropped as new audio arrives, so it can never grow
/// without limit even if the consumer stalls.
pub struct WakeRing {
    samples: Mutex<VecDeque<f32>>,
    cap: std::sync::atomic::AtomicUsize,
    last_detection: Mutex<Option<(Instant, HelperDetection)>>,
}

fn ring_capacity(seconds: f32) -> usize {
    let s = if seconds.is_finite() {
        seconds.clamp(1.0, 60.0)
    } else {
        WAKE_RING_DEFAULT_SECONDS
    };
    ((s * TARGET_SAMPLE_RATE as f32).round() as usize).max(1)
}

impl WakeRing {
    pub fn new(seconds: f32) -> Self {
        let cap = ring_capacity(seconds);
        Self {
            samples: Mutex::new(VecDeque::with_capacity(cap.min(16_000 * 20))),
            cap: std::sync::atomic::AtomicUsize::new(cap),
            last_detection: Mutex::new(None),
        }
    }

    /// Current capacity in samples.
    pub fn capacity(&self) -> usize {
        self.cap.load(Ordering::Relaxed)
    }

    /// Current capacity in seconds.
    pub fn capacity_seconds(&self) -> f32 {
        self.capacity() as f32 / TARGET_SAMPLE_RATE as f32
    }

    /// Update the configured ring length; shrinking drops the oldest audio.
    pub fn set_seconds(&self, seconds: f32) {
        let cap = ring_capacity(seconds);
        self.cap.store(cap, Ordering::Relaxed);
        let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        while guard.len() > cap {
            guard.pop_front();
        }
    }

    /// Append mono 16 kHz samples, keeping only the newest `capacity` samples.
    pub fn push(&self, mono_16k: &[f32]) {
        if mono_16k.is_empty() {
            return;
        }
        let cap = self.capacity().max(1);
        let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        let incoming = if mono_16k.len() >= cap {
            &mono_16k[mono_16k.len() - cap..]
        } else {
            mono_16k
        };
        let overflow = (guard.len() + incoming.len()).saturating_sub(cap);
        let drop_n = overflow.min(guard.len());
        if drop_n > 0 {
            guard.drain(0..drop_n);
        }
        guard.extend(incoming.iter().copied());
        while guard.len() > cap {
            guard.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.samples.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copy the newest `n` samples (or fewer when the ring holds less).
    pub fn snapshot_last(&self, n: usize) -> Vec<f32> {
        let guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        let n = n.min(guard.len());
        guard.iter().skip(guard.len() - n).copied().collect()
    }

    /// Copy the newest `seconds` of audio (capped by the ring).
    pub fn snapshot_seconds(&self, seconds: f32) -> Vec<f32> {
        let secs = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let n = (secs * TARGET_SAMPLE_RATE as f32).round() as usize;
        self.snapshot_last(n)
    }

    pub fn note_detection(&self, det: HelperDetection) {
        *self
            .last_detection
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), det));
    }

    pub fn recent_detection(&self, max_age: Duration) -> Option<HelperDetection> {
        let guard = self
            .last_detection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() <= max_age)
            .map(|(_, det)| det.clone())
    }
}

fn round3(v: f32) -> f64 {
    ((v as f64) * 1000.0).round() / 1000.0
}

fn local_stamp(compact: bool) -> String {
    if compact {
        chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
    } else {
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
    }
}

fn wake_tmp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("wake");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(
        ".{file}.tmp-{}-{}-{n}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ))
}

/// Write a 16 kHz mono 16-bit WAV atomically (temp file in the same directory,
/// then rename) so readers never observe a half-written file.
pub fn write_wake_wav_atomic(path: &Path, samples: &[f32]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = wake_tmp_path(path);
    if let Err(e) = crate::wake_train::write_wav_16k(&tmp, samples) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

fn write_wake_json_atomic(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = wake_tmp_path(path);
    let body = serde_json::to_string_pretty(value).map_err(|e| format!("json: {e}"))?;
    if let Err(e) = fs::write(&tmp, body.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

/// Decode a WAV file to mono 16 kHz `f32` samples (resampling when needed).
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>, String> {
    let (mono, rate) = decode_wav_mono(path)?;
    if rate == TARGET_SAMPLE_RATE {
        Ok(mono)
    } else {
        Ok(resample_audio(&mono, rate, TARGET_SAMPLE_RATE))
    }
}

/// `<data>/logs/wake.jsonl` — one JSON object per line (detections,
/// verifications, saved clips). Trimmed to `WAKE_LOG_MAX_LINES` lines.
pub fn wake_log_file(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("logs").join("wake.jsonl")
}

fn trim_wake_log(path: &Path) -> Option<usize> {
    let raw = fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= WAKE_LOG_MAX_LINES {
        return None;
    }
    let keep = &lines[lines.len() - WAKE_LOG_TRIM_TO..];
    let content = format!("{}\n", keep.join("\n"));
    let tmp = wake_tmp_path(path);
    fs::write(&tmp, content.as_bytes()).ok()?;
    fs::rename(&tmp, path).ok()?;
    Some(keep.len())
}

/// Append one event to `logs/wake.jsonl`. Adds `at` (local time) when absent,
/// rotates the file to at most `WAKE_LOG_MAX_LINES` lines, and never panics or
/// fails the caller (logging is best-effort).
pub fn log_wake_event(paths: &AppPaths, event: serde_json::Value) {
    let path = wake_log_file(paths);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let line = match event {
        serde_json::Value::Object(mut map) => {
            map.entry("at")
                .or_insert_with(|| serde_json::json!(local_stamp(false)));
            serde_json::Value::Object(map)
        }
        other => serde_json::json!({"event": "raw", "value": other, "at": local_stamp(false)}),
    };
    let line = serde_json::to_string(&line).unwrap_or_default();
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
    let too_big = fs::metadata(&path)
        .map(|m| m.len() > WAKE_LOG_CHECK_BYTES)
        .unwrap_or(false);
    if too_big {
        let _ = trim_wake_log(&path);
    }
}

/// Read the last `n` raw lines of `logs/wake.jsonl` (oldest first).
pub fn tail_wake_log(paths: &AppPaths, n: usize) -> Vec<String> {
    let n = n.max(1);
    let raw = match fs::read_to_string(wake_log_file(paths)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().map(|l| l.to_string()).collect()
}

// ───────────────────────────── training paths ────────────────────────────────

pub fn wake_training_root(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("wake-training")
}

pub fn wake_hard_negatives_dir(paths: &AppPaths) -> PathBuf {
    wake_training_root(paths).join("hard-negatives")
}

pub fn wake_near_miss_dir(paths: &AppPaths) -> PathBuf {
    wake_training_root(paths).join("near-miss")
}

pub fn wake_pending_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("wake-pending")
}

/// Pending pre-roll WAV consumed by the backend worker after a detection.
pub fn wake_pending_preroll_path(paths: &AppPaths) -> PathBuf {
    wake_pending_dir(paths).join("pre.wav")
}

/// Sidecar metadata for the pending pre-roll (detection score/rms/gate/engine).
pub fn wake_pending_meta_path(paths: &AppPaths) -> PathBuf {
    wake_pending_dir(paths).join("pre.json")
}

/// Write the pre-roll snapshot (`wake_pre_roll_ms` of audio before the trigger)
/// atomically so the worker can read it after `WakeDetected`.
pub fn write_wake_preroll(paths: &AppPaths, samples: &[f32]) -> Result<PathBuf, String> {
    let path = wake_pending_preroll_path(paths);
    write_wake_wav_atomic(&path, samples)?;
    Ok(path)
}

pub fn write_wake_preroll_meta(paths: &AppPaths, meta: &serde_json::Value) -> Result<(), String> {
    write_wake_json_atomic(&wake_pending_meta_path(paths), meta)
}

/// Pending wake audio + detection metadata read by the worker.
#[derive(Clone, Debug, Default)]
pub struct PendingWake {
    /// Pre-roll audio (16 kHz mono f32); empty when the file was missing/corrupt.
    pub samples: Vec<f32>,
    /// Detection metadata (`score`, `rms`, `gate`, `engine`, `at`), when written.
    pub meta: Option<serde_json::Value>,
}

/// Read and consume the pending pre-roll + sidecar. Both files are removed so a
/// stale trigger can never leak into a later turn; returns `None` when no
/// pending WAV exists.
pub fn take_pending_wake(paths: &AppPaths) -> Option<PendingWake> {
    let wav_path = wake_pending_preroll_path(paths);
    let meta_path = wake_pending_meta_path(paths);
    let meta = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let _ = fs::remove_file(&meta_path);
    if !wav_path.is_file() {
        return None;
    }
    let samples = read_wav_16k_mono(&wav_path);
    let _ = fs::remove_file(&wav_path);
    match samples {
        Ok(samples) => Some(PendingWake { samples, meta }),
        Err(e) => {
            log_wake_event(
                paths,
                serde_json::json!({"event": "preroll_read_error", "error": e}),
            );
            Some(PendingWake {
                samples: Vec::new(),
                meta,
            })
        }
    }
}

/// Discard any pending pre-roll (used when a detection is ignored as busy).
pub fn clear_pending_wake(paths: &AppPaths) {
    let _ = fs::remove_file(wake_pending_preroll_path(paths));
    let _ = fs::remove_file(wake_pending_meta_path(paths));
}

/// Save a wake clip under `<data>/wake-training/`:
/// * `kind == "miss"` -> `near-miss/<prefix>-<ts>.wav` (+ `.json`)
/// * anything else (`"wrong"` / `"false"`) -> `hard-negatives/<prefix>-<ts>.wav`
///
/// Both files are written atomically (tmp -> rename). `duration_s` and `file`
/// are added to the metadata when absent. Returns `(wav_path, json_path)`.
pub fn save_wake_clip(
    paths: &AppPaths,
    kind: &str,
    prefix: &str,
    samples: &[f32],
    meta: &serde_json::Value,
) -> Result<(PathBuf, PathBuf), String> {
    let kind = kind.trim().to_ascii_lowercase();
    let dir = if kind == "miss" {
        wake_near_miss_dir(paths)
    } else {
        wake_hard_negatives_dir(paths)
    };
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let ts = local_stamp(true);
    let prefix = if prefix.trim().is_empty() {
        "clip"
    } else {
        prefix.trim()
    };
    let mut n = 1u32;
    let (wav_path, json_path) = loop {
        let stem = if n == 1 {
            format!("{prefix}-{ts}")
        } else {
            format!("{prefix}-{ts}-{n}")
        };
        let wav = dir.join(format!("{stem}.wav"));
        let json = dir.join(format!("{stem}.json"));
        if !wav.exists() && !json.exists() {
            break (wav, json);
        }
        n += 1;
        if n > 999 {
            return Err("terlalu banyak klip dengan timestamp yang sama".into());
        }
    };
    write_wake_wav_atomic(&wav_path, samples)?;
    let mut map = match meta {
        serde_json::Value::Object(m) => m.clone(),
        _ => serde_json::Map::new(),
    };
    map.entry("file")
        .or_insert_with(|| serde_json::json!(wav_path.display().to_string()));
    map.entry("duration_s").or_insert_with(|| {
        serde_json::json!(
            (samples.len() as f64 / TARGET_SAMPLE_RATE as f64 * 1000.0).round() / 1000.0
        )
    });
    write_wake_json_atomic(&json_path, &serde_json::Value::Object(map))?;
    Ok((wav_path, json_path))
}

/// Handle a pending `SharedState.wake_save_request` ("Salah deteksi" / "Tadi
/// aku panggil") on the wake listener thread. Works while idle without any
/// detection: snapshots the last `WAKE_SAVE_CLIP_SECONDS` (capped by the ring)
/// and saves WAV + JSON atomically, then shows an Activity entry + toast and
/// logs `saved_wrong` / `saved_miss`. Returns `true` when a request was
/// consumed.
pub fn handle_wake_save_request(
    shared: &Shared,
    paths: &AppPaths,
    ring: &WakeRing,
    phrase: &str,
) -> bool {
    let req = {
        let mut s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.wake_save_request.take()
    };
    let Some(req) = req else {
        return false;
    };
    let kind = req.kind.trim().to_ascii_lowercase();
    let is_wrong = kind == "wrong";
    let is_miss = kind == "miss";
    if !is_wrong && !is_miss {
        log_wake_event(
            paths,
            serde_json::json!({"event": "saved_skipped", "reason": "unknown_kind", "kind": kind}),
        );
        crate::state::with_shared(shared, |s| {
            s.toast(format!("Jenis klip wake tidak dikenal: {kind}"), true);
        });
        return true;
    }
    let note = req.note.trim().to_string();
    let at = local_stamp(false);
    let secs = WAKE_SAVE_CLIP_SECONDS.min(ring.capacity_seconds());
    let samples = ring.snapshot_seconds(secs);
    if samples.len() < 1_600 {
        log_wake_event(
            paths,
            serde_json::json!({
                "event": "saved_skipped",
                "reason": "ring_empty",
                "kind": kind,
                "samples": samples.len(),
            }),
        );
        crate::state::with_shared(shared, |s| {
            s.toast(
                "Belum ada audio wake di ring buffer — klip tidak disimpan.",
                true,
            );
            s.add_activity(
                ActivityKind::Wake,
                "Klip wake gagal disimpan",
                format!("ring buffer kosong ({} sampel)", samples.len()),
                Some(format!(
                    "jenis: {kind}\ncatatan: {}\nWake listener mungkin belum aktif atau wake nonaktif.",
                    if note.is_empty() { "-" } else { note.as_str() }
                )),
                false,
            );
        });
        return true;
    }
    let duration_s = (samples.len() as f64 / TARGET_SAMPLE_RATE as f64 * 1000.0).round() / 1000.0;
    let mut meta = serde_json::Map::new();
    meta.insert("kind".into(), serde_json::json!(kind));
    meta.insert("note".into(), serde_json::json!(note));
    meta.insert("phrase".into(), serde_json::json!(phrase));
    meta.insert("at".into(), serde_json::json!(at));
    meta.insert("duration_s".into(), serde_json::json!(duration_s));
    meta.insert("source".into(), serde_json::json!("manual"));
    if is_wrong {
        if let Some(det) = ring.recent_detection(Duration::from_secs(120)) {
            if det.score > 0.0 || det.rms > 0.0 {
                meta.insert("score".into(), serde_json::json!(round3(det.score)));
                meta.insert("rms".into(), serde_json::json!(round3(det.rms)));
                meta.insert("gate".into(), serde_json::json!(det.gate));
            }
        }
    }
    let prefix = if is_wrong { "wrong" } else { "miss" };
    let saved = if !req.out_path.trim().is_empty() {
        // Explicit target path (tests / advanced callers): `<out>.wav` + `<out>.json`.
        let wav_path = crate::config::expand_tilde(req.out_path.trim());
        let json_path = wav_path.with_extension("json");
        (|| -> Result<(PathBuf, PathBuf), String> {
            write_wake_wav_atomic(&wav_path, &samples)?;
            let mut map = meta.clone();
            map.insert(
                "file".into(),
                serde_json::json!(wav_path.display().to_string()),
            );
            map.insert("duration_s".into(), serde_json::json!(duration_s));
            write_wake_json_atomic(&json_path, &serde_json::Value::Object(map))?;
            Ok((wav_path, json_path))
        })()
    } else {
        save_wake_clip(
            paths,
            &kind,
            prefix,
            &samples,
            &serde_json::Value::Object(meta),
        )
    };
    match saved {
        Ok((wav_path, json_path)) => {
            let wav_str = wav_path.display().to_string();
            let json_str = json_path.display().to_string();
            let (title, toast, event) = if is_wrong {
                (
                    "Klip salah deteksi disimpan",
                    "Klip salah deteksi disimpan",
                    "saved_wrong",
                )
            } else {
                (
                    "Klip panggilan terlewat disimpan",
                    "Klip panggilan terlewat disimpan",
                    "saved_miss",
                )
            };
            let mut log = serde_json::Map::new();
            log.insert("event".into(), serde_json::json!(event));
            log.insert("file".into(), serde_json::json!(wav_str));
            log.insert("meta".into(), serde_json::json!(json_str));
            log.insert("duration_s".into(), serde_json::json!(duration_s));
            log.insert("note".into(), serde_json::json!(note));
            log.insert("kind".into(), serde_json::json!(kind));
            if is_wrong {
                log.insert(
                    "paused_s".into(),
                    serde_json::json!(WAKE_WRONG_PAUSE_SECONDS),
                );
            }
            log_wake_event(paths, serde_json::Value::Object(log));
            crate::state::with_shared(shared, |s| {
                let mut detail = format!(
                    "jenis: {kind}\nfile: {wav_str}\nmetadata: {json_str}\ndurasi: {duration_s:.2} dtk\nfrasa: \"{phrase}\""
                );
                if !note.is_empty() {
                    detail.push_str(&format!("\ncatatan: {note}"));
                }
                if is_wrong {
                    s.wake_paused_until =
                        Some(Instant::now() + Duration::from_secs(WAKE_WRONG_PAUSE_SECONDS));
                    detail.push_str(&format!(
                        "\nwake dijeda {} dtk agar tidak terpicu berulang",
                        WAKE_WRONG_PAUSE_SECONDS
                    ));
                }
                s.add_activity(
                    ActivityKind::Wake,
                    title,
                    format!("{duration_s:.1} dtk"),
                    Some(detail),
                    true,
                );
                s.toast(toast, false);
            });
        }
        Err(e) => {
            log_wake_event(
                paths,
                serde_json::json!({"event": "save_error", "kind": kind, "error": e}),
            );
            crate::state::with_shared(shared, |s| {
                s.toast(format!("Gagal menyimpan klip wake: {e}"), true);
                s.add_activity(
                    ActivityKind::Error,
                    "Klip wake gagal disimpan",
                    crate::backend::truncate_exact(&e, 140),
                    Some(e.clone()),
                    false,
                );
            });
        }
    }
    true
}

pub fn matches_wake_phrase(transcript: &str, phrase: &str, threshold: f32) -> bool {
    let p = wake_words(phrase);
    let t = wake_words(transcript);
    if p.is_empty() || t.is_empty() {
        return false;
    }
    let threshold = if threshold.is_finite() {
        threshold.clamp(0.05, 1.0)
    } else {
        0.5
    };
    let p_join = p.join("");
    let t_join = t.join("");
    if !p_join.is_empty() && t_join.contains(&p_join) {
        return true;
    }
    let n = p.len();
    let sizes = [n.saturating_sub(1).max(1), n, n + 1];
    let mut best = 0.0f32;
    for size in sizes {
        if size == 0 || size > t.len() {
            continue;
        }
        for win in t.windows(size) {
            let candidate = win.join("");
            let sim = word_similarity(&candidate, &p_join);
            if size == p.len() {
                // Every phrase word must be reasonably similar, so a phrase like
                // "hey jarvis" cannot ride on the matching "hey" alone.
                let all_ok = p
                    .iter()
                    .zip(win.iter())
                    .all(|(pw, tw)| word_similarity(tw, pw) >= 0.35);
                if !all_ok {
                    continue;
                }
            } else if size == 1 && p.len() > 1 {
                // Whisper sometimes merges the whole phrase into one token
                // ("heyziryuu"); accept only a close whole-utterance match.
                if sim < threshold.max(0.75) {
                    continue;
                }
            } else {
                // Extra/missing words: the first word must still match, which
                // rejects unrelated phrases that merely start with "hey".
                if word_similarity(&win[0], &p[0]) < 0.70 {
                    continue;
                }
            }
            if sim > best {
                best = sim;
            }
        }
    }
    if best >= threshold {
        return true;
    }
    // v0.12: phonetic fallback for real Whisper variants of the wake name
    // ("Hei, Seryjan!", "Hey Sirions", "Hey, Zedion", "Hero sepion"). Only for
    // a two-word phrase (greeting + name), requiring BOTH a greeting-like word
    // and a long name token with a matching consonant skeleton. Negative
    // phrases ("Hey, gentlemen", "Hey Jarvis", "Halo semuanya", "Hey Siri")
    // are rejected because the greeting or the name token fails.
    if p.len() == 2 && !t.is_empty() {
        for win in t.windows(2) {
            if wake_greeting_fuzzy_match(&win[0], &p[0]) && wake_name_fuzzy_match(&win[1], &p[1]) {
                return true;
            }
        }
        // Whisper sometimes drops the greeting entirely: pre-roll became
        // "¡Qué serían!" (real log 05:46:55) for "Hei Xyrion". Accept a
        // near-identical name token only (see wake_name_only_match); the
        // greeting is optional, the wake name is not.
        for word in &t {
            if wake_name_only_match(word, &p[1]) {
                return true;
            }
        }
    }
    false
}

fn wake_model_for(paths: &AppPaths, audio: &AudioConfig, voice: &VoiceConfig) -> Option<PathBuf> {
    let configured = audio.wake_model.trim();
    if !configured.is_empty() {
        let path = crate::config::expand_tilde(configured);
        if path.is_file() {
            return Some(path);
        }
    }
    let default = paths.default_wake_model();
    if default.is_file() {
        return Some(default);
    }
    let stt = stt_model_path(paths, voice);
    if stt.is_file() {
        return Some(stt);
    }
    None
}

fn transcribe_wake_model(model_path: &Path, samples: &[f32]) -> Result<String, String> {
    if samples.len() < 1_600 {
        return Ok(String::new());
    }
    let audio: Vec<f32> = samples
        .iter()
        .map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    let context = whisper_context_for(model_path)?;
    let mut state = context
        .create_state()
        .map_err(|e| format!("wake: create whisper state: {e}"))?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(whisper_threads());
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_single_segment(true);
    // Auto language; never call set_detect_language(true) (see transcribe_inner).
    params.set_language(None);
    state
        .full(params, &audio)
        .map_err(|e| format!("wake: whisper failed: {e}"))?;
    let mut parts = Vec::new();
    for i in 0..state.full_n_segments() {
        if let Some(seg) = state.get_segment(i) {
            if let Ok(text) = seg.to_str_lossy() {
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
        }
    }
    Ok(parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" "))
}

/// Candidate model names for wake verification, requested first then
/// fallbacks: `base` (default) -> `base`, `tiny`; `small` -> `small`, `base`,
/// `tiny`; `tiny` -> `tiny`; anything else is treated as an explicit path/name.
fn verify_model_names(requested: &str) -> Vec<String> {
    let r = requested.trim();
    let lower = r.to_ascii_lowercase();
    let base = lower.trim_end_matches(".bin");
    let is_name = matches!(
        base,
        "tiny"
            | "base"
            | "small"
            | "medium"
            | "large"
            | "large-v3"
            | "tiny.en"
            | "base.en"
            | "small.en"
    );
    if is_name {
        let mut out = vec![base.to_string()];
        match base {
            "tiny" => {}
            "base" => out.push("tiny".into()),
            "small" => {
                out.push("base".into());
                out.push("tiny".into());
            }
            _ => {
                out.push("base".into());
                out.push("tiny".into());
            }
        }
        out
    } else if !r.is_empty() {
        vec![r.to_string()]
    } else {
        vec!["base".into(), "tiny".into()]
    }
}

/// Resolve existing local Whisper models for wake verification, in fallback
/// order. Looks in `<data>/models/whisper/` and `<data>/models/` for
/// `ggml-<name>-q5_1.bin` / `ggml-<name>.bin` (the repo's real layout keeps
/// `ggml-base-q5_1.bin`, `ggml-tiny-q5_1.bin` directly under `models/`).
pub fn wake_verify_model_paths(paths: &AppPaths, requested: &str) -> Vec<(String, PathBuf)> {
    let models = paths.models_dir();
    let whisper_dir = models.join("whisper");
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for name in verify_model_names(requested) {
        let candidates: Vec<(String, PathBuf)> = if name.contains('/') || name.starts_with('~') {
            let p = crate::config::expand_tilde(&name);
            let label = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("custom")
                .to_string();
            vec![(label, p)]
        } else if name.ends_with(".bin") {
            vec![(name.clone(), models.join(&name))]
        } else {
            vec![
                (
                    name.clone(),
                    whisper_dir.join(format!("ggml-{name}-q5_1.bin")),
                ),
                (name.clone(), models.join(format!("ggml-{name}-q5_1.bin"))),
                (name.clone(), whisper_dir.join(format!("ggml-{name}.bin"))),
                (name.clone(), models.join(format!("ggml-{name}.bin"))),
            ]
        };
        for (label, cand) in candidates {
            if cand.is_file() {
                if !out.iter().any(|(_, p)| p == &cand) {
                    out.push((label, cand));
                }
                break;
            }
        }
    }
    out
}

/// Local-only Whisper verification for near-miss feedback clips ("Tadi aku
/// panggil"). Uses the fixed `base` model, falling back to `tiny` when base is
/// missing or fails to load. NEVER uses cloud/OpenAI STT.
/// Returns `(transcript, model_label)`.
pub fn verify_wake_local(paths: &AppPaths, samples: &[f32]) -> Result<(String, String), String> {
    let candidates = wake_verify_model_paths(paths, "base");
    if candidates.is_empty() {
        return Err(format!(
            "model verifikasi Whisper 'base' tidak ditemukan di {} (butuh ggml-base-q5_1.bin atau ggml-tiny-q5_1.bin)",
            paths.models_dir().display()
        ));
    }
    let mut errors: Vec<String> = Vec::new();
    for (name, model_path) in candidates {
        match transcribe_wake_model(&model_path, samples) {
            Ok(text) => return Ok((text, name)),
            Err(e) => errors.push(format!("{name} ({}): {e}", model_path.display())),
        }
    }
    Err(format!(
        "verifikasi Whisper lokal gagal: {}",
        errors.join("; ")
    ))
}

fn capture_wake_segment(
    shared: &Shared,
    audio: &AudioConfig,
    paths: &AppPaths,
    ring: &WakeRing,
    phrase: &str,
) -> Result<Vec<f32>, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("wake: could not read input config: {e}"))?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 || input_rate == 0 {
        return Err("wake: input device reported zero channels/sample rate".into());
    }
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("wake: could not start capture: {e}"))?;
    if wake_debug() {
        eprintln!(
            "xyrion wake: listening on input={:?} format={:?} channels={} rate={}",
            audio.input_device, sample_format, channels, input_rate
        );
    }

    let vad_base = if audio.vad_threshold.is_finite() {
        audio.vad_threshold.clamp(0.001, 1.0)
    } else {
        0.02
    };
    // Wake phrases often contain a short pause between words ("hey ... xiryuu");
    // use a longer hangover than normal dictation so the whole phrase stays in
    // one segment (the next turn's transcription blocks capture briefly).
    let silence_ms = audio.silence_ms.max(1_500);
    let started = Instant::now();
    let mut noise = NoiseTracker::new();
    let mut threshold = noise.threshold(vad_base);
    let mut has_speech = false;
    let mut speech_started: Option<Instant> = None;
    let mut last_speech = started;
    let mut processed = 0usize;
    let mut max_rms = 0.0f32;
    let mut stop_reason: Option<bool> = None; // Some(true) = segment captured

    while stop_reason.is_none() {
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));
        let (idle, enabled) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (s.state == AssistantState::Idle, s.config.audio.wake_enabled)
        };
        if !idle || !enabled {
            stop_reason = Some(false);
            break;
        }
        let (rms, total, got_new) = {
            let guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
            let total = guard.len();
            let start = processed.min(total);
            let got_new = total > start;
            // Keep the ring buffer filled with the live mic stream (including
            // waiting-for-speech ambient audio) so pre-roll snapshots and manual
            // wrong/miss saves work even without a detection.
            if got_new {
                let mono = downmix_interleaved(&guard[start..total], channels);
                let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
                ring.push(&mono_16k);
            }
            (
                rms_interleaved(&guard[start..total], channels),
                total,
                got_new,
            )
        };
        processed = total;
        let _ = handle_wake_save_request(shared, paths, ring, phrase);
        let now = Instant::now();
        if got_new && rms > max_rms {
            max_rms = rms;
        }
        // Learn the ambient noise floor while waiting for the wake phrase; freeze
        // it once speech starts. Each segment calibrates over ~240 ms; the captured
        // buffer includes audio from the start of the segment, so a phrase that
        // began inside calibration still ends up in the transcript.
        if !got_new {
            // No new samples this poll; don't let a zero-length chunk poison the
            // calibration window or look like silence.
        } else if noise.is_calibrating() {
            if noise.calibrate(rms) {
                threshold = noise.threshold(vad_base);
                if noise.calibration_peak() > threshold {
                    has_speech = true;
                    speech_started = Some(now);
                    last_speech = now;
                }
            } else {
                threshold = noise.threshold(vad_base);
            }
        } else if !has_speech {
            noise.observe_ambient(rms);
            threshold = noise.threshold(vad_base);
        }
        if got_new && !noise.is_calibrating() && rms > threshold {
            if speech_started.is_none() {
                speech_started = Some(now);
                if wake_debug() {
                    eprintln!(
                        "xyrion wake: speech start rms={:.4} threshold={:.4} noise={:.4}",
                        rms,
                        threshold,
                        noise.value.unwrap_or(0.0)
                    );
                }
            }
            has_speech = true;
            last_speech = now;
        }
        if stream_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            stop_reason = Some(false);
            break;
        }
        let elapsed_ms = now.duration_since(started).as_millis() as u64;
        if has_speech {
            // Cap the spoken part (not the waiting-for-speech time before it).
            let speech_ms = speech_started
                .map(|t| now.duration_since(t).as_millis() as u64)
                .unwrap_or(0);
            if now.duration_since(last_speech).as_millis() as u64 >= silence_ms
                || speech_ms >= 4_500
            {
                stop_reason = Some(true);
            }
        } else if elapsed_ms >= NO_SPEECH_TIMEOUT_MS {
            stop_reason = Some(false);
        }
    }
    drop(stream);
    if wake_debug() {
        eprintln!(
            "xyrion wake: segment stop={:?} elapsed={}ms max_rms={:.4} threshold={:.4} noise={:.4} speech={}",
            stop_reason,
            started.elapsed().as_millis(),
            max_rms,
            threshold,
            noise.value.unwrap_or(0.0),
            has_speech
        );
    }
    if stop_reason != Some(true) || !has_speech {
        return Ok(Vec::new());
    }
    let data = {
        let mut guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    };
    let mono = downmix_interleaved(&data, channels);
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
    let trim_threshold = (threshold * 0.55).max(0.006);
    let trimmed = trim_near_silence(&mono_16k, TARGET_SAMPLE_RATE, trim_threshold);
    if trimmed.len() < MIN_UTTERANCE_SAMPLES {
        return Ok(Vec::new());
    }
    Ok(trimmed)
}

// ---------------------------------------------------------------------------
// Trained wake-word engine: sherpa-onnx keyword spotting helper
// ---------------------------------------------------------------------------
//
// The helper is a small Python process (sherpa-onnx KeywordSpotter, ~5.3 MB
// installed from the ~33 MB Zipformer KWS archive; chunk-8 int8 encoder/joiner
// + fp32 decoder, ~160 ms latency) that reads raw 16 kHz mono i16 frames from
// stdin (`u32le len` + payload; len 0 = reset)
// and prints `READY` / `DETECTED <label>` lines to stdout. Keeping it in
// Python mirrors the app's existing edge-tts/Piper helpers and avoids a
// build-time native dependency; when the venv or model is missing the wake
// loop falls back to the legacy Whisper tiny + fuzzy matcher automatically.

/// Embedded helper script; materialised under `<data>/tools/wake_kws.py` at
/// runtime so packaged builds do not need a separate scripts/ directory.
const WAKE_KWS_HELPER: &str = include_str!("../scripts/wake_kws.py");

/// Build the sherpa-onnx keywords-file lines for the configured wake phrase.
///
/// The model is an open-vocabulary KWS trained on ARPAbet phones + pinyin;
/// "HEY" is `HH EY1`. Multiple pronunciation variants of "xiryuu"/"xirion"
/// are included so English and Indonesian accents both trigger. `None` means
/// KWS does not cover the phrase and the caller should use Whisper instead.
pub fn kws_keywords_for_phrase(phrase: &str) -> Option<Vec<String>> {
    let p = wake_words(phrase).join(" ");
    let xiryuu = [
        "HH EY1 S IH1 R IY0 Y UW1 @HEY_XIRYUU",
        "HH EY1 S IH1 R IY0 @HEY_XIRYUU",
        "HH EY1 Z IH1 R IY0 Y UW1 @HEY_XIRYUU",
        "HH EY1 Z IH1 R IY0 @HEY_XIRYUU",
    ];
    let xirion = [
        "HH EY1 S IH1 R IY0 AA0 N @HEY_XIRION",
        "HH EY1 Z IH1 R IY0 AA0 N @HEY_XIRION",
        "HH EY1 S IH1 R IY0 AH0 N @HEY_XIRION",
    ];
    match p.as_str() {
        "hey xiryuu" | "hei xiryuu" | "hey xiryu" | "hey xiriu" | "hey siriyu" | "hey ziryuu" => {
            Some(xiryuu.iter().map(|l| l.to_string()).collect())
        }
        "hey xyrion" | "hei xyrion" | "hey xirion" | "hei xirion" => {
            Some(xirion.iter().map(|l| l.to_string()).collect())
        }
        _ => None,
    }
}

/// Extract the `@LABEL` part from a `DETECTED <label>` helper line.
/// (Kept for the existing helper-line tests; runtime parsing goes through
/// [`parse_helper_detection`].)
#[allow(dead_code)]
fn kws_detection_label(line: &str) -> Option<&str> {
    let label = line.trim().strip_prefix("DETECTED ")?.trim();
    if label.is_empty() {
        None
    } else {
        Some(label)
    }
}

fn kws_python_for(paths: &AppPaths) -> Option<PathBuf> {
    if let Some(p) = env_first(&["XYRION_WAKE_PYTHON"]) {
        let p = crate::config::expand_tilde(&p);
        if p.is_file() {
            return Some(p);
        }
    }
    let venv = paths.wake_venv_python();
    if venv.is_file() {
        return Some(venv);
    }
    None
}

fn kws_model_dir_for(paths: &AppPaths, audio: &AudioConfig) -> Option<PathBuf> {
    let raw = audio.wake_kws_model_dir.trim();
    let dir = if raw.is_empty() {
        paths.default_wake_kws_dir()
    } else {
        crate::config::expand_tilde(raw)
    };
    const FILES: [&str; 4] = [
        "encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
        "decoder-epoch-13-avg-2-chunk-8-left-64.onnx",
        "joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
        "tokens.txt",
    ];
    if FILES.iter().all(|f| dir.join(f).is_file()) {
        Some(dir)
    } else {
        None
    }
}

/// Materialise the embedded helper under `<data>/tools/` (or use an explicit
/// `XYRION_WAKE_KWS_SCRIPT` override) and return its path.
/// Record a fixed-length mono 16 kHz clip for in-app wake-word training.
///
/// Unlike `capture_wake_segment` this does not VAD-gate or trim: it captures for
/// `duration` (stopping early only when `cancel` is set), downmixes to mono,
/// resamples to 16 kHz and pads/truncates to the exact requested length. The
/// returned f32 samples are normalised to -1..1. The caller (the wake-training
/// thread) has already set `wake_train.active`, so `wake_loop` / a running KWS
/// session releases the microphone before this opens it.
pub fn record_training_clip(
    audio: &AudioConfig,
    duration: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<f32>, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("training: could not read input config: {e}"))?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 || input_rate == 0 {
        return Err("training: input device reported zero channels/sample rate".into());
    }
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("training: could not start capture: {e}"))?;
    let started = Instant::now();
    while started.elapsed() < duration {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));
        if let Some(err) = stream_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            drop(stream);
            return Err(format!("training capture error: {err}"));
        }
    }
    drop(stream);
    let data = {
        let mut guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    };
    let mono = downmix_interleaved(&data, channels);
    let mut mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
    let target = (duration.as_secs_f32() * TARGET_SAMPLE_RATE as f32).round() as usize;
    if mono_16k.len() > target {
        mono_16k.truncate(target);
    } else {
        mono_16k.resize(target, 0.0);
    }
    Ok(mono_16k)
}

fn write_kws_helper_script(paths: &AppPaths) -> Result<PathBuf, String> {
    if let Some(raw) = env_first(&["XYRION_WAKE_KWS_SCRIPT"]) {
        let p = crate::config::expand_tilde(&raw);
        if p.is_file() {
            return Ok(p);
        }
    }
    let target = paths.wake_helper_script();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let up_to_date = fs::read_to_string(&target)
        .map(|existing| existing == WAKE_KWS_HELPER)
        .unwrap_or(false);
    if !up_to_date {
        fs::write(&target, WAKE_KWS_HELPER)
            .map_err(|e| format!("write {}: {e}", target.display()))?;
    }
    Ok(target)
}

struct KwsEngine {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl KwsEngine {
    /// Spawn the helper and wait for its `READY` line (model loaded).
    fn start(paths: &AppPaths, audio: &AudioConfig) -> Result<Self, String> {
        let python = kws_python_for(paths).ok_or_else(|| {
            format!(
                "venv Python KWS belum ada (jalankan scripts/setup-wake-kws.sh; dicari di {})",
                paths.wake_venv_python().display()
            )
        })?;
        let model_dir = kws_model_dir_for(paths, audio).ok_or_else(|| {
            "model KWS belum ada (jalankan scripts/setup-wake-kws.sh; lihat wake_kws_model_dir)"
                .to_string()
        })?;
        let keywords = kws_keywords_for_phrase(&audio.wake_phrase).ok_or_else(|| {
            format!(
                "frasa wake '{}' belum didukung KWS (pakai Whisper)",
                audio.wake_phrase
            )
        })?;
        let script = write_kws_helper_script(paths)?;
        let kw_path = script
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("wake_kws_keywords.txt");
        fs::write(&kw_path, format!("{}\n", keywords.join("\n")))
            .map_err(|e| format!("write {}: {e}", kw_path.display()))?;
        let threshold = if audio.wake_kws_threshold.is_finite() {
            audio.wake_kws_threshold.clamp(0.05, 0.8)
        } else {
            0.20
        };
        let stderr = if wake_debug() {
            Stdio::inherit()
        } else {
            Stdio::null()
        };
        let mut child = Command::new(&python)
            .arg(&script)
            .arg("--model-dir")
            .arg(&model_dir)
            .arg("--keywords")
            .arg(&kw_path)
            .arg("--threshold")
            .arg(format!("{threshold:.3}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .env("PYTHONUNBUFFERED", "1")
            .spawn()
            .map_err(|e| format!("gagal menjalankan helper KWS ({}): {e}", python.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "helper KWS tidak punya stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "helper KWS tidak punya stdout".to_string())?;
        let (tx_lines, lines) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new()
            .name("xyrion-kws-out".into())
            .spawn(move || {
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if tx_lines.send(line).is_err() {
                        break;
                    }
                }
            });
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut ready = false;
        while Instant::now() < deadline {
            match lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    if line.trim() == "READY" {
                        ready = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err(
                "helper KWS tidak mengirim READY (pastikan sherpa-onnx+numpy terpasang di venv; coba scripts/setup-wake-kws.sh)"
                    .into(),
            );
        }
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    /// Spawn the custom-model helper (`wake_custom.py`) and wait for READY.
    fn start_custom(paths: &AppPaths) -> Result<Self, String> {
        let python = kws_python_for(paths).ok_or_else(|| {
            format!(
                "venv Python wake belum ada (jalankan scripts/setup-wake-kws.sh; dicari di {})",
                paths.wake_venv_python().display()
            )
        })?;
        let scripts = crate::wake_train::materialize_scripts(paths)?;
        let script = scripts.join("wake_custom.py");
        let model_dir = crate::wake_train::model_dir(paths);
        let feature_dir = crate::wake_train::feature_dir(paths);
        if !crate::wake_train::model_file(paths).is_file() {
            return Err("model wake custom belum ada".into());
        }
        let stderr = if wake_debug() {
            Stdio::inherit()
        } else {
            Stdio::null()
        };
        let mut child = Command::new(&python)
            .arg(&script)
            .arg("--model-dir")
            .arg(&model_dir)
            .arg("--feature-dir")
            .arg(&feature_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .env("PYTHONUNBUFFERED", "1")
            .spawn()
            .map_err(|e| {
                format!(
                    "gagal menjalankan helper wake custom ({}): {e}",
                    python.display()
                )
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "helper wake custom tidak punya stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "helper wake custom tidak punya stdout".to_string())?;
        let (tx_lines, lines) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new()
            .name("xyrion-wake-custom-out".into())
            .spawn(move || {
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if tx_lines.send(line).is_err() {
                        break;
                    }
                }
            });
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut ready = false;
        while Instant::now() < deadline {
            match lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    if line.trim() == "READY" {
                        ready = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err(
                "helper wake custom tidak mengirim READY (pastikan onnxruntime+numpy terpasang di venv dan model fitur wake ada; jalankan scripts/setup-wake-kws.sh)"
                    .into(),
            );
        }
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn write_frame(&mut self, payload: &[u8]) -> Result<(), String> {
        let len = payload.len() as u32;
        self.stdin
            .write_all(&len.to_le_bytes())
            .and_then(|_| self.stdin.write_all(payload))
            .map_err(|e| format!("helper wake berhenti: {e}"))
    }

    /// Send a length-0 frame so the helper discards buffered audio.
    fn reset(&mut self) -> Result<(), String> {
        self.write_frame(&[])
    }

    /// Stream 16 kHz mono f32 samples to the helper as i16le.
    fn feed(&mut self, mono_16k: &[f32]) -> Result<(), String> {
        let mut pcm = Vec::with_capacity(mono_16k.len() * 2);
        for &s in mono_16k {
            let v = if s.is_finite() {
                (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
            } else {
                0
            };
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        self.write_frame(&pcm)
    }

    /// Drain pending helper stdout lines; returns parsed detections. `READY`,
    /// `SCORE`, debug and malformed lines are ignored.
    fn poll_detected(&mut self) -> Vec<HelperDetection> {
        let mut out = Vec::new();
        while let Ok(line) = self.lines.try_recv() {
            if let Some(det) = parse_helper_detection(&line) {
                out.push(det);
            }
        }
        out
    }
}

impl Drop for KwsEngine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Stream the microphone while the app is idle into the KWS helper until a
/// keyword fires (`Ok(true)`), the app stops being idle/disabled (`Ok(false)`),
/// or the device/helper fails (`Err`). The capture stream is always released
/// before returning so the dictation recorder can claim the mic.
fn run_kws_session(
    shared: &Shared,
    engine: &mut KwsEngine,
    audio: &AudioConfig,
    paths: &AppPaths,
    ring: &WakeRing,
    phrase: &str,
) -> Result<Option<HelperDetection>, String> {
    engine.reset()?;
    let _ = engine.poll_detected();
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("KWS: could not read input config: {e}"))?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 || input_rate == 0 {
        return Err("KWS: input device reported zero channels/sample rate".into());
    }
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("KWS: could not start capture: {e}"))?;
    if wake_debug() {
        eprintln!(
            "xyrion wake: KWS streaming on input={:?} format={:?} channels={} rate={}",
            audio.input_device, sample_format, channels, input_rate
        );
    }
    let started = Instant::now();
    let mut processed = 0usize;
    let mut last_log = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));
        let (idle, enabled, training) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.state == AssistantState::Idle,
                s.config.audio.wake_enabled,
                s.wake_train.active,
            )
        };
        if !idle || !enabled || training {
            drop(stream);
            return Ok(None);
        }
        let _ = handle_wake_save_request(shared, paths, ring, phrase);
        if let Some(err) = stream_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            drop(stream);
            return Err(format!("KWS capture error: {err}"));
        }
        let hits = engine.poll_detected();
        if !hits.is_empty() {
            if wake_debug() {
                eprintln!(
                    "xyrion wake: helper detected {:?} after {}ms",
                    hits,
                    started.elapsed().as_millis()
                );
            }
            drop(stream);
            return Ok(hits.into_iter().next());
        }
        let fresh = {
            let guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
            let total = guard.len();
            let start = processed.min(total);
            processed = total;
            if total > start {
                guard[start..total].to_vec()
            } else {
                Vec::new()
            }
        };
        if !fresh.is_empty() {
            let mono = downmix_interleaved(&fresh, channels);
            let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
            // Keep the ring buffer filled continuously while wake listening is
            // active (including silence/fan audio) for pre-roll + manual capture.
            ring.push(&mono_16k);
            if wake_debug() && last_log.elapsed() >= Duration::from_secs(5) {
                last_log = Instant::now();
                eprintln!(
                    "xyrion wake: helper still listening ({}ms, {} samples fed)",
                    started.elapsed().as_millis(),
                    mono_16k.len()
                );
            }
            if !mono_16k.is_empty() {
                engine.feed(&mono_16k)?;
            }
        }
        if !engine.alive() {
            drop(stream);
            return Err("helper wake berhenti".into());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeEngineChoice {
    Custom,
    Kws,
    Whisper,
}

/// Decide which wake engine to run for the current `audio.wake_engine` value
/// and which backends are actually available.
///
/// * `auto`   — custom model (in-app trained) > KWS (when the phrase is mapped) > Whisper.
/// * `custom` — custom model, falling back to KWS/Whisper if it is missing/unusable.
/// * `kws`    — KWS only (Whisper fallback when unsupported).
/// * `whisper`— legacy VAD-gated Whisper tiny only.
fn choose_wake_engine(
    engine: &str,
    custom_available: bool,
    kws_supported: bool,
) -> WakeEngineChoice {
    match engine.trim().to_ascii_lowercase().as_str() {
        "whisper" => WakeEngineChoice::Whisper,
        "kws" => {
            if kws_supported {
                WakeEngineChoice::Kws
            } else {
                WakeEngineChoice::Whisper
            }
        }
        "custom" => {
            if custom_available {
                WakeEngineChoice::Custom
            } else if kws_supported {
                WakeEngineChoice::Kws
            } else {
                WakeEngineChoice::Whisper
            }
        }
        _ => {
            if custom_available {
                WakeEngineChoice::Custom
            } else if kws_supported {
                WakeEngineChoice::Kws
            } else {
                WakeEngineChoice::Whisper
            }
        }
    }
}

/// Cooldown before wake listening re-arms after any active state (listening,
/// thinking, speaking, training, a rejected false trigger) or after a
/// detection. Gives TTS/room echo time to decay and prevents a false-trigger
/// loop from re-firing within a few hundred milliseconds.
const WAKE_REARM_COOLDOWN: Duration = Duration::from_millis(1800);

/// Persist the pre-roll (last `wake_pre_roll_ms` before the trigger) + detection
/// metadata BEFORE notifying the worker, then log the `detected` event.
/// Written atomically (`tmp` -> rename) so the worker never reads a partial WAV.
fn publish_wake_detection(
    paths: &AppPaths,
    ring: &WakeRing,
    audio: &AudioConfig,
    det: &HelperDetection,
    engine: &str,
) {
    let pre_ms = audio.wake_pre_roll_ms.clamp(500, 10_000);
    let pre_samples =
        ring.snapshot_last(((pre_ms as f32 / 1000.0) * TARGET_SAMPLE_RATE as f32).round() as usize);
    if let Err(e) = write_wake_preroll(paths, &pre_samples) {
        log_wake_event(
            paths,
            serde_json::json!({"event": "preroll_error", "engine": engine, "error": e}),
        );
    }
    let at = local_stamp(false);
    let meta = serde_json::json!({
        "score": round3(det.score),
        "rms": round3(det.rms),
        "gate": det.gate,
        "engine": engine,
        "at": at,
        "pre_ms": pre_ms,
        "pre_samples": pre_samples.len(),
    });
    if let Err(e) = write_wake_preroll_meta(paths, &meta) {
        log_wake_event(
            paths,
            serde_json::json!({"event": "preroll_meta_error", "engine": engine, "error": e}),
        );
    }
    let numeric = engine == "custom";
    let threshold = if audio.wake_threshold.is_finite() {
        audio.wake_threshold.clamp(0.1, 1.0)
    } else {
        0.5
    };
    let margin = if audio.wake_bypass_margin.is_finite() {
        audio.wake_bypass_margin.clamp(0.0, 1.0)
    } else {
        0.10
    };
    let bypass = numeric && !det.gate && det.score >= threshold + margin;
    let mut event = serde_json::Map::new();
    event.insert("event".into(), serde_json::json!("detected"));
    event.insert("engine".into(), serde_json::json!(engine));
    event.insert("score".into(), serde_json::json!(round3(det.score)));
    event.insert("rms".into(), serde_json::json!(round3(det.rms)));
    event.insert("gate".into(), serde_json::json!(det.gate));
    event.insert("bypass".into(), serde_json::json!(bypass));
    event.insert("pre_ms".into(), serde_json::json!(pre_ms));
    event.insert("pre_samples".into(), serde_json::json!(pre_samples.len()));
    log_wake_event(paths, serde_json::Value::Object(event));
}

fn wake_loop(shared: Shared, paths: AppPaths, tx: BackendTx) {
    let mut warned = false;
    let ring = WakeRing::new(WAKE_RING_DEFAULT_SECONDS);
    let mut kws: Option<KwsEngine> = None;
    let mut kws_mode: Option<WakeEngineChoice> = None;
    let mut kws_warned = false;
    let mut custom_warned = false;
    let mut custom_failed_sig: Option<Option<std::time::SystemTime>> = None;
    let mut custom_start_failed = false;
    // After a transient custom-helper failure, retry the personal model after
    // this deadline instead of staying on KWS/Whisper until the model file
    // changes (a crash or a momentary audio error must not disable the
    // personal model for the rest of the session).
    let mut custom_retry_at: Option<Instant> = None;
    let mut rearm_at = Instant::now();
    loop {
        let now = Instant::now();
        let (enabled, idle, training, wake_paused, audio, voice) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.config.audio.wake_enabled,
                s.state == AssistantState::Idle,
                s.wake_train.active,
                s.wake_paused_until.map(|t| now < t).unwrap_or(false),
                s.config.audio.clone(),
                s.config.voice.clone(),
            )
        };
        ring.set_seconds(audio.wake_ring_seconds);
        let phrase_now = {
            let p = audio.wake_phrase.trim();
            if p.is_empty() {
                "Hei Xyrion".to_string()
            } else {
                p.to_string()
            }
        };
        // One-shot "Salah deteksi" / "Tadi aku panggil" requests are handled on
        // every iteration (including while idle and while a turn/pause is
        // active) so the ring snapshot can be saved without a detection.
        let _ = handle_wake_save_request(&shared, &paths, &ring, &phrase_now);
        if !enabled || !idle || training || wake_paused {
            // Release the helper while a turn/training/false-trigger pause is
            // active so it cannot latch stale audio or hold the microphone;
            // it is respawned lazily after `WAKE_REARM_COOLDOWN`.
            if kws.is_some() {
                kws = None;
                kws_mode = None;
            }
            if !idle || training || wake_paused {
                rearm_at = now + WAKE_REARM_COOLDOWN;
            }
            std::thread::sleep(Duration::from_millis(120));
            continue;
        }
        if now < rearm_at {
            if kws.is_some() {
                kws = None;
                kws_mode = None;
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let model_sig = std::fs::metadata(crate::wake_train::model_file(&paths))
            .and_then(|m| m.modified())
            .ok();
        if custom_failed_sig != Some(model_sig) {
            custom_start_failed = false;
            custom_failed_sig = None;
            custom_retry_at = None;
        }
        if custom_start_failed {
            if let Some(at) = custom_retry_at {
                if Instant::now() >= at {
                    custom_start_failed = false;
                    custom_failed_sig = None;
                    custom_retry_at = None;
                }
            }
        }
        let custom_available = crate::wake_train::custom_model_available(&paths);
        let kws_supported = kws_keywords_for_phrase(&audio.wake_phrase).is_some();
        let mut want = choose_wake_engine(&audio.wake_engine, custom_available, kws_supported);
        if want == WakeEngineChoice::Custom && custom_start_failed {
            want = if kws_supported {
                WakeEngineChoice::Kws
            } else {
                WakeEngineChoice::Whisper
            };
        }
        if let Some(mode) = kws_mode {
            if mode != want {
                kws = None;
                kws_mode = None;
            }
        }
        if matches!(want, WakeEngineChoice::Custom | WakeEngineChoice::Kws) {
            if kws.is_none() {
                let started = if want == WakeEngineChoice::Custom {
                    KwsEngine::start_custom(&paths)
                } else {
                    KwsEngine::start(&paths, &audio)
                };
                match started {
                    Ok(engine) => {
                        kws = Some(engine);
                        kws_mode = Some(want);
                        if want == WakeEngineChoice::Custom {
                            custom_warned = false;
                            custom_start_failed = false;
                            custom_failed_sig = None;
                            custom_retry_at = None;
                        } else {
                            kws_warned = false;
                        }
                    }
                    Err(e) => {
                        if want == WakeEngineChoice::Custom {
                            custom_start_failed = true;
                            custom_failed_sig = Some(model_sig);
                            custom_retry_at = Some(Instant::now() + Duration::from_secs(30));
                            if !custom_warned {
                                eprintln!(
                                    "xyrion wake: model custom tidak bisa dimuat ({e}); fallback ke KWS/Whisper."
                                );
                                custom_warned = true;
                            }
                            std::thread::sleep(Duration::from_millis(80));
                            continue;
                        }
                        if !kws_warned {
                            eprintln!(
                                "xyrion wake: KWS tidak tersedia ({e}); fallback ke Whisper tiny."
                            );
                            kws_warned = true;
                        }
                    }
                }
            }
            if let Some(engine) = kws.as_mut() {
                let mode = kws_mode.unwrap_or(want);
                if !engine.alive() {
                    kws = None;
                    kws_mode = None;
                } else {
                    let engine_name = if mode == WakeEngineChoice::Custom {
                        "custom"
                    } else {
                        "kws"
                    };
                    match run_kws_session(&shared, engine, &audio, &paths, &ring, &phrase_now) {
                        Ok(Some(det)) => {
                            // Persist the pre-roll BEFORE notifying the worker;
                            // the worker reads `<data>/wake-pending/pre.wav` when
                            // the turn ends to verify the wake phrase.
                            ring.note_detection(det.clone());
                            publish_wake_detection(&paths, &ring, &audio, &det, engine_name);
                            let _ = tx.send(BackendMsg::WakeDetected);
                            kws = None;
                            kws_mode = None;
                            rearm_at = Instant::now() + WAKE_REARM_COOLDOWN;
                            std::thread::sleep(Duration::from_millis(120));
                            continue;
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            if mode == WakeEngineChoice::Custom {
                                eprintln!(
                                    "xyrion wake: error model custom: {e}; fallback ke KWS/Whisper."
                                );
                                custom_start_failed = true;
                                custom_failed_sig = Some(model_sig);
                                custom_retry_at = Some(Instant::now() + Duration::from_secs(30));
                                custom_warned = false;
                            } else {
                                eprintln!("xyrion wake: KWS error: {e}; fallback ke Whisper tiny.");
                                kws_warned = true;
                            }
                            kws = None;
                            kws_mode = None;
                        }
                    }
                }
            }
        }

        // ── Legacy/fuzzy fallback: VAD-gated Whisper tiny ────────────────
        let Some(model) = wake_model_for(&paths, &audio, &voice) else {
            if !warned {
                eprintln!(
                    "xyrion wake: model wake tidak ditemukan (unduh ggml-tiny-q5_1.bin via ./install.sh, atau pasang KWS via scripts/setup-wake-kws.sh) — wake word nonaktif sampai model tersedia."
                );
                warned = true;
            }
            std::thread::sleep(Duration::from_secs(3));
            continue;
        };
        warned = false;
        match capture_wake_segment(&shared, &audio, &paths, &ring, &phrase_now) {
            Ok(samples) if !samples.is_empty() => {
                let phrase = audio.wake_phrase.as_str();
                let threshold = audio.wake_threshold;
                match transcribe_wake_model(&model, &samples) {
                    Ok(text) => {
                        let matched = matches_wake_phrase(&text, phrase, threshold);
                        if wake_debug() {
                            eprintln!(
                                "xyrion wake: transcript={:?} ({} samples) match={}",
                                text,
                                samples.len(),
                                matched
                            );
                        }
                        if matched {
                            let det = HelperDetection {
                                label: "WAKE".into(),
                                score: 0.0,
                                rms: 0.0,
                                gate: true,
                            };
                            ring.note_detection(det.clone());
                            publish_wake_detection(&paths, &ring, &audio, &det, "whisper");
                            let _ = tx.send(BackendMsg::WakeDetected);
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                    Err(e) => {
                        if wake_debug() {
                            eprintln!("xyrion wake: transcription error: {e}");
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                if wake_debug() {
                    eprintln!("xyrion wake: capture error: {e}");
                }
                // No device / transient capture error: avoid a busy loop.
                std::thread::sleep(Duration::from_millis(800));
            }
        }
    }
}

/// Spawn the background wake-word listener thread.
///
/// When `audio.wake_engine` is `auto` (default) or `kws` and the setup is
/// present (`scripts/setup-wake-kws.sh`), the microphone is streamed while the
/// app is idle into the trained sherpa-onnx KWS helper, which spots the
/// configured phrase ("hey xiryuu"/"hey xirion") in ~160 ms and releases the
/// mic the moment it fires. If the helper/model/venv is missing—or the phrase
/// has no KWS token mapping, or `wake_engine = "whisper"`—it falls back to the
/// legacy VAD-gated Whisper tiny + fuzzy matcher. On a match it sends
/// `BackendMsg::WakeDetected`.
pub fn spawn_wake_listener(shared: Shared, paths: AppPaths, tx: BackendTx) {
    let spawned = std::thread::Builder::new()
        .name("xyrion-wake".into())
        .spawn(move || wake_loop(shared, paths, tx));
    if let Err(e) = spawned {
        eprintln!("xyrion wake: failed to start listener thread: {e}");
    }
}

#[cfg(test)]
mod v02_tests {
    use super::*;

    #[test]
    fn noise_tracker_skips_startup_silence_and_freezes_on_speech() {
        // Startup zeros must not calibrate the floor to zero.
        let mut n = NoiseTracker::new();
        for _ in 0..12 {
            assert!(!n.calibrate(0.0));
        }
        assert!(n.is_calibrating());
        for _ in 0..8 {
            n.calibrate(0.037);
        }
        assert!(!n.is_calibrating());
        let t = n.threshold(0.02);
        assert!(t > 0.06 && t < 0.09, "threshold={t}");
        assert!(n.calibration_peak() < t);
    }

    #[test]
    fn adaptive_vad_threshold_lifts_above_noise_floor() {
        // Quiet mic keeps the configured minimum.
        assert!((vad_threshold_for(0.02, None) - 0.02).abs() < 1e-6);
        assert!((vad_threshold_for(0.02, Some(0.003)) - 0.02).abs() < 1e-6);
        // The reported user's ambient noise floor (~0.037) must no longer trigger VAD.
        let noisy = vad_threshold_for(0.02, Some(0.037));
        assert!(noisy > 0.06 && noisy < 0.09, "threshold={noisy}");
        // A user-configured higher minimum is respected.
        assert!(vad_threshold_for(0.1, Some(0.037)) >= 0.1);
        // Very loud ambient noise still gets a threshold above the floor.
        let loud = vad_threshold_for(0.02, Some(0.12));
        assert!(loud > 0.12, "threshold={loud}");
        // Garbage inputs fall back to the default minimum.
        assert!((vad_threshold_for(f32::NAN, None) - 0.02).abs() < 1e-6);
        assert!((vad_threshold_for(0.02, Some(f32::NAN)) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn wake_phrase_matching_variants() {
        assert!(matches_wake_phrase("hey xiryuu", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase("Hey Xiryuu!", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase("hei xiryu", "hey xiryuu", 0.5));
        // Real Whisper-tiny output for an edge-tts "Hey Xiryuu" sample: the
        // name is heard as "zero you", split into three words.
        assert!(matches_wake_phrase("Hey, zero you.", "hey xiryuu", 0.5));
        // Whisper may merge the phrase into one token.
        assert!(matches_wake_phrase("heyziryuu", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("halo apa kabar", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey jarvis", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey what's up", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey siri", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase(
            "please hey xiryuu now",
            "hey xiryuu",
            0.5
        ));
        // Default phrase is now "Hei Xyrion" (personal custom-model phrase);
        // the fuzzy fallback must accept it and still reject near-misses.
        assert!(matches_wake_phrase("Hei Xyrion", "Hei Xyrion", 0.5));
        assert!(matches_wake_phrase("Hai Xyrion!", "Hei Xyrion", 0.5));
        assert!(matches_wake_phrase(
            "Hei Xyrion, tolong buka browser",
            "Hei Xyrion",
            0.5
        ));
        assert!(!matches_wake_phrase("hey jarvis", "Hei Xyrion", 0.5));
        assert!(!matches_wake_phrase("halo semuanya", "Hei Xyrion", 0.5));
        // Fan/room-noise false triggers make STT hallucinate unrelated
        // phrases; wake-origin transcripts like these must be rejected before
        // any chat/LLM/TTS work (otherwise the wake loop spams messages).
        for nonsense in [
            "Terima kasih telah menonton!",
            "Terima kasih.",
            "Hmm.",
            "Halo semuanya apa kabar?",
            "Jangan lupa like, comment, dan subscribe.",
            "Sampai jumpa di video berikutnya.",
            "",
            "   ",
        ] {
            assert!(
                !matches_wake_phrase(nonsense, "Hei Xyrion", 0.5),
                "false-trigger transcript must not match wake phrase: {nonsense:?}"
            );
        }
    }

    #[test]
    fn wake_phrase_phonetic_variants_v012() {
        // Real Whisper-base transcripts from wake.jsonl (22 Dec 20:45–20:57)
        // that used to be rejected as false positives even though the user
        // said "Hei Xyrion" and gave a real command.
        for transcript in [
            "Hei, Seryjan!",
            "¡Hey Serion!",
            "Hey Sirions",
            "Hey, Zedion",
            "Hero sepion",
            "Hey, Seryan",
            "Hai Sirian",
            "Hei, Seryjan! Tampilkan jadwalnya di layar.",
            // Real 05:46:55 pre-roll where Whisper dropped the greeting.
            "¡Qué serían!",
            "Serían",
            "serian",
        ] {
            assert!(
                matches_wake_phrase(transcript, "Hei Xyrion", 0.5),
                "phonetic variant must match wake phrase: {transcript:?}"
            );
        }
        // Negatives must stay rejected (no score-only or loose acceptance).
        for transcript in [
            "Hey, gentlemen.",
            "Hey Jarvis",
            "Hey Siri",
            "Serious",
            "This is serious.",
            "Halo semuanya",
            "Halo semuanya apa kabar?",
            "Hey, zero you.",
            "Terima kasih telah menonton!",
            "sa yung senang kadak, bys.",
            "yang akan menggunakan yang yang lebih baik.",
        ] {
            assert!(
                !matches_wake_phrase(transcript, "Hei Xyrion", 0.5),
                "negative transcript must not match wake phrase: {transcript:?}"
            );
        }
    }

    #[test]
    fn sanitizer_strips_markdown_and_symbols() {
        let input = "# Judul\n\n- **satu** poin\n- dua poin\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n[tautan](https://example.com) dan 50% & 2 -> 3\n\n```rust\nlet x = 1;\n```\n\n> kutipan";
        let out = sanitize_for_tts(input);
        assert!(out.contains("Judul"));
        assert!(out.contains("satu poin"));
        assert!(out.contains("Tabel sudah ditampilkan di layar."));
        assert!(out.contains("Kode sudah ditampilkan di layar."));
        assert!(out.contains("tautan"));
        assert!(!out.contains("https://"));
        assert!(out.contains("50 persen"));
        assert!(out.contains(" dan "));
        assert!(out.contains("menjadi"));
        assert!(!out.contains("```"));
        assert!(!out.contains('|'));
    }
}

#[cfg(test)]
mod cloud_stt_and_kws_tests {
    use super::*;

    #[test]
    fn kws_keywords_cover_configured_phrases_and_reject_unknown() {
        let lines = kws_keywords_for_phrase("Hey Xiryuu!").expect("hey xiryuu mapping");
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|l| l.ends_with("@HEY_XIRYUU")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("HH EY1 S IH1 R IY0 Y UW1")));
        assert!(lines.iter().any(|l| l.starts_with("HH EY1 Z IH1 R IY0")));
        // Alternative spellings/pronunciations map to the same KWS phrases.
        assert!(kws_keywords_for_phrase("hei xiryuu").is_some());
        assert!(kws_keywords_for_phrase("hey xiryu").is_some());
        let xirion = kws_keywords_for_phrase("Hey Xyrion").expect("xyrion mapping");
        assert!(xirion.iter().all(|l| l.ends_with("@HEY_XIRION")));
        // The new default phrase and its variants map to the same KWS words.
        for phrase in ["Hei Xyrion", "hei xyrion", "Hey Xirion", "hei xirion"] {
            let lines = kws_keywords_for_phrase(phrase).expect("xyrion variant mapping");
            assert!(lines.iter().all(|l| l.ends_with("@HEY_XIRION")));
        }
        // Unsupported phrases must fall back to Whisper rather than mis-trigger.
        assert!(kws_keywords_for_phrase("hey jarvis").is_none());
        assert!(kws_keywords_for_phrase("computer").is_none());
        assert!(kws_keywords_for_phrase("").is_none());

        assert_eq!(
            kws_detection_label("DETECTED HEY_XIRYUU\n"),
            Some("HEY_XIRYUU")
        );
        assert_eq!(kws_detection_label("READY"), None);
        assert_eq!(kws_detection_label("DETECTED "), None);
        assert_eq!(kws_detection_label(" WAV foo 1 HEY_XIRYUU"), None);
    }

    #[test]
    fn cloud_stt_config_uses_defaults_and_plan_order() {
        let mut voice = VoiceConfig::default();
        voice.stt_gemini_api_key = "gem-test".into();
        voice.stt_groq_api_key = "gsk-test".into();
        voice.stt_vocabulary = vec!["Xyrion".into(), "UAA009".into()];
        voice.stt_language = "id".into();
        let cfg = cloud_stt_config_for(&voice);
        assert_eq!(cfg.provider, "groq");
        assert_eq!(cfg.gemini_model, "gemini-transcribe-1");
        assert_eq!(cfg.groq_model, "whisper-large-v3");
        assert_eq!(cfg.groq_key, "gsk-test");
        assert_eq!(cfg.vocabulary, vec!["Xyrion", "UAA009"]);
        assert_eq!(crate::stt::cloud_plan(&cfg), vec!["groq", "gemini"]);

        // Explicit primary tries the other cloud provider when its own key is
        // missing (v0.13 fallback chain), then local.
        voice.stt_provider = "groq".into();
        let cfg = cloud_stt_config_for(&voice);
        assert_eq!(crate::stt::cloud_plan(&cfg), vec!["groq", "gemini"]);
        voice.stt_groq_api_key.clear();
        let cfg = cloud_stt_config_for(&voice);
        assert_eq!(crate::stt::cloud_plan(&cfg), vec!["gemini"]);

        // Custom model names override the defaults; empty falls back to them.
        voice.stt_groq_api_key = "gsk-test".into();
        voice.stt_provider = "gemini".into();
        voice.stt_gemini_model = "gemini-transcribe-x".into();
        let cfg = cloud_stt_config_for(&voice);
        assert_eq!(cfg.gemini_model, "gemini-transcribe-x");
        assert_eq!(crate::stt::cloud_plan(&cfg), vec!["gemini", "groq"]);
        voice.stt_gemini_model.clear();
        assert_eq!(
            cloud_stt_config_for(&voice).gemini_model,
            "gemini-transcribe-1"
        );
    }

    #[test]
    fn split_wake_command_variants() {
        let phrase = "Hei Xyrion";
        let t = 0.5;
        let cases: Vec<(&str, Option<&str>)> = vec![
            ("Hei Xyrion buka chat.", Some("buka chat.")),
            ("Hei Xyrion, buka chat.", Some("buka chat.")),
            ("Halo, Hei Xyrion, buka chat.", Some("buka chat.")),
            ("Hei Xyrion.", Some("")),
            ("Hey Xyrion.", Some("")),
            ("Terima kasih telah menonton!", None),
        ];
        for (text, expected) in cases {
            let got = split_wake_command(text, phrase, t);
            match expected {
                Some(cmd) => {
                    assert!(got.is_some(), "harus cocok: {text}");
                    assert_eq!(got.unwrap().1, cmd, "teks: {text}");
                }
                None => assert!(got.is_none(), "tidak boleh cocok: {text}"),
            }
        }
    }

    #[test]
    fn wake_engine_choice_prefers_custom_then_kws_then_whisper() {
        use WakeEngineChoice::*;
        assert_eq!(choose_wake_engine("auto", true, true), Custom);
        assert_eq!(choose_wake_engine("auto", false, true), Kws);
        assert_eq!(choose_wake_engine("auto", false, false), Whisper);
        assert_eq!(choose_wake_engine("custom", true, false), Custom);
        assert_eq!(choose_wake_engine("custom", false, true), Kws);
        assert_eq!(choose_wake_engine("custom", false, false), Whisper);
        assert_eq!(choose_wake_engine("kws", true, true), Kws);
        assert_eq!(choose_wake_engine("kws", true, false), Whisper);
        assert_eq!(choose_wake_engine("whisper", true, true), Whisper);
        assert_eq!(choose_wake_engine(" AUTO ", true, false), Custom);
        assert_eq!(choose_wake_engine("", false, false), Whisper);
    }
}

#[cfg(test)]
mod wake_capture_tests {
    use super::*;
    use crate::config::{AppPaths, Config};
    use crate::state::{new_shared, with_shared, WakeSaveRequest};

    fn temp_paths(tag: &str) -> AppPaths {
        let base = std::env::temp_dir().join(format!(
            "xyrion-wakecapture-{tag}-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        }
    }

    fn tone(seconds: f32, hz: f32) -> Vec<f32> {
        let n = (seconds * TARGET_SAMPLE_RATE as f32) as usize;
        (0..n)
            .map(|i| {
                (i as f32 / TARGET_SAMPLE_RATE as f32 * hz * std::f32::consts::TAU).sin() * 0.1
            })
            .collect()
    }

    #[test]
    fn parse_helper_detection_old_new_kws_and_garbage() {
        // v0.10 custom helper: DETECTED WAKE <score> <rms> <gate>
        let d = parse_helper_detection("DETECTED WAKE 0.812 0.034 1").expect("new line");
        assert_eq!(d.label, "WAKE");
        assert!((d.score - 0.812).abs() < 1e-6);
        assert!((d.rms - 0.034).abs() < 1e-6);
        assert!(d.gate);

        let d = parse_helper_detection("DETECTED WAKE 0.900 0.020 0").expect("gate blocked");
        assert!(!d.gate);
        assert!((d.score - 0.9).abs() < 1e-6);

        // Legacy custom helper line (no numbers): score=0, rms=0, gate=true.
        let d = parse_helper_detection("DETECTED WAKE").expect("legacy");
        assert_eq!(d.label, "WAKE");
        assert_eq!(d.score, 0.0);
        assert_eq!(d.rms, 0.0);
        assert!(d.gate);
        let d = parse_helper_detection("DETECTED WAKE   ").expect("legacy padded");
        assert_eq!((d.score, d.rms, d.gate), (0.0, 0.0, true));

        // Sherpa KWS helper: DETECTED <LABEL> (no numbers).
        let d = parse_helper_detection("DETECTED HEY_XIRYUU").expect("kws");
        assert_eq!(d.label, "HEY_XIRYUU");
        assert_eq!((d.score, d.rms, d.gate), (0.0, 0.0, true));

        // Non-detection lines are ignored (READY, SCORE, WAV, debug, empty).
        for line in [
            "READY",
            "SCORE 0.812345",
            "WAV /tmp/x.wav 1 WAKE",
            "DETECTED ",
            "DETECTED",
            "garbage",
            "DETECTED WAKEEXTRA",
            "",
        ] {
            assert!(
                parse_helper_detection(line).is_none()
                    || parse_helper_detection(line).unwrap().label == "WAKEEXTRA",
                "line={line:?} -> {:?}",
                parse_helper_detection(line)
            );
        }
        assert!(parse_helper_detection("DETECTED ").is_none());
        assert!(parse_helper_detection("READY").is_none());
        assert!(parse_helper_detection("SCORE 0.5").is_none());

        // Broken numeric fields fall back to safe defaults instead of failing.
        let d = parse_helper_detection("DETECTED WAKE abc def xyz").expect("broken numbers");
        assert_eq!(d.label, "WAKE");
        assert_eq!(d.score, 0.0);
        assert_eq!(d.rms, 0.0);
        assert!(d.gate);
        let d = parse_helper_detection("DETECTED WAKE 0.8").expect("score only");
        assert!((d.score - 0.8).abs() < 1e-6);
        assert_eq!(d.rms, 0.0);
        assert!(d.gate);
        let d = parse_helper_detection("DETECTED WAKE 0.8 0.05").expect("score+rms");
        assert!(d.gate, "missing gate token defaults to ok");
        let d = parse_helper_detection("DETECTED WAKE -0.2 NaN 1").expect("negative");
        assert_eq!(d.score, 0.0);
        assert_eq!(d.rms, 0.0);
        assert!(d.gate);
    }

    #[test]
    fn ring_buffer_appends_slices_and_stays_bounded() {
        let ring = WakeRing::new(1.0);
        assert_eq!(ring.capacity(), 16_000);
        assert!(ring.is_empty());
        ring.push(&[1.0, 2.0, 3.0]);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.snapshot_last(2), vec![2.0, 3.0]);
        assert_eq!(ring.snapshot_last(99), vec![1.0, 2.0, 3.0]);
        assert!(ring.snapshot_last(0).is_empty());

        // Push more than capacity in one chunk: only the newest 16 000 survive.
        let big: Vec<f32> = (0..20_000).map(|i| i as f32).collect();
        ring.push(&big);
        assert_eq!(ring.len(), 16_000);
        assert_eq!(ring.snapshot_last(1), vec![19_999.0]);
        let tail = ring.snapshot_last(16_000);
        assert_eq!(tail.first().copied(), Some(4_000.0));
        assert_eq!(ring.snapshot_seconds(0.5).len(), 8_000);
        assert_eq!(ring.snapshot_seconds(0.5)[0], 12_000.0);
        // Snapshot asks for more than capacity -> capped, no panic.
        assert_eq!(ring.snapshot_last(1_000_000).len(), 16_000);

        // Small appends keep sliding the window; never exceeds capacity.
        for chunk in 0..100 {
            ring.push(&[chunk as f32; 100]);
            assert_eq!(ring.len(), 16_000);
        }
        assert_eq!(ring.snapshot_last(1), vec![99.0]);

        // Shrinking below 1 s is clamped (minimum ring length is 1 s).
        ring.set_seconds(0.5);
        assert_eq!(ring.capacity(), 16_000);
        assert_eq!(ring.len(), 16_000);
        assert_eq!(ring.snapshot_last(1), vec![99.0]);
        // Growing keeps existing audio and accepts more without fabricating any.
        ring.set_seconds(2.0);
        assert_eq!(ring.capacity(), 32_000);
        assert_eq!(ring.len(), 16_000);
        ring.push(&vec![7.0f32; 16_000]);
        assert_eq!(ring.len(), 32_000);
        assert_eq!(ring.snapshot_last(1), vec![7.0]);
        // Shrinking again drops the oldest audio immediately.
        ring.set_seconds(1.0);
        assert_eq!(ring.capacity(), 16_000);
        assert_eq!(ring.len(), 16_000);
        assert_eq!(ring.snapshot_last(1), vec![7.0]);
        ring.set_seconds(15.0);
        assert_eq!(ring.capacity(), 240_000);
        assert_eq!(ring.len(), 16_000);
        // Invalid/out-of-range seconds are clamped, never panic.
        let r = WakeRing::new(f32::NAN);
        assert_eq!(r.capacity(), 240_000);
        let r = WakeRing::new(0.0);
        assert_eq!(r.capacity(), 16_000);
        let r = WakeRing::new(9999.0);
        assert_eq!(r.capacity(), 960_000);
    }

    #[test]
    fn wake_wav_is_atomic_16k_mono_and_reads_back() {
        let p = temp_paths("wav");
        let path = p.data_dir.join("nested").join("pre.wav");
        let samples = vec![0.0, 0.5, -0.5, 0.25, -0.25];
        write_wake_wav_atomic(&path, &samples).expect("write wav");
        let raw = fs::read(&path).expect("read wav");
        assert_eq!(&raw[0..4], b"RIFF");
        assert_eq!(&raw[8..12], b"WAVE");
        // fmt chunk: PCM, mono, 16000 Hz, 16-bit.
        assert_eq!(u16::from_le_bytes(raw[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(raw[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(raw[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(raw[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(raw[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(raw[40..44].try_into().unwrap()), 10);
        assert_eq!(raw.len(), 44 + 10);
        // No temp files left behind in the target directory.
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["pre.wav".to_string()]);

        let back = read_wav_16k_mono(&path).expect("read back");
        assert_eq!(back.len(), samples.len());
        for (a, b) in samples.iter().zip(back.iter()) {
            assert!((a - b).abs() < 1e-4, "{a} vs {b}");
        }

        // Non-16k input is resampled to 16 kHz on read.
        let other = p.data_dir.join("8k.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&other, spec).unwrap();
        for i in 0..8_000 {
            w.write_sample(
                ((i as f32 / 8_000.0 * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16,
            )
            .unwrap();
        }
        w.finalize().unwrap();
        let resampled = read_wav_16k_mono(&other).expect("resampled");
        assert!(
            (resampled.len() as i64 - 16_000).abs() <= 2,
            "len={}",
            resampled.len()
        );
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn save_request_wrong_writes_clip_meta_pauses_and_logs() {
        let p = temp_paths("wrong");
        let shared = new_shared(Config::default());
        let ring = WakeRing::new(15.0);
        ring.note_detection(HelperDetection {
            label: "WAKE".into(),
            score: 0.812,
            rms: 0.034,
            gate: true,
        });
        ring.push(&tone(6.0, 440.0));
        assert_eq!(ring.snapshot_seconds(10.0).len(), 96_000);

        let out_wav = p.data_dir.join("explicit").join("wrong-clip.wav");
        with_shared(&shared, |s| {
            s.wake_save_request = Some(WakeSaveRequest {
                kind: "wrong".into(),
                note: "video youtube".into(),
                at: Instant::now(),
                out_path: out_wav.display().to_string(),
            });
        });
        assert!(handle_wake_save_request(&shared, &p, &ring, "Hei Xyrion"));
        // Request consumed; second call is a no-op.
        assert!(!handle_wake_save_request(&shared, &p, &ring, "Hei Xyrion"));

        let wav = read_wav_16k_mono(&out_wav).expect("saved wav");
        assert_eq!(wav.len(), 96_000, "6 s of ring audio saved");
        let json_path = out_wav.with_extension("json");
        let meta: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&json_path).expect("meta json")).unwrap();
        assert_eq!(meta["kind"], "wrong");
        assert_eq!(meta["note"], "video youtube");
        assert_eq!(meta["phrase"], "Hei Xyrion");
        assert_eq!(meta["source"], "manual");
        assert!((meta["duration_s"].as_f64().unwrap() - 6.0).abs() < 1e-3);
        assert!((meta["score"].as_f64().unwrap() - 0.812).abs() < 1e-3);
        assert!((meta["rms"].as_f64().unwrap() - 0.034).abs() < 1e-3);
        assert_eq!(meta["gate"], true);

        let s = shared.lock().unwrap();
        assert!(s.wake_save_request.is_none());
        assert!(
            s.wake_paused_until.is_some(),
            "manual wrong pauses wake 60 s"
        );
        let toast = s.toasts.last().expect("toast");
        assert_eq!(toast.text, "Klip salah deteksi disimpan");
        assert!(!toast.error);
        let act = s.activity.last().expect("activity");
        assert_eq!(act.title, "Klip salah deteksi disimpan");
        assert!(act.detail.as_ref().unwrap().contains("wrong-clip.wav"));
        assert!(act.detail.as_ref().unwrap().contains("video youtube"));
        assert!(act.detail.as_ref().unwrap().contains("dijeda 60 dtk"));
        drop(s);

        let log = tail_wake_log(&p, 10);
        assert!(
            log.iter()
                .any(|l| l.contains("saved_wrong") && l.contains("wrong-clip.wav")),
            "log={log:?}"
        );
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn save_request_miss_works_without_detection_and_saves_to_near_miss() {
        let p = temp_paths("miss");
        let shared = new_shared(Config::default());
        let ring = WakeRing::new(15.0);
        ring.push(&tone(4.0, 330.0));
        with_shared(&shared, |s| {
            s.wake_save_request = Some(WakeSaveRequest {
                kind: "miss".into(),
                note: "panggilan dari dapur".into(),
                at: Instant::now(),
                out_path: String::new(),
            });
        });
        assert!(handle_wake_save_request(&shared, &p, &ring, "Hei Xyrion"));

        let dir = wake_near_miss_dir(&p);
        let wavs: Vec<PathBuf> = fs::read_dir(&dir)
            .expect("near-miss dir")
            .flatten()
            .map(|e| e.path())
            .filter(|e| e.extension().and_then(|x| x.to_str()) == Some("wav"))
            .collect();
        assert_eq!(wavs.len(), 1, "one near-miss wav saved");
        let name = wavs[0].file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("miss-"), "name={name}");
        let meta_path = wavs[0].with_extension("json");
        let meta: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&meta_path).expect("meta")).unwrap();
        assert_eq!(meta["kind"], "miss");
        assert_eq!(meta["note"], "panggilan dari dapur");
        assert_eq!(meta["phrase"], "Hei Xyrion");
        assert!(meta["score"].is_null(), "miss has no score field");
        let saved = read_wav_16k_mono(&wavs[0]).unwrap();
        assert_eq!(saved.len(), 64_000, "4 s saved");
        // Nothing written to hard-negatives for a miss.
        assert!(!wake_hard_negatives_dir(&p).exists());

        let s = shared.lock().unwrap();
        assert!(s.wake_save_request.is_none());
        assert!(s.wake_paused_until.is_none(), "miss does not pause wake");
        assert_eq!(
            s.toasts.last().unwrap().text,
            "Klip panggilan terlewat disimpan"
        );
        assert_eq!(
            s.activity.last().unwrap().title,
            "Klip panggilan terlewat disimpan"
        );
        drop(s);
        let log = tail_wake_log(&p, 10);
        assert!(
            log.iter()
                .any(|l| l.contains("saved_miss") && l.contains("miss-")),
            "log={log:?}"
        );
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn save_request_with_empty_ring_reports_error_and_clears() {
        let p = temp_paths("empty");
        let shared = new_shared(Config::default());
        let ring = WakeRing::new(15.0);
        // Short burst (< 0.1 s) is not enough to save.
        ring.push(&[0.1f32; 800]);
        with_shared(&shared, |s| {
            s.wake_save_request = Some(WakeSaveRequest {
                kind: "wrong".into(),
                note: "".into(),
                at: Instant::now(),
                out_path: p
                    .data_dir
                    .join("should-not-exist.wav")
                    .display()
                    .to_string(),
            });
        });
        assert!(handle_wake_save_request(&shared, &p, &ring, "Hei Xyrion"));
        assert!(!p.data_dir.join("should-not-exist.wav").exists());
        let s = shared.lock().unwrap();
        assert!(
            s.wake_save_request.is_none(),
            "request cleared even on failure"
        );
        let toast = s.toasts.last().unwrap();
        assert!(toast.error);
        assert!(
            toast.text.contains("Belum ada audio wake"),
            "{}",
            toast.text
        );
        assert_eq!(s.activity.last().unwrap().title, "Klip wake gagal disimpan");
        drop(s);
        let log = tail_wake_log(&p, 10);
        assert!(
            log.iter()
                .any(|l| l.contains("saved_skipped") && l.contains("ring_empty")),
            "log={log:?}"
        );

        // Unknown kind is rejected (cleared + error toast), nothing written.
        with_shared(&shared, |s| {
            s.wake_save_request = Some(WakeSaveRequest {
                kind: "nonsense".into(),
                note: String::new(),
                at: Instant::now(),
                out_path: String::new(),
            });
        });
        ring.push(&tone(1.0, 200.0));
        assert!(handle_wake_save_request(&shared, &p, &ring, "Hei Xyrion"));
        assert!(!wake_hard_negatives_dir(&p).exists());
        assert!(!wake_near_miss_dir(&p).exists());
        assert!(shared.lock().unwrap().toasts.last().unwrap().error);
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn wake_log_appends_rotates_and_tails() {
        let p = temp_paths("log");
        let path = wake_log_file(&p);
        // Append adds an `at` timestamp and preserves the event fields.
        log_wake_event(
            &p,
            serde_json::json!({"event": "detected", "score": 0.8, "engine": "custom"}),
        );
        log_wake_event(
            &p,
            serde_json::json!({"event": "verification", "accepted": false, "mode": "strict"}),
        );
        let lines = tail_wake_log(&p, 20);
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(v["event"], "detected");
        assert!(
            v["at"].as_str().map(|s| s.len() >= 19).unwrap_or(false),
            "at missing: {v}"
        );
        assert_eq!(tail_wake_log(&p, 1).len(), 1);
        assert!(tail_wake_log(&p, 1)[0].contains("verification"));

        // Rotation: 2100 lines are trimmed to the newest 1500.
        let mut raw = String::new();
        for i in 0..2100 {
            raw.push_str(&format!("{{\"event\":\"detected\",\"i\":{i}}}\n"));
        }
        fs::write(&path, raw).unwrap();
        let kept = trim_wake_log(&path).expect("trimmed");
        assert_eq!(kept, 1500);
        let after = tail_wake_log(&p, 5000);
        assert_eq!(after.len(), 1500);
        assert!(after[0].contains("\"i\":600"), "first={}", after[0]);
        assert!(after[1499].contains("\"i\":2099"), "last={}", after[1499]);

        // Below the cap nothing is trimmed.
        fs::write(&path, "{\"event\":\"x\"}\n{\"event\":\"y\"}\n").unwrap();
        assert!(trim_wake_log(&path).is_none());
        assert_eq!(tail_wake_log(&p, 20).len(), 2);
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn verify_model_paths_prefer_base_then_fallback_tiny() {
        let p = temp_paths("models");
        let models = p.models_dir();
        fs::create_dir_all(&models).unwrap();
        // Only tiny present: base request falls back to tiny.
        fs::write(models.join("ggml-tiny-q5_1.bin"), b"t").unwrap();
        let got = wake_verify_model_paths(&p, "base");
        assert_eq!(
            got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["tiny"]
        );
        // Add base: base requested first, tiny still listed as fallback.
        fs::write(models.join("ggml-base-q5_1.bin"), b"b").unwrap();
        let got = wake_verify_model_paths(&p, "base");
        assert_eq!(
            got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["base", "tiny"]
        );
        assert_eq!(wake_verify_model_paths(&p, "tiny").len(), 1);
        assert_eq!(wake_verify_model_paths(&p, "TINY")[0].0, "tiny");
        // `small` is missing -> base, tiny fallbacks.
        let got = wake_verify_model_paths(&p, "small");
        assert_eq!(
            got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["base", "tiny"]
        );
        // Empty config behaves like `base`.
        assert_eq!(wake_verify_model_paths(&p, "  ")[0].0, "base");
        // `<data>/models/whisper/ggml-base-q5_1.bin` is preferred over the flat
        // layout when both exist.
        fs::create_dir_all(models.join("whisper")).unwrap();
        fs::write(models.join("whisper").join("ggml-base-q5_1.bin"), b"w").unwrap();
        let got = wake_verify_model_paths(&p, "base");
        assert!(got[0].1.ends_with("whisper/ggml-base-q5_1.bin"), "{got:?}");
        // Explicit file path in the config is honoured directly.
        let custom = p.data_dir.join("my-model.bin");
        fs::write(&custom, b"c").unwrap();
        let got = wake_verify_model_paths(&p, &custom.display().to_string());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, custom);
        // No models at all -> empty list (verification falls back to lenient).
        let empty = temp_paths("models-empty");
        assert!(wake_verify_model_paths(&empty, "base").is_empty());
        let _ = fs::remove_dir_all(&p.data_dir);
        let _ = fs::remove_dir_all(&empty.data_dir);
    }
}

// ===========================================================================
// Edge TTS streaming regression tests (v0.14)
// ===========================================================================
//
// Kept in a separate module (instead of `mod tests`) so the provider-chain work
// in `mod tests` can evolve without merge churn here.

#[cfg(test)]
mod edge_tests {
    use super::*;

    #[test]
    fn rate_argument_formatting() {
        assert_eq!(edge_rate_for_speed(1.0), "+0%");
        assert_eq!(edge_rate_for_speed(1.1), "+10%");
        assert_eq!(edge_rate_for_speed(0.9), "-10%");
        assert_eq!(edge_rate_for_speed(2.0), "+100%");
        assert_eq!(edge_rate_for_speed(0.5), "-50%");
        // Out-of-range values clamp to Edge's sane 0.5x..=2.0x window.
        assert_eq!(edge_rate_for_speed(0.1), "-50%");
        assert_eq!(edge_rate_for_speed(5.0), "+100%");
        // Non-finite / non-positive input means "normal speed".
        assert_eq!(edge_rate_for_speed(f32::NAN), "+0%");
        assert_eq!(edge_rate_for_speed(0.0), "+0%");
        assert_eq!(edge_rate_for_speed(-1.0), "+0%");
        // Rounding is by whole percent (no decimals in the Edge argument).
        // 1.005 f32 is slightly below 1.005, so the delta rounds down to 0%.
        assert_eq!(edge_rate_for_speed(1.005), "+0%");
        assert_eq!(edge_rate_for_speed(1.0049), "+0%");
        assert_eq!(edge_rate_for_speed(1.006), "+1%");
        assert_eq!(edge_rate_for_speed(1.049), "+5%");
    }

    #[test]
    fn edge_bridge_script_streams() {
        // Regression guard: `.save()` stalled for 32.31 s once (measured).
        assert!(
            EDGE_BRIDGE_SCRIPT.contains(".stream()"),
            "helper must use Communicate.stream()"
        );
        assert!(
            !EDGE_BRIDGE_SCRIPT.contains(".save("),
            "helper must not call Communicate.save() (the 32 s stall)"
        );
        // Chunks must be written as they arrive, not buffered to the end.
        assert!(EDGE_BRIDGE_SCRIPT.contains("f.write(chunk[\"data\"])"));
        assert!(EDGE_BRIDGE_SCRIPT.contains("f.flush()"));
        assert!(EDGE_BRIDGE_SCRIPT.contains("os.path.getsize(out)"));
        // Rate support for voice.tts_speed.
        assert!(EDGE_BRIDGE_SCRIPT.contains("kwargs[\"rate\"] = rate"));
    }

    #[test]
    fn edge_bridge_script_single_attempt_timeout() {
        assert!(
            EDGE_BRIDGE_SCRIPT.contains("timeout=15"),
            "one attempt with a 15 s budget"
        );
        assert!(
            !EDGE_BRIDGE_SCRIPT.contains("range(2)"),
            "the helper must not retry twice (2 x 10 s stall)"
        );
        assert!(
            !EDGE_BRIDGE_SCRIPT.contains("timeout=10"),
            "the old 10 s per-attempt timeout is gone"
        );
        // The JSON-line protocol is unchanged apart from the added `rate` field.
        assert!(
            EDGE_BRIDGE_SCRIPT.contains("\"out\": out")
                || EDGE_BRIDGE_SCRIPT.contains("req.get(\"out\")")
        );
    }

    #[test]
    fn edge_timeouts_are_fifteen_seconds() {
        assert_eq!(EDGE_HELPER_TIMEOUT, Duration::from_secs(15));
        assert_eq!(EDGE_CLI_TIMEOUT, Duration::from_secs(15));
    }

    #[test]
    fn edge_chunks_split_sentences_within_limit() {
        let text = "Kalimat pertama cukup pendek. Kalimat kedua juga pendek! \
                    Apakah kalimat ketiga ini sebuah pertanyaan? Ya, tentu saja. \
                    Dan ini kalimat kelima yang membuat total teks melewati batas \
                    satu chunk Edge TTS sehingga pemisahan benar benar terjadi.";
        assert!(text.chars().count() > EDGE_TTS_MAX_CHARS);
        let chunks = split_edge_tts_chunks(text);
        assert!(chunks.len() >= 2, "expected several chunks: {chunks:?}");
        for chunk in &chunks {
            assert!(!chunk.is_empty());
            assert!(
                chunk.chars().count() <= EDGE_TTS_MAX_CHARS,
                "chunk over limit: {chunk:?}"
            );
        }
        // Joining the chunks reproduces the normalized text.
        assert_eq!(chunks.join(" "), normalize_tts_text(text));
    }

    #[test]
    fn edge_long_reply_is_split_into_many_chunks() {
        // 300+ chars of natural prose must not become one huge synthesis request.
        let text = "Ini adalah balasan panjang yang terdiri dari beberapa kalimat. \
                    Setiap kalimat harus dipisahkan agar audio pertama bisa mulai \
                    diputar secepat mungkin tanpa menunggu seluruh balasan selesai \
                    disintesis oleh layanan Edge TTS. Kalimat terakhir menutup \
                    balasan ini dengan ringkas. Terima kasih sudah mendengarkan \
                    penjelasan singkat ini sampai selesai.";
        assert!(text.chars().count() > 300);
        let chunks = split_edge_tts_chunks(text);
        assert!(chunks.len() >= 2, "expected 2+ chunks: {chunks:?}");
        for chunk in &chunks {
            assert!(chunk.chars().count() <= EDGE_TTS_MAX_CHARS);
        }
        assert_eq!(chunks.join(" "), normalize_tts_text(text));
    }

    #[test]
    fn edge_chunks_empty_text_is_no_op() {
        assert!(split_edge_tts_chunks("").is_empty());
        assert!(split_edge_tts_chunks("   \n\t ").is_empty());
    }
}
