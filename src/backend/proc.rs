//! Small process helpers shared by the bash tool, skill runner and system tools.
//!
//! No extra crates: timeout/cancel polling uses `try_wait`, and timeouts kill the
//! whole process group (`CommandExt::process_group(0)` + `bash -c "kill -KILL -- -<pgid>"`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvMode {
    /// `env_clear` + PATH, HOME, LANG, TMPDIR only (skills; never API keys).
    Minimal,
    /// Inherit the environment minus obvious secret variables.
    InheritSanitized,
}

#[derive(Clone, Debug)]
pub struct ProcOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
}

/// True for environment variables that look like secrets and must not leak into
/// AI-run commands.
pub fn is_secret_env(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "DEEPSEEK_API_KEY" | "XYRION_API_KEY" | "OPENAI_API_KEY" | "TOKEN"
    ) {
        return true;
    }
    up.contains("API_KEY")
        || up.contains("APIKEY")
        || up.contains("SECRET")
        || up.contains("PASSWORD")
        || up.contains("PASSWD")
        || up.contains("CREDENTIAL")
        || up.ends_with("_TOKEN")
        || up.ends_with("_KEY")
        || up.ends_with("_KEY_ID")
}

fn apply_env(cmd: &mut Command, mode: EnvMode) {
    match mode {
        EnvMode::Minimal => {
            cmd.env_clear();
            let path = std::env::var("PATH")
                .unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
            cmd.env("PATH", path);
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            cmd.env("HOME", home);
            let lang = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_string());
            cmd.env("LANG", lang);
            cmd.env("TMPDIR", std::env::temp_dir());
        }
        EnvMode::InheritSanitized => {
            cmd.env_clear();
            for (k, v) in std::env::vars() {
                if !is_secret_env(&k) {
                    cmd.env(k, v);
                }
            }
            if std::env::var_os("PATH").is_none() {
                cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
            }
            if std::env::var_os("HOME").is_none() {
                if let Ok(h) = std::env::var("HOME") {
                    cmd.env("HOME", h);
                }
            }
            if std::env::var_os("LANG").is_none() {
                cmd.env("LANG", "C.UTF-8");
            }
            // Keep commands non-interactive.
            cmd.env("PAGER", "cat");
            cmd.env("GIT_PAGER", "cat");
            cmd.env("TERM", "dumb");
        }
    }
}

/// Read everything from `r`, keeping at most `cap` bytes (draining the rest so
/// the child never blocks on a full pipe), then send the kept bytes.
fn read_limited<R: Read + Send + 'static>(mut r: R, cap: usize, tx: Sender<Vec<u8>>) {
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(n);
                    kept.extend_from_slice(&chunk[..take]);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = tx.send(kept);
}

fn recv_stream(rx: &Receiver<Vec<u8>>, wait: Duration) -> Vec<u8> {
    rx.recv_timeout(wait).unwrap_or_default()
}

/// Kill a whole process group (the child is started as its own group leader).
fn kill_group(pid: u32) {
    // `bash` is guaranteed to exist on Linux and its `kill` builtin understands
    // negative process-group ids reliably across procps/util-linux variants.
    let _ = Command::new("/bin/bash")
        .arg("-c")
        .arg(format!("kill -KILL -- -{pid} 2>/dev/null"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn kill_and_reap(child: &mut Child, pid: u32) {
    kill_group(pid);
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a program with a timeout and cancellation, capturing stdout/stderr.
pub fn run_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env_mode: EnvMode,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    cancel: &AtomicBool,
    max_bytes_per_stream: usize,
) -> Result<ProcOutput, String> {
    if !cwd.is_dir() {
        return Err(format!(
            "working directory tidak ditemukan: {}",
            cwd.display()
        ));
    }
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.current_dir(cwd);
    apply_env(&mut cmd, env_mode);
    cmd.stdin(if stdin_data.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Own process group so timeouts can kill grandchildren too.
    cmd.process_group(0);

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("'{program}' tidak ditemukan di PATH")
        } else {
            format!("gagal menjalankan '{program}': {e}")
        }
    })?;
    let pid = child.id();

    // Feed stdin from a helper thread so a non-reading child cannot block us.
    if let (Some(data), Some(mut stdin)) = (stdin_data, child.stdin.take()) {
        let data = data.to_vec();
        let _ = thread::Builder::new()
            .name("xyrion-stdin".into())
            .spawn(move || {
                let _ = stdin.write_all(&data);
                let _ = stdin.flush();
            });
    }

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
    let cap = max_bytes_per_stream.max(4096);
    if let Some(stdout) = child.stdout.take() {
        let _ = thread::Builder::new()
            .name("xyrion-stdout".into())
            .spawn(move || read_limited(stdout, cap, out_tx));
    }
    if let Some(stderr) = child.stderr.take() {
        let _ = thread::Builder::new()
            .name("xyrion-stderr".into())
            .spawn(move || read_limited(stderr, cap, err_tx));
    }

    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    kill_and_reap(&mut child, pid);
                    break;
                }
                if started.elapsed() >= timeout {
                    timed_out = true;
                    kill_and_reap(&mut child, pid);
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                kill_and_reap(&mut child, pid);
                return Err(format!("gagal menunggu proses '{program}': {e}"));
            }
        }
    }

    let stdout_bytes = recv_stream(&out_rx, Duration::from_millis(500));
    let stderr_bytes = recv_stream(&err_rx, Duration::from_millis(500));
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    let success = !timed_out && !cancelled && exit_code == Some(0);
    Ok(ProcOutput {
        stdout,
        stderr,
        exit_code,
        success,
        timed_out,
        cancelled,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Resolve an executable: explicit paths are expanded (`~`); bare names are
/// searched on PATH plus `~/.cargo/bin`, `~/.local/bin` and common system dirs.
pub fn resolve_binary(name: &str) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = crate::config::expand_tilde(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        for d in path.split(':') {
            if !d.is_empty() {
                dirs.push(PathBuf::from(d));
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    for extra in [".cargo/bin", ".local/bin", ".bun/bin"] {
        dirs.push(PathBuf::from(&home).join(extra));
    }
    for d in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/local/sbin",
        "/usr/sbin",
        "/sbin",
    ] {
        dirs.push(PathBuf::from(d));
    }
    for dir in dirs {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(md) => md.is_file() && (md.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

/// Spawn a detached process (GUI apps / open URL). Reaps it from a helper thread.
pub fn spawn_detached(program: &Path, args: &[String], cwd: Option<&Path>) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(cwd) = cwd {
        if cwd.is_dir() {
            cmd.current_dir(cwd);
        }
    }
    apply_env(&mut cmd, EnvMode::InheritSanitized);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("gagal menjalankan {}: {e}", program.display()))?;
    let _ = thread::Builder::new()
        .name("xyrion-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}
