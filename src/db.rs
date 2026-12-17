use crate::state::{InboxItem, JobInfo, MemoryFact, NoteInfo, UsageStats};
use rusqlite::{params, Connection};
use std::path::Path;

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
            .map_err(|e| format!("migrate db: {e}"))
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

    pub fn list_jobs(&self) -> Result<Vec<JobInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, prompt, kind, next_run, interval_s, enabled FROM jobs ORDER BY next_run",
            )
            .map_err(|e| format!("prepare jobs: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(JobInfo {
                    id: row.get(0)?,
                    prompt: row.get(1)?,
                    kind: row.get(2)?,
                    next_run: row.get(3)?,
                    interval_s: row.get(4)?,
                    enabled: row.get::<_, i64>(5)? != 0,
                })
            })
            .map_err(|e| format!("query jobs: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| format!("row: {e}"))?);
        }
        Ok(out)
    }

    pub fn add_job(
        &self,
        prompt: &str,
        kind: &str,
        next_run: &str,
        interval_s: Option<i64>,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO jobs (prompt, kind, next_run, interval_s, enabled, created_at) VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![prompt, kind, next_run, interval_s, Self::now()],
            )
            .map_err(|e| format!("add job: {e}"))?;
        Ok(self.conn.last_insert_rowid())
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

    pub fn delete_job_occurrence(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM jobs WHERE id = ?1", params![id])
            .map_err(|e| format!("delete job: {e}"))?;
        Ok(())
    }

    /// Jobs whose next_run is due at or before `now` (format "%Y-%m-%d %H:%M:%S").
    pub fn due_jobs(&self, now: &str) -> Result<Vec<JobInfo>, String> {
        let all = self.list_jobs()?;
        Ok(all
            .into_iter()
            .filter(|j| j.enabled && j.next_run.as_str() <= now)
            .collect())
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
