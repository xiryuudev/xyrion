//! Real Piper → Whisper round-trip test. Ignored by default because it needs
//! the Piper binary, the Indonesian voice and the Whisper model installed.
//!
//! Run with: cargo test --test voice_e2e -- --ignored --nocapture

use std::process::Command;
use xyrion::config::{AppPaths, Config, VoiceConfig};
use xyrion::state::new_shared;

#[test]
#[ignore]
fn piper_to_whisper_roundtrip() {
    let paths = AppPaths::discover();
    let voice_model = paths.default_tts_model();
    assert!(
        voice_model.exists(),
        "missing Piper voice at {} (run ./install.sh)",
        voice_model.display()
    );
    let stt_model = paths.default_stt_model();
    assert!(
        stt_model.exists(),
        "missing Whisper model at {} (run ./install.sh)",
        stt_model.display()
    );
    let piper = xyrion::voice::find_piper("piper").expect("piper binary not found");
    let wav_path = std::env::temp_dir().join(format!(
        "xyrion-voice-e2e-{}-{}.wav",
        std::process::id(),
        chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let text = "Halo, ini tes suara Xyrion. Jam berapa sekarang?";
    let status = Command::new(&piper)
        .args([
            "-m",
            voice_model.to_str().unwrap(),
            "-f",
            wav_path.to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(stdin) = child.stdin.as_mut() {
                writeln!(stdin, "{text}")?;
            }
            child.wait()
        })
        .expect("spawn piper");
    assert!(status.success(), "piper failed: {status}");

    // Decode the WAV (22.05 kHz mono 16-bit from Piper) and resample to 16 kHz.
    let mut reader = hound::WavReader::open(&wav_path).expect("open wav");
    let spec = reader.spec();
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / 32768.0)
        .collect();
    let target_rate = 16_000u32;
    let resampled: Vec<f32> = if spec.sample_rate == target_rate {
        samples
    } else {
        let ratio = spec.sample_rate as f64 / target_rate as f64;
        let out_len = (samples.len() as f64 / ratio).floor() as usize;
        (0..out_len)
            .map(|i| {
                let pos = i as f64 * ratio;
                let idx = pos.floor() as usize;
                let frac = (pos - idx as f64) as f32;
                let a = *samples.get(idx).unwrap_or(&0.0);
                let b = *samples.get(idx + 1).unwrap_or(&a);
                a + (b - a) * frac
            })
            .collect()
    };

    let mut config = Config::default();
    config.voice = VoiceConfig::default();
    let voice_cfg = config.voice.clone();
    let shared = new_shared(config);
    let result = xyrion::voice::transcribe(&shared, &paths, &voice_cfg, &resampled)
        .expect("transcribe failed");
    println!("piper -> whisper transcript: {result}");
    let _ = std::fs::remove_file(&wav_path);

    let lowered = result.to_lowercase();
    assert!(
        lowered.contains("jam") && lowered.contains("sekarang"),
        "unexpected transcript: {result}"
    );
}
