//! Overlay 2.0 + Orb overlay client (Quickshell/QML process over a Unix
//! socket). See plan.md §4.2/§4.6.
//!
//! Architecture: the QML process is spawned lazily (`qs -p <overlay dir>
//! --allow-duplicate`), owns `$XDG_RUNTIME_DIR/xyrion-overlay.sock`, and speaks
//! newline-delimited JSON. Requests are correlated by `id`; asynchronous
//! events are queued in `EVENTS` and drained by the UI loop (which turns clicks
//! and bubble messages into backend messages).
//!
//! If the overlay cannot start (binary missing, QML error, crash), `sync_orb`
//! reports fallback=true so the UI can skip orb-dependent visuals (v0.18: the
//! 420×420 window; `tampilkan` falls back to egui artifact windows.

use crate::config::AppPaths;
use crate::state::{with_shared, AssistantState, BackendTx, Shared};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const REQ_TIMEOUT: Duration = Duration::from_secs(3);

struct Client {
    writer: Mutex<Option<UnixStream>>,
    pending: Mutex<HashMap<String, Sender<Value>>>,
    child: Mutex<Option<Child>>,
    counter: AtomicU64,
    connected: AtomicBool,
}

fn client() -> &'static Client {
    static C: OnceLock<Client> = OnceLock::new();
    C.get_or_init(|| Client {
        writer: Mutex::new(None),
        pending: Mutex::new(HashMap::new()),
        child: Mutex::new(None),
        counter: AtomicU64::new(1),
        connected: AtomicBool::new(false),
    })
}

fn events() -> &'static Mutex<VecDeque<Value>> {
    static E: OnceLock<Mutex<VecDeque<Value>>> = OnceLock::new();
    E.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn shared_slot() -> &'static Mutex<Option<Shared>> {
    static S: OnceLock<Mutex<Option<Shared>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

fn start_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn last_active() -> &'static Mutex<Option<Instant>> {
    static T: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(None))
}

fn last_ensure() -> &'static Mutex<Option<Instant>> {
    static T: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(None))
}

/// While an `act`/glide choreography is playing, `sync_orb` must not immediately
/// overwrite the orb state back to idle (otherwise the tether/arrival pulse is
/// cut off and the orb snaps back before the user sees it).
fn acting_until() -> &'static Mutex<Option<Instant>> {
    static T: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(None))
}

fn mark_acting(ms: u64) {
    *acting_until().lock().unwrap_or_else(|p| p.into_inner()) =
        Some(Instant::now() + Duration::from_millis(ms));
}

fn is_acting() -> bool {
    acting_until()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .map(|t| t > Instant::now())
        .unwrap_or(false)
}

fn store_shared(shared: &Shared) {
    let mut g = shared_slot().lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        *g = Some(shared.clone());
    }
}

/// The app-wide `Shared` handle registered during overlay boot, if any.
///
/// Used by helpers (e.g. markdown copy feedback) that only have an `egui::Ui`
/// but still need to push a toast.
pub fn global_shared() -> Option<Shared> {
    shared_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Push a toast using the globally registered `Shared` (no-op before boot).
pub fn toast_global(text: impl Into<String>, error: bool) {
    let text = text.into();
    if let Some(shared) = global_shared() {
        crate::state::with_shared(&shared, |s| s.toast(text, error));
    }
}

/// Last UI language successfully read by [`t_global`] (0 = En, 1 = Id).
/// Lets `t_global` answer without ever blocking on the shared-state lock.
static LANG_CACHE: AtomicU8 = AtomicU8::new(0);

/// Translate a UI string using the language from the globally registered
/// config (English when the app has not booted yet).
///
/// Deliberately uses `try_lock`, never a blocking lock: this helper is called
/// from backend code that may already hold the shared-state lock, and the
/// mutex is not re-entrant — a blocking re-lock self-deadlocks the calling
/// thread (and with it the whole app, since every other thread queues behind
/// the lock it holds). When the lock is contended — including held by the
/// calling thread itself — the last successfully read language is used.
pub fn t_global(key: &str) -> &'static str {
    let lang = global_shared()
        .and_then(|shared| {
            shared.try_lock().ok().map(|s| {
                let lang = crate::i18n::resolve(&s.config.ui.language);
                LANG_CACHE.store(
                    match lang {
                        crate::i18n::Lang::Id => 1,
                        crate::i18n::Lang::En => 0,
                    },
                    Ordering::SeqCst,
                );
                lang
            })
        })
        .unwrap_or_else(|| match LANG_CACHE.load(Ordering::SeqCst) {
            1 => crate::i18n::Lang::Id,
            _ => crate::i18n::Lang::En,
        });
    crate::i18n::t(lang, key)
}

fn socket_path() -> PathBuf {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(runtime).join("xyrion-overlay.sock")
}

/// `$XDG_DATA_HOME/xyrion` or `~/.local/share/xyrion`.
fn data_dir() -> PathBuf {
    AppPaths::discover().data_dir
}

fn copy_dir_all_changed(src: &Path, dst: &Path) -> std::io::Result<bool> {
    std::fs::create_dir_all(dst)?;
    let mut changed = false;
    for ent in std::fs::read_dir(src)? {
        let ent = ent?;
        let p = ent.path();
        let out = dst.join(ent.file_name());
        if p.is_dir() {
            changed |= copy_dir_all_changed(&p, &out)?;
        } else {
            let bytes = std::fs::read(&p)?;
            changed |= write_if_changed(&out, &bytes)?;
        }
    }
    Ok(changed)
}

/// QML assets embedded in the binary. The release tarball only ships the
/// executable, so relying on the checkout's `overlay/` path left installed
/// builds on a stale materialized copy after every overlay update.
const EMBEDDED_QML: &[(&str, &str)] = &[
    ("shell.qml", include_str!("../overlay/shell.qml")),
    (
        "theme/Theme.qml",
        include_str!("../overlay/theme/Theme.qml"),
    ),
    (
        "components/BackdropLayer.qml",
        include_str!("../overlay/components/BackdropLayer.qml"),
    ),
    (
        "components/ControlsBar.qml",
        include_str!("../overlay/components/ControlsBar.qml"),
    ),
    (
        "components/DrawLayer.qml",
        include_str!("../overlay/components/DrawLayer.qml"),
    ),
    (
        "components/GalleryViewer.qml",
        include_str!("../overlay/components/GalleryViewer.qml"),
    ),
    (
        "components/HighlightLayer.qml",
        include_str!("../overlay/components/HighlightLayer.qml"),
    ),
    (
        "components/HudLayer.qml",
        include_str!("../overlay/components/HudLayer.qml"),
    ),
    (
        "components/ImageViewer.qml",
        include_str!("../overlay/components/ImageViewer.qml"),
    ),
    (
        "components/OrbBubble.qml",
        include_str!("../overlay/components/OrbBubble.qml"),
    ),
    (
        "components/OrbCaption.qml",
        include_str!("../overlay/components/OrbCaption.qml"),
    ),
    (
        "components/OrbLayer.qml",
        include_str!("../overlay/components/OrbLayer.qml"),
    ),
    (
        "components/OrbMenu.qml",
        include_str!("../overlay/components/OrbMenu.qml"),
    ),
    (
        "components/OrbTether.qml",
        include_str!("../overlay/components/OrbTether.qml"),
    ),
    (
        "components/OrbVisual.qml",
        include_str!("../overlay/components/OrbVisual.qml"),
    ),
    (
        "components/PointerLayer.qml",
        include_str!("../overlay/components/PointerLayer.qml"),
    ),
    (
        "components/TextLayer.qml",
        include_str!("../overlay/components/TextLayer.qml"),
    ),
];
const EMBEDDED_QML_BYTES: &[(&str, &[u8])] = &[(
    "components/orb.frag.qsb",
    include_bytes!("../overlay/components/orb.frag.qsb"),
)];

fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).map(|cur| cur == bytes).unwrap_or(false) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(true)
}

/// Write the compiled-in overlay QML (and shader) to `<data>/tools/overlay`,
/// updating files whose content changed. Used by installed binaries whose
/// `CARGO_MANIFEST_DIR` checkout no longer exists.
fn materialize_embedded_qml() -> (Option<PathBuf>, bool) {
    let data = data_dir().join("tools/overlay");
    let mut changed = false;
    for (rel, content) in EMBEDDED_QML {
        match write_if_changed(&data.join(rel), content.as_bytes()) {
            Ok(c) => changed |= c,
            Err(e) => log_line(&format!("materialize embedded overlay {rel} gagal: {e}")),
        }
    }
    for (rel, bytes) in EMBEDDED_QML_BYTES {
        match write_if_changed(&data.join(rel), bytes) {
            Ok(c) => changed |= c,
            Err(e) => log_line(&format!("materialize embedded overlay {rel} gagal: {e}")),
        }
    }
    let dir = if data.join("shell.qml").exists() {
        Some(data)
    } else {
        None
    };
    (dir, changed)
}

/// Prefer the checkout's `overlay/` tree during development; otherwise write
/// the embedded overlay assets into `<data>/tools/overlay` so installed builds
/// ship the same QML as the source (QML + compiled `orb.frag.qsb`). Returns
/// `(dir, changed)` where `changed` means existing overlay files were updated.
fn materialize_repo_qml() -> (Option<PathBuf>, bool) {
    let data = data_dir().join("tools/overlay");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("overlay");
    if src.join("shell.qml").exists() {
        match copy_dir_all_changed(&src, &data) {
            Ok(changed) => return (Some(data), changed),
            Err(e) => log_line(&format!("materialize overlay gagal: {e}")),
        }
    }
    let (embedded, changed) = materialize_embedded_qml();
    if embedded.is_some() {
        return (embedded, changed);
    }
    let dir = if data.join("shell.qml").exists() {
        Some(data)
    } else {
        None
    };
    (dir, false)
}

/// Locate the overlay QML directory: `[overlay] qml_dir`, `XYRION_OVERLAY_DIR`,
/// the repo checkout (materialized into `<data>/tools/overlay`), or the
/// materialized copy.
pub fn qml_dir(cfg: &crate::config::OverlayConfig) -> Option<PathBuf> {
    resolve_qml_dir(cfg).0
}

/// Resolve the QML dir and report `(dir, changed, managed)`. Custom
/// `[overlay] qml_dir` / `XYRION_OVERLAY_DIR` overrides are user-managed and
/// never rewritten or auto-restarted.
fn resolve_qml_dir(cfg: &crate::config::OverlayConfig) -> (Option<PathBuf>, bool, bool) {
    if !cfg.qml_dir.trim().is_empty() {
        let p = PathBuf::from(cfg.qml_dir.trim());
        if p.join("shell.qml").exists() {
            return (Some(p), false, false);
        }
    }
    if let Ok(env) = std::env::var("XYRION_OVERLAY_DIR") {
        let p = PathBuf::from(env);
        if p.join("shell.qml").exists() {
            return (Some(p), false, false);
        }
    }
    let (dir, changed) = materialize_repo_qml();
    (dir, changed, true)
}

/// Fingerprint of the compiled-in overlay QML+shader; persisted next to the
/// materialized files so a new app version restarts a leftover overlay process
/// even when the files on disk already match (e.g. doctor/materialize ran before).
fn overlay_fingerprint() -> String {
    let mut h = Sha256::new();
    for (rel, content) in EMBEDDED_QML {
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update(content.as_bytes());
        h.update([0u8]);
    }
    for (rel, bytes) in EMBEDDED_QML_BYTES {
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update(bytes);
        h.update([0u8]);
    }
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn qml_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            qml_sources(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn read_log_tail() -> String {
    let path = data_dir().join("logs/overlay.log");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return String::new();
    };
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() > 8 {
        lines = lines[lines.len() - 8..].to_vec();
    }
    lines.join(" | ")
}

fn log_line(msg: &str) {
    use std::io::Write as _;
    let dir = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("overlay.log"))
    {
        let _ = writeln!(
            f,
            "{} [rust] {}",
            chrono::Local::now().format("%H:%M:%S"),
            msg
        );
    }
}

fn mark_shared(shared: &Shared, running: bool, available: bool, err: Option<String>) {
    with_shared(shared, |s| {
        s.overlay.running = running;
        s.overlay.available = available;
        s.overlay.last_error = err;
        if !running {
            s.overlay.active = false;
            s.overlay.orb_visible = false;
            s.overlay.mode.clear();
            s.overlay.title.clear();
        }
    });
}

