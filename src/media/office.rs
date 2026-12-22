//! Office documents: LibreOffice → PDF when available, otherwise a built-in
//! Python-stdlib text-extraction fallback.
//!
//! Preview strategy:
//! 1. `probe_file` identifies the real container format from magic bytes
//!    (ZIP + OOXML/ODF markers, OLE compound streams, RTF header) with the
//!    extension only as a fallback — mislabeled files report their true
//!    format so `MediaInfo.format_mismatch` can flag them.
//! 2. If `soffice`/`libreoffice` is installed, `load` converts the document
//!    headlessly to PDF under `cache_dir` (isolated LibreOffice profile,
//!    cached by path + size + mtime + format) and returns
//!    `OfficePreview::Pdf`, which the viewer renders with the PDF module.
//! 3. Without LibreOffice, DOCX/XLSX/PPTX (and ODT/ODS/ODP/RTF) are extracted
//!    to Markdown with an embedded, stdlib-only Python script
//!    (`zipfile` + `xml.etree.ElementTree`) run as `python3 -c <script> <mode>
//!    <path>`. The result is returned as `OfficePreview::Markdown` with a
//!    clear note telling the user the preview is basic text extraction.
//! 4. Legacy binary `.doc`/`.xls`/`.ppt` without LibreOffice, encrypted or
//!    corrupt documents return actionable errors telling the user to open the
//!    file in an external app (or re-save it in a modern format).
//!
//! Everything here is blocking (subprocesses + file IO): call `load` from a
//! background thread, never the UI thread. No temporary files are left
//! behind; the LibreOffice work dir lives under `cache_dir` and is removed on
//! drop.

use super::{MediaError, OFFICE_MAX_BYTES};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Note attached to `OfficePreview::Markdown` when LibreOffice is missing.
pub const FALLBACK_NOTE: &str = "LibreOffice is not installed — showing basic extracted text. Open in an external app for full layout.";
/// Note attached when LibreOffice is installed but conversion failed and the
/// built-in extractor produced the fallback text instead.
pub const CONVERSION_FAILED_NOTE: &str = "LibreOffice conversion failed — showing basic extracted text. Open in an external app for full layout.";

/// Maximum characters in fallback Markdown output.
pub const MAX_TEXT_CHARS: usize = 150_000;
/// Maximum data rows per spreadsheet/tables in total (headers excluded).
pub const MAX_TABLE_ROWS: usize = 500;
/// Maximum columns kept per table.
pub const MAX_TABLE_COLS: usize = 60;
/// Maximum slides extracted from a presentation.
pub const MAX_SLIDES: usize = 300;

const HEAD_BYTES: usize = 64 * 1024;
const TAIL_BYTES: usize = 256 * 1024;
const LIBREOFFICE_TIMEOUT: Duration = Duration::from_secs(180);
const PYTHON_TIMEOUT: Duration = Duration::from_secs(60);

// ───────────────────────────── public types ─────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct OfficeProbe {
    pub format: String,
    pub mime: String,
}

#[derive(Clone, Debug)]
pub enum OfficePreview {
    Pdf {
        path: PathBuf,
        pages: u32,
        title: Option<String>,
    },
    Markdown {
        text: String,
        note: String,
    },
}

// ───────────────────────────── formats ──────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfficeFormat {
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Doc,
    Xls,
    Ppt,
    Rtf,
}

impl OfficeFormat {
    fn from_ext(ext: &str) -> Option<Self> {
        Some(
            match ext
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase()
                .as_str()
            {
                "docx" => OfficeFormat::Docx,
                "xlsx" => OfficeFormat::Xlsx,
                "pptx" => OfficeFormat::Pptx,
                "odt" => OfficeFormat::Odt,
                "ods" => OfficeFormat::Ods,
                "odp" => OfficeFormat::Odp,
                "doc" => OfficeFormat::Doc,
                "xls" => OfficeFormat::Xls,
                "ppt" => OfficeFormat::Ppt,
                "rtf" => OfficeFormat::Rtf,
                _ => return None,
            },
        )
    }

    fn label(self) -> &'static str {
        match self {
            OfficeFormat::Docx => "DOCX",
            OfficeFormat::Xlsx => "XLSX",
            OfficeFormat::Pptx => "PPTX",
            OfficeFormat::Odt => "ODT",
            OfficeFormat::Ods => "ODS",
            OfficeFormat::Odp => "ODP",
            OfficeFormat::Doc => "DOC",
            OfficeFormat::Xls => "XLS",
            OfficeFormat::Ppt => "PPT",
            OfficeFormat::Rtf => "RTF",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            OfficeFormat::Docx => {
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            }
            OfficeFormat::Xlsx => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            }
            OfficeFormat::Pptx => {
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            }
            OfficeFormat::Odt => "application/vnd.oasis.opendocument.text",
            OfficeFormat::Ods => "application/vnd.oasis.opendocument.spreadsheet",
            OfficeFormat::Odp => "application/vnd.oasis.opendocument.presentation",
            OfficeFormat::Doc => "application/msword",
            OfficeFormat::Xls => "application/vnd.ms-excel",
            OfficeFormat::Ppt => "application/vnd.ms-powerpoint",
            OfficeFormat::Rtf => "application/rtf",
        }
    }

    fn description(self) -> &'static str {
        match self {
            OfficeFormat::Docx => "Word document",
            OfficeFormat::Xlsx => "Excel workbook",
            OfficeFormat::Pptx => "PowerPoint presentation",
            OfficeFormat::Odt => "OpenDocument text",
            OfficeFormat::Ods => "OpenDocument spreadsheet",
            OfficeFormat::Odp => "OpenDocument presentation",
            OfficeFormat::Doc => "legacy Word document",
            OfficeFormat::Xls => "legacy Excel workbook",
            OfficeFormat::Ppt => "legacy PowerPoint presentation",
            OfficeFormat::Rtf => "RTF document",
        }
    }

    /// Mode understood by the embedded Python extractor, or `None` when the
    /// format can only be previewed through LibreOffice.
    fn fallback_mode(self) -> Option<&'static str> {
        match self {
            OfficeFormat::Docx => Some("docx"),
            OfficeFormat::Xlsx => Some("xlsx"),
            OfficeFormat::Pptx => Some("pptx"),
            OfficeFormat::Odt => Some("odt"),
            OfficeFormat::Ods => Some("ods"),
            OfficeFormat::Odp => Some("odp"),
            OfficeFormat::Rtf => Some("rtf"),
            OfficeFormat::Doc | OfficeFormat::Xls | OfficeFormat::Ppt => None,
        }
    }

    fn is_legacy_binary(self) -> bool {
        matches!(
            self,
            OfficeFormat::Doc | OfficeFormat::Xls | OfficeFormat::Ppt
        )
    }

    fn is_ooxml(self) -> bool {
        matches!(
            self,
            OfficeFormat::Docx | OfficeFormat::Xlsx | OfficeFormat::Pptx
        )
    }

    fn is_odf(self) -> bool {
        matches!(
            self,
            OfficeFormat::Odt | OfficeFormat::Ods | OfficeFormat::Odp
        )
    }
}

// ───────────────────────────── temp work dirs ───────────────────────────────

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique work directory removed on drop (success, error or panic).
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn unique_path(parent: &Path, prefix: &str) -> PathBuf {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        parent.join(format!("{prefix}-{}-{seq}-{nanos}", std::process::id()))
    }

    fn new_temp(prefix: &str) -> Result<Self, MediaError> {
        let parent = std::env::temp_dir();
        for _ in 0..16 {
            let path = Self::unique_path(&parent, prefix);
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(MediaError::new(format!(
                        "Cannot create a temporary directory for Office text extraction: {err}"
                    )));
                }
            }
        }
        Err(MediaError::new(
            "Cannot create a temporary directory for Office text extraction",
        ))
    }

    fn new_in(parent: &Path, prefix: &str) -> Result<Self, MediaError> {
        fs::create_dir_all(parent).map_err(|err| {
            MediaError::new(format!(
                "Cannot create Office cache directory '{}': {err}",
                parent.display()
            ))
        })?;
        for _ in 0..16 {
            let path = Self::unique_path(parent, prefix);
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(MediaError::new(format!(
                        "Cannot create a work directory under '{}': {err}",
                        parent.display()
                    )));
                }
            }
        }
        Err(MediaError::new(format!(
            "Cannot create a work directory under '{}'",
            parent.display()
        )))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ───────────────────────────── tool helpers ──────────────────────────────────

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

fn libreoffice_command() -> Option<PathBuf> {
    find_in_path(&["soffice", "libreoffice"])
}

fn python_command() -> Option<PathBuf> {
    find_in_path(&["python3", "python"])
}

/// `true` when a `soffice` / `libreoffice` binary is on `PATH`. When `false`,
/// `load` uses the built-in Python text extraction fallback (or returns an
/// actionable error for legacy binary `.doc/.xls/.ppt`).
pub fn libreoffice_available() -> bool {
    libreoffice_command().is_some()
}

struct CmdResult {
    success: bool,
    code: Option<i32>,
    timed_out: bool,
    spawn_error: Option<String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl CmdResult {
    fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Run `program` with a timeout, stdin from /dev/null and stdout/stderr
/// redirected to files in `work` (so a chatty child never blocks on a full
/// pipe and a detached grandchild cannot keep us waiting). The child is
/// killed and reaped on timeout.
fn run_capture(
    program: &Path,
    args: &[OsString],
    envs: &[(&str, &str)],
    timeout: Duration,
    work: &Path,
) -> Result<CmdResult, MediaError> {
    let out_path = work.join("cmd.out");
    let err_path = work.join("cmd.err");
    let out_file = fs::File::create(&out_path)
        .map_err(|e| MediaError::new(format!("Cannot create temp output file: {e}")))?;
    let err_file = fs::File::create(&err_path)
        .map_err(|e| MediaError::new(format!("Cannot create temp output file: {e}")))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Ok(CmdResult {
                success: false,
                code: None,
                timed_out: false,
                spawn_error: Some(err.to_string()),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
    };
    let started = Instant::now();
    let mut timed_out = false;
    let mut code = None;
    let mut success = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                success = status.success();
                code = status.code();
                break;
            }
            Ok(None) => {
                if started.elapsed() > timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let stdout = fs::read(&out_path).unwrap_or_default();
    let stderr = fs::read(&err_path).unwrap_or_default();
    Ok(CmdResult {
        success,
        code,
        timed_out,
        spawn_error: None,
        stdout,
        stderr,
    })
}

// ───────────────────────────── small helpers ────────────────────────────────

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// UTF-16LE encoding of an ASCII string (OLE directory entry names).
fn utf16le(ascii: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(ascii.len() * 2);
    for byte in ascii.bytes() {
        out.push(byte);
        out.push(0);
    }
    out
}

/// Pick the most informative line from a failed tool's output.
fn best_error_detail(stdout: &str, stderr: &str) -> Option<String> {
    for text in [stderr, stdout] {
        let lines: Vec<&str> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        if let Some(err_line) = lines
            .iter()
            .rev()
            .find(|l| l.to_ascii_lowercase().contains("error"))
        {
            return Some(truncate_chars(err_line, 200));
        }
        // LibreOffice sometimes prints "convert output" chatter; prefer a
        // line that is not a plain conversion/progress message.
        if let Some(last) = lines.last() {
            return Some(truncate_chars(last, 200));
        }
    }
    None
}

fn read_head_tail(
    path: &Path,
    head_limit: usize,
    tail_limit: usize,
) -> Result<(Vec<u8>, Vec<u8>), MediaError> {
    let name = display_name(path);
    let mut file =
        fs::File::open(path).map_err(|e| MediaError::new(format!("Cannot open '{name}': {e}")))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut head = vec![0u8; (head_limit as u64).min(len) as usize];
    let mut read = 0usize;
    while read < head.len() {
        match file.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(err) => return Err(MediaError::new(format!("Cannot read '{name}': {err}"))),
        }
    }
    head.truncate(read);
    let tail = if len <= head_limit as u64 {
        head.clone()
    } else {
        let start = len.saturating_sub(tail_limit as u64);
        file.seek(SeekFrom::Start(start))
            .map_err(|err| MediaError::new(format!("Cannot read '{name}': {err}")))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|err| MediaError::new(format!("Cannot read '{name}': {err}")))?;
        buf
    };
    Ok((head, tail))
}

fn rtf_signature(head: &[u8]) -> bool {
    let mut slice = head;
    if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        slice = &slice[3..];
    }
    // Allow leading whitespace before the opening brace.
    let start = slice
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(slice.len());
    slice
        .get(start..)
        .map(|s| s.starts_with(b"{\\rtf"))
        .unwrap_or(false)
}

