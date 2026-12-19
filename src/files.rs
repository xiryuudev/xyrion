//! Built-in file ingestion for `baca_file`: PDF, modern Office, text/data,
//! images (vision attachments), EPUB, email, subtitles, archives.
//!
//! The module is the "native" reading layer behind the `baca_file` tool: it
//! turns a local file into model-facing text ([`ReadOutput::text`]) plus, when
//! the active model profile supports vision, a small set of prepared image
//! attachments ([`ReadOutput::images`], JPEG/PNG data URLs ready for
//! `image_url`).
//!
//! Design rules:
//! * **No new system dependencies.** Images, PDF and modern Office reuse the
//!   app's existing media modules ([`crate::media::image`],
//!   [`crate::media::pdf`], [`crate::media::office`]) and the tools the app
//!   already relies on: `poppler-utils` (`pdfinfo`/`pdftotext`/`pdftoppm`),
//!   `python3` (stdlib only), `7z`, `ffmpeg`/ImageMagick via the image module.
//!   LibreOffice is never required — modern Office uses the built-in Python
//!   fallback from `media::office`. Legacy `.doc/.xls/.ppt` produce an
//!   actionable error when LibreOffice is unavailable.
//! * **Never execute file contents.** HTML is stripped with a small
//!   tokenizer, never rendered; archives are read through stdout / the Python
//!   `zipfile`/`tarfile` stdlib modules (never extracted into the workspace);
//!   no network access.
//! * **Bounded work.** Every path has an explicit cap: text read budget,
//!   `max_chars` output cut, `max_pdf_pages`, `max_scan_pages`, `max_images`,
//!   `image_max_dim`, `image_max_bytes`, `max_archive_entries`,
//!   `max_archive_text_chars`, `max_epub_chars`. Subprocesses have timeouts
//!   and capped stdout/stderr, and stdout/stderr are drained concurrently so a
//!   noisy child can never deadlock on a full pipe.
//! * **No base64 in `text`.** Data URLs live only in `ImageAttachment`.
//! * Errors are actionable Indonesian messages in the app's tool style; they
//!   never contain stack traces.
//!
//! Model-facing output layout (`ReadOutput::text`):
//!
//! ```text
//! File: <filename>
//! Format: <format label>
//! <Key>: <value>          (Halaman, Judul, Penulis, Dari, Dimensi, ...)
//! Peringatan: <warning>   (one line per warning; also in `ReadOutput::warnings`)
//!
//! <extracted body: page/section/entry markers + content>
//! ```
//!
//! Everything is blocking (subprocesses + file IO): call [`read_path`] from a
//! background thread, never the UI thread.

use crate::media;
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

// ─────────────────────────────── limits ─────────────────────────────────────

/// Page text shorter than this (trimmed chars) is treated as a scanned /
/// image-only page and rendered for vision when possible.
const SCAN_TEXT_MIN_CHARS: usize = 30;
/// Maximum bytes of an individual archive entry that are read for text
/// extraction (2 MB). Larger entries are listed but skipped.
const ARCHIVE_ENTRY_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Total characters of attachment text included from one email.
const EMAIL_ATTACH_TEXT_MAX_CHARS: usize = 20_000;
/// Emails above this size are refused before parsing (MIME parsing needs the
/// whole message in memory).
const EMAIL_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Hard cap on archive entries we are willing to inspect, even if the caller
/// passes a bigger `max_archive_entries`.
const ARCHIVE_ENTRIES_HARD_LIMIT: usize = 5_000;
/// Hard cap on archive extracted text even if the caller asks for more.
const ARCHIVE_TEXT_HARD_LIMIT: usize = 2_000_000;
/// Hard cap on EPUB characters even if the caller asks for more.
const EPUB_HARD_LIMIT: usize = 2_000_000;
/// Maximum bytes of a single EPUB spine document read by the Python helper.
const EPUB_ENTRY_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound for the text read budget (per file).
const TEXT_READ_HARD_LIMIT: usize = 32 * 1024 * 1024;
/// Maximum characters kept in a header metadata value / warning line.
const HEADER_VALUE_MAX_CHARS: usize = 400;

// Subprocess timeouts.
const PDF_TEXT_TIMEOUT: Duration = Duration::from_secs(90);
const PYTHON_TIMEOUT: Duration = Duration::from_secs(60);
const SEVENZ_TIMEOUT: Duration = Duration::from_secs(60);

// ─────────────────────────────── public API ─────────────────────────────────

/// Options for one [`read_path`] call. All caps are per-file and per-call.
#[derive(Clone, Debug)]
pub struct ReadOptions {
    /// False when the active model profile has `vision=false`: no image
    /// attachments are produced and the text explains why.
    pub allow_images: bool,
    /// Per-file text cap (default 150_000 characters).
    pub max_chars: usize,
    /// Maximum PDF pages extracted as text (default 100).
    pub max_pdf_pages: usize,
    /// Pages rendered as images for scanned PDFs (default 6).
    pub max_scan_pages: usize,
    /// Maximum image attachments returned per read (default 6).
    pub max_images: usize,
    /// Longest side of an attachment after resize (default 2048 px).
    pub image_max_dim: u32,
    /// Target maximum size of an encoded data URL per attachment in bytes
    /// (default 2_000_000, i.e. ~1.5 MB of raw image bytes after base64).
    pub image_max_bytes: usize,
    /// Maximum archive entries listed/inspected (default 200).
    pub max_archive_entries: usize,
    /// Total text extracted from archive entries (default 40_000 chars).
    pub max_archive_text_chars: usize,
    /// Maximum EPUB text characters (default 150_000).
    pub max_epub_chars: usize,
    /// Scratch/cache directory. Created on demand; Office conversions cache
    /// under `<cache_dir>/office`.
    pub cache_dir: PathBuf,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            allow_images: true,
            max_chars: 150_000,
            max_pdf_pages: 100,
            max_scan_pages: 6,
            max_images: 6,
            image_max_dim: 2048,
            image_max_bytes: 2_000_000,
            max_archive_entries: 200,
            max_archive_text_chars: 40_000,
            max_epub_chars: 150_000,
            cache_dir: std::env::temp_dir().join("xyrion-ingest"),
        }
    }
}

/// One prepared vision attachment. `data_url` is ready for an `image_url`
/// content part (`"data:image/jpeg;base64,..."` or `"data:image/png;base64,..."`).
#[derive(Clone, Debug)]
pub struct ImageAttachment {
    /// `"image/jpeg"` or `"image/png"`.
    pub mime: String,
    /// Data URL (`data:<mime>;base64,<data>`).
    pub data_url: String,
    /// Short human label, e.g. `"Gambar: foto.jpg (JPEG 640x480)"` or
    /// `"PDF halaman 2 (scan)"`.
    pub label: String,
    /// Encoded attachment width in pixels.
    pub width: u32,
    /// Encoded attachment height in pixels.
    pub height: u32,
}

/// Result of reading one file.
#[derive(Clone, Debug)]
pub struct ReadOutput {
    /// Format kind: `"pdf" | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" |
    /// "rtf" | "doc" | "xls" | "ppt" | "image" | "epub" | "email" |
    /// "subtitle" | "archive" | "txt" | "markdown" | "code" | "csv" | "json" |
    /// "xml" | "yaml" | "toml" | "html" | "log" | "text"`.
    pub kind: &'static str,
    /// Model-facing text: header/metadata + extracted content. Contains no
    /// base64 data URLs.
    pub text: String,
    /// Prepared vision attachments, in order.
    pub images: Vec<ImageAttachment>,
    /// Human-readable warnings (also included in `text` as `Peringatan:` lines).
    pub warnings: Vec<String>,
    /// True when text, pages, scan images or archive entries were omitted due
    /// to a limit.
    pub truncated: bool,
    /// Short one-line summary for the Activity panel, e.g.
    /// `"PDF 12 hlm (2 halaman scan dilampirkan)"`.
    pub summary: String,
}

/// Extensions/extras this module claims (for prompt/docs/tests). Compound
/// archive suffixes (`tar.gz`, `tar.bz2`, `tar.xz`) are matched against the
/// full file name, not only the last extension.
pub fn supported_extensions() -> &'static [&'static str] {
    &[
        // images
        "png",
        "jpg",
        "jpeg",
        "jfif",
        "webp",
        "gif",
        "apng",
        "bmp",
        "tif",
        "tiff",
        "ico",
        "svg",
        "avif",
        "heic",
        "heif", // pdf
        "pdf",  // office (modern + legacy for actionable errors + rtf)
        "docx",
        "xlsx",
        "pptx",
        "odt",
        "ods",
        "odp",
        "rtf",
        "doc",
        "xls",
        "ppt",
        // text & data
        "txt",
        "text",
        "md",
        "markdown",
        "mdown",
        "mkd",
        "log",
        "ini",
        "cfg",
        "conf",
        "env",
        "properties",
        "rst",
        "tex",
        "org",
        "py",
        "rs",
        "js",
        "jsx",
        "mjs",
        "cjs",
        "ts",
        "tsx",
        "json",
        "jsonl",
        "ndjson",
        "jsonc",
        "csv",
        "tsv",
        "xml",
        "yaml",
        "yml",
        "toml",
        "html",
        "htm",
        "css",
        "scss",
        "sass",
        "less",
        "sql",
        "sh",
        "bash",
        "zsh",
        "fish",
        "c",
        "h",
        "cc",
        "cpp",
        "cxx",
        "hpp",
        "hh",
        "java",
        "go",
        "rb",
        "php",
        "swift",
        "kt",
        "kotlin",
        "cs",
        "lua",
        "pl",
        "r",
        "scala",
        "gradle",
        "cmake",
        "dockerfile",
        "makefile",
        "mk",
        "diff",
        "patch",
        "bat",
        "cmd",
        "ps1",
        "dart",
        "hs",
        "ex",
        "exs",
        "clj",
        "vim",
        "zig",
        "nim",
        "graphql",
        "gql",
        "vue",
        "svelte",
        "proto",
        "tf",
        "hcl",
        "awk",
        "sed", // epub / email / subtitles
        "epub",
        "eml",
        "srt",
        "vtt",
        "ass",
        "ssa",
        // archives
        "zip",
        "tar",
        "tar.gz",
        "tgz",
        "tar.bz2",
        "tbz2",
        "tbz",
        "tar.xz",
        "txz",
        "gz",
        "bz2",
        "xz",
        "7z",
    ]
}

// ─────────────────────────────── tool helpers ───────────────────────────────

/// Locate an executable on `PATH` (same policy as `media::pdf` / `office`).
fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

struct CmdResult {
    success: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    timed_out: bool,
}

impl CmdResult {
    fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).to_string()
    }

    fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).to_string()
    }

    /// First non-empty stderr/stdout line, trimmed to a single short line for
    /// error messages (never a stack trace).
    fn error_detail(&self) -> String {
        let text = if !self.stderr.is_empty() {
            self.stderr_lossy()
        } else {
            self.stdout_lossy()
        };
        let mut best = String::new();
        for line in text.lines() {
            let t = line.trim();
            if !t.is_empty() {
                best = t.to_string();
                break;
            }
        }
        if best.is_empty() {
            return format!(
                "keluar dengan status {}",
                self.code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "sinyal".to_string())
            );
        }
        sanitize_one_line(&best, 240)
    }
}

/// Drain a pipe, keeping at most `cap` bytes while discarding the rest so the
/// child never blocks on a full pipe buffer.
fn read_stream_capped<R: Read>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut kept: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < cap {
                    let take = (cap - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (kept, truncated)
}

/// Run a command with `stdin=null`, capped stdout/stderr and a hard timeout.
/// Both pipes are drained on background threads; on timeout the child is
/// killed and reaped. Returns `Err` only when the process could not be spawned.
fn run_command(
    program: &Path,
    args: &[OsString],
    stdout_cap: usize,
    stderr_cap: usize,
    timeout: Duration,
) -> Result<CmdResult, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("gagal menjalankan '{}': {e}", program.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_thread = stdout_pipe.map(|p| thread::spawn(move || read_stream_capped(p, stdout_cap)));
    let err_thread = stderr_pipe.map(|p| thread::spawn(move || read_stream_capped(p, stderr_cap)));
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let (stdout, stdout_truncated) = out_thread.and_then(|h| h.join().ok()).unwrap_or_default();
    let (stderr, _) = err_thread.and_then(|h| h.join().ok()).unwrap_or_default();
    let code = status.and_then(|s| s.code());
    let success = !timed_out && status.map(|s| s.success()).unwrap_or(false);
    Ok(CmdResult {
        success,
        code,
        stdout,
        stderr,
        stdout_truncated,
        timed_out,
    })
}

// ─────────────────────────────── small helpers ──────────────────────────────

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn file_name_lower(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn ext_of_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    }
}

/// Format an integer with Indonesian thousands separators (`12.345`).
fn fmt_num(n: usize) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (i, ch) in raw.chars().enumerate() {
        if i > 0 && (raw.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    out
}

fn human_bytes(bytes: u64) -> String {
    media::human_bytes(bytes)
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

/// Collapse a value to one line (controls → space), collapse whitespace and
/// cap its length. Used for header metadata and warnings.
fn sanitize_one_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    if out.chars().count() > max_chars {
        let cut: String = out.chars().take(max_chars.saturating_sub(1)).collect();
        return format!("{}…", cut.trim_end());
    }
    out
}

fn truncate_chars_owned(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Take at most `max_chars` characters (always on a char boundary).
fn take_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

/// Read budget (bytes) for a text-like file: enough bytes for `max_chars`
/// UTF-8 characters plus a margin, clamped to a hard limit.
fn text_read_budget(max_chars: usize) -> usize {
    max_chars
        .saturating_mul(4)
        .saturating_add(65_536)
        .clamp(4_096, TEXT_READ_HARD_LIMIT)
}

/// Cap the final model-facing text at `max_chars` characters (including the
/// truncation note, so the result never exceeds the cap). Returns the capped
/// text and whether anything was cut.
fn cap_chars(text: String, max_chars: usize) -> (String, bool) {
    let max_chars = max_chars.max(1);
    let total = text.chars().count();
    if total <= max_chars {
        return (text, false);
    }
    if max_chars <= 24 {
        return (text.chars().take(max_chars).collect(), true);
    }
    let reserved = 160.min(max_chars / 2);
    let keep = max_chars - reserved;
    let cut: String = text.chars().take(keep).collect();
    let cut = cut.trim_end();
    let kept = cut.chars().count();
    let note = format!(
        "\n\n… (terpotong: {} dari {} karakter ditampilkan; batas {} karakter)",
        fmt_num(kept),
        fmt_num(total),
        fmt_num(max_chars)
    );
    let mut out = String::with_capacity(cut.len() + note.len());
    out.push_str(cut);
    out.push_str(&note);
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
    }
    (out, true)
}

/// Append `, terpotong` inside the parenthesised detail of a summary.
fn summary_with(label: &str, name: &str, detail: &str, truncated: bool) -> String {
    if truncated {
        format!("{}: {} ({}, terpotong)", label, name, detail)
    } else {
        format!("{}: {} ({})", label, name, detail)
    }
}

/// If `finish` had to cut the final text, make sure the summary says so.
fn mark_summary_truncated(summary: &str) -> String {
    if summary.contains("terpotong") {
        return summary.to_string();
    }
    if let Some(stripped) = summary.strip_suffix(')') {
        format!("{stripped}, terpotong)")
    } else {
        format!("{summary} (terpotong)")
    }
}

/// Human list of supported categories for error messages.
fn supported_summary() -> &'static str {
    "PDF, Office modern (.docx/.xlsx/.pptx/.odt/.ods/.odp/.rtf), gambar (PNG/JPEG/WebP/GIF/BMP/TIFF/ICO/SVG/AVIF/HEIC), teks/kode/data (TXT/MD/CSV/JSON/JSONL/HTML/XML/YAML/TOML/dll.), EPUB, email (.eml), subtitle (.srt/.vtt/.ass/.ssa), dan arsip (ZIP/TAR/GZ/BZ2/XZ/7Z)"
}

fn unsupported_binary_error(name: &str, head: &[u8]) -> String {
    let hint = if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        "File tampak dokumen Office lama (format OLE .doc/.xls/.ppt); beri ekstensi yang benar atau konversi ke format modern."
    } else if head.starts_with(b"Rar!\x1a\x07") {
        "Arsip RAR belum didukung; ekstrak dulu atau konversi ke ZIP/7z."
    } else if head.starts_with(b"MZ") {
        "File tampak program biner Windows (.exe/.dll); tidak bisa dibaca sebagai dokumen."
    } else if head.starts_with(b"\x7fELF") {
        "File tampak program biner Linux (ELF); tidak bisa dibaca sebagai dokumen."
    } else {
        "Format file ini tidak dikenali sebagai teks maupun format dokumen yang didukung."
    };
    format!(
        "File '{}' tidak didukung untuk dibaca langsung: {hint} Format yang didukung: {}.",
        name,
        supported_summary()
    )
}

fn binary_text_error(name: &str) -> String {
    format!(
        "File '{}' tampak biner (mengandung byte NUL) dan tidak bisa dibaca sebagai teks. Jika ini dokumen/gambar/arsip, pastikan ekstensinya benar; format yang didukung: {}.",
        name,
        supported_summary()
    )
}

// ─────────────────────────────── extension sets ─────────────────────────────

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "webp", "gif", "apng", "bmp", "tif", "tiff", "ico", "svg",
    "avif", "heic", "heif",
];

const OFFICE_EXTENSIONS: &[&str] = &[
    "docx", "xlsx", "pptx", "odt", "ods", "odp", "rtf", "doc", "xls", "ppt",
];

const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];

const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "text",
    "md",
    "markdown",
    "mdown",
    "mkd",
    "log",
    "ini",
    "cfg",
    "conf",
    "env",
    "properties",
    "rst",
    "tex",
    "org",
    "py",
    "rs",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "json",
    "jsonl",
    "ndjson",
    "jsonc",
    "csv",
    "tsv",
    "xml",
    "yaml",
    "yml",
    "toml",
    "html",
    "htm",
    "css",
    "scss",
    "sass",
    "less",
    "sql",
    "sh",
    "bash",
    "zsh",
    "fish",
    "c",
    "h",
    "cc",
    "cpp",
    "cxx",
    "hpp",
    "hh",
    "java",
    "go",
    "rb",
    "php",
    "swift",
    "kt",
    "kotlin",
    "cs",
    "lua",
    "pl",
    "r",
    "scala",
    "gradle",
    "cmake",
    "dockerfile",
    "makefile",
    "mk",
    "diff",
    "patch",
    "bat",
    "cmd",
    "ps1",
    "dart",
    "hs",
    "ex",
    "exs",
    "clj",
    "vim",
    "zig",
    "nim",
    "graphql",
    "gql",
    "vue",
    "svelte",
    "proto",
    "tf",
    "hcl",
    "awk",
    "sed",
];

const SPECIAL_TEXT_NAMES: &[&str] = &[
    "dockerfile",
    "makefile",
    "cmakelists.txt",
    "readme",
    "license",
    "licence",
    "changelog",
    "authors",
    "notice",
    "justfile",
    "procfile",
    "gemfile",
    "rakefile",
];

const BINARY_ARCHIVE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif", "heic",
    "heif", "pdf", "mp3", "wav", "ogg", "flac", "m4a", "aac", "mp4", "mkv", "mov", "avi", "webm",
    "zip", "gz", "bz2", "xz", "7z", "rar", "tar", "exe", "dll", "so", "dylib", "class", "jar", "o",
    "a", "obj", "lib", "woff", "woff2", "ttf", "otf", "eot", "db", "sqlite", "sqlite3", "psd",
    "wasm", "bin",
];

fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext)
}

fn is_office_ext(ext: &str) -> bool {
    OFFICE_EXTENSIONS.contains(&ext)
}

fn is_subtitle_ext(ext: &str) -> bool {
    SUBTITLE_EXTENSIONS.contains(&ext)
}

fn is_text_ext(ext: &str) -> bool {
    TEXT_EXTENSIONS.contains(&ext)
}

fn is_special_text_name(name_lower: &str) -> bool {
    SPECIAL_TEXT_NAMES.contains(&name_lower)
}

fn is_archive_text_ext(ext: &str) -> bool {
    is_text_ext(ext) || is_subtitle_ext(ext) || ext == "eml"
}

fn is_known_binary_ext(ext: &str) -> bool {
    BINARY_ARCHIVE_EXTENSIONS.contains(&ext)
}

fn archive_text_ext_list() -> String {
    let mut all: Vec<&'static str> = TEXT_EXTENSIONS.to_vec();
    all.extend_from_slice(SUBTITLE_EXTENSIONS);
    all.push("eml");
    all.join(",")
}

// ─────────────────────────────── text decoding ──────────────────────────────

struct RawText {
    text: String,
    warnings: Vec<String>,
    byte_truncated: bool,
}

/// True when a byte buffer looks like mostly printable text (used to decide
/// between a lossy text fallback and "this is binary").
fn looks_texty(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    let printable = sample
        .iter()
        .filter(|&&b| {
            b == b'\t' || b == b'\n' || b == b'\r' || (0x20..=0x7E).contains(&b) || b >= 0x80
        })
        .count();
    printable * 100 >= sample.len() * 85
}

/// Decode bytes as UTF-8; on invalid UTF-8 with a mostly-printable buffer,
/// fall back to Windows-1252/Latin-1 (so legacy text files stay readable).
/// Returns `(text, used_legacy_fallback)`.
fn decode_text_bytes(bytes: &[u8]) -> Option<(String, bool)> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some((s.to_string(), false)),
        Err(_) => {
            if !looks_texty(bytes) {
                return None;
            }
            let mut out = String::with_capacity(bytes.len());
            for &b in bytes {
                let ch = match b {
                    0x80 => '€',
                    0x82 => '‚',
                    0x83 => 'ƒ',
                    0x84 => '„',
                    0x85 => '…',
                    0x86 => '†',
                    0x87 => '‡',
                    0x88 => 'ˆ',
                    0x89 => '‰',
                    0x8A => 'Š',
                    0x8B => '‹',
                    0x8C => 'Œ',
                    0x8E => 'Ž',
                    0x91 => '‘',
                    0x92 => '’',
                    0x93 => '“',
                    0x94 => '”',
                    0x95 => '•',
                    0x96 => '–',
                    0x97 => '—',
                    0x98 => '˜',
                    0x99 => '™',
                    0x9A => 'š',
                    0x9B => '›',
                    0x9C => 'œ',
                    0x9E => 'ž',
                    0x9F => 'Ÿ',
                    other => char::from(other),
                };
                out.push(ch);
            }
            Some((out, true))
        }
    }
}

const LEGACY_ENCODING_WARNING: &str =
    "File bukan UTF-8 valid; isi didekode sebagai Latin-1/Windows-1252 (beberapa karakter mungkin berbeda).";

/// Read a text-like file with a byte budget, strip a UTF-8 BOM, normalise line
/// endings and decode UTF-8 (or a warned Windows-1252 fallback). NUL bytes and
/// non-text binary buffers are rejected with an actionable error.
fn load_text_file(path: &Path, name: &str, max_chars: usize) -> Result<RawText, String> {
    let budget = text_read_budget(max_chars);
    let file = fs::File::open(path).map_err(|e| format!("Gagal membuka file '{}': {e}.", name))?;
    let mut buf: Vec<u8> = Vec::new();
    file.take(budget as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Gagal membaca file '{}': {e}.", name))?;
    let mut byte_truncated = false;
    if buf.len() > budget {
        buf.truncate(budget);
        byte_truncated = true;
    }
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        buf.drain(..3);
    }
    if buf.contains(&0) {
        return Err(binary_text_error(name));
    }
    let mut warnings: Vec<String> = Vec::new();
    let decoded = match std::str::from_utf8(&buf) {
        Ok(s) => s.to_string(),
        Err(err) if byte_truncated && err.error_len().is_none() => {
            // The byte cap cut a multi-byte character in half; keep the valid
            // prefix instead of failing on a file that was merely big.
            std::str::from_utf8(&buf[..err.valid_up_to()])
                .map(|s| s.to_string())
                .map_err(|_| binary_text_error(name))?
        }
        Err(_) => match decode_text_bytes(&buf) {
            Some((text, true)) => {
                warnings.push(LEGACY_ENCODING_WARNING.to_string());
                text
            }
            Some((text, false)) => text,
            None => {
                return Err(format!(
                    "File '{}' bukan UTF-8 valid dan tampak biner, jadi tidak bisa dibaca sebagai teks. Format yang didukung: {}.",
                    name,
                    supported_summary()
                ))
            }
        },
    };
    let text = if decoded.contains('\r') {
        decoded.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        decoded
    };
    Ok(RawText {
        text,
        warnings,
        byte_truncated,
    })
}

// ─────────────────────────────── draft / finish ─────────────────────────────

/// Intermediate result shared by format handlers before the common header is
/// assembled and the final `max_chars` cut is applied.
struct Draft {
    kind: &'static str,
    format: String,
    /// Extra `Key: value` header lines (before warnings).
    meta: Vec<(&'static str, String)>,
    body: String,
    images: Vec<ImageAttachment>,
    warnings: Vec<String>,
    truncated: bool,
    summary: String,
}

impl Draft {
    fn new(kind: &'static str, format: impl Into<String>, summary: String) -> Self {
        Self {
            kind,
            format: format.into(),
            meta: Vec::new(),
            body: String::new(),
            images: Vec::new(),
            warnings: Vec::new(),
            truncated: false,
            summary,
        }
    }

    fn meta(mut self, key: &'static str, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.meta.push((key, value));
        }
        self
    }
}

