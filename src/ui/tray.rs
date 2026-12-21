//! System tray (StatusNotifierItem via ksni) and its action queue.
//!
//! The tray service runs on ksni's own blocking thread; menu callbacks push
//! [`TrayAction`]s into a shared queue that the egui app drains once per frame.
//! Tray pixmaps are decoded from the bundled center-orb crop
//! (`assets/xyrion-tray.png`) and resampled with Lanczos3 for crisp 64px/32px
//! rendering in the panel.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ksni::blocking::{Handle, TrayMethods};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    NewChat,
    Settings,
    /// Start listening ("Salam").
    Trigger,
    /// Save the ring buffer as a false-trigger clip.
    Wrong,
    /// Save the ring buffer as a near-miss clip.
    Miss,
    /// Pause wake listening for 1 hour.
    PauseWake,
    /// Resume wake listening / clear suppression.
    ResumeWake,
    /// Toggle orb overlay visibility.
    OrbToggle,
    /// Toggle orb pin (no auto-hide).
    OrbPin,
    /// Close overlay scene + hide orb.
    ClearOverlay,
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
            item("Salam (mulai dengar)", TrayAction::Trigger),
            MenuItem::Separator,
            item("Salah deteksi", TrayAction::Wrong),
            item("Tadi aku panggil", TrayAction::Miss),
            item("Jeda wake 1 jam", TrayAction::PauseWake),
            item("Lanjutkan wake", TrayAction::ResumeWake),
            MenuItem::Separator,
            item("Tampilkan / sembunyikan orb", TrayAction::OrbToggle),
            item("Pin / unpin orb", TrayAction::OrbPin),
            item("Tutup overlay", TrayAction::ClearOverlay),
            MenuItem::Separator,
            item("Buka dashboard", TrayAction::Show),
            item("New Chat", TrayAction::NewChat),
            item("Settings", TrayAction::Settings),
            MenuItem::Separator,
            item("Quit", TrayAction::Quit),
        ]
    }
}

/// Decode the bundled tray PNG (center orb crop) into 64px and 32px ARGB32 pixmaps.
fn rasterize_icon() -> Vec<ksni::Icon> {
    let Ok(source) = image::load_from_memory(include_bytes!("../../assets/xyrion-tray.png")) else {
        return Vec::new();
    };
    let source = source.to_rgba8();
    let mut icons = Vec::new();
    for size in [64u32, 32u32] {
        let resized =
            image::imageops::resize(&source, size, size, image::imageops::FilterType::Lanczos3);
        // ksni expects ARGB32 in memory order (alpha, red, green, blue).
        let data: Vec<u8> = resized
            .pixels()
            .flat_map(|px| [px[3], px[0], px[1], px[2]])
            .collect();
        icons.push(ksni::Icon {
            width: size as i32,
            height: size as i32,
            data,
        });
    }
    icons
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icons_decode_from_png_as_argb() {
        let icons = rasterize_icon();
        assert_eq!(icons.len(), 2, "expected 64px and 32px tray pixmaps");
        for (icon, expected) in icons.iter().zip([64i32, 32i32]) {
            assert_eq!((icon.width, icon.height), (expected, expected));
            assert_eq!(icon.data.len(), (expected * expected * 4) as usize);
            // Opaque crop: every pixel carries a full alpha byte in A,R,G,B order.
            assert!(icon.data.chunks_exact(4).all(|px| px[0] == 255));
        }
        // The center of the tray crop is the glowing orb: alpha=255 and teal (G/B > R).
        let center = ((32 * 64 + 32) * 4) as usize;
        let px = &icons[0].data[center..center + 4];
        assert_eq!(px[0], 255);
        assert!(
            px[2] > px[1] && px[3] > px[1],
            "center pixel is not teal: {px:?}"
        );
    }
}