fn spawn_reader(stream: UnixStream) {
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("xyrion-overlay-reader".into())
        .spawn(move || {
            let mut reader = BufReader::new(reader_stream);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(id) = v.get("id").and_then(|i| i.as_str()) {
                            let sender = client()
                                .pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(id);
                            if let Some(tx) = sender {
                                let _ = tx.send(v);
                                continue;
                            }
                        }
                        if v.get("event").and_then(|e| e.as_str()).is_some() {
                            let mut q = events().lock().unwrap_or_else(|p| p.into_inner());
                            if q.len() < 256 {
                                q.push_back(v);
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            // EOF: overlay went away.
            client().connected.store(false, Ordering::SeqCst);
            if let Ok(mut w) = client().writer.lock() {
                *w = None;
            }
            if let Some(shared) = shared_slot()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
            {
                mark_shared(
                    &shared,
                    false,
                    false,
                    Some("overlay process berhenti".into()),
                );
            }
        })
        .ok();
}

fn attach_stream(stream: UnixStream) -> Result<(), String> {
    let writer = stream
        .try_clone()
        .map_err(|e| format!("clone socket: {e}"))?;
    spawn_reader(stream);
    *client().writer.lock().unwrap_or_else(|p| p.into_inner()) = Some(writer);
    client().connected.store(true, Ordering::SeqCst);
    Ok(())
}

/// Write one JSON line to the overlay (no reply wait).
fn write_json(v: &Value) -> Result<(), String> {
    let line = serde_json::to_string(v).map_err(|e| format!("serialize: {e}"))?;
    let mut guard = client().writer.lock().unwrap_or_else(|p| p.into_inner());
    let Some(w) = guard.as_mut() else {
        return Err("overlay tidak terhubung".into());
    };
    w.write_all(line.as_bytes())
        .and_then(|_| w.write_all(b"\n"))
        .and_then(|_| w.flush())
        .map_err(|e| format!("tulis socket overlay: {e}"))
}

/// Send a request and wait for its reply (`id`-correlated).
fn request(op: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    let id = format!("c{}", client().counter.fetch_add(1, Ordering::SeqCst));
    let mut obj = json!({"v": 1, "id": id, "op": op});
    if let (Some(dst), Some(src)) = (obj.as_object_mut(), params.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let (tx, rx) = mpsc::channel::<Value>();
    client()
        .pending
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.clone(), tx);
    if let Err(e) = write_json(&obj) {
        client()
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        return Err(e);
    }
    let res = match rx.recv_timeout(timeout) {
        Ok(v) => {
            if v.get("ok").and_then(|o| o.as_bool()) == Some(false) {
                let msg = v
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("overlay menolak perintah");
                Err(format!("overlay: {msg}"))
            } else {
                Ok(v)
            }
        }
        Err(_) => Err(format!("overlay: timeout menunggu balasan '{op}'")),
    };
    client()
        .pending
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
    res
}

fn try_existing_connection() -> bool {
    if client().connected.load(Ordering::SeqCst) {
        return true;
    }
    if let Ok(stream) = UnixStream::connect(socket_path()) {
        // No read timeout on the persistent reader: a timeout would look like
        // EOF and drop an idle connection every few seconds.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        if attach_stream(stream).is_ok() {
            if request("ping", json!({}), Duration::from_millis(900)).is_ok() {
                return true;
            }
            client().connected.store(false, Ordering::SeqCst);
            *client().writer.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
    false
}

/// Send one shutdown request to whichever overlay listener accepts a fresh
/// socket connection. Multiple stale `qs --allow-duplicate` processes can
/// share the same socket path, so the caller loops until none accepts.
fn send_overlay_shutdown_once() -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let msg = b"{\"v\":1,\"op\":\"shutdown\"}\n";
    if stream.write_all(msg).is_err() || stream.flush().is_err() {
        return false;
    }
    // Keep the socket open until the reply arrives: dropping immediately can
    // make the QML socket server discard the request before handling it.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    true
}

/// Ask every overlay process (our child or leftovers from previous app runs)
/// to exit and release the socket when materialized QML changed, so the
/// replacement process loads the new files.
fn shutdown_overlay_for_qml_update() {
    // Do not attach the persistent reader here: multiple stale listeners can
    // share the socket path; raw one-shot connections let us shut each one
    // down until no listener accepts anymore.
    client().connected.store(false, Ordering::SeqCst);
    *client().writer.lock().unwrap_or_else(|p| p.into_inner()) = None;
    let _ = kill_child();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if !send_overlay_shutdown_once() {
            break;
        }
        std::thread::sleep(Duration::from_millis(180));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if UnixStream::connect(socket_path()).is_err() {
            break;
        }
        let _ = send_overlay_shutdown_once();
        std::thread::sleep(Duration::from_millis(80));
    }
    let _ = std::fs::remove_file(socket_path());
    // Let old reader threads observe EOF before a new connection attaches.
    std::thread::sleep(Duration::from_millis(80));
}

/// Ensure the overlay process is running and connected. `shared` is used for
/// config + live state; safe to call from any thread.
pub fn ensure_started(shared: &Shared) -> Result<(), String> {
    store_shared(shared);
    let (overlay_cfg, ui_cfg) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (s.config.overlay.clone(), s.config.ui.clone())
    };
    // Materialize/refresh QML before connecting to a possibly leftover overlay
    // from a previous app process. If files changed OR the persisted QML
    // fingerprint differs from this binary (stale leftover qs even when files
    // were already materialized), shut down all old listeners so the new QML
    // is actually loaded.
    let (resolved_dir, qml_changed, managed_qml) = if overlay_cfg.enabled {
        resolve_qml_dir(&overlay_cfg)
    } else {
        (None, false, false)
    };
    let marker_path = data_dir().join("tools/overlay/.fingerprint");
    let fingerprint = overlay_fingerprint();
    let marker_matches = !managed_qml
        || std::fs::read_to_string(&marker_path)
            .map(|s| s.trim() == fingerprint)
            .unwrap_or(false);
    if managed_qml && (qml_changed || !marker_matches) {
        shutdown_overlay_for_qml_update();
    }
    if try_existing_connection() {
        mark_shared(shared, true, true, None);
        return Ok(());
    }
    let _guard = start_lock().lock().unwrap_or_else(|p| p.into_inner());
    if try_existing_connection() {
        mark_shared(shared, true, true, None);
        return Ok(());
    }
    if !overlay_cfg.enabled {
        return Err("overlay dinonaktifkan ([overlay] enabled=false)".into());
    }
    let dir = resolved_dir
        .ok_or_else(|| format!("direktori QML overlay tidak ditemukan (cari shell.qml di {} atau atur [overlay] qml_dir)", env!("CARGO_MANIFEST_DIR")))?;
    let mut sources = Vec::new();
    qml_sources(&dir, &mut sources);
    if sources.is_empty() {
        return Err(format!("QML overlay kosong di {}", dir.display()));
    }
    let log_dir = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("overlay.log");
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("buka log overlay: {e}"))?;
    let err = out.try_clone().map_err(|e| format!("clone log: {e}"))?;
    let mut cmd = Command::new("qs");
    cmd.arg("-p")
        .arg(&dir)
        .arg("--allow-duplicate")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    if overlay_cfg.reduced_motion {
        cmd.env("XYRION_OVERLAY_REDUCED_MOTION", "1");
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("gagal menjalankan `qs` ({}): {e}", dir.display()))?;
    *client().child.lock().unwrap_or_else(|p| p.into_inner()) = Some(child);

    // Wait for the socket to come up (max ~7 s), failing early if qs exits.
    let mut stream: Option<UnixStream> = None;
    let deadline = Instant::now() + Duration::from_millis(7000);
    while Instant::now() < deadline {
        if let Ok(s) = UnixStream::connect(socket_path()) {
            stream = Some(s);
            break;
        }
        let exited = client()
            .child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten());
        if exited.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let Some(stream) = stream else {
        let tail = read_log_tail();
        let _ = kill_child();
        let detail = if tail.is_empty() {
            "socket tidak muncul".to_string()
        } else {
            tail.clone()
        };
        mark_shared(
            shared,
            false,
            false,
            Some(format!("overlay tidak siap: {detail}")),
        );
        return Err(format!(
            "overlay tidak siap (socket {} tidak muncul){}",
            socket_path().display(),
            if tail.is_empty() {
                String::new()
            } else {
                format!(": {tail}")
            }
        ));
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    attach_stream(stream)?;
    let ping = request("ping", json!({}), Duration::from_millis(2500)).map_err(|e| {
        let tail = read_log_tail();
        let _ = kill_child();
        mark_shared(shared, false, false, Some(format!("{e}: {tail}")));
        format!(
            "overlay tidak menjawab ping: {e}{}",
            if tail.is_empty() {
                String::new()
            } else {
                format!(" ({tail})")
            }
        )
    })?;
    let _ = ping;
    // Optional config push (QML may ignore unknown ops gracefully).
    let cfg_op = json!({
        "v": 1,
        "op": "config",
        "reduced_motion": overlay_cfg.reduced_motion,
        "orb_fps": overlay_cfg.orb_fps,
        "orb_size": ui_cfg.orb_size,
        "dim": overlay_cfg.dim,
    });
    let _ = write_json(&cfg_op);
    mark_shared(shared, true, true, None);
    if managed_qml {
        let _ = std::fs::write(&marker_path, format!("{fingerprint}\n"));
    }
    log_line("overlay siap");
    Ok(())
}

