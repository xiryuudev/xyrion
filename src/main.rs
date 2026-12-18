use std::env;
use std::process::ExitCode;
use xyrion::config::{AppPaths, Config};
use xyrion::state::new_shared;

const HELP: &str = r#"Xyrion — a holographic, local-first voice assistant for Linux

USAGE:
  xyrion                 Launch the desktop app
  xyrion trigger         Tell the running app to start listening (bind this to a hotkey)
  xyrion toggle          Start listening when idle, stop when active
  xyrion ask <text>      Send a text request to the running app
  xyrion stop            Stop speaking / cancel the current request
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
        Some("toggle") => cli_ipc(&paths, "toggle"),
        Some("stop") => cli_ipc(&paths, "stop"),
        Some("ask") => {
            let text = args[1..].join(" ");
            if text.trim().is_empty() {
                eprintln!("usage: xyrion ask <text>");
                return ExitCode::from(2);
            }
            cli_ipc(&paths, &format!("ask {text}"))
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
        None => run_gui(&paths),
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

fn run_gui(paths: &AppPaths) -> ExitCode {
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
    // Warm the persistent edge-tts helper so the first spoken answer starts fast.
    {
        let voice = shared
            .lock()
            .map(|s| s.config.voice.clone())
            .unwrap_or_default();
        xyrion::voice::prewarm_edge(&voice);
    }
    match xyrion::ui::run(shared, tx, paths.clone()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("UI error: {e}");
            ExitCode::FAILURE
        }
    }
}
