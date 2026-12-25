//! Turn orchestration for the Live brain.
//!
//! The engine owns everything that must not block the worker: the WebSocket
//! session, the streaming speaker, keepalives and reconnects. The worker talks to
//! it through two channels:
//!
//! ```text
//! worker ──LiveCmd──► engine thread ──LiveEvent──► worker
//! ```
//!
//! A conversational turn looks like this:
//!
//! 1. worker: `BeginTurn` (voice) or `TextTurn("…")`
//! 2. worker: `Audio(samples)` … `AudioEnd` (voice turns; the recording thread
//!    feeds 16 kHz mono chunks so the model starts listening before the user
//!    stops speaking)
//! 3. engine: forwards transcripts and audio to the UI/speaker
//! 4. engine: `ToolCalls(…)` → worker executes them (it owns the tool
//!    implementations) → `ToolResponse` → engine sends it to Gemini
//! 5. engine: `TurnDone` once the model finished and the audio drained
//!
//! Tool execution stays in the worker on purpose: the tool implementations need
//! `&mut Worker` (config, DB, skills, MCP, confirmations), so the engine only
//! routes structured requests.

use crate::config::LiveConfig;
use crate::live::session::{
    LiveMessage, LiveSession, LiveSessionConfig, LiveToolCall, LiveToolResponse,
};
use crate::live::speaker::{LiveSpeaker, PlaybackSummary};
use crate::live::tools;
use crate::state::Shared;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the engine thread wakes up to poll the socket and the command
/// channel. 25 ms matches the STT/immediate-cancel cadence used elsewhere.
const POLL_TICK: Duration = Duration::from_millis(25);
/// Auto reconnects attempted after an unexpected close before giving up.
const MAX_RECONNECTS: u32 = 2;
/// Grace after a mid-turn phase `turnComplete` (see `pending_phase_end`):
/// a further tool call or content within this window cancels the pending
/// finish; on expiry the turn is finalized.
const PHASE_END_GRACE: Duration = Duration::from_millis(1200);

/// Commands the worker sends to the engine.
#[derive(Debug)]
pub enum LiveCmd {
    /// Prepare a new conversational turn (voice path).
    BeginTurn {
        heard_audio: Arc<AtomicBool>,
        first_audio_ms: Arc<AtomicU64>,
    },
    /// One chunk of 16 kHz mono microphone audio.
    Audio(Vec<f32>),
    /// End of the spoken utterance.
    AudioEnd,
    /// A typed chat turn.
    TextTurn(String),
    /// A typed chat turn with a screenshot part first (image, then text).
    TextTurnImage {
        text: String,
        mime: String,
        data: Vec<u8>,
    },
    /// An incremental image-only turn (voice turns: the automatic turn-start
    /// screenshot, sent without completing the turn so streamed audio stays
    /// part of the same turn).
    Image {
        mime: String,
        data: Vec<u8>,
        /// Optional screen-context text part (dimensions/window/cursor)
        /// riding with the image in the same incremental turn.
        caption: Option<String>,
    },
    /// Result of a tool the model asked for.
    ToolResponse(Vec<ToolReply>),
    /// Barge-in / Stop: stop audio and drop the rest of this turn.
    Interrupt,
    /// Refresh the system instruction (time/memory/inbox changed).
    ContextUpdate(String),
    /// Reconnect if the exposed toolset changed (skill/MCP added or removed).
    Refresh { fingerprint: u64 },
    /// Shut the engine down (session closed, thread exits).
    Shutdown,
}

/// One tool result going back to Gemini.
#[derive(Clone, Debug)]
pub struct ToolReply {
    pub id: String,
    pub name: String,
    pub result: String,
    /// Optional inline images (mime, raw bytes), used by screen-reading tools.
    pub images: Vec<(String, Vec<u8>)>,
    /// "INTERRUPT" | "WHEN_IDLE" | "SILENT" for NON_BLOCKING tools.
    pub scheduling: Option<String>,
}

/// Events the engine reports to the worker/UI.
#[derive(Debug)]
pub enum LiveEvent {
    /// Session handshake finished.
    Ready { setup_ms: u64 },
    /// The user's speech, transcribed by the model.
    UserTranscript(String),
    /// Assistant speech as it is generated (for the orb caption / chat).
    AssistantText(String),
    /// The model asked for tools; the worker must answer with `ToolResponse`.
    ToolCalls(Vec<LiveToolCall>),
    /// The model cancelled pending tool calls because the user interrupted.
    ToolCancelled(Vec<String>),
    /// Playback must stop now (barge-in).
    Interrupted,
    /// Turn finished; carries the final assistant transcript and playback stats.
    TurnDone {
        text: String,
        playback: PlaybackSummary,
    },
    /// Session is going away; the engine will reconnect on the next turn.
    Reconnecting { reason: String },
    /// Unrecoverable failure for this turn (worker may fall back to the API).
    Failed(String),
}

/// Worker-facing handle. Cheap to clone? No — single owner, moved into the worker.
pub struct LiveHandle {
    cmd_tx: Sender<LiveCmd>,
    evt_rx: Receiver<LiveEvent>,
    join: Option<std::thread::JoinHandle<()>>,
    /// True once the model produced audible audio in the current turn.
    heard_audio: Arc<AtomicBool>,
    first_audio_ms: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    fingerprint: u64,
    setup_ms: u64,
}