fn kill_child() -> Result<(), String> {
    let mut g = client().child.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut c) = g.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    client().connected.store(false, Ordering::SeqCst);
    *client().writer.lock().unwrap_or_else(|p| p.into_inner()) = None;
    Ok(())
}

/// Stop the overlay process (app shutdown / panic).
pub fn shutdown() {
    if client().connected.load(Ordering::SeqCst) {
        let _ = write_json(&json!({"v": 1, "op": "shutdown"}));
        std::thread::sleep(Duration::from_millis(60));
    }
    let _ = kill_child();
}

/// Hide overlay temporarily (for screenshot/OCR); QML auto-restores after `ms`.
pub fn suspend(ms: u64) {
    if client().connected.load(Ordering::SeqCst) {
        let _ = write_json(
            &json!({"v": 1, "id": format!("s{}", client().counter.fetch_add(1, Ordering::SeqCst)), "op": "suspend", "ms": ms}),
        );
    }
}

// ── scene builders ──────────────────────────────────────────────────────────

/// Expand `~/`, make absolute (relative to workspace root when cwd is not
/// useful), verify existence and return a canonical path string.
pub fn resolve_local_path(raw: &str, workspace_root: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path kosong".into());
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(rest)
    } else if raw == "~" {
        PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
    } else {
        PathBuf::from(raw)
    };
    let p = if expanded.is_absolute() {
        expanded
    } else if !workspace_root.trim().is_empty() {
        PathBuf::from(workspace_root.trim()).join(expanded)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };
    if !p.exists() {
        return Err(format!("file tidak ditemukan: {}", p.display()));
    }
    if !p.is_file() {
        return Err(format!("bukan file: {}", p.display()));
    }
    Ok(std::fs::canonicalize(&p).unwrap_or(p).display().to_string())
}

/// Validate an image source: local file path or (if allowed) http(s) URL.
pub fn resolve_image_src(
    raw: &str,
    workspace_root: &str,
    allow_remote: bool,
) -> Result<String, String> {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        if allow_remote {
            return Ok(t.to_string());
        }
        return Err(format!(
            "URL gambar jarak jauh ditolak (aktifkan [overlay] allow_remote_images): {}",
            crate::backend::truncate_exact(t, 80)
        ));
    }
    resolve_local_path(t, workspace_root)
}

/// Scene for one image (interactive) or a gallery of images.
pub fn image_scene(
    paths: &[String],
    title: &str,
    caption: &str,
    index: usize,
    interval_ms: Option<u64>,
    actions: &[Value],
) -> Value {
    let title = title.trim();
    if paths.len() <= 1 {
        let src = paths.first().cloned().unwrap_or_default();
        let mut layer = json!({"type": "image", "src": src});
        if !title.is_empty() {
            layer["title"] = json!(title);
        }
        if !caption.trim().is_empty() {
            layer["caption"] = json!(caption.trim());
        }
        let mut scene = json!({
            "mode": "interactive",
            "dim": 0.55,
            "close_on_click_outside": true,
            "watchdog_ms": 600000,
            "title": title,
            "layers": [layer],
        });
        if !actions.is_empty() {
            scene["actions"] = json!(actions);
        }
        scene
    } else {
        let items: Vec<Value> = paths
            .iter()
            .enumerate()
            .map(|(i, src)| {
                let mut item = json!({"src": src});
                if i == 0 && !title.is_empty() {
                    item["title"] = json!(title);
                }
                item
            })
            .collect();
        let mut gallery = json!({
            "type": "gallery",
            "items": items,
            "index": index.min(paths.len().saturating_sub(1)),
            "loop": true,
            "thumbnails": true,
        });
        if let Some(ms) = interval_ms {
            gallery["interval_ms"] = json!(ms.max(800));
        }
        let mut scene = json!({
            "mode": "interactive",
            "dim": 0.60,
            "close_on_click_outside": true,
            "watchdog_ms": 600000,
            "title": title,
            "layers": [gallery],
        });
        if !actions.is_empty() {
            scene["actions"] = json!(actions);
        }
        scene
    }
}

/// Show an image/gallery scene.
pub fn show_images(
    shared: &Shared,
    paths: &[String],
    title: &str,
    caption: &str,
    index: usize,
    interval_ms: Option<u64>,
    actions: &[Value],
) -> Result<(), String> {
    if paths.is_empty() {
        return Err("tidak ada gambar".into());
    }
    let scene = image_scene(paths, title, caption, index, interval_ms, actions);
    show_scene(shared, scene)
}

/// Show an arbitrary scene object (validate minimal shape).
pub fn show_scene(shared: &Shared, scene: Value) -> Result<(), String> {
    if !scene.is_object() {
        return Err("scene harus objek JSON".into());
    }
    ensure_started(shared)?;
    let mode = scene
        .get("mode")
        .and_then(|m| m.as_str())
        .unwrap_or("interactive")
        .to_string();
    let title = scene
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    request("show", json!({"scene": scene}), REQ_TIMEOUT)?;
    with_shared(shared, |s| {
        s.overlay.running = true;
        s.overlay.available = true;
        s.overlay.active = true;
        s.overlay.mode = mode;
        s.overlay.title = title;
        s.overlay.scene_id += 1;
        s.overlay.since = Some(Instant::now());
        s.overlay.last_error = None;
    });
    Ok(())
}

/// Replace one layer in the current scene (v0.12 document overlay page
/// updates). `layer_id` matches the layer's `id` field; QML `update` op
/// `replaceLayer` preserves the current gallery page from `layer.index`.
pub fn update_layer(shared: &Shared, layer_id: &str, layer: Value) -> Result<(), String> {
    ensure_started(shared)?;
    // QML `handleUpdate` reads the layer from `patch.layer` (top-level `layer`
    // is ignored) while `layer_id` sits next to it on the message.
    request(
        "update",
        json!({"layer_id": layer_id, "patch": {"layer": layer}}),
        REQ_TIMEOUT,
    )
    .map(|_| ())
}

/// Clear the current scene (orb stays as-is).
pub fn clear_scene(shared: &Shared) -> Result<(), String> {
    if client().connected.load(Ordering::SeqCst) {
        let _ = request("clear", json!({}), Duration::from_millis(1200));
    }
    with_shared(shared, |s| {
        s.overlay.active = false;
        s.overlay.mode.clear();
        s.overlay.title.clear();
        s.overlay.since = None;
    });
    Ok(())
}

// ── orb commands ─────────────────────────────────────────────────────────────

/// Wake feedback (v0.12): a wake-origin turn shows the orb as "listening"
/// **only while the microphone is actually recording**. As soon as the
/// recording ends and the worker enters `Thinking` for STT/verification the
/// orb follows the real state ("Mikir…"), matching the dashboard.
fn map_state(state: AssistantState) -> &'static str {
    match state {
        AssistantState::Listening => "listening",
        AssistantState::Thinking | AssistantState::Executing => {
            if matches!(state, AssistantState::Executing) {
                "executing"
            } else {
                "thinking"
            }
        }
        AssistantState::Speaking => "speaking",
        AssistantState::AwaitingConfirm | AssistantState::AwaitingInput => "awaiting",
        AssistantState::Error => "error",
        AssistantState::Offline => "offline",
        _ => "idle",
    }
}

