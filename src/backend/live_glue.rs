//! Worker-side glue for the Live brain.
//!
//! The engine thread owns the socket and the speaker; the worker owns tool
//! execution, the chat transcript, the DB and the orb. This module is the bridge
//! between the two, kept out of `worker.rs` so the turn loop there stays
//! readable.
//!
//! Responsibilities:
//! - resolve `[llm.live]` into a usable [`LiveHandle`] (key, prompt, tools,
//!   history) and reconnect when the exposed toolset changes;
//! - drive one Live turn: begin, stream audio (or a text turn), service events
//!   (transcripts, tool calls, interruptions), and finish with a
//!   [`LiveTurnResult`] the worker can persist and speak about;
//! - decide when to fall back to the HTTP profile.

use crate::backend::Worker;
use crate::live::engine::{LiveEvent, LiveHandle, ToolReply};
use crate::live::session::LiveToolCall;
use crate::live::{prompt as live_prompt, tools as live_tools};
use crate::state::{AssistantState, ChatRole};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Result of one Live turn.
pub(crate) struct LiveTurnResult {
    /// Assistant text built from `outputTranscription` (what was actually said).
    pub text: String,
    /// User text from `inputTranscription` (may be empty for typed turns).
    pub user_text: String,
    pub playback_ms: u64,
    pub first_audio_ms: Option<u64>,
    pub tool_rounds: usize,
}

/// Everything the worker needs to present a finished Live turn.
pub(crate) struct LiveTurnDetail {
    pub text: String,
    pub playback_ms: u64,
    pub first_audio_ms: Option<u64>,
    pub tool_rounds: usize,
}

/// Why a Live turn gave up (worker decides between fallback and an error).
#[derive(Clone, Debug)]
pub(crate) enum LiveFailure {
    /// No key / disabled / not configured: silently use the HTTP profile.
    Unavailable(String),
    /// Connection or protocol failure. `heard_audio` says whether the user
    /// already heard part of an answer (then a same-turn fallback would repeat).
    Transport { message: String, heard_audio: bool },
    /// Live produced no usable output for this turn.
    Empty(String),
}

impl Worker {
    /// True when the configured brain should try Live for a conversational turn.
    pub(crate) fn live_brain_enabled(&self) -> bool {
        let cfg = self.config();
        if !cfg.llm.live.enabled {
            return false;
        }
        if cfg.llm.live.brain.eq_ignore_ascii_case("api") {
            return false;
        }
        !cfg.llm.live.resolved_api_key(&cfg.voice).is_empty()
    }