impl LiveHandle {
    /// Spawn the engine thread and wait (bounded) for the session handshake.
    ///
    /// `cfg` is captured once: the engine re-reads the config for every
    /// reconnect so a Settings change (voice/model) is picked up then.
    pub fn spawn(
        shared: Shared,
        live_cfg: LiveConfig,
        voice_cfg: crate::config::VoiceConfig,
        prompt: String,
        decls: Vec<serde_json::Value>,
        history: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<LiveCmd>();
        let (evt_tx, evt_rx) = std::sync::mpsc::channel::<LiveEvent>();
        let heard_audio = Arc::new(AtomicBool::new(false));
        let first_audio_ms = Arc::new(AtomicU64::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let fingerprint = tools::fingerprint(&decls);

        let setup_shared = shared.clone();
        let setup_heard = heard_audio.clone();
        let setup_first = first_audio_ms.clone();
        let setup_alive = alive.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u64, String>>();

        let join = std::thread::Builder::new()
            .name("xyrion-live".into())
            .spawn(move || {
                let mut engine = Engine {
                    shared: setup_shared,
                    live_cfg,
                    voice_cfg,
                    prompt,
                    decls,
                    history,
                    session: None,
                    handle: None,
                    speaker: None,
                    heard_audio: setup_heard,
                    first_audio_ms: setup_first,
                    alive: setup_alive,
                    evt_tx,
                    turn_text: String::new(),
                    phase_text: String::new(),
                    turn_user_text: String::new(),
                    turn_active: false,
                    tool_pending: false,
                    awaiting_answer: false,
                    tool_phase_end_seen: false,
                    empty_answer_since: None,
                    saw_tool_call: false,
                    phase_had_content: false,
                    pending_phase_end: None,
                    audio_failed: false,
                    pending_tool_since: None,
                    last_activity: Instant::now(),
                    connects: 0,
                    reconnects: 0,
                };
                match engine.open_session() {
                    Ok(setup_ms) => {
                        let _ = ready_tx.send(Ok(setup_ms));
                        engine.run(cmd_rx);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        engine.alive.store(false, Ordering::SeqCst);
                    }
                }
            })
            .map_err(|e| format!("gagal membuat thread Live: {e}"))?;

        match ready_rx.recv_timeout(timeout + Duration::from_secs(2)) {
            Ok(Ok(setup_ms)) => Ok(Self {
                cmd_tx,
                evt_rx,
                join: Some(join),
                heard_audio,
                first_audio_ms,
                alive,
                fingerprint,
                setup_ms,
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                // Thread is stuck connecting; tell it to stop and report.
                let _ = cmd_tx.send(LiveCmd::Shutdown);
                Err("Live: batas waktu menyiapkan sesi".into())
            }
        }
    }

    pub fn setup_ms(&self) -> u64 {
        self.setup_ms
    }

    /// Cloneable command sender so a recording thread can stream audio without
    /// taking ownership of the handle (the worker still owns event polling).
    pub fn command_sender(&self) -> Sender<LiveCmd> {
        self.cmd_tx.clone()
    }

    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// True once audible audio arrived in the current turn.
    pub fn heard_audio(&self) -> bool {
        self.heard_audio.load(Ordering::SeqCst)
    }

    pub fn first_audio_ms(&self) -> u64 {
        self.first_audio_ms.load(Ordering::SeqCst)
    }

    pub fn begin_turn(&mut self) -> Result<(), String> {
        self.heard_audio.store(false, Ordering::SeqCst);
        self.first_audio_ms.store(0, Ordering::SeqCst);
        self.send(LiveCmd::BeginTurn {
            heard_audio: self.heard_audio.clone(),
            first_audio_ms: self.first_audio_ms.clone(),
        })
    }

    pub fn send_audio(&mut self, samples: &[f32]) -> Result<(), String> {
        self.send(LiveCmd::Audio(samples.to_vec()))
    }

    pub fn end_audio(&mut self) -> Result<(), String> {
        self.send(LiveCmd::AudioEnd)
    }

    pub fn text_turn(&mut self, text: &str) -> Result<(), String> {
        self.send(LiveCmd::TextTurn(text.to_string()))
    }

    /// Typed turn carrying a screenshot (image part first, then the text).
    pub fn text_turn_with_image(
        &mut self,
        text: &str,
        mime: &str,
        data: &[u8],
    ) -> Result<(), String> {
        self.send(LiveCmd::TextTurnImage {
            text: text.to_string(),
            mime: mime.to_string(),
            data: data.to_vec(),
        })
    }

    /// Incremental image-only turn (turn-start screenshot during a voice turn).
    pub fn send_image(
        &mut self,
        mime: &str,
        data: &[u8],
        caption: Option<&str>,
    ) -> Result<(), String> {
        self.send(LiveCmd::Image {
            mime: mime.to_string(),
            data: data.to_vec(),
            caption: caption.map(str::to_string),
        })
    }

    pub fn tool_response(&mut self, replies: Vec<ToolReply>) -> Result<(), String> {
        self.send(LiveCmd::ToolResponse(replies))
    }

    pub fn interrupt(&mut self) -> Result<(), String> {
        self.send(LiveCmd::Interrupt)
    }

    pub fn context_update(&mut self, instruction: &str) -> Result<(), String> {
        self.send(LiveCmd::ContextUpdate(instruction.to_string()))
    }

    /// Reconnect with fresh tool declarations if the exposed toolset changed.
    ///
    /// Returns `true` when a reconnect was requested.
    pub fn refresh_tools(&mut self, decls: &[serde_json::Value]) -> Result<bool, String> {
        let fingerprint = tools::fingerprint(decls);
        if fingerprint == self.fingerprint {
            return Ok(false);
        }
        self.fingerprint = fingerprint;
        self.send(LiveCmd::Refresh { fingerprint })?;
        Ok(true)
    }

    /// Next event, waiting at most `timeout`. `None` = nothing happened yet.
    pub fn next_event(&self, timeout: Duration) -> Option<LiveEvent> {
        match self.evt_rx.recv_timeout(timeout) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                // Engine thread ended: surface a failure once so the caller can
                // fall back instead of hanging.
                Some(LiveEvent::Failed("mesin Live berhenti".into()))
            }
        }
    }

    fn send(&self, cmd: LiveCmd) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "mesin Live sudah berhenti (channel tertutup)".to_string())
    }
}

impl Drop for LiveHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(LiveCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.alive.store(false, Ordering::SeqCst);
    }
}

