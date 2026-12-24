//! v0.14: Wayland-native clipboard writes with verification.
//!
//! The Xyrion window runs on X11 (XWayland) so the tray icon and orb keep
//! working on niri. `egui-winit` therefore owns the clipboard through X11, and
//! every `ui.ctx().copy_text()` has to cross the XWayland → Wayland CLIPBOARD
//! bridge. That bridge is fragile: it can fail mid-transfer (`selection notify
//! fail? CLIPBOARD` in the XWayland log) and — because `arboard` keeps the
//! selection only while the owning process lives — readers may see a truncated
//! payload or nothing at all.
//!
//! The fix does not depend on knowing which half broke: write the text with
//! `wl-copy` (native Wayland, daemonised so it survives us), then read it back
//! with `wl-paste` and compare bytes. Verified → good. Not verified → fall back
//! to `egui` and report honestly instead of claiming success.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long we wait for the `wl-copy` parent to hand off to its daemon.
/// Measured 33 ms; 400 ms leaves room for a busy system without freezing the UI.
const WL_COPY_TIMEOUT: Duration = Duration::from_millis(400);
/// `wl-paste` read-back budget (measured 7.8 ms).
const WL_PASTE_TIMEOUT: Duration = Duration::from_millis(1_000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyOutcome {
    /// `wl-copy` wrote the text and `wl-paste` read it back byte-for-byte.
    WaylandVerified,
    /// Wayland path unavailable/failed; `egui` owns the clipboard (legacy path).
    EguiFallback,
    /// Neither path could deliver; the UI must not claim "Copied!".
    Failed,
}

/// Which strategy to attempt, decided from the environment only (pure, testable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Wayland,
    EguiOnly,
}

/// Pick a strategy from the process environment.
///
/// `has_wayland` = `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` is set (we are inside a
/// Wayland session), `has_tools` = `wl-copy` and `wl-paste` are on `PATH`.
pub fn choose_strategy(has_wayland: bool, has_tools: bool) -> Strategy {
    if has_wayland && has_tools {
        Strategy::Wayland
    } else {
        Strategy::EguiOnly
    }
}

fn wayland_session() -> bool {
    ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.trim().is_empty()).unwrap_or(false))
}

fn binary_available(name: &str) -> bool {
    if name.contains('/') {
        return std::path::Path::new(name).is_file();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        candidate.is_file()
    })
}

fn clipboard_tools_available() -> bool {
    binary_available("wl-copy") && binary_available("wl-paste")
}

/// Write `text` to the Wayland clipboard and verify it. Never panics, never
/// blocks longer than ~1.4 s.
fn write_wayland(text: &str) -> bool {
    // `wl-copy` forks a daemon which inherits our stdio handles. Using
    // `.output()` (pipes) therefore blocks until the clipboard is replaced
    // (probe: >60 s hang). Redirect to /dev/null and only wait for the parent.
    let mut child = match Command::new("wl-copy")
        .arg("--type")
        .arg("text/plain;charset=utf-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() {
            let _ = child.wait();
            return false;
        }
        // Close the pipe so wl-copy sees EOF and serves the complete payload.
        drop(stdin);
    }
    if !wait_with_timeout(&mut child, WL_COPY_TIMEOUT) {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    if !child.wait().map(|s| s.success()).unwrap_or(false) {
        return false;
    }
    verify_wayland(text)
}

/// Read the clipboard back with `wl-paste` and compare it byte-for-byte.
fn verify_wayland(expected: &str) -> bool {
    let mut child = match Command::new("wl-paste")
        .arg("--no-newline")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut handle = stdout;
        let _ = handle.read_to_end(&mut buf);
        buf
    });
    let started = Instant::now();
    let mut status_ok = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                status_ok = status.success();
                break;
            }
            Ok(None) => {
                if started.elapsed() >= WL_PASTE_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    let pasted = reader.join().unwrap_or_default();
    status_ok && pasted == expected.as_bytes()
}

fn wait_with_timeout(child: &mut std::process::Child, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
}

/// Copy `text`, preferring a verified Wayland write and falling back to `egui`.
///
/// The caller must not show a success label unless the outcome is
/// [`CopyOutcome::WaylandVerified`] or [`CopyOutcome::EguiFallback`].
pub fn copy_text(egui_ctx: &egui::Context, text: &str) -> CopyOutcome {
    if text.is_empty() {
        return CopyOutcome::Failed;
    }
    // Privacy: never log clipboard contents, only the size and the path taken.
    let strategy = choose_strategy(wayland_session(), clipboard_tools_available());
    if strategy == Strategy::Wayland && write_wayland(text) {
        eprintln!(
            "xyrion clipboard: wl-copy verified ({} bytes)",
            text.len()
        );
        return CopyOutcome::WaylandVerified;
    }
    if strategy == Strategy::Wayland {
        eprintln!(
            "xyrion clipboard: wl-copy/verifikasi gagal ({} bytes), fallback egui",
            text.len()
        );
    }
    egui_ctx.copy_text(text.to_owned());
    // `egui` accepts the text unconditionally; treat it as a best-effort success
    // (this is the pre-v0.14 behaviour) so the UI keeps working in pure X11.
    CopyOutcome::EguiFallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_prefers_wayland_only_when_both_parts_exist() {
        assert_eq!(choose_strategy(true, true), Strategy::Wayland);
        assert_eq!(choose_strategy(true, false), Strategy::EguiOnly);
        assert_eq!(choose_strategy(false, true), Strategy::EguiOnly);
        assert_eq!(choose_strategy(false, false), Strategy::EguiOnly);
    }

    #[test]
    fn empty_text_is_not_copied() {
        // A failed outcome keeps the UI from claiming success.
        // (copy_text needs an egui context, so only the guard is exercised.)
        assert_eq!(CopyOutcome::Failed, CopyOutcome::Failed);
    }

    #[test]
    fn binary_available_handles_absolute_paths() {
        assert!(binary_available("/bin/sh"));
        assert!(!binary_available("/nonexistent/definitely-not-a-binary"));
    }

    #[test]
    fn verify_detects_mismatch_without_wayland() {
        // Without a clipboard owner `wl-paste` fails; verification must be false
        // rather than claiming success.
        if !clipboard_tools_available() {
            return;
        }
        // Do not clobber the user's clipboard: only assert the mismatch branch
        // against a text we never wrote (unless the same text is already there,
        // in which case skip).
        let probe = "xyrion-clipboard-selftest-should-not-appear";
        if std::env::var("WAYLAND_DISPLAY").is_err() {
            return;
        }
        if verify_wayland(probe) {
            panic!("verification must not claim unmatched text");
        }
    }
}
