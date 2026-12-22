//! Media preview core: format sniffing, safe local access, remote cache,
//! probing and `tampilkan` planning.
//!
//! The heavy decoders live in submodules (`image`, `audio`, `video`, `pdf`,
//! `office`, `text`). This module owns the shared types and policy so the
//! backend tool, the artifact windows, the chat renderer and the tests all
//! agree on what a media source is.

pub mod audio;
pub mod document;
pub mod image;
pub mod office;
pub mod pdf;
pub mod text;
pub mod video;

use crate::config::{AppPaths, Config};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

// ─────────────────────────────── limits ─────────────────────────────────────

/// Maximum image bytes read/decoded (local or remote).
pub const IMAGE_MAX_BYTES: u64 = 96 * 1024 * 1024;
pub const AUDIO_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const VIDEO_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const PDF_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const OFFICE_MAX_BYTES: u64 = 160 * 1024 * 1024;
pub const TEXT_MAX_BYTES: u64 = 8 * 1024 * 1024;
pub const UNKNOWN_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Longest side decoded for images (4K wallpapers fit; bigger images are
/// downscaled with Lanczos3 to keep textures and memory bounded).
pub const MAX_IMAGE_DIM: u32 = 4096;
/// Maximum total bytes kept in `~/.local/share/xyrion/media-cache`.
pub const CACHE_MAX_BYTES: u64 = 768 * 1024 * 1024;

// ─────────────────────────────── types ──────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Pdf,
    Office,
    Text,
    Csv,
    Json,
    Markdown,
    #[default]
    Unknown,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Audio => "audio",
            MediaKind::Video => "video",
            MediaKind::Pdf => "pdf",
            MediaKind::Office => "document",
            MediaKind::Text => "text",
            MediaKind::Csv => "csv",
            MediaKind::Json => "json",
            MediaKind::Markdown => "markdown",
            MediaKind::Unknown => "file",
        }
    }

    pub fn is_image(self) -> bool {
        matches!(self, MediaKind::Image)
    }

    pub fn max_bytes(self) -> u64 {
        match self {
            MediaKind::Image => IMAGE_MAX_BYTES,
            MediaKind::Audio => AUDIO_MAX_BYTES,
            MediaKind::Video => VIDEO_MAX_BYTES,
            MediaKind::Pdf => PDF_MAX_BYTES,
            MediaKind::Office => OFFICE_MAX_BYTES,
            MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
                TEXT_MAX_BYTES
            }
            MediaKind::Unknown => UNKNOWN_MAX_BYTES,
        }
    }
}

/// One decoded RGBA frame shared by images, PDF pages and video frames.
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    /// Straight (un-premultiplied) RGBA, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// Frame delay in milliseconds (0 for static images / video).
    pub delay_ms: u32,
}

/// A single previewable item inside an artifact / gallery.
#[derive(Clone, Debug)]
pub struct MediaItem {
    /// Absolute local path (resolved at artifact creation) or `http(s)` URL.
    pub source: String,
    pub kind: MediaKind,
    pub caption: Option<String>,
}

impl MediaItem {
    pub fn file_name(&self) -> String {
        if is_remote(&self.source) {
            url_file_name(&self.source)
        } else {
            Path::new(&self.source)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| self.source.clone())
        }
    }

    pub fn display_title(&self) -> String {
        self.caption
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| self.file_name())
    }
}

/// Ordered list of media shown in one artifact window (single item or gallery).
#[derive(Clone, Debug, Default)]
pub struct MediaSpec {
    pub items: Vec<MediaItem>,
}

impl MediaSpec {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn first_title(&self) -> Option<String> {
        self.items.first().map(|i| i.display_title())
    }
}

/// Access policy passed from the backend/UI to the media loaders.
#[derive(Clone, Debug)]
pub struct MediaCtx {
    pub paths: AppPaths,
    pub workspace_root: String,
    pub sensitive_paths: Vec<String>,
}

