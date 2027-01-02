//! v0.25 Mode Dikte: global hotkey -> Gemini Live streaming transcription ->
//! live typing into the focused app (ydotool).
//!
//! Architecture: one controller thread owns a dictation session. A read-only
//! evdev listener (see [`hotkey`]) sends Start/Stop commands; the controller
//! records the microphone continuously (`voice::record_dictation_until`),
//! streams 16 kHz PCM to `stt_live::stream_events`, feeds every interim/final
//! update into the pure [`engine::Engine`] (voice edit commands, custom
//! commands, holdback, minimal-diff + anti-jump guard) and applies each diff
//! with [`typing::TypingWriter`]. If the Live stream fails (or Gemini Live is
//! unavailable), the recorded audio is transcribed with the existing batch STT
//! engine when the session ends. No LLM/TTS/chat history is involved.

pub mod engine;
pub mod hotkey;
pub mod typing;

use crate::backend::truncate_exact;
use crate::config::{AppPaths, DictationConfig};
use crate::dictation::typing::TypingWriter;
use crate::state::{BackendTx, Shared};
use crate::stt_live::LiveSttEvent;
use engine::{Engine, TypeStep};
use hotkey::Cmd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Spawn the global dictation subsystem. Does nothing when `[dictation]
/// enabled=false` or the keybind is empty/invalid.
pub fn spawn(shared: Shared, paths: AppPaths, _tx: BackendTx) {
    let cfg = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.dictation.clone()
    };
    if !cfg.enabled {
        return;
    }
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
    let active = Arc::new(AtomicBool::new(false));
    let baseline = Arc::new(Mutex::new(None::<u64>));
    let ok = hotkey::spawn_listener(shared.clone(), active.clone(), cmd_tx.clone());
    if !ok {
        return;
    }
    hotkey::spawn_focus_watcher(active.clone(), baseline.clone(), cmd_tx);
    let spawned = std::thread::Builder::new()
        .name("xyrion-dictation".into())
        .spawn(move || controller_loop(shared, paths, cmd_rx, active, baseline));
    if let Err(e) = spawned {
        eprintln!("xyrion dictation: gagal membuat thread controller: {e}");
    }
}

