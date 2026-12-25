//! Gemini Live `BidiGenerateContent` session: one blocking WebSocket client.
//!
//! The conversation runs over a single WebSocket: the client streams 16 kHz
//! mono PCM in, the server streams 24 kHz mono PCM back plus transcriptions and
//! tool calls. Everything here is synchronous (`tungstenite` 0.27, no tokio),
//! mirroring [`crate::stt_live`]: the socket gets a short read timeout and the
//! caller drives the session with [`LiveSession::poll`], which returns
//! `Ok(None)` when the socket would block.
//!
//! Protocol (verified against the public discovery document plus the v0.15
//! probe notes in `plan-v0.15.md`):
//! * `wss://…/v1beta.GenerativeService.BidiGenerateContent?key=…`
//! * the first frame must be `{"setup":{…}}` (the server closes 1007 when it is
//!   sent again), answered by `{"setupComplete":{}}`
//! * text turns: `clientContent`; audio: `realtimeInput.audio`; end-of-speech:
//!   `realtimeInput.audioStreamEnd`
//! * tool calls arrive as `toolCall.functionCalls[]` and are answered with
//!   `toolResponse.functionResponses[]`
//! * `sessionResumptionUpdate.newHandle` is kept for [`LiveSession::resume`];
//!   `goAway.timeLeft` warns about an imminent disconnect
//!
//! Field-placement notes (they matter: a wrong shape closes the socket 1007):
//! * `language_code` lives inside `generation_config.speech_config`. Google's
//!   own error hints and the v0.15 probe show it is rejected under
//!   `generation_config` directly.
//! * `context_window_compression` lives at the **setup** level, not inside
//!   `generation_config` — that is where the API schema puts it. Sending it
//!   under `generation_config` fails with "unknown field".
//! * `thinking_level` is passed through verbatim (`"minimal"` is the spelling
//!   verified against the live API).
//! * Outgoing frames use snake_case for the setup message and camelCase for the
//!   streaming messages; protobuf JSON parsers accept both spellings, and the
//!   reader below is tolerant of both on the way in.
//!
//! Security: the API key is only ever written into the request URL. It is
//! redacted from every error string, and neither [`LiveSession`] nor
//! [`LiveSessionConfig`] ever prints it through `Debug`.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::stream::{MaybeTlsStream, NoDelay};
use tungstenite::{connect, Message, WebSocket};

use super::{INPUT_CHUNK_SAMPLES, INPUT_SAMPLE_RATE, LIVE_ENDPOINT};

/// Fallback model id when [`LiveSessionConfig::model`] is empty.
const DEFAULT_MODEL: &str = "gemini-4-live";
/// Silence window before the server commits end-of-speech (ms).
const SILENCE_DURATION_MS: u64 = 800;
/// Length of one silence keepalive chunk (ms).
const SILENCE_CHUNK_MS: u64 = 100;
/// Socket read timeout while polling; also the setup poll cadence.
const POLL_TIMEOUT: Duration = Duration::from_millis(25);
/// Upper bound on frames consumed by one [`LiveSession::poll`] call, so a run of
/// empty keepalive frames cannot stall the caller.
const MAX_FRAMES_PER_POLL: usize = 64;
/// Header value the Live endpoint accepts; mirrors `stt_live`.
const USER_AGENT: &str = "Mozilla/5.0 (Xyrion)";
/// Top-level server fields that are routine bookkeeping, never `Other` events.
const IGNORED_TOP_LEVEL: &[&str] = &[
    "voiceActivity",
    "voice_activity",
    "usageMetadata",
    "usage_metadata",
];

/// The exact socket type `tungstenite::connect` returns.
type Socket = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Configuration for one Live session.
///
/// [`LiveSessionConfig`] is deliberately not `Debug`-derived: a derive would
/// print `api_key` in every log line that formats the config.
#[derive(Clone)]
pub struct LiveSessionConfig {
    /// Google AI Studio API key (ignored when `ws_url` is set).
    pub api_key: String,
    /// Model id without the `models/` prefix, e.g. `gemini-4-live`.
    pub model: String,
    /// Prebuilt voice name, e.g. `id-id-assistant-1`.
    pub voice: String,
    /// BCP-47 locale ("" = model default). Goes inside `speech_config`.
    pub language_code: String,
    /// "" (model default) or `minimal`; upper-cased for the enum.
    pub thinking_level: String,
    /// Voice-first system instruction ("" = omit).
    pub system_instruction: String,
    /// Sanitised `function_declarations` entries (see `live::tools`).
    pub tools: Vec<Value>,
    /// Context window compression target in tokens (0 = disable compression).
    pub context_tokens: u32,
    /// Conversation turns the caller wants to seed (used by the engine).
    pub history_turns: usize,
    /// Full URL override for mock servers (used verbatim, key included).
    pub ws_url: Option<String>,
    /// Bound on the setup handshake.
    pub setup_timeout: Duration,
}

impl Default for LiveSessionConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: DEFAULT_MODEL.to_string(),
            voice: "id-id-assistant-1".to_string(),
            language_code: String::new(),
            thinking_level: String::new(),
            system_instruction: String::new(),
            tools: Vec::new(),
            context_tokens: 24_000,
            history_turns: 12,
            ws_url: None,
            setup_timeout: Duration::from_secs(10),
        }
    }
}

impl std::fmt::Debug for LiveSessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSessionConfig")
            .field(
                "api_key",
                if self.api_key.trim().is_empty() {
                    &"<empty>"
                } else {
                    &"<redacted>"
                },
            )
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("language_code", &self.language_code)
            .field("thinking_level", &self.thinking_level)
            .field("tools", &self.tools.len())
            .field("context_tokens", &self.context_tokens)
            .field("history_turns", &self.history_turns)
            .field("ws_url", &self.ws_url)
            .field("setup_timeout", &self.setup_timeout)
            .finish()
    }
}

/// One decoded server event.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveMessage {
    /// The server accepted the setup message.
    SetupComplete,
    /// Assistant text from `serverContent.outputTranscription.text`.
    AssistantText(String),
    /// User text from `serverContent.inputTranscription.text`.
    UserText(String),
    /// Decoded 24 kHz mono f32 PCM from `serverContent.modelTurn.parts[].inlineData`
    /// (`mimeType` starting with `audio/pcm`).
    Audio(Vec<f32>),
    /// The model called tools.
    ToolCalls(Vec<LiveToolCall>),
    /// The server cancelled pending tool calls (barge-in); the listed ids must
    /// not be answered any more.
    ToolCallCancelled(Vec<String>),
    /// The user interrupted the model; the caller must stop playback.
    Interrupted,
    /// The model finished generating this turn.
    TurnComplete,
    /// The server is about to disconnect; milliseconds left.
    GoAway { time_left_ms: u64 },
    /// A new resumption handle to persist in memory.
    ResumptionHandle(String),
    /// Generation finished (audio may still be playing client-side).
    GenerationComplete,
    /// Anything else / unknown; the caller may log it.
    Other(String),
}

