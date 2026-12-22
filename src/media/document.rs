//! v0.12 native document overlay: turn PDF / Office / Markdown / text / code /
//! CSV / JSON / HTML documents into a slide gallery inside the Quickshell
//! overlay (lazy page rendering, ±1 preload, 64-page cap, 7-day cache).
//!
//! Pipeline:
//! * PDF            -> pages rendered lazily with `pdftoppm` from the source.
//! * Office         -> LibreOffice (`media::office::load`) -> PDF -> pages.
//! * Markdown/text  -> pulldown-cmark/HTML -> Chromium `--print-to-pdf` -> pages.
//! * HTML           -> Chromium `--print-to-pdf` (scripts disabled) -> pages.
//!
//! The overlay QML reuses the existing gallery slide viewer (`type:"gallery"`)
//! with a `doc_id`: an item whose `src` is still empty shows a loading state and
//! the QML emits `{event:"doc_page", doc_id, index}`; the UI event handler calls
//! [`handle_page_event`] which renders that page (± neighbours), rebuilds the
//! layer and sends a `update` patch. No new overlay layer type is required.
//! When conversion/pages exceed the cap or tools are missing, callers fall back
//! to the egui artifact window with a clear reason.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::DocumentsConfig;
use crate::state::Shared;

const DOC_CACHE_DIR: &str = "doc-cache";
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DocMeta {
    doc_id: String,
    title: String,
    kind: String,
    pages: u32,
    /// Absolute path of the PDF used for page rendering (source PDF or the
    /// cached conversion under the doc-cache directory).
    pdf: String,
    created: u64,
    last_used: u64,
}

/// Document classes handled by the native overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocKind {
    Pdf,
    Office,
    Markdown,
    Text,
    Html,
}

impl DocKind {
    fn as_str(self) -> &'static str {
        match self {
            DocKind::Pdf => "pdf",
            DocKind::Office => "office",
            DocKind::Markdown => "markdown",
            DocKind::Text => "text",
            DocKind::Html => "html",
        }
    }
}

/// Classify a local path as a document type handled by this module.
pub fn classify(path: &Path) -> Option<DocKind> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(DocKind::Pdf),
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "rtf" | "doc" | "xls" | "ppt" => {
            Some(DocKind::Office)
        }
        "md" | "markdown" => Some(DocKind::Markdown),
        "html" | "htm" => Some(DocKind::Html),
        "txt" | "log" | "csv" | "tsv" | "json" | "xml" | "yaml" | "yml" | "toml" | "rs" | "py"
        | "js" | "ts" | "tsx" | "jsx" | "css" | "sh" | "sql" | "c" | "h" | "cpp" | "hpp" | "go"
        | "java" | "kt" | "swift" | "lua" | "pl" | "r" | "conf" | "ini" => Some(DocKind::Text),
        _ => None,
    }
}