fn is_active_state(state: AssistantState) -> bool {
    matches!(
        state,
        AssistantState::Listening
            | AssistantState::Thinking
            | AssistantState::Executing
            | AssistantState::Speaking
            | AssistantState::AwaitingConfirm
            | AssistantState::AwaitingInput
            | AssistantState::Error
    )
}

fn current_state(shared: &Shared) -> AssistantState {
    shared.lock().unwrap_or_else(|p| p.into_inner()).state
}

fn touch_active() {
    *last_active().lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
}

fn orb_overlay_enabled(shared: &Shared) -> bool {
    let s = shared.lock().unwrap_or_else(|p| p.into_inner());
    s.config.overlay.enabled && s.config.overlay.orb_enabled
}

fn set_orb_state(shared: &Shared, state: &str) -> Result<(), String> {
    let (pinned, auto_hide_ms, size) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.overlay.orb_pinned || s.config.ui.orb_pin,
            s.config.ui.orb_auto_hide_ms,
            s.config.ui.orb_size,
        )
    };
    request(
        "orb",
        json!({
            "action": "state",
            "state": state,
            "pinned": pinned,
            "auto_hide_ms": auto_hide_ms,
            "size": size,
        }),
        Duration::from_millis(1200),
    )?;
    with_shared(shared, |s| {
        s.overlay.orb_state = state.to_string();
    });
    Ok(())
}

fn orb_show_inner(shared: &Shared, state: &str) -> Result<(), String> {
    ensure_started(shared)?;
    let (pinned, auto_hide_ms, size, visible) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.overlay.orb_pinned || s.config.ui.orb_pin,
            s.config.ui.orb_auto_hide_ms,
            s.config.ui.orb_size,
            s.overlay.orb_visible,
        )
    };
    let action = if visible { "state" } else { "show" };
    request(
        "orb",
        json!({
            "action": action,
            "state": state,
            "pinned": pinned,
            "auto_hide_ms": auto_hide_ms,
            "size": size,
        }),
        Duration::from_millis(1500),
    )?;
    if !visible {
        if let Some((x, y)) = saved_orb_pos() {
            let _ = write_json(&json!({"v": 1, "op": "orb", "action": "pos", "x": x, "y": y}));
            with_shared(shared, |s| {
                s.overlay.orb_x = Some(x);
                s.overlay.orb_y = Some(y);
            });
        }
    }
    touch_active();
    with_shared(shared, |s| {
        s.overlay.orb_visible = true;
        s.overlay.orb_state = state.to_string();
        s.overlay.orb_pinned = pinned;
    });
    Ok(())
}

fn orb_hide_inner(shared: &Shared) -> Result<(), String> {
    if client().connected.load(Ordering::SeqCst) {
        let _ = request("orb", json!({"action": "hide"}), Duration::from_millis(900));
    }
    with_shared(shared, |s| {
        s.overlay.orb_visible = false;
        s.overlay.orb_bubble_open = false;
        s.overlay.orb_state = "idle".into();
    });
    *last_active().lock().unwrap_or_else(|p| p.into_inner()) = None;
    Ok(())
}

/// Glide the AI orb to a target without moving the real pointer (used by the
/// overlay pointer tool when `move_cursor` is false).
/// v0.13: show/update the animated orb caption bubble (live user transcript,
/// final user transcript, or assistant speech text). `ttl_ms` = None means
/// sticky until `orb_caption_hide`; otherwise the overlay auto-hides it.
pub fn orb_caption(
    shared: &Shared,
    role: &str,
    text: &str,
    ttl_ms: Option<u64>,
) -> Result<(), String> {
    if text.trim().is_empty() || !orb_overlay_enabled(shared) {
        return Ok(());
    }
    ensure_started(shared)?;
    let mut params = json!({
        "action": "caption",
        "role": role,
        "text": text,
    });
    if let Some(ttl) = ttl_ms {
        params["ttl_ms"] = json!(ttl);
    }
    request("orb", params, Duration::from_millis(900))?;
    Ok(())
}

/// v0.13: hide the orb caption after `delay_ms` (e.g. 4 s after TTS ends).
pub fn orb_caption_hide(shared: &Shared, delay_ms: u64) {
    if !orb_overlay_enabled(shared) {
        return;
    }
    let _ = request(
        "orb",
        json!({"action": "caption_hide", "delay_ms": delay_ms}),
        Duration::from_millis(800),
    );
}

pub fn orb_glide(shared: &Shared, x: f32, y: f32, label: &str) -> Result<(), String> {
    ensure_started(shared)?;
    let (pinned, auto_hide_ms) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.overlay.orb_pinned || s.config.ui.orb_pin,
            s.config.ui.orb_auto_hide_ms,
        )
    };
    let visible = shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .overlay
        .orb_visible;
    if !visible {
        let _ = request(
            "orb",
            json!({"action": "show", "state": "acting", "pinned": pinned, "auto_hide_ms": auto_hide_ms}),
            Duration::from_millis(1200),
        )?;
    }
    request(
        "orb",
        json!({"action": "act", "x": x, "y": y, "label": label, "pinned": pinned, "auto_hide_ms": auto_hide_ms}),
        Duration::from_millis(1200),
    )?;
    mark_acting(3200);
    touch_active();
    with_shared(shared, |s| {
        s.overlay.orb_visible = true;
        s.overlay.orb_state = "acting".into();
        s.overlay.orb_x = Some(x);
        s.overlay.orb_y = Some(y);
    });
    Ok(())
}

/// `xyrion orb act x y [label]`: move the real pointer & glide the AI orb.
pub fn orb_act(shared: &Shared, x: f32, y: f32, label: &str) -> Result<(), String> {
    let _ = crate::cursor::move_to(x, y);
    ensure_started(shared)?;
    let (pinned, auto_hide_ms) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.overlay.orb_pinned || s.config.ui.orb_pin,
            s.config.ui.orb_auto_hide_ms,
        )
    };
    let visible = shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .overlay
        .orb_visible;
    if !visible {
        let _ = request(
            "orb",
            json!({"action": "show", "state": "acting", "pinned": pinned, "auto_hide_ms": auto_hide_ms}),
            Duration::from_millis(1200),
        )?;
    }
    request(
        "orb",
        json!({"action": "act", "x": x, "y": y, "label": label, "pinned": pinned, "auto_hide_ms": auto_hide_ms}),
        Duration::from_millis(1200),
    )?;
    mark_acting(3200);
    touch_active();
    with_shared(shared, |s| {
        s.overlay.orb_visible = true;
        s.overlay.orb_state = "acting".into();
        s.overlay.orb_x = Some(x);
        s.overlay.orb_y = Some(y);
    });
    Ok(())
}

fn persist_orb_pos(shared: &Shared, x: f32, y: f32) {
    let persist = shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .config
        .overlay
        .orb_persist_position;
    if !persist {
        return;
    }
    let dir = data_dir().join("overlay");
    let _ = std::fs::create_dir_all(&dir);
    let body = json!({"x": x, "y": y});
    let _ = std::fs::write(dir.join("orb.json"), body.to_string());
}

