//! Xyrion desktop UI: holographic compact orb + full dashboard.
//!
//! Entry point: [`run`]. The app locks `Shared` once per frame to clone only the
//! data the visible view needs ([`Snapshot`]), then draws everything without
//! holding the mutex. The orb is rendered by [`orb`] (custom WGSL via wgpu, with
//! an egui fallback), and the settings tab edits a local draft that is only
//! written on Save.

pub mod activity;
pub mod artifacts;
pub mod chat;
pub mod compact;
pub mod dashboard;
pub mod diff;
pub mod icon;
pub mod inbox;
pub mod input;
pub mod jobs;
pub mod markdown;
pub mod media;
pub mod memory;
pub mod orb;
pub mod overlay;
pub mod settings;
pub mod skills;
pub mod theme;
pub mod tray;
pub mod wake_train;
pub mod widgets;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, Stroke, Ui,
    UiBuilder, Vec2,
};
use eframe::NativeOptions;

use crate::config::{AppPaths, Config, UiConfig};
use crate::i18n::{resolve, t, Lang};
use crate::state::{
    ActivityItem, Artifact, AssistantState, BackendMsg, BackendTx, ChatMessage, ConfirmRequest,
    DiffEntry, InboxItem, InputRequest, JobInfo, JobRunInfo, JobSaveResult, MemoryFact, ModelEntry,
    NoteInfo, Shared, SkillInfo, ThinkingState, Toast, UpdateState, UsageStats, VoiceOption,
    WakeTrainState,
};

use self::orb::{Orb, OrbFrame};
use self::overlay::OverlayUi;
use self::theme::Theme;

// ─────────────────────────────── boot ───────────────────────────────────────

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes" || v == "on"
        })
        .unwrap_or(false)
}

fn screenshot_path_from_env() -> Option<String> {
    std::env::var("XYRION_UI_SCREENSHOT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse `"WIDTHxHEIGHT"` into a positive size (hidden screenshot hook).
fn parse_size(raw: &str) -> Option<(f32, f32)> {
    let lower = raw.trim().to_ascii_lowercase();
    let (w, h) = lower.split_once('x')?;
    let w: f32 = w.trim().parse().ok()?;
    let h: f32 = h.trim().parse().ok()?;
    if (200.0..=8000.0).contains(&w) && (200.0..=8000.0).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

fn screenshot_tab_from_env() -> Option<String> {
    std::env::var("XYRION_UI_SCREENSHOT_TAB")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Launch the GUI. Builds borderless [`NativeOptions`] from the saved config
/// (plus the hidden screenshot test hooks) and runs eframe.
pub fn run(shared: Shared, tx: BackendTx, paths: AppPaths) -> Result<(), String> {
    let cfg = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.clone()
    };

    // Hidden screenshot self-test hooks.
    let shot_path = screenshot_path_from_env();
    let shot_tab = screenshot_tab_from_env();
    let shot_full = env_flag("XYRION_UI_SCREENSHOT_FULL");

    // winit's Wayland backend cannot hide/show toplevel windows (`set_visible`
    // is a no-op), which breaks hide-to-tray and start-hidden. When the tray is
    // enabled and an X server (XWayland) is available, run the window through
    // X11 so hide/reveal works; the original Wayland environment is restored as
    // soon as the window/event loop exists (so clipboard/screenshot helpers
    // still talk to Wayland).
    let saved_wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let saved_wayland_socket = std::env::var("WAYLAND_SOCKET").ok();
    let wayland_present = saved_wayland_display.is_some() || saved_wayland_socket.is_some();
    let orb_mode_start = cfg.ui.window_mode == "orb";
    let force_x11 = (cfg.ui.tray_enabled || orb_mode_start)
        && shot_path.is_none()
        && wayland_present
        && std::env::var_os("DISPLAY").is_some();
    if force_x11 {
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
    }
    let expanded = cfg.ui.window_mode == "full"
        || shot_full
        || (shot_path.is_some()
            && shot_tab
                .as_deref()
                .map(|tab| tab != "chat")
                .unwrap_or(false));
    let mut initial_size = window_size_for(expanded, &cfg.ui);
    // Optional hidden testing hook: override the frame size for tall/wide
    // screenshots, e.g. XYRION_UI_SCREENSHOT_SIZE=1180x1600.
    if let Ok(raw) = std::env::var("XYRION_UI_SCREENSHOT_SIZE") {
        if let Some((w, h)) = parse_size(&raw) {
            initial_size = Vec2::new(w, h);
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Xyrion")
        .with_app_id("xyrion")
        .with_icon(icon::app_icon())
        .with_decorations(false)
        .with_transparent(false)
        .with_resizable(true)
        .with_inner_size(initial_size);
    // The compact orb is a fixed-size floating window. Setting min == max makes
    // tiling compositors (e.g. niri) open it floating at exactly that size.
    // The dashboard is resizable, except in screenshot self-test mode where we
    // pin the exact 1180×780 frame.
    if !expanded || shot_path.is_some() {
        viewport = viewport
            .with_min_inner_size(initial_size)
            .with_max_inner_size(initial_size);
    } else {
        viewport = viewport
            .with_min_inner_size(Vec2::new(900.0, 600.0))
            .with_max_inner_size(Vec2::new(10_000.0, 10_000.0));
    }
    if cfg.ui.always_on_top {
        viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnTop);
    }

    let tray = tray::TrayState::spawn(cfg.ui.tray_enabled && shot_path.is_none());
    let hide_supported = !wayland_present || force_x11;
    let start_hidden = ((tray.active && cfg.ui.start_hidden) || orb_mode_start)
        && shot_path.is_none()
        && hide_supported;
    if start_hidden {
        viewport = viewport.with_visible(false);
    }

    let options = NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Xyrion",
        options,
        Box::new(move |cc| {
            // The event loop/window already exist at this point; restore the
            // Wayland variables for child processes (wl-copy, ...).
            if let Some(value) = saved_wayland_display.as_deref() {
                std::env::set_var("WAYLAND_DISPLAY", value);
            }
            if let Some(value) = saved_wayland_socket.as_deref() {
                std::env::set_var("WAYLAND_SOCKET", value);
            }
            Ok(Box::new(App::new(
                cc,
                shared,
                tx,
                paths,
                tray,
                start_hidden,
                hide_supported,
            )))
        }),
    )
    .map_err(|e| format!("eframe: {e}"))
}

/// Window size for compact vs dashboard mode.
pub fn window_size_for(expanded: bool, ui: &UiConfig) -> Vec2 {
    if expanded {
        Vec2::new(1180.0, 780.0)
    } else {
        Vec2::splat(ui.compact_size.clamp(300.0, 700.0))
    }
}

/// Switch compact ↔ dashboard, resizing the window via `ViewportCommand::InnerSize`.
pub fn set_expanded(ctx: &egui::Context, expanded: &mut bool, target: bool, ui: &UiConfig) {
    if *expanded == target {
        return;
    }
    *expanded = target;
    let size = window_size_for(target, ui);
    if target {
        // Dashboard: resizable, comfortably sized.
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(Vec2::new(900.0, 600.0)));
        ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(Vec2::new(
            10_000.0, 10_000.0,
        )));
    } else {
        // Compact: fixed-size square orb (opens floating on tiling compositors).
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(size));
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
    ctx.request_repaint();
}

// ─────────────────────────────── tabs ───────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Chat,
    Activity,
    Skills,
    Diff,
    Memory,
    Inbox,
    Jobs,
    Settings,
}

