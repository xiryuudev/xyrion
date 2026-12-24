//! Media preview UI: media artifact viewer (image / audio / video / PDF /
//! Office / text / CSV / JSON / Markdown / gallery) and inline chat images.
//!
//! The heavy lifting (probing, decoding, PDF rasterisation, audio playback,
//! embedded video, text/CSV parsing, Office conversion) lives in
//! [`crate::media`]. This module is the egui front-end:
//!
//! * [`MediaUi::show_artifact`] fills the available area of a media artifact
//!   window with a header/info bar, the kind-specific viewer and — for
//!   galleries — a thumbnail strip with prev/next controls.
//! * [`MediaUi::inline_image`] renders `![alt](source)` images in chat and
//!   Markdown artifacts (implements [`InlineMediaHost`]).
//! * All decoding happens on background threads; results are sent over an
//!   `mpsc` channel and polled on the UI thread. Decoded images, audio data,
//!   PDF pages and thumbnails are kept in small LRU caches so reopening a
//!   file is instant while huge textures are dropped when no longer needed.
//!
//! The module is self-contained: it draws everything with `ui.painter()` and
//! standard egui widgets, using `crate::ui::theme` for the dark palette.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Frame, Label,
    Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::markdown::{self, InlineMediaHost, MarkdownCache};
use super::theme::{self, Theme};
use super::widgets;
use crate::i18n::Lang;
use crate::media::audio::{AudioData, AudioPlayer};
use crate::media::image::ImageData;
use crate::media::office::OfficePreview;
use crate::media::text::TextPreview;
use crate::media::video::MpvPlayer;
use crate::media::{self, MediaCtx, MediaInfo, MediaItem, MediaKind, MediaSpec, RgbaFrame};
use crate::state::Artifact;

// ─────────────────────────────── constants ──────────────────────────────────

/// Longest side decoded for inline chat images (artifacts use
/// [`media::MAX_IMAGE_DIM`], i.e. 4096, so 4K wallpapers stay crisp).
const INLINE_MAX_DIM: u32 = 1600;
/// Inline images are capped to this height (width is capped by the column).
const INLINE_MAX_HEIGHT: f32 = 420.0;
/// Inline error/placeholder chip widths.
const INLINE_CHIP_MIN_W: f32 = 160.0;
const INLINE_CHIP_MAX_W: f32 = 420.0;
/// Height reserved for the gallery strip below the viewer.
const GALLERY_RESERVE: f32 = 86.0;
/// Thumbnail tile size in the gallery strip.
const THUMB_TILE: Vec2 = Vec2::new(50.0, 46.0);
/// Decoded size for gallery thumbnails / video posters.
const THUMB_DIM: u32 = 160;
/// Natural page width (logical points) used to map PDF zoom factors to render
/// resolutions. A zoom of `1.0` means a 900 pt wide page.
const PDF_PAGE_W_PT: f32 = 900.0;
/// Default page aspect ratio (height / width) before the first page renders.
const PDF_DEFAULT_ASPECT: f32 = std::f32::consts::SQRT_2;
/// Video render size cap (the software renderer fills the requested size).
const VIDEO_MAX_W: f32 = 1280.0;
const VIDEO_MAX_H: f32 = 720.0;

/// Zoom limits (absolute display scale; image: image-px per point, PDF:
/// points per natural point where `1.0` = 900 pt page width).
const ZOOM_MIN: f32 = 0.05;
const ZOOM_MAX: f32 = 16.0;
const ZOOM_STEP: f32 = 1.25;
/// Seek step for keyboard arrow keys.
const SEEK_STEP_S: f64 = 5.0;
/// A session (artifact window) that has not been drawn for this long is
/// considered closed: its players are stopped and its state is dropped.
const SESSION_STALE: Duration = Duration::from_millis(2000);
/// Decoded image cache bounds (LRU).
const IMAGE_CACHE_MAX_ENTRIES: usize = 12;
const IMAGE_CACHE_MAX_BYTES: usize = 192 * 1024 * 1024;
/// PDF page cache bounds (LRU, textures + RGBA).
const PDF_CACHE_MAX_ENTRIES: usize = 8;
const PDF_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Thumbnail / poster cache bounds.
const THUMB_CACHE_MAX_ENTRIES: usize = 24;
const THUMB_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;
/// Maximum concurrent thumbnail decode threads.
const THUMB_MAX_CONCURRENT: usize = 6;
/// Soft display caps so huge text files stay responsive.
const TEXT_DISPLAY_MAX_CHARS: usize = 400_000;
const PLAIN_DISPLAY_MAX_LINES: usize = 4_000;

/// A request from inline media (chat / Markdown) to open a real artifact
/// window. Drained by the app each frame via [`MediaUi::take_open_requests`].
#[derive(Clone, Debug)]
pub struct MediaOpenRequest {
    pub title: Option<String>,
    pub sources: Vec<String>,
}

// ─────────────────────────────── bilingual labels ───────────────────────────

/// Visible labels for the media viewer, English / Indonesian.
fn tr(lang: Lang, key: &str) -> &'static str {
    match (lang, key) {
        (Lang::En, "open") => "Open",
        (Lang::Id, "open") => "Buka",
        (Lang::En, "copy") => "Copy",
        (Lang::Id, "copy") => "Salin",
        (Lang::En, "copied") => "Copied",
        (Lang::Id, "copied") => "Tersalin",
        (Lang::En, "fullscreen") => "Fullscreen",
        (Lang::Id, "fullscreen") => "Layar penuh",
        (Lang::En, "exit_fullscreen") => "Exit fullscreen",
        (Lang::Id, "exit_fullscreen") => "Keluar layar penuh",
        (Lang::En, "fit") => "Fit",
        (Lang::Id, "fit") => "Pas",
        (Lang::En, "actual") => "100%",
        (Lang::Id, "actual") => "100%",
        (Lang::En, "rotate") => "Rotate",
        (Lang::Id, "rotate") => "Putar",
        (Lang::En, "reset") => "Reset",
        (Lang::Id, "reset") => "Reset",
        (Lang::En, "zoom_in") => "Zoom in",
        (Lang::Id, "zoom_in") => "Perbesar",
        (Lang::En, "zoom_out") => "Zoom out",
        (Lang::Id, "zoom_out") => "Perkecil",
        (Lang::En, "rotate_hint") => "Rotate 90°",
        (Lang::Id, "rotate_hint") => "Putar 90°",
        (Lang::En, "reset_hint") => "Reset zoom, pan and rotation",
        (Lang::Id, "reset_hint") => "Reset zoom, geser, dan rotasi",
        (Lang::En, "fit_hint") => "Fit to window (F / 0)",
        (Lang::Id, "fit_hint") => "Sesuaikan jendela (F / 0)",
        (Lang::En, "actual_hint") => "Actual size (100%)",
        (Lang::Id, "actual_hint") => "Ukuran asli (100%)",
        (Lang::En, "open_hint") => "Open in external application",
        (Lang::Id, "open_hint") => "Buka di aplikasi eksternal",
        (Lang::En, "open_mpv") => "Open in mpv",
        (Lang::Id, "open_mpv") => "Buka di mpv",
        (Lang::En, "copy_hint") => "Copy path",
        (Lang::Id, "copy_hint") => "Salin path",
        (Lang::En, "fullscreen_hint") => "Toggle fullscreen",
        (Lang::Id, "fullscreen_hint") => "Alihkan layar penuh",
        (Lang::En, "play") => "Play",
        (Lang::Id, "play") => "Putar",
        (Lang::En, "pause") => "Pause",
        (Lang::Id, "pause") => "Jeda",
        (Lang::En, "prev") => "Prev",
        (Lang::Id, "prev") => "Sebelumnya",
        (Lang::En, "next") => "Next",
        (Lang::Id, "next") => "Berikutnya",
        (Lang::En, "volume") => "Vol",
        (Lang::Id, "volume") => "Vol",
        (Lang::En, "page") => "Page",
        (Lang::Id, "page") => "Halaman",
        (Lang::En, "pages") => "pages",
        (Lang::Id, "pages") => "halaman",
        (Lang::En, "page_singular") => "page",
        (Lang::Id, "page_singular") => "halaman",
        (Lang::En, "rows") => "rows",
        (Lang::Id, "rows") => "baris",
        (Lang::En, "row_singular") => "row",
        (Lang::Id, "row_singular") => "baris",
        (Lang::En, "cols") => "cols",
        (Lang::Id, "cols") => "kolom",
        (Lang::En, "col_singular") => "col",
        (Lang::Id, "col_singular") => "kolom",
        (Lang::En, "lines") => "lines",
        (Lang::Id, "lines") => "baris",
        (Lang::En, "line_singular") => "line",
        (Lang::Id, "line_singular") => "baris",
        (Lang::En, "frames") => "frames",
        (Lang::Id, "frames") => "frame",
        (Lang::En, "frame_singular") => "frame",
        (Lang::Id, "frame_singular") => "frame",
        (Lang::En, "delimiter") => "delim",
        (Lang::Id, "delimiter") => "pemisah",
        (Lang::En, "truncated") => "truncated",
        (Lang::Id, "truncated") => "dipotong",
        (Lang::En, "loading") => "Loading…",
        (Lang::Id, "loading") => "Memuat…",
        (Lang::En, "loading_image") => "Loading image…",
        (Lang::Id, "loading_image") => "Memuat gambar…",
        (Lang::En, "loading_audio") => "Loading audio…",
        (Lang::Id, "loading_audio") => "Memuat audio…",
        (Lang::En, "loading_video") => "Loading video…",
        (Lang::Id, "loading_video") => "Memuat video…",
        (Lang::En, "loading_pdf") => "Loading PDF…",
        (Lang::Id, "loading_pdf") => "Memuat PDF…",
        (Lang::En, "loading_office") => "Loading document…",
        (Lang::Id, "loading_office") => "Memuat dokumen…",
        (Lang::En, "loading_text") => "Loading text…",
        (Lang::Id, "loading_text") => "Memuat teks…",
        (Lang::En, "loading_done") => "Decoding on a background thread",
        (Lang::Id, "loading_done") => "Didekode di latar belakang",
        (Lang::En, "initializing_video") => "Starting video…",
        (Lang::Id, "initializing_video") => "Menyiapkan video…",
        (Lang::En, "rendering_page") => "Rendering page",
        (Lang::Id, "rendering_page") => "Merender halaman",
        (Lang::En, "error_title") => "Couldn't preview this file",
        (Lang::Id, "error_title") => "Tidak bisa menampilkan file ini",
        (Lang::En, "page_error") => "Couldn't render this page",
        (Lang::Id, "page_error") => "Tidak bisa merender halaman ini",
        (Lang::En, "retry") => "Retry",
        (Lang::Id, "retry") => "Coba lagi",
        (Lang::En, "retry_hint") => "Click to retry",
        (Lang::Id, "retry_hint") => "Klik untuk coba lagi",
        (Lang::En, "video_unavailable") => "Embedded video is unavailable",
        (Lang::Id, "video_unavailable") => "Video tertanam tidak tersedia",
        (Lang::En, "audio_unavailable") => "Audio output unavailable",
        (Lang::Id, "audio_unavailable") => "Output audio tidak tersedia",
        (Lang::En, "note") => "Note",
        (Lang::Id, "note") => "Catatan",
        (Lang::En, "no_items") => "No media to preview",
        (Lang::Id, "no_items") => "Tidak ada media untuk dipratinjau",
        (Lang::En, "no_rows") => "No rows",
        (Lang::Id, "no_rows") => "Tidak ada baris",
        (Lang::En, "empty_file") => "This file is empty",
        (Lang::Id, "empty_file") => "File ini kosong",
        (Lang::En, "open_image_hint") => "Click to open the preview",
        (Lang::Id, "open_image_hint") => "Klik untuk membuka pratinjau",
        (Lang::En, "image_error") => "image failed",
        (Lang::Id, "image_error") => "gambar gagal",
        (Lang::En, "kind_image") => "Image",
        (Lang::Id, "kind_image") => "Gambar",
        (Lang::En, "kind_audio") => "Audio",
        (Lang::Id, "kind_audio") => "Audio",
        (Lang::En, "kind_video") => "Video",
        (Lang::Id, "kind_video") => "Video",
        (Lang::En, "kind_pdf") => "PDF",
        (Lang::Id, "kind_pdf") => "PDF",
        (Lang::En, "kind_office") => "Document",
        (Lang::Id, "kind_office") => "Dokumen",
        (Lang::En, "kind_text") => "Text",
        (Lang::Id, "kind_text") => "Teks",
        (Lang::En, "kind_csv") => "CSV",
        (Lang::Id, "kind_csv") => "CSV",
        (Lang::En, "kind_json") => "JSON",
        (Lang::Id, "kind_json") => "JSON",
        (Lang::En, "kind_markdown") => "Markdown",
        (Lang::Id, "kind_markdown") => "Markdown",
        (Lang::En, "kind_unknown") => "File",
        (Lang::Id, "kind_unknown") => "File",
        (Lang::En, "play_hint") => "Play / pause",
        (Lang::Id, "play_hint") => "Putar / jeda",
        (Lang::En, "play_hint_keys") => "Space: play/pause · ←/→: ±5 s",
        (Lang::Id, "play_hint_keys") => "Spasi: putar/jeda · ←/→: ±5 dtk",
        (Lang::En, "gallery_hint") => "←/→: switch item",
        (Lang::Id, "gallery_hint") => "←/→: ganti item",
        (Lang::En, "pdf_hint") => "PageUp/PageDown: page",
        (Lang::Id, "pdf_hint") => "PageUp/PageDown: halaman",
        (Lang::En, "truncated_note") => "preview truncated",
        (Lang::Id, "truncated_note") => "pratinjau dipotong",
        _ => "",
    }
}

/// Localised label for a [`MediaKind`] badge.
fn kind_label(kind: MediaKind, lang: Lang) -> &'static str {
    tr(
        lang,
        match kind {
            MediaKind::Image => "kind_image",
            MediaKind::Audio => "kind_audio",
            MediaKind::Video => "kind_video",
            MediaKind::Pdf => "kind_pdf",
            MediaKind::Office => "kind_office",
            MediaKind::Text => "kind_text",
            MediaKind::Csv => "kind_csv",
            MediaKind::Json => "kind_json",
            MediaKind::Markdown => "kind_markdown",
            MediaKind::Unknown => "kind_unknown",
        },
    )
}

/// Short ASCII-ish glyph shown in gallery tiles when no thumbnail is ready.
fn kind_glyph(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "IMG",
        MediaKind::Audio => "AUD",
        MediaKind::Video => "VID",
        MediaKind::Pdf => "PDF",
        MediaKind::Office => "DOC",
        MediaKind::Text => "TXT",
        MediaKind::Csv => "CSV",
        MediaKind::Json => "{}",
        MediaKind::Markdown => "MD",
        MediaKind::Unknown => "?",
    }
}

/// Badge colour for a kind (matches the app's dark accent palette).
fn kind_color(kind: MediaKind, t: &Theme) -> Color32 {
    match kind {
        MediaKind::Image | MediaKind::Markdown => t.accent_bright,
        MediaKind::Audio => t.violet,
        MediaKind::Video | MediaKind::Csv => t.success,
        MediaKind::Pdf => t.error,
        MediaKind::Office | MediaKind::Json => t.warn,
        MediaKind::Text | MediaKind::Unknown => t.muted,
    }
}

/// Localised "Extension .jpg, but the content is WebP" warning.
fn mismatch_text(info: &MediaInfo, lang: Lang) -> Option<String> {
    if info.format_mismatch.is_none() {
        return None;
    }
    let ext = info
        .extension
        .as_deref()
        .map(|e| e.trim().trim_start_matches('.'))
        .filter(|e| !e.is_empty());
    match (ext, info.actual_format.trim()) {
        (Some(ext), actual) if !actual.is_empty() => Some(match lang {
            Lang::En => format!("Extension .{ext}, but the content is {actual}"),
            Lang::Id => format!("Ekstensi .{ext}, tetapi isinya {actual}"),
        }),
        _ => info.format_mismatch.clone(),
    }
}

/// Header info chips: format, dimensions, duration, pages, size, frames.
fn info_chips(info: &MediaInfo, lang: Lang) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if !info.actual_format.trim().is_empty() {
        out.push(info.actual_format.trim().to_string());
    }
    if let (Some(w), Some(h)) = (info.width, info.height) {
        if w > 0 && h > 0 {
            out.push(format!("{w}×{h}"));
        }
    }
    if let Some(d) = info.duration_s {
        if d > 0.0 {
            out.push(media::human_duration(d));
        }
    }
    if let Some(p) = info.pages {
        out.push(format!(
            "{p} {}",
            tr(lang, if p == 1 { "page_singular" } else { "pages" })
        ));
    }
    if let Some(b) = info.size_bytes {
        out.push(media::human_bytes(b));
    }
    for (label, value) in &info.details {
        if label.eq_ignore_ascii_case("animation") {
            let count = value
                .split_whitespace()
                .next()
                .filter(|n| n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty());
            if let Some(n) = count {
                out.push(format!(
                    "{n} {}",
                    tr(lang, if n == "1" { "frame_singular" } else { "frames" })
                ));
            }
        }
    }
    out
}

/// Extra chips derived from the loaded text preview (CSV dimensions /
/// delimiter / truncation, or line count for code/plain/JSON).
fn text_stats_chips(preview: &TextPreview, lang: Lang) -> Vec<String> {
    let mut out = Vec::new();
    match preview {
        TextPreview::Csv {
            headers,
            rows,
            delimiter,
            truncated,
        } => {
            let rows_n = rows.len();
            out.push(format!(
                "{rows_n} {}",
                tr(lang, if rows_n == 1 { "row_singular" } else { "rows" })
            ));
            let cols_n = csv_col_count(headers, rows);
            if cols_n > 0 {
                out.push(format!(
                    "{cols_n} {}",
                    tr(lang, if cols_n == 1 { "col_singular" } else { "cols" })
                ));
            }
            out.push(format!(
                "{} {}",
                tr(lang, "delimiter"),
                delimiter_label(*delimiter)
            ));
            if *truncated {
                out.push(tr(lang, "truncated").to_string());
            }
        }
        TextPreview::Code { text, .. } | TextPreview::Plain(text) | TextPreview::Json(text) => {
            let n = text.lines().count();
            if n > 1 {
                out.push(format!(
                    "{n} {}",
                    tr(lang, if n == 1 { "line_singular" } else { "lines" })
                ));
            }
        }
        TextPreview::Markdown(_) => {}
    }
    out
}

/// Readable delimiter name for the CSV info chips.
fn delimiter_label(delim: char) -> String {
    match delim {
        '\t' => "TAB".to_string(),
        '|' => "|".to_string(),
        ',' => ",".to_string(),
        ';' => ";".to_string(),
        other => other.to_string(),
    }
}

/// Hover-tooltip details for the info row.
fn details_text(info: &MediaInfo) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !info.mime.is_empty() {
        lines.push(format!("MIME: {}", info.mime));
    }
    if let Some(t) = info.title.as_ref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("Title: {t}"));
    }
    if let Some(a) = info.artist.as_ref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("Artist: {a}"));
    }
    for (k, v) in &info.details {
        lines.push(format!("{k}: {v}"));
    }
    lines.join("\n")
}

/// `"2 / 5"` gallery counter.
fn gallery_counter(index: usize, total: usize) -> String {
    if total == 0 {
        "0 / 0".to_string()
    } else {
        format!("{} / {}", index.min(total - 1) + 1, total)
    }
}

/// Wrap-around gallery navigation (`delta` is usually -1 or +1).
fn wrap_index(index: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let len_i = len as isize;
    (((index as isize + delta) % len_i) + len_i) as usize % len
}

/// Short single-line error summary for chips/cards.
fn short_error(msg: &str, max_chars: usize) -> String {
    let line = msg
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let (clipped, truncated) = clip_text(line, max_chars);
    if truncated {
        format!("{clipped}…")
    } else {
        clipped.to_string()
    }
}

/// File/URL display name for a raw source string.
fn source_display_name(source: &str) -> String {
    let clean = media::clean_source(source);
    let without_query = clean.split(['?', '#']).next().unwrap_or(&clean);
    let name = without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(without_query);
    if name.is_empty() {
        source.to_string()
    } else {
        name.to_string()
    }
}

// ─────────────────────────────── pure geometry / view helpers ───────────────

/// Natural size after rotating by `rotation * 90°` (clockwise).
fn rotated_size(size: Vec2, rotation: u8) -> Vec2 {
    if rotation % 2 == 1 {
        Vec2::new(size.y, size.x)
    } else {
        size
    }
}

/// Next rotation step in `0..4` (0°, 90°, 180°, 270°).
fn next_rotation(rotation: u8) -> u8 {
    (rotation + 1) % 4
}

/// Fit-to-area scale for an image/page of `base` natural size, never
/// upscaling past 100% (so small images stay crisp).
fn fit_scale(area: Vec2, base: Vec2, rotation: u8) -> f32 {
    let rotated = rotated_size(base, rotation);
    let (rw, rh) = (rotated.x, rotated.y);
    if !(area.x > 0.0 && area.y > 0.0 && rw > 0.0 && rh > 0.0) {
        return 1.0;
    }
    (area.x / rw).min(area.y / rh).min(1.0).max(0.01)
}

/// Clamp an absolute display scale into the supported zoom range.
fn clamp_zoom(scale: f32) -> f32 {
    if !scale.is_finite() {
        return 1.0;
    }
    scale.clamp(ZOOM_MIN, ZOOM_MAX)
}

/// Adjust `pan` so the image point under `cursor_offset` (relative to the
/// viewport centre) stays under the cursor while the scale changes from
/// `old_scale` to `new_scale`.
fn zoom_pan_adjust(pan: Vec2, cursor_offset: Vec2, old_scale: f32, new_scale: f32) -> Vec2 {
    if !(old_scale > 0.0) || !old_scale.is_finite() || !new_scale.is_finite() {
        return pan;
    }
    let image_point = (cursor_offset - pan) / old_scale;
    pan + image_point * (old_scale - new_scale)
}

