//! Image decoding: native formats (JPEG/PNG/WebP/GIF/BMP/TIFF/ICO), SVG via
//! resvg, animated GIF/WebP, ImageMagick fallback (AVIF/HEIC/etc).
//!
//! Format detection is content based (magic bytes / SVG markup), never by file
//! extension: a WebP saved as `wallpaper.jpg` is probed and decoded as WebP.
//!
//! Behaviour and limits:
//! * `probe_file` reads headers (or GIF/WebP container structure) only; it does
//!   not allocate or decode pixel buffers. SVG is parsed (not rasterized).
//! * Native formats decode in-process with the `image` crate (plus EXIF
//!   orientation for JPEG/TIFF/WebP, which `image` understands). SVG is
//!   rasterized with resvg on a transparent background, fitted to `max_dim`,
//!   using system fonts with a generic-family fallback for text.
//! * Animated GIF and animated WebP decode every frame (composited by the
//!   decoder) with per-frame delays. At most [`MAX_ANIM_FRAMES`] frames are
//!   kept and frames are scaled with Lanczos3 so the total output stays under
//!   [`MAX_TOTAL_PIXELS`] (about 256 MB of RGBA); the longest side of every
//!   frame is at most `max_dim` and the canvas itself must stay under
//!   [`MAX_FRAME_PIXELS`] (40 MP, e.g. 8K UHD fits).
//! * AVIF, HEIC and other formats the `image` crate cannot decode go through
//!   ImageMagick (`magick` / IM6 `convert`) or, if that is missing/fails,
//!   ffmpeg. Their first frame is decoded (`-auto-orient` applied); if the
//!   probe reports several frames they are still shown as one image. Missing
//!   tools produce actionable [`MediaError`]s, never a panic.
//! * Malformed, truncated, empty or oversized inputs always return
//!   [`MediaError`]. Animated files that fail part-way return the frames that
//!   did decode; static files fail as a whole.

use super::{MediaError, RgbaFrame, IMAGE_MAX_BYTES, MAX_IMAGE_DIM};
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use resvg::{tiny_skia, usvg};
use std::fmt;
use std::fs;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

// ─────────────────────────────── limits ─────────────────────────────────────

/// Hard cap on decoded animation frames (GIF/WebP). Extra frames are dropped.
const MAX_ANIM_FRAMES: usize = 240;
/// Largest raw canvas (in pixels) accepted for decoding: 40 MP. 8K UHD
/// (7680×4320 ≈ 33.2 MP) fits; anything larger is rejected *before* pixel
/// buffers are allocated instead of risking an OOM.
const MAX_FRAME_PIXELS: u64 = 40 * 1024 * 1024;
/// Budget for the pixels of all frames of one animation (~64 MP ≈ 256 MB of
/// straight RGBA). Frames are downscaled together when it would be exceeded.
const MAX_TOTAL_PIXELS: u64 = 64 * 1024 * 1024;
/// Animations are never shrunk below this longest side to satisfy the total
/// pixel budget (240 frames at 64×64 are only ~1 MP, so the budget is always
/// reachable).
const MIN_ANIM_DIM: u32 = 64;
/// Normalized delay for frames that declare none (or a sub-2cs GIF delay,
/// which browsers treat as 100 ms).
const DEFAULT_FRAME_DELAY_MS: u32 = 100;
/// Upper clamp for a single frame delay (60 s) so a bogus header cannot stall
/// the viewer's animation clock.
const MAX_FRAME_DELAY_MS: u32 = 60_000;
/// How many leading bytes are read for format sniffing.
const HEAD_BYTES: usize = 64 * 1024;

// ─────────────────────────────── public types ───────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct ImageProbe {
    pub format: String,
    pub mime: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub animated: bool,
    pub frames: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ImageData {
    pub format: String,
    pub frames: Vec<RgbaFrame>,
}

impl ImageData {
    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }
    pub fn width(&self) -> u32 {
        self.frames.first().map(|f| f.width).unwrap_or(0)
    }
    pub fn height(&self) -> u32 {
        self.frames.first().map(|f| f.height).unwrap_or(0)
    }
}

// ─────────────────────────────── format sniffing ────────────────────────────

/// How a detected format is decoded: natively by the `image` crate, by resvg
/// (SVG), or through the ImageMagick/ffmpeg fallback.
#[derive(Clone, Copy, Debug)]
struct FormatInfo {
    /// Human-readable format name used in `ImageProbe::format` / `ImageData::format`.
    format: &'static str,
    /// MIME type reported to the UI.
    mime: &'static str,
    /// Native `image` crate codec, when decoded in-process.
    native: Option<ImageFormat>,
    /// SVG: handled by resvg instead of the `image` crate.
    svg: bool,
}

const F_PNG: FormatInfo = FormatInfo {
    format: "PNG",
    mime: "image/png",
    native: Some(ImageFormat::Png),
    svg: false,
};
const F_JPEG: FormatInfo = FormatInfo {
    format: "JPEG",
    mime: "image/jpeg",
    native: Some(ImageFormat::Jpeg),
    svg: false,
};
const F_GIF: FormatInfo = FormatInfo {
    format: "GIF",
    mime: "image/gif",
    native: Some(ImageFormat::Gif),
    svg: false,
};
const F_WEBP: FormatInfo = FormatInfo {
    format: "WebP",
    mime: "image/webp",
    native: Some(ImageFormat::WebP),
    svg: false,
};
const F_BMP: FormatInfo = FormatInfo {
    format: "BMP",
    mime: "image/bmp",
    native: Some(ImageFormat::Bmp),
    svg: false,
};
const F_TIFF: FormatInfo = FormatInfo {
    format: "TIFF",
    mime: "image/tiff",
    native: Some(ImageFormat::Tiff),
    svg: false,
};
const F_ICO: FormatInfo = FormatInfo {
    format: "ICO",
    mime: "image/x-icon",
    native: Some(ImageFormat::Ico),
    svg: false,
};
const F_SVG: FormatInfo = FormatInfo {
    format: "SVG",
    mime: "image/svg+xml",
    native: None,
    svg: true,
};
const F_AVIF: FormatInfo = FormatInfo {
    format: "AVIF",
    mime: "image/avif",
    native: None,
    svg: false,
};
const F_HEIC: FormatInfo = FormatInfo {
    format: "HEIC",
    mime: "image/heic",
    native: None,
    svg: false,
};

/// Detect the real format from content. Returns `None` when the content is
/// not a format we recognise (the fallback probe may still identify it).
fn sniff_content(bytes: &[u8]) -> Option<FormatInfo> {
    let b = bytes;
    if b.len() >= 8 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(F_PNG);
    }
    if b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return Some(F_JPEG);
    }
    if b.len() >= 6 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
        return Some(F_GIF);
    }
    if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some(F_WEBP);
    }
    if b.len() >= 2 && &b[..2] == b"BM" {
        return Some(F_BMP);
    }
    if b.len() >= 4 && (&b[..4] == b"II*\0" || &b[..4] == b"MM\0*") {
        return Some(F_TIFF);
    }
    if b.len() >= 4 && &b[..4] == b"\x00\x00\x01\x00" {
        return Some(F_ICO);
    }
    if let Some(info) = sniff_ftyp(b) {
        return Some(info);
    }
    if looks_like_svg(b) {
        return Some(F_SVG);
    }
    None
}

/// ISO-BMFF (`ftyp`) sniffing for AVIF/HEIC. Scans the major brand and the
/// compatible brands, so `mif1` files carrying an `avif` compatible brand are
/// reported as AVIF rather than HEIC.
fn sniff_ftyp(bytes: &[u8]) -> Option<FormatInfo> {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = box_size.clamp(16, bytes.len());
    let mut avif = false;
    let mut heic = false;
    let mut note = |brand: &[u8]| match brand {
        b"avif" | b"avis" => avif = true,
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs" => {
            heic = true
        }
        _ => {}
    };
    note(&bytes[8..12]);
    let mut off = 16usize;
    while off + 4 <= end {
        note(&bytes[off..off + 4]);
        off += 4;
    }
    if avif {
        return Some(F_AVIF);
    }
    if heic || matches!(&bytes[8..12], b"mif1" | b"msf1") {
        return Some(F_HEIC);
    }
    None
}

/// True when the bytes look like SVG markup (UTF-8 text, no NUL bytes).
fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8 * 1024)];
    if head.contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<svg") {
        return true;
    }
    let xml_like = lower.starts_with("<?xml")
        || lower.starts_with("<!--")
        || lower.starts_with("<!doctype svg");
    xml_like && lower.contains("<svg")
}

// ─────────────────────────────── small helpers ──────────────────────────────

fn short_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// First non-empty line of a tool's stderr, trimmed and bounded.
fn first_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(truncate_chars(line, 200))
}

/// Condense an error to a short single line suitable for the viewer's info bar.
fn short_err(err: impl fmt::Display) -> String {
    let raw = err.to_string();
    let one = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let text = if one.is_empty() { raw.trim() } else { one };
    truncate_chars(text, 240)
}

fn decode_error(path: &Path, format: &str, err: impl fmt::Display) -> MediaError {
    MediaError::new(format!(
        "Failed to decode {format} image '{}': {}",
        short_name(path),
        short_err(err)
    ))
}

