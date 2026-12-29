//! Scheduled job tools (`buat_job`, `ubah_job`, `daftar_job`, `hapus_job`,
//! `jalankan_job`) plus the job runner: modes `inbox` / `notify` / `chat` /
//! `ask` / `routine`, full recurrence (once, interval, daily, weekly, monthly,
//! weekdays, cron), per-job alert overrides, catch-up at startup, ask timeout
//! and execution history.

use std::process::{Command, Stdio};

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use serde_json::Value;

use super::ToolOutcome;
use crate::backend::{truncate_chars, truncate_exact, TurnError, TurnMode, TurnOutcome, Worker};
use crate::config::Config;
use crate::db::{JobInput, JobRunRecord};
use crate::schedule::{self, ScheduleKind, ScheduleSpec};
use crate::state::{
    ActivityKind, AssistantState, BackendMsg, ChatRole, JobDraft, JobInfo, JobSaveResult,
};

// ───────────────────────────── small helpers ────────────────────────────────

#[allow(dead_code)]
pub(crate) fn format_local(dt: &DateTime<Local>) -> String {
    schedule::format_local(dt)
}

pub(crate) fn now_local_string() -> String {
    schedule::format_local(&Local::now())
}

#[allow(dead_code)]
pub(crate) fn parse_at(raw: &str) -> Result<DateTime<Local>, String> {
    schedule::parse_datetime(raw)
}

fn local_from_naive(naive: chrono::NaiveDateTime) -> DateTime<Local> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(a, _) => a,
        chrono::LocalResult::None => {
            let shifted = naive + chrono::Duration::hours(1);
            Local
                .from_local_datetime(&shifted)
                .single()
                .unwrap_or_else(|| Local.from_utc_datetime(&naive))
        }
    }
}

fn value_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// `None`/`"default"` = inherit the global Jobs setting.
fn parse_opt_bool(v: Option<&Value>) -> Result<Option<bool>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::Number(n)) => Ok(Some(n.as_i64().unwrap_or(0) != 0)),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "inherit" | "ikuti" | "setting" => Ok(None),
            "true" | "1" | "on" | "ya" | "yes" => Ok(Some(true)),
            "false" | "0" | "off" | "tidak" | "no" => Ok(Some(false)),
            other => Err(format!(
                "nilai '{other}' tidak valid; gunakan true/false atau 'default'."
            )),
        },
        _ => Err("nilai harus boolean atau 'default'.".into()),
    }
}

fn flag_patch(args: &Value, key: &str, existing: Option<bool>) -> Result<Option<bool>, String> {
    match args.get(key) {
        None => Ok(existing),
        Some(v) => parse_opt_bool(Some(v)),
    }
}

fn normalize_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "inbox" | "silent" | "diam" | "senyap" => Some("inbox"),
        "notify" | "notification" | "reminder" | "pengingat" | "timer" | "alarm" => Some("notify"),
        "chat" | "message" | "pesan" | "proaktif" | "proactive" => Some("chat"),
        "ask" | "question" | "tanya" | "tanyakan" | "interactive" | "ask_user" => Some("ask"),
        "routine" | "rutinitas" | "recurring" | "repeating" | "task" | "tugas" => Some("routine"),
        _ => None,
    }
}

fn normalize_deliver(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "inbox" | "diam" | "silent" => Some("inbox"),
        "notify" | "notif" | "notification" => Some("notify"),
        "chat" | "pesan" | "message" => Some("chat"),
        _ => None,
    }
}

const MODE_HELP: &str = "mode harus salah satu dari: inbox, notify, chat, ask, routine (alias: reminder->notify, message->chat, question->ask).";

fn mode_from_args(args: &Value, existing: Option<&JobInfo>) -> Result<&'static str, String> {
    let raw = value_str(args.get("mode")).or_else(|| value_str(args.get("kind")));
    match raw {
        Some(r) => normalize_mode(&r).ok_or_else(|| format!("{} Diterima: '{r}'.", MODE_HELP)),
        None => match existing {
            Some(j) => Ok(normalize_mode(&j.kind).unwrap_or("notify")),
            None => Ok("notify"),
        },
    }
}

fn deliver_from_args(
    args: &Value,
    mode: &str,
    existing: Option<&JobInfo>,
) -> Result<&'static str, String> {
    if mode != "routine" {
        return Ok("inbox");
    }
    let raw = value_str(args.get("deliver"));
    match raw {
        Some(r) => normalize_deliver(&r)
            .ok_or_else(|| "deliver harus salah satu dari: inbox, notify, chat.".to_string()),
        None => Ok(existing
            .map(|j| normalize_deliver(&j.deliver).unwrap_or("inbox"))
            .unwrap_or("inbox")),
    }
}

/// Parse an `until` value: a bare date means end of that day (23:59:59 local).
fn parse_until(raw: &str) -> Result<DateTime<Local>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("until kosong".into());
    }
    if !s.contains(':') && s.len() == 10 {
        if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            if let Some(naive) = date.and_hms_opt(23, 59, 59) {
                return Ok(local_from_naive(naive));
            }
        }
    }
    schedule::parse_datetime(s)
}

/// Rebuild the schedule definition from a stored job row.
pub(crate) fn spec_from_job(job: &JobInfo) -> ScheduleSpec {
    let kind = ScheduleKind::parse(&job.schedule_kind).unwrap_or_else(|| {
        if job.interval_s.unwrap_or(0) > 0 {
            ScheduleKind::Interval
        } else {
            ScheduleKind::Once
        }
    });
    let at = if kind == ScheduleKind::Once {
        schedule::parse_local(&job.next_run).ok()
    } else {
        None
    };
    let until = job
        .until
        .as_deref()
        .and_then(|s| schedule::parse_local(s).or_else(|_| parse_until(s)).ok());
    let time = job.at_time.clone().or_else(|| {
        // Defensive fallback for legacy rows: no time stored but daily/etc.
        None
    });
    ScheduleSpec {
        kind,
        at,
        interval_s: job.interval_s,
        time,
        weekdays: job.weekdays.clone(),
        month_day: job.month_day,
        cron: job.cron.clone(),
        until,
        remaining: job.remaining,
    }
}

pub(crate) fn describe_job(job: &JobInfo) -> String {
    let spec = spec_from_job(job);
    let desc = schedule::describe(&spec);
    if desc.trim().is_empty() {
        job.schedule_kind.clone()
    } else {
        desc
    }
}

/// Are two schedules equivalent? Used to preserve the existing `next_run`
/// (phase/seconds) when the user only edits prompt/flags in the Jobs form.
fn spec_equivalent(a: &ScheduleSpec, b: &ScheduleSpec) -> bool {
    if a.kind != b.kind {
        return false;
    }
    match a.kind {
        ScheduleKind::Once => {
            let am =
                a.at.map(|dt| schedule::format_local(&dt))
                    .map(|s| s.chars().take(16).collect::<String>());
            let bm =
                b.at.map(|dt| schedule::format_local(&dt))
                    .map(|s| s.chars().take(16).collect::<String>());
            am == bm
        }
        _ => {
            a.interval_s == b.interval_s
                && a.time == b.time
                && a.weekdays == b.weekdays
                && a.month_day == b.month_day
                && a.cron.as_deref().map(str::trim) == b.cron.as_deref().map(str::trim)
                && a.until.map(|u| schedule::format_local(&u))
                    == b.until.map(|u| schedule::format_local(&u))
                && a.remaining == b.remaining
        }
    }
}

fn has_schedule_fields(args: &Value) -> bool {
    [
        "at",
        "in_secs",
        "delay_secs",
        "in_seconds",
        "every_secs",
        "interval_s",
        "every",
        "interval",
        "daily_at",
        "at_time",
        "time",
        "clock",
        "weekdays",
        "month_day",
        "day_of_month",
        "monthday",
        "cron",
        "schedule",
        "schedule_kind",
    ]
    .iter()
    .any(|k| args.get(*k).is_some())
}

fn has_limit_fields(args: &Value) -> bool {
    ["until", "end", "sampai", "count", "max_runs", "remaining"]
        .iter()
        .any(|k| args.get(*k).is_some())
}

struct ScheduleParse {
    spec: ScheduleSpec,
    next_run: DateTime<Local>,
    clamped: bool,
    /// True when the parsed schedule differs from `existing` (always true for
    /// a new job).
    changed: bool,
}

fn weekdays_from_value(v: &Value) -> Result<Vec<u8>, String> {
    match v {
        Value::Array(arr) => {
            let mut parts: Vec<String> = Vec::new();
            for item in arr {
                match item {
                    Value::String(s) => parts.push(s.trim().to_string()),
                    Value::Number(n) => parts.push(n.to_string()),
                    _ => return Err("weekdays harus berisi nama hari atau angka 1..7.".into()),
                }
            }
            schedule::parse_weekdays(&parts.join(","))
        }
        Value::String(s) => schedule::parse_weekdays(s),
        Value::Number(n) => schedule::parse_weekdays(&n.to_string()),
        _ => Err("weekdays harus berupa array/string nama hari atau angka 1..7.".into()),
    }
}

fn is_weekdays_special(v: &Value) -> bool {
    match v {
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "weekdays" | "weekday" | "hari_kerja" | "hari kerja" | "workdays" | "workdays_only"
        ),
        _ => false,
    }
}