/// Engine thread state.
struct Engine {
    shared: Shared,
    live_cfg: LiveConfig,
    voice_cfg: crate::config::VoiceConfig,
    prompt: String,
    decls: Vec<serde_json::Value>,
    history: Vec<(String, String)>,
    session: Option<LiveSession>,
    handle: Option<String>,
    speaker: Option<LiveSpeaker>,
    heard_audio: Arc<AtomicBool>,
    first_audio_ms: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    evt_tx: Sender<LiveEvent>,
    turn_text: String,
    /// Transcript of the CURRENT phase only (since the last tool call).
    /// Narration spoken between tool rounds lands here too, but a tool call
    /// clears it: the chat reply is the final phase's words, not every
    /// per-round confirmation concatenated (the repetition complaint).
    /// `turn_text` keeps the whole-turn accumulation for interim display.
    phase_text: String,
    turn_user_text: String,
    turn_active: bool,
    /// A `toolCall` was received and its `toolResponse` has not been sent yet.
    tool_pending: bool,
    /// A `toolResponse` was sent and no model content (audio, transcript or a
    /// new tool call) has arrived since. The server closes the *tool-call
    /// phase* with its own `turnComplete` before it starts the answer phase
    /// (measured: toolCall → turnComplete → toolResponse → audio/transcript →
    /// turnComplete; the phase-1 marker can even arrive before we send the
    /// response). Only a `turnComplete` with no open tool phase ends the turn.
    ///
    /// Multi-round turns complicate that rule (measured): after a tool
    /// answer the model may speak narration and *then* call another tool
    /// (toolCall → turnComplete → audio/transcript narration → turnComplete →
    /// toolCall → … → final audio → turnComplete). The first narration chunk
    /// clears `awaiting_answer` via `content_arrived`, so at the narration
    /// phase's `turnComplete` neither `tool_pending` nor `awaiting_answer`
    /// is set — yet the turn is not over. At such a marker we cannot yet
    /// know whether another tool call follows, so when `saw_tool_call` is
    /// set the marker only arms the `pending_phase_end` grace instead of
    /// finishing the turn.
    awaiting_answer: bool,
    /// A tool-phase `turnComplete` was seen. When the answer phase then stays
    /// silent, `empty_answer_since` bounds the wait so a missing answer can
    /// never hang the worker.
    tool_phase_end_seen: bool,
    empty_answer_since: Option<Instant>,
    /// A tool call happened at some point in this turn. Set on `ToolCalls`,
    /// cleared on turn begin/text/interrupt/finish. Unlike `tool_pending`
    /// and `awaiting_answer` it survives narration segments, which is what
    /// lets a mid-turn phase `turnComplete` be told apart from a plain
    /// no-tool turn end.
    saw_tool_call: bool,
    /// Model content (audio/transcript) arrived in the current phase. Set by
    /// `content_arrived`, cleared when a new tool phase starts (`ToolCalls`
    /// and the `ToolResponse` command).
    phase_had_content: bool,
    /// A mid-turn phase `turnComplete` was seen while `saw_tool_call` was
    /// set. A further tool call or content within `PHASE_END_GRACE` cancels
    /// it (new phase started, not the final end); `housekeeping` finalizes
    /// the turn on expiry.
    pending_phase_end: Option<Instant>,
    /// Set once audio playback fails (no output device): skip later chunks and
    /// log once instead of retrying the device for every 100 ms packet.
    audio_failed: bool,
    pending_tool_since: Option<Instant>,
    last_activity: Instant,
    connects: u32,
    reconnects: u32,
}

/// Append a transcript chunk, inserting a space at chunk boundaries that
/// would otherwise glue sentences together (".Tautan").

/// Collapse exact-duplicate consecutive sentences in the final chat text
/// (the model sometimes speaks the same confirmation twice inside one
/// generation) and normalize spaceless joins ("...overlay.Menu...") to a
/// single space. A '.' only counts as a sentence boundary when followed by
/// whitespace, end-of-text, or an uppercase letter, so decimals survive.
pub(crate) fn dedupe_sentences(text: &str) -> String {
    let mut sentences: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        cur.push(c);
        if c == '.' {
            let next = chars.get(i + 1);
            let boundary = match next {
                None => true,
                Some(n) => n.is_whitespace() || n.is_uppercase(),
            };
            if boundary {
                sentences.push(std::mem::take(&mut cur));
            }
        }
    }
    if !cur.trim().is_empty() {
        sentences.push(cur);
    }
    // Global dedupe, not just consecutive: the model also restates a
    // confirmation after an intervening sentence (A B A). First wins.
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for sent in sentences {
        let trimmed = sent.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(trimmed.to_string());
    }
    out.join(" ")
}

fn push_spaced(buf: &mut String, chunk: &str) {
    if !buf.is_empty()
        && !buf.ends_with(|c: char| c.is_whitespace())
        && !chunk.starts_with(|c: char| c.is_whitespace())
    {
        buf.push(' ');
    }
    buf.push_str(chunk);
}

impl Engine {
    fn session_config(&self) -> LiveSessionConfig {
        LiveSessionConfig {
            api_key: self.live_cfg.resolved_api_key(&self.voice_cfg),
            model: self.live_cfg.model.clone(),
            voice: self.live_cfg.voice.clone(),
            language_code: self.live_cfg.language_code.clone(),
            thinking_level: self.live_cfg.thinking_level.clone(),
            system_instruction: self.prompt.clone(),
            tools: self.decls.clone(),
            context_tokens: self.live_cfg.context_tokens,
            history_turns: self.live_cfg.history_turns,
            // `XYRION_LIVE_WS_URL` points the engine at a mock/proxy endpoint
            // (same convention as `XYRION_STT_*_BASE_URL`); unset in normal use.
            ws_url: std::env::var("XYRION_LIVE_WS_URL")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            setup_timeout: Duration::from_secs(10),
        }
    }

    fn open_session(&mut self) -> Result<u64, String> {
        let cfg = self.session_config();
        if cfg.api_key.trim().is_empty() && cfg.ws_url.is_none() {
            return Err("Live: API key Gemini belum diisi".into());
        }
        let started = Instant::now();
        let mut session = match self.handle.as_deref() {
            Some(handle) => LiveSession::resume(cfg, handle)?,
            None => LiveSession::connect(cfg)?,
        };
        // Seed recent conversation on a cold start so the user does not have to
        // repeat themselves. A resumed session already carries its history.
        if self.handle.is_none() && !self.history.is_empty() {
            let limit = self.live_cfg.history_turns.max(1);
            let start = self.history.len().saturating_sub(limit);
            let seed = self.history[start..].to_vec();
            if let Err(e) = session.send_history(&seed) {
                eprintln!("xyrion live: gagal mengirim riwayat awal: {e}");
            }
        }
        let setup_ms = started.elapsed().as_millis() as u64;
        self.session = Some(session);
        self.connects += 1;
        self.last_activity = Instant::now();
        Ok(setup_ms)
    }

    fn reconnect(&mut self) -> Result<(), String> {
        self.session = None;
        self.history = Vec::new(); // resumption keeps the real history
        self.reconnects += 1;
        if self.reconnects > MAX_RECONNECTS {
            return Err("Live: terlalu banyak reconnect gagal".into());
        }
        self.open_session().map(|_| ())
    }

    fn emit(&self, event: LiveEvent) {
        let _ = self.evt_tx.send(event);
    }

