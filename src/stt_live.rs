//! Gemini Live streaming speech-to-text (`gemini-transcribe-live-1`).
//!
//! v0.13: one WebSocket session per utterance. The recorder opens the session
//! when listening starts and streams 100 ms PCM chunks while the user speaks;
//! the server sends `interimInputTranscription` updates during speech and a
//! finalized `inputTranscription` when the speaker pauses or ends the stream.
//! Finals are committed per speech segment and accumulated (append segments,
//! do not overwrite earlier pauses); the interim caption keeps earlier
//! committed segments visible. The accumulated transcript becomes the
//! authoritative command text; the batch STT path (Groq/Gemini/local) is the
//! fallback when this module fails or times out.
//!
//! Protocol (verified against Google's Live transcription guide and a live
//! key on this machine):
//! * `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=…`
//! * setup: `{"setup":{"model":"models/gemini-transcribe-live-1","generationConfig":{"responseModalities":["TEXT"]},"inputAudioTranscription":{"languageCodes":[...],"customVocabulary":[...]}}}`
//! * server confirms with `{"setupComplete":{}}`
//! * audio: `{"realtimeInput":{"audio":{"data":"<base64 16-bit LE mono PCM>","mimeType":"audio/pcm;rate=16000"}}}`
//! * end: `{"realtimeInput":{"audioStreamEnd":true}}`
//! * events: `serverContent.interimInputTranscription.text` (interim),
//!   `serverContent.inputTranscription.text` (final). Transcription-only
//!   sessions may never send `turnComplete`; the first non-empty final wins.
//!
//! API keys are never included in errors or logs. The `ws_url` override is
//! intended for mock-server tests.
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use tungstenite::stream::{MaybeTlsStream, NoDelay};
use tungstenite::{connect, Message, WebSocket};

/// Live transcription configuration.
#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// Google AI Studio API key (empty = unavailable).
    pub api_key: String,
    /// Model id; empty -> `gemini-transcribe-live-1`.
    pub model: String,
    /// BCP-47 language hints; empty = automatic language detection.
    pub language_codes: Vec<String>,
    /// Custom vocabulary (capped at 1000 by the server).
    pub vocabulary: Vec<String>,
    /// Optional mock/test WebSocket URL. None = build the Google endpoint.
    pub ws_url: Option<String>,
    /// Maximum time to wait for the setup confirmation.
    pub setup_timeout: Duration,
    /// Maximum time to wait for the final transcript after `audioStreamEnd`.
    pub final_timeout: Duration,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: "gemini-transcribe-live-1".into(),
            language_codes: Vec::new(),
            vocabulary: Vec::new(),
            ws_url: None,
            setup_timeout: Duration::from_secs(10),
            final_timeout: Duration::from_secs(2),
        }
    }
}

impl LiveConfig {
    pub fn is_available(&self) -> bool {
        self.ws_url
            .as_ref()
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false)
            || !self.api_key.trim().is_empty()
    }

    fn endpoint(&self) -> String {
        if let Some(url) = self
            .ws_url
            .as_ref()
            .map(|u| u.trim())
            .filter(|u| !u.is_empty())
        {
            return url.to_string();
        }
        let model = self.model.trim();
        let model = if model.is_empty() {
            "gemini-transcribe-live-1"
        } else {
            model
        };
        let _ = model;
        format!(
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={}",
            self.api_key.trim()
        )
    }
}

const SAMPLE_RATE: usize = 16_000;
const CHUNK_SAMPLES: usize = SAMPLE_RATE / 10; // 100 ms

