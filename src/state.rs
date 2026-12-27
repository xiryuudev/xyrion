use crate::config::Config;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub type Shared = Arc<Mutex<SharedState>>;

pub fn new_shared(config: Config) -> Shared {
    Arc::new(Mutex::new(SharedState::new(config)))
}

/// Run a closure with the shared state locked, then request a repaint.
pub fn with_shared<R>(shared: &Shared, f: impl FnOnce(&mut SharedState) -> R) -> R {
    let (result, repaint) = {
        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
        let result = f(&mut guard);
        (result, guard.repaint.clone())
    };
    if let Some(ctx) = repaint {
        ctx.request_repaint();
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssistantState {
    Booting,
    Idle,
    Listening,
    Thinking,
    Executing,
    Speaking,
    AwaitingConfirm,
    AwaitingInput,
    Error,
    Offline,
}

impl AssistantState {
    /// Numeric id for the orb shader.
    pub fn shader_id(self) -> u32 {
        match self {
            AssistantState::Booting => 0,
            AssistantState::Idle => 1,
            AssistantState::Listening => 2,
            AssistantState::Thinking => 3,
            AssistantState::Executing => 4,
            AssistantState::Speaking => 5,
            AssistantState::AwaitingConfirm => 6,
            AssistantState::AwaitingInput => 6,
            AssistantState::Error => 7,
            AssistantState::Offline => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Wake,
    Stt,
    Llm,
    Tool,
    Bash,
    Web,
    Skill,
    File,
    Tts,
    Job,
    Memory,
    System,
    Error,
    Inbox,
    Confirm,
}

impl ActivityKind {
    pub fn label(self) -> &'static str {
        match self {
            ActivityKind::Wake => "wake",
            ActivityKind::Stt => "stt",
            ActivityKind::Llm => "llm",
            ActivityKind::Tool => "tool",
            ActivityKind::Bash => "bash",
            ActivityKind::Web => "web",
            ActivityKind::Skill => "skill",
            ActivityKind::File => "file",
            ActivityKind::Tts => "tts",
            ActivityKind::Job => "job",
            ActivityKind::Memory => "memory",
            ActivityKind::System => "system",
            ActivityKind::Error => "error",
            ActivityKind::Inbox => "inbox",
            ActivityKind::Confirm => "confirm",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActivityItem {
    pub id: u64,
    pub time: String,
    pub kind: ActivityKind,
    pub title: String,
    pub summary: String,
    pub detail: Option<String>,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub id: u64,
    pub role: ChatRole,
    pub text: String,
    pub time: String,
    /// Short tool step titles, e.g. ["web_search", "buat_skill", "waktu_salat"].
    pub steps: Vec<String>,
    pub error: bool,
    /// Model thinking/reasoning for this turn (in-memory only, never persisted).
    pub thinking: Option<String>,
    /// Row id in `messages` for persisted turns (v0.18 edit/regenerate).
    pub db_id: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct DiffEntry {
    pub id: u64,
    pub time: String,
    pub path: String,
    pub summary: String,
    pub diff: String,
    pub before_exists: bool,
    pub backup_path: Option<String>,
    pub source: String,
    pub rolled_back: bool,
}

#[derive(Clone, Debug)]
pub struct SkillInfo {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub lang: String,
    pub version: u32,
    pub enabled: bool,
    pub source: String,
    pub params_json: String,
    pub code: String,
    pub path: String,
    pub last_used: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ConfirmRequest {
    pub id: u64,
    pub category: String,
    pub title: String,
    pub detail: String,
}

// ── user input / questions requested by the assistant ──────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputFieldKind {
    Text,
    Password,
    Textarea,
    Number,
    Select,
    Checkbox,
}

impl InputFieldKind {
    pub fn label(self) -> &'static str {
        match self {
            InputFieldKind::Text => "text",
            InputFieldKind::Password => "password",
            InputFieldKind::Textarea => "textarea",
            InputFieldKind::Number => "number",
            InputFieldKind::Select => "select",
            InputFieldKind::Checkbox => "checkbox",
        }
    }

    pub fn is_secret(self) -> bool {
        matches!(self, InputFieldKind::Password)
    }
}

#[derive(Clone, Debug)]
pub struct InputFieldSpec {
    pub id: String,
    pub label: String,
    pub kind: InputFieldKind,
    pub placeholder: String,
    pub help: String,
    pub required: bool,
    pub options: Vec<String>,
    pub default: String,
}

impl InputFieldSpec {
    /// True when the field should be masked/redacted: explicit password type,
    /// or a name/label that clearly denotes a secret (defensive when the model
    /// accidentally uses `type: "text"` for a credential).
    pub fn is_secret(&self) -> bool {
        if self.kind.is_secret() {
            return true;
        }
        let hay = format!("{} {}", self.id, self.label).to_ascii_lowercase();
        [
            "password", "passwd", "sandi", "secret", "token", "api_key", "apikey", "api key",
        ]
        .iter()
        .any(|needle| hay.contains(needle))
    }
}

#[derive(Clone, Debug)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    pub recommended: bool,
}

#[derive(Clone, Debug)]
pub struct QuestionSpec {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
    pub allow_custom: bool,
    pub required: bool,
}

#[derive(Clone, Debug)]
pub enum InputKind {
    Form { fields: Vec<InputFieldSpec> },
    Questions { questions: Vec<QuestionSpec> },
}

/// A pending request from the assistant for user-supplied data or opinions.
/// Shown above the composer in dashboard mode and in its own floating window
/// in compact mode. It never stores answers itself; those travel back to the
/// worker through `input_waiters`.
#[derive(Clone, Debug)]
pub struct InputRequest {
    pub id: u64,
    pub title: String,
    pub description: String,
    pub kind: InputKind,
    /// Optional custom label for the submit button (empty = default).
    pub submit_label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FormValue {
    Text(String),
    Bool(bool),
}

impl FormValue {
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            FormValue::Text(v) => serde_json::Value::String(v.clone()),
            FormValue::Bool(v) => serde_json::Value::Bool(*v),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QuestionAnswer {
    /// Selected option labels (in option order for multi-select).
    pub selected: Vec<String>,
    /// Free-form "Lainnya" answer (empty when unused).
    pub custom: String,
}

#[derive(Clone, Debug, Default)]
pub struct InputAnswers {
    pub values: BTreeMap<String, FormValue>,
    pub answers: BTreeMap<String, QuestionAnswer>,
}

impl InputAnswers {
    /// Serialize the answers for the LLM tool result.
    pub fn to_json(&self) -> serde_json::Value {
        let mut values = serde_json::Map::new();
        for (k, v) in &self.values {
            values.insert(k.clone(), v.to_json());
        }
        let mut answers = serde_json::Map::new();
        for (k, a) in &self.answers {
            answers.insert(
                k.clone(),
                serde_json::json!({
                    "selected": a.selected,
                    "custom": a.custom,
                }),
            );
        }
        serde_json::json!({ "values": values, "answers": answers })
    }
}

#[derive(Clone, Debug)]
pub enum InputResponse {
    Submitted(InputAnswers),
    Cancelled,
    /// A scheduled `ask` job waited past its configured timeout without an
    /// answer. The input request is cleared and the turn continues so it can
    /// record the question as unanswered instead of blocking forever.
    TimedOut,
}

#[derive(Clone, Debug)]
pub struct InboxItem {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub read: bool,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: i64,
    pub prompt: String,
    /// Delivery mode: `inbox` | `notify` | `chat` | `ask` | `routine`.
    pub kind: String,
    /// For `routine`: where the result goes (`inbox` | `notify` | `chat`).
    /// For other modes this is `inbox` and unused.
    pub deliver: String,
    pub next_run: String,
    pub interval_s: Option<i64>,
    pub enabled: bool,
    /// Schedule family: `once` | `interval` | `daily` | `weekly` | `monthly` | `weekdays` | `cron`.
    pub schedule_kind: String,
    /// Daily/weekly/monthly/weekdays clock time, `HH:MM`.
    pub at_time: Option<String>,
    /// Weekly weekday ids, 1=Monday .. 7=Sunday.
    pub weekdays: Vec<u8>,
    /// Monthly day of month, 1..=31.
    pub month_day: Option<u8>,
    /// Cron expression (5 fields) when `schedule_kind == "cron"`.
    pub cron: Option<String>,
    /// Optional last allowed occurrence (local `YYYY-MM-DD HH:MM:SS`).
    pub until: Option<String>,
    /// Optional occurrences remaining (including the next one).
    pub remaining: Option<u32>,
    /// Per-job overrides; `None` means "use the Jobs setting".
    pub notify: Option<bool>,
    pub sound: Option<bool>,
    pub speak: Option<bool>,
    pub open_window: Option<bool>,
    pub last_run_at: Option<String>,
    pub last_status: Option<String>,
    pub last_summary: Option<String>,
    /// Human-readable schedule description computed by the backend.
    pub schedule_desc: String,
}

/// One entry in the job execution history.
#[derive(Clone, Debug)]
pub struct JobRunInfo {
    pub id: i64,
    pub job_id: i64,
    pub job_kind: String,
    pub prompt: String,
    /// The scheduled time this run was for (local `YYYY-MM-DD HH:MM:SS`).
    pub scheduled_for: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// `ok` | `failed` | `cancelled` | `timeout` | `missed`.
    pub status: String,
    /// True when a missed occurrence was caught up late after startup.
    pub late: bool,
    /// `schedule` | `manual` | `catch-up`.
    pub triggered_by: String,
    pub summary: String,
    pub detail: Option<String>,
}

/// Editable draft sent by the Jobs UI to create (`id == None`) or update a
/// scheduled job. The worker validates it, computes the next run and replies
/// through `SharedState::job_save_result` using `nonce` as the correlation id.
#[derive(Clone, Debug, Default)]
pub struct JobDraft {
    pub id: Option<i64>,
    pub prompt: String,
    /// `inbox` | `notify` | `chat` | `ask` | `routine`.
    pub kind: String,
    /// For `routine`: `inbox` | `notify` | `chat`.
    pub deliver: String,
    /// `once` | `interval` | `daily` | `weekly` | `monthly` | `weekdays` | `cron`.
    pub schedule_kind: String,
    /// Once: local datetime `YYYY-MM-DD HH:MM` (or RFC3339). Empty when `in_secs > 0`.
    pub at: String,
    /// Once: relative delay in seconds (alternative to `at`; 0 = unused).
    pub in_secs: u64,
    /// Interval: period in seconds.
    pub interval_s: i64,
    /// Daily/weekly/monthly/weekdays: `HH:MM`.
    pub at_time: String,
    /// Weekly: weekday ids 1..=7.
    pub weekdays: Vec<u8>,
    /// Monthly: day of month 1..=31 (0 = unused).
    pub month_day: u8,
    /// Cron expression (when `schedule_kind == "cron"`).
    pub cron: String,
    /// Optional last allowed occurrence (local datetime/date; empty = none).
    pub until: String,
    /// Optional occurrence count (0 = unlimited).
    pub count: u32,
    /// Per-job overrides; `None` = use Jobs settings.
    pub notify: Option<bool>,
    pub sound: Option<bool>,
    pub speak: Option<bool>,
    pub open_window: Option<bool>,
    pub enabled: bool,
    /// Correlation id echoed in `job_save_result`.
    pub nonce: u64,
}

/// Result of a Jobs UI save request.
#[derive(Clone, Debug)]
pub struct JobSaveResult {
    pub nonce: u64,
    pub ok: bool,
    pub error: String,
    pub job_id: Option<i64>,
}

/// Metrics returned by the in-app wake-word trainer (`scripts/wake_train.py`)
/// for the newly trained personal model.
#[derive(Clone, Debug, Default)]
pub struct WakeTrainMetrics {
    pub phrase: String,
    pub trained_at: String,
    /// Recall on the held-out user positive clips (0..1).
    pub recall: f32,
    pub pos_hits: u32,
    pub pos_total: u32,
    /// False triggers on the held-out negative clips.
    pub false_positives: u32,
    pub neg_total: u32,
    pub threshold: f32,
    pub synthetic_pos: u32,
    pub synthetic_neg: u32,
    pub train_seconds: f32,
    pub model_path: String,
    /// Far/standing positive recall (v0.10 multi-class dataset). `None` for
    /// flat sessions where far clips were not recorded/identified.
    pub far_hits: Option<u32>,
    pub far_total: Option<u32>,
    pub far_recall: Option<f32>,
    /// Whether the model's adaptive energy gate is enabled (`noise_gate`).
    pub gate_on: Option<bool>,
    /// Raw fan/room scores from the trainer (for the health card).
    pub fan_raw_max: Option<f32>,
    pub fan_raw_max_aug: Option<f32>,
    /// Size of the hard-negative bank / near-miss bank used by the trainer.
    pub hard_neg_count: u32,
    pub near_miss_count: u32,
}

/// Info about the currently saved custom wake-word model on disk.
#[derive(Clone, Debug, Default)]
pub struct WakeModelInfo {
    pub exists: bool,
    pub phrase: String,
    pub trained_at: String,
    pub recall: Option<f32>,
    pub pos_hits: Option<u32>,
    pub pos_total: Option<u32>,
    pub false_positives: Option<u32>,
    pub neg_total: Option<u32>,
    pub threshold: f32,
    pub model_path: String,
    /// v0.10 health-card fields (all optional for older `model.json` files).
    pub far_hits: Option<u32>,
    pub far_total: Option<u32>,
    pub far_recall: Option<f32>,
    pub gate_on: Option<bool>,
    pub fan_raw_max: Option<f32>,
    pub fan_raw_max_aug: Option<f32>,
    /// Number of clips currently in the hard-negative / near-miss banks.
    pub hard_neg_count: u32,
    pub near_miss_count: u32,
    /// Synthetic negatives used by the last training run (`0` for old models).
    pub synthetic_neg: u32,
}

/// Live state of the in-app wake-word training wizard (shown in Settings →
/// Voice & wake). Updated by the background trainer thread; the UI only sends
/// `BackendMsg::WakeTrainStart` / `WakeTrainCancel` / `DeleteWakeModel`.
#[derive(Clone, Debug, Default)]
pub struct WakeTrainState {
    pub active: bool,
    /// `idle` | `preparing` | `recording_pos` | `recording_neg` | `synthetic`
    /// | `training` | `evaluating` | `done` | `failed` | `cancelled`
    pub stage: String,
    /// Human-readable progress line (Indonesian, e.g. "Rekam 3/24 — ucapkan …").
    pub message: String,
    pub phrase: String,
    pub pos_done: u32,
    pub pos_target: u32,
    /// 1-based index of the first "far / standing" positive clip (0 = none).
    /// Clips before it are recorded near the laptop; clips from it onward are
    /// recorded at the user's usual calling distance.
    pub pos_far_from: u32,
    pub neg_done_ms: u32,
    pub neg_target_ms: u32,
    /// Overall progress estimate 0..1.
    pub progress: f32,
    /// v0.10 multi-phase wizard: `near` | `mid` | `far` | `neg_talk` |
    /// `neg_media` | `ambient` | `training` | `evaluating` | `done` | `""`.
    pub phase: String,
    /// 1-based index of the current recording phase (1..=6; 0 outside).
    pub phase_index: u32,
    /// Total recording phases (6 in the v0.10 flow: 3 positive + 3 negative).
    pub phase_total: u32,
    pub error: Option<String>,
    /// Set when a training run finishes successfully; also copied to `model`.
    pub result: Option<WakeTrainMetrics>,
    /// Currently saved model metadata (loaded at startup and after training).
    pub model: Option<WakeModelInfo>,
}

#[derive(Clone, Debug)]
pub struct MemoryFact {
    pub id: i64,
    pub content: String,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct NoteInfo {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub id: u64,
    pub text: String,
    pub error: bool,
    pub created: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct UsageStats {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    pub owned_by: String,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub reasoning_efforts: Vec<String>,
    pub input_modalities: Vec<String>,
    pub supports_tools: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct VoiceOption {
    /// e.g. "piper:id_ID-news_tts-medium" or "edge:id-ID-GadisNeural"
    pub id: String,
    pub label: String,
    pub language: String,
    pub provider: String,
    pub installed: bool,
    pub downloadable: bool,
}

#[derive(Clone, Debug)]
pub struct Artifact {
    pub id: u64,
    pub title: String,
    /// Markdown content (for Markdown artifacts); fenced ```mermaid blocks are
    /// rendered as diagrams. Empty for pure media artifacts.
    pub content: String,
    /// Media preview (single image/audio/video/PDF/Office/text or a gallery).
    /// `Some` switches the artifact window to the resizable media viewer.
    pub media: Option<crate::media::MediaSpec>,
    pub created: String,
    pub closed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateInfo {
    pub version: String,
    pub tag: String,
    pub notes: String,
    pub html_url: String,
    pub published_at: String,
    pub prerelease: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateState {
    pub checking: bool,
    pub installing: bool,
    pub available: Option<UpdateInfo>,
    pub error: Option<String>,
    pub message: Option<String>,
    pub last_checked: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ThinkingState {
    /// Live reasoning text for the current turn.
    pub text: String,
    pub active: bool,
    pub started: Option<Instant>,
}

#[derive(Debug)]
pub enum BackendMsg {
    UserText {
        text: String,
        speak: bool,
    },
    StartListening,
    /// End the current recording now (keeping the captured audio) and transcribe/send
    /// it; sent by Enter/Send while the chat is listening.
    FinishListening,
    Stop,
    Confirm {
        id: u64,
        approved: bool,
    },
    SettingsChanged,
    ReloadSkills,
    RunSkillTest {
        slug: String,
        args_json: String,
    },
    DeleteFact(i64),
    AddFact(String),
    DeleteNote(i64),
    DeleteJob(i64),
    /// Create (id=None) or update a job from the Jobs UI form.
    SaveJob(JobDraft),
    SetJobEnabled {
        id: i64,
        enabled: bool,
    },
    SnoozeJob {
        id: i64,
        seconds: i64,
    },
    DuplicateJob(i64),
    ClearJobHistory,
    MarkInboxRead(i64),
    ClearInbox,
    RollbackDiff(u64),
    NewSession,
    /// v0.18 session history.
    OpenSession(String),
    ResumeSession(String),
    DeleteSession(String),
    RenameSession {
        id: String,
        title: String,
    },
    PinSession {
        id: String,
        pinned: bool,
    },
    SearchSessions(String),
    RefreshSessions,
    /// Export a session (None = active) to Markdown.
    ExportSession {
        id: Option<String>,
    },
    /// Re-run the last user message in the active session.
    RegenerateLast,
    /// Edit a user message (by DB row id) and resend it; later messages are dropped.
    EditAndResend {
        db_id: i64,
        text: String,
    },
    RunJob(i64),
    /// Start the in-app wake-word trainer: record ~24 positive clips + ~25 s
    /// negatives, optionally synthesize extra clips, train a personal model
    /// and activate it. `phrase` is the wake phrase shown to the user.
    WakeTrainStart {
        phrase: String,
        synthetic: bool,
    },
    WakeTrainCancel,
    DeleteWakeModel,
    FetchModels {
        profile_name: String,
        base_url: String,
        api_key: String,
    },
    DownloadVoice {
        voice_id: String,
    },
    CheckUpdate,
    InstallUpdate,
    /// Sent by the wake-word listener thread.
    WakeDetected,
    /// Open a media preview artifact from the UI (drag & drop, inline image
    /// click, gallery button). `sources` are local paths or http(s) URLs.
    OpenMedia {
        title: Option<String>,
        sources: Vec<String>,
    },
    Shutdown,
}

pub type BackendTx = Sender<BackendMsg>;

/// One-shot request from the UI/CLI/IPC to the wake listener thread to save
/// its current ring buffer (false-trigger = "wrong", near-miss = "miss").
#[derive(Clone, Debug)]
pub struct WakeSaveRequest {
    /// "wrong" | "miss"
    pub kind: String,
    pub note: String,
    pub at: Instant,
    /// Optional explicit path to save to (tests); empty = auto path.
    pub out_path: String,
}

/// Live state of the overlay/orb process (O1–O13). Kept in `SharedState` so
/// the tray, CLI and UI can show status without talking to the socket.
#[derive(Clone, Debug)]
pub struct OverlayState {
    /// Overlay process is running and answered `ready`.
    pub running: bool,
    /// Overlay process is usable (running, socket ok, QML loaded).
    pub available: bool,
    /// A scene is currently shown.
    pub active: bool,
    /// "interactive" | "passive" | "mixed"
    pub mode: String,
    pub title: String,
    pub scene_id: u64,
    pub since: Option<Instant>,
    /// Orb overlay state.
    pub orb_visible: bool,
    pub orb_pinned: bool,
    /// idle | arriving | listening | thinking | speaking | executing | awaiting | error | offline
    pub orb_state: String,
    pub orb_x: Option<f32>,
    pub orb_y: Option<f32>,
    pub orb_bubble_open: bool,
    pub last_error: Option<String>,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            running: false,
            available: false,
            active: false,
            mode: String::new(),
            title: String::new(),
            scene_id: 0,
            since: None,
            orb_visible: false,
            orb_pinned: false,
            orb_state: "idle".into(),
            orb_x: None,
            orb_y: None,
            orb_bubble_open: false,
            last_error: None,
        }
    }
}

pub struct SharedState {
    pub config: Config,
    pub state: AssistantState,
    /// 0..=1 audio level used by the orb.
    pub level: f32,
    pub status: String,
    pub conversation: Vec<ChatMessage>,
    pub activity: Vec<ActivityItem>,
    pub skills: Vec<SkillInfo>,
    pub diffs: Vec<DiffEntry>,
    pub facts: Vec<MemoryFact>,
    pub notes: Vec<NoteInfo>,
    /// Bumped whenever `facts` / `notes` are replaced from the DB (or a
    /// mutation fails). The Memory tab uses these to reconcile optimistic
    /// delete state even when the backend was busy when Delete was clicked.
    pub facts_epoch: u64,
    pub notes_epoch: u64,
    pub inbox: Vec<InboxItem>,
    pub jobs: Vec<JobInfo>,
    /// Recent job execution history (newest first), capped by
    /// `jobs.history_limit`.
    pub job_runs: Vec<JobRunInfo>,
    /// Result of the most recent Jobs UI save request (matched by nonce).
    pub job_save_result: Option<JobSaveResult>,
    /// In-app wake-word training progress + current custom-model info.
    pub wake_train: WakeTrainState,
    /// Pending one-shot request for the wake listener ring buffer (CLI/UI).
    pub wake_save_request: Option<WakeSaveRequest>,
    /// True while a wake-origin turn is being recorded/verified (W4). The orb
    /// shows "listening" during this phase so the user knows Xyrion woke up;
    /// the worker hides it immediately when verification rejects.
    pub wake_verifying: bool,
    /// v0.13 live STT interim transcript while the user is speaking (shown in
    /// the composer/chat). Cleared when the final transcript arrives.
    pub voice_interim: String,
    /// v0.15 Gemini Live assistant transcript while the model is speaking.
    /// Shown as a live caption in chat/orb, cleared when the turn ends.
    pub assistant_interim: String,
    /// One-time notice when automatic screen context fell back to OCR because
    /// the active profile has no vision support.
    pub screen_fallback_notified: bool,
    /// Overlay/orb live state (O1–O13).
    pub overlay: OverlayState,
    /// While `Some(t)` with `t > now`, the custom personal wake model is
    /// bypassed (auto falls back to KWS/Whisper) after repeated wake false
    /// triggers (e.g. fan/room noise scoring above the model threshold).
    pub wake_custom_suppressed_until: Option<Instant>,
    /// While `Some(t)` with `t > now`, all wake listening is paused after a
    /// burst of false triggers (non-wake transcripts from wake-origin turns).
    pub wake_paused_until: Option<Instant>,
    pub confirm: Option<ConfirmRequest>,
    pub confirm_waiters: HashMap<u64, Sender<bool>>,
    pub input_request: Option<InputRequest>,
    pub input_waiters: HashMap<u64, Sender<InputResponse>>,
    pub toasts: Vec<Toast>,
    pub usage: UsageStats,
    next_id: u64,
    pub cancel: Arc<AtomicBool>,
    pub repaint: Option<egui::Context>,
    pub active_session: String,
    /// v0.18 session history: list shown in sidebar + Sessions page.
    pub sessions: Vec<crate::db::SessionSummary>,
    /// Session currently previewed read-only (Some) — user must click
    /// "Lanjutkan" before the worker switches `active_session`.
    pub viewing_session: Option<String>,
    /// Last search query for the session list ("" = all).
    pub session_query: String,
    pub thinking: ThinkingState,
    pub model_catalog: Vec<ModelEntry>,
    pub model_catalog_for: Option<String>,
    pub model_catalog_loading: bool,
    pub model_catalog_error: Option<String>,
    pub voice_catalog: Vec<VoiceOption>,
    pub artifacts: Vec<Artifact>,
    pub update: UpdateState,
    /// Incremented when the UI should surface (and focus) the main window.
    pub window_show_request: u64,
    /// Incremented when the UI should switch to the Chat tab and surface the
    /// window (scheduled `chat`/`ask`/`notify` deliveries).
    pub focus_chat_request: u64,
    pub last_prompt_tokens: Option<u64>,
}

impl SharedState {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            state: AssistantState::Booting,
            level: 0.0,
            status: String::new(),
            conversation: Vec::new(),
            activity: Vec::new(),
            skills: Vec::new(),
            diffs: Vec::new(),
            facts: Vec::new(),
            notes: Vec::new(),
            facts_epoch: 0,
            notes_epoch: 0,
            inbox: Vec::new(),
            jobs: Vec::new(),
            job_runs: Vec::new(),
            job_save_result: None,
            wake_train: WakeTrainState::default(),
            wake_save_request: None,
            wake_verifying: false,
            voice_interim: String::new(),
            assistant_interim: String::new(),
            screen_fallback_notified: false,
            overlay: OverlayState::default(),
            wake_custom_suppressed_until: None,
            wake_paused_until: None,
            confirm: None,
            confirm_waiters: HashMap::new(),
            input_request: None,
            input_waiters: HashMap::new(),
            toasts: Vec::new(),
            usage: UsageStats::default(),
            next_id: 1,
            cancel: Arc::new(AtomicBool::new(false)),
            repaint: None,
            active_session: String::new(),
            sessions: Vec::new(),
            viewing_session: None,
            session_query: String::new(),
            thinking: ThinkingState::default(),
            model_catalog: Vec::new(),
            model_catalog_for: None,
            model_catalog_loading: false,
            model_catalog_error: None,
            voice_catalog: Vec::new(),
            artifacts: Vec::new(),
            update: UpdateState::default(),
            window_show_request: 0,
            focus_chat_request: 0,
            last_prompt_tokens: None,
        }
    }

    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn now_time() -> String {
        chrono::Local::now().format("%H:%M:%S").to_string()
    }

    pub fn set_state(&mut self, state: AssistantState, status: impl Into<String>) {
        self.state = state;
        self.status = status.into();
    }

    pub fn add_activity(
        &mut self,
        kind: ActivityKind,
        title: impl Into<String>,
        summary: impl Into<String>,
        detail: Option<String>,
        ok: bool,
    ) -> u64 {
        let id = self.next_id();
        let title = title.into();
        // Q3: never surface secrets in Activity (tool failures, API errors, …).
        let summary = crate::redaction::redact_secrets(&summary.into());
        let detail = detail.map(|d| crate::redaction::redact_secrets(&d));
        self.activity.push(ActivityItem {
            id,
            time: Self::now_time(),
            kind,
            title,
            summary,
            detail,
            ok,
        });
        let max = 400;
        if self.activity.len() > max {
            let excess = self.activity.len() - max;
            self.activity.drain(0..excess);
        }
        id
    }

    pub fn add_chat(&mut self, role: ChatRole, text: impl Into<String>, steps: Vec<String>) -> u64 {
        let time = Self::now_time();
        self.add_chat_with(role, text.into(), steps, None, &time)
    }

    /// Append a chat message with an explicit DB row id / timestamp (v0.18:
    /// restoring a past session from `messages`).
    pub fn add_chat_with(
        &mut self,
        role: ChatRole,
        text: String,
        steps: Vec<String>,
        db_id: Option<i64>,
        time: &str,
    ) -> u64 {
        let id = self.next_id();
        self.conversation.push(ChatMessage {
            id,
            role,
            text,
            time: time.to_string(),
            steps,
            error: false,
            thinking: None,
            db_id,
        });
        id
    }

    pub fn add_assistant_message(&mut self, text: impl Into<String>, steps: Vec<String>) {
        let text = text.into();
        let id = self.add_chat(ChatRole::Assistant, text.clone(), steps);
        if let Some(m) = self.conversation.iter_mut().find(|m| m.id == id) {
            m.error = false;
        }
    }

    pub fn toast(&mut self, text: impl Into<String>, error: bool) {
        let id = self.next_id();
        self.toasts.push(Toast {
            id,
            text: text.into(),
            error,
            created: Instant::now(),
        });
        if self.toasts.len() > 8 {
            let excess = self.toasts.len() - 8;
            self.toasts.drain(0..excess);
        }
    }

    pub fn set_confirm(&mut self, req: ConfirmRequest) {
        self.confirm = Some(req);
    }

    pub fn clear_confirm(&mut self) {
        self.confirm = None;
    }

    pub fn add_artifact(&mut self, title: impl Into<String>, content: impl Into<String>) -> u64 {
        let id = self.next_id();
        self.artifacts.push(Artifact {
            id,
            title: title.into(),
            content: content.into(),
            media: None,
            created: Self::now_time(),
            closed: false,
        });
        // Keep the last 50 artifacts in memory.
        if self.artifacts.len() > 50 {
            let excess = self.artifacts.len() - 50;
            self.artifacts.drain(0..excess);
        }
        id
    }

    /// Add a media-preview artifact (single item or gallery). Returns its id.
    pub fn add_media_artifact(
        &mut self,
        title: impl Into<String>,
        spec: crate::media::MediaSpec,
    ) -> u64 {
        let id = self.next_id();
        self.artifacts.push(Artifact {
            id,
            title: title.into(),
            content: String::new(),
            media: Some(spec),
            created: Self::now_time(),
            closed: false,
        });
        if self.artifacts.len() > 50 {
            let excess = self.artifacts.len() - 50;
            self.artifacts.drain(0..excess);
        }
        id
    }

    pub fn last_assistant_thinking_mut(&mut self) -> Option<&mut String> {
        self.conversation
            .iter_mut()
            .rev()
            .find(|m| m.role == ChatRole::Assistant)
            .and_then(|m| m.thinking.as_mut())
    }
}

/// Deliver an answer to a pending confirmation (called from UI thread).
pub fn resolve_confirm(shared: &Shared, id: u64, approved: bool) -> bool {
    let waiter = {
        let mut s = shared.lock().unwrap_or_else(|p| p.into_inner());
        if s.confirm.as_ref().map(|c| c.id) == Some(id) {
            s.confirm = None;
        }
        s.confirm_waiters.remove(&id)
    };
    if let Some(tx) = waiter {
        let _ = tx.send(approved);
        true
    } else {
        false
    }
}

/// Ask the user to confirm an action. Returns true when approved.
pub fn ask_confirm(
    shared: &Shared,
    category: &str,
    title: &str,
    detail: &str,
    timeout: std::time::Duration,
) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = with_shared(shared, |s| {
        let id = s.next_id();
        s.set_confirm(ConfirmRequest {
            id,
            category: category.to_string(),
            title: title.to_string(),
            detail: detail.to_string(),
        });
        s.confirm_waiters.insert(id, tx);
        s.state = AssistantState::AwaitingConfirm;
        id
    });
    let approved = rx.recv_timeout(timeout).unwrap_or(false);
    with_shared(shared, |s| {
        s.confirm_waiters.remove(&id);
        if s.confirm.as_ref().map(|c| c.id) == Some(id) {
            s.confirm = None;
        }
    });
    approved
}

/// Register a user-input request and return its id plus the channel the worker
/// waits on. Sets `AssistantState::AwaitingInput` (only called for foreground
/// turns; background jobs must refuse input tools before this point).
pub fn register_input(shared: &Shared, mut req: InputRequest) -> (u64, Receiver<InputResponse>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = with_shared(shared, |s| {
        let id = s.next_id();
        req.id = id;
        s.input_request = Some(req);
        s.input_waiters.insert(id, tx);
        s.state = AssistantState::AwaitingInput;
        id
    });
    (id, rx)
}

/// Deliver the user's answer (or cancellation) to the waiting worker. Called
/// directly from the UI thread, like `resolve_confirm`.
pub fn resolve_input(shared: &Shared, id: u64, response: InputResponse) -> bool {
    let waiter = {
        let mut s = shared.lock().unwrap_or_else(|p| p.into_inner());
        if s.input_request.as_ref().map(|r| r.id) == Some(id) {
            s.input_request = None;
        }
        s.input_waiters.remove(&id)
    };
    let delivered = if let Some(tx) = waiter {
        let _ = tx.send(response);
        true
    } else {
        false
    };
    with_shared(shared, |_| {});
    delivered
}

/// Remove a pending request without delivering an answer (used when the worker
/// aborts due to Stop/Shutdown).
pub fn clear_input_request(shared: &Shared, id: u64) {
    let _ = resolve_input(shared, id, InputResponse::Cancelled);
}
