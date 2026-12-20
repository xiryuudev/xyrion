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
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum number of vision images attached per tool round (baca_file returns
/// up to 6 per call; extra calls in the same round are capped here).
const MAX_VISION_IMAGES_PER_ROUND: usize = 8;

/// Outcome of checking a wake-origin transcript after STT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeTranscriptOutcome {
    /// The transcript contains the wake phrase (fuzzy match).
    AcceptPhrase,
    /// The wake phrase was spoken before recording started; the recording
    /// contains a real spoken command (enough speech-like energy), so accept
    /// the transcript even though the phrase is absent.
    AcceptCommand,
    /// No clear speech in the recording (fan/room/silence false trigger) and
    /// the transcript is unrelated; drop it and feed the breaker.
    DropFalseWake,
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
                    self.mark_stopped();
                }
                BackendMsg::Shutdown => {
                    self.cancel.store(true, Ordering::SeqCst);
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
                // Wake events are ignored while a turn/operation is already busy.
                BackendMsg::WakeDetected => {}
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
    /// `Database` has no session-listing API, so this uses a short read-only
    /// rusqlite connection (the schema is owned by `db.rs`).
    fn restore_or_create_session(&mut self) -> Result<String, String> {
        let path = self.paths.db_file();
        let mut restored: Option<(String, Vec<(String, String, String)>)> = None;
        if let Ok(conn) = rusqlite::Connection::open(&path) {
            let session: Option<String> = conn
                .query_row(
                    "SELECT id FROM sessions ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok();
            if let Some(id) = session {
                let mut msgs: Vec<(String, String, String)> = Vec::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT role, content, created_at FROM messages WHERE session_id = ?1 ORDER BY id DESC LIMIT 60",
                ) {
                    if let Ok(rows) = stmt.query_map(rusqlite::params![id], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    }) {
                        for row in rows.flatten() {
                            msgs.push(row);
                        }
                    }
                }
                msgs.reverse();
                restored = Some((id, msgs));
            }
        }
        if let Some((id, msgs)) = restored {
            let sid = id.clone();
            crate::state::with_shared(&self.shared, |s| {
                s.active_session = sid;
                for (role, content, created_at) in msgs {
                    let chat_role = match role.as_str() {
                        "user" => ChatRole::User,
                        "assistant" => ChatRole::Assistant,
                        _ => continue,
                    };
                    let time = created_at
                        .get(11..19)
                        .map(|t| t.to_string())
                        .unwrap_or_else(SharedState::now_time);
                    let mid = s.add_chat(chat_role, content, Vec::new());
                    if let Some(m) = s.conversation.iter_mut().find(|m| m.id == mid) {
                        m.time = time;
                    }
                }
            });
            Ok(id)
        } else {
            let id = self.db.create_session("Percakapan")?;
            let sid = id.clone();
            crate::state::with_shared(&self.shared, |s| s.active_session = sid);
            Ok(id)
        }
    }

    // ── message dispatch ────────────────────────────────────────────────────

    fn handle_msg(&mut self, msg: BackendMsg) {
        match msg {
            BackendMsg::UserText { text, speak } => self.handle_user_text(&text, speak),
            BackendMsg::StartListening => {
                self.wake_origin_listening = false;
                self.handle_start_listening();
            }
            // Normally consumed by `pump_control` while a recording thread is active.
            // If it arrives while idle it is simply a no-op.
            BackendMsg::FinishListening => {}
            BackendMsg::Stop => {
                self.cancel.store(true, Ordering::SeqCst);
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

    // ── wake ────────────────────────────────────────────────────────────────

    fn bump_window_show_request(&mut self) {
        crate::state::with_shared(&self.shared, |s| s.window_show_request += 1);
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
            // Busy (thinking/executing/speaking/listening): ignore the wake event.
            return;
        }
        self.wake_origin_listening = true;
        self.handle_start_listening();
    }

    /// Decide the reaction to one more wake-origin false trigger.
    /// Returns `(suppress_custom_model, pause_all_wake)`.
    ///
    /// * 1 false trigger  -> just ignore the transcript + cooldown (wake loop).
    /// * 2 within 90 s    -> bypass the custom model for 120 s (KWS/Whisper).
    /// * 3 within 90 s    -> pause all wake listening for 60 s.
    fn false_trigger_actions(count: usize, custom_active: bool) -> (bool, bool) {
        (custom_active && count >= 2, count >= 3)
    }

    /// Classify a wake-origin transcript. The wake phrase is usually spoken
    /// *before* the helper fires and recording starts, so a normal follow-up
    /// command ("Tampilkan jadwal besok.") often does NOT contain the phrase.
    /// Such a command is accepted when the recorded utterance has real
    /// speech-like energy; only low-energy fan/room/silence recordings with an
    /// unrelated transcript are dropped as false triggers.
    fn classify_wake_transcript(phrase_match: bool, speech_ms: u32) -> WakeTranscriptOutcome {
        if phrase_match {
            WakeTranscriptOutcome::AcceptPhrase
        } else if speech_ms >= crate::voice::WAKE_MIN_SPEECH_MS {
            WakeTranscriptOutcome::AcceptCommand
        } else {
            WakeTranscriptOutcome::DropFalseWake
        }
    }

    /// A wake-detected listening turn produced an unrelated transcript from a
    /// recording with no clear speech (fan/room noise or silence, where STT
    /// hallucinates phrases like "Terima kasih telah menonton!"). Never send it
    /// to the LLM/TTS: drop it, show why, and suspend the custom model / wake
    /// after repeated false triggers.
    fn handle_false_wake(
        &mut self,
        transcript: &str,
        phrase: &str,
        stt_engine: &str,
        speech_ms: u32,
    ) {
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
        let heard = crate::backend::truncate_exact(transcript.trim(), 90);
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Idle, "Siap");
            s.status = "Tanpa suara bicara — wake diabaikan".into();
            let mut detail = format!(
                "frasa wake: \"{phrase}\"\nSTT: {stt_engine}\nenergi bicara: {speech_ms} ms (minimum {} ms)\nfalse trigger ke-{count} dalam 90 dtk",
                crate::voice::WAKE_MIN_SPEECH_MS
            );
            if suppress_custom {
                detail.push_str("\nmodel pribadi dijeda 120 dtk (fallback KWS/Whisper)");
            }
            if pause_all {
                detail.push_str("\nwake dijeda 60 dtk");
            }
            s.add_activity(
                ActivityKind::Wake,
                "Wake diabaikan (tanpa suara bicara)",
                format!("Terdengar: \"{heard}\""),
                Some(detail),
                false,
            );
            let mut msg = format!(
                "Wake diabaikan: tidak ada suara bicara yang jelas (hanya latar/kipas; terdengar \"{}\").",
                crate::backend::truncate_exact(transcript.trim(), 60)
            );
            if suppress_custom {
                s.wake_custom_suppressed_until = Some(now + Duration::from_secs(120));
                msg.push_str(" Model pribadi dijeda 2 menit — memakai KWS/Whisper. Latih ulang dengan rekaman negatif suara ruangan/kipas.");
            }
            if pause_all {
                s.wake_paused_until = Some(now + Duration::from_secs(60));
                msg.push_str(" Wake dijeda 60 detik karena false trigger berulang.");
            }
            s.toast(msg, true);
        });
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
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membuat sesi baru: {e}"), true)
                });
            }
        }
    }

    fn handle_rollback_diff(&mut self, id: u64) {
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
        self.wake_origin_listening = false;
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
        // Surface/focus the main window when a listening turn starts (wake/hotkey/PTT).
        self.bump_window_show_request();
        let cfg = self.config();
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Listening, "Mendengarkan...");
            s.add_activity(
                ActivityKind::Wake,
                "Sesi suara dimulai",
                "Mendengarkan (wake/hotkey/PTT)...",
                None,
                true,
            );
        });
        // 1) record (helper thread so Stop stays responsive)
        let audio = cfg.audio.clone();
        let voice_debug = std::env::var("XYRION_VOICE_DEBUG")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let voice_t0 = std::time::Instant::now();
        let finish = Arc::new(AtomicBool::new(false));
        self.finish_listening = Some(finish.clone());
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-record".into())
            .spawn(move || {
                let r = crate::voice::record_utterance_until(&shared, &paths, &audio, finish);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.finish_listening = None;
            self.voice_failure("Rekam gagal", "gagal membuat thread perekaman");
            return;
        }
        let recorded = self.wait_result(&rx, false);
        self.finish_listening = None;
        if voice_debug {
            eprintln!(
                "xyrion voice: recording took {}ms (ok={})",
                voice_t0.elapsed().as_millis(),
                matches!(&recorded, Some(Ok(v)) if !v.is_empty())
            );
        }
        let samples = match recorded {
            None => {
                if self.cancelled() && !self.shutdown {
                    self.mark_stopped();
                } else {
                    self.set_state(AssistantState::Idle, "Siap");
                }
                return;
            }
            Some(Ok(s)) => s,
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
        let duration = samples.len() as f32 / 16_000.0;
        if samples.is_empty() || duration < 0.15 {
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
                s.set_state(AssistantState::Idle, "Siap");
                s.status = "Tidak ada suara terdeteksi".into();
            });
            return;
        }
        // 2) transcribe
        // Measure speech-like energy in the recorded utterance before `samples`
        // is moved into the STT thread: a wake-origin command may legitimately
        // not contain the wake phrase (the phrase was spoken before recording
        // started), while fan/silence false triggers have no speech energy.
        let wake_speech_ms = if from_wake {
            crate::voice::speech_ms_above(&samples, crate::voice::WAKE_SPEECH_FRAME_RMS)
        } else {
            0
        };
        self.set_state(AssistantState::Thinking, "Mentranskripsi...");
        let stt_t0 = std::time::Instant::now();
        let voice = cfg.voice.clone();
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-stt".into())
            .spawn(move || {
                let r = crate::voice::transcribe_detailed(&shared, &paths, &voice, &samples);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.voice_failure("Transkripsi gagal", "gagal membuat thread STT");
            return;
        }
        let (text, stt_engine) = match self.wait_result(&rx, false) {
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
        if voice_debug {
            eprintln!(
                "xyrion voice: transcription took {}ms (engine={}, chars={})",
                stt_t0.elapsed().as_millis(),
                stt_engine,
                text.chars().count()
            );
        }
        if self.cancelled() || self.shutdown {
            if !self.shutdown {
                self.mark_stopped();
            }
            return;
        }
        let text = text.trim().to_string();
        if text.is_empty() {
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
        // A wake-triggered turn must still contain the wake phrase after STT.
        // Fan/room noise can make the personal model fire and STT hallucinate
        // unrelated phrases ("Terima kasih telah menonton!"); dropping those
        // transcripts here stops the wake -> message -> TTS -> wake loop before
        // any chat/LLM/TTS work happens.
        if from_wake {
            let cfg_now = self.config();
            let phrase = {
                let p = cfg_now.audio.wake_phrase.trim();
                if p.is_empty() {
                    "Hei Xyrion".to_string()
                } else {
                    p.to_string()
                }
            };
            let threshold = if cfg_now.audio.wake_threshold.is_finite() {
                cfg_now.audio.wake_threshold.clamp(0.1, 1.0)
            } else {
                0.5
            };
            let phrase_match = crate::voice::matches_wake_phrase(&text, &phrase, threshold);
            match Self::classify_wake_transcript(phrase_match, wake_speech_ms) {
                WakeTranscriptOutcome::AcceptPhrase => {}
                WakeTranscriptOutcome::AcceptCommand => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Wake,
                            "Perintah setelah wake",
                            format!("Terdengar: \"{}\"", truncate_exact(&text, 100)),
                            Some(format!(
                                "frasa wake tidak ada di transkrip (frasa diucapkan sebelum perekaman mulai); energi bicara {wake_speech_ms} ms ≥ {} ms → diterima sebagai perintah",
                                crate::voice::WAKE_MIN_SPEECH_MS
                            )),
                            true,
                        );
                    });
                }
                WakeTranscriptOutcome::DropFalseWake => {
                    self.handle_false_wake(&text, &phrase, &stt_engine, wake_speech_ms);
                    return;
                }
            }
            self.wake_false_triggers.clear();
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
    }

    // ── text turn ───────────────────────────────────────────────────────────

    fn handle_user_text(&mut self, raw: &str, speak: bool) {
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
        if let Err(e) = self.db.insert_message(&self.session_id, "user", &text) {
            eprintln!("xyrion: gagal menyimpan pesan user ke DB: {e}");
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
                if let Err(e) = self
                    .db
                    .insert_message(&self.session_id, "assistant", &reply)
                {
                    eprintln!("xyrion: gagal menyimpan balasan ke DB: {e}");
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

    fn log_tool_activity(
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
        result
    }

    fn run_turn_inner(
        &mut self,
        user_text: &str,
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        let background = mode == TurnMode::Background;
        self.background = background;
        self.cancel.store(false, Ordering::SeqCst);
        let mut steps: Vec<String> = Vec::new();
        let mut turn_thinking = String::new();
        let cfg = self.config();
        let profile = match cfg.active_profile().cloned() {
            Ok(p) => p,
            Err(e) => return Err(TurnError::Failed { message: e, steps }),
        };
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
            messages.push(llm::OutgoingMessage::user(user_text.to_string()));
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
            let accept_reasoning = Arc::new(AtomicBool::new(!background));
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
            let call_reasoning = if callback_fired {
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

    fn maybe_extract_memory(&self, user_text: &str, assistant_text: &str) {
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
mod false_trigger_tests {
    use super::Worker;

    #[test]
    fn false_trigger_actions_escalate_from_ignore_to_suspend_to_pause() {
        // One false trigger: only the transcript is ignored (+ wake cooldown).
        assert_eq!(Worker::false_trigger_actions(1, true), (false, false));
        assert_eq!(Worker::false_trigger_actions(1, false), (false, false));
        // Two in 90 s: bypass the custom model (KWS/Whisper fallback).
        assert_eq!(Worker::false_trigger_actions(2, true), (true, false));
        // Without a custom model there is nothing to suppress until the third.
        assert_eq!(Worker::false_trigger_actions(2, false), (false, false));
        // Three or more: also pause all wake listening for a minute.
        assert_eq!(Worker::false_trigger_actions(3, true), (true, true));
        assert_eq!(Worker::false_trigger_actions(3, false), (false, true));
        assert_eq!(Worker::false_trigger_actions(5, true), (true, true));
    }

    #[test]
    fn wake_transcript_accepts_commands_without_phrase_but_drops_low_energy_false_triggers() {
        use super::WakeTranscriptOutcome::{AcceptCommand, AcceptPhrase, DropFalseWake};
        // Phrase present (even when recorded softly): always accepted.
        assert_eq!(Worker::classify_wake_transcript(true, 0), AcceptPhrase);
        assert_eq!(Worker::classify_wake_transcript(true, 900), AcceptPhrase);
        // Command without the phrase in the transcript: accepted when the
        // recording contains enough speech-like energy (user said "Hei Xyrion",
        // paused, then "Tampilkan jadwal besok." — the phrase was before the
        // recording started).
        assert_eq!(Worker::classify_wake_transcript(false, 300), AcceptCommand);
        assert_eq!(Worker::classify_wake_transcript(false, 800), AcceptCommand);
        // Fan/silence false trigger: recording has no clear speech (fan
        // captures produce 0-200 ms above the 0.06 RMS frame threshold).
        assert_eq!(Worker::classify_wake_transcript(false, 0), DropFalseWake);
        assert_eq!(Worker::classify_wake_transcript(false, 200), DropFalseWake);
        assert_eq!(Worker::classify_wake_transcript(false, 299), DropFalseWake);
    }
}
