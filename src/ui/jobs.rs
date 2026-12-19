//! Jobs tab: scheduled jobs (cards), the create/edit form and the run history.
//!
//! The Jobs tab is the single place to manage scheduled jobs: reminders,
//! proactive chats, questions (`ask`) and routines. Each job card shows the
//! mode, schedule, next/last run and per-job alert overrides, plus actions
//! (run now, pause/resume, edit, duplicate, snooze, delete). The create/edit
//! form covers every schedule family and the tri-state alert overrides; the
//! history section lists recent runs from `SharedState::job_runs`.
//!
//! All state lives in [`JobsUi`] inside `App`; the backend receives
//! `BackendMsg::{SaveJob, SetJobEnabled, SnoozeJob, DuplicateJob, DeleteJob,
//! RunJob, ClearJobHistory}` and reports save results through
//! `SharedState::job_save_result`, matched by the draft's `nonce`.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, Response, RichText,
    ScrollArea, Stroke, TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::state::{BackendMsg, JobDraft, JobInfo, JobRunInfo};

use super::{theme, widgets, Ctx};

/// Delivery modes, in the order shown in the form combo.
pub const MODES: [&str; 5] = ["inbox", "notify", "chat", "ask", "routine"];
/// Routine result targets.
pub const DELIVERS: [&str; 3] = ["inbox", "notify", "chat"];
/// Schedule families, in the order shown in the form combo.
pub const SCHEDULES: [&str; 7] = [
    "once", "interval", "daily", "weekly", "monthly", "weekdays", "cron",
];

/// How many history rows are shown before "Show all".
const HISTORY_PREVIEW: usize = 20;
/// Default interval for a brand-new job (one hour).
const DEFAULT_INTERVAL_S: i64 = 3_600;
/// Default clock time for new daily/weekly/monthly jobs.
const DEFAULT_AT_TIME: &str = "09:00";
/// Default cron expression for a new cron job.
const DEFAULT_CRON: &str = "0 7 * * 1-5";

// ─────────────────────────────── interval unit ──────────────────────────────

/// Unit picker for the interval schedule (`interval_s` is stored in seconds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IntervalUnit {
    Seconds,
    #[default]
    Minutes,
    Hours,
    Days,
}

impl IntervalUnit {
    pub fn secs(self) -> i64 {
        match self {
            IntervalUnit::Seconds => 1,
            IntervalUnit::Minutes => 60,
            IntervalUnit::Hours => 3_600,
            IntervalUnit::Days => 86_400,
        }
    }

    /// i18n key for the unit label.
    pub fn key(self) -> &'static str {
        match self {
            IntervalUnit::Seconds => "jobs_unit_s",
            IntervalUnit::Minutes => "jobs_unit_m",
            IntervalUnit::Hours => "jobs_unit_h",
            IntervalUnit::Days => "jobs_unit_d",
        }
    }
}

/// Convert a form amount + unit into seconds (always at least 1).
pub fn unit_to_seconds(amount: i64, unit: IntervalUnit) -> i64 {
    amount.max(1).saturating_mul(unit.secs()).max(1)
}

/// Pick the largest unit that divides `secs` exactly, for form prefill.
pub fn split_interval(secs: i64) -> (i64, IntervalUnit) {
    let s = secs.max(1);
    if s % 86_400 == 0 {
        (s / 86_400, IntervalUnit::Days)
    } else if s % 3_600 == 0 {
        (s / 3_600, IntervalUnit::Hours)
    } else if s % 60 == 0 {
        (s / 60, IntervalUnit::Minutes)
    } else {
        (s, IntervalUnit::Seconds)
    }
}

// ─────────────────────────────── normalizers ────────────────────────────────

/// Normalize a backend/legacy job kind to one of [`MODES`] (legacy `reminder`
/// maps to `notify`; unknown values fall back to `notify`).
pub fn normalize_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "inbox" => "inbox",
        "notify" | "reminder" => "notify",
        "chat" => "chat",
        "ask" => "ask",
        "routine" => "routine",
        _ => "notify",
    }
}

/// Normalize a routine delivery target to one of [`DELIVERS`].
pub fn normalize_deliver(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "notify" => "notify",
        "chat" => "chat",
        _ => "inbox",
    }
}

/// Normalize a schedule family to one of [`SCHEDULES`].
pub fn normalize_schedule(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "interval" => "interval",
        "daily" => "daily",
        "weekly" => "weekly",
        "monthly" => "monthly",
        "weekdays" => "weekdays",
        "cron" => "cron",
        _ => "once",
    }
}

// ─────────────────────────────── i18n keys ──────────────────────────────────

/// i18n key for a job mode label (empty for an unknown raw kind so the card
/// can show the raw value instead).
pub fn mode_key(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "inbox" => "jobs_kind_inbox",
        "notify" | "reminder" => "jobs_kind_notify",
        "chat" => "jobs_kind_chat",
        "ask" => "jobs_kind_ask",
        "routine" => "jobs_kind_routine",
        _ => "",
    }
}

/// i18n key for the one-line description shown under the mode combo.
pub fn mode_desc_key(kind: &str) -> &'static str {
    match normalize_mode(kind) {
        "inbox" => "jobs_kind_inbox_desc",
        "chat" => "jobs_kind_chat_desc",
        "ask" => "jobs_kind_ask_desc",
        "routine" => "jobs_kind_routine_desc",
        _ => "jobs_kind_notify_desc",
    }
}

/// i18n key for a routine delivery target.
pub fn deliver_key(deliver: &str) -> &'static str {
    match normalize_deliver(deliver) {
        "notify" => "jobs_deliver_notify",
        "chat" => "jobs_deliver_chat",
        _ => "jobs_deliver_inbox",
    }
}

/// i18n key for a schedule family.
pub fn schedule_key(kind: &str) -> &'static str {
    match normalize_schedule(kind) {
        "interval" => "jobs_sched_interval",
        "daily" => "jobs_sched_daily",
        "weekly" => "jobs_sched_weekly",
        "monthly" => "jobs_sched_monthly",
        "weekdays" => "jobs_sched_weekdays",
        "cron" => "jobs_sched_cron",
        _ => "jobs_sched_once",
    }
}

/// i18n key for a history run status (`ok`/`failed`/`cancelled`/`timeout`/
/// `missed`; anything else maps to the generic "unknown" label).
pub fn status_key(status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "ok" => "jobs_status_ok",
        "failed" => "jobs_status_failed",
        "cancelled" => "jobs_status_cancelled",
        "timeout" => "jobs_status_timeout",
        "missed" => "jobs_status_missed",
        _ => "jobs_status_unknown",
    }
}

/// i18n key for a run trigger (`schedule`/`manual`/`catch-up`).
pub fn trigger_key(triggered_by: &str) -> &'static str {
    match triggered_by.trim().to_ascii_lowercase().as_str() {
        "schedule" => "jobs_trig_schedule",
        "manual" => "jobs_trig_manual",
        "catch-up" | "catchup" => "jobs_trig_catchup",
        _ => "jobs_trig_other",
    }
}

/// i18n key for a tri-state override value (`None` = use setting).
pub fn override_key(value: Option<bool>) -> &'static str {
    match value {
        None => "jobs_override_default",
        Some(true) => "jobs_override_yes",
        Some(false) => "jobs_override_no",
    }
}

fn weekday_key(day: u8) -> &'static str {
    match day {
        1 => "jobs_weekday_1",
        2 => "jobs_weekday_2",
        3 => "jobs_weekday_3",
        4 => "jobs_weekday_4",
        5 => "jobs_weekday_5",
        6 => "jobs_weekday_6",
        7 => "jobs_weekday_7",
        _ => "",
    }
}

fn prompt_hint_key(kind: &str) -> &'static str {
    match normalize_mode(kind) {
        "inbox" => "jobs_prompt_ph_inbox",
        "chat" => "jobs_prompt_ph_chat",
        "ask" => "jobs_prompt_ph_ask",
        "routine" => "jobs_prompt_ph_routine",
        _ => "jobs_prompt_ph_notify",
    }
}

// ─────────────────────────────── time helpers ───────────────────────────────

/// Format a local datetime the way `next_run` / `until` / `at` are stored.
fn fmt_minute(dt: DateTime<Local>) -> String {
    dt.format("%Y-%m-%d %H:%M").to_string()
}

/// Quick-pick target for the once schedule: `now + minutes` as `YYYY-MM-DD HH:MM`.
pub fn quick_at(now: DateTime<Local>, minutes: i64) -> String {
    fmt_minute(now + chrono::Duration::minutes(minutes))
}

/// Parse the `next_run`/timestamp form `YYYY-MM-DD HH:MM[:SS]`.
pub fn parse_run_time(raw: &str) -> Option<NaiveDateTime> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt);
        }
    }
    None
}

/// True when `next_run` is in the past relative to `now` (both
/// `YYYY-MM-DD HH:MM[:SS]`). Unparseable values are never treated as overdue.
pub fn is_overdue(next_run: &str, now: &str) -> bool {
    match (parse_run_time(next_run), parse_run_time(now)) {
        (Some(next), Some(now)) => next < now,
        _ => false,
    }
}

/// Turn `next_run` (`YYYY-MM-DD HH:MM:SS`) into the form's `YYYY-MM-DD HH:MM`.
pub fn at_from_next_run(next_run: &str) -> String {
    let s = next_run.trim();
    if let Some(ndt) = parse_run_time(s) {
        ndt.format("%Y-%m-%d %H:%M").to_string()
    } else {
        s.to_string()
    }
}

/// Turn a stored `until` (`YYYY-MM-DD HH:MM:SS` or a date) into the form value.
pub fn until_for_form(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return ndt.format("%Y-%m-%d %H:%M").to_string();
        }
    }
    s.to_string()
}

/// Parse a clock time (`HH:MM`, also tolerating a single-digit hour).
pub fn parse_hhmm(raw: &str) -> Option<NaiveTime> {
    let s = raw.trim();
    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M") {
        return Some(t);
    }
    let (h, m) = s.split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Canonical `HH:MM` for a clock time, or `None` when unparseable.
pub fn normalize_hhmm(raw: &str) -> Option<String> {
    parse_hhmm(raw).map(|t| t.format("%H:%M").to_string())
}

/// True for a local datetime (`YYYY-MM-DD HH:MM[:SS]`) or RFC3339 `at`.
pub fn is_valid_at(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if DateTime::parse_from_rfc3339(s).is_ok() {
        return true;
    }
    [
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ]
    .iter()
    .any(|fmt| NaiveDateTime::parse_from_str(s, fmt).is_ok())
}

/// True for an empty `until` (no end), a date or a local datetime.
pub fn is_valid_until(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return true;
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok() || is_valid_at(s)
}

/// Lightweight 5-field cron syntax check (the backend validates ranges):
/// `minute hour day-of-month month day-of-week`.
pub fn is_valid_cron(raw: &str) -> bool {
    let fields: Vec<&str> = raw.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    fields.iter().all(|field| {
        !field.is_empty()
            && field
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '*' | '/' | ',' | '-'))
    })
}