impl Tab {
    pub fn from_env(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "activity" | "aktivitas" => Tab::Activity,
            "skills" | "skill" => Tab::Skills,
            "diff" => Tab::Diff,
            "memory" | "memori" => Tab::Memory,
            "inbox" => Tab::Inbox,
            "jobs" | "job" | "terjadwal" => Tab::Jobs,
            "settings" | "pengaturan" => Tab::Settings,
            _ => Tab::Chat,
        }
    }
}

/// i18n key for an assistant state label.
pub fn state_key(state: AssistantState) -> &'static str {
    match state {
        AssistantState::Booting => "state_booting",
        AssistantState::Idle => "state_idle",
        AssistantState::Listening => "state_listening",
        AssistantState::Thinking => "state_thinking",
        AssistantState::Executing => "state_executing",
        AssistantState::Speaking => "state_speaking",
        AssistantState::AwaitingConfirm => "state_awaiting_confirm",
        AssistantState::AwaitingInput => "state_awaiting_input",
        AssistantState::Error => "state_error",
        AssistantState::Offline => "state_offline",
    }
}

fn tab_key(tab: Tab) -> &'static str {
    match tab {
        Tab::Chat => "tab_chat",
        Tab::Activity => "tab_activity",
        Tab::Skills => "tab_skills",
        Tab::Diff => "tab_diff",
        Tab::Memory => "tab_memory",
        Tab::Inbox => "tab_inbox",
        Tab::Jobs => "tab_jobs",
        Tab::Settings => "tab_settings",
    }
}

// ─────────────────────────────── per-frame snapshot ─────────────────────────

/// Data cloned out of `Shared` for one frame. Only the heavy slices needed by
/// the visible view are cloned (the mutex is held for the clone only).
pub struct Snapshot {
    pub config: Config,
    pub state: AssistantState,
    pub level: f32,
    pub status: String,
    /// v0.13 live STT interim transcript (composer/chat), empty when idle.
    pub voice_interim: String,
    pub conversation: Vec<ChatMessage>,
    pub activity: Vec<ActivityItem>,
    pub skills: Vec<SkillInfo>,
    pub diffs: Vec<DiffEntry>,
    pub facts: Vec<MemoryFact>,
    pub notes: Vec<NoteInfo>,
    /// Epochs of the shared facts/notes lists (always captured, like
    /// `job_runs`) so the Memory tab can reconcile optimistic deletes.
    pub facts_epoch: u64,
    pub notes_epoch: u64,
    pub inbox: Vec<InboxItem>,
    pub jobs: Vec<JobInfo>,
    /// Recent job execution history (always cloned: capturing it only for the
    /// Jobs tab left the first Jobs frame with stale/empty history whenever the
    /// tab was switched after the snapshot had been captured).
    pub job_runs: Vec<JobRunInfo>,
    /// Result of the most recent Jobs UI save; matched by nonce in the Jobs tab.
    pub job_save_result: Option<JobSaveResult>,
    /// Live wake-word training progress + current personal-model info (always
    /// cloned, like `job_runs`, so Settings → Voice & wake is current even
    /// when the tab is opened after a run started).
    pub wake_train: WakeTrainState,
    pub confirm: Option<ConfirmRequest>,
    pub input_request: Option<InputRequest>,
    pub toasts: Vec<Toast>,
    pub usage: UsageStats,
    pub active_session: String,
    pub cancel: Arc<AtomicBool>,
    pub thinking: ThinkingState,
    pub model_catalog: Vec<ModelEntry>,
    pub model_catalog_for: Option<String>,
    pub model_catalog_loading: bool,
    pub model_catalog_error: Option<String>,
    pub voice_catalog: Vec<VoiceOption>,
    pub artifacts: Vec<Artifact>,
    pub update: UpdateState,
    pub window_show_request: u64,
    /// Incremented by the backend when a scheduled chat/ask/notify should pull
    /// the UI to the Chat tab and surface the window.
    pub focus_chat_request: u64,
    pub last_prompt_tokens: Option<u64>,
}