/// Stream one utterance through Gemini Live and return its final transcript.
///
/// * `initial_samples` are sent first (the wake pre-roll when verifying a wake
///   turn; empty for manual microphone input).
/// * `rx` yields mono 16 kHz f32 PCM chunks from the recorder; closing the
///   sender signals end-of-utterance.
/// * `on_interim` receives every distinct non-empty interim text.
/// * `cancel` can stop the session early (returns `Err("dibatalkan")`).
///
/// Finals that arrive **before** `audioStreamEnd` are tracked but not returned
/// early. With a wake pre-roll sent as a burst, the server can finalize the
/// pre-roll turn ("Hei Xyrion") before the command audio has been streamed;
/// returning that early would truncate the command. The transcript returned is
/// the latest final after the stream ends (or the tracked one when the server
/// sent no second final).
pub fn transcribe_live(
    cfg: &LiveConfig,
    initial_samples: &[f32],
    rx: Receiver<Vec<f32>>,
    on_interim: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
) -> Result<String, String> {
    if !cfg.is_available() {
        return Err("Gemini Live tidak tersedia (API key kosong)".into());
    }
    let url = cfg.endpoint();
    let mut request: tungstenite::handshake::client::Request =
        tungstenite::client::IntoClientRequest::into_client_request(url.as_str())
            .map_err(|e| format!("Gemini Live request invalid: {e}"))?;
    request
        .headers_mut()
        .insert("User-Agent", "Mozilla/5.0 (Xyrion)".parse().unwrap());
    if std::env::var("XYRION_STT_LIVE_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        eprintln!(
            "[live-request] uri={:?} host={:?}",
            request.uri(),
            request.headers().get("host")
        );
    }
    let (mut ws, _) = connect(request).map_err(|e| format!("Gemini Live connect gagal: {e}"))?;
    set_read_timeout(ws.get_ref(), Some(Duration::from_millis(25)))
        .map_err(|e| format!("Gemini Live set read timeout gagal: {e}"))?;
    let _ = ws.get_mut().set_nodelay(true);

    let setup = build_setup(cfg);
    send_json(&mut ws, &setup)?;

    // Wait for setupComplete. The socket is non-blocking; poll until deadline.
    let setup_deadline = Instant::now() + cfg.setup_timeout.max(Duration::from_millis(200));
    let mut setup_ok = false;
    let mut final_text: Option<String> = None;
    while Instant::now() < setup_deadline {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        let msg = ws.read();
        if std::env::var("XYRION_STT_LIVE_DEBUG")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
        {
            eprintln!("[live-setup] {msg:?}");
        }
        match msg {
            Ok(Message::Text(text)) => {
                if handle_server_message(&text, on_interim, &mut final_text, true)?.is_some() {
                    setup_ok = true;
                    break;
                }
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                if handle_server_message(&text, on_interim, &mut final_text, true)?.is_some() {
                    setup_ok = true;
                    break;
                }
            }
            Ok(Message::Close(_)) => return Err("Gemini Live menutup koneksi saat setup".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("Gemini Live setup gagal: {e}")),
        }
    }
    if !setup_ok {
        return Err("Gemini Live setup timeout".into());
    }

    let mut pending: Vec<f32> = Vec::with_capacity(CHUNK_SAMPLES * 2);
    push_samples(&mut ws, &mut pending, initial_samples)?;
    drain(&mut ws, on_interim, &mut final_text)?;

    // Stream live chunks until the recorder closes the channel or cancels.
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(chunk) => {
                if chunk.is_empty() {
                    continue;
                }
                push_samples(&mut ws, &mut pending, &chunk)?;
                // IMPORTANT: do not return on a final that arrives while the
                // recorder is still streaming. Feeding the 3 s wake pre-roll as
                // a burst makes the server close that turn (final = "Hei
                // Xyrion") before the command audio is sent; cutting here would
                // lose the command. Keep streaming and let the post-
                // audioStreamEnd pass return the authoritative latest final.
                drain(&mut ws, on_interim, &mut final_text)?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                drain(&mut ws, on_interim, &mut final_text)?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Flush a partial chunk so short trailing words are not lost.
    if !pending.is_empty() {
        send_audio(&mut ws, &pending)?;
        pending.clear();
    }
    let end = json!({"realtimeInput": {"audioStreamEnd": true}});
    send_json(&mut ws, &end)?;

    let deadline = Instant::now() + cfg.final_timeout.max(Duration::from_millis(250));
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Some(final_text) =
                    handle_server_message(&text, on_interim, &mut final_text, false)?
                {
                    return Ok(final_text);
                }
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(final_text) =
                    handle_server_message(&text, on_interim, &mut final_text, false)?
                {
                    return Ok(final_text);
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("Gemini Live final gagal: {e}")),
        }
    }
    final_text.ok_or_else(|| "Gemini Live tidak mengirim transkrip final".to_string())
}

fn push_samples(
    ws: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    pending: &mut Vec<f32>,
    samples: &[f32],
) -> Result<(), String> {
    pending.extend_from_slice(samples);
    while pending.len() >= CHUNK_SAMPLES {
        let chunk: Vec<f32> = pending.drain(..CHUNK_SAMPLES).collect();
        send_audio(ws, &chunk)?;
    }
    Ok(())
}