    /// Ensure a live session matching the current toolset exists.
    ///
    /// Live fixes its tool list at setup time, so a skill/MCP change forces a
    /// reconnect (the engine keeps the conversation through resumption).
    pub(crate) fn ensure_live_session(&mut self) -> Result<(), LiveFailure> {
        let cfg = self.config();
        let live_cfg = cfg.llm.live.clone();
        let mcp_tools = self.mcp.llm_tools(&cfg.mcp);
        let defs = crate::backend::tools::build_tool_defs(&self.skills, &mcp_tools);
        let decls = live_tools::declarations(&defs, &live_cfg);
        let live_debug = std::env::var("XYRION_LIVE_DEBUG")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        if live_debug {
            let fp = live_tools::fingerprint(&decls);
            match self.live.as_ref() {
                Some(h) => eprintln!(
                    "xyrion live dbg: ensure alive={} fp_lama={:016x} fp_baru={:016x}",
                    h.is_alive(),
                    h.fingerprint(),
                    fp
                ),
                None => eprintln!("xyrion live dbg: ensure belum ada sesi, fp_baru={fp:016x}"),
            }
        }
        if decls.is_empty() {
            return Err(LiveFailure::Unavailable(
                "tidak ada tool yang bisa diekspos ke Live".into(),
            ));
        }
        if let Some(handle) = self.live.as_mut() {
            if handle.is_alive() {
                if !handle
                    .refresh_tools(&decls)
                    .map_err(|e| LiveFailure::Transport {
                        message: e,
                        heard_audio: false,
                    })?
                {
                    return Ok(());
                }
                // A new toolset was requested: drop the old session and rebuild.
                self.live = None;
            } else {
                self.live = None;
            }
        }
        let (skills_snapshot, facts_snapshot, inbox_snapshot) =
            crate::state::with_shared(&self.shared, |s| {
                (s.skills.clone(), s.facts.clone(), s.inbox.clone())
            });
        let prompt = live_prompt::build_live_prompt(
            &cfg,
            &skills_snapshot,
            &facts_snapshot,
            &inbox_snapshot,
        );
        let history = self.live_history_for_seed(cfg.llm.live.history_turns);
        let timeout = Duration::from_secs(10);
        let handle = LiveHandle::spawn(
            self.shared.clone(),
            live_cfg,
            cfg.voice.clone(),
            prompt,
            decls,
            history,
            timeout,
        )
        .map_err(|e| LiveFailure::Transport {
            message: e,
            heard_audio: false,
        })?;
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(
                crate::state::ActivityKind::Llm,
                "Otak Live",
                format!("Sesi Gemini Live siap ({} ms)", handle.setup_ms()),
                Some(format!(
                    "model: {}\nsetup: {} ms",
                    cfg.llm.live.model,
                    handle.setup_ms()
                )),
                true,
            );
        });
        self.live = Some(handle);
        Ok(())
    }

    /// Recent conversation turns for a cold Live session seed.
    fn live_history_for_seed(&self, limit: usize) -> Vec<(String, String)> {
        let limit = limit.max(2);
        crate::state::with_shared(&self.shared, |s| {
            let mut out: Vec<(String, String)> = Vec::new();
            for message in s.conversation.iter().rev() {
                let role = match message.role {
                    ChatRole::User => "user",
                    ChatRole::Assistant => "model",
                    ChatRole::System => continue,
                };
                if message.text.trim().is_empty() {
                    continue;
                }
                out.push((role.to_string(), message.text.clone()));
                if out.len() >= limit {
                    break;
                }
            }
            out.reverse();
            out
        })
    }

    /// Run one conversational turn through Live.
    ///
    /// `samples` are the 16 kHz mono microphone samples (empty for a typed
    /// turn, in which case `typed` carries the message).
    pub(crate) fn run_live_turn(
        &mut self,
        samples: &[f32],
        typed: Option<&str>,
    ) -> Result<LiveTurnResult, LiveFailure> {
        self.ensure_live_session()?;
        let handle = self
            .live
            .as_mut()
            .ok_or_else(|| LiveFailure::Unavailable("sesi Live tidak tersedia".to_string()))?;
        handle.begin_turn().map_err(|e| LiveFailure::Transport {
            message: e,
            heard_audio: false,
        })?;
        if let Some(text) = typed {
            handle.text_turn(text).map_err(|e| LiveFailure::Transport {
                message: e,
                heard_audio: false,
            })?;
        } else {
            for chunk in samples.chunks(crate::live::INPUT_CHUNK_SAMPLES) {
                handle
                    .send_audio(chunk)
                    .map_err(|e| LiveFailure::Transport {
                        message: e,
                        heard_audio: handle.heard_audio(),
                    })?;
            }
            handle.end_audio().map_err(|e| LiveFailure::Transport {
                message: e,
                heard_audio: handle.heard_audio(),
            })?;
        }
        crate::state::with_shared(&self.shared, |s| {
            s.set_state(AssistantState::Thinking, "Berpikir...");
        });
        self.drive_live_events(Instant::now())
    }

    /// Pump Live events until the turn completes, servicing tool calls and
    /// barge-in along the way.
    pub(crate) fn drive_live_events(
        &mut self,
        started: Instant,
    ) -> Result<LiveTurnResult, LiveFailure> {
        let mut text = String::new();
        let mut user_text = String::new();
        let mut tool_rounds = 0usize;
        // Human-readable summaries of successful tools. Used only when the model
        // turns out not to have sent an output transcript: the user still gets a
        // truthful chat reply instead of an empty turn.
        let mut tool_notes: Vec<String> = Vec::new();
        let mut playback = crate::live::speaker::PlaybackSummary::default();
        // Bounded so a stuck engine can never freeze the worker forever.
        let hard_limit = Duration::from_secs(300);
        loop {
            if self.shutdown {
                if let Some(handle) = self.live.as_mut() {
                    let _ = handle.interrupt();
                }
                return Err(LiveFailure::Transport {
                    message: "shutdown".into(),
                    heard_audio: playback.samples_played > 0,
                });
            }
            // Ctrl/Stop during a Live turn cancels audio immediately.
            if self.pump_control(true) {
                if let Some(handle) = self.live.as_mut() {
                    let _ = handle.interrupt();
                }
                return Err(LiveFailure::Transport {
                    message: "dibatalkan".into(),
                    heard_audio: playback.samples_played > 0,
                });
            }
            let event = self
                .live
                .as_ref()
                .and_then(|handle| handle.next_event(Duration::from_millis(40)));
            let Some(event) = event else {
                if started.elapsed() > hard_limit {
                    return Err(LiveFailure::Transport {
                        message: "Live tidak merespons (300 s)".into(),
                        heard_audio: playback.samples_played > 0,
                    });
                }
                continue;
            };
            match event {
                LiveEvent::Ready { .. } => {}
                LiveEvent::UserTranscript(chunk) => {
                    user_text.push_str(&chunk);
                    crate::state::with_shared(&self.shared, |s| {
                        s.voice_interim = user_text.clone();
                    });
                    let _ =
                        crate::overlay::orb_caption(&self.shared, "user", &user_text, Some(8000));
                }
                LiveEvent::AssistantText(chunk) => {
                    text.push_str(&chunk);
                    crate::state::with_shared(&self.shared, |s| {
                        s.assistant_interim = text.clone();
                    });
                    let _ = crate::overlay::orb_caption(&self.shared, "assistant", &text, None);
                }
                LiveEvent::ToolCalls(calls) => {
                    tool_rounds += 1;
                    let (replies, notes) = self.execute_live_tools(&calls);
                    tool_notes.extend(notes);
                    if let Some(handle) = self.live.as_mut() {
                        handle
                            .tool_response(replies)
                            .map_err(|e| LiveFailure::Transport {
                                message: e,
                                heard_audio: playback.samples_played > 0,
                            })?;
                    }
                }
                LiveEvent::ToolCancelled(ids) => {
                    self.cancel.store(true, Ordering::SeqCst);
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(
                            format!(
                                "{}: {}",
                                crate::overlay::t_global("toast_live_tool_cancelled"),
                                ids.len()
                            ),
                            false,
                        );
                    });
                }
                LiveEvent::Interrupted => {
                    playback = crate::live::speaker::PlaybackSummary {
                        samples_played: playback.samples_played,
                        first_audio_ms: playback.first_audio_ms,
                        cancelled: true,
                    };
                    crate::state::with_shared(&self.shared, |s| {
                        s.set_state(AssistantState::Listening, "Mendengarkan...");
                    });
                }
                LiveEvent::TurnDone {
                    text: final_text,
                    playback: stats,
                } => {
                    if !final_text.trim().is_empty() {
                        text = final_text;
                    }
                    playback = stats;
                    break;
                }
                LiveEvent::Reconnecting { reason } => {
                    eprintln!("xyrion live: menyambung ulang ({reason})");
                }
                LiveEvent::Failed(message) => {
                    let heard_audio = self
                        .live
                        .as_ref()
                        .map(|h| h.heard_audio())
                        .unwrap_or(playback.samples_played > 0);
                    self.live = None;
                    return Err(LiveFailure::Transport {
                        message,
                        heard_audio,
                    });
                }
            }
        }
        if text.trim().is_empty() {
            // The model produced no output transcript. If tools ran, their
            // summaries make an honest chat reply; if audio was already heard,
            // never fall back (that would speak twice).
            if !tool_notes.is_empty() {
                text = tool_notes.join("\n");
            } else if playback.samples_played > 0 || self.cancelled() {
                text = "(jawaban suara)".to_string();
            } else {
                return Err(LiveFailure::Empty("Live tidak menghasilkan jawaban".into()));
            }
        }
        crate::state::with_shared(&self.shared, |s| {
            s.assistant_interim.clear();
            s.voice_interim.clear();
        });
        let _ = crate::overlay::orb_caption_hide(&self.shared, 2000);
        Ok(LiveTurnResult {
            text,
            user_text,
            playback_ms: playback.duration_ms(),
            first_audio_ms: playback.first_audio_ms,
            tool_rounds,
        })
    }

    /// Execute the tools the model asked for and build the responses.
    ///
    /// Returns the tool responses plus a human-readable note per successful
    /// tool (the fallback chat text when the model sends no transcript).
    fn execute_live_tools(&mut self, calls: &[LiveToolCall]) -> (Vec<ToolReply>, Vec<String>) {
        let mut replies = Vec::with_capacity(calls.len());
        let mut notes: Vec<String> = Vec::new();
        for call in calls {
            crate::state::with_shared(&self.shared, |s| {
                s.set_state(
                    AssistantState::Executing,
                    format!("Menjalankan {}...", call.name),
                );
            });
            let outcome = self.execute_tool(&call.name, &call.args);
            self.log_tool_activity(
                &call.name,
                &call.args,
                &outcome.content,
                outcome.ok,
                outcome.kind,
                &outcome.summary,
            );
            if self.cancelled() {
                // Stop/barge-in: answer with a cancellation note so the model
                // does not wait forever, then let the caller abort.
                replies.push(ToolReply {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    result: json!({"error": "dibatalkan oleh user"}).to_string(),
                    images: Vec::new(),
                    scheduling: None,
                });
                continue;
            }
            // Vision tools (layar screenshot, browser see/vision) queue data URLs
            // in `pending_images`; forward at most two to the model as inlineData.
            let pending = std::mem::take(&mut self.pending_images);
            let mut images: Vec<(String, Vec<u8>)> = Vec::new();
            for attachment in pending.into_iter().take(2) {
                if let Some(bytes) = decode_data_url(&attachment.data_url) {
                    images.push((sniff_image_mime(&bytes), bytes));
                }
            }
            if outcome.ok {
                let note = outcome.summary.trim();
                if !note.is_empty() {
                    notes.push(note.to_string());
                }
            }
            let result = if outcome.ok {
                outcome.content.clone()
            } else {
                format!("GAGAL: {}", outcome.content)
            };
            replies.push(ToolReply {
                id: call.id.clone(),
                name: call.name.clone(),
                result: truncate_json_value(&result, 8_000),
                images,
                scheduling: None,
            });
        }
        (replies, notes)
    }
}

