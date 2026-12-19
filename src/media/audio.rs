//! Audio decode (ffmpeg → PCM), waveform peaks, metadata, inline cpal player.
//!
//! # Pipeline
//!
//! * [`probe_file`] runs `ffprobe -print_format json -show_format -show_streams`
//!   and maps the first audio stream + container tags into [`AudioProbe`].
//! * [`decode_file`] runs `ffmpeg` and decodes the first audio stream to
//!   **48 000 Hz, stereo, interleaved `f32`** PCM (`-f f32le -ac 2 -ar 48000`)
//!   on a pipe, bounded by [`MAX_DECODE_SECS`] (10 minutes, see
//!   [`MAX_DECODE_SAMPLES`]) and [`super::AUDIO_MAX_BYTES`]. It then computes
//!   [`PEAK_BINS`] normalized waveform peaks and attaches metadata.
//! * [`AudioPlayer`] wraps a cpal output stream created on the UI thread from
//!   an [`AudioData`]. The cpal callback reads directly from the decoded
//!   buffer with linear-interpolation resampling and channel mapping, so
//!   [`AudioPlayer::new`] does not copy or resample the whole track on the UI
//!   thread. Position / pause / volume / seek state is shared through atomics
//!   plus a tiny control mutex (see [`AudioPlayer`] docs).
//!
//! # Data layout & ranges (contract for the UI)
//!
//! * `AudioData::samples` — **interleaved** `f32` PCM at `sample_rate` with
//!   `channels` channels: `[L0, R0, L1, R1, …]`. [`decode_file`] always
//!   produces `sample_rate = 48_000`, `channels = 2`; values are clamped to
//!   `-1.0..=1.0`. [`AudioPlayer`] also accepts arbitrary `channels >= 1` and
//!   `sample_rate >= 1` if a caller builds [`AudioData`] by hand.
//! * `AudioData::peaks` — up to [`PEAK_BINS`] (`1000`) values in `0.0..=1.0`,
//!   one per equal time slice of the mono mix `(L + R) / 2` (all channels
//!   averaged for > 2 channels). Peaks are normalized so the loudest bin is
//!   `1.0`; a silent clip yields all zeros. The vector is empty only when
//!   there are no samples (`samples` empty), and it is shorter than 1000 only
//!   for clips shorter than 1000 frames (one bin per frame).
//! * `AudioPlayer::set_volume(v)` — linear gain in **`0.0..=1.0`**, default
//!   [`DEFAULT_VOLUME`] (`0.8`). Values outside the range are clamped
//!   (`50.0` becomes `1.0`), so pass a fraction, **not** a 0–100 percentage.
//!   When `XYRION_MEDIA_SILENT=1` (test/silent mode) the default gain is
//!   `0.0` instead so a player constructed without an explicit
//!   [`AudioPlayer::set_volume`] call stays silent.
//! * `position()`, `duration()` and `seek(secs)` are in **seconds**.
//!
//! # Caps / graceful failures
//!
//! | Condition | Behaviour |
//! |---|---|
//! | `ffprobe` missing | [`probe_file`] returns an actionable [`MediaError`] telling the user to install ffmpeg / open externally. |
//! | `ffmpeg` missing | [`decode_file`] returns an actionable [`MediaError`] (same guidance). |
//! | source > [`super::AUDIO_MAX_BYTES`] (256 MB) | rejected before decoding. |
//! | duration > [`MAX_DECODE_SECS`] (10 min) | rejected from ffprobe metadata, and also enforced while streaming stdout (`MAX_DECODE_SAMPLES`), so a lying header cannot blow up memory. |
//! | no audio stream / corrupt / empty input | actionable error naming the file; empty decoded output is an error, never a panic. |
//! | no default output device / stream fails | [`AudioPlayer::new`] returns an actionable [`MediaError`]; the UI can offer "open external". |
//! | empty [`AudioData`] passed to [`AudioPlayer::new`] | `Err` (no device is touched). |
//!
//! Tests never play loud audio: helper tests are pure, ffmpeg fixture tests
//! generate short sine/FLAC fixtures under `/tmp/xyrion-media-audio-*`, and the
//! real-playback test only runs with `XYRION_TEST_AUDIO=1`, at volume `0.0`,
//! and skips itself when no output device or stream is available.

use super::{human_duration, sniff_magic, MediaError, AUDIO_MAX_BYTES};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

// ─────────────────────────────── limits / constants ─────────────────────────

/// Sample rate produced by [`decode_file`] (and expected by the player).
pub const DECODE_SAMPLE_RATE: u32 = 48_000;
/// Channel count produced by [`decode_file`] (interleaved stereo).
pub const DECODE_CHANNELS: u16 = 2;
/// Longest audio accepted by [`decode_file`]: 10 minutes (`600 s`).
///
/// At 48 kHz stereo f32 this is ~230 MB of PCM — deliberately bounded; longer
/// files get an actionable "open it in an external player" error.
pub const MAX_DECODE_SECS: f64 = 600.0;
/// Hard cap on decoded PCM samples (`MAX_DECODE_SECS` at 48 kHz stereo f32).
const MAX_DECODE_SAMPLES: usize =
    (MAX_DECODE_SECS as usize) * (DECODE_SAMPLE_RATE as usize) * (DECODE_CHANNELS as usize);
/// Number of waveform peak bins produced by [`decode_file`] / [`compute_peaks`].
pub const PEAK_BINS: usize = 1000;
/// Default linear playback gain (`0.0..=1.0`) used by [`AudioPlayer`].
pub const DEFAULT_VOLUME: f32 = 0.8;
/// Timeout for the short `ffprobe` metadata call.
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for the whole `ffmpeg` decode (a 10-minute file decodes in a few
/// seconds; this only trips on hung/corrupt inputs).
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum number of device channels rendered per frame before extra channels
/// are simply filled with silence. (Real devices use 1, 2, 4, 6 or 8.)
const MAX_RENDER_CHANNELS: usize = 8;

// ─────────────────────────────── types ──────────────────────────────────────

/// Metadata returned by [`probe_file`] (cheap ffprobe call, no full decode).
#[derive(Clone, Debug, Default)]
pub struct AudioProbe {
    /// Human readable container/codec label, e.g. `"MP3"`, `"WAV"`, `"FLAC"`,
    /// `"OGG"`, `"OPUS"`, `"M4A"`, `"AAC"`, `"AIFF"`, `"WMA"`, `"AMR"`.
    pub format: String,
    /// MIME type for the detected format, e.g. `"audio/mpeg"`.
    pub mime: String,
    /// Duration in seconds when the container/stream reports one (`None` for
    /// streams with unknown/zero length, e.g. a headerless stream).
    pub duration_s: Option<f64>,
    /// `title` tag (stream tags take precedence over container tags, keys are
    /// matched case-insensitively); trimmed, empty becomes `None`.
    pub title: Option<String>,
    /// `artist` tag, same lookup rules as `title`.
    pub artist: Option<String>,
    /// Sample rate of the first audio stream, in Hz.
    pub sample_rate: Option<u32>,
    /// Channel count of the first audio stream.
    pub channels: Option<u16>,
}

/// Fully decoded audio plus waveform peaks and metadata, returned by
/// [`decode_file`] and consumed by [`AudioPlayer::new`].
///
/// See the module docs for the exact layout: `samples` is **interleaved**
/// `[L0, R0, L1, R1, …]` f32 PCM at `sample_rate` / `channels` (48 kHz stereo
/// from [`decode_file`]), clamped to `-1.0..=1.0`.
#[derive(Clone, Debug)]
pub struct AudioData {
    /// Interleaved PCM samples: `samples[frame * channels + ch]`, each in
    /// `-1.0..=1.0`. `samples.len() == frames * channels`.
    pub samples: Vec<f32>,
    /// Sample rate of `samples`, in Hz (`48_000` from [`decode_file`]).
    pub sample_rate: u32,
    /// Number of interleaved channels (`2` from [`decode_file`]).
    pub channels: u16,
    /// Playback duration in seconds (`frames / sample_rate`).
    pub duration_s: f64,
    /// Normalized waveform peaks (`0.0..=1.0`, up to [`PEAK_BINS`]), computed
    /// from the mono mix; see [`compute_peaks`].
    pub peaks: Vec<f32>,
    /// Human readable format label, e.g. `"MP3"`.
    pub format: String,
    /// MIME type, e.g. `"audio/mpeg"`.
    pub mime: String,
    /// `title` tag, if any.
    pub title: Option<String>,
    /// `artist` tag, if any.
    pub artist: Option<String>,
}

// ─────────────────────────────── public helpers ─────────────────────────────

/// True when an `ffmpeg` binary can be found (PATH or `XYRION_FFMPEG`).
///
/// [`decode_file`] needs it; the UI can use this to decide whether to show the
/// "install ffmpeg" hint before attempting a decode.
pub fn ffmpeg_available() -> bool {
    find_tool("ffmpeg").is_some()
}

/// True when an `ffprobe` binary can be found (PATH or `XYRION_FFPROBE`).
pub fn ffprobe_available() -> bool {
    find_tool("ffprobe").is_some()
}

/// True when cpal reports a default output device. Note that a device may
/// still fail to open (busy/denied); [`AudioPlayer::new`] handles that.
pub fn output_device_available() -> bool {
    cpal::default_host().default_output_device().is_some()
}

/// Format a playback position/duration as `m:ss` (or `h:mm:ss` for ≥ 1 hour).
///
/// Thin alias of [`super::human_duration`] kept here so the audio player and
/// its tests share one formatter: `0:00`, `0:05`, `1:01`, `1:01:01`.
/// Non-finite or negative inputs render as `"0:00"`.
pub fn format_time(secs: f64) -> String {
    human_duration(secs)
}

/// Clamp a PCM sample to `-1.0..=1.0`; `NaN` becomes `0.0` and infinities
/// saturate. Used when converting ffmpeg output and when writing to the device.
pub fn clamp_sample(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-1.0, 1.0)
    }
}