/// Clamp `pan` so the content stays inside / creeps back toward the viewport.
/// An axis smaller than the viewport cannot be panned on that axis.
fn clamp_pan(pan: Vec2, rotated_display: Vec2, area: Vec2) -> Vec2 {
    let max_x = ((rotated_display.x - area.x) * 0.5).max(0.0);
    let max_y = ((rotated_display.y - area.y) * 0.5).max(0.0);
    Vec2::new(pan.x.clamp(-max_x, max_x), pan.y.clamp(-max_y, max_y))
}

/// Screen-space corners of a `size` rectangle centred at `center`, rotated
/// clockwise by `rotation * 90°`. Order matches the unrotated image corners:
/// top-left, top-right, bottom-right, bottom-left (so UVs stay 0..1 in that
/// order and the texture is rotated around the centre).
fn rotated_rect_corners(center: Pos2, size: Vec2, rotation: u8) -> [Pos2; 4] {
    let (hw, hh) = (size.x * 0.5, size.y * 0.5);
    let local = [
        Vec2::new(-hw, -hh),
        Vec2::new(hw, -hh),
        Vec2::new(hw, hh),
        Vec2::new(-hw, hh),
    ];
    let angle = (rotation % 4) as f32 * std::f32::consts::FRAC_PI_2;
    let (sin, cos) = angle.sin_cos();
    local.map(|p| {
        Pos2::new(
            center.x + p.x * cos - p.y * sin,
            center.y + p.x * sin + p.y * cos,
        )
    })
}

/// Target render width for a PDF page: keeps the raster at ~1.5x the display
/// size (for crisp text), clamped to 1000..=2400 and bucketed to 200 px so
/// small zoom changes reuse cached pages.
fn pdf_target_width(display_scale: f32, pixels_per_point: f32) -> u32 {
    let scale = if display_scale.is_finite() && display_scale > 0.0 {
        display_scale
    } else {
        1.0
    };
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let raw = PDF_PAGE_W_PT * scale * ppp * 1.5;
    let bucket = (raw / 200.0).round() * 200.0;
    bucket.clamp(1000.0, 2400.0) as u32
}

/// Cache key for a rendered PDF page.
fn pdf_cache_key(pdf_path: &str, page: u32, target_w: u32) -> String {
    format!("pdf:{pdf_path}:{page}:{target_w}")
}

/// Cache key for a gallery thumbnail / video poster.
fn thumb_cache_key(source: &str) -> String {
    format!("thumb:{source}")
}

/// Compute the on-screen rectangle for `aspect` (width / height) letterboxed
/// inside `area`.
fn letterbox_rect(area: Rect, aspect: f32) -> Rect {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        16.0 / 9.0
    };
    let aw = area.width().max(1.0);
    let ah = area.height().max(1.0);
    let area_aspect = aw / ah;
    if area_aspect > aspect {
        let w = ah * aspect;
        Rect::from_center_size(area.center(), Vec2::new(w, ah))
    } else {
        let h = aw / aspect;
        Rect::from_center_size(area.center(), Vec2::new(aw, h))
    }
}

/// Pixel size to request from the video renderer for a display rectangle,
/// capped at 1280×720 and never below 64 px on either side.
fn video_render_dims(display: Vec2, pixels_per_point: f32) -> (u32, u32) {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let mut w = (display.x * ppp).max(1.0);
    let mut h = (display.y * ppp).max(1.0);
    let factor = (VIDEO_MAX_W / w).min(VIDEO_MAX_H / h).min(1.0);
    w *= factor;
    h *= factor;
    (
        (w.round() as u32).clamp(64, VIDEO_MAX_W as u32),
        (h.round() as u32).clamp(64, VIDEO_MAX_H as u32),
    )
}

/// Clamp a seek target to `0..=duration`.
fn seek_target(pos: f64, duration: f64, delta: f64) -> f64 {
    let mut t = pos + delta;
    if !t.is_finite() {
        t = 0.0;
    }
    if duration.is_finite() && duration > 0.0 {
        t.clamp(0.0, duration)
    } else {
        t.max(0.0)
    }
}

// ─────────────────────────────── text helpers ───────────────────────────────

/// Clip `text` to at most `max_chars` characters (UTF-8 safe). Returns the
/// clipped slice and whether anything was cut off.
fn clip_text(text: &str, max_chars: usize) -> (&str, bool) {
    // Fast path: a string no longer (in bytes) than `max_chars` cannot have
    // more than `max_chars` characters.
    if text.len() <= max_chars {
        return (text, false);
    }
    let mut count = 0usize;
    for (idx, _ch) in text.char_indices() {
        if count >= max_chars {
            return (&text[..idx], true);
        }
        count += 1;
    }
    (text, false)
}

/// Like [`clip_text`], but also stops after `max_lines` lines.
fn clip_text_lines(text: &str, max_chars: usize, max_lines: usize) -> (&str, bool) {
    let (base, mut truncated) = clip_text(text, max_chars);
    let mut end = 0usize;
    let mut count = 0usize;
    for line in base.split_inclusive('\n') {
        if count >= max_lines {
            truncated = true;
            break;
        }
        end += line.len();
        count += 1;
    }
    (&base[..end], truncated)
}

/// Wrap `text` in a Markdown code fence using a fence longer than any
/// backtick run inside the body so the content can never break out.
fn fence_markdown(text: &str, language: Option<&str>) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence_len = (longest + 1).max(3);
    let fence: String = std::iter::repeat('`').take(fence_len).collect();
    let lang = language.unwrap_or("").trim();
    format!("{fence}{lang}\n{text}\n{fence}")
}

// ─────────────────────────────── CSV sizing ─────────────────────────────────

/// Number of columns in a CSV preview (max of header and row widths).
fn csv_col_count(headers: &[String], rows: &[Vec<String>]) -> usize {
    let mut cols = headers.len();
    for r in rows.iter().take(200) {
        cols = cols.max(r.len());
    }
    cols
}

/// Estimated pixel widths for CSV columns (clamped 64..=280).
fn csv_column_widths(headers: &[String], rows: &[Vec<String>], cols: usize) -> Vec<f32> {
    let mut widths = vec![64.0f32; cols];
    let mut consider = |c: usize, s: &str| {
        if c >= cols {
            return;
        }
        let chars = s.chars().count().min(40);
        let w = chars as f32 * 6.6 + 22.0;
        if w > widths[c] {
            widths[c] = w;
        }
    };
    for (i, h) in headers.iter().enumerate() {
        consider(i, h);
    }
    for r in rows.iter().take(200) {
        for (i, cell) in r.iter().enumerate() {
            consider(i, cell);
        }
    }
    widths.into_iter().map(|w| w.clamp(64.0, 280.0)).collect()
}

// ─────────────────────────────── view transform ─────────────────────────────

/// Zoom / pan / rotation state shared by the image and PDF viewers.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ViewTransform {
    /// When true the content fits the viewport and `zoom` is ignored.
    fit: bool,
    /// Absolute display scale when `fit == false` (image: px per point; PDF:
    /// points per natural point, `1.0` = 900 pt page width).
    zoom: f32,
    /// Offset from the viewport centre, in points.
    pan: Vec2,
    /// Clockwise rotation in 90° steps (`0..=3`).
    rotation: u8,
}

impl Default for ViewTransform {
    fn default() -> Self {
        Self {
            fit: true,
            zoom: 1.0,
            pan: Vec2::ZERO,
            rotation: 0,
        }
    }
}

impl ViewTransform {
    /// Current display scale for a natural `base` size inside `area`.
    fn effective_scale(&self, area: Vec2, base: Vec2) -> f32 {
        if self.fit {
            fit_scale(area, base, self.rotation)
        } else {
            clamp_zoom(self.zoom)
        }
    }

    /// Multiply the current scale by `factor`, keeping the point under
    /// `anchor` (relative to the viewport centre) fixed.
    fn zoom_by(&mut self, area: Vec2, base: Vec2, factor: f32, anchor: Vec2) {
        let old = self.effective_scale(area, base);
        let new = clamp_zoom(old * factor);
        if (new - old).abs() < 1e-6 {
            return;
        }
        let rotated = rotated_size(base * new, self.rotation);
        self.pan = clamp_pan(zoom_pan_adjust(self.pan, anchor, old, new), rotated, area);
        self.fit = false;
        self.zoom = new;
    }

    fn set_fit(&mut self) {
        self.fit = true;
        self.pan = Vec2::ZERO;
    }

    fn set_actual(&mut self) {
        self.fit = false;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    fn rotate(&mut self) {
        self.rotation = next_rotation(self.rotation);
        self.pan = Vec2::ZERO;
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// A zoom / rotate action requested by a header button and applied by the
/// content renderer (which knows the real viewport size).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewAction {
    Fit,
    Actual,
    ZoomIn,
    ZoomOut,
    Rotate,
    Reset,
}

fn apply_view_action(view: &mut ViewTransform, area: Vec2, base: Vec2, action: ViewAction) {
    match action {
        ViewAction::Fit => view.set_fit(),
        ViewAction::Actual => view.set_actual(),
        ViewAction::ZoomIn => view.zoom_by(area, base, ZOOM_STEP, Vec2::ZERO),
        ViewAction::ZoomOut => view.zoom_by(area, base, 1.0 / ZOOM_STEP, Vec2::ZERO),
        ViewAction::Rotate => view.rotate(),
        ViewAction::Reset => view.reset(),
    }
}

/// Keyboard snapshot; only read when no widget has keyboard focus so we
/// never steal keys from a text field.
#[derive(Clone, Copy, Default)]
struct Keys {
    space: bool,
    left: bool,
    right: bool,
    page_up: bool,
    page_down: bool,
    plus: bool,
    equals: bool,
    minus: bool,
    zero: bool,
    rotate: bool,
}

impl Keys {
    fn read(ui: &Ui) -> Self {
        ui.input(|i| Self {
            space: i.key_pressed(egui::Key::Space),
            left: i.key_pressed(egui::Key::ArrowLeft),
            right: i.key_pressed(egui::Key::ArrowRight),
            page_up: i.key_pressed(egui::Key::PageUp),
            page_down: i.key_pressed(egui::Key::PageDown),
            plus: i.key_pressed(egui::Key::Plus),
            equals: i.key_pressed(egui::Key::Equals),
            minus: i.key_pressed(egui::Key::Minus),
            zero: i.key_pressed(egui::Key::Num0),
            rotate: i.key_pressed(egui::Key::R),
        })
    }
}

/// Which viewport actions the header should offer for the current item.
fn view_snapshot(viewer: &ViewerState) -> Option<ViewTransform> {
    if let Some(pdf) = viewer.pdf.as_ref() {
        Some(pdf.view)
    } else if viewer.kind == MediaKind::Image {
        Some(viewer.image.view)
    } else {
        None
    }
}

// ─────────────────────────────── caches ─────────────────────────────────────

/// A decoded image plus lazily-uploaded egui textures (one per frame).
struct CachedImage {
    /// Local effective path (resolved, or the remote cache file).
    path: String,
    /// Source used when opening this image in a real artifact window (URL for
    /// remote images, resolved path for local ones).
    open_source: String,
    frames: Vec<RgbaFrame>,
    textures: Vec<Option<egui::TextureHandle>>,
    width: u32,
    height: u32,
    bytes: usize,
}

/// LRU cache for decoded images (bounded by entry count and RGBA bytes).
struct ImageCache {
    entries: HashMap<String, CachedImage>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl ImageCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&self, key: &str) -> Option<&CachedImage> {
        self.entries.get(key)
    }

    fn touch(&mut self, key: &str) {
        if self.entries.contains_key(key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_string());
        }
    }

    fn insert(&mut self, key: String, entry: CachedImage) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            self.order.retain(|k| k != &key);
        }
        self.total_bytes += entry.bytes;
        self.entries.insert(key.clone(), entry);
        self.order.push_back(key);
        self.evict();
    }

    fn evict(&mut self) {
        while self.entries.len() > IMAGE_CACHE_MAX_ENTRIES
            || (self.total_bytes > IMAGE_CACHE_MAX_BYTES && self.entries.len() > 1)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            }
        }
    }

    /// Ensure the texture for `frame` exists and return `(texture id, natural
    /// size in pixels)` for drawing.
    fn ensure_texture(
        &mut self,
        ctx: &egui::Context,
        key: &str,
        frame: usize,
    ) -> Option<(egui::TextureId, Vec2)> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.touch(key);
        let entry = self.entries.get_mut(key)?;
        if entry.frames.is_empty() {
            return None;
        }
        let idx = frame.min(entry.frames.len() - 1);
        if entry.textures.len() != entry.frames.len() {
            entry.textures.resize_with(entry.frames.len(), || None);
        }
        if entry.textures[idx].is_none() {
            let f = &entry.frames[idx];
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [f.width as usize, f.height as usize],
                &f.rgba,
            );
            let tex = ctx.load_texture(
                format!("xyrion-img-{key}-{idx}"),
                image,
                egui::TextureOptions::LINEAR,
            );
            entry.textures[idx] = Some(tex);
        }
        let f = &entry.frames[idx];
        Some((
            entry.textures[idx].as_ref()?.id(),
            Vec2::new(f.width as f32, f.height as f32),
        ))
    }
}

/// A single fully-decoded frame (PDF page / thumbnail / poster) + texture.
struct CachedFrame {
    frame: RgbaFrame,
    texture: Option<egui::TextureHandle>,
    bytes: usize,
}

/// Small LRU cache of single frames with lazy texture upload.
struct FrameCache {
    entries: HashMap<String, CachedFrame>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl FrameCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn get(&self, key: &str) -> Option<&CachedFrame> {
        self.entries.get(key)
    }

    fn touch(&mut self, key: &str) {
        if self.entries.contains_key(key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_string());
        }
    }

    fn insert(&mut self, key: String, frame: RgbaFrame) {
        let bytes = frame.rgba.len();
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            self.order.retain(|k| k != &key);
        }
        self.total_bytes += bytes;
        self.entries.insert(
            key.clone(),
            CachedFrame {
                frame,
                texture: None,
                bytes,
            },
        );
        self.order.push_back(key);
        self.evict();
    }

    fn evict(&mut self) {
        while self.entries.len() > self.max_entries
            || (self.total_bytes > self.max_bytes && self.entries.len() > 1)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            }
        }
    }

    /// Render target size in pixels, used for PDF page aspect/bookkeeping.
    fn ensure_texture(
        &mut self,
        ctx: &egui::Context,
        key: &str,
    ) -> Option<(egui::TextureId, Vec2)> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.touch(key);
        let entry = self.entries.get_mut(key)?;
        if entry.texture.is_none() {
            let f = &entry.frame;
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [f.width as usize, f.height as usize],
                &f.rgba,
            );
            entry.texture = Some(ctx.load_texture(
                format!("xyrion-frame-{key}"),
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
        let f = &entry.frame;
        Some((
            entry.texture.as_ref()?.id(),
            Vec2::new(f.width as f32, f.height as f32),
        ))
    }
}

/// Tiny insertion-ordered map with a hard capacity (used for decoded audio /
/// text / Office previews so opening many files doesn't grow memory forever).
struct LruMap<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
    cap: usize,
}

impl<V> LruMap<V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        if self.map.contains_key(key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_string());
        }
        self.map.get_mut(key)
    }

    fn insert(&mut self, key: String, value: V) {
        if self.map.contains_key(&key) {
            self.order.retain(|k| k != &key);
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        while self.map.len() > self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
    }

    fn remove(&mut self, key: &str) -> Option<V> {
        self.order.retain(|k| k != key);
        self.map.remove(key)
    }
}

// ─────────────────────────────── async messages ─────────────────────────────

/// Decoded audio kept in the cache. The raw samples are moved into the
/// [`AudioPlayer`] once it is created on the UI thread; peaks/metadata stay
/// available even if playback fails (e.g. no audio output device).
struct AudioEntry {
    data: Option<AudioData>,
    peaks: Vec<f32>,
    duration_s: f64,
    title: Option<String>,
    artist: Option<String>,
}

impl AudioEntry {
    fn new(data: AudioData) -> Self {
        Self {
            peaks: data.peaks.clone(),
            duration_s: data.duration_s,
            title: data.title.clone(),
            artist: data.artist.clone(),
            data: Some(data),
        }
    }
}

/// Payload of a fully-probed media item.
enum MediaPayload {
    Image(ImageData),
    Audio(AudioData),
    Video,
    Pdf,
    Office(OfficePreview),
    Text(TextPreview),
    Error(String),
}

/// Message sent from a background loader thread to the UI thread.
enum LoadedMsg {
    InlineImage {
        key: String,
        open_source: String,
        path: String,
        result: Result<ImageData, String>,
    },
    Media {
        key: String,
        info: MediaInfo,
        local_path: String,
        payload: MediaPayload,
    },
    Failed {
        key: String,
        error: String,
    },
    PdfPage {
        cache_key: String,
        result: Result<RgbaFrame, String>,
    },
    Thumb {
        cache_key: String,
        result: Result<RgbaFrame, String>,
    },
}

// ─────────────────────────────── viewer state ───────────────────────────────

/// Per-item image playback + view state.
struct ImageView {
    view: ViewTransform,
    frame: usize,
    anim_playing: bool,
    accum_ms: f32,
    last_tick: Option<Instant>,
}

impl Default for ImageView {
    fn default() -> Self {
        Self {
            view: ViewTransform::default(),
            frame: 0,
            anim_playing: true,
            accum_ms: 0.0,
            last_tick: None,
        }
    }
}

/// PDF viewer state (also used for Office documents rendered through PDF).
struct PdfView {
    pdf_path: String,
    pages: u32,
    /// 1-based current page.
    page: u32,
    view: ViewTransform,
    /// Page height / width (for laying out before the first raster arrives).
    aspect: f32,
}

impl PdfView {
    fn new(pdf_path: String, pages: u32) -> Self {
        Self {
            pdf_path,
            pages: pages.max(1),
            page: 1,
            view: ViewTransform::default(),
            aspect: PDF_DEFAULT_ASPECT,
        }
    }
}

/// Point the viewer at a PDF generated from an Office document (LibreOffice →
/// PDF path), replacing any previous PDF state when the path changes.
fn ensure_office_pdf_view(viewer: &mut ViewerState, pdf_path: &str, pages: u32) {
    if viewer.pdf.as_ref().map(|p| p.pdf_path.as_str()) != Some(pdf_path) {
        viewer.pdf = Some(PdfView::new(pdf_path.to_string(), pages));
    }
}

/// All state belonging to one viewer (one item of an artifact).
struct ViewerState {
    key: String,
    kind: MediaKind,
    image: ImageView,
    pdf: Option<PdfView>,
    /// Pending zoom action from a header button.
    zoom_action: Option<ViewAction>,
    // audio
    audio_player: Option<AudioPlayer>,
    audio_error: Option<String>,
    audio_volume: f32,
    audio_seek: Option<f64>,
    // video
    video_player: Option<MpvPlayer>,
    video_error: Option<String>,
    video_tex: Option<egui::TextureHandle>,
    video_force: bool,
    video_started: bool,
    video_render_dims: (u32, u32),
    video_seek: Option<f64>,
    video_volume: f32,
    video_dur: f64,
}

impl ViewerState {
    fn new(key: &str, kind: MediaKind) -> Self {
        Self {
            key: key.to_string(),
            kind,
            image: ImageView::default(),
            pdf: None,
            zoom_action: None,
            audio_player: None,
            audio_error: None,
            audio_volume: 0.8,
            audio_seek: None,
            video_player: None,
            video_error: None,
            video_tex: None,
            video_force: true,
            video_started: false,
            video_render_dims: (0, 0),
            video_seek: None,
            video_volume: 80.0,
            video_dur: 0.0,
        }
    }

    /// Stop audio/video playback when switching away from this item. Keeps
    /// the (paused, silent) audio player so switching back is instant; the
    /// video player is stopped and dropped because its SW renderer holds a
    /// native context.
    fn stop_playback(&mut self) {
        if let Some(mut player) = self.video_player.take() {
            player.stop();
        }
        self.video_started = false;
        self.video_force = true;
        if let Some(player) = self.audio_player.as_mut() {
            player.stop();
        }
        self.audio_seek = None;
        self.video_seek = None;
    }

    /// Stop playback and release players completely (artifact closed / app
    /// quitting) so cpal streams and libmpv contexts do not leak.
    fn drop_players(&mut self) {
        self.stop_playback();
        self.audio_player = None;
        self.video_player = None;
        self.video_tex = None;
    }
}

/// State for one open artifact window (addressed by `Artifact::id`). Keeping
/// sessions per artifact lets multiple media windows stay open at once; each
/// artifact keeps its own current item and per-item viewer states.
struct Session {
    artifact_id: u64,
    index: usize,
    /// `(item index, source)` currently displayed — used to detect switches.
    current_key: Option<String>,
    fullscreen: bool,
    copied_at: Option<Instant>,
    viewers: HashMap<usize, ViewerState>,
    last_seen: Instant,
}

impl Session {
    fn new(artifact_id: u64) -> Self {
        Self {
            artifact_id,
            index: 0,
            current_key: None,
            fullscreen: false,
            copied_at: None,
            viewers: HashMap::new(),
            last_seen: Instant::now(),
        }
    }
}

// ─────────────────────────────── MediaUi ────────────────────────────────────

/// Stateful media viewer widget shared by artifact windows and chat.
pub struct MediaUi {
    lang: Lang,
    tx: Sender<LoadedMsg>,
    rx: Receiver<LoadedMsg>,
    open_requests: Vec<MediaOpenRequest>,
    /// Cache keys with a background load in flight.
    pending: HashSet<String>,
    /// Load / decode errors keyed by cache key (also used by inline images).
    errors: HashMap<String, String>,
    /// Probed metadata keyed by item source.
    infos: HashMap<String, MediaInfo>,
    /// Resolved local path keyed by item source.
    local_paths: HashMap<String, String>,
    images: ImageCache,
    audio: LruMap<AudioEntry>,
    video_ready: HashSet<String>,
    pdf_ready: HashSet<String>,
    office: LruMap<OfficePreview>,
    texts: LruMap<TextPreview>,
    pdf_pages: FrameCache,
    pdf_loading: HashSet<String>,
    /// Errors for derived render jobs (PDF pages, thumbnails), keyed by their
    /// cache key.
    cache_errors: HashMap<String, String>,
    thumbs: FrameCache,
    thumb_loading: HashSet<String>,
    sessions: HashMap<u64, Session>,
    md_cache: MarkdownCache,
}