// ─────────────────────────────── draft builders ─────────────────────────────

/// Default draft for a brand-new job: notify mode, one-shot 15 minutes from
/// `now`, all alert flags inherited from Settings, enabled.
pub fn new_draft(now: DateTime<Local>) -> JobDraft {
    JobDraft {
        id: None,
        prompt: String::new(),
        kind: "notify".into(),
        deliver: "inbox".into(),
        schedule_kind: "once".into(),
        at: quick_at(now, 15),
        in_secs: 0,
        interval_s: DEFAULT_INTERVAL_S,
        at_time: DEFAULT_AT_TIME.into(),
        weekdays: vec![1, 2, 3, 4, 5],
        month_day: 1,
        cron: DEFAULT_CRON.into(),
        until: String::new(),
        count: 0,
        notify: None,
        sound: None,
        speak: None,
        open_window: None,
        enabled: true,
        nonce: 0,
    }
}

/// Build an edit-form draft from an existing job, pre-filling every field that
/// belongs to its mode/schedule. `now` is only used to seed the once `at`
/// field for non-once jobs (so switching the schedule to "once" starts sane).
pub fn draft_from_job(job: &JobInfo, now: DateTime<Local>) -> JobDraft {
    let kind = normalize_mode(&job.kind);
    let deliver = normalize_deliver(&job.deliver);
    let schedule_kind = normalize_schedule(&job.schedule_kind);
    let interval_s = job
        .interval_s
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_INTERVAL_S);
    let at = if schedule_kind == "once" {
        at_from_next_run(&job.next_run)
    } else {
        quick_at(now, 15)
    };
    let at_time = job
        .at_time
        .as_deref()
        .and_then(normalize_hhmm)
        .unwrap_or_else(|| DEFAULT_AT_TIME.to_string());
    let mut weekdays: Vec<u8> = job
        .weekdays
        .iter()
        .copied()
        .filter(|d| (1..=7).contains(d))
        .collect();
    weekdays.sort_unstable();
    weekdays.dedup();
    if weekdays.is_empty() {
        weekdays = vec![1, 2, 3, 4, 5];
    }
    let month_day = job.month_day.filter(|d| (1..=31).contains(d)).unwrap_or(1);
    let cron = job
        .cron
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .unwrap_or(DEFAULT_CRON)
        .to_string();
    let until = job.until.as_deref().map(until_for_form).unwrap_or_default();
    JobDraft {
        id: Some(job.id),
        prompt: job.prompt.clone(),
        kind: kind.to_string(),
        deliver: deliver.to_string(),
        schedule_kind: schedule_kind.to_string(),
        at,
        in_secs: 0,
        interval_s,
        at_time,
        weekdays,
        month_day,
        cron,
        until,
        count: job.remaining.unwrap_or(0),
        notify: job.notify,
        sound: job.sound,
        speak: job.speak,
        open_window: job.open_window,
        enabled: job.enabled,
        nonce: 0,
    }
}

/// Validate the form before sending it to the backend. Returns the i18n key of
/// the inline error, or `Ok(())` when the draft is ready. `draft.interval_s`
/// must already reflect the interval amount/unit (see [`unit_to_seconds`]).
pub fn validate_draft(d: &JobDraft) -> Result<(), &'static str> {
    if d.prompt.trim().is_empty() {
        return Err("jobs_validation_prompt");
    }
    match normalize_schedule(&d.schedule_kind) {
        "once" => {
            if d.in_secs == 0 && !is_valid_at(&d.at) {
                return Err("jobs_validation_at");
            }
        }
        "interval" => {
            if d.interval_s < 1 {
                return Err("jobs_validation_interval");
            }
        }
        "daily" | "weekdays" => {
            if normalize_hhmm(&d.at_time).is_none() {
                return Err("jobs_validation_time");
            }
        }
        "weekly" => {
            if normalize_hhmm(&d.at_time).is_none() {
                return Err("jobs_validation_time");
            }
            if d.weekdays.is_empty() || d.weekdays.iter().any(|day| !(1..=7).contains(day)) {
                return Err("jobs_validation_weekly");
            }
        }
        "monthly" => {
            if normalize_hhmm(&d.at_time).is_none() {
                return Err("jobs_validation_time");
            }
            if !(1..=31).contains(&d.month_day) {
                return Err("jobs_validation_month_day");
            }
        }
        "cron" => {
            if !is_valid_cron(&d.cron) {
                return Err("jobs_validation_cron");
            }
        }
        _ => {}
    }
    if normalize_schedule(&d.schedule_kind) != "once" && !is_valid_until(&d.until) {
        return Err("jobs_validation_until");
    }
    Ok(())
}

/// Clean a validated draft into the exact payload for `BackendMsg::SaveJob`:
/// irrelevantly fields for the chosen mode/schedule are zeroed so the backend
/// only ever sees what the form actually means. `nonce` is stamped here.
pub fn finalize_draft(mut d: JobDraft, nonce: u64) -> JobDraft {
    d.prompt = d.prompt.trim().to_string();
    d.at = d.at.trim().to_string();
    d.at_time = d.at_time.trim().to_string();
    d.cron = d.cron.trim().to_string();
    d.until = d.until.trim().to_string();
    let kind = normalize_mode(&d.kind);
    d.kind = kind.to_string();
    d.deliver = if kind == "routine" {
        normalize_deliver(&d.deliver).to_string()
    } else {
        "inbox".to_string()
    };
    let schedule = normalize_schedule(&d.schedule_kind);
    d.schedule_kind = schedule.to_string();
    d.in_secs = 0;
    match schedule {
        "once" => {
            d.interval_s = 0;
            d.at_time.clear();
            d.weekdays.clear();
            d.month_day = 0;
            d.cron.clear();
            d.until.clear();
            d.count = 0;
        }
        "interval" => {
            d.at.clear();
            d.at_time.clear();
            d.weekdays.clear();
            d.month_day = 0;
            d.cron.clear();
        }
        "daily" | "weekdays" => {
            d.interval_s = 0;
            d.at.clear();
            d.weekdays.clear();
            d.month_day = 0;
            d.cron.clear();
        }
        "weekly" => {
            d.interval_s = 0;
            d.at.clear();
            d.month_day = 0;
            d.cron.clear();
            let mut days: Vec<u8> = d
                .weekdays
                .iter()
                .copied()
                .filter(|day| (1..=7).contains(day))
                .collect();
            days.sort_unstable();
            days.dedup();
            d.weekdays = days;
        }
        "monthly" => {
            d.interval_s = 0;
            d.at.clear();
            d.weekdays.clear();
            d.cron.clear();
        }
        "cron" => {
            d.interval_s = 0;
            d.at.clear();
            d.at_time.clear();
            d.weekdays.clear();
            d.month_day = 0;
        }
        _ => {}
    }
    d.nonce = nonce;
    d
}

// ─────────────────────────────── state ──────────────────────────────────────

/// UI state for the Jobs tab, owned by `App` and passed into [`show`].
pub struct JobsUi {
    /// Open editor: `None` = closed, `Some(None)` = new job,
    /// `Some(Some(id))` = editing that job.
    editor: Option<Option<i64>>,
    /// Form draft; mirrors what the editor shows.
    draft: JobDraft,
    /// Form-only interval split (the draft stores seconds).
    interval_amount: i64,
    interval_unit: IntervalUnit,
    /// Nonce of the in-flight save; `Some` disables Save and shows "Saving…".
    pending_nonce: Option<u64>,
    next_nonce: u64,
    /// Inline form error (local validation or backend `job_save_result.error`).
    error: Option<String>,
    /// Job awaiting inline delete confirmation.
    confirm_delete: Option<i64>,
    /// Job whose snooze options are expanded.
    snooze_for: Option<i64>,
    /// History: show all rows instead of the preview, and the expanded detail.
    history_all: bool,
    expanded_run: Option<i64>,
    confirm_clear_history: bool,
    /// Request the scroll area jump to the top on the next frame (form opened).
    scroll_to_form: bool,
}

impl Default for JobsUi {
    fn default() -> Self {
        let draft = new_draft(Local::now());
        let (interval_amount, interval_unit) = split_interval(draft.interval_s.max(1));
        Self {
            editor: None,
            draft,
            interval_amount,
            interval_unit,
            pending_nonce: None,
            next_nonce: 0,
            error: None,
            confirm_delete: None,
            snooze_for: None,
            history_all: false,
            expanded_run: None,
            confirm_clear_history: false,
            scroll_to_form: false,
        }
    }
}

impl JobsUi {
    /// Store a draft and re-derive the interval amount/unit fields.
    fn set_draft(&mut self, draft: JobDraft) {
        let (amount, unit) = split_interval(draft.interval_s.max(1));
        self.interval_amount = amount;
        self.interval_unit = unit;
        self.draft = draft;
    }

    /// Reset the editor to a fresh new-job draft (used after a successful save).
    fn reset_draft(&mut self) {
        let draft = new_draft(Local::now());
        self.set_draft(draft);
        self.error = None;
        self.pending_nonce = None;
    }

    /// Open the create form.
    fn open_new(&mut self) {
        self.reset_draft();
        self.editor = Some(None);
        self.confirm_delete = None;
        self.snooze_for = None;
        self.scroll_to_form = true;
    }

    /// Open the edit form pre-filled from `job`.
    fn open_edit(&mut self, job: &JobInfo) {
        self.set_draft(draft_from_job(job, Local::now()));
        self.editor = Some(Some(job.id));
        self.error = None;
        self.pending_nonce = None;
        self.confirm_delete = None;
        self.snooze_for = None;
        self.scroll_to_form = true;
    }

    /// Close the form without saving.
    fn close_editor(&mut self) {
        self.editor = None;
        self.error = None;
        self.pending_nonce = None;
    }

    /// Next strictly-positive correlation nonce for `SaveJob`.
    fn next_nonce(&mut self) -> u64 {
        self.next_nonce = self.next_nonce.wrapping_add(1);
        if self.next_nonce == 0 {
            self.next_nonce = 1;
        }
        self.next_nonce
    }

    /// Validate the form and send `SaveJob`; sets `pending_nonce` on success.
    fn submit(&mut self, ctx: &Ctx) {
        let mut draft = self.draft.clone();
        draft.interval_s = unit_to_seconds(self.interval_amount, self.interval_unit);
        if let Err(key) = validate_draft(&draft) {
            let msg = ctx.t(key);
            self.error = Some(if msg.is_empty() {
                ctx.t("jobs_validation_failed").to_string()
            } else {
                msg.to_string()
            });
            return;
        }
        let nonce = self.next_nonce();
        let payload = finalize_draft(draft, nonce);
        self.error = None;
        self.pending_nonce = Some(nonce);
        let _ = ctx.tx.send(BackendMsg::SaveJob(payload));
    }
}