/// Load persisted orb position (if any) for the initial `show`.
fn saved_orb_pos() -> Option<(f32, f32)> {
    let text = std::fs::read_to_string(data_dir().join("overlay/orb.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some((v.get("x")?.as_f64()? as f32, v.get("y")?.as_f64()? as f32))
}

/// Toggle pin; persists `[ui] orb_pin`.
fn set_pin(shared: &Shared, pin: bool) -> Result<(), String> {
    let cfg = {
        let mut s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.ui.orb_pin = pin;
        s.overlay.orb_pinned = pin;
        s.config.clone()
    };
    let _ = cfg.save(&AppPaths::discover());
    if client().connected.load(Ordering::SeqCst) {
        let _ = request(
            "orb",
            json!({"action": "pin", "pinned": pin, "auto_hide_ms": cfg.ui.orb_auto_hide_ms}),
            Duration::from_millis(900),
        );
    }
    if pin {
        touch_active();
    } else {
        touch_active();
    }
    Ok(())
}

/// Called once per UI frame: keep the overlay/orb in sync with the app state.
/// Called once per UI frame: keep the overlay/orb in sync with app state.
/// v0.18: the orb overlay is always active alongside the dashboard (compact
/// mode removed); returns `true` when the overlay is unavailable.
pub fn sync_orb(shared: &Shared) -> bool {
    let (overlay_enabled, orb_enabled, auto_hide, pinned, orb_visible, state, dictating) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.config.overlay.enabled,
            s.config.overlay.orb_enabled,
            s.config.ui.orb_auto_hide_ms,
            s.config.ui.orb_pin,
            s.overlay.orb_visible,
            s.state,
            s.dictating,
        )
    };
    if !overlay_enabled || !orb_enabled {
        if orb_visible {
            let _ = orb_hide_inner(shared);
        }
        return false;
    }
    // Ensure process; rate-limit failed/startup attempts so the UI doesn't stall.
    if !client().connected.load(Ordering::SeqCst) {
        let now = Instant::now();
        let due = {
            let mut g = last_ensure().lock().unwrap_or_else(|p| p.into_inner());
            match *g {
                Some(t) if now.duration_since(t) < Duration::from_millis(2500) => false,
                _ => {
                    *g = Some(now);
                    true
                }
            }
        };
        if due {
            let ok = ensure_started(shared).is_ok();
            if !ok {
                if orb_visible {
                    let _ = orb_hide_inner(shared);
                }
                return true;
            }
        } else if !client().connected.load(Ordering::SeqCst) {
            return true;
        }
    }
    if overlay_enabled {
        if let Err(e) = ensure_started(shared) {
            let _ = e;
            if orb_visible {
                let _ = orb_hide_inner(shared);
            }
            return true;
        }
    }
    let real_active = is_active_state(state) || dictating;
    // Keep the "acting" choreography (glide/tether/arrival) alive for its hold
    // window instead of snapping the orb back to idle on the next frame.
    let acting = !real_active && is_acting();
    let mapped = if dictating && state == AssistantState::Idle {
        // v0.25: dictation owns the listening orb state + "Mendikte…" label.
        "listening"
    } else if acting {
        "acting"
    } else {
        map_state(state)
    };
    let active = real_active || acting;
    if active {
        touch_active();
        if !orb_visible {
            let _ = orb_show_inner(shared, mapped);
        } else {
            let cur = shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .overlay
                .orb_state
                .clone();
            if cur != mapped {
                let _ = set_orb_state(shared, mapped);
            }
        }
    } else if orb_visible {
        let cur = shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .overlay
            .orb_state
            .clone();
        if cur != mapped {
            let _ = set_orb_state(shared, mapped);
        }
        if !pinned && auto_hide > 0 {
            let elapsed = last_active()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .map(|t| t.elapsed())
                .unwrap_or(Duration::ZERO);
            if elapsed >= Duration::from_millis(auto_hide) {
                let _ = orb_hide_inner(shared);
            }
        }
    } else {
        // Hidden and idle: keep the reported state accurate (e.g. after Stop
        // interrupts a turn) without talking to the overlay.
        let cur = shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .overlay
            .orb_state
            .clone();
        if cur != mapped {
            with_shared(shared, |s| s.overlay.orb_state = mapped.to_string());
        }
    }
    false
}

/// Prewarm the overlay process in the background when overlay+orb are enabled.
pub fn prewarm(shared: &Shared) {
    let (enabled, orb_enabled, prewarm) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.config.overlay.enabled,
            s.config.overlay.orb_enabled,
            s.config.overlay.prewarm,
        )
    };
    if !enabled || !orb_enabled || !prewarm {
        return;
    }
    let sh = shared.clone();
    let _ = std::thread::Builder::new()
        .name("xyrion-overlay-prewarm".into())
        .spawn(move || {
            match ensure_started(&sh) {
                Ok(()) => {
                    // Restore saved orb position silently (orb stays hidden).
                    if let Some((x, y)) = saved_orb_pos() {
                        let _ = write_json(
                            &json!({"v": 1, "op": "orb", "action": "pos", "x": x, "y": y}),
                        );
                        with_shared(&sh, |s| {
                            s.overlay.orb_x = Some(x);
                            s.overlay.orb_y = Some(y);
                        });
                    }
                }
                Err(e) => {
                    log_line(&format!("prewarm gagal: {e}"));
                }
            }
        });
}

/// Drain asynchronous overlay events (called by the UI loop).
pub fn drain_events() -> Vec<Value> {
    let mut q = events().lock().unwrap_or_else(|p| p.into_inner());
    q.drain(..).collect()
}

/// Update orb position after a drag (persist).
pub fn record_orb_moved(shared: &Shared, x: f32, y: f32) {
    with_shared(shared, |s| {
        s.overlay.orb_x = Some(x);
        s.overlay.orb_y = Some(y);
    });
    persist_orb_pos(shared, x, y);
}

// ── CLI wiring (IPC thread) ─────────────────────────────────────────────────

