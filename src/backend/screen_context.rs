//! v0.11 automatic per-turn screen context.
//!
//! Captures the main screen once per foreground user turn, before the first
//! LLM request, so the model can resolve vague commands ("buka chat materi TI")
//! from what is actually visible. The screenshot is downscaled to a small JPEG
//! and kept only in memory for the request; no image is stored in the DB,
//! chat history, or on disk after this function returns.
//!
//! When the active profile has `vision = false`, OCR text + the focused window
//! title are returned instead (plus a one-time Activity notice from the worker).

use crate::backend::tools::layar;
use crate::config::Config;
use crate::state::Shared;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Result of one automatic screen-context capture.
#[derive(Clone, Debug, Default)]
pub struct ScreenContext {
    /// JPEG data URL, present only when the active profile supports vision.
    pub image_data_url: Option<String>,
    /// Human-readable window/cursor/OCR context for the prompt (always set
    /// unless capture failed completely).
    pub text_context: String,
    /// True when the fallback OCR text was used (vision=false).
    pub used_ocr: bool,
    /// Capture + encode duration for `logs/turn.jsonl`.
    pub capture_ms: u64,
    /// Non-fatal capture/encode error; the turn proceeds without an image.
    pub error: Option<String>,
    /// Pixel size of the encoded image actually sent (conversion reference).
    pub image_size: Option<(u32, u32)>,
    /// Logical screen size the image covers (conversion reference).
    pub logical: Option<[u32; 2]>,
    /// Output scale (physical = logical x scale); 0 = unknown.
    pub scale: f32,
}

impl ScreenContext {
    /// Prefix prepended to the first user message of the turn.
    pub fn prompt_prefix(&self) -> String {
        let mut out = String::from("[Konteks layar otomatis");
        if self.image_data_url.is_some() {
            out.push_str(" — screenshot dilampirkan");
        }
        out.push_str("]\n");
        if let Some(err) = &self.error {
            out.push_str(&format!("Capture gagal: {err}\n"));
        }
        out.push_str(&self.text_context);
        if !self.text_context.ends_with('\n') && !self.text_context.is_empty() {
            out.push('\n');
        }
        out.push_str(
            "Gunakan konteks ini hanya untuk memahami target yang diminta. Jangan membaca/meringkas isi layar kecuali user meminta eksplisit.",
        );
        if let (Some((iw, ih)), Some([lw, lh])) = (self.image_size, self.logical) {
            out.push_str(&format!(
                " Gambar terlampir {iw}x{ih}px untuk layar logis {lw}x{lh}: x_logis = x_gambar x {lw}/{iw}, y_logis = y_gambar x {lh}/{ih}.",
            ));
        }
        if self.scale > 0.0 && (self.scale - 1.0).abs() > 0.01 {
            out.push_str(&format!(
                " Skala layar {:.2} (fisik = logis x skala).",
                self.scale
            ));
        }
        out
    }
}

impl ScreenContext {
    /// Raw `(mime, bytes)` of the captured JPEG for protocols that carry
    /// binary image parts instead of data URLs (Gemini Live `inlineData`).
    pub fn image_bytes(&self) -> Option<(String, Vec<u8>)> {
        let url = self.image_data_url.as_ref()?;
        let (header, payload) = url.split_once(',')?;
        let mime = header
            .strip_prefix("data:")
            .and_then(|h| h.split(';').next())
            .filter(|m| !m.is_empty())?
            .to_string();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload.trim())
            .ok()?;
        Some((mime, bytes))
    }
}

/// Capture and prepare one foreground-turn screen context. Never panics and
/// never leaves the temporary PNG behind. The caller decides whether to use
/// the result; capture failures are reported in [`ScreenContext::error`].
pub fn capture_for_turn(shared: &Shared, cfg: &Config) -> ScreenContext {
    capture_for_turn_inner(shared, cfg, None, true)
}

/// Like [`capture_for_turn`] but leaves the orb overlay visible in the shot.
pub fn capture_for_turn_no_hide(shared: &Shared, cfg: &Config) -> ScreenContext {
    capture_for_turn_inner(shared, cfg, None, false)
}