/// One tool invocation requested by the model.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveToolCall {
    /// Server-side call id, echoed in [`LiveToolResponse::id`] (may be empty).
    pub id: String,
    /// Declared function name.
    pub name: String,
    /// Arguments as sent by the model (`{}` when absent).
    pub args: Value,
}

/// One tool result sent back to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveToolResponse {
    /// Call id from [`LiveToolCall::id`].
    pub id: String,
    /// Function name from [`LiveToolCall::name`].
    pub name: String,
    /// JSON string result value (`response.result`).
    pub result: String,
    /// Optional inline images: `(mime, raw bytes)` -> base64 `inlineData` parts.
    pub images: Vec<(String, Vec<u8>)>,
    /// `INTERRUPT` / `WHEN_IDLE` / `SILENT` for NON_BLOCKING tool calls.
    pub scheduling: Option<String>,
}

/// A live BidiGenerateContent session (blocking socket, one session per turn
/// chain).
pub struct LiveSession {
    ws: Socket,
    config: LiveSessionConfig,
    handle: Option<String>,
    connected_at: Instant,
    /// Samples buffered from a partial 100 ms chunk.
    pending_audio: Vec<f32>,
    /// Events decoded from a frame that carried several of them.
    pending: VecDeque<LiveMessage>,
}

impl LiveSession {
    /// Blocking connect + send setup + wait for `setupComplete` (bounded by
    /// [`LiveSessionConfig::setup_timeout`]).
    ///
    /// The confirming [`LiveMessage::SetupComplete`] stays queued, so the first
    /// [`LiveSession::poll`] may return it.
    pub fn connect(cfg: LiveSessionConfig) -> Result<Self, String> {
        Self::open(cfg, None)
    }

    /// Reconnect reusing the conversation: pass the last resumption handle.
    pub fn resume(cfg: LiveSessionConfig, handle: &str) -> Result<Self, String> {
        let handle = handle.trim();
        if handle.is_empty() {
            return Err("Live resume needs a session handle".to_string());
        }
        Self::open(cfg, Some(handle))
    }

    /// Last resumption handle seen (`None` if the server never sent one).
    pub fn handle(&self) -> Option<&str> {
        self.handle.as_deref()
    }

