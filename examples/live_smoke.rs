//! v0.15 manual smoke test for the Gemini Live brain (needs a real API key).
//!
//! ```text
//! GEMINI_API_KEY=... cargo run --example live_smoke
//! ```
//!
//! Verifies against the real endpoint what the unit tests can only mock: setup
//! acceptance, first audio latency, transcript, and a tool round-trip.

use std::time::{Duration, Instant};
use xyrion::live::session::{LiveMessage, LiveSession, LiveSessionConfig};
use xyrion::live::tools;

fn main() {
    let key = std::env::var("GEMINI_API_KEY")
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
        .expect("set GEMINI_API_KEY");
    let defs = xyrion::backend::tools::builtin_tool_defs();
    let cfg = xyrion::config::LiveConfig::default();
    let decls = tools::declarations(&defs, &cfg);
    println!(
        "tools: {} declarations, {} bytes, fingerprint {:016x}",
        decls.len(),
        serde_json::to_string(&decls).unwrap().len(),
        tools::fingerprint(&decls)
    );

    let session_cfg = LiveSessionConfig {
        api_key: key,
        model: cfg.model.clone(),
        voice: cfg.voice.clone(),
        language_code: cfg.language_code.clone(),
        thinking_level: cfg.thinking_level.clone(),
        system_instruction: "Kamu Xyrion, asisten suara Indonesia. Jawab 1 kalimat pendek."
            .to_string(),
        tools: decls,
        context_tokens: cfg.context_tokens,
        history_turns: cfg.history_turns,
        ws_url: None,
        setup_timeout: Duration::from_secs(15),
    };

    let started = Instant::now();
    let mut session = LiveSession::connect(session_cfg).expect("connect");
    println!("setup ok in {} ms", started.elapsed().as_millis());

    session
        .send_text("Tampilkan tulisan halo di layar.")
        .expect("send text");
    let turn_started = Instant::now();
    let mut first_audio = None;
    let mut audio_samples = 0usize;
    let mut transcript = String::new();
    let mut tool_calls = 0usize;
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        match session.poll() {
            Ok(Some(message)) => match message {
                LiveMessage::AssistantText(text) => {
                    print!("{text}");
                    transcript.push_str(&text);
                }
                LiveMessage::Audio(samples) => {
                    if first_audio.is_none() {
                        first_audio = Some(turn_started.elapsed().as_millis());
                    }
                    audio_samples += samples.len();
                }
                LiveMessage::ToolCalls(calls) => {
                    tool_calls += calls.len();
                    let responses: Vec<_> = calls
                        .iter()
                        .map(|call| xyrion::live::session::LiveToolResponse {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            result: "Sukses: overlay teks ditampilkan di layar.".into(),
                            images: Vec::new(),
                            scheduling: None,
                        })
                        .collect();
                    session
                        .send_tool_response(&responses)
                        .expect("tool response");
                }
                LiveMessage::TurnComplete => {
                    if audio_samples > 0 {
                        break;
                    }
                }
                LiveMessage::Interrupted => println!("\n[interrupted]"),
                LiveMessage::GoAway { time_left_ms } => {
                    println!("\n[goAway {} ms]", time_left_ms)
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                eprintln!("session error: {e}");
                break;
            }
        }
    }
    println!(
        "\nfirst audio: {:?} ms | audio: {:.2} s | tools: {} | transcript: {}",
        first_audio,
        audio_samples as f64 / 24_000.0,
        tool_calls,
        transcript.chars().count()
    );
    session.close();
}
