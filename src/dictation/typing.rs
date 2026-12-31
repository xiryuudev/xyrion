//! Typing injector for v0.25 Mode Dikte.
//!
//! `ydotool type` sends QWERTY keycodes which produce wrong characters under a
//! non-QWERTY active layout (e.g. niri + us/dvorak). Instead we resolve every
//! character to `(evdev keycode, shift, alt_gr)` with libxkbcommon using the
//! actual active xkb layout, and emit raw key events through `ydotool key`.
//!
//! Characters the active layout cannot produce (emoji, non-Latin scripts, ...)
//! are pasted through the Wayland clipboard + Ctrl+V, only for the contiguous
//! unsupported run. Failures of `ydotool` itself are never masked by a
//! clipboard fallback: they are returned to the caller so dictation can stop.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Linux evdev keycodes used for modifiers and special keys.
const KEY_BACKSPACE: u16 = 14;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_V: u16 = 47;
const KEY_RIGHTALT: u16 = 100;

/// One character -> key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    /// Linux evdev keycode (e.g. 44 for `h` on us/dvorak).
    pub keycode: u16,
    /// Whether Shift (keycode 42) must be held around the key.
    pub shift: bool,
    /// Whether AltGr / ISO_Level3_Shift (keycode 100) must be held.
    pub alt_gr: bool,
}

// ---------------------------------------------------------------------------
// Minimal libxkbcommon FFI bindings loaded at runtime with libloading.
// ---------------------------------------------------------------------------

#[repr(C)]
struct XkbNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

type FnContextNew = unsafe extern "C" fn(c_int) -> *mut c_void;
type FnContextUnref = unsafe extern "C" fn(*mut c_void);
type FnKeymapNewFromNames =
    unsafe extern "C" fn(*mut c_void, *const XkbNames, c_uint) -> *mut c_void;
type FnKeymapUnref = unsafe extern "C" fn(*mut c_void);
type FnKeymapModGetIndex = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_uint;
type FnStateNew = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnStateUnref = unsafe extern "C" fn(*mut c_void);
type FnStateUpdateMask =
    unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_uint, c_uint, c_uint, c_uint);
type FnStateKeyGetOneSym = unsafe extern "C" fn(*mut c_void, c_uint) -> c_uint;
type FnKeysymToUtf32 = unsafe extern "C" fn(c_uint) -> c_uint;

struct XkbApi {
    context_new: FnContextNew,
    context_unref: FnContextUnref,
    keymap_new_from_names: FnKeymapNewFromNames,
    keymap_unref: FnKeymapUnref,
    keymap_mod_get_index: FnKeymapModGetIndex,
    state_new: FnStateNew,
    state_unref: FnStateUnref,
    state_update_mask: FnStateUpdateMask,
    state_key_get_one_sym: FnStateKeyGetOneSym,
    keysym_to_utf32: FnKeysymToUtf32,
}

impl XkbApi {
    unsafe fn load(lib: &libloading::Library) -> Result<Self, String> {
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let s: libloading::Symbol<'_, $ty> = lib
                    .get(concat!($name, "\0").as_bytes())
                    .map_err(|e| format!("libxkbcommon: missing symbol {}: {e}", $name))?;
                *s
            }};
        }
        Ok(Self {
            context_new: sym!("xkb_context_new", FnContextNew),
            context_unref: sym!("xkb_context_unref", FnContextUnref),
            keymap_new_from_names: sym!("xkb_keymap_new_from_names", FnKeymapNewFromNames),
            keymap_unref: sym!("xkb_keymap_unref", FnKeymapUnref),
            keymap_mod_get_index: sym!("xkb_keymap_mod_get_index", FnKeymapModGetIndex),
            state_new: sym!("xkb_state_new", FnStateNew),
            state_unref: sym!("xkb_state_unref", FnStateUnref),
            state_update_mask: sym!("xkb_state_update_mask", FnStateUpdateMask),
            state_key_get_one_sym: sym!("xkb_state_key_get_one_sym", FnStateKeyGetOneSym),
            keysym_to_utf32: sym!("xkb_keysym_to_utf32", FnKeysymToUtf32),
        })
    }
}