/// Validate that `path` is a non-empty regular file within `IMAGE_MAX_BYTES`.
fn check_file(path: &Path) -> Result<fs::Metadata, MediaError> {
    let meta = fs::metadata(path)
        .map_err(|e| MediaError::new(format!("Cannot read image '{}': {e}", path.display())))?;
    if !meta.is_file() {
        return Err(MediaError::new(format!(
            "Not a regular file: '{}'",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(MediaError::new(format!(
            "Image file is empty: '{}'",
            short_name(path)
        )));
    }
    if meta.len() > IMAGE_MAX_BYTES {
        return Err(MediaError::new(format!(
            "Image is too large ({} MB; limit {} MB): '{}'",
            meta.len() / 1_048_576,
            IMAGE_MAX_BYTES / 1_048_576,
            short_name(path)
        )));
    }
    Ok(meta)
}

fn read_head(path: &Path, limit: usize) -> Result<Vec<u8>, MediaError> {
    let file = fs::File::open(path)
        .map_err(|e| MediaError::new(format!("Cannot open image '{}': {e}", short_name(path))))?;
    let mut buf = Vec::with_capacity(limit.min(HEAD_BYTES));
    BufReader::new(file)
        .take(limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| MediaError::new(format!("Cannot read image '{}': {e}", short_name(path))))?;
    Ok(buf)
}

fn read_all_limited(path: &Path) -> Result<Vec<u8>, MediaError> {
    check_file(path)?;
    let bytes = fs::read(path)
        .map_err(|e| MediaError::new(format!("Cannot read image '{}': {e}", short_name(path))))?;
    // Re-check after reading: the file may have grown since `check_file`.
    if bytes.is_empty() {
        return Err(MediaError::new(format!(
            "Image file is empty: '{}'",
            short_name(path)
        )));
    }
    if bytes.len() as u64 > IMAGE_MAX_BYTES {
        return Err(MediaError::new(format!(
            "Image is too large ({} MB; limit {} MB): '{}'",
            bytes.len() / 1_048_576,
            IMAGE_MAX_BYTES / 1_048_576,
            short_name(path)
        )));
    }
    Ok(bytes)
}

/// Clamp the caller's `max_dim`: `0` means [`MAX_IMAGE_DIM`], and the result
/// never exceeds the app-wide 4096 px policy.
fn normalize_max_dim(max_dim: u32) -> u32 {
    if max_dim == 0 {
        MAX_IMAGE_DIM
    } else {
        max_dim.min(MAX_IMAGE_DIM).max(1)
    }
}

/// Fit `(w, h)` into a square of `max_dim` keeping the aspect ratio. Never
/// upscales: images already within the limit are returned unchanged.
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

/// Target frame dimensions for an animation: first fit the longest side into
/// `max_dim`, then shrink all frames uniformly (0.8× per step) until
/// `frames * w * h` fits [`MAX_TOTAL_PIXELS`] or the longest side reaches
/// [`MIN_ANIM_DIM`]. With at most [`MAX_ANIM_FRAMES`] frames the budget is
/// always reachable at the minimum size, so total memory stays bounded.
fn animation_target_dims(width: u32, height: u32, frames: usize, max_dim: u32) -> (u32, u32) {
    let (mut w, mut h) = fit_dims(width, height, max_dim);
    if frames <= 1 || w == 0 || h == 0 {
        return (w, h);
    }
    let frames = frames.min(MAX_ANIM_FRAMES) as u64;
    while (w as u64).saturating_mul(h as u64).saturating_mul(frames) > MAX_TOTAL_PIXELS {
        let longest = w.max(h);
        if longest <= MIN_ANIM_DIM {
            break;
        }
        let nw = ((w as f64 * 0.8).round() as u32).max(1);
        let nh = ((h as f64 * 0.8).round() as u32).max(1);
        if nw.max(nh) >= longest {
            break;
        }
        w = nw;
        h = nh;
    }
    (w, h)
}

fn orientation_swaps(o: Orientation) -> bool {
    matches!(
        o,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

fn oriented_dims(w: u32, h: u32, o: Orientation) -> (u32, u32) {
    if orientation_swaps(o) {
        (h, w)
    } else {
        (w, h)
    }
}

/// Normalize a raw frame delay. GIF delays of 0 or 1 centisecond are treated as
/// 100 ms like browsers do; WebP delays of 0 ms also become 100 ms.
fn normalize_delay_ms(raw_ms: u32, is_gif: bool) -> u32 {
    if raw_ms == 0 || (is_gif && raw_ms < 20) {
        return DEFAULT_FRAME_DELAY_MS;
    }
    raw_ms.min(MAX_FRAME_DELAY_MS)
}

fn frame_delay_ms(delay: image::Delay, is_gif: bool) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    let raw_ms = if denom == 0 {
        0
    } else {
        ((numer as u64 + denom as u64 / 2) / denom as u64).min(u32::MAX as u64) as u32
    };
    normalize_delay_ms(raw_ms, is_gif)
}

fn check_frame_size(path: &Path, format: &str, w: u32, h: u32) -> Result<(), MediaError> {
    if w == 0 || h == 0 {
        return Err(decode_error(path, format, "image has zero dimensions"));
    }
    let pixels = w as u64 * h as u64;
    if pixels > MAX_FRAME_PIXELS {
        return Err(MediaError::new(format!(
            "Image '{}' is too large to decode safely ({}x{} = {:.1} MP; limit {} MP). Open it in an external app instead.",
            short_name(path),
            w,
            h,
            pixels as f64 / 1_048_576.0,
            MAX_FRAME_PIXELS / 1_048_576
        )));
    }
    Ok(())
}

/// Scale a decoded still image to `max_dim` and convert to one straight-RGBA
/// frame. `format` is the real content format reported to the caller.
fn still_frame(format: &str, mut img: DynamicImage, max_dim: u32) -> ImageData {
    let (w, h) = (img.width(), img.height());
    let (tw, th) = fit_dims(w, h, max_dim);
    if (tw, th) != (w, h) {
        img = img.resize_exact(tw, th, image::imageops::FilterType::Lanczos3);
    }
    let rgba = img.to_rgba8();
    let (fw, fh) = rgba.dimensions();
    ImageData {
        format: format.to_string(),
        frames: vec![RgbaFrame {
            width: fw,
            height: fh,
            rgba: rgba.into_raw(),
            delay_ms: 0,
        }],
    }
}

/// Resize an already-decoded RGBA frame to `tw × th` (Lanczos3 when needed).
fn fit_rgba_frame(buffer: image::RgbaImage, tw: u32, th: u32) -> image::RgbaImage {
    if buffer.width() == tw && buffer.height() == th {
        buffer
    } else {
        image::imageops::resize(&buffer, tw, th, image::imageops::FilterType::Lanczos3)
    }
}

// ─────────────────────────────── native probes ──────────────────────────────

fn probe_static(path: &Path, info: &FormatInfo) -> Result<ImageProbe, MediaError> {
    let fmt = info
        .native
        .ok_or_else(|| MediaError::new("internal error: not a native image format"))?;
    let file = fs::File::open(path)
        .map_err(|e| MediaError::new(format!("Cannot open image '{}': {e}", short_name(path))))?;
    let mut decoder = ImageReader::with_format(BufReader::new(file), fmt)
        .into_decoder()
        .map_err(|e| decode_error(path, info.format, e))?;
    let (w, h) = decoder.dimensions();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (w, h) = oriented_dims(w, h, orientation);
    if w == 0 || h == 0 {
        return Err(decode_error(path, info.format, "image has zero dimensions"));
    }
    Ok(ImageProbe {
        format: info.format.to_string(),
        mime: info.mime.to_string(),
        width: Some(w),
        height: Some(h),
        animated: false,
        frames: Some(1),
    })
}

// ─────────────────────────────── native decode ──────────────────────────────

/// Every complete JPEG stream contains an EOI marker (`FF D9`), even when it
/// carries an embedded EXIF thumbnail. The `image` crate's zune-jpeg backend
/// intentionally decodes truncated JPEGs "best effort"; we treat a missing EOI
/// as truncation and return a [`MediaError`] instead of a half-decoded picture.
fn jpeg_has_eoi(bytes: &[u8]) -> bool {
    // Scan from the end: complete files find the marker immediately.
    bytes
        .windows(2)
        .rposition(|w| w[0] == 0xFF && w[1] == 0xD9)
        .is_some()
}

fn decode_static(
    path: &Path,
    info: &FormatInfo,
    bytes: &[u8],
    max_dim: u32,
) -> Result<ImageData, MediaError> {
    let fmt = info
        .native
        .ok_or_else(|| MediaError::new("internal error: not a native image format"))?;
    if fmt == ImageFormat::Jpeg && !jpeg_has_eoi(bytes) {
        return Err(decode_error(
            path,
            info.format,
            "file is truncated (missing JPEG EOI marker)",
        ));
    }
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), fmt)
        .into_decoder()
        .map_err(|e| decode_error(path, info.format, e))?;
    let (w, h) = decoder.dimensions();
    check_frame_size(path, info.format, w, h)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| decode_error(path, info.format, e))?;
    img.apply_orientation(orientation);
    Ok(still_frame(info.format, img, max_dim))
}

// ─────────────────────────────── GIF ────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct GifInfo {
    width: u32,
    height: u32,
    frames: u32,
}

/// Advance past a GIF data-sub-block chain starting at `pos`; returns the
/// offset just after the zero-length terminator.
fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *bytes.get(pos)? as usize;
        pos = pos.checked_add(1)?;
        if len == 0 {
            return Some(pos);
        }
        pos = pos.checked_add(len)?;
        if pos > bytes.len() {
            return None;
        }
    }
}

/// Lightweight GIF structure walk: canvas size and image-descriptor count
/// (frames) without decompressing any LZW pixel data. Returns `None` for
/// truncated or malformed structures so callers can fall back to the decoder
/// for a proper error (or partial decode).
fn parse_gif(bytes: &[u8]) -> Option<GifInfo> {
    if bytes.len() < 13 {
        return None;
    }
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    let packed = bytes[10];
    let mut pos = 13usize;
    if packed & 0x80 != 0 {
        let gct = 3usize.checked_mul(1usize.checked_shl(u32::from(packed & 0x07) + 1)?)?;
        pos = pos.checked_add(gct)?;
    }
    if pos > bytes.len() {
        return None;
    }
    let mut frames = 0u32;
    loop {
        let block = *bytes.get(pos)?;
        match block {
            0x3B => break, // trailer
            0x21 => {
                // Extension introducer + label, then data sub-blocks. This
                // generic skip works for GCE (size 4 + terminator), application
                // (size 11 + sub-blocks), comment and plain-text extensions.
                pos = pos.checked_add(2)?;
                if pos > bytes.len() {
                    return None;
                }
                pos = skip_gif_sub_blocks(bytes, pos)?;
            }
            0x2C => {
                // Image descriptor: 9 bytes after the introducer, then an
                // optional local colour table, LZW minimum code size, sub-blocks.
                if pos + 10 > bytes.len() {
                    return None;
                }
                let lpacked = bytes[pos + 9];
                pos += 10;
                if lpacked & 0x80 != 0 {
                    let lct =
                        3usize.checked_mul(1usize.checked_shl(u32::from(lpacked & 0x07) + 1)?)?;
                    pos = pos.checked_add(lct)?;
                }
                if pos >= bytes.len() {
                    return None;
                }
                pos += 1; // LZW minimum code size
                pos = skip_gif_sub_blocks(bytes, pos)?;
                frames = frames.saturating_add(1);
                if frames == u32::MAX {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if frames == 0 || width == 0 || height == 0 {
        return None;
    }
    Some(GifInfo {
        width,
        height,
        frames,
    })
}

fn probe_gif(path: &Path) -> Result<ImageProbe, MediaError> {
    let bytes = read_all_limited(path)?;
    if let Some(info) = parse_gif(&bytes) {
        return Ok(ImageProbe {
            format: F_GIF.format.to_string(),
            mime: F_GIF.mime.to_string(),
            width: Some(info.width),
            height: Some(info.height),
            animated: info.frames > 1,
            frames: Some(info.frames),
        });
    }
    // The structure walk failed (truncated/corrupt); the decoder may still
    // know the canvas dimensions from the header.
    let dec = image::codecs::gif::GifDecoder::new(Cursor::new(&bytes))
        .map_err(|e| decode_error(path, F_GIF.format, e))?;
    let (w, h) = dec.dimensions();
    if w == 0 || h == 0 {
        return Err(decode_error(path, F_GIF.format, "invalid GIF canvas size"));
    }
    Ok(ImageProbe {
        format: F_GIF.format.to_string(),
        mime: F_GIF.mime.to_string(),
        width: Some(w),
        height: Some(h),
        animated: false,
        frames: None,
    })
}

fn decode_gif(path: &Path, bytes: &[u8], max_dim: u32) -> Result<ImageData, MediaError> {
    let parsed = parse_gif(bytes);
    let (cw, ch) = match parsed {
        Some(info) => (info.width, info.height),
        None => {
            // Truncated/corrupt container: try the headers so a file that is
            // only broken after the first frame can still yield partial frames.
            let dec = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| decode_error(path, F_GIF.format, e))?;
            dec.dimensions()
        }
    };
    check_frame_size(path, F_GIF.format, cw, ch)?;
    let total_frames = parsed.map(|p| p.frames).unwrap_or(0);
    let frame_cap = if total_frames > 0 {
        (total_frames as usize).min(MAX_ANIM_FRAMES)
    } else {
        MAX_ANIM_FRAMES
    };
    let (tw, th) = animation_target_dims(cw, ch, frame_cap, max_dim);
    let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
        .map_err(|e| decode_error(path, F_GIF.format, e))?;
    let mut frames: Vec<RgbaFrame> = Vec::new();
    let mut total_pixels: u64 = 0;
    for item in decoder.into_frames().take(frame_cap) {
        match item {
            Ok(frame) => {
                let delay_ms = frame_delay_ms(frame.delay(), true);
                let buffer = frame.into_buffer();
                let frame_pixels = tw as u64 * th as u64;
                if !frames.is_empty()
                    && total_pixels.saturating_add(frame_pixels) > MAX_TOTAL_PIXELS
                {
                    break;
                }
                let scaled = fit_rgba_frame(buffer, tw, th);
                total_pixels = total_pixels.saturating_add(frame_pixels);
                frames.push(RgbaFrame {
                    width: tw,
                    height: th,
                    rgba: scaled.into_raw(),
                    delay_ms,
                });
            }
            Err(e) => {
                // A truncated animation may fail mid-way: keep the frames that
                // decoded, but fail cleanly when nothing was decoded.
                if frames.is_empty() {
                    return Err(decode_error(path, F_GIF.format, e));
                }
                break;
            }
        }
    }
    if frames.is_empty() {
        return Err(decode_error(
            path,
            F_GIF.format,
            "no frames could be decoded",
        ));
    }
    if frames.len() == 1 {
        frames[0].delay_ms = 0;
    }
    Ok(ImageData {
        format: F_GIF.format.to_string(),
        frames,
    })
}

// ─────────────────────────────── WebP ───────────────────────────────────────

/// Count `ANMF` chunks in a WebP container by walking top-level RIFF chunks
/// (seeking over payloads; no pixel data is read).
fn count_webp_frames_file(path: &Path) -> Option<u32> {
    let mut f = fs::File::open(path).ok()?;
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WEBP" {
        return None;
    }
    let mut frames = 0u32;
    loop {
        let mut chunk = [0u8; 8];
        if f.read_exact(&mut chunk).is_err() {
            break;
        }
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if &chunk[0..4] == b"ANMF" {
            frames = frames.saturating_add(1);
        }
        let skip = u64::from(size) + u64::from(size & 1);
        if f.seek(SeekFrom::Current(skip as i64)).is_err() {
            break;
        }
    }
    Some(frames)
}

fn probe_webp(path: &Path, info: &FormatInfo) -> Result<ImageProbe, MediaError> {
    let file = fs::File::open(path)
        .map_err(|e| MediaError::new(format!("Cannot open image '{}': {e}", short_name(path))))?;
    let mut decoder = image::codecs::webp::WebPDecoder::new(BufReader::new(file))
        .map_err(|e| decode_error(path, info.format, e))?;
    let (w, h) = decoder.dimensions();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (w, h) = oriented_dims(w, h, orientation);
    if w == 0 || h == 0 {
        return Err(decode_error(path, info.format, "image has zero dimensions"));
    }
    let animated = decoder.has_animation();
    let frames = if animated {
        let n = count_webp_frames_file(path).unwrap_or(0);
        if n == 0 {
            return Err(decode_error(
                path,
                info.format,
                "animated WebP contains no animation frames",
            ));
        }
        Some(n)
    } else {
        Some(1)
    };
    Ok(ImageProbe {
        format: info.format.to_string(),
        mime: info.mime.to_string(),
        width: Some(w),
        height: Some(h),
        animated,
        frames,
    })
}

fn decode_webp(
    path: &Path,
    info: &FormatInfo,
    bytes: &[u8],
    max_dim: u32,
) -> Result<ImageData, MediaError> {
    let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
        .map_err(|e| decode_error(path, info.format, e))?;
    let (cw, ch) = decoder.dimensions();
    check_frame_size(path, info.format, cw, ch)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    if !decoder.has_animation() {
        let mut img =
            DynamicImage::from_decoder(decoder).map_err(|e| decode_error(path, info.format, e))?;
        img.apply_orientation(orientation);
        return Ok(still_frame(info.format, img, max_dim));
    }
    let total = count_webp_frames_file(path).unwrap_or(0);
    if total == 0 {
        return Err(decode_error(
            path,
            info.format,
            "animated WebP contains no animation frames",
        ));
    }
    let frame_cap = (total as usize).min(MAX_ANIM_FRAMES);
    let (mut tw, mut th) = animation_target_dims(cw, ch, frame_cap, max_dim);
    if orientation_swaps(orientation) {
        std::mem::swap(&mut tw, &mut th);
    }
    let mut frames: Vec<RgbaFrame> = Vec::new();
    let mut total_pixels: u64 = 0;
    for item in decoder.into_frames().take(frame_cap) {
        match item {
            Ok(frame) => {
                let delay_ms = frame_delay_ms(frame.delay(), false);
                // `image` composites animated WebP frames onto the full canvas,
                // so every frame is a complete RGBA image.
                let mut buffer = frame.into_buffer();
                if orientation != Orientation::NoTransforms {
                    let mut dynimg = DynamicImage::ImageRgba8(buffer);
                    dynimg.apply_orientation(orientation);
                    buffer = dynimg.into_rgba8();
                }
                let frame_pixels = tw as u64 * th as u64;
                if !frames.is_empty()
                    && total_pixels.saturating_add(frame_pixels) > MAX_TOTAL_PIXELS
                {
                    break;
                }
                let scaled = fit_rgba_frame(buffer, tw, th);
                total_pixels = total_pixels.saturating_add(frame_pixels);
                frames.push(RgbaFrame {
                    width: tw,
                    height: th,
                    rgba: scaled.into_raw(),
                    delay_ms,
                });
            }
            Err(e) => {
                if frames.is_empty() {
                    return Err(decode_error(path, info.format, e));
                }
                break;
            }
        }
    }
    if frames.is_empty() {
        return Err(decode_error(
            path,
            info.format,
            "no frames could be decoded",
        ));
    }
    if frames.len() == 1 {
        frames[0].delay_ms = 0;
    }
    Ok(ImageData {
        format: info.format.to_string(),
        frames,
    })
}

// ─────────────────────────────── SVG ────────────────────────────────────────

/// System font resolver for SVG text. Loads system fonts lazily (only when an
/// SVG actually contains text); if none are visible to fontconfig, scans the
/// usual font directories explicitly. Generic CSS families (`sans-serif`,
/// `serif`, `monospace`, `cursive`, `fantasy`) are pinned to fonts that are
/// actually installed, so text without an available named family still renders
/// through a fallback instead of disappearing.
fn svg_font_resolver() -> &'static usvg::FontdbResolver {
    static FONTS: OnceLock<usvg::FontdbResolver> = OnceLock::new();
    FONTS.get_or_init(|| {
        usvg::FontdbResolver::new(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            if db.is_empty() {
                for dir in ["/usr/share/fonts", "/usr/local/share/fonts"] {
                    db.load_fonts_dir(dir);
                }
                if let Some(home) = std::env::var_os("HOME") {
                    let home = PathBuf::from(home);
                    db.load_fonts_dir(home.join(".fonts"));
                    db.load_fonts_dir(home.join(".local/share/fonts"));
                }
            }
            let available: Vec<String> = db
                .faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
                .collect();
            let pick = |prefs: &[&str]| -> Option<String> {
                for pref in prefs {
                    if let Some(found) = available
                        .iter()
                        .find(|name| name.eq_ignore_ascii_case(pref))
                    {
                        return Some(found.clone());
                    }
                }
                available.first().cloned()
            };
            if let Some(f) = pick(&[
                "DejaVu Sans",
                "Liberation Sans",
                "Noto Sans",
                "Cantarell",
                "Ubuntu",
                "FreeSans",
                "Arial",
                "Helvetica",
                "Segoe UI",
            ]) {
                db.set_sans_serif_family(f.clone());
                db.set_cursive_family(f.clone());
                db.set_fantasy_family(f);
            }
            if let Some(f) = pick(&[
                "DejaVu Serif",
                "Liberation Serif",
                "Noto Serif",
                "FreeSerif",
                "Times New Roman",
                "Georgia",
            ]) {
                db.set_serif_family(f);
            }
            if let Some(f) = pick(&[
                "DejaVu Sans Mono",
                "Liberation Mono",
                "Noto Sans Mono",
                "FreeMono",
                "Courier New",
            ]) {
                db.set_monospace_family(f);
            }
            db
        })
    })
}