/// Decode a `data:image/...;base64,<payload>` URL into raw bytes.
impl Worker {
    /// Persist and present a successful Live turn (chat + DB + memory).
    ///
    /// The model already spoke, so no TTS runs here; `speak` is intentionally
    /// ignored for Live turns.
    pub(crate) fn finish_live_turn(&mut self, user_text: &str, detail: LiveTurnDetail) {
        let reply = detail.text.trim().to_string();
        if reply.is_empty() {
            // Nothing to show, but the turn is over: clear the interim state and
            // go back to Idle instead of leaving the UI stuck on "Thinking".
            self.reset_live_interim();
            if !self.cancelled() && !self.shutdown {
                self.set_state(AssistantState::Idle, "Siap");
            }
            return;
        }
        let mut step = format!(
            "Otak: Gemini Live (audio {:.1} dtk, suara pertama {} ms)",
            detail.playback_ms as f64 / 1000.0,
            detail.first_audio_ms.unwrap_or(0)
        );
        if detail.tool_rounds > 0 {
            step.push_str(&format!(", {} putaran tool", detail.tool_rounds));
        }
        let steps = vec![step];
        crate::state::with_shared(&self.shared, |s| {
            s.add_chat(ChatRole::Assistant, reply.clone(), steps);
        });
        if let Err(e) = self
            .db
            .insert_message(&self.session_id, "assistant", &reply)
        {
            eprintln!("xyrion: gagal menyimpan balasan Live ke DB: {e}");
        }
        // Memory extraction still runs on the HTTP profile: it needs a text
        // model and must not cost a Live turn.
        if !self.shutdown {
            self.maybe_extract_memory(user_text, &reply);
        }
        if !self.cancelled() && !self.shutdown {
            self.set_state(AssistantState::Idle, "Siap");
        }
    }