fn open_xkbcommon() -> Result<libloading::Library, String> {
    let mut last_err = String::new();
    for name in ["libxkbcommon.so.0", "libxkbcommon.so"] {
        // SAFETY: loading a system library; no initializer side effects beyond the
        // library's own constructors.
        match unsafe { libloading::Library::new(name) } {
            Ok(lib) => return Ok(lib),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!(
        "libxkbcommon tidak bisa dimuat ({last_err}); install paket libxkbcommon"
    ))
}

/// Maps characters to evdev keycodes for the active xkb layout.
pub struct Keymap {
    ctx: *mut c_void,
    keymap: *mut c_void,
    state: *mut c_void,
    table: HashMap<char, KeyStroke>,
    /// Loaded last so it is unloaded after `Drop` unrefs the xkb objects.
    _lib: libloading::Library,
    api: XkbApi,
}

// SAFETY: xkb_context / xkb_keymap / xkb_state are plain heap-allocated data
// structures with no thread-local state and no concurrent access: `Keymap` is
// owned by a single `TypingWriter` and only ever used from one thread at a
// time. Raw pointers just make the type non-Send by default.
unsafe impl Send for Keymap {}

impl Drop for Keymap {
    fn drop(&mut self) {
        unsafe {
            if !self.state.is_null() {
                (self.api.state_unref)(self.state);
            }
            if !self.keymap.is_null() {
                (self.api.keymap_unref)(self.keymap);
            }
            if !self.ctx.is_null() {
                (self.api.context_unref)(self.ctx);
            }
        }
    }
}

impl Keymap {
    /// Load the xkb keymap for `layout` / `variant` (e.g. `"us"`, `"dvorak"`).
    ///
    /// AltGr is enabled as level 3 (`lv3:ralt_switch`) so layouts that put
    /// symbols on the third level can be typed as well.
    pub fn load(layout: &str, variant: &str) -> Result<Self, String> {
        if layout.is_empty() {
            return Err("xkb layout kosong".into());
        }
        let lib = open_xkbcommon()?;
        // SAFETY: symbols were just resolved from the loaded library and are
        // only called while `lib` stays alive (stored in `Self`).
        let api = unsafe { XkbApi::load(&lib)? };

        let c_layout = CString::new(layout).map_err(|_| "layout mengandung NUL".to_string())?;
        let c_variant = if variant.is_empty() {
            None
        } else {
            Some(CString::new(variant).map_err(|_| "variant mengandung NUL".to_string())?)
        };
        let c_model = CString::new("pc105").unwrap();
        let c_options = CString::new("lv3:ralt_switch").unwrap();

        let (ctx, keymap, state) = {
            // SAFETY: all pointers come from libxkbcommon and are checked null.
            unsafe {
                let ctx = (api.context_new)(0);
                if ctx.is_null() {
                    return Err("xkb_context_new gagal".into());
                }
                let names = XkbNames {
                    rules: std::ptr::null(),
                    model: c_model.as_ptr(),
                    layout: c_layout.as_ptr(),
                    variant: c_variant.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                    options: c_options.as_ptr(),
                };
                let keymap = (api.keymap_new_from_names)(ctx, &names, 0);
                if keymap.is_null() {
                    (api.context_unref)(ctx);
                    return Err(format!(
                        "keymap xkb tidak ditemukan untuk layout={layout:?} variant={variant:?}"
                    ));
                }
                let state = (api.state_new)(keymap);
                if state.is_null() {
                    (api.keymap_unref)(keymap);
                    (api.context_unref)(ctx);
                    return Err("xkb_state_new gagal".into());
                }
                (ctx, keymap, state)
            }
        };

        let mod5 =
            unsafe { (api.keymap_mod_get_index)(keymap, b"Mod5\0".as_ptr() as *const c_char) };
        let alt_gr_mask: c_uint = if mod5 == 0xFFFF_FFFF || mod5 == c_uint::MAX {
            0
        } else {
            1u32 << mod5
        };

        let mut table = HashMap::new();
        // Level order: prefer the unmodified key, then Shift, then AltGr, then
        // Shift+AltGr. First insert wins.
        for (shift, alt_gr) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut mask: c_uint = 0;
            if shift {
                mask |= 1; // Shift
            }
            if alt_gr {
                mask |= alt_gr_mask;
            }
            unsafe {
                (api.state_update_mask)(state, mask, 0, 0, 0, 0, 0);
            }
            // libxkbcommon's `xkb_state_key_get_one_sym` takes XKB keycodes,
            // which are evdev keycodes + 8. ydotool expects raw evdev codes.
            for xkb_keycode in 9u16..=255 {
                let cp = unsafe {
                    let sym = (api.state_key_get_one_sym)(state, xkb_keycode as c_uint);
                    (api.keysym_to_utf32)(sym)
                };
                if cp == 0 || cp < 32 || cp == 127 {
                    continue;
                }
                if let Some(ch) = char::from_u32(cp) {
                    if ch == ' ' || !ch.is_control() {
                        table.entry(ch).or_insert(KeyStroke {
                            keycode: xkb_keycode - 8,
                            shift,
                            alt_gr,
                        });
                    }
                }
            }
        }
        unsafe {
            (api.state_update_mask)(state, 0, 0, 0, 0, 0, 0);
        }

        Ok(Self {
            ctx,
            keymap,
            state,
            table,
            _lib: lib,
            api,
        })
    }

    /// Auto-detect layout/variant then load.
    pub fn detect() -> Result<Self, String> {
        let (layout, variant) = detect_layout();
        Self::load(&layout, &variant)
    }

    /// Look up the key event that produces `ch` on this layout.
    pub fn lookup(&self, ch: char) -> Option<KeyStroke> {
        self.table.get(&ch).copied()
    }
}

