//! Voice I/O for Xyrion: microphone capture, local STT (whisper.cpp via `whisper-rs`)
//! and local TTS (Piper sidecar + cpal playback with a `pw-play`/`paplay`/`aplay` fallback).
//!
//! Public surface used by the backend worker:
//!
//! * [`record_utterance`] — records one spoken utterance (mono 16 kHz f32 samples) and
//!   drives `shared.level` with the microphone RMS while recording.
//! * [`transcribe`] — turns those 16 kHz samples into trimmed text using Whisper.
//! * [`speak`] — synthesises `text` with Piper and plays it, driving `shared.level` with
//!   the playback amplitude. Honours `shared.cancel` (barge-in / stop button).
//! * [`stt_model_path`], [`tts_model_path`], [`find_piper`] — path resolution helpers used
//!   by prompts, the settings UI and `xyrion selftest`.
//!
//! This module deliberately does not log activity, does not change `AssistantState` and
//! never clears `shared.cancel`; the backend owns those concerns. The only shared field
//! touched here is `shared.level` (the orb amplitude), together with reading `cancel`.

use crate::config::{AppPaths, AudioConfig, VoiceConfig};
use crate::state::{with_shared, AssistantState, BackendMsg, BackendTx, Shared, VoiceOption};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, Host, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// Sample rate expected by Whisper and produced by [`record_utterance`].
const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Give up listening when nobody starts speaking within this window.
const NO_SPEECH_TIMEOUT_MS: u64 = 10_000;
/// Recording poll interval. Short enough for a responsive orb, long enough to keep
/// CPU and lock traffic negligible.
const RECORD_POLL_MS: u64 = 30;
/// Playback watcher poll interval.
const PLAYBACK_POLL_MS: u64 = 25;
/// How long to wait for the next output callback before declaring the stream stalled.
const PLAYBACK_STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Small drain window after the last sample was handed to the device, so the final
/// syllable is not cut off when the stream is dropped.
const PLAYBACK_DRAIN_GRACE: Duration = Duration::from_millis(120);
/// Hard cap for a single TTS playback (piper synthesis has its own budget).
const MAX_PLAYBACK_DURATION: Duration = Duration::from_secs(120);
/// Budget for one Piper synthesis attempt.
const PIPER_SYNTHESIS_TIMEOUT: Duration = Duration::from_secs(60);
/// Utterances shorter than this after trimming are treated as noise (0.3 s @ 16 kHz).
const MIN_UTTERANCE_SAMPLES: usize = 4_800;
/// Amplification applied to RMS before clamping to the orb's `0..=1` level range.
const LEVEL_GAIN: f32 = 6.0;

const PIPER_SEARCH_HINT: &str = "PATH, ~/.local/bin, ~/.cargo/bin, ~/.local/share/xyrion/piper-venv/bin and ~/.local/share/xyrion/bin";

// ---------------------------------------------------------------------------
// Adaptive noise floor VAD
// ---------------------------------------------------------------------------
//
// A fixed RMS threshold is fragile: mics with AGC or audible ambient noise can
// sit above `audio.vad_threshold` (default 0.02) all the time, so the wake
// listener treats noise as speech forever and push-to-talk never sees silence.
//
// Each capture starts with a ~240 ms calibration window whose two quietest
// chunks estimate the ambient noise floor; the effective threshold is
// `max(vad_threshold, low2avg * 1.8 + 0.005)` capped so a noisy calibration
// (e.g. speech already in progress) cannot hide the speech. The estimate adapts
// slowly while waiting and freezes once speech starts. The captured buffer
// always includes the calibration window, so speech that starts immediately is
// still transcribed.

/// Number of ~30 ms non-silent chunks used for the start-of-capture calibration window.
const CALIBRATION_CHUNKS: u32 = 8;
/// Upper bound (in polls) for calibration while the capture stream delivers
/// startup silence/zeros (e.g. 100–300 ms before PipeWire/ALSA starts flowing).
const CALIBRATION_MAX_CHUNKS: u32 = 40;
/// Chunks quieter than this during calibration are treated as stream startup /
/// digital silence rather than as an ambient measurement of zero.
const CALIBRATION_SILENCE_RMS: f32 = 0.0008;
/// Debug logging for recording/transcription latency when set to a non-zero value.
fn record_debug() -> bool {
    std::env::var("XYRION_VOICE_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Effective VAD threshold for a measured ambient noise floor. The configured
/// `vad_threshold` is treated as a minimum; the noise floor lifts it above the
/// ambient RMS while a cap keeps a noisy calibration chunk from drowning speech.
fn vad_threshold_for(base: f32, noise: Option<f32>) -> f32 {
    let base = if base.is_finite() {
        base.clamp(0.001, 1.0)
    } else {
        0.02
    };
    match noise {
        Some(n) if n.is_finite() && n > 0.0 => {
            let adaptive = n * 1.8 + 0.005;
            let cap = (base + 0.06).max(n * 1.35 + 0.004);
            base.max(adaptive.min(cap)).clamp(0.001, 1.0)
        }
        _ => base,
    }
}

/// Tracks the ambient noise floor for one capture. Each capture begins with a
/// ~240 ms calibration window whose lowest chunks estimate the noise floor; this
/// avoids both stale cached floors and a noisy calibration hiding speech. While
/// waiting for speech the estimate adapts slowly; once speech starts it freezes.
struct NoiseTracker {
    value: Option<f32>,
    samples: u32,
    seen: u32,
    lowest: [f32; 2],
    peak: f32,
}

impl NoiseTracker {
    fn new() -> Self {
        Self {
            value: None,
            samples: 0,
            seen: 0,
            lowest: [f32::INFINITY; 2],
            peak: 0.0,
        }
    }

    fn is_calibrating(&self) -> bool {
        self.value.is_none()
    }

    /// Peak chunk RMS seen during calibration (used to notice speech that began
    /// inside the calibration window; the captured buffer still contains it).
    fn calibration_peak(&self) -> f32 {
        self.peak
    }

    /// Accumulate the initial calibration chunks; returns true once calibrated.
    /// Startup silence/zeros are skipped so a new stream (whose audio takes a few
    /// polls to start flowing) does not calibrate the noise floor to zero; if the
    /// stream stays silent for `CALIBRATION_MAX_CHUNKS` we fall back to silence.
    fn calibrate(&mut self, rms: f32) -> bool {
        let rms = if rms.is_finite() { rms.max(0.0) } else { 0.0 };
        self.seen += 1;
        if rms >= CALIBRATION_SILENCE_RMS {
            self.samples += 1;
            self.peak = self.peak.max(rms);
            // Track the two quietest chunks; their average estimates the ambient floor
            // even when speech starts inside the calibration window.
            if rms < self.lowest[0] {
                self.lowest[1] = self.lowest[0];
                self.lowest[0] = rms;
            } else if rms < self.lowest[1] {
                self.lowest[1] = rms;
            }
        }
        if self.samples >= CALIBRATION_CHUNKS || self.seen >= CALIBRATION_MAX_CHUNKS {
            let (a, b) = (self.lowest[0], self.lowest[1]);
            let low = if b.is_finite() {
                (a + b) * 0.5
            } else if a.is_finite() {
                a
            } else {
                0.0005
            };
            let value = low.clamp(0.0005, 0.5);
            self.value = Some(value);
            true
        } else {
            false
        }
    }

    /// Feed a chunk measured while nobody is speaking.
    fn observe_ambient(&mut self, rms: f32) {
        if let Some(v) = self.value {
            let next = if rms < v {
                v * 0.6 + rms * 0.4
            } else {
                v * 0.96 + rms * 0.04
            };
            let next = next.clamp(0.0005, 0.5);
            self.value = Some(next);
        }
    }

    fn threshold(&self, base: f32) -> f32 {
        vad_threshold_for(base, self.value)
    }
}

// ===========================================================================
// Public API
// ===========================================================================

/// Record one utterance from the configured/default microphone.
///
/// The returned audio is mono, 16 kHz, `f32` in `[-1, 1]`, with leading/trailing
/// near-silence trimmed. Recording stops when:
///
/// * speech was detected and silence has lasted `audio.silence_ms`, or
/// * `audio.max_record_ms` has elapsed, or
/// * no speech started within ~10 seconds, or
/// * `shared.cancel` became set (stop button / barge-in).
///
/// `shared.level` is updated with the microphone RMS (`(rms * 6).clamp(0, 1)`)
/// while recording and reset to `0` before returning. An empty vector means
/// "nothing worth transcribing" and is not an error.
pub fn record_utterance(
    shared: &Shared,
    paths: &AppPaths,
    audio: &AudioConfig,
) -> Result<Vec<f32>, String> {
    record_utterance_until(shared, paths, audio, Arc::new(AtomicBool::new(false)))
}

/// Like [`record_utterance`], but stops early (keeping the audio captured so far)
/// when `finish` becomes true. Used by the backend's `FinishListening` message
/// (Enter/Send while still listening): recording ends, the recorded audio is
/// transcribed and sent automatically.
pub fn record_utterance_until(
    shared: &Shared,
    paths: &AppPaths,
    audio: &AudioConfig,
    finish: Arc<AtomicBool>,
) -> Result<Vec<f32>, String> {
    // Kept for API symmetry with the other voice entry points; recording needs no paths.
    let _ = paths;
    let result = record_utterance_inner(shared, audio, Some(&finish));
    // Always leave the orb at rest, including on errors and cancellation.
    set_level(shared, 0.0);
    result
}

/// Transcribe 16 kHz mono `f32` audio with `whisper-rs`.
///
/// The Whisper context is cached per model path, so only the first call pays the
/// model-loading cost. Returns trimmed text (`""` when nothing was recognised).
/// Language `"auto"` (or empty) lets Whisper detect the language; any other value
/// is passed as a Whisper language code such as `"id"` or `"en"`.
pub fn transcribe(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    samples: &[f32],
) -> Result<String, String> {
    // Transcription does not drive the orb; the backend owns state/activity logging.
    let _ = shared;
    transcribe_inner(paths, voice, samples)
}

/// Text-to-speech with Piper and playback through cpal, falling back to an external
/// player (`pw-play`, `paplay`, `aplay`) when cpal playback cannot be used.
///
/// Piper receives `text` on stdin and writes a temporary WAV (removed on every exit
/// path). While the audio plays, `shared.level` is updated from the output RMS so
/// the orb reacts to speech; it is reset to `0` before returning. `shared.cancel`
/// is checked throughout synthesis and playback: when set, the child process/stream
/// is stopped promptly and `Ok(())` is returned. `shared.cancel` is never cleared
/// here — the backend resets it at the start of the next turn.
pub fn speak(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    text: &str,
    language: &str,
) -> Result<(), String> {
    let result = speak_inner(shared, paths, voice, audio, text, language);
    // Always leave the orb at rest, including on errors and cancellation.
    set_level(shared, 0.0);
    result
}

/// Resolve the Whisper GGML model path (`voice.stt_model`, or the default under the
/// app data dir when the setting is empty). `~` is expanded.
pub fn stt_model_path(paths: &AppPaths, voice: &VoiceConfig) -> PathBuf {
    let raw = voice.stt_model.trim();
    if raw.is_empty() {
        paths.default_stt_model()
    } else {
        crate::config::expand_tilde(raw)
    }
}

/// Resolve the Piper `.onnx` voice path (`voice.tts_model`, or the default under the
/// app data dir when the setting is empty). `~` is expanded.
pub fn tts_model_path(paths: &AppPaths, voice: &VoiceConfig) -> PathBuf {
    let raw = voice.tts_model.trim();
    if raw.is_empty() {
        paths.default_tts_model()
    } else {
        crate::config::expand_tilde(raw)
    }
}

/// Locate the Piper executable.
///
/// * Empty or `"piper"` → search `PATH`, then `~/.local/bin`, `~/.cargo/bin`,
///   `~/.local/share/xyrion/piper-venv/bin`, `~/.local/share/xyrion/bin`.
/// * A value containing `/` (including `~/...`) → only that exact path is checked.
/// * Any other name → search `PATH` first, then the same extra directories.
///
/// Only regular executable files are returned.
pub fn find_piper(binary: &str) -> Option<PathBuf> {
    let raw = binary.trim();
    let name = if raw.is_empty() { "piper" } else { raw };
    let expanded = crate::config::expand_tilde(name);

    // An explicit path (absolute, relative with a slash, or tilde-prefixed) is used as-is.
    if name.contains('/') {
        return is_executable(&expanded).then_some(expanded);
    }

    if let Some(found) = find_in_path(name) {
        return Some(found);
    }

    let home = home_dir();
    let candidates = [
        home.join(".local/bin").join(name),
        home.join(".cargo/bin").join(name),
        home.join(".local/share/xyrion/piper-venv/bin").join(name),
        home.join(".local/share/xyrion/bin").join(name),
    ];
    candidates
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

// ===========================================================================
// Shared-state helpers
// ===========================================================================

/// Write `shared.level` (clamped to the orb's `0..=1` range) and request a repaint.
fn set_level(shared: &Shared, level: f32) {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    with_shared(shared, |state| {
        state.level = level;
    });
}

/// Set `shared.level` and read `shared.cancel` in one short critical section.
/// Returns `true` when cancellation was requested.
fn set_level_and_check_cancel(shared: &Shared, level: f32) -> bool {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    with_shared(shared, |state| {
        state.level = level;
        state.cancel.load(Ordering::Relaxed)
    })
}

/// Read `shared.cancel` without touching the level.
fn is_cancelled(shared: &Shared) -> bool {
    let guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.cancel.load(Ordering::Relaxed)
}

// ===========================================================================
// Audio device selection
// ===========================================================================

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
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

/// Search `PATH` for an executable without applying the Piper-specific fallback dirs.
fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Human-readable name for a device. Never panics on backends whose `Display` fails.
fn device_label(device: &Device) -> String {
    match device.description() {
        Ok(desc) if !desc.name().trim().is_empty() => desc.name().to_string(),
        _ => match device.id() {
            Ok(id) => id.to_string(),
            Err(_) => "<unknown audio device>".to_string(),
        },
    }
}

/// Case-insensitive substring match against a device's name, manufacturer, driver,
/// interface address, extended description and ID. Including the ALSA PCM id in the
/// haystack lets settings like `"pipewire"`, `"default"` or `"hw:1"` match even when
/// the friendly name differs.
fn device_matches(device: &Device, wanted_lower: &str) -> bool {
    let mut haystack = String::new();
    if let Ok(desc) = device.description() {
        haystack.push_str(desc.name());
        haystack.push('\n');
        if let Some(manufacturer) = desc.manufacturer() {
            haystack.push_str(manufacturer);
            haystack.push('\n');
        }
        if let Some(driver) = desc.driver() {
            haystack.push_str(driver);
            haystack.push('\n');
        }
        if let Some(address) = desc.address() {
            haystack.push_str(address);
            haystack.push('\n');
        }
        for line in desc.extended() {
            haystack.push_str(line);
            haystack.push('\n');
        }
    }
    if let Ok(id) = device.id() {
        haystack.push_str(&id.to_string());
    }
    haystack.to_lowercase().contains(wanted_lower)
}

fn format_available(names: &[String]) -> String {
    if names.is_empty() {
        "(none found)".to_string()
    } else {
        names.join(", ")
    }
}

/// Pick the input device: default when `wanted` is empty, otherwise the first device
/// whose name/driver/id contains `wanted` (case-insensitive). A requested name that
/// does not exist is an error listing the available input devices.
fn select_input_device(host: &Host, wanted: &str) -> Result<Device, String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return host.default_input_device().ok_or_else(|| {
            "No microphone/input device is available. Connect a microphone or set \
             audio.input_device in ~/.config/xyrion/config.toml."
                .to_string()
        });
    }
    let wanted_lower = wanted.to_lowercase();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Could not list microphone/input devices: {e}"))?;
    let mut available: Vec<String> = Vec::new();
    let mut found: Option<Device> = None;
    for device in devices {
        let label = device_label(&device);
        if !available.contains(&label) {
            available.push(label);
        }
        if found.is_none() && device_matches(&device, &wanted_lower) {
            found = Some(device);
        }
    }
    found.ok_or_else(|| {
        format!(
            "Input device '{wanted}' was not found. Available input devices: {}. \
             Update audio.input_device in ~/.config/xyrion/config.toml or leave it empty for the default.",
            format_available(&available)
        )
    })
}

/// Pick the output device: default when `wanted` is empty, otherwise the first device
/// whose name/driver/id contains `wanted` (case-insensitive).
///
/// A requested name that does not exist is a fatal playback error (the external-player
/// fallback is not attempted, because playing through the default sink would silently
/// ignore the user's device choice). Missing default devices and stream failures are
/// recoverable and may fall back to `pw-play`/`paplay`/`aplay`.
fn select_output_device(host: &Host, wanted: &str) -> Result<Device, PlaybackError> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return host.default_output_device().ok_or_else(|| {
            PlaybackError::recoverable(
                "No audio output device is available (the system reports no default output device).",
            )
        });
    }
    let wanted_lower = wanted.to_lowercase();
    let devices = host
        .output_devices()
        .map_err(|e| PlaybackError::fatal(format!("Could not list audio output devices: {e}")))?;
    let mut available: Vec<String> = Vec::new();
    let mut found: Option<Device> = None;
    for device in devices {
        let label = device_label(&device);
        if !available.contains(&label) {
            available.push(label);
        }
        if found.is_none() && device_matches(&device, &wanted_lower) {
            found = Some(device);
        }
    }
    found.ok_or_else(|| {
        PlaybackError::fatal(format!(
            "Output device '{wanted}' was not found. Available output devices: {}. \
             Update audio.output_device in ~/.config/xyrion/config.toml or leave it empty for the default.",
            format_available(&available)
        ))
    })
}