    fn run(&mut self, cmd_rx: Receiver<LiveCmd>) {
        loop {
            // 1) Commands first: they are cheap and latency-sensitive.
            match cmd_rx.recv_timeout(POLL_TICK) {
                Ok(LiveCmd::Shutdown) => break,
                Ok(cmd) => {
                    if let Err(e) = self.handle_cmd(cmd) {
                        self.emit(LiveEvent::Failed(e));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // 2) Drain server messages.
            if let Err(e) = self.pump() {
                self.emit(LiveEvent::Failed(e));
                break;
            }
            // 3) Housekeeping: idle close + keepalive while a tool is pending.
            self.housekeeping();
        }
        if let Some(mut session) = self.session.take() {
            session.close();
        }
        self.alive.store(false, Ordering::SeqCst);
    }

    fn handle_cmd(&mut self, cmd: LiveCmd) -> Result<(), String> {
        match cmd {
            LiveCmd::Shutdown => Ok(()),
            LiveCmd::BeginTurn {
                heard_audio,
                first_audio_ms,
            } => {
                self.heard_audio = heard_audio;
                self.first_audio_ms = first_audio_ms;
                self.turn_text.clear();
                self.phase_text.clear();
                self.turn_user_text.clear();
                self.turn_active = true;
                self.tool_pending = false;
                self.awaiting_answer = false;
                self.tool_phase_end_seen = false;
                self.empty_answer_since = None;
                self.saw_tool_call = false;
                self.phase_had_content = false;
                self.pending_phase_end = None;
                self.audio_failed = false;
                self.pending_tool_since = None;
                self.speaker = Some(LiveSpeaker::new(&self.shared));
                self.last_activity = Instant::now();
                self.ensure_session()?;
                Ok(())
            }
            LiveCmd::Audio(samples) => {
                let Some(session) = self.session.as_mut() else {
                    return Ok(());
                };
                session.send_audio(&samples)?;
                self.last_activity = Instant::now();
                Ok(())
            }
            LiveCmd::AudioEnd => {
                if let Some(session) = self.session.as_mut() {
                    session.send_audio_end()?;
                }
                self.last_activity = Instant::now();
                Ok(())
            }
            LiveCmd::TextTurn(text) => {
                self.turn_text.clear();
                self.phase_text.clear();
                self.turn_user_text = text.clone();
                self.turn_active = true;
                self.tool_pending = false;
                self.awaiting_answer = false;
                self.tool_phase_end_seen = false;
                self.empty_answer_since = None;
                self.saw_tool_call = false;
                self.phase_had_content = false;
                self.pending_phase_end = None;
                self.audio_failed = false;
                self.pending_tool_since = None;
                self.speaker = Some(LiveSpeaker::new(&self.shared));
                self.last_activity = Instant::now();
                self.ensure_session()?;
                if let Some(session) = self.session.as_mut() {
                    session.send_text(&text)?;
                }
                Ok(())
            }
            LiveCmd::TextTurnImage { text, mime, data } => {
                self.turn_text.clear();
                self.phase_text.clear();
                self.turn_user_text = text.clone();
                self.turn_active = true;
                self.tool_pending = false;
                self.awaiting_answer = false;
                self.tool_phase_end_seen = false;
                self.empty_answer_since = None;
                self.saw_tool_call = false;
                self.phase_had_content = false;
                self.pending_phase_end = None;
                self.audio_failed = false;
                self.pending_tool_since = None;
                self.speaker = Some(LiveSpeaker::new(&self.shared));
                self.last_activity = Instant::now();
                self.ensure_session()?;
                if let Some(session) = self.session.as_mut() {
                    session.send_text_with_image(&text, &mime, &data)?;
                }
                Ok(())
            }
            LiveCmd::Image {
                mime,
                data,
                caption,
            } => {
                // Incremental context for the current voice turn (or a warm
                // session): never completes the turn, never disturbs phase
                // state — the audio that follows answers in its context.
                if let Some(session) = self.session.as_mut() {
                    session.send_image_turn(&mime, &data, caption.as_deref())?;
                    self.last_activity = Instant::now();
                }
                Ok(())
            }
            LiveCmd::ToolResponse(replies) => {
                let responses: Vec<LiveToolResponse> = replies
                    .into_iter()
                    .map(|reply| LiveToolResponse {
                        id: reply.id,
                        name: reply.name,
                        result: reply.result,
                        images: reply.images,
                        scheduling: reply.scheduling,
                    })
                    .collect();
                if let Some(session) = self.session.as_mut() {
                    session.send_tool_response(&responses)?;
                }
                // The server may already have closed the tool-call phase (its
                // bare turnComplete can arrive before this response is sent), or
                // it closes it right after; either way the answer follows and
                // must not be cut short. Start the silence grace only if the
                // phase marker was already seen.
                self.tool_pending = false;
                self.awaiting_answer = true;
                self.phase_had_content = false;
                if self.tool_phase_end_seen {
                    self.empty_answer_since = Some(Instant::now());
                }
                self.pending_tool_since = None;
                self.last_activity = Instant::now();
                Ok(())
            }
            LiveCmd::Interrupt => {
                if let Some(speaker) = self.speaker.as_mut() {
                    speaker.stop(&self.shared);
                }
                self.turn_active = false;
                self.tool_pending = false;
                self.awaiting_answer = false;
                self.tool_phase_end_seen = false;
                self.empty_answer_since = None;
                self.saw_tool_call = false;
                self.phase_had_content = false;
                self.pending_phase_end = None;
                self.pending_tool_since = None;
                self.last_activity = Instant::now();
                Ok(())
            }
            LiveCmd::ContextUpdate(text) => {
                if let Some(session) = self.session.as_mut() {
                    session.send_context_update(&text)?;
                }
                Ok(())
            }
            LiveCmd::Refresh { fingerprint } => {
                // Tool set changed: Live fixes tools at setup, so reconnect with
                // the resumption handle to keep the conversation.
                eprintln!("xyrion live: toolset berubah (fingerprint {fingerprint:016x}), menyambung ulang");
                self.reconnects = 0;
                self.reconnect()
            }
        }
    }

    fn ensure_session(&mut self) -> Result<(), String> {
        if self.session.is_some() {
            return Ok(());
        }
        self.reconnects = 0;
        self.open_session().map(|_| ())?;
        self.emit(LiveEvent::Ready { setup_ms: 0 });
        Ok(())
    }

    /// Read every available server message and react to it.
    fn pump(&mut self) -> Result<(), String> {
        if self.session.is_none() {
            return Ok(());
        }
        loop {
            let message = match self
                .session
                .as_mut()
                .expect("dipastikan ada di atas")
                .poll()
            {
                Ok(Some(message)) => message,
                Ok(None) => return Ok(()),
                Err(e) => {
                    // A close invalidates the session; keep the handle for resume.
                    self.handle = self
                        .session
                        .as_ref()
                        .and_then(|s| s.handle())
                        .map(|h| h.to_string());
                    self.session = None;
                    self.emit(LiveEvent::Reconnecting { reason: e.clone() });
                    return Err(e);
                }
            };
            if std::env::var("XYRION_LIVE_DEBUG")
                .map(|v| !v.is_empty() && v != "0")
                .unwrap_or(false)
            {
                eprintln!(
                    "xyrion live dbg: {:?} pending={} awaiting={} saw_tool={} phase_content={} phase_end_pending={} active={} text_len={}",
                    live_message_tag(&message),
                    self.tool_pending,
                    self.awaiting_answer,
                    self.saw_tool_call,
                    self.phase_had_content,
                    self.pending_phase_end.is_some(),
                    self.turn_active,
                    self.turn_text.chars().count()
                );
            }
            match message {
                LiveMessage::SetupComplete => {}
                LiveMessage::UserText(text) => {
                    self.turn_user_text.push_str(&text);
                    self.content_arrived();
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::UserTranscript(text));
                }
                LiveMessage::AssistantText(text) => {
                    push_spaced(&mut self.turn_text, &text);
                    push_spaced(&mut self.phase_text, &text);
                    self.content_arrived();
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::AssistantText(text));
                }
                LiveMessage::Audio(samples) => {
                    self.last_activity = Instant::now();
                    // Orphan audio after `finish_turn`: the retained speaker
                    // would reopen a player per round and replay later
                    // rounds as a loop. Playback only while the turn lives.
                    if !self.turn_active {
                        continue;
                    }
                    self.content_arrived();
                    // Audio playback failure must not stop event processing: the
                    // turn still has a transcript to save (e.g. headless output
                    // device). Log once per turn, then keep draining events.
                    if self.audio_failed {
                        continue;
                    }
                    if let Some(speaker) = self.speaker.as_mut() {
                        let raw_len = samples.len() * 2;
                        if let Err(e) = speaker.push(&samples, raw_len, &self.shared) {
                            eprintln!("xyrion live: gagal memutar audio: {e}");
                            self.audio_failed = true;
                            continue;
                        }
                        if speaker.heard_audio() {
                            self.heard_audio.store(true, Ordering::SeqCst);
                            if let Some(ms) = speaker.first_audio_ms() {
                                let previous = self.first_audio_ms.load(Ordering::SeqCst);
                                if previous == 0 {
                                    self.first_audio_ms.store(ms, Ordering::SeqCst);
                                }
                            }
                        }
                    }
                }
                LiveMessage::ToolCalls(calls) => {
                    // What was spoken before this tool call was per-round
                    // narration; the chat reply keeps only the final phase.
                    self.phase_text.clear();
                    self.saw_tool_call = true;
                    self.tool_pending = true;
                    self.awaiting_answer = false;
                    self.phase_had_content = false;
                    self.pending_phase_end = None;
                    self.tool_phase_end_seen = false;
                    self.empty_answer_since = None;
                    self.pending_tool_since = Some(Instant::now());
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::ToolCalls(calls));
                }
                LiveMessage::ToolCallCancelled(ids) => {
                    self.tool_pending = false;
                    self.pending_tool_since = None;
                    self.emit(LiveEvent::ToolCancelled(ids));
                }
                LiveMessage::Interrupted => {
                    if let Some(speaker) = self.speaker.as_mut() {
                        speaker.stop(&self.shared);
                    }
                    self.tool_pending = false;
                    self.awaiting_answer = false;
                    self.tool_phase_end_seen = false;
                    self.empty_answer_since = None;
                    self.saw_tool_call = false;
                    self.phase_had_content = false;
                    self.pending_phase_end = None;
                    self.pending_tool_since = None;
                    self.emit(LiveEvent::Interrupted);
                }
                // `generationComplete` only means "this response finished
                // generating"; the turn is not over until `turnComplete`.
                LiveMessage::GenerationComplete => {
                    self.last_activity = Instant::now();
                }
                LiveMessage::TurnComplete => {
                    if self.tool_pending || self.awaiting_answer {
                        // End of a tool-call phase, not of the user's turn: the
                        // tool response / answer (audio + transcript) comes next.
                        self.tool_phase_end_seen = true;
                        if self.awaiting_answer {
                            self.empty_answer_since = Some(Instant::now());
                        }
                        self.last_activity = Instant::now();
                        continue;
                    }
                    if self.saw_tool_call {
                        // End of a narration phase between tool rounds — or of
                        // the final answer. At this marker we cannot yet know
                        // whether another tool call follows (the narration
                        // already cleared `awaiting_answer`), so do not finish
                        // here: arm the grace timer. A further tool call
                        // (`ToolCalls`) or content (`content_arrived`) inside
                        // the window cancels it; expiry in `housekeeping`
                        // finalizes the turn.
                        self.pending_phase_end = Some(Instant::now());
                        self.last_activity = Instant::now();
                        continue;
                    }
                    self.finish_turn();
                }
                LiveMessage::GoAway { time_left_ms } => {
                    self.emit(LiveEvent::Reconnecting {
                        reason: format!("server goAway ({time_left_ms} ms tersisa)"),
                    });
                    self.handle = self
                        .session
                        .as_ref()
                        .and_then(|s| s.handle())
                        .map(|h| h.to_string());
                    self.session = None;
                    return Ok(());
                }
                LiveMessage::ResumptionHandle(handle) => {
                    self.handle = Some(handle);
                }
                LiveMessage::Other(_) => {}
            }
        }
    }

