//! v0.15: Gemini Live API as the primary conversational brain.
//!
//! Conversation turns (voice and typed chat) run over a `BidiGenerateContent`
//! WebSocket session: the model hears 16 kHz PCM and answers with 24 kHz PCM,
//! calling Xyrion tools through `functionDeclarations`. Text for the UI comes
//! from `inputTranscription` / `outputTranscription`, because the native audio
//! models only support the `AUDIO` response modality.
//!
//! The HTTP `LlmProfile` keeps handling background jobs, memory extraction and
//! skill maintenance (structured text output, no speech), and acts as the
//! fallback brain when Live is unavailable.
//!
//! Layering:
//! - [`tools`] converts neutral [`crate::backend::tools::ToolDef`]s into Gemini
//!   function declarations (including the mandatory JSON-Schema sanitising).
//! - [`prompt`] builds the voice-first system instruction (no JSON contract).
//! - [`session`] owns the blocking WebSocket (connect, setup, framing,
//!   keepalive, resumption, goAway).
//! - [`speaker`] streams the received PCM to the audio device.
//! - [`engine`] orchestrates a turn: audio/text in, tool calls out, transcript
//!   events to the worker.

pub mod engine;
pub mod player;
pub mod prompt;
pub mod session;
pub mod speaker;
pub mod tools;

pub use engine::{LiveCmd, LiveEvent, LiveHandle, ToolReply};
pub use session::LiveSessionConfig;

/// Gemini Live endpoint (v1beta `BidiGenerateContent`).
pub const LIVE_ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// Microphone audio sent to Live: 16 kHz mono signed 16-bit little-endian.
pub const INPUT_SAMPLE_RATE: u32 = 16_000;
/// Live audio output: 24 kHz mono signed 16-bit little-endian.
pub const OUTPUT_SAMPLE_RATE: u32 = 24_000;
/// Input chunk size (100 ms), matching `stt_live` and the docs' 20–100 ms range.
pub const INPUT_CHUNK_SAMPLES: usize = 1_600;

/// Sanitise tool declarations for Gemini, honouring `[llm.live] tools`.
pub fn tool_declarations(
    defs: &[crate::backend::tools::ToolDef],
    cfg: &crate::config::LiveConfig,
) -> Vec<serde_json::Value> {
    tools::declarations(defs, cfg)
}
