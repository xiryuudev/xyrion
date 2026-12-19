use crate::state::{InboxItem, JobInfo, JobRunInfo, MemoryFact, NoteInfo, UsageStats};
use rusqlite::{params, Connection};
use std::path::Path;

/// Fields needed to insert or fully update a scheduled job row.
#[derive(Clone, Debug, Default)]
pub struct JobInput {
    pub prompt: String,
    /// Delivery mode: `inbox` | `notify` | `chat` | `ask` | `routine`.
    pub kind: String,
    /// Routine delivery target: `inbox` | `notify` | `chat`.
    pub deliver: String,
    pub schedule_kind: String,
    pub next_run: String,
    pub interval_s: Option<i64>,
    pub at_time: Option<String>,
    pub weekdays: Vec<u8>,
    pub month_day: Option<u8>,
    pub cron: Option<String>,
    pub until: Option<String>,
    pub remaining: Option<u32>,
    pub notify: Option<bool>,
    pub sound: Option<bool>,
    pub speak: Option<bool>,
    pub open_window: Option<bool>,
    pub enabled: bool,
}

/// One completed (or failed/missed) job execution to store in `job_runs`.
#[derive(Clone, Debug, Default)]
pub struct JobRunRecord {
    pub job_id: i64,
    pub job_kind: String,
    pub prompt: String,
    pub scheduled_for: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// `ok` | `failed` | `cancelled` | `timeout` | `missed`.
    pub status: String,
    pub late: bool,
    /// `schedule` | `manual` | `catch-up`.
    pub triggered_by: String,
    pub summary: String,
    pub detail: Option<String>,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create db dir: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open db: {e}"))?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open memory db: {e}"))?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS facts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    content TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS notes (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    title TEXT NOT NULL,
                    body TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS jobs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    prompt TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    next_run TEXT NOT NULL,
                    interval_s INTEGER,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS inbox (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    title TEXT NOT NULL,
                    body TEXT NOT NULL,
                    read INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS job_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    job_id INTEGER NOT NULL,
                    job_kind TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    scheduled_for TEXT NOT NULL,
                    started_at TEXT NOT NULL,
                    finished_at TEXT,
                    status TEXT NOT NULL,
                    late INTEGER NOT NULL DEFAULT 0,
                    triggered_by TEXT NOT NULL DEFAULT 'schedule',
                    summary TEXT NOT NULL DEFAULT '',
                    detail TEXT
                );
                CREATE TABLE IF NOT EXISTS usage (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    profile TEXT NOT NULL,
                    model TEXT NOT NULL,
                    prompt_tokens INTEGER NOT NULL,
                    completion_tokens INTEGER NOT NULL,
                    created_at TEXT NOT NULL
                );
                "#,
            )
            .map_err(|e| format!("migrate db: {e}"))?;
        // v0.8: richer scheduled jobs. ALTER TABLE for existing databases;
        // brand-new DBs get the columns here too (the CREATE above stays the
        // legacy base so old files can be migrated in place).
        for (col, decl) in [
            ("deliver", "TEXT NOT NULL DEFAULT 'inbox'"),
            ("schedule_kind", "TEXT NOT NULL DEFAULT 'once'"),
            ("at_time", "TEXT"),
            ("weekdays", "TEXT"),
            ("month_day", "INTEGER"),
            ("cron", "TEXT"),
            ("until", "TEXT"),
            ("remaining", "INTEGER"),
            ("notify", "INTEGER"),
            ("sound", "INTEGER"),
            ("speak", "INTEGER"),
            ("show_window", "INTEGER"),
            ("last_run_at", "TEXT"),
            ("last_status", "TEXT"),
            ("last_summary", "TEXT"),
        ] {
            self.ensure_column("jobs", col, decl)?;
        }
        // Legacy rows: old `reminder` was silent-inbox; the new default for a
        // reminder is a real notification. Old `routine` keeps Inbox delivery.
        // Old recurring jobs (interval_s > 0) become schedule_kind='interval';
        // one-shot rows stay 'once'.
        self.conn
            .execute_batch(
                "UPDATE jobs SET kind = 'notify' WHERE kind = 'reminder';
                 UPDATE jobs SET kind = 'routine' WHERE kind NOT IN ('inbox','notify','chat','ask','routine');
                 UPDATE jobs SET schedule_kind = 'interval' WHERE interval_s IS NOT NULL AND interval_s > 0 AND schedule_kind = 'once';
                 UPDATE jobs SET deliver = 'inbox' WHERE deliver IS NULL OR deliver = '';",
            )
            .map_err(|e| format!("migrate jobs v2: {e}"))?;
        Ok(())
    }

    /// Add a column if it doesn't exist yet (idempotent SQLite migration).
    fn ensure_column(&self, table: &str, column: &str, decl: &str) -> Result<(), String> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(|e| format!("pragma {table}: {e}"))?;
        let exists = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| format!("pragma rows {table}: {e}"))?
            .filter_map(|r| r.ok())
            .any(|name| name == column);
        drop(stmt);
        if !exists {
            self.conn
                .execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
                    [],
                )
                .map_err(|e| format!("alter {table}.{column}: {e}"))?;
        }
        Ok(())
    }

    fn now() -> String {
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
    }

    // ── sessions & messages ────────────────────────────────────────────

    pub fn create_session(&self, title: &str) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.conn
            .execute(
                "INSERT INTO sessions (id, title, created_at) VALUES (?1, ?2, ?3)",
                params![id, title, Self::now()],
            )
            .map_err(|e| format!("create session: {e}"))?;
        Ok(id)
    }

    pub fn insert_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO messages (session_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![session_id, role, content, Self::now()],
            )
            .map_err(|e| format!("insert message: {e}"))?;
        Ok(())
    }

    /// Chronological (role, content) pairs for a session.
    pub fn recent_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT role, content FROM messages WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(|e| format!("prepare messages: {e}"))?;
        let rows = stmt
            .query_map(params![session_id, limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query messages: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        out.reverse();
        Ok(out)
    }

    // ── facts (long-term memory) ───────────────────────────────────────

    pub fn list_facts(&self) -> Result<Vec<MemoryFact>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, content, created_at FROM facts ORDER BY id")
            .map_err(|e| format!("prepare facts: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(MemoryFact {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    created_at: row.get(2)?,
                })
            })
            .map_err(|e| format!("query facts: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    /// Returns true when a new fact was inserted.
    pub fn add_fact(&self, content: &str) -> Result<bool, String> {
        let content = content.trim();
        if content.is_empty() {
            return Ok(false);
        }
        let changed = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO facts (content, created_at) VALUES (?1, ?2)",
                params![content, Self::now()],
            )
            .map_err(|e| format!("add fact: {e}"))?;
        Ok(changed > 0)
    }

    pub fn delete_fact(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM facts WHERE id = ?1", params![id])
            .map_err(|e| format!("delete fact: {e}"))?;
        Ok(())
    }

    // ── notes ──────────────────────────────────────────────────────────

    pub fn list_notes(&self) -> Result<Vec<NoteInfo>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, title, body, created_at FROM notes ORDER BY id DESC")
            .map_err(|e| format!("prepare notes: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(NoteInfo {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })
            .map_err(|e| format!("query notes: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn add_note(&self, title: &str, body: &str) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO notes (title, body, created_at) VALUES (?1, ?2, ?3)",
                params![title, body, Self::now()],
            )
            .map_err(|e| format!("add note: {e}"))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn delete_note(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM notes WHERE id = ?1", params![id])
            .map_err(|e| format!("delete note: {e}"))?;
        Ok(())
    }

    // ── jobs ───────────────────────────────────────────────────────────

    fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobInfo> {
        let weekdays_raw: Option<String> = row.get(8)?;
        let weekdays: Vec<u8> = weekdays_raw
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse::<u8>().ok())
            .filter(|d| (1..=7).contains(d))
            .collect();
        let opt_bool = |v: Option<i64>| v.map(|n| n != 0);
        Ok(JobInfo {
            id: row.get(0)?,
            prompt: row.get(1)?,
            kind: row.get(2)?,
            deliver: row
                .get::<_, Option<String>>(3)?
                .unwrap_or_else(|| "inbox".into()),
            next_run: row.get(4)?,
            interval_s: row.get(5)?,
            enabled: row.get::<_, i64>(6)? != 0,
            schedule_kind: row
                .get::<_, Option<String>>(7)?
                .unwrap_or_else(|| "once".into()),
            at_time: row.get(9)?,
            weekdays,
            month_day: row.get::<_, Option<i64>>(10)?.map(|n| n.clamp(1, 31) as u8),
            cron: row.get(11)?,
            until: row.get(12)?,
            remaining: row.get::<_, Option<i64>>(13)?.map(|n| n.max(0) as u32),
            notify: opt_bool(row.get(14)?),
            sound: opt_bool(row.get(15)?),
            speak: opt_bool(row.get(16)?),
            open_window: opt_bool(row.get(17)?),
            last_run_at: row.get(18)?,
            last_status: row.get(19)?,
            last_summary: row.get(20)?,
            schedule_desc: String::new(),
        })
    }

    pub fn list_jobs(&self) -> Result<Vec<JobInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, prompt, kind, deliver, next_run, interval_s, enabled,
                        schedule_kind, weekdays, at_time, month_day, cron, until,
                        remaining, notify, sound, speak, show_window, last_run_at,
                        last_status, last_summary
                 FROM jobs ORDER BY next_run, id",
            )
            .map_err(|e| format!("prepare jobs: {e}"))?;
        let rows = stmt
            .query_map([], Self::row_to_job)
            .map_err(|e| format!("query jobs: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn get_job(&self, id: i64) -> Result<Option<JobInfo>, String> {
        Ok(self.list_jobs()?.into_iter().find(|j| j.id == id))
    }

    fn bool_opt(v: Option<bool>) -> Option<i64> {
        v.map(|b| if b { 1 } else { 0 })
    }

    pub fn add_job(&self, job: &JobInput) -> Result<i64, String> {
        let weekdays = job
            .weekdays
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(",");
        self.conn
            .execute(
                "INSERT INTO jobs (prompt, kind, deliver, next_run, interval_s, enabled,
                                   created_at, schedule_kind, at_time, weekdays, month_day,
                                   cron, until, remaining, notify, sound, speak, show_window)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![
                    job.prompt,
                    job.kind,
                    job.deliver,
                    job.next_run,
                    job.interval_s,
                    if job.enabled { 1 } else { 0 },
                    Self::now(),
                    job.schedule_kind,
                    job.at_time,
                    weekdays,
                    job.month_day.map(|d| d as i64),
                    job.cron,
                    job.until,
                    job.remaining.map(|r| r as i64),
                    Self::bool_opt(job.notify),
                    Self::bool_opt(job.sound),
                    Self::bool_opt(job.speak),
                    Self::bool_opt(job.open_window),
                ],
            )
            .map_err(|e| format!("add job: {e}"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Replace every editable field of an existing job (keeps id/created_at).
    pub fn update_job(&self, id: i64, job: &JobInput) -> Result<(), String> {
        let weekdays = job
            .weekdays
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let changed = self
            .conn
            .execute(
                "UPDATE jobs SET prompt=?1, kind=?2, deliver=?3, next_run=?4, interval_s=?5,
                                 enabled=?6, schedule_kind=?7, at_time=?8, weekdays=?9,
                                 month_day=?10, cron=?11, until=?12, remaining=?13,
                                 notify=?14, sound=?15, speak=?16, show_window=?17
                 WHERE id=?18",
                params![
                    job.prompt,
                    job.kind,
                    job.deliver,
                    job.next_run,
                    job.interval_s,
                    if job.enabled { 1 } else { 0 },
                    job.schedule_kind,
                    job.at_time,
                    weekdays,
                    job.month_day.map(|d| d as i64),
                    job.cron,
                    job.until,
                    job.remaining.map(|r| r as i64),
                    Self::bool_opt(job.notify),
                    Self::bool_opt(job.sound),
                    Self::bool_opt(job.speak),
                    Self::bool_opt(job.open_window),
                    id,
                ],
            )
            .map_err(|e| format!("update job: {e}"))?;
        if changed == 0 {
            return Err(format!("Job #{id} tidak ditemukan."));
        }
        Ok(())
    }

    pub fn delete_job(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM jobs WHERE id = ?1", params![id])
            .map_err(|e| format!("delete job: {e}"))?;
        Ok(())
    }

    pub fn update_job_next(&self, id: i64, next_run: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET next_run = ?1 WHERE id = ?2",
                params![next_run, id],
            )
            .map_err(|e| format!("update job: {e}"))?;
        Ok(())
    }

    pub fn set_job_enabled(&self, id: i64, enabled: bool) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET enabled = ?1 WHERE id = ?2",
                params![if enabled { 1 } else { 0 }, id],
            )
            .map_err(|e| format!("set job enabled: {e}"))?;
        Ok(())
    }

    pub fn update_job_remaining(&self, id: i64, remaining: Option<u32>) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET remaining = ?1 WHERE id = ?2",
                params![remaining.map(|r| r as i64), id],
            )
            .map_err(|e| format!("update job remaining: {e}"))?;
        Ok(())
    }

    pub fn delete_job_occurrence(&self, id: i64) -> Result<(), String> {
        self.delete_job(id)
    }

    /// Jobs whose next_run is due at or before `now` (format "%Y-%m-%d %H:%M:%S").
    pub fn due_jobs(&self, now: &str) -> Result<Vec<JobInfo>, String> {
        let all = self.list_jobs()?;
        Ok(all
            .into_iter()
            .filter(|j| j.enabled && j.next_run.as_str() <= now)
            .collect())
    }

    // ── job runs (execution history) ───────────────────────────────────

    pub fn record_job_run(&self, run: &JobRunRecord, history_limit: usize) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO job_runs (job_id, job_kind, prompt, scheduled_for, started_at,
                                       finished_at, status, late, triggered_by, summary, detail)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    run.job_id,
                    run.job_kind,
                    run.prompt,
                    run.scheduled_for,
                    run.started_at,
                    run.finished_at,
                    run.status,
                    if run.late { 1 } else { 0 },
                    run.triggered_by,
                    run.summary,
                    run.detail,
                ],
            )
            .map_err(|e| format!("record job run: {e}"))?;
        // Keep the job row's quick-glance last result in sync (works even for
        // one-shot jobs until they are deleted; history keeps the full row).
        self.conn
            .execute(
                "UPDATE jobs SET last_run_at=?1, last_status=?2, last_summary=?3 WHERE id=?4",
                params![run.started_at, run.status, run.summary, run.job_id],
            )
            .map_err(|e| format!("update job last run: {e}"))?;
        if history_limit > 0 {
            self.prune_job_runs(history_limit)?;
        }
        Ok(())
    }

    pub fn prune_job_runs(&self, history_limit: usize) -> Result<(), String> {
        if history_limit == 0 {
            return Ok(());
        }
        self.conn
            .execute(
                "DELETE FROM job_runs WHERE id NOT IN (SELECT id FROM job_runs ORDER BY id DESC LIMIT ?1)",
                params![history_limit as i64],
            )
            .map_err(|e| format!("prune job runs: {e}"))?;
        Ok(())
    }

    pub fn list_job_runs(&self, limit: usize) -> Result<Vec<JobRunInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, job_id, job_kind, prompt, scheduled_for, started_at, finished_at,
                        status, late, triggered_by, summary, detail
                 FROM job_runs ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("prepare job runs: {e}"))?;
        let rows = stmt
            .query_map(params![limit.max(1) as i64], |row| {
                Ok(JobRunInfo {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    job_kind: row.get(2)?,
                    prompt: row.get(3)?,
                    scheduled_for: row.get(4)?,
                    started_at: row.get(5)?,
                    finished_at: row.get(6)?,
                    status: row.get(7)?,
                    late: row.get::<_, i64>(8)? != 0,
                    triggered_by: row.get(9)?,
                    summary: row.get(10)?,
                    detail: row.get(11)?,
                })
            })
            .map_err(|e| format!("query job runs: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn clear_job_runs(&self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM job_runs", [])
            .map_err(|e| format!("clear job runs: {e}"))?;
        Ok(())
    }

    // ── inbox ──────────────────────────────────────────────────────────

    pub fn list_inbox(&self, limit: usize) -> Result<Vec<InboxItem>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, title, body, read, created_at FROM inbox ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("prepare inbox: {e}"))?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(InboxItem {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    read: row.get::<_, i64>(3)? != 0,
                    created_at: row.get(4)?,
                })
            })
            .map_err(|e| format!("query inbox: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn add_inbox(&self, title: &str, body: &str) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO inbox (title, body, read, created_at) VALUES (?1, ?2, 0, ?3)",
                params![title, body, Self::now()],
            )
            .map_err(|e| format!("add inbox: {e}"))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn mark_inbox_read(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("UPDATE inbox SET read = 1 WHERE id = ?1", params![id])
            .map_err(|e| format!("mark inbox read: {e}"))?;
        Ok(())
    }

    pub fn clear_inbox(&self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM inbox", [])
            .map_err(|e| format!("clear inbox: {e}"))?;
        Ok(())
    }

    /// Keep only the newest `max` Inbox items (0 = unlimited).
    pub fn prune_inbox(&self, max: usize) -> Result<(), String> {
        if max == 0 {
            return Ok(());
        }
        self.conn
            .execute(
                "DELETE FROM inbox WHERE id NOT IN (SELECT id FROM inbox ORDER BY id DESC LIMIT ?1)",
                params![max as i64],
            )
            .map_err(|e| format!("prune inbox: {e}"))?;
        Ok(())
    }

    // ── usage ──────────────────────────────────────────────────────────

    pub fn record_usage(
        &self,
        profile: &str,
        model: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO usage (profile, model, prompt_tokens, completion_tokens, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![profile, model, prompt_tokens as i64, completion_tokens as i64, Self::now()],
            )
            .map_err(|e| format!("record usage: {e}"))?;
        Ok(())
    }

    pub fn usage_totals(&self) -> Result<UsageStats, String> {
        let row = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(completion_tokens), 0) FROM usage",
                [],
                |row| {
                    Ok(UsageStats {
                        requests: row.get::<_, i64>(0)? as u64,
                        prompt_tokens: row.get::<_, i64>(1)? as u64,
                        completion_tokens: row.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .map_err(|e| format!("usage totals: {e}"))?;
        Ok(row)
    }
}
