//! Backend worker: startup, message handling, conversation turn loop (LLM +
//! tools + file/image vision attachments), voice turns, jobs, auto memory.

use crate::backend::skills::{self, SkillRegistry};
use crate::backend::tools::{self};
use crate::backend::{
    diff, llm, mcp, prompt, truncate_chars, truncate_exact, TurnError, TurnMode, TurnOutcome,
    UpdateTaskResult, Worker,
};
use crate::config::AppPaths;
use crate::db::Database;
use crate::state::{
    ActivityKind, AssistantState, BackendMsg, ChatRole, Shared, SharedState, UpdateInfo,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum number of vision images attached per tool round (baca_file returns
/// up to 6 per call; extra calls in the same round are capped here).
const MAX_VISION_IMAGES_PER_ROUND: usize = 8;

/// Outcome of the two-stage wake verification (v0.10). Replaces the old
/// "phrase OR speech energy >= 300 ms" rule that let YouTube speech through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerificationDecision {
    /// Wake phrase verified (pre-roll + command) and a real command follows.
    AcceptCommand,
    /// Wake phrase verified, no command words (user only called the wake word):
    /// treat as a valid wake waiting for a follow-up/greeting, never a false one.
    AcceptPhraseOnly,
    /// `lenient`/`off` mode: no phrase, but the command recording has enough
    /// speech-like energy and a non-empty transcript (old v0.9.2 behaviour).
    AcceptLenientCommand,
    /// `strict` mode but local verification STT failed/was unavailable: safe
    /// fallback to the lenient rule so a broken model never drops every call.
    AcceptErrorFallback,
    /// `strict` mode: speech/command present but the wake phrase was not found.
    DropNoPhrase,
    /// No phrase and no clear speech energy (fan/room/silence false trigger or
    /// STT hallucination on a low-energy recording).
    DropNoSpeech,
}

impl VerificationDecision {
    fn accepted(self) -> bool {
        !matches!(
            self,
            VerificationDecision::DropNoPhrase | VerificationDecision::DropNoSpeech
        )
    }

    fn reject_reason(self) -> Option<&'static str> {
        match self {
            VerificationDecision::DropNoPhrase => Some("verify_no_phrase"),
            VerificationDecision::DropNoSpeech => Some("no_speech"),
            _ => None,
        }
    }

    /// Log/audit label for `wake.jsonl` `verification` events.
    fn label(self) -> &'static str {
        match self {
            VerificationDecision::AcceptCommand => "phrase+command",
            VerificationDecision::AcceptPhraseOnly => "phrase_only",
            VerificationDecision::AcceptLenientCommand => "lenient_command",
            VerificationDecision::AcceptErrorFallback => "verify_error_fallback",
            VerificationDecision::DropNoPhrase => "verify_no_phrase",
            VerificationDecision::DropNoSpeech => "no_speech",
        }
    }
}

/// Count alphanumeric words in a transcript.
fn transcript_word_count(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .count()
}

/// True when the command transcript contains at least one word beyond the wake
/// phrase itself. "Hei Xyrion" alone is a phrase-only call (greeting/follow-up);
/// "Hei Xyrion, buka jadwal" or "buka jadwal" carries a real command.
fn command_has_content(cmd_text: &str, phrase: &str, phrase_threshold: f32) -> bool {
    let words = transcript_word_count(cmd_text);
    if words == 0 {
        return false;
    }
    let phrase_words = transcript_word_count(phrase).max(1);
    if crate::voice::matches_wake_phrase(cmd_text, phrase, phrase_threshold)
        && words <= phrase_words
    {
        false
    } else {
        true
    }
}

/// Pure verification decision (unit-tested for every mode × transcript × energy
/// combination). Inputs:
/// * `mode` — `strict` (default; unknown values behave as strict) | `lenient` | `off`
/// * `phrase_match` — fuzzy wake phrase found in the verification transcript
///   (pre-roll + command) or in the command transcript itself
/// * `cmd_has_command` — command transcript has words beyond the wake phrase
/// * `cmd_nonempty` — command transcript is not empty
/// * `speech_ms` — speech-like energy (100 ms frames >= 0.06 RMS) in the command
/// * `verify_ok` — local STT verification ran without error (pre-roll available
///   + Whisper model loaded); when `false` strict falls back to lenient.
fn decide_verification(
    mode: &str,
    phrase_match: bool,
    cmd_has_command: bool,
    cmd_nonempty: bool,
    speech_ms: u32,
    verify_ok: bool,
) -> VerificationDecision {
    let energy_ok = speech_ms >= crate::voice::WAKE_MIN_SPEECH_MS;
    if phrase_match {
        return if cmd_has_command {
            VerificationDecision::AcceptCommand
        } else {
            VerificationDecision::AcceptPhraseOnly
        };
    }
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "lenient" => {
            // Old v0.9.2 rule: accept a command without the phrase when the
            // recording has real speech energy and STT produced some text.
            if energy_ok && cmd_nonempty {
                VerificationDecision::AcceptLenientCommand
            } else {
                VerificationDecision::DropNoSpeech
            }
        }
        _ => {
            // strict (default)
            if !verify_ok {
                // Verification STT unavailable/errored: never drop everything.
                if energy_ok && cmd_nonempty {
                    VerificationDecision::AcceptErrorFallback
                } else {
                    VerificationDecision::DropNoSpeech
                }
            } else if energy_ok {
                VerificationDecision::DropNoPhrase
            } else {
                VerificationDecision::DropNoSpeech
            }
        }
    }
}

/// Full result of verifying one wake-origin turn.
#[derive(Debug, Clone)]
struct WakeVerifyOutcome {
    mode: String,
    decision: VerificationDecision,
    phrase_match: bool,
    /// Effective verification transcript (pre-roll, or full pre-roll+command
    /// when the v0.12 fallback found the phrase there; `""` in `off` mode).
    verify_text: String,
    /// Transcript of the 3 s pre-roll pass only (kept for logs/debug).
    pre_text: String,
    /// Transcript of the full pre-roll+command fallback (empty if not run).
    full_text: String,
    /// "pre" | "full" | "off".
    verify_scope: String,
    /// Model actually used (`base` / `tiny` / `small`; `""` in `off` mode).
    verify_model: String,
    verify_ms: u64,
    verify_error: Option<String>,
}

/// Run the verification stage for one wake-origin turn:
/// * `off` — skip local STT entirely (old rule; phrase match on the command
///   transcript, else energy >= 300 ms).
/// * `strict` / `lenient` — transcribe `pre-roll + command` with LOCAL Whisper
///   (`wake_verify_model`, base by default, tiny fallback; never cloud/OpenAI).
fn verify_wake_turn(
    paths: &AppPaths,
    audio: &crate::config::AudioConfig,
    phrase: &str,
    cmd_text: &str,
    samples: &[f32],
    preroll: &[f32],
    speech_ms: u32,
) -> WakeVerifyOutcome {
    let raw_mode = audio.wake_verify.trim().to_ascii_lowercase();
    let mode = match raw_mode.as_str() {
        "lenient" => "lenient".to_string(),
        "off" => "off".to_string(),
        _ => "strict".to_string(),
    };
    let verify_threshold = if audio.wake_verify_threshold.is_finite() {
        audio.wake_verify_threshold.clamp(0.05, 1.0)
    } else {
        0.5
    };
    let cmd_nonempty = !cmd_text.trim().is_empty();
    let cmd_has_command = command_has_content(cmd_text, phrase, verify_threshold);
    if mode == "off" {
        let wake_threshold = if audio.wake_threshold.is_finite() {
            audio.wake_threshold.clamp(0.1, 1.0)
        } else {
            0.5
        };
        let phrase_match = crate::voice::matches_wake_phrase(cmd_text, phrase, wake_threshold);
        let decision = decide_verification(
            "off",
            phrase_match,
            cmd_has_command,
            cmd_nonempty,
            speech_ms,
            true,
        );
        return WakeVerifyOutcome {
            mode,
            decision,
            phrase_match,
            verify_text: String::new(),
            pre_text: String::new(),
            full_text: String::new(),
            verify_scope: "off".into(),
            verify_model: String::new(),
            verify_ms: 0,
            verify_error: None,
        };
    }
    let t0 = Instant::now();
    let has_preroll = preroll.len() >= 1_600;
    let mut combined = Vec::with_capacity(preroll.len() + samples.len());
    if has_preroll {
        combined.extend_from_slice(preroll);
    }
    if !samples.is_empty() {
        combined.extend_from_slice(samples);
    }
    let mut verify_text = String::new();
    let mut verify_model = String::new();
    let mut verify_error: Option<String> = None;
    let mut verify_ok = false;
    let mut verify_scope = "pre".to_string();
    let mut pre_text = String::new();
    let mut full_text = String::new();
    // Latency: verify the 3 s pre-roll only when it is available (the wake
    // phrase must be in the audio right before the helper trigger); the
    // command transcript comes from the main STT pass that already ran. This
    // keeps strict verification fast even for long commands (target <=1.5 s)
    // and still rejects media speech that merely scores above threshold.
    let verify_audio: Vec<f32> = if has_preroll {
        preroll.to_vec()
    } else {
        combined.clone()
    };
    if verify_audio.len() >= 1_600 {
        match crate::voice::verify_wake_local(paths, audio, &verify_audio) {
            Ok((text, model)) => {
                pre_text = text.clone();
                verify_text = text;
                verify_model = model;
                verify_ok = true;
            }
            Err(e) => verify_error = Some(e),
        }
    } else {
        verify_error =
            Some("tidak ada audio untuk diverifikasi (pre-roll & perintah kosong)".into());
    }
    if !has_preroll {
        let msg = "pre-roll tidak tersedia (ring buffer belum terisi / gagal ditulis)";
        verify_error = Some(match verify_error {
            Some(e) => format!("{msg}: {e}"),
            None => msg.to_string(),
        });
        verify_ok = false;
    }
    let mut phrase_match = (!verify_text.trim().is_empty()
        && crate::voice::matches_wake_phrase(&verify_text, phrase, verify_threshold))
        || (!cmd_text.trim().is_empty()
            && crate::voice::matches_wake_phrase(cmd_text, phrase, verify_threshold));
    // v0.12 fallback: when a real command was spoken but Whisper's pre-roll
    // pass failed to find the phrase (short/noisy pre-roll, phonetic variants),
    // retry local verification on pre-roll + command once. Strict still needs
    // the phrase to be found in that transcript; media/silence (speech_ms <
    // 300) never triggers this extra pass.
    if !phrase_match
        && has_preroll
        && speech_ms >= crate::voice::WAKE_MIN_SPEECH_MS
        && !samples.is_empty()
        && combined.len() > verify_audio.len()
    {
        match crate::voice::verify_wake_local(paths, audio, &combined) {
            Ok((text, model)) => {
                full_text = text.clone();
                if crate::voice::matches_wake_phrase(&text, phrase, verify_threshold) {
                    phrase_match = true;
                    verify_scope = "full".into();
                    verify_text = text;
                    verify_model = model;
                    verify_ok = true;
                    verify_error = None;
                }
            }
            Err(e) => {
                if verify_error.is_none() {
                    verify_error = Some(format!("fallback audio lengkap: {e}"));
                }
            }
        }
    }
    let verify_ms = t0.elapsed().as_millis() as u64;
    let decision = decide_verification(
        &mode,
        phrase_match,
        cmd_has_command,
        cmd_nonempty,
        speech_ms,
        verify_ok,
    );
    WakeVerifyOutcome {
        mode,
        decision,
        phrase_match,
        verify_text,
        pre_text,
        full_text,
        verify_scope,
        verify_model,
        verify_ms,
        verify_error,
    }
}

/// v0.13: cloud-first wake verification (setting `voice.wake_verify_cloud`,
/// default "always"). Sends the 3 s pre-roll (or, without a pre-roll, the
/// combined audio) to the configured cloud STT plan — Groq first by default —
/// and applies the same strict phrase/decision rules as the local verifier.
/// The local Whisper verifier is used only when cloud verification fails
/// (network/provider error) or when the setting is "off". No tool caps or
/// lenient auto-accept are added: a cloud transcript without the wake phrase
/// still rejects in strict mode.
fn verify_wake_turn_cloud(
    cfg: &crate::config::Config,
    paths: &AppPaths,
    phrase: &str,
    cmd_text: &str,
    samples: &[f32],
    preroll: &[f32],
    speech_ms: u32,
) -> WakeVerifyOutcome {
    let raw_mode = cfg.audio.wake_verify.trim().to_ascii_lowercase();
    let mode = match raw_mode.as_str() {
        "lenient" => "lenient".to_string(),
        "off" => "off".to_string(),
        _ => "strict".to_string(),
    };
    if mode == "off" {
        // "off" keeps the legacy command-transcript rule and never calls cloud
        // or local verification.
        return verify_wake_turn(
            paths, &cfg.audio, phrase, cmd_text, samples, preroll, speech_ms,
        );
    }
    let verify_threshold = if cfg.audio.wake_verify_threshold.is_finite() {
        cfg.audio.wake_verify_threshold.clamp(0.05, 1.0)
    } else {
        0.5
    };
    let cmd_nonempty = !cmd_text.trim().is_empty();
    let cmd_has_command = command_has_content(cmd_text, phrase, verify_threshold);
    let t0 = Instant::now();
    let has_preroll = preroll.len() >= 1_600;
    let mut combined = Vec::with_capacity(preroll.len() + samples.len());
    if has_preroll {
        combined.extend_from_slice(preroll);
    }
    if !samples.is_empty() {
        combined.extend_from_slice(samples);
    }
    if !has_preroll && combined.len() < 1_600 {
        let mut out = verify_wake_turn(
            paths, &cfg.audio, phrase, cmd_text, samples, preroll, speech_ms,
        );
        out.verify_error =
            Some("pre-roll tidak tersedia untuk verifikasi cloud; memakai verifikasi lokal".into());
        return out;
    }

    let cloud_cfg = crate::voice::cloud_stt_config_for(&cfg.voice);
    let cloud_plan = crate::stt::cloud_plan(&cloud_cfg);
    // Prefer the 3 s pre-roll; command text already comes from the command STT
    // pass. When there is no usable pre-roll, verify pre-roll + command.
    let mut verify_audio: Vec<f32> = if has_preroll {
        preroll.to_vec()
    } else {
        combined.clone()
    };
    let mut verify_text = String::new();
    let mut verify_model = String::new();
    let mut verify_error: Option<String> = None;
    let mut verify_ok = false;
    let mut verify_scope = if has_preroll {
        "cloud_pre"
    } else {
        "cloud_full"
    }
    .to_string();
    let mut pre_text = String::new();
    let mut full_text = String::new();
    let mut cloud_failed = false;

    if cloud_plan.is_empty() {
        cloud_failed = true;
        verify_error = Some("tidak ada provider cloud untuk verifikasi wake".into());
    } else {
        match crate::stt::transcribe_cloud(&cloud_cfg, &verify_audio) {
            Ok(t) => {
                pre_text = t.text.clone();
                verify_text = t.text;
                verify_model = t.provider.to_string();
                verify_ok = true;
            }
            Err(e) => {
                cloud_failed = true;
                verify_error = Some(format!("verifikasi cloud gagal: {e}"));
            }
        }
    }

    if !cloud_failed {
        let mut phrase_match = (!verify_text.trim().is_empty()
            && crate::voice::matches_wake_phrase(&verify_text, phrase, verify_threshold))
            || (!cmd_text.trim().is_empty()
                && crate::voice::matches_wake_phrase(cmd_text, phrase, verify_threshold));
        // When a real command was spoken but the pre-roll transcript missed the
        // phrase (short/noisy pre-roll, phonetic variants), retry once on
        // pre-roll + command (v0.12 fallback, now cloud). Strict still requires
        // the phrase to be present; media/silence never triggers this pass.
        if !phrase_match
            && has_preroll
            && speech_ms >= crate::voice::WAKE_MIN_SPEECH_MS
            && !samples.is_empty()
            && combined.len() > verify_audio.len()
        {
            verify_audio = combined.clone();
            match crate::stt::transcribe_cloud(&cloud_cfg, &verify_audio) {
                Ok(t) => {
                    full_text = t.text.clone();
                    if crate::voice::matches_wake_phrase(&t.text, phrase, verify_threshold) {
                        phrase_match = true;
                        verify_scope = "cloud_full".into();
                        verify_text = t.text;
                        verify_model = t.provider.to_string();
                        verify_ok = true;
                        verify_error = None;
                    }
                }
                Err(e) => {
                    if verify_error.is_none() {
                        verify_error = Some(format!("verifikasi cloud (audio lengkap) gagal: {e}"));
                    }
                }
            }
        }
        let verify_ms = t0.elapsed().as_millis() as u64;
        let decision = decide_verification(
            &mode,
            phrase_match,
            cmd_has_command,
            cmd_nonempty,
            speech_ms,
            verify_ok,
        );
        return WakeVerifyOutcome {
            mode,
            decision,
            phrase_match,
            verify_text,
            pre_text,
            full_text,
            verify_scope,
            verify_model,
            verify_ms,
            verify_error,
        };
    }

    // Cloud failed (network/provider). Local strict verifier is the safety net.
    let mut out = verify_wake_turn(
        paths, &cfg.audio, phrase, cmd_text, samples, preroll, speech_ms,
    );
    out.verify_scope = "local_fallback".into();
    let prior = verify_error.unwrap_or_else(|| "verifikasi cloud gagal".into());
    out.verify_error = Some(prior);
    out.verify_ms = t0.elapsed().as_millis() as u64;
    out
}

