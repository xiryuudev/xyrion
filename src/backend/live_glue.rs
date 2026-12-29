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
    /// True when the automatic turn-start screenshot was sent to the model.
    pub screen_attached: bool,
}

/// Everything the worker needs to present a finished Live turn.
pub(crate) struct LiveTurnDetail {
    pub text: String,
    pub playback_ms: u64,
    pub first_audio_ms: Option<u64>,
    pub tool_rounds: usize,
    pub screen_attached: bool,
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

    /// Push the current clock + elapsed-since-last-prompt (plus memory/inbox)
    /// into the warm Live session before a turn. `contextUpdate` is
    /// best-effort: a failure must not break the turn.
    pub(crate) fn send_live_context_update(
        &mut self,
        prompt_gap: Option<&crate::backend::prompt::PromptGap>,
    ) {
        let cfg = self.config();
        let (facts, inbox) =
            crate::state::with_shared(&self.shared, |s| (s.facts.clone(), s.inbox.clone()));
        let update = live_prompt::build_context_update(&cfg, &facts, &inbox, prompt_gap);
        if let Some(handle) = self.live.as_mut() {
            if let Err(e) = handle.context_update(&update) {
                eprintln!("xyrion live: context update gagal: {e}");
            }
        }
    }

    /// Run one conversational turn through Live.
    ///
    /// `samples` are the 16 kHz mono microphone samples (empty for a typed
    /// turn, in which case `typed` carries the message).
    pub(crate) fn run_live_turn(
        &mut self,
        samples: &[f32],
        typed: Option<&str>,
        prompt_gap: Option<&crate::backend::prompt::PromptGap>,
    ) -> Result<LiveTurnResult, LiveFailure> {
        self.ensure_live_session()?;
        self.send_live_context_update(prompt_gap);
        self.live_turn_tools.clear();
        self.live_verify_left = 2;
        self.live_shot_sent.store(false, Ordering::SeqCst);
        // Automatic turn-start screenshot for typed turns (synchronous: the
        // microphone is not involved, so capture latency cannot clip speech).
        // Gemini Live is multimodal regardless of the HTTP profile's vision
        // flag, hence capture_for_live_turn; capture failure degrades to a
        // plain text turn, never a failed turn.
        let typed_image: Option<(String, Vec<u8>, String)> = match typed {
            Some(_) if self.config().screen.auto_context => {
                let cfg = self.config();
                let ctx = self.take_wake_screenshot().unwrap_or_else(|| {
                    crate::backend::screen_context::capture_for_live_turn(&self.shared, &cfg)
                });
                match ctx.image_bytes() {
                    Some((mime, bytes)) => {
                        self.live_shot_sent.store(true, Ordering::SeqCst);
                        Some((ctx.prompt_prefix(), bytes, mime))
                    }
                    None => None,
                }
            }
            _ => None,
        };
        let handle = self
            .live
            .as_mut()
            .ok_or_else(|| LiveFailure::Unavailable("sesi Live tidak tersedia".to_string()))?;
        handle.begin_turn().map_err(|e| LiveFailure::Transport {
            message: e,
            heard_audio: false,
        })?;
        if let Some(text) = typed {
            let send = match &typed_image {
                Some((prefix, bytes, mime)) => {
                    handle.text_turn_with_image(&format!("{text}\n\n{prefix}"), mime, bytes)
                }
                None => handle.text_turn(text),
            };
            send.map_err(|e| LiveFailure::Transport {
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
        // Orb-caption text for the CURRENT phase only (reset on each tool
        // call): the bubble mirrors the final-phase chat text instead of
        // concatenating every round's narration (the duplicated-bubble bug).
        let mut caption_text = String::new();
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
                    if !text.is_empty()
                        && !text.ends_with(|c: char| c.is_whitespace())
                        && !chunk.starts_with(|c: char| c.is_whitespace())
                    {
                        text.push(' ');
                    }
                    text.push_str(&chunk);
                    if !caption_text.is_empty()
                        && !caption_text.ends_with(|c: char| c.is_whitespace())
                        && !chunk.starts_with(|c: char| c.is_whitespace())
                    {
                        caption_text.push(' ');
                    }
                    caption_text.push_str(&chunk);
                    crate::state::with_shared(&self.shared, |s| {
                        s.assistant_interim = text.clone();
                    });
                    let shown = crate::live::engine::dedupe_sentences(&caption_text);
                    let _ = crate::overlay::orb_caption(&self.shared, "assistant", &shown, None);
                }
                LiveEvent::ToolCalls(calls) => {
                    caption_text.clear();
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
                    // The server cancelled a tool call (e.g. the model withdrew
                    // it or the user interrupted). Do NOT set the turn cancel
                    // flag: that aborted the whole Live turn, dropped into the
                    // HTTP fallback, and left the UI stuck on "Thinking" after
                    // the tool had already run. Let the Live turn continue.
                    // Hoisted out of the closure: never translate while holding
                    // the shared-state lock (see overlay::t_global).
                    let label = crate::overlay::t_global("toast_live_tool_cancelled");
                    crate::state::with_shared(&self.shared, |s| {
                        s.toast(format!("{label}: {}", ids.len()), false);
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
            screen_attached: self.live_shot_sent.load(Ordering::SeqCst),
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
            if self.live_turn_tools.len() < 24 {
                let args = crate::redaction::redact_secrets(
                    &serde_json::to_string(&call.args).unwrap_or_default(),
                );
                self.live_turn_tools.push(format!(
                    "{}:{}",
                    call.name,
                    crate::backend::truncate_chars(&args, 160)
                ));
            }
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
            // Verification loop for ESTIMATED-coordinate overlay draws
            // (pointer/highlight without anchor): attach a screenshot that
            // shows the marker itself, so the model can spot and correct a
            // miss with relative offsets. Anchor/find draws are server-exact
            // and skip this. Budget: 2 per turn.
            let mut verify_note = "";
            let overlay_action = call
                .args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if outcome.ok
                && call.name == "overlay"
                && matches!(overlay_action, "pointer" | "highlight")
                && call.args.get("anchor").is_none()
                && self.live_verify_left > 0
            {
                self.live_verify_left -= 1;
                let shot_path = crate::backend::tools::layar::screenshot_dir().join(format!(
                    "verify-{}-{}.png",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                ));
                // No overlay hide: the marker must be visible in the shot.
                if crate::backend::tools::layar::capture_with(&shot_path, false, None, false)
                    .is_ok()
                {
                    if let Ok(bytes) = std::fs::read(&shot_path) {
                        let mime = sniff_image_mime(&bytes);
                        images.insert(0, (mime, bytes));
                        images.truncate(2);
                        verify_note = " Screenshot verifikasi dilampirkan (marker overlay terlihat). Bila marker belum tepat pada target, panggil overlay lagi dengan koordinat terkoreksi relatif terhadap posisi marker sekarang. Bila sudah tepat, jawab selesai tanpa tool lain.";
                    }
                    let _ = std::fs::remove_file(&shot_path);
                }
            }
            if outcome.ok {
                let note = outcome.summary.trim();
                if !note.is_empty() {
                    notes.push(note.to_string());
                }
            }
            let mut result = if outcome.ok {
                outcome.content.clone()
            } else {
                format!("GAGAL: {}", outcome.content)
            };
            if !verify_note.is_empty() {
                result.push_str(verify_note);
            }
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
    /// Append one `live_turn` record to `<data_dir>/logs/turn.jsonl`, mirroring
    /// the `run_turn` diagnostics in `worker.rs`.
    ///
    /// Delegates to [`crate::turn_log::append`], which is the single writer for
    /// that file: it creates the logs dir, rotates at ~5 MB, and appends with
    /// `OpenOptions::create+append` swallowing errors (`let _ =`), so logging
    /// can never fail or break a turn. Records carry counts/timings only —
    /// never user or reply content.
    fn log_live_turn(&self, record: serde_json::Value) {
        crate::turn_log::append(&self.paths, &record);
    }

    /// Persist and present a successful Live turn (chat + DB + memory).
    ///
    /// The model already spoke, so no TTS runs here; `speak` is intentionally
    /// ignored for Live turns.
    pub(crate) fn finish_live_turn(&mut self, user_text: &str, detail: LiveTurnDetail) {
        let reply = detail.text.trim().to_string();
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.log_live_turn(json!({
            "event": "live_turn",
            "turn_id": crate::turn_log::next_turn_id(),
            "at": at.clone(),
            "timestamp": at,
            "kind": self.turn_kind,
            "ok": !reply.is_empty(),
            "error": if reply.is_empty() { "empty_reply" } else { "" },
            "user_chars": user_text.chars().count(),
            "reply_chars": reply.chars().count(),
            "playback_ms": detail.playback_ms,
            "first_audio_ms": detail.first_audio_ms,
            "tool_rounds": detail.tool_rounds,
            "screen_attached": detail.screen_attached,
            "tools": self.live_turn_tools,
        }));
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
        if detail.screen_attached {
            step.push_str(", +screenshot layar");
        }
        let steps = vec![step];
        crate::state::with_shared(&self.shared, |s| {
            s.add_chat(ChatRole::Assistant, reply.clone(), steps);
        });
        match self
            .db
            .insert_message(&self.session_id, "assistant", &reply)
        {
            Ok(db_id) => {
                self.stamp_last_chat_db_id(ChatRole::Assistant, db_id);
                self.refresh_sessions();
            }
            Err(e) => eprintln!("xyrion: gagal menyimpan balasan Live ke DB: {e}"),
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
        let (reason, user_heard, failure_kind) = match failure {
            LiveFailure::Unavailable(reason) => (reason.clone(), false, "unavailable"),
            LiveFailure::Transport {
                message,
                heard_audio,
            } => (message.clone(), *heard_audio, "transport"),
            LiveFailure::Empty(message) => (message.clone(), false, "empty"),
        };
        // A transport/protocol failure leaves the session unusable: drop it so
        // the next turn starts clean. An empty reply does not — the socket is
        // still healthy and the warm session should be reused.
        if matches!(failure, LiveFailure::Transport { .. }) {
            self.live = None;
        }
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.log_live_turn(json!({
            "event": "live_turn",
            "turn_id": crate::turn_log::next_turn_id(),
            "at": at.clone(),
            "timestamp": at,
            "kind": self.turn_kind,
            "ok": false,
            "error": crate::backend::truncate_chars(
                &crate::redaction::redact_secrets(&reason),
                240,
            ),
            "failure_kind": failure_kind,
            "heard_audio": user_heard,
            "user_chars": user_text.chars().count(),
            "reply_chars": 0,
            "playback_ms": 0,
            "first_audio_ms": None::<u64>,
            "tool_rounds": 0,
            "screen_attached": self.live_shot_sent.load(Ordering::SeqCst),
            "tools": self.live_turn_tools,
        }));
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
            // Hoisted: t_global must never run inside a with_shared closure
            // (it needs the same lock; that self-deadlocked the app once).
            let fallback_note = crate::overlay::t_global("toast_live_fallback");
            crate::state::with_shared(&self.shared, |s| {
                s.toast(fallback_note, false);
                if !s.cancel.load(Ordering::SeqCst) {
                    s.set_state(AssistantState::Idle, "Siap");
                }
            });
            return false;
        }

        // A silent connection failure means the user got nothing; answer the
        // same turn with the HTTP profile unless that was explicitly disabled.
        let fallback_note = crate::overlay::t_global("toast_live_fallback");
        crate::state::with_shared(&self.shared, |s| {
            s.toast(fallback_note, false);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppPaths, Config};
    use crate::state::{new_shared, BackendMsg};
    use std::fs;

    /// Success (`finish_live_turn`) and failure (`live_fallback`) both append
    /// one `live_turn` line to `logs/turn.jsonl` with the expected fields, and
    /// the failure reason never carries key material (`api_key=...` redacted).
    #[test]
    fn live_turns_are_logged_to_turn_jsonl() {
        let root = std::env::temp_dir().join(format!(
            "xyrion-liveglue-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&root).expect("buat temp root");
        let paths = AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("xyrion.sock"),
        };
        let mut cfg = Config::default();
        // No background memory-extraction thread / network in the test.
        cfg.memory.auto_extract = false;
        cfg.llm.live.brain = "auto".into();
        cfg.llm.live.fallback_same_turn = true;
        let shared = new_shared(cfg);
        let (_tx, rx) = std::sync::mpsc::channel::<BackendMsg>();
        let mut worker =
            Worker::new(shared, paths.clone(), rx).expect("Worker::new harus berhasil");

        worker.finish_live_turn(
            "halo xyrion",
            LiveTurnDetail {
                text: "Siap, bos.".into(),
                playback_ms: 1234,
                first_audio_ms: Some(321),
                tool_rounds: 2,
                screen_attached: true,
            },
        );
        assert!(
            worker.live_fallback(
                &LiveFailure::Transport {
                    message: "close 1011 api_key=rahasia123".into(),
                    heard_audio: false,
                },
                "halo"
            ),
            "brain=auto + fallback_same_turn: kegagalan senyap dialihkan ke HTTP"
        );
        drop(worker);

        let text = fs::read_to_string(paths.data_dir.join("logs/turn.jsonl"))
            .expect("turn.jsonl harus tertulis");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "satu baris per turn Live: {text:?}");

        let ok_line: serde_json::Value =
            serde_json::from_str(lines[0]).expect("baris sukses valid JSON");
        assert_eq!(ok_line["event"], "live_turn");
        assert_eq!(ok_line["ok"], true);
        assert!(ok_line["turn_id"].as_u64().is_some());
        assert!(ok_line["at"].as_str().is_some());
        assert_eq!(ok_line["timestamp"], ok_line["at"]);
        assert_eq!(ok_line["user_chars"], 11);
        assert_eq!(ok_line["reply_chars"], 10);
        assert_eq!(ok_line["playback_ms"], 1234);
        assert_eq!(ok_line["first_audio_ms"], 321);
        assert_eq!(ok_line["tool_rounds"], 2);
        assert_eq!(ok_line["screen_attached"], true);

        let fail_line: serde_json::Value =
            serde_json::from_str(lines[1]).expect("baris gagal valid JSON");
        assert_eq!(fail_line["event"], "live_turn");
        assert_eq!(fail_line["ok"], false);
        assert_eq!(fail_line["failure_kind"], "transport");
        assert_eq!(fail_line["heard_audio"], false);
        assert_eq!(fail_line["user_chars"], 4);
        assert_eq!(fail_line["reply_chars"], 0);
        assert!(fail_line["first_audio_ms"].is_null());
        let error = fail_line["error"].as_str().expect("error harus string");
        assert!(error.contains("close 1011"), "error: {error}");
        assert!(!error.contains("rahasia123"), "kunci bocor ke log: {error}");

        let _ = fs::remove_dir_all(&root);
    }
}