/// Parse every schedule field from tool args. `existing` is `Some` for
/// `ubah_job`; `clamp_once` clamps a past `at` to now+1s on creation.
fn parse_schedule_args(
    args: &Value,
    existing: Option<&JobInfo>,
    now: DateTime<Local>,
    clamp_once: bool,
) -> Result<ScheduleParse, String> {
    let at_s = value_str(args.get("at"));
    let in_secs = value_i64(
        args.get("in_secs")
            .or_else(|| args.get("delay_secs"))
            .or_else(|| args.get("in_seconds")),
    )
    .filter(|n| *n > 0);
    let every_secs = value_i64(args.get("every_secs").or_else(|| args.get("interval_s")));
    let every_s = value_str(args.get("every").or_else(|| args.get("interval")));
    let time_s = value_str(
        args.get("daily_at")
            .or_else(|| args.get("at_time"))
            .or_else(|| args.get("time"))
            .or_else(|| args.get("clock")),
    );
    let weekdays_v = args.get("weekdays");
    let month_day = value_i64(
        args.get("month_day")
            .or_else(|| args.get("day_of_month"))
            .or_else(|| args.get("monthday")),
    );
    let cron_s = value_str(args.get("cron"));
    let until_s = value_str(
        args.get("until")
            .or_else(|| args.get("end"))
            .or_else(|| args.get("sampai")),
    );
    let count_v = args
        .get("count")
        .or_else(|| args.get("max_runs"))
        .or_else(|| args.get("remaining"));
    let explicit_kind = value_str(args.get("schedule").or_else(|| args.get("schedule_kind")))
        .map(|s| {
            ScheduleKind::parse(&s).ok_or_else(|| {
                format!(
                    "schedule '{}' tidak dikenal. Pilih: once, interval, daily, weekly, monthly, weekdays, cron.",
                    s
                )
            })
        })
        .transpose()?;
    let special_weekdays = weekdays_v.map(is_weekdays_special).unwrap_or(false);

    // Infer the family when `schedule` isn't explicit.
    let kind = if let Some(k) = explicit_kind {
        k
    } else {
        let mut found: Vec<ScheduleKind> = Vec::new();
        if cron_s.is_some() {
            found.push(ScheduleKind::Cron);
        }
        if month_day.is_some() {
            found.push(ScheduleKind::Monthly);
        }
        if weekdays_v.is_some() {
            found.push(if special_weekdays {
                ScheduleKind::Weekdays
            } else {
                ScheduleKind::Weekly
            });
        }
        if time_s.is_some() && month_day.is_none() && weekdays_v.is_none() {
            found.push(ScheduleKind::Daily);
        }
        if every_secs.is_some() || every_s.is_some() {
            found.push(ScheduleKind::Interval);
        }
        if at_s.is_some() || in_secs.is_some() {
            found.push(ScheduleKind::Once);
        }
        found.dedup();
        if found.is_empty() {
            return Err(
                "Sertakan jadwal: 'at'/'in_secs' (sekali), 'every_secs'/'every' (interval), 'daily_at' (harian), 'weekdays' (mingguan), 'month_day' (bulanan), atau 'cron'."
                    .into(),
            );
        }
        if found.len() > 1 {
            return Err(format!(
                "Jadwal ambigu: beberapa jenis terdeteksi ({}). Gunakan hanya satu jenis jadwal (atau tambahkan 'schedule' eksplisit).",
                found
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        found[0]
    };

    let mut spec = ScheduleSpec {
        kind,
        ..Default::default()
    };
    let mut clamped = false;
    match kind {
        ScheduleKind::Once => {
            let target = if let Some(secs) = in_secs {
                now + chrono::Duration::seconds(secs)
            } else if let Some(a) = &at_s {
                schedule::parse_datetime(a)?
            } else {
                return Err(
                    "Jadwal sekali jalan butuh 'at' (RFC3339 / 'YYYY-MM-DD HH:MM') atau 'in_secs'."
                        .into(),
                );
            };
            let target = if target <= now {
                if clamp_once {
                    clamped = true;
                    now + chrono::Duration::seconds(1)
                } else {
                    return Err(format!(
                        "Waktu 'at' ({}) sudah lewat; pilih waktu yang akan datang.",
                        schedule::format_local(&target)
                    ));
                }
            } else {
                target
            };
            spec.at = Some(target);
        }
        ScheduleKind::Interval => {
            let secs = if let Some(n) = every_secs {
                n
            } else if let Some(s) = &every_s {
                schedule::parse_interval(s)?
            } else {
                return Err(
                    "Jadwal interval butuh 'every_secs' (>0) atau 'every' (mis. '10m', '2h')."
                        .into(),
                );
            };
            spec.interval_s = Some(secs);
        }
        ScheduleKind::Daily => {
            let (h, m) = schedule::parse_time(
                time_s
                    .as_deref()
                    .ok_or("Jadwal harian butuh 'daily_at' / 'time' dengan format 'HH:MM'.")?,
            )?;
            spec.time = Some(format!("{h:02}:{m:02}"));
        }
        ScheduleKind::Weekdays => {
            let (h, m) =
                schedule::parse_time(time_s.as_deref().ok_or(
                    "Jadwal hari kerja butuh 'daily_at' / 'time' dengan format 'HH:MM'.",
                )?)?;
            spec.time = Some(format!("{h:02}:{m:02}"));
        }
        ScheduleKind::Weekly => {
            let (h, m) = schedule::parse_time(
                time_s
                    .as_deref()
                    .ok_or("Jadwal mingguan butuh 'daily_at' / 'time' dengan format 'HH:MM'.")?,
            )?;
            spec.time = Some(format!("{h:02}:{m:02}"));
            let wv = weekdays_v.ok_or(
                "Jadwal mingguan butuh 'weekdays' (mis. 'mon,wed,fri' atau 'senin,rabu').",
            )?;
            let days = weekdays_from_value(wv)?;
            if days.is_empty() {
                return Err("Pilih minimal satu hari untuk jadwal mingguan.".into());
            }
            spec.weekdays = days;
        }
        ScheduleKind::Monthly => {
            let (h, m) = schedule::parse_time(
                time_s
                    .as_deref()
                    .ok_or("Jadwal bulanan butuh 'daily_at' / 'time' dengan format 'HH:MM'.")?,
            )?;
            spec.time = Some(format!("{h:02}:{m:02}"));
            let d = month_day.ok_or("Jadwal bulanan butuh 'month_day' (1..31).")?;
            if !(1..=31).contains(&d) {
                return Err("month_day harus 1..31.".into());
            }
            spec.month_day = Some(d as u8);
        }
        ScheduleKind::Cron => {
            let c = cron_s.ok_or("Jadwal cron butuh 'cron' 5 field (mis. '0 7 * * 1-5').")?;
            schedule::validate_cron(&c)?;
            spec.cron = Some(c.trim().to_string());
        }
    }

    if let Some(u) = &until_s {
        let until = parse_until(u)?;
        if until <= now {
            return Err(format!(
                "Batas 'until' ({}) sudah lewat; gunakan waktu mendatang atau kosongkan.",
                schedule::format_local(&until)
            ));
        }
        if kind != ScheduleKind::Once {
            spec.until = Some(until);
        }
    }
    if kind != ScheduleKind::Once {
        if let Some(c) = count_v {
            let n = value_i64(Some(c)).unwrap_or(0);
            if n < 0 {
                return Err("count tidak boleh negatif.".into());
            }
            if n > 100_000 {
                return Err("count terlalu besar (maks 100000).".into());
            }
            spec.remaining = if n > 0 { Some(n as u32) } else { None };
        }
    }

    schedule::validate(&spec, now)?;
    let computed = schedule::initial_next_run(&spec, now)?
        .ok_or_else(|| {
            "Jadwal tidak punya kejadian berikutnya (cron tidak pernah cocok atau batas until sudah lewat)."
                .to_string()
        })?;

    let mut changed = true;
    let mut next_run = computed;
    if let Some(old) = existing {
        let old_spec = spec_from_job(old);
        if spec_equivalent(&spec, &old_spec) {
            changed = false;
            // Preserve the existing next_run (phase/seconds) when the schedule
            // itself did not change.
            if let Ok(existing_next) = schedule::parse_local(&old.next_run) {
                next_run = existing_next;
                if spec.kind == ScheduleKind::Once {
                    spec.at = Some(existing_next);
                }
            }
        }
    }
    Ok(ScheduleParse {
        spec,
        next_run,
        clamped,
        changed,
    })
}

fn build_job_input(
    prompt: &str,
    mode: &str,
    deliver: &str,
    spec: &ScheduleSpec,
    next_run: DateTime<Local>,
    notify: Option<bool>,
    sound: Option<bool>,
    speak: Option<bool>,
    open_window: Option<bool>,
    enabled: bool,
) -> JobInput {
    let deliver = if mode == "routine" { deliver } else { "inbox" };
    JobInput {
        prompt: prompt.to_string(),
        kind: mode.to_string(),
        deliver: deliver.to_string(),
        schedule_kind: spec.kind.as_str().to_string(),
        next_run: schedule::format_local(&next_run),
        interval_s: if spec.kind == ScheduleKind::Interval {
            spec.interval_s
        } else {
            None
        },
        at_time: if matches!(
            spec.kind,
            ScheduleKind::Daily
                | ScheduleKind::Weekly
                | ScheduleKind::Monthly
                | ScheduleKind::Weekdays
        ) {
            spec.time.clone()
        } else {
            None
        },
        weekdays: if spec.kind == ScheduleKind::Weekly {
            spec.weekdays.clone()
        } else {
            Vec::new()
        },
        month_day: if spec.kind == ScheduleKind::Monthly {
            spec.month_day
        } else {
            None
        },
        cron: if spec.kind == ScheduleKind::Cron {
            spec.cron.clone()
        } else {
            None
        },
        until: if spec.kind == ScheduleKind::Once {
            None
        } else {
            spec.until.map(|u| schedule::format_local(&u))
        },
        remaining: if spec.kind == ScheduleKind::Once {
            None
        } else {
            spec.remaining
        },
        notify,
        sound,
        speak,
        open_window,
        enabled,
    }
}

/// Effective per-alert flags (per-job override, else global setting).
#[derive(Clone, Copy, Debug)]
struct AlertFlags {
    notify: bool,
    sound: bool,
    speak: bool,
    open_window: bool,
}

impl AlertFlags {
    fn effective(job: &JobInfo, cfg: &Config) -> Self {
        Self {
            notify: job.notify.unwrap_or(cfg.jobs.notify_desktop),
            sound: job.sound.unwrap_or(cfg.jobs.sound),
            speak: job.speak.unwrap_or(cfg.jobs.speak),
            open_window: job.open_window.unwrap_or(cfg.jobs.open_window),
        }
    }
}

fn yesno(b: bool) -> &'static str {
    if b {
        "ya"
    } else {
        "tidak"
    }
}

fn behavior_note(mode: &str, deliver: &str, flags: AlertFlags, cfg: &Config) -> String {
    let timeout_txt = match cfg.jobs.ask_timeout() {
        Some(d) => format!("{} detik", d.as_secs()),
        None => "tanpa batas waktu".into(),
    };
    match mode {
        "inbox" => "Saat jatuh tempo: pesan masuk Inbox secara senyap (tanpa notif/bunyi/TTS/jendela).".into(),
        "notify" => format!(
            "Saat jatuh tempo: masuk Inbox + notifikasi desktop ({}), bunyi ({}), dibacakan TTS ({}); {} jendela chat dan pengingat juga tampil di chat.",
            yesno(flags.notify),
            yesno(flags.sound),
            yesno(flags.speak),
            if flags.open_window { "membuka" } else { "tidak membuka" }
        ),
        "chat" => format!(
            "Saat jatuh tempo: LLM mengirim pesan proaktif di chat; notifikasi desktop ({}), bunyi ({}), TTS ({}), {} jendela chat.",
            yesno(flags.notify),
            yesno(flags.sound),
            yesno(flags.speak),
            if flags.open_window { "membuka" } else { "tidak membuka" }
        ),
        "ask" => format!(
            "Saat jatuh tempo: LLM bertanya ke user (tanya_user/minta_input) di chat, menunggu jawaban maks {} lalu melanjutkan percakapan/aksi; notifikasi desktop ({}), bunyi ({}), TTS ({}), jendela chat dibuka. Jika tidak dijawab, pertanyaan disimpan di chat + Inbox.",
            timeout_txt,
            yesno(flags.notify),
            yesno(flags.sound),
            yesno(flags.speak)
        ),
        "routine" => format!(
            "Saat jatuh tempo: LLM menjalankan instruksi (boleh tools); hasil dikirim ke {}; notifikasi desktop ({}), bunyi ({}), TTS ({}), {} jendela chat.",
            match deliver {
                "notify" => "Inbox + chat",
                "chat" => "chat",
                _ => "Inbox saja (senyap)",
            },
            yesno(flags.notify),
            yesno(flags.sound),
            yesno(flags.speak),
            if flags.open_window { "membuka" } else { "tidak membuka" }
        ),
        _ => String::new(),
    }
}

fn flags_desc(job: &JobInfo) -> String {
    let f = |v: Option<bool>| match v {
        Some(true) => "ya",
        Some(false) => "tidak",
        None => "default",
    };
    format!(
        "notif={} bunyi={} tts={} jendela={}",
        f(job.notify),
        f(job.sound),
        f(job.speak),
        f(job.open_window)
    )
}

fn next_run_label(job: &JobInfo) -> String {
    format!(
        "{} (waktu lokal {})",
        job.next_run,
        Local::now().format("%Z")
    )
}

impl Worker {
    // ───────────────────────────── tool: buat_job ───────────────────────────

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
        let prompt = truncate_exact(&prompt, 4000);
        let mode = match mode_from_args(args, None) {
            Ok(m) => m,
            Err(e) => return ToolOutcome::err(kind_out, e),
        };
        let deliver = match deliver_from_args(args, mode, None) {
            Ok(d) => d,
            Err(e) => return ToolOutcome::err(kind_out, e),
        };
        let now = Local::now();
        let parsed = match parse_schedule_args(args, None, now, true) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(kind_out, e),
        };
        let notify = match parse_opt_bool(args.get("notify")) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("notify: {e}")),
        };
        let sound = match parse_opt_bool(args.get("sound")) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("sound: {e}")),
        };
        let speak = match parse_opt_bool(args.get("speak")) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("speak: {e}")),
        };
        let open_window = match parse_opt_bool(args.get("open_window")) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("open_window: {e}")),
        };
        let enabled = args
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let input = build_job_input(
            &prompt,
            mode,
            deliver,
            &parsed.spec,
            parsed.next_run,
            notify,
            sound,
            speak,
            open_window,
            enabled,
        );
        let effective_flags = AlertFlags {
            notify: notify.unwrap_or(cfg.jobs.notify_desktop),
            sound: sound.unwrap_or(cfg.jobs.sound),
            speak: speak.unwrap_or(cfg.jobs.speak),
            open_window: open_window.unwrap_or(cfg.jobs.open_window),
        };
        let desc = schedule::describe(&parsed.spec);
        let detail = format!(
            "mode: {mode}\ndeliver: {}\nprompt: {prompt}\njadwal: {desc}\nnext_run: {}\nnotify={:?} sound={:?} speak={:?} open_window={:?}",
            if mode == "routine" { deliver } else { "-" },
            parsed.next_run,
            notify,
            sound,
            speak,
            open_window
        );
        if let Err(e) = self.require_permission(cfg, "jobs", "Buat job terjadwal", &detail) {
            return ToolOutcome::err(kind_out, e);
        }
        match self.db.add_job(&input) {
            Ok(id) => {
                self.refresh_jobs();
                self.refresh_job_runs();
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
                            format!(
                                "Job #{} ({mode}) dijadwalkan {}",
                                id,
                                next_run_label(&JobInfo {
                                    id,
                                    prompt: prompt.clone(),
                                    kind: mode.to_string(),
                                    deliver: if mode == "routine" {
                                        deliver.to_string()
                                    } else {
                                        "inbox".into()
                                    },
                                    next_run: schedule::format_local(&parsed.next_run),
                                    interval_s: parsed.spec.interval_s,
                                    enabled,
                                    schedule_kind: parsed.spec.kind.as_str().to_string(),
                                    at_time: parsed.spec.time.clone(),
                                    weekdays: parsed.spec.weekdays.clone(),
                                    month_day: parsed.spec.month_day,
                                    cron: parsed.spec.cron.clone(),
                                    until: parsed.spec.until.map(|u| schedule::format_local(&u)),
                                    remaining: parsed.spec.remaining,
                                    notify,
                                    sound,
                                    speak,
                                    open_window,
                                    last_run_at: None,
                                    last_status: None,
                                    last_summary: None,
                                    schedule_desc: desc.clone(),
                                })
                            ),
                            false,
                        );
                    });
                }
                let mut out = format!(
                    "Job #{id} dibuat.\nmode: {mode}\nprompt: {prompt}\njadwal: {desc}\nnext_run: {}\n",
                    next_run_label(&JobInfo {
                        id,
                        prompt: prompt.clone(),
                        kind: mode.to_string(),
                        deliver: if mode == "routine" { deliver.to_string() } else { "inbox".into() },
                        next_run: schedule::format_local(&parsed.next_run),
                        interval_s: parsed.spec.interval_s,
                        enabled,
                        schedule_kind: parsed.spec.kind.as_str().to_string(),
                        at_time: parsed.spec.time.clone(),
                        weekdays: parsed.spec.weekdays.clone(),
                        month_day: parsed.spec.month_day,
                        cron: parsed.spec.cron.clone(),
                        until: parsed.spec.until.map(|u| schedule::format_local(&u)),
                        remaining: parsed.spec.remaining,
                        notify,
                        sound,
                        speak,
                        open_window,
                        last_run_at: None,
                        last_status: None,
                        last_summary: None,
                        schedule_desc: desc.clone(),
                    })
                );
                if mode == "routine" {
                    out.push_str(&format!("deliver: {deliver}\n"));
                }
                out.push_str(&format!(
                    "override: notif={} bunyi={} tts={} jendela={}\n",
                    notify.map(yesno).unwrap_or("default"),
                    sound.map(yesno).unwrap_or("default"),
                    speak.map(yesno).unwrap_or("default"),
                    open_window.map(yesno).unwrap_or("default"),
                ));
                out.push_str(&behavior_note(mode, deliver, effective_flags, cfg));
                out.push('\n');
                if parsed.clamped {
                    out.push_str("Catatan: waktu 'at' sudah lewat, jadi dijadwalkan segera (1 detik lagi).\n");
                }
                if mode == "ask" {
                    out.push_str("Penting: mode ask berjalan di depan layar; saat jatuh tempo LLM akan memanggil tanya_user/minta_input dan menunggu jawaban user.\n");
                }
                ToolOutcome::ok(
                    kind_out,
                    out,
                    format!(
                        "job #{} ({mode}) next {}",
                        id,
                        schedule::format_local(&parsed.next_run)
                    ),
                )
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal membuat job: {e}")),
        }
    }

    // ───────────────────────────── tool: ubah_job ───────────────────────────

    pub(crate) fn tool_ubah_job(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        let Some(id) = value_i64(args.get("id")) else {
            return ToolOutcome::err(
                kind_out,
                "Argumen 'id' (angka) wajib diisi. Lihat daftar_job untuk ID.",
            );
        };
        let job = match self.db.get_job(id) {
            Ok(Some(j)) => j,
            Ok(None) => return ToolOutcome::err(kind_out, format!("Job #{id} tidak ditemukan.")),
            Err(e) => return ToolOutcome::err(kind_out, format!("Gagal membaca job #{id}: {e}")),
        };
        let now = Local::now();
        let mut prompt = job.prompt.clone();
        if let Some(p) = args.get("prompt").and_then(|v| v.as_str()) {
            let p = p.trim();
            if p.is_empty() {
                return ToolOutcome::err(kind_out, "prompt baru tidak boleh kosong.");
            }
            prompt = truncate_exact(p, 4000);
        }
        let mode = match mode_from_args(args, Some(&job)) {
            Ok(m) => m,
            Err(e) => return ToolOutcome::err(kind_out, e),
        };
        let deliver = match deliver_from_args(args, mode, Some(&job)) {
            Ok(d) => d,
            Err(e) => return ToolOutcome::err(kind_out, e),
        };
        let notify = match flag_patch(args, "notify", job.notify) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("notify: {e}")),
        };
        let sound = match flag_patch(args, "sound", job.sound) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("sound: {e}")),
        };
        let speak = match flag_patch(args, "speak", job.speak) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("speak: {e}")),
        };
        let open_window = match flag_patch(args, "open_window", job.open_window) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind_out, format!("open_window: {e}")),
        };
        let pause = args.get("pause").and_then(|v| v.as_bool()).unwrap_or(false);
        let resume = args
            .get("resume")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let run_now = args
            .get("run_now")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let snooze_secs = value_i64(args.get("snooze_secs")).filter(|n| *n > 0);
        let snooze_minutes = value_i64(args.get("snooze_minutes")).filter(|n| *n > 0);
        let snooze_at = value_str(args.get("snooze_at"));
        let snooze_requested =
            snooze_secs.is_some() || snooze_minutes.is_some() || snooze_at.is_some();

        let mut spec = spec_from_job(&job);
        let mut next_run = schedule::parse_local(&job.next_run).unwrap_or(now);
        let mut schedule_touched = false;
        if has_schedule_fields(args) {
            match parse_schedule_args(args, Some(&job), now, false) {
                Ok(p) => {
                    schedule_touched = p.changed;
                    spec = p.spec;
                    next_run = p.next_run;
                }
                Err(e) => return ToolOutcome::err(kind_out, e),
            }
        } else if has_limit_fields(args) {
            if let Some(raw) = value_str(
                args.get("until")
                    .or_else(|| args.get("end"))
                    .or_else(|| args.get("sampai")),
            ) {
                match parse_until(&raw) {
                    Ok(u) => {
                        if u <= now {
                            return ToolOutcome::err(
                                kind_out,
                                "Batas 'until' sudah lewat; gunakan waktu mendatang.",
                            );
                        }
                        if spec.kind == ScheduleKind::Once {
                            return ToolOutcome::err(kind_out, "Job sekali-jalan tidak memakai 'until'; gunakan 'at' untuk menjadwalkan ulang.");
                        }
                        spec.until = Some(u);
                        schedule_touched = true;
                    }
                    Err(e) => return ToolOutcome::err(kind_out, e),
                }
            }
            if let Some(c) = args
                .get("count")
                .or_else(|| args.get("max_runs"))
                .or_else(|| args.get("remaining"))
            {
                let n = value_i64(Some(c)).unwrap_or(-1);
                if n < 0 {
                    return ToolOutcome::err(kind_out, "count tidak boleh negatif.");
                }
                if spec.kind == ScheduleKind::Once {
                    return ToolOutcome::err(kind_out, "Job sekali-jalan tidak memakai 'count'; gunakan 'at' untuk menjadwalkan ulang.");
                }
                spec.remaining = if n > 0 {
                    Some(n.min(100_000) as u32)
                } else {
                    None
                };
                schedule_touched = true;
            }
            if schedule_touched {
                if let Err(e) = schedule::validate(&spec, now) {
                    return ToolOutcome::err(kind_out, e);
                }
                match schedule::initial_next_run(&spec, now) {
                    Ok(Some(n)) => next_run = n,
                    Ok(None) => {
                        return ToolOutcome::err(
                            kind_out,
                            "Perubahan batas membuat job tidak punya kejadian berikutnya; periksa 'until'/'count'.",
                        )
                    }
                    Err(e) => return ToolOutcome::err(kind_out, e),
                }
            }
        }

        let mut enabled = job.enabled;
        if let Some(b) = args.get("enabled").and_then(|v| v.as_bool()) {
            enabled = b;
        }
        if pause && resume {
            return ToolOutcome::err(
                kind_out,
                "Pilih salah satu: pause atau resume, bukan keduanya.",
            );
        }
        if pause {
            enabled = false;
        }
        if resume {
            enabled = true;
            if next_run <= now {
                if spec.kind == ScheduleKind::Once {
                    return ToolOutcome::err(
                        kind_out,
                        "Job sekali-jalan sudah lewat; atur ulang waktunya dengan ubah_job(id, at='...') sebelum mengaktifkan kembali.",
                    );
                }
                match schedule::initial_next_run(&spec, now) {
                    Ok(Some(n)) => next_run = n,
                    Ok(None) => {
                        return ToolOutcome::err(
                            kind_out,
                            "Tidak ada jadwal berikutnya untuk dilanjutkan; atur ulang jadwal.",
                        )
                    }
                    Err(e) => return ToolOutcome::err(kind_out, e),
                }
            }
        }
        let mut snoozed = false;
        if snooze_requested {
            let target = if let Some(at) = &snooze_at {
                match schedule::parse_datetime(at) {
                    Ok(t) => t,
                    Err(e) => return ToolOutcome::err(kind_out, e),
                }
            } else if let Some(m) = snooze_minutes {
                now + chrono::Duration::minutes(m)
            } else {
                now + chrono::Duration::seconds(snooze_secs.unwrap_or(0))
            };
            if target <= now {
                return ToolOutcome::err(
                    kind_out,
                    "Waktu tunda sudah lewat; gunakan waktu mendatang.",
                );
            }
            next_run = target;
            enabled = true;
            if spec.kind == ScheduleKind::Once {
                spec.at = Some(target);
            }
            snoozed = true;
        } else if schedule_touched {
            // Recompute from now for a changed schedule (for once: parsed at).
            match schedule::initial_next_run(&spec, now) {
                Ok(Some(n)) => next_run = n,
                Ok(None) => {
                    return ToolOutcome::err(
                        kind_out,
                        "Jadwal baru tidak punya kejadian berikutnya; periksa jadwal/until.",
                    )
                }
                Err(e) => return ToolOutcome::err(kind_out, e),
            }
        }

        let input = build_job_input(
            &prompt,
            mode,
            deliver,
            &spec,
            next_run,
            notify,
            sound,
            speak,
            open_window,
            enabled,
        );
        let changed = prompt != job.prompt
            || mode != job.kind
            || (if mode == "routine" { deliver } else { "inbox" }) != job.deliver
            || notify != job.notify
            || sound != job.sound
            || speak != job.speak
            || open_window != job.open_window
            || enabled != job.enabled
            || schedule_touched
            || snoozed
            || pause
            || resume
            || run_now;
        if !changed {
            return ToolOutcome::err(
                kind_out,
                "Tidak ada perubahan. Sertakan field yang mau diubah (prompt, mode, jadwal, pause/resume, snooze, dll).",
            );
        }
        let desc = description_for(&input, &spec);
        let detail = format!(
            "Job #{id}\nmode: {mode}\njadwal: {desc}\nnext_run: {}\nenabled: {enabled}\noverride: notify={:?} sound={:?} speak={:?} open_window={:?}",
            schedule::format_local(&next_run),
            notify,
            sound,
            speak,
            open_window
        );
        if let Err(e) = self.require_permission(cfg, "jobs", &format!("Ubah job #{id}"), &detail) {
            return ToolOutcome::err(kind_out, e);
        }
        match self.db.update_job(id, &input) {
            Ok(()) => {
                self.refresh_jobs();
                self.refresh_job_runs();
                {
                    let d = detail.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Job,
                            "Job diubah",
                            format!("#{} [{}] {}", id, mode, truncate_exact(&prompt, 70)),
                            Some(d),
                            true,
                        );
                        s.toast(format!("Job #{id} diubah"), false);
                    });
                }
                if run_now {
                    self.pending.push_back(BackendMsg::RunJob(id));
                }
                let mut out = format!(
                    "Job #{id} diubah.\nmode: {mode}\nprompt: {prompt}\njadwal: {desc}\nnext_run: {}\nstatus: {}\n",
                    next_run_label(&JobInfo {
                        id,
                        prompt: prompt.clone(),
                        kind: mode.to_string(),
                        deliver: if mode == "routine" { deliver.to_string() } else { "inbox".into() },
                        next_run: schedule::format_local(&next_run),
                        interval_s: spec.interval_s,
                        enabled,
                        schedule_kind: spec.kind.as_str().to_string(),
                        at_time: spec.time.clone(),
                        weekdays: spec.weekdays.clone(),
                        month_day: spec.month_day,
                        cron: spec.cron.clone(),
                        until: spec.until.map(|u| schedule::format_local(&u)),
                        remaining: spec.remaining,
                        notify,
                        sound,
                        speak,
                        open_window,
                        last_run_at: job.last_run_at.clone(),
                        last_status: job.last_status.clone(),
                        last_summary: job.last_summary.clone(),
                        schedule_desc: desc.clone(),
                    }),
                    if enabled { "aktif" } else { "dijeda" }
                );
                if snoozed {
                    out.push_str(&format!(
                        "Ditunda sampai {}.\n",
                        schedule::format_local(&next_run)
                    ));
                }
                if pause {
                    out.push_str("Job dijeda; jadwal berikutnya tetap tersimpan.\n");
                }
                if resume {
                    out.push_str("Job dilanjutkan.\n");
                }
                if run_now {
                    out.push_str(
                        "Job akan dijalankan sekarang juga setelah giliran ini selesai.\n",
                    );
                }
                let flags = AlertFlags::effective(
                    &JobInfo {
                        id,
                        prompt: prompt.clone(),
                        kind: mode.to_string(),
                        deliver: if mode == "routine" {
                            deliver.to_string()
                        } else {
                            "inbox".into()
                        },
                        next_run: schedule::format_local(&next_run),
                        interval_s: spec.interval_s,
                        enabled,
                        schedule_kind: spec.kind.as_str().to_string(),
                        at_time: spec.time.clone(),
                        weekdays: spec.weekdays.clone(),
                        month_day: spec.month_day,
                        cron: spec.cron.clone(),
                        until: spec.until.map(|u| schedule::format_local(&u)),
                        remaining: spec.remaining,
                        notify,
                        sound,
                        speak,
                        open_window,
                        last_run_at: None,
                        last_status: None,
                        last_summary: None,
                        schedule_desc: desc.clone(),
                    },
                    cfg,
                );
                out.push_str(&behavior_note(mode, deliver, flags, cfg));
                out.push('\n');
                ToolOutcome::ok(
                    kind_out,
                    out,
                    format!(
                        "ubah job #{} next {}",
                        id,
                        schedule::format_local(&next_run)
                    ),
                )
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal mengubah job: {e}")),
        }
    }

    // ───────────────────────────── tool: daftar_job ─────────────────────────

    pub(crate) fn tool_daftar_job(&mut self, cfg: &Config, _args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        if let Err(e) = self.require_permission(cfg, "jobs", "Daftar job", "Melihat job terjadwal.")
        {
            return ToolOutcome::err(kind_out, e);
        }
        match self.db.list_jobs() {
            Ok(jobs) => {
                if jobs.is_empty() {
                    return ToolOutcome::ok(kind_out, "(tidak ada job terjadwal)", "0 job");
                }
                let now = now_local_string();
                let mut out = format!("Job terjadwal ({}):\n", jobs.len());
                for j in &jobs {
                    let overdue = j.enabled && j.next_run.as_str() <= now.as_str();
                    let desc = if j.schedule_desc.trim().is_empty() {
                        describe_job(j)
                    } else {
                        j.schedule_desc.clone()
                    };
                    out.push_str(&format!(
                        "#{} [{}] {} · next_run={}{} · {} · override: {}\n",
                        j.id,
                        j.kind,
                        desc,
                        j.next_run,
                        if overdue { " (jatuh tempo)" } else { "" },
                        if j.enabled { "aktif" } else { "dijeda" },
                        flags_desc(j)
                    ));
                    if j.kind == "routine" {
                        out.push_str(&format!("   deliver: {}\n", j.deliver));
                    }
                    out.push_str(&format!(
                        "   prompt: \"{}\"\n",
                        truncate_exact(j.prompt.trim(), 160)
                    ));
                    if let Some(st) = &j.last_status {
                        out.push_str(&format!(
                            "   terakhir: {} {} — {}\n",
                            st,
                            j.last_run_at.as_deref().unwrap_or("-"),
                            truncate_exact(j.last_summary.as_deref().unwrap_or(""), 120)
                        ));
                    }
                }
                let n = jobs.len();
                ToolOutcome::ok(kind_out, out.trim_end().to_string(), format!("{n} job"))
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal membaca daftar job: {e}")),
        }
    }

    // ───────────────────────────── tool: hapus_job ──────────────────────────

    pub(crate) fn tool_hapus_job(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        let Some(id) = value_i64(args.get("id")) else {
            return ToolOutcome::err(kind_out, "Argumen 'id' (angka) wajib diisi.");
        };
        let job = match self.db.get_job(id) {
            Ok(Some(j)) => j,
            Ok(None) => return ToolOutcome::err(kind_out, format!("Job #{id} tidak ditemukan.")),
            Err(e) => return ToolOutcome::err(kind_out, format!("Gagal membaca job #{id}: {e}")),
        };
        let desc = format!(
            "#{} · {} · {}",
            job.id,
            job.kind,
            truncate_exact(job.prompt.trim(), 80)
        );
        if let Err(e) = self.require_permission(cfg, "jobs", &format!("Hapus job #{id}"), &desc) {
            return ToolOutcome::err(kind_out, e);
        }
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
                    format!("Job #{id} dihapus."),
                    format!("hapus job #{}", id),
                )
            }
            Err(e) => ToolOutcome::err(kind_out, format!("Gagal menghapus job: {e}")),
        }
    }

    // ─────────────────────────── tool: jalankan_job ─────────────────────────

    pub(crate) fn tool_jalankan_job(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind_out = ActivityKind::Job;
        let Some(id) = value_i64(args.get("id")) else {
            return ToolOutcome::err(kind_out, "Argumen 'id' (angka) wajib diisi.");
        };
        let job = match self.db.get_job(id) {
            Ok(Some(j)) => j,
            Ok(None) => return ToolOutcome::err(kind_out, format!("Job #{id} tidak ditemukan.")),
            Err(e) => return ToolOutcome::err(kind_out, format!("Gagal membaca job #{id}: {e}")),
        };
        let desc = format!(
            "#{} [{}] {}",
            job.id,
            job.kind,
            truncate_exact(job.prompt.trim(), 80)
        );
        if let Err(e) =
            self.require_permission(cfg, "jobs", &format!("Jalankan job #{id} sekarang"), &desc)
        {
            return ToolOutcome::err(kind_out, e);
        }
        self.pending.push_back(BackendMsg::RunJob(id));
        ToolOutcome::ok(
            kind_out,
            format!("Job #{id} akan dijalankan sekarang juga (setelah giliran ini selesai)."),
            format!("jalankan job #{id}"),
        )
    }
}