/// Clamp a linear volume to `0.0..=1.0`; `NaN` becomes `0.0` and infinities
/// saturate. See the module docs: the player API uses **fractions**, not 0–100.
pub fn clamp_volume(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// Convert an `f32` sample (`-1.0..=1.0`) to a device sample type `T`
/// (`f32`, `i16`, `u16`, `i32`, …) using cpal's `FromSample` conversions after
/// clamping. Out-of-range / non-finite inputs never reach `FromSample`'s
/// undefined range (`dasp_sample` expects `-1.0 <= v < 1.0`).
pub fn to_device_sample<T>(value: f32) -> T
where
    T: SizedSample + FromSample<f32>,
{
    T::from_sample(clamp_sample(value))
}

/// Compute normalized waveform peaks from interleaved PCM.
///
/// * `samples` — interleaved `f32`, `channels` channels per frame.
/// * `channels` — channel count (`0` is treated as `1`); a trailing partial
///   frame is ignored.
/// * `bins` — desired bin count; the result has `min(bins, frames)` entries
///   (so at most `bins`, and at most one bin per frame for very short clips).
///
/// Each bin's raw value is the maximum `|mono|` of its time slice, where
/// `mono = (sum of all channels) / channels` (so stereo is `(L + R) / 2`).
/// Non-finite samples are ignored. The whole vector is then divided by the
/// largest bin so the loudest bin is exactly `1.0`; an all-silent clip returns
/// all zeros. Every returned value is finite and within `0.0..=1.0`.
pub fn compute_peaks(samples: &[f32], channels: u16, bins: usize) -> Vec<f32> {
    let ch = channels.max(1) as usize;
    let frames = samples.len() / ch;
    if frames == 0 || bins == 0 {
        return Vec::new();
    }
    // Never emit more bins than frames: a 100-frame clip gets 100 bins, a
    // 1-frame clip gets 1 bin, real audio (>= 1000 frames = 20 ms) gets `bins`.
    let bins = bins.min(frames);
    let mut peaks = vec![0.0f32; bins];
    for (b, slot) in peaks.iter_mut().enumerate() {
        let start = b * frames / bins;
        let end = (((b + 1) * frames) / bins).min(frames);
        let mut peak = 0.0f32;
        for f in start..end {
            let base = f * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                let v = samples[base + c];
                if v.is_finite() {
                    sum += v;
                }
            }
            let mono = (sum / ch as f32).abs();
            if mono.is_finite() && mono > peak {
                peak = mono;
            }
        }
        *slot = peak;
    }
    let max = peaks.iter().copied().fold(0.0f32, f32::max);
    if max > 0.0 && max.is_finite() {
        for p in peaks.iter_mut() {
            *p = if p.is_finite() {
                (*p / max).clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
    }
    peaks
}

/// Linearly interpolate one source channel at a fractional frame position.
///
/// * `samples` — interleaved PCM; `channels` channels per frame.
/// * `ch` — channel index (`ch >= channels` is clamped to the last channel).
/// * `pos_frames` — position in source frames (`0.0` is the first frame).
///
/// Returns `0.0` before the start, at/after the end, for non-finite positions,
/// or for a non-finite result. Within the last frame interval the last frame
/// is held (`b = a`, edge hold), so a constant signal resamples to a constant.
/// This is the core of the linear resampler used by [`AudioPlayer`] and
/// [`resample_linear`].
pub fn interp_channel(samples: &[f32], channels: u16, ch: usize, pos_frames: f64) -> f32 {
    let chn = channels.max(1) as usize;
    let frames = samples.len() / chn;
    if frames == 0 || !pos_frames.is_finite() || pos_frames < 0.0 {
        return 0.0;
    }
    let ch = ch.min(chn - 1);
    let i = pos_frames.floor() as usize;
    if i >= frames {
        return 0.0;
    }
    let frac = (pos_frames - i as f64) as f32;
    let a = samples[i * chn + ch];
    let b = if i + 1 < frames {
        samples[(i + 1) * chn + ch]
    } else {
        a
    };
    let v = a + (b - a) * frac;
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Render one output frame into `out` from interleaved `samples` at fractional
/// source-frame position `src_pos`, applying linear interpolation, channel
/// mapping and `volume` (`0.0..=1.0`).
///
/// Writes `min(dst_channels, out.len())` values; values beyond `dst_channels`
/// are left untouched. Mapping:
///
/// * `dst_channels == 1`: mono mix (average of all source channels).
/// * `dst_channels >= 2`: `out[0]` = source channel 0 (left), `out[1]` =
///   source channel 1 (right) — duplicated from channel 0 when the source is
///   mono — and any further channels are filled with `0.0`.
///
/// All written values are clamped to `-1.0..=1.0` (non-finite → `0.0`).
pub fn write_output_frame(
    samples: &[f32],
    src_channels: u16,
    src_pos: f64,
    dst_channels: usize,
    volume: f32,
    out: &mut [f32],
) {
    if dst_channels == 0 || out.is_empty() {
        return;
    }
    let src_ch = src_channels.max(1) as usize;
    let vol = clamp_volume(volume);
    if dst_channels == 1 {
        let mut sum = 0.0f32;
        for c in 0..src_ch {
            sum += interp_channel(samples, src_channels, c, src_pos);
        }
        out[0] = clamp_sample((sum / src_ch as f32) * vol);
        return;
    }
    let left = interp_channel(samples, src_channels, 0, src_pos);
    let right = if src_ch >= 2 {
        interp_channel(samples, src_channels, 1, src_pos)
    } else {
        left
    };
    out[0] = clamp_sample(left * vol);
    if out.len() >= 2 {
        out[1] = clamp_sample(right * vol);
    }
    for slot in out.iter_mut().take(dst_channels).skip(2) {
        *slot = 0.0;
    }
}

/// Offline/batch linear resampler over a whole buffer — the same math the
/// player performs per cpal block (`write_output_frame` + linear
/// interpolation), exposed as a pure helper for tests, waveform pre-rendering
/// or export.
///
/// Output length is `round(src_frames * dst_rate / src_rate)` frames (at least
/// one frame for non-empty input), so the duration is preserved. Volume is
/// clamped like everywhere else. Zero rates/channels or empty input return an
/// empty `Vec`.
pub fn resample_linear(
    samples: &[f32],
    src_channels: u16,
    src_rate: u32,
    dst_channels: u16,
    dst_rate: u32,
    volume: f32,
) -> Vec<f32> {
    let src_ch = src_channels as usize;
    let dst_ch = dst_channels as usize;
    if src_ch == 0 || dst_ch == 0 || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    let frames = samples.len() / src_ch;
    if frames == 0 {
        return Vec::new();
    }
    let out_frames = if src_rate == dst_rate {
        frames
    } else {
        ((frames as f64) * dst_rate as f64 / src_rate as f64)
            .round()
            .max(1.0) as usize
    };
    let step = src_rate as f64 / dst_rate as f64;
    let mut out = vec![0.0f32; out_frames * dst_ch];
    for (i, frame) in out.chunks_mut(dst_ch).enumerate() {
        let pos = i as f64 * step;
        write_output_frame(samples, src_channels, pos, dst_ch, volume, frame);
    }
    out
}

// ─────────────────────────────── tool discovery ─────────────────────────────

/// Find an external binary (`ffmpeg` / `ffprobe`).
///
/// Resolution order:
/// 1. `XYRION_FFMPEG` / `XYRION_FFPROBE` (if set and non-empty, it is
///    authoritative: a non-executable override reports the tool as missing —
///    this also lets tests simulate a missing binary without touching PATH);
/// 2. each `PATH` entry;
/// 3. a few standard locations (`/usr/bin`, `/usr/local/bin`, …) so a minimal
///    PATH in a GUI-launched app does not hide an installed ffmpeg.
fn find_tool(name: &str) -> Option<PathBuf> {
    let env_key = format!("XYRION_{}", name.to_ascii_uppercase());
    if let Some(val) = std::env::var_os(&env_key) {
        let raw = val.to_string_lossy();
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            return is_executable(&candidate).then_some(candidate);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in [
        "/usr/bin",
        "/usr/local/bin",
        "/bin",
        "/usr/local/sbin",
        "/snap/bin",
    ] {
        let candidate = Path::new(dir).join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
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

// ─────────────────────────────── process helpers ────────────────────────────

/// Output of a short captured command (`ffprobe`).
struct Captured {
    stdout: Vec<u8>,
    stderr: String,
    success: bool,
    timed_out: bool,
    code: Option<i32>,
}

/// Run `program args...` with null stdin, capturing stdout/stderr, killing it
/// after `timeout`. Stdout/stderr are drained on helper threads so the child
/// can never deadlock on a full pipe.
fn run_capture(program: &Path, args: &[&OsStr], timeout: Duration) -> Result<Captured, MediaError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| MediaError::new(format!("Could not start {}: {e}", program.display())))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let (status, timed_out) = wait_with_timeout(&mut child, timeout);
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(Captured {
        stdout,
        stderr,
        success: status.map(|s| s.success()).unwrap_or(false),
        timed_out,
        code: status.and_then(|s| s.code()),
    })
}

/// Wait for `child` up to `timeout`; on expiry kill it and reap it. Returns
/// the exit status (if known) and whether the timeout fired.
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> (Option<ExitStatus>, bool) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (Some(status), false),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let status = child.wait().ok();
                    return (status, true);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let status = child.wait().ok();
                return (status, false);
            }
        }
    }
}

// ─────────────────────────────── format / tag mapping ───────────────────────

/// File name for error messages (falls back to the whole path).
fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Validate that `path` is a readable regular file and return a canonical
/// absolute path (so a file whose name starts with `-` is never mistaken for
/// an ffmpeg/ffprobe option and relative paths work from any cwd).
fn prepare_path(path: &Path) -> Result<PathBuf, MediaError> {
    if path.as_os_str().is_empty() {
        return Err(MediaError::new("No audio file path given."));
    }
    let display = path.display();
    let meta = fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => MediaError::new(format!("File not found: {display}")),
        std::io::ErrorKind::PermissionDenied => {
            MediaError::new(format!("Permission denied reading audio file: {display}"))
        }
        _ => MediaError::new(format!("Cannot read audio file '{display}': {e}")),
    })?;
    if !meta.is_file() {
        return Err(MediaError::new(format!(
            "Not a regular file: {display} (audio preview needs a file)"
        )));
    }
    Ok(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Map ffprobe's `format_name` / `codec_name` (and extension / `major_brand`)
/// to a human-readable format label and MIME type.
///
/// Labels match the names used by `media::sniff_magic` / the extension table
/// (`MP3`, `WAV`, `OGG`, `OPUS`, `FLAC`, `M4A`, `AAC`, …) so the viewer's
/// mismatch note ("Extension .mp3, but the content is …") stays consistent.
fn format_from_ffprobe(
    format_name: &str,
    codec: &str,
    ext: Option<&str>,
    major_brand: Option<&str>,
) -> (String, String) {
    let lower = format_name.trim().to_ascii_lowercase();
    let codec = codec.trim().to_ascii_lowercase();
    let ext = ext.map(|e| e.trim_start_matches('.').to_ascii_lowercase());
    let brand = major_brand.unwrap_or_default().trim().to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let has = |name: &str| tokens.iter().any(|t| *t == name);

    // MP3 (raw MPEG audio or MP3 in another container).
    if has("mp3") || codec == "mp3" {
        return ("MP3".into(), "audio/mpeg".into());
    }
    // MP4 / M4A family: `mov,mp4,m4a,3gp,3g2,mj2`.
    if has("mp4") || has("mov") || has("m4a") || has("3gp") || has("3g2") || has("mj2") {
        let is_m4a = ext.as_deref() == Some("m4a")
            || brand.starts_with("m4a")
            || brand.starts_with("m4b")
            || (ext.is_none() && matches!(codec.as_str(), "aac" | "alac"));
        return if is_m4a {
            ("M4A".into(), "audio/mp4".into())
        } else {
            ("MP4".into(), "audio/mp4".into())
        };
    }
    if has("wav") || has("w64") || has("rf64") {
        return ("WAV".into(), "audio/wav".into());
    }
    if has("flac") {
        return ("FLAC".into(), "audio/flac".into());
    }
    if has("ogg") {
        return if codec == "opus" {
            ("OPUS".into(), "audio/ogg".into())
        } else {
            ("OGG".into(), "audio/ogg".into())
        };
    }
    if has("aac") {
        return ("AAC".into(), "audio/aac".into());
    }
    if has("aiff") || has("aif") {
        return ("AIFF".into(), "audio/aiff".into());
    }
    if has("asf") {
        return ("WMA".into(), "audio/x-ms-wma".into());
    }
    if has("amr") {
        return ("AMR".into(), "audio/amr".into());
    }
    if has("matroska") || has("webm") {
        // ffprobe reports `matroska,webm` for both containers, so the extension
        // (or an explicit bare `webm` token) distinguishes WebM from MKA.
        let is_webm = ext.as_deref() == Some("webm") || (tokens.len() == 1 && has("webm"));
        return if is_webm {
            ("WebM".into(), "audio/webm".into())
        } else {
            ("MKA".into(), "audio/x-matroska".into())
        };
    }
    // Unknown container: fall back to the codec name (or first container token).
    let label = if !codec.is_empty() {
        codec.as_str()
    } else {
        tokens.first().copied().unwrap_or("")
    };
    if label.is_empty() {
        return (String::new(), String::new());
    }
    let upper = label.to_ascii_uppercase();
    let mime = if label.starts_with("pcm_") || label.ends_with("le") || label.ends_with("be") {
        "audio/pcm".to_string()
    } else {
        format!("audio/x-{label}")
    };
    (upper, mime)
}

/// Best-effort format/MIME when `ffprobe` is unavailable: sniff the file head
/// with `media::sniff_magic`, then fall back to the file extension.
fn format_from_path_fallback(path: &Path) -> (String, String) {
    if let Ok(mut f) = fs::File::open(path) {
        let mut head = [0u8; 64];
        if let Ok(n) = f.read(&mut head) {
            let (_, fmt, mime) = sniff_magic(&head[..n]);
            if !fmt.is_empty() {
                return (fmt.to_string(), mime.to_string());
            }
        }
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp3" => ("MP3".into(), "audio/mpeg".into()),
        "wav" => ("WAV".into(), "audio/wav".into()),
        "ogg" | "oga" => ("OGG".into(), "audio/ogg".into()),
        "opus" => ("OPUS".into(), "audio/ogg".into()),
        "flac" => ("FLAC".into(), "audio/flac".into()),
        "m4a" => ("M4A".into(), "audio/mp4".into()),
        "aac" => ("AAC".into(), "audio/aac".into()),
        "aiff" | "aif" => ("AIFF".into(), "audio/aiff".into()),
        "wma" => ("WMA".into(), "audio/x-ms-wma".into()),
        "amr" => ("AMR".into(), "audio/amr".into()),
        _ => ("Audio".into(), "audio/unknown".into()),
    }
}

/// Parse a `serde_json::Value` ffprobe number that may be encoded as a number
/// or a string (`"duration": "12.5"`).
fn json_f64(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    s.parse::<f64>().ok()
}

/// Parse an ffprobe integer (number or numeric string).
fn json_u32(v: &Value) -> Option<u32> {
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok();
    }
    if let Some(n) = v.as_f64() {
        if n.is_finite() && n >= 0.0 && n <= u32::MAX as f64 {
            return Some(n as u32);
        }
    }
    let s = v.as_str()?.trim();
    s.parse::<u32>().ok()
}