/// Identify the real Office format from the file head/tail and extension.
/// `Err` carries a user-facing reason (without the file name) used by
/// `probe_format`.
fn detect_format(head: &[u8], tail: &[u8], ext: &str) -> Result<OfficeFormat, String> {
    let ext_fmt = OfficeFormat::from_ext(ext);
    let both = |needle: &[u8]| contains_bytes(head, needle) || contains_bytes(tail, needle);

    let is_zip = head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06");
    let is_ole = head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);

    if is_zip {
        // ODF stores `mimetype` first and uncompressed right at the start.
        if contains_bytes(head, b"application/vnd.oasis.opendocument.text") {
            return Ok(OfficeFormat::Odt);
        }
        if contains_bytes(head, b"application/vnd.oasis.opendocument.spreadsheet") {
            return Ok(OfficeFormat::Ods);
        }
        if contains_bytes(head, b"application/vnd.oasis.opendocument.presentation") {
            return Ok(OfficeFormat::Odp);
        }
        if both(b"word/document.xml") || both(b"wordprocessingml") {
            return Ok(OfficeFormat::Docx);
        }
        if both(b"xl/workbook.xml") || both(b"spreadsheetml") {
            return Ok(OfficeFormat::Xlsx);
        }
        if both(b"ppt/presentation.xml") || both(b"presentationml") {
            return Ok(OfficeFormat::Pptx);
        }
        if let Some(fmt) = ext_fmt {
            if fmt.is_ooxml() || fmt.is_odf() {
                // A ZIP with an Office extension but no recognizable parts:
                // report the extension so the extractor can give a precise
                // "missing word/document.xml" style error.
                return Ok(fmt);
            }
        }
        return Err(
            "it is a ZIP archive that is not a DOCX/XLSX/PPTX/ODT/ODS/ODP document. Open it in an external app or check the file."
                .into(),
        );
    }

    if is_ole {
        if both(&utf16le("EncryptedPackage")) {
            return Err(
                "it is encrypted and requires a password to open — it can't be previewed here. Open it in an external app."
                    .into(),
            );
        }
        if both(&utf16le("WordDocument")) {
            return Ok(OfficeFormat::Doc);
        }
        if both(&utf16le("Workbook")) || both(&utf16le("Book")) {
            return Ok(OfficeFormat::Xls);
        }
        if both(&utf16le("PowerPoint Document")) {
            return Ok(OfficeFormat::Ppt);
        }
        if let Some(fmt) = ext_fmt {
            if fmt.is_legacy_binary() {
                return Ok(fmt);
            }
            if fmt.is_ooxml() {
                // OLE container with a modern extension: almost certainly a
                // password-protected OOXML package (its EncryptedPackage
                // directory entry was outside the head/tail windows).
                return Err(
                    "it is encrypted/password-protected (OLE container) and can't be previewed here. Open it in an external app."
                        .into(),
                );
            }
        }
        return Err(
            "it is an OLE compound file that is not a recognized Word/Excel/PowerPoint document. Open it in an external app."
                .into(),
        );
    }

    if rtf_signature(head) {
        return Ok(OfficeFormat::Rtf);
    }

    match ext_fmt {
        Some(fmt) => Err(format!(
            "it does not look like a {} file (no ZIP, OLE or RTF signature was found); the file may be corrupt or mislabeled. Open it in an external app.",
            fmt.label()
        )),
        None => Err(
            "it is not a recognized Office document (no ZIP, OLE or RTF signature). Open it in an external app."
                .into(),
        ),
    }
}

/// Validate accessibility/size and detect the real format.
fn probe_format(path: &Path) -> Result<OfficeFormat, MediaError> {
    let name = display_name(path);
    let meta = fs::metadata(path)
        .map_err(|err| MediaError::new(format!("Cannot access '{name}': {err}")))?;
    if meta.is_dir() {
        return Err(MediaError::new(format!(
            "'{name}' is a directory; Office preview needs a file."
        )));
    }
    if !meta.is_file() {
        return Err(MediaError::new(format!("Not a regular file: '{name}'")));
    }
    if meta.len() == 0 {
        return Err(MediaError::new(format!(
            "Cannot read Office file '{name}': the file is empty."
        )));
    }
    if meta.len() > OFFICE_MAX_BYTES {
        return Err(MediaError::new(format!(
            "Office file '{name}' is too large to preview ({:.0} MB > {} MB limit). Open it in an external app.",
            meta.len() as f64 / 1_048_576.0,
            OFFICE_MAX_BYTES / 1_048_576
        )));
    }
    let (head, tail) = read_head_tail(path, HEAD_BYTES, TAIL_BYTES)?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    detect_format(&head, &tail, &ext)
        .map_err(|reason| MediaError::new(format!("Cannot preview '{name}': {reason}")))
}

// ───────────────────────────── probe ────────────────────────────────────────

/// Probe an Office file: detect its real format and MIME type from magic
/// bytes + extension. Handles DOCX/XLSX/PPTX/ODT/ODS/ODP/DOC/XLS/PPT/RTF,
/// mislabeled files, encrypted OOXML packages and corrupt files. Blocking.
pub fn probe_file(path: &Path) -> Result<OfficeProbe, MediaError> {
    let format = probe_format(path)?;
    Ok(OfficeProbe {
        format: format.label().to_string(),
        mime: format.mime().to_string(),
    })
}

// ───────────────────────────── load ─────────────────────────────────────────

/// Load an Office document for preview. See the module docs for the strategy.
/// Blocking: call from a background thread.
///
/// `cache_dir` receives converted PDFs when LibreOffice is available (e.g.
/// `data_dir/media-cache/office`); it is created on demand. It is ignored by
/// the pure-Python fallback path.
pub fn load(path: &Path, cache_dir: &Path) -> Result<OfficePreview, MediaError> {
    let libreoffice = libreoffice_command();
    let python = python_command();
    load_with_tools(path, cache_dir, libreoffice.as_deref(), python.as_deref())
}

/// Testable core of `load`: tool paths are injected so unit tests can force
/// the Python fallback, simulate a missing Python, or drive the LibreOffice
/// branch with a fake `soffice` script.
fn load_with_tools(
    path: &Path,
    cache_dir: &Path,
    libreoffice: Option<&Path>,
    python: Option<&Path>,
) -> Result<OfficePreview, MediaError> {
    let format = probe_format(path)?;
    let name = display_name(path);

    if let Some(soffice) = libreoffice {
        match convert_with_libreoffice(path, cache_dir, soffice, format) {
            Ok(pdf_path) => {
                let (pages, title) = match super::pdf::probe_file(&pdf_path) {
                    Ok(probe) => (probe.pages, probe.title),
                    // pdfinfo missing or failed: still hand the PDF to the
                    // viewer, which can render it or fall back to "open
                    // external".
                    Err(_) => (0, None),
                };
                return Ok(OfficePreview::Pdf {
                    path: pdf_path,
                    pages,
                    title,
                });
            }
            Err(lo_err) => {
                // Conversion failed. For formats the built-in extractor
                // understands, still show basic text rather than nothing.
                let Some(mode) = format.fallback_mode() else {
                    return Err(lo_err);
                };
                let Some(python) = python else {
                    return Err(MediaError::new(format!(
                        "{lo_err} Basic text extraction is unavailable because Python 3 was not found either; open '{name}' in an external app."
                    )));
                };
                match extract_fallback(path, format, mode, python) {
                    Ok(text) => {
                        return Ok(OfficePreview::Markdown {
                            text,
                            note: CONVERSION_FAILED_NOTE.to_string(),
                        });
                    }
                    Err(py_err) => {
                        return Err(MediaError::new(format!(
                            "{lo_err} Basic text extraction also failed: {}",
                            py_err.message
                        )));
                    }
                }
            }
        }
    }

    // No LibreOffice installed.
    if let Some(mode) = format.fallback_mode() {
        let Some(python) = python else {
            return Err(MediaError::new(format!(
                "Office preview needs either LibreOffice (soffice) for full fidelity or Python 3 for basic text extraction, and neither was found. Install LibreOffice, or open '{name}' in an external app."
            )));
        };
        let text = extract_fallback(path, format, mode, python)?;
        return Ok(OfficePreview::Markdown {
            text,
            note: FALLBACK_NOTE.to_string(),
        });
    }

    Err(legacy_error(&name, format))
}

fn legacy_error(name: &str, format: OfficeFormat) -> MediaError {
    let (what, resave, app) = match format {
        OfficeFormat::Doc => (
            "legacy .doc (Word 97-2003) files",
            "a .docx file",
            "LibreOffice Writer or Microsoft Word",
        ),
        OfficeFormat::Xls => (
            "legacy .xls (Excel 97-2003) files",
            "an .xlsx file",
            "LibreOffice Calc or Microsoft Excel",
        ),
        OfficeFormat::Ppt => (
            "legacy .ppt (PowerPoint 97-2003) files",
            "a .pptx file",
            "LibreOffice Impress or Microsoft PowerPoint",
        ),
        _ => (
            "this Office format",
            "a modern format",
            "an office application",
        ),
    };
    MediaError::new(format!(
        "Previewing {what} needs LibreOffice (soffice), which is not installed. Open '{name}' in an external app ({app}), or re-save it as {resave} to preview it here."
    ))
}

// ───────────────────────────── LibreOffice conversion ───────────────────────

fn safe_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 40 {
            break;
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "document".to_string()
    } else {
        out
    }
}

/// Cache key: path + format + size + mtime, so edited documents convert again
/// while unchanged ones reuse the cached PDF.
fn cache_key(path: &Path, format: OfficeFormat) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.update(format.label().as_bytes());
    if let Ok(meta) = fs::metadata(path) {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(modified) = meta.modified() {
            if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                hasher.update(dur.as_nanos().to_le_bytes());
            }
        }
    }
    let digest = format!("{:x}", hasher.finalize());
    digest[..16].to_string()
}

/// Percent-encode a local path as a `file://` URL (for
/// `-env:UserInstallation=`), keeping `/` and unreserved characters.
fn file_url(path: &Path) -> String {
    let mut out = String::from("file://");
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    for &byte in bytes.iter() {
        let keep = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Convert `path` to a PDF under `cache_dir` using LibreOffice headless.
///
/// * Cache hit when `<cache_dir>/<stem>-<key>.pdf` already exists and is
///   non-empty (no LibreOffice run at all).
/// * Uses an isolated `-env:UserInstallation=file://…` profile inside the
///   work dir so the user's LibreOffice profile is never touched and
///   concurrent conversions don't fight over a lock.
/// * Work dir is removed on drop; the PDF is moved to its cached name.
fn convert_with_libreoffice(
    path: &Path,
    cache_dir: &Path,
    soffice: &Path,
    format: OfficeFormat,
) -> Result<PathBuf, MediaError> {
    let name = display_name(path);
    fs::create_dir_all(cache_dir).map_err(|err| {
        MediaError::new(format!(
            "Cannot create Office cache directory '{}': {err}. Open '{name}' in an external app.",
            cache_dir.display()
        ))
    })?;
    let target = cache_dir.join(format!(
        "{}-{}.pdf",
        safe_stem(path),
        cache_key(path, format)
    ));
    if let Ok(meta) = fs::metadata(&target) {
        if meta.is_file() && meta.len() > 0 {
            return Ok(target);
        }
    }

    let work = WorkDir::new_in(cache_dir, ".work")?;
    let input = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let profile = work.path().join("lo-profile");
    let profile_url = file_url(&profile);
    let args: Vec<OsString> = vec![
        OsString::from(format!("-env:UserInstallation={profile_url}")),
        OsString::from("--headless"),
        OsString::from("--norestore"),
        OsString::from("--nolockcheck"),
        OsString::from("--nodefault"),
        OsString::from("--nofirststartwizard"),
        OsString::from("--convert-to"),
        OsString::from("pdf"),
        OsString::from("--outdir"),
        work.path().as_os_str().to_os_string(),
        input.as_os_str().to_os_string(),
    ];
    // svp = headless VCL backend: no X11/Wayland display needed.
    let envs: Vec<(&str, &str)> = vec![("SAL_USE_VCLPLUGIN", "svp")];
    let result = run_capture(soffice, &args, &envs, LIBREOFFICE_TIMEOUT, work.path())?;

    if let Some(spawn_error) = result.spawn_error {
        return Err(MediaError::new(format!(
            "LibreOffice could not be started ({}): {spawn_error}. Open '{name}' in an external app.",
            soffice.display()
        )));
    }
    if result.timed_out {
        return Err(MediaError::new(format!(
            "LibreOffice conversion of '{name}' timed out after {}s. Open it in an external app.",
            LIBREOFFICE_TIMEOUT.as_secs()
        )));
    }

    // LibreOffice names the output after the input file. Locate it, falling
    // back to any top-level `.pdf` in the work dir (some filters/versions
    // pick a different name); profile files live in a subdirectory.
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "document".to_string());
    let expected = work.path().join(format!("{stem}.pdf"));
    let mut produced = if expected.is_file() {
        Some(expected)
    } else {
        None
    };
    if produced.is_none() {
        produced = fs::read_dir(work.path())
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .find(|p| {
                p.is_file()
                    && p.extension()
                        .map(|e| e.eq_ignore_ascii_case("pdf"))
                        .unwrap_or(false)
            });
    }

    let Some(produced) = produced else {
        let stdout = result.stdout_lossy();
        let stderr = result.stderr_lossy();
        let detail = best_error_detail(&stdout, &stderr).unwrap_or_else(|| {
            format!(
                "LibreOffice exited with status {}",
                result.code.unwrap_or(-1)
            )
        });
        return Err(MediaError::new(format!(
            "LibreOffice could not convert '{name}' to PDF: {detail}. Open it in an external app."
        )));
    };

    // Move the PDF to its cache name. If another conversion of the same
    // document won the race, reuse its result.
    let mut moved = fs::rename(&produced, &target).is_ok();
    if !moved {
        if let Ok(meta) = fs::metadata(&target) {
            if meta.is_file() && meta.len() > 0 {
                moved = true;
            }
        }
    }
    if !moved {
        fs::copy(&produced, &target).map_err(|err| {
            MediaError::new(format!(
                "Cannot store the converted PDF for '{name}' in '{}': {err}",
                cache_dir.display()
            ))
        })?;
    }
    drop(work);
    match fs::metadata(&target) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(target),
        _ => Err(MediaError::new(format!(
            "LibreOffice reported success but produced no PDF for '{name}'. Open it in an external app."
        ))),
    }
}

// ───────────────────────────── Python fallback ──────────────────────────────

/// Best human-readable line from a failed Python run: the script reports
/// expected problems as `xyrion-office: <message>` on stderr.
fn best_python_error(stderr: &[u8], stdout: &[u8], code: Option<i32>) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stdout = String::from_utf8_lossy(stdout);
    for line in stderr.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("xyrion-office:") {
            return truncate_chars(rest.trim(), 300);
        }
    }
    for text in [stderr.as_ref(), stdout.as_ref()] {
        if let Some(line) = text.lines().rev().map(|l| l.trim()).find(|l| !l.is_empty()) {
            return truncate_chars(line, 300);
        }
    }
    format!("Python 3 exited with status {}", code.unwrap_or(-1))
}