/// Assemble header + body, include warnings, apply the final `max_chars` cap
/// and mark the summary when the cap cut content.
fn finish(name: &str, mut draft: Draft, opts: &ReadOptions) -> ReadOutput {
    let mut text = String::new();
    text.push_str(&format!("File: {}\n", sanitize_one_line(name, 300)));
    text.push_str(&format!(
        "Format: {}\n",
        sanitize_one_line(&draft.format, 120)
    ));
    for (key, value) in &draft.meta {
        let value = sanitize_one_line(value, HEADER_VALUE_MAX_CHARS);
        if !value.is_empty() {
            text.push_str(&format!("{}: {}\n", key, value));
        }
    }
    for warning in &draft.warnings {
        let warning = sanitize_one_line(warning, HEADER_VALUE_MAX_CHARS);
        if !warning.is_empty() {
            text.push_str(&format!("Peringatan: {}\n", warning));
        }
    }
    text.push('\n');
    let body = draft.body.trim_end();
    if body.is_empty() {
        text.push_str("(Tidak ada konten teks yang bisa ditampilkan.)\n");
    } else {
        text.push_str(body);
        text.push('\n');
    }
    let (capped, cut) = cap_chars(text, opts.max_chars);
    if cut {
        draft.truncated = true;
        draft.summary = mark_summary_truncated(&draft.summary);
    }
    ReadOutput {
        kind: draft.kind,
        text: capped,
        images: draft.images,
        warnings: draft.warnings,
        truncated: draft.truncated,
        summary: draft.summary,
    }
}

/// Build the `ReadOutput` for an empty file routed to a text-like kind.
fn empty_text_output(
    name: &str,
    kind: &'static str,
    format: &str,
    label: &str,
    opts: &ReadOptions,
) -> ReadOutput {
    let draft = Draft::new(kind, format, format!("{}: {} (kosong)", label, name))
        .meta("Ukuran", "0 byte")
        .with_body("(File kosong — 0 byte, tidak ada isi teks.)");
    finish(name, draft, opts)
}

impl Draft {
    fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }
}

// ─────────────────────────────── HTML → text ─────────────────────────────────

fn entity_replacement(ent: &str) -> Option<String> {
    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        let n = u32::from_str_radix(hex, 16).ok()?;
        let ch = char::from_u32(n)?;
        if ch.is_control() && ch != '\n' && ch != '\t' {
            return None;
        }
        return Some(ch.to_string());
    }
    if let Some(dec) = ent.strip_prefix('#') {
        let n = dec.parse::<u32>().ok()?;
        let ch = char::from_u32(n)?;
        if ch.is_control() && ch != '\n' && ch != '\t' {
            return None;
        }
        return Some(ch.to_string());
    }
    let named = match ent {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "ensp" => " ",
        "emsp" => " ",
        "thinsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "laquo" => "«",
        "raquo" => "»",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "bull" => "•",
        "middot" => "·",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "deg" => "°",
        "times" => "×",
        "divide" => "÷",
        "frac12" => "½",
        "frac14" => "¼",
        "frac34" => "¾",
        "rarr" => "→",
        "larr" => "←",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "sect" => "§",
        "para" => "¶",
        "plusmn" => "±",
        "ne" => "≠",
        "le" => "≤",
        "ge" => "≥",
        _ => return None,
    };
    Some(named.to_string())
}

/// Decode common HTML/XML entities (`&amp;`, `&nbsp;`, `&#233;`, `&#x1F600;`).
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let mut consumed = 0usize;
        if let Some(semi) = after.find(';') {
            if semi > 0 && semi <= 12 {
                let ent = &after[..semi];
                if let Some(rep) = entity_replacement(ent) {
                    out.push_str(&rep);
                    consumed = semi + 1;
                }
            }
        }
        if consumed == 0 {
            out.push('&');
            rest = after;
        } else {
            rest = &after[consumed..];
        }
    }
    out.push_str(rest);
    out
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    for start in 0..=(h.len() - n.len()) {
        if h[start..start + n.len()].eq_ignore_ascii_case(n) {
            return Some(start);
        }
    }
    None
}

fn html_push_break(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn html_push_para_break(out: &mut String) {
    if out.is_empty() {
        return;
    }
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn html_trim_trailing_pipe(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
    if out.ends_with('|') {
        out.pop();
        while out.ends_with(' ') || out.ends_with('\t') {
            out.pop();
        }
    }
}

fn html_push_text(out: &mut String, chunk: &str) {
    let mut pending_space = false;
    for ch in chunk.chars() {
        if ch.is_whitespace() || ch == '\u{00A0}' {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    if pending_space && !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
        out.push(' ');
    }
}

fn normalize_html_lines(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            if !lines.is_empty() && lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
                lines.push(String::new());
            }
        } else {
            lines.push(trimmed.to_string());
        }
    }
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

fn extract_html_title(html: &str) -> Option<String> {
    let start = find_ascii_case_insensitive(html, "<title")?;
    let after = &html[start + 6..];
    let gt = after.find('>')?;
    let body_start = start + 6 + gt + 1;
    let rest = &html[body_start..];
    let close = find_ascii_case_insensitive(rest, "</title")?;
    let raw = &rest[..close];
    let decoded = decode_entities(raw);
    let title = sanitize_one_line(&decoded, 200);
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

const HTML_SKIP_TAGS: &[&str] = &["script", "style", "noscript", "template", "head", "svg"];
const HTML_BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "aside",
    "nav",
    "blockquote",
    "pre",
    "table",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "figure",
    "figcaption",
    "form",
    "fieldset",
    "li",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
];

/// Strip HTML to readable plain text + document title. Scripts, styles, `<head>`
/// contents, comments, SVG and templates are dropped; block tags become
/// newlines/paragraph breaks, list items become `- `, table cells become
/// ` | `-separated columns. Never executes or renders anything.
fn strip_html(html: &str) -> (String, Option<String>) {
    let title = extract_html_title(html);
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                i += 4;
                if let Some(end) = html[i..].find("-->") {
                    i += end + 3;
                } else {
                    i = len;
                }
                continue;
            }
            if html[i..].starts_with("<!") || html[i..].starts_with("<?") {
                if let Some(end) = html[i..].find('>') {
                    i += end + 1;
                } else {
                    i = len;
                }
                continue;
            }
            // Find the end of the tag, respecting quoted attribute values.
            let mut j = i + 1;
            let mut quote: Option<u8> = None;
            while j < len {
                let b = bytes[j];
                match quote {
                    Some(q) => {
                        if b == q {
                            quote = None;
                        }
                    }
                    None => {
                        if b == b'"' || b == b'\'' {
                            quote = Some(b);
                        } else if b == b'>' {
                            break;
                        }
                    }
                }
                j += 1;
            }
            let tag_end = j.min(len);
            let inner = if i + 1 <= tag_end {
                &html[i + 1..tag_end]
            } else {
                ""
            };
            let closing = inner.starts_with('/');
            let body = inner.trim_start_matches('/').trim_start();
            let name: String = body
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == ':')
                .collect::<String>()
                .to_ascii_lowercase();
            let self_closing = inner.trim_end().ends_with('/');
            i = (tag_end + 1).min(len);

            if !closing && !self_closing && HTML_SKIP_TAGS.contains(&name.as_str()) {
                let close_pat = format!("</{}", name);
                if let Some(rel) = find_ascii_case_insensitive(&html[i..], &close_pat) {
                    let after = i + rel + close_pat.len();
                    if let Some(gt) = html[after..].find('>') {
                        i = after + gt + 1;
                    } else {
                        i = len;
                    }
                } else {
                    i = len;
                }
                html_push_break(&mut out);
                continue;
            }

            if closing {
                match name.as_str() {
                    "td" | "th" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push_str(" | ");
                        }
                    }
                    "tr" => {
                        html_trim_trailing_pipe(&mut out);
                        html_push_break(&mut out);
                    }
                    "li" => html_push_break(&mut out),
                    n if HTML_BLOCK_TAGS.contains(&n) => html_push_para_break(&mut out),
                    _ => {}
                }
            } else {
                match name.as_str() {
                    "br" | "hr" => html_push_break(&mut out),
                    "li" => {
                        html_push_break(&mut out);
                        if !out.ends_with("- ") {
                            out.push_str("- ");
                        }
                    }
                    "tr" => html_push_break(&mut out),
                    n if HTML_BLOCK_TAGS.contains(&n) => html_push_para_break(&mut out),
                    _ => {}
                }
            }
            continue;
        }
        // Text chunk up to the next tag.
        let start = i;
        while i < len && bytes[i] != b'<' {
            i += 1;
        }
        let chunk = &html[start..i];
        let decoded = decode_entities(chunk);
        html_push_text(&mut out, &decoded);
    }
    let text = normalize_html_lines(&out);
    (text, title)
}

// ─────────────────────────────── text / data ─────────────────────────────────

#[derive(Clone, Copy)]
struct TextInfo {
    kind: &'static str,
    format: &'static str,
    label: &'static str,
    language: Option<&'static str>,
}

fn code_language(ext: &str, name_lower: &str) -> Option<&'static str> {
    let lang = match ext {
        "rs" => "Rust",
        "py" => "Python",
        "js" | "mjs" | "cjs" | "jsx" => "JavaScript",
        "ts" | "tsx" => "TypeScript",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "C++",
        "cs" => "C#",
        "go" => "Go",
        "java" => "Java",
        "kt" | "kotlin" => "Kotlin",
        "rb" => "Ruby",
        "php" => "PHP",
        "swift" => "Swift",
        "lua" => "Lua",
        "pl" => "Perl",
        "r" => "R",
        "scala" => "Scala",
        "sh" | "bash" | "zsh" | "fish" => "Shell",
        "sql" => "SQL",
        "css" | "scss" | "sass" | "less" => "CSS",
        "dart" => "Dart",
        "hs" => "Haskell",
        "ex" | "exs" => "Elixir",
        "clj" => "Clojure",
        "zig" => "Zig",
        "nim" => "Nim",
        "gradle" => "Gradle",
        "cmake" => "CMake",
        "dockerfile" => "Dockerfile",
        "makefile" | "mk" => "Makefile",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "proto" => "Protobuf",
        "tf" | "hcl" => "HCL",
        "ps1" => "PowerShell",
        "bat" | "cmd" => "Batch",
        "diff" | "patch" => "Diff",
        "tex" => "LaTeX",
        _ => {
            if name_lower == "dockerfile" {
                "Dockerfile"
            } else if name_lower == "makefile" {
                "Makefile"
            } else {
                return None;
            }
        }
    };
    Some(lang)
}

fn text_info(ext: &str, name_lower: &str) -> TextInfo {
    match ext {
        "md" | "markdown" | "mdown" | "mkd" => TextInfo {
            kind: "markdown",
            format: "Markdown",
            label: "Markdown",
            language: None,
        },
        "csv" => TextInfo {
            kind: "csv",
            format: "CSV",
            label: "CSV",
            language: None,
        },
        "tsv" => TextInfo {
            kind: "csv",
            format: "TSV",
            label: "TSV",
            language: None,
        },
        "json" | "jsonc" => TextInfo {
            kind: "json",
            format: "JSON",
            label: "JSON",
            language: None,
        },
        "jsonl" | "ndjson" => TextInfo {
            kind: "json",
            format: "JSONL",
            label: "JSONL",
            language: None,
        },
        "xml" => TextInfo {
            kind: "xml",
            format: "XML",
            label: "XML",
            language: None,
        },
        "yaml" | "yml" => TextInfo {
            kind: "yaml",
            format: "YAML",
            label: "YAML",
            language: None,
        },
        "toml" => TextInfo {
            kind: "toml",
            format: "TOML",
            label: "TOML",
            language: None,
        },
        "html" | "htm" => TextInfo {
            kind: "html",
            format: "HTML",
            label: "HTML",
            language: None,
        },
        "log" => TextInfo {
            kind: "log",
            format: "LOG",
            label: "LOG",
            language: None,
        },
        "txt" | "text" => TextInfo {
            kind: "txt",
            format: "TXT",
            label: "TXT",
            language: None,
        },
        _ => {
            if let Some(lang) = code_language(ext, name_lower) {
                TextInfo {
                    kind: "code",
                    format: "Kode",
                    label: "Kode",
                    language: Some(lang),
                }
            } else {
                TextInfo {
                    kind: "text",
                    format: "Teks",
                    label: "Teks",
                    language: None,
                }
            }
        }
    }
}

// ── CSV / TSV ──

const CSV_MAX_ROWS: usize = 500;
const CSV_MAX_COLS: usize = 60;

struct CsvTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    total_data_rows: usize,
    total_cols: usize,
    truncated: bool,
}

fn count_unquoted(line: &str, delim: char) -> usize {
    let mut in_quotes = false;
    let mut count = 0usize;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.clone().next() == Some('"') {
                    chars.next();
                } else {
                    in_quotes = false;
                }
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == delim {
            count += 1;
        }
    }
    count
}

/// Pick the most consistent delimiter among `, ; TAB |` from the first lines.
fn sniff_csv_delimiter(ext: &str, text: &str) -> char {
    let order: [char; 4] = if ext == "tsv" {
        ['\t', ',', ';', '|']
    } else {
        [',', ';', '\t', '|']
    };
    let sample: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(20)
        .collect();
    let mut best: Option<(f64, usize, usize, char)> = None;
    for (prio, &delim) in order.iter().enumerate() {
        let counts: Vec<usize> = sample.iter().map(|l| count_unquoted(l, delim)).collect();
        if counts.is_empty() {
            continue;
        }
        let with_delim = counts.iter().filter(|&&c| c > 0).count();
        if with_delim == 0 {
            continue;
        }
        let consistency = with_delim as f64 / counts.len() as f64;
        let total: usize = counts.iter().sum();
        let score = (consistency, total, prio);
        let better = match &best {
            None => true,
            Some((c, t, p, _)) => score > (*c, *t, *p),
        };
        if better {
            best = Some((consistency, total, prio, delim));
        }
    }
    best.map(|(_, _, _, d)| d)
        .unwrap_or_else(|| if ext == "tsv" { '\t' } else { ',' })
}

/// Quote-aware RFC-4180-style parser (handles `""` escapes and embedded
/// delimiters/newlines). Only the first `CSV_MAX_ROWS` data rows and
/// `CSV_MAX_COLS` columns are kept; the totals are counted for the summary.
/// Returns `None` when the input is malformed (e.g. an unterminated quote).
fn parse_delimited(text: &str, delim: char) -> Option<CsvTable> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false; // saw any char for the current field
    let mut chars = text.chars().peekable();
    let push_record = |record: &mut Vec<String>, records: &mut Vec<Vec<String>>| {
        let mut rec = std::mem::take(record);
        if rec.is_empty() {
            rec.push(String::new());
        }
        // Skip completely empty lines (all fields blank); they are not data.
        if rec.iter().all(|c| c.trim().is_empty()) {
            return;
        }
        records.push(rec);
    };
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        if field.is_empty() && !field_started && ch == '"' {
            in_quotes = true;
            field_started = true;
        } else if ch == delim {
            record.push(std::mem::take(&mut field));
            field_started = false;
        } else if ch == '\n' {
            record.push(std::mem::take(&mut field));
            field_started = false;
            push_record(&mut record, &mut records);
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            record.push(std::mem::take(&mut field));
            field_started = false;
            push_record(&mut record, &mut records);
        } else {
            field.push(ch);
            field_started = true;
        }
    }
    if in_quotes {
        return None;
    }
    if field_started || !field.is_empty() || !record.is_empty() {
        record.push(field);
        push_record(&mut record, &mut records);
    }
    if records.is_empty() {
        return Some(CsvTable {
            header: Vec::new(),
            rows: Vec::new(),
            total_data_rows: 0,
            total_cols: 0,
            truncated: false,
        });
    }
    let total_cols = records.iter().map(|r| r.len()).max().unwrap_or(0);
    let shown_cols = total_cols.min(CSV_MAX_COLS);
    let header: Vec<String> = records[0]
        .iter()
        .take(shown_cols)
        .cloned()
        .chain(std::iter::repeat(String::new()))
        .take(shown_cols)
        .collect();
    let total_data_rows = records.len() - 1;
    let rows: Vec<Vec<String>> = records[1..]
        .iter()
        .take(CSV_MAX_ROWS)
        .map(|r| {
            r.iter()
                .take(shown_cols)
                .cloned()
                .chain(std::iter::repeat(String::new()))
                .take(shown_cols)
                .collect()
        })
        .collect();
    let truncated = total_data_rows > CSV_MAX_ROWS || total_cols > CSV_MAX_COLS;
    Some(CsvTable {
        header,
        rows,
        total_data_rows,
        total_cols,
        truncated,
    })
}

fn markdown_cell(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        match ch {
            '\n' | '\r' => pending_space = true,
            '|' => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                out.push_str("\\|");
            }
            c if c.is_whitespace() => pending_space = true,
            c => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                out.push(c);
            }
        }
    }
    out.trim().to_string()
}

fn render_markdown_table(table: &CsvTable) -> String {
    let cols = table.header.len();
    if cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    out.push('|');
    for cell in &table.header {
        out.push(' ');
        out.push_str(&markdown_cell(cell));
        out.push_str(" |");
    }
    out.push('\n');
    out.push('|');
    for _ in 0..cols {
        out.push_str(" --- |");
    }
    for row in &table.rows {
        out.push('\n');
        out.push('|');
        for cell in row {
            out.push(' ');
            out.push_str(&markdown_cell(cell));
            out.push_str(" |");
        }
    }
    out
}

fn read_json_like(
    name: &str,
    ext: &str,
    info: TextInfo,
    raw: RawText,
    opts: &ReadOptions,
) -> ReadOutput {
    let mut warnings = raw.warnings.clone();
    let truncated = raw.byte_truncated;
    if raw.byte_truncated {
        warnings
            .push("File lebih besar dari batas baca; hanya bagian awal yang diproses.".to_string());
    }
    let mut draft = Draft::new(info.kind, info.format, String::new());
    let is_jsonl = ext == "jsonl" || ext == "ndjson";
    if is_jsonl {
        let lines: Vec<&str> = raw.text.lines().filter(|l| !l.trim().is_empty()).collect();
        let mut pretty_parts: Vec<String> = Vec::with_capacity(lines.len());
        let mut all_ok = true;
        for line in &lines {
            match serde_json::from_str::<Value>(line.trim()) {
                Ok(value) => match serde_json::to_string_pretty(&value) {
                    Ok(pretty) => pretty_parts.push(pretty),
                    Err(_) => {
                        all_ok = false;
                        break;
                    }
                },
                Err(_) => {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok && !lines.is_empty() {
            let body = pretty_parts.join("\n");
            let chars = char_count(body.trim_end());
            draft = draft.meta("Baris", fmt_num(lines.len())).with_body(body);
            draft.summary = summary_with(
                "JSONL",
                name,
                &format!(
                    "{} baris, {} karakter",
                    fmt_num(lines.len()),
                    fmt_num(chars)
                ),
                truncated,
            );
        } else {
            warnings
                .push("JSONL tidak valid per baris; ditampilkan sebagai teks mentah.".to_string());
            let chars = char_count(raw.text.trim_end());
            draft = draft.with_body(raw.text.trim_end().to_string());
            draft.summary = summary_with(
                "JSONL",
                name,
                &format!("teks mentah, {} karakter", fmt_num(chars)),
                truncated,
            );
        }
    } else {
        match serde_json::from_str::<Value>(&raw.text) {
            Ok(value) => match serde_json::to_string_pretty(&value) {
                Ok(pretty) => {
                    let chars = char_count(pretty.trim_end());
                    draft = draft.with_body(pretty);
                    draft.summary = summary_with(
                        "JSON",
                        name,
                        &format!("{} karakter", fmt_num(chars)),
                        truncated,
                    );
                }
                Err(_) => {
                    warnings
                        .push("JSON gagal di-format; ditampilkan sebagai teks mentah.".to_string());
                    let chars = char_count(raw.text.trim_end());
                    draft = draft.with_body(raw.text.trim_end().to_string());
                    draft.summary = summary_with(
                        "JSON",
                        name,
                        &format!("teks mentah, {} karakter", fmt_num(chars)),
                        truncated,
                    );
                }
            },
            Err(_) => {
                warnings.push("JSON tidak valid; ditampilkan sebagai teks mentah.".to_string());
                let chars = char_count(raw.text.trim_end());
                draft = draft.with_body(raw.text.trim_end().to_string());
                draft.summary = summary_with(
                    "JSON",
                    name,
                    &format!("teks mentah, {} karakter", fmt_num(chars)),
                    truncated,
                );
            }
        }
    }
    draft.warnings = warnings;
    draft.truncated = truncated;
    finish(name, draft, opts)
}

fn read_html_like(name: &str, raw: RawText, opts: &ReadOptions) -> ReadOutput {
    let mut warnings = raw.warnings.clone();
    let truncated = raw.byte_truncated;
    if raw.byte_truncated {
        warnings
            .push("File lebih besar dari batas baca; hanya bagian awal yang diproses.".to_string());
    }
    let (stripped, title) = strip_html(&raw.text);
    let mut draft = Draft::new("html", "HTML", String::new());
    if let Some(title) = &title {
        draft = draft.meta("Judul", title.clone());
    }
    let chars = char_count(stripped.trim_end());
    let body = if stripped.trim().is_empty() {
        warnings.push(
            "HTML tidak berisi teks yang bisa diekstrak setelah tag/script/style dibuang."
                .to_string(),
        );
        "(Tidak ada teks yang bisa diekstrak dari HTML ini.)".to_string()
    } else {
        stripped
    };
    draft = draft.with_body(body);
    draft.summary = summary_with(
        "HTML",
        name,
        &match title {
            Some(t) => format!(
                "Judul: \"{}\", {} karakter teks",
                truncate_chars_owned(&t, 50),
                fmt_num(chars)
            ),
            None => format!("{} karakter teks", fmt_num(chars)),
        },
        truncated,
    );
    draft.warnings = warnings;
    draft.truncated = truncated;
    finish(name, draft, opts)
}

fn read_text_like(
    path: &Path,
    name: &str,
    ext: &str,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    let name_lower = name.to_ascii_lowercase();
    let info = text_info(ext, &name_lower);
    let raw = load_text_file(path, name, opts.max_chars)?;
    if raw.text.trim().is_empty() {
        let mut warnings = raw.warnings.clone();
        if raw.byte_truncated {
            warnings.push(
                "File lebih besar dari batas baca; hanya bagian awal yang diproses.".to_string(),
            );
        }
        let mut draft = Draft::new(
            info.kind,
            info.format,
            format!("{}: {} (kosong)", info.label, name),
        )
        .meta("Ukuran", "0 byte")
        .with_body("(File kosong — tidak ada isi teks.)");
        draft.warnings = warnings;
        draft.truncated = raw.byte_truncated;
        if raw.byte_truncated {
            draft.summary = summary_with(info.label, name, "kosong", true);
        }
        return Ok(finish(name, draft, opts));
    }
    match info.kind {
        "csv" => Ok(read_csv_like_with_opts(path, name, ext, info, raw, opts)),
        "json" => Ok(read_json_like(name, ext, info, raw, opts)),
        "html" => Ok(read_html_like(name, raw, opts)),
        _ => {
            let mut warnings = raw.warnings.clone();
            let truncated = raw.byte_truncated;
            if raw.byte_truncated {
                warnings.push(
                    "File lebih besar dari batas baca; hanya bagian awal yang diproses."
                        .to_string(),
                );
            }
            let body = raw.text.trim_end().to_string();
            let chars = char_count(&body);
            let format = match info.language {
                Some(lang) => format!("Kode ({})", lang),
                None => info.format.to_string(),
            };
            let mut draft = Draft::new(info.kind, format, String::new())
                .meta("Karakter", fmt_num(chars))
                .with_body(body);
            let detail = match info.language {
                Some(lang) => format!("{}, {} karakter", lang, fmt_num(chars)),
                None => format!("{} karakter", fmt_num(chars)),
            };
            draft.summary = summary_with(info.label, name, &detail, truncated);
            draft.warnings = warnings;
            draft.truncated = truncated;
            Ok(finish(name, draft, opts))
        }
    }
}

fn read_csv_like_with_opts(
    _path: &Path,
    name: &str,
    ext: &str,
    info: TextInfo,
    raw: RawText,
    opts: &ReadOptions,
) -> ReadOutput {
    let mut warnings = raw.warnings.clone();
    let mut truncated = raw.byte_truncated;
    if raw.byte_truncated {
        warnings
            .push("File lebih besar dari batas baca; hanya bagian awal yang diproses.".to_string());
    }
    let delim = sniff_csv_delimiter(ext, &raw.text);
    let parsed = parse_delimited(&raw.text, delim);
    let mut draft = Draft::new(info.kind, info.format, String::new());
    match parsed {
        Some(table) if !table.header.is_empty() => {
            let mut body = render_markdown_table(&table);
            let mut details = format!(
                "{} baris × {} kolom",
                fmt_num(table.total_data_rows),
                fmt_num(table.total_cols)
            );
            if ext == "tsv" || delim == '\t' {
                details.push_str(", TSV");
            } else if delim == ';' {
                details.push_str(", pemisah ;");
            }
            if table.truncated {
                truncated = true;
                warnings.push(format!(
                    "Tabel dipotong: hanya {} baris data × {} kolom pertama yang ditampilkan (total {} baris × {} kolom).",
                    CSV_MAX_ROWS, CSV_MAX_COLS, table.total_data_rows, table.total_cols
                ));
                body.push_str(&format!(
                    "\n\n… (tabel terpotong: hanya {} dari {} baris data dan {} dari {} kolom yang ditampilkan)",
                    CSV_MAX_ROWS.min(table.total_data_rows),
                    table.total_data_rows,
                    CSV_MAX_COLS.min(table.total_cols),
                    table.total_cols
                ));
            }
            draft = draft
                .meta("Baris data", fmt_num(table.total_data_rows))
                .meta("Kolom", fmt_num(table.total_cols))
                .with_body(body);
            draft.summary = summary_with(info.label, name, &details, truncated);
        }
        _ => {
            warnings.push(
                "CSV tidak bisa diparse sebagai tabel (tanda kutip tidak tertutup); ditampilkan sebagai teks mentah."
                    .to_string(),
            );
            let chars = char_count(raw.text.trim_end());
            draft = draft
                .meta("Baris", fmt_num(raw.text.lines().count()))
                .with_body(raw.text.trim_end().to_string());
            draft.summary = summary_with(
                info.label,
                name,
                &format!("teks mentah, {} karakter", fmt_num(chars)),
                truncated,
            );
        }
    }
    draft.warnings = warnings;
    draft.truncated = truncated;
    finish(name, draft, opts)
}

// ─────────────────────────────── images ─────────────────────────────────────

fn effective_image_max_dim(opts: &ReadOptions) -> u32 {
    if opts.image_max_dim == 0 {
        media::MAX_IMAGE_DIM
    } else {
        opts.image_max_dim.min(8192)
    }
}

fn expected_image_format(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "jpg" | "jpeg" | "jfif" => "JPEG",
        "png" | "apng" => "PNG",
        "webp" => "WebP",
        "gif" => "GIF",
        "bmp" => "BMP",
        "tif" | "tiff" => "TIFF",
        "ico" => "ICO",
        "svg" => "SVG",
        "avif" => "AVIF",
        "heic" | "heif" => "HEIC",
        _ => return None,
    })
}

fn image_mismatch(ext: &str, actual: &str) -> Option<String> {
    let expected = expected_image_format(ext)?;
    if actual.is_empty() || actual.eq_ignore_ascii_case(expected) {
        return None;
    }
    // HEIF containers may be reported as HEIC (or vice versa) by different
    // decoders; do not flag those as a lie.
    if ext == "heif" && actual.eq_ignore_ascii_case("HEIC") {
        return None;
    }
    Some(format!(
        "Ekstensi .{} tetapi isi file sebenarnya {} (bukan {}).",
        ext, actual, expected
    ))
}

struct EncodedImage {
    mime: &'static str,
    data_url: String,
    width: u32,
    height: u32,
    exceeded: bool,
}

fn fit_dims(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w.max(1), h.max(1));
    }
    let longest = w.max(h);
    if longest <= max_dim {
        return (w, h);
    }
    let scale = max_dim as f64 / longest as f64;
    let nw = ((w as f64 * scale).round() as u32).clamp(1, max_dim);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, max_dim);
    (nw, nh)
}

