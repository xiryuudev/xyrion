use crate::config::AppPaths;
use crate::state::{BackendMsg, BackendTx, Shared};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

/// Spawn the IPC server (Unix socket). Commands are newline-delimited.
pub fn spawn_server(shared: Shared, tx: BackendTx, paths: AppPaths) {
    thread::Builder::new()
        .name("xyrion-ipc".into())
        .spawn(move || {
            let path = paths.socket_path.clone();
            let _ = std::fs::remove_file(&path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match UnixListener::bind(&path) {
                Ok(listener) => {
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                    for stream in listener.incoming() {
                        match stream {
                            Ok(stream) => {
                                handle_connection(stream, &shared, &tx);
                            }
                            Err(_) => thread::sleep(Duration::from_millis(100)),
                        }
                    }
                }
                Err(e) => {
                    eprintln!("xyrion ipc: failed to bind {}: {e}", path.display());
                }
            }
        })
        .ok();
}

fn handle_connection(stream: UnixStream, shared: &Shared, tx: &BackendTx) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let line = line.trim();
    let reply = match dispatch(line, shared, tx) {
        Ok(r) => r,
        Err(e) => format!("error: {e}"),
    };
    let _ = writeln!(writer, "{reply}");
    let _ = writer.flush();
}

fn dispatch(line: &str, shared: &Shared, tx: &BackendTx) -> Result<String, String> {
    if line.is_empty() {
        return Err("empty command".into());
    }
    if line == "ping" {
        return Ok("pong".into());
    }
    if line == "trigger" {
        let _ = tx.send(BackendMsg::StartListening);
        return Ok("listening".into());
    }
    if line == "toggle" {
        use crate::state::AssistantState;
        let state = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            s.state
        };
        return match state {
            AssistantState::Idle | AssistantState::Error | AssistantState::Offline => {
                let _ = tx.send(BackendMsg::StartListening);
                Ok("listening".into())
            }
            AssistantState::Speaking => {
                let s = shared.lock().unwrap_or_else(|p| p.into_inner());
                if s.config.audio.barge_in {
                    s.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                drop(s);
                let _ = tx.send(BackendMsg::StartListening);
                Ok("listening".into())
            }
            _ => {
                let _ = tx.send(BackendMsg::Stop);
                Ok("stopped".into())
            }
        };
    }
    if line == "stop" {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(s);
        let _ = tx.send(BackendMsg::Stop);
        return Ok("stopped".into());
    }
    if let Some(text) = line.strip_prefix("ask ") {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("empty ask text".into());
        }
        let _ = tx.send(BackendMsg::UserText { text, speak: true });
        return Ok("queued".into());
    }
    Err(format!("unknown command: {line}"))
}

/// Send a command to the running app and return its reply.
pub fn send(paths: &AppPaths, command: &str) -> Result<String, String> {
    let path = &paths.socket_path;
    if !Path::new(path).exists() {
        return Err(format!("socket {} not found", path.display()));
    }
    let mut stream = UnixStream::connect(path).map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    writeln!(stream, "{command}").map_err(|e| format!("write: {e}"))?;
    stream.flush().map_err(|e| format!("flush: {e}"))?;
    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    let _ = reader.read_line(&mut reply);
    Ok(reply.trim().to_string())
}
