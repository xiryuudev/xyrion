//! System tray (StatusNotifierItem via ksni) and its action queue.
//!
//! The tray service runs on ksni's own blocking thread; menu callbacks push
//! [`TrayAction`]s into a shared queue that the egui app drains once per frame.
//! Icon rasterisation reuses resvg/usvg (already used for Mermaid diagrams).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ksni::blocking::{Handle, TrayMethods};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    NewChat,
    Settings,
    Quit,
}

pub struct TrayState {
    handle: Option<Handle<XyrionTray>>,
    actions: Arc<Mutex<VecDeque<TrayAction>>>,
    pub active: bool,
}

impl TrayState {
    pub fn spawn(enabled: bool) -> Self {
        let actions = Arc::new(Mutex::new(VecDeque::new()));
        if !enabled {
            return Self {
                handle: None,
                actions,
                active: false,
            };
        }
        let tray = XyrionTray {
            actions: actions.clone(),
            icons: rasterize_icon(),
        };
        match tray.spawn() {
            Ok(handle) => Self {
                handle: Some(handle),
                actions,
                active: true,
            },
            Err(e) => {
                eprintln!("xyrion tray: system tray unavailable: {e}");
                Self {
                    handle: None,
                    actions,
                    active: false,
                }
            }
        }
    }

    /// Drain queued tray actions (non-blocking).
    pub fn poll(&self) -> Vec<TrayAction> {
        let mut guard = self.actions.lock().unwrap_or_else(|p| p.into_inner());
        guard.drain(..).collect()
    }

    pub fn shutdown(&self) {
        if let Some(handle) = &self.handle {
            let _ = handle.shutdown();
        }
    }
}

struct XyrionTray {
    actions: Arc<Mutex<VecDeque<TrayAction>>>,
    icons: Vec<ksni::Icon>,
}

impl XyrionTray {
    fn push(&self, action: TrayAction) {
        let mut guard = self.actions.lock().unwrap_or_else(|p| p.into_inner());
        guard.push_back(action);
    }
}

impl ksni::Tray for XyrionTray {
    const MENU_ON_ACTIVATE: bool = false;

    fn id(&self) -> String {
        "xyrion".into()
    }

    fn title(&self) -> String {
        "Xyrion".into()
    }

    fn icon_name(&self) -> String {
        "xyrion".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.push(TrayAction::Show);
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: "xyrion".into(),
            icon_pixmap: self.icons.clone(),
            title: "Xyrion".into(),
            description: "Holographic, local-first voice assistant".into(),
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, StandardItem};
        let item = |label: &str, action: TrayAction| -> MenuItem<Self> {
            StandardItem {
                label: label.into(),
                activate: Box::new(move |this: &mut Self| this.push(action)),
                ..Default::default()
            }
            .into()
        };
        vec![
            item("Show Xyrion", TrayAction::Show),
            item("New Chat", TrayAction::NewChat),
            item("Settings", TrayAction::Settings),
            MenuItem::Separator,
            item("Quit", TrayAction::Quit),
        ]
    }
}

/// Rasterize the bundled SVG icon into 64px and 32px ARGB32 pixmaps.
fn rasterize_icon() -> Vec<ksni::Icon> {
    let svg = include_str!("../../assets/xyrion.svg");
    let mut options = resvg::usvg::Options::default();
    options.font_family = "sans-serif".into();
    let resolver = resvg::usvg::FontdbResolver::system();
    let resolvers = resvg::usvg::Resolvers {
        font: &resolver,
        ..Default::default()
    };
    let Ok(tree) = resvg::usvg::Tree::from_str(svg, &options, &resolvers) else {
        return Vec::new();
    };
    let natural = tree.size();
    let mut icons = Vec::new();
    for size in [64u32, 32u32] {
        let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(size, size) else {
            continue;
        };
        let scale = (size as f32 / natural.width())
            .min(size as f32 / natural.height())
            .max(0.01);
        let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        let data: Vec<u8> = pixmap
            .pixels()
            .iter()
            .flat_map(|px| [px.alpha(), px.red(), px.green(), px.blue()])
            .collect();
        icons.push(ksni::Icon {
            width: size as i32,
            height: size as i32,
            data,
        });
    }
    icons
}