// ===========================================================================
// DSP helpers (mono conversion, resampling, RMS, trimming)
// ===========================================================================

/// Map an RMS value into the orb's `0..=1` level range.
fn rms_to_level(rms: f32) -> f32 {
    if rms.is_finite() {
        (rms * LEVEL_GAIN).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// RMS of a slice of mono samples.
fn rms_slice(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut energy = 0.0f64;
    for &sample in samples {
        energy += (sample as f64) * (sample as f64);
    }
    (energy / samples.len() as f64).sqrt() as f32
}

/// RMS of interleaved multi-channel audio, downmixed by averaging channels per frame.
/// Only complete frames are considered.
fn rms_interleaved(interleaved: &[f32], channels: usize) -> f32 {
    if channels == 0 || interleaved.is_empty() {
        return 0.0;
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return 0.0;
    }
    let mut energy = 0.0f64;
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += interleaved[base + channel];
        }
        let mono = sum / channels as f32;
        energy += (mono as f64) * (mono as f64);
    }
    (energy / frames as f64).sqrt() as f32
}

/// Average interleaved channels down to mono. Only complete frames are kept.
fn downmix_interleaved(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels == 0 || interleaved.is_empty() {
        return Vec::new();
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return Vec::new();
    }
    if channels == 1 {
        return interleaved[..frames].to_vec();
    }
    let mut mono = Vec::with_capacity(frames);
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += interleaved[base + channel];
        }
        mono.push(sum / channels as f32);
    }
    mono
}

/// Resample mono audio between arbitrary sample rates.
///
/// * Downsampling: box-filter decimation — each output sample is the average of the
///   input span it covers, which suppresses aliasing before samples are dropped.
/// * Upsampling: linear interpolation between neighbouring input samples.
///
/// An empty/zero-rate input yields an empty vector. A non-empty input always yields
/// at least one output sample.
fn resample_audio(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * (to_rate as f64) / (from_rate as f64))
        .round()
        .max(1.0) as usize;

    if to_rate < from_rate {
        let step = from_rate as f64 / to_rate as f64;
        let mut out = Vec::with_capacity(out_len);
        for index in 0..out_len {
            let start = index as f64 * step;
            let end = ((index + 1) as f64 * step).min(input.len() as f64);
            let first = start.floor() as usize;
            let last = (end.ceil() as usize).min(input.len());
            if first >= last || first >= input.len() {
                out.push(0.0);
            } else {
                let sum: f32 = input[first..last].iter().sum();
                out.push(sum / (last - first) as f32);
            }
        }
        out
    } else {
        let ratio = from_rate as f64 / to_rate as f64;
        let last_index = input.len() - 1;
        let mut out = Vec::with_capacity(out_len);
        for index in 0..out_len {
            let position = index as f64 * ratio;
            let lower = position.floor() as usize;
            if lower >= last_index {
                out.push(input[last_index]);
            } else {
                let fraction = (position - lower as f64) as f32;
                let a = input[lower];
                let b = input[lower + 1];
                out.push(a + (b - a) * fraction);
            }
        }
        out
    }
}

/// Trim leading and trailing near-silence, keeping a short pre/post roll so word
/// onsets and tails are not clipped. `threshold` is an RMS value; frames are 20 ms.
/// Returns the input unchanged when no frame exceeds the threshold.
fn trim_near_silence(input: &[f32], sample_rate: u32, threshold: f32) -> Vec<f32> {
    if input.is_empty() || sample_rate == 0 {
        return input.to_vec();
    }
    let frame_len = ((sample_rate as usize) / 50).max(1); // 20 ms
    let threshold = if threshold.is_finite() {
        threshold.clamp(0.001, 1.0)
    } else {
        0.005
    };

    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    for (index, frame) in input.chunks(frame_len).enumerate() {
        if frame.is_empty() {
            continue;
        }
        if rms_slice(frame) > threshold {
            if first.is_none() {
                first = Some(index);
            }
            last = Some(index);
        }
    }
    let (Some(first), Some(last)) = (first, last) else {
        return input.to_vec();
    };

    let pre_roll = (sample_rate as usize) / 10; // 100 ms
    let post_roll = (sample_rate as usize) * 15 / 100; // 150 ms
    let start = first.saturating_mul(frame_len).saturating_sub(pre_roll);
    let end = ((last + 1) * frame_len + post_roll).min(input.len());
    if start < end {
        input[start..end].to_vec()
    } else {
        input.to_vec()
    }
}

fn normalize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

/// Keep at most the last `max` characters (adding a leading ellipsis when cut). Used for
/// child-process stderr, where the actual error is at the end of a Python traceback or
/// argparse message.
fn tail_chars(text: &str, max: usize) -> String {
    let text = text.trim();
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let mut out = String::from("…");
    out.extend(chars[chars.len() - max..].iter());
    out
}

// ===========================================================================
// Recording
// ===========================================================================

fn record_utterance_inner(
    shared: &Shared,
    audio: &AudioConfig,
    finish: Option<&AtomicBool>,
) -> Result<Vec<f32>, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let label = device_label(&device);
    let supported = device.default_input_config().map_err(|e| {
        format!("Could not read the input configuration of microphone '{label}': {e}")
    })?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 {
        return Err(format!(
            "Microphone '{label}' reported zero channels; cannot record."
        ));
    }
    if input_rate == 0 {
        return Err(format!(
            "Microphone '{label}' reported a zero sample rate; cannot record."
        ));
    }

    // Interleaved f32 samples appended by the audio callback.
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(
        (input_rate as usize)
            .saturating_mul(channels)
            .min(2_000_000),
    )));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("Could not start microphone capture on '{label}': {e}"))?;

    let vad_base = if audio.vad_threshold.is_finite() {
        audio.vad_threshold.clamp(0.001, 1.0)
    } else {
        0.02
    };
    let silence_ms = audio.silence_ms;
    let max_record_ms = audio.max_record_ms;

    let started = Instant::now();
    let mut noise = NoiseTracker::new();
    let mut effective_threshold = noise.threshold(vad_base);
    let mut has_speech = false;
    let mut last_speech = started;
    let mut processed = 0usize;
    let mut last_measured_rms = 0.0f32;
    let mut smoothed_level = 0.0f32;
    let mut loop_error: Option<String> = None;
    let mut finish_requested = false;

    // The loop yields `true` when `shared.cancel` requested cancellation.
    let cancelled: bool = loop {
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));

        // Snapshot the new samples since the previous poll and compute their RMS.
        let (new_rms, total) = {
            let guard = interleaved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let total = guard.len();
            let start = processed.min(total);
            let rms = rms_interleaved(&guard[start..total], channels);
            (rms, total)
        };
        let got_new = total > processed;
        processed = total;

        let now = Instant::now();
        let elapsed = now.duration_since(started);

        // Speech detection uses only freshly arrived samples, so a stalled callback can
        // never keep resetting `last_speech`. Ambient noise raises the effective
        // threshold above the configured minimum.
        if got_new {
            if noise.is_calibrating() {
                if noise.calibrate(new_rms) {
                    effective_threshold = noise.threshold(vad_base);
                    // Speech may have started inside the calibration window; the
                    // captured buffer has it, so mark speech and let the silence
                    // timer run from here.
                    if noise.calibration_peak() > effective_threshold {
                        has_speech = true;
                        last_speech = now;
                    }
                    if record_debug() {
                        eprintln!(
                            "xyrion record: calibrated noise={:.4} threshold={:.4} peak={:.4} speech={} after {}ms",
                            noise.value.unwrap_or(0.0),
                            effective_threshold,
                            noise.calibration_peak(),
                            has_speech,
                            elapsed.as_millis()
                        );
                    }
                } else {
                    effective_threshold = noise.threshold(vad_base);
                }
            } else if !has_speech {
                noise.observe_ambient(new_rms);
                effective_threshold = noise.threshold(vad_base);
            }
        }
        if got_new && !noise.is_calibrating() && new_rms > effective_threshold {
            has_speech = true;
            last_speech = now;
        }

        // Smooth the orb level; between callbacks hold the last RMS (gently decaying)
        // instead of dropping to zero, which would make the orb flicker on devices with
        // long callback periods.
        if got_new {
            last_measured_rms = new_rms;
        } else {
            last_measured_rms *= 0.85;
        }
        let target = rms_to_level(last_measured_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            break true;
        }
        // "Finish listening" (Enter/Send while still listening): stop capturing but
        // keep the audio we already have; the caller transcribes & sends it.
        if finish.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            finish_requested = true;
            break false;
        }

        // Fatal stream errors are recorded by the error callback.
        let fatal = stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            loop_error = Some(err);
            break false;
        }

        if has_speech && now.duration_since(last_speech).as_millis() as u64 >= silence_ms {
            break false;
        }
        if elapsed.as_millis() as u64 >= max_record_ms {
            break false;
        }
        if !has_speech && elapsed.as_millis() as u64 >= NO_SPEECH_TIMEOUT_MS {
            break false;
        }
    };

    // Stop capture before taking the buffer so no callback can append afterwards.
    drop(stream);
    let interleaved_data = {
        let mut guard = interleaved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    };

    if record_debug() {
        eprintln!(
            "xyrion record: stop cancelled={} finish={} speech={} elapsed={}ms samples={} threshold={:.4}",
            cancelled,
            finish_requested,
            has_speech,
            started.elapsed().as_millis(),
            interleaved_data.len(),
            effective_threshold
        );
    }
    if let Some(err) = loop_error {
        return Err(format!("Microphone capture on '{label}' failed: {err}"));
    }
    // `finish_requested` only shortens a recording that already contains speech;
    // pressing Enter on a silent recording must not transcribe ambient noise.
    if cancelled || !has_speech {
        return Ok(Vec::new());
    }

    // Downmix, resample to 16 kHz and trim near-silence.
    let mono = downmix_interleaved(&interleaved_data, channels);
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
    if mono_16k.is_empty() {
        return Ok(Vec::new());
    }
    let trim_threshold = (effective_threshold * 0.55).max(0.006);
    let trimmed = trim_near_silence(&mono_16k, TARGET_SAMPLE_RATE, trim_threshold);
    if trimmed.len() < MIN_UTTERANCE_SAMPLES {
        return Ok(Vec::new());
    }
    Ok(trimmed)
}

/// Build the capture stream for the device's native sample format, converting every
/// sample to `f32` in the callback.
fn build_input_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    sink: Arc<Mutex<Vec<f32>>>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String> {
    match format {
        SampleFormat::F32 => build_input::<f32>(device, config, sink, err_slot),
        SampleFormat::F64 => build_input::<f64>(device, config, sink, err_slot),
        SampleFormat::I8 => build_input::<i8>(device, config, sink, err_slot),
        SampleFormat::I16 => build_input::<i16>(device, config, sink, err_slot),
        SampleFormat::I24 => build_input::<cpal::I24>(device, config, sink, err_slot),
        SampleFormat::I32 => build_input::<i32>(device, config, sink, err_slot),
        SampleFormat::I64 => build_input::<i64>(device, config, sink, err_slot),
        SampleFormat::U8 => build_input::<u8>(device, config, sink, err_slot),
        SampleFormat::U16 => build_input::<u16>(device, config, sink, err_slot),
        SampleFormat::U24 => build_input::<cpal::U24>(device, config, sink, err_slot),
        SampleFormat::U32 => build_input::<u32>(device, config, sink, err_slot),
        other => Err(format!(
            "Unsupported microphone sample format '{other}'. Set a different audio.input_device."
        )),
    }
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    sink: Arc<Mutex<Vec<f32>>>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let error_callback = make_stream_error_callback(err_slot);
    let data_callback = move |input: &[T], _: &cpal::InputCallbackInfo| {
        let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend(input.iter().map(|sample| f32::from_sample(*sample)));
    };
    device
        .build_input_stream::<T, _, _>(config.clone(), data_callback, error_callback, None)
        .map_err(|e| format!("Could not open microphone stream: {e}"))
}