// ---------------------------------------------------------------------------
// Layout detection
// ---------------------------------------------------------------------------

/// Extract `(layout, variant)` from the first `xkb { ... }` block in KDL text.
///
/// Comments (`// ...`) are ignored. `layout` without a variant yields `""`.
/// Returns `None` when no xkb block with a layout string exists.
pub fn parse_niri_xkb(text: &str) -> Option<(String, String)> {
    let stripped: String = text
        .lines()
        .map(|l| match l.find("//") {
            Some(i) => &l[..i],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n");

    // Tokenize into identifiers, strings and punctuation.
    let bytes = stripped.as_bytes();
    let mut tokens: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
        } else if c == '{' || c == '}' || c == '=' {
            tokens.push(Tok::Punct(c));
            i += 1;
        } else if c == '"' {
            i += 1;
            let start = i;
            let mut s = String::new();
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    s.push(bytes[i + 1] as char);
                    i += 2;
                } else {
                    s.push(bytes[i] as char);
                    i += 1;
                }
            }
            let _ = start;
            if i < bytes.len() {
                i += 1; // closing quote
            }
            tokens.push(Tok::Str(s));
        } else {
            let start = i;
            while i < bytes.len() {
                let d = bytes[i] as char;
                if d.is_whitespace() || d == '{' || d == '}' || d == '"' || d == '=' {
                    break;
                }
                i += 1;
            }
            tokens.push(Tok::Ident(stripped[start..i].to_string()));
        }
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let is_xkb = matches!(&tokens[idx], Tok::Ident(s) if s == "xkb")
            && matches!(tokens.get(idx + 1), Some(Tok::Punct('{')));
        if !is_xkb {
            idx += 1;
            continue;
        }
        // Collect tokens of the xkb block.
        let mut depth = 0usize;
        let mut j = idx + 1;
        let mut block: Vec<&Tok> = Vec::new();
        while j < tokens.len() {
            match &tokens[j] {
                Tok::Punct('{') => {
                    depth += 1;
                    if depth == 1 {
                        j += 1;
                        continue;
                    }
                }
                Tok::Punct('}') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            if depth >= 1 {
                block.push(&tokens[j]);
            }
            j += 1;
        }

        let mut layout: Option<String> = None;
        let mut variant: String = String::new();
        let mut k = 0;
        while k + 1 < block.len() {
            if let Tok::Ident(key) = block[k] {
                if let Tok::Str(val) = block[k + 1] {
                    match key.as_str() {
                        "layout" if layout.is_none() => layout = Some(val.clone()),
                        "variant" if variant.is_empty() => variant = val.clone(),
                        _ => {}
                    }
                }
            }
            k += 1;
        }
        if let Some(layout) = layout {
            return Some((layout, variant));
        }
        idx = j + 1;
    }
    None
}

enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Parse `setxkbmap -query` output for layout/variant.
pub fn parse_setxkbmap(text: &str) -> Option<(String, String)> {
    let mut layout: Option<String> = None;
    let mut variant: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("layout:") {
            let v = first_segment(rest.trim());
            if !v.is_empty() {
                layout = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("variant:") {
            variant = Some(first_segment(rest.trim()));
        }
    }
    layout.map(|l| (l, variant.unwrap_or_default()))
}

fn first_segment(s: &str) -> String {
    s.split(',').next().unwrap_or("").trim().to_string()
}

fn niri_config_files() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let root = PathBuf::from(home).join(".config/niri");
    let mut out = Vec::new();
    collect_kdl(&root, 0, &mut out);
    out.sort();
    out
}

fn collect_kdl(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_kdl(&path, depth + 1, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("kdl") {
            out.push(path);
        }
    }
}

/// Detect layout/variant from env override, then niri config, then
/// `setxkbmap -query`, then fallback `("us", "")`.
pub fn detect_layout() -> (String, String) {
    if let Ok(layout) = std::env::var("XYRION_XKB_LAYOUT") {
        let layout = layout.trim().to_string();
        if !layout.is_empty() {
            let variant = std::env::var("XYRION_XKB_VARIANT")
                .unwrap_or_default()
                .trim()
                .to_string();
            return (first_segment(&layout), first_segment(&variant));
        }
    }

    for file in niri_config_files() {
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Some((layout, variant)) = parse_niri_xkb(&text) {
                let layout = first_segment(&layout);
                if !layout.is_empty() {
                    return (layout, first_segment(&variant));
                }
            }
        }
    }

    if let Ok(out) = Command::new("setxkbmap").arg("-query").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some((layout, variant)) = parse_setxkbmap(&text) {
                return (layout, variant);
            }
        }
    }

    ("us".to_string(), String::new())
}

// ---------------------------------------------------------------------------
// Key runners
// ---------------------------------------------------------------------------

/// Abstraction so tests don't spawn ydotool.
pub trait KeyRunner: Send {
    /// Emit one key press+release including modifiers.
    fn key(&mut self, stroke: KeyStroke) -> Result<(), String>;
    /// Emit Backspace (keycode 14).
    fn backspace(&mut self) -> Result<(), String>;
    /// Emit Enter (keycode 28).
    fn enter(&mut self) -> Result<(), String>;
    /// Put `text` on the clipboard and press Ctrl+V.
    fn paste_clipboard(&mut self, text: &str) -> Result<(), String>;
}

/// Production runner using the `ydotool` binary (`ydotool key ...`).
pub struct YdotoolRunner {
    socket: PathBuf,
    key_delay_ms: u32,
}