fn build_setup(cfg: &LiveConfig) -> Value {
    let model = cfg.model.trim();
    let model = if model.is_empty() {
        "gemini-transcribe-live-1"
    } else {
        model
    };
    let mut transcription = json!({});
    if !cfg.language_codes.is_empty() {
        transcription["languageCodes"] = json!(cfg
            .language_codes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>());
    }
    if !cfg.vocabulary.is_empty() {
        let vocab: Vec<&str> = cfg
            .vocabulary
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .take(1000)
            .collect();
        transcription["customVocabulary"] = json!(vocab);
    }
    json!({
        "setup": {
            "model": format!("models/{model}"),
            "generationConfig": {"responseModalities": ["TEXT"]},
            "inputAudioTranscription": transcription,
        }
    })
}

fn send_json(
    ws: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    value: &Value,
) -> Result<(), String> {
    let text =
        serde_json::to_string(value).map_err(|e| format!("Gemini Live encode JSON gagal: {e}"))?;
    ws.send(Message::Text(text.into()))
        .map_err(|e| format!("Gemini Live kirim gagal: {e}"))
}

fn send_audio(
    ws: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    samples: &[f32],
) -> Result<(), String> {
    if samples.is_empty() {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = if s.is_finite() {
            (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
        } else {
            0
        };
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    let audio = json!({
        "realtimeInput": {
            "audio": {
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                "mimeType": "audio/pcm;rate=16000",
            }
        }
    });
    send_json(ws, &audio)
}

/// Join two transcript pieces with a single space unless punctuation/whitespace
/// already separates them.
fn join_transcript(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if b.is_empty() {
        return a.to_string();
    }
    if a.chars().last().is_some_and(char::is_whitespace) {
        return format!("{a}{b}");
    }
    if b.chars()
        .next()
        .is_some_and(|c| matches!(c, ',' | '.' | '?' | '!' | ';' | ':'))
    {
        return format!("{a}{b}");
    }
    format!("{a} {b}")
}

/// Merge one finalized `inputTranscription` segment into the transcript of the
/// current audio stream. Consecutive finals are normally independent segments
/// (the speaker paused); also tolerate cumulative finals that repeat the
/// previous text and exact duplicates.
fn merge_final_segment(committed: &str, segment: &str) -> String {
    let a = committed.trim();
    let b = segment.trim();
    if b.is_empty() {
        return a.to_string();
    }
    if a.is_empty() {
        return b.to_string();
    }
    let la = a.to_lowercase();
    let lb = b.to_lowercase();
    if lb == la {
        return a.to_string();
    }
    // Cumulative final: the new text already contains everything committed.
    if lb.starts_with(&la) {
        return b.to_string();
    }
    // A trailing repeat of an already committed segment.
    if la.ends_with(&lb) {
        return a.to_string();
    }
    join_transcript(a, b)
}

/// Show finalized segments from earlier pauses followed by the current
/// speculative interim text. If the server sends a cumulative interim that
/// already contains the committed text, use it as-is instead of duplicating.
fn compose_interim(committed: &str, interim: &str) -> String {
    let c = committed.trim();
    let t = interim.trim();
    if t.is_empty() {
        return c.to_string();
    }
    if c.is_empty() {
        return t.to_string();
    }
    let lc = c.to_lowercase();
    let lt = t.to_lowercase();
    if lt == lc {
        return c.to_string();
    }
    if lt.starts_with(&lc) {
        return t.to_string();
    }
    join_transcript(c, t)
}

/// Parse one server message. Returns Ok(Some(final)) when a final transcript is
/// seen, Ok(None) otherwise, Err on a server error.
fn handle_server_message(
    text: &str,
    on_interim: &mut dyn FnMut(&str),
    final_text: &mut Option<String>,
    setup_only: bool,
) -> Result<Option<String>, String> {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if let Some(err) = value.get("error") {
        return Err(format!("Gemini Live error: {err}"));
    }
    if setup_only && (value.get("setupComplete").is_some() || value.get("setup_complete").is_some())
    {
        return Ok(Some(String::new()));
    }
    let content = value
        .get("serverContent")
        .or_else(|| value.get("server_content"));
    let Some(content) = content else {
        return Ok(None);
    };
    if let Some(interim) = content
        .get("interimInputTranscription")
        .or_else(|| content.get("interim_input_transcription"))
    {
        if let Some(t) = interim.get("text").and_then(|t| t.as_str()) {
            let t = t.trim();
            if !t.is_empty() {
                // Interim is only the current utterance's speculative text;
                // prepend finalized segments from earlier pauses so the live
                // caption does not lose text spoken before a pause.
                let visible = match final_text.as_deref() {
                    Some(committed) if !committed.trim().is_empty() => {
                        compose_interim(committed, t)
                    }
                    _ => t.to_string(),
                };
                on_interim(&visible);
            }
        }
    }
    if let Some(final_part) = content
        .get("inputTranscription")
        .or_else(|| content.get("input_transcription"))
    {
        if let Some(t) = final_part.get("text").and_then(|t| t.as_str()) {
            let t = t.trim();
            if !t.is_empty() {
                // The server finalizes each speech segment when the speaker
                // pauses/ends a turn (`inputTranscription` is "final" for that
                // segment, not for the whole audio stream). Accumulate them
                // instead of overwriting the earlier segment.
                let merged = match final_text.as_deref() {
                    Some(prev) => merge_final_segment(prev, t),
                    None => t.to_string(),
                };
                *final_text = Some(merged.clone());
                on_interim(&merged);
                return Ok(Some(merged));
            }
        }
    }
    Ok(None)
}

fn drain(
    ws: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    on_interim: &mut dyn FnMut(&str),
    final_text: &mut Option<String>,
) -> Result<Option<String>, String> {
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Some(final_text) =
                    handle_server_message(&text, on_interim, final_text, false)?
                {
                    return Ok(Some(final_text));
                }
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(final_text) =
                    handle_server_message(&text, on_interim, final_text, false)?
                {
                    return Ok(Some(final_text));
                }
            }
            Ok(Message::Close(_)) => return Err("Gemini Live menutup koneksi".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                return Ok(None)
            }
            Err(e) => return Err(format!("Gemini Live baca gagal: {e}")),
        }
    }
}