impl Worker {
    pub(crate) fn new(shared: Shared, paths: AppPaths, rx: Receiver<BackendMsg>) -> Option<Self> {
        let db = match Database::open(&paths.db_file()) {
            Ok(db) => db,
            Err(e) => {
                eprintln!(
                    "xyrion backend: gagal membuka database {}: {e}",
                    paths.db_file().display()
                );
                crate::state::with_shared(&shared, |s| {
                    s.add_activity(
                        ActivityKind::Error,
                        "Database gagal dibuka",
                        truncate_exact(&e, 160),
                        Some(e.clone()),
                        false,
                    );
                    s.toast(format!("Database gagal dibuka: {e}"), true);
                });
                match Database::open_in_memory() {
                    Ok(db) => {
                        crate::state::with_shared(&shared, |s| {
                            s.toast(
                                "Database sementara (in-memory) dipakai; data tidak tersimpan.",
                                true,
                            );
                        });
                        db
                    }
                    Err(e2) => {
                        eprintln!("xyrion backend: fatal: gagal membuat database in-memory: {e2}");
                        return None;
                    }
                }
            }
        };
        let cancel: Arc<AtomicBool> = crate::state::with_shared(&shared, |s| s.cancel.clone());
        let (update_tx, update_rx) = mpsc::channel::<UpdateTaskResult>();
        Some(Self {
            shared,
            paths,
            rx,
            pending: VecDeque::new(),
            db,
            skills: SkillRegistry::default(),
            mcp: mcp::McpManager::new(),
            cancel,
            session_id: String::new(),
            shutdown: false,
            background: false,
            last_used: std::collections::HashMap::new(),
            pending_update: None,
            update_tx,
            update_rx,
            update_checking: false,
            update_installing: false,
            last_update_check: None,
            last_update_channel: String::new(),
            finish_listening: None,
            wake_train_cancel: Arc::new(AtomicBool::new(false)),
            wake_origin_listening: false,
            wake_false_triggers: Vec::new(),
            pending_images: Vec::new(),
            live: None,
            live_shot_sent: Arc::new(AtomicBool::new(false)),
            live_turn_tools: Vec::new(),
            live_verify_left: 2,
            turn_screen: serde_json::Value::Null,
            turn_reasoning_tokens: 0,
            turn_kind: "user",
            scheduled_ask: false,
            scheduled_ask_speak: false,
            scheduled_ask_timeout: None,
            timed_out_question: None,
        })
    }

    // ── small shared-state helpers ──────────────────────────────────────────

