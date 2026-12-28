//! Backend: LLM tool loop, tools, skills, MCP client, background jobs.
//!
//! Public entry points (used by `main.rs`, `selftest.rs`):
//! - [`spawn`] starts the backend worker thread and returns the `BackendMsg` sender.
//! - [`selftest`] runs non-interactive checks (no network / API key needed).

pub mod llm;
pub mod mcp;
pub mod models;
pub mod prompt;
pub mod screen_context;
pub mod skills;
pub mod update;

mod builtin_skills;
mod checks;
mod diff;
pub mod live_glue;
mod live_voice;
mod proc;
pub mod tools;
mod worker;

#[cfg(test)]
mod tests;

use crate::config::AppPaths;
use crate::db::Database;
use crate::state::{BackendMsg, BackendTx, Shared};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

/// Append a diagnostics line to `~/.local/share/xyrion/logs/tool-errors.log`.
/// Public within the crate so the voice module can log TTS/edge failures too.
pub(crate) fn log_tool_error(paths: &AppPaths, kind: &str, detail: &str) {
    tools::log_tool_error(paths, kind, detail);
}

/// Spawn the backend worker thread and return the channel used to talk to it.
///
/// The worker owns the SQLite connection, the skill registry, the MCP clients and
/// the conversation turn loop. It handles every [`BackendMsg`] variant and also
/// polls due background jobs while idle.
pub fn spawn(shared: Shared, paths: AppPaths) -> BackendTx {
    let (tx, rx) = mpsc::channel::<BackendMsg>();
    let err_shared = shared.clone();
    let spawned = thread::Builder::new()
        .name("xyrion-backend".into())
        .spawn(move || match Worker::new(shared.clone(), paths, rx) {
            Some(mut w) => w.run(),
            None => {
                crate::state::with_shared(&shared, |s| {
                    s.set_state(
                        crate::state::AssistantState::Error,
                        "Database tidak bisa dibuka",
                    );
                    s.toast("Gagal membuka database; cek izin folder data.", true);
                });
            }
        });
    if let Err(e) = spawned {
        eprintln!("xyrion backend: gagal membuat worker thread: {e}");
        crate::state::with_shared(&err_shared, |s| {
            s.set_state(crate::state::AssistantState::Error, "Backend gagal dimulai");
            s.toast(format!("Backend gagal dimulai: {e}"), true);
        });
    }
    tx
}

/// Non-interactive backend checks used by `xyrion selftest`.
pub fn selftest(paths: &AppPaths) -> Result<(), String> {
    checks::run(paths)
}

/// Truncate a string to at most `max` characters (appending `…` when cut).
pub fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// Truncate to `max` characters including the trailing `…` (never exceeds `max`).
pub fn truncate_exact(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// Whether a turn was triggered by the user or by a silent background job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnMode {
    User,
    Background,
}

/// Result of a successful turn (assistant reply + tool step names).
#[derive(Clone, Debug)]
pub(crate) struct TurnOutcome {
    /// Full Markdown answer for the chat (`display`).
    pub text: String,
    pub steps: Vec<String>,
    /// Speakable plain-text answer (`speech`).
    pub speech: String,
    /// BCP-47 primary language (`lang`); empty when unknown.
    pub lang: String,
    /// Whether the answer should also open its own artifact window.
    pub show: bool,
    /// Accumulated model reasoning/thinking for this turn (in-memory only).
    pub thinking: Option<String>,
}

/// Why a turn did not produce a reply.
#[derive(Clone, Debug)]
pub(crate) enum TurnError {
    Cancelled { steps: Vec<String> },
    Failed { message: String, steps: Vec<String> },
}

/// Result sent back from the background update check/install thread.
pub(crate) enum UpdateTaskResult {
    Check {
        manual: bool,
        result: Result<Option<crate::backend::update::UpdatePlan>, String>,
    },
    Install {
        plan: crate::backend::update::UpdatePlan,
        result: Result<(), String>,
    },
}