/// Error callback shared by input and output streams. Transient events (xruns, denied
/// real-time promotion, automatic device rerouting) are ignored; everything else is
/// stored so the watcher loop can abort and fall back / report.
fn make_stream_error_callback(
    slot: Arc<Mutex<Option<String>>>,
) -> impl FnMut(cpal::Error) + Send + 'static {
    move |err: cpal::Error| {
        use cpal::ErrorKind;
        if matches!(
            err.kind(),
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
        ) {
            return;
        }
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(err.to_string());
        }
    }
}

// ===========================================================================
// Speech-to-text (whisper-rs)
// ===========================================================================

type WhisperCache = Mutex<HashMap<PathBuf, Arc<WhisperContext>>>;

/// Loaded Whisper contexts keyed by (canonical) model path. `WhisperContext` is
/// `Send + Sync` in whisper-rs 0.16 (the inner context is an `Arc`), so contexts can
/// be shared between calls/threads; each transcription creates its own state.
static WHISPER_CONTEXTS: OnceLock<WhisperCache> = OnceLock::new();

/// whisper.cpp's logging is redirected through whisper-rs' hooks once. Debug builds
/// of `whisper-rs-sys` compile whisper.cpp with `WHISPER_DEBUG`, which dumps every
/// decoder token to stderr and slows transcription; with neither `log_backend` nor
/// `tracing_backend` enabled the hooks simply silence that output. Error paths in
/// this module return human-readable messages, so nothing useful is hidden.
static WHISPER_LOGGING: Once = Once::new();

fn init_whisper_logging() {
    WHISPER_LOGGING.call_once(whisper_rs::install_logging_hooks);
}

fn whisper_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8) as i32
}

fn whisper_context_for(path: &Path) -> Result<Arc<WhisperContext>, String> {
    init_whisper_logging();
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let cache = WHISPER_CONTEXTS.get_or_init(|| Mutex::new(HashMap::new()));

    {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(context) = guard.get(&key) {
            return Ok(context.clone());
        }
    }

    // Load outside the lock so a slow first load does not block other model paths.
    let loaded = WhisperContext::new_with_params(&key, WhisperContextParameters::default())
        .map_err(|e| {
            format!(
                "Failed to load Whisper STT model at {}: {e}",
                path.display()
            )
        })?;
    let loaded = Arc::new(loaded);

    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Another thread may have finished loading the same model meanwhile; keep one.
    if let Some(existing) = guard.get(&key) {
        return Ok(existing.clone());
    }
    guard.insert(key, loaded.clone());
    Ok(loaded)
}

