//! v0.25 global dictation hotkey listener.
//!
//! A read-only evdev listener (no grab) watches real keyboard/mouse devices:
//! pressing the configured combo (default `lalt+lsuper`) sends `Start` when
//! idle and `Stop` when a dictation is active (toggle). While active, any other
//! key press, the combo again, or a mouse button click also sends `Stop`.
//! Virtual input devices (ydotool, xyrion-absptr, Espanso, gamepads, power
//! buttons, audio jacks) are ignored so the keystrokes Xyrion types itself can
//! never stop a dictation, and no virtual injection triggers one.
//!
//! Requires read access to `/dev/input/event*` (membership in the `input`
//! group), same as the existing hold-to-talk listener.

use crate::hold_key::{parse_hold_keys, HoldKeySpec};
use crate::state::{BackendTx, Shared};
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const BTN_MOUSE: u16 = 0x110; // BTN_LEFT; right/middle follow
const INPUT_EVENT_BYTES: usize = 24;

/// Commands sent from the hotkey listener/focus watcher to the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Start,
    /// Combo pressed again while active: finish and flush held text/commands.
    Stop,
    /// Esc, another key, mouse click or focus change: stop and discard the
    /// not-yet-typed holdback preview (already typed text stays).
    Cancel,
}

/// Device names that must never trigger or stop a dictation: virtual input
/// devices created by tools (including Xyrion's own typing), gamepads, power
/// buttons and audio jacks.
const IGNORED_NAME_PARTS: &[&str] = &[
    "ydotoold",
    "xyrion-absptr",
    "xyrion-wheel",
    "espanso",
    "hori",
    "power button",
    "sleep button",
    "lid switch",
    "video bus",
    "hd-audio",
    "pc speaker",
    "consumer control",
    "gamepad",
];

pub fn device_is_ignored(name: &str) -> bool {
    let lower = name.to_lowercase();
    IGNORED_NAME_PARTS.iter().any(|p| lower.contains(p))
}

fn device_name(path: &PathBuf) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("event0");
    let sys = format!("/sys/class/input/{file_name}/device/name");
    fs::read_to_string(sys)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Key state for one dictation hotkey combo.
pub struct ComboTracker {
    keys: Vec<u16>,
    pressed: std::collections::HashSet<u16>,
    combo_fired: bool,
}

impl ComboTracker {
    pub fn new(spec: &HoldKeySpec) -> Self {
        let mut keys = Vec::new();
        // HoldKeySpec keys are private; parse separately via `spec_keys`.
        for k in spec_keys(spec) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        Self {
            keys,
            pressed: std::collections::HashSet::new(),
            combo_fired: false,
        }
    }

    /// Feed one EV_KEY `(code, value)`. Returns Some(true) when the full combo
    /// became pressed, Some(false) when it is released below full, None
    /// otherwise. `repeat` events (value 2) are ignored.
    pub fn feed(&mut self, code: u16, value: i32) -> Option<bool> {
        if value == 2 {
            return None;
        }
        let is_combo_key = self.keys.contains(&code);
        if value == 1 {
            if is_combo_key {
                self.pressed.insert(code);
                if !self.combo_fired && self.keys.iter().all(|k| self.pressed.contains(k)) {
                    self.combo_fired = true;
                    return Some(true);
                }
            }
            None
        } else if value == 0 {
            if is_combo_key {
                self.pressed.remove(&code);
                if self.combo_fired {
                    self.combo_fired = false;
                    return Some(false);
                }
            }
            None
        } else {
            None
        }
    }

    pub fn is_combo_key(&self, code: u16) -> bool {
        self.keys.contains(&code)
    }
}

/// Extract key codes from a `HoldKeySpec` using a small helper in hold_key.
fn spec_keys(spec: &HoldKeySpec) -> Vec<u16> {
    spec.codes().to_vec()
}

/// Spawn the evdev listener threads. `shared` is used only for the initial
/// config read (keys, enabled); `active` reflects whether dictation is running.
pub fn spawn_listener(shared: Shared, active: Arc<AtomicBool>, cmd_tx: Sender<Cmd>) -> bool {
    let raw = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.dictation.keys.clone()
    };
    let spec = match parse_hold_keys(&raw) {
        Ok(Some(spec)) => spec,
        Ok(None) => return false,
        Err(e) => {
            eprintln!("xyrion dictation: keybind tidak valid: {e}");
            return false;
        }
    };
    let tracker = Arc::new(Mutex::new(ComboTracker::new(&spec)));
    let paths: Vec<PathBuf> = fs::read_dir("/dev/input")
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("event"))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut opened = 0usize;
    for path in paths {
        let name = device_name(&path);
        if device_is_ignored(&name) {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        opened += 1;
        let tracker = tracker.clone();
        let active = active.clone();
        let tx = cmd_tx.clone();
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("event")
            .to_string();
        let _ = thread::Builder::new()
            .name(format!("xyrion-dict-{label}"))
            .spawn(move || read_device(file, tracker, active, tx));
    }
    if opened == 0 {
        eprintln!(
            "xyrion dictation: tidak ada /dev/input/event* yang bisa dibaca; tambahkan user ke grup input"
        );
        crate::state::with_shared(&shared, |s| {
            s.toast(
                "Dikte nonaktif: izin baca /dev/input diperlukan (grup input)",
                true,
            );
        });
    }
    opened > 0
}