/// Run the embedded stdlib-only extractor on `path`.
///
/// The script receives `<mode> <path>` after `-c <script>`; output is Markdown
/// on stdout. Limits are passed through environment variables so the script
/// and Rust constants stay in sync.
fn extract_fallback(
    path: &Path,
    format: OfficeFormat,
    mode: &str,
    python: &Path,
) -> Result<String, MediaError> {
    let name = display_name(path);
    let work = WorkDir::new_temp("xyrion-office-extract")?;
    let args: Vec<OsString> = vec![
        OsString::from("-c"),
        OsString::from(PY_SCRIPT),
        OsString::from(mode),
        path.as_os_str().to_os_string(),
    ];
    let max_chars = MAX_TEXT_CHARS.to_string();
    let max_rows = MAX_TABLE_ROWS.to_string();
    let max_cols = MAX_TABLE_COLS.to_string();
    let max_slides = MAX_SLIDES.to_string();
    let envs: Vec<(&str, &str)> = vec![
        ("XYRION_OFFICE_MAX_CHARS", max_chars.as_str()),
        ("XYRION_OFFICE_MAX_ROWS", max_rows.as_str()),
        ("XYRION_OFFICE_MAX_COLS", max_cols.as_str()),
        ("XYRION_OFFICE_MAX_SLIDES", max_slides.as_str()),
        ("PYTHONIOENCODING", "utf-8"),
        ("PYTHONDONTWRITEBYTECODE", "1"),
    ];
    let result = run_capture(python, &args, &envs, PYTHON_TIMEOUT, work.path());
    drop(work);
    let result = result?;
    if let Some(spawn_error) = result.spawn_error {
        return Err(MediaError::new(format!(
            "Could not start Python 3 ({}) for Office text extraction: {spawn_error}. Install Python 3 or LibreOffice, or open '{name}' in an external app.",
            python.display()
        )));
    }
    if result.timed_out {
        return Err(MediaError::new(format!(
            "Extracting text from '{name}' timed out after {}s. The file may be very large or complex; open it in an external app.",
            PYTHON_TIMEOUT.as_secs()
        )));
    }
    if !result.success {
        let detail = best_python_error(&result.stderr, &result.stdout, result.code);
        return Err(MediaError::new(format!(
            "Could not extract text from '{name}' ({}) as {}: {detail}",
            format.description(),
            format.label()
        )));
    }
    let mut text = String::from_utf8_lossy(&result.stdout)
        .trim_end()
        .to_string();
    // Defensive Rust-side cap (the script already enforces it).
    if text.chars().count() > MAX_TEXT_CHARS {
        let cut: String = text.chars().take(MAX_TEXT_CHARS).collect();
        text = format!(
            "{}\n\n_(Output truncated: this document exceeds the {} character preview limit.)_",
            cut.trim_end(),
            MAX_TEXT_CHARS
        );
    }
    if text.trim().is_empty() {
        return Ok("_No extractable text was found in this document._".to_string());
    }
    Ok(text)
}

// ───────────────────────────── embedded extractor ───────────────────────────

/// Embedded Python 3 (stdlib only) Office text extractor.
///
/// Invoked as `python3 -c <this script> <mode> <path>` where mode is one of
/// `docx`, `xlsx`, `pptx`, `odt`, `ods`, `odp`, `rtf`. Reads ZIP/XML (OOXML,
/// ODF) or RTF text and prints Markdown to stdout; expected failures print
/// `xyrion-office: <message>` to stderr and exit 2. Limits come from
/// `XYRION_OFFICE_MAX_CHARS`, `XYRION_OFFICE_MAX_ROWS`,
/// `XYRION_OFFICE_MAX_COLS` and `XYRION_OFFICE_MAX_SLIDES`.
const PY_SCRIPT: &str = r#####"#!/usr/bin/env python3
# Xyrion Office preview: basic text extraction fallback (standard library only).
# Usage: python3 -c SCRIPT <mode> <path>
#   mode: docx | xlsx | pptx | odt | ods | odp | rtf
# Writes Markdown-ish text to stdout. Errors go to stderr as "xyrion-office: ...".
import os
import posixpath
import re
import sys
import zipfile
import xml.etree.ElementTree as ET


class ExtractError(Exception):
    pass


def env_int(name, default):
    try:
        value = int(os.environ.get(name, ""))
        if value > 0:
            return value
    except ValueError:
        pass
    return default


MAX_CHARS = env_int("XYRION_OFFICE_MAX_CHARS", 150000)
MAX_ROWS = env_int("XYRION_OFFICE_MAX_ROWS", 500)
MAX_COLS = env_int("XYRION_OFFICE_MAX_COLS", 60)
MAX_SLIDES = env_int("XYRION_OFFICE_MAX_SLIDES", 300)


class State:
    def __init__(self):
        self.rows_left = MAX_ROWS
        self.notes = set()


# ---------------------------------------------------------------- XML helpers

def lname(tag):
    if not isinstance(tag, str):
        return ""
    return tag.rsplit("}", 1)[-1] if "}" in tag else tag


def attrs(el, name):
    for key, value in el.attrib.items():
        if lname(key) == name:
            return value
    return None


def direct_children(el, name=None):
    out = []
    if el is None:
        return out
    for child in el:
        if name is None or lname(child.tag) == name:
            out.append(child)
    return out


def first_child(el, name):
    if el is None:
        return None
    for child in el:
        if lname(child.tag) == name:
            return child
    return None


def find_descendant(el, name):
    if el is None:
        return None
    for node in el.iter():
        if lname(node.tag) == name:
            return node
    return None


def parse_xml(data, part):
    try:
        return ET.fromstring(data)
    except ET.ParseError as exc:
        raise ExtractError("invalid XML in {}: {}".format(part, exc))


def open_zip(path):
    try:
        return zipfile.ZipFile(path, "r")
    except zipfile.BadZipFile:
        raise ExtractError("not a valid ZIP archive (the file may be corrupt)")
    except OSError as exc:
        raise ExtractError("cannot open file: {}".format(exc))


def zip_read(zf, name):
    try:
        return zf.read(name)
    except KeyError:
        return None


# ------------------------------------------------------------- table helpers

def render_table(rows, state):
    """Render rows (first row = header) as a Markdown pipe table.

    Applies the global data-row budget (MAX_ROWS, header rows excluded) and
    the column cap (MAX_COLS); sets state.notes accordingly.
    """
    if not rows:
        return None
    if not any(any(str(c).strip() for c in r) for r in rows):
        return None
    header = [str(c) for c in rows[0]]
    data = [[str(c) for c in r] for r in rows[1:]]
    truncated = False
    if len(data) > state.rows_left:
        data = data[: state.rows_left]
        state.rows_left = 0
        truncated = True
    else:
        state.rows_left -= len(data)
    all_rows = [header] + data
    if any(len(r) > MAX_COLS for r in all_rows):
        state.notes.add("cols")
    all_rows = [r[:MAX_COLS] for r in all_rows]
    width = max(len(r) for r in all_rows)
    all_rows = [r + [""] * (width - len(r)) for r in all_rows]

    def cell(value):
        value = value.replace("\r\n", "\n").replace("\r", "\n")
        value = value.replace("|", "\\|")
        value = value.replace("\n", "<br>")
        return value.strip()

    def fmt(row):
        return "| " + " | ".join(cell(c) for c in row) + " |"

    lines = [fmt(all_rows[0]), "| " + " | ".join(["---"] * width) + " |"]
    lines.extend(fmt(r) for r in all_rows[1:])
    if truncated:
        state.notes.add("rows")
    return "\n".join(lines)


def finalize(blocks, state):
    notes = []
    if "rows" in state.notes:
        notes.append(
            "_(Tables are capped at the first {} data rows in total.)_".format(MAX_ROWS)
        )
    if "cols" in state.notes:
        notes.append("_(Tables are capped at the first {} columns.)_".format(MAX_COLS))
    if "slides" in state.notes:
        notes.append("_(Only the first {} slides are shown.)_".format(MAX_SLIDES))
    blocks = [b for b in blocks if b is not None and b.strip()]
    blocks.extend(notes)
    if not blocks:
        return "_No extractable text was found in this document._"
    text = "\n\n".join(blocks)
    if len(text) > MAX_CHARS:
        reserve = 160
        cut = max(0, MAX_CHARS - reserve)
        piece = text[:cut]
        nl = piece.rfind("\n")
        if nl > cut // 2:
            piece = piece[:nl]
        notice = "\n\n_(Output truncated: this document exceeds the {} character preview limit.)_".format(
            MAX_CHARS
        )
        text = piece.rstrip() + notice
        if len(text) > MAX_CHARS:
            text = text[:MAX_CHARS]
    return text


def wrap_md(text, marker):
    if not text.strip():
        return text
    stripped_left = text.lstrip()
    lead = text[: len(text) - len(stripped_left)]
    stripped_right = text.rstrip()
    trail = text[len(stripped_right):]
    core = stripped_right.strip()
    return lead + marker + core + marker + trail


def merge_runs(runs):
    merged = []
    for text, bold, italic in runs:
        if not text:
            continue
        if merged and merged[-1][1] == bold and merged[-1][2] == italic:
            merged[-1] = (merged[-1][0] + text, bold, italic)
        else:
            merged.append((text, bold, italic))
    out = []
    for text, bold, italic in merged:
        if bold and italic:
            out.append(wrap_md(text, "***"))
        elif bold:
            out.append(wrap_md(text, "**"))
        elif italic:
            out.append(wrap_md(text, "*"))
        else:
            out.append(text)
    return "".join(out)


# ------------------------------------------------------------------- DOCX

DOCX_IGNORE = {
    "rPr", "pPr", "proofErr", "bookmarkStart", "bookmarkEnd", "del", "moveFrom",
    "commentRangeStart", "commentRangeEnd", "commentReference", "footnoteReference",
    "endnoteReference", "instrText", "delText", "drawing", "pict", "object",
}


def docx_run_props(run):
    bold = italic = False
    rpr = first_child(run, "rPr")
    if rpr is None:
        return bold, italic
    for child in rpr:
        name = lname(child.tag)
        if name in ("b", "i"):
            value = attrs(child, "val")
            enabled = value is None or value.lower() not in ("0", "false", "off", "none")
            if enabled:
                if name == "b":
                    bold = True
                else:
                    italic = True
    return bold, italic


def docx_collect_inline(el, runs):
    for child in el:
        name = lname(child.tag)
        if name == "r":
            bold, italic = docx_run_props(child)
            buf = []
            for rc in child:
                rn = lname(rc.tag)
                if rn == "t":
                    if rc.text:
                        buf.append(rc.text)
                elif rn == "tab":
                    buf.append("\t")
                elif rn in ("br", "cr"):
                    buf.append("\n")
                elif rn == "noBreakHyphen":
                    buf.append("-")
                elif rn == "sym":
                    ch = attrs(rc, "char")
                    try:
                        if ch:
                            code = int(ch, 16)
                            if 0 < code < 0x110000:
                                buf.append(chr(code))
                    except ValueError:
                        pass
            if buf:
                runs.append(("".join(buf), bold, italic))
        elif name in ("t",):
            if child.text:
                runs.append((child.text, False, False))
        elif name in ("oMath", "oMathPara"):
            text = "".join(
                node.text for node in child.iter() if lname(node.tag) == "t" and node.text
            )
            if text:
                runs.append((text, False, False))
        elif name in DOCX_IGNORE:
            continue
        else:
            docx_collect_inline(child, runs)


def docx_paragraph_text(p):
    runs = []
    docx_collect_inline(p, runs)
    return merge_runs(runs)


def docx_paragraph_info(p, heading_shift=0):
    """Return (markdown_text, kind, extra) where kind is normal|heading|list."""
    ppr = first_child(p, "pPr")
    style = ""
    num_id = None
    ilvl = 0
    if ppr is not None:
        pstyle = first_child(ppr, "pStyle")
        if pstyle is not None:
            style = attrs(pstyle, "val") or ""
        numpr = first_child(ppr, "numPr")
        if numpr is not None:
            numel = first_child(numpr, "numId")
            if numel is not None:
                num_id = attrs(numel, "val")
            lvlel = first_child(numpr, "ilvl")
            if lvlel is not None:
                try:
                    ilvl = int(attrs(lvlel, "val") or "0")
                except ValueError:
                    ilvl = 0
    norm = style.lower().replace(" ", "").replace("-", "").replace("_", "")
    text = docx_paragraph_text(p).strip("\n")
    if not text.strip():
        return None
    heading_level = 0
    m = re.match(r"^heading(\d+)$", norm)
    if m:
        heading_level = max(1, min(6, int(m.group(1)) + heading_shift))
    elif norm in ("title",):
        heading_level = 1
    elif norm in ("subtitle",):
        heading_level = 2
    elif norm == "heading":
        heading_level = max(1, min(6, 1 + heading_shift))
    if heading_level:
        return ("#" * heading_level + " " + text.strip(), "heading", None)
    is_bullet = "listbullet" in norm
    is_number = "listnumber" in norm
    if num_id is not None and num_id != "0":
        return (text, "list", ("num", num_id, ilvl))
    if is_bullet:
        return (text, "list", ("bullet", None, ilvl))
    if is_number:
        return (text, "list", ("number", style.lower(), ilvl))
    # Literal bullet pasted as text.
    stripped = text.lstrip()
    if stripped[:2] in ("\u2022 ", "\u2023 ", "\u25cf "):
        return (stripped[2:], "list", ("bullet", None, 0))
    return (text, "normal", None)


def docx_numbering_formats(zf):
    """Map numId -> level-0 number format ('bullet' or 'decimal')."""
    data = zip_read(zf, "word/numbering.xml")
    if data is None:
        return {}
    root = parse_xml(data, "word/numbering.xml")
    abstract = {}
    for node in root:
        if lname(node.tag) == "abstractNum":
            aid = attrs(node, "abstractNumId")
            fmt = "decimal"
            for lvl in direct_children(node, "lvl"):
                ilvl = attrs(lvl, "ilvl")
                if ilvl in (None, "0"):
                    nf = first_child(lvl, "numFmt")
                    if nf is not None and attrs(nf, "val"):
                        fmt = attrs(nf, "val")
                    break
            if aid is not None:
                abstract[aid] = fmt
    out = {}
    for node in root:
        if lname(node.tag) == "num":
            nid = attrs(node, "numId")
            aid_el = first_child(node, "abstractNumId")
            aid = attrs(aid_el, "val") if aid_el is not None else None
            if nid is not None and aid in abstract:
                out[nid] = abstract[aid]
    return out