fn transcribe_inner(
    paths: &AppPaths,
    voice: &VoiceConfig,
    samples: &[f32],
) -> Result<String, String> {
    let model_path = stt_model_path(paths, voice);
    if !model_path.is_file() {
        let default_name = paths
            .default_stt_model()
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("ggml-small-q5_1.bin")
            .to_string();
        return Err(format!(
            "STT model not found at {}. Run ./install.sh or download {default_name} into ~/.local/share/xyrion/models/.",
            model_path.display()
        ));
    }
    if samples.is_empty() {
        return Ok(String::new());
    }

    // Whisper expects 16 kHz mono f32 in [-1, 1]. Sanitize so a stray NaN/inf or a
    // slightly over-driven resampled sample cannot poison the decoder.
    let audio: Vec<f32> = samples
        .iter()
        .map(|&sample| {
            if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    if audio.len() < 800 {
        // < 50 ms: nothing Whisper could meaningfully transcribe.
        return Ok(String::new());
    }

    let context = whisper_context_for(&model_path)?;
    let mut state = context
        .create_state()
        .map_err(|e| format!("Failed to create Whisper decoder state: {e}"))?;

    let language = voice.stt_language.trim().to_string();
    // `best_of: 1` keeps the temperature-fallback path cheap (greedy decoding at
    // temperature 0 always uses one decoder; with higher fallback temperatures a
    // larger `best_of` would run that many decoders in parallel for no real gain).
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(whisper_threads());
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_single_segment(true);

    if language.is_empty() || language.eq_ignore_ascii_case("auto") {
        // `set_language(None)` makes whisper.cpp auto-detect the language and then
        // continue transcribing. Do NOT also call `set_detect_language(true)`:
        // in whisper.cpp that flag means "detect the language and return immediately",
        // which would silently produce an empty transcript.
        params.set_language(None);
    } else {
        params.set_language(Some(language.as_str()));
    }

    let prompt = voice.stt_initial_prompt.trim();
    if !prompt.is_empty() {
        // NUL bytes would make whisper-rs panic when building the C string.
        let prompt = prompt.replace('\0', " ");
        params.set_initial_prompt(&prompt);
    }

    state
        .full(params, &audio)
        .map_err(|e| format!("Whisper transcription failed: {e}"))?;

    let segment_count = state.full_n_segments();
    let mut parts: Vec<String> = Vec::new();
    for index in 0..segment_count {
        let Some(segment) = state.get_segment(index) else {
            continue;
        };
        let text = segment
            .to_str_lossy()
            .map_err(|e| format!("Failed to read Whisper transcript segment {index}: {e}"))?;
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }

    // Join segments and normalise whitespace; the backend receives clean single-line text.
    let joined = parts.join(" ");
    Ok(joined.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ===========================================================================
// Text-to-speech (Piper + playback)
// ===========================================================================

/// Temporary file that removes itself on drop (every `speak` exit path, including
/// errors and panics).
struct TempPath(PathBuf);

impl TempPath {
    fn new(prefix: &str, extension: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "{prefix}-{}-{nanos}-{counter}.{extension}",
            std::process::id()
        );
        Self(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Cached playback state shared with the audio callback: mono samples (already
/// resampled to the device rate and scaled by `voice.volume`) plus the cursor.
struct PlaybackState {
    samples: Vec<f32>,
    pos: usize,
}

enum PlaybackOutcome {
    /// Playback ran to completion (including the drain grace period).
    Completed,
    /// `shared.cancel` fired; playback was stopped promptly.
    Cancelled,
}

/// Error from the cpal playback path. `allow_fallback` says whether an external player
/// (`pw-play`, ...) should be tried; a configured-but-missing output device is fatal
/// so a typo in the settings cannot silently play through a different sink.
struct PlaybackError {
    message: String,
    allow_fallback: bool,
}

impl PlaybackError {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            allow_fallback: false,
        }
    }

    fn recoverable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            allow_fallback: true,
        }
    }
}

fn piper_missing_message(binary: &str) -> String {
    let requested = binary.trim();
    let requested = if requested.is_empty() {
        "piper"
    } else {
        requested
    };
    format!(
        "Piper TTS binary '{requested}' was not found. Searched {PIPER_SEARCH_HINT}. \
         Run ./install.sh or set voice.tts_binary in ~/.config/xyrion/config.toml."
    )
}

fn tts_model_missing_message(model: &Path) -> String {
    format!(
        "TTS model not found at {}. Run ./install.sh or place a Piper voice (.onnx and matching .onnx.json) in ~/.local/share/xyrion/models/piper/ and set voice.tts_model in ~/.config/xyrion/config.toml.",
        model.display()
    )
}

fn companion_config_path(model: &Path) -> PathBuf {
    let mut path = model.as_os_str().to_os_string();
    path.push(".json");
    PathBuf::from(path)
}

/// Piper needs a `.onnx.json` config next to the `.onnx` model. Used only to enrich
/// error messages; normal synthesis lets Piper itself decide.
fn piper_missing_config_hint(model: &Path) -> Option<String> {
    let config = companion_config_path(model);
    if config.is_file() {
        None
    } else {
        Some(format!(
            "Piper voice config '{}' is missing next to the model; the .onnx file needs a matching .onnx.json in the same folder.",
            config.display()
        ))
    }
}

fn speak_inner(
    shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    text: &str,
    language: &str,
) -> Result<(), String> {
    // NUL bytes cannot go through TTS text handling safely; other control
    // characters are left to the engine's text normalizer.
    let clean_text = text.replace('\0', " ");
    let clean_text = clean_text.trim();
    if clean_text.is_empty() {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    match resolve_voice(voice, paths, language) {
        ResolvedVoice::Piper(model) => speak_piper(shared, voice, audio, clean_text, &model),
        ResolvedVoice::Edge(name) => {
            match speak_edge(shared, paths, voice, audio, clean_text, &name) {
                Ok(()) => Ok(()),
                Err(edge_err) => {
                    if is_cancelled(shared) {
                        return Ok(());
                    }
                    if tts_debug() {
                        eprintln!(
                            "xyrion tts: edge failed: {edge_err}; trying local Piper fallback"
                        );
                    }
                    crate::backend::log_tool_error(paths, "tts-edge-failed", &edge_err);
                    let model = tts_model_path(paths, voice);
                    if model.is_file() && find_piper(&voice.tts_binary).is_some() {
                        match speak_piper(shared, voice, audio, clean_text, &model) {
                            Ok(()) => {
                                if tts_debug() {
                                    eprintln!("xyrion tts: local Piper fallback OK");
                                }
                                crate::state::with_shared(shared, |s| {
                                    s.toast(
                                        "TTS online gagal; beralih ke suara lokal Piper",
                                        false,
                                    );
                                });
                                Ok(())
                            }
                            Err(piper_err) => {
                                let combined = format!(
                                    "{edge_err} | fallback Piper lokal juga gagal: {piper_err}"
                                );
                                crate::backend::log_tool_error(
                                    paths,
                                    "tts-fallback-failed",
                                    &combined,
                                );
                                Err(combined)
                            }
                        }
                    } else {
                        Err(edge_err)
                    }
                }
            }
        }
    }
}

fn speak_piper(
    shared: &Shared,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    model: &Path,
) -> Result<(), String> {
    // --- Resolve the pipeline -------------------------------------------------
    let piper =
        find_piper(&voice.tts_binary).ok_or_else(|| piper_missing_message(&voice.tts_binary))?;
    if !model.is_file() {
        return Err(tts_model_missing_message(model));
    }

    // `tts_speed` is a speed multiplier (2.0 = twice as fast). Piper's `--length_scale`
    // is the inverse: larger values lengthen each phoneme and slow speech down.
    let speed = if voice.tts_speed.is_finite() && voice.tts_speed > 0.0 {
        voice.tts_speed
    } else {
        1.0
    };
    let length_scale = if (speed - 1.0).abs() > 0.01 {
        Some((1.0 / speed).clamp(0.25, 4.0))
    } else {
        None
    };

    // --- Synthesise to a temporary WAV ---------------------------------------
    // The guard removes the WAV on every exit path below (including `?` returns).
    let wav = TempPath::new("xyrion-tts", "wav");
    let attempts = piper_attempt_commands(model, wav.path(), length_scale);
    let mut produced = false;
    let mut failure: Option<String> = None;

    for args in &attempts {
        match run_piper_attempt(
            shared,
            &piper,
            args,
            clean_text,
            wav.path(),
            PIPER_SYNTHESIS_TIMEOUT,
        ) {
            Ok(()) => {
                produced = true;
                break;
            }
            Err(PiperAttemptError::Cancelled) => return Ok(()),
            Err(PiperAttemptError::Timeout(message)) => {
                return Err(format!(
                    "TTS synthesis failed: {message}. The Piper voice may be slow to load; check the voice files or try a smaller model."
                ));
            }
            Err(PiperAttemptError::Spawn(message)) => {
                return Err(format!("TTS synthesis failed: {message}"));
            }
            Err(PiperAttemptError::Failed { retryable, detail }) => {
                failure = Some(detail);
                if !retryable {
                    // A real Piper/runtime failure (e.g. missing voice config); retrying
                    // the alternate CLI spelling would only repeat the same error.
                    break;
                }
            }
        }
    }

    if !produced {
        let mut message = format!(
            "TTS synthesis failed: {}.",
            failure.unwrap_or_else(|| "Piper exited without producing audio".to_string())
        );
        if let Some(hint) = piper_missing_config_hint(model) {
            message.push(' ');
            message.push_str(&hint);
        }
        return Err(message);
    }

    if is_cancelled(shared) {
        return Ok(());
    }

    // --- Decode the WAV and play it ------------------------------------------
    let (mono, wav_rate) = decode_wav_mono(wav.path()).map_err(|e| {
        format!(
            "Piper produced an unreadable WAV file at {}: {e}. Run ./install.sh to reinstall Piper.",
            wav.path().display()
        )
    })?;
    if mono.is_empty() || wav_rate == 0 {
        return Ok(());
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    play_mono_with_fallback(
        shared,
        audio,
        wav.path(),
        &mono,
        wav_rate,
        normalize_volume(voice.volume),
    )
}

/// Play already-decoded mono audio through cpal, falling back to an external
/// player (`pw-play`/`paplay`/`aplay`) pointing at `wav_path` when cpal fails.
fn play_mono_with_fallback(
    shared: &Shared,
    audio: &AudioConfig,
    wav_path: &Path,
    mono: &[f32],
    sample_rate: u32,
    volume: f32,
) -> Result<(), String> {
    match play_samples_via_cpal(shared, audio, mono, sample_rate, volume) {
        Ok(PlaybackOutcome::Completed) | Ok(PlaybackOutcome::Cancelled) => Ok(()),
        Err(error) => {
            if !error.allow_fallback {
                return Err(format!("TTS audio playback failed: {}", error.message));
            }
            // cpal could not play (no usable ALSA output stream, busy device, stall, ...):
            // try the external players, which route through PipeWire/PulseAudio directly.
            match play_via_external(shared, wav_path, mono, sample_rate, volume) {
                Ok(()) => Ok(()),
                Err(fallback_error) => Err(format!(
                    "TTS audio playback failed: {} External player fallback also failed: {fallback_error}.",
                    error.message
                )),
            }
        }
    }
}

// ===========================================================================
// Multi-provider voice resolution (Piper local / edge-tts online)
// ===========================================================================

enum ResolvedVoice {
    Piper(PathBuf),
    Edge(String),
}

fn resolve_voice(voice: &VoiceConfig, paths: &AppPaths, language: &str) -> ResolvedVoice {
    let lang = language.trim().to_ascii_lowercase();
    let short = lang.split(['-', '_']).next().unwrap_or("");
    let mut id = String::new();
    if !lang.is_empty() {
        if let Some(v) = voice.language_voices.get(&lang) {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() && !short.is_empty() {
        if let Some(v) = voice.language_voices.get(short) {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() {
        if let Some(v) = voice.language_voices.get("*") {
            id = v.trim().to_string();
        }
    }
    if id.is_empty() {
        id = voice.default_voice.trim().to_string();
    }
    if id.is_empty() {
        return ResolvedVoice::Piper(tts_model_path(paths, voice));
    }
    parse_voice_id(&id, paths)
}

fn parse_voice_id(id: &str, paths: &AppPaths) -> ResolvedVoice {
    let id = id.trim();
    if let Some(name) = id.strip_prefix("edge:") {
        return ResolvedVoice::Edge(name.trim().to_string());
    }
    if let Some(name) = id.strip_prefix("piper:") {
        return ResolvedVoice::Piper(piper_voice_path(paths, name));
    }
    // A bare id (absolute/relative path, `~/...`, `*.onnx` or a known voice name)
    // is treated as a Piper voice.
    ResolvedVoice::Piper(piper_voice_path(paths, id))
}

/// True when `name` should be used verbatim as a path instead of being looked up
/// inside [`AppPaths::piper_voices_dir`].
fn voice_name_is_path(name: &str) -> bool {
    name.starts_with('~') || name.contains('/') || Path::new(name).is_absolute()
}

fn piper_voice_path(paths: &AppPaths, name: &str) -> PathBuf {
    let name = name.trim();
    if voice_name_is_path(name) {
        return crate::config::expand_tilde(name);
    }
    if name.to_ascii_lowercase().ends_with(".onnx") {
        return paths.piper_voices_dir().join(name);
    }
    paths.piper_voices_dir().join(format!("{name}.onnx"))
}

enum PolledCommandError {
    Cancelled,
    Failed(String),
}

/// Run a short-lived helper process (edge-tts / ffmpeg) with timeout and cancel polling.
fn run_polled_command(
    shared: &Shared,
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    label: &str,
) -> Result<(), PolledCommandError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        PolledCommandError::Failed(format!(
            "could not start {label} ({}): {e}",
            program.display()
        ))
    })?;

    // Drain stderr on a helper thread so a chatty edge-tts/ffmpeg can never block on
    // a full pipe while the wait loop polls for exit, timeout and cancellation.
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer);
            String::from_utf8_lossy(&buffer).into_owned()
        })
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PolledCommandError::Failed(format!(
                    "{label} wait failed: {e}"
                )));
            }
        }
        if is_cancelled(shared) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PolledCommandError::Cancelled);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PolledCommandError::Failed(format!(
                "{label} timed out after {}s",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let stderr = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    if !status.success() {
        let detail: String = stderr
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(PolledCommandError::Failed(format!(
            "{label} exited with {status}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Persistent edge-tts helper
// ---------------------------------------------------------------------------
//
// The `edge-tts` CLI is a Python program whose import (~1.5 s here) dominates
// latency: the actual Edge synthesis round-trip is only ~0.5–0.9 s. Keeping one
// Python process alive that imports `edge_tts` once and synthesizes requests
// from stdin removes that startup cost. The CLI remains the fallback whenever
// the helper cannot be started (non-script install, missing module, crash).

const EDGE_BRIDGE_SCRIPT: &str = r#"
import asyncio, json, os, sys
try:
    import edge_tts
except Exception as e:
    print(json.dumps({"ok": False, "error": "import failed: %s" % e}), flush=True)
    raise SystemExit(1)
async def _attempt(text, voice, out):
    try:
        os.unlink(out)
    except FileNotFoundError:
        pass
    await edge_tts.Communicate(text, voice).save(out)
async def _synth(req):
    text = req.get("text") or ""
    voice = req.get("voice") or ""
    out = req.get("out") or ""
    last = None
    for attempt in range(2):
        try:
            await asyncio.wait_for(_attempt(text, voice, out), timeout=10)
            return
        except Exception as e:
            last = e
            if attempt == 0:
                await asyncio.sleep(0.6)
    raise RuntimeError("2 attempts failed: %s: %s" % (type(last).__name__, last))
async def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            await _synth(json.loads(line))
            print(json.dumps({"ok": True}), flush=True)
        except Exception as e:
            print(json.dumps({"ok": False, "error": str(e)}), flush=True)
asyncio.run(main())
"#;

struct EdgeBridge {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<Result<String, String>>,
}

/// One persistent helper process. Guarded by a mutex because TTS requests are
/// serialized anyway; the lock also protects the request/response pairing.
static EDGE_BRIDGE: Mutex<Option<EdgeBridge>> = Mutex::new(None);

fn tts_debug() -> bool {
    std::env::var("XYRION_TTS_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Resolve the Python interpreter from an `edge-tts` script's shebang (uv/pipx
/// installs put it in a dedicated venv). Returns `None` for non-Python launchers
/// (shell wrappers, binaries) so we go straight to the CLI fallback instead of
/// feeding Python code to the wrong interpreter.
fn edge_python_for(edge_bin: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(edge_bin).unwrap_or_else(|_| edge_bin.to_path_buf());
    let content = fs::read_to_string(&resolved).ok()?;
    let first = content.lines().next()?;
    let shebang = first.strip_prefix("#!")?.trim();
    let parts: Vec<&str> = shebang.split_whitespace().collect();
    let (prog, extra) = (parts.first()?, parts.get(1).copied());
    let name = Path::new(prog).file_name()?.to_string_lossy();
    let is_python = |s: &str| {
        let base = Path::new(s)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        base.starts_with("python")
    };
    if name == "env" || name.starts_with("env") {
        // Skip `env -S` style flags to find the interpreter token.
        let py = parts
            .iter()
            .skip(1)
            .find(|p| !p.starts_with('-'))
            .copied()?;
        if !is_python(py) {
            return None;
        }
        return find_in_path(py).or_else(|| Some(PathBuf::from(py)));
    }
    let _ = extra;
    if !is_python(prog) {
        return None;
    }
    Some(PathBuf::from(prog))
}

/// Budget for one helper request (the helper itself retries twice with a 10 s
/// per-attempt timeout, so this also covers backoff/protocol overhead).
const EDGE_HELPER_TIMEOUT: Duration = Duration::from_secs(26);
/// Budget for the one-shot `edge-tts` CLI fallback (used when the helper cannot
/// be started/imported; slow service failures fall back to local Piper instead).
const EDGE_CLI_TIMEOUT: Duration = Duration::from_secs(25);

fn spawn_edge_bridge(python: &Path) -> Result<EdgeBridge, String> {
    let mut child = Command::new(python)
        .args(["-u", "-c", EDGE_BRIDGE_SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "could not start edge-tts helper ({}): {e}",
                python.display()
            )
        })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "edge-tts helper has no stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "edge-tts helper has no stdout".to_string())?;
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    std::thread::Builder::new()
        .name("xyrion-edge-reader".into())
        .spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err("edge-tts helper exited".into()));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(line.trim_end().to_string())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("edge-tts helper read failed: {e}")));
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("could not start edge-tts reader thread: {e}"))?;
    Ok(EdgeBridge { child, stdin, rx })
}

fn ensure_edge_bridge(python: &Path) -> Result<(), String> {
    let mut guard = EDGE_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    let alive = guard
        .as_mut()
        .map(|b| b.child.try_wait().ok().flatten().is_none())
        .unwrap_or(false);
    if alive {
        return Ok(());
    }
    *guard = None;
    *guard = Some(spawn_edge_bridge(python)?);
    Ok(())
}

/// Synthesize with the persistent helper. `Err(Cancelled)` means the caller
/// asked to stop; `Err(Failed)` lets `speak_edge` fall back to the CLI.
fn edge_bridge_synth(
    shared: &Shared,
    python: &Path,
    voice: &str,
    text: &str,
    out: &Path,
    timeout: Duration,
) -> Result<(), PolledCommandError> {
    let req = serde_json::json!({
        "voice": voice,
        "text": text,
        "out": out.to_string_lossy(),
    });
    let mut guard = EDGE_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    let alive = guard
        .as_mut()
        .map(|b| b.child.try_wait().ok().flatten().is_none())
        .unwrap_or(false);
    if !alive {
        *guard = None;
        match spawn_edge_bridge(python) {
            Ok(b) => *guard = Some(b),
            Err(e) => return Err(PolledCommandError::Failed(e)),
        }
    }
    let bridge = guard.as_mut().expect("bridge just ensured");
    let write_result = writeln!(bridge.stdin, "{req}").and_then(|_| bridge.stdin.flush());
    if let Err(e) = write_result {
        *guard = None;
        return Err(PolledCommandError::Failed(format!(
            "edge-tts helper write failed: {e}"
        )));
    }
    let started = Instant::now();
    loop {
        match bridge.rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(line)) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&line);
                match parsed {
                    Ok(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => {
                        return Ok(());
                    }
                    Ok(v) => {
                        let err = v
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("unknown error")
                            .to_string();
                        // The helper loop stays alive after a failed synthesis (it already
                        // retried transient service errors), so the next spoken reply can
                        // reuse the warm process. Import failures are fatal to the helper.
                        if err.starts_with("import failed") {
                            *guard = None;
                        }
                        return Err(PolledCommandError::Failed(format!(
                            "edge-tts helper error: {err}"
                        )));
                    }
                    Err(e) => {
                        *guard = None;
                        return Err(PolledCommandError::Failed(format!(
                            "edge-tts helper returned invalid JSON: {e}"
                        )));
                    }
                }
            }
            Ok(Err(e)) => {
                *guard = None;
                return Err(PolledCommandError::Failed(e));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if is_cancelled(shared) {
                    if let Some(mut b) = guard.take() {
                        let _ = b.child.kill();
                        let _ = b.child.wait();
                    }
                    return Err(PolledCommandError::Cancelled);
                }
                if started.elapsed() >= timeout {
                    if let Some(mut b) = guard.take() {
                        let _ = b.child.kill();
                        let _ = b.child.wait();
                    }
                    return Err(PolledCommandError::Failed(format!(
                        "edge-tts helper timed out after {}s",
                        timeout.as_secs()
                    )));
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                *guard = None;
                return Err(PolledCommandError::Failed(
                    "edge-tts helper disconnected".into(),
                ));
            }
        }
    }
}

/// Start the persistent edge-tts helper in the background at app start (and
/// after settings changes) so the first spoken reply does not pay Python's
/// import cost. Safe to call repeatedly; does nothing when no edge voice is
/// configured or the edge binary is unavailable.
pub fn prewarm_edge(voice: &VoiceConfig) {
    if !voice.enabled {
        return;
    }
    let wants_edge = voice.default_voice.trim().starts_with("edge:")
        || voice
            .language_voices
            .values()
            .any(|v| v.trim().starts_with("edge:"))
        || voice.tts_model.trim().starts_with("edge:");
    if !wants_edge {
        return;
    }
    let wanted = if voice.edge_binary.trim().is_empty() {
        "edge-tts"
    } else {
        voice.edge_binary.trim()
    };
    let Some(edge_bin) = find_piper(wanted) else {
        return;
    };
    let Some(python) = edge_python_for(&edge_bin) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("xyrion-edge-prewarm".into())
        .spawn(move || {
            if let Err(e) = ensure_edge_bridge(&python) {
                if tts_debug() {
                    eprintln!("xyrion tts: edge prewarm failed: {e}");
                }
            }
        });
}

fn speak_edge(
    shared: &Shared,
    _paths: &AppPaths,
    voice: &VoiceConfig,
    audio: &AudioConfig,
    clean_text: &str,
    edge_voice: &str,
) -> Result<(), String> {
    if edge_voice.is_empty() {
        return Err("No edge-tts voice name was configured (voice id must look like edge:id-ID-GadisNeural).".into());
    }
    let requested = if voice.edge_binary.trim().is_empty() {
        "edge-tts"
    } else {
        voice.edge_binary.trim()
    };
    let edge_bin = find_piper(requested).ok_or_else(|| {
        format!(
            "edge-tts binary '{requested}' was not found. Run ./install.sh (it installs edge-tts via uv/pip) or set voice.edge_binary in ~/.config/xyrion/config.toml."
        )
    })?;
    let ffmpeg = find_piper("ffmpeg").ok_or_else(|| {
        "ffmpeg was not found; it is needed to decode edge-tts MP3 audio. Install ffmpeg (./install.sh can do it) and retry.".to_string()
    })?;

    let txt = TempPath::new("xyrion-edge", "txt");
    let mp3 = TempPath::new("xyrion-edge", "mp3");
    let wav = TempPath::new("xyrion-edge", "wav");
    let _ = fs::remove_file(mp3.path());
    fs::write(txt.path(), clean_text)
        .map_err(|e| format!("Could not write edge-tts text file: {e}"))?;

    let synth_started = Instant::now();
    let python = edge_python_for(&edge_bin);
    let mut bridge_used = false;
    let mut bridge_failure: Option<String> = None;
    if let Some(py) = &python {
        match edge_bridge_synth(
            shared,
            py,
            edge_voice,
            clean_text,
            mp3.path(),
            EDGE_HELPER_TIMEOUT,
        ) {
            Ok(()) => bridge_used = true,
            Err(PolledCommandError::Cancelled) => return Ok(()),
            Err(PolledCommandError::Failed(e)) => {
                if tts_debug() {
                    eprintln!("xyrion tts: edge helper failed: {e}");
                }
                bridge_failure = Some(e);
            }
        }
    }
    // When the helper already retried and still got a service error (or timed out),
    // the CLI would hit the same flaky service and add another long wait. Let the
    // caller fall back to local Piper instead. If the helper simply could not be
    // started/imported/parsed, the one-shot CLI is still worth trying.
    let skip_cli = bridge_failure
        .as_deref()
        .map(|e| e.starts_with("edge-tts helper error:") || e.contains("timed out"))
        .unwrap_or(false);
    if !bridge_used && !skip_cli {
        let _ = fs::remove_file(mp3.path());
        let edge_args: Vec<OsString> = vec![
            "-v".into(),
            edge_voice.into(),
            "-f".into(),
            txt.path().as_os_str().to_os_string(),
            "--write-media".into(),
            mp3.path().as_os_str().to_os_string(),
            "--no-progress".into(),
        ];
        match run_polled_command(shared, &edge_bin, &edge_args, EDGE_CLI_TIMEOUT, "edge-tts") {
            Ok(()) => {}
            Err(PolledCommandError::Cancelled) => return Ok(()),
            Err(PolledCommandError::Failed(e)) => {
                return Err(format!(
                    "edge-tts synthesis failed: {e}. Check the internet connection and the voice name '{edge_voice}'."
                ));
            }
        }
    }
    if !bridge_used && skip_cli {
        let detail = bridge_failure
            .take()
            .unwrap_or_else(|| "edge-tts service error".to_string());
        return Err(format!(
            "edge-tts synthesis failed: {detail}. The online Edge TTS service did not respond after retries."
        ));
    }
    if tts_debug() {
        eprintln!(
            "xyrion tts: edge synth via {} in {}ms{}",
            if bridge_used { "helper" } else { "CLI" },
            synth_started.elapsed().as_millis(),
            bridge_failure
                .as_deref()
                .map(|e| format!(" (helper error: {e})"))
                .unwrap_or_default()
        );
    }
    if !mp3.path().is_file() {
        return Err(format!(
            "edge-tts exited without producing audio for voice '{edge_voice}'."
        ));
    }
    if is_cancelled(shared) {
        return Ok(());
    }

    let ff_started = Instant::now();
    let ff_args: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        mp3.path().as_os_str().to_os_string(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        "22050".into(),
        "-f".into(),
        "wav".into(),
        wav.path().as_os_str().to_os_string(),
    ];
    match run_polled_command(shared, &ffmpeg, &ff_args, PIPER_SYNTHESIS_TIMEOUT, "ffmpeg") {
        Ok(()) => {}
        Err(PolledCommandError::Cancelled) => return Ok(()),
        Err(PolledCommandError::Failed(e)) => {
            return Err(format!(
                "Could not decode edge-tts audio with ffmpeg: {e}. Run ./install.sh to install ffmpeg."
            ));
        }
    }
    if is_cancelled(shared) {
        return Ok(());
    }
    if tts_debug() {
        eprintln!(
            "xyrion tts: ffmpeg decode in {}ms",
            ff_started.elapsed().as_millis()
        );
    }
    let (mono, rate) = decode_wav_mono(wav.path())
        .map_err(|e| format!("edge-tts audio could not be decoded after ffmpeg: {e}"))?;
    if mono.is_empty() || rate == 0 {
        return Ok(());
    }
    play_mono_with_fallback(
        shared,
        audio,
        wav.path(),
        &mono,
        rate,
        normalize_volume(voice.volume),
    )
}

/// Build the ordered Piper command lines to try:
///
/// 1. new Piper CLI (`-m MODEL -f WAV`), with `--length_scale` first when a speed is set;
/// 2. same without `--length_scale` (in case a Piper build rejects the flag);
/// 3. old Piper CLI (`--model MODEL --output_file WAV`), with/without `--length_scale`.
fn piper_attempt_commands(
    model: &Path,
    wav: &Path,
    length_scale: Option<f32>,
) -> Vec<Vec<OsString>> {
    let new_style = |scale: Option<f32>| {
        let mut args = vec![
            OsString::from("-m"),
            model.as_os_str().to_os_string(),
            OsString::from("-f"),
            wav.as_os_str().to_os_string(),
        ];
        if let Some(scale) = scale {
            args.push(OsString::from("--length_scale"));
            args.push(OsString::from(format!("{scale:.3}")));
        }
        args
    };
    let old_style = |scale: Option<f32>| {
        let mut args = vec![
            OsString::from("--model"),
            model.as_os_str().to_os_string(),
            OsString::from("--output_file"),
            wav.as_os_str().to_os_string(),
        ];
        if let Some(scale) = scale {
            args.push(OsString::from("--length_scale"));
            args.push(OsString::from(format!("{scale:.3}")));
        }
        args
    };

    match length_scale {
        Some(scale) => vec![
            new_style(Some(scale)),
            new_style(None),
            old_style(Some(scale)),
            old_style(None),
        ],
        None => vec![new_style(None), old_style(None)],
    }
}

enum PiperAttemptError {
    /// `shared.cancel` was observed; the child was killed.
    Cancelled,
    Timeout(String),
    /// Could not spawn the child or wait for it.
    Spawn(String),
    /// Ran but failed or produced no WAV. `retryable` means the failure looks like a
    /// CLI-spelling/option mismatch, so the next variant is worth trying.
    Failed {
        retryable: bool,
        detail: String,
    },
}

fn is_piper_cli_rejection(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "unrecognized arguments",
        "unrecognized option",
        "unknown option",
        "unknown argument",
        "no such option",
        "invalid option",
        "unexpected argument",
        "error: argument",
        // argparse reports a missing required option when an alternate CLI spelling
        // (e.g. `-m` on an old Piper that only knows `--model`) was rejected.
        "the following arguments are required",
        "required: --",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Run one Piper attempt, feeding `text` on stdin, with timeout and cancel polling.
fn run_piper_attempt(
    shared: &Shared,
    piper: &Path,
    args: &[OsString],
    text: &str,
    wav: &Path,
    timeout: Duration,
) -> Result<(), PiperAttemptError> {
    // Make sure a stale file from a previous attempt cannot be mistaken for output.
    let _ = fs::remove_file(wav);

    let mut command = Command::new(piper);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| {
        PiperAttemptError::Spawn(format!("could not start Piper ({}): {e}", piper.display()))
    })?;

    // Feed the text and close stdin so Piper sees EOF and finishes the WAV.
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = String::with_capacity(text.len() + 1);
        payload.push_str(text);
        payload.push('\n');
        // A broken pipe simply means Piper already exited; the wait loop below reports why.
        let _ = stdin.write_all(payload.as_bytes());
        let _ = stdin.flush();
    }

    // Drain stderr on a helper thread so a chatty Piper can never block on a full pipe.
    let stderr_reader = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer);
            String::from_utf8_lossy(&buffer).into_owned()
        })
    });

    let started = Instant::now();
    let mut cancelled = false;
    let mut timed_out = false;
    let mut wait_error: Option<String> = None;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                wait_error = Some(e.to_string());
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        if is_cancelled(shared) {
            cancelled = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let stderr = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    if cancelled {
        return Err(PiperAttemptError::Cancelled);
    }
    if timed_out {
        return Err(PiperAttemptError::Timeout(format!(
            "Piper did not finish within {}s",
            timeout.as_secs()
        )));
    }
    if let Some(error) = wait_error {
        return Err(PiperAttemptError::Spawn(format!(
            "failed while waiting for Piper: {error}"
        )));
    }
    let Some(status) = status else {
        return Err(PiperAttemptError::Spawn(
            "Piper exited unexpectedly before a status was available".to_string(),
        ));
    };

    let written = fs::metadata(wav)
        .map(|metadata| metadata.is_file() && metadata.len() > 44)
        .unwrap_or(false);

    if status.success() && written {
        return Ok(());
    }

    let stderr_trimmed = tail_chars(&stderr, 700);
    let detail = if status.success() {
        format!(
            "Piper finished but did not write a WAV file at {}",
            wav.display()
        )
    } else if stderr_trimmed.is_empty() {
        format!("Piper failed ({status})")
    } else {
        format!("Piper failed ({status}): {stderr_trimmed}")
    };
    let retryable = status.success() || is_piper_cli_rejection(&stderr);
    Err(PiperAttemptError::Failed { retryable, detail })
}