/// True when the path is a non-image document that should open in the overlay.
pub fn is_document_path(path: &Path) -> bool {
    classify(path).is_some()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Cache root: explicit config, else `$XDG_CACHE_HOME/xyrion/doc-cache` or
/// `~/.cache/xyrion/doc-cache`.
pub fn cache_root(cfg: &DocumentsConfig) -> PathBuf {
    let custom = cfg.cache_dir.trim();
    if !custom.is_empty() {
        return crate::config::expand_tilde(custom).join(DOC_CACHE_DIR);
    }
    if let Ok(c) = std::env::var("XDG_CACHE_HOME") {
        if !c.trim().is_empty() {
            return PathBuf::from(c).join("xyrion").join(DOC_CACHE_DIR);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home)
        .join(".cache/xyrion")
        .join(DOC_CACHE_DIR)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn stable_id(parts: &[&str]) -> String {
    format!("{:016x}", fnv1a(parts.join("\u{1f}").as_bytes()))
}

fn doc_dir(cfg: &DocumentsConfig, doc_id: &str) -> PathBuf {
    cache_root(cfg).join(doc_id)
}

fn page_file(dir: &Path, page: u32) -> PathBuf {
    dir.join(format!("page-{:04}.png", page))
}

fn read_meta(cfg: &DocumentsConfig, doc_id: &str) -> Result<DocMeta, String> {
    let dir = doc_dir(cfg, doc_id);
    let p = dir.join("meta.json");
    let text =
        fs::read_to_string(&p).map_err(|e| format!("metadata dokumen tidak terbaca: {e}"))?;
    let mut meta: DocMeta =
        serde_json::from_str(&text).map_err(|e| format!("metadata dokumen rusak: {e}"))?;
    meta.doc_id = doc_id.to_string();
    Ok(meta)
}

fn write_meta(dir: &Path, meta: &DocMeta) -> Result<(), String> {
    let p = dir.join("meta.json");
    let tmp = dir.join("meta.json.tmp");
    let body = serde_json::to_string_pretty(meta).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| format!("tulis metadata dokumen: {e}"))?;
    fs::rename(&tmp, &p).map_err(|e| format!("simpan metadata dokumen: {e}"))
}

fn touch_meta(cfg: &DocumentsConfig, doc_id: &str) -> Result<DocMeta, String> {
    let dir = doc_dir(cfg, doc_id);
    let mut meta = read_meta(cfg, doc_id)?;
    meta.last_used = now_secs();
    let _ = write_meta(&dir, &meta);
    Ok(meta)
}

fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Dokumen".into())
}

fn probe_pages(pdf: &Path) -> Result<u32, String> {
    let probe = crate::media::pdf::probe_file(pdf).map_err(|e| e.message)?;
    if probe.encrypted {
        return Err("PDF terenkripsi/terkunci; buka di jendela atau aplikasi PDF.".into());
    }
    if probe.pages == 0 {
        return Err("jumlah halaman PDF tidak terbaca (0 halaman).".into());
    }
    Ok(probe.pages)
}

fn max_pages_error(pages: u32, cfg: &DocumentsConfig) -> String {
    format!(
        "dokumen {pages} halaman melebihi batas overlay {} halaman; dibuka di jendela.",
        cfg.max_pages()
    )
}

/// Convert a PDF (or cached conversion) page to a 1280px-wide PNG. Rendering is
/// idempotent; an existing non-empty page file is reused. `pdftoppm` runs with
/// the cache directory as working dir; `.tmp` output is renamed atomically.
pub(crate) fn render_page(
    cfg: &DocumentsConfig,
    doc_id: &str,
    page: u32,
) -> Result<PathBuf, String> {
    let dir = doc_dir(cfg, doc_id);
    let out = page_file(&dir, page);
    if out.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(out);
    }
    let meta = read_meta(cfg, doc_id)?;
    if page == 0 || page > meta.pages {
        return Err(format!("halaman {page} di luar 1..{}", meta.pages));
    }
    let pdf = PathBuf::from(&meta.pdf);
    if !pdf.is_file() {
        return Err("PDF sumber/konversi tidak ditemukan; buka ulang dokumen.".into());
    }
    fs::create_dir_all(&dir).map_err(|e| format!("buat cache dokumen: {e}"))?;
    let prefix = dir.join(format!(".page-{:04}.tmp", page));
    let width = cfg.render_width().to_string();
    let page_s = page.to_string();
    let output = Command::new("pdftoppm")
        .args([
            "-png",
            "-scale-to-x",
            &width,
            "-scale-to-y",
            "-1",
            "-f",
            &page_s,
            "-l",
            &page_s,
            "-singlefile",
        ])
        .arg(&pdf)
        .arg(&prefix)
        .output()
        .map_err(|e| format!("pdftoppm tidak bisa dijalankan (poppler-utils): {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "render halaman {page} gagal: {}",
            err.trim().chars().take(160).collect::<String>()
        ));
    }
    let produced = prefix.with_extension("tmp.png");
    let produced = if produced.is_file() {
        produced
    } else {
        // Some pdftoppm versions append `.png` to the whole prefix.
        let alt = dir.join(format!(".page-{:04}.tmp.png", page));
        if alt.is_file() {
            alt
        } else {
            return Err(format!("render halaman {page}: file PNG tidak dihasilkan"));
        }
    };
    fs::rename(&produced, &out).map_err(|e| format!("simpan halaman {page}: {e}"))?;
    Ok(out)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn markdown_to_html(md: &str) -> String {
    use pulldown_cmark::{html, Options, Parser};
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    let parser = Parser::new_ext(md, opts);
    let mut out = String::new();
    html::push_html(&mut out, parser);
    out
}

const DOC_CSS: &str = r#"
@page { size: A4; margin: 16mm 17mm; }
* { box-sizing: border-box; }
html { -webkit-print-color-adjust: exact; print-color-adjust: exact; }
body { margin: 0; color: #1c2230; background: #ffffff;
  font-family: "Inter", "Noto Sans", "Segoe UI", system-ui, sans-serif;
  font-size: 13.2px; line-height: 1.58; overflow-wrap: anywhere; }