fn read_device(
    mut file: File,
    tracker: Arc<Mutex<ComboTracker>>,
    active: Arc<AtomicBool>,
    tx: Sender<Cmd>,
) {
    let mut buf = [0u8; INPUT_EVENT_BYTES];
    loop {
        if let Err(e) = file.read_exact(&mut buf) {
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let ty = u16::from_ne_bytes([buf[16], buf[17]]);
        if ty == EV_REL {
            // Relative mouse movement: ignore (niri moves the cursor).
            continue;
        }
        if ty == EV_KEY {
            let code = u16::from_ne_bytes([buf[18], buf[19]]);
            let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
            let is_active = active.load(Ordering::SeqCst);
            if code >= BTN_MOUSE && code <= BTN_MOUSE + 4 {
                // Mouse buttons (BTN_LEFT .. BTN_TASK): click stops an active dictation.
                if is_active && value == 1 {
                    let _ = tx.send(Cmd::Cancel);
                }
                continue;
            }
            let (combo_event, is_combo) = {
                let mut guard = tracker.lock().unwrap_or_else(|p| p.into_inner());
                (guard.feed(code, value), guard.is_combo_key(code))
            };
            match combo_event {
                Some(true) => {
                    if is_active {
                        let _ = tx.send(Cmd::Stop);
                    } else {
                        let _ = tx.send(Cmd::Start);
                    }
                }
                Some(false) => {}
                None => {
                    if is_active && value == 1 && !is_combo {
                        // Any other key press (Esc included) stops dictation
                        // without flushing a held command candidate.
                        let _ = tx.send(Cmd::Cancel);
                    }
                }
            }
        }
    }
}

/// Start the niri focus watcher: while dictation is active, compare the
/// focused window id with `baseline_id`; send Stop when it changes.
pub fn spawn_focus_watcher(
    active: Arc<AtomicBool>,
    baseline: Arc<Mutex<Option<u64>>>,
    tx: Sender<Cmd>,
) {
    let _ = thread::Builder::new()
        .name("xyrion-dict-focus".into())
        .spawn(move || loop {
            thread::sleep(std::time::Duration::from_millis(250));
            if !active.load(Ordering::SeqCst) {
                continue;
            }
            let Some(base) = *baseline.lock().unwrap_or_else(|p| p.into_inner()) else {
                continue;
            };
            if let Some(now) = focused_window_id() {
                if now != base {
                    let _ = tx.send(Cmd::Cancel);
                }
            }
        });
}

/// Query niri for the focused window id (`niri msg --json focused-window`).
pub fn focused_window_id() -> Option<u64> {
    let out = std::process::Command::new("niri")
        .args(["msg", "--json", "focused-window"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("id").and_then(|id| id.as_u64())
}

// Keep BackendTx import referenced for signature compatibility in future use.
#[allow(dead_code)]
fn _tx_marker(_: &BackendTx) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> HoldKeySpec {
        parse_hold_keys("lalt+lsuper").unwrap().unwrap()
    }

    #[test]
    fn combo_tracker_fires_on_full_combo_and_rearms_after_release() {
        let spec = spec();
        let keys = spec.codes().to_vec();
        assert_eq!(keys.len(), 2);
        let mut t = ComboTracker::new(&spec);
        let (a, b) = (keys[0], keys[1]);
        assert_eq!(t.feed(a, 1), None);
        assert_eq!(t.feed(b, 1), Some(true));
        assert_eq!(t.feed(b, 2), None); // repeat
        assert_eq!(t.feed(a, 0), Some(false));
        assert_eq!(t.feed(b, 0), None);
        assert_eq!(t.feed(b, 1), None);
        assert_eq!(t.feed(a, 1), Some(true));
    }

    #[test]
    fn ignored_virtual_devices_are_filtered() {
        assert!(device_is_ignored("ydotoold virtual device"));
        assert!(device_is_ignored("xyrion-absptr"));
        assert!(device_is_ignored("xyrion-wheel"));
        assert!(device_is_ignored("Espanso virtual device"));
        assert!(device_is_ignored("HORI CO.,LTD. Gamepad"));
        assert!(device_is_ignored("HD-Audio Generic HDMI/DP,pcm=7"));
        // Real keyboard/mouse devices are watched.
        assert!(!device_is_ignored("kanata"));
        assert!(!device_is_ignored("AT Translated Set 2 keyboard"));
        assert!(!device_is_ignored(" USB OPTICAL MOUSE"));
        assert!(!device_is_ignored("SynPS/2 Synaptics TouchPad"));
    }
}