/// Decode a WAV file to mono `f32` samples in `[-1, 1]`, returning `(samples, rate)`.
/// Supports integer PCM at 8/16/24/32 bits and 32-bit float, any channel count.
fn decode_wav_mono(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("cannot open WAV: {e}"))?;
    let spec = reader.spec();
    if spec.channels == 0 {
        return Err("WAV reports zero channels".to_string());
    }
    if spec.sample_rate == 0 {
        return Err("WAV reports a zero sample rate".to_string());
    }

    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(format!(
                    "unsupported floating-point WAV bit depth: {} bits (only 32-bit float is supported)",
                    spec.bits_per_sample
                ));
            }
            reader
                .samples::<f32>()
                .map(|sample| sample.map_err(|e| format!("invalid WAV sample: {e}")))
                .collect::<Result<Vec<f32>, String>>()?
        }
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample;
            if bits == 0 || bits > 32 {
                return Err(format!("unsupported integer WAV bit depth: {bits} bits"));
            }
            let scale = (1u64 << (bits - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / scale)
                        .map_err(|e| format!("invalid WAV sample: {e}"))
                })
                .collect::<Result<Vec<f32>, String>>()?
        }
    };

    let channels = spec.channels as usize;
    let mono = if channels == 1 {
        raw
    } else {
        let frames = raw.len() / channels;
        let mut out = Vec::with_capacity(frames);
        for frame in 0..frames {
            let base = frame * channels;
            let sum: f32 = raw[base..base + channels].iter().sum();
            out.push(sum / channels as f32);
        }
        out
    };
    Ok((mono, spec.sample_rate))
}

