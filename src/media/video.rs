//! Embedded video via libmpv's software render API (`MPV_RENDER_API_TYPE_SW`),
//! plus ffprobe metadata, ffmpeg/ffmpegthumbnailer poster extraction and an
//! external-player fallback for machines without libmpv.
//!
//! Design notes
//! ------------
//! * **No build-time link dependency.** `libmpv.so.2` / `libmpv.so` is opened
//!   with `libloading` at runtime (candidates can be overridden with
//!   `XYRION_LIBMPV_PATH`). CI images without libmpv still compile; the UI
//!   falls back to `fallback_player_command()` when `libmpv_available()` is
//!   false or `MpvPlayer::new` fails.
//! * **Software renderer.** `mpv_render_context_create` is called with
//!   `MPV_RENDER_PARAM_API_TYPE = "sw"`; each frame is rendered into a
//!   64-byte-aligned RGBA buffer with `MPV_RENDER_PARAM_SW_SIZE`,
//!   `SW_FORMAT = "rgba"`, `SW_STRIDE`, `SW_POINTER`. Everything (decoding,
//!   colour conversion, scaling, letterboxing) happens on the CPU, so the
//!   render target is capped at 1280x720 (`clamp_render_size`) and the OSD /
//!   auto subtitles are disabled. Expect a few ms per frame at 640x360 and
//!   tens of ms at 720p on a typical desktop CPU; see the ignored
//!   `bench_sw_renderer` test for measured numbers.
//! * **Threading / lifetime.** The player is meant to be created and driven
//!   from one thread (the egui UI thread): `new`, `render_frame`, property
//!   reads and commands all happen there. libmpv's update callback only sets
//!   an `AtomicBool` and requests an egui repaint (it never calls into mpv).
//!   `Send` is implemented so the UI may move an already-created player to
//!   another thread, but it must never be used concurrently (`&self` methods
//!   are not `Sync`).
//! * **Audio.** By default mpv uses the system's normal audio output, like
//!   the mpv command line. When `XYRION_MEDIA_SILENT` is set (tests, CI) the
//!   player instance gets `ao=null`; the user's default sink/source is never
//!   touched. Nothing is ever written to the user's mpv config: libmpv is
//!   started with `config=no`, `load-scripts=no` and an explicit `vo=libmpv`.
//! * **Start state.** `new` loads the file with `pause=yes` (t=0), waits for
//!   the first decoded frame (or a load error, up to `FIRST_FRAME_TIMEOUT`)
//!   and returns `Err` when libmpv is missing, the file cannot be decoded or
//!   it has no video track. The UI then calls `render_frame(w, h, true)` to
//!   display the first frame.
//! * **End of file.** `keep-open=yes` keeps the last frame visible. At EOF
//!   `paused()` reports `true` (even if mpv's `pause` flag is still 0) and
//!   `play()` / `toggle_pause()` restart from the beginning.

use super::{image::ImageData, MediaError, RgbaFrame};
use libloading::Library;
use serde_json::Value;
use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// ─────────────────────────────── limits ─────────────────────────────────────

/// Longest side of the software render target. The SW renderer is
/// single-threaded CPU work; 1280x720 keeps 720p playback interactive.
const MAX_RENDER_WIDTH: u32 = 1280;
const MAX_RENDER_HEIGHT: u32 = 720;
/// How long `MpvPlayer::new` waits for the first decoded frame (or a load
/// error) before giving up. Local files normally take 100-300 ms.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Fallback poster width when a caller passes `max_w = 0`.
const DEFAULT_THUMB_WIDTH: u32 = 640;
/// Upper bound for poster extraction (keeps the PNG decode bounded).
const MAX_THUMB_WIDTH: u32 = 1920;
/// `SW_STRIDE` / `SW_POINTER` alignment recommended by mpv for fast SIMD
/// paths in the software renderer.
const SW_ALIGN: usize = 64;

// ─────────────────────────────── FFI ────────────────────────────────────────
//
// Hand-written declarations for the small subset of libmpv client + render API
// used here (mpv 0.42 / client API 2.6, headers /usr/include/mpv/{client,render}.h).
// The library and all symbols are resolved with `libloading` at runtime.

mod ffi {
    use std::ffi::{c_int, c_void};

    pub type MpvHandle = c_void;
    pub type MpvRenderContext = c_void;

    // enum mpv_format
    pub const MPV_FORMAT_STRING: c_int = 1;
    pub const MPV_FORMAT_FLAG: c_int = 3;
    pub const MPV_FORMAT_INT64: c_int = 4;
    pub const MPV_FORMAT_DOUBLE: c_int = 5;

    // enum mpv_event_id (only the events we inspect)
    pub const MPV_EVENT_NONE: c_int = 0;
    pub const MPV_EVENT_END_FILE: c_int = 7;
    pub const MPV_EVENT_FILE_LOADED: c_int = 8;

    // enum mpv_end_file_reason
    pub const MPV_END_FILE_REASON_EOF: c_int = 0;
    pub const MPV_END_FILE_REASON_STOP: c_int = 2;
    pub const MPV_END_FILE_REASON_QUIT: c_int = 3;
    pub const MPV_END_FILE_REASON_ERROR: c_int = 4;
    pub const MPV_END_FILE_REASON_REDIRECT: c_int = 5;

    // enum mpv_render_param_type (software renderer subset)
    pub const MPV_RENDER_PARAM_INVALID: c_int = 0;
    pub const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
    pub const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
    pub const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
    pub const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
    pub const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;

    // enum mpv_render_update_flag
    pub const MPV_RENDER_UPDATE_FRAME: u64 = 1 << 0;
    // #define MPV_RENDER_API_TYPE_SW "sw"
    pub const MPV_RENDER_API_TYPE_SW: &[u8] = b"sw\0";

    /// `struct mpv_render_param { enum mpv_render_param_type type; void *data; }`.
    #[repr(C)]
    pub struct MpvRenderParam {
        pub type_: c_int,
        pub data: *mut c_void,
    }

    /// `struct mpv_event { mpv_event_id event_id; int error; uint64_t
    /// reply_userdata; void *data; }`. Only `event_id` and `data` are read
    /// here; the remaining fields are declared so offsets match the C ABI.
    #[repr(C)]
    #[allow(dead_code)]
    pub struct MpvEvent {
        pub event_id: c_int,
        pub error: c_int,
        pub reply_userdata: u64,
        pub data: *mut c_void,
    }

    /// Leading fields of `mpv_event_end_file` (`reason`, then `error`).
    #[repr(C)]
    pub struct MpvEventEndFile {
        pub reason: c_int,
        pub error: c_int,
    }

    /// `typedef void (*mpv_render_update_fn)(void *cb_ctx);`
    pub type MpvRenderUpdateFn = unsafe extern "C" fn(*mut c_void);
}

/// All libmpv symbols needed by this module. Function pointers are plain
/// addresses (Copy + Send + Sync); the `Library` keeps the shared object
/// loaded for as long as the `LibMpv` lives.
struct LibMpv {
    create: unsafe extern "C" fn() -> *mut ffi::MpvHandle,
    initialize: unsafe extern "C" fn(*mut ffi::MpvHandle) -> c_int,
    set_option_string:
        unsafe extern "C" fn(*mut ffi::MpvHandle, *const c_char, *const c_char) -> c_int,
    set_property:
        unsafe extern "C" fn(*mut ffi::MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    get_property:
        unsafe extern "C" fn(*mut ffi::MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    command: unsafe extern "C" fn(*mut ffi::MpvHandle, *const *const c_char) -> c_int,
    wait_event: unsafe extern "C" fn(*mut ffi::MpvHandle, f64) -> *mut ffi::MpvEvent,
    terminate_destroy: unsafe extern "C" fn(*mut ffi::MpvHandle),
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    free: unsafe extern "C" fn(*mut c_void),
    render_create: unsafe extern "C" fn(
        *mut *mut ffi::MpvRenderContext,
        *mut ffi::MpvHandle,
        *mut ffi::MpvRenderParam,
    ) -> c_int,
    render_set_update_callback: unsafe extern "C" fn(
        *mut ffi::MpvRenderContext,
        Option<ffi::MpvRenderUpdateFn>,
        *mut c_void,
    ),
    render_update: unsafe extern "C" fn(*mut ffi::MpvRenderContext) -> u64,
    render: unsafe extern "C" fn(*mut ffi::MpvRenderContext, *mut ffi::MpvRenderParam) -> c_int,
    render_report_swap: unsafe extern "C" fn(*mut ffi::MpvRenderContext),
    render_free: unsafe extern "C" fn(*mut ffi::MpvRenderContext),
    /// Kept alive for as long as any symbol pointer above is used.
    _library: Library,
}

impl LibMpv {
    /// Resolve the required symbols from an already-opened library.
    ///
    /// # Safety
    /// `library` must be a loaded libmpv; the returned function pointers are
    /// only valid while it stays loaded (guaranteed by storing it in `self`).
    unsafe fn load(library: Library, origin: &str) -> Result<Self, String> {
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let symbol = library
                    .get::<$ty>(concat!($name, "\0").as_bytes())
                    .map_err(|e| format!("{origin}: missing symbol '{}' ({e})", $name))?;
                *symbol
            }};
        }
        Ok(Self {
            create: sym!("mpv_create", unsafe extern "C" fn() -> *mut ffi::MpvHandle),
            initialize: sym!(
                "mpv_initialize",
                unsafe extern "C" fn(*mut ffi::MpvHandle) -> c_int
            ),
            set_option_string: sym!(
                "mpv_set_option_string",
                unsafe extern "C" fn(*mut ffi::MpvHandle, *const c_char, *const c_char) -> c_int
            ),
            set_property: sym!(
                "mpv_set_property",
                unsafe extern "C" fn(
                    *mut ffi::MpvHandle,
                    *const c_char,
                    c_int,
                    *mut c_void,
                ) -> c_int
            ),
            get_property: sym!(
                "mpv_get_property",
                unsafe extern "C" fn(
                    *mut ffi::MpvHandle,
                    *const c_char,
                    c_int,
                    *mut c_void,
                ) -> c_int
            ),
            command: sym!(
                "mpv_command",
                unsafe extern "C" fn(*mut ffi::MpvHandle, *const *const c_char) -> c_int
            ),
            wait_event: sym!(
                "mpv_wait_event",
                unsafe extern "C" fn(*mut ffi::MpvHandle, f64) -> *mut ffi::MpvEvent
            ),
            terminate_destroy: sym!(
                "mpv_terminate_destroy",
                unsafe extern "C" fn(*mut ffi::MpvHandle)
            ),
            error_string: sym!(
                "mpv_error_string",
                unsafe extern "C" fn(c_int) -> *const c_char
            ),
            free: sym!("mpv_free", unsafe extern "C" fn(*mut c_void)),
            render_create: sym!(
                "mpv_render_context_create",
                unsafe extern "C" fn(
                    *mut *mut ffi::MpvRenderContext,
                    *mut ffi::MpvHandle,
                    *mut ffi::MpvRenderParam,
                ) -> c_int
            ),
            render_set_update_callback: sym!(
                "mpv_render_context_set_update_callback",
                unsafe extern "C" fn(
                    *mut ffi::MpvRenderContext,
                    Option<ffi::MpvRenderUpdateFn>,
                    *mut c_void,
                )
            ),
            render_update: sym!(
                "mpv_render_context_update",
                unsafe extern "C" fn(*mut ffi::MpvRenderContext) -> u64
            ),
            render: sym!(
                "mpv_render_context_render",
                unsafe extern "C" fn(*mut ffi::MpvRenderContext, *mut ffi::MpvRenderParam) -> c_int
            ),
            render_report_swap: sym!(
                "mpv_render_context_report_swap",
                unsafe extern "C" fn(*mut ffi::MpvRenderContext)
            ),
            render_free: sym!(
                "mpv_render_context_free",
                unsafe extern "C" fn(*mut ffi::MpvRenderContext)
            ),
            _library: library,
        })
    }

    /// `mpv_error_string()` text for an error code returned by libmpv.
    fn error_text(&self, code: c_int) -> String {
        unsafe {
            let ptr = (self.error_string)(code);
            if ptr.is_null() {
                format!("mpv error {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
}

/// Shared-object names/paths tried in order. `XYRION_LIBMPV_PATH` wins when
/// set (useful for non-standard installs and for testing the missing-lib
/// fallback). The plain sonames are resolved through the dynamic loader
/// search path (`ld.so.cache`, `LD_LIBRARY_PATH`); the absolute paths cover
/// distros that install outside the default search path (this machine keeps
/// libmpv in `/usr/lib/libmpv.so.2`, for example).
fn libmpv_candidates() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("XYRION_LIBMPV_PATH") {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            out.push(explicit.to_string());
        }
    }
    for name in ["libmpv.so.2", "libmpv.so", "libmpv.so.1", "libmpv.dylib"] {
        out.push(name.to_string());
    }
    for path in [
        "/usr/lib/libmpv.so.2",
        "/usr/lib/x86_64-linux-gnu/libmpv.so.2",
        "/usr/lib/aarch64-linux-gnu/libmpv.so.2",
        "/usr/local/lib/libmpv.so.2",
        "/usr/local/lib/libmpv.so",
        "/opt/homebrew/lib/libmpv.dylib",
    ] {
        out.push(path.to_string());
    }
    out
}

/// Process-wide lazily-loaded libmpv handle (loaded once; `dlopen` is cheap
/// but symbol resolution and the error string are cached with it).
static LIBMPV: OnceLock<Result<Arc<LibMpv>, String>> = OnceLock::new();

fn load_libmpv() -> Result<Arc<LibMpv>, String> {
    let mut failures: Vec<String> = Vec::new();
    for candidate in libmpv_candidates() {
        match unsafe { Library::new(candidate.as_str()) } {
            Ok(library) => match unsafe { LibMpv::load(library, &candidate) } {
                Ok(lib) => return Ok(Arc::new(lib)),
                Err(err) => failures.push(err),
            },
            Err(err) => failures.push(format!("{candidate}: {err}")),
        }
    }
    Err(failures.join("; "))
}

/// Load (or return the cached) libmpv, with an actionable error when it is
/// not installed / lacks the render API.
fn libmpv() -> Result<Arc<LibMpv>, MediaError> {
    match LIBMPV.get_or_init(load_libmpv) {
        Ok(lib) => Ok(Arc::clone(lib)),
        Err(details) => Err(MediaError::new(format!(
            "Embedded video is unavailable: could not load libmpv (libmpv.so.2 / libmpv.so). \
             Install mpv/libmpv (e.g. 'sudo apt install libmpv2' or 'sudo pacman -S mpv') or open \
             the video in an external player (mpv --force-window=yes -- <path>). Details: {details}"
        ))),
    }
}

/// True when libmpv 0.29+ (with the software render API) can be loaded.
/// Cheap after the first call; never panics and never spawns a process.
pub fn libmpv_available() -> bool {
    LIBMPV.get_or_init(load_libmpv).is_ok()
}

// ─────────────────────────────── helpers ────────────────────────────────────

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Truncate to at most `max` characters (keeps error strings readable).
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Last non-empty line of a tool's stderr (ffprobe/ffmpeg/ffmpegthumbnailer
/// diagnostics are multi-line; the final line is the useful one).
fn last_error_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    truncate_chars(line, 240)
}

