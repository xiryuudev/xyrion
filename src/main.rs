use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::ExitCode;
use xyrion::config::{AppPaths, Config};
use xyrion::state::new_shared;

const HELP: &str = r#"Xyrion — a holographic, local-first voice assistant for Linux

USAGE:
  xyrion                 Launch the desktop app (or open the dashboard if already running)
  xyrion --autostart     Start hidden to tray+orb; no-op if an instance is already running
  xyrion trigger         Tell the running app to start listening (bind this to a hotkey)
  xyrion hold-start      Hold-to-talk: start listening until hold-end/stop
  xyrion hold-end        Hold-to-talk: finish recording and send
  xyrion toggle          Start listening when idle, stop when active
  xyrion ask <text>      Send a text request to the running app
  xyrion stop            Stop speaking / cancel the current request + hide orb/overlay
  xyrion orb <cmd>       Orb overlay: show|hide|toggle|pin|unpin|reset|act <x> <y>|bubble|state <s>
  xyrion overlay <cmd>   Overlay: ping|status|clear|suspend <ms>|image <path>|gallery <paths…>|document <path> [title]
  xyrion wake <cmd>      Wake diagnostics: status|log [n]|test <wav>|wrong [note]|miss [note]
  xyrion inbox <cmd>     Inbox: list|read <id>|read-all|clear
  xyrion doctor [opts]   Health checks (--disk, --clean [--apply], --json)
  xyrion backup [now|list]  Backup DB/config/skills/wake model to /mnt/xiryuudrive/xyrion-backup
  xyrion restore <id>    Restore a backup (pre-restore backup is made first; app must be closed)
  xyrion selftest        Run non-interactive backend checks
  xyrion --version       Print version
  xyrion --help          Show this help

CONFIG:
  ~/.config/xyrion/config.toml      Settings (also editable in the app)
  ~/.local/share/xyrion/            models, database, backups
"#;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let paths = AppPaths::discover();
    install_panic_hook(&paths);
    if args.first().map(String::as_str) == Some("--autostart") {
        return run_gui(&paths, true);
    }
    match args.first().map(String::as_str) {
        Some("-h") | Some("--help") => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("-V") | Some("--version") => {
            println!("xyrion {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("trigger") => cli_ipc(&paths, "trigger"),
        Some("hold-start") => cli_ipc(&paths, "hold-start"),
        Some("hold-end") => cli_ipc(&paths, "hold-end"),
        Some("toggle") => cli_ipc(&paths, "toggle"),
        Some("stop") => cli_ipc(&paths, "stop"),
        Some("orb") => {
            let cmd = if args.len() > 1 {
                args[1..].join(" ")
            } else {
                "status".into()
            };
            cli_ipc(&paths, &format!("orb {cmd}"))
        }
        Some("overlay") => {
            let cmd = if args.len() > 1 {
                args[1..].join(" ")
            } else {
                "ping".into()
            };
            cli_ipc(&paths, &format!("overlay {cmd}"))
        }
        Some("wake") => {
            let cmd = if args.len() > 1 {
                args[1..].join(" ")
            } else {
                "status".into()
            };
            cli_ipc(&paths, &format!("wake {cmd}"))
        }
        Some("inbox") => {
            let cmd = if args.len() > 1 {
                args[1..].join(" ")
            } else {
                "list".into()
            };
            cli_ipc(&paths, &format!("inbox {cmd}"))
        }
        Some("ask") => {
            let text = args[1..].join(" ");
            if text.trim().is_empty() {
                eprintln!("usage: xyrion ask <text>");
                return ExitCode::from(2);
            }
            cli_ipc(&paths, &format!("ask {text}"))
        }
        Some("doctor") => run_doctor(&paths, &args[1..]),
        Some("backup") => run_backup(&paths, &args[1..]),
        Some("restore") => {
            if args.len() < 2 {
                eprintln!("usage: xyrion restore <stamp|prefix>");
                return ExitCode::from(2);
            }
            run_restore(&paths, &args[1])
        }
        Some("selftest") => match xyrion::selftest::run(&paths) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("selftest failed: {e}");
                ExitCode::FAILURE
            }
        },
        Some(other) => {
            eprintln!("unknown command: {other}\n\n{HELP}");
            ExitCode::from(2)
        }
        None => run_gui(&paths, false),
    }
}

/// Best-effort crash observability: append one record per panic to
/// `<data_dir>/logs/panic.log` (one header line + backtrace) so a desktop
/// launch with stderr sent to /dev/null still leaves a trace of why the
/// process died. Chains to the previous hook, so console output is unchanged.
/// Never panics itself: all file IO is `let _ =` and failures are skipped.
fn install_panic_hook(paths: &AppPaths) {
    let log_path = paths.data_dir.join("logs").join("panic.log");
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<?>".to_string()
        };
        // Keep the header on one line even if the payload contains newlines.
        let payload: String = payload
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let header = format!(
            "=== panic {} thread={thread_name} location={location} payload={payload} ===\n",
            chrono::Local::now().to_rfc3339()
        );
        let backtrace = std::backtrace::Backtrace::force_capture();
        let _ = (|| -> std::io::Result<()> {
            if let Some(parent) = log_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)?;
            file.write_all(header.as_bytes())?;
            file.write_all(format!("{backtrace}\n").as_bytes())?;
            file.flush()?;
            Ok(())
        })();
        previous(info);
    }));
}