def emit_docx_blocks(zf, body, blocks, state):
    numfmt = docx_numbering_formats(zf)
    counters = {}
    # If the document uses the "Title" style, shift HeadingN down one level so
    # the title is the only H1 and section headings nest underneath it.
    has_title = False
    for node in body.iter():
        if lname(node.tag) == "p":
            ppr = first_child(node, "pPr")
            pstyle = first_child(ppr, "pStyle") if ppr is not None else None
            if pstyle is not None and (attrs(pstyle, "val") or "").lower() == "title":
                has_title = True
                break
    heading_shift = 1 if has_title else 0
    pending_list = []
    pending_key = [None]

    def flush_list():
        if pending_list:
            blocks.append("\n".join(pending_list))
            del pending_list[:]
        pending_key[0] = None

    def add_paragraph(p):
        info = docx_paragraph_info(p, heading_shift)
        if info is None:
            return
        text, kind, extra = info
        if kind == "heading":
            flush_list()
            blocks.append(text)
            counters.clear()
            return
        if kind == "list":
            list_kind, key, ilvl = extra
            indent = "  " * max(0, min(ilvl, 8))
            ordered = False
            if list_kind == "number":
                ordered = True
            elif list_kind == "num":
                fmt = numfmt.get(key, "decimal")
                ordered = fmt != "bullet"
            group = (
                "ordered" if ordered else "bullet",
                key if list_kind == "num" else None,
            )
            if pending_key[0] is not None and pending_key[0] != group:
                flush_list()
            pending_key[0] = group
            if ordered:
                ckey = (list_kind, key)
                n = counters.get(ckey, 0) + 1
                counters[ckey] = n
                pending_list.append("{}{}. {}".format(indent, n, text))
            else:
                pending_list.append("{}- {}".format(indent, text))
            return
        flush_list()
        counters.clear()
        blocks.append(text)

    def add_table(tbl):
        flush_list()
        rows = []
        for tr in direct_children(tbl, "tr"):
            cells = []
            for tc in direct_children(tr, "tc"):
                parts = []
                for child in tc:
                    name = lname(child.tag)
                    if name == "p":
                        txt = docx_paragraph_text(child).strip()
                        if txt:
                            parts.append(txt)
                    elif name == "tbl":
                        # Nested table: flatten its cell text into this cell.
                        for tr2 in direct_children(child, "tr"):
                            vals = []
                            for tc2 in direct_children(tr2, "tc"):
                                sub = []
                                for p2 in direct_children(tc2, "p"):
                                    t2 = docx_paragraph_text(p2).strip()
                                    if t2:
                                        sub.append(t2)
                                vals.append(" ".join(sub))
                            if any(v.strip() for v in vals):
                                parts.append(" ".join(v for v in vals if v))
                cells.append("\n".join(parts))
            if cells:
                rows.append(cells)
        table = render_table(rows, state)
        if table:
            blocks.append(table)

    def walk(container):
        for child in container:
            name = lname(child.tag)
            if name == "p":
                add_paragraph(child)
            elif name == "tbl":
                add_table(child)
            elif name in ("sdt", "sdtContent", "customXml", "ins", "smartTag", "moveTo", "txbxContent"):
                walk(child)

    walk(body)
    flush_list()


def extract_docx(zf):
    data = zip_read(zf, "word/document.xml")
    if data is None:
        raise ExtractError("not a valid DOCX file (missing word/document.xml)")
    root = parse_xml(data, "word/document.xml")
    body = first_child(root, "body")
    if body is None:
        raise ExtractError("not a valid DOCX file (missing document body)")
    state = State()
    blocks = []
    emit_docx_blocks(zf, body, blocks, state)
    return finalize(blocks, state)


# ------------------------------------------------------------------- XLSX

def col_index(ref):
    if not ref:
        return 0
    letters = ""
    for ch in ref:
        if ch.isalpha():
            letters += ch.upper()
        else:
            break
    if not letters:
        return 0
    value = 0
    for ch in letters:
        value = value * 26 + (ord(ch) - 64)
    return max(0, value - 1)


def xlsx_shared_strings(zf):
    data = zip_read(zf, "xl/sharedStrings.xml")
    if data is None:
        return []
    root = parse_xml(data, "xl/sharedStrings.xml")
    out = []
    for si in direct_children(root, "si"):
        parts = []
        for node in si.iter():
            if lname(node.tag) == "t" and node.text:
                parts.append(node.text)
        out.append("".join(parts))
    return out


def xlsx_sheet_paths(zf, root):
    """Return [(sheet_name, zip_path)] in workbook order."""
    rels = {}
    rel_data = zip_read(zf, "xl/_rels/workbook.xml.rels")
    if rel_data is not None:
        rel_root = parse_xml(rel_data, "xl/_rels/workbook.xml.rels")
        for rel in rel_root:
            rid = attrs(rel, "Id")
            target = attrs(rel, "Target")
            if rid and target:
                rels[rid] = target
    sheets_el = first_child(root, "sheets")
    out = []
    for i, sheet in enumerate(direct_children(sheets_el, "sheet")):
        name = attrs(sheet, "name") or "Sheet {}".format(i + 1)
        rid = attrs(sheet, "id")
        target = rels.get(rid) if rid else None
        path = None
        if target:
            if target.startswith("/"):
                path = target.lstrip("/")
            else:
                path = posixpath.normpath(posixpath.join("xl", target))
        if path is None:
            path = "xl/worksheets/sheet{}.xml".format(i + 1)
        out.append((name, path))
    return out


def xlsx_cell_value(cell, shared, state):
    ctype = attrs(cell, "t") or "n"
    v_el = first_child(cell, "v")
    v_text = v_el.text if v_el is not None and v_el.text else ""
    if ctype == "inlineStr":
        is_el = first_child(cell, "is")
        if is_el is None:
            return ""
        parts = []
        for node in is_el.iter():
            if lname(node.tag) == "t" and node.text:
                parts.append(node.text)
        return "".join(parts)
    if ctype == "s":
        try:
            idx = int(v_text)
        except ValueError:
            return ""
        return shared[idx] if 0 <= idx < len(shared) else ""
    if ctype == "b":
        return "TRUE" if v_text.strip() == "1" else "FALSE"
    if ctype == "str":
        return v_text
    if ctype == "e":
        return v_text or "#ERROR"
    # Numeric (or unknown): cached value, else show the formula source.
    if v_text:
        return v_text
    f_el = first_child(cell, "f")
    if f_el is not None and f_el.text:
        return "=" + f_el.text
    return ""


def extract_xlsx(zf):
    data = zip_read(zf, "xl/workbook.xml")
    if data is None:
        raise ExtractError("not a valid XLSX file (missing xl/workbook.xml)")
    root = parse_xml(data, "xl/workbook.xml")
    shared = xlsx_shared_strings(zf)
    sheets = xlsx_sheet_paths(zf, root)
    if not sheets:
        names = sorted(
            n for n in zf.namelist() if re.match(r"xl/worksheets/sheet\d+\.xml$", n)
        )
        sheets = [("Sheet {}".format(i + 1), n) for i, n in enumerate(names)]
    state = State()
    blocks = []
    for name, path in sheets:
        sheet_data = zip_read(zf, path)
        if sheet_data is None:
            blocks.append("## {}\n\n_Sheet data is not available._".format(name))
            continue
        sheet_root = parse_xml(sheet_data, path)
        sheet_data_el = first_child(sheet_root, "sheetData")
        rows = []
        max_collect = state.rows_left + 2  # header + budget + one row to prove truncation
        if sheet_data_el is not None:
            for row_el in direct_children(sheet_data_el, "row"):
                cells = []
                for cell in direct_children(row_el, "c"):
                    ref = attrs(cell, "r")
                    if ref:
                        idx = col_index(ref)
                        if idx >= MAX_COLS:
                            state.notes.add("cols")
                            continue
                    else:
                        idx = len(cells)
                    if idx >= MAX_COLS:
                        state.notes.add("cols")
                        continue
                    while len(cells) <= idx:
                        cells.append("")
                    cells[idx] = xlsx_cell_value(cell, shared, state)
                if not any(c.strip() for c in cells):
                    continue
                rows.append(cells)
                if len(rows) >= max_collect:
                    break
        if not rows:
            blocks.append("## {}\n\n_Empty sheet._".format(name))
            continue
        table = render_table(rows, state)
        if table:
            blocks.append("## {}\n\n{}".format(name, table))
        else:
            blocks.append("## {}\n\n_Empty sheet._".format(name))
    return finalize(blocks, state)


# ------------------------------------------------------------------- PPTX

def pptx_paragraph_info(p):
    ppr = first_child(p, "pPr")
    lvl = 0
    bullet = None  # None = inherit, True = forced, False = forced none
    if ppr is not None:
        raw_lvl = attrs(ppr, "lvl")
        if raw_lvl:
            try:
                lvl = max(0, int(raw_lvl))
            except ValueError:
                lvl = 0
        if first_child(ppr, "buNone") is not None:
            bullet = False
        elif (
            first_child(ppr, "buChar") is not None
            or first_child(ppr, "buAutoNum") is not None
            or first_child(ppr, "buBlip") is not None
        ):
            bullet = True
    parts = []
    for child in p:
        name = lname(child.tag)
        if name == "r":
            for rc in child:
                if lname(rc.tag) == "t" and rc.text:
                    parts.append(rc.text)
        elif name == "br":
            parts.append("\n")
        elif name == "fld":
            for rc in child:
                if lname(rc.tag) == "t" and rc.text:
                    parts.append(rc.text)
    text = "".join(parts).strip()
    if not text:
        return None
    return (text, lvl, bullet)


def pptx_tbl_rows(tbl):
    rows = []
    for tr in direct_children(tbl, "tr"):
        cells = []
        for tc in direct_children(tr, "tc"):
            parts = []
            for p in tc.iter():
                if lname(p.tag) == "p":
                    txt = "".join(
                        node.text
                        for node in p.iter()
                        if lname(node.tag) == "t" and node.text
                    )
                    if txt.strip():
                        parts.append(txt.strip())
            cells.append("\n".join(parts))
        if cells:
            rows.append(cells)
    return rows


def pptx_shape_paragraphs(sp):
    body = first_child(sp, "txBody")
    if body is None:
        return []
    out = []
    for p in direct_children(body, "p"):
        info = pptx_paragraph_info(p)
        if info is not None:
            out.append(info)
    return out


def pptx_placeholder_type(sp):
    """Return the placeholder type ('title', 'ctrTitle', 'subTitle', 'body', 'obj',
    ...) or None for plain shapes/text boxes."""
    nv = first_child(sp, "nvSpPr")
    if nv is None:
        return None
    nvpr = first_child(nv, "nvPr")
    if nvpr is None:
        return None
    ph = first_child(nvpr, "ph")
    if ph is None:
        return None
    ptype = attrs(ph, "type")
    if ptype:
        return ptype
    return "obj"


def extract_pptx(zf):
    data = zip_read(zf, "ppt/presentation.xml")
    if data is None:
        raise ExtractError("not a valid PPTX file (missing ppt/presentation.xml)")
    pres = parse_xml(data, "ppt/presentation.xml")
    rels = {}
    rel_data = zip_read(zf, "ppt/_rels/presentation.xml.rels")
    if rel_data is not None:
        rel_root = parse_xml(rel_data, "ppt/_rels/presentation.xml.rels")
        for rel in rel_root:
            rid = attrs(rel, "Id")
            target = attrs(rel, "Target")
            if rid and target:
                if target.startswith("/"):
                    rels[rid] = target.lstrip("/")
                else:
                    rels[rid] = posixpath.normpath(posixpath.join("ppt", target))
    slide_paths = []
    sld_list = first_child(pres, "sldIdLst")
    for sld in direct_children(sld_list, "sldId"):
        rid = attrs(sld, "id")
        target = rels.get(rid) if rid else None
        if target:
            slide_paths.append(target)
    if not slide_paths:
        names = [n for n in zf.namelist() if re.match(r"ppt/slides/slide\d+\.xml$", n)]
        names.sort(key=lambda n: int(re.search(r"(\d+)\.xml$", n).group(1)))
        slide_paths = names
    if not slide_paths:
        raise ExtractError("not a valid PPTX file (no slides found)")
    state = State()
    blocks = []
    if len(slide_paths) > MAX_SLIDES:
        state.notes.add("slides")
    for index, path in enumerate(slide_paths[:MAX_SLIDES], 1):
        slide_data = zip_read(zf, path)
        if slide_data is None:
            blocks.append("## Slide {}\n\n_Slide data is not available._".format(index))
            continue
        root = parse_xml(slide_data, path)
        title_parts = []
        entries = []  # [ptype, [(text, lvl, bullet), ...]] for non-title shapes
        for node in root.iter():
            if lname(node.tag) != "sp":
                continue
            ptype = pptx_placeholder_type(node)
            paras = pptx_shape_paragraphs(node)
            if not paras:
                continue
            if ptype in ("title", "ctrTitle"):
                for text, _lvl, _bullet in paras:
                    title_parts.append(text.replace("\n", " "))
            else:
                entries.append([ptype, paras])
        title = " ".join(t for t in title_parts if t.strip()).strip()
        # Shape-less title heuristic: a short, non-bulleted first paragraph of a
        # plain text box becomes the slide title.
        if not title:
            for entry in entries:
                ptype, paras = entry
                first_text, first_lvl, first_bullet = paras[0]
                if (
                    first_bullet is not True
                    and first_lvl == 0
                    and "\n" not in first_text
                    and len(first_text) <= 120
                    and ptype in (None, "title", "ctrTitle")
                ):
                    title = first_text
                    entry[1] = paras[1:]
                    break
        heading = "## Slide {}".format(index)
        if title:
            heading += ": {}".format(title)
        blocks.append(heading)
        body_blocks = []
        bullet_lines = []
        plain_paras = []

        def flush_bullets():
            if bullet_lines:
                body_blocks.append("\n".join(bullet_lines))
                del bullet_lines[:]

        def flush_plain():
            if plain_paras:
                body_blocks.append("\n\n".join(plain_paras))
                del plain_paras[:]

        for ptype, paras in entries:
            default_bullet = ptype in (
                "body", "obj", "chart", "tbl", "pic", "dgm", "clipArt", "media", "graphic",
            )
            for text, lvl, bullet in paras:
                use_bullet = default_bullet if bullet is None else bullet
                if use_bullet:
                    flush_plain()
                    indent = "  " * min(lvl, 8)
                    bullet_lines.append("{}- {}".format(indent, text.replace("\n", " ")))
                else:
                    flush_bullets()
                    plain_paras.append(text)
        flush_bullets()
        flush_plain()
        blocks.extend(body_blocks)
        for node in root.iter():
            if lname(node.tag) == "tbl":
                rows = pptx_tbl_rows(node)
                table = render_table(rows, state)
                if table:
                    blocks.append(table)
    return finalize(blocks, state)


