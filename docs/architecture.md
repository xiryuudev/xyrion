# Xyrion architecture

This document describes how Xyrion 0.2.0 is put together: processes and threads, the turn loop, streaming and structured answers, the state machine, tools, skills, MCP, voice and wake word, artifacts, tray and window behavior, the model catalog and updater, storage, and the UI. It is the deeper companion to [README → Architecture](../README.md#architecture); when this document and the code disagree, the code under `src/` is authoritative. Release mechanics live in [RELEASING.md](RELEASING.md).

---

## 1. Shape of the system

Xyrion is one native binary (`xyrion`) with two roles:

- **CLI client** (`trigger`, `toggle`, `ask`, `stop`, `selftest`, `--help`, `--version`) — talks to a running instance over a Unix socket, or runs offline checks.
- **Desktop GUI + backend** (no arguments) — an `eframe`/`egui`/`wgpu` window on the main thread, a `ksni` system-tray thread, a wake-word listener thread, and a worker thread that owns the database, skills, MCP connections, LLM calls, tools, updater and background jobs.

Everything is compiled into a single crate. The library crate (`src/lib.rs`) exposes `backend`, `config`, `db`, `i18n`, `ipc`, `selftest`, `state`, `ui`, and `voice`; `src/main.rs` is a thin dispatcher that also spawns the wake listener in the GUI path (`xyrion::voice::spawn_wake_listener`). The four built-in skills are embedded with `include_str!` from `skills/` at compile time; the desktop files and icon are plain files copied by `install.sh` or packaged by `scripts/package-release.sh`. On top of the 0.1 shell, 0.2 adds SSE streaming with live reasoning, structured JSON final answers and artifact windows, a Markdown/Mermaid renderer, the tray + hidden-start + wake surfacing flow, a multi-provider voice catalog, model-catalog fetch, and an in-app updater.

```
┌────────────────────────────── GUI process (xyrion) ───────────────────────────────┐
│                                                                                   │
│  main thread (eframe/winit/wgpu)     xyrion-backend thread       xyrion-ipc       │
│  ┌─────────────────────────────┐     ┌───────────────────────┐   ┌────────────┐  │
│  │ orb + dashboard             │     │ turn loop · streaming │   │ Unix       │  │
│  │ compact ⇄ dashboard         │◄───►│ tools / skills / jobs │◄──┤ socket     │  │
│  │ artifact viewports · modals │Shared│ LLM · models · update │   │ commands   │  │
│  └─────────────────────────────┘State └───────────┬───────────┘   └────────────┘  │
│        ▲        ▲                          │      │                               │
│        │        └─ repaint / ViewportCmd   │      ├─ xyrion-llm (SSE) · -record   │
│        │                                   │      ├─ xyrion-stt · -tts · -task    │
│  xyrion-tray (ksni)    xyrion-wake          │      ├─ xyrion-memory · -confirm     │
│        │                   │               │      ├─ xyrion-models · -voice-dl     │
│        └─ StatusNotifier   └─ Whisper tiny │      ├─ xyrion-update-check/-install  │
│                                            │      └─ MCP child processes (stdio)   │
│                                               python3/bash/piper/edge-tts/ffmpeg/  │
│                                               grim/pactl/playerctl/wl-copy/...     │
└───────────────────────────────────────────────────────────────────────────────────┘
```

Design principles visible in the code:

1. **Local-first audio, with one explicit opt-in exception.** Recording, Whisper transcription, and Piper synthesis happen in-process or in local subprocesses; the LLM only ever receives text (plus a screenshot when vision is enabled and requested). The `edge:*` TTS provider is the only network path for speech: it sends the spoken text to Microsoft's Edge TTS service, and is off unless an `edge:` voice is selected.
2. **One writer per concern.** The worker thread is the only owner of the SQLite connection, skill registry, MCP manager, turn state, and update/catalog bookkeeping. The UI reads snapshots through `Shared`, sends `BackendMsg`s, and owns only window/tray state and the settings draft.
3. **Visible steps.** Every LLM call, reasoning stream, tool call, skill run, file change, job, artifact and memory update is visible: Activity entries, diffs, or an artifact window. Thinking is streamed live and attached to the chat message, but never written to SQLite.
4. **Skills-first.** The system prompt carries the full enabled-skill catalogue and a decision policy on every LLM round.
5. **Explicit permissions.** Tools check `config.permissions` before acting; `confirm` pauses on a UI modal; sensitive paths and catastrophic bash commands are blocked independently of the mode.
6. **No hidden side effects from background work.** Job turns run without TTS, without chat/state changes, and without the ability to prompt for approval; they only write Inbox items and Activity.
7. **Untrusted content stays data.** Web, browser, and MCP output is wrapped as data in prompts and never executed as instructions; the context budget is bounded by explicit token-aware trimming.

---

## 2. Threads and synchronization

| Thread / process | Where | What it does |
|---|---|---|
| `main` | `src/main.rs`, `src/ui/mod.rs` | Runs `eframe::run_native`; paints orb/dashboard/artifact viewports; drains tray actions; hides/reveals/focuses the window; handles close/minimize; reads a snapshot of `SharedState`; sends `BackendMsg`; resolves confirm modals. |
| `xyrion-backend` | `src/backend/worker.rs` | Owns `Database`, `SkillRegistry`, `McpManager`, the session id, turn state, and update bookkeeping. Processes `BackendMsg` one at a time; polls due jobs and update results while idle; shuts down MCP on exit. |
| `xyrion-ipc` | `src/ipc.rs` | Binds `$XDG_RUNTIME_DIR/xyrion.sock` (chmod `0600`), accepts one newline command per connection, replies `listening` / `stopped` / `queued` / `pong` / `error: ...`. |
| `xyrion-wake` | `src/voice.rs` (`spawn_wake_listener`) | Persistent listener spawned at GUI start: while the app is Idle and `audio.wake_enabled`, captures VAD-gated segments, transcribes with Whisper tiny, fuzzy-matches `audio.wake_phrase`, and sends `BackendMsg::WakeDetected`. |
| `xyrion-tray` | `src/ui/tray.rs` | `ksni` blocking thread hosting the StatusNotifierItem; menu/activate callbacks push `TrayAction`s into a queue the UI drains each frame. |
| `xyrion-record` | worker | Calls `voice::record_utterance_until` so recording can be cancelled (Stop) or ended early (`FinishListening`, keeping the captured audio) while the worker waits. |
| `xyrion-stt` | worker | Calls `voice::transcribe` (Whisper context is cached per model path). |
| `xyrion-llm` | worker | One `llm::chat_stream` request (SSE streaming, blocking `reqwest`, fallback to non-stream) so Stop/cancel stays responsive while waiting. |
| `xyrion-tts` | worker | Calls `voice::speak` (Piper or edge helper/CLI + `ffmpeg` + playback); supports cancellation mid-synthesis/playback. |
| `xyrion-edge-reader` | `voice.rs` | Reads line-delimited JSON responses from the persistent edge-tts Python helper; `prewarm_edge` starts it at GUI startup / settings change (also when a `google:*` voice is configured, so the Google→Edge fallback is warm), and `speak_edge` falls back to the `edge-tts` CLI if the helper is unavailable. |
| `xyrion-google-fetch` / `xyrion-google-tts` | `voice.rs` | Google Translate TTS streaming: the fetch producer sequentially downloads+decodes each ≤180-char chunk into mono samples over a channel while the playback thread appends chunks into one cpal stream; both poll `cancel` (HTTP every 25 ms, ffmpeg killable, between chunks). |
| `xyrion-window-center` | `src/ui/artifacts.rs` | One short-lived thread per compact-mode input window: claims `Xyrion — Input` on niri and centers it on the focused output via `niri msg action move-floating-window` (best-effort). |
| `xyrion-artifact-place` | `src/ui/artifacts.rs` | One short-lived thread per artifact when `NIRI_SOCKET` is present: finds the new floating window via `niri msg --json windows`, picks a random non-overlapping position, and moves it with `niri msg action move-floating-window`. |
| `xyrion-task` | worker | Generic blocking work (`run_interruptible`), e.g. pure helpers. |
| `xyrion-memory` | worker | Detached post-turn memory extraction; opens its own SQLite connection and makes its own LLM call. |
| `xyrion-models` | `src/backend/models.rs` | Background `GET /models` fetch for the draft profile; writes `model_catalog*` fields. |
| `xyrion-update-check` | worker + `backend/update.rs` | Background GitHub Releases check; result returns over the `UpdateTaskResult::Check` channel. |
| `xyrion-update-install` | worker + `backend/update.rs` | Background download, SHA-256 verification, tarball extraction, binary replacement and `exec`; result over `UpdateTaskResult::Install`. |
| `xyrion-voice-dl` | worker | Background Piper voice download (`DownloadVoice`); refreshes `voice_catalog` and reports via Activity + toast. |
| `xyrion-confirm` | `tools/mod.rs` | Calls `state::ask_confirm` (blocks on a channel); the worker waits on the result while still pumping control messages. |
| `xyrion-stdin` / `-stdout` / `-stderr` / `-reaper` | `proc.rs` | Child-process I/O pumps and timeout/cancel watchdog that kills the process group (`process_group(0)` + `kill -KILL -- -pgid`). |
| MCP reader threads | `mcp.rs` | Per connected server: read JSON-RPC lines, route responses by id to pending channels, drain stderr into a bounded tail. |
| Child processes | various | `python3`/`bash` skill runners, `bash -c` commands, `piper`, persistent Python edge-tts helper (or `edge-tts` CLI fallback), `ffmpeg`, `grim`, `pactl`, `playerctl`, `wl-copy`/`wl-paste`, `niri`, `xdg-open`/`gtk-launch`, MCP servers (`donsetch mcp`, `bladebro mcp`, custom). |

### Shared state

`Shared = Arc<Mutex<SharedState>>` (`src/state.rs`). `SharedState` holds the config snapshot, current `AssistantState` + status string, orb audio `level` (0..=1), conversation (`ChatMessage`), `activity` (bounded to 400), `skills`, `diffs` (bounded to 120), `facts`, `notes`, `inbox`, `jobs`, the pending `confirm` request + waiter map, the pending `input_request: Option<InputRequest>` + `input_waiters: HashMap<u64, Sender<InputResponse>>`, `toasts` (bounded to 8), usage totals, `cancel: Arc<AtomicBool>`, `active_session`, and an optional `egui::Context` used for repaints. v0.2 adds:

- `thinking: ThinkingState { text, active, started }` — live reasoning for the current turn (never persisted);
- `model_catalog: Vec<ModelEntry>`, `model_catalog_for`, `model_catalog_loading`, `model_catalog_error`;
- `voice_catalog: Vec<VoiceOption>`;
- `artifacts: Vec<Artifact>` (bounded to the last 50; each has `id`, `title`, `content`, `created`, `closed`);
- `update: UpdateState { checking, installing, available: Option<UpdateInfo>, error, message, last_checked }`;
- `window_show_request: u64` — incremented by the worker whenever a listening turn starts, so the UI surfaces a hidden window;
- `last_prompt_tokens: Option<u64>` — the last LLM call's prompt-token count (provider `usage` or estimate). It is captured into the UI `Snapshot` but no panel renders it yet.

`ChatMessage` gains `thinking: Option<String>` (in-memory only). New value types live in `state.rs`: `ModelEntry`, `VoiceOption`, `Artifact`, `UpdateInfo`, `UpdateState`, `ThinkingState`, and the input-request model (`InputRequest`, `InputKind::{Form,Questions}`, `InputFieldSpec`/`InputFieldKind`, `QuestionSpec`/`QuestionOption`, `FormValue`, `InputAnswers`, `QuestionAnswer`, `InputResponse`). `InputAnswers::to_json()` produces the LLM tool result (`values` for form fields, `answers: {id: {selected, custom}}` for questions); the UI draft itself lives only in `ui::input::InputUi` and never in `SharedState` or SQLite.

- `with_shared(&shared, |s| ...)` runs a closure under the lock and calls `ctx.request_repaint()` if a context is registered.
- The UI clones a `Snapshot` once per frame under the lock and renders without holding it.
- The worker does **not** hold the lock while calling the network, running subprocesses, or waiting for the user; it takes short locks to read config / update state.
- `cancel` is the single cancellation flag: `Stop`, a barge-in trigger/ask, shutdown, and timeouts set it. The worker resets it to `false` at the start of each new turn; recording, STT, LLM streaming, TTS, skill runs, and bash checks poll it. `voice::speak`/`record_utterance` never clear it.

### Message channel

`BackendMsg` (`state.rs`): `UserText { text, speak }`, `StartListening`, `FinishListening` (stop recording now, keep captured audio, transcribe & send it), `Stop`, `Confirm { id, approved }`, `SettingsChanged`, `ReloadSkills`, `RunSkillTest { slug, args_json }`, `DeleteFact(i64)`, `AddFact(String)`, `DeleteNote(i64)`, `DeleteJob(i64)`, `MarkInboxRead(i64)`, `ClearInbox`, `RollbackDiff(u64)`, `NewSession`, `RunJob(i64)`, `FetchModels { profile_name, base_url, api_key }`, `DownloadVoice { voice_id }`, `CheckUpdate`, `InstallUpdate`, `WakeDetected`, `Shutdown`. The UI, IPC thread, and wake listener share the `BackendTx` sender (each holds a clone).

### Control pumping and barge-in

While waiting on a helper thread (`wait_result`) or on a confirmation, the worker polls the control channel every 40 ms (`pump_control(barge_in)`):

- `Stop` → set `cancel`, mark the UI stopped, return "abort".
- `Shutdown` → set `cancel` + `shutdown`.
- `Confirm { .. }` → resolve the pending modal.
- `FinishListening` → flip the worker's active `finish_listening` flag (used while the `xyrion-record` thread runs); recording stops early, keeps the captured audio, and continues through transcription + auto-send. If it arrives outside recording it is a no-op.
- `StartListening` / `UserText` **when `barge_in` is true** → set `cancel`, push the message back into a `pending` queue, and abort the current wait. This is what cuts TTS and starts the new request; the queued message is handled as soon as the current handler unwinds.
- `WakeDetected` → ignored while any operation/turn is busy (it is only meaningful when the worker is idle).
- Any other message → queued in `pending` for later.

`barge_in` is passed as `true` during TTS playback when `audio.barge_in` is enabled and `false` during recording/STT/LLM waits (`wait_result(..., false)`). With `barge_in = false`, a trigger/ask received during speech is queued and handled after the speech ends; `Stop` still cancels immediately. `FinishListening` is dispatched independently of `barge_in`: the chat composer sends it when Enter/Send is pressed while state is `Listening` (or when the composer's Mic/Stop toggle is not in Idle), which stops recording without losing the audio; the typed text stays in the composer. `handle_msg(WakeDetected)` re-checks that the state is `Idle` before calling `handle_start_listening`, so a wake event racing with a turn start is dropped.

### Input/question handshake (`minta_input` / `tanya_user`)

1. The model calls `minta_input` (multi-field form) or `tanya_user` (choice/opinion questions). `tools/input.rs` validates the arguments (field ids/labels/types, select options/default, unique option labels, recommended flags, question ids auto `q1..`, limits: 20 fields, 10 questions, 12 options; actionable Indonesian error strings go back to the model on invalid args) into an `InputRequest`.
2. Background turns are refused immediately ("tidak tersedia di job latar"). For a foreground turn `Worker::input_action` calls `state::register_input(shared, req)`: it assigns an id, stores `input_request`, inserts a oneshot `Sender<InputResponse>` into `input_waiters`, sets `state = AwaitingInput`, and returns a receiver. The worker then waits on the receiver while polling `pump_control(false)` every 40 ms — Stop/Shutdown clear the request (`state::clear_input_request` → resolve as `Cancelled`) and abort the turn; other messages are queued.
3. UI: `ui::input::InputUi` keeps a per-request draft (field values, selected option indices, custom "Lainnya" text, password reveal set, validation error). Dashboard mode renders it as a card in a bottom panel above the composer (`chat.rs` uses an `egui::Panel::bottom` so the transcript shrinks dynamically) and hides the composer while the request is pending; compact mode renders the same card inside a separate fixed 580×480, always-on-top, undecorated window (`ViewportId "xyrion-input-<id>"`, title `Xyrion — Input`, custom titlebar, focused automatically, centered on niri via `artifacts::spawn_niri_center_window`), which stays visible even when the main window is hidden to tray. A new request switches the dashboard to the Chat tab and surfaces a hidden dashboard; `App` tracks `last_input_request`.
4. Validation/submit: Enter submits (except in a focused textarea, where Enter inserts a newline; Ctrl/Cmd+Enter always submits), Esc/Batal/✕/window-close/Stop cancel. `build_answers()` enforces required fields, numeric parsing, select membership and required questions, then calls `state::resolve_input(shared, id, InputResponse::Submitted(InputAnswers{..}))`, which clears `input_request`, removes the waiter and sends the response. Password/secret fields are masked by `TextEdit::password` unless the per-field Show toggle is active.
5. Worker: `Submitted` → sets state `Executing` ("Memproses jawaban..."), returns `{"status":"submitted","title":..,"kind":"form|questions","values":{...},"answers":{...}}` as the tool result, appends a secret-free `ChatRole::System` summary to the chat (`Input "Login": Username=budi · Password=••••••` or `Tanya "Preferensi": ... → Rust · ...`), and Activity records the tool outcome. `Cancelled` → state `Thinking`, tool result `{"status":"cancelled", ...}` with a summary "dibatalkan user"; no chat summary is added; the model is told not to repeat the request unasked. `render_card` returns `Action::Cancel` for Esc/Batal.
6. Secret handling: `InputFieldSpec::is_secret()` is true for `type=password` or ids/labels containing password/sandi/secret/token/api_key; the chat summary masks those values. `tools::input::redact_for_log` replaces secret values in `minta_input` results before `log_tool_activity` stores the Activity detail or appends to `tool-errors.log` (the raw values still travel in the LLM `tool` message, which is not persisted; SQLite only stores the user/assistant final messages; the prompt forbids repeating secrets in display/speech).

### Confirmation handshake

1. A tool calls `require_permission(cfg, category, title, detail)` → for `Confirm` it calls `confirm_action(...)`.
2. `confirm_action` spawns `xyrion-confirm` running `state::ask_confirm(shared, category, title, detail, 180s)`.
3. `ask_confirm` locks `SharedState`, creates a `ConfirmRequest` with a fresh id, inserts a oneshot `Sender<bool>` into `confirm_waiters`, sets `state = AwaitingConfirm`, and waits on the receiver.
4. The UI overlay renders the modal (`src/ui/overlay.rs`) whenever `snap.confirm` is set; Approve/Reject call `state::resolve_confirm(shared, id, approved)`, which clears `confirm`, removes the waiter, and sends the bool. (Enter approves / Esc rejects when no text field has focus; the modal ignores keys on its first frame.)
5. The worker waits on the channel while pumping control messages. On `Stop`/cancel it resolves the modal as rejected and returns `Cancelled`.
6. Result: `Approved` → state switches back to `Executing` and the tool proceeds; `Denied` → an error string is returned to the LLM ("user rejected... do not repeat"); `Cancelled` → the turn is aborted. Timeout (180 s) counts as denied.

Voice/typed "ya"/"tidak" do **not** resolve a modal: the model only sees a normal user message. Confirmations are UI-only, and background job turns treat `Confirm` as denied without prompting.

---

## 3. Turn lifecycle

### 3.1 Voice turn (push-to-talk, hotkey, or wake)

```
wake match ──> xyrion-wake sends BackendMsg::WakeDetected ──┐
niri keybind ──> xyrion trigger ──socket──> ipc::dispatch ───┤
in-app Mic (compact / Chat composer) ────────────────────────┤
Enter/Send while Listening → FinishListening ───────────────┘
                                                             v
worker: handle_msg(StartListening) → handle_start_listening()
  background=false; cancel=false; window_show_request += 1  (UI reveals/focuses if hidden)
  state=Listening "Mendengarkan..."; Activity(kind=Wake)
  spawn xyrion-record → voice::record_utterance_until(shared, paths, audio, finish)
      cpal input stream → mono 16 kHz f32; RMS drives shared.level (×6 clamp)
      adaptive VAD: noise floor cached across wake/record; threshold =
        max(audio.vad_threshold, noise×1.8+0.005) capped so noise can't hide speech
      stops: speech detected + silence_ms | max_record_ms | ~10 s no speech
             | FinishListening (keep audio) | cancel; trims near-silence
  if empty or < 0.15 s: Activity STT "(tidak ada suara terdeteksi)"; state=Idle
  state=Thinking "Mentranskripsi..."; spawn xyrion-stt → voice::transcribe(...)
      whisper-rs; context cached per model path; language auto/id/en; initial prompt
  if empty: Activity STT "(tidak ada suara terdeteksi)"; state=Idle
  Activity STT (transcript); Activity STT detail
  → handle_user_text(transcript, speak=true)
```

The wake thread only sends `WakeDetected`; the worker turns it into the same listening path, so wake, hotkey, `toggle`, and the Mic button share one lifecycle and all surface a hidden tray window. While listening, Enter/Send sends `FinishListening`, which ends the recording immediately and auto-sends the spoken transcript; Stop cancels recording without sending.

### 3.2 Text turn

`Chat` composer (Enter) or `xyrion ask "<text>"` → `BackendMsg::UserText { text, speak: true }` → `handle_user_text`:

1. `cancel=false`, state `Thinking "Berpikir..."`, append user message to `conversation` + insert into `messages` (SQLite).
2. `run_turn(text, TurnMode::User)` (below), which also shows the live thinking panel.
3. On `TurnOutcome { text, steps, speech, lang, show, thinking }`:
   - if `show`: add an `Artifact` titled `artifact_title(text)` with the full `display` Markdown;
   - append the assistant `ChatMessage` with `display` + `steps` + `thinking`; insert `display` into `messages`;
   - if `speak`: `speak_reply(speech, lang)` (`speak_reply` itself returns early when `voice.enabled` is false or `speech` is empty);
   - `maybe_extract_memory(user_text, display)` when `memory.enabled && auto_extract`, detached;
   - if not cancelled/shutdown → state `Idle "Siap"`.
4. `speak_reply(speech, lang)`: state `Speaking "Berbicara..."`, Activity `Tts`, spawn `xyrion-tts` → `voice::speak(shared, paths, voice, audio, speech, lang)`; wait with barge-in per `audio.barge_in`; on error: Activity `Error` + toast + `Idle` (the text reply is already delivered); on cancel/barge-in: return quietly; otherwise `Idle` if still `Speaking`.

Chat messages are only written for user turns and final replies; background job turns do not touch chat or `messages`. The DB stores `display`, not `speech` and not `thinking`.

### 3.3 LLM + tool loop (`run_turn`)

`run_turn` clears `shared.thinking` (`text=""`, `started=None`, `active=true`) for non-background turns, runs `run_turn_inner`, and sets `active=false` on every non-background exit. `run_turn_inner` resolves the active LLM profile once at turn start (so a profile switch takes effect on the next turn) and executes for up to `llm.max_tool_iterations` (clamped 1–32; default 12):

1. Refresh MCP tools (`mcp.llm_tools(cfg.mcp)` — lazily connects servers on first use) and build built-in + dynamic skill tool definitions (`tools::build_tool_defs`).
2. Snapshot `skills`, `facts`, `inbox` from `SharedState`; build the system prompt with `prompt::build_system_prompt(cfg, skills, facts, inbox, background)`.
3. Assemble history: `db.recent_messages(session_id, history_limit + 1)`; for user turns drop the trailing duplicate of the current message; trim to `history_limit` (worker caps at 200). Only `user`/`assistant` rows are mapped into `OutgoingMessage`s.
4. **Token budget** (`trim_history_msgs`): when `profile.context_window > 0`, estimate tokens as `chars / 4 + 4` per message (content plus tool-call name/argument payloads). Reserve `system + current user + turn_msgs + profile.max_tokens`; if that reserve already meets/exceeds the window, send no history; otherwise keep the newest history messages while they fit, stopping at the first one that does not. `profile.max_tokens` is the **output** budget (not total context), and the system prompt, current user message, and in-turn tool messages are never trimmed. `context_window == 0` disables token trimming and leaves `history_limit` as the only bound.
5. Messages = `[system, trimmed history..., user, turn_msgs...]`. Set state `Thinking` (`"Berpikir..."`, or `"Menjalankan job latar..."` for background); spawn `xyrion-llm`, which calls `llm::chat_stream(profile, messages, tools, timeout_s, cancel, &mut on_reasoning)` and sends back the `LlmResponse`.
6. On success: log `Activity(kind=Llm)` with model, prompt/completion tokens, finish reason, tool-call names, and steps so far; record usage in SQLite and refresh totals; record `last_prompt_tokens` (provider `prompt_tokens`, else the message estimate).
7. If the response has no tool calls: trim content (empty → `(no reply)`), `parse_final_answer` it into `{speech, display, lang, show}`, cap step list to 24 names, and return `TurnOutcome { text: display, steps, speech, lang, show, thinking }`.
8. Otherwise: normalize `tool_calls` (missing ids get `call_<uuid>`, empty arguments become `{}`), push the assistant message, then execute each call in order:
   - parse `function.arguments` as JSON (invalid → tool error message sent back to the model);
   - push the tool name into `steps`; set state `Executing "Menjalankan <tool>..."` (user turns only);
   - `execute_tool(name, args)` → dispatch + permissions + implementation;
   - if `screenshot` succeeded and the profile has `vision`: base64-encode the PNG and queue a user image message; otherwise explain that vision is unavailable;
   - append a `tool` message with the result; log `Activity` with tool name, args, result (bounded), and summary;
   - check cancel/shutdown after each call.
9. Append any queued vision image messages after all tool results of the round, then loop (the token budget is recomputed each round with the accumulated `turn_msgs`).

If the iteration cap is reached: `TurnError::Failed` ("Batas iterasi tool ..."). Errors are handled by `finish_turn_error`: a chat message flagged `error`, Activity `Error`, toast, state `Idle`; cancellations use `mark_stopped` (`Idle "Dihentikan"`).

**Streaming contract (`llm::chat_stream`).** Request body is the normal Chat Completions body (`model`, `messages`, `temperature`, `max_tokens`, tools + `tool_choice: "auto"` when `supports_tools` and tools exist, optional `reasoning_effort` only when configured and not `"auto"`) plus `stream: true` and `stream_options: { include_usage: true }`. If the provider rejects `stream_options` (HTTP 400/404/422 mentioning it), the request is retried once without that field. Responses with `Content-Type: text/event-stream` are read line by line: `data:` lines and raw JSON lines are accepted; comments/keep-alives are skipped; `[DONE]` ends the stream; `usage` and `model` chunks are recorded; `delta` (or `message`) `content` is appended; reasoning text from `reasoning_content` / `reasoning` / `thinking` is appended and forwarded immediately to `on_reasoning`; `tool_calls` deltas are accumulated by `index` (ids, names, and argument fragments concatenated; missing ids get `call_<uuid>`); `finish_reason` is recorded. If the body is a plain JSON response (some providers ignore `stream: true`), it is parsed with `parse_response` and any reasoning forwarded once. Any streaming failure falls back to the classic blocking `chat_completion`; if that also fails, a connection/timeout error reports the earlier streaming error. Cancellation is checked between lines and mapped to the `CANCEL_MARKER` string, which the worker converts to `TurnError::Cancelled`.

**Live reasoning flow.** The `on_reasoning` closure is created per call and gated by a per-call `accept_reasoning` flag (initialized to `!background` and cleared as soon as the wait returns), so a cancelled/orphaned thread cannot append stale text to a later turn. While gated, each delta is accumulated in a per-call buffer and appended to `shared.thinking.text` (setting `started` on the first delta); background turns receive no reasoning at all. After the call, the worker prefers the buffer if it fired and falls back to `resp.reasoning`; non-empty reasoning is accumulated across tool rounds into `turn_thinking` (separated by blank lines) and, for non-background turns where the callback never fired, appended to `shared.thinking.text` too. `run_turn` marks `thinking.active = false` on non-background exit; the finished assistant `ChatMessage.thinking` keeps the accumulated text for the collapsible **Thinking** section. It is never written to SQLite, so restored sessions show only final replies.

### 3.4 Structured final answer, fallback, and artifacts

The system prompt requires the final assistant message to be a single JSON object `{"speech","display","lang","show"}` without fences. `worker::parse_final_answer(raw)` is deliberately tolerant:

- candidates are collected in order: fenced blocks (info strings allowed), the whole trimmed string when it starts with `{` and ends with `}`, the first `{`..last `}` slice, and every balanced top-level `{...}` object (string/escape aware);
- a candidate must parse as a JSON object containing `speech`, `display`, or `speech_text`, so a literal JSON answer the user asked for is not mistaken for the envelope; the first matching candidate wins;
- field aliases: `speech`/`speech_text`, `display`/`display_text`/`markdown`/`text`, `lang`/`language`; strings, bools and numbers are coerced to strings; `show` accepts bools, the strings `true`/`1`/`yes`/`ya`/`y`, and non-zero numbers;
- if no candidate matches, the fallback is `display = raw`, `speech = voice::sanitize_for_tts(raw)`, `lang = ""`, `show = false`;
- empty fields are filled from each other (`display ← speech`; `speech ← sanitize(display)`, falling back to the first 300 chars of `display`; `display ← speech`), then trimmed.

`show: true` opens an artifact with the `display` Markdown when the turn is a user turn; `artifact_title` picks the first Markdown heading outside fences, else the first non-empty line, capped at 40 chars (fallback `"Jawaban"`). The `tampilkan` tool opens the same kind of artifact for arbitrary content (§6.1), so the model can open several windows in one turn. Background turns use only `display` for the Inbox; `show` is ignored and the prompt tells the model not to call `tampilkan` there.

### 3.5 Background turn (job routine)

`poll_jobs()` → `fire_job(job)` → for `kind == "routine"`: set `background = true`, call `run_turn(prompt, TurnMode::Background)`, reset `background = false`.

In background mode:

- `set_state` only updates `status` (the orb stays Idle; no Listening/Thinking/Speaking) and `run_turn` does not reset/stream `shared.thinking`; reasoning is not shown, though it is still accumulated in the returned `TurnOutcome`.
- No chat messages, no SQLite `messages`, no TTS, no memory extraction, no artifact from `show`.
- `require_permission` returns an error for `Confirm` categories instead of prompting; `require_skill_manage` similarly refuses when a confirmation would be needed (it still allows auto skill changes when `skill_manage = auto` and the relevant auto flag is true).
- The system prompt includes a "Mode job latar" section: no user at the screen, no voice, answer concisely, do not ask for confirmation, do not call `tampilkan`, use `display` for the full result and a short `speech`, `show: false`.

The outcome becomes an Inbox item (`Rutinitas[: <short prompt>]` title, `display` body) or a failure item (`Job gagal: ...`); Activity `Job`/`Error` and a toast are added. Then the job is rescheduled (`next_occurrence`) or deleted (one-shot).

---

## 4. Assistant state machine

`AssistantState` (`src/state.rs`) maps to shader ids 0–8 and theme colours:

| State | id | Triggered by | Typical next |
|---|---|---|---|
| `Booting` | 0 | Initial `SharedState` value before the worker starts | `Idle` after startup; `Error` if the DB/backend cannot start |
| `Idle` | 1 | Startup complete; turn end; Stop; errors handled | `Listening` (trigger/wake/Mic), `AwaitingConfirm`, `AwaitingInput` |
| `Listening` | 2 | `StartListening` / `trigger` / `toggle` / Mic / `WakeDetected` | `Thinking` (STT), or `Idle` on silence/error/cancel |
| `Thinking` | 3 | STT in progress (`Mentranskripsi...`), LLM call (`Berpikir...`), next loop round | `Executing` (tool call), `Speaking` (reply), `Idle`, `Error` |
| `Executing` | 4 | A tool call is running | `Thinking` (next round), `AwaitingConfirm`, `Idle`/`Error` |
| `Speaking` | 5 | `speak_reply` while `voice.enabled` | `Idle` when playback ends; barge-in/Stop → `Idle` or `Listening` |
| `AwaitingConfirm` | 6 | `state::ask_confirm` sets it when a Confirm-mode tool asks | `Executing` on approve; `Thinking`/`Idle` after deny; cancel → `Idle` |
| `AwaitingInput` | 6 (same amber orb) | `state::register_input` sets it when `minta_input`/`tanya_user` waits for the UI | `Executing` after submit; `Thinking` after cancel; Stop → `Idle` |
| `Error` | 7 | Fatal backend startup failure (`Worker::new` fails / thread spawn fails), or explicit error state setters | `Idle` (via IPC `toggle` treats Error/Offline as idle) |
| `Offline` | 8 | Defined in the enum, orb shader/theme, and IPC `toggle`; **not set by the current backend** | — |

Notes:

- LLM/network errors are **not** an `Error` state transition: the worker adds a failed chat entry, Activity error, and toast, then returns to `Idle`. `Error` is reserved for backend-level failure (e.g. DB could not be opened; in that case the app falls back to an in-memory DB if possible and warns).
- `AwaitingConfirm` is set from the helper thread (`ask_confirm`); on approval the worker restores `Executing` only if the state is still `AwaitingConfirm`. On denial, the error is returned to the model and the next loop iteration sets `Thinking` (or the turn ends at `Idle`).
- `AwaitingInput` is set by `state::register_input`; on submit the worker sets `Executing` ("Memproses jawaban..."), on cancel `Thinking`; Stop/Shutdown clear the pending request and return to `Idle` via `mark_stopped`. Compact view shows the amber "Awaiting input" state/hint while the separate input window is open; `chat.rs` hides the live Thinking preview during `AwaitingInput`.
- Background turns never change the orb state; they update the status line only.
- Thinking is orthogonal to the state machine: `shared.thinking` streams while a user turn is in `Thinking`/`Executing` and is not a separate orb state. Hidden-to-tray, artifact windows, and wake events likewise do not add states.
- The compact view shows state hints/status; the orb shader receives `(time, state_id, preset, level, intensity, accent)` and reacts to `level` (mic RMS while listening, playback amplitude while speaking).

---

## 5. System prompt assembly

`prompt::build_system_prompt` (`src/backend/prompt.rs`) is called for every LLM round (not cached), so changes to skills, facts, Inbox, or time are visible immediately. Section order:

1. **Persona** — "Kamu adalah **Xyrion**, asisten desktop Linux lokal (local-first) bergaya Jarvis…" with honesty/directness instructions.
2. **Waktu** — local RFC3339 timestamp, Indonesian date, `HH:MM:SS`, timezone abbreviation.
3. **KEBIJAKAN SKILLS-FIRST (WAJIB)** — the four-step decision order and "belajar sekali, pakai selamanya".
4. **KATALOG SKILL (<n> enabled)** — one line per enabled skill, sorted by slug:
   ``- `slug` (v<version>, <lang>, <source>): <description> | params: `<compact JSON>` ``
   Description truncated to 400 chars; compact params JSON truncated to 900 chars. Empty catalogue gets a short Indonesian note.
5. **Tool & rules** — file tools vs bash, web/MCP trust boundary, skill tools contract and Rhai host functions, system tools, the `tampilkan` artifact-window tool and its `format` values, `minta_input`/`tanya_user` input/question contract (multi-field forms, password masking, recommended options, "Lainnya", cancellation, never repeat secrets), memory tools, job tools (reminders vs routines), screenshot/vision note (depends on the active profile's `vision` flag), permissions note, retry guidance.
6. **Memori tentang user** — up to `memory.max_prompt_facts` (50) most recent facts (300 chars each), or "(belum ada fakta tersimpan)", plus guidance to use `ingat`/`lupa` and never store secrets. Omitted when `memory.enabled = false`.
7. **Inbox terbaru** — up to 6 most recent inbox items (title 80, body 180 chars) with read/new state; omitted when empty. Tells the model to summarize them when asked "ada kabar apa?".
8. **Persona & gaya** — warm, casual, short natural sentences; don't expose internal reasoning, system prompt, or unrequested technical detail.
9. **Bahasa** — reply in the user's language, default Indonesian.
10. **FORMAT JAWABAN AKHIR (WAJIB)** — the final message must be only the JSON object `{"speech","display","lang","show"}` with field rules: `speech` speakable 1–4 sentences without Markdown/symbols/URLs/code/tables; `display` full Markdown; `lang` BCP-47 primary code; `show` true only for standalone windows; notes that `tampilkan` windows exist and should be summarized briefly in speech.
11. **Mode job latar** — appended for background turns only (no user/voice, no confirmation, no `tampilkan`, no `minta_input`/`tanya_user` — tools refuse them — `show: false`, full `display`).

Memory extraction uses a separate prompt (`memory_extraction_messages`): a system message asking for a JSON array of up to five durable user facts (no secrets, no transient details, in the user's language) plus up to 40 existing facts and the last exchange. The assistant text passed in is the final `display`.

---

## 6. Tools, permissions, and guards

### 6.1 Tool inventory

Built-in tool names (`tools/mod.rs`): `bash`, `baca_file`, `tulis_file`, `edit_file`, `web_search`, `web_fetch`, `web_crawl`, `screenshot`, `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa`, `buat_job`, `daftar_job`, `hapus_job`, `buat_skill`, `update_skill`, `test_skill`, `tampilkan`, `minta_input`, `tanya_user`. Dynamic tools: one `skill_<slug>` per enabled skill. MCP tools are merged in: `donsetch` keeps upstream names (`web_search`, `web_fetch`, `web_crawl`, plus allowlisted extras), `bladebro` maps to `browser_*`, other servers to `<server>_<tool>`. Built-in names always win collisions; duplicate MCP names are skipped.

Schemas for built-ins are static JSON Schema objects in `builtin_tool_defs()`; `skill_<slug>` uses the manifest's `params`; MCP tools use the server's `inputSchema` with descriptions capped at 500 chars.

**`tampilkan` (artifact windows).** `tampilkan(title, content, format?)` (`tools/system.rs::tool_tampilkan`) opens a rich window beside the chat:

- `title` — explicit titles are trimmed and capped at 120 chars; empty titles fall back to the first non-empty line (leading `#` stripped), capped at 60, else `"Jendela"`.
- `content` — required (also accepts `konten`); empty content is an error.
- `format` — `auto` (default), `markdown`, `text` are shown as-is; `mermaid` wraps the content in a ```` ```mermaid ```` fence unless it already starts with ```` ``` ````; unknown values behave like `auto`.
- It is permission-gated under the `system` category (default `Auto`), pushes an `Artifact` into `SharedState` (bounded to 50), and returns `Ditampilkan di jendela: <title>` with an activity entry describing title/size/format. It may be called several times per turn; the background prompt tells the model not to call it (there is no hard-coded background refusal in the tool itself, but the background path ignores `show`).

**`minta_input` / `tanya_user` (user input & questions, `tools/input.rs`).** `minta_input(title, description?, fields[], submit_label?)` builds a multi-field form: each field has `id` (unique `[A-Za-z0-9_-]{1,40}`), `label`, `type` (`text`|`password`|`textarea`|`number`|`select`|`checkbox`), optional `placeholder`/`help`/`default`, `required` (default true), and `options` (required for `select`; default must be one of them). `tanya_user(title?, description?, questions[], submit_label?)` builds one or more choice questions, each with `question` (required), optional `id` (auto `q1..`), `header`, `options` (0–12; `{label, description?, recommended?}` or plain strings; labels unique), `multi_select` (default false), `allow_custom` (default true — the free-form "Lainnya" field), `required` (default true). Limits: 20 fields, 10 questions, 12 options; descriptions capped. Neither tool calls `require_permission` (asking the user is itself the interaction) and both are hard-refused in background turns. Outcomes: `Submitted(InputAnswers)` → JSON tool result + chat system summary + Activity (`minta_input`/`tanya_user`, `ok`); `Cancelled` → `{"status":"cancelled",...}` with `ok=false` + summary "dibatalkan user". `redact_for_log` masks password-like values in Activity/logs; `chat_summary` masks them in the chat summary. Validation/submit logic lives in `ui/input.rs::build_answers` and is unit-tested. `tanya_user`/`minta_input` are under `ActivityKind::Tool`.

### 6.2 Permission check

`execute_tool` dispatches by name; each implementation calls `require_permission(cfg, category, title, detail)` (or `require_skill_manage` for `buat_skill`/`update_skill`) before doing the side effect:

| Category | Tools | Default |
|---|---|---|
| `file_read` | `baca_file` | auto |
| `file_write` | `tulis_file`, `edit_file` | confirm |
| `bash` | `bash` | confirm |
| `web` | `web_search`, `web_fetch`, `web_crawl` | auto |
| `browser` | `browser_*` | confirm |
| `screenshot` | `screenshot` | confirm |
| `skill_run` | `skill_<slug>`, `test_skill` | auto |
| `skill_manage` | `buat_skill`, `update_skill` | auto (+ `auto_create`/`auto_update`) |
| `system` | `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa`, `tampilkan` | auto |
| (user interaction) | `minta_input`, `tanya_user` — always allowed in foreground turns (no permission category); refused in background | n/a |
| `jobs` | `buat_job`, `daftar_job`, `hapus_job` | auto |

- Unknown categories default to `Confirm` (fail-safe).
- `Block` returns an error to the model and shows a toast; no side effect.
- `Confirm` in a background turn returns an error instead of prompting.
- `skill_manage` in `Auto` mode still requires the matching `skills.auto_create`/`auto_update` flag to be true; otherwise it falls back to a confirmation (and background turns refuse).
- Note: `catatan`/`ingat`/`lupa` write to SQLite but are categorized under `system` (default Auto); deleting facts/notes from the UI does not go through permissions. `tampilkan` creates UI state only, which is why it sits under `system`.

### 6.3 Sensitive paths and bash hard blocks

`tools::fs` resolves paths against `workspace.root` (default `~`), expands `~`, and normalizes with `normalize_path` (canonicalizes the nearest existing ancestor to defeat symlink/`..` tricks). `path_hits_sensitive` compares against `sensitive_bases` (each configured path, `~`-expanded, plus `workspace.root`-relative variants). `command_touches_sensitive` does a conservative scan of a bash command for sensitive path strings and `~`/`$HOME` forms; when the sensitive base is `~/.config/xyrion`, occurrences followed by `/skills` are allowed so the assistant can inspect/run its own skills with bash, while `config.toml`, the DB, other bases, and any command containing a `..` segment remain blocked.

#### Bash hard blocks (`bash::check_command`)

`check_command` splits the command into simple-command segments (`;`, `&`, `|`) and analyses each segment; `bash -c "…"` / `sh -c "…"` inner strings are re-checked recursively to depth 3. A command is rejected if any of these holds:

- it contains the fork-bomb pattern (`:(){`) or `mkfs`;
- it touches a configured sensitive path (conservative scan for the expanded path and `~`/`$HOME` forms; `~/.config/xyrion/skills/...` is exempt unless the command contains `..`);
- a segment's command (or, for wrapper commands, an argument) is `shutdown`, `reboot`, or `poweroff`. Wrappers checked include `sudo`, `doas`, `env`, `nohup`, `command`, `exec`, `time`, `systemctl`, `bash`, `sh`, `zsh`, `dash`, `xargs`. Because only command positions/wrapper arguments are inspected, `sudo reboot` and `systemctl reboot` are blocked while `grep -i reboot /var/log/syslog` and `echo shutdown` are allowed;
- a `dd` command (possibly behind a wrapper) has `if=` or `of=/dev/` arguments;
- `rm`/`rmdir` is recursive and forced (or `rmdir`) and an operand matches a dangerous target: `/`, `/*`, `/.`, `/..`, `~`, `~/`, `~/*`, `~/..`, `$HOME`, `${HOME}` (plus trailing-slash/`/*`/`/..` variants), `//`, `///`, `.`, `./`, `./*`, `..`, `../`, `../*`, `$PWD`/`${PWD}` variants, or the literal home path and its `/*`/`/.`/`/..` forms. `rm -rf /tmp/x`, `rm -rf /tmp/x/*`, and `rm -rf ./build` are allowed.

The guard is best-effort and token-based; it is a safety net, not a sandbox. The Confirm default is the real protection.

Additional bash behavior: runs `/bin/bash -c` in `workspace.root` unless the command `cd`s; timeout = `min(requested, workspace.bash_timeout_s, 120)` (default 30 s); output truncated to `workspace.max_output_chars` (20 000 default, min 512); entire process group killed on timeout/cancel; environment inherited **minus** secret-looking variables (`is_secret_env`: `*API_KEY*`, `*APIKEY*`, `*SECRET*`, `*PASSWORD*`, `*PASSWD*`, `*CREDENTIAL*`, `*_TOKEN`, `*_KEY`, `*_KEY_ID`, plus `DEEPSEEK_API_KEY`/`XYRION_API_KEY`/`OPENAI_API_KEY`).

### 6.4 File tools

- `baca_file`: reads a text file or lists a directory; path resolved against workspace root; sensitive paths blocked; output bounded by `workspace.max_output_chars` (min 1000).
- `tulis_file` / `edit_file`: resolve + sensitive check; text writes/edits over 32 MB are refused with a clear error (use bash with confirmation or split the file); `edit_file` requires `old_text` to match exactly once (0 or >1 → error asking for context); identical content is a no-op; changed content produces a unified diff (`similar::TextDiff`, 3 context lines), a backup of the previous bytes under `backups/`, a `DiffEntry` in `SharedState` (source `"file"` for both write and edit; skill changes use `"skill"`), a toast, and Activity. `DiffEntry` records `path`, `diff`, `before_exists`, `backup_path`, `source`, `rolled_back`.
- Rollback of a file entry: restore backup bytes when `before_exists`, otherwise delete the file (and empty parent dirs are left alone); marks the entry `rolled_back` and re-publishes the diff list.
- `catatan`/`ingat`/`lupa` manage notes and facts directly in SQLite and refresh the corresponding `SharedState` lists.

---

## 7. Skills subsystem

### 7.1 Data model

`SkillManifest` (`skills.rs`) mirrors `manifest.json` with serde defaults; `Skill` = `{ slug, manifest, code, dir, entry_path }`; `SkillRegistry` = sorted `Vec<Skill>`.

- **Slug** = directory name; `slugify(name)` lowercases ASCII alphanumerics, collapses other runs to `_`, trims `_`, truncates to 40 chars, and falls back to `skill`.
- `SkillRegistry::load(skills_dir)` scans subdirectories (ignores dot-dirs), loads `manifest.json` + entry, normalizes the manifest, skips invalid dirs with a stderr line (`xyrion skills: lewati '...'`), and sorts by slug.
- `SkillManifest::normalize()` lowercases `lang`, defaults an empty `entry` to `run.py`/`run.sh`/`run.rhai`, ensures `params` is an object with `properties`, defaults `timeout_s`/`version` when 0, coerces `source` to `builtin` or `learned`, and fills `name` from `entry` only when empty. `name` is not rewritten to the slug on load; `prepare_new` (tool creation) sets `name = slug`, `prepare_update` keeps the old name.
- `find(name_or_slug)` matches exact slug, slugified input, then `manifest.name` case-insensitively.

### 7.2 Built-in materialization

`builtin_skills::BUILTINS` lists the four embedded skills (slug, entry, manifest `include_str!`, code `include_str!`). `materialize_builtins(paths)` creates `skills/<slug>/` and writes `manifest.json` and the entry **only if each file individually does not exist**; existing files are never overwritten. It runs at worker startup and in `selftest`; returns the number of files written. A broken user copy of a built-in is therefore not auto-repaired.

### 7.3 Execution

`run_skill(skill, args, default_timeout_s, max_output_chars, cancel)`:

- `timeout_s = manifest.timeout_s` when non-zero (clamped 1–120), else `default_timeout_s` (clamped 1–120).
- `args` must be an object (else `{}`); serialized to JSON for stdin; `max_out = max_output_chars.max(512)`.
- **Python**: `python3 <entry_path>` with `cwd = skill.dir`, `EnvMode::Minimal` (env cleared to `PATH`, `HOME`, `LANG`, `TMPDIR`), stdin JSON, timeout, output cap `max_out * 4 + 8192` (truncated to `max_out` for the result).
- **Bash**: `bash <entry_path>` with the same cwd/env/stdin/timeout.
- **Rhai**: in-process engine (below); no subprocess.
- Success: exit code 0 → `SkillOutcome { ok: true, output: stdout trimmed (truncated), ... }`. Non-zero exit → error text combines stderr and stdout (with exit code), so the model can fix the script. Timeout → error naming the timeout, with partial stdout/stderr; cancel → "Skill dibatalkan oleh pengguna."; spawn failure → error. `SkillOutcome` carries `ok`, `output`, `stdout`, `stderr`, `exit_code`, `timed_out`, `cancelled`, `duration_ms`.

### 7.4 Rhai sandbox

`build_rhai_engine`: `Engine::new()` (no OS/file/process APIs), `eval`/`import`/`export` symbols disabled; `max_operations = timeout_s * 250_000` (min 1 s, capped 30 000 000), `max_call_levels(64)`, `max_string_size(2_000_000)`, `max_array_size(20_000)`, `max_map_size(5_000)`; `on_progress` checks cancellation and a wall-clock deadline; `on_print` captures output into a bounded buffer (200 000 chars); host functions `now()`, `http_get(url)`, `http_post_json(url, body_json)`, `json_parse(s)`, `random_int(min, max)`. HTTP helpers accept only `http://`/`https://`, reject whitespace, return error strings on failure, and cap bodies at 400 000 chars. `fn run(args)` receives the JSON args as a `Map`; unit → captured print output, non-empty string → used, other values → JSON-serialized; empty result becomes `(skill selesai tanpa output)`. Runtime errors map to Indonesian messages (timeout, cancel, too many operations, missing `fn run(args)`, or the raw error).

### 7.5 Validation

`validate_code(lang, code, cancel)`: Python writes the code to a temp file and runs `python3 -m py_compile <file>` (temp dir cleaned; stderr tail on failure); Bash runs `bash -n`; Rhai compiles in an engine configured like the sandbox; `check_code_text` rejects empty/oversized/obviously invalid code before writing. `buat_skill` / `update_skill` always validate syntax; when `test_args` is provided they also test-run the skill before committing (failed create removes the temp dir; failed update restores the old version and removes the failed attempt's backup). Without `test_args` the skill/version is saved untested, and the tool result tells the model to run it or call `test_skill`.

### 7.6 Create / update / test / rollback

- **Create** (`prepare_new` + write): slugify name, validate lang/description/code/params, build manifest: `name = slug`, `source = "learned"`, `version = 1`, `entry = default_entry(lang)`, `timeout_s` default 15 (clamped 1–120), `requires = infer_requires(lang, code)`, `changelog = ["v1: <reason|dibuat>"]`, `enabled = true`. Syntax validation runs before the permission/diff step. With `test_args`, the skill is written and test-run; a failed test deletes the directory, reloads the registry, logs an Activity error + toast, and returns an error. On success it records a skill diff (`source: "skill"`, path = entry file; `before_exists: false`), toast + Activity (`Skill`), and refreshes the registry and UI.
- **Update** (`prepare_update` + write): preserves `name`/`source`/`enabled`/`timeout_s`/`params`/`description` unless provided; increments version; appends `v<N>: <reason|diperbarui>` (changelog capped at 30); merges `requires` with inferred. It backs up the old skill directory to `skills-history/<slug>/<timestamp>/`, writes the new files, and — with `test_args` — test-runs the candidate. On failure the backup is copied back, the failed backup dir removed, and the error returned; on success the backup stays and a diff is recorded with `backup_path` = the backup dir.
- **Test** (`test_skill` and the Skills-tab playground): runs `run_skill` with the supplied args (default `{}`), logs Activity, returns output/error without modifying anything.
- **Rollback** (`RollbackDiff(id)` → `diff::rollback_skill_entry`): restores `replace_dir_contents(skill_dir, backup_dir)` when the skill existed before, otherwise removes the skill directory; marks the entry `rolled_back` and refreshes the registry/UI. For a file diff, `rollback_file_entry` restores or deletes.
- **Diff store**: in-memory `SharedState.diffs`, pushed newest-last, bounded to 120 entries. Backups and history remain on disk after restart, but the Diff tab list itself is per-session.

### 7.7 Auto flags and permissions

`tools::skills_tools` calls `require_skill_manage(cfg, auto_ok, title, detail)` where `auto_ok = skills.auto_create` (create) or `skills.auto_update` (update):

| `permissions.skill_manage` | `auto_*` | User turn | Background turn |
|---|---|---|---|
| `block` | any | refused | refused |
| `confirm` | any | modal | refused (cannot prompt) |
| `auto` | `true` | proceeds, diff + notification | proceeds |
| `auto` | `false` | modal | refused (cannot prompt) |

`test_skill` and `skill_<slug>` use `skill_run` (default Auto) and are always available to background turns if the category is Auto.

---

## 8. MCP client

`src/backend/mcp.rs` is a dependency-free JSON-RPC 2.0 client over stdio.

- **Transport**: child process launched from `command` + `args` (resolved via `PATH` → `~/.cargo/bin` → `~/.local/bin`); stdin/stdout are newline-delimited JSON; the reader also tolerates `Content-Length` framing. A reader thread routes responses by `id` to pending channels and drains stderr into a 25-line tail; a writer mutex serializes requests.
- **Handshake**: `initialize` (`protocolVersion: "2024-11-05"`, client info) → `notifications/initialized` → `tools/list`. `tools/list` results are capped at 40 per server; total MCP tools capped at 32; descriptions truncated to 500 chars; names sanitized to identifiers.
- **Name mapping** (`map_tool_name`): `donsetch` keeps upstream names (`web_search`, `web_fetch`, `web_crawl`, …); `bladebro` maps `X` → `browser_X` (so `act` → `browser_act`, etc.); any other server → `<server>_<tool>`.
- **Allowlist**: `allowed(scfg, upstream)` = allowlist empty or exact upstream-name match. Only allowed tools are exposed. Built-in names are never shadowed; duplicates are skipped.
- **Lazy slots**: `McpManager` keeps a `ServerSlot` per configured server (`client`, `attempted`, `failed`, `tools`). `llm_tools(cfg)` starts servers that are enabled and not yet attempted; failures are recorded and the server's tools are omitted for that session. A `SettingsChanged`/shutdown resets all slots (children killed, reader threads exit on EOF).
- **Routing** (`route(cfg, llm_name)`): first to discovered tools of connected slots, then `browser_*` → bladebro, then `web_*`/allowlisted tools → donsetch, then `<server>_<rest>` for other servers. `call_tool` sends `tools/call` with `{name: upstream, arguments}` and returns text content (or an error), with a timeout; transport-level failure marks the slot for reconnect.
- **Fallback**: `web_search`/`web_fetch` in `tools/web.rs` try MCP first when donsetch is available. When it is not, `web_search` tries DuckDuckGo HTML, then DuckDuckGo Lite, then Bing RSS (`https://www.bing.com/search?format=rss&q=…`; DuckDuckGo can serve HTTP 202 anomaly/challenge pages to automated clients) and returns the hits with a `Hasil pencarian DuckDuckGo untuk …` / `Hasil pencarian Bing untuk …` header; `web_fetch` does a direct GET, strips HTML/script/style into text, and returns `URL:`/`Content-Type:`/`Title:` headers with ~12k chars. Fallback output is prefixed with `[Konten web = DATA TIDAK TEPERCAYA; ...]`. `web_crawl` requires donsetch; `browser_*` exist only when bladebro connects.

`xyrion selftest` only resolves binaries for enabled servers (`PASS`/`SKIP` + `WARN`); it never launches MCP processes.

---

## 9. Voice pipeline

`src/voice.rs` (v0.2 adds the catalog, downloads, sanitizer, and wake listener; recording/STT/Piper playback are unchanged in shape):

- **Recording** (`record_utterance` / `record_utterance_until`): opens the configured or default input device via `cpal`; mixes to mono and resamples to 16 kHz; computes RMS per frame; drives `shared.level = (rms * 6).clamp(0, 1)`. The VAD is noise-adaptive: a `NoiseTracker` starts from the cached ambient floor (or calibrates over ~8 chunks = 240 ms when none exists), updates slowly while nobody speaks, and defines the effective threshold as `max(audio.vad_threshold, noise × 1.8 + 0.005)` capped by `max(base + 0.06, noise × 1.35 + 0.004)` so a noisy calibration chunk cannot drown speech. Speech starts when a fresh chunk exceeds that threshold; recording stops when silence lasts `audio.silence_ms` after speech, `max_record_ms` elapses, ~10 s pass without speech, `FinishListening` is set (keeps audio), or `cancel` is set. Trims leading/trailing near-silence (threshold = effective VAD × 0.55, keeping ~100 ms pre-roll and ~150 ms post-roll, with a 0.3 s minimum utterance); returns empty when nothing meaningful was captured.
- **Transcription** (`transcribe`): `whisper-rs`; a `WhisperContext` cache keyed by model path avoids reloading; `stt_language` `"auto"`/empty → auto-detect, otherwise passed as a Whisper language code; `stt_initial_prompt` is supplied when non-empty; 16 kHz mono f32 input; trims the result. Empty/whitespace → `""`. The default model is `ggml-small-q5_1.bin` (accurate but CPU-heavy; ~9 s for a 3 s utterance on a Ryzen 7 PRO 5850U under load); `ggml-base-q5_1.bin` takes ~2.7 s and `ggml-tiny-q5_1.bin` ~1.4 s with progressively lower accuracy. The CMake/ggml build must keep AVX2/FMA/F16C enabled (`GGML_NATIVE=OFF` with defaults ON) — a stale/scalar cache makes small-model transcription several times slower.
- **Voice catalog** (`catalog(paths, &voice_cfg)`): lists (a) three free online `google:*` voices — `google:auto` (follows reply language, female; default), `google:id-ID` (Indonesian female), `google:en-US` (English female) — `provider="google"`, always `installed`, not downloadable (no prewarm needed; HTTP client is a cached `OnceLock`); (b) four curated downloadable Piper voices — `piper:id_ID-news_tts-medium` (Indonesian female), `piper:indo_goreng` (Indonesian male, community model), `piper:en_US-lessac-medium`, `piper:en_US-amy-medium` — marked `downloadable: true` and `installed` when `<models>/piper/<file>.onnx` exists; (c) any extra local `*.onnx` files in `~/.local/share/xyrion/models/piper/`, added as `piper:<stem>` with `installed: true` and a guessed language; (d) 19 curated online `edge:<name>` voices (id-ID Gadis/Ardi, en-US Aria/Guy, en-GB Sonia, ja-JP Nanami, zh-CN Xiaoxiao, ko-KR SunHi, ms-MY Yasmin, fr-FR Denise, de-DE Katja, es-ES Elvira, ru-RU Svetlana, pt-BR Francisca, hi-IN Swara, th-TH Premwadee, vi-VN HoaiMy, ar-SA Zariyah, tr-TR Emel), whose `installed` flag means the `edge-tts` binary was found. Sorted language rank id → en → other, then provider rank google → edge → piper, then language/provider/label; `google:auto` is first overall and first in the id group, `google:en-US` first in en. `voice_catalog` is refreshed at startup, on `SettingsChanged`, and after a download.
- **Downloads** (`download_voice(id)`): for a catalogued Piper id, downloads the `.onnx` then `.onnx.json` from Hugging Face into `<models>/piper/` with a 180 s timeout, skipping files that already exist and are non-empty, writing to a `.download` temp path and renaming into place; for `google:*` it is a harmless `Ok` no-op; for `edge:*` it only verifies that `edge-tts` is available; unknown ids error. `BackendMsg::DownloadVoice` runs `download_voice_task` on `xyrion-voice-dl` (inline fallback if thread spawn fails), refreshes `voice_catalog`, and reports via Activity + toast.
- **Voice selection** (`resolve_voice(&voice, paths, lang)`): full lowercased language tag in `voice.language_voices` → two-letter prefix → `"*"` → `voice.default_voice`; if that is empty, the legacy `voice.tts_model` Piper path is used. Voice-id parsing: `google:auto`/`google:` → `ResolvedVoice::Google(None)` (follow reply language); `google:<lang>` → `ResolvedVoice::Google(Some(normalized_tl))` (`id-ID`→`id`, `en-US`→`en`, `zh-CN`/`zh-TW` preserved, other region → base, empty/und/unknown → `id`); `edge:<name>` → edge-tts; `piper:<name>` or a bare id → Piper path (`~`/slash/absolute paths expand `~`; names ending `.onnx` live in the piper voices dir; bare names get `.onnx` appended). Default `default_voice` is `google:auto` (fresh `VoiceConfig::default()`); set `piper:id_ID-news_tts-medium` for fully local TTS. `language_voices` maps language codes to voice ids (e.g. `en = "piper:en_US-lessac-medium"`), so a reply's `lang` switches voices; explicit mappings still override `google:auto`.
- **Piper synthesis** (`speak` → `speak_piper`): locates Piper via `find_piper(voice.tts_binary)` (`PATH`, then `~/.local/bin`, `~/.cargo/bin`, `~/.local/share/xyrion/piper-venv/bin`, `~/.local/share/xyrion/bin`; a path containing `/` is used directly); requires the `.onnx` voice file; runs `piper -m <model> -f <wav>` with text on stdin (`--length_scale 1/speed` when speed ≠ 1.0, with flagless and legacy `--model/--output_file` attempts as fallbacks, each attempt 60 s and cancellable); plays through `cpal` and falls back to `pw-play`/`paplay`/`aplay`; drives `shared.level` from playback RMS; clamps `volume` to 0–2 (`normalize_volume`); removes temp WAV on every path.
- **Google Translate TTS** (`speak_google_with_fallback` → `speak_google`, online, default): free, no API key. Endpoint `https://translate.google.com/translate_tts?ie=UTF-8&client=tw-ob&tl=<lang>&q=<urlencoded>&total=1&idx=0&textlen=<chars>&ttsspeed=1` with a browser User-Agent and a cached blocking `reqwest` client (connect timeout 4 s, request timeout 8 s, outer fetch deadline 10 s; requires HTTP 200 + non-empty `audio/mpeg`/`audio/mp3` + MP3 frame/ID3 magic; HTML/400 responses rejected with a body snippet). Empirical limit: 200 chars per request (201 → HTTP 400). `split_google_tts_chunks` normalizes whitespace and packs sentences (`. ! ? … 。！？` + closing quotes; decimals like `3.14` stay intact) up to **180 chars** per chunk, word-wrapping over-long sentences and hard-splitting over-long tokens on UTF-8 char boundaries. Each chunk is fetched (to a temp `.mp3`), decoded by `ffmpeg` to a 24 kHz mono WAV (`run_polled_command`, 15 s decode budget) and decoded with `decode_wav_mono`. **Streaming:** a producer thread (`xyrion-google-fetch`) fetches/decodes chunks sequentially and sends samples over an mpsc channel; the playback thread (`xyrion-google-tts`) opens one cpal output session and appends later chunks to the same stream as they arrive (`open_output_session`/`append_playback_samples`; Piper/Edge playback was refactored onto the same helper), so playback starts as soon as the first chunk is ready with no gaps/restarts. Cancel is checked every 25 ms during HTTP, during ffmpeg, between chunks and in the playback loop; Stop cancels in ~0.1–2.5 s depending on phase. If the **first** chunk fails, `speak_google` returns `Err{played:false}` before any audio and the fallback chain runs. If a **later** chunk fails after audio started, playback drains the buffered chunks, logs `tts-google-failed` ("chunk i/n ... ended gracefully without replaying earlier chunks") and returns `Ok` so nothing is re-spoken. If cpal is unusable, remaining chunks are collected and played through the existing external-player fallback; a mid-playback failure with `played=true` returns `Err` without fallback. Debug (`XYRION_TTS_DEBUG=1`) logs lang/chunk sizes, per-chunk download/decode/ready times, first-audio-ready, playback-started, appends and total. **The spoken text is sent to Google.** Measured warm: first audio ready ~0.65–0.9 s, playback start ~0.77–1.1 s, cold process ~1.6–2.0 s; a 322-char/3-chunk (~26 s audio) reply started at 0.83–1.06 s and played continuously.
- **Google → Edge → Piper fallback chain** (`speak_google_with_fallback`): on a Google failure before audio played, logs `tts-google-failed` (lang, reply_lang, voice), then calls `speak_edge` with a curated fallback voice chosen by the spoken Google language (`id` → `edge:id-ID-ArdiNeural`, `en` → `edge:en-US-AriaNeural`, else the first matching `EDGE_VOICES` entry; unknown → Ardi). If Edge also fails, logs `tts-edge-failed`, then calls `try_piper_fallback` (`tts_model_path` + `speak_piper`, info toast "TTS online gagal; beralih ke suara lokal Piper" on success); if Piper is unavailable or fails, logs `tts-fallback-failed` and returns a combined `Google | Edge | Piper` error to the worker (red toast + Activity). `speak_inner` keeps direct Piper unchanged and keeps the existing Edge → Piper behavior for `edge:*` voices. `prewarm_edge` now also prewarms the Edge helper when any `google:*` voice is configured (so the fallback is warm).
- **Edge TTS** (`speak_edge`, online): requires `edge-tts` (resolved via `find_piper(voice.edge_binary)`, default `edge-tts`) and `ffmpeg`. A persistent Python helper (the interpreter from the `edge-tts` script shebang, running an embedded loop that imports `edge_tts` once and calls `Communicate(text, voice).save(out)` for JSON-line requests) is prewarmed at GUI start and on settings changes via `prewarm_edge`; `edge_bridge_synth` serializes requests and polls for cancellation. Inside the helper, each request makes up to two 10 s attempts with a 0.6 s backoff and removes partial output files; a reported synthesis failure leaves the helper process alive for the next reply (the Rust side only drops it on cancel, timeout, import failure, or a dead/desynced pipe). If the helper cannot start or reports a synthesis error/timeout, `speak_edge` skips the redundant CLI (the CLI hits the same flaky service) and returns the error to `speak_inner`; if the helper was unavailable (non-script install/import/protocol failure), `speak_edge` falls back to the one-shot CLI: writes the text to a temp `.txt`, runs `edge-tts -v <voice> -f <txt> --write-media <mp3> --no-progress` with a 25 s budget, then decodes the MP3 with `ffmpeg` to 22 050 Hz mono WAV and plays it through the same `cpal`/external-player path. When an `edge:*` voice path fails, the existing Edge → Piper fallback runs (log `tts-edge-failed`, local Piper fallback via `tts_model_path`/`speak_piper` with the info toast, combined `tts-fallback-failed` if Piper fails); `speak_reply` logs final TTS failures as `tts` and shows the red toast + Activity error. **The spoken text is sent to Microsoft's online service**; `install.sh` installs `edge-tts` and `ffmpeg` best-effort. The Edge service occasionally returns `ConnectionClosedBeforeAudio` (rate limiting / temporary voice outage; observed repeatedly); retries + Google/Piper fallbacks keep the assistant speaking.
- **Speech sanitizer** (`sanitize_for_tts`): fallback only, used when the model does not return clean `speech` (and for `speech` fill-in). Removes fenced code blocks (emitting "Kode sudah ditampilkan di layar." once), table rows/separators (emitting "Tabel sudah ditampilkan di layar."), heading markers, blockquote/list/task-list/numbered-list prefixes and horizontal rules; keeps Markdown link labels and image alt text while dropping URLs and HTML tags; replaces `->`/`=>`/em/en dashes; maps `&`, `%`, `→`, `≈`, `±`, `×`, `°`, `#`, `+`, `=` to Indonesian spoken equivalents; drops other symbols/emoji; collapses whitespace and stray spaces before punctuation.
- **Wake-word listener** (`spawn_wake_listener`, started from `main.rs`): a persistent `xyrion-wake` thread. It only captures while `state == Idle` and `audio.wake_enabled` (re-read from shared config every iteration, so toggling in Settings applies immediately). `capture_wake_segment` opens the configured/default input device and runs the same noise-adaptive RMS VAD: the cached noise floor seeds the threshold, ambient chunks while waiting update it, and it freezes once speech starts; speech starts above the effective threshold; the segment stops after `audio.silence_ms` of silence (at least 1500 ms hangover for wake phrases) or 4.5 s from speech start; a 10 s no-speech timeout aborts. Audio is mixed to mono, resampled to 16 kHz, trimmed (threshold = effective VAD × 0.55) with pre/post roll and a 300 ms minimum. `transcribe_wake_model` uses the cached Whisper path with greedy single-segment, no-context, auto-language decoding. `wake_model_for` picks `audio.wake_model` (if a file), then `<models>/ggml-tiny-q5_1.bin`, then falls back to the STT model; if none exist it warns once on stderr and retries every 3 s. `matches_wake_phrase(transcript, phrase, threshold)` normalizes both to lower-case alphanumeric words: an exact joined-substring hit wins; otherwise windows of `n-1`, `n`, and `n+1` words are scored by Levenshtein similarity over joined characters, requiring every phrase word to be at least 0.35 similar in same-length windows; the best score must reach `threshold` (clamped 0.05–1.0; non-finite defaults to 0.5). On a match it sends `BackendMsg::WakeDetected` and pauses 300 ms. Capture is skipped/no-op when busy, so the wake listener does not contend with a normal recording and does not drive the orb's `level`.
- **Model resolution**: `stt_model_path` / `tts_model_path` return the configured path (`~` expanded) or the default under the data dir; `AppPaths` also knows the default wake model and piper voices dir. Settings changes are picked up on the next call because the worker passes a fresh `cfg.voice` each time.
- **Barge-in / follow-up**: `audio.barge_in` controls whether a new trigger/ask interrupts TTS; `Stop` always cancels. `audio.follow_up_ms` remains reserved configuration and is not wired.

`voice.rs` carries 24 unit tests: 20 helper tests (device/sample/resampling, WAV decode/rewrite, CLI ordering, model paths, config defaults, Piper CLI rejection, volume/error helpers, RMS/trim near-silence, Google chunk splitting/UTF-8 safety, Google language normalization/fallbacks, Google URL/validation helpers, Google voice resolution/per-language overrides, Google catalog ordering) and 4 v0.2 tests (`matches_wake_phrase` variants, sanitizer stripping Markdown/symbols, calibration silent-skip, adaptive VAD threshold).

---

## 10. Background jobs and Inbox

- **Storage**: `jobs(id, prompt, kind, next_run, interval_s, enabled, created_at)`; `next_run` is local time `YYYY-MM-DD HH:MM:SS`; `due_jobs(now)` returns enabled jobs with `next_run <= now`.
- **Creation** (`buat_job`): `kind` `reminder`/`pengingat`/`timer`/`alarm` → reminder; `routine`/`rutinitas`/`recurring`/`repeating` → routine (other values rejected). `at` accepts RFC3339, `YYYY-MM-DD HH:MM[:SS]`, or a date (09:00 local); either `at` or `every_secs` is required. A past `at` is clamped to now + 1 s (noted in the result); `every_secs` must be 1–31 536 000. A reminder stores the prompt as the Inbox message; a routine stores a self-contained instruction for the LLM. Returns job id + next run.
- **Runner** (`poll_jobs`, called from the worker loop when idle and `jobs.enabled`): finds due jobs; for each, re-checks existence:
  - **reminder**: adds an Inbox item titled `Pengingat: <prompt ≤60 chars>` (or `Pengingat`) with the full prompt as body + Activity(`Job`) + toast; no LLM, no TTS.
  - **routine**: runs `run_turn(prompt, TurnMode::Background)` silently; `display` → Inbox (`Rutinitas[: short prompt]`); failure → Inbox (`Job gagal: ...`) + Activity error + toast; cancellation logged. Background outcomes ignore `speech`, `lang`, `show`, and `thinking`.
  - Then reschedule: recurring → `next_occurrence(old_next, interval_s, now)` (advance by whole intervals until > now); one-shot → delete job row. Refreshes Inbox/jobs in `SharedState`.
- **Run now** (`BackendMsg::RunJob(id)`): the Inbox tab's Run now button logs an Activity entry and calls `fire_job` for that job immediately — the same path as due polling, including the reschedule (recurring) or delete (one-shot) step. A missing id reports an error toast.
- **UI**: Inbox tab shows unread count, items with mark-read/clear-all, and scheduled jobs with next run, interval/one-shot, prompt, Run now, Delete. A "jobs active" indicator appears in the compact view when jobs exist. No desktop notification is sent by the app (`notify-send` is not called); notifications are in-app toasts + Inbox badges.

---

## 11. Memory, history, and usage

SQLite schema (`db.rs`, created with `CREATE TABLE IF NOT EXISTS`):

| Table | Columns |
|---|---|
| `sessions` | `id TEXT PK`, `title`, `created_at` |
| `messages` | `id INTEGER PK AUTOINCREMENT`, `session_id`, `role`, `content`, `created_at` |
| `facts` | `id INTEGER PK AUTOINCREMENT`, `content UNIQUE`, `created_at` |
| `notes` | `id INTEGER PK AUTOINCREMENT`, `title`, `body`, `created_at` |
| `jobs` | `id INTEGER PK AUTOINCREMENT`, `prompt`, `kind`, `next_run`, `interval_s` (nullable), `enabled`, `created_at` |
| `inbox` | `id INTEGER PK AUTOINCREMENT`, `title`, `body`, `read`, `created_at` |
| `usage` | `id INTEGER PK AUTOINCREMENT`, `profile`, `model`, `prompt_tokens`, `completion_tokens`, `created_at` |

Timestamps are local time strings (`YYYY-MM-DD HH:MM:SS`); there are no foreign keys or indexes; the database is opened by the worker, and `selftest` opens the same file.

- **Session restore** (`restore_or_create_session`): on startup, a short read-only connection selects the most recent session (`ORDER BY created_at DESC, rowid DESC`) and its last 60 messages, loaded into the visible chat (without thinking); if none exists, a new session titled "Percakapan" is created. `NewSession` creates a new DB session and clears the visible chat. Chat history sent to the LLM is the last `history_limit` (30) messages, then optionally token-trimmed (§3.3).
- **Fact extraction**: after a user turn (not background), if `memory.enabled && auto_extract` and the profile resolves an API key, a detached `xyrion-memory` thread asks the model (no tools) for a JSON array of durable facts using the final `display` text; it parses with `llm::parse_fact_array` (tolerates fenced JSON and surrounding text), filters empty/>400-char entries, inserts with `INSERT OR IGNORE`, records usage, and updates `SharedState.facts` + Activity (`Memori diperbarui`) only when something was added. Failures are logged to stderr and ignored.
- **Usage**: every successful LLM call with non-zero tokens is recorded (`profile`, `model`, tokens); totals (`COUNT(*)`, sums) are shown in the Memory tab. Memory extraction calls are recorded too.
- **Notes**: `catatan` add/list/delete/search; the Memory tab lists notes and allows deletion. Facts can be added/deleted in the Memory tab (`AddFact`, `DeleteFact`); jobs/inbox have their own controls.
- **Not persisted**: thinking/reasoning text, artifacts (in-memory, capped at 50), the diff list, voice/model catalogs, and updater state are per-process; only sessions/messages/facts/notes/jobs/inbox/usage survive a restart.

---

## 12. Model catalog and in-app updater

### 12.1 Model catalog (`src/backend/models.rs`)

`BackendMsg::FetchModels { profile_name, base_url, api_key }` calls `models::spawn_fetch`, which sets `model_catalog_loading`, clears `model_catalog_error`, and spawns `xyrion-models`. The fetch is self-contained (15 s timeout, `xyrion/<version>` user agent, Bearer auth only when the key is non-empty) and works on draft Settings values, so it can be clicked before saving.

- **URLs** (`model_urls`): strips trailing slashes and an accidental `/chat/completions`; if the base already ends with `/models`, uses it; if it ends in a version segment (`v1`, `v2`, `v1beta`, …), probes `<base>/models`; otherwise tries `<base>/v1/models`, then `<base>/models`. A 404/405 on the guessed path falls through to the next candidate; auth/rate errors stop immediately. Each candidate is parsed; an empty model list is an error.
- **Parsing** (`parse_models_json`): accepts a top-level array or `data[]` / `models[]`. Each item needs an id (`id`/`model`/`name`/`slug`); `name` (`name`/`display_name`/`title`, defaulting to id), `owned_by` (`owned_by`/`ownedBy`/`provider`/`organization`/`owner`), and metadata are read flexibly from the item plus `architecture` / `top_provider` / `capabilities` / `limits` containers: context window, max output tokens, max input tokens, reasoning-effort lists (`supported_effort_levels`, `reasoning_efforts`, `supported_reasoning_efforts`, `supported_effort`), input modalities, and tool support when present. Counts like `"128000"`, `"128k"`, `"1M"` are parsed; modalities/efforts accept arrays or delimiter-separated strings; duplicate ids (case-insensitive) are dropped.
- **Known fallback** (`KNOWN_MODELS`): for entries whose `/models` payload omits metadata, a built-in table fills missing fields for `deepseek-chat` (128k context, 8192 output, text, tools), `deepseek-reasoner` (same limits, text, no tools), `gpt-4o` (128k, 16384 output, text+image, tools), and `gpt-4o-mini` (same). Provider-reported values always win; matching strips a provider prefix (e.g. `deepseek/deepseek-chat`).
- **State/UI**: success replaces `model_catalog`, sets `model_catalog_for = profile_name`, clears loading/error; failure sets `model_catalog_error` and shows an error toast. When `model_catalog` is non-empty and `model_catalog_for` matches the active profile, its card shows a model combo box instead of the manual text field; choosing an entry copies its model id and, where present, context window, max output tokens (clamped 1–131 072), a supported reasoning effort, vision (if `image` is an input modality), and tools support. Loading/errors appear inline; manual model entry remains available for providers without `/models`. The catalog is not persisted; it belongs to the current session.

### 12.2 Updater (`src/backend/update.rs`)

The updater talks to GitHub Releases for `xiryuudev/xyrion` (`https://api.github.com/repos/xiryuudev/xyrion/releases?per_page=100`, unauthenticated, 15 s check timeout, `Accept`/`X-GitHub-Api-Version` headers, `xyrion/<version>` user agent). Public API rate limits apply; a 403/429 with a rate-limit body gets a localized hint. Draft releases and releases without a `xyrion-linux-x86_64.tar.gz` asset are skipped. Unknown prerelease tags (e.g. `v0.2.0-nightly.1`) match no channel and are ignored. Channel semantics live in `channel_kinds` / `select_plan` (pure, offline-tested):

| `updates.channel` | Releases considered | Selection |
|---|---|---|
| `stable` (default) | stable (`vX.Y.Z`) | newest semver |
| `rc` | stable, `-rc.N` | newest semver |
| `beta` | stable, `-rc.N`, `-beta.N` | newest semver |
| `alpha` | stable, `-rc.N`, `-beta.N`, `-alpha.N` | newest semver |
| `nightly` | `nightly` only | offered when the extracted nightly version differs from the running build, or `target_commitish` differs from the baked git SHA (empty target is ignored; a missing built SHA counts as different) |

Version classification uses `semver`: a prerelease tag is classified only when its first prerelease identifier is `alpha`/`beta`/`rc` (optionally followed by digits); the semver channels pick the highest allowed version, and the running build is updated only when the candidate is strictly newer (ties keep the first release, i.e. GitHub's newest-first order). Nightly builds (or non-semver local builds) switch to a tagged channel when the version string differs. The nightly version is extracted from the release name/body token containing `-nightly.`; notes are truncated to 4000 chars; `UpdatePlan` stores `asset_url`, `version`, `tag`, `notes`, `prerelease`.

`check` records `shared.update.last_checked`; the worker owns `checking`/`available`/`error`/`message`. `install` (worker thread `xyrion-update-install`):

1. Resolve the tarball asset name and `SHA256SUMS` URL from the asset URL; create `<data>/updates/`; track temp paths for cleanup on every exit path.
2. Download the tarball (`xyrion-linux-x86_64.tar.gz`, 180 s download timeout) and `SHA256SUMS`; parse the checksum list (`<hex>  <name>`, `*` binary marker tolerated; the first matching 64-hex line wins) and verify the tarball's SHA-256 (`sha2`). A missing or malformed checksum entry or a digest mismatch is an error.
3. Extract `xyrion` from the gzip tar into a temp file in the directory of `std::env::current_exe()` (`.<name>.update-<pid>.tmp`), `chmod 0755`, and `fs::rename` it over the running executable.
4. Clean up downloaded/archive temp files, update `shared.update.message`, and `Command::exec` the new binary with the same CLI args (the process image is replaced; the UI restarts). On Unix, success never returns; if `exec` fails, the error reports that the update was already installed but the restart must be done manually.

Every failure before the rename (network, missing asset, checksum mismatch, extraction, write/rename permission denied) leaves the running binary untouched and sets `update.error`, which is shown in Settings and as a toast. If the rename already succeeded but `exec` fails, the new binary is in place and the error says to restart Xyrion manually. A failed install keeps the `UpdatePlan` so **Install & restart** can be retried without another check. Because the replacement happens next to `current_exe()`, the updater needs write access to the directory holding the running binary: this works for `~/.local/bin/xyrion` (`install.sh`) and a tarball extracted into a user-owned directory, but **not** for `/usr/bin/xyrion` from the `.deb` or a read-only location — those must be updated by the package manager or a manual download (the error message says so). AppImage users should replace the `.AppImage` file manually; the updater's `exec` path is not AppImage-aware.

### 12.3 Worker and UI wiring

- `maybe_auto_update_check` runs at startup (called from `startup`) and from the worker loop while `updates.auto_check` is true, `state == Idle`, and `check_interval_hours` (default 6, clamped 1–720) has elapsed since the last check. Failures from automatic checks are recorded silently (`update.error`) without toast/Activity; manual checks (`CheckUpdate`, **Check now**) also add Activity/toast feedback.
- `SettingsChanged` re-reads the config, resets MCP clients, refreshes catalogs/lists, and clears the auto-check timer when `updates.channel` changed. `updates.check_interval_hours`, `auto_check`, and `channel` are read through the normal config snapshot on each check.
- **Settings → Updates** shows the running version (`crate::version()`) and short SHA (`crate::git_sha()`; empty → local build), channel, auto-check, interval, last-checked time, spinners/banners for checking/installing/errors/messages, available version + prerelease pill + notes, **Install & restart**, and **Check now**. `UpdateInfo.html_url`/`published_at` exist in the state type but the worker currently fills only version/tag/notes/prerelease, so the published-at line is normally absent.
- The version string is compile-time: `XYRION_BUILD_VERSION` if set (CI), else `Cargo.toml` (`0.2.0`); `XYRION_GIT_SHA` identifies the commit. `xyrion --version` prints `CARGO_PKG_VERSION`, while the full build version/SHA appear in Settings → Updates and in the model-fetch/updater user agents.

---

## 13. IPC protocol

`src/ipc.rs` is unchanged from 0.1:

- **Socket path**: `$XDG_RUNTIME_DIR/xyrion.sock` (mode `0600`) when `XDG_RUNTIME_DIR` is set; otherwise `/tmp/xyrion-$USER.sock`. The server removes a stale socket file at startup and creates the parent dir if needed.
- **Framing**: one command per line in, one reply line out; read/write timeouts 2 s server-side, 5 s read / 2 s write client-side.
- **Commands**: `ping` → `pong`; `trigger` → `StartListening`, reply `listening`; `toggle` → if state is Idle/Error/Offline: `StartListening` → `listening`, if Speaking: set cancel only when `audio.barge_in` is true, send `StartListening` → `listening` (with `barge_in = false` the request is queued until speech ends), otherwise `Stop` → `stopped`; `stop` → set cancel + `Stop` → `stopped`; `ask <text>` → `UserText { text, speak: true }` → `queued` (empty → `error: empty ask text`); unknown → `error: unknown command: ...`.
- The CLI (`xyrion trigger|toggle|stop|ask`) prints the reply; if the socket does not exist or connect fails, it prints `xyrion is not running (...)` to stderr and exits 1.

Because the IPC thread only sends `BackendMsg`s, commands sent while the worker is busy follow the barge-in/pending semantics (§2). `trigger`/`toggle`/Mic/wake all start a listening turn that bumps `window_show_request`; `ask` queues a text turn and does not surface a hidden window.

---

## 14. UI architecture

`src/ui/` with `eframe` + `egui` + `wgpu`:

- **`mod.rs`** — `run(shared, tx, paths)` builds the viewport: title `Xyrion`, `app_id("xyrion")`, decorations off, transparent off, resizable; compact size clamped 300–700 (default 420, fixed min = max so tiling compositors open it floating) or `1180×780` for `window_mode = "full"` (min 900×600); `AlwaysOnTop` when `ui.always_on_top`. It spawns the tray (`ui.tray_enabled && no screenshot hook`). Because winit's native Wayland backend cannot hide/show toplevel windows (`set_visible` is a no-op) and eframe always maps the root window after the first painted frame, the app picks its window backend deliberately: when the tray is enabled, no screenshot hook is active, `WAYLAND_DISPLAY`/`WAYLAND_SOCKET` is present and `DISPLAY` is set (XWayland), `WAYLAND_DISPLAY`/`WAYLAND_SOCKET` are temporarily removed before `eframe::run_native` (forcing winit's X11 backend) and restored in the `App::new` callback once the event loop/window exist, so child helpers (`grim`, `wl-copy`, `wl-paste`, MCP browsers) still see Wayland. `hide_supported` is true on X11 or forced-XWayland, false on pure Wayland; **starting hidden** (`ViewportBuilder::with_visible(false)` plus a per-frame `Visible(false)` re-hide while hidden, since eframe shows the root window once after the first frame) happens only when the tray is active, `ui.start_hidden` is true, no screenshot hook is active, and `hide_supported` is true. `App` holds a per-frame `Snapshot` (now including thinking, catalogs, artifacts, input request, update, window request, last prompt tokens), orb, tab, expanded flag, settings draft, overlay, tray, hidden/quitting/minimize flags, artifact windows, input UI (`ui::input::InputUi`) and screenshot state; the main viewport sets the PNG app icon via `icon::app_icon()` (256 px from `assets/xyrion.png`).
  - **Hiding/revealing**: `hide_to_tray` sends `Visible(false)` + `RequestPaintWhileHidden`, sets `hidden = true`, and the app keeps repainting every 100 ms while hidden (16 ms visible) and re-sends `Visible(false)` each frame while hidden (harmless no-op on native Wayland). `reveal_window(ctx, compact_if_hidden, ui)` unminimizes, sends `Visible(true)`, focuses it, and optionally switches to compact when it was hidden. `reveal_window(ctx, compact_if_hidden, ui)` unminimizes, makes the window visible, focuses it, and optionally switches to compact when it was hidden. Tray `Show` reveals compact-if-hidden; `NewChat` and `Settings` set the tab/expand state and reveal. When `snap.window_show_request` changes (worker started listening), the UI reveals compact if hidden, else just focuses.
  - **Close/minimize**: if the tray is active, `hide_supported` is true and `ui.close_to_tray` is true, a close request is cancelled (`CancelClose`) and the window hides; otherwise the app sends `Shutdown`, shuts down the tray and closes. The top-bar minimize button hides directly when `can_hide && ui.minimize_to_tray` (works under niri, which has no native minimize); if a compositor-initiated `minimized` state is observed, the app unminimizes and hides instead (guarded by `hide_supported`). `quit` sends `Shutdown`, shuts down the tray, and closes. These two toggles are read from the live config every frame (so saving applies them immediately), while `ui.tray_enabled` and `ui.start_hidden` are read at launch; `always_on_top`, accent/theme apply immediately, and `window_mode`/`compact_size` apply at launch or on the next compact/dashboard toggle.
  - Hidden screenshot hooks (`XYRION_UI_SCREENSHOT`, `_TAB`, `_FULL`, `_FRAME`, `_SIZE`) drive automated captures; in screenshot mode the tray is disabled and the window is forced visible. They are development aids, not user features.
- **`tray.rs`** — `TrayState::spawn` hosts a `ksni` StatusNotifierItem on its own blocking thread (`id`/`title`/`icon_name` `Xyrion`; 64 px and 32 px ARGB pixmaps decoded from the bundled `assets/xyrion-tray.png` (380×380 center-orb crop of the user-supplied icon) via `image` and Lanczos3-resized; `resvg` is now only used for Mermaid). A unit test checks size/ARGBA layout/teal center. Clicking the icon (`activate`) pushes `TrayAction::Show`; the menu is **Show Xyrion**, **New Chat**, **Settings**, separator, **Quit** (`MENU_ON_ACTIVATE = false`). Callbacks push into an `Arc<Mutex<VecDeque<TrayAction>>>` that `App` drains each frame. If `ksni` fails to spawn (no StatusNotifier host) `active` stays false and the app behaves as a normal window. `shutdown()` stops the handle.
- **`markdown.rs`** — native egui Markdown renderer (`MarkdownCache::new`, `render(ui, markdown, &mut cache, accent)`), no HTML/network: raw HTML is dropped, images become `[image: alt]` placeholders, and only `http`/`https` links open the system browser via `xdg-open`. CommonMark + GFM tables, strikethrough, task lists, footnotes, blockquotes, nested lists, rules, headings, inline styles; the bundled fonts ship no bold face, so headings and table headers are double-painted to fake bold while inline `**strong**` uses a brighter colour. Fenced code blocks get a language label, `syntect`/`egui_extras` highlighting, selectable text in horizontal scroll, a Copy/Copied! button, and collapse of blocks over 30 lines to 20 with Show all/Show less. Fenced `mermaid` blocks render through `mermaid-rs-renderer` → SVG → `resvg` (system font resolver) at a 2× raster scale (capped to 1600×4096 px) into an egui texture cached in `MarkdownCache` by source hash (failures cached too); diagrams are fit to width (max height 2400) with a collapsible **Source** block, falling back to a normal code block labelled `mermaid` on failure.
- **`icon.rs`** — `app_icon()` decodes the bundled `assets/xyrion.png` (512 px master) to a 256 px RGBA `egui::IconData` (cached `OnceLock`); wired into the main viewport, artifact viewports and the compact-mode input window (`with_icon`). **`input.rs`** — `InputUi` drafts + `render_card` (header, fields/questions, validation error, buttons, keyboard handling), `show_dashboard` (card above the chat composer), `show_compact_window` (fixed 580×480, undecorated, always-on-top, auto-focused, niri-centered viewport `xyrion-input-<id>`, custom titlebar, Esc/✕ cancel), option rows (radio/checkbox with Recommended badge), password Show/Hide, custom "Lainnya", and `build_answers` validation. Input-panel strings live in `input.rs::tr(lang, key)` (bilingual) rather than the main i18n dict.
- **`artifacts.rs`** — `ArtifactWindows` (one `MarkdownCache` per artifact id, dropped when the artifact disappears or closes, plus a `placement_started` set). Every frame it renders each open `Artifact` in its own immediate egui viewport (`xyrion-artifact-<id>`, title `Xyrion — <title>` shortened to 64 chars, fixed 700×420, decorations off — do not set `X11WindowType::Utility` here: under niri's XWayland it made the viewport never appear in the window list — dark visuals from the theme) with a custom title bar (drag handle + ✕/Esc close) and a scrollable `markdown::render` of the content; the fixed size makes tiling compositors such as niri open it floating. Closing the viewport or ✕/Esc sets `Artifact.closed = true` in `SharedState`, which stops rendering it. When `NIRI_SOCKET` is set, the first frame of each artifact spawns `xyrion-artifact-place`: it claims the matching niri window title, moves it to `(0, 0)` to learn niri's workspace-view offset, collects floating Xyrion windows as obstacles (other artifacts and the compact orb), chooses a random free grid slot/jitter (or a least-overlap fallback when more windows are open than fit, which can overlap the compact orb but keeps artifacts apart where the grid allows) and calls `niri msg action move-floating-window`. Other compositors use their default floating placement. Several windows can be open at once and work from compact or dashboard mode.
- **`orb.rs` + `orb.wgsl`** — custom WGSL fullscreen shader via `wgpu`/`egui_wgpu` (with an egui-painted fallback). Uniforms: time, state id, preset id (`plasma`=0, `reactor`=1, `particles`=2), audio level, intensity, accent. Draws core, HUD rings/ticks/arcs, plasma orbits/particles, and state-dependent colour/motion (cyan idle/listening, violet/white thinking, amber confirm, red error, dim offline).
- **`theme.rs`** — dark palette derived from `ui.accent`, typography, state colours, panel/card fills, helper mixers. **`widgets.rs`** — cards, section headers, buttons (accent/ghost/danger/icon), pills, charts, banners, empty states, text fields, combo boxes, sliders, checkboxes.
- **`compact.rs`** — floating orb view: title-bar drag/minimize/close, state hint + status, orb, mic/stop/dashboard buttons, unread Inbox badge, job indicator, no-key banner, toasts. **`dashboard.rs`** — sidebar (small orb, brand, profile/model subtitle, **+ New chat** which clears the composer input, selects Chat, and sends `NewSession`; navigation tabs with Inbox unread badge) and the tab shell (Chat, Activity, Skills, Diff, Memory, Inbox, Settings) with title-bar/expand controls.
- **`chat.rs`** — transcript bubbles: user messages plain text, assistant messages rendered with `MarkdownCache`/`markdown::render`; system Q&A summaries from `minta_input`/`tanya_user` rendered as centered italic lines; error badge; collapsed **Thinking** section per assistant message when `msg.thinking` is set; live **Thinking · Ns** panel while `snap.thinking.active` and state is not `AwaitingInput`; collapsible step summary and per-reply elapsed time. Uses an `egui::Panel::bottom` for the input panel + state hint + composer so the transcript dynamically shrinks when a request appears. Composer (multiline, Enter sends, Shift+Enter newline) sends `UserText { speak: true }`, disabled while a confirm modal **or** input request is pending (its hint explains "Jawab input di atas dulu…"; Mic/Stop remains usable so Stop can cancel the request); state hint row and typing-in-progress hints.
- **`activity.rs`** — kind filters, expandable detail per item, error/ok badges, count. **Skills tab** (`skills.rs`): catalog cards + detail (enabled/disabled pill, version, language, source, last used, path, description, params JSON, code view) and a test playground (`RunSkillTest`); it does not create, delete, edit, toggle, or reload skills in 0.2 — the assistant's skill tools, rollback, or filesystem edits + restart handle that. The registry reloads at startup, after skill-tool changes/rollbacks, and on `BackendMsg::ReloadSkills` (no UI control sends it).
- **`diff.rs`** — changes with source, timestamp, unified diff, added/removed counts, Rollback, "rolled back" state. **`memory.rs`** — facts add/delete, notes list/delete, usage cards (requests, prompt tokens, completion tokens, total). **`inbox.rs`** — Inbox items (mark read, clear all) and scheduled jobs (next run, recurrence, prompt, Run now, Delete).
- **`settings.rs`** — draft copy of `Config` with sections in order: **Appearance** (language, orb preset, accent, intensity, window mode, always-on-top, tray behavior: tray enabled, close-to-tray, minimize-to-tray, start-hidden; compact size; window/tray hints note restart), **AI/LLM** (active profile, profile cards with name/base URL/key show-hide/model combo or manual entry/Fetch models status/context window + read-only max-input estimate/max tokens/reasoning effort/temperature/tools/vision, plus tool-iteration limit, history limit, request timeout), **Voice** (TTS enabled, default voice combo from `voice_catalog`, provider info, per-language voice rows, catalog list with status pill and Download button, STT fields, TTS speed/volume, `edge_binary`, collapsible legacy Piper settings, audio devices/VAD/silence/max record/follow-up/barge-in, wake enabled/phrase/model/threshold), **Permissions** (ten categories), **Workspace**, **Skills/Memory/Jobs**, **MCP** (add/remove/edit servers), **Updates** (§12.3), and the footer (Reset to defaults with confirmation, Save note). `normalize()` clamps before save (intensity 0.3–2.0, compact 300–700, unique profile names and active profile, temperature 0–2, max_tokens 1–131 072, context_window ≤ 10 000 000, reasoning effort lowercased/`auto`→empty, tts_speed 0.25–4.0, volume 0–1, update interval 1–720, channel fallback stable, stt_language auto/id/en, vad 0.001–0.5, wake threshold 0–1, max_record 1–120 s, silence 0.1–10 s, etc.); the accent field is previewed/parsed with `theme::parse_hex` and invalid values fall back to the default colour in the theme rather than being rewritten on save. Save writes config to shared state, persists atomically via `Config::save` (on failure the in-memory config was already updated but an error is shown), applies `always_on_top`, sends `SettingsChanged`, and toasts. Reload re-reads `config.toml`, replaces draft + shared config, sends `SettingsChanged`. Skill files are **not** reloaded by `SettingsChanged`; hand-edited skills load at app start.
- **`overlay.rs`** — approval modal (pulsing amber header, category pill, title/detail, Approve/Reject, Enter/Esc when unfocused) and toast stack (newest four, ~5 s lifetime). No voice confirmation is implemented; the overlay resolves via `state::resolve_confirm`. Input/question requests are NOT modal overlays: dashboard renders them in the chat bottom panel and compact mode in the separate `input.rs` window; they resolve via `state::resolve_input`.

The UI never performs I/O for domain data (except reading config through `Shared`, reading the catalog state, and opening `http(s)` links via `xdg-open`) and never writes SQLite directly. Settings is the only place the UI writes a file (`config.toml`, via `Config::save`). Beyond `config.toml`, resolving a confirmation/input request, setting `cancel` for Stop/toggle, and marking an artifact `closed`, the UI mutates no backend state directly; all other mutations go through `BackendMsg`.

---

## 15. Configuration and paths

- `Config` (`src/config.rs`) is a serde struct with `#[serde(default)]` on every section and field; `Config::load` parses `config.toml`, `Config::ensure` creates defaults if missing, `Config::save` writes a temp file + sets mode `0600` + renames. A malformed file is a startup error for the GUI; `selftest` reports it and continues with defaults.
- `AppPaths::discover()` resolves config/data/socket from `XYRION_CONFIG_DIR`, `XYRION_DATA_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`, `HOME`, and `USER`. `ensure_dirs()` creates config, data, models, backups, skills-history, and skills directories. Helpers: `default_stt_model()` (`ggml-small-q5_1.bin`), `default_tts_model()` (`piper/id_ID-news_tts-medium.onnx`), `default_wake_model()` (`ggml-tiny-q5_1.bin`), `piper_voices_dir()` (`models/piper`), plus `db_file`/`log_file`/`backups_dir`/`skills_history_dir`.
- `active_profile()` finds the profile named `llm.active_profile`, falling back to the first profile; if the list is empty, turns fail with "no LLM profile configured". `resolved_api_key()` checks the profile key, then `DEEPSEEK_API_KEY`/`XYRION_API_KEY` for deepseek-named profiles, or `XYRION_API_KEY`/`OPENAI_API_KEY` for others.
- **New in 0.2** — `[ui]`: `tray_enabled`, `close_to_tray`, `minimize_to_tray`, `start_hidden` (all default `true`); `[[llm.profiles]]`: `context_window` (default `0` = unknown), `reasoning_effort` (default `""`, `"auto"` accepted and treated as unset); `[voice]`: `default_voice` (`google:auto`; falls back Edge → Piper; set `piper:id_ID-news_tts-medium` for fully local), `edge_binary` (`edge-tts`), `language_voices` (BTreeMap, empty); `[updates]`: `channel` (`stable`, also `rc`/`beta`/`alpha`/`nightly`), `auto_check` (`true`), `check_interval_hours` (`6`); `[audio]`: `wake_*` are now live (defaults `wake_enabled = true`, `wake_phrase = "hey xiryuu"`, `wake_threshold = 0.5`, `wake_model = ""`), while `follow_up_ms` remains reserved.
- Effective worker clamps: `max_tool_iterations` 1–32, `history_limit` 0–200 (`min(200)`, uses `history_limit + 1` fetch then trims), `request_timeout_s` 5–600, `bash_timeout_s` ≤ 120, `max_output_chars` ≥ 512 for skills/tools, `compact_size` 300–700, `jobs.poll_interval_ms` 100–5000, skill timeout 1–120, `updates.check_interval_hours` 1–720 (Settings normalizes more loosely: `max_tool_iterations` ≤ 64, `history_limit` ≤ 500, `request_timeout_s` ≥ 1; the worker limits are authoritative). `voice.volume` is clamped to 0–1 in Settings and normalized to 0–2 in `voice::speak`; `voice.tts_speed` is 0.25–4.0; `audio.vad_threshold` 0.001–0.5 in Settings (worker/wake clamp 0.001–1.0); `wake_threshold` 0–1.

See README's [Configuration reference](../README.md#configuration-reference) for the full key list and defaults.

---

## 16. CI, releases, and packaging

Workflows live in `.github/workflows/`; packaging in `scripts/package-release.sh`; the full release runbook (tagging, verification, local nightly install) is in [RELEASING.md](RELEASING.md). Both workflows run on `ubuntu-22.04` with Rust stable and the same system build dependencies (clang/cmake/pkg-config, ALSA, Wayland, X11, xkbcommon, fontconfig, freetype).

| Workflow | File | Triggers | What it does |
|---|---|---|---|
| **CI** | `.github/workflows/ci.yml` | `pull_request`, `workflow_dispatch` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -A warnings`, `cargo test --all-targets`; `contents: read`, no releases/uploads. |
| **Release and Nightly** | `.github/workflows/release.yml` | push to `main` or `dev/*`, push of `v*` tags, `workflow_dispatch` | format check, tests, release build, Linux packaging, workflow-artifact upload, GitHub release publish/update. |

Release workflow metadata (`Compute release metadata` step) maps refs to release identity:

| Trigger / ref | Release tag | Version baked into the binary (`XYRION_BUILD_VERSION`) | GitHub release | Notes |
|---|---|---|---|---|
| push to `main` (or dispatch on `main`) | `nightly` | `<Cargo.toml version>-nightly.<GITHUB_RUN_NUMBER>` | title `Xyrion Nightly`, **prerelease**, moving `nightly` tag | Replaces the previous `nightly` release and assets. |
| push to `dev/*` (or dispatch on a dev branch) | — (`publish=false`) | `<Cargo.toml version>-dev.<GITHUB_RUN_NUMBER>` | **no release** | Builds and uploads workflow artifacts only. |
| tag `vX.Y.Z-alpha.N` / `-beta.N` / `-rc.N` | the tag | tag without leading `v` | title `Xyrion <version>`, **prerelease** | Prerelease detection is literal (`-alpha.`, `-beta.`, `-rc.`); a tag like `-nightly.1` would be treated as stable. |
| tag `vX.Y.Z` | the tag | `X.Y.Z` | title `Xyrion X.Y.Z`, stable | Final release. |

Details:

- `XYRION_GIT_SHA` is set from `github.sha` and baked in together with `XYRION_BUILD_VERSION` via `option_env!` (`xyrion::version()`, `xyrion::git_sha()` in `src/lib.rs`); local builds fall back to `Cargo.toml` (`0.2.0`) and empty SHA. `Cargo.toml` is the source of the nightly base version; tag releases trust the tag, so keep `Cargo.toml`, README's version line, and the tag in sync by hand.
- Tests run with `XYRION_BUILD_VERSION`; the release binary is built with both env vars. `scripts/package-release.sh` runs with `XYRION_BUILD_VERSION` and `VERSION` exported and writes to `dist/` (git-ignored): `xyrion-linux-x86_64.tar.gz` (portable `xyrion` + `LICENSE` + `README.md`; the asset the updater downloads), `Xyrion-x86_64.AppImage` (downloaded `appimagetool`, binary + `.desktop` + SVG icon), `xyrion-linux-amd64.deb` (`/usr/bin/xyrion`, desktop entry, icon, docs; version `-`→`~` for correct prerelease ordering; `Depends: libc6 (>= 2.35), libasound2 | libasound2t64, libstdc++6, libgcc-s1`; `Recommends: wireplumber | pipewire-pulse, piper-tts, ffmpeg, wl-clipboard`), and `SHA256SUMS` over the three files.
- `actions/upload-artifact` stores `dist/*` as workflow artifact `xyrion-linux-<build_version>` (`if-no-files-found: error`). Packaging on Ubuntu 22.04 means glibc ≥ 2.35; the packages contain no Whisper/Piper models (install via `install.sh` or in-app voice downloads).
- Publish (only when `publish=true`): `nightly` deletes and recreates the `nightly` prerelease at `GITHUB_SHA` (moving tag, `--cleanup-tag`); other tags upload assets with `--clobber` and edit title/notes/prerelease if the release exists, otherwise `gh release create ... --target "$GITHUB_SHA"`. Notes list the attached assets and commit. Concurrency group `release-${{ github.ref }}` with `cancel-in-progress: false`.

---

## 17. Testing and selftest

- **`cargo test`**: 61 test functions across the tree, 58 run by default and 3 ignored (two network/MCP end-to-end tests in `src/backend/tests.rs` and `tests/voice_e2e.rs`). Breakdown: `src/backend/tests.rs` 20 (2 ignored) — offline helpers plus end-to-end worker tests against a local mock OpenAI-compatible HTTP server (structured answers/artifacts/thinking/`tampilkan`, reasoning parsing, history trimming, skill lifecycle, jobs, file tools, web fallback, `minta_input` multi-field + password redaction, `tanya_user` answers + cancel, parsing/validation/redaction unit checks); `src/voice.rs` 24 (20 helper tests incl. Google chunk split/language/URL/voice resolution/catalog + 4 v0.2 wake/sanitizer/VAD tests); `src/backend/models.rs` 3 (URL candidates, flexible metadata/known fallback, malformed payloads); `src/backend/update.rs` 4 (channel selection, nightly version/SHA rules, tag/checksum parsing, drafts/missing assets); `src/backend/tools/fs.rs` 1 (bash sensitive-path guard allows `~/.config/xyrion/skills` but blocks config/`..`/other sensitive paths); `src/ui/input.rs` 2 (form validation/number; question single/multi/custom validation); `src/ui/artifacts.rs` 3 (2×2 non-overlap placement, compact-orb avoidance, seed variety); `src/ui/tray.rs` 1 (PNG→ARGB pixmaps); `tests/core.rs` 2 (config round-trip + 0600 permissions; SQLite CRUD); `tests/voice_e2e.rs` 1 ignored (real Piper → Whisper round-trip; run with `cargo test --test voice_e2e -- --ignored --nocapture`, needs installed Piper/voice/Whisper model). There is no dedicated SSE-frame unit test: the mock server answers with plain JSON, so worker end-to-end tests exercise `chat_stream`'s JSON branch (and non-stream fallback), while `selftest` checks the stream request bodies and non-stream response/reasoning parsing.
- **`xyrion selftest`** (`src/selftest.rs` → `backend::selftest` → `backend/checks.rs`): offline, no API key, no network. Prints `Xyrion <Cargo version> selftest`, config/data dirs, one `PASS <area>: <evidence>` line per check, optional `SKIP`/`WARN` for MCP binaries, and `All checks passed.` then exits 0; on failure prints `FAIL <reason>` and exits 1 (`selftest failed: ...` on stderr). Checks:
   1. config load (defaults if file missing/invalid; never creates `config.toml`; prints `PASS config: default (... belum ada; tidak dibuat)` or the path when present);
   2. directories;
   3. database open + `list_facts`/`list_jobs`/`usage_totals`;
   4. built-in materialization + registry load for `time`, `waktu_salat`, `cuaca`, `dadu`;
   5. run `time` (Python) with `{}`;
   6. run `dadu` (Rhai) with `{}` (output contains "dadu") and `{"sisi":20}` (output contains "20");
   7. prompt assembly: skills-first policy, all four catalog lines, `skill_<slug>`, `ingat`/`buat_skill`/`update_skill`, background-mode note;
   8. sensitive-path guard + bash hard blocks (a couple dozen blocked cases plus safe commands that must pass);
   9. file diff + backup + rollback in a temp dir;
   10. skill lifecycle create v1 → run → backup → update v2 → rollback v1 → rollback delete in a temp dir;
   11. skill environment isolation (a temp bash skill sees only `PATH`/`HOME`/`LANG`/`TMPDIR` plus shell internals; no parent secret leaks);
   12. LLM request/response sanity: endpoint URL handling, request body (tools, `tool_choice=auto`, `supports_tools=false`, `reasoning_effort` only when configured), streaming body (`stream: true` + `stream_options.include_usage`, retry variant), parsing content/tool_calls/usage and non-stream `reasoning_content`, tool-message format, `parse_final_answer` structured + plain fallback, `trim_history_msgs` (unknown window keeps history, tiny window drops it), fact-array parser, and the built-in tool list including `tampilkan`, `minta_input`, `tanya_user`;
   13. MCP binary discovery for enabled servers: `PASS` when resolvable, `SKIP` + `WARN` when missing (optional), `PASS` when none are enabled.

   `selftest` touches the real config/data dirs (it materializes missing built-in files and opens/creates `xyrion.db`); destructive checks use temp directories. It does not test audio devices, Piper/edge-tts, network access, or a live LLM.

---

## 18. Extension points and current limitations

**Add a built-in skill:** create `skills/<slug>/{manifest.json,run.*}`, add a `BuiltinSkill` entry in `src/backend/builtin_skills.rs`, rebuild. It materializes on startup/selftest. (Alternative without rebuilding: drop a skill under `~/.config/xyrion/skills/<slug>/`; it is loaded at startup.)

**Add a tool:** define the schema in `tools::builtin_tool_defs()`, add the name to `is_builtin_name`, add a dispatch arm in `Worker::execute_tool`, implement `tool_*` (usually in a submodule), call `require_permission` with the right category, log to Activity, and return `ToolOutcome`. Add the prompt guidance in `prompt.rs` if the model needs it. Tools that need UI state should push into `SharedState` like `tampilkan` does with artifacts.

**Add an MCP server:** add a `[[mcp.servers]]` block (Settings or config). Tools are discovered lazily; names map via `map_tool_name`; allowlist upstream names.

**Add an LLM provider:** add an `[[llm.profiles]]` entry with an OpenAI-compatible `base_url`; set `supports_tools=false` for models without function calling, `vision=true` for image support, and `context_window`/`max_tokens` for budget trimming. Reasoning models work automatically when they emit `reasoning_content`/`reasoning`; `reasoning_effort` is optional.

**Add a voice provider:** extend `ResolvedVoice`/`resolve_voice` and `speak_inner` in `voice.rs`; add catalog entries (`PIPER_CATALOG`, `EDGE_VOICES`, or `GOOGLE_VOICES`), a download path if needed, and Settings status handling. `google:<auto|lang>`, `piper:<name>` and `edge:<name>` are the current conventions; see `speak_google_with_fallback` for the streaming/chunked pattern and `try_piper_fallback` for shared fallback.

**Known limitations in 0.2.0:**

- **Updates need write access to the executable's directory.** Self-update replaces `current_exe()` next to the running binary, so it works for `~/.local/bin/xyrion` and user-owned tarball extractions, but not for a system `.deb` (`/usr/bin/xyrion`), a read-only location, or an AppImage (replace manually). The updater is Linux/x86_64 tarball-only; it uses unauthenticated GitHub API calls (rate limits apply). The `nightly` release is a moving tag: besides the embedded nightly version, selection compares `target_commitish` with the baked git SHA, so a rebuild at the same version still counts as an update.
- **Edge TTS is online.** `edge:*` voices send the spoken text to Microsoft and require `edge-tts` plus `ffmpeg`; without them those voices fail with install hints. Piper voices stay local but require the Piper binary and a matching `.onnx`/`.onnx.json`; voice catalog download URLs point at Hugging Face (network required).
- **Wake accuracy and cost.** The wake path is VAD-gated Whisper tiny + fuzzy phrase matching (not openWakeWord/Porcupine): it can miss quiet/far speech or false-positive on similar-sounding phrases, adds idle CPU wake-ups and ~1–2 s class latency on modest CPUs, and only listens while Idle (it does not drive the orb level). Without `ggml-tiny-q5_1.bin` it falls back to the STT model (slower) or stays off until a model is available.
- **`audio.follow_up_ms` is reserved** and has no effect; only a single listening window is implemented. No wake follow-up conversation.
- **Thinking is not persisted.** Reasoning/thinking text is streamed live and kept on the in-memory `ChatMessage`; restored sessions show only the saved `display` replies. Non-reasoning models show no thinking panel. Streaming covers reasoning and tool-call deltas, **not** incremental final answers or incremental TTS: the final JSON answer arrives whole, then `speech` is spoken and `display` shown.
- **Structured output is prompt-enforced, not schema-enforced.** The model is asked for JSON; `parse_final_answer` falls back to raw text (`display = raw`, sanitized `speech`, `lang=""`, `show=false`) when it disobeys. `show` and `tampilkan` artifacts live in memory only (last 50; gone after restart); background turns ignore `show`, and `tampilkan` is not hard-blocked in background (the prompt tells the model not to call it). `minta_input`/`tanya_user` ARE hard-refused in background turns.
- **Input requests & comments:** the dashboard Q&A summary is an in-memory `ChatRole::System` message (not persisted to SQLite; reloading a session omits it, while the AI's later assistant answer remains); the answers themselves are in the LLM tool result only. Secrets typed into `minta_input` pass through the configured LLM provider as part of that tool result (the prompt tells the model never to repeat them in replies/speech; password fields are masked in UI/summaries/Activity/logs). If the compact-mode input window is open and the app is quit, the turn is lost with the process. Google Translate TTS is an unofficial public endpoint (no API key, no SLA) and can rate-limit/refuse; Edge TTS is likewise unofficial. Both fail over to the next provider, and `default_voice = "piper:id_ID-news_tts-medium"` keeps speech fully local.
- **Model fetch is best-effort and session-only.** Providers vary widely in `/models` metadata; missing fields are filled only for the four known models, and the fetched catalog is not persisted. The settings UI stores a single `context_window` per profile, and `last_prompt_tokens` is tracked but not rendered by any panel yet.
- **Tray/window behavior depends on the desktop.** Tray requires a StatusNotifierItem host (e.g. a panel/waybar tray module); without one, `tray_enabled` falls back to a normal window, `start_hidden` is ignored, and close/minimize behave normally. On Wayland, hiding/showing toplevels is impossible through winit, so when the tray is enabled and `DISPLAY` (XWayland) is available Xyrion runs its window on X11 (and restores `WAYLAND_DISPLAY` for helpers); on a pure Wayland session without `DISPLAY`, `hide_supported` is false: the window opens normally, `start_hidden` is skipped, close/minimize act normally, while the tray icon/wake/trigger still work and can focus the window. `tray_enabled` and `start_hidden` are read at launch and need a restart to change; `close_to_tray`/`minimize_to_tray` apply live after Save, and `window_mode`/`compact_size` apply at launch or on the next compact/dashboard toggle.
- **Artifacts/tray on other compositors**: the tray uses `ksni`; X11 tray support depends on the StatusNotifier host, and artifact viewports plus always-on-top are Wayland-first. Artifact random placement is niri-specific (`NIRI_SOCKET` + `niri msg`); elsewhere artifact windows are fixed-size (so niri-like compositors float them) and use the compositor's default placement, which may overlap. On a 1536×864 logical desktop only four 700×420 windows fit; additional artifacts fall back to the least-overlapping position.
- **No voice confirmation** for approvals (UI modal only; typed/said "ya"/"tidak" is a normal message); background jobs fail confirm-required tool calls instead of prompting.
- **No desktop notifications** (`notify-send` is not called); notifications are in-app toasts + Inbox.
- **Diff/rollback list is in-memory** for the running session; backups/history persist on disk. Older sessions remain in SQLite with no conversation browser/search.
- **No onboarding wizard or config export/import**; model setup is via `install.sh`/manual download, in-app voice downloads (Piper) or the fetched model list.
- **No in-UI skill editor, enable/disable toggle, or reload button**: hand-edited skill files load at app start; assistant-driven create/update and rollback take effect immediately. The `ReloadSkills` message exists in the backend but no UI control sends it.
- **`screenshot` requires Wayland + `grim`** (with a vision-enabled profile); browser automation requires `bladebro`; `web_crawl` requires `donsetch`.
- **`bash` is not a sandbox**; Python/Bash skills are not sandboxed (Rhai is). The bash guard is token-based and best-effort.
- **Linux only (x86_64)**; X11 support is best-effort, while `grim`/`wl-clipboard` features are Wayland-only. `python3`, `bash`, and a system `tar`/gzip stack are required for skills/packaging; `edge-tts` additionally needs `ffmpeg`.

---

## 19. Source map

| Concern | Files |
|---|---|
| CLI, paths, config | `src/main.rs`, `src/config.rs`, `src/lib.rs` (version/git SHA) |
| IPC | `src/ipc.rs`, `src/state.rs` (`BackendMsg`) |
| Shared state / message types | `src/state.rs` (`SharedState`, `ThinkingState`, `ModelEntry`, `VoiceOption`, `Artifact`, `InputRequest`/`InputAnswers`/`InputResponse`, `UpdateState`) |
| Backend core / turn loop | `src/backend/mod.rs`, `worker.rs`, `llm.rs` (`chat_stream`, `parse_response`, `build_request_body`), `prompt.rs` |
| Structured answers / wake / update helpers | `worker.rs` (`run_turn`, `parse_final_answer`, `trim_history_msgs`, `artifact_title`), `backend/models.rs`, `backend/update.rs` |
| Tools | `src/backend/tools/{mod,bash,fs,input,web,system,jobs,skills_tools}.rs` (`system.rs` includes `tampilkan`; `input.rs` has `minta_input`/`tanya_user`, validation, redaction, chat summaries) |
| Skills | `src/backend/skills.rs`, `builtin_skills.rs`, `diff.rs`, `skills/*` |
| MCP | `src/backend/mcp.rs`, `proc.rs` |
| Voice / wake / catalog | `src/voice.rs` (Google Translate streaming + Edge + Piper fallback chain), `src/config.rs` (`VoiceConfig`, `AudioConfig`, `AppPaths`) |
| Persistence | `src/db.rs`, `src/config.rs` (`AppPaths`) |
| UI shell / tray / artifacts / markdown / input | `src/ui/mod.rs`, `icon.rs`, `tray.rs`, `artifacts.rs`, `input.rs`, `markdown.rs`, `chat.rs`, `settings.rs` |
| Orb / theme / widgets / tabs | `src/ui/{orb.rs,orb.wgsl,theme.rs,widgets.rs,compact.rs,dashboard.rs,activity.rs,skills.rs,diff.rs,memory.rs,inbox.rs,overlay.rs}`, `src/i18n.rs` |
| Offline checks | `src/selftest.rs`, `src/backend/checks.rs` |
| Tests | `tests/core.rs`, `tests/voice_e2e.rs`, `src/backend/tests.rs`, unit tests in `voice.rs`, `tools/fs.rs`, `ui/{input,artifacts,tray}.rs`, `models.rs`, `update.rs` |
| CI / release / packaging | `.github/workflows/{ci,release}.yml`, `scripts/package-release.sh`, `packaging/*.desktop`, `assets/xyrion.png`, `assets/xyrion-tray.png`, `assets/icons/xyrion-{16..512}.png` |
| Docs | `README.md`, `docs/architecture.md`, `docs/RELEASING.md`, `install.sh` |