/// Flatten straight-alpha RGBA over a white background and return RGB bytes.
fn flatten_over_white(img: &image::RgbaImage) -> image::RgbImage {
    let (w, h) = img.dimensions();
    let mut rgb: Vec<u8> = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in img.pixels() {
        let a = px[3] as u32;
        let blend = |c: u8| -> u8 { ((c as u32 * a + 255 * (255 - a)) / 255) as u8 };
        rgb.push(blend(px[0]));
        rgb.push(blend(px[1]));
        rgb.push(blend(px[2]));
    }
    image::RgbImage::from_raw(w, h, rgb).unwrap_or_else(|| image::RgbImage::new(w.max(1), h.max(1)))
}

fn encode_jpeg(img: &image::RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = flatten_over_white(img);
    let mut buf: Vec<u8> = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode_image(&image::DynamicImage::ImageRgb8(rgb))
        .map_err(|e| format!("encoder JPEG gagal: {e}"))?;
    Ok(buf)
}

fn encode_png(img: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    image::DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| format!("encoder PNG gagal: {e}"))?;
    Ok(buf)
}

fn make_data_url(mime: &str, bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{};base64,{}", mime, encoded)
}

/// Encode one RGBA frame as JPEG (quality ~85) or PNG, shrinking dimensions
/// and stepping quality down until the data URL fits `max_bytes`. Returns the
/// smallest attempt found; `exceeded` is true only when even the smallest
/// attempt (16 px, lowest quality) is still over the target.
fn fit_encoded(
    base: &image::RgbaImage,
    max_bytes: usize,
    png: bool,
) -> Result<EncodedImage, String> {
    let max_bytes = max_bytes.max(1);
    let (bw, bh) = base.dimensions();
    let qualities: &[u8] = if png { &[0] } else { &[85, 70, 55, 40] };
    let mime = if png { "image/png" } else { "image/jpeg" };
    let mut best: Option<EncodedImage> = None;
    let mut w = bw.max(1);
    let mut h = bh.max(1);
    for round in 0..8 {
        let img = if (w, h) == (bw, bh) {
            base.clone()
        } else {
            image::imageops::resize(base, w, h, image::imageops::FilterType::Lanczos3)
        };
        let mut round_last = 0usize;
        for &quality in qualities {
            let bytes = if png {
                encode_png(&img)?
            } else {
                encode_jpeg(&img, quality)?
            };
            let url = make_data_url(mime, &bytes);
            let exceeded = url.len() > max_bytes;
            round_last = url.len();
            let enc = EncodedImage {
                mime,
                data_url: url,
                width: img.width(),
                height: img.height(),
                exceeded,
            };
            if !exceeded {
                return Ok(enc);
            }
            if best
                .as_ref()
                .map(|b| enc.data_url.len() < b.data_url.len())
                .unwrap_or(true)
            {
                best = Some(enc);
            }
        }
        if round == 7 {
            break;
        }
        let ratio = max_bytes as f64 / round_last.max(1) as f64;
        let scale = ratio.sqrt().clamp(0.35, 0.8);
        let nw = ((w as f64 * scale).round() as u32).max(16).min(w);
        let nh = ((h as f64 * scale).round() as u32).max(16).min(h);
        if nw == w && nh == h {
            break;
        }
        w = nw;
        h = nh;
    }
    Ok(best.unwrap_or(EncodedImage {
        mime,
        data_url: String::new(),
        width: w,
        height: h,
        exceeded: true,
    }))
}

/// Resize a decoded RGBA frame to fit `max_dim` and encode it to a data URL
/// within `max_bytes`. JPEG is preferred; PNG is tried when JPEG fails or when
/// JPEG cannot reach the byte target.
fn encode_frame_to_fit(
    frame: &media::RgbaFrame,
    max_dim: u32,
    max_bytes: usize,
) -> Result<EncodedImage, String> {
    let w = frame.width;
    let h = frame.height;
    if w == 0 || h == 0 {
        return Err("frame gambar berukuran 0".to_string());
    }
    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    if frame.rgba.len() < expected {
        return Err("data piksel gambar tidak lengkap".to_string());
    }
    let raw = image::RgbaImage::from_raw(w, h, frame.rgba[..expected].to_vec())
        .ok_or_else(|| "data piksel gambar tidak valid".to_string())?;
    let max_dim = max_dim.max(1);
    let (fw, fh) = fit_dims(w, h, max_dim);
    let base = if (fw, fh) != (w, h) {
        image::imageops::resize(&raw, fw, fh, image::imageops::FilterType::Lanczos3)
    } else {
        raw
    };
    match fit_encoded(&base, max_bytes, false) {
        Ok(jpeg) if !jpeg.exceeded => Ok(jpeg),
        Ok(jpeg) => match fit_encoded(&base, max_bytes, true) {
            Ok(png) if !png.exceeded => Ok(png),
            Ok(png) => Ok(if png.data_url.len() < jpeg.data_url.len() {
                png
            } else {
                jpeg
            }),
            Err(_) => Ok(jpeg),
        },
        Err(jpeg_err) => match fit_encoded(&base, max_bytes, true) {
            Ok(png) => Ok(png),
            Err(png_err) => Err(format!(
                "gagal mengencode gambar (JPEG: {jpeg_err}; PNG: {png_err})"
            )),
        },
    }
}

fn image_error(action: &str, name: &str, detail: &str) -> String {
    let detail = detail.trim().trim_end_matches('.');
    format!(
        "Gagal {} gambar '{}': {}. Pastikan file gambar valid dan tidak rusak, atau buka di aplikasi eksternal.",
        action, name, detail
    )
}

fn read_image(
    path: &Path,
    name: &str,
    ext: &str,
    original_bytes: u64,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    let probe =
        media::image::probe_file(path).map_err(|e| image_error("membaca", name, &e.message))?;
    let max_dim = effective_image_max_dim(opts);
    let decode_dim = max_dim.min(media::MAX_IMAGE_DIM).max(1);
    let decoded = media::image::decode_file(path, decode_dim)
        .map_err(|e| image_error("mendekode", name, &e.message))?;
    let frame = decoded
        .frames
        .first()
        .ok_or_else(|| format!("Gambar '{}' tidak memiliki frame yang bisa dibaca.", name))?;
    let orig_w = probe.width.filter(|v| *v > 0).unwrap_or(frame.width);
    let orig_h = probe.height.filter(|v| *v > 0).unwrap_or(frame.height);
    let decoded_frames = decoded.frames.len() as u32;
    let frame_count = probe
        .frames
        .unwrap_or(decoded_frames)
        .max(decoded_frames)
        .max(if probe.animated { 2 } else { 1 });
    let animated = probe.animated || decoded_frames > 1;

    let real_format = if probe.format.trim().is_empty() {
        decoded.format.clone()
    } else {
        probe.format.clone()
    };
    let mut warnings: Vec<String> = Vec::new();
    if let Some(w) = image_mismatch(ext, &real_format) {
        warnings.push(w);
    }

    let mut images: Vec<ImageAttachment> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut att_w = orig_w;
    let mut att_h = orig_h;
    let mut summary_status = "tidak dilampirkan";
    let mut lampiran_meta = "tidak ada".to_string();

    if !opts.allow_images {
        warnings.push(
            "Profil model aktif tidak mendukung vision; gambar tidak dilampirkan.".to_string(),
        );
        notes.push(
            "Profil model aktif tidak mendukung vision, jadi gambar tidak dilampirkan. Aktifkan opsi \"Supports vision\" pada profil model aktif (Settings → Model) agar gambar bisa dibaca langsung, atau minta user memakai tool `tampilkan` untuk menampilkan gambar di jendela pratinjau.".to_string(),
        );
        summary_status = "vision nonaktif";
    } else if opts.max_images == 0 {
        warnings.push(
            "Batas lampiran gambar (max_images=0) membuat gambar tidak dilampirkan.".to_string(),
        );
        notes.push("Batas lampiran gambar (max_images=0) tercapai; gambar tidak dilampirkan ke model vision.".to_string());
    } else {
        let enc = encode_frame_to_fit(frame, max_dim, opts.image_max_bytes)
            .map_err(|e| format!("Gagal menyiapkan lampiran gambar '{}': {}.", name, e))?;
        att_w = enc.width;
        att_h = enc.height;
        let mime_label = if enc.mime == "image/png" {
            "PNG"
        } else {
            "JPEG"
        };
        let frame_suffix = if animated {
            format!(", {} frame", frame_count)
        } else {
            String::new()
        };
        let label = format!(
            "Gambar: {} ({} {}x{}{})",
            name, real_format, att_w, att_h, frame_suffix
        );
        if enc.exceeded {
            warnings.push(format!(
                "Gambar tetap melebihi target {} byte setelah dikompresi ({} byte); dilampirkan pada ukuran terkecil yang bisa dicapai.",
                opts.image_max_bytes,
                enc.data_url.len()
            ));
        }
        notes.push(format!(
            "Gambar dilampirkan ke model vision sebagai lampiran ({} {}x{}).",
            mime_label, att_w, att_h
        ));
        if (att_w, att_h) != (orig_w, orig_h) {
            notes.push(format!(
                "Dimensi disesuaikan dari {}x{} menjadi {}x{} (batas sisi terpanjang {} px).",
                orig_w, orig_h, att_w, att_h, max_dim
            ));
        }
        if animated {
            notes.push(format!(
                "Gambar animasi ({} frame); hanya frame pertama yang dilampirkan.",
                frame_count
            ));
        }
        lampiran_meta = format!("1 gambar ({} {}x{})", mime_label, att_w, att_h);
        summary_status = "dilampirkan";
        images.push(ImageAttachment {
            mime: enc.mime.to_string(),
            data_url: enc.data_url,
            label,
            width: att_w,
            height: att_h,
        });
    }
    if animated && (images.is_empty() || !opts.allow_images || opts.max_images == 0) {
        notes.push(format!("Gambar animasi ({} frame).", frame_count));
    }

    let dimensi = if images.is_empty() || (att_w, att_h) == (orig_w, orig_h) {
        format!("{}x{}", orig_w, orig_h)
    } else {
        format!("{}x{} (lampiran {}x{})", orig_w, orig_h, att_w, att_h)
    };
    let frame_suffix = if animated {
        format!(", {} frame", frame_count)
    } else {
        String::new()
    };
    let summary = format!(
        "Gambar: {} ({} {}x{}{}; {})",
        name, real_format, att_w, att_h, frame_suffix, summary_status
    );
    let mut draft = Draft::new("image", format!("Gambar {}", real_format), summary)
        .meta(
            "Ukuran",
            format!("{} ({} byte)", human_bytes(original_bytes), original_bytes),
        )
        .meta("Dimensi", dimensi)
        .meta("Lampiran", lampiran_meta)
        .with_body(notes.join(" "));
    if animated {
        draft = draft.meta(
            "Animasi",
            format!("{} frame (hanya frame pertama yang diproses)", frame_count),
        );
    }
    draft.images = images;
    draft.warnings = warnings;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── PDF ────────────────────────────────────────

fn pdf_probe_error(name: &str, detail: &str) -> String {
    let low = detail.to_ascii_lowercase();
    let detail = detail.trim().trim_end_matches('.');
    if low.contains("poppler-utils") || low.contains("pdfinfo)") {
        return "Membaca PDF butuh poppler-utils (pdfinfo, pdftotext, pdftoppm), yang tidak terpasang di sistem ini. Pasang paket poppler-utils atau buka PDF di aplikasi eksternal.".to_string();
    }
    if low.contains("password") || low.contains("encrypted") {
        return format!(
            "PDF '{}' terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung. Buka di aplikasi PDF eksternal atau hapus kata sandinya lalu simpan ulang.",
            name
        );
    }
    format!(
        "Gagal membaca PDF '{}': {}. Pastikan file PDF tidak rusak; coba buka di aplikasi eksternal.",
        name, detail
    )
}

fn page_list(pages: &[u32], limit: usize) -> String {
    let shown: Vec<String> = pages.iter().take(limit).map(|p| p.to_string()).collect();
    let mut out = format!("halaman {}", shown.join(", "));
    if pages.len() > limit {
        out.push_str(&format!(", … (+{} lain)", pages.len() - limit));
    }
    out
}

struct PdfContent {
    body: String,
    images: Vec<ImageAttachment>,
    pages: u32,
    shown_pages: u32,
    scan_pages: Vec<u32>,
    attached_pages: Vec<u32>,
    title: Option<String>,
    truncated: bool,
}

/// Extract PDF text via `pdftotext -layout`, split pages on form-feed and
/// render short/empty ("scanned") pages as vision attachments when allowed.
/// `label_prefix` is `"PDF"` for PDFs and the document format (e.g. `"DOCX"`)
/// when a converted Office document is read through this helper.
fn extract_pdf_content(
    pdf_path: &Path,
    display: &str,
    label_prefix: &str,
    opts: &ReadOptions,
    warnings: &mut Vec<String>,
) -> Result<PdfContent, String> {
    let probe =
        media::pdf::probe_file(pdf_path).map_err(|e| pdf_probe_error(display, &e.message))?;
    let pages = probe.pages;
    let page_limit: u32 = (opts.max_pdf_pages.max(1) as u32).min(pages);
    let shown_pages = page_limit;
    let mut truncated = shown_pages < pages;
    if shown_pages < pages {
        warnings.push(format!(
            "PDF memiliki {} halaman; hanya {} halaman pertama yang diekstrak (batas max_pdf_pages={}).",
            pages, shown_pages, opts.max_pdf_pages
        ));
    }
    if probe.encrypted {
        warnings.push(
            "PDF terenkripsi (dibatasi pemilik); teks diekstrak sebatas diizinkan.".to_string(),
        );
    }
    let pdftotext = find_in_path(&["pdftotext"]).ok_or_else(|| {
        "Membaca teks PDF butuh pdftotext (poppler-utils), yang tidak terpasang di sistem ini. Pasang paket poppler-utils atau buka PDF di aplikasi eksternal.".to_string()
    })?;
    let page_range = page_limit.to_string();
    let args: Vec<OsString> = vec![
        OsString::from("-layout"),
        OsString::from("-enc"),
        OsString::from("UTF-8"),
        OsString::from("-f"),
        OsString::from("1"),
        OsString::from("-l"),
        OsString::from(page_range),
        pdf_path.as_os_str().to_os_string(),
        OsString::from("-"),
    ];
    let stdout_cap = text_read_budget(opts.max_chars).max(256 * 1024);
    let result = run_command(&pdftotext, &args, stdout_cap, 256 * 1024, PDF_TEXT_TIMEOUT)
        .map_err(|e| format!("Gagal menjalankan pdftotext untuk '{}': {}.", display, e))?;
    if result.timed_out {
        return Err(format!(
            "Membaca teks PDF '{}' melebihi batas waktu {} detik. File mungkin terlalu besar atau rusak; coba buka di aplikasi eksternal.",
            display,
            PDF_TEXT_TIMEOUT.as_secs()
        ));
    }
    if !result.success {
        let detail = result.error_detail();
        let low = format!("{} {}", detail, result.stderr_lossy()).to_ascii_lowercase();
        if low.contains("password") || low.contains("encrypted") {
            return Err(format!(
                "PDF '{}' terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung. Buka di aplikasi PDF eksternal atau hapus kata sandinya lalu simpan ulang.",
                display
            ));
        }
        return Err(format!(
            "Gagal mengekstrak teks PDF '{}': {}. Pastikan file PDF tidak rusak; coba buka di aplikasi eksternal.",
            display, detail
        ));
    }
    if result.stdout_truncated {
        truncated = true;
        warnings.push("Teks PDF melebihi batas baca; hanya bagian awal yang diproses.".to_string());
    }

    // Split pages on form-feed (`\x0c`) and drop the single trailing empty chunk
    // produced by the final form-feed.
    let raw_text = result.stdout_lossy();
    let mut page_texts: Vec<String> = raw_text.split('\x0c').map(|s| s.to_string()).collect();
    if page_texts.len() > 1
        && page_texts
            .last()
            .map(|s| s.trim().is_empty())
            .unwrap_or(false)
    {
        page_texts.pop();
    }
    page_texts.truncate(page_limit as usize);
    while page_texts.len() < page_limit as usize {
        page_texts.push(String::new());
    }

    let is_scan = |text: &str| text.trim().chars().count() < SCAN_TEXT_MIN_CHARS;
    let scan_pages: Vec<u32> = (1..=page_limit)
        .filter(|p| is_scan(&page_texts[(*p - 1) as usize]))
        .collect();

    // Choose which scanned pages to render as attachments.
    let mut attached_pages: Vec<u32> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();
    let mut failed_pages: Vec<u32> = Vec::new();
    let mut limit_skipped: Vec<u32> = Vec::new();
    if !scan_pages.is_empty() && opts.allow_images {
        let cap = opts.max_scan_pages.min(opts.max_images);
        // Vision models downscale pages anyway; rendering at 1200 px wide keeps
        // debug builds/tests fast while staying legible for scanned text. If
        // the caller asked for a smaller longest side, honor it (clamped to
        // poppler's minimum render width and resized again before encoding).
        let target_width = effective_image_max_dim(opts)
            .min(media::pdf::DEFAULT_RENDER_WIDTH)
            .clamp(media::pdf::MIN_RENDER_WIDTH, media::pdf::MAX_RENDER_WIDTH);
        let mut attached_budget = cap;
        for page in &scan_pages {
            if attached_budget == 0 {
                limit_skipped.push(*page);
                continue;
            }
            match media::pdf::render_page(pdf_path, *page, target_width) {
                Ok(data) => {
                    let Some(frame) = data.frames.first() else {
                        failed_pages.push(*page);
                        warnings.push(format!(
                            "Halaman {} PDF tidak menghasilkan gambar saat dirender.",
                            page
                        ));
                        continue;
                    };
                    match encode_frame_to_fit(
                        frame,
                        effective_image_max_dim(opts),
                        opts.image_max_bytes,
                    ) {
                        Ok(enc) => {
                            if enc.exceeded {
                                warnings.push(format!(
                                    "Halaman {} {} dirender tetapi tetap melebihi target {} byte setelah kompresi ({} byte); dilampirkan pada ukuran terkecil.",
                                    page,
                                    label_prefix,
                                    opts.image_max_bytes,
                                    enc.data_url.len()
                                ));
                            }
                            images.push(ImageAttachment {
                                mime: enc.mime.to_string(),
                                data_url: enc.data_url,
                                label: format!("{} halaman {} (scan)", label_prefix, page),
                                width: enc.width,
                                height: enc.height,
                            });
                            attached_pages.push(*page);
                            attached_budget = attached_budget.saturating_sub(1);
                        }
                        Err(e) => {
                            failed_pages.push(*page);
                            warnings.push(format!(
                                "Gagal menyiapkan gambar halaman {} {}: {}.",
                                page, label_prefix, e
                            ));
                        }
                    }
                }
                Err(e) => {
                    failed_pages.push(*page);
                    warnings.push(format!(
                        "Gagal merender halaman {} {} sebagai gambar: {}.",
                        page,
                        label_prefix,
                        e.message.trim().trim_end_matches('.')
                    ));
                }
            }
        }
        if !limit_skipped.is_empty() {
            truncated = true;
            warnings.push(format!(
                "Hanya {} dari {} halaman scan yang dilampirkan (batas max_scan_pages={} / max_images={}).",
                attached_pages.len(),
                scan_pages.len(),
                opts.max_scan_pages,
                opts.max_images
            ));
        }
        if scan_pages.len() as u32 == shown_pages && !scan_pages.is_empty() {
            warnings.push(format!(
                "PDF tampak hasil pindai: tidak ada teks yang bisa diekstrak; {} halaman dilampirkan sebagai gambar ke model vision.",
                attached_pages.len()
            ));
        }
    } else if !scan_pages.is_empty() && !opts.allow_images {
        let list = page_list(&scan_pages, 10);
        warnings.push(format!(
            "PDF tampak hasil pindai: {} halaman tanpa teks ({}). Profil model aktif tidak mendukung vision, jadi halaman scan tidak dilampirkan; aktifkan opsi Supports vision pada profil model atau minta user membuka PDF di aplikasi eksternal.",
            scan_pages.len(),
            list
        ));
    }

    let attached_set: HashSet<u32> = attached_pages.iter().copied().collect();
    let failed_set: HashSet<u32> = failed_pages.iter().copied().collect();
    let scan_set: HashSet<u32> = scan_pages.iter().copied().collect();
    let mut body = String::new();
    for idx in 0..page_limit as usize {
        let page = (idx + 1) as u32;
        if idx > 0 {
            body.push('\n');
        }
        body.push_str(&format!("--- Halaman {} ---\n", page));
        let text = page_texts[idx].trim();
        if !text.is_empty() {
            body.push_str(text);
            body.push('\n');
        }
        if scan_set.contains(&page) {
            if attached_set.contains(&page) {
                body.push_str(&format!(
                    "[Halaman ini tampak hasil pindai (teks sangat sedikit); dilampirkan sebagai gambar ke model vision ({} halaman {} (scan)).]\n",
                    label_prefix, page
                ));
            } else if !opts.allow_images {
                body.push_str(
                    "[Halaman ini tampak hasil pindai (teks sangat sedikit); tidak dilampirkan karena profil model aktif tidak mendukung vision.]\n",
                );
            } else if failed_set.contains(&page) {
                body.push_str(&format!(
                    "[Halaman ini tampak hasil pindai (teks sangat sedikit); tidak dilampirkan karena render halaman {} gagal.]\n",
                    page
                ));
            } else {
                body.push_str(&format!(
                    "[Halaman ini tampak hasil pindai (teks sangat sedikit); tidak dilampirkan karena batas halaman scan/lampiran gambar (max_scan_pages={}, max_images={}) tercapai.]\n",
                    opts.max_scan_pages, opts.max_images
                ));
            }
        }
    }
    if !attached_pages.is_empty() {
        let list: Vec<String> = attached_pages
            .iter()
            .map(|p| format!("{} halaman {} (scan)", label_prefix, p))
            .collect();
        body.push_str(&format!("\nLampiran gambar: {}.\n", list.join(", ")));
    }
    Ok(PdfContent {
        body,
        images,
        pages,
        shown_pages,
        scan_pages,
        attached_pages,
        title: probe.title.clone().filter(|t| !t.trim().is_empty()),
        truncated,
    })
}

fn pdf_summary(pages: u32, shown_pages: u32, scan_count: usize, attached: usize) -> String {
    let mut bits: Vec<String> = Vec::new();
    if shown_pages < pages {
        bits.push(format!("menampilkan {} dari {} hlm", shown_pages, pages));
    }
    if attached > 0 {
        if attached == scan_count {
            bits.push(format!("{} halaman scan dilampirkan", attached));
        } else {
            bits.push(format!(
                "{} dari {} halaman scan dilampirkan",
                attached, scan_count
            ));
        }
    } else if scan_count > 0 {
        bits.push(format!("{} halaman scan tidak dilampirkan", scan_count));
    }
    if bits.is_empty() {
        format!("PDF {} hlm", pages)
    } else {
        format!("PDF {} hlm ({})", pages, bits.join("; "))
    }
}

fn read_pdf(
    path: &Path,
    name: &str,
    original_bytes: u64,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    let mut warnings: Vec<String> = Vec::new();
    let content = extract_pdf_content(path, name, "PDF", opts, &mut warnings)?;
    let summary = pdf_summary(
        content.pages,
        content.shown_pages,
        content.scan_pages.len(),
        content.attached_pages.len(),
    );
    let mut draft = Draft::new("pdf", "PDF", summary)
        .meta(
            "Ukuran",
            format!("{} ({} byte)", human_bytes(original_bytes), original_bytes),
        )
        .meta("Halaman", fmt_num(content.pages as usize));
    if content.shown_pages < content.pages {
        draft = draft.meta(
            "Halaman ditampilkan",
            format!(
                "{} pertama (batas max_pdf_pages={})",
                content.shown_pages, opts.max_pdf_pages
            ),
        );
    }
    if let Some(title) = &content.title {
        draft = draft.meta("Judul", title.clone());
    }
    draft = draft.meta(
        "Lampiran gambar",
        if content.images.is_empty() {
            "tidak ada".to_string()
        } else {
            format!("{} halaman scan", content.images.len())
        },
    );
    draft = draft.with_body(content.body);
    draft.images = content.images;
    draft.warnings = warnings;
    draft.truncated = content.truncated;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── Office ─────────────────────────────────────

fn office_kind(real_format: &str) -> &'static str {
    match real_format.to_ascii_lowercase().as_str() {
        "docx" => "docx",
        "xlsx" => "xlsx",
        "pptx" => "pptx",
        "odt" => "odt",
        "ods" => "ods",
        "odp" => "odp",
        "rtf" => "rtf",
        "doc" => "doc",
        "xls" => "xls",
        "ppt" => "ppt",
        _ => "docx",
    }
}

fn is_legacy_office_format(real_format: &str) -> bool {
    matches!(
        real_format.to_ascii_lowercase().as_str(),
        "doc" | "xls" | "ppt"
    )
}

fn office_probe_error(name: &str, detail: &str) -> String {
    let low = detail.to_ascii_lowercase();
    let detail = detail.trim().trim_end_matches('.');
    if low.contains("encrypted") || low.contains("password") {
        return format!(
            "Dokumen Office '{}' terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung. Buka di aplikasi eksternal atau hapus proteksinya lalu simpan ulang.",
            name
        );
    }
    format!(
        "Gagal membaca dokumen Office '{}': {}. Pastikan file tidak rusak dan formatnya didukung (.docx/.xlsx/.pptx/.odt/.ods/.odp/.rtf); file lama .doc/.xls/.ppt perlu dikonversi ke format modern.",
        name, detail
    )
}

fn legacy_office_error(name: &str, real_format: &str) -> String {
    let (what, target, app) = match real_format.to_ascii_lowercase().as_str() {
        "doc" => (
            "Word 97-2003 (.doc)",
            ".docx",
            "LibreOffice Writer atau Microsoft Word",
        ),
        "xls" => (
            "Excel 97-2003 (.xls)",
            ".xlsx",
            "LibreOffice Calc atau Microsoft Excel",
        ),
        "ppt" => (
            "PowerPoint 97-2003 (.ppt)",
            ".pptx",
            "LibreOffice Impress atau Microsoft PowerPoint",
        ),
        _ => ("Office lama", "format modern", "aplikasi Office"),
    };
    format!(
        "File '{}' berformat {} (Office lama) dan membutuhkan LibreOffice untuk dibaca, tetapi LibreOffice tidak terpasang di sistem ini. Konversi file ke {} terlebih dahulu (mis. buka di {} lalu Save As {}), atau buka file di aplikasi eksternal.",
        name, what, target, app, target
    )
}

fn office_load_error(name: &str, real_format: &str, detail: &str) -> String {
    let low = detail.to_ascii_lowercase();
    let detail = detail.trim().trim_end_matches('.');
    if low.contains("libreoffice") && (low.contains("not installed") || low.contains("not found")) {
        return legacy_office_error(name, real_format);
    }
    if low.contains("encrypted") || low.contains("password") {
        return format!(
            "Dokumen Office '{}' ({}) terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung. Buka di aplikasi eksternal atau hapus proteksinya lalu simpan ulang.",
            name, real_format
        );
    }
    format!(
        "Gagal mengekstrak teks dari '{}' ({}): {}. Pastikan dokumen tidak rusak/terenkripsi; coba buka di aplikasi eksternal atau simpan ulang dalam format modern.",
        name, real_format, detail
    )
}

fn read_office(
    path: &Path,
    name: &str,
    ext: &str,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    let probe =
        media::office::probe_file(path).map_err(|e| office_probe_error(name, &e.message))?;
    let real_format = probe.format.clone();
    let kind = office_kind(&real_format);
    let mut warnings: Vec<String> = Vec::new();
    let ext_lower = ext.to_ascii_lowercase();
    let real_lower = real_format.to_ascii_lowercase();
    if !ext_lower.is_empty()
        && ext_lower != real_lower
        && !(is_legacy_office_format(&real_format) && is_legacy_office_format(&ext_lower))
        && !(ext_lower == "rtf" && real_lower == "rtf")
    {
        warnings.push(format!(
            "Ekstensi .{} tetapi isi file sebenarnya {}; diproses sebagai {}.",
            ext_lower, real_format, real_format
        ));
    }
    let cache_dir = opts.cache_dir.join("office");
    if let Err(e) = fs::create_dir_all(&cache_dir) {
        warnings.push(format!(
            "Tidak bisa membuat folder cache Office '{}': {e}; ekstraksi tetap dicoba.",
            cache_dir.display()
        ));
    }
    let preview = media::office::load(path, &cache_dir)
        .map_err(|e| office_load_error(name, &real_format, &e.message))?;
    match preview {
        media::office::OfficePreview::Markdown { text, note } => {
            if !note.trim().is_empty() {
                warnings.push(note);
            }
            let body = text.trim_end().to_string();
            let chars = char_count(&body);
            let truncated = chars > opts.max_chars;
            if body.is_empty() {
                warnings.push("Dokumen tidak berisi teks yang bisa diekstrak.".to_string());
            }
            let summary = summary_with(
                &real_format,
                name,
                &format!("{} karakter", fmt_num(chars)),
                truncated,
            );
            let mut draft = Draft::new(kind, real_format.clone(), summary)
                .meta(
                    "Ukuran",
                    format!(
                        "{} ({} byte)",
                        human_bytes(fs::metadata(path).map(|m| m.len()).unwrap_or(0)),
                        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
                    ),
                )
                .meta("Karakter", fmt_num(chars))
                .with_body(if body.is_empty() {
                    "(Tidak ada teks yang bisa diekstrak dari dokumen ini.)".to_string()
                } else {
                    body
                });
            draft.warnings = warnings;
            draft.truncated = truncated;
            Ok(finish(name, draft, opts))
        }
        media::office::OfficePreview::Pdf {
            path: pdf_path,
            pages,
            title,
        } => {
            warnings.push(format!(
                "Dokumen dikonversi ke PDF lewat LibreOffice untuk mengekstrak teks ({} halaman).",
                pages
            ));
            let content = extract_pdf_content(&pdf_path, name, &real_format, opts, &mut warnings)?;
            let chars = char_count(content.body.trim_end());
            let truncated = content.truncated || chars > opts.max_chars;
            let summary = summary_with(
                &real_format,
                name,
                &format!("{} karakter", fmt_num(chars)),
                truncated,
            );
            let mut draft = Draft::new(kind, real_format.clone(), summary)
                .meta("Halaman", fmt_num(content.pages as usize))
                .meta("Karakter", fmt_num(chars))
                .with_body(content.body);
            let title = title.or(content.title);
            if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
                draft = draft.meta("Judul", t);
            }
            if !content.images.is_empty() {
                draft = draft.meta(
                    "Lampiran gambar",
                    format!("{} halaman scan", content.images.len()),
                );
            }
            draft.images = content.images;
            draft.warnings = warnings;
            draft.truncated = truncated;
            Ok(finish(name, draft, opts))
        }
    }
}