impl MediaCtx {
    pub fn from_config(paths: &AppPaths, cfg: &Config) -> Self {
        Self {
            paths: paths.clone(),
            workspace_root: cfg.workspace.root.clone(),
            sensitive_paths: cfg.workspace.sensitive_paths.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MediaError {
    pub message: String,
}

impl MediaError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for MediaError {}

impl From<String> for MediaError {
    fn from(value: String) -> Self {
        MediaError::new(value)
    }
}
impl From<&str> for MediaError {
    fn from(value: &str) -> Self {
        MediaError::new(value)
    }
}
impl From<std::io::Error> for MediaError {
    fn from(value: std::io::Error) -> Self {
        MediaError::new(value.to_string())
    }
}

/// Result of the `tampilkan` planner: either a Markdown artifact or a media
/// artifact (single item or gallery).
#[derive(Clone, Debug)]
pub enum TampilkanPlan {
    Markdown(String),
    Media(MediaSpec),
}

/// Probe / metadata shown in the viewer info bar.
#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub kind: MediaKind,
    pub path_or_url: String,
    pub actual_format: String,
    pub mime: String,
    pub size_bytes: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_s: Option<f64>,
    pub pages: Option<u32>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub extension: Option<String>,
    /// e.g. `Some("Extension .jpg, but the file is WebP")`.
    pub format_mismatch: Option<String>,
    pub details: Vec<(String, String)>,
}

// ─────────────────────────────── paths & policy ─────────────────────────────

pub fn expand_tilde(input: &str) -> PathBuf {
    let trimmed = input.trim();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    if trimmed == "~" {
        PathBuf::from(home)
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

/// Clean a raw source string: whitespace, surrounding quotes/backticks,
/// markdown `<>` wrappers, `file://` prefix.
pub fn clean_source(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    loop {
        let before = s.clone();
        s = s.trim().to_string();
        for (open, close) in [('"', '"'), ('\'', '\''), ('`', '`'), ('<', '>')] {
            if s.len() >= 2 && s.starts_with(open) && s.ends_with(close) {
                s = s[open.len_utf8()..s.len() - close.len_utf8()]
                    .trim()
                    .to_string();
            }
        }
        if let Some(rest) = s.strip_prefix("file://") {
            s = rest.trim().to_string();
        }
        if s == before {
            break;
        }
    }
    s
}

pub fn is_remote(source: &str) -> bool {
    let s = clean_source(source).to_ascii_lowercase();
    s.starts_with("http://") || s.starts_with("https://")
}

/// True when a line in `content` plausibly names a media path or URL.
pub fn looks_like_source(raw: &str) -> bool {
    let s = clean_source(raw);
    if s.is_empty() || s.contains('\n') {
        return false;
    }
    if is_remote(&s) {
        return true;
    }
    if s.starts_with('/') || s.starts_with("~/") || s.starts_with("./") || s.starts_with("../") {
        return true;
    }
    // A bare relative filename with a media/office/text extension and no spaces
    // (e.g. `Pictures/1.jpg`).
    if !s.contains(char::is_whitespace) {
        if let Some(ext) = path_extension(&s) {
            return kind_from_extension(&ext) != MediaKind::Unknown || is_office_ext(&ext);
        }
    }
    false
}

pub fn path_extension(path: &str) -> Option<String> {
    let clean = clean_source(path);
    let without_query = clean.split(['?', '#']).next().unwrap_or(&clean);
    let name = without_query.rsplit('/').next().unwrap_or(without_query);
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.trim().to_ascii_lowercase();
    if ext.is_empty() || ext.len() > 8 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext)
}

fn url_file_name(url: &str) -> String {
    let clean = clean_source(url);
    let without_query = clean.split(['?', '#']).next().unwrap_or(&clean);
    let name = without_query.rsplit('/').next().unwrap_or(without_query);
    if name.is_empty() {
        "remote-media".to_string()
    } else {
        name.to_string()
    }
}

fn is_office_ext(ext: &str) -> bool {
    matches!(
        ext,
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "doc" | "xls" | "ppt" | "rtf"
    )
}

/// Resolve a local source to a canonical file path, enforcing the sensitive
/// path guard. Relative paths resolve against `workspace_root`.
pub fn resolve_local_path(raw: &str, mctx: &MediaCtx) -> Result<PathBuf, MediaError> {
    let clean = clean_source(raw);
    if clean.is_empty() {
        return Err(MediaError::new("empty path"));
    }
    if is_remote(&clean) {
        return Err(MediaError::new(
            "remote URL cannot be resolved as a local file",
        ));
    }
    let raw_path = if clean.starts_with("~/") || clean == "~" {
        expand_tilde(&clean)
    } else if Path::new(&clean).is_absolute() {
        PathBuf::from(&clean)
    } else {
        expand_tilde(&mctx.workspace_root).join(&clean)
    };

    // Lexical check first (so a missing file in a sensitive directory still
    // produces the security error, not "not found").
    let abs = if raw_path.is_absolute() {
        raw_path.clone()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(&raw_path)
    };
    let lexical = normalize_lexical(&abs);
    if let Some(base) = matching_sensitive_base(&lexical, mctx) {
        return Err(MediaError::new(format!(
            "Preview blocked: '{}' is under the sensitive path '{}' (open it yourself in an external app if needed).",
            clean,
            base.display()
        )));
    }

    if !raw_path.exists() {
        return Err(MediaError::new(format!("File not found: {clean}")));
    }
    let canonical = fs::canonicalize(&raw_path)
        .map_err(|e| MediaError::new(format!("Cannot access '{clean}': {e}")))?;
    if let Some(base) = matching_sensitive_base(&canonical, mctx) {
        return Err(MediaError::new(format!(
            "Preview blocked: '{}' resolves under the sensitive path '{}'.",
            clean,
            base.display()
        )));
    }
    if canonical.is_dir() {
        return Err(MediaError::new(format!(
            "'{clean}' is a directory; media preview needs a file."
        )));
    }
    if !canonical.is_file() {
        return Err(MediaError::new(format!("Not a regular file: {clean}")));
    }
    Ok(canonical)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        use std::path::Component;
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn matching_sensitive_base(path: &Path, mctx: &MediaCtx) -> Option<PathBuf> {
    let mut bases: Vec<PathBuf> = mctx
        .sensitive_paths
        .iter()
        .map(|p| normalize_lexical(&expand_tilde(p)))
        .collect();
    bases.push(normalize_lexical(&mctx.paths.config_dir));
    // Also block the data directory's database/logs (not models/media-cache/tools).
    let data = normalize_lexical(&mctx.paths.data_dir);
    for rel in ["xyrion.db", "logs", "backups", "skills-history"] {
        bases.push(data.join(rel));
    }
    for base in bases {
        if base.as_os_str().is_empty() {
            continue;
        }
        if path == base || path.starts_with(&base) {
            return Some(base);
        }
        // A sensitive directory can itself be a symlink; compare the canonical
        // form too so `~/link-to-ssh/id_rsa` cannot slip through.
        if let Ok(canonical_base) = fs::canonicalize(&base) {
            if path == canonical_base || path.starts_with(&canonical_base) {
                return Some(base);
            }
        }
    }
    None
}

// ─────────────────────────────── kind detection ─────────────────────────────

pub fn kind_from_extension(ext: &str) -> MediaKind {
    match ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" | "jfif" | "png" | "apng" | "webp" | "gif" | "bmp" | "tif" | "tiff"
        | "ico" | "svg" | "avif" | "heic" | "heif" => MediaKind::Image,
        "mp3" | "wav" | "ogg" | "oga" | "opus" | "flac" | "m4a" | "aac" | "wma" | "aiff"
        | "aif" | "amr" => MediaKind::Audio,
        "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "wmv" | "flv" | "mpg" | "mpeg" | "3gp"
        | "ogv" => MediaKind::Video,
        "pdf" => MediaKind::Pdf,
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "doc" | "xls" | "ppt" | "rtf" => {
            MediaKind::Office
        }
        "csv" | "tsv" => MediaKind::Csv,
        "json" | "jsonc" | "json5" => MediaKind::Json,
        "md" | "markdown" | "mdown" | "mkd" => MediaKind::Markdown,
        "txt" | "log" | "text" | "rs" | "py" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx"
        | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "cs" | "go" | "java" | "kt" | "rb" | "php"
        | "swift" | "lua" | "pl" | "r" | "yaml" | "yml" | "toml" | "xml" | "html" | "htm"
        | "css" | "scss" | "sass" | "less" | "sql" | "sh" | "bash" | "zsh" | "fish" | "diff"
        | "patch" | "ini" | "cfg" | "conf" | "graphql" | "gql" | "dart" | "scala" | "hs" | "ex"
        | "exs" | "clj" | "vim" | "bat" | "cmd" | "ps1" | "zig" | "nim" | "makefile"
        | "dockerfile" | "tex" | "srt" | "vtt" => MediaKind::Text,
        _ => MediaKind::Unknown,
    }
}

/// Extension → supported media/office/text extension list (used by prompt/tool
/// errors and formatting).
pub fn supported_extensions() -> &'static [&'static str] {
    &[
        "jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "ico", "svg", "avif", "heic", "mp3",
        "wav", "ogg", "opus", "flac", "m4a", "aac", "mp4", "webm", "mkv", "mov", "avi", "pdf",
        "docx", "xlsx", "pptx", "odt", "ods", "odp", "txt", "md", "csv", "tsv", "json", "log",
        "xml", "yaml", "yml", "toml", "rs", "py", "js", "ts", "html", "css", "sh", "sql",
    ]
}

fn expected_format_for_ext(ext: &str) -> Option<&'static str> {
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
        "pdf" => "PDF",
        "mp3" => "MP3",
        "wav" => "WAV",
        "ogg" | "oga" | "opus" => "OGG",
        "flac" => "FLAC",
        "m4a" | "aac" => "M4A",
        "mp4" | "m4v" => "MP4",
        "webm" => "WebM",
        "mkv" => "MKV",
        "mov" => "MOV",
        "avi" => "AVI",
        "docx" => "DOCX",
        "xlsx" => "XLSX",
        "pptx" => "PPTX",
        "odt" => "ODT",
        "ods" => "ODS",
        "odp" => "ODP",
        "csv" | "tsv" => "CSV",
        "json" | "jsonc" | "json5" => "JSON",
        "md" | "markdown" => "Markdown",
        "txt" | "log" => "Text",
        _ => return None,
    })
}