fn svg_tree(bytes: &[u8], path: &Path) -> Result<usvg::Tree, String> {
    let options = usvg::Options {
        resources_dir: path.parent().map(|p| p.to_path_buf()),
        font_family: "sans-serif".to_string(),
        ..Default::default()
    };
    let resolvers = usvg::Resolvers {
        font: svg_font_resolver(),
        ..Default::default()
    };
    usvg::Tree::from_data(bytes, &options, &resolvers).map_err(|e| format!("invalid SVG: {e}"))
}

fn svg_intrinsic_size(bytes: &[u8], path: &Path) -> Result<(u32, u32), String> {
    let tree = svg_tree(bytes, path)?;
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return Err("SVG has no valid intrinsic size".to_string());
    }
    let iw = w.round().clamp(1.0, u32::MAX as f32) as u32;
    let ih = h.round().clamp(1.0, u32::MAX as f32) as u32;
    Ok((iw, ih))
}

fn probe_svg(path: &Path) -> Result<ImageProbe, MediaError> {
    let bytes = read_all_limited(path)?;
    let (w, h) = svg_intrinsic_size(&bytes, path).map_err(|e| decode_error(path, "SVG", e))?;
    Ok(ImageProbe {
        format: F_SVG.format.to_string(),
        mime: F_SVG.mime.to_string(),
        width: Some(w),
        height: Some(h),
        animated: false,
        frames: Some(1),
    })
}

fn render_svg(bytes: &[u8], path: &Path, max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let tree = svg_tree(bytes, path)?;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if !sw.is_finite() || !sh.is_finite() || sw <= 0.0 || sh <= 0.0 {
        return Err("SVG has no valid intrinsic size".to_string());
    }
    let iw = sw.round().clamp(1.0, u32::MAX as f32) as u32;
    let ih = sh.round().clamp(1.0, u32::MAX as f32) as u32;
    let (tw, th) = fit_dims(iw, ih, max_dim);
    let pixels = tw as u64 * th as u64;
    if pixels > MAX_FRAME_PIXELS {
        return Err(format!(
            "SVG raster size is too large ({tw}x{th}; limit {} MP)",
            MAX_FRAME_PIXELS / 1_048_576
        ));
    }
    // A fresh Pixmap is zero-initialised, i.e. fully transparent: the SVG is
    // composited over transparency, not over white.
    let mut pixmap = tiny_skia::Pixmap::new(tw, th)
        .ok_or_else(|| format!("could not allocate a {tw}x{th} raster"))?;
    let transform = tiny_skia::Transform::from_scale(tw as f32 / sw, th as f32 / sh);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia rasterizes premultiplied; RgbaFrame expects straight RGBA.
    let rgba = pixmap.take_demultiplied();
    let expected = (tw as usize)
        .checked_mul(th as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| "SVG raster size overflowed".to_string())?;
    if rgba.len() != expected {
        return Err("SVG rasterizer returned an unexpected buffer size".to_string());
    }
    Ok((tw, th, rgba))
}

fn decode_svg(path: &Path, max_dim: u32) -> Result<ImageData, MediaError> {
    let bytes = read_all_limited(path)?;
    let (w, h, rgba) =
        render_svg(&bytes, path, max_dim).map_err(|e| decode_error(path, "SVG", e))?;
    Ok(ImageData {
        format: F_SVG.format.to_string(),
        frames: vec![RgbaFrame {
            width: w,
            height: h,
            rgba,
            delay_ms: 0,
        }],
    })
}

// ─────────────────────────────── external tools ─────────────────────────────

#[derive(Clone, Debug)]
enum Magick {
    /// ImageMagick 7: `magick identify ...` / `magick input[0] ... png:-`.
    Im7(PathBuf),
    /// ImageMagick 6: separate `convert` and (optional) `identify` binaries.
    Im6 {
        convert: PathBuf,
        identify: Option<PathBuf>,
    },
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn magick_tool() -> Option<Magick> {
    if let Some(magick) = find_in_path(&["magick"]) {
        return Some(Magick::Im7(magick));
    }
    let convert = find_in_path(&["convert"])?;
    let identify = find_in_path(&["identify"]);
    Some(Magick::Im6 { convert, identify })
}

fn ffmpeg_tool() -> Option<PathBuf> {
    find_in_path(&["ffmpeg"])
}

fn ffprobe_tool() -> Option<PathBuf> {
    find_in_path(&["ffprobe"])
}

fn canonical_input(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Map a format name reported by ImageMagick/ffprobe to `(format, mime)`.
fn fallback_names(raw: &str) -> (String, String) {
    let upper = raw.trim().trim_matches('*').to_ascii_uppercase();
    let (fmt_name, mime) = match upper.as_str() {
        "AVIF" => ("AVIF", "image/avif"),
        "HEIC" | "HEIF" => ("HEIC", "image/heic"),
        "WEBP" => ("WebP", "image/webp"),
        "JPG" | "JPEG" | "MJPG" => ("JPEG", "image/jpeg"),
        "PNG" => ("PNG", "image/png"),
        "GIF" => ("GIF", "image/gif"),
        "BMP" | "BMP2" | "BMP3" => ("BMP", "image/bmp"),
        "TIF" | "TIFF" => ("TIFF", "image/tiff"),
        "ICO" | "ICON" => ("ICO", "image/x-icon"),
        "SVG" => ("SVG", "image/svg+xml"),
        "PSD" | "PSB" => ("PSD", "image/vnd.adobe.photoshop"),
        "JP2" | "J2K" | "JPEG2000" => ("JP2", "image/jp2"),
        "EXR" => ("EXR", "image/x-exr"),
        "HDR" => ("HDR", "image/vnd.radiance"),
        "QOI" => ("QOI", "image/qoi"),
        "TGA" => ("TGA", "image/x-tga"),
        "DDS" => ("DDS", "image/vnd.ms-dds"),
        "PPM" | "PGM" | "PBM" | "PNM" => ("PNM", "image/x-portable-anymap"),
        "PDF" => ("PDF", "application/pdf"),
        other => {
            return (
                other.to_string(),
                format!("image/{}", other.to_ascii_lowercase()),
            );
        }
    };
    (fmt_name.to_string(), mime.to_string())
}

/// Formats whose `%n` scene count from ImageMagick can mean animation frames.
/// For other formats (e.g. PSD layers, multi-page TIFF) `%n` is reported as a
/// single image because only the first frame is decoded.
fn fallback_animation_capable(format: &str) -> bool {
    matches!(format, "GIF" | "WebP" | "AVIF" | "HEIC" | "PNG" | "MNG")
}

fn magick_probe(tool: &Magick, abs: &Path) -> Result<ImageProbe, String> {
    let mut cmd = match tool {
        Magick::Im7(m) => {
            let mut c = Command::new(m);
            c.arg("identify");
            c
        }
        Magick::Im6 {
            identify: Some(identify),
            ..
        } => Command::new(identify),
        Magick::Im6 { identify: None, .. } => {
            return Err("`identify` is not installed".to_string());
        }
    };
    let out = cmd
        .arg("-ping")
        .arg("-format")
        .arg("%m|%w|%h|%n\n")
        .arg("--")
        .arg(abs)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run identify: {e}"))?;
    if !out.status.success() {
        return Err(first_line(&out.stderr).unwrap_or_else(|| "identify failed".to_string()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "identify produced no output".to_string())?;
    let parts: Vec<&str> = line.split('|').map(str::trim).collect();
    if parts.len() < 3 {
        return Err(format!(
            "unexpected identify output: {}",
            truncate_chars(line, 120)
        ));
    }
    let width: u32 = parts[1]
        .parse()
        .map_err(|_| format!("unexpected width in identify output: {line}"))?;
    let height: u32 = parts[2]
        .parse()
        .map_err(|_| format!("unexpected height in identify output: {line}"))?;
    if width == 0 || height == 0 {
        return Err(format!("identify reported empty dimensions for '{line}'"));
    }
    let scenes: u32 = parts
        .get(3)
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1);
    let (format, mime) = fallback_names(parts[0]);
    let animated = fallback_animation_capable(&format) && scenes > 1;
    Ok(ImageProbe {
        format,
        mime,
        width: Some(width),
        height: Some(height),
        animated,
        frames: Some(if animated { scenes } else { 1 }),
    })
}

fn ffprobe_probe(ffprobe: &Path, abs: &Path) -> Result<ImageProbe, String> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_frames:format=format_name",
            "-of",
            "json",
            "--",
        ])
        .arg(abs)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(first_line(&out.stderr).unwrap_or_else(|| "ffprobe failed".to_string()));
    }
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid ffprobe output: {e}"))?;
    let stream = json
        .get("streams")
        .and_then(|s| s.get(0))
        .ok_or_else(|| "ffprobe found no image stream".to_string())?;
    let codec = stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return Err("ffprobe reported no dimensions".to_string());
    }
    let scenes = stream
        .get("nb_frames")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1);
    let (format, mime): (String, String) = match codec.as_str() {
        "av1" => ("AVIF".into(), "image/avif".into()),
        "hevc" | "h265" => ("HEIC".into(), "image/heic".into()),
        "png" | "apng" => ("PNG".into(), "image/png".into()),
        "mjpeg" | "jpeg" | "jpegls" => ("JPEG".into(), "image/jpeg".into()),
        "webp" => ("WebP".into(), "image/webp".into()),
        "gif" => ("GIF".into(), "image/gif".into()),
        "bmp" => ("BMP".into(), "image/bmp".into()),
        "tiff" => ("TIFF".into(), "image/tiff".into()),
        "svg" | "librsvg" => ("SVG".into(), "image/svg+xml".into()),
        "psd" => ("PSD".into(), "image/vnd.adobe.photoshop".into()),
        "jpeg2000" | "jp2" => ("JP2".into(), "image/jp2".into()),
        "exr" => ("EXR".into(), "image/x-exr".into()),
        other => {
            let upper = other.to_ascii_uppercase();
            let mime = if other.is_empty() {
                "application/octet-stream".to_string()
            } else {
                format!("image/{}", other.to_ascii_lowercase())
            };
            (upper, mime)
        }
    };
    let animated = fallback_animation_capable(&format) && scenes > 1;
    Ok(ImageProbe {
        format,
        mime,
        width: Some(width),
        height: Some(height),
        animated,
        frames: Some(if animated { scenes } else { 1 }),
    })
}