// ─────────────────────────────── EPUB ───────────────────────────────────────

const EPUB_PY: &str = r##"import sys, json, zipfile, posixpath, re
import xml.etree.ElementTree as ET
from html.parser import HTMLParser

BLOCK_TAGS = {
    'p','div','section','article','header','footer','main','aside','nav','blockquote','pre',
    'table','ul','ol','dl','dt','dd','figure','figcaption','h1','h2','h3','h4','h5','h6','tr'
}
SKIP_TAGS = {'script','style','head','svg','noscript','template'}

class TextExtractor(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts = []
        self.skip = 0
    def handle_starttag(self, tag, attrs):
        tag = tag.lower()
        if tag in SKIP_TAGS:
            self.skip += 1
            return
        if self.skip:
            return
        if tag == 'li':
            self.parts.append('\n- ')
        elif tag in BLOCK_TAGS:
            self.parts.append('\n')
    def handle_startendtag(self, tag, attrs):
        tag = tag.lower()
        if tag in SKIP_TAGS or self.skip:
            return
        if tag in ('br', 'hr'):
            self.parts.append('\n')
    def handle_endtag(self, tag):
        tag = tag.lower()
        if tag in SKIP_TAGS:
            if self.skip:
                self.skip -= 1
            return
        if self.skip:
            return
        if tag in BLOCK_TAGS or tag == 'li':
            self.parts.append('\n')
    def handle_data(self, data):
        if self.skip:
            return
        self.parts.append(re.sub(r'\s+', ' ', data))

def strip_xhtml(markup):
    parser = TextExtractor()
    try:
        parser.feed(markup)
        parser.close()
    except Exception:
        pass
    raw = ''.join(parser.parts)
    lines = []
    for line in raw.split('\n'):
        line = re.sub(r'[ \t]+', ' ', line).strip()
        if line:
            lines.append(line)
    return '\n'.join(lines)

def local(tag):
    return tag.rsplit('}', 1)[-1] if '}' in tag else tag

def text_of(el):
    return ''.join(el.itertext()).strip() if el is not None else ''

def main():
    path = sys.argv[1]
    max_chars = int(sys.argv[2])
    max_entry_bytes = int(sys.argv[3])
    result = {'title': '', 'author': '', 'sections': [], 'skipped': [], 'truncated': False}
    try:
        zf = zipfile.ZipFile(path)
    except Exception as e:
        print(json.dumps({'error': 'bukan arsip ZIP/EPUB yang valid (' + str(e) + ')'}))
        return
    with zf:
        names = set(zf.namelist())
        container = 'META-INF/container.xml'
        if container not in names:
            print(json.dumps({'error': 'META-INF/container.xml tidak ditemukan; file ini bukan EPUB yang valid'}))
            return
        try:
            croot = ET.fromstring(zf.read(container))
            opf_path = None
            for el in croot.iter():
                if local(el.tag) == 'rootfile':
                    opf_path = el.attrib.get('full-path') or el.attrib.get('fullpath')
                    if opf_path:
                        break
        except Exception as e:
            print(json.dumps({'error': 'META-INF/container.xml rusak: ' + str(e)}))
            return
        if not opf_path:
            print(json.dumps({'error': 'rootfile OPF tidak ditemukan di META-INF/container.xml'}))
            return
        if opf_path not in names:
            match = None
            for n in names:
                if n.lower() == opf_path.lower():
                    match = n
                    break
            if match is None:
                print(json.dumps({'error': 'file OPF tidak ditemukan di dalam EPUB: ' + opf_path}))
                return
            opf_path = match
        try:
            opf = ET.fromstring(zf.read(opf_path))
        except Exception as e:
            print(json.dumps({'error': 'OPF rusak: ' + str(e)}))
            return
        base = posixpath.dirname(opf_path)
        manifest = {}
        spine = []
        for el in opf.iter():
            name = local(el.tag)
            if name == 'title' and not result['title']:
                result['title'] = ' '.join(text_of(el).split())
            elif name == 'creator':
                creator = ' '.join(text_of(el).split())
                if creator:
                    result['author'] = (result['author'] + ', ' + creator) if result['author'] else creator
            elif name == 'item':
                iid = el.attrib.get('id')
                if iid:
                    manifest[iid] = {
                        'href': el.attrib.get('href') or '',
                        'media': el.attrib.get('media-type') or '',
                        'props': el.attrib.get('properties') or ''
                    }
            elif name == 'itemref':
                idref = el.attrib.get('idref')
                if idref:
                    spine.append(idref)
        order = []
        for idref in spine:
            item = manifest.get(idref)
            if not item:
                continue
            if 'nav' in item['props'].split():
                result['skipped'].append(item['href'])
                continue
            order.append((idref, item))
        if not order:
            for iid, item in manifest.items():
                if 'xhtml' in item['media'] or item['href'].lower().endswith(('.xhtml', '.html', '.htm')):
                    if 'nav' in item['props'].split():
                        continue
                    order.append((iid, item))
        if not order:
            print(json.dumps({'error': 'tidak ada halaman XHTML di manifest/spine EPUB'}))
            return
        total = 0
        for iid, item in order:
            if total >= max_chars:
                result['truncated'] = True
                break
            href = item['href'].split('#', 1)[0].split('?', 1)[0]
            entry = posixpath.normpath(posixpath.join(base, href)) if base else posixpath.normpath(href)
            if entry not in names:
                match = None
                for n in names:
                    if n.lower() == entry.lower():
                        match = n
                        break
                if match is None:
                    result['skipped'].append(href)
                    continue
                entry = match
            try:
                with zf.open(entry) as f:
                    raw = f.read(max_entry_bytes + 1)
            except Exception:
                result['skipped'].append(href)
                continue
            if len(raw) > max_entry_bytes:
                raw = raw[:max_entry_bytes]
                result['truncated'] = True
            try:
                markup = raw.decode('utf-8')
            except UnicodeDecodeError:
                markup = raw.decode('utf-8', 'replace')
            text = strip_xhtml(markup)
            if not text:
                result['skipped'].append(href)
                continue
            remain = max_chars - total
            if len(text) > remain:
                text = text[:remain]
                result['truncated'] = True
            if text:
                stem = posixpath.basename(href)
                if '.' in stem:
                    stem = stem.rsplit('.', 1)[0]
                result['sections'].append({'name': stem or iid, 'text': text})
                total += len(text)
    print(json.dumps(result))

main()
"##;

fn python_command() -> Option<PathBuf> {
    find_in_path(&["python3"])
}

fn python_missing_error(what: &str) -> String {
    format!(
        "Membaca {} butuh Python 3 (stdlib), yang tidak ditemukan di sistem ini. Pasang python3 atau buka file di aplikasi eksternal.",
        what
    )
}

fn run_python(script: &str, args: &[OsString], stdout_cap: usize) -> Result<CmdResult, String> {
    let python = python_command().ok_or_else(|| "python3 tidak ditemukan".to_string())?;
    let mut full: Vec<OsString> = vec![OsString::from("-c"), OsString::from(script)];
    full.extend(args.iter().cloned());
    run_command(&python, &full, stdout_cap, 256 * 1024, PYTHON_TIMEOUT)
}

fn read_epub(path: &Path, name: &str, opts: &ReadOptions) -> Result<ReadOutput, String> {
    if python_command().is_none() {
        return Err(python_missing_error("EPUB"));
    }
    let max_chars = opts.max_epub_chars.clamp(1, EPUB_HARD_LIMIT);
    let max_entry_bytes = opts
        .max_epub_chars
        .saturating_mul(4)
        .saturating_add(65_536)
        .clamp(65_536, EPUB_ENTRY_MAX_BYTES);
    let args = vec![
        path.as_os_str().to_os_string(),
        OsString::from(max_chars.to_string()),
        OsString::from(max_entry_bytes.to_string()),
    ];
    let result = run_python(EPUB_PY, &args, 16 * 1024 * 1024)
        .map_err(|e| format!("Gagal menjalankan helper EPUB untuk '{}': {}.", name, e))?;
    if result.timed_out {
        return Err(format!(
            "Membaca EPUB '{}' melebihi batas waktu {} detik; file mungkin terlalu besar atau rusak. Coba buka di aplikasi pembaca EPUB.",
            name,
            PYTHON_TIMEOUT.as_secs()
        ));
    }
    let stdout = result.stdout_lossy();
    let stderr = result.stderr_lossy();
    let value: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        let detail = if stderr.trim().is_empty() {
            result.error_detail()
        } else {
            sanitize_one_line(stderr.trim(), 160)
        };
        format!(
            "Gagal membaca EPUB '{}': helper Python gagal ({}). Pastikan file EPUB tidak rusak.",
            name, detail
        )
    })?;
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Err(format!(
            "Gagal membaca EPUB '{}': {}. Pastikan file adalah EPUB yang valid dan tidak rusak.",
            name,
            err.trim().trim_end_matches('.')
        ));
    }
    let title = value
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| sanitize_one_line(s, 200))
        .filter(|s| !s.is_empty());
    let author = value
        .get("author")
        .and_then(|v| v.as_str())
        .map(|s| sanitize_one_line(s, 200))
        .filter(|s| !s.is_empty());
    let truncated = value
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut sections: Vec<(String, String)> = Vec::new();
    if let Some(arr) = value.get("sections").and_then(|v| v.as_array()) {
        for item in arr {
            let sec_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_one_line(s, 80))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("bagian {}", sections.len() + 1));
            let sec_text = item
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_end()
                .to_string();
            if !sec_text.is_empty() {
                sections.push((sec_name, sec_text));
            }
        }
    }
    let mut warnings: Vec<String> = Vec::new();
    let mut draft = Draft::new("epub", "EPUB", String::new());
    if let Some(title) = &title {
        draft = draft.meta("Judul", title.clone());
    }
    if let Some(author) = &author {
        draft = draft.meta("Penulis", author.clone());
    }
    let mut body = String::new();
    for (idx, (sec_name, sec_text)) in sections.iter().enumerate() {
        body.push_str(&format!("--- Bagian {}: {} ---\n", idx + 1, sec_name));
        body.push_str(sec_text.trim_end());
        body.push_str("\n\n");
    }
    let chars = char_count(body.trim_end());
    let truncated = truncated || chars > max_chars;
    if truncated {
        warnings.push(format!(
            "EPUB dipotong ke batas {} karakter (max_epub_chars).",
            fmt_num(max_chars)
        ));
    }
    if sections.is_empty() {
        warnings.push("Tidak ada teks yang bisa diekstrak dari EPUB ini (mungkin hanya gambar/cover atau struktur tidak dikenal).".to_string());
        body = "(Tidak ada teks yang bisa diekstrak dari EPUB ini.)".to_string();
    } else {
        draft = draft.meta("Bagian", fmt_num(sections.len()));
    }
    let detail = match &title {
        Some(t) => format!(
            "{}, {} karakter",
            truncate_chars_owned(t, 60),
            fmt_num(chars)
        ),
        None => format!("{} karakter", fmt_num(chars)),
    };
    draft.summary = summary_with("EPUB", name, &detail, truncated);
    draft = draft.with_body(body);
    draft.warnings = warnings;
    draft.truncated = truncated || char_count(&draft.body) > opts.max_chars;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── Email ──────────────────────────────────────

const EMAIL_PY: &str = r##"import sys, json, email
from email import policy

def main():
    path = sys.argv[1]
    max_body = int(sys.argv[2])
    max_att_text = int(sys.argv[3])
    try:
        with open(path, 'rb') as f:
            raw = f.read()
    except Exception as e:
        print(json.dumps({'error': 'tidak bisa membaca file: ' + str(e)}))
        return
    try:
        msg = email.message_from_bytes(raw, policy=policy.default)
    except Exception as e:
        print(json.dumps({'error': 'email tidak bisa diparse: ' + str(e)}))
        return
    def hdr(name):
        try:
            val = msg.get(name)
            return '' if val is None else ' '.join(str(val).split())
        except Exception:
            return ''
    headers = {}
    for key in ('From', 'To', 'Cc', 'Subject', 'Date', 'Reply-To'):
        headers[key.lower()] = hdr(key)
    plain = []
    html_parts = []
    attachments = []
    errors = []
    att_budget = [max_att_text]
    def decode_part(part, data):
        charset = None
        try:
            charset = part.get_content_charset()
        except Exception:
            charset = None
        try:
            return data.decode(charset or 'utf-8', errors='replace')
        except LookupError:
            return data.decode('utf-8', errors='replace')
        except Exception:
            return data.decode('utf-8', errors='replace')
    for part in msg.walk():
        if part.is_multipart():
            continue
        try:
            ctype = part.get_content_type()
        except Exception:
            ctype = 'application/octet-stream'
        try:
            disp = part.get_content_disposition()
        except Exception:
            disp = None
        try:
            filename = part.get_filename()
        except Exception:
            filename = None
        try:
            data = part.get_payload(decode=True)
        except Exception as e:
            errors.append(str(e))
            data = None
        if data is None:
            try:
                payload = part.get_payload()
                data = payload.encode('utf-8', errors='replace') if isinstance(payload, str) else b''
            except Exception:
                data = b''
        if isinstance(data, str):
            data = data.encode('utf-8', errors='replace')
        size = len(data)
        is_attachment = (disp == 'attachment') or (filename is not None)
        if is_attachment:
            att = {'filename': filename or '', 'content_type': ctype, 'size': size}
            if ctype.startswith('text/') and 0 < size <= 262144 and att_budget[0] > 0:
                text = decode_part(part, data)
                if len(text) > att_budget[0]:
                    text = text[:att_budget[0]]
                att['text'] = text
                att_budget[0] -= len(text)
            attachments.append(att)
            continue
        if ctype == 'text/plain':
            plain.append(decode_part(part, data))
        elif ctype == 'text/html':
            html_parts.append(decode_part(part, data))
        else:
            attachments.append({'filename': filename or '', 'content_type': ctype, 'size': size})
    body_plain = '\n'.join(x for x in plain if x.strip())
    body_html = '\n'.join(x for x in html_parts if x.strip())
    truncated = False
    if len(body_plain) > max_body:
        body_plain = body_plain[:max_body]
        truncated = True
    if len(body_html) > max_body:
        body_html = body_html[:max_body]
        truncated = True
    print(json.dumps({
        'headers': headers,
        'plain': body_plain,
        'html': body_html,
        'attachments': attachments,
        'errors': errors,
        'truncated': truncated
    }))

try:
    main()
except Exception as e:
    print(json.dumps({'error': str(e)}))
"##;

fn read_email(
    path: &Path,
    name: &str,
    original_bytes: u64,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    if original_bytes > EMAIL_MAX_BYTES {
        return Err(format!(
            "File email '{}' terlalu besar ({}; batas {}). Coba buka di aplikasi email atau pecah file.",
            name,
            human_bytes(original_bytes),
            human_bytes(EMAIL_MAX_BYTES)
        ));
    }
    if python_command().is_none() {
        return Err(python_missing_error("email (.eml)"));
    }
    let max_body = opts
        .max_chars
        .saturating_add(10_000)
        .clamp(10_000, 2_000_000);
    let args = vec![
        path.as_os_str().to_os_string(),
        OsString::from(max_body.to_string()),
        OsString::from(EMAIL_ATTACH_TEXT_MAX_CHARS.to_string()),
    ];
    let result = run_python(EMAIL_PY, &args, 24 * 1024 * 1024)
        .map_err(|e| format!("Gagal menjalankan helper email untuk '{}': {}.", name, e))?;
    if result.timed_out {
        return Err(format!(
            "Membaca email '{}' melebihi batas waktu {} detik; file mungkin terlalu besar atau rusak.",
            name,
            PYTHON_TIMEOUT.as_secs()
        ));
    }
    let stdout = result.stdout_lossy();
    let stderr = result.stderr_lossy();
    let value: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        let detail = if stderr.trim().is_empty() {
            result.error_detail()
        } else {
            sanitize_one_line(stderr.trim(), 160)
        };
        format!(
            "Gagal membaca email '{}': helper Python gagal ({}). Pastikan file .eml valid.",
            name, detail
        )
    })?;
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Err(format!(
            "Gagal membaca email '{}': {}. Pastikan file .eml valid dan tidak rusak.",
            name,
            err.trim().trim_end_matches('.')
        ));
    }
    let hdr = |key: &str| -> String {
        value
            .get("headers")
            .and_then(|h| h.get(key))
            .and_then(|v| v.as_str())
            .map(|s| sanitize_one_line(s, 300))
            .unwrap_or_default()
    };
    let from = hdr("from");
    let to = hdr("to");
    let cc = hdr("cc");
    let subject = hdr("subject");
    let date = hdr("date");
    let reply_to = hdr("reply-to");

    let mut warnings: Vec<String> = Vec::new();
    if let Some(errs) = value.get("errors").and_then(|v| v.as_array()) {
        let list: Vec<String> = errs
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| sanitize_one_line(s, 120))
            .filter(|s| !s.is_empty())
            .take(3)
            .collect();
        if !list.is_empty() {
            warnings.push(format!(
                "Beberapa bagian email tidak bisa diparse: {}.",
                list.join("; ")
            ));
        }
    }
    let plain = value.get("plain").and_then(|v| v.as_str()).unwrap_or("");
    let html = value.get("html").and_then(|v| v.as_str()).unwrap_or("");
    let mut body_text = String::new();
    let mut used_html_fallback = false;
    if !plain.trim().is_empty() {
        body_text = plain.trim_end().to_string();
    } else if !html.trim().is_empty() {
        let (stripped, _title) = strip_html(html);
        body_text = stripped.trim_end().to_string();
        used_html_fallback = true;
    }
    if used_html_fallback {
        warnings.push("Body email hanya tersedia dalam HTML; dikonversi ke teks.".to_string());
    }
    let truncated = value
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if truncated {
        warnings.push(format!(
            "Isi email dipotong ke batas {} karakter.",
            fmt_num(opts.max_chars)
        ));
    }

    // Attachments: metadata listing + inline text for small text attachments.
    let mut att_lines: Vec<String> = Vec::new();
    let mut att_texts: Vec<(String, String)> = Vec::new();
    if let Some(arr) = value.get("attachments").and_then(|v| v.as_array()) {
        for att in arr {
            let filename = att
                .get("filename")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_one_line(s, 120))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(tanpa nama)".to_string());
            let ctype = att
                .get("content_type")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_one_line(s, 80))
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let size = att.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let text = att
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.trim_end().to_string());
            let mut line = format!("- {} ({}, {})", filename, ctype, human_bytes(size));
            if let Some(t) = &text {
                if !t.is_empty() {
                    line.push_str(" — teks disertakan di bawah");
                    att_texts.push((filename.clone(), t.clone()));
                }
            }
            att_lines.push(line);
        }
    }

    let mut body = String::new();
    if body_text.trim().is_empty() {
        body.push_str("(Tidak ada isi teks pada email ini.)\n");
        warnings.push("Email tidak berisi body teks yang bisa diekstrak.".to_string());
    } else {
        body.push_str(body_text.trim_end());
        body.push('\n');
    }
    if !att_lines.is_empty() {
        body.push_str(&format!(
            "\n--- Lampiran ({}) ---\n{}\n",
            att_lines.len(),
            att_lines.join("\n")
        ));
        for (filename, text) in &att_texts {
            body.push_str(&format!(
                "\n--- Lampiran teks: {} ---\n{}\n",
                filename,
                text.trim_end()
            ));
        }
    }
    let attachment_count = att_lines.len();
    let body_chars = char_count(body.trim_end());
    let subject_part = if subject.is_empty() {
        String::new()
    } else {
        format!("Subjek: \"{}\" — ", truncate_chars_owned(&subject, 60))
    };
    let summary = summary_with(
        "Email",
        name,
        &format!("{}{} karakter", subject_part, fmt_num(body_chars)),
        truncated,
    );
    let mut draft = Draft::new("email", "Email (EML)", summary).meta(
        "Ukuran",
        format!("{} ({} byte)", human_bytes(original_bytes), original_bytes),
    );
    if !from.is_empty() {
        draft = draft.meta("Dari", from);
    }
    if !to.is_empty() {
        draft = draft.meta("Kepada", to);
    }
    if !cc.is_empty() {
        draft = draft.meta("Cc", cc);
    }
    if !subject.is_empty() {
        draft = draft.meta("Subjek", subject);
    }
    if !date.is_empty() {
        draft = draft.meta("Tanggal", date);
    }
    if !reply_to.is_empty() {
        draft = draft.meta("Balas-Ke", reply_to);
    }
    if attachment_count > 0 {
        draft = draft.meta("Lampiran", fmt_num(attachment_count));
    }
    draft = draft.with_body(body);
    draft.warnings = warnings;
    draft.truncated = truncated || char_count(&draft.body) > opts.max_chars;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── subtitles ──────────────────────────────────