# -------------------------------------------------------------------- ODF

def odf_text(el):
    """Collect visible text from an ODF element (text:p / text:h / table cell)."""
    parts = []

    def rec(node):
        if node.text:
            parts.append(node.text)
        for child in node:
            name = lname(child.tag)
            if name == "s":
                try:
                    count = int(attrs(child, "c") or "1")
                except ValueError:
                    count = 1
                parts.append(" " * max(1, min(count, 64)))
            elif name == "tab":
                parts.append("\t")
            elif name == "line-break":
                parts.append("\n")
            elif name == "note":
                pass  # skip footnote/endnote bodies
            elif name in ("annotation", "annotation-end", "bookmark", "bookmark-start", "bookmark-end", "change-start", "change-end"):
                pass
            else:
                rec(child)
            if child.tail:
                parts.append(child.tail)

    rec(el)
    return "".join(parts)


def odf_cell_text(cell):
    parts = []
    for node in cell.iter():
        name = lname(node.tag)
        if name == "p":
            txt = odf_text(node).strip()
            if txt:
                parts.append(txt)
    return "\n".join(parts)


def odf_rows(table_el, state):
    """Extract rows from an ODF table (table:table), honouring repeated cells/rows."""
    rows = []
    for row_el in direct_children(table_el, "table-row"):
        try:
            row_repeat = int(attrs(row_el, "number-rows-repeated") or "1")
        except ValueError:
            row_repeat = 1
        row_repeat = max(1, row_repeat)
        cells = []
        for cell_el in row_el:
            cname = lname(cell_el.tag)
            if cname not in ("table-cell", "covered-table-cell"):
                continue
            try:
                col_repeat = int(attrs(cell_el, "number-columns-repeated") or "1")
            except ValueError:
                col_repeat = 1
            col_repeat = max(1, col_repeat)
            text = odf_cell_text(cell_el)
            remaining = MAX_COLS - len(cells)
            if remaining <= 0:
                if text.strip() or col_repeat > 1:
                    state.notes.add("cols")
                continue
            take = min(col_repeat, remaining)
            if col_repeat > remaining:
                state.notes.add("cols")
            for _ in range(take):
                cells.append(text)
        if not any(c.strip() for c in cells):
            # Skip blank rows entirely (they are usually padding).
            continue
        for _ in range(row_repeat):
            rows.append(list(cells))
            if len(rows) >= state.rows_left + 2:
                break
        if len(rows) >= state.rows_left + 2:
            break
    return rows


def extract_odt(zf):
    data = zip_read(zf, "content.xml")
    if data is None:
        raise ExtractError("not a valid ODT file (missing content.xml)")
    root = parse_xml(data, "content.xml")
    body = find_descendant(root, "body")
    if body is None:
        body = root
    state = State()
    blocks = []

    def emit_list(el, depth, out):
        for item in direct_children(el, "list-item"):
            for child in item:
                name = lname(child.tag)
                if name in ("p", "h"):
                    txt = odf_text(child).strip()
                    if txt:
                        out.append("{}- {}".format("  " * depth, txt.replace("\n", " ")))
                elif name == "list":
                    emit_list(child, depth + 1, out)

    def add_list(el, depth=0):
        lines = []
        emit_list(el, depth, lines)
        if lines:
            blocks.append("\n".join(lines))

    def walk(el):
        for child in el:
            name = lname(child.tag)
            if name == "h":
                txt = odf_text(child).strip()
                if txt:
                    try:
                        level = int(attrs(child, "outline-level") or "1")
                    except ValueError:
                        level = 1
                    blocks.append("#" * max(1, min(6, level)) + " " + txt.replace("\n", " "))
            elif name == "p":
                txt = odf_text(child).strip("\n")
                if txt.strip():
                    blocks.append(txt)
            elif name == "list":
                add_list(child)
            elif name == "table":
                rows = odf_rows(child, state)
                table = render_table(rows, state)
                if table:
                    blocks.append(table)
            elif name in ("tracked-changes", "sequence-decls", "variable-decls", "forms", "annotations"):
                continue
            else:
                walk(child)

    walk(body)
    return finalize(blocks, state)


def extract_ods(zf):
    data = zip_read(zf, "content.xml")
    if data is None:
        raise ExtractError("not a valid ODS file (missing content.xml)")
    root = parse_xml(data, "content.xml")
    table_root = find_descendant(root, "spreadsheet")
    if table_root is None:
        table_root = root
    state = State()
    blocks = []
    for table_el in direct_children(table_root, "table"):
        name = attrs(table_el, "name") or "Sheet"
        rows = odf_rows(table_el, state)
        if not rows:
            blocks.append("## {}\n\n_Empty sheet._".format(name))
            continue
        table = render_table(rows, state)
        if table:
            blocks.append("## {}\n\n{}".format(name, table))
        else:
            blocks.append("## {}\n\n_Empty sheet._".format(name))
    if not blocks:
        blocks.append("_No sheets were found in this spreadsheet._")
    return finalize(blocks, state)


def extract_odp(zf):
    data = zip_read(zf, "content.xml")
    if data is None:
        raise ExtractError("not a valid ODP file (missing content.xml)")
    root = parse_xml(data, "content.xml")
    state = State()
    blocks = []
    pages = [n for n in root.iter() if lname(n.tag) == "page"]
    if len(pages) > MAX_SLIDES:
        state.notes.add("slides")
    for index, page in enumerate(pages[:MAX_SLIDES], 1):
        page_name = attrs(page, "name") or ""
        title_parts = []
        body_blocks = []
        bullet_lines = []
        plain_paras = []

        def flush_bullets():
            if bullet_lines:
                body_blocks.append("\n".join(bullet_lines))
                del bullet_lines[:]

        def flush_plain():
            if plain_paras:
                body_blocks.append("\n\n".join(plain_paras))
                del plain_paras[:]

        def walk_frame(el, frame_class):
            for child in el:
                name = lname(child.tag)
                if name == "frame":
                    walk_frame(child, attrs(child, "class") or "")
                elif name in ("g",):
                    walk_frame(child, frame_class)
                elif name == "text-box":
                    for p in direct_children(child, "p"):
                        txt = odf_text(p).strip()
                        if not txt:
                            continue
                        if frame_class == "title":
                            title_parts.append(txt.replace("\n", " "))
                        elif frame_class == "outline":
                            flush_plain()
                            bullet_lines.append("- " + txt.replace("\n", " "))
                        elif frame_class == "notes":
                            continue
                        else:
                            flush_bullets()
                            plain_paras.append(txt)
                elif name == "table":
                    rows = odf_rows(child, state)
                    table = render_table(rows, state)
                    if table:
                        flush_bullets()
                        flush_plain()
                        body_blocks.append(table)

        for child in page:
            name = lname(child.tag)
            if name == "frame":
                walk_frame(child, attrs(child, "class") or "")
            elif name == "g":
                walk_frame(child, "")
            elif name == "table":
                rows = odf_rows(child, state)
                table = render_table(rows, state)
                if table:
                    body_blocks.append(table)
        flush_bullets()
        flush_plain()
        title = " ".join(t for t in title_parts if t.strip()).strip()
        heading = "## Slide {}".format(index)
        if title:
            heading += ": {}".format(title)
        blocks.append(heading)
        blocks.extend(body_blocks)
    if not pages:
        blocks.append("_No slides were found in this presentation._")
    return finalize(blocks, state)


# -------------------------------------------------------------------- RTF

RTF_IGNORE_DESTS = {
    "fonttbl", "colortbl", "stylesheet", "info", "pict", "object", "objdata",
    "header", "headerl", "headerr", "headerf", "footer", "footerl", "footerr",
    "footerf", "listtable", "listoverridetable", "revtbl", "rsidtbl",
    "generator", "themedata", "colorschememapping", "datastore",
    "latentstyles", "xmlnstbl", "fldinst", "pntext", "pn", "pntxta", "pntxtb",
    "shp", "shpinst", "shprslt", "nonshppict",
}


def rtf_to_text(raw):
    text = raw.decode("latin-1")
    out = []
    stack = []
    ignored = False
    uc = 1
    pending_skip = 0
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == "{":
            stack.append((ignored, uc))
            i += 1
            if text.startswith("\\*", i):
                ignored = True
            else:
                m = re.match(r"\\([a-zA-Z]+)", text[i: i + 48])
                if m and m.group(1) in RTF_IGNORE_DESTS:
                    ignored = True
            continue
        if c == "}":
            if stack:
                ignored, uc = stack.pop()
            pending_skip = 0
            i += 1
            continue
        if c == "\\":
            nxt = text[i + 1] if i + 1 < n else ""
            if nxt == "'":
                hexs = text[i + 2: i + 4]
                try:
                    ch = chr(int(hexs, 16))
                except ValueError:
                    ch = ""
                if not ignored and ch:
                    if pending_skip > 0:
                        pending_skip -= 1
                    else:
                        out.append(ch)
                i += 4
                continue
            if nxt in "\\{}":
                if not ignored:
                    if pending_skip > 0:
                        pending_skip -= 1
                    else:
                        out.append(nxt)
                i += 2
                continue
            m = re.match(r"\\([a-zA-Z]+)(-?\d+)? ?", text[i:])
            if m:
                word = m.group(1)
                arg = m.group(2)
                i += m.end()
                if word == "uc" and arg is not None:
                    try:
                        uc = max(0, min(4, int(arg)))
                    except ValueError:
                        uc = 1
                    continue
                if word == "u" and arg is not None:
                    try:
                        code = int(arg)
                    except ValueError:
                        code = 63
                    if code < 0:
                        code += 65536
                    if not ignored and 0 < code < 0x110000 and not (0xD800 <= code <= 0xDFFF):
                        out.append(chr(code))
                    pending_skip = uc
                    continue
                if not ignored:
                    if word in ("par", "line", "sect", "page", "row"):
                        out.append("\n")
                    elif word == "tab":
                        out.append("\t")
                    elif word == "emdash":
                        out.append("\u2014")
                    elif word == "endash":
                        out.append("\u2013")
                    elif word == "bullet":
                        out.append("\u2022 ")
                    elif word == "lquote":
                        out.append("\u2018")
                    elif word == "rquote":
                        out.append("\u2019")
                    elif word == "ldblquote":
                        out.append("\u201c")
                    elif word == "rdblquote":
                        out.append("\u201d")
                pending_skip = 0
                continue
            sym = text[i + 1: i + 2]
            if sym == "~" and not ignored:
                out.append(" ")
            elif sym == "_" and not ignored:
                out.append("-")
            i += 2
            continue
        if c in "\r\n":
            i += 1
            continue
        if not ignored:
            if pending_skip > 0:
                pending_skip -= 1
            else:
                out.append(c)
        i += 1
    raw_out = "".join(out)
    raw_out = raw_out.replace("\u00a0", " ")
    raw_out = raw_out.replace("\r\n", "\n").replace("\r", "\n")
    lines = []
    for line in raw_out.split("\n"):
        line = re.sub(r"[ \t]+", " ", line).strip()
        if line:
            lines.append(line)
    # Collapse consecutive duplicate blank separators; join paragraphs with
    # blank lines for a readable Markdown document.
    # Bullet lines form a tight list; other paragraphs are separated by blank lines.
    blocks = []
    for line in lines:
        is_bullet = line.startswith("\u2022 ") or line.startswith("- ")
        if blocks and is_bullet and blocks[-1].split("\n")[-1].startswith(("\u2022 ", "- ")):
            blocks[-1] += "\n" + line
        else:
            blocks.append(line)
    return "\n\n".join(b for b in blocks if b)


# -------------------------------------------------------------------- main

def read_rtf(path):
    try:
        with open(path, "rb") as handle:
            raw = handle.read(4 * 1024 * 1024)
    except OSError as exc:
        raise ExtractError("cannot open file: {}".format(exc))
    if not raw.lstrip().startswith(b"{\\rtf"):
        raise ExtractError("not a valid RTF file (missing {\\rtf header)")
    text = rtf_to_text(raw)
    if not text.strip():
        return "_No extractable text was found in this document._"
    if len(text) > MAX_CHARS:
        reserve = 160
        cut = max(0, MAX_CHARS - reserve)
        piece = text[:cut]
        nl = piece.rfind("\n")
        if nl > cut // 2:
            piece = piece[:nl]
        text = piece.rstrip() + "\n\n_(Output truncated: this document exceeds the {} character preview limit.)_".format(MAX_CHARS)
        if len(text) > MAX_CHARS:
            text = text[:MAX_CHARS]
    return text


def run(mode, path):
    if mode == "rtf":
        return read_rtf(path)
    zf = open_zip(path)
    try:
        if mode == "docx":
            return extract_docx(zf)
        if mode == "xlsx":
            return extract_xlsx(zf)
        if mode == "pptx":
            return extract_pptx(zf)
        if mode == "odt":
            return extract_odt(zf)
        if mode == "ods":
            return extract_ods(zf)
        if mode == "odp":
            return extract_odp(zf)
        raise ExtractError("unsupported format: {}".format(mode))
    finally:
        zf.close()


def main():
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass
    if len(sys.argv) < 3:
        sys.stderr.write("xyrion-office: usage: office_extract.py <mode> <path>\n")
        return 2
    mode = sys.argv[1].strip().lower()
    path = sys.argv[2]
    try:
        out = run(mode, path)
    except ExtractError as exc:
        sys.stderr.write("xyrion-office: {}\n".format(exc))
        return 2
    except (zipfile.BadZipFile, KeyError) as exc:
        sys.stderr.write("xyrion-office: not a valid {} file (corrupt or incomplete archive: {})\n".format(mode.upper(), exc))
        return 2
    except Exception as exc:  # noqa: BLE001 - never dump a traceback at the user
        sys.stderr.write("xyrion-office: could not extract text ({}: {})\n".format(type(exc).__name__, exc))
        return 2
    sys.stdout.write(out)
    if not out.endswith("\n"):
        sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
