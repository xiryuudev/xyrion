//! Continuous PCM playback for streaming sources (Gemini Live audio).
//!
//! [`PcmStreamPlayer`] owns one cpal output stream for the whole turn and lets
//! the caller append mono samples at any source rate while audio is already
//! playing. Audio starts as soon as the first chunk arrives; later chunks are
//! resampled to the device rate and appended to the same buffer, so there is no
//! per-chunk device open and no gap between chunks.
//!
//! The orb level is driven from the RMS of the block that is actually being
//! played (same as the existing TTS playback path), so the orb pulses while the
//! Live model speaks.

use crate::config::AudioConfig;
use crate::state::Shared;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Buffer state shared with the audio callback.
struct StreamState {
    /// Mono samples already resampled to the device rate and scaled by volume.
    samples: Vec<f32>,
    /// Playback cursor (frames consumed).
    pos: usize,
    /// Set once the producer will append nothing further.
    finished: bool,
}

/// Extra time to let the device drain its queued buffer after the last append.
const DRAIN_GRACE: Duration = Duration::from_millis(250);
/// Bounds for how long `finish` waits for the queued audio to play out.
const MIN_FINISH_WAIT: Duration = Duration::from_secs(2);
const MAX_FINISH_WAIT: Duration = Duration::from_secs(120);

pub struct PcmStreamPlayer {
    stream: cpal::Stream,
    state: Arc<Mutex<StreamState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    stream_error: Arc<Mutex<Option<String>>>,
    device_rate: u32,
    source_rate: u32,
    volume: f32,
    /// Frames appended so far, used to estimate how long `finish` should wait.
    appended_frames: Arc<AtomicUsize>,
    /// When the first samples were queued; `finish` must not return before the
    /// queued audio has had time to play, even if the callback already consumed
    /// it into a large device buffer.
    first_push_at: Option<Instant>,
    stopped: bool,
}

impl PcmStreamPlayer {
    /// Open the configured output device and start an empty stream.
    ///
    /// Errors are returned as strings because the Live path degrades to
    /// text-only output rather than failing the turn.
    pub fn open(
        _shared: &Shared,
        audio: &AudioConfig,
        volume: f32,
        source_rate: u32,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = select_output_device(&host, &audio.output_device)
            .map_err(|e| format!("perangkat output: {e}"))?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("konfigurasi output default: {e}"))?;
        let sample_format = supported.sample_format();
        let channels = supported.channels() as usize;
        let device_rate = supported.sample_rate();
        if channels == 0 || device_rate == 0 {
            return Err("perangkat output melaporkan channel/sample rate tidak valid".into());
        }
        let config = supported.config();
        let volume = normalize_volume(volume);

        let state = Arc::new(Mutex::new(StreamState {
            samples: Vec::new(),
            pos: 0,
            finished: false,
        }));
        let done = Arc::new(AtomicBool::new(false));
        let level_bits = Arc::new(AtomicU32::new(0));
        let stream_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let appended_frames = Arc::new(AtomicUsize::new(0));

        let stream = build_stream(
            &device,
            &config,
            sample_format,
            channels,
            state.clone(),
            done.clone(),
            level_bits.clone(),
            stream_error.clone(),
        )?;
        stream
            .play()
            .map_err(|e| format!("gagal memulai output audio: {e}"))?;