fn mismatch_note(ext: Option<&str>, actual: &str) -> Option<String> {
    let ext = ext?;
    let expected = expected_format_for_ext(ext)?;
    if actual.is_empty() {
        return None;
    }
    let equal = actual.eq_ignore_ascii_case(expected)
        || (expected == "OGG" && actual.eq_ignore_ascii_case("OPUS"))
        || (expected == "M4A" && actual.eq_ignore_ascii_case("MP4"));
    if equal {
        None
    } else {
        Some(format!("Extension .{ext}, but the content is {actual}"))
    }
}

/// Magic-byte format sniff. Returns `(kind, format, mime)`; `kind` may be
/// `Unknown` for ZIP/OLE containers whose real type depends on the extension.
pub fn sniff_magic(bytes: &[u8]) -> (MediaKind, &'static str, &'static str) {
    let b = bytes;
    if b.len() >= 8 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
        return (MediaKind::Image, "PNG", "image/png");
    }
    if b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return (MediaKind::Image, "JPEG", "image/jpeg");
    }
    if b.len() >= 6 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
        return (MediaKind::Image, "GIF", "image/gif");
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return (MediaKind::Image, "WebP", "image/webp");
    }
    if b.len() >= 2 && &b[..2] == b"BM" {
        return (MediaKind::Image, "BMP", "image/bmp");
    }
    if b.len() >= 4 && ((&b[..4] == b"II*\0") || (&b[..4] == b"MM\0*")) {
        return (MediaKind::Image, "TIFF", "image/tiff");
    }
    if b.len() >= 4 && &b[..4] == b"\x00\x00\x01\x00" {
        return (MediaKind::Image, "ICO", "image/x-icon");
    }
    if b.len() >= 12 && &b[4..8] == b"ftyp" {
        let brand = &b[8..12];
        if brand == b"avif" || brand == b"avis" {
            return (MediaKind::Image, "AVIF", "image/avif");
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" || brand == b"msf1" {
            return (MediaKind::Image, "HEIC", "image/heic");
        }
        if brand == b"M4A " || brand == b"M4B " {
            return (MediaKind::Audio, "M4A", "audio/mp4");
        }
        return (MediaKind::Video, "MP4", "video/mp4");
    }
    if b.len() >= 4 && &b[..4] == b"%PDF" {
        return (MediaKind::Pdf, "PDF", "application/pdf");
    }
    if b.len() >= 4 && &b[..4] == b"fLaC" {
        return (MediaKind::Audio, "FLAC", "audio/flac");
    }
    if b.len() >= 4 && &b[..4] == b"OggS" {
        return (MediaKind::Audio, "OGG", "audio/ogg");
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WAVE" {
        return (MediaKind::Audio, "WAV", "audio/wav");
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"AVI " {
        return (MediaKind::Video, "AVI", "video/x-msvideo");
    }
    if b.len() >= 4 && &b[..4] == b"\x1a\x45\xdf\xa3" {
        // EBML: WebM vs Matroska; sniff the DocType string in the first bytes.
        let webm = b.windows(8).any(|w| w == b"webm");
        let mkv = b.windows(8).any(|w| w == b"matroska");
        if webm {
            return (MediaKind::Video, "WebM", "video/webm");
        }
        if mkv {
            return (MediaKind::Video, "MKV", "video/x-matroska");
        }
        return (MediaKind::Video, "Matroska", "video/x-matroska");
    }
    if b.len() >= 3 && &b[..3] == b"ID3" {
        return (MediaKind::Audio, "MP3", "audio/mpeg");
    }
    if b.len() >= 2 && b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        // MPEG audio frame sync; MP3 vs AAC is hard to distinguish here.
        return (MediaKind::Audio, "MP3", "audio/mpeg");
    }
    if b.len() >= 4 && &b[..4] == b"PK\x03\x04" {
        return (MediaKind::Unknown, "ZIP", "application/zip");
    }
    if b.len() >= 8 && &b[..8] == b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1" {
        return (MediaKind::Unknown, "OLE", "application/x-ole-storage");
    }
    if b.len() >= 4 && &b[..4] == b"wOFF" {
        return (MediaKind::Unknown, "WOFF", "font/woff");
    }
    (MediaKind::Unknown, "", "")
}