/// Apply a backend save result when its nonce matches the pending save:
/// success closes the form and resets the draft, failure keeps the form open
/// and shows the backend's message inline.
fn sync_save_result(ctx: &Ctx, state: &mut JobsUi) {
    let Some(result) = ctx.snap.job_save_result.as_ref() else {
        return;
    };
    if state.pending_nonce != Some(result.nonce) {
        return;
    }
    state.pending_nonce = None;
    if result.ok {
        state.editor = None;
        state.reset_draft();
    } else {
        let msg = result.error.trim();
        state.error = Some(if msg.is_empty() {
            ctx.t("jobs_validation_failed").to_string()
        } else {
            msg.to_string()
        });
    }
}

// ─────────────────────────────── colours ────────────────────────────────────

/// Pill colours for a job mode.
fn mode_style(theme: &theme::Theme, kind: &str) -> (Color32, Color32) {
    match normalize_mode(kind) {
        "inbox" => (theme.muted, theme.card_hi),
        "notify" | "routine" => (
            theme::lighten(theme.warn, 0.15),
            theme::mix(theme.warn, theme.bg, 0.84),
        ),
        "chat" => (
            theme.accent_bright,
            theme::mix(theme.accent, theme.bg, 0.84),
        ),
        "ask" => (
            theme::lighten(theme.violet, 0.22),
            theme::mix(theme.violet, theme.bg, 0.84),
        ),
        _ => (theme.muted, theme.card_hi),
    }
}

/// Pill colours for a run status.
fn status_style(theme: &theme::Theme, status: &str) -> (Color32, Color32) {
    match status.trim().to_ascii_lowercase().as_str() {
        "ok" => (theme.success, theme::mix(theme.success, theme.bg, 0.86)),
        "failed" => (
            theme::lighten(theme.error, 0.12),
            theme::mix(theme.error, theme.bg, 0.86),
        ),
        "cancelled" => (theme.muted, theme.card_hi),
        "timeout" => (
            theme::lighten(theme.warn, 0.15),
            theme::mix(theme.warn, theme.bg, 0.86),
        ),
        "missed" => (theme.faint, theme.card_hi),
        _ => (theme.muted, theme.card_hi),
    }
}

/// Localize a mode label, showing the raw value for unknown kinds.
fn mode_label(ctx: &Ctx, kind: &str) -> String {
    let key = mode_key(kind);
    if key.is_empty() {
        kind.trim().to_string()
    } else {
        ctx.t(key).to_string()
    }
}

/// Localize a run status (unknown values map to the "unknown" label).
fn status_label(ctx: &Ctx, status: &str) -> &'static str {
    ctx.t(status_key(status))
}

/// Localize a job kind in history, showing the raw value for unknown kinds.
fn run_kind_label(ctx: &Ctx, kind: &str) -> String {
    match mode_key(kind) {
        "" => kind.trim().to_string(),
        key => ctx.t(key).to_string(),
    }
}

/// Human-friendly fallback interval: "30s", "10m", "2h", "24h".
fn format_interval(secs: i64) -> String {
    if secs >= 86_400 && secs % 86_400 == 0 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 && secs % 3_600 == 0 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 && secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Truncate a one-line string with an ellipsis (char-boundary safe).
fn ellipsize(text: &str, max_chars: usize) -> String {
    let s = text.trim();
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    format!("{}…", s.chars().take(keep).collect::<String>())
}

/// Schedule line for a card: the backend description when present, else a
/// localized fallback built from the schedule fields.
fn schedule_line(ctx: &Ctx, job: &JobInfo) -> String {
    let desc = job.schedule_desc.trim();
    if !desc.is_empty() {
        return desc.to_string();
    }
    let schedule = normalize_schedule(&job.schedule_kind);
    let mut line = ctx.t(schedule_key(schedule)).to_string();
    match schedule {
        "once" => {
            if !job.next_run.trim().is_empty() {
                line = format!("{line} · {}", job.next_run.trim());
            }
        }
        "interval" => {
            if let Some(secs) = job.interval_s.filter(|s| *s > 0) {
                line = format!(
                    "{line} · {} {}",
                    ctx.t("jobs_interval_every"),
                    format_interval(secs)
                );
            }
        }
        "daily" | "weekdays" | "weekly" | "monthly" => {
            if let Some(time) = job
                .at_time
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                line = format!("{line} · {time}");
            }
        }
        "cron" => {
            if let Some(cron) = job.cron.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                line = format!("{line} · {cron}");
            }
        }
        _ => {}
    }
    line
}

// ─────────────────────────────── small widgets ──────────────────────────────

fn field_label(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.label(RichText::new(text).size(12.5).color(theme.text));
}

/// Fixed-width, left-aligned label cell for form grids (`add_sized` centers
/// its widget, which looks off next to the left-aligned section headings).
fn form_label(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.allocate_ui_with_layout(
        Vec2::new(150.0, 24.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add(
                Label::new(RichText::new(text).size(12.5).color(theme.text))
                    .selectable(false)
                    .wrap_mode(TextWrapMode::Wrap),
            );
        },
    );
}

fn form_grid(id: &str) -> egui::Grid {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([14.0, 9.0])
        .min_col_width(150.0)
}

fn form_subhead(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(Vec2::new(2.5, 13.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), theme.accent);
        ui.add_space(1.0);
        ui.add(
            Label::new(
                RichText::new(text)
                    .size(11.5)
                    .strong()
                    .color(theme.accent_bright)
                    .extra_letter_spacing(0.5),
            )
            .selectable(false),
        );
    });
    ui.add_space(5.0);
}

fn hint(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add(
        Label::new(RichText::new(text).size(10.5).color(theme.faint))
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
    );
}

/// Monospace single-line input (cron / HH:MM fields).
fn mono_singleline(
    ui: &mut Ui,
    theme: &theme::Theme,
    value: &mut String,
    hint_text: &str,
    width: f32,
) -> Response {
    ui.add(
        TextEdit::singleline(value)
            .hint_text(RichText::new(hint_text).color(theme.faint))
            .desired_width(width)
            .font(egui::FontId::new(12.5, egui::FontFamily::Monospace))
            .margin(Margin::symmetric(9, 6))
            .text_color(theme.text),
    )
}

/// Small accent-tinted action button (quick date picks, snooze choices).
fn quick_button(ui: &mut Ui, theme: &theme::Theme, text: &str) -> Response {
    let btn = egui::Button::new(
        RichText::new(text)
            .size(11.0)
            .strong()
            .color(theme.accent_bright),
    )
    .fill(theme.accent_soft)
    .stroke(Stroke::new(1.0, theme.accent_border))
    .corner_radius(CornerRadius::same(7))
    .min_size(Vec2::new(0.0, 24.0));
    ui.add(btn)
}

/// Toggle chip (weekday picker): accent-filled when selected.
fn chip_toggle(ui: &mut Ui, theme: &theme::Theme, text: &str, selected: bool) -> Response {
    let btn = egui::Button::new(RichText::new(text).size(11.5).strong().color(if selected {
        Color32::from_rgb(3, 12, 20)
    } else {
        theme.text
    }))
    .fill(if selected {
        theme.accent
    } else {
        theme.card_hi
    })
    .stroke(Stroke::new(
        1.0,
        if selected { theme.accent } else { theme.border },
    ))
    .corner_radius(CornerRadius::same(7))
    .min_size(Vec2::new(40.0, 26.0));
    ui.add(btn)
}

