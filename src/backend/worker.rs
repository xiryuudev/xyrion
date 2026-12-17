//! Backend worker: startup, message handling, conversation turn loop (LLM +
//! tools + screenshot vision attachment), voice turns, jobs, auto memory.

use crate::backend::skills::{self, SkillRegistry};
use crate::backend::tools::{self};
use crate::backend::{
    diff, llm, mcp, prompt, truncate_chars, truncate_exact, TurnError, TurnMode, TurnOutcome,
    Worker,
};
use crate::config::AppPaths;
use crate::db::Database;
use crate::state::{ActivityKind, AssistantState, BackendMsg, ChatRole, Shared, SharedState};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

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
                BackendMsg::StartListening | BackendMsg::UserText { .. } if barge_in => {
                    // Barge-in: cut the current TTS and handle the new input next.
                    self.cancel.store(true, Ordering::SeqCst);
                    self.pending.push_back(msg);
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
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.facts = list),
            Err(e) => eprintln!("xyrion: gagal memuat fakta: {e}"),
        }
    }

    pub(crate) fn refresh_notes(&mut self) {
        match self.db.list_notes() {
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.notes = list),
            Err(e) => eprintln!("xyrion: gagal memuat catatan: {e}"),
        }
    }

    pub(crate) fn refresh_inbox(&mut self) {
        match self.db.list_inbox(200) {
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.inbox = list),
            Err(e) => eprintln!("xyrion: gagal memuat inbox: {e}"),
        }
    }

    pub(crate) fn refresh_jobs(&mut self) {
        match self.db.list_jobs() {
            Ok(list) => crate::state::with_shared(&self.shared, |s| s.jobs = list),
            Err(e) => eprintln!("xyrion: gagal memuat job: {e}"),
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
        self.refresh_usage();
        self.publish_skills();
    }

    // ── run loop ────────────────────────────────────────────────────────────

    pub(crate) fn run(&mut self) {
        self.startup();
        let mut last_poll = Instant::now();
        loop {
            if self.shutdown {
                break;
            }
            if let Some(msg) = self.pending.pop_front() {
                self.handle_msg(msg);
                self.maybe_poll_jobs(&mut last_poll);
                continue;
            }
            let interval = self.poll_interval();
            let elapsed = last_poll.elapsed();
            let wait = if elapsed >= interval {
                Duration::from_millis(10)
            } else {
                (interval - elapsed).max(Duration::from_millis(10))
            };
            match self.rx.recv_timeout(wait) {
                Ok(msg) => {
                    self.handle_msg(msg);
                    self.maybe_poll_jobs(&mut last_poll);
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.maybe_poll_jobs(&mut last_poll);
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
            BackendMsg::StartListening => self.handle_start_listening(),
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
            BackendMsg::DeleteFact(id) => match self.db.delete_fact(id) {
                Ok(()) => self.refresh_facts(),
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal menghapus fakta: {e}"), true)
                    });
                }
            },
            BackendMsg::AddFact(content) => {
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
                            s.toast(format!("Gagal menambah fakta: {e}"), true)
                        });
                    }
                }
            }
            BackendMsg::DeleteNote(id) => match self.db.delete_note(id) {
                Ok(()) => self.refresh_notes(),
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal menghapus catatan: {e}"), true)
                    });
                }
            },
            BackendMsg::DeleteJob(id) => match self.db.delete_job(id) {
                Ok(()) => {
                    self.refresh_jobs();
                }
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal menghapus job: {e}"), true)
                    });
                }
            },
            BackendMsg::MarkInboxRead(id) => match self.db.mark_inbox_read(id) {
                Ok(()) => self.refresh_inbox(),
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal menandai inbox: {e}"), true)
                    });
                }
            },
            BackendMsg::ClearInbox => match self.db.clear_inbox() {
                Ok(()) => self.refresh_inbox(),
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("Gagal membersihkan inbox: {e}"), true)
                    });
                }
            },
            BackendMsg::RollbackDiff(id) => self.handle_rollback_diff(id),
            BackendMsg::NewSession => self.handle_new_session(),
            BackendMsg::RunJob(id) => self.handle_run_job(id),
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
        self.refresh_all();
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
        self.background = false;
        self.cancel.store(false, Ordering::SeqCst);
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
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-record".into())
            .spawn(move || {
                let r = crate::voice::record_utterance(&shared, &paths, &audio);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.voice_failure("Rekam gagal", "gagal membuat thread perekaman");
            return;
        }
        let samples = match self.wait_result(&rx, false) {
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
        self.set_state(AssistantState::Thinking, "Mentranskripsi...");
        let voice = cfg.voice.clone();
        let (tx, rx) = mpsc::channel();
        let shared = self.shared.clone();
        let paths = self.paths.clone();
        let spawned = thread::Builder::new()
            .name("xyrion-stt".into())
            .spawn(move || {
                let r = crate::voice::transcribe(&shared, &paths, &voice, &samples);
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            self.voice_failure("Transkripsi gagal", "gagal membuat thread STT");
            return;
        }
        let text = match self.wait_result(&rx, false) {
            None => {
                if self.cancelled() && !self.shutdown {
                    self.mark_stopped();
                } else if !self.shutdown {
                    self.set_state(AssistantState::Idle, "Siap");
                }
                return;
            }
            Some(Ok(t)) => t,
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
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Stt,
                "Transkripsi",
                truncate_exact(&text, 140),
                Some(format!("durasi: {:.1} dtk\nteks: {}", duration, text)),
                true,
            );
        });
        // 3) treat as a normal user text turn (+ speak).
        self.handle_user_text(&text, true);
    }

    fn speak_reply(&mut self, text: &str) {
        let cfg = self.config();
        if !cfg.voice.enabled {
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
        let spawned = thread::Builder::new()
            .name("xyrion-tts".into())
            .spawn(move || {
                let r = crate::voice::speak(&shared, &paths, &voice, &audio, &tts_text);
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
                crate::state::with_shared(&self.shared, |s| {
                    s.add_chat(ChatRole::Assistant, reply.clone(), steps);
                });
                if let Err(e) = self
                    .db
                    .insert_message(&self.session_id, "assistant", &reply)
                {
                    eprintln!("xyrion: gagal menyimpan balasan ke DB: {e}");
                }
                if speak && !self.shutdown {
                    self.speak_reply(&reply);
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
        let detail = format!(
            "tool: {}\n\nargs:\n{}\n\nresult ({}):\n{}",
            name,
            truncate_chars(&args_text, 2500),
            if ok { "ok" } else { "error" },
            truncate_chars(content, 6000)
        );
        let title = name.to_string();
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(kind, title, full_summary, Some(detail), ok);
        });
    }

    /// The LLM + tools loop for one turn. Does not touch chat/DB messages; the
    /// caller (or job runner) records the user/assistant exchange.
    pub(crate) fn run_turn(
        &mut self,
        user_text: &str,
        mode: TurnMode,
    ) -> Result<TurnOutcome, TurnError> {
        let background = mode == TurnMode::Background;
        self.background = background;
        self.cancel.store(false, Ordering::SeqCst);
        let mut steps: Vec<String> = Vec::new();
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
        let max_iters = cfg.llm.max_tool_iterations.clamp(1, 32);
        let request_timeout_s = cfg.llm.request_timeout_s.clamp(5, 600);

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
            let mut messages: Vec<llm::OutgoingMessage> =
                Vec::with_capacity(2 + history_msgs.len() + turn_msgs.len());
            messages.push(llm::OutgoingMessage::system(system));
            messages.extend(history_msgs.iter().cloned());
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
            let (tx, rx) = mpsc::channel();
            let spawned = thread::Builder::new()
                .name("xyrion-llm".into())
                .spawn(move || {
                    let r = llm::chat_completion(&profile2, request_timeout_s, &msgs2, &tools2);
                    let _ = tx.send(r);
                });
            if spawned.is_err() {
                return Err(TurnError::Failed {
                    message: "Gagal membuat thread permintaan LLM".into(),
                    steps,
                });
            }
            let resp = match self.wait_result(&rx, false) {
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
                    if self.cancelled() || self.shutdown {
                        return Err(TurnError::Cancelled { steps });
                    }
                    return Err(TurnError::Failed { message: e, steps });
                }
            };
            if self.cancelled() || self.shutdown {
                return Err(TurnError::Cancelled { steps });
            }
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
                let text = resp.content.trim().to_string();
                let text = if text.is_empty() {
                    "(no reply)".to_string()
                } else {
                    text
                };
                if steps.len() > 24 {
                    steps.truncate(24);
                }
                return Ok(TurnOutcome { text, steps });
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
                let mut image_msg: Option<llm::OutgoingMessage> = None;
                // Screenshot: attach the PNG to the conversation for vision models.
                if name == "screenshot" && outcome.ok {
                    if let Some(path) = tools::system::extract_screenshot_path(&tool_content) {
                        if profile.vision {
                            match std::fs::read(&path) {
                                Ok(bytes) if !bytes.is_empty() => {
                                    use base64::Engine as _;
                                    let b64 =
                                        base64::engine::general_purpose::STANDARD.encode(&bytes);
                                    tool_content = format!(
                                        "Screenshot diambil dan dilampirkan ({} byte) dari {}. Lihat pesan gambar pengguna berikutnya.",
                                        bytes.len(),
                                        path
                                    );
                                    image_msg = Some(llm::OutgoingMessage::user_with_image(
                                        "Screenshot layar terlampir (dari tool screenshot). Analisis gambar ini sesuai permintaan pengguna.",
                                        &format!("data:image/png;base64,{b64}"),
                                    ));
                                }
                                Ok(_) => {
                                    tool_content =
                                        "Screenshot kosong (0 byte); tidak ada gambar yang dilampirkan."
                                            .into();
                                }
                                Err(e) => {
                                    tool_content =
                                        format!("Gagal membaca file screenshot '{}': {e}", path);
                                }
                            }
                        } else {
                            tool_content = "Screenshot tidak bisa dilampirkan karena profil aktif vision=false.".into();
                        }
                    }
                }
                turn_msgs.push(llm::OutgoingMessage::tool(&tc.id, &name, &tool_content));
                if let Some(img) = image_msg {
                    image_msgs.push(img);
                }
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
                "Batas iterasi tool ({max_iters}) tercapai tanpa jawaban akhir. Persempit permintaan atau kurangi langkah tool."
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
        let timeout_s = cfg.llm.request_timeout_s.clamp(5, 60);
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