    /// Any model content (audio, transcript, new tool call) means the answer
    /// phase has started: a tool-phase `turnComplete` seen before it was not
    /// the end of the turn. New content also cancels a pending mid-turn
    /// phase-end grace — a new phase started, so the previous phase-end was
    /// not the final one.
    fn content_arrived(&mut self) {
        self.awaiting_answer = false;
        self.tool_phase_end_seen = false;
        self.empty_answer_since = None;
        self.phase_had_content = true;
        self.pending_phase_end = None;
    }

    /// Finalize the current user turn: flush playback and emit `TurnDone`.
    fn finish_turn(&mut self) {
        let playback = match self.speaker.as_mut() {
            Some(speaker) => speaker.finish(&self.shared),
            None => PlaybackSummary::default(),
        };
        // Drop the speaker with the turn: retaining it would reopen a player
        // for orphan audio of a later round and replay it as a loop.
        self.speaker = None;
        let full_text = std::mem::take(&mut self.turn_text);
        let phase_text = std::mem::take(&mut self.phase_text);
        let text = if self.saw_tool_call && !phase_text.trim().is_empty() {
            phase_text
        } else {
            full_text
        };
        let text = dedupe_sentences(&text);
        self.tool_pending = false;
        self.awaiting_answer = false;
        self.tool_phase_end_seen = false;
        self.empty_answer_since = None;
        self.saw_tool_call = false;
        self.phase_had_content = false;
        self.pending_phase_end = None;
        self.pending_tool_since = None;
        if self.turn_active {
            self.turn_active = false;
            self.emit(LiveEvent::TurnDone { text, playback });
        }
    }

