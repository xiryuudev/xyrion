//! Voice-path glue for the Live brain.
//!
//! The existing recording loop (`voice::record_utterance_inner`) already tees
//! 16 kHz mono samples into an `mpsc` channel for the v0.13 Live *STT* path. The
//! Live *brain* reuses the same tee shape, but the engine receives the audio
//! incrementally (so the model starts listening while the user is still
//! speaking) and the transcription comes from the model instead of a separate
//! STT call.
//!
//! This module owns the bridge thread that forwards recorded audio to the
//! engine while the worker keeps polling Stop/barge-in.

use crate::backend::live_glue::{LiveFailure, LiveTurnResult};
use crate::backend::Worker;
use crate::state::AssistantState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Forward microphone chunks to the engine while recording runs.
pub(crate) struct LiveRecording {
    stop: Arc<AtomicBool>,
    /// Forwarder thread; joined in `finish`/`drop` so every queued PCM chunk is
    /// delivered before the caller sends `audioStreamEnd`.
    forwarder: Option<std::thread::JoinHandle<()>>,
}

impl LiveRecording {
    /// Spawn the forwarding thread: `pcm_rx` receives 16 kHz mono chunks from the
    /// recorder, each is handed to the Live engine.
    pub(crate) fn spawn(pcm_rx: Receiver<Vec<f32>>, cmd_tx: Sender<crate::live::LiveCmd>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let forwarder = std::thread::Builder::new()
            .name("xyrion-live-pcm".into())
            .spawn(move || loop {
                match pcm_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(chunk) => {
                        if cmd_tx.send(crate::live::LiveCmd::Audio(chunk)).is_err() {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if stop_flag.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            })
            .ok()
            .expect("gagal membuat thread xyrion-live-pcm");
        Self {
            stop,
            forwarder: Some(forwarder),
        }
    }

    /// Signal the forwarder to stop and wait until it has drained the queued
    /// PCM. Must complete before `audioStreamEnd` is sent, otherwise the end
    /// marker could overtake the last audio chunks.
    pub(crate) fn finish(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.forwarder.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveRecording {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Worker {
    /// Run one voice turn through the Live brain.
    ///
    /// `samples` is the captured utterance (used only for logging / fallback);
    /// the audio already reached the engine while recording.
    pub(crate) fn run_live_voice_turn(
        &mut self,
        samples_len: usize,
    ) -> Result<LiveTurnResult, LiveFailure> {
        if let Some(live) = self.live.as_mut() {
            live.end_audio().map_err(|e| LiveFailure::Transport {
                message: e,
                heard_audio: live.heard_audio(),
            })?;
        }
        let _ = samples_len;
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Thinking, "Berpikir...");
            s.voice_interim.clear();
        });
        self.drive_live_events(Instant::now())
    }

    /// Begin a Live voice turn: create/refresh the session and start it.
    ///
    /// Called before recording starts so the handshake overlaps with speech.
    pub(crate) fn begin_live_voice_turn(&mut self) -> Result<(), LiveFailure> {
        self.ensure_live_session()?;
        if let Some(live) = self.live.as_mut() {
            live.begin_turn().map_err(|e| LiveFailure::Transport {
                message: e,
                heard_audio: false,
            })?;
        }
        Ok(())
    }
}
