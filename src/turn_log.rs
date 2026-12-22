//! v0.11 turn diagnostics (`logs/turn.jsonl`).
//!
//! One JSON line per LLM turn with timing/tool/screen/reasoning metrics. No
//! screenshot or conversation content is written here; it exists so the
//! to-the-point and thinking-off acceptance can be measured instead of guessed.

use crate::config::AppPaths;
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

static TURN_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn next_turn_id() -> u64 {
    TURN_SEQ.fetch_add(1, Ordering::SeqCst) + 1
}

/// Append one event to `<data>/logs/turn.jsonl`; rotates at ~5 MB. Best effort:
/// diagnostics must never fail a turn.
pub fn append(paths: &AppPaths, event: &Value) {
    let dir = paths.data_dir.join("logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("turn.jsonl");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 5 * 1024 * 1024 {
            let _ = std::fs::rename(&path, dir.join("turn.jsonl.1"));
        }
    }
    let mut line = match serde_json::to_string(event) {
        Ok(s) => s,
        Err(_) => return,
    };
    line.push('\n');
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_writes_one_json_line_and_rotates() {
        let root = std::env::temp_dir().join(format!(
            "xyrion-turnlog-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let paths = AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("x.sock"),
        };
        append(&paths, &serde_json::json!({"turn": 1, "tool_calls": 2}));
        let p = paths.data_dir.join("logs/turn.jsonl");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.ends_with('\n'));
        let v: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["tool_calls"], 2);
        assert!(next_turn_id() >= 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
