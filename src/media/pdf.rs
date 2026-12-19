//! PDF probing (`pdfinfo`) and page rasterisation (`pdftoppm` / `pdftocairo`).
//!
//! The module shells out to poppler-utils (the standard Linux PDF toolkit) and
//! decodes the rendered PNG with the `image` crate. No temporary files are
//! left behind: every invocation owns a unique work directory that is removed
//! on drop, whether the command succeeds, fails or times out.
//!
//! Public contract (consumed by `crate::media` and the media viewer):
//! * `probe_file(path) -> PdfProbe { pages, title, format, encrypted }`
//! * `render_page(path, page_1_based, target_width) -> ImageData` (one `RgbaFrame`)
//!
//! Both functions are blocking (spawn subprocesses); call them from a
//! background thread, never the UI thread.

use super::image::ImageData;
use super::{MediaError, RgbaFrame, PDF_MAX_BYTES};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Default rendered page width used by callers that do not zoom.
pub const DEFAULT_RENDER_WIDTH: u32 = 1200;
/// Requested widths are clamped into this range.
pub const MIN_RENDER_WIDTH: u32 = 400;
pub const MAX_RENDER_WIDTH: u32 = 2400;
/// Very tall pages are rendered narrower so the decoded frame stays bounded.
pub const MAX_RENDER_HEIGHT: u32 = 8000;
/// Upper bound on decoded pixels for one page (~96 MB as RGBA); a page that
/// would exceed this after height adaptation is rejected with an actionable
/// error instead of risking a huge allocation.
const MAX_RENDER_PIXELS: u64 = 24_000_000;
/// Pages narrower than this after height adaptation are treated as
/// pathological (extreme aspect ratio) and refused.
const MIN_RENDER_WIDTH_ADAPTIVE: u32 = 64;

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const RENDER_TIMEOUT: Duration = Duration::from_secs(90);

// ───────────────────────────── public types ─────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct PdfProbe {
    pub pages: u32,
    pub title: Option<String>,
    pub format: String,
    pub encrypted: bool,
}

// ───────────────────────────── temp work dirs ───────────────────────────────

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temporary directory removed on drop (including on early returns and
/// panics). Commands write their stdout/stderr files and rendered PNGs here,
/// so no `xyrion-pdf-*` leftovers remain in the temp dir.
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn new(prefix: &str) -> Result<Self, MediaError> {
        for _ in 0..16 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}-{seq}-{nanos}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(MediaError::new(format!(
                        "Cannot create a temporary directory for PDF handling: {err}"
                    )));
                }
            }
        }
        Err(MediaError::new(
            "Cannot create a temporary directory for PDF handling",
        ))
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

/// Captured result of a child process that was run with a timeout.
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

/// Run `program` with `args`, redirecting stdout/stderr to files inside
/// `work` (so a chatty child can never block on a full pipe and a detached
/// grandchild cannot keep the parent waiting). Polls for exit and kills the
/// child on timeout. `stdin` is /dev/null so poppler can never hang waiting
/// for a password on a terminal.
fn run_capture(
    program: &Path,
    args: &[OsString],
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

/// Pick the most informative stderr/stdout line for an error message:
/// prefer an explicit "Error" line, else the last non-empty line (poppler
/// often ends with the most specific diagnostic).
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
            return Some(truncate_chars(err_line, 180));
        }
        if let Some(last) = lines.last() {
            return Some(truncate_chars(last, 180));
        }
    }
    None
}

fn lower_contains(haystack: &str, needle: &str) -> bool {
    haystack.to_ascii_lowercase().contains(needle)
}

fn is_password_failure(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    combined.contains("password") || combined.contains("encrypted")
}