/// Test/CI silence switch. `XYRION_MEDIA_SILENT=1` (or `true`/`yes`/`on`;
/// empty and `0`/`false`/`no`/`off` count as unset) makes `MpvPlayer` use
/// `ao=null` so playback never touches an audio device.
fn env_flag_enabled(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
    }
}

fn media_silent() -> bool {
    env_flag_enabled(std::env::var("XYRION_MEDIA_SILENT").ok().as_deref())
}

/// Round `value` up to a multiple of `align` (power-of-two alignment).
fn align_up(value: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (value + align - 1) & !(align - 1)
}

/// Fit a requested render target inside 1280x720 preserving aspect ratio.
/// Small targets are passed through unchanged; zero dimensions become 1x1
/// (callers normally reject zero-sized targets before calling).
fn clamp_render_size(width: u32, height: u32) -> (u32, u32) {
    let w = width.max(1) as f64;
    let h = height.max(1) as f64;
    let scale = (MAX_RENDER_WIDTH as f64 / w)
        .min(MAX_RENDER_HEIGHT as f64 / h)
        .min(1.0);
    let out_w = ((w * scale).round() as u32).max(1);
    let out_h = ((h * scale).round() as u32).max(1);
    (out_w, out_h)
}

// ─────────────────────────────── probing ────────────────────────────────────

/// Metadata for a video file (from ffprobe).
#[derive(Clone, Debug, Default)]
pub struct VideoProbe {
    pub format: String,
    pub mime: String,
    pub duration_s: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_audio: bool,
    pub title: Option<String>,
}

/// Parse a numeric ffprobe field, which may be a JSON number or a numeric
/// string (`"6.000000"`).
fn parse_seconds(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let secs = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if secs.is_finite() {
        Some(secs)
    } else {
        None
    }
}

/// Rotation metadata (degrees) attached to a video stream: old `rotate` tag or
/// the display matrix side data emitted by current ffprobe.
fn stream_rotation(stream: &Value) -> i64 {
    if let Some(rotate) = stream
        .get("tags")
        .and_then(|tags| tags.get("rotate"))
        .and_then(Value::as_str)
        .and_then(|s| s.trim().parse::<f64>().ok())
    {
        return rotate.round() as i64;
    }
    if let Some(list) = stream.get("side_data_list").and_then(Value::as_array) {
        for entry in list {
            if let Some(rotation) = entry.get("rotation").and_then(Value::as_f64) {
                return rotation.round() as i64;
            }
        }
    }
    0
}

/// Map ffprobe's container names to the canonical labels used by
/// `media::mod` (`MP4`, `MOV`, `MKV`, `WebM`, ...) so extension/content
/// mismatch detection does not produce false warnings.
///
/// ffprobe reports the same `format_name` for MKV and WebM
/// (`matroska,webm`) and for MP4/MOV (`mov,mp4,m4a,3gp,3g2,mj2`), so those
/// two families are disambiguated by extension / `major_brand`.
fn classify_video_format(
    format_name: &str,
    major_brand: &str,
    ext: &str,
    format_long: &str,
) -> (String, String) {
    let f = format_name.to_ascii_lowercase();
    let ext = ext.to_ascii_lowercase();
    let mp4_family = f.contains("mp4")
        || f.contains("mov")
        || f.contains("m4a")
        || f.contains("3gp")
        || f.contains("3g2");

    if f.contains("matroska") || f.contains("webm") {
        if ext == "webm" {
            ("WebM".to_string(), "video/webm".to_string())
        } else {
            ("MKV".to_string(), "video/x-matroska".to_string())
        }
    } else if mp4_family {
        let is_mov = major_brand.trim().eq_ignore_ascii_case("qt") || ext == "mov";
        if is_mov {
            ("MOV".to_string(), "video/quicktime".to_string())
        } else {
            ("MP4".to_string(), "video/mp4".to_string())
        }
    } else if f.contains("avi") {
        ("AVI".to_string(), "video/x-msvideo".to_string())
    } else if f.contains("flv") {
        ("FLV".to_string(), "video/x-flv".to_string())
    } else if f.contains("mpegts") {
        ("MPEG-TS".to_string(), "video/mp2t".to_string())
    } else if f.contains("mpeg") {
        ("MPEG".to_string(), "video/mpeg".to_string())
    } else if f.contains("ogg") {
        ("OGG".to_string(), "video/ogg".to_string())
    } else if f.contains("asf") {
        ("ASF".to_string(), "video/x-ms-asf".to_string())
    } else {
        match ext.as_str() {
            "mp4" | "m4v" => ("MP4".to_string(), "video/mp4".to_string()),
            "webm" => ("WebM".to_string(), "video/webm".to_string()),
            "mkv" => ("MKV".to_string(), "video/x-matroska".to_string()),
            "mov" => ("MOV".to_string(), "video/quicktime".to_string()),
            "avi" => ("AVI".to_string(), "video/x-msvideo".to_string()),
            "flv" => ("FLV".to_string(), "video/x-flv".to_string()),
            "mpg" | "mpeg" => ("MPEG".to_string(), "video/mpeg".to_string()),
            "ogv" => ("OGG".to_string(), "video/ogg".to_string()),
            "3gp" => ("3GP".to_string(), "video/3gpp".to_string()),
            _ => {
                let label = if format_long.trim().is_empty() {
                    "Video".to_string()
                } else {
                    format_long.trim().to_string()
                };
                (label, "video/x-unknown".to_string())
            }
        }
    }
}

/// Build a `VideoProbe` from parsed `ffprobe -print_format json -show_format
/// -show_streams` output.
fn video_probe_from_json(path: &Path, root: &Value) -> Result<VideoProbe, MediaError> {
    let label = file_label(path);
    let streams = root
        .get("streams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let format = root.get("format");
    let format_name = format
        .and_then(|f| f.get("format_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let format_long = format
        .and_then(|f| f.get("format_long_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let format_tags = format.and_then(|f| f.get("tags"));
    let major_brand = format_tags
        .and_then(|t| t.get("major_brand"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if streams.is_empty() && format_name.is_empty() && format_long.is_empty() {
        return Err(MediaError::new(format!(
            "Could not read video metadata for '{label}': ffprobe found no media streams. \
             The file may be corrupt or not a video; open it in an external player instead."
        )));
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let (format_label, mime) = classify_video_format(format_name, major_brand, &ext, format_long);

    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut video_duration: Option<f64> = None;
    let mut stream_title: Option<String> = None;
    let mut has_audio = false;
    let mut saw_video = false;
    for stream in streams {
        match stream
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "video" if !saw_video => {
                saw_video = true;
                let mut w = stream
                    .get("width")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .filter(|v| *v > 0);
                let mut h = stream
                    .get("height")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .filter(|v| *v > 0);
                // Phone/DSLR recordings store landscape pixels plus a rotation
                // matrix; report display dimensions so the viewer's aspect
                // ratio matches what players show.
                if let (Some(ww), Some(hh)) = (w, h) {
                    if stream_rotation(stream) % 180 != 0 {
                        w = Some(hh);
                        h = Some(ww);
                    }
                }
                width = w;
                height = h;
                if let Some(title) = stream
                    .get("tags")
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    stream_title = Some(title.to_string());
                }
                video_duration = parse_seconds(stream.get("duration"));
            }
            "audio" => has_audio = true,
            _ => {}
        }
    }

    let format_title = format_tags
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let title = format_title.or(stream_title);

    let mut duration_s = parse_seconds(format.and_then(|f| f.get("duration"))).or(video_duration);
    if let Some(duration) = duration_s {
        if !duration.is_finite() || duration <= 0.0 {
            duration_s = None;
        }
    }

    Ok(VideoProbe {
        format: format_label,
        mime,
        duration_s,
        width,
        height,
        has_audio,
        title,
    })
}

/// Probe a video file's container, dimensions, duration, audio/title metadata
/// with `ffprobe`. Blocking: call from a worker thread, never the UI thread.
///
/// Errors are actionable: a missing `ffprobe`, a corrupt/non-video file and a
/// missing file each produce a distinct message.
pub fn probe_file(path: &Path) -> Result<VideoProbe, MediaError> {
    let label = file_label(path);
    if !path.exists() {
        return Err(MediaError::new(format!(
            "File not found: {}",
            path.display()
        )));
    }
    if !path.is_file() {
        return Err(MediaError::new(format!(
            "Not a regular file: {}",
            path.display()
        )));
    }

    let mut input = path.to_string_lossy().into_owned();
    // ffprobe has no universal `--`; a leading dash could be parsed as an
    // option, so anchor relative paths with `./`.
    if input.starts_with('-') {
        input.insert_str(0, "./");
    }
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-hide_banner",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(&input)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(MediaError::new(format!(
                "Cannot read video metadata for '{label}': ffprobe is not installed (it ships \
                 with ffmpeg). Install ffmpeg or open the video in an external player instead."
            )));
        }
        Err(err) => {
            return Err(MediaError::new(format!(
                "Cannot run ffprobe for '{label}': {err}. Open the video in an external player \
                 instead."
            )));
        }
    };
    if !output.status.success() {
        let detail = last_error_line(&output.stderr);
        let detail = if detail.is_empty() {
            format!("ffprobe exited with status {}", output.status)
        } else {
            detail
        };
        return Err(MediaError::new(format!(
            "Could not read video metadata for '{label}': {detail}. The file may be corrupt or \
             not a video; open it in an external player instead (mpv --force-window=yes -- <path>)."
        )));
    }
    let root: Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        MediaError::new(format!(
            "Could not parse ffprobe output for '{label}': {err}. Open the video in an external \
             player instead."
        ))
    })?;
    video_probe_from_json(path, &root)
}

// ─────────────────────────────── thumbnails ─────────────────────────────────

static THUMB_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Decode a PNG frame produced by ffmpeg/ffmpegthumbnailer into an `ImageData`
/// with a single `RgbaFrame`; downscale with Lanczos3 when wider than `max_w`.
fn decode_thumbnail_png(png: &[u8], max_w: u32) -> Result<ImageData, MediaError> {
    let image = image::load_from_memory(png).map_err(|err| {
        MediaError::new(format!("Could not decode the video thumbnail image: {err}"))
    })?;
    let rgba = image.to_rgba8();
    let (mut w, mut h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Err(MediaError::new("The extracted video thumbnail was empty."));
    }
    let rgba = if w > max_w {
        let target_w = max_w.max(1);
        let target_h = (((h as f64) * (target_w as f64) / (w as f64)).round() as u32).max(1);
        let resized = image::imageops::resize(
            &rgba,
            target_w,
            target_h,
            image::imageops::FilterType::Lanczos3,
        );
        let dims = resized.dimensions();
        w = dims.0;
        h = dims.1;
        resized
    } else {
        rgba
    };
    Ok(ImageData {
        format: "PNG".to_string(),
        frames: vec![RgbaFrame {
            width: w,
            height: h,
            rgba: rgba.into_raw(),
            delay_ms: 0,
        }],
    })
}