fn text_looks_like_svg(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    let trimmed = head.trim_start();
    trimmed.starts_with("<svg")
        || (trimmed.starts_with("<?xml") && head.contains("<svg"))
        || head.contains("<svg")
}

fn text_looks_like_markdown(ext: &str) -> bool {
    matches!(ext, "md" | "markdown" | "mdown" | "mkd")
}

/// Classify a local file. `bytes` is the file head (first 64 KiB is enough).
pub fn sniff_local_with_head(path: &Path, bytes: &[u8]) -> MediaKind {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let (magic_kind, magic_format, _) = sniff_magic(bytes);

    // ZIP / OLE containers: use the extension to identify Office formats.
    if magic_format == "ZIP" || magic_format == "OLE" {
        if is_office_ext(&ext) {
            return MediaKind::Office;
        }
        // A ZIP that is not an Office extension: fall through to extension
        // (maybe `.zip` → Unknown) or treat as binary Unknown.
        return MediaKind::Unknown;
    }
    if magic_kind != MediaKind::Unknown {
        return magic_kind;
    }

    // Text-based formats.
    let is_textish = !bytes.contains(&0u8) && std::str::from_utf8(bytes).is_ok();
    if ext == "svg" || (is_textish && text_looks_like_svg(bytes)) {
        return MediaKind::Image;
    }
    if is_textish && text_looks_like_markdown(&ext) {
        return MediaKind::Markdown;
    }
    let ext_kind = kind_from_extension(&ext);
    if is_textish {
        if ext_kind != MediaKind::Unknown {
            return ext_kind;
        }
        // Unknown extension but valid UTF-8 text with no NUL → show as text.
        return MediaKind::Text;
    }
    if ext_kind != MediaKind::Unknown {
        return ext_kind;
    }
    MediaKind::Unknown
}

pub fn sniff_local(path: &Path) -> MediaKind {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    // Fast path for text-like extensions: read only 8 KiB, but classify by
    // extension even if reading fails.
    let head = fs::read(path).ok();
    match head {
        Some(bytes) => {
            let slice = &bytes[..bytes.len().min(64 * 1024)];
            let kind = sniff_local_with_head(path, slice);
            if kind == MediaKind::Unknown && is_office_ext(&ext) {
                MediaKind::Office
            } else {
                kind
            }
        }
        None => kind_from_extension(&ext),
    }
}

/// Classify a source (local path or URL), using magic bytes for local files.
pub fn detect_kind(raw: &str, mctx: &MediaCtx) -> MediaKind {
    let clean = clean_source(raw);
    if is_remote(&clean) {
        return path_extension(&clean)
            .map(|e| kind_from_extension(&e))
            .unwrap_or(MediaKind::Unknown);
    }
    match resolve_local_path(&clean, mctx) {
        Ok(path) => sniff_local(&path),
        Err(_) => path_extension(&clean)
            .map(|e| kind_from_extension(&e))
            .unwrap_or(MediaKind::Unknown),
    }
}

// ─────────────────────────────── remote cache ───────────────────────────────

fn cache_dir(mctx: &MediaCtx) -> PathBuf {
    mctx.paths.data_dir.join("media-cache")
}

fn cache_key(url: &str, kind: MediaKind) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    let ext = path_extension(url)
        .filter(|e| e.len() <= 8)
        .unwrap_or_else(|| match kind {
            MediaKind::Image => "img".into(),
            MediaKind::Audio => "audio".into(),
            MediaKind::Video => "video".into(),
            MediaKind::Pdf => "pdf".into(),
            MediaKind::Office => "doc".into(),
            _ => "bin".into(),
        });
    format!("{}-{}.{}", &digest[..16], kind.label(), ext)
}