impl MediaUi {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<LoadedMsg>();
        Self {
            lang: Lang::En,
            tx,
            rx,
            open_requests: Vec::new(),
            pending: HashSet::new(),
            errors: HashMap::new(),
            infos: HashMap::new(),
            local_paths: HashMap::new(),
            images: ImageCache::new(),
            audio: LruMap::new(16),
            video_ready: HashSet::new(),
            pdf_ready: HashSet::new(),
            office: LruMap::new(8),
            texts: LruMap::new(12),
            pdf_pages: FrameCache::new(PDF_CACHE_MAX_ENTRIES, PDF_CACHE_MAX_BYTES),
            pdf_loading: HashSet::new(),
            cache_errors: HashMap::new(),
            thumbs: FrameCache::new(THUMB_CACHE_MAX_ENTRIES, THUMB_CACHE_MAX_BYTES),
            thumb_loading: HashSet::new(),
            sessions: HashMap::new(),
            md_cache: MarkdownCache::new(),
        }
    }

    /// Set the UI language used for visible labels (called each frame by the
    /// app from the resolved config language).
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// Take pending "open this in a media artifact" requests (inline image
    /// clicks). The app drains this every frame and forwards them to the
    /// backend `OpenMedia` message.
    pub fn take_open_requests(&mut self) -> Vec<MediaOpenRequest> {
        self.sweep_stale_except(None);
        std::mem::take(&mut self.open_requests)
    }

    /// Stop all audio/video players and drop viewer state (called on quit, or
    /// when all artifact windows are closed).
    pub fn stop_all(&mut self) {
        let sessions: Vec<Session> = self.sessions.drain().map(|(_, s)| s).collect();
        for mut sess in sessions {
            for viewer in sess.viewers.values_mut() {
                viewer.drop_players();
            }
        }
    }

    /// Stop and release the player(s) for one artifact window (call when the
    /// window is closed; stale sessions are also reaped automatically after a
    /// few seconds without being drawn).
    pub fn stop_artifact(&mut self, artifact_id: u64) {
        if let Some(mut sess) = self.sessions.remove(&artifact_id) {
            for viewer in sess.viewers.values_mut() {
                viewer.drop_players();
            }
        }
    }

    // ── artifact window ─────────────────────────────────────────────────────

    /// Render the media artifact inside `ui`, filling `ui.available_*`.
    pub fn show_artifact(&mut self, ui: &mut egui::Ui, art: &Artifact, mctx: &MediaCtx) {
        self.poll(ui.ctx());
        self.sweep_stale_except(Some(art.id));
        let Some(spec) = art.media.as_ref() else {
            ui.add(
                Label::new(
                    RichText::new(tr(self.lang, "no_items"))
                        .size(12.5)
                        .color(theme::MUTED),
                )
                .selectable(false),
            );
            return;
        };
        if spec.is_empty() {
            ui.add(
                Label::new(
                    RichText::new(tr(self.lang, "no_items"))
                        .size(12.5)
                        .color(theme::MUTED),
                )
                .selectable(false),
            );
            return;
        }
        let theme = theme_for(ui);
        let mut sess = self
            .sessions
            .remove(&art.id)
            .unwrap_or_else(|| Session::new(art.id));
        sess.last_seen = Instant::now();
        if sess.index >= spec.items.len() {
            sess.index = 0;
        }
        // F11 toggles fullscreen from the keyboard too (the header button does
        // the same). Handy for 4K images/PDF pages on tiling compositors.
        if ui.input(|i| i.key_pressed(egui::Key::F11)) {
            sess.fullscreen = !sess.fullscreen;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(sess.fullscreen));
            ui.ctx().request_repaint();
        }
        self.render_artifact(ui, &mut sess, spec, &theme, mctx);
        sess.last_seen = Instant::now();
        self.sessions.insert(art.id, sess);
    }

    fn render_artifact(
        &mut self,
        ui: &mut egui::Ui,
        sess: &mut Session,
        spec: &MediaSpec,
        theme: &Theme,
        mctx: &MediaCtx,
    ) {
        let items = &spec.items;
        if items.is_empty() {
            return;
        }
        let gallery = items.len() > 1;
        let idx = sess.index.min(items.len() - 1);
        let item = items[idx].clone();
        let key = item.source.clone();
        let kind_hint = self
            .infos
            .get(&key)
            .map(|i| i.kind)
            .filter(|k| *k != MediaKind::Unknown)
            .unwrap_or(item.kind);

        // Switching items: stop every player from the previous item and reset
        // the viewer when the source changed for the same gallery slot.
        if sess.current_key.as_deref() != Some(key.as_str()) {
            for v in sess.viewers.values_mut() {
                v.stop_playback();
            }
            let same = sess
                .viewers
                .get(&idx)
                .map(|v| v.key == key)
                .unwrap_or(false);
            if !same {
                sess.viewers.insert(idx, ViewerState::new(&key, item.kind));
            }
            sess.current_key = Some(key.clone());
        }
        let mut viewer = sess
            .viewers
            .remove(&idx)
            .unwrap_or_else(|| ViewerState::new(&key, item.kind));
        viewer.key = key.clone();
        viewer.kind = kind_hint;

        // Prepare PDF state before the header so zoom/page controls can show.
        if kind_hint == MediaKind::Pdf {
            self.ensure_pdf_view(&mut viewer, &key);
        } else if kind_hint == MediaKind::Office {
            if let Some(OfficePreview::Pdf { path, pages, .. }) = self.office.get(&key) {
                let p = path.to_string_lossy().to_string();
                ensure_office_pdf_view(&mut viewer, &p, *pages);
            }
        }

        // Kick off the background load / probe for the current item only.
        self.ensure_loaded(&item, mctx, ui.ctx());

        self.render_header(ui, sess, &mut viewer, &item, &key, kind_hint, spec, theme);
        ui.add_space(8.0);

        // Keyboard shortcuts: skip entirely while a widget has keyboard focus
        // (e.g. a tabbed-to button or a text field in a shared host).
        let focused = ui.ctx().memory(|m| m.focused().is_some());
        let keys = if focused {
            Keys::default()
        } else {
            Keys::read(ui)
        };

        // Gallery navigation with Left/Right (wraps around).
        let mut goto: Option<usize> = None;
        if gallery {
            if keys.left {
                goto = Some(wrap_index(idx, items.len(), -1));
            }
            if keys.right {
                goto = Some(wrap_index(idx, items.len(), 1));
            }
        }

        let avail = ui.available_size();
        let reserve = if gallery { GALLERY_RESERVE } else { 0.0 };
        let content_h = (avail.y - reserve).max(90.0);
        let content_w = avail.x.max(120.0);
        ui.allocate_ui_with_layout(
            Vec2::new(content_w, content_h),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.set_min_size(Vec2::new(content_w, content_h));
                ui.set_max_size(Vec2::new(content_w, content_h));
                self.render_content(
                    ui,
                    &mut viewer,
                    &item,
                    &key,
                    kind_hint,
                    theme,
                    mctx,
                    &keys,
                    gallery,
                );
            },
        );

        if gallery {
            ui.add_space(6.0);
            if let Some(next) = self.render_gallery_strip(ui, sess, idx, spec, theme, mctx) {
                goto = Some(next);
            }
        }

        if let Some(next) = goto {
            if next != idx && next < items.len() {
                // Stop the old item's player immediately; the switch itself is
                // handled at the top of the next frame.
                for v in sess.viewers.values_mut() {
                    v.stop_playback();
                }
                if let Some(mut old) = sess.viewers.remove(&idx) {
                    old.stop_playback();
                    sess.viewers.insert(idx, old);
                }
                sess.index = next;
                sess.current_key = None;
                ui.ctx().request_repaint();
            }
        }
        sess.viewers.insert(idx, viewer);
    }

    /// Header / info bar: title, kind badge, format chips + mismatch warning,
    /// open/copy/fullscreen actions and (for visual media) zoom controls.
    fn render_header(
        &mut self,
        ui: &mut egui::Ui,
        sess: &mut Session,
        viewer: &mut ViewerState,
        item: &MediaItem,
        key: &str,
        kind_hint: MediaKind,
        spec: &MediaSpec,
        theme: &Theme,
    ) {
        let lang = self.lang;
        let gallery = spec.items.len() > 1;
        let info = self.infos.get(key).cloned();
        let actual_kind = info
            .as_ref()
            .map(|i| i.kind)
            .filter(|k| *k != MediaKind::Unknown)
            .unwrap_or(kind_hint);
        let title = item.display_title();
        let mismatch = info.as_ref().and_then(|i| mismatch_text(i, lang));
        let details = info.as_ref().map(details_text).unwrap_or_default();
        let view_snap = view_snapshot(viewer);
        let visual_ready = view_snap.is_some();
        let is_anim = actual_kind == MediaKind::Image
            && self
                .images
                .get(key)
                .map(|e| e.frames.len() > 1)
                .unwrap_or(false);
        let anim_playing = viewer.image.anim_playing;
        let is_video = actual_kind == MediaKind::Video;
        let idx = sess.index;

        Frame::new()
            .fill(theme.panel)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // Row 1: badge, gallery counter, title, actions.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(7.0, 4.0);
                    let badge_color = kind_color(actual_kind, theme);
                    Frame::new()
                        .fill(theme::with_alpha(badge_color, 0.16))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(7, 2))
                        .show(ui, |ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(kind_label(actual_kind, lang))
                                        .size(10.0)
                                        .strong()
                                        .color(badge_color),
                                )
                                .selectable(false),
                            );
                        });
                    if gallery {
                        ui.add(
                            Label::new(
                                RichText::new(gallery_counter(idx, spec.items.len()))
                                    .size(11.0)
                                    .strong()
                                    .color(theme.accent_bright),
                            )
                            .selectable(false),
                        );
                    }
                    let reserve_actions = 300.0;
                    let title_w = (ui.available_width() - reserve_actions).max(70.0);
                    ui.add_sized(
                        [title_w, 20.0],
                        Label::new(RichText::new(&title).size(14.0).strong().color(theme.text))
                            .truncate()
                            .selectable(false),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        let fs_label = if sess.fullscreen {
                            tr(lang, "exit_fullscreen")
                        } else {
                            tr(lang, "fullscreen")
                        };
                        if small_button(ui, theme, fs_label, sess.fullscreen)
                            .on_hover_text(tr(lang, "fullscreen_hint"))
                            .clicked()
                        {
                            sess.fullscreen = !sess.fullscreen;
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                                    sess.fullscreen,
                                ));
                            ui.ctx().request_repaint();
                        }
                        let open_label = if is_video {
                            tr(lang, "open_mpv")
                        } else {
                            tr(lang, "open")
                        };
                        if small_button(ui, theme, open_label, false)
                            .on_hover_text(tr(lang, "open_hint"))
                            .clicked()
                        {
                            self.open_external(item, key);
                        }
                        let copied = sess
                            .copied_at
                            .map(|t| t.elapsed() < Duration::from_millis(1500))
                            .unwrap_or(false);
                        let copy_label = if copied {
                            tr(lang, "copied")
                        } else {
                            tr(lang, "copy")
                        };
                        if small_button(ui, theme, copy_label, copied)
                            .on_hover_text(tr(lang, "copy_hint"))
                            .clicked()
                        {
                            let target = self.open_target(item, key);
                            match crate::clipboard::copy_text(ui.ctx(), &target) {
                                crate::clipboard::CopyOutcome::WaylandVerified
                                | crate::clipboard::CopyOutcome::EguiFallback => {
                                    sess.copied_at = Some(Instant::now());
                                }
                                crate::clipboard::CopyOutcome::Failed => {
                                    crate::overlay::toast_global(
                                        crate::overlay::t_global("toast_copy_failed"),
                                        true,
                                    );
                                }
                            }
                            ui.ctx().request_repaint_after(Duration::from_millis(1600));
                        }
                    });
                });

                // Row 2: info chips (left) + zoom/rotate controls (right).
                ui.add_space(4.0);
                let mut chips: Vec<String> = Vec::new();
                match &info {
                    Some(i) => chips.extend(info_chips(i, lang)),
                    None => chips.push(kind_label(actual_kind, lang).to_string()),
                }
                if matches!(
                    actual_kind,
                    MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown
                ) {
                    if let Some(preview) = self.texts.get(key) {
                        chips.extend(text_stats_chips(preview, lang));
                    }
                }
                let info_line = chips.join("  ·  ");
                let controls_w = if visual_ready {
                    if is_anim {
                        370.0
                    } else {
                        320.0
                    }
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let info_w = (ui.available_width() - controls_w - 6.0).max(60.0);
                    let info_label =
                        Label::new(RichText::new(&info_line).size(11.5).color(theme.muted))
                            .truncate()
                            .selectable(false);
                    let info_resp = ui.add_sized([info_w, 18.0], info_label);
                    if !details.is_empty() {
                        info_resp.on_hover_text(details.clone());
                    }
                    if let Some(view) = view_snap {
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                            let mut act: Option<ViewAction> = None;
                            if small_button(ui, theme, tr(lang, "reset"), false)
                                .on_hover_text(tr(lang, "reset_hint"))
                                .clicked()
                            {
                                act = Some(ViewAction::Reset);
                            }
                            if small_button(ui, theme, tr(lang, "rotate"), false)
                                .on_hover_text(tr(lang, "rotate_hint"))
                                .clicked()
                            {
                                act = Some(ViewAction::Rotate);
                            }
                            if small_button(ui, theme, "+", false)
                                .on_hover_text(tr(lang, "zoom_in"))
                                .clicked()
                            {
                                act = Some(ViewAction::ZoomIn);
                            }
                            if small_button(ui, theme, "-", false)
                                .on_hover_text(tr(lang, "zoom_out"))
                                .clicked()
                            {
                                act = Some(ViewAction::ZoomOut);
                            }
                            let actual_active = !view.fit && (view.zoom - 1.0).abs() < 0.005;
                            if small_button(ui, theme, tr(lang, "actual"), actual_active)
                                .on_hover_text(tr(lang, "actual_hint"))
                                .clicked()
                            {
                                act = Some(ViewAction::Actual);
                            }
                            if small_button(ui, theme, tr(lang, "fit"), view.fit)
                                .on_hover_text(tr(lang, "fit_hint"))
                                .clicked()
                            {
                                act = Some(ViewAction::Fit);
                            }
                            if is_anim {
                                let anim_label = if anim_playing {
                                    tr(lang, "pause")
                                } else {
                                    tr(lang, "play")
                                };
                                if small_button(ui, theme, anim_label, anim_playing).clicked() {
                                    viewer.image.anim_playing = !viewer.image.anim_playing;
                                    viewer.image.last_tick = None;
                                    viewer.image.accum_ms = 0.0;
                                    ui.ctx().request_repaint();
                                }
                            }
                            if let Some(action) = act {
                                viewer.zoom_action = Some(action);
                                ui.ctx().request_repaint();
                            }
                        });
                    }
                });

                // Format / extension mismatch warning (e.g. `.jpg` holding WebP).
                if let Some(m) = mismatch {
                    ui.add_space(5.0);
                    Frame::new()
                        .fill(theme::with_alpha(theme.warn, 0.10))
                        .stroke(Stroke::new(1.0, theme::with_alpha(theme.warn, 0.38)))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.add(
                                Label::new(
                                    RichText::new(format!("⚠ {m}")).size(11.0).color(theme.warn),
                                )
                                .selectable(false),
                            );
                        });
                }
            });
    }

    // ── content dispatch ────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn render_content(
        &mut self,
        ui: &mut egui::Ui,
        viewer: &mut ViewerState,
        item: &MediaItem,
        key: &str,
        kind_hint: MediaKind,
        theme: &Theme,
        mctx: &MediaCtx,
        keys: &Keys,
        gallery: bool,
    ) {
        if let Some(err) = self.errors.get(key).cloned() {
            self.render_error_card(ui, theme, kind_hint, &err, item, key);
            return;
        }
        let kind = self
            .infos
            .get(key)
            .map(|i| i.kind)
            .filter(|k| *k != MediaKind::Unknown)
            .unwrap_or(kind_hint);
        viewer.kind = kind;
        let ready = match kind {
            MediaKind::Image => self.images.get(key).is_some(),
            MediaKind::Audio => self.audio.contains(key),
            MediaKind::Video => self.video_ready.contains(key),
            MediaKind::Pdf => self.pdf_ready.contains(key),
            MediaKind::Office => self.office.contains(key),
            MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
                self.texts.contains(key)
            }
            MediaKind::Unknown => false,
        };
        if !ready {
            self.render_loading(ui, theme, kind, item);
            return;
        }
        match kind {
            MediaKind::Image => self.render_image(ui, viewer, key, theme, keys),
            MediaKind::Audio => self.render_audio(ui, viewer, item, key, theme, keys, gallery),
            MediaKind::Video => self.render_video(ui, viewer, item, key, theme, keys, gallery),
            MediaKind::Pdf => {
                self.ensure_pdf_view(viewer, key);
                self.render_pdf(ui, viewer, theme, keys, gallery);
            }
            MediaKind::Office => {
                let Some(preview) = self.office.remove(key) else {
                    self.render_loading(ui, theme, kind, item);
                    return;
                };
                match &preview {
                    OfficePreview::Pdf { path, pages, .. } => {
                        let p = path.to_string_lossy().to_string();
                        ensure_office_pdf_view(viewer, &p, *pages);
                        self.render_pdf(ui, viewer, theme, keys, gallery);
                    }
                    OfficePreview::Markdown { text, note } => {
                        self.render_office_markdown(ui, text, note, theme, mctx);
                    }
                }
                self.office.insert(key.to_string(), preview);
            }
            MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
                let Some(preview) = self.texts.remove(key) else {
                    self.render_loading(ui, theme, kind, item);
                    return;
                };
                self.render_text(ui, &preview, item, key, theme, mctx);
                self.texts.insert(key.to_string(), preview);
            }
            MediaKind::Unknown => {
                self.render_error_card(
                    ui,
                    theme,
                    kind,
                    "Unsupported media type — open it in an external application.",
                    item,
                    key,
                );
            }
        }
    }

    /// Spinner card shown while a background probe/decode is in flight.
    fn render_loading(&self, ui: &mut egui::Ui, theme: &Theme, kind: MediaKind, item: &MediaItem) {
        let lang = self.lang;
        let size = ui.available_size();
        let full = Vec2::new(size.x.max(120.0), size.y.max(120.0));
        let key = match kind {
            MediaKind::Image => "loading_image",
            MediaKind::Audio => "loading_audio",
            MediaKind::Video => "loading_video",
            MediaKind::Pdf => "loading_pdf",
            MediaKind::Office => "loading_office",
            MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
                "loading_text"
            }
            MediaKind::Unknown => "loading",
        };
        ui.allocate_ui_with_layout(full, egui::Layout::top_down(Align::Center), |ui| {
            ui.set_min_size(full);
            ui.add_space((full.y * 0.5 - 54.0).max(8.0));
            ui.add(egui::Spinner::new().size(28.0).color(theme.accent));
            ui.add_space(8.0);
            ui.add(
                Label::new(RichText::new(tr(lang, key)).size(12.5).color(theme.muted))
                    .selectable(false),
            );
            ui.add(
                Label::new(
                    RichText::new(item.display_title())
                        .size(11.0)
                        .color(theme.faint),
                )
                .truncate()
                .selectable(false),
            );
            ui.add_space(2.0);
            ui.add(
                Label::new(
                    RichText::new(tr(lang, "loading_done"))
                        .size(10.5)
                        .color(theme.faint),
                )
                .selectable(false),
            );
        });
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }

    /// Error card with a readable message and an "Open external" escape hatch.
    fn render_error_card(
        &mut self,
        ui: &mut egui::Ui,
        theme: &Theme,
        kind: MediaKind,
        err: &str,
        item: &MediaItem,
        key: &str,
    ) {
        let lang = self.lang;
        let size = ui.available_size();
        let full = Vec2::new(size.x.max(120.0), size.y.max(120.0));
        let card_w = (full.x - 48.0).clamp(240.0, 560.0);
        let is_video = kind == MediaKind::Video;
        let mut open_ext = false;
        let mut open_mpv = false;
        ui.allocate_ui_with_layout(full, egui::Layout::top_down(Align::Center), |ui| {
            ui.set_min_size(full);
            ui.add_space((full.y * 0.5 - 92.0).max(8.0));
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0, theme::with_alpha(theme.error, 0.42)))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_max_width(card_w);
                    ui.vertical_centered(|ui| {
                        ui.add(
                            Label::new(
                                RichText::new(format!("⚠ {}", tr(lang, "error_title")))
                                    .size(14.0)
                                    .strong()
                                    .color(theme.error),
                            )
                            .selectable(false),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            Label::new(
                                RichText::new(short_error(err, 420))
                                    .size(12.0)
                                    .color(theme.muted),
                            )
                            .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            Label::new(
                                RichText::new(item.display_title())
                                    .size(10.5)
                                    .color(theme.faint),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                            if is_video {
                                if widgets::accent_button(ui, theme, tr(lang, "open_mpv"), true)
                                    .clicked()
                                {
                                    open_mpv = true;
                                }
                            }
                            let ext_label = if is_video {
                                tr(lang, "open")
                            } else {
                                tr(lang, "open")
                            };
                            if (if is_video {
                                widgets::ghost_button(ui, theme, ext_label, true)
                            } else {
                                widgets::accent_button(ui, theme, ext_label, true)
                            })
                            .clicked()
                            {
                                open_ext = true;
                            }
                        });
                    });
                });
        });
        if open_ext {
            self.open_external(item, key);
        }
        if open_mpv {
            self.spawn_mpv_target(item, key);
        }
    }

    // ── image viewer ────────────────────────────────────────────────────────

    fn render_image(
        &mut self,
        ui: &mut egui::Ui,
        viewer: &mut ViewerState,
        key: &str,
        theme: &Theme,
        keys: &Keys,
    ) {
        let ctx = ui.ctx().clone();
        let Some((frames_len, width, height)) = self
            .images
            .get(key)
            .map(|e| (e.frames.len(), e.width, e.height))
        else {
            self.render_loading(ui, theme, MediaKind::Image, &media_item_stub(key));
            return;
        };
        if frames_len == 0 || width == 0 || height == 0 {
            self.render_loading(ui, theme, MediaKind::Image, &media_item_stub(key));
            return;
        }
        let area_rect = Rect::from_min_size(ui.cursor().min, ui.available_size());
        if area_rect.width() < 8.0 || area_rect.height() < 8.0 {
            return;
        }
        let resp = ui.allocate_rect(area_rect, Sense::click_and_drag());
        let area_size = area_rect.size();
        let base = Vec2::new(width as f32, height as f32);

        // Animated GIF / WebP frame advance.
        let mut frame = viewer.image.frame.min(frames_len - 1);
        if frames_len > 1 && viewer.image.anim_playing {
            let now = Instant::now();
            let dt = viewer
                .image
                .last_tick
                .map(|t| now.duration_since(t).as_millis() as f32)
                .unwrap_or(0.0)
                .clamp(0.0, 1000.0);
            viewer.image.last_tick = Some(now);
            let mut accum = viewer.image.accum_ms + dt;
            let mut guard = 0usize;
            loop {
                let delay = self
                    .images
                    .get(key)
                    .and_then(|e| e.frames.get(frame))
                    .map(|f| f.delay_ms)
                    .unwrap_or(100)
                    .clamp(20, 10_000) as f32;
                if accum >= delay && guard < 240 {
                    accum -= delay;
                    frame = (frame + 1) % frames_len;
                    guard += 1;
                } else {
                    break;
                }
            }
            viewer.image.frame = frame;
            viewer.image.accum_ms = accum;
            let next_delay = self
                .images
                .get(key)
                .and_then(|e| e.frames.get(frame))
                .map(|f| f.delay_ms)
                .unwrap_or(100)
                .clamp(20, 10_000) as f32;
            ctx.request_repaint_after(Duration::from_millis((next_delay - accum).max(8.0) as u64));
        } else {
            viewer.image.last_tick = None;
            viewer.image.accum_ms = 0.0;
        }

        // Pending header action + keyboard zoom/rotate.
        let mut view = viewer.image.view;
        if let Some(act) = viewer.zoom_action.take() {
            apply_view_action(&mut view, area_size, base, act);
        }
        if keys.plus || keys.equals {
            apply_view_action(&mut view, area_size, base, ViewAction::ZoomIn);
        }
        if keys.minus {
            apply_view_action(&mut view, area_size, base, ViewAction::ZoomOut);
        }
        if keys.zero {
            apply_view_action(&mut view, area_size, base, ViewAction::Fit);
        }
        if keys.rotate {
            apply_view_action(&mut view, area_size, base, ViewAction::Rotate);
        }

        // Wheel zoom around the cursor, drag to pan, double-click fit/actual.
        if resp.hovered() {
            let (scroll, zoom_delta) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = if (zoom_delta - 1.0).abs() > 0.001 {
                zoom_delta
            } else if scroll.abs() > 0.1 {
                (1.0 + scroll * 0.0015).clamp(0.5, 2.0)
            } else {
                1.0
            };
            if (factor - 1.0).abs() > 0.001 {
                let anchor = resp
                    .hover_pos()
                    .map(|p| p - area_rect.center())
                    .unwrap_or(Vec2::ZERO);
                view.zoom_by(area_size, base, factor, anchor);
            }
        }
        if resp.dragged() {
            view.pan += resp.drag_delta();
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        } else if resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }
        if resp.double_clicked() {
            if view.fit {
                view.set_actual();
            } else {
                view.set_fit();
            }
            ctx.request_repaint();
        }

        let scale = view.effective_scale(area_size, base);
        let disp = base * scale;
        let rot = rotated_size(disp, view.rotation);
        view.pan = if view.fit {
            Vec2::ZERO
        } else {
            clamp_pan(view.pan, rot, area_size)
        };
        viewer.image.view = view;

        let painter = ui.painter_at(area_rect);
        painter.rect_filled(
            area_rect,
            CornerRadius::same(10),
            Color32::from_rgb(4, 8, 13),
        );
        let Some((tex_id, _dims)) = self.images.ensure_texture(&ctx, key, frame) else {
            return;
        };
        if ui.is_rect_visible(area_rect) {
            let center = area_rect.center() + view.pan;
            paint_rotated_texture(
                &painter,
                tex_id,
                center,
                disp,
                view.rotation,
                Color32::WHITE,
            );
        }
    }

    // ── audio viewer ────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn render_audio(
        &mut self,
        ui: &mut egui::Ui,
        viewer: &mut ViewerState,
        item: &MediaItem,
        key: &str,
        theme: &Theme,
        keys: &Keys,
        gallery: bool,
    ) {
        let ctx = ui.ctx().clone();
        let lang = self.lang;

        // Lazily create the cpal player on the UI thread from the decoded data.
        if viewer.audio_player.is_none() && viewer.audio_error.is_none() {
            let data = self.audio.get_mut(key).and_then(|e| e.data.take());
            if let Some(data) = data {
                match AudioPlayer::new(data) {
                    Ok(mut p) => {
                        p.set_volume(viewer.audio_volume);
                        viewer.audio_player = Some(p);
                    }
                    Err(e) => viewer.audio_error = Some(e.message),
                }
            }
        }

        let (peaks, entry_duration, meta_title, meta_artist) = match self.audio.get(key) {
            Some(e) => (
                e.peaks.clone(),
                e.duration_s,
                e.title.clone(),
                e.artist.clone(),
            ),
            None => (Vec::new(), 0.0, None, None),
        };
        let info_title = self.infos.get(key).and_then(|i| i.title.clone());
        let player_duration = viewer
            .audio_player
            .as_ref()
            .map(|p| p.duration())
            .unwrap_or(0.0);
        let duration = if entry_duration > 0.0 {
            entry_duration
        } else if player_duration > 0.0 {
            player_duration
        } else {
            self.infos
                .get(key)
                .and_then(|i| i.duration_s)
                .unwrap_or(0.0)
        };

        // Keyboard: Space = play/pause; Left/Right = ±5 s (single item only).
        if keys.space {
            audio_toggle(&mut viewer.audio_player, &mut viewer.audio_error, duration);
            ctx.request_repaint();
        }
        if !gallery {
            let delta = if keys.left {
                -SEEK_STEP_S
            } else if keys.right {
                SEEK_STEP_S
            } else {
                0.0
            };
            if delta != 0.0 && duration > 0.0 {
                let pos = viewer
                    .audio_player
                    .as_ref()
                    .map(|p| p.position())
                    .unwrap_or(0.0);
                let target = seek_target(pos, duration, delta);
                if let Some(p) = viewer.audio_player.as_mut() {
                    p.seek(target);
                }
                viewer.audio_seek = Some(target);
                ctx.request_repaint();
            }
        }

        let playing = viewer
            .audio_player
            .as_ref()
            .map(|p| p.is_playing())
            .unwrap_or(false);
        let full = ui.available_size();
        let full_w = full.x.max(120.0);
        let full_h = full.y.max(120.0);

        ui.allocate_ui_with_layout(
            Vec2::new(full_w, full_h),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.set_min_size(Vec2::new(full_w, full_h));
                let inner_w = full_w.min(820.0);
                let side = ((full_w - inner_w) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    if side > 0.0 {
                        ui.add_space(side);
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(inner_w, full_h),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_size(Vec2::new(inner_w, full_h));
                            // Title / artist.
                            let display_title = meta_title
                                .clone()
                                .filter(|t| !t.trim().is_empty())
                                .or_else(|| info_title.clone())
                                .unwrap_or_else(|| item.display_title());
                            ui.add(
                                Label::new(
                                    RichText::new(display_title)
                                        .size(15.0)
                                        .strong()
                                        .color(theme.text),
                                )
                                .truncate()
                                .selectable(false),
                            );
                            if let Some(artist) =
                                meta_artist.clone().filter(|a| !a.trim().is_empty())
                            {
                                ui.add(
                                    Label::new(RichText::new(artist).size(12.0).color(theme.muted))
                                        .truncate()
                                        .selectable(false),
                                );
                            }
                            ui.add_space(10.0);

                            // Waveform with click/drag seeking.
                            let wf_h = (full_h * 0.42).clamp(84.0, 160.0);
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(inner_w, wf_h),
                                Sense::click_and_drag(),
                            );
                            let player_pos = viewer
                                .audio_player
                                .as_ref()
                                .map(|p| p.position())
                                .unwrap_or(0.0);
                            let shown = viewer.audio_seek.unwrap_or(player_pos);
                            let progress = if duration > 0.0 {
                                (shown / duration).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            paint_waveform(ui, rect, &peaks, progress as f32, theme);
                            if resp.hovered() && viewer.audio_player.is_some() {
                                ctx.set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if viewer.audio_player.is_some() && (resp.dragged() || resp.clicked()) {
                                if let Some(p) = resp.interact_pointer_pos() {
                                    let frac = ((p.x - rect.left()) / rect.width().max(1.0))
                                        .clamp(0.0, 1.0)
                                        as f64;
                                    viewer.audio_seek = Some(frac * duration.max(0.0));
                                    ctx.request_repaint();
                                }
                            }
                            if !ui.input(|i| i.pointer.primary_down()) {
                                if let Some(t) = viewer.audio_seek.take() {
                                    if let Some(p) = viewer.audio_player.as_mut() {
                                        p.seek(t);
                                    }
                                    ctx.request_repaint();
                                }
                            }
                            ui.add_space(12.0);

                            // Transport row: big play/pause, time, volume.
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(10.0, 4.0);
                                let btn_text = if playing {
                                    format!("⏸ {}", tr(lang, "pause"))
                                } else {
                                    format!("▶ {}", tr(lang, "play"))
                                };
                                let btn = egui::Button::new(
                                    RichText::new(btn_text)
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::from_rgb(3, 12, 20)),
                                )
                                .fill(theme.accent)
                                .stroke(Stroke::new(1.0, theme::lighten(theme.accent, 0.25)))
                                .corner_radius(CornerRadius::same(9))
                                .min_size(Vec2::new(112.0, 34.0));
                                let hint = if gallery {
                                    format!(
                                        "{} · {}",
                                        tr(lang, "play_hint"),
                                        tr(lang, "gallery_hint")
                                    )
                                } else {
                                    tr(lang, "play_hint_keys").to_string()
                                };
                                if ui
                                    .add_enabled(viewer.audio_player.is_some(), btn)
                                    .on_hover_text(hint)
                                    .clicked()
                                {
                                    audio_toggle(
                                        &mut viewer.audio_player,
                                        &mut viewer.audio_error,
                                        duration,
                                    );
                                    ctx.request_repaint();
                                }
                                let now_pos = viewer.audio_seek.unwrap_or_else(|| {
                                    viewer
                                        .audio_player
                                        .as_ref()
                                        .map(|p| p.position())
                                        .unwrap_or(player_pos)
                                });
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "{} / {}",
                                            media::human_duration(now_pos),
                                            media::human_duration(duration)
                                        ))
                                        .size(12.0)
                                        .monospace()
                                        .color(theme.muted),
                                    )
                                    .selectable(false),
                                );
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.add(
                                        Label::new(
                                            RichText::new(tr(lang, "volume"))
                                                .size(11.0)
                                                .color(theme.muted),
                                        )
                                        .selectable(false),
                                    );
                                    let mut vol = viewer.audio_volume;
                                    let vol_resp = ui
                                        .scope(|ui| {
                                            ui.spacing_mut().slider_width = 96.0;
                                            ui.add(
                                                egui::Slider::new(&mut vol, 0.0..=1.0)
                                                    .show_value(false),
                                            )
                                        })
                                        .inner;
                                    if vol_resp.changed() {
                                        viewer.audio_volume = vol;
                                        if let Some(p) = viewer.audio_player.as_mut() {
                                            p.set_volume(vol);
                                        }
                                    }
                                });
                            });

                            if let Some(err) = viewer.audio_error.clone() {
                                ui.add_space(8.0);
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "⚠ {}: {}",
                                            tr(lang, "audio_unavailable"),
                                            short_error(&err, 160)
                                        ))
                                        .size(11.5)
                                        .color(theme.warn),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Wrap),
                                );
                            }
                        },
                    );
                });
            },
        );

        let still_playing = viewer
            .audio_player
            .as_ref()
            .map(|p| p.is_playing())
            .unwrap_or(false);
        if playing || still_playing {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
    }

    // ── video viewer ────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn render_video(
        &mut self,
        ui: &mut egui::Ui,
        viewer: &mut ViewerState,
        item: &MediaItem,
        key: &str,
        theme: &Theme,
        keys: &Keys,
        gallery: bool,
    ) {
        let ctx = ui.ctx().clone();
        let lang = self.lang;
        let local = self
            .local_paths
            .get(key)
            .cloned()
            .unwrap_or_else(|| item.source.clone());
        let info = self.infos.get(key).cloned();

        // Create the libmpv player lazily on the UI thread.
        if viewer.video_player.is_none() && viewer.video_error.is_none() {
            if !media::video::libmpv_available() {
                viewer.video_error =
                    Some("libmpv is not installed or could not be loaded".to_string());
            } else {
                match MpvPlayer::new(Path::new(&local), Some(ctx.clone())) {
                    Ok(mut p) => {
                        let _ = p.set_volume(viewer.video_volume);
                        viewer.video_player = Some(p);
                        viewer.video_force = true;
                        viewer.video_started = false;
                    }
                    Err(e) => viewer.video_error = Some(e.message),
                }
            }
        }

        let avail = ui.available_size();
        let full_w = avail.x.max(120.0);
        let full_h = avail.y.max(120.0);
        let controls_h = 42.0;
        let area_h = (full_h - controls_h).max(80.0);
        let area_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(full_w, area_h));
        let _ = ui.allocate_rect(area_rect, Sense::hover());
        let painter = ui.painter_at(area_rect);
        painter.rect_filled(
            area_rect,
            CornerRadius::same(10),
            Color32::from_rgb(2, 5, 9),
        );

        // Fallback card when embedded playback is unavailable.
        if let Some(err) = viewer.video_error.clone() {
            let poster_key = thumb_cache_key(key);
            if let Some((tid, dims)) = self.thumbs.ensure_texture(&ctx, &poster_key) {
                let r = letterbox_rect(area_rect, dims.x / dims.y.max(1.0));
                painter.image(tid, r, uv_full(), Color32::from_white_alpha(120));
            }
            let mut open_mpv = false;
            let mut open_ext = false;
            ui.scope_builder(egui::UiBuilder::new().max_rect(area_rect), |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(((area_h * 0.5) - 84.0).max(8.0));
                    Frame::new()
                        .fill(theme.panel)
                        .stroke(Stroke::new(1.0, theme.border_hi))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_max_width((full_w - 48.0).clamp(240.0, 520.0));
                            ui.vertical_centered(|ui| {
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "▶ {}",
                                            tr(lang, "video_unavailable")
                                        ))
                                        .size(14.0)
                                        .strong()
                                        .color(theme.text),
                                    )
                                    .selectable(false),
                                );
                                ui.add_space(6.0);
                                ui.add(
                                    Label::new(
                                        RichText::new(short_error(&err, 220))
                                            .size(11.5)
                                            .color(theme.muted),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Wrap),
                                );
                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                    if widgets::accent_button(ui, theme, tr(lang, "open_mpv"), true)
                                        .clicked()
                                    {
                                        open_mpv = true;
                                    }
                                    if widgets::ghost_button(ui, theme, tr(lang, "open"), true)
                                        .clicked()
                                    {
                                        open_ext = true;
                                    }
                                });
                            });
                        });
                });
            });
            if open_mpv {
                self.spawn_mpv_target(item, key);
            }
            if open_ext {
                self.open_external(item, key);
            }
            return;
        }

        // Poll playback state.
        let mut paused = true;
        let mut pos = 0.0f64;
        let mut dur = 0.0f64;
        if let Some(player) = viewer.video_player.as_mut() {
            paused = player.paused();
            pos = player.position();
            dur = player.duration();
        }
        let info_dur = info.as_ref().and_then(|i| i.duration_s).unwrap_or(0.0);
        if dur <= 0.0 {
            dur = viewer.video_dur.max(info_dur);
        } else {
            viewer.video_dur = dur;
        }

        // Keyboard: Space toggles; Left/Right seek ±5 s for single videos
        // (in a gallery Left/Right switch items).
        if viewer.video_player.is_some() {
            if keys.space {
                if let Some(p) = viewer.video_player.as_mut() {
                    let _ = p.toggle_pause();
                }
                viewer.video_force = true;
                ctx.request_repaint();
            }
            if !gallery {
                let delta = if keys.left {
                    -SEEK_STEP_S
                } else if keys.right {
                    SEEK_STEP_S
                } else {
                    0.0
                };
                if delta != 0.0 {
                    let base_pos = viewer.video_seek.unwrap_or(pos);
                    let target = seek_target(base_pos, dur, delta);
                    viewer.video_seek = Some(target);
                    if let Some(p) = viewer.video_player.as_mut() {
                        let _ = p.seek_abs(target);
                    }
                    viewer.video_force = true;
                    ctx.request_repaint();
                }
            }
        }

        // Aspect ratio: probe dimensions first, then the last render size.
        let aspect = info
            .as_ref()
            .and_then(|i| match (i.width, i.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some(w as f32 / h as f32),
                _ => None,
            })
            .or_else(|| {
                let (rw, rh) = viewer.video_render_dims;
                if rw > 0 && rh > 0 {
                    Some(rw as f32 / rh as f32)
                } else {
                    None
                }
            })
            .unwrap_or(16.0 / 9.0);
        let disp_rect = letterbox_rect(area_rect, aspect);
        let ppp = ctx.pixels_per_point();
        let (rw, rh) = video_render_dims(disp_rect.size(), ppp);
        let force =
            viewer.video_force || !viewer.video_started || viewer.video_render_dims != (rw, rh);
        if let Some(player) = viewer.video_player.as_mut() {
            if let Some(frame) = player.render_frame(rw, rh, force) {
                if frame.width > 0
                    && frame.height > 0
                    && frame.rgba.len() >= frame.width as usize * frame.height as usize * 4
                {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    if let Some(tex) = viewer.video_tex.as_mut() {
                        tex.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        viewer.video_tex = Some(ctx.load_texture(
                            "xyrion-video-frame",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    viewer.video_started = true;
                    viewer.video_force = false;
                }
                viewer.video_render_dims = (rw, rh);
            }
        }

        // Draw the current video frame (or the poster / spinner while loading).
        if let Some(tex) = viewer.video_tex.as_ref() {
            let r = letterbox_rect(area_rect, aspect);
            painter.image(tex.id(), r, uv_full(), Color32::WHITE);
        } else {
            let poster_key = thumb_cache_key(key);
            if let Some((tid, dims)) = self.thumbs.ensure_texture(&ctx, &poster_key) {
                let r = letterbox_rect(area_rect, dims.x / dims.y.max(1.0));
                painter.image(tid, r, uv_full(), Color32::WHITE);
            } else {
                ui.scope_builder(egui::UiBuilder::new().max_rect(area_rect), |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space((area_h * 0.5 - 30.0).max(8.0));
                        ui.add(egui::Spinner::new().size(26.0).color(theme.accent));
                        ui.add_space(6.0);
                        ui.add(
                            Label::new(
                                RichText::new(tr(lang, "initializing_video"))
                                    .size(11.5)
                                    .color(theme.muted),
                            )
                            .selectable(false),
                        );
                    });
                });
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        }

        // Controls row below the video area.
        ui.add_space(5.0);
        let total_w = ui.available_width();
        let seek_w = (total_w - 336.0).clamp(80.0, 480.0);
        let mut toggle_clicked = false;
        let mut seek_req: Option<f64> = None;
        let mut vol_req: Option<f32> = None;
        let shown = viewer.video_seek.unwrap_or(pos);
        let max_t = dur.max(0.01);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
            let play_text = if paused {
                format!("▶ {}", tr(lang, "play"))
            } else {
                format!("⏸ {}", tr(lang, "pause"))
            };
            let btn = egui::Button::new(
                RichText::new(play_text)
                    .size(12.5)
                    .strong()
                    .color(Color32::from_rgb(3, 12, 20)),
            )
            .fill(theme.accent)
            .stroke(Stroke::new(1.0, theme::lighten(theme.accent, 0.25)))
            .corner_radius(CornerRadius::same(9))
            .min_size(Vec2::new(94.0, 30.0));
            let hint = if gallery {
                format!("{} · {}", tr(lang, "play_hint"), tr(lang, "gallery_hint"))
            } else {
                tr(lang, "play_hint_keys").to_string()
            };
            if ui
                .add_enabled(viewer.video_player.is_some(), btn)
                .on_hover_text(hint)
                .clicked()
            {
                toggle_clicked = true;
            }
            ui.add(
                Label::new(
                    RichText::new(media::human_duration(shown))
                        .size(11.5)
                        .monospace()
                        .color(theme.text),
                )
                .selectable(false),
            );
            let mut sv = shown.clamp(0.0, max_t);
            let sresp = ui
                .scope(|ui| {
                    ui.spacing_mut().slider_width = seek_w;
                    ui.add(egui::Slider::new(&mut sv, 0.0..=max_t).show_value(false))
                })
                .inner;
            if sresp.changed() {
                viewer.video_seek = Some(sv);
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                if let Some(t) = viewer.video_seek.take() {
                    seek_req = Some(t);
                }
            }
            ui.add(
                Label::new(
                    RichText::new(format!("/ {}", media::human_duration(dur)))
                        .size(11.5)
                        .monospace()
                        .color(theme.muted),
                )
                .selectable(false),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    Label::new(
                        RichText::new(tr(lang, "volume"))
                            .size(10.5)
                            .color(theme.muted),
                    )
                    .selectable(false),
                );
                let mut vol = viewer.video_volume;
                let vresp = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 72.0;
                        ui.add(egui::Slider::new(&mut vol, 0.0..=100.0).show_value(false))
                    })
                    .inner;
                if vresp.changed() {
                    viewer.video_volume = vol;
                    vol_req = Some(vol);
                }
            });
        });

        if toggle_clicked {
            if let Some(p) = viewer.video_player.as_mut() {
                let _ = p.toggle_pause();
            }
            viewer.video_force = true;
            ctx.request_repaint();
        }
        if let Some(t) = seek_req {
            if let Some(p) = viewer.video_player.as_mut() {
                let _ = p.seek_abs(t);
            }
            viewer.video_force = true;
            ctx.request_repaint();
        }
        if let Some(v) = vol_req {
            if let Some(p) = viewer.video_player.as_mut() {
                let _ = p.set_volume(v);
            }
        }
        let now_paused = viewer
            .video_player
            .as_ref()
            .map(|p| p.paused())
            .unwrap_or(true);
        if !now_paused {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if !viewer.video_started {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
    }

    // ── PDF viewer ──────────────────────────────────────────────────────────

    fn ensure_pdf_view(&self, viewer: &mut ViewerState, key: &str) {
        if viewer.pdf.is_some() || !self.pdf_ready.contains(key) {
            return;
        }
        let Some(local) = self.local_paths.get(key).cloned() else {
            return;
        };
        let pages = self.infos.get(key).and_then(|i| i.pages).unwrap_or(1);
        viewer.pdf = Some(PdfView::new(local, pages));
    }

    fn render_pdf(
        &mut self,
        ui: &mut egui::Ui,
        viewer: &mut ViewerState,
        theme: &Theme,
        keys: &Keys,
        gallery: bool,
    ) {
        let lang = self.lang;
        let ctx = ui.ctx().clone();
        let Some(pdf) = viewer.pdf.as_mut() else {
            return;
        };
        let pages = pdf.pages.max(1);
        // Keyboard page navigation. In a gallery Left/Right switch items, so
        // only PageUp/PageDown change pages; standalone PDFs also use arrows.
        let prev_key = keys.page_up || (!gallery && keys.left);
        let next_key = keys.page_down || (!gallery && keys.right);
        let mut page_changed = false;
        if prev_key && pdf.page > 1 {
            pdf.page -= 1;
            pdf.view.pan = Vec2::ZERO;
            page_changed = true;
        }
        if next_key && pdf.page < pages {
            pdf.page += 1;
            pdf.view.pan = Vec2::ZERO;
            page_changed = true;
        }
        if page_changed {
            ctx.request_repaint();
        }
        pdf.page = pdf.page.clamp(1, pages);
        let page = pdf.page;

        let avail = ui.available_size();
        let nav_h = 36.0;
        let area_h = (avail.y - nav_h).max(80.0);
        let area_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(avail.x.max(120.0), area_h));
        let resp = ui.allocate_rect(area_rect, Sense::click_and_drag());
        let area_size = area_rect.size();
        let painter = ui.painter_at(area_rect);
        painter.rect_filled(
            area_rect,
            CornerRadius::same(10),
            Color32::from_rgb(4, 8, 13),
        );

        // Natural page size in points (height tracked from the rendered page).
        let base = Vec2::new(PDF_PAGE_W_PT, PDF_PAGE_W_PT * pdf.aspect.max(0.1));

        // Header buttons + keyboard zoom/rotate.
        if let Some(act) = viewer.zoom_action.take() {
            apply_view_action(&mut pdf.view, area_size, base, act);
        }
        if keys.plus || keys.equals {
            apply_view_action(&mut pdf.view, area_size, base, ViewAction::ZoomIn);
        }
        if keys.minus {
            apply_view_action(&mut pdf.view, area_size, base, ViewAction::ZoomOut);
        }
        if keys.zero {
            apply_view_action(&mut pdf.view, area_size, base, ViewAction::Fit);
        }
        if keys.rotate {
            apply_view_action(&mut pdf.view, area_size, base, ViewAction::Rotate);
        }

        // Wheel zoom around cursor, drag to pan, double-click fit/actual.
        if resp.hovered() {
            let (scroll, zoom_delta) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = if (zoom_delta - 1.0).abs() > 0.001 {
                zoom_delta
            } else if scroll.abs() > 0.1 {
                (1.0 + scroll * 0.0015).clamp(0.5, 2.0)
            } else {
                1.0
            };
            if (factor - 1.0).abs() > 0.001 {
                let anchor = resp
                    .hover_pos()
                    .map(|p| p - area_rect.center())
                    .unwrap_or(Vec2::ZERO);
                pdf.view.zoom_by(area_size, base, factor, anchor);
            }
        }
        if resp.dragged() {
            pdf.view.pan += resp.drag_delta();
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        } else if resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }
        if resp.double_clicked() {
            if pdf.view.fit {
                pdf.view.set_actual();
            } else {
                pdf.view.set_fit();
            }
            ctx.request_repaint();
        }

        // Request / reuse the raster for the current page at a resolution
        // matching the current zoom (bucketed, cached by page + width).
        let scale_now = pdf.view.effective_scale(area_size, base);
        let target_w = pdf_target_width(scale_now, ctx.pixels_per_point());
        let ck = self.ensure_pdf_page(&ctx, &pdf.pdf_path, page, target_w);

        let mut draw_tex: Option<egui::TextureId> = None;
        let mut page_err: Option<String> = None;
        if let Some((tid, dims)) = self.pdf_pages.ensure_texture(&ctx, &ck) {
            if dims.x > 0.0 && dims.y > 0.0 {
                pdf.aspect = (dims.y / dims.x).clamp(0.05, 20.0);
            }
            draw_tex = Some(tid);
        } else if let Some(err) = self.cache_errors.get(&ck).cloned() {
            page_err = Some(err);
        }

        let base = Vec2::new(PDF_PAGE_W_PT, PDF_PAGE_W_PT * pdf.aspect.max(0.1));
        let scale = pdf.view.effective_scale(area_size, base);
        let disp = base * scale;
        let rot = rotated_size(disp, pdf.view.rotation);
        pdf.view.pan = if pdf.view.fit {
            Vec2::ZERO
        } else {
            clamp_pan(pdf.view.pan, rot, area_size)
        };

        if let Some(tid) = draw_tex {
            let center = area_rect.center() + pdf.view.pan;
            paint_rotated_texture(
                &painter,
                tid,
                center,
                disp,
                pdf.view.rotation,
                Color32::WHITE,
            );
        } else if let Some(err) = page_err {
            let mut retry = false;
            let ck_retry = ck.clone();
            ui.scope_builder(egui::UiBuilder::new().max_rect(area_rect), |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space((area_size.y * 0.5 - 54.0).max(8.0));
                    ui.add(
                        Label::new(
                            RichText::new(format!("⚠ {}", tr(lang, "page_error")))
                                .size(13.0)
                                .strong()
                                .color(theme.error),
                        )
                        .selectable(false),
                    );
                    ui.add_space(4.0);
                    ui.add(
                        Label::new(
                            RichText::new(short_error(&err, 240))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                    ui.add_space(8.0);
                    if widgets::accent_button(ui, theme, tr(lang, "retry"), true).clicked() {
                        retry = true;
                    }
                });
            });
            if retry {
                self.cache_errors.remove(&ck_retry);
                ctx.request_repaint();
            }
        } else {
            ui.scope_builder(egui::UiBuilder::new().max_rect(area_rect), |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space((area_size.y * 0.5 - 32.0).max(8.0));
                    ui.add(egui::Spinner::new().size(26.0).color(theme.accent));
                    ui.add_space(6.0);
                    ui.add(
                        Label::new(
                            RichText::new(format!(
                                "{} {} / {}",
                                tr(lang, "rendering_page"),
                                page,
                                pages
                            ))
                            .size(11.5)
                            .color(theme.muted),
                        )
                        .selectable(false),
                    );
                });
            });
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        // Bottom page-navigation bar.
        ui.add_space(5.0);
        let mut goto_page: Option<u32> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
            if small_button_enabled(
                ui,
                theme,
                &format!("◀ {}", tr(lang, "prev")),
                false,
                page > 1,
            )
            .clicked()
            {
                goto_page = Some(page - 1);
            }
            ui.add(
                Label::new(
                    RichText::new(format!("{} {} / {}", tr(lang, "page"), page, pages))
                        .size(12.0)
                        .strong()
                        .color(theme.text),
                )
                .selectable(false),
            );
            if small_button_enabled(
                ui,
                theme,
                &format!("{} ▶", tr(lang, "next")),
                false,
                page < pages,
            )
            .clicked()
            {
                goto_page = Some(page + 1);
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let hint = if gallery {
                    format!("{} · {}", tr(lang, "pdf_hint"), tr(lang, "gallery_hint"))
                } else {
                    tr(lang, "pdf_hint").to_string()
                };
                ui.add(
                    Label::new(RichText::new(hint).size(10.5).color(theme.faint))
                        .truncate()
                        .selectable(false),
                );
            });
        });
        if let Some(p) = goto_page {
            pdf.page = p.clamp(1, pages);
            pdf.view.pan = Vec2::ZERO;
            ctx.request_repaint();
        }
    }

    /// Ensure the page raster for `(pdf_path, page, target_w)` is requested;
    /// returns its cache key. Spawns a background pdftoppm/pdftocairo render
    /// when missing (and not loading / not failed).
    fn ensure_pdf_page(
        &mut self,
        ctx: &egui::Context,
        pdf_path: &str,
        page: u32,
        target_w: u32,
    ) -> String {
        let ck = pdf_cache_key(pdf_path, page, target_w);
        if self.pdf_pages.get(&ck).is_some()
            || self.pdf_loading.contains(&ck)
            || self.cache_errors.contains_key(&ck)
        {
            return ck;
        }
        self.pdf_loading.insert(ck.clone());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let ck_worker = ck.clone();
        let path = std::path::PathBuf::from(pdf_path);
        let spawned = std::thread::Builder::new()
            .name("xyrion-pdf-page".into())
            .spawn(move || {
                let result = match media::pdf::render_page(&path, page, target_w) {
                    Ok(data) => data
                        .frames
                        .into_iter()
                        .next()
                        .ok_or_else(|| "PDF renderer returned no image".to_string()),
                    Err(e) => Err(e.message),
                };
                let _ = tx.send(LoadedMsg::PdfPage {
                    cache_key: ck_worker,
                    result,
                });
                ctx.request_repaint();
            });
        if spawned.is_err() {
            self.pdf_loading.remove(&ck);
            self.cache_errors
                .insert(ck.clone(), "Could not start the PDF renderer".to_string());
        }
        ck
    }

    // ── Office / text / CSV viewers ─────────────────────────────────────────

    fn render_office_markdown(
        &mut self,
        ui: &mut egui::Ui,
        text: &str,
        note: &str,
        theme: &Theme,
        mctx: &MediaCtx,
    ) {
        let lang = self.lang;
        let accent = theme.accent_bright;
        if !note.trim().is_empty() {
            Frame::new()
                .fill(theme::with_alpha(theme.warn, 0.10))
                .stroke(Stroke::new(1.0, theme::with_alpha(theme.warn, 0.38)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
                        ui.add(
                            Label::new(
                                RichText::new(format!("ℹ {}", tr(lang, "note")))
                                    .size(11.0)
                                    .strong()
                                    .color(theme.warn),
                            )
                            .selectable(false),
                        );
                        ui.add(
                            Label::new(RichText::new(note).size(11.5).color(theme.text))
                                .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                    });
                });
            ui.add_space(6.0);
        }
        let (clipped, truncated) = clip_text(text, TEXT_DISPLAY_MAX_CHARS);
        let mut body = clipped.to_string();
        if truncated {
            body.push_str(&format!("\n\n---\n\n*… {}*", tr(lang, "truncated_note")));
        }
        let avail_h = ui.available_height().max(60.0);
        egui::ScrollArea::vertical()
            .id_salt("xyrion-office-md")
            .auto_shrink([false, false])
            .max_height(avail_h)
            .show(ui, |ui| {
                let mut md = std::mem::take(&mut self.md_cache);
                markdown::render_with_media(ui, &body, &mut md, accent, self, mctx);
                self.md_cache = md;
            });
    }

    fn render_text(
        &mut self,
        ui: &mut egui::Ui,
        preview: &TextPreview,
        _item: &MediaItem,
        key: &str,
        theme: &Theme,
        mctx: &MediaCtx,
    ) {
        let lang = self.lang;
        let accent = theme.accent_bright;
        let avail_h = ui.available_height().max(60.0);
        match preview {
            TextPreview::Markdown(text) => {
                let (clipped, truncated) = clip_text(text, TEXT_DISPLAY_MAX_CHARS);
                let mut body = clipped.to_string();
                if truncated {
                    body.push_str(&format!("\n\n---\n\n*… {}*", tr(lang, "truncated_note")));
                }
                egui::ScrollArea::vertical()
                    .id_salt(("xyrion-md", key))
                    .auto_shrink([false, false])
                    .max_height(avail_h)
                    .show(ui, |ui| {
                        let mut md = std::mem::take(&mut self.md_cache);
                        markdown::render_with_media(ui, &body, &mut md, accent, self, mctx);
                        self.md_cache = md;
                    });
            }
            TextPreview::Code { text, language } => {
                let token = language.clone().or_else(|| {
                    self.local_paths.get(key).and_then(|p| {
                        media::text::extension_language(Path::new(p)).map(|s| s.to_string())
                    })
                });
                let (clipped, truncated) = clip_text(text, TEXT_DISPLAY_MAX_CHARS);
                let mut body = fence_markdown(clipped, token.as_deref());
                if truncated {
                    body.push_str(&format!("\n\n*… {}*", tr(lang, "truncated_note")));
                }
                egui::ScrollArea::vertical()
                    .id_salt(("xyrion-code", key))
                    .auto_shrink([false, false])
                    .max_height(avail_h)
                    .show(ui, |ui| {
                        let mut md = std::mem::take(&mut self.md_cache);
                        markdown::render(ui, &body, &mut md, accent);
                        self.md_cache = md;
                    });
            }
            TextPreview::Json(text) => {
                let (clipped, truncated) = clip_text(text, TEXT_DISPLAY_MAX_CHARS);
                let mut body = fence_markdown(clipped, Some("json"));
                if truncated {
                    body.push_str(&format!("\n\n*… {}*", tr(lang, "truncated_note")));
                }
                egui::ScrollArea::vertical()
                    .id_salt(("xyrion-json", key))
                    .auto_shrink([false, false])
                    .max_height(avail_h)
                    .show(ui, |ui| {
                        let mut md = std::mem::take(&mut self.md_cache);
                        markdown::render(ui, &body, &mut md, accent);
                        self.md_cache = md;
                    });
            }
            TextPreview::Plain(text) => {
                let (clipped, truncated) =
                    clip_text_lines(text, TEXT_DISPLAY_MAX_CHARS, PLAIN_DISPLAY_MAX_LINES);
                let mut body = clipped.to_string();
                if truncated {
                    body.push_str(&format!("\n\n… {}", tr(lang, "truncated_note")));
                }
                egui::ScrollArea::both()
                    .id_salt(("xyrion-plain", key))
                    .auto_shrink([false, false])
                    .max_height(avail_h)
                    .show(ui, |ui| {
                        ui.add(
                            Label::new(
                                RichText::new(&body)
                                    .font(FontId::new(12.5, FontFamily::Monospace))
                                    .color(theme.text),
                            )
                            .selectable(true)
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    });
            }
            TextPreview::Csv {
                headers,
                rows,
                delimiter,
                truncated,
            } => {
                render_csv(ui, headers, rows, *delimiter, *truncated, key, theme, lang);
            }
        }
    }

    // ── gallery strip ───────────────────────────────────────────────────────

    fn render_gallery_strip(
        &mut self,
        ui: &mut egui::Ui,
        sess: &Session,
        current: usize,
        spec: &MediaSpec,
        theme: &Theme,
        mctx: &MediaCtx,
    ) -> Option<usize> {
        let lang = self.lang;
        let total = spec.items.len();
        let artifact_id = sess.artifact_id;
        let ctx = ui.ctx().clone();
        let mut goto: Option<usize> = None;
        Frame::new()
            .fill(theme.panel)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                    if small_button(ui, theme, &format!("◀ {}", tr(lang, "prev")), false).clicked()
                    {
                        goto = Some(wrap_index(current, total, -1));
                    }
                    ui.add(
                        Label::new(
                            RichText::new(gallery_counter(current, total))
                                .size(12.0)
                                .strong()
                                .color(theme.accent_bright),
                        )
                        .selectable(false),
                    );
                    if small_button(ui, theme, &format!("{} ▶", tr(lang, "next")), false).clicked()
                    {
                        goto = Some(wrap_index(current, total, 1));
                    }
                    ui.add_space(2.0);
                    egui::ScrollArea::horizontal()
                        .id_salt(("xyrion-gallery-strip", artifact_id))
                        .auto_shrink([false, true])
                        .max_height(THUMB_TILE.y + 12.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                for (i, item) in spec.items.iter().enumerate() {
                                    let selected = i == current;
                                    let kind = self.item_kind_hint(item);
                                    let tkey = thumb_cache_key(&item.source);
                                    let mut thumb_tex: Option<(egui::TextureId, Vec2)> = None;
                                    if matches!(kind, MediaKind::Image | MediaKind::Video) {
                                        if self.thumbs.get(&tkey).is_some() {
                                            thumb_tex = self.thumbs.ensure_texture(&ctx, &tkey);
                                        } else if !(i == current && kind == MediaKind::Video)
                                            && !self.cache_errors.contains_key(&tkey)
                                            && !self.thumb_loading.contains(&tkey)
                                            && self.thumb_loading.len() < THUMB_MAX_CONCURRENT
                                        {
                                            self.ensure_thumb(item, mctx, &ctx);
                                        }
                                    }
                                    let (rect, resp) =
                                        ui.allocate_exact_size(THUMB_TILE, Sense::click());
                                    let painter = ui.painter_at(rect);
                                    let bg = if selected {
                                        theme::with_alpha(theme.accent, 0.16)
                                    } else {
                                        theme.card
                                    };
                                    let stroke = if selected {
                                        Stroke::new(1.5, theme.accent)
                                    } else if resp.hovered() {
                                        Stroke::new(1.0, theme.border_hi)
                                    } else {
                                        Stroke::new(1.0, theme.border)
                                    };
                                    painter.rect_filled(rect, CornerRadius::same(7), bg);
                                    painter.rect_stroke(
                                        rect,
                                        CornerRadius::same(7),
                                        stroke,
                                        StrokeKind::Inside,
                                    );
                                    if let Some((tid, dims)) = thumb_tex {
                                        let inner = rect.shrink(3.0);
                                        let s = (inner.width() / dims.x.max(1.0))
                                            .min(inner.height() / dims.y.max(1.0));
                                        let sz =
                                            Vec2::new((dims.x * s).max(1.0), (dims.y * s).max(1.0));
                                        let r = Rect::from_center_size(inner.center(), sz);
                                        painter.image(tid, r, uv_full(), Color32::WHITE);
                                    } else {
                                        painter.text(
                                            rect.center(),
                                            Align2::CENTER_CENTER,
                                            kind_glyph(kind),
                                            FontId::new(11.0, FontFamily::Proportional),
                                            if selected {
                                                theme.accent_bright
                                            } else {
                                                theme.muted
                                            },
                                        );
                                    }
                                    let resp = resp.on_hover_text(format!(
                                        "{}. {}",
                                        i + 1,
                                        item.display_title()
                                    ));
                                    if resp.clicked() {
                                        goto = Some(i);
                                    }
                                }
                            });
                        });
                });
            });
        goto
    }

    // ── inline chat images ──────────────────────────────────────────────────

    /// Render an inline Markdown image (`![alt](source)`), loading/decoding it
    /// on a background thread. Returns `true` when the image (or its loading /
    /// error chip) was rendered, `false` only when `source` is empty so the
    /// Markdown renderer can show its classic placeholder.
    pub fn inline_image(
        &mut self,
        ui: &mut egui::Ui,
        source: &str,
        alt: &str,
        max_width: f32,
        mctx: &MediaCtx,
    ) -> bool {
        let clean = media::clean_source(source);
        if clean.is_empty() {
            return false;
        }
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let key = format!("inline:{clean}");
        let lang = self.lang;
        let theme = theme_for(ui);
        let max_w = if max_width.is_finite() {
            max_width.clamp(80.0, 1200.0)
        } else {
            320.0
        };
        let alt_label = if alt.trim().is_empty() {
            source_display_name(&clean)
        } else {
            alt.trim().to_string()
        };

        // Error chip (click to retry).
        if let Some(err) = self.errors.get(&key).cloned() {
            let chip_w = max_w.min(INLINE_CHIP_MAX_W);
            let frame_resp = Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0, theme::with_alpha(theme.error, 0.5)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_max_width(chip_w - 24.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
                        ui.add(
                            Label::new(
                                RichText::new(format!("[image: {alt_label}]"))
                                    .size(11.5)
                                    .color(theme.muted),
                            )
                            .selectable(false),
                        );
                        ui.add(
                            Label::new(
                                RichText::new(format!("⚠ {}", short_error(&err, 120)))
                                    .size(11.0)
                                    .color(theme.error),
                            )
                            .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                    });
                });
            let resp = ui
                .interact(
                    frame_resp.response.rect,
                    ui.scope_id().with(("xyrion-inline-err", &key)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!("{err}\n{}", tr(lang, "retry_hint")));
            if resp.clicked() {
                self.errors.remove(&key);
                self.pending.remove(&key);
                ctx.request_repaint();
            }
            return true;
        }

        // Loaded image: draw fit-to-width (max height 420), rounded, clickable.
        if self.images.get(&key).is_some() {
            let Some((tid, dims)) = self.images.ensure_texture(&ctx, &key, 0) else {
                return true;
            };
            let scale = (max_w / dims.x.max(1.0))
                .min(INLINE_MAX_HEIGHT / dims.y.max(1.0))
                .min(1.0);
            let size = Vec2::new((dims.x * scale).max(24.0), (dims.y * scale).max(24.0));
            let img = egui::Image::new((tid, size)).corner_radius(CornerRadius::same(8));
            let img_resp = ui.add(img);
            let rect = img_resp.rect;
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(8),
                Stroke::new(1.0, theme::with_alpha(theme.border, 0.9)),
                StrokeKind::Inside,
            );
            let open = self
                .images
                .get(&key)
                .map(|e| (e.open_source.clone(), e.path.clone()));
            let resp = ui
                .interact(
                    rect,
                    ui.scope_id().with(("xyrion-inline-img", &key)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!(
                    "{} — {}",
                    if alt_label.is_empty() {
                        "image"
                    } else {
                        &alt_label
                    },
                    tr(lang, "open_image_hint")
                ));
            if resp.clicked() {
                if let Some((open_source, path)) = open {
                    let title = if alt.trim().is_empty() {
                        source_display_name(&path)
                    } else {
                        alt.trim().to_string()
                    };
                    self.open_requests.push(MediaOpenRequest {
                        title: Some(title),
                        sources: vec![open_source],
                    });
                }
                ctx.request_repaint();
            }
            return true;
        }

        // Not loaded yet: kick off the background decode (once) + placeholder.
        if !self.pending.contains(&key) {
            self.pending.insert(key.clone());
            let tx = self.tx.clone();
            let ctx_worker = ctx.clone();
            let key_worker = key.clone();
            let source_worker = clean.clone();
            let mctx_worker = mctx.clone();
            let spawned = std::thread::Builder::new()
                .name("xyrion-inline-image".into())
                .spawn(move || {
                    load_inline_worker(tx, ctx_worker, key_worker, source_worker, mctx_worker);
                });
            if spawned.is_err() {
                self.pending.remove(&key);
                self.errors
                    .insert(key.clone(), "Could not start the image loader".to_string());
            }
        }
        let w = max_w.min(320.0).max(INLINE_CHIP_MIN_W);
        Frame::new()
            .fill(theme.card)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(w - 24.0);
                ui.set_min_height(64.0);
                ui.vertical_centered(|ui| {
                    ui.add(egui::Spinner::new().size(20.0).color(theme.accent));
                    ui.add_space(5.0);
                    ui.add(
                        Label::new(
                            RichText::new(tr(lang, "loading_image"))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .selectable(false),
                    );
                    if !alt_label.is_empty() && alt_label != "image" {
                        ui.add(
                            Label::new(RichText::new(&alt_label).size(10.5).color(theme.faint))
                                .truncate()
                                .selectable(false),
                        );
                    }
                });
            });
        ctx.request_repaint_after(Duration::from_millis(80));
        true
    }

    // ── loading / polling / cache maintenance ───────────────────────────────

    /// Spawn the background probe + decode for the current artifact item if it
    /// is not already loaded, loading, or failed.
    fn ensure_loaded(&mut self, item: &MediaItem, mctx: &MediaCtx, ctx: &egui::Context) {
        let key = item.source.clone();
        if self.pending.contains(&key)
            || self.errors.contains_key(&key)
            || self.is_loaded(&key, item.kind)
        {
            return;
        }
        self.pending.insert(key.clone());
        let tx = self.tx.clone();
        let ctx_worker = ctx.clone();
        let key_worker = key.clone();
        let item_worker = item.clone();
        let mctx_worker = mctx.clone();
        let spawned = std::thread::Builder::new()
            .name("xyrion-media-load".into())
            .spawn(move || {
                load_media_worker(tx, ctx_worker, key_worker, item_worker, mctx_worker);
            });
        if spawned.is_err() {
            self.pending.remove(&key);
            self.errors
                .insert(key, "Could not start the media loader".to_string());
        }
    }

    fn is_loaded(&self, key: &str, kind_hint: MediaKind) -> bool {
        match kind_hint {
            MediaKind::Image => self.images.get(key).is_some(),
            MediaKind::Audio => self.audio.contains(key),
            MediaKind::Video => self.video_ready.contains(key),
            MediaKind::Pdf => self.pdf_ready.contains(key),
            MediaKind::Office => self.office.contains(key),
            MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
                self.texts.contains(key)
            }
            MediaKind::Unknown => {
                // Unknown items are resolved by the probe: any payload or note
                // that the probe produced counts as loaded.
                self.infos.contains_key(key)
                    || self.images.get(key).is_some()
                    || self.audio.contains(key)
                    || self.video_ready.contains(key)
                    || self.pdf_ready.contains(key)
                    || self.office.contains(key)
                    || self.texts.contains(key)
            }
        }
    }

    fn item_kind_hint(&self, item: &MediaItem) -> MediaKind {
        self.infos
            .get(&item.source)
            .map(|i| i.kind)
            .filter(|k| *k != MediaKind::Unknown)
            .unwrap_or(item.kind)
    }

    /// Spawn a small thumbnail decode for a gallery tile (images + videos).
    fn ensure_thumb(&mut self, item: &MediaItem, mctx: &MediaCtx, ctx: &egui::Context) {
        let key = thumb_cache_key(&item.source);
        if self.thumb_loading.contains(&key)
            || self.thumbs.get(&key).is_some()
            || self.errors.contains_key(&key)
            || self.cache_errors.contains_key(&key)
        {
            return;
        }
        self.thumb_loading.insert(key.clone());
        let tx = self.tx.clone();
        let ctx_worker = ctx.clone();
        let key_worker = key.clone();
        let item_worker = item.clone();
        let mctx_worker = mctx.clone();
        let spawned = std::thread::Builder::new()
            .name("xyrion-media-thumb".into())
            .spawn(move || {
                let result: Result<RgbaFrame, String> = (|| {
                    let (info, path) = media::probe_media_item(&item_worker, &mctx_worker)
                        .map_err(|e| e.message)?;
                    match info.kind {
                        MediaKind::Image => media::image::decode_file(&path, THUMB_DIM)
                            .map_err(|e| e.message)?
                            .frames
                            .into_iter()
                            .next()
                            .ok_or_else(|| "no image frame".to_string()),
                        MediaKind::Video => media::video::thumbnail_file(&path, THUMB_DIM)
                            .map_err(|e| e.message)?
                            .frames
                            .into_iter()
                            .next()
                            .ok_or_else(|| "no video frame".to_string()),
                        _ => Err("no thumbnail for this kind".to_string()),
                    }
                })();
                let _ = tx.send(LoadedMsg::Thumb {
                    cache_key: key_worker,
                    result,
                });
                ctx_worker.request_repaint();
            });
        if spawned.is_err() {
            self.thumb_loading.remove(&key);
            self.cache_errors
                .insert(key, "Could not start the thumbnail loader".to_string());
        }
    }

    /// Drain completed background loads.
    fn poll(&mut self, ctx: &egui::Context) {
        loop {
            match self.rx.try_recv() {
                Ok(msg) => self.handle_msg(msg, ctx),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn handle_msg(&mut self, msg: LoadedMsg, ctx: &egui::Context) {
        match msg {
            LoadedMsg::InlineImage {
                key,
                open_source,
                path,
                result,
            } => {
                self.pending.remove(&key);
                match result {
                    Ok(data) if !data.frames.is_empty() => {
                        let bytes: usize = data.frames.iter().map(|f| f.rgba.len()).sum();
                        let (w, h) = (data.width(), data.height());
                        self.images.insert(
                            key,
                            CachedImage {
                                path,
                                open_source,
                                frames: data.frames,
                                textures: Vec::new(),
                                width: w,
                                height: h,
                                bytes,
                            },
                        );
                    }
                    Ok(_) => {
                        self.errors
                            .insert(key, "The decoded image has no frames".to_string());
                    }
                    Err(e) => {
                        self.errors.insert(key, e);
                    }
                }
            }
            LoadedMsg::Media {
                key,
                info,
                local_path,
                payload,
            } => {
                self.pending.remove(&key);
                let open_source = if media::is_remote(&info.path_or_url) {
                    info.path_or_url.clone()
                } else {
                    local_path.clone()
                };
                let kind = info.kind;
                self.infos.insert(key.clone(), info);
                self.local_paths.insert(key.clone(), local_path.clone());
                match payload {
                    MediaPayload::Image(data) => {
                        if data.frames.is_empty() {
                            self.errors
                                .insert(key, "The decoded image has no frames".to_string());
                        } else {
                            let bytes: usize = data.frames.iter().map(|f| f.rgba.len()).sum();
                            let (w, h) = (data.width(), data.height());
                            self.images.insert(
                                key,
                                CachedImage {
                                    path: local_path,
                                    open_source,
                                    frames: data.frames,
                                    textures: Vec::new(),
                                    width: w,
                                    height: h,
                                    bytes,
                                },
                            );
                        }
                    }
                    MediaPayload::Audio(data) => {
                        self.audio.insert(key, AudioEntry::new(data));
                    }
                    MediaPayload::Video => {
                        self.video_ready.insert(key);
                    }
                    MediaPayload::Pdf => {
                        self.pdf_ready.insert(key);
                    }
                    MediaPayload::Office(preview) => {
                        self.office.insert(key, preview);
                    }
                    MediaPayload::Text(preview) => {
                        self.texts.insert(key, preview);
                    }
                    MediaPayload::Error(e) => {
                        self.errors.insert(key, e);
                    }
                }
                let _ = kind;
            }
            LoadedMsg::Failed { key, error } => {
                self.pending.remove(&key);
                self.errors.insert(key, error);
            }
            LoadedMsg::PdfPage { cache_key, result } => {
                self.pdf_loading.remove(&cache_key);
                match result {
                    Ok(frame) => self.pdf_pages.insert(cache_key, frame),
                    Err(e) => {
                        self.cache_errors.insert(cache_key, e);
                    }
                }
            }
            LoadedMsg::Thumb { cache_key, result } => {
                self.thumb_loading.remove(&cache_key);
                match result {
                    Ok(frame) => self.thumbs.insert(cache_key, frame),
                    Err(e) => {
                        self.cache_errors.insert(cache_key, e);
                    }
                }
            }
        }
        let _ = ctx;
    }

    /// Reap sessions that haven't been drawn for a while (their artifact
    /// window was closed without an explicit stop call).
    fn sweep_stale_except(&mut self, keep: Option<u64>) {
        let stale: Vec<u64> = self
            .sessions
            .iter()
            .filter(|(id, s)| Some(**id) != keep && s.last_seen.elapsed() > SESSION_STALE)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(mut sess) = self.sessions.remove(&id) {
                for viewer in sess.viewers.values_mut() {
                    viewer.drop_players();
                }
            }
        }
    }

    // ── external apps / clipboard ────────────────────────────────────────────

    /// Source to hand to external apps / the clipboard: the original URL for
    /// remote items, the resolved absolute path for local files.
    fn open_target(&self, item: &MediaItem, key: &str) -> String {
        if media::is_remote(&item.source) {
            item.source.clone()
        } else {
            self.local_paths
                .get(key)
                .cloned()
                .unwrap_or_else(|| item.source.clone())
        }
    }

    /// Open the item in its external application: video → mpv (falling back
    /// to `xdg-open`), everything else → `xdg-open`.
    fn open_external(&self, item: &MediaItem, key: &str) {
        let target = self.open_target(item, key);
        let kind = self.infos.get(key).map(|i| i.kind).unwrap_or(item.kind);
        spawn_external(&target, kind);
    }

    /// Force the external `mpv` fallback for videos.
    fn spawn_mpv_target(&self, item: &MediaItem, key: &str) {
        let target = self.open_target(item, key);
        spawn_mpv(&target);
    }
}

impl Default for MediaUi {
    fn default() -> Self {
        Self::new()
    }
}

impl InlineMediaHost for MediaUi {
    fn inline_image(
        &mut self,
        ui: &mut Ui,
        source: &str,
        alt: &str,
        max_width: f32,
        mctx: &MediaCtx,
    ) -> bool {
        MediaUi::inline_image(self, ui, source, alt, max_width, mctx)
    }
}

// ─────────────────────────────── background workers ─────────────────────────

/// Probe + decode one media item on a background thread and report back.
fn load_media_worker(
    tx: Sender<LoadedMsg>,
    ctx: egui::Context,
    key: String,
    item: MediaItem,
    mctx: MediaCtx,
) {
    let (info, path) = match media::probe_media_item(&item, &mctx) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(LoadedMsg::Failed {
                key,
                error: e.message,
            });
            ctx.request_repaint();
            return;
        }
    };
    let local_path = path.to_string_lossy().to_string();
    let real_kind = if info.kind != MediaKind::Unknown {
        info.kind
    } else {
        item.kind
    };
    let payload = match real_kind {
        MediaKind::Image => match media::image::decode_file(&path, media::MAX_IMAGE_DIM) {
            Ok(data) => MediaPayload::Image(data),
            Err(e) => MediaPayload::Error(e.message),
        },
        MediaKind::Audio => match media::audio::decode_file(&path) {
            Ok(data) => MediaPayload::Audio(data),
            Err(e) => MediaPayload::Error(e.message),
        },
        MediaKind::Video => {
            // Report readiness first so the player can start; then fetch a
            // poster/thumbnail (best effort) into the shared thumb cache.
            let _ = tx.send(LoadedMsg::Media {
                key: key.clone(),
                info,
                local_path,
                payload: MediaPayload::Video,
            });
            ctx.request_repaint();
            match media::video::thumbnail_file(&path, THUMB_DIM) {
                Ok(data) => {
                    if let Some(frame) = data.frames.into_iter().next() {
                        let _ = tx.send(LoadedMsg::Thumb {
                            cache_key: thumb_cache_key(&key),
                            result: Ok(frame),
                        });
                    }
                }
                Err(_) => {
                    // No poster is fine; the embedded player still renders.
                }
            }
            ctx.request_repaint();
            return;
        }
        MediaKind::Pdf => MediaPayload::Pdf,
        MediaKind::Office => {
            let cache_dir = mctx.paths.data_dir.join("media-cache").join("office");
            match media::office::load(&path, &cache_dir) {
                Ok(preview) => MediaPayload::Office(preview),
                Err(e) => MediaPayload::Error(e.message),
            }
        }
        MediaKind::Text | MediaKind::Csv | MediaKind::Json | MediaKind::Markdown => {
            match media::text::load_file(&path, real_kind) {
                Ok(preview) => MediaPayload::Text(preview),
                Err(e) => MediaPayload::Error(e.message),
            }
        }
        MediaKind::Unknown => MediaPayload::Error(
            "Unsupported media type — open it in an external application.".to_string(),
        ),
    };
    let _ = tx.send(LoadedMsg::Media {
        key,
        info,
        local_path,
        payload,
    });
    ctx.request_repaint();
}