h1 { font-size: 26px; line-height: 1.2; margin: 0 0 10px; letter-spacing: -0.02em; }
h2 { font-size: 19px; line-height: 1.25; margin: 22px 0 8px; border-bottom: 1px solid #e4e8ef; padding-bottom: 5px; }
h3 { font-size: 15.5px; margin: 18px 0 6px; }
h4 { font-size: 13.8px; margin: 14px 0 5px; }
p { margin: 8px 0; }
a { color: #0b66c3; text-decoration: none; }
ul, ol { margin: 8px 0 10px; padding-left: 24px; }
li { margin: 3px 0; }
blockquote { margin: 12px 0; padding: 8px 14px; border-left: 3px solid #7aa7d8; background: #f5f8fc; color: #354056; }
code { font-family: "JetBrains Mono", "Noto Sans Mono", ui-monospace, monospace; font-size: 0.88em;
  background: #f2f4f8; border-radius: 4px; padding: 1px 4px; }
pre { margin: 12px 0; padding: 12px 14px; background: #f5f6f9; border: 1px solid #e4e8ef; border-radius: 8px;
  white-space: pre-wrap; overflow-wrap: anywhere; word-break: break-word; font-size: 10.6px; line-height: 1.5; }
pre code { background: transparent; padding: 0; font-size: inherit; }
table { border-collapse: collapse; width: 100%; margin: 12px 0; font-size: 11.4px; }
th, td { border: 1px solid #d9dfe8; padding: 5px 7px; text-align: left; vertical-align: top; }
th { background: #f0f3f8; font-weight: 600; }
img { max-width: 100%; height: auto; }
hr { border: 0; border-top: 1px solid #e4e8ef; margin: 18px 0; }
.doc-head { font-size: 11px; letter-spacing: 0.08em; text-transform: uppercase; color: #77839a; margin-bottom: 14px; }
pre.plain { font-size: 11.4px; }
"#;

/// Strip `<script>…</script>` (case-insensitive) from raw HTML before printing.
/// Chromium's `--blink-settings=scriptEnabled=false` silently prevents
/// `--print-to-pdf` from producing output, so JS is removed in the HTML itself
/// instead (Markdown/text paths never contain scripts anyway).
fn strip_html_scripts(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if lower[i..].starts_with("<script") {
            if let Some(end) = lower[i..].find("</script>") {
                i += end + "</script>".len();
                continue;
            }
            break;
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn document_html(title: &str, body: &str, raw_html: bool, plain: bool) -> String {
    let t = html_escape(title);
    let content = if raw_html {
        strip_html_scripts(body)
    } else if plain {
        format!(
            "<h1>{}</h1><pre class=\"plain\">{}</pre>",
            t,
            html_escape(body)
        )
    } else {
        format!("<div class=\"doc-head\">{}</div>{}", t, body)
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title><style>{}</style></head><body>{}</body></html>",
        t, DOC_CSS, content
    )
}

fn find_bin(names: &[&str]) -> Option<PathBuf> {
    for n in names {
        if let Ok(path) = std::env::var("PATH") {
            for dir in path.split(':') {
                let p = Path::new(dir).join(n);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn chromium_bin(cfg: &DocumentsConfig) -> Option<PathBuf> {
    let custom = cfg.chromium_bin.trim();
    if !custom.is_empty() {
        let p = crate::config::expand_tilde(custom);
        if p.is_file() {
            return Some(p);
        }
    }
    find_bin(&[
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "brave-browser",
    ])
}

fn html_to_pdf(cfg: &DocumentsConfig, html: &Path, pdf: &Path) -> Result<(), String> {
    let chrome = chromium_bin(cfg).ok_or_else(|| {
        "Chromium tidak ditemukan untuk render Markdown/teks ke PDF (install chromium atau set documents.chromium_bin).".to_string()
    })?;
    let url = format!("file://{}", html.display());
    let out = Command::new(&chrome)
        .args([
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--no-pdf-header-footer",
            &format!("--print-to-pdf={}", pdf.display()),
            &url,
        ])
        .output()
        .map_err(|e| format!("Chromium gagal dijalankan: {e}"))?;
    if !out.status.success() || !pdf.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.trim().chars().rev().take(220).collect::<String>();
        return Err(format!(
            "Chromium gagal membuat PDF: {}",
            tail.chars().rev().collect::<String>()
        ));
    }
    Ok(())
}

fn validate_pdf(pdf: &Path, cfg: &DocumentsConfig) -> Result<u32, String> {
    let pages = probe_pages(pdf)?;
    if pages > cfg.max_pages() {
        return Err(max_pages_error(pages, cfg));
    }
    Ok(pages)
}

fn existing_valid(dir: &Path, cfg: &DocumentsConfig) -> Option<DocMeta> {
    let meta = fs::read_to_string(dir.join("meta.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<DocMeta>(&t).ok())?;
    if meta.pages == 0 || meta.pages > cfg.max_pages() || !Path::new(&meta.pdf).is_file() {
        return None;
    }
    Some(meta)
}

/// Prepare a native overlay document from a local path (PDF / Office /
/// Markdown / text / HTML). Returns the metadata; pages are rendered lazily.
pub(crate) fn prepare_path(
    cfg: &DocumentsConfig,
    path: &Path,
    title_override: &str,
) -> Result<DocMeta, String> {
    let kind = classify(path).ok_or_else(|| "format dokumen tidak didukung overlay".to_string())?;
    let src = fs::canonicalize(path).map_err(|e| format!("dokumen tidak ditemukan: {e}"))?;
    let st = fs::metadata(&src).map_err(|e| format!("stat dokumen: {e}"))?;
    if !st.is_file() {
        return Err("path dokumen bukan file".into());
    }
    if st.len() > MAX_SOURCE_BYTES {
        return Err("dokumen terlalu besar (>8 MB); dibuka di jendela.".into());
    }
    cleanup_cache(cfg);
    let mtime = st
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let src_s = src.to_string_lossy().to_string();
    let doc_id = stable_id(&[
        kind.as_str(),
        &src_s,
        &st.len().to_string(),
        &mtime.to_string(),
        &cfg.render_width().to_string(),
    ]);
    let dir = doc_dir(cfg, &doc_id);
    let title = if title_override.trim().is_empty() {
        title_from_path(&src)
    } else {
        title_override.trim().to_string()
    };
    if let Some(mut meta) = existing_valid(&dir, cfg) {
        meta.title = title;
        meta.last_used = now_secs();
        let _ = write_meta(&dir, &meta);
        let _ = render_page(cfg, &doc_id, 1);
        return Ok(meta);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("buat cache dokumen: {e}"))?;
    let (pdf, pages, meta_title) = match kind {
        DocKind::Pdf => {
            let pages = validate_pdf(&src, cfg)?;
            (src.clone(), pages, title.clone())
        }
        DocKind::Office => {
            if !crate::media::office::libreoffice_available() {
                return Err(
                    "LibreOffice (soffice) belum terpasang; dokumen Office butuh LibreOffice agar tampil sebagai slide overlay. Buka di jendela atau install LibreOffice."
                        .into(),
                );
            }
            let office_cache = cache_root(cfg).join("_office");
            let preview = crate::media::office::load(&src, &office_cache).map_err(|e| e.message)?;
            let (converted, pages, ptitle) = match preview {
                crate::media::office::OfficePreview::Pdf { path, pages, title } => {
                    let pages = if pages > 0 {
                        pages
                    } else {
                        probe_pages(&path)?
                    };
                    (path, pages, title)
                }
                crate::media::office::OfficePreview::Markdown { .. } => {
                    return Err(
                        "LibreOffice gagal mengonversi dokumen Office (hanya ekstraksi teks dasar); dibuka di jendela."
                            .into(),
                    );
                }
            };
            if pages > cfg.max_pages() {
                return Err(max_pages_error(pages, cfg));
            }
            let dest = dir.join("source.pdf");
            fs::copy(&converted, &dest).map_err(|e| format!("salin PDF hasil konversi: {e}"))?;
            let title = if title_override.trim().is_empty() {
                ptitle.filter(|t| !t.trim().is_empty()).unwrap_or(title)
            } else {
                title
            };
            (dest, pages, title)
        }
        DocKind::Markdown | DocKind::Text | DocKind::Html => {
            let raw = fs::read_to_string(&src)
                .map_err(|e| format!("baca dokumen: {e} (hanya file teks UTF-8)"))?;
            let body = if kind == DocKind::Markdown {
                markdown_to_html(&raw)
            } else {
                raw
            };
            let html = document_html(&title, &body, kind == DocKind::Html, kind == DocKind::Text);
            let html_path = dir.join("source.html");
            fs::write(&html_path, html).map_err(|e| format!("tulis HTML: {e}"))?;
            let pdf_path = dir.join("source.pdf");
            html_to_pdf(cfg, &html_path, &pdf_path)?;
            let pages = validate_pdf(&pdf_path, cfg)?;
            (pdf_path, pages, title)
        }
    };
    let now = now_secs();
    let meta = DocMeta {
        doc_id: doc_id.clone(),
        title: meta_title,
        kind: kind.as_str().to_string(),
        pages,
        pdf: pdf.to_string_lossy().to_string(),
        created: now,
        last_used: now,
    };
    write_meta(&dir, &meta)?;
    render_page(cfg, &doc_id, 1)?;
    Ok(meta)
}

/// Prepare a document from inline Markdown (e.g. `tampilkan` content). Pages
/// are rendered via Chromium HTML -> PDF and cached by content hash.
pub(crate) fn prepare_markdown(
    cfg: &DocumentsConfig,
    title: &str,
    markdown: &str,
) -> Result<DocMeta, String> {
    if markdown.trim().is_empty() {
        return Err("konten Markdown kosong".into());
    }
    cleanup_cache(cfg);
    let title = if title.trim().is_empty() {
        "Dokumen".to_string()
    } else {
        title.trim().to_string()
    };
    let doc_id = stable_id(&[
        "markdown",
        &title,
        markdown,
        &cfg.render_width().to_string(),
    ]);
    let dir = doc_dir(cfg, &doc_id);
    if let Some(meta) = existing_valid(&dir, cfg) {
        let _ = touch_meta(cfg, &doc_id);
        let _ = render_page(cfg, &doc_id, 1);
        return Ok(meta);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("buat cache dokumen: {e}"))?;
    let html = document_html(&title, &markdown_to_html(markdown), false, false);
    let html_path = dir.join("source.html");
    fs::write(&html_path, html).map_err(|e| format!("tulis HTML: {e}"))?;
    let pdf_path = dir.join("source.pdf");
    html_to_pdf(cfg, &html_path, &pdf_path)?;
    let pages = validate_pdf(&pdf_path, cfg)?;
    let now = now_secs();
    let meta = DocMeta {
        doc_id: doc_id.clone(),
        title,
        kind: "markdown".into(),
        pages,
        pdf: pdf_path.to_string_lossy().to_string(),
        created: now,
        last_used: now,
    };
    write_meta(&dir, &meta)?;
    render_page(cfg, &doc_id, 1)?;
    Ok(meta)
}

/// Build the gallery layer for a document, including only pages that are
/// already rendered (others have `src:""` and trigger QML `doc_page`).
pub(crate) fn build_layer(
    cfg: &DocumentsConfig,
    doc_id: &str,
    index: u32,
) -> Result<Value, String> {
    let meta = read_meta(cfg, doc_id)?;
    let dir = doc_dir(cfg, doc_id);
    let idx = index.min(meta.pages.saturating_sub(1));
    let mut items = Vec::with_capacity(meta.pages as usize);
    for i in 1..=meta.pages {
        let p = page_file(&dir, i);
        let src = if p.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            p.to_string_lossy().to_string()
        } else {
            String::new()
        };
        items.push(json!({"src": src}));
    }
    Ok(json!({
        "type": "gallery",
        "id": "doc",
        "doc_id": doc_id,
        "items": items,
        "index": idx,
        "loop": false,
        "thumbnails": false,
        "lazy": true,
    }))
}

fn scene_for(meta: &DocMeta, layer: Value) -> Value {
    json!({
        "mode": "interactive",
        "dim": 0.62,
        "close_on_click_outside": true,
        "watchdog_ms": 600000,
        "title": meta.title,
        "layers": [layer],
    })
}

fn show_prepared(shared: &Shared, cfg: &DocumentsConfig, meta: &DocMeta) -> Result<(), String> {
    // Ensure the first two pages exist before showing; later pages are lazy.
    render_page(cfg, &meta.doc_id, 1)?;
    if meta.pages > 1 {
        let _ = render_page(cfg, &meta.doc_id, 2);
    }
    let layer = build_layer(cfg, &meta.doc_id, 0)?;
    crate::overlay::show_scene(shared, scene_for(meta, layer))
}

/// Show a local document in the overlay (prepares conversion/cache + first
/// pages, then opens the slide gallery).
pub(crate) fn show_path_overlay(
    shared: &Shared,
    cfg: &DocumentsConfig,
    path: &Path,
    title: &str,
) -> Result<(), String> {
    let meta = prepare_path(cfg, path, title)?;
    show_prepared(shared, cfg, &meta)
}

/// Show inline Markdown in the overlay as HTML->PDF slides.
pub(crate) fn show_markdown_overlay(
    shared: &Shared,
    cfg: &DocumentsConfig,
    title: &str,
    markdown: &str,
) -> Result<(), String> {
    let meta = prepare_markdown(cfg, title, markdown)?;
    show_prepared(shared, cfg, &meta)
}

/// Handle a QML `doc_page` event: render the requested page + neighbours,
/// rebuild the layer and send an `update` patch (preserving the current page).
pub(crate) fn handle_page_event(
    shared: &Shared,
    cfg: &DocumentsConfig,
    doc_id: &str,
    index: u32,
) -> Result<(), String> {
    if doc_id.trim().is_empty() {
        return Ok(());
    }
    let meta = match read_meta(cfg, doc_id) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    let idx = index.min(meta.pages.saturating_sub(1));
    let debug = std::env::var_os("XYRION_DOC_DEBUG").is_some();
    if debug {
        eprintln!(
            "xyrion: doc_page render request index={} -> page {} (pages={})",
            index,
            idx + 1,
            meta.pages
        );
    }
    render_page(cfg, doc_id, idx + 1)?;
    // ±1 preload (best effort; a failed neighbour must not block the current page).
    if idx > 0 {
        let _ = render_page(cfg, doc_id, idx);
    }
    if idx + 1 < meta.pages {
        let _ = render_page(cfg, doc_id, idx + 2);
    }
    let layer = build_layer(cfg, doc_id, idx)?;
    if debug {
        let ready: Vec<String> = layer["items"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .filter(|(_, v)| !v["src"].as_str().unwrap_or("").is_empty())
                    .map(|(i, _)| (i + 1).to_string())
                    .collect()
            })
            .unwrap_or_default();
        eprintln!(
            "xyrion: doc_page update layer index={} ready=[{}]",
            idx,
            ready.join(",")
        );
    }
    crate::overlay::update_layer(shared, "doc", layer)
}

/// Remove cache entries older than TTL, then evict oldest until under the size
/// cap. Safe to call at any time; skips symlinks and non-directories. Returns
/// `(removed_docs, bytes_freed)`.
pub fn cleanup_cache(cfg: &DocumentsConfig) -> (u32, u64) {
    let now = now_secs();
    let ttl = u64::from(cfg.cache_ttl_days()).saturating_mul(86_400);
    let max_bytes = u64::from(cfg.cache_max_mb()).saturating_mul(1024 * 1024);
    cleanup_cache_at(cfg, now, ttl, max_bytes)
}

fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut newest = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.file_type().is_symlink() || !m.is_file() {
                continue;
            }
            bytes = bytes.saturating_add(m.len());
            if let Ok(t) = m.modified() {
                let s = t
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                newest = newest.max(s);
            }
        }
    }
    (bytes, newest)
}

fn cleanup_cache_at(cfg: &DocumentsConfig, now: u64, ttl: u64, max_bytes: u64) -> (u32, u64) {
    let root = cache_root(cfg);
    let Ok(rd) = fs::read_dir(&root) else {
        return (0, 0);
    };
    let mut entries: Vec<(PathBuf, u64, u64)> = Vec::new(); // dir, bytes, sort_time
    let mut removed = 0u32;
    let mut freed = 0u64;
    for ent in rd.flatten() {
        let p = ent.path();
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            continue;
        }
        if p.file_name().and_then(|n| n.to_str()) == Some("_office") {
            continue; // shared offline conversion cache, cleaned by media office TTL
        }
        let (bytes, newest) = dir_stats(&p);
        let meta_time = fs::read_to_string(p.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("last_used").and_then(|x| x.as_u64()));
        let sort_time = meta_time.unwrap_or(newest);
        if now.saturating_sub(sort_time) > ttl {
            if fs::remove_dir_all(&p).is_ok() {
                removed += 1;
                freed = freed.saturating_add(bytes);
            }
            continue;
        }
        entries.push((p, bytes, sort_time));
    }
    let mut total: u64 = entries.iter().map(|e| e.1).sum();
    if total > max_bytes {
        entries.sort_by_key(|e| e.2);
        for (p, bytes, _t) in entries {
            if total <= max_bytes {
                break;
            }
            if fs::remove_dir_all(&p).is_ok() {
                removed += 1;
                freed = freed.saturating_add(bytes);
                total = total.saturating_sub(bytes);
            }
        }
    }
    (removed, freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dir: &Path) -> DocumentsConfig {
        DocumentsConfig {
            cache_dir: dir.to_string_lossy().to_string(),
            ..DocumentsConfig::default()
        }
    }

    #[test]
    fn classify_supported_documents_and_reject_media() {
        for (p, k) in [
            ("a.pdf", DocKind::Pdf),
            ("a.docx", DocKind::Office),
            ("a.xlsx", DocKind::Office),
            ("a.pptx", DocKind::Office),
            ("a.odt", DocKind::Office),
            ("a.md", DocKind::Markdown),
            ("a.txt", DocKind::Text),
            ("a.rs", DocKind::Text),
            ("a.csv", DocKind::Text),
            ("a.json", DocKind::Text),
            ("a.html", DocKind::Html),
        ] {
            assert_eq!(classify(Path::new(p)), Some(k), "{p}");
        }
        for p in ["a.png", "a.jpg", "a.mp4", "a.mp3", "a.gif", "a.unknownext"] {
            assert_eq!(classify(Path::new(p)), None, "{p}");
        }
    }

    #[test]
    fn markdown_html_contains_structure_and_escapes_text() {
        let h = document_html(
            "Laporan <A>",
            &markdown_to_html("# Judul\n\n- satu\n- dua\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n**tebal** dan `kode`"),
            false,
            false,
        );
        assert!(h.contains("<h1>Judul</h1>"));
        assert!(h.contains("<table>"));
        assert!(h.contains("<strong>tebal</strong>"));
        assert!(h.contains("<code>kode</code>"));
        assert!(h.contains("Laporan &lt;A&gt;"));
        let plain = document_html("Teks", "<script>alert(1)</script>", false, true);
        assert!(plain.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!plain.contains("<script>alert(1)</script>"));
        let raw = document_html("HTML", "<p>halo</p>", true, false);
        assert!(raw.contains("<p>halo</p>"));
    }

    #[test]
    fn layer_lists_pages_and_reports_missing_as_empty() {
        let base = std::env::temp_dir().join(format!(
            "xyrion-doc-layer-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let c = cfg(&base);
        let id = "doc-test-layer";
        let d = doc_dir(&c, id);
        fs::create_dir_all(&d).unwrap();
        let pdf = base.join("x.pdf");
        fs::write(&pdf, b"%PDF-1.4\n").unwrap();
        write_meta(
            &d,
            &DocMeta {
                doc_id: id.into(),
                title: "T".into(),
                kind: "pdf".into(),
                pages: 3,
                pdf: pdf.to_string_lossy().to_string(),
                created: 1,
                last_used: 1,
            },
        )
        .unwrap();
        fs::write(page_file(&d, 2), b"png").unwrap();
        let layer = build_layer(&c, id, 9).unwrap();
        assert_eq!(layer["doc_id"], id);
        assert_eq!(layer["index"], 2); // clamped
        assert_eq!(layer["items"].as_array().unwrap().len(), 3);
        assert_eq!(layer["items"][0]["src"], "");
        assert!(!layer["items"][1]["src"].as_str().unwrap().is_empty());
        assert_eq!(layer["items"][2]["src"], "");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_cleanup_honours_ttl_and_size_cap() {
        let base = std::env::temp_dir().join(format!(
            "xyrion-doc-clean-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let c = cfg(&base);
        let mk = |id: &str, last: u64, bytes: usize| {
            let d = doc_dir(&c, id);
            fs::create_dir_all(&d).unwrap();
            write_meta(
                &d,
                &DocMeta {
                    doc_id: id.into(),
                    title: "T".into(),
                    kind: "pdf".into(),
                    pages: 1,
                    pdf: "/tmp/x.pdf".into(),
                    created: last,
                    last_used: last,
                },
            )
            .unwrap();
            fs::write(d.join("page-0001.png"), vec![0u8; bytes]).unwrap();
        };
        let now = 1_000_000u64;
        mk("old", now - 8 * 86_400, 100);
        mk("fresh", now - 100, 100);
        let ttl = 7 * 86_400;
        let (removed, freed) = cleanup_cache_at(&c, now, ttl, 10_000);
        assert_eq!(removed, 1);
        assert!(freed >= 100, "freed={freed} includes meta.json + page");
        assert!(!doc_dir(&c, "old").exists());
        assert!(doc_dir(&c, "fresh").exists());
        // Size cap: two 100-byte docs with a 150-byte cap -> oldest evicted.
        let d2 = doc_dir(&c, "oldest");
        fs::create_dir_all(&d2).unwrap();
        write_meta(
            &d2,
            &DocMeta {
                doc_id: "oldest".into(),
                title: "T".into(),
                kind: "pdf".into(),
                pages: 1,
                pdf: "/tmp/x.pdf".into(),
                created: 1,
                last_used: 1,
            },
        )
        .unwrap();
        fs::write(d2.join("page-0001.png"), vec![0u8; 100]).unwrap();
        // Each dir is ~235 bytes (meta + page), so a 300-byte cap keeps one.
        let (removed, _freed) = cleanup_cache_at(&c, now, ttl, 300);
        assert_eq!(removed, 1);
        assert!(!d2.exists());
        assert!(doc_dir(&c, "fresh").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn chromium_markdown_prepare_and_lazy_pages() {
        let base = std::env::temp_dir().join(format!(
            "xyrion-doc-chrome-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let c = cfg(&base);
        if chromium_bin(&c).is_none() || find_bin(&["pdftoppm"]).is_none() {
            eprintln!("skip: chromium/pdftoppm tidak tersedia");
            return;
        }
        // Long enough to span at least two A4 pages so lazy page 2 is real.
        let md = format!(
            "# Laporan Uji\n\n{}",
            "Halo **dunia** dari Xyrion.\n\n- satu\n- dua\n\n".repeat(80)
        );
        let meta = prepare_markdown(&c, "Laporan Uji", &md).expect("prepare markdown");
        assert_eq!(meta.kind, "markdown");
        assert!(meta.pages >= 2, "pages={}", meta.pages);
        assert!(page_file(&doc_dir(&c, &meta.doc_id), 1).is_file());
        // Lazy: page 1 was rendered in prepare; a later page renders on demand.
        let meta2 = prepare_markdown(&c, "Laporan Uji", &md).expect("cached prepare");
        assert_eq!(meta2.doc_id, meta.doc_id);
        let layer = build_layer(&c, &meta.doc_id, 0).unwrap();
        assert!(!layer["items"][0]["src"].as_str().unwrap().is_empty());
        let p2 = render_page(&c, &meta.doc_id, 2).expect("page 2 render");
        assert!(p2.is_file());
        let layer = build_layer(&c, &meta.doc_id, 1).unwrap();
        assert_eq!(layer["index"], 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pdf_prepare_uses_source_and_renders_pages() {
        let base = std::env::temp_dir().join(format!(
            "xyrion-doc-pdf-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let c = cfg(&base);
        if chromium_bin(&c).is_none()
            || find_bin(&["pdftoppm"]).is_none()
            || find_bin(&["pdfinfo"]).is_none()
        {
            eprintln!("skip: chromium/pdftoppm/pdfinfo tidak tersedia");
            return;
        }
        fs::create_dir_all(&base).unwrap();
        let html = base.join("src.html");
        fs::write(
            &html,
            "<html><head><meta charset='utf-8'></head><body><h1>Halaman 1</h1><p style='page-break-before:always'>Halaman 2</p></body></html>",
        )
        .unwrap();
        let pdf = base.join("src.pdf");
        html_to_pdf(&c, &html, &pdf).expect("html->pdf");
        let meta = prepare_path(&c, &pdf, "PDF Uji").expect("prepare pdf");
        assert_eq!(meta.kind, "pdf");
        assert_eq!(meta.pages, 2);
        assert_eq!(meta.title, "PDF Uji");
        assert!(page_file(&doc_dir(&c, &meta.doc_id), 1).is_file());
        let p2 = render_page(&c, &meta.doc_id, 2).expect("page 2");
        assert!(p2.is_file());
        let layer = build_layer(&c, &meta.doc_id, 0).unwrap();
        assert_eq!(layer["items"].as_array().unwrap().len(), 2);
        assert!(!layer["items"][1]["src"].as_str().unwrap().is_empty());
        let _ = fs::remove_dir_all(&base);
    }
}