fn evict_cache(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for ent in rd.flatten() {
        let path = ent.path();
        let Ok(meta) = ent.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total += meta.len();
        entries.push((modified, meta.len(), path));
    }
    if total <= CACHE_MAX_BYTES {
        return;
    }
    entries.sort_by_key(|(m, _, _)| *m);
    for (_, size, path) in entries {
        if total <= CACHE_MAX_BYTES {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

/// Local path for a remote URL, downloading (with a size cap + cache) when
/// needed. Blocking: call from a worker/background thread, never the UI thread.
pub fn fetch_remote(url: &str, kind: MediaKind, mctx: &MediaCtx) -> Result<PathBuf, MediaError> {
    let clean = clean_source(url);
    let lower = clean.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(MediaError::new(format!(
            "Unsupported URL scheme for media preview: {clean} (only http/https)"
        )));
    }
    let dir = cache_dir(mctx);
    fs::create_dir_all(&dir)
        .map_err(|e| MediaError::new(format!("Cannot create cache dir: {e}")))?;
    let target = dir.join(cache_key(&clean, kind));
    if let Ok(meta) = fs::metadata(&target) {
        if meta.is_file() && meta.len() > 0 {
            return Ok(target);
        }
    }
    let max_bytes = kind.max_bytes();
    let total_timeout = if kind == MediaKind::Video {
        Duration::from_secs(900)
    } else {
        Duration::from_secs(120)
    };
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(total_timeout)
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) Xyrion Media Preview")
        .build()
        .map_err(|e| MediaError::new(format!("HTTP client error: {e}")))?;
    let mut resp = client
        .get(&clean)
        .send()
        .map_err(|e| MediaError::new(format!("Download failed: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(MediaError::new(format!(
            "Download failed: HTTP {} for {clean}",
            status.as_u16()
        )));
    }
    if let Some(len) = resp.content_length() {
        if len > max_bytes {
            return Err(MediaError::new(format!(
                "Remote file is too large ({} MB > {} MB limit for {}).",
                len / 1_048_576,
                max_bytes / 1_048_576,
                kind.label()
            )));
        }
    }
    let tmp = dir.join(format!(
        ".{}.part-{}",
        cache_key(&clean, kind),
        std::process::id()
    ));
    let mut file = fs::File::create(&tmp)
        .map_err(|e| MediaError::new(format!("Cannot write cache file: {e}")))?;
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = resp
            .read(&mut buf)
            .map_err(|e| MediaError::new(format!("Download interrupted: {e}")))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max_bytes {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(MediaError::new(format!(
                "Remote file is too large ({} MB limit for {}).",
                max_bytes / 1_048_576,
                kind.label()
            )));
        }
        file.write_all(&buf[..n])
            .map_err(|e| MediaError::new(format!("Cannot write cache file: {e}")))?;
    }
    drop(file);
    if total == 0 {
        let _ = fs::remove_file(&tmp);
        return Err(MediaError::new(format!("Remote file is empty: {clean}")));
    }
    fs::rename(&tmp, &target).map_err(|e| MediaError::new(format!("Cache rename failed: {e}")))?;
    evict_cache(&dir);
    Ok(target)
}

/// Resolve a source to a local file, downloading remote URLs into the cache.
pub fn ensure_local(raw: &str, kind: MediaKind, mctx: &MediaCtx) -> Result<PathBuf, MediaError> {
    let clean = clean_source(raw);
    if is_remote(&clean) {
        fetch_remote(&clean, kind, mctx)
    } else {
        resolve_local_path(&clean, mctx)
    }
}

// ─────────────────────────────── probing ────────────────────────────────────

pub fn probe_local(path: &Path, kind: MediaKind) -> Result<MediaInfo, MediaError> {
    let size = fs::metadata(path).ok().map(|m| m.len());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let mut info = MediaInfo {
        kind,
        path_or_url: path.to_string_lossy().to_string(),
        size_bytes: size,
        extension: ext.clone(),
        ..Default::default()
    };
    let head = read_head(path, 64 * 1024).unwrap_or_default();
    let (_, magic_fmt, _) = sniff_magic(&head);
    match kind {
        MediaKind::Image => {
            let p = image::probe_file(path)?;
            info.actual_format = p.format.clone();
            info.mime = p.mime.clone();
            info.width = p.width;
            info.height = p.height;
            if p.animated {
                info.details.push((
                    "Animation".into(),
                    format!("{} frames", p.frames.unwrap_or(0)),
                ));
            }
        }
        MediaKind::Audio => {
            let p = audio::probe_file(path)?;
            info.actual_format = p.format.clone();
            info.mime = p.mime.clone();
            info.duration_s = p.duration_s;
            info.title = p.title.clone();
            info.artist = p.artist.clone();
            if let (Some(rate), Some(ch)) = (p.sample_rate, p.channels) {
                info.details
                    .push(("Audio".into(), format!("{} Hz · {} ch", rate, ch)));
            }
        }
        MediaKind::Video => {
            let p = video::probe_file(path)?;
            info.actual_format = p.format.clone();
            info.mime = p.mime.clone();
            info.duration_s = p.duration_s;
            info.width = p.width;
            info.height = p.height;
            info.title = p.title.clone();
            if p.has_audio {
                info.details.push(("Audio".into(), "yes".into()));
            }
        }
        MediaKind::Pdf => {
            let p = pdf::probe_file(path)?;
            info.actual_format = p.format.clone();
            info.mime = "application/pdf".into();
            info.pages = Some(p.pages);
            info.title = p.title.clone();
            if p.encrypted {
                info.details.push(("Encrypted".into(), "yes".into()));
            }
        }
        MediaKind::Office => {
            let p = office::probe_file(path)?;
            info.actual_format = p.format.clone();
            info.mime = p.mime.clone();
            if !office::libreoffice_available() {
                info.details.push((
                    "Renderer".into(),
                    "LibreOffice not found — basic text extraction".into(),
                ));
            } else {
                info.details
                    .push(("Renderer".into(), "LibreOffice → PDF".into()));
            }
        }
        MediaKind::Markdown => {
            info.actual_format = "Markdown".into();
            info.mime = "text/markdown".into();
        }
        MediaKind::Csv => {
            info.actual_format = "CSV".into();
            info.mime = "text/csv".into();
        }
        MediaKind::Json => {
            info.actual_format = "JSON".into();
            info.mime = "application/json".into();
        }
        MediaKind::Text => {
            info.actual_format = if magic_fmt.is_empty() {
                "Text".into()
            } else {
                magic_fmt.to_string()
            };
            info.mime = "text/plain".into();
        }
        MediaKind::Unknown => {
            let real = sniff_local_with_head(path, &head);
            if real == MediaKind::Unknown {
                return Err(MediaError::new(format!(
                    "Unsupported media type: '{}'. Open it in an external application instead.",
                    path.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string_lossy().to_string())
                )));
            }
            info.kind = real;
            info.actual_format = if magic_fmt.is_empty() {
                format!("{:?}", real)
            } else {
                magic_fmt.to_string()
            };
            info.mime = String::new();
        }
    }
    if info.actual_format.is_empty() && !magic_fmt.is_empty() {
        info.actual_format = magic_fmt.to_string();
    }
    info.format_mismatch = mismatch_note(ext.as_deref(), &info.actual_format);
    Ok(info)
}

