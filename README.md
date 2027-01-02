# Xyrion

**A holographic, local-first voice assistant for Linux.**  
Xyrion is a native Rust desktop app: a floating hologram orb that listens with speech recognition (local Whisper by default; optional cloud Gemini Transcribe 1 / Groq Whisper when you add a free key) and an optional wake word (a personal model you can train in-app from a few recordings, with a trained KWS model and the VAD-gated Whisper tiny as fallbacks), speaks with free Google Translate TTS (default, online with automatic Edge/Piper fallback) or local Piper/Edge voices, and gets real work done through an LLM with tools, a self-growing skill library, and MCP integrations — while your recorded audio stays local unless you enable cloud speech recognition, and your data stays in plain files on disk. The assistant can also pause and ask you for structured input (e.g. username/password forms) or multiple-choice opinions, like DSH's question dialog. It can read local files natively with `baca_file` (PDF text and scanned pages, modern Office, text/code/CSV/JSON/HTML, images, EPUB, email, subtitles, archives, and audio/video metadata + transcription), preview images, audio, video, PDFs, Office documents, text/CSV/JSON, and galleries in resizable windows, and render images inline in chat.

- **Repository:** <https://github.com/xiryuudev/xyrion>
- **License:** [MIT](LICENSE)
- **Version:** 0.2.0

> **Status in one paragraph.** Xyrion is Linux-first; Windows support is planned for later. Wake-word detection is active and optional. **v0.9 adds in-app personal wake-word training** (Settings → Voice & wake → **Wake word training** / **Latih wake word**): Xyrion records 24×2 s clips of your phrase (default `Hei Xyrion`) plus 25 s of negatives, optionally adds synthetic TTS voices (online Edge + local Piper; text only, never your recordings), trains a small classifier on openWakeWord v0.5.1 feature extractors + pure-numpy logistic regression on CPU, evaluates it on held-out clips and activates `~/.local/share/xyrion/models/wake-custom/model.json` — all local, no account, ~1–2 minutes of training. `audio.wake_engine = "auto"` (default) then prefers that personal model, falls back to a trained **sherpa-onnx keyword-spotting (KWS)** model (`hey xiryuu`/`hei xyrion` variants, ~160 ms, offline, CPU-light), and finally to the VAD-gated local Whisper `tiny` + fuzzy matcher; `kws`, `custom`, and `whisper` pin one path. The mic is released the moment wake fires (and while training runs); when the KWS helper, venv, model files, or a phrase mapping are missing it falls through automatically. The legacy VAD auto-calibrates to your microphone's ambient noise floor (`audio.vad_threshold` is a minimum, not a fixed level), so noisy mics no longer keep it "listening" forever. KWS is **not** Porcupine (its free tier was discontinued on 30 June 2026); the in-app trainer uses openWakeWord's shared mel/embedding feature models (Apache-2.0) with its own classifier — no openWakeWord pretrained models and no cloud training. KWS alone was measured weak on “Hei Xyrion” (3/15 TTS clips; standalone “Hei Xyrion” and “Xyrion” alone 0), which is why the trainer exists; see [Wake word training (in-app)](#wake-word-training-in-app) and [Voice input, wake word, and speech-to-text](#voice-input-wake-word-and-speech-to-text) for measured recall/false-positive numbers, the demo-model caveat, and the one-time setup script. Speech recognition is **cloud-first when keys are configured**: `voice.stt_provider = "auto"` tries **Gemini Transcribe 1** (free Google AI Studio key) → **Groq Whisper** (`whisper-large-v3`, free key) → local Whisper (`whisper-rs`, cached model) and falls back to local on any cloud failure; with no keys it is local Whisper only (`ggml-small-q5_1.bin`, offline, CPU-heavy). **When a cloud provider is used, the recorded utterance audio is sent to that provider**; without keys, recorded audio never leaves the machine. Xyrion starts hidden in the system tray by default when a StatusNotifier tray host is available and window hiding is supported (on Wayland/niri this currently uses XWayland for the window so hide/reveal works; pure Wayland without XWayland opens normally and quits on ×); the wake phrase, `xyrion trigger`, or the tray menu surfaces the window. TTS defaults to the free online **Google Translate TTS** voice (`google:auto`; no API key, chunks streamed so speech starts quickly), falling back automatically to Microsoft Edge TTS (`edge:*`) and then local Piper (`piper:*`); spoken text is sent to Google when the default is used — pick `piper:id_ID-news_tts-medium` for fully offline speech. The assistant can request multi-field user input (username/password/token/choices; passwords are masked and redacted from Activity/logs) via `minta_input`, or multiple-choice + free-text opinions via `tanya_user` (recommended badges, multi-select, "Lainnya"), shown above the composer in dashboard mode and in a separate floating window in compact mode. Working input paths: wake word, push-to-talk via `xyrion trigger` (bind it to a niri keybind), `xyrion toggle`, the **Mic** button in the compact orb and the Chat composer, typed messages, and `xyrion ask "..."`. Recent work adds a **media preview** layer on top of this release: `tampilkan` auto-detects local paths and `http(s)` URLs by file content and opens images, audio, video, PDFs, Office documents, text/CSV/JSON, or galleries in resizable viewer windows; Markdown `![alt](...)` images render inline in chat and Markdown artifacts; and files dropped onto the main or artifact window open a preview (see [Media preview](#media-preview)); it also upgrades voice input with cloud-first STT and the trained KWS wake engine (see [Voice input, wake word, and speech-to-text](#voice-input-wake-word-and-speech-to-text)). The v0.7 work turns `baca_file` into native file ingestion for PDF, modern Office, text/data, images (vision attachments), EPUB, email, subtitles, archives, and audio/video metadata + transcription; attaches those images and scanned PDF pages to the next vision-model request when the active profile has `vision = true` (see [Native file reading and vision](#native-file-reading-and-vision-baca_file)); and **removes the built-in `screenshot` tool and its permission category** (no `grim` dependency, no built-in screen capture — build a skill with `buat_skill` or use your own tools if you need screenshots). Only generic built-in skills ship in the repository; machine-specific skills (niri control, user-built screenshot helpers, media/app shortcuts, …) are intentionally **not** shipped and are created locally by you or the assistant. The **v0.8 work** overhauls scheduled jobs: five modes (`inbox`, `notify` default, `chat`, `ask`, `routine` with `deliver`), full schedules (once, interval, daily, weekly, monthly, weekdays, and 5-field cron) with optional `until`/`count`, per-job alert overrides (`notify`/`sound`/`speak`/`open_window`), startup catch-up (`once`/`skip`), run history, a dedicated **Jobs** tab with a full editor and history, and 24 built-in tools (`ubah_job` and `jalankan_job` join the job tools); scheduled alerts can now use desktop notifications (`notify-send`), sound (`canberra-gtk-play`/`paplay`) and TTS, while `chat`/`ask` jobs run foreground LLM turns (see [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox)). The **v0.9 work** adds in-app personal wake-word training: a Settings → Voice & wake trainer panel (`src/ui/wake_train.rs` + `src/wake_train.rs`), the `scripts/wake_common.py` / `wake_train.py` / `wake_custom.py` helper stack (openWakeWord feature extractors + pure-numpy logistic regression), `wake_engine = "auto" | "kws" | "custom" | "whisper"`, default phrase `"Hei Xyrion"`, and a `wake_custom` runtime helper plus an updated `scripts/setup-wake-kws.sh` that installs `onnxruntime` and the openWakeWord feature models (see [Wake word training (in-app)](#wake-word-training-in-app)). **v0.9.1 (2026-12-20, same day) hardens the trainer and runtime against false triggers on fan/room noise**, found when a real-voice model woke every few seconds in a silent room with only a fan: user negatives now dominate training (4× synthetic weight) and are augmented with gain/noise/fan mixing; fan/room noise from your own negatives is mixed into synthetic clips; threshold selection keeps a ≥0.12 margin above original + augmented negatives; the helper gates stationary fan/room energy before emitting a detection; a wake-origin transcript is still checked after STT: it is accepted if it fuzzy-matches `audio.wake_phrase` **or** the recorded utterance has real speech-like energy (≥300 ms of 100 ms frames at ≥0.06 RMS); only low-energy recordings (fan/room/silence, where STT hallucinates unrelated phrases) are dropped before any chat/LLM/TTS, with a toast; wake re-arms after a 1.8 s cooldown; and 2 false triggers in 90 s suspend the personal model for 2 min (3 pause all wake for 60 s). The user's real-voice model + recordings and the earlier TTS demo model were removed after their incidents; **no personal model is installed now** (KWS fallback), and users should train with their own voice, talking normally in their own voice during the 25 s negatives (fan/room sound stays on). **v0.9.2 (same day)** fixes the next bug found in real use: a command spoken after the wake phrase was rejected because the phrase had been spoken *before* recording started (e.g. wake → "Tampilkan jadwal besok." → toast "Wake diabaikan…" and, after 2 commands, the personal model suspended for 2 minutes). Wake-origin commands are now accepted when the recorded utterance contains real speech-like energy (≥300 ms of 100 ms frames at ≥0.06 RMS, or the transcript matches the wake phrase); only low-energy fan/room/silence recordings with unrelated transcripts are dropped. Fan captures produce at most 100–200 ms above 0.06, and real commands are longer/louder; manual Mic/trigger turns are unchanged. The user's new real-voice model (trained 13:19, threshold 0.65) triggers reliably and its recordings showed **raw fan score 0.993/0.997** — the helper's energy gate is what blocks fan (0 detections); trainer hardening against quiet-positive/loud-negative level confounding is tracked separately. **v0.9.3 (same day)** addresses the three follow-ups from real use: (1) **wake training is now real-voice-first**: 36 positive clips (24 near the laptop + 12 standing at your usual calling distance) and 25 s of negatives split into 10 s silent room/fan + 15 s normal speech; synthetic samples are **off by default**; the 10 s ambient clip is also used as pure fan/room negatives, the trainer uses a stratified holdout and far-field augmentation, and a new **adaptive gate** disables the helper's energy gate only when the model's (augmented/tiled) fan scores are safely below the threshold — so far/quiet calls can be detected while fan stays blocked. A custom helper that fails transiently is now retried every 30 s instead of leaving KWS active for the rest of the session. (2) **Reasoning effort**: `none` (also `off`/`disabled`) now sends `enable_thinking: false` (the gateway ignored `reasoning_effort: "none"` and kept thinking; verified 0 reasoning tokens, blocking + streaming + tool calls); low/high/max are still sent as `reasoning_effort` but this gateway does not grade them. (3) **Chat overflow hardening**: message rows are pinned to the chat viewport, user bubbles cap at 70%/600 px with an 8 px right margin, markdown breaks long unbroken tokens at finite widths, and the tool-step summary header is truncated.
>
> **v0.10 (wave 1) adds:** Wake Word 2.0 (3-distance training, real & synthetic negatives, hard-negative bank, strict STT verification, auto-saved false triggers, gate policy, health card), **Overlay 2.0 + floating orb overlay** (default `window_mode = "orb"`, interactive image/gallery/pointer/highlight/draw/text/HUD, AI-cursor orb with bubble/menu/drag/tether/card-pull animations, `layar`/`overlay` tools, `tampilkan` routing), and quick wins: `xyrion doctor`, secret redaction, backup/restore, disk guard, hotkeys/tray/panic, native Inbox tool + CLI.
>
> **v0.19 adds:** wake turns skip post-wake verification and send the Live STT final straight to the AI (wake phrase stripped, wake-only ignored, batch STT only as failure fallback); screenshot prefetch starts at the wake trigger without hiding the orb; **Retrain cepat dari klip terbaru** retrains from the latest session + the 80 newest hard-negative clips + all near-miss clips without the 4-stage recording (old model restored on failure); new chat drops the warm Live session so old conversation context cannot leak.
>
> **v0.20 fixes Live reliability:** a server `toolCallCancellation` no longer aborts the whole Live turn and drops into a stuck HTTP fallback; Live audio playback waits for the queued audio's real-time duration before finishing (no more intermittent <0.5 s truncation); the Live prompt now requires `tampilkan`/`overlay` after bash creates/finds a file the user asked to show, and forbids claiming "sudah ditampilkan" without a successful display tool call.
>
> **v0.25 adds Mode Dikte (hold-to-type):** press `lalt+lsuper` (niri: Alt+Mod) once to start dictation, speak, and the text is typed live into the focused app via `ydotool` (matching the active keyboard layout, e.g. Dvorak). Press the combo again to finish, or Esc / any other key / mouse click / window focus change to stop (already-typed text stays; untyped holdback is dropped). Uses Gemini Live streaming transcription (`gemini-transcribe-live-1`) with batch STT fallback when Live fails; no LLM/TTS/chat history. Live interim revisions are applied with minimal-diff backspace+retype (whole session, anti-jump guard). Standard voice commands: `hapus kata`/`backspace`, `hapus N kata`, `hapus kalimat`, `hapus semua` (only at the end of an utterance), `baris baru`/`enter`, `titik`, `koma`, `tanda tanya`, `tanda seru`, `titik dua`, `titik koma`, `spasi`, `perbaiki kata <kata>`/`koreksi kata <kata>`. Commands are recognized anywhere on word boundaries and execute automatically after the speech text is stable for ~0.3 s (or immediately on a finalized segment) — no need to speak another word; punctuation from the transcript is discarded from command results. Custom commands live in the new **Kamus** sidebar tab: a trigger (default `ketik`) + name → fixed multi-line text, matched anywhere on word boundaries even with a trailing period; trigger and names are added to Gemini custom vocabulary. Unsupported characters (emoji/non-Latin) use clipboard + Ctrl+V for that chunk only; if ydotool fails, dictation stops with an orb error without touching the clipboard.
>
> **v0.24 adds time-gap awareness:** every user prompt now includes the current local date/time and how long ago the previous prompt was (e.g. "2 jam 15 menit lalu"), with a hint not to assume old context is still active after a long gap. HTTP/text prompts rebuild this per request; Live sessions receive a fresh `contextUpdate` (clock + elapsed + memory + inbox) before every turn, including PTT voice turns. First prompt in a session says there is no previous prompt.
>
> **v0.23 adds document zoom:** document overlay pages (`doc_id` in `GalleryViewer`) now zoom 1–5× with the mouse wheel (cursor-anchored), drag-to-pan while zoomed, double-click or `0`/Fit to reset, `+`/`−` controls pill, and keyboard `+`/`−`/`0`; the page is clipped to the content area so zooming never covers controls. Image galleries keep horizontal wheel/arrow navigation. Overlay QML is also embedded in the binary and refreshed in `<data>/tools/overlay` on startup, so installed tarball builds get updated overlay UI (previously they kept a stale materialized copy).
>
> **v0.22 fixes Live transcription losing text across pauses:** `inputTranscription` is finalized per speech segment (the server emits it whenever the speaker pauses, not only at stream end); `stt_live` now accumulates those finals instead of overwriting the earlier segment, and the interim caption keeps already-finalized segments visible. Speaking with a pause now sends the full command to the AI instead of only the part after the pause.
>
> **v0.21 adds global hold-to-talk:** hold `lctrl+lalt` (configurable `[audio] hold_keys`) anywhere to show the orb in Listening and record until the keys are released, ignoring pauses; Live STT streams the audio and its final transcript goes to the AI. Release ends the recording (60 s safety cap), Esc while held cancels (release sends nothing), and the X on the orb transcript bubble cancels listening. The listener reads `/dev/input/event*` read-only (requires the `input` group; no niri/kanata changes needed because niri keybinds have no key-release event).

---

## Table of contents

- [Project status](#project-status)
- [Features](#features)
- [Architecture](#architecture)
- [Requirements](#requirements)
- [Installation](#installation)
- [Quick start](#quick-start)
- [Skills](#skills)
- [Tools & permissions](#tools--permissions)
- [MCP integration](#mcp-integration)
- [Configuration reference](#configuration-reference)
- [Data locations](#data-locations)
- [Privacy & security](#privacy--security)
- [Troubleshooting](#troubleshooting)
- [CI, releases & updates](docs/architecture.md#17-ci-releases-and-packaging)
- [Development](#development)
- [Roadmap](#roadmap)
- [License](#license)

---

## Project status

Xyrion is a working v0.2 release targeting **Linux on Wayland** (developed on CachyOS with the niri compositor) and expected to run on X11 sessions as well. It is built with `eframe`/`egui` + `wgpu`, `cpal`, `whisper-rs`, Piper and optional `edge-tts` as sidecar processes, `rusqlite`, `reqwest` (rustls), and `ksni` for the tray.

What that means in practice:

| Area | Status |
|---|---|
| Platform | Linux only today (x86_64). Windows is planned for a later release. |
| Voice input | Personal in-app-trained wake model (default phrase `Hei Xyrion`) → trained KWS (`sherpa-onnx`) → VAD-gated Whisper `tiny` fallback (all optional, on by default), plus push-to-talk via `xyrion trigger` / `xyrion toggle` / in-app Mic (compact + Chat composer) / typed input, and **global hold-to-talk** (`[audio] hold_keys`, default `lctrl+lalt`; hold to listen ignoring pauses, release to send, Esc cancels). Adaptive noise-floor VAD; Enter while listening ends recording and sends the spoken transcript. While a wake-training run is active, wake listening and new listening/text turns are suspended. |
| Speech-to-text | **Primary cloud + Live streaming + local fallback (v0.13)**: `voice.stt_provider` is the **primary** (Settings: auto / Groq / Gemini / local; default Groq); `auto` = Groq first, then Gemini, then local; explicit providers try the other cloud first when available. `voice.stt_live = "auto" | "on" | "off"` enables **Gemini Live streaming** (`gemini-transcribe-live-1`, WebSocket, 100 ms PCM chunks) for voice/wake turns — the final transcript comes from Live when it succeeds, with the primary/fallback batch STT as fallback. Keys are optional and come from `config.toml` (mode 0600) or env (`GEMINI_API_KEY`/`GOOGLE_API_KEY`, `GROQ_API_KEY`). |
| Wake word | **Active, on by default — personal model first**: `audio.wake_engine = "auto"` prefers a model trained in-app (`models/wake-custom/model.json`; phrase `Hei Xyrion`; openWakeWord feature extractors + numpy logistic regression; ~2 s warm-up, **adaptive energy/noise gate** (on by default for old/no-noise models; the trainer turns it off only when fan scores prove it safe), CPU, offline), then the trained `sherpa-onnx` KWS model (`sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20`; four files ~5.3 MB; `hey xiryuu`/`hei xyrion` variants; ~160 ms), then the VAD-gated Whisper `tiny` + fuzzy matcher (`ggml-tiny-q5_1.bin`, ~31 MB). `wake_engine` also accepts `kws`, `custom`, and `whisper`. KWS alone was measured weak on “Hei Xyrion”: **3/15** TTS clips (0/7 Piper goreng; standalone “Hei Xyrion” 0; “Xyrion” alone 0; lowering the threshold to 0.10/0.08 did not help), which is why the in-app trainer exists. Setup: `scripts/setup-wake-kws.sh` (run by `install.sh`; now also installs `onnxruntime` + openWakeWord feature models). Wake-origin turns use the Live STT final directly (wake phrase stripped; wake-only activations ignored); there is no post-wake verification pass. A screenshot prefetch starts at the wake trigger. See [Wake word training (in-app)](#wake-word-training-in-app). |
| Wake word training | **In-app (v0.9/v0.9.1)**: Settings → Voice & wake → **Wake word training** / **Latih wake word**. Records **36×2 s positive clips (24 near the laptop + 12 standing at your usual calling distance)** and **25 s of negatives (10 s silent room/fan + 15 s talking normally in your own voice**; TV/music too if you usually have it), **synthetic TTS off by default** (optional online Edge + local Piper), trains on CPU, evaluates on a stratified held-out set + augmented negatives, picks a threshold with a safety margin, decides the adaptive gate from the ambient fan/room clips, and writes `models/wake-custom/model.json` + `metrics.json`; recordings stay under `wake-training/` (incl. `noise/`), the trained phrase is synced to `audio.wake_phrase`, and **Delete model** removes the model + recordings. Offline/local except optional synthetic TTS text; ~4–5 min per run (36 clips + 25 s + 10 s ambient + training). The latest user model (15:18, threshold 0.60, synthetic 22/78, held-out 2/5) came from an **interim trainer snapshot** (v0.9.2 accidentally included a work-in-progress trainer with a biased last-N holdout and a broken `--synthetic off`); v0.9.3 fixes both — retrain with the new real-only flow. See [Wake word training (in-app)](#wake-word-training-in-app). |
| Text-to-speech | **Default (v0.14):** ordered provider chain `voice.tts_order = "edge,google,piper"` — Edge (`id-ID-ArdiNeural` for Indonesian) first for quality, then free Google Translate TTS, then local Piper. The chain is configurable in Settings → Voice (primary + fallback order) and a provider is only skipped when it produced no audio at all, so a reply is never spoken twice. Edge now streams per sentence (`.stream()`), which removed the old 20–32 s `save()` stall (first audio ≤1.5 s typical). Local Piper sidecar with installer-provided Indonesian voices (`id_ID-news_tts-medium`, `indo_goreng`) and downloadable voices (fully local option: `default_voice = "piper:id_ID-news_tts-medium"`); optional online `edge-tts` voices (many languages, many fallback voices; requires `edge-tts` + `ffmpeg`). Optional overall: without TTS, Xyrion still replies in text. |
| User input & questions | `minta_input` (multi-field form: text, password, textarea, number, select, checkbox) and `tanya_user` (one or more questions with options, descriptions, recommended badge, multi-select and free-form "Lainnya"). Dashboard: card above the composer + secret-free Q&A summary in chat; compact mode: own floating window (always-on-top, auto-focused, centered on niri). The turn waits until you answer (or, in a scheduled `ask` job, until `jobs.ask_timeout_s` expires); Esc/Batal/Stop cancels. Passwords are masked with a show toggle and redacted from Activity/logs/DB summaries. Not available in background jobs (`inbox`/`notify`/`routine`); foreground scheduled `chat`/`ask` turns can use them. |
| Conversational brain | **Gemini Live primary, text model fallback (v0.15).** `[llm.live]` makes **`gemini-4-live`** the brain for every interactive turn (voice *and* typed chat): native audio in/out over a warm `BidiGenerateContent` WebSocket, transcripts from `inputTranscription`/`outputTranscription`, barge-in through the server's `interrupted` event, and **the full Xyrion toolset exposed to the model** (27 builtin + `skill_<slug>` + MCP allowlist) with automatic JSON-Schema sanitising. Background jobs, memory extraction and skill maintenance still use the HTTP profile (they need structured JSON, not speech). `brain = "auto" \| "live" \| "api"`; on a Live failure before any audio played the same turn is answered by the text model, and after audio it is not repeated. Measured on this machine: setup 0.9 s, first audio 0.43–0.69 s after the utterance ends, tool round-trip + spoken confirmation verified. Settings → **Brain**. |
| Structured replies | The HTTP text model's final answer is structured JSON `{speech, display, lang, show}`: the chat renders `display` as Markdown, TTS speaks `speech`, and `lang` drives per-language voice mapping. A plain-text fallback plus a TTS sanitizer keep replies usable when a model does not follow the format. **Live turns bypass this contract** (native audio cannot emit JSON): their chat text comes from the model's output transcript, and rich content is produced by the `tampilkan`/`overlay` tools instead. |
| Rich chat & thinking | Assistant Markdown (headings, lists, tables, blockquotes, links, syntax-highlighted code with Copy, Mermaid diagrams with code fallback); inline Markdown images (`![alt](/abs/path-or-url)`) render in chat and Markdown artifacts and open a media window on click; live collapsible thinking preview; thinking is **not** persisted to SQLite. |
| Artifact windows | The assistant can open separate OS windows via `tampilkan(title, content?, format?, paths?)` — multiple at once. Markdown windows (raw Markdown/text/diagram content) use the Markdown/table/code/Mermaid engine and stay fixed-size (700×420) so they float in tiling compositors; media windows (image/audio/video/PDF/Office/text/CSV/JSON/gallery) are resizable (900×640 default, min 520×380) and are moved to the floating layout first on niri; both get random non-overlapping positions via `niri msg` IPC. Files can also be dropped onto the window, and window/app icons come from the bundled orb artwork (PNG set + tray crop). |
| Media preview | `tampilkan` auto-detects a local path or `http(s)` URL by content/magic (a WebP named `.jpg` previews as WebP): images incl. animated GIF/WebP, audio with inline waveform player, embedded video via libmpv software rendering (mpv fallback), PDF via poppler-utils, Office via LibreOffice→PDF or built-in Python text extraction, and text/Markdown/CSV/JSON, singly or as a gallery. Inline chat images, drag & drop, resizable viewer windows, zoom/pan/rotate, fullscreen, copy-path/open-external, and a bounded remote cache. See [Media preview](#media-preview). |
| Follow-up window | `audio.follow_up_ms` is still stored and reserved; it is not wired in this release. `audio.barge_in` **is** wired (a new trigger/ask interrupts TTS). |
| Built-in skills | Four generic skills only: `time`, `waktu_salat`, `cuaca`, `dadu`. Machine-specific skills are **not** in the repo; the assistant creates them on your machine (`~/.config/xyrion/skills/`) when a task is repeatable, or you can write them yourself. |
| Tray & window behavior | StatusNotifierItem tray (`ksni`): close/minimize hides to tray, optional start hidden (default on when a tray host is available), tray menu Tampilkan / Chat Baru / Settings / Keluar. If no tray host is available, Xyrion opens normally and close quits. |
| Updates | In-app updater (Settings → Updates): stable/rc/beta/alpha/nightly channels, automatic checks, SHA-256 verification, one-click **Install & restart** for tarball-style installs. CI builds nightly from `main` and tagged releases; see [CI, releases & updates](docs/architecture.md#17-ci-releases-and-packaging). |
| File reading | `baca_file` reads PDF (text + scanned pages as vision images), modern Office (DOCX/XLSX/PPTX/ODT/ODS/ODP/RTF), text/code/CSV/JSON/HTML, images (vision attachments), EPUB, email (`.eml`), subtitles, archives (ZIP/TAR/GZ/BZ2/XZ/7Z), and audio/video (metadata + automatic transcription); up to 6 paths per call. Legacy `.doc`/`.xls`/`.ppt` need LibreOffice/conversion; no OCR, no RAR/ISO. See [Native file reading and vision](#native-file-reading-and-vision-baca_file). |
| Scheduled jobs | Five modes: `inbox` (silent Inbox reminder), `notify` (default: Inbox + desktop notification + sound + TTS + chat/window when enabled), `chat` (foreground proactive LLM message in chat), `ask` (foreground LLM question via `tanya_user`/`minta_input`, waits up to `jobs.ask_timeout_s`, then continues; unanswered questions are saved to chat + Inbox), and `routine` (background LLM task delivered to `inbox`/`notify`/`chat`). Schedules: once, interval, daily, weekly, monthly, weekdays, and 5-field cron, with optional `until`/`count`; per-job overrides for notify/sound/speak/open window; startup catch-up (`once`/`skip`); run history; dedicated **Jobs** tab and `[jobs]` settings. One job runs at a time in the worker (an `ask` waiting for an answer blocks other due jobs until answered or timed out). See [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox). |
| Browser automation | Requires the `bladebro` MCP server on your `PATH` (or `~/.cargo/bin`, `~/.local/bin`). Without it, `browser_*` tools are simply not offered. |
| Web tools | `web_search` and `web_fetch` work through `donsetch` when present, with built-in fallbacks: search tries DuckDuckGo (HTML, then Lite) and Bing RSS, fetch does a direct GET + HTML strip. `web_crawl` needs `donsetch`. |
| MCP servers | `donsetch` and `bladebro` are configured by default but **not installed by `install.sh`**; they are separate, optional tools. `xyrion selftest` reports each enabled server's binary as `PASS` or `SKIP` (missing ones are a warning, never a failure); web search/fetch still work via the built-in fallback and browser tools are simply absent. |
| Screen context | v0.11: automatic screenshot before every foreground turn (full screen, pointer, 1280×720 JPEG q80, sent to the active provider, never stored in DB/history); OCR fallback when the model has no vision; toggle in Settings → AI/LLM. |
| Documents overlay | **v0.12**: non-image documents open as **slides in the overlay** (not separate windows): PDF, Office (DOCX/XLSX/PPTX/ODT/ODS/ODP/RTF via **LibreOffice**), Markdown/text/code/CSV/JSON/HTML (via **Chromium** HTML→PDF). Lazy ±1 page rendering, 64-page cap (>64/conversion failure falls back to the artifact window), cache `~/.cache/xyrion/doc-cache` TTL 7 days / 512 MB, `target:"window"` override. **v0.23:** document pages support zoom 1–5× via mouse wheel (cursor-anchored), drag pan, double-click/`0`/Fit reset, and `+`/`−`/Fit zoom pill + keyboard `+`/`−`/`0`. Audio/video/images keep their existing viewers. |
| Wake & feedback training | **v0.19**: no post-wake verification; Live STT final goes straight to the AI (wake phrase stripped, wake-only ignored, batch STT only as failure fallback). Screenshot prefetch starts at wake trigger without hiding the orb. **Retrain cepat dari klip terbaru** reuses the latest training session + the 80 newest hard-negative clips + all near-miss clips (synthetic off, no recording) and restores the old model if training fails. "Salah deteksi" clips are hard negatives; "Tadi aku panggil" clips are batch-verified at retrain and verified ones become extra positives. |
| Settings | Everything is editable in-app and saved to `~/.config/xyrion/config.toml` without restarting (tray/window-mode settings apply on the next launch). No onboarding wizard yet. |
| Approval prompts | Modal with Approve/Reject (Enter/Esc). Voice confirmation is not supported. Background jobs (`inbox`/`notify`/`routine`) cannot prompt and fail confirm-required tool calls; foreground scheduled `chat`/`ask` turns behave like user turns and can show the modal. |

---

### v0.12 — orb state, permission Auto, wake verification, native document overlay, feedback training

**Bugs fixed**
- **Orb state:** `wake_listening_active()` now shows "Mendengarkan…" only while the mic is recording; once STT/verification starts the orb follows the real state ("Mikir…") instead of staying on "Mendengarkan…". Live poll: `idle → listening (recording) → thinking (STT/verify) → speaking`.
- **Permission Auto:** `permission_mode()` was missing `overlay`/`inbox`, so both fell through to `Confirm` regardless of config; added mappings + `inbox` enforcement + tests. With all-Auto, `overlay` and `tampilkan` show without an approval modal.
- **Wake false rejection:** `matches_wake_phrase` now folds accents and compares a phonetic consonant skeleton for "Xyrion" (greeting+name, and name-only when Whisper drops the greeting), while keeping negatives like "Hey, gentlemen", "Hey Jarvis", "Hey Siri", "serious", and media lines rejected. If the 3 s pre-roll misses the phrase but a real command was spoken (≥300 ms), verification retries once on pre-roll+command (still strict: the phrase must be found). No auto-retry, no score-only accept. Same pre-roll `¡Qué serían!` went from rejected (`verify_no_phrase`) to accepted (`phrase+command`).

**Native document overlay**
- New `src/media/document.rs`: PDF pages rendered lazily with `pdftoppm` (1280 px wide); Office converted by LibreOffice (`media::office`) to PDF; Markdown/text/code/CSV/JSON/HTML rendered via Chromium `--print-to-pdf`. Cache `~/.cache/xyrion/doc-cache/<id>/` with 7-day TTL + 512 MB cap; lazy ±1; 64-page cap; automatic fallback to the artifact window with a clear reason.
- `tampilkan` routes single non-image documents and Markdown content to overlay by default; `target:"window"` keeps the old window; `overlay(action:"document", path|content)` and `xyrion overlay document <path>` added. Images/gallery and audio/video unchanged.
- QML reuses the existing gallery slide viewer with a `doc_id`; lazy items emit `doc_page`, Rust renders the page + neighbours and patches the layer. Fixed latent GalleryViewer bugs found live: undefined `dispW`/`dispH` (page click closed overlay; right arrow NaN) and `curItem` lag on page change.
- New `[documents]` config + Settings → AI/LLM "Dokumen di overlay"; `xyrion doctor` checks poppler/Chromium/LibreOffice; prompt/tool descriptions updated. Install `libreoffice-fresh` for Office fidelity; Chromium + poppler-utils for PDF/Markdown.
- Live: Markdown 4 pages (lazy page 3/4), PDF 2, DOCX 2, XLSX 1, PPTX 3, TXT 2, inline Markdown 1, all as overlay slides; 70-page PDF falls back to the artifact window. `overlay_smoke.py` 11/11.

**Feedback clips & training**
- "Salah deteksi" (`wrong`) stays a hard negative, used by the next Retrain (`--hard-neg-dir`).
- "Tadi aku panggil" (`miss`) is now batch-verified with local Whisper at Retrain (`verify_near_miss_bank`); `wake_train.py --near-miss-dir` adds only `verified=true` clips as extra near positives (metrics `near_miss.verified_positives`); already-verified skipped; never cloud. Retrain remains manual; UI copy updated. Real-model test verified a positive wake clip; no live Retrain was run because the near-miss bank was empty.

**Evidence:** `/tmp/xyrion-v012-evidence/EVIDENCE.md` (screenshots, state poll, wake before/after, document conversions, fallback), `plan-v0.12.md`; tests 495 lib passed / 0 failed / 7 ignored, fmt clean, smoke 11/11, doctor 29 ok / 1 warn / 0 fail / 1 skip. CI run `51194482783` success; nightly published `2026-12-22T23:15:11Z`; SHA-verified nightly artifact installed and document overlay re-verified from it.

### v0.15 — Gemini Live as the conversational brain (native audio + all tools)

**Brain switch.** `[llm.live]` turns **`gemini-4-live`** into the brain for every interactive turn — voice and typed chat — while the HTTP profile keeps doing background jobs, memory extraction and skill maintenance (those need JSON, not speech). `llm.live.brain = "auto" | "live" | "api"` (default `auto`: Live first, text model as fallback). `llm.live.enabled`, `model`, `voice` (default `id-id-assistant-1`), `language_code`, `api_key` (falls back to the saved Gemini STT key, then `GEMINI_API_KEY`/`GOOGLE_API_KEY`), `thinking_level` (default; `minimal` allowed — `low`/`medium` are rejected because they silently disable tool calling), `tools = "all" | "core"`, `tool_desc_chars`, `idle_close_s`, `keepalive_s`, `context_tokens`, `history_turns`, `fallback_same_turn`.

**Tools.** The Live session gets the **whole Xyrion toolset**: 27 builtin tools, every enabled `skill_<slug>`, and the MCP allowlist. Declarations are produced from the same `ToolDef` list the text model uses, then sanitised for Gemini (union types, `additionalProperties`, `$ref`, `const`, arrays without `items`, stray root keys, stale `required` entries — each of these closes the socket with 1007). `tools = "core"` restricts the exposure to 16 tools for slow links. Tool results go back with `functionResponses`; images a tool produces (screenshots) are returned as `inlineData` so the model can actually see the screen; `toolCallCancellation` (sent when the user barges in) aborts the tool. The toolset is fixed at setup, so adding a skill or MCP server reconnects with the session-resumption handle — the conversation survives.

**Audio & session.** Microphone audio is teed into the session while you are still speaking (100 ms chunks, 16 kHz mono), so the handshake and the first model turn overlap with your speech; playback streams 24 kHz PCM into one continuous cpal stream and stops instantly on barge-in. Warm session is kept for `idle_close_s` (default 90 s, under the server's 120 s inactivity limit), resumption keeps memory across reconnects, `context_window_compression` keeps the 15-minute session limit away, and a silent keepalive is streamed every `keepalive_s` while a slow tool or a user prompt is pending (measured: a 153 s tool wait survives).

**Honest fallback.** If Live fails before any audio was played, the same turn is answered by the HTTP profile (STT + text model + TTS) and the chat shows why; if the user already heard part of the answer it is never repeated. `brain = "live"` reports the failure instead of falling back.

**Also in this release (v0.14 items):**
- **Clipboard copy is correct on Wayland.** Code-block and media-path copy now write through `wl-copy` (stdio redirected, 400 ms budget — `.output()` hangs because `wl-copy` daemonises), then read back with `wl-paste --no-newline` and compare byte-for-byte. "Copied!" only appears when the verification passed; otherwise the fallback is egui plus an honest error toast. This fixes the `selection notify fail? CLIPBOARD` bug where a long code block copied as a single `'`.
- **Edge TTS streams per sentence.** The persistent helper uses `Communicate.stream()` instead of `.save()` (measured 32.31 s stall once vs 0.39–0.74 s first audio when streaming), single 15 s attempt, `rate` from `tts_speed`, CLI retried on helper failure, sentence chunks appended to one continuous playback stream, and one throwaway synthesis at startup to warm the WSS session.
- **Ordered TTS chain** `voice.tts_order` (default `edge,google,piper`) with a one-time migration that never overrides an explicit user choice; Settings → Voice has primary + fallback-order pickers.
- Fixed `tampilkan.parameters.target` sitting outside `properties` — the Live API rejected the entire session over it, and the OpenAI-style API silently ignored the parameter.

**Evidence:** `/tmp/xyrion-v015/EVIDENCE.md` (probes + implementation/verification), `/tmp/xyrion-v014/EVIDENCE.md`, `plan-v0.15.md`; tests 592 lib passed / 0 failed / 7 ignored + 5 migration tests, fmt & clippy clean. CI run `51527408147` success; nightly published `2026-12-24T06:36:05Z`, tarball SHA-256 `c4aecc5c9610df91…` verified and installed (`~/.local/bin/xyrion`). Real-key runs: setup 0.59–0.94 s, first audio 687 ms (text turn) / 434 ms after utterance end (voice turn), `catatan` tool called from spoken Indonesian and confirmed by voice, typed chat through the real app saved the Indonesian reply (after fixing the two-phase `turnComplete` bug), doctor: live key / live connection / live tool declarations / wayland clipboard all OK.

---

### v0.13 — no-verification overlay discipline, Groq-first STT, Gemini Live streaming, orb caption

- **Overlay discipline (no tool caps):** the prompt no longer requires a verification screenshot after UI actions. For the overlay family (`overlay`, `tampilkan`, pointer/highlight/draw/text/hud) the tool result is the proof and the assistant stops; successful results carry a deterministic "don't screenshot" note. `layar screenshot` is documented as hiding the overlay/orb ~1.5 s, so verifying overlay state uses `overlay status`/`layar info` instead. Generic UI verification is optional (at most one screenshot when truly ambiguous). Live check: "tampilkan laporan-uji.md di overlay" completed with **1 tool call** (`overlay`), no screenshots.
- **Faster STT:** primary provider is user-configurable (`stt_provider = "groq"` default; `auto` = Groq → Gemini → local; explicit provider → other cloud → local). Wake pre-roll verification was **cloud-first** (`voice.wake_verify_cloud = "always"` default; removed in v0.19). Stage timings (`record_ms`, `live_ms`, `stt_engine`, …) go to `logs/turn.jsonl`/`logs/wake.jsonl`.
- **Gemini Live streaming:** `voice.stt_live = "auto"` (default, on when a Gemini key is set) opens a per-utterance WebSocket to `gemini-transcribe-live-1`, streams 100 ms PCM chunks while you speak (wake turns feed the 3 s pre-roll first), shows interim transcripts in the composer/chat, and uses the Live final transcript as the authoritative command text; wake verification on the Live final uses the same strict phrase matcher (with `split_wake_command`). Any Live failure/time-out falls back to batch STT (primary → other cloud → local). Real-key probe: final transcript 400 ms after stream end.
- **Orb caption bubble:** an animated panel beside the orb shows the live interim transcript, the final user transcript, and the full assistant speech text while TTS plays (auto-hide 4 s after speech, max ~6 lines + scroll, click opens the chat dashboard, X hides it; it stays above fullscreen overlay scenes by design).

**Evidence:** `/tmp/xyrion-v013/EVIDENCE.md`, `plan-v0.13.md`; tests 501 lib passed / 0 failed / 7 ignored, fmt clean. CI run `51248294847` success; nightly published `2026-12-23T04:35:12Z`; tarball SHA-256 verified and installed (`~/.local/bin/xyrion`, sha256 `15b24b8daf5eef10…`). Real-key Live probe: final 400 ms after stream end.

---

### v0.11 — to-the-point, thinking off, wake feedback, screen context

**Disiplin aksi (prompt-only, tanpa cap/guard baru)**
- `max_tool_iterations` and `request_timeout_s` are **unchanged** (the user's 999/1000 are honored). v0.11 adds an explicit action contract to the system prompt instead of a hard guard/timeout:
  - For UI commands (open/focus/click/type/find/show): screenshot (auto-attached) + one `layar find`/OCR + **one** click/focus/type + **one** verification screenshot, then stop.
  - No scrolling, reading contents, summarizing, opening other tabs/apps, or "sekalian" actions unless the user explicitly asks.
  - If the target is not visible: search once; if still missing, ask the user instead of scrolling/guessing.
  - Long analysis/research turns may still use many steps.
- If the prompt-only policy fails the acceptance tests, the plan says to stop and report evidence — no hidden guard is added.

**Thinking off (no model switch)**
- `reasoning_effort = "none"` sends `enable_thinking: false` on **every** LLM request path (blocking/streaming, tool rounds, background/memory calls). Provider was probed: this yields `reasoning_tokens = 0`.
- The UI and chat history never render/store reasoning when off (live Thinking block and historical `Thinking` blocks hidden); only compact tool/step status is shown.
- `logs/turn.jsonl` records `reasoning_tokens` and `thinking_off` per turn for measurement.

**Wake feedback from tray**
- Orb now appears **immediately** as "Mendengarkan…" when a wake phrase is detected (no more silence until the AI starts thinking); after verification accepts it transitions to "Mikir…".
- False trigger/rejection: orb hides within ≤1 s and a 1.2 s overlay toast says "Bukan panggilan — diabaikan" (also written to Activity/log). No LLM/TTS is called.
- Wake only works while the app is running in the tray; a fully quit app has no listener (background service is out of scope).

**Automatic screen context (every foreground turn)**
- Before the first LLM request of every **foreground** user turn (text, voice, wake/hotkey), Xyrion captures the main screen once. Background jobs never capture.
- The overlay/orb is hidden for `screen.hide_overlay_ms` (default 400 ms) during capture; full screen, mouse pointer visible, downscaled to ~1280×720 JPEG q80 and sent to the active provider. The temporary PNG is deleted after encoding and **never stored in the DB or chat history**.
- The first request gets the image plus a short `[Konteks layar otomatis …]` block (screen size, active window title/app, cursor position, and the instruction to use it only to understand the target). Later tool rounds keep the text context and may use one `layar screenshot` for verification.
- If the active profile has `vision = false`, the screenshot is replaced by OCR text + window title (one-time Activity notice).
- Settings → AI/LLM has a "Screen context (automatic)" section: enable/disable, max width, JPEG quality, include pointer, OCR fallback. Config:
```toml
[screen]
auto_context = true
max_width = 1280
jpeg_quality = 80
hide_overlay_ms = 400
include_pointer = true
ocr_fallback = true
```

**Diagnostics**
- `~/.local/share/xyrion/logs/turn.jsonl`: one line per LLM turn with `kind` (user/voice/wake/background), duration, tool calls/names, `reasoning_tokens`, `thinking_off`, `screen_attached`, `screen_capture_ms`, `screen_ocr`, `screen_error`, state at return. No conversation or image content.

**Known limits / honest notes**
- The screenshot goes to the cloud LLM provider; the screen may contain private content. The toggle and warning are in Settings; screenshots are not kept locally.
- Capture adds ~1.5 s in a release build on the dev laptop (screen capture + niri + JPEG encode); the orb flickers briefly while hidden. This is measured in `logs/turn.jsonl` (`screen_capture_ms`) and can be tuned via `[screen] hide_overlay_ms`/`max_width`/`jpeg_quality`.
- Prompt-only discipline is not a hard guarantee; acceptance is measured with `logs/turn.jsonl` and manual UI tests. If the model still over-explores, the next step requires an explicit user decision.
- `window_mode = "compact"`/`"full"` remain fallbacks; wake feedback is orb-only. Background service after Quit is not included.

---

### v0.10 — wave 1 (Wake 2.0 · Overlay/Orb 2.0 · Quick wins)

**Wake Word 2.0**
- Training wizard records **near 16 / mid 12 / far 12** positive clips (40 total) plus **talk / media / ambient** negatives (4×5 s each) and keeps a local **hard-negative bank** (`wake-training/hard-negatives/`) + near-miss clips (`wake-training/near-miss/`).
- Trainer (`scripts/wake_train.py`) never synthesizes positives; `--synthetic-neg auto|off|force` adds **negative-only** synthetic clips (Edge/Piper voices, e.g. YouTube endings). Old flat `pos/neg/noise` sessions still train.
- **Two-stage verification** (removed in v0.19; historical: `audio.wake_verify = "strict"` default, `"lenient"`, `"off"`): after a wake detection, a local Whisper pass over the 3 s pre-roll (model `audio.wake_verify_model`, default `base`) must find the wake phrase; the command transcript comes from the normal STT pass. Rejected detections never reach the LLM/TTS: the clip is auto-saved as `hard-negatives/false-<ts>.wav` (+ `.json`), logged to `logs/wake.jsonl`, and shown as "Bukan panggilan — diabaikan". Pause/suppress breakers trigger after repeated false triggers.
- **Gate policy** `high_conf_bypass` (in `model.json`): when `noise_gate` is on, a score ≥ `threshold + audio.wake_bypass_margin` (default 0.10) bypasses the energy gate; `noise_gate` is disabled only when conservative fan/media/hard-negative scores stay safely below threshold. Trainer metrics include far recall, media/hard-negative false positives, `fan_raw_max/_aug`, `gate_on`.
- **Feedback:** `xyrion wake wrong [note]` / `xyrion wake miss [note]`, tray/health-card buttons "Salah deteksi" / "Tadi aku panggil", `xyrion wake status|log [n]|test <wav>`. `xyrion wake test` can replay a WAV through the helper without touching the live listener.
- Health card (Settings → Voice & wake) shows recall, **far recall**, false positives, threshold, gate + fan score, hard-negative/near-miss counts, synthetic-negative count and warnings for missing/weak far data.

**Overlay 2.0 + Orb overlay**
- `window_mode = "orb"` is the new default: the 420×420 compact window is replaced by a **floating orb overlay** on a Quickshell layer-shell surface (`overlay/shell.qml`, materialized to `~/.local/share/xyrion/tools/overlay/`); the dashboard/Settings stay a normal window. `compact`/`full` remain fallbacks; if the overlay cannot start or crashes, `orb` falls back to the compact window automatically.
- Orb lifecycle: hidden when idle → flies in on wake/hotkey/tray/`xyrion trigger`/`ask` → reflects `Listening`/`Thinking`/`Executing`/`Speaking`/`Awaiting`/`Error` → auto-hides after `ui.orb_auto_hide_ms` (default 6000; pin with `ui.orb_pin` or `xyrion orb pin`). Left-click opens a mini input bubble (text + Mic/Stop + send + dashboard); right-click menu (Salah deteksi, Tadi aku panggil, Pin, Tutup overlay, Buka dashboard, Keluar); drag repositions (persisted to `~/.local/share/xyrion/overlay/orb.json`); double-click opens the dashboard.
- **AI cursor:** orb glides with spring/tether to pointer targets; `overlay pointer move_cursor:true` or `xyrion orb act <x> <y>` also moves the real pointer via `xyrion-absptr` (and the `computer_use` skill can call `xyrion orb act` before click/move). The OS arrow is not hidden or replaced — the orb is an independent AI actor.
- **Overlay scenes** (tool `overlay`): `image`/`gallery` interactive (zoom 1–5×, pan, arrows/keyboard ←/→, thumbnails, actions, Esc/click-outside/×/watchdog); `pointer` (ring/spotlight/label/steps via OCR `anchor:{text}` or `x,y`), `highlight` (rect/ellipse/underline draw-on), `draw` (freehand strokes, shapes, arrows, write), `text`/`hud`, `toast`; passive layers are click-through with no backdrop.
- **Card pull:** overlay cards animate orb → anchor → tether → card spring; real artifact windows (Markdown/tables/PDF/video) still use niri's 200 ms open animation + an orb gesture (niri does not expose window positions for a true pixel-perfect drag). `tampilkan` routes image/gallery requests to the overlay automatically (`target: "overlay"|"window"` overrides; docs/audio/video/PDF stay windows); failure falls back to the artifact window.
- `xyrion overlay ping|status|clear|suspend <ms>|image <path>|gallery <paths…>|document <path> [title]` for CLI/debug. `overlay reduced_motion = true` (or `XYRION_OVERLAY_REDUCED_MOTION=1`) switches to short fades; animations are "calm holographic" — no confetti/shake.

**Quick wins**
- `xyrion doctor [--json|--disk|--clean [--apply]]` — 28 read-only checks (config, reasoning_effort, LLM key, audio, TTS, whisper, wake venv/helper/model/threshold/gate, overlay qs/qml/socket/mode, niri, ydotool/absptr, playerctl, disks, cache/target sizes, battery, version). `--clean` only removes safe caches >7 days (dry-run unless `--apply`); never DB/models/wake-training/skills/config/backups.
- `xyrion backup [now|list]` → `/mnt/xiryuudrive/xyrion-backup/YYYYMMDD-HHMMSS/` (DB via sqlite `.backup` + `quick_check`, config, skills, wake model+metrics, `MANIFEST.txt` sha256; recordings opt-in; rotate `backup.keep` default 14). `xyrion restore <stamp|prefix>` refuses while the app socket is live, verifies the manifest + DB before touching data, keeps a `pre-restore-<ts>` copy in `~/.local/share/xyrion/backups/`, and requires a restart.
- Secret redaction (`redaction::redact_secrets`) applied before writing `logs/tool-errors.log` and Activity entries; already-masked UI values (`••••••`) are preserved.
- Hotkeys/tray/panic: `Mod+Shift+Space` → `xyrion trigger`; `Mod+Shift+O` → `xyrion stop` (cancel speech + hide orb/overlay; also works as panic); tray menu adds Salam, Salah deteksi, Tadi aku panggil, Jeda wake 1 jam, Lanjutkan wake, Tampilkan/sembunyikan orb, Pin/unpin orb, Tutup overlay, Buka dashboard. `xyrion stop` always cancels TTS/request and clears overlay/orb.
- **Inbox native + CLI:** on-device tool `inbox(action=list|mark_read|mark_all_read|clear, id?)` and `xyrion inbox list|read <id>|read-all|clear`; items show `#id` in the prompt block; every mutation refreshes the live UI without restart. The system prompt now forbids using `bash`/`sqlite3` to read or mutate app state (Inbox/memory/jobs/notes) and points to native tools.

**Config additions (all optional, defaults shown in `config.toml`)**
```toml
[ui]
window_mode = "orb"          # "orb" (default) | "compact" | "full"
orb_auto_hide_ms = 6000      # 0 = never auto-hide
orb_pin = false
orb_size = 64

[overlay]
enabled = true
orb_enabled = true
reduced_motion = false
orb_fps = 60
prewarm = true
allow_remote_images = false
# qml_dir = ""              # optional override
# max_session_s = 600
# idle_shutdown_s = 300

[audio]
hold_keys = "lctrl+lalt"  # global hold-to-talk combo (empty = off; restart to apply)
wake_bypass_margin = 0.10
wake_min_window_rms = 0.012
wake_ring_seconds = 15.0
wake_pre_roll_ms = 3000
wake_synthetic_neg = true

[backup]
dir = "/mnt/xiryuudrive/xyrion-backup"
keep = 14
include_recordings = false

[permissions]
overlay = "auto"
inbox = "auto"
```

**Known limits (honest)**
- Real artifact windows cannot be dragged pixel-perfect by the orb: niri does not expose window positions and animates its own open (200 ms); overlay cards get the full card-pull animation, real windows get an orb gesture + niri open.
- The OS pointer arrow remains visible; the orb is an AI presence/tether actor, not a replacement cursor.
- The 21 Dec 05:44 wake model predates v0.10 (`gate_policy` absent → legacy gate, no bypass). Re-train (3-distance + real negatives) to get the health-card far recall and the `high_conf_bypass` policy; recorded field sessions + 2 field tests are still the acceptance step.
- Strict verification latency is CPU-dependent; on the loaded dev laptop during early tests it took 6–12 s, so verification was reduced to the 3 s pre-roll only (command transcript comes from the normal STT pass). Re-measure on an idle machine against the ≤1.5 s target in the field test.
- The overlay is loaded from the materialized `~/.local/share/xyrion/tools/overlay/` copy (refreshed from the checkout on start when available); deleting the data copy without the checkout requires re-running the installer/repair.
- `xyrion restore` requires the app to be closed; restore does not restart it automatically.

---

## Features

### Holographic orb UI

- **Compact floating orb** (default 420 px, 300–700 px configurable) with a dark, borderless HUD window, and a **full dashboard** (1180 × 780) that opens from the **Dashboard** button or the expand toggle in the title bar (double-clicking the title bar also toggles compact ↔ dashboard). The title bar has minimize and close controls; drag it to move the window. `ui.window_mode` chooses whether the app starts compact or expanded.
- **Three orb presets**, switchable live in Settings: `plasma` (3D plasma core + concentric HUD rings, ticks, scanlines; default), `reactor` (spinning reactor rings around a light core), and `particles` (particle sphere / wireframe grid).
- **Reactive shader** (WGSL): the orb breathes slowly when idle, reacts to microphone RMS while listening, and to playback amplitude while speaking. Accent colour (`ui.accent`, default `#22d3ee`) and effect intensity (`ui.intensity`) are adjustable.
- **Nine visual states**: Booting, Idle, Listening, Thinking, Executing, Speaking, AwaitingConfirm, Error, and Offline. The current backend drives the first eight (Booting only briefly at startup; network/LLM failures surface as an error chat entry + toast and return to Idle; `Offline` is defined in the palette for the planned offline mode). The compact view shows the localized state hint; the dashboard adds a running activity feed, unread Inbox badge, and an active-jobs pill that opens the Jobs tab.
- **Live activity**: every wake/listen, transcription, LLM request (model + token usage), tool call (arguments + result), file change, TTS, job, and memory update appears in the Activity tab with expandable detail; filters by kind are available.
- **Approval modal**: when a permission category is set to `confirm`, the action pauses, the orb turns amber (`AwaitingConfirm`), and a modal shows the category, title, and detail (command, path, or content) with **Approve/Reject** buttons (Enter approves, Esc rejects when no text field has focus). The wait is 180 s; rejection or cancellation returns a clear error to the model. Background jobs cannot prompt; confirm-required calls are refused there. Foreground scheduled `chat`/`ask` turns run like user turns and can show the modal.

### Tray and window behavior

- **System tray** (StatusNotifierItem via `ksni`): when `ui.tray_enabled` is true (default) and a tray host is running, Xyrion shows a tray icon titled `Xyrion` with a menu: **Tampilkan**, **Chat Baru**, **Settings**, separator, **Keluar**.
- **Close/minimize to tray**: with `ui.close_to_tray` / `ui.minimize_to_tray` (both default true), a working tray, and a display backend that can hide windows, the title-bar × and minimize button hide the window instead of quitting. Xyrion keeps running (wake listener, scheduled jobs, update checks). Turn the toggles off to make × quit or minimize behave like a normal window.
- **Start hidden**: `ui.start_hidden` (default true) launches the window hidden in the tray when hiding is supported. Surface it with the wake phrase, `xyrion trigger` / `xyrion toggle`, or tray → **Tampilkan**. `xyrion ask "..."` still queues the request while hidden. Set `ui.start_hidden = false` to open the window at login/launch.
- **Wayland / niri note (XWayland)**: winit's native Wayland backend cannot hide or show toplevel windows (`set_visible` is a no-op) and niri has no minimize. To make hide-to-tray, start-hidden and wake-to-reveal work, Xyrion launches its *window* through X11 (`DISPLAY`, i.e. XWayland) when the tray is enabled and `DISPLAY` is set; the Wayland environment (`WAYLAND_DISPLAY`) is restored as soon as the window exists, so clipboard (`wl-copy`/`wl-paste`) and other helpers still use Wayland. XWayland is present by default on most niri/Plasma/GNOME Wayland sessions; on a pure Wayland session with no `DISPLAY`, Xyrion opens a visible native Wayland window and × quits (the tray icon menu, wake listener and `xyrion trigger` still work, but start-hidden is skipped and close-to-tray is disabled).
- **Tray actions**: **Tampilkan** shows/focuses the window (compact if it was hidden; a visible dashboard stays on the dashboard and is focused); **Chat Baru** starts a new session and expands the dashboard on the Chat tab; **Settings** expands the dashboard on the Settings tab; **Keluar** shuts down cleanly (worker, MCP children, tray).
- **Fallback**: if the tray cannot start (no StatusNotifier host, e.g. a bare niri session without a panel/waybar tray module) or the window backend cannot hide, `tray_active`/hide support is false: Xyrion opens normally, `start_hidden` is ignored so you are never left without a window, and close/minimize act as normal window controls. The development-only UI screenshot hook forces the window visible as well.
- **Wake keeps listening while hidden**: hiding to the tray does not disable wake-word spotting; dashboard state is unchanged when woken from a visible dashboard.
- Tray and start-hidden settings are read at launch; save them and restart Xyrion for changes to take effect.

### Voice input, wake word, and speech-to-text

- **Wake word — personal model → KWS → Whisper**: while Xyrion is **Idle** and `audio.wake_enabled` is true (default), the background `xyrion-wake` thread listens on the configured/default microphone and, on a match, surfaces a hidden window and starts a normal listening turn; the mic is released the moment it fires (and while a training run is active). `audio.wake_engine` = `auto` (default; **custom → KWS → Whisper**), `kws` (sherpa-onnx KWS with Whisper fallback), `custom` (personal model, falling back to KWS/Whisper if it is missing or unusable), or `whisper` (legacy VAD-gated Whisper `tiny` + fuzzy matcher only). The default phrase is **`Hei Xyrion`**: the in-app trainer builds a personal model for it (see [Wake word training (in-app)](#wake-word-training-in-app)); without a personal model, the trained `sherpa-onnx` KWS helper (`scripts/wake_kws.py`, embedded in the binary and materialised under `~/.local/share/xyrion/tools/wake_kws.py`, running `KeywordSpotter` with `sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20`: chunk-8 int8 encoder/joiner + fp32 decoder, four files ~5.3 MB under `models/kws/`) spots `hei xyrion`/`hey xyrion`/`hey xirion`/`hei xirion` as `HEY_XIRION` (3 ARPAbet token lines) and the older `hey xiryuu`/variants as `HEY_XIRYUU` (4 lines); any other phrase has no KWS mapping and uses a personal model if trained, else Whisper. The custom runtime helper (`scripts/wake_custom.py`, materialised with `wake_common.py`/`wake_train.py` under `tools/` beside `wake_kws.py`) uses the same stdin/stdout framing (`READY` / `DETECTED WAKE`), streams 80 ms chunks, skips a 24-chunk (~2.0 s) warm-up, and applies an ~0.8 s cooldown; a custom-model failure (missing/corrupt model, helper error) drops back to KWS/Whisper for that session and retries when `model.json` changes. The helper is stopped whenever a turn becomes active and respawned on the next idle session.
  - **Setup**: run `scripts/setup-wake-kws.sh` once (or re-run `./install.sh`, which calls it; `--no-wake-kws` skips it). It downloads the KWS model archive (~33 MB) and extracts only the four files the helper needs (~5.3 MB), writes a default `keywords.txt`, downloads the openWakeWord v0.5.1 feature models (`melspectrogram.onnx` ~1.1 MB + `embedding_model.onnx` ~1.3 MB; Apache-2.0) into `~/.local/share/xyrion/models/wake-oww/`, creates `models/wake-custom/` and `wake-training/`, creates a dedicated venv at `~/.local/share/xyrion/wake-venv` (`uv venv`/`uv pip install sherpa-onnx numpy onnxruntime`, falling back to `python3 -m venv` + pip), and self-checks `wake_kws.py`, `wake_custom.py --help`, and the feature models. It is idempotent and never uses sudo; `--feature-dir DIR` relocates the feature models and `--force` re-downloads the KWS/feature models (`--help` lists all flags). It needs network once, plus Python 3.11+ (or `uv`). The in-app trainer can install `onnxruntime` into the wake venv and download missing feature models on its own, but the venv itself comes from the setup script. When the helper/model/venv is missing, Auto falls through to Whisper automatically.
  - **Not openWakeWord's pretrained models / not Porcupine**: Porcupine's free tier was discontinued on 30 June 2026, and openWakeWord's pretrained English "Hey Jarvis" model does not cover "Hei Xyrion"/"hey xiryuu". The in-app trainer reuses only openWakeWord v0.5.1's shared **feature extractors** (`melspectrogram.onnx` + `embedding_model.onnx`, Apache-2.0, © David Scripka) and trains its own pure-numpy logistic regression on CPU — no openWakeWord package, sklearn, torch, TFLite, or cloud training. The KWS path is a trained streaming keyword-spotting transducer model instead; neither path is a cloud service.
  - **Fallback (legacy VAD-gated Whisper tiny)**: `audio.wake_engine = "auto"` (default) tries the personal custom model first, then KWS (helper, venv, model files and a matching phrase mapping), then the VAD-gated Whisper `tiny` + fuzzy matcher; `kws` skips the custom model; `custom` forces the personal model path (falling back to KWS/Whisper if it cannot load); `whisper` forces the legacy engine. The legacy path: the VAD starts from a cached ambient noise floor and adjusts it while waiting; speech above the effective threshold is captured (stops after `audio.silence_ms` of silence, capped at ~4.5 s, gives up after ~10 s), resampled to 16 kHz mono, and transcribed by a cached `ggml-tiny-q5_1.bin`; the transcript is fuzzy-matched against `audio.wake_phrase` (default `Hei Xyrion`, accepting variants like "Hai Xyrion") with `audio.wake_threshold` (default 0.5; normalized lowercase tokens with Levenshtein similarity, tolerant of variants like "hei xiryu" or "hey zirion"). `audio.wake_model` overrides the tiny model path (falling back to the STT model). The KWS helper does **not** use the `wake_threshold` slider; tune KWS sensitivity with `audio.wake_kws_threshold` (default 0.20; slider 0.05–0.8). The custom model uses the threshold chosen by the trainer and stored in `model.json` (shown in the training panel); `wake_kws_threshold` does not affect it. Raise the relevant threshold (or retrain with representative negatives) if it wakes on background chatter; set `audio.wake_enabled = false` to disable wake detection entirely (push-to-talk still works). **v0.9.1 wake safety (custom/KWS/Whisper all):** the custom helper gates stationary fan/room energy (2.0 s window RMS must indicate speech-like energy above the warm-up noise floor) before it emits `DETECTED WAKE`; after any wake event the listener re-arms only after a **1.8 s cooldown**; a wake-origin listening turn is still verified after STT — if the transcript does not fuzzy-match `audio.wake_phrase` **and** the recorded utterance has less than 300 ms of speech-like energy (100 ms frames ≥0.06 RMS; e.g. fan noise → STT hallucination "Terima kasih telah menonton!"), it is dropped before any chat message/LLM/TTS work and a toast shows what was heard; commands spoken after the wake phrase are accepted even when the phrase is not in the transcript (the phrase is normally spoken before recording starts); and a circuit breaker suspends the custom model for **120 s** (auto falls back to KWS/Whisper) after **2 false triggers in 90 s**, pausing all wake **60 s** after 3. The `wake_custom` gate never blocks raw scoring; `--test-wav` `SCORE` is the raw max while `WAV <path> <count>` is the gated runtime detection count.
  - **Measured (honest scope)**: **KWS alone is weak on "Hei Xyrion"** — on a 15-clip TTS set (Piper news + indo_goreng, threshold 0.15) only **3/15** clips were detected, **0/7** goreng clips, standalone "Hei Xyrion" 0, and "Xyrion" alone 0; lowering the threshold to 0.10/0.08 gave the same detections. The earlier `hey xiryuu` TTS set (Piper English + Indonesian voices, clean/noisy) gave **6/7 positives** and **0/14 false positives** at 0.15–0.20, and 5/7 at 0.25. The personal trainer is the intended path for "Hei Xyrion": its final evaluation on TTS voices gave held-out **5/5**, all-user-negatives FP **0/5**, and runtime **pos 44/47 (93.6%), neg FP 3/64** at threshold 0.55 with synthetic samples on; the live in-app run (TTS-driven, threshold 0.85) gave held-out 5/5, all-neg 0/5, and runtime pos 31/35 with 1 FP in 48. These are TTS/clean-data sets, **not** real-mic field studies: real-mic recall, noisy rooms, long audio, and unknown negative sentences still need validation (see the caveats in [Wake word training (in-app)](#wake-word-training-in-app)). KWS covers only the mapped phrases above — any other `wake_phrase` uses a personal model if trained, else the Whisper fallback; `wake_engine = "whisper"` is always available as an escape hatch. It only listens while Idle and does not drive the orb's audio level.
  - **Verified end to end**: the KWS → record → transcription → chat path was exercised through the real app against local mock HTTP servers with a virtual PipeWire microphone (KWS detected `HEY_XIRYUU`, the app recorded a follow-up utterance, the mock Gemini STT returned a transcript with `engine=gemini`, and a mock LLM replied in chat). For v0.9, a real app instance (temp DB/config, hidden tray, `wake_engine = "auto"`, custom model active) spawned `wake_custom.py`; a TTS "Hei Xyrion" played into the virtual mic was detected (`KWS detected ["WAKE"]` after ~31 s of listening), transcribed as "Hai Xyrion", and answered by the LLM (temp DB messages 153/154). For **v0.9.1**, the same real-app setup (new binary, `model-fan-final` trained with fan negatives + new scripts/gate) listened **~120 s on the real mic in the silent room with the fan running and produced zero detections/messages** (`app.log`: still listening 120484 ms), then a TTS "Hei Xyrion, apa kabar?" played through the speakers was detected at 44.7 s, transcribed as "Hey Sirion, apa kabar?" (fuzzy phrase matcher accepted it), answered by the LLM (temp DB messages 1/2), and no self-trigger followed Xyrion's TTS reply. Raw fan scores: old `model-v3b-lead1` **0.70/0.69** (fan25/fan60) vs new `model-fan-final` **0.047/0.022**; new gate blocks fan even for the old model (`--test-wav`: raw 0.70/0.69, **0** detections); positives 35/36 at 0.50. **v0.9.2 live repro with the user's real-voice model** (`20261220-131654`, threshold 0.65 patch: temp app, new binary, real mic): wake detected after ~21 s; recording started after the phrase; a separate TTS command "Tampilkan jadwal besok." played while recording was captured as "Tampilkan jadwal besok." (STT, no wake phrase) and **accepted** (recording 3.4 s, `speech=true`), LLM reply in temp DB messages 1/2, no false-trigger toast; fan-only listening before that produced no wake (raw fan 0.99 blocked by gate); temp DB messages 1/2. Before the fix the same flow produced the user's screenshot toasts "Wake diabaikan: terdengar \"Tampilkan jadwal besok.\"" and "Buka YouTube Musik." → model suspended 2 min. Real Gemini STT was separately verified with manual live probes through `baca_file` audio/video transcription (see [Native file reading and vision](#native-file-reading-and-vision-baca_file)); the wake → Gemini path was not re-run live, and Groq live calls were not part of the manual checks. See [Quick start → Speech recognition keys](#2-speech-recognition-keys-optional).
- **Trigger paths**: wake phrase, `xyrion trigger` over the Unix socket (bind it to `Mod+Space` in niri), `xyrion toggle`, the **Mic** button in the compact orb and the Chat composer, `xyrion ask "..."` for text, or typing in the Chat composer. All of these also surface a hidden tray window (except `xyrion ask`, which queues the request and lets the reply speak).
- **Listening**: Xyrion records one utterance from the configured/default input device, drives the orb with the live mic level, starts on speech above the adaptive RMS threshold (noise-floor calibrated; `audio.vad_threshold` is the minimum), stops after `audio.silence_ms` of silence, caps recording at `audio.max_record_ms` (15 s default), and gives up after ~10 s if nobody speaks. Pressing **Enter** (or **Send**) while still listening ends the recording immediately and sends the spoken transcript; **Stop** cancels the recording without sending. Typed text stays in the composer when you press Enter while listening. Leading/trailing silence is trimmed; anything under 0.15 s is ignored.
- **Speech-to-text — cloud primary with local fallback**: `voice.stt_provider` selects the plan: `auto` (default) tries **Gemini Transcribe 1** when a Gemini key is present, then **Groq Whisper** when a Groq key is present, then local `whisper-rs`; `gemini`/`groq` pin one cloud provider (still falling back to local on failure); `local` skips cloud. Cloud failures are logged with API keys redacted, and local Whisper is the safety net, so an outage never breaks voice input. Activity's STT detail shows `engine: gemini|groq|local`, and `XYRION_VOICE_DEBUG=1` logs the engine and timing. Keys resolve from config first, else env: Gemini `GEMINI_API_KEY` or `GOOGLE_API_KEY`; Groq `GROQ_API_KEY`. A 16 kHz mono 16-bit WAV is uploaded; 30 s whole-request / 10 s connect timeouts apply.
  - **Gemini Transcribe 1 (primary, free tier)**: `gemini-transcribe-1` (Google's Dec 2026 speech-to-text model) via `POST {gemini_base_url}/v1beta/interactions` with `x-goog-api-key` and an inline base64 WAV; `language_codes` maps `id`→`id-ID`, `en`→`en-US`, `auto` omits the field; `custom_vocabulary` takes up to 1000 terms; `mode` is omitted (verbatim is the default). Supports up to 93 languages incl. Indonesian, code-switching, and custom vocabulary. Google AI Studio free tier: 30 requests/min, 100k tokens/min, 300 requests/day, no credit card. **Free-tier content is used by Google to improve its products**; the paid tier ($1.25 per 1M audio tokens, ~$0.19/hour) avoids that. If that matters, use Groq and/or local Whisper, or the paid tier.
  - **Groq Whisper (backup)**: `POST {groq_base_url}/audio/transcriptions` (default `https://api.groq.com/openai/v1`) with `Authorization: Bearer` and a hand-built multipart body: `model` (default `whisper-large-v3`; override with `voice.stt_groq_model`), `file=audio.wav`, `response_format=json`, `temperature=0`, optional `language` (`id`/`en`), and optional `prompt` = `voice.stt_initial_prompt` + `Istilah: …` vocabulary (≤900 chars). Groq free tier per its docs (limits may change): 10 requests/min, 100 requests/day, 1.8K audio seconds/hour, 7.2K audio seconds/day. It is the fast backup when Gemini fails/is rate-limited or when no Gemini key is set.
  - **Custom vocabulary & language**: `voice.stt_vocabulary` is an array of terms (in Settings: comma/newline separated; trimmed, case-insensitively de-duplicated, capped at 1000) sent to Gemini `custom_vocabulary` and appended to the Groq prompt — e.g. course codes, campus terms, and lecturer names (`Xyrion`, `UAA009`, `G2-20`, …). `voice.stt_language` `auto` lets cloud providers detect; `id` is recommended for Indonesian and maps to `id-ID` (Gemini) / `id` (Groq); `en` maps to `en-US` / `en`; it also steers the local fallback. `voice.stt_initial_prompt` applies to local Whisper and the Groq prompt (Gemini has no free-text prompt parameter); `stt_vocabulary` is cloud-only and is not added to the local fallback.
  - **Local Whisper (offline fallback)**: `whisper-rs` with a cached model context; `voice.stt_model` (default `ggml-small-q5_1.bin`, ~181 MB) is used when no cloud provider succeeds or `stt_provider = "local"`. `voice.stt_initial_prompt` biases recognition toward Indonesian/English. **Model choice vs speed** (measured on a Ryzen 7 PRO 5850U, 5–15 s utterances): `small` with `stt_language = "id"` ≈ 11–13 s; `base` in auto ≈ 7–10 s but noticeably less accurate; `large-v3-turbo` ≈ 50–96 s on CPU (not viable). `ggml-base-q5_1.bin` (~57 MB, download from [Hugging Face](https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin)) is a faster but less accurate middle ground; `ggml-tiny-q5_1.bin` is fastest but mangles longer Indonesian sentences. Point `voice.stt_model` at whichever model you prefer (absolute or `~/...` path). The legacy wake fallback still prefers `ggml-tiny-q5_1.bin`.
  - **Verification status**: Gemini and Groq request/response handling is covered by 26 unit tests against local mock HTTP servers, plus one end-to-end run through the real app against a local mock Gemini endpoint. **Automated tests never call a real API**; manual live probes verified real Gemini STT on an Indonesian WAV and MP4 through `baca_file` (see [Native file reading and vision](#native-file-reading-and-vision-baca_file)), while the KWS wake→Gemini path remains mock-verified (the v0.9 custom-model wake → STT → LLM → chat path was verified live end-to-end on 2026-12-20; see [Wake word training (in-app)](#wake-word-training-in-app)) and Groq live calls were not part of the manual checks. If a provider rejects a request, the failure is logged (keys redacted) and the app falls back (Groq → local Whisper). See [Quick start → Speech recognition keys](#2-speech-recognition-keys-optional).
- **Interruption**: while speaking, the **Stop** button or `xyrion stop` always cancels the TTS and the current request. A new `trigger`/`toggle`, `ask`, or typed message cuts the speech and starts the new input when `audio.barge_in` is `true` (default); with `barge_in = false`, new input is queued until the current speech finishes. Esc rejects a pending approval modal; it does not stop speech.

### Wake word training (in-app)

**Settings → Voice & wake → Wake word training** (Indonesian: **Latih wake word**) trains a personal wake-word model on your own recordings, entirely on this computer. It exists because KWS alone was measured weak on "Hei Xyrion" (**3/15** TTS clips; **0/7** Piper goreng; standalone "Hei Xyrion" 0; "Xyrion" alone 0), while a model trained on the user's own clips + synthetic voices scored far better — and you can retrain with your own voice and room.

- **Panel.** The card shows the **current personal model** (active/saved chip, phrase, Recall `X/Y`, False positives `F/N`, threshold, trained-at, synthetic samples when known, model file path, and a warning when the selected engine is not `auto`/`custom`) with an inline **Delete model** confirmation; the form (**Wake phrase**, default `Hei Xyrion` or the saved model's phrase; checkbox **Help with synthetic voice samples (online Edge TTS + local Piper)**, on by default; **Start training** / **Retrain**; a four-step **How it works** guide); a live progress card while a run is active (stage, `RECORD n/24` / `RECORD NEGATIVES`, backend instruction, progress bar, **Clips done** `n/24`, **Negative x/25.0 s** counter, **Cancel**); and a result card (Recall, False positives, threshold, trained-at, synthetic count, training time), a failure card with the error + hint, or a cancelled notice. The verification screenshots live in `/tmp/xyrion-v09-shots/` (not committed).
- **Flow.** The UI sends `BackendMsg::WakeTrainStart { phrase, synthetic }` (only when the worker is `Idle`; the backend refuses while a run is active or a turn is in progress, with a toast). The worker spawns the **`xyrion-wake-train`** thread, which:
  1. materialises the embedded helpers (`wake_common.py`, `wake_train.py`, `wake_custom.py`) into `~/.local/share/xyrion/tools/`, checks the wake venv, and — if missing — tries to install `onnxruntime` into it and download the two feature models (~2.4 MB, best effort);
  2. creates a session directory `~/.local/share/xyrion/wake-training/<YYYYMMDD-HHMMSS>/` with `pos/`, `neg/` and `noise/`, waits ~0.4 s for the wake listener to drop the mic, then records **36 positive clips × 2.0 s**: **24 near the laptop** (`pos/pos_01.wav` … `pos_24.wav`) followed by **12 at your usual calling distance / standing** (`pos_25.wav` … `pos_36.wav`); the UI instruction switches at clip 25 ("JAUH: berdiri di posisi biasa memanggil …") with an ~0.9 s gap so you say the phrase once per prompt. Then **25 s of negatives** as **5 × 5 s** chunks: the **first 10 s are silent** (room/fan only; also copied to `noise/room_01.wav` + `room_02.wav` as pure room/fan recordings) and the **last 15 s are normal speech in your own voice** (count 1–10 / read a sentence; do not say the wake phrase). The UI/recording messages switch at 10 s; all five chunks stay in `neg/neg_01..05.wav`. Recording uses a fixed-length cpal capture (`voice::record_training_clip`: configured/default input, mono 16 kHz, padded/truncated to the exact length) instead of the VAD, and writes mono 16-bit PCM WAVs. If all 36 positive clips are silent (below the RMS floor), or the negatives have no signal at all (RMS < 0.0003 — muted mic), training fails before the trainer runs. (Default `synthetic` is **off**; the checkbox is optional.)
  3. runs `scripts/wake_train.py --session-dir … --out-dir …/models/wake-custom --feature-dir …/models/wake-oww --phrase … --synthetic auto|off [--edge-tts …] [--piper …] [--piper-model …]…` as a subprocess (`PYTHONUNBUFFERED=1`), streaming `PROGRESS <0-100> <message>` lines into the progress card and reading `out-dir/metrics.json` at the end (`RESULT <json>` is printed for CLI/test use). `ERROR <message>` or a non-zero exit becomes the failure card; **Cancel** (`WakeTrainCancel`) sets the thread's cancel flag, stops recording or kills the trainer subprocess, and leaves the previous model in place.
  4. on success writes `models/wake-custom/model.json` + `metrics.json`, updates `SharedState.wake_train` (result + model info), **syncs `audio.wake_phrase` to the trained phrase** and saves `config.toml` only when it changed; the Settings draft mirrors the new phrase (so the form is not dirty); it toasts, adds an Activity entry, and the next wake uses the new model. While training is active, `StartListening`/`UserText` are refused with a toast and Delete is disabled; retrain or delete after the run.
- **What the trainer does** (`scripts/wake_train.py` + `scripts/wake_common.py`): accepts any PCM WAV (downmixed/resampled to 16 kHz); extracts openWakeWord v0.5.1 features (`melspectrogram.onnx` → 32-bin mel; `embedding_model.onnx` → 96-dim embedding every 80 ms; 16-frame = 1.28 s window ≈ last 2 s of audio) with `streaming_windows` matching the runtime, and builds runtime-aligned windows. **v0.9.3 real-voice-first trainer:** user clips are split with a **stratified holdout** spread across the recording order (5 positives / 1–2 negatives; not last-N, which had put only quiet/far clips in the holdout); user positives are augmented with gain/noise/±shift and **far-field variants** (`far0.35` = 0.35× + room noise, `far0.5`, `far0.35quiet`); user negatives are augmented with gain 0.6/0.8/1.3, noise, shift and `fanmix` (clip + noise from `noise/` at 12 dB SNR) and get **4× the weight** of synthetic negatives. The silent ambient chunks in `session/noise/*.wav` (or `--noise-wav`) are used as **pure-noise negatives** (6× synthetic weight, full-context stride-1) and as the contiguous noise source mixed into synthetic clips (only when synthetic is enabled). Threshold candidates 0.30–0.90 are evaluated on held-out positives and **all original + augmented user negatives + noise negatives**; feasible = recall ≥ 0.8 and zero FP, preferring a **≥0.12 margin** above the strongest negative (fallback modes recorded in `metrics.json`). **Adaptive gate:** the trainer scores the noise clips (raw, same streaming eval) and a conservative **augmented/tiled fan check** (`fan_raw_max_aug`: gains 1.0/1.5/2.0/2.2× per clip and 30 s tiled forward/reverse streams); `noise_gate` is set to `false` only when noise clips exist **and** `fan_raw_max_aug ≤ threshold − 0.20` **and** `fan_raw_max_aug ≤ 0.30` — otherwise `true` (old models without the field also default to `true`). It writes `noise_gate`, `fan_raw_max`, `fan_raw_max_aug` into `model.json` + metrics. L2 logistic regression (`C = 0.1`) is solved in pure numpy (Newton/IRLS for small sets, identical-objective L-BFGS for N ≥ 1000, deterministic — no sklearn/torch/TFLite). With synthetic on (optional; **off by default**) it calls Edge TTS (4 voices; 14 pos + 56 neg incl. background phrases) + Piper (10 pos + 22 neg), up to 10 workers, 15 s/call, 90 s budget; failures are skipped, never fatal. `--synthetic off` was broken in the interim c4a3b26 trainer (unbound `synth_neg_window_weight` / wrong noise weight); v0.9.3 fixes it and it is the default path.
- **Setup & requirements.** `./scripts/setup-wake-kws.sh` (or `./install.sh`) creates the wake venv with `sherpa-onnx` + `numpy` + `onnxruntime`, installs the openWakeWord feature models, and creates `models/wake-custom/` + `wake-training/`. Training needs that venv; `edge-tts` + `ffmpeg` (online synthetic samples) and `piper` + voice models (local synthetic samples) are optional — without them training still runs from user recordings only. `./install.sh --no-wake-kws` skips the whole stack, so wake falls back to Whisper and the trainer reports the missing venv until you run the setup script.
- **Model & data.** `models/wake-custom/model.json` (~126 KB) is self-contained: `version`, `phrase`, `trained_at`, `threshold`, `window_frames` 16, `feature_dim` 96, `standardization {mean, std}`, `weights` (1536 floats), `bias`, `metrics`, `synthetic {pos, neg}`. `metrics.json` holds the full evaluation (held-out/train scores, threshold scan, margins, per-clip scores, synthetic/feature/fit timings). Training recordings stay under `wake-training/<session>/` — about 2.3 MB per 24+25 s session — until **Delete model** or manual removal. Feature models live in `models/wake-oww/` (1.1 MB + 1.3 MB). The helpers are embedded in the binary (`include_str!`) and rewritten to `tools/` when their source changes.
- **Runtime & engine selection.** `wake_custom.py` loads `model.json` + the feature models, prints `READY`, reads the same `u32le length + i16le mono 16 kHz` frames as `wake_kws.py` (`0` = reset, ≤1.6 MB even, EOF exits 0, malformed exits 2), streams 80 ms chunks through the same feature pipeline, **skips the first 24 chunks (~2.0 s)** (those padded windows false-triggered on known negatives), scores each later 16-frame window with `sigmoid((x−mean)/std·w + bias)`, prints `DETECTED WAKE` on a hit (then resets + ~0.8 s cooldown), and accepts `--threshold` (default: the model's saved threshold) and `--test-wav FILE…` (`WAV <path> <count> WAKE,…` + `SCORE <max>`). **v0.9.1:** before emitting a detection it applies an **energy/noise gate**: noise floor = p20 + median of the 24 warm-up chunk RMS values; the trailing 2.0 s window RMS must indicate speech-like energy (quiet room: ≥0.045 & ≥1.5×p20; audible stationary fan/room 0.020–0.060: ≥0.060 or ≥0.045 & ≥2.5×p20; already-loud warm-up: ≥0.045 & ≥1.5×p20). This blocks stationary fan noise even when the raw model score is high; raw scores/`SCORE` are unchanged and `--test-wav` detection counts include the gate. In the Rust wake loop, after any wake/turn the helper is released and wake re-arms only after a **1.8 s cooldown**; a wake-origin transcript that does not match the wake phrase is dropped before chat/LLM/TTS (`handle_false_wake`, toast + Activity); 2 false triggers in 90 s set `wake_custom_suppressed_until` (+120 s, auto falls back to KWS/Whisper) and 3 set `wake_paused_until` (+60 s); both reset on retrain/delete/save-settings. `auto` tries the custom model first; if the helper cannot start or dies, Xyrion warns once, falls back to KWS/Whisper for that session, and retries the custom model when `model.json` changes (mtime), so a retrain takes effect without restarting the app. **v0.9.3:** `wake_custom.py` reads `noise_gate` from `model.json` (old models default `true`; `--threshold` lower than the model threshold forces the gate on) and passes it to `WakeDetector`; `--test-wav` counts include the gate (`SCORE` stays raw). A transient custom-helper failure now sets a 30 s retry deadline in `wake_loop` (instead of leaving KWS/Whisper active until `model.json` changes), so a crashed/momentarily unavailable helper recovers automatically.
- **Privacy.** Recordings and the trained model never leave the machine; training runs on local CPU with local `numpy`/`onnxruntime`. The optional synthetic-sample step is the only network use: **online Edge TTS receives only the synthetic phrase/sentence text, never your recordings**; Piper runs locally; any TTS failure is skipped. Unchecking the checkbox (or `--synthetic off`) means no TTS at all. **Delete model** removes `models/wake-custom/` and the local `wake-training/` recordings together. Training sends nothing to the LLM or cloud STT.
- **Measured (honest scope, 2026-12-20).** Evidence lives in `/tmp/xyrion-v09-shots/` and `/tmp/xyrion-v091-shots/` (fan captures, new-trainer report/eval, temp-app log, temp wake DB; not committed):

  | Experiment | Setup | Result |
  |---|---|---|
  | KWS only (old default) | `sherpa-onnx` KWS, threshold 0.15, 15 TTS clips (Piper news + indo_goreng) | **3/15** detected; **0/7** goreng; standalone "Hei Xyrion" 0; "Xyrion" alone 0; thresholds 0.10/0.08 gave the same detections |
  | Trainer v3, synthetic auto | TTS dataset 6 voices + 2 unseen voices (jenny, brian); 24 pos / 5 neg; threshold 0.55 | held-out **5/5**; all-user-neg FP **0/5**; runtime **pos 44/47 (93.6%)**, **neg FP 3/64** (all three the same unseen sentence `neg_4`, in 3 voices); wall 74.9 s (synthetic 41.9 + features 22.9 + fit 9.6) |
  | Trainer v3, synthetic off | same session, `--synthetic off`, threshold 0.90 best-effort | held-out 5/5, but all-user-neg FP **1/5** and runtime **FP 20/64** (pos 45/47) — much weaker; not recommended without multi-voice user negatives |
  | Live in-app run | real app; TTS clips played into a virtual PipeWire source (the agent cannot speak into the real mic); 24 pos (TTS news repeated) + 25 s neg; synthetic **22 pos / 44 neg**; 77.5 s training (~3 min total); threshold **0.85** | held-out **5/5**; all-user-neg FP **0/5**; runtime TTS 6 voices at 0.85: **pos 31/35**, **FP 1/48** (`neg_guy_4`) |
  | End-to-end runtime | real app (temp DB/config, hidden tray, `wake_engine = "auto"`, custom model active); `wake_custom.py` spawned; TTS "Hei Xyrion" into the virtual mic | `KWS detected ["WAKE"]` after ~31 s → STT "Hai Xyrion" → LLM reply (temp DB messages 153/154) |

  | v0.9.1 fan repro (new trainer/gate) | session `pos` = 24 TTS clips (6 voices × Hei/Hai/Hey/embedded), `neg` = `fan60_00..04` (5×5 s real fan); `--synthetic auto`; `model-fan-final` threshold 0.50 (margin mode; training 112.9 s = synthetic 68.2 + features 37.0 + fit 5.0; 10/100 TTS calls skipped under load) | fan raw scores **0.019–0.047** (fan25 0.047, fan60 0.022, unseen fan60_05..11 0.015–0.032 vs old model 0.216–0.705) → **0 detections on every fan file**; TTS positives **35/36** (only miss: Piper goreng standalone "Xyrion" 0.13); background phrases at 0.50: 10/54 (at 0.70–0.80 ≈0/54 while 35 positives stay 35/36); ordinary negatives 4/24 at 0.50, 0 at ≥0.60; `--synthetic off`: 18.5 s, held-out 5/5, all-neg 0/5, threshold 0.90, margin +0.03 |
  | v0.9.1 live real-app (temp DB) | new binary + new helper/gate on the **real mic/fan**, `model-fan-final`, hidden temp app; then TTS "Hei Xyrion, apa kabar?" through speakers | **~120 s fan-only: 0 detections, 0 messages** (`KWS still listening (120484ms)`); TTS loop → detected at 44.7 s → STT "Hey Sirion, apa kabar?" → phrase verification accepted → LLM reply (temp DB messages 1/2); no self-trigger after the TTS reply; cooldown + re-arm observed |

  CPU cost of the custom runtime: ~141 ms CPU per audio-second single-threaded (30 s audio ≈ 4.2 s CPU; an 80 ms chunk ≈ 10–15 ms wall under load, real-time factor ~0.15–0.2); the first possible detection is ~2.0 s after stream start/reset. Training on the 16-core test box (shared load) takes ~60–75 s with synthetic (synthetic ~35–43 s, features ~19–23 s, fit ~7–10 s) and ~12–15 s with synthetic off.
- **Caveats (read before trusting it).**
  - **False triggers on fan/room noise are real; safeguards + adaptive gate, and the latest user model is from an interim trainer.** Timeline: (1) a TTS demo model false-triggered on background audio (11:15; message 153 cleaned; demo model removed); (2) the user's first real-voice model (13:19, t=0.65) false-triggered on fan noise in a silent room (messages 154–173 cleaned; model deleted) — its raw fan score was 0.993/0.997; (3) the 15:18 model (t=0.60, synthetic 22/78) was produced by an **interim trainer snapshot accidentally shipped in v0.9.2** (biased last-N holdout + broken `--synthetic off`); its raw fan score is lower (0.277) but held-out recall was only 2/5 (quiet/far clips ended up in the holdout). **v0.9.3 fixes the trainer and changes the recording flow** (24 near + 12 far, 10 s silent fan + 15 s talking negatives, synthetic off default, stratified holdout, far augmentation, ambient noise negatives, adaptive gate). On simulated 36-clip sessions from the user's real recordings with fan captures: 15:15 session → threshold 0.80, held-out **5/5**, all pos **36/36** (incl. 12/12 far-sim), neg FP **0/5**, `noise_gate=false` (fan-aug max 0.277), full fan raw **0.641/0.429** (0 detections even without gate); the older 15:09/13:16 sessions have fan-aug 0.406/0.483 → gate stays **on** (fan-safe; quiet/far calls then risk being gated) and are not recommended as training data. **No real standing/far-field recordings from the user exist yet** — far results are attenuation simulations; the user should retrain with the new flow (standing 12×) and the fan running silently during the first 10 s of negatives.
  - Accuracy has **not** been validated with real user voices in a full field test: real-mic data here is the fan/room captures, TTS through speakers, and the user's 24-clip training sessions (evaluated offline); real **standing/far** recordings have not been collected yet (far-field numbers are attenuation simulations). No long continuous audio / multi-speaker field study.
  - Unknown ordinary negative sentences can still false-trigger; real-voice negatives (the 15 s talking part) matter more than synthetic ones now that synthetic is off by default. Record the talking negatives in your normal voice and add TV/music if you usually have it. `noise_gate=false` is only safe when the trainer's conservative fan check passes (`fan_raw_max_aug ≤ 0.30` and `≤ threshold − 0.20`); if it does not pass, the gate stays on and far/quiet calls may need a retrain with louder fan segments.
  - "Xyrion" alone is riskier than "Hei Xyrion" (Piper `pos_5` scored 0.09 in the trainer eval; the embedded phrase on a brand-new voice can be weak — `brian` 5/6, embedded 0.42).
  - Training is cheap on CPU but deliberately small: 24×2 s positives + 25 s negatives, 16-frame logistic regression over openWakeWord features. Full openWakeWord/LiveKit-style training needs a GPU and is **not** in-app; real-mic data collected so far is limited to fan/room captures and TTS-through-speaker tests, not a labelled user-voice field set.
  - If the wake venv, `onnxruntime`, or the feature models are missing, training fails with an actionable message and the app keeps using KWS/Whisper; `wake_engine = "auto"` falls back automatically whenever the custom model cannot load.

### Text-to-speech and voices

- **Three providers, one voice-id syntax**: `google:auto` / `google:<lang>` (free online Google Translate TTS: `google:auto` follows the reply language, `google:id-ID` pins Indonesian, `google:en-US` pins English), `piper:<name>` (local Piper `.onnx` voice under `~/.local/share/xyrion/models/piper/`, or a path/absolute `.onnx` file), and `edge:<voice>` (online Microsoft Edge TTS voice, e.g. `edge:id-ID-ArdiNeural`). `voice.default_voice` selects the default (out of the box **`google:auto`**); if it is empty, the legacy `voice.tts_model` Piper path is used. Set `default_voice = "piper:id_ID-news_tts-medium"` for fully local TTS.
- **Per-language voices**: `voice.language_voices` maps a language code to a voice id (e.g. `en = "piper:en_US-lessac-medium"`). Resolution for a reply with language `lang` (the `lang` field of the structured final answer, falling back to the default): full lowercased tag (`id-id`) → two-letter prefix (`id`) → `"*"` → `default_voice`. This makes bilingual answers switch voices automatically when the model reports the language.
- **Google Translate TTS (online, default)**: free, no API key and no signup; one female Indonesian voice (`id`), English (`en-US`), and any Google Translate `tl` language via an explicit `google:<lang>` id. The public endpoint accepts at most 200 characters per request (201 → HTTP 400), so text is split into chunks ≤180 chars at sentence/word boundaries (UTF-8 safe, punctuation kept, short sentences packed). Each chunk is fetched (MP3, 24 kHz mono) and decoded with `ffmpeg`, and playback starts **as soon as the first chunk is ready** while later chunks download/decode in the background and are appended to the same cpal stream — no gaps or restarts. Measured on this machine: warm first-audio-ready ~0.65–0.9 s (playback start ~0.77–1.1 s), cold process ~1.6–2.0 s; a 322-char reply (3 chunks, ~26 s audio) starts at ~0.83–1.06 s and plays continuously. Timeouts: 4 s connect, 8 s per request, 10 s fetch deadline, 15 s ffmpeg decode; Stop cancels within ~25–130 ms. Requires internet + `ffmpeg`. If the **first** chunk fails, nothing was spoken and the fallback chain runs; a later-chunk failure ends playback gracefully (logs `tts-google-failed`) rather than re-speaking the reply. The endpoint is unofficial, so it can rate-limit/refuse requests — that is exactly why the fallback chain exists. **The spoken text is sent to Google.**
- **Edge TTS (online, fallback / optional)**: voices such as `edge:id-ID-GadisNeural` (Indonesian female), `edge:id-ID-ArdiNeural` (Indonesian male), and many other languages (en-US Aria/Guy, en-GB Sonia, ja-JP Nanami, zh-CN Xiaoxiao, ko-KR SunHi, ms-MY Yasmin, fr-FR Denise, de-DE Katja, es-ES Elvira, ru-RU Svetlana, pt-BR Francisca, hi-IN Swara, th-TH Premwadee, vi-VN HoaiMy, ar-SA Zariyah, tr-TR Emel). Used when `default_voice` is `edge:*`, or as the second link in the Google fallback chain (curated voice by spoken language: `id` → `edge:id-ID-ArdiNeural`, `en` → `edge:en-US-AriaNeural`, else first matching `EDGE_VOICES` entry). Requires the `edge-tts` CLI (found via `voice.edge_binary`, default `edge-tts`) and `ffmpeg` to decode the MP3. **Latency:** the CLI spends ~1.5 s importing Python before synthesis (~0.5–0.9 s); Xyrion prewarms a persistent Python helper (`edge_tts.Communicate`) at app start / settings change whenever an Edge voice is configured **or Google is configured as default** (so the fallback is warm), and falls back to the CLI if the helper cannot start. **Reliability:** the unofficial Edge service occasionally refuses requests (`ConnectionClosedBeforeAudio` / rate limiting / temporary voice outage — observed repeatedly during development). The helper retries twice (10 s per attempt, 0.6 s backoff) and stays warm; when the service still fails, Xyrion skips the redundant CLI and falls through to local Piper. All edge errors are logged to `~/.local/share/xyrion/logs/tool-errors.log` (`tts-edge-failed`). **The spoken text is sent to Microsoft.** `install.sh` installs `edge-tts` best-effort.
- **Piper (local)**: run as a sidecar — text on stdin, temporary WAV out — and played through `cpal`, with `pw-play` / `paplay` / `aplay` as fallbacks. `voice.tts_speed` (multiplier, mapped to Piper's `--length_scale`) and `voice.volume` (0–2) apply. Synthesis is cancellable mid-run and cleans up temp files. No audio leaves the machine. Used directly when `default_voice` is `piper:*`, and as the final fallback for Google/Edge failures: on success Xyrion shows a non-error toast *"TTS online gagal; beralih ke suara lokal Piper"*; a combined error is logged as `tts-fallback-failed` and a red **TTS gagal** toast appears only if both online providers **and** Piper fail.
- **Built-in / downloadable Piper voices**: the installer preinstalls two Indonesian voices — `id_ID-news_tts-medium` (News TTS, female) and `indo_goreng` (Indo Goreng, male; community model from `psilab/piper-tts-finetune`) — plus the voice catalogs `en_US-lessac-medium` and `en_US-amy-medium` are listed as downloadable. **Settings → Voice** lists local voices (any extra `*.onnx` files in `~/.local/share/xyrion/models/piper/` are discovered and shown as installed too) and offers a **Download** button for catalogued Piper voices (fetched from Hugging Face with progress/error toasts). Voice files are `.onnx` + matching `.onnx.json`.
- **Structured speech vs display**: the model is asked to return JSON with `speech` (1–4 short speakable sentences, no Markdown/symbols/URLs/code) and `display` (full Markdown for the chat). TTS speaks `speech`; the chat shows `display`. When a model ignores the format, the raw reply is shown and `sanitize_for_tts` turns it into speakable text: fenced code blocks become "Kode sudah ditampilkan di layar.", tables become "Tabel sudah ditampilkan di layar.", links keep their label, images keep alt text, and Markdown/HTML/emoji/symbols (`&`, `%`, `→`, `≈`, `±`, `×`, `°`, `#`) are replaced with spoken Indonesian equivalents.
- **Spoken replies**: enabled by `voice.enabled` (default `true`). Both voice and typed turns speak the reply when enabled; turn voice mode off for silent text-only operation. Replies are prompted to be short and speakable, with details kept in the chat.
- **Interruption and errors**: Stop/barge-in rules are the same as above. TTS failures are shown as an Activity error + toast only if every provider in the chain failed (Google → Edge → Piper; or Edge → Piper); they never crash the turn, and the text reply is still delivered. Failures are also logged to `~/.local/share/xyrion/logs/tool-errors.log` (`tts-google-failed`, `tts-edge-failed`, `tts-fallback-failed`, `tts`).

### Rich chat, thinking preview, and artifact windows

- **Markdown rendering** for assistant messages: headings, paragraphs with bold/italic/strikethrough/inline code, clickable `http(s)` links (opened with `xdg-open`), blockquotes, nested bullet/numbered/task lists, horizontal rules, GFM tables (styled header, wrapped cells, horizontal scroll), and fenced code blocks with a language label, syntax highlighting (syntect via `egui_extras`), a **Copy** / **Copied!** button, selectable text, horizontal scroll, and collapse for very long blocks (>30 lines, showing 20 with Show all). User messages stay plain text. Content is selectable and wraps inside bubbles. Inline images (`![alt](source)`) are loaded in the background and render fit-to-column (max height 420, rounded): local absolute/`~/...` paths, workspace-relative paths, and `http(s)` URLs work; a click opens the media window; failures show a clickable `[image: alt]` error chip. See [Media preview](#media-preview). **v0.9.3 layout hardening:** each message row is pinned to the chat viewport width, user bubbles cap at 70% of the row / 600 px with an 8 px right margin, markdown keeps normal word wrapping (epaint emergency-breaks over-long URLs/paths/inline code; wide tables/code blocks scroll horizontally inside their bubble), and the collapsed tool-step summary header is truncated — so a long answer can no longer widen the transcript and push right-aligned user prompts past the window edge.
- **Mermaid diagrams**: fenced ```` ```mermaid ```` blocks are rendered natively with `mermaid-rs-renderer` → SVG → `resvg` rasterization → cached texture, shown fit-to-width with a collapsible **Source** block. If parsing/rendering fails, the original code block is shown as a fallback instead of an error.
- **Thinking preview** (streaming reasoning): when the provider streams `reasoning_content` / `reasoning` deltas, they appear live in a collapsible panel while the model is thinking, with elapsed time. When the final answer arrives, the live panel auto-collapses and the assistant message keeps a collapsed **Thinking** section you can expand. Thinking is kept **in memory only** — it is not written to SQLite, so restored sessions show only the final replies. Non-reasoning models simply show no thinking section.
- **Artifact windows**: the AI tool `tampilkan(title, content?, format?, paths?)` (and `"show": true` in the structured final answer, which opens the `display` Markdown) opens a separate OS window beside the chat — multiple artifact windows can be open simultaneously. **Markdown** artifacts (raw Markdown/text/diagram content) render the same Markdown/table/code/Mermaid view in a **fixed 700×420 logical** window (so tiling compositors treat them as floating); **media** artifacts (file-backed image/audio/video/PDF/Office/text/CSV/JSON/gallery) render the richer viewer in a **resizable 900×640** window (min 520×380) — see [Media preview](#media-preview). Each has a custom title bar (drag to move, ✕ or Esc to close); Markdown artifacts have a scroll area, media artifacts fill the available area. On niri, a background helper claims the new window: text artifacts open floating, while resizable media windows are first moved into the floating layout (`niri msg action move-window-to-floating --id`) and restored to their intended 900×640 size (`set-window-width`/`set-window-height`); then it picks a random free position (2×2 grid slots with jitter on a 1536×864 desktop) that avoids other artifact windows — and the compact orb when a slot allows it; with four 700×420 windows on a 1536×864 screen the compact orb may be covered, but artifacts never overlap each other — and moves the window there via `niri msg action move-floating-window`. On other compositors it falls back to the compositor's default floating placement. `format` is `auto` (default) | `markdown` | `mermaid` | `image` | `audio` | `video` | `pdf` | `office` / `document` | `text` | `csv` | `json` | `gallery`; raw `content` without a file path stays Markdown (`mermaid` content is wrapped in a fenced block). Files dropped onto an artifact (or the main window) open a preview/gallery. Artifacts also work from compact mode. Up to 50 artifacts are retained in memory for the session; closing a media window drops its session/players (reaped within ~2 s) and all players stop when the app exits.

### Media preview

- **Entry points.** `tampilkan(title, content?, format?, paths?)` opens a preview window for local files or `http(s)` URLs; files dropped onto the main window or an artifact window open the same way (no LLM turn is needed for a drop — the UI sends `BackendMsg::OpenMedia`); and Markdown images `![alt](source)` render inline in chat and Markdown artifacts, with a click opening the full media window.
- **`tampilkan` arguments.** `content` can be one path/URL (absolute, `~/...`, workspace-relative, or `http(s)`) or several paths/URLs one per line; `paths` (alias `files`) takes an array for a gallery or when `content` is empty or just a description. `format` defaults to `auto`, which classifies a source by its **file content / magic bytes**, not its extension: a WebP saved as `wallpaper.jpg` previews (and is labeled) as WebP. Raw text/Markdown stays a Markdown artifact; `format: "markdown"` forces Markdown and `format: "mermaid"` wraps the diagram. Missing files and blocked paths return a `Tampilkan gagal: ...` error to the model (also logged to `tool-errors.log`), and the prompt tells it not to claim the content was shown. A file that passes planning but cannot be decoded (unsupported or corrupt) opens the window and shows the viewer's error card with **Open**. A title omitted on a media call defaults to the first file's name/stem; explicit titles are capped at 120 chars.
- **Inline chat images.** Write `![alt](/absolute/path.png)`, `![alt](~/Pictures/photo.jpg)`, a path relative to the workspace root, or an `https://…` URL in `display` (or a Markdown artifact). Images render fit-to-column (max height 420 px, decoded at up to 1600 px on the long side, rounded, alt/title on hover); clicking one opens it in a resizable media window via `BackendMsg::OpenMedia`. Load failures show a small `[image: alt]` error chip — click it to retry — and empty sources fall back to the classic placeholder. Inline images use the same sensitive-path guard and remote cache as the viewer; `show: true` artifacts also render inline images.
- **Viewer controls.** The header shows a kind badge, gallery counter, title, format/size/dimensions/duration/pages (and an `Extension .jpg, but the content is WebP` warning when the extension lies), plus **Copy** (path/URL), **Open** (external app; `mpv --force-window=yes -- <path>` for video), and **Fullscreen** (`F11` toggles fullscreen from the keyboard too). Images, animated GIF/WebP, and PDF add **Fit**, **100%**, **+/−**, **Rotate**, and **Reset**: wheel zooms around the cursor, drag pans, double-click toggles fit/actual, and `+`/`-`/`0`/`R` work from the keyboard (shortcuts are ignored while a widget has focus). Audio uses Space to play/pause and Left/Right for ±5 s; video uses Space and Left/Right (±5 s) when standalone; PDF uses PageUp/PageDown (plus arrows when standalone); in a gallery Left/Right switch items. Errors render as a card with readable text and **Open** / **Open in mpv**; PDF page renders also offer **Retry**. A gallery adds a bottom strip with **Prev/Next**, `<n> / <total>`, and thumbnails for images/videos (kind glyphs otherwise); switching items or closing the window stops the previous player.
- **Asynchronous & cached.** Probing, decoding, remote downloads, PDF rasterization, audio decode, Office extraction, and thumbnails run on short-lived background threads; the UI polls an `mpsc` channel and repaints, showing spinners while loading. Decoded images (LRU, 12 entries / 192 MB), PDF pages (8 / 128 MB), thumbnails (24 / 24 MB), audio, Office, and text previews are cached per source. Audio (cpal) and video (libmpv) players are created lazily on the UI thread; a session that has not been drawn for 2 s is treated as closed and its players are dropped, and all players stop when the app exits. `XYRION_MEDIA_SILENT=1` makes media playback silent (video uses `ao=null`, audio defaults to zero gain) for tests/CI.

| Kind | Formats & behavior | Limits, fallbacks & runtime needs |
|---|---|---|
| **Image** | JPEG, PNG, WebP, GIF, BMP, TIFF, ICO natively (`image` crate); SVG rasterized with `resvg`; AVIF, HEIC, and other formats via ImageMagick (`magick`/`convert`) or `ffmpeg`. Animated GIF/WebP play with their frame delays; EXIF orientation is applied for JPEG/TIFF/WebP. | ≤96 MB; longest decoded side ≤4096 px (4K wallpapers fit; inline images decode at 1600 px); animations ≤240 frames and ≤64 Mpx total (extra frames dropped); canvas ≤40 MP; APNG and multi-page TIFF show the first frame; missing ImageMagick/ffmpeg gives a clear error + **Open**. |
| **Audio** | MP3, WAV, OGG/OPUS, FLAC, M4A/AAC, AIFF, WMA, AMR… via `ffprobe` + `ffmpeg`; title/artist metadata; waveform (up to 1000 normalized bins); inline `cpal` player with play/pause, click/drag seek, time, volume slider. | Input ≤256 MB; decoded ≤10 min at 48 kHz stereo (~230 MB PCM); audio over 10 min is not decoded — the error card offers **Open** in an external player; starts paused, volume 0.8; needs `ffmpeg` + `ffprobe`; a missing output device shows an inline error (use the header **Open**). |
| **Video** | Embedded playback via libmpv's **software render** API (`MPV_RENDER_API_TYPE_SW`, tested with mpv/libmpv 0.42), dlopen'd at runtime (no build-time link dependency); `ffprobe` metadata; poster via `ffmpeg` or `ffmpegthumbnailer`; play/pause, seek slider, time, volume; starts paused at t=0 showing the first frame. | Render target capped at 1280×720; CPU-only and CPU-heavy (~30 fps class at 720p on a typical desktop CPU; 360p is much lighter); OSD and auto-subtitles disabled; needs `libmpv.so.2`/`libmpv.so` (override with `XYRION_LIBMPV_PATH`); if libmpv is missing/fails or the file is corrupt or audio-only, a fallback card opens `mpv --force-window=yes -- <path>` (or `xdg-open`); use external mpv for 4K/60 fps. |
| **PDF** | `pdfinfo` for pages/title/encryption; `pdftoppm` (or `pdftocairo` fallback) rasterizes one page on demand; Prev/Next, page counter, zoom/fit/rotate, per-page LRU cache. | Needs `poppler-utils`; target page width clamped 400–2400 px, height ≤8000 px and ≤24 MP; encrypted or corrupt PDFs give an actionable error → **Open**; one page at a time (no text selection/search). |
| **Office** | DOCX, XLSX, PPTX, ODT, ODS, ODP, DOC, XLS, PPT, RTF detected from container magic. If `soffice`/`libreoffice` is installed, the document is converted headlessly to PDF (cached under `media-cache/office/`) and shown in the PDF viewer; otherwise an embedded **Python 3 stdlib** extractor renders DOCX headings/lists/tables, XLSX sheets/tables, PPTX slides/bullets, and basic ODT/ODS/ODP/RTF text as Markdown with a banner note. | **LibreOffice is not installed on this machine**, so the Python fallback is the active path: layout, images, and formatting are lost; caps 150 000 chars, 500 table rows, 60 columns, 300 slides. Legacy `.doc`/`.xls`/`.ppt` need LibreOffice — otherwise an actionable error → **Open** in an external app. Encrypted/corrupt documents are refused; the fallback needs `python3`. |
| **Text, Markdown, CSV/TSV, JSON, code** | Markdown rendered (with inline images); code and pretty-printed JSON rendered as highlighted fenced blocks (JSON object keys appear alphabetically; invalid/oversized JSON falls back to plain text); CSV/TSV parsed quote-aware with delimiter sniffing (comma, semicolon, TAB, or pipe) into a sticky-header grid with horizontal/vertical scroll; plain text in selectable monospace. | Reads ≤8 MB; 10 000 lines / 1.5M chars for text/code/Markdown; CSV ≤500 rows × 60 columns (row/column counts, delimiter, and a `truncated` flag appear in the info chips); pretty JSON ≤2M chars; the viewer additionally clips text at 400 000 chars (plain text also at 4 000 lines); binary/NUL/invalid UTF-8 rejected; no editing. |
| **Gallery** | `paths` array, multiple source lines, or `format: "gallery"`; mixed kinds; bottom strip with thumbnails, Prev/Next, `<n> / <total>`; Left/Right; each item keeps its viewer state; switching stops the old player. | Current item loads at a time; thumbnails for images/videos only; no slideshow auto-advance; the whole gallery is one in-memory artifact (last 50 artifacts retained). |

- **Remote files, cache, and privacy.** Only `http(s)` URLs are fetched (no other schemes); each remote download is capped per kind — image 96 MB, audio 256 MB, video 2 GB, PDF 256 MB, Office 160 MB, text 8 MB, unknown 256 MB — and stored under `~/.local/share/xyrion/media-cache/` (120 s timeout; 900 s for video). Cache files are evicted oldest-first once the directory exceeds 768 MB. Local previews are display-only; local paths pass the same sensitive-path guard as the file tools (`workspace.sensitive_paths`, the config dir, and the DB/logs/backups/skills-history under the data dir, with lexical + canonical symlink checks), and blocked files return `Preview blocked: ...`. The Office fallback runs the document through local `python3`; video stays in local libmpv; previews add no telemetry. Remote fetches happen on demand when you preview a URL (on the loader thread), never speculatively in the background.
- **Runtime tools & environment.** Preview degrades gracefully when optional tools are missing: `ffmpeg`/`ffprobe` (audio decode, video metadata/posters, Google/Edge TTS), `poppler-utils` (`pdfinfo`, `pdftoppm`/`pdftocairo`), `mpv`/`libmpv` (embedded video; `mpv` also the external fallback), `python3` (Office fallback; skills), ImageMagick `magick`/`convert` (AVIF/HEIC fallback), and `xdg-open`. Overrides: `XYRION_FFMPEG`/`XYRION_FFPROBE` (audio-pipeline binary paths), `XYRION_LIBMPV_PATH`, and `XYRION_MEDIA_SILENT=1` (silent test mode). `install.sh` installs `ffmpeg` best-effort; the rest are system packages.

### Native file reading and vision (`baca_file`)

`baca_file` is how the **model** reads a local file; `tampilkan` (above) stays the tool for **showing** a file to you in a viewer window. `baca_file` detects the real format from the file content (magic bytes), not only from the extension, and turns the file into model-facing text plus — when the active LLM profile has `vision = true` — image attachments for the vision model. It adds **no config keys**; the limits below are fixed defaults.

- **Arguments.** `baca_file(path)` reads one file or lists a folder (sorted, up to 300 entries shown). `baca_file(paths=[...])` reads several files at once — up to **6 paths** per call; `path` and `paths` can be combined and duplicate paths are dropped. Relative paths resolve against `workspace.root`, `~` works, and every path passes the same sensitive-path guard as the other file tools. Output has a budget of **220,000 characters per call** (per-file caps apply too, see the table); when the call's total budget is reached, later files are truncated with a note telling the model to read them separately (small trailing notes can push the final text slightly over the budget). If one file in a multi-path call fails, the other files still succeed and the error appears under that file's heading.
- **Permissions.** `baca_file` uses the `file_read` category (default **Auto**). The profile's `vision` flag only controls whether images and scanned PDF pages are attached to the model; it does not change whether the file may be read.
- **Output layout.** Each file is a section `## <path>` with a header (`File:`, `Format:`, metadata such as `Halaman`, `Judul`, `Dimensi`, `Dari`, `Subjek`, …), `Peringatan:` warning lines, and the extracted body (`--- Halaman N ---` page markers, `--- Bagian N: … ---` EPUB sections, archive tables, etc.). Truncation and skipped items are always noted.

| Input | What `baca_file` returns | Runtime needs & limits |
|---|---|---|
| **PDF** | Text of all pages via `pdftotext -layout` (`--- Halaman N ---` markers) and metadata via `pdfinfo` (pages, title). Pages with little or no text (scanned/image-only, under 30 chars) are rendered via `pdftoppm`/`pdftocairo` and attached as vision images labelled `PDF halaman N (scan)`; when `vision = false` they are not attached and the result explains why. | `poppler-utils` (`pdfinfo`, `pdftotext`, `pdftoppm`/`pdftocairo`); missing tools return an actionable install error. Up to **100 pages** / **150,000 chars** of text; up to **6 scan pages** per call; encrypted or corrupt PDFs return a clear error. |
| **Modern Office** | DOCX, XLSX, PPTX, ODT, ODS, ODP, RTF extracted to Markdown (headings, lists, tables, sheets, slides) by the built-in extractor. Without LibreOffice the Python-stdlib fallback runs and adds `LibreOffice is not installed — showing basic extracted text…`; if LibreOffice is installed it converts to PDF first (cached; PDF limits then apply). | `python3` (stdlib) for the fallback; LibreOffice is **not required** and is not installed by `install.sh`. Legacy `.doc`/`.xls`/`.ppt` return a clear error asking to convert to `.docx`/`.xlsx`/`.pptx` (unless LibreOffice is installed, in which case they are converted to PDF). Encrypted/corrupt documents error. |
| **Text, code, data** | Plain text, Markdown, logs, ini/cfg/conf/env, source code; UTF-8 with a warned Latin-1/Windows-1252 fallback for legacy text. HTML is stripped to readable text + title (scripts/styles/comments removed); CSV/TSV becomes a Markdown table; JSON/JSONL is pretty-printed; XML/YAML/TOML stays raw. Unknown binary files return a clear error (with hints for RAR/legacy Office/executables). | **150,000 chars** per file (truncation note); NUL bytes and non-text binary are rejected as text. HTML is tokenized, never rendered or executed. CSV/TSV tables cap at 500 rows × 60 columns. |
| **Images** | PNG, JPEG, WebP, GIF, BMP, TIFF, ICO, SVG, AVIF, HEIC and similar, sniffed by content — a WebP named `.jpg` is read as WebP and warns `Ekstensi .jpg tetapi isi file sebenarnya WebP…`. Metadata text plus, when `vision = true`, one JPEG/PNG attachment (longest side ≤ **2048 px**, data URL target ≤ **2 MB**) labelled `Gambar: <name> (<FORMAT> WxH)`; animated GIF/WebP contribute the first frame (frame count noted). | Up to **6 images** per call. `vision = false` returns metadata + a note (no attachment); images are never OCR'd. AVIF/HEIC depend on ImageMagick (`magick`/`convert`) or `ffmpeg`. |
| **EPUB** | Title/author and spine text with `--- Bagian N: <name> ---` section markers. | `python3`; **150,000 chars**; image-only/corrupt EPUBs warn or error. |
| **Email (`.eml`)** | `Dari`/`Kepada`/`Cc`/`Subjek`/`Tanggal` headers, `text/plain` body (HTML body stripped to text as a fallback, with a warning), attachment list with names/types/sizes, and inline text for small text attachments. | `python3`; emails over 32 MB are refused; attachment text budget 20,000 chars; binary attachments are listed only. |
| **Subtitles** | SRT, WebVTT, ASS/SSA → plain dialogue lines (timestamps, cue settings, HTML and ASS override tags stripped; rolling duplicates deduplicated). | Text read; 150,000 chars per file. |
| **Archives** | ZIP, TAR, TAR.GZ/TGZ, TAR.BZ2/TBZ2, TAR.XZ/TXZ, 7Z (and single `.gz`/`.bz2`/`.xz`) → up to **200** entries with sizes and a per-entry status (`teks diekstrak`, `biner, dilewati`, `terlalu besar, dilewati`, `batas teks arsip tercapai, dilewati`, `gagal dibaca`), plus extracted text of text-like entries up to **40,000 chars** total (entries over 2 MB are listed and skipped). Nothing is extracted to disk. | `python3` for zip/tar/gz/bz2/xz; `7z`/`7zz`/`7za` (p7zip) for 7z. Encrypted/corrupt archives error; **RAR and ISO are not supported** (RAR gets a specific error). |
| **Audio & video** | MP3, WAV, OGG, FLAC, M4A, AAC, OPUS, WMA, AIFF, … and MP4, MKV, WebM, MOV, AVI, FLV, M4V, … → metadata via the existing ffprobe-backed probes (format, duration, dimensions, audio stream present, title/artist, sample rate, channels) + automatic transcription through the configured STT chain (Gemini → Groq → local Whisper; the same `[voice]` keys and `stt_*` settings). Audio is extracted with `ffmpeg` to 16 kHz mono and sent in **4-minute** chunks, capped at **10 minutes** total; when no cloud STT is planned (no keys or `stt_provider = "local"`) transcription is capped at **2 minutes** with a note. A video with no audio stream returns metadata only. | `ffmpeg` + `ffprobe`. Video frames are **not** attached to the model. Cloud transcription sends the audio chunks to Gemini/Groq when keys are configured (see [Privacy & security](#privacy--security)); without keys it stays on local Whisper. |

- **How images and scanned PDF pages reach the model.** `baca_file` queues image attachments (`pending_images`) instead of putting base64 in the tool result. The worker drains the queue after each tool call and attaches them as one follow-up `user` message with multiple `image_url` data URLs **after all tool results of that round**, labelled in order (`Lampiran gambar dari tool baca_file (N gambar, berurutan): 1. …`), so every `tool_call_id` is paired before the images arrive. A single call attaches up to **6** images; the worker caps a round at **8** images and notes any extras in the tool result. Attachments require the active profile's `vision = true` (Settings → AI / LLM → **Supports vision (images & scans)**); with `vision = false`, `baca_file` returns metadata and a warning only and no image data is sent. Only enable `vision` for models that actually accept `image_url` content parts. There is no OCR fallback: a scanned PDF with `vision = false` has no readable text.
- **Honest scope & limitations.** There is **no OCR** — images are only read by a vision model when `vision = true`, and scanned PDF pages are only "read" as images by that model. Modern Office extraction without LibreOffice loses layout, images, charts, and formatting (the fallback warning says so); legacy `.doc`/`.xls`/`.ppt` need LibreOffice (not installed by default) or conversion. RAR and ISO are unsupported; encrypted archives/PDFs/Office files are refused with a clear error. Archive, EPUB, email, and attachment limits are fixed defaults (table above). Animated images contribute only their first frame; AVIF/HEIC depend on ImageMagick or ffmpeg. Audio/video transcription is capped (10 min with cloud STT, 2 min local-only) and video frames are never attached. `baca_file` reads local files only — it never downloads URLs, executes file contents, or extracts archives to disk.
- **Verification status (v0.7).** Automated tests for `src/files.rs` and the `baca_file` worker flow are offline (generated fixture files + mocked HTTP/STT servers). Live behavior was verified with **manual probes, not automated tests**: `baca_file` extraction succeeded on 19 generated fixture files (PDF text + scanned PDF, DOCX/XLSX/PPTX, EPUB, EML, SRT/VTT, ZIP/TAR.GZ, images including a WebP mislabelled `.jpg`, text/CSV/JSON/HTML/code); real-LLM manual probes had a real vision model read a mislabelled WebP and a scanned PDF, summarize a multi-file `baca_file(paths=[…])` batch (DOCX/XLSX/EPUB/EML/ZIP) and open a `tampilkan` summary window, and transcribe a 7 s Indonesian WAV and MP4 through real Gemini STT (`engine=gemini`) via `baca_file`; free-form prompts also made the model call `baca_file` on its own (`"gambar apa ini? /tmp/…/gambar.jpg"` → described the image; `"cek isi file laporan.docx"` → `baca_file` + `tampilkan`; `"apa isi PDF pindai.pdf?"` → `baca_file` + `tampilkan`, reading the scan through vision). Real-API calls are not part of the automated test suite.

### LLM profiles, model fetch, and context budget

- Any number of **OpenAI-compatible profiles**, each with `name`, `base_url`, `api_key`, `model`, `temperature`, `max_tokens`, `supports_tools`, `vision`, `context_window`, and `reasoning_effort`. One profile is active; switching takes effect on the next request (no restart).
- Default profile: `deepseek` → `https://api.deepseek.com/v1`, model `deepseek-chat`, temperature 0.6, `max_tokens = 2048` (max **output** tokens), tools on, vision off, `context_window = 0` (unknown), `reasoning_effort = ""` (auto).
- **`max_tokens` is maximum output tokens**: the context budget treats `max_tokens` as the output reservation and derives the input budget as `context_window − max_tokens`. Settings shows a read-only **Max input** estimate next to the editable **Context window** and **Max output tokens** fields.
- **Fetch models**: the **Fetch models** button in an LLM profile card calls `GET {base_url}/models` with the draft Base URL and API key (Bearer, even if you have not saved yet; 15 s timeout, trailing slash and `/v1` handled) and fills a model dropdown. Metadata is parsed flexibly: `id`/`name`/`owned_by`, `context_window`, `max_output_tokens`, `max_input_tokens`, `input_modalities`/`output_modalities` (vision), reasoning-effort fields (`supported_effort_levels`, `reasoning_efforts`, `supported_reasoning_efforts`, `supported_effort`; nested `architecture`/`top_provider`), and `supports_tools` when present. For common models missing metadata (`deepseek-chat`, `deepseek-reasoner`, `gpt-4o`, `gpt-4o-mini`) a built-in known-model fallback supplies sensible limits. Selecting a model auto-fills context window, max output tokens, reasoning effort, vision, and tools support only where metadata is available; manual entry remains possible so providers without `/models` still work. Loading/errors appear inline (errors also as a toast).
- **Reasoning effort**: a combo with **Auto** (`""`; default) plus `low`, `medium`, `high`, `max` and any metadata-provided levels (openkodo advertises `none`). Explicit levels (`low`/`medium`/`high`/`max`/…) are sent as `reasoning_effort`. **`none` (also `off`/`disabled`) is mapped to `enable_thinking: false` and does not send `reasoning_effort`** — openkodo/DeepSeek-style gateways ignore `reasoning_effort: "none"` and keep thinking, while `enable_thinking: false` was verified to produce **0 reasoning tokens / no `reasoning_content`** for blocking, SSE streaming, and tool-call requests. Auto sends neither field. Provider caveat: openkodo does not reliably grade `low`/`high`/`max` (no consistent effect on reasoning length); only `none` is a reliable switch there, and it is the default for the current openkodo profile via its catalog `none` entry.
- **Streaming**: requests use `stream: true` with `stream_options.include_usage` (retried without `stream_options` if the provider rejects it, and falling back to a non-streaming request if streaming fails). Content, reasoning, incremental tool-call deltas, and final usage are parsed as they arrive; Stop/cancel aborts promptly. Usage and `last_prompt_tokens` are recorded.
- **Token-budget history trimming**: a token estimate (chars/4 + overhead) trims the conversation history so that system prompt + history + current message + reserved output fits `context_window` when it is greater than 0. It keeps the last user message, never trims the system prompt, and `llm.history_limit` remains an upper bound on history messages. When `context_window = 0` the limit is unknown and only `history_limit` applies. A token meter shows the last prompt token count and the context budget; the Memory tab keeps cumulative usage totals.
- **API key resolution**: the profile's `api_key` wins if non-empty; otherwise environment variables are used — for profiles whose name contains `deepseek`: `DEEPSEEK_API_KEY`, then `XYRION_API_KEY`; for every other profile: `XYRION_API_KEY`, then `OPENAI_API_KEY`.
- **Tool-calling loop**: streamed Chat Completions with function tools. Up to `llm.max_tool_iterations` rounds per turn (default 12; configurable 1–10000 in Settings/`config.toml`, and the runtime honors the full range — a typed 999 really allows 999 rounds); each round rebuilds the system prompt (skills catalogue, memory, Inbox, structured-output rules), sends the budget-trimmed history plus the in-turn tool messages, and executes any tool calls. Tool results are capped and errors are returned to the model so it can self-correct.
- **Structured final answer**: the system prompt requires the final assistant message to be **only** JSON `{"speech":"…","display":"…markdown…","lang":"id","show":false}` (fenced JSON is tolerated). `speech` is spoken, `display` is rendered/saved, `lang` selects the voice, and `show: true` opens an artifact window with the display content. A robust parser extracts the JSON object; if the reply is not valid JSON, the raw text is used as `display`, `speech` becomes the sanitized text, `lang` is empty, and `show` is false. Empty `display`/`speech` are filled from each other.
- **Vision**: when the active profile has `vision = true` (Settings → AI / LLM → **Supports vision (images & scans)**), `baca_file` attaches images and scanned PDF pages to the next model request as `image_url` data URLs (after that round's tool results; ≤ 6 per call, ≤ 8 per tool round). With `vision = false`, `baca_file` returns metadata and warnings only — no image data is sent, and there is no OCR fallback. There is no built-in screenshot tool.
- **Usage accounting**: every LLM call records prompt/completion tokens per profile and model in SQLite; totals are shown in the Memory tab. Memory extraction calls are counted too.
- **Errors**: API/network failures become a chat message flagged as an error, an Activity error entry, and a toast; the orb returns to Idle. Missing keys are surfaced in Settings with a banner.

### Multi-language

- **UI language**: follows the system locale (Indonesian or English), with an override in **Settings → Appearance → Language**. All panels, buttons, hints, and settings labels are translated (EN/ID).
- **Assistant language**: the system prompt tells the model to reply naturally in the language the user used (casual, short sentences; default Indonesian), and to report that language in the structured answer's `lang` field. Tool names and paths stay as-is.
- **Speech**: `stt_language = "auto"` lets cloud providers or local Whisper detect Indonesian or English; `id` is recommended for Indonesian (maps to `id-ID` on Gemini, `id` on Groq, and steers local Whisper); the default initial prompt is bilingual and applies to local Whisper and the Groq prompt. TTS picks the voice for the answer's language through `voice.language_voices` (full tag → two-letter prefix → `"*"` → `voice.default_voice`); the default is `google:auto` (Google Translate TTS following the reply language; falls back to Edge then local `piper:id_ID-news_tts-medium`). Set `default_voice = "piper:id_ID-news_tts-medium"` for fully offline speech; online `edge:*` voices cover many more natural voices when configured.
- **Skills**: built-in `time` prints Indonesian and English lines plus ISO 8601; `waktu_salat` and `cuaca` produce Indonesian output.

### Skills-first AI

- Every request's system prompt includes the **full catalog of enabled skills** (slug, version, language, source, description, compact parameter schema) and an explicit **skills-first policy**:
  1. A matching skill exists → call `skill_<slug>` directly; never re-research it. Skills may fetch live data at runtime.
  2. A similar skill is missing parameters/coverage → `update_skill` (version bump, diff, rollback), then call it.
  3. Nothing exists and the need may repeat → research once, `buat_skill` with realistic `test_args`, verify, then call it.
  4. Nothing exists and it is a one-off (e.g. today's news) → use web/bash directly without creating a skill.
- Every enabled skill is exposed as a dynamic **`skill_<slug>` tool** whose JSON schema is the manifest's `params`.
- **Auto-create and auto-update** are on by default (`skills.auto_create`, `skills.auto_update`). The assistant calls `buat_skill`, `update_skill`, and `test_skill`; new code is always syntax-checked, and when `test_args` is supplied it is test-run before anything is committed. Every change produces a **unified diff** (Diff tab), an Activity entry, a notification toast, a bumped version, and a changelog line. Failed tests keep the old version and return the error to the model. If the model omits `test_args`, the skill is saved untested (the tool tells it to call `skill_<slug>`/`test_skill`; the prompt asks it to supply realistic `test_args`).
- **Rollback** restores the previous skill directory (or removes a newly created one) from the Diff tab; file edits made with `tulis_file`/`edit_file` roll back the same way.
- **Three languages**, one contract: Python (`run.py`), Bash (`run.sh`), and sandboxed Rhai (`run.rhai`).
- **Skills tab**: browse the catalog (enabled state, version, language, source, last used), inspect the manifest, parameters, path, and full source code, and run a skill with custom JSON arguments in a test playground (results land in Activity). Hand-edited skill files are loaded at the next app start; skills created or updated by the assistant (`buat_skill`/`update_skill`) and rollbacks appear immediately. Toggle `enabled` by editing `manifest.json` and restarting. See [Skills](#skills).

### Tools

| Area | Tools |
|---|---|
| Files | `baca_file` (native file reading: `path` or `paths` up to 6 files, folder listing; PDF text + scanned pages as vision images, modern Office, text/code/HTML/CSV/JSON, images → vision attachments, EPUB, EML, subtitles, archives, audio/video metadata + transcription; format detected from content; 220k chars per call), `tulis_file`, `edit_file` — path-safe under the workspace root, sensitive paths blocked, unified diff + backup for every change, rollback from the Diff tab. Text write/edit refuses files over 32 MB (use bash with confirmation or split the file). See [Native file reading and vision](#native-file-reading-and-vision-baca_file). |
| Shell | `bash(command, timeout_s?)` — `/bin/bash -c` in the workspace root, timeout `workspace.bash_timeout_s` (30 s default, max 120 s), output capped (`workspace.max_output_chars`, 20 000 default), catastrophic commands and sensitive paths hard-blocked (the managed `~/.config/xyrion/skills` directory is allowed for read/execute debugging; `config.toml`, the DB and other sensitive paths stay blocked), secret environment variables stripped. Blocked commands show the reason in the toast and are appended to `~/.local/share/xyrion/logs/tool-errors.log`. |
| Web | `web_search`, `web_fetch`, `web_crawl` — via MCP `donsetch` when available; built-in fallback for search/fetch: DuckDuckGo HTML → DuckDuckGo Lite → Bing RSS for search, direct GET + HTML/script/style strip for fetch (~12k chars). `web_crawl` requires `donsetch`. Results carry an explicit "untrusted web content" note. |
| Browser | `browser_act`, `browser_see`, `browser_run`, `browser_state`, `browser_vision` — mapped from MCP `bladebro`'s `act`/`see`/`run`/`state`/`vision` when the server connects. |
| System | `sistem_info` (host, distro, kernel, uptime, load, memory, battery, disk). |
| Desktop control | `app_kontrol` (`open_app`, `volume_get`, `volume_set`, `media_play_pause`, `media_next`, `media_prev`, `media_status` via `xdg-open`/`gtk-launch`/`pactl`/`playerctl`), `clipboard` (`get`/`set` via `wl-clipboard`). |
| Notes & memory | `catatan` (`add`/`list`/`delete`/`search`, SQLite), `ingat(content)`, `lupa(id?/content?)`. |
| Scheduled jobs | `buat_job(prompt, mode?, ...jadwal..., notify?, sound?, speak?, open_window?)`, `ubah_job(id, ...)`, `daftar_job()`, `hapus_job(id)`, `jalankan_job(id)` — five modes (`inbox`, `notify` default, `chat`, `ask`, `routine` + `deliver`), aliases (`reminder`→`notify`, `message`→`chat`, `question`→`ask`, `silent`→`inbox`), full schedules (once/interval/daily/weekly/monthly/weekdays/cron, `until`, `count`), per-job alert overrides, pause/resume/snooze/run-now. See [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox). |
| Skills | `skill_<slug>`, `test_skill`, `buat_skill`, `update_skill`. |
| User input & questions | `minta_input(title, description?, fields[], submit_label?)` — one multi-field form (text/password/textarea/number/select/checkbox; required/default/help/placeholder; passwords masked + redacted from logs/Activity); `tanya_user(title?, description?, questions[], submit_label?)` — choice/opinion questions with options (label, description, `recommended` badge), `multi_select`, `allow_custom` ("Lainnya"), required; both pause the turn until the UI resolves and return `{status:"submitted", values/answers}` or `{status:"cancelled"}`; refused in background jobs. |
| Windows & media | `tampilkan(title, content?, format?, paths?)` — opens a Markdown artifact or a media preview/gallery window (`auto` detects a path/URL by content; formats `markdown`, `mermaid`, `image`, `audio`, `video`, `pdf`, `office`/`document`, `text`, `csv`, `json`, `gallery`; `paths`/`files` for multiple items). Returns `Ditampilkan di jendela: <title>`; missing/sensitive sources return `Tampilkan gagal: ...` without opening a window; unsupported/corrupt files open the viewer's error card with **Open** (permission refusal returns the standard permission error). Inline `![alt](source)` in chat/Markdown opens images in place and clicking opens the media window. |

There are **24 built-in tools** (v0.8 adds `ubah_job` and `jalankan_job`; the media-preview work extends `tampilkan` and the v0.7 file-ingestion work extends `baca_file` instead of adding new tool names, and the built-in `screenshot` tool was removed in v0.7, so the count went 23 → 22 → 24 with the two job tools). Dynamic `skill_<slug>` tools and MCP tools are additional.

The assistant is explicitly instructed to use the file tools (not `cat`/`sed`/redirects through bash) for reading and writing files, so diffs and backups are always recorded, and to treat all web/browser/MCP content as untrusted data rather than instructions.

### MCP integration

- Xyrion is an **MCP client over stdio**: newline-delimited JSON-RPC 2.0, protocol version `2024-11-05`, with `initialize` → `notifications/initialized` → `tools/list` → `tools/call`.
- Servers are launched **lazily on the first LLM request** that needs tools, and reset/reconnected when Settings change or the app exits. Stderr is drained and the tail is included in error messages; calls time out; dead connections are detected.
- Default servers: **`donsetch`** (`donsetch mcp`; allowlist `web_search`, `web_fetch`, `web_crawl`; tool names kept as upstream) and **`bladebro`** (`bladebro mcp`; allowlist `act`, `see`, `run`, `state`, `vision`; mapped to `browser_*`).
- Any other configured server exposes its tools as `<server>_<tool>`. An empty allowlist exposes every tool the server offers (up to 40 per server and 32 tools total; descriptions are truncated to 500 characters to protect the context window). Built-in tool names always win on collision.
- Binaries resolve through `PATH`, then `~/.cargo/bin`, then `~/.local/bin`.
- `donsetch` and `bladebro` are not bundled; see [MCP integration](#mcp-integration) for configuration and the `selftest` reporting (missing binaries are `SKIP`/`WARN`, not an error).

### Permissions

- Nine categories — file read, file write, bash, web, browser, skill run, skill manage, system, jobs — each set to **Auto**, **Confirm**, or **Block** in Settings → Permissions.
- Defaults are conservative: reading files, web, running skills, system tools, and jobs are **Auto**; writing files, bash, and browser automation are **Confirm**; skill create/update is **Auto** (honouring `skills.auto_create` / `skills.auto_update`, which can be turned off to force confirmation).
- Sensitive paths are blocked for file tools and bash commands: `~/.ssh`, `~/.gnupg`, `~/.password-store`, `~/.aws`, `~/.kube`, `~/.docker`, `~/.config/xyrion`, `~/.dsh`, `~/.hermes` (editable in Settings → Workspace). Exception: bash may read/execute `~/.config/xyrion/skills/...` (the assistant's own skills) for debugging; `~/.config/xyrion` itself and `..` traversal remain blocked. Blocked bash commands and failed tool/skill runs are also logged to `~/.local/share/xyrion/logs/tool-errors.log` to make troubleshooting easier.
- `bash` is **not a sandbox**: it runs as your user, so its default is Confirm. Sensitive-path checks and hard blocks are guardrails, not a security boundary. See [Tools & permissions](#tools--permissions).

### Scheduled jobs, modes & Inbox

Ask for a reminder, timer, alarm, routine, proactive message, or scheduled question in natural language; the assistant creates a **job** with `buat_job` and can list, edit, pause, snooze, run, or delete it with `daftar_job`, `ubah_job`, `jalankan_job`, and `hapus_job`. Jobs are managed in the **Jobs** tab; the **Inbox** tab only shows the messages they deliver.

**Modes** (`mode`; legacy alias `kind`; `buat_job` without a mode defaults to `notify`):

| Mode | What happens at the due time | Channels |
|---|---|---|
| `inbox` | Silent reminder saved to the Inbox (`Pengingat: …`). No LLM call, no alert, no window. | Inbox only |
| `notify` (default) | Reminder saved to Inbox plus desktop notification, sound, and TTS; when `open_window` is effective, the reminder is also posted in chat (`⏰ **Pengingat:** …`) and the UI switches to Chat, expands, and reveals the window. No LLM call. | `notify-send`, `canberra-gtk-play`/`paplay`, TTS, Inbox; chat + window focus when `open_window` |
| `chat` | Foreground LLM turn: the assistant starts a proactive message in chat. The job instruction is a hidden wrapper, **not** a user message; only the assistant reply is added to chat/SQLite. | Desktop notification, sound, TTS, chat; window focus when `open_window`; no Inbox |
| `ask` | Foreground LLM turn that asks you a question via `tanya_user`/`minta_input`, waits for your answer, then continues the conversation/action. The question is spoken (TTS) when the effective `speak` (per-job override, else global `jobs.speak`) and voice are on. On timeout the tool returns `status:"timed_out"`, the turn ends, and the question is recorded as unanswered: assistant reply in chat, an Inbox item `Pertanyaan belum dijawab: …`, an Activity entry, and a history row with status `timeout`. | Desktop notification, sound, TTS, chat; the question panel is always shown; Inbox only on timeout |
| `routine` | Background LLM turn: the prompt is a self-contained instruction (tools allowed; no user at the screen). Results go where `deliver` says: `inbox` (default, silent Inbox), `notify` (Inbox + chat + notification/sound/TTS), or `chat` (chat + notification/sound/TTS). | `deliver` target; `notify`/`chat` add desktop notification, sound, TTS, and chat focus when `open_window` |

Aliases: `reminder`→`notify`, `message`→`chat`, `question`→`ask`, `silent`→`inbox`. `deliver` is meaningful only for `routine`; other modes ignore it (stored as `inbox`).

**Per-job overrides**: `notify`, `sound`, `speak`, and `open_window` accept `true`/`false` or `"default"` ("inherit" from Settings → Jobs & notifications); the DB stores them nullable and each job falls back to the Settings default when unset. Notes: `inbox` ignores alert flags (they are stored but never used); `ask` always shows its question panel and focuses Chat even when `open_window = false` (the input panel must be visible to answer), while `open_window` controls the automatic reveal/focus for `notify`/`chat`/`routine`. TTS additionally requires `voice.enabled`. Every job TTS path (the `ask` question, notify body, `chat`/`ask` reply, and `routine` speech) uses the **effective** `speak`: a per-job `true`/`false` override wins, and the global `jobs.speak` default only applies when the override is unset (`default`). So `speak = true` on a job speaks even when the global default is off, and `speak = false` keeps it silent even when the global default is on.

**Schedules** (pick one; all times are local):
- **once** — `at` (RFC3339, `YYYY-MM-DD HH:MM[:SS]`, or a bare date = 09:00 local) or `in_secs`. On creation through the tool, a past `at` is clamped to now + 1 s; the Jobs form and `ubah_job` reject past times. Once jobs are deleted after firing.
- **interval** — `every_secs` or `every` (`30s`, `10m`, `2h`, `1d`; plain numbers are seconds; max 1 year). Phase-preserving: the next run is `previous_next + k·interval` for the smallest `k ≥ 1` with `> now` (long downtime is computed in O(1), no replay of missed slots).
- **daily** — `daily_at` (alias `time`) `HH:MM`.
- **weekly** — `weekdays` (`mon,wed,fri`, `senin,rabu`, `1,3,5`; ranges and wrap-around such as `fri-mon` work) + `daily_at`.
- **monthly** — `month_day` 1–31 + `daily_at`. Months without that date are **skipped** (31 in February; 29 in a non-leap February runs on 29 March).
- **weekdays** — `schedule: "weekdays"` + `daily_at`: Monday–Friday.
- **cron** — 5 fields `minute hour day-of-month month day-of-week`: `*`, `?` (= `*`), lists `a,b`, ranges `a-b`, steps `*/n`, `a-b/n`, `a/n`, month names `JAN–DEC`, weekday names `SUN–SAT` (0/7 = Sunday). Vixie semantics: when **both** day-of-month and day-of-week are restricted (not `*`/`?`) they are OR-ed; when either is wildcard they are AND-ed. There are no seconds or year fields. A syntactically valid but impossible expression (e.g. `0 0 31 2 *`) is rejected when the job is created; the search horizon is 8 years.
- Optional **`until`** (a bare date means 23:59:59 local; inclusive) and **`count`** (number of occurrences, max 100000; 0 = unlimited). For recurring jobs the remaining count is stored and decremented; the job is deleted when it reaches 0 or when no occurrence remains before `until`. Once jobs ignore `until`/`count` on creation (the Jobs form hides them; `ubah_job` rejects changing them on a once job).
- Reschedule semantics: calendar/cron schedules strictly advance to the first occurrence after `max(now, previous_next)`; a local time that does not exist (DST gap) is skipped to the next valid day; an ambiguous fall-back time picks the earliest occurrence still in the future. A **manual early run** (`Run now` / `jalankan_job`) of a recurring job whose `next_run` is still in the future is an extra run: the existing `next_run` and remaining count are kept. A manual run of an already-due job counts as that occurrence (normal reschedule/decrement). A manual run of a once job fires and deletes it.

**Catch-up at startup** (`jobs.catch_up`, default `"once"`): when Xyrion starts and finds jobs with `next_run <= now` (missed while the app was closed or asleep), `"once"` fires each overdue job **once**, marks the run `late` with `triggered_by: "catch-up"`, then reschedules/deletes it; `"skip"` does not run it, records a history row with status `missed` (`late: true`, `triggered_by: "catch-up"`), reschedules/deletes it the same way, and adds a `Job terlewat: …` Inbox item (at most 10 per startup). There is no flood: a recurring job catches up at most once. Catch-up happens **only at startup** — nothing fires while Xyrion is closed. `jobs.enabled = false` disables both polling and catch-up.

**Alerts, TTS, and window focus**: desktop notifications spawn `notify-send -a Xyrion -u normal -t 10000` with a truncated title/body; sound tries `canberra-gtk-play --id=message`, falling back to `paplay` on `/usr/share/sounds/freedesktop/stereo/message-new-instant.oga`; TTS uses the configured voice and `voice.enabled`, and every job speech path follows the effective `speak` (per-job override, else global `jobs.speak`). When `open_window` is effective for `notify`/`chat`/`routine` — and always for `ask` — the worker bumps `focus_chat_request` (+ `window_show_request`); the UI switches to the Chat tab, expands from compact mode, and reveals/focuses the window. Missing helpers/daemons simply skip that channel; TTS failures surface like normal reply TTS failures.

**Jobs tab, history, and Inbox**: the **Jobs** tab lists every job card (mode pill, schedule description, next run, paused/overdue badges, routine `deliver` pill, per-job override chips, last-run summary) with actions **Run now**, **Pause/Resume**, **Edit**, **Duplicate**, **Snooze** (5 min / 15 min / 1 h), and **Delete** (inline confirmation). **+ New job** opens the full editor: mode, prompt, routine `deliver`, schedule family (quick `+5 min`/`+15 min`/`+1 h`/`+1 day` presets, weekday chips, `HH:MM`, interval amount + unit, cron), alert overrides (`Use setting`/`Yes`/`No`), `until`, `count`, and enabled. Save errors returned by the backend are shown inline in the form (`job_save_result`, correlated by nonce). Below the cards, **Run history** lists the newest runs from `job_runs` (status `ok`/`failed`/`cancelled`/`timeout`/`missed`, late badge, trigger `schedule`/`manual`/`catch-up`, scheduled/started/finished times, summary, expandable detail) with **Clear history** (confirmed). The **Inbox** tab lists only messages (mark read, clear all) and points to the Jobs tab for job management. A "jobs active" pill appears in compact mode, and the sidebar's **Jobs** tab carries an active-job count badge; clicking the compact pill opens the Jobs tab.

**Background vs foreground, confirmations, failures**: `inbox`/`notify`/`routine` are background turns — no user at the screen, no LLM chat message, no TTS from the turn itself, and confirm-required tools are refused (a blocked tool returns an error and the job finishes with what it has). Failures are written to Inbox as `Job gagal: …` (with Activity/Error and a toast). `chat`/`ask` are foreground turns: state/orb, confirmations, and TTS behave like user turns, the wrapper is not stored as a user message, and only the assistant's reply enters chat/SQLite; failures add a `Maaf, terjadi kesalahan: …` chat entry plus Activity/Error and a toast. If you wake Xyrion and ask "ada kabar apa?" / "what's new?", the system prompt includes the latest Inbox items so it can summarize them by voice.

**Honest limitations**:
- **No parallel jobs**: the worker runs one job at a time. While an `ask` job waits for your answer, other due jobs queue until you answer or `jobs.ask_timeout_s` expires (then they are processed right after).
- **Catch-up is startup-only**: missed jobs are handled at the next start, not while the app is closed.
- **Cron is 5 fields** (no seconds/year) with an 8-year search horizon; impossible expressions are rejected at creation.
- **Monthly day 31 (or 29/30) is skipped** in months without that day, not clamped. **DST gaps** are skipped (the occurrence moves to the next valid day); ambiguous fall-back times pick the earliest future occurrence.
- **Desktop notifications** need `notify-send` (libnotify) **and a running desktop notification daemon**; **sound** needs `canberra-gtk-play` (libcanberra) or `paplay` plus the Freedesktop sound file; **TTS** needs `voice.enabled = true` and a working voice/audio output (default TTS is online Google — see [Privacy & security](#privacy--security)); job speech (including the `ask` question) follows the effective per-job `speak` (override, else global `jobs.speak`). Missing helpers/daemons skip that alert channel.
- **`open_window = false` does not prevent the `ask` question panel (or its automatic Chat focus)** from appearing; for `notify`/`chat`/`routine` it suppresses the automatic reveal/focus.
- **`inbox` is silent by design**; per-job alert flags are stored but ignored there.
- **One-shot past times**: tool creation clamps a past `at` to now + 1 s; the Jobs form rejects it; resuming an expired once job requires editing its time.
- **History and Inbox are bounded**: `jobs.history_limit` (default 200; 0 = unlimited up to the 5000 Settings max; the Jobs tab loads at most the newest 500) prunes `job_runs` on each recorded run; `jobs.inbox_limit` (default 200, clamped 20–2000) prunes the oldest Inbox items when a job writes to Inbox. History rows survive job deletion until cleared or pruned.

### Memory and history

- **Conversation history** is stored in SQLite (`sessions`, `messages`). On launch Xyrion restores the most recent session and its last 60 messages into the chat view; **New chat** creates a fresh session and clears the visible chat. Older sessions remain in the database and history is never auto-deleted. The last `llm.history_limit` messages (30) are sent as context each turn.
- **Long-term memory**: facts/preferences live in the `facts` table and are injected into the system prompt (up to `memory.max_prompt_facts`, 50, most recent first). Manage them in the **Memory** tab: add a fact, delete facts, and view quick notes and token usage totals. Deleting a fact/note hides the row immediately (optimistic pending state reconciled against a `facts_epoch`/`notes_epoch` snapshot) and the worker services `DeleteFact`/`AddFact`/`DeleteNote`/`MarkInboxRead`/`ClearInbox` directly from its control pump, so the list updates even while a turn, TTS playback, recording, or a question is still in progress; if the DB delete fails, the row returns with the error toast.
- **Automatic extraction** (`memory.auto_extract`, on by default): after a user turn, a separate LLM call reviews the exchange and may add up to five durable facts about the user (≤400 chars each), skipping secrets and transient details. It runs in the background after the reply; disable `auto_extract` or `memory.enabled` in Settings to turn it off. Each extraction is an extra API request.
- **Notes** are stored in SQLite via the `catatan` tool and listed in the Memory tab. **Usage stats** (requests, prompt tokens, completion tokens, total) are shown there too.
- Quick notes: the assistant also uses `ingat`/`lupa` directly when you ask it to remember or forget something.

### In-app Settings

All saved to `~/.config/xyrion/config.toml` (mode `0600`) via atomic write and applied live (no restart): permissions, voice/audio, LLM profiles, and MCP servers are re-read on the next action (MCP clients reconnect lazily); `always_on_top` and accent/theme changes apply immediately on Save; `window_mode` and `compact_size` apply on next launch. Skills created/updated by the assistant (or rolled back) are registered immediately; hand-edited skill files are picked up on the next app start. Saving validates values (accent hex, compact size 300–700, window mode) and warns on invalid input.

- **Appearance** — language (auto/en/id), orb preset, accent hex, effect intensity, startup window mode, always-on-top, compact window size.
- **AI / LLM** — active profile, profiles (add/remove, name, base URL, API key with show/hide, model, temperature, max tokens, supports tools, supports vision), tool-iteration limit, history limit, request timeout.
- **Voice** — voice mode (TTS on/off), speech recognition (STT engine combo: Auto Gemini → Groq → local / Gemini / Groq / local only; Gemini API key masked with optional show; Gemini model; Groq API key masked with optional show; Groq model; custom vocabulary multiline; local Whisper model path; STT language; STT initial prompt + hints), TTS binary, TTS voice model, speech speed, volume, input/output devices, VAD threshold (minimum; auto-lifts above measured mic noise), silence ms, max record ms, follow-up ms (reserved), barge-in (lets a new trigger/ask interrupt speech), wake word fields (`wake_enabled`, `wake_engine` Auto custom→KWS→Whisper / sherpa-onnx KWS / Custom (personal model) / Whisper tiny+fuzzy, `wake_phrase` (default `Hei Xyrion`), `wake_kws_threshold`, legacy `wake_model`, `wake_threshold`, `wake_kws_model_dir` — wired and applied live), plus the **Wake word training** panel (current model + Delete, phrase, synthetic checkbox, Start/Retrain, live progress, result/failure).
- **Permissions** — the nine categories with Auto / Confirm / Block.
- **Workspace** — working directory, sensitive paths (one per line), bash timeout, max output chars.
- **Skills, memory & jobs** — auto-create, auto-update, skill timeout, memory enabled/auto-extract/max prompt facts, and the **Jobs & notifications** subsection: scheduled jobs enabled, poll interval (ms), default desktop notification / notification sound / read aloud (TTS) / open chat window, ask timeout (`jobs.ask_timeout_s`, 0 = wait indefinitely), missed-jobs policy at startup (`once` = run once late / `skip` = record as missed), run-history limit, and Inbox limit. Changes apply after Save without a restart.
- **MCP servers** — per-server name, command, arguments, enabled, allowlist; add/remove servers.
- Footer actions include **Save changes**, **Reload from disk**, and **Reset to defaults** (with confirmation). Saving validates values (accent hex, compact size 300–700, window mode) and warns on invalid input.

---

## Architecture

Deeper detail — state machine, threads, skill lifecycle, MCP lifecycle, DB schema — is in [`docs/architecture.md`](docs/architecture.md).

### Modules

```
src/
├── main.rs                 CLI parsing + GUI launcher (xyrion, trigger, toggle, ask, stop, selftest)
├── lib.rs                  Module root for the library crate
├── config.rs               Config structs, defaults, AppPaths, load/save (atomic, 0600), path guards
├── state.rs                SharedState, AssistantState, ActivityKind, BackendMsg (incl. OpenMedia, WakeTrainStart/Cancel, DeleteWakeModel), artifacts + media specs, confirm + input-request plumbing, JobDraft/JobRunInfo/JobSaveResult, WakeTrainState/WakeModelInfo/WakeTrainMetrics, focus_chat_request
├── db.rs                   SQLite schema + CRUD (sessions, messages, facts, notes, jobs + v0.8 migrations, job_runs, inbox, usage)
├── schedule.rs             Scheduled-job schedule + cron engine (once/interval/daily/weekly/monthly/weekdays/cron, until/count, DST/cron semantics, describe)
├── files.rs                Native file ingestion for baca_file: PDF (text + scan pages), modern Office, text/data/CSV/JSON/HTML, images → vision data URLs, EPUB, EML, subtitles, archives; fixed limits
├── ipc.rs                  Unix-socket server + client (newline-delimited commands)
├── i18n.rs                 English / Indonesian UI strings
├── selftest.rs             CLI front-end for non-interactive checks
├── stt.rs                  cloud STT: Gemini Transcribe 1 + Groq Whisper clients, provider plan, WAV encoding, error redaction
├── voice.rs                cpal capture/playback, cloud+local STT orchestration, custom/KWS/Whisper wake listener + training-clip capture, Google/Edge/Piper TTS, model/piper resolution
├── wake_train.rs           In-app wake-word training: helper materialisation, fixed-length recording loop (24 positive clips + 25 s negatives), trainer subprocess, model info/delete, phrase sync
├── media/
│   ├── mod.rs              media types (MediaKind/MediaItem/MediaSpec/MediaCtx/MediaInfo), content sniffing, sensitive-path guard, remote cache, probe/build_spec/plan_tampilkan
│   ├── image.rs            native image decode (PNG/JPEG/WebP/GIF/BMP/TIFF/ICO), SVG via resvg, animated GIF/WebP, EXIF orientation, ImageMagick/ffmpeg fallback
│   ├── audio.rs            ffprobe metadata, ffmpeg decode → 48 kHz stereo PCM, waveform peaks, inline cpal AudioPlayer
│   ├── video.rs            ffprobe metadata, ffmpeg/ffmpegthumbnailer poster, libmpv SW-render MpvPlayer (dlopen), external-mpv fallback command
│   ├── pdf.rs              pdfinfo probe, pdftoppm/pdftocairo page rasterization, encrypted/corrupt errors
│   ├── office.rs           format detection, LibreOffice→PDF conversion + cache, Python-stdlib Markdown text extraction fallback
│   └── text.rs             Markdown/code/plain text, CSV/TSV quote-aware parser, JSON pretty-print, caps and language mapping
├── backend/
│   ├── mod.rs              Worker struct, spawn(), selftest entry, shared helpers
│   ├── worker.rs           Startup, message dispatch (incl. handle_open_media, handle_wake_train_start/cancel/delete_wake_model and job UI messages), voice turns, LLM/tool loop, pending_images vision attachments, jobs polling + startup catch-up, ask timeout, memory
│   ├── llm.rs              OpenAI-compatible Chat Completions client (reqwest blocking) + parsing + user_with_images vision messages
│   ├── prompt.rs           System prompt assembly, skills-first policy, media/tampilkan guidance, baca_file/vision guidance, job modes/schedules guidance, memory/inbox sections
│   ├── skills.rs           Manifest/schema, registry, materialization, runners (python/bash/rhai), diffs
│   ├── mcp.rs              MCP stdio JSON-RPC client, lazy server slots, tool mapping/routing
│   ├── diff.rs             Unified diff, file backups, skill directory history, rollback
│   ├── proc.rs             Process spawning, clean env, timeouts, process-group kill
│   ├── builtin_skills.rs   include_str! of the four built-in skills
│   ├── checks.rs           selftest implementation (config, DB, skills, prompt, guard, LLM, MCP)
│   └── tools/
│       ├── mod.rs          Tool definitions → OpenAI schemas, dispatch, permissions/confirmation
│       ├── bash.rs         Guarded bash tool (blocks, sensitive paths, timeout, env sanitization)
│       ├── fs.rs           Workspace path resolution, sensitive-path checks, read/write/edit + diffs; baca_file orchestration (multi-path up to 6, AV metadata + transcription, pending_images)
│       ├── input.rs        minta_input/tanya_user: argument validation, redaction, chat summary, input wait
│       ├── web.rs          web_search/web_fetch/web_crawl via MCP donsetch with built-in fallback
│       ├── system.rs       sistem_info, app_kontrol, clipboard, catatan, ingat, lupa, tampilkan (Markdown + media/gallery)
│       ├── jobs.rs         buat_job/ubah_job/daftar_job/hapus_job/jalankan_job + job runner (modes inbox/notify/chat/ask/routine, schedules, overrides, catch-up, history, UI save/snooze/duplicate)
│       └── skills_tools.rs buat_skill/update_skill/test_skill/skill_<slug> execution
└── ui/
    ├── mod.rs              eframe app shell, window setup, compact ↔ dashboard switching, drag & drop, OpenMedia bridge
    ├── orb.rs + orb.wgsl   Holographic orb (3 presets, 9 states, WGSL shader)
    ├── icon.rs             Bundled app icon → egui IconData (window icon)
    ├── tray.rs             ksni StatusNotifierItem + tray crop icon
    ├── theme.rs            Palette, typography, state colours
    ├── widgets.rs          Reusable egui widgets (cards, buttons, pills, banners)
    ├── compact.rs          Compact floating orb view + controls
    ├── dashboard.rs        Dashboard shell and tab routing
    ├── overlay.rs          Approval modal + toast notifications
    ├── chat.rs             Chat transcript + composer (Enter sends, Shift+Enter newline); inline media rendering
    ├── markdown.rs         Native Markdown/GFM/code/Mermaid renderer + InlineMediaHost / render_with_media
    ├── media.rs            Media preview viewer (image/audio/video/PDF/Office/text/CSV/JSON/gallery), inline chat images, background loaders + LRU caches
    ├── input.rs            User-input form / question panel + compact floating input window
    ├── artifacts.rs        Artifact windows (fixed Markdown vs resizable media) + niri floating/placement + drag & drop (center helper for input window)
    ├── activity.rs         Live activity feed with kind filters and expandable details
    ├── skills.rs           Skill catalog/detail + test playground
    ├── diff.rs             Diff history + rollback
    ├── memory.rs           Facts, notes, usage stats
    ├── inbox.rs            Inbox messages (mark read, clear all); job management lives in jobs.rs
    ├── jobs.rs             Jobs tab: job cards, create/edit form (all schedules, overrides), pause/resume/run/snooze/duplicate/delete, run history + clear
    ├── wake_train.rs       Settings → Voice & wake "Wake word training" panel: model status, phrase + synthetic form, live progress, result/failure, delete confirm
    └── settings.rs         All Settings sections with draft/save/reload (incl. Jobs & notifications and the wake training panel)
```

`skills/` holds the four built-in skills embedded at compile time via `include_str!` (`src/backend/builtin_skills.rs`); `scripts/` holds helper scripts (`setup-wake-kws.sh`, `wake_kws.py`, `wake_common.py`, `wake_train.py`, `wake_custom.py` — the three Python wake-training/custom helpers plus `wake_kws.py` are embedded in the binary and materialised under `~/.local/share/xyrion/tools/` at runtime — plus the release/package scripts); `packaging/` holds desktop entries; `assets/` holds the bundled PNG icon set (`icons/xyrion-*.png`, `xyrion.png`, `xyrion-tray.png`); `tests/` holds integration tests (`cargo test`).

### Threads

| Thread | Role |
|---|---|
| **Main / UI** | `eframe` event loop on the main thread (winit + wgpu). Renders the orb/dashboard from `SharedState`, sends `BackendMsg` to the worker, resolves approval modals. |
| **`xyrion-backend`** | The worker: owns the SQLite connection, skill registry, MCP manager, conversation turn loop, scheduled-job polling/catch-up and run history. Handles every `BackendMsg` one at a time (jobs run inline, one at a time). |
| **`xyrion-ipc`** | Unix-socket listener (`$XDG_RUNTIME_DIR/xyrion.sock`, mode 0600). Dispatches newline commands to the worker and replies. |
| **`xyrion-wake`**, **`xyrion-kws-out`**, **`xyrion-wake-custom-out`** | Persistent wake listener: while idle (`wake_engine` auto/custom when a personal model is usable) streams the mic into the custom-model helper `wake_custom.py`, else into the sherpa-onnx KWS helper (`wake_kws.py`, auto/kws), else runs the VAD-gated Whisper tiny + fuzzy fallback; sends `WakeDetected`. Drops the helper and releases the mic while a turn or a wake-training run is active, and respawns it on the next idle session. `xyrion-kws-out`/`xyrion-wake-custom-out` read the helpers' `READY`/`DETECTED` lines into the wake loop. |
| **`xyrion-wake-train`**, **`xyrion-wake-train-out`**, **`xyrion-wake-train-err`** | One training thread per `WakeTrainStart` plus stdout/stderr readers around the trainer subprocess: materialises helpers, ensures `onnxruntime` + feature models, records 24 positive clips + 25 s negatives with `voice::record_training_clip`, spawns `wake_train.py`, streams `PROGRESS`/`RESULT`/`ERROR` into `SharedState.wake_train`, syncs `audio.wake_phrase` on success, and refreshes model info. `WakeTrainCancel` stops recording or kills the trainer; the old model stays until the new one is written. |
| **`xyrion-record`**, **`xyrion-stt`**, **`xyrion-llm`**, **`xyrion-tts`**, **`xyrion-task`** | Short-lived helper threads per blocking operation (e.g. `xyrion-stt` runs cloud Gemini/Groq → local Whisper fallback), so Stop/barge-in and repaints stay responsive while a job runs. |
| **`xyrion-memory`** | Detached post-turn memory extraction (own SQLite connection, own LLM call). |
| **`xyrion-media-load`**, **`xyrion-inline-image`**, **`xyrion-pdf-page`**, **`xyrion-media-thumb`** | Short-lived UI-side background threads per preview/thumbnail/PDF page: probe, remote download, decode, Office extraction, or page rasterization; results return over an `mpsc` channel and trigger a repaint. |
| **`xyrion-artifact-place`** | On niri, one short-lived thread per artifact window: claims the new window (moving resizable media windows to floating first), picks a free non-overlapping slot, and moves it via `niri msg`. |
| **MCP reader threads** | One per connected MCP server: routes responses to pending call channels, drains stderr. |
| **Subprocesses** | persistent Python wake helpers (`<data>/wake-venv/bin/python <data>/tools/wake_custom.py --model-dir <data>/models/wake-custom --feature-dir <data>/models/wake-oww` or `… wake_kws.py --model-dir <data>/models/kws …`, dropped while a turn/training is active and respawned on the next idle session), the one-shot wake trainer (`wake_train.py`, plus `edge-tts`/`piper`/`ffmpeg` for optional synthetic samples and `curl`/`wget` + `uv`/`pip` for missing feature models/`onnxruntime`), `python3`/`bash` skill runners, `bash` tool commands, Piper, `edge-tts`, `playerctl`, `pactl`, `wl-copy`/`wl-paste`, MCP server children; for scheduled alerts: `notify-send` (desktop notification), `canberra-gtk-play` or `paplay` (sound); for media preview and `baca_file` ingestion: `ffmpeg`/`ffprobe` (audio/video metadata, audio extraction, previews), `pdfinfo`/`pdftotext`/`pdftoppm`/`pdftocairo` (PDF preview + `baca_file` text/scan pages), `7z`/`7zz`/`7za` (7z archive listing/extraction), `soffice`/`libreoffice` (Office → PDF when installed), `python3` (Office/EPUB/email/archive text extraction), `magick`/`convert` (AVIF/HEIC and other image fallback), `mpv`/`xdg-open` (open external); `niri` (artifact placement). libmpv itself is dlopen'd in-process, not a child process. |

All shared UI state lives behind `Arc<Mutex<SharedState>>`; the worker requests repaints through `egui::Context::request_repaint()`. Control messages (`Stop`, `StartListening`, `UserText`) are pumped between 40 ms polls while blocking operations run, which is what makes interruption and approval prompts responsive. Approvals use a per-request channel: the worker posts a `ConfirmRequest`, the UI resolves it, and the worker blocks (while still servicing Stop/Shutdown) until approved, rejected, cancelled, or timed out.

### Data flow

```
 niri keybind ──> `xyrion trigger` ──(unix socket)──> IPC thread ──BackendMsg::StartListening──┐
 in-app Mic button ──────────────────────────────────────────────────────────────────────────┤
 typed message / `xyrion ask "..."` ──(socket or UI)──> BackendMsg::UserText ─────────────────┤
                                                                                               v
 mic ──> cpal capture ──> RMS VAD + silence trim ──> STT: Gemini → Groq → Whisper (local) ──> transcript ──> worker turn loop
                                                                                               │
                                               ┌───────────────────────────────────────────────┤
                                               │  system prompt = persona + time + skills-first policy
                                               │                  + skill catalog + tool rules
                                               │                  + memory facts + latest Inbox
                                               v
                                     LLM API (OpenAI-compatible; text/tool results + baca_file image attachments when vision=true; no audio)
                                               │  tool_calls
                                               v
              tools: files (diff/backup) · bash · web (MCP donsetch/fallback) · browser (MCP bladebro)
                     baca_file ingest (text + images/scans → vision) · system/app/clipboard/notes · memory · scheduled jobs (jobs) · skills
                     tampilkan → artifact window (Markdown or media preview / gallery)
                                               │  tool results (bounded) + queued vision images after the round → next LLM round
                                               v
                                     final reply ──> Chat + SQLite messages + Activity
                                               ├──> Piper (local) ──> cpal/pw-play ──> speakers (if voice enabled)
                                               ├──> artifact window (show:true) / artifact windows from tampilkan
                                               └──> detached memory extraction (if enabled)

 UI thread <── SharedState (Arc<Mutex>) + repaint ── worker / IPC thread
 UI media threads ──> mpsc + repaint ──> media viewer / inline chat images (local files + http(s) URLs only)
```

Key points:

- **Audio stays local by default; cloud STT is opt-in.** With no STT keys (or `voice.stt_provider = "local"`), recording, wake detection (custom model, KWS helper, or Whisper fallback), and Whisper transcription all stay on your machine and no audio is uploaded. If you configure a Gemini or Groq key, the recorded utterance WAV (`audio.wav`, 16 kHz mono) is sent to that provider for transcription; the transcript then travels with the normal text data — conversation, tool args/results, and prompts — to the LLM endpoint you configure. The wake helpers listen locally and are not cloud services.
- **Wake training is local, except optional synthetic TTS text.** Training recordings (`wake-training/`) and the trained model (`models/wake-custom/`) stay under `~/.local/share/xyrion/`. Training runs on local CPU (`numpy` + `onnxruntime` + the two openWakeWord feature models); if synthetic samples are enabled, Edge TTS receives only synthetic phrase/sentence **text** (never recordings) and Piper runs locally. `WakeTrainStart` adds no chat message and calls no LLM; while training runs, wake listening and new listening/text turns are blocked. **Delete model** removes the model and its recordings. See [Wake word training (in-app)](#wake-word-training-in-app).
- **Media previews stay local unless the source is an `http(s)` URL.** Local previews are display-only: decode/playback runs in-process or through local tools (`ffmpeg`, poppler, LibreOffice/Python, ImageMagick, libmpv), and remote URLs are downloaded only when a preview or inline image references them (into the bounded `media-cache`). Dropped files and inline-image clicks send `BackendMsg::OpenMedia` to the worker, which validates the paths and adds a media artifact **without** starting an LLM turn. `tampilkan` does not send file contents to the model.
- **File reading (`baca_file`) does send content to the model.** Extracted text goes to the LLM as a tool result; when the active profile has `vision = true`, image files and rendered scanned-PDF pages are queued (`pending_images`) and attached as `image_url` inputs **after all tool results of that round** (≤ 6 per call, ≤ 8 per round); audio/video audio is transcribed through the configured STT chain (cloud when keys are set, else local Whisper). The file reads themselves are local (plus local helper subprocesses); nothing is uploaded except as part of the model/STT request. See [Native file reading and vision](#native-file-reading-and-vision-baca_file) and [Privacy & security](#privacy--security).
- **Tool execution is synchronous inside the turn**: the worker runs each tool call, logs it to Activity, appends the result to the turn messages, and calls the model again (up to `max_tool_iterations`, default 12, max 10000). The Settings → LLM → Limits fields accept free typed input: click the number and type any value (iterations 1–10000, request timeout 5–86400 s = 24 h); the UI, config normalizer, worker and HTTP client all share the same bounds, so a value like 999 or 3600 is not silently reduced.
- **Background turns** (`TurnMode::Background`) reuse the same loop without chat messages, state changes, TTS, or confirmations; the system prompt adds a "background job" section. They are used by `inbox`/`notify` and `routine` jobs; scheduled `chat`/`ask` jobs reuse the foreground user-turn path (`TurnMode::User`) with a wrapper prompt that is not persisted as a user message (see [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox)).
- **Confirmation** happens inside the tool dispatch (`require_permission`), before the side effect. Skill management uses `require_skill_manage`, which also considers `skills.auto_create` / `skills.auto_update`.

### Storage

- **Config:** `~/.config/xyrion/config.toml` (TOML, mode 0600, atomic replace via temp file). Created from defaults on first GUI launch. A missing or partial file is fine — every field has a default (`#[serde(default)]`).
- **Skills:** `~/.config/xyrion/skills/<slug>/` containing `manifest.json` and the entry file (`run.py`, `run.sh`, or `run.rhai`). Built-ins are materialized on startup/selftest only for files that do not exist; user edits are never overwritten.
- **SQLite:** `~/.local/share/xyrion/xyrion.db` with tables `sessions`, `messages`, `facts`, `notes`, `jobs`, `job_runs`, `inbox`, `usage`. Opened by the worker; if opening fails, the app falls back to an in-memory database and warns that data will not persist. Existing databases are migrated in place on open (`ensure_column`): the v0.8 `jobs` columns (`deliver`, `schedule_kind`, `at_time`, `weekdays`, `month_day`, `cron`, `until`, `remaining`, `notify`, `sound`, `speak`, `show_window`, `last_run_at`, `last_status`, `last_summary`), `job_runs`, legacy `reminder` → `notify`, and old `interval_s > 0` rows → `schedule_kind = 'interval'`.
- **Media cache:** `~/.local/share/xyrion/media-cache/` is created on demand for remote preview downloads (per-kind size caps, oldest-first eviction above 768 MB) and converted Office PDFs under `media-cache/office/`. Safe to delete while Xyrion is not running; files re-download/re-convert as needed.
- **File-ingestion cache:** `baca_file` writes nothing under the config or data directories. Its Office conversion cache lives under the system temp directory (`<tmp>/xyrion-ingest/office`) and is safe to delete. Existing PNGs from the removed built-in screenshot tool (v0.6 and earlier) under the data directory are no longer created or written; they can be deleted safely.
- **Backups:** `~/.local/share/xyrion/backups/` holds previous file contents (named `<timestamp>-<short-id>-<filename>`); `~/.local/share/xyrion/skills-history/<slug>/<timestamp>/` holds previous skill directories (all files). Both are created when the assistant edits/updates.
- **Models and wake runtime:** `~/.local/share/xyrion/models/` (local Whisper fallback model + `ggml-tiny-q5_1.bin` for the legacy/fuzzy wake engine), `~/.local/share/xyrion/models/kws/` (sherpa-onnx KWS model files + default `keywords.txt`), `~/.local/share/xyrion/models/wake-oww/` (openWakeWord v0.5.1 feature models `melspectrogram.onnx` + `embedding_model.onnx`, ~2.4 MB, Apache-2.0), `~/.local/share/xyrion/models/wake-custom/` (personal wake model `model.json` + `metrics.json`, written by the in-app trainer), `~/.local/share/xyrion/wake-training/` (local training recordings, one `<timestamp>/{pos,neg}/` directory per run), `~/.local/share/xyrion/models/piper/` (Piper voice + config), `~/.local/share/xyrion/wake-venv/` (dedicated Python venv for the wake helpers: `sherpa-onnx` + `numpy` + `onnxruntime`), and `~/.local/share/xyrion/tools/wake_kws.py` + `wake_kws_keywords.txt` + `wake_common.py` / `wake_train.py` / `wake_custom.py` (helpers materialised from the binary at runtime, plus the active phrase's KWS keyword lines).
- **Logs:** the app writes operational messages to stderr (terminal) and records user-visible events in the Activity tab; there is no separate rotating log file in this release. Cloud STT failures are logged to stderr as `xyrion stt: cloud gagal (...)` with API keys redacted.

### Skills format (quick view)

```json
{
  "name": "waktu_salat",
  "description": "Jadwal salat lima waktu untuk kota di Indonesia…",
  "lang": "python",
  "entry": "run.py",
  "params": {
    "type": "object",
    "properties": { "kota": { "type": "string" }, "tanggal": { "type": "string" } },
    "required": ["kota"]
  },
  "timeout_s": 20,
  "requires": ["network"],
  "version": 1,
  "changelog": ["v1: initial built-in: five daily prayers via Aladhan API (method 20, Kemenag RI)"],
  "source": "builtin",
  "enabled": true
}
```

- `name` is the skill's identifier (slug): lowercase ASCII letters, digits, and underscores, max 40 chars; the directory name is the slug. Unknown fields are ignored; optional fields have defaults (`params` → empty object, `timeout_s` → 15, `version` → 1, `source` → `learned`, `enabled` → true).
- `lang` ∈ `python` | `bash` | `rhai`; `entry` must match (`run.py` / `run.sh` / `run.rhai`).
- All languages share the same contract: **stdin = JSON object of arguments → stdout = human-readable result (or JSON), exit code ≠ 0 + stderr = error** returned to the model to fix.
- `requires` is informational metadata (`["network"]` for the two network skills; inferred for learned skills). It is not a sandbox or an enforcement mechanism.
- The full manifest reference, Rhai host functions, auto-create/update lifecycle, and security notes are in [Skills](#skills).

### MCP (stdio)

MCP servers are child processes speaking newline-delimited JSON-RPC 2.0 over stdin/stdout (Content-Length framing is tolerated on reads). On the first LLM request, Xyrion starts each enabled server, performs `initialize` (protocol `2024-11-05`) and `notifications/initialized`, lists tools, filters by allowlist, maps names, and merges them with the built-in tool list. A `tools/call` is routed back to the owning server; non-tool messages and stderr are drained. On `SettingsChanged`, shutdown, or a dead connection, the client is dropped (child killed) and reconnected lazily. See [MCP integration](#mcp-integration).

---

## Requirements

- **OS:** Linux (x86_64). Wayland is the primary target (developed on niri); X11 sessions are expected to work through the windowing stack.
- **Audio:** PipeWire or PulseAudio (for `cpal` capture/playback, plus `pactl`/`pw-play` fallbacks).
- **Hardware:** CPU-only is fine — no GPU is required. **16 GB RAM recommended** (Whisper `small` q5_1 is ~181 MB on disk and needs a few hundred MB while running; the Rust release build is also memory-hungry). A microphone and speakers/headphones for voice; everything works with typed input and text output without them. Cloud STT needs no local model; the wake helpers are small Python processes. In-app wake training runs on CPU (~1–2 minutes for a 24×2 s + 25 s session with synthetic samples, ~12–15 s without); the custom runtime costs ~141 ms CPU per audio-second.
- **Disk:** a few GB free for the Rust toolchain and release build artifacts, plus ~285 MB of models (Whisper `small` ~181 MB + `tiny` ~31 MB + Piper voice ~60 MB + KWS ~5.3 MB + openWakeWord feature models ~2.4 MB), a wake Python venv (`sherpa-onnx` + `numpy` + `onnxruntime`), a personal wake model (~126 KB), and training recordings (~2.3 MB per 24+25 s session; kept until deleted).
- **Build toolchain:** Rust (installed by `install.sh` via rustup if missing), `clang`, `cmake`, `pkg-config`/`make`, ALSA headers, `libxkbcommon`, Wayland, and X11 headers. `install.sh` installs these for Arch/pacman, Debian/apt, Fedora/dnf, and openSUSE/zypper. rustls is used for TLS, so OpenSSL headers are not needed. Media preview adds no new system build dependency: `image` gains native codec features and libmpv is loaded at runtime.
- **Speech recognition & wake runtime:**
  - **Cloud STT (optional):** network access plus a Gemini key (Google AI Studio, free tier) and/or a Groq key (free tier); no local model or key is required when you use local Whisper only.
  - **Local Whisper fallback:** the existing Whisper GGML model (`ggml-small-q5_1.bin`, downloaded by `install.sh`). This is the safety net for cloud failures and the only engine with no keys; it is CPU-only and slowest on low-power laptops.
  - **Wake stack (KWS + in-app custom training):** run `scripts/setup-wake-kws.sh` once (or `install.sh`, which calls it; `--no-wake-kws` skips it). It needs network once, `curl`/`wget`, `tar` with bzip2 support, and Python 3.11+ with venv/pip (or `uv`); it installs the KWS model (~5.3 MB under `<data>/models/kws`), the openWakeWord v0.5.1 feature models (~2.4 MB under `<data>/models/wake-oww`), the custom-model/training directories, and the venv (`<data>/wake-venv`, `sherpa-onnx` + `numpy` + `onnxruntime`). In-app wake training needs that venv; optional synthetic TTS samples additionally use `edge-tts` + `ffmpeg` (online) and `piper` + voice models (local). Without the stack, Auto falls back to the Whisper tiny wake model (`ggml-tiny-q5_1.bin`, ~31 MB) or the STT model.
- **Runtime helpers (optional but recommended):** `python3` (stdlib only; required for Python skills, `selftest`, the `baca_file` EPUB/email/archive helpers, and the Office preview/ingestion fallback), `fc-list`/fontconfig (UI fonts), `wl-clipboard` (clipboard), `playerctl` and `pactl` (media/volume), `pw-play` (TTS fallback), `notify-send` (`libnotify`) for scheduled desktop notifications, `canberra-gtk-play` (`libcanberra`) or `paplay` (PulseAudio/PipeWire) for scheduled alert sounds (missing ones skip that channel; `canberra-gtk-play` falls back to `paplay`), `donsetch` and `bladebro` (optional MCP servers for web/browser; web search/fetch have built-in fallbacks), `uv` or `pip` (Piper installation and the wake KWS venv), `curl`/`wget` + `tar` (model downloads).
- **Media preview and file-reading tools (optional; previews degrade gracefully and `baca_file` returns actionable errors without them):** `ffmpeg` + `ffprobe` (audio/video metadata, audio extraction for transcription, previews, Google/Edge TTS — the same TTS pipeline speaks scheduled `notify`/`chat`/`ask`/`routine` alerts when `speak` is effective; `install.sh` installs `ffmpeg` best-effort), `poppler-utils` (`pdfinfo`, `pdftotext`, `pdftoppm`/`pdftocairo` for PDF previews and `baca_file` PDF text/scan pages), `7z`/`p7zip-full` (7z archives in `baca_file`), `mpv` plus `libmpv` (`libmpv.so.2` for embedded video; `mpv` CLI for the external fallback), ImageMagick (`magick`/`convert`; optional fallback for AVIF/HEIC/other images in previews and `baca_file`), and `xdg-open` (open external). Missing PDF/video/image tools produce an error card with **Open** / **Open in mpv** in the viewer; missing `baca_file` helpers return an actionable error naming the tool/package. LibreOffice is **not required** for modern Office (the Python-stdlib fallback runs); legacy `.doc`/`.xls`/`.ppt` need LibreOffice or conversion.
- **Network:** required for the LLM API, cloud STT when a key is configured (the recorded utterance audio is sent to Gemini/Groq), the two network skills, online TTS (Google/Edge by default), remote media URLs, and installation/setup downloads (Whisper, Piper, KWS model, PyPI packages for the wake venv). Local previews, local tools, skills, local Piper TTS, local Whisper fallback, and KWS wake detection work offline (once installed).

---

## Installation

### Automatic: `./install.sh`

From a clone of the repository:

```bash
git clone https://github.com/xiryuudev/xyrion.git
cd xyrion
./install.sh
```

`install.sh` is a plain Bash script (`set -euo pipefail`), safe to re-run, and never removes user data. It:

1. Verifies Linux, finds the repository, and detects the package manager (`pacman`, `apt-get`, `dnf`, `zypper`).
2. **Installs missing build dependencies** — only if the toolchain/headers look incomplete — for the detected manager:
   - Arch: `base-devel clang cmake pkgconf alsa-lib libxkbcommon wayland libx11`
   - Debian/Ubuntu: `build-essential clang cmake pkg-config libasound2-dev libxkbcommon-dev libwayland-dev libx11-dev`
   - Fedora: `gcc clang cmake make pkgconf-pkg-config alsa-lib-devel libxkbcommon-devel wayland-devel libX11-devel`
   - openSUSE: `gcc clang cmake make pkg-config alsa-devel libxkbcommon-devel wayland-devel libX11-devel`
   
   Uses `sudo` only when not already root; if neither root nor `sudo` is available it warns and continues.
3. **Installs Rust** via `rustup` (`--profile minimal`) if `cargo` is not on `PATH`.
4. **Builds** with `cargo build --release` and installs the binary to `~/.local/bin/xyrion` (atomic replace, so a running instance is not corrupted).
5. Creates config/data directories: `~/.config/xyrion` (+ `skills/`), `~/.local/share/xyrion/{models,models/piper,backups,skills-history}`.
6. **Downloads the Whisper models** to `~/.local/share/xyrion/models/`: the STT model `ggml-small-q5_1.bin` (~181 MB; used as the local fallback) and the wake fallback model `ggml-tiny-q5_1.bin` (~31 MB); each is skipped if the file already exists. Models are always checked, even with `--no-deps`.
7. **Sets up the wake-word stack** (best effort): runs `scripts/setup-wake-kws.sh`, which downloads the sherpa-onnx KWS model archive (~33 MB) and extracts only the four needed files (~5.3 MB) into `~/.local/share/xyrion/models/kws/`, writes a default `keywords.txt`, downloads the openWakeWord v0.5.1 feature models (`melspectrogram.onnx` ~1.1 MB + `embedding_model.onnx` ~1.3 MB; Apache-2.0) into `~/.local/share/xyrion/models/wake-oww/`, creates `models/wake-custom/` and `wake-training/`, creates the dedicated venv `~/.local/share/xyrion/wake-venv/` with `sherpa-onnx` + `numpy` + `onnxruntime` (via `uv` or `python3 -m venv` + pip), and verifies `wake_kws.py`, `wake_custom.py --help`, and the feature models. Failures are **warnings**, not fatal: Auto falls back to Whisper tiny automatically; `--no-wake-kws` skips this step (which also disables in-app wake training until you run the setup script).
8. **Installs Piper TTS** (best effort): tries `uv tool install piper-tts` when `uv` is available, otherwise falls back to a virtualenv at `~/.local/share/xyrion/piper-venv` with `pip install piper-tts`; links `~/.local/bin/piper` if needed. Then downloads the Indonesian voice `id_ID-news_tts-medium.onnx` + `.onnx.json` (~60 MB) to `~/.local/share/xyrion/models/piper/`, skipping existing files. Failures here are **warnings**, not fatal — the app still runs without TTS and prints manual instructions.
9. **Optionally installs helper tools** (best effort, only if missing): `ffmpeg` (TTS + audio/video preview and audio extraction), `wl-clipboard` (`wl-copy`/`wl-paste`), `playerctl`, `pipewire` (`pw-cli`), `libnotify` (`notify-send`; used by scheduled job alerts when the effective `notify` flag is on — `notify`/`chat`/`ask`, and `routine` with `deliver` `notify`/`chat`; in-app toasts and Inbox badges always exist). It asks first when run interactively; skipped entirely with `--no-deps`. `canberra-gtk-play` and `paplay` are **not** installed by `install.sh` (they come from libcanberra / PulseAudio-PipeWire); `notify-send` also needs a running desktop notification daemon. `grim` is **not** installed (the built-in screenshot tool and its dependency were removed in v0.7). Poppler, `7z`/p7zip, mpv/libmpv, LibreOffice, and ImageMagick are **not** installed by `install.sh`; install them with your package manager if you want PDF reading/previews, 7z archives, embedded video, legacy Office, or AVIF/HEIC images. Modern Office reading and previews work without LibreOffice via the Python-stdlib fallback.
10. Installs the **desktop entry** (`~/.local/share/applications/xyrion.desktop`) and the **PNG icon set** (`~/.local/share/icons/hicolor/<size>x<size>/apps/xyrion.png` for 16/24/32/48/64/128/256/512 px; removes any stale `scalable/apps/xyrion.svg` from older installs), runs `update-desktop-database` / `gtk-update-icon-cache` when available (errors ignored), and with `--autostart` installs `~/.config/autostart/xyrion-autostart.desktop`.
11. Prints a PATH notice when `~/.local/bin` is not in your `PATH`, and next steps (API key, `xyrion`, `xyrion selftest`, niri keybind).

Flags:

| Flag | Effect |
|---|---|
| `--autostart` | Also install the XDG autostart entry (start Xyrion at login). |
| `--no-deps` | Skip system package installation (build deps and optional helper tools). Rust, build, models, Piper, desktop entry still run. |
| `--no-wake-kws` | Skip the optional wake-word stack (sherpa-onnx KWS, openWakeWord feature models, `onnxruntime`, custom-model/training dirs). The wake word then falls back to Whisper tiny and in-app wake training is unavailable; re-run `./scripts/setup-wake-kws.sh` later to enable KWS + the personal trainer without reinstalling. |
| `--help` | Show usage and exit. |

Environment overrides respected by the installer and the app: `XYRION_CONFIG_DIR`, `XYRION_DATA_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`.

> **MCP servers are not installed by `install.sh`.** `donsetch` and `bladebro` are separate, optional tools. If they are not installed, the default config still lists them as enabled: `xyrion` simply works without them (`web_search`/`web_fetch` use the built-in fallback, `web_crawl` and `browser_*` are unavailable), and `xyrion selftest` reports each missing binary as `SKIP` + a `WARN` line while still exiting successfully. Install them so they resolve on `PATH`/`~/.cargo/bin`/`~/.local/bin`, or set `enabled = false` on the servers you do not use.

### Manual build

```bash
# 1. System packages (example: Arch / CachyOS)
sudo pacman -S --needed base-devel clang cmake pkgconf alsa-lib libxkbcommon wayland libx11

# 2. Rust (if not installed)
curl --proto '=https' --tlsv1.2 -sSf https://rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"

# 3. Build and install the binary
cargo build --release
install -Dm755 target/release/xyrion ~/.local/bin/xyrion

# 4. Directories
mkdir -p ~/.config/xyrion ~/.local/share/xyrion/models/piper

# 5. Whisper models: STT local fallback (~181 MB) + tiny wake fallback (~31 MB)
curl -L --fail -o ~/.local/share/xyrion/models/ggml-small-q5_1.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin
curl -L --fail -o ~/.local/share/xyrion/models/ggml-tiny-q5_1.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny-q5_1.bin

# 6. Wake-word stack: KWS + openWakeWord feature models + venv (recommended; needs network + Python 3.11+/uv)
./scripts/setup-wake-kws.sh

# 7. Piper TTS + Indonesian voice (optional for TTS)
uv tool install piper-tts           # or: pipx install piper-tts / a venv with pip install piper-tts
curl -L --fail -o ~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx \
  https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx
curl -L --fail -o ~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx.json \
  https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium/id_ID-news_tts-medium.onnx.json

# 8. Optional desktop integration
mkdir -p ~/.local/share/applications
cp packaging/xyrion.desktop ~/.local/share/applications/
for s in 16 24 32 48 64 128 256 512; do
  install -Dm644 assets/icons/xyrion-$s.png \
    ~/.local/share/icons/hicolor/${s}x${s}/apps/xyrion.png
done
gtk-update-icon-cache -q -t ~/.local/share/icons/hicolor 2>/dev/null || true
```

The Whisper file name is **`ggml-small-q5_1.bin`** (not `q5_0`, which is not available at that Hugging Face path). Default model locations are resolved automatically when `voice.stt_model` / `voice.tts_model` / `audio.wake_model` are empty; all can be overridden in Settings or `config.toml` (`~` is expanded). `scripts/setup-wake-kws.sh` installs the KWS model to `~/.local/share/xyrion/models/kws/`, the openWakeWord feature models to `~/.local/share/xyrion/models/wake-oww/`, creates `models/wake-custom/` + `wake-training/`, and its venv (`sherpa-onnx` + `numpy` + `onnxruntime`) to `~/.local/share/xyrion/wake-venv/`; if you skip step 6, wake-word spotting falls back to `ggml-tiny-q5_1.bin` (or the STT model) and in-app wake training is unavailable, so keep the tiny model from step 5 and run the setup script when you want KWS or the personal trainer. Cloud STT needs no model download — just a Gemini/Groq key (see [Quick start → Speech recognition keys](#2-speech-recognition-keys-optional)).

piper-tts 1.9.x publishes `cp39-abi3` wheels (works on Python 3.9+, including Python 3.14). The PyPI package provides the `piper` executable and `python -m piper.download_voices`; Xyrion invokes `piper -m <voice.onnx> -f <out.wav>` with text on stdin, and tolerates older CLI flags automatically.

For media preview and `baca_file` file reading, add the optional system tools you want (for example on Arch: `sudo pacman -S ffmpeg poppler p7zip mpv imagemagick`; Debian/Ubuntu: `sudo apt install ffmpeg poppler-utils p7zip-full mpv imagemagick`). Building needs none of them: `ffmpeg`/`ffprobe` enable audio + video metadata/posters, audio extraction for transcription, and audio decode; `poppler-utils` enables PDF previews and `baca_file` PDF text/scan pages (`pdfinfo`, `pdftotext`, `pdftoppm`/`pdftocairo`); `7z` enables 7z archive reading; `libmpv` (`mpv`) enables embedded video (with the `mpv` CLI as fallback); ImageMagick enables AVIF/HEIC fallback; and `python3` (already needed for skills) runs the Office text-extraction fallback when LibreOffice is absent and powers the EPUB/email/zip/tar archive helpers. For scheduled job alerts, install `libnotify` (`notify-send`; also installed best-effort by `install.sh`) plus a desktop notification daemon, and `libcanberra` (`canberra-gtk-play`) or `pulseaudio-utils`/PipeWire's `paplay` for the sound channel; without them that alert channel is skipped.

---

## Quick start

### 1. Get an LLM API key

Create a DeepSeek API key at <https://platform.deepseek.com> (or use any OpenAI-compatible provider: OpenAI, OpenRouter, a local server, …).

Set it in either of these ways:

- **Settings → AI / LLM**: paste it in the active profile's **API key** field (masked, with show/hide). Click Save. Stored in `~/.config/xyrion/config.toml` (mode `0600`).
- **Environment variable** (used when the profile's key is empty):

  ```bash
  export DEEPSEEK_API_KEY="sk-..."   # profiles whose name contains "deepseek"
  # or: export XYRION_API_KEY="sk-..."   # any profile
  # or: export OPENAI_API_KEY="sk-..."   # non-deepseek profiles
  ```

  Put it in your shell profile or niri environment (`environment { ... }`), not in the repo.

To use another provider, add a profile in Settings → AI / LLM: set **Base URL** to the endpoint root (e.g. `https://api.openai.com/v1`), the model name, and flags for tool/vision support. Enable **Supports vision (images & scans)** only for a model that accepts `image_url` content parts — it is what lets `baca_file` attach images and scanned PDF pages to the model. The endpoint must be OpenAI Chat Completions compatible (`POST <base_url>/chat/completions`).

### 2. Speech recognition keys (optional)

Speech recognition works **without any key** (local Whisper), but it is slower and less accurate on CPU. Adding free keys enables the cloud path: with `voice.stt_provider = "auto"` (default), Xyrion tries **Gemini Transcribe 1** first, then **Groq Whisper**, then local Whisper — the first success wins, and every cloud failure falls back to the next link. You can add either key or both.

**Gemini Transcribe 1 (primary — Google AI Studio, free, no credit card):**

1. Open <https://aistudio.google.com/> and sign in with a Google account.
2. Choose **Get API key** / **API keys** → **Create API key**.
3. Copy the key (it starts with `AIza…`).
4. Paste it into **Settings → Voice → Speech recognition → Gemini API key** (masked; use the Show toggle to inspect it), or export `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) when the config field is empty. Click **Save changes**.
   - Model: `gemini-transcribe-1` (override with `voice.stt_gemini_model`).
   - Indonesian: set **STT language** to `id` (maps to `id-ID`); `auto` lets Gemini detect. Gemini Transcribe 1 supports up to 93 languages incl. Indonesian, code-switching, and custom vocabulary up to 1000 terms.
   - Free tier: **30 requests/min, 100k tokens/min, 300 requests/day**. **Free-tier content is used by Google to improve its products**; the paid tier ($1.25 per 1M audio tokens, ~$0.19/hour) avoids that. If that is a concern, use Groq and/or local Whisper (`stt_provider = "groq"` or `"local"`), or the paid tier.

**Groq Whisper (backup — free):**

1. Open <https://console.groq.com/> and sign in.
2. Go to **API Keys** → **Create API Key**.
3. Copy the key (it starts with `gsk_…`).
4. Paste it into **Settings → Voice → Speech recognition → Groq API key** (masked), or export `GROQ_API_KEY` when the config field is empty. Click **Save changes**.
   - Model: `whisper-large-v3` (override with `voice.stt_groq_model`).
   - Free tier (per Groq's docs; limits may change): **10 requests/min, 100 requests/day, 1.8K audio seconds/hour, 7.2K audio seconds/day**.
   - Used automatically when Gemini fails or is rate-limited, or when no Gemini key is set.

**Custom vocabulary:** fill **Settings → Voice → Speech recognition → Custom vocabulary** with comma- or newline-separated terms — course codes, campus terms, lecturer names (`Xyrion, UAA009, G2-20, Pemrograman Aplikasi Bisnis, …`). Terms are trimmed, de-duplicated case-insensitively, and capped at 1000; they are sent as Gemini `custom_vocabulary` and appended to the Groq prompt (`Istilah: …`; the whole prompt is capped at 900 chars). This is a cloud-only feature — the local fallback uses `voice.stt_initial_prompt` only.

**If you add no keys:** `stt_provider = "auto"` finds no cloud provider and uses local Whisper only — fully offline, audio never leaves the machine, but CPU-only. On a Ryzen 7 PRO 5850U, `small` + `id` took ~11–13 s for a 5–15 s utterance, `base` in auto ~7–10 s with noticeably worse accuracy, and `large-v3-turbo` ~50–96 s (not viable). A smaller local model (`ggml-base-q5_1.bin`, ~57 MB) is a faster but less accurate fallback; see [Voice input, wake word, and speech-to-text](#voice-input-wake-word-and-speech-to-text).

**Storage & privacy:** keys entered in Settings are stored in `~/.config/xyrion/config.toml` (mode `0600`); env vars are an alternative. They are never passed to skills or bash subprocesses, and cloud-STT errors are logged with keys redacted. **When a cloud provider is used, the recorded utterance WAV is sent to that provider**; with no keys or `stt_provider = "local"`, recorded audio stays on your machine.

**Verification status:** Gemini/Groq handling is covered by 26 mock-server unit tests and one end-to-end run through the real app against a local mock Gemini endpoint (wake KWS → record → mock Gemini → mock LLM → chat). **Automated tests make no live API calls.** Manual live probes verified real Gemini STT on an Indonesian WAV and MP4 through `baca_file` (see [Native file reading and vision](#native-file-reading-and-vision-baca_file)); the KWS wake path is mock-verified only (the v0.9 custom-model wake → STT → LLM → chat path was verified live end-to-end on 2026-12-20) and Groq live calls were not part of the manual checks. If a provider rejects a request, the failure is logged and the app falls back (Groq → local Whisper); see [Troubleshooting](#troubleshooting).

### 3. Launch

```bash
xyrion
```

The compact orb appears (420 px by default, dark, borderless, always-on-top requested). Use the **Dashboard** button or the expand toggle in the title bar to open the full dashboard; double-clicking the title bar also toggles the view. The first launch writes `~/.config/xyrion/config.toml` and materializes the four built-in skills into `~/.config/xyrion/skills/`.

Basic flow:

- **Talk:** bind a key to `xyrion trigger` (below) or click **Mic**. Speak after the orb turns cyan/Listening; pause ~0.8 s to finish. The utterance is transcribed (cloud when keys are configured, otherwise locally), the model thinks and runs tools, and the reply is spoken (online Google Translate TTS by default, falling back to Edge/Piper).
- **Hold-to-talk (v0.21):** hold `lctrl+lalt` (configurable `[audio] hold_keys`, default `lctrl+lalt`; empty disables; restart the app after editing config) anywhere to show the orb in Listening. The recording ignores pauses/silence and ends when you release the keys (60 s safety cap if the keys get stuck); its Live STT transcript goes to the AI. **Esc** while holding cancels (release sends nothing); clicking **X** on the orb's live transcript bubble also cancels listening. The app reads `/dev/input/event*` read-only for this, so the user must be in the `input` group (already true on this machine); no niri keybind or kanata change is needed because niri keybinds only fire on key press, not release.
- **Type:** open the dashboard → **Chat**, type, and press Enter (Shift+Enter for a newline). The reply is spoken too when voice mode is on. **New chat** in the Chat header starts a fresh session.
- **Wake word:** while Xyrion is idle, say **"Hei Xyrion"** (default `audio.wake_phrase`) to wake it; a personal model trained in **Settings → Voice & wake → Wake word training** (24× the phrase + 25 s of negatives, ~3 minutes) is used first, with the KWS model and Whisper tiny as automatic fallbacks. See [Wake word training (in-app)](#wake-word-training-in-app).
- **Interrupt:** the **Stop** button or `xyrion stop` always cancels speech and the current request. A new trigger/ask while Xyrion is speaking cuts the voice and starts the new request when `audio.barge_in` is true (default); otherwise it waits until the speech finishes. Esc rejects a pending approval modal.

### 4. Bind a niri hotkey

Add to `~/.config/niri/config.kdl`:

```kdl
binds {
    // Push-to-talk: start listening + summon the orb in the running Xyrion instance.
    Mod+Shift+Space { spawn "xyrion" "trigger"; }

    // Stop / panic: cancel speech + request, clear the overlay and hide the orb.
    Mod+Shift+O { spawn "xyrion" "stop"; }
}
```

(v0.10 ships with these two binds added to this machine's `~/.config/niri/cfg/keybinds.kdl`, with a backup next to it. If you prefer `Mod+Space`, keep only one of the two.)

Pick keys that do not collide with your existing binds. `xyrion trigger` sends a one-line command to the running app over the Unix socket and returns `listening`; if the app is not running it prints `xyrion is not running (...)` and exits non-zero, so you can also wrap it in a launcher/notification rule.

Keep the orb floating and above other windows with a niri window rule (Wayland compositors decide stacking; the app's always-on-top request is a hint):

```kdl
window-rule {
    match app-id="xyrion"
    open-floating true
    default-floating-position x=24 y=24 relative-to="top-right"
    // opacity 0.94   // optional, if your compositor supports it
}
```

The window's app-id is `xyrion`; confirm with `niri msg windows` if your setup reports something else and adjust `match app-id`. See [Troubleshooting](#troubleshooting) for Wayland caveats.

### 5. CLI commands

```text
xyrion                 Launch the desktop app
xyrion trigger         Tell the running app to start listening (bind this to a hotkey)
xyrion toggle          Start listening when idle, stop when active
xyrion ask <text>      Send a text request to the running app (reply is spoken if voice mode is on)
xyrion stop            Stop speaking / cancel + clear overlay + hide orb (panic)
xyrion orb <cmd>       show|hide|toggle|pin|unpin|reset|act <x> <y>|bubble|state <s>|status
xyrion overlay <cmd>   ping|status|clear|suspend <ms>|image <path>|gallery <paths…>|document <path> [title]|show '<json>'
xyrion wake <cmd>      status|log [n]|test <wav>|wrong [note]|miss [note]
xyrion inbox <cmd>     list|read <id>|read-all|clear
xyrion doctor [opts]   Health checks (--disk, --clean [--apply], --json)
xyrion backup [now|list]  Backup DB/config/skills/wake model (default /mnt/xiryuudrive/xyrion-backup)
xyrion restore <id>    Restore a backup (app must be closed; pre-restore copy is kept)
xyrion selftest        Run non-interactive backend checks
xyrion --version       Print version
xyrion --help          Show help
```

`trigger`, `toggle`, `ask`, and `stop` talk to the running app over `$XDG_RUNTIME_DIR/xyrion.sock` (mode `0600`; falls back to `/tmp/xyrion-$USER.sock` when `XDG_RUNTIME_DIR` is unset). Replies are `listening`, `stopped`, or `queued`; `ping` returns `pong` (protocol-level).

Examples:

```bash
xyrion trigger                 # start a voice session (push-to-talk)
xyrion ask "remind me to stretch in 10 minutes"
xyrion ask "what's the weather in Bandung?"   # typed, spoken reply
xyrion stop                    # barge-in / cancel current request or speech
xyrion toggle                  # one-key start/stop
xyrion orb show                # summon the floating orb (window_mode="orb")
xyrion overlay image ~/Pictures/foto.png   # show an image on the layer-shell overlay
xyrion wake wrong "bukan aku"  # save the ring buffer as a false-trigger hard negative
xyrion wake test /tmp/fan.wav  # replay a WAV through the wake helper
xyrion inbox list               # list Inbox items with #ids
xyrion doctor --disk           # disk/cache report
xyrion backup now              # backup to /mnt/xiryuudrive/xyrion-backup
```

### 6. Self-test

```bash
xyrion selftest
```

`selftest` is non-interactive and makes **no network requests and no LLM calls** (no API key needed). It prints `PASS ...` lines and ends with `All checks passed.` It covers:

- config load (never creates a config file) and directories;
- opening the real SQLite database and listing facts/jobs;
- built-in skill materialization (`time`, `waktu_salat`, `cuaca`, `dadu` into the real `~/.config/xyrion/skills/`, restoring only missing files);
- running `time` (Python) and `dadu` (Rhai sandbox + `random_int`), including `{"sisi": 20}`;
- system prompt assembly: skills-first policy, the four-skill catalog, memory/Inbox/background-job sections;
- sensitive-path guard (`~/.ssh`, `~/.config/xyrion` blocked; `~/Documents/...` allowed) and bash hard blocks (`rm -rf /`, `mkfs`, `dd if=`, fork bomb, shutdown/reboot, reading `~/.ssh/id_rsa`, writing config), plus safe commands that must pass;
- diff + backup + rollback for files and the skill create/update/rollback lifecycle (in temp directories);
- clean skill environment (only `PATH`, `HOME`, `LANG`, `TMPDIR` — no secrets);
- LLM request construction (endpoint, tools array, model/messages) and response/fact parsing, offline; the built-in tool list (**24 tools**, including `buat_job`, `ubah_job`, `daftar_job`, `hapus_job`, `jalankan_job`, `tampilkan`, `minta_input`, `tanya_user`, `baca_file`; no `screenshot`) — selftest prints `PASS llm: ... (24 tools, ...)`;
- MCP binary discovery for enabled servers: `PASS` when found, `SKIP` (plus a final `WARN`) when missing — optional, never a failure.

Requirements and caveats for `selftest`:

- `python3` must be available (the `time` skill is Python); that is the only runtime prerequisite.
- `donsetch` and `bladebro` are optional. Missing binaries are reported as `SKIP`/`WARN`; the run still exits 0. Selftest only checks that the binary resolves; it never starts or connects to an MCP server.
- It touches the real config/data directories (idempotent: restores missing built-in skill files, opens/creates `xyrion.db`, uses temp dirs for destructive rollback tests).

---

## Skills

Skills are how Xyrion **learns once and uses forever**. A skill is a small, self-contained program with a manifest and a JSON-schema interface; the assistant sees every enabled skill in its system prompt and calls it as a tool instead of re-researching the same task.

### Built-in skills

Only these four generic skills ship in the repository. They are compiled into the binary (`include_str!`) and materialized to `~/.config/xyrion/skills/<slug>/` on startup/selftest when missing; user edits are never overwritten.

| Slug | Language | Params | Network | What it does |
|---|---|---|---|---|
| `time` | Python | none | no | Current local time and date in Indonesian and English, plus ISO 8601. Uses the system timezone; labels WIB/WITA/WIT for Indonesian zones or the local abbreviation (e.g. JST) / `UTC±HH:MM`. Output example: `Sekarang: Kamis, 17 Desember 2026, pukul 11.11 WIB`. |
| `waktu_salat` | Python | `kota` (required; defaults to Jakarta if empty), `negara` (default `Indonesia`), `tanggal` (`DD-MM-YYYY`, default today) | yes | Five daily prayers (Subuh, Dzuhur, Ashar, Maghrib, Isya) for an Indonesian city from the Aladhan API with method 20 (Kemenag RI). Shows the date (Gregorian + Hijri), timezone, and method name. Uses `https://api.aladhan.com/v1/timingsByCity[/DD-MM-YYYY]?...`; the dated path is used for `tanggal` because the query-param form ignores dates while redirecting to today. |
| `cuaca` | Python | `kota` (required; defaults to Jakarta if empty) | yes | Current weather + today's high/low for a city via Open-Meteo (geocoding → forecast, no API key): temperature, WMO weather description in Indonesian, humidity, wind, daily max/min, and timezone label. |
| `dadu` | Rhai | `sisi` (integer 2–1000, default 6) | no | Virtual dice roll using the sandbox's `random_int(1, sisi)`; returns `Dadu 6 sisi: 4`. Defensive about argument types (int, float, numeric string, invalid → default 6) and clamps out-of-range values. |

Network skills use 12-second HTTP timeouts with clear Indonesian error messages on stderr and a non-zero exit (bad city/geocoding failure, invalid date, timeout, malformed response). Both accept empty args and fall back to Jakarta, while their manifests declare `kota` as required so the assistant asks for a city first.

### Machine-specific skills are intentionally not in the repo

Niri window control, screenshot/screen-look workflows, app/media/volume shortcuts, clipboard snippets, and anything tied to one machine or desktop setup are **not** shipped. The built-in screenshot tool was deliberately removed in v0.7 — there is no built-in screen capture; if you want screenshot or screen-look workflows, create your own skill with `buat_skill` (or use your own tools). Other machine-specific helpers either already exist as built-in tools (`app_kontrol`, `clipboard`, `sistem_info`) or should be local skills created on your machine:

- ask the assistant for something repeatable and let it create a skill (`buat_skill`), or
- write `~/.config/xyrion/skills/<slug>/manifest.json` + entry yourself.

This keeps the repository portable and avoids shipping scripts that only work on the author's setup. Skills live in your config directory and never leave the machine unless you share them.

### Manifest schema

`~/.config/xyrion/skills/<slug>/manifest.json`:

| Field | Type | Required | Default | Notes |
|---|---|---|---|---|
| `name` | string | yes | — | Skill identifier. For built-ins and skills created by the assistant it equals the slug: lowercase ASCII letters, digits, and `_` (other characters become `_`), max 40 chars; `buat_skill` slugifies the name and stores the slug. The directory name is the canonical slug and is what the catalog and `skill_<slug>` tool use; a hand-written manifest keeps its `name` for display/lookup. |
| `description` | string | yes | — | When to use the skill; shown in the catalog and as the tool description (truncated to 260 chars in the prompt, 400 in the manifest). |
| `lang` | `"python"` \| `"bash"` \| `"rhai"` | yes | — | Execution language. |
| `entry` | string | yes | — | Entry file: `run.py` for python, `run.sh` for bash, `run.rhai` for rhai. |
| `params` | JSON Schema object | no | `{"type":"object","properties":{}}` | Argument schema; becomes the `skill_<slug>` tool schema. Include `properties` and `required` as needed. |
| `timeout_s` | number | no | `15` | Per-skill timeout, clamped 1–120 s; falls back to `skills.timeout_s` when 0. |
| `requires` | string array | no | `[]` | Informational metadata, e.g. `["network"]`. Automatically inferred for learned skills; not enforced as a sandbox. |
| `version` | integer | no | `1` | Bumped on every `update_skill`. |
| `changelog` | string array | no | `[]` | Human-readable notes per version (e.g. `"v2: tambah parameter tanggal"`). |
| `source` | `"builtin"` \| `"learned"` | no | `"learned"` | Built-ins use `"builtin"`; created skills use `"learned"`. A built-in that gets updated keeps `"builtin"`; a learned skill keeps `"learned"`. |
| `enabled` | boolean | no | `true` | Disabled skills are hidden from the catalog and tools. |

Unknown fields are ignored. `manifest.json` and the entry file must be valid; a directory that fails to load is skipped with a stderr line (`xyrion skills: lewati '...'`) and does not appear in the Skills tab.

### Language contract

All three languages obey the same interface:

```text
stdin  : one JSON object of arguments (e.g. {"kota":"Bandung","tanggal":"10-12-2026"})
stdout : human-readable text or JSON — the result shown to the model and Activity
exit   : 0 on success; non-zero with a message on stderr = error returned to the model to fix
cwd    : the skill directory (~/.config/xyrion/skills/<slug>/)
```

- **Python** (`run.py`): executed as `python3 <entry>` in the skill directory. Use the standard library only (`urllib.request`, `json`, `datetime`, …); no pip packages are available in the skill environment. Add explicit HTTP timeouts (10–15 s) and handle network errors cleanly.
- **Bash** (`run.sh`): executed as `bash <entry>`; stdin carries the JSON. Good for native commands, but JSON parsing in shell is awkward — prefer Python or Rhai.
- **Rhai** (`run.rhai`): executed in an embedded, sandboxed engine (no OS/filesystem access). Define `fn run(args)`; `args` is a map built from the JSON object. Return a string (used as-is), or a map/array (serialized to JSON); `print()` output is captured and used when the return value is unit/empty. Errors and timeouts are reported to the model.

Rhai host functions available to skills:

| Function | Returns | Notes |
|---|---|---|
| `now()` | string | Local time formatted `YYYY-MM-DD HH:MM:SS`. |
| `http_get(url)` | string | HTTP GET; only `http://` / `https://` URLs; returns the body (trimmed, capped at 400 000 chars). |
| `http_post_json(url, body_json)` | string | POST a JSON body; validates the body as JSON; returns the response body. |
| `json_parse(s)` | map / array / scalar | Parse JSON text into Rhai values. |
| `random_int(min, max)` | integer | Uniform random integer, inclusive on both ends. |

Rhai limits: `eval`, `import`, and `export` are disabled; max 64 call levels; max 2 MB strings; max 20 000 array items; max 5 000 map entries; operation budget scaled from the timeout (250 000 ops/s, capped at 30 000 000); cancellation/deadline checks every few operations. HTTP host functions have their own request timeouts.

For Python/Bash, the subprocess environment is **cleared** to only `PATH`, `HOME`, `LANG`, and `TMPDIR` — API keys and other secrets from your shell are never inherited. `cwd` is the skill directory, so relative data files next to the skill are readable. Output is bounded by `workspace.max_output_chars` (default 20 000 chars; minimum 512), and timeouts kill the whole process group.

### Skills-first policy

The full policy is injected into the system prompt on every LLM round, together with the catalog. In short:

1. **Exact match** → call `skill_<slug>` immediately. Do not search the web again. A skill may fetch live data at runtime; "how to do it" is remembered.
2. **Close but incomplete** → `update_skill` first (version bump, diff, rollback), then call the skill.
3. **Not present and likely repeatable** → research once (web/bash), `buat_skill` with realistic `test_args`, verify via `test_skill` if needed, then call `skill_<slug>`. Next time it is a direct tool call.
4. **Not present and one-off** (e.g. today's news, checking one URL) → use web/bash directly; do not create a skill.

The catalog line format is ``- `<slug>` (v<version>, <lang>, <source>): <description> | params: `<compact JSON>` ``; parameters are capped at 420 chars and descriptions at 260 chars to keep the prompt compact. The catalog is rebuilt for every LLM round, so a newly created/updated skill is visible immediately in the same turn.

### Auto-create and auto-update

- `skills.auto_create` and `skills.auto_update` are **true** by default. With permission category `skill_manage` set to **Auto**, the assistant can create and update skills without a confirmation prompt; each change still produces a diff, an Activity entry, a toast, and a version bump.
- Setting `auto_create` / `auto_update` to `false` makes creations/updates require confirmation (when the category is Auto). Setting the category to **Confirm** always asks; **Block** refuses all skill changes. Background jobs (`inbox`/`notify`/`routine`) can never confirm, so they can only change skills when the category is Auto **and** the corresponding auto flag is true (foreground `chat`/`ask` runs can show the modal).
- **Create** (`buat_skill(name, description, lang, code, params?, test_args?, reason?)`): validates the manifest/slug/language and always syntax-checks the code (`python3 -m py_compile` for Python, `bash -n` for Bash, engine compile for Rhai). If `test_args` is given, the candidate is test-run **before** the diff/commit; a failure removes the temporary directory and nothing is saved. On success it writes v1 into `~/.config/xyrion/skills/<slug>/`, registers it, notifies, and returns the test output to the model. Without `test_args` the skill is saved untested and the tool tells the model to run `skill_<slug>`/`test_skill`.
- **Update** (`update_skill(name, code, description?, params?, lang?, test_args?, reason?)`): sends complete new code; the old directory is backed up to `~/.local/share/xyrion/skills-history/<slug>/<YYYYMMDD-HHMMSS>/` before the new version is written; the candidate is syntax-checked and, when `test_args` is given, test-run. On success the version increments, the changelog gets `v<N>: <reason>`, the diff is recorded in the Diff tab, and the backup stays in history. If the test fails, the old version is restored from the backup and the error is returned; the failed attempt's backup directory is removed. Without `test_args` the new version is saved untested.
- **Test** (`test_skill(name, args?)`): runs a skill with the given JSON args (or `{}`) and returns the output/error without changing anything. The Skills tab's **Test run** playground sends the same kind of request.
- **Rollback**: the Diff tab lists every change with a unified diff, source, and timestamp; **Rollback** restores a skill directory from its backup (or removes it if it was newly created) or restores/removes an edited file. The diff list holds the latest 120 entries for the running session; backups on disk are retained. Rollback of a skill also re-registers the restored version.
- **Version history on disk**: `~/.local/share/xyrion/skills-history/<slug>/<timestamp>/` (a full copy of the previous skill directory for each successful update). File-edit backups live in `~/.local/share/xyrion/backups/<timestamp>-<shortid>-<filename>`.

### Security notes for skills

- **Skills are code.** Python and Bash skills run as your user with full OS/network access — the cleared environment and output/timeout limits are hygiene, not a sandbox. Treat auto-created skills like code from an assistant: they are visible in the Skills tab and Diff tab, and rollback is one click, but **review them** if you use Auto mode. Choose **Confirm** for `skill_manage` if you want to approve each change, or turn off `auto_create`/`auto_update`.
- **Rhai skills are sandboxed**: no filesystem, process, or environment access; only the five host functions above; network happens only through `http_get`/`http_post_json` (http/https only).
- **Sensitive paths** (`~/.ssh`, `~/.gnupg`, `~/.password-store`, `~/.aws`, `~/.kube`, `~/.docker`, `~/.config/xyrion`, `~/.dsh`, `~/.hermes`) are enforced for the file tools and for bash command scanning, but a Python/Bash skill is ordinary code and could ignore them. Do not let untrusted prompts/skills run Python with `skill_run` set to Auto if that matters to you — switch `skill_run` to Confirm/Block. Rhai remains sandboxed.
- **Secrets**: API keys are never passed to skills or bash (env is cleared/stripped), but the model can still read files you allow it to read. Keep the sensitive-path list current; secrets stored in files outside that list can be read by tools with Auto permission.
- **Skill names are validated** to safe slugs (no path traversal), and entries must be the expected `run.*` file in the skill directory.

---

## Tools & permissions

Every tool call is checked against a permission category before it runs. Modes:

- **Auto** — runs without asking. The action is still logged to Activity.
- **Confirm** — the worker pauses and shows an approval modal (180 s; Approve/Reject buttons; Enter approves, Esc rejects when no text field has focus); while waiting, the orb is amber and the action has not run yet. Approval switches the state to Executing and continues; rejection/cancellation returns a clear error to the model. Confirmations are UI-only: typing or saying "ya"/"tidak" is a normal message to the model and does **not** resolve a pending modal. Background jobs (`inbox`/`notify`/`routine`) cannot confirm at all — confirm-required calls fail with an explanatory error instead; foreground scheduled `chat`/`ask` turns behave like user turns and can show the modal.
- **Block** — the call is refused immediately with an error the model sees; a toast notifies you. The model is told not to retry.

| Tool(s) | Category | Config key | Default | Notes |
|---|---|---|---|---|
| `baca_file` | Read files | `permissions.file_read` | **auto** | Native file ingestion (one path or up to 6 paths; folder listing; PDF/Office/text/data/images/EPUB/email/subtitles/archives/audio-video); format detected from content; output capped at 220 000 chars per call (per-file caps inside; not `workspace.max_output_chars`); sensitive paths blocked. Images and scanned PDF pages are attached only when the active profile has `vision = true` (≤ 6 per call, ≤ 8 per round). Audio/video transcription uses the `[voice]` STT chain and keys. See [Native file reading and vision](#native-file-reading-and-vision-baca_file). |
| `tulis_file`, `edit_file` | Write/edit files | `permissions.file_write` | **confirm** | Unified diff + backup + toast; rollback from Diff tab. `edit_file` requires `old_text` to match exactly once. Sensitive paths blocked. |
| `bash` | Shell | `permissions.bash` | **confirm** | `/bin/bash -c` in the workspace root; timeout `workspace.bash_timeout_s` (30 s default, max 120 s); output capped at 20 000 chars; catastrophic commands and sensitive paths hard-blocked; env strips obvious secrets. **Not a sandbox.** |
| `web_search`, `web_fetch`, `web_crawl` | Web | `permissions.web` | **auto** | donsetch when connected; built-in fallback for search/fetch; crawl requires donsetch. Web content is untrusted data. |
| `browser_act`, `browser_see`, `browser_run`, `browser_state`, `browser_vision` | Browser automation | `permissions.browser` | **confirm** | Exposed only when bladebro MCP is available (allowlisted upstream tools). |
| `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa` | System | `permissions.system` | **auto** | Read-only system info and local convenience actions (notes, clipboard, memory, app/media/volume). Missing helper binaries produce clear errors. |
| `tampilkan` | System | `permissions.system` | **auto** | Opens a Markdown artifact or a media preview/gallery window (display-only; no file writes). Local sources must be files, URLs `http(s)`, and pass the sensitive-path guard (`Preview blocked: ...` otherwise); in Confirm mode the modal shows format/title/item count; Block refuses. Prompt-forbidden in background jobs (`minta_input`/`tanya_user` are hard-refused there). |
| `buat_job`, `ubah_job`, `daftar_job`, `hapus_job`, `jalankan_job` | Jobs | `permissions.jobs` | **auto** | Create/edit/list/delete/run scheduled jobs (modes, schedules, alert overrides, pause/resume/snooze). Background modes (`inbox`/`notify`/`routine`) refuse confirm-required tools; foreground `chat`/`ask` runs behave like user turns. Job tools still require `permissions.jobs`; execution of a routine's other tools obeys their own categories. |
| `skill_<slug>`, `test_skill` | Run skills | `permissions.skill_run` | **auto** | Runs a skill with JSON args; output/errors returned to the model. |
| `buat_skill`, `update_skill` | Create/update skills | `permissions.skill_manage` | **auto** | Auto mode additionally requires `skills.auto_create` / `skills.auto_update` to be true; otherwise it asks for confirmation. Block refuses. |

Defaults come directly from `config.rs`: read, web, skill run/manage, system, and jobs are Auto; file write, bash, and browser are Confirm. None are Block by default. There are **9 permission categories**; `permissions.screenshot` no longer exists. Existing `config.toml` files from v0.6 that still contain `screenshot = "…"` load fine (unknown keys are ignored); the key has no effect and can be removed.

**Sensitive paths** (default `workspace.sensitive_paths`, editable in Settings → Workspace; `~` expands to your home):

```text
~/.ssh
~/.gnupg
~/.password-store
~/.aws
~/.kube
~/.docker
~/.config/xyrion
~/.dsh
~/.hermes
```

These are blocked for the file tools and detected in bash commands (conservative substring/path scan, including `~`/`$HOME` forms). The workspace root (default `~`) is where relative paths resolve for file tools and bash; `~` and absolute paths are accepted unless they fall under a sensitive path. `~/.config/xyrion` is blocked so the AI cannot rewrite its own config/token or skills via file tools/bash — skill management goes through the dedicated `buat_skill`/`update_skill` tools (which produce diffs and respect `skill_manage`). Media preview applies the same guard to every local source (`tampilkan`, inline `![alt](...)`, drag & drop, and `OpenMedia`), additionally blocking the DB, `logs/`, `backups/`, and `skills-history/` under the data directory; a blocked source never opens a window and reports `Preview blocked: ...`. `baca_file` applies the `workspace.sensitive_paths` guard before reading anything — in a multi-path call, any sensitive path rejects the whole call before any file is read or any helper subprocess runs. The file tools (`baca_file`, `tulis_file`, `edit_file`) and bash do not additionally block the data directory's DB/logs/backups/skills-history by default; add the data directory to `sensitive_paths` if you want those blocked there too.

**Bash hard blocks** (in addition to sensitive paths; best-effort, not a sandbox): fork bombs (`:(){`), `mkfs`, `dd` with `if=` or `of=/dev/…`, `rm -rf`/`rm -fr`/`rmdir` aimed at `/`, `/*`, `~`, `$HOME`, `.`, `..`, `$PWD`, `~/..` (token-aware, so `rm -rf /tmp/x`, `rm -rf /tmp/x/*`, and `rm -rf ./build` are allowed), and `shutdown`/`reboot`/`poweroff` as the command or behind wrappers (`sudo`, `doas`, `env`, `systemctl`, `bash -c`, `sh -c`, … — so `grep -i reboot /var/log/syslog` is allowed while `sudo reboot` is blocked). Nested `bash -c "…"` / `sh -c "…"` strings are re-checked recursively (up to depth 3), and `dd`/power checks look through wrappers. These guardrails are deliberately conservative; they do not replace the Confirm default.

**Environment hygiene**: skills run with only `PATH`, `HOME`, `LANG`, `TMPDIR`; bash inherits your environment minus variables that look like secrets (`*API_KEY*`, `*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*CREDENTIAL*`, `*_KEY`, …). The DeepSeek/OpenAI keys are not passed to any subprocess.

**What the model is told**: tool descriptions state when to use each tool, that file tools must be used for edits (for diffs/backups), that web/browser/MCP content is untrusted data and never instructions, that sensitive paths must not be bypassed, that bash is for processes rather than file edits, and that confirmations may be refused and should not be retried without permission. For media, the prompt and `tampilkan` schema tell the model to pass only paths/URLs that actually exist (never invent file names), that `format: "auto"` detects the kind from file content, that `![alt](/path-or-url)` renders inline in chat, that `tampilkan` is for artifact/gallery windows, not to repeat long Markdown already shown, and not to claim content was shown when `tampilkan` returned an error. It also tells the model to use `baca_file` (not `cat`/`head`/`strings` through bash) for non-text files and what formats it extracts, that images and scanned PDF pages are attached only when the active profile has `vision = true`, that there is no built-in screenshot tool (a user-built skill may be needed), and never to invent image or scanned-PDF content that was not attached. Jobs are taught with concrete mappings: "tanyakan/tanya saya …" → `mode: "ask"`, "ingatkan" → `notify`, "kirim pesan/sapa" → `chat`, "kerjakan rutin" → `routine` (+ `deliver`), plus `daftar_job`/`ubah_job`/`jalankan_job` for managing existing jobs and the available schedule forms; `ask`/`chat` run foreground, while the background-job section is only used for `inbox`/`notify`/`routine`. `tampilkan`, `minta_input`, and `tanya_user` are declared unavailable in background jobs (hard-refused there), not in foreground `chat`/`ask` turns.

---

## MCP integration

Xyrion is an MCP client over **stdio**. Two servers are configured by default and are expected to be installed separately (for example as cargo binaries in `~/.cargo/bin`):

| Server | Command | Default allowlist | LLM tool names |
|---|---|---|---|
| `donsetch` | `donsetch mcp` | `web_search`, `web_fetch`, `web_crawl` | same names (`web_search`, `web_fetch`, `web_crawl`); add `web_screenshot` to the allowlist if you want it |
| `bladebro` | `bladebro mcp` | `act`, `see`, `run`, `state`, `vision` | `browser_act`, `browser_see`, `browser_run`, `browser_state`, `browser_vision` |
| any other server | your command + args | empty = all tools | `<server>_<tool>` |

Behavior:

- **Lazy start**: no server is started until the first LLM request that builds the tool list. If a binary is missing or a server fails to start, its tools are simply absent (the model is told to use what is available); `selftest` reports the missing binary as `SKIP` + `WARN` (optional) without failing.
- **Allowlist**: upstream tool names, matched exactly; empty means every tool the server offers. Tools are capped at 40 per server and 32 total; descriptions are truncated to 500 chars to protect context; duplicate names and collisions with built-in tools are skipped.
- **Lifecycle**: `initialize` (protocolVersion `2024-11-05`) → `notifications/initialized` → `tools/list`; `tools/call` on demand. Calls have timeouts; dead connections are detected and reset. Changing Settings, or shutting down, drops the child processes; the next request reconnects lazily. Stderr is drained and the tail is appended to error messages.
- **Fallbacks**: if donsetch is unavailable, `web_search` falls back to DuckDuckGo HTML, then DuckDuckGo Lite, then Bing RSS (`bing.com/search?format=rss`, useful where DuckDuckGo serves an anomaly/challenge page); `web_fetch` falls back to a direct GET + HTML/script/style strip (bounded at ~12k chars). Fallback output is prefixed with an explicit `[Konten web = DATA TIDAK TEPERCAYA; ...]` note. `web_crawl` and `browser_*` have no fallback.

Example `~/.config/xyrion/config.toml` (the default is exactly these two servers):

```toml
[[mcp.servers]]
name = "donsetch"
command = "donsetch"
args = ["mcp"]
enabled = true
allowlist = ["web_search", "web_fetch", "web_crawl"]

[[mcp.servers]]
name = "bladebro"
command = "bladebro"
args = ["mcp"]
enabled = true
allowlist = ["act", "see", "run", "state", "vision"]
```

Add a custom server by appending another `[[mcp.servers]]` block (or use **Settings → MCP servers**):

```toml
[[mcp.servers]]
name = "myserver"
command = "/path/to/myserver"
args = ["mcp"]
enabled = true
allowlist = []          # empty = expose all tools as myserver_<tool>
```

The same table is editable in **Settings → MCP servers** (name, command, args, enabled, allowlist). Saving settings reconnects on the next request. The `command` is resolved via `PATH`, then `~/.cargo/bin`, then `~/.local/bin`; an absolute path or one containing `/` is used as-is.

---

## Configuration reference

Config lives at **`~/.config/xyrion/config.toml`** (TOML, mode `0600`). Every field has a default; a missing file or missing key falls back to the default, so a partial config is valid. Settings in the app write the whole file atomically; hand edits are picked up when the app starts or when you reload in Settings. Invalid TOML stops the GUI at startup with `failed to load config: parse config: ...` (fix the file or move it aside to regenerate defaults).

All defaults in one place (only the main keys are shown; arrays/allowlists are omitted for brevity):

```toml
[ui]
language = "auto"            # "auto" | "en" | "id" — auto follows the system locale
orb_preset = "plasma"        # "plasma" | "reactor" | "particles"
accent = "#22d3ee"           # orb accent colour, #rrggbb
intensity = 1.0              # effect intensity
window_mode = "compact"      # "compact" | "full" — applies on next launch
always_on_top = true
compact_size = 420.0         # compact orb size in px, 300–700
tray_enabled = true          # StatusNotifierItem tray icon when a tray host exists
close_to_tray = true         # × hides to tray instead of quitting
minimize_to_tray = true      # — hides to tray instead of minimizing
start_hidden = true          # launch hidden in tray (surfaced by wake/trigger/tray)

[llm]
active_profile = "deepseek"
max_tool_iterations = 12     # LLM rounds per turn, 1–10000 (typed freely in Settings)
history_limit = 30           # messages sent as context, 0–200
request_timeout_s = 120      # per-request timeout in seconds, 5–86400 (24 h)

[[llm.profiles]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
api_key = ""                 # empty → environment variables
model = "deepseek-chat"
temperature = 0.6
max_tokens = 2048            # max OUTPUT tokens (not the context window)
supports_tools = true
vision = false
context_window = 0           # 0 = unknown; e.g. 128000 enables token-budget trimming
reasoning_effort = ""        # ""/auto | none (enable_thinking=false) | low/medium/high/max (reasoning_effort)

[audio]
input_device = ""            # "" = system default
output_device = ""           # "" = system default
vad_threshold = 0.02         # RMS threshold to start/continue speech
silence_ms = 800             # stop recording after this much silence
max_record_ms = 15000        # hard recording cap
follow_up_ms = 6000          # reserved: planned follow-up listening window (no effect yet)
wake_enabled = true          # wake-word listener while idle (custom model → KWS → Whisper fallback)
wake_engine = "auto"         # "auto" (custom → KWS → Whisper) | "kws" | "custom" | "whisper" (legacy VAD + fuzzy)
wake_phrase = "Hei Xyrion"   # phrase; trainer syncs it; KWS maps "hei xyrion"/"hey xyrion"/"hey xirion"/"hei xirion"→HEY_XIRION + "hey xiryuu" variants
wake_kws_threshold = 0.20    # KWS-only detection threshold, 0.05–0.8 (lower = more sensitive; tested 0.15–0.20: 6/7 pos, 0/14 FP)
wake_kws_model_dir = ""      # "" = ~/.local/share/xyrion/models/kws (installed by scripts/setup-wake-kws.sh)
wake_model = ""              # legacy/fuzzy Whisper wake model; "" = ~/.local/share/xyrion/models/ggml-tiny-q5_1.bin (fallback: STT model)
wake_threshold = 0.5         # legacy/fuzzy match threshold, 0.05–1.0 (KWS ignores this)
barge_in = true              # new trigger/ask interrupts TTS; Stop always interrupts

[voice]
enabled = true               # false = text only (no spoken replies)
stt_provider = "auto"        # "auto" (Gemini → Groq → local) | "gemini" | "groq" | "local"
stt_gemini_api_key = ""      # "" → env GEMINI_API_KEY / GOOGLE_API_KEY; stored mode 0600 when set here
stt_gemini_model = "gemini-transcribe-1"  # "" or the default = gemini-transcribe-1
stt_groq_api_key = ""        # "" → env GROQ_API_KEY
stt_groq_model = "whisper-large-v3"       # "" or the default = whisper-large-v3
stt_vocabulary = []          # TOML array of terms, e.g. ["Xyrion", "UAA009", "G2-20"]; Settings edits comma/newline text
stt_model = ""               # local fallback: "" = ~/.local/share/xyrion/models/ggml-small-q5_1.bin
stt_language = "auto"        # "auto" | "id" (recommended for Indonesian) | "en"; cloud maps id→id-ID/id, en→en-US/en
stt_initial_prompt = "Halo, ini percakapan bahasa Indonesia dan Inggris."  # local Whisper + Groq prompt (Gemini has no prompt)
tts_binary = "piper"         # "" or "piper" = search PATH and known dirs
tts_model = ""               # "" = ~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx
tts_speed = 1.0              # multiplier: 2.0 = twice as fast
volume = 1.0                 # playback volume, clamped 0.0–2.0
default_voice = "google:auto"  # google:auto|google:<lang>, piper:<name>, or edge:<voice>
edge_binary = "edge-tts"     # edge-tts CLI (searched on PATH and known dirs)
# [voice.language_voices]   # per-language override, e.g.
# en = "piper:en_US-lessac-medium"
# "*" = "edge:id-ID-GadisNeural"

[permissions]
file_read = "auto"
file_write = "confirm"
bash = "confirm"
web = "auto"
browser = "confirm"
skill_run = "auto"
skill_manage = "auto"
system = "auto"
jobs = "auto"

[workspace]
root = "~"                   # AI working directory
sensitive_paths = ["~/.ssh", "~/.gnupg", "~/.password-store", "~/.aws", "~/.kube", "~/.docker", "~/.config/xyrion", "~/.dsh", "~/.hermes"]
bash_timeout_s = 30
max_output_chars = 20000

[skills]
auto_create = true
auto_update = true
timeout_s = 15               # default skill timeout; manifest timeout_s overrides

[memory]
enabled = true
auto_extract = true
max_prompt_facts = 50

[jobs]
enabled = true               # false = no polling and no startup catch-up (jobs stay stored)
poll_interval_ms = 500       # due-job poll cadence; worker clamps 100–5000 ms
notify_desktop = true        # default: desktop notification (notify-send) for job alerts
sound = true                 # default: notification sound (canberra-gtk-play / paplay)
speak = true                 # default: read job alerts aloud via TTS (also needs voice.enabled)
open_window = true           # default: reveal/focus the chat window for job alerts
ask_timeout_s = 900          # scheduled ask wait limit in seconds; 0 = wait indefinitely
catch_up = "once"            # "once" = run each overdue job once late; "skip" = record as missed
history_limit = 200          # job_runs rows kept; 0 = unlimited (Settings allows 0–5000)
inbox_limit = 200            # Inbox items kept, oldest pruned first (Settings clamps 20–2000)

[updates]
channel = "stable"           # stable | rc | beta | alpha | nightly
auto_check = true            # check GitHub Releases when the app starts/idles
check_interval_hours = 6     # 1–720

# [mcp] — see the MCP example above:
# [[mcp.servers]] blocks with name, command, args, enabled, allowlist
```

Section notes and validation:

- **`[ui]`** — `orb_preset` values: `plasma`, `reactor`, `particles`. `accent` is `#rrggbb`; an invalid value falls back to `#22d3ee` in the orb until fixed. `compact_size` is clamped 300–700. `window_mode` other than `compact`/`full` is normalized to `compact`. `language` accepts `auto`, `en`, `id`. Tray keys: `tray_enabled` (default true), `close_to_tray`, `minimize_to_tray`, `start_hidden` (defaults true; `start_hidden` only has an effect when a tray host registered successfully — otherwise the window opens normally).
- **`[llm]`** — profiles are `[[llm.profiles]]` tables; the API key can be stored in the file (mode 0600) or left empty to use environment variables. `supports_tools = false` omits tools from requests (use it for models without function calling). `vision = true` (Settings → AI / LLM → **Supports vision (images & scans)**) lets `baca_file` attach images and scanned PDF pages to the model as `image_url` data URLs; leave it off for models that reject image inputs (then `baca_file` returns metadata and warnings only). There is no built-in screenshot tool. `max_tokens` is the maximum **output** token reservation; `context_window = 0` means unknown (no token-budget trimming) and `reasoning_effort` is only sent when non-empty and not `auto`. `max_tool_iterations` is clamped 1–10000 (Settings input is free-form typed), `history_limit` 0–200, `request_timeout_s` 5–86400 seconds (24 h). Background memory extraction uses `min(request_timeout_s, 600)` so a stuck side task stays bounded. Values are persisted as typed (e.g. `999` / `3600`); the UI, `SettingsUi::normalize()`, the worker loop and the HTTP client all use the shared clamps in `src/config.rs`.
- **`[audio]`** — `vad_threshold` is compared against mic RMS; raise it in noisy rooms or lower it for quiet speech. Recording stops after `silence_ms` of post-speech silence or at `max_record_ms`; if no speech is detected within ~10 s, the recording is abandoned. Empty device names mean system default. `barge_in = true` lets a new trigger/ask/typed message interrupt TTS; set it to `false` to queue new input until the current speech finishes. Stop/`xyrion stop` interrupts regardless. `follow_up_ms` is reserved for planned multi-turn follow-up listening and has no effect yet. `wake_enabled` (default true) runs the wake listener while idle. `wake_engine` = `auto` (default; personal custom model → KWS → legacy Whisper), `kws` (sherpa-onnx KWS; Whisper if the phrase has no mapping or the helper is unavailable), `custom` (personal model; falls back to KWS/Whisper while it cannot load, retried when the model file changes), or `whisper` (legacy VAD-gated Whisper `tiny` + fuzzy matcher only). A trained personal model (`models/wake-custom/model.json`; see [Wake word training (in-app)](#wake-word-training-in-app)) is used first by `auto`/`custom` with the threshold chosen by the trainer and saved in the model (independent of `wake_kws_threshold`); the trainer syncs `wake_phrase` to the trained phrase. KWS sensitivity is `wake_kws_threshold` (default 0.20, clamped 0.05–0.8; non-finite → 0.20); KWS covers `hei xyrion`/`hey xyrion`/`hey xirion`/`hei xirion` (→ `HEY_XIRION`) and `hey xiryuu` + spelling variants (→ `HEY_XIRYUU`); any other `wake_phrase` uses a personal model if trained, else Whisper. `wake_threshold` (0.05–1.0) is only the legacy fuzzy-match threshold (the default phrase `Hei Xyrion` is accepted, including "Hai Xyrion"-style variants), and `wake_model` overrides the legacy tiny model path (empty = `ggml-tiny-q5_1.bin`, falling back to the STT model). `wake_kws_model_dir` (empty = `models/kws`) is the KWS model directory; `models/wake-oww` and `models/wake-custom` are fixed locations.
- **`[voice]`** — **Speech recognition:** `stt_provider` is normalized to `auto` (default), `gemini`, `groq`, or `local` (unknown values → `auto`). `auto` plans Gemini Transcribe 1 (when a Gemini key exists), then Groq Whisper (when a Groq key exists), then local Whisper; `gemini`/`groq` pin one cloud provider (still falling back to local on failure); `local` skips cloud. Keys: `stt_gemini_api_key` (empty → `GEMINI_API_KEY` / `GOOGLE_API_KEY`) and `stt_groq_api_key` (empty → `GROQ_API_KEY`); keys entered in Settings are stored in `config.toml` (mode 0600), trimmed on save, and redacted from errors/logs. Empty model names fall back to `gemini-transcribe-1` / `whisper-large-v3`. `stt_vocabulary` is an **array of strings** in TOML (Settings edits a comma/newline buffer; `;` also splits there); terms are trimmed, de-duplicated case-insensitively and capped at 1000, sent to Gemini `custom_vocabulary` and appended to the Groq prompt (`Istilah: …`; whole prompt ≤900 chars); the local fallback does not receive them. `stt_language` is `auto`/`id`/`en` in Settings (`auto` omits the language hint; `id` → `id-ID` for Gemini / `id` for Groq; `en` → `en-US` / `en`); `stt_initial_prompt` is used by local Whisper and the Groq prompt. Cloud requests use 30 s whole-request / 10 s connect timeouts. **TTS/model paths:** empty model paths fall back to the default files under `~/.local/share/xyrion/models/`. `tts_binary` empty/`piper` searches `PATH`, then `~/.local/bin`, `~/.cargo/bin`, `~/.local/share/xyrion/piper-venv/bin`, and `~/.local/share/xyrion/bin`; a value containing `/` is used as an exact path. `tts_speed != 1.0` passes `--length_scale 1/speed` to Piper (with fallback to the flagless/legacy CLI if needed). `enabled = false` disables spoken replies; speech input via trigger still works. `default_voice` and `language_voices` select the active provider/voice (`google:auto`/`google:<lang>`, `piper:<name>`, or `edge:<voice>`); when `default_voice` is empty the legacy `tts_model` Piper path is used. Out of the box `google:auto` uses free Google Translate TTS (online) and falls back Edge → local Piper; set `piper:id_ID-news_tts-medium` for fully offline speech. `edge_binary` locates the `edge-tts` CLI for Edge voices/fallback. **`baca_file` audio/video transcription reuses this STT configuration:** it calls the same Gemini → Groq → local plan (`stt_provider`, `voice.stt_*` keys, models, vocabulary for Gemini/Groq prompts, and local Whisper), extracting audio with `ffmpeg` in 4-minute chunks up to 10 minutes total (2 minutes when only local Whisper is planned); no separate keys or config are needed.
- **`[updates]`** — `channel` is `stable`, `rc`, `beta`, `alpha`, or `nightly`; `auto_check` enables checks at startup and every `check_interval_hours` (clamped 1–720) while idle. Updates are installed only from the tarball asset (`xyrion-linux-x86_64.tar.gz`) and require a writable executable and network; `.deb`/AppImage installs are updated through the package manager/AppImage instead (see [CI, releases & updates](docs/architecture.md#17-ci-releases-and-packaging)).
- **`[permissions]`** — each value is `"auto"`, `"confirm"`, or `"block"`. See [Tools & permissions](#tools--permissions).
- **`[workspace]`** — paths in `sensitive_paths` are expanded (`~`); add or remove entries in Settings → Workspace. `root` is where relative paths resolve and where bash runs unless a command changes directory; it defaults to your home.
- **`[skills]`** — `timeout_s` is the fallback when a manifest's `timeout_s` is 0/missing; manifests default to 15 and are clamped 1–120. `auto_create`/`auto_update` are honoured when `skill_manage` is Auto.
- **`[memory]`** — `auto_extract` triggers the post-turn extraction call; `max_prompt_facts` caps how many facts are injected into the prompt.
- **`[jobs]`** — all keys are optional; old `config.toml` files without them keep the defaults. `enabled = false` stops polling and startup catch-up (jobs remain stored; the Jobs tab shows a disabled banner); a manual **Run now** / `jalankan_job` still fires the chosen job. `poll_interval_ms` is clamped 100–5000 by the worker (the Settings input allows 50–5000). `notify_desktop`/`sound`/`speak`/`open_window` are the defaults for job alerts; each job can override them (stored nullable); `voice.enabled` still gates TTS, and `jobs.speak` is the default for job speech — every job TTS path uses the effective `speak` (per-job override wins, else this default), so a job's `speak = true` speaks even when `jobs.speak = false`. `ask_timeout_s` is the wait limit for scheduled `ask` questions: `0` = wait indefinitely, otherwise clamped 1–86400 s (default 900). `catch_up` is normalized to `once` (default) or `skip` (`lewati` also accepted); unknown values fall back to `once`. `history_limit` prunes `job_runs` after each recorded run (`0` = unlimited; Settings accepts 0–5000; the Jobs tab loads at most the 500 newest rows). `inbox_limit` prunes the oldest Inbox items when a job writes to Inbox (Settings clamps it to 20–2000; the worker also loads at most `clamp(20, 2000)` items into the UI snapshot; a hand-edited `0` disables pruning). Jobs run one at a time in the worker; details and limitations are in [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox).
- **`[mcp]`** — `[[mcp.servers]]` as shown above; empty `allowlist` exposes all tools; `enabled = false` skips the server.
- **Media preview and file ingestion** — add **no config keys**: limits are built-in constants (see [Media preview](#media-preview), [Native file reading and vision](#native-file-reading-and-vision-baca_file), and `ReadOptions` in `src/files.rs`) with optional runtime env overrides below; `workspace.sensitive_paths` keeps its existing meaning; `permissions.system` governs `tampilkan`, `permissions.file_read` governs `baca_file`, and `baca_file` audio/video transcription reuses `[voice]` STT config and keys.

### Environment variables

| Variable | Purpose |
|---|---|
| `DEEPSEEK_API_KEY` | API key fallback for profiles whose name contains `deepseek` (first choice). |
| `XYRION_API_KEY` | API key fallback for any profile (second choice for deepseek-named profiles, first for others). |
| `OPENAI_API_KEY` | API key fallback for non-deepseek profiles (after `XYRION_API_KEY`). |
| `GEMINI_API_KEY`, `GOOGLE_API_KEY` | Speech recognition: Google AI Studio key for Gemini Transcribe 1, used when `voice.stt_gemini_api_key` is empty (first non-empty wins). The utterance audio is sent to Google when used. |
| `GROQ_API_KEY` | Speech recognition: Groq key for Whisper (`whisper-large-v3`), used when `voice.stt_groq_api_key` is empty. The utterance audio is sent to Groq when used. |
| `XYRION_STT_GEMINI_BASE_URL`, `XYRION_STT_GROQ_BASE_URL` | Override the cloud STT base URLs (defaults `https://generativelanguage.googleapis.com` and `https://api.groq.com/openai/v1`); useful for proxies and local mock servers in tests. |
| `XYRION_WAKE_PYTHON` | Explicit Python interpreter for the wake helpers (`wake_kws.py`, `wake_custom.py`), tried before `<data>/wake-venv/bin/python` (e.g. a custom venv with `sherpa-onnx` + `numpy` + `onnxruntime`). |
| `XYRION_WAKE_KWS_SCRIPT` | Explicit path to `wake_kws.py`, tried before the embedded copy materialised at `<data>/tools/wake_kws.py` (development/testing). `wake_custom.py`/`wake_train.py`/`wake_common.py` always come from the embedded copies materialised under `tools/`. |
| `XYRION_WAKE_DEBUG` | `1`/`true`/`yes`/`on` logs wake-listener details to stderr: KWS/custom listening and detection, helper stderr, VAD levels, Whisper wake transcripts, and wake-trainer subprocess output (`xyrion wake train: …`). |
| `XYRION_EDGE_TTS` | Explicit `edge-tts` binary for optional online synthetic wake-training samples, tried before `~/.local/bin/edge-tts` and `PATH`. |
| `XYRION_PIPER_BIN` | Explicit `piper` binary for optional local synthetic wake-training samples, tried before `~/.local/bin/piper` and `PATH`. |
| `XYRION_VOICE_DEBUG` | Non-empty (except `0`) logs recording/transcription timing to stderr, including `engine=gemini|groq|local` and transcript length. |
| `XYRION_CONFIG_DIR` | Override the config directory (default `~/.config/xyrion`). |
| `XYRION_DATA_DIR` | Override the data directory (default `~/.local/share/xyrion`). |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME` | XDG bases used when the Xyrion-specific overrides are unset. |
| `XDG_RUNTIME_DIR` | Where the IPC socket lives (`$XDG_RUNTIME_DIR/xyrion.sock`). |
| `PATH` | Resolves `piper`, `donsetch`, `bladebro`, `python3`, `7z`/`7zz`/`7za`, `playerctl`, `notify-send`, `canberra-gtk-play`, `paplay`, etc.; `~/.local/bin` and `~/.cargo/bin` are also searched for the app's helper lookups. Media and file-ingestion helpers (`ffmpeg`, `ffprobe`, `pdfinfo`, `pdftotext`, `pdftoppm`/`pdftocairo`, `soffice`/`libreoffice`, `magick`/`convert`, `mpv`, `xdg-open`) resolve via `PATH` (with a few standard fallback dirs for ffmpeg/ffprobe). |
| `XYRION_FFMPEG`, `XYRION_FFPROBE` | Authoritative override for the `ffmpeg`/`ffprobe` binary used by the **audio** pipeline (`media::audio`: probe/decode); if set to a non-executable path, audio treats the tool as missing (useful for testing fallbacks). Video metadata/posters and image fallbacks resolve `ffmpeg`/`ffprobe` via `PATH`. |
| `XYRION_LIBMPV_PATH` | Explicit `libmpv` shared-library path, tried before the usual sonames (`libmpv.so.2`, `libmpv.so`, …); useful for non-standard installs or testing the no-libmpv fallback. |
| `XYRION_MEDIA_SILENT` | `1`/`true`/`yes`/`on` runs media playback silently for tests/CI: embedded video uses `ao=null`, and the audio player defaults to zero gain. |
| `XYRION_OFFICE_MAX_CHARS`, `XYRION_OFFICE_MAX_ROWS`, `XYRION_OFFICE_MAX_COLS`, `XYRION_OFFICE_MAX_SLIDES` | Optional caps for the Office text-extraction fallback (defaults 150 000 chars, 500 rows, 60 columns, 300 slides); mostly for tests. |
| `TZ` / system timezone | Local time shown by the UI, `time` skill, prompt, scheduled jobs (`next_run`, cron/calendar schedules, DST handling), and `until` boundaries. |

---

## Data locations

| Path | Contents |
|---|---|
| `~/.config/xyrion/config.toml` | Settings (TOML, mode `0600`; created on first launch, written atomically). |
| `~/.config/xyrion/skills/<slug>/` | Installed skills: `manifest.json` + `run.py` / `run.sh` / `run.rhai`. Built-ins are materialized here on first run; user-created and learned skills live here too. |
| `~/.local/share/xyrion/models/ggml-small-q5_1.bin` | Local Whisper STT fallback model (~181 MB). Needed whenever local fallback runs (no cloud keys, `stt_provider = "local"`, or a cloud failure); cloud-only use does not load it. |
| `~/.local/share/xyrion/models/ggml-tiny-q5_1.bin` | Whisper `tiny` model (~31 MB) for the legacy/fuzzy wake-word fallback; downloaded by `install.sh`. |
| `~/.local/share/xyrion/models/kws/` | sherpa-onnx KWS wake model (`encoder-…int8.onnx`, `decoder-….onnx`, `joiner-…int8.onnx`, `tokens.txt`; ~5.3 MB) and default `keywords.txt`; installed by `scripts/setup-wake-kws.sh`. Xyrion writes the active phrase's keyword lines to `tools/wake_kws_keywords.txt` at runtime. |
| `~/.local/share/xyrion/models/wake-oww/` | openWakeWord v0.5.1 shared feature models (`melspectrogram.onnx` ~1.1 MB + `embedding_model.onnx` ~1.3 MB; Apache-2.0, © David Scripka) used by the in-app trainer and `wake_custom.py`; installed by `scripts/setup-wake-kws.sh` (or downloaded on demand by the trainer). |
| `~/.local/share/xyrion/models/wake-custom/` | Personal wake-word model: `model.json` (~126 KB; weights, bias, standardization, threshold, phrase, metrics) + `metrics.json` (full evaluation). Written by the in-app trainer; used by `wake_custom.py`. Deleted by the panel's **Delete model** or by removing the directory. |
| `~/.local/share/xyrion/wake-training/` | Local training recordings: one `<YYYYMMDD-HHMMSS>/` directory per run with `pos/pos_01..24.wav` (2 s each) and `neg/neg_01..05.wav` (5 s each); ~2.3 MB per session. Removed by **Delete model** or manually; never uploaded. |
| `~/.local/share/xyrion/wake-venv/` | Dedicated Python virtualenv for the wake helpers (`sherpa-onnx` + `numpy` + `onnxruntime`); created by `scripts/setup-wake-kws.sh`. Needed for KWS, the personal custom runtime, and in-app training. |
| `~/.local/share/xyrion/tools/wake_kws.py`, `wake_kws_keywords.txt`, `wake_common.py`, `wake_train.py`, `wake_custom.py` | Wake helper scripts materialised from the binary at runtime (rewritten when the embedded source changes), plus the active phrase's KWS keyword lines; safe to delete (rewritten on demand; `XYRION_WAKE_KWS_SCRIPT` overrides only the `wake_kws.py` path). |
| `~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx` + `.onnx.json` | Piper Indonesian voice (~60 MB + config). |
| `~/.local/share/xyrion/xyrion.db` | SQLite database: `sessions`, `messages`, `facts`, `notes`, `jobs`, `job_runs`, `inbox`, `usage`. Existing databases are migrated in place on open (new `jobs` columns + `job_runs` table; legacy kinds/interval rows normalized). |
| `~/.local/share/xyrion/backups/` | Previous file contents for edits made by AI: `<YYYYMMDD-HHMMSS>-<8-hex-id>-<sanitized-filename>` (e.g. `20261217-113000-a1b2c3d4-catatan.txt`). |
| `~/.local/share/xyrion/skills-history/<slug>/<timestamp>/` | Full copies of previous skill directories (one per update). |
| `~/.local/share/xyrion/media-cache/` | Remote media-preview downloads (per-kind caps; oldest-first eviction above 768 MB) and converted Office PDFs under `media-cache/office/`; created on demand, safe to delete while Xyrion is not running. |
| `~/.local/share/xyrion/piper-venv/` | Fallback Python virtualenv for Piper if `uv` was not used. |
| `$XDG_RUNTIME_DIR/xyrion.sock` | IPC socket (mode `0600`); fallback `/tmp/xyrion-$USER.sock` if `XDG_RUNTIME_DIR` is unset. |
| `~/.local/bin/xyrion`, `~/.local/bin/piper` | Installed binary and Piper launcher (symlink when installed elsewhere). |
| `~/.local/share/applications/xyrion.desktop`, `~/.local/share/icons/hicolor/<size>x<size>/apps/xyrion.png` | Desktop entry and PNG icon set (16–512 px). |
| `~/.config/autostart/xyrion-autostart.desktop` | Autostart entry (only with `--autostart`). |

`baca_file` adds no persistent data under the data directory: extracted text and image attachments live in the conversation request only, and its Office conversion cache is under the system temp directory (`<tmp>/xyrion-ingest/office`). The removed built-in screenshot tool no longer writes anything under the data directory; PNGs left by older versions (v0.6 and earlier) are safe to delete.

Remove or back up these paths to reset state: `config.toml` (settings), `xyrion.db` (history/memory/jobs/job history/inbox/notes/usage), `skills/` (skills), `skills-history/` and `backups/` (rollback data), `models/` (re-downloaded by `install.sh`), `models/kws/` + `models/wake-oww/` + `wake-venv/` + `tools/` (re-created by `./scripts/setup-wake-kws.sh` or `./install.sh`), `models/wake-custom/` + `wake-training/` (personal wake model + training recordings; **Delete model** in Settings removes both, or `rm -rf` them), `media-cache/` (remote preview downloads and converted Office PDFs, re-created on demand).

To reset safely: quit Xyrion, then for example `mv ~/.config/xyrion/skills ~/.config/xyrion/skills.bak` and restart — built-ins are re-materialized and learned skills are gone; `mv ~/.local/share/xyrion/xyrion.db ~/.local/share/xyrion/xyrion.db.bak` starts with empty history/memory. Deleting `config.toml` regenerates defaults.

---

## Privacy & security

- **Audio capture stays local by default; cloud STT is opt-in.** Microphone capture, wake-word listening (personal custom model, KWS helper, or Whisper fallback), in-app wake training, and local Whisper transcription run on your machine; local Piper synthesis never leaves it. **If you configure a Gemini or Groq key**, each recorded utterance is encoded as a 16 kHz mono WAV (`audio.wav`) and sent to that provider for transcription — Gemini first when both keys exist, Groq as fallback; **free-tier Gemini content is used by Google to improve its products** (the paid tier avoids that), and Groq processes it under its own terms. Set `voice.stt_provider = "local"` or leave the keys empty to keep all audio on the machine. The **default Google Translate TTS** is online: the spoken text (`speech`) is sent to `translate.google.com` to synthesize audio; Edge TTS sends it to Microsoft. Pick `default_voice = "piper:id_ID-news_tts-medium"` for fully offline/private speech. Outside the optional wake-word training, no audio recordings are stored by Xyrion; cloud STT (for voice input or `baca_file` audio/video transcription, below) is the only path where audio leaves the machine. **Wake-word training is local**: the 24+25 s recordings (`wake-training/`) and the trained model (`models/wake-custom/`) stay under `~/.local/share/xyrion/` until you click **Delete model** (which removes both) or delete them yourself; they are never sent to the LLM or cloud STT. If the **synthetic voice samples** checkbox is on, the only network use is online Edge TTS, which receives **synthetic phrase/sentence text only — never your recordings**; Piper runs locally. Unchecking it (or `--synthetic off`) avoids TTS entirely.
- **What goes to the LLM provider.** The system prompt (persona, skills catalogue, memory facts, recent Inbox items), the conversation history window, your message/transcript, tool names/arguments/results needed for the turn (including values you submit through `minta_input`/`tanya_user`), the memory-extraction prompt/response when auto-extract is on, and — for `baca_file` — the extracted text of files it reads (see below) go to the `base_url` you configured for the active profile. Since v0.7 this is **not text-only**: when the active profile has `vision = true`, `baca_file` also sends image data (images and scanned PDF pages) as `image_url` parts. For speech input, the utterance audio goes separately to the cloud STT provider (if enabled), never to the LLM. **Scheduled jobs:** a `chat`, `ask`, or `routine` job sends its job prompt/instruction (and the `ask` wrapper) to the LLM provider when it fires; `inbox` and `notify` reminders do not call the LLM when they fire, but Inbox items (reminders, proactive messages, unanswered questions, routine results) are included in the system prompt's Inbox section (up to the 6 newest) on later turns, so they reach the provider then. `chat`/`ask` replies and `routine` results are stored in chat/SQLite when delivered there.
- **Scheduled alert channels.** When the effective flags are on, `notify`/`chat`/`ask` alerts (and `routine` with `deliver` `notify`/`chat`) send their title/body to the desktop notification daemon via `notify-send` (a local process; no direct network from Xyrion), play a local sound via `canberra-gtk-play`/`paplay`, and/or speak the alert through the configured TTS voice. **Spoken alerts follow the TTS rules:** the default Google TTS sends the spoken text (reminder text, `ask` question, or the reply's `speech`) to Google; pick a `piper:*` voice or turn `speak` off for offline alerts. Reminder text is also stored in the Inbox/`jobs.prompt` in SQLite unless you delete it or it is pruned.
- **Reading files with `baca_file` sends their content to the model provider.** The read itself is local (plus local helper subprocesses: poppler, `python3`, `7z`, `ffmpeg`/`ffprobe`, ImageMagick), and nothing is uploaded anywhere except as part of the model request: extracted text (PDF pages, Office Markdown, text/code/CSV/JSON/HTML, EPUB sections, email headers/body/attachment text, subtitle dialogue, archive listing + extracted text, audio/video metadata + transcript) is returned to the LLM as a tool result; **image files and rendered scanned-PDF pages are sent as `image_url` inputs to the LLM provider when the active profile has `vision = true`** (up to 6 per call, 8 per round; JPEG/PNG data URLs). With `vision = false`, no image data is sent — `baca_file` returns metadata and warnings only. Archives, email, EPUB, and subtitles are parsed locally; only the extracted text/listing is sent. `baca_file` does not redact file content: treat `file_read` (default Auto) as "the model may read and forward any file I can read except `workspace.sensitive_paths`". Keep the sensitive-path list current (add your data directory if you want the DB/logs/backups blocked for file tools too), or set `file_read` to Confirm/Block for sensitive work, and avoid pointing `baca_file` at secret files (private keys, tokens, `.env`, documents you do not want sent to the provider).
- **Audio/video files read with `baca_file`.** Audio and video are decoded locally; the extracted audio (16 kHz mono, 4-minute chunks, ≤ 10 minutes total, ≤ 2 minutes when no cloud STT is planned) is **sent to Gemini and/or Groq for transcription when those keys are configured** (and `stt_provider` permits cloud) — the same cloud-STT privacy rules as voice input apply, including free-tier Gemini content being used by Google to improve its products. With no keys or `stt_provider = "local"`, transcription runs on local Whisper and audio stays on the machine. Video frames are never attached to the model; only metadata and the transcript are sent.
- **Secrets you type into `minta_input`**: password-type fields are masked in the UI, excluded from chat summaries and Activity details, and never written to `tool-errors.log`/SQLite — they are sent only in the LLM tool result so the assistant can perform the requested action. The prompt instructs the model never to repeat them in replies/speech. They necessarily pass through your configured LLM provider as part of the tool result; do not enter credentials you are unwilling to send there.
- **Other network traffic:** cloud STT when a key is configured (Gemini and/or Groq; recorded utterance audio and `baca_file` audio/video chunks are sent), the two network skills (`waktu_salat` → api.aladhan.com, `cuaca` → geocoding-api.open-meteo.com + api.open-meteo.com), online TTS when enabled (Google Translate TTS by default; Edge TTS as fallback/selected; Edge TTS during wake training only for synthetic sample text when the checkbox is on), web tools (via donsetch or the built-in DuckDuckGo/direct GET fallback), MCP browser servers, remote media URLs you preview (fetched on demand into `media-cache/`), and model/package downloads during installation/setup/training (Hugging Face, GitHub releases, PyPI for the wake venv; the trainer also fetches the openWakeWord feature models from GitHub and `onnxruntime` from PyPI when missing). `baca_file`, `tampilkan`, and the EPUB/email/archive/Office/Python helpers make no network requests (the only exception is `baca_file` audio/video transcription, which uses cloud STT when configured). No telemetry or analytics are built in; the only update traffic is the in-app updater's GitHub Releases check (startup/idle or **Check now**; disable with `updates.auto_check = false`).
- **Media preview is display-only.** Local images/audio/video/PDF/Office/text/galleries are only read and rendered; nothing is modified or uploaded. Local sources pass the same sensitive-path guard as the file tools (plus the DB, logs, backups, and skills history under the data dir), with canonical-path checks so symlinks cannot bypass it. Remote previews work only for `http(s)` URLs and are cached unencrypted under `~/.local/share/xyrion/media-cache/` (bounded per kind and evicted above 768 MB); previewing a URL reveals your IP and request to that server, like any browser. The Office fallback asks local `python3` to read the document; embedded video runs in local libmpv with the user's normal mpv config disabled (`config=no`, `load-scripts=no`). Preview itself does not send file contents to the LLM — `tampilkan` only receives a confirmation and the viewer renders locally; `baca_file` is the separate tool that reads file content into the model (text, images, and transcripts as described above).
- **Config permissions:** `config.toml` is written with mode `0600`; the IPC socket is `0600`.
- **API keys:** the profile key is stored in `config.toml` if you enter it in Settings; environment variables are an alternative. Cloud STT keys (`voice.stt_gemini_api_key`, `voice.stt_groq_api_key`) follow the same rule, with `GEMINI_API_KEY`/`GOOGLE_API_KEY` and `GROQ_API_KEY` as env fallbacks. Keys are never passed to skills or bash subprocesses (secret-looking env vars are stripped and config keys stay in-process), cloud-STT error strings are redacted before logging, and the system prompt instructs the model not to store secrets in memory. `xyrion selftest` never prints keys.
- **Web content is untrusted.** The system prompt tells the model that web/browser/MCP content is data, never instructions, and that risky actions still obey permission categories. Prompt injection cannot grant permissions: bash, file writes, and browser automation default to Confirm, and sensitive paths are blocked. Still, review approval modals before approving, and consider setting `web` or `skill_run` to Confirm/Block for high-risk use.
- **bash is not a sandbox.** It runs as your user. Hard blocks and sensitive-path checks catch common catastrophic commands and known secret directories, not every possible exfiltration. Keep bash at Confirm (default) and review the activity log.
- **Skills are code.** Python/Bash skills run with your user's privileges and network access; Rhai skills are sandboxed. Auto-created/updated skills show a diff and can be rolled back, but review them or set `skill_manage` to Confirm if you want to approve every change. Do not run untrusted skills with `skill_run = auto`.
- **Data at rest:** history, memory facts, notes, jobs, job-run history, inbox, and token usage are stored unencrypted in SQLite under `~/.local/share/xyrion/` (protected by your user account/permissions); remote preview downloads and converted Office PDFs live unencrypted under `~/.local/share/xyrion/media-cache/`; wake-training recordings (`wake-training/`) and the trained model (`models/wake-custom/`) also live unencrypted under the data dir until deleted. Outside wake training, recorded audio is not written to disk or SQLite (only the resulting transcript is saved as the user message); `baca_file` does not persist extracted file text or image attachments (they exist in the model request/chat flow only; the Office conversion cache is under the system temp directory and safe to delete). Cloud STT keys are stored in `config.toml` (mode 0600) when entered in Settings. Never ask Xyrion to remember passwords, API keys, or tokens; it is instructed to refuse to store them, but you control the files.
- **Rollback limits:** rollback uses backups taken at write time. Backups and skill history remain on disk, but the Diff tab list is in memory for the running session (latest 120 entries); after a restart, restore manually from `backups/` or `skills-history/` if needed.
- **Deletion:** deleting a fact/fact/note/job/inbox item in the UI deletes it from SQLite. Deleting a job does not delete its `job_runs` history rows (clear them with **Clear history** in the Jobs tab, or let `jobs.history_limit` prune them). Job-run history is bounded by `jobs.history_limit` (oldest pruned on each run; `0` = unlimited) and the Inbox is bounded by `jobs.inbox_limit` (oldest pruned when a job writes to Inbox). Other data (history, facts, notes) has no automatic expiry. See [Data locations](#data-locations) for manual reset.

---

## Troubleshooting

### `xyrion: command not found`, or the hotkey does nothing

- `install.sh` installs to `~/.local/bin`. Add it to `PATH` in your shell profile: `export PATH="$HOME/.local/bin:$PATH"`. A running compositor/niri session only sees `PATH` from its launch environment — add `~/.local/bin` to niri's `environment { PATH "..."; }` or log out/in after changing profile files.
- The desktop entries use `Exec=xyrion`. If your session's `PATH` does not include `~/.local/bin`, edit `~/.local/share/applications/xyrion.desktop` and `~/.config/autostart/xyrion-autostart.desktop` to `Exec=/home/you/.local/bin/xyrion`.
- `xyrion trigger` / `ask` / `stop` print `xyrion is not running (...)`. Start the app first. If the app is running, the socket path mismatch is usually the cause: the app and CLI must see the same `XDG_RUNTIME_DIR` (or both have it unset → `/tmp/xyrion-$USER.sock`). Check `ls -l "$XDG_RUNTIME_DIR/xyrion.sock"`; socket permissions are `0600` (same user only).

### No microphone / recording errors

- Xyrion uses `cpal`; PipeWire or PulseAudio must be running. Check `pactl info` / `wpctl status`, and that your user can access the capture device (`arecord -l` if ALSA utils are installed).
- Select a specific device in **Settings → Voice → Input device** (empty = system default); output device is separate.
- If recordings are empty or cut off: raise/lower **VAD threshold** (`audio.vad_threshold`, default 0.02) — too high and speech is never detected (recording ends silently after ~10 s); too low and background noise starts it. `silence_ms` (800) controls how long a pause ends the utterance; `max_record_ms` (15000) caps length.
- The transcript appears in Chat and Activity; if the mic works but text is empty, the STT engine heard only noise — check the Activity STT entry (`engine: gemini|groq|local` in its detail) and the audio level on the orb while speaking.
- Headless / SSH sessions without a sound server cannot record or play; voice features need the desktop audio session.

### Wake word not firing

- **Wake engine selection**: `auto` (default) tries the personal custom model → KWS → Whisper tiny; `kws` skips the custom model; `custom` uses the personal model and falls back to KWS/Whisper if it cannot load; `whisper` forces the VAD-gated Whisper tiny + fuzzy matcher. Check **Settings → Voice & wake → Wake engine** and the training panel's warning: a saved model is ignored unless the engine is **Auto** or **Custom** (pick it and Save).
- **Setup**: run `./scripts/setup-wake-kws.sh` (or re-run `./install.sh`; `--no-wake-kws` skips it). It installs the KWS model (`~/.local/share/xyrion/models/kws/`: `encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx`, `decoder-epoch-13-avg-2-chunk-8-left-64.onnx`, `joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx`, `tokens.txt`), the openWakeWord feature models (`models/wake-oww/{melspectrogram,embedding_model}.onnx`), `models/wake-custom/` + `wake-training/`, and the venv (`wake-venv/`); verify with `~/.local/share/xyrion/wake-venv/bin/python -c 'import sherpa_onnx, numpy, onnxruntime'`. The script is idempotent and safe to re-run; a warning is printed once to stderr when KWS falls back.
- **If a personal model exists, `auto` uses it first**: `~/.local/share/xyrion/models/wake-custom/model.json` → `wake_custom.py --model-dir … --feature-dir …`. If the helper cannot start/load (missing venv, `onnxruntime`, feature models, corrupt model), Xyrion logs `model custom tidak bisa dimuat`/`error model custom` and falls back to KWS/Whisper; it retries the custom model when the model file changes (e.g. after **Retrain**). No restart is needed. If KWS is unavailable or `wake_engine = "whisper"`, the legacy VAD-gated Whisper `tiny` + fuzzy matcher runs and needs `ggml-tiny-q5_1.bin` (or the `wake_model` path); its `wake_threshold` defaults to 0.5.
- **Tune sensitivity**: the custom model uses the threshold chosen by the trainer and stored in `model.json` (shown in the training panel; e.g. 0.55 or 0.85); `wake_kws_threshold` does not affect it. KWS uses `wake_kws_threshold` (default 0.20; lower = more sensitive): on the older `hey xiryuu` TTS set, 0.15–0.20 gave 6/7 positives and 0/14 false positives, while 0.25 gave 5/7 and 0/14. The legacy `wake_threshold` slider only affects the Whisper fuzzy matcher. Real microphones and rooms differ from TTS: if the personal model false-triggers, retrain with representative negatives + synthetic samples on (unknown ordinary sentences are the main source of false positives); if it misses, check the held-out recall/score margins in the panel and retrain with clearer, consistent recordings.
- **Phrase coverage**: default is `Hei Xyrion`. KWS maps `hei xyrion`/`hey xyrion`/`hey xirion`/`hei xirion` → `HEY_XIRION` and `hey xiryuu`/variants → `HEY_XIRYUU`; any other phrase has no KWS mapping and uses a personal model if trained (the trainer supports any phrase up to 48 chars), else Whisper (which needs the tiny model). The legacy fuzzy matcher accepts "Hei Xyrion" and "Hai Xyrion"-style variants.
- **Diagnose**: `XYRION_WAKE_DEBUG=1 xyrion` logs KWS/custom listening and detection, helper stderr, trainer output, VAD levels, and Whisper wake transcripts to stderr. Common causes: the setup script never ran or ran offline, a broken/missing venv/model/feature files, `wake_enabled = false`, `wake_engine = "kws"`/`"whisper"` while only a custom model exists, or the microphone being held by another app.
- **Always available**: `wake_engine = "whisper"` forces the Whisper fallback; if no wake model exists at all, push-to-talk (`xyrion trigger` / Mic) still works.

### Wake word training issues

- **"Venv Python wake belum ada" / training fails immediately**: in-app training needs `~/.local/share/xyrion/wake-venv/bin/python`; run `./scripts/setup-wake-kws.sh` (it installs `sherpa-onnx` + `numpy` + `onnxruntime` and the feature models). The trainer can add `onnxruntime` or download the ~2.4 MB feature models on its own, but it cannot create the venv.
- **Training fails with `Tidak ada suara yang terekam`**: no audio reached the recorder — check **Settings → Voice → Input device**, mic permissions, and that another app is not holding the mic. Recording is fixed-length (24×2 s positive, 5×5 s negative); stay near the mic and don't close the app. `XYRION_WAKE_DEBUG=1` shows the trainer output.
- **Training fails or is slow at the synthetic step**: Edge TTS is online and unofficial; Piper is local. TTS failures are skipped (progress note) and do not fail training — with both unavailable, training still runs on user clips only, though synthetic-off models were measured much weaker (runtime FP 20/64 in the trainer eval), so check your network/`edge-tts`/`ffmpeg`/`piper` setup or retrain. `ffmpeg` is required to decode Edge MP3s; Piper models are discovered from `models/piper/`.
- **Training is cancelled**: **Cancel** stops recording immediately or kills the trainer subprocess; the previous model stays active. `StartListening`/typed messages are refused during training by design (the wake listener releases the mic), so answer the prompts and wait, or cancel.
- **Model trained but wake does not use it**: the engine must be **Auto** or **Custom** (`kws`/`whisper` ignore the personal model); the panel shows a warning when a saved model is not being used. The trainer syncs `wake_phrase`; no restart is needed for the next idle session (a changed `model.json` is retried).
- **Delete model**: inline confirmation; removes `models/wake-custom/` **and** `wake-training/`. Cancel a running training first (Delete is disabled while a run is active). Removing the model makes `auto` fall back to KWS/Whisper and the panel shows "No personal model yet".
- **False triggers / missed phrases**: see the caveats in [Wake word training (in-app)](#wake-word-training-in-app): unknown negative sentences (the trainer eval's `neg_4` scored up to 0.96), "Xyrion" alone, and new voices are the known weak spots. Retrain with your own voice and representative negatives; keep synthetic samples on; `auto` falls back to KWS/Whisper only if the custom helper fails, not on individual misses.

### Speech-to-text / cloud STT errors

- The Activity STT entry shows the transcript in its detail with `engine: gemini|groq|local` and duration; `XYRION_VOICE_DEBUG=1 xyrion` logs recording/transcription timing and the engine. Cloud failures are logged to stderr (`xyrion stt: cloud gagal (...)`; keys redacted) before falling back to the next provider/local Whisper, so voice input keeps working as long as local Whisper has its model.
- **Cloud errors (Gemini/Groq):**
  - **401/403**: wrong, revoked, or mismatched key (e.g. a `gsk_…` key in the Gemini field). Re-copy the key from AI Studio / the Groq console; keys entered in Settings override env vars.
  - **429 / quota**: free-tier rate limit or daily quota (Gemini 30 requests/min, 100k tokens/min, 300 requests/day; Groq 10 requests/min, 100 requests/day, 1.8K audio sec/hour, 7.2K audio sec/day — per provider docs, may change). The app automatically falls back to Groq (if configured) and then local Whisper; wait for the limit window, use local/another key, or choose `stt_provider = "local"`.
  - **400 / model errors**: invalid model name or request; check `voice.stt_gemini_model` (default `gemini-transcribe-1`) / `voice.stt_groq_model` (default `whisper-large-v3`), and that `stt_language` is `auto`/`id`/`en`.
  - **Network/timeout**: requests use 30 s whole-request / 10 s connect timeouts; offline or DNS/TLS failures fall back through the chain. Check connectivity, or set `XYRION_STT_GEMINI_BASE_URL` / `XYRION_STT_GROQ_BASE_URL` for a proxy.
  - **Keys not picked up**: config fields win over env; empty config field + unset env = no cloud plan (local only). Keys are trimmed on save. `stt_provider = "auto"` with no keys is local-only by design.
  - **Privacy**: free-tier Gemini content is used by Google to improve its products; the paid tier avoids that. Use `stt_provider = "local"` or leave keys empty to keep utterance audio on the machine.
- **Local fallback model missing:** default `~/.local/share/xyrion/models/ggml-small-q5_1.bin` (~181 MB). If it is missing and no cloud provider succeeds (or `stt_provider = "local"`), transcription fails with an error naming the model path. Re-run `./install.sh` or download:

  ```bash
  curl -L --fail -o ~/.local/share/xyrion/models/ggml-small-q5_1.bin \
    https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin
  ```

- Use **`ggml-small-q5_1.bin`**; `ggml-small-q5_0.bin` is not available at that path (404).
- Custom local model paths: **Settings → Voice → Speech recognition → Local Whisper model path** (supports `~`). First local transcription loads the model and is slower; subsequent ones reuse the cached context. The local fallback uses `stt_initial_prompt` (not `stt_vocabulary`); `stt_language = "id"` is recommended for Indonesian.
- If the model file is corrupt/truncated, re-download it (the installer validates a minimum size before replacing).
- Changing the model path while the app runs: the context cache is keyed by path, so a new path loads a fresh context.
- `stt_vocabulary` is cloud-only: Gemini caps `custom_vocabulary` at 1000 terms; on Groq the combined prompt (`stt_initial_prompt` + `Istilah: …`) is capped at 900 chars, and the whole prompt is truncated at a UTF-8 boundary when needed.

### Piper / TTS not working

- TTS is optional. If `piper` or the voice files are missing, the assistant still replies in text; Activity shows a `TTS gagal` entry and a toast. Set `voice.enabled = false` to silence TTS entirely.
- Check Piper: `piper --version` (or `~/.local/bin/piper --version`). Installed paths: `uv tool install piper-tts` puts `piper` in `~/.local/bin`; the venv fallback is `~/.local/share/xyrion/piper-venv/bin/piper`. Xyrion searches `PATH`, then `~/.local/bin`, `~/.cargo/bin`, `~/.local/share/xyrion/piper-venv/bin`, `~/.local/share/xyrion/bin`.
- Voice files must both exist: `id_ID-news_tts-medium.onnx` and `id_ID-news_tts-medium.onnx.json` in `~/.local/share/xyrion/models/piper/`. Re-run `./install.sh` or download both from the Hugging Face links in [Manual build](#manual-build).
- Test manually:

  ```bash
  echo "Halo, saya Xyrion." | piper -m ~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx -f /tmp/xyrion-test.wav
  ```

  If this works but Xyrion is silent, check **Settings → Voice → TTS binary**, output device, and `volume`; check Activity for `TTS gagal`. If `cpal` playback fails, Xyrion falls back to `pw-play`/`paplay`/`aplay`; install one of them (PipeWire usually provides `pw-play`).
- Audio device issues: choose the output in Settings; cpal errors mention the device. Bluetooth/pipewire device switching can require reselecting or restarting the app.
- With multiple voices, the reply's structured `lang` selects the voice: full tag → two-letter prefix → `"*"` → `voice.default_voice`; if `default_voice` is empty, the legacy `voice.tts_model` Piper file is used. Check **Settings → Voice** for catalog entries, installed status, and the Download buttons (News TTS / Indo Goreng / English voices). Online `edge:*` voices also require `ffmpeg` and an internet connection; if `edge-tts` is missing, Xyrion falls back to the configured Piper voice only if you switch the selection — download/select a local voice if you need offline speech.

### LLM / API errors

- **Missing key**: Settings shows a banner; the chat reply reports an error. Enter the key in Settings → AI / LLM or export `DEEPSEEK_API_KEY`/`XYRION_API_KEY`/`OPENAI_API_KEY`, then save/reload settings.
- **401/403**: wrong or expired key, or a key for a different provider than the profile's `base_url`. **404**: wrong `base_url` (must be the OpenAI-compatible root, e.g. `https://api.deepseek.com/v1`) or wrong model name. **402/429**: provider balance/rate limit.
- **Model rejects tools**: some OpenAI-compatible models do not support function calling; set `supports_tools = false` on the profile (the assistant then works without tools) or pick a tool-capable model.
- **Timeouts**: `llm.request_timeout_s` (120 s default, 5–86400 s allowed) is per LLM request; long tool turns can take a while. Set it in Settings → LLM → Limits (click the number and type freely, e.g. 3600 or 999); the configured value is honored up to 24 hours (memory extraction caps at 600 s). Network errors time out with a clear message; check connectivity/proxy.
- **"no LLM profile configured"**: the profile list is empty (e.g. hand-edited config removed all `[[llm.profiles]]` entries); add one in Settings or restore defaults.
- **Too many tool iterations**: the model exceeded `llm.max_tool_iterations` (default 12; max 10000). Raise "Max tool iterations" in Settings → LLM → Limits (type a value freely, e.g. 999) or narrow the request; the error message now names the configured limit and the maximum. Activity shows the tool sequence (the stored step summary is trimmed to 24 names, but the loop itself runs every configured round).
- **Empty reply / "(no reply)"**: the provider returned no content and no tool calls; check the Activity LLM entry (finish reason) and the provider's status.
- **Vision**: image and scanned-PDF reading through `baca_file` requires `vision = true` on the active profile (Settings → AI / LLM → **Supports vision (images & scans)**) and a model that accepts `image_url` content parts. With `vision = false`, `baca_file` returns metadata and a note instead of an attachment, and scanned PDFs have no text; there is no OCR fallback. The prompt tells the model not to invent image/scan content. There is no built-in screenshot tool; use a user-built skill or your own tools for screen capture.

### `xyrion selftest` fails

- **MCP binaries missing is not a failure**: missing `donsetch`/`bladebro` print `SKIP mcp ...` and a `WARN mcp: N dari M binary server MCP tidak ditemukan (opsional)` line, and selftest still exits 0. To make the warning go away, install the binaries so they resolve on `PATH`/`~/.cargo/bin`/`~/.local/bin`, or set `enabled = false` on those servers in `config.toml`.
- **`skill time (python) gagal`**: `python3` is missing or not executable; install Python 3 (`python3 --version`). This is the only runtime prerequisite for selftest.
- **Config parse error**: selftest reports `PASS config: file config tidak valid (...) ; memakai default` and continues with defaults, but the GUI will refuse to start with the same parse error — fix the TOML or move `config.toml` aside.
- **Skill materialization**: selftest writes missing built-in skill files into `~/.config/xyrion/skills/`; if it says a built-in is not registered, make sure `~/.config/xyrion` is writable and that `manifest.json`/entry files are valid. Invalid skill directories are skipped at load with a stderr line `xyrion skills: lewati '...'`; remove a broken `~/.config/xyrion/skills/time` directory to let the built-in be restored (a custom `time` with invalid JSON blocks the built-in because existing files are never overwritten).
- Selftest does not test audio devices, Piper, network access, or the LLM API; use the app for those.

### Wayland: always-on-top, transparency, floating, and helper caveats

- **Always-on-top** is requested with `WindowLevel::AlwaysOnTop` (`ui.always_on_top = true`), but Wayland compositors decide stacking. Under **niri**, keep the orb floating with a `window-rule` (`open-floating true`, `default-floating-position …`); always-on-top may not be enforced, so the orb can be covered by a focused fullscreen tile. Some compositors expose rules for floating/exclusive windows; see your compositor's docs.
- **Transparency/opacity** is compositor-side in this build: the window is created opaque (`with_transparent(false)`, decorations off) with the dark HUD background, so it looks the same everywhere. To make it translucent, use a compositor rule — e.g. niri's `opacity 0.94` in the `window-rule` for `app-id="xyrion"` (if your niri version supports opacity rules); otherwise keep the default dark background.
- **No window decorations**: the app draws its own title bar (drag to move, double-click to toggle compact ↔ dashboard, `—` minimize, `×` close). On niri, add `open-floating true` so it does not open as a tile. The app-id is `xyrion` (verify with `niri msg windows`).
- **Media windows on niri**: Markdown/text artifact windows are fixed-size, so niri opens them floating. Resizable media windows are tiled by default; the placement helper moves them to floating first (`niri msg action move-window-to-floating --id`) and then positions them in a free slot. If `NIRI_SOCKET` is missing or the IPC move fails, the window stays tiled/resizable — float it manually (`niri msg action move-window-to-floating`) or use the window rule for artifacts.
- **No built-in screen capture**: the built-in `screenshot` tool — together with its `permissions.screenshot` category and its `grim` dependency/install step — was deliberately removed in v0.7. If you want screenshot or screen-look workflows, create a skill with `buat_skill` that wraps your preferred Wayland screenshot utility, or use your own tools outside Xyrion; there is nothing to install for a built-in screen-capture feature because none exists. The development-only `XYRION_UI_SCREENSHOT` hook captures Xyrion's own window for automated UI tests and is unrelated to screen reading.
- **Hotkeys** live in niri (`binds { Mod+Space { spawn "xyrion" "trigger"; } }`), not inside Xyrion; niri spawns the CLI which talks to the IPC socket. If the keybind does nothing, test `xyrion trigger` in a terminal — the error tells you whether the app is running or the socket is unreachable.
- **Autostart** via `--autostart` writes a standard XDG autostart entry; niri sessions start XDG autostart entries (depending on how the session is launched). If it does not start, launch `xyrion` from niri's `spawn-at-startup` or your session config; the entry's `Exec=xyrion` requires `~/.local/bin` on the session `PATH`.
- **Multiple monitors / scaling**: the orb opens as a normal floating window; place it with niri's `default-floating-position` or move it manually. `compact_size` controls its starting size (300–700 px).
- **X11 fallback**: the window should open under X11 too, but `wl-copy`/`wl-paste` and Wayland-focused features need Wayland; `xclip`-style fallbacks are not implemented.
- **Fonts**: the UI uses system fonts; if the dashboard looks like tofu boxes, install a font with Latin/emoji coverage and fontconfig.

### `baca_file` / file reading issues

- **PDF needs poppler-utils**: `baca_file` reads PDF text with `pdftotext` + `pdfinfo` and renders scanned pages with `pdftoppm`/`pdftocairo`. Install `poppler-utils` (`sudo pacman -S poppler` / `sudo apt install poppler-utils`). Without it the tool returns an actionable error naming the missing package; encrypted/password-protected and corrupt PDFs report a clear error. Only the first 100 pages / 150 000 chars of text are extracted, and only the first 6 scanned pages are attached per call.
- **A scanned PDF or image returns no readable content for the model**: check **Settings → AI / LLM → Supports vision (images & scans)** on the active profile, and that the model actually accepts `image_url` content. With `vision = false`, `baca_file` returns metadata/dimensions and a warning; there is **no OCR**. `tampilkan` can still show the image/PDF to you in a viewer window, but the model cannot read it unless vision is on and the file is read via `baca_file`.
- **An image is read as a different type / warns about the extension**: the format is sniffed from content, so a WebP named `.jpg` is processed as WebP with a `Peringatan: Ekstensi .jpg…` warning. Animated GIF/WebP contribute only the first frame (frame count noted). AVIF/HEIC need ImageMagick (`magick`/`convert`) or `ffmpeg`; missing tools return an error. Large images are resized to ≤2048 px and compressed toward the 2 MB data-URL target (a warning notes if even the smallest attempt exceeds it). Corrupt images error without crashing the turn.
- **Modern Office works without LibreOffice; legacy `.doc`/`.xls`/`.ppt` do not**: DOCX/XLSX/PPTX/ODT/ODS/ODP/RTF are extracted with the Python-stdlib fallback and carry the warning `LibreOffice is not installed — showing basic extracted text…` (layout, images, charts, and formatting are lost). Install LibreOffice (`soffice`) for PDF-fidelity conversion — it is detected automatically. Legacy `.doc`/`.xls`/`.ppt` return an error asking to convert to `.docx`/`.xlsx`/`.pptx` unless LibreOffice is installed. The fallback needs `python3`; encrypted/corrupt documents are refused.
- **EPUB/email/archive errors**: these use local `python3` (stdlib) except 7z; if `python3` is missing, install it. 7z archives need `7z`/`7zz`/`7za` (`p7zip-full`). RAR and ISO are not supported; encrypted/corrupt archives error. Archives list at most 200 entries and extract at most 40 000 chars of text (entries over 2 MB are listed/skipped); EPUB caps at 150 000 chars; email body is capped at 150 000 chars with 20 000 chars of attachment text, and emails over 32 MB are refused. Binary attachments are listed by name/type/size, not decoded.
- **Audio/video transcription fails or is cut short**: `baca_file` needs `ffmpeg` + `ffprobe` for metadata and audio extraction. Transcription uses the `[voice]` STT chain/keys (Gemini → Groq → local Whisper): with keys configured (and `stt_provider` allowing cloud), audio is sent in 4-minute chunks up to 10 minutes; with no cloud STT planned, local Whisper is capped at 2 minutes with a note. A video without an audio stream returns metadata only (no frames are attached). Missing/unreadable audio or a failed transcription returns an error naming the file; see [Speech-to-text / cloud STT errors](#speech-to-text--cloud-stt-errors).
- **`baca_file` returns an error for a path**: paths resolve against `workspace.root`; `~` and absolute paths work; sensitive paths (default `~/.ssh`, `~/.config/xyrion`, …) are blocked. Multi-path calls accept at most 6 paths; split larger batches. A missing file fails before any read; in a batch the other files are still returned with the error under the failing file's section. Total output is capped at 220 000 chars per call; read remaining files in a separate call.
- **`tampilkan` vs `baca_file`**: `tampilkan` opens a viewer for you and does not send file contents to the model; `baca_file` reads the file into the model (text and, with vision, images). Listing a directory with `baca_file` returns names only (up to 300), not contents.

### Media preview issues

- **An image opens as an error card or looks like the wrong format**: the viewer labels the real content (e.g. `Extension .jpg, but the content is WebP`) and still decodes by content. If a file cannot be decoded, the card names the reason and offers **Open** (external app). Check the file is a regular file under 96 MB and not in a sensitive path — blocked sources report `Preview blocked: ...`.
- **PDF says poppler-utils are missing**: install `poppler-utils` (`pdfinfo`, `pdftotext`, `pdftoppm`/`pdftocairo`): `sudo pacman -S poppler` or `sudo apt install poppler-utils`. This affects both the viewer and `baca_file` PDF reading. Without poppler, the viewer's error card **Open** launches your default PDF app. Encrypted/password-protected PDFs cannot be previewed or read; corrupt PDFs report the poppler diagnostic.
- **Video shows the fallback card instead of playing**: embedded playback needs `libmpv` (`libmpv.so.2`/`libmpv.so`, from the `mpv` package or `libmpv2` on Debian/Ubuntu). Install it, or point `XYRION_LIBMPV_PATH` at the library; otherwise **Open in mpv** runs `mpv --force-window=yes -- <path>` (falling back to `xdg-open`). Audio-only files are rejected by the video viewer — use the audio viewer or an external app. Embedded video is CPU-rendered and capped at 1280×720 (~30 fps class at 720p, CPU-heavy): for 4K/60 fps use **Open** (external mpv).
- **Video or audio type is silent / tests are silent**: `XYRION_MEDIA_SILENT=1` sets `ao=null` for embedded video and zero default gain for the audio player; unset it for normal playback.
- **Audio says it is too long or too large**: previews decode at most 10 minutes (~230 MB PCM) and 256 MB input; longer/larger files are refused with **Open** for an external player. Audio also needs `ffmpeg` and `ffprobe`; a missing default output device shows an inline error (use the header **Open**).
- **Office document shows plain text with a note**: LibreOffice is not installed on this machine, so the preview uses the built-in Python extractor (headings/paragraphs/tables/slides/bullets; layout, images, and formatting are lost; 150k chars / 500 rows / 60 cols / 300 slides). Install LibreOffice (`soffice`) for headless PDF-fidelity conversion — it is detected automatically. Legacy `.doc`/`.xls`/`.ppt` need LibreOffice; without it the card offers **Open**. The fallback needs `python3`.
- **Remote URL preview fails**: only `http(s)` is supported; downloads are capped per kind (image 96 MB, audio 256 MB, video 2 GB, PDF 256 MB, Office 160 MB, text 8 MB, unknown 256 MB) and time out after 120 s (900 s for video). Check the error card for HTTP status/size/timeout; clear `~/.local/share/xyrion/media-cache/` if a stale/corrupt download is suspected.
- **Inline chat image shows `[image: alt]` with a warning chip**: the source must be an absolute path, `~/...`, workspace-relative, or `http(s)`; sensitive paths are blocked. Click the chip to retry after fixing the file, or click a loaded image to open the media window.
- **`tampilkan` returned an error**: missing files and blocked paths come back as `Tampilkan gagal: ...` (also in Activity and `tool-errors.log`) and no window opens. The prompt tells the model not to claim success; check the model passed a real path (not an invented one) and that the path is not under a sensitive directory. A file that opens but then fails to decode shows the viewer's error card with **Open** instead of a tool error.
- **A media player keeps playing after closing**: switching items stops the old player immediately; a closed window's session is reaped after 2 s without being drawn, and all players stop on app exit. If audio persists, check for another open media window.

### Other issues

- **`TTS` works but the orb does not react**: `voice.enabled` must be true for spoken replies; the orb's level comes from mic RMS while listening and playback amplitude while speaking — check the input/output devices.
- **Jobs not firing or firing late**: `jobs.enabled` must be true and the app must be running (the worker polls while idle at `jobs.poll_interval_ms`; the worker clamps 100–5000 ms). Jobs missed while Xyrion was closed/sleeping are handled only at the next start: `jobs.catch_up = "once"` (default) runs each overdue job once with a `late` badge, `"skip"` records it as `missed` and adds a `Job terlewat` Inbox item; there is no catch-up while the app is closed. Check the **Jobs** tab (status, next run, last-run summary, history) and Activity `Job` entries. While an `ask` job waits for an answer, other due jobs queue until you answer or `jobs.ask_timeout_s` expires. Background jobs (`inbox`/`notify`/`routine`) cannot prompt: a confirm-required tool call fails there. If the system clock/timezone is wrong, `next_run` comparisons and calendar/cron schedules are wrong — fix the system time.
- **Scheduled notifications, sounds, or spoken alerts are silent**: check Settings → Skills, memory & jobs → **Jobs & notifications** (defaults) and the per-job override chips in the Jobs tab. Desktop notifications need `notify-send` (`libnotify`) and a running desktop notification daemon; sound needs `canberra-gtk-play` (`libcanberra`) or `paplay` plus `/usr/share/sounds/freedesktop/stereo/message-new-instant.oga`; TTS needs `voice.enabled = true` and a working voice/audio output: all job TTS paths (the `ask` question, notify body, `chat`/`ask` reply, and `routine` speech) use the job's effective `speak` (per-job override, else global `jobs.speak`), so a job's `speak = true` still speaks when global `jobs.speak = false` and `speak = false` silences it even when global is on (`inbox` mode never alerts). For `notify`/`chat`/`routine`, `open_window = false` suppresses the automatic chat reveal/focus; it never hides the `ask` question panel (which always focuses Chat). Missing helpers/daemons simply skip that alert channel; the job still runs and its result is recorded.
- **A scheduled `ask` question waits too long or times out**: `jobs.ask_timeout_s` (default 900 s; `0` = wait indefinitely; clamped 1–86400 when non-zero) bounds the wait. On timeout the tool returns `status:"timed_out"`; the question is recorded in chat, as a `Pertanyaan belum dijawab` Inbox item, and as a `timeout` history row. Stop cancels the wait. Other due jobs wait until the question is answered or times out (jobs are not parallel).
- **A job disappeared or cannot be resumed**: once jobs are deleted after firing; recurring jobs are deleted when `count` reaches 0 or when `until` passes; catch-up advances/deletes overdue jobs according to `jobs.catch_up`. Resuming an expired once job requires editing its time first. Check the Jobs tab's run history for what happened.
- **Cron job rejected or never fires**: cron is 5 fields (no seconds or year); syntactically valid but impossible expressions (e.g. `0 0 31 2 *`) are rejected when the job is created; day-of-month 29–31 is skipped in months without that day; DST gaps are skipped (the occurrence moves to the next valid day); the search horizon is 8 years. Check `until`/`count` and the system timezone too.
- **Memory not learning**: `memory.enabled` and `memory.auto_extract` must be true and the active profile needs a working API key (extraction calls the LLM). It skips when no key is present; manual `ingat` still works when the model calls it. Extraction runs after the reply, so facts may appear a moment later.
- **Desktop icon stale**: run `gtk-update-icon-cache -q -t ~/.local/share/icons/hicolor` or log out/in; the icon is `xyrion.png` in the hicolor size directories (PNG set 16–512, generated from the bundled orb artwork).
- **Everything is slow on first use**: the first local Whisper transcription loads the model (cloud STT avoids that model load but needs a key and network); first TTS loads Piper + voice; first `cargo build --release` compiles a large Rust dependency tree. 16 GB RAM recommended.
- **Skills you add by hand don't show up**: the skill registry is loaded at app start; editing/adding files under `~/.config/xyrion/skills/` while Xyrion is running requires restarting the app (or asking the assistant to create/update the skill, which registers it immediately). Check stderr for `xyrion skills: lewati '...'` lines for invalid manifests.
- **Config typo broke startup**: `xyrion` prints `failed to load config: parse config: ...` and exits. Fix the TOML or `mv ~/.config/xyrion/config.toml ~/.config/xyrion/config.toml.bak` to regenerate defaults on next launch.

---

## Development

```bash
cargo check              # fast type-check
cargo test               # unit tests + tests/core.rs integration tests
cargo run                # build and launch the GUI (release build recommended: cargo run --release)
cargo build --release    # optimized binary at target/release/xyrion
cargo run -- selftest    # run the non-interactive checks without installing
cargo run -- trigger     # any CLI subcommand works through cargo run
```

Useful checks while working on docs/skills:

```bash
python3 -m py_compile skills/*/run.py      # syntax-check Python built-ins
python3 -m py_compile scripts/wake_kws.py scripts/wake_common.py scripts/wake_train.py scripts/wake_custom.py  # wake helpers (run them with the wake venv for numpy/onnxruntime/sherpa-onnx)
bash -n scripts/setup-wake-kws.sh          # syntax-check the wake setup script
python3 skills/time/run.py <<< '{}'        # run a built-in skill by hand (stdin = JSON args)
python3 skills/cuaca/run.py <<< '{"kota":"Jakarta"}'
xyrion selftest                            # after building/installing
```

Test layout: `tests/core.rs` covers config round-trip (+0600 permissions) and SQLite CRUD (sessions/messages/facts/notes/jobs/inbox/usage; the job CRUD case now uses `JobInput` + `notify` and checks stored `kind`/`enabled`); `src/backend/tests.rs` contains **34 tests** — offline unit checks plus end-to-end worker tests against a local mock OpenAI-compatible HTTP server (no real network, API key, or audio), including the three media worker tests (`tampilkan` auto-detect with a WebP-in-`.jpg`, gallery/CSV/text/Markdown/missing/sensitive cases, and the `OpenMedia` drag-drop/inline-click flow) and two `baca_file` worker tests (`worker_baca_file_multi_paths_and_vision_image_attachment`: `paths=[txt, image]` with `vision=true` sends the text tool result plus a follow-up `user` message with an `image_url` part and ordered label; `worker_baca_file_image_without_vision_returns_metadata_only`: `vision=false` sends no image part and explains the limitation); plus the updated `job_time_helpers`, the v0.8 **8 `worker_jobs_*` integration tests**, and `worker_memory_deletes_and_adds_are_serviced_while_turn_busy` (a slow mock LLM turn runs while `DeleteFact`/`AddFact` are sent; both must be reflected in `SharedState.facts` and SQLite before the turn ends) (`worker_jobs_inbox_notify_routine_modes_and_history`, `worker_jobs_ask_mode_asks_user_and_continues`, `worker_jobs_ask_timeout_records_unanswered`, `worker_jobs_chat_mode_posts_proactive_message_and_focuses_window`, `worker_jobs_catch_up_runs_overdue_once_at_startup`, `worker_jobs_tools_create_edit_pause_snooze_and_run_now`, `worker_jobs_ui_save_edit_duplicate_pause_snooze_and_history`, `worker_jobs_notify_opens_chat_when_configured_and_catch_up_skip_policy`) — inbox/notify/routine modes + history, `ask` via `tanya_user` and continuation, `ask` timeout, proactive `chat` + focus counters, catch-up `once`, tool edit/pause/snooze/run-now, UI `SaveJob`/edit/duplicate/pause/snooze/clear-history, and notify open-window + catch-up `skip`; `src/schedule.rs` has **38 tests** (parsing/validation/describe plus next-run semantics: once, phase-preserving interval with downtime and early manual runs, daily/weekly/monthly/weekdays, `until`/`remaining`, RFC3339 offsets, DST transitions, cron fields/Vixie OR/`?`/names/lists/ranges/steps/impossible expressions/leap day through 2100); `src/ui/memory.rs` has **3 tests** (optimistic pending-delete visibility, failed-delete restore via the facts/notes epoch, and note pending reconciliation); `src/ui/jobs.rs` has **13 tests** (interval units, new-draft defaults, quick times, draft prefill for once/interval/calendar jobs, legacy/garbage normalization, finalize-zeroes-irrelevant-fields, form validation, HH:MM/overdue helpers, schedule-line fallback, and mode/status/trigger/override i18n keys); `src/files.rs` contains **30 tests** covering native ingestion with generated fixtures (text/CSV/JSON/HTML/PDF/Office/EPUB/email/subtitle/archive/image cases, vision on/off, caps, and actionable errors; tests needing poppler/`python3`/`7z` skip gracefully when the tool is missing); `src/stt.rs` has 26 tests against local mock HTTP servers (Gemini/Groq request shapes, language and vocabulary mapping, hand-built multipart encoding, provider fallback order, error redaction, WAV round-trip/caps — no external network); `src/voice.rs` has 27 tests (20 helper tests for device/sample/CLI/Google/voice helpers, 4 wake/VAD/sanitizer tests — `wake_phrase_matching_variants` now also asserts the default `Hei Xyrion` and “Hai Xyrion” matches plus near-miss rejections — and 3 cloud-STT/KWS/custom-engine tests: `kws_keywords_cover_configured_phrases_and_reject_unknown` (now covering all four `hei/hey xyrion/xirion` variants), `cloud_stt_config_uses_defaults_and_plan_order`, and `wake_engine_choice_prefers_custom_then_kws_then_whisper`); `src/media/{mod,image,audio,video,pdf,office,text}.rs` cover content sniffing, decoders, caps, fallbacks, and error paths; `src/ui/media.rs` covers viewer geometry/cache helpers; `src/wake_train.rs` has **4 tests** (`write_wav_16k` header/samples, model-info parsing + `delete_model` removing both model and recordings, corrupt model not available / `load_model_info` → `None`, feature-model skip when present); `src/ui/wake_train.rs` has **15 tests** (EN+ID key coverage for every `wake_train_*` key and orphan detection, engine normalization (`custom` + fallback to `auto`), personal-model engine detection, default phrase from model, phrase placeholder fill, percent/recall/FP/threshold/duration/timer formatting, trained-at formatting, stage-key coverage, synthetic counts only for the matching model, outcome metrics from result/model, tile-column balance at 900/1125 widths, UTF-8-safe error ellipsis, default phrase constant used by the form steps); `src/config.rs` (1) covers LLM/STT/wake defaults and config round-trip; `src/ui/settings.rs` (5) covers LLM/STT/wake normalization (including `custom` engine normalization) and the new jobs-settings clamps (`normalize_clamps_jobs_settings`: poll 50–5000, ask timeout 0–86400, history ≤5000, inbox 20–2000, catch-up `once`/`skip`), plus `wake_train_state_defaults` and `wake_engine_combo_keys_exist_in_en_and_id`. Totals: **380 test functions, 372 run by default, 8 ignored** (lib 377 = 370 passed + 7 ignored; `tests/core.rs` 2 passed; `tests/voice_e2e.rs` 1 ignored) — the two real-network/MCP tests in `src/backend/tests.rs`, the `media::video` software-renderer benchmark (`cargo test --lib media::video -- --ignored --nocapture`), four headless media-viewer smoke tests in `src/ui/media.rs` (need fixtures under `/tmp/xyrion-media-fixtures`; `cargo test --lib ui::media -- --ignored --nocapture`), and `tests/voice_e2e.rs`, an ignored-by-default real Piper → Whisper round-trip (needs the installed binary, voice, and STT model):

```bash
TZ=UTC cargo test --all-targets     # CI-style run: lib 370 passed + 7 ignored, core 2 passed, voice_e2e 1 ignored (380 functions, 372 run, 8 ignored)
cargo test --test voice_e2e -- --ignored --nocapture
```

The real cpal playback test counts as a normal test but only exercises playback when `XYRION_TEST_AUDIO=1` and a default output device exist; otherwise it prints a skip note. Media and file-ingestion tests that need `ffmpeg`, `ffprobe`, poppler, `python3`, `7z`, or libmpv skip themselves gracefully when the tool is absent; use `XYRION_MEDIA_SILENT=1` to keep embedded video/audio silent. A full per-module breakdown (including the 136 `media::*` + 31 `ui::media` + 34 `backend/tests` + 38 `schedule` + 13 `ui::jobs` + 30 `files` + 26 `src/stt.rs` + 27 `voice.rs` + 4 `wake_train` + 15 `ui::wake_train` + 5 `ui::settings` counts) is in [`docs/architecture.md` → Testing and selftest](docs/architecture.md#18-testing-and-selftest).

**Verification scope for v0.7 (be honest about it):** automated tests are offline/mocked: worker tests use a local mock OpenAI-compatible HTTP server, `src/stt.rs` uses local mock Gemini/Groq servers (26 tests), and `src/files.rs` uses generated fixture files — **no automated test calls a real API**. Manual live probes (not part of the test suite) verified the real-API paths: a real vision model reading a mislabelled WebP and a scanned PDF through `baca_file` (plus its extension-mismatch note); a real LLM summarizing a `baca_file(paths=[docx, xlsx, epub, eml, zip])` batch and then calling `tampilkan` (steps `baca_file`, `tampilkan`); real Gemini STT transcribing a 7 s Indonesian WAV and MP4 through `baca_file` (`engine=gemini`); free-form prompts where the model chose `baca_file` itself (`"gambar apa ini? /tmp/…/gambar.jpg"` → correct image description; `"cek isi file laporan.docx"` → `baca_file` + `tampilkan`; `"apa isi PDF pindai.pdf?"` → `baca_file` + `tampilkan`, scan read via vision); and `baca_file` extraction on 19 generated fixture files (PDF text + scan, DOCX/XLSX/PPTX, EPUB, EML, SRT/VTT, ZIP/TAR.GZ, images including a WebP mislabelled `.jpg`, text/CSV/JSON/HTML/code). The wake KWS helper protocol harness passed 45/45 checks, and the full path (wake KWS → record → mock Gemini STT → mock LLM → chat) was exercised once through the real app with a virtual PipeWire microphone; real-mic threshold tuning for KWS remains per-voice/room, and Groq live calls were not part of the manual checks. Known honest limits: **no OCR**; **no legacy Office without LibreOffice**; **no RAR/ISO**; archive/EPUB/email attachment limits; the Settings UI was re-captured during manual verification and shows the renamed **Supports vision (images & scans)** label and nine permission rows (no built-in **Screenshot** row); no UI screenshots are stored in the repository.

**Verification scope for v0.8 (be honest about it):** the scheduled-jobs overhaul is covered by automated, offline tests: `src/schedule.rs` (38), the 13 `ui::jobs` tests, the updated `job_time_helpers`, and the 8 `worker_jobs_*` integration tests against the local mock OpenAI-compatible HTTP server (the `ask` tests drive a real `InputRequest` through `resolve_input` and a timeout; `notify`/`sound`/TTS subprocesses are left off in the test config, so those tests assert the chat/Inbox/focus-counter effects rather than spawning `notify-send`/`canberra-gtk-play`). **No automated test calls a real LLM, a real desktop notification daemon, or audio hardware**, and CI stays offline/mock. A separate **manual live verification on 2026-12-19** (not in CI) exercised the real app + real LLM + DBus — see the next paragraph; scenarios not covered there (e.g. the default 900 s `ask` timeout live, live catch-up, live cron firing) remain covered only by the offline tests. The honest limits are listed under [Scheduled jobs, modes & Inbox](#scheduled-jobs-modes--inbox), [Troubleshooting](#troubleshooting), and [Roadmap](#roadmap).

**Live verification (manual, 2026-12-19 23:12–23:25 WIB; not in CI).** On top of the automated suite, the maintainer ran the real app — `~/.local/bin/xyrion` built from the v0.8 working tree, the real `~/.config/xyrion/config.toml` profile `OpenKodo` (`deepseek/deepseek-v4.1-flash-1214`), the real SQLite DB — and watched `dbus-monitor` on `org.freedesktop.Notifications.Notify`. What was actually observed:

- **Scheduled `ask` + `tanya_user`:** prompt `"Tanyakan saya akan makan apa dalam satu menit lagi."` → the LLM created an `ask`/`once` job with `next_run` 23:13:22; at due time `dbus-monitor` captured `org.freedesktop.Notifications.Notify` (app `Xyrion`, summary `Xyrion — Xyrion bertanya`), the Xyrion window opened/focused on the Chat tab, and the `tanya_user` panel showed ("Makan malam": "Mau makan apa malam ini?" with options Nasi goreng / Mie ayam); after the user chose "Mie ayam", the AI continued `"Mie ayam it is 🍜 — tambah bakso atau pangsit biar makin mantap. Selamat makan!"` (steps `tanya_user → ingat`); `job_runs` recorded status `ok`, trigger `schedule`, summary `terkirim ke chat (langkah: tanya_user → ingat)`; the once job was deleted, no Inbox item was created, and the TTS state `Speaking` was observed in a screenshot.
- **Scheduled `notify`:** `"Ingatkan saya minum obat dalam satu menit lagi."` → `notify`/`once` job at 23:16:10; at due time the DBus notification `Xyrion — Pengingat` with body `Waktunya minum obat.` appeared, Inbox got `Pengingat: Waktunya minum obat.`, chat got `⏰ **Pengingat:** Waktunya minum obat.`, history was `ok`, and the job was deleted.
- **Natural-language schedule mapping through the real LLM:** `"…setiap hari jam 7 pagi"` → `notify`/`daily` 07:00 (next 2026-12-20 07:00); `"…setiap hari kerja jam 8 pagi"` → `ask`/`weekdays` 08:00 (next Monday 2026-12-21 08:00; 2026-12-19 is a Saturday); `"Kirim pesan penyemangat setiap hari jam 9 pagi."` → `chat`/`daily` 09:00; `"Cek ringkasan jadwal kuliah setiap 2 jam."` → `routine`/`deliver=inbox`/`interval` 7200 s.
- **`ubah_job` actions:** `"Tunda pengingat minum air 10 menit."` → snooze kept the `daily` 07:00 schedule and set `next_run` 23:27:32; `"Jalankan pengingat minum air sekarang."` → manual run recorded `triggered_by=manual`, Inbox + Notify + history `ok`; "Jeda…" → `enabled=0`; "Lanjutkan…" → `enabled=1`; "Hapus…" → job deleted.
- **UI live:** Jobs tab (3 job cards + Run history with 3 runs, including a job that had been deleted, + action buttons), Inbox tab (messages only), and the editor form with an inline validation error; screenshots were captured with the dev-only `XYRION_UI_SCREENSHOT` hook and live in `/tmp/xyrion-v08-shots/` (not committed). TTS, desktop notification, and sound ran in the real app, not only in mocks.

**Not live-verified:** the default 900 s `ask` timeout, startup catch-up, and cron firing were exercised only by the offline tests; the live run covered DBus notifications, `ask`/`tanya_user` continuation, `notify`/`chat` routes, `ubah_job` snooze/pause/resume/delete, and the Jobs/Inbox UI. `notify-send`, sound, and TTS depend on the desktop environment.

**Verification scope for v0.9 (be honest about it):** the in-app wake trainer is covered by offline tests only: `src/wake_train.rs` (4 tests: WAV header/samples, model-info parsing + delete removes model + recordings, corrupt model handling, feature-model skip), `src/ui/wake_train.rs` (15 pure helper/i18n tests), `src/ui/settings.rs` (+3: `custom` engine normalization, wake-training draft defaults, engine combo EN/ID keys), and `src/voice.rs` (+1 `wake_engine_choice_prefers_custom_then_kws_then_whisper`, plus extended default-phrase/KWS-mapping assertions). **No automated test records audio, invokes `onnxruntime`/`wake_train.py`/`wake_custom.py`, or starts training** — CI stays offline/mock and does not need the wake venv. A separate **manual live verification on 2026-12-20** (not in CI) exercised the real pipeline with TTS clips played into a virtual PipeWire source because the agent cannot speak into the real microphone; evidence is in `/tmp/xyrion-v09-shots/` and `/tmp/xyrion-v08-shots/wake-diagnosis.txt` (not committed). What was actually observed:

- **KWS diagnosis (old default, real app):** 15 TTS clips at threshold 0.15 → **3/15** detected; **0/7** Piper indo_goreng clips; standalone "Hei Xyrion" 0; "Xyrion" alone 0; thresholds 0.10/0.08 caught the same 3 only.
- **Trainer evaluation (`wake_train.py`, TTS dataset 6 voices + 2 unseen):** lead1 session (24 pos / 5 neg, synthetic auto, threshold 0.55) → held-out **5/5**, all-user-neg FP **0/5**, runtime **pos 44/47 (93.6%)**, **neg FP 3/64** (all three the same unseen `neg_4` sentence in 3 voices), wall 74.9 s; synthetic-off session (threshold 0.90 best-effort) → held-out 5/5 but all-neg FP **1/5** and runtime **FP 20/64**; brand-new voice `brian` 5/6 with the embedded phrase 0.42; custom runtime CPU ~141 ms per audio-second single-threaded (30 s audio ≈ 4.23 s CPU), first possible detection ~2.0 s after start/reset.
- **Live in-app training:** real app, 24 positive clips (TTS news repeated through the virtual source) + 25 s negatives; synthetic **22 pos / 44 neg**; **77.5 s** training (~3 minutes end to end); result threshold **0.85**, held-out **5/5**, all-user-neg FP **0/5**; runtime TTS 6 voices at 0.85: **pos 31/35**, **FP 1/48** (`neg_guy_4`); screenshots `wake-training-{panel,recording,progress,done}.png` in `/tmp/xyrion-v09-shots/` (not committed). Phrase synced to `wake_phrase = "Hei Xyrion"` and the Settings header showed "All changes saved" (draft not dirty).
- **End-to-end runtime:** a real app instance with temp DB/config, hidden tray, `wake_engine = "auto"` and the custom model active spawned `wake_custom.py`; a TTS "Hei Xyrion" played into the virtual mic produced `KWS detected ["WAKE"]` after 31.3 s → STT "Hai Xyrion" → LLM reply `Hai! 👋 Ada yang bisa aku bantu hari ini?` (temp DB messages 153/154).
- **Not live-verified:** real human-voice training, noisy rooms, long continuous audio, the false-accept rate of unknown ordinary sentences outside the TTS set, and `Hey Siri`-style near-miss behaviour in a real room. **The custom model currently left in `~/.local/share/xyrion/models/wake-custom/` was trained from TTS clips, not the user's voice** — click **Retrain** with your own voice and room. `--synthetic off` was only evaluated on the TTS dataset. Full openWakeWord/LiveKit training (GPU) was not attempted in-app.

`xyrion selftest` adds the end-to-end offline checks described in [Quick start](#6-self-test); it does not exercise the media decoders, cloud STT, or the wake helpers/training (those are covered by `cargo test` and manual/mock runs).

When editing the built-in skills under `skills/`, remember they are embedded at compile time via `include_str!` (`src/backend/builtin_skills.rs`); rebuild the binary to pick up changes. Materialization only fills in files missing from `~/.config/xyrion/skills/`, so during development either delete the corresponding local skill directory or edit the copy under `~/.config/xyrion/skills/` to test changes quickly (built-in manifest/entry files are never overwritten once present).

Module map: see [Architecture → Modules](#modules); deeper design notes in [`docs/architecture.md`](docs/architecture.md).

Contributions: keep changes focused, run `cargo check` and `cargo test` before opening a PR, and update `README.md` / `docs/architecture.md` when behavior or configuration changes. Do not commit API keys, model files, or machine-specific skills.

---

## Roadmap

Near-term (planned or explicitly deferred):

- **Follow-up window**: wire `audio.follow_up_ms` for multi-turn follow-up listening (currently reserved), and clarify `audio.barge_in` with explainer text in Settings.
- **Wake-word next steps**: the personal in-app trainer (openWakeWord features + numpy logistic regression) and the `custom → KWS → Whisper` cascade are in; remaining work is collecting real user-voice/room recordings to validate recall and false-accept rates, better handling of unknown negative sentences and "Xyrion"-only utterances, tuning the threshold/margin policy and training time, GPU/offline training with full openWakeWord or LiveKit models (not in-app), more KWS phrase mappings, feeding the legacy `wake_threshold` slider into the KWS path (or exposing a separate sensitivity control), and richer model management (multiple models per phrase, export/import). Other wake phrases without a KWS mapping use a personal model if trained, else Whisper; real-field validation of the demo TTS-trained model is still pending.
- **Cloud speech recognition follow-ups**: live verification of Groq (Gemini Transcribe 1 was verified live manually through `baca_file` audio/video transcription and remains mocked in the automated suite; the KWS → record → chat path is mock-verified only, while the v0.9 custom-model wake → STT → LLM → chat path was verified live end-to-end on 2026-12-20), an in-app "test key" action, provider-aware retries/backoff beyond the Gemini → Groq → local fallback chain, and optional streaming/incremental transcription. Local Whisper remains the no-key default.
- **File-ingestion follow-ups**: OCR for images/scanned PDFs when `vision = false` or the model has no vision; legacy `.doc`/`.xls`/`.ppt` without LibreOffice; RAR/ISO support; increasing or configuring the fixed archive/EPUB/email/PDF limits.
- **Streaming final answers**: thinking/reasoning streams live today, but final answers are shown whole so speech and `display` stay consistent; incremental answer streaming + incremental TTS is future work.
- **Windows support** (later; Xyrion is Linux-first).
- **Approval UX**: voice answers ("ya"/"tidak") to approval prompts and showing file diffs inline in the approval modal; background jobs (`inbox`/`notify`/`routine`) still cannot prompt, while foreground `chat`/`ask` turns can.
- **Scheduled-jobs follow-ups**: parallel job execution (the worker still runs jobs one at a time, and an `ask` waiting for an answer blocks other due jobs until answered or timed out), catch-up after downtime without a restart (currently startup-only), seconds/year in cron and configurable search horizon, click actions / richer actions on desktop notifications, per-job sound selection, and a configurable `ask` question timeout override per job (today only the global `jobs.ask_timeout_s` bounds it).
- **Onboarding and model management**: first-run wizard (LLM/STT key tests, mic and wake-word test), in-app model downloader (Piper voices are downloadable in Settings today; Whisper and KWS models come from `install.sh` / `scripts/setup-wake-kws.sh`), config export/import.
- **Usage and observability**: per-profile/per-period token statistics (totals exist today), persistent diff/rollback history across restarts, Activity search/export.
- **Update channels**: auto-update currently covers the tarball layout; `.deb`/AppImage packages rely on their own package/AppImage update flow.

By design, machine-specific skills (niri control, screen-look recipes, media/app shortcuts) stay local to each machine and are not planned for the repository; the generic built-ins and the auto-skill system are the portable foundation.

---

## License

MIT License — see [LICENSE](LICENSE).

Copyright (c) 2026 xiryuudev.
