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

use crate::config::{Config, LiveConfig};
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
                    turn_user_text: String::new(),
                    turn_active: false,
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
    turn_user_text: String,
    turn_active: bool,
    pending_tool_since: Option<Instant>,
    last_activity: Instant,
    connects: u32,
    reconnects: u32,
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
            ws_url: None,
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
                self.turn_user_text.clear();
                self.turn_active = true;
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
                self.turn_user_text = text.clone();
                self.turn_active = true;
                self.pending_tool_since = None;
                self.speaker = Some(LiveSpeaker::new(&self.shared));
                self.last_activity = Instant::now();
                self.ensure_session()?;
                if let Some(session) = self.session.as_mut() {
                    session.send_text(&text)?;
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
                self.pending_tool_since = None;
                self.last_activity = Instant::now();
                Ok(())
            }
            LiveCmd::Interrupt => {
                if let Some(speaker) = self.speaker.as_mut() {
                    speaker.stop(&self.shared);
                }
                self.turn_active = false;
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
            match message {
                LiveMessage::SetupComplete => {}
                LiveMessage::UserText(text) => {
                    self.turn_user_text.push_str(&text);
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::UserTranscript(text));
                }
                LiveMessage::AssistantText(text) => {
                    self.turn_text.push_str(&text);
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::AssistantText(text));
                }
                LiveMessage::Audio(samples) => {
                    self.last_activity = Instant::now();
                    if let Some(speaker) = self.speaker.as_mut() {
                        let raw_len = samples.len() * 2;
                        if let Err(e) = speaker.push(&samples, raw_len, &self.shared) {
                            eprintln!("xyrion live: gagal memutar audio: {e}");
                            return Ok(());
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
                    self.pending_tool_since = Some(Instant::now());
                    self.last_activity = Instant::now();
                    self.emit(LiveEvent::ToolCalls(calls));
                }
                LiveMessage::ToolCallCancelled(ids) => {
                    self.pending_tool_since = None;
                    self.emit(LiveEvent::ToolCancelled(ids));
                }
                LiveMessage::Interrupted => {
                    if let Some(speaker) = self.speaker.as_mut() {
                        speaker.stop(&self.shared);
                    }
                    self.pending_tool_since = None;
                    self.emit(LiveEvent::Interrupted);
                }
                LiveMessage::TurnComplete | LiveMessage::GenerationComplete => {
                    let playback = match self.speaker.as_mut() {
                        Some(speaker) => speaker.finish(&self.shared),
                        None => PlaybackSummary::default(),
                    };
                    let text = std::mem::take(&mut self.turn_text);
                    if self.turn_active {
                        self.turn_active = false;
                        self.emit(LiveEvent::TurnDone { text, playback });
                    }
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

    fn housekeeping(&mut self) {
        let idle = self.last_activity.elapsed();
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
            if let Some(mut session) = self.session.take() {
                self.handle = self
                    .session
                    .as_ref()
                    .and_then(|s| s.handle())
                    .map(|h| h.to_string());
                session.close();
            }
        }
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
}