        Ok(Self {
            stream,
            state,
            done,
            level_bits,
            stream_error,
            device_rate,
            source_rate,
            volume,
            appended_frames,
            first_push_at: None,
            stopped: false,
        })
    }

    /// Append mono samples at the player's source rate.
    pub fn push(&mut self, samples: &[f32]) -> Result<(), String> {
        if self.stopped || samples.is_empty() {
            return Ok(());
        }
        if let Some(err) = self
            .stream_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(format!("error output audio: {err}"));
        }
        let mut resampled = resample_audio(samples, self.source_rate, self.device_rate);
        if resampled.is_empty() {
            return Ok(());
        }
        for sample in &mut resampled {
            *sample = (*sample * self.volume).clamp(-1.0, 1.0);
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.samples.extend_from_slice(&resampled);
        self.appended_frames
            .fetch_add(resampled.len(), Ordering::Relaxed);
        if self.first_push_at.is_none() {
            self.first_push_at = Some(Instant::now());
        }
        Ok(())
    }

    /// Drive the orb level from the played RMS (called while a turn is active).
    pub fn update_level(&self, shared: &Shared) {
        let rms = f32::from_bits(self.level_bits.load(Ordering::Relaxed));
        let level = rms_to_level(rms);
        crate::state::with_shared(shared, |s| s.level = level);
    }

    /// Stop immediately, dropping whatever is still queued (barge-in / Stop).
    pub fn stop(&mut self, shared: &Shared) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.samples.clear();
            guard.pos = 0;
            guard.finished = true;
        }
        crate::state::with_shared(shared, |s| s.level = 0.0);
    }

    /// Mark the producer as finished and wait (bounded) for playback to drain.
    pub fn finish(&mut self, shared: &Shared) {
        if self.stopped {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.finished = true;
        }
        let frames = self.appended_frames.load(Ordering::Relaxed);
        let audio_secs = frames as f64 / self.device_rate.max(1) as f64;
        let wait = Duration::from_secs_f64(audio_secs)
            .saturating_add(Duration::from_secs(2))
            .clamp(MIN_FINISH_WAIT, MAX_FINISH_WAIT);
        let started = Instant::now();
        let play_started = self.first_push_at.unwrap_or(started);
        let required_play = Duration::from_secs_f64(audio_secs).saturating_add(DRAIN_GRACE);
        let mut drained_at: Option<Instant> = None;
        while started.elapsed() < wait {
            let (pos, total) = {
                let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                (guard.pos, guard.samples.len())
            };
            // `pos >= total` only means the callback consumed the samples into
            // the device buffer; it may still be playing. Wait for the queued
            // audio's real-time duration plus a short drain grace so the tail
            // is not cut off (intermittent <0.5 s truncation bug).
            if drain_ready(pos, total, play_started.elapsed(), required_play) {
                if drained_at.is_none() {
                    drained_at = Some(Instant::now());
                }
                if drained_at
                    .map(|t| t.elapsed() >= DRAIN_GRACE)
                    .unwrap_or(false)
                {
                    break;
                }
            }
            self.update_level(shared);
            // Barge-in during the drain: stop right away.
            if crate::state::with_shared(shared, |s| s.cancel.load(Ordering::SeqCst)) {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.samples.clear();
                guard.pos = 0;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        crate::state::with_shared(shared, |s| s.level = 0.0);
        let _ = &self.done;
        let _ = &self.stream;
    }
}

impl Drop for PcmStreamPlayer {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.samples.clear();
        guard.finished = true;
    }
}

/// Best-effort device label (cpal 0.18 exposes description/id, not name()).
fn device_label(device: &cpal::Device) -> String {
    match device.description() {
        Ok(desc) if !desc.name().trim().is_empty() => desc.name().to_string(),
        _ => match device.id() {
            Ok(id) => id.to_string(),
            Err(_) => "<unknown audio device>".to_string(),
        },
    }
}

fn normalize_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Map a played RMS into a 0..1 orb level (matches the TTS playback curve).
fn rms_to_level(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0.0;
    }
    let scaled = (rms * 6.0).sqrt();
    scaled.clamp(0.0, 1.0)
}

fn select_output_device(host: &cpal::Host, wanted: &str) -> Result<cpal::Device, String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return host
            .default_output_device()
            .ok_or_else(|| "tidak ada perangkat output default".to_string());
    }
    let devices = host
        .output_devices()
        .map_err(|e| format!("daftar perangkat output: {e}"))?;
    let wanted_lower = wanted.to_lowercase();
    for device in devices {
        let label = device_label(&device);
        if label.to_lowercase().contains(&wanted_lower) {
            return Ok(device);
        }
    }
    Err(format!("perangkat output '{wanted}' tidak ditemukan"))
}

