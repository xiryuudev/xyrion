//! Bridge to the `xyrion-absptr` pointer daemon (uinput absolute pointer).
//!
//! The daemon exposes a tiny line protocol on `$XDG_RUNTIME_DIR/xyrion-absptr.sock`
//! (`status`, `move x y`, `click ...`). The CLI binary auto-starts the daemon
//! when it is not running, so we try the socket first and fall back to spawning
//! `~/.local/bin/xyrion-absptr <args>`.

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("xyrion-absptr.sock")
}

fn binary() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/bin/xyrion-absptr")
}

/// Parse a JSON reply from the daemon.
pub fn parse_reply(raw: &str) -> Result<Value, String> {
    let line = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if line.is_empty() {
        return Err("absptr: jawaban kosong".into());
    }
    let v: Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("absptr: jawaban bukan JSON: {e} ({line:.120})"))?;
    if v.get("ok").and_then(|o| o.as_bool()) == Some(false) {
        let err = v
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("absptr menolak perintah");
        return Err(format!("absptr: {err}"));
    }
    Ok(v)
}

/// Call the daemon via its Unix socket (fast path); does not auto-start.
fn call_socket(args: &str) -> Result<Value, String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    writeln!(stream, "{args}").map_err(|e| format!("write: {e}"))?;
    stream.flush().map_err(|e| format!("flush: {e}"))?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read: {e}"))?;
    parse_reply(&line)
}

/// Call the `xyrion-absptr` CLI (which auto-starts the daemon if needed).
fn call_binary(args: &[&str]) -> Result<Value, String> {
    let bin = binary();
    if !bin.exists() {
        return Err(format!("absptr: {} tidak ditemukan", bin.display()));
    }
    let out = Command::new(&bin)
        .args(args)
        .output()
        .map_err(|e| format!("absptr: gagal menjalankan {}: {e}", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Ok(v) = parse_reply(&stdout) {
        return Ok(v);
    }
    if out.status.success() {
        // Some commands may print nothing useful; treat as ok.
        if stdout.trim().is_empty() {
            return Ok(serde_json::json!({"ok": true}));
        }
    }
    Err(format!(
        "absptr: perintah `{}` gagal ({}): {}",
        args.join(" "),
        out.status,
        stderr.trim()
    ))
}

/// Run an absptr command: socket first, then CLI auto-start fallback.
pub fn call(args: &[&str]) -> Result<Value, String> {
    let joined = args.join(" ");
    match call_socket(&joined) {
        Ok(v) => Ok(v),
        Err(_) => call_binary(args),
    }
}

/// Current cursor position (logical screen coordinates) + logical screen size.
pub fn status() -> Result<(Option<(f32, f32)>, Option<(f32, f32)>), String> {
    let v = call(&["status"])?;
    let cursor = v.get("cursor").and_then(|c| c.as_array()).and_then(|a| {
        if a.len() >= 2 {
            Some((a[0].as_f64()? as f32, a[1].as_f64()? as f32))
        } else {
            None
        }
    });
    let logical = v.get("logical").and_then(|c| c.as_array()).and_then(|a| {
        if a.len() >= 2 {
            Some((a[0].as_f64()? as f32, a[1].as_f64()? as f32))
        } else {
            None
        }
    });
    Ok((cursor, logical))
}

/// Move the real pointer to logical coordinates (x, y).
pub fn move_to(x: f32, y: f32) -> Result<(), String> {
    let xs = format!("{:.0}", x);
    let ys = format!("{:.0}", y);
    call(&["move", &xs, &ys]).map(|_| ())
}

/// Click the real pointer (left/right/middle).
pub fn click(button: &str) -> Result<(), String> {
    call(&["click", button, "1", "0"]).map(|_| ())
}

/// Best-effort cursor position, never fails.
pub fn cursor_or_none() -> Option<(f32, f32)> {
    status().ok().and_then(|(c, _)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ok_reply() {
        let v = parse_reply("{\"ok\": true, \"cursor\": [125, 626], \"logical\": [1536, 864]}\n")
            .unwrap();
        assert_eq!(v["cursor"][0], 125);
    }

    #[test]
    fn parse_error_reply() {
        let e = parse_reply("{\"ok\": false, \"error\": \"gagal\"}").unwrap_err();
        assert!(e.contains("gagal"));
    }

    #[test]
    fn parse_garbage_is_error() {
        assert!(parse_reply("").is_err());
        assert!(parse_reply("not json").is_err());
    }
}
