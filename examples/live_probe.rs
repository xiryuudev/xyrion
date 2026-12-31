//! Temporary v0.13 live probe: run `cargo run --example live_probe` with
//! GEMINI_API_KEY set (or the config key) and a 16 kHz WAV path; prints the
//! interim + final transcript and the time from last audio chunk to final.
use hound::WavReader;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let wav_path = args
        .get(1)
        .map(|s| s.clone())
        .unwrap_or_else(|| "/tmp/xyrion-cmd16.wav".into());
    let api_key = std::env::var("GEMINI_API_KEY")
        .or_else(|_| std::env::var("XYRION_LIVE_API_KEY"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if api_key.is_empty() {
        return Err("GEMINI_API_KEY kosong".into());
    }
    let mut reader =
        WavReader::open(&wav_path).map_err(|e| format!("buka {wav_path} gagal: {e}"))?;
    let mut samples: Vec<f32> = Vec::new();
    for s in reader.samples::<i16>() {
        let v = s.map_err(|e| e.to_string())?;
        samples.push(v as f32 / 32768.0);
    }
    if reader.spec().sample_rate != 16_000 || reader.spec().channels != 1 {
        return Err(format!(
            "expect 16k mono; got {} Hz, {} ch",
            reader.spec().sample_rate,
            reader.spec().channels
        ));
    }
    let cfg = xyrion::stt_live::LiveConfig {
        api_key,
        language_codes: vec!["id-ID".into()],
        vocabulary: Vec::new(),
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel::<Vec<f32>>();
    let (res_tx, res_rx) = mpsc::channel::<Result<String, String>>();
    std::thread::spawn(move || {
        let mut last = String::new();
        let mut cb = |t: &str| {
            if t != last {
                last = t.to_string();
                eprintln!("interim: {t}");
            }
        };
        let r = xyrion::stt_live::transcribe_live(&cfg, &[], rx, &mut cb, &AtomicBool::new(false));
        let _ = res_tx.send(r);
    });
    let chunk = 1600;
    for group in samples.chunks(chunk) {
        tx.send(group.to_vec()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(tx);
    let t_end = Instant::now();
    let (text, ms) = match res_rx.recv() {
        Ok(Ok(text)) => (text, t_end.elapsed().as_millis() as u64),
        Ok(Err(e)) => return Err(e),
        Err(e) => return Err(e.to_string()),
    };
    println!("final: {text}");
    println!("final_after_stream_end_ms: {ms}");
    Ok(())
}