fn probe_fallback(path: &Path, detected: Option<&FormatInfo>) -> Result<ImageProbe, MediaError> {
    let abs = canonical_input(path);
    let mut failures: Vec<String> = Vec::new();
    if let Some(tool) = magick_tool() {
        match magick_probe(&tool, &abs) {
            Ok(p) => return Ok(p),
            Err(e) => failures.push(format!("ImageMagick: {e}")),
        }
    }
    if let Some(ffprobe) = ffprobe_tool() {
        match ffprobe_probe(&ffprobe, &abs) {
            Ok(p) => return Ok(p),
            Err(e) => failures.push(format!("ffprobe: {e}")),
        }
    }
    let name = short_name(path);
    if failures.is_empty() {
        return match detected {
            Some(info) => Err(MediaError::new(format!(
                "{} images require ImageMagick (`magick`) or ffmpeg/ffprobe to preview; install one or open '{}' in an external app.",
                info.format, name
            ))),
            None => Err(MediaError::new(format!(
                "Unsupported or unrecognized image format for '{name}'. Open it in an external app instead."
            ))),
        };
    }
    match detected {
        Some(info) => Err(MediaError::new(format!(
            "Cannot preview {} image '{name}': {}",
            info.format,
            failures.join("; ")
        ))),
        None => Err(MediaError::new(format!(
            "Unsupported or unrecognized image format for '{name}': {}",
            failures.join("; ")
        ))),
    }
}

fn magick_decode_png(tool: &Magick, abs: &Path) -> Result<Vec<u8>, String> {
    let mut cmd = match tool {
        Magick::Im7(m) => Command::new(m),
        Magick::Im6 { convert, .. } => Command::new(convert),
    };
    // `path[0]` selects the first frame; `-auto-orient` applies EXIF rotation;
    // `-depth 8` keeps the PNG small (the `image` crate decodes it next).
    let input = format!("{}[0]", abs.to_string_lossy());
    let out = cmd
        .arg(&input)
        .arg("-auto-orient")
        .arg("-depth")
        .arg("8")
        .arg("png:-")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run: {e}"))?;
    if !out.status.success() {
        return Err(first_line(&out.stderr).unwrap_or_else(|| "convert failed".to_string()));
    }
    if out.stdout.is_empty() {
        return Err(
            first_line(&out.stderr).unwrap_or_else(|| "convert produced no image data".to_string())
        );
    }
    Ok(out.stdout)
}

fn ffmpeg_decode_png(ffmpeg: &Path, abs: &Path) -> Result<Vec<u8>, String> {
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(abs)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run: {e}"))?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(
            first_line(&out.stderr).unwrap_or_else(|| "ffmpeg produced no image data".to_string())
        );
    }
    Ok(out.stdout)
}

/// Decode a non-native format (`AVIF`, `HEIC`, `PSD`, …) through ImageMagick
/// (`magick path[0] -auto-orient -depth 8 png:-`) or ffmpeg, then scale the
/// first frame like any other still image.
fn decode_fallback(
    path: &Path,
    detected: Option<&FormatInfo>,
    max_dim: u32,
) -> Result<ImageData, MediaError> {
    let abs = canonical_input(path);
    let mut failures: Vec<String> = Vec::new();
    let mut png_bytes: Option<Vec<u8>> = None;
    if let Some(tool) = magick_tool() {
        match magick_decode_png(&tool, &abs) {
            Ok(bytes) => png_bytes = Some(bytes),
            Err(e) => failures.push(format!("ImageMagick: {e}")),
        }
    }
    if png_bytes.is_none() {
        if let Some(ffmpeg) = ffmpeg_tool() {
            match ffmpeg_decode_png(&ffmpeg, &abs) {
                Ok(bytes) => png_bytes = Some(bytes),
                Err(e) => failures.push(format!("ffmpeg: {e}")),
            }
        }
    }
    let name = short_name(path);
    let label = match detected {
        Some(info) => format!("{} image", info.format),
        None => "image".to_string(),
    };
    let Some(png) = png_bytes else {
        if failures.is_empty() {
            return Err(MediaError::new(format!(
                "{label} '{name}' needs ImageMagick (`magick`) or ffmpeg to preview; install one or open it in an external app."
            )));
        }
        return Err(MediaError::new(format!(
            "Failed to decode {label} '{name}': {}",
            failures.join("; ")
        )));
    };
    // The external tool always emits a plain 8-bit PNG.
    let mut img = image::load_from_memory_with_format(&png, ImageFormat::Png)
        .map_err(|e| decode_error(path, "PNG", e))?;
    let (w, h) = (img.width(), img.height());
    check_frame_size(path, detected.map(|d| d.format).unwrap_or("image"), w, h)?;
    let (tw, th) = fit_dims(w, h, max_dim);
    if (tw, th) != (w, h) {
        img = img.resize_exact(tw, th, image::imageops::FilterType::Lanczos3);
    }
    // Report the same format that `probe_file` reports. For fallback formats
    // the magic-brand guess and ImageMagick's container name can differ (e.g.
    // an AVIF-encoded file with a generic HEIF `mif1` brand is reported as
    // HEIC by some ImageMagick builds); reusing the probe keeps the info bar
    // (`probe_file`) and decoded `ImageData` consistent.
    let format = probe_fallback(path, detected)
        .map(|p| p.format)
        .unwrap_or_else(|_| match detected {
            Some(info) => info.format.to_string(),
            None => "Image".to_string(),
        });
    let rgba = img.to_rgba8();
    let (fw, fh) = rgba.dimensions();
    Ok(ImageData {
        format,
        frames: vec![RgbaFrame {
            width: fw,
            height: fh,
            rgba: rgba.into_raw(),
            delay_ms: 0,
        }],
    })
}

// ─────────────────────────────── public API ─────────────────────────────────

/// Probe an image without decoding pixels (header / container inspection only).
///
/// Reports the **real** format (from content, not the extension), MIME type,
/// dimensions (EXIF orientation applied for JPEG/TIFF/WebP), whether the image
/// is animated and the frame count. AVIF/HEIC/other formats are inspected with
/// ImageMagick (`identify -ping`) or ffprobe.
pub fn probe_file(path: &Path) -> Result<ImageProbe, MediaError> {
    check_file(path)?;
    let head = read_head(path, HEAD_BYTES)?;
    match sniff_content(&head) {
        Some(info) if info.svg => probe_svg(path),
        Some(info) if info.native == Some(ImageFormat::Gif) => probe_gif(path),
        Some(info) if info.native == Some(ImageFormat::WebP) => probe_webp(path, &info),
        Some(info) if info.native.is_some() => probe_static(path, &info),
        Some(info) => probe_fallback(path, Some(&info)),
        None => probe_fallback(path, None),
    }
}