fn controller_loop(
    shared: Shared,
    paths: AppPaths,
    cmd_rx: Receiver<Cmd>,
    active: Arc<AtomicBool>,
    baseline: Arc<Mutex<Option<u64>>>,
) {
    loop {
        match cmd_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Cmd::Start) => {
                run_session(&shared, &paths, &cmd_rx, &active, &baseline);
            }
            Ok(Cmd::Stop) | Ok(Cmd::Cancel) => {
                // Stray stop (e.g. a click before starting): ignore.
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Stop reason for a dictation session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    /// Combo pressed again / max duration: finish and flush held text/commands.
    Finish,
    /// Esc, other key, mouse click or focus change: stop, discard holdback.
    Cancel,
}

fn run_session(
    shared: &Shared,
    paths: &AppPaths,
    cmd_rx: &Receiver<Cmd>,
    active: &Arc<AtomicBool>,
    baseline: &Arc<Mutex<Option<u64>>>,
) {
    let cfg = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config.clone()
    };
    if !cfg.dictation.enabled {
        return;
    }
    let dict_cfg = cfg.dictation.clone();

    // 1) Typing writer must be available before starting (user choice: stop
    // with an orb error instead of silently touching the clipboard).
    let mut writer = match TypingWriter::detect() {
        Ok(w) => w,
        Err(e) => {
            crate::overlay::dictation_notice(
                shared,
                &format!("Dikte tidak bisa mulai: {}", truncate_exact(&e, 120)),
                true,
            );
            return;
        }
    };

    // 2) Session state.
    if active.swap(true, Ordering::SeqCst) {
        return; // already running
    }
    *baseline.lock().unwrap_or_else(|p| p.into_inner()) = hotkey::focused_window_id();
    let mut engine = Engine::new(&dict_cfg);
    crate::overlay::dictation_indicator(shared, true, "");

    let finish = Arc::new(AtomicBool::new(false));
    let cancel_live = Arc::new(AtomicBool::new(false));
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<f32>>();
    let (samples_tx, samples_rx) = mpsc::channel::<Result<Vec<f32>, String>>();
    let max_ms = dict_cfg.max_seconds.saturating_mul(1000);

    // 3) Recorder thread.
    {
        let shared_owned: Shared = (*shared).clone();
        let audio = cfg.audio.clone();
        let finish = finish.clone();
        let spawned = std::thread::Builder::new()
            .name("xyrion-dict-record".into())
            .spawn(move || {
                let r = crate::voice::record_dictation_until(
                    &shared_owned,
                    &audio,
                    finish,
                    pcm_tx,
                    max_ms,
                );
                let _ = samples_tx.send(r);
            });
        if let Err(e) = spawned {
            active.store(false, Ordering::SeqCst);
            crate::overlay::dictation_indicator(shared, false, "");
            crate::overlay::dictation_notice(
                shared,
                &format!("Dikte gagal: thread perekaman: {e}"),
                true,
            );
            return;
        }
    }

    // 4) Live STT thread (best-effort; batch STT is the fallback).
    let live_cfg = live_stream_config(&cfg);
    let (live_ev_tx, live_ev_rx) = mpsc::channel::<LiveSttEvent>();
    let (live_res_tx, live_res_rx) = mpsc::channel::<Result<(), String>>();
    let mut live_spawned = false;
    if let Some(live_cfg) = live_cfg {
        let cancel_live = cancel_live.clone();
        let spawned = std::thread::Builder::new()
            .name("xyrion-dict-live".into())
            .spawn(move || {
                let mut on_event = |ev: LiveSttEvent| {
                    let _ = live_ev_tx.send(ev);
                };
                let r =
                    crate::stt_live::stream_events(&live_cfg, pcm_rx, &cancel_live, &mut on_event);
                let _ = live_res_tx.send(r);
            });
        live_spawned = spawned.is_ok();
        if !live_spawned {
            // The closure (and pcm_rx/live_res_tx) was dropped by the failed
            // spawn; the receive side sees a disconnected channel as a failure.
        }
    }

    // 5) Event loop: process typing updates + stop commands.
    let mut live_error: Option<String> = None;
    let mut live_text_seen = false;
    let mut typed_any = false;
    let mut writer_failed = false;
    let mut stop_reason: Option<StopReason> = None;
    let mut last_preview_sent = Instant::now() - Duration::from_secs(1);
    let mut last_preview_text = String::new();

    let started = Instant::now();
    let now_ms = || started.elapsed().as_millis() as u64;
    let max_dur = Duration::from_millis(max_ms.saturating_add(1500));
    loop {
        // Stop requests (combo again / Esc / other key / click / focus change).
        loop {
            match cmd_rx.try_recv() {
                Ok(Cmd::Stop) => {
                    stop_reason = Some(StopReason::Finish);
                    break;
                }
                Ok(Cmd::Cancel) => {
                    stop_reason = Some(StopReason::Cancel);
                    break;
                }
                Ok(Cmd::Start) => {}
                Err(_) => break,
            }
        }
        // Live events.
        while let Ok(ev) = live_ev_rx.try_recv() {
            let step = match ev {
                LiveSttEvent::Interim(t) => {
                    if !t.trim().is_empty() {
                        live_text_seen = true;
                    }
                    engine.on_interim_at(&t, now_ms())
                }
                LiveSttEvent::Final(t) => {
                    live_text_seen = true;
                    engine.on_final(&t)
                }
            };
            if let Some(reason) = apply_step(shared, &mut writer, &step, &mut typed_any) {
                writer_failed = true;
                stop_reason = Some(reason);
                break;
            }
            send_preview(
                shared,
                engine.preview(),
                &mut last_preview_text,
                &mut last_preview_sent,
            );
        }
        if stop_reason.is_some() {
            break;
        }
        // v0.25.1: execute a pending voice command (or guarded literal
        // revision) once the interim has been unchanged for STABLE_MS, without
        // waiting for the next word or the final segment.
        let tick_step = engine.tick(now_ms());
        if let Some(reason) = apply_step(shared, &mut writer, &tick_step, &mut typed_any) {
            writer_failed = true;
            stop_reason = Some(reason);
            break;
        }
        if !tick_step.is_empty() {
            send_preview(
                shared,
                engine.preview(),
                &mut last_preview_text,
                &mut last_preview_sent,
            );
        }
        if let Ok(Err(e)) = live_res_rx.try_recv() {
            live_error = Some(e);
        }
        if started.elapsed() >= max_dur {
            stop_reason = Some(StopReason::Finish);
            break;
        }
        if let Ok(Err(e)) = samples_rx.try_recv() {
            // Recorder failed outright.
            live_error = Some(format!("rekam gagal: {e}"));
            stop_reason = Some(StopReason::Finish);
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    let reason = stop_reason.unwrap_or(StopReason::Finish);
    let cancelled = reason == StopReason::Cancel;

    // 6) Stop recording and the Live stream.
    finish.store(true, Ordering::SeqCst);
    let recorded = samples_rx.recv_timeout(Duration::from_millis(2500));
    cancel_live.store(true, Ordering::SeqCst);
    if live_spawned {
        let _ = live_res_rx.recv_timeout(Duration::from_millis(1500));
    }
    // Drain remaining Live events (finals before close).
    while let Ok(ev) = live_ev_rx.try_recv() {
        let step = match ev {
            LiveSttEvent::Interim(t) => engine.on_interim(&t),
            LiveSttEvent::Final(t) => {
                live_text_seen = true;
                engine.on_final(&t)
            }
        };
        if let Some(r) = apply_step(shared, &mut writer, &step, &mut typed_any) {
            if r == StopReason::Cancel {
                break;
            }
        }
    }
    if let Ok(Err(e)) = live_res_rx.try_recv() {
        live_error = Some(e);
    }

    // 7) Decide fallback: Live unavailable/failed without producing text, or
    // batch transcription when nothing was received.
    let samples: Vec<f32> = match recorded {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            live_error = Some(format!("rekam gagal: {e}"));
            Vec::new()
        }
        Err(_) => Vec::new(),
    };
    // Fall back to batch STT whenever the Live stream produced no text at
    // all (unavailable, failed, disconnected early, or only silence). Never
    // re-type the transcript after text was already streamed.
    if !cancelled && !live_text_seen && !samples.is_empty() {
        {
            match crate::voice::transcribe_detailed(shared, paths, &cfg.voice, &samples) {
                Ok(t) => {
                    let text = t.text.trim().to_string();
                    if !text.is_empty() {
                        let step = engine.on_final(&text);
                        let _ = apply_step(shared, &mut writer, &step, &mut typed_any);
                        send_preview(
                            shared,
                            engine.preview(),
                            &mut last_preview_text,
                            &mut last_preview_sent,
                        );
                    }
                }
                Err(e) => {
                    live_error.get_or_insert(format!("STT cadangan gagal: {e}"));
                }
            }
        }
    }

    // 8) Finish: apply held text / exact trailing command unless cancelled.
    if !cancelled && !writer_failed {
        let step = engine.flush();
        if let Some(reason) = apply_step(shared, &mut writer, &step, &mut typed_any) {
            if reason == StopReason::Cancel {
                writer_failed = true;
            }
        }
        send_preview(
            shared,
            engine.preview(),
            &mut last_preview_text,
            &mut last_preview_sent,
        );
    }

    // 9) Cleanup + user feedback.
    if writer_failed {
        // apply_step already showed the ydotool error on the orb/toast; just
        // clear the active flag without hiding that message.
        active.store(false, Ordering::SeqCst);
        *baseline.lock().unwrap_or_else(|p| p.into_inner()) = None;
        crate::state::with_shared(shared, |s| {
            s.dictating = false;
            s.dictation_preview.clear();
            if s.status == "Mendikte..." {
                s.status = "Siap".into();
            }
        });
        return;
    }
    let had_error = live_error.is_some() && !typed_any;
    let text_empty = engine.preview().trim().is_empty() && !typed_any;
    active.store(false, Ordering::SeqCst);
    *baseline.lock().unwrap_or_else(|p| p.into_inner()) = None;
    if let Some(e) = live_error {
        if !cancelled && !typed_any {
            let msg = format!("Dikte gagal: {}", truncate_exact(&e, 140));
            crate::overlay::dictation_notice(shared, &msg, true);
        } else {
            eprintln!("xyrion dictation: {e}");
            crate::overlay::dictation_notice(shared, "Dikte selesai (sebagian)", false);
        }
    } else if !cancelled && text_empty {
        crate::overlay::dictation_notice(shared, "Tidak ada suara terdeteksi", false);
    } else {
        crate::overlay::dictation_indicator(shared, false, "");
        if had_error {
            crate::overlay::dictation_notice(shared, "Dikte gagal", true);
        }
    }
}

/// Apply one engine diff; returns `Some(Cancel)` when ydotool failed (dictation
/// must stop without touching the clipboard).
fn apply_step(
    shared: &Shared,
    writer: &mut TypingWriter,
    step: &TypeStep,
    typed_any: &mut bool,
) -> Option<StopReason> {
    if step.is_empty() {
        return None;
    }
    match writer.apply(step.backspaces, &step.insert) {
        Ok(()) => {
            if !step.insert.is_empty() {
                *typed_any = true;
            }
            let _ = shared;
            None
        }
        Err(e) => {
            crate::overlay::dictation_notice(
                shared,
                &format!("Dikte berhenti: {}", truncate_exact(&e, 140)),
                true,
            );
            Some(StopReason::Cancel)
        }
    }
}

fn send_preview(shared: &Shared, preview: &str, last_text: &mut String, last_at: &mut Instant) {
    if preview == last_text && last_at.elapsed() < Duration::from_millis(250) {
        return;
    }
    if preview == last_text {
        return;
    }
    *last_text = preview.to_string();
    *last_at = Instant::now();
    crate::overlay::dictation_indicator(shared, true, preview);
}

/// Build the Live STT config for dictation: active voice config + dictation
/// custom trigger/command names appended to Gemini custom vocabulary.
fn live_stream_config(cfg: &crate::config::Config) -> Option<crate::stt_live::LiveConfig> {
    let mut live = crate::voice::live_stt_config_for(&cfg.voice)?;
    let mut vocab = live.vocabulary.clone();
    for term in cfg.dictation.vocabulary_additions() {
        let t = term.trim();
        if !t.is_empty() && !vocab.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            vocab.push(t.to_string());
        }
    }
    vocab.truncate(1000);
    live.vocabulary = vocab;
    live.final_timeout = Duration::from_millis(800);
    Some(live)
}

