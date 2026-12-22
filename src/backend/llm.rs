//! Minimal OpenAI-compatible Chat Completions client (blocking reqwest).
//!
//! Supports SSE streaming (with live reasoning deltas, incremental tool calls and
//! usage) plus the classic non-stream call. Streaming failures gracefully fall
//! back to the non-stream path so simple/mock providers keep working.

use crate::config::LlmProfile;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAX_ERROR_BODY: usize = 900;

/// Error marker returned when a streaming call was cancelled through `cancel`.
/// The worker treats this string specially and maps it to `TurnError::Cancelled`.
pub const CANCEL_MARKER: &str = "__cancelled__";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FunctionCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

fn default_tool_type() -> String {
    "function".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default = "default_tool_type")]
    pub kind: String,
    #[serde(default)]
    pub function: FunctionCall,
}

/// An image prepared by a tool (e.g. `baca_file`) to attach to the next
/// vision-model request. `data_url` is a ready-to-send `data:image/...;base64,`
/// URL; `label` explains what the image is (file name or scanned PDF page).
#[derive(Clone, Debug)]
pub struct VisionAttachment {
    pub data_url: String,
    pub label: String,
}

/// A message sent to the Chat Completions endpoint.
#[derive(Clone, Debug, Serialize)]
pub struct OutgoingMessage {
    pub role: String,
    pub content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl OutgoingMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Value::String(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Value::String(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn assistant(text: impl Into<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        let text = text.into();
        let content = if text.is_empty() && tool_calls.is_some() {
            Value::Null
        } else {
            Value::String(text)
        };
        Self {
            role: "assistant".into(),
            content,
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }

    pub fn tool(tool_call_id: &str, name: &str, content: &str) -> Self {
        Self {
            role: "tool".into(),
            content: Value::String(content.to_string()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.to_string()),
            name: Some(name.to_string()),
        }
    }

    /// User message with text + an image data URL (vision models).
    pub fn user_with_image(text: &str, image_data_url: &str) -> Self {
        Self::user_with_images(text, &[image_data_url.to_string()])
    }

    /// User message with text + zero or more image data URLs (vision models).
    /// The text part comes first so the model knows what the images are and in
    /// which order (e.g. attachments from `baca_file`: image files or scanned
    /// PDF pages).
    pub fn user_with_images(text: &str, image_data_urls: &[String]) -> Self {
        let mut parts = vec![json!({ "type": "text", "text": text })];
        for url in image_data_urls {
            parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
        Self {
            role: "user".into(),
            content: Value::Array(parts),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LlmResponse {
    pub content: String,
    /// Reasoning / thinking text (from `reasoning_content` / `reasoning`).
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Reasoning tokens reported by the provider (0 when thinking is off).
    /// Used only for diagnostics/logging; never displayed as thinking.
    pub reasoning_tokens: u64,
    pub model: String,
    pub finish_reason: String,
}

/// Alias used by the streaming entry point.
pub type ChatResponse = LlmResponse;

fn truncate_body(body: &str, max: usize) -> String {
    let s = body.trim();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Build the chat-completions URL from a base URL (handles trailing slashes and
/// base URLs that already include `/chat/completions`).
pub fn endpoint_url(base_url: &str) -> Result<String, String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(
            "Base URL profil LLM kosong. Buka Settings → AI dan isi Base URL (mis. https://api.deepseek.com/v1)."
                .into(),
        );
    }
    if base.ends_with("/chat/completions") {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}/chat/completions"))
    }
}

/// Configured reasoning effort, or `None` when unset / `"auto"`.
///
/// `"none"` and its aliases (`"off"`, `"disabled"`) are not sent as
/// `reasoning_effort`; see [`thinking_disabled`] and [`build_request_body`].
fn reasoning_effort_value(profile: &LlmProfile) -> Option<&str> {
    let effort = profile.reasoning_effort.trim();
    if effort.is_empty() || effort.eq_ignore_ascii_case("auto") {
        None
    } else {
        Some(effort)
    }
}

/// Whether the configured effort asks to turn thinking off.
///
/// Some OpenAI-compatible gateways (e.g. openkodo for DeepSeek models)
/// advertise `"none"` in `/models` but ignore `reasoning_effort: "none"` and
/// still return `reasoning_content` / reasoning tokens. They honor
/// `enable_thinking: false` instead (verified for both blocking and SSE
/// streaming requests, including tool calls).
pub fn reasoning_is_off(effort: &str) -> bool {
    matches!(
        effort.to_ascii_lowercase().as_str(),
        "none" | "off" | "disabled"
    )
}

fn thinking_disabled(effort: &str) -> bool {
    reasoning_is_off(effort)
}

/// Build the (blocking) Chat Completions request body. Tools are included only
/// when the profile supports them. Reasoning mapping:
/// - unset / `"auto"` → neither `reasoning_effort` nor `enable_thinking`;
/// - `"none"` / `"off"` / `"disabled"` → `enable_thinking: false` and no
///   `reasoning_effort` (avoids sending a conflicting effort hint);
/// - any other explicit effort (`"low"`, `"medium"`, `"high"`, `"max"`, …) →
///   `reasoning_effort` only; `enable_thinking` is not sent.
pub fn build_request_body(
    profile: &LlmProfile,
    messages: &[OutgoingMessage],
    tools: &[Value],
) -> Value {
    let mut body = json!({
        "model": profile.model,
        "messages": messages,
        "temperature": profile.temperature,
        "max_tokens": profile.max_tokens,
        "stream": false,
    });
    if profile.supports_tools && !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
        body["tool_choice"] = json!("auto");
    }
    if let Some(effort) = reasoning_effort_value(profile) {
        if thinking_disabled(effort) {
            body["enable_thinking"] = json!(false);
        } else {
            body["reasoning_effort"] = json!(effort);
        }
    }
    body
}

/// Request body for an SSE streaming call. `include_stream_options` adds
/// `stream_options.include_usage` (retried without it when a provider rejects
/// the field). Reasoning fields follow the same mapping as
/// [`build_request_body`] (so `"none"` streams with `enable_thinking: false`).
pub fn build_stream_request_body(
    profile: &LlmProfile,
    messages: &[OutgoingMessage],
    tools: &[Value],
    include_stream_options: bool,
) -> Value {
    let mut body = build_request_body(profile, messages, tools);
    body["stream"] = json!(true);
    if include_stream_options {
        body["stream_options"] = json!({ "include_usage": true });
    }
    body
}

fn parse_content(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(s) => out.push_str(s),
                    Value::Object(obj) => {
                        if let Some(text) = obj.get("text").and_then(|t| t.as_str()) {
                            out.push_str(text);
                        } else if let Some(content) = obj.get("content").and_then(|t| t.as_str()) {
                            out.push_str(content);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        Some(other) => other.to_string(),
    }
}

/// Extract reasoning text from a message/delta object (`reasoning_content` or
/// `reasoning`; some providers use `thinking`).
fn reasoning_from_message(message: &Value) -> String {
    for key in ["reasoning_content", "reasoning", "thinking"] {
        if let Some(v) = message.get(key) {
            let text = parse_content(Some(v));
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

fn parse_tool_calls(value: Option<&Value>) -> Vec<ToolCall> {
    let mut out = Vec::new();
    let Some(Value::Array(items)) = value else {
        return out;
    };
    for (i, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let function = obj.get("function").cloned().unwrap_or(Value::Null);
        let name = function
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let arguments = match function.get("arguments") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("call_{}_{}", i, uuid::Uuid::new_v4().simple()));
        let kind = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("function")
            .to_string();
        if name.is_empty() {
            continue;
        }
        out.push(ToolCall {
            id,
            kind,
            function: FunctionCall { name, arguments },
        });
    }
    out
}

fn usage_u64(usage: &Value, keys: &[&str]) -> u64 {
    for k in keys {
        if let Some(v) = usage.get(*k) {
            if let Some(n) = v.as_u64() {
                return n;
            }
            if let Some(n) = v.as_i64() {
                if n > 0 {
                    return n as u64;
                }
            }
        }
    }
    0
}

/// Parse a raw Chat Completions response body.
pub fn parse_response(body: &Value) -> Result<LlmResponse, String> {
    let choices = body
        .get("choices")
        .and_then(|c| c.as_array())
        .ok_or_else(|| {
            let err = body
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("");
            if !err.is_empty() {
                format!(
                    "Respons LLM tidak berisi choices: {}",
                    truncate_body(err, 300)
                )
            } else {
                format!(
                    "Respons LLM tidak berisi choices: {}",
                    truncate_body(&body.to_string(), 300)
                )
            }
        })?;
    let Some(first) = choices.first() else {
        return Err("Respons LLM tidak berisi choices (array kosong).".into());
    };
    let message = first.get("message").cloned().unwrap_or(Value::Null);
    let content = parse_content(message.get("content"));
    let reasoning = reasoning_from_message(&message);
    let tool_calls = parse_tool_calls(message.get("tool_calls"));
    let usage = body.get("usage").cloned().unwrap_or(Value::Null);
    let prompt_tokens = usage_u64(&usage, &["prompt_tokens", "input_tokens"]);
    let completion_tokens = usage_u64(&usage, &["completion_tokens", "output_tokens"]);
    let reasoning_tokens = usage_u64(&usage, &["reasoning_tokens"]).max(
        usage
            .get("completion_tokens_details")
            .map(|d| usage_u64(d, &["reasoning_tokens"]))
            .unwrap_or(0),
    );
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let finish_reason = first
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(LlmResponse {
        content,
        reasoning,
        tool_calls,
        prompt_tokens,
        completion_tokens,
        reasoning_tokens,
        model,
        finish_reason,
    })
}

fn build_client(timeout_s: u64) -> Result<reqwest::blocking::Client, String> {
    let timeout = crate::config::clamp_request_timeout_s(timeout_s);
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(20.min(timeout)))
        .user_agent(format!("xyrion/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("gagal membuat HTTP client: {e}"))
}

fn request_error(url: &str, timeout_s: u64, e: &reqwest::Error) -> String {
    if e.is_timeout() {
        format!("Permintaan LLM timeout setelah {timeout_s} dtk ke {url}")
    } else if e.is_connect() {
        format!("Gagal terhubung ke {url}: {e}")
    } else {
        format!("Permintaan LLM gagal: {e}")
    }
}

/// Extract a human-readable error detail from a non-2xx body.
fn error_detail_from_body(text: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return msg.to_string();
        }
        if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
    }
    truncate_body(text, MAX_ERROR_BODY)
}

fn http_error_message(status: reqwest::StatusCode, text: &str) -> String {
    let detail = error_detail_from_body(text);
    let hint = match status.as_u16() {
        401 | 403 => " (periksa API key di Settings → AI)",
        404 => " (periksa Base URL dan nama model di Settings → AI)",
        429 => " (rate limit / kuota habis)",
        _ => "",
    };
    format!(
        "LLM HTTP {}: {}{}",
        status.as_u16(),
        truncate_body(&detail, MAX_ERROR_BODY),
        hint
    )
}

fn finalize_response(mut parsed: LlmResponse, profile: &LlmProfile) -> LlmResponse {
    if parsed.model.trim().is_empty() {
        parsed.model = profile.model.clone();
    }
    parsed
}

fn missing_key_error(profile: &LlmProfile) -> Option<String> {
    if profile.resolved_api_key().trim().is_empty() {
        return Some(format!(
            "API key belum diatur untuk profil '{}'. Buka Settings → AI dan isi API key-nya.",
            profile.name
        ));
    }
    if profile.model.trim().is_empty() {
        return Some(format!(
            "Model belum diatur untuk profil '{}'. Buka Settings → AI dan isi model.",
            profile.name
        ));
    }
    None
}

/// Call the Chat Completions endpoint once (blocking). `tools` must already be
/// OpenAI tool definitions (`{"type":"function","function":{...}}`).
pub fn chat_completion(
    profile: &LlmProfile,
    timeout_s: u64,
    messages: &[OutgoingMessage],
    tools: &[Value],
) -> Result<LlmResponse, String> {
    if let Some(err) = missing_key_error(profile) {
        return Err(err);
    }
    let api_key = profile.resolved_api_key();
    let url = endpoint_url(&profile.base_url)?;
    let body = build_request_body(profile, messages, tools);
    let timeout = crate::config::clamp_request_timeout_s(timeout_s);
    let client = build_client(timeout_s)?;

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .map_err(|e| request_error(&url, timeout, &e))?;

    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|e| format!("Gagal membaca respons LLM: {e}"))?;
    let text = String::from_utf8_lossy(&bytes).to_string();

    if !status.is_success() {
        return Err(http_error_message(status, &text));
    }

    let json: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "Respons LLM bukan JSON valid ({e}): {}",
            truncate_body(&text, MAX_ERROR_BODY)
        )
    })?;
    let parsed = parse_response(&json)?;
    Ok(finalize_response(parsed, profile))
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

fn apply_usage(
    usage: &Value,
    prompt_tokens: &mut u64,
    completion_tokens: &mut u64,
    reasoning_tokens: &mut u64,
) {
    let p = usage_u64(usage, &["prompt_tokens", "input_tokens"]);
    let c = usage_u64(usage, &["completion_tokens", "output_tokens"]);
    let r = usage_u64(usage, &["reasoning_tokens"]).max(
        usage
            .get("completion_tokens_details")
            .map(|d| usage_u64(d, &["reasoning_tokens"]))
            .unwrap_or(0),
    );
    if p > 0 {
        *prompt_tokens = p;
    }
    if c > 0 {
        *completion_tokens = c;
    }
    if r > 0 {
        *reasoning_tokens = r;
    }
}

/// Parse an SSE stream (or a plain body containing `data:` lines). Reasoning
/// chunks are forwarded to `on_reasoning` immediately. Returns
/// `CANCEL_MARKER` when `cancel` is set.
fn parse_sse_stream<R: Read>(
    reader: R,
    cancel: &AtomicBool,
    on_reasoning: &mut dyn FnMut(&str),
) -> Result<LlmResponse, String> {
    let mut lines = BufReader::new(reader).lines();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut reasoning_tokens = 0u64;
    let mut model = String::new();
    let mut finish_reason = String::new();
    let mut saw_choice = false;

    while let Some(line) = lines.next() {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCEL_MARKER.into());
        }
        let line = line.map_err(|e| format!("Gagal membaca stream LLM: {e}"))?;
        let line = line.trim();
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let data = if let Some(rest) = line.strip_prefix("data:") {
            rest.trim()
        } else if line.starts_with('{') {
            // Tolerate servers that send raw JSON lines without the SSE prefix.
            line
        } else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            break;
        }
        let chunk: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            // Ignore keep-alives / non-JSON comment lines.
            Err(_) => continue,
        };
        if let Some(err) = chunk.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("");
            if !msg.is_empty() {
                return Err(format!("Streaming LLM error: {}", truncate_body(msg, 300)));
            }
        }
        if let Some(usage) = chunk.get("usage") {
            if usage.is_object() {
                apply_usage(
                    usage,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                    &mut reasoning_tokens,
                );
            }
        }
        if model.is_empty() {
            if let Some(m) = chunk.get("model").and_then(|v| v.as_str()) {
                model = m.to_string();
            }
        }
        let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) else {
            continue;
        };
        for choice in choices {
            let delta = choice
                .get("delta")
                .filter(|v| v.is_object())
                .or_else(|| choice.get("message"))
                .unwrap_or(&Value::Null);
            let text = parse_content(delta.get("content"));
            if !text.is_empty() {
                content.push_str(&text);
                saw_choice = true;
            }
            let think = reasoning_from_message(delta);
            if !think.is_empty() {
                reasoning.push_str(&think);
                on_reasoning(&think);
                saw_choice = true;
            }
            if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for (pos, tc) in calls.iter().enumerate() {
                    let idx = tc
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .map(|v| v as usize)
                        .unwrap_or(pos);
                    let entry = tool_calls.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                        if !id.is_empty() {
                            entry.id = id.to_string();
                        }
                    }
                    if let Some(kind) = tc.get("type").and_then(|v| v.as_str()) {
                        if !kind.is_empty() {
                            entry.kind = kind.to_string();
                        }
                    }
                    if let Some(func) = tc.get("function") {
                        if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                            if !name.is_empty() && entry.name != name {
                                entry.name.push_str(name);
                            }
                        }
                        match func.get("arguments") {
                            Some(Value::String(s)) => entry.arguments.push_str(s),
                            Some(Value::Null) | None => {}
                            Some(other) => entry.arguments.push_str(&other.to_string()),
                        }
                    }
                    saw_choice = true;
                }
            }
            if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                if !fr.is_empty() {
                    finish_reason = fr.to_string();
                }
            }
        }
    }
    if !saw_choice
        && content.is_empty()
        && reasoning.is_empty()
        && tool_calls.is_empty()
        && finish_reason.is_empty()
    {
        return Err("Streaming LLM selesai tanpa konten.".into());
    }
    let calls: Vec<ToolCall> = tool_calls
        .into_values()
        .filter_map(|p| {
            let name = p.name.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let id = if p.id.trim().is_empty() {
                format!("call_{}", uuid::Uuid::new_v4().simple())
            } else {
                p.id
            };
            Some(ToolCall {
                id,
                kind: if p.kind.is_empty() {
                    "function".into()
                } else {
                    p.kind
                },
                function: FunctionCall {
                    name,
                    arguments: p.arguments,
                },
            })
        })
        .collect();
    Ok(LlmResponse {
        content,
        reasoning,
        tool_calls: calls,
        prompt_tokens,
        completion_tokens,
        reasoning_tokens,
        model,
        finish_reason,
    })
}