/// `xyrion overlay <arg>` over IPC.
pub fn cli(arg: &str, shared: &Shared, _tx: &BackendTx) -> Result<String, String> {
    store_shared(shared);
    let arg = arg.trim();
    let mut parts = arg.split_whitespace();
    let cmd = parts.next().unwrap_or("ping");
    match cmd {
        "ping" => {
            ensure_started(shared)?;
            let v = request("ping", json!({}), Duration::from_millis(1500))?;
            Ok(format!("overlay: ok ({})", v.get("version").and_then(|x| x.as_str()).unwrap_or("v1")))
        }
        "status" => {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            let body = json!({
                "running": s.overlay.running,
                "available": s.overlay.available,
                "active": s.overlay.active,
                "mode": s.overlay.mode,
                "title": s.overlay.title,
                "scene_id": s.overlay.scene_id,
                "orb_visible": s.overlay.orb_visible,
                "orb_pinned": s.overlay.orb_pinned,
                "orb_state": s.overlay.orb_state,
                "orb_x": s.overlay.orb_x,
                "orb_y": s.overlay.orb_y,
                "last_error": s.overlay.last_error,
                "enabled": s.config.overlay.enabled,
                "qml_dir": qml_dir(&s.config.overlay).map(|p| p.display().to_string()),
            });
            Ok(serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string()))
        }
        "clear" => {
            clear_scene(shared)?;
            Ok("overlay: dibersihkan".into())
        }
        "suspend" => {
            let ms: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(500);
            suspend(ms);
            Ok(format!("overlay: suspend {ms} ms"))
        }
        "image" | "gallery" => {
            let paths: Vec<String> = parts.map(|s| s.to_string()).collect();
            if paths.is_empty() {
                return Err("usage: xyrion overlay image <path>…".into());
            }
            let cfg = {
                let s = shared.lock().unwrap_or_else(|p| p.into_inner());
                (s.config.workspace.root.clone(), s.config.overlay.allow_remote_images)
            };
            let mut resolved = Vec::new();
            for p in &paths {
                resolved.push(resolve_image_src(p, &cfg.0, cfg.1)?);
            }
            let title = Path::new(&resolved[0])
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            show_images(shared, &resolved, &title, "", 0, None, &[])?;
            Ok(format!("overlay: {} gambar ditampilkan", resolved.len()))
        }
        "document" | "doc" => {
            let rest = arg
                .strip_prefix("document")
                .or_else(|| arg.strip_prefix("doc"))
                .unwrap_or("")
                .trim();
            if rest.is_empty() {
                return Err("usage: xyrion overlay document <path> [judul]".into());
            }
            let raw_path = rest.split_whitespace().next().unwrap_or("");
            let title = rest[raw_path.len()..].trim();
            let (documents, resolved) = {
                let s = shared.lock().unwrap_or_else(|p| p.into_inner());
                let documents = s.config.documents.clone();
                let workspace = s.config.workspace.root.clone();
                let resolved = resolve_local_path(raw_path, &workspace)?;
                (documents, resolved)
            };
            let path = Path::new(&resolved);
            if !crate::media::document::is_document_path(path) {
                return Err(format!(
                    "bukan dokumen yang didukung overlay: {raw_path} (PDF/Office/Markdown/teks/CSV/JSON/HTML)"
                ));
            }
            crate::media::document::show_path_overlay(shared, &documents, path, title)?;
            Ok(format!("overlay: dokumen ditampilkan ({})", path.display()))
        }
        "show" => {
            let rest = arg.strip_prefix("show").unwrap_or("").trim();
            if rest.is_empty() {
                return Err("usage: xyrion overlay show '<json scene>'".into());
            }
            let scene: Value = serde_json::from_str(rest).map_err(|e| format!("JSON scene tidak valid: {e}"))?;
            show_scene(shared, scene)?;
            Ok("overlay: scene ditampilkan".into())
        }
        other => Err(format!("overlay: perintah tidak dikenal '{other}' (ping|status|clear|suspend|image|gallery|document|show)")),
    }
}

/// `xyrion orb <arg>` over IPC.
pub fn orb_cli(arg: &str, shared: &Shared, _tx: &BackendTx) -> Result<String, String> {
    store_shared(shared);
    let arg = arg.trim();
    let mut parts = arg.split_whitespace();
    let cmd = parts.next().unwrap_or("status");
    if !orb_overlay_enabled(shared) && cmd != "status" {
        return Err("orb overlay nonaktif ([overlay] enabled/orb_enabled=false)".into());
    }
    match cmd {
        "status" => {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            let body = json!({
                "visible": s.overlay.orb_visible,
                "pinned": s.overlay.orb_pinned || s.config.ui.orb_pin,
                "state": s.overlay.orb_state,
                "x": s.overlay.orb_x,
                "y": s.overlay.orb_y,
                "bubble_open": s.overlay.orb_bubble_open,
                "window_mode": "dashboard",
                "auto_hide_ms": s.config.ui.orb_auto_hide_ms,
            });
            Ok(serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string()))
        }
        "show" => {
            let state = map_state(current_state(shared));
            orb_show_inner(shared, state)?;
            Ok("orb: tampil".into())
        }
        "hide" => {
            orb_hide_inner(shared)?;
            Ok("orb: disembunyikan".into())
        }
        "toggle" => {
            let vis = shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .overlay
                .orb_visible;
            if vis {
                orb_hide_inner(shared)?;
                Ok("orb: disembunyikan".into())
            } else {
                let state = map_state(current_state(shared));
                orb_show_inner(shared, state)?;
                Ok("orb: tampil".into())
            }
        }
        "pin" => {
            set_pin(shared, true)?;
            Ok("orb: di-pin (tidak auto-hide)".into())
        }
        "unpin" => {
            set_pin(shared, false)?;
            Ok("orb: unpin".into())
        }
        "reset" => {
            let _ = std::fs::remove_file(data_dir().join("overlay/orb.json"));
            with_shared(shared, |s| {
                s.overlay.orb_x = None;
                s.overlay.orb_y = None;
            });
            let _ = write_json(&json!({"v": 1, "op": "orb", "action": "reset_pos"}));
            Ok("orb: posisi direset".into())
        }
        "act" => {
            let x: f32 = parts.next().and_then(|s| s.parse().ok()).ok_or("usage: xyrion orb act <x> <y> [label]")?;
            let y: f32 = parts.next().and_then(|s| s.parse().ok()).ok_or("usage: xyrion orb act <x> <y> [label]")?;
            let label = parts.collect::<Vec<_>>().join(" ");
            orb_act(shared, x, y, &label)?;
            Ok(format!("orb: act ({x:.0},{y:.0})"))
        }
        "bubble" => {
            let state = map_state(current_state(shared));
            orb_show_inner(shared, state)?;
            request("orb", json!({"action": "bubble"}), Duration::from_millis(1200))?;
            with_shared(shared, |s| s.overlay.orb_bubble_open = true);
            Ok("orb: bubble terbuka".into())
        }
        "bubble-close" | "bubble_close" => {
            let _ = request("orb", json!({"action": "bubble_close"}), Duration::from_millis(800));
            with_shared(shared, |s| s.overlay.orb_bubble_open = false);
            Ok("orb: bubble ditutup".into())
        }
        "state" => {
            let st = parts.next().unwrap_or("idle");
            ensure_started(shared)?;
            set_orb_state(shared, st)?;
            Ok(format!("orb: state {st}"))
        }
        "caption" => {
            let role = parts.next().unwrap_or("interim");
            let text = parts.collect::<Vec<_>>().join(" ");
            if text.trim().is_empty() {
                return Err("usage: xyrion orb caption <interim|user|assistant> <text>".into());
            }
            orb_caption(shared, role, &text, None)?;
            Ok("orb: caption diperbarui".into())
        }
        other => Err(format!("orb: perintah tidak dikenal '{other}' (show|hide|toggle|pin|unpin|reset|act|bubble|state|status|caption)")),
    }
}

/// v0.25 dictation: show the orb in the "listening" (active) state with a
/// "Mendikte..." label and (when non-empty) the live typed preview as a sticky
/// caption. Best-effort: overlay/QML errors are ignored.
pub fn dictation_indicator(shared: &Shared, active: bool, preview: &str) {
    if active {
        let (pinned, auto_hide_ms, size) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.overlay.orb_pinned || s.config.ui.orb_pin,
                s.config.ui.orb_auto_hide_ms,
                s.config.ui.orb_size,
            )
        };
        if orb_overlay_enabled(shared) {
            if ensure_started(shared).is_ok() {
                let action = {
                    let s = shared.lock().unwrap_or_else(|p| p.into_inner());
                    if s.overlay.orb_visible {
                        "state"
                    } else {
                        "show"
                    }
                };
                let _ = request(
                    "orb",
                    json!({
                        "action": action,
                        "state": "listening",
                        "say": "Mendikte…",
                        "pinned": pinned,
                        "auto_hide_ms": auto_hide_ms,
                        "size": size,
                    }),
                    Duration::from_millis(1200),
                );
                with_shared(shared, |s| {
                    s.overlay.orb_visible = true;
                    s.overlay.orb_state = "listening".into();
                });
                let caption_text = if preview.trim().is_empty() {
                    "Mendikte…"
                } else {
                    preview.trim()
                };
                let _ = orb_caption(shared, "interim", caption_text, None);
            }
        }
        with_shared(shared, |s| {
            s.dictating = true;
            s.dictation_preview = preview.to_string();
            s.status = "Mendikte...".into();
        });
    } else {
        with_shared(shared, |s| {
            s.dictating = false;
            s.dictation_preview.clear();
            if s.status == "Mendikte..." {
                s.status = "Siap".into();
            }
        });
        if orb_overlay_enabled(shared) {
            orb_caption_hide(shared, 0);
            let _ = set_orb_state(shared, "idle");
        }
    }
}

