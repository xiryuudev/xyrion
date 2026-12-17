use crate::config::Config;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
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
    pub kind: String,
    pub next_run: String,
    pub interval_s: Option<i64>,
    pub enabled: bool,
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

#[derive(Debug)]
pub enum BackendMsg {
    UserText { text: String, speak: bool },
    StartListening,
    Stop,
    Confirm { id: u64, approved: bool },
    SettingsChanged,
    ReloadSkills,
    RunSkillTest { slug: String, args_json: String },
    DeleteFact(i64),
    AddFact(String),
    DeleteNote(i64),
    DeleteJob(i64),
    MarkInboxRead(i64),
    ClearInbox,
    RollbackDiff(u64),
    NewSession,
    RunJob(i64),
    Shutdown,
}

pub type BackendTx = Sender<BackendMsg>;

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
    pub inbox: Vec<InboxItem>,
    pub jobs: Vec<JobInfo>,
    pub confirm: Option<ConfirmRequest>,
    pub confirm_waiters: HashMap<u64, Sender<bool>>,
    pub toasts: Vec<Toast>,
    pub usage: UsageStats,
    next_id: u64,
    pub cancel: Arc<AtomicBool>,
    pub repaint: Option<egui::Context>,
    pub active_session: String,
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
            inbox: Vec::new(),
            jobs: Vec::new(),
            confirm: None,
            confirm_waiters: HashMap::new(),
            toasts: Vec::new(),
            usage: UsageStats::default(),
            next_id: 1,
            cancel: Arc::new(AtomicBool::new(false)),
            repaint: None,
            active_session: String::new(),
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
        self.activity.push(ActivityItem {
            id,
            time: Self::now_time(),
            kind,
            title: title.into(),
            summary: summary.into(),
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
        let id = self.next_id();
        self.conversation.push(ChatMessage {
            id,
            role,
            text: text.into(),
            time: Self::now_time(),
            steps,
            error: false,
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