fn description_for(input: &JobInput, spec: &ScheduleSpec) -> String {
    let mut s = spec.clone();
    if input.until.is_some() && s.until.is_none() {
        s.until = input
            .until
            .as_deref()
            .and_then(|u| schedule::parse_local(u).ok());
    }
    if input.remaining.is_some() && s.remaining.is_none() {
        s.remaining = input.remaining;
    }
    schedule::describe(&s)
}

// ──────────────────────────── runner & timers ───────────────────────────────

fn ask_prompt(job: &JobInfo) -> String {
    format!(
        "[Job terjadwal — mode: tanya] Ini BUKAN pesan baru dari user; kamu yang memulai giliran ini di depan layar. Instruksi job: {}\n\nAjukan pertanyaan kepada user sesuai instruksi. Gunakan `tanya_user` (atau `minta_input` bila butuh form) agar pertanyaan tampil jelas dan jawabannya kembali kepadamu, lalu lanjutkan percakapan/aksi berdasarkan jawaban user. Jangan menganggap teks ini sebagai pesan user. Jika user tidak menjawab sampai batas waktu (tool mengembalikan status timed_out), JANGAN memanggil tanya_user/minta_input lagi: sampaikan singkat bahwa pertanyaan belum dijawab dan tulis ulang pertanyaannya di chat agar user bisa membalas kapan saja. Akhiri dengan FORMAT JAWABAN AKHIR JSON standar.",
        job.prompt.trim()
    )
}