/// State owned by the backend worker thread.
///
/// Defined here (rather than in `worker.rs`) so the tool submodules can reach
/// the fields directly.
pub(crate) struct Worker {
    pub(crate) shared: Shared,
    pub(crate) paths: AppPaths,
    /// v0.15 Gemini Live conversational brain (lazily created, kept warm).
    pub(crate) live: Option<crate::live::LiveHandle>,
    /// True once the current Live turn's automatic screenshot was queued to
    /// the engine (set by the capture thread on the voice path). Reset at
    /// every Live turn start; read into the turn log when the turn ends.
    pub(crate) live_shot_sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// `name(args…)`` summaries of the current Live turn's tool calls
    /// (args truncated + secret-redacted). Reset every Live turn; copied
    /// into the `live_turn` log record so tool behavior (e.g. overlay
    /// coordinates) is diagnosable after the fact.
    pub(crate) live_turn_tools: Vec<String>,
    /// Remaining overlay-verification screenshots this Live turn (max 2):
    /// after an estimated-coordinate overlay draw, a screenshot showing the
    /// marker is attached to the tool response for one self-correction.
    pub(crate) live_verify_left: u8,
    pub(crate) rx: Receiver<BackendMsg>,
    pub(crate) pending: VecDeque<BackendMsg>,
    pub(crate) db: Database,
    pub(crate) skills: skills::SkillRegistry,
    pub(crate) mcp: mcp::McpManager,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) session_id: String,
    pub(crate) shutdown: bool,
    /// True while a background job turn is running (no state changes, no TTS,
    /// confirmations are refused).
    pub(crate) background: bool,
    /// Last time each skill was used, kept in memory and merged into `SkillInfo`.
    pub(crate) last_used: HashMap<String, String>,
    /// Update selected by the last check; used by `InstallUpdate`.
    pub(crate) pending_update: Option<update::UpdatePlan>,
    /// Channel for results from background update check/install threads.
    pub(crate) update_tx: mpsc::Sender<UpdateTaskResult>,
    pub(crate) update_rx: Receiver<UpdateTaskResult>,
    pub(crate) update_checking: bool,
    pub(crate) update_installing: bool,
    pub(crate) last_update_check: Option<std::time::Instant>,
    /// Channel used by the most recent update check (detects channel changes).
    pub(crate) last_update_channel: String,
    /// Set while a `record_utterance` helper thread is active; `FinishListening`
    /// flips this flag so recording stops early and keeps the captured audio.
    pub(crate) finish_listening: Option<Arc<AtomicBool>>,
    /// Cancel flag for the in-app wake-word trainer thread (recording loop +
    /// trainer subprocess); `WakeTrainCancel` sets it.
    pub(crate) wake_train_cancel: Arc<AtomicBool>,
    /// True when the listening session in progress was started by a wake
    /// event (not Mic/`xyrion trigger`). Wake turns strip the wake phrase from
    /// the transcript and ignore wake-only activations.
    pub(crate) wake_origin_listening: bool,
    /// True while the listening session was started by the global hold-to-talk
    /// combo: ignore silence timeout, cap at 60 s, end on HoldEnd.
    pub(crate) hold_origin_listening: bool,
    /// HoldEnd arrived while a barge-in HoldStart was still queued.
    pub(crate) hold_release_pending: bool,
    /// True while the active recording belongs to a hold-to-talk session.
    pub(crate) hold_session_active: bool,
    /// Screenshot prefetch started at the wake trigger (captured without
    /// hiding the orb) and consumed by the next Live/HTTP turn.
    pub(crate) wake_screenshot:
        Option<std::sync::mpsc::Receiver<crate::backend::screen_context::ScreenContext>>,
    /// Vision images queued by the currently executing tool (e.g. `baca_file`
    /// on an image or scanned PDF). Drained after each tool call and attached
    /// to the next model request, never shared across turns.
    pub(crate) pending_images: Vec<llm::VisionAttachment>,
    /// v0.11 turn diagnostics: screen fields captured for the current turn
    /// (`logs/turn.jsonl`) and cumulative provider reasoning tokens.
    pub(crate) turn_screen: serde_json::Value,
    pub(crate) turn_reasoning_tokens: u64,
    /// Hint for `logs/turn.jsonl`: "user" | "voice" | "wake" (set by the
    /// intake path just before `handle_user_text`/`run_turn`).
    pub(crate) turn_kind: &'static str,
    /// True while a foreground scheduled `ask` job is running: the question is
    /// spoken once and `tanya_user`/`minta_input` wait at most
    /// `scheduled_ask_timeout` (None = wait indefinitely).
    pub(crate) scheduled_ask: bool,
    /// Effective per-job `speak` for the running scheduled `ask` turn (so the
    /// question TTS respects the job override, not only the global default).
    pub(crate) scheduled_ask_speak: bool,
    pub(crate) scheduled_ask_timeout: Option<std::time::Duration>,
    /// Set when a scheduled `ask` question timed out without an answer; the
    /// job runner records it as unanswered in the Inbox afterwards.
    pub(crate) timed_out_question: Option<String>,
}