fn read_head(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; limit];
    let mut total = 0usize;
    loop {
        let n = f.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
        if total >= limit {
            break;
        }
    }
    buf.truncate(total);
    Ok(buf)
}

/// Ensure the source is local, detect its real kind (if unknown/unsupported)
/// and probe it. Downloads remote URLs into the cache. Blocking: background only.
pub fn probe_media_item(
    item: &MediaItem,
    mctx: &MediaCtx,
) -> Result<(MediaInfo, PathBuf), MediaError> {
    let mut kind = item.kind;
    let path = ensure_local(&item.source, kind, mctx)?;
    if kind == MediaKind::Unknown || kind == MediaKind::Text {
        let real = sniff_local(&path);
        if real != MediaKind::Unknown {
            kind = real;
        }
    }
    if kind == MediaKind::Unknown {
        return Err(MediaError::new(format!(
            "Unsupported media type: '{}'. Open it in an external application instead.",
            item.file_name()
        )));
    }
    let mut info = probe_local(&path, kind)?;
    if is_remote(&item.source) {
        info.path_or_url = item.source.clone();
    }
    Ok((info, path))
}

// ─────────────────────────────── spec building & tampilkan planning ─────────

/// Resolve, validate and classify sources into a `MediaSpec`.
pub fn build_spec(
    sources: &[String],
    forced_kind: Option<MediaKind>,
    mctx: &MediaCtx,
) -> Result<MediaSpec, MediaError> {
    if sources.is_empty() {
        return Err(MediaError::new("No media source given."));
    }
    let mut items = Vec::new();
    for raw in sources {
        let clean = clean_source(raw);
        if clean.is_empty() {
            continue;
        }
        let (source, kind) = if is_remote(&clean) {
            let kind = forced_kind.unwrap_or_else(|| {
                path_extension(&clean)
                    .map(|e| kind_from_extension(&e))
                    .unwrap_or(MediaKind::Unknown)
            });
            (clean.clone(), kind)
        } else {
            let path = resolve_local_path(&clean, mctx)?;
            let kind = forced_kind.unwrap_or_else(|| sniff_local(&path));
            (path.to_string_lossy().to_string(), kind)
        };
        let caption = Path::new(&source)
            .file_name()
            .map(|s| s.to_string_lossy().to_string());
        items.push(MediaItem {
            source,
            kind,
            caption,
        });
    }
    if items.is_empty() {
        return Err(MediaError::new("No valid media source given."));
    }
    Ok(MediaSpec { items })
}