impl Snapshot {
    fn capture(shared: &Shared, expanded: bool, tab: Tab) -> Self {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        let mut snap = Snapshot {
            config: s.config.clone(),
            state: s.state,
            level: s.level,
            status: s.status.clone(),
            voice_interim: s.voice_interim.clone(),
            conversation: Vec::new(),
            activity: Vec::new(),
            skills: Vec::new(),
            diffs: Vec::new(),
            facts: Vec::new(),
            notes: Vec::new(),
            facts_epoch: s.facts_epoch,
            notes_epoch: s.notes_epoch,
            inbox: s.inbox.clone(),
            jobs: s.jobs.clone(),
            job_runs: s.job_runs.clone(),
            job_save_result: s.job_save_result.clone(),
            wake_train: s.wake_train.clone(),
            confirm: s.confirm.clone(),
            input_request: s.input_request.clone(),
            toasts: s.toasts.clone(),
            usage: s.usage.clone(),
            active_session: s.active_session.clone(),
            cancel: s.cancel.clone(),
            thinking: s.thinking.clone(),
            model_catalog: s.model_catalog.clone(),
            model_catalog_for: s.model_catalog_for.clone(),
            model_catalog_loading: s.model_catalog_loading,
            model_catalog_error: s.model_catalog_error.clone(),
            voice_catalog: s.voice_catalog.clone(),
            artifacts: s.artifacts.clone(),
            update: s.update.clone(),
            window_show_request: s.window_show_request,
            focus_chat_request: s.focus_chat_request,
            last_prompt_tokens: s.last_prompt_tokens,
        };
        if expanded {
            match tab {
                Tab::Chat => snap.conversation = s.conversation.clone(),
                Tab::Activity => snap.activity = s.activity.clone(),
                Tab::Skills => snap.skills = s.skills.clone(),
                Tab::Diff => snap.diffs = s.diffs.clone(),
                Tab::Memory => {
                    snap.facts = s.facts.clone();
                    snap.notes = s.notes.clone();
                }
                Tab::Jobs | Tab::Inbox | Tab::Settings => {}
            }
        }
        snap
    }
}

/// Immutable per-frame context shared by all panels.
pub struct Ctx<'a> {
    pub lang: Lang,
    pub theme: &'a Theme,
    pub snap: &'a Snapshot,
    pub shared: &'a Shared,
    pub tx: &'a BackendTx,
    pub paths: &'a AppPaths,
    pub orb: &'a Orb,
    pub orb_frame: OrbFrame,
    pub time: f32,
}

impl<'a> Ctx<'a> {
    /// Translate a key into the current UI language.
    pub fn t(&self, key: &str) -> &'static str {
        t(self.lang, key)
    }
}

// ─────────────────────────────── app ────────────────────────────────────────

#[derive(Default)]
struct ShotState {
    path: Option<String>,
    request_at: u64,
    requested: bool,
    saved: Arc<AtomicBool>,
    close_at: u64,
    close_sent: bool,
    reclose_at: u64,
    give_up_at: u64,
    warned: bool,
}