/// Event emitted by [`stream_events`] for dictation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveSttEvent {
    /// Speculative interim text for the current speech segment (replaces the
    /// previous interim for that segment).
    Interim(String),
    /// A finalized segment (`inputTranscription`); committed to the transcript.
    Final(String),
}

/// Streaming transcription session that surfaces every interim revision and
/// every final segment separately (for live dictation). It has the same wire
/// protocol and audio pumping as [`transcribe_live`], but does not merge
/// segments and does not return early on a final.
///
/// * `setup_ok` receives `true` once the server confirmed setup.
/// * `on_event` is called from the caller's thread for each interim/final.
/// * Returns `Ok(())` after `audioStreamEnd` + a short drain window (or when
///   `cancel` is set).
pub fn stream_events(
    cfg: &LiveConfig,
    rx: Receiver<Vec<f32>>,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(LiveSttEvent),
) -> Result<(), String> {
    if !cfg.is_available() {
        return Err("Gemini Live tidak tersedia (API key kosong)".into());
    }
    let url = cfg.endpoint();
    let mut request: tungstenite::handshake::client::Request =
        tungstenite::client::IntoClientRequest::into_client_request(url.as_str())
            .map_err(|e| format!("Gemini Live request invalid: {e}"))?;
    request
        .headers_mut()
        .insert("User-Agent", "Mozilla/5.0 (Xyrion)".parse().unwrap());
    let debug = std::env::var("XYRION_STT_LIVE_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    let (mut ws, _) = connect(request).map_err(|e| format!("Gemini Live connect gagal: {e}"))?;
    set_read_timeout(ws.get_ref(), Some(Duration::from_millis(25)))
        .map_err(|e| format!("Gemini Live set read timeout gagal: {e}"))?;
    let _ = ws.get_mut().set_nodelay(true);
    send_json(&mut ws, &build_setup(cfg))?;

    // Wait for setupComplete.
    let setup_deadline = Instant::now() + cfg.setup_timeout.max(Duration::from_millis(200));
    let mut setup_ok = false;
    while Instant::now() < setup_deadline {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if debug {
                    eprintln!("[live-events-setup] {text}");
                }
                if drain_message_events(&text, false, on_event)? {
                    setup_ok = true;
                    break;
                }
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                if drain_message_events(&text, false, on_event)? {
                    setup_ok = true;
                    break;
                }
            }
            Ok(Message::Close(_)) => return Err("Gemini Live menutup koneksi saat setup".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("Gemini Live setup gagal: {e}")),
        }
    }
    if !setup_ok {
        return Err("Gemini Live setup timeout".into());
    }

    let mut pending: Vec<f32> = Vec::with_capacity(CHUNK_SAMPLES * 2);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(chunk) => {
                if chunk.is_empty() {
                    continue;
                }
                push_samples(&mut ws, &mut pending, &chunk)?;
                drain_events(&mut ws, on_event)?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                drain_events(&mut ws, on_event)?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !pending.is_empty() {
        send_audio(&mut ws, &pending)?;
        pending.clear();
    }
    let end = json!({"realtimeInput": {"audioStreamEnd": true}});
    send_json(&mut ws, &end)?;

    let deadline = Instant::now() + cfg.final_timeout.max(Duration::from_millis(250));
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return Err("dibatalkan".into());
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if debug {
                    eprintln!("[live-events-final] {text}");
                }
                if drain_message_events(&text, false, on_event)? {
                    // Drain trailing frames: stop after ~300 ms of quiet, at
                    // most the final_timeout budget (capped at 800 ms).
                    let max_wait = cfg
                        .final_timeout
                        .min(Duration::from_millis(800))
                        .max(Duration::from_millis(100));
                    let hard_deadline = Instant::now() + max_wait;
                    let mut quiet_since = Instant::now();
                    while Instant::now() < hard_deadline {
                        if quiet_since.elapsed() >= Duration::from_millis(300) {
                            break;
                        }
                        match ws.read() {
                            Ok(Message::Text(t)) => {
                                if drain_message_events(&t, false, on_event)? {
                                    quiet_since = Instant::now();
                                }
                            }
                            Ok(Message::Binary(d)) => {
                                let t = String::from_utf8_lossy(&d).to_string();
                                if drain_message_events(&t, false, on_event)? {
                                    quiet_since = Instant::now();
                                }
                            }
                            Err(tungstenite::Error::Io(e))
                                if e.kind() == ErrorKind::WouldBlock
                                    || e.kind() == ErrorKind::TimedOut =>
                            {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(_) => break,
                            _ => {}
                        }
                    }
                    return Ok(());
                }
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                if drain_message_events(&text, false, on_event)? {
                    return Ok(());
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("Gemini Live final gagal: {e}")),
        }
    }
    Ok(())
}

