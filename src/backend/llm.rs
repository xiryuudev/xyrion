//! Minimal OpenAI-compatible Chat Completions client (blocking reqwest).
//!
//! No streaming: each call returns the full assistant message plus any tool
//! calls and token usage.

use crate::config::LlmProfile;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

const MAX_ERROR_BODY: usize = 900;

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
        Self {
            role: "user".into(),
            content: json!([
                { "type": "text", "text": text },
                { "type": "image_url", "image_url": { "url": image_data_url } }
            ]),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LlmResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub model: String,
    pub finish_reason: String,
}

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

/// Convert tool definitions (already OpenAI-shaped) into the request body.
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
    let tool_calls = parse_tool_calls(message.get("tool_calls"));
    let usage = body.get("usage").cloned().unwrap_or(Value::Null);
    let prompt_tokens = usage_u64(&usage, &["prompt_tokens", "input_tokens"]);
    let completion_tokens = usage_u64(&usage, &["completion_tokens", "output_tokens"]);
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
        tool_calls,
        prompt_tokens,
        completion_tokens,
        model,
        finish_reason,
    })
}

/// Call the Chat Completions endpoint once (blocking). `tools` must already be
/// OpenAI tool definitions (`{"type":"function","function":{...}}`).
pub fn chat_completion(
    profile: &LlmProfile,
    timeout_s: u64,
    messages: &[OutgoingMessage],
    tools: &[Value],
) -> Result<LlmResponse, String> {
    let api_key = profile.resolved_api_key();
    if api_key.trim().is_empty() {
        return Err(format!(
            "API key belum diatur untuk profil '{}'. Buka Settings → AI dan isi API key-nya.",
            profile.name
        ));
    }
    if profile.model.trim().is_empty() {
        return Err(format!(
            "Model belum diatur untuk profil '{}'. Buka Settings → AI dan isi model.",
            profile.name
        ));
    }
    let url = endpoint_url(&profile.base_url)?;
    let body = build_request_body(profile, messages, tools);
    let timeout = timeout_s.clamp(5, 600);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(20.min(timeout)))
        .user_agent(format!("xyrion/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("gagal membuat HTTP client: {e}"))?;

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .map_err(|e| {
            if e.is_timeout() {
                format!("Permintaan LLM timeout setelah {timeout} dtk ke {url}")
            } else if e.is_connect() {
                format!("Gagal terhubung ke {url}: {e}")
            } else {
                format!("Permintaan LLM gagal: {e}")
            }
        })?;

    let status = response.status();
    let bytes = response
        .bytes()
        .map_err(|e| format!("Gagal membaca respons LLM: {e}"))?;
    let text = String::from_utf8_lossy(&bytes).to_string();

    if !status.is_success() {
        // Prefer the structured error message when the provider returns JSON.
        let mut detail = String::new();
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(msg) = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
            {
                detail = msg.to_string();
            } else if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
                detail = msg.to_string();
            }
        }
        if detail.trim().is_empty() {
            detail = truncate_body(&text, MAX_ERROR_BODY);
        }
        let hint = match status.as_u16() {
            401 | 403 => " (periksa API key di Settings → AI)",
            404 => " (periksa Base URL dan nama model di Settings → AI)",
            429 => " (rate limit / kuota habis)",
            _ => "",
        };
        return Err(format!(
            "LLM HTTP {}: {}{}",
            status.as_u16(),
            truncate_body(&detail, MAX_ERROR_BODY),
            hint
        ));
    }

    let json: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "Respons LLM bukan JSON valid ({e}): {}",
            truncate_body(&text, MAX_ERROR_BODY)
        )
    })?;
    let mut parsed = parse_response(&json)?;
    if parsed.model.is_empty() {
        parsed.model = profile.model.clone();
    }
    Ok(parsed)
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
