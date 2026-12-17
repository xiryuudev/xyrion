//! Job tools (`buat_job`, `daftar_job`, `hapus_job`) plus the background job
//! runner (reminders -> Inbox; routines -> silent LLM -> Inbox).

use super::ToolOutcome;
use crate::backend::{truncate_chars, truncate_exact, TurnError, TurnMode, Worker};
use crate::config::Config;
use crate::state::{ActivityKind, JobInfo};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, TimeZone,
    Timelike,
};
use serde_json::Value;

/// Current local time formatted the way the DB stores `next_run`.
pub(crate) fn format_local(dt: &DateTime<Local>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

pub(crate) fn now_local_string() -> String {
    format_local(&Local::now())
}

/// Parse an `at` value: RFC3339 (preferred), `YYYY-MM-DD HH:MM[:SS]`, or a date.
pub(crate) fn parse_at(raw: &str) -> Result<DateTime<Local>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("at kosong".into());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Local));
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%z") {
        return Ok(dt.with_timezone(&Local));
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%z") {
        return Ok(dt.with_timezone(&Local));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(local_from_naive(naive));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(9, 0, 0) {
            return Ok(local_from_naive(naive));
        }
    }
    Err(format!(
        "format 'at' tidak dikenali: '{}'. Gunakan RFC3339 (mis. 2026-12-17T15:30:00+07:00) atau 'YYYY-MM-DD HH:MM:SS'.",
        truncate_exact(s, 60)
    ))
}

fn local_from_naive(naive: NaiveDateTime) -> DateTime<Local> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(a, _) => a,
        chrono::LocalResult::None => {
            // DST gap: shift forward an hour and retry, else use UTC+offset as-is.
            let shifted = naive + ChronoDuration::hours(1);
            Local
                .from_local_datetime(&shifted)
                .single()
                .unwrap_or_else(|| Local.from_utc_datetime(&naive))
        }
    }
}

/// Next occurrence of a recurring job: old next_run + k*interval, first > now.
pub(crate) fn next_occurrence(old_next: &str, interval_s: i64, now: DateTime<Local>) -> String {
    if interval_s <= 0 {
        return format_local(&now);
    }
    let base = parse_at(old_next).unwrap_or(now);
    let mut t = base;
    let mut guard = 0;
    while t <= now && guard < 200_000 {
        t += ChronoDuration::seconds(interval_s);
        guard += 1;
    }
    if t <= now {
        t = now + ChronoDuration::seconds(interval_s);
    }
    format_local(&t)
}

fn value_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