    /// Send a text turn.
    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        let payload = json!({
            "clientContent": {
                "turns": [{"role": "user", "parts": [{"text": text}]}],
                "turnComplete": true,
            }
        });
        self.send_json(&payload)
    }

    /// Send a text turn with an image part first (image, then text).
    ///
    /// Shape probed against the real API: a single user turn whose parts are
    /// `[inlineData, text]` with `turnComplete: true` — the model sees the
    /// image as context for the text. Used for the automatic turn-start
    /// screenshot on typed Live turns.
    pub fn send_text_with_image(
        &mut self,
        text: &str,
        mime_type: &str,
        image_data: &[u8],
    ) -> Result<(), String> {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(image_data);
        let payload = json!({
            "clientContent": {
                "turns": [{"role": "user", "parts": [
                    {"inlineData": {"mimeType": mime_type, "data": encoded}},
                    {"text": text},
                ]}],
                "turnComplete": true,
            }
        });
        self.send_json(&payload)
    }

    /// Send an image as an incremental (non-completing) user turn.
    ///
    /// `turnComplete: false` keeps the turn open so audio streamed afterwards
    /// (or already streaming) belongs to the same turn; probed against the
    /// real API, the model answers questions about the image over voice.
    /// Used for the automatic turn-start screenshot on voice Live turns.
    /// `caption`, when present, rides as a text part after the image in the
    /// same incremental turn — voice turns attach the screen-context text
    /// (logical/physical dimensions, window, cursor) this way, since the
    /// image alone tells the model nothing about the coordinate space.
    pub fn send_image_turn(
        &mut self,
        mime_type: &str,
        image_data: &[u8],
        caption: Option<&str>,
    ) -> Result<(), String> {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(image_data);
        let mut parts = vec![json!({"inlineData": {"mimeType": mime_type, "data": encoded}})];
        if let Some(caption) = caption {
            parts.push(json!({"text": caption}));
        }
        let payload = json!({
            "clientContent": {
                "turns": [{"role": "user", "parts": parts}],
                "turnComplete": false,
            }
        });
        self.send_json(&payload)
    }

    /// Send history/seed turns: role must be `"user"` or `"model"`.
    ///
    /// The caller sends this message once, before the first live turn.
    pub fn send_history(&mut self, turns: &[(String, String)]) -> Result<(), String> {
        if turns.is_empty() {
            return Err("Live history needs at least one turn".to_string());
        }
        let mut payload_turns = Vec::with_capacity(turns.len());
        for (role, text) in turns {
            let role = role.trim();
            if role != "user" && role != "model" {
                return Err(format!(
                    "Live history role must be 'user' or 'model', got {role:?}"
                ));
            }
            payload_turns.push(json!({"role": role, "parts": [{"text": text}]}));
        }
        let payload = json!({
            "clientContent": {"turns": payload_turns, "turnComplete": true}
        });
        self.send_json(&payload)
    }

    /// Send one 100 ms chunk of 16 kHz mono f32 microphone audio.
    ///
    /// Longer buffers are split into [`INPUT_CHUNK_SAMPLES`] frames; a partial
    /// remainder is kept and flushed by [`LiveSession::send_audio_end`].
    pub fn send_audio(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        self.pending_audio.extend_from_slice(samples);
        while self.pending_audio.len() >= INPUT_CHUNK_SAMPLES {
            let chunk: Vec<f32> = self.pending_audio.drain(..INPUT_CHUNK_SAMPLES).collect();
            self.send_pcm_chunk(&chunk)?;
        }
        Ok(())
    }

    /// Send the end-of-utterance marker (after flushing the remainder).
    pub fn send_audio_end(&mut self) -> Result<(), String> {
        if !self.pending_audio.is_empty() {
            let chunk = std::mem::take(&mut self.pending_audio);
            self.send_pcm_chunk(&chunk)?;
        }
        self.send_json(&json!({"realtimeInput": {"audioStreamEnd": true}}))
    }

    /// Send silence (keepalive while a tool or user prompt is pending).
    ///
    /// One 100 ms chunk of 1600 zero samples per started 100 ms.
    pub fn send_silence(&mut self, ms: u64) -> Result<(), String> {
        if ms == 0 {
            return Ok(());
        }
        let chunks = ((ms + SILENCE_CHUNK_MS / 2) / SILENCE_CHUNK_MS).max(1);
        let silence = vec![0.0f32; INPUT_CHUNK_SAMPLES];
        for _ in 0..chunks {
            self.send_audio(&silence)?;
        }
        Ok(())
    }

    /// Send tool results back. `parts` are optional inline images (mime,
    /// base64 data).
    pub fn send_tool_response(&mut self, responses: &[LiveToolResponse]) -> Result<(), String> {
        if responses.is_empty() {
            return Ok(());
        }
        let function_responses: Vec<Value> = responses
            .iter()
            .map(|response| {
                let mut item = Map::new();
                item.insert("id".to_string(), Value::String(response.id.clone()));
                item.insert("name".to_string(), Value::String(response.name.clone()));
                item.insert("response".to_string(), json!({"result": response.result}));
                if !response.images.is_empty() {
                    let parts: Vec<Value> = response
                        .images
                        .iter()
                        .map(|(mime, bytes)| {
                            json!({
                                "inlineData": {
                                    "mimeType": mime,
                                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                                }
                            })
                        })
                        .collect();
                    item.insert("parts".to_string(), Value::Array(parts));
                }
                if let Some(scheduling) = response
                    .scheduling
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    item.insert(
                        "scheduling".to_string(),
                        Value::String(scheduling.to_string()),
                    );
                }
                Value::Object(item)
            })
            .collect();
        self.send_json(&json!({"toolResponse": {"functionResponses": function_responses}}))
    }

    /// Send a mid-session system instruction refresh.
    pub fn send_context_update(&mut self, system_instruction: &str) -> Result<(), String> {
        let payload = json!({
            "contextUpdate": {
                "systemInstruction": {"parts": [{"text": system_instruction}]}
            }
        });
        self.send_json(&payload)
    }

    /// Non-blocking read of at most one pending server message.
    ///
    /// `Ok(None)` when nothing is available (the socket would block); `Err` on
    /// close or a fatal error. Server frames carrying several events are queued,
    /// so no event is lost across calls.
    pub fn poll(&mut self) -> Result<Option<LiveMessage>, String> {
        // Bounded so a flood of empty `{}` keepalive frames cannot spin this
        // call forever; anything still buffered is picked up by the next poll.
        for _ in 0..MAX_FRAMES_PER_POLL {
            if let Some(message) = self.pending.pop_front() {
                return Ok(Some(message));
            }
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let text = text.as_str().to_string();
                    self.ingest_text(&text)?;
                }
                Ok(Message::Binary(bytes)) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    self.ingest_text(&text)?;
                }
                Ok(Message::Close(frame)) => return Err(self.scrub(close_error(frame))),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if idle_io(&error) => return Ok(None),
                Err(tungstenite::Error::ConnectionClosed) => {
                    return Err("Live close: connection closed by server".to_string());
                }
                Err(tungstenite::Error::Protocol(
                    tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                )) => return Err("Live close: connection reset by server".to_string()),
                Err(error) => return Err(self.scrub(format!("Live read failed: {error}"))),
            }
        }
        Ok(None)
    }

    /// Clean close (code 1000). Errors are ignored by callers.
    pub fn close(&mut self) {
        let frame = CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        };
        let _ = self.ws.close(Some(frame));
    }

    /// Instant the WebSocket connected (for idle tracking via `elapsed()`).
    pub fn connected_at(&self) -> Instant {
        self.connected_at
    }

    /// Shared connect path: build the request, send setup, wait for the ACK.
    fn open(cfg: LiveSessionConfig, handle: Option<&str>) -> Result<Self, String> {
        let url = endpoint(&cfg)?;
        let mut request: tungstenite::handshake::client::Request =
            tungstenite::client::IntoClientRequest::into_client_request(url.as_str())
                .map_err(|error| redact(&format!("Live request invalid: {error}"), &cfg.api_key))?;
        request.headers_mut().insert(
            "User-Agent",
            USER_AGENT
                .parse()
                .map_err(|error| format!("Live User-Agent header invalid: {error}"))?,
        );
        let (mut ws, _response) = connect(request)
            .map_err(|error| redact(&format!("Live connect failed: {error}"), &cfg.api_key))?;
        set_read_timeout(ws.get_ref(), Some(POLL_TIMEOUT))
            .map_err(|error| format!("Live set read timeout failed: {error}"))?;
        let _ = ws.get_mut().set_nodelay(true);

        let setup = build_setup(&cfg, handle);
        send_json(&mut ws, &setup).map_err(|error| redact(&error, &cfg.api_key))?;

        let mut session = Self {
            ws,
            config: cfg,
            handle: handle.map(str::to_string),
            connected_at: Instant::now(),
            pending_audio: Vec::new(),
            pending: VecDeque::new(),
        };
        session.wait_setup()?;
        Ok(session)
    }

    /// Poll the socket until `setupComplete` (or the timeout / an error frame).
    fn wait_setup(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + self.config.setup_timeout.max(Duration::from_millis(200));
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let text = text.as_str().to_string();
                    self.ingest_text(&text)?;
                }
                Ok(Message::Binary(bytes)) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    self.ingest_text(&text)?;
                }
                Ok(Message::Close(frame)) => return Err(self.scrub(close_error(frame))),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if idle_io(&error) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(tungstenite::Error::ConnectionClosed) => {
                    return Err("Live setup failed: connection closed by server".to_string());
                }
                Err(error) => {
                    return Err(self.scrub(format!("Live setup failed: {error}")));
                }
            }
            if self.setup_complete_seen() {
                return Ok(());
            }
        }
        Err(format!(
            "Live setup timeout after {:?}",
            self.config.setup_timeout
        ))
    }

    /// True when a `SetupComplete` is queued. It stays queued so the caller can
    /// observe it from [`LiveSession::poll`] (the engine ignores it).
    fn setup_complete_seen(&self) -> bool {
        self.pending
            .iter()
            .any(|message| matches!(message, LiveMessage::SetupComplete))
    }

    // ---- framing -------------------------------------------------------

    fn send_json(&mut self, value: &Value) -> Result<(), String> {
        send_json(&mut self.ws, value).map_err(|error| self.scrub(error))
    }

    fn send_pcm_chunk(&mut self, samples: &[f32]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &sample in samples {
            let value = if sample.is_finite() {
                (sample.clamp(-1.0, 1.0) * 32767.0) as i16
            } else {
                0
            };
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let payload = json!({
            "realtimeInput": {
                "audio": {
                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                    "mimeType": format!("audio/pcm;rate={INPUT_SAMPLE_RATE}"),
                }
            }
        });
        self.send_json(&payload)
    }

    fn scrub(&self, message: String) -> String {
        redact(&message, &self.config.api_key)
    }

    // ---- inbound parsing ----------------------------------------------

    fn ingest_text(&mut self, text: &str) -> Result<(), String> {
        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            // Malformed frame: skip it (never panic on server input).
            Err(_) => return Ok(()),
        };
        self.ingest_value(&value)
    }

    fn ingest_value(&mut self, value: &Value) -> Result<(), String> {
        let Some(object) = value.as_object() else {
            self.pending
                .push_back(LiveMessage::Other(compact_json(value)));
            return Ok(());
        };
        // Empty `{}` keepalive frames are common; they carry no event.
        if object.is_empty() {
            return Ok(());
        }
        if let Some(error) = field(value, &["error"]) {
            return Err(redact(
                &format!("Live error: {}", error_text(error)),
                &self.config.api_key,
            ));
        }

        let mut recognized = false;

        if field(value, &["setupComplete", "setup_complete"]).is_some() {
            recognized = true;
            self.pending.push_back(LiveMessage::SetupComplete);
        }
        if let Some(content) = field(value, &["serverContent", "server_content"]) {
            recognized = true;
            self.ingest_server_content(content);
        }
        if let Some(call) = field(value, &["toolCall", "tool_call"]) {
            recognized = true;
            self.ingest_tool_call(call);
        }
        if let Some(cancellation) =
            field(value, &["toolCallCancellation", "tool_call_cancellation"])
        {
            recognized = true;
            let ids: Vec<String> = field(cancellation, &["ids"])
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !ids.is_empty() {
                self.pending.push_back(LiveMessage::ToolCallCancelled(ids));
            }
        }
        if let Some(go_away) = field(value, &["goAway", "go_away"]) {
            recognized = true;
            let raw = field(go_away, &["timeLeft", "time_left"])
                .and_then(Value::as_str)
                .unwrap_or("");
            self.pending.push_back(LiveMessage::GoAway {
                time_left_ms: parse_duration_ms(raw),
            });
        }
        if let Some(update) = field(
            value,
            &["sessionResumptionUpdate", "session_resumption_update"],
        ) {
            recognized = true;
            let resumable = field(update, &["resumable"])
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let new_handle = field(update, &["newHandle", "new_handle"])
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if resumable && !new_handle.is_empty() {
                let new_handle = new_handle.to_string();
                self.handle = Some(new_handle.clone());
                self.pending
                    .push_back(LiveMessage::ResumptionHandle(new_handle));
            }
        }

        if !recognized
            && object
                .keys()
                .any(|key| !IGNORED_TOP_LEVEL.contains(&key.as_str()))
        {
            self.pending
                .push_back(LiveMessage::Other(compact_json(value)));
        }
        Ok(())
    }

    fn ingest_server_content(&mut self, content: &Value) {
        if let Some(text) = field(content, &["outputTranscription", "output_transcription"])
            .and_then(transcription_text)
            .filter(|text| !text.trim().is_empty())
        {
            self.pending.push_back(LiveMessage::AssistantText(text));
        }
        if let Some(text) = field(content, &["inputTranscription", "input_transcription"])
            .and_then(transcription_text)
            .filter(|text| !text.trim().is_empty())
        {
            self.pending.push_back(LiveMessage::UserText(text));
        }
        if let Some(turn) = field(content, &["modelTurn", "model_turn"]) {
            let mut samples: Vec<f32> = Vec::new();
            if let Some(parts) = field(turn, &["parts"]).and_then(Value::as_array) {
                for part in parts {
                    let Some(inline) = field(part, &["inlineData", "inline_data"]) else {
                        continue;
                    };
                    let mime = field(inline, &["mimeType", "mime_type"])
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !mime.to_ascii_lowercase().starts_with("audio/pcm") {
                        continue;
                    }
                    let Some(data) = field(inline, &["data"]).and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(decoded) = decode_pcm16(data) {
                        samples.extend(decoded);
                    }
                }
            }
            if !samples.is_empty() {
                self.pending.push_back(LiveMessage::Audio(samples));
            }
        }
        if bool_field(content, &["interrupted"]) {
            self.pending.push_back(LiveMessage::Interrupted);
        }
        if bool_field(content, &["generationComplete", "generation_complete"]) {
            self.pending.push_back(LiveMessage::GenerationComplete);
        }
        if bool_field(content, &["turnComplete", "turn_complete"]) {
            self.pending.push_back(LiveMessage::TurnComplete);
        }
    }

    fn ingest_tool_call(&mut self, call: &Value) {
        let calls: Vec<LiveToolCall> = field(call, &["functionCalls", "function_calls"])
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|call| {
                        let name = field(call, &["name"])
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let id = field(call, &["id"])
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if name.is_empty() && id.is_empty() {
                            return None;
                        }
                        let args = field(call, &["args"]).cloned().unwrap_or_else(|| json!({}));
                        Some(LiveToolCall { id, name, args })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !calls.is_empty() {
            self.pending.push_back(LiveMessage::ToolCalls(calls));
        }
    }
}