/// Linear resampling between arbitrary rates (same algorithm as `voice.rs`).
fn resample_audio(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let ratio = to_rate as f64 / from_rate as f64;
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i as f64 / ratio;
        let idx = src.floor() as usize;
        let frac = (src - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// True when the callback has consumed every queued sample AND the queued
/// audio has had its real-time duration to play out (plus drain grace).
fn drain_ready(pos: usize, total: usize, play_elapsed: Duration, required: Duration) -> bool {
    pos >= total && play_elapsed >= required
}

fn build_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    channels: usize,
    state: Arc<Mutex<StreamState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    use cpal::SampleFormat;
    macro_rules! build {
        ($ty:ty) => {
            build_typed::<$ty>(
                device,
                config,
                channels,
                state.clone(),
                done.clone(),
                level_bits.clone(),
                err_slot.clone(),
            )
        };
    }
    match format {
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U32 => build!(u32),
        other => Err(format!("format sample output tidak didukung: {other}")),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    state: Arc<Mutex<StreamState>>,
    done: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    err_slot: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let err_slot2 = err_slot.clone();
    device
        .build_output_stream(
            config.clone(),
            move |output: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let mut guard = match state.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let total = guard.samples.len();
                let mut sum = 0.0f64;
                let mut counted = 0usize;
                for frame in output.chunks_mut(channels.max(1)) {
                    let sample = if guard.pos < total {
                        let value = guard.samples[guard.pos];
                        guard.pos += 1;
                        value
                    } else {
                        0.0
                    };
                    sum += (sample as f64) * (sample as f64);
                    counted += 1;
                    let converted = T::from_sample(sample);
                    for slot in frame.iter_mut() {
                        *slot = converted;
                    }
                }
                if counted > 0 {
                    let rms = (sum / counted as f64).sqrt() as f32;
                    level_bits.store(rms.to_bits(), Ordering::Relaxed);
                }
                if guard.finished && guard.pos >= total {
                    done.store(true, Ordering::Release);
                }
            },
            move |err| {
                if let Ok(mut slot) = err_slot2.lock() {
                    *slot = Some(err.to_string());
                }
            },
            None,
        )
        .map_err(|e| format!("membangun stream output: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_length_proportional() {
        let input = vec![0.0f32; 480];
        let out = resample_audio(&input, 24_000, 48_000);
        assert_eq!(out.len(), 960);
        let down = resample_audio(&input, 48_000, 24_000);
        assert_eq!(down.len(), 240);
    }

    #[test]
    fn resampling_is_identity_at_same_rate() {
        let input = vec![0.1f32, -0.2, 0.3];
        assert_eq!(resample_audio(&input, 24_000, 24_000), input);
    }

    #[test]
    fn empty_and_zero_rate_are_safe() {
        assert!(resample_audio(&[], 24_000, 48_000).is_empty());
        assert!(resample_audio(&[0.1], 0, 48_000).is_empty());
        assert!(resample_audio(&[0.1], 24_000, 0).is_empty());
    }

    #[test]
    fn volume_is_clamped() {
        assert_eq!(normalize_volume(2.0), 1.0);
        assert_eq!(normalize_volume(-1.0), 0.0);
        assert_eq!(normalize_volume(f32::NAN), 1.0);
    }

    #[test]
    fn drain_waits_for_real_time_playback_not_just_callback_consumption() {
        let required = Duration::from_millis(1550);
        // Callback already consumed all samples into a large device buffer:
        // must still wait until the audio has had time to play.
        assert!(!drain_ready(100, 100, Duration::from_millis(200), required));
        assert!(drain_ready(100, 100, required, required));
        // Callback has not consumed everything yet: never ready.
        assert!(!drain_ready(50, 100, Duration::from_secs(5), required));
    }

    #[test]
    fn orb_level_curve_is_bounded() {
        assert_eq!(rms_to_level(0.0), 0.0);
        assert_eq!(rms_to_level(f32::NAN), 0.0);
        let loud = rms_to_level(1.0);
        assert!((0.0..=1.0).contains(&loud));
    }
}