    pub(crate) fn config(&self) -> crate::config::Config {
        crate::state::with_shared(&self.shared, |s| s.config.clone())
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Set orb state + status. In background mode only the status is updated so
    /// the orb stays Idle while a silent job runs.
    pub(crate) fn set_state(&mut self, state: AssistantState, status: impl Into<String>) {
        let status = status.into();
        if self.background {
            crate::state::with_shared(&self.shared, |s| s.status = status);
        } else {
            crate::state::with_shared(&self.shared, |s| s.set_state(state, status));
        }
    }

    pub(crate) fn mark_stopped(&mut self) {
        crate::state::with_shared(&self.shared, |s| {
            if s.state == AssistantState::Idle {
                s.status = "Dihentikan".into();
            } else {
                s.set_state(AssistantState::Idle, "Dihentikan");
            }
        });
    }

    /// Process control messages while waiting on a blocking operation. Returns
    /// true when the current turn should abort (Stop/Shutdown/barge-in).
    pub(crate) fn pump_control(&mut self, barge_in: bool) -> bool {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BackendMsg::Stop => {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.wake_origin_listening = false;
                    crate::state::with_shared(&self.shared, |s| s.wake_verifying = false);
                    crate::voice::clear_pending_wake(&self.paths);
                    self.mark_stopped();
                }
                BackendMsg::Shutdown => {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.wake_origin_listening = false;
                    crate::state::with_shared(&self.shared, |s| s.wake_verifying = false);
                    crate::voice::clear_pending_wake(&self.paths);
                    self.shutdown = true;
                }
                BackendMsg::Confirm { id, approved } => {
                    crate::state::resolve_confirm(&self.shared, id, approved);
                }
                // Memory / Inbox UI mutations only touch SQLite + SharedState,
                // so service them immediately even while a turn is waiting on
                // the LLM, TTS, recording, a question or a confirmation modal.
                BackendMsg::DeleteFact(id) => self.handle_delete_fact(id),
                BackendMsg::AddFact(content) => self.handle_add_fact(content),
                BackendMsg::DeleteNote(id) => self.handle_delete_note(id),
                BackendMsg::MarkInboxRead(id) => self.handle_mark_inbox_read(id),
                BackendMsg::ClearInbox => self.handle_clear_inbox(),
                BackendMsg::FinishListening => {
                    if let Some(flag) = &self.finish_listening {
                        flag.store(true, Ordering::SeqCst);
                    }
                }
                BackendMsg::WakeTrainCancel => self.handle_wake_train_cancel(),
                BackendMsg::StartListening | BackendMsg::UserText { .. } if barge_in => {
                    // Barge-in: cut the current TTS and handle the new input next.
                    self.cancel.store(true, Ordering::SeqCst);
                    self.pending.push_back(msg);
                }
                // Wake events are ignored while a turn/operation is already busy;
                // drop the pending pre-roll so it cannot leak into a later turn.
                BackendMsg::WakeDetected => {
                    crate::voice::clear_pending_wake(&self.paths);
                }
                other => self.pending.push_back(other),
            }
        }
        self.cancelled() || self.shutdown
    }

    /// Wait for a helper thread's result, polling control messages every 40 ms.
    /// Returns `None` when cancelled / barge-in / shutdown / sender dropped.
    pub(crate) fn wait_result<T>(&mut self, rx: &Receiver<T>, barge_in: bool) -> Option<T> {
        loop {
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(v) => return Some(v),
                Err(RecvTimeoutError::Timeout) => {
                    if self.pump_control(barge_in) {
                        return None;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// Run a blocking pure function on a helper thread, keeping Stop responsive.
    pub(crate) fn run_interruptible<T: Send + 'static>(
        &mut self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("xyrion-task".into())
            .spawn(move || {
                let _ = tx.send(f());
            });
        if spawned.is_err() {
            return None;
        }
        self.wait_result(&rx, false)
    }

    // ── refresh helpers ─────────────────────────────────────────────────────

    pub(crate) fn refresh_facts(&mut self) {
        match self.db.list_facts() {
            Ok(list) => crate::state::with_shared(&self.shared, |s| {
                s.facts = list;
                s.facts_epoch = s.facts_epoch.wrapping_add(1);
            }),
            Err(e) => eprintln!("xyrion: gagal memuat fakta: {e}"),
        }
    }

    pub(crate) fn refresh_notes(&mut self) {
        match self.db.list_notes() {
            Ok(list) => crate::state::with_shared(&self.shared, |s| {
                s.notes = list;
                s.notes_epoch = s.notes_epoch.wrapping_add(1);
            }),
            Err(e) => eprintln!("xyrion: gagal memuat catatan: {e}"),
        }
    }

    /// Lightweight UI mutations that are safe to service while a turn / TTS /
    /// recording / confirmation is in progress. Without this, deleting a fact
    /// in the Memory tab stayed visually stuck until the running turn finished
    /// (the message waited in `pending`), which looked like "Delete does
    /// nothing until I close and reopen the dashboard".
    pub(crate) fn handle_delete_fact(&mut self, id: i64) {
        match self.db.delete_fact(id) {
            Ok(()) => self.refresh_facts(),
            Err(e) => {
                // Bump the epoch even on failure so an optimistic UI row that
                // was hidden while pending reappears with the error toast.
                crate::state::with_shared(&self.shared, |s| {
                    s.facts_epoch = s.facts_epoch.wrapping_add(1);
                    s.toast(format!("Gagal menghapus fakta: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_add_fact(&mut self, content: String) {
        let content = content.trim().to_string();
        if content.is_empty() {
            return;
        }
        match self.db.add_fact(&content) {
            Ok(added) => {
                self.refresh_facts();
                if added {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast("Fakta ditambahkan ke memori", false);
                    });
                }
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menambah fakta: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_delete_note(&mut self, id: i64) {
        match self.db.delete_note(id) {
            Ok(()) => self.refresh_notes(),
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.notes_epoch = s.notes_epoch.wrapping_add(1);
                    s.toast(format!("Gagal menghapus catatan: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_mark_inbox_read(&mut self, id: i64) {
        match self.db.mark_inbox_read(id) {
            Ok(()) => self.refresh_inbox(),
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menandai inbox: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_clear_inbox(&mut self) {
        match self.db.clear_inbox() {
            Ok(()) => self.refresh_inbox(),
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membersihkan inbox: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn refresh_inbox(&mut self) {
        let limit = self.config().jobs.inbox_limit.clamp(20, 2000);
        match self.db.list_inbox(limit) {
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.inbox = list),
            Err(e) => eprintln!("xyrion: gagal memuat inbox: {e}"),
        }
    }

    pub(crate) fn refresh_jobs(&mut self) {
        match self.db.list_jobs() {
            Ok(mut list) => {
                for job in list.iter_mut() {
                    job.schedule_desc = crate::backend::tools::jobs::describe_job(job);
                }
                crate::state::with_shared(&self.shared, |s| s.jobs = list)
            }
            Err(e) => eprintln!("xyrion: gagal memuat job: {e}"),
        }
    }

    pub(crate) fn refresh_job_runs(&mut self) {
        let limit = match self.config().jobs.history_limit {
            0 => 500,
            n => n.clamp(1, 500),
        };
        match self.db.list_job_runs(limit) {
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.job_runs = list),
            Err(e) => eprintln!("xyrion: gagal memuat riwayat job: {e}"),
        }
    }

    pub(crate) fn refresh_usage(&mut self) {
        match self.db.usage_totals() {
            Ok(u) => crate::state::with_shared(&self.shared, |s| s.usage = u),
            Err(e) => eprintln!("xyrion: gagal memuat usage: {e}"),
        }
    }

    /// Rebuild `shared.skills` from the in-memory registry + last-used map.
    pub(crate) fn publish_skills(&mut self) {
        let infos = skills::skill_infos(&self.skills, &self.last_used);
        crate::state::with_shared(&self.shared, |s| s.skills = infos);
    }

    pub(crate) fn reload_skills_state(&mut self) {
        self.skills = SkillRegistry::load(&self.paths.skills_dir());
        self.publish_skills();
    }

    pub(crate) fn refresh_all(&mut self) {
        self.refresh_facts();
        self.refresh_notes();
        self.refresh_inbox();
        self.refresh_jobs();
        self.refresh_job_runs();
        self.refresh_usage();
        self.publish_skills();
    }

    // ── run loop ────────────────────────────────────────────────────────────

    pub(crate) fn run(&mut self) {
        self.startup();
        let mut last_poll = Instant::now();
        loop {
            self.poll_update_tasks();
            if self.shutdown {
                break;
            }
            if let Some(msg) = self.pending.pop_front() {
                self.handle_msg(msg);
                self.maybe_poll_jobs(&mut last_poll);
                self.maybe_auto_update_check();
                continue;
            }
            let interval = self.poll_interval();
            let elapsed = last_poll.elapsed();
            let mut wait = if elapsed >= interval {
                Duration::from_millis(10)
            } else {
                (interval - elapsed).max(Duration::from_millis(10))
            };
            if self.update_checking || self.update_installing {
                // Poll the update task result channel more often while it runs.
                wait = wait.min(Duration::from_millis(80));
            }
            match self.rx.recv_timeout(wait) {
                Ok(msg) => {
                    self.handle_msg(msg);
                    self.maybe_poll_jobs(&mut last_poll);
                    self.maybe_auto_update_check();
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.poll_update_tasks();
                    self.maybe_poll_jobs(&mut last_poll);
                    self.maybe_auto_update_check();
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // The UI/owner dropped the sender; fire anything due and exit.
                    self.maybe_poll_jobs(&mut last_poll);
                    break;
                }
            }
        }
        self.mcp.reset();
        if !self.shutdown {
            // Sender disconnected (app closing): leave state as-is.
        }
    }

    fn poll_interval(&self) -> Duration {
        let ms = self.config().jobs.poll_interval_ms.clamp(100, 5000);
        Duration::from_millis(ms)
    }

    fn maybe_poll_jobs(&mut self, last_poll: &mut Instant) {
        let interval = self.poll_interval();
        if last_poll.elapsed() >= interval {
            self.poll_jobs();
            *last_poll = Instant::now();
        }
    }

    fn startup(&mut self) {
        let _ = self.paths.ensure_dirs();
        match skills::materialize_builtins(&self.paths) {
            Ok(n) if n > 0 => {
                eprintln!(
                    "xyrion: {} file skill bawaan ditulis ke {}",
                    n,
                    self.paths.skills_dir().display()
                );
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("xyrion: gagal menulis skill bawaan: {e}");
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Error,
                        "Skill bawaan gagal ditulis",
                        truncate_exact(&e, 160),
                        Some(e.clone()),
                        false,
                    );
                    s.toast(format!("Skill bawaan gagal ditulis: {e}"), true);
                });
            }
        }
        self.reload_skills_state();
        match self.restore_or_create_session() {
            Ok(id) => {
                self.session_id = id;
            }
            Err(e) => {
                eprintln!("xyrion: gagal membuat sesi: {e}");
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Error,
                        "Sesi gagal dibuat",
                        truncate_exact(&e, 160),
                        Some(e.clone()),
                        false,
                    );
                    s.toast(format!("Gagal membuat sesi: {e}"), true);
                });
            }
        }
        self.refresh_all();
        crate::wake_train::refresh_model_info(&self.shared, &self.paths);
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Idle, "Siap");
            let summary = format!(
                "{} skill · {} fakta · {} catatan · {} job",
                s.skills.len(),
                s.facts.len(),
                s.notes.len(),
                s.jobs.len()
            );
            s.add_activity(ActivityKind::System, "Xyrion siap", summary, None, true);
        });
        self.refresh_voice_catalog();
        // Fire missed jobs once (default; `jobs.catch_up = "skip"` records them
        // as missed instead). Runs after state is Idle; an `ask` catch-up may
        // wait for the user (bounded by `jobs.ask_timeout_s`).
        self.catch_up_jobs();
        // Auto update check on startup (non-blocking; result polled in the run loop).
        self.maybe_auto_update_check();
    }

    /// Restore the most recent session + visible chat history from SQLite.
    pub(crate) fn restore_or_create_session(&mut self) -> Result<String, String> {
        let sessions = self.db.list_sessions().unwrap_or_default();
        // Restore the most recently ACTIVE session (by last message time), not
        // simply the first list row — pinned sessions sort first but are not
        // necessarily the last conversation the user had.
        let by_activity = |a: &&crate::db::SessionSummary, b: &&crate::db::SessionSummary| {
            a.last_at
                .cmp(&b.last_at)
                .then(a.created_at.cmp(&b.created_at))
        };
        let latest = sessions
            .iter()
            .filter(|s| s.message_count > 0)
            .max_by(by_activity)
            .or_else(|| sessions.iter().max_by(by_activity))
            .map(|s| s.id.clone());
        if let Some(id) = latest {
            self.load_session_conversation(&id);
            self.session_id = id.clone();
            // Keep SharedState in sync: the session pill, sidebar highlight and
            // wake/new-chat logic all key off `active_session`.
            crate::state::with_shared(&self.shared, |s| s.active_session = id.clone());
            self.refresh_sessions();
            Ok(self.session_id.clone())
        } else {
            let id = self.db.create_session("Percakapan")?;
            self.session_id = id.clone();
            crate::state::with_shared(&self.shared, |s| s.active_session = id.clone());
            self.refresh_sessions();
            Ok(id)
        }
    }

    /// Refresh the shared session list (respecting the current search query).
    pub(crate) fn refresh_sessions(&self) {
        let query = crate::state::with_shared(&self.shared, |s| s.session_query.clone());
        let list = if query.trim().is_empty() {
            self.db.list_sessions()
        } else {
            self.db.search_sessions(&query)
        };
        if let Ok(list) = list {
            crate::state::with_shared(&self.shared, |s| s.sessions = list);
        }
    }

    /// Auto-title the active session from its first user message (no-op once
    /// the title is specific or user-renamed). Refreshes the shared list.
    pub(crate) fn auto_title_current(&self, user_text: &str) {
        if let Ok(Some(_)) = self.db.maybe_auto_title(&self.session_id, user_text) {
            self.refresh_sessions();
        }
    }

    /// Attach a DB row id to the newest still-untagged chat message of `role`.
    pub(crate) fn stamp_last_chat_db_id(&self, role: ChatRole, db_id: i64) {
        crate::state::with_shared(&self.shared, |s| {
            if let Some(m) = s
                .conversation
                .iter_mut()
                .rev()
                .find(|m| m.role == role && m.db_id.is_none())
            {
                m.db_id = Some(db_id);
            }
        });
    }

    /// Replace the visible chat with one session's stored transcript.
    fn load_session_conversation(&self, session_id: &str) {
        let msgs = self.db.session_messages(session_id).unwrap_or_default();
        crate::state::with_shared(&self.shared, |s| {
            s.conversation.clear();
            for (db_id, role, content, created_at) in msgs {
                let chat_role = match role.as_str() {
                    "user" => ChatRole::User,
                    "assistant" => ChatRole::Assistant,
                    _ => continue,
                };
                let time = created_at
                    .get(11..19)
                    .map(|t| t.to_string())
                    .unwrap_or_else(SharedState::now_time);
                s.add_chat_with(chat_role, content, Vec::new(), Some(db_id), &time);
            }
        });
    }

    // ── message dispatch ────────────────────────────────────────────────────

    fn handle_msg(&mut self, msg: BackendMsg) {
        match msg {
            BackendMsg::UserText { text, speak } => {
                self.turn_kind = "user";
                self.handle_user_text(&text, speak);
            }
            BackendMsg::StartListening => {
                self.wake_origin_listening = false;
                crate::state::with_shared(&self.shared, |s| s.wake_verifying = false);
                self.handle_start_listening();
            }
            // Normally consumed by `pump_control` while a recording thread is active.
            // If it arrives while idle it is simply a no-op.
            BackendMsg::FinishListening => {}
            BackendMsg::Stop => {
                self.cancel.store(true, Ordering::SeqCst);
                self.wake_origin_listening = false;
                crate::state::with_shared(&self.shared, |s| s.wake_verifying = false);
                crate::voice::clear_pending_wake(&self.paths);
                self.mark_stopped();
            }
            BackendMsg::Confirm { id, approved } => {
                crate::state::resolve_confirm(&self.shared, id, approved);
            }
            BackendMsg::SettingsChanged => self.handle_settings_changed(),
            BackendMsg::ReloadSkills => self.handle_reload_skills(),
            BackendMsg::RunSkillTest { slug, args_json } => {
                self.handle_run_skill_test(&slug, &args_json)
            }
            BackendMsg::DeleteFact(id) => self.handle_delete_fact(id),
            BackendMsg::AddFact(content) => self.handle_add_fact(content),
            BackendMsg::DeleteNote(id) => self.handle_delete_note(id),
            BackendMsg::DeleteJob(id) => match self.db.delete_job(id) {
                Ok(()) => {
                    self.refresh_jobs();
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Job #{id} dihapus"), false)
                    });
                }
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal menghapus job: {e}"), true)
                    });
                }
            },
            BackendMsg::SaveJob(draft) => self.handle_save_job(&draft),
            BackendMsg::SetJobEnabled { id, enabled } => self.handle_set_job_enabled(id, enabled),
            BackendMsg::SnoozeJob { id, seconds } => self.handle_snooze_job(id, seconds),
            BackendMsg::DuplicateJob(id) => self.handle_duplicate_job(id),
            BackendMsg::ClearJobHistory => self.handle_clear_job_history(),
            BackendMsg::MarkInboxRead(id) => self.handle_mark_inbox_read(id),
            BackendMsg::ClearInbox => self.handle_clear_inbox(),
            BackendMsg::RollbackDiff(id) => self.handle_rollback_diff(id),
            BackendMsg::NewSession => self.handle_new_session(),
            BackendMsg::OpenSession(id) => self.handle_open_session(&id),
            BackendMsg::ResumeSession(id) => self.handle_resume_session(&id),
            BackendMsg::DeleteSession(id) => self.handle_delete_session(&id),
            BackendMsg::RenameSession { id, title } => self.handle_rename_session(&id, &title),
            BackendMsg::PinSession { id, pinned } => self.handle_pin_session(&id, pinned),
            BackendMsg::SearchSessions(query) => self.handle_search_sessions(&query),
            BackendMsg::RefreshSessions => self.refresh_sessions(),
            BackendMsg::ExportSession { id } => self.handle_export_session(id.as_deref()),
            BackendMsg::RegenerateLast => self.handle_regenerate_last(),
            BackendMsg::EditAndResend { db_id, text } => self.handle_edit_and_resend(db_id, &text),
            BackendMsg::RunJob(id) => self.handle_run_job(id),
            BackendMsg::FetchModels {
                profile_name,
                base_url,
                api_key,
            } => {
                crate::backend::models::spawn_fetch(
                    self.shared.clone(),
                    profile_name,
                    base_url,
                    api_key,
                );
            }
            BackendMsg::DownloadVoice { voice_id } => self.handle_download_voice(&voice_id),
            BackendMsg::CheckUpdate => self.start_update_check(true),
            BackendMsg::InstallUpdate => self.handle_install_update(),
            BackendMsg::WakeDetected => self.handle_wake_detected(),
            BackendMsg::WakeTrainStart { phrase, synthetic } => {
                self.handle_wake_train_start(phrase, synthetic)
            }
            BackendMsg::WakeTrainCancel => self.handle_wake_train_cancel(),
            BackendMsg::DeleteWakeModel => self.handle_delete_wake_model(),
            BackendMsg::OpenMedia { title, sources } => self.handle_open_media(title, sources),
            BackendMsg::Shutdown => {
                self.cancel.store(true, Ordering::SeqCst);
                self.shutdown = true;
                self.mcp.reset();
                self.mark_stopped();
            }
        }
    }

    fn handle_settings_changed(&mut self) {
        // Re-read the live config from shared state (UI saves then updates shared).
        let cfg = self.config();
        // v0.15: the Live session captures model/voice/tools/prompt at setup, so
        // a settings change invalidates it. Drop the handle; the next turn opens
        // a fresh session with the new configuration.
        self.live = None;
        // Drop MCP clients so they reconnect lazily with the new server config.
        self.mcp.reset();
        self.wake_false_triggers.clear();
        crate::state::with_shared(&self.shared, |s| {
            s.wake_custom_suppressed_until = None;
            s.wake_paused_until = None;
        });
        self.refresh_all();
        crate::wake_train::refresh_model_info(&self.shared, &self.paths);

        self.refresh_voice_catalog();
        // A changed update channel invalidates the previous auto-check schedule.
        let channel = cfg.updates.channel.trim().to_ascii_lowercase();
        if !channel.is_empty() && channel != self.last_update_channel {
            self.last_update_check = None;
        }
        let profile = cfg
            .active_profile()
            .map(|p| format!("{} / {}", p.name, p.model))
            .unwrap_or_else(|_| "-".into());
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::System,
                "Pengaturan diterapkan",
                format!("profil LLM: {}", profile),
                Some(format!(
                    "profil: {}\nMCP: {} server (akan reconnect saat dibutuhkan)\nhistory_limit: {}\nmax_tool_iterations: {}",
                    profile,
                    cfg.mcp.servers.iter().filter(|m| m.enabled).count(),
                    cfg.llm.history_limit,
                    cfg.llm.max_tool_iterations
                )),
                true,
            );
            s.toast("Pengaturan diterapkan", false);
        });
    }

    // ── voice catalog / download ────────────────────────────────────────────

    pub(crate) fn refresh_voice_catalog(&mut self) {
        let cfg = self.config();
        let catalog = crate::voice::catalog(&self.paths, &cfg.voice);
        crate::state::with_shared(&self.shared, |s| s.voice_catalog = catalog);
        // If the user just switched to an edge voice, prewarm the helper now.
        crate::voice::prewarm_edge(&cfg.voice);
    }

    fn handle_download_voice(&mut self, voice_id: &str) {
        let id = voice_id.trim().to_string();
        if id.is_empty() {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("ID suara kosong; tidak ada yang diunduh", true)
            });
            return;
        }
        let cfg = self.config();
        let voice_cfg = cfg.voice.clone();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::System,
                "Unduh suara",
                format!("Mengunduh voice {}", id),
                None,
                true,
            );
            s.toast(
                format!("Mengunduh suara: {}", truncate_exact(&id, 50)),
                false,
            );
        });
        let id_for_thread = id.clone();
        let shared_for_thread = shared.clone();
        let paths_for_thread = paths.clone();
        let voice_for_thread = voice_cfg.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-voice-dl".into())
            .spawn(move || {
                download_voice_task(
                    shared_for_thread,
                    paths_for_thread,
                    voice_for_thread,
                    id_for_thread,
                );
            });
        if let Err(e) = spawned {
            eprintln!("xyrion: gagal membuat thread unduh suara: {e}");
            // Fallback: run inline (rare: thread spawn failure).
            download_voice_task(shared, paths, voice_cfg, id);
        }
    }

    // ── updater ─────────────────────────────────────────────────────────────

    fn start_update_check(&mut self, manual: bool) {
        if self.update_checking || self.update_installing {
            if manual {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast("Pengecekan/pemasangan update sedang berjalan", false)
                });
            }
            return;
        }
        let cfg = self.config();
        let channel = cfg.updates.channel.clone();
        let channel = if channel.trim().is_empty() {
            "stable".to_string()
        } else {
            channel.trim().to_ascii_lowercase()
        };
        self.update_checking = true;
        self.last_update_check = Some(Instant::now());
        self.last_update_channel = channel.clone();
        crate::state::with_shared(&self.shared, |s| {
            s.update.checking = true;
            s.update.error = None;
            s.update.message = Some(if manual {
                "Memeriksa update...".into()
            } else {
                "Memeriksa update di latar...".into()
            });
        });
        let tx = self.update_tx.clone();
        let shared = self.shared.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-update-check".into())
            .spawn(move || {
                let result = crate::backend::update::check(&shared, &channel);
                let _ = tx.send(UpdateTaskResult::Check { manual, result });
            });
        if let Err(e) = spawned {
            self.update_checking = false;
            let msg = format!("Gagal membuat thread cek update: {e}");
            crate::state::with_shared(&self.shared, |s| {
                s.update.checking = false;
                s.update.error = Some(msg.clone());
                s.update.message = None;
                s.toast(
                    format!("Cek update gagal: {}", truncate_exact(&msg, 100)),
                    true,
                );
            });
        }
    }

    fn maybe_auto_update_check(&mut self) {
        if self.shutdown || self.update_checking || self.update_installing {
            return;
        }
        let cfg = self.config();
        if !cfg.updates.auto_check {
            return;
        }
        let idle = crate::state::with_shared(&self.shared, |s| {
            s.state == AssistantState::Idle && !s.update.installing
        });
        if !idle {
            return;
        }
        let hours = cfg.updates.check_interval_hours.clamp(1, 24 * 30);
        let interval = Duration::from_secs(hours * 3600);
        let due = match self.last_update_check {
            None => true,
            Some(t) => t.elapsed() >= interval,
        };
        if due {
            self.start_update_check(false);
        }
    }

    fn poll_update_tasks(&mut self) {
        loop {
            match self.update_rx.try_recv() {
                Ok(UpdateTaskResult::Check { manual, result }) => {
                    self.finish_update_check(manual, result)
                }
                Ok(UpdateTaskResult::Install { plan, result }) => {
                    self.finish_update_install(plan, result)
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    fn finish_update_check(
        &mut self,
        manual: bool,
        result: Result<Option<crate::backend::update::UpdatePlan>, String>,
    ) {
        self.update_checking = false;
        match result {
            Ok(Some(plan)) => {
                let version = plan.version.clone();
                let tag = plan.tag.clone();
                let notes = plan.notes.clone();
                let prerelease = plan.prerelease;
                self.pending_update = Some(plan);
                let info = UpdateInfo {
                    version: version.clone(),
                    tag: tag.clone(),
                    notes: notes.clone(),
                    html_url: String::new(),
                    published_at: String::new(),
                    prerelease,
                };
                let detail = if notes.trim().is_empty() {
                    format!(
                        "Versi: {}\nTag: {}\nPrerelease: {}",
                        version, tag, prerelease
                    )
                } else {
                    format!(
                        "Versi: {}\nTag: {}\nPrerelease: {}\n\n{}",
                        version,
                        tag,
                        prerelease,
                        truncate_chars(&notes, 3000)
                    )
                };
                crate::state::with_shared(&self.shared, |s| {
                    s.update.checking = false;
                    s.update.error = None;
                    s.update.available = Some(info);
                    s.update.message = Some(format!("Update tersedia: {} ({})", version, tag));
                    s.add_activity(
                        ActivityKind::System,
                        "Update tersedia",
                        format!("{} ({})", version, tag),
                        Some(detail),
                        true,
                    );
                    s.toast(format!("Update tersedia: {}", version), false);
                });
            }
            Ok(None) => {
                self.pending_update = None;
                let current = crate::version().to_string();
                crate::state::with_shared(&self.shared, |s| {
                    s.update.checking = false;
                    s.update.error = None;
                    s.update.available = None;
                    s.update.message = Some(format!("Sudah memakai versi terbaru (v{})", current));
                    if manual {
                        s.add_activity(
                            ActivityKind::System,
                            "Cek update",
                            format!("Sudah versi terbaru (v{})", current),
                            None,
                            true,
                        );
                        s.toast("Sudah memakai versi terbaru", false);
                    }
                });
            }
            Err(e) => {
                let short = truncate_exact(&e, 160).to_string();
                crate::state::with_shared(&self.shared, |s| {
                    s.update.checking = false;
                    s.update.error = Some(e.clone());
                    s.update.message = None;
                    if manual {
                        s.add_activity(
                            ActivityKind::Error,
                            "Cek update gagal",
                            short.clone(),
                            Some(e.clone()),
                            false,
                        );
                        s.toast(
                            format!("Cek update gagal: {}", truncate_exact(&e, 100)),
                            true,
                        );
                    }
                });
            }
        }
    }

    fn handle_install_update(&mut self) {
        if self.update_installing {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("Pemasangan update sedang berjalan", false)
            });
            return;
        }
        let Some(plan) = self.pending_update.take() else {
            let msg = "Belum ada update yang siap dipasang. Cek update dulu.".to_string();
            crate::state::with_shared(&self.shared, |s| {
                s.update.error = Some(msg.clone());
                s.toast(msg, true);
            });
            return;
        };
        self.update_installing = true;
        let version = plan.version.clone();
        let tag = plan.tag.clone();
        crate::state::with_shared(&self.shared, |s| {
            s.update.installing = true;
            s.update.error = None;
            s.update.message = Some(format!("Memasang update {}...", version));
            s.add_activity(
                ActivityKind::System,
                "Memasang update",
                format!("{} ({})", version, tag),
                Some(format!(
                    "Versi: {}\nTag: {}\nMengunduh, memverifikasi SHA256, lalu memasang...",
                    version, tag
                )),
                true,
            );
            s.toast(format!("Memasang update: {}", version), false);
        });
        let tx = self.update_tx.clone();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-update-install".into())
            .spawn(move || {
                let result = crate::backend::update::install(&shared, &paths, &plan);
                let _ = tx.send(UpdateTaskResult::Install { plan, result });
            });
        if let Err(e) = spawned {
            self.update_installing = false;
            let msg = format!("Gagal membuat thread pemasangan update: {e}");
            crate::state::with_shared(&self.shared, |s| {
                s.update.installing = false;
                s.update.error = Some(msg.clone());
                s.update.message = None;
                s.toast(format!("Update gagal: {}", truncate_exact(&msg, 100)), true);
            });
        }
    }

    fn finish_update_install(
        &mut self,
        plan: crate::backend::update::UpdatePlan,
        result: Result<(), String>,
    ) {
        self.update_installing = false;
        match result {
            Ok(()) => {
                let msg =
                    "Update terpasang. Mulai ulang aplikasi untuk memakai versi baru.".to_string();
                crate::state::with_shared(&self.shared, |s| {
                    s.update.installing = false;
                    s.update.error = None;
                    s.update.message = Some(msg.clone());
                    s.toast(msg, false);
                });
            }
            Err(e) => {
                // Keep the plan so the user can retry InstallUpdate without re-checking.
                self.pending_update = Some(plan);
                let short = truncate_exact(&e, 180).to_string();
                crate::state::with_shared(&self.shared, |s| {
                    s.update.installing = false;
                    s.update.error = Some(e.clone());
                    s.update.message = None;
                    s.toast(format!("Update gagal: {}", truncate_exact(&e, 100)), true);
                    s.add_activity(
                        ActivityKind::Error,
                        "Update gagal",
                        short.clone(),
                        Some(e.clone()),
                        false,
                    );
                });
            }
        }
    }

    /// Open a media preview artifact requested by the UI (drag & drop, inline
    /// image click, gallery button). Media files stay display-only: the same
    /// sensitive-path guard as `tampilkan` applies via `media::build_spec`.
    fn handle_open_media(&mut self, title: Option<String>, sources: Vec<String>) {
        if sources.is_empty() {
            return;
        }
        let cfg = crate::state::with_shared(&self.shared, |s| s.config.clone());
        let mctx = crate::media::MediaCtx::from_config(&self.paths, &cfg);
        match crate::media::build_spec(&sources, None, &mctx) {
            Ok(spec) => {
                let title = title
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| spec.first_title())
                    .unwrap_or_else(|| "Media".into());
                let label = title.clone();
                crate::state::with_shared(&self.shared, |s| {
                    s.add_media_artifact(title, spec);
                    s.toast(format!("Jendela media: {label}"), false);
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Media gagal dibuka: {}", e.message), true)
                });
            }
        }
    }

    // ── in-app wake-word training ───────────────────────────────────────────

    fn handle_wake_train_start(&mut self, phrase: String, synthetic: bool) {
        let (active, idle) = crate::state::with_shared(&self.shared, |s| {
            (s.wake_train.active, s.state == AssistantState::Idle)
        });
        if active {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(
                    "Pelatihan wake masih berjalan — tunggu selesai atau batalkan.",
                    true,
                )
            });
            return;
        }
        if !idle {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(
                    "Tunggu Xyrion selesai bicara/mikir dulu sebelum mulai latih wake.",
                    true,
                )
            });
            return;
        }
        // A fresh training run clears the false-trigger circuit breaker.
        self.wake_false_triggers.clear();
        crate::state::with_shared(&self.shared, |s| {
            s.wake_custom_suppressed_until = None;
            s.wake_paused_until = None;
        });
        if let Err(e) = crate::wake_train::start_training(
            self.shared.clone(),
            self.paths.clone(),
            phrase,
            synthetic,
            self.wake_train_cancel.clone(),
        ) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Tidak bisa mulai latih wake: {e}"), true)
            });
        }
    }

    fn handle_wake_train_cancel(&mut self) {
        let active = crate::state::with_shared(&self.shared, |s| s.wake_train.active);
        if !active {
            return;
        }
        crate::wake_train::request_cancel(&self.wake_train_cancel);
        crate::state::with_shared(&self.shared, |s| {
            s.wake_train.message = "Membatalkan pelatihan…".into();
        });
    }

    fn handle_delete_wake_model(&mut self) {
        let active = crate::state::with_shared(&self.shared, |s| s.wake_train.active);
        if active {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("Batalkan pelatihan dulu sebelum menghapus model.", true)
            });
            return;
        }
        self.wake_false_triggers.clear();
        match crate::wake_train::delete_model(&self.paths) {
            Ok(()) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.wake_train.model = None;
                    s.wake_train.result = None;
                    s.wake_train.error = None;
                    s.wake_train.stage = "idle".into();
                    s.wake_train.message = String::new();
                    s.wake_train.progress = 0.0;
                    s.wake_custom_suppressed_until = None;
                    s.wake_paused_until = None;
                });
                crate::wake_train::refresh_model_info(&self.shared, &self.paths);
                crate::state::with_shared(&self.shared, |s| {
                    s.toast("Model wake pribadi & rekaman latih dihapus.", false);
                    s.add_activity(
                        ActivityKind::Wake,
                        "Model wake pribadi dihapus",
                        "Engine auto kembali ke KWS/Whisper".to_string(),
                        Some(format!(
                            "model: {}\nrekaman: {}",
                            crate::wake_train::model_dir(&self.paths).display(),
                            crate::wake_train::training_root(&self.paths).display()
                        )),
                        true,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menghapus model wake: {e}"), true)
                });
            }
        }
    }

    fn handle_wake_detected(&mut self) {
        let idle = crate::state::with_shared(&self.shared, |s| s.state == AssistantState::Idle);
        if !idle {
            // Busy (thinking/executing/speaking/listening): ignore the wake event
            // and drop its pending pre-roll so it cannot leak into a later turn.
            crate::voice::clear_pending_wake(&self.paths);
            return;
        }
        self.wake_origin_listening = true;
        crate::state::with_shared(&self.shared, |s| s.wake_verifying = true);
        self.handle_start_listening();
    }

    /// Decide the reaction to one more wake-origin false trigger.
    /// Returns `(suppress_custom_model, pause_all_wake)`.
    ///
    /// * 1 false trigger     -> just ignore the transcript + cooldown (wake loop).
    /// * 2 within 90 s       -> pause all wake listening for 60 s.
    /// * 3 within 90 s       -> bypass the custom model for 120 s (KWS/Whisper).
    ///
    /// Pausing at 3 (old value) was too aggressive for strict verification: a
    /// single YouTube clip that trips the model twice should not silence wake
    /// for a minute, while a genuine false-trigger burst still pauses quickly.
    fn false_trigger_actions(count: usize, custom_active: bool) -> (bool, bool) {
        (custom_active && count >= 3, count >= 2)
    }

    /// Log one `verification` event to `logs/wake.jsonl`.
    fn log_verification_event(
        &self,
        verify: &WakeVerifyOutcome,
        cmd_text: &str,
        speech_ms: u32,
        detection_meta: Option<&Value>,
    ) {
        let mut ev = serde_json::Map::new();
        ev.insert("event".into(), json!("verification"));
        ev.insert("accepted".into(), json!(verify.decision.accepted()));
        ev.insert("mode".into(), json!(verify.mode));
        ev.insert("cmd".into(), json!(cmd_text));
        ev.insert("pre".into(), json!(verify.pre_text));
        ev.insert("verify_scope".into(), json!(verify.verify_scope));
        if !verify.full_text.is_empty() {
            ev.insert("full".into(), json!(verify.full_text));
        }
        ev.insert("ms".into(), json!(verify.verify_ms));
        ev.insert("model".into(), json!(verify.verify_model));
        ev.insert("reason".into(), json!(verify.decision.label()));
        ev.insert("phrase_match".into(), json!(verify.phrase_match));
        ev.insert("speech_ms".into(), json!(speech_ms));
        if let Some(m) = detection_meta {
            for key in ["score", "rms", "gate", "engine"] {
                if let Some(v) = m.get(key) {
                    ev.insert(key.into(), v.clone());
                }
            }
        }
        crate::voice::log_wake_event(&self.paths, Value::Object(ev));
    }

    /// A wake-origin turn was rejected by the two-stage verification: never
    /// send it to the LLM/TTS. Save `pre-roll + command` to
    /// `wake-training/hard-negatives/false-<ts>.wav` (+ `.json` metadata),
    /// show Activity + toast "Bukan panggilan — diabaikan", feed the
    /// false-trigger breaker (pause at >=2, suppress custom at >=3 within 90 s)
    /// and log `saved_false_neg`. State returns to Idle.
    fn handle_verified_wake_reject(
        &mut self,
        verify: &WakeVerifyOutcome,
        cmd_text: &str,
        phrase: &str,
        stt_engine: &str,
        speech_ms: u32,
        preroll: &[f32],
        command_samples: &[f32],
        detection_meta: Option<&Value>,
    ) {
        let reason = verify.decision.reject_reason().unwrap_or("no_speech");
        let now = Instant::now();
        self.wake_false_triggers
            .retain(|t| now.duration_since(*t) < Duration::from_secs(90));
        self.wake_false_triggers.push(now);
        let count = self.wake_false_triggers.len();
        let cfg = self.config();
        let engine_name = cfg.audio.wake_engine.trim().to_ascii_lowercase();
        let custom_active = matches!(engine_name.as_str(), "auto" | "custom")
            && crate::wake_train::custom_model_available(&self.paths);
        let (suppress_custom, pause_all) = Self::false_trigger_actions(count, custom_active);

        // Auto-save the rejected clip (pre-roll + command) as a hard negative.
        let mut combined = Vec::with_capacity(preroll.len() + command_samples.len());
        combined.extend_from_slice(preroll);
        combined.extend_from_slice(command_samples);
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let mut meta = serde_json::Map::new();
        meta.insert("kind".into(), json!("false_negative"));
        meta.insert("source".into(), json!("auto"));
        meta.insert("reason".into(), json!(reason));
        meta.insert("cmd".into(), json!(cmd_text));
        meta.insert("pre".into(), json!(verify.pre_text));
        meta.insert("verify_scope".into(), json!(verify.verify_scope));
        if !verify.full_text.is_empty() {
            meta.insert("full".into(), json!(verify.full_text));
        }
        meta.insert("phrase".into(), json!(phrase));
        meta.insert("at".into(), json!(at));
        meta.insert("verify_ms".into(), json!(verify.verify_ms));
        meta.insert("model".into(), json!(verify.verify_model));
        meta.insert("mode".into(), json!(verify.mode));
        meta.insert("speech_ms".into(), json!(speech_ms));
        meta.insert("stt_engine".into(), json!(stt_engine));
        if let Some(m) = detection_meta {
            for key in ["score", "rms", "gate", "engine"] {
                if let Some(v) = m.get(key) {
                    meta.insert(key.into(), v.clone());
                }
            }
        }
        let saved = if combined.len() >= 1_600 {
            crate::voice::save_wake_clip(
                &self.paths,
                "wrong",
                "false",
                &combined,
                &Value::Object(meta),
            )
        } else {
            Err("klip terlalu pendek untuk disimpan (pre-roll + perintah kosong)".to_string())
        };
        let (clip_wav, clip_json, save_err) = match &saved {
            Ok((wav, json_path)) => (
                Some(wav.display().to_string()),
                Some(json_path.display().to_string()),
                None,
            ),
            Err(e) => (None, None, Some(e.clone())),
        };
        if let Some(wav) = &clip_wav {
            crate::voice::log_wake_event(
                &self.paths,
                json!({
                    "event": "saved_false_neg",
                    "file": wav,
                    "meta": clip_json,
                    "reason": reason,
                    "cmd": cmd_text,
                    "pre": verify.verify_text,
                    "verify_ms": verify.verify_ms,
                    "model": verify.verify_model,
                    "mode": verify.mode,
                    "score": detection_meta.and_then(|m| m.get("score")).cloned(),
                }),
            );
        } else if let Some(e) = &save_err {
            crate::voice::log_wake_event(
                &self.paths,
                json!({"event": "save_error", "kind": "false_negative", "reason": reason, "error": e}),
            );
        }

        let heard_src = if !cmd_text.trim().is_empty() {
            cmd_text
        } else {
            verify.verify_text.as_str()
        };
        let heard = crate::backend::truncate_exact(heard_src.trim(), 90);
        let mode = verify.mode.clone();
        let pre_text = verify.verify_text.clone();
        let verify_ms = verify.verify_ms;
        let model = verify.verify_model.clone();
        let verify_error = verify.verify_error.clone();
        crate::state::with_shared(&self.shared, |s| {
            s.voice_interim.clear();
            s.wake_verifying = false;
            s.set_state(AssistantState::Idle, "Siap");
            s.status = "Bukan panggilan — diabaikan".into();
            let mut detail = format!(
                "alasan: {reason}\nfrasa wake: \"{phrase}\"\nterdengar: \"{heard}\"\nmode verifikasi: {mode}\nverifikasi (pre+perintah): \"{pre_text}\"\nSTT perintah: {stt_engine}\nmodel verifikasi: {}\nwaktu verifikasi: {verify_ms} ms\nenergi bicara: {speech_ms} ms (minimum {} ms)\nfalse trigger ke-{count} dalam 90 dtk",
                if model.is_empty() { "-" } else { model.as_str() },
                crate::voice::WAKE_MIN_SPEECH_MS
            );
            if let Some(err) = &verify_error {
                detail.push_str(&format!("\nverifikasi gagal: {err}"));
            }
            match &clip_wav {
                Some(wav) => detail.push_str(&format!("\nklip hard-negative: {wav}")),
                None => detail.push_str(&format!(
                    "\nklip hard-negative gagal disimpan: {}",
                    save_err.as_deref().unwrap_or("-")
                )),
            }
            if suppress_custom {
                detail.push_str("\nmodel pribadi dijeda 120 dtk (fallback KWS/Whisper)");
            }
            if pause_all {
                detail.push_str("\nwake dijeda 60 dtk");
            }
            s.add_activity(
                ActivityKind::Wake,
                "Bukan panggilan — diabaikan",
                format!("Terdengar: \"{heard}\""),
                Some(detail),
                false,
            );
            let mut msg = "Bukan panggilan — diabaikan".to_string();
            if clip_wav.is_some() {
                msg.push_str(" (klip disimpan)");
            }
            if suppress_custom {
                s.wake_custom_suppressed_until = Some(now + Duration::from_secs(120));
                msg.push_str(
                    " Model pribadi dijeda 2 menit — memakai KWS/Whisper. Latih ulang dengan rekaman negatif media/obrolan/ruangan.",
                );
            }
            if pause_all {
                s.wake_paused_until = Some(now + Duration::from_secs(60));
                msg.push_str(" Wake dijeda 60 detik karena false trigger berulang.");
            }
            s.toast(msg.clone(), false);
        });
        // From the tray there is no visible app window: make the rejection
        // visible on the overlay for 1.2 s and hide the orb immediately (the
        // normal 6 s auto-hide would feel like the orb is stuck).
        crate::overlay::hide_orb(&self.shared);
        let _ = crate::overlay::toast(&self.shared, "Bukan panggilan — diabaikan", 1200);
    }

    fn handle_reload_skills(&mut self) {
        self.reload_skills_state();
        crate::state::with_shared(&self.shared, |s| {
            let n = s.skills.len();
            s.add_activity(
                ActivityKind::Skill,
                "Skills dimuat ulang",
                format!("{n} skill terdaftar"),
                None,
                true,
            );
            s.toast(format!("{n} skill dimuat ulang"), false);
        });
    }

    fn handle_new_session(&mut self) {
        match self.db.create_session("Percakapan baru") {
            Ok(id) => {
                self.session_id = id.clone();
                crate::state::with_shared(&self.shared, |s| {
                    s.active_session = id;
                    s.viewing_session = None;
                    s.conversation.clear();
                    s.set_state(AssistantState::Idle, "Siap");
                    s.add_activity(
                        ActivityKind::System,
                        "Sesi baru",
                        "Percakapan baru dimulai",
                        None,
                        true,
                    );
                });
                self.refresh_sessions();
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membuat sesi baru: {e}"), true)
                });
            }
        }
    }

    // ── v0.18 session history ───────────────────────────────────────────────

    pub(crate) fn handle_open_session(&mut self, id: &str) {
        if !matches!(self.db.session_title(id), Ok(Some(_))) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("Sesi tidak ditemukan", true);
            });
            self.refresh_sessions();
            return;
        }
        self.load_session_conversation(id);
        crate::state::with_shared(&self.shared, |s| {
            s.viewing_session = Some(id.to_string());
            s.assistant_interim.clear();
            s.voice_interim.clear();
            s.set_state(AssistantState::Idle, "Melihat sesi lama");
        });
    }

    pub(crate) fn handle_resume_session(&mut self, id: &str) {
        if !matches!(self.db.session_title(id), Ok(Some(_))) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("Sesi tidak ditemukan", true);
            });
            self.refresh_sessions();
            return;
        }
        self.session_id = id.to_string();
        // Drop the warm Live session so the next turn seeds its history from
        // this session's transcript instead of the previous conversation.
        self.live = None;
        self.load_session_conversation(id);
        crate::state::with_shared(&self.shared, |s| {
            s.active_session = id.to_string();
            s.viewing_session = None;
            s.set_state(AssistantState::Idle, "Siap");
        });
        let title = self
            .db
            .session_title(id)
            .ok()
            .flatten()
            .unwrap_or_else(|| "Percakapan".into());
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::System,
                "Sesi dilanjutkan",
                format!("Melanjutkan: {title}"),
                None,
                true,
            );
            s.toast(format!("Melanjutkan sesi: {title}"), false);
        });
        self.refresh_sessions();
    }

    pub(crate) fn handle_delete_session(&mut self, id: &str) {
        match self.db.delete_session(id) {
            Ok(()) => {
                if id == self.session_id {
                    // Active session deleted: start a fresh one.
                    match self.db.create_session("Percakapan baru") {
                        Ok(new_id) => {
                            self.session_id = new_id.clone();
                            self.live = None;
                            crate::state::with_shared(&self.shared, |s| {
                                s.active_session = new_id;
                                s.viewing_session = None;
                                s.conversation.clear();
                            });
                        }
                        Err(e) => {
                            crate::state::with_shared(&self.shared, |s| {
                                s.toast(format!("Gagal membuat sesi baru: {e}"), true);
                            });
                        }
                    }
                } else {
                    let viewing = crate::state::with_shared(&self.shared, |s| {
                        s.viewing_session.as_deref() == Some(id)
                    });
                    if viewing {
                        let active = self.session_id.clone();
                        self.load_session_conversation(&active);
                        crate::state::with_shared(&self.shared, |s| {
                            s.viewing_session = None;
                        });
                    }
                }
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::System,
                        "Sesi dihapus",
                        "Satu sesi percakapan dihapus",
                        None,
                        true,
                    );
                    s.toast("Sesi dihapus", false);
                });
                self.refresh_sessions();
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menghapus sesi: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_rename_session(&mut self, id: &str, title: &str) {
        match self.db.rename_session(id, title) {
            Ok(()) => self.refresh_sessions(),
            Err(e) => crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Gagal rename sesi: {e}"), true);
            }),
        }
    }

    pub(crate) fn handle_pin_session(&mut self, id: &str, pinned: bool) {
        match self.db.set_session_pinned(id, pinned) {
            Ok(()) => self.refresh_sessions(),
            Err(e) => crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Gagal pin sesi: {e}"), true);
            }),
        }
    }

    pub(crate) fn handle_search_sessions(&mut self, query: &str) {
        crate::state::with_shared(&self.shared, |s| {
            s.session_query = query.to_string();
        });
        self.refresh_sessions();
    }

    pub(crate) fn handle_export_session(&mut self, id: Option<&str>) {
        let sid = id.unwrap_or(&self.session_id).to_string();
        let title = self
            .db
            .session_title(&sid)
            .ok()
            .flatten()
            .unwrap_or_else(|| "Percakapan".into());
        let msgs = self.db.session_messages(&sid).unwrap_or_default();
        if msgs.is_empty() {
            crate::state::with_shared(&self.shared, |s| {
                s.toast("Sesi kosong — tidak ada yang diexport", true);
            });
            return;
        }
        let mut md = format!(
            "# {title}\n\n> Diexport dari Xyrion · {}\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M")
        );
        for (_db_id, role, content, created_at) in &msgs {
            let who = match role.as_str() {
                "user" => "Kamu",
                "assistant" => "Xyrion",
                _ => "Sistem",
            };
            let time = created_at.get(11..19).unwrap_or("");
            md.push_str(&format!("## {who} · {time}\n\n{content}\n\n"));
        }
        // Prefer ~/Downloads (user-visible); fall back to the data dir.
        let home = std::env::var("HOME").unwrap_or_default();
        let downloads = std::path::Path::new(&home).join("Downloads");
        let dir = if downloads.is_dir() {
            downloads
        } else {
            self.paths.data_dir.join("exports")
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Gagal membuat folder export: {e}"), true);
            });
            return;
        }
        let mut slug: String = title
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        while slug.contains("--") {
            slug = slug.replace("--", "-");
        }
        let slug = slug.trim_matches('-').chars().take(40).collect::<String>();
        let slug = if slug.is_empty() {
            "sesi".to_string()
        } else {
            slug
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let path = dir.join(format!("xyrion-{slug}-{stamp}.md"));
        match std::fs::write(&path, md) {
            Ok(()) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Sesi diexport ke {}", path.display()), false);
                    s.add_activity(
                        ActivityKind::System,
                        "Export sesi",
                        format!("Markdown tersimpan di {}", path.display()),
                        None,
                        true,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menulis export: {e}"), true);
                });
            }
        }
    }

    pub(crate) fn handle_edit_and_resend(&mut self, db_id: i64, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match self.db.message_role(&self.session_id, db_id) {
            Ok(Some(r)) if r == "user" => {}
            _ => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast("Pesan tidak ditemukan di sesi aktif", true);
                });
                return;
            }
        }
        if let Err(e) = self.db.truncate_messages_from(&self.session_id, db_id) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Gagal mengedit pesan: {e}"), true);
            });
            return;
        }
        crate::state::with_shared(&self.shared, |s| {
            if let Some(pos) = s.conversation.iter().position(|m| m.db_id == Some(db_id)) {
                s.conversation.truncate(pos);
            } else {
                s.conversation.clear();
            }
        });
        self.live = None;
        self.handle_user_text(text, true);
    }

    pub(crate) fn handle_regenerate_last(&mut self) {
        match self.db.last_user_message(&self.session_id) {
            Ok(Some((db_id, text))) => self.handle_edit_and_resend(db_id, &text),
            _ => crate::state::with_shared(&self.shared, |s| {
                s.toast("Tidak ada pesan untuk diregenerate", true);
            }),
        }
    }

    pub(crate) fn handle_rollback_diff(&mut self, id: u64) {
        let entry = crate::state::with_shared(&self.shared, |s| {
            s.diffs.iter().find(|d| d.id == id).cloned()
        });
        let Some(entry) = entry else {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Diff #{} tidak ditemukan", id), true)
            });
            return;
        };
        if entry.rolled_back {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Diff #{} sudah di-rollback", id), false)
            });
            return;
        }
        let result = if entry.source == "skill" {
            diff::rollback_skill_entry(&entry)
        } else {
            diff::rollback_file_entry(&self.paths, &entry)
        };
        match result {
            Ok(()) => {
                if entry.source == "skill" {
                    self.reload_skills_state();
                }
                self.refresh_all();
                crate::state::with_shared(&self.shared, |s| {
                    if let Some(d) = s.diffs.iter_mut().find(|d| d.id == id) {
                        d.rolled_back = true;
                    }
                    s.toast(
                        format!("Rollback berhasil: {}", truncate_exact(&entry.path, 80)),
                        false,
                    );
                    s.add_activity(
                        ActivityKind::File,
                        "Rollback",
                        format!("{} dikembalikan", truncate_exact(&entry.path, 120)),
                        Some(entry.diff.clone()),
                        true,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Rollback gagal: {e}"), true);
                    s.add_activity(
                        ActivityKind::Error,
                        "Rollback gagal",
                        truncate_exact(&e, 160),
                        Some(e.clone()),
                        false,
                    );
                });
            }
        }
    }

    // ── voice turn ──────────────────────────────────────────────────────────

    fn voice_failure(&mut self, title: &str, err: &str) {
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Error,
                title,
                truncate_exact(err, 180),
                Some(err.to_string()),
                false,
            );
            s.toast(format!("{}: {}", title, truncate_exact(err, 110)), true);
            s.set_state(AssistantState::Idle, "Siap");
        });
    }

    fn handle_start_listening(&mut self) {
        let from_wake = self.wake_origin_listening;
        // Reset immediately: every exit path (accept/reject/cancel/stop/error)
        // must leave the next turn as a normal non-wake turn.
        self.wake_origin_listening = false;
        // Consume the pre-roll the wake listener wrote BEFORE sending
        // WakeDetected (removes pre.wav + pre.json so nothing leaks).
        let pending_wake = if from_wake {
            crate::voice::take_pending_wake(&self.paths)
        } else {
            None
        };
        let training = crate::state::with_shared(&self.shared, |s| s.wake_train.active);
        if training {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(
                    "Pelatihan wake sedang berjalan — tunggu selesai atau batalkan dulu.",
                    true,
                )
            });
            return;
        }
        self.background = false;
        self.cancel.store(false, Ordering::SeqCst);
        // v0.18: wake/hotkey/PTT must NOT surface the dashboard window — the
        // orb overlay (always active) is the listening indicator. Only explicit
        // "open dashboard" paths (tray, orb bubble/menu, IPC `dashboard`,
        // scheduled chat delivery) bump `window_show_request`.
        let cfg = self.config();
        crate::state::with_shared(&self.shared, |s| {
            s.voice_interim.clear();
            s.set_state(AssistantState::Listening, "Mendengarkan...");
            s.add_activity(
                ActivityKind::Wake,
                "Sesi suara dimulai",
                "Mendengarkan (wake/hotkey/PTT)...",
                None,
                true,
            );
        });
        crate::overlay::orb_caption_hide(&self.shared, 0);
        // 1) record (helper thread so Stop stays responsive). v0.13 also
        // streams the microphone to Gemini Live when configured; the batch STT
        // path below remains the fallback if Live fails/times out.
        let audio = cfg.audio.clone();
        let voice_cfg = cfg.voice.clone();
        let preroll_for_live: Vec<f32> = pending_wake
            .as_ref()
            .map(|p| p.samples.clone())
            .unwrap_or_default();
        let voice_debug = std::env::var("XYRION_VOICE_DEBUG")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let voice_t0 = std::time::Instant::now();
        let finish = Arc::new(AtomicBool::new(false));
        self.finish_listening = Some(finish.clone());
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        // v0.15: when the Live brain is the conversational engine, stream the
        // microphone straight into the warm session instead of running a
        // separate Live/batch STT pass afterwards. The recording thread tees
        // 16 kHz mono chunks into the engine; the captured samples are still
        // returned so the batch-STT fallback can run if Live fails.
        //
        // Wake-origin turns are the exception: the v0.13 wake verification
        // (phrase must be present in the pre-roll + command transcript) stays
        // in front of the model so a false KWS trigger never reaches the Live
        // brain. Once verified, `handle_user_text` sends the command as a Live
        // text turn, whose answer is still native audio.
        let live_voice = self.live_brain_enabled() && !from_wake;
        let live_cmd = if live_voice {
            match self.begin_live_voice_turn() {
                Ok(()) => self.live.as_ref().map(|h| h.command_sender()),
                Err(_) => None,
            }
        } else {
            None
        };
        let (live_pcm_tx, live_pcm_rx) = mpsc::channel::<Vec<f32>>();
        let live_recording = live_cmd
            .clone()
            .map(|cmd| crate::backend::live_voice::LiveRecording::spawn(live_pcm_rx, cmd));
        let spawned = thread::Builder::new()
            .name("xyrion-record".into())
            .spawn(move || {
                let r: Result<crate::voice::LiveCapture, String> = if live_cmd.is_some() {
                    crate::voice::record_utterance_for_live(&shared, &audio, finish, live_pcm_tx)
                        .map(|samples| crate::voice::LiveCapture {
                            samples,
                            live: None,
                            live_ms: 0,
                        })
                } else {
                    drop(live_pcm_tx);
                    crate::voice::record_utterance_live_until(
                        &shared,
                        &paths,
                        &voice_cfg,
                        &audio,
                        finish,
                        &preroll_for_live,
                    )
                };
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.finish_listening = None;
            self.voice_failure("Rekam gagal", "gagal membuat thread perekaman");
            return;
        }
        let recorded = self.wait_result(&rx, false);
        if let Some(mut recording) = live_recording {
            recording.finish();
        }
        let record_ms = voice_t0.elapsed().as_millis() as u64;
        self.finish_listening = None;
        if voice_debug {
            eprintln!(
                "xyrion voice: recording took {}ms (ok={})",
                voice_t0.elapsed().as_millis(),
                matches!(&recorded, Some(Ok(v)) if !v.samples.is_empty())
            );
        }
        let (samples, mut live_result, live_ms) = match recorded {
            None => {
                if self.cancelled() && !self.shutdown {
                    self.mark_stopped();
                } else {
                    self.set_state(AssistantState::Idle, "Siap");
                }
                return;
            }
            Some(Ok(cap)) => {
                if voice_debug {
                    eprintln!(
                        "xyrion voice: live result {} ({:?}), {}ms",
                        cap.live.is_some(),
                        cap.live.as_ref().map(|r| r.is_ok()),
                        cap.live_ms
                    );
                }
                (cap.samples, cap.live, cap.live_ms)
            }
            Some(Err(e)) => {
                if self.cancelled() || self.shutdown {
                    if !self.shutdown {
                        self.mark_stopped();
                    }
                } else {
                    self.voice_failure("Gagal merekam suara", &e);
                }
                return;
            }
        };
        if self.cancelled() || self.shutdown {
            if !self.shutdown {
                self.mark_stopped();
            }
            return;
        }
        crate::state::with_shared(&self.shared, |s| s.voice_interim.clear());
        let duration = samples.len() as f32 / 16_000.0;
        // Speech-like energy in the recorded command, measured before `samples`
        // moves into the STT thread. Used by the lenient/off verification rules
        // and for logging (fan/silence false triggers have ~0-200 ms).
        let wake_speech_ms = if from_wake {
            crate::voice::speech_ms_above(&samples, crate::voice::WAKE_SPEECH_FRAME_RMS)
        } else {
            0
        };
        let short_command = samples.is_empty() || duration < 0.15;
        if short_command && !from_wake {
            // A Live voice turn was opened before recording: close it cleanly so
            // any noise the server's own VAD saw cannot turn into a spoken reply.
            if live_voice && self.live.is_some() {
                if let Some(h) = self.live.as_mut() {
                    let _ = h.end_audio();
                    let _ = h.interrupt();
                }
                while self
                    .live
                    .as_ref()
                    .and_then(|h| h.next_event(std::time::Duration::from_millis(5)))
                    .is_some()
                {}
            }
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Stt,
                    "Transkripsi",
                    "(tidak ada suara terdeteksi)",
                    Some(format!(
                        "durasi: {:.2} dtk, {} sampel",
                        duration,
                        samples.len()
                    )),
                    true,
                );
                s.wake_verifying = false;
                s.set_state(AssistantState::Idle, "Siap");
                s.status = "Tidak ada suara terdeteksi".into();
            });
            return;
        }
        // v0.15: the Live brain owns the whole conversational turn. Audio already
        // reached the engine while recording, so end the utterance and let the
        // model answer; batch STT only runs when Live is unavailable/fails.
        if live_voice && self.live.is_some() {
            match self.run_live_voice_turn(samples.len()) {
                Ok(result) => {
                    let user_text = if result.user_text.trim().is_empty() {
                        "(ucapan)".to_string()
                    } else {
                        result.user_text.clone()
                    };
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_chat(ChatRole::User, user_text.clone(), Vec::new());
                        s.voice_interim.clear();
                    });
                    match self.db.insert_message(&self.session_id, "user", &user_text) {
                        Ok(db_id) => {
                            self.stamp_last_chat_db_id(ChatRole::User, db_id);
                            self.auto_title_current(&user_text);
                        }
                        Err(e) => {
                            eprintln!("xyrion: gagal menyimpan pesan user Live ke DB: {e}")
                        }
                    }
                    self.finish_live_turn(
                        &user_text,
                        crate::backend::live_glue::LiveTurnDetail {
                            text: result.text,
                            playback_ms: result.playback_ms,
                            first_audio_ms: result.first_audio_ms,
                            tool_rounds: result.tool_rounds,
                            screen_attached: result.screen_attached,
                        },
                    );
                    return;
                }
                Err(failure) => {
                    let fallback_text = String::new();
                    if !self.live_fallback(&failure, &fallback_text) {
                        return;
                    }
                    // Fall through to batch STT + the text-model turn.
                }
            }
        }
        // 2) transcribe the command recording. A wake-origin turn with no
        // command audio (user only called the wake word) skips command STT: the
        // pre-roll verification below still runs and accepts it as phrase-only.
        let mut text = String::new();
        let mut stt_engine = "none".to_string();
        let wake_phrase_live = {
            let p = cfg.audio.wake_phrase.trim();
            if p.is_empty() {
                "Hei Xyrion".to_string()
            } else {
                p.to_string()
            }
        };
        let wake_threshold_live = if cfg.audio.wake_verify_threshold.is_finite() {
            cfg.audio.wake_verify_threshold.clamp(0.05, 1.0)
        } else {
            0.5
        };
        let mut live_verified = false;
        let live_stt_used = match live_result.take() {
            Some(Ok(live_text)) => {
                let live_text = live_text.trim().to_string();
                if from_wake {
                    match crate::voice::split_wake_command(
                        &live_text,
                        &wake_phrase_live,
                        wake_threshold_live,
                    ) {
                        Some((_, command)) => {
                            // Safety net: when the command recording actually
                            // contains speech but the Live final only contains
                            // the wake phrase, the Live session probably
                            // finalized the pre-roll turn before the command
                            // audio. Don't accept a phrase-only command then
                            // send an empty text turn (v0.13 field bug); fall
                            // back to the batch STT + strict verification path.
                            if command.trim().is_empty() && !short_command {
                                crate::voice::log_wake_event(
                                    &self.paths,
                                    json!({
                                        "event": "live_verify",
                                        "accepted": false,
                                        "reason": "phrase_only_with_command_audio",
                                        "phrase": wake_phrase_live,
                                        "transcript": live_text,
                                        "command": command,
                                        "live_ms": live_ms,
                                        "speech_ms": wake_speech_ms,
                                    }),
                                );
                                false
                            } else {
                                text = if command.trim().is_empty() {
                                    if live_text.trim().is_empty() {
                                        wake_phrase_live.clone()
                                    } else {
                                        live_text.clone()
                                    }
                                } else {
                                    command
                                };
                                stt_engine = "gemini-live".into();
                                live_verified = true;
                                crate::voice::log_wake_event(
                                    &self.paths,
                                    json!({
                                        "event": "live_verify",
                                        "accepted": true,
                                        "phrase": wake_phrase_live,
                                        "transcript": live_text,
                                        "command": text,
                                        "live_ms": live_ms,
                                    }),
                                );
                                true
                            }
                        }
                        None => {
                            crate::voice::log_wake_event(
                                &self.paths,
                                json!({
                                    "event": "live_verify",
                                    "accepted": false,
                                    "reason": "no_phrase",
                                    "phrase": wake_phrase_live,
                                    "transcript": live_text,
                                    "live_ms": live_ms,
                                }),
                            );
                            false
                        }
                    }
                } else if !live_text.is_empty() {
                    text = live_text;
                    stt_engine = "gemini-live".into();
                    true
                } else {
                    false
                }
            }
            Some(Err(e)) => {
                crate::voice::log_wake_event(
                    &self.paths,
                    json!({"event": "live_error", "error": e, "live_ms": live_ms}),
                );
                false
            }
            None => false,
        };
        if !short_command && !live_stt_used {
            self.set_state(AssistantState::Thinking, "Mentranskripsi...");
            let stt_t0 = std::time::Instant::now();
            let voice = cfg.voice.clone();
            let (tx, rx) = mpsc::channel();
            let shared = self.shared.clone();
            let paths = self.paths.clone();
            // Keep `samples` alive for the verification stage (pre-roll +
            // command); the STT thread only needs its own copy.
            let samples_for_stt = samples.clone();
            let spawned = thread::Builder::new()
                .name("xyrion-stt".into())
                .spawn(move || {
                    let r = crate::voice::transcribe_detailed(
                        &shared,
                        &paths,
                        &voice,
                        &samples_for_stt,
                    );
                    let _ = tx.send(r);
                });
            if spawned.is_err() {
                self.voice_failure("Transkripsi gagal", "gagal membuat thread STT");
                return;
            }
            let (t, e) = match self.wait_result(&rx, false) {
                None => {
                    if self.cancelled() && !self.shutdown {
                        self.mark_stopped();
                    } else if !self.shutdown {
                        self.set_state(AssistantState::Idle, "Siap");
                    }
                    return;
                }
                Some(Ok(t)) => (t.text, t.engine),
                Some(Err(e)) => {
                    if self.cancelled() || self.shutdown {
                        if !self.shutdown {
                            self.mark_stopped();
                        }
                    } else {
                        self.voice_failure("Transkripsi gagal", &e);
                    }
                    return;
                }
            };
            text = t;
            stt_engine = e;
            if voice_debug {
                eprintln!(
                    "xyrion voice: transcription took {}ms (engine={}, chars={})",
                    stt_t0.elapsed().as_millis(),
                    stt_engine,
                    text.chars().count()
                );
            }
        }
        if self.cancelled() || self.shutdown {
            if !self.shutdown {
                self.mark_stopped();
            }
            return;
        }
        let text = text.trim().to_string();
        // Non-wake turns with no detected speech keep the old early return; a
        // wake-origin turn must still go through verification/handling below.
        if text.is_empty() && !from_wake {
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Stt,
                    "Transkripsi",
                    "(tidak ada suara terdeteksi)",
                    Some(format!("durasi: {:.1} dtk", duration)),
                    true,
                );
                s.set_state(AssistantState::Idle, "Siap");
                s.status = "Tidak ada suara terdeteksi".into();
            });
            return;
        }
        // ── Two-stage wake verification (v0.10) ─────────────────────────────
        // The wake phrase must be present in the LOCAL Whisper transcript of
        // pre-roll + command (never cloud); strict/lenient/off decide false
        // accepts. Rejections never reach the LLM/TTS and are saved as hard
        // negatives. `wake_origin_listening` was already reset above, so every
        // return path below is leak-free.
        let mut accepted_text = text.clone();
        if from_wake && live_verified {
            // v0.13 Live path: the cloud Live final already contained the wake
            // phrase and the command (pre-roll + command streamed together).
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Wake,
                    "Perintah setelah wake (Live terverifikasi)",
                    format!("Terdengar: \"{}\"", truncate_exact(&text, 100)),
                    Some(format!(
                        "provider: gemini-live\nfrasa wake: \"{}\"\nperintah: \"{}\"\nverifikasi: cloud Live final ({} ms)",
                        wake_phrase_live, text, live_ms
                    )),
                    true,
                );
            });
            self.wake_false_triggers.clear();
        } else if from_wake {
            let cfg_now = self.config();
            let phrase = {
                let p = cfg_now.audio.wake_phrase.trim();
                if p.is_empty() {
                    "Hei Xyrion".to_string()
                } else {
                    p.to_string()
                }
            };
            let preroll: Vec<f32> = pending_wake
                .as_ref()
                .map(|p| p.samples.clone())
                .unwrap_or_default();
            let detection_meta = pending_wake.as_ref().and_then(|p| p.meta.clone());
            let cloud_verify = cfg_now.voice.wake_verify_cloud.trim().to_ascii_lowercase() != "off";
            let verify = if cloud_verify {
                verify_wake_turn_cloud(
                    &cfg_now,
                    &self.paths,
                    &phrase,
                    &text,
                    &samples,
                    &preroll,
                    wake_speech_ms,
                )
            } else {
                verify_wake_turn(
                    &self.paths,
                    &cfg_now.audio,
                    &phrase,
                    &text,
                    &samples,
                    &preroll,
                    wake_speech_ms,
                )
            };
            if let Some(err) = &verify.verify_error {
                crate::voice::log_wake_event(
                    &self.paths,
                    json!({
                        "event": "verify_error",
                        "mode": verify.mode,
                        "error": err,
                        "verify_ms": verify.verify_ms,
                        "model": verify.verify_model,
                        "phrase": phrase,
                    }),
                );
            }
            self.log_verification_event(&verify, &text, wake_speech_ms, detection_meta.as_ref());
            match verify.decision {
                VerificationDecision::AcceptCommand => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Wake,
                            "Perintah setelah wake (terverifikasi)",
                            format!("Terdengar: \"{}\"", truncate_exact(&text, 100)),
                            Some(format!(
                                "mode: {}\nfrasa wake: \"{}\"\nverifikasi pre+perintah: \"{}\"\nmodel: {}\nwaktu verifikasi: {} ms",
                                verify.mode,
                                phrase,
                                verify.verify_text,
                                verify.verify_model,
                                verify.verify_ms
                            )),
                            true,
                        );
                    });
                }
                VerificationDecision::AcceptPhraseOnly => {
                    // User only called the wake word: treat it as a valid wake
                    // waiting for a command (greeting/follow-up), never a false
                    // accept. Fall back to the verified transcript if the command
                    // recording was empty.
                    if accepted_text.trim().is_empty() {
                        accepted_text = if !verify.verify_text.trim().is_empty() {
                            verify.verify_text.trim().to_string()
                        } else {
                            phrase.clone()
                        };
                    }
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Wake,
                            "Wake terverifikasi (hanya frasa)",
                            format!("Terdengar: \"{}\"", truncate_exact(&accepted_text, 100)),
                            Some(format!(
                                "mode: {}\nfrasa wake: \"{}\"\nverifikasi pre+perintah: \"{}\"\nmodel: {}\nwaktu verifikasi: {} ms\nmenunggu perintah/sapaan",
                                verify.mode,
                                phrase,
                                verify.verify_text,
                                verify.verify_model,
                                verify.verify_ms
                            )),
                            true,
                        );
                    });
                }
                VerificationDecision::AcceptLenientCommand
                | VerificationDecision::AcceptErrorFallback => {
                    let fallback = verify.decision == VerificationDecision::AcceptErrorFallback;
                    if accepted_text.trim().is_empty() {
                        accepted_text = text.clone();
                    }
                    let mut detail = format!(
                        "mode: {}\nfrasa wake tidak ada di verifikasi; energi bicara {wake_speech_ms} ms ≥ {} ms → diterima\nverifikasi pre+perintah: \"{}\"\nmodel: {}\nwaktu verifikasi: {} ms",
                        verify.mode,
                        crate::voice::WAKE_MIN_SPEECH_MS,
                        verify.verify_text,
                        verify.verify_model,
                        verify.verify_ms
                    );
                    if let Some(err) = &verify.verify_error {
                        detail.push_str(&format!("\nverifikasi gagal: {err}"));
                    }
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Wake,
                            if fallback {
                                "Perintah setelah wake (verifikasi gagal — fallback)"
                            } else {
                                "Perintah setelah wake (mode longgar)"
                            },
                            format!("Terdengar: \"{}\"", truncate_exact(&text, 100)),
                            Some(detail),
                            true,
                        );
                    });
                }
                VerificationDecision::DropNoPhrase | VerificationDecision::DropNoSpeech => {
                    self.handle_verified_wake_reject(
                        &verify,
                        &text,
                        &phrase,
                        &stt_engine,
                        wake_speech_ms,
                        &preroll,
                        &samples,
                        detection_meta.as_ref(),
                    );
                    return;
                }
            }
            self.wake_false_triggers.clear();
        }
        let text = accepted_text;
        crate::voice::log_wake_event(
            &self.paths,
            json!({
                "event": "voice_timing",
                "from_wake": from_wake,
                "record_ms": record_ms,
                "live_ms": live_ms,
                "stt_engine": stt_engine,
                "text_chars": text.chars().count(),
            }),
        );
        crate::state::with_shared(&self.shared, |s| s.voice_interim.clear());
        if !text.trim().is_empty() {
            let _ = crate::overlay::orb_caption(&self.shared, "user", &text, Some(8000));
        }
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Stt,
                "Transkripsi",
                truncate_exact(&text, 140),
                Some(format!(
                    "durasi: {:.1} dtk\nengine: {}\nteks: {}",
                    duration, stt_engine, text
                )),
                true,
            );
        });
        // 3) treat as a normal user text turn (+ speak).
        self.turn_kind = if from_wake { "wake" } else { "voice" };
        self.handle_user_text(&text, true);
    }

    pub(crate) fn speak_reply(&mut self, speech: &str, lang: &str) {
        let cfg = self.config();
        let text = speech.trim();
        if !cfg.voice.enabled || text.is_empty() {
            return;
        }
        let preview = truncate_exact(text, 100);
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Speaking, "Berbicara...");
            s.add_activity(
                ActivityKind::Tts,
                "TTS",
                preview.clone(),
                Some(text.to_string()),
                true,
            );
        });
        // v0.13: the full spoken text is shown in the orb caption while TTS
        // plays; hide it 4 s after speech ends (sticky until then).
        let _ = crate::overlay::orb_caption(&self.shared, "assistant", text, None);
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let voice = cfg.voice.clone();
        let audio = cfg.audio.clone();
        let tts_text = text.to_string();
        let tts_lang = lang.trim().to_string();
        let spawned = thread::Builder::new()
            .name("xyrion-tts".into())
            .spawn(move || {
                let r = crate::voice::speak(&shared, &paths, &voice, &audio, &tts_text, &tts_lang);
                let _ = tx.send(r);
            });
        // Barge-in is configurable: when `audio.barge_in` is false, trigger/ask
        // messages are queued until TTS finishes instead of cutting it off.
        let barge_in = cfg.audio.barge_in;
        let mut failed: Option<String> = None;
        match spawned {
            Ok(_) => match self.wait_result(&rx, barge_in) {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    if !self.cancelled() && !self.shutdown {
                        failed = Some(e);
                    }
                }
                None => { /* cancelled / barge-in / shutdown */ }
            },
            Err(e) => failed = Some(format!("gagal membuat thread TTS: {e}")),
        }
        if let Some(e) = failed {
            crate::backend::tools::log_tool_error(&self.paths, "tts", &e);
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Error,
                    "TTS gagal",
                    truncate_exact(&e, 180),
                    Some(e.clone()),
                    false,
                );
                s.toast(format!("TTS gagal: {}", truncate_exact(&e, 110)), true);
                if s.state == AssistantState::Speaking {
                    s.set_state(AssistantState::Idle, "Siap");
                }
            });
        } else if !self.shutdown {
            crate::state::with_shared(&self.shared, |s| {
                if s.state == AssistantState::Speaking {
                    s.set_state(AssistantState::Idle, "Siap");
                }
            });
        }
        crate::overlay::orb_caption_hide(&self.shared, 4000);
    }

    // ── text turn ───────────────────────────────────────────────────────────

    fn handle_user_text(&mut self, raw: &str, speak: bool) {
        // Any accepted/typed turn ends wake verification: the orb may appear.
        crate::state::with_shared(&self.shared, |s| s.wake_verifying = false);
        let training = crate::state::with_shared(&self.shared, |s| s.wake_train.active);
        if training {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(
                    "Pelatihan wake sedang berjalan — tunggu selesai atau batalkan dulu.",
                    true,
                )
            });
            return;
        }
        let text = raw.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.background = false;
        self.cancel.store(false, Ordering::SeqCst);
        self.set_state(AssistantState::Thinking, "Berpikir...");
        crate::state::with_shared(&self.shared, |s| {
            s.add_chat(ChatRole::User, text.clone(), Vec::new());
        });
        match self.db.insert_message(&self.session_id, "user", &text) {
            Ok(db_id) => {
                self.stamp_last_chat_db_id(ChatRole::User, db_id);
                self.auto_title_current(&text);
            }
            Err(e) => eprintln!("xyrion: gagal menyimpan pesan user ke DB: {e}"),
        }
        // v0.15: conversational turns go to Gemini Live when configured.
        // Background jobs and memory extraction stay on the HTTP profile.
        if self.live_brain_enabled() {
            match self.run_live_turn(&[], Some(&text)) {
                Ok(result) => {
                    self.finish_live_turn(
                        &text,
                        crate::backend::live_glue::LiveTurnDetail {
                            text: result.text,
                            playback_ms: result.playback_ms,
                            first_audio_ms: result.first_audio_ms,
                            tool_rounds: result.tool_rounds,
                            screen_attached: result.screen_attached,
                        },
                    );
                    return;
                }
                Err(failure) => {
                    if !self.live_fallback(&failure, &text) {
                        return;
                    }
                    // Fallback path continues into `run_turn` below.
                }
            }
        }
        match self.run_turn(&text, TurnMode::User) {
            Ok(outcome) => {
                let reply = outcome.text;
                let steps = outcome.steps;
                let speech = outcome.speech;
                let lang = outcome.lang;
                if outcome.show {
                    let title = artifact_title(&reply);
                    let body = reply.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_artifact(title, body);
                    });
                }
                let thinking = outcome.thinking;
                crate::state::with_shared(&self.shared, |s| {
                    let id = s.add_chat(ChatRole::Assistant, reply.clone(), steps);
                    if let Some(th) = thinking {
                        if let Some(m) = s.conversation.iter_mut().find(|m| m.id == id) {
                            m.thinking = Some(th);
                        }
                    }
                });
                match self
                    .db
                    .insert_message(&self.session_id, "assistant", &reply)
                {
                    Ok(db_id) => {
                        self.stamp_last_chat_db_id(ChatRole::Assistant, db_id);
                        self.refresh_sessions();
                    }
                    Err(e) => eprintln!("xyrion: gagal menyimpan balasan ke DB: {e}"),
                }
                if speak && !self.shutdown {
                    self.speak_reply(&speech, &lang);
                }
                if !self.shutdown {
                    self.maybe_extract_memory(&text, &reply);
                }
                if !self.cancelled() && !self.shutdown {
                    self.set_state(AssistantState::Idle, "Siap");
                }
            }
            Err(err) => self.finish_turn_error(err),
        }
    }

    fn finish_turn_error(&mut self, err: TurnError) {
        match err {
            TurnError::Cancelled { .. } => {
                if !self.shutdown {
                    self.mark_stopped();
                }
            }
            TurnError::Failed { message, steps } => {
                let text = format!("Maaf, terjadi kesalahan: {message}");
                crate::state::with_shared(&self.shared, |s| {
                    let id = s.add_chat(ChatRole::Assistant, text.clone(), steps);
                    if let Some(m) = s.conversation.iter_mut().find(|m| m.id == id) {
                        m.error = true;
                    }
                    s.add_activity(
                        ActivityKind::Error,
                        "Permintaan gagal",
                        truncate_exact(&message, 180),
                        Some(message.clone()),
                        false,
                    );
                    s.toast(format!("Gagal: {}", truncate_exact(&message, 110)), true);
                });
                if !self.shutdown {
                    self.set_state(AssistantState::Idle, "Siap");
                }
            }
        }
    }

    pub(crate) fn log_tool_activity(
        &mut self,
        name: &str,
        args: &Value,
        content: &str,
        ok: bool,
        kind: ActivityKind,
        summary: &str,
    ) {
        let args_text = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
        let args_summary = truncate_exact(&args_text, 90);
        let full_summary = format!("{} → {}", args_summary, truncate_exact(summary, 130));
        // Password/secret fields returned by `minta_input` must never reach the
        // Activity detail or the on-disk error log; only the LLM tool message
        // carries the real values.
        let safe_content = tools::input::redact_for_log(name, args, content);
        let detail = format!(
            "tool: {}\n\nargs:\n{}\n\nresult ({}):\n{}",
            name,
            truncate_chars(&args_text, 2500),
            if ok { "ok" } else { "error" },
            truncate_chars(&safe_content, 6000)
        );
        let title = name.to_string();
        if !ok {
            crate::backend::tools::log_tool_error(
                &self.paths,
                name,
                &format!(
                    "{} | {}",
                    truncate_exact(&args_text, 160),
                    truncate_exact(&safe_content, 400)
                ),
            );
        }
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(kind, title, full_summary, Some(detail), ok);
        });
    }

    /// Run one turn while managing the live thinking state (cleared at turn
    /// start, `active=true` during the turn, `active=false` on every exit).
    pub(crate) fn run_turn(
        &mut self,
        user_text: &str,
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        let background = mode == TurnMode::Background;
        let turn_id = crate::turn_log::next_turn_id();
        let started = std::time::Instant::now();
        let wake_origin = self.wake_origin_listening;
        let turn_kind = std::mem::replace(&mut self.turn_kind, "user");
        if !background {
            crate::state::with_shared(&self.shared, |s| {
                s.thinking.text.clear();
                s.thinking.started = None;
                s.thinking.active = true;
            });
        }
        let result = self.run_turn_inner(user_text, mode);
        if !background {
            crate::state::with_shared(&self.shared, |s| s.thinking.active = false);
        }
        let (steps, ok, error) = match &result {
            Ok(out) => (out.steps.clone(), true, String::new()),
            Err(TurnError::Cancelled { steps }) => (steps.clone(), false, "cancelled".into()),
            Err(TurnError::Failed { message, steps }) => (steps.clone(), false, message.clone()),
        };
        let cfg = self.config();
        let thinking_off = cfg
            .active_profile()
            .map(|p| llm::reasoning_is_off(&p.reasoning_effort))
            .unwrap_or(false);
        let state = crate::state::with_shared(&self.shared, |s| format!("{:?}", s.state));
        let mut event = serde_json::json!({
            "turn_id": turn_id,
            "at": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "kind": if background {
                "background"
            } else if wake_origin {
                "wake"
            } else {
                turn_kind
            },
            "ok": ok,
            "error": error,
            "duration_ms": started.elapsed().as_millis() as u64,
            "tool_calls": steps.len(),
            "tools": steps.iter().take(12).cloned().collect::<Vec<_>>(),
            "reasoning_tokens": self.turn_reasoning_tokens,
            "thinking_off": thinking_off,
            "state_at_return": state,
        });
        if let Some(screen) = self.turn_screen.as_object() {
            if let Some(obj) = event.as_object_mut() {
                for (k, v) in screen {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        crate::turn_log::append(&self.paths, &event);
        result
    }

    pub(crate) fn build_turn_user_message(
        user_text: &str,
        screen: Option<&crate::backend::screen_context::ScreenContext>,
        first_request: bool,
    ) -> llm::OutgoingMessage {
        // Attach the screenshot to the first request only; later tool rounds
        // keep the text context (and can call `layar screenshot` once for
        // verification). Never persist images to history.
        let Some(ctx) = screen else {
            return llm::OutgoingMessage::user(user_text.to_string());
        };
        let text = format!("{user_text}\n\n{}", ctx.prompt_prefix());
        if first_request {
            if let Some(url) = ctx.image_data_url.as_ref() {
                return llm::OutgoingMessage::user_with_image(&text, url);
            }
        }
        llm::OutgoingMessage::user(text)
    }

    fn run_turn_inner(
        &mut self,
        user_text: &str,
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        let background = mode == TurnMode::Background;
        self.background = background;
        self.turn_screen = serde_json::Value::Null;
        self.turn_reasoning_tokens = 0;
        self.cancel.store(false, Ordering::SeqCst);
        let mut steps: Vec<String> = Vec::new();
        let mut turn_thinking = String::new();
        let cfg = self.config();
        let profile = match cfg.active_profile().cloned() {
            Ok(p) => p,
            Err(e) => return Err(TurnError::Failed { message: e, steps }),
        };
        // When reasoning is explicitly off, never accept/display/store reasoning
        // even if a gateway leaks `reasoning_content` (contract from plan-v0.11).
        let reasoning_off = llm::reasoning_is_off(&profile.reasoning_effort);
        // v0.11: capture screen context for foreground turns only, before the
        // first LLM request. Temporary image is deleted by the helper.
        let screen = if !background && cfg.screen.auto_context {
            Some(crate::backend::screen_context::capture_for_turn(
                &self.shared,
                &cfg,
            ))
        } else {
            None
        };
        if let Some(ctx) = &screen {
            self.turn_screen = crate::backend::screen_context::log_fields(ctx);
            let vision = cfg.active_profile().map(|p| p.vision).unwrap_or(false);
            if !vision && ctx.error.is_none() {
                let notify = crate::state::with_shared(&self.shared, |s| {
                    if s.screen_fallback_notified {
                        false
                    } else {
                        s.screen_fallback_notified = true;
                        true
                    }
                });
                if notify {
                    let detail = if ctx.used_ocr {
                        "Profil aktif vision=false: screenshot tidak dikirim; teks OCR + judul window dipakai."
                    } else {
                        "Profil aktif vision=false: OCR tidak tersedia/terbaca; hanya judul window + info layar yang dikirim."
                    };
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::System,
                            "Konteks layar (OCR)",
                            "Model tanpa vision — konteks layar dikirim sebagai teks",
                            Some(detail.to_string()),
                            true,
                        );
                    });
                }
            }
        }
        if let Some(ctx) = &screen {
            if let Some(err) = &ctx.error {
                crate::backend::log_tool_error(&self.paths, "screen", err);
            }
        }
        let history_limit = cfg.llm.history_limit.min(200);
        let mut history: Vec<(String, String)> = if history_limit == 0 {
            Vec::new()
        } else {
            match self.db.recent_messages(&self.session_id, history_limit + 1) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("xyrion: gagal membaca riwayat: {e}");
                    Vec::new()
                }
            }
        };
        // The current user message was already inserted into the DB; drop the
        // trailing duplicate so it is not sent twice.
        if !background {
            if let Some(last) = history.last() {
                if last.0 == "user" && last.1.trim() == user_text.trim() {
                    history.pop();
                }
            }
        }
        if history.len() > history_limit {
            let excess = history.len() - history_limit;
            history.drain(0..excess);
        }
        let history_msgs: Vec<llm::OutgoingMessage> = history
            .iter()
            .filter_map(|(role, content)| match role.as_str() {
                "user" => Some(llm::OutgoingMessage::user(content.clone())),
                "assistant" => Some(llm::OutgoingMessage::assistant(content.clone(), None)),
                _ => None,
            })
            .collect();
        let mut turn_msgs: Vec<llm::OutgoingMessage> = Vec::new();
        // Settings, normalize() and the worker share these clamps: a value
        // typed by the user (e.g. 999 iterations / 3600 s timeout) is honored
        // instead of being silently capped at 32 rounds or 600 seconds.
        let max_iters = crate::config::clamp_tool_iterations(cfg.llm.max_tool_iterations);
        let request_timeout_s = crate::config::clamp_request_timeout_s(cfg.llm.request_timeout_s);

        for _iter in 0..max_iters {
            if self.cancelled() || self.shutdown {
                return Err(TurnError::Cancelled { steps });
            }
            let cfg = self.config();
            // MCP tools: lazy connect on the first LLM request, then expose
            // allowlisted tools (names mapped by server).
            let mcp_tools = self.mcp.llm_tools(&cfg.mcp);
            if self.cancelled() || self.shutdown {
                return Err(TurnError::Cancelled { steps });
            }
            let tool_defs = tools::build_tool_defs(&self.skills, &mcp_tools);
            let openai_tools: Vec<Value> = tool_defs.iter().map(|t| t.to_openai()).collect();
            let (skills_snapshot, facts_snapshot, inbox_snapshot) =
                crate::state::with_shared(&self.shared, |s| {
                    (s.skills.clone(), s.facts.clone(), s.inbox.clone())
                });
            let system = prompt::build_system_prompt(
                &cfg,
                &skills_snapshot,
                &facts_snapshot,
                &inbox_snapshot,
                background,
            );
            let context_window = profile.context_window as usize;
            let output_tokens = profile.max_tokens as usize;
            let history_for_call = trim_history_msgs(
                &history_msgs,
                &system,
                user_text,
                &turn_msgs,
                output_tokens,
                context_window,
            );
            let mut messages: Vec<llm::OutgoingMessage> =
                Vec::with_capacity(2 + history_for_call.len() + turn_msgs.len());
            messages.push(llm::OutgoingMessage::system(system));
            messages.extend(history_for_call);
            // Attach the screenshot to the first request only; later tool
            // rounds keep the text context (and can call `layar screenshot`
            // once for verification). Never persist images to history. A
            // capture error still sends the text prefix (window title/cursor
            // context): the builder falls back to a text-only message when
            // the context carries no image.
            messages.push(Self::build_turn_user_message(
                user_text,
                screen.as_ref(),
                _iter == 0,
            ));
            messages.extend(turn_msgs.iter().cloned());

            // Call the LLM on a helper thread so Stop/barge-in stays responsive.
            self.set_state(
                AssistantState::Thinking,
                if background {
                    "Menjalankan job latar..."
                } else {
                    "Berpikir..."
                },
            );
            let profile2 = profile.clone();
            let msgs2 = messages.clone();
            let tools2 = openai_tools.clone();
            let cancel2 = self.cancel.clone();
            let background2 = background;
            // Per-call gate so a cancelled/orphaned thread can never append stale
            // reasoning into the shared thinking state of a later turn.
            let accept_reasoning = Arc::new(AtomicBool::new(!background && !reasoning_off));
            let accept2 = accept_reasoning.clone();
            let acc: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
            let acc2 = acc.clone();
            let shared2 = self.shared.clone();
            let (tx, rx) = mpsc::channel();
            let spawned = thread::Builder::new()
                .name("xyrion-llm".into())
                .spawn(move || {
                    let mut on_reasoning = move |delta: &str| {
                        if delta.is_empty() || background2 || !accept2.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Ok(mut guard) = acc2.lock() {
                            guard.push_str(delta);
                        }
                        crate::state::with_shared(&shared2, |s| {
                            if s.thinking.started.is_none() {
                                s.thinking.started = Some(Instant::now());
                            }
                            s.thinking.text.push_str(delta);
                        });
                    };
                    let r = llm::chat_stream(
                        &profile2,
                        &msgs2,
                        &tools2,
                        request_timeout_s,
                        &cancel2,
                        &mut on_reasoning,
                    );
                    let _ = tx.send(r);
                });
            if spawned.is_err() {
                return Err(TurnError::Failed {
                    message: "Gagal membuat thread permintaan LLM".into(),
                    steps,
                });
            }
            let wait_outcome = self.wait_result(&rx, false);
            // The call is over (finished or cancelled): stop accepting live deltas.
            accept_reasoning.store(false, Ordering::SeqCst);
            let resp = match wait_outcome {
                None => {
                    if self.cancelled() || self.shutdown {
                        return Err(TurnError::Cancelled { steps });
                    }
                    return Err(TurnError::Failed {
                        message: "Permintaan LLM dibatalkan tanpa hasil".into(),
                        steps,
                    });
                }
                Some(Ok(r)) => r,
                Some(Err(e)) => {
                    if e == llm::CANCEL_MARKER || self.cancelled() || self.shutdown {
                        return Err(TurnError::Cancelled { steps });
                    }
                    return Err(TurnError::Failed { message: e, steps });
                }
            };
            if self.cancelled() || self.shutdown {
                return Err(TurnError::Cancelled { steps });
            }
            // Live reasoning: the callback already appended deltas to shared state;
            // fall back to the response's reasoning when the callback never fired.
            let acc_text = acc.lock().map(|g| g.clone()).unwrap_or_default();
            let callback_fired = !acc_text.trim().is_empty();
            let call_reasoning = if reasoning_off {
                String::new()
            } else if callback_fired {
                acc_text
            } else {
                resp.reasoning.clone()
            };
            if !call_reasoning.trim().is_empty() {
                let trimmed = call_reasoning.trim();
                if !turn_thinking.is_empty() {
                    turn_thinking.push_str("\n\n");
                }
                turn_thinking.push_str(trimmed);
                if !background && !callback_fired {
                    let text = trimmed.to_string();
                    crate::state::with_shared(&self.shared, |s| {
                        if s.thinking.started.is_none() {
                            s.thinking.started = Some(Instant::now());
                        }
                        s.thinking.text.push_str(&text);
                    });
                }
            }
            self.turn_reasoning_tokens += resp.reasoning_tokens;
            // Track prompt-token load for the context meter (usage or estimate).
            let prompt_estimate: u64 = messages.iter().map(message_tokens).sum::<usize>() as u64;
            let prompt_tokens_now = if resp.prompt_tokens > 0 {
                resp.prompt_tokens
            } else {
                prompt_estimate
            };
            crate::state::with_shared(&self.shared, |s| {
                s.last_prompt_tokens = Some(prompt_tokens_now)
            });
            // Activity log + usage accounting for every LLM call.
            let model = if resp.model.trim().is_empty() {
                profile.model.clone()
            } else {
                resp.model.clone()
            };
            let usage_summary = format!(
                "{} · {} tok prompt / {} tok completion",
                model, resp.prompt_tokens, resp.completion_tokens
            );
            {
                let steps_so_far = if steps.is_empty() {
                    "-".to_string()
                } else {
                    steps.join(" → ")
                };
                let calls_desc = if resp.tool_calls.is_empty() {
                    "tidak ada".to_string()
                } else {
                    resp.tool_calls
                        .iter()
                        .map(|t| t.function.name.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let detail = format!(
                    "Model: {}\nPrompt tokens: {}\nCompletion tokens: {}\nFinish reason: {}\nTool calls: {}\nLangkah sejauh ini: {}",
                    model,
                    resp.prompt_tokens,
                    resp.completion_tokens,
                    if resp.finish_reason.is_empty() {
                        "-"
                    } else {
                        &resp.finish_reason
                    },
                    calls_desc,
                    steps_so_far
                );
                let title = if background { "LLM (job latar)" } else { "LLM" };
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Llm,
                        title,
                        usage_summary.clone(),
                        Some(detail),
                        true,
                    );
                });
            }
            if resp.prompt_tokens > 0 || resp.completion_tokens > 0 {
                if let Err(e) = self.db.record_usage(
                    &profile.name,
                    &model,
                    resp.prompt_tokens,
                    resp.completion_tokens,
                ) {
                    eprintln!("xyrion: gagal mencatat usage: {e}");
                }
                self.refresh_usage();
            }
            if resp.tool_calls.is_empty() {
                let raw = resp.content.trim().to_string();
                let raw = if raw.is_empty() {
                    "(no reply)".to_string()
                } else {
                    raw
                };
                let answer = parse_final_answer(&raw);
                if steps.len() > 24 {
                    steps.truncate(24);
                }
                let thinking = if turn_thinking.trim().is_empty() {
                    None
                } else {
                    Some(turn_thinking.trim().to_string())
                };
                return Ok(TurnOutcome {
                    text: answer.display,
                    steps,
                    speech: answer.speech,
                    lang: answer.lang,
                    show: answer.show,
                    thinking,
                });
            }
            // assistant tool-calls message (OpenAI format: content null/"" +
            // tool_calls array; arguments must be a JSON string).
            let calls: Vec<llm::ToolCall> = resp
                .tool_calls
                .iter()
                .map(|tc| {
                    let mut tc = tc.clone();
                    if tc.id.trim().is_empty() {
                        tc.id = format!("call_{}", uuid::Uuid::new_v4().simple());
                    }
                    if tc.function.arguments.trim().is_empty() {
                        tc.function.arguments = "{}".into();
                    }
                    tc
                })
                .collect();
            turn_msgs.push(llm::OutgoingMessage::assistant(
                resp.content.trim().to_string(),
                Some(calls.clone()),
            ));
            let mut image_msgs: Vec<llm::OutgoingMessage> = Vec::new();
            let mut round_images = 0usize;
            for tc in &calls {
                if self.cancelled() || self.shutdown {
                    return Err(TurnError::Cancelled { steps });
                }
                let name = tc.function.name.trim().to_string();
                if name.is_empty() {
                    turn_msgs.push(llm::OutgoingMessage::tool(
                        &tc.id,
                        "unknown",
                        "ERROR: tool call tanpa nama fungsi.",
                    ));
                    continue;
                }
                steps.push(name.clone());
                // Parse arguments.
                let parsed_args: Result<Value, String> = match serde_json::from_str::<Value>(
                    tc.function.arguments.trim(),
                ) {
                    Ok(Value::Null) => Ok(serde_json::json!({})),
                    Ok(v) if v.is_object() => Ok(v),
                    Ok(v) => Ok(v),
                    Err(e) => Err(format!(
                        "Argumen JSON tidak valid untuk tool '{}': {e}. Kirim argumen sebagai objek JSON yang valid, mis. {{\"query\":\"...\"}}.",
                        name
                    )),
                };
                let args = match parsed_args {
                    Ok(a) => a,
                    Err(err) => {
                        let content = format!("ERROR: {err}");
                        self.log_tool_activity(
                            &name,
                            &serde_json::json!({}),
                            &content,
                            false,
                            ActivityKind::Tool,
                            "argumen JSON tidak valid",
                        );
                        turn_msgs.push(llm::OutgoingMessage::tool(&tc.id, &name, &content));
                        continue;
                    }
                };
                if !background {
                    self.set_state(
                        AssistantState::Executing,
                        format!("Menjalankan {}...", truncate_exact(&name, 40)),
                    );
                }
                let outcome = self.execute_tool(&name, &args);
                let mut tool_content = outcome.content.clone();
                // Images prepared by the tool (baca_file): attach them to a
                // follow-up user message after all tool results of this round.
                let pending = std::mem::take(&mut self.pending_images);
                if outcome.ok && !pending.is_empty() {
                    if profile.vision {
                        let room = MAX_VISION_IMAGES_PER_ROUND.saturating_sub(round_images);
                        if room > 0 {
                            let take = pending.len().min(room);
                            let labels: Vec<String> =
                                pending.iter().take(take).map(|a| a.label.clone()).collect();
                            let urls: Vec<String> = pending
                                .iter()
                                .take(take)
                                .map(|a| a.data_url.clone())
                                .collect();
                            let text = format!(
                                "Lampiran gambar dari tool {name} ({} gambar, berurutan):\n{}",
                                take,
                                labels
                                    .iter()
                                    .enumerate()
                                    .map(|(i, l)| format!("{}. {l}", i + 1))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            );
                            image_msgs.push(llm::OutgoingMessage::user_with_images(&text, &urls));
                            round_images += take;
                            if take < pending.len() {
                                tool_content.push_str(&format!(
                                    "\n… ({} gambar tambahan tidak dilampirkan: batas {} gambar per putaran)",
                                    pending.len() - take,
                                    MAX_VISION_IMAGES_PER_ROUND
                                ));
                            }
                        } else {
                            tool_content.push_str(&format!(
                                "\n… (gambar tidak dilampirkan: batas {} gambar per putaran tercapai)",
                                MAX_VISION_IMAGES_PER_ROUND
                            ));
                        }
                    } else {
                        tool_content.push_str(
                            "\n… (gambar tidak dilampirkan karena profil aktif vision=false)",
                        );
                    }
                }
                turn_msgs.push(llm::OutgoingMessage::tool(&tc.id, &name, &tool_content));
                self.log_tool_activity(
                    &name,
                    &args,
                    &tool_content,
                    outcome.ok,
                    outcome.kind,
                    &outcome.summary,
                );
                if self.cancelled() || self.shutdown {
                    return Err(TurnError::Cancelled { steps });
                }
            }
            // Vision attachments are appended after all tool results of this round
            // so every tool_call_id has its matching tool message first.
            turn_msgs.extend(image_msgs);
        }
        Err(TurnError::Failed {
            message: format!(
                "Batas iterasi tool ({max_iters}) tercapai tanpa jawaban akhir. Naikkan 'Max tool iterations' di Settings (llm.max_tool_iterations, maks {}), atau persempit permintaan.",
                crate::config::MAX_TOOL_ITERATIONS
            ),
            steps,
        })
    }

    // ── auto memory extraction ──────────────────────────────────────────────

    pub(crate) fn maybe_extract_memory(&self, user_text: &str, assistant_text: &str) {
        let cfg = self.config();
        if !(cfg.memory.enabled && cfg.memory.auto_extract) {
            return;
        }
        let Ok(profile) = cfg.active_profile().cloned() else {
            return;
        };
        if profile.resolved_api_key().is_empty() {
            return;
        }
        // Background memory extraction follows the configured request timeout
        // (so a raised timeout also helps slow models) but stays bounded at
        // 10 minutes so a stuck side task cannot linger for hours.
        let timeout_s = crate::config::clamp_request_timeout_s(cfg.llm.request_timeout_s)
            .min(crate::config::MEMORY_EXTRACTION_TIMEOUT_CAP_S);
        let existing: Vec<String> = crate::state::with_shared(&self.shared, |s| {
            let start = s.facts.len().saturating_sub(40);
            s.facts[start..].iter().map(|f| f.content.clone()).collect()
        });
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let user = user_text.to_string();
        let assistant = assistant_text.to_string();
        let spawned = thread::Builder::new()
            .name("xyrion-memory".into())
            .spawn(move || {
                let messages = prompt::memory_extraction_messages(&user, &assistant, &existing);
                let resp = match llm::chat_completion(&profile, timeout_s, &messages, &[]) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!(
                            "xyrion memory: ekstraksi dilewati: {}",
                            truncate_exact(&e, 160)
                        );
                        return;
                    }
                };
                let facts = llm::parse_fact_array(&resp.content);
                let db = match Database::open(&paths.db_file()) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("xyrion memory: gagal membuka DB: {e}");
                        return;
                    }
                };
                let model = if resp.model.trim().is_empty() {
                    profile.model.clone()
                } else {
                    resp.model.clone()
                };
                let _ = db.record_usage(
                    &profile.name,
                    &model,
                    resp.prompt_tokens,
                    resp.completion_tokens,
                );
                let mut added: Vec<String> = Vec::new();
                for f in facts {
                    let f = f.trim();
                    if f.is_empty() || f.chars().count() > 400 {
                        continue;
                    }
                    if let Ok(true) = db.add_fact(f) {
                        added.push(f.to_string());
                    }
                }
                let db_facts = db.list_facts().unwrap_or_default();
                let usage = db.usage_totals().ok();
                crate::state::with_shared(&shared, |s| {
                    if !added.is_empty() {
                        s.facts = db_facts;
                        s.facts_epoch = s.facts_epoch.wrapping_add(1);
                        let detail = added
                            .iter()
                            .map(|f| format!("+ {f}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        s.add_activity(
                            ActivityKind::Memory,
                            "Memori diperbarui",
                            format!("{} fakta baru (otomatis)", added.len()),
                            Some(detail),
                            true,
                        );
                    }
                    if let Some(u) = usage {
                        s.usage = u;
                    }
                });
            });
        if let Err(e) = spawned {
            eprintln!("xyrion memory: gagal membuat thread ekstraksi: {e}");
        }
    }
}