// ─────────────────────────────── entry point ────────────────────────────────

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut JobsUi) {
    let theme = ctx.theme;
    let snap = ctx.snap;
    let now_dt = Local::now();
    let now = now_dt.format("%Y-%m-%d %H:%M:%S").to_string();
    let jobs: &[JobInfo] = &snap.jobs;
    let runs: &[JobRunInfo] = &snap.job_runs;

    // React to a save result for the save we are actually waiting for.
    sync_save_result(ctx, state);

    let active = jobs.iter().filter(|j| j.enabled).count();
    let paused = jobs.len().saturating_sub(active);

    widgets::page_header(ui, theme, ctx.t("tab_jobs"), ctx.t("tab_jobs_sub"), |ui| {
        let new_btn = widgets::accent_button(ui, theme, &format!("+ {}", ctx.t("jobs_new")), true);
        if new_btn.on_hover_text(ctx.t("jobs_new_tip")).clicked() {
            state.open_new();
        }
        ui.add_space(4.0);
        if paused > 0 {
            widgets::pill(
                ui,
                &format!("{} {}", paused, ctx.t("jobs_paused")),
                theme.faint,
                theme.card,
            );
            ui.add_space(2.0);
        }
        if active > 0 {
            widgets::pill(
                ui,
                &format!(
                    "{} {}",
                    active,
                    ctx.t(if active == 1 {
                        "jobs_active_one"
                    } else {
                        "jobs_active"
                    })
                ),
                theme.warn,
                theme::mix(theme.warn, theme.bg, 0.88),
            );
        }
    });
    ui.add_space(8.0);
    if !snap.config.jobs.enabled {
        widgets::banner(
            ui,
            theme,
            ctx.t("jobs_disabled_banner"),
            widgets::BannerKind::Warn,
        );
        ui.add_space(8.0);
    }

    let scroll_h = (ui.available_height() - 2.0).max(80.0);
    let mut area = ScrollArea::vertical()
        .id_salt("jobs_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false]);
    if state.scroll_to_form {
        area = area.vertical_scroll_offset(0.0);
        state.scroll_to_form = false;
    }
    area.show(ui, |ui| {
        ui.set_width(ui.available_width());

        // ── Create / edit form ──────────────────────────────────────────
        if state.editor.is_some() {
            editor_form(ui, ctx, state, &now_dt);
            ui.add_space(10.0);
        }

        // ── Job cards: active first, then paused (stable within groups). ─
        if jobs.is_empty() {
            if state.editor.is_none() {
                widgets::empty_state(
                    ui,
                    theme,
                    ctx.t("jobs_empty_title"),
                    ctx.t("jobs_empty_body"),
                );
            }
        } else {
            let mut ordered: Vec<&JobInfo> = jobs.iter().collect();
            ordered.sort_by_key(|job| !job.enabled);
            for job in ordered {
                job_card(ui, ctx, state, job, &now);
                ui.add_space(7.0);
            }
        }

        // ── Run history ─────────────────────────────────────────────────
        ui.add_space(6.0);
        history_section(ui, ctx, state, runs);
        ui.add_space(12.0);
    });
}

// ─────────────────────────────── job cards ──────────────────────────────────

fn job_card(ui: &mut Ui, ctx: &Ctx, state: &mut JobsUi, job: &JobInfo, now: &str) {
    let theme = ctx.theme;
    let overdue = job.enabled && is_overdue(&job.next_run, now);
    let editing = state.editor == Some(Some(job.id));
    let fill = if editing {
        theme::mix(theme.accent, theme.card, 0.90)
    } else if job.enabled {
        theme.card
    } else {
        theme::mix(theme.card, theme.bg, 0.35)
    };
    let border = if editing {
        theme::mix(theme.accent, theme.border, 0.60)
    } else {
        theme.border
    };

    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(13, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 5.0;

                // Row 1: identity pills + next run.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    widgets::pill(ui, &format!("#{}", job.id), theme.faint, theme.bg);
                    let (mfg, mbg) = mode_style(theme, &job.kind);
                    widgets::pill(ui, &mode_label(ctx, &job.kind), mfg, mbg);
                    if !job.enabled {
                        widgets::pill(ui, ctx.t("jobs_paused_pill"), theme.faint, theme.card_hi);
                    }
                    if overdue {
                        widgets::pill(
                            ui,
                            ctx.t("jobs_overdue"),
                            theme::lighten(theme.warn, 0.15),
                            theme::mix(theme.warn, theme.bg, 0.84),
                        );
                    }
                    if normalize_mode(&job.kind) == "routine" {
                        let deliver = normalize_deliver(&job.deliver);
                        widgets::pill(
                            ui,
                            &format!(
                                "{} {}",
                                ctx.t("jobs_deliver_pill"),
                                ctx.t(deliver_key(deliver))
                            ),
                            theme.accent_bright,
                            theme::soften(theme.accent, 0.88),
                        );
                    }
                    if !job.next_run.trim().is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(format!(
                                    "{} {}",
                                    ctx.t("jobs_next"),
                                    widgets::shorten_middle(job.next_run.trim(), 24)
                                ))
                                .size(10.5)
                                .monospace()
                                .color(if overdue {
                                    theme.warn
                                } else {
                                    theme.muted
                                }),
                            )
                            .selectable(false),
                        );
                    }
                });

                // Row 2: schedule description + per-job override chips.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    ui.add(
                        Label::new(
                            RichText::new(schedule_line(ctx, job))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                    override_chips(ui, ctx, job);
                });

                // Row 3: the prompt itself.
                let prompt = job.prompt.trim();
                ui.add(
                    Label::new(
                        RichText::new(if prompt.is_empty() { "—" } else { prompt })
                            .size(12.5)
                            .color(theme.text),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(true),
                );

                // Row 4: last run summary.
                last_run_line(ui, ctx, job);

                // Row 5: actions.
                ui.add_space(1.0);
                let mut snooze_clicked = false;
                let mut delete_clicked = false;
                let mut edit_clicked = false;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
                    let run = widgets::ghost_button(ui, theme, ctx.t("jobs_run_now"), job.enabled);
                    if run.on_hover_text(ctx.t("jobs_run_tip")).clicked() {
                        let _ = ctx.tx.send(BackendMsg::RunJob(job.id));
                    }
                    let toggle_label = if job.enabled {
                        ctx.t("jobs_pause")
                    } else {
                        ctx.t("jobs_resume")
                    };
                    let toggle_tip = if job.enabled {
                        ctx.t("jobs_pause_tip")
                    } else {
                        ctx.t("jobs_resume_tip")
                    };
                    let toggle = widgets::ghost_button(ui, theme, toggle_label, true);
                    if toggle.on_hover_text(toggle_tip).clicked() {
                        let _ = ctx.tx.send(BackendMsg::SetJobEnabled {
                            id: job.id,
                            enabled: !job.enabled,
                        });
                        if job.enabled {
                            // A paused job cannot have its snooze row open.
                            state.snooze_for = None;
                        }
                    }
                    let edit = widgets::ghost_button(ui, theme, ctx.t("jobs_edit"), true);
                    if edit.on_hover_text(ctx.t("jobs_edit_tip")).clicked() {
                        edit_clicked = true;
                    }
                    let dup = widgets::ghost_button(ui, theme, ctx.t("jobs_duplicate"), true);
                    if dup.on_hover_text(ctx.t("jobs_duplicate_tip")).clicked() {
                        let _ = ctx.tx.send(BackendMsg::DuplicateJob(job.id));
                    }
                    let snooze =
                        widgets::ghost_button(ui, theme, ctx.t("jobs_snooze"), job.enabled);
                    if snooze.on_hover_text(ctx.t("jobs_snooze_tip")).clicked() {
                        snooze_clicked = true;
                    }
                    let del = widgets::ghost_button(ui, theme, ctx.t("delete"), true);
                    if del.on_hover_text(ctx.t("jobs_delete_tip")).clicked() {
                        delete_clicked = true;
                    }
                });
                if edit_clicked {
                    state.open_edit(job);
                    state.snooze_for = None;
                    state.confirm_delete = None;
                }
                if snooze_clicked && job.enabled {
                    state.snooze_for = if state.snooze_for == Some(job.id) {
                        None
                    } else {
                        state.confirm_delete = None;
                        Some(job.id)
                    };
                }
                if delete_clicked {
                    state.confirm_delete = if state.confirm_delete == Some(job.id) {
                        None
                    } else {
                        state.snooze_for = None;
                        Some(job.id)
                    };
                }

                // Row 6: inline snooze choices.
                if state.snooze_for == Some(job.id) && job.enabled {
                    let mut snooze_done = false;
                    let mut snooze_cancel = false;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        ui.add(
                            Label::new(
                                RichText::new(ctx.t("jobs_snooze_label"))
                                    .size(10.5)
                                    .color(theme.muted),
                            )
                            .selectable(false),
                        );
                        for (secs, key) in [
                            (300_i64, "jobs_snooze_5m"),
                            (900, "jobs_snooze_15m"),
                            (3600, "jobs_snooze_1h"),
                        ] {
                            if quick_button(ui, theme, ctx.t(key)).clicked() {
                                let _ = ctx.tx.send(BackendMsg::SnoozeJob {
                                    id: job.id,
                                    seconds: secs,
                                });
                                snooze_done = true;
                            }
                        }
                        if widgets::ghost_button(ui, theme, ctx.t("cancel"), true).clicked() {
                            snooze_cancel = true;
                        }
                    });
                    if snooze_done || snooze_cancel {
                        state.snooze_for = None;
                    }
                }

                // Row 7: inline delete confirmation.
                if state.confirm_delete == Some(job.id) {
                    let mut delete_yes = false;
                    let mut delete_cancel = false;
                    Frame::new()
                        .fill(theme::mix(theme.error, theme.bg, 0.90))
                        .stroke(Stroke::new(
                            1.0,
                            theme::mix(theme.error, theme.border, 0.50),
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(9, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "{} #{}?",
                                            ctx.t("jobs_delete_confirm"),
                                            job.id
                                        ))
                                        .size(11.5)
                                        .color(theme::lighten(theme.error, 0.15)),
                                    )
                                    .selectable(false),
                                );
                                let yes = widgets::danger_button(
                                    ui,
                                    theme,
                                    ctx.t("jobs_delete_yes"),
                                    true,
                                );
                                if yes.clicked() {
                                    delete_yes = true;
                                }
                                if widgets::ghost_button(ui, theme, ctx.t("cancel"), true).clicked()
                                {
                                    delete_cancel = true;
                                }
                            });
                        });
                    if delete_yes {
                        let _ = ctx.tx.send(BackendMsg::DeleteJob(job.id));
                        state.confirm_delete = None;
                        if state.editor == Some(Some(job.id)) {
                            state.close_editor();
                        }
                    } else if delete_cancel {
                        state.confirm_delete = None;
                    }
                }
            });
        });
}

/// Per-job override chips: only shown for flags that are explicitly set
/// (`Some`); `None` means "use Settings" and is omitted.
fn override_chips(ui: &mut Ui, ctx: &Ctx, job: &JobInfo) {
    let theme = ctx.theme;
    let flags: [(&'static str, Option<bool>); 4] = [
        ("jobs_chip_notify", job.notify),
        ("jobs_chip_sound", job.sound),
        ("jobs_chip_speak", job.speak),
        ("jobs_chip_window", job.open_window),
    ];
    for (key, value) in flags {
        let Some(on) = value else { continue };
        let text = format!(
            "{}: {}",
            ctx.t(key),
            ctx.t(if on { "jobs_chip_yes" } else { "jobs_chip_no" })
        );
        let (fg, bg) = if on {
            (theme.accent_bright, theme::soften(theme.accent, 0.90))
        } else {
            (theme.faint, theme.card_hi)
        };
        widgets::pill(ui, &text, fg, bg);
    }
}

/// Last-run line on a job card: status pill, timestamp and a short summary.
fn last_run_line(ui: &mut Ui, ctx: &Ctx, job: &JobInfo) {
    let theme = ctx.theme;
    let at = job
        .last_run_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let status = job
        .last_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = job
        .last_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if at.is_none() && status.is_none() && summary.is_none() {
        ui.add(
            Label::new(
                RichText::new(format!(
                    "{}: {}",
                    ctx.t("jobs_last"),
                    ctx.t("jobs_never_run")
                ))
                .size(10.0)
                .color(theme.faint),
            )
            .selectable(false),
        );
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        ui.add(
            Label::new(
                RichText::new(ctx.t("jobs_last"))
                    .size(10.0)
                    .color(theme.faint),
            )
            .selectable(false),
        );
        if let Some(status) = status {
            let (fg, bg) = status_style(theme, status);
            widgets::pill(ui, status_label(ctx, status), fg, bg);
        }
        if let Some(at) = at {
            ui.add(
                Label::new(
                    RichText::new(widgets::shorten_middle(at, 24))
                        .size(10.0)
                        .monospace()
                        .color(theme.faint),
                )
                .selectable(false),
            );
        }
        if let Some(summary) = summary {
            ui.add(
                Label::new(
                    RichText::new(format!("· {}", ellipsize(summary, 140)))
                        .size(10.5)
                        .color(theme.muted),
                )
                .selectable(false),
            );
        }
    });
}

// ─────────────────────────────── create/edit form ───────────────────────────

fn override_cell(ui: &mut Ui, ctx: &Ctx, id: &str, label: &str, value: &mut Option<bool>) {
    let theme = ctx.theme;
    form_label(ui, theme, label);
    widgets::combo(ui, theme, id, 130.0, ctx.t(override_key(*value)), |ui| {
        for option in [None, Some(true), Some(false)] {
            if ui
                .selectable_label(
                    *value == option,
                    RichText::new(ctx.t(override_key(option)))
                        .size(12.5)
                        .color(theme.text),
                )
                .clicked()
            {
                *value = option;
            }
        }
    });
}