fn chat_prompt(job: &JobInfo) -> String {
    format!(
        "[Job terjadwal — mode: pesan proaktif] Ini BUKAN pesan baru dari user; kamu yang memulai giliran ini di depan layar. Instruksi job: {}\n\nSampaikan pesan proaktif kepada user sesuai instruksi (boleh memakai tools bila perlu). Jangan menganggap teks ini sebagai pesan user dan jangan mengulang instruksi mentah-mentah. Akhiri dengan FORMAT JAWABAN AKHIR JSON standar; `speech` akan dibacakan (TTS) dan `display` tampil di chat.",
        job.prompt.trim()
    )
}

fn routine_prompt(job: &JobInfo) -> String {
    job.prompt.trim().to_string()
}

impl Worker {
    fn jobs_inbox(&mut self, cfg: &Config, title: &str, body: &str) {
        if let Err(e) = self.db.add_inbox(title, body) {
            eprintln!("xyrion job: gagal menulis Inbox: {e}");
            return;
        }
        let _ = self.db.prune_inbox(cfg.jobs.inbox_limit);
    }

    fn jobs_focus_chat(&mut self) {
        crate::state::with_shared(&self.shared, |s| {
            s.window_show_request += 1;
            s.focus_chat_request += 1;
        });
    }

    fn jobs_notify(&self, flags: AlertFlags, title: &str, body: &str) {
        if !flags.notify {
            return;
        }
        let title = format!("Xyrion — {}", truncate_exact(title.trim(), 80));
        let body = truncate_exact(body.trim(), 240);
        let _ = Command::new("notify-send")
            .args(["-a", "Xyrion", "-u", "normal", "-t", "10000"])
            .arg(&title)
            .arg(&body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn jobs_sound(&self, flags: AlertFlags) {
        if !flags.sound {
            return;
        }
        if crate::backend::proc::resolve_binary("canberra-gtk-play").is_some() {
            let _ = Command::new("canberra-gtk-play")
                .args(["--id=message"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        } else if crate::backend::proc::resolve_binary("paplay").is_some() {
            let path = std::path::Path::new(
                "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
            );
            if path.exists() {
                let _ = Command::new("paplay")
                    .arg(path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }

    fn jobs_speak(&mut self, cfg: &Config, flags: AlertFlags, speech: &str, lang: &str) {
        // `flags.speak` is the effective value: a per-job override (true or
        // false) wins; the global `jobs.speak` is only the fallback used when
        // the job leaves the override unset. So an explicit per-job
        // `speak = true` must still speak when the global default is off.
        if !flags.speak || !cfg.voice.enabled {
            return;
        }
        let text = speech.trim();
        if text.is_empty() {
            return;
        }
        let l = if lang.trim().is_empty() {
            crate::i18n::resolve(&cfg.ui.language).code()
        } else {
            lang
        };
        self.speak_reply(text, l);
    }

    fn jobs_chat_message(&mut self, text: &str, steps: Vec<String>) {
        crate::state::with_shared(&self.shared, |s| {
            s.add_chat(ChatRole::Assistant, text.to_string(), steps);
        });
        if let Err(e) = self.db.insert_message(&self.session_id, "assistant", text) {
            eprintln!("xyrion job: gagal menyimpan pesan chat ke DB: {e}");
        }
    }

    fn jobs_chat_error(&mut self, message: &str, steps: Vec<String>) {
        let text = format!("Maaf, terjadi kesalahan: {message}");
        crate::state::with_shared(&self.shared, |s| {
            let id = s.add_chat(ChatRole::Assistant, text.clone(), steps);
            if let Some(m) = s.conversation.iter_mut().find(|m| m.id == id) {
                m.error = true;
            }
            s.add_activity(
                ActivityKind::Error,
                "Job terjadwal gagal",
                truncate_exact(message, 180),
                Some(message.to_string()),
                false,
            );
            s.toast(format!("Job gagal: {}", truncate_exact(message, 110)), true);
        });
    }

    /// Run a foreground scheduled LLM turn (`chat` or `ask`). The wrapper text
    /// is sent to the model as the current user-role content but is NOT added
    /// to the chat history; only the assistant's reply is shown/persisted.
    fn run_scheduled_foreground(
        &mut self,
        job: &JobInfo,
        ask: bool,
    ) -> (Result<TurnOutcome, TurnError>, Option<String>) {
        let cfg = self.config();
        self.background = false;
        self.cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.scheduled_ask = ask;
        self.scheduled_ask_speak = if ask {
            AlertFlags::effective(job, &cfg).speak
        } else {
            false
        };
        self.timed_out_question = None;
        self.scheduled_ask_timeout = if ask { cfg.jobs.ask_timeout() } else { None };
        let wrapper = if ask {
            ask_prompt(job)
        } else {
            chat_prompt(job)
        };
        let res = self.run_turn(&wrapper, TurnMode::User, None);
        let timed = self.timed_out_question.take();
        self.scheduled_ask = false;
        self.scheduled_ask_speak = false;
        self.scheduled_ask_timeout = None;
        (res, timed)
    }

    fn run_scheduled_background(&mut self, job: &JobInfo) -> Result<TurnOutcome, TurnError> {
        self.background = true;
        let res = self.run_turn(&routine_prompt(job), TurnMode::Background, None);
        self.background = false;
        res
    }

    /// Deliver the result of a foreground `chat`/`ask` turn. Returns
    /// `(status, summary, detail)`.
    fn deliver_llm_chat(
        &mut self,
        cfg: &Config,
        job: &JobInfo,
        flags: AlertFlags,
        res: Result<TurnOutcome, TurnError>,
        timed_q: Option<String>,
        short: &str,
    ) -> (String, String, Option<String>) {
        match res {
            Ok(outcome) => {
                let reply = outcome.text;
                let speech = outcome.speech;
                let lang = outcome.lang;
                let steps = outcome.steps;
                if outcome.show {
                    let title = crate::backend::worker::artifact_title(&reply);
                    let body = reply.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_artifact(title, body);
                    });
                }
                self.jobs_chat_message(&reply, steps.clone());
                if let Some(q) = timed_q {
                    let title = format!("Pertanyaan belum dijawab: {}", truncate_exact(short, 50));
                    let body = format!(
                        "Pertanyaan: {q}\n\nInstruksi job: {}\n\nKamu masih bisa membalas di chat kapan saja; job tidak menunggu lagi.",
                        job.prompt.trim()
                    );
                    self.jobs_inbox(cfg, &title, &body);
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Job,
                            "Pertanyaan belum dijawab",
                            title.clone(),
                            Some(body.clone()),
                            false,
                        );
                        s.toast(
                            format!("Pertanyaan belum dijawab: {}", truncate_exact(short, 60)),
                            true,
                        );
                    });
                    (
                        "timeout".into(),
                        "tidak dijawab dalam batas waktu; pertanyaan disimpan di chat + Inbox"
                            .into(),
                        Some(reply),
                    )
                } else {
                    if flags.speak {
                        self.jobs_speak(cfg, flags, &speech, &lang);
                    }
                    let summary = if steps.is_empty() {
                        "terkirim ke chat".to_string()
                    } else {
                        format!("terkirim ke chat (langkah: {})", steps.join(" → "))
                    };
                    ("ok".into(), summary, Some(reply))
                }
            }
            Err(TurnError::Cancelled { steps }) => (
                "cancelled".into(),
                "dibatalkan".into(),
                Some(format!("Langkah: {}", steps.join(" → "))),
            ),
            Err(TurnError::Failed { message, steps }) => {
                self.jobs_chat_error(&message, steps.clone());
                (
                    "failed".into(),
                    format!("gagal: {}", truncate_exact(&message, 80)),
                    Some(message),
                )
            }
        }
    }

    /// Fire a due job. `triggered_by` is `schedule`, `manual`, or `catch-up`;
    /// `late` marks catch-up runs in history/Inbox. Rescheduling/deletion and
    /// history recording happen here; callers just select due jobs.
    pub(crate) fn fire_job(&mut self, job: &JobInfo, triggered_by: &str, late: bool) {
        let started_at = now_local_string();
        let scheduled_for = job.next_run.clone();
        let cfg = self.config();
        let flags = AlertFlags::effective(job, &cfg);
        let short = truncate_exact(job.prompt.trim(), 60);
        let mode = job.kind.as_str();
        let deliver = if mode == "routine" {
            normalize_deliver(&job.deliver).unwrap_or("inbox")
        } else {
            ""
        };
        let mut status = "ok".to_string();
        let summary: String;
        let detail: Option<String>;

        match mode {
            "inbox" => {
                let title = format!(
                    "Pengingat: {}",
                    if short.is_empty() {
                        "(tanpa teks)"
                    } else {
                        &short
                    }
                );
                let body = job.prompt.trim().to_string();
                self.jobs_inbox(&cfg, &title, &body);
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Job,
                        "Pengingat masuk Inbox",
                        title.clone(),
                        Some(body.clone()),
                        true,
                    );
                    s.toast(format!("Pengingat: {}", truncate_exact(&body, 70)), false);
                });
                summary = "masuk Inbox (senyap)".into();
                detail = Some(body);
            }
            "notify" => {
                let body = job.prompt.trim().to_string();
                let title = if short.is_empty() {
                    "Pengingat".to_string()
                } else {
                    format!("Pengingat: {short}")
                };
                self.jobs_inbox(&cfg, &title, &body);
                if flags.open_window {
                    self.jobs_chat_message(
                        &format!("⏰ **Pengingat:** {body}"),
                        vec!["pengingat".into()],
                    );
                    self.jobs_focus_chat();
                }
                self.jobs_notify(flags, "Pengingat", &body);
                self.jobs_sound(flags);
                if flags.speak {
                    self.jobs_speak(&cfg, flags, &body, "");
                }
                crate::state::with_shared(&self.shared, |s| {
                    s.add_activity(
                        ActivityKind::Job,
                        "Pengingat terkirim",
                        title.clone(),
                        Some(body.clone()),
                        true,
                    );
                    s.toast(format!("Pengingat: {}", truncate_exact(&body, 70)), false);
                });
                summary = "pengingat terkirim (Inbox + notif/bunyi/TTS)".into();
                detail = Some(body);
            }
            "chat" => {
                if flags.open_window {
                    self.jobs_focus_chat();
                }
                self.jobs_notify(flags, "Pesan dari Xyrion", &short);
                self.jobs_sound(flags);
                let (res, _) = self.run_scheduled_foreground(job, false);
                let (st, sum, det) = self.deliver_llm_chat(&cfg, job, flags, res, None, &short);
                status = st;
                summary = sum;
                detail = det;
            }
            "ask" => {
                self.jobs_focus_chat();
                self.jobs_notify(flags, "Xyrion bertanya", &short);
                self.jobs_sound(flags);
                let (res, timed_q) = self.run_scheduled_foreground(job, true);
                let (st, sum, det) = self.deliver_llm_chat(&cfg, job, flags, res, timed_q, &short);
                status = st;
                summary = sum;
                detail = det;
            }
            "routine" => {
                let res = self.run_scheduled_background(job);
                match res {
                    Ok(outcome) => {
                        let text = if outcome.text.trim().is_empty() {
                            "(tidak ada jawaban)".to_string()
                        } else {
                            outcome.text.trim().to_string()
                        };
                        let speech = outcome.speech.clone();
                        let lang = outcome.lang.clone();
                        let title = if short.is_empty() {
                            "Rutinitas".to_string()
                        } else {
                            format!("Rutinitas: {short}")
                        };
                        let steps = if outcome.steps.is_empty() {
                            "-".to_string()
                        } else {
                            outcome.steps.join(" → ")
                        };
                        match deliver {
                            "notify" | "chat" => {
                                if deliver == "notify" {
                                    self.jobs_inbox(&cfg, &title, &text);
                                }
                                self.jobs_chat_message(&text, outcome.steps.clone());
                                if flags.open_window {
                                    self.jobs_focus_chat();
                                }
                                self.jobs_notify(
                                    flags,
                                    "Hasil job terjadwal",
                                    &format!("{short}: {}", truncate_exact(&text, 180)),
                                );
                                self.jobs_sound(flags);
                                if flags.speak {
                                    self.jobs_speak(&cfg, flags, &speech, &lang);
                                }
                                crate::state::with_shared(&self.shared, |s| {
                                    let body = format!(
                                        "Prompt: {}\nLangkah: {}\n\nHasil:\n{}",
                                        job.prompt.trim(),
                                        steps,
                                        text
                                    );
                                    s.add_activity(
                                        ActivityKind::Job,
                                        "Job latar selesai",
                                        title.clone(),
                                        Some(body),
                                        true,
                                    );
                                    s.toast(
                                        format!(
                                            "Job latar selesai: {}",
                                            truncate_exact(&title, 70)
                                        ),
                                        false,
                                    );
                                });
                                summary = if deliver == "notify" {
                                    "hasil dikirim (Inbox + chat + notif/TTS)".into()
                                } else {
                                    "hasil dikirim ke chat (+ notif/TTS)".into()
                                };
                                detail = Some(text);
                            }
                            _ => {
                                self.jobs_inbox(&cfg, &title, &text);
                                crate::state::with_shared(&self.shared, |s| {
                                    let body = format!(
                                        "Prompt: {}\nLangkah: {}\n\nHasil:\n{}",
                                        job.prompt.trim(),
                                        steps,
                                        text
                                    );
                                    s.add_activity(
                                        ActivityKind::Job,
                                        "Job latar selesai",
                                        title.clone(),
                                        Some(body),
                                        true,
                                    );
                                    s.toast(
                                        format!(
                                            "Job latar selesai: {}",
                                            truncate_exact(&title, 70)
                                        ),
                                        false,
                                    );
                                });
                                summary = "hasil masuk Inbox (senyap)".into();
                                detail = Some(text);
                            }
                        }
                    }
                    Err(TurnError::Cancelled { steps }) => {
                        let detail_txt = format!(
                            "Prompt: {}\nLangkah: {}\nDibatalkan.",
                            job.prompt.trim(),
                            steps.join(" → ")
                        );
                        crate::state::with_shared(&self.shared, |s| {
                            s.add_activity(
                                ActivityKind::Job,
                                "Job latar dibatalkan",
                                format!("Rutinitas: {short}"),
                                Some(detail_txt.clone()),
                                false,
                            );
                        });
                        status = "cancelled".into();
                        summary = "dibatalkan".into();
                        detail = Some(detail_txt);
                    }
                    Err(TurnError::Failed { message, steps }) => {
                        let mut body = message.clone();
                        if !steps.is_empty() {
                            body.push_str(&format!("\nLangkah: {}", steps.join(" → ")));
                        }
                        let fail_title = format!("Job gagal: {}", truncate_exact(&short, 60));
                        self.jobs_inbox(&cfg, &fail_title, &body);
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
                        status = "failed".into();
                        summary = format!("gagal: {}", truncate_exact(&message, 80));
                        detail = Some(body);
                    }
                }
            }
            other => {
                status = "failed".into();
                summary = format!("mode tidak dikenal: {other}");
                detail = Some(summary.clone());
            }
        }