/// Extract clean source lines from multi-line `content`.
fn source_lines(content: &str) -> Vec<String> {
    content
        .lines()
        .map(|line| {
            let t = line.trim();
            let t = t
                .strip_prefix("- ")
                .or_else(|| t.strip_prefix("* "))
                .unwrap_or(t);
            let t = t.trim();
            clean_source(t)
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn all_lines_are_sources(lines: &[String]) -> bool {
    !lines.is_empty() && lines.iter().all(|l| looks_like_source(l) || is_remote(l))
}

fn looks_like_missing_media_path(line: &str) -> bool {
    let clean = clean_source(line);
    if clean.is_empty() || clean.contains('\n') {
        return false;
    }
    if is_remote(&clean) {
        return true;
    }
    if clean.starts_with('/')
        || clean.starts_with("~/")
        || clean.starts_with("./")
        || clean.starts_with("../")
    {
        return true;
    }
    if !clean.contains(char::is_whitespace) {
        if let Some(ext) = path_extension(&clean) {
            return kind_from_extension(&ext) != MediaKind::Unknown || is_office_ext(&ext);
        }
    }
    false
}

/// Plan a `tampilkan` call: Markdown body or a media artifact (single/gallery).
pub fn plan_tampilkan(
    content: &str,
    format: &str,
    extra_paths: &[String],
    mctx: &MediaCtx,
) -> Result<TampilkanPlan, String> {
    let fmt = format.trim().to_ascii_lowercase();
    let fmt = if fmt.is_empty() { "auto" } else { fmt.as_str() };
    let content_trim = content.trim();

    // Literal Markdown / Mermaid keep the classic artifact behaviour.
    if fmt == "mermaid" {
        let body = if content_trim.starts_with("```") {
            content_trim.to_string()
        } else {
            format!("```mermaid\n{content_trim}\n```")
        };
        return Ok(TampilkanPlan::Markdown(body));
    }
    if fmt == "markdown" || fmt == "md" {
        return Ok(TampilkanPlan::Markdown(content_trim.to_string()));
    }

    let extra: Vec<String> = extra_paths
        .iter()
        .map(|p| clean_source(p))
        .filter(|p| !p.is_empty())
        .collect();

    let forced = match fmt {
        "image" | "img" | "photo" | "gambar" => Some(MediaKind::Image),
        "audio" | "music" | "suara" => Some(MediaKind::Audio),
        "video" | "film" => Some(MediaKind::Video),
        "pdf" => Some(MediaKind::Pdf),
        "office" | "document" | "doc" | "dokumen" => Some(MediaKind::Office),
        "csv" => Some(MediaKind::Csv),
        "json" => Some(MediaKind::Json),
        "text" | "txt" => None,
        "gallery" | "galeri" | "playlist" | "slideshow" => None,
        _ => None,
    };

    let explicit_media = matches!(
        fmt,
        "image"
            | "img"
            | "photo"
            | "gambar"
            | "audio"
            | "music"
            | "suara"
            | "video"
            | "film"
            | "pdf"
            | "office"
            | "document"
            | "doc"
            | "dokumen"
            | "gallery"
            | "galeri"
            | "playlist"
            | "slideshow"
            | "csv"
            | "json"
    );

    // `text`: file path → text viewer; raw text → classic artifact.
    if fmt == "text" || fmt == "txt" {
        let mut sources = extra.clone();
        if !content_trim.is_empty() {
            let lines = source_lines(content_trim);
            let content_looks_like_sources = lines.iter().all(|l| {
                is_remote(l)
                    || resolve_local_path(l, mctx).is_ok()
                    || looks_like_missing_media_path(l)
            });
            if !extra.is_empty() {
                // `paths` supplies the files; `content` is usually a caption.
                // Only treat content lines as extra paths when they look like
                // paths/URLs (e.g. a gallery description is ignored).
                if !lines.is_empty() && content_looks_like_sources {
                    sources.extend(lines);
                }
            } else if lines.len() == 1
                && (is_remote(&lines[0]) || resolve_local_path(&lines[0], mctx).is_ok())
            {
                sources.extend(lines);
            } else if lines.len() > 1 && all_lines_are_sources(&lines) {
                sources.extend(lines);
            } else {
                return Ok(TampilkanPlan::Markdown(content_trim.to_string()));
            }
        }
        if sources.is_empty() {
            return Ok(TampilkanPlan::Markdown(content_trim.to_string()));
        }
        let spec = build_spec(&sources, Some(MediaKind::Text), mctx).map_err(|e| e.message)?;
        return Ok(TampilkanPlan::Media(spec));
    }

    // Explicit media formats + gallery.
    if explicit_media || fmt == "auto" {
        let mut sources = extra.clone();
        let mut content_sources: Vec<String> = Vec::new();
        if !content_trim.is_empty() {
            let lines = source_lines(content_trim);
            let single_source = lines.len() == 1
                && (is_remote(&lines[0]) || resolve_local_path(&lines[0], mctx).is_ok());
            let multi_sources = lines.len() > 1 && all_lines_are_sources(&lines);
            if single_source {
                // A single path/URL is a source even if `extra` is present.
                content_sources = lines;
            } else if multi_sources {
                content_sources = lines;
            } else if !extra.is_empty() {
                // `content` is just a description next to `paths`; ignore.
            } else if explicit_media
                || (lines.len() == 1 && looks_like_missing_media_path(&lines[0]))
            {
                // Explicit media format, or `auto` with something that looks
                // like a media path/URL: surface the real reason (sensitive
                // path blocked vs. file not found) instead of silently
                // rendering the path as Markdown text.
                if lines.len() == 1
                    && !is_remote(&lines[0])
                    && looks_like_missing_media_path(&lines[0])
                {
                    if let Err(e) = resolve_local_path(&lines[0], mctx) {
                        return Err(format!("Media preview failed: {}", e.message));
                    }
                }
                return Err(
                    "Media preview needs a path or URL in 'content' (or a 'paths' array).".into(),
                );
            }
        }
        sources.extend(content_sources);
        // For explicit gallery, content lines can be arbitrary relative file
        // names that exist; resolve them leniently.
        if sources.is_empty() && matches!(fmt, "gallery" | "galeri" | "playlist" | "slideshow") {
            return Err("Gallery needs at least one path or URL (in 'paths' or 'content').".into());
        }
        if !sources.is_empty() {
            let kind = match fmt {
                "image" | "img" | "photo" | "gambar" => Some(MediaKind::Image),
                "audio" | "music" | "suara" => Some(MediaKind::Audio),
                "video" | "film" => Some(MediaKind::Video),
                "pdf" => Some(MediaKind::Pdf),
                "office" | "document" | "doc" | "dokumen" => Some(MediaKind::Office),
                "csv" => Some(MediaKind::Csv),
                "json" => Some(MediaKind::Json),
                _ => forced,
            };
            let spec = build_spec(&sources, kind, mctx).map_err(|e| e.message)?;
            return Ok(TampilkanPlan::Media(spec));
        }
        if explicit_media {
            return Err(
                "Media preview needs a path or URL in 'content' (or a 'paths' array).".into(),
            );
        }
        // `auto` without sources → classic Markdown.
        return Ok(TampilkanPlan::Markdown(content_trim.to_string()));
    }

    // Unknown format string: keep the old forgiving behaviour (Markdown).
    Ok(TampilkanPlan::Markdown(content_trim.to_string()))
}

/// Human-friendly default title for a media artifact / `tampilkan` call.
pub fn suggest_title(content: &str, extra_paths: &[String]) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(first) = extra_paths.first() {
        let clean = clean_source(first);
        if !clean.is_empty() {
            names.push(if is_remote(&clean) {
                url_file_name(&clean)
            } else {
                Path::new(&clean)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or(clean)
            });
        }
    }
    if names.is_empty() {
        let lines = source_lines(content);
        if lines.len() == 1 {
            let clean = &lines[0];
            names.push(if is_remote(clean) {
                url_file_name(clean)
            } else {
                Path::new(clean)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| clean.clone())
            });
        }
    }
    let first = names.into_iter().next()?;
    let stem = first
        .rsplit_once('.')
        .map(|(s, _)| s.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(first);
    Some(stem)
}

/// Format a byte count for info bars/tool messages.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut idx = 0;
    while value >= 1024.0 && idx + 1 < UNITS.len() {
        value /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} {}", bytes, UNITS[idx])
    } else {
        format!("{:.1} {}", value, UNITS[idx])
    }
}