/// Fallback encryption check for PDFs whose `pdfinfo` failure text does not
/// mention a password: scan the head/tail for the `/Encrypt` trailer key.
fn has_encrypt_marker(path: &Path) -> bool {
    fn scan(bytes: &[u8]) -> bool {
        bytes.windows(8).any(|w| w == b"/Encrypt")
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; 64 * 1024];
    let mut n = 0usize;
    while n < head.len() {
        match file.read(&mut head[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    head.truncate(n);
    if scan(&head) {
        return true;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > (128 * 1024) {
            use std::io::{Seek, SeekFrom};
            let start = meta.len().saturating_sub(64 * 1024);
            if file.seek(SeekFrom::Start(start)).is_ok() {
                let mut tail = Vec::new();
                let _ = file.read_to_end(&mut tail);
                if scan(&tail) {
                    return true;
                }
            }
        }
    }
    false
}

fn password_error(file_name: &str) -> MediaError {
    MediaError::new(format!(
        "'{file_name}' is encrypted and requires a password to open, so it can't be previewed here. Open it in an external PDF app instead."
    ))
}

fn classify_failure(file_name: &str, stdout: &str, stderr: &str, code: Option<i32>) -> MediaError {
    if is_password_failure(stdout, stderr) {
        return password_error(file_name);
    }
    let detail = best_error_detail(stdout, stderr)
        .unwrap_or_else(|| format!("pdfinfo exited with status {}", code.unwrap_or(-1)));
    MediaError::new(format!(
        "Could not read PDF '{file_name}': {detail}. The file may be corrupt or not a PDF; try opening it in an external app."
    ))
}

/// Validate that `path` is a readable, non-empty, reasonably sized file.
fn validate_pdf_path(path: &Path) -> Result<u64, MediaError> {
    let name = display_name(path);
    let meta =
        fs::metadata(path).map_err(|e| MediaError::new(format!("Cannot access '{name}': {e}")))?;
    if meta.is_dir() {
        return Err(MediaError::new(format!(
            "'{name}' is a directory; PDF preview needs a file."
        )));
    }
    if !meta.is_file() {
        return Err(MediaError::new(format!("Not a regular file: '{name}'")));
    }
    if meta.len() == 0 {
        return Err(MediaError::new(format!(
            "Cannot read PDF '{name}': the file is empty."
        )));
    }
    if meta.len() > PDF_MAX_BYTES {
        return Err(MediaError::new(format!(
            "PDF '{name}' is too large to preview ({:.0} MB > {} MB limit). Open it in an external app.",
            meta.len() as f64 / 1_048_576.0,
            PDF_MAX_BYTES / 1_048_576
        )));
    }
    Ok(meta.len())
}

// ───────────────────────────── parsing ──────────────────────────────────────

fn clean_title(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(truncate_chars(&cleaned, 200))
    }
}

/// Parse `pdfinfo` stdout. Returns `(pages, title, encrypted)`.
fn parse_probe_output(stdout: &str) -> (Option<u32>, Option<String>, bool) {
    let mut pages = None;
    let mut title = None;
    let mut encrypted = false;
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("Pages:") {
            if let Ok(n) = rest.trim().parse::<u32>() {
                pages = Some(n);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Title:") {
            if title.is_none() {
                title = clean_title(rest);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Encrypted:") {
            encrypted = rest.trim_start().to_ascii_lowercase().starts_with("yes");
        }
    }
    (pages, title, encrypted)
}

/// Page size (in points) and rotation reported by `pdfinfo -f N -l N`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PageGeometry {
    width_pt: f64,
    height_pt: f64,
    rotation: u32,
}

/// Parse per-page geometry from `pdfinfo -f N -l N` stdout. Handles both
/// `Page    2 size:  400 x 600 pts` / `Page    2 rot:   90` (page-numbered)
/// and the un-numbered `Page size:` / `Page rot:` forms.
fn parse_page_geometry(stdout: &str, page: u32) -> Option<PageGeometry> {
    let mut width = None;
    let mut height = None;
    let mut rotation = None;
    for line in stdout.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.first() != Some(&"Page") {
            continue;
        }
        let mut idx = 1usize;
        let mut page_num: Option<u32> = None;
        if let Some(tok) = tokens.get(idx) {
            if let Ok(n) = tok.parse::<u32>() {
                page_num = Some(n);
                idx += 1;
            }
        }
        if let Some(n) = page_num {
            if n != page {
                continue;
            }
        }
        match tokens.get(idx).copied() {
            Some("size:") => {
                let w = tokens.get(idx + 1).and_then(|t| t.parse::<f64>().ok());
                let x = tokens.get(idx + 2).copied();
                let h = tokens.get(idx + 3).and_then(|t| t.parse::<f64>().ok());
                if let (Some(w), Some("x"), Some(h)) = (w, x, h) {
                    width = Some(w);
                    height = Some(h);
                }
            }
            Some("rot:") => {
                if let Some(r) = tokens.get(idx + 1).and_then(|t| t.parse::<u32>().ok()) {
                    rotation = Some(r);
                }
            }
            _ => {}
        }
    }
    match (width, height) {
        (Some(w), Some(h)) => Some(PageGeometry {
            width_pt: w,
            height_pt: h,
            rotation: rotation.unwrap_or(0),
        }),
        _ => None,
    }
}

/// Plan the renderer invocation for a requested rendered width.
///
/// * `rendered_width` is the width the PNG is expected to have.
/// * `scale_x` is the `-scale-to-x` argument to pass to the renderer.
/// * `expected_height` is an estimate used for telemetry/tests; the actual
///   PNG header is validated after rendering.
///
/// `pdftoppm` applies `-scale-to-x` to the *unrotated* page, while
/// `pdftocairo` applies it to the rendered (post-rotation) page; the plan
/// compensates for that so the output fits `target_width` in either case.
/// Very tall pages are rendered narrower so height stays <= `MAX_RENDER_HEIGHT`.
/// Returns `None` for pathological page sizes/aspect ratios.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RenderPlan {
    rendered_width: u32,
    scale_x: u32,
    expected_height: u32,
}

fn plan_render(
    target_width: u32,
    geometry: Option<PageGeometry>,
    is_cairo: bool,
) -> Option<RenderPlan> {
    let target = target_width.clamp(MIN_RENDER_WIDTH, MAX_RENDER_WIDTH);
    let Some(g) = geometry else {
        return Some(RenderPlan {
            rendered_width: target,
            scale_x: target,
            expected_height: 0,
        });
    };
    let (w, h) = (g.width_pt, g.height_pt);
    if !(w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return Some(RenderPlan {
            rendered_width: target,
            scale_x: target,
            expected_height: 0,
        });
    }
    let rotated = g.rotation % 180 == 90;
    // Rendered (post-rotation) page dimensions in points.
    let (rw, rh) = if rotated { (h, w) } else { (w, h) };
    let mut desired_w = target as f64;
    let mut est_h = desired_w * rh / rw;
    if est_h > MAX_RENDER_HEIGHT as f64 {
        desired_w = (desired_w * MAX_RENDER_HEIGHT as f64 / est_h).floor();
        est_h = desired_w * rh / rw;
    }
    if desired_w < MIN_RENDER_WIDTH_ADAPTIVE as f64 {
        return None;
    }
    let desired_w = desired_w.round().max(1.0);
    let est_h = est_h.ceil().max(1.0);
    if desired_w * est_h > MAX_RENDER_PIXELS as f64 || est_h > (MAX_RENDER_HEIGHT as f64 + 2.0) {
        return None;
    }
    let scale_x = if rotated && !is_cairo {
        // pdftoppm scales the unrotated page: rendered width = scale_x * h / w.
        (desired_w * w / h).round().max(1.0)
    } else {
        desired_w
    };
    Some(RenderPlan {
        rendered_width: desired_w as u32,
        scale_x: scale_x as u32,
        expected_height: est_h as u32,
    })
}

/// Read the width/height from a PNG IHDR chunk without decoding pixels.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

// ───────────────────────────── probe ────────────────────────────────────────