// ---- setup payload -----------------------------------------------------

/// Build the single setup message. `handle` is the previous resumption handle.
fn build_setup(cfg: &LiveSessionConfig, handle: Option<&str>) -> Value {
    let mut generation = Map::new();
    generation.insert("response_modalities".to_string(), json!(["AUDIO"]));

    let voice = cfg.voice.trim();
    let language = cfg.language_code.trim();
    if !voice.is_empty() || !language.is_empty() {
        let mut speech = Map::new();
        if !voice.is_empty() {
            speech.insert(
                "voice_config".to_string(),
                json!({"prebuilt_voice_config": {"voice_name": voice}}),
            );
        }
        if !language.is_empty() {
            speech.insert("language_code".to_string(), json!(language));
        }
        generation.insert("speech_config".to_string(), Value::Object(speech));
    }

    // Sent verbatim: `Config::normalize` already restricts this to "" or
    // "minimal", and the lowercase spelling is the one verified against the
    // live API (uppercase is untested here).
    let thinking_level = cfg.thinking_level.trim();
    if !thinking_level.is_empty() {
        generation.insert(
            "thinking_config".to_string(),
            json!({"thinking_level": thinking_level}),
        );
    }

    let mut setup = Map::new();
    setup.insert(
        "model".to_string(),
        json!(format!("models/{}", model_id(cfg))),
    );
    setup.insert("generation_config".to_string(), Value::Object(generation));

    let instruction = cfg.system_instruction.trim();
    if !instruction.is_empty() {
        setup.insert(
            "system_instruction".to_string(),
            json!({"parts": [{"text": instruction}]}),
        );
    }
    if !cfg.tools.is_empty() {
        setup.insert(
            "tools".to_string(),
            json!([{"function_declarations": cfg.tools}]),
        );
    }

    let resumption = match handle.map(str::trim).filter(|handle| !handle.is_empty()) {
        Some(handle) => json!({"handle": handle}),
        None => json!({}),
    };
    setup.insert("session_resumption".to_string(), resumption);

    if cfg.context_tokens > 0 {
        setup.insert(
            "context_window_compression".to_string(),
            json!({"sliding_window": {"target_tokens": cfg.context_tokens}}),
        );
    }

    setup.insert(
        "realtime_input_config".to_string(),
        json!({"automatic_activity_detection": {"silence_duration_ms": SILENCE_DURATION_MS}}),
    );
    setup.insert("input_audio_transcription".to_string(), json!({}));
    setup.insert("output_audio_transcription".to_string(), json!({}));

    json!({"setup": Value::Object(setup)})
}

/// Model id without the `models/` prefix, falling back to [`DEFAULT_MODEL`].
fn model_id(cfg: &LiveSessionConfig) -> String {
    let model = cfg.model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    if model.is_empty() {
        DEFAULT_MODEL.to_string()
    } else {
        model.to_string()
    }
}

// ---- socket helpers ----------------------------------------------------

fn endpoint(cfg: &LiveSessionConfig) -> Result<String, String> {
    if let Some(url) = cfg
        .ws_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Ok(url.to_string());
    }
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err("Live session needs an API key (or a ws_url override)".to_string());
    }
    Ok(format!("{LIVE_ENDPOINT}?key={key}"))
}