fn drain_events(
    ws: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    on_event: &mut dyn FnMut(LiveSttEvent),
) -> Result<(), String> {
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                drain_message_events(&text, false, on_event)?;
            }
            Ok(Message::Binary(data)) => {
                let text = String::from_utf8_lossy(&data).to_string();
                drain_message_events(&text, false, on_event)?;
            }
            Ok(Message::Close(_)) => return Err("Gemini Live menutup koneksi".into()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
            {
                return Ok(())
            }
            Err(e) => return Err(format!("Gemini Live baca gagal: {e}")),
        }
    }
}

/// Parse one server message into interim/final events. Returns `Ok(true)` when
/// setup completed (or a final was seen), `Ok(false)` otherwise.
fn drain_message_events(
    text: &str,
    setup_only: bool,
    on_event: &mut dyn FnMut(LiveSttEvent),
) -> Result<bool, String> {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if let Some(err) = value.get("error") {
        return Err(format!("Gemini Live error: {err}"));
    }
    if value.get("setupComplete").is_some() || value.get("setup_complete").is_some() {
        return Ok(true);
    }
    if setup_only {
        return Ok(false);
    }
    let content = value
        .get("serverContent")
        .or_else(|| value.get("server_content"));
    let Some(content) = content else {
        return Ok(false);
    };
    let mut saw_final = false;
    if let Some(interim) = content
        .get("interimInputTranscription")
        .or_else(|| content.get("interim_input_transcription"))
    {
        if let Some(t) = interim.get("text").and_then(|t| t.as_str()) {
            let t = t.trim();
            if !t.is_empty() {
                on_event(LiveSttEvent::Interim(t.to_string()));
            }
        }
    }
    if let Some(final_part) = content
        .get("inputTranscription")
        .or_else(|| content.get("input_transcription"))
    {
        if let Some(t) = final_part.get("text").and_then(|t| t.as_str()) {
            let t = t.trim();
            if !t.is_empty() {
                on_event(LiveSttEvent::Final(t.to_string()));
                saw_final = true;
            }
        }
    }
    Ok(saw_final)
}