// ── helpers (final answer parsing, context budget, voice download) ──────────

/// Parsed structured final answer (`{"speech","display","lang","show"}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FinalAnswer {
    pub speech: String,
    pub display: String,
    pub lang: String,
    pub show: bool,
}

fn json_string_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            match v {
                Value::String(s) => return Some(s.clone()),
                Value::Bool(b) => return Some(b.to_string()),
                Value::Number(n) => return Some(n.to_string()),
                Value::Null => {}
                other => return Some(other.to_string()),
            }
        }
    }
    None
}

fn json_bool_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    obj.get(key).map(|v| match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "ya" | "y"
        ),
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    })
}

/// Extract top-level balanced `{...}` slices, respecting JSON strings/escapes.
fn balanced_json_objects(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let start = i;
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut j = i;
        while j < bytes.len() {
            let c = bytes[j];
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    in_string = false;
                }
            } else {
                match c {
                    b'"' => in_string = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            let end = j + 1;
                            if let Some(s) = text.get(start..end) {
                                out.push(s);
                            }
                            i = end;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            j += 1;
        }
        if j >= bytes.len() {
            // Unbalanced: try the remainder once (handles truncated/odd prose).
            if let Some(s) = text.get(start..) {
                if !s.is_empty() {
                    out.push(s);
                }
            }
            break;
        }
    }
    out
}