/// Rewrite the temporary WAV as mono 16-bit PCM with `volume` applied, so external
/// players (`pw-play`, `paplay`, `aplay`) respect `voice.volume` just like cpal does.
fn rewrite_wav_mono16(
    path: &Path,
    mono: &[f32],
    sample_rate: u32,
    volume: f32,
) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sample_rate.max(1),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| e.to_string())?;
    for &sample in mono {
        let scaled = (sample * volume).clamp(-1.0, 1.0);
        let quantized = (scaled * i16::MAX as f32).round() as i16;
        writer.write_sample(quantized).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

/// Play decoded mono samples through cpal, updating `shared.level` from the actual
/// output block RMS while the stream is running.
fn play_samples_via_cpal(
    shared: &Shared,
    audio: &AudioConfig,
    samples: &[f32],
    source_rate: u32,
    volume: f32,
) -> Result<PlaybackOutcome, PlaybackError> {
    let host = cpal::default_host();
    let device = select_output_device(&host, &audio.output_device)?;
    let supported = device.default_output_config().map_err(|e| {
        PlaybackError::recoverable(format!(
            "could not open the output device's default configuration: {e}"
        ))
    })?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let device_rate = supported.sample_rate();
    if channels == 0 || device_rate == 0 {
        return Err(PlaybackError::recoverable(
            "the output device reported an invalid channel count or sample rate",
        ));
    }
    let stream_config = supported.config();

    // Resample to the device rate and apply `voice.volume` up front; the callback then
    // only copies samples and computes RMS.
    let mut play: Vec<f32> = resample_audio(samples, source_rate, device_rate);
    if play.is_empty() {
        return Ok(PlaybackOutcome::Completed);
    }
    for sample in &mut play {
        let scaled = *sample * volume;
        *sample = if scaled.is_finite() {
            scaled.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
    let total_frames = play.len();

    let state = Arc::new(Mutex::new(PlaybackState {
        samples: play,
        pos: 0,
    }));
    let done = Arc::new(AtomicBool::new(false));
    let level_bits = Arc::new(AtomicU32::new(0));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stream = build_output_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        channels,
        state.clone(),
        done.clone(),
        level_bits.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| PlaybackError::recoverable(format!("could not start audio playback: {e}")))?;

    // Allow a little extra time beyond the audio length for device latency, capped at 120 s.
    let audio_secs = total_frames as f64 / device_rate as f64;
    let timeout = Duration::from_secs(
        (audio_secs.ceil() as u64)
            .saturating_add(15)
            .clamp(15, MAX_PLAYBACK_DURATION.as_secs()),
    );

    let started = Instant::now();
    let mut last_pos = 0usize;
    let mut last_progress = Instant::now();
    let mut done_at: Option<Instant> = None;
    let mut smoothed_level = 0.0f32;
    let mut outcome: Result<PlaybackOutcome, PlaybackError> = Ok(PlaybackOutcome::Completed);
    let mut cancelled = false;

    loop {
        // Orb level from the RMS of the last output block; smoothed for a nicer pulse.
        let block_rms = f32::from_bits(level_bits.load(Ordering::Relaxed));
        let target = rms_to_level(block_rms);
        smoothed_level = smoothed_level * 0.55 + target * 0.45;
        if set_level_and_check_cancel(shared, smoothed_level) {
            cancelled = true;
            break;
        }

        // Fatal output stream errors (busy/disconnected device, ...) abort playback so
        // the external-player fallback can take over.
        let fatal = stream_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(err) = fatal {
            outcome = Err(PlaybackError::recoverable(format!(
                "audio output stream error: {err}"
            )));
            break;
        }

        let pos_now = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pos;
        if pos_now > last_pos {
            last_pos = pos_now;
            last_progress = Instant::now();
        }
        let finished = done.load(Ordering::Acquire) || pos_now >= total_frames;
        if done_at.is_none() && finished {
            done_at = Some(Instant::now());
        }
        if let Some(drained_at) = done_at {
            // Keep the stream alive briefly so the device can flush its queued buffer.
            if drained_at.elapsed() >= PLAYBACK_DRAIN_GRACE {
                break;
            }
        }
        if started.elapsed() >= timeout {
            outcome = Err(PlaybackError::fatal(format!(
                "audio playback timed out after {}s",
                timeout.as_secs()
            )));
            break;
        }
        // A stream that starts but never consumes anything is stuck; let the fallback try.
        if done_at.is_none() && last_progress.elapsed() >= PLAYBACK_STALL_TIMEOUT {
            outcome = Err(PlaybackError::recoverable(
                "audio playback stalled: the output device consumed no audio",
            ));
            break;
        }

        std::thread::sleep(Duration::from_millis(PLAYBACK_POLL_MS));
    }

    // Dropping the stream stops the audio thread; then hand back the outcome.
    drop(stream);
    if cancelled {
        return Ok(PlaybackOutcome::Cancelled);
    }
    outcome
}

fn build_output_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    channels: usize,
    state: Arc<Mutex<PlaybackState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, PlaybackError> {
    let build = |result: Result<Stream, String>| result.map_err(PlaybackError::recoverable);
    match format {
        SampleFormat::F32 => build(build_output::<f32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::F64 => build(build_output::<f64>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I8 => build(build_output::<i8>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I16 => build(build_output::<i16>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I24 => build(build_output::<cpal::I24>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I32 => build(build_output::<i32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::I64 => build(build_output::<i64>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U8 => build(build_output::<u8>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U16 => build(build_output::<u16>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U24 => build(build_output::<cpal::U24>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        SampleFormat::U32 => build(build_output::<u32>(
            device, config, channels, state, done, level_bits, err_slot,
        )),
        other => Err(PlaybackError::recoverable(format!(
            "unsupported output sample format '{other}'"
        ))),
    }
}

fn build_output<T>(
    device: &Device,
    config: &StreamConfig,
    channels: usize,
    state: Arc<Mutex<PlaybackState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = channels.max(1);
    let error_callback = make_stream_error_callback(err_slot);
    let data_callback = move |output: &mut [T], _: &cpal::OutputCallbackInfo| {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = guard.samples.len();
        let mut pos = guard.pos;
        let mut energy = 0.0f64;
        let mut frames = 0usize;

        for frame in output.chunks_mut(channels) {
            let value = if pos < total {
                let value = guard.samples[pos];
                pos += 1;
                value
            } else {
                0.0
            };
            energy += (value as f64) * (value as f64);
            frames += 1;
            let out = T::from_sample(value);
            for slot in frame.iter_mut() {
                *slot = out;
            }
        }

        guard.pos = pos;
        if pos >= total {
            done.store(true, Ordering::Release);
        }
        let rms = if frames > 0 {
            (energy / frames as f64).sqrt() as f32
        } else {
            0.0
        };
        level_bits.store(rms.to_bits(), Ordering::Relaxed);
    };

    device
        .build_output_stream::<T, _, _>(config.clone(), data_callback, error_callback, None)
        .map_err(|e| format!("could not open audio output stream: {e}"))
}

/// Fallback playback through an external command (`pw-play`, `paplay`, `aplay`).
///
/// The external player has no decoded stream to analyse, so the orb level follows a
/// smooth synthetic oscillation while the child runs. Cancellation kills the child
/// promptly; if a player is missing or fails, the next one is tried.
fn play_via_external(
    shared: &Shared,
    wav_path: &Path,
    mono: &[f32],
    wav_rate: u32,
    volume: f32,
) -> Result<(), String> {
    // Bake `voice.volume` into the WAV so the fallback is as loud (or quiet) as cpal would be.
    if (volume - 1.0).abs() > 1e-3 {
        rewrite_wav_mono16(wav_path, mono, wav_rate, volume).map_err(|e| {
            format!("could not apply volume to the temporary WAV for fallback playback: {e}")
        })?;
    }

    // (binary, extra arguments placed before the WAV path)
    let candidates: [(&str, &[&str]); 3] = [("pw-play", &[]), ("paplay", &[]), ("aplay", &["-q"])];
    let duration_secs = mono.len() as f64 / wav_rate.max(1) as f64;
    let timeout = Duration::from_secs(
        (duration_secs.ceil() as u64)
            .saturating_add(15)
            .clamp(15, MAX_PLAYBACK_DURATION.as_secs()),
    );

    let mut errors: Vec<String> = Vec::new();
    let mut any_found = false;

    for (name, extra_args) in candidates {
        let Some(player) = find_in_path(name) else {
            continue;
        };
        any_found = true;

        let mut command = Command::new(&player);
        command
            .args(extra_args)
            .arg(wav_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };

        let stderr_reader = child.stderr.take().map(|mut stderr| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = stderr.read_to_end(&mut buffer);
                String::from_utf8_lossy(&buffer).into_owned()
            })
        });

        let started = Instant::now();
        let mut smoothed_level = 0.42f32;
        let mut killed_for_cancel = false;
        let mut timed_out = false;
        let mut wait_error: Option<String> = None;

        let status = loop {
            // Synthetic "speaking" level: 0.42 .. 0.76, smooth enough for the orb.
            let t = started.elapsed().as_secs_f32();
            let target = 0.42 + 0.34 * ((t * 9.0).sin().abs());
            smoothed_level = smoothed_level * 0.6 + target * 0.4;
            if set_level_and_check_cancel(shared, smoothed_level) {
                killed_for_cancel = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(e) => {
                    wait_error = Some(e.to_string());
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(30));
        };

        let stderr = stderr_reader
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();

        if killed_for_cancel {
            return Ok(());
        }
        if timed_out {
            errors.push(format!("{name}: timed out after {}s", timeout.as_secs()));
            continue;
        }
        if let Some(error) = wait_error {
            errors.push(format!("{name}: {error}"));
            continue;
        }
        match status {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                let detail = tail_chars(&stderr, 400);
                if detail.is_empty() {
                    errors.push(format!("{name}: {status}"));
                } else {
                    errors.push(format!("{name}: {status}: {detail}"));
                }
            }
            None => errors.push(format!("{name}: did not start")),
        }
    }

    if !any_found {
        Err("no external audio player was found in PATH (tried pw-play, paplay, aplay)".to_string())
    } else {
        Err(errors.join("; "))
    }
}

// ===========================================================================
// Tests (pure helpers only; no microphone, speaker or model required)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioConfig, Config, VoiceConfig};

    fn temp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "xyrion-voice-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&base).expect("create temp dir");
        base
    }

    fn temp_paths(tag: &str) -> (AppPaths, PathBuf) {
        let base = temp_dir(tag);
        let paths = AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        };
        (paths, base)
    }

    #[test]
    fn resample_same_rate_is_identity() {
        let input = vec![0.1, -0.2, 0.3, -0.4];
        assert_eq!(resample_audio(&input, 16_000, 16_000), input);
        assert!(resample_audio(&[], 16_000, 16_000).is_empty());
        assert!(resample_audio(&input, 0, 16_000).is_empty());
    }

    #[test]
    fn resample_decimates_48k_to_16k_by_averaging() {
        // 30 ms at 48 kHz = 1440 input samples -> 480 output samples.
        let mut input = vec![0.25f32; 1440];
        // Make every third frame different so averaging is observable.
        for (i, sample) in input.iter_mut().enumerate() {
            *sample = match i % 3 {
                0 => 0.0,
                1 => 0.3,
                _ => 0.6,
            };
        }
        let out = resample_audio(&input, 48_000, 16_000);
        assert_eq!(out.len(), 480);
        for (i, value) in out.iter().enumerate() {
            let expected = (input[i * 3] + input[i * 3 + 1] + input[i * 3 + 2]) / 3.0;
            assert!(
                (value - expected).abs() < 1e-6,
                "sample {i}: {value} vs {expected}"
            );
        }
        // Box filtering suppresses a Nyquist-rate alternating signal.
        let alternating: Vec<f32> = (0..1440)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let down = resample_audio(&alternating, 48_000, 16_000);
        assert!(
            down.iter().all(|v| v.abs() < 0.5),
            "aliasing was not suppressed: {:?}",
            &down[..8]
        );
    }

    #[test]
    fn resample_44k1_to_16k_has_expected_length() {
        let input = vec![0.5f32; 44_100];
        let out = resample_audio(&input, 44_100, 16_000);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|v| (*v - 0.5).abs() < 1e-4));
    }

    #[test]
    fn resample_upsamples_22k05_to_48k_with_linear_interpolation() {
        let input: Vec<f32> = (0..100).map(|i| i as f32 / 100.0).collect();
        let out = resample_audio(&input, 22_050, 48_000);
        let expected_len = ((100.0f64 * 48_000.0 / 22_050.0).round()) as usize;
        assert_eq!(out.len(), expected_len);
        assert!((out[0] - 0.0).abs() < 1e-6);
        // The last output lands at or past the final input sample and is clamped to it.
        assert!((out[out.len() - 1] - 0.99).abs() < 1e-5);
        // Monotonic ramp stays monotonic after interpolation.
        assert!(out.windows(2).all(|pair| pair[1] >= pair[0] - 1e-6));
    }

    #[test]
    fn rms_and_level_helpers() {
        assert_eq!(rms_slice(&[]), 0.0);
        assert!((rms_slice(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-6);
        assert_eq!(rms_to_level(0.0), 0.0);
        assert_eq!(rms_to_level(0.1), 0.6);
        assert_eq!(rms_to_level(1.0), 1.0);
        assert_eq!(rms_to_level(f32::NAN), 0.0);

        // Interleaved stereo: [L, R] averaged to mono before RMS.
        let interleaved = [1.0f32, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]; // 4 frames, each -> 0.5
        assert!((rms_interleaved(&interleaved, 2) - 0.5).abs() < 1e-6);
        assert_eq!(rms_interleaved(&[], 2), 0.0);
        assert_eq!(rms_interleaved(&[1.0, 2.0], 0), 0.0);

        let mono = downmix_interleaved(&[1.0, 0.0, 0.0, 1.0, 0.5, 0.5], 2);
        assert_eq!(mono, vec![0.5, 0.5, 0.5]);
        assert_eq!(downmix_interleaved(&[0.2, 0.4, 0.6], 2), vec![0.3]); // partial frame dropped
        assert!(downmix_interleaved(&[0.2], 0).is_empty());
    }

    #[test]
    fn trim_near_silence_keeps_speech_with_padding() {
        let rate = 16_000u32;
        let half_sec = rate as usize / 2;
        // 0.5 s silence, 0.5 s loud tone, 0.8 s silence.
        let mut audio = vec![0.0f32; half_sec];
        for i in 0..half_sec {
            let t = i as f32 / rate as f32;
            audio.push(0.4 * (2.0 * std::f32::consts::PI * 220.0 * t).sin());
        }
        audio.extend(std::iter::repeat(0.0).take((rate as usize * 8) / 10));
        let trimmed = trim_near_silence(&audio, rate, 0.02);

        // 100 ms pre-roll + 500 ms tone + 150 ms post-roll = 750 ms (frame-aligned).
        let pre_roll = rate as usize / 10;
        let post_roll = (rate as usize * 15) / 100;
        let expected = pre_roll + half_sec + post_roll;
        assert!(
            (trimmed.len() as i64 - expected as i64).abs() <= 320,
            "expected ~{expected} samples, got {}",
            trimmed.len()
        );

        let hundred_ms = rate as usize / 10;
        let fifty_ms = rate as usize / 20;
        // The 100 ms pre-roll is silence, then the tone starts.
        assert_eq!(rms_slice(&trimmed[..hundred_ms]), 0.0);
        let early_tone = rms_slice(&trimmed[hundred_ms..hundred_ms + fifty_ms]);
        assert!(
            early_tone > 0.05,
            "tone onset was trimmed, rms={early_tone}"
        );
        // The tone is kept to its end, and the clip ends with the short silent post-roll.
        let tone_end = trimmed.len() - post_roll;
        let late_tone = rms_slice(&trimmed[tone_end - fifty_ms..tone_end]);
        assert!(late_tone > 0.05, "tone tail was trimmed, rms={late_tone}");
        assert!(
            rms_slice(&trimmed[trimmed.len() - fifty_ms..]) < 0.01,
            "post-roll should be silence"
        );

        // Pure silence is returned unchanged (caller decides what to do with it).
        let silence = vec![0.0f32; 1000];
        assert_eq!(trim_near_silence(&silence, rate, 0.02), silence);
    }

    #[test]
    fn decode_wav_mono_handles_16bit_stereo_and_float() {
        let dir = temp_dir("wav");
        let stereo_path = dir.join("stereo16.wav");
        {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 22_050,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&stereo_path, spec).unwrap();
            // Frames: (1.0, 0.0), (0.5, 0.5), (-1.0, 0.0)
            for value in [i16::MAX, 0, 16_384, 16_384, i16::MIN, 0] {
                writer.write_sample(value).unwrap();
            }
            writer.finalize().unwrap();
        }
        let (mono, rate) = decode_wav_mono(&stereo_path).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.5).abs() < 0.01, "frame 0: {}", mono[0]);
        assert!((mono[1] - 0.5).abs() < 0.01, "frame 1: {}", mono[1]);
        assert!((mono[2] + 0.5).abs() < 0.01, "frame 2: {}", mono[2]);

        let float_path = dir.join("mono32f.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(&float_path, spec).unwrap();
            for value in [0.25f32, -0.5, 0.0] {
                writer.write_sample(value).unwrap();
            }
            writer.finalize().unwrap();
        }
        let (mono, rate) = decode_wav_mono(&float_path).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.25).abs() < 1e-6);
        assert!((mono[1] + 0.5).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_wav_mono16_applies_volume_and_roundtrips() {
        let dir = temp_dir("rewrite");
        let path = dir.join("scaled.wav");
        let mono = vec![1.0f32, -1.0, 0.5, 0.0];
        rewrite_wav_mono16(&path, &mono, 22_050, 0.5).unwrap();
        let (decoded, rate) = decode_wav_mono(&path).unwrap();
        assert_eq!(rate, 22_050);
        assert_eq!(decoded.len(), 4);
        assert!((decoded[0] - 0.5).abs() < 0.001);
        assert!((decoded[1] + 0.5).abs() < 0.001);
        assert!((decoded[2] - 0.25).abs() < 0.001);
        assert!(decoded[3].abs() < 0.001);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_paths_default_and_custom() {
        let (paths, base) = temp_paths("modelpaths");
        let voice = VoiceConfig::default();
        assert_eq!(stt_model_path(&paths, &voice), paths.default_stt_model());
        assert_eq!(tts_model_path(&paths, &voice), paths.default_tts_model());
        assert!(stt_model_path(&paths, &voice).ends_with("ggml-small-q5_1.bin"));
        assert!(tts_model_path(&paths, &voice).ends_with("id_ID-news_tts-medium.onnx"));

        let mut custom = VoiceConfig::default();
        custom.stt_model = "  /opt/models/ggml-tiny.bin  ".into();
        custom.tts_model = "/opt/voices/en_US-lessac-medium.onnx".into();
        assert_eq!(
            stt_model_path(&paths, &custom),
            PathBuf::from("/opt/models/ggml-tiny.bin")
        );
        assert_eq!(
            tts_model_path(&paths, &custom),
            PathBuf::from("/opt/voices/en_US-lessac-medium.onnx")
        );

        // Tilde expansion respects HOME.
        let home = home_dir();
        custom.stt_model = "~/models/stt.bin".into();
        assert_eq!(stt_model_path(&paths, &custom), home.join("models/stt.bin"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn find_piper_checks_explicit_path() {
        let dir = temp_dir("piper");
        let binary = dir.join("my-piper");
        fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(find_piper(binary.to_str().unwrap()), Some(binary.clone()));

        // Non-executable files are rejected.
        let plain = dir.join("not-executable");
        fs::write(&plain, "plain").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(find_piper(plain.to_str().unwrap()), None);
        assert_eq!(find_piper("/definitely/not/here/piper"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn piper_attempt_commands_order() {
        let model = Path::new("/models/voice.onnx");
        let wav = Path::new("/tmp/out.wav");

        let plain = piper_attempt_commands(model, wav, None);
        assert_eq!(plain.len(), 2);
        assert_eq!(
            plain[0],
            vec![
                OsString::from("-m"),
                OsString::from("/models/voice.onnx"),
                OsString::from("-f"),
                OsString::from("/tmp/out.wav"),
            ]
        );
        assert_eq!(
            plain[1],
            vec![
                OsString::from("--model"),
                OsString::from("/models/voice.onnx"),
                OsString::from("--output_file"),
                OsString::from("/tmp/out.wav"),
            ]
        );

        let with_speed = piper_attempt_commands(model, wav, Some(0.8));
        assert_eq!(with_speed.len(), 4);
        assert!(
            with_speed[0].ends_with(&[OsString::from("--length_scale"), OsString::from("0.800")])
        );
        // The no-speed retry still exists in case a Piper build rejects the flag.
        assert!(!with_speed[1].contains(&OsString::from("--length_scale")));
        assert!(with_speed[2].contains(&OsString::from("--output_file")));
        assert!(with_speed[3].ends_with(&[
            OsString::from("--output_file"),
            OsString::from("/tmp/out.wav")
        ]));
    }

    #[test]
    fn piper_cli_rejection_detection() {
        assert!(is_piper_cli_rejection(
            "piper: error: unrecognized arguments: -m x -f y"
        ));
        assert!(is_piper_cli_rejection(
            "piper: error: argument --output_file: ignored"
        ));
        // Old argparse reports a missing required long option when `-m` is unknown.
        assert!(is_piper_cli_rejection(
            "usage: piper [-h] --model MODEL\npiper: error: the following arguments are required: --model"
        ));
        assert!(!is_piper_cli_rejection(
            "ValueError: Unable to find voice: /models/missing.onnx"
        ));
        assert!(!is_piper_cli_rejection(
            "Traceback (most recent call last):\n  File ...\nOSError: config missing"
        ));
        assert!(!is_piper_cli_rejection(""));
    }

    #[test]
    fn volume_and_error_helpers() {
        assert_eq!(normalize_volume(1.0), 1.0);
        assert_eq!(normalize_volume(0.25), 0.25);
        assert_eq!(normalize_volume(-1.0), 0.0);
        assert_eq!(normalize_volume(9.0), 2.0);
        assert_eq!(normalize_volume(f32::NAN), 1.0);

        assert_eq!(tail_chars("0123456789", 4), "…6789");
        assert_eq!(tail_chars("short", 10), "short");
        assert_eq!(tail_chars("abc", 0), "");

        assert_eq!(
            companion_config_path(Path::new("/models/voice.onnx")),
            PathBuf::from("/models/voice.onnx.json")
        );
        assert_eq!(
            piper_missing_config_hint(Path::new("/models/voice.onnx")),
            Some(
                "Piper voice config '/models/voice.onnx.json' is missing next to the model; the .onnx file needs a matching .onnx.json in the same folder.".to_string()
            )
        );
    }

    #[test]
    fn audio_config_defaults_are_usable() {
        let audio = AudioConfig::default();
        assert_eq!(audio.vad_threshold, 0.02);
        assert_eq!(audio.silence_ms, 800);
        assert_eq!(audio.max_record_ms, 15_000);
        // Default config used by the backend (sanity check for the constants above).
        let cfg = Config::default();
        assert!(cfg.voice.enabled);
        assert_eq!(cfg.voice.stt_language, "auto");
    }
}

// ===========================================================================
// Voice catalog, downloads, speech sanitizer and wake-word listener (v0.2)
// ===========================================================================

struct PiperCatalogEntry {
    id: &'static str,
    label: &'static str,
    language: &'static str,
    onnx_url: &'static str,
    json_url: &'static str,
    onnx_file: &'static str,
    json_file: &'static str,
}

const PIPER_CATALOG: &[PiperCatalogEntry] = &[
    PiperCatalogEntry {
        id: "piper:id_ID-news_tts-medium",
        label: "News TTS — Indonesian (female)",
        language: "id",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx.json",
        onnx_file: "id_ID-news_tts-medium.onnx",
        json_file: "id_ID-news_tts-medium.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:indo_goreng",
        label: "Indo Goreng — Indonesian (male)",
        language: "id",
        onnx_url: "https://huggingface.co/psilab/piper-tts-finetune/resolve/main/tts-model/id/indo_goreng.onnx",
        json_url: "https://huggingface.co/psilab/piper-tts-finetune/resolve/main/tts-model/id/indo_goreng.onnx.json",
        onnx_file: "indo_goreng.onnx",
        json_file: "indo_goreng.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:en_US-lessac-medium",
        label: "Lessac — English (female)",
        language: "en",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/lessac/medium/en_US-lessac-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/lessac/medium/en_US-lessac-medium.onnx.json",
        onnx_file: "en_US-lessac-medium.onnx",
        json_file: "en_US-lessac-medium.onnx.json",
    },
    PiperCatalogEntry {
        id: "piper:en_US-amy-medium",
        label: "Amy — English (female)",
        language: "en",
        onnx_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/amy/medium/en_US-amy-medium.onnx",
        json_url: "https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/amy/medium/en_US-amy-medium.onnx.json",
        onnx_file: "en_US-amy-medium.onnx",
        json_file: "en_US-amy-medium.onnx.json",
    },
];

/// (voice name, label, language)
const EDGE_VOICES: &[(&str, &str, &str)] = &[
    ("id-ID-GadisNeural", "Gadis — Indonesian (female)", "id"),
    ("id-ID-ArdiNeural", "Ardi — Indonesian (male)", "id"),
    ("en-US-AriaNeural", "Aria — English US (female)", "en"),
    ("en-US-GuyNeural", "Guy — English US (male)", "en"),
    ("en-GB-SoniaNeural", "Sonia — English UK (female)", "en"),
    ("ja-JP-NanamiNeural", "Nanami — Japanese (female)", "ja"),
    ("zh-CN-XiaoxiaoNeural", "Xiaoxiao — Chinese (female)", "zh"),
    ("ko-KR-SunHiNeural", "SunHi — Korean (female)", "ko"),
    ("ms-MY-YasminNeural", "Yasmin — Malay (female)", "ms"),
    ("fr-FR-DeniseNeural", "Denise — French (female)", "fr"),
    ("de-DE-KatjaNeural", "Katja — German (female)", "de"),
    ("es-ES-ElviraNeural", "Elvira — Spanish (female)", "es"),
    ("ru-RU-SvetlanaNeural", "Svetlana — Russian (female)", "ru"),
    (
        "pt-BR-FranciscaNeural",
        "Francisca — Portuguese BR (female)",
        "pt",
    ),
    ("hi-IN-SwaraNeural", "Swara — Hindi (female)", "hi"),
    ("th-TH-PremwadeeNeural", "Premwadee — Thai (female)", "th"),
    ("vi-VN-HoaiMyNeural", "HoaiMy — Vietnamese (female)", "vi"),
    ("ar-SA-ZariyahNeural", "Zariyah — Arabic (female)", "ar"),
    ("tr-TR-EmelNeural", "Emel — Turkish (female)", "tr"),
];

fn edge_available(voice: &VoiceConfig) -> bool {
    let wanted = voice.edge_binary.trim();
    let wanted = if wanted.is_empty() {
        "edge-tts"
    } else {
        wanted
    };
    find_piper(wanted).is_some()
}

fn guess_language_from_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for prefix in ["id_id", "ind", "indonesia", "id-", "id_"] {
        if lower.starts_with(prefix) {
            return "id".into();
        }
    }
    for prefix in ["en_us", "en_gb", "en-", "en_", "english"] {
        if lower.starts_with(prefix) {
            return "en".into();
        }
    }
    for (prefix, lang) in [
        ("ja", "ja"),
        ("zh", "zh"),
        ("ko", "ko"),
        ("fr", "fr"),
        ("de", "de"),
        ("es", "es"),
        ("ru", "ru"),
        ("pt", "pt"),
        ("ar", "ar"),
        ("hi", "hi"),
        ("th", "th"),
        ("vi", "vi"),
        ("ms", "ms"),
        ("tr", "tr"),
    ] {
        if lower.starts_with(prefix) {
            return lang.into();
        }
    }
    "und".into()
}

/// List all selectable voices: curated downloadable Piper voices, any Piper voice
/// files installed locally, and the curated edge-tts online voices.
pub fn catalog(paths: &AppPaths, voice: &VoiceConfig) -> Vec<VoiceOption> {
    let dir = paths.piper_voices_dir();
    let mut out: Vec<VoiceOption> = Vec::new();
    let mut known_files: Vec<String> = Vec::new();

    for entry in PIPER_CATALOG {
        let installed = dir.join(entry.onnx_file).is_file();
        known_files.push(entry.onnx_file.to_string());
        out.push(VoiceOption {
            id: entry.id.to_string(),
            label: entry.label.to_string(),
            language: entry.language.to_string(),
            provider: "piper".into(),
            installed,
            downloadable: true,
        });
    }

    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("onnx") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if known_files.iter().any(|k| k == file_name) {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("voice")
                .to_string();
            out.push(VoiceOption {
                id: format!("piper:{stem}"),
                label: format!("{stem} — Piper (local)"),
                language: guess_language_from_name(&stem),
                provider: "piper".into(),
                installed: true,
                downloadable: false,
            });
        }
    }

    let edge_ok = edge_available(voice);
    for (name, label, lang) in EDGE_VOICES {
        out.push(VoiceOption {
            id: format!("edge:{name}"),
            label: format!("{label} — Edge online"),
            language: (*lang).to_string(),
            provider: "edge".into(),
            installed: edge_ok,
            downloadable: false,
        });
    }

    out.sort_by(|a, b| {
        let rank = |l: &str| {
            if l == "id" {
                0
            } else if l == "en" {
                1
            } else {
                2
            }
        };
        rank(&a.language)
            .cmp(&rank(&b.language))
            .then_with(|| a.language.cmp(&b.language))
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    out
}

fn voice_download_urls(id: &str) -> Option<&'static PiperCatalogEntry> {
    PIPER_CATALOG.iter().find(|e| e.id == id)
}

fn download_file(client: &reqwest::blocking::Client, url: &str, dest: &Path) -> Result<(), String> {
    if dest.is_file() && dest.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let response = client
        .get(url)
        .send()
        .map_err(|e| format!("download {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("download {url}: HTTP {}", response.status()));
    }
    let bytes = response
        .bytes()
        .map_err(|e| format!("download {url}: {e}"))?;
    let tmp = dest.with_extension(format!(
        "{}.download",
        dest.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
    Ok(())
}

/// Download a curated Piper voice (`.onnx` + `.onnx.json`) into the local voice
/// directory. For edge voices this only checks that the `edge-tts` binary exists.
pub fn download_voice(
    _shared: &Shared,
    paths: &AppPaths,
    voice: &VoiceConfig,
    voice_id: &str,
) -> Result<(), String> {
    let id = voice_id.trim();
    if let Some(entry) = voice_download_urls(id) {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .user_agent(concat!("xyrion/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let dir = paths.piper_voices_dir();
        download_file(&client, entry.onnx_url, &dir.join(entry.onnx_file))?;
        download_file(&client, entry.json_url, &dir.join(entry.json_file))?;
        return Ok(());
    }
    if id.starts_with("edge:") {
        if edge_available(voice) {
            return Ok(());
        }
        return Err("edge-tts belum terpasang. Jalankan ./install.sh atau `uv tool install edge-tts` lalu simpan symlink edge-tts di ~/.local/bin.".into());
    }
    Err(format!(
        "Voice '{id}' tidak dikenal atau tidak punya URL unduhan."
    ))
}

// ---------------------------------------------------------------------------
// Speech sanitizer (fallback when the model does not return clean `speech`)
// ---------------------------------------------------------------------------

fn parse_markdown_link(chars: &[char], open: usize) -> Option<(String, usize)> {
    let close = chars.get(open)?;
    if *close != '[' {
        return None;
    }
    let label_end = chars[open + 1..].iter().position(|&c| c == ']')? + open + 1;
    if chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let url_end = chars[label_end + 2..].iter().position(|&c| c == ')')? + label_end + 2;
    let label: String = chars[open + 1..label_end].iter().collect();
    Some((label, url_end + 1))
}

fn strip_inline_markdown(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '!' && chars.get(i + 1) == Some(&'[') {
            if let Some((label, next)) = parse_markdown_link(&chars, i + 1) {
                out.push_str(&label);
                i = next;
                continue;
            }
        }
        if c == '[' {
            if let Some((label, next)) = parse_markdown_link(&chars, i) {
                out.push_str(&label);
                i = next;
                continue;
            }
        }
        if c == '<' {
            if let Some(end) = chars[i..].iter().position(|&x| x == '>') {
                // HTML tag or autolink: drop it entirely (URLs are not read aloud).
                i += end + 1;
                continue;
            }
        }
        if c == '`' || c == '*' || c == '~' || c == '_' {
            i += 1;
            continue;
        }
        if c == '\\' {
            if let Some(next) = chars.get(i + 1) {
                out.push(*next);
                i += 2;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Convert Markdown/rich text into clean, speakable plain text. Used only as a
/// fallback (the primary speech text comes from the model's structured answer).
pub fn sanitize_for_tts(text: &str) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut in_table = false;
    let mut code_noted = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_fence {
                in_fence = false;
                if !code_noted {
                    pieces.push("Kode sudah ditampilkan di layar.".into());
                    code_noted = true;
                }
            } else {
                in_fence = true;
                code_noted = false;
            }
            continue;
        }
        if in_fence {
            continue;
        }
        let is_separator = trimmed.contains('|')
            && !trimmed.is_empty()
            && trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
        let is_table_row = trimmed.matches('|').count() >= 2
            && (trimmed.starts_with('|') || trimmed.ends_with('|') || trimmed.contains(" | "));
        if is_separator || is_table_row {
            in_table = true;
            continue;
        }
        if in_table {
            in_table = false;
            pieces.push("Tabel sudah ditampilkan di layar.".into());
        }

        let mut line = trimmed.to_string();
        while line.starts_with('#') {
            line.remove(0);
        }
        line = line.trim_start().to_string();
        loop {
            let before = line.clone();
            for prefix in ["> ", "- ", "* ", "+ ", "• "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    line = rest.trim_start().to_string();
                }
            }
            let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let rest = &line[digits.len()..];
                if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                    line = r.trim_start().to_string();
                }
            }
            for prefix in ["[ ] ", "[x] ", "[X] "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    line = rest.to_string();
                }
            }
            if line == before {
                break;
            }
        }
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line.len() >= 3 && line.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
            continue;
        }
        pieces.push(line);
    }
    if in_table {
        pieces.push("Tabel sudah ditampilkan di layar.".into());
    }

    let joined = pieces.join(" ");
    let mut replaced = joined
        .replace("->", " menjadi ")
        .replace("=>", " menjadi ")
        .replace('\u{2014}', ", ")
        .replace('\u{2013}', ", ");
    let stripped = strip_inline_markdown(&replaced);
    replaced.clear();

    let mut spoken = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            '&' => spoken.push_str(" dan "),
            '%' => spoken.push_str(" persen "),
            '→' => spoken.push_str(" menjadi "),
            '≈' => spoken.push_str(" sekitar "),
            '±' => spoken.push_str(" kurang lebih "),
            '×' => spoken.push_str(" kali "),
            '°' => spoken.push_str(" derajat "),
            '#' => spoken.push_str(" nomor "),
            '+' => spoken.push_str(" plus "),
            '=' => spoken.push_str(" sama dengan "),
            '/' | '|' => spoken.push(' '),
            '\n' | '\t' | '\r' => spoken.push(' '),
            c if c.is_alphanumeric() || c.is_whitespace() => spoken.push(c),
            c if ".,!?;:'\"()".contains(c) => spoken.push(c),
            _ => spoken.push(' '),
        }
    }
    let cleaned = spoken
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" ,", ",")
        .replace(" .", ".")
        .replace(" !", "!")
        .replace(" ?", "?")
        .replace(" ;", ";")
        .replace(" :", ":");
    cleaned.trim().to_string()
}

// ---------------------------------------------------------------------------
// Wake-word listener: VAD-gated Whisper tiny + fuzzy phrase match
// ---------------------------------------------------------------------------

/// Hidden debugging aid: `XYRION_WAKE_DEBUG=1 xyrion` logs wake capture VAD
/// levels and Whisper transcripts to stderr without changing behavior.
fn wake_debug() -> bool {
    std::env::var("XYRION_WAKE_DEBUG")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes" || v == "on"
        })
        .unwrap_or(false)
}

fn wake_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

fn levenshtein_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn word_similarity(a: &str, b: &str) -> f32 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let max_len = ac.len().max(bc.len());
    if max_len == 0 {
        return 1.0;
    }
    let dist = levenshtein_chars(&ac, &bc);
    1.0 - (dist as f32 / max_len as f32)
}

/// Fuzzy wake-phrase matcher: normalises to lower-case alphanumeric words and
/// compares candidate word windows against the configured phrase. Every phrase
/// word must be reasonably similar (so "hey jarvis" does not match "hey xiryuu"
/// at loose thresholds), and the combined similarity must reach `threshold`.
pub fn matches_wake_phrase(transcript: &str, phrase: &str, threshold: f32) -> bool {
    let p = wake_words(phrase);
    let t = wake_words(transcript);
    if p.is_empty() || t.is_empty() {
        return false;
    }
    let threshold = if threshold.is_finite() {
        threshold.clamp(0.05, 1.0)
    } else {
        0.5
    };
    let p_join = p.join("");
    let t_join = t.join("");
    if !p_join.is_empty() && t_join.contains(&p_join) {
        return true;
    }
    let n = p.len();
    let sizes = [n.saturating_sub(1).max(1), n, n + 1];
    let mut best = 0.0f32;
    for size in sizes {
        if size == 0 || size > t.len() {
            continue;
        }
        for win in t.windows(size) {
            let candidate = win.join("");
            let sim = word_similarity(&candidate, &p_join);
            if size == p.len() {
                // Every phrase word must be reasonably similar, so a phrase like
                // "hey jarvis" cannot ride on the matching "hey" alone.
                let all_ok = p
                    .iter()
                    .zip(win.iter())
                    .all(|(pw, tw)| word_similarity(tw, pw) >= 0.35);
                if !all_ok {
                    continue;
                }
            } else if size == 1 && p.len() > 1 {
                // Whisper sometimes merges the whole phrase into one token
                // ("heyziryuu"); accept only a close whole-utterance match.
                if sim < threshold.max(0.75) {
                    continue;
                }
            } else {
                // Extra/missing words: the first word must still match, which
                // rejects unrelated phrases that merely start with "hey".
                if word_similarity(&win[0], &p[0]) < 0.70 {
                    continue;
                }
            }
            if sim > best {
                best = sim;
            }
        }
    }
    best >= threshold
}

fn wake_model_for(paths: &AppPaths, audio: &AudioConfig, voice: &VoiceConfig) -> Option<PathBuf> {
    let configured = audio.wake_model.trim();
    if !configured.is_empty() {
        let path = crate::config::expand_tilde(configured);
        if path.is_file() {
            return Some(path);
        }
    }
    let default = paths.default_wake_model();
    if default.is_file() {
        return Some(default);
    }
    let stt = stt_model_path(paths, voice);
    if stt.is_file() {
        return Some(stt);
    }
    None
}

fn transcribe_wake_model(model_path: &Path, samples: &[f32]) -> Result<String, String> {
    if samples.len() < 1_600 {
        return Ok(String::new());
    }
    let audio: Vec<f32> = samples
        .iter()
        .map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    let context = whisper_context_for(model_path)?;
    let mut state = context
        .create_state()
        .map_err(|e| format!("wake: create whisper state: {e}"))?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(whisper_threads());
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_single_segment(true);
    // Auto language; never call set_detect_language(true) (see transcribe_inner).
    params.set_language(None);
    state
        .full(params, &audio)
        .map_err(|e| format!("wake: whisper failed: {e}"))?;
    let mut parts = Vec::new();
    for i in 0..state.full_n_segments() {
        if let Some(seg) = state.get_segment(i) {
            if let Ok(text) = seg.to_str_lossy() {
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
        }
    }
    Ok(parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" "))
}

fn capture_wake_segment(shared: &Shared, audio: &AudioConfig) -> Result<Vec<f32>, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, &audio.input_device)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("wake: could not read input config: {e}"))?;
    let sample_format = supported.sample_format();
    let channels = supported.channels() as usize;
    let input_rate = supported.sample_rate();
    let stream_config = supported.config();
    if channels == 0 || input_rate == 0 {
        return Err("wake: input device reported zero channels/sample rate".into());
    }
    let interleaved: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream = build_input_stream_for_format(
        &device,
        &stream_config,
        sample_format,
        interleaved.clone(),
        stream_error.clone(),
    )?;
    stream
        .play()
        .map_err(|e| format!("wake: could not start capture: {e}"))?;
    if wake_debug() {
        eprintln!(
            "xyrion wake: listening on input={:?} format={:?} channels={} rate={}",
            audio.input_device, sample_format, channels, input_rate
        );
    }

    let vad_base = if audio.vad_threshold.is_finite() {
        audio.vad_threshold.clamp(0.001, 1.0)
    } else {
        0.02
    };
    // Wake phrases often contain a short pause between words ("hey ... xiryuu");
    // use a longer hangover than normal dictation so the whole phrase stays in
    // one segment (the next turn's transcription blocks capture briefly).
    let silence_ms = audio.silence_ms.max(1_500);
    let started = Instant::now();
    let mut noise = NoiseTracker::new();
    let mut threshold = noise.threshold(vad_base);
    let mut has_speech = false;
    let mut speech_started: Option<Instant> = None;
    let mut last_speech = started;
    let mut processed = 0usize;
    let mut max_rms = 0.0f32;
    let mut stop_reason: Option<bool> = None; // Some(true) = segment captured

    while stop_reason.is_none() {
        std::thread::sleep(Duration::from_millis(RECORD_POLL_MS));
        let (idle, enabled) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (s.state == AssistantState::Idle, s.config.audio.wake_enabled)
        };
        if !idle || !enabled {
            stop_reason = Some(false);
            break;
        }
        let (rms, total, got_new) = {
            let guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
            let total = guard.len();
            let start = processed.min(total);
            let got_new = total > start;
            (
                rms_interleaved(&guard[start..total], channels),
                total,
                got_new,
            )
        };
        processed = total;
        let now = Instant::now();
        if got_new && rms > max_rms {
            max_rms = rms;
        }
        // Learn the ambient noise floor while waiting for the wake phrase; freeze
        // it once speech starts. Each segment calibrates over ~240 ms; the captured
        // buffer includes audio from the start of the segment, so a phrase that
        // began inside calibration still ends up in the transcript.
        if !got_new {
            // No new samples this poll; don't let a zero-length chunk poison the
            // calibration window or look like silence.
        } else if noise.is_calibrating() {
            if noise.calibrate(rms) {
                threshold = noise.threshold(vad_base);
                if noise.calibration_peak() > threshold {
                    has_speech = true;
                    speech_started = Some(now);
                    last_speech = now;
                }
            } else {
                threshold = noise.threshold(vad_base);
            }
        } else if !has_speech {
            noise.observe_ambient(rms);
            threshold = noise.threshold(vad_base);
        }
        if got_new && !noise.is_calibrating() && rms > threshold {
            if speech_started.is_none() {
                speech_started = Some(now);
                if wake_debug() {
                    eprintln!(
                        "xyrion wake: speech start rms={:.4} threshold={:.4} noise={:.4}",
                        rms,
                        threshold,
                        noise.value.unwrap_or(0.0)
                    );
                }
            }
            has_speech = true;
            last_speech = now;
        }
        if stream_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            stop_reason = Some(false);
            break;
        }
        let elapsed_ms = now.duration_since(started).as_millis() as u64;
        if has_speech {
            // Cap the spoken part (not the waiting-for-speech time before it).
            let speech_ms = speech_started
                .map(|t| now.duration_since(t).as_millis() as u64)
                .unwrap_or(0);
            if now.duration_since(last_speech).as_millis() as u64 >= silence_ms
                || speech_ms >= 4_500
            {
                stop_reason = Some(true);
            }
        } else if elapsed_ms >= NO_SPEECH_TIMEOUT_MS {
            stop_reason = Some(false);
        }
    }
    drop(stream);
    if wake_debug() {
        eprintln!(
            "xyrion wake: segment stop={:?} elapsed={}ms max_rms={:.4} threshold={:.4} noise={:.4} speech={}",
            stop_reason,
            started.elapsed().as_millis(),
            max_rms,
            threshold,
            noise.value.unwrap_or(0.0),
            has_speech
        );
    }
    if stop_reason != Some(true) || !has_speech {
        return Ok(Vec::new());
    }
    let data = {
        let mut guard = interleaved.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    };
    let mono = downmix_interleaved(&data, channels);
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let mono_16k = resample_audio(&mono, input_rate, TARGET_SAMPLE_RATE);
    let trim_threshold = (threshold * 0.55).max(0.006);
    let trimmed = trim_near_silence(&mono_16k, TARGET_SAMPLE_RATE, trim_threshold);
    if trimmed.len() < MIN_UTTERANCE_SAMPLES {
        return Ok(Vec::new());
    }
    Ok(trimmed)
}