struct SubtitleInfo {
    format: &'static str,
}

fn subtitle_info(ext: &str) -> SubtitleInfo {
    match ext {
        "vtt" => SubtitleInfo {
            format: "Subtitle (WebVTT)",
        },
        "ass" | "ssa" => SubtitleInfo {
            format: "Subtitle (ASS/SSA)",
        },
        _ => SubtitleInfo {
            format: "Subtitle (SRT)",
        },
    }
}

/// Strip ASS/SSA override blocks `{\...}`, HTML-like tags and decode entities
/// from one subtitle line; returns a single trimmed line.
fn clean_subtitle_line(raw: &str) -> String {
    let mut without_braces = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '{' => depth += 1,
            '}' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            _ => {
                if depth == 0 {
                    without_braces.push(ch);
                }
            }
        }
    }
    // Strip HTML-ish tags (`<i>`, `<font ...>`, `<v Speaker>`, `<00:00:01.000>`).
    let mut no_tags = String::with_capacity(without_braces.len());
    let mut in_tag = false;
    for ch in without_braces.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            no_tags.push(ch);
        }
    }
    let decoded = decode_entities(&no_tags);
    sanitize_one_line(&decoded, 2_000)
}

fn push_dialogue_line(lines: &mut Vec<String>, last: &mut Option<String>, raw: &str) {
    let cleaned = clean_subtitle_line(raw);
    if cleaned.is_empty() {
        return;
    }
    if last.as_deref() == Some(cleaned.as_str()) {
        return;
    }
    *last = Some(cleaned.clone());
    lines.push(cleaned);
}

/// Parse ASS/SSA `Dialogue:` lines. Returns `(lines, cue_count)`; cue_count is
/// the number of dialogue events (including deduplicated lines).
fn parse_ass_subtitle(text: &str) -> (Vec<String>, usize) {
    let mut lines: Vec<String> = Vec::new();
    let mut last: Option<String> = None;
    let mut events = 0usize;
    for raw in text.lines() {
        let line = raw.trim();
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with("dialogue:") {
            continue;
        }
        events += 1;
        let after = &line["dialogue:".len()..];
        let payload = match after.splitn(10, ',').nth(9) {
            Some(p) => p,
            None => continue,
        };
        let expanded = payload
            .replace("\\N", "\n")
            .replace("\\n", "\n")
            .replace("\\h", " ");
        for part in expanded.split('\n') {
            push_dialogue_line(&mut lines, &mut last, part);
        }
    }
    (lines, events)
}

/// Parse SRT/WebVTT cues: drop indices/identifiers, timestamp lines, VTT
/// headers/NOTE/STYLE/REGION blocks and cue settings; strip inline tags and
/// codes; deduplicate rolling captions (consecutive identical lines).
fn parse_cue_subtitle(text: &str, is_vtt: bool) -> Vec<String> {
    let all: Vec<&str> = text.lines().collect();
    let mut lines: Vec<String> = Vec::new();
    let mut last: Option<String> = None;
    let mut skip_block = false;
    let mut i = 0usize;
    while i < all.len() {
        let trimmed = all[i].trim();
        if trimmed.is_empty() {
            skip_block = false;
            i += 1;
            continue;
        }
        if skip_block {
            i += 1;
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("webvtt") || lower.starts_with("x-timestamp") {
            i += 1;
            continue;
        }
        if is_vtt
            && (lower == "note"
                || lower.starts_with("note ")
                || lower.starts_with("note\t")
                || lower == "style"
                || lower.starts_with("style ")
                || lower == "region"
                || lower.starts_with("region "))
        {
            skip_block = true;
            i += 1;
            continue;
        }
        if trimmed.contains("-->") {
            i += 1;
            continue;
        }
        // A line immediately before a timestamp line is a cue index/identifier.
        let mut j = i + 1;
        while j < all.len() && all[j].trim().is_empty() {
            j += 1;
        }
        if j < all.len() && all[j].contains("-->") {
            i += 1;
            continue;
        }
        push_dialogue_line(&mut lines, &mut last, trimmed);
        i += 1;
    }
    lines
}

fn read_subtitle(
    path: &Path,
    name: &str,
    ext: &str,
    opts: &ReadOptions,
) -> Result<ReadOutput, String> {
    let info = subtitle_info(ext);
    let raw = load_text_file(path, name, opts.max_chars)?;
    let mut warnings = raw.warnings.clone();
    let truncated = raw.byte_truncated;
    if raw.byte_truncated {
        warnings
            .push("File lebih besar dari batas baca; hanya bagian awal yang diproses.".to_string());
    }
    let (dialogue, event_count) = if ext == "ass" || ext == "ssa" {
        let (lines, events) = parse_ass_subtitle(&raw.text);
        if lines.is_empty() {
            let fallback = parse_cue_subtitle(&raw.text, false);
            (fallback, events)
        } else {
            (lines, events)
        }
    } else {
        let is_vtt = ext == "vtt" || raw.text.trim_start().starts_with("WEBVTT");
        let lines = parse_cue_subtitle(&raw.text, is_vtt);
        let count = lines.len();
        (lines, count)
    };
    let _ = event_count;
    let body = if dialogue.is_empty() {
        warnings.push("Tidak ada dialog yang bisa diekstrak dari subtitle (format tidak dikenal atau kosong).".to_string());
        "(Tidak ada dialog yang bisa diekstrak dari subtitle ini.)".to_string()
    } else {
        dialogue.join("\n")
    };
    let summary = if dialogue.is_empty() {
        summary_with("Subtitle", name, "tidak ada dialog", truncated)
    } else {
        summary_with(
            "Subtitle",
            name,
            &format!("{} baris dialog", fmt_num(dialogue.len())),
            truncated,
        )
    };
    let mut draft = Draft::new("subtitle", info.format, summary)
        .meta("Baris dialog", fmt_num(dialogue.len()))
        .with_body(body);
    draft.warnings = warnings;
    draft.truncated = truncated || char_count(&draft.body) > opts.max_chars;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── archives ───────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    Gz,
    Bz2,
    Xz,
    SevenZ,
}

impl ArchiveKind {
    fn label(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "ZIP",
            ArchiveKind::Tar => "TAR",
            ArchiveKind::TarGz => "TAR.GZ",
            ArchiveKind::TarBz2 => "TAR.BZ2",
            ArchiveKind::TarXz => "TAR.XZ",
            ArchiveKind::Gz => "GZ",
            ArchiveKind::Bz2 => "BZ2",
            ArchiveKind::Xz => "XZ",
            ArchiveKind::SevenZ => "7Z",
        }
    }

    fn python_kind(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::Tar | ArchiveKind::TarGz | ArchiveKind::TarBz2 | ArchiveKind::TarXz => {
                "tar"
            }
            ArchiveKind::Gz => "gzip",
            ArchiveKind::Bz2 => "bzip2",
            ArchiveKind::Xz => "xz",
            ArchiveKind::SevenZ => "7z",
        }
    }
}

fn archive_kind_from_name(name_lower: &str) -> Option<ArchiveKind> {
    if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
        return Some(ArchiveKind::TarGz);
    }
    if name_lower.ends_with(".tar.bz2")
        || name_lower.ends_with(".tbz2")
        || name_lower.ends_with(".tbz")
    {
        return Some(ArchiveKind::TarBz2);
    }
    if name_lower.ends_with(".tar.xz") || name_lower.ends_with(".txz") {
        return Some(ArchiveKind::TarXz);
    }
    if name_lower.ends_with(".tar") {
        return Some(ArchiveKind::Tar);
    }
    let ext = name_lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "zip" => Some(ArchiveKind::Zip),
        "gz" => Some(ArchiveKind::Gz),
        "bz2" => Some(ArchiveKind::Bz2),
        "xz" => Some(ArchiveKind::Xz),
        "7z" => Some(ArchiveKind::SevenZ),
        _ => None,
    }
}

/// Archive type from the file name, or from magic bytes for unknown/absent
/// extensions.
fn archive_kind_for(path: &Path, head: &[u8]) -> Option<ArchiveKind> {
    if let Some(kind) = archive_kind_from_name(&file_name_lower(path)) {
        return Some(kind);
    }
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        return Some(ArchiveKind::Zip);
    }
    if head.starts_with(&[0x1F, 0x8B]) {
        return Some(ArchiveKind::Gz);
    }
    if head.starts_with(b"BZh") {
        return Some(ArchiveKind::Bz2);
    }
    if head.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        return Some(ArchiveKind::Xz);
    }
    if head.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some(ArchiveKind::SevenZ);
    }
    if head.len() >= 262 && &head[257..262] == b"ustar" {
        return Some(ArchiveKind::Tar);
    }
    None
}

const ARCHIVE_PY: &str = r##"import sys, json, os, zipfile, tarfile, gzip, bz2, lzma

BINARY_EXTS = {
    'png','jpg','jpeg','jfif','gif','webp','bmp','ico','tif','tiff','avif','heic','heif','pdf',
    'mp3','wav','ogg','flac','m4a','aac','mp4','mkv','mov','avi','webm','zip','gz','bz2','xz',
    '7z','rar','tar','exe','dll','so','dylib','class','jar','o','a','obj','lib','woff','woff2',
    'ttf','otf','eot','db','sqlite','sqlite3','psd','wasm','bin'
}

def ext_of(name):
    base = name.replace('\\', '/').rsplit('/', 1)[-1]
    if '.' not in base:
        return ''
    return base.rsplit('.', 1)[-1].lower()

def looks_text(data):
    if not data:
        return True
    head = data[:4096]
    if b'\x00' in head:
        return False
    try:
        head.decode('utf-8')
        return True
    except UnicodeDecodeError:
        pass
    printable = sum(1 for b in head if b in (9, 10, 13) or 32 <= b < 127)
    return len(head) > 0 and printable / len(head) >= 0.85

def decode_text(data):
    try:
        return data.decode('utf-8')
    except UnicodeDecodeError:
        try:
            return data.decode('latin-1')
        except Exception:
            return data.decode('utf-8', 'replace')

def main():
    kind, path, max_entries, max_entry_bytes, max_text_chars, exts = sys.argv[1:7]
    max_entries = int(max_entries)
    max_entry_bytes = int(max_entry_bytes)
    max_text_chars = int(max_text_chars)
    text_exts = set(x for x in exts.split(',') if x)

    def process(metas, opener):
        entries = []
        texts = []
        budget = max_text_chars
        cut_entry = None
        text_truncated = False
        for idx, meta in enumerate(metas):
            name = meta[0]
            size = meta[1]
            ext = ext_of(name)
            entry = {'name': name, 'size': size}
            if size is not None and size > max_entry_bytes:
                entry['status'] = 'large'
                entries.append(entry)
                continue
            if ext in BINARY_EXTS:
                entry['status'] = 'binary'
                entries.append(entry)
                continue
            if budget <= 0:
                entry['status'] = 'budget'
                entries.append(entry)
                continue
            try:
                stream = opener(idx)
                if stream is None:
                    entry['status'] = 'binary'
                    entries.append(entry)
                    continue
                try:
                    if ext in text_exts:
                        data = stream.read(max_entry_bytes + 1)
                    else:
                        head = stream.read(4096)
                        if b'\x00' in head or not looks_text(head):
                            data = None
                        else:
                            data = head + stream.read(max_entry_bytes + 1 - len(head))
                finally:
                    try:
                        stream.close()
                    except Exception:
                        pass
            except Exception as e:
                entry['status'] = 'error'
                entry['error'] = str(e)
                entries.append(entry)
                continue
            if data is None:
                entry['status'] = 'binary'
                entries.append(entry)
                continue
            if len(data) > max_entry_bytes:
                entry['status'] = 'large'
                entries.append(entry)
                continue
            if b'\x00' in data[:4096]:
                entry['status'] = 'binary'
                entries.append(entry)
                continue
            text = decode_text(data)
            if len(text) > budget:
                text = text[:budget]
                cut_entry = name
                text_truncated = True
            texts.append({'name': name, 'size': size if size is not None else len(data), 'text': text})
            budget -= len(text)
            entry['status'] = 'text'
            entries.append(entry)
            if text_truncated:
                for rest in metas[idx + 1:]:
                    rname, rsize = rest
                    rentry = {'name': rname, 'size': rsize}
                    rext = ext_of(rname)
                    if rsize is not None and rsize > max_entry_bytes:
                        rentry['status'] = 'large'
                    elif rext in BINARY_EXTS:
                        rentry['status'] = 'binary'
                    else:
                        rentry['status'] = 'budget'
                    entries.append(rentry)
                break
        return entries, texts, text_truncated, cut_entry

    result = {'total': 0, 'entries': [], 'texts': [], 'text_truncated': False, 'cut_entry': None}
    if kind == 'zip':
        with zipfile.ZipFile(path) as zf:
            infos = [i for i in zf.infolist() if not i.is_dir()]
            total = len(infos)
            metas = [(i.filename, i.file_size) for i in infos[:max_entries]]
            entries, texts, cut, cut_entry = process(metas, lambda idx: zf.open(infos[idx]))
            result.update({'total': total, 'entries': entries, 'texts': texts, 'text_truncated': cut, 'cut_entry': cut_entry})
    elif kind == 'tar':
        with tarfile.open(path, 'r:*') as tf:
            members = [m for m in tf.getmembers() if m.isfile()]
            total = len(members)
            metas = [(m.name, m.size) for m in members[:max_entries]]
            entries, texts, cut, cut_entry = process(metas, lambda idx: tf.extractfile(members[idx]))
            result.update({'total': total, 'entries': entries, 'texts': texts, 'text_truncated': cut, 'cut_entry': cut_entry})
    elif kind in ('gzip', 'bzip2', 'xz'):
        base = os.path.basename(path)
        lower = base.lower()
        for suffix in ('.gz', '.bz2', '.xz'):
            if lower.endswith(suffix):
                base = base[:-len(suffix)]
                break
        opener = {'gzip': gzip.open, 'bzip2': bz2.open, 'xz': lzma.open}[kind]
        with opener(path, 'rb') as f:
            data = f.read(max_entry_bytes + 1)
        total = 1
        if len(data) > max_entry_bytes:
            entries = [{'name': base, 'size': None, 'status': 'large'}]
            texts = []
            cut = False
            cut_entry = None
        else:
            ext = ext_of(base)
            if BINARY_EXTS and ext in BINARY_EXTS:
                entries = [{'name': base, 'size': len(data), 'status': 'binary'}]
                texts = []
                cut = False
                cut_entry = None
            elif b'\x00' in data[:4096] or (ext not in text_exts and not looks_text(data)):
                entries = [{'name': base, 'size': len(data), 'status': 'binary'}]
                texts = []
                cut = False
                cut_entry = None
            else:
                text = decode_text(data)
                cut = False
                cut_entry = None
                if len(text) > max_text_chars:
                    text = text[:max_text_chars]
                    cut = True
                    cut_entry = base
                entries = [{'name': base, 'size': len(data), 'status': 'text'}]
                texts = [{'name': base, 'size': len(data), 'text': text}]
        result.update({'total': total, 'entries': entries, 'texts': texts, 'text_truncated': cut, 'cut_entry': cut_entry})
    else:
        result = {'error': 'jenis arsip tidak dikenal: ' + kind}
    print(json.dumps(result))

try:
    main()
except Exception as e:
    print(json.dumps({'error': str(e)}))
"##;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveEntryStatus {
    Text,
    Binary,
    Large,
    Budget,
    Error,
}

impl ArchiveEntryStatus {
    fn from_str(s: &str) -> Self {
        match s {
            "text" => ArchiveEntryStatus::Text,
            "large" => ArchiveEntryStatus::Large,
            "budget" => ArchiveEntryStatus::Budget,
            "error" => ArchiveEntryStatus::Error,
            _ => ArchiveEntryStatus::Binary,
        }
    }
}

struct ArchiveEntryInfo {
    name: String,
    size: Option<u64>,
    status: ArchiveEntryStatus,
    error: Option<String>,
}

struct ArchiveText {
    name: String,
    text: String,
}

struct ArchiveListing {
    total: u64,
    entries: Vec<ArchiveEntryInfo>,
    texts: Vec<ArchiveText>,
    cut_entry: Option<String>,
    text_truncated: bool,
    listing_truncated: bool,
}

fn sanitize_entry_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    truncate_chars_owned(&cleaned, 180)
}

fn parse_archive_json(
    kind_label: &str,
    name: &str,
    stdout: &str,
    stderr: &str,
) -> Result<ArchiveListing, String> {
    let value: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        let detail = if stderr.trim().is_empty() {
            "output helper tidak valid".to_string()
        } else {
            sanitize_one_line(stderr.trim(), 160)
        };
        format!(
            "Gagal membaca arsip {} '{}': helper Python gagal ({}). Pastikan arsip tidak rusak.",
            kind_label, name, detail
        )
    })?;
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        let err = err.trim().trim_end_matches('.');
        let low = err.to_ascii_lowercase();
        if low.contains("not a zip file")
            || low.contains("badzipfile")
            || low.contains("file is not a zip")
        {
            return Err(format!(
                "Gagal membaca arsip {} '{}': bukan arsip ZIP yang valid atau file rusak ({}). Pastikan arsip tidak rusak/terenkripsi.",
                kind_label, name, err
            ));
        }
        if low.contains("encrypted") || low.contains("password") {
            return Err(format!(
                "Arsip {} '{}' terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung.",
                kind_label, name
            ));
        }
        return Err(format!(
            "Gagal membaca arsip {} '{}': {}. Pastikan arsip tidak rusak atau terenkripsi.",
            kind_label, name, err
        ));
    }
    let total = value.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut entries: Vec<ArchiveEntryInfo> = Vec::new();
    if let Some(arr) = value.get("entries").and_then(|v| v.as_array()) {
        for item in arr {
            let entry_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let size = item.get("size").and_then(|v| v.as_u64());
            let status = ArchiveEntryStatus::from_str(
                item.get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("binary"),
            );
            let error = item
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_one_line(s, 140));
            entries.push(ArchiveEntryInfo {
                name: entry_name,
                size,
                status,
                error,
            });
        }
    }
    let mut texts: Vec<ArchiveText> = Vec::new();
    if let Some(arr) = value.get("texts").and_then(|v| v.as_array()) {
        for item in arr {
            let text_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = item
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            texts.push(ArchiveText {
                name: text_name,
                text,
            });
        }
    }
    let cut_entry = value
        .get("cut_entry")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let text_truncated = value
        .get("text_truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(ArchiveListing {
        total,
        entries,
        texts,
        cut_entry,
        text_truncated,
        listing_truncated: false,
    })
}

fn flush_7z_block(
    path: &mut Option<String>,
    size: &mut u64,
    is_dir: &mut bool,
    files: &mut Vec<(String, u64)>,
) {
    if let Some(p) = path.take() {
        if !*is_dir && !p.is_empty() {
            files.push((p, *size));
        }
    }
    *size = 0;
    *is_dir = false;
}

/// Parse the entry blocks of `7z l -slt` output (after the `----------`
/// separator): `Path`, `Size`, `Folder` keys.
fn parse_7z_listing(stdout: &str) -> Vec<(String, u64)> {
    let mut files: Vec<(String, u64)> = Vec::new();
    let mut in_entries = false;
    let mut path: Option<String> = None;
    let mut size: u64 = 0;
    let mut is_dir = false;
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.len() >= 5 && trimmed.chars().all(|c| c == '-') {
            in_entries = true;
            path = None;
            size = 0;
            is_dir = false;
            continue;
        }
        if !in_entries {
            continue;
        }
        if trimmed.is_empty() {
            flush_7z_block(&mut path, &mut size, &mut is_dir, &mut files);
            continue;
        }
        if let Some((key, value)) = line.split_once(" = ") {
            match key.trim() {
                "Path" => path = Some(value.trim().to_string()),
                "Size" => size = value.trim().parse::<u64>().unwrap_or(0),
                "Folder" => is_dir = value.trim() == "+",
                _ => {}
            }
        }
    }
    flush_7z_block(&mut path, &mut size, &mut is_dir, &mut files);
    files
}

fn sevenz_listing(
    sevenz: &Path,
    archive: &Path,
    name: &str,
) -> Result<(Vec<(String, u64)>, bool), String> {
    let args = vec![
        OsString::from("l"),
        OsString::from("-slt"),
        OsString::from("-bd"),
        archive.as_os_str().to_os_string(),
    ];
    let result = run_command(sevenz, &args, 2 * 1024 * 1024, 256 * 1024, SEVENZ_TIMEOUT)
        .map_err(|e| format!("Gagal menjalankan 7z untuk '{}': {}.", name, e))?;
    if result.timed_out {
        return Err(format!(
            "Membaca daftar isi arsip 7z '{}' melebihi batas waktu {} detik; arsip mungkin terlalu besar atau rusak.",
            name,
            SEVENZ_TIMEOUT.as_secs()
        ));
    }
    let stdout = result.stdout_lossy();
    let stderr = result.stderr_lossy();
    let combined = format!(
        "{} {}",
        stdout.to_ascii_lowercase(),
        stderr.to_ascii_lowercase()
    );
    if combined.contains("wrong password") || combined.contains("can not open encrypted") {
        return Err(format!(
            "Arsip 7z '{}' terenkripsi dan membutuhkan kata sandi; tidak bisa dibaca langsung.",
            name
        ));
    }
    if !result.success {
        return Err(format!(
            "Gagal membaca arsip 7z '{}': {}. Pastikan arsip 7z tidak rusak atau terenkripsi.",
            name,
            result.error_detail()
        ));
    }
    let files = parse_7z_listing(&stdout);
    let listing_truncated = result.stdout_truncated;
    Ok((files, listing_truncated))
}

fn extract_7z_entry(
    sevenz: &Path,
    archive: &Path,
    entry: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let args = vec![
        OsString::from("e"),
        OsString::from("-so"),
        OsString::from("-y"),
        OsString::from("-bd"),
        OsString::from("--"),
        archive.as_os_str().to_os_string(),
        OsString::from(entry),
    ];
    let result = run_command(
        sevenz,
        &args,
        max_bytes.saturating_add(1),
        64 * 1024,
        SEVENZ_TIMEOUT,
    )?;
    if result.timed_out {
        return Err(format!(
            "ekstraksi entri melebihi batas waktu {} detik",
            SEVENZ_TIMEOUT.as_secs()
        ));
    }
    if !result.success {
        return Err(result.error_detail());
    }
    Ok(result.stdout)
}