/// Case-insensitive tag lookup on a stream/format object's `tags` map.
fn tag(obj: Option<&Value>, key: &str) -> Option<String> {
    let tags = obj?.get("tags")?.as_object()?;
    let wanted = key.to_ascii_lowercase();
    for (k, v) in tags {
        if k.to_ascii_lowercase() == wanted {
            if let Some(s) = v.as_str() {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

// ─────────────────────────────── probing ────────────────────────────────────

/// Parse the JSON document produced by
/// `ffprobe -print_format json -show_format -show_streams` into an
/// [`AudioProbe`] for the first audio stream. Pure (no process/IO), so it is
/// unit-tested directly with canned JSON.
fn probe_from_json(root: &Value, path: &Path) -> Result<AudioProbe, MediaError> {
    let display = display_name(path);
    let audio = root
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| {
            streams
                .iter()
                .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
        });
    let Some(audio) = audio else {
        return Err(MediaError::new(format!(
            "No audio stream found in '{display}'."
        )));
    };
    let format = root.get("format");
    let codec = audio
        .get("codec_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let format_name = format
        .and_then(|f| f.get("format_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let major_brand = tag(format, "major_brand");
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let (fmt, mime) =
        format_from_ffprobe(format_name, codec, ext.as_deref(), major_brand.as_deref());
    let duration_s = format
        .and_then(|f| f.get("duration"))
        .and_then(json_f64)
        .or_else(|| audio.get("duration").and_then(json_f64))
        .filter(|d| d.is_finite() && *d > 0.0);
    let sample_rate = audio.get("sample_rate").and_then(json_u32);
    let channels = audio
        .get("channels")
        .and_then(json_u32)
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| *c > 0);
    let title = tag(Some(audio), "title").or_else(|| tag(format, "title"));
    let artist = tag(Some(audio), "artist").or_else(|| tag(format, "artist"));
    Ok(AudioProbe {
        format: fmt,
        mime,
        duration_s,
        title,
        artist,
        sample_rate,
        channels,
    })
}

/// Probe an audio file with `ffprobe` (JSON) without decoding it.
///
/// Returns metadata for the first audio stream: format/MIME, duration, tags
/// (`title` / `artist`, case-insensitive; stream tags win over container
/// tags), sample rate and channel count.
///
/// # Errors
/// * missing file / directory → `File not found` / `Not a regular file`;
/// * `ffprobe` not installed / not executable → actionable message telling
///   the user to install ffmpeg or open the file externally;
/// * unreadable/corrupt input or no audio stream → actionable message naming
///   the file. Never panics.
pub fn probe_file(path: &Path) -> Result<AudioProbe, MediaError> {
    probe_file_with(path, find_tool("ffprobe").as_deref())
}

/// Testable core of [`probe_file`] with an injected `ffprobe` path (`None`
/// simulates ffprobe missing).
fn probe_file_with(path: &Path, ffprobe: Option<&Path>) -> Result<AudioProbe, MediaError> {
    let display = display_name(path);
    let path = prepare_path(path)?;
    let ffprobe = ffprobe.ok_or_else(|| {
        MediaError::new(format!(
            "ffprobe (part of ffmpeg) was not found — cannot inspect audio metadata for '{display}'. \
             Install ffmpeg (e.g. `sudo apt install ffmpeg`) or open the file in an external player."
        ))
    })?;
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("-v"),
        OsStr::new("error"),
        OsStr::new("-print_format"),
        OsStr::new("json"),
        OsStr::new("-show_format"),
        OsStr::new("-show_streams"),
    ];
    args.push(path.as_os_str());
    let out = run_capture(ffprobe, &args, FFPROBE_TIMEOUT)?;
    if out.timed_out {
        return Err(MediaError::new(format!(
            "ffprobe timed out while reading '{display}'. The file may be corrupt or on a slow device; open it in an external player instead."
        )));
    }
    if !out.success {
        let summary = summarize_stderr(&out.stderr);
        let reason = if summary.is_empty() {
            match out.code {
                Some(code) => format!("ffprobe could not inspect '{display}' (exit code {code})"),
                None => format!("ffprobe could not inspect '{display}'"),
            }
        } else {
            format!("Could not inspect audio '{display}': {summary}")
        };
        return Err(MediaError::new(format!(
            "{reason}. The file may be corrupt or not an audio file."
        )));
    }
    let root: Value = serde_json::from_slice(&out.stdout).map_err(|e| {
        MediaError::new(format!(
            "ffprobe returned unreadable metadata for '{display}': {e}"
        ))
    })?;
    probe_from_json(&root, &path)
}

/// First meaningful line of ffmpeg/ffprobe stderr, with `[component @ 0x…]`
/// prefixes stripped and capped at 240 chars (private helper, unit-tested).
fn summarize_stderr(stderr: &str) -> String {
    for raw in stderr.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if let Some(idx) = line.find("] ") {
                line = line[idx + 2..].trim();
            } else if line.ends_with(']') {
                continue;
            }
        }
        if line.is_empty()
            || line.starts_with("To ignore this")
            || line.starts_with("Failed to set value")
            || line.starts_with("Error opening input files")
        {
            continue;
        }
        let mut out: String = line.chars().take(240).collect();
        if line.chars().count() > 240 {
            out.push('…');
        }
        return out;
    }
    String::new()
}

// ─────────────────────────────── decoding ───────────────────────────────────

/// Actionable error for audio that exceeds [`MAX_DECODE_SECS`].
fn too_long_error(display: &str, duration_s: Option<f64>) -> MediaError {
    let limit = human_duration(MAX_DECODE_SECS);
    match duration_s {
        Some(d) if d.is_finite() && d > 0.0 => MediaError::new(format!(
            "Audio is too long to preview ({}, limit {}): '{display}'. Open it in an external player instead.",
            human_duration(d.ceil()),
            limit
        )),
        _ => MediaError::new(format!(
            "Audio is too long to preview (limit {}): '{display}'. Open it in an external player instead.",
            limit
        )),
    }
}

/// Append one decoded sample, growing the buffer geometrically but **capped
/// at [`MAX_DECODE_SAMPLES`]** so a file whose metadata lied about its
/// duration can never make `Vec` double past the 10-minute memory bound.
/// Returns `false` when the cap is already reached (caller treats as
/// "too long").
fn push_sample_capped(samples: &mut Vec<f32>, value: f32) -> bool {
    if samples.len() >= MAX_DECODE_SAMPLES {
        return false;
    }
    if samples.len() == samples.capacity() {
        // Double the capacity, but never reserve beyond the hard cap. Start
        // with at least 10 s of headroom when the metadata gave no estimate.
        let next = samples
            .capacity()
            .saturating_mul(2)
            .max(
                samples
                    .len()
                    .saturating_add(DECODE_SAMPLE_RATE as usize * 10),
            )
            .min(MAX_DECODE_SAMPLES);
        if next > samples.len() {
            samples.reserve_exact(next - samples.len());
        }
    }
    samples.push(value);
    true
}

/// Build the error returned when `ffmpeg` produced no PCM. Pure, so the
/// wording is unit-tested without spawning anything.
fn decode_failure(
    display: &str,
    stderr: &str,
    success: bool,
    exit_code: Option<i32>,
) -> MediaError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("matches no streams")
        || lower.contains("does not contain any stream")
        || lower.contains("no audio stream")
    {
        return MediaError::new(format!("No audio stream found in '{display}'."));
    }
    let summary = summarize_stderr(stderr);
    if !summary.is_empty() {
        return MediaError::new(format!("Could not decode audio '{display}': {summary}"));
    }
    if success {
        return MediaError::new(format!(
            "Audio file contains no playable audio: '{display}'."
        ));
    }
    match exit_code {
        Some(code) => MediaError::new(format!(
            "Could not decode audio '{display}': ffmpeg exited with code {code}. The file may be corrupt or not an audio file."
        )),
        None => MediaError::new(format!(
            "Could not decode audio '{display}'. The file may be corrupt or not an audio file."
        )),
    }
}

/// Decode an audio file to PCM (48 kHz, stereo, interleaved f32), compute
/// waveform peaks and attach metadata.
///
/// Thin wrapper around `ffmpeg`:
///
/// ```text
/// ffmpeg -v error -nostdin -hide_banner -i <path> -map 0:a:0 -vn -sn -dn \
///        -f f32le -ac 2 -ar 48000 -
/// ```
///
/// The PCM stdout pipe is consumed incrementally (64 KiB chunks) and converted
/// as it arrives, so memory stays bounded by the 10-minute cap
/// ([`MAX_DECODE_SECS`] / [`MAX_DECODE_SAMPLES`]). The output
/// [`AudioData::samples`] is interleaved `[L0, R0, L1, R1, …]` at
/// [`DECODE_SAMPLE_RATE`] with [`DECODE_CHANNELS`] channels, clamped to
/// `-1.0..=1.0`; `peaks` come from [`compute_peaks`] with [`PEAK_BINS`] bins.
///
/// Metadata (`format`, `mime`, `title`, `artist`) comes from [`probe_file`]
/// when `ffprobe` is available, otherwise from magic bytes / the extension
/// (tags are `None`) — decoding still works with `ffmpeg` alone.
///
/// # Errors
/// * missing `ffmpeg` → actionable "ffmpeg was not found … install / open
///   externally" error;
/// * too long (> 10 min, detected from metadata or while streaming) →
///   actionable "too long" error suggesting an external player;
/// * no audio stream / corrupt input / empty audio → actionable error;
/// * timeout → actionable error.
///
/// A partial decode (ffmpeg exits non-zero after producing PCM, e.g. a
/// truncated tail) is still returned when at least some samples were decoded;
/// an empty result is always an error. Never panics.
pub fn decode_file(path: &Path) -> Result<AudioData, MediaError> {
    decode_file_with(path, find_tool("ffmpeg").as_deref())
}

/// Testable core of [`decode_file`] with an injected `ffmpeg` path (`None`
/// simulates ffmpeg missing).
fn decode_file_with(path: &Path, ffmpeg: Option<&Path>) -> Result<AudioData, MediaError> {
    let path = prepare_path(path)?;
    let display = display_name(&path);

    // Input size guard, consistent with `AUDIO_MAX_BYTES` in `media::mod`.
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size > AUDIO_MAX_BYTES {
        return Err(MediaError::new(format!(
            "Audio file is too large to preview ({:.0} MB; limit {} MB): '{display}'. Open it in an external player instead.",
            size as f64 / 1_048_576.0,
            AUDIO_MAX_BYTES / 1_048_576,
            display = display
        )));
    }

    // Probe first for metadata and a fast too-long rejection. A probe failure
    // (e.g. ffprobe missing) must not block decoding.
    let probe = probe_file(&path).ok();
    if let Some(p) = &probe {
        if let Some(d) = p.duration_s {
            if d > MAX_DECODE_SECS + 0.05 {
                return Err(too_long_error(&display, Some(d)));
            }
        }
    }

    let ffmpeg = ffmpeg.ok_or_else(|| {
        MediaError::new(format!(
            "ffmpeg was not found — cannot decode audio for '{display}'. \
             Install ffmpeg (e.g. `sudo apt install ffmpeg`) or open the file in an external player."
        ))
    })?;

    let mut command = Command::new(ffmpeg);
    command
        .arg("-v")
        .arg("error")
        .arg("-nostdin")
        .arg("-hide_banner")
        .arg("-i")
        .arg(&path)
        .arg("-map")
        .arg("0:a:0")
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-f")
        .arg("f32le")
        .arg("-ac")
        .arg("2")
        .arg("-ar")
        .arg("48000")
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        MediaError::new(format!("Could not start ffmpeg to decode '{display}': {e}"))
    })?;

    // Drain stderr on a helper thread (so the child never blocks on a full
    // pipe) and forward stdout chunks over a bounded channel.
    let Some(mut stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(MediaError::new(format!(
            "Could not capture ffmpeg output while decoding '{display}'."
        )));
    };
    let (chunk_tx, chunk_rx) = mpsc::sync_channel::<Vec<u8>>(16);
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdout_pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if chunk_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let stderr_pipe = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    // Pre-size from metadata when known (avoids reallocating a 200+ MB vector),
    // capped hard at the 10-minute limit. Without metadata, start with 10 s of
    // headroom and grow via `push_sample_capped` (capped geometric growth).
    let expected_samples = probe
        .as_ref()
        .and_then(|p| p.duration_s)
        .map(|d| {
            let est = (d * DECODE_SAMPLE_RATE as f64 * DECODE_CHANNELS as f64).ceil();
            if est.is_finite() && est > 0.0 {
                (est as usize).min(MAX_DECODE_SAMPLES)
            } else {
                0
            }
        })
        .unwrap_or(0);
    let initial_capacity = if expected_samples > 0 {
        expected_samples
    } else {
        DECODE_SAMPLE_RATE as usize * 10
    };
    let mut samples: Vec<f32> = Vec::with_capacity(initial_capacity);

    let deadline = Instant::now() + FFMPEG_TIMEOUT;
    let mut pending: Vec<u8> = Vec::with_capacity(64 * 1024 + 4);
    let mut timed_out = false;
    let mut too_long = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        match chunk_rx.recv_timeout(remaining) {
            Ok(chunk) => {
                pending.extend_from_slice(&chunk);
                let complete = pending.len() / 4 * 4;
                let mut hit_cap = false;
                for bytes in pending[..complete].chunks_exact(4) {
                    let raw = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    if !push_sample_capped(&mut samples, clamp_sample(raw)) {
                        hit_cap = true;
                        break;
                    }
                }
                if hit_cap {
                    too_long = true;
                    break;
                }
                // Keep any trailing 0–3 bytes for the next chunk.
                pending.drain(..complete);
            }
            Err(RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Tear down: kill on early exit, reap, then join the pipe threads. Dropping
    // the receiver unblocks the reader if it is waiting on a full channel.
    if timed_out || too_long {
        let _ = child.kill();
    }
    let reap_timeout = if timed_out || too_long {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(10)
    };
    let (status, _) = wait_with_timeout(&mut child, reap_timeout);
    drop(chunk_rx);
    let _ = reader.join();
    let stderr_text = stderr_thread.join().unwrap_or_default();

    if timed_out {
        return Err(MediaError::new(format!(
            "Audio decode timed out after {} s for '{display}'. The file may be corrupt or extremely slow to decode; open it in an external player instead.",
            FFMPEG_TIMEOUT.as_secs()
        )));
    }
    if too_long {
        return Err(too_long_error(&display, None));
    }

    // Drop a trailing half-sample (odd byte count is not possible; an odd
    // number of f32 samples is a partial stereo frame) so the buffer always
    // contains whole interleaved frames.
    if samples.len() % DECODE_CHANNELS as usize != 0 {
        samples.pop();
    }
    if samples.is_empty() {
        let success = status.map(|s| s.success()).unwrap_or(false);
        return Err(decode_failure(
            &display,
            &stderr_text,
            success,
            status.and_then(|s| s.code()),
        ));
    }

    let (mut format, mut mime, title, artist) = match probe {
        Some(p) => (p.format, p.mime, p.title, p.artist),
        None => {
            let (f, m) = format_from_path_fallback(&path);
            (f, m, None, None)
        }
    };
    if format.is_empty() || mime.is_empty() {
        let (f, m) = format_from_path_fallback(&path);
        if format.is_empty() {
            format = f;
        }
        if mime.is_empty() {
            mime = m;
        }
    }

    let frames = samples.len() / DECODE_CHANNELS as usize;
    let duration_s = frames as f64 / DECODE_SAMPLE_RATE as f64;
    let peaks = compute_peaks(&samples, DECODE_CHANNELS, PEAK_BINS);
    Ok(AudioData {
        samples,
        sample_rate: DECODE_SAMPLE_RATE,
        channels: DECODE_CHANNELS,
        duration_s,
        peaks,
        format,
        mime,
        title,
        artist,
    })
}

// ─────────────────────────────── player ─────────────────────────────────────

/// Mutable player control state. Guarded by `PlaybackShared::control` so the
/// UI methods and the cpal callback's end-of-stream transition serialize
/// cleanly (no lost seeks / stale "finished" flags). `epoch` is bumped whenever
/// a UI call repositions or restarts playback; a callback block only writes
/// the position / finish state when the epoch it started with is still current.
#[derive(Default)]
struct Control {
    playing: bool,
    paused: bool,
    finished: bool,
    epoch: u64,
}

/// State shared between [`AudioPlayer`] (UI thread) and the cpal output
/// callback (audio thread). Position, volume and the mirror flags are atomics
/// so [`AudioPlayer::position`], [`AudioPlayer::is_playing`],
/// [`AudioPlayer::is_finished`] and [`AudioPlayer::is_paused`] are lock-free;
/// the tiny `control` mutex only serialises state transitions.
struct PlaybackShared {
    /// Interleaved source PCM (stereo, 48 kHz from `decode_file`).
    samples: Vec<f32>,
    src_channels: u16,
    src_rate: u32,
    /// Device sample rate the callback renders at (linear resampling ratio =
    /// `src_rate / dst_rate` source frames per output frame).
    dst_rate: u32,
    /// Number of source frames in `samples` (`samples.len() / src_channels`).
    frames: usize,
    duration_s: f64,
    /// Current position in source frames (`f64` bits). Written by `seek`,
    /// `stop`, `play` (restart) and, for the block it rendered, the callback.
    pos_bits: AtomicU64,
    /// Linear gain `0.0..=1.0` (`f32` bits).
    volume_bits: AtomicU32,
    /// Mirrors of `Control` for lock-free reads from the UI.
    playing: AtomicBool,
    paused: AtomicBool,
    finished: AtomicBool,
    /// Set by the cpal error callback when the output stream fails.
    failed: AtomicBool,
    control: Mutex<Control>,
    /// Last output-stream error message, surfaced by [`AudioPlayer::play`] /
    /// [`AudioPlayer::last_error`].
    error: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `true` when `XYRION_MEDIA_SILENT=1` (test/silent mode): the player defaults
/// to volume `0.0` so even a forgotten `set_volume(0.0)` cannot make noise.
fn media_silent() -> bool {
    match std::env::var("XYRION_MEDIA_SILENT") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

fn default_volume() -> f32 {
    if media_silent() {
        0.0
    } else {
        DEFAULT_VOLUME
    }
}

/// Render one cpal output block from the shared source buffer.
///
/// Runs on the audio thread, so it never blocks the UI: it snapshots state
/// under the short control lock, renders without holding any lock (linear
/// interpolation resampling + channel mapping + volume + clamping), then
/// commits the new position / finished state under the lock only if the
/// control epoch is unchanged. A block rendered while the user seeks is simply
/// discarded (the next block starts from the seek target); a `seek`/`stop`/
/// `play`-restart during a block can never be overwritten by it.
fn render_output<T>(shared: &PlaybackShared, output: &mut [T], dst_channels: usize)
where
    T: SizedSample + FromSample<f32>,
{
    let zero = T::from_sample(0.0f32);
    let dst_channels = dst_channels.max(1);
    let (epoch, playing) = {
        let ctl = lock(&shared.control);
        (ctl.epoch, ctl.playing)
    };
    if !playing {
        output.fill(zero);
        return;
    }

    let total_frames = shared.frames;
    let total = total_frames as f64;
    let start = f64::from_bits(shared.pos_bits.load(Ordering::Acquire));
    let volume = f32::from_bits(shared.volume_bits.load(Ordering::Relaxed));
    let step = shared.src_rate as f64 / shared.dst_rate as f64;
    let mut pos = start;
    let mut vals = [0.0f32; MAX_RENDER_CHANNELS];

    let ended = if total_frames == 0 || start >= total {
        output.fill(zero);
        true
    } else {
        for frame in output.chunks_mut(dst_channels) {
            if pos >= total {
                frame.fill(zero);
                continue;
            }
            // Render at most MAX_RENDER_CHANNELS channels; exotic >8-channel
            // devices get the first 8 channels and silence for the rest.
            let n = frame.len().min(vals.len());
            write_output_frame(
                &shared.samples,
                shared.src_channels,
                pos,
                n,
                volume,
                &mut vals[..n],
            );
            for (slot, value) in frame.iter_mut().take(n).zip(vals.iter()) {
                *slot = to_device_sample::<T>(*value);
            }
            for slot in frame.iter_mut().skip(n) {
                *slot = zero;
            }
            pos += step;
        }
        pos >= total
    };

    let mut ctl = lock(&shared.control);
    if ctl.epoch == epoch {
        if ended {
            ctl.playing = false;
            ctl.paused = false;
            ctl.finished = true;
            shared.playing.store(false, Ordering::Release);
            shared.paused.store(false, Ordering::Release);
            shared.finished.store(true, Ordering::Release);
            shared
                .pos_bits
                .store(f64::to_bits(total), Ordering::Release);
        } else {
            shared.pos_bits.store(f64::to_bits(pos), Ordering::Release);
        }
    }
}

fn build_output_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    dst_channels: usize,
    shared: Arc<PlaybackShared>,
) -> Result<Stream, String> {
    match format {
        SampleFormat::F32 => build_output::<f32>(device, config, dst_channels, shared),
        SampleFormat::F64 => build_output::<f64>(device, config, dst_channels, shared),
        SampleFormat::I8 => build_output::<i8>(device, config, dst_channels, shared),
        SampleFormat::I16 => build_output::<i16>(device, config, dst_channels, shared),
        SampleFormat::I24 => build_output::<cpal::I24>(device, config, dst_channels, shared),
        SampleFormat::I32 => build_output::<i32>(device, config, dst_channels, shared),
        SampleFormat::I64 => build_output::<i64>(device, config, dst_channels, shared),
        SampleFormat::U8 => build_output::<u8>(device, config, dst_channels, shared),
        SampleFormat::U16 => build_output::<u16>(device, config, dst_channels, shared),
        SampleFormat::U24 => build_output::<cpal::U24>(device, config, dst_channels, shared),
        SampleFormat::U32 => build_output::<u32>(device, config, dst_channels, shared),
        other => Err(format!("unsupported output sample format '{other}'")),
    }
}

fn build_output<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    dst_channels: usize,
    shared: Arc<PlaybackShared>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let error_shared = shared.clone();
    let error_callback = move |err: cpal::Error| {
        error_shared.failed.store(true, Ordering::Release);
        let mut slot = lock(&error_shared.error);
        if slot.is_none() {
            *slot = Some(err.to_string());
        }
    };
    let data_callback = move |output: &mut [T], _: &cpal::OutputCallbackInfo| {
        render_output::<T>(&shared, output, dst_channels);
    };
    device
        .build_output_stream::<T, _, _>(config.clone(), data_callback, error_callback, None)
        .map_err(|e| e.to_string())
}

/// Inline cpal audio player for decoded [`AudioData`], created on the UI thread.
///
/// # Lifecycle / state
///
/// * [`AudioPlayer::new`] opens the **default output device**, builds a cpal
///   stream in the device's default format (f32 / i16 / u16 / i24 / i32 / …)
///   and sample rate, and starts it. The stream runs silently (outputs zeros)
///   until [`play`](AudioPlayer::play) is called; creation is the only
///   potentially blocking step (device + stream setup, typically a few ms).
/// * [`play`](AudioPlayer::play) flips shared state and returns immediately;
///   the callback starts rendering on its next block. Playing after
///   [`is_finished`](AudioPlayer::is_finished) restarts from `0.0`.
/// * [`pause`](AudioPlayer::pause) holds the current position; [`stop`](AudioPlayer::stop)
///   stops and rewinds to `0.0`; [`seek`](AudioPlayer::seek) clamps to
///   `0.0..=duration` (seeking exactly to the end marks the track finished;
///   seeking after a finish clears `finished`, and playback resumes on the
///   next `play`).
/// * [`is_finished`](AudioPlayer::is_finished) becomes `true` when the last
///   frame has been rendered; position then reports `duration()`.
/// * [`Drop`] pauses and drops the cpal `Stream`, which stops the output
///   callback and closes the device.
///
/// # Rendering
///
/// The callback reads the source buffer in place: for each output frame it
/// computes `src_pos` (source frames per output frame =
/// `source_rate / device_rate`) and linearly interpolates the source channels
/// (`interp_channel`), maps to the device channel count
/// (`write_output_frame`: mono mix for 1 ch, L/R + silence for ≥ 2 ch) and
/// applies the volume. Nothing is pre-resampled or copied on the UI thread;
/// the 10-minute cap bounds the decoded buffer instead. Values are clamped to
/// `-1.0..=1.0` before conversion with cpal's `FromSample` (which expects
/// `-1.0 <= v < 1.0`), so integer devices never wrap.
///
/// # State sharing
///
/// * atomics: `pos_bits` (source-frame position), `volume_bits`,
///   `playing`/`paused`/`finished`/`failed` mirror flags — `position()`,
///   `is_playing()`, `is_finished()`, `is_paused()` and `volume()` are
///   lock-free;
/// * `control` mutex: play/pause/stop/seek transitions + the callback's
///   end-of-track transition, with an epoch counter so an in-flight callback
///   block can never clobber a seek/stop/restart (see [`render_output`]).
///
/// # Errors
///
/// [`AudioPlayer::new`] returns [`MediaError`] for empty/invalid data, a
/// missing default output device, an unsupported device configuration, or a
/// stream that fails to build/start. [`AudioPlayer::play`] returns an error if
/// the output stream reported a fatal error (device unplugged, …); the UI can
/// then fall back to an external player. `toggle`, `pause`, `stop` and `seek`
/// never panic and never block on the audio device.
pub struct AudioPlayer {
    /// Kept alive for as long as the player exists. Dropping it stops the
    /// output callback and releases the device.
    stream: Stream,
    shared: Arc<PlaybackShared>,
    peaks: Vec<f32>,
}

impl AudioPlayer {
    /// Build an inline player for `data` on the current (UI) thread.
    ///
    /// Opens the default output device at its default configuration and starts
    /// a silent cpal stream. No audio is emitted until [`play`](Self::play) is
    /// called. The default volume is [`DEFAULT_VOLUME`] (`0.8`), or `0.0` when
    /// `XYRION_MEDIA_SILENT=1`.
    ///
    /// Note: `data.peaks` is taken as-is for [`peaks`](Self::peaks); the
    /// playback buffer is `data.samples` with `data.sample_rate` /
    /// `data.channels` (any rate/channel count is resampled/mapped to the
    /// device). The reported duration is computed from the samples:
    /// `frames / sample_rate`.
    ///
    /// # Errors
    /// * empty `samples` (no complete frame) → `"Audio is empty …"` (checked
    ///   before any device is touched);
    /// * `channels == 0` or `sample_rate == 0` → invalid-data error;
    /// * no default output device / stream fails to build or start →
    ///   actionable error (the UI can offer "open external").
    pub fn new(data: AudioData) -> Result<Self, MediaError> {
        if data.channels == 0 {
            return Err(MediaError::new("Audio data has no channels; cannot play."));
        }
        if data.sample_rate == 0 {
            return Err(MediaError::new(
                "Audio data has an invalid sample rate (0 Hz); cannot play.",
            ));
        }
        let src_channels = data.channels;
        let src_rate = data.sample_rate;
        let ch = src_channels as usize;
        let mut samples = data.samples;
        let frames = samples.len() / ch;
        if frames == 0 {
            return Err(MediaError::new(
                "Audio is empty — there is nothing to play.",
            ));
        }
        samples.truncate(frames * ch);
        let peaks = data.peaks;
        let duration_s = frames as f64 / src_rate as f64;

        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            MediaError::new(
                "No audio output device is available (the system reports no default output device). \
                 Connect speakers/headphones or check your audio server, then try again.",
            )
        })?;
        let supported = device.default_output_config().map_err(|e| {
            MediaError::new(format!(
                "Could not query the default audio output device: {e}"
            ))
        })?;
        let sample_format = supported.sample_format();
        let dst_channels = supported.channels() as usize;
        let dst_rate = supported.sample_rate();
        if dst_channels == 0 || dst_rate == 0 {
            return Err(MediaError::new(
                "The default audio output device reported an invalid configuration (0 channels or 0 Hz).",
            ));
        }
        let stream_config: StreamConfig = supported.config();

        let shared = Arc::new(PlaybackShared {
            samples,
            src_channels,
            src_rate,
            dst_rate,
            frames,
            duration_s,
            pos_bits: AtomicU64::new(f64::to_bits(0.0)),
            volume_bits: AtomicU32::new(default_volume().to_bits()),
            playing: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            control: Mutex::new(Control::default()),
            error: Mutex::new(None),
        });
        let stream = build_output_stream(
            &device,
            &stream_config,
            sample_format,
            dst_channels,
            shared.clone(),
        )
        .map_err(|e| {
            MediaError::new(format!(
                "Could not open the audio output stream ({} Hz, {} ch, {}): {e}",
                dst_rate, dst_channels, sample_format
            ))
        })?;
        stream.play().map_err(|e| {
            MediaError::new(format!("Could not start the audio output stream: {e}"))
        })?;
        Ok(Self {
            stream,
            shared,
            peaks,
        })
    }

    /// Start (or resume) playback. After the track finished, playback restarts
    /// from `0.0`. Queues state for the audio callback and returns immediately;
    /// a silent stream error (device unplugged, …) is reported as `Err`.
    pub fn play(&mut self) -> Result<(), MediaError> {
        if let Some(err) = self.last_error() {
            return Err(MediaError::new(format!("Audio output failed: {err}")));
        }
        let total = self.shared.frames as f64;
        let mut ctl = lock(&self.shared.control);
        let pos = f64::from_bits(self.shared.pos_bits.load(Ordering::Acquire));
        if ctl.finished || pos >= total {
            // Restart from the beginning. Bump the epoch so an in-flight
            // callback block cannot mark the restarted track as finished.
            ctl.epoch = ctl.epoch.wrapping_add(1);
            self.shared
                .pos_bits
                .store(f64::to_bits(0.0), Ordering::Release);
            ctl.finished = false;
            self.shared.finished.store(false, Ordering::Release);
        }
        ctl.playing = true;
        ctl.paused = false;
        self.shared.playing.store(true, Ordering::Release);
        self.shared.paused.store(false, Ordering::Release);
        Ok(())
    }

    /// Pause playback at the current position (no-op when not playing).
    /// Resuming with [`play`](Self::play) continues from where it stopped.
    pub fn pause(&mut self) {
        let mut ctl = lock(&self.shared.control);
        if ctl.playing {
            ctl.playing = false;
            ctl.paused = true;
            self.shared.playing.store(false, Ordering::Release);
            self.shared.paused.store(true, Ordering::Release);
        }
    }

    /// Toggle between playing and paused (restarts from the beginning when the
    /// track had finished). Equivalent to `if is_playing() { pause() } else {
    /// play() }`; stream errors from `play` are ignored here — call
    /// [`play`](Self::play) / [`last_error`](Self::last_error) if you need them.
    pub fn toggle(&mut self) {
        if self.is_playing() {
            self.pause();
        } else {
            let _ = self.play();
        }
    }

    /// Stop playback and rewind to `0.0` (`is_playing()` and `is_finished()`
    /// both become `false`). The output stream stays open (silent) so
    /// [`play`](Self::play) can start again immediately.
    pub fn stop(&mut self) {
        let mut ctl = lock(&self.shared.control);
        ctl.epoch = ctl.epoch.wrapping_add(1);
        ctl.playing = false;
        ctl.paused = false;
        ctl.finished = false;
        self.shared
            .pos_bits
            .store(f64::to_bits(0.0), Ordering::Release);
        self.shared.playing.store(false, Ordering::Release);
        self.shared.paused.store(false, Ordering::Release);
        self.shared.finished.store(false, Ordering::Release);
    }

    /// Seek to `secs` (clamped to `0.0..=duration()`). NaN seeks to `0.0`;
    /// `-inf` to `0.0`; `+inf` to the end. Seeking to the very end marks the
    /// track finished (position = duration); seeking anywhere else clears
    /// `finished` and keeps the current playing/paused state (so a playing
    /// track continues from the new position). Does not block on the device:
    /// an in-flight callback block is discarded and the next one starts at the
    /// new position.
    pub fn seek(&mut self, secs: f64) {
        let duration = self.shared.duration_s;
        let target = if secs.is_nan() || secs <= 0.0 {
            0.0
        } else if secs >= duration {
            duration
        } else {
            secs
        };
        let total = self.shared.frames as f64;
        let target_frames = (target * self.shared.src_rate as f64).clamp(0.0, total);
        let at_end = target_frames >= total;
        let mut ctl = lock(&self.shared.control);
        ctl.epoch = ctl.epoch.wrapping_add(1);
        self.shared
            .pos_bits
            .store(f64::to_bits(target_frames), Ordering::Release);
        if at_end {
            ctl.playing = false;
            ctl.paused = false;
            ctl.finished = true;
            self.shared.playing.store(false, Ordering::Release);
            self.shared.paused.store(false, Ordering::Release);
            self.shared.finished.store(true, Ordering::Release);
        } else {
            ctl.finished = false;
            self.shared.finished.store(false, Ordering::Release);
        }
    }

    /// Current playback position in seconds (`0.0..=duration()`), updated from
    /// the audio callback after each rendered block (so it advances in
    /// device-buffer steps, typically ~10–40 ms).
    pub fn position(&self) -> f64 {
        let frames = f64::from_bits(self.shared.pos_bits.load(Ordering::Acquire));
        let secs = frames / self.shared.src_rate as f64;
        if secs.is_finite() {
            secs.clamp(0.0, self.shared.duration_s)
        } else {
            0.0
        }
    }

    /// Total duration of the decoded audio in seconds.
    pub fn duration(&self) -> f64 {
        self.shared.duration_s
    }

    /// Waveform peaks passed in with the [`AudioData`] (`0.0..=1.0`, up to
    /// [`PEAK_BINS`] values); same as `AudioData::peaks`.
    pub fn peaks(&self) -> &[f32] {
        &self.peaks
    }

    /// Set the linear output gain. Range **`0.0..=1.0`** (default
    /// [`DEFAULT_VOLUME`] = `0.8`, or `0.0` under `XYRION_MEDIA_SILENT=1`);
    /// values are clamped, so `50.0` means full volume `1.0`, not 50 %.
    /// `NaN` becomes `0.0`; ±inf saturate. Takes effect on the next audio
    /// block (no clicks: applied as a smooth per-frame multiply on the next
    /// buffer, which is at most one device buffer of latency).
    pub fn set_volume(&mut self, v: f32) {
        self.shared
            .volume_bits
            .store(clamp_volume(v).to_bits(), Ordering::Relaxed);
    }

    /// Current linear gain (`0.0..=1.0`).
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume_bits.load(Ordering::Relaxed))
    }

    /// `true` while audio is actually being rendered (`false` when paused,
    /// stopped, finished, or after an output-stream error).
    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
            && !self.shared.finished.load(Ordering::Acquire)
            && !self.shared.failed.load(Ordering::Acquire)
    }

    /// `true` once the last frame has been played. Cleared by
    /// [`play`](Self::play) (which restarts from the beginning),
    /// [`stop`](Self::stop), or a [`seek`](Self::seek) before the end.
    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// `true` when playback was paused (as opposed to stopped/finished).
    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    /// Last fatal output-stream error reported by cpal, if any. When this is
    /// `Some`, [`play`](Self::play) returns `Err` and [`is_playing`](Self::is_playing)
    /// is `false`; the UI can fall back to an external player.
    pub fn last_error(&self) -> Option<String> {
        lock(&self.shared.error).clone()
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        // Pause first so the next callback block is silent immediately, then
        // the `stream` field is dropped, which stops the cpal stream and
        // releases the output device (and, via the Arc, the decoded buffer).
        let _ = self.stream.pause();
    }
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // ── test helpers ────────────────────────────────────────────────────────

    /// Unique temp dir under `/tmp/xyrion-media-audio-*`, removed on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "xyrion-media-audio-{}-{}-{}-{}",
                std::process::id(),
                tag,
                n,
                nanos
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Generate a fixture with ffmpeg into a fresh [`TempDir`]. Returns `None`
    /// when ffmpeg is unavailable, the encoder is unavailable or generation
    /// fails, so callers can skip gracefully instead of failing CI.
    fn fixture(tag: &str, name: &str, ffmpeg_args: &[&str]) -> Option<(TempDir, PathBuf)> {
        if !ffmpeg_available() {
            return None;
        }
        let dir = TempDir::new(tag);
        let out = dir.path().join(name);
        let ffmpeg = find_tool("ffmpeg")?;
        let status = Command::new(ffmpeg)
            .arg("-v")
            .arg("error")
            .arg("-y")
            .args(ffmpeg_args)
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let ok = matches!(status, Ok(s) if s.success());
        let non_empty = fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false);
        if ok && non_empty {
            Some((dir, out))
        } else {
            None
        }
    }

    /// Synthetic stereo (`channels` channels) low-amplitude sine [`AudioData`].
    fn synthetic_audio(seconds: f64, rate: u32, channels: u16, amplitude: f32) -> AudioData {
        let frames = (seconds * rate as f64).round() as usize;
        let ch = channels.max(1) as usize;
        let mut samples = Vec::with_capacity(frames * ch);
        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let v = amplitude * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            for _ in 0..ch {
                samples.push(v);
            }
        }
        AudioData {
            peaks: compute_peaks(&samples, channels, PEAK_BINS),
            samples,
            sample_rate: rate,
            channels,
            duration_s: frames as f64 / rate as f64,
            format: "WAV".into(),
            mime: "audio/wav".into(),
            title: None,
            artist: None,
        }
    }

    // ── pure helper tests (always run) ──────────────────────────────────────

    #[test]
    fn compute_peaks_mixes_mono_normalizes_and_respects_bins() {
        // 2000 stereo frames, 100 bins -> 20 frames per bin:
        //   frames 0..1000    L=R=0.2      -> mono 0.2
        //   frames 1000..1500 L=0.8, R=0.0 -> mono 0.4 (loudest, normalized to 1.0)
        //   frames 1500..2000 L=0.8, R=-0.8 -> mono 0.0 (cancels in the mix)
        let mut samples = Vec::with_capacity(2000 * 2);
        for f in 0..2000 {
            let (l, r) = if f < 1000 {
                (0.2, 0.2)
            } else if f < 1500 {
                (0.8, 0.0)
            } else {
                (0.8, -0.8)
            };
            samples.push(l);
            samples.push(r);
        }
        let peaks = compute_peaks(&samples, 2, 100);
        assert_eq!(peaks.len(), 100);
        assert!(peaks
            .iter()
            .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
        assert!((peaks[0] - 0.5).abs() < 1e-6, "bin0={}", peaks[0]);
        assert!((peaks[49] - 0.5).abs() < 1e-6, "bin49={}", peaks[49]);
        assert!((peaks[50] - 1.0).abs() < 1e-6, "bin50={}", peaks[50]);
        assert!((peaks[74] - 1.0).abs() < 1e-6, "bin74={}", peaks[74]);
        assert_eq!(peaks[75], 0.0, "cancelling channels must mix to silence");
        assert_eq!(peaks[99], 0.0);
        assert!((peaks.iter().copied().fold(0.0f32, f32::max) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn compute_peaks_handles_silence_short_clips_and_invalid_samples() {
        // Silence: all zeros, length = min(bins, frames).
        let silent = vec![0.0f32; 200];
        let peaks = compute_peaks(&silent, 2, 1000);
        assert_eq!(peaks.len(), 100);
        assert!(peaks.iter().all(|p| *p == 0.0));

        // Empty input / zero bins -> empty.
        assert!(compute_peaks(&[], 2, 1000).is_empty());
        assert!(compute_peaks(&[0.5, 0.5], 2, 0).is_empty());

        // Fewer frames than bins: one bin per frame, mono, normalized.
        let mono = [0.5f32, -0.5, 0.25, -0.25];
        let peaks = compute_peaks(&mono, 1, 1000);
        assert_eq!(peaks.len(), 4);
        assert!((peaks[0] - 1.0).abs() < 1e-6);
        assert!((peaks[1] - 1.0).abs() < 1e-6);
        assert!((peaks[2] - 0.5).abs() < 1e-6);
        assert!((peaks[3] - 0.5).abs() < 1e-6);

        // NaN samples are ignored (bin 0 has only NaN -> 0.0; bin 1 is 0.5 -> 1.0).
        let weird = [f32::NAN, 0.5f32];
        let peaks = compute_peaks(&weird, 1, 1000);
        assert_eq!(peaks.len(), 2);
        assert_eq!(peaks[0], 0.0);
        assert!((peaks[1] - 1.0).abs() < 1e-6);

        // Trailing partial stereo frame is ignored; channels=0 behaves as mono.
        let partial = [0.25f32, 0.25, 0.25];
        let peaks = compute_peaks(&partial, 2, 10);
        assert_eq!(peaks.len(), 1);
        assert!((peaks[0] - 1.0).abs() < 1e-6);
        assert_eq!(compute_peaks(&partial, 0, 10).len(), 3);

        // More frames than bins with a remainder: every frame contributes.
        let ramp: Vec<f32> = (0..1001).map(|i| (i % 10) as f32 / 9.0).collect();
        let peaks = compute_peaks(&ramp, 1, 10);
        assert_eq!(peaks.len(), 10);
        assert!(peaks.iter().all(|p| (*p - 1.0).abs() < 1e-6));
    }

    #[test]
    fn interp_channel_is_linear_and_safe_out_of_range() {
        // Stereo frames: (0.0, 1.0), (0.5, 0.0), (1.0, 0.0)
        let samples = [0.0f32, 1.0, 0.5, 0.0, 1.0, 0.0];
        // Left channel.
        assert_eq!(interp_channel(&samples, 2, 0, 0.0), 0.0);
        assert!((interp_channel(&samples, 2, 0, 0.5) - 0.25).abs() < 1e-6);
        assert!((interp_channel(&samples, 2, 0, 1.0) - 0.5).abs() < 1e-6);
        assert!((interp_channel(&samples, 2, 0, 1.5) - 0.75).abs() < 1e-6);
        // Last frame is held across the final frame interval (edge hold).
        assert!((interp_channel(&samples, 2, 0, 2.5) - 1.0).abs() < 1e-6);
        assert!((interp_channel(&samples, 2, 0, 2.999) - 1.0).abs() < 1e-6);
        // Right channel.
        assert!((interp_channel(&samples, 2, 1, 0.0) - 1.0).abs() < 1e-6);
        assert!((interp_channel(&samples, 2, 1, 0.5) - 0.5).abs() < 1e-6);
        assert_eq!(interp_channel(&samples, 2, 1, 1.0), 0.0);

        // Out of range / invalid positions are silent, never panic.
        assert_eq!(interp_channel(&samples, 2, 0, -0.5), 0.0);
        assert_eq!(interp_channel(&samples, 2, 0, 3.0), 0.0);
        assert_eq!(interp_channel(&samples, 2, 0, 1e300), 0.0);
        assert_eq!(interp_channel(&samples, 2, 0, f64::NAN), 0.0);
        assert_eq!(interp_channel(&samples, 2, 0, f64::INFINITY), 0.0);
        assert_eq!(interp_channel(&[], 2, 0, 0.0), 0.0);
        // Channel index is clamped to the last valid channel.
        assert!((interp_channel(&samples, 2, 99, 0.0) - 1.0).abs() < 1e-6);
        // Mono source: both channel indices read the single channel.
        let mono = [0.25f32, 0.75];
        assert!((interp_channel(&mono, 1, 0, 0.5) - 0.5).abs() < 1e-6);
        assert!((interp_channel(&mono, 1, 1, 0.5) - 0.5).abs() < 1e-6);
        // NaN source values interpolate to silence (0.0), not NaN.
        let bad = [f32::NAN, 0.0, 0.5, 0.0];
        assert_eq!(interp_channel(&bad, 2, 0, 0.0), 0.0);
        assert!(interp_channel(&bad, 2, 0, 0.5).is_finite());
    }

    #[test]
    fn write_output_frame_maps_channels_applies_volume_and_clamps() {
        // Stereo source frames: (0.5, -0.5), (1.0, -1.0)
        let samples = [0.5f32, -0.5, 1.0, -1.0];

        // Stereo device: left/right preserved, volume 0.8 applied.
        let mut out = [9.0f32; 2];
        write_output_frame(&samples, 2, 0.0, 2, 0.8, &mut out);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] + 0.4).abs() < 1e-6);

        // Mono device: average of L and R (cancels to 0 for this source).
        let mut out = [9.0f32; 1];
        write_output_frame(&samples, 2, 0.0, 1, 1.0, &mut out);
        assert_eq!(out[0], 0.0);
        // At frame 1 the average of (1.0, -1.0) is also 0; use asymmetric source.
        let asym = [0.2f32, 0.6, 0.4, 0.0];
        let mut out = [0.0f32; 1];
        write_output_frame(&asym, 2, 0.0, 1, 0.5, &mut out);
        assert!((out[0] - 0.2).abs() < 1e-6);

        // Mono source -> stereo device duplicates the channel.
        let mono = [0.5f32, 0.5];
        let mut out = [0.0f32; 2];
        write_output_frame(&mono, 1, 0.0, 2, 0.8, &mut out);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] - 0.4).abs() < 1e-6);

        // 4-channel device: L, R, then silence.
        let mut out = [9.0f32; 4];
        write_output_frame(&samples, 2, 0.0, 4, 1.0, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);
        assert_eq!(out[2], 0.0);
        assert_eq!(out[3], 0.0);

        // Clamping: out-of-range source and volume are saturated, never wrapped.
        let loud = [2.0f32, -2.0];
        let mut out = [0.0f32; 2];
        write_output_frame(&loud, 2, 0.0, 2, 1.0, &mut out);
        assert_eq!(out, [1.0, -1.0]);
        let mut out = [0.0f32; 2];
        write_output_frame(&loud, 2, 0.0, 2, 5.0, &mut out);
        assert_eq!(out, [1.0, -1.0]);
        let mut out = [7.0f32; 2];
        write_output_frame(&samples, 2, 0.0, 2, 0.0, &mut out);
        assert_eq!(out, [0.0, 0.0]);
        let mut out = [7.0f32; 2];
        write_output_frame(&samples, 2, 0.0, 2, -3.0, &mut out);
        assert_eq!(out, [0.0, 0.0]);
        let mut out = [7.0f32; 2];
        write_output_frame(&samples, 2, 0.0, 2, f32::NAN, &mut out);
        assert_eq!(out, [0.0, 0.0]);

        // Degenerate outputs: empty slice / zero channels do nothing; a short
        // slice writes only what fits; values past dst_channels stay untouched.
        let mut empty: [f32; 0] = [];
        write_output_frame(&samples, 2, 0.0, 2, 1.0, &mut empty);
        let mut out = [5.0f32; 1];
        write_output_frame(&samples, 2, 0.0, 0, 1.0, &mut out);
        assert_eq!(out, [5.0]);
        let mut out = [5.0f32; 1];
        write_output_frame(&samples, 2, 0.0, 4, 1.0, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        let mut out = [5.0f32; 3];
        write_output_frame(&samples, 2, 0.0, 2, 1.0, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);
        assert_eq!(out[2], 5.0);
    }

    #[test]
    fn resample_linear_preserves_duration_and_layout() {
        // 1 second of 48 kHz stereo: left = 0.5 constant, right = -0.25 constant.
        let frames = 48_000usize;
        let mut src = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            src.push(0.5f32);
            src.push(-0.25f32);
        }

        // Same rate: identity.
        let same = resample_linear(&src, 2, 48_000, 2, 48_000, 1.0);
        assert_eq!(same.len(), frames * 2);
        assert_eq!(same[0], 0.5);
        assert_eq!(same[1], -0.25);
        assert_eq!(same[same.len() - 2], 0.5);
        assert_eq!(same[same.len() - 1], -0.25);

        // 48k -> 44.1k keeps the 1 s duration: 44100 stereo frames.
        let down = resample_linear(&src, 2, 48_000, 2, 44_100, 1.0);
        assert_eq!(down.len(), 44_100 * 2);
        assert!(down
            .chunks_exact(2)
            .all(|f| (f[0] - 0.5).abs() < 1e-6 && (f[1] + 0.25).abs() < 1e-6));

        // 48k -> 96k doubles the frame count.
        let up = resample_linear(&src, 2, 48_000, 2, 96_000, 1.0);
        assert_eq!(up.len(), 96_000 * 2);
        assert!(up
            .chunks_exact(2)
            .all(|f| (f[0] - 0.5).abs() < 1e-6 && (f[1] + 0.25).abs() < 1e-6));

        // Mono device: channels are averaged -> (0.5 + -0.25) / 2 = 0.125.
        let mono = resample_linear(&src, 2, 48_000, 1, 48_000, 1.0);
        assert_eq!(mono.len(), frames);
        assert!(mono.iter().all(|v| (*v - 0.125).abs() < 1e-6));

        // Volume is applied after mixing.
        let quiet = resample_linear(&src, 2, 48_000, 2, 48_000, 0.5);
        assert!((quiet[0] - 0.25).abs() < 1e-6);
        assert!((quiet[1] + 0.125).abs() < 1e-6);

        // Mono source -> stereo device duplicates the channel.
        let mono_src = vec![0.3f32; 480];
        let stereo = resample_linear(&mono_src, 1, 48_000, 2, 48_000, 1.0);
        assert_eq!(stereo.len(), 480 * 2);
        assert!(stereo
            .chunks_exact(2)
            .all(|f| (f[0] - 0.3).abs() < 1e-6 && (f[1] - 0.3).abs() < 1e-6));

        // Invalid arguments / empty input return an empty buffer, no panic.
        assert!(resample_linear(&[], 2, 48_000, 2, 48_000, 1.0).is_empty());
        assert!(resample_linear(&src, 0, 48_000, 2, 48_000, 1.0).is_empty());
        assert!(resample_linear(&src, 2, 0, 2, 48_000, 1.0).is_empty());
        assert!(resample_linear(&src, 2, 48_000, 0, 48_000, 1.0).is_empty());
        assert!(resample_linear(&src, 2, 48_000, 2, 0, 1.0).is_empty());
    }

    #[test]
    fn resample_linear_interpolates_half_rate() {
        // 24 kHz stereo source: frames (0,0), (1,1), (0,0) -> 48 kHz should
        // sample at source positions 0, 0.5, 1, 1.5, 2, 2.5.
        let src = [0.0f32, 0.0, 1.0, 1.0, 0.0, 0.0];
        let out = resample_linear(&src, 2, 24_000, 2, 48_000, 1.0);
        assert_eq!(out.len(), 6 * 2);
        let left: Vec<f32> = out.chunks_exact(2).map(|f| f[0]).collect();
        assert_eq!(left.len(), 6);
        for (got, want) in left.iter().zip([0.0f32, 0.5, 1.0, 0.5, 0.0, 0.0]) {
            assert!((got - want).abs() < 1e-6, "got {left:?}");
        }
        // Right channel matches left for this source.
        assert!(out.chunks_exact(2).all(|f| (f[0] - f[1]).abs() < 1e-6));

        // 1 s of a 440 Hz sine at 48 kHz resampled to 24 kHz: every other
        // source frame exactly (linear interpolation at integer positions).
        let rate = 48_000u32;
        let sine: Vec<f32> = (0..rate)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin())
            .collect();
        let down = resample_linear(&sine, 1, rate, 1, 24_000, 1.0);
        assert_eq!(down.len(), 24_000);
        for (i, got) in down.iter().enumerate() {
            let want = (2.0 * std::f32::consts::PI * 440.0 * (2 * i) as f32 / rate as f32).sin();
            assert!((got - want).abs() < 1e-5, "i={i} got={got} want={want}");
        }

        // 24 kHz -> 48 kHz: midpoints match linear interpolation of the sine.
        let sine24: Vec<f32> = (0..24_000)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 24_000.0).sin())
            .collect();
        let up = resample_linear(&sine24, 1, 24_000, 1, 48_000, 1.0);
        assert_eq!(up.len(), 48_000);
        for i in 0..1000 {
            let src_f = i as f32 / 2.0;
            let i0 = src_f.floor() as usize;
            let frac = src_f - i0 as f32;
            let a = sine24[i0];
            let b = if i0 + 1 < sine24.len() {
                sine24[i0 + 1]
            } else {
                0.0
            };
            let want = a + (b - a) * frac;
            assert!(
                (up[i] - want).abs() < 1e-5,
                "i={i} got={} want={want}",
                up[i]
            );
        }
    }

    #[test]
    fn to_device_sample_converts_f32_i16_u16_and_clamps() {
        // f32 stays f32 (but clamped / sanitized).
        assert_eq!(to_device_sample::<f32>(0.5), 0.5);
        assert_eq!(to_device_sample::<f32>(2.0), 1.0);
        assert_eq!(to_device_sample::<f32>(-2.0), -1.0);
        assert_eq!(to_device_sample::<f32>(f32::NAN), 0.0);

        // i16: -1.0 -> i16::MIN, +1.0 -> i16::MAX (saturating cast), 0.5 -> 16384.
        assert_eq!(to_device_sample::<i16>(0.0), 0);
        assert_eq!(to_device_sample::<i16>(0.5), 16_384);
        assert_eq!(to_device_sample::<i16>(-0.5), -16_384);
        assert_eq!(to_device_sample::<i16>(1.0), i16::MAX);
        assert_eq!(to_device_sample::<i16>(-1.0), i16::MIN);
        // Out-of-range inputs are clamped before conversion: no wrap-around.
        assert_eq!(to_device_sample::<i16>(2.0), i16::MAX);
        assert_eq!(to_device_sample::<i16>(-2.0), i16::MIN);
        assert_eq!(to_device_sample::<i16>(f32::NAN), 0);
        assert_eq!(to_device_sample::<i16>(f32::INFINITY), i16::MAX);
        assert_eq!(to_device_sample::<i16>(f32::NEG_INFINITY), i16::MIN);

        // u16: 0.0 is the midpoint, +1.0 -> u16::MAX, -1.0 -> 0.
        assert_eq!(to_device_sample::<u16>(0.0), 32_768);
        assert_eq!(to_device_sample::<u16>(0.5), 49_152);
        assert_eq!(to_device_sample::<u16>(-0.5), 16_384);
        assert_eq!(to_device_sample::<u16>(1.0), u16::MAX);
        assert_eq!(to_device_sample::<u16>(-1.0), 0);
        assert_eq!(to_device_sample::<u16>(2.0), u16::MAX);
        assert_eq!(to_device_sample::<u16>(-2.0), 0);
        assert_eq!(to_device_sample::<u16>(f32::NAN), 32_768);

        // Other formats a device may report.
        assert_eq!(to_device_sample::<i32>(0.5), 1_073_741_824);
        assert_eq!(to_device_sample::<i32>(1.0), i32::MAX);
        assert_eq!(to_device_sample::<i32>(-1.0), i32::MIN);
        assert_eq!(to_device_sample::<u8>(0.0), 128);
        assert_eq!(to_device_sample::<u8>(1.0), u8::MAX);
        assert_eq!(to_device_sample::<u8>(-1.0), 0);
        assert_eq!(to_device_sample::<f64>(0.25), 0.25);
        assert_eq!(to_device_sample::<f64>(2.0), 1.0);
    }

    #[test]
    fn clamp_helpers_and_volume_range() {
        // clamp_sample: [-1, 1], NaN -> 0, infinities saturate.
        assert_eq!(clamp_sample(0.25), 0.25);
        assert_eq!(clamp_sample(2.0), 1.0);
        assert_eq!(clamp_sample(-2.0), -1.0);
        assert_eq!(clamp_sample(f32::NAN), 0.0);
        assert_eq!(clamp_sample(f32::INFINITY), 1.0);
        assert_eq!(clamp_sample(f32::NEG_INFINITY), -1.0);

        // clamp_volume: the API is 0.0..=1.0, NOT 0..=100.
        assert_eq!(clamp_volume(0.0), 0.0);
        assert_eq!(clamp_volume(0.8), 0.8);
        assert_eq!(clamp_volume(1.0), 1.0);
        assert_eq!(clamp_volume(2.0), 1.0);
        assert_eq!(clamp_volume(50.0), 1.0, "percentages clamp to full volume");
        assert_eq!(clamp_volume(-1.0), 0.0);
        assert_eq!(clamp_volume(f32::NAN), 0.0);
        assert_eq!(clamp_volume(f32::INFINITY), 1.0);
        assert_eq!(clamp_volume(f32::NEG_INFINITY), 0.0);

        // Defaults: 0.8 normally; silent mode is covered by media_silent() env
        // (not mutated here to keep tests parallel-safe).
        if std::env::var("XYRION_MEDIA_SILENT")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
        {
            assert_eq!(default_volume(), 0.0);
        } else {
            assert_eq!(default_volume(), DEFAULT_VOLUME);
        }
        assert_eq!(DEFAULT_VOLUME, 0.8);
    }

    #[test]
    fn format_time_formats_positions() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(0.4), "0:00");
        assert_eq!(format_time(5.0), "0:05");
        assert_eq!(format_time(59.4), "0:59");
        assert_eq!(format_time(59.6), "1:00");
        assert_eq!(format_time(61.0), "1:01");
        assert_eq!(format_time(125.0), "2:05");
        assert_eq!(format_time(3599.0), "59:59");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(3661.2), "1:01:01");
        // Same output as the shared media helper.
        for s in [0.0, 5.0, 59.6, 61.0, 3661.2, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(format_time(s), super::human_duration(s));
        }
        assert_eq!(format_time(-3.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(f64::INFINITY), "0:00");
    }

    #[test]
    fn format_from_ffprobe_maps_containers_and_codecs() {
        let f = |name: &str, codec: &str, ext: Option<&str>, brand: Option<&str>| {
            let (fmt, mime) = format_from_ffprobe(name, codec, ext, brand);
            (fmt, mime)
        };
        assert_eq!(
            f("mp3", "mp3", Some("mp3"), None),
            ("MP3".into(), "audio/mpeg".into())
        );
        assert_eq!(
            f("wav", "pcm_s16le", Some("wav"), None),
            ("WAV".into(), "audio/wav".into())
        );
        assert_eq!(
            f("flac", "flac", Some("flac"), None),
            ("FLAC".into(), "audio/flac".into())
        );
        assert_eq!(
            f("ogg", "vorbis", Some("ogg"), None),
            ("OGG".into(), "audio/ogg".into())
        );
        assert_eq!(
            f("ogg", "opus", Some("opus"), None),
            ("OPUS".into(), "audio/ogg".into())
        );
        assert_eq!(
            f("aac", "aac", Some("aac"), None),
            ("AAC".into(), "audio/aac".into())
        );
        assert_eq!(
            f("aiff", "pcm_s16be", Some("aiff"), None),
            ("AIFF".into(), "audio/aiff".into())
        );
        assert_eq!(
            f("asf", "wmav2", Some("wma"), None),
            ("WMA".into(), "audio/x-ms-wma".into())
        );
        assert_eq!(
            f("amr", "amr_nb", Some("amr"), None),
            ("AMR".into(), "audio/amr".into())
        );
        // MP4 family: m4a extension / major_brand -> M4A, plain mp4 -> MP4.
        assert_eq!(
            f("mov,mp4,m4a,3gp,3g2,mj2", "aac", Some("m4a"), Some("M4A ")),
            ("M4A".into(), "audio/mp4".into())
        );
        assert_eq!(
            f("mov,mp4,m4a,3gp,3g2,mj2", "aac", Some("mp4"), Some("isom")),
            ("MP4".into(), "audio/mp4".into())
        );
        assert_eq!(
            f("mov,mp4,m4a,3gp,3g2,mj2", "aac", None, Some("M4B ")),
            ("M4A".into(), "audio/mp4".into())
        );
        // Matroska/WebM: webm extension/token -> WebM, otherwise MKA.
        assert_eq!(
            f("matroska,webm", "opus", Some("webm"), None),
            ("WebM".into(), "audio/webm".into())
        );
        assert_eq!(
            f("matroska,webm", "opus", Some("mka"), None),
            ("MKA".into(), "audio/x-matroska".into())
        );
        // Unknown container/codec falls back to a sane label + MIME, never empty
        // when ffprobe gave us something.
        assert_eq!(
            f("", "pcm_s16le", None, None),
            ("PCM_S16LE".into(), "audio/pcm".into())
        );
        assert_eq!(
            f("weird", "", None, None),
            ("WEIRD".into(), "audio/x-weird".into())
        );
        assert_eq!(f("", "", None, None), (String::new(), String::new()));
    }

    #[test]
    fn probe_from_json_parses_streams_tags_and_durations() {
        // MP3: tags on the format, duration on the format, sample rate/channels
        // as strings/numbers. Stream tags absent -> format title/artist used.
        let mp3: Value = serde_json::from_str(
            r#"{
                "streams": [
                    {"codec_type": "video", "codec_name": "mjpeg"},
                    {"codec_type": "audio", "codec_name": "mp3", "sample_rate": "44100", "channels": 2,
                     "tags": {"album": "Mix"}}
                ],
                "format": {"format_name": "mp3", "duration": "12.5",
                           "tags": {"title": "  Song Name  ", "artist": "The Artist", "TRACK": "3"}}
            }"#,
        )
        .unwrap();
        let p = probe_from_json(&mp3, Path::new("/tmp/xyrion-media-audio-x/tone.mp3")).unwrap();
        assert_eq!(p.format, "MP3");
        assert_eq!(p.mime, "audio/mpeg");
        assert_eq!(p.duration_s, Some(12.5));
        assert_eq!(p.title.as_deref(), Some("Song Name"));
        assert_eq!(p.artist.as_deref(), Some("The Artist"));
        assert_eq!(p.sample_rate, Some(44_100));
        assert_eq!(p.channels, Some(2));

        // FLAC: uppercase stream tags win over container tags; duration falls
        // back to the stream when the format has none; empty tags are ignored.
        let flac: Value = serde_json::from_str(
            r#"{
                "streams": [
                    {"codec_type": "audio", "codec_name": "flac", "sample_rate": 48000, "channels": 1,
                     "duration": "3.25",
                     "tags": {"TITLE": "Flac Song", "ARTIST": "Flac Artist", "album": "  "}}
                ],
                "format": {"format_name": "flac", "tags": {"TITLE": "Container Title"}}
            }"#,
        )
        .unwrap();
        let p = probe_from_json(&flac, Path::new("/tmp/xyrion-media-audio-x/tone.flac")).unwrap();
        assert_eq!(p.format, "FLAC");
        assert_eq!(p.mime, "audio/flac");
        assert_eq!(p.duration_s, Some(3.25));
        assert_eq!(p.title.as_deref(), Some("Flac Song"));
        assert_eq!(p.artist.as_deref(), Some("Flac Artist"));
        assert_eq!(p.sample_rate, Some(48_000));
        assert_eq!(p.channels, Some(1));

        // M4A container: major_brand tag drives the label; duration "N/A" -> None.
        let m4a: Value = serde_json::from_str(
            r#"{
                "streams": [
                    {"codec_type": "audio", "codec_name": "aac", "sample_rate": "48000", "channels": 2}
                ],
                "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "N/A",
                           "tags": {"major_brand": "M4A ", "title": "Branded"}}
            }"#,
        )
        .unwrap();
        let p = probe_from_json(&m4a, Path::new("/tmp/xyrion-media-audio-x/noext")).unwrap();
        assert_eq!(p.format, "M4A");
        assert_eq!(p.mime, "audio/mp4");
        assert_eq!(p.duration_s, None);
        assert_eq!(p.title.as_deref(), Some("Branded"));
        assert_eq!(p.artist, None);

        // No audio stream -> actionable error naming the file.
        let silent: Value = serde_json::from_str(
            r#"{"streams": [{"codec_type": "video", "codec_name": "h264"}], "format": {"format_name": "mp4"}}"#,
        )
        .unwrap();
        let err =
            probe_from_json(&silent, Path::new("/tmp/xyrion-media-audio-x/clip.mp4")).unwrap_err();
        assert!(
            err.message.contains("No audio stream found"),
            "{}",
            err.message
        );
        assert!(err.message.contains("clip.mp4"), "{}", err.message);

        // Duration 0 / negative is not a usable duration -> None.
        let zero_dur: Value = serde_json::from_str(
            r#"{"streams": [{"codec_type": "audio", "codec_name": "pcm_s16le", "sample_rate": "48000", "channels": 2}],
                "format": {"format_name": "wav", "duration": "0.000000"}}"#,
        )
        .unwrap();
        let p =
            probe_from_json(&zero_dur, Path::new("/tmp/xyrion-media-audio-x/zero.wav")).unwrap();
        assert_eq!(p.format, "WAV");
        assert_eq!(p.duration_s, None);
        assert_eq!(p.sample_rate, Some(48_000));
    }

    #[test]
    fn stderr_summary_and_decode_failure_messages_are_actionable() {
        // Bracketed component prefixes are stripped; first meaningful line wins.
        let err = "[in#0 @ 0x55a5d77d6f40] Failed to find two consecutive MPEG audio frames.\n[in#0 @ 0x55a5d77d6d00] Error opening input: Invalid data found when processing input";
        assert_eq!(
            summarize_stderr(err),
            "Failed to find two consecutive MPEG audio frames."
        );
        assert_eq!(summarize_stderr(""), "");
        assert_eq!(summarize_stderr("   \n\n"), "");
        // "To ignore this"/"Failed to set value"/generic last lines are skipped.
        let no_stream = "Stream map '' matches no streams.\nTo ignore this, add a trailing '?' to the map.\nFailed to set value '0:a:0' for option 'map': Invalid argument";
        assert_eq!(
            summarize_stderr(no_stream),
            "Stream map '' matches no streams."
        );
        // Long lines are capped.
        let long = "x".repeat(400);
        let summary = summarize_stderr(&long);
        assert_eq!(summary.chars().count(), 241);
        assert!(summary.ends_with('…'));

        // decode_failure wording.
        let m = decode_failure("noaudio.mp4", no_stream, false, Some(1));
        assert_eq!(m.message, "No audio stream found in 'noaudio.mp4'.");
        let m = decode_failure(
            "bad.mp3",
            "Failed to find two consecutive MPEG audio frames.",
            false,
            Some(183),
        );
        assert_eq!(
            m.message,
            "Could not decode audio 'bad.mp3': Failed to find two consecutive MPEG audio frames."
        );
        // ffmpeg exit 0 with empty output => empty audio, not a crash.
        let m = decode_failure("zero.wav", "", true, Some(0));
        assert_eq!(
            m.message,
            "Audio file contains no playable audio: 'zero.wav'."
        );
        // Non-zero exit with no stderr still names the exit code.
        let m = decode_failure("odd.wav", "", false, Some(7));
        assert!(m.message.contains("code 7"), "{}", m.message);
        let m = decode_failure("odd.wav", "", false, None);
        assert!(
            m.message.contains("Could not decode audio 'odd.wav'"),
            "{}",
            m.message
        );

        // too_long_error wording.
        let m = too_long_error("long.flac", Some(660.0));
        assert!(m.message.contains("too long"), "{}", m.message);
        assert!(m.message.contains("11:00"), "{}", m.message);
        assert!(m.message.contains("10:00"), "{}", m.message);
        assert!(m.message.contains("external player"), "{}", m.message);
        assert!(m.message.contains("long.flac"), "{}", m.message);
        let m = too_long_error("long.flac", None);
        assert!(
            m.message.contains("too long") && m.message.contains("10:00"),
            "{}",
            m.message
        );
    }

    #[test]
    fn missing_tools_and_files_report_actionable_errors() {
        // Missing file: friendly "File not found", no tool needed.
        let missing = Path::new("/tmp/xyrion-media-audio-does-not-exist/never.mp3");
        let err = probe_file(missing).unwrap_err();
        assert!(err.message.contains("File not found"), "{}", err.message);
        let err = decode_file(missing).unwrap_err();
        assert!(err.message.contains("File not found"), "{}", err.message);

        // Directory instead of file.
        let dir = TempDir::new("dir");
        let err = probe_file(dir.path()).unwrap_err();
        assert!(
            err.message.contains("Not a regular file"),
            "{}",
            err.message
        );

        // Existing file + injected missing ffprobe -> actionable install hint.
        let file = dir.path().join("tiny.bin");
        fs::write(&file, b"not audio").unwrap();
        let err = probe_file_with(&file, None).unwrap_err();
        assert!(err.message.contains("ffprobe"), "{}", err.message);
        assert!(err.message.contains("not found"), "{}", err.message);
        assert!(err.message.contains("ffmpeg"), "{}", err.message);
        assert!(err.message.contains("tiny.bin"), "{}", err.message);

        // Existing file + injected missing ffmpeg -> actionable install hint.
        // (probe may succeed via real ffprobe or fail gracefully; either way the
        // missing-ffmpeg error must be the one surfaced.)
        let err = decode_file_with(&file, None).unwrap_err();
        assert!(
            err.message.contains("ffmpeg was not found"),
            "{}",
            err.message
        );
        assert!(err.message.contains("tiny.bin"), "{}", err.message);

        // Empty path.
        let err = probe_file(Path::new("")).unwrap_err();
        assert!(
            err.message.contains("No audio file path"),
            "{}",
            err.message
        );
    }

    #[test]
    fn player_rejects_empty_and_invalid_data_before_opening_a_device() {
        // No output device is touched for these: they must run (and pass) on
        // headless CI too.
        let empty = AudioData {
            samples: Vec::new(),
            sample_rate: 48_000,
            channels: 2,
            duration_s: 0.0,
            peaks: Vec::new(),
            format: "WAV".into(),
            mime: "audio/wav".into(),
            title: None,
            artist: None,
        };
        let err = AudioPlayer::new(empty)
            .err()
            .expect("empty data must be rejected");
        assert!(err.message.contains("Audio is empty"), "{}", err.message);

        // Partial frame only (1 sample with 2 channels) is still empty.
        let partial = AudioData {
            samples: vec![0.1],
            sample_rate: 48_000,
            channels: 2,
            duration_s: 0.0,
            peaks: Vec::new(),
            format: "WAV".into(),
            mime: "audio/wav".into(),
            title: None,
            artist: None,
        };
        let err = AudioPlayer::new(partial)
            .err()
            .expect("partial frame must be rejected");
        assert!(err.message.contains("Audio is empty"), "{}", err.message);

        // Invalid channels / sample rate.
        let mut bad = synthetic_audio(0.01, 48_000, 2, 0.01);
        bad.channels = 0;
        let err = AudioPlayer::new(bad)
            .err()
            .expect("zero channels must be rejected");
        assert!(err.message.contains("no channels"), "{}", err.message);

        let mut bad = synthetic_audio(0.01, 48_000, 2, 0.01);
        bad.sample_rate = 0;
        let err = AudioPlayer::new(bad)
            .err()
            .expect("zero rate must be rejected");
        assert!(err.message.contains("sample rate"), "{}", err.message);
    }

    // ── ffmpeg fixture tests (skip when ffmpeg/ffprobe are unavailable) ─────

    fn skip_no_ffmpeg(name: &str) -> bool {
        if ffmpeg_available() && ffprobe_available() {
            return false;
        }
        eprintln!("skipping {name}: ffmpeg/ffprobe not available");
        true
    }

    #[test]
    fn probe_generated_wav_mp3_and_flac() {
        if skip_no_ffmpeg("probe_generated_wav_mp3_and_flac") {
            return;
        }
        // Stereo 48 kHz 2 s WAV.
        let Some((_wav_dir, wav)) = fixture(
            "probe-wav",
            "tone.wav",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2:sample_rate=48000",
                "-ac",
                "2",
                "-c:a",
                "pcm_s16le",
            ],
        ) else {
            eprintln!("skipping probe WAV part: ffmpeg fixture could not be generated");
            return;
        };
        let p = probe_file(&wav).expect("probe wav");
        assert_eq!(p.format, "WAV");
        assert_eq!(p.mime, "audio/wav");
        assert!(
            (p.duration_s.expect("wav duration") - 2.0).abs() < 0.05,
            "{:?}",
            p.duration_s
        );
        assert_eq!(p.sample_rate, Some(48_000));
        assert_eq!(p.channels, Some(2));
        assert_eq!(p.title, None);
        assert_eq!(p.artist, None);

        // 44.1 kHz stereo MP3 with title/artist tags.
        let Some((_mp3_dir, mp3)) = fixture(
            "probe-mp3",
            "tone.mp3",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2:sample_rate=44100",
                "-ac",
                "2",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "128k",
                "-metadata",
                "title=Test Tone",
                "-metadata",
                "artist=Xyrion QA",
            ],
        ) else {
            eprintln!("skipping probe MP3 part: libmp3lame fixture could not be generated");
            return;
        };
        let p = probe_file(&mp3).expect("probe mp3");
        assert_eq!(p.format, "MP3");
        assert_eq!(p.mime, "audio/mpeg");
        assert!(
            (p.duration_s.expect("mp3 duration") - 2.0).abs() < 0.1,
            "{:?}",
            p.duration_s
        );
        assert_eq!(p.sample_rate, Some(44_100));
        assert_eq!(p.channels, Some(2));
        assert_eq!(p.title.as_deref(), Some("Test Tone"));
        assert_eq!(p.artist.as_deref(), Some("Xyrion QA"));

        // FLAC: ffmpeg writes uppercase TITLE/ARTIST tags for FLAC; the probe
        // must match tag keys case-insensitively.
        let Some((_flac_dir, flac)) = fixture(
            "probe-flac",
            "tone.flac",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1:sample_rate=48000",
                "-ac",
                "2",
                "-c:a",
                "flac",
                "-metadata",
                "TITLE=Flac Song",
                "-metadata",
                "ARTIST=Flac Artist",
            ],
        ) else {
            eprintln!("skipping probe FLAC part: ffmpeg fixture could not be generated");
            return;
        };
        let p = probe_file(&flac).expect("probe flac");
        assert_eq!(p.format, "FLAC");
        assert_eq!(p.mime, "audio/flac");
        assert!((p.duration_s.expect("flac duration") - 1.0).abs() < 0.05);
        assert_eq!(p.sample_rate, Some(48_000));
        assert_eq!(p.channels, Some(2));
        assert_eq!(p.title.as_deref(), Some("Flac Song"));
        assert_eq!(p.artist.as_deref(), Some("Flac Artist"));
    }

    #[test]
    fn decode_wav_to_stereo_48k_with_peaks() {
        if skip_no_ffmpeg("decode_wav_to_stereo_48k_with_peaks") {
            return;
        }
        let Some((_dir, wav)) = fixture(
            "decode-wav",
            "tone.wav",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2:sample_rate=48000",
                "-ac",
                "2",
                "-c:a",
                "pcm_s16le",
            ],
        ) else {
            eprintln!("skipping decode_wav test: ffmpeg fixture could not be generated");
            return;
        };
        let data = decode_file(&wav).expect("decode wav");
        assert_eq!(data.sample_rate, DECODE_SAMPLE_RATE);
        assert_eq!(data.channels, DECODE_CHANNELS);
        assert_eq!(data.format, "WAV");
        assert_eq!(data.mime, "audio/wav");
        assert_eq!(data.title, None);
        assert_eq!(data.artist, None);
        // Exactly 2 s of 48 kHz stereo frames (interleaved -> 4 samples/frame
        // per second... i.e. 96 000 frames = 192 000 f32 values).
        assert_eq!(
            data.samples.len(),
            192_000,
            "expected 2s * 48000 * 2 samples"
        );
        assert!((data.duration_s - 2.0).abs() < 1e-6);
        assert_eq!(data.samples.len() % data.channels as usize, 0);
        // Clamped / finite, and the mono->stereo sine is duplicated on L/R.
        assert!(data
            .samples
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        let peak_amp = data.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            (0.05..=1.0).contains(&peak_amp),
            "unexpected amplitude {peak_amp}"
        );
        for frame in (0..96_000).step_by(480) {
            let l = data.samples[frame * 2];
            let r = data.samples[frame * 2 + 1];
            assert!(
                (l - r).abs() < 1e-4,
                "stereo duplication broken at frame {frame}: {l} vs {r}"
            );
        }
        // Waveform peaks: 1000 bins, normalized 0..=1, loudest bin == 1.0.
        assert_eq!(data.peaks.len(), PEAK_BINS);
        assert!(data
            .peaks
            .iter()
            .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
        let max_peak = data.peaks.iter().copied().fold(0.0f32, f32::max);
        assert!((max_peak - 1.0).abs() < 1e-6, "max peak {max_peak}");
        let non_silent = data.peaks.iter().filter(|p| **p > 0.5).count();
        assert!(
            non_silent > 100,
            "expected a filled waveform, got {non_silent} loud bins"
        );
    }

    #[test]
    fn decode_mp3_resamples_to_48k_and_keeps_tags() {
        if skip_no_ffmpeg("decode_mp3_resamples_to_48k_and_keeps_tags") {
            return;
        }
        let Some((_dir, mp3)) = fixture(
            "decode-mp3",
            "tone.mp3",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2:sample_rate=44100",
                "-ac",
                "2",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "128k",
                "-metadata",
                "title=Test Tone",
                "-metadata",
                "artist=Xyrion QA",
            ],
        ) else {
            eprintln!("skipping decode_mp3 test: libmp3lame fixture could not be generated");
            return;
        };
        let data = decode_file(&mp3).expect("decode mp3");
        assert_eq!(data.sample_rate, 48_000, "decoded at 48 kHz");
        assert_eq!(data.channels, 2, "decoded stereo");
        assert_eq!(data.format, "MP3");
        assert_eq!(data.mime, "audio/mpeg");
        assert_eq!(data.title.as_deref(), Some("Test Tone"));
        assert_eq!(data.artist.as_deref(), Some("Xyrion QA"));
        // MP3 gapless trimming: ~2 s at 48 kHz stereo.
        assert!(
            (data.duration_s - 2.0).abs() < 0.15,
            "duration {}",
            data.duration_s
        );
        assert_eq!(data.samples.len() % 2, 0);
        assert_eq!(
            data.samples.len(),
            (data.duration_s * 48_000.0).round() as usize * 2
        );
        assert!(data
            .samples
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        // Mono source encoded as stereo: decoded L/R match.
        let mut max_lr_diff = 0.0f32;
        for frame in (0..data.samples.len() / 2).step_by(500) {
            let l = data.samples[frame * 2];
            let r = data.samples[frame * 2 + 1];
            max_lr_diff = max_lr_diff.max((l - r).abs());
        }
        assert!(
            max_lr_diff < 1e-3,
            "L/R should match for a mono source, diff {max_lr_diff}"
        );
        assert_eq!(data.peaks.len(), PEAK_BINS);
        assert!(data.peaks.iter().all(|p| (0.0..=1.0).contains(p)));
        let max_peak = data.peaks.iter().copied().fold(0.0f32, f32::max);
        assert!((max_peak - 1.0).abs() < 1e-6, "max peak {max_peak}");
    }

    #[test]
    fn decode_rejects_too_long_audio_with_actionable_error() {
        if skip_no_ffmpeg("decode_rejects_too_long_audio_with_actionable_error") {
            return;
        }
        // 11 minutes of silence in FLAC: tiny file, fast to generate, and the
        // duration cap rejects it from metadata before decoding.
        let Some((_dir, long)) = fixture(
            "decode-long",
            "long.flac",
            &[
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=8000:cl=mono",
                "-t",
                "660",
                "-c:a",
                "flac",
            ],
        ) else {
            eprintln!("skipping too-long test: ffmpeg fixture could not be generated");
            return;
        };
        let p = probe_file(&long).expect("probe long flac");
        assert_eq!(p.format, "FLAC");
        assert!(
            (p.duration_s.expect("long duration") - 660.0).abs() < 1.0,
            "{:?}",
            p.duration_s
        );
        let err = decode_file(&long).unwrap_err();
        assert!(err.message.contains("too long"), "{}", err.message);
        assert!(err.message.contains("11:00"), "{}", err.message);
        assert!(err.message.contains("10:00"), "{}", err.message);
        assert!(err.message.contains("external player"), "{}", err.message);
        assert!(err.message.contains("long.flac"), "{}", err.message);
    }

    #[test]
    fn decode_invalid_and_no_audio_inputs_fail_gracefully() {
        if skip_no_ffmpeg("decode_invalid_and_no_audio_inputs_fail_gracefully") {
            return;
        }
        let dir = TempDir::new("invalid");

        // Text renamed to .mp3: probe and decode both return actionable errors.
        let fake = dir.path().join("notaudio.mp3");
        fs::write(&fake, b"this is not an audio file\n").unwrap();
        let err = probe_file(&fake).unwrap_err();
        assert!(
            err.message
                .contains("Could not inspect audio 'notaudio.mp3'"),
            "{}",
            err.message
        );
        let err = decode_file(&fake).unwrap_err();
        assert!(
            err.message
                .contains("Could not decode audio 'notaudio.mp3'"),
            "{}",
            err.message
        );

        // Empty file.
        let empty = dir.path().join("empty.ogg");
        fs::write(&empty, b"").unwrap();
        let err = decode_file(&empty).unwrap_err();
        assert!(err.message.contains("empty.ogg"), "{}", err.message);

        // Header-only (0 s) WAV: ffmpeg exits 0 with no PCM -> "no playable audio".
        if let Some((_zero_dir, zero)) = fixture(
            "decode-zero",
            "zero.wav",
            &[
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                "0",
                "-c:a",
                "pcm_s16le",
            ],
        ) {
            let err = decode_file(&zero).unwrap_err();
            assert!(err.message.contains("no playable audio"), "{}", err.message);
            assert!(err.message.contains("zero.wav"), "{}", err.message);
        }

        // Video-only MP4: "No audio stream found" from both probe and decode.
        let Some((_vid_dir, video)) = fixture(
            "decode-noaudio",
            "noaudio.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=160x120:rate=10",
                "-c:v",
                "mpeg4",
            ],
        ) else {
            eprintln!("skipping no-audio MP4 part: ffmpeg fixture could not be generated");
            return;
        };
        let err = probe_file(&video).unwrap_err();
        assert!(
            err.message.contains("No audio stream found"),
            "{}",
            err.message
        );
        assert!(err.message.contains("noaudio.mp4"), "{}", err.message);
        let err = decode_file(&video).unwrap_err();
        assert!(
            err.message.contains("No audio stream found"),
            "{}",
            err.message
        );
        assert!(err.message.contains("noaudio.mp4"), "{}", err.message);
    }

    // ── playback test (gated: silent, default device only) ─────────────────

    /// Real cpal playback is gated twice: `XYRION_TEST_AUDIO=1` must be set and
    /// a default output device must be available; otherwise the test prints a
    /// skip note and returns. It always runs at volume `0.0` with a low-amplitude
    /// synthetic tone, so it is inaudible even if the gain were ignored; it
    /// never changes the system's default sink/source.
    #[test]
    fn player_playback_state_machine_with_default_device() {
        if std::env::var("XYRION_TEST_AUDIO").ok().as_deref() != Some("1") {
            eprintln!(
                "skipping AudioPlayer playback test: set XYRION_TEST_AUDIO=1 to enable (runs silently at volume 0)"
            );
            return;
        }
        if !output_device_available() {
            eprintln!("skipping AudioPlayer playback test: no default audio output device");
            return;
        }
        let data = synthetic_audio(2.0, 48_000, 2, 0.01);
        let mut player = match AudioPlayer::new(data) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "skipping AudioPlayer playback test: could not open output stream: {}",
                    e.message
                );
                return;
            }
        };
        // Zero gain before any playback starts: the whole test is silent.
        player.set_volume(0.0);
        assert_eq!(player.volume(), 0.0);
        assert!(!player.is_playing());
        assert!(!player.is_finished());
        assert!(!player.is_paused());
        assert!(player.position() <= 0.001);
        assert!((player.duration() - 2.0).abs() < 1e-6);
        assert_eq!(player.peaks().len(), PEAK_BINS);
        assert!(player.last_error().is_none());

        // Play: position advances.
        player.play().expect("play");
        assert!(player.is_playing());
        std::thread::sleep(Duration::from_millis(350));
        let pos = player.position();
        assert!(
            pos > 0.05,
            "position should advance while playing, got {pos}"
        );
        assert!(pos < 1.5, "position advanced too far: {pos}");

        // Pause: position holds after any in-flight block drains.
        player.pause();
        std::thread::sleep(Duration::from_millis(120));
        assert!(!player.is_playing());
        assert!(player.is_paused());
        let paused_at = player.position();
        std::thread::sleep(Duration::from_millis(180));
        let still = player.position();
        assert!(
            (still - paused_at).abs() < 0.01,
            "position should hold while paused: {paused_at} -> {still}"
        );

        // Resume: position keeps advancing from where it paused.
        player.play().expect("resume");
        assert!(player.is_playing());
        std::thread::sleep(Duration::from_millis(300));
        let resumed = player.position();
        assert!(
            resumed > paused_at + 0.05,
            "resume should advance from {paused_at}, got {resumed}"
        );
        assert!(!player.is_paused());

        // Seek while playing: position jumps immediately, playback continues.
        player.seek(1.5);
        let after_seek = player.position();
        assert!(
            (after_seek - 1.5).abs() < 0.05,
            "seek position {after_seek} should be ~1.5"
        );
        assert!(player.is_playing());

        // Natural finish: from 1.5 s, the remaining 0.5 s finishes quickly.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !player.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            player.is_finished(),
            "playback should finish; position={} playing={}",
            player.position(),
            player.is_playing()
        );
        assert!(!player.is_playing());
        assert!(
            (player.position() - 2.0).abs() < 0.02,
            "position at end: {}",
            player.position()
        );

        // Play after finish restarts from 0.
        player.play().expect("replay");
        assert!(player.is_playing());
        std::thread::sleep(Duration::from_millis(250));
        let replay_pos = player.position();
        assert!(
            (0.03..1.5).contains(&replay_pos),
            "replay should restart near 0, got {replay_pos}"
        );

        // Stop: rewinds, clears playing/finished.
        player.stop();
        assert!(!player.is_playing());
        assert!(!player.is_finished());
        assert!(player.position() <= 0.001);
        assert!((player.duration() - 2.0).abs() < 1e-6);

        // Toggle covers play -> pause -> play.
        player.toggle();
        assert!(player.is_playing());
        player.toggle();
        assert!(!player.is_playing());
        assert!(player.is_paused());
        player.stop();

        // Boundary seeks never panic and clamp.
        player.seek(-5.0);
        assert!(player.position() <= 0.001);
        player.seek(f64::NAN);
        assert_eq!(player.position(), 0.0);
        player.seek(f64::INFINITY);
        assert!(player.is_finished());
        assert!(!player.is_playing());
        assert!((player.position() - 2.0).abs() < 0.02);
        player.seek(0.5);
        assert!(!player.is_finished());
        assert!((player.position() - 0.5).abs() < 0.02);
        drop(player);

        // Very short audio (a handful of frames) plays and finishes cleanly.
        let short = synthetic_audio(0.002, 48_000, 2, 0.01);
        if let Ok(mut p) = AudioPlayer::new(short) {
            p.set_volume(0.0);
            p.play().expect("short play");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !p.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(p.is_finished(), "short clip should finish");
            assert!((p.position() - p.duration()).abs() < 0.01);
            p.stop();
            assert!(!p.is_finished());
            assert!(p.position() <= 0.001);
        }
    }
}