impl YdotoolRunner {
    /// Verify that `ydotool` exists and the `ydotoold` socket is present.
    pub fn new() -> Result<Self, String> {
        if !binary_available("ydotool") {
            return Err(
                "ydotool tidak ditemukan di PATH; install paket ydotool (mis. `sudo pacman -S ydotool`)"
                    .into(),
            );
        }
        let socket = ydotool_socket_path();
        if !socket.exists() {
            return Err(format!(
                "socket ydotoold tidak ditemukan di {}; jalankan `systemctl --user start ydotoold` atau `ydotoold &`",
                socket.display()
            ));
        }
        Ok(Self {
            socket,
            key_delay_ms: 1,
        })
    }

    fn run_key(&self, events: &[String]) -> Result<(), String> {
        let mut cmd = Command::new("ydotool");
        cmd.env("YDOTOOL_SOCKET", &self.socket);
        cmd.arg("key").arg("-d").arg(self.key_delay_ms.to_string());
        for ev in events {
            cmd.arg(ev);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("gagal menjalankan ydotool: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(format!(
                "ydotool key gagal ({}): {}{}",
                out.status,
                stderr.trim(),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    ""
                }
            ));
        }
        Ok(())
    }

    fn run_ctrl_v(&self) -> Result<(), String> {
        self.run_key(&[
            format!("{KEY_LEFTCTRL}:1"),
            format!("{KEY_V}:1"),
            format!("{KEY_V}:0"),
            format!("{KEY_LEFTCTRL}:0"),
        ])
    }
}

impl KeyRunner for YdotoolRunner {
    fn key(&mut self, stroke: KeyStroke) -> Result<(), String> {
        let kc = stroke.keycode;
        let mut events = Vec::with_capacity(6);
        if stroke.shift {
            events.push(format!("{KEY_LEFTSHIFT}:1"));
        }
        if stroke.alt_gr {
            events.push(format!("{KEY_RIGHTALT}:1"));
        }
        events.push(format!("{kc}:1"));
        events.push(format!("{kc}:0"));
        if stroke.alt_gr {
            events.push(format!("{KEY_RIGHTALT}:0"));
        }
        if stroke.shift {
            events.push(format!("{KEY_LEFTSHIFT}:0"));
        }
        self.run_key(&events)
    }

    fn backspace(&mut self) -> Result<(), String> {
        self.run_key(&[format!("{KEY_BACKSPACE}:1"), format!("{KEY_BACKSPACE}:0")])
    }

    fn enter(&mut self) -> Result<(), String> {
        self.run_key(&[format!("{KEY_ENTER}:1"), format!("{KEY_ENTER}:0")])
    }

    fn paste_clipboard(&mut self, text: &str) -> Result<(), String> {
        let mut child = Command::new("wl-copy")
            .arg("--type")
            .arg("text/plain;charset=utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("gagal menjalankan wl-copy (install wl-clipboard): {e}"))?;
        {
            use std::io::Write;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "wl-copy stdin tidak tersedia".to_string())?;
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("gagal menulis ke wl-copy: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wl-copy gagal: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "wl-copy gagal ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        // Give the compositor a moment to record the selection before pasting.
        std::thread::sleep(Duration::from_millis(80));
        self.run_ctrl_v()
    }
}

fn binary_available(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let p = dir.join(name);
        p.is_file()
    })
}

fn ydotool_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("YDOTOOL_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join(".ydotool_socket");
        }
    }
    // SAFETY: getuid is always safe.
    let uid = libc_getuid();
    PathBuf::from(format!("/run/user/{uid}/.ydotool_socket"))
}

// Avoid a libc dependency: read the uid from /proc/self/status.
fn libc_getuid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid) = rest.split_whitespace().next() {
                    if let Ok(uid) = uid.parse::<u32>() {
                        return uid;
                    }
                }
            }
        }
    }
    // Fallback: derive from the first /run/user/<uid> directory.
    if let Ok(entries) = std::fs::read_dir("/run/user") {
        for e in entries.flatten() {
            if let Some(s) = e.file_name().to_str() {
                if let Ok(uid) = s.parse::<u32>() {
                    return uid;
                }
            }
        }
    }
    1000
}

