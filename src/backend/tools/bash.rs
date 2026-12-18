//! `bash` tool: guarded `/bin/bash -c` with timeout, output limits, hard blocks
//! and sensitive-path protection.

use super::fs::{command_touches_sensitive, workspace_root};
use super::ToolOutcome;
use crate::backend::proc::{self, EnvMode};
use crate::backend::{truncate_chars, truncate_exact, Worker};
use crate::config::{Config, WorkspaceConfig};
use crate::state::ActivityKind;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

fn tokenize(command: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                } else if matches!(ch, ';' | '&' | '|') {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    tokens.push(ch.to_string());
                } else if matches!(ch, '(' | ')' | '<' | '>' | '`' | '\n') {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(ch);
                }
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn basename_lower(tok: &str) -> String {
    tok.rsplit('/').next().unwrap_or(tok).to_ascii_lowercase()
}

fn is_separator(tok: &str) -> bool {
    matches!(tok, ";" | "&" | "|")
}

fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

/// Reject catastrophic commands and anything touching sensitive paths.
/// Returns `Err(reason)` when the command must not run.
///
/// This is a best-effort guardrail, not a sandbox: `bash` runs as the user and
/// defaults to Confirm mode.
pub fn check_command(cfg: &WorkspaceConfig, command: &str) -> Result<(), String> {
    check_command_depth(cfg, command, 0)
}

fn first_word_base(tok: &str) -> String {
    let first = tok.split_whitespace().next().unwrap_or("");
    basename_lower(first)
}

fn is_power_word(b: &str) -> bool {
    matches!(b, "shutdown" | "reboot" | "poweroff")
}

fn dangerous_rm_targets() -> Vec<String> {
    let home = home_dir();
    let mut set: Vec<String> = vec![
        "/".into(),
        "/*".into(),
        "/.".into(),
        "/..".into(),
        "~".into(),
        "~/".into(),
        "~/*".into(),
        "~/..".into(),
        "$HOME".into(),
        "${HOME}".into(),
        "$HOME/".into(),
        "${HOME}/".into(),
        "$HOME/*".into(),
        "${HOME}/*".into(),
        "$HOME/..".into(),
        "${HOME}/..".into(),
        "//".into(),
        "///".into(),
        ".".into(),
        "./".into(),
        "./*".into(),
        "..".into(),
        "../".into(),
        "../*".into(),
        "$PWD".into(),
        "${PWD}".into(),
        "$PWD/".into(),
        "${PWD}/".into(),
        "$PWD/*".into(),
        "${PWD}/*".into(),
    ];
    if !home.is_empty() {
        let h = home.trim_end_matches('/').to_string();
        set.push(h.clone());
        set.push(format!("{h}/"));
        set.push(format!("{h}/*"));
        set.push(format!("{h}/."));
        set.push(format!("{h}/.."));
    }
    set
}

/// Detect `rm -rf` (or `rmdir`) aimed at root / home / the current directory.
fn rm_block_reason(seg: &[String]) -> Option<String> {
    let targets = dangerous_rm_targets();
    let mut i = 0usize;
    while i < seg.len() {
        let base = basename_lower(&seg[i]);
        if base == "rm" || base == "rmdir" {
            let mut recursive = base == "rmdir";
            let mut force = false;
            let mut operands: Vec<String> = Vec::new();
            let mut after_ddash = false;
            for arg in &seg[i + 1..] {
                if !after_ddash && arg == "--" {
                    after_ddash = true;
                    continue;
                }
                if !after_ddash && arg.starts_with('-') && arg.len() > 1 {
                    let flags: String =
                        arg.chars().skip(1).collect::<String>().to_ascii_lowercase();
                    if flags.contains('r') {
                        recursive = true;
                    }
                    if flags.contains('f') {
                        force = true;
                    }
                } else {
                    operands.push(arg.clone());
                }
            }
            if recursive && (force || base == "rmdir") {
                for op in &operands {
                    let trimmed = op.trim_end_matches('/');
                    let op_norm = if trimmed.is_empty() { "/" } else { trimmed };
                    for t in &targets {
                        let tn_raw = t.trim_end_matches('/');
                        let tn = if tn_raw.is_empty() { "/" } else { tn_raw };
                        if op_norm == tn || op.as_str() == t.as_str() {
                            return Some(format!(
                                "Diblokir: 'rm -rf' ke root/home/direktori saat ini ('{}') tidak diizinkan.",
                                op
                            ));
                        }
                    }
                }
            }
            break;
        }
        i += 1;
    }
    None
}