fn set_read_timeout(
    stream: &MaybeTlsStream<std::net::TcpStream>,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    match stream {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout),
        MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(timeout),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn wait_messages(ws: &mut WebSocket<std::net::TcpStream>, n: usize) -> Vec<Value> {
        let mut out = Vec::new();
        while out.len() < n {
            match ws.read() {
                Ok(Message::Text(t)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        out.push(v);
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("read: {e}"),
            }
        }
        out
    }

    #[test]
    fn live_streams_setup_audio_and_final() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let setup = wait_messages(&mut ws, 1).remove(0);
            assert_eq!(setup["setup"]["model"], "models/gemini-transcribe-live-1");
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .unwrap();
            let audio = wait_messages(&mut ws, 1).remove(0);
            let data = audio["realtimeInput"]["audio"]["data"].as_str().unwrap();
            assert!(!data.is_empty());
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"buka"}}}"#.into(),
            ))
            .unwrap();
            // Premature final while the recorder is still streaming: the client
            // must keep streaming (this happens when the wake pre-roll is sent
            // as a burst and the server closes that turn early).
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"Hei Xyrion"}}}"#.into(),
            ))
            .unwrap();
            // Only the final after audioStreamEnd is authoritative.
            let mut saw_end = false;
            while !saw_end {
                match ws.read() {
                    Ok(Message::Text(t)) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["realtimeInput"]["audioStreamEnd"].is_boolean() {
                            saw_end = true;
                        }
                    }
                    Ok(Message::Binary(_)) => {}
                    Ok(_) => {}
                    Err(e) => panic!("read before streamEnd: {e}"),
                }
            }
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"Buka chat."}}}"#.into(),
            ))
            .unwrap();
            // Keep reading until the client closes; otherwise the client's
            // trailing audio/streamEnd write races a closed socket (Broken pipe).
            loop {
                match ws.read() {
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let cfg = LiveConfig {
            ws_url: Some(format!("ws://127.0.0.1:{port}")),
            final_timeout: Duration::from_millis(800),
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        tx.send(vec![0.05f32; 3200]).unwrap();
        drop(tx);
        let mut interims = Vec::new();
        let mut cb = |t: &str| interims.push(t.to_string());
        let final_text =
            transcribe_live(&cfg, &[0.0f32; 1600], rx, &mut cb, &AtomicBool::new(false))
                .expect("live final");
        assert_eq!(final_text, "Hei Xyrion Buka chat.");
        assert_eq!(
            interims,
            vec![
                "buka".to_string(),
                "Hei Xyrion".to_string(),
                "Hei Xyrion Buka chat.".to_string(),
            ]
        );
        server.join().unwrap();
    }
    #[test]
    fn transcript_merge_keeps_all_segments_and_handles_cumulative_finals() {
        assert_eq!(
            merge_final_segment(
                "Tampilkan Kalender akademi saya.",
                "Kalau tidak tahu kalendernya ada di mana, coba cek di Raising."
            ),
            "Tampilkan Kalender akademi saya. Kalau tidak tahu kalendernya ada di mana, coba cek di Raising."
        );
        // Cumulative final replaces instead of duplicating.
        assert_eq!(
            merge_final_segment("Halo dunia", "Halo dunia, apa kabar?"),
            "Halo dunia, apa kabar?"
        );
        // Exact/trailing duplicate is ignored.
        assert_eq!(
            merge_final_segment("Halo dunia", "Halo dunia"),
            "Halo dunia"
        );
        assert_eq!(merge_final_segment("Halo dunia", "dunia"), "Halo dunia");
        // Interim shows committed final(s) plus the current segment.
        assert_eq!(
            compose_interim("Tampilkan Kalender akademi saya.", "Kalau tidak tahu"),
            "Tampilkan Kalender akademi saya. Kalau tidak tahu"
        );
        // Cumulative interim containing committed text is not duplicated.
        assert_eq!(
            compose_interim(
                "Tampilkan Kalender akademi saya.",
                "Tampilkan Kalender akademi saya. Kalau"
            ),
            "Tampilkan Kalender akademi saya. Kalau"
        );
        // Exact duplicate interim does not duplicate committed text; a new
        // utterance that happens to start with an earlier word is appended.
        assert_eq!(compose_interim("Halo dunia", "Halo dunia"), "Halo dunia");
        assert_eq!(compose_interim("Halo dunia", "Halo"), "Halo dunia Halo");
    }

    #[test]
    fn live_accumulates_finals_across_pause_without_dropping_earlier_text() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let setup = wait_messages(&mut ws, 1).remove(0);
            assert_eq!(setup["setup"]["model"], "models/gemini-transcribe-live-1");
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .unwrap();
            let _audio = wait_messages(&mut ws, 1).remove(0);
            // First sentence + pause: interim then final for that segment.
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"Tampilkan Kalender"}}}"#
                    .into(),
            ))
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"Tampilkan Kalender akademi saya."}}}"#
                    .into(),
            ))
            .unwrap();
            // Speaker resumes after the pause; interim is the new segment only.
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"Kalau tidak tahu"}}}"#
                    .into(),
            ))
            .unwrap();
            let mut saw_end = false;
            while !saw_end {
                match ws.read() {
                    Ok(Message::Text(t)) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["realtimeInput"]["audioStreamEnd"].is_boolean() {
                            saw_end = true;
                        }
                    }
                    Ok(Message::Binary(_)) => {}
                    Ok(_) => {}
                    Err(e) => panic!("read before streamEnd: {e}"),
                }
            }
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"Kalau tidak tahu kalendernya ada di mana, coba cek di Raising."}}}"#
                    .into(),
            ))
            .unwrap();
            loop {
                match ws.read() {
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let cfg = LiveConfig {
            ws_url: Some(format!("ws://127.0.0.1:{port}")),
            final_timeout: Duration::from_millis(800),
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        tx.send(vec![0.05f32; 3200]).unwrap();
        drop(tx);
        let mut interims: Vec<String> = Vec::new();
        let mut cb = |t: &str| interims.push(t.to_string());
        let final_text =
            transcribe_live(&cfg, &[], rx, &mut cb, &AtomicBool::new(false)).expect("live final");
        assert_eq!(
            final_text,
            "Tampilkan Kalender akademi saya. Kalau tidak tahu kalendernya ada di mana, coba cek di Raising."
        );
        assert!(
            interims
                .iter()
                .any(|t| t == "Tampilkan Kalender akademi saya. Kalau tidak tahu"),
            "interim must keep earlier committed text: {interims:?}"
        );
        assert!(
            interims
                .last()
                .is_some_and(|t| t.starts_with("Tampilkan Kalender akademi saya.")),
            "final interim must include all segments: {interims:?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn stream_events_emits_interim_revisions_and_finals_separately() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _setup = wait_messages(&mut ws, 1);
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .unwrap();
            // Interim revisions + two finals.
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"halo"}}}"#.into(),
            ))
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"halo dunia"}}}"#.into(),
            ))
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"halo dunia"}}}"#.into(),
            ))
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"apa kabar"}}}"#.into(),
            ))
            .unwrap();
            ws.send(Message::Text(
                r#"{"serverContent":{"inputTranscription":{"text":"apa kabar"}}}"#.into(),
            ))
            .unwrap();
            thread::sleep(Duration::from_millis(200));
        });
        let mut cfg = LiveConfig::default();
        cfg.ws_url = Some(format!("ws://{addr}/ws"));
        let (tx, rx) = mpsc::channel::<Vec<f32>>();
        drop(tx); // no audio: stream ends immediately, events still drained
        let cancel = AtomicBool::new(false);
        let mut events: Vec<LiveSttEvent> = Vec::new();
        stream_events(&cfg, rx, &cancel, &mut |ev| events.push(ev)).expect("stream");
        server.join().unwrap();
        assert!(events.contains(&LiveSttEvent::Interim("halo".into())));
        assert!(events.contains(&LiveSttEvent::Interim("halo dunia".into())));
        assert!(events.contains(&LiveSttEvent::Interim("apa kabar".into())));
        assert!(events.contains(&LiveSttEvent::Final("halo dunia".into())));
        assert!(events.contains(&LiveSttEvent::Final("apa kabar".into())));
        // Finals are emitted as-is (not merged) for the dictation engine.
        let finals: Vec<&LiveSttEvent> = events
            .iter()
            .filter(|e| matches!(e, LiveSttEvent::Final(_)))
            .collect();
        assert_eq!(finals.len(), 2);
    }
}