// ---------------------------------------------------------------------------
// High-level writer
// ---------------------------------------------------------------------------

/// High-level writer used by dictation.
pub struct TypingWriter<R: KeyRunner = YdotoolRunner> {
    runner: R,
    keymap: Keymap,
}

impl<R: KeyRunner> TypingWriter<R> {
    pub fn new(runner: R, keymap: Keymap) -> Self {
        Self { runner, keymap }
    }

    /// Apply a minimal diff to the focused app: press Backspace `backspaces`
    /// times, then type `insert` (`\n` -> Enter).
    pub fn apply(&mut self, backspaces: usize, insert: &str) -> Result<(), String> {
        for _ in 0..backspaces {
            self.runner.backspace()?;
        }
        self.insert(insert)
    }

    /// Type raw text with no backspaces.
    pub fn insert(&mut self, text: &str) -> Result<(), String> {
        let mut typed = String::new();
        let mut paste = String::new();

        let flush_typed =
            |runner: &mut R, buf: &mut String, keymap: &Keymap| -> Result<(), String> {
                if buf.is_empty() {
                    return Ok(());
                }
                let chars: Vec<char> = buf.chars().collect();
                buf.clear();
                for ch in chars {
                    let stroke = keymap.lookup(ch).ok_or_else(|| {
                        format!("karakter {ch:?} tidak didukung layout keyboard aktif")
                    })?;
                    runner.key(stroke)?;
                }
                Ok(())
            };
        let flush_paste = |runner: &mut R, buf: &mut String| -> Result<(), String> {
            if buf.is_empty() {
                return Ok(());
            }
            let text = std::mem::take(buf);
            runner.paste_clipboard(&text)
        };

        for ch in text.chars() {
            match ch {
                '\r' => {}
                '\n' => {
                    flush_typed(&mut self.runner, &mut typed, &self.keymap)?;
                    flush_paste(&mut self.runner, &mut paste)?;
                    self.runner.enter()?;
                }
                '\t' => {
                    // Treat tab as a literal space (safe in every app).
                    if !paste.is_empty() {
                        flush_paste(&mut self.runner, &mut paste)?;
                    }
                    typed.push(' ');
                }
                _ => {
                    if self.keymap.lookup(ch).is_some() {
                        if !paste.is_empty() {
                            flush_paste(&mut self.runner, &mut paste)?;
                        }
                        typed.push(ch);
                    } else {
                        if !typed.is_empty() {
                            flush_typed(&mut self.runner, &mut typed, &self.keymap)?;
                        }
                        paste.push(ch);
                    }
                }
            }
        }
        flush_typed(&mut self.runner, &mut typed, &self.keymap)?;
        flush_paste(&mut self.runner, &mut paste)?;
        Ok(())
    }
}

impl TypingWriter<YdotoolRunner> {
    /// Convenience: detect keymap + ydotool, error (with actionable msg) if unavailable.
    pub fn detect() -> Result<Self, String> {
        let (layout, variant) = detect_layout();
        let keymap = Keymap::load(&layout, &variant)
            .map_err(|e| format!("keymap keyboard ({layout}/{variant}) gagal dimuat: {e}"))?;
        let runner = YdotoolRunner::new().map_err(|e| format!("typing tidak tersedia: {e}"))?;
        Ok(Self::new(runner, keymap))
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Key(KeyStroke),
        Backspace,
        Enter,
        Paste(String),
    }