/// Parse the assistant's final message into `{speech, display, lang, show}`.
///
/// Tolerates code fences and surrounding prose: it tries fenced blocks, the
/// first `{`..last `}` slice and balanced JSON objects. When nothing parses as
/// a final-answer object, falls back to `display = raw`,
/// `speech = voice::sanitize_for_tts(raw)`, `lang = ""`, `show = false`.
/// Empty fields are filled (display ← speech, speech ← sanitized display).
pub(crate) fn parse_final_answer(raw: &str) -> FinalAnswer {
    let trimmed = raw.trim();
    let fallback = || FinalAnswer {
        display: trimmed.to_string(),
        speech: crate::voice::sanitize_for_tts(trimmed),
        lang: String::new(),
        show: false,
    };
    let mut candidates: Vec<&str> = Vec::new();
    // Fenced blocks.
    let mut rest = trimmed;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let after =
            after.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let after = after.trim_start_matches('\n');
        if let Some(end) = after.find("```") {
            let block = after[..end].trim();
            if !block.is_empty() {
                candidates.push(block);
            }
            rest = &after[end + 3..];
        } else {
            break;
        }
    }
    // Whole string if it is a JSON object.
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        candidates.push(trimmed);
    }
    // First `{` .. last `}` slice.
    if let (Some(a), Some(b)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if b > a {
            candidates.push(&trimmed[a..=b]);
        }
    }
    // Balanced objects anywhere in the text (handles prose before/after).
    for obj in balanced_json_objects(trimmed) {
        candidates.push(obj);
    }

    let mut parsed: Option<FinalAnswer> = None;
    for cand in candidates {
        let Ok(v) = serde_json::from_str::<Value>(cand) else {
            continue;
        };
        let Some(obj) = v.as_object() else {
            continue;
        };
        // Only treat objects shaped like our final answer as the answer; other
        // JSON (e.g. a literal JSON reply the user asked for) must not be
        // mistaken for one.
        let has_answer_shape = obj.contains_key("speech")
            || obj.contains_key("display")
            || obj.contains_key("speech_text");
        if !has_answer_shape {
            continue;
        }
        let speech = json_string_field(obj, &["speech", "speech_text"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let display = json_string_field(obj, &["display", "display_text", "markdown", "text"])
            .unwrap_or_default()
            .trim()
            .to_string();
        if speech.is_empty() && display.is_empty() {
            continue;
        }
        let lang = json_string_field(obj, &["lang", "language"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let show = json_bool_field(obj, "show").unwrap_or(false);
        parsed = Some(FinalAnswer {
            speech,
            display,
            lang,
            show,
        });
        break;
    }

    let mut answer = parsed.unwrap_or_else(fallback);
    // Fill empty fields.
    if answer.display.trim().is_empty() {
        answer.display = answer.speech.trim().to_string();
    }
    if answer.speech.trim().is_empty() {
        answer.speech = crate::voice::sanitize_for_tts(&answer.display);
        if answer.speech.trim().is_empty() {
            answer.speech = truncate_exact(&answer.display, 300);
        }
    }
    if answer.display.trim().is_empty() {
        answer.display = truncate_exact(&answer.speech, 300);
    }
    answer.speech = answer.speech.trim().to_string();
    answer.display = answer.display.trim().to_string();
    answer
}

/// Default artifact window title for `show=true`: first Markdown heading, else
/// first non-empty line, truncated to 40 characters.
pub(crate) fn artifact_title(display: &str) -> String {
    let mut first_line: Option<&str> = None;
    let mut in_fence = false;
    for line in display.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if t.starts_with('#') {
            let heading = t.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return truncate_exact(heading, 40);
            }
        }
        if first_line.is_none() {
            first_line = Some(t);
        }
    }
    if let Some(line) = first_line {
        return truncate_exact(line, 40);
    }
    "Jawaban".to_string()
}

/// Rough token estimate: chars/4 + per-message overhead.
pub(crate) fn estimate_tokens(text: &str) -> usize {
    text.chars().count() / 4 + 4
}

/// Rough token count for one outgoing message (content + tool-call payloads).
pub(crate) fn message_tokens(msg: &llm::OutgoingMessage) -> usize {
    let content = match &msg.content {
        Value::String(s) => estimate_tokens(s),
        Value::Null => 4,
        other => estimate_tokens(&other.to_string()),
    };
    let tools = msg
        .tool_calls
        .as_ref()
        .map(|calls| {
            calls
                .iter()
                .map(|tc| {
                    estimate_tokens(&tc.function.name) + estimate_tokens(&tc.function.arguments)
                })
                .sum::<usize>()
        })
        .unwrap_or(0);
    content + tools
}

/// Token-aware history trim: when `context_window > 0`, keep the newest history
/// messages that fit into `context_window - output_tokens - system - current
/// user - tool/turn messages`. The current user message, system prompt and
/// output budget are never trimmed. `context_window == 0` disables trimming.
pub(crate) fn trim_history_msgs(
    history: &[llm::OutgoingMessage],
    system: &str,
    current_user: &str,
    turn_msgs: &[llm::OutgoingMessage],
    output_tokens: usize,
    context_window: usize,
) -> Vec<llm::OutgoingMessage> {
    if context_window == 0 {
        return history.to_vec();
    }
    let system_tokens = estimate_tokens(system);
    let user_tokens = estimate_tokens(current_user);
    let turn_tokens: usize = turn_msgs.iter().map(message_tokens).sum();
    let fixed = system_tokens + user_tokens + turn_tokens + output_tokens;
    if fixed >= context_window {
        return Vec::new();
    }
    let mut budget = context_window - fixed;
    let mut kept_rev: Vec<llm::OutgoingMessage> = Vec::new();
    for msg in history.iter().rev() {
        let tokens = message_tokens(msg);
        if tokens > budget {
            break;
        }
        budget -= tokens;
        kept_rev.push(msg.clone());
    }
    kept_rev.reverse();
    kept_rev
}

/// Download a voice on a helper thread, refresh the catalog, and report via
/// activity + toast. (`DownloadVoice` handler.)
fn download_voice_task(
    shared: Shared,
    paths: AppPaths,
    voice: crate::config::VoiceConfig,
    voice_id: String,
) {
    let result = crate::voice::download_voice(&shared, &paths, &voice, &voice_id);
    let catalog = crate::voice::catalog(&paths, &voice);
    crate::state::with_shared(&shared, |s| {
        s.voice_catalog = catalog;
        match result {
            Ok(()) => {
                s.add_activity(
                    ActivityKind::System,
                    "Suara diunduh",
                    format!("Voice {} siap dipakai", truncate_exact(&voice_id, 60)),
                    None,
                    true,
                );
                s.toast(
                    format!("Voice diunduh: {}", truncate_exact(&voice_id, 50)),
                    false,
                );
            }
            Err(e) => {
                s.add_activity(
                    ActivityKind::Error,
                    "Unduh suara gagal",
                    truncate_exact(&e, 160),
                    Some(e.clone()),
                    false,
                );
                s.toast(
                    format!("Gagal mengunduh suara: {}", truncate_exact(&e, 100)),
                    true,
                );
            }
        }
    });
}

#[cfg(test)]
mod wake_verify_tests {
    use super::{
        command_has_content, decide_verification, verify_wake_turn, VerificationDecision as D,
        Worker,
    };
    use crate::config::{AppPaths, AudioConfig};

    #[test]
    fn false_trigger_actions_pause_at_two_and_suppress_custom_at_three() {
        // One false trigger: only the transcript is ignored (+ wake cooldown).
        assert_eq!(Worker::false_trigger_actions(1, true), (false, false));
        assert_eq!(Worker::false_trigger_actions(1, false), (false, false));
        // Two within 90 s: pause all wake listening for 60 s (both engines).
        assert_eq!(Worker::false_trigger_actions(2, true), (false, true));
        assert_eq!(Worker::false_trigger_actions(2, false), (false, true));
        // Three or more: also bypass the custom model for 120 s (KWS/Whisper).
        assert_eq!(Worker::false_trigger_actions(3, true), (true, true));
        assert_eq!(Worker::false_trigger_actions(3, false), (false, true));
        assert_eq!(Worker::false_trigger_actions(5, true), (true, true));
    }

    #[test]
    fn strict_requires_verified_phrase_and_never_accepts_plain_speech() {
        // (a) phrase + command in pre-roll+command -> accept the command.
        assert_eq!(
            decide_verification("strict", true, true, true, 700, true),
            D::AcceptCommand
        );
        // (b) phrase only (user just called) -> valid wake waiting for follow-up.
        assert_eq!(
            decide_verification("strict", true, false, true, 0, true),
            D::AcceptPhraseOnly
        );
        assert_eq!(
            decide_verification("strict", true, false, false, 0, true),
            D::AcceptPhraseOnly
        );
        // (c) YouTube speech: clear command transcript, speech energy, no phrase
        // -> DROP (the v0.9.2 false-accept bug).
        assert_eq!(
            decide_verification("strict", false, true, true, 1200, true),
            D::DropNoPhrase
        );
        assert_eq!(
            decide_verification("strict", false, true, true, 300, true),
            D::DropNoPhrase
        );
        // (d) fan/silence false trigger where STT hallucinates text: no phrase,
        // no real speech energy -> DROP as no_speech.
        assert_eq!(
            decide_verification("strict", false, true, true, 0, true),
            D::DropNoSpeech
        );
        assert_eq!(
            decide_verification("strict", false, true, true, 200, true),
            D::DropNoSpeech
        );
        assert_eq!(
            decide_verification("strict", false, false, false, 0, true),
            D::DropNoSpeech
        );
        // Empty transcript with loud audio (STT failed) and no phrase -> drop.
        assert_eq!(
            decide_verification("strict", false, false, false, 500, true),
            D::DropNoPhrase
        );
    }

    #[test]
    fn strict_falls_back_to_lenient_when_verification_stt_unavailable() {
        // Verification failed (model missing / whisper error) but a real spoken
        // command exists: do not drop everything.
        assert_eq!(
            decide_verification("strict", false, true, true, 400, false),
            D::AcceptErrorFallback
        );
        assert_eq!(
            decide_verification("strict", false, true, true, 300, false),
            D::AcceptErrorFallback
        );
        // Still drop low-energy hallucinations even when verification failed.
        assert_eq!(
            decide_verification("strict", false, true, true, 200, false),
            D::DropNoSpeech
        );
        assert_eq!(
            decide_verification("strict", false, false, false, 0, false),
            D::DropNoSpeech
        );
        // A phrase found in the command transcript itself is accepted even when
        // the pre-roll verification was unavailable.
        assert_eq!(
            decide_verification("strict", true, true, true, 400, false),
            D::AcceptCommand
        );
    }

    #[test]
    fn lenient_and_off_keep_old_energy_rule_but_still_require_transcript() {
        for mode in ["lenient", "off"] {
            // Phrase present -> accepted as before.
            assert_eq!(
                decide_verification(mode, true, true, true, 0, true),
                D::AcceptCommand
            );
            assert_eq!(
                decide_verification(mode, true, false, true, 0, true),
                D::AcceptPhraseOnly
            );
            // No phrase, speech >= 300 ms + non-empty transcript -> old accept.
            assert_eq!(
                decide_verification(mode, false, true, true, 300, true),
                D::AcceptLenientCommand
            );
            assert_eq!(
                decide_verification(mode, false, true, true, 900, true),
                D::AcceptLenientCommand
            );
            // No phrase, low energy -> drop.
            assert_eq!(
                decide_verification(mode, false, true, true, 200, true),
                D::DropNoSpeech
            );
            assert_eq!(
                decide_verification(mode, false, true, true, 0, true),
                D::DropNoSpeech
            );
            // Energy alone without any transcript text is never accepted.
            assert_eq!(
                decide_verification(mode, false, false, false, 900, true),
                D::DropNoSpeech
            );
        }
        // Unknown mode values fail safe to strict.
        assert_eq!(
            decide_verification("bogus", false, true, true, 900, true),
            D::DropNoPhrase
        );
        assert_eq!(
            decide_verification("", false, true, true, 900, true),
            D::DropNoPhrase
        );
    }

    #[test]
    fn command_has_content_distinguishes_phrase_only_from_real_commands() {
        assert!(!command_has_content("", "Hei Xyrion", 0.5));
        assert!(!command_has_content("   ", "Hei Xyrion", 0.5));
        assert!(!command_has_content("Hei Xyrion", "Hei Xyrion", 0.5));
        assert!(!command_has_content("Hei Xyrion!", "Hei Xyrion", 0.5));
        assert!(command_has_content(
            "Hei Xyrion, buka jadwal",
            "Hei Xyrion",
            0.5
        ));
        assert!(command_has_content("buka jadwal besok", "Hei Xyrion", 0.5));
        assert!(command_has_content("tampilkan jadwal", "Hei Xyrion", 0.5));
    }

    fn temp_paths(tag: &str) -> AppPaths {
        let base = std::env::temp_dir().join(format!(
            "xyrion-wakeverify-{tag}-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        }
    }

    #[test]
    fn off_mode_accepts_old_rule_without_local_stt() {
        let paths = temp_paths("off");
        let mut audio = AudioConfig::default();
        audio.wake_verify = "off".into();
        audio.wake_threshold = 0.5;
        let phrase = "Hei Xyrion";
        // Phrase in command transcript (old matcher threshold from wake_threshold).
        let out = verify_wake_turn(
            &paths,
            &audio,
            phrase,
            "Hei Xyrion buka jadwal",
            &[],
            &[],
            0,
        );
        assert_eq!(out.mode, "off");
        assert_eq!(out.decision, D::AcceptCommand);
        assert!(out.verify_model.is_empty());
        assert_eq!(out.verify_ms, 0);
        // Speech energy + transcript, no phrase -> old lenient accept.
        let out = verify_wake_turn(&paths, &audio, phrase, "buka jadwal", &[], &[], 400);
        assert_eq!(out.decision, D::AcceptLenientCommand);
        // Low energy, no phrase -> drop.
        let out = verify_wake_turn(&paths, &audio, phrase, "buka jadwal", &[], &[], 100);
        assert_eq!(out.decision, D::DropNoSpeech);
    }

    #[test]
    fn strict_without_preroll_falls_back_and_never_drops_real_commands() {
        let paths = temp_paths("nopreroll");
        let mut audio = AudioConfig::default();
        audio.wake_verify = "strict".into();
        audio.wake_verify_model = "base".into();
        audio.wake_verify_threshold = 0.5;
        let phrase = "Hei Xyrion";
        // No pre-roll, no audio at all, phrase not in command -> verification
        // unavailable, no energy -> drop as no_speech (fan/silence style).
        let out = verify_wake_turn(&paths, &audio, phrase, "", &[], &[], 0);
        assert_eq!(out.decision, D::DropNoSpeech);
        assert!(out.verify_error.is_some());
        // No pre-roll + command transcript contains the phrase -> accepted.
        let out = verify_wake_turn(
            &paths,
            &audio,
            phrase,
            "Hei Xyrion buka jadwal",
            &[],
            &[],
            500,
        );
        assert_eq!(out.decision, D::AcceptCommand);
        // No pre-roll + real speech command but no phrase: model missing in the
        // temp data dir -> verification error -> safe lenient fallback.
        let out = verify_wake_turn(&paths, &audio, phrase, "buka jadwal", &[], &[], 500);
        assert_eq!(out.decision, D::AcceptErrorFallback);
        assert!(out.verify_error.is_some());
    }

    #[test]
    fn strict_with_preroll_but_missing_model_falls_back_safely() {
        let paths = temp_paths("nomodel");
        let mut audio = AudioConfig::default();
        audio.wake_verify = "strict".into();
        audio.wake_verify_model = "base".into();
        audio.wake_verify_threshold = 0.5;
        let phrase = "Hei Xyrion";
        // 3 s of pre-roll audio + 1 s command audio, but no Whisper model exists
        // under the temp data dir -> local verification errors.
        let preroll = vec![0.01f32; 48_000];
        let command = vec![0.02f32; 16_000];
        let out = verify_wake_turn(
            &paths,
            &audio,
            phrase,
            "buka jadwal",
            &command,
            &preroll,
            500,
        );
        assert_eq!(out.mode, "strict");
        assert!(out.verify_error.is_some(), "missing model must be reported");
        assert_eq!(out.decision, D::AcceptErrorFallback);
        // Same audio, but the command audio is pure silence (0 speech ms) and
        // no phrase: still dropped (no hallucination acceptance).
        let out = verify_wake_turn(
            &paths,
            &audio,
            phrase,
            "buka jadwal",
            &command,
            &preroll,
            100,
        );
        assert_eq!(out.decision, D::DropNoSpeech);
    }
}