/// Resolve (and download, if remote) + decode one inline image.
fn load_inline_worker(
    tx: Sender<LoadedMsg>,
    ctx: egui::Context,
    key: String,
    source: String,
    mctx: MediaCtx,
) {
    let clean = media::clean_source(&source);
    let local = match media::ensure_local(&clean, MediaKind::Image, &mctx) {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.send(LoadedMsg::InlineImage {
                key,
                open_source: clean,
                path: String::new(),
                result: Err(e.message),
            });
            ctx.request_repaint();
            return;
        }
    };
    let path = local.to_string_lossy().to_string();
    let open_source = if media::is_remote(&clean) {
        clean
    } else {
        path.clone()
    };
    let result = media::image::decode_file(&local, INLINE_MAX_DIM).map_err(|e| e.message);
    let _ = tx.send(LoadedMsg::InlineImage {
        key,
        open_source,
        path,
        result,
    });
    ctx.request_repaint();
}

// ─────────────────────────────── external apps ──────────────────────────────

/// Command used by "Open external": videos prefer mpv, everything else uses
/// `xdg-open`.
fn external_command(target: &str, kind: MediaKind) -> (&'static str, Vec<String>) {
    if kind == MediaKind::Video {
        (
            "mpv",
            vec![
                "--force-window=yes".to_string(),
                "--".to_string(),
                target.to_string(),
            ],
        )
    } else {
        ("xdg-open", vec![target.to_string()])
    }
}