pub struct App {
    shared: Shared,
    tx: BackendTx,
    paths: AppPaths,
    orb: Orb,
    start: Instant,
    frame_no: u64,
    expanded: bool,
    tab: Tab,
    applied_accent: String,
    smoothed_level: f32,
    chat: chat::ChatUi,
    activity: activity::ActivityUi,
    skills: skills::SkillsUi,
    memory: memory::MemoryUi,
    jobs: jobs::JobsUi,
    settings: settings::SettingsUi,
    overlay: OverlayUi,
    shot: Option<ShotState>,
    tray: tray::TrayState,
    hidden: bool,
    hide_supported: bool,
    quitting: bool,
    last_show_request: u64,
    last_focus_chat_request: u64,
    /// `window_mode="orb"` fell back to the compact window (overlay unavailable).
    orb_fallback: bool,
    minimized_prev: bool,
    artifacts: artifacts::ArtifactWindows,
    input_ui: input::InputUi,
    media_ui: media::MediaUi,
    last_input_request: u64,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Shared,
        tx: BackendTx,
        paths: AppPaths,
        tray: tray::TrayState,
        hidden: bool,
        hide_supported: bool,
    ) -> Self {
        let cfg = {
            let mut s = shared.lock().unwrap_or_else(|p| p.into_inner());
            s.repaint = Some(cc.egui_ctx.clone());
            s.config.clone()
        };

        // Hidden screenshot test hooks.
        let shot_path = screenshot_path_from_env();
        let shot_tab = screenshot_tab_from_env();
        let shot_full = env_flag("XYRION_UI_SCREENSHOT_FULL");
        let shot = shot_path.map(|path| {
            let request_at = std::env::var("XYRION_UI_SCREENSHOT_FRAME")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(45)
                .max(4);
            ShotState {
                path: Some(path),
                request_at,
                requested: false,
                saved: Arc::new(AtomicBool::new(false)),
                close_at: 0,
                close_sent: false,
                reclose_at: 0,
                give_up_at: 0,
                warned: false,
            }
        });
        let expanded = cfg.ui.window_mode == "full"
            || shot_full
            || (shot.is_some()
                && shot_tab
                    .as_deref()
                    .map(|tab| tab != "chat")
                    .unwrap_or(false));
        let tab = shot_tab.as_deref().map(Tab::from_env).unwrap_or(Tab::Chat);

        let theme = Theme::from_config(&cfg.ui);
        theme.apply(&cc.egui_ctx);

        // Orb: GPU shader if possible, egui-painted fallback otherwise.
        let orb = Orb::new(cc.wgpu_render_state.as_ref());

        Self {
            shared,
            tx,
            paths,
            orb,
            start: Instant::now(),
            frame_no: 0,
            expanded,
            tab,
            applied_accent: cfg.ui.accent.clone(),
            smoothed_level: 0.0,
            chat: chat::ChatUi::default(),
            activity: activity::ActivityUi::default(),
            skills: skills::SkillsUi::default(),
            memory: memory::MemoryUi::default(),
            jobs: jobs::JobsUi::default(),
            settings: settings::SettingsUi::new(&cfg),
            overlay: OverlayUi::default(),
            shot,
            tray,
            hidden,
            hide_supported,
            quitting: false,
            last_show_request: 0,
            last_focus_chat_request: 0,
            orb_fallback: false,
            minimized_prev: false,
            artifacts: artifacts::ArtifactWindows::default(),
            input_ui: input::InputUi::default(),
            media_ui: media::MediaUi::new(),
            last_input_request: 0,
        }
    }

    /// Open the full dashboard window (from orb double-click, bubble, menu or tray).
    fn open_dashboard(&mut self, ctx: &egui::Context, ui: &UiConfig) {
        self.tab = Tab::Chat;
        set_expanded(ctx, &mut self.expanded, true, ui);
        self.reveal_window(ctx, false, ui);
        ctx.request_repaint();
    }

    /// Turn overlay/orb events from the QML process into app actions.
    fn handle_overlay_events(
        &mut self,
        ctx: &egui::Context,
        events: Vec<serde_json::Value>,
        ui: &UiConfig,
    ) {
        use serde_json::Value;
        for ev in events {
            let name = ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
            match name {
                "closed" => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.active = false;
                        s.overlay.mode.clear();
                        s.overlay.title.clear();
                        s.overlay.since = None;
                        s.overlay.orb_bubble_open = false;
                    });
                }
                "doc_page" => {
                    let doc_id = ev
                        .get("doc_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let index = ev.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    if std::env::var_os("XYRION_DOC_DEBUG").is_some() {
                        eprintln!("xyrion: doc_page event doc_id={doc_id} index={index}");
                    }
                    let cfg = self
                        .shared
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .config
                        .documents
                        .clone();
                    if let Err(e) = crate::media::document::handle_page_event(
                        &self.shared,
                        &cfg,
                        &doc_id,
                        index,
                    ) {
                        eprintln!("xyrion: render halaman dokumen gagal: {e}");
                    }
                    ctx.request_repaint();
                }
                "action" => {
                    let label = ev
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if !label.is_empty() {
                        let _ = self.tx.send(BackendMsg::UserText {
                            text: format!("[overlay] {label}"),
                            speak: true,
                        });
                    }
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.active = false;
                        s.overlay.mode.clear();
                        s.overlay.title.clear();
                        s.overlay.since = None;
                    });
                    ctx.request_repaint();
                }
                "orb_click" => {
                    let open = self
                        .shared
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .overlay
                        .orb_bubble_open;
                    let cmd = if open { "bubble-close" } else { "bubble" };
                    let _ = crate::overlay::orb_cli(cmd, &self.shared, &self.tx);
                    ctx.request_repaint();
                }
                "orb_double_click" | "orb_bubble_dashboard" => {
                    let _ = crate::overlay::orb_cli("bubble-close", &self.shared, &self.tx);
                    self.open_dashboard(ctx, ui);
                }
                "orb_menu" => {
                    let item = ev.get("item").and_then(|v| v.as_str()).unwrap_or("");
                    match item {
                        "wrong" | "miss" => {
                            crate::state::with_shared(&self.shared, |s| {
                                s.wake_save_request = Some(crate::state::WakeSaveRequest {
                                    kind: item.to_string(),
                                    note: String::new(),
                                    at: std::time::Instant::now(),
                                    out_path: String::new(),
                                });
                            });
                            ctx.request_repaint();
                        }
                        "pin" => {
                            let pinned = self
                                .shared
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .config
                                .ui
                                .orb_pin;
                            let cmd = if pinned { "unpin" } else { "pin" };
                            let _ = crate::overlay::orb_cli(cmd, &self.shared, &self.tx);
                            ctx.request_repaint();
                        }
                        "clear" => {
                            crate::overlay::clear_and_hide(&self.shared);
                            ctx.request_repaint();
                        }
                        "dashboard" => self.open_dashboard(ctx, ui),
                        "quit" => self.quit(ctx),
                        _ => {}
                    }
                }
                "orb_moved" => {
                    let x = ev.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                    let y = ev.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                    if x > 0.0 || y > 0.0 {
                        crate::overlay::record_orb_moved(&self.shared, x, y);
                    }
                }
                "orb_bubble_send" => {
                    let text = ev
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.orb_bubble_open = false;
                    });
                    if !text.is_empty() {
                        let _ = self.tx.send(BackendMsg::UserText { text, speak: true });
                    }
                    ctx.request_repaint();
                }
                "orb_bubble_mic" => {
                    let listening = ev
                        .get("listening")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if listening {
                        let _ = self.tx.send(BackendMsg::StartListening);
                    } else {
                        let _ = self.tx.send(BackendMsg::Stop);
                    }
                    ctx.request_repaint();
                }
                "orb_bubble_close" => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.orb_bubble_open = false;
                    });
                    ctx.request_repaint();
                }
                "orb_right_click" | "orb_bubble_open" => {
                    if name == "orb_bubble_open" {
                        crate::state::with_shared(&self.shared, |s| {
                            s.overlay.orb_bubble_open = true;
                        });
                    }
                }
                "orb_hidden" => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.orb_visible = false;
                        s.overlay.orb_bubble_open = false;
                    });
                }
                "error" => {
                    let msg = ev
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("overlay error")
                        .to_string();
                    crate::state::with_shared(&self.shared, |s| {
                        s.overlay.last_error = Some(msg.clone());
                    });
                    eprintln!("xyrion overlay error: {msg}");
                }
                "ready" | "disconnected" | "orb_action" => {}
                _ => {
                    let _ = Value::Null;
                }
            }
        }
    }

    fn reveal_window(&mut self, ctx: &egui::Context, compact_if_hidden: bool, ui: &UiConfig) {
        let was_hidden = self.hidden;
        if was_hidden && compact_if_hidden {
            set_expanded(ctx, &mut self.expanded, false, ui);
        }
        if was_hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            self.hidden = false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        self.hidden = true;
        ctx.request_repaint();
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        let _ = self.tx.send(BackendMsg::Shutdown);
        crate::overlay::shutdown();
        self.tray.shutdown();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Hidden screenshot hook: after N frames, ask eframe for a framebuffer
    /// screenshot, save it as PNG, then close the viewport so the process ends.
    fn handle_screenshot(&mut self, ctx: &egui::Context) {
        let Some(shot) = self.shot.as_mut() else {
            return;
        };
        let Some(path) = shot.path.clone() else {
            return;
        };
        if !shot.requested && self.frame_no >= shot.request_at {
            shot.requested = true;
            shot.close_at = self.frame_no + 8;
            shot.give_up_at = self.frame_no + 600;
            let saved = shot.saved.clone();
            let ctx2 = ctx.clone();
            let path2 = path.clone();
            let cb = egui::ScreenshotCallback::new(move |image: Arc<egui::ColorImage>| {
                let [w, h] = image.resolution();
                let mut rgba: Vec<u8> = Vec::with_capacity(w * h * 4);
                for px in image.pixels() {
                    let [r, g, b, a] = px.to_srgba_unmultiplied();
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
                match image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
                    Some(img) => {
                        let target = std::path::Path::new(&path2);
                        if let Some(parent) = target.parent() {
                            if !parent.as_os_str().is_empty() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                        }
                        match img.save(target) {
                            Ok(()) => eprintln!("xyrion ui: screenshot saved: {path2} ({w}x{h})"),
                            Err(e) => eprintln!("xyrion ui: screenshot save failed: {e}"),
                        }
                    }
                    None => eprintln!("xyrion ui: screenshot buffer mismatch"),
                }
                saved.store(true, Ordering::SeqCst);
                ctx2.request_repaint();
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
        }
        if !shot.requested {
            return;
        }
        let saved = shot.saved.load(Ordering::SeqCst);
        if saved {
            if !shot.close_sent && self.frame_no >= shot.close_at {
                shot.close_sent = true;
                shot.reclose_at = self.frame_no + 90;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if shot.close_sent && self.frame_no >= shot.reclose_at {
                shot.reclose_at = self.frame_no + 90;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if self.frame_no >= shot.give_up_at {
            if !shot.warned {
                shot.warned = true;
                eprintln!(
                    "xyrion ui: screenshot was not delivered in time; closing viewport anyway"
                );
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frame_no = self.frame_no.wrapping_add(1);
        let now = self.start.elapsed().as_secs_f32();

        // Clone what this frame needs, then release the shared lock.
        let snap = Snapshot::capture(&self.shared, self.expanded, self.tab);
        let lang = resolve(&snap.config.ui.language);
        let theme = Theme::from_config(&snap.config.ui);
        let mctx = crate::media::MediaCtx::from_config(&self.paths, &snap.config);
        self.media_ui.set_lang(lang);
        if self.applied_accent != snap.config.ui.accent {
            theme.apply(&ctx);
            self.applied_accent = snap.config.ui.accent.clone();
        }
        let orb_mode = snap.config.ui.window_mode == "orb";
        // Overlay/orb: keep the QML process in sync with app state; in orb mode
        // `fallback=true` means the overlay is unavailable and the compact
        // window should take over.
        let mut orb_fallback = false;
        if self.shot.is_none() {
            orb_fallback = crate::overlay::sync_orb(&self.shared);
        }
        let orb_events = crate::overlay::drain_events();
        self.handle_overlay_events(&ctx, orb_events, &snap.config.ui);

        // Drag & drop anywhere on the main window: open a media preview for
        // the dropped files (multiple files become a gallery). Drops on an
        // artifact viewport are handled inside `ArtifactWindows::show`.
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_string_lossy().to_string())
                .collect()
        });
        if !dropped.is_empty() {
            let _ = self.tx.send(BackendMsg::OpenMedia {
                title: None,
                sources: dropped,
            });
        }

        // ── Tray actions, hide/show requests and close handling ──────────
        for action in self.tray.poll() {
            match action {
                tray::TrayAction::Show => {
                    self.reveal_window(&ctx, true, &snap.config.ui);
                }
                tray::TrayAction::NewChat => {
                    let _ = self.tx.send(BackendMsg::NewSession);
                    self.tab = Tab::Chat;
                    set_expanded(&ctx, &mut self.expanded, true, &snap.config.ui);
                    self.reveal_window(&ctx, false, &snap.config.ui);
                }
                tray::TrayAction::Settings => {
                    self.tab = Tab::Settings;
                    set_expanded(&ctx, &mut self.expanded, true, &snap.config.ui);
                    self.reveal_window(&ctx, false, &snap.config.ui);
                    // The snapshot was captured before this tab change; repaint
                    // so the sidebar highlight, top-bar breadcrumb and tab data
                    // all come from a frame captured with the new tab.
                    ctx.request_repaint();
                }
                tray::TrayAction::Trigger => {
                    let _ = self.tx.send(BackendMsg::StartListening);
                    ctx.request_repaint();
                }
                tray::TrayAction::Wrong | tray::TrayAction::Miss => {
                    let kind = if matches!(action, tray::TrayAction::Wrong) {
                        "wrong"
                    } else {
                        "miss"
                    };
                    crate::state::with_shared(&self.shared, |s| {
                        s.wake_save_request = Some(crate::state::WakeSaveRequest {
                            kind: kind.to_string(),
                            note: String::new(),
                            at: std::time::Instant::now(),
                            out_path: String::new(),
                        });
                    });
                    ctx.request_repaint();
                }
                tray::TrayAction::PauseWake => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.wake_paused_until =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(3600));
                        s.toast("Wake dijeda 1 jam".to_string(), false);
                    });
                    ctx.request_repaint();
                }
                tray::TrayAction::ResumeWake => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.wake_paused_until = None;
                        s.wake_custom_suppressed_until = None;
                        s.toast("Wake dilanjutkan".to_string(), false);
                    });
                    ctx.request_repaint();
                }
                tray::TrayAction::OrbToggle => {
                    if let Err(e) = crate::overlay::orb_cli("toggle", &self.shared, &self.tx) {
                        crate::state::with_shared(&self.shared, |s| {
                            s.toast(format!("Orb: {e}"), true)
                        });
                    }
                    ctx.request_repaint();
                }
                tray::TrayAction::OrbPin => {
                    let pinned = self
                        .shared
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .config
                        .ui
                        .orb_pin;
                    let cmd = if pinned { "unpin" } else { "pin" };
                    if let Err(e) = crate::overlay::orb_cli(cmd, &self.shared, &self.tx) {
                        crate::state::with_shared(&self.shared, |s| {
                            s.toast(format!("Orb: {e}"), true)
                        });
                    }
                    ctx.request_repaint();
                }
                tray::TrayAction::ClearOverlay => {
                    crate::overlay::clear_and_hide(&self.shared);
                    ctx.request_repaint();
                }
                tray::TrayAction::Quit => self.quit(&ctx),
            }
        }
        if snap.window_show_request != self.last_show_request {
            self.last_show_request = snap.window_show_request;
            if orb_mode {
                // Orb mode: the orb (or compact fallback) surfaces instead of
                // opening a window. Fallback is handled below.
                ctx.request_repaint();
            } else if self.hidden {
                self.reveal_window(&ctx, true, &snap.config.ui);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        // Orb-mode fallback: overlay unavailable → compact 420×420 window for
        // active turns; hide it again if the overlay recovers.
        let prev_fallback = self.orb_fallback;
        self.orb_fallback = orb_mode && orb_fallback;
        if self.orb_fallback {
            let active_turn = matches!(
                snap.state,
                crate::state::AssistantState::Listening
                    | crate::state::AssistantState::Thinking
                    | crate::state::AssistantState::Executing
                    | crate::state::AssistantState::Speaking
                    | crate::state::AssistantState::AwaitingConfirm
                    | crate::state::AssistantState::AwaitingInput
                    | crate::state::AssistantState::Error
            );
            if active_turn && self.hidden {
                self.reveal_window(&ctx, true, &snap.config.ui);
            }
        } else if orb_mode && prev_fallback && !self.expanded && !self.hidden && self.shot.is_none()
        {
            // Overlay recovered; don't leave the compact fallback window around.
            self.hide_to_tray(&ctx);
        }
        // A scheduled chat/ask/notify delivery asked the UI to come forward:
        // switch to Chat, expand the dashboard from compact mode and reveal /
        // focus the window (even when hidden to tray).
        if snap.focus_chat_request != self.last_focus_chat_request {
            self.last_focus_chat_request = snap.focus_chat_request;
            self.tab = Tab::Chat;
            if !self.expanded {
                set_expanded(&ctx, &mut self.expanded, true, &snap.config.ui);
            }
            self.reveal_window(&ctx, false, &snap.config.ui);
            ctx.request_repaint();
        }
        // A new input/question request from the assistant: dashboard mode
        // switches to the Chat tab and surfaces the window (panel above the
        // composer); compact mode is handled by the separate input window.
        let input_id = snap.input_request.as_ref().map(|r| r.id).unwrap_or(0);
        if input_id != self.last_input_request {
            self.last_input_request = input_id;
            if input_id != 0 {
                ctx.memory_mut(|m| m.stop_text_input());
                if self.expanded {
                    self.tab = Tab::Chat;
                    if self.hidden {
                        self.reveal_window(&ctx, false, &snap.config.ui);
                    }
                    ctx.request_repaint();
                }
            }
        }
        if self.shot.is_none() {
            if ctx.input(|i| i.viewport().close_requested()) {
                if self.quitting
                    || !self.tray.active
                    || !self.hide_supported
                    || !snap.config.ui.close_to_tray
                {
                    if !self.quitting {
                        self.quitting = true;
                        let _ = self.tx.send(BackendMsg::Shutdown);
                        self.tray.shutdown();
                    }
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.hide_to_tray(&ctx);
                }
            }
            if self.tray.active
                && self.hide_supported
                && snap.config.ui.minimize_to_tray
                && !self.hidden
            {
                let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
                if minimized && !self.minimized_prev {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    self.hide_to_tray(&ctx);
                }
                self.minimized_prev = minimized;
            } else {
                self.minimized_prev = false;
            }
        }

        // Smooth the audio level so the orb reacts fluidly.
        let target = snap.level.clamp(0.0, 1.0);
        self.smoothed_level += (target - self.smoothed_level) * 0.22;
        if (target - self.smoothed_level).abs() < 0.0015 {
            self.smoothed_level = target;
        }
        let orb_frame = OrbFrame::new(
            now,
            snap.state,
            orb::preset_id(&snap.config.ui.orb_preset),
            self.smoothed_level,
            snap.config.ui.intensity,
            theme.accent_f32(),
        );

        let c = Ctx {
            lang,
            theme: &theme,
            snap: &snap,
            shared: &self.shared,
            tx: &self.tx,
            paths: &self.paths,
            orb: &self.orb,
            orb_frame,
            time: now,
        };

        // ── Main content ─────────────────────────────────────────────────
        let hide_request = std::cell::Cell::new(false);
        egui::CentralPanel::no_frame()
            .frame(Frame::NONE.fill(theme.bg))
            .show(ui, |ui| {
                render_top_bar(
                    ui,
                    &c,
                    &mut self.expanded,
                    self.tab,
                    self.tray.active && self.hide_supported,
                    &hide_request,
                );

                if self.expanded {
                    // Left sidebar.
                    egui::Panel::left("xyrion_sidebar")
                        .exact_size(232.0)
                        .resizable(false)
                        .show_separator_line(false)
                        .frame(
                            Frame::NONE
                                .fill(theme.sidebar)
                                .inner_margin(Margin::symmetric(14, 10)),
                        )
                        .show(ui, |ui| {
                            dashboard::sidebar(
                                ui,
                                &c,
                                &mut self.tab,
                                &mut self.expanded,
                                &mut self.chat,
                            );
                        });

                    // Right content area.
                    egui::CentralPanel::no_frame()
                        .frame(Frame::NONE.fill(theme.bg).inner_margin(Margin {
                            left: 22,
                            right: 22,
                            top: 12,
                            bottom: 12,
                        }))
                        .show(ui, |ui| match self.tab {
                            Tab::Chat => chat::show(
                                ui,
                                &c,
                                &mut self.chat,
                                &mut self.input_ui,
                                &mut self.media_ui,
                                &mctx,
                            ),
                            Tab::Activity => activity::show(ui, &c, &mut self.activity),
                            Tab::Skills => skills::show(ui, &c, &mut self.skills),
                            Tab::Diff => diff::show(ui, &c),
                            Tab::Memory => memory::show(ui, &c, &mut self.memory),
                            Tab::Inbox => inbox::show(ui, &c),
                            Tab::Jobs => jobs::show(ui, &c, &mut self.jobs),
                            Tab::Settings => settings::show(ui, &c, &mut self.settings),
                        });
                } else {
                    compact::show(ui, &c, &mut self.expanded, &mut self.tab);
                }
            });

        // Compact mode: the input/question request gets its own floating
        // window (dashboard mode shows the panel above the composer instead).
        if !self.expanded {
            if let Some(req) = snap.input_request.clone() {
                self.input_ui
                    .show_compact_window(&ctx, &self.shared, &theme, lang, &req);
            }
        }

        // ── Overlays ─────────────────────────────────────────────────────
        overlay::toasts(&ctx, &c, self.expanded);
        overlay::confirm_modal(&ctx, &c, &mut self.overlay);

        // ── Artifact windows + screenshot hook + animation ───────────────
        drop(c);
        if hide_request.get() {
            self.hide_to_tray(&ctx);
        }
        self.artifacts.show(
            &ctx,
            &self.shared,
            &snap.artifacts,
            &theme,
            &mut self.media_ui,
            &mctx,
            &self.tx,
        );
        // Inline chat image / gallery click → open a real media artifact window.
        for req in self.media_ui.take_open_requests() {
            let _ = self.tx.send(BackendMsg::OpenMedia {
                title: req.title,
                sources: req.sources,
            });
        }
        drop(theme);
        drop(snap);
        self.handle_screenshot(&ctx);
        if self.hidden {
            // eframe shows the root window once after the first painted frame;
            // re-hide it every frame while hidden (no-op on native Wayland).
            if self.tray.active && self.hide_supported {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
            ctx.request_repaint_after(Duration::from_millis(100));
        } else {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Match the shader / theme background (#05090f) in sRGB gamma space.
        [5.0 / 255.0, 9.0 / 255.0, 15.0 / 255.0, 1.0]
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Stop any audio/video player owned by the media viewer when the app
        // exits (cpal streams / libmpv contexts must not outlive the UI).
        self.media_ui.stop_all();
    }
}

// ─────────────────────────────── top bar ────────────────────────────────────

/// Custom draggable top bar with brand, tab/status info and window controls.
fn render_top_bar(
    ui: &mut Ui,
    c: &Ctx,
    expanded: &mut bool,
    tab: Tab,
    can_hide: bool,
    hide_request: &std::cell::Cell<bool>,
) {
    let theme = c.theme;
    let lang = c.lang;
    let snap = c.snap;
    let width = ui.available_width();
    let bar_h = if *expanded { 42.0 } else { 34.0 };
    let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(width, bar_h), egui::Sense::hover());

    // Bottom hairline.
    ui.painter().hline(
        bar_rect.x_range(),
        bar_rect.bottom() - 0.5,
        Stroke::new(1.0, theme::with_alpha(theme.border, 0.55)),
    );

    // Drag area: everything left of the window controls.
    let controls_w = if *expanded { 176.0 } else { 170.0 };
    let drag_rect = egui::Rect::from_min_max(
        bar_rect.min,
        egui::pos2(
            (bar_rect.max.x - controls_w).max(bar_rect.min.x + 48.0),
            bar_rect.max.y,
        ),
    );
    let drag = ui.interact(
        drag_rect,
        ui.scope_id().with("xyrion_topbar_drag"),
        egui::Sense::click_and_drag(),
    );
    if drag.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if drag.double_clicked() {
        set_expanded(ui.ctx(), expanded, !*expanded, &snap.config.ui);
    }
    if drag.hovered() && !drag.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    let inner = bar_rect.shrink2(Vec2::new(12.0, 4.0));
    let mut cui = ui.new_child(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    cui.spacing_mut().item_spacing.x = 8.0;

    // Brand + state dot.
    let sc = theme.state_color(snap.state);
    widgets::dot(&mut cui, sc, 11.0);
    cui.add(
        Label::new(
            RichText::new("XYRION")
                .size(12.5)
                .strong()
                .color(theme.text)
                .extra_letter_spacing(2.6),
        )
        .selectable(false),
    );

    if *expanded {
        cui.add(Label::new(RichText::new("/").size(11.5).color(theme.faint)).selectable(false));
        cui.add(
            Label::new(
                RichText::new(t(lang, tab_key(tab)))
                    .size(12.0)
                    .color(theme.muted),
            )
            .selectable(false),
        );
        cui.add(Label::new(RichText::new("·").size(11.5).color(theme.faint)).selectable(false));
        dashboard::state_strip(&mut cui, c);
    }

    // Right-side window controls.
    cui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        // Close.
        if widgets::icon_button(ui, theme, "×", c.t("close_window")).clicked() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Minimize: hide to tray when enabled (X11-compatible, works under
        // niri where native minimize is unavailable), else request minimize.
        if widgets::icon_button(ui, theme, "—", c.t("minimize")).clicked() {
            if can_hide && snap.config.ui.minimize_to_tray {
                hide_request.set(true);
            } else {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        // Expand / collapse toggle.
        let label = if *expanded {
            format!("‹ {}", c.t("collapse"))
        } else {
            format!("{} ›", c.t("expand"))
        };
        let toggle = egui::Button::new(RichText::new(label).size(11.5).color(if *expanded {
            theme.muted
        } else {
            theme.accent_bright
        }))
        .fill(if *expanded {
            Color32::TRANSPARENT
        } else {
            theme.accent_soft
        })
        .stroke(Stroke::new(
            1.0,
            if *expanded {
                theme.border
            } else {
                theme.accent_border
            },
        ))
        .corner_radius(CornerRadius::same(7))
        .min_size(Vec2::new(0.0, 26.0));
        let tip = if *expanded {
            c.t("btn_dashboard_tip")
        } else {
            c.t("btn_dashboard_tip")
        };
        if ui.add(toggle).on_hover_text(tip).clicked() {
            set_expanded(ui.ctx(), expanded, !*expanded, &snap.config.ui);
        }
    });
}