    struct FakeRunner {
        events: Vec<Event>,
        fail_key_at: Option<usize>,
        fail_paste: bool,
        key_calls: usize,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                fail_key_at: None,
                fail_paste: false,
                key_calls: 0,
            }
        }
    }

    impl KeyRunner for FakeRunner {
        fn key(&mut self, stroke: KeyStroke) -> Result<(), String> {
            if self.fail_key_at == Some(self.key_calls) {
                return Err("ydotool key gagal (simulasi)".into());
            }
            self.key_calls += 1;
            self.events.push(Event::Key(stroke));
            Ok(())
        }
        fn backspace(&mut self) -> Result<(), String> {
            self.events.push(Event::Backspace);
            Ok(())
        }
        fn enter(&mut self) -> Result<(), String> {
            self.events.push(Event::Enter);
            Ok(())
        }
        fn paste_clipboard(&mut self, text: &str) -> Result<(), String> {
            if self.fail_paste {
                return Err("wl-copy gagal (simulasi)".into());
            }
            self.events.push(Event::Paste(text.to_string()));
            Ok(())
        }
    }

    fn dvorak() -> Keymap {
        Keymap::load("us", "dvorak").expect("libxkbcommon with us/dvorak must load")
    }

    #[test]
    fn dvorak_keymap_verified_mapping() {
        let km = dvorak();
        // evdev keycodes: physical J=36 ('h' in Dvorak), A=30, P=25 ('l'),
        // S=31 ('o'), SPACE=57, LEFTBRACE=26 ('?' with Shift), '1'=2 ('!' with
        // Shift), X=45 ('q'). libxkbcommon returns XKB keycodes = evdev + 8.
        let cases = [
            ('h', 36, false),
            ('a', 30, false),
            ('l', 25, false),
            ('o', 31, false),
            (' ', 57, false),
            ('?', 26, true),
            ('!', 2, true),
            ('H', 36, true),
            ('q', 45, false),
        ];
        for (ch, kc, shift) in cases {
            let s = km.lookup(ch).unwrap_or_else(|| panic!("missing '{ch}'"));
            assert_eq!(s.keycode, kc, "keycode for {ch:?}");
            assert_eq!(s.shift, shift, "shift for {ch:?}");
        }
    }

    #[test]
    fn qwerty_keymap_verified_mapping() {
        let km = Keymap::load("us", "").expect("us/qwerty must load");
        let a = km.lookup('a').unwrap();
        assert_eq!((a.keycode, a.shift), (30, false));
        let q = km.lookup('q').unwrap();
        assert_eq!((q.keycode, q.shift), (16, false));
        let sp = km.lookup(' ').unwrap();
        assert_eq!((sp.keycode, sp.shift), (57, false));
        // Sanity: 'w' is evdev 17 on qwerty.
        let w = km.lookup('w').unwrap();
        assert_eq!((w.keycode, w.shift), (17, false));
    }

    #[test]
    fn unsupported_char_returns_none() {
        let km = dvorak();
        assert!(km.lookup('😀').is_none());
    }

    #[test]
    fn apply_backspaces_then_types() {
        let mut w = TypingWriter::new(FakeRunner::new(), dvorak());
        w.apply(2, "halo\n").unwrap();
        let events = w.runner.events;
        let km = dvorak();
        let expected = vec![
            Event::Backspace,
            Event::Backspace,
            Event::Key(km.lookup('h').unwrap()),
            Event::Key(km.lookup('a').unwrap()),
            Event::Key(km.lookup('l').unwrap()),
            Event::Key(km.lookup('o').unwrap()),
            Event::Enter,
        ];
        assert_eq!(events, expected);
    }

    #[test]
    fn unsupported_run_pasted_via_clipboard() {
        let mut w = TypingWriter::new(FakeRunner::new(), dvorak());
        w.insert("hi 😀 ok").unwrap();
        let events = w.runner.events;
        let km = dvorak();
        let mut expected = Vec::new();
        for ch in "hi ".chars() {
            expected.push(Event::Key(km.lookup(ch).unwrap()));
        }
        expected.push(Event::Paste("😀".to_string()));
        for ch in " ok".chars() {
            expected.push(Event::Key(km.lookup(ch).unwrap()));
        }
        assert_eq!(events, expected);
    }

    #[test]
    fn ydotool_error_propagates_without_clipboard_fallback() {
        let mut runner = FakeRunner::new();
        runner.fail_key_at = Some(1); // second key event fails
        let mut w = TypingWriter::new(runner, dvorak());
        let err = w.apply(0, "halo 😀").unwrap_err();
        assert!(err.contains("ydotool"), "err = {err}");
        // No Paste event must have been emitted for the unsupported emoji.
        assert!(!w.runner.events.iter().any(|e| matches!(e, Event::Paste(_))));
    }

    #[test]
    fn leading_unsupported_then_supported() {
        let mut w = TypingWriter::new(FakeRunner::new(), dvorak());
        w.insert("😀hi").unwrap();
        let events = w.runner.events;
        let km = dvorak();
        assert_eq!(
            events,
            vec![
                Event::Paste("😀".to_string()),
                Event::Key(km.lookup('h').unwrap()),
                Event::Key(km.lookup('i').unwrap()),
            ]
        );
    }

    #[test]
    fn newline_flushes_before_enter() {
        let mut w = TypingWriter::new(FakeRunner::new(), dvorak());
        w.insert("a😀\nb").unwrap();
        let events = w.runner.events;
        let km = dvorak();
        assert_eq!(
            events,
            vec![
                Event::Key(km.lookup('a').unwrap()),
                Event::Paste("😀".to_string()),
                Event::Enter,
                Event::Key(km.lookup('b').unwrap()),
            ]
        );
    }

    #[test]
    fn cr_ignored_and_tab_becomes_space() {
        let mut w = TypingWriter::new(FakeRunner::new(), dvorak());
        w.insert("a\r\tb").unwrap();
        let events = w.runner.events;
        let km = dvorak();
        assert_eq!(
            events,
            vec![
                Event::Key(km.lookup('a').unwrap()),
                Event::Key(km.lookup(' ').unwrap()),
                Event::Key(km.lookup('b').unwrap()),
            ]
        );
    }

    #[test]
    fn paste_error_propagates() {
        let mut runner = FakeRunner::new();
        runner.fail_paste = true;
        let mut w = TypingWriter::new(runner, dvorak());
        let err = w.insert("😀").unwrap_err();
        assert!(err.contains("wl-copy"), "err = {err}");
    }

    #[test]
    fn parse_niri_xkb_sample() {
        let sample = r#"
// comment layout "xx"
input {
    keyboard {
        xkb {
            //If you want to overwrite your keyboard layout,
            layout "us"
            variant "dvorak"
            options "compose:ralt,caps:backspace"
        }
    }
}
"#;
        assert_eq!(
            parse_niri_xkb(sample),
            Some(("us".to_string(), "dvorak".to_string()))
        );
    }

    #[test]
    fn parse_niri_xkb_missing_variant() {
        let sample = "input { keyboard { xkb { layout \"gb\" } } }";
        assert_eq!(
            parse_niri_xkb(sample),
            Some(("gb".to_string(), String::new()))
        );
    }

    #[test]
    fn parse_niri_xkb_no_block() {
        assert_eq!(parse_niri_xkb("input { keyboard { } }"), None);
        assert_eq!(parse_niri_xkb(""), None);
    }

    #[test]
    fn parse_setxkbmap_output() {
        let sample = "rules:      evdev\nmodel:      pc105\nlayout:     us\nvariant:    dvorak\noptions:    compose:ralt\n";
        assert_eq!(
            parse_setxkbmap(sample),
            Some(("us".to_string(), "dvorak".to_string()))
        );
        let no_variant = "model: pc105\nlayout: us\n";
        assert_eq!(
            parse_setxkbmap(no_variant),
            Some(("us".to_string(), String::new()))
        );
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn detect_layout_env_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("XYRION_XKB_LAYOUT", "us");
        std::env::set_var("XYRION_XKB_VARIANT", "dvorak");
        let (layout, variant) = detect_layout();
        std::env::remove_var("XYRION_XKB_LAYOUT");
        std::env::remove_var("XYRION_XKB_VARIANT");
        assert_eq!((layout.as_str(), variant.as_str()), ("us", "dvorak"));
    }
}