    fn housekeeping(&mut self) {
        let idle = self.last_activity.elapsed();
        // A tool-phase turnComplete was followed by no answer content at all:
        // finalize after a short grace so an empty answer cannot hang the
        // worker's turn loop (the worker then falls back to tool summaries).
        if self.turn_active {
            // Mid-turn phase end (narration between tool rounds, or the
            // final answer after a tool call) with no further tool call or
            // content inside the grace: the turn really is over.
            if let Some(since) = self.pending_phase_end {
                if since.elapsed() >= PHASE_END_GRACE {
                    self.finish_turn();
                }
            } else if !self.tool_pending {
                if let Some(since) = self.empty_answer_since {
                    if since.elapsed() >= Duration::from_secs(6) {
                        self.finish_turn();
                    }
                }
            }
        }
        // Keep the session alive while a tool is pending: the server closes the
        // socket after 120 s without client activity (measured 119.8 s).
        if self.pending_tool_since.is_some() {
            let keepalive = Duration::from_secs(self.live_cfg.keepalive_s.max(15));
            if idle >= keepalive {
                if let Some(session) = self.session.as_mut() {
                    let _ = session.send_silence(100);
                    self.last_activity = Instant::now();
                }
            }
            return;
        }
        // Close the warm session when unused, staying under the 120 s server
        // inactivity timeout and freeing one of the 5 free-tier slots.
        let idle_close = Duration::from_secs(self.live_cfg.idle_close_s.clamp(30, 110));
        if self.session.is_some() && !self.turn_active && idle >= idle_close {
            // Capture the resumption handle BEFORE taking the session (taking
            // first left `handle` untouched, so the next turn was a cold start).
            if let Some(h) = self.session.as_ref().and_then(|s| s.handle()) {
                self.handle = Some(h.to_string());
            }
            if let Some(mut session) = self.session.take() {
                session.close();
            }
        }
    }
}