fn check_command_depth(cfg: &WorkspaceConfig, command: &str, depth: usize) -> Result<(), String> {
    let cmd = command.trim();
    if cmd.is_empty() {
        return Err("Perintah kosong.".into());
    }
    let lower = cmd.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();

    if compact.contains(":(){") {
        return Err("Diblokir: pola fork bomb terdeteksi.".into());
    }
    if lower.contains("mkfs") {
        return Err("Diblokir: perintah 'mkfs' (memformat filesystem) tidak diizinkan.".into());
    }
    if command_touches_sensitive(cfg, cmd) {
        return Err(
            "Diblokir: perintah menyentuh path sensitif yang dilindungi (lihat Settings → Tool & izin → folder sensitif)."
                .into(),
        );
    }

    let tokens = tokenize(cmd);
    // Split into simple-command segments at ; & | so wrappers/arguments can be
    // analysed per command (`grep reboot file` is allowed, `sudo reboot` is not).
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    for t in &tokens {
        if is_separator(t) {
            if !cur.is_empty() {
                segments.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(t.clone());
        }
    }
    if !cur.is_empty() {
        segments.push(cur);
    }

    const WRAPPERS: &[&str] = &[
        "sudo",
        "doas",
        "env",
        "nohup",
        "command",
        "exec",
        "time",
        "systemctl",
        "bash",
        "sh",
        "zsh",
        "dash",
        "xargs",
    ];

    for seg in &segments {
        let Some(first_tok) = seg.first() else {
            continue;
        };
        let first = basename_lower(first_tok);
        let is_wrapper = WRAPPERS.contains(&first.as_str());

        // Power management: direct command or via a wrapper/shell.
        if is_power_word(&first) {
            return Err(format!(
                "Diblokir: perintah '{}' (mematikan/reboot sistem) tidak diizinkan.",
                first
            ));
        }
        if is_wrapper {
            for t in &seg[1..] {
                let w = first_word_base(t);
                if is_power_word(&w) {
                    return Err(format!(
                        "Diblokir: perintah '{}' (mematikan/reboot sistem) tidak diizinkan.",
                        w
                    ));
                }
            }
        }

        // Nested shell: `bash -c "<cmd>"` / `sh -c '<cmd>'` — re-check the inner
        // command string so quoting cannot bypass the guards.
        if depth < 3 {
            for i in 0..seg.len() {
                let b = basename_lower(&seg[i]);
                if matches!(b.as_str(), "bash" | "sh" | "zsh" | "dash") {
                    let next_is_c = seg
                        .get(i + 1)
                        .map(|s| s == "-c" || s == "-lc" || s == "-ec" || s == "-xc")
                        .unwrap_or(false);
                    if next_is_c {
                        if let Some(inner) = seg.get(i + 2) {
                            check_command_depth(cfg, inner, depth + 1)?;
                        }
                    }
                }
            }
        }

        // dd: block `if=` / `of=/dev/` when dd is the command (or invoked via wrapper).
        let dd_idx = if first == "dd" {
            Some(0)
        } else if is_wrapper {
            seg.iter().position(|t| basename_lower(t) == "dd")
        } else {
            None
        };
        if let Some(idx) = dd_idx {
            for arg in &seg[idx + 1..] {
                if arg.starts_with("if=") || arg.starts_with("of=/dev/") {
                    return Err(format!(
                        "Diblokir: 'dd' dengan '{}' (baca/tulis langsung perangkat) tidak diizinkan.",
                        truncate_exact(arg, 40)
                    ));
                }
            }
        }

        // rm -rf / | ~ | . | ..
        if let Some(reason) = rm_block_reason(seg) {
            return Err(reason);
        }
    }
    Ok(())
}

fn effective_cwd(cfg: &WorkspaceConfig) -> PathBuf {
    let root = workspace_root(cfg);
    if root.is_dir() {
        return root;
    }
    let home = home_dir();
    let home = PathBuf::from(home);
    if home.is_dir() {
        return home;
    }
    PathBuf::from("/")
}

fn parse_timeout_arg(args: &Value) -> Option<u64> {
    match args.get("timeout_s") {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

impl Worker {
    pub(crate) fn tool_bash(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if command.is_empty() {
            return ToolOutcome::err(ActivityKind::Bash, "Argumen 'command' wajib diisi.");
        }
        if let Err(reason) = check_command(&cfg.workspace, &command) {
            let short_reason = truncate_exact(reason.lines().next().unwrap_or(""), 95);
            crate::state::with_shared(&self.shared, |s| {
                s.toast(
                    format!(
                        "Perintah bash diblokir: {} — {}",
                        truncate_exact(&command, 48),
                        short_reason
                    ),
                    true,
                );
            });
            crate::backend::tools::log_tool_error(
                &self.paths,
                "bash-blocked",
                &format!("{} | cmd: {}", reason.replace('\n', " "), command),
            );
            return ToolOutcome::err(ActivityKind::Bash, format!("{reason}\nPerintah: {command}"));
        }
        let cwd = effective_cwd(&cfg.workspace);
        let cap = cfg.workspace.bash_timeout_s.clamp(1, 120);
        let timeout_s = parse_timeout_arg(args)
            .filter(|t| *t > 0)
            .map(|t| t.min(cap))
            .unwrap_or(cap);
        let title = "Jalankan perintah bash".to_string();
        let detail = format!(
            "$ {}\n\ncwd: {}\ntimeout: {} dtk\n(catatan: bash bukan sandbox; perintah berjalan sebagai user)",
            command,
            cwd.display(),
            timeout_s
        );
        if let Err(e) = self.require_permission(cfg, "bash", &title, &detail) {
            return ToolOutcome::err(ActivityKind::Bash, e);
        }
        let max_out = cfg.workspace.max_output_chars.max(500);
        let args_vec = vec!["-c".to_string(), command.clone()];
        let result = proc::run_process(
            "/bin/bash",
            &args_vec,
            &cwd,
            EnvMode::InheritSanitized,
            None,
            Duration::from_secs(timeout_s),
            &self.cancel,
            max_out.saturating_mul(4).saturating_add(8192),
        );
        let out = match result {
            Ok(o) => o,
            Err(e) => {
                return ToolOutcome::err(ActivityKind::Bash, format!("Gagal menjalankan bash: {e}"))
            }
        };
        let stdout = truncate_chars(out.stdout.trim_end(), max_out);
        let stderr = truncate_chars(out.stderr.trim_end(), max_out);
        let code_str = out
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let mut content = String::new();
        if out.timed_out {
            content.push_str(&format!(
                "TIMEOUT setelah {} dtk; proses (grup) dihentikan.\n",
                timeout_s
            ));
        }
        if out.cancelled {
            content.push_str("DIBATALKAN oleh pengguna.\n");
        }
        content.push_str(&format!("exit_code: {}\n", code_str));
        if !stdout.is_empty() {
            content.push_str(&format!("stdout:\n{stdout}\n"));
        }
        if !stderr.is_empty() {
            content.push_str(&format!("stderr:\n{stderr}\n"));
        }
        if stdout.is_empty() && stderr.is_empty() && !out.timed_out && !out.cancelled {
            content.push_str("(tidak ada output)\n");
        }
        let content = truncate_chars(&content, max_out.saturating_mul(2));
        let first_line = stdout
            .lines()
            .chain(stderr.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        let ok = out.success;
        let summary = format!(
            "exit {}{} · {}",
            code_str,
            if out.timed_out {
                " (timeout)"
            } else if out.cancelled {
                " (dibatalkan)"
            } else {
                ""
            },
            truncate_exact(&first_line, 90)
        );
        ToolOutcome {
            ok,
            content,
            kind: ActivityKind::Bash,
            summary,
        }
    }
}