fn stream_options_rejected(status: u16, text: &str) -> bool {
    if !matches!(status, 400 | 404 | 422) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("stream_options")
        || lower.contains("include_usage")
        || lower.contains("stream options")
}

/// Stream a Chat Completions call over SSE (with live reasoning deltas,
/// incremental tool calls and usage). Retries without `stream_options` when the
/// provider rejects it, then falls back to the non-streaming endpoint. Returns
/// `CANCEL_MARKER` when cancelled.
pub fn chat_stream(
    profile: &LlmProfile,
    messages: &[OutgoingMessage],
    tools: &[Value],
    timeout_s: u64,
    cancel: &AtomicBool,
    on_reasoning: &mut dyn FnMut(&str),
) -> Result<ChatResponse, String> {
    if let Some(err) = missing_key_error(profile) {
        return Err(err);
    }
    let api_key = profile.resolved_api_key();
    let url = endpoint_url(&profile.base_url)?;
    let timeout = crate::config::clamp_request_timeout_s(timeout_s);
    let client = build_client(timeout_s)?;
    let mut stream_error: Option<String> = None;

    'stream: for include_options in [true, false] {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCEL_MARKER.into());
        }
        let body = build_stream_request_body(profile, messages, tools, include_options);
        let response = match client
            .post(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .json(&body)
            .send()
        {
            Ok(r) => r,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(CANCEL_MARKER.into());
                }
                stream_error = Some(request_error(&url, timeout, &e));
                break 'stream;
            }
        };
        let status = response.status();
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            if cancel.load(Ordering::SeqCst) {
                return Err(CANCEL_MARKER.into());
            }
            let msg = http_error_message(status, &text);
            if include_options && stream_options_rejected(status.as_u16(), &text) {
                stream_error = Some(msg);
                continue 'stream;
            }
            stream_error = Some(msg);
            break 'stream;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("text/event-stream") {
            match parse_sse_stream(response, cancel, on_reasoning) {
                Ok(parsed) => return Ok(finalize_response(parsed, profile)),
                Err(e) if e == CANCEL_MARKER => return Err(CANCEL_MARKER.into()),
                Err(e) => {
                    stream_error = Some(e);
                    break 'stream;
                }
            }
        }
        // Providers (and the test mock server) may ignore `stream:true` and
        // return a regular JSON response instead.
        let text = match response.text() {
            Ok(t) => t,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(CANCEL_MARKER.into());
                }
                stream_error = Some(format!("Gagal membaca respons LLM: {e}"));
                break 'stream;
            }
        };
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCEL_MARKER.into());
        }
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            match serde_json::from_str::<Value>(&text) {
                Ok(json) => match parse_response(&json) {
                    Ok(mut parsed) => {
                        if parsed.model.trim().is_empty() {
                            parsed.model = profile.model.clone();
                        }
                        if !parsed.reasoning.is_empty() {
                            on_reasoning(&parsed.reasoning);
                        }
                        return Ok(parsed);
                    }
                    Err(e) => {
                        stream_error = Some(e);
                        break 'stream;
                    }
                },
                Err(e) => {
                    stream_error = Some(format!(
                        "Respons LLM bukan JSON valid ({e}): {}",
                        truncate_body(&text, MAX_ERROR_BODY)
                    ));
                    break 'stream;
                }
            }
        }
        if text.contains("data:") {
            match parse_sse_stream(text.as_bytes(), cancel, on_reasoning) {
                Ok(parsed) => return Ok(finalize_response(parsed, profile)),
                Err(e) if e == CANCEL_MARKER => return Err(CANCEL_MARKER.into()),
                Err(e) => {
                    stream_error = Some(e);
                    break 'stream;
                }
            }
        }
        stream_error = Some(format!(
            "Respons LLM tidak dikenali: {}",
            truncate_body(&text, MAX_ERROR_BODY)
        ));
        break 'stream;
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(CANCEL_MARKER.into());
    }
    // Fallback: classic non-streaming request.
    match chat_completion(profile, timeout_s, messages, tools) {
        Ok(resp) => {
            if !resp.reasoning.is_empty() {
                on_reasoning(&resp.reasoning);
            }
            Ok(resp)
        }
        Err(e) => {
            if cancel.load(Ordering::SeqCst) {
                return Err(CANCEL_MARKER.into());
            }
            if (e.starts_with("Gagal terhubung") || e.starts_with("Permintaan LLM timeout"))
                && stream_error.is_some()
            {
                if let Some(se) = stream_error {
                    return Err(se);
                }
            }
            Err(e)
        }
    }
}