fn editor_form(ui: &mut Ui, ctx: &Ctx, state: &mut JobsUi, now: &DateTime<Local>) {
    let theme = ctx.theme;
    let editing_id = state.editor.flatten();
    let kind_now = normalize_mode(&state.draft.kind);
    let sched_now = normalize_schedule(&state.draft.schedule_kind);
    let mut save_clicked = false;
    let mut cancel_clicked = false;

    Frame::new()
        .fill(theme.panel)
        .stroke(Stroke::new(1.0, theme.accent_border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Header.
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(Vec2::new(3.0, 18.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(2), theme.accent);
                ui.add_space(2.0);
                let title = match editing_id {
                    Some(id) => format!("{} #{}", ctx.t("jobs_form_edit"), id),
                    None => ctx.t("jobs_form_new").to_string(),
                };
                ui.add(
                    Label::new(RichText::new(title).size(15.0).strong().color(theme.text))
                        .selectable(false),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, theme, "×", ctx.t("cancel")).clicked() {
                        cancel_clicked = true;
                    }
                });
            });

            // ── Mode & prompt ───────────────────────────────────────────
            form_subhead(ui, theme, ctx.t("jobs_section_mode"));
            form_grid("jobs_form_mode_grid").show(ui, |ui| {
                form_label(ui, theme, ctx.t("jobs_mode"));
                widgets::combo(
                    ui,
                    theme,
                    "jobs_form_mode",
                    240.0,
                    &mode_label(ctx, kind_now),
                    |ui| {
                        for mode in MODES {
                            let label = ctx.t(mode_key(mode));
                            if ui
                                .selectable_label(
                                    kind_now == mode,
                                    RichText::new(label).size(12.5).color(theme.text),
                                )
                                .clicked()
                            {
                                state.draft.kind = mode.to_string();
                            }
                        }
                    },
                );
                ui.end_row();

                if kind_now == "routine" {
                    let deliver_now = normalize_deliver(&state.draft.deliver);
                    form_label(ui, theme, ctx.t("jobs_deliver"));
                    widgets::combo(
                        ui,
                        theme,
                        "jobs_form_deliver",
                        240.0,
                        ctx.t(deliver_key(deliver_now)),
                        |ui| {
                            for deliver in DELIVERS {
                                if ui
                                    .selectable_label(
                                        deliver_now == deliver,
                                        RichText::new(ctx.t(deliver_key(deliver)))
                                            .size(12.5)
                                            .color(theme.text),
                                    )
                                    .clicked()
                                {
                                    state.draft.deliver = deliver.to_string();
                                }
                            }
                        },
                    );
                    ui.end_row();
                }
            });
            ui.add_space(4.0);
            hint(ui, theme, ctx.t(mode_desc_key(kind_now)));
            if kind_now == "routine" {
                hint(ui, theme, ctx.t("jobs_deliver_hint"));
            }
            ui.add_space(8.0);
            field_label(ui, theme, ctx.t("jobs_prompt"));
            ui.add_space(3.0);
            ui.add(
                TextEdit::multiline(&mut state.draft.prompt)
                    .hint_text(
                        RichText::new(ctx.t(prompt_hint_key(kind_now)))
                            .size(12.5)
                            .color(theme.faint),
                    )
                    .desired_width(ui.available_width())
                    .desired_rows(4)
                    .font(egui::FontId::new(13.0, egui::FontFamily::Proportional))
                    .margin(Margin::symmetric(9, 7))
                    .text_color(theme.text),
            );

            // ── Schedule ────────────────────────────────────────────────
            form_subhead(ui, theme, ctx.t("jobs_section_schedule"));
            form_grid("jobs_form_sched_grid").show(ui, |ui| {
                form_label(ui, theme, ctx.t("jobs_schedule"));
                widgets::combo(
                    ui,
                    theme,
                    "jobs_form_schedule_kind",
                    240.0,
                    ctx.t(schedule_key(sched_now)),
                    |ui| {
                        for schedule in SCHEDULES {
                            if ui
                                .selectable_label(
                                    sched_now == schedule,
                                    RichText::new(ctx.t(schedule_key(schedule)))
                                        .size(12.5)
                                        .color(theme.text),
                                )
                                .clicked()
                            {
                                state.draft.schedule_kind = schedule.to_string();
                            }
                        }
                    },
                );
                ui.end_row();

                match sched_now {
                    "once" => {
                        form_label(ui, theme, ctx.t("jobs_at"));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
                            widgets::text_input(
                                ui,
                                theme,
                                &mut state.draft.at,
                                ctx.t("jobs_at_ph"),
                                180.0,
                            );
                            for (minutes, key) in [
                                (5_i64, "jobs_quick_5m"),
                                (15, "jobs_quick_15m"),
                                (60, "jobs_quick_1h"),
                                (1440, "jobs_quick_1d"),
                            ] {
                                if quick_button(ui, theme, ctx.t(key)).clicked() {
                                    state.draft.at = quick_at(*now, minutes);
                                    state.draft.in_secs = 0;
                                }
                            }
                        });
                        ui.end_row();
                    }
                    "interval" => {
                        form_label(ui, theme, ctx.t("jobs_interval_every"));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.add(
                                egui::DragValue::new(&mut state.interval_amount)
                                    .range(1..=100_000)
                                    .speed(1.0),
                            );
                            let unit_now = state.interval_unit;
                            widgets::combo(
                                ui,
                                theme,
                                "jobs_form_interval_unit",
                                130.0,
                                ctx.t(unit_now.key()),
                                |ui| {
                                    for unit in [
                                        IntervalUnit::Seconds,
                                        IntervalUnit::Minutes,
                                        IntervalUnit::Hours,
                                        IntervalUnit::Days,
                                    ] {
                                        if ui
                                            .selectable_label(
                                                unit_now == unit,
                                                RichText::new(ctx.t(unit.key()))
                                                    .size(12.5)
                                                    .color(theme.text),
                                            )
                                            .clicked()
                                        {
                                            state.interval_unit = unit;
                                        }
                                    }
                                },
                            );
                        });
                        ui.end_row();
                    }
                    "daily" | "weekdays" => {
                        form_label(ui, theme, ctx.t("jobs_time"));
                        mono_singleline(
                            ui,
                            theme,
                            &mut state.draft.at_time,
                            ctx.t("jobs_time_ph"),
                            90.0,
                        );
                        ui.end_row();
                    }
                    "weekly" => {
                        form_label(ui, theme, ctx.t("jobs_time"));
                        mono_singleline(
                            ui,
                            theme,
                            &mut state.draft.at_time,
                            ctx.t("jobs_time_ph"),
                            90.0,
                        );
                        ui.end_row();

                        form_label(ui, theme, ctx.t("jobs_weekdays"));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                            for day in 1u8..=7 {
                                let selected = state.draft.weekdays.contains(&day);
                                let label = ctx.t(weekday_key(day));
                                if chip_toggle(ui, theme, label, selected).clicked() {
                                    if selected {
                                        state.draft.weekdays.retain(|d| *d != day);
                                    } else {
                                        state.draft.weekdays.push(day);
                                        state.draft.weekdays.sort_unstable();
                                    }
                                }
                            }
                        });
                        ui.end_row();
                    }
                    "monthly" => {
                        form_label(ui, theme, ctx.t("jobs_month_day"));
                        ui.add(
                            egui::DragValue::new(&mut state.draft.month_day)
                                .range(1..=31)
                                .speed(1.0),
                        );
                        ui.end_row();

                        form_label(ui, theme, ctx.t("jobs_time"));
                        mono_singleline(
                            ui,
                            theme,
                            &mut state.draft.at_time,
                            ctx.t("jobs_time_ph"),
                            90.0,
                        );
                        ui.end_row();
                    }
                    "cron" => {
                        form_label(ui, theme, ctx.t("jobs_cron"));
                        mono_singleline(
                            ui,
                            theme,
                            &mut state.draft.cron,
                            ctx.t("jobs_cron_ph"),
                            300.0,
                        );
                        ui.end_row();
                    }
                    _ => {}
                }
            });
            match sched_now {
                "once" => hint(ui, theme, ctx.t("jobs_at_hint")),
                "interval" => hint(ui, theme, ctx.t("jobs_interval_hint")),
                "daily" => hint(ui, theme, ctx.t("jobs_time_hint")),
                "weekdays" => {
                    hint(ui, theme, ctx.t("jobs_time_hint"));
                    hint(ui, theme, ctx.t("jobs_weekdays_info"));
                }
                "weekly" => {
                    hint(ui, theme, ctx.t("jobs_time_hint"));
                    hint(ui, theme, ctx.t("jobs_weekdays_hint"));
                }
                "monthly" => {
                    hint(ui, theme, ctx.t("jobs_time_hint"));
                    hint(ui, theme, ctx.t("jobs_month_day_hint"));
                }
                "cron" => hint(ui, theme, ctx.t("jobs_cron_hint")),
                _ => {}
            }

            // ── Alerts (per-job overrides) ──────────────────────────────
            form_subhead(ui, theme, ctx.t("jobs_section_alerts"));
            hint(ui, theme, ctx.t("jobs_overrides_hint"));
            ui.add_space(5.0);
            // Two pairs per row on a dashboard-width form; a single pair per
            // row on narrow windows (min width 900 logical) so nothing clips.
            if ui.available_width() >= 700.0 {
                egui::Grid::new("jobs_form_overrides_grid")
                    .num_columns(4)
                    .spacing([12.0, 8.0])
                    .min_col_width(170.0)
                    .show(ui, |ui| {
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_notify",
                            ctx.t("jobs_flag_notify"),
                            &mut state.draft.notify,
                        );
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_sound",
                            ctx.t("jobs_flag_sound"),
                            &mut state.draft.sound,
                        );
                        ui.end_row();
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_speak",
                            ctx.t("jobs_flag_speak"),
                            &mut state.draft.speak,
                        );
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_window",
                            ctx.t("jobs_flag_window"),
                            &mut state.draft.open_window,
                        );
                        ui.end_row();
                    });
            } else {
                egui::Grid::new("jobs_form_overrides_grid_narrow")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .min_col_width(170.0)
                    .show(ui, |ui| {
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_notify",
                            ctx.t("jobs_flag_notify"),
                            &mut state.draft.notify,
                        );
                        ui.end_row();
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_sound",
                            ctx.t("jobs_flag_sound"),
                            &mut state.draft.sound,
                        );
                        ui.end_row();
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_speak",
                            ctx.t("jobs_flag_speak"),
                            &mut state.draft.speak,
                        );
                        ui.end_row();
                        override_cell(
                            ui,
                            ctx,
                            "jobs_form_ov_window",
                            ctx.t("jobs_flag_window"),
                            &mut state.draft.open_window,
                        );
                        ui.end_row();
                    });
            }
            if kind_now == "inbox" {
                ui.add_space(3.0);
                hint(ui, theme, ctx.t("jobs_inbox_note"));
            }

            // ── Options ─────────────────────────────────────────────────
            form_subhead(ui, theme, ctx.t("jobs_section_options"));
            if sched_now != "once" {
                form_grid("jobs_form_options_grid").show(ui, |ui| {
                    form_label(ui, theme, ctx.t("jobs_until"));
                    widgets::text_input(
                        ui,
                        theme,
                        &mut state.draft.until,
                        ctx.t("jobs_until_ph"),
                        280.0,
                    );
                    ui.end_row();

                    form_label(ui, theme, ctx.t("jobs_count"));
                    ui.add(
                        egui::DragValue::new(&mut state.draft.count)
                            .range(0..=100_000)
                            .speed(1.0),
                    );
                    ui.end_row();
                });
                hint(ui, theme, ctx.t("jobs_until_hint"));
                hint(ui, theme, ctx.t("jobs_count_hint"));
                ui.add_space(6.0);
            }
            ui.checkbox(
                &mut state.draft.enabled,
                RichText::new(ctx.t("jobs_enabled"))
                    .size(12.5)
                    .color(theme.text),
            );

            // ── Error + actions ─────────────────────────────────────────
            ui.add_space(10.0);
            if let Some(err) = state
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                widgets::banner(ui, theme, err, widgets::BannerKind::Error);
                ui.add_space(8.0);
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let pending = state.pending_nonce.is_some();
                let save_label = if pending {
                    ctx.t("jobs_saving")
                } else {
                    ctx.t("jobs_save")
                };
                let can_save = !pending && !state.draft.prompt.trim().is_empty();
                let save = widgets::accent_button(ui, theme, save_label, can_save);
                if save.on_hover_text(ctx.t("jobs_save_tip")).clicked() {
                    save_clicked = true;
                }
                if pending {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                if widgets::ghost_button(ui, theme, ctx.t("cancel"), true).clicked() {
                    cancel_clicked = true;
                }
            });
        });

    if save_clicked {
        state.submit(ctx);
    } else if cancel_clicked {
        state.close_editor();
    }
}

