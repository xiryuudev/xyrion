//! LLM model catalog fetch (`GET {base_url}/models`).
//!
//! [`spawn_fetch`] performs the request on a background thread and writes the
//! result into `shared.model_catalog` / `model_catalog_for` /
//! `model_catalog_loading` / `model_catalog_error`. OpenAI-compatible
//! providers expose very different `/models` payloads, so metadata is parsed
//! flexibly (top-level or nested under `architecture` / `top_provider` /
//! `capabilities` / `limits`) and a small built-in table fills gaps for common
//! models.

use crate::backend::truncate_exact;
use crate::state::{with_shared, ModelEntry, Shared};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ERROR_BODY: usize = 300;

/// Fetch the model list for a profile in the background.
///
/// `model_catalog_loading` is set before the request starts and cleared when
/// it finishes. On success the catalog is replaced and `model_catalog_for` is
/// set to `profile_name`; on failure `model_catalog_error` is set and an
/// error toast is shown.
pub fn spawn_fetch(shared: Shared, profile_name: String, base_url: String, api_key: String) {
    with_shared(&shared, |s| {
        s.model_catalog_loading = true;
        s.model_catalog_error = None;
    });
    let worker_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("xyrion-models".into())
        .spawn(move || fetch_models(worker_shared, profile_name, base_url, api_key));
    if let Err(err) = spawned {
        with_shared(&shared, |s| {
            let message = format!("Gagal memulai pengambilan daftar model: {err}");
            s.model_catalog_loading = false;
            s.model_catalog_error = Some(message.clone());
            s.toast(truncate_exact(&message, 160), true);
        });
    }
}