fn set_read_timeout(
    stream: &MaybeTlsStream<std::net::TcpStream>,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    match stream {
        MaybeTlsStream::Plain(stream) => stream.set_read_timeout(timeout),
        MaybeTlsStream::Rustls(stream) => stream.sock.set_read_timeout(timeout),
        _ => Ok(()),
    }
}

fn send_json(ws: &mut Socket, value: &Value) -> Result<(), String> {
    let text =
        serde_json::to_string(value).map_err(|error| format!("Live encode failed: {error}"))?;
    ws.send(Message::Text(text.into()))
        .map_err(|error| format!("Live send failed: {error}"))
}

fn idle_io(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Format a server close frame as `Live close <code>: <reason>` so callers can
/// tell 1007 (bad payload), 1008 (inactivity) and 1011 (quota) apart.
fn close_error(frame: Option<CloseFrame>) -> String {
    match frame {
        Some(frame) => {
            let code = u16::from(frame.code);
            let reason = frame.reason.as_str().trim();
            if reason.is_empty() {
                format!("Live close {code}")
            } else {
                format!("Live close {code}: {reason}")
            }
        }
        None => "Live close: connection closed without a frame".to_string(),
    }
}

// ---- JSON helpers ------------------------------------------------------

fn field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let object = value.as_object()?;
    names.iter().find_map(|name| object.get(*name))
}

fn bool_field(value: &Value, names: &[&str]) -> bool {
    field(value, names)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Transcription payloads are usually `{"text": "…"}`; a bare string is also
/// accepted for robustness.
fn transcription_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    field(value, &["text"])
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn error_text(error: &Value) -> String {
    let Some(message) = field(error, &["message"]).and_then(Value::as_str) else {
        return compact_json(error);
    };
    let status = field(error, &["status"])
        .and_then(Value::as_str)
        .unwrap_or("");
    let code = field(error, &["code"]).and_then(Value::as_i64);
    match (code, status.is_empty()) {
        (Some(code), false) => format!("{message} ({status} {code})"),
        (Some(code), true) => format!("{message} ({code})"),
        (None, false) => format!("{message} ({status})"),
        (None, true) => message.to_string(),
    }
}

fn compact_json(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    if text.chars().count() > 400 {
        let mut truncated: String = text.chars().take(400).collect();
        truncated.push('…');
        truncated
    } else {
        text
    }
}

/// Decode base64 signed-16-bit little-endian PCM into f32 samples.
///
/// The first audio chunk is documented to start with an all-zero packet; a
/// leading all-zero payload of at most 4 bytes is dropped to avoid a click.
fn decode_pcm16(encoded: &str) -> Option<Vec<f32>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    if bytes.len() <= 4 && bytes.iter().all(|byte| *byte == 0) {
        return None;
    }
    let mut samples = Vec::with_capacity(bytes.len() / 2);
    for index in (0..bytes.len() - 1).step_by(2) {
        let value = i16::from_le_bytes([bytes[index], bytes[index + 1]]);
        samples.push(f32::from(value) / 32768.0);
    }
    if samples.is_empty() {
        None
    } else {
        Some(samples)
    }
}

/// Parse a protobuf `google-duration` string (`"3.5s"`, `"47s"`, `"1m30s"`)
/// into milliseconds; unparsable input yields 0.
fn parse_duration_ms(raw: &str) -> u64 {
    let text = raw.trim();
    if text.is_empty() {
        return 0;
    }
    if let Ok(seconds) = text.parse::<f64>() {
        return (seconds.max(0.0) * 1000.0).round() as u64;
    }
    let mut total = 0.0f64;
    let mut numeric = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_digit() || ch == '.' {
            numeric.push(ch);
            continue;
        }
        let value: f64 = numeric.parse().unwrap_or(0.0);
        numeric.clear();
        let multiplier = match ch {
            'h' => 3600.0,
            'm' => {
                // "ms" is milliseconds, a bare "m" is minutes.
                if chars.peek() == Some(&'s') {
                    chars.next();
                    0.001
                } else {
                    60.0
                }
            }
            's' => 1.0,
            _ => 0.0,
        };
        total += value * multiplier;
    }
    if let Ok(value) = numeric.parse::<f64>() {
        total += value;
    }
    if total.is_finite() && total > 0.0 {
        (total * 1000.0).round() as u64
    } else {
        0
    }
}