/// Extract one frame with ffmpeg as PNG on stdout and decode it.
///
/// `pos` is a fast-seek timestamp before `-i` (informational first frame for
/// typical videos); `None` means "from the start", used as the retry for very
/// short clips where seeking past 1 s yields no frame.
fn thumbnail_via_ffmpeg(path: &Path, max_w: u32, pos: Option<f64>) -> Result<ImageData, String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if let Some(secs) = pos {
        cmd.args(["-ss", &format!("{secs:.3}")]);
    }
    cmd.arg("-i").arg(path);
    // `scale='min(W,iw)':-2` never upscales and keeps the height even (needed
    // for yuv420p sources); the quotes are consumed by ffmpeg's filter parser.
    let filter = format!("scale='min({max_w},iw)':-2");
    cmd.args([
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-vf",
        &filter,
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "pipe:1",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = match cmd.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("ffmpeg is not installed".to_string());
        }
        Err(err) => return Err(format!("could not run ffmpeg: {err}")),
    };
    if output.stdout.is_empty() {
        let detail = last_error_line(&output.stderr);
        let at = match pos {
            Some(secs) => format!(" at {secs:.1}s"),
            None => String::new(),
        };
        return Err(if detail.is_empty() {
            format!("ffmpeg produced no frame{at}")
        } else {
            format!("ffmpeg{at}: {detail}")
        });
    }
    decode_thumbnail_png(&output.stdout, max_w)
        .map_err(|err| format!("ffmpeg produced an unreadable frame ({})", err.message))
}

/// Fallback poster extraction through `ffmpegthumbnailer` (used when ffmpeg
/// is missing or cannot decode the video). Writes a temporary PNG under the
/// system temp dir and always removes it again.
fn thumbnail_via_ffmpegthumbnailer(path: &Path, max_w: u32) -> Result<ImageData, String> {
    let tmp = std::env::temp_dir().join(format!(
        "xyrion-video-thumb-{}-{}.png",
        std::process::id(),
        THUMB_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut cmd = Command::new("ffmpegthumbnailer");
    cmd.args(["-i"])
        .arg(path)
        .args(["-o"])
        .arg(&tmp)
        .args(["-s", &max_w.to_string(), "-q", "8"]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = match cmd.output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("ffmpegthumbnailer is not installed".to_string());
        }
        Err(err) => return Err(format!("could not run ffmpegthumbnailer: {err}")),
    };
    let bytes = std::fs::read(&tmp).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    if bytes.is_empty() {
        let detail = last_error_line(&output.stderr);
        return Err(if detail.is_empty() {
            "ffmpegthumbnailer produced no image".to_string()
        } else {
            format!("ffmpegthumbnailer: {detail}")
        });
    }
    decode_thumbnail_png(&bytes, max_w).map_err(|err| {
        format!(
            "ffmpegthumbnailer produced an unreadable image ({})",
            err.message
        )
    })
}

/// Extract a poster frame from a video for the viewer's loading placeholder.
///
/// Tries `ffmpeg` (1 s in, then the first frame for clips shorter than that)
/// and falls back to `ffmpegthumbnailer`. The returned `ImageData` holds one
/// opaque RGBA frame, at most `max_w` pixels wide (capped at 1920; `0` means
/// 640). Blocking: call from a worker thread.
///
/// Returns an actionable error when neither tool is installed or the video
/// cannot be decoded; callers may then just show the "Open in mpv" card.
pub fn thumbnail_file(path: &Path, max_w: u32) -> Result<ImageData, MediaError> {
    let label = file_label(path);
    if !path.exists() {
        return Err(MediaError::new(format!(
            "File not found: {}",
            path.display()
        )));
    }
    if !path.is_file() {
        return Err(MediaError::new(format!(
            "Not a regular file: {}",
            path.display()
        )));
    }
    let max_w = if max_w == 0 {
        DEFAULT_THUMB_WIDTH
    } else {
        max_w.min(MAX_THUMB_WIDTH)
    };
    let mut errors: Vec<String> = Vec::new();
    for pos in [Some(1.0_f64), None] {
        match thumbnail_via_ffmpeg(path, max_w, pos) {
            Ok(data) => return Ok(data),
            Err(err) => {
                if !errors.contains(&err) {
                    errors.push(err);
                }
            }
        }
    }
    match thumbnail_via_ffmpegthumbnailer(path, max_w) {
        Ok(data) => return Ok(data),
        Err(err) => {
            if !errors.contains(&err) {
                errors.push(err);
            }
        }
    }
    Err(MediaError::new(format!(
        "Could not create a video thumbnail for '{label}': {}. Install ffmpeg or \
         ffmpegthumbnailer, or open the video in an external player \
         (mpv --force-window=yes -- <path>).",
        errors.join(" | ")
    )))
}

// ─────────────────────────────── external fallback ──────────────────────────

/// Command line for opening a video in the external `mpv` CLI, used when
/// libmpv is unavailable or fails. The path is a single argv entry after
/// `--`, so spaces/quotes/shell metacharacters are safe (never run via a
/// shell). The UI dispatches `(program, args)` with `std::process::Command`.
pub fn fallback_player_command(path: &Path) -> (String, Vec<String>) {
    (
        "mpv".to_string(),
        vec![
            "--force-window=yes".to_string(),
            "--".to_string(),
            path.to_string_lossy().into_owned(),
        ],
    )
}

// ─────────────────────────────── libmpv player ──────────────────────────────

/// Callback context handed to `mpv_render_context_set_update_callback`.
/// libmpv may call this from its own threads; it must not call any mpv API,
/// so it only flips an atomic flag and asks egui for a repaint.
struct UpdateCtx {
    flag: Arc<AtomicBool>,
    repaint: Option<egui::Context>,
}

unsafe extern "C" fn on_render_update(cb_ctx: *mut c_void) {
    if cb_ctx.is_null() {
        return;
    }
    // SAFETY: `cb_ctx` is the pointer returned by `Box::into_raw` in
    // `MpvPlayer::new`. It is kept alive until after the callback is cleared
    // and the render context is freed in `MpvPlayer::drop`.
    let ctx = unsafe { &*(cb_ctx as *const UpdateCtx) };
    ctx.flag.store(true, Ordering::Release);
    if let Some(repaint) = &ctx.repaint {
        repaint.request_repaint();
    }
}

/// A 64-byte aligned chunk used for the software render target. A
/// `Vec<AlignedBlock>` is guaranteed to be 64-byte aligned and its size is a
/// multiple of 64, matching mpv's SIMD alignment requirement for `SW_POINTER`
/// and `SW_STRIDE` (`MPV_RENDER_PARAM_SW_STRIDE` docs). The bytes are only
/// accessed through the raw pointer handed to libmpv, hence the dead-code
/// allowance on the field.
#[repr(align(64))]
#[derive(Clone, Copy)]
struct AlignedBlock(#[allow(dead_code)] [u8; 64]);

/// Guard used while constructing an mpv core: if an early step fails before
/// `MpvPlayer` exists, the handle is terminated instead of leaked.
struct RawMpv {
    lib: Arc<LibMpv>,
    handle: *mut ffi::MpvHandle,
}

impl Drop for RawMpv {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.lib.terminate_destroy)(self.handle) };
            self.handle = null_mut();
        }
    }
}

/// Options required for embedded, paused-at-start software rendering.
const REQUIRED_OPTIONS: [(&str, &str); 5] = [
    ("vo", "libmpv"),
    ("audio-display", "no"),
    ("keep-open", "yes"),
    ("hwdec", "no"),
    ("pause", "yes"),
];

/// Best-effort options. Failure is ignored: libmpv on a different build may
/// not know one of them, but the player still works.
const HELPER_OPTIONS: [(&str, &str); 8] = [
    ("terminal", "no"),
    ("msg-level", "all=no"),
    ("config", "no"),
    ("load-scripts", "no"),
    ("idle", "yes"),
    ("volume-max", "100"),
    ("osd-level", "0"),
    ("sub-auto", "no"),
];

/// Set a string option on an mpv core (before or after initialization; here
/// always before `mpv_initialize`).
fn set_option(
    lib: &LibMpv,
    mpv: *mut ffi::MpvHandle,
    name: &str,
    value: &str,
) -> Result<(), MediaError> {
    let c_name = CString::new(name)
        .map_err(|_| MediaError::new(format!("Invalid libmpv option name: {name:?}")))?;
    let c_value = CString::new(value).map_err(|_| {
        MediaError::new(format!("Invalid libmpv option value for {name}: {value:?}"))
    })?;
    let rc = unsafe { (lib.set_option_string)(mpv, c_name.as_ptr(), c_value.as_ptr()) };
    if rc < 0 {
        return Err(MediaError::new(format!(
            "Could not configure the embedded video player (libmpv option {name}={value}): {}. \
             Opening the video in an external player (mpv --force-window=yes -- <path>) is the \
             reliable fallback.",
            lib.error_text(rc)
        )));
    }
    Ok(())
}

/// Embedded video player backed by libmpv's `MPV_RENDER_API_TYPE_SW` renderer.
///
/// Lifecycle: `MpvPlayer::new` loads the file paused at t=0 and waits for the
/// first frame; the UI calls `render_frame(w, h, true)` to obtain it, then
/// calls `render_frame(w, h, false)` whenever the update callback requests a
/// repaint (new frame, resize, forced redraw). Dropping the player clears the
/// update callback, frees the render context and terminates the mpv core, so
/// no mpv threads or processes are left behind.
pub struct MpvPlayer {
    lib: Arc<LibMpv>,
    mpv: *mut ffi::MpvHandle,
    render: *mut ffi::MpvRenderContext,
    /// Set by the libmpv update callback; consumed by `render_frame`.
    update_flag: Arc<AtomicBool>,
    /// Owning pointer to the `UpdateCtx` passed to the update callback.
    callback_ctx: *mut UpdateCtx,
    /// 64-byte-aligned scratch surface for `mpv_render_context_render`.
    scratch: Vec<AlignedBlock>,
    /// Last target size actually rendered (detects resizes).
    last_width: u32,
    last_height: u32,
    /// A frame is known to be queued and has not been rendered yet.
    frame_ready: bool,
    /// At least one frame has been decoded/rendered (so a forced redraw is
    /// meaningful; before that libmpv would only draw black).
    have_frame: bool,
    /// `stop()` was called: playback controls report an error, rendering is a
    /// no-op with `None`, and `paused()` reports `true`.
    stopped: bool,
    /// Last known volume (0..=100), used as a fallback when mpv's `volume`
    /// property is unavailable (e.g. after `stop()`).
    cached_volume: Cell<f32>,
}

// SAFETY: every raw pointer is owned by the player and libmpv's client API is
// thread-safe; the render API is only ever called on whichever thread owns
// the player (the struct is `Send` but not `Sync`, so `&self` methods cannot
// be shared across threads). The update callback only touches an
// `Arc<AtomicBool>` and a thread-safe `egui::Context`.
unsafe impl Send for MpvPlayer {}