/// Like [`capture_for_turn`] but always encodes an image, regardless of the
/// HTTP profile's `vision` flag. Used by the Gemini Live brain, which is
/// multimodal natively; the HTTP profile's vision flag must not silently
/// downgrade Live turns to OCR text.
pub fn capture_for_live_turn(shared: &Shared, cfg: &Config) -> ScreenContext {
    capture_for_turn_inner(shared, cfg, Some(true), true)
}

/// Like [`capture_for_live_turn`] but leaves the orb overlay visible in the
/// shot. Used by the wake-trigger prefetch so the orb does not flicker.
pub fn capture_for_live_turn_no_hide(shared: &Shared, cfg: &Config) -> ScreenContext {
    capture_for_turn_inner(shared, cfg, Some(true), false)
}

fn capture_for_turn_inner(
    shared: &Shared,
    cfg: &Config,
    force_vision: Option<bool>,
    hide_overlay: bool,
) -> ScreenContext {
    let t0 = Instant::now();
    let mut ctx = ScreenContext::default();
    let vision =
        force_vision.unwrap_or_else(|| cfg.active_profile().map(|p| p.vision).unwrap_or(false));

    let (title, app_id) = layar::focused_window_title().unwrap_or_default();
    let info = layar::screen_info().ok();
    let cursor = crate::cursor::cursor_or_none();

    if let Some(info) = &info {
        ctx.logical = Some(info.logical);
        ctx.scale = info.scale;
    }
    let mut meta = String::new();
    if let Some(info) = &info {
        meta.push_str(&format!(
            "Layar {} (logis {}x{}, fisik {}x{}, skala {:.2})\n",
            info.output,
            info.logical[0],
            info.logical[1],
            info.physical[0],
            info.physical[1],
            info.scale
        ));
    }
    if !title.trim().is_empty() || !app_id.trim().is_empty() {
        meta.push_str(&format!(
            "Window aktif: {} (app: {})\n",
            if title.trim().is_empty() {
                "?"
            } else {
                title.trim()
            },
            if app_id.trim().is_empty() {
                "?"
            } else {
                app_id.trim()
            }
        ));
    }
    if let Some((x, y)) = cursor {
        meta.push_str(&format!("Posisi kursor: ({x:.0}, {y:.0})\n"));
    }
    ctx.text_context = meta;

    let path = screenshot_path();
    let captured = layar::capture_with(
        &path,
        false,
        if hide_overlay {
            Some(cfg.screen.hide_overlay_ms.clamp(150, 1500))
        } else {
            None
        },
        cfg.screen.include_pointer,
    );
    if let Err(e) = captured {
        ctx.error = Some(e);
        let _ = std::fs::remove_file(&path);
        ctx.capture_ms = t0.elapsed().as_millis() as u64;
        return ctx;
    }

    if vision {
        match encode_jpeg(&path, cfg.screen.max_width, cfg.screen.jpeg_quality) {
            Ok((bytes, dims)) => {
                ctx.image_size = Some(dims);
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                ctx.image_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
            }
            Err(e) => ctx.error = Some(format!("encode screenshot: {e}")),
        }
    } else if cfg.screen.ocr_fallback {
        if let Some(info) = info {
            match ocr_text(&path, info.logical) {
                Some(text) if !text.trim().is_empty() => {
                    ctx.used_ocr = true;
                    ctx.text_context
                        .push_str(&format!("Teks layar (OCR): {}\n", text.trim()));
                }
                _ => {
                    if !shared
                        .lock()
                        .map(|s| s.screen_fallback_notified)
                        .unwrap_or(false)
                    {
                        ctx.text_context.push_str(
                            "Teks layar tidak terbaca oleh OCR; hanya judul window yang tersedia.\n",
                        );
                    }
                }
            }
        }
    }

    let _ = std::fs::remove_file(&path);
    ctx.capture_ms = t0.elapsed().as_millis() as u64;
    ctx
}