/// Probe a PDF with `pdfinfo`: page count, title, encryption flag.
///
/// Password-protected PDFs (no empty user password) produce an actionable
/// error; owner-restricted PDFs that open without a password report
/// `encrypted: true` and still render. Corrupt or non-PDF files produce an
/// actionable error naming the poppler diagnostic. Blocking: background only.
pub fn probe_file(path: &Path) -> Result<PdfProbe, MediaError> {
    let pdfinfo = find_in_path(&["pdfinfo"]);
    probe_with(path, pdfinfo.as_deref())
}

fn probe_with(path: &Path, pdfinfo: Option<&Path>) -> Result<PdfProbe, MediaError> {
    validate_pdf_path(path)?;
    let name = display_name(path);
    let Some(tool) = pdfinfo else {
        return Err(MediaError::new(
            "PDF metadata needs poppler-utils (pdfinfo), which is not installed. Install poppler-utils or open the PDF in an external app.",
        ));
    };
    let work = WorkDir::new("xyrion-pdf-probe")?;
    let args = vec![path.as_os_str().to_os_string()];
    let result = run_capture(tool, &args, PROBE_TIMEOUT, work.path())?;
    drop(work);
    if let Some(spawn_error) = result.spawn_error {
        return Err(MediaError::new(format!(
            "Could not start pdfinfo (poppler-utils): {spawn_error}. Reinstall poppler-utils or open the PDF in an external app."
        )));
    }
    if result.timed_out {
        return Err(MediaError::new(format!(
            "Reading PDF '{name}' timed out after {}s. The file may be corrupt; try opening it in an external app.",
            PROBE_TIMEOUT.as_secs()
        )));
    }
    let stdout = result.stdout_lossy();
    let stderr = result.stderr_lossy();
    if !result.success {
        if is_password_failure(&stdout, &stderr) || has_encrypt_marker(path) {
            return Err(password_error(&name));
        }
        return Err(classify_failure(&name, &stdout, &stderr, result.code));
    }
    let (pages, title, encrypted) = parse_probe_output(&stdout);
    let Some(pages) = pages else {
        let detail = best_error_detail(&stdout, &stderr);
        let suffix = detail.map(|d| format!(" ({d})")).unwrap_or_default();
        return Err(MediaError::new(format!(
            "Could not read PDF '{name}': pdfinfo did not report a page count{suffix}. The file may be corrupt or not a PDF; try opening it in an external app."
        )));
    };
    if pages == 0 {
        return Err(MediaError::new(format!(
            "Could not read PDF '{name}': the document reports 0 pages (corrupt or unsupported PDF). Open it in an external app."
        )));
    }
    Ok(PdfProbe {
        pages,
        title,
        format: "PDF".to_string(),
        encrypted,
    })
}

// ───────────────────────────── render ───────────────────────────────────────

/// Render one PDF page (1-based) to an RGBA frame at (approximately)
/// `target_width` pixels wide.
///
/// * `target_width` is clamped to `MIN_RENDER_WIDTH..=MAX_RENDER_WIDTH`
///   (use `DEFAULT_RENDER_WIDTH` for the standard preview size).
/// * Very tall pages are rendered narrower so the frame height never exceeds
///   `MAX_RENDER_HEIGHT`.
/// * Password-protected PDFs, corrupt files, out-of-range pages and missing
///   poppler tools all return actionable `MediaError`s; nothing panics.
/// * Temporary files are always cleaned up. Blocking: background only.
pub fn render_page(
    path: &Path,
    page_1_based: u32,
    target_width: u32,
) -> Result<ImageData, MediaError> {
    let pdfinfo = find_in_path(&["pdfinfo"]);
    let pdftoppm = find_in_path(&["pdftoppm"]);
    let pdftocairo = find_in_path(&["pdftocairo"]);
    render_page_with(
        path,
        page_1_based,
        target_width,
        pdfinfo.as_deref(),
        pdftoppm.as_deref(),
        pdftocairo.as_deref(),
    )
}