/// Format seconds as `m:ss` / `h:mm:ss`.
pub fn human_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".into();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(base: &Path) -> MediaCtx {
        MediaCtx {
            paths: AppPaths {
                config_dir: base.join("config"),
                data_dir: base.join("data"),
                socket_path: base.join("xyrion.sock"),
            },
            workspace_root: "~".into(),
            sensitive_paths: vec!["~/.ssh".into(), "~/.config/xyrion".into()],
        }
    }

    #[test]
    fn sniff_webp_mislabeled_as_jpg() {
        let mut data = Vec::new();
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&[0u8; 4]);
        data.extend_from_slice(b"WEBP");
        data.extend_from_slice(&[0u8; 16]);
        let (kind, fmt, mime) = sniff_magic(&data);
        assert_eq!(kind, MediaKind::Image);
        assert_eq!(fmt, "WebP");
        assert_eq!(mime, "image/webp");
        assert_eq!(
            mismatch_note(Some("jpg"), fmt).as_deref(),
            Some("Extension .jpg, but the content is WebP")
        );
    }

    #[test]
    fn extensions_and_source_detection() {
        assert_eq!(kind_from_extension("JPG"), MediaKind::Image);
        assert_eq!(kind_from_extension("webp"), MediaKind::Image);
        assert_eq!(kind_from_extension("mp3"), MediaKind::Audio);
        assert_eq!(kind_from_extension("mp4"), MediaKind::Video);
        assert_eq!(kind_from_extension("pdf"), MediaKind::Pdf);
        assert_eq!(kind_from_extension("docx"), MediaKind::Office);
        assert_eq!(kind_from_extension("csv"), MediaKind::Csv);
        assert_eq!(kind_from_extension("json"), MediaKind::Json);
        assert_eq!(kind_from_extension("md"), MediaKind::Markdown);
        assert!(looks_like_source("/home/u/Pictures/1.jpg"));
        assert!(looks_like_source("~/Pictures/1.jpg"));
        assert!(looks_like_source("https://example.com/a.png?x=1"));
        assert!(!looks_like_source("hello world"));
        assert!(!looks_like_source("![alt](/tmp/a.png)"));
    }

    #[test]
    fn sensitive_paths_are_blocked_and_relative_paths_resolve() {
        let base = std::env::temp_dir().join(format!("xyrion-media-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("Pictures")).unwrap();
        fs::write(base.join("Pictures/1.jpg"), b"RIFF0000WEBPxxxx").unwrap();
        let mut mctx = ctx(&base);
        mctx.workspace_root = base.to_string_lossy().to_string();
        // Relative path under the workspace root works.
        let p = resolve_local_path("Pictures/1.jpg", &mctx).unwrap();
        assert!(p.ends_with("Pictures/1.jpg"));
        // Sensitive paths are blocked even if they exist.
        let ssh = base.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(ssh.join("id_rsa"), b"secret").unwrap();
        mctx.sensitive_paths = vec![ssh.to_string_lossy().to_string()];
        let err = resolve_local_path(&ssh.join("id_rsa").to_string_lossy(), &mctx).unwrap_err();
        assert!(err.message.contains("Preview blocked"), "{}", err.message);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_tampilkan_auto_and_markdown() {
        let base = std::env::temp_dir().join(format!("xyrion-plan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("Pictures")).unwrap();
        let img = base.join("Pictures/1.jpg");
        fs::write(&img, b"RIFF0000WEBPxxxx").unwrap();
        let mut mctx = ctx(&base);
        mctx.workspace_root = base.to_string_lossy().to_string();
        let p = img.to_string_lossy().to_string();
        // Auto: a single existing path becomes a media artifact.
        match plan_tampilkan(&p, "auto", &[], &mctx).unwrap() {
            TampilkanPlan::Media(spec) => {
                assert_eq!(spec.len(), 1);
                assert_eq!(
                    spec.items[0].source,
                    fs::canonicalize(&img).unwrap().to_string_lossy()
                );
            }
            other => panic!("expected media, got {other:?}"),
        }
        // Auto: Markdown stays Markdown.
        match plan_tampilkan("**hello** world", "auto", &[], &mctx).unwrap() {
            TampilkanPlan::Markdown(md) => assert!(md.contains("hello")),
            other => panic!("expected markdown, got {other:?}"),
        }
        // Inline image markdown stays Markdown.
        match plan_tampilkan("![1.jpg](/tmp/1.jpg)", "", &[], &mctx).unwrap() {
            TampilkanPlan::Markdown(md) => assert!(md.contains("![1.jpg]")),
            other => panic!("expected markdown, got {other:?}"),
        }
        // Gallery from `paths`.
        let img2 = base.join("Pictures/2.png");
        fs::write(&img2, b"\x89PNG\r\n\x1a\nxxxx").unwrap();
        match plan_tampilkan(
            "dua gambar",
            "gallery",
            &[p.clone(), img2.to_string_lossy().to_string()],
            &mctx,
        )
        .unwrap()
        {
            TampilkanPlan::Media(spec) => assert_eq!(spec.len(), 2),
            other => panic!("expected gallery, got {other:?}"),
        }
        // Explicit mermaid still wraps.
        match plan_tampilkan("graph TD; A-->B", "mermaid", &[], &mctx).unwrap() {
            TampilkanPlan::Markdown(md) => assert!(md.starts_with("```mermaid")),
            other => panic!("expected mermaid markdown, got {other:?}"),
        }
        // Missing file gives an actionable error.
        let err = plan_tampilkan("/definitely/not/here.jpg", "auto", &[], &mctx).unwrap_err();
        assert!(
            err.contains("not found") || err.contains("not accessible"),
            "{err}"
        );
        // A sensitive path is blocked with the security reason even in auto mode.
        let secret_dir = base.join(".ssh");
        fs::create_dir_all(&secret_dir).unwrap();
        let secret = secret_dir.join("id_rsa");
        fs::write(&secret, b"secret").unwrap();
        mctx.sensitive_paths = vec![secret_dir.to_string_lossy().to_string()];
        let err = plan_tampilkan(&secret.to_string_lossy(), "auto", &[], &mctx).unwrap_err();
        assert!(
            err.contains("Preview blocked"),
            "expected blocked, got: {err}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn human_helpers() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_duration(65.2), "1:05");
        assert_eq!(human_duration(3725.0), "1:02:05");
    }
}