fn read_archive_7z(path: &Path, name: &str, opts: &ReadOptions) -> Result<ArchiveListing, String> {
    let sevenz = find_in_path(&["7z", "7zz", "7za"]).ok_or_else(|| {
        "Membaca arsip 7z butuh 7z (p7zip-full), yang tidak terpasang di sistem ini. Pasang p7zip-full atau ekstrak arsip lalu baca file di dalamnya.".to_string()
    })?;
    let (all_files, listing_truncated) = sevenz_listing(&sevenz, path, name)?;
    let total = all_files.len() as u64;
    let max_entries = opts
        .max_archive_entries
        .clamp(1, ARCHIVE_ENTRIES_HARD_LIMIT)
        .min(all_files.len().max(1));
    let max_text_chars = opts.max_archive_text_chars.min(ARCHIVE_TEXT_HARD_LIMIT);
    let mut entries: Vec<ArchiveEntryInfo> = Vec::new();
    let mut texts: Vec<ArchiveText> = Vec::new();
    let mut budget = max_text_chars;
    let mut text_truncated = false;
    let mut cut_entry: Option<String> = None;
    for (entry_name, size) in all_files.iter().take(max_entries) {
        let ext = ext_of_name(entry_name);
        let mut status;
        let mut error: Option<String> = None;
        if *size > ARCHIVE_ENTRY_MAX_BYTES as u64 {
            status = ArchiveEntryStatus::Large;
        } else if is_known_binary_ext(&ext) {
            status = ArchiveEntryStatus::Binary;
        } else if budget == 0 {
            status = ArchiveEntryStatus::Budget;
        } else {
            match extract_7z_entry(&sevenz, path, entry_name, ARCHIVE_ENTRY_MAX_BYTES) {
                Ok(data) => {
                    if data.len() > ARCHIVE_ENTRY_MAX_BYTES {
                        status = ArchiveEntryStatus::Large;
                    } else {
                        let head = &data[..data.len().min(8192)];
                        let binary =
                            head.contains(&0) || (!is_archive_text_ext(&ext) && !looks_texty(head));
                        if binary {
                            status = ArchiveEntryStatus::Binary;
                        } else {
                            match decode_text_bytes(&data) {
                                None => status = ArchiveEntryStatus::Binary,
                                Some((mut text, _legacy)) => {
                                    if text.len() > budget {
                                        text = take_chars(&text, budget);
                                        cut_entry = Some(entry_name.clone());
                                        text_truncated = true;
                                    }
                                    budget = budget.saturating_sub(text.chars().count());
                                    texts.push(ArchiveText {
                                        name: entry_name.clone(),
                                        text,
                                    });
                                    status = ArchiveEntryStatus::Text;
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    status = ArchiveEntryStatus::Error;
                    error = Some(sanitize_one_line(&e, 140));
                }
            }
        }
        if status != ArchiveEntryStatus::Text && budget == 0 && text_truncated {
            status = ArchiveEntryStatus::Budget;
        }
        entries.push(ArchiveEntryInfo {
            name: entry_name.clone(),
            size: Some(*size),
            status,
            error,
        });
    }
    let text_truncated = text_truncated
        || entries
            .iter()
            .any(|e| e.status == ArchiveEntryStatus::Budget);
    Ok(ArchiveListing {
        total,
        entries,
        texts,
        cut_entry,
        text_truncated,
        listing_truncated,
    })
}

fn read_archive(path: &Path, name: &str, opts: &ReadOptions) -> Result<ReadOutput, String> {
    let head: Vec<u8> = {
        let mut f =
            fs::File::open(path).map_err(|e| format!("Gagal membuka arsip '{}': {e}.", name))?;
        let mut buf = vec![0u8; 4096];
        let n = f.read(&mut buf).unwrap_or(0);
        buf.truncate(n);
        buf
    };
    let kind = archive_kind_for(path, &head).unwrap_or(ArchiveKind::Zip);
    let max_entries = opts
        .max_archive_entries
        .clamp(1, ARCHIVE_ENTRIES_HARD_LIMIT);
    let max_text_chars = opts.max_archive_text_chars.min(ARCHIVE_TEXT_HARD_LIMIT);
    let mut warnings: Vec<String> = Vec::new();
    let listing = if kind == ArchiveKind::SevenZ {
        read_archive_7z(path, name, opts)?
    } else {
        if python_command().is_none() {
            return Err(python_missing_error(&format!("arsip {}", kind.label())));
        }
        let args = vec![
            OsString::from(kind.python_kind()),
            path.as_os_str().to_os_string(),
            OsString::from(max_entries.to_string()),
            OsString::from(ARCHIVE_ENTRY_MAX_BYTES.to_string()),
            OsString::from(max_text_chars.to_string()),
            OsString::from(archive_text_ext_list()),
        ];
        let stdout_cap = max_text_chars
            .saturating_mul(8)
            .saturating_add(4 * 1024 * 1024)
            .clamp(4 * 1024 * 1024, 48 * 1024 * 1024);
        let result = run_python(ARCHIVE_PY, &args, stdout_cap)
            .map_err(|e| format!("Gagal menjalankan helper arsip untuk '{}': {}.", name, e))?;
        if result.timed_out {
            return Err(format!(
                "Membaca arsip {} '{}' melebihi batas waktu {} detik; arsip mungkin terlalu besar, terlalu banyak entri, atau rusak.",
                kind.label(),
                name,
                PYTHON_TIMEOUT.as_secs()
            ));
        }
        let stdout = result.stdout_lossy();
        let stderr = result.stderr_lossy();
        parse_archive_json(kind.label(), name, &stdout, &stderr)?
    };

    let mut entries = listing.entries;
    let texts = listing.texts;
    // Belt-and-braces: never list more entries than the caller's cap (7z path
    // already slices; Python slices too, but keep the invariant local).
    let mut truncated = false;
    if entries.len() > max_entries {
        entries.truncate(max_entries);
        truncated = true;
    }
    let shown = entries.len();
    let total = listing.total;
    let entries_truncated = total > shown as u64;
    let text_truncated = listing.text_truncated
        || entries
            .iter()
            .any(|e| e.status == ArchiveEntryStatus::Budget);
    let error_count = entries
        .iter()
        .filter(|e| e.status == ArchiveEntryStatus::Error)
        .count();
    if entries_truncated {
        truncated = true;
        warnings.push(format!(
            "Arsip memiliki {} entri; hanya {} entri pertama yang diperiksa (batas max_archive_entries={}).",
            fmt_num(total as usize),
            shown,
            max_entries
        ));
    }
    if text_truncated {
        truncated = true;
        warnings.push(format!(
            "Teks arsip dipotong ke batas {} karakter (max_archive_text_chars).",
            fmt_num(max_text_chars)
        ));
    }
    if listing.listing_truncated {
        truncated = true;
        warnings.push(
            "Daftar isi arsip 7z terlalu besar dan terpotong; jumlah entri mungkin tidak lengkap."
                .to_string(),
        );
    }
    if error_count > 0 {
        warnings.push(format!(
            "{} entri arsip gagal dibaca (mungkin terenkripsi atau rusak).",
            error_count
        ));
    }

    let mut body = String::new();
    body.push_str(&format!(
        "Isi arsip ({} entri{}):\n",
        fmt_num(total as usize),
        if entries_truncated {
            format!("; menampilkan {} pertama", shown)
        } else {
            String::new()
        }
    ));
    for entry in &entries {
        let size_text = match entry.size {
            Some(n) => human_bytes(n),
            None => "ukuran tidak diketahui".to_string(),
        };
        let status_text = match entry.status {
            ArchiveEntryStatus::Text => "teks diekstrak",
            ArchiveEntryStatus::Binary => "biner, dilewati",
            ArchiveEntryStatus::Large => "terlalu besar, dilewati",
            ArchiveEntryStatus::Budget => "batas teks arsip tercapai, dilewati",
            ArchiveEntryStatus::Error => "gagal dibaca",
        };
        body.push_str(&format!(
            "- {} ({}) — {}",
            sanitize_entry_name(&entry.name),
            size_text,
            status_text
        ));
        if entry.status == ArchiveEntryStatus::Error {
            if let Some(err) = &entry.error {
                body.push_str(&format!(": {}", err));
            }
        }
        body.push('\n');
    }
    if !texts.is_empty() {
        body.push('\n');
        for text in &texts {
            body.push_str(&format!(
                "===== {} =====\n",
                sanitize_entry_name(&text.name)
            ));
            let content = text.text.trim_end();
            if content.is_empty() {
                body.push_str("(kosong)\n");
            } else {
                body.push_str(content);
                body.push('\n');
            }
            if listing.cut_entry.as_deref() == Some(text.name.as_str()) {
                body.push_str("… (teks entri ini dipotong karena batas total teks arsip)\n");
            }
            body.push('\n');
        }
    } else {
        body.push_str("\n(Tidak ada entri teks yang diekstrak dari arsip ini.)\n");
    }

    let label = kind.label();
    let detail = if total == 0 {
        "0 entri".to_string()
    } else {
        format!(
            "{} entri, {} teks diekstrak",
            fmt_num(total as usize),
            texts.len()
        )
    };
    let summary = summary_with(label, name, &detail, truncated);
    let mut draft = Draft::new("archive", format!("Arsip {}", label), summary)
        .meta("Entri", fmt_num(total as usize))
        .meta("Teks diekstrak", fmt_num(texts.len()))
        .with_body(body);
    draft.warnings = warnings;
    draft.truncated = truncated;
    Ok(finish(name, draft, opts))
}

// ─────────────────────────────── routing ────────────────────────────────────

fn looks_like_svg(head: &[u8]) -> bool {
    let sample = &head[..head.len().min(4096)];
    let text = String::from_utf8_lossy(sample);
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Image,
    Pdf,
    Office,
    Epub,
    Email,
    Subtitle,
    Archive,
    Text,
}

fn route_file(path: &Path, ext: &str, head: &[u8], name_lower: &str) -> Route {
    let (magic_kind, _fmt, _mime) = media::sniff_magic(head);
    if magic_kind == media::MediaKind::Image {
        return Route::Image;
    }
    if head.starts_with(b"%PDF") {
        return Route::Pdf;
    }
    if is_office_ext(ext) {
        return Route::Office;
    }
    if ext == "pdf" {
        return Route::Pdf;
    }
    if is_image_ext(ext) {
        return Route::Image;
    }
    if looks_like_svg(head) {
        return Route::Image;
    }
    if ext == "epub" {
        return Route::Epub;
    }
    if ext == "eml" {
        return Route::Email;
    }
    if is_subtitle_ext(ext) {
        return Route::Subtitle;
    }
    if archive_kind_for(path, head).is_some() {
        return Route::Archive;
    }
    if is_text_ext(ext) || is_special_text_name(name_lower) {
        return Route::Text;
    }
    Route::Text
}

/// Read one local file. Never panics; errors are actionable Indonesian messages
/// consistent with the app's tool style. Blocking: call from a background
/// thread.
pub fn read_path(path: &Path, opts: &ReadOptions) -> Result<ReadOutput, String> {
    let name = display_name(path);
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "File tidak ditemukan: '{}' (path: {}).",
                name,
                path.display()
            ))
        }
        Err(e) => {
            return Err(format!(
                "Gagal mengakses '{}': {e}. Periksa izin baca file.",
                path.display()
            ))
        }
    };
    if meta.is_dir() {
        return Err(format!(
            "'{}' bukan file (ini folder). Daftar isi folder ditangani oleh baca_file tanpa format file.",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "'{}' bukan file biasa dan tidak bisa dibaca sebagai file.",
            path.display()
        ));
    }
    let ext = ext_lower(path);
    let name_lower = file_name_lower(path);
    let head: Vec<u8> = {
        let mut f = fs::File::open(path).map_err(|e| {
            format!(
                "Gagal membuka file '{}': {e}. Periksa izin baca file.",
                name
            )
        })?;
        let mut buf = vec![0u8; 64 * 1024];
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Gagal membaca file '{}': {e}.", name))?;
        buf.truncate(n);
        buf
    };
    let route = route_file(path, &ext, &head, &name_lower);
    let original_bytes = meta.len();

    if original_bytes == 0 {
        return match route {
            Route::Text => {
                let info = text_info(&ext, &name_lower);
                Ok(empty_text_output(
                    &name,
                    info.kind,
                    info.format,
                    info.label,
                    opts,
                ))
            }
            Route::Email => Ok(empty_text_output(
                &name,
                "email",
                "Email (EML)",
                "Email",
                opts,
            )),
            Route::Subtitle => {
                let info = subtitle_info(&ext);
                Ok(empty_text_output(
                    &name,
                    "subtitle",
                    info.format,
                    "Subtitle",
                    opts,
                ))
            }
            Route::Image => Err(format!(
                "File '{}' kosong (0 byte) dan tidak bisa dibaca sebagai gambar.",
                name
            )),
            Route::Pdf => Err(format!(
                "File '{}' kosong (0 byte) dan tidak bisa dibaca sebagai PDF.",
                name
            )),
            Route::Office => Err(format!(
                "File '{}' kosong (0 byte) dan tidak bisa dibaca sebagai dokumen Office.",
                name
            )),
            Route::Epub => Err(format!(
                "File '{}' kosong (0 byte) dan tidak bisa dibaca sebagai EPUB.",
                name
            )),
            Route::Archive => Err(format!(
                "File '{}' kosong (0 byte) dan tidak bisa dibaca sebagai arsip.",
                name
            )),
        };
    }

    match route {
        Route::Image => read_image(path, &name, &ext, original_bytes, opts),
        Route::Pdf => read_pdf(path, &name, original_bytes, opts),
        Route::Office => read_office(path, &name, &ext, opts),
        Route::Epub => read_epub(path, &name, opts),
        Route::Email => read_email(path, &name, original_bytes, opts),
        Route::Subtitle => read_subtitle(path, &name, &ext, opts),
        Route::Archive => read_archive(path, &name, opts),
        Route::Text => {
            if is_text_ext(&ext) || is_special_text_name(&name_lower) {
                read_text_like(path, &name, &ext, opts)
            } else {
                // Unknown extension: text when it looks like text, otherwise a
                // clear unsupported-binary error (with OLE/RAR/ELF hints).
                if head.contains(&0) || !looks_texty(&head) {
                    Err(unsupported_binary_error(&name, &head))
                } else {
                    read_text_like(path, &name, &ext, opts)
                }
            }
        }
    }
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

    /// Self-cleaning temp directory under the system temp dir.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("xyrion-files-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp fixture dir");
            TempDir(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create fixture parent");
            }
            fs::write(&path, bytes).expect("write fixture");
            path
        }

        fn cache(&self) -> PathBuf {
            self.0.join("cache")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Serialise PDF tests with `media::pdf` tests: both render pages through
    /// poppler and `media::pdf`'s cleanup test checks the shared temp dir.
    fn lock_pdf() -> std::sync::MutexGuard<'static, ()> {
        crate::media::pdf::TEST_POPPLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn opts(dir: &TempDir) -> ReadOptions {
        ReadOptions {
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        }
    }

    // ── tiny stored-ZIP writer (no Python/zip tool needed for fixtures) ──

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                let mask = if crc & 1 != 0 { 0xEDB8_8320 } else { 0 };
                crc = (crc >> 1) ^ mask;
            }
        }
        !crc
    }

    fn build_zip_owned(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = crc32(data);
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn zip_of(entries: &[(&str, &str)]) -> Vec<u8> {
        let owned: Vec<(&str, Vec<u8>)> = entries
            .iter()
            .map(|(name, body)| (*name, body.as_bytes().to_vec()))
            .collect();
        build_zip_owned(&owned)
    }

    // ── image helpers ──

    fn pattern_image(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([
                ((x * 5 + y * 3) % 256) as u8,
                ((y * 7 + 20) % 256) as u8,
                ((x + y) * 3 % 256) as u8,
                255,
            ])
        })
    }

    fn noisy_image(w: u32, h: u32) -> image::RgbaImage {
        let mut state = 0x1234_5678u32;
        image::RgbaImage::from_fn(w, h, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgba([
                (state >> 24) as u8,
                (state >> 16) as u8,
                (state >> 8) as u8,
                255,
            ])
        })
    }

    fn png_bytes(img: &image::RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode PNG fixture");
        out
    }

    fn gif_bytes(frames: &[image::RgbaImage]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut out, 10);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .expect("set GIF repeat");
            for img in frames {
                let frame = image::Frame::from_parts(
                    img.clone(),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                );
                encoder.encode_frame(frame).expect("encode GIF frame");
            }
        }
        out
    }

    fn decode_attachment(att: &ImageAttachment) -> image::DynamicImage {
        let payload = att
            .data_url
            .split_once("base64,")
            .expect("data URL must contain base64 payload")
            .1;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("attachment payload must be valid base64");
        image::load_from_memory(&bytes).expect("attachment payload must decode as an image")
    }

    // ── PDF helpers ──

    fn pdf_escape(text: &str) -> String {
        text.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    }

    fn pdf_text_page(text: &str) -> String {
        format!("BT /F1 20 Tf 72 720 Td ({}) Tj ET", pdf_escape(text))
    }

    /// Scanned/image-only page: just a gray rectangle, no text operators.
    fn pdf_rect_page() -> String {
        "0.8 g 72 600 300 100 re f".to_string()
    }

    /// Build a minimal valid PDF (with correct xref offsets) from page content
    /// streams. Avoids depending on reportlab or any PDF authoring tool.
    fn build_pdf(pages: &[&str]) -> Vec<u8> {
        let n = pages.len() as u32;
        let page_ids: Vec<u32> = (0..n).map(|i| 3 + i * 2).collect();
        let font_id = 3 + n * 2;
        let mut objs: Vec<(u32, Vec<u8>)> = Vec::new();
        objs.push((1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()));
        let kids: Vec<String> = page_ids.iter().map(|p| format!("{} 0 R", p)).collect();
        objs.push((
            2,
            format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), n).into_bytes(),
        ));
        for (i, content) in pages.iter().enumerate() {
            let pid = page_ids[i];
            let cid = pid + 1;
            objs.push((
                pid,
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {} 0 R >> >> /Contents {} 0 R >>",
                    font_id, cid
                )
                .into_bytes(),
            ));
            let cb = content.as_bytes();
            let mut stream = Vec::new();
            stream.extend_from_slice(format!("<< /Length {} >>\nstream\n", cb.len()).as_bytes());
            stream.extend_from_slice(cb);
            stream.extend_from_slice(b"\nendstream");
            objs.push((cid, stream));
        }
        objs.push((
            font_id,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ));
        objs.sort_by_key(|(id, _)| *id);
        let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets: Vec<(u32, usize)> = Vec::new();
        for (id, body) in &objs {
            offsets.push((*id, out.len()));
            out.extend_from_slice(format!("{} 0 obj\n", id).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        let max_num = offsets.iter().map(|(id, _)| *id).max().unwrap_or(0) + 1;
        out.extend_from_slice(format!("xref\n0 {}\n", max_num).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for id in 1..max_num {
            if let Some((_, off)) = offsets.iter().find(|(i, _)| *i == id) {
                out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
            } else {
                out.extend_from_slice(b"0000000000 65535 f \n");
            }
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                max_num, xref_pos
            )
            .as_bytes(),
        );
        out
    }

    fn poppler_text_ready() -> bool {
        find_in_path(&["pdfinfo"]).is_some() && find_in_path(&["pdftotext"]).is_some()
    }

    fn poppler_render_ready() -> bool {
        find_in_path(&["pdftoppm"]).is_some() || find_in_path(&["pdftocairo"]).is_some()
    }

    // ── Office fixtures ──

    const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    const S_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
    const P_NS: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
    const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    fn docx_fixture() -> Vec<u8> {
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W_NS}"><w:body>
<w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Laporan Penjualan Kuartal</w:t></w:r></w:p>
<w:p><w:r><w:t>Total naik 20% dibanding kuartal lalu.</w:t></w:r></w:p>
</w:body></w:document>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("_rels/.rels", "<Relationships/>"),
            ("word/document.xml", &document),
        ])
    }

    fn xlsx_fixture() -> Vec<u8> {
        let workbook = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="{S_NS}" xmlns:r="{R_NS}"><sheets><sheet name="Nilai" sheetId="1" r:id="rId1"/></sheets></workbook>"#
        );
        let sheet = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="{S_NS}"><sheetData>