fn render_page_with(
    path: &Path,
    page: u32,
    target_width: u32,
    pdfinfo: Option<&Path>,
    pdftoppm: Option<&Path>,
    pdftocairo: Option<&Path>,
) -> Result<ImageData, MediaError> {
    validate_pdf_path(path)?;
    let name = display_name(path);
    if page == 0 {
        return Err(MediaError::new(
            "Invalid PDF page 0: pages are numbered from 1.",
        ));
    }
    let (is_cairo, renderer): (bool, PathBuf) = if let Some(tool) = pdftoppm {
        (false, tool.to_path_buf())
    } else if let Some(tool) = pdftocairo {
        (true, tool.to_path_buf())
    } else {
        return Err(MediaError::new(
            "PDF rendering needs poppler-utils (pdftoppm or pdftocairo), which is not installed. Install poppler-utils or open the PDF in an external app.",
        ));
    };

    // Pre-flight probe when pdfinfo is available: validates the page number,
    // reports password-protected/corrupt files with clear messages and gives
    // us the page geometry needed to compensate rotation and tall pages.
    let mut geometry: Option<PageGeometry> = None;
    if let Some(info_tool) = pdfinfo {
        let probe = probe_with(path, Some(info_tool))?;
        if page > probe.pages {
            return Err(MediaError::new(format!(
                "Page {page} is out of range: '{name}' has {} page{}.",
                probe.pages,
                if probe.pages == 1 { "" } else { "s" }
            )));
        }
        let geo_work = WorkDir::new("xyrion-pdf-geo").ok();
        if let Some(geo_work) = geo_work {
            let page_str = page.to_string();
            let args: Vec<OsString> = vec![
                "-f".into(),
                page_str.clone().into(),
                "-l".into(),
                page_str.into(),
                path.as_os_str().to_os_string(),
            ];
            if let Ok(result) = run_capture(info_tool, &args, PROBE_TIMEOUT, geo_work.path()) {
                if result.success && !result.timed_out {
                    geometry = parse_page_geometry(&result.stdout_lossy(), page);
                }
            }
        }
    }

    let target = target_width.clamp(MIN_RENDER_WIDTH, MAX_RENDER_WIDTH);
    let Some(plan) = plan_render(target, geometry, is_cairo) else {
        return Err(MediaError::new(format!(
            "PDF page {page} of '{name}' has an extreme size or aspect ratio and can't be rendered safely. Open it in an external app instead."
        )));
    };

    let work = WorkDir::new("xyrion-pdf-render")?;
    let prefix = work.path().join("page");
    let page_str = page.to_string();
    let args: Vec<OsString> = vec![
        "-png".into(),
        "-singlefile".into(),
        "-f".into(),
        page_str.clone().into(),
        "-l".into(),
        page_str.into(),
        "-scale-to-x".into(),
        plan.scale_x.to_string().into(),
        "-scale-to-y".into(),
        "-1".into(),
        path.as_os_str().to_os_string(),
        prefix.as_os_str().to_os_string(),
    ];
    let result = run_capture(&renderer, &args, RENDER_TIMEOUT, work.path())?;

    // Locate the rendered PNG. `-singlefile` writes `<prefix>.png`; fall back
    // to scanning the work directory in case a poppler build names it
    // differently (`page-01.png` etc.).
    let mut png_path = prefix.with_extension("png");
    if !png_path.is_file() {
        if let Ok(entries) = fs::read_dir(work.path()) {
            if let Some(found) = entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .find(|p| p.is_file() && p.extension().map(|e| e == "png").unwrap_or(false))
            {
                png_path = found;
            }
        }
    }

    if result.timed_out {
        return Err(MediaError::new(format!(
            "Rendering page {page} of '{name}' timed out after {}s. The page may be very complex; try opening the PDF in an external app.",
            RENDER_TIMEOUT.as_secs()
        )));
    }
    if let Some(spawn_error) = result.spawn_error {
        return Err(MediaError::new(format!(
            "Could not start PDF renderer (poppler-utils): {spawn_error}. Reinstall poppler-utils or open the PDF in an external app."
        )));
    }
    let stdout = result.stdout_lossy();
    let stderr = result.stderr_lossy();
    if !result.success || !png_path.is_file() {
        // A non-zero exit can still have produced a page in odd cases; only
        // report failure when there is no PNG to decode.
        if !png_path.is_file() {
            if is_password_failure(&stdout, &stderr) || has_encrypt_marker(path) {
                return Err(password_error(&name));
            }
            if lower_contains(&stderr, "wrong page range") {
                return Err(MediaError::new(format!(
                    "Page {page} is out of range for '{name}'. Open the PDF in an external app to check its page count."
                )));
            }
            let detail = best_error_detail(&stdout, &stderr).unwrap_or_else(|| {
                format!("renderer exited with status {}", result.code.unwrap_or(-1))
            });
            return Err(MediaError::new(format!(
                "Could not render page {page} of '{name}': {detail}. The file may be corrupt; try opening it in an external app."
            )));
        }
    }

    let png = fs::read(&png_path).map_err(|e| {
        MediaError::new(format!(
            "Rendering page {page} of '{name}' produced no readable image: {e}"
        ))
    })?;
    drop(work);

    if let Some((w, h)) = png_dimensions(&png) {
        if w == 0 || h == 0 {
            return Err(MediaError::new(format!(
                "Rendering page {page} of '{name}' produced an empty image."
            )));
        }
        if w as u64 * h as u64 > MAX_RENDER_PIXELS {
            return Err(MediaError::new(format!(
                "PDF page {page} of '{name}' rendered too large ({w}×{h} pixels) for preview. Open it in an external app instead."
            )));
        }
    }

    let decoded =
        image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(|e| {
            MediaError::new(format!(
                "PDF page {page} of '{name}' was rendered but the PNG could not be decoded: {e}"
            ))
        })?;
    let rgba = decoded.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    if width == 0 || height == 0 {
        return Err(MediaError::new(format!(
            "Rendering page {page} of '{name}' produced an empty image."
        )));
    }
    let expected_len = width as usize * height as usize * 4;
    let data = rgba.into_raw();
    if data.len() != expected_len {
        return Err(MediaError::new(format!(
            "Rendering page {page} of '{name}' produced an inconsistent RGBA buffer."
        )));
    }
    Ok(ImageData {
        format: "PNG".to_string(),
        frames: vec![RgbaFrame {
            width,
            height,
            rgba: data,
            delay_ms: 0,
        }],
    })
}

// ───────────────────────────── test fixtures ────────────────────────────────

/// Build a small, valid PDF in memory for tests (and for the fake-LibreOffice
/// tests in `office.rs`): Helvetica text on each page, a red rectangle, an
/// optional `/Title` in the Info dictionary and an optional `/Rotate`.
/// `pages` entries are `(width_pt, height_pt, rotation_degrees)`.
#[cfg(test)]
pub(crate) fn build_test_pdf(title: Option<&str>, pages: &[(f64, f64, u32)]) -> Vec<u8> {
    const FONT_ID: usize = 3;
    const FIRST_PAGE_ID: usize = 4;
    let page_count = pages.len().max(1);
    let pages_slice: Vec<(f64, f64, u32)> = if pages.is_empty() {
        vec![(400.0, 600.0, 0)]
    } else {
        pages.to_vec()
    };
    let mut objects: Vec<Vec<u8>> = Vec::new();
    let kids: Vec<String> = (0..page_count)
        .map(|i| format!("{} 0 R", FIRST_PAGE_ID + 2 * i))
        .collect();
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    objects.push(
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            page_count
        )
        .into_bytes(),
    );
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    for (i, (w, h, rot)) in pages_slice.iter().enumerate() {
        let content_id = FIRST_PAGE_ID + 2 * i + 1;
        let rotate = if *rot % 360 != 0 {
            format!(" /Rotate {}", rot % 360)
        } else {
            String::new()
        };
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}]{rotate} /Resources << /Font << /F1 {FONT_ID} 0 R >> >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        let content = format!(
            "q 1 0 0 rg 40 40 120 60 re f Q\nBT /F1 28 Tf 72 {ty:.0} Td (Xyrion PDF page {n}) Tj ET\n",
            ty = (h - 120.0).max(10.0),
            n = i + 1
        );
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content.len(),
                content
            )
            .into_bytes(),
        );
    }
    let info_id = title.map(|t| {
        let escaped = t
            .replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)");
        objects.push(format!("<< /Title ({escaped}) /Producer (Xyrion tests) >>").into_bytes());
        objects.len()
    });
    assemble_test_pdf(objects, info_id)
}