/// v0.25 dictation: flash an error/notice on the orb caption and stop the
/// active indicator. Best-effort.
pub fn dictation_notice(shared: &Shared, text: &str, error: bool) {
    dictation_indicator(shared, false, "");
    if orb_overlay_enabled(shared) && ensure_started(shared).is_ok() {
        let role = if error { "interim" } else { "user" };
        let _ = orb_caption(shared, role, text, Some(5000));
    }
    crate::state::with_shared(shared, |s| {
        s.toast(text.to_string(), error);
    });
}

/// Hide the orb (used by wake rejection to make false triggers disappear fast,
/// independent of the 6 s auto-hide timer).
pub fn hide_orb(shared: &Shared) {
    let _ = orb_hide_inner(shared);
}

/// Show a short passive toast on the overlay (used for "Bukan panggilan —
/// diabaikan"). No-op when the overlay is disabled, the app is in compact/full
/// mode, another interactive scene is open, or the overlay isn't connected.
pub fn toast(shared: &Shared, text: &str, ttl_ms: u64) -> Result<(), String> {
    let (orb_mode, enabled, running, active) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        (
            true,
            s.config.overlay.enabled && s.config.overlay.orb_enabled,
            s.overlay.running,
            s.overlay.active,
        )
    };
    if !orb_mode || !enabled || !running || active {
        return Err("overlay tidak siap atau sedang menampilkan scene lain".into());
    }
    let ttl = ttl_ms.clamp(300, 10_000);
    let scene = serde_json::json!({
        "mode": "passive",
        "dim": 0.0,
        "clear_on_new_turn": false,
        "watchdog_ms": ttl + 500,
        "layers": [{
            "type": "toast",
            "text": text,
            "position": "bottom-right",
            "ttl_ms": ttl,
        }],
    });
    show_scene(shared, scene)
}

/// Hide everything (`xyrion stop`): clear placeholder; the IPC handler also
/// hides the orb below.
pub fn clear_and_hide(shared: &Shared) {
    let _ = clear_scene(shared);
    let _ = orb_hide_inner(shared);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (2026-12-24 freeze): `t_global` used to take the
    /// shared-state lock unconditionally, so calling it from inside a
    /// `with_shared` closure self-deadlocked the backend thread (and froze
    /// the whole app behind the lock it held). It must answer via the cached
    /// language instead — and complete promptly.
    #[test]
    fn t_global_inside_with_shared_closure_does_not_deadlock() {
        let mut cfg = crate::config::Config::default();
        cfg.ui.language = "id".into();
        let shared = crate::state::new_shared(cfg);
        store_shared(&shared);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_shared = shared.clone();
        std::thread::spawn(move || {
            // Prime the language cache outside any lock first.
            let _ = t_global("toast_live_fallback");
            let inside =
                crate::state::with_shared(&worker_shared, |_s| t_global("toast_live_fallback"));
            let _ = tx.send(inside);
        });
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("t_global inside with_shared must not deadlock");
        assert!(
            got.contains("Live") || got.contains("fallback") || !got.is_empty(),
            "unexpected translation: {got}"
        );
    }

    #[test]
    fn write_if_changed_reports_content_changes_only() {
        let root = std::env::temp_dir().join(format!(
            "xyrion-overlay-write-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let p = root.join("nested/file.qml");
        assert!(write_if_changed(&p, b"one").expect("write"));
        assert!(!write_if_changed(&p, b"one").expect("same"));
        assert!(write_if_changed(&p, b"two").expect("update"));
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overlay_fingerprint_is_stable_and_hex() {
        let a = overlay_fingerprint();
        let b = overlay_fingerprint();
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn embedded_overlay_ships_document_zoom_qml_and_shader() {
        assert_eq!(
            EMBEDDED_QML
                .iter()
                .filter(|(p, _)| p.ends_with(".qml"))
                .count(),
            17,
            "all 17 overlay QML files must be embedded"
        );
        let shell = EMBEDDED_QML
            .iter()
            .find(|(p, _)| *p == "shell.qml")
            .map(|(_, c)| *c)
            .expect("shell.qml embedded");
        assert!(shell.contains("hasDoc"));
        let gallery = EMBEDDED_QML
            .iter()
            .find(|(p, _)| *p == "components/GalleryViewer.qml")
            .map(|(_, c)| *c)
            .expect("GalleryViewer.qml embedded");
        assert!(gallery.contains("applyZoom") && gallery.contains("docViewport"));
        assert!(EMBEDDED_QML_BYTES
            .iter()
            .any(|(p, b)| *p == "components/orb.frag.qsb" && b.len() > 1000));
    }

    #[test]
    fn single_image_scene_is_interactive() {
        let scene = image_scene(&["/tmp/a.png".into()], "Judul", "cap", 0, None, &[]);
        assert_eq!(scene["mode"], "interactive");
        assert_eq!(scene["layers"][0]["type"], "image");
        assert_eq!(scene["layers"][0]["src"], "/tmp/a.png");
    }

    #[test]
    fn gallery_scene_items_and_index() {
        let paths = vec!["/tmp/a.png".to_string(), "/tmp/b.png".to_string()];
        let scene = image_scene(
            &paths,
            "G",
            "",
            5,
            Some(1200),
            &[json!({"id":"next","label":"Lanjut"})],
        );
        assert_eq!(scene["layers"][0]["type"], "gallery");
        assert_eq!(scene["layers"][0]["index"], 1);
        assert_eq!(scene["layers"][0]["interval_ms"], 1200);
        assert_eq!(scene["actions"][0]["label"], "Lanjut");
    }

    #[test]
    fn state_mapping_covers_all() {
        assert_eq!(map_state(AssistantState::Listening), "listening");
        assert_eq!(map_state(AssistantState::Thinking), "thinking");
        assert_eq!(map_state(AssistantState::Executing), "executing");
        assert_eq!(map_state(AssistantState::Speaking), "speaking");
        assert_eq!(map_state(AssistantState::AwaitingInput), "awaiting");
        assert_eq!(map_state(AssistantState::Error), "error");
        assert_eq!(map_state(AssistantState::Idle), "idle");
        assert!(is_active_state(AssistantState::Listening));
        assert!(!is_active_state(AssistantState::Booting));
    }

    #[test]
    fn resolve_local_path_rejects_missing() {
        assert!(resolve_local_path("/tmp/xyrion-tidak-ada-xyz.png", "").is_err());
    }
}