    /// Clear the live caption/interim fields at the end of a Live turn.
    fn reset_live_interim(&self) {
        crate::state::with_shared(&self.shared, |s| {
            s.assistant_interim.clear();
            s.voice_interim.clear();
        });
    }

    /// Decide what to do after a Live failure. Returns `true` when the caller
    /// should continue with the HTTP profile for the same turn.
    pub(crate) fn live_fallback(&mut self, failure: &LiveFailure, user_text: &str) -> bool {
        let cfg = self.config();
        let (reason, user_heard) = match failure {
            LiveFailure::Unavailable(reason) => (reason.clone(), false),
            LiveFailure::Transport {
                message,
                heard_audio,
            } => (message.clone(), *heard_audio),
            LiveFailure::Empty(message) => (message.clone(), false),
        };
        // A transport/protocol failure leaves the session unusable: drop it so
        // the next turn starts clean. An empty reply does not — the socket is
        // still healthy and the warm session should be reused.
        if matches!(failure, LiveFailure::Transport { .. }) {
            self.live = None;
        }
        let _ = user_text;
        eprintln!("xyrion live: gagal ({reason})");

        // `brain = live`: the user asked for Live only, so report the failure.
        if cfg.llm.live.brain.eq_ignore_ascii_case("live") {
            let text = format!("Live tidak tersedia: {reason}");
            crate::state::with_shared(&self.shared, |s| {
                s.add_chat(ChatRole::System, text.clone(), Vec::new());
                s.set_state(AssistantState::Error, "Live tidak tersedia");
            });
            let _ = self.db.insert_message(&self.session_id, "system", &text);
            return false;
        }

        // The user already heard the beginning of a Live answer: answering the
        // same turn again would repeat it, so stop here.
        if user_heard {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(crate::overlay::t_global("toast_live_fallback"), false);
                if !s.cancel.load(Ordering::SeqCst) {
                    s.set_state(AssistantState::Idle, "Siap");
                }
            });
            return false;
        }

        // A silent connection failure means the user got nothing; answer the
        // same turn with the HTTP profile unless that was explicitly disabled.
        crate::state::with_shared(&self.shared, |s| {
            s.toast(crate::overlay::t_global("toast_live_fallback"), false);
        });
        cfg.llm.live.fallback_same_turn
    }
}

/// Decode a `data:image/...;base64,<payload>` URL into raw bytes.
fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let (_, payload) = url.split_once("base64,")?;
    base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()
}

/// MIME type from the file signature (tools may hand back PNG or JPEG).
fn sniff_image_mime(bytes: &[u8]) -> String {
    if bytes.starts_with(b"\x89PNG") {
        "image/png".to_string()
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg".to_string()
    } else if bytes.starts_with(b"RIFF") && bytes.len() > 11 && &bytes[8..12] == b"WEBP" {
        "image/webp".to_string()
    } else {
        "image/png".to_string()
    }
}

fn truncate_json_value(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push_str("… (dipotong)");
    truncated
}