fn wake_loop(shared: Shared, paths: AppPaths, tx: BackendTx) {
    let mut warned = false;
    loop {
        let (enabled, idle, audio, voice) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.config.audio.wake_enabled,
                s.state == AssistantState::Idle,
                s.config.audio.clone(),
                s.config.voice.clone(),
            )
        };
        if !enabled || !idle {
            std::thread::sleep(Duration::from_millis(120));
            continue;
        }
        let Some(model) = wake_model_for(&paths, &audio, &voice) else {
            if !warned {
                eprintln!(
                    "xyrion wake: model wake tidak ditemukan (unduh ggml-tiny-q5_1.bin via ./install.sh) — wake word nonaktif sampai model tersedia."
                );
                warned = true;
            }
            std::thread::sleep(Duration::from_secs(3));
            continue;
        };
        warned = false;
        match capture_wake_segment(&shared, &audio) {
            Ok(samples) if !samples.is_empty() => {
                let phrase = audio.wake_phrase.as_str();
                let threshold = audio.wake_threshold;
                match transcribe_wake_model(&model, &samples) {
                    Ok(text) => {
                        let matched = matches_wake_phrase(&text, phrase, threshold);
                        if wake_debug() {
                            eprintln!(
                                "xyrion wake: transcript={:?} ({} samples) match={}",
                                text,
                                samples.len(),
                                matched
                            );
                        }
                        if matched {
                            let _ = tx.send(BackendMsg::WakeDetected);
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                    Err(e) => {
                        if wake_debug() {
                            eprintln!("xyrion wake: transcription error: {e}");
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                if wake_debug() {
                    eprintln!("xyrion wake: capture error: {e}");
                }
                // No device / transient capture error: avoid a busy loop.
                std::thread::sleep(Duration::from_millis(800));
            }
        }
    }
}

/// Spawn the background wake-word listener thread. It captures the microphone
/// only while the app is idle and wake is enabled, uses a light RMS VAD to cut
/// speech segments, transcribes them with Whisper tiny and fuzzy-matches the
/// configured wake phrase. On a match it sends `BackendMsg::WakeDetected`.
pub fn spawn_wake_listener(shared: Shared, paths: AppPaths, tx: BackendTx) {
    let spawned = std::thread::Builder::new()
        .name("xyrion-wake".into())
        .spawn(move || wake_loop(shared, paths, tx));
    if let Err(e) = spawned {
        eprintln!("xyrion wake: failed to start listener thread: {e}");
    }
}

#[cfg(test)]
mod v02_tests {
    use super::*;

    #[test]
    fn noise_tracker_skips_startup_silence_and_freezes_on_speech() {
        // Startup zeros must not calibrate the floor to zero.
        let mut n = NoiseTracker::new();
        for _ in 0..12 {
            assert!(!n.calibrate(0.0));
        }
        assert!(n.is_calibrating());
        for _ in 0..8 {
            n.calibrate(0.037);
        }
        assert!(!n.is_calibrating());
        let t = n.threshold(0.02);
        assert!(t > 0.06 && t < 0.09, "threshold={t}");
        assert!(n.calibration_peak() < t);
    }

    #[test]
    fn adaptive_vad_threshold_lifts_above_noise_floor() {
        // Quiet mic keeps the configured minimum.
        assert!((vad_threshold_for(0.02, None) - 0.02).abs() < 1e-6);
        assert!((vad_threshold_for(0.02, Some(0.003)) - 0.02).abs() < 1e-6);
        // The reported user's ambient noise floor (~0.037) must no longer trigger VAD.
        let noisy = vad_threshold_for(0.02, Some(0.037));
        assert!(noisy > 0.06 && noisy < 0.09, "threshold={noisy}");
        // A user-configured higher minimum is respected.
        assert!(vad_threshold_for(0.1, Some(0.037)) >= 0.1);
        // Very loud ambient noise still gets a threshold above the floor.
        let loud = vad_threshold_for(0.02, Some(0.12));
        assert!(loud > 0.12, "threshold={loud}");
        // Garbage inputs fall back to the default minimum.
        assert!((vad_threshold_for(f32::NAN, None) - 0.02).abs() < 1e-6);
        assert!((vad_threshold_for(0.02, Some(f32::NAN)) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn wake_phrase_matching_variants() {
        assert!(matches_wake_phrase("hey xiryuu", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase("Hey Xiryuu!", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase("hei xiryu", "hey xiryuu", 0.5));
        // Real Whisper-tiny output for an edge-tts "Hey Xiryuu" sample: the
        // name is heard as "zero you", split into three words.
        assert!(matches_wake_phrase("Hey, zero you.", "hey xiryuu", 0.5));
        // Whisper may merge the phrase into one token.
        assert!(matches_wake_phrase("heyziryuu", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("halo apa kabar", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey jarvis", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey what's up", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("hey siri", "hey xiryuu", 0.5));
        assert!(!matches_wake_phrase("", "hey xiryuu", 0.5));
        assert!(matches_wake_phrase(
            "please hey xiryuu now",
            "hey xiryuu",
            0.5
        ));
    }

    #[test]
    fn sanitizer_strips_markdown_and_symbols() {
        let input = "# Judul\n\n- **satu** poin\n- dua poin\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n[tautan](https://example.com) dan 50% & 2 -> 3\n\n```rust\nlet x = 1;\n```\n\n> kutipan";
        let out = sanitize_for_tts(input);
        assert!(out.contains("Judul"));
        assert!(out.contains("satu poin"));
        assert!(out.contains("Tabel sudah ditampilkan di layar."));
        assert!(out.contains("Kode sudah ditampilkan di layar."));
        assert!(out.contains("tautan"));
        assert!(!out.contains("https://"));
        assert!(out.contains("50 persen"));
        assert!(out.contains(" dan "));
        assert!(out.contains("menjadi"));
        assert!(!out.contains("```"));
        assert!(!out.contains('|'));
    }
}