fn spawn_command(program: &str, args: &[String]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Launch the external app for `target` without blocking the UI thread.
fn spawn_external(target: &str, kind: MediaKind) {
    let (program, args) = external_command(target, kind);
    if spawn_command(program, &args) {
        return;
    }
    if program != "xdg-open" {
        let _ = spawn_command("xdg-open", &[target.to_string()]);
    }
}

/// Launch `mpv --force-window=yes -- <target>` (falling back to xdg-open).
fn spawn_mpv(target: &str) {
    let args = vec![
        "--force-window=yes".to_string(),
        "--".to_string(),
        target.to_string(),
    ];
    if !spawn_command("mpv", &args) {
        let _ = spawn_command("xdg-open", &[target.to_string()]);
    }
}

// ─────────────────────────────── small UI helpers ───────────────────────────

/// Build a theme from the current egui visuals so the viewer follows the
/// user's accent colour even though `show_artifact` only receives a [`Ui`].
fn theme_for(ui: &Ui) -> Theme {
    let accent = ui.visuals().hyperlink_color;
    Theme::from_accent(accent, 1.0)
}

/// Compact 24 px-high button used in the header, gallery strip and PDF bar.
fn small_button(ui: &mut Ui, theme: &Theme, text: &str, active: bool) -> egui::Response {
    small_button_enabled(ui, theme, text, active, true)
}

fn small_button_enabled(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let (fill, stroke, fg) = if active {
        (
            theme.accent_soft,
            theme.accent,
            theme::lighten(theme.accent, 0.5),
        )
    } else {
        (theme.card_hi, theme.border, theme.text)
    };
    let btn = egui::Button::new(RichText::new(text).size(11.5).color(fg))
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(7))
        .min_size(Vec2::new(0.0, 24.0));
    ui.add_enabled(enabled, btn)
}