fn fetch_models(shared: Shared, profile_name: String, base_url: String, api_key: String) {
    match fetch_catalog(&base_url, &api_key) {
        Ok(entries) => {
            with_shared(&shared, |s| {
                s.model_catalog = entries;
                s.model_catalog_for = Some(profile_name);
                s.model_catalog_loading = false;
                s.model_catalog_error = None;
            });
        }
        Err(err) => {
            with_shared(&shared, |s| {
                let message = format!("Gagal mengambil daftar model: {err}");
                s.model_catalog_loading = false;
                s.model_catalog_error = Some(message.clone());
                s.toast(truncate_exact(&message, 160), true);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// Candidate `/models` URLs for a profile Base URL.
///
/// Trailing slashes and an accidental `/chat/completions` suffix are stripped.
/// When the Base URL ends in an API version segment (`/v1`, `/v2`, `/v1beta`,
/// ...) the endpoint lives directly underneath it; otherwise `/v1/models` is
/// tried first and the unversioned `/models` is used as a fallback.
fn model_urls(base_url: &str) -> Vec<String> {
    let base = base_url.trim().trim_end_matches('/');
    let base = base.strip_suffix("/chat/completions").unwrap_or(base);
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return Vec::new();
    }
    if base.ends_with("/models") {
        return vec![base.to_string()];
    }
    let last = base.rsplit('/').next().unwrap_or("");
    if is_version_segment(last) {
        vec![format!("{base}/models")]
    } else {
        vec![format!("{base}/v1/models"), format!("{base}/models")]
    }
}

fn is_version_segment(segment: &str) -> bool {
    let segment = segment.trim();
    let rest = match segment
        .strip_prefix('v')
        .or_else(|| segment.strip_prefix('V'))
    {
        Some(rest) => rest,
        None => return false,
    };
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

fn fetch_catalog(base_url: &str, api_key: &str) -> Result<Vec<ModelEntry>, String> {
    let candidates = model_urls(base_url);
    if candidates.is_empty() {
        return Err(
            "Base URL profil kosong. Isi Base URL (mis. https://api.deepseek.com/v1).".into(),
        );
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .user_agent(format!("xyrion/{}", crate::version()))
        .build()
        .map_err(|e| format!("Gagal membuat HTTP client: {e}"))?;
    let key = api_key.trim();
    let mut last_error = String::new();
    for url in &candidates {
        let mut request = client.get(url).header("Accept", "application/json");
        if !key.is_empty() {
            request = request.bearer_auth(key);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(err) => {
                last_error = format!("Gagal menghubungi {url}: {err}");
                continue;
            }
        };
        let status = response.status();
        let body = match response.text() {
            Ok(body) => body,
            Err(err) => {
                last_error = format!("Gagal membaca respons dari {url}: {err}");
                continue;
            }
        };
        if !status.is_success() {
            last_error = format!(
                "HTTP {} dari {url}: {}",
                status.as_u16(),
                truncate_exact(body.trim(), MAX_ERROR_BODY)
            );
            // A missing endpoint on the guessed path is worth retrying with
            // the other candidate; auth/rate errors are not.
            if status.as_u16() == 404 || status.as_u16() == 405 {
                continue;
            }
            return Err(last_error);
        }
        let entries = parse_models_json(&body).map_err(|err| format!("{err} (dari {url})"))?;
        if entries.is_empty() {
            return Err(format!(
                "Provider tidak mengembalikan model apa pun dari {url}."
            ));
        }
        return Ok(entries);
    }
    Err(if last_error.is_empty() {
        "Tidak ada URL /models yang bisa dicoba.".into()
    } else {
        last_error
    })
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn parse_models_json(body: &str) -> Result<Vec<ModelEntry>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("Respons bukan JSON valid: {e}"))?;
    let items: Vec<&Value> = if let Some(array) = value.as_array() {
        array.iter().collect()
    } else if let Some(array) = value.get("data").and_then(Value::as_array) {
        array.iter().collect()
    } else if let Some(array) = value.get("models").and_then(Value::as_array) {
        array.iter().collect()
    } else {
        return Err("Respons tidak berisi daftar model (data[]).".into());
    };
    Ok(entries_from_items(&items))
}

fn entries_from_items(items: &[&Value]) -> Vec<ModelEntry> {
    let mut out: Vec<ModelEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in items {
        let entry = match entry_from_item(item) {
            Some(entry) => entry,
            None => continue,
        };
        if seen.insert(entry.id.to_ascii_lowercase()) {
            out.push(entry);
        }
    }
    out
}

fn entry_from_item(item: &Value) -> Option<ModelEntry> {
    if !item.is_object() {
        return None;
    }
    let id = first_string(item, &["id", "model", "name", "slug"])
        .unwrap_or_default()
        .trim()
        .to_string();
    if id.is_empty() {
        return None;
    }
    let mut name = first_string(item, &["name", "display_name", "title"])
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        name = id.clone();
    }
    // `owned_by` is the OpenAI field; OpenRouter and friends use provider-ish
    // names instead.
    let owned_by = first_string(
        item,
        &["owned_by", "ownedBy", "provider", "organization", "owner"],
    )
    .unwrap_or_default()
    .trim()
    .to_string();

    let sources = lookups(item);
    let output_modalities = extract_output_modalities(&sources);
    let context_window = find_value(
        &sources,
        &[
            "context_window",
            "contextWindow",
            "context_length",
            "contextLength",
            "max_context_length",
            "max_model_len",
            "max_context_tokens",
            "context_size",
            "max_sequence_length",
            "max_seq_len",
            "n_ctx",
            "context",
        ],
    )
    .and_then(value_u32);
    let max_output_tokens = find_value(
        &sources,
        &[
            "max_output_tokens",
            "maxOutputTokens",
            "max_completion_tokens",
            "max_completion_length",
            "max_output_length",
            "output_token_limit",
            "output_tokens",
            "max_tokens",
        ],
    )
    .and_then(value_u32);
    let max_input_tokens = find_value(
        &sources,
        &[
            "max_input_tokens",
            "maxInputTokens",
            "max_prompt_tokens",
            "max_input_length",
            "input_token_limit",
            "prompt_token_limit",
        ],
    )
    .and_then(value_u32);
    let reasoning_efforts = extract_reasoning_efforts(&sources);
    let input_modalities = extract_input_modalities(&sources);
    let supports_tools = extract_supports_tools(&sources, item);

    let mut entry = ModelEntry {
        id,
        name,
        owned_by,
        context_window,
        max_output_tokens,
        max_input_tokens,
        reasoning_efforts,
        input_modalities,
        supports_tools,
    };
    apply_known_model(&mut entry);
    // `ModelEntry` has no output-modalities slot (the UI only needs inputs for
    // the vision toggle), but a provider that describes outputs and omits
    // inputs is still a text-input model.
    if entry.input_modalities.is_empty() && !output_modalities.is_empty() {
        entry.input_modalities.push("text".to_string());
    }
    Some(entry)
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

/// Objects that may carry model metadata: the item itself first, then known
/// provider-specific containers.
fn lookups(item: &Value) -> Vec<&Value> {
    let mut out = vec![item];
    for key in [
        "architecture",
        "top_provider",
        "capabilities",
        "capability",
        "limits",
        "reasoning",
        "meta",
        "metadata",
    ] {
        if let Some(value) = item.get(key) {
            if value.is_object() {
                out.push(value);
            }
        }
    }
    out
}

/// Find the first non-null value for `keys`, checking each key across all
/// metadata containers before moving to the next key (so a specific key in a
/// nested object wins over a generic alias at the top level).
fn find_value<'a>(sources: &[&'a Value], keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        for source in sources {
            if let Some(value) = source.get(*key) {
                if !value.is_null() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// Find the first non-empty string list for `keys`.
fn find_list(sources: &[&Value], keys: &[&str]) -> Vec<String> {
    for key in keys {
        for source in sources {
            if let Some(value) = source.get(*key) {
                if value.is_null() {
                    continue;
                }
                let list = string_list_lower(value);
                if !list.is_empty() {
                    return list;
                }
            }
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Metadata extraction
// ---------------------------------------------------------------------------

fn extract_reasoning_efforts(sources: &[&Value]) -> Vec<String> {
    let mut efforts = find_list(
        sources,
        &[
            "supported_effort_levels",
            "reasoning_efforts",
            "supported_reasoning_efforts",
            "supported_effort",
            "reasoning_effort_levels",
            "supported_efforts",
            "effort_levels",
            "efforts",
        ],
    );
    efforts.retain(|effort| effort != "auto" && effort != "default");
    efforts
}

fn extract_input_modalities(sources: &[&Value]) -> Vec<String> {
    let direct = find_list(
        sources,
        &[
            "input_modalities",
            "inputModalities",
            "input_modality",
            "supported_input_modalities",
        ],
    );
    if !direct.is_empty() {
        return direct;
    }
    if let Some(modalities) = find_value(sources, &["modalities"]) {
        if let Some(input) = modalities.get("input") {
            let list = string_list_lower(input);
            if !list.is_empty() {
                return list;
            }
        }
        if modalities.is_array() {
            let list = string_list_lower(modalities);
            if !list.is_empty() {
                return list;
            }
        }
    }
    if let Some(modality) = find_value(sources, &["modality"]).and_then(Value::as_str) {
        if let Some((input, _output)) = modality.split_once("->") {
            let list = split_modalities(input);
            if !list.is_empty() {
                return list;
            }
        }
    }
    if let Some(vision) =
        find_value(sources, &["vision", "supports_vision", "supportsVision"]).and_then(value_bool)
    {
        if vision {
            return vec!["text".to_string(), "image".to_string()];
        }
    }
    Vec::new()
}

fn extract_output_modalities(sources: &[&Value]) -> Vec<String> {
    let direct = find_list(
        sources,
        &["output_modalities", "outputModalities", "output_modality"],
    );
    if !direct.is_empty() {
        return direct;
    }
    if let Some(modalities) = find_value(sources, &["modalities"]) {
        if let Some(output) = modalities.get("output") {
            let list = string_list_lower(output);
            if !list.is_empty() {
                return list;
            }
        }
    }
    if let Some(modality) = find_value(sources, &["modality"]).and_then(Value::as_str) {
        if let Some((_input, output)) = modality.split_once("->") {
            let list = split_modalities(output);
            if !list.is_empty() {
                return list;
            }
        }
    }
    Vec::new()
}

fn extract_supports_tools(sources: &[&Value], item: &Value) -> Option<bool> {
    for key in [
        "supports_tools",
        "supports_function_calling",
        "supports_tool_calling",
        "supports_tools_call",
        "function_calling",
        "tool_calling",
        "tool_use",
        "tools",
    ] {
        for source in sources {
            if let Some(value) = source.get(key) {
                if let Some(supported) = value_bool(value) {
                    return Some(supported);
                }
            }
        }
    }
    // OpenRouter-style: `supported_parameters: ["tools", ...]`.
    if let Some(params) = item.get("supported_parameters").and_then(Value::as_array) {
        let has_tools = params.iter().filter_map(Value::as_str).any(|param| {
            matches!(
                param.trim().to_ascii_lowercase().as_str(),
                "tools" | "tool_choice" | "functions" | "function_calling"
            )
        });
        return Some(has_tools);
    }
    None
}

// ---------------------------------------------------------------------------
// Primitive JSON helpers
// ---------------------------------------------------------------------------

fn split_modalities(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split('+') {
        push_lower(&mut out, part);
    }
    out
}

fn push_lower(out: &mut Vec<String>, raw: &str) {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() {
        return;
    }
    if out.iter().any(|entry| entry == &value) {
        return;
    }
    out.push(value);
}

/// Normalize a value that should be a list of short labels (modalities,
/// reasoning efforts). Accepts arrays of strings/numbers/objects, delimiter
/// separated strings, and objects used as sets.
fn string_list_lower(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(text) => split_labels(&mut out, text),
                    Value::Number(number) => push_lower(&mut out, &number.to_string()),
                    Value::Object(map) => {
                        for key in ["effort", "name", "id", "level", "value", "label"] {
                            if let Some(Value::String(text)) = map.get(key) {
                                push_lower(&mut out, text);
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::String(text) => split_labels(&mut out, text),
        Value::Object(map) => {
            for key in map.keys() {
                push_lower(&mut out, key);
            }
        }
        _ => {}
    }
    out
}

/// Split a single string that may hold several labels: `"low,medium,high"`,
/// `"text+image"`, `"text/image"`, etc.
fn split_labels(out: &mut Vec<String>, raw: &str) {
    for part in raw.split(|c: char| {
        c == ',' || c == ';' || c == '|' || c == '/' || c == '+' || c.is_whitespace()
    }) {
        push_lower(out, part);
    }
}

fn value_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" | "supported" => Some(true),
            "false" | "no" | "0" | "off" | "unsupported" => Some(false),
            _ => None,
        },
        Value::Array(items) => Some(!items.is_empty()),
        _ => None,
    }
}

fn value_u32(value: &Value) -> Option<u32> {
    let number: u64 = match value {
        Value::Number(number) => match number.as_u64() {
            Some(n) => n,
            None => {
                let float = number.as_f64()?;
                if float.is_finite() && float > 0.0 {
                    float as u64
                } else {
                    return None;
                }
            }
        },
        Value::String(text) => parse_count(text)?,
        _ => return None,
    };
    if number == 0 {
        return None;
    }
    u32::try_from(number).ok()
}

/// Parse counts like `"128000"`, `"128k"`, `"1M"`.
fn parse_count(raw: &str) -> Option<u64> {
    let cleaned = raw
        .trim()
        .to_ascii_lowercase()
        .replace('_', "")
        .replace(',', "");
    if cleaned.is_empty() {
        return None;
    }
    let (digits, multiplier) = if let Some(rest) = cleaned.strip_suffix('k') {
        (rest, 1_000u64)
    } else if let Some(rest) = cleaned.strip_suffix('m') {
        (rest, 1_000_000u64)
    } else {
        (cleaned.as_str(), 1u64)
    };
    let value: f64 = digits.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * multiplier as f64).round() as u64)
}

// ---------------------------------------------------------------------------
// Known-model fallback
// ---------------------------------------------------------------------------

struct KnownModel {
    id: &'static str,
    name: &'static str,
    owned_by: &'static str,
    context_window: u32,
    max_output_tokens: u32,
    input_modalities: &'static [&'static str],
    supports_tools: bool,
}

/// Sensible defaults for common models whose `/models` entries omit metadata.
/// Provider-reported values always win; only missing fields are filled.
const KNOWN_MODELS: &[KnownModel] = &[
    KnownModel {
        id: "deepseek-chat",
        name: "DeepSeek Chat",
        owned_by: "deepseek",
        context_window: 128_000,
        max_output_tokens: 8_192,
        input_modalities: &["text"],
        supports_tools: true,
    },
    KnownModel {
        id: "deepseek-reasoner",
        name: "DeepSeek Reasoner",
        owned_by: "deepseek",
        context_window: 128_000,
        max_output_tokens: 8_192,
        input_modalities: &["text"],
        supports_tools: false,
    },
    KnownModel {
        id: "gpt-4o",
        name: "GPT-4o",
        owned_by: "openai",
        context_window: 128_000,
        max_output_tokens: 16_384,
        input_modalities: &["text", "image"],
        supports_tools: true,
    },
    KnownModel {
        id: "gpt-4o-mini",
        name: "GPT-4o mini",
        owned_by: "openai",
        context_window: 128_000,
        max_output_tokens: 16_384,
        input_modalities: &["text", "image"],
        supports_tools: true,
    },
];

fn known_model(id: &str) -> Option<&'static KnownModel> {
    let normalized = id.trim().to_ascii_lowercase();
    let tail = normalized.rsplit('/').next().unwrap_or("");
    KNOWN_MODELS
        .iter()
        .find(|model| model.id == normalized.as_str() || model.id == tail)
}

fn apply_known_model(entry: &mut ModelEntry) {
    let known = match known_model(&entry.id) {
        Some(known) => known,
        None => return,
    };
    if entry.name.trim().is_empty() || entry.name == entry.id {
        entry.name = known.name.to_string();
    }
    if entry.owned_by.trim().is_empty() {
        entry.owned_by = known.owned_by.to_string();
    }
    if entry.context_window.is_none() {
        entry.context_window = Some(known.context_window);
    }
    if entry.max_output_tokens.is_none() {
        entry.max_output_tokens = Some(known.max_output_tokens);
    }
    if entry.input_modalities.is_empty() {
        entry.input_modalities = known
            .input_modalities
            .iter()
            .map(|modality| (*modality).to_string())
            .collect();
    }
    if entry.supports_tools.is_none() {
        entry.supports_tools = Some(known.supports_tools);
    }
}

// ---------------------------------------------------------------------------
// Tests (offline; parsing only)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_urls_handle_versioned_and_root_bases() {
        assert_eq!(
            model_urls("https://api.deepseek.com/v1"),
            vec!["https://api.deepseek.com/v1/models"]
        );
        assert_eq!(
            model_urls("https://api.deepseek.com/v1/"),
            vec!["https://api.deepseek.com/v1/models"]
        );
        assert_eq!(
            model_urls("https://api.deepseek.com/v1/chat/completions"),
            vec!["https://api.deepseek.com/v1/models"]
        );
        assert_eq!(
            model_urls("https://api.deepseek.com"),
            vec![
                "https://api.deepseek.com/v1/models",
                "https://api.deepseek.com/models"
            ]
        );
        assert_eq!(
            model_urls("https://api.openai.com/v1/models"),
            vec!["https://api.openai.com/v1/models"]
        );
        assert_eq!(
            model_urls("https://openrouter.ai/api/v1"),
            vec!["https://openrouter.ai/api/v1/models"]
        );
        assert!(model_urls("   ").is_empty());
    }

    #[test]
    fn parses_metadata_and_applies_known_fallbacks() {
        let body = r#"{
            "object": "list",
            "data": [
                { "id": "deepseek-chat", "object": "model", "owned_by": "deepseek" },
                { "id": "deepseek/deepseek-reasoner" },
                {
                    "id": "acme/vision-pro",
                    "name": "Acme Vision Pro",
                    "owned_by": "acme",
                    "context_length": 200000,
                    "top_provider": {
                        "max_completion_tokens": 32000,
                        "context_length": 200000
                    },
                    "architecture": {
                        "input_modalities": ["text", "image"],
                        "output_modalities": ["text"],
                        "modality": "text+image->text"
                    },
                    "supported_effort_levels": ["low", "medium", "high"],
                    "supports_tools": true
                },
                {
                    "id": "acme/effort-nested",
                    "architecture": { "reasoning_efforts": ["low", "max"] },
                    "capabilities": { "function_calling": true }
                },
                {
                    "id": "acme/output-only",
                    "output_modalities": ["text"],
                    "max_input_tokens": "64k"
                }
            ]
        }"#;
        let entries = parse_models_json(body).expect("parse catalog");
        assert_eq!(entries.len(), 5);

        let chat = entries.iter().find(|m| m.id == "deepseek-chat").unwrap();
        assert_eq!(chat.name, "DeepSeek Chat");
        assert_eq!(chat.owned_by, "deepseek");
        assert_eq!(chat.context_window, Some(128_000));
        assert_eq!(chat.max_output_tokens, Some(8_192));
        assert_eq!(chat.input_modalities, vec!["text"]);
        assert_eq!(chat.supports_tools, Some(true));

        let reasoner = entries
            .iter()
            .find(|m| m.id == "deepseek/deepseek-reasoner")
            .unwrap();
        assert_eq!(reasoner.name, "DeepSeek Reasoner");
        assert_eq!(reasoner.owned_by, "deepseek");
        assert_eq!(reasoner.context_window, Some(128_000));
        assert_eq!(reasoner.supports_tools, Some(false));

        let vision = entries.iter().find(|m| m.id == "acme/vision-pro").unwrap();
        assert_eq!(vision.name, "Acme Vision Pro");
        assert_eq!(vision.owned_by, "acme");
        assert_eq!(vision.context_window, Some(200_000));
        assert_eq!(vision.max_output_tokens, Some(32_000));
        assert_eq!(vision.input_modalities, vec!["text", "image"]);
        assert_eq!(vision.reasoning_efforts, vec!["low", "medium", "high"]);
        assert_eq!(vision.supports_tools, Some(true));

        let nested = entries
            .iter()
            .find(|m| m.id == "acme/effort-nested")
            .unwrap();
        assert_eq!(nested.reasoning_efforts, vec!["low", "max"]);
        assert_eq!(nested.supports_tools, Some(true));

        let output_only = entries.iter().find(|m| m.id == "acme/output-only").unwrap();
        assert_eq!(output_only.max_input_tokens, Some(64_000));
        assert_eq!(output_only.input_modalities, vec!["text"]);
        assert_eq!(output_only.context_window, None);
    }

    #[test]
    fn rejects_payloads_without_a_model_list() {
        assert!(parse_models_json("not json").is_err());
        assert!(parse_models_json(r#"{"error": "nope"}"#).is_err());
        assert!(parse_models_json(r#"{"data": []}"#).is_ok());
        // Bare arrays and `models[]` wrappers are accepted; empty ids skipped.
        let bare = parse_models_json(r#"[{"id": "m1"}, {"id": ""}, {"name": "m2"}]"#).unwrap();
        assert_eq!(bare.len(), 2);
        assert_eq!(bare[0].id, "m1");
        let wrapped = parse_models_json(r#"{"models": [{"id": "m3", "name": "M3"}]}"#).unwrap();
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].name, "M3");
    }
}
