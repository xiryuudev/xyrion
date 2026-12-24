//! Streaming playback for Gemini Live audio.
//!
//! Live returns 24 kHz mono signed 16-bit PCM in small chunks while the model is
//! still generating. This module drives one continuous cpal stream per turn:
//! audio starts as soon as the first chunk arrives, later chunks are appended to
//! the same device stream (no gaps, no per-chunk device open), and barge-in
//! stops playback immediately.
//!
//! The actual device plumbing lives in [`crate::voice`] (`PcmStreamPlayer`), which
//! already knows how to pick the configured output device, resample to the
//! device rate, apply volume and drive the orb level from the played RMS.

use crate::config::AudioConfig;
use crate::state::Shared;
use std::time::{Duration, Instant};

use crate::live::OUTPUT_SAMPLE_RATE;

/// The docs warn that a turn can begin with a tiny all-zero chunk (a few bytes).
/// Feeding it to the resampler produces a click and skews time-to-first-audio.
const MAX_LEADING_SILENCE_BYTES: usize = 4;

/// Streaming speaker for one Live turn.
pub struct LiveSpeaker {
    player: Option<crate::live::player::PcmStreamPlayer>,
    audio: AudioConfig,
    volume: f32,
    /// Bytes received before the first non-silent chunk (for the leading-silence filter).
    leading_bytes: usize,
    /// True once real (non-zero) audio has been pushed to the device.
    heard_audio: bool,
    /// Set when the turn was interrupted; later chunks are discarded.
    stopped: bool,
    started: Instant,
    first_audio_at: Option<Instant>,
    samples_played: u64,
}

impl LiveSpeaker {
    pub fn new(shared: &Shared) -> Self {
        let (audio, volume) = {
            let s = shared.lock().unwrap_or_else(|p| p.into_inner());
            (s.config.audio.clone(), s.config.voice.volume)
        };
        Self {
            player: None,
            audio,
            volume,
            leading_bytes: 0,
            heard_audio: false,
            stopped: false,
            started: Instant::now(),
            first_audio_at: None,
            samples_played: 0,
        }
    }

    /// True once at least one real audio sample has been queued for playback.
    ///
    /// The engine uses this to decide whether a Live failure may still be
    /// answered by the fallback brain in the same turn.
    pub fn heard_audio(&self) -> bool {
        self.heard_audio
    }

    /// Milliseconds from the first chunk to the first audio sample being queued.
    pub fn first_audio_ms(&self) -> Option<u64> {
        self.first_audio_at
            .map(|t| t.duration_since(self.started).as_millis() as u64)
    }

    /// Append one chunk of 24 kHz mono f32 samples.
    ///
    /// `raw_len` is the byte length of the PCM as received (before f32
    /// conversion) and is only used to implement the leading-silence filter.
    pub fn push(&mut self, samples: &[f32], raw_len: usize, shared: &Shared) -> Result<(), String> {
        if self.stopped || samples.is_empty() {
            return Ok(());
        }
        if self.cancelled(shared) {
            self.stop(shared);
            return Ok(());
        }
        // Drop the tiny all-zero prefix some turns start with.
        if !self.heard_audio && samples.iter().all(|s| *s == 0.0) {
            self.leading_bytes += raw_len;
            if self.leading_bytes <= MAX_LEADING_SILENCE_BYTES {
                return Ok(());
            }
        }
        if self.player.is_none() {
            let player = crate::live::player::PcmStreamPlayer::open(
                shared,
                &self.audio,
                self.volume,
                OUTPUT_SAMPLE_RATE,
            )?;
            self.player = Some(player);
        }
        if let Some(player) = self.player.as_mut() {
            player.push(samples)?;
        }
        if !self.heard_audio {
            self.heard_audio = true;
            self.first_audio_at = Some(Instant::now());
        }
        self.samples_played += samples.len() as u64;
        Ok(())
    }

    /// Barge-in / Stop: silence immediately and discard later chunks.
    pub fn stop(&mut self, shared: &Shared) {
        self.stopped = true;
        if let Some(mut player) = self.player.take() {
            player.stop(shared);
        }
    }

    /// Mark the end of the turn: let the device drain what is already queued.
    ///
    /// Blocks until playback finishes (bounded), so the caller's
    /// `Speaking` → `Idle` transition happens after the audio really ended.
    pub fn finish(&mut self, shared: &Shared) -> PlaybackSummary {
        let summary = PlaybackSummary {
            samples_played: self.samples_played,
            first_audio_ms: self.first_audio_ms(),
            cancelled: self.stopped,
        };
        if let Some(mut player) = self.player.take() {
            player.finish(shared);
        }
        summary
    }

    fn cancelled(&self, shared: &Shared) -> bool {
        shared
            .lock()
            .map(|s| s.cancel.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
    }
}

/// What a finished Live turn actually played (logged + used by tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackSummary {
    pub samples_played: u64,
    pub first_audio_ms: Option<u64>,
    pub cancelled: bool,
}

impl PlaybackSummary {
    pub fn duration_ms(&self) -> u64 {
        self.samples_played * 1_000 / OUTPUT_SAMPLE_RATE as u64
    }
}

/// Convert raw s16le little-endian PCM into f32 samples.
///
/// Odd trailing bytes are ignored; non-finite values cannot occur for i16.
pub fn pcm_s16le_to_f32(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut iter = bytes.chunks_exact(2);
    for pair in &mut iter {
        let sample = i16::from_le_bytes([pair[0], pair[1]]);
        out.push(sample as f32 / 32768.0);
    }
    out
}

/// True when a PCM buffer carries no audible signal (all samples zero).
///
/// Used to distinguish "the model sent only the leading zero chunk" from real
/// speech when deciding whether a turn produced audio.
pub fn is_silent(samples: &[f32]) -> bool {
    samples.iter().all(|s| s.abs() < f32::EPSILON)
}

/// Upper bound for waiting on the device to drain one turn's audio.
pub const MAX_FINISH_WAIT: Duration = Duration::from_secs(120);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_conversion_roundtrips_amplitude() {
        let bytes = [0x00, 0x00, 0xFF, 0x7F, 0x00, 0x80, 0xFF, 0xFF];
        let samples = pcm_s16le_to_f32(&bytes);
        assert_eq!(samples.len(), 4);
        assert_eq!(samples[0], 0.0);
        assert!((samples[1] - (32767.0 / 32768.0)).abs() < 1e-6);
        assert!((samples[2] + 1.0).abs() < 1e-6);
        assert!((samples[3] + (1.0 / 32768.0)).abs() < 1e-6);
    }

    #[test]
    fn pcm_conversion_ignores_trailing_odd_byte() {
        let bytes = [0x01, 0x00, 0x02];
        assert_eq!(pcm_s16le_to_f32(&bytes).len(), 1);
    }

    #[test]
    fn silence_detection() {
        assert!(is_silent(&[0.0, 0.0, 0.0]));
        assert!(!is_silent(&[0.0, 0.001, 0.0]));
        assert!(is_silent(&[]));
    }

    #[test]
    fn playback_summary_duration_uses_24khz() {
        let summary = PlaybackSummary {
            samples_played: 24_000,
            first_audio_ms: Some(420),
            cancelled: false,
        };
        assert_eq!(summary.duration_ms(), 1_000);
    }
}