fn uv_full() -> Rect {
    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0))
}

/// Paint a textured quad rotated clockwise by `rotation * 90°` around
/// `center`. Uses a manually-built mesh so 90°/180°/270° rotations keep the
/// GPU doing the sampling (no CPU re-encode).
fn paint_rotated_texture(
    painter: &egui::Painter,
    texture: egui::TextureId,
    center: Pos2,
    size: Vec2,
    rotation: u8,
    tint: Color32,
) {
    let corners = rotated_rect_corners(center, size, rotation);
    let uvs = [
        Pos2::new(0.0, 0.0),
        Pos2::new(1.0, 0.0),
        Pos2::new(1.0, 1.0),
        Pos2::new(0.0, 1.0),
    ];
    let mut mesh = egui::Mesh::with_texture(texture);
    for (pos, uv) in corners.iter().zip(uvs.iter()) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *pos,
            uv: *uv,
            color: tint,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Audio waveform: mirrored bars, played portion in the accent colour, plus a
/// playhead. Seeking is handled by the caller from the allocated response.
fn paint_waveform(ui: &Ui, rect: Rect, peaks: &[f32], progress: f32, theme: &Theme) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(10), theme.card);
    painter.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0, theme.border),
        StrokeKind::Inside,
    );
    let area = rect.shrink2(Vec2::new(12.0, 14.0));
    let mid = area.center().y;
    let half = area.height() * 0.5;
    let progress = progress.clamp(0.0, 1.0);
    let play_x = area.left() + area.width() * progress;
    if peaks.is_empty() {
        painter.line_segment(
            [Pos2::new(area.left(), mid), Pos2::new(area.right(), mid)],
            Stroke::new(1.0, theme::with_alpha(theme.muted, 0.6)),
        );
    } else {
        let n = peaks.len();
        let step = area.width() / n as f32;
        let bar_w = (step * 0.62).clamp(1.0, 4.0);
        for (i, pk) in peaks.iter().enumerate() {
            let x = area.left() + step * (i as f32 + 0.5);
            let amp = (*pk).clamp(0.0, 1.0) as f32;
            let h = (amp * half).max(1.2);
            let color = if x <= play_x {
                theme.accent_bright
            } else {
                theme::with_alpha(theme.muted, 0.55)
            };
            painter.rect_filled(
                Rect::from_center_size(Pos2::new(x, mid), Vec2::new(bar_w, h * 2.0)),
                CornerRadius::same(1),
                color,
            );
        }
    }
    painter.line_segment(
        [
            Pos2::new(play_x, area.top()),
            Pos2::new(play_x, area.bottom()),
        ],
        Stroke::new(1.5, theme.accent_bright),
    );
}

/// Toggle audio playback (restarting from 0 when the track has finished).
fn audio_toggle(player: &mut Option<AudioPlayer>, error: &mut Option<String>, duration: f64) {
    let Some(p) = player.as_mut() else {
        return;
    };
    if p.is_playing() {
        p.pause();
        return;
    }
    if p.is_finished() || (duration > 0.0 && p.position() >= duration - 0.05) {
        p.seek(0.0);
    }
    if let Err(e) = p.play() {
        *error = Some(e.message);
    }
}