fn screenshot_path() -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    layar::screenshot_dir().join(format!("turn-{}-{millis}.png", std::process::id()))
}

fn encode_jpeg(path: &Path, max_width: u32, quality: u8) -> Result<(Vec<u8>, (u32, u32)), String> {
    let img = image::open(path).map_err(|e| format!("buka screenshot: {e}"))?;
    let width = img.width();
    let max = max_width.clamp(320, 4096);
    let img = if width > max {
        let height = ((img.height() as f64) * (max as f64) / (width as f64)).round() as u32;
        img.resize_exact(max, height.max(1), FilterType::Lanczos3)
    } else {
        img
    };
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality.clamp(40, 95));
    let dims = (img.width(), img.height());
    encoder
        .encode_image(&img)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok((out, dims))
}

fn ocr_text(path: &Path, logical: [u32; 2]) -> Option<String> {
    for lang in ["eng+ind", "ind+eng", "eng"] {
        if let Ok(lines) = layar::ocr_image(path, logical, lang) {
            let text = lines
                .iter()
                .map(|l| l.text.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" | ");
            if !text.is_empty() {
                return Some(text.chars().take(3000).collect());
            }
        }
    }
    None
}

/// JSON fields for `logs/turn.jsonl` (no screenshot/OCR content).
pub fn log_fields(ctx: &ScreenContext) -> serde_json::Value {
    json!({
        "screen_attached": ctx.image_data_url.is_some(),
        "screen_ocr": ctx.used_ocr,
        "screen_capture_ms": ctx.capture_ms,
        "screen_error": ctx.error.clone().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_prefix_and_log_fields_are_content_free() {
        let ctx = ScreenContext {
            image_data_url: Some("data:image/jpeg;base64,AAAA".into()),
            text_context: "Window aktif: WhatsApp (app: whatsapp)\nPosisi kursor: (10, 20)\n"
                .into(),
            used_ocr: false,
            capture_ms: 77,
            error: None,
            image_size: Some((1280, 720)),
            logical: Some([1536, 864]),
            scale: 1.25,
            ..Default::default()
        };
        let p = ctx.prompt_prefix();
        assert!(p.contains("screenshot dilampirkan"));
        assert!(p.contains("1280x720px untuk layar logis 1536x864"));
        assert!(p.contains("x_logis = x_gambar x 1536/1280"));
        assert!(p.contains("y_logis = y_gambar x 864/720"));
        assert!(p.contains("Skala layar 1.25"));
        assert!(p.contains("Window aktif: WhatsApp"));
        assert!(p.contains("Jangan membaca/meringkas isi layar"));
        let log = log_fields(&ctx);
        assert_eq!(log["screen_attached"], true);
        assert_eq!(log["screen_capture_ms"], 77);
        assert!(log.get("image").is_none(), "log tidak boleh memuat gambar");
        assert!(log.to_string().find("AAAA").is_none());
    }

    #[test]
    fn image_bytes_decodes_the_data_url() {
        use base64::Engine as _;
        let raw = [10u8, 20, 30, 40];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        let ctx = ScreenContext {
            image_data_url: Some(format!("data:image/jpeg;base64,{b64}")),
            ..Default::default()
        };
        let (mime, bytes) = ctx.image_bytes().expect("image bytes");
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, raw.to_vec());
        // No image captured -> None (typed/voice Live turns degrade cleanly).
        assert!(ScreenContext::default().image_bytes().is_none());
    }

    #[test]
    fn encode_jpeg_downscales_screenshots() {
        let dir = std::env::temp_dir().join(format!(
            "xyrion-screen-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in.png");
        let img = image::RgbImage::from_fn(1600, 900, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 128])
        });
        img.save(&path).unwrap();
        let (bytes, dims) = encode_jpeg(&path, 1280, 80).expect("encode");
        assert_eq!(dims, (1280, 720));
        assert!(bytes.len() > 500, "jpeg terlalu kecil: {}", bytes.len());
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "harus JPEG");
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