impl Worker {
    pub(crate) fn tool_buat_job(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if prompt.is_empty() {
            return ToolOutcome::err(kind_out, "Argumen 'prompt' wajib diisi.");
        }
        let prompt = truncate_exact(&prompt, 2000);
        let raw_kind = args
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let kind = match raw_kind.as_str() {
            "reminder" | "pengingat" | "timer" | "alarm" => "reminder",
            "routine" | "rutinitas" | "recurring" | "repeating" => "routine",
            "" => {
                return ToolOutcome::err(
                    kind_out,
                    "Argumen 'kind' wajib diisi: 'reminder' (pesan pengingat) atau 'routine' (instruksi untuk dijalankan LLM).",
                );
            }
            other => {
                return ToolOutcome::err(
                    kind_out,
                    format!(
                        "kind '{}' tidak dikenal. Pilih 'reminder' atau 'routine'.",
                        other
                    ),
                );
            }
        };
        let at_raw = args
            .get("at")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string());
        let every_secs = value_i64(args.get("every_secs"));
        if let Some(secs) = every_secs {
            if secs <= 0 {
                return ToolOutcome::err(kind_out, "every_secs harus bilangan bulat > 0 (detik).");
            }
            if secs > 31_536_000 {
                return ToolOutcome::err(
                    kind_out,
                    "every_secs terlalu besar (maks 31.536.000 detik = 1 tahun).",
                );
            }
        }
        let now = Local::now();
        let explicit_at = match &at_raw {
            Some(s) if !s.is_empty() => match parse_at(s) {
                Ok(dt) => Some(dt),
                Err(e) => return ToolOutcome::err(kind_out, e),
            },
            _ => None,
        };
        let target = match explicit_at {
            Some(dt) => dt,
            None => match every_secs {
                Some(secs) => now + ChronoDuration::seconds(secs),
                None => {
                    return ToolOutcome::err(
                        kind_out,
                        "Sertakan 'at' (RFC3339) dan/atau 'every_secs'. Contoh: at='2026-12-17T15:30:00+07:00' atau every_secs=3600.",
                    );
                }
            },
        };
        let clamped = target <= now;
        let next_dt = if clamped {
            now + ChronoDuration::seconds(1)
        } else {
            target
        };
        let next_run = format_local(&next_dt);
        let detail = format!(
            "kind: {}\nprompt: {}\nnext_run: {} (waktu lokal)\nevery_secs: {}",
            kind,
            prompt,
            next_run,
            every_secs
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".into())
        );
        if let Err(e) = self.require_permission(cfg, "jobs", "Buat job latar", &detail) {
            return ToolOutcome::err(kind_out, e);
        }
        match self.db.add_job(&prompt, kind, &next_run, every_secs) {
            Ok(id) => {
                self.refresh_jobs();
                {
                    let d = detail.clone();
                    let title = format!("Job dibuat: {}", truncate_exact(&prompt, 60));
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Job,
                            "Job dibuat",
                            title.clone(),
                            Some(d),
                            true,
                        );
                        s.toast(
                            format!("Job #{} ({}) dijadwalkan {}", id, kind, next_run),
                            false,
                        );
                    });
                }
                let mut out = format!(
                    "Job #{} dibuat.\nkind: {}\nprompt: {}\nnext_run: {} (waktu lokal {})\nevery_secs: {}\n",
                    id,
                    kind,
                    prompt,
                    next_run,
                    Local::now().format("%Z"),
                    every_secs.map(|s| s.to_string()).unwrap_or_else(|| "-".into())
                );
                if clamped {
                    out.push_str("Catatan: waktu 'at' sudah lewat, jadi dijadwalkan segera.\n");
                }
                if kind == "reminder" {
                    out.push_str(
                        "Saat jatuh tempo, pesan pengingat masuk ke Inbox (tanpa suara).\n",
                    );
                } else {
                    out.push_str("Saat jatuh tempo, LLM menjalankan prompt ini secara senyap dan hasilnya masuk ke Inbox (tanpa suara).\n");
                }
                ToolOutcome::ok(
                    kind_out,
                    out,
                    format!("job #{} ({}) next {}", id, kind, next_run),
                )
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal membuat job: {e}")),
        }
    }

    pub(crate) fn tool_daftar_job(&mut self, cfg: &Config, _args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        if let Err(e) =
            self.require_permission(cfg, "jobs", "Daftar job", "Melihat job latar terjadwal.")
        {
            return ToolOutcome::err(kind_out, e);
        }
        match self.db.list_jobs() {
            Ok(jobs) => {
                if jobs.is_empty() {
                    return ToolOutcome::ok(kind_out, "(tidak ada job terjadwal)", "0 job");
                }
                let now = Local::now();
                let mut out = format!("Job terjadwal ({}):\n", jobs.len());
                for j in &jobs {
                    let overdue = j.next_run.as_str() <= format_local(&now).as_str();
                    out.push_str(&format!(
                        "#{} [{}] next_run={}{} every_secs={} prompt=\"{}\"\n",
                        j.id,
                        j.kind,
                        j.next_run,
                        if overdue { " (jatuh tempo)" } else { "" },
                        j.interval_s
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "-".into()),
                        truncate_exact(j.prompt.trim(), 140)
                    ));
                }
                let n = jobs.len();
                ToolOutcome::ok(kind_out, out.trim_end().to_string(), format!("{n} job"))
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal membaca daftar job: {e}")),
        }
    }

    pub(crate) fn tool_hapus_job(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        let Some(id) = value_i64(args.get("id")) else {
            return ToolOutcome::err(kind_out, "Argumen 'id' (angka) wajib diisi.");
        };
        if let Err(e) = self.require_permission(cfg, "jobs", "Hapus job", &format!("Job #{id}")) {
            return ToolOutcome::err(kind_out, e);
        }
        let jobs = self.db.list_jobs().unwrap_or_default();
        let Some(job) = jobs.iter().find(|j| j.id == id) else {
            return ToolOutcome::err(kind_out, format!("Job #{} tidak ditemukan.", id));
        };
        let desc = format!("{} · {}", job.kind, truncate_exact(job.prompt.trim(), 80));
        match self.db.delete_job(id) {
            Ok(()) => {
                self.refresh_jobs();
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Job,
                        "Job dihapus",
                        format!("#{} {}", id, desc),
                        None,
                        true,
                    );
                    s.toast(format!("Job #{} dihapus", id), false);
                });
                ToolOutcome::ok(
                    kind_out,
                    format!("Job #{} dihapus.", id),
                    format!("hapus job #{}", id),
                )
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal menghapus job: {e}")),
        }
    }

    /// Fire a job now (used both by polling and `BackendMsg::RunJob`).
    pub(crate) fn fire_job(&mut self, job: &JobInfo) {
        let now = Local::now();
        let prompt = job.prompt.trim().to_string();
        let short = truncate_exact(&prompt, 60);
        if job.kind == "reminder" {
            let title = if short.is_empty() {
                "Pengingat".to_string()
            } else {
                format!("Pengingat: {short}")
            };
            let body = if prompt.is_empty() {
                "(pengingat tanpa teks)".to_string()
            } else {
                prompt.clone()
            };
            match self.db.add_inbox(&title, &body) {
                Ok(_) => {
                    {
                        let b = body.clone();
                        let t = title.clone();
                        crate::state::with_shared(&self.shared, |s| {
                            s.add_activity(
                                ActivityKind::Job,
                                "Pengingat masuk Inbox",
                                t.clone(),
                                Some(b.clone()),
                                true,
                            );
                            s.toast(format!("Pengingat: {}", truncate_exact(&b, 70)), false);
                        });
                    }
                    eprintln!("xyrion job: pengingat #{} masuk Inbox: {}", job.id, short);
                }
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Error,
                            "Gagal menulis Inbox",
                            format!("Pengingat job #{}: {e}", job.id),
                            Some(e.clone()),
                            false,
                        );
                        s.toast(format!("Gagal menulis pengingat ke Inbox: {e}"), true);
                    });
                }
            }
        } else {
            // Routine: run the LLM silently (no TTS, no chat, no state change).
            self.background = true;
            let result = self.run_turn(&prompt, TurnMode::Background);
            self.background = false;
            let title = if short.is_empty() {
                "Rutinitas".to_string()
            } else {
                format!("Rutinitas: {short}")
            };
            match result {
                Ok(outcome) => {
                    let text = if outcome.text.trim().is_empty() {
                        "(tidak ada jawaban)".to_string()
                    } else {
                        outcome.text.trim().to_string()
                    };
                    match self.db.add_inbox(&title, &text) {
                        Ok(_) => {
                            {
                                let t = title.clone();
                                let body = text.clone();
                                let steps = if outcome.steps.is_empty() {
                                    "-".to_string()
                                } else {
                                    outcome.steps.join(" → ")
                                };
                                let detail = format!(
                                    "Prompt: {}\nLangkah: {}\n\nHasil:\n{}",
                                    prompt, steps, body
                                );
                                crate::state::with_shared(&self.shared, |s| {
                                    s.add_activity(
                                        ActivityKind::Job,
                                        "Job latar selesai",
                                        t.clone(),
                                        Some(detail),
                                        true,
                                    );
                                    s.toast(
                                        format!("Job latar selesai: {}", truncate_exact(&t, 70)),
                                        false,
                                    );
                                });
                            }
                            eprintln!("xyrion job: rutinitas #{} selesai -> Inbox", job.id);
                        }
                        Err(e) => {
                            crate::state::with_shared(&self.shared, |s| {
                                s.add_activity(
                                    ActivityKind::Error,
                                    "Gagal menulis Inbox",
                                    format!("Rutinitas job #{}: {e}", job.id),
                                    Some(e.clone()),
                                    false,
                                );
                                s.toast(format!("Gagal menulis hasil job ke Inbox: {e}"), true);
                            });
                        }
                    }
                }
                Err(TurnError::Cancelled { steps }) => {
                    let detail = format!(
                        "Prompt: {}\nLangkah: {}\nDibatalkan.",
                        prompt,
                        steps.join(" → ")
                    );
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Job,
                            "Job latar dibatalkan",
                            title,
                            Some(detail),
                            false,
                        );
                    });
                }
                Err(TurnError::Failed { message, steps }) => {
                    let mut body = message.clone();
                    if !steps.is_empty() {
                        body.push_str(&format!("\nLangkah: {}", steps.join(" → ")));
                    }
                    let fail_title = format!("Job gagal: {}", truncate_exact(&short, 60));
                    let _ = self.db.add_inbox(&fail_title, &body);
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Error,
                            "Job latar gagal",
                            fail_title.clone(),
                            Some(body.clone()),
                            false,
                        );
                        s.toast(
                            format!("Job latar gagal: {}", truncate_exact(&message, 100)),
                            true,
                        );
                    });
                }
            }
        }
        // Reschedule (recurring) or delete (one-shot).
        match job.interval_s {
            Some(secs) if secs > 0 => {
                let next = next_occurrence(&job.next_run, secs, now);
                if let Err(e) = self.db.update_job_next(job.id, &next) {
                    eprintln!("xyrion job: gagal menjadwalkan ulang #{}: {e}", job.id);
                }
            }
            _ => {
                if let Err(e) = self.db.delete_job(job.id) {
                    eprintln!(
                        "xyrion job: gagal menghapus job sekali-jalan #{}: {e}",
                        job.id
                    );
                }
            }
        }
        self.refresh_inbox();
        self.refresh_jobs();
    }

    /// Fire all due jobs (called from the worker loop, also while idle).
    pub(crate) fn poll_jobs(&mut self) {
        if self.background || self.shutdown {
            return;
        }
        let cfg = self.config();
        if !cfg.jobs.enabled {
            return;
        }
        let now = now_local_string();
        let due = match self.db.due_jobs(&now) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("xyrion job: gagal memeriksa job jatuh tempo: {e}");
                return;
            }
        };
        for job in due {
            if self.shutdown {
                break;
            }
            // Re-check: due_jobs was computed before earlier jobs ran; skip jobs
            // that were already deleted by an earlier iteration.
            let still_there = self
                .db
                .list_jobs()
                .map(|list| list.iter().any(|j| j.id == job.id))
                .unwrap_or(false);
            if !still_there {
                continue;
            }
            self.fire_job(&job);
        }
    }

    /// `BackendMsg::RunJob`: fire a specific job immediately.
    pub(crate) fn handle_run_job(&mut self, id: i64) {
        let jobs = match self.db.list_jobs() {
            Ok(j) => j,
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membaca job: {e}"), true);
                });
                return;
            }
        };
        let Some(job) = jobs.into_iter().find(|j| j.id == id) else {
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Error,
                    "Job tidak ditemukan",
                    format!("Job #{} tidak ada", id),
                    None,
                    false,
                );
                s.toast(format!("Job #{} tidak ditemukan", id), true);
            });
            return;
        };
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Job,
                "Menjalankan job manual",
                format!(
                    "#{} [{}{}] {}",
                    id,
                    job.kind,
                    if job.interval_s.is_some() {
                        ", berulang"
                    } else {
                        ""
                    },
                    truncate_exact(&job.prompt, 80)
                ),
                Some(format!("prompt: {}", job.prompt)),
                true,
            );
        });
        self.fire_job(&job);
    }
}

/// Human-readable local timestamp with weekday for prompts/inbox (unused helper
/// kept for diagnostics).
#[allow(dead_code)]
pub(crate) fn local_stamp() -> String {
    let now = Local::now();
    format!(
        "{}, {:02}:{:02} {}",
        now.format("%Y-%m-%d"),
        now.hour(),
        now.minute(),
        now.format("%Z")
    )
}

/// Weekday index helper retained for potential scheduling display.
#[allow(dead_code)]
pub(crate) fn weekday_name(dt: &DateTime<Local>) -> &'static str {
    [
        "Minggu", "Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu",
    ][dt.weekday().num_days_from_sunday() as usize]
}

#[allow(dead_code)]
fn _unused_truncate(s: &str) -> String {
    truncate_chars(s, 80)
}
