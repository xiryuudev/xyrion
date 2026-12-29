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
    /// The automatic turn-start screenshot is captured on a helper thread in
    /// parallel with recording (capturing synchronously here would clip the
    /// first syllable); the image is queued to the engine as an incremental
    /// turn — probed against the real API, the model then answers questions
    /// about the image over voice, whether it lands before or during the
    /// streamed audio. Capture failure just means no image this turn.
    pub(crate) fn begin_live_voice_turn(&mut self) -> Result<(), LiveFailure> {
        self.ensure_live_session()?;
        // Voice turns start before the new user message exists in the DB; the
        // newest user row is therefore the previous prompt.
        let prev_prompt_at = self
            .db
            .last_user_message_time(&self.session_id)
            .ok()
            .flatten();
        let prompt_gap =
            crate::backend::prompt::PromptGap::from_db_timestamp(prev_prompt_at.as_deref());
        self.send_live_context_update(prompt_gap.as_ref());
        self.live_turn_tools.clear();
        self.live_verify_left = 2;
        self.live_shot_sent.store(false, Ordering::SeqCst);
        let cmd_tx = self.live.as_ref().map(|h| h.command_sender());
        if let Some(live) = self.live.as_mut() {
            live.begin_turn().map_err(|e| LiveFailure::Transport {
                message: e,
                heard_audio: false,
            })?;
        }
        if let Some(cmd_tx) = cmd_tx {
            let cfg = self.config();
            if cfg.screen.auto_context {
                let shared = self.shared.clone();
                let sent = self.live_shot_sent.clone();
                let spawned = std::thread::Builder::new()
                    .name("xyrion-live-shot".into())
                    .spawn(move || {
                        let ctx =
                            crate::backend::screen_context::capture_for_live_turn(&shared, &cfg);
                        // The caption rides with the image: without the
                        // logical/physical dimensions text the model cannot
                        // convert anything it sees into tool coordinates.
                        let caption = ctx.prompt_prefix();
                        if let Some((mime, bytes)) = ctx.image_bytes() {
                            if cmd_tx
                                .send(crate::live::LiveCmd::Image {
                                    mime,
                                    data: bytes,
                                    caption: Some(caption),
                                })
                                .is_ok()
                            {
                                sent.store(true, Ordering::SeqCst);
                            }
                        }
                    });
                if spawned.is_err() {
                    eprintln!("xyrion live: gagal membuat thread screenshot turn");
                }
            }
        }
        Ok(())
    }
}