        let finished_at = Some(now_local_string());
        let rec = JobRunRecord {
            job_id: job.id,
            job_kind: mode.to_string(),
            prompt: truncate_exact(job.prompt.trim(), 500),
            scheduled_for: scheduled_for.clone(),
            started_at,
            finished_at,
            status: status.clone(),
            late,
            triggered_by: triggered_by.to_string(),
            summary: truncate_exact(&summary, 200),
            detail: detail.map(|d| truncate_chars(&d, 4000)),
        };
        if let Err(e) = self.db.record_job_run(&rec, cfg.jobs.history_limit) {
            eprintln!("xyrion job: gagal mencatat riwayat job #{}: {e}", job.id);
        }
        self.reschedule_after_fire(job, triggered_by);
        self.refresh_jobs();
        self.refresh_job_runs();
        self.refresh_inbox();
        // Set Idle last so tests/UI never observe a finished state before the
        // history and job list have been published.
        if !self.cancelled() && !self.shutdown {
            self.set_state(AssistantState::Idle, "Siap");
        }
    }

    /// Recurring jobs get their next occurrence (phase-preserving for interval;
    /// fresh after now for calendar/cron); one-shot jobs are deleted; jobs with
    /// no remaining occurrences (until/count) are deleted too.
    ///
    /// A manual "run now" on a *future* recurring job is an extra early run: it
    /// keeps the existing `next_run` (and remaining count) instead of skipping
    /// the upcoming scheduled slot. A manual run of an already-due recurring
    /// job counts as that occurrence (normal reschedule/decrement).
    fn reschedule_after_fire(&mut self, job: &JobInfo, triggered_by: &str) {
        let now = Local::now();
        let spec = spec_from_job(job);
        let old_next = schedule::parse_local(&job.next_run).unwrap_or(now);
        if spec.kind == ScheduleKind::Once {
            if let Err(e) = self.db.delete_job(job.id) {
                eprintln!(
                    "xyrion job: gagal menghapus job sekali-jalan #{}: {e}",
                    job.id
                );
            }
            return;
        }
        if triggered_by == "manual" && old_next > now {
            return;
        }
        let remaining_after = job.remaining.map(|n| n.saturating_sub(1));
        if remaining_after == Some(0) {
            if let Err(e) = self.db.delete_job(job.id) {
                eprintln!("xyrion job: gagal menghapus job selesai #{}: {e}", job.id);
            }
            return;
        }
        match schedule::next_after(&spec, old_next, now) {
            Ok(Some(next)) => {
                if let Err(e) = self
                    .db
                    .update_job_next(job.id, &schedule::format_local(&next))
                {
                    eprintln!("xyrion job: gagal menjadwalkan ulang #{}: {e}", job.id);
                }
                if remaining_after != job.remaining {
                    let _ = self.db.update_job_remaining(job.id, remaining_after);
                }
            }
            Ok(None) => {
                if let Err(e) = self.db.delete_job(job.id) {
                    eprintln!("xyrion job: gagal menghapus job selesai #{}: {e}", job.id);
                }
            }
            Err(e) => {
                eprintln!(
                    "xyrion job: gagal menghitung jadwal berikutnya #{}: {e}",
                    job.id
                );
                let fallback = now + chrono::Duration::seconds(60);
                let _ = self
                    .db
                    .update_job_next(job.id, &schedule::format_local(&fallback));
            }
        }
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
            // Re-check: earlier jobs may have been deleted/rescheduled.
            let still_there = self
                .db
                .get_job(job.id)
                .ok()
                .flatten()
                .map(|j| j.enabled && j.next_run <= now)
                .unwrap_or(false);
            if !still_there {
                continue;
            }
            self.fire_job(&job, "schedule", false);
        }
    }

    /// Startup catch-up for jobs missed while the app was closed/asleep.
    /// `once` (default): fire each overdue job once, marked late in history.
    /// `skip`: don't fire; record as missed and advance/delete like after a run.
    pub(crate) fn catch_up_jobs(&mut self) {
        if self.background || self.shutdown {
            return;
        }
        let cfg = self.config();
        if !cfg.jobs.enabled {
            return;
        }
        let now = Local::now();
        let now_s = now_local_string();
        let due = match self.db.due_jobs(&now_s) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("xyrion job: catch-up gagal memeriksa job: {e}");
                return;
            }
        };
        if due.is_empty() {
            return;
        }
        let policy = cfg.jobs.catch_up_policy();
        let mut missed_noted = 0usize;
        for job in due {
            if self.shutdown {
                break;
            }
            let still = self
                .db
                .get_job(job.id)
                .ok()
                .flatten()
                .map(|j| j.next_run <= now_s)
                .unwrap_or(false);
            if !still {
                continue;
            }
            if policy == "skip" {
                let short = truncate_exact(job.prompt.trim(), 50);
                let spec = spec_from_job(&job);
                let old_next = schedule::parse_local(&job.next_run).unwrap_or(now);
                let remaining_after = job.remaining.map(|n| n.saturating_sub(1));
                let finished = now_local_string();
                let rec = JobRunRecord {
                    job_id: job.id,
                    job_kind: job.kind.clone(),
                    prompt: truncate_exact(job.prompt.trim(), 500),
                    scheduled_for: job.next_run.clone(),
                    started_at: now_s.clone(),
                    finished_at: Some(finished),
                    status: "missed".into(),
                    late: true,
                    triggered_by: "catch-up".into(),
                    summary: "terlewat saat Xyrion tidak berjalan; dilewati (catch-up: skip)"
                        .into(),
                    detail: None,
                };
                let _ = self.db.record_job_run(&rec, cfg.jobs.history_limit);
                if spec.kind == ScheduleKind::Once || remaining_after == Some(0) {
                    let _ = self.db.delete_job(job.id);
                } else {
                    match schedule::next_after(&spec, old_next, now) {
                        Ok(Some(next)) => {
                            let _ = self
                                .db
                                .update_job_next(job.id, &schedule::format_local(&next));
                            if remaining_after != job.remaining {
                                let _ = self.db.update_job_remaining(job.id, remaining_after);
                            }
                        }
                        _ => {
                            let _ = self.db.delete_job(job.id);
                        }
                    }
                }
                if missed_noted < 10 {
                    self.jobs_inbox(
                        &cfg,
                        &format!("Job terlewat: {short}"),
                        &format!(
                            "Jadwal {} terlewat karena Xyrion tidak berjalan, jadi tidak dijalankan (kebijakan catch-up: lewati).\nInstruksi: {}",
                            job.next_run,
                            job.prompt.trim()
                        ),
                    );
                    missed_noted += 1;
                }
            } else {
                self.fire_job(&job, "catch-up", true);
            }
        }
        self.refresh_jobs();
        self.refresh_job_runs();
        self.refresh_inbox();
    }

    /// `BackendMsg::RunJob`: fire a specific job immediately (manual run).
    pub(crate) fn handle_run_job(&mut self, id: i64) {
        let job = match self.db.get_job(id) {
            Ok(Some(j)) => j,
            Ok(None) => {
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
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membaca job: {e}"), true);
                });
                return;
            }
        };
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Job,
                "Menjalankan job manual",
                format!("#{} [{}] {}", id, job.kind, truncate_exact(&job.prompt, 80)),
                Some(format!("prompt: {}", job.prompt)),
                true,
            );
        });
        self.fire_job(&job, "manual", false);
    }

    // ───────────────────── UI messages: save / pause / snooze ────────────────

    fn save_job_error(&mut self, draft: &JobDraft, error: String) {
        crate::state::with_shared(&self.shared, |s| {
            s.job_save_result = Some(JobSaveResult {
                nonce: draft.nonce,
                ok: false,
                error: error.clone(),
                job_id: draft.id,
            });
            s.toast(
                format!("Job gagal disimpan: {}", truncate_exact(&error, 120)),
                true,
            );
        });
    }

    /// `BackendMsg::SaveJob`: validate a Jobs UI draft and create/update it.
    pub(crate) fn handle_save_job(&mut self, draft: &JobDraft) {
        match self.save_job_draft(draft) {
            Ok(id) => {
                self.refresh_jobs();
                self.refresh_job_runs();
                crate::state::with_shared(&self.shared, |s| {
                    s.job_save_result = Some(JobSaveResult {
                        nonce: draft.nonce,
                        ok: true,
                        error: String::new(),
                        job_id: Some(id),
                    });
                    s.toast(format!("Job #{id} disimpan"), false);
                });
            }
            Err(e) => self.save_job_error(draft, e),
        }
    }

    fn save_job_draft(&mut self, draft: &JobDraft) -> Result<i64, String> {
        let prompt = draft.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("Teks/instruksi job wajib diisi.".into());
        }
        let prompt = truncate_exact(&prompt, 4000);
        let mode = normalize_mode(&draft.kind).ok_or_else(|| MODE_HELP.to_string())?;
        let deliver = if mode == "routine" {
            normalize_deliver(&draft.deliver).unwrap_or("inbox")
        } else {
            "inbox"
        };
        let now = Local::now();
        let kind = ScheduleKind::parse(&draft.schedule_kind)
            .ok_or("Jenis jadwal tidak dikenal (pilih sekali, interval, harian, mingguan, bulanan, hari kerja, cron).")?;
        let mut spec = ScheduleSpec {
            kind,
            ..Default::default()
        };
        match kind {
            ScheduleKind::Once => {
                let target = if draft.in_secs > 0 {
                    now + chrono::Duration::seconds(draft.in_secs as i64)
                } else if !draft.at.trim().is_empty() {
                    schedule::parse_datetime(&draft.at)?
                } else {
                    return Err("Isi waktu 'Sekali jalan' (YYYY-MM-DD HH:MM) atau pilih salah satu preset waktu.".into());
                };
                if target <= now {
                    return Err(format!(
                        "Waktu '{}' sudah lewat; pilih waktu yang akan datang.",
                        schedule::format_local(&target)
                    ));
                }
                spec.at = Some(target);
            }
            ScheduleKind::Interval => {
                if draft.interval_s <= 0 {
                    return Err("Interval harus lebih dari 0.".into());
                }
                if draft.interval_s > 31_536_000 {
                    return Err("Interval terlalu besar (maks 1 tahun).".into());
                }
                spec.interval_s = Some(draft.interval_s);
            }
            ScheduleKind::Daily | ScheduleKind::Weekdays => {
                let (h, m) = schedule::parse_time(&draft.at_time)?;
                spec.time = Some(format!("{h:02}:{m:02}"));
            }
            ScheduleKind::Weekly => {
                let (h, m) = schedule::parse_time(&draft.at_time)?;
                spec.time = Some(format!("{h:02}:{m:02}"));
                let mut days: Vec<u8> = draft
                    .weekdays
                    .iter()
                    .copied()
                    .filter(|d| (1..=7).contains(d))
                    .collect();
                days.sort_unstable();
                days.dedup();
                if days.is_empty() {
                    return Err("Pilih minimal satu hari untuk jadwal mingguan.".into());
                }
                spec.weekdays = days;
            }
            ScheduleKind::Monthly => {
                let (h, m) = schedule::parse_time(&draft.at_time)?;
                spec.time = Some(format!("{h:02}:{m:02}"));
                if !(1..=31).contains(&draft.month_day) {
                    return Err("Tanggal bulanan harus 1–31.".into());
                }
                spec.month_day = Some(draft.month_day);
            }
            ScheduleKind::Cron => {
                let c = draft.cron.trim();
                if c.is_empty() {
                    return Err("Isi ekspresi cron 5 field (mis. '0 7 * * 1-5').".into());
                }
                schedule::validate_cron(c)?;
                spec.cron = Some(c.to_string());
            }
        }
        if !draft.until.trim().is_empty() {
            let u = parse_until(&draft.until)?;
            if u <= now {
                return Err(
                    "Batas 'sampai' sudah lewat; kosongkan atau isi waktu mendatang.".into(),
                );
            }
            if kind != ScheduleKind::Once {
                spec.until = Some(u);
            }
        }
        if kind != ScheduleKind::Once && draft.count > 0 {
            spec.remaining = Some(draft.count.min(100_000));
        }
        schedule::validate(&spec, now)?;
        let computed_next = schedule::initial_next_run(&spec, now)?.ok_or_else(|| {
            "Jadwal tidak punya kejadian berikutnya (cron tidak pernah cocok atau batas sampai sudah lewat)."
                .to_string()
        })?;

        let existing = match draft.id {
            Some(id) => Some(
                self.db
                    .get_job(id)?
                    .ok_or_else(|| format!("Job #{id} tidak ditemukan."))?,
            ),
            None => None,
        };
        let mut next_run = computed_next;
        let mut enabled = draft.enabled;
        if let Some(old) = &existing {
            let changed = !spec_equivalent(&spec, &spec_from_job(old));
            if !changed {
                let old_next = schedule::parse_local(&old.next_run).unwrap_or(now);
                if draft.enabled {
                    if old.enabled || old_next > now {
                        next_run = old_next;
                        enabled = true;
                    } else if old.schedule_kind == "once" {
                        return Err(
                            "Job sekali-jalan sudah lewat; atur ulang waktunya sebelum mengaktifkan kembali."
                                .into(),
                        );
                    } else {
                        next_run = computed_next;
                    }
                } else {
                    next_run = old_next;
                }
                if spec.kind == ScheduleKind::Once {
                    spec.at = Some(next_run);
                }
            }
        }
        let input = build_job_input(
            &prompt,
            mode,
            deliver,
            &spec,
            next_run,
            draft.notify,
            draft.sound,
            draft.speak,
            draft.open_window,
            enabled,
        );
        let id = match draft.id {
            Some(id) => {
                self.db.update_job(id, &input)?;
                id
            }
            None => self.db.add_job(&input)?,
        };
        let desc = schedule::describe(&spec);
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                ActivityKind::Job,
                if draft.id.is_some() { "Job diubah" } else { "Job dibuat" },
                format!("#{id} [{}] {}", mode, truncate_exact(&prompt, 70)),
                Some(format!(
                    "jadwal: {desc}\nnext_run: {}\noverride: notify={:?} sound={:?} speak={:?} open_window={:?}",
                    schedule::format_local(&next_run),
                    draft.notify,
                    draft.sound,
                    draft.speak,
                    draft.open_window
                )),
                true,
            );
        });
        Ok(id)
    }

    /// `BackendMsg::SetJobEnabled`: pause/resume from the UI.
    pub(crate) fn handle_set_job_enabled(&mut self, id: i64, enabled: bool) {
        let result: Result<(), String> = (|| {
            let job = self
                .db
                .get_job(id)?
                .ok_or_else(|| format!("Job #{id} tidak ditemukan."))?;
            if enabled {
                let now = Local::now();
                let next = schedule::parse_local(&job.next_run).unwrap_or(now);
                if next <= now {
                    let spec = spec_from_job(&job);
                    if spec.kind == ScheduleKind::Once {
                        return Err("Job sekali-jalan sudah lewat; edit waktunya sebelum diaktifkan kembali.".into());
                    }
                    let new_next = schedule::initial_next_run(&spec, now)?
                        .ok_or("Tidak ada jadwal berikutnya; atur ulang jadwal.")?;
                    self.db
                        .update_job_next(id, &schedule::format_local(&new_next))?;
                }
            }
            self.db.set_job_enabled(id, enabled)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.refresh_jobs();
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(
                        if enabled {
                            format!("Job #{id} dilanjutkan")
                        } else {
                            format!("Job #{id} dijeda")
                        },
                        false,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal mengubah status job: {e}"), true);
                });
            }
        }
    }

    /// `BackendMsg::SnoozeJob`: postpone the next run by N seconds.
    pub(crate) fn handle_snooze_job(&mut self, id: i64, seconds: i64) {
        let result: Result<(), String> = (|| {
            if seconds <= 0 {
                return Err("Waktu tunda harus > 0.".into());
            }
            let job = self
                .db
                .get_job(id)?
                .ok_or_else(|| format!("Job #{id} tidak ditemukan."))?;
            let target = Local::now() + chrono::Duration::seconds(seconds.min(31_536_000));
            self.db
                .update_job_next(id, &schedule::format_local(&target))?;
            self.db.set_job_enabled(id, true)?;
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Job,
                    "Job ditunda",
                    format!("#{} {}", id, truncate_exact(&job.prompt, 70)),
                    Some(format!("next_run: {}", schedule::format_local(&target))),
                    true,
                );
            });
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.refresh_jobs();
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(
                        format!("Job #{id} ditunda {} detik", seconds.min(31_536_000)),
                        false,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menunda job: {e}"), true);
                });
            }
        }
    }

    /// `BackendMsg::DuplicateJob`: clone a job (next run recomputed if past).
    pub(crate) fn handle_duplicate_job(&mut self, id: i64) {
        let result: Result<i64, String> = (|| {
            let job = self
                .db
                .get_job(id)?
                .ok_or_else(|| format!("Job #{id} tidak ditemukan."))?;
            let now = Local::now();
            let spec = spec_from_job(&job);
            let old_next = schedule::parse_local(&job.next_run).unwrap_or(now);
            let next = if old_next > now {
                old_next
            } else if spec.kind == ScheduleKind::Once {
                now + chrono::Duration::seconds(1)
            } else {
                schedule::initial_next_run(&spec, now)?
                    .ok_or("Tidak ada jadwal berikutnya untuk duplikat.")?
            };
            let input = build_job_input(
                &format!("{} (salinan)", job.prompt.trim()),
                &job.kind,
                &job.deliver,
                &spec,
                next,
                job.notify,
                job.sound,
                job.speak,
                job.open_window,
                true,
            );
            self.db.add_job(&input)
        })();
        match result {
            Ok(new_id) => {
                self.refresh_jobs();
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Job #{id} diduplikasi menjadi #{new_id}"), false);
                    s.add_activity(
                        ActivityKind::Job,
                        "Job diduplikasi",
                        format!("#{id} → #{new_id}"),
                        None,
                        true,
                    );
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal menduplikasi job: {e}"), true);
                });
            }
        }
    }

    /// `BackendMsg::ClearJobHistory`.
    pub(crate) fn handle_clear_job_history(&mut self) {
        match self.db.clear_job_runs() {
            Ok(()) => {
                self.refresh_job_runs();
                crate::state::with_shared(&self.shared, |s| {
                    s.toast("Riwayat job dibersihkan", false);
                });
            }
            Err(e) => {
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Gagal membersihkan riwayat job: {e}"), true);
                });
            }
        }
    }
}
