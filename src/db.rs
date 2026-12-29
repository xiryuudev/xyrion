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

/// One row of the session history list (v0.18).
#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub created_at: String,
    /// Last activity: newest message time, falling back to created_at.
    pub last_at: String,
    pub pinned: bool,
    pub message_count: i64,
    /// First 140 chars of the newest message (for cards/previews).
    pub preview: String,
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
        self.ensure_column("sessions", "pinned", "INTEGER NOT NULL DEFAULT 0")?;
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

    /// Insert a message and return its rowid (v0.18: used by chat edit/regenerate).
    pub fn insert_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO messages (session_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![session_id, role, content, Self::now()],
            )
            .map_err(|e| format!("insert message: {e}"))?;
        Ok(self.conn.last_insert_rowid())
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

    /// All sessions, pinned first then newest activity (v0.18 history list).
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        self.query_sessions(None)
    }

    /// Sessions whose title OR any message content matches `query` (case-insensitive).
    pub fn search_sessions(&self, query: &str) -> Result<Vec<SessionSummary>, String> {
        let q = query.trim();
        if q.is_empty() {
            return self.list_sessions();
        }
        self.query_sessions(Some(q))
    }

    fn query_sessions(&self, query: Option<&str>) -> Result<Vec<SessionSummary>, String> {
        const COLS: &str = "s.id, s.title, s.created_at, s.pinned, \
            COALESCE((SELECT MAX(m.created_at) FROM messages m WHERE m.session_id = s.id), s.created_at), \
            (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id), \
            COALESCE((SELECT m.content FROM messages m WHERE m.session_id = s.id ORDER BY m.id DESC LIMIT 1), '')";
        let mut out: Vec<SessionSummary> = Vec::new();
        let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<SessionSummary> {
            let preview: String = row.get(6)?;
            let preview: String = preview
                .replace(['\n', '\r'], " ")
                .chars()
                .take(140)
                .collect();
            Ok(SessionSummary {
                id: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
                pinned: row.get::<_, i64>(3)? != 0,
                last_at: row.get(4)?,
                message_count: row.get(5)?,
                preview,
            })
        };
        if let Some(q) = query {
            // Escape LIKE wildcards so a literal % or _ in the query is not a wildcard.
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pat = format!("%{escaped}%");
            let sql = format!(
                "SELECT {COLS} FROM sessions s \
                 WHERE s.title LIKE ?1 ESCAPE '\\' OR EXISTS (\
                   SELECT 1 FROM messages m WHERE m.session_id = s.id AND m.content LIKE ?1 ESCAPE '\\')\
                 ORDER BY s.pinned DESC, 5 DESC, s.rowid DESC"
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| format!("prepare search sessions: {e}"))?;
            let rows = stmt
                .query_map(params![pat], map)
                .map_err(|e| format!("query search sessions: {e}"))?;
            for r in rows {
                out.push(r.map_err(|e| format!("row: {e}"))?);
            }
        } else {
            let sql = format!(
                "SELECT {COLS} FROM sessions s ORDER BY s.pinned DESC, 5 DESC, s.rowid DESC"
            );
            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| format!("prepare sessions: {e}"))?;
            let rows = stmt
                .query_map([], map)
                .map_err(|e| format!("query sessions: {e}"))?;
            for r in rows {
                out.push(r.map_err(|e| format!("row: {e}"))?);
            }
        }
        Ok(out)
    }

    /// Messages of one session in chronological order: (id, role, content, created_at).
    pub fn session_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<(i64, String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, role, content, created_at FROM messages WHERE session_id = ?1 ORDER BY id")
            .map_err(|e| format!("prepare session messages: {e}"))?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| format!("query session messages: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<(), String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("judul sesi tidak boleh kosong".into());
        }
        self.conn
            .execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title, id],
            )
            .map_err(|e| format!("rename session: {e}"))?;
        Ok(())
    }

    /// Delete a session together with its messages.
    pub fn delete_session(&self, id: &str) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM messages WHERE session_id = ?1", params![id])
            .map_err(|e| format!("delete session messages: {e}"))?;
        self.conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(|e| format!("delete session: {e}"))?;
        Ok(())
    }

    pub fn set_session_pinned(&self, id: &str, pinned: bool) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE sessions SET pinned = ?1 WHERE id = ?2",
                params![pinned as i64, id],
            )
            .map_err(|e| format!("pin session: {e}"))?;
        Ok(())
    }

    /// Delete message rows from `db_id` onward (inclusive) within a session.
    pub fn truncate_messages_from(&self, session_id: &str, db_id: i64) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND id >= ?2",
                params![session_id, db_id],
            )
            .map_err(|e| format!("truncate messages: {e}"))?;
        Ok(())
    }

    /// Auto-title a generically titled session from its first user message.
    /// Leaves user-renamed / already-specific titles alone. Returns the new title.
    pub fn maybe_auto_title(
        &self,
        session_id: &str,
        first_user_text: &str,
    ) -> Result<Option<String>, String> {
        let title: Option<String> = self
            .conn
            .query_row(
                "SELECT title FROM sessions WHERE id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .ok();
        let Some(title) = title else { return Ok(None) };
        let generic = matches!(title.trim(), "" | "Percakapan" | "Percakapan baru");
        if !generic {
            return Ok(None);
        }
        let mut new_title: String = first_user_text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if new_title.is_empty() {
            return Ok(None);
        }
        let max = 48usize;
        if new_title.chars().count() > max {
            new_title = new_title.chars().take(max - 1).collect::<String>() + "…";
        }
        self.conn
            .execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![new_title, session_id],
            )
            .map_err(|e| format!("auto title session: {e}"))?;
        Ok(Some(new_title))
    }

    /// Newest user message of a session: (row id, content).
    pub fn last_user_message(&self, session_id: &str) -> Result<Option<(i64, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, content FROM messages WHERE session_id = ?1 AND role = 'user' ORDER BY id DESC LIMIT 1")
            .map_err(|e| format!("prepare last user msg: {e}"))?;
        let mut rows = stmt
            .query_map(params![session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query last user msg: {e}"))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| format!("row: {e}"))?)),
            None => Ok(None),
        }
    }

    /// Timestamp (`YYYY-MM-DD HH:MM:SS`, local) of the newest user prompt in a
    /// session, or None for an empty/new session. Used to tell the model how
    /// long ago the previous prompt was.
    pub fn last_user_message_time(&self, session_id: &str) -> Result<Option<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT created_at FROM messages WHERE session_id = ?1 AND role = 'user' ORDER BY id DESC LIMIT 1")
            .map_err(|e| format!("prepare last user msg time: {e}"))?;
        let mut rows = stmt
            .query_map(params![session_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query last user msg time: {e}"))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| format!("row: {e}"))?)),
            None => Ok(None),
        }
    }

    pub fn session_title(&self, id: &str) -> Result<Option<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT title FROM sessions WHERE id = ?1")
            .map_err(|e| format!("prepare session title: {e}"))?;
        let mut rows = stmt
            .query_map(params![id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query session title: {e}"))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| format!("row: {e}"))?)),
            None => Ok(None),
        }
    }

    /// Role of one message row belonging to `session_id` (None when absent).
    pub fn message_role(&self, session_id: &str, db_id: i64) -> Result<Option<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT role FROM messages WHERE session_id = ?1 AND id = ?2")
            .map_err(|e| format!("prepare message role: {e}"))?;
        let mut rows = stmt
            .query_map(params![session_id, db_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query message role: {e}"))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| format!("row: {e}"))?)),
            None => Ok(None),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_list_search_pin_rename_delete_and_auto_title() {
        let db = Database::open_in_memory().expect("in-memory db");
        let s1 = db.create_session("Percakapan").unwrap();
        let id1 = db.insert_message(&s1, "user", "Halo, apa kabar?").unwrap();
        let _ = db.insert_message(&s1, "assistant", "Baik!").unwrap();
        let s2 = db.create_session("Percakapan baru").unwrap();
        let _ = db.insert_message(&s2, "user", "Resep nasi goreng").unwrap();

        // Auto-title from first user message; a specific title is left alone.
        assert_eq!(
            db.maybe_auto_title(&s1, "Halo, apa kabar?")
                .unwrap()
                .as_deref(),
            Some("Halo, apa kabar?")
        );
        assert!(db.maybe_auto_title(&s1, "lain").unwrap().is_none());

        // Newest activity first; the newly-inserted s2 has the latest message.
        let list = db.list_sessions().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, s2);
        assert_eq!(list[0].message_count, 1);
        assert_eq!(list[1].id, s1);
        assert_eq!(list[1].message_count, 2);

        // Search covers message content and title; LIKE wildcards are escaped.
        let hits = db.search_sessions("nasi").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, s2);
        let hits = db.search_sessions("kabar").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, s1);
        assert!(db.search_sessions("%").unwrap().is_empty());
        assert!(db.search_sessions("_").unwrap().is_empty());

        // Pin sorts the session to the top regardless of activity.
        db.set_session_pinned(&s1, true).unwrap();
        let list = db.list_sessions().unwrap();
        assert_eq!(list[0].id, s1);
        assert!(list[0].pinned);

        // Rename + session lookup.
        db.rename_session(&s2, "Masak").unwrap();
        assert_eq!(db.session_title(&s2).unwrap().as_deref(), Some("Masak"));
        assert!(db.rename_session(&s2, "  ").is_err());

        // Last user message + role lookup + truncate.
        let (uid, text) = db.last_user_message(&s2).unwrap().unwrap();
        assert_eq!(text, "Resep nasi goreng");
        assert!(
            db.last_user_message_time(&s2).unwrap().is_some(),
            "timestamp prompt user terakhir harus tersedia"
        );
        assert_eq!(db.message_role(&s2, uid).unwrap().as_deref(), Some("user"));
        db.truncate_messages_from(&s2, uid).unwrap();
        assert!(db.last_user_message(&s2).unwrap().is_none());

        // session_messages keeps DB row ids (used by chat edit/regenerate).
        let msgs = db.session_messages(&s1).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].0, id1);
        assert_eq!(msgs[0].1, "user");

        // Delete removes the session and its messages.
        db.delete_session(&s1).unwrap();
        assert!(db.session_title(&s1).unwrap().is_none());
        assert!(db.session_messages(&s1).unwrap().is_empty());
        assert_eq!(db.list_sessions().unwrap().len(), 1);
        assert_eq!(db.list_sessions().unwrap()[0].id, s2);
    }
}