#[cfg(test)]
fn assemble_test_pdf(objects: Vec<Vec<u8>>, info_id: Option<usize>) -> Vec<u8> {
    let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = vec![0usize; objects.len() + 1];
    for (i, obj) in objects.iter().enumerate() {
        offsets[i + 1] = out.len();
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(obj);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets.iter().skip(1) {
        out.extend_from_slice(format!("{:010} 00000 n \n", offset).as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R", objects.len() + 1).as_bytes(),
    );
    if let Some(id) = info_id {
        out.extend_from_slice(format!(" /Info {} 0 R", id).as_bytes());
    }
    out.extend_from_slice(b" >>\nstartxref\n");
    out.extend_from_slice(xref_offset.to_string().as_bytes());
    out.extend_from_slice(b"\n%%EOF\n");
    out
}

// ───────────────────────────── tests ────────────────────────────────────────

/// Serialises tests that touch real poppler tools and the temp directory so
/// leftover-temp-file checks are deterministic. Shared with `files.rs` tests,
/// which also render PDF pages through `media::pdf::render_page`.
#[cfg(test)]
pub(crate) static TEST_POPPLER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::TEST_POPPLER_LOCK as POPPLER_LOCK;
    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xyrion-media-docs-pdf-{}-{label}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn poppler_available() -> bool {
        find_in_path(&["pdfinfo"]).is_some()
            && (find_in_path(&["pdftoppm"]).is_some() || find_in_path(&["pdftocairo"]).is_some())
    }

    fn skip_without_poppler(test: &str) -> bool {
        if poppler_available() {
            return false;
        }
        eprintln!("skipping {test}: poppler-utils (pdfinfo/pdftoppm/pdftocairo) not installed");
        true
    }

    fn leftover_pdf_workdirs() -> Vec<PathBuf> {
        let prefix = "xyrion-pdf-";
        let pid_marker = format!("-{}-", std::process::id());
        fs::read_dir(std::env::temp_dir())
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with(&prefix) && n.contains(&pid_marker)
                    })
                    .unwrap_or(false)
            })
            .collect()
    }

    // ---- pure parsing / planning tests (always run) ----

    #[test]
    fn parses_pdfinfo_output_fields() {
        let sample = "Title:           Quarterly Report (final)\n\
                      Producer:        LibreOffice\n\
                      Pages:           7\n\
                      Encrypted:       no\n\
                      Page size:       595 x 842 pts\n\
                      PDF version:     1.7\n";
        let (pages, title, encrypted) = parse_probe_output(sample);
        assert_eq!(pages, Some(7));
        assert_eq!(title.as_deref(), Some("Quarterly Report (final)"));
        assert!(!encrypted);
    }

    #[test]
    fn parses_encrypted_and_empty_title_fields() {
        let sample = "Title:           \nPages:           2\nEncrypted:       yes (print:yes copy:no change:no addNotes:no algorithm:RC4)\n";
        let (pages, title, encrypted) = parse_probe_output(sample);
        assert_eq!(pages, Some(2));
        assert_eq!(title, None);
        assert!(encrypted);
    }

    #[test]
    fn clean_title_strips_control_chars_and_bounds_length() {
        assert_eq!(
            clean_title("  Hello\n  World  "),
            Some("Hello World".into())
        );
        assert_eq!(clean_title(" \t "), None);
        let long = "x".repeat(500);
        let cleaned = clean_title(&long).unwrap();
        assert!(cleaned.chars().count() <= 200);
    }

    #[test]
    fn parses_page_geometry_forms() {
        let numbered = "Pages:           3\nPage    2 size:  400 x 600 pts\nPage    2 rot:   90\n";
        let geo = parse_page_geometry(numbered, 2).unwrap();
        assert_eq!(geo.width_pt, 400.0);
        assert_eq!(geo.height_pt, 600.0);
        assert_eq!(geo.rotation, 90);
        // A page-numbered line for another page is ignored.
        assert!(parse_page_geometry(numbered, 1).is_none());
        // Un-numbered single-page form.
        let plain = "Pages:           1\nPage size:       600 x 8000 pts\nPage rot:        0\n";
        let geo = parse_page_geometry(plain, 1).unwrap();
        assert_eq!(geo.width_pt, 600.0);
        assert_eq!(geo.height_pt, 8000.0);
        assert_eq!(geo.rotation, 0);
    }

    #[test]
    fn plan_render_clamps_width_and_adapts_rotation_and_tall_pages() {
        // No geometry: clamped target width, scale-x == width.
        let plan = plan_render(50, None, false).unwrap();
        assert_eq!(plan.rendered_width, MIN_RENDER_WIDTH);
        assert_eq!(plan.scale_x, MIN_RENDER_WIDTH);
        let plan = plan_render(99_999, None, false).unwrap();
        assert_eq!(plan.rendered_width, MAX_RENDER_WIDTH);
        assert_eq!(plan.scale_x, MAX_RENDER_WIDTH);
        // Standard portrait page: exact target width, no distortion.
        let portrait = PageGeometry {
            width_pt: 400.0,
            height_pt: 600.0,
            rotation: 0,
        };
        let plan = plan_render(800, Some(portrait), false).unwrap();
        assert_eq!(plan.rendered_width, 800);
        assert_eq!(plan.scale_x, 800);
        assert_eq!(plan.expected_height, 1200);
        // Rotated page: rendered width is the target; pdftoppm scales the
        // unrotated page, pdftocairo scales the rendered page.
        let rotated = PageGeometry {
            width_pt: 400.0,
            height_pt: 600.0,
            rotation: 90,
        };
        let ppm = plan_render(800, Some(rotated), false).unwrap();
        assert_eq!(ppm.rendered_width, 800);
        assert_eq!(ppm.scale_x, 533); // 800 * 400 / 600
        assert_eq!(ppm.expected_height, 534);
        let cairo = plan_render(800, Some(rotated), true).unwrap();
        assert_eq!(cairo.rendered_width, 800);
        assert_eq!(cairo.scale_x, 800);
        assert_eq!(cairo.expected_height, 534);
        // Tall page (600 x 8000 pt) at 1200 wide would be 16000 px high;
        // adapt to 600 wide x 8000 high instead.
        let tall = PageGeometry {
            width_pt: 600.0,
            height_pt: 8000.0,
            rotation: 0,
        };
        let plan = plan_render(1200, Some(tall), false).unwrap();
        assert_eq!(plan.rendered_width, 600);
        assert_eq!(plan.scale_x, 600);
        assert_eq!(plan.expected_height, 8000);
        assert!(plan.rendered_width * plan.expected_height <= MAX_RENDER_PIXELS as u32);
        // Tall page at a modest target stays at target width.
        let plan = plan_render(400, Some(tall), false).unwrap();
        assert_eq!(plan.rendered_width, 400);
        assert_eq!(plan.expected_height, 5334);
        // Pathological aspect ratio (1 x 100000 pt) is refused.
        let extreme = PageGeometry {
            width_pt: 1.0,
            height_pt: 100_000.0,
            rotation: 0,
        };
        assert!(plan_render(1200, Some(extreme), false).is_none());
        // Degenerate geometry falls back to plain target width.
        let bogus = PageGeometry {
            width_pt: 0.0,
            height_pt: 0.0,
            rotation: 0,
        };
        let plan = plan_render(1200, Some(bogus), false).unwrap();
        assert_eq!(plan.rendered_width, 1200);
    }

    #[test]
    fn png_dimensions_reads_ihdr_only() {
        // Minimal 16-byte signature + IHDR header for a 640x480 image.
        let mut buf = b"\x89PNG\r\n\x1a\n".to_vec();
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&640u32.to_be_bytes());
        buf.extend_from_slice(&480u32.to_be_bytes());
        buf.extend_from_slice(&[8, 6, 0, 0, 0]);
        assert_eq!(png_dimensions(&buf), Some((640, 480)));
        assert_eq!(png_dimensions(b"not a png"), None);
    }

    #[test]
    fn workdir_is_removed_on_drop() {
        let dir = WorkDir::new("xyrion-pdf-droptest").unwrap();
        let path = dir.path().to_path_buf();
        assert!(path.is_dir());
        fs::write(path.join("leftover.png"), b"x").unwrap();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn build_test_pdf_is_parseable_by_poppler() {
        if skip_without_poppler("build_test_pdf_is_parseable_by_poppler") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("buildpdf");
        let path = dir.join("sample.pdf");
        fs::write(
            &path,
            build_test_pdf(
                Some("Xyrion Test PDF"),
                &[(400.0, 600.0, 0), (400.0, 600.0, 0)],
            ),
        )
        .unwrap();
        let probe = probe_file(&path).unwrap();
        assert_eq!(probe.pages, 2);
        assert_eq!(probe.title.as_deref(), Some("Xyrion Test PDF"));
        assert_eq!(probe.format, "PDF");
        assert!(!probe.encrypted);
    }

    // ---- real poppler integration tests (skip cleanly when missing) ----

    #[test]
    fn probe_and_render_generated_pdf() {
        if skip_without_poppler("probe_and_render_generated_pdf") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("render");
        let pdf = dir.join("two-pages.pdf");
        fs::write(
            &pdf,
            build_test_pdf(
                Some("Xyrion Test PDF"),
                &[(400.0, 600.0, 0), (400.0, 600.0, 0)],
            ),
        )
        .unwrap();

        let before = leftover_pdf_workdirs();
        let data = render_page(&pdf, 2, 800).unwrap();
        let after = leftover_pdf_workdirs();
        assert_eq!(
            before.len(),
            after.len(),
            "render_page left temporary directories behind: {after:?}"
        );

        assert_eq!(data.format, "PNG");
        assert_eq!(data.frames.len(), 1);
        let frame = &data.frames[0];
        assert_eq!(frame.delay_ms, 0);
        // 400x600 pt page at 800 px wide -> 800x1200.
        assert_eq!(frame.width, 800);
        assert_eq!(frame.height, 1200);
        assert_eq!(frame.rgba.len(), 800 * 1200 * 4);
        // The fixture draws a red rectangle in the lower-left area; check it
        // survived decoding, and that the background is white.
        let px = |x: u32, y: u32| -> (u8, u8, u8, u8) {
            let i = ((y * frame.width + x) * 4) as usize;
            (
                frame.rgba[i],
                frame.rgba[i + 1],
                frame.rgba[i + 2],
                frame.rgba[i + 3],
            )
        };
        // PDF rect x=40..160, y=40..100 pt; at 2 px/pt that is x=80..320 and
        // y=1000..1120 from the top on an 800x1200 image.
        let red = px(200, 1200 - 140);
        assert!(
            red.0 > 200 && red.1 < 60 && red.2 < 60,
            "expected red pixel, got {red:?}"
        );
        let bg = px(780, 10);
        assert!(
            bg.0 > 230 && bg.1 > 230 && bg.2 > 230 && bg.3 == 255,
            "expected white bg, got {bg:?}"
        );
    }

    #[test]
    fn render_page_clamps_target_width() {
        if skip_without_poppler("render_page_clamps_target_width") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("clamp");
        let pdf = dir.join("page.pdf");
        fs::write(&pdf, build_test_pdf(None, &[(400.0, 600.0, 0)])).unwrap();
        let small = render_page(&pdf, 1, 10).unwrap();
        assert_eq!(small.frames[0].width, MIN_RENDER_WIDTH);
        assert_eq!(small.frames[0].height, 600);
        let large = render_page(&pdf, 1, 99_999).unwrap();
        assert_eq!(large.frames[0].width, MAX_RENDER_WIDTH);
        assert_eq!(large.frames[0].height, 3600);
    }

    #[test]
    fn render_page_out_of_range_and_invalid_page_numbers() {
        if skip_without_poppler("render_page_out_of_range_and_invalid_page_numbers") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("oob");
        let pdf = dir.join("one-page.pdf");
        fs::write(&pdf, build_test_pdf(None, &[(400.0, 600.0, 0)])).unwrap();
        let err = render_page(&pdf, 2, 800).unwrap_err();
        assert!(err.message.contains("out of range"), "{}", err.message);
        assert!(err.message.contains("1 page"), "{}", err.message);
        let err = render_page(&pdf, 0, 800).unwrap_err();
        assert!(err.message.contains("numbered from 1"), "{}", err.message);
    }

    #[test]
    fn render_rotated_page_fits_target_width() {
        if skip_without_poppler("render_rotated_page_fits_target_width") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("rot");
        let pdf = dir.join("rotated.pdf");
        // 400x600 pt portrait page rotated 90° -> landscape 600x400 rendered.
        fs::write(&pdf, build_test_pdf(None, &[(400.0, 600.0, 90)])).unwrap();
        let probe = probe_file(&pdf).unwrap();
        assert_eq!(probe.pages, 1);
        let data = render_page(&pdf, 1, 800).unwrap();
        let frame = &data.frames[0];
        assert!(
            (790..=810).contains(&frame.width),
            "rotated page width should be ~800, got {}x{}",
            frame.width,
            frame.height
        );
        assert!(
            (525..=545).contains(&frame.height),
            "rotated page height should be ~533, got {}x{}",
            frame.width,
            frame.height
        );
    }

    #[test]
    fn render_tall_page_is_adapted_below_height_cap() {
        if skip_without_poppler("render_tall_page_is_adapted_below_height_cap") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("tall");
        let pdf = dir.join("tall.pdf");
        fs::write(&pdf, build_test_pdf(None, &[(600.0, 8000.0, 0)])).unwrap();
        let data = render_page(&pdf, 1, 1200).unwrap();
        let frame = &data.frames[0];
        assert!(
            frame.height <= MAX_RENDER_HEIGHT,
            "height {} > cap",
            frame.height
        );
        assert!(
            (580..=620).contains(&frame.width),
            "adapted width {}",
            frame.width
        );
        assert!(frame.rgba.len() == (frame.width as usize) * (frame.height as usize) * 4);
    }

    #[test]
    fn render_via_pdftocairo_fallback_when_pdftoppm_unavailable() {
        let Some(cairo) = find_in_path(&["pdftocairo"]) else {
            eprintln!("skipping render_via_pdftocairo_fallback_when_pdftoppm_unavailable: pdftocairo not installed");
            return;
        };
        if find_in_path(&["pdfinfo"]).is_none() {
            eprintln!("skipping render_via_pdftocairo_fallback_when_pdftoppm_unavailable: pdfinfo not installed");
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("cairo");
        let pdf = dir.join("cairo.pdf");
        fs::write(&pdf, build_test_pdf(None, &[(400.0, 600.0, 0)])).unwrap();
        let info = find_in_path(&["pdfinfo"]).unwrap();
        let data = render_page_with(&pdf, 1, 600, Some(&info), None, Some(&cairo)).unwrap();
        let frame = &data.frames[0];
        assert_eq!(frame.width, 600);
        assert_eq!(frame.height, 900);
    }

    #[test]
    fn corrupt_and_empty_pdfs_error_actionably() {
        if skip_without_poppler("corrupt_and_empty_pdfs_error_actionably") {
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("corrupt");
        let bad = dir.join("not-a-pdf.pdf");
        fs::write(&bad, b"this is definitely not a PDF file").unwrap();
        let err = probe_file(&bad).unwrap_err();
        assert!(
            err.message.contains("Could not read PDF") || err.message.contains("corrupt"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external app"), "{}", err.message);
        let err = render_page(&bad, 1, 800).unwrap_err();
        assert!(
            err.message.contains("Could not read PDF") || err.message.contains("corrupt"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external app"), "{}", err.message);

        let empty = dir.join("empty.pdf");
        fs::write(&empty, b"").unwrap();
        let err = probe_file(&empty).unwrap_err();
        assert!(err.message.contains("empty"), "{}", err.message);
        let err = render_page(&empty, 1, 800).unwrap_err();
        assert!(err.message.contains("empty"), "{}", err.message);
    }

    #[test]
    fn missing_file_and_directory_errors() {
        let dir = TestDir::new("missing");
        let err = probe_file(&dir.join("nope.pdf")).unwrap_err();
        assert!(err.message.contains("Cannot access"), "{}", err.message);
        let err = probe_file(&dir.path).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);
        let err = render_page(&dir.path, 1, 800).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);
    }

    #[test]
    fn missing_poppler_tools_produce_actionable_errors() {
        let dir = TestDir::new("notools");
        let pdf = dir.join("dummy.pdf");
        fs::write(&pdf, build_test_pdf(None, &[(400.0, 600.0, 0)])).unwrap();

        let err = probe_with(&pdf, None).unwrap_err();
        assert!(err.message.contains("poppler-utils"), "{}", err.message);
        assert!(err.message.contains("pdfinfo"), "{}", err.message);
        assert!(err.message.contains("external app"), "{}", err.message);

        let err = render_page_with(&pdf, 1, 800, None, None, None).unwrap_err();
        assert!(err.message.contains("poppler-utils"), "{}", err.message);
        assert!(err.message.contains("pdftoppm"), "{}", err.message);
        assert!(err.message.contains("external app"), "{}", err.message);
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

    #[cfg(unix)]
    #[test]
    fn encrypted_owner_restricted_pdf_output_is_parsed() {
        // Fake pdfinfo output matching poppler's for an owner-restricted PDF.
        let dir = TestDir::new("fake-encrypted");
        let pdf = dir.join("restricted.pdf");
        fs::write(&pdf, b"placeholder").unwrap();
        let script = write_script(
            &dir,
            "fake-pdfinfo",
            "#!/bin/sh\nprintf 'Title:           Secret Plans\\nPages:           3\\nEncrypted:       yes (print:yes copy:no change:no addNotes:no algorithm:RC4)\\n'\nexit 0\n",
        );
        let probe = probe_with(&pdf, Some(&script)).unwrap();
        assert_eq!(probe.pages, 3);
        assert_eq!(probe.title.as_deref(), Some("Secret Plans"));
        assert!(probe.encrypted);
        assert_eq!(probe.format, "PDF");
    }

    #[cfg(unix)]
    #[test]
    fn password_protected_pdf_output_is_an_actionable_error() {
        let dir = TestDir::new("fake-password");
        let pdf = dir.join("locked.pdf");
        fs::write(&pdf, b"placeholder").unwrap();
        let script = write_script(
            &dir,
            "fake-pdfinfo",
            "#!/bin/sh\necho 'Command Line Error: Incorrect password' >&2\nexit 1\n",
        );
        let err = probe_with(&pdf, Some(&script)).unwrap_err();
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
        assert!(err.message.contains("external"), "{}", err.message);
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_pdf_output_is_an_actionable_error() {
        let dir = TestDir::new("fake-corrupt");
        let pdf = dir.join("broken.pdf");
        fs::write(&pdf, b"placeholder").unwrap();
        let script = write_script(
            &dir,
            "fake-pdfinfo",
            "#!/bin/sh\necho \"Syntax Error: Couldn't read xref table\" >&2\nexit 1\n",
        );
        let err = probe_with(&pdf, Some(&script)).unwrap_err();
        assert!(
            err.message.contains("Could not read PDF"),
            "{}",
            err.message
        );
        assert!(err.message.contains("xref table"), "{}", err.message);
        assert!(err.message.contains("external app"), "{}", err.message);
    }

    #[cfg(unix)]
    #[test]
    fn hanging_pdfinfo_times_out() {
        // A tool that never exits must not hang the preview thread forever.
        // Uses a tiny timeout wrapper: spawn `sleep` via the real probe timeout
        // is too slow for a unit test, so exercise run_capture directly.
        let dir = TestDir::new("timeout");
        let script = write_script(&dir, "slow-tool", "#!/bin/sh\nsleep 30\n");
        let start = Instant::now();
        let result = run_capture(&script, &[], Duration::from_millis(120), &dir.path).unwrap();
        assert!(result.timed_out);
        assert!(!result.success);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout did not kill promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn real_password_protected_pdf_if_pypdf_available() {
        // Optional: needs a Python with `pypdf` (the bundled DSH Python has
        // it). Skips cleanly on CI where only bare python3 exists or poppler
        // is missing.
        if !poppler_available() {
            eprintln!("skipping real_password_protected_pdf_if_pypdf_available: no poppler");
            return;
        }
        let _guard = POPPLER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TestDir::new("real-encrypted");
        let plain = dir.join("plain.pdf");
        fs::write(
            &plain,
            build_test_pdf(Some("Locked Doc"), &[(400.0, 600.0, 0), (400.0, 600.0, 0)]),
        )
        .unwrap();
        let owner_only = dir.join("owner-only.pdf");
        let user_pw = dir.join("user-pw.pdf");
        let script = r#"
import sys
from pypdf import PdfReader, PdfWriter
src, out_owner, out_user = sys.argv[1], sys.argv[2], sys.argv[3]
reader = PdfReader(src)
for out, upw, opw in ((out_owner, "", "owner-secret"), (out_user, "user-secret", "owner-secret")):
    writer = PdfWriter()
    for page in reader.pages:
        writer.add_page(page)
    writer.add_metadata({"/Title": "Locked Doc"})
    writer.encrypt(user_password=upw, owner_password=opw, algorithm="RC4-128")
    with open(out, "wb") as fh:
        writer.write(fh)
"#;
        let status = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&plain)
            .arg(&owner_only)
            .arg(&user_pw)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let generated =
            matches!(status, Ok(s) if s.success()) && owner_only.is_file() && user_pw.is_file();
        if !generated {
            eprintln!("skipping real_password_protected_pdf_if_pypdf_available: python3 with pypdf not available");
            return;
        }

        // Owner-restricted PDF (empty user password): readable + encrypted.
        let probe = probe_file(&owner_only).unwrap();
        assert_eq!(probe.pages, 2);
        assert!(
            probe.encrypted,
            "owner-restricted PDF should report encrypted"
        );
        let rendered = render_page(&owner_only, 1, 400).unwrap();
        assert_eq!(rendered.frames[0].width, 400);

        // User-password PDF: actionable error for both probe and render.
        let err = probe_file(&user_pw).unwrap_err();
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
        assert!(err.message.contains("external"), "{}", err.message);
        let err = render_page(&user_pw, 1, 400).unwrap_err();
        assert!(
            err.message.to_ascii_lowercase().contains("password"),
            "{}",
            err.message
        );
        assert!(err.message.contains("external"), "{}", err.message);
    }
}
