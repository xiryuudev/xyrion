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
    // The IPC wire format is one reply line: flatten multi-line status/log/
    // JSON payloads so `ipc::send` (read_line) never truncates at the first
    // newline. Tabs/pretty JSON are preserved as single-line " | " segments.
    let reply = reply
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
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
    // v0.18: single-instance desktop launch — surface the dashboard of the
    // already-running instance.
    if line == "dashboard" || line == "show" {
        crate::state::with_shared(shared, |s| {
            s.window_show_request += 1;
        });
        return Ok("dashboard".into());
    }
    // v0.18 session history commands (CLI/e2e/diagnostics).
    if line == "sessions" {
        let (list, query) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (s.sessions.clone(), s.session_query.clone())
        };
        if list.is_empty() {
            return Ok("Belum ada sesi.".into());
        }
        let mut out = format!("Sesi ({}):", list.len());
        if !query.trim().is_empty() {
            out.push_str(&format!(" filter={query:?}"));
        }
        for s in list.iter().take(50) {
            out.push_str(&format!(
                "\n{} [{}] {} · {} pesan{}",
                &s.id[..8.min(s.id.len())],
                s.last_at,
                crate::backend::truncate_exact(s.title.trim(), 48),
                s.message_count,
                if s.pinned { " · dipin" } else { "" }
            ));
        }
        return Ok(out);
    }
    if let Some(rest) = line.strip_prefix("session ") {
        let mut it = rest.split_whitespace();
        let cmd = it.next().unwrap_or("");
        let arg = it.collect::<Vec<_>>().join(" ");
        let msg = match cmd {
            "new" => BackendMsg::NewSession,
            "open" => BackendMsg::OpenSession(arg.clone()),
            "resume" => BackendMsg::ResumeSession(arg.clone()),
            "delete" => BackendMsg::DeleteSession(arg.clone()),
            "pin" => BackendMsg::PinSession {
                id: arg.clone(),
                pinned: true,
            },
            "unpin" => BackendMsg::PinSession {
                id: arg.clone(),
                pinned: false,
            },
            "export" => BackendMsg::ExportSession {
                id: if arg.is_empty() { None } else { Some(arg.clone()) },
            },
            "regenerate" => BackendMsg::RegenerateLast,
            _ => {
                return Err(
                    "session: pakai new|open <id>|resume <id>|delete <id>|pin <id>|unpin <id>|export [id]|regenerate".into(),
                )
            }
        };
        let _ = tx.send(msg);
        return Ok(format!("session {cmd} diteruskan"));
    }
    if line == "trigger" {
        let _ = tx.send(BackendMsg::StartListening);
        return Ok("listening".into());
    }
    if line == "hold-start" {
        let _ = tx.send(BackendMsg::HoldStart);
        return Ok("listening".into());
    }
    if line == "hold-end" {
        let _ = tx.send(BackendMsg::HoldEnd);
        return Ok("finishing".into());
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
        crate::overlay::clear_and_hide(shared);
        return Ok("stopped".into());
    }
    if line == "wake" || line.starts_with("wake ") {
        return crate::wake_runtime::ipc_command(line, shared, tx);
    }
    if line == "orb" || line.starts_with("orb ") {
        let arg = line.strip_prefix("orb").unwrap_or("").trim();
        return crate::overlay::orb_cli(arg, shared, tx);
    }
    if line == "overlay" || line.starts_with("overlay ") {
        let arg = line.strip_prefix("overlay").unwrap_or("").trim();
        return crate::overlay::cli(arg, shared, tx);
    }
    if line == "inbox" || line.starts_with("inbox ") {
        let arg = line.strip_prefix("inbox").unwrap_or("").trim();
        return crate::ipc::inbox_cli(arg, shared);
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

/// Inbox CLI (Q7): direct SQLite + SharedState refresh so the UI updates
/// immediately without restarting the app. Output mirrors the `inbox` tool.
fn inbox_cli(arg: &str, shared: &Shared) -> Result<String, String> {
    use crate::config::AppPaths;
    use crate::db::Database;
    let paths = AppPaths::discover();
    let db = Database::open(&paths.db_file())?;
    let limit = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.jobs.inbox_limit.clamp(20, 2000)
    };
    let mut parts = arg.split_whitespace();
    let cmd = parts.next().unwrap_or("list");
    let refresh = |shared: &Shared| -> Result<Vec<crate::state::InboxItem>, String> {
        let list = db.list_inbox(limit)?;
        crate::state::with_shared(shared, |s| s.inbox = list.clone());
        Ok(list)
    };
    let fmt = |items: &[crate::state::InboxItem]| -> String {
        if items.is_empty() {
            return "Inbox kosong.".into();
        }
        let unread = items.iter().filter(|i| !i.read).count();
        let mut out = format!("Inbox ({} item, {} belum dibaca):\n", items.len(), unread);
        for it in items.iter().take(40) {
            let body: String = it.body.replace('\n', " ").chars().take(240).collect();
            out.push_str(&format!(
                "#{} [{}] {} · {}: {}\n",
                it.id,
                if it.read { "dibaca" } else { "baru" },
                it.created_at,
                crate::backend::truncate_exact(it.title.trim(), 80),
                body
            ));
        }
        out
    };
    match cmd {
        "list" | "ls" => {
            let items = refresh(shared)?;
            Ok(fmt(&items))
        }
        "read" | "mark_read" => {
            let Some(raw) = parts.next() else {
                return Err("usage: xyrion inbox read <id>".into());
            };
            let id: i64 = raw
                .trim_start_matches('#')
                .parse()
                .map_err(|_| format!("id tidak valid: {raw}"))?;
            db.mark_inbox_read(id)?;
            let items = refresh(shared)?;
            let read = items
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.read)
                .unwrap_or(true);
            Ok(format!(
                "Item #{id} ditandai sudah dibaca ({}). {} item, {} belum dibaca.",
                if read { "dibaca" } else { "masih baru" },
                items.len(),
                items.iter().filter(|i| !i.read).count()
            ))
        }
        "read-all" | "mark_all_read" | "read_all" => {
            let items = db.list_inbox(limit)?;
            let unread: Vec<i64> = items.iter().filter(|i| !i.read).map(|i| i.id).collect();
            let mut n = 0usize;
            for id in &unread {
                if db.mark_inbox_read(*id).is_ok() {
                    n += 1;
                }
            }
            let items = refresh(shared)?;
            Ok(format!(
                "{} item ditandai sudah dibaca; {} item tersisa.",
                n,
                items.len()
            ))
        }
        "clear" => {
            db.clear_inbox()?;
            let _ = refresh(shared);
            Ok("Inbox dibersihkan (0 item).".into())
        }
        other => Err(format!(
            "inbox: perintah tidak dikenal '{other}' (list|read <id>|read-all|clear)"
        )),
    }
}

/// True when another Xyrion instance answers `ping` on the IPC socket.
/// Used by `run_gui` as a single-instance guard: a second desktop launch
/// forwards `dashboard` to the running instance and exits.
pub fn instance_alive(paths: &AppPaths) -> bool {
    let path = &paths.socket_path;
    if !Path::new(path).exists() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    if stream.write_all(b"ping\n").is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    let _ = reader.read_line(&mut reply);
    reply.trim() == "pong"
}

/// Send a command to the running app and return its reply.
pub fn send(paths: &AppPaths, command: &str) -> Result<String, String> {
    let path = &paths.socket_path;
    if !Path::new(path).exists() {
        return Err(format!("socket {} not found", path.display()));
    }
    let mut stream = UnixStream::connect(path).map_err(|e| format!("connect: {e}"))?;
    // `wake test` can take up to ~20 s (helper transcription of a WAV); other
    // commands answer immediately. Keep one generous read deadline so the CLI
    // never returns an empty reply on a slow diagnostic.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(40)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    writeln!(stream, "{command}").map_err(|e| format!("write: {e}"))?;
    stream.flush().map_err(|e| format!("flush: {e}"))?;
    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    let _ = reader.read_line(&mut reply);
    Ok(reply.trim().to_string())
}