/// CSV table: header stays pinned while rows virtualise vertically, and the
/// whole table scrolls horizontally when there are more columns than fit.
fn render_csv(
    ui: &mut Ui,
    headers: &[String],
    rows: &[Vec<String>],
    delimiter: char,
    truncated: bool,
    key: &str,
    theme: &Theme,
    lang: Lang,
) {
    let _ = (delimiter, truncated);
    let cols = csv_col_count(headers, rows);
    if cols == 0 {
        ui.add(
            Label::new(
                RichText::new(tr(lang, "no_rows"))
                    .size(12.5)
                    .color(theme.muted),
            )
            .selectable(false),
        );
        return;
    }
    let widths = csv_column_widths(headers, rows, cols);
    let content_w: f32 = widths.iter().sum::<f32>() + 8.0 * (cols.saturating_sub(1)) as f32 + 28.0;
    let avail = ui.available_size();
    let table_w = content_w.max(avail.x - 12.0);
    let table_h = (avail.y - 8.0).max(80.0);
    let id = key.to_string();
    egui::ScrollArea::horizontal()
        .id_salt(("xyrion-csv-h", id.clone()))
        .auto_shrink([false, false])
        .max_height(avail.y)
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(table_w, table_h),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.set_min_size(Vec2::new(table_w, table_h));
                    let mut builder = egui_extras::TableBuilder::new(ui)
                        .id_salt(("xyrion-csv-t", id.clone()))
                        .striped(true)
                        .resizable(false)
                        .cell_layout(egui::Layout::left_to_right(Align::Center))
                        .max_scroll_height(table_h)
                        .min_scrolled_height(table_h)
                        .auto_shrink([false, false]);
                    for w in &widths {
                        builder = builder.column(egui_extras::Column::exact(*w));
                    }
                    let cols_n = cols;
                    let headers_owned: Vec<String> = (0..cols_n)
                        .map(|i| headers.get(i).cloned().unwrap_or_default())
                        .collect();
                    builder
                        .header(24.0, move |mut header| {
                            for h in &headers_owned {
                                header.col(|ui| {
                                    ui.add(
                                        Label::new(
                                            RichText::new(h)
                                                .size(11.5)
                                                .strong()
                                                .color(theme.accent_bright),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(22.0, rows.len(), |mut row| {
                                let idx = row.index();
                                let r = &rows[idx];
                                for c in 0..cols_n {
                                    row.col(|ui| {
                                        let cell = r.get(c).map(|s| s.as_str()).unwrap_or("");
                                        let label = Label::new(
                                            RichText::new(cell).size(11.5).color(theme.text),
                                        )
                                        .truncate()
                                        .selectable(false);
                                        let resp = ui.add(label);
                                        if cell.chars().count() > 24 {
                                            resp.on_hover_text(cell);
                                        }
                                    });
                                }
                            });
                        });
                },
            );
        });
}

/// Placeholder item used by the image viewer's defensive fallback branch
/// (when the cache entry vanished between the ready check and the draw).
fn media_item_stub(key: &str) -> MediaItem {
    MediaItem {
        source: key.to_string(),
        kind: MediaKind::Image,
        caption: None,
    }
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn v2(x: f32, y: f32) -> Vec2 {
        Vec2::new(x, y)
    }

    fn approx<T: Into<f64> + Copy>(a: T, b: T) {
        let (a, b) = (a.into(), b.into());
        assert!((a - b).abs() < 1e-3, "expected {b}, got {a}");
    }

    fn approx64(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "expected {b}, got {a}");
    }

    fn approx_pos(a: Pos2, b: Pos2) {
        assert!(
            (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3,
            "expected {b:?}, got {a:?}"
        );
    }

    fn info(kind: MediaKind) -> MediaInfo {
        MediaInfo {
            kind,
            ..Default::default()
        }
    }

    // ── fit / zoom / pan / rotate ──────────────────────────────────────────

    #[test]
    fn fit_scale_respects_aspect_and_never_upscales() {
        // 4K 16:9 wallpaper in a 860x490 viewer: width-limited
        // (860/3840 = 0.224 < 490/2160 = 0.227), so the width fills and the
        // height letterboxes.
        let s = fit_scale(v2(860.0, 490.0), v2(3840.0, 2160.0), 0);
        approx(s, 860.0 / 3840.0);
        assert!((3840.0 * s - 860.0).abs() < 1e-3);
        assert!(2160.0 * s <= 490.0 + 1e-3);

        // Rotated 90°: 2160 wide x 3840 tall → height-limited
        // (490/3840 = 0.128 < 860/2160 = 0.398).
        let r = fit_scale(v2(860.0, 490.0), v2(3840.0, 2160.0), 1);
        approx(r, 490.0 / 3840.0);
        assert!((3840.0 * r - 490.0).abs() < 1e-3);
        assert!(2160.0 * r <= 860.0 + 1e-3);

        // Tiny image is shown at 100%, not blown up.
        approx(fit_scale(v2(800.0, 600.0), v2(100.0, 80.0), 0), 1.0);
        // Degenerate inputs fall back to 1.0 instead of NaN/inf.
        approx(fit_scale(v2(0.0, 0.0), v2(100.0, 100.0), 0), 1.0);
        approx(fit_scale(v2(100.0, 100.0), v2(0.0, 0.0), 0), 1.0);
    }

    #[test]
    fn zoom_is_clamped_to_supported_range() {
        approx(clamp_zoom(0.0001), ZOOM_MIN);
        approx(clamp_zoom(0.5), 0.5);
        approx(clamp_zoom(999.0), ZOOM_MAX);
        approx(clamp_zoom(f32::NAN), 1.0);
        approx(clamp_zoom(f32::INFINITY), 1.0);
    }

    #[test]
    fn zoom_pan_adjust_keeps_cursor_anchor_fixed() {
        // Cursor at +100 px from centre, pan 0, scale 1 -> 2.
        // The image point under the cursor is 100 px from centre; after
        // doubling it sits at 200 px, so pan must move -100 to stay put.
        let pan = zoom_pan_adjust(Vec2::ZERO, v2(100.0, 0.0), 1.0, 2.0);
        approx(pan.x, -100.0);
        approx(pan.y, 0.0);
        // With an existing pan of -20 and anchor at +40, scale 0.5 -> 1.0:
        // image point = (40 - (-20)) / 0.5 = 120; new pan = -20 + 120*(0.5-1) = -80.
        // For y: image point = (0 - 10) / 0.5 = -20; new pan = 10 + (-20)*(-0.5) = 20.
        let pan = zoom_pan_adjust(v2(-20.0, 10.0), v2(40.0, 0.0), 0.5, 1.0);
        approx(pan.x, -80.0);
        approx(pan.y, 20.0);
        // Degenerate old scale leaves pan untouched.
        assert_eq!(
            zoom_pan_adjust(v2(3.0, 4.0), v2(1.0, 1.0), 0.0, 2.0),
            v2(3.0, 4.0)
        );
    }

    #[test]
    fn pan_is_clamped_to_content_bounds() {
        // Content smaller than the viewport: cannot pan at all.
        assert_eq!(
            clamp_pan(v2(50.0, -40.0), v2(200.0, 100.0), v2(400.0, 300.0)),
            Vec2::ZERO
        );
        // Content wider than the viewport: allowed range ±(1000-400)/2 = ±300.
        let p = clamp_pan(v2(500.0, 0.0), v2(1000.0, 300.0), v2(400.0, 300.0));
        approx(p.x, 300.0);
        approx(p.y, 0.0);
        let p = clamp_pan(v2(-120.0, 0.0), v2(1000.0, 300.0), v2(400.0, 300.0));
        approx(p.x, -120.0);
        // Tall content: y range ±(900-300)/2 = ±300.
        let p = clamp_pan(v2(0.0, -900.0), v2(400.0, 900.0), v2(400.0, 300.0));
        approx(p.y, -300.0);
    }

    #[test]
    fn rotated_size_and_next_rotation_cycle() {
        assert_eq!(rotated_size(v2(3840.0, 2160.0), 0), v2(3840.0, 2160.0));
        assert_eq!(rotated_size(v2(3840.0, 2160.0), 1), v2(2160.0, 3840.0));
        assert_eq!(rotated_size(v2(3840.0, 2160.0), 2), v2(3840.0, 2160.0));
        assert_eq!(rotated_size(v2(3840.0, 2160.0), 3), v2(2160.0, 3840.0));
        assert_eq!(next_rotation(0), 1);
        assert_eq!(next_rotation(1), 2);
        assert_eq!(next_rotation(2), 3);
        assert_eq!(next_rotation(3), 0);
        assert_eq!(next_rotation(7), 0);
    }

    #[test]
    fn rotated_corners_map_clockwise() {
        // 100x40 rectangle centred at (10, 20). Rotation 0: TL, TR, BR, BL.
        let c = rotated_rect_corners(Pos2::new(10.0, 20.0), v2(100.0, 40.0), 0);
        approx_pos(c[0], Pos2::new(-40.0, 0.0));
        approx_pos(c[1], Pos2::new(60.0, 0.0));
        approx_pos(c[2], Pos2::new(60.0, 40.0));
        approx_pos(c[3], Pos2::new(-40.0, 40.0));

        // 90° clockwise around (0,0): TL(-50,-20) -> (+20,-50) top-right,
        // TR(50,-20) -> (+20,+50) bottom-right, BR(50,20) -> (-20,50) bottom-left,
        // BL(-50,20) -> (-20,-50) top-left. The TL corner (UV 0,0) lands at the
        // top-right, i.e. the image content rotates clockwise.
        let c = rotated_rect_corners(Pos2::new(0.0, 0.0), v2(100.0, 40.0), 1);
        approx_pos(c[0], Pos2::new(20.0, -50.0));
        approx_pos(c[1], Pos2::new(20.0, 50.0));
        approx_pos(c[2], Pos2::new(-20.0, 50.0));
        approx_pos(c[3], Pos2::new(-20.0, -50.0));

        // 180°: every corner is mirrored through the centre.
        let c = rotated_rect_corners(Pos2::new(0.0, 0.0), v2(100.0, 40.0), 2);
        approx_pos(c[0], Pos2::new(50.0, 20.0));
        approx_pos(c[1], Pos2::new(-50.0, 20.0));
        approx_pos(c[2], Pos2::new(-50.0, -20.0));
        approx_pos(c[3], Pos2::new(50.0, -20.0));

        // 270°: TL -> bottom-left, TR -> top-left.
        let c = rotated_rect_corners(Pos2::new(0.0, 0.0), v2(100.0, 40.0), 3);
        approx_pos(c[0], Pos2::new(-20.0, 50.0));
        approx_pos(c[1], Pos2::new(-20.0, -50.0));
        approx_pos(c[2], Pos2::new(20.0, -50.0));
        approx_pos(c[3], Pos2::new(20.0, 50.0));
    }

    #[test]
    fn view_transform_fit_actual_zoom_and_rotate() {
        let area = v2(860.0, 490.0);
        let base = v2(3840.0, 2160.0);
        let mut view = ViewTransform::default();
        // Default = fit: effective scale is the fit scale (860/3840 here).
        approx(view.effective_scale(area, base), 860.0 / 3840.0);
        // Zoom in from fit: turns into absolute zoom at 1.25x the fit scale.
        let fit = view.effective_scale(area, base);
        view.zoom_by(area, base, ZOOM_STEP, Vec2::ZERO);
        assert!(!view.fit);
        approx(view.zoom, fit * ZOOM_STEP);
        approx(view.effective_scale(area, base), fit * ZOOM_STEP);
        // Zooming way out clamps at ZOOM_MIN; zooming in clamps at ZOOM_MAX.
        for _ in 0..40 {
            view.zoom_by(area, base, 1.0 / ZOOM_STEP, Vec2::ZERO);
        }
        approx(view.zoom, ZOOM_MIN);
        for _ in 0..80 {
            view.zoom_by(area, base, ZOOM_STEP, Vec2::ZERO);
        }
        approx(view.zoom, ZOOM_MAX);

        // 100% sets an absolute scale of 1.0 and recentres.
        view.pan = v2(33.0, -12.0);
        view.set_actual();
        assert!(!view.fit);
        approx(view.zoom, 1.0);
        assert_eq!(view.pan, Vec2::ZERO);

        // Fit recentres and restores fit mode.
        view.set_fit();
        assert!(view.fit);
        assert_eq!(view.pan, Vec2::ZERO);

        // Rotate advances 0→1→2→3→0 and clears pan.
        view.pan = v2(5.0, 5.0);
        for expected in [1u8, 2, 3, 0] {
            view.rotate();
            assert_eq!(view.rotation, expected);
            assert_eq!(view.pan, Vec2::ZERO);
        }

        // Reset returns to the default fit state.
        view.set_actual();
        view.rotate();
        view.pan = v2(10.0, 10.0);
        view.reset();
        assert_eq!(view, ViewTransform::default());
    }

    #[test]
    fn apply_view_action_dispatches_header_buttons() {
        let area = v2(400.0, 300.0);
        let base = v2(1000.0, 500.0);
        let mut view = ViewTransform::default();
        // Fit scale: min(400/1000, 300/500) = 0.4.
        apply_view_action(&mut view, area, base, ViewAction::ZoomIn);
        assert!(!view.fit);
        approx(view.zoom, 0.4 * ZOOM_STEP);
        apply_view_action(&mut view, area, base, ViewAction::Actual);
        approx(view.zoom, 1.0);
        apply_view_action(&mut view, area, base, ViewAction::Rotate);
        assert_eq!(view.rotation, 1);
        apply_view_action(&mut view, area, base, ViewAction::Fit);
        assert!(view.fit);
        // Rotated 90°, the fit scale becomes min(400/500, 300/1000) = 0.3;
        // zooming out from fit uses that as the starting point.
        approx(view.effective_scale(area, base), 0.3);
        apply_view_action(&mut view, area, base, ViewAction::ZoomOut);
        assert!(!view.fit);
        approx(view.zoom, 0.3 / ZOOM_STEP);
    }

    // ── gallery ────────────────────────────────────────────────────────────

    #[test]
    fn gallery_navigation_wraps_around() {
        assert_eq!(wrap_index(0, 5, -1), 4);
        assert_eq!(wrap_index(4, 5, 1), 0);
        assert_eq!(wrap_index(2, 5, 1), 3);
        assert_eq!(wrap_index(2, 5, -1), 1);
        assert_eq!(wrap_index(0, 1, 1), 0);
        assert_eq!(wrap_index(0, 1, -1), 0);
        assert_eq!(wrap_index(3, 0, 1), 0);
        assert_eq!(wrap_index(3, 0, -1), 0);
        assert_eq!(wrap_index(0, 5, -2), 3);
        assert_eq!(wrap_index(0, 5, 7), 2);
    }

    #[test]
    fn gallery_counter_is_one_based_and_clamped() {
        assert_eq!(gallery_counter(0, 5), "1 / 5");
        assert_eq!(gallery_counter(1, 5), "2 / 5");
        assert_eq!(gallery_counter(4, 5), "5 / 5");
        assert_eq!(gallery_counter(9, 5), "5 / 5");
        assert_eq!(gallery_counter(0, 0), "0 / 0");
    }

    // ── info formatting ────────────────────────────────────────────────────

    #[test]
    fn mismatch_warning_is_localised_and_only_when_flagged() {
        let mut i = info(MediaKind::Image);
        i.extension = Some("jpg".into());
        i.actual_format = "WebP".into();
        i.format_mismatch = Some("Extension .jpg, but the content is WebP".into());
        assert_eq!(
            mismatch_text(&i, Lang::En).as_deref(),
            Some("Extension .jpg, but the content is WebP")
        );
        assert_eq!(
            mismatch_text(&i, Lang::Id).as_deref(),
            Some("Ekstensi .jpg, tetapi isinya WebP")
        );
        // A valid extension (no mismatch flag) never warns.
        i.format_mismatch = None;
        assert_eq!(mismatch_text(&i, Lang::En), None);
        // Fallback to the core message when extension/format are missing.
        let mut j = info(MediaKind::Image);
        j.format_mismatch = Some("core note".into());
        assert_eq!(mismatch_text(&j, Lang::En).as_deref(), Some("core note"));
    }

    #[test]
    fn info_chips_cover_image_audio_video_pdf_and_animation() {
        // 4K WebP wallpaper mislabelled as .jpg.
        let mut img = info(MediaKind::Image);
        img.actual_format = "WebP".into();
        img.width = Some(3840);
        img.height = Some(2160);
        img.size_bytes = Some(255_864);
        img.extension = Some("jpg".into());
        img.format_mismatch = Some("Extension .jpg, but the content is WebP".into());
        let chips = info_chips(&img, Lang::En);
        assert_eq!(chips, vec!["WebP", "3840×2160", "249.9 KB"]);
        assert_eq!(
            mismatch_text(&img, Lang::En).as_deref(),
            Some("Extension .jpg, but the content is WebP")
        );

        // Animated GIF adds a frame chip.
        let mut gif = info(MediaKind::Image);
        gif.actual_format = "GIF".into();
        gif.width = Some(320);
        gif.height = Some(240);
        gif.size_bytes = Some(4096);
        gif.details.push(("Animation".into(), "24 frames".into()));
        assert_eq!(
            info_chips(&gif, Lang::En),
            vec!["GIF", "320×240", "4.0 KB", "24 frames"]
        );
        assert_eq!(
            info_chips(&gif, Lang::Id),
            vec!["GIF", "320×240", "4.0 KB", "24 frame"]
        );

        // Audio: format, duration, size.
        let mut aud = info(MediaKind::Audio);
        aud.actual_format = "MP3".into();
        aud.duration_s = Some(225.0);
        aud.size_bytes = Some(4 * 1024 * 1024);
        assert_eq!(info_chips(&aud, Lang::En), vec!["MP3", "3:45", "4.0 MB"]);

        // Video: format, dimensions, duration, size.
        let mut vid = info(MediaKind::Video);
        vid.actual_format = "MP4".into();
        vid.width = Some(1280);
        vid.height = Some(720);
        vid.duration_s = Some(8.0);
        vid.size_bytes = Some(1_048_576);
        assert_eq!(
            info_chips(&vid, Lang::En),
            vec!["MP4", "1280×720", "0:08", "1.0 MB"]
        );

        // PDF: format, pages (singular/plural), size.
        let mut pdf = info(MediaKind::Pdf);
        pdf.actual_format = "PDF".into();
        pdf.pages = Some(3);
        pdf.size_bytes = Some(1_258_291);
        assert_eq!(info_chips(&pdf, Lang::En), vec!["PDF", "3 pages", "1.2 MB"]);
        assert_eq!(
            info_chips(&pdf, Lang::Id),
            vec!["PDF", "3 halaman", "1.2 MB"]
        );
        pdf.pages = Some(1);
        assert_eq!(info_chips(&pdf, Lang::En), vec!["PDF", "1 page", "1.2 MB"]);
    }

    #[test]
    fn text_stats_chips_describe_csv_and_code() {
        let csv = TextPreview::Csv {
            headers: vec!["a".into(), "b".into(), "c".into()],
            rows: vec![vec!["1".into(), "2".into(), "3".into()]; 42],
            delimiter: ',',
            truncated: true,
        };
        assert_eq!(
            text_stats_chips(&csv, Lang::En),
            vec!["42 rows", "3 cols", "delim ,", "truncated"]
        );
        assert_eq!(
            text_stats_chips(&csv, Lang::Id),
            vec!["42 baris", "3 kolom", "pemisah ,", "dipotong"]
        );

        let tsv = TextPreview::Csv {
            headers: vec!["only".into()],
            rows: vec![vec!["x".into()]],
            delimiter: '\t',
            truncated: false,
        };
        assert_eq!(
            text_stats_chips(&tsv, Lang::En),
            vec!["1 row", "1 col", "delim TAB"]
        );

        let code = TextPreview::Code {
            text: "fn main() {\n    println!(\"hi\");\n}\n".into(),
            language: Some("rs".into()),
        };
        assert_eq!(text_stats_chips(&code, Lang::En), vec!["3 lines"]);
        let one_line = TextPreview::Plain("hello".into());
        assert!(text_stats_chips(&one_line, Lang::En).is_empty());
        let md = TextPreview::Markdown("# hi".into());
        assert!(text_stats_chips(&md, Lang::En).is_empty());
    }

    #[test]
    fn delimiter_labels_and_short_error() {
        assert_eq!(delimiter_label(','), ",");
        assert_eq!(delimiter_label(';'), ";");
        assert_eq!(delimiter_label('|'), "|");
        assert_eq!(delimiter_label('\t'), "TAB");
        assert_eq!(delimiter_label(':'), ":");

        assert_eq!(short_error("first line\nsecond", 40), "first line");
        assert_eq!(short_error("  \n  hello  \n", 40), "hello");
        assert_eq!(short_error("abcdefghij", 4), "abcd…");
        assert_eq!(short_error("", 10), "");
        // UTF-8 safe clipping (no panics on multi-byte chars).
        assert_eq!(short_error("日本語テスト", 2), "日本…");
    }

    // ── text helpers ───────────────────────────────────────────────────────

    #[test]
    fn clip_text_and_lines_are_utf8_safe() {
        assert_eq!(clip_text("abc", 3), ("abc", false));
        assert_eq!(clip_text("abcdef", 3), ("abc", true));
        assert_eq!(clip_text("日本語", 2), ("日本", true));
        assert_eq!(clip_text("日本語", 3), ("日本語", false));
        assert_eq!(clip_text("", 0), ("", false));
        assert_eq!(clip_text("a", 0), ("", true));

        // Lines: 4 lines, keep 2 (the kept lines include their trailing
        // newline, so the result is "a\nb\n" = 2 lines for `.lines()`).
        let text = "a\nb\nc\nd";
        assert_eq!(clip_text_lines(text, 1000, 2), ("a\nb\n", true));
        assert_eq!(clip_text_lines(text, 1000, 2).0.lines().count(), 2);
        assert_eq!(clip_text_lines(text, 1000, 4), ("a\nb\nc\nd", false));
        assert_eq!(clip_text_lines(text, 1000, 9), ("a\nb\nc\nd", false));
        assert_eq!(clip_text_lines("a\nb\nc\nd", 3, 9), ("a\nb", true));
        assert_eq!(clip_text_lines("", 10, 2), ("", false));
    }

    #[test]
    fn fence_markdown_escapes_backtick_runs() {
        assert_eq!(fence_markdown("hello", None), "```\nhello\n```");
        assert_eq!(
            fence_markdown("{\"a\": 1}", Some("json")),
            "```json\n{\"a\": 1}\n```"
        );
        // Body containing ``` needs a longer fence.
        let f = fence_markdown("a\n```\nb", Some("md"));
        assert!(f.starts_with("````md\n"), "{f}");
        assert!(f.ends_with("\n````"), "{f}");
        assert!(f.contains("```"));
        // A run of 4 backticks needs 5.
        let f = fence_markdown("````", None);
        assert!(f.starts_with("`````\n"), "{f}");
        // Empty language is just a bare fence.
        assert_eq!(fence_markdown("x", Some("  ")), "```\nx\n```");
    }

    #[test]
    fn csv_sizing_counts_cols_and_clamps_widths() {
        let headers = vec!["name".to_string(), "age".to_string()];
        let rows = vec![
            vec!["alice".to_string(), "30".to_string()],
            vec!["bob".to_string(), "4".to_string()],
            vec!["a".to_string(), "b".to_string(), "extra".to_string()],
        ];
        assert_eq!(csv_col_count(&headers, &rows), 3);
        let widths = csv_column_widths(&headers, &rows, 3);
        assert_eq!(widths.len(), 3);
        // Short cells hit the 64 px minimum.
        approx(widths[1], 64.0);
        // "alice"/"name" is 5 chars → 5*6.6+22 = 55 → still clamped to 64.
        approx(widths[0], 64.0);
        // Long cells grow and cap at 280.
        let long = vec![vec!["x".repeat(100)]];
        let widths = csv_column_widths(&[], &long, 1);
        approx(widths[0], 280.0);
        // 20 chars → 20*6.6+22 = 154.
        let mid = vec![vec!["abcdefghijklmnopqrst".to_string()]];
        let widths = csv_column_widths(&[], &mid, 1);
        approx(widths[0], 154.0);
    }

    // ── media geometry ─────────────────────────────────────────────────────

    #[test]
    fn letterbox_rect_fits_without_distortion() {
        let area = Rect::from_min_size(Pos2::new(0.0, 0.0), v2(800.0, 400.0));
        // 16:9 inside a 2:1 area → height-limited, width = 400 * 16/9.
        let r = letterbox_rect(area, 16.0 / 9.0);
        approx(r.width(), 400.0 * 16.0 / 9.0);
        approx(r.height(), 400.0);
        approx(r.center().x, 400.0);
        approx(r.center().y, 200.0);
        // 1:1 inside 800x400 → height-limited, 400x400 centered.
        let r = letterbox_rect(area, 1.0);
        approx(r.width(), 400.0);
        approx(r.height(), 400.0);
        approx(r.center().x, 400.0);
        // 4:1 inside 800x400 → width-limited, 800x200 centered.
        let r = letterbox_rect(area, 4.0);
        approx(r.width(), 800.0);
        approx(r.height(), 200.0);
        approx(r.center().y, 200.0);
        // Degenerate aspect falls back to 16:9 rather than producing NaN.
        let r = letterbox_rect(area, 0.0);
        approx(r.width(), 400.0 * 16.0 / 9.0);
    }

    #[test]
    fn video_render_dims_cap_at_720p_and_keep_aspect() {
        // 1600x900 at 1x → capped to 1280x720.
        assert_eq!(video_render_dims(v2(1600.0, 900.0), 1.0), (1280, 720));
        // 800x450 at 1x stays.
        assert_eq!(video_render_dims(v2(800.0, 450.0), 1.0), (800, 450));
        // 400x225 at 2x → 800x450.
        assert_eq!(video_render_dims(v2(400.0, 225.0), 2.0), (800, 450));
        // Tiny area clamps to at least 64 px.
        assert_eq!(video_render_dims(v2(10.0, 10.0), 1.0), (64, 64));
        // Degenerate ppp falls back to 1.0.
        assert_eq!(video_render_dims(v2(320.0, 180.0), 0.0), (320, 180));
    }

    #[test]
    fn seek_target_clamps_to_duration() {
        approx64(seek_target(3.0, 10.0, -5.0), 0.0);
        approx64(seek_target(8.0, 10.0, 5.0), 10.0);
        approx64(seek_target(5.0, 10.0, 2.5), 7.5);
        approx64(seek_target(1.0, 0.0, 5.0), 6.0);
        approx64(seek_target(1.0, 10.0, f64::NAN), 0.0);
    }

    #[test]
    fn pdf_target_width_buckets_and_clamps() {
        // Fit (≈0.38 scale) at 1x: below the minimum → 1000.
        assert_eq!(pdf_target_width(0.38, 1.0), 1000);
        // 100% page (scale 1.0) at 1x: 900*1*1.5 = 1350 → bucket 1400.
        assert_eq!(pdf_target_width(1.0, 1.0), 1400);
        // 100% at 2x: 2700 → clamped to 2400.
        assert_eq!(pdf_target_width(1.0, 2.0), 2400);
        // 2x zoom at 1x: 2700 → 2400.
        assert_eq!(pdf_target_width(2.0, 1.0), 2400);
        // 150% at 1x: 2025 → bucket 2000.
        assert_eq!(pdf_target_width(1.5, 1.0), 2000);
        // Invalid inputs fall back to scale 1.0 / ppp 1.0.
        assert_eq!(pdf_target_width(f32::NAN, 1.0), 1400);
        assert_eq!(pdf_target_width(1.0, 0.0), 1400);
        // Cache keys include path, page and width bucket.
        assert_eq!(
            pdf_cache_key("/tmp/a.pdf", 2, 1400),
            "pdf:/tmp/a.pdf:2:1400"
        );
        assert_eq!(thumb_cache_key("/tmp/a.png"), "thumb:/tmp/a.png");
    }

    // ── external apps ──────────────────────────────────────────────────────

    #[test]
    fn external_command_prefers_mpv_for_video_only() {
        let (prog, args) = external_command("/tmp/movie.mp4", MediaKind::Video);
        assert_eq!(prog, "mpv");
        assert_eq!(args, vec!["--force-window=yes", "--", "/tmp/movie.mp4"]);
        for kind in [
            MediaKind::Image,
            MediaKind::Audio,
            MediaKind::Pdf,
            MediaKind::Office,
            MediaKind::Text,
            MediaKind::Csv,
            MediaKind::Json,
            MediaKind::Markdown,
            MediaKind::Unknown,
        ] {
            let (prog, args) = external_command("/tmp/file", kind);
            assert_eq!(prog, "xdg-open");
            assert_eq!(args, vec!["/tmp/file"]);
        }
        // Remote URLs are passed through untouched.
        let (prog, args) = external_command("https://example.com/a.mp4", MediaKind::Video);
        assert_eq!(prog, "mpv");
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.com/a.mp4")
        );
    }

    #[test]
    fn source_display_name_strips_paths_and_queries() {
        assert_eq!(source_display_name("/home/u/Pictures/1.jpg"), "1.jpg");
        assert_eq!(
            source_display_name("https://example.com/a/b.png?x=1#frag"),
            "b.png"
        );
        assert_eq!(source_display_name("~/Pictures/1.jpg"), "1.jpg");
        assert_eq!(source_display_name("  \"/tmp/x.webp\"  "), "x.webp");
        assert_eq!(source_display_name("https://example.com/"), "example.com");
    }

    // ── loaded-message bookkeeping (no UI, no threads) ─────────────────────

    #[test]
    fn media_ui_lang_defaults_to_english_and_can_be_changed() {
        let mut ui = MediaUi::new();
        assert_eq!(ui.lang, Lang::En);
        ui.set_lang(Lang::Id);
        assert_eq!(ui.lang, Lang::Id);
        ui.set_lang(Lang::En);
        assert_eq!(ui.lang, Lang::En);
        assert!(ui.take_open_requests().is_empty());
        ui.stop_all();
    }

    #[test]
    fn image_cache_evicts_least_recently_used_and_reports_textures() {
        let mut cache = ImageCache::new();
        let make = |n: usize| CachedImage {
            path: format!("/tmp/{n}.png"),
            open_source: format!("/tmp/{n}.png"),
            frames: vec![RgbaFrame {
                width: 2,
                height: 2,
                rgba: vec![0u8; 16],
                delay_ms: 0,
            }],
            textures: Vec::new(),
            width: 2,
            height: 2,
            bytes: 16,
        };
        // Insert more than the entry cap; the oldest entries are evicted.
        for i in 0..IMAGE_CACHE_MAX_ENTRIES + 2 {
            cache.insert(format!("k{i}"), make(i));
        }
        assert!(cache.get("k0").is_none());
        assert!(cache.get("k1").is_none());
        assert!(cache.get("k2").is_some());
        assert!(cache
            .get(&format!("k{}", IMAGE_CACHE_MAX_ENTRIES + 1))
            .is_some());
        assert_eq!(cache.entries.len(), IMAGE_CACHE_MAX_ENTRIES);
        // A got-check on an existing key keeps it alive.
        cache.touch("k2");
        cache.insert("k_new".into(), make(99));
        assert!(cache.get("k2").is_some());
        assert!(cache.get("k3").is_none());
    }

    #[test]
    fn frame_cache_is_bounded_and_lru() {
        let mut cache = FrameCache::new(2, 1024 * 1024);
        let frame = |v: u8| RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![v, 0, 0, 255],
            delay_ms: 0,
        };
        cache.insert("a".into(), frame(1));
        cache.insert("b".into(), frame(2));
        cache.insert("c".into(), frame(3));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get("a").is_none());
        cache.touch("b");
        cache.insert("d".into(), frame(4));
        assert!(cache.get("b").is_some());
        assert!(cache.get("c").is_none());
        assert!(cache.get("d").is_some());
    }

    #[test]
    fn lru_map_caps_entries_and_removes_cleanly() {
        let mut map: LruMap<u32> = LruMap::new(2);
        map.insert("a".into(), 1);
        map.insert("b".into(), 2);
        map.insert("c".into(), 3);
        assert!(!map.contains("a"));
        assert!(map.contains("b"));
        assert!(map.contains("c"));
        assert_eq!(map.remove("b"), Some(2));
        assert!(!map.contains("b"));
        assert_eq!(map.remove("b"), None);
        assert_eq!(map.get("c"), Some(&3));
        map.insert("d".into(), 4);
        assert_eq!(map.get("c"), Some(&3));
        assert_eq!(map.get("d"), Some(&4));
        map.insert("e".into(), 5);
        assert!(map.get("c").is_none());
        assert_eq!(map.get("d"), Some(&4));
        assert_eq!(map.get("e"), Some(&5));
        // get_mut refreshes recency: touching d before inserting f evicts e.
        assert_eq!(map.get_mut("d"), Some(&mut 4));
        map.insert("f".into(), 6);
        assert!(map.get("e").is_none());
        assert!(map.get("d").is_some());
        assert!(map.get("f").is_some());
    }
    // ── headless egui smoke tests ──────────────────────────────────────────
    //
    // These drive the real `show_artifact` / `inline_image` rendering through
    // a headless `egui::Context` (no GPU / audio / video device) against the
    // optional fixture directory `/tmp/xyrion-media-fixtures`. They are
    // skipped automatically when the fixtures (or poppler-utils for the PDF
    // case) are not present, so CI stays green without them.

    fn fixture(name: &str) -> Option<String> {
        let p = Path::new("/tmp/xyrion-media-fixtures").join(name);
        if p.is_file() {
            Some(p.to_string_lossy().to_string())
        } else {
            None
        }
    }

    fn smoke_mctx() -> MediaCtx {
        let base =
            std::env::temp_dir().join(format!("xyrion-ui-media-smoke-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base);
        MediaCtx {
            paths: crate::config::AppPaths {
                config_dir: base.join("config"),
                data_dir: base.join("data"),
                socket_path: base.join("xyrion.sock"),
            },
            workspace_root: "/tmp/xyrion-media-fixtures".into(),
            sensitive_paths: vec!["~/.ssh".into()],
        }
    }

    fn smoke_raw() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, v2(900.0, 620.0))),
            // Headless contexts default to 2048 px; the 4K fixture needs more.
            max_texture_side: Some(16_384),
            ..Default::default()
        }
    }

    fn smoke_artifact(id: u64, spec: media::MediaSpec) -> Artifact {
        Artifact {
            id,
            title: "Smoke".into(),
            content: String::new(),
            media: Some(spec),
            created: String::new(),
            closed: false,
        }
    }

    /// Run one headless egui frame. `FullOutput::textures_delta` must be
    /// consumed (dropping it unapplied panics in epaint), so clear it here.
    fn smoke_frame(ctx: &egui::Context, raw: egui::RawInput, mut run: impl FnMut(&mut Ui)) {
        let mut output = ctx.run_ui(raw, |ui| run(ui));
        output.textures_delta.clear();
    }

    /// Run frames of `show_artifact` until `ready` is true (or `max_frames`).
    fn run_artifact_frames(
        ctx: &egui::Context,
        media_ui: &mut MediaUi,
        art: &Artifact,
        mctx: &MediaCtx,
        max_frames: usize,
        ready: impl Fn(&MediaUi) -> bool,
    ) -> bool {
        for _ in 0..max_frames {
            let raw = smoke_raw();
            smoke_frame(&ctx, raw, |ui| {
                media_ui.show_artifact(ui, art, mctx);
            });
            if ready(media_ui) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        ready(media_ui)
    }

    #[test]
    #[ignore = "headless smoke test; run with --ignored (needs /tmp/xyrion-media-fixtures)"]
    fn smoke_gallery_image_4k_webp_mislabeled_headless() {
        let (Some(wp), Some(photo)) = (fixture("wallpaper-webp-as-jpg.jpg"), fixture("photo.png"))
        else {
            return;
        };
        let mctx = smoke_mctx();
        let spec = media::build_spec(&[wp.clone(), photo.clone()], None, &mctx).expect("spec");
        assert_eq!(spec.len(), 2);
        assert_eq!(spec.items[0].kind, MediaKind::Image);
        let keys: Vec<String> = spec.items.iter().map(|i| i.source.clone()).collect();
        let art = smoke_artifact(7, spec);
        let ctx = egui::Context::default();
        let mut media_ui = MediaUi::new();

        // The 4K WebP mislabelled `.jpg` must probe + decode + draw.
        assert!(
            run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 2500, |m| {
                m.images.get(&keys[0]).is_some()
            }),
            "{}",
            format!(
                "4K WebP fixture did not decode in time (pending={} err={:?} info={:?})",
                media_ui.pending.contains(&keys[0]),
                media_ui.errors.get(&keys[0]),
                media_ui
                    .infos
                    .get(&keys[0])
                    .map(|i| i.actual_format.clone())
            )
        );
        // A few more frames upload the texture and draw the viewer.
        let _ = run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 4, |_| false);
        let info = media_ui.infos.get(&keys[0]).cloned().expect("probe info");
        assert_eq!(info.kind, MediaKind::Image);
        assert_eq!(info.actual_format, "WebP");
        assert_eq!(info.extension.as_deref(), Some("jpg"));
        assert_eq!((info.width, info.height), (Some(3840), Some(2160)));
        let warning = mismatch_text(&info, Lang::En).expect("mismatch warning");
        assert!(warning.contains("Extension .jpg"), "{warning}");
        assert!(warning.contains("WebP"), "{warning}");
        let cached = media_ui.images.get(&keys[0]).expect("cached image");
        assert_eq!((cached.width, cached.height), (3840, 2160));
        assert!(
            cached.textures.first().and_then(|t| t.as_ref()).is_some(),
            "4K texture was not uploaded"
        );
        let sess = media_ui.sessions.get(&7).expect("session stored");
        assert_eq!(sess.index, 0);
        assert_eq!(sess.current_key.as_deref(), Some(keys[0].as_str()));

        // Switch to the second gallery item (as Next / ArrowRight would) and
        // let it load + draw; the session keeps per-item state.
        {
            let sess = media_ui.sessions.get_mut(&7).expect("session");
            sess.index = 1;
            sess.current_key = None;
        }
        assert!(
            run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 2000, |m| {
                m.images.get(&keys[1]).is_some()
            }),
            "{}",
            format!(
                "second gallery image did not decode in time (pending={} err={:?})",
                media_ui.pending.contains(&keys[1]),
                media_ui.errors.get(&keys[1])
            )
        );
        let _ = run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 4, |_| false);
        let sess = media_ui.sessions.get(&7).expect("session");
        assert_eq!(sess.index, 1);
        assert_eq!(sess.current_key.as_deref(), Some(keys[1].as_str()));
        assert!(sess.viewers.contains_key(&0), "item 1 viewer state kept");

        media_ui.stop_all();
        assert!(media_ui.sessions.is_empty());
    }

    #[test]
    #[ignore = "headless smoke test; run with --ignored (needs /tmp/xyrion-media-fixtures)"]
    fn smoke_text_csv_markdown_and_pdf_headless() {
        let (Some(csv), Some(md)) = (fixture("data.csv"), fixture("notes.md")) else {
            return;
        };
        let mctx = smoke_mctx();
        let ctx = egui::Context::default();
        let mut media_ui = MediaUi::new();

        // CSV: loads as a text preview and renders through the table viewer.
        let spec = media::build_spec(&[csv], None, &mctx).expect("csv spec");
        assert_eq!(spec.items[0].kind, MediaKind::Csv);
        let csv_key = spec.items[0].source.clone();
        let art = smoke_artifact(11, spec);
        assert!(
            run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 300, |m| {
                m.texts.contains(&csv_key)
            }),
            "CSV did not load"
        );
        let _ = run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 5, |_| false);
        assert!(matches!(
            media_ui.texts.get(&csv_key),
            Some(TextPreview::Csv { .. })
        ));

        // Markdown with an inline 4K WebP image (`notes.md`): the markdown is
        // rendered through `render_with_media` and the inline image decodes in
        // the background through the same `MediaUi`.
        let spec = media::build_spec(&[md], None, &mctx).expect("md spec");
        assert_eq!(spec.items[0].kind, MediaKind::Markdown);
        let md_key = spec.items[0].source.clone();
        let art = smoke_artifact(12, spec);
        assert!(
            run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 300, |m| {
                m.texts.contains(&md_key)
            }),
            "Markdown did not load"
        );
        let inline_key = "inline:/tmp/xyrion-media-fixtures/wallpaper-webp-as-jpg.jpg".to_string();
        assert!(
            run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 3000, |m| {
                m.images.get(&inline_key).is_some()
            }),
            "{}",
            format!(
                "inline markdown image did not decode in time (pending={} err={:?})",
                media_ui.pending.contains(&inline_key),
                media_ui.errors.get(&inline_key)
            )
        );
        let _ = run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 4, |_| false);

        // PDF (needs poppler-utils for probe + page raster): probe, render the
        // first page through the page cache and draw it.
        if let Some(pdf) = fixture("sample.pdf") {
            let has_poppler = Command::new("pdfinfo")
                .arg("-v")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok();
            if has_poppler {
                let spec = media::build_spec(&[pdf], None, &mctx).expect("pdf spec");
                assert_eq!(spec.items[0].kind, MediaKind::Pdf);
                let pdf_key = spec.items[0].source.clone();
                let art = smoke_artifact(13, spec);
                assert!(
                    run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 300, |m| {
                        m.pdf_ready.contains(&pdf_key)
                    }),
                    "PDF probe did not finish"
                );
                assert!(
                    run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 1500, |m| {
                        !m.pdf_pages.entries.is_empty()
                    }),
                    "PDF page did not render"
                );
                let _ = run_artifact_frames(&ctx, &mut media_ui, &art, &mctx, 4, |_| false);
                let has_pdf_state = media_ui
                    .sessions
                    .get(&13)
                    .and_then(|s| s.viewers.get(&0))
                    .map(|v| v.pdf.is_some())
                    .unwrap_or(false);
                assert!(has_pdf_state, "PDF viewer state was not initialised");
            }
        }

        media_ui.stop_all();
    }

    #[test]
    #[ignore = "headless smoke test; run with --ignored (needs /tmp/xyrion-media-fixtures)"]
    fn smoke_inline_image_click_opens_preview_headless() {
        let Some(wp) = fixture("wallpaper-webp-as-jpg.jpg") else {
            return;
        };
        let mctx = smoke_mctx();
        let ctx = egui::Context::default();
        let mut media_ui = MediaUi::new();
        let key = format!("inline:{wp}");

        let mut handled = false;
        for _ in 0..2500 {
            let raw = smoke_raw();
            smoke_frame(&ctx, raw, |ui| {
                handled = media_ui.inline_image(ui, &wp, "wallpaper", 600.0, &mctx);
            });
            let textured = media_ui
                .images
                .get(&key)
                .map(|e| e.textures.first().and_then(|t| t.as_ref()).is_some())
                .unwrap_or(false);
            if textured {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(handled, "inline_image must claim the source");
        assert!(
            media_ui
                .images
                .get(&key)
                .map(|e| e.textures.first().and_then(|t| t.as_ref()).is_some())
                .unwrap_or(false),
            "{}",
            format!(
                "inline image did not decode + upload in time (pending={} err={:?} cached={})",
                media_ui.pending.contains(&key),
                media_ui.errors.get(&key),
                media_ui.images.get(&key).is_some()
            )
        );
        assert!(
            media_ui.errors.get(&key).is_none(),
            "unexpected inline error: {:?}",
            media_ui.errors.get(&key)
        );

        // The image is drawn at the panel's top-left at 600x337.5 pt (the
        // 1600x900 decode scaled to 600 px wide). Move + press + release.
        let pos = Pos2::new(300.0, 160.0);
        let draw = |raw: egui::RawInput, media_ui: &mut MediaUi| {
            smoke_frame(&ctx, raw, |ui| {
                media_ui.inline_image(ui, &wp, "wallpaper", 600.0, &mctx);
            });
        };
        let mut raw = smoke_raw();
        raw.events.push(egui::Event::PointerMoved(pos));
        draw(raw, &mut media_ui);
        for pressed in [true, false] {
            let mut raw = smoke_raw();
            raw.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            draw(raw, &mut media_ui);
        }
        let reqs = media_ui.take_open_requests();
        assert_eq!(
            reqs.len(),
            1,
            "clicking the inline image must enqueue exactly one open request"
        );
        assert_eq!(reqs[0].title.as_deref(), Some("wallpaper"));
        assert_eq!(reqs[0].sources, vec![wp.clone()]);
        media_ui.stop_all();
    }

    #[test]
    #[ignore = "headless smoke test; run with --ignored (needs /tmp/xyrion-media-fixtures)"]
    fn smoke_inline_image_error_chip_headless() {
        let mctx = smoke_mctx();
        let ctx = egui::Context::default();
        let mut media_ui = MediaUi::new();
        let source = "/tmp/xyrion-media-fixtures/definitely-missing-file.png";
        let key = format!("inline:{source}");
        let mut handled = false;
        let mut saw_error = false;
        for _ in 0..300 {
            let raw = smoke_raw();
            smoke_frame(&ctx, raw, |ui| {
                handled = media_ui.inline_image(ui, source, "missing", 400.0, &mctx);
            });
            if media_ui.errors.contains_key(&key) {
                saw_error = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            handled,
            "missing inline image is handled with an error chip"
        );
        assert!(saw_error, "missing inline image should record an error");
        // Render the error chip itself a couple of times (must not panic).
        for _ in 0..3 {
            let raw = smoke_raw();
            smoke_frame(&ctx, raw, |ui| {
                media_ui.inline_image(ui, source, "missing", 400.0, &mctx);
            });
        }
        assert!(media_ui.take_open_requests().is_empty());
        media_ui.stop_all();
    }
}