/// Resolve the dictation config helpers for tests/UI.
pub fn effective_enabled(cfg: &DictationConfig) -> bool {
    cfg.enabled && !cfg.keys.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DictationCommand;

    #[test]
    fn live_stream_config_appends_custom_vocabulary() {
        let mut cfg = crate::config::Config::default();
        cfg.voice.stt_gemini_api_key = "test-key".into();
        cfg.voice.stt_live = "on".into();
        cfg.voice.stt_vocabulary = vec!["Xyrion".into()];
        cfg.dictation.trigger = "ketik".into();
        cfg.dictation.commands = vec![DictationCommand {
            name: "email kantor".into(),
            text: "a@b.id".into(),
        }];
        let live = live_stream_config(&cfg).expect("live config");
        assert!(live.vocabulary.contains(&"Xyrion".to_string()));
        assert!(live.vocabulary.contains(&"ketik".to_string()));
        assert!(live.vocabulary.contains(&"ketik email kantor".to_string()));
        // Without a Gemini key there is no Live config; batch fallback applies.
        let mut cfg2 = cfg.clone();
        cfg2.voice.stt_gemini_api_key.clear();
        cfg2.voice.stt_live = "off".into();
        assert!(live_stream_config(&cfg2).is_none());
    }

    #[test]
    fn stable_timer_fires_command_without_final_or_next_word() {
        // Mirrors the controller loop: interim arrives, no final, only ticks.
        let mut cfg = crate::config::DictationConfig::default();
        cfg.voice_commands = true;
        let mut e = crate::dictation::engine::Engine::new(&cfg);
        let _ = e.on_interim_at("satu dua tiga", 0);
        assert_eq!(e.typed(), "satu dua tiga");
        let step = e.on_interim_at("satu dua tiga hapus 2 kata", 100);
        assert!(step.is_empty());
        assert_eq!(e.typed(), "satu dua tiga");
        // Before 300 ms of stability: nothing happens.
        assert!(e.tick(250).is_empty());
        // At 400 ms (300 ms after last change): executes.
        let step = e.tick(400);
        assert_eq!(step.backspaces, 9); // " tiga" + " dua"
        assert_eq!(step.insert, "");
        assert_eq!(e.typed(), "satu");
    }

    #[test]
    fn effective_enabled_respects_toggle_and_keybind() {
        let mut d = DictationConfig::default();
        assert!(effective_enabled(&d));
        d.enabled = false;
        assert!(!effective_enabled(&d));
        d.enabled = true;
        d.keys = "  ".into();
        assert!(!effective_enabled(&d));
    }
}