/// `XYRION_LIVE_WS_URL` is process-global: tests in this module and in
/// `backend::tests` that point the engine at a mock server must not set it
/// concurrently.
#[cfg(test)]
pub(crate) static LIVE_WS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Short label for the debug trace (never includes payloads/text).
fn live_message_tag(message: &LiveMessage) -> &'static str {
    match message {
        LiveMessage::SetupComplete => "setupComplete",
        LiveMessage::AssistantText(_) => "assistantText",
        LiveMessage::UserText(_) => "userText",
        LiveMessage::Audio(_) => "audio",
        LiveMessage::ToolCalls(_) => "toolCalls",
        LiveMessage::ToolCallCancelled(_) => "toolCallCancelled",
        LiveMessage::Interrupted => "interrupted",
        LiveMessage::TurnComplete => "turnComplete",
        LiveMessage::GoAway { .. } => "goAway",
        LiveMessage::ResumptionHandle(_) => "resumptionHandle",
        LiveMessage::GenerationComplete => "generationComplete",
        LiveMessage::Other(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heard_audio_flag_shares_state_with_handle() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(!flag.load(Ordering::SeqCst));
        flag.store(true, Ordering::SeqCst);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn first_audio_ms_only_recorded_once() {
        let slot = Arc::new(AtomicU64::new(0));
        let previous = slot.load(Ordering::SeqCst);
        if previous == 0 {
            slot.store(420, Ordering::SeqCst);
        }
        let previous = slot.load(Ordering::SeqCst);
        if previous == 0 {
            slot.store(999, Ordering::SeqCst);
        }
        assert_eq!(slot.load(Ordering::SeqCst), 420);
    }

    // ── Two-phase turn completion (regression, real-key evidence) ──────────
    //
    // Measured against gemini-4-live: one user turn that calls a tool produces
    // TWO `generationComplete` + `turnComplete` pairs — the first closes the
    // tool-call phase (no audio, no transcript), the second closes the answer.
    // Treating the first as the end of the turn made `TurnDone` fire with an
    // empty text, so the reply was never shown or saved and the UI stayed on
    // "Thinking". This drives a mock WebSocket through that exact sequence.

    type MockWs = tungstenite::WebSocket<std::net::TcpStream>;

    fn mock_read_json(ws: &mut MockWs) -> serde_json::Value {
        loop {
            match ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        return v;
                    }
                }
                Ok(tungstenite::Message::Binary(bytes)) => {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        return v;
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("mock server read gagal: {e}"),
            }
        }
    }

    fn mock_send(ws: &mut MockWs, json: &str) {
        ws.send(tungstenite::Message::Text(json.into()))
            .expect("mock server send");
    }

    /// Drive the mock server through the real two-phase tool sequence.
    ///
    /// `early = true` reproduces the order observed in the app: the server emits
    /// the tool-phase `generationComplete` + `turnComplete` immediately after
    /// `toolCall`, before the client has even sent `toolResponse`.
    /// `early = false` reproduces the order observed in a slow-tool probe:
    /// the markers arrive right after `toolResponse`.
    fn mock_tool_turn_sequence(ws: &mut MockWs, early: bool) {
        loop {
            let frame = mock_read_json(ws);
            if frame.get("clientContent").is_some() {
                break;
            }
        }
        mock_send(
            ws,
            r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"catatan","args":{"action":"add","body":"beli kopi"}}]}}"#,
        );
        let phase_one_end = |ws: &mut MockWs| {
            mock_send(ws, r#"{"serverContent":{"generationComplete":true}}"#);
            mock_send(ws, r#"{"serverContent":{"turnComplete":true}}"#);
        };
        if early {
            phase_one_end(ws);
        }
        loop {
            let frame = mock_read_json(ws);
            if frame.get("toolResponse").is_some() {
                break;
            }
        }
        if !early {
            phase_one_end(ws);
        }
        // The answer phase: transcript, then its own end markers.
        mock_send(
            ws,
            r#"{"serverContent":{"outputTranscription":{"text":"Catatan beli kopi sudah dibuat."}}}"#,
        );
        mock_send(ws, r#"{"serverContent":{"generationComplete":true}}"#);
        mock_send(ws, r#"{"serverContent":{"turnComplete":true}}"#);
        for _ in 0..100 {
            match ws.read() {
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    /// Run one typed tool turn against a mock server and return
    /// `(tool_calls, reply_text, elapsed)`.
    fn run_mock_tool_turn(early: bool) -> (usize, Option<String>, Duration) {
        use std::net::TcpListener;

        let _env_guard = LIVE_WS_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut ws = tungstenite::accept(stream).expect("handshake");
            let setup = mock_read_json(&mut ws);
            assert!(setup.get("setup").is_some(), "frame pertama harus setup");
            mock_send(&mut ws, r#"{"setupComplete":{}}"#);
            mock_tool_turn_sequence(&mut ws, early);
        });

        std::env::set_var("XYRION_LIVE_WS_URL", format!("ws://127.0.0.1:{port}"));
        let cfg = crate::config::Config::default();
        let shared = crate::state::new_shared(cfg.clone());
        let live_cfg = crate::config::LiveConfig {
            enabled: true,
            api_key: "test-key".into(),
            ..Default::default()
        };
        let spawn = LiveHandle::spawn(
            shared,
            live_cfg,
            cfg.voice.clone(),
            "Kamu Xyrion.".into(),
            Vec::new(),
            Vec::new(),
            Duration::from_secs(5),
        );
        std::env::remove_var("XYRION_LIVE_WS_URL");
        let mut handle = spawn.expect("spawn engine");

        handle.begin_turn().expect("begin");
        handle.text_turn("buat catatan beli kopi").expect("text");

        let start = Instant::now();
        let mut tool_calls = 0usize;
        let mut done: Option<String> = None;
        let mut done_after = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(5) {
            match handle.next_event(Duration::from_millis(100)) {
                Some(LiveEvent::ToolCalls(calls)) => {
                    tool_calls += calls.len();
                    let replies: Vec<ToolReply> = calls
                        .iter()
                        .map(|call| ToolReply {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            result: "Sukses: catatan ditambahkan.".into(),
                            images: Vec::new(),
                            scheduling: None,
                        })
                        .collect();
                    handle.tool_response(replies).expect("tool response");
                }
                Some(LiveEvent::TurnDone { text, .. }) => {
                    done = Some(text);
                    done_after = start.elapsed();
                    break;
                }
                Some(LiveEvent::Failed(e)) => panic!("engine gagal: {e}"),
                _ => {}
            }
        }
        // Closing the handle ends the engine thread and the server thread.
        drop(handle);
        let _ = server.join();
        (tool_calls, done, done_after)
    }

    #[test]
    fn tool_phase_turn_complete_before_tool_response_does_not_end_the_turn() {
        let (tool_calls, done, done_after) = run_mock_tool_turn(true);
        assert_eq!(tool_calls, 1, "toolCall harus diteruskan sekali");
        assert_eq!(
            done.as_deref(),
            Some("Catatan beli kopi sudah dibuat."),
            "turnComplete fase tool (sebelum toolResponse) tidak boleh mengakhiri turn"
        );
        assert!(
            done_after >= Duration::from_millis(10),
            "TurnDone tidak boleh terjadi saat fase tool ({done_after:?})"
        );
    }

    #[test]
    fn tool_phase_turn_complete_after_tool_response_does_not_end_the_turn() {
        let (tool_calls, done, _) = run_mock_tool_turn(false);
        assert_eq!(tool_calls, 1);
        assert_eq!(
            done.as_deref(),
            Some("Catatan beli kopi sudah dibuat."),
            "turnComplete fase tool setelah toolResponse tidak boleh mengakhiri turn"
        );
    }

    /// Typed turn-start screenshot: the image part must arrive before the
    /// text part in the same completed clientContent turn.
    #[test]
    fn text_turn_with_image_sends_image_part_first() {
        use std::net::TcpListener;
        use std::sync::mpsc;

        let _env_guard = LIVE_WS_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = mpsc::channel::<serde_json::Value>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut ws = tungstenite::accept(stream).expect("handshake");
            let setup = mock_read_json(&mut ws);
            assert!(setup.get("setup").is_some(), "frame pertama harus setup");
            mock_send(&mut ws, r#"{"setupComplete":{}}"#);
            let frame = mock_read_json(&mut ws);
            let _ = tx.send(frame);
            mock_send(
                &mut ws,
                r#"{"serverContent":{"outputTranscription":{"text":"Itu warna merah."}}}"#,
            );
            mock_send(&mut ws, r#"{"serverContent":{"turnComplete":true}}"#);
            for _ in 0..100 {
                if ws.read().is_err() {
                    break;
                }
            }
        });

        std::env::set_var("XYRION_LIVE_WS_URL", format!("ws://127.0.0.1:{port}"));
        let cfg = crate::config::Config::default();
        let shared = crate::state::new_shared(cfg.clone());
        let live_cfg = crate::config::LiveConfig {
            enabled: true,
            api_key: "test-key".into(),
            ..Default::default()
        };
        let spawn = LiveHandle::spawn(
            shared,
            live_cfg,
            cfg.voice.clone(),
            "Kamu Xyrion.".into(),
            Vec::new(),
            Vec::new(),
            Duration::from_secs(5),
        );
        std::env::remove_var("XYRION_LIVE_WS_URL");
        let mut handle = spawn.expect("spawn engine");
        handle
            .text_turn_with_image("Warna apa ini?", "image/png", &[1, 2, 3, 4])
            .expect("text turn with image");

        let frame = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("clientContent frame");
        let parts = &frame["clientContent"]["turns"][0]["parts"];
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["text"], "Warna apa ini?");
        assert_eq!(frame["clientContent"]["turnComplete"], true);

        let start = Instant::now();
        let mut done: Option<String> = None;
        while start.elapsed() < Duration::from_secs(5) {
            if let Some(LiveEvent::TurnDone { text, .. }) =
                handle.next_event(Duration::from_millis(100))
            {
                done = Some(text);
                break;
            }
        }
        assert_eq!(done.as_deref(), Some("Itu warna merah."));
        drop(handle);
        let _ = server.join();
    }

    // ── Multi-round narration must be ONE turn (looping regression) ───────
    //
    // Measured protocol for a turn with two tool rounds: toolCall →
    // turnComplete → toolResponse → narration audio/transcript →
    // turnComplete → toolCall → … → final audio → turnComplete. The
    // narration chunk clears `awaiting_answer`, so the narration phase's
    // `turnComplete` used to fall through to `finish_turn()` mid-turn: the
    // worker stopped, the engine kept pumping later rounds as orphan
    // playback, and the retained speaker reopened a player per round — the
    // user heard each round sequentially, perceived as looping. The fix
    // arms a grace timer (`pending_phase_end`) at that marker instead of
    // finishing; only grace expiry finalizes.

    /// Drive the mock server through a two-round tool turn with narration
    /// between the rounds.
    fn mock_multi_round_sequence(ws: &mut MockWs) {
        use base64::Engine as _;

        // A few non-silent samples: in tests playback may fail (headless
        // output device) or play a click — either way the engine drops the
        // failure (`audio_failed`) and keeps draining events; the transcript
        // is what the assertions check.
        let pcm: Vec<u8> = [1000i16, -1000, 1000, -1000]
            .into_iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let audio_data = base64::engine::general_purpose::STANDARD.encode(&pcm);
        let audio_frame = format!(
            r#"{{"serverContent":{{"modelTurn":{{"parts":[{{"inlineData":{{"mimeType":"audio/pcm;rate=24000","data":"{audio_data}"}}}}]}}}}}}"#
        );

        loop {
            let frame = mock_read_json(ws);
            if frame.get("clientContent").is_some() {
                break;
            }
        }
        // Round 1: tool call, then (after our response) narration + phase end.
        mock_send(
            ws,
            r#"{"toolCall":{"functionCalls":[{"id":"c1","name":"cek_harga","args":{"barang":"kopi"}}]}}"#,
        );
        loop {
            let frame = mock_read_json(ws);
            if frame.get("toolResponse").is_some() {
                break;
            }
        }
        mock_send(ws, &audio_frame);
        mock_send(
            ws,
            r#"{"serverContent":{"outputTranscription":{"text":"Saya carikan dulu."}}}"#,
        );
        mock_send(ws, r#"{"serverContent":{"generationComplete":true}}"#);
        mock_send(ws, r#"{"serverContent":{"turnComplete":true}}"#);
        // Round 2: another tool call, then the final answer + phase end.
        mock_send(
            ws,
            r#"{"toolCall":{"functionCalls":[{"id":"c2","name":"cek_harga","args":{"barang":"teh"}}]}}"#,
        );
        loop {
            let frame = mock_read_json(ws);
            if frame.get("toolResponse").is_some() {
                break;
            }
        }
        mock_send(ws, &audio_frame);
        mock_send(
            ws,
            r#"{"serverContent":{"outputTranscription":{"text":"Sudah ketemu."}}}"#,
        );
        mock_send(ws, r#"{"serverContent":{"generationComplete":true}}"#);
        mock_send(ws, r#"{"serverContent":{"turnComplete":true}}"#);
        // Keep the socket open until the client goes away.
        for _ in 0..100 {
            match ws.read() {
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }

    /// Run the two-round narration turn against a mock server and return
    /// `(tool_calls, turn_dones, final_text, done_after)`.
    fn run_mock_multi_round_turn() -> (usize, usize, Option<String>, Duration) {
        use std::net::TcpListener;

        let _env_guard = LIVE_WS_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut ws = tungstenite::accept(stream).expect("handshake");
            let setup = mock_read_json(&mut ws);
            assert!(setup.get("setup").is_some(), "frame pertama harus setup");
            mock_send(&mut ws, r#"{"setupComplete":{}}"#);
            mock_multi_round_sequence(&mut ws);
        });

        std::env::set_var("XYRION_LIVE_WS_URL", format!("ws://127.0.0.1:{port}"));
        let cfg = crate::config::Config::default();
        let shared = crate::state::new_shared(cfg.clone());
        let live_cfg = crate::config::LiveConfig {
            enabled: true,
            api_key: "test-key".into(),
            ..Default::default()
        };
        let spawn = LiveHandle::spawn(
            shared,
            live_cfg,
            cfg.voice.clone(),
            "Kamu Xyrion.".into(),
            Vec::new(),
            Vec::new(),
            Duration::from_secs(5),
        );
        std::env::remove_var("XYRION_LIVE_WS_URL");
        let mut handle = spawn.expect("spawn engine");

        handle.begin_turn().expect("begin");
        handle
            .text_turn("carikan harga kopi dan teh")
            .expect("text");

        let start = Instant::now();
        let mut tool_calls = 0usize;
        let mut turn_dones = 0usize;
        let mut done: Option<String> = None;
        let mut done_after = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(10) {
            match handle.next_event(Duration::from_millis(100)) {
                Some(LiveEvent::ToolCalls(calls)) => {
                    tool_calls += calls.len();
                    let replies: Vec<ToolReply> = calls
                        .iter()
                        .map(|call| ToolReply {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            result: "ok".into(),
                            images: Vec::new(),
                            scheduling: None,
                        })
                        .collect();
                    handle.tool_response(replies).expect("tool response");
                }
                Some(LiveEvent::TurnDone { text, .. }) => {
                    turn_dones += 1;
                    done = Some(text);
                    done_after = start.elapsed();
                    break;
                }
                Some(LiveEvent::Failed(e)) => panic!("engine gagal: {e}"),
                _ => {}
            }
        }
        // Exactly one TurnDone: poll briefly for a second (premature/orphan)
        // finish arriving after the first.
        let extra_until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < extra_until {
            if let Some(LiveEvent::TurnDone { .. }) = handle.next_event(Duration::from_millis(100))
            {
                turn_dones += 1;
            }
        }
        // Closing the handle ends the engine thread and the server thread.
        drop(handle);
        let _ = server.join();
        (tool_calls, turn_dones, done, done_after)
    }

    #[test]
    fn dedupe_sentences_collapses_exact_repeats_and_spacing() {
        assert_eq!(
            dedupe_sentences(
                "Menu sudah dilingkari. Menu sudah dilingkari. Selesai.Visibel 1.5 kali.Menu sudah dilingkari."
            ),
            "Menu sudah dilingkari. Selesai. Visibel 1.5 kali."
        );
        // A B A pattern: restated confirmation after another sentence.
        assert_eq!(
            dedupe_sentences(
                "Sudah terpasang tiga puluh detik. Tombolnya sudah dilingkari. Sudah terpasang tiga puluh detik."
            ),
            "Sudah terpasang tiga puluh detik. Tombolnya sudah dilingkari."
        );
        assert_eq!(dedupe_sentences("Satu kalimat."), "Satu kalimat.");
        assert_eq!(dedupe_sentences(""), "");
    }

    #[test]
    fn multi_round_narration_is_one_turn_not_many() {
        let (tool_calls, turn_dones, done, done_after) = run_mock_multi_round_turn();
        assert_eq!(tool_calls, 2, "kedua toolCall harus diteruskan");
        assert_eq!(
            turn_dones, 1,
            "narration turnComplete di tengah turn tidak boleh TurnDone prematur"
        );
        let text = done.expect("TurnDone harus tiba sebelum timeout");
        assert!(
            !text.contains("Saya carikan dulu."),
            "narasi antar-putaran tidak boleh masuk teks chat final: {text:?}"
        );
        assert!(
            text.ends_with("Sudah ketemu."),
            "teks final harus segmen terakhir: {text:?}"
        );
        assert!(
            done_after >= Duration::from_secs(1),
            "TurnDone hanya setelah turnComplete terakhir + grace fase ({done_after:?})"
        );
    }
}