<row r="1"><c r="A1" t="inlineStr"><is><t>Nama</t></is></c><c r="B1" t="inlineStr"><is><t>Nilai</t></is></c></row>
<row r="2"><c r="A2" t="inlineStr"><is><t>Alpha</t></is></c><c r="B2"><v>42</v></c></row>
<row r="3"><c r="A3" t="inlineStr"><is><t>Beta</t></is></c><c r="B3"><v>7</v></c></row>
</sheetData></worksheet>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("xl/workbook.xml", &workbook),
            ("xl/worksheets/sheet1.xml", &sheet),
        ])
    }

    fn pptx_fixture() -> Vec<u8> {
        let presentation = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:sldIdLst><p:sldId id="256" r:id="rId7"/></p:sldIdLst></p:presentation>"#
        );
        let slide = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Presentasi Uji</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content Placeholder 2"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Poin pertama</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("ppt/presentation.xml", &presentation),
            ("ppt/slides/slide1.xml", &slide),
        ])
    }

    fn rtf_fixture() -> Vec<u8> {
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}
\pard\b Laporan RTF\b0\par
Ini isi dokumen RTF sederhana.\par
}";
        rtf.as_bytes().to_vec()
    }

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    /// OLE compound-file stand-in carrying UTF-16LE stream names so Office
    /// content sniffing identifies a legacy `.doc` / `.xls` / `.ppt`.
    fn ole_fixture(streams: &[&str]) -> Vec<u8> {
        let mut bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        bytes.extend_from_slice(&[0u8; 512]);
        for stream in streams {
            bytes.extend_from_slice(&utf16le(stream));
            bytes.extend_from_slice(&[0u8; 64]);
        }
        bytes
    }

    // ── archive helpers ──

    fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let mut header = [0u8; 512];
            let nb = name.as_bytes();
            let n = nb.len().min(100);
            header[..n].copy_from_slice(&nb[..n]);
            header[100..108].copy_from_slice(b"0000644\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].copy_from_slice(b"        ");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let sum: u32 = header.iter().map(|&b| b as u32).sum();
            header[148..156].copy_from_slice(format!("{:06o}\0 ", sum).as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            out.extend(std::iter::repeat(0u8).take(pad));
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).expect("gzip write");
        encoder.finish().expect("gzip finish")
    }

    // ─────────────────────────── text / data tests ───────────────────────────

    #[test]
    fn supported_extensions_claims_core_formats() {
        let exts = supported_extensions();
        for expected in [
            "pdf", "docx", "xlsx", "pptx", "odt", "ods", "odp", "rtf", "doc", "xls", "ppt", "png",
            "jpg", "jpeg", "webp", "gif", "svg", "avif", "heic", "epub", "eml", "srt", "vtt",
            "ass", "ssa", "zip", "tar", "tar.gz", "tgz", "tar.bz2", "tar.xz", "gz", "bz2", "xz",
            "7z", "txt", "md", "csv", "tsv", "json", "jsonl", "html", "log", "rs", "py",
        ] {
            assert!(
                exts.contains(&expected),
                "supported_extensions() must claim '{expected}'"
            );
        }
    }

    #[test]
    fn text_reads_basic_kinds_with_header_and_summary() {
        let dir = TempDir::new("text-basic");
        let o = opts(&dir);
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "catatan.txt",
                "Halo dunia\nbaris dua\n",
                "txt",
                "TXT: catatan.txt (",
            ),
            (
                "README.md",
                "# Judul\n\nParagraf **tebal**.\n",
                "markdown",
                "Markdown: README.md (",
            ),
            (
                "app.log",
                "2026-12-19 INFO mulai\n",
                "log",
                "LOG: app.log (",
            ),
            ("main.rs", "fn main() {}\n", "code", "Kode: main.rs (Rust,"),
            ("config.yaml", "nama: ana\n", "yaml", "YAML: config.yaml ("),
            (
                "config.toml",
                "nama = \"ana\"\n",
                "toml",
                "TOML: config.toml (",
            ),
            (
                "data.xml",
                "<root><item>1</item></root>\n",
                "xml",
                "XML: data.xml (",
            ),
            (
                "catatan.rst",
                "Judul\n=====\n\nIsi.\n",
                "text",
                "Teks: catatan.rst (",
            ),
        ];
        for (name, content, kind, summary_prefix) in cases {
            let path = dir.write(name, content.as_bytes());
            let out = read_path(&path, &o).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(out.kind, *kind, "{name}");
            assert!(
                out.summary.starts_with(summary_prefix),
                "{name}: summary was {:?}",
                out.summary
            );
            assert!(
                out.text.starts_with(&format!("File: {name}\nFormat: ")),
                "{name}: {:?}",
                out.text
            );
            assert!(out.text.contains("Karakter: "), "{name}: missing char meta");
            assert!(
                out.text.contains(content.lines().next().unwrap()),
                "{name}: missing content in {:?}",
                out.text
            );
            assert!(out.images.is_empty(), "{name}");
            assert!(!out.truncated, "{name}");
            assert!(out.warnings.is_empty(), "{name}: {:?}", out.warnings);
        }
    }

    #[test]
    fn text_special_names_and_unknown_text_extensions_work() {
        let dir = TempDir::new("text-special");
        let o = opts(&dir);
        let dockerfile = dir.write("Dockerfile", b"FROM alpine:3.20\nRUN echo hai\n");
        let out = read_path(&dockerfile, &o).unwrap();
        assert_eq!(out.kind, "code");
        assert!(
            out.text.contains("Format: Kode (Dockerfile)"),
            "{}",
            out.text
        );
        assert!(
            out.summary.starts_with("Kode: Dockerfile (Dockerfile,"),
            "{}",
            out.summary
        );
        assert!(out.text.contains("FROM alpine:3.20"));

        let weird = dir.write("catatan.xyz", b"halo dari file aneh\n");
        let out = read_path(&weird, &o).unwrap();
        assert_eq!(out.kind, "text");
        assert!(
            out.summary.starts_with("Teks: catatan.xyz ("),
            "{}",
            out.summary
        );
        assert!(out.text.contains("halo dari file aneh"));

        let noext = dir.write("LICENSE", b"MIT License\n");
        let out = read_path(&noext, &o).unwrap();
        assert_eq!(out.kind, "text");
        assert!(out.text.contains("MIT License"));
    }

    #[test]
    fn text_invalid_utf8_uses_latin1_fallback_with_warning() {
        let dir = TempDir::new("text-latin1");
        let o = opts(&dir);
        let path = dir.write("latin.txt", b"caf\xe9 latte\n");
        let out = read_path(&path, &o).unwrap();
        assert_eq!(out.kind, "txt");
        assert!(out.text.contains("café latte"), "{}", out.text);
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("Latin-1") || w.contains("UTF-8")),
            "warnings: {:?}",
            out.warnings
        );
        assert!(out.text.contains("Peringatan: "), "{}", out.text);
        assert!(!out.truncated);
    }

    #[test]
    fn text_binary_and_bad_inputs_error_actionably() {
        let dir = TempDir::new("text-errors");
        let o = opts(&dir);

        let nul_text = dir.write("rusak.txt", b"abc\x00def\x00ghi");
        let err = read_path(&nul_text, &o).unwrap_err();
        assert!(err.contains("biner"), "{err}");
        assert!(err.contains("rusak.txt"), "{err}");
        assert!(err.contains("PDF"), "should list supported formats: {err}");

        let binary = dir.write("data.bin", &[0u8, 1, 2, 3, 0, 0, 255, 254, 0, 7]);
        let err = read_path(&binary, &o).unwrap_err();
        assert!(err.contains("tidak didukung"), "{err}");
        assert!(err.contains("data.bin"), "{err}");
        for needle in ["PDF", "gambar", "arsip"] {
            assert!(err.contains(needle), "error should list '{needle}': {err}");
        }

        let ole_bin = dir.write("misterius.bin", &ole_fixture(&["WordDocument"]));
        let err = read_path(&ole_bin, &o).unwrap_err();
        assert!(err.contains("Office lama"), "{err}");

        let missing = dir.join("tidak-ada.txt");
        let err = read_path(&missing, &o).unwrap_err();
        assert!(err.contains("tidak ditemukan"), "{err}");

        let folder = dir.join("subfolder");
        fs::create_dir_all(&folder).unwrap();
        let err = read_path(&folder, &o).unwrap_err();
        assert!(err.contains("bukan file"), "{err}");
        assert!(err.contains("folder"), "{err}");

        let empty_txt = dir.write("kosong.txt", b"");
        let out = read_path(&empty_txt, &o).unwrap();
        assert_eq!(out.kind, "txt");
        assert!(out.text.contains("kosong"), "{}", out.text);
        assert!(out.summary.contains("kosong"), "{}", out.summary);

        let empty_pdf = dir.write("kosong.pdf", b"");
        let err = read_path(&empty_pdf, &o).unwrap_err();
        assert!(err.contains("kosong") && err.contains("PDF"), "{err}");
    }

    #[test]
    fn text_truncates_to_max_chars_and_marks_summary() {
        let dir = TempDir::new("text-cap");
        let content = "a".repeat(3_000);
        let path = dir.write("besar.txt", content.as_bytes());
        let o = ReadOptions {
            max_chars: 200,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o).unwrap();
        assert!(out.truncated);
        assert!(
            out.text.chars().count() <= 200,
            "text exceeded cap: {} chars",
            out.text.chars().count()
        );
        assert!(out.text.contains("terpotong"), "{}", out.text);
        assert!(out.summary.contains("terpotong"), "{}", out.summary);
        assert!(
            out.summary.starts_with("TXT: besar.txt (3.000 karakter"),
            "{}",
            out.summary
        );
    }

    #[test]
    fn csv_tsv_render_markdown_tables() {
        let dir = TempDir::new("csv");
        let o = opts(&dir);

        let csv = dir.write(
            "data.csv",
            "nama,catatan,nilai\n\"Ana\",\"suka, makan\",10\n\"Budi\",\"baris\nbaru\",20\n"
                .as_bytes(),
        );
        let out = read_path(&csv, &o).unwrap();
        assert_eq!(out.kind, "csv");
        assert!(
            out.text.contains("| nama | catatan | nilai |"),
            "{}",
            out.text
        );
        assert!(out.text.contains("| --- | --- | --- |"), "{}", out.text);
        assert!(
            out.text.contains("| Ana | suka, makan | 10 |"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("| Budi | baris baru | 20 |"),
            "{}",
            out.text
        );
        assert_eq!(out.summary, "CSV: data.csv (2 baris × 3 kolom)");
        assert!(!out.truncated);
        assert!(out.images.is_empty());

        // Semicolon-delimited CSV (common in Indonesian Excel exports).
        let semi = dir.write("nilai.csv", "nama;nilai\nAna;90\nBudi;85\n".as_bytes());
        let out = read_path(&semi, &o).unwrap();
        assert!(out.text.contains("| nama | nilai |"), "{}", out.text);
        assert!(out.text.contains("| Ana | 90 |"), "{}", out.text);

        // TSV.
        let tsv = dir.write("data.tsv", "kode\tnama\nA1\tApel\nB2\tJeruk\n".as_bytes());
        let out = read_path(&tsv, &o).unwrap();
        assert_eq!(out.kind, "csv");
        assert!(out.text.contains("Format: TSV"), "{}", out.text);
        assert!(out.text.contains("| kode | nama |"), "{}", out.text);
        assert!(out.text.contains("| A1 | Apel |"), "{}", out.text);
        assert_eq!(out.summary, "TSV: data.tsv (2 baris × 2 kolom, TSV)");

        // Pipes inside cells are escaped for Markdown.
        let pipe = dir.write("pipa.csv", "kode,teks\n1,\"a|b\"\n".as_bytes());
        let out = read_path(&pipe, &o).unwrap();
        assert!(out.text.contains("a\\|b"), "{}", out.text);

        // Unterminated quote: raw fallback with a warning, no error.
        let bad = dir.write("rusak.csv", "a,b\n\"tidak ditutup,2\n".as_bytes());
        let out = read_path(&bad, &o).unwrap();
        assert_eq!(out.kind, "csv");
        assert!(out.text.contains("\"tidak ditutup"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("teks mentah")),
            "{:?}",
            out.warnings
        );
        assert!(out.summary.contains("teks mentah"), "{}", out.summary);
    }

    #[test]
    fn csv_table_caps_rows_and_columns() {
        let dir = TempDir::new("csv-cap");
        let o = opts(&dir);
        let mut text = String::from("n\n");
        for i in 0..505 {
            text.push_str(&format!("{i}\n"));
        }
        let path = dir.write("besar.csv", text.as_bytes());
        let out = read_path(&path, &o).unwrap();
        assert!(out.truncated);
        assert!(out.text.contains("| n |"), "{}", out.text);
        assert!(out.text.contains("| 499 |"), "{}", out.text);
        assert!(
            !out.text.contains("| 500 |"),
            "row 500 must be capped: {}",
            out.text
        );
        assert!(out.text.contains("tabel terpotong"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("Tabel dipotong")),
            "{:?}",
            out.warnings
        );
        assert!(
            out.summary
                .starts_with("CSV: besar.csv (505 baris × 1 kolom"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains("terpotong"), "{}", out.summary);
    }

    #[test]
    fn json_and_jsonl_pretty_print_or_fall_back_to_raw() {
        let dir = TempDir::new("json");
        let o = opts(&dir);

        let json = dir.write("config.json", br#"{"nama":"Ana","umur":20,"aktif":true}"#);
        let out = read_path(&json, &o).unwrap();
        assert_eq!(out.kind, "json");
        assert!(out.text.contains("\"nama\": \"Ana\""), "{}", out.text);
        assert!(out.text.contains("\n  \"umur\": 20"), "{}", out.text);
        assert!(out.text.contains("\n  \"aktif\": true"), "{}", out.text);
        assert!(
            out.summary.starts_with("JSON: config.json ("),
            "{}",
            out.summary
        );
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);

        let bad = dir.write("rusak.json", b"{ \"nama\": ");
        let out = read_path(&bad, &o).unwrap();
        assert_eq!(out.kind, "json");
        assert!(out.text.contains("{ \"nama\":"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("tidak valid")),
            "{:?}",
            out.warnings
        );
        assert!(out.summary.contains("teks mentah"), "{}", out.summary);

        let jsonl = dir.write(
            "baris.jsonl",
            br#"{"id":1,"nama":"Ana"}
{"id":2,"nama":"Budi"}
"#,
        );
        let out = read_path(&jsonl, &o).unwrap();
        assert_eq!(out.kind, "json");
        assert!(out.text.contains("\"id\": 1"), "{}", out.text);
        assert!(out.text.contains("\"nama\": \"Budi\""), "{}", out.text);
        assert!(
            out.summary.starts_with("JSONL: baris.jsonl (2 baris,"),
            "{}",
            out.summary
        );
        assert!(!out.truncated);

        let bad_jsonl = dir.write("rusak.jsonl", b"{\"id\":1}\nbukan json\n");
        let out = read_path(&bad_jsonl, &o).unwrap();
        assert!(out.text.contains("bukan json"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("teks mentah")),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn html_is_stripped_to_readable_text_with_title() {
        let dir = TempDir::new("html");
        let o = opts(&dir);
        let html = r#"<!DOCTYPE html>
<html><head><title>Halaman Uji</title>
<style>body { color: red; }</style>
<script>alert('jangan-dieksekusi')</script>
</head><body>
<h1>Judul Utama</h1>
<p>Halo &amp; selamat datang.</p>
<p>Tag &lt;b&gt;literal&lt;/b&gt; tetap teks.</p>
<ul><li>Satu</li><li>Dua</li></ul>
<table><tr><td>Sel</td><td>Nilai</td></tr></table>
<!-- komentar tersembunyi -->
</body></html>"#;
        let path = dir.write("halaman.html", html.as_bytes());
        let out = read_path(&path, &o).unwrap();
        assert_eq!(out.kind, "html");
        assert!(out.text.contains("Judul: Halaman Uji"), "{}", out.text);
        assert!(out.text.contains("Judul Utama"), "{}", out.text);
        assert!(out.text.contains("Halo & selamat datang."), "{}", out.text);
        assert!(
            out.text.contains("Tag <b>literal</b> tetap teks."),
            "{}",
            out.text
        );
        assert!(out.text.contains("- Satu"), "{}", out.text);
        assert!(out.text.contains("- Dua"), "{}", out.text);
        assert!(out.text.contains("Sel | Nilai"), "{}", out.text);
        for forbidden in [
            "jangan-dieksekusi",
            "color: red",
            "<script",
            "<p>",
            "komentar tersembunyi",
        ] {
            assert!(
                !out.text.contains(forbidden),
                "HTML leak '{forbidden}' in {:?}",
                out.text
            );
        }
        assert!(
            out.summary
                .starts_with("HTML: halaman.html (Judul: \"Halaman Uji\","),
            "{}",
            out.summary
        );
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    // ─────────────────────────────── image tests ─────────────────────────────

    #[test]
    fn image_png_becomes_jpeg_attachment_with_metadata() {
        let dir = TempDir::new("img-png");
        let o = opts(&dir);
        let img = pattern_image(64, 48);
        let path = dir.write("foto.png", &png_bytes(&img));
        let out = read_path(&path, &o).unwrap();
        assert_eq!(out.kind, "image");
        assert_eq!(out.images.len(), 1);
        let att = &out.images[0];
        assert_eq!(att.mime, "image/jpeg");
        assert!(
            att.data_url.starts_with("data:image/jpeg;base64,"),
            "{}",
            &att.data_url[..40.min(att.data_url.len())]
        );
        assert_eq!(att.label, "Gambar: foto.png (PNG 64x48)");
        assert_eq!((att.width, att.height), (64, 48));
        let decoded = decode_attachment(att);
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
        assert_eq!(out.summary, "Gambar: foto.png (PNG 64x48; dilampirkan)");
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        // Text header: real format, bytes, dimensions and the attachment note;
        // never a data URL / base64 dump.
        assert!(
            out.text.starts_with("File: foto.png\nFormat: Gambar PNG\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Ukuran: "), "{}", out.text);
        assert!(out.text.contains("Dimensi: 64x48"), "{}", out.text);
        assert!(
            out.text.contains("dilampirkan ke model vision"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("base64"), "{}", out.text);
        assert!(!out.text.contains("data:image"), "{}", out.text);
    }

    #[test]
    fn image_detected_by_content_and_extension_mismatch_warned() {
        let dir = TempDir::new("img-mismatch");
        let o = opts(&dir);
        let png = png_bytes(&pattern_image(40, 30));

        // A PNG named `.jpg`: sniff says PNG, warning explains the lie.
        let mislabeled = dir.write("salah.jpg", &png);
        let out = read_path(&mislabeled, &o).unwrap();
        assert_eq!(out.kind, "image");
        assert_eq!(out.images.len(), 1);
        let att = &out.images[0];
        assert_eq!(att.label, "Gambar: salah.jpg (PNG 40x30)");
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("Ekstensi .jpg") && w.contains("PNG")),
            "warnings: {:?}",
            out.warnings
        );
        assert!(
            out.text.contains("Peringatan: Ekstensi .jpg"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Gambar dilampirkan"), "{}", out.text);
        assert!(
            out.summary
                .starts_with("Gambar: salah.jpg (PNG 40x30; dilampirkan"),
            "{}",
            out.summary
        );

        // A PNG with a non-image extension is still detected by content.
        let hidden = dir.write("gambar.bin", &png);
        let out = read_path(&hidden, &o).unwrap();
        assert_eq!(out.kind, "image");
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].label, "Gambar: gambar.bin (PNG 40x30)");
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    #[test]
    fn image_vision_off_and_max_images_zero_have_no_attachments() {
        let dir = TempDir::new("img-novision");
        let png = png_bytes(&pattern_image(64, 48));
        let path = dir.write("foto.png", &png);

        let o = ReadOptions {
            allow_images: false,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o).unwrap();
        assert_eq!(out.kind, "image");
        assert!(out.images.is_empty());
        assert!(!out.text.contains("base64"));
        assert!(out.text.contains("tidak mendukung vision"), "{}", out.text);
        assert!(out.text.contains("Supports vision"), "{}", out.text);
        assert!(out.text.contains("tampilkan"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("vision")),
            "{:?}",
            out.warnings
        );
        assert_eq!(out.summary, "Gambar: foto.png (PNG 64x48; vision nonaktif)");
        assert!(out.text.contains("Lampiran: tidak ada"), "{}", out.text);

        let o2 = ReadOptions {
            max_images: 0,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o2).unwrap();
        assert!(out.images.is_empty());
        assert!(
            out.warnings.iter().any(|w| w.contains("max_images=0")),
            "{:?}",
            out.warnings
        );
        assert!(
            out.summary.ends_with("tidak dilampirkan)"),
            "{}",
            out.summary
        );
    }

    #[test]
    fn image_resized_to_max_dim_and_compressed_under_byte_target() {
        let dir = TempDir::new("img-resize");
        let noisy = noisy_image(480, 320);
        let path = dir.write("besar.png", &png_bytes(&noisy));

        // Resize: longest side capped at 128 px.
        let o = ReadOptions {
            image_max_dim: 128,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o).unwrap();
        let att = &out.images[0];
        assert_eq!((att.width, att.height), (128, 85));
        assert_eq!(att.label, "Gambar: besar.png (PNG 128x85)");
        let decoded = decode_attachment(att);
        assert_eq!((decoded.width(), decoded.height()), (128, 85));
        assert!(
            out.text.contains("Dimensi: 480x320 (lampiran 128x85)"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("Dimensi disesuaikan dari 480x320 menjadi 128x85"),
            "{}",
            out.text
        );

        // Byte target: a noisy image must shrink/step quality until the data
        // URL fits within image_max_bytes.
        let o2 = ReadOptions {
            image_max_dim: 480,
            image_max_bytes: 25_000,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o2).unwrap();
        let att = &out.images[0];
        assert!(
            att.data_url.len() <= 25_000,
            "data URL {} bytes exceeds target 25000",
            att.data_url.len()
        );
        assert!(att.width <= 480 && att.height <= 320);
        assert!(att.width > 0 && att.height > 0);
        let decoded = decode_attachment(att);
        assert!(decoded.width() > 0 && decoded.height() > 0);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    #[test]
    fn image_animated_gif_uses_first_frame_and_notes_frame_count() {
        let dir = TempDir::new("img-gif");
        let o = opts(&dir);
        let frames = vec![
            image::RgbaImage::from_pixel(32, 24, image::Rgba([255, 0, 0, 255])),
            image::RgbaImage::from_pixel(32, 24, image::Rgba([0, 255, 0, 255])),
            image::RgbaImage::from_pixel(32, 24, image::Rgba([0, 0, 255, 255])),
        ];
        let path = dir.write("animasi.gif", &gif_bytes(&frames));
        let out = read_path(&path, &o).unwrap();
        assert_eq!(out.kind, "image");
        assert_eq!(out.images.len(), 1);
        let att = &out.images[0];
        assert!(att.label.contains("(GIF 32x24, 3 frame)"), "{}", att.label);
        assert!(out.text.contains("Animasi: 3 frame"), "{}", out.text);
        assert!(out.text.contains("hanya frame pertama"), "{}", out.text);
        assert!(
            out.summary.contains("3 frame; dilampirkan"),
            "{}",
            out.summary
        );
        assert!(out.text.split("Peringatan:").count() <= 1, "{}", out.text);
    }

    #[test]
    fn image_corrupt_file_errors_without_panicking() {
        let dir = TempDir::new("img-corrupt");
        let o = opts(&dir);
        let path = dir.write("rusak.png", b"ini jelas bukan gambar PNG");
        let err = read_path(&path, &o).unwrap_err();
        assert!(err.contains("rusak.png"), "{err}");
        assert!(err.contains("gambar"), "{err}");
        assert!(err.contains("valid") || err.contains("rusak"), "{err}");
        assert!(!err.contains("panicked"), "{err}");
    }

    // ─────────────────────────────── PDF tests ────────────────────────────────

    #[test]
    fn pdf_text_extraction_pages_markers_and_page_cap() {
        if !poppler_text_ready() {
            eprintln!("skipping pdf_text test: poppler-utils (pdfinfo/pdftotext) tidak tersedia");
            return;
        }
        let _pdf = lock_pdf();
        let dir = TempDir::new("pdf-text");
        let o = opts(&dir);
        let pdf = build_pdf(&[
            &pdf_text_page("Halaman satu berisi teks dokumen uji yang cukup panjang."),
            &pdf_text_page("Halaman dua juga berisi teks yang cukup panjang."),
        ]);
        let path = dir.write("laporan.pdf", &pdf);
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("pdf: {e}"));
        assert_eq!(out.kind, "pdf");
        assert!(
            out.text.starts_with("File: laporan.pdf\nFormat: PDF\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halaman: 2"), "{}", out.text);
        assert!(out.text.contains("--- Halaman 1 ---"), "{}", out.text);
        assert!(out.text.contains("--- Halaman 2 ---"), "{}", out.text);
        assert!(
            out.text.contains("Halaman satu berisi teks dokumen uji"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("Halaman dua juga berisi teks"),
            "{}",
            out.text
        );
        assert!(out.images.is_empty());
        assert_eq!(out.summary, "PDF 2 hlm");
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert!(!out.text.contains("pindai"), "{}", out.text);

        let o_cap = ReadOptions {
            max_pdf_pages: 1,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o_cap).unwrap();
        assert!(out.truncated);
        assert!(out.text.contains("--- Halaman 1 ---"), "{}", out.text);
        assert!(!out.text.contains("--- Halaman 2 ---"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("max_pdf_pages")),
            "{:?}",
            out.warnings
        );
        assert_eq!(out.summary, "PDF 2 hlm (menampilkan 1 dari 2 hlm)");
    }

    #[test]
    fn pdf_scanned_page_is_rendered_and_vision_toggle_works() {
        if !poppler_text_ready() {
            eprintln!("skipping pdf_scan test: poppler-utils tidak tersedia");
            return;
        }
        let _pdf = lock_pdf();
        let dir = TempDir::new("pdf-scan");
        let pdf = build_pdf(&[
            &pdf_text_page("Halaman pertama berisi teks yang cukup panjang untuk diuji."),
            &pdf_rect_page(),
        ]);
        let path = dir.write("campuran.pdf", &pdf);
        let o = opts(&dir);
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("pdf: {e}"));
        assert_eq!(out.kind, "pdf");
        assert!(out.text.contains("--- Halaman 1 ---"), "{}", out.text);
        assert!(out.text.contains("--- Halaman 2 ---"), "{}", out.text);
        assert!(
            out.text.contains("Halaman pertama berisi teks"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("base64"), "{}", out.text);

        if poppler_render_ready() {
            assert_eq!(out.images.len(), 1, "warnings: {:?}", out.warnings);
            let att = &out.images[0];
            assert_eq!(att.label, "PDF halaman 2 (scan)");
            assert!(
                att.mime == "image/jpeg" || att.mime == "image/png",
                "{}",
                att.mime
            );
            assert!(
                att.data_url
                    .starts_with(&format!("data:{};base64,", att.mime)),
                "{}",
                &att.data_url[..40.min(att.data_url.len())]
            );
            assert!(att.width > 0 && att.height > 0);
            let decoded = decode_attachment(att);
            assert!(decoded.width() > 0 && decoded.height() > 0);
            assert!(
                out.text
                    .contains("dilampirkan sebagai gambar ke model vision"),
                "{}",
                out.text
            );
            assert!(
                out.text.contains("Lampiran gambar: PDF halaman 2 (scan)"),
                "{}",
                out.text
            );
            assert_eq!(out.summary, "PDF 2 hlm (1 halaman scan dilampirkan)");
            assert!(
                !out.truncated,
                "attached scan should not be truncated: {:?}",
                out.warnings
            );
        } else {
            eprintln!("pdf renderer tidak tersedia; memeriksa fallback error render");
            assert!(out.images.is_empty());
            assert!(
                out.warnings.iter().any(|w| w.contains("render")),
                "{:?}",
                out.warnings
            );
            assert!(
                out.text
                    .contains("tidak dilampirkan karena render halaman 2 gagal"),
                "{}",
                out.text
            );
            assert_eq!(out.summary, "PDF 2 hlm (1 halaman scan tidak dilampirkan)");
        }

        // Vision disabled: no attachment, warning + actionable note in text.
        let o_no = ReadOptions {
            allow_images: false,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o_no).unwrap();
        assert!(out.images.is_empty());
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("tidak mendukung vision")),
            "{:?}",
            out.warnings
        );
        assert!(
            out.text
                .contains("tidak dilampirkan karena profil model aktif tidak mendukung vision"),
            "{}",
            out.text
        );
        assert!(
            !out.text.contains("Lampiran gambar: PDF"),
            "no attachment list should be printed: {}",
            out.text
        );
        assert_eq!(out.summary, "PDF 2 hlm (1 halaman scan tidak dilampirkan)");
        assert!(!out.truncated);

        // max_scan_pages=0: cap skips scans without rendering; truncated flag set.
        let o_zero = ReadOptions {
            max_scan_pages: 0,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o_zero).unwrap();
        assert!(out.images.is_empty());
        assert!(out.truncated);
        assert!(
            out.warnings.iter().any(|w| w.contains("max_scan_pages=0")),
            "{:?}",
            out.warnings
        );
        assert!(out.text.contains("max_scan_pages=0"), "{}", out.text);
        assert_eq!(out.summary, "PDF 2 hlm (1 halaman scan tidak dilampirkan)");
    }

    #[test]
    fn pdf_all_scan_document_attaches_first_pages_and_notes_no_text() {
        if !poppler_text_ready() || !poppler_render_ready() {
            eprintln!("skipping pdf_all_scan test: poppler-utils/pdf renderer tidak tersedia");
            return;
        }
        let _pdf = lock_pdf();
        let dir = TempDir::new("pdf-all-scan");
        let pdf = build_pdf(&[&pdf_rect_page(), &pdf_rect_page(), &pdf_rect_page()]);
        let path = dir.write("scan.pdf", &pdf);
        let o = ReadOptions {
            max_scan_pages: 2,
            image_max_dim: 256,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("scan pdf: {e}"));
        assert_eq!(out.kind, "pdf");
        assert_eq!(out.images.len(), 2, "warnings: {:?}", out.warnings);
        assert_eq!(out.images[0].label, "PDF halaman 1 (scan)");
        assert_eq!(out.images[1].label, "PDF halaman 2 (scan)");
        assert!(
            out.warnings.iter().any(|w| w.contains("tidak ada teks")),
            "{:?}",
            out.warnings
        );
        assert!(
            out.warnings.iter().any(|w| w.contains("Hanya 2 dari 3")),
            "{:?}",
            out.warnings
        );
        assert!(out.truncated);
        assert_eq!(out.summary, "PDF 3 hlm (2 dari 3 halaman scan dilampirkan)");
        assert!(
            out.text
                .contains("Lampiran gambar: PDF halaman 1 (scan), PDF halaman 2 (scan)"),
            "{}",
            out.text
        );
        assert!(out.text.contains("--- Halaman 3 ---"), "{}", out.text);
        assert!(
            out.text
                .contains("tidak dilampirkan karena batas halaman scan"),
            "{}",
            out.text
        );

        // max_images is an independent cap on attachments.
        let o2 = ReadOptions {
            max_scan_pages: 6,
            max_images: 1,
            image_max_dim: 256,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o2).unwrap();
        assert_eq!(out.images.len(), 1);
        assert!(out.truncated);
        assert_eq!(out.summary, "PDF 3 hlm (1 dari 3 halaman scan dilampirkan)");
    }

    #[test]
    fn pdf_corrupt_file_errors_actionably() {
        if !poppler_text_ready() {
            eprintln!(
                "skipping pdf_corrupt test: poppler-utils (pdfinfo/pdftotext) tidak tersedia"
            );
            return;
        }
        let _pdf = lock_pdf();
        let dir = TempDir::new("pdf-corrupt");
        let o = opts(&dir);
        let corrupt = dir.write("rusak.pdf", b"ini bukan pdf sama sekali");
        let err = read_path(&corrupt, &o).unwrap_err();
        assert!(err.contains("rusak.pdf"), "{err}");
        assert!(err.contains("PDF"), "{err}");
        assert!(
            err.contains("rusak") || err.contains("poppler") || err.contains("tidak"),
            "{err}"
        );
        assert!(!err.contains("panicked"), "{err}");
    }

    // ────────────────────────────── Office tests ──────────────────────────────

    #[test]
    fn office_modern_documents_extract_text_via_builtin_fallback() {
        if python_command().is_none() {
            eprintln!("skipping office_modern test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("office-modern");
        let o = opts(&dir);
        let lo_installed = media::office::libreoffice_available();

        // DOCX
        let docx = dir.write("laporan.docx", &docx_fixture());
        let out = read_path(&docx, &o).unwrap_or_else(|e| panic!("docx: {e}"));
        assert_eq!(out.kind, "docx");
        assert!(out.images.is_empty());
        assert!(
            out.text.starts_with("File: laporan.docx\nFormat: DOCX\n"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("Laporan Penjualan Kuartal"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Total naik 20%"), "{}", out.text);
        assert!(
            out.summary.starts_with("DOCX: laporan.docx ("),
            "{}",
            out.summary
        );
        assert!(out.summary.ends_with("karakter)"), "{}", out.summary);
        if !lo_installed {
            assert!(
                out.warnings
                    .iter()
                    .any(|w| w.contains("LibreOffice is not installed")),
                "warnings: {:?}",
                out.warnings
            );
            assert!(
                out.text
                    .contains("Peringatan: LibreOffice is not installed"),
                "{}",
                out.text
            );
            assert!(
                dir.cache().join("office").is_dir(),
                "office cache dir should be created on demand"
            );
        }

        // XLSX
        let xlsx = dir.write("nilai.xlsx", &xlsx_fixture());
        let out = read_path(&xlsx, &o).unwrap_or_else(|e| panic!("xlsx: {e}"));
        assert_eq!(out.kind, "xlsx");
        assert!(out.text.contains("Nilai"), "{}", out.text);
        assert!(out.text.contains("Alpha"), "{}", out.text);
        assert!(out.text.contains("42"), "{}", out.text);
        assert!(
            out.summary.starts_with("XLSX: nilai.xlsx ("),
            "{}",
            out.summary
        );

        // PPTX
        let pptx = dir.write("slide.pptx", &pptx_fixture());
        let out = read_path(&pptx, &o).unwrap_or_else(|e| panic!("pptx: {e}"));
        assert_eq!(out.kind, "pptx");
        assert!(out.text.contains("Presentasi Uji"), "{}", out.text);
        assert!(out.text.contains("Poin pertama"), "{}", out.text);
        assert!(
            out.summary.starts_with("PPTX: slide.pptx ("),
            "{}",
            out.summary
        );

        // RTF
        let rtf = dir.write("surat.rtf", &rtf_fixture());
        let out = read_path(&rtf, &o).unwrap_or_else(|e| panic!("rtf: {e}"));
        assert_eq!(out.kind, "rtf");
        assert!(out.text.contains("Laporan RTF"), "{}", out.text);
        assert!(
            out.text.contains("Ini isi dokumen RTF sederhana."),
            "{}",
            out.text
        );
        assert!(
            out.summary.starts_with("RTF: surat.rtf ("),
            "{}",
            out.summary
        );
    }

    #[test]
    fn office_legacy_and_corrupt_files_error_actionably() {
        let dir = TempDir::new("office-legacy");
        let o = opts(&dir);

        if !media::office::libreoffice_available() {
            let doc = dir.write("laporan.doc", &ole_fixture(&["WordDocument"]));
            let err = read_path(&doc, &o).unwrap_err();
            assert!(err.contains("LibreOffice"), "{err}");
            assert!(err.contains("tidak terpasang"), "{err}");
            assert!(
                err.contains("Konversi") || err.contains("konversi"),
                "{err}"
            );
            assert!(err.contains(".docx"), "{err}");
            assert!(err.contains("Office lama"), "{err}");

            let xls = dir.write("data.xls", &ole_fixture(&["Workbook"]));
            let err = read_path(&xls, &o).unwrap_err();
            assert!(
                err.contains("LibreOffice") && err.contains(".xlsx"),
                "{err}"
            );
        } else {
            eprintln!("skipping legacy .doc error assertion: LibreOffice terpasang");
        }

        // Corrupt .docx: clear error, never garbage.
        let bad = dir.write("rusak.docx", b"ini bukan dokumen office");
        let err = read_path(&bad, &o).unwrap_err();
        assert!(err.contains("rusak.docx"), "{err}");
        assert!(err.contains("Office"), "{err}");
        assert!(err.contains("rusak") || err.contains("format"), "{err}");

        // Legacy extension with plain text: still a clear Office error.
        let fake = dir.write("palsu.doc", b"teks biasa yang dinamai .doc");
        let err = read_path(&fake, &o).unwrap_err();
        assert!(err.contains("palsu.doc"), "{err}");
        assert!(err.contains("Office"), "{err}");

        // Content wins over extension: DOCX bytes named `.doc`.
        if python_command().is_some() && !media::office::libreoffice_available() {
            let mislabeled = dir.write("salah.doc", &docx_fixture());
            let out = read_path(&mislabeled, &o).unwrap_or_else(|e| panic!("mislabeled docx: {e}"));
            assert_eq!(out.kind, "docx");
            assert!(
                out.text.contains("Laporan Penjualan Kuartal"),
                "{}",
                out.text
            );
            assert!(
                out.warnings.iter().any(|w| w.contains("Ekstensi .doc")),
                "{:?}",
                out.warnings
            );
        }
    }

    // ─────────────────────────────── EPUB tests ───────────────────────────────

    fn epub_fixture() -> Vec<u8> {
        let container = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="bookid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:title>Petualangan Uji</dc:title><dc:creator>Penulis Uji</dc:creator><dc:language>id</dc:language>
</metadata>
<manifest>
<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
<item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
<item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
</manifest>
<spine><itemref idref="nav"/><itemref idref="ch1"/><itemref idref="ch2"/></spine>
</package>"#;
        let nav = r#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>Daftar Isi</title></head><body><nav><ol><li>Bab Satu</li><li>Bab Dua</li></ol></nav></body></html>"#;
        let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>Bab 1</title><style>p{color:red}</style></head><body><h1>Bab Satu</h1><p>Halo dari bab satu &amp; selamat membaca.</p><script>alert('x')</script></body></html>"#;
        let ch2 = r#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><body><h1>Bab Dua</h1><p>Penutup cerita.</p></body></html>"#;
        zip_of(&[
            ("mimetype", "application/epub+zip"),
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/nav.xhtml", nav),
            ("OEBPS/ch1.xhtml", ch1),
            ("OEBPS/ch2.xhtml", ch2),
        ])
    }

    #[test]
    fn epub_extracts_metadata_and_sections() {
        if python_command().is_none() {
            eprintln!("skipping epub test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("epub");
        let o = opts(&dir);
        let path = dir.write("buku.epub", &epub_fixture());
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("epub: {e}"));
        assert_eq!(out.kind, "epub");
        assert!(
            out.text.starts_with("File: buku.epub\nFormat: EPUB\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Judul: Petualangan Uji"), "{}", out.text);
        assert!(out.text.contains("Penulis: Penulis Uji"), "{}", out.text);
        assert!(out.text.contains("--- Bagian 1: ch1 ---"), "{}", out.text);
        assert!(out.text.contains("--- Bagian 2: ch2 ---"), "{}", out.text);
        assert!(out.text.contains("Bab Satu"), "{}", out.text);
        assert!(
            out.text.contains("Halo dari bab satu & selamat membaca."),
            "{}",
            out.text
        );
        assert!(out.text.contains("Penutup cerita."), "{}", out.text);
        for forbidden in ["alert('x')", "color:red", "Daftar Isi", "nav.xhtml", "<p>"] {
            assert!(
                !out.text.contains(forbidden),
                "EPUB leak '{forbidden}' in {:?}",
                out.text
            );
        }
        assert!(
            out.summary.starts_with("EPUB: buku.epub (Petualangan Uji,"),
            "{}",
            out.summary
        );
        assert!(out.summary.ends_with("karakter)"), "{}", out.summary);
        assert!(!out.truncated);
        assert!(out.images.is_empty());
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);

        // max_epub_chars cap
        let o_cap = ReadOptions {
            max_epub_chars: 30,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o_cap).unwrap();
        assert!(out.truncated);
        assert!(
            out.warnings.iter().any(|w| w.contains("max_epub_chars")),
            "{:?}",
            out.warnings
        );
        assert!(out.summary.contains("terpotong"), "{}", out.summary);

        // Corrupt / non-EPUB inputs.
        let bad = dir.write("rusak.epub", b"bukan zip sama sekali");
        let err = read_path(&bad, &o).unwrap_err();
        assert!(err.contains("EPUB") && err.contains("rusak.epub"), "{err}");
        let no_container = dir.write("tanpa.epub", &build_zip_owned(&[("a.txt", b"x".to_vec())]));
        let err = read_path(&no_container, &o).unwrap_err();
        assert!(
            err.contains("container.xml") || err.contains("valid"),
            "{err}"
        );
    }

    // ─────────────────────────────── Email tests ──────────────────────────────

    #[test]
    fn email_plain_headers_and_body() {
        if python_command().is_none() {
            eprintln!("skipping email test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("email-plain");
        let o = opts(&dir);
        let eml = "From: Ana <ana@example.com>\nTo: Budi <budi@example.com>\nCc: Citra <citra@example.com>\nSubject: Rapat Mingguan\nDate: Mon, 19 Dec 2026 10:00:00 +0700\nContent-Type: text/plain; charset=utf-8\n\nHalo Budi,\nRapat dimulai jam 10.\n";
        let path = dir.write("surat.eml", eml.as_bytes());
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("eml: {e}"));
        assert_eq!(out.kind, "email");
        assert!(
            out.text
                .starts_with("File: surat.eml\nFormat: Email (EML)\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Dari: "), "{}", out.text);
        assert!(out.text.contains("ana@example.com"), "{}", out.text);
        assert!(out.text.contains("Kepada: "), "{}", out.text);
        assert!(out.text.contains("budi@example.com"), "{}", out.text);
        assert!(out.text.contains("Cc: "), "{}", out.text);
        assert!(out.text.contains("citra@example.com"), "{}", out.text);
        assert!(out.text.contains("Subjek: Rapat Mingguan"), "{}", out.text);
        assert!(out.text.contains("Tanggal: "), "{}", out.text);
        assert!(out.text.contains("Halo Budi,"), "{}", out.text);
        assert!(out.text.contains("Rapat dimulai jam 10."), "{}", out.text);
        assert!(!out.text.contains("Lampiran"), "{}", out.text);
        assert!(
            out.summary
                .starts_with("Email: surat.eml (Subjek: \"Rapat Mingguan\" — "),
            "{}",
            out.summary
        );
        assert!(out.summary.ends_with("karakter)"), "{}", out.summary);
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    #[test]
    fn email_multipart_html_fallback_and_attachment_text() {
        if python_command().is_none() {
            eprintln!("skipping email multipart test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("email-multipart");
        let o = opts(&dir);
        let raw = "From: Ana <ana@example.com>\nTo: Budi <budi@example.com>\nSubject: Laporan Mingguan\nDate: Mon, 19 Dec 2026 10:00:00 +0700\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"BATAS\"\n\n--BATAS\nContent-Type: text/html; charset=utf-8\n\n<html><body><p>Halo <b>dunia</b>!</p><script>alert('x')</script></body></html>\n--BATAS\nContent-Type: text/plain; charset=utf-8; name=\"catatan.txt\"\nContent-Disposition: attachment; filename=\"catatan.txt\"\nContent-Transfer-Encoding: base64\n\nSGFsbyBkYXJpIGxhbXBpcmFu\n--BATAS--\n";
        let path = dir.write("laporan.eml", raw.as_bytes());
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("eml multipart: {e}"));
        assert_eq!(out.kind, "email");
        assert!(out.text.contains("Halo dunia!"), "{}", out.text);
        for forbidden in ["alert('x')", "<b>", "Halo <b>"] {
            assert!(
                !out.text.contains(forbidden),
                "email leak '{forbidden}' in {:?}",
                out.text
            );
        }
        assert!(
            out.warnings.iter().any(|w| w.contains("HTML")),
            "{:?}",
            out.warnings
        );
        assert!(out.text.contains("Lampiran: 1"), "{}", out.text);
        assert!(
            out.text
                .contains("- catatan.txt (text/plain, 18 B) — teks disertakan di bawah"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("--- Lampiran teks: catatan.txt ---"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo dari lampiran"), "{}", out.text);
        assert!(
            out.summary
                .starts_with("Email: laporan.eml (Subjek: \"Laporan Mingguan\" — "),
            "{}",
            out.summary
        );
        assert!(out.summary.ends_with("karakter)"), "{}", out.summary);

        // Quoted-printable plain body is decoded.
        let qp = "From: ana@example.com\nTo: budi@example.com\nSubject: QP\nMIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\nContent-Transfer-Encoding: quoted-printable\n\nHalo=20dunia=0Abaris=20dua=0A\n";
        let qp_path = dir.write("qp.eml", qp.as_bytes());
        let out = read_path(&qp_path, &o).unwrap_or_else(|e| panic!("eml qp: {e}"));
        assert!(out.text.contains("Halo dunia\nbaris dua"), "{}", out.text);
    }

    // ────────────────────────────── Subtitle tests ────────────────────────────

    #[test]
    fn subtitles_strip_timestamps_tags_and_dedupe_rolling_captions() {
        let dir = TempDir::new("subtitle");
        let o = opts(&dir);

        // SRT: timestamps/indices stripped, tags stripped, rolling duplicate
        // "Halo dunia" collapsed.
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nHalo dunia\n\n2\n00:00:03,500 --> 00:00:06,000\nHalo dunia\nBaris kedua\n\n3\n00:00:06,500 --> 00:00:08,000\n<i>Selesai.</i>\n";
        let srt_path = dir.write("film.srt", srt.as_bytes());
        let out = read_path(&srt_path, &o).unwrap();
        assert_eq!(out.kind, "subtitle");
        assert!(out.text.contains("Format: Subtitle (SRT)"), "{}", out.text);
        assert!(out.text.contains("Halo dunia"), "{}", out.text);
        assert!(out.text.contains("Baris kedua"), "{}", out.text);
        assert!(out.text.contains("Selesai."), "{}", out.text);
        assert!(!out.text.contains("-->"), "{}", out.text);
        assert!(!out.text.contains("00:00"), "{}", out.text);
        assert!(!out.text.contains("<i>"), "{}", out.text);
        assert_eq!(out.text.matches("Halo dunia").count(), 1, "{}", out.text);
        assert_eq!(out.summary, "Subtitle: film.srt (3 baris dialog)");
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);

        // WebVTT: header/NOTE/cue id/settings stripped, entities + voice tags.
        let vtt = "WEBVTT\n\nNOTE ini catatan sutradara\n\n00:00:01.000 --> 00:00:02.000\n<v Pembicara>Halo &amp; selamat pagi\n\ncue-2\n00:00:03.000 --> 00:00:04.000 align:start\nBaris VTT\n";
        let vtt_path = dir.write("film.vtt", vtt.as_bytes());
        let out = read_path(&vtt_path, &o).unwrap();
        assert_eq!(out.kind, "subtitle");
        assert!(
            out.text.contains("Format: Subtitle (WebVTT)"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo & selamat pagi"), "{}", out.text);
        assert!(out.text.contains("Baris VTT"), "{}", out.text);
        for forbidden in [
            "NOTE",
            "catatan sutradara",
            "cue-2",
            "WEBVTT",
            "align:start",
            "-->",
            "<v ",
        ] {
            assert!(
                !out.text.contains(forbidden),
                "VTT leak '{forbidden}' in {:?}",
                out.text
            );
        }
        assert_eq!(out.summary, "Subtitle: film.vtt (2 baris dialog)");

        // ASS: only Dialogue lines, override codes stripped, \N breaks kept.
        let ass = "[Script Info]\nTitle: Uji\n[V4+ Styles]\nFormat: Name\nStyle: Default\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Halo {\\i1}miring{\\i0}\\NBaris dua\n";
        let ass_path = dir.write("film.ass", ass.as_bytes());
        let out = read_path(&ass_path, &o).unwrap();
        assert_eq!(out.kind, "subtitle");
        assert!(
            out.text.contains("Format: Subtitle (ASS/SSA)"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo miring"), "{}", out.text);
        assert!(out.text.contains("Baris dua"), "{}", out.text);
        assert!(!out.text.contains("Dialogue"), "{}", out.text);
        assert!(!out.text.contains("{\\i1}"), "{}", out.text);
        assert!(!out.text.contains("Style: Default"), "{}", out.text);
        assert_eq!(out.summary, "Subtitle: film.ass (2 baris dialog)");

        // Comment-only VTT: note + warning, no error.
        let none = dir.write("kosong.vtt", b"WEBVTT\n\nNOTE hanya catatan\n");
        let out = read_path(&none, &o).unwrap();
        assert_eq!(out.kind, "subtitle");
        assert!(out.text.contains("Tidak ada dialog"), "{}", out.text);
        assert!(
            out.warnings.iter().any(|w| w.contains("Tidak ada dialog")),
            "{:?}",
            out.warnings
        );
        assert!(out.summary.contains("tidak ada dialog"), "{}", out.summary);
    }

    // ─────────────────────────────── Archive tests ────────────────────────────

    #[test]
    fn archive_zip_lists_entries_and_extracts_text() {
        if python_command().is_none() {
            eprintln!("skipping archive zip test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("archive-zip");
        let o = opts(&dir);
        let zip = build_zip_owned(&[
            ("docs/readme.txt", b"Halo arsip\nbaris dua\n".to_vec()),
            (
                "src/main.rs",
                b"fn main() { println!(\"hai\"); }\n".to_vec(),
            ),
            ("gambar.bin", vec![0u8, 1, 2, 3, 0, 255, 254, 253]),
        ]);
        let path = dir.write("arsip.zip", &zip);
        let out = read_path(&path, &o).unwrap_or_else(|e| panic!("zip: {e}"));
        assert_eq!(out.kind, "archive");
        assert!(
            out.text.starts_with("File: arsip.zip\nFormat: Arsip ZIP\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Isi arsip (3 entri):"), "{}", out.text);
        assert!(out.text.contains("- docs/readme.txt ("), "{}", out.text);
        assert!(out.text.contains("- src/main.rs ("), "{}", out.text);
        assert!(out.text.contains("- gambar.bin ("), "{}", out.text);
        assert!(out.text.contains("biner, dilewati"), "{}", out.text);
        assert!(
            out.text.contains("===== docs/readme.txt ====="),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo arsip"), "{}", out.text);
        assert!(out.text.contains("===== src/main.rs ====="), "{}", out.text);
        assert!(out.text.contains("fn main()"), "{}", out.text);
        assert!(!out.text.contains("===== gambar.bin ====="), "{}", out.text);
        assert_eq!(out.summary, "ZIP: arsip.zip (3 entri, 2 teks diekstrak)");
        assert!(!out.truncated);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert!(out.images.is_empty());
    }

    #[test]
    fn archive_entries_and_text_budget_caps() {
        if python_command().is_none() {
            eprintln!("skipping archive caps test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("archive-caps");
        let zip = build_zip_owned(&[
            ("docs/readme.txt", b"Halo arsip\n".to_vec()),
            ("src/main.rs", b"fn main() {}\n".to_vec()),
            ("gambar.bin", vec![0u8, 1, 2, 3, 0, 4]),
        ]);
        let path = dir.write("arsip.zip", &zip);

        let o = ReadOptions {
            max_archive_entries: 2,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path, &o).unwrap();
        assert!(out.truncated);
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("memiliki 3 entri") && w.contains("max_archive_entries=2")),
            "{:?}",
            out.warnings
        );
        assert!(
            out.text
                .contains("Isi arsip (3 entri; menampilkan 2 pertama):"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("gambar.bin"), "{}", out.text);
        assert_eq!(
            out.summary,
            "ZIP: arsip.zip (3 entri, 2 teks diekstrak, terpotong)"
        );

        // Text budget: first entry cut at 20 chars, second marked budget-skipped.
        let big = format!("{}{}", "A".repeat(60), "B".repeat(40));
        let zip2 = build_zip_owned(&[
            ("panjang.txt", big.as_bytes().to_vec()),
            ("kedua.txt", b"teks kedua\n".to_vec()),
        ]);
        let path2 = dir.write("teks.zip", &zip2);
        let o2 = ReadOptions {
            max_archive_text_chars: 20,
            cache_dir: dir.cache(),
            ..ReadOptions::default()
        };
        let out = read_path(&path2, &o2).unwrap();
        assert!(out.truncated);
        assert!(
            out.warnings
                .iter()
                .any(|w| w.contains("dipotong ke batas 20")),
            "{:?}",
            out.warnings
        );
        assert!(out.text.contains("===== panjang.txt ====="), "{}", out.text);
        assert!(out.text.contains(&"A".repeat(20)), "{}", out.text);
        assert!(
            !out.text.contains(&"A".repeat(21)),
            "must cut at 20 chars: {}",
            out.text
        );
        assert!(
            out.text.contains("dipotong karena batas total teks arsip"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("batas teks arsip tercapai, dilewati"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("===== kedua.txt ====="), "{}", out.text);
        assert!(out.summary.contains("terpotong"), "{}", out.summary);
    }

    #[test]
    fn archive_tar_targz_gz_and_corrupt_variants() {
        if python_command().is_none() {
            eprintln!("skipping archive tar test: python3 tidak tersedia");
            return;
        }
        let dir = TempDir::new("archive-tar");
        let o = opts(&dir);

        // Plain tar built in Rust.
        let tar = build_tar(&[
            ("catatan.txt", b"Halo tar\nbaris dua\n"),
            ("data.bin", &[0u8, 1, 2, 3, 0, 4]),
        ]);
        let tar_path = dir.write("arsip.tar", &tar);
        let out = read_path(&tar_path, &o).unwrap_or_else(|e| panic!("tar: {e}"));
        assert_eq!(out.kind, "archive");
        assert!(
            out.text.starts_with("File: arsip.tar\nFormat: Arsip TAR\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo tar"), "{}", out.text);
        assert!(out.text.contains("data.bin"), "{}", out.text);
        assert!(out.text.contains("biner, dilewati"), "{}", out.text);
        assert_eq!(out.summary, "TAR: arsip.tar (2 entri, 1 teks diekstrak)");

        // .tar.gz (compound suffix, gzip-compressed tar).
        let tgz_bytes = gzip_bytes(&build_tar(&[("pesan.txt", b"Pesan dari tar gz\n")]));
        let tgz_path = dir.write("arsip.tar.gz", &tgz_bytes);
        let out = read_path(&tgz_path, &o).unwrap_or_else(|e| panic!("tar.gz: {e}"));
        assert!(
            out.text
                .starts_with("File: arsip.tar.gz\nFormat: Arsip TAR.GZ\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Pesan dari tar gz"), "{}", out.text);
        assert_eq!(
            out.summary,
            "TAR.GZ: arsip.tar.gz (1 entri, 1 teks diekstrak)"
        );

        // Single .gz stream.
        let gz_path = dir.write("catatan.txt.gz", &gzip_bytes(b"Halo gzip\nbaris dua\n"));
        let out = read_path(&gz_path, &o).unwrap_or_else(|e| panic!("gz: {e}"));
        assert!(
            out.text
                .starts_with("File: catatan.txt.gz\nFormat: Arsip GZ\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("- catatan.txt ("), "{}", out.text);
        assert!(out.text.contains("Halo gzip"), "{}", out.text);
        assert_eq!(
            out.summary,
            "GZ: catatan.txt.gz (1 entri, 1 teks diekstrak)"
        );

        // Corrupt archives produce actionable errors.
        let bad = dir.write("rusak.zip", b"ini bukan zip sama sekali");
        let err = read_path(&bad, &o).unwrap_err();
        assert!(
            err.contains("arsip ZIP") && err.contains("rusak.zip"),
            "{err}"
        );
        let bad_tar = dir.write("rusak.tar", b"ini bukan tar sama sekali");
        let err = read_path(&bad_tar, &o).unwrap_err();
        assert!(
            err.contains("arsip TAR") && err.contains("rusak.tar"),
            "{err}"
        );
    }

    #[test]
    fn archive_7z_lists_and_extracts_text() {
        let Some(sevenz) = find_in_path(&["7z", "7zz", "7za"]) else {
            eprintln!("skipping 7z test: binary 7z tidak tersedia");
            return;
        };
        let dir = TempDir::new("archive-7z");
        let o = opts(&dir);
        dir.write("catatan.txt", b"Halo dari arsip 7z\n");
        dir.write("data.bin", &[0u8, 1, 2, 3, 0, 4, 5, 6]);
        let created = Command::new(&sevenz)
            .args(["a", "-t7z", "-bd", "arsip.7z", "catatan.txt", "data.bin"])
            .current_dir(&dir.0)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !created {
            eprintln!("skipping 7z test: gagal membuat fixture 7z");
            return;
        }
        let out = read_path(&dir.join("arsip.7z"), &o).unwrap_or_else(|e| panic!("7z: {e}"));
        assert_eq!(out.kind, "archive");
        assert!(
            out.text.starts_with("File: arsip.7z\nFormat: Arsip 7Z\n"),
            "{}",
            out.text
        );
        assert!(out.text.contains("Halo dari arsip 7z"), "{}", out.text);
        assert!(out.text.contains("data.bin"), "{}", out.text);
        assert!(out.text.contains("biner, dilewati"), "{}", out.text);
        assert!(out.text.contains("===== catatan.txt ====="), "{}", out.text);
        assert_eq!(out.summary, "7Z: arsip.7z (2 entri, 1 teks diekstrak)");
        assert!(!out.truncated, "{:?}", out.warnings);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }
}