"#####;

// ───────────────────────────── tests ────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TOOL_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xyrion-media-docs-office-{}-{label}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
        fn cache(&self) -> PathBuf {
            self.path.join("cache")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    // ---- tiny ZIP writer (stored entries) so fixtures need no external tool ----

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

    fn build_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = crc32(data);
            let offset = out.len() as u32;
            // Local file header.
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            // Central directory record.
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // stored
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
        build_zip(&owned)
    }

    // ---- fixtures (valid OOXML / ODF / RTF, handcrafted but realistic) ----

    const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    const S_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
    const P_NS: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
    const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    fn docx_fixture() -> Vec<u8> {
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W_NS}"><w:body>
<w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Quarterly Report</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Overview</w:t></w:r></w:p>
<w:p><w:r><w:t xml:space="preserve">This is a </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>bold</w:t></w:r><w:r><w:t xml:space="preserve"> and </w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>italic</w:t></w:r><w:r><w:t xml:space="preserve"> phrase.</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Key points</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="ListBullet"/></w:pPr><w:r><w:t>First bullet</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="ListBullet"/></w:pPr><w:r><w:t>Second bullet</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>Step one</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>Step two</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>Numbered bullet via numPr</w:t></w:r></w:p>
<w:tbl><w:tblPr/><w:tr><w:tc><w:p><w:r><w:t>Product</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Units</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Widget | Pro</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>120</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Gadget</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>45</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t>Closing note: café — 日本語, with a | pipe in text.</w:t></w:r></w:p>
</w:body></w:document>"#
        );
        let numbering = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:numbering xmlns:w="{W_NS}">
<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum>
<w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
<w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("word/document.xml", &document),
            ("word/numbering.xml", &numbering),
        ])
    }

    fn xlsx_fixture() -> Vec<u8> {
        let workbook = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="{S_NS}" xmlns:r="{R_NS}"><sheets>
<sheet name="Sales" sheetId="1" r:id="rId1"/>
<sheet name="Summary" sheetId="2" r:id="rId2"/>
</sheets></workbook>"#
        );
        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/sheet2.xml"/>
</Relationships>"#;
        let shared = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="{S_NS}" count="5" uniqueCount="5">
<si><t>Region</t></si><si><t>Q1</t></si><si><t>Q2</t></si><si><t>North</t></si><si><t>South</t></si>
</sst>"#
        );
        let sheet1 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="{S_NS}"><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c></row>
<row r="2"><c r="A2" t="s"><v>3</v></c><c r="B2"><v>10</v></c><c r="C2"><f>B2*2</f><v>20</v></c></row>
<row r="3"><c r="A3" t="s"><v>4</v></c><c r="C3" t="inlineStr"><is><t>inline text</t></is></c></row>
<row r="5"><c r="B5" t="b"><v>1</v></c><c r="C5" t="e"><v>#DIV/0!</v></c></row>
</sheetData></worksheet>"#
        );
        let sheet2 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="{S_NS}"><sheetData>
<row r="1"><c r="A1" t="str"><v>Metric</v></c><c r="B1" t="str"><v>Value</v></c></row>
<row r="2"><c r="A2" t="inlineStr"><is><t>Total</t></is></c><c r="B2"><f>SUM(1,2)</f></c></row>
</sheetData></worksheet>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("xl/workbook.xml", &workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", &shared),
            ("xl/worksheets/sheet1.xml", &sheet1),
            ("xl/worksheets/sheet2.xml", &sheet2),
        ])
    }

    fn pptx_fixture() -> Vec<u8> {
        let presentation = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:sldIdLst>
<p:sldId id="256" r:id="rId7"/><p:sldId id="257" r:id="rId8"/><p:sldId id="258" r:id="rId9"/><p:sldId id="259" r:id="rId10"/>
</p:sldIdLst></p:presentation>"#
        );
        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId7" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
<Relationship Id="rId8" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
<Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide3.xml"/>
<Relationship Id="rId10" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide4.xml"/>
</Relationships>"#;
        let slide1 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Media Preview Deck</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Subtitle 2"/><p:cNvSpPr/><p:nvPr><p:ph type="subTitle" idx="1"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Xyrion team · 2026</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#
        );
        let slide2 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Agenda</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content Placeholder 2"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/>
<a:p><a:r><a:t>Images and wallpapers</a:t></a:r></a:p>
<a:p><a:pPr/><a:r><a:t>PDF documents</a:t></a:r></a:p>
<a:p><a:pPr lvl="1"/><a:r><a:t>Nested detail</a:t></a:r></a:p>
<a:p><a:pPr/><a:r><a:t>Office documents</a:t></a:r></a:p>
</p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#
        );
        let slide3 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Metrics</a:t></a:r></a:p></p:txBody></p:sp>