/// Decode an image for display.
///
/// The real format is detected from content. The longest side of every
/// returned frame is at most `max_dim` (clamped to `1..=MAX_IMAGE_DIM`, where
/// `0` means `MAX_IMAGE_DIM`); smaller images are never upscaled. Animated
/// GIF/WebP return one [`RgbaFrame`] per frame with normalized `delay_ms`.
///
/// Errors are always [`MediaError`]; malformed, truncated, empty and oversized
/// files never panic.
pub fn decode_file(path: &Path, max_dim: u32) -> Result<ImageData, MediaError> {
    check_file(path)?;
    let max_dim = normalize_max_dim(max_dim);
    let head = read_head(path, HEAD_BYTES)?;
    match sniff_content(&head) {
        Some(info) if info.svg => decode_svg(path, max_dim),
        Some(info) if info.native == Some(ImageFormat::Gif) => {
            let bytes = read_all_limited(path)?;
            decode_gif(path, &bytes, max_dim)
        }
        Some(info) if info.native == Some(ImageFormat::WebP) => {
            let bytes = read_all_limited(path)?;
            decode_webp(path, &info, &bytes, max_dim)
        }
        Some(info) if info.native.is_some() => {
            let bytes = read_all_limited(path)?;
            decode_static(path, &info, &bytes, max_dim)
        }
        Some(info) => decode_fallback(path, Some(&info), max_dim),
        None => decode_fallback(path, None, max_dim),
    }
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use image::{Delay, Frame, RgbaImage};
    use std::sync::atomic::{AtomicU32, Ordering};

    // ── fixtures ──

    static NEXT_TMP: AtomicU32 = AtomicU32::new(0);

    /// Self-cleaning temp directory under the system temp dir
    /// (`/tmp/xyrion-media-image-<tag>-<pid>-<n>` on Linux).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "xyrion-media-image-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp fixture dir");
            TempDir(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path(name);
            fs::write(&path, bytes).expect("write fixture");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Embedded 16×16, 3-frame animated WebP (lossy VP8): red 40 ms, green
    /// 70 ms, blue 90 ms. Created once with ImageMagick; embedded so animated
    /// WebP tests never depend on external tools or the network.
    const ANIMATED_WEBP_B64: &str = "UklGRhABAABXRUJQVlA4WAoAAAACAAAADwAADwAAQU5JTQYAAAD/////AABBTk1GSAAAAAAAAAAAAA8AAA8AACgAAAJWUDggMAAAANABAJ0BKhAAEAACADQloAJ0ugH4AAOwAP7wxAv/ILlhdcjX/yA/5Af8gP/48gAAAEFOTUZIAAAAAAAAAAAADwAADwAARgAAAFZQOCAwAAAAFAIAnQEqEAAQAAAANCWgAnS6AfgB+AADyAD+5mnf+1oDg1X+Z//774UR26/zFAAAQU5NRkQAAAAAAAAAAAAPAAAPAABaAAAAVlA4ICwAAACUAQCdASoQABAAAAA0JaACdLoAA5gA/vmTb/+QH/+QH/+QH/8gP+IXeyAwAA==";

    fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, image::Rgba(color))
    }

    fn split_rgba(w: u32, h: u32, left: [u8; 4], right: [u8; 4]) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, _| {
            image::Rgba(if x < w / 2 { left } else { right })
        })
    }

    fn webp_bytes(img: &RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
        encoder
            .encode(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode WebP fixture");
        assert_eq!(&out[..4], b"RIFF");
        out
    }

    /// Encode opaque RGB bytes for a JPEG fixture. The `image` crate's JPEG
    /// encoder rejects `Rgba8` through `save()`, so drop the alpha channel
    /// explicitly (the alpha channel would be ignored by JPEG anyway).
    fn jpeg_rgb_bytes(img: &RgbaImage) -> (Vec<u8>, u32, u32) {
        let rgb = DynamicImage::ImageRgba8(img.clone()).to_rgb8();
        let (w, h) = (rgb.width(), rgb.height());
        (rgb.into_raw(), w, h)
    }

    fn save_jpeg(img: &RgbaImage, path: &Path) {
        let (raw, w, h) = jpeg_rgb_bytes(img);
        image::RgbImage::from_raw(w, h, raw)
            .expect("JPEG fixture buffer")
            .save(path)
            .expect("save JPEG fixture");
    }

    fn encode_jpeg_bytes(img: &RgbaImage) -> Vec<u8> {
        let (raw, w, h) = jpeg_rgb_bytes(img);
        let mut out = Vec::new();
        image::RgbImage::from_raw(w, h, raw)
            .expect("JPEG fixture buffer")
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
            .expect("encode JPEG fixture");
        out
    }

    fn write_gif_fixture(path: &Path, frames: &[(&RgbaImage, u32)]) {
        let file = fs::File::create(path).expect("create GIF fixture");
        // Speed 10 keeps fixture encoding fast; palettes for the solid-colour
        // test frames stay exact.
        let mut encoder =
            image::codecs::gif::GifEncoder::new_with_speed(std::io::BufWriter::new(file), 10);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .expect("set GIF repeat");
        for (img, delay_ms) in frames {
            let frame = Frame::from_parts(
                (*img).clone(),
                0,
                0,
                Delay::from_numer_denom_ms(*delay_ms, 1),
            );
            encoder.encode_frame(frame).expect("encode GIF frame");
        }
        // Dropping the encoder writes the GIF trailer.
        drop(encoder);
    }

    /// Underlying pixel of a decoded frame as `[r, g, b, a]` (straight RGBA).
    fn pixel(frame: &RgbaFrame, x: u32, y: u32) -> [u8; 4] {
        assert!(
            x < frame.width && y < frame.height,
            "pixel ({x},{y}) out of bounds for {}x{}",
            frame.width,
            frame.height
        );
        let i = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
        [
            frame.rgba[i],
            frame.rgba[i + 1],
            frame.rgba[i + 2],
            frame.rgba[i + 3],
        ]
    }

    /// Coarse colour name used to check GIF/WebP frame contents; lossy codecs
    /// and GIF palettes do not reproduce exact values.
    fn dominant(p: [u8; 4]) -> &'static str {
        if p[0] > 170 && p[1] < 110 && p[2] < 110 {
            "red"
        } else if p[1] > 170 && p[0] < 110 && p[2] < 110 {
            "green"
        } else if p[2] > 170 && p[0] < 110 && p[1] < 110 {
            "blue"
        } else {
            "other"
        }
    }

    /// Build an EXIF APP1 segment carrying orientation `orientation` (TIFF
    /// little-endian, one IFD0 entry for tag 0x0112).
    fn exif_app1(orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\0");
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
        tiff.extend_from_slice(&1u16.to_le_bytes()); // one entry
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]); // value padding
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = none
        let mut payload = Vec::new();
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&tiff);
        let mut segment = Vec::new();
        segment.extend_from_slice(&[0xFF, 0xE1]); // APP1 marker
        segment.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        segment.extend_from_slice(&payload);
        segment
    }

    fn inject_exif_after_soi(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        assert!(jpeg.len() > 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
        let mut out = Vec::with_capacity(jpeg.len() + 40);
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&exif_app1(orientation));
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend_from_slice(&crc.sum().to_be_bytes());
        out
    }

    /// Structurally valid PNG container claiming `w × h` (8-bit RGBA). The IDAT
    /// payload is an empty zlib stream: only the header is ever read, because
    /// `decode_file` refuses the canvas before allocating pixels.
    fn huge_png_container(w: u32, h: u32) -> Vec<u8> {
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, deflate, no filter, no interlace
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        out.extend_from_slice(&png_chunk(
            b"IDAT",
            &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        ));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    fn magick_create(tool: &Magick, args: &[&str], out: &Path) -> bool {
        let mut cmd = match tool {
            Magick::Im7(m) => Command::new(m),
            Magick::Im6 { convert, .. } => Command::new(convert),
        };
        let out_arg = out.to_string_lossy().to_string();
        let status = cmd
            .args(args)
            .arg(&out_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        matches!(status, Ok(s) if s.success())
            && fs::metadata(out).map(|m| m.len() > 0).unwrap_or(false)
    }

    // ── pure helpers ──

    #[test]
    fn sniff_detects_formats_by_content() {
        assert_eq!(
            sniff_content(b"\x89PNG\r\n\x1a\nrest").unwrap().format,
            "PNG"
        );
        assert_eq!(
            sniff_content(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap().format,
            "JPEG"
        );
        assert_eq!(sniff_content(b"GIF87adata").unwrap().format, "GIF");
        assert_eq!(sniff_content(b"GIF89adata").unwrap().format, "GIF");
        assert_eq!(
            sniff_content(b"RIFF\x10\x00\x00\x00WEBPdata")
                .unwrap()
                .format,
            "WebP"
        );
        assert_eq!(sniff_content(b"BM\x00\x00").unwrap().format, "BMP");
        assert_eq!(sniff_content(b"II*\0rest").unwrap().format, "TIFF");
        assert_eq!(sniff_content(b"MM\0*rest").unwrap().format, "TIFF");
        assert_eq!(
            sniff_content(b"\x00\x00\x01\x00rest").unwrap().format,
            "ICO"
        );
        // SVG detected from text even when the extension lies.
        assert_eq!(
            sniff_content(b"  <svg xmlns=\"http://www.w3.org/2000/svg\"></svg>")
                .unwrap()
                .format,
            "SVG"
        );
        assert_eq!(
            sniff_content(b"\xEF\xBB\xBF<?xml version=\"1.0\"?>\n<!-- c -->\n<svg></svg>")
                .unwrap()
                .format,
            "SVG"
        );
        // HTML that merely embeds an inline <svg> is not an SVG document.
        assert!(sniff_content(b"<!doctype html><html><body><svg></svg></body></html>").is_none());
        // Binary blobs with NUL bytes are never treated as SVG text.
        assert!(sniff_content(b"<svg\0binary").is_none());
        assert!(sniff_content(b"hello world").is_none());
        assert!(sniff_content(b"").is_none());
    }

    #[test]
    fn sniff_ftyp_distinguishes_avif_and_heic() {
        fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]], extra_len: usize) -> Vec<u8> {
            let size = 16 + 4 * compat.len() as u32;
            let mut box_bytes = Vec::new();
            box_bytes.extend_from_slice(&size.to_be_bytes());
            box_bytes.extend_from_slice(b"ftyp");
            box_bytes.extend_from_slice(major);
            box_bytes.extend_from_slice(&[0, 0, 0, 0]); // minor version
            for brand in compat {
                box_bytes.extend_from_slice(*brand);
            }
            if extra_len > 0 {
                // Simulate more file bytes after the ftyp box (mooov etc.).
                box_bytes.extend(std::iter::repeat_n(0xAB, extra_len));
            }
            box_bytes
        }
        let avif = ftyp(b"avif", &[b"avif", b"mif1", b"miaf"], 16);
        assert_eq!(sniff_content(&avif).unwrap().format, "AVIF");
        assert_eq!(sniff_content(&avif).unwrap().mime, "image/avif");
        // HEIF with mif1 major but an avif compatible brand is AVIF.
        let mif1_avif = ftyp(b"mif1", &[b"mif1", b"avif"], 0);
        assert_eq!(sniff_content(&mif1_avif).unwrap().format, "AVIF");
        // HEIC variants.
        let heic = ftyp(b"heic", &[b"mif1", b"heic"], 0);
        assert_eq!(sniff_content(&heic).unwrap().format, "HEIC");
        assert_eq!(sniff_content(&heic).unwrap().mime, "image/heic");
        let mif1_heic = ftyp(b"mif1", &[b"mif1", b"heic"], 0);
        assert_eq!(sniff_content(&mif1_heic).unwrap().format, "HEIC");
        let generic_mif1 = ftyp(b"mif1", &[b"mif1"], 0);
        assert_eq!(sniff_content(&generic_mif1).unwrap().format, "HEIC");
        // An MP4 video is not an image format.
        let mp4 = ftyp(b"isom", &[b"isom", b"avc1", b"mp41"], 32);
        assert!(sniff_content(&mp4).is_none());
    }

    #[test]
    fn fit_dims_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_dims(3840, 2160, 4096), (3840, 2160)); // 4K fits 4096 untouched
        assert_eq!(fit_dims(3840, 2160, 1024), (1024, 576));
        assert_eq!(fit_dims(3840, 2160, 1920), (1920, 1080));
        assert_eq!(fit_dims(4000, 3000, 1024), (1024, 768));
        assert_eq!(fit_dims(100, 50, 4096), (100, 50)); // never upscale
        assert_eq!(fit_dims(4001, 1000, 1000), (1000, 250));
        assert_eq!(fit_dims(1, 1000, 100), (1, 100)); // thin images stay 1px wide
        assert_eq!(fit_dims(0, 10, 100), (1, 10)); // degenerate input is clamped
        assert_eq!(fit_dims(4096, 4096, 4096), (4096, 4096));
    }

    #[test]
    fn animation_target_dims_bounds_total_memory() {
        // Single frame behaves like fit_dims.
        assert_eq!(animation_target_dims(3840, 2160, 1, 4096), (3840, 2160));
        // Small animations are left at their native size.
        assert_eq!(animation_target_dims(64, 32, 3, 4096), (64, 32));
        assert_eq!(animation_target_dims(16, 16, 240, 4096), (16, 16));
        // 4K × 240 frames must shrink to the pixel budget while keeping aspect.
        for (w, h) in [(3840, 2160), (4096, 4096), (2000, 4000), (10000, 100)] {
            let (tw, th) = animation_target_dims(w, h, MAX_ANIM_FRAMES, MAX_IMAGE_DIM);
            assert!(tw <= MAX_IMAGE_DIM && th <= MAX_IMAGE_DIM);
            assert!(tw >= 1 && th >= 1);
            let total = tw as u64 * th as u64 * MAX_ANIM_FRAMES as u64;
            assert!(
                total <= MAX_TOTAL_PIXELS,
                "raw {w}x{h} -> {tw}x{th} x240 = {total} px exceeds budget"
            );
            // Aspect ratio is preserved to within rounding.
            let want = w as f64 / h as f64;
            let got = tw as f64 / th as f64;
            assert!(
                (want - got).abs() / want < 0.08,
                "aspect drift for {w}x{h} -> {tw}x{th}: {want} vs {got}"
            );
        }
        // Budget is always reachable because 240 frames at the minimum 64px
        // side is far below the budget.
        let floor = 240u64 * MIN_ANIM_DIM as u64 * MIN_ANIM_DIM as u64;
        assert!(floor <= MAX_TOTAL_PIXELS);
        // The frame-count cap bounds memory even if a caller passes more frames.
        let (a, b) = animation_target_dims(4096, 4096, 10_000, MAX_IMAGE_DIM);
        assert!(a as u64 * b as u64 * MAX_ANIM_FRAMES as u64 <= MAX_TOTAL_PIXELS);
    }

    #[test]
    fn delay_and_orientation_helpers() {
        // GIF: 0/1cs is treated like browsers treat it (100 ms); >=2cs honoured.
        assert_eq!(normalize_delay_ms(0, true), 100);
        assert_eq!(normalize_delay_ms(10, true), 100);
        assert_eq!(normalize_delay_ms(19, true), 100);
        assert_eq!(normalize_delay_ms(20, true), 20);
        assert_eq!(normalize_delay_ms(50, true), 50);
        assert_eq!(normalize_delay_ms(999_999, true), MAX_FRAME_DELAY_MS);
        // WebP delays are milliseconds; only 0 is replaced; long delays clamped.
        assert_eq!(normalize_delay_ms(0, false), 100);
        assert_eq!(normalize_delay_ms(10, false), 10);
        assert_eq!(normalize_delay_ms(40, false), 40);
        assert_eq!(normalize_delay_ms(120_000, false), MAX_FRAME_DELAY_MS);

        // EXIF orientation: 5..=8 swap width/height, 1..=4 and flips do not.
        assert_eq!(oriented_dims(40, 20, Orientation::NoTransforms), (40, 20));
        assert_eq!(oriented_dims(40, 20, Orientation::FlipHorizontal), (40, 20));
        assert_eq!(oriented_dims(40, 20, Orientation::Rotate180), (40, 20));
        assert_eq!(oriented_dims(40, 20, Orientation::FlipVertical), (40, 20));
        assert_eq!(oriented_dims(40, 20, Orientation::Rotate90), (20, 40));
        assert_eq!(oriented_dims(40, 20, Orientation::Rotate270), (20, 40));
        assert_eq!(oriented_dims(40, 20, Orientation::Rotate90FlipH), (20, 40));
        assert_eq!(oriented_dims(40, 20, Orientation::Rotate270FlipH), (20, 40));

        // max_dim: 0 = app default; values above the policy cap are clamped.
        assert_eq!(normalize_max_dim(0), MAX_IMAGE_DIM);
        assert_eq!(normalize_max_dim(512), 512);
        assert_eq!(normalize_max_dim(1), 1);
        assert_eq!(normalize_max_dim(100_000), MAX_IMAGE_DIM);
    }

    #[test]
    fn fallback_format_names_are_mapped() {
        assert_eq!(
            fallback_names("AVIF"),
            ("AVIF".to_string(), "image/avif".to_string())
        );
        assert_eq!(
            fallback_names("HEIF"),
            ("HEIC".to_string(), "image/heic".to_string())
        );
        assert_eq!(
            fallback_names("WEBP"),
            ("WebP".to_string(), "image/webp".to_string())
        );
        assert_eq!(
            fallback_names("JPG"),
            ("JPEG".to_string(), "image/jpeg".to_string())
        );
        assert_eq!(
            fallback_names("PSD*"),
            ("PSD".to_string(), "image/vnd.adobe.photoshop".to_string())
        );
        assert_eq!(
            fallback_names("JP2"),
            ("JP2".to_string(), "image/jp2".to_string())
        );
        // Unknown formats keep the reported name with a best-effort MIME type.
        assert_eq!(
            fallback_names("XCF"),
            ("XCF".to_string(), "image/xcf".to_string())
        );
    }

    // ── native formats ──

    #[test]
    fn native_formats_probe_and_decode() {
        let dir = TempDir::new("native");

        // PNG: exact straight-RGBA pixels.
        let png = dir.path("sample.png");
        split_rgba(40, 24, [10, 20, 30, 255], [200, 100, 50, 255])
            .save(&png)
            .expect("save PNG");
        let probe = probe_file(&png).expect("probe PNG");
        assert_eq!(probe.format, "PNG");
        assert_eq!(probe.mime, "image/png");
        assert_eq!((probe.width, probe.height), (Some(40), Some(24)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));
        let data = decode_file(&png, MAX_IMAGE_DIM).expect("decode PNG");
        assert_eq!(data.format, "PNG");
        assert!(!data.is_animated());
        assert_eq!((data.width(), data.height()), (40, 24));
        assert_eq!(data.frames.len(), 1);
        assert_eq!(data.frames[0].delay_ms, 0);
        assert_eq!(data.frames[0].rgba.len(), 40 * 24 * 4);
        assert_eq!(pixel(&data.frames[0], 4, 12), [10, 20, 30, 255]);
        assert_eq!(pixel(&data.frames[0], 36, 12), [200, 100, 50, 255]);

        // JPEG: lossy, so check approximate colour and exact dimensions.
        let jpg = dir.path("sample.jpg");
        save_jpeg(&solid_rgba(40, 24, [200, 60, 20, 255]), &jpg);
        let probe = probe_file(&jpg).expect("probe JPEG");
        assert_eq!(probe.format, "JPEG");
        assert_eq!(probe.mime, "image/jpeg");
        assert_eq!((probe.width, probe.height), (Some(40), Some(24)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));
        let data = decode_file(&jpg, MAX_IMAGE_DIM).expect("decode JPEG");
        assert_eq!(data.format, "JPEG");
        assert_eq!((data.width(), data.height()), (40, 24));
        let p = pixel(&data.frames[0], 20, 12);
        assert!(
            p[0] > 170 && p[1] < 110 && p[2] < 70 && p[3] == 255,
            "JPEG pixel {p:?}"
        );
        assert_eq!(data.frames[0].delay_ms, 0);

        // BMP: exact pixels.
        let bmp = dir.path("sample.bmp");
        split_rgba(24, 16, [5, 250, 10, 255], [250, 5, 200, 255])
            .save(&bmp)
            .expect("save BMP");
        let probe = probe_file(&bmp).expect("probe BMP");
        assert_eq!(probe.format, "BMP");
        assert_eq!(probe.mime, "image/bmp");
        assert_eq!((probe.width, probe.height), (Some(24), Some(16)));
        let data = decode_file(&bmp, MAX_IMAGE_DIM).expect("decode BMP");
        assert_eq!(data.format, "BMP");
        assert_eq!(pixel(&data.frames[0], 3, 8), [5, 250, 10, 255]);
        assert_eq!(pixel(&data.frames[0], 20, 8), [250, 5, 200, 255]);

        // TIFF: exact pixels.
        let tif = dir.path("sample.tif");
        split_rgba(24, 16, [1, 2, 3, 255], [4, 5, 6, 255])
            .save(&tif)
            .expect("save TIFF");
        let probe = probe_file(&tif).expect("probe TIFF");
        assert_eq!(probe.format, "TIFF");
        assert_eq!(probe.mime, "image/tiff");
        assert_eq!((probe.width, probe.height), (Some(24), Some(16)));
        let data = decode_file(&tif, MAX_IMAGE_DIM).expect("decode TIFF");
        assert_eq!(data.format, "TIFF");
        assert_eq!((data.width(), data.height()), (24, 16));
        assert_eq!(pixel(&data.frames[0], 2, 8), [1, 2, 3, 255]);

        // ICO: single-image icon.
        let ico = dir.path("icon.ico");
        solid_rgba(24, 24, [9, 80, 160, 255])
            .save(&ico)
            .expect("save ICO");
        let probe = probe_file(&ico).expect("probe ICO");
        assert_eq!(probe.format, "ICO");
        assert_eq!(probe.mime, "image/x-icon");
        assert_eq!((probe.width, probe.height), (Some(24), Some(24)));
        let data = decode_file(&ico, MAX_IMAGE_DIM).expect("decode ICO");
        assert_eq!(data.format, "ICO");
        assert_eq!((data.width(), data.height()), (24, 24));
        let p = pixel(&data.frames[0], 12, 12);
        assert!(
            p[3] == 255 && p[0] < 40 && p[1] > 50 && p[2] > 120,
            "ICO pixel {p:?}"
        );

        // Content, not extension: a PNG file named .jpg is still a PNG.
        let mislabeled = dir.path("actually-png.jpg");
        fs::copy(&png, &mislabeled).expect("copy PNG as .jpg");
        let probe = probe_file(&mislabeled).expect("probe PNG-in-.jpg");
        assert_eq!(probe.format, "PNG");
        assert_eq!((probe.width, probe.height), (Some(40), Some(24)));
        let data = decode_file(&mislabeled, MAX_IMAGE_DIM).expect("decode PNG-in-.jpg");
        assert_eq!(data.format, "PNG");
        assert_eq!(pixel(&data.frames[0], 4, 12), [10, 20, 30, 255]);
        // Integration with media::probe_local: mismatch note is produced there.
        let info = crate::media::probe_local(&mislabeled, crate::media::MediaKind::Image)
            .expect("probe_local PNG-in-.jpg");
        assert_eq!(info.actual_format, "PNG");
        assert_eq!(info.mime, "image/png");
        let note = info.format_mismatch.expect("format mismatch note");
        assert!(
            note.contains("PNG") && note.contains("jpg"),
            "unexpected mismatch note: {note}"
        );
    }

    #[test]
    fn static_images_are_scaled_to_max_dim() {
        let dir = TempDir::new("scale");
        let path = dir.path("big.png");
        // Asymmetric 80×40 image: left 40 columns red, right 40 blue.
        split_rgba(80, 40, [255, 0, 0, 255], [0, 0, 255, 255])
            .save(&path)
            .expect("save PNG");
        for (max_dim, want) in [(80, (80, 40)), (40, (40, 20)), (20, (20, 10)), (1, (1, 1))] {
            let data = decode_file(&path, max_dim).expect("decode scaled");
            assert_eq!(
                (data.width(), data.height()),
                want,
                "max_dim {max_dim} should give {want:?}"
            );
            for f in &data.frames {
                assert_eq!(f.rgba.len(), (f.width * f.height * 4) as usize);
            }
        }
        // 40×20: left half red, right half blue, still at max_dim 20.
        // 80×40 scaled to max_dim 20 gives 20×10: left 10 px red, right 10 px blue.
        let data = decode_file(&path, 20).expect("decode scaled 20");
        let f = &data.frames[0];
        assert_eq!((f.width, f.height), (20, 10));
        assert_eq!(dominant(pixel(f, 5, 5)), "red");
        assert_eq!(dominant(pixel(f, 15, 5)), "blue");
        // max_dim 0 means the app default (no downscale for a small image).
        let data = decode_file(&path, 0).expect("decode with max_dim 0");
        assert_eq!((data.width(), data.height()), (80, 40));
        // Large requested max_dim is clamped to the 4096 policy cap, but this
        // image is smaller, so it is returned unchanged (never upscaled).
        let data = decode_file(&path, 100_000).expect("decode with huge max_dim");
        assert_eq!((data.width(), data.height()), (80, 40));
    }

    // ── the real world case: 4K WebP mislabeled as .jpg ──

    const REAL_WALLPAPER: &str = "/home/xiryuu/Pictures/Wallpapers/1.jpg";

    #[test]
    fn real_4k_webp_mislabeled_jpg_if_present() {
        let source = Path::new(REAL_WALLPAPER);
        if !source.is_file() {
            eprintln!("skipping real-wallpaper test: {REAL_WALLPAPER} is not present");
            return;
        }
        // Probe the real path: its extension says JPEG, the content is WebP.
        let probe = probe_file(source).expect("probe real wallpaper");
        assert_eq!(probe.format, "WebP");
        assert_eq!(probe.mime, "image/webp");
        assert_eq!((probe.width, probe.height), (Some(3840), Some(2160)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));
        let info = crate::media::probe_local(source, crate::media::MediaKind::Image)
            .expect("probe_local real wallpaper");
        assert_eq!(info.actual_format, "WebP");
        assert_eq!((info.width, info.height), (Some(3840), Some(2160)));
        let note = info
            .format_mismatch
            .expect("mismatch note for mislabeled wallpaper");
        assert!(
            note.contains("WebP") && note.contains("jpg"),
            "unexpected mismatch note: {note}"
        );

        // Also work on a temp copy so the decode path is exercised on a file
        // owned by the test (and not just the user's home directory).
        let dir = TempDir::new("wallpaper-4k");
        let copy = dir.path("wallpaper-copy.jpg");
        fs::copy(source, &copy).expect("copy wallpaper to temp dir");
        let probe_copy = probe_file(&copy).expect("probe copied wallpaper");
        assert_eq!(probe_copy.format, "WebP");
        assert_eq!(
            (probe_copy.width, probe_copy.height),
            (Some(3840), Some(2160))
        );

        let started = std::time::Instant::now();
        let data = decode_file(&copy, MAX_IMAGE_DIM).expect("decode 4K WebP at max_dim 4096");
        eprintln!("decoded 3840x2160 WebP at 4096 in {:?}", started.elapsed());
        assert_eq!(data.format, "WebP");
        assert!(!data.is_animated());
        assert_eq!(data.frames.len(), 1);
        assert_eq!((data.width(), data.height()), (3840, 2160));
        let frame = &data.frames[0];
        assert_eq!((frame.width, frame.height), (3840, 2160));
        assert_eq!(frame.rgba.len(), 3840 * 2160 * 4);
        assert_eq!(frame.delay_ms, 0);
        // The decoded frame must contain real picture content, not a blank
        // buffer: most pixels should be non-black and alpha must be opaque.
        let mut lit = 0usize;
        let mut opaque = 0usize;
        for px in frame.rgba.chunks_exact(4) {
            if px[3] == 255 {
                opaque += 1;
            }
            if u32::from(px[0]) + u32::from(px[1]) + u32::from(px[2]) > 24 {
                lit += 1;
            }
        }
        let total = 3840usize * 2160;
        assert_eq!(
            opaque, total,
            "WebP without alpha should decode fully opaque"
        );
        assert!(
            lit > total / 2,
            "expected real wallpaper content, only {lit}/{total} pixels are non-black"
        );
    }

    #[test]
    fn small_webp_mislabeled_as_jpg_is_decoded_as_webp() {
        // Self-contained fixture so CI does not depend on the user's home dir.
        let dir = TempDir::new("webp-mislabeled");
        let img = split_rgba(32, 24, [255, 0, 0, 255], [0, 0, 255, 255]);
        let bytes = webp_bytes(&img);
        let path = dir.write("wallpaper.jpg", &bytes);
        // Guard against the fixture accidentally being a JPEG.
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");

        let probe = probe_file(&path).expect("probe mislabeled WebP");
        assert_eq!(probe.format, "WebP");
        assert_eq!(probe.mime, "image/webp");
        assert_eq!((probe.width, probe.height), (Some(32), Some(24)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode mislabeled WebP");
        assert_eq!(data.format, "WebP");
        assert!(!data.is_animated());
        assert_eq!(data.frames.len(), 1);
        assert_eq!((data.width(), data.height()), (32, 24));
        assert_eq!(data.frames[0].rgba.len(), 32 * 24 * 4);
        assert_eq!(pixel(&data.frames[0], 4, 12), [255, 0, 0, 255]);
        assert_eq!(pixel(&data.frames[0], 28, 12), [0, 0, 255, 255]);

        // media::probe_local reports the real format and the extension mismatch.
        let info = crate::media::probe_local(&path, crate::media::MediaKind::Image)
            .expect("probe_local mislabeled WebP");
        assert_eq!(info.actual_format, "WebP");
        assert_eq!(info.mime, "image/webp");
        assert_eq!((info.width, info.height), (Some(32), Some(24)));
        let note = info.format_mismatch.expect("mismatch note");
        assert!(
            note.contains("WebP") && note.contains("jpg"),
            "unexpected mismatch note: {note}"
        );
    }

    // ── animated GIF ──

    #[test]
    fn animated_gif_preserves_frames_colors_and_delays() {
        let dir = TempDir::new("anim-gif");
        let red = solid_rgba(16, 16, [255, 0, 0, 255]);
        let green = solid_rgba(16, 16, [0, 255, 0, 255]);
        let blue = solid_rgba(16, 16, [0, 0, 255, 255]);
        let path = dir.path("anim.gif");
        write_gif_fixture(&path, &[(&red, 0), (&green, 50), (&blue, 100)]);

        let probe = probe_file(&path).expect("probe animated GIF");
        assert_eq!(probe.format, "GIF");
        assert_eq!(probe.mime, "image/gif");
        assert_eq!((probe.width, probe.height), (Some(16), Some(16)));
        assert!(probe.animated);
        assert_eq!(probe.frames, Some(3));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode animated GIF");
        assert_eq!(data.format, "GIF");
        assert!(data.is_animated());
        assert_eq!(data.frames.len(), 3);
        for f in &data.frames {
            assert_eq!((f.width, f.height), (16, 16));
            assert_eq!(f.rgba.len(), 16 * 16 * 4);
        }
        // 0 ms GIF delay is normalized to 100 ms like browsers do; 50 and 100
        // keep their centisecond delays.
        let delays: Vec<u32> = data.frames.iter().map(|f| f.delay_ms).collect();
        assert_eq!(delays, vec![100, 50, 100], "GIF delays");
        for (i, want) in ["red", "green", "blue"].iter().enumerate() {
            let p = pixel(&data.frames[i], 8, 8);
            assert_eq!(p[3], 255, "frame {i} should be opaque, got {p:?}");
            assert_eq!(dominant(p), *want, "frame {i} pixel {p:?}");
        }
    }

    #[test]
    fn animated_gif_is_scaled_to_max_dim() {
        let dir = TempDir::new("anim-gif-scale");
        let red = solid_rgba(64, 32, [255, 0, 0, 255]);
        let green = solid_rgba(64, 32, [0, 255, 0, 255]);
        let blue = solid_rgba(64, 32, [0, 0, 255, 255]);
        let path = dir.path("scaled.gif");
        write_gif_fixture(&path, &[(&red, 50), (&green, 50), (&blue, 50)]);

        let probe = probe_file(&path).expect("probe scaled GIF");
        assert_eq!((probe.width, probe.height), (Some(64), Some(32)));
        assert!(probe.animated);
        assert_eq!(probe.frames, Some(3));

        let data = decode_file(&path, 32).expect("decode scaled GIF");
        assert_eq!(data.frames.len(), 3);
        for f in &data.frames {
            assert_eq!((f.width, f.height), (32, 16));
            assert_eq!(f.rgba.len(), 32 * 16 * 4);
        }
        assert_eq!(dominant(pixel(&data.frames[0], 8, 8)), "red");
        assert_eq!(dominant(pixel(&data.frames[1], 8, 8)), "green");
        assert_eq!(dominant(pixel(&data.frames[2], 8, 8)), "blue");
    }

    #[test]
    fn static_gif_reports_one_frame_and_zero_delay() {
        let dir = TempDir::new("static-gif");
        let img = solid_rgba(12, 10, [0, 200, 100, 255]);
        let path = dir.path("still.gif");
        write_gif_fixture(&path, &[(&img, 50)]);

        let probe = probe_file(&path).expect("probe static GIF");
        assert_eq!(probe.format, "GIF");
        assert_eq!(probe.mime, "image/gif");
        assert_eq!((probe.width, probe.height), (Some(12), Some(10)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode static GIF");
        assert!(!data.is_animated());
        assert_eq!(data.frames.len(), 1);
        assert_eq!((data.width(), data.height()), (12, 10));
        assert_eq!(
            data.frames[0].delay_ms, 0,
            "single-frame GIF is a still image"
        );
        assert_eq!(dominant(pixel(&data.frames[0], 6, 5)), "green");
    }

    #[test]
    fn animation_frame_count_is_capped_at_240() {
        let dir = TempDir::new("gif-frame-cap");
        let mut owned: Vec<(RgbaImage, u32)> = Vec::new();
        for i in 0..250u32 {
            let color = [
                ((i * 37) % 256) as u8,
                ((i * 71) % 256) as u8,
                ((i * 13) % 256) as u8,
                255,
            ];
            owned.push((solid_rgba(8, 8, color), 30));
        }
        let refs: Vec<(&RgbaImage, u32)> = owned.iter().map(|(img, d)| (img, *d)).collect();
        let path = dir.path("many.gif");
        write_gif_fixture(&path, &refs);

        let probe = probe_file(&path).expect("probe 250-frame GIF");
        // Probe reports the real frame count (from the container structure).
        assert_eq!(probe.frames, Some(250));
        assert!(probe.animated);
        assert_eq!((probe.width, probe.height), (Some(8), Some(8)));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode 250-frame GIF");
        assert_eq!(
            data.frames.len(),
            MAX_ANIM_FRAMES,
            "decode keeps at most {MAX_ANIM_FRAMES} frames"
        );
        assert_eq!(MAX_ANIM_FRAMES, 240);
        for f in &data.frames {
            assert_eq!((f.width, f.height), (8, 8));
            assert_eq!(f.rgba.len(), 8 * 8 * 4);
            assert_eq!(f.delay_ms, 30);
        }
        let total_pixels: u64 = data
            .frames
            .iter()
            .map(|f| f.width as u64 * f.height as u64)
            .sum();
        assert!(total_pixels <= MAX_TOTAL_PIXELS);
    }

    // ── animated WebP ──

    #[test]
    fn animated_webp_preserves_frames_colors_and_delays() {
        let dir = TempDir::new("anim-webp");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(ANIMATED_WEBP_B64)
            .expect("decode embedded animated WebP fixture");
        let path = dir.write("anim.webp", &bytes);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");

        let probe = probe_file(&path).expect("probe animated WebP");
        assert_eq!(probe.format, "WebP");
        assert_eq!(probe.mime, "image/webp");
        assert_eq!((probe.width, probe.height), (Some(16), Some(16)));
        assert!(probe.animated);
        assert_eq!(probe.frames, Some(3));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode animated WebP");
        assert_eq!(data.format, "WebP");
        assert!(data.is_animated());
        assert_eq!(data.frames.len(), 3);
        for f in &data.frames {
            assert_eq!((f.width, f.height), (16, 16));
            assert_eq!(f.rgba.len(), 16 * 16 * 4);
        }
        let delays: Vec<u32> = data.frames.iter().map(|f| f.delay_ms).collect();
        assert_eq!(delays, vec![40, 70, 90], "WebP frame delays");
        for (i, want) in ["red", "green", "blue"].iter().enumerate() {
            let p = pixel(&data.frames[i], 8, 8);
            assert_eq!(p[3], 255, "frame {i} should be opaque, got {p:?}");
            assert_eq!(dominant(p), *want, "frame {i} pixel {p:?}");
        }

        // Scaled decode keeps all frames, delays and colours.
        let small = decode_file(&path, 8).expect("decode animated WebP at max_dim 8");
        assert_eq!(small.frames.len(), 3);
        for f in &small.frames {
            assert_eq!((f.width, f.height), (8, 8));
            assert_eq!(f.rgba.len(), 8 * 8 * 4);
        }
        assert_eq!(
            small.frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(),
            vec![40, 70, 90]
        );
        assert_eq!(dominant(pixel(&small.frames[0], 4, 4)), "red");
        assert_eq!(dominant(pixel(&small.frames[2], 4, 4)), "blue");
    }

    // ── SVG ──

    #[test]
    fn svg_is_rasterized_on_transparent_background() {
        let dir = TempDir::new("svg");
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32" viewBox="0 0 64 32">
  <rect x="0" y="0" width="16" height="16" fill="#ff0000"/>
  <rect x="32" y="0" width="32" height="32" fill="#0000ff"/>
</svg>"##;
        let path = dir.write("shapes.svg", svg.as_bytes());

        let probe = probe_file(&path).expect("probe SVG");
        assert_eq!(probe.format, "SVG");
        assert_eq!(probe.mime, "image/svg+xml");
        assert_eq!((probe.width, probe.height), (Some(64), Some(32)));
        assert!(!probe.animated);
        assert_eq!(probe.frames, Some(1));

        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode SVG");
        assert_eq!(data.format, "SVG");
        assert!(!data.is_animated());
        assert_eq!(data.frames.len(), 1);
        let f = &data.frames[0];
        assert_eq!((f.width, f.height), (64, 32));
        assert_eq!(f.rgba.len(), 64 * 32 * 4);
        assert_eq!(f.delay_ms, 0);

        // Opaque shapes keep their exact straight-RGBA colour...
        let red = pixel(f, 8, 8);
        assert_eq!(red, [255, 0, 0, 255], "red rect pixel");
        let blue = pixel(f, 48, 16);
        assert_eq!(blue, [0, 0, 255, 255], "blue rect pixel");
        // ...and the background is transparent (not white or black).
        assert_eq!(
            pixel(f, 24, 24),
            [0, 0, 0, 0],
            "uncovered area must be transparent"
        );

        // Scaled decode: 64×32 at max_dim 32 -> 32×16 with the same layout.
        let small = decode_file(&path, 32).expect("decode SVG at max_dim 32");
        assert_eq!((small.width(), small.height()), (32, 16));
        let sf = &small.frames[0];
        assert_eq!(sf.rgba.len(), 32 * 16 * 4);
        let red = pixel(sf, 4, 4);
        assert!(red[0] > 200 && red[3] == 255, "scaled red pixel {red:?}");
        let blue = pixel(sf, 28, 8);
        assert!(
            blue[2] > 200 && blue[3] == 255,
            "scaled blue pixel {blue:?}"
        );
        assert_eq!(
            pixel(sf, 12, 12),
            [0, 0, 0, 0],
            "scaled uncovered area stays transparent"
        );
    }

    #[test]
    fn svg_without_width_height_uses_viewbox_size() {
        let dir = TempDir::new("svg-viewbox");
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 24"><rect width="48" height="24" fill="#00ff00"/></svg>"##;
        let path = dir.write("viewbox.svg", svg.as_bytes());
        let probe = probe_file(&path).expect("probe viewBox-only SVG");
        assert_eq!(probe.format, "SVG");
        assert_eq!((probe.width, probe.height), (Some(48), Some(24)));
        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode viewBox-only SVG");
        assert_eq!((data.width(), data.height()), (48, 24));
        let p = pixel(&data.frames[0], 24, 12);
        assert_eq!(p, [0, 255, 0, 255]);
    }

    #[test]
    fn svg_with_xml_prolog_is_detected_by_content_not_extension() {
        let dir = TempDir::new("svg-prolog");
        let svg = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- decorative -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"10\"><rect width=\"20\" height=\"10\" fill=\"#ff8000\"/></svg>";
        // Deliberately misleading extension: SVG detected from content.
        let path = dir.write("diagram.png", svg.as_bytes());
        let probe = probe_file(&path).expect("probe SVG-in-.png");
        assert_eq!(probe.format, "SVG");
        assert_eq!((probe.width, probe.height), (Some(20), Some(10)));
        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode SVG-in-.png");
        assert_eq!(data.format, "SVG");
        assert_eq!((data.width(), data.height()), (20, 10));
        let p = pixel(&data.frames[0], 10, 5);
        assert!(
            p[0] > 240 && (120..=140).contains(&p[1]) && p[2] < 16 && p[3] == 255,
            "orange pixel {p:?}"
        );
    }

    #[test]
    fn svg_text_uses_font_resolver_fallback_without_panicking() {
        let dir = TempDir::new("svg-text");
        // Black background + white text in a font that does not exist: the
        // resolver must fall back to an installed generic family.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="40">
  <rect width="160" height="40" fill="#000000"/>
  <text x="8" y="27" font-family="No Such Font 12345" font-size="22" fill="#ffffff">Hi</text>
</svg>"##;
        let path = dir.write("text.svg", svg.as_bytes());
        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode SVG text");
        assert_eq!((data.width(), data.height()), (160, 40));
        let f = &data.frames[0];
        // Corners of the black background are opaque black.
        assert_eq!(pixel(f, 1, 1), [0, 0, 0, 255]);

        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        let fonts_present = !db.is_empty()
            || Path::new("/usr/share/fonts").is_dir()
            || Path::new("/usr/local/share/fonts").is_dir();
        if fonts_present {
            let bright = f
                .rgba
                .chunks_exact(4)
                .filter(|p| p[0] > 180 && p[1] > 180 && p[2] > 180)
                .count();
            assert!(
                bright > 20,
                "expected visible fallback-font text pixels, got {bright}"
            );
        } else {
            eprintln!("no system fonts available; text glyph presence assertion skipped");
        }
    }

    // ── EXIF orientation ──

    #[test]
    fn jpeg_exif_orientation_is_applied_in_probe_and_decode() {
        let dir = TempDir::new("exif");
        // 40×20: left 20 columns red, right 20 columns blue.
        let img = split_rgba(40, 20, [255, 0, 0, 255], [0, 0, 255, 255]);
        let jpeg = encode_jpeg_bytes(&img);

        // Orientation 6 = rotate 90° clockwise: output 20×40, red on top.
        let oriented = inject_exif_after_soi(&jpeg, 6);
        let path = dir.write("portrait.jpg", &oriented);
        let probe = probe_file(&path).expect("probe oriented JPEG");
        assert_eq!(probe.format, "JPEG");
        assert_eq!(
            (probe.width, probe.height),
            (Some(20), Some(40)),
            "EXIF orientation 6 swaps reported dimensions"
        );
        let data = decode_file(&path, MAX_IMAGE_DIM).expect("decode oriented JPEG");
        assert_eq!(data.frames.len(), 1);
        let f = &data.frames[0];
        assert_eq!((f.width, f.height), (20, 40));
        assert_eq!(f.rgba.len(), 20 * 40 * 4);
        let top = pixel(f, 10, 5);
        let bottom = pixel(f, 10, 35);
        assert!(
            top[0] > 160 && top[2] < 100,
            "top half should be red, got {top:?}"
        );
        assert!(
            bottom[2] > 160 && bottom[0] < 100,
            "bottom half should be blue, got {bottom:?}"
        );

        // Orientation 3 = rotate 180°: dimensions stay 40×20, colours swap sides.
        let upside_down = inject_exif_after_soi(&jpeg, 3);
        let path180 = dir.write("upside-down.jpg", &upside_down);
        let p180 = probe_file(&path180).expect("probe 180° JPEG");
        assert_eq!((p180.width, p180.height), (Some(40), Some(20)));
        let d180 = decode_file(&path180, MAX_IMAGE_DIM).expect("decode 180° JPEG");
        let f = &d180.frames[0];
        assert_eq!((f.width, f.height), (40, 20));
        let left = pixel(f, 5, 10);
        let right = pixel(f, 35, 10);
        assert!(
            left[2] > 160 && left[0] < 100,
            "after 180° the left half should be blue, got {left:?}"
        );
        assert!(
            right[0] > 160 && right[2] < 100,
            "after 180° the right half should be red, got {right:?}"
        );
    }

    // ── malformed / truncated / empty inputs ──

    #[test]
    fn malformed_empty_and_oversized_inputs_return_errors_without_panicking() {
        let dir = TempDir::new("errors");

        // Missing file.
        let missing = dir.path("does-not-exist.png");
        assert!(probe_file(&missing).is_err());
        assert!(decode_file(&missing, MAX_IMAGE_DIM).is_err());

        // Directory instead of a file.
        assert!(probe_file(&dir.0).is_err());
        assert!(decode_file(&dir.0, MAX_IMAGE_DIM).is_err());

        // Empty file.
        let empty = dir.write("empty.png", b"");
        let err = probe_file(&empty).expect_err("empty file must not probe");
        assert!(
            err.message.contains("empty"),
            "unexpected message: {}",
            err.message
        );
        assert!(decode_file(&empty, MAX_IMAGE_DIM).is_err());

        // Plain garbage with an image extension.
        let garbage = dir.write("garbage.jpg", b"this is definitely not an image file\n");
        assert!(probe_file(&garbage).is_err(), "garbage must not probe");
        assert!(
            decode_file(&garbage, MAX_IMAGE_DIM).is_err(),
            "garbage must not decode"
        );

        // PNG magic followed by junk: header read fails cleanly.
        let bad_png = dir.write("bad.png", b"\x89PNG\r\n\x1a\nnot a real png header at all");
        assert!(probe_file(&bad_png).is_err());
        assert!(decode_file(&bad_png, MAX_IMAGE_DIM).is_err());

        // Truncated real PNG: the header may still be readable, but decode fails.
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_fn(200, 200, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode PNG fixture");
        let truncated_png = dir.write("truncated.png", &png_bytes[..png_bytes.len() / 2]);
        assert!(
            decode_file(&truncated_png, MAX_IMAGE_DIM).is_err(),
            "truncated PNG must not decode"
        );

        // Truncated real JPEG: decode fails.
        let jpeg_bytes =
            encode_jpeg_bytes(&split_rgba(200, 120, [255, 0, 0, 255], [0, 0, 255, 255]));
        let truncated_jpeg = dir.write("truncated.jpg", &jpeg_bytes[..jpeg_bytes.len() / 2]);
        assert!(
            decode_file(&truncated_jpeg, MAX_IMAGE_DIM).is_err(),
            "truncated JPEG must not decode"
        );

        // Truncated WebP: decode fails.
        let webp = webp_bytes(&split_rgba(64, 64, [1, 2, 3, 255], [4, 5, 6, 255]));
        let truncated_webp = dir.write("truncated.webp", &webp[..webp.len() / 2]);
        assert!(
            decode_file(&truncated_webp, MAX_IMAGE_DIM).is_err(),
            "truncated WebP must not decode"
        );

        // Header-only GIF (no frames): fails cleanly.
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[16, 0, 16, 0, 0, 0, 0]);
        let empty_gif = dir.write("frames-missing.gif", &gif);
        assert!(
            decode_file(&empty_gif, MAX_IMAGE_DIM).is_err(),
            "GIF without frames must not decode"
        );

        // Malformed SVG: parse error, not a panic.
        let bad_svg = dir.write(
            "bad.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect x=\"0\"",
        );
        let err = probe_file(&bad_svg).expect_err("malformed SVG must not probe");
        assert!(
            err.message.contains("SVG"),
            "unexpected message: {}",
            err.message
        );
        assert!(decode_file(&bad_svg, MAX_IMAGE_DIM).is_err());

        // Oversized canvas: probe answers from the header without allocating
        // pixels; decode refuses before allocating.
        let huge = dir.write("huge.png", &huge_png_container(100_000, 100_000));
        let probe = probe_file(&huge).expect("header-only probe of huge PNG");
        assert_eq!(probe.format, "PNG");
        assert_eq!((probe.width, probe.height), (Some(100_000), Some(100_000)));
        let err = decode_file(&huge, MAX_IMAGE_DIM).expect_err("huge PNG must be refused");
        assert!(
            err.message.contains("too large"),
            "unexpected message: {}",
            err.message
        );
    }

    // ── ImageMagick / ffmpeg fallback (optional external tools) ──

    #[test]
    fn fallback_formats_decode_via_imagemagick_or_skip() {
        let Some(tool) = magick_tool() else {
            eprintln!("skipping fallback test: ImageMagick (magick/convert) not installed");
            return;
        };
        let dir = TempDir::new("fallback");

        // ── AVIF ──
        let avif = dir.path("gradient.avif");
        if magick_create(&tool, &["-size", "32x24", "gradient:red-blue"], &avif) {
            let probe = probe_file(&avif).expect("probe AVIF");
            // ImageMagick builds differ: some write an `avif` major brand,
            // others a generic `mif1` (HEIF) brand for an AVIF-encoded file.
            // Both are valid for this fixture; the reported format/mime must
            // agree with each other and with what decode_file reports.
            let avif_format = probe.format.clone();
            assert!(
                matches!(avif_format.as_str(), "AVIF" | "HEIC"),
                "unexpected fallback image format: {avif_format}"
            );
            assert_eq!(
                probe.mime,
                if avif_format == "AVIF" {
                    "image/avif"
                } else {
                    "image/heic"
                }
            );
            assert_eq!((probe.width, probe.height), (Some(32), Some(24)));
            assert!(!probe.animated);
            assert_eq!(probe.frames, Some(1));

            let data = decode_file(&avif, MAX_IMAGE_DIM).expect("decode AVIF");
            assert_eq!(data.format, avif_format);
            assert!(!data.is_animated());
            assert_eq!(data.frames.len(), 1);
            assert_eq!((data.width(), data.height()), (32, 24));
            assert_eq!(data.frames[0].rgba.len(), 32 * 24 * 4);
            let top = pixel(&data.frames[0], 16, 1);
            let bottom = pixel(&data.frames[0], 16, 22);
            assert_eq!(top[3], 255);
            assert!(
                top[0] > top[2],
                "AVIF gradient top should be red-ish, got {top:?}"
            );
            assert!(
                bottom[2] > bottom[0],
                "AVIF gradient bottom should be blue-ish, got {bottom:?}"
            );

            // Scaled fallback decode uses the same max_dim policy.
            let small = decode_file(&avif, 16).expect("decode AVIF at max_dim 16");
            assert_eq!((small.width(), small.height()), (16, 12));

            // AVIF content with a .jpg extension: real format + mismatch note.
            let mislabeled = dir.write("photo.jpg", &fs::read(&avif).expect("read avif"));
            let p = probe_file(&mislabeled).expect("probe AVIF-in-.jpg");
            assert_eq!(p.format, avif_format);
            let info = crate::media::probe_local(&mislabeled, crate::media::MediaKind::Image)
                .expect("probe_local AVIF-in-.jpg");
            assert_eq!(info.actual_format, avif_format);
            let note = info.format_mismatch.expect("mismatch note");
            assert!(
                note.contains(&avif_format) && note.contains("jpg"),
                "unexpected mismatch note: {note}"
            );
        } else {
            eprintln!("skipping AVIF assertions: ImageMagick cannot write AVIF here");
        }

        // ── HEIC ──
        let heic = dir.path("gradient.heic");
        if magick_create(&tool, &["-size", "32x24", "gradient:red-blue"], &heic) {
            let probe = probe_file(&heic).expect("probe HEIC");
            assert_eq!(probe.format, "HEIC");
            assert_eq!(probe.mime, "image/heic");
            assert_eq!((probe.width, probe.height), (Some(32), Some(24)));
            assert!(!probe.animated);
            let data = decode_file(&heic, MAX_IMAGE_DIM).expect("decode HEIC");
            assert_eq!(data.format, "HEIC");
            assert_eq!(data.frames.len(), 1);
            assert_eq!((data.width(), data.height()), (32, 24));
        } else {
            eprintln!("skipping HEIC assertions: ImageMagick cannot write HEIC here");
        }

        // ── PSD mislabeled as .jpg: unknown magic -> fallback identifies it ──
        let psd = dir.path("layers.psd");
        if magick_create(&tool, &["-size", "32x24", "gradient:red-blue"], &psd) {
            let mislabeled = dir.write("layers.jpg", &fs::read(&psd).expect("read psd"));
            let probe = probe_file(&mislabeled).expect("probe PSD-in-.jpg");
            assert_eq!(probe.format, "PSD");
            assert_eq!((probe.width, probe.height), (Some(32), Some(24)));
            // PSD layers are not animation frames: only the first frame is shown.
            assert!(!probe.animated);
            assert_eq!(probe.frames, Some(1));
            let data = decode_file(&mislabeled, MAX_IMAGE_DIM).expect("decode PSD-in-.jpg");
            assert_eq!(data.format, "PSD");
            assert_eq!(data.frames.len(), 1);
            assert_eq!((data.width(), data.height()), (32, 24));
        } else {
            eprintln!("skipping PSD assertions: ImageMagick cannot write PSD here");
        }
    }
}