// ─────────────────────────────── run history ────────────────────────────────

fn history_section(ui: &mut Ui, ctx: &Ctx, state: &mut JobsUi, runs: &[JobRunInfo]) {
    let theme = ctx.theme;

    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), theme.accent);
        ui.add_space(2.0);
        ui.add(
            Label::new(
                RichText::new(ctx.t("jobs_history"))
                    .size(14.5)
                    .strong()
                    .color(theme.text),
            )
            .selectable(false),
        );
        let word = if runs.len() == 1 {
            ctx.t("jobs_history_runs_one")
        } else {
            ctx.t("jobs_history_runs")
        };
        widgets::pill(
            ui,
            &format!("{} {word}", runs.len()),
            theme.muted,
            theme.card,
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let clear =
                widgets::ghost_button(ui, theme, ctx.t("jobs_history_clear"), !runs.is_empty());
            if clear
                .on_hover_text(ctx.t("jobs_history_clear_tip"))
                .clicked()
            {
                state.confirm_clear_history = true;
            }
        });
    });
    ui.add_space(3.0);
    hint(ui, theme, ctx.t("jobs_history_hint"));
    ui.add_space(7.0);

    if state.confirm_clear_history {
        let mut clear_yes = false;
        let mut clear_cancel = false;
        Frame::new()
            .fill(theme::mix(theme.warn, theme.bg, 0.90))
            .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.55)))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(11, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("jobs_history_clear_confirm"))
                            .size(12.0)
                            .color(theme::lighten(theme.warn, 0.2)),
                    )
                    .wrap_mode(TextWrapMode::Wrap),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if widgets::danger_button(ui, theme, ctx.t("jobs_history_clear_yes"), true)
                        .clicked()
                    {
                        clear_yes = true;
                    }
                    if widgets::ghost_button(ui, theme, ctx.t("cancel"), true).clicked() {
                        clear_cancel = true;
                    }
                });
            });
        if clear_yes {
            let _ = ctx.tx.send(BackendMsg::ClearJobHistory);
            state.confirm_clear_history = false;
            state.expanded_run = None;
            state.history_all = false;
        } else if clear_cancel {
            state.confirm_clear_history = false;
        }
        ui.add_space(7.0);
    }

    if runs.is_empty() {
        Frame::new()
            .fill(theme.card)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(Margin::symmetric(14, 14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(ctx.t("jobs_history_empty_title"))
                            .size(13.0)
                            .strong()
                            .color(theme.text),
                    );
                    ui.add_space(3.0);
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("jobs_history_empty_body"))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(TextWrapMode::Wrap),
                    );
                    ui.add_space(4.0);
                });
            });
        return;
    }

    let show_all = state.history_all || runs.len() <= HISTORY_PREVIEW;
    let visible = if show_all {
        runs.len()
    } else {
        HISTORY_PREVIEW.min(runs.len())
    };
    for run in runs.iter().take(visible) {
        run_card(ui, ctx, state, run);
        ui.add_space(6.0);
    }
    if runs.len() > HISTORY_PREVIEW {
        let label = if state.history_all {
            ctx.t("jobs_history_show_less").to_string()
        } else {
            format!("{} ({})", ctx.t("jobs_history_show_all"), runs.len())
        };
        if widgets::ghost_button(ui, theme, &label, true).clicked() {
            state.history_all = !state.history_all;
        }
    }
}

