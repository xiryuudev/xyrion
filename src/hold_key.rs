//! Global hold-to-talk hotkey.
//!
//! Niri keybinds only fire on key press (no release event), and the installed
//! kanata build has no `cmd` action, so hold-to-talk lives inside Xyrion: a
//! read-only evdev listener (no grab) watches `/dev/input/event*` for a
//! configurable modifier combo, sends `HoldStart` when all combo keys are down,
//! and sends `HoldEnd` when any of them is released. Esc while held cancels.
//!
//! Only the configured combo key codes and Esc are inspected; no other key is
//! logged, stored, or consumed. Reading requires membership in the `input`
//! group (or another read grant on `/dev/input/event*`).

use crate::state::{BackendMsg, BackendTx, Shared};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;

const KEY_ESC: u16 = 1;
const EV_KEY: u16 = 1;
/// `input_event` is 24 bytes on x86_64 (16-byte timeval + u16 type + u16 code + i32 value).
const INPUT_EVENT_BYTES: usize = 24;

/// Parsed hold-key combination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldKeySpec {
    keys: Vec<u16>,
}

impl HoldKeySpec {
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }

    /// The evdev key codes in this combo (for the dictation listener).
    pub fn codes(&self) -> &[u16] {
        &self.keys
    }
}

/// Parse `lctrl+lalt`-style combo. Empty renders `Ok(None)` (disabled).
/// Supported names: lctrl/rctrl, lalt/ralt, lshift/rshift, lmeta/rmeta
/// (aliases ctrl/alt/shift/meta/super/win mean the left variant).
pub fn parse_hold_keys(raw: &str) -> Result<Option<HoldKeySpec>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let mut keys: Vec<u16> = Vec::new();
    for token in raw.split('+') {
        let name = token.trim().to_ascii_lowercase();
        let code = match name.as_str() {
            "lctrl" | "ctrl" => 29,
            "rctrl" => 97,
            "lalt" | "alt" => 56,
            "ralt" => 100,
            "lshift" | "shift" => 42,
            "rshift" => 54,
            "lmeta" | "meta" | "super" | "lsuper" | "win" | "lwin" => 125,
            "rmeta" | "rsuper" | "rwin" => 126,
            _ => {
                return Err(format!(
                    "tombol hold_keys tidak dikenal: {:?} (pakai lctrl, lalt, lshift, lmeta, rctrl, ralt, rshift, rmeta)",
                    token.trim()
                ))
            }
        };
        if !keys.contains(&code) {
            keys.push(code);
        }
    }
    if keys.is_empty() {
        return Err("hold_keys kosong setelah diparse".into());
    }
    Ok(Some(HoldKeySpec { keys }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldEvent {
    Start,
    End,
    Cancel,
}

/// Key-state machine for one hold-to-talk session. Feed `EV_KEY` events; it
/// emits Start when every combo key is pressed, End when any is released while
/// active, and Cancel when Esc is pressed while active. Repeat events are
/// ignored. After Cancel, no End is emitted on release; a new Start requires
/// releasing and pressing the combo again.
pub struct HoldTracker {
    keys: Vec<u16>,
    pressed: HashSet<u16>,
    active: bool,
}

impl HoldTracker {
    pub fn new(spec: &HoldKeySpec) -> Self {
        Self {
            keys: spec.keys.clone(),
            pressed: HashSet::new(),
            active: false,
        }
    }

    pub fn feed(&mut self, code: u16, value: i32) -> Option<HoldEvent> {
        if value == 2 {
            return None;
        }
        if value == 1 {
            if code == KEY_ESC && self.active {
                self.active = false;
                return Some(HoldEvent::Cancel);
            }
            if self.keys.contains(&code) {
                self.pressed.insert(code);
                if !self.active && self.keys.iter().all(|k| self.pressed.contains(k)) {
                    self.active = true;
                    return Some(HoldEvent::Start);
                }
            }
        } else if value == 0 {
            if self.keys.contains(&code) {
                self.pressed.remove(&code);
                if self.active && !self.keys.iter().all(|k| self.pressed.contains(k)) {
                    self.active = false;
                    return Some(HoldEvent::End);
                }
            }
        }
        None
    }
}

/// Spawn the global hold-to-talk listener thread. Does nothing when
/// `audio.hold_keys` is empty. Config changes apply on the next app start.
pub fn spawn_listener(shared: Shared, tx: BackendTx) {
    let raw = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.audio.hold_keys.clone()
    };
    let spec = match parse_hold_keys(&raw) {
        Ok(Some(spec)) => spec,
        Ok(None) => return,
        Err(e) => {
            eprintln!("xyrion hold key: {e}");
            return;
        }
    };
    let spawned = thread::Builder::new()
        .name("xyrion-hold-key".into())
        .spawn(move || run_listener(shared, tx, spec));
    if let Err(e) = spawned {
        eprintln!("xyrion hold key: gagal membuat thread: {e}");
    }
}

fn run_listener(shared: Shared, tx: BackendTx, spec: HoldKeySpec) {
    let tracker = Arc::new(Mutex::new(HoldTracker::new(&spec)));
    let mut paths: Vec<PathBuf> = fs::read_dir("/dev/input")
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
    paths.sort();
    let mut opened = 0usize;
    for path in paths {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        opened += 1;
        let tracker = tracker.clone();
        let shared = shared.clone();
        let tx = tx.clone();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("event")
            .to_string();
        let _ = thread::Builder::new()
            .name(format!("xyrion-hold-{name}"))
            .spawn(move || read_device(file, tracker, shared, tx));
    }
    if opened == 0 {
        eprintln!(
            "xyrion hold key: tidak ada /dev/input/event* yang bisa dibaca; tambahkan user ke grup input"
        );
        crate::state::with_shared(&shared, |s| {
            s.toast(
                "Hold-to-talk nonaktif: izin baca /dev/input diperlukan (grup input)",
                true,
            );
        });
    }
}

fn read_device(mut file: File, tracker: Arc<Mutex<HoldTracker>>, shared: Shared, tx: BackendTx) {
    let mut buf = [0u8; INPUT_EVENT_BYTES];
    loop {
        if let Err(e) = file.read_exact(&mut buf) {
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let ty = u16::from_ne_bytes([buf[16], buf[17]]);
        if ty != EV_KEY {
            continue;
        }
        let code = u16::from_ne_bytes([buf[18], buf[19]]);
        let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let event = {
            let mut guard = tracker.lock().unwrap_or_else(|p| p.into_inner());
            guard.feed(code, value)
        };
        match event {
            Some(HoldEvent::Start) => {
                let _ = tx.send(BackendMsg::HoldStart);
            }
            Some(HoldEvent::End) => {
                let _ = tx.send(BackendMsg::HoldEnd);
            }
            Some(HoldEvent::Cancel) => {
                cancel_hold(&shared, &tx);
            }
            None => {}
        }
    }
}

fn cancel_hold(shared: &Shared, tx: &BackendTx) {
    crate::state::with_shared(shared, |s| {
        s.cancel.store(true, Ordering::SeqCst);
    });
    let _ = tx.send(BackendMsg::Stop);
    let _ = crate::overlay::orb_caption_hide(shared, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn parse_hold_keys_supports_default_and_aliases() {
        let spec = parse_hold_keys("lctrl+lalt").unwrap().unwrap();
        assert_eq!(spec.key_count(), 2);
        assert_eq!(parse_hold_keys("").unwrap(), None);
        assert_eq!(parse_hold_keys("  ").unwrap(), None);
        assert_eq!(parse_hold_keys("ctrl+alt").unwrap().unwrap().key_count(), 2);
        assert_eq!(
            parse_hold_keys("rctrl+rmeta").unwrap().unwrap().key_count(),
            2
        );
        // Duplicate tokens collapse instead of requiring the key twice.
        assert_eq!(
            parse_hold_keys("lctrl+lctrl").unwrap().unwrap().key_count(),
            1
        );
        assert!(parse_hold_keys("lctrl+bogus").is_err());
    }

    #[test]
    fn tracker_starts_on_all_keys_and_ends_on_release() {
        let spec = parse_hold_keys("lctrl+lalt").unwrap().unwrap();
        let mut t = HoldTracker::new(&spec);
        assert_eq!(t.feed(29, 1), None); // lctrl down
        assert_eq!(t.feed(56, 1), Some(HoldEvent::Start)); // lalt down
        assert_eq!(t.feed(56, 2), None); // repeat ignored
        assert_eq!(t.feed(30, 1), None); // unrelated key
        assert_eq!(t.feed(29, 0), Some(HoldEvent::End)); // release one
        assert_eq!(t.feed(56, 0), None);
        // Pressing order does not matter.
        assert_eq!(t.feed(56, 1), None);
        assert_eq!(t.feed(29, 1), Some(HoldEvent::Start));
    }

    #[test]
    fn esc_cancels_while_held_and_release_does_not_end() {
        let spec = parse_hold_keys("lctrl+lalt").unwrap().unwrap();
        let mut t = HoldTracker::new(&spec);
        assert_eq!(t.feed(29, 1), None);
        assert_eq!(t.feed(56, 1), Some(HoldEvent::Start));
        assert_eq!(t.feed(KEY_ESC, 1), Some(HoldEvent::Cancel));
        assert_eq!(t.feed(29, 0), None);
        assert_eq!(t.feed(56, 0), None);
        // Esc without an active hold is ignored.
        assert_eq!(t.feed(KEY_ESC, 1), None);
        // Must press the combo again after releasing everything.
        assert_eq!(t.feed(29, 1), None);
        assert_eq!(t.feed(56, 1), Some(HoldEvent::Start));
    }

    #[test]
    fn esc_without_active_hold_does_not_cancel() {
        let spec = parse_hold_keys("lctrl+lalt").unwrap().unwrap();
        let mut t = HoldTracker::new(&spec);
        assert_eq!(t.feed(KEY_ESC, 1), None);
        assert_eq!(t.feed(29, 1), None);
        assert_eq!(t.feed(56, 1), Some(HoldEvent::Start));
    }

    #[test]
    fn config_default_hold_keys_is_lctrl_lalt() {
        let cfg = Config::default();
        assert_eq!(cfg.audio.hold_keys, "lctrl+lalt");
        assert!(parse_hold_keys(&cfg.audio.hold_keys).unwrap().is_some());
    }
}