<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="3" name="Table 2"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tblPr/><a:tblGrid/>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>Area</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Before</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc></a:tr>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>Images</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc><a:tc><a:txBody><a:p><a:r><a:t>2s</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc></a:tr>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>PDF</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc><a:tc><a:txBody><a:p><a:r><a:t>0.5s</a:t></a:r></a:p></a:txBody><a:tcPr/></a:tc></a:tr>
</a:tbl></a:graphicData></a:graphic></p:graphicFrame>
</p:spTree></p:cSld></p:sld>"#
        );
        let slide4 = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="TextBox 1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Text box headline</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="TextBox 2"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Plain paragraph in a box</a:t></a:r></a:p><a:p><a:r><a:t>Another plain paragraph</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("ppt/presentation.xml", &presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", &slide1),
            ("ppt/slides/slide2.xml", &slide2),
            ("ppt/slides/slide3.xml", &slide3),
            ("ppt/slides/slide4.xml", &slide4),
        ])
    }

    fn odf_fixture(kind: &str) -> Vec<u8> {
        let (mime, content) = match kind {
            "odt" => (
                "application/vnd.oasis.opendocument.text",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" office:version="1.3"><office:body><office:text>
<text:h text:outline-level="1">ODT Report Title</text:h>
<text:p>Hello <text:span>world</text:span> with<text:s text:c="2"/>spaces.</text:p>
<text:list><text:list-item><text:p>Bullet one</text:p></text:list-item><text:list-item><text:p>Bullet two</text:p></text:list-item></text:list>
<table:table table:name="T1"><table:table-row><table:table-cell><text:p>H1</text:p></table:table-cell><table:table-cell><text:p>H2</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>
</office:text></office:body></office:document-content>"#,
            ),
            "ods" => (
                "application/vnd.oasis.opendocument.spreadsheet",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" office:version="1.3"><office:body><office:spreadsheet>
<table:table table:name="Sheet One">
<table:table-row><table:table-cell office:value-type="string"><text:p>Name</text:p></table:table-cell><table:table-cell office:value-type="string"><text:p>Count</text:p></table:table-cell></table:table-row>
<table:table-row><table:table-cell office:value-type="string"><text:p>Alpha</text:p></table:table-cell><table:table-cell office:value-type="float" office:value="42"><text:p>42</text:p></table:table-cell></table:table-row>
<table:table-row><table:table-cell office:value-type="string"><text:p>Beta</text:p></table:table-cell><table:table-cell office:value-type="float" office:value="7"><text:p>7</text:p></table:table-cell></table:table-row>
</table:table>
<table:table table:name="Second"><table:table-row><table:table-cell><text:p>X</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell><text:p>1</text:p></table:table-cell></table:table-row></table:table>
</office:spreadsheet></office:body></office:document-content>"#,
            ),
            "odp" => (
                "application/vnd.oasis.opendocument.presentation",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" office:version="1.3"><office:body><office:presentation>
<draw:page draw:name="Slide 1">
<draw:frame presentation:class="title"><draw:text-box><text:p>ODP Deck Title</text:p></draw:text-box></draw:frame>
<draw:frame presentation:class="subtitle"><draw:text-box><text:p>Subtitle line</text:p></draw:text-box></draw:frame>
</draw:page>
<draw:page draw:name="Slide 2">
<draw:frame presentation:class="title"><draw:text-box><text:p>Points</text:p></draw:text-box></draw:frame>
<draw:frame presentation:class="outline"><draw:text-box><text:p>First point</text:p><text:p>Second point</text:p></draw:text-box></draw:frame>
<draw:frame presentation:class="notes"><draw:text-box><text:p>Speaker note should be hidden</text:p></draw:text-box></draw:frame>
</draw:page>
</office:presentation></office:body></office:document-content>"#,
            ),
            _ => unreachable!(),
        };
        build_zip(&[
            ("mimetype", mime.as_bytes().to_vec()),
            ("content.xml", content.as_bytes().to_vec()),
        ])
    }

    fn rtf_fixture() -> Vec<u8> {
        let rtf = r"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}
{\*\generator XyrionTest;}
\pard\b Quarterly RTF Report\b0\par
\par
This is \b bold\b0  and \i italic\i0  with a bullet:\par
\bullet First bullet\par
\bullet Second bullet\par
Unicode: caf\'e9 and \u8220?quoted\u8221?.\par
{\pict\pngblip 89504e47}\par
Final paragraph.\par
}";
        rtf.as_bytes().to_vec()
    }

    /// OLE compound-file stand-in: magic + padding + UTF-16LE stream names so
    /// content sniffing can identify legacy Office formats.
    fn ole_fixture(streams: &[&str]) -> Vec<u8> {
        let mut bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        bytes.extend_from_slice(&[0u8; 512]);
        for stream in streams {
            bytes.extend_from_slice(&utf16le(stream));
            bytes.extend_from_slice(&[0u8; 64]);
        }
        bytes
    }

    /// ZIP (stored) with a header row + `rows` data rows of `cols` inline
    /// strings for XLSX cap tests. Header cells are `C1..Cn`; data row `r`
    /// (2-based) has values `r*100 + c` (so row 2 starts at 200).
    fn xlsx_many_rows_fixture(rows: usize, cols: usize) -> Vec<u8> {
        let mut sheet = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="{S_NS}"><sheetData>"#
        );
        sheet.push_str("<row r=\"1\">");
        for c in 0..cols {
            sheet.push_str(&format!(
                "<c t=\"inlineStr\"><is><t>C{}</t></is></c>",
                c + 1
            ));
        }
        sheet.push_str("</row>");
        for r in 2..=(rows + 1) {
            sheet.push_str(&format!("<row r=\"{r}\">"));
            for c in 0..cols {
                sheet.push_str(&format!(
                    "<c t=\"inlineStr\"><is><t>{}</t></is></c>",
                    r * 100 + c
                ));
            }
            sheet.push_str("</row>");
        }
        sheet.push_str("</sheetData></worksheet>");
        let workbook = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="{S_NS}"><sheets><sheet name="Big" sheetId="1"/></sheets></workbook>"#
        );
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("xl/workbook.xml", &workbook),
            ("xl/worksheets/sheet1.xml", &sheet),
        ])
    }

    fn docx_huge_fixture(paragraphs: usize, repeat: usize) -> Vec<u8> {
        let mut body = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w=""#,
        );
        body.push_str(W_NS);
        body.push_str(r#""><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Huge Document</w:t></w:r></w:p>"#);
        for i in 0..paragraphs {
            body.push_str("<w:p><w:r><w:t>");
            for _ in 0..repeat {
                body.push_str("Lorem ipsum dolor sit amet ");
            }
            body.push_str(&format!("block {i}.</w:t></w:r></w:p>"));
        }
        body.push_str("</w:body></w:document>");
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            ("word/document.xml", &body),
        ])
    }

    // ---- env helpers ----

    /// A python3 that actually runs (not a broken stub). Tests that exercise
    /// the fallback skip cleanly when Python is unavailable in CI.
    fn working_python() -> Option<PathBuf> {
        let python = python_command()?;
        let status = Command::new(&python)
            .arg("-c")
            .arg("print('ok')")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if status.success() {
            Some(python)
        } else {
            None
        }
    }

    fn skip_without_python(test: &str) -> Option<PathBuf> {
        match working_python() {
            Some(python) => Some(python),
            None => {
                eprintln!("skipping {test}: python3 not available");
                None
            }
        }
    }

    fn poppler_available() -> bool {
        find_in_path(&["pdfinfo"]).is_some()
    }

    #[cfg(unix)]
    fn write_script(dir: &TestDir, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn expect_markdown(preview: OfficePreview) -> (String, String) {
        match preview {
            OfficePreview::Markdown { text, note } => (text, note),
            other => panic!("expected Markdown preview, got {other:?}"),
        }
    }

    // ---- probe tests (no external tools required) ----

    #[test]
    fn probe_detects_real_formats_from_magic_and_extension() {
        let dir = TestDir::new("probe");
        let cases: Vec<(&str, Vec<u8>, &str, &str)> = vec![
            (
                "report.docx",
                docx_fixture(),
                "DOCX",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (
                "sales.xlsx",
                xlsx_fixture(),
                "XLSX",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            (
                "deck.pptx",
                pptx_fixture(),
                "PPTX",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ),
            (
                "sample.odt",
                odf_fixture("odt"),
                "ODT",
                "application/vnd.oasis.opendocument.text",
            ),
            (
                "sample.ods",
                odf_fixture("ods"),
                "ODS",
                "application/vnd.oasis.opendocument.spreadsheet",
            ),
            (
                "sample.odp",
                odf_fixture("odp"),
                "ODP",
                "application/vnd.oasis.opendocument.presentation",
            ),
            (
                "old.doc",
                ole_fixture(&["WordDocument"]),
                "DOC",
                "application/msword",
            ),
            (
                "old.xls",
                ole_fixture(&["Workbook"]),
                "XLS",
                "application/vnd.ms-excel",
            ),
            (
                "old.ppt",
                ole_fixture(&["PowerPoint Document"]),
                "PPT",
                "application/vnd.ms-powerpoint",
            ),
            ("notes.rtf", rtf_fixture(), "RTF", "application/rtf"),
        ];
        for (name, bytes, expected_format, expected_mime) in cases {
            let path = dir.write(name, &bytes);
            let probe = probe_file(&path).unwrap_or_else(|e| panic!("{name}: {}", e.message));
            assert_eq!(probe.format, expected_format, "{name}");
            assert_eq!(probe.mime, expected_mime, "{name}");
        }
    }

    #[test]
    fn probe_uses_content_over_extension_for_mislabeled_files() {
        let dir = TestDir::new("mislabeled");
        // DOCX bytes named .doc (common: users rename files).
        let docx_as_doc = dir.write("report.doc", &docx_fixture());
        assert_eq!(probe_file(&docx_as_doc).unwrap().format, "DOCX");
        // OLE Word bytes named .docx.
        let doc_as_docx = dir.write("old.docx", &ole_fixture(&["WordDocument"]));
        assert_eq!(probe_file(&doc_as_docx).unwrap().format, "DOC");
        // RTF named .doc.
        let rtf_as_doc = dir.write("rich.doc", &rtf_fixture());
        assert_eq!(probe_file(&rtf_as_doc).unwrap().format, "RTF");
        // XLSX bytes named .xlsx no longer detected as DOCX via markers.
        let xlsx_as_pptx = dir.write("weird.pptx", &xlsx_fixture());
        assert_eq!(probe_file(&xlsx_as_pptx).unwrap().format, "XLSX");
        // ODF detection uses the stored mimetype entry regardless of extension.
        let odt_as_zip = dir.write("doc.bin", &odf_fixture("odt"));
        assert_eq!(probe_file(&odt_as_zip).unwrap().format, "ODT");
    }

    #[test]
    fn probe_rejects_corrupt_missing_and_encrypted_files_actionably() {
        let dir = TestDir::new("bad");
        // Plain text with an Office extension: no ZIP/OLE/RTF signature.
        let plain = dir.write("notreally.docx", b"just some plain text");
        let err = probe_file(&plain).unwrap_err();
        assert!(
            err.message.contains("does not look like a DOCX file"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external app"), "{}", err.message);
        assert!(
            !err.message.contains('\n'),
            "error should be a single line: {}",
            err.message
        );

        // Empty file.
        let empty = dir.write("empty.xlsx", b"");
        let err = probe_file(&empty).unwrap_err();
        assert!(err.message.contains("empty"), "{}", err.message);

        // Missing file and directory.
        let err = probe_file(&dir.join("nope.docx")).unwrap_err();
        assert!(err.message.contains("Cannot access"), "{}", err.message);
        let err = probe_file(&dir.path).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);

        // Encrypted OOXML: OLE container with an EncryptedPackage stream.
        let encrypted = dir.write("secret.docx", &ole_fixture(&["EncryptedPackage"]));
        let err = probe_file(&encrypted).unwrap_err();
        assert!(
            err.message.to_ascii_lowercase().contains("encrypted"),
            "{}",
            err.message
        );
        assert!(
            err.message.to_ascii_lowercase().contains("password"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external app"), "{}", err.message);

        // Plain ZIP that is not an Office document.
        let zip = dir.write("archive.docx", &zip_of(&[("hello.txt", "hi")]));
        // A ZIP with a modern Office extension is reported as that format so
        // the extractor can produce a precise "missing part" error.
        assert_eq!(probe_file(&zip).unwrap().format, "DOCX");
        let zip_bin = dir.write("archive.zip", &zip_of(&[("hello.txt", "hi")]));
        let err = probe_file(&zip_bin).unwrap_err();
        assert!(err.message.contains("ZIP archive"), "{}", err.message);
    }

    #[test]
    fn libreoffice_available_matches_path_lookup() {
        assert_eq!(
            libreoffice_available(),
            find_in_path(&["soffice", "libreoffice"]).is_some()
        );
        assert!(find_in_path(&["xyrion-definitely-not-a-real-binary-xyz"]).is_none());
    }

    // ---- fallback extraction tests (need python3; skip cleanly if absent) ----

    #[test]
    fn fallback_docx_extracts_headings_paragraphs_tables() {
        let Some(python) = skip_without_python("fallback_docx_extracts_headings_paragraphs_tables")
        else {
            return;
        };
        let dir = TestDir::new("docx");
        let path = dir.write("report.docx", &docx_fixture());
        let (text, note) =
            expect_markdown(load_with_tools(&path, &dir.cache(), None, Some(&python)).unwrap());
        assert_eq!(note, FALLBACK_NOTE);
        assert!(note.contains("LibreOffice is not installed"), "{note}");
        assert!(note.contains("external app"), "{note}");
        // Title present → Heading1/Heading2 shift down one level.
        assert!(text.contains("# Quarterly Report"), "{text}");
        assert!(text.contains("## Overview"), "{text}");
        assert!(text.contains("### Key points"), "{text}");
        assert!(
            text.contains("This is a **bold** and *italic* phrase."),
            "{text}"
        );
        // Consecutive list items are grouped in one Markdown list block.
        assert!(text.contains("- First bullet\n- Second bullet"), "{text}");
        // numPr decimal list renders as an ordered list, numbered 1..2.
        assert!(text.contains("1. Step one\n2. Step two"), "{text}");
        // numPr bullet list renders as a bullet.
        assert!(text.contains("- Numbered bullet via numPr"), "{text}");
        // Table with header separator and escaped pipes.
        assert!(text.contains("| Product | Units |"), "{text}");
        assert!(text.contains("| --- | --- |"), "{text}");
        assert!(text.contains("| Widget \\| Pro | 120 |"), "{text}");
        assert!(text.contains("| Gadget | 45 |"), "{text}");
        // Unicode survives (UTF-8 stdout).
        assert!(text.contains("café — 日本語"), "{text}");
        assert!(
            text.contains("Closing note: café — 日本語, with a | pipe in text."),
            "{text}"
        );
        // No truncation notice on a small document.
        assert!(!text.contains("Output truncated"), "{text}");
    }

    #[test]
    fn fallback_xlsx_extracts_sheets_tables_and_cells() {
        let Some(python) = skip_without_python("fallback_xlsx_extracts_sheets_tables_and_cells")
        else {
            return;
        };
        let dir = TestDir::new("xlsx");
        let path = dir.write("sales.xlsx", &xlsx_fixture());
        let (text, note) =
            expect_markdown(load_with_tools(&path, &dir.cache(), None, Some(&python)).unwrap());
        assert_eq!(note, FALLBACK_NOTE);
        // Sheet 1: shared strings, numbers, cached formula value, inline
        // string, sparse cells, boolean, error value.
        assert!(text.contains("## Sales"), "{text}");
        assert!(text.contains("| Region | Q1 | Q2 |"), "{text}");
        assert!(text.contains("| North | 10 | 20 |"), "{text}");
        assert!(text.contains("| South |  | inline text |"), "{text}");
        assert!(text.contains("|  | TRUE | #DIV/0! |"), "{text}");
        // Sheet 2: resolved through the absolute rel target; inline strings
        // and uncached formula fall back to showing the formula source.
        assert!(text.contains("## Summary"), "{text}");
        assert!(text.contains("| Metric | Value |"), "{text}");
        assert!(text.contains("| Total | =SUM(1,2) |"), "{text}");
        // Sheet order follows workbook.xml.
        let sales_at = text.find("## Sales").unwrap();
        let summary_at = text.find("## Summary").unwrap();
        assert!(sales_at < summary_at, "sheets out of order: {text}");
    }

    #[test]
    fn fallback_pptx_extracts_titles_bullets_and_tables() {
        let Some(python) = skip_without_python("fallback_pptx_extracts_titles_bullets_and_tables")
        else {
            return;
        };
        let dir = TestDir::new("pptx");
        let path = dir.write("deck.pptx", &pptx_fixture());
        let (text, note) =
            expect_markdown(load_with_tools(&path, &dir.cache(), None, Some(&python)).unwrap());
        assert_eq!(note, FALLBACK_NOTE);
        // Title slide: title heading + subtitle paragraph (not bulleted).
        assert!(text.contains("## Slide 1: Media Preview Deck"), "{text}");
        assert!(text.contains("Xyrion team · 2026"), "{text}");
        // Content slide: body placeholder defaults to bullets; level 1 indents.
        assert!(text.contains("## Slide 2: Agenda"), "{text}");
        assert!(
            text.contains(
                "- Images and wallpapers\n- PDF documents\n  - Nested detail\n- Office documents"
            ),
            "{text}"
        );
        // Table slide.
        assert!(text.contains("## Slide 3: Metrics"), "{text}");
        assert!(text.contains("| Area | Before |"), "{text}");
        assert!(text.contains("| Images | 2s |"), "{text}");
        assert!(text.contains("| PDF | 0.5s |"), "{text}");
        // Text-box-only slide: short first paragraph promoted to the title,
        // remaining text boxes stay plain paragraphs.
        assert!(text.contains("## Slide 4: Text box headline"), "{text}");
        assert!(
            text.contains("Plain paragraph in a box\n\nAnother plain paragraph"),
            "{text}"
        );
        // Slide order follows presentation.xml.
        assert!(text.find("## Slide 1").unwrap() < text.find("## Slide 4").unwrap());
    }

    #[test]
    fn fallback_odt_ods_odp_extract_basic_text() {
        let Some(python) = skip_without_python("fallback_odt_ods_odp_extract_basic_text") else {
            return;
        };
        let dir = TestDir::new("odf");
        let odt = dir.write("sample.odt", &odf_fixture("odt"));
        let (text, note) =
            expect_markdown(load_with_tools(&odt, &dir.cache(), None, Some(&python)).unwrap());
        assert_eq!(note, FALLBACK_NOTE);
        assert!(text.contains("# ODT Report Title"), "{text}");
        assert!(text.contains("Hello world with  spaces."), "{text}");
        assert!(text.contains("- Bullet one\n- Bullet two"), "{text}");
        assert!(text.contains("| H1 | H2 |"), "{text}");
        assert!(text.contains("| a | b |"), "{text}");

        let ods = dir.write("sample.ods", &odf_fixture("ods"));
        let (text, _) =
            expect_markdown(load_with_tools(&ods, &dir.cache(), None, Some(&python)).unwrap());
        assert!(text.contains("## Sheet One"), "{text}");
        assert!(text.contains("| Name | Count |"), "{text}");
        assert!(text.contains("| Alpha | 42 |"), "{text}");
        assert!(text.contains("## Second"), "{text}");
        assert!(text.contains("| X |"), "{text}");
        assert!(text.contains("| 1 |"), "{text}");

        let odp = dir.write("sample.odp", &odf_fixture("odp"));
        let (text, _) =
            expect_markdown(load_with_tools(&odp, &dir.cache(), None, Some(&python)).unwrap());
        assert!(text.contains("## Slide 1: ODP Deck Title"), "{text}");
        assert!(text.contains("Subtitle line"), "{text}");
        assert!(text.contains("## Slide 2: Points"), "{text}");
        assert!(text.contains("- First point\n- Second point"), "{text}");
        // Speaker notes are not part of the visible slide content.
        assert!(!text.contains("Speaker note"), "{text}");
    }

    #[test]
    fn fallback_rtf_extracts_basic_text() {
        let Some(python) = skip_without_python("fallback_rtf_extracts_basic_text") else {
            return;
        };
        let dir = TestDir::new("rtf");
        let path = dir.write("notes.rtf", &rtf_fixture());
        let (text, note) =
            expect_markdown(load_with_tools(&path, &dir.cache(), None, Some(&python)).unwrap());
        assert_eq!(note, FALLBACK_NOTE);
        assert!(text.contains("Quarterly RTF Report"), "{text}");
        assert!(
            text.contains("This is bold and italic with a bullet:"),
            "{text}"
        );
        assert!(text.contains("• First bullet\n• Second bullet"), "{text}");
        assert!(text.contains("Unicode: café and “quoted”."), "{text}");
        // Ignored destinations (@generator, picture hex) must not leak.
        assert!(!text.contains("XyrionTest"), "{text}");
        assert!(!text.contains("89504e47"), "{text}");
        assert!(text.contains("Final paragraph."), "{text}");
    }

    #[test]
    fn fallback_caps_rows_columns_and_characters() {
        let Some(python) = skip_without_python("fallback_caps_rows_columns_and_characters") else {
            return;
        };
        let dir = TestDir::new("caps");
        let cache = dir.cache();

        // 520 data rows × 3 columns -> 500 data rows + truncation note.
        let many = dir.write("many.xlsx", &xlsx_many_rows_fixture(520, 3));
        let (text, _) =
            expect_markdown(load_with_tools(&many, &cache, None, Some(&python)).unwrap());
        let table_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("| ") && !l.starts_with("| ---"))
            .collect();
        // 1 header + 500 data rows.
        assert_eq!(
            table_lines.len(),
            1 + MAX_TABLE_ROWS,
            "row lines: {}\n{}",
            table_lines.len(),
            &text[..text.len().min(400)]
        );
        // Header is C1..C3; data row r (2-based) has values r*100 + c.
        assert!(
            text.contains("| C1 | C2 | C3 |"),
            "header row: {}",
            &text[..text.len().min(400)]
        );
        assert!(
            text.contains("| 200 | 201 | 202 |"),
            "first data row: {}",
            &text[..text.len().min(400)]
        );
        // 500 kept data rows: r=2..=501 -> last kept row is 50100, 50101, 50102.
        assert!(
            text.contains("| 50100 | 50101 | 50102 |"),
            "last kept row missing: {}",
            &text[text.len().saturating_sub(300)..]
        );
        assert!(!text.contains("| 50200 |"), "row 501 should not be shown");
        assert!(
            !text.contains("| 502 | 503 |"),
            "row 502 should not be shown"
        );
        assert!(
            text.contains(&format!("capped at the first {} data rows", MAX_TABLE_ROWS)),
            "missing row cap note: {}",
            &text[text.len().saturating_sub(160)..]
        );
        assert!(
            !text.contains("Output truncated"),
            "row-capped doc should fit the char cap"
        );

        // 2 data rows × 70 columns -> 60 columns + truncation note.
        let wide = dir.write("wide.xlsx", &xlsx_many_rows_fixture(2, 70));
        let (text, _) =
            expect_markdown(load_with_tools(&wide, &cache, None, Some(&python)).unwrap());
        let header = text
            .lines()
            .find(|l| l.starts_with("| C1 |"))
            .expect("header row");
        assert_eq!(
            header.matches(" | ").count() + 1,
            MAX_TABLE_COLS,
            "header: {header}"
        );
        assert!(
            header.ends_with("| C60 |"),
            "last kept column should be C60: {header}"
        );
        assert!(
            !header.contains("C61"),
            "column 61 should not be in the header: {header}"
        );
        // Data row 2: columns 0..59 -> values 200..259; 260 would be column 61.
        assert!(
            text.contains("| 200 | 201 |"),
            "{}",
            &text[..text.len().min(300)]
        );
        assert!(
            !text.contains("| 260 |"),
            "column 61 cell should not be shown"
        );
        assert!(
            !text.contains("| 269 |"),
            "column 70 cell should not be shown"
        );
        assert!(
            text.contains(&format!("capped at the first {} columns", MAX_TABLE_COLS)),
            "missing column cap note"
        );

        // Huge DOCX -> output capped at ~150k chars with a visible notice.
        let huge = dir.write("huge.docx", &docx_huge_fixture(600, 14));
        let (text, _) =
            expect_markdown(load_with_tools(&huge, &cache, None, Some(&python)).unwrap());
        let chars = text.chars().count();
        assert!(chars <= MAX_TEXT_CHARS, "chars={chars} > {MAX_TEXT_CHARS}");
        assert!(
            chars > MAX_TEXT_CHARS / 2,
            "expected substantial output, got {chars}"
        );
        assert!(text.contains("Output truncated"), "missing char cap notice");
        assert!(
            text.starts_with("# Huge Document"),
            "{}",
            &text[..text.len().min(80)]
        );
    }

    #[test]
    fn fallback_slides_cap_is_applied() {
        // Build a deck with 305 slides (each just a title); expect 300.
        let Some(python) = skip_without_python("fallback_slides_cap_is_applied") else {
            return;
        };
        let dir = TestDir::new("slide-cap");
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        let mut pres = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><p:presentation xmlns:p="{P_NS}" xmlns:r="{R_NS}"><p:sldIdLst>"#
        );
        let mut rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        );
        for i in 1..=305 {
            pres.push_str(&format!("<p:sldId id=\"{}\" r:id=\"rId{i}\"/>", 255 + i));
            rels.push_str(&format!(
                "<Relationship Id=\"rId{i}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide\" Target=\"slides/slide{i}.xml\"/>"
            ));
            let slide = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><p:sld xmlns:a="{A_NS}" xmlns:p="{P_NS}"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Slide title {i}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
            );
            entries.push((format!("ppt/slides/slide{i}.xml"), slide.into_bytes()));
        }
        pres.push_str("</p:sldIdLst></p:presentation>");
        rels.push_str("</Relationships>");
        let mut all: Vec<(&str, Vec<u8>)> = vec![
            ("[Content_Types].xml", b"<Types/>".to_vec()),
            ("ppt/presentation.xml", pres.into_bytes()),
            ("ppt/_rels/presentation.xml.rels", rels.into_bytes()),
        ];
        for (name, body) in &entries {
            all.push((name.as_str(), body.clone()));
        }
        let path = dir.write("big.pptx", &build_zip(&all));
        let (text, _) =
            expect_markdown(load_with_tools(&path, &dir.cache(), None, Some(&python)).unwrap());
        assert!(
            text.contains("## Slide 1: Slide title 1"),
            "{}",
            &text[..text.len().min(120)]
        );
        assert!(text.contains("## Slide 300: Slide title 300"));
        assert!(
            !text.contains("## Slide 301:"),
            "slide 301 should be omitted"
        );
        assert!(
            text.contains(&format!("Only the first {} slides are shown", MAX_SLIDES)),
            "missing slide cap note"
        );
    }

    // ---- error paths without LibreOffice ----

    #[test]
    fn legacy_binary_without_libreoffice_errors_actionably() {
        let python = match working_python() {
            Some(python) => python,
            None => {
                eprintln!("legacy_binary_without_libreoffice_errors_actionably: python3 missing (not needed, continuing)");
                PathBuf::from("/nonexistent/python3")
            }
        };
        let dir = TestDir::new("legacy");
        let cache = dir.cache();
        for (name, bytes, ext, app_hint) in [
            (
                "old.doc",
                ole_fixture(&["WordDocument"]),
                ".docx",
                "LibreOffice Writer",
            ),
            (
                "old.xls",
                ole_fixture(&["Workbook"]),
                ".xlsx",
                "LibreOffice Calc",
            ),
            (
                "old.ppt",
                ole_fixture(&["PowerPoint Document"]),
                ".pptx",
                "LibreOffice Impress",
            ),
        ] {
            let path = dir.write(name, &bytes);
            let err = load_with_tools(&path, &cache, None, Some(&python.as_path())).unwrap_err();
            assert!(err.message.contains("LibreOffice"), "{}", err.message);
            assert!(err.message.contains("not installed"), "{}", err.message);
            assert!(err.message.contains("external app"), "{}", err.message);
            assert!(
                err.message.contains(ext),
                "should suggest re-saving as {ext}: {}",
                err.message
            );
            assert!(err.message.contains(app_hint), "{}", err.message);
            // Also without Python: legacy files never had a fallback.
            let err = load_with_tools(&path, &cache, None, None).unwrap_err();
            assert!(
                err.message.contains("Legacy") || err.message.contains("legacy"),
                "{}",
                err.message
            );
            assert!(err.message.contains("not installed"), "{}", err.message);
        }
    }

    #[test]
    fn no_libreoffice_and_no_python_errors_actionably() {
        let dir = TestDir::new("no-tools");
        let path = dir.write("report.docx", &docx_fixture());
        let err = load_with_tools(&path, &dir.cache(), None, None).unwrap_err();
        assert!(err.message.contains("LibreOffice"), "{}", err.message);
        assert!(err.message.contains("Python 3"), "{}", err.message);
        assert!(err.message.contains("external app"), "{}", err.message);
        assert!(err.message.contains("report.docx"), "{}", err.message);
    }

    #[test]
    fn valid_zip_missing_document_part_gives_specific_extractor_error() {
        let Some(python) =
            skip_without_python("valid_zip_missing_document_part_gives_specific_extractor_error")
        else {
            return;
        };
        let dir = TestDir::new("missing-part");
        // A valid ZIP with a .docx extension but no word/document.xml.
        let zip = dir.write("fake.docx", &zip_of(&[("hello.txt", "hi there")]));
        let err = load_with_tools(&zip, &dir.cache(), None, Some(&python)).unwrap_err();
        assert!(
            err.message
                .contains("Could not extract text from 'fake.docx'"),
            "{}",
            err.message
        );
        assert!(err.message.contains("word/document.xml"), "{}", err.message);
        // Same for a .xlsx without xl/workbook.xml.
        let zip = dir.write("fake.xlsx", &zip_of(&[("hello.txt", "hi there")]));
        let err = load_with_tools(&zip, &dir.cache(), None, Some(&python)).unwrap_err();
        assert!(err.message.contains("xl/workbook.xml"), "{}", err.message);
    }

    #[test]
    fn public_load_works_for_supported_documents() {
        // Uses the real environment: Markdown when LibreOffice is absent, Pdf
        // when LibreOffice is installed and converts the fixture, or the
        // conversion-failed Markdown fallback when the minimal fixture is not
        // accepted by a real LibreOffice. Either way: no error and a sensible
        // note/path.
        let dir = TestDir::new("public-load");
        let path = dir.write("report.docx", &docx_fixture());
        match load(&path, &dir.cache()).unwrap() {
            OfficePreview::Markdown { text, note } => {
                assert!(
                    note.contains("LibreOffice is not installed")
                        || note.contains("LibreOffice conversion failed"),
                    "{note}"
                );
                assert!(
                    text.contains("Quarterly Report"),
                    "{}",
                    &text[..text.len().min(200)]
                );
            }
            OfficePreview::Pdf {
                path: pdf, pages, ..
            } => {
                assert!(pdf.is_file(), "converted PDF missing");
                assert!(pdf.starts_with(dir.cache().canonicalize().unwrap_or_else(|_| dir.cache())));
                if poppler_available() {
                    assert!(pages >= 1, "expected >=1 pages from pdfinfo, got {pages}");
                }
            }
        }
    }

    // ---- fake LibreOffice: exercises the conversion branch on machines without LibreOffice ----

    #[cfg(unix)]
    fn fake_soffice_ok(dir: &TestDir, seed_pdf: &Path, args_log: &Path) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
outdir=""
prev=""
last=""
for a in "$@"; do
  if [ "$prev" = "--outdir" ]; then outdir="$a"; fi
  prev="$a"
  last="$a"
done
printf '%s\n' "$@" >> '{args_log}'
[ -n "$outdir" ] || {{ echo "fake soffice: no --outdir" >&2; exit 3; }}
base=$(basename "$last")
stem=${{base%.*}}
cp '{seed_pdf}' "$outdir/$stem.pdf"
exit 0
"#,
            args_log = args_log.display(),
            seed_pdf = seed_pdf.display(),
        );
        write_script(dir, "fake-soffice-ok", &script)
    }

    #[cfg(unix)]
    #[test]
    fn libreoffice_conversion_returns_pdf_and_reuses_cache() {
        let dir = TestDir::new("fake-lo-ok");
        let docx = dir.write("report.docx", &docx_fixture());
        let seed = dir.join("seed.pdf");
        fs::write(
            &seed,
            super::super::pdf::build_test_pdf(
                Some("Xyrion Converted Doc"),
                &[(400.0, 600.0, 0), (400.0, 600.0, 0)],
            ),
        )
        .unwrap();
        let args_log = dir.join("soffice-args.log");
        let soffice = fake_soffice_ok(&dir, &seed, &args_log);
        let cache = dir.cache();
        let _guard = TOOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let preview = load_with_tools(&docx, &cache, Some(&soffice), None).unwrap();
        let (pdf_path, pages, title) = match preview {
            OfficePreview::Pdf { path, pages, title } => (path, pages, title),
            other => panic!("expected Pdf preview, got {other:?}"),
        };
        assert!(
            pdf_path.is_file(),
            "converted PDF missing at {}",
            pdf_path.display()
        );
        assert!(
            pdf_path.starts_with(&cache),
            "PDF should live in cache_dir: {}",
            pdf_path.display()
        );
        let bytes = fs::read(&pdf_path).unwrap();
        assert!(bytes.starts_with(b"%PDF-"), "cached file is not a PDF");
        assert!(pdf_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".pdf"));
        if poppler_available() {
            assert_eq!(
                pages, 2,
                "pages should come from pdfinfo on the converted PDF"
            );
            assert_eq!(title.as_deref(), Some("Xyrion Converted Doc"));
        } else {
            assert_eq!(pages, 0, "without pdfinfo pages fall back to 0");
        }
        // Work dirs must not be left in cache_dir.
        let leftovers: Vec<String> = fs::read_dir(&cache)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".work"))
            .collect();
        assert!(leftovers.is_empty(), "leftover work dirs: {leftovers:?}");
        // Invocation args: headless conversion with isolated profile + outdir.
        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("--headless"), "args: {logged}");
        assert!(logged.contains("--convert-to"), "args: {logged}");
        assert!(logged.contains("pdf"), "args: {logged}");
        assert!(logged.contains("--outdir"), "args: {logged}");
        assert!(
            logged.contains("-env:UserInstallation=file://"),
            "args: {logged}"
        );
        assert!(
            logged.contains("report.docx"),
            "input path missing: {logged}"
        );

        // Second load: cache hit, LibreOffice is not invoked again.
        let runs_before = fs::read_to_string(&args_log)
            .unwrap()
            .matches("--headless")
            .count();
        let preview = load_with_tools(&docx, &cache, Some(&soffice), None).unwrap();
        match preview {
            OfficePreview::Pdf { path, .. } => assert_eq!(path, pdf_path),
            other => panic!("expected cached Pdf preview, got {other:?}"),
        }
        let runs_after = fs::read_to_string(&args_log)
            .unwrap()
            .matches("--headless")
            .count();
        assert_eq!(runs_before, 1);
        assert_eq!(runs_after, 1, "cached PDF should not re-run LibreOffice");
    }

    #[cfg(unix)]
    fn fake_soffice_fail(dir: &TestDir) -> PathBuf {
        let script = "#!/bin/sh\necho 'Error: source file could not be loaded' >&2\nexit 7\n";
        write_script(dir, "fake-soffice-fail", script)
    }

    #[cfg(unix)]
    #[test]
    fn libreoffice_failure_falls_back_to_markdown_for_primary_formats() {
        let Some(python) =
            skip_without_python("libreoffice_failure_falls_back_to_markdown_for_primary_formats")
        else {
            return;
        };
        let dir = TestDir::new("fake-lo-fail");
        let soffice = fake_soffice_fail(&dir);
        let cache = dir.cache();
        let _guard = TOOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let docx = dir.write("report.docx", &docx_fixture());
        let (text, note) =
            expect_markdown(load_with_tools(&docx, &cache, Some(&soffice), Some(&python)).unwrap());
        assert_eq!(note, CONVERSION_FAILED_NOTE);
        assert!(note.contains("LibreOffice conversion failed"), "{note}");
        assert!(note.contains("external app"), "{note}");
        assert!(text.contains("# Quarterly Report"), "{text}");
        assert!(text.contains("| Product | Units |"), "{text}");
        // No half-written PDF left in the cache (cache dir may not even exist
        // if conversion failed before creating the work dir; both are fine).
        if cache.is_dir() {
            let pdfs: Vec<String> = fs::read_dir(&cache)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".pdf"))
                .collect();
            assert!(
                pdfs.is_empty(),
                "unexpected PDF in cache after failed conversion: {pdfs:?}"
            );
        }

        // Legacy binary cannot fall back: actionable conversion error.
        let old = dir.write("old.doc", &ole_fixture(&["WordDocument"]));
        let err = load_with_tools(&old, &cache, Some(&soffice), Some(&python)).unwrap_err();
        assert!(
            err.message
                .contains("LibreOffice could not convert 'old.doc'"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external app"), "{}", err.message);

        // Conversion failure without Python: explain that fallback is missing too.
        let err = load_with_tools(&docx, &cache, Some(&soffice), None).unwrap_err();
        assert!(
            err.message.contains("LibreOffice could not convert"),
            "{}",
            err.message
        );
        assert!(err.message.contains("Python 3"), "{}", err.message);
        assert!(err.message.contains("external app"), "{}", err.message);
    }
}