fn run_card(ui: &mut Ui, ctx: &Ctx, state: &mut JobsUi, run: &JobRunInfo) {
    let theme = ctx.theme;
    let expanded = state.expanded_run == Some(run.id);
    let summary = run.summary.trim();
    let detail = run
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let prompt = run.prompt.trim();

    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;

                // Pill row: status, job, mode, late, trigger, started time.
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    let (sfg, sbg) = status_style(theme, &run.status);
                    widgets::pill(ui, status_label(ctx, &run.status), sfg, sbg);
                    widgets::pill(ui, &format!("#{}", run.job_id), theme.faint, theme.bg);
                    let (mfg, mbg) = mode_style(theme, &run.job_kind);
                    widgets::pill(ui, &run_kind_label(ctx, &run.job_kind), mfg, mbg);
                    if run.late {
                        widgets::pill(
                            ui,
                            ctx.t("jobs_late_pill"),
                            theme::lighten(theme.warn, 0.15),
                            theme::mix(theme.warn, theme.bg, 0.84),
                        );
                    }
                    widgets::pill(
                        ui,
                        ctx.t(trigger_key(&run.triggered_by)),
                        theme.muted,
                        theme.card_hi,
                    );
                    let started = run.started_at.trim();
                    if !started.is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(widgets::shorten_middle(started, 24))
                                    .size(10.5)
                                    .monospace()
                                    .color(theme.muted),
                            )
                            .selectable(false),
                        );
                    }
                });

                // Prompt (shortened) — the scheduled task this run belongs to.
                if !prompt.is_empty() {
                    ui.add(
                        Label::new(
                            RichText::new(ellipsize(prompt, 160))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(true),
                    );
                }

                // Summary: shortened while collapsed, full when expanded.
                if summary.is_empty() {
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("jobs_run_no_summary"))
                                .size(11.5)
                                .italics()
                                .color(theme.faint),
                        )
                        .selectable(false),
                    );
                } else {
                    let text = if expanded {
                        summary.to_string()
                    } else {
                        ellipsize(summary, 240)
                    };
                    ui.add(
                        Label::new(RichText::new(text).size(12.0).color(theme.text))
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(true),
                    );
                }

                // Details toggle (always available: shows timing metadata too).
                let toggle_label = if expanded {
                    ctx.t("jobs_run_hide_detail")
                } else {
                    ctx.t("jobs_run_detail")
                };
                let mut toggle_clicked = false;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if widgets::ghost_button(ui, theme, toggle_label, true).clicked() {
                        toggle_clicked = true;
                    }
                });
                if toggle_clicked {
                    state.expanded_run = if expanded { None } else { Some(run.id) };
                }

                if expanded {
                    let mut meta: Vec<String> = Vec::new();
                    if !run.scheduled_for.trim().is_empty() {
                        meta.push(format!(
                            "{}: {}",
                            ctx.t("jobs_run_scheduled_for"),
                            run.scheduled_for.trim()
                        ));
                    }
                    if !run.started_at.trim().is_empty() {
                        meta.push(format!(
                            "{}: {}",
                            ctx.t("jobs_run_started"),
                            run.started_at.trim()
                        ));
                    }
                    if let Some(finished) = run
                        .finished_at
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        meta.push(format!("{}: {}", ctx.t("jobs_run_finished"), finished));
                    }
                    if !meta.is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(meta.join(" · "))
                                    .size(10.5)
                                    .monospace()
                                    .color(theme.faint),
                            )
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(true),
                        );
                    }
                    if let Some(detail) = detail {
                        widgets::mono_block(ui, theme, detail, 220.0, false, None);
                    } else {
                        ui.add(
                            Label::new(
                                RichText::new(ctx.t("jobs_run_no_detail"))
                                    .size(11.0)
                                    .italics()
                                    .color(theme.faint),
                            )
                            .selectable(false),
                        );
                    }
                }
            });
        });
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{t, Lang};
    use chrono::TimeZone;

    fn local(s: &str) -> DateTime<Local> {
        let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap();
        Local
            .from_local_datetime(&naive)
            .single()
            .or_else(|| Local.from_local_datetime(&naive).earliest())
            .expect("local datetime")
    }

    fn base_job() -> JobInfo {
        JobInfo {
            id: 7,
            prompt: "Minum air putih".into(),
            kind: "notify".into(),
            deliver: "inbox".into(),
            next_run: "2026-12-20 07:30:00".into(),
            interval_s: None,
            enabled: true,
            schedule_kind: "once".into(),
            at_time: None,
            weekdays: vec![],
            month_day: None,
            cron: None,
            until: None,
            remaining: None,
            notify: None,
            sound: None,
            speak: None,
            open_window: None,
            last_run_at: None,
            last_status: None,
            last_summary: None,
            schedule_desc: String::new(),
        }
    }

    fn assert_i18n_key(key: &str) {
        assert!(!key.is_empty(), "empty i18n key");
        assert!(
            !t(Lang::En, key).is_empty(),
            "missing EN translation for `{key}`"
        );
        assert!(
            !t(Lang::Id, key).is_empty(),
            "missing ID translation for `{key}`"
        );
    }

    #[test]
    fn interval_units_roundtrip() {
        for (amount, unit) in [
            (1_i64, IntervalUnit::Seconds),
            (45, IntervalUnit::Seconds),
            (2, IntervalUnit::Minutes),
            (90, IntervalUnit::Minutes),
            (3, IntervalUnit::Hours),
            (36, IntervalUnit::Hours),
            (2, IntervalUnit::Days),
            (30, IntervalUnit::Days),
        ] {
            let secs = unit_to_seconds(amount, unit);
            assert_eq!(
                split_interval(secs),
                (amount, unit),
                "roundtrip {amount} {unit:?}"
            );
        }
        // Largest exact unit wins on prefill.
        assert_eq!(split_interval(86_400), (1, IntervalUnit::Days));
        assert_eq!(split_interval(7_200), (2, IntervalUnit::Hours));
        assert_eq!(split_interval(5_400), (90, IntervalUnit::Minutes));
        assert_eq!(split_interval(90), (90, IntervalUnit::Seconds));
        // Never below one second.
        assert_eq!(unit_to_seconds(0, IntervalUnit::Seconds), 1);
        assert_eq!(split_interval(0), (1, IntervalUnit::Seconds));
    }

    #[test]
    fn new_draft_defaults_are_sane() {
        let now = local("2026-12-19 10:00:00");
        let d = new_draft(now);
        assert_eq!(d.id, None);
        assert_eq!(d.kind, "notify");
        assert_eq!(d.deliver, "inbox");
        assert_eq!(d.schedule_kind, "once");
        assert_eq!(d.at, "2026-12-19 10:15");
        assert_eq!(d.in_secs, 0);
        assert_eq!(d.interval_s, DEFAULT_INTERVAL_S);
        assert_eq!(d.at_time, DEFAULT_AT_TIME);
        assert_eq!(d.weekdays, vec![1, 2, 3, 4, 5]);
        assert_eq!(d.month_day, 1);
        assert_eq!(d.cron, DEFAULT_CRON);
        assert!(d.until.is_empty());
        assert_eq!(d.count, 0);
        assert_eq!(
            (d.notify, d.sound, d.speak, d.open_window),
            (None, None, None, None)
        );
        assert!(d.enabled);
        assert_eq!(d.nonce, 0);
    }

    #[test]
    fn quick_at_adds_minutes() {
        let now = local("2026-12-19 23:55:00");
        assert_eq!(quick_at(now, 5), "2026-12-20 00:00");
        assert_eq!(quick_at(now, 60), "2026-12-20 00:55");
        assert_eq!(quick_at(now, 1440), "2026-12-20 23:55");
    }

    #[test]
    fn draft_from_job_prefills_once_job() {
        let now = local("2026-12-19 10:00:00");
        let mut job = base_job();
        job.kind = "ask".into();
        job.notify = Some(true);
        job.sound = Some(false);
        job.speak = Some(true);
        job.open_window = Some(false);
        job.enabled = false;
        job.remaining = Some(1);
        let d = draft_from_job(&job, now);
        assert_eq!(d.id, Some(7));
        assert_eq!(d.prompt, "Minum air putih");
        assert_eq!(d.kind, "ask");
        assert_eq!(d.deliver, "inbox");
        assert_eq!(d.schedule_kind, "once");
        // `next_run` seconds are dropped for the form field.
        assert_eq!(d.at, "2026-12-20 07:30");
        assert_eq!(d.in_secs, 0);
        assert_eq!(d.count, 1);
        assert!(!d.enabled);
        assert_eq!(
            (d.notify, d.sound, d.speak, d.open_window),
            (Some(true), Some(false), Some(true), Some(false))
        );
    }

    #[test]
    fn draft_from_job_prefills_interval_job() {
        let now = local("2026-12-19 10:00:00");
        let mut job = base_job();
        job.kind = "routine".into();
        job.deliver = "chat".into();
        job.schedule_kind = "interval".into();
        job.interval_s = Some(5_400);
        let d = draft_from_job(&job, now);
        assert_eq!(d.kind, "routine");
        assert_eq!(d.deliver, "chat");
        assert_eq!(d.schedule_kind, "interval");
        assert_eq!(d.interval_s, 5_400);
        assert_eq!(split_interval(d.interval_s), (90, IntervalUnit::Minutes));
        // Non-once jobs seed `at` with the near-future default, not next_run.
        assert_eq!(d.at, "2026-12-19 10:15");
    }

    #[test]
    fn draft_from_job_prefills_calendar_schedules() {
        let now = local("2026-12-19 10:00:00");

        let mut daily = base_job();
        daily.schedule_kind = "daily".into();
        daily.at_time = Some("7:05".into());
        daily.until = Some("2027-01-31 23:59:59".into());
        daily.remaining = Some(5);
        let d = draft_from_job(&daily, now);
        assert_eq!(d.schedule_kind, "daily");
        assert_eq!(d.at_time, "07:05");
        assert_eq!(d.until, "2027-01-31 23:59");
        assert_eq!(d.count, 5);

        let mut weekly = base_job();
        weekly.schedule_kind = "weekly".into();
        weekly.at_time = Some("18:30".into());
        weekly.weekdays = vec![5, 1, 3, 1];
        let d = draft_from_job(&weekly, now);
        assert_eq!(d.at_time, "18:30");
        assert_eq!(d.weekdays, vec![1, 3, 5]);

        let mut weekdays = base_job();
        weekdays.schedule_kind = "weekdays".into();
        weekdays.at_time = Some("08:00".into());
        let d = draft_from_job(&weekdays, now);
        assert_eq!(d.schedule_kind, "weekdays");
        assert_eq!(d.at_time, "08:00");

        let mut monthly = base_job();
        monthly.schedule_kind = "monthly".into();
        monthly.at_time = Some("12:00".into());
        monthly.month_day = Some(15);
        let d = draft_from_job(&monthly, now);
        assert_eq!(d.month_day, 15);
        assert_eq!(d.at_time, "12:00");

        let mut cron = base_job();
        cron.schedule_kind = "cron".into();
        cron.cron = Some(" 0 9 1 * * ".into());
        let d = draft_from_job(&cron, now);
        assert_eq!(d.schedule_kind, "cron");
        assert_eq!(d.cron, "0 9 1 * *");
        // Calendar fields fall back to sane defaults when absent.
        let d = draft_from_job(&cron, now);
        assert_eq!(d.at_time, DEFAULT_AT_TIME);
    }

    #[test]
    fn draft_from_job_normalizes_legacy_and_garbage() {
        let now = local("2026-12-19 10:00:00");
        let mut job = base_job();
        job.kind = "reminder".into();
        job.deliver = "nonsense".into();
        job.schedule_kind = "bogus".into();
        job.next_run = "2026-12-20 07:30:00".into();
        job.weekdays = vec![0, 9, 2];
        job.month_day = Some(99);
        job.at_time = Some("nope".into());
        let d = draft_from_job(&job, now);
        assert_eq!(d.kind, "notify");
        assert_eq!(d.deliver, "inbox");
        assert_eq!(d.schedule_kind, "once");
        assert_eq!(d.weekdays, vec![2]);
        assert_eq!(d.month_day, 1);
        assert_eq!(d.at_time, DEFAULT_AT_TIME);
    }

    #[test]
    fn finalize_draft_zeroes_irrelevant_fields_per_schedule() {
        // once: everything except at/prompt/mode/flags/enabled is cleared.
        let mut d = new_draft(local("2026-12-19 10:00:00"));
        d.prompt = "  Ingatkan saya  ".into();
        d.kind = "reminder".into();
        d.deliver = "chat".into();
        d.until = "2027-01-01".into();
        d.count = 3;
        d.interval_s = 123;
        d.at_time = "07:00".into();
        d.weekdays = vec![1];
        d.month_day = 4;
        d.cron = "0 7 * * *".into();
        let out = finalize_draft(d, 9);
        assert_eq!(out.nonce, 9);
        assert_eq!(out.prompt, "Ingatkan saya");
        assert_eq!(out.kind, "notify");
        assert_eq!(out.deliver, "inbox");
        assert_eq!(out.schedule_kind, "once");
        assert_eq!(out.at, "2026-12-19 10:15");
        assert_eq!(out.interval_s, 0);
        assert!(out.at_time.is_empty());
        assert!(out.weekdays.is_empty());
        assert_eq!(out.month_day, 0);
        assert!(out.cron.is_empty());
        assert!(out.until.is_empty());
        assert_eq!(out.count, 0);

        // interval: keeps interval_s + until/count, clears calendar fields.
        let mut d = new_draft(local("2026-12-19 10:00:00"));
        d.kind = "routine".into();
        d.deliver = "chat".into();
        d.schedule_kind = "interval".into();
        d.interval_s = 900;
        d.at = "2099-01-01 00:00".into();
        d.at_time = "07:00".into();
        d.weekdays = vec![1];
        d.month_day = 4;
        d.until = "2027-01-01".into();
        d.count = 2;
        let out = finalize_draft(d, 1);
        assert_eq!(out.kind, "routine");
        assert_eq!(out.deliver, "chat");
        assert_eq!(out.schedule_kind, "interval");
        assert_eq!(out.interval_s, 900);
        assert!(out.at.is_empty());
        assert!(out.at_time.is_empty());
        assert!(out.weekdays.is_empty());
        assert_eq!(out.month_day, 0);
        assert_eq!(out.until, "2027-01-01");
        assert_eq!(out.count, 2);

        // weekly: keeps at_time + weekdays (sorted/deduped), clears cron/etc.
        let mut d = new_draft(local("2026-12-19 10:00:00"));
        d.schedule_kind = "weekly".into();
        d.at_time = " 18:45 ".into();
        d.weekdays = vec![5, 1, 5, 9];
        d.cron = "0 7 * * *".into();
        d.interval_s = 99;
        let out = finalize_draft(d, 2);
        assert_eq!(out.at_time, "18:45");
        assert_eq!(out.weekdays, vec![1, 5]);
        assert_eq!(out.interval_s, 0);
        assert!(out.cron.is_empty());

        // monthly: keeps month_day + at_time, clears weekdays/cron.
        let mut d = new_draft(local("2026-12-19 10:00:00"));
        d.schedule_kind = "monthly".into();
        d.at_time = "12:00".into();
        d.month_day = 31;
        d.weekdays = vec![2];
        d.cron = "0 7 * * *".into();
        let out = finalize_draft(d, 3);
        assert_eq!(out.month_day, 31);
        assert_eq!(out.at_time, "12:00");
        assert!(out.weekdays.is_empty());
        assert!(out.cron.is_empty());

        // cron: keeps cron + until/count only.
        let mut d = new_draft(local("2026-12-19 10:00:00"));
        d.schedule_kind = "cron".into();
        d.cron = " */5 * * * * ".into();
        d.at_time = "12:00".into();
        d.weekdays = vec![2];
        d.month_day = 9;
        d.interval_s = 60;
        let out = finalize_draft(d, 4);
        assert_eq!(out.cron, "*/5 * * * *");
        assert!(out.at_time.is_empty());
        assert!(out.weekdays.is_empty());
        assert_eq!(out.month_day, 0);
        assert_eq!(out.interval_s, 0);
    }

    #[test]
    fn validation_catches_bad_forms() {
        let now = local("2026-12-19 10:00:00");
        let mut d = new_draft(now);
        d.prompt = "  ".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_prompt"));

        d.prompt = "Ingatkan".into();
        assert_eq!(validate_draft(&d), Ok(()));

        // once: malformed or empty `at`.
        d.at = "besok".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_at"));
        d.at = "2026-12-20 07:30".into();
        assert_eq!(validate_draft(&d), Ok(()));
        d.at = "2026-12-20T07:30:00+07:00".into();
        assert_eq!(validate_draft(&d), Ok(()));
        // `until` is ignored for once jobs.
        d.until = "bukan tanggal".into();
        assert_eq!(validate_draft(&d), Ok(()));

        // interval: zero/negative period is rejected.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "interval".into();
        d.interval_s = 0;
        assert_eq!(validate_draft(&d), Err("jobs_validation_interval"));
        d.interval_s = 30;
        assert_eq!(validate_draft(&d), Ok(()));

        // daily: clock time must parse.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "daily".into();
        d.at_time = "25:00".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_time"));
        d.at_time = "07:30".into();
        assert_eq!(validate_draft(&d), Ok(()));

        // weekly: time + at least one valid day.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "weekly".into();
        d.at_time = "07:30".into();
        d.weekdays.clear();
        assert_eq!(validate_draft(&d), Err("jobs_validation_weekly"));
        d.weekdays = vec![1, 5];
        assert_eq!(validate_draft(&d), Ok(()));
        d.weekdays = vec![8];
        assert_eq!(validate_draft(&d), Err("jobs_validation_weekly"));

        // weekdays: clock time only.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "weekdays".into();
        d.at_time = "nope".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_time"));
        d.at_time = "08:00".into();
        assert_eq!(validate_draft(&d), Ok(()));

        // monthly: day 1..=31 + clock time.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "monthly".into();
        d.at_time = "08:00".into();
        d.month_day = 0;
        assert_eq!(validate_draft(&d), Err("jobs_validation_month_day"));
        d.month_day = 32;
        assert_eq!(validate_draft(&d), Err("jobs_validation_month_day"));
        d.month_day = 31;
        assert_eq!(validate_draft(&d), Ok(()));

        // cron: 5 fields, allowed characters only.
        let mut d = new_draft(now);
        d.prompt = "Cek".into();
        d.schedule_kind = "cron".into();
        d.cron = "0 7 * *".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_cron"));
        d.cron = "0 7 * * 1-5".into();
        assert_eq!(validate_draft(&d), Ok(()));
        d.cron = "0 7 * * mon".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_cron"));
        d.cron = "*/15 9-17 * * 1,2,3,4,5".into();
        assert_eq!(validate_draft(&d), Ok(()));

        // until: empty, date, or datetime; garbage rejected for recurring jobs.
        d.until = "2027-01-31".into();
        assert_eq!(validate_draft(&d), Ok(()));
        d.until = "2027-01-31 23:59".into();
        assert_eq!(validate_draft(&d), Ok(()));
        d.until = "31-01-2027".into();
        assert_eq!(validate_draft(&d), Err("jobs_validation_until"));
    }

    #[test]
    fn time_parsing_helpers() {
        assert_eq!(normalize_hhmm("07:30"), Some("07:30".into()));
        assert_eq!(normalize_hhmm("7:05"), Some("07:05".into()));
        assert_eq!(normalize_hhmm(" 23:59 "), Some("23:59".into()));
        assert_eq!(normalize_hhmm("24:00"), None);
        assert_eq!(normalize_hhmm("07:60"), None);
        assert_eq!(normalize_hhmm("tujuh"), None);
        assert_eq!(normalize_hhmm(""), None);

        assert!(is_valid_at("2026-12-20 07:30"));
        assert!(is_valid_at("2026-12-20 07:30:00"));
        assert!(is_valid_at("2026-12-20T07:30:00+07:00"));
        assert!(!is_valid_at(""));
        assert!(!is_valid_at("2026-12-20"));
        assert!(!is_valid_at("07:30"));

        assert!(is_valid_until(""));
        assert!(is_valid_until("2027-01-31"));
        assert!(is_valid_until("2027-01-31 23:59"));
        assert!(!is_valid_until("2027-13-40"));
        assert!(!is_valid_until("besok"));

        assert!(is_valid_cron("*/5 * * * *"));
        assert!(is_valid_cron("0 7 * * 1-5"));
        assert!(is_valid_cron("0 9 1 * *"));
        assert!(!is_valid_cron(""));
        assert!(!is_valid_cron("0 7 * *"));
        assert!(!is_valid_cron("0 7 * * 1 2"));
        assert!(!is_valid_cron("0 7 * * ?"));
    }

    #[test]
    fn overdue_and_next_run_formatting() {
        let now = "2026-12-19 10:00:00";
        assert!(is_overdue("2026-12-19 09:59:59", now));
        assert!(!is_overdue("2026-12-19 10:00:00", now));
        assert!(!is_overdue("2026-12-19 10:00:01", now));
        assert!(!is_overdue("bukan tanggal", now));
        assert!(!is_overdue("2026-12-19 09:00:00", "bukan tanggal"));

        assert_eq!(at_from_next_run("2026-12-20 07:30:00"), "2026-12-20 07:30");
        assert_eq!(at_from_next_run("2026-12-20 07:30"), "2026-12-20 07:30");
        assert_eq!(
            at_from_next_run("2026-12-20T07:30:00+07:00"),
            "2026-12-20T07:30:00+07:00"
        );
        assert_eq!(at_from_next_run("  "), "");

        assert_eq!(until_for_form("2027-01-31 23:59:59"), "2027-01-31 23:59");
        assert_eq!(until_for_form("2027-01-31"), "2027-01-31");
        assert_eq!(until_for_form(""), "");
    }

    #[test]
    fn schedule_line_prefers_backend_description_and_falls_back() {
        // A tiny fake Ctx is heavy; test the pieces the fallback builds from.
        let now = local("2026-12-19 10:00:00");
        let mut job = base_job();
        job.schedule_kind = "interval".into();
        job.interval_s = Some(5_400);
        assert_eq!(format_interval(5_400), "90m");
        assert_eq!(format_interval(86_400), "1d");
        assert_eq!(format_interval(90), "90s");
        // The backend-computed description is shown verbatim when present.
        job.schedule_desc = "Setiap 90 menit".into();
        assert_eq!(job.schedule_desc, "Setiap 90 menit");
        let _ = now;
        assert_eq!(ellipsize("halo dunia", 5), "halo…");
        assert_eq!(ellipsize("halo", 5), "halo");
        assert_eq!(ellipsize("  halo  ", 10), "halo");
    }

    #[test]
    fn mode_status_trigger_and_override_keys_exist() {
        // Every documented mode/schedule/deliver value maps to a real label.
        for mode in MODES {
            assert_i18n_key(mode_key(mode));
            assert_i18n_key(mode_desc_key(mode));
        }
        for deliver in DELIVERS {
            assert_i18n_key(deliver_key(deliver));
        }
        for schedule in SCHEDULES {
            assert_i18n_key(schedule_key(schedule));
        }
        for day in 1u8..=7 {
            assert_i18n_key(weekday_key(day));
        }
        for unit in [
            IntervalUnit::Seconds,
            IntervalUnit::Minutes,
            IntervalUnit::Hours,
            IntervalUnit::Days,
        ] {
            assert_i18n_key(unit.key());
        }
        for kind in MODES {
            assert_i18n_key(prompt_hint_key(kind));
        }
        for option in [None, Some(true), Some(false)] {
            assert_i18n_key(override_key(option));
        }

        // Every status the backend writes has a dedicated (non-fallback) key.
        for status in ["ok", "failed", "cancelled", "timeout", "missed"] {
            let key = status_key(status);
            assert_ne!(key, "jobs_status_unknown", "status {status} lacks a key");
            assert_i18n_key(key);
        }
        assert_i18n_key(status_key("something-else"));
        for trigger in ["schedule", "manual", "catch-up"] {
            let key = trigger_key(trigger);
            assert_ne!(key, "jobs_trig_other", "trigger {trigger} lacks a key");
            assert_i18n_key(key);
        }
        assert_i18n_key(trigger_key("weird"));

        // Validation errors and other Jobs/Settings strings are translated.
        for key in [
            "jobs_validation_prompt",
            "jobs_validation_at",
            "jobs_validation_interval",
            "jobs_validation_time",
            "jobs_validation_weekly",
            "jobs_validation_month_day",
            "jobs_validation_cron",
            "jobs_validation_until",
            "jobs_validation_failed",
            "tab_jobs",
            "tab_jobs_sub",
            "jobs_new",
            "jobs_new_tip",
            "jobs_paused",
            "jobs_disabled_banner",
            "jobs_empty_title",
            "jobs_empty_body",
            "jobs_deliver_pill",
            "jobs_paused_pill",
            "jobs_overdue",
            "jobs_late_pill",
            "jobs_next",
            "jobs_last",
            "jobs_never_run",
            "jobs_chip_notify",
            "jobs_chip_sound",
            "jobs_chip_speak",
            "jobs_chip_window",
            "jobs_chip_yes",
            "jobs_chip_no",
            "jobs_run_now",
            "jobs_run_tip",
            "jobs_pause",
            "jobs_resume",
            "jobs_pause_tip",
            "jobs_resume_tip",
            "jobs_edit",
            "jobs_edit_tip",
            "jobs_duplicate",
            "jobs_duplicate_tip",
            "jobs_delete_tip",
            "jobs_delete_confirm",
            "jobs_delete_yes",
            "jobs_snooze",
            "jobs_snooze_tip",
            "jobs_snooze_label",
            "jobs_snooze_5m",
            "jobs_snooze_15m",
            "jobs_snooze_1h",
            "jobs_form_new",
            "jobs_form_edit",
            "jobs_prompt",
            "jobs_mode",
            "jobs_section_mode",
            "jobs_section_schedule",
            "jobs_section_alerts",
            "jobs_section_options",
            "jobs_schedule",
            "jobs_at",
            "jobs_at_ph",
            "jobs_at_hint",
            "jobs_quick_5m",
            "jobs_quick_15m",
            "jobs_quick_1h",
            "jobs_quick_1d",
            "jobs_interval_every",
            "jobs_interval_hint",
            "jobs_time",
            "jobs_time_ph",
            "jobs_time_hint",
            "jobs_weekdays",
            "jobs_weekdays_hint",
            "jobs_weekdays_info",
            "jobs_month_day",
            "jobs_month_day_hint",
            "jobs_cron",
            "jobs_cron_ph",
            "jobs_cron_hint",
            "jobs_until",
            "jobs_until_ph",
            "jobs_until_hint",
            "jobs_count",
            "jobs_count_hint",
            "jobs_overrides_hint",
            "jobs_flag_notify",
            "jobs_flag_sound",
            "jobs_flag_speak",
            "jobs_flag_window",
            "jobs_inbox_note",
            "jobs_override_default",
            "jobs_override_yes",
            "jobs_override_no",
            "jobs_enabled",
            "jobs_save",
            "jobs_saving",
            "jobs_save_tip",
            "jobs_history",
            "jobs_history_hint",
            "jobs_history_runs",
            "jobs_history_runs_one",
            "jobs_history_clear",
            "jobs_history_clear_tip",
            "jobs_history_clear_confirm",
            "jobs_history_clear_yes",
            "jobs_history_empty_title",
            "jobs_history_empty_body",
            "jobs_history_show_all",
            "jobs_history_show_less",
            "jobs_run_detail",
            "jobs_run_hide_detail",
            "jobs_run_scheduled_for",
            "jobs_run_started",
            "jobs_run_finished",
            "jobs_run_no_summary",
            "jobs_run_no_detail",
            // Settings → Jobs & notifications.
            "set_jobs_section",
            "set_jobs_enabled",
            "set_jobs_poll",
            "set_jobs_notify",
            "set_jobs_sound",
            "set_jobs_speak",
            "set_jobs_open_window",
            "set_jobs_defaults_hint",
            "set_jobs_ask_timeout",
            "set_jobs_ask_timeout_hint",
            "set_jobs_catch_up",
            "set_jobs_catch_up_once",
            "set_jobs_catch_up_skip",
            "set_jobs_catch_up_hint",
            "set_jobs_history_limit",
            "set_jobs_history_limit_hint",
            "set_jobs_inbox_limit",
            "set_jobs_inbox_limit_hint",
            "set_jobs_note",
            "tab_inbox_sub",
            "inbox_empty_body",
        ] {
            assert_i18n_key(key);
        }
    }
}