/// Strip the API key (and any other `key=` query value) out of an error string.
fn redact(message: &str, secret: &str) -> String {
    let secret = secret.trim();
    let mut out = if secret.is_empty() {
        message.to_string()
    } else {
        message.replace(secret, "<redacted>")
    };
    const MARKER: &str = "key=";
    let mut from = 0;
    while let Some(offset) = out[from..].find(MARKER) {
        let value_start = from + offset + MARKER.len();
        let value_end = out[value_start..]
            .find(|ch: char| ch == '&' || ch.is_whitespace() || ch == '"' || ch == '\'')
            .map(|index| value_start + index)
            .unwrap_or(out.len());
        out.replace_range(value_start..value_end, "<redacted>");
        from = value_start + "<redacted>".len();
        if from >= out.len() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;

    /// Server side of the mock session (plain TCP, no TLS).
    type ServerSocket = WebSocket<std::net::TcpStream>;
    /// One frame relayed from the mock server thread to the test.
    type FrameTx = (Sender<Value>, Receiver<Value>);
    /// Two frames relayed from the mock server thread to the test.
    type FramePairTx = (Sender<(Value, Value)>, Receiver<(Value, Value)>);
    /// Audio-frame count + end-marker count relayed to the test.
    type AudioSummaryTx = (Sender<(usize, usize)>, Receiver<(usize, usize)>);

    fn mock_config(port: u16) -> LiveSessionConfig {
        LiveSessionConfig {
            ws_url: Some(format!("ws://127.0.0.1:{port}")),
            setup_timeout: Duration::from_secs(2),
            ..Default::default()
        }
    }

    /// Spawn a one-shot mock server on an ephemeral loopback port.
    fn spawn_server<F>(body: F) -> (u16, thread::JoinHandle<()>)
    where
        F: FnOnce(ServerSocket) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("mock addr").port();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept mock client");
            let ws = tungstenite::accept(stream).expect("mock handshake");
            body(ws);
        });
        (port, handle)
    }

    /// Read the next JSON frame (text or binary) from the client.
    fn next_frame(ws: &mut ServerSocket) -> Value {
        loop {
            match ws.read() {
                Ok(Message::Text(text)) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        return value;
                    }
                }
                Ok(Message::Binary(bytes)) => {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        return value;
                    }
                }
                Ok(_) => {}
                Err(error) => panic!("mock server read failed: {error}"),
            }
        }
    }

    fn read_frames(ws: &mut ServerSocket, count: usize) -> Vec<Value> {
        (0..count).map(|_| next_frame(ws)).collect()
    }

    /// Read the setup frame and acknowledge it, returning the setup payload.
    fn ack_setup(ws: &mut ServerSocket) -> Value {
        let setup = next_frame(ws);
        ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
            .expect("send setupComplete");
        setup
    }

    /// Keep reading until the client closes (avoids a Broken pipe panic when the
    /// client writes its trailing close frame).
    fn drain_to_close(ws: &mut ServerSocket) {
        while ws.read().is_ok() {}
    }

    /// Consume the `SetupComplete` that `connect` leaves queued.
    fn expect_setup_complete(session: &mut LiveSession) {
        match session.poll() {
            Ok(Some(LiveMessage::SetupComplete)) => {}
            other => panic!("expected SetupComplete first, got {other:?}"),
        }
    }

    /// Collect exactly `count` events, sleeping between empty polls.
    fn collect_messages(session: &mut LiveSession, count: usize) -> Vec<LiveMessage> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        while out.len() < count {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} messages, got {}",
                out.len()
            );
            match session.poll() {
                Ok(Some(message)) => out.push(message),
                Ok(None) => thread::sleep(Duration::from_millis(2)),
                Err(error) => panic!("poll failed: {error}"),
            }
        }
        out
    }

    fn audio_bytes(frame: &Value) -> Vec<u8> {
        let data = frame["realtimeInput"]["audio"]["data"]
            .as_str()
            .expect("audio.data string");
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("valid base64 audio")
    }

    #[test]
    fn connect_sends_expected_setup() {
        let (tx, rx): FrameTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            tx.send(setup).unwrap();
            drain_to_close(&mut ws);
        });

        let mut cfg = mock_config(port);
        cfg.model = "gemini-4-live".into();
        cfg.voice = "id-id-assistant-1".into();
        cfg.language_code = "id-ID".into();
        cfg.thinking_level = "minimal".into();
        cfg.system_instruction = "Jawab singkat.".into();
        cfg.tools = vec![json!({"name": "baca_file", "description": "Baca berkas"})];
        cfg.context_tokens = 24_000;

        let mut session = LiveSession::connect(cfg).expect("connect");
        let setup = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("setup frame");
        let setup = &setup["setup"];

        // Model is always `models/`-prefixed.
        assert_eq!(setup["model"], "models/gemini-4-live");
        let generation = &setup["generation_config"];
        assert_eq!(generation["response_modalities"], json!(["AUDIO"]));
        assert_eq!(
            generation["speech_config"]["voice_config"]["prebuilt_voice_config"]["voice_name"],
            "id-id-assistant-1"
        );
        // `language_code` belongs inside speech_config, never in generation_config.
        assert_eq!(generation["speech_config"]["language_code"], "id-ID");
        assert!(generation.get("language_code").is_none());
        assert!(setup.get("language_code").is_none());
        // Passed through verbatim (lowercase is the live-verified spelling).
        assert_eq!(generation["thinking_config"]["thinking_level"], "minimal");
        // Tools are wrapped in `tools[].function_declarations`.
        assert_eq!(
            setup["tools"][0]["function_declarations"][0]["name"],
            "baca_file"
        );
        // Compression lives at setup level (not inside generation_config).
        assert_eq!(
            setup["context_window_compression"]["sliding_window"]["target_tokens"],
            24_000
        );
        assert!(generation.get("context_window_compression").is_none());
        assert_eq!(setup["session_resumption"], json!({}));
        assert_eq!(
            setup["realtime_input_config"]["automatic_activity_detection"]["silence_duration_ms"],
            800
        );
        assert!(setup.get("input_audio_transcription").is_some());
        assert!(setup.get("output_audio_transcription").is_some());
        assert_eq!(
            setup["system_instruction"]["parts"][0]["text"],
            "Jawab singkat."
        );
        assert!(session.handle().is_none());

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn setup_omits_optional_fields_when_unset() {
        let (tx, rx): FrameTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            tx.send(setup).unwrap();
            drain_to_close(&mut ws);
        });

        let mut cfg = mock_config(port);
        cfg.context_tokens = 0;
        cfg.thinking_level = String::new();
        cfg.language_code = String::new();
        cfg.tools = Vec::new();
        cfg.system_instruction = String::new();

        let mut session = LiveSession::connect(cfg).expect("connect");
        let setup = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("setup frame");
        let setup = &setup["setup"];
        let generation = &setup["generation_config"];

        assert!(generation.get("thinking_config").is_none());
        assert_eq!(
            generation["speech_config"]["voice_config"]["prebuilt_voice_config"]["voice_name"],
            "id-id-assistant-1"
        );
        assert!(generation["speech_config"].get("language_code").is_none());
        assert!(setup.get("tools").is_none());
        assert!(setup.get("context_window_compression").is_none());
        assert!(setup.get("system_instruction").is_none());

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_text_sends_client_content() {
        let (tx, rx): FramePairTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            let content = next_frame(&mut ws);
            tx.send((setup, content)).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        session.send_text("Halo Xyrion").expect("send text");
        let (_, content) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("content frame");

        assert_eq!(content["clientContent"]["turnComplete"], true);
        assert_eq!(content["clientContent"]["turns"][0]["role"], "user");
        assert_eq!(
            content["clientContent"]["turns"][0]["parts"][0]["text"],
            "Halo Xyrion"
        );

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_text_with_image_puts_image_first_and_completes() {
        use base64::Engine as _;
        let (tx, rx): FramePairTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            let content = next_frame(&mut ws);
            tx.send((setup, content)).unwrap();
            drain_to_close(&mut ws);
        });

        let png = [0x89u8, b'P', b'N', b'G', 1, 2, 3];
        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        session
            .send_text_with_image("Apa ini?", "image/png", &png)
            .expect("send text with image");
        let (_, content) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("content frame");

        assert_eq!(content["clientContent"]["turnComplete"], true);
        let parts = &content["clientContent"]["turns"][0]["parts"];
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(parts[0]["inlineData"]["data"].as_str().expect("b64 data"))
            .expect("decode");
        assert_eq!(decoded, png.to_vec());
        assert_eq!(parts[1]["text"], "Apa ini?");

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_image_turn_does_not_complete_the_turn() {
        let (tx, rx): FramePairTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            let content = next_frame(&mut ws);
            tx.send((setup, content)).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        session
            .send_image_turn("image/jpeg", &[9, 8, 7], Some("Layar logis 1536x864"))
            .expect("send image turn");
        let (_, content) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("content frame");

        assert_eq!(content["clientContent"]["turnComplete"], false);
        let parts = &content["clientContent"]["turns"][0]["parts"];
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/jpeg");
        assert_eq!(parts[1]["text"], "Layar logis 1536x864");

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_history_seeds_turns() {
        let (tx, rx): FrameTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            let content = next_frame(&mut ws);
            tx.send(content).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        let history = vec![
            ("user".to_string(), "Halo".to_string()),
            (
                "model".to_string(),
                "Hai, ada yang bisa dibantu?".to_string(),
            ),
        ];
        session.send_history(&history).expect("send history");
        let content = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("history frame");

        assert_eq!(content["clientContent"]["turnComplete"], true);
        assert_eq!(content["clientContent"]["turns"][0]["role"], "user");
        assert_eq!(
            content["clientContent"]["turns"][0]["parts"][0]["text"],
            "Halo"
        );
        assert_eq!(content["clientContent"]["turns"][1]["role"], "model");
        assert_eq!(
            content["clientContent"]["turns"][1]["parts"][0]["text"],
            "Hai, ada yang bisa dibantu?"
        );

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_history_rejects_invalid_roles() {
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        let err = session
            .send_history(&[("system".to_string(), "x".to_string())])
            .expect_err("invalid role must be rejected");
        assert!(err.contains("role"), "unexpected error: {err}");
        let err = session
            .send_history(&[])
            .expect_err("empty history must be rejected");
        assert!(err.contains("at least one turn"), "unexpected error: {err}");

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_audio_chunks_at_1600_and_flushes_on_end() {
        let (tx_frames, rx_frames): (Sender<Vec<Value>>, Receiver<Vec<Value>>) = mpsc::channel();
        let (tx_summary, rx_summary): AudioSummaryTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            // 4000 samples = two full 100 ms chunks; 800 samples stay buffered.
            let frames = read_frames(&mut ws, 2);
            tx_frames.send(frames).unwrap();
            let mut audio_after = 0usize;
            let mut ends = 0usize;
            // Report as soon as the end marker arrives (the client closes after).
            while ends == 0 {
                match ws.read() {
                    Ok(Message::Text(text)) => {
                        let value: Value = serde_json::from_str(&text).expect("json frame");
                        if value["realtimeInput"]["audioStreamEnd"].as_bool() == Some(true) {
                            ends += 1;
                        } else if value["realtimeInput"]["audio"]["data"].is_string() {
                            audio_after += 1;
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        let value: Value =
                            serde_json::from_slice(&bytes).expect("json binary frame");
                        if value["realtimeInput"]["audioStreamEnd"].as_bool() == Some(true) {
                            ends += 1;
                        } else if value["realtimeInput"]["audio"]["data"].is_string() {
                            audio_after += 1;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => panic!("mock server read before audioStreamEnd: {error}"),
                }
            }
            tx_summary.send((audio_after, ends)).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        session
            .send_audio(&vec![0.25f32; 4_000])
            .expect("send audio");
        let frames = rx_frames
            .recv_timeout(Duration::from_secs(5))
            .expect("audio frames");
        assert_eq!(frames.len(), 2);
        for frame in &frames {
            assert_eq!(audio_bytes(frame).len(), INPUT_CHUNK_SAMPLES * 2);
            assert_eq!(
                frame["realtimeInput"]["audio"]["mimeType"],
                "audio/pcm;rate=16000"
            );
        }
        // First samples encode the sign correctly (0.25 -> 8191).
        let first = audio_bytes(&frames[0]);
        assert_eq!(i16::from_le_bytes([first[0], first[1]]), 8191);

        session.send_audio_end().expect("audio end");
        let (audio_after, ends) = rx_summary
            .recv_timeout(Duration::from_secs(5))
            .expect("summary");
        // The 800-sample remainder flushes as one chunk, then exactly one end marker.
        assert_eq!(audio_after, 1);
        assert_eq!(ends, 1);

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn send_silence_emits_zero_chunks() {
        let (tx, rx): (Sender<Vec<Value>>, Receiver<Vec<Value>>) = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            let frames = read_frames(&mut ws, 2);
            tx.send(frames).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        session.send_silence(200).expect("send silence");
        let frames = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("silence frames");
        assert_eq!(frames.len(), 2);
        for frame in &frames {
            let bytes = audio_bytes(frame);
            assert_eq!(bytes.len(), INPUT_CHUNK_SAMPLES * 2);
            assert!(bytes.iter().all(|byte| *byte == 0));
        }

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn poll_decodes_server_events() {
        let audio_samples = vec![-16_384i16, 16_384i16, -32_768, 32_767];
        let audio_data =
            base64::engine::general_purpose::STANDARD.encode(typed_pcm16(&audio_samples));
        let model_turn = format!(
            r#"{{"serverContent":{{"modelTurn":{{"parts":[{{"inlineData":{{"mimeType":"audio/pcm;rate=24000","data":"{audio_data}"}}}}]}}}}}}"#
        );
        // The documented leading all-zero packet (<= 4 bytes) must be dropped.
        let silent_prefix = base64::engine::general_purpose::STANDARD.encode([0u8; 4]);
        let silent_turn = format!(
            r#"{{"serverContent":{{"modelTurn":{{"parts":[{{"inlineData":{{"mimeType":"audio/pcm;rate=24000","data":"{silent_prefix}"}}}}]}}}}}}"#
        );
        let frames = vec![
            r#"{"serverContent":{"outputTranscription":{"text":"Halo"}}}"#.to_string(),
            r#"{"serverContent":{"input_transcription":{"text":"hai"}}}"#.to_string(),
            model_turn,
            silent_turn,
            r#"{"serverContent":{"turnComplete":true}}"#.to_string(),
            r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"baca_file","args":{"jalur":"/tmp/a"}},{"id":"c2","name":"layar"}]}}"#.to_string(),
            r#"{"toolCallCancellation":{"ids":["c3","c4"]}}"#.to_string(),
            r#"{"goAway":{"timeLeft":"1m30s"}}"#.to_string(),
            r#"{"sessionResumptionUpdate":{"resumable":true,"newHandle":"handle-abc"}}"#.to_string(),
            r#"{"serverContent":{"generationComplete":true}}"#.to_string(),
            // Two events in one frame must both be delivered.
            r#"{"serverContent":{"interrupted":true,"turnComplete":true}}"#.to_string(),
        ];

        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            for frame in frames {
                ws.send(Message::Text(frame.into())).expect("send frame");
            }
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        expect_setup_complete(&mut session);
        // The all-zero leading packet is filtered, so it produces no Audio event.
        let messages = collect_messages(&mut session, 11);
        assert_eq!(session.handle(), Some("handle-abc"));

        match &messages[0] {
            LiveMessage::AssistantText(text) => assert_eq!(text, "Halo"),
            other => panic!("expected AssistantText, got {other:?}"),
        }
        match &messages[1] {
            LiveMessage::UserText(text) => assert_eq!(text, "hai"),
            other => panic!("expected UserText, got {other:?}"),
        }
        match &messages[2] {
            LiveMessage::Audio(samples) => {
                assert_eq!(samples.len(), audio_samples.len());
                assert!(samples[0] < 0.0 && samples[1] > 0.0);
                assert!((samples[0] + 0.5).abs() < 0.001);
                assert!((samples[1] - 0.5).abs() < 0.001);
            }
            other => panic!("expected Audio, got {other:?}"),
        }
        assert!(matches!(messages[3], LiveMessage::TurnComplete));
        match &messages[4] {
            LiveMessage::ToolCalls(calls) => {
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].id, "c1");
                assert_eq!(calls[0].name, "baca_file");
                assert_eq!(calls[0].args["jalur"], "/tmp/a");
                assert_eq!(calls[1].id, "c2");
                assert_eq!(calls[1].args, json!({}));
            }
            other => panic!("expected ToolCalls, got {other:?}"),
        }
        match &messages[5] {
            LiveMessage::ToolCallCancelled(ids) => {
                assert_eq!(ids, &vec!["c3".to_string(), "c4".to_string()])
            }
            other => panic!("expected ToolCallCancelled, got {other:?}"),
        }
        match &messages[6] {
            LiveMessage::GoAway { time_left_ms } => assert_eq!(*time_left_ms, 90_000),
            other => panic!("expected GoAway, got {other:?}"),
        }
        match &messages[7] {
            LiveMessage::ResumptionHandle(handle) => assert_eq!(handle, "handle-abc"),
            other => panic!("expected ResumptionHandle, got {other:?}"),
        }
        assert!(matches!(messages[8], LiveMessage::GenerationComplete));
        assert!(matches!(messages[9], LiveMessage::Interrupted));
        assert!(matches!(messages[10], LiveMessage::TurnComplete));

        session.close();
        server.join().unwrap();
    }

    fn typed_pcm16(samples: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for value in samples {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn send_tool_response_includes_images_and_scheduling() {
        let (tx, rx): FrameTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            let frame = next_frame(&mut ws);
            tx.send(frame).unwrap();
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        let responses = vec![
            LiveToolResponse {
                id: "c1".into(),
                name: "layar".into(),
                result: r#"{"ok":true}"#.into(),
                images: vec![("image/png".into(), vec![1, 2, 3, 4])],
                scheduling: Some("INTERRUPT".into()),
            },
            LiveToolResponse {
                id: "c2".into(),
                name: "baca_file".into(),
                result: r#"{"isi":"x"}"#.into(),
                images: Vec::new(),
                scheduling: None,
            },
        ];
        session
            .send_tool_response(&responses)
            .expect("tool response");
        let frame = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("tool response frame");
        let items = &frame["toolResponse"]["functionResponses"];

        assert_eq!(items[0]["id"], "c1");
        assert_eq!(items[0]["name"], "layar");
        assert_eq!(items[0]["response"]["result"], r#"{"ok":true}"#);
        assert_eq!(items[0]["scheduling"], "INTERRUPT");
        assert_eq!(items[0]["parts"][0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(
            items[0]["parts"][0]["inlineData"]["data"],
            base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4])
        );
        assert!(items[1].get("parts").is_none());
        assert!(items[1].get("scheduling").is_none());

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn resume_sends_resumption_handle() {
        let (tx, rx): FrameTx = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            let setup = ack_setup(&mut ws);
            tx.send(setup).unwrap();
            drain_to_close(&mut ws);
        });

        let session = LiveSession::resume(mock_config(port), "handle-xyz").expect("resume");
        let setup = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("setup frame");
        assert_eq!(setup["setup"]["session_resumption"]["handle"], "handle-xyz");
        assert_eq!(session.handle(), Some("handle-xyz"));

        let mut session = session;
        session.close();
        server.join().unwrap();
    }

    #[test]
    fn empty_frame_is_skipped_and_next_frame_survives() {
        let (ready_tx, ready_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
        let (go_tx, go_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            ws.send(Message::Text(r#"{}"#.into()))
                .expect("send empty frame");
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"outputTranscription":{"text":"Halo dunia"}}}"#.into(),
            ))
            .expect("send real frame");
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        expect_setup_complete(&mut session);
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("empty frame sent");
        // The empty `{}` frame is consumed without producing an event or an error.
        assert!(matches!(session.poll(), Ok(None)));
        go_tx.send(()).unwrap();
        let messages = collect_messages(&mut session, 1);
        match &messages[0] {
            LiveMessage::AssistantText(text) => assert_eq!(text, "Halo dunia"),
            other => panic!("expected AssistantText, got {other:?}"),
        }

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn close_code_is_surfaced() {
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            let frame = CloseFrame {
                code: CloseCode::Policy,
                reason: "inactivity".into(),
            };
            let _ = ws.close(Some(frame));
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut error = None;
        while Instant::now() < deadline {
            match session.poll() {
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(message) => {
                    error = Some(message);
                    break;
                }
            }
        }
        let error = error.expect("close must surface as an error");
        assert!(error.contains("1008"), "unexpected close error: {error}");
        assert!(
            error.contains("inactivity"),
            "unexpected close error: {error}"
        );

        server.join().unwrap();
    }

    #[test]
    fn server_error_frame_is_propagated() {
        let (port, server) = spawn_server(move |mut ws| {
            ack_setup(&mut ws);
            ws.send(Message::Text(
                r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad setup"}}"#
                    .into(),
            ))
            .expect("send error frame");
            drain_to_close(&mut ws);
        });

        let mut session = LiveSession::connect(mock_config(port)).expect("connect");
        // The frame arrives asynchronously; poll until it is delivered.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut error = None;
        while Instant::now() < deadline {
            match session.poll() {
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(message) => {
                    error = Some(message);
                    break;
                }
            }
        }
        let error = error.expect("error frame must be an Err");
        assert!(error.contains("bad setup"), "unexpected error: {error}");
        assert!(
            error.contains("INVALID_ARGUMENT"),
            "unexpected error: {error}"
        );

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn duration_parsing_handles_google_duration_strings() {
        assert_eq!(parse_duration_ms("3.5s"), 3_500);
        assert_eq!(parse_duration_ms("47s"), 47_000);
        assert_eq!(parse_duration_ms("1m30s"), 90_000);
        assert_eq!(parse_duration_ms("2h"), 7_200_000);
        assert_eq!(parse_duration_ms("500ms"), 500);
        assert_eq!(parse_duration_ms(""), 0);
        assert_eq!(parse_duration_ms("soon"), 0);
    }

    #[test]
    fn api_key_is_redacted_from_errors() {
        let secret = "AIzaSyFAKE-Key-Value";
        let leaked = format!("Live connect failed: wss://host/ws?key={secret}&alt=json");
        let cleaned = redact(&leaked, secret);
        assert!(!cleaned.contains(secret));
        assert!(cleaned.contains("<redacted>"));
        assert!(cleaned.contains("wss://host/ws"));

        // Unknown secrets are still stripped from a `key=` query parameter.
        let cleaned = redact("boom wss://host/ws?key=other&x=1", "different");
        assert!(!cleaned.contains("other"));
        assert!(cleaned.contains("<redacted>"));

        // Config Debug never prints the key.
        let cfg = LiveSessionConfig {
            api_key: secret.to_string(),
            ..Default::default()
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains(secret));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn connect_without_key_or_override_fails_clearly() {
        let cfg = LiveSessionConfig::default();
        // `LiveSession` is not `Debug` (it owns a socket), so match instead of
        // `expect_err`.
        let error = match LiveSession::connect(cfg) {
            Ok(_) => panic!("connect without a key must fail"),
            Err(error) => error,
        };
        assert!(error.contains("API key"), "unexpected error: {error}");
    }

    #[test]
    fn model_prefix_is_not_doubled() {
        let mut cfg = LiveSessionConfig {
            model: "models/gemini-4-live".into(),
            ..Default::default()
        };
        assert_eq!(model_id(&cfg), "gemini-4-live");
        cfg.model.clear();
        assert_eq!(model_id(&cfg), DEFAULT_MODEL);
    }
}