/// Extract a JSON array of fact strings from an LLM reply (tolerates code
/// fences / prose around the array).
pub fn parse_fact_array(content: &str) -> Vec<String> {
    let s = content.trim();
    let mut candidates: Vec<&str> = Vec::new();
    if let (Some(a), Some(b)) = (s.find('['), s.rfind(']')) {
        if b > a {
            candidates.push(&s[a..=b]);
        }
    }
    // Also try fenced blocks.
    let mut rest = s;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let after = after.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let after = after.trim_start_matches('\n');
        if let Some(end) = after.find("```") {
            let block = after[..end].trim();
            candidates.push(block);
            rest = &after[end + 3..];
        } else {
            break;
        }
    }
    for cand in candidates {
        if let Ok(v) = serde_json::from_str::<Value>(cand) {
            if let Some(arr) = v.as_array() {
                let facts: Vec<String> = arr
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(s) => Some(s.trim().to_string()),
                        Value::Object(obj) => obj
                            .get("fact")
                            .or_else(|| obj.get("content"))
                            .or_else(|| obj.get("text"))
                            .and_then(|x| x.as_str())
                            .map(|s| s.trim().to_string()),
                        _ => None,
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                if !facts.is_empty() {
                    return facts;
                }
            }
        }
    }
    Vec::new()
}