fn run_doctor(paths: &AppPaths, args: &[String]) -> ExitCode {
    let json = args.iter().any(|a| a == "--json");
    let clean = args.iter().any(|a| a == "--clean");
    let apply = args.iter().any(|a| a == "--apply" || a == "--yes");
    let disk = args.iter().any(|a| a == "--disk");
    // Load leniently: a broken config should be reported by doctor, not crash it.
    let cfg = Config::load(paths).unwrap_or_default();
    if clean {
        let removed = xyrion::doctor::clean_safe(paths, !apply);
        if removed.is_empty() {
            println!("Tidak ada cache/temp aman yang perlu dibersihkan.");
        } else if apply {
            println!("Dihapus ({}):", removed.len());
            for p in &removed {
                println!("  {p}");
            }
        } else {
            println!(
                "Dry-run — akan dihapus ({}); tambahkan --apply untuk menghapus:",
                removed.len()
            );
            for p in &removed {
                println!("  {p}");
            }
        }
        return ExitCode::SUCCESS;
    }
    let items = if disk {
        xyrion::doctor::disk_report(paths)
    } else {
        xyrion::doctor::run(paths, &cfg)
    };
    if json {
        println!("{}", xyrion::doctor::to_json(&items));
    } else {
        print!("{}", xyrion::doctor::format_text(&items));
    }
    let code = xyrion::doctor::exit_code(&items);
    ExitCode::from(code)
}

fn run_backup(paths: &AppPaths, args: &[String]) -> ExitCode {
    let cfg = match Config::load(paths) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config tidak valid: {e}");
            return ExitCode::FAILURE;
        }
    };
    let sub = args.first().map(String::as_str).unwrap_or("now");
    match sub {
        "list" | "ls" => {
            let root = xyrion::backup::target_for_config(&cfg);
            let list = xyrion::backup::list_backups_in(&root);
            if list.is_empty() {
                println!("Belum ada backup di {}", root.display());
                return ExitCode::SUCCESS;
            }
            for b in &list {
                println!(
                    "{}  {}  {} file  {}  model={} recordings={}",
                    b.stamp,
                    xyrion::doctor::human_bytes(b.bytes),
                    b.files,
                    if b.has_db { "db" } else { "no-db" },
                    b.has_model,
                    b.include_recordings
                );
            }
            ExitCode::SUCCESS
        }
        "now" | "run" => match xyrion::backup::backup_now_with_config(paths, &cfg) {
            Ok(rep) => {
                println!(
                    "Backup OK: {} ({} file, {})",
                    rep.dir,
                    rep.files.len(),
                    xyrion::doctor::human_bytes(rep.bytes)
                );
                if let Some(pre) = rep.pre_restore {
                    println!("Pre-restore backup: {pre}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("backup gagal: {e}");
                ExitCode::FAILURE
            }
        },
        other => {
            eprintln!("usage: xyrion backup [now|list] (tidak dikenal: {other})");
            ExitCode::from(2)
        }
    }
}

fn run_restore(paths: &AppPaths, id: &str) -> ExitCode {
    let cfg = match Config::load(paths) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config tidak valid: {e}");
            return ExitCode::FAILURE;
        }
    };
    match xyrion::backup::restore_backup_with_config(id, paths, &cfg) {
        Ok(rep) => {
            println!(
                "Restore OK dari {} ({} file, {})",
                rep.dir,
                rep.files.len(),
                xyrion::doctor::human_bytes(rep.bytes)
            );
            if let Some(pre) = rep.pre_restore {
                println!("Pre-restore backup: {pre}");
            }
            println!("Jalankan ulang Xyrion untuk memakai data hasil restore.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("restore gagal: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cli_ipc(paths: &AppPaths, command: &str) -> ExitCode {
    match xyrion::ipc::send(paths, command) {
        Ok(reply) => {
            if !reply.is_empty() {
                println!("{reply}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xyrion is not running ({e})");
            ExitCode::FAILURE
        }
    }
}

fn run_gui(paths: &AppPaths, autostart: bool) -> ExitCode {
    // Single-instance: a desktop/terminal launch while Xyrion is already
    // running opens the existing instance's dashboard and exits. `--autostart`
    // (login) stays silent instead of forcing the dashboard open.
    if xyrion::ipc::instance_alive(paths) {
        if !autostart {
            if let Err(e) = xyrion::ipc::send(paths, "dashboard") {
                eprintln!("xyrion: gagal membuka dashboard instance lama: {e}");
            }
        }
        return ExitCode::SUCCESS;
    }
    let config = match Config::ensure(paths) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to load config: {e}");
            return ExitCode::FAILURE;
        }
    };
    let shared = new_shared(config);
    let tx = xyrion::backend::spawn(shared.clone(), paths.clone());
    xyrion::ipc::spawn_server(shared.clone(), tx.clone(), paths.clone());
    // Wake-word listener (VAD-gated Whisper tiny). It watches shared.config so
    // toggling wake_enabled in Settings applies immediately.
    xyrion::voice::spawn_wake_listener(shared.clone(), paths.clone(), tx.clone());
    // Global hold-to-talk hotkey (config `[audio] hold_keys`, default lctrl+lalt).
    xyrion::hold_key::spawn_listener(shared.clone(), tx.clone());
    // v0.25 Mode Dikte: global hotkey -> Live streaming STT -> ydotool typing.
    xyrion::dictation::spawn(shared.clone(), paths.clone(), tx.clone());
    // Orb overlay: prewarm the Quickshell process in `window_mode="orb"` so the
    // first summon is fast (no-op in compact/full or when disabled).
    xyrion::overlay::prewarm(&shared);
    // Warm the persistent edge-tts helper so the first spoken answer starts fast.
    {
        let voice = shared
            .lock()
            .map(|s| s.config.voice.clone())
            .unwrap_or_default();
        xyrion::voice::prewarm_edge(&voice);
    }
    match xyrion::ui::run(shared, tx, paths.clone(), autostart) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("UI error: {e}");
            ExitCode::FAILURE
        }
    }
}