impl MpvPlayer {
    /// Create an embedded player for `path`, paused at t=0.
    ///
    /// Loads libmpv at runtime, configures an isolated `vo=libmpv` instance
    /// (`config=no`, `load-scripts=no`, `hwdec=no`, `keep-open=yes`,
    /// `pause=yes`), creates the software render context, sends `loadfile`
    /// and waits (up to `FIRST_FRAME_TIMEOUT`) for the first frame to be
    /// decoded. Returns an actionable `Err` when libmpv is missing or fails,
    /// the file cannot be opened, or it has no video track — the UI should
    /// then show the "Open in external player" fallback.
    ///
    /// `repaint` is the egui context notified from libmpv's update callback
    /// so the UI can call `render_frame` for each new frame. Blocking by up
    /// to `FIRST_FRAME_TIMEOUT` in the worst case: call it lazily (on open),
    /// not every frame.
    pub fn new(path: &Path, repaint: Option<egui::Context>) -> Result<Self, MediaError> {
        let label = file_label(path);
        if !path.exists() {
            return Err(MediaError::new(format!(
                "File not found: {}",
                path.display()
            )));
        }
        if !path.is_file() {
            return Err(MediaError::new(format!(
                "Not a regular file: {}",
                path.display()
            )));
        }
        let path_str = path.to_str().ok_or_else(|| {
            MediaError::new(format!(
                "Cannot open video '{label}': the path is not valid UTF-8, which libmpv cannot \
                 load. Open it in an external player instead (mpv --force-window=yes -- <path>)."
            ))
        })?;
        let c_path = CString::new(path_str).map_err(|_| {
            MediaError::new(format!(
                "Cannot open video '{label}': the path contains a NUL byte."
            ))
        })?;

        let lib = libmpv()?;
        let handle = unsafe { (lib.create)() };
        if handle.is_null() {
            return Err(MediaError::new(format!(
                "Could not start embedded video for '{label}': mpv_create() failed (out of \
                 memory or locale not set to C). Open the video in an external player instead."
            )));
        }
        let mut raw = RawMpv {
            lib: Arc::clone(&lib),
            handle,
        };

        // 1. Options (must be set before mpv_initialize).
        for (name, value) in REQUIRED_OPTIONS {
            set_option(&lib, raw.handle, name, value)?;
        }
        if media_silent() {
            // Tests/CI only: never touch the user's real audio device.
            set_option(&lib, raw.handle, "ao", "null")?;
        }
        for (name, value) in HELPER_OPTIONS {
            let _ = set_option(&lib, raw.handle, name, value);
        }

        // 2. Initialize the core.
        let rc = unsafe { (lib.initialize)(raw.handle) };
        if rc < 0 {
            return Err(MediaError::new(format!(
                "Could not start embedded video for '{label}': libmpv mpv_initialize() failed \
                 ({}). Open the video in an external player instead.",
                lib.error_text(rc)
            )));
        }

        // 3. Software render context: MPV_RENDER_PARAM_API_TYPE = "sw".
        let mut render: *mut ffi::MpvRenderContext = null_mut();
        let mut render_params = [
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_API_TYPE,
                data: ffi::MPV_RENDER_API_TYPE_SW.as_ptr() as *mut c_void,
            },
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: null_mut(),
            },
        ];
        let rc =
            unsafe { (lib.render_create)(&mut render, raw.handle, render_params.as_mut_ptr()) };
        if rc < 0 || render.is_null() {
            let reason = if rc < 0 {
                lib.error_text(rc)
            } else {
                "render context was not created".to_string()
            };
            return Err(MediaError::new(format!(
                "Could not start libmpv's software renderer for '{label}' \
                 (MPV_RENDER_API_TYPE_SW): {reason}. This libmpv build may lack the software \
                 render API; update mpv or open the video in an external player instead."
            )));
        }

        // 4. Hand the core + render context to an MpvPlayer so every later
        //    error path cleans up through `Drop`.
        let update_flag = Arc::new(AtomicBool::new(false));
        let callback_ctx = Box::into_raw(Box::new(UpdateCtx {
            flag: Arc::clone(&update_flag),
            repaint,
        }));
        let mpv = raw.handle;
        raw.handle = null_mut();
        let mut player = MpvPlayer {
            lib: Arc::clone(&lib),
            mpv,
            render,
            update_flag,
            callback_ctx,
            scratch: Vec::new(),
            last_width: 0,
            last_height: 0,
            frame_ready: false,
            have_frame: false,
            stopped: false,
            cached_volume: Cell::new(100.0),
        };

        unsafe {
            (player.lib.render_set_update_callback)(
                player.render,
                Some(on_render_update),
                player.callback_ctx as *mut c_void,
            );
        }

        // 5. Load the file and wait for its first frame / a load error.
        player.load_file(&c_path, &label)?;
        player.wait_for_first_frame(&label)?;
        if let Some(volume) = player.get_double(c"volume") {
            player.cached_volume.set((volume as f32).clamp(0.0, 100.0));
        }
        Ok(player)
    }

    // ── internal helpers ────────────────────────────────────────────────

    fn ensure_active(&self) -> Result<(), MediaError> {
        if self.stopped || self.mpv.is_null() {
            Err(MediaError::new(
                "The embedded video player was stopped; reopen the video to control playback.",
            ))
        } else {
            Ok(())
        }
    }

    /// `mpv_get_property(name, MPV_FORMAT_DOUBLE)`.
    fn get_double(&self, name: &CStr) -> Option<f64> {
        if self.mpv.is_null() {
            return None;
        }
        let mut value: f64 = 0.0;
        let rc = unsafe {
            (self.lib.get_property)(
                self.mpv,
                name.as_ptr(),
                ffi::MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        };
        if rc >= 0 && value.is_finite() {
            Some(value)
        } else {
            None
        }
    }

    /// `mpv_get_property(name, MPV_FORMAT_FLAG)`.
    fn get_flag(&self, name: &CStr) -> Option<bool> {
        if self.mpv.is_null() {
            return None;
        }
        let mut value: c_int = 0;
        let rc = unsafe {
            (self.lib.get_property)(
                self.mpv,
                name.as_ptr(),
                ffi::MPV_FORMAT_FLAG,
                &mut value as *mut c_int as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(value != 0)
        } else {
            None
        }
    }

    /// `mpv_get_property(name, MPV_FORMAT_INT64)`.
    fn get_int64(&self, name: &CStr) -> Option<i64> {
        if self.mpv.is_null() {
            return None;
        }
        let mut value: i64 = 0;
        let rc = unsafe {
            (self.lib.get_property)(
                self.mpv,
                name.as_ptr(),
                ffi::MPV_FORMAT_INT64,
                &mut value as *mut i64 as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(value)
        } else {
            None
        }
    }

    /// `mpv_get_property(name, MPV_FORMAT_STRING)`, freeing the mpv-allocated
    /// string with `mpv_free` immediately.
    fn get_string(&self, name: &CStr) -> Option<String> {
        if self.mpv.is_null() {
            return None;
        }
        let mut ptr: *mut c_char = null_mut();
        let rc = unsafe {
            (self.lib.get_property)(
                self.mpv,
                name.as_ptr(),
                ffi::MPV_FORMAT_STRING,
                &mut ptr as *mut *mut c_char as *mut c_void,
            )
        };
        if rc < 0 || ptr.is_null() {
            if !ptr.is_null() {
                unsafe { (self.lib.free)(ptr as *mut c_void) };
            }
            return None;
        }
        let value = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.lib.free)(ptr as *mut c_void) };
        Some(value)
    }

    fn set_flag(&self, name: &CStr, on: bool) -> Result<(), MediaError> {
        self.ensure_active()?;
        let mut value: c_int = c_int::from(on);
        let rc = unsafe {
            (self.lib.set_property)(
                self.mpv,
                name.as_ptr(),
                ffi::MPV_FORMAT_FLAG,
                &mut value as *mut c_int as *mut c_void,
            )
        };
        if rc < 0 {
            return Err(MediaError::new(format!(
                "libmpv could not set '{}' to {}: {}",
                name.to_string_lossy(),
                on,
                self.lib.error_text(rc)
            )));
        }
        Ok(())
    }

    /// Drain queued events without blocking (keeps the per-client event queue
    /// from overflowing during long playback; we do not interpret them here).
    fn drain_events(&self) {
        if self.stopped || self.mpv.is_null() {
            return;
        }
        for _ in 0..256 {
            let event = unsafe { (self.lib.wait_event)(self.mpv, 0.0) };
            if event.is_null() || unsafe { (*event).event_id } == ffi::MPV_EVENT_NONE {
                break;
            }
        }
    }

    fn load_file(&self, path: &CString, label: &str) -> Result<(), MediaError> {
        // argv form: no shell, no input.conf string parsing; the path is a
        // single UTF-8 argument so spaces/quotes/metacharacters are safe.
        let args = [
            c"loadfile".as_ptr(),
            path.as_ptr(),
            c"replace".as_ptr(),
            std::ptr::null(),
        ];
        let rc = unsafe { (self.lib.command)(self.mpv, args.as_ptr()) };
        if rc < 0 {
            return Err(MediaError::new(format!(
                "Could not open video '{label}': libmpv rejected the loadfile command ({}). \
                 Open it in an external player instead (mpv --force-window=yes -- <path>).",
                self.lib.error_text(rc)
            )));
        }
        Ok(())
    }

    /// Whether the loaded file has a video track. `None` when the track list
    /// is not available yet.
    fn has_video_track(&self) -> Option<bool> {
        let count = self.get_int64(c"track-list/count")?;
        if count <= 0 {
            return Some(false);
        }
        for index in 0..count.min(64) {
            let property = format!("track-list/{index}/type");
            let c_property = CString::new(property).ok()?;
            if let Some(kind) = self.get_string(c_property.as_c_str()) {
                if kind == "video" {
                    return Some(true);
                }
            }
        }
        Some(false)
    }

    /// Wait for the first decoded video frame (or a load error). Called from
    /// `new`; keeps the player paused so the UI decides when to `play()`.
    fn wait_for_first_frame(&mut self, label: &str) -> Result<(), MediaError> {
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut file_loaded = false;
        let mut saw_video_track = false;
        loop {
            let event = unsafe { (self.lib.wait_event)(self.mpv, 0.01) };
            if !event.is_null() {
                let event_id = unsafe { (*event).event_id };
                if event_id == ffi::MPV_EVENT_END_FILE {
                    let end = unsafe { (*event).data } as *const ffi::MpvEventEndFile;
                    let (reason, error) = if end.is_null() {
                        (ffi::MPV_END_FILE_REASON_ERROR, -1)
                    } else {
                        unsafe { ((*end).reason, (*end).error) }
                    };
                    // A playlist redirect is not a failure: keep waiting.
                    if reason != ffi::MPV_END_FILE_REASON_REDIRECT {
                        if error != 0 {
                            return Err(MediaError::new(format!(
                                "Could not open video '{label}': libmpv stopped while loading \
                                 ({}). The file may be corrupt, use an unsupported codec, or not \
                                 be a video; open it in an external player instead \
                                 (mpv --force-window=yes -- <path>).",
                                self.lib.error_text(error)
                            )));
                        }
                        let why = match reason {
                            ffi::MPV_END_FILE_REASON_EOF => {
                                "the file ended before any video frame was decoded"
                            }
                            ffi::MPV_END_FILE_REASON_STOP => "playback was stopped",
                            ffi::MPV_END_FILE_REASON_QUIT => "the player was shut down",
                            ffi::MPV_END_FILE_REASON_ERROR => "libmpv reported a playback error",
                            _ => "playback ended unexpectedly",
                        };
                        return Err(MediaError::new(format!(
                            "Could not open video '{label}': {why}. The file may be audio-only, \
                             empty, or unsupported; open it in an external player instead \
                             (mpv --force-window=yes -- <path>)."
                        )));
                    }
                } else if event_id == ffi::MPV_EVENT_FILE_LOADED {
                    file_loaded = true;
                }
            }

            // Once the file is parsed, reject audio-only files immediately
            // instead of waiting for a first frame that will never come.
            if file_loaded && !saw_video_track {
                match self.has_video_track() {
                    Some(true) => saw_video_track = true,
                    Some(false) => {
                        return Err(MediaError::new(format!(
                            "Could not open video '{label}': the file has no video track (it \
                             looks audio-only). Open it in an external player or the audio viewer \
                             instead."
                        )));
                    }
                    None => {}
                }
            }

            let flags = unsafe { (self.lib.render_update)(self.render) };
            if flags & ffi::MPV_RENDER_UPDATE_FRAME != 0 {
                self.frame_ready = true;
                self.have_frame = true;
                return Ok(());
            }

            if Instant::now() >= deadline {
                return Err(MediaError::new(format!(
                    "Timed out after {:.0}s waiting for the first video frame from '{label}'. \
                     The file may be audio-only, empty, very slow to decode, or use an \
                     unsupported codec; open it in an external player instead \
                     (mpv --force-window=yes -- <path>).",
                    FIRST_FRAME_TIMEOUT.as_secs_f64()
                )));
            }
        }
    }

    /// Render (or fetch) the current frame into an RGBA buffer.
    ///
    /// * `width` / `height` are the requested target size (e.g. the video
    ///   widget's pixel size); they are capped to 1280x720 preserving aspect
    ///   (`clamp_render_size`) and the returned frame carries the actual size.
    /// * `force = true` redraws even when libmpv reports no new frame: use it
    ///   for the first frame after `new`, after resizing, or when repainting
    ///   a paused/overlay state. `force = false` returns `Some` only when a
    ///   new frame is available (or the target size changed) and `None`
    ///   otherwise, so a 60 Hz UI loop does not re-render the same frame.
    /// * Returns `None` for zero-sized targets, before any frame is decoded,
    ///   after `stop()`, or if libmpv reports a render error.
    ///
    /// CPU cost is per rendered frame (colour conversion + scaling +
    /// letterboxing in single-threaded mpv code); `force = false` relies on
    /// the update callback + `repaint` to render only at the video's frame
    /// rate. Blocks in `mpv_render_context_render` until the frame's display
    /// time when playing (this is what paces playback to the video fps).
    pub fn render_frame(&mut self, width: u32, height: u32, force: bool) -> Option<RgbaFrame> {
        if self.stopped || self.mpv.is_null() || self.render.is_null() {
            return None;
        }
        if width == 0 || height == 0 {
            return None;
        }
        self.drain_events();

        let (w, h) = clamp_render_size(width, height);
        let size_changed = w != self.last_width || h != self.last_height;
        // The callback sets this flag for every redraw request, including the
        // one raised immediately when it is installed; treat it as a cheap
        // wake-up hint and let `mpv_render_context_update` confirm a frame.
        let notified = self.update_flag.swap(false, Ordering::AcqRel);
        if !force && !size_changed && !notified && !self.frame_ready {
            return None;
        }
        let flags = unsafe { (self.lib.render_update)(self.render) };
        let was_ready = std::mem::take(&mut self.frame_ready);
        let new_frame = (flags & ffi::MPV_RENDER_UPDATE_FRAME) != 0 || was_ready;
        if !new_frame && !force && !size_changed {
            return None;
        }
        if !self.have_frame && !new_frame {
            // Never decoded a frame: `render` would only produce black.
            return None;
        }

        // Target surface: 64-byte-aligned pointer and stride, RGBA 4 bytes per
        // pixel exactly as the SW renderer expects for MPV_RENDER_PARAM_SW_FORMAT
        // = "rgba" (alpha is written as 255).
        let row_bytes = (w as usize) * 4;
        let stride = align_up(row_bytes, SW_ALIGN);
        let blocks = (stride * h as usize) / std::mem::size_of::<AlignedBlock>();
        if self.scratch.len() < blocks {
            self.scratch.resize(blocks, AlignedBlock([0u8; 64]));
        }
        let scratch_ptr: *mut c_void = self.scratch.as_mut_ptr().cast();
        let size: [c_int; 2] = [w as c_int, h as c_int];
        let stride_usize: usize = stride;
        let mut params = [
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_SW_SIZE,
                // Type: int[2] -> pointer to the two ints.
                data: size.as_ptr() as *mut c_void,
            },
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_SW_FORMAT,
                // Type: char* -> pointer to the NUL-terminated format name.
                data: c"rgba".as_ptr() as *mut c_void,
            },
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_SW_STRIDE,
                // Type: size_t* -> pointer to the stride value.
                data: &stride_usize as *const usize as *mut c_void,
            },
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_SW_POINTER,
                // Type: void* -> the pixel buffer address itself (NOT a pointer
                // to a pointer variable); mpv writes through `data` starting at
                // (0, 0). Passing `&scratch_ptr` here would make mpv scribble
                // over the caller's stack, so keep this as the raw address.
                data: scratch_ptr,
            },
            ffi::MpvRenderParam {
                type_: ffi::MPV_RENDER_PARAM_INVALID,
                data: null_mut(),
            },
        ];
        let rc = unsafe { (self.lib.render)(self.render, params.as_mut_ptr()) };
        if rc < 0 {
            // Keep `frame_ready` set so the next UI repaint retries.
            self.frame_ready = true;
            return None;
        }
        unsafe { (self.lib.render_report_swap)(self.render) };
        self.have_frame = true;
        self.last_width = w;
        self.last_height = h;

        // Copy the visible pixels into a packed (stride == width * 4) RGBA
        // buffer for `RgbaFrame`. When the width is a multiple of 16 the
        // aligned stride already equals `row_bytes`, so this is one memcpy.
        let total_bytes = row_bytes * h as usize;
        let mut rgba = Vec::with_capacity(total_bytes);
        let src = self.scratch.as_ptr() as *const u8;
        if stride == row_bytes {
            // SAFETY: `scratch` holds `stride * h` initialized bytes (>= total).
            rgba.extend_from_slice(unsafe { std::slice::from_raw_parts(src, total_bytes) });
        } else {
            for row in 0..h as usize {
                // SAFETY: row `row` starts at `row * stride`, and `stride >= row_bytes`.
                rgba.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(src.add(row * stride), row_bytes)
                });
            }
        }
        Some(RgbaFrame {
            width: w,
            height: h,
            rgba,
            delay_ms: 0,
        })
    }

    // ── playback controls ───────────────────────────────────────────────

    /// Start/resume playback. At end-of-file (keep-open) playback restarts
    /// from the beginning.
    pub fn play(&mut self) -> Result<(), MediaError> {
        self.ensure_active()?;
        if self.eof_reached() {
            self.seek_abs(0.0)?;
        }
        self.set_flag(c"pause", false)
    }

    /// Pause playback (the current frame stays visible).
    pub fn pause(&mut self) -> Result<(), MediaError> {
        self.ensure_active()?;
        self.set_flag(c"pause", true)
    }

    /// Toggle between playing and paused. Returns the new paused state
    /// (`true` = now paused, `false` = now playing). At end-of-file this
    /// restarts from the beginning and returns `false`.
    pub fn toggle_pause(&mut self) -> Result<bool, MediaError> {
        self.ensure_active()?;
        let mpv_paused = self.get_flag(c"pause").unwrap_or(true);
        let eof = self.eof_reached();
        if mpv_paused || eof {
            if eof {
                // keep-open leaves the player at the last frame; replay.
                self.seek_abs(0.0)?;
            }
            self.set_flag(c"pause", false)?;
            Ok(false)
        } else {
            self.set_flag(c"pause", true)?;
            Ok(true)
        }
    }

    /// Seek to an absolute position in seconds (`0.0 ..= duration`).
    ///
    /// Uses `mpv_command` with an argv array (`seek <seconds> absolute+exact`)
    /// — no shell, and exact seeking so `position()` lands at the requested
    /// time even for keyframe-only formats. Works while paused (the UI can
    /// then call `render_frame(w, h, true)` to show the new frame).
    pub fn seek_abs(&mut self, secs: f64) -> Result<(), MediaError> {
        self.ensure_active()?;
        if !secs.is_finite() {
            return Err(MediaError::new(format!(
                "Seek target must be a finite number of seconds, got {secs}."
            )));
        }
        let duration = self.duration();
        let target = if duration > 0.0 {
            secs.clamp(0.0, duration)
        } else {
            secs.max(0.0)
        };
        let target_c = CString::new(format!("{target:.3}"))
            .map_err(|_| MediaError::new("Could not format the seek target."))?;
        let args = [
            c"seek".as_ptr(),
            target_c.as_ptr(),
            c"absolute+exact".as_ptr(),
            std::ptr::null(),
        ];
        let rc = unsafe { (self.lib.command)(self.mpv, args.as_ptr()) };
        if rc < 0 {
            return Err(MediaError::new(format!(
                "libmpv could not seek to {target:.3}s: {}",
                self.lib.error_text(rc)
            )));
        }
        Ok(())
    }

    /// Current playback position in seconds, polled from mpv's `time-pos`
    /// property. Returns `0.0` before the first frame, after `stop()`, or
    /// when mpv cannot report a position.
    pub fn position(&self) -> f64 {
        if self.stopped || self.mpv.is_null() {
            return 0.0;
        }
        self.get_double(c"time-pos")
            .filter(|pos| pos.is_finite() && *pos >= 0.0)
            .unwrap_or(0.0)
    }

    /// Media duration in seconds, polled from mpv's `duration` property.
    /// Returns `0.0` when unknown (e.g. before loading / after `stop()`).
    pub fn duration(&self) -> f64 {
        if self.stopped || self.mpv.is_null() {
            return 0.0;
        }
        self.get_double(c"duration")
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .unwrap_or(0.0)
    }

    /// Whether playback is paused. Starts `true`. Also reports `true` at
    /// end-of-file (`keep-open=yes` holds the last frame; `play()` /
    /// `toggle_pause()` then restart from the beginning) and after `stop()`,
    /// so the UI's play/pause button stays consistent.
    pub fn paused(&self) -> bool {
        if self.stopped || self.mpv.is_null() {
            return true;
        }
        let pause = self.get_flag(c"pause").unwrap_or(true);
        if pause {
            return true;
        }
        self.eof_reached()
    }

    /// Whether playback reached the end of the file and is being held on the
    /// last frame by `keep-open=yes`.
    pub fn eof_reached(&self) -> bool {
        if self.stopped || self.mpv.is_null() {
            return false;
        }
        self.get_flag(c"eof-reached").unwrap_or(false)
    }

    /// Set volume as a percentage, clamped to `0.0 ..= 100.0` (mpv's
    /// `volume-max` is pinned to 100). Non-finite values are rejected.
    /// Does not change mute or the system's default audio sink.
    pub fn set_volume(&mut self, v: f32) -> Result<(), MediaError> {
        self.ensure_active()?;
        if !v.is_finite() {
            return Err(MediaError::new(format!(
                "Volume must be a finite number between 0 and 100, got {v}."
            )));
        }
        let clamped = v.clamp(0.0, 100.0);
        let mut value = clamped as f64;
        let rc = unsafe {
            (self.lib.set_property)(
                self.mpv,
                c"volume".as_ptr(),
                ffi::MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        };
        if rc < 0 {
            return Err(MediaError::new(format!(
                "libmpv could not set volume to {clamped:.0}%: {}",
                self.lib.error_text(rc)
            )));
        }
        self.cached_volume.set(clamped);
        Ok(())
    }

    /// Current volume percentage, clamped to `0.0 ..= 100.0`, polled from
    /// mpv's `volume` property (falls back to the last set value).
    pub fn volume(&self) -> f32 {
        let value = if self.stopped || self.mpv.is_null() {
            self.cached_volume.get()
        } else {
            self.get_double(c"volume")
                .map(|v| v as f32)
                .unwrap_or_else(|| self.cached_volume.get())
        };
        if value.is_finite() {
            value.clamp(0.0, 100.0)
        } else {
            self.cached_volume.get().clamp(0.0, 100.0)
        }
    }

    /// Stop playback and unload the file. Idempotent. After this, playback
    /// controls return actionable errors and `render_frame` returns `None`;
    /// drop the player to release the libmpv core.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.frame_ready = false;
        if !self.mpv.is_null() {
            let args = [c"stop".as_ptr(), std::ptr::null()];
            unsafe {
                let _ = (self.lib.command)(self.mpv, args.as_ptr());
            }
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        unsafe {
            // Order required by libmpv: clear the update callback, free the
            // render context, then terminate the core; only afterwards release
            // the callback context (so an in-flight callback can still read
            // its atomics safely).
            if !self.render.is_null() {
                (self.lib.render_set_update_callback)(self.render, None, null_mut());
                (self.lib.render_free)(self.render);
                self.render = null_mut();
            }
            if !self.mpv.is_null() {
                (self.lib.terminate_destroy)(self.mpv);
                self.mpv = null_mut();
            }
            if !self.callback_ctx.is_null() {
                drop(Box::from_raw(self.callback_ctx));
                self.callback_ctx = null_mut();
            }
        }
    }
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
    use std::sync::Once;

    static TEMP_SEQ: AtomicU32 = AtomicU32::new(0);

    /// Self-cleaning temp directory under `/tmp/xyrion-media-video-*`.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xyrion-media-video-{}-{}-{}",
                std::process::id(),
                tag,
                TEMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Make sure every player created by the test suite uses `ao=null`.
    fn silent_env() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            std::env::set_var("XYRION_MEDIA_SILENT", "1");
        });
    }

    fn tool_available(program: &str, args: &[&str]) -> bool {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn ffmpeg_available() -> bool {
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| tool_available("ffmpeg", &["-version"]))
    }

    fn ffprobe_available() -> bool {
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| tool_available("ffprobe", &["-version"]))
    }

    fn ffmpegthumbnailer_available() -> bool {
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| tool_available("ffmpegthumbnailer", &["-version"]))
    }

    fn libx264_available() -> bool {
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| {
            Command::new("ffmpeg")
                .args(["-hide_banner", "-encoders"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).contains("libx264"))
                .unwrap_or(false)
        })
    }

    /// Generate `w`x`h` H.264 MP4 test pattern + sine audio, with a title tag.
    fn make_test_video(dir: &Path, w: u32, h: u32, secs: f64, title: &str) -> Option<PathBuf> {
        if !ffmpeg_available() {
            return None;
        }
        let path = dir.join(format!("pattern-{w}x{h}-{secs}s.mp4"));
        let video_src = format!("testsrc2=size={w}x{h}:rate=30:duration={secs}");
        let audio_src = format!("sine=frequency=440:sample_rate=48000:duration={secs}");
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            &video_src,
            "-f",
            "lavfi",
            "-i",
            &audio_src,
        ]);
        if libx264_available() {
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ]);
        } else {
            cmd.args(["-c:v", "mpeg4", "-q:v", "4", "-pix_fmt", "yuv420p"]);
        }
        cmd.args([
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-shortest",
            "-metadata",
            &format!("title={title}"),
            "-movflags",
            "+faststart",
        ])
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        let output = cmd.output().ok()?;
        if output.status.success() && path.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            Some(path)
        } else {
            eprintln!(
                "fixture generation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            None
        }
    }

    /// Audio-only MP4 (no video track) for the "reject audio-only" path.
    fn make_audio_only(dir: &Path) -> Option<PathBuf> {
        if !ffmpeg_available() {
            return None;
        }
        let path = dir.join("audio-only.mp4");
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
            ])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .ok()?;
        if output.status.success() {
            Some(path)
        } else {
            None
        }
    }

    #[derive(Debug)]
    struct FrameStats {
        mean: f64,
        variance: f64,
        non_black_fraction: f64,
    }

    /// Luminance mean/variance over RGB plus the fraction of pixels that are
    /// not (nearly) black. Used to prove a rendered frame contains real image
    /// content rather than an empty/black/garbage buffer.
    fn frame_stats(frame: &RgbaFrame) -> FrameStats {
        let mut sum = 0.0f64;
        let mut sum_sq = 0.0f64;
        let mut pixels = 0u64;
        let mut lit = 0u64;
        for px in frame.rgba.chunks_exact(4) {
            let lum = (px[0] as f64 + px[1] as f64 + px[2] as f64) / 3.0;
            sum += lum;
            sum_sq += lum * lum;
            pixels += 1;
            if px[0] as u32 + px[1] as u32 + px[2] as u32 > 24 {
                lit += 1;
            }
        }
        if pixels == 0 {
            return FrameStats {
                mean: 0.0,
                variance: 0.0,
                non_black_fraction: 0.0,
            };
        }
        let mean = sum / pixels as f64;
        FrameStats {
            mean,
            variance: (sum_sq / pixels as f64 - mean * mean).max(0.0),
            non_black_fraction: lit as f64 / pixels as f64,
        }
    }

    /// Assert a frame is exactly `w`x`h` RGBA with real (non-black, varied)
    /// pixel content.
    fn assert_live_frame(frame: &RgbaFrame, w: u32, h: u32, what: &str) {
        assert_eq!((frame.width, frame.height), (w, h), "{what}: dimensions");
        assert_eq!(
            frame.rgba.len(),
            (w as usize) * (h as usize) * 4,
            "{what}: RGBA byte length"
        );
        assert_eq!(frame.delay_ms, 0, "{what}: video frames have no delay");
        let stats = frame_stats(frame);
        assert!(
            stats.variance > 100.0,
            "{what}: expected varied image content, got mean={:.1} variance={:.1} lit={:.2}",
            stats.mean,
            stats.variance,
            stats.non_black_fraction
        );
        assert!(
            stats.non_black_fraction > 0.10,
            "{what}: expected non-black pixels, got {:.2}% (mean {:.1}, variance {:.1})",
            stats.non_black_fraction * 100.0,
            stats.mean,
            stats.variance
        );
        assert!(
            frame.rgba.iter().any(|&byte| byte != 0),
            "{what}: frame buffer is all zero bytes"
        );
    }

    /// Sample the process CPU time (user + system, in seconds) from
    /// `/proc/self/stat` (Linux `USER_HZ` is 100 on every mainstream config).
    fn proc_cpu_seconds() -> f64 {
        #[cfg(target_os = "linux")]
        {
            if let Ok(stat) = fs::read_to_string("/proc/self/stat") {
                if let Some(end_comm) = stat.rfind(')') {
                    let rest = &stat[end_comm + 1..];
                    let fields: Vec<&str> = rest.split_whitespace().collect();
                    // After `(comm)`: state(3) ... utime(14) stime(15).
                    if fields.len() > 12 {
                        let utime: f64 = fields[11].parse().unwrap_or(0.0);
                        let stime: f64 = fields[12].parse().unwrap_or(0.0);
                        return (utime + stime) / 100.0;
                    }
                }
            }
            0.0
        }
        #[cfg(not(target_os = "linux"))]
        {
            0.0
        }
    }

    // ── pure helpers ────────────────────────────────────────────────────

    #[test]
    fn fallback_player_command_is_shell_safe() {
        let path = Path::new("/tmp/my video's; rm -rf $(x).mp4");
        let (program, args) = fallback_player_command(path);
        assert_eq!(program, "mpv");
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "--force-window=yes");
        assert_eq!(args[1], "--");
        assert_eq!(args[2], path.to_string_lossy());
        // The whole path is one argv entry after `--`; invoking through
        // std::process::Command never involves a shell.
        let mut cmd = Command::new(&program);
        cmd.args(&args);
        assert_eq!(cmd.get_args().count(), 3);
    }

    #[test]
    fn render_size_cap_preserves_aspect_and_alignment_helpers() {
        // Small targets pass through unchanged.
        assert_eq!(clamp_render_size(640, 360), (640, 360));
        assert_eq!(clamp_render_size(1280, 720), (1280, 720));
        assert_eq!(clamp_render_size(320, 180), (320, 180));
        // 1080p/4K 16:9 targets cap at 1280x720.
        assert_eq!(clamp_render_size(1920, 1080), (1280, 720));
        assert_eq!(clamp_render_size(3840, 2160), (1280, 720));
        // 4:3 4000x3000 fits inside 1280x720 as 960x720 (height-limited).
        assert_eq!(clamp_render_size(4000, 3000), (960, 720));
        // Square target is height-limited to 720x720.
        assert_eq!(clamp_render_size(800, 800), (720, 720));
        // Degenerate zero target is clamped to 1x1 (render_frame rejects 0
        // before reaching here).
        assert_eq!(clamp_render_size(0, 0), (1, 1));

        assert_eq!(align_up(1200, 64), 1216);
        assert_eq!(align_up(1280, 64), 1280);
        assert_eq!(align_up(2560, 64), 2560);
        assert_eq!(align_up(64, 64), 64);
        assert_eq!(align_up(1, 64), 64);
    }

    #[test]
    fn silent_env_flag_parsing() {
        assert!(!env_flag_enabled(None));
        assert!(!env_flag_enabled(Some("")));
        assert!(!env_flag_enabled(Some("0")));
        assert!(!env_flag_enabled(Some("false")));
        assert!(!env_flag_enabled(Some("NO")));
        assert!(!env_flag_enabled(Some("off")));
        assert!(env_flag_enabled(Some("1")));
        assert!(env_flag_enabled(Some("true")));
        assert!(env_flag_enabled(Some("YES")));
        assert!(env_flag_enabled(Some("on")));
        assert!(env_flag_enabled(Some("silent")));
    }

    #[test]
    fn video_format_classification_covers_containers() {
        // MP4 vs MOV share ffprobe's format_name; ext/major_brand decide.
        assert_eq!(
            classify_video_format("mov,mp4,m4a,3gp,3g2,mj2", "isom", "mp4", "QuickTime / MOV"),
            ("MP4".to_string(), "video/mp4".to_string())
        );
        assert_eq!(
            classify_video_format("mov,mp4,m4a,3gp,3g2,mj2", "qt  ", "mov", "QuickTime / MOV"),
            ("MOV".to_string(), "video/quicktime".to_string())
        );
        assert_eq!(
            classify_video_format("mov,mp4,m4a,3gp,3g2,mj2", "qt  ", "mp4", "QuickTime / MOV").0,
            "MOV"
        );
        // MKV and WebM share `matroska,webm`; extension decides.
        assert_eq!(
            classify_video_format("matroska,webm", "", "webm", "Matroska / WebM"),
            ("WebM".to_string(), "video/webm".to_string())
        );
        assert_eq!(
            classify_video_format("matroska,webm", "", "mkv", "Matroska / WebM"),
            ("MKV".to_string(), "video/x-matroska".to_string())
        );
        // A Matroska file mislabeled `.mp4` is reported by content (MKV), so
        // the info bar can flag the extension mismatch.
        assert_eq!(
            classify_video_format("matroska,webm", "", "mp4", "Matroska / WebM").0,
            "MKV"
        );
        assert_eq!(
            classify_video_format("avi", "", "avi", "AVI (Audio Video Interleaved)").0,
            "AVI"
        );
        assert_eq!(
            classify_video_format("flv", "", "flv", "FLV (Flash Video)").0,
            "FLV"
        );
        assert_eq!(
            classify_video_format("mpegts", "", "ts", "MPEG-TS (MPEG-2 Transport Stream)").0,
            "MPEG-TS"
        );
        assert_eq!(
            classify_video_format("", "", "mp4", "").0,
            "MP4",
            "fallback to extension when ffprobe reports no container"
        );
        assert_eq!(
            classify_video_format("", "", "bin", "Some Container").0,
            "Some Container"
        );
    }

    #[test]
    fn probe_json_extracts_streams_rotation_and_titles() {
        let root: Value = serde_json::from_str(
            r#"{
                "streams": [
                    {"codec_type": "audio", "codec_name": "aac"},
                    {"codec_type": "video", "width": 1920, "height": 1080,
                     "duration": "12.500000",
                     "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}],
                     "tags": {"title": "Stream title"}}
                ],
                "format": {
                    "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                    "format_long_name": "QuickTime / MOV",
                    "duration": "12.500000",
                    "tags": {"major_brand": "isom", "title": "Format title"}
                }
            }"#,
        )
        .expect("valid fixture JSON");
        let probe = video_probe_from_json(Path::new("/tmp/clip.mp4"), &root).expect("probe");
        assert_eq!(probe.format, "MP4");
        assert_eq!(probe.mime, "video/mp4");
        assert_eq!(probe.width, Some(1080), "rotation swaps display dimensions");
        assert_eq!(probe.height, Some(1920));
        assert_eq!(probe.duration_s, Some(12.5));
        assert!(probe.has_audio);
        assert_eq!(probe.title.as_deref(), Some("Format title"));

        let no_format_title = video_probe_from_json(
            Path::new("/tmp/clip.webm"),
            &serde_json::json!({
                "streams": [{"codec_type": "video", "width": 640, "height": 360,
                             "tags": {"title": "Stream only"}}],
                "format": {"format_name": "matroska,webm", "format_long_name": "Matroska / WebM"}
            }),
        )
        .expect("probe");
        assert_eq!(no_format_title.format, "WebM");
        assert_eq!(no_format_title.mime, "video/webm");
        assert_eq!(no_format_title.duration_s, None);
        assert!(!no_format_title.has_audio);
        assert_eq!(no_format_title.title.as_deref(), Some("Stream only"));

        // No streams and no container: actionable error instead of a default.
        let err = video_probe_from_json(Path::new("/tmp/empty.mp4"), &serde_json::json!({}))
            .expect_err("empty ffprobe output must fail");
        assert!(err.message.contains("no media streams"), "{}", err.message);
    }

    #[test]
    fn probe_missing_file_is_actionable() {
        let dir = TempDir::new("probe-missing");
        let err = probe_file(&dir.path().join("nope.mp4")).expect_err("missing file must fail");
        assert!(
            err.message.contains("File not found"),
            "unexpected error: {}",
            err.message
        );
        let err = probe_file(dir.path()).expect_err("directory must fail");
        assert!(
            err.message.contains("Not a regular file"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn probe_rejects_corrupt_file() {
        let dir = TempDir::new("probe-corrupt");
        let path = dir.path().join("corrupt.mp4");
        fs::write(
            &path,
            b"this is definitely not a video container at all.............",
        )
        .unwrap();
        let err = probe_file(&path).expect_err("corrupt file must fail");
        if ffprobe_available() {
            assert!(
                err.message.contains("Could not read video metadata"),
                "unexpected error: {}",
                err.message
            );
            assert!(
                err.message.contains("external player"),
                "error should suggest the fallback: {}",
                err.message
            );
        } else {
            assert!(
                err.message.contains("ffprobe"),
                "missing-ffprobe error should mention ffprobe: {}",
                err.message
            );
        }
    }

    #[test]
    fn probe_generated_mp4_reads_metadata() {
        if !ffmpeg_available() || !ffprobe_available() {
            eprintln!("skipping probe_generated_mp4_reads_metadata: ffmpeg/ffprobe not installed");
            return;
        }
        let dir = TempDir::new("probe");
        let Some(path) = make_test_video(dir.path(), 640, 360, 6.0, "Xyrion Test Pattern") else {
            eprintln!("skipping probe_generated_mp4_reads_metadata: could not generate fixture");
            return;
        };
        let probe = probe_file(&path).expect("probe generated mp4");
        assert_eq!(probe.format, "MP4", "container label");
        assert_eq!(probe.mime, "video/mp4");
        assert_eq!(probe.width, Some(640));
        assert_eq!(probe.height, Some(360));
        assert!(probe.has_audio, "fixture has a sine audio track");
        let duration = probe.duration_s.expect("duration present");
        assert!(
            (duration - 6.0).abs() < 0.5,
            "duration should be ~6s, got {duration}"
        );
        assert_eq!(
            probe.title.as_deref(),
            Some("Xyrion Test Pattern"),
            "title tag should be read from the container metadata"
        );
    }

    // ── thumbnails ──────────────────────────────────────────────────────

    #[test]
    fn decode_thumbnail_png_rejects_garbage() {
        let err = decode_thumbnail_png(b"not a png at all", 320)
            .err()
            .expect("garbage PNG bytes must fail");
        assert!(
            err.message.contains("thumbnail"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn thumbnail_missing_file_is_actionable() {
        let dir = TempDir::new("thumb-missing");
        let err = thumbnail_file(&dir.path().join("nope.mp4"), 320)
            .err()
            .expect("missing file must fail");
        assert!(
            err.message.contains("File not found"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn thumbnail_extracts_frame_and_respects_max_width() {
        if !ffmpeg_available() {
            eprintln!("skipping thumbnail_extracts_frame: ffmpeg not installed");
            return;
        }
        let dir = TempDir::new("thumb");
        let Some(path) = make_test_video(dir.path(), 640, 360, 6.0, "Xyrion Thumb") else {
            eprintln!("skipping thumbnail_extracts_frame: could not generate fixture");
            return;
        };
        // 320px poster: ffmpeg's `scale='min(320,iw)':-2` yields 320x180.
        let data = thumbnail_file(&path, 320).expect("thumbnail at 320px");
        assert_eq!(data.format, "PNG");
        assert_eq!(data.frames.len(), 1, "poster is a single frame");
        assert!(!data.is_animated());
        let frame = &data.frames[0];
        assert_eq!((frame.width, frame.height), (320, 180));
        assert_eq!(data.width(), 320);
        assert_eq!(data.height(), 180);
        assert_eq!(frame.delay_ms, 0);
        assert_live_frame(frame, 320, 180, "320px poster");

        // max_w larger than the source must not upscale: 640x360 is kept.
        let native = thumbnail_file(&path, 4000).expect("thumbnail at 4000px");
        assert_eq!(native.frames.len(), 1);
        assert_eq!(
            (native.frames[0].width, native.frames[0].height),
            (640, 360)
        );
        assert_live_frame(&native.frames[0], 640, 360, "native 640px poster");

        // max_w = 0 falls back to the 640px default (still no upscale).
        let defaulted = thumbnail_file(&path, 0).expect("thumbnail with default width");
        assert_eq!(
            (defaulted.frames[0].width, defaulted.frames[0].height),
            (640, 360)
        );
    }

    #[test]
    fn thumbnail_ffmpegthumbnailer_fallback_extracts_frame() {
        if !ffmpeg_available() || !ffmpegthumbnailer_available() {
            eprintln!(
                "skipping thumbnail_ffmpegthumbnailer_fallback: ffmpeg/ffmpegthumbnailer missing"
            );
            return;
        }
        let dir = TempDir::new("thumb-fallback");
        let Some(path) = make_test_video(dir.path(), 640, 360, 6.0, "Xyrion Fallback") else {
            eprintln!("skipping thumbnail_ffmpegthumbnailer_fallback: no fixture");
            return;
        };
        // Directly exercise the fallback path used when ffmpeg is unavailable.
        let data = thumbnail_via_ffmpegthumbnailer(&path, 320).expect("ffmpegthumbnailer poster");
        assert_eq!(data.frames.len(), 1);
        let frame = &data.frames[0];
        assert!(
            frame.width <= 320 && frame.width > 0,
            "width {}",
            frame.width
        );
        assert!(
            frame.height <= 320 && frame.height > 0,
            "height {}",
            frame.height
        );
        assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
        let stats = frame_stats(frame);
        assert!(
            stats.variance > 100.0 && stats.non_black_fraction > 0.10,
            "fallback poster should contain real image content: mean={:.1} variance={:.1}",
            stats.mean,
            stats.variance
        );
        // The temporary PNG must be cleaned up.
        let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with(&format!("xyrion-video-thumb-{}-", std::process::id()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "ffmpegthumbnailer temp files left behind: {leftovers:?}"
        );
    }

    // ── MpvPlayer: error paths (no libmpv needed for missing file) ──────

    #[test]
    fn mpv_player_missing_file_is_actionable() {
        let dir = TempDir::new("mpv-missing");
        let err = match MpvPlayer::new(&dir.path().join("nope.mp4"), None) {
            Ok(_) => panic!("missing file must not create a player"),
            Err(err) => err,
        };
        assert!(
            err.message.contains("File not found"),
            "unexpected error: {}",
            err.message
        );
    }

    // ── MpvPlayer: real embedded playback ───────────────────────────────

    #[test]
    fn mpv_player_corrupt_and_audio_only_files_fail_with_actionable_errors() {
        if !libmpv_available() {
            eprintln!("skipping mpv error-path test: libmpv not available");
            return;
        }
        if !ffmpeg_available() {
            eprintln!("skipping mpv error-path test: ffmpeg not available");
            return;
        }
        silent_env();
        let dir = TempDir::new("mpv-errors");

        let garbage = dir.path().join("garbage.mp4");
        fs::write(
            &garbage,
            b"this is definitely not an mp4 file - just some arbitrary bytes to confuse the demuxer",
        )
        .unwrap();
        let started = Instant::now();
        let err = match MpvPlayer::new(&garbage, None) {
            Ok(_) => panic!("garbage file must not open"),
            Err(err) => err,
        };
        assert!(
            err.message.contains("Could not open video"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            err.message.contains("external player"),
            "error should suggest the fallback: {}",
            err.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "corrupt file should fail fast, took {:?}",
            started.elapsed()
        );

        let Some(audio) = make_audio_only(dir.path()) else {
            eprintln!("skipping audio-only assertion: could not generate fixture");
            return;
        };
        let started = Instant::now();
        let err = match MpvPlayer::new(&audio, None) {
            Ok(_) => panic!("audio-only file must be rejected by the video player"),
            Err(err) => err,
        };
        assert!(
            err.message.contains("no video track"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "audio-only detection should be fast, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn mpv_player_rejects_non_utf8_path() {
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let dir = TempDir::new("non-utf8");
            // A valid file whose name is not valid UTF-8: libmpv only accepts
            // UTF-8 strings, so the player must refuse with a clear message
            // instead of lossily converting the path and opening the wrong
            // file (or crashing).
            let name = OsString::from_vec(vec![
                b'c', b'l', b'i', b'p', b'-', 0xff, 0xfe, b'.', b'm', b'p', b'4',
            ]);
            let weird = dir.path().join(name);
            fs::write(&weird, b"not a real video").unwrap();
            let err = match MpvPlayer::new(&weird, None) {
                Ok(_) => panic!("non-UTF-8 path must be rejected"),
                Err(err) => err,
            };
            assert!(
                err.message.contains("not valid UTF-8"),
                "unexpected error: {}",
                err.message
            );
            assert!(
                err.message.contains("external player"),
                "error should suggest the fallback: {}",
                err.message
            );
        }
    }

    #[test]
    fn mpv_player_handles_utf8_and_shell_metacharacters_in_path() {
        if !libmpv_available() {
            eprintln!("skipping utf8-path test: libmpv not available");
            return;
        }
        if !ffmpeg_available() {
            eprintln!("skipping utf8-path test: ffmpeg not available");
            return;
        }
        silent_env();
        let dir = TempDir::new("utf8-path");
        let Some(base) = make_test_video(dir.path(), 640, 360, 1.5, "Xyrion UTF-8 Path") else {
            eprintln!("skipping utf8-path test: could not generate fixture");
            return;
        };
        // Quotes, `$()`, a semicolon and non-ASCII text: passed as one argv
        // entry to ffprobe/ffmpeg and as one UTF-8 CString argument to mpv's
        // `loadfile` — no shell is ever involved, so none of this is special.
        let weird = dir
            .path()
            .join("clip 'single' \"double\" $(echo nope) ; ünïcode 日本語.mp4");
        fs::rename(&base, &weird).expect("rename fixture to a hostile name");

        if ffprobe_available() {
            let probe = probe_file(&weird).expect("probe file with spaces/UTF-8/metacharacters");
            assert_eq!(probe.format, "MP4");
            assert_eq!(probe.width, Some(640));
            assert_eq!(probe.height, Some(360));
            let thumb = thumbnail_file(&weird, 320).expect("thumbnail of hostile-named file");
            assert_eq!((thumb.frames[0].width, thumb.frames[0].height), (320, 180));
        }

        let mut player = MpvPlayer::new(&weird, None)
            .unwrap_or_else(|err| panic!("MpvPlayer::new failed on hostile path: {}", err.message));
        let frame = player
            .render_frame(640, 360, true)
            .expect("first frame of hostile-named file");
        assert_live_frame(&frame, 640, 360, "hostile-named file first frame");
        assert!(player.paused());
        player.stop();
        drop(player);
    }

    #[test]
    fn mpv_player_start_paused_first_frame_play_pause_seek_volume() {
        if !libmpv_available() {
            eprintln!("skipping embedded playback test: libmpv not available");
            return;
        }
        if !ffmpeg_available() {
            eprintln!("skipping embedded playback test: ffmpeg not available");
            return;
        }
        silent_env();
        let dir = TempDir::new("playback");
        let Some(path) = make_test_video(dir.path(), 640, 360, 6.0, "Xyrion Playback") else {
            eprintln!("skipping embedded playback test: could not generate fixture");
            return;
        };

        // Also exercises the optional egui repaint path from the update
        // callback (a bare Context is enough; request_repaint is thread-safe).
        let mut player = MpvPlayer::new(&path, Some(egui::Context::default()))
            .unwrap_or_else(|err| panic!("MpvPlayer::new failed: {}", err.message));

        // ── starts paused at t=0 ────────────────────────────────────────
        assert!(player.paused(), "player must start paused");
        assert!(!player.eof_reached(), "must not start at EOF");
        let start_pos = player.position();
        assert!(
            (0.0..0.75).contains(&start_pos),
            "player should start near t=0, got {start_pos:.3}"
        );
        let duration = player.duration();
        assert!(
            (duration - 6.0).abs() < 0.6,
            "duration should be ~6s, got {duration:.3}"
        );
        let initial_volume = player.volume();
        assert!(
            (initial_volume - 100.0).abs() < 2.0,
            "default volume should be 100, got {initial_volume:.1}"
        );

        // ── first frame (force render) is real RGBA content ─────────────
        let first = player
            .render_frame(640, 360, true)
            .expect("first render_frame(640, 360, true) must return the initial frame");
        assert_live_frame(&first, 640, 360, "first frame");
        assert!(
            player.paused(),
            "rendering the first frame must not start playback"
        );

        // ── play: position advances, frames are produced ────────────────
        player.play().expect("play()");
        let play_started = Instant::now();
        let mut rendered = 0usize;
        let mut pos_playing = start_pos;
        while play_started.elapsed() < Duration::from_millis(3000) {
            if player.render_frame(640, 360, false).is_some() {
                rendered += 1;
            }
            pos_playing = player.position();
            if pos_playing >= start_pos + 0.8 {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        let play_elapsed = play_started.elapsed();
        assert!(
            pos_playing > start_pos + 0.5,
            "position must advance while playing: {start_pos:.3} -> {pos_playing:.3} after {play_elapsed:?}"
        );
        assert!(
            rendered >= 3,
            "expected rendered frames while playing, got {rendered} (pos {pos_playing:.3})"
        );
        assert!(
            !player.paused(),
            "player must not report paused while playing (pos {pos_playing:.3}, eof {})",
            player.eof_reached()
        );

        // ── pause: position freezes ─────────────────────────────────────
        player.pause().expect("pause()");
        assert!(player.paused(), "pause() must make paused() true");
        let paused_pos = player.position();
        let pause_started = Instant::now();
        while pause_started.elapsed() < Duration::from_millis(350) {
            let _ = player.render_frame(640, 360, false);
            std::thread::sleep(Duration::from_millis(8));
        }
        let after_pause = player.position();
        assert!(
            (after_pause - paused_pos).abs() < 0.2,
            "position must not advance while paused: {paused_pos:.3} -> {after_pause:.3}"
        );
        assert!(player.paused(), "paused() must stay true after pausing");

        // ── seek_abs(3.0) while paused ──────────────────────────────────
        player.seek_abs(3.0).expect("seek_abs(3.0)");
        let seek_started = Instant::now();
        let mut landed = -1.0f64;
        let mut seek_frames = 0usize;
        while seek_started.elapsed() < Duration::from_millis(2500) {
            if player.render_frame(640, 360, false).is_some() {
                seek_frames += 1;
            }
            let pos = player.position();
            if (pos - 3.0).abs() < 0.35 {
                landed = pos;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            landed >= 0.0,
            "seek_abs(3.0) did not land near 3.0s (position {:.3}, frames {seek_frames})",
            player.position()
        );
        assert!(
            (landed - 3.0).abs() < 0.35,
            "seek landed at {landed:.3}s instead of ~3.0s"
        );
        assert!(
            player.paused(),
            "seeking while paused must not start playback"
        );
        // The frame at the seek target is renderable and contains image data.
        let seek_frame = player
            .render_frame(640, 360, true)
            .expect("frame after seek_abs(3.0)");
        assert_live_frame(&seek_frame, 640, 360, "frame after seek");

        // ── toggle_pause: play from the seek position, then pause again ─
        let now_paused = player.toggle_pause().expect("toggle_pause() -> play");
        assert!(!now_paused, "toggle_pause() should return false (playing)");
        let resume_pos = player.position();
        let resume_started = Instant::now();
        while resume_started.elapsed() < Duration::from_millis(2000) {
            let _ = player.render_frame(640, 360, false);
            if player.position() >= resume_pos + 0.45 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let after_resume = player.position();
        assert!(
            after_resume > resume_pos + 0.25,
            "position must advance after toggle to play: {resume_pos:.3} -> {after_resume:.3}"
        );
        let now_paused = player.toggle_pause().expect("toggle_pause() -> pause");
        assert!(now_paused, "toggle_pause() should return true (paused)");
        assert!(player.paused(), "paused() must be true after toggle pause");

        // ── volume: set/get round-trip + clamping ───────────────────────
        player.set_volume(42.0).expect("set_volume(42)");
        let volume = player.volume();
        assert!(
            (volume - 42.0).abs() < 1.0,
            "volume round-trip failed: set 42, got {volume}"
        );
        player.set_volume(250.0).expect("set_volume(250) clamps");
        let high = player.volume();
        assert!(
            (99.0..=100.0).contains(&high),
            "volume should clamp to 100, got {high}"
        );
        player.set_volume(-10.0).expect("set_volume(-10) clamps");
        let low = player.volume();
        assert!(low <= 0.5, "volume should clamp to 0, got {low}");
        player.set_volume(73.5).expect("set_volume(73.5)");
        let mid = player.volume();
        assert!(
            (mid - 73.5).abs() < 1.0,
            "volume round-trip failed: set 73.5, got {mid}"
        );
        assert!(
            player.set_volume(f32::NAN).is_err(),
            "non-finite volume must be rejected"
        );
        player.set_volume(100.0).expect("restore volume");

        // ── resize handling, padding, clamping, zero targets ────────────
        // Smaller target: returns the requested size.
        let small = player
            .render_frame(320, 180, true)
            .expect("resized frame 320x180");
        assert_live_frame(&small, 320, 180, "resized 320x180");
        // 16:9 target with non-64-aligned row (300*4 = 1200 -> stride 1216)
        // exercises the per-row copy out of the padded scratch surface.
        let padded = player
            .render_frame(300, 200, true)
            .expect("padded-stride frame 300x200");
        assert_live_frame(&padded, 300, 200, "padded-stride 300x200");
        // 4K request is capped to 1280x720.
        let capped = player
            .render_frame(3840, 2160, true)
            .expect("capped 1280x720 frame");
        assert_live_frame(&capped, 1280, 720, "capped 1280x720");
        // 4:3 request fits inside the 1280x720 cap as 960x720.
        let tall = player
            .render_frame(4000, 3000, true)
            .expect("capped 4:3 frame");
        assert_live_frame(&tall, 960, 720, "capped 960x720");
        // Zero-sized targets are ignored (no mpv call, no panic).
        assert!(player.render_frame(0, 360, true).is_none());
        assert!(player.render_frame(640, 0, true).is_none());
        assert!(player.render_frame(0, 0, false).is_none());

        // ── stop: terminal, idempotent, no render afterwards ────────────
        player.stop();
        assert!(
            player.render_frame(640, 360, true).is_none(),
            "render_frame after stop() must return None"
        );
        assert!(player.paused(), "paused() must be true after stop()");
        assert_eq!(player.position(), 0.0, "position() after stop()");
        assert_eq!(player.duration(), 0.0, "duration() after stop()");
        assert!(
            player.play().is_err(),
            "play() after stop() must return an actionable error"
        );
        assert!(
            player.toggle_pause().is_err(),
            "toggle_pause() after stop() must return an actionable error"
        );
        player.stop(); // idempotent
        drop(player); // Drop clears callback, frees render ctx, terminates mpv
    }

    #[test]
    fn mpv_player_eof_keeps_last_frame_and_restarts() {
        if !libmpv_available() {
            eprintln!("skipping EOF test: libmpv not available");
            return;
        }
        if !ffmpeg_available() {
            eprintln!("skipping EOF test: ffmpeg not available");
            return;
        }
        silent_env();
        let dir = TempDir::new("eof");
        let Some(path) = make_test_video(dir.path(), 640, 360, 1.5, "Xyrion EOF") else {
            eprintln!("skipping EOF test: could not generate fixture");
            return;
        };
        let mut player = MpvPlayer::new(&path, None)
            .unwrap_or_else(|err| panic!("MpvPlayer::new failed: {}", err.message));
        let first = player
            .render_frame(640, 360, true)
            .expect("first frame of short clip");
        assert_live_frame(&first, 640, 360, "short clip first frame");
        assert!(player.paused());
        let duration = player.duration();
        assert!(
            (duration - 1.5).abs() < 0.5,
            "short clip duration should be ~1.5s, got {duration:.3}"
        );

        // Play from 1.1s and wait for keep-open EOF.
        player.seek_abs(1.1).expect("seek near end");
        player.play().expect("play from 1.1s");
        let started = Instant::now();
        let mut rendered = 0usize;
        while started.elapsed() < Duration::from_millis(4000) {
            if player.render_frame(640, 360, false).is_some() {
                rendered += 1;
            }
            if player.paused() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            player.paused(),
            "keep-open EOF should report paused() (pos {:.3}, eof {}, rendered {rendered})",
            player.position(),
            player.eof_reached()
        );
        assert!(
            player.eof_reached(),
            "eof_reached() should be true at end of file (pos {:.3})",
            player.position()
        );
        let end_pos = player.position();
        assert!(
            end_pos > 0.9,
            "position at EOF should be near the end, got {end_pos:.3}"
        );
        // The last frame stays available for a forced redraw.
        let last = player
            .render_frame(640, 360, true)
            .expect("last frame must remain renderable at EOF");
        assert_live_frame(&last, 640, 360, "last frame at EOF");

        // toggle_pause() at EOF restarts from the beginning and resumes.
        let paused_after_toggle = player.toggle_pause().expect("toggle_pause() at EOF");
        assert!(
            !paused_after_toggle,
            "toggle_pause() at EOF should restart playback and return false"
        );
        // `seek` is asynchronous: the old EOF position stays readable for a
        // few ms, so wait until the player reports a fresh position inside the
        // clip with the EOF flag cleared.
        let mut restarted_pos = player.position();
        let mut restarted_ok = false;
        let restarted_at = Instant::now();
        while restarted_at.elapsed() < Duration::from_millis(1800) {
            let _ = player.render_frame(640, 360, false);
            let pos = player.position();
            if !player.eof_reached() && pos >= 0.2 && pos < 1.2 {
                restarted_pos = pos;
                restarted_ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            restarted_ok,
            "toggle at EOF should restart from the start, last position {restarted_pos:.3} \
             (eof {}, paused {})",
            player.eof_reached(),
            player.paused()
        );
        assert!(
            restarted_pos > 0.15 && restarted_pos < 1.3,
            "toggle at EOF should play from the start, got {restarted_pos:.3}"
        );
        assert!(
            !player.paused() && !player.eof_reached(),
            "restarted playback should be playing (pos {restarted_pos:.3})"
        );
        player.pause().expect("pause after restart");

        // Seek back to the middle, wait for the EOF flag to clear, play to
        // EOF again, then restart with play().
        player.seek_abs(0.8).expect("seek to 0.8");
        let seek_started = Instant::now();
        while seek_started.elapsed() < Duration::from_millis(1500) {
            let _ = player.render_frame(640, 360, false);
            let pos = player.position();
            if !player.eof_reached() && (pos - 0.8).abs() < 0.4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !player.eof_reached(),
            "eof flag should clear after seeking away from the end (pos {:.3})",
            player.position()
        );
        player.play().expect("play from 0.8s");
        let second_play = Instant::now();
        while second_play.elapsed() < Duration::from_millis(3000) {
            let _ = player.render_frame(640, 360, false);
            if player.eof_reached() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            player.eof_reached(),
            "should reach EOF again after seeking to 0.8s (pos {:.3})",
            player.position()
        );
        assert!(player.paused(), "paused() should be true at second EOF");

        player.play().expect("play() at EOF restarts");
        let mut pos_after_play = player.position();
        let mut play_restarted = false;
        let third_play = Instant::now();
        while third_play.elapsed() < Duration::from_millis(1800) {
            let _ = player.render_frame(640, 360, false);
            let pos = player.position();
            if !player.eof_reached() && pos >= 0.15 && pos < 1.2 {
                pos_after_play = pos;
                play_restarted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            play_restarted,
            "play() at EOF should restart playback, last position {pos_after_play:.3} \
             (eof {}, paused {})",
            player.eof_reached(),
            player.paused()
        );
        assert!(
            pos_after_play > 0.1 && pos_after_play < 1.2,
            "play() at EOF should restart near 0, got {pos_after_play:.3}"
        );
        assert!(
            !player.eof_reached() && !player.paused(),
            "play() at EOF should resume playback (pos {pos_after_play:.3})"
        );
        player.pause().expect("pause");
        player.stop();
        drop(player);
    }

    // ── manual benchmark (ignored): `cargo test --lib media::video -- --ignored --nocapture` ──

    struct BenchResult {
        target: (u32, u32),
        open_ms: f64,
        first_render_ms: f64,
        frames: usize,
        rendered_fps: f64,
        wall_s: f64,
        position_s: f64,
        render_avg_ms: f64,
        render_max_ms: f64,
        cpu_s: f64,
        cpu_ratio: f64,
        variance: f64,
    }

    fn bench_scenario(path: &Path, target_w: u32, target_h: u32, play_secs: f64) -> BenchResult {
        let cpu_before = proc_cpu_seconds();
        let open_started = Instant::now();
        let mut player = MpvPlayer::new(path, None)
            .unwrap_or_else(|err| panic!("bench MpvPlayer::new failed: {}", err.message));
        let open_ms = open_started.elapsed().as_secs_f64() * 1000.0;

        let first_started = Instant::now();
        let first = player
            .render_frame(target_w, target_h, true)
            .expect("bench first frame");
        let first_render_ms = first_started.elapsed().as_secs_f64() * 1000.0;
        let variance = frame_stats(&first).variance;

        player.play().expect("bench play()");
        let play_started = Instant::now();
        let mut frames = 0usize;
        let mut render_ms: Vec<f64> = Vec::new();
        while play_started.elapsed().as_secs_f64() < play_secs {
            let call_started = Instant::now();
            if player.render_frame(target_w, target_h, false).is_some() {
                frames += 1;
                render_ms.push(call_started.elapsed().as_secs_f64() * 1000.0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let wall_s = play_started.elapsed().as_secs_f64();
        let position_s = player.position();
        player.pause().ok();
        player.stop();
        drop(player);
        let cpu_s = (proc_cpu_seconds() - cpu_before).max(0.0);
        let render_avg_ms = if render_ms.is_empty() {
            0.0
        } else {
            render_ms.iter().sum::<f64>() / render_ms.len() as f64
        };
        let render_max_ms = render_ms.iter().fold(0.0f64, |acc, v| acc.max(*v));
        BenchResult {
            target: (target_w, target_h),
            open_ms,
            first_render_ms,
            frames,
            rendered_fps: frames as f64 / wall_s,
            wall_s,
            position_s,
            render_avg_ms,
            render_max_ms,
            cpu_s,
            cpu_ratio: cpu_s / wall_s,
            variance,
        }
    }

    fn print_bench(label: &str, source: (u32, u32), r: &BenchResult) {
        println!(
            "[bench] {label}: source {}x{} -> target {}x{}, open+first-frame {:.0} ms, \
             first render {:.1} ms, frames {} in {:.2}s = {:.1} fps (video position {:.2}s), \
             render avg {:.1} ms / max {:.1} ms, CPU {:.2}s = {:.0}% of one core, first-frame variance {:.0}",
            source.0, source.1, r.target.0, r.target.1, r.open_ms, r.first_render_ms,
            r.frames, r.wall_s, r.rendered_fps, r.position_s, r.render_avg_ms,
            r.render_max_ms, r.cpu_s, r.cpu_ratio * 100.0, r.variance
        );
    }

    /// Manual performance measurement for the CPU software renderer. Not run
    /// by default (takes ~10s and prints numbers):
    /// `cargo test --lib media::video -- --ignored --nocapture`
    #[test]
    #[ignore = "manual SW-renderer performance benchmark; run with --ignored --nocapture"]
    fn bench_sw_renderer() {
        if !libmpv_available() {
            eprintln!("bench_sw_renderer: libmpv not available, skipping");
            return;
        }
        if !ffmpeg_available() {
            eprintln!("bench_sw_renderer: ffmpeg not available, skipping");
            return;
        }
        silent_env();
        let dir = TempDir::new("bench");
        let Some(hd) = make_test_video(dir.path(), 1280, 720, 6.0, "Xyrion Bench 720p") else {
            eprintln!("bench_sw_renderer: could not generate 720p fixture, skipping");
            return;
        };
        let Some(sd) = make_test_video(dir.path(), 640, 360, 6.0, "Xyrion Bench 360p") else {
            eprintln!("bench_sw_renderer: could not generate 360p fixture, skipping");
            return;
        };
        println!("[bench] libmpv available: {}", libmpv_available());
        let r1 = bench_scenario(&sd, 640, 360, 2.0);
        print_bench("360p video @ 640x360", (640, 360), &r1);
        let r2 = bench_scenario(&hd, 1280, 720, 3.0);
        print_bench("720p video @ 1280x720 (cap)", (1280, 720), &r2);
        let r3 = bench_scenario(&hd, 640, 360, 2.0);
        print_bench("720p video @ 640x360 (downscale)", (1280, 720), &r3);
        let r4 = bench_scenario(&hd, 1920, 1080, 2.0);
        print_bench("720p video @ 1920x1080 (clamped)", (1280, 720), &r4);
    }
}
