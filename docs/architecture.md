# Xyrion architecture

This document describes how Xyrion 0.1.0 is put together: processes and threads, the turn loop, the state machine, the skill lifecycle, the MCP client, storage, and the UI. It is the deeper companion to [README → Architecture](../README.md#architecture); when this document and the code disagree, the code under `src/` is authoritative.

---

## 1. Shape of the system

Xyrion is one native binary (`xyrion`) with two roles:

- **CLI client** (`trigger`, `toggle`, `ask`, `stop`, `selftest`, `--help`, `--version`) — talks to a running instance over a Unix socket, or runs offline checks.
- **Desktop GUI + backend** (no arguments) — an `eframe`/`egui`/`wgpu` window on the main thread plus a worker thread that owns the database, skills, MCP connections, LLM calls, tools, and background jobs.

Everything is compiled into a single crate. The library crate (`src/lib.rs`) exposes `backend`, `config`, `db`, `i18n`, `ipc`, `selftest`, `state`, `ui`, and `voice`; `src/main.rs` is a thin dispatcher. The four built-in skills are embedded with `include_str!` from `skills/` at compile time; the desktop files and icon are plain files copied by `install.sh`.

```
┌────────────────────────────── GUI process (xyrion) ──────────────────────────────┐
│                                                                                  │
│  main thread (eframe/winit/wgpu)      xyrion-backend thread        xyrion-ipc    │
│  ┌────────────────────────────┐       ┌──────────────────────┐     ┌──────────┐  │
│  │ orb + dashboard            │       │ turn loop            │     │ Unix     │  │
│  │ compact ⇄ dashboard        │◄─────►│ tools / skills       │◄───►│ socket   │  │
│  │ settings draft · modals    │ Shared│ LLM client           │     │ commands │  │
│  └────────────────────────────┘ State └──────────┬───────────┘     └──────────┘  │
│          ▲                              │         │                              │
│          │ repaint (egui::Context)      │         ├─ xyrion-record / -stt / -tts  │
│          └──────────────────────────────┘         ├─ xyrion-llm / -memory / -task │
│                                                   ├─ xyrion-confirm + -reaper     │
│                                                   └─ MCP child processes (stdio)  │
│                                                      python3 / bash / piper / grim │
└──────────────────────────────────────────────────────────────────────────────────┘
```

Design principles visible in the code:

1. **Local-first audio.** Recording, Whisper transcription, and Piper synthesis happen in-process or in local subprocesses; the LLM only ever receives text (plus a screenshot when vision is enabled and requested).
2. **One writer per concern.** The worker thread is the only owner of the SQLite connection, skill registry, MCP manager, and turn state. The UI only reads snapshots through `Shared` and sends `BackendMsg`s.
3. **Visible steps.** Every LLM call, tool call, skill run, file change, job, and memory update appends an `ActivityItem`; file and skill changes also produce `DiffEntry`s.
4. **Skills-first.** The system prompt carries the full enabled-skill catalogue and a decision policy on every LLM round.
5. **Explicit permissions.** Tools check `config.permissions` before acting; `confirm` pauses on a UI modal; sensitive paths and catastrophic bash commands are blocked independently of the mode.
6. **No hidden side effects from background work.** Job turns run without TTS, without chat/state changes, and without the ability to prompt for approval.

---

## 2. Threads and synchronization

| Thread / process | Where | What it does |
|---|---|---|
| `main` | `src/main.rs`, `src/ui/mod.rs` | Runs `eframe::run_native`; paints the orb/dashboard; reads a snapshot of `SharedState`; sends `BackendMsg`; resolves confirm modals; handles window resize/drag. |
| `xyrion-backend` | `src/backend/worker.rs` | Owns `Database`, `SkillRegistry`, `McpManager`, the session id, and all turn state. Processes `BackendMsg` one at a time; polls due jobs while idle (`jobs.poll_interval_ms`); shuts down MCP on exit. |
| `xyrion-ipc` | `src/ipc.rs` | Binds `$XDG_RUNTIME_DIR/xyrion.sock` (chmod `0600`), accepts one newline command per connection, replies `listening` / `stopped` / `queued` / `pong` / `error: ...`. |
| `xyrion-record` | worker | Calls `voice::record_utterance` so recording can be cancelled while the worker waits. |
| `xyrion-stt` | worker | Calls `voice::transcribe` (Whisper context is cached per model path). |
| `xyrion-llm` | worker | One `llm::chat_completion` request (blocking `reqwest`) so Stop/barge-in stays responsive while waiting. |
| `xyrion-tts` | worker | Calls `voice::speak` (Piper subprocess + playback); supports cancellation mid-synthesis/playback. |
| `xyrion-task` | worker | Generic blocking work (`run_interruptible`), e.g. pure helpers. |
| `xyrion-memory` | worker | Detached post-turn memory extraction; opens its own SQLite connection and makes its own LLM call. |
| `xyrion-confirm` | `tools/mod.rs` | Calls `state::ask_confirm` (blocks on a channel); the worker waits on the result while still pumping control messages. |
| `xyrion-stdin` / `-stdout` / `-stderr` / `-reaper` | `proc.rs` | Child-process I/O pumps and timeout/cancel watchdog that kills the process group (`process_group(0)` + `kill -KILL -- -pgid`). |
| MCP reader threads | `mcp.rs` | Per connected server: read JSON-RPC lines, route responses by id to pending channels, drain stderr into a bounded tail. |
| Child processes | various | `python3`/`bash` skill runners, `bash -c` commands, `piper`, `grim`, `pactl`, `playerctl`, `wl-copy`/`wl-paste`, `xdg-open`/`gtk-launch`, MCP servers (`donsetch mcp`, `bladebro mcp`, custom). |

### Shared state

`Shared = Arc<Mutex<SharedState>>` (`src/state.rs`). `SharedState` holds the config snapshot, current `AssistantState` + status string, orb audio `level` (0..=1), conversation (`ChatMessage`), `activity` (bounded to 400 entries), `skills`, `diffs` (bounded to 120), `facts`, `notes`, `inbox`, `jobs`, the pending `confirm` request + waiter map, `toasts` (bounded to 8), usage totals, `cancel: Arc<AtomicBool>`, `active_session`, and an optional `egui::Context` used for repaints.

- `with_shared(&shared, |s| ...)` runs a closure under the lock and calls `ctx.request_repaint()` if a context is registered.
- The UI clones a `Snapshot` once per frame under the lock and renders without holding it.
- The worker does **not** hold the lock while calling the network, running subprocesses, or waiting for the user; it takes short locks to read config / update state.
- `cancel` is the single cancellation flag: `Stop`, a barge-in trigger/ask, shutdown, and timeouts set it. The worker resets it to `false` at the start of each new turn; recording, STT, LLM waits, TTS, skill runs, and bash checks poll it. `voice::speak`/`record_utterance` never clear it.

### Message channel

`BackendMsg` (`state.rs`): `UserText { text, speak }`, `StartListening`, `Stop`, `Confirm { id, approved }`, `SettingsChanged`, `ReloadSkills`, `RunSkillTest { slug, args_json }`, `DeleteFact(i64)`, `AddFact(String)`, `DeleteNote(i64)`, `DeleteJob(i64)`, `MarkInboxRead(i64)`, `ClearInbox`, `RollbackDiff(u64)`, `NewSession`, `RunJob(i64)`, `Shutdown`. The UI and IPC thread share the `BackendTx` sender.

### Control pumping and barge-in

While waiting on a helper thread (`wait_result`) or on a confirmation, the worker polls the control channel every 40 ms (`pump_control(barge_in)`):

- `Stop` → set `cancel`, mark the UI stopped, return "abort".
- `Shutdown` → set `cancel` + `shutdown`.
- `Confirm { .. }` → resolve the pending modal.
- `StartListening` / `UserText` **when `barge_in` is true** → set `cancel`, push the message back into a `pending` queue, and abort the current wait. This is what cuts TTS and starts the new request; the queued message is handled as soon as the current handler unwinds.
- Any other message → queued in `pending` for later.

`barge_in` is passed as `true` during TTS playback when `audio.barge_in` is enabled and `false` during recording/STT/LLM waits (`wait_result(..., false)`). With `barge_in = false`, a trigger/ask received during speech is queued and handled after the speech ends; `Stop` still cancels immediately.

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

### 3.1 Voice turn (push-to-talk)

```
niri keybind ──> xyrion trigger ──socket──> ipc::dispatch("trigger")
                                               └─ tx.send(StartListening); reply "listening"

worker: handle_msg(StartListening) → handle_start_listening()
  cancel=false; state=Listening "Mendengarkan..."; Activity(kind=Wake)
  spawn xyrion-record → voice::record_utterance(shared, paths, audio)
      cpal input stream → mono 16 kHz f32; RMS drives shared.level (×6 clamp)
      stops: speech detected + silence_ms | max_record_ms | ~10 s no speech
             | cancel; trims leading/trailing near-silence
  if empty or < 0.15 s: Activity STT "(tidak ada suara terdeteksi)"; state=Idle
  state=Thinking "Mentranskripsi..."; spawn xyrion-stt → voice::transcribe(...)
      whisper-rs; context cached per model path; language auto/id/en; initial prompt
  if empty: Activity STT "(tidak ada suara terdeteksi)"; state=Idle
  Activity STT (transcript); Activity STT detail
  → handle_user_text(transcript, speak=true)
```

### 3.2 Text turn

`Chat` composer (Enter) or `xyrion ask "<text>"` → `BackendMsg::UserText { text, speak: true }` → `handle_user_text`:

1. `cancel=false`, state `Thinking "Berpikir..."`, append user message to `conversation` + insert into `messages` (SQLite).
2. `run_turn(text, TurnMode::User)` (below).
3. Append the assistant reply to `conversation` + `messages`.
4. If `speak && voice.enabled` → `speak_reply(reply)`:
   - state `Speaking "Berbicara..."`, Activity `Tts`;
   - spawn `xyrion-tts` → `voice::speak` (Piper subprocess → temp WAV → cpal playback, or `pw-play`/`paplay`/`aplay` fallback);
   - wait with barge-in per `audio.barge_in`; on error: Activity `Error` + toast; on cancel/barge-in: return quietly.
5. `maybe_extract_memory(text, reply)` if `memory.enabled && auto_extract` → detached `xyrion-memory` (no blocking).
6. If not cancelled/shutdown → state `Idle "Siap"`.

Chat messages are only written for user turns and final replies; background job turns do not touch chat or `messages`.

### 3.3 LLM + tool loop (`run_turn`)

For up to `llm.max_tool_iterations` (clamped 1–32; default 12):

1. Refresh MCP tools (`mcp.llm_tools(cfg.mcp)` — lazily connects servers on first use), build built-in + dynamic skill tool definitions (`tools::build_tool_defs`), and compute the active profile.
2. Snapshot `skills`, `facts`, `inbox` from `SharedState`; build the system prompt with `prompt::build_system_prompt(cfg, skills, facts, inbox, background)`.
3. Assemble messages: `[system, history..., user, turn_msgs...]`. History comes from `db.recent_messages(session_id, history_limit + 1)` (the just-inserted user message is de-duplicated); only `user`/`assistant` rows are included.
4. `llm::chat_completion(profile, timeout, messages, tools)` on `xyrion-llm`; wait (no barge-in during the request, Stop/cancel still abort).
5. On success: log `Activity(kind=Llm)` with model, prompt/completion tokens, finish reason, tool-call names, and steps so far; record usage in SQLite and refresh totals.
6. If the response has no tool calls: trim content (empty → `(no reply)`), cap step list to 24 names, return `TurnOutcome { text, steps }`.
7. Otherwise: push the assistant message (with normalized `tool_calls`; missing ids get `call_<uuid>`, empty arguments become `{}`), then execute each call in order:
   - parse `function.arguments` as JSON (invalid → tool error message sent back to the model);
   - set state `Executing "Menjalankan <tool>..."` (user turns only);
   - `execute_tool(name, args)` → dispatch + permissions + implementation;
   - if `screenshot` succeeded and the profile has `vision`: base64-encode the PNG and queue a user image message; otherwise explain that vision is unavailable;
   - append a `tool` message with the result; log `Activity` with tool name, args, result (bounded), and summary;
   - check cancel/shutdown after each call.
8. Append any queued vision image messages after all tool results of the round, then loop.

If the iteration cap is reached: `TurnError::Failed` ("Batas iterasi tool ..."). Errors are handled by `finish_turn_error`: a chat message flagged `error`, Activity `Error`, toast, state `Idle`; cancellations use `mark_stopped` (`Idle "Dihentikan"`).

`llm::chat_completion` posts to `<base_url>/chat/completions` (trailing-slash and already-suffixed URLs tolerated) with `model`, `messages`, `temperature`, `max_tokens`, and — when `supports_tools` — `tools` plus `tool_choice: "auto"`. There is no streaming. Responses are parsed for content (string or content-part array), `tool_calls`, `usage`, `model`, and `finish_reason`.

### 3.4 Background turn (job routine)

`poll_jobs()` → for each due job (`kind == "routine"`): set `background = true`, call `run_turn(prompt, TurnMode::Background)`, reset `background = false`.

In background mode:

- `set_state` only updates `status` (the orb stays Idle; no Listening/Thinking/Speaking).
- No chat messages, no SQLite `messages`, no TTS, no memory extraction.
- `require_permission` returns an error for `Confirm` categories instead of prompting; `require_skill_manage` similarly refuses when a confirmation would be needed (it still allows auto skill changes when `skill_manage = auto` and the relevant auto flag is true).
- The system prompt includes a "Mode job latar" section: no user at the screen, no voice, answer concisely, do not ask for confirmation.

The outcome becomes an Inbox item (`Rutinitas[: <short prompt>]` title, answer body) or a failure item (`Job gagal: ...`); Activity `Job`/`Error` and a toast are added. Then the job is rescheduled (`next_occurrence`) or deleted (one-shot).

---

## 4. Assistant state machine

`AssistantState` (`src/state.rs`) maps to shader ids 0–8 and theme colours:

| State | id | Triggered by | Typical next |
|---|---|---|---|
| `Booting` | 0 | Initial `SharedState` value before the worker starts | `Idle` after startup; `Error` if the DB/backend cannot start |
| `Idle` | 1 | Startup complete; turn end; Stop; errors handled | `Listening` (trigger/Mic), `AwaitingConfirm` |
| `Listening` | 2 | `StartListening` / `trigger` / `toggle` / Mic | `Thinking` (STT), or `Idle` on silence/error/cancel |
| `Thinking` | 3 | STT in progress (`Mentranskripsi...`), LLM call (`Berpikir...`), next loop round | `Executing` (tool call), `Speaking` (reply), `Idle`, `Error` |
| `Executing` | 4 | A tool call is running | `Thinking` (next round), `AwaitingConfirm`, `Idle`/`Error` |
| `Speaking` | 5 | `speak_reply` while `voice.enabled` | `Idle` when playback ends; barge-in/Stop → `Idle` or `Listening` |
| `AwaitingConfirm` | 6 | `state::ask_confirm` sets it when a Confirm-mode tool asks | `Executing` on approve; `Thinking`/`Idle` after deny; cancel → `Idle` |
| `Error` | 7 | Fatal backend startup failure (`Worker::new` fails / thread spawn fails), or explicit error state setters | `Idle` (via IPC `toggle` treats Error/Offline as idle) |
| `Offline` | 8 | Defined in the enum, orb shader/theme, and IPC `toggle`; **not set by the current backend** | — |

Notes:

- LLM/network errors are **not** an `Error` state transition: the worker adds a failed chat entry, Activity error, and toast, then returns to `Idle`. `Error` is reserved for backend-level failure (e.g. DB could not be opened; in that case the app falls back to an in-memory DB if possible and warns).
- `AwaitingConfirm` is set from the helper thread (`ask_confirm`); on approval the worker restores `Executing` only if the state is still `AwaitingConfirm`. On denial, the error is returned to the model and the next loop iteration sets `Thinking` (or the turn ends at `Idle`).
- Background turns never change the orb state; they update the status line only.
- The compact view shows state hints/status; the orb shader receives `(time, state_id, preset, level, intensity, accent)` and reacts to `level` (mic RMS while listening, playback amplitude while speaking).

---

## 5. System prompt assembly

`prompt::build_system_prompt` (`src/backend/prompt.rs`) is called for every LLM round (not cached), so changes to skills, facts, Inbox, or time are visible immediately. Section order:

1. **Persona** — "Kamu adalah Xyrion, asisten desktop Linux lokal (local-first) bergaya Jarvis…" with honesty/directness instructions.
2. **Waktu** — local RFC3339 timestamp, Indonesian date, `HH:MM:SS`, timezone abbreviation.
3. **KEBIJAKAN SKILLS-FIRST (WAJIB)** — the four-step decision order and "belajar sekali, pakai selamanya".
4. **KATALOG SKILL (<n> enabled)** — one line per enabled skill, sorted by slug:
   ``- `slug` (v<version>, <lang>, <source>): <description> | params: `<compact JSON>` ``
   Description truncated to 260 chars; compact params JSON truncated to 420 chars. Empty catalogue gets a short Indonesian note.
5. **Tool & rules** — file tools vs bash, web/MCP trust boundary, skill tools contract and Rhai host functions, system tools, memory tools, job tools (reminders vs routines), screenshot/vision note (depends on the active profile's `vision` flag), permissions note, retry guidance.
6. **Memori tentang user** — up to `memory.max_prompt_facts` (50) most recent facts (300 chars each), or "(belum ada fakta tersimpan)", plus guidance to use `ingat`/`lupa` and never store secrets. Omitted when `memory.enabled = false`.
7. **Inbox terbaru** — up to 6 most recent inbox items (title 80, body 180 chars) with read/new state; omitted when empty. Tells the model to summarize them when asked "ada kabar apa?".
8. **Gaya jawaban** — 1–4 short speakable sentences; details go to files/UI; don't expose internal reasoning.
9. **Bahasa** — reply in the user's language, default Indonesian.
10. **Mode job latar** — appended for background turns only.

Memory extraction uses a separate prompt (`memory_extraction_messages`): a system message asking for a JSON array of up to five durable user facts (no secrets, no transient details, in the user's language) plus the existing facts and the last exchange.

---

## 6. Tools, permissions, and guards

### 6.1 Tool inventory

Built-in tool names (`tools/mod.rs`): `bash`, `baca_file`, `tulis_file`, `edit_file`, `web_search`, `web_fetch`, `web_crawl`, `screenshot`, `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa`, `buat_job`, `daftar_job`, `hapus_job`, `buat_skill`, `update_skill`, `test_skill`. Dynamic tools: one `skill_<slug>` per enabled skill. MCP tools are merged in: `donsetch` keeps upstream names (`web_search`, `web_fetch`, `web_crawl`, plus allowlisted extras), `bladebro` maps to `browser_*`, other servers to `<server>_<tool>`. Built-in names always win collisions; duplicate MCP names are skipped.

Schemas for built-ins are static JSON Schema objects in `builtin_tool_defs()`; `skill_<slug>` uses the manifest's `params`; MCP tools use the server's `inputSchema` with descriptions capped at 500 chars.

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
| `system` | `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa` | auto |
| `jobs` | `buat_job`, `daftar_job`, `hapus_job` | auto |

- Unknown categories default to `Confirm` (fail-safe).
- `Block` returns an error to the model and shows a toast; no side effect.
- `Confirm` in a background turn returns an error instead of prompting.
- `skill_manage` in `Auto` mode still requires the matching `skills.auto_create`/`auto_update` flag to be true; otherwise it falls back to a confirmation (and background turns refuse).
- Note: `catatan`/`ingat`/`lupa` write to SQLite but are categorized under `system` (default Auto); deleting facts/notes from the UI does not go through permissions.

### 6.3 Sensitive paths and bash hard blocks

`tools::fs` resolves paths against `workspace.root` (default `~`), expands `~`, and normalizes with `normalize_path` (canonicalizes the nearest existing ancestor to defeat symlink/`..` tricks). `path_hits_sensitive` compares against `sensitive_bases` (each configured path, `~`-expanded, plus `workspace.root`-relative variants). `command_touches_sensitive` does a conservative scan of a bash command for sensitive path strings and `~`/`$HOME` forms.

#### Bash hard blocks (`bash::check_command`)

`check_command` splits the command into simple-command segments (`;`, `&`, `|`) and analyses each segment; `bash -c "…"` / `sh -c "…"` inner strings are re-checked recursively to depth 3. A command is rejected if any of these holds:

- it contains the fork-bomb pattern (`:(){`) or `mkfs`;
- it touches a configured sensitive path (conservative scan for the expanded path and `~`/`$HOME` forms);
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
- `args` must be an object (else `{}`); serialized to JSON for stdin.
- `max_out = max_output_chars.max(512)`.
- **Python**: `python3 <entry_path>` with `cwd = skill.dir`, `EnvMode::Minimal` (env cleared to `PATH`, `HOME`, `LANG`, `TMPDIR`), stdin JSON, timeout, output cap `max_out * 4 + 8192` (truncated to `max_out` for the result).
- **Bash**: `bash <entry_path>` with the same cwd/env/stdin/timeout.
- **Rhai**: in-process engine (below); no subprocess.
- Success: exit code 0 → `SkillOutcome { ok: true, output: stdout trimmed (truncated), ... }`. Non-zero exit → error text combines stderr and stdout (with exit code), so the model can fix the script. Timeout → error naming the timeout, with partial stdout/stderr; cancel → "Skill dibatalkan oleh pengguna."; spawn failure → error.

`SkillOutcome` carries `ok`, `output`, `stdout`, `stderr`, `exit_code`, `timed_out`, `cancelled`, `duration_ms`.

### 7.4 Rhai sandbox

`build_rhai_engine`:

- `Engine::new()` (no OS/file/process APIs), `eval`/`import`/`export` symbols disabled;
- `max_operations = timeout_s * 250_000` (min 1 s, capped 30 000 000), `max_call_levels(64)`, `max_string_size(2_000_000)`, `max_array_size(20_000)`, `max_map_size(5_000)`;
- `on_progress` checks cancellation and a wall-clock deadline every few operations (returns an error to abort);
- `on_print` captures output into a bounded buffer (200 000 chars) instead of stdout;
- host functions: `now() -> String` (`YYYY-MM-DD HH:MM:SS` local), `http_get(url) -> String`, `http_post_json(url, body_json) -> String`, `json_parse(s) -> Dynamic`, `random_int(min, max) -> i64` (inclusive). HTTP helpers accept only `http://`/`https://` URLs, reject whitespace, and return error strings on failure; response bodies are trimmed and capped at 400 000 chars.
- Result: `fn run(args)` is called with a `Map` converted from the JSON args (JSON ints → i64, floats → f64, strings, bools, arrays, maps, null → unit). Return handling: unit → captured print output; string → used unless empty (then print output); other values → JSON-serialized. Empty result becomes `(skill selesai tanpa output)`. Runtime errors map to Indonesian messages: timeout, cancel, too many operations, missing `fn run(args)`, or the raw error.

Rhai values parsed from JSON: `json_to_dynamic` maps `serde_json::Value` to `Dynamic` (i64/f64/string/bool/array/map/unit); `dynamic_to_json` reverses it for non-string returns and `json_parse`.

### 7.5 Validation

`validate_code(lang, code, cancel)`:

- Python: writes the code to a temp file and runs `python3 -m py_compile <file>` (temp dir cleaned up; stderr tail included on failure).
- Bash: `bash -n`.
- Rhai: compiles in an engine configured like the sandbox.
- `check_code_text` also rejects empty/oversized/obviously invalid code before writing.

`buat_skill` / `update_skill` always validate syntax; when `test_args` is provided they also test-run the skill before committing. A failed test on create removes the temporary skill directory (nothing saved); a failed test on update restores the old version from the backup and removes the failed attempt's backup. Without `test_args` the skill/version is saved untested, and the tool result tells the model to run it or call `test_skill` (the system prompt asks for realistic `test_args`).

### 7.6 Create / update / test / rollback

- **Create** (`prepare_new` + write): slugify name, validate lang/description/code/params, build manifest: `name = slug`, `source = "learned"`, `version = 1`, `entry = default_entry(lang)`, `timeout_s` default 15 (clamped 1–120), `requires = infer_requires(lang, code)`, `changelog = ["v1: <reason|dibuat>"]`, `enabled = true`. Syntax validation runs before the permission/diff step. If `test_args` is present, the skill is written and test-run; a failed test deletes the directory, reloads the registry, logs an Activity error + toast, and returns an error (nothing saved). On success it records a skill diff (`source: "skill"`, path = entry file; `before_exists: false`), toast + Activity (`Skill`), and refreshes the registry and UI. Without `test_args`, the skill is saved and the result notes that no automatic test ran.
- **Update** (`prepare_update` + write): preserves `name`/`source`/`enabled`/`timeout_s`/`params`/`description` unless provided; increments version; appends `v<N>: <reason|diperbarui>` (changelog capped at 30); merges `requires` with inferred. After the permission/diff step: backs up the old skill directory to `skills-history/<slug>/<timestamp>/`, writes the new files, then — if `test_args` is provided — test-runs the candidate. On test failure the backup is copied back over the skill directory, the failed attempt's backup dir is removed, and the error is returned; on success the backup stays in history and a diff is recorded with `backup_path` = the backup dir.
- **Test** (`test_skill` and the Skills-tab playground): runs `run_skill` with the supplied args (default `{}`), logs Activity, returns output/error without modifying anything.
- **Rollback** (`RollbackDiff(id)` → `diff::rollback_skill_entry`): for a skill diff, if the skill existed before, `replace_dir_contents(skill_dir, backup_dir)` restores it; if it was new, the skill directory is removed. For a file diff, `rollback_file_entry` restores or deletes. The entry is marked `rolled_back`, and the skills registry/UI are refreshed.
- **Diff store**: in-memory `SharedState.diffs`, pushed newest-last, bounded to 120 entries. Backups and history remain on disk after restart, but the Diff tab list itself is per-session.

### 7.7 Auto flags and permissions

`tools::skills_tools` calls `require_skill_manage(cfg, auto_ok, title, detail)` where `auto_ok = skills.auto_create` (create) or `skills.auto_update` (update). Behaviour:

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

`src/voice.rs`:

- **Recording** (`record_utterance`): opens the configured or default input device via `cpal`; mixes to mono and resamples to 16 kHz; computes RMS per frame; drives `shared.level = (rms * 6).clamp(0, 1)`; speech starts when RMS exceeds `audio.vad_threshold`; stops when silence lasts `audio.silence_ms` after speech, or `max_record_ms` elapses, or ~10 s pass without speech, or `cancel` is set. Trims leading/trailing near-silence; returns empty when nothing meaningful was captured.
- **Transcription** (`transcribe`): `whisper-rs`; a `WhisperContext` cache keyed by model path avoids reloading; `stt_language` `"auto"`/empty → auto-detect, otherwise passed as a Whisper language code; `stt_initial_prompt` is supplied when non-empty; 16 kHz mono f32 input; trims the result. Empty/whitespace → `""`.
- **Speech** (`speak`): resolves Piper (`find_piper`: `PATH`, then `~/.local/bin`, `~/.cargo/bin`, `~/.local/share/xyrion/piper-venv/bin`, `~/.local/share/xyrion/bin`; a path containing `/` is used directly); synthesizes with the voice model (`tts_model_path`) via `piper -m <model> -f <wav>` on stdin text (`--length_scale 1/speed` when speed ≠ 1.0, with flagless and legacy `--model/--output_file` attempts as fallbacks); plays through `cpal` and falls back to `pw-play`/`paplay`/`aplay`; drives `shared.level` from playback RMS; respects `cancel` throughout; removes the temp WAV on every path; clamps `volume` to 0–2.
- **Model resolution**: `stt_model_path` / `tts_model_path` return the configured path (`~` expanded) or the default under the data dir. Settings changes are picked up on the next call because the worker passes a fresh `cfg.voice` each time.
- **Wake word / follow-up**: no wake engine exists in this build. `audio.wake_*` and `audio.follow_up_ms` are reserved configuration; recording only starts from an explicit `StartListening`/trigger. `audio.barge_in` controls whether a new trigger/ask interrupts TTS; `Stop` always cancels.

`voice.rs` also exposes a small pure-function test surface (14 unit tests for device/sample/resampling/CLI helpers).

---

## 10. Background jobs and Inbox

- **Storage**: `jobs(id, prompt, kind, next_run, interval_s, enabled, created_at)`; `next_run` is local time formatted `YYYY-MM-DD HH:MM:SS`; `due_jobs(now)` returns enabled jobs with `next_run <= now`.
- **Creation** (`buat_job`): `kind` `reminder`/`pengingat`/`timer`/`alarm` → reminder; `routine`/`rutinitas`/`recurring`/`repeating` → routine (+ other `kind` values are rejected). `at` accepts RFC3339, `YYYY-MM-DD HH:MM[:SS]`, or a date (09:00 local); either `at` or `every_secs` is required. If `at` is in the past it is clamped to "now + 1 s" (the result notes this). `every_secs` must be 1–31 536 000; omitting `at` with `every_secs` starts at now + interval. A reminder stores the prompt as the Inbox message; a routine stores a self-contained instruction for the LLM. Returns job id + next run.
- **Runner** (`poll_jobs`, called from the worker loop when idle and `jobs.enabled`): finds due jobs; for each, re-checks existence:
  - **reminder**: adds an Inbox item titled `Pengingat: <prompt ≤60 chars>` (or `Pengingat`) with the full prompt as body + Activity(`Job`) + toast; no LLM, no TTS.
  - **routine**: runs `run_turn(prompt, TurnMode::Background)` silently; result → Inbox (`Rutinitas[: short prompt]`); failure → Inbox (`Job gagal: ...`) + Activity error + toast; cancellation logged.
  - Then reschedule: recurring → `next_occurrence(old_next, interval_s, now)` (advance by whole intervals until > now); one-shot → delete job row.
  - Refreshes Inbox/jobs in `SharedState`.
- **Run now** (`BackendMsg::RunJob(id)`): the Inbox tab's Run now button logs an Activity entry and calls `fire_job` for that job immediately — the same path as due polling, including the reschedule (recurring) or delete (one-shot) step. A missing id reports an error toast.
- **UI**: Inbox tab shows unread count, items with mark-read/clear-all, and scheduled jobs with next run, interval/one-shot, prompt, Run now, Delete. A "jobs active" indicator appears in the compact view when jobs exist. No desktop notification is sent by the app (the optional `notify-send` installer package is not used by the current code); notifications are in-app toasts + Inbox badges.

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

Timestamps are local time strings (`YYYY-MM-DD HH:MM:SS`). There are no foreign keys or indexes; the database is opened by the worker, and `selftest` opens the same file.

- **Session restore** (`restore_or_create_session`): on startup, a short read-only connection selects the most recent session (`ORDER BY created_at DESC, rowid DESC`) and its last 60 messages, which are loaded into the visible chat; if none exists, a new session titled "Percakapan" is created. `NewSession` creates a new DB session and clears the visible chat. `Chat` history sent to the LLM is the last `history_limit` (30) messages of the current session.
- **Fact extraction**: after a user turn (not background), if `memory.enabled && auto_extract` and the profile resolves an API key, a detached `xyrion-memory` thread asks the model (no tools) for a JSON array of durable facts, parses it with `llm::parse_fact_array` (handles fenced JSON and surrounding text), filters empty/>400-char entries, inserts with `INSERT OR IGNORE`, records usage (new DB connection), and updates `SharedState.facts` + Activity (`Memori diperbarui`) only when something was added. Failures are logged to stderr and ignored.
- **Usage**: every successful LLM call with non-zero tokens is recorded (`profile`, `model`, tokens); totals (`COUNT(*)`, sums) are shown in the Memory tab. Memory extraction calls are recorded too.
- **Notes**: `catatan` add/list/delete/search; the Memory tab lists notes and allows deletion. Facts can be added/deleted in the Memory tab (`AddFact`, `DeleteFact`); jobs/inbox have their own controls.
- **Diff list**: not persisted (see §7.6).

---

## 12. IPC protocol

`src/ipc.rs`:

- **Socket path**: `$XDG_RUNTIME_DIR/xyrion.sock` (mode `0600`) when `XDG_RUNTIME_DIR` is set; otherwise `/tmp/xyrion-$USER.sock`. The server removes a stale socket file at startup and creates the parent dir if needed. Only the same user (0600) can connect.
- **Framing**: one command per line in, one reply line out; read/write timeouts 2 s server-side, 5 s read / 2 s write client-side.
- **Commands**:
  - `ping` → `pong`
  - `trigger` → `StartListening`; reply `listening`
  - `toggle` → if state is Idle/Error/Offline: `StartListening` → `listening`; if Speaking: set cancel only when `audio.barge_in` is true, send `StartListening` → `listening` (with `barge_in = false` the listening request is queued until speech ends); otherwise `Stop` → `stopped`
  - `stop` → set cancel + `Stop` → `stopped`
  - `ask <text>` → `UserText { text, speak: true }` → `queued` (empty text → `error: empty ask text`)
  - unknown → `error: unknown command: ...`
- The CLI (`xyrion trigger|toggle|stop|ask`) prints the reply; if the socket does not exist or connect fails, it prints `xyrion is not running (...)` to stderr and exits 1.

Because the IPC thread only sends `BackendMsg`s, commands sent while the worker is busy are handled according to barge-in/pending semantics (§2).

---

## 13. UI architecture

`src/ui/` with `eframe` + `egui` + `wgpu`:

- **`mod.rs`** — `run(shared, tx, paths)` builds the viewport: title `Xyrion`, `app_id("xyrion")`, decorations off, transparent off, resizable, initial size `compact_size` (clamped 300–700, default 420) or `1180×780` for `window_mode = "full"`, min 300×300; `WindowLevel::AlwaysOnTop` when `ui.always_on_top`. `App` holds a per-frame `Snapshot` of `SharedState` (chat, activity, skills, diffs, facts, notes, inbox, jobs, config, state, level, confirm, toasts, usage, active session), the orb renderer, tab selection, expanded flag, settings draft, and overlay state. `set_expanded` sends `ViewportCommand::InnerSize` and toggles compact ↔ dashboard. The borderless title bar supports drag (`StartDrag`), double-click toggle, minimize, and close. Hidden screenshot hooks (`XYRION_UI_SCREENSHOT`, `XYRION_UI_SCREENSHOT_TAB`, `XYRION_UI_SCREENSHOT_FULL`, `XYRION_UI_SCREENSHOT_FRAME`) allow automated visual captures; they are development aids, not user features.
- **`orb.rs` + `orb.wgsl`** — custom WGSL fullscreen shader rendered through `wgpu`/`egui_wgpu` (with an egui-painted fallback when no GPU render state is available). Uniforms: time, state id, preset id (`plasma`=0, `reactor`=1, `particles`=2), audio level, intensity, accent colour. The shader draws the core, HUD rings/ticks/arcs, plasma orbits/particles, and state-dependent colour/motion (cyan idle/listening, violet/white thinking, amber confirm, red error, dim offline). `orb.rs` also contains a painted fallback so the UI never depends on a GPU.
- **`theme.rs`** — dark palette derived from `ui.accent`, typography, state colours, panel/card fills, helper mixers.
- **`widgets.rs`** — cards, section headers, buttons (accent/ghost/danger/icon), pills, charts, banners, empty states, text fields, combo boxes, sliders, checkboxes.
- **`compact.rs`** — the floating orb view: title-bar drag/minimize/close, state hint + status, orb, mic/stop/dashboard buttons, unread Inbox badge, job indicator, no-key banner, toasts.
- **`dashboard.rs`** — tab shell (Chat, Activity, Skills, Diff, Memory, Inbox, Settings) with Inbox unread badge and the same title-bar/expand controls.
- **`chat.rs`** — transcript bubbles (assistant steps expandable; error badge), composer (multiline, Enter sends, Shift+Enter newline), New chat, typing-in-progress hints; sends `UserText { speak: true }` and `NewSession`; respects a pending confirm (composer disabled while modal is up).
- **`activity.rs`** — kind filters, expandable detail per item, error/ok badges, count.
- **Skills tab** (`skills.rs`): catalog cards + detail (enabled/disabled pill, version, language, source, last used, path, description, params JSON, code view) and a test playground (`RunSkillTest`); it does not create, delete, edit, toggle, or reload skills in 0.1.0 — the assistant's skill tools, rollback, or filesystem edits + restart handle that. The registry reloads at startup, after skill-tool changes/rollbacks, and on `BackendMsg::ReloadSkills` (no UI control currently sends it).
- **`diff.rs`** — list of changes with source, timestamp, unified diff, added/removed counts, Rollback button (`RollbackDiff`), "rolled back" state.
- **`memory.rs`** — facts add/delete, notes list/delete, usage cards (requests, prompt tokens, completion tokens, total).
- **`inbox.rs`** — Inbox items (mark read, clear all) and scheduled jobs (next run, recurrence, prompt, Run now, Delete).
- **`settings.rs`** — draft copy of `Config`, sections Appearance, AI/LLM (profiles, active, key show/hide, model, temperature, max tokens, tools/vision, limits), Voice (voice mode, STT model/language/prompt, TTS binary/model/speed/volume, audio devices, VAD/silence/max record/follow-up/barge-in, wake fields), Permissions, Workspace, Skills/Memory/Jobs, MCP (add/remove/edit servers), footer (Save changes, Reload from disk, Reset to defaults with confirmation, dirty/notice state). Save validates/clamps, writes `config.toml` atomically via `Config::save`, updates the shared config, applies `always_on_top` immediately via `ViewportCommand::WindowLevel`, sends `SettingsChanged` (the worker resets MCP clients, refreshes shared state, and logs "Pengaturan diterapkan"; new LLM/voice/permission values are read on the next action), and shows a toast. Accent/theme changes apply as soon as the shared config updates; `window_mode` and `compact_size` apply on next launch; the compact/dashboard toggle is immediate. Reload re-reads `config.toml`, replaces the draft and shared config, and sends `SettingsChanged`. Skill files are **not** reloaded by `SettingsChanged`; the assistant's skill tools update the registry directly, and hand-edited files are loaded at app start (the `ReloadSkills` message exists in the backend but no UI control sends it in 0.1.0).
- **`overlay.rs`** — approval modal (pulsing amber header, category pill, title/detail, Approve/Reject, Enter/Esc when unfocused) and toast stack (newest four, ~5 s lifetime). No voice confirmation is implemented; the overlay resolves via `state::resolve_confirm`.

The UI never performs I/O for domain data (except reading config through `Shared`) and never writes SQLite directly; all mutations go through `BackendMsg`. Settings is the only place the UI writes a file (`config.toml`, via `Config::save`).

---

## 14. Configuration and paths

- `Config` (`src/config.rs`) is a serde struct with `#[serde(default)]` on every section and field; `Config::load` parses `config.toml`, `Config::ensure` creates defaults if missing, `Config::save` writes a temp file + sets mode `0600` + renames. A malformed file is a startup error for the GUI; `selftest` reports it and continues with defaults.
- `AppPaths::discover()` resolves config/data/socket from `XYRION_CONFIG_DIR`, `XYRION_DATA_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`, `HOME`, and `USER`. `ensure_dirs()` creates config, data, models, backups, skills-history, and skills directories.
- `active_profile()` finds the profile named `llm.active_profile`, falling back to the first profile; if the list is empty, turns fail with "no LLM profile configured". `resolved_api_key()` checks the profile key, then `DEEPSEEK_API_KEY`/`XYRION_API_KEY` for deepseek-named profiles, or `XYRION_API_KEY`/`OPENAI_API_KEY` for others.
- Field validations/clamps in the worker/UI: `max_tool_iterations` 1–32, `history_limit` 0–200, `request_timeout_s` 5–600, `bash_timeout_s` ≤ 120, `max_output_chars` ≥ 512 for skills/tools, `compact_size` 300–700, `jobs.poll_interval_ms` 100–5000, skill timeout 1–120, volume 0–2, `follow_up_ms`/`wake_*`/`language_voices` unused.

See README's [Configuration reference](../README.md#configuration-reference) for the full key list and defaults.

---

## 15. Testing and selftest

- **`cargo test`**: `tests/core.rs` (config round-trip + 0600 permissions; SQLite CRUD); `src/backend/tests.rs` (offline unit checks plus end-to-end worker tests against a local mock OpenAI-compatible HTTP server — no real network, API key, or audio); `voice.rs` unit tests for device/sample/CLI helpers. At the time of writing: 26 unit tests pass (2 ignored), 2 `tests/core.rs` tests pass, and `tests/voice_e2e.rs` is ignored by default. `tests/voice_e2e.rs` is a real Piper → Whisper round-trip that needs the installed Piper binary, Indonesian voice, and Whisper model; run it with `cargo test --test voice_e2e -- --ignored --nocapture`. UI modules currently have no `#[test]` functions; UI behavior is exercised through `selftest`-adjacent checks and the hidden screenshot hooks.
- **`xyrion selftest`** (`src/selftest.rs` → `backend::selftest` → `backend/checks.rs`): offline, no API key, no network. Prints `Xyrion <version> selftest`, config/data dirs, one `PASS <area>: <evidence>` line per check, optional `SKIP`/`WARN` for MCP binaries, and `All checks passed.` then exits 0; on failure prints `FAIL <reason>` and exits 1 (`selftest failed: ...` on stderr). Checks:
  1. config load (defaults if file missing/invalid; never creates `config.toml`; prints `PASS config: default (... belum ada; tidak dibuat)` or the path when present);
  2. directories;
  3. database open + `list_facts`/`list_jobs`/`usage_totals`;
  4. built-in materialization + registry load for `time`, `waktu_salat`, `cuaca`, `dadu`;
  5. run `time` (Python) with `{}`;
  6. run `dadu` (Rhai) with `{}` (output contains "dadu") and `{"sisi":20}` (output contains "20");
  7. prompt assembly: skills-first policy, all four catalog lines, `skill_<slug>`, `ingat`/`buat_skill`/`update_skill`, background-mode note;
  8. sensitive-path guard + bash hard blocks (a couple dozen blocked cases — `rm -rf /`, `mkfs`, `dd`, fork bomb, `shutdown`/`reboot`, sensitive reads/writes, nested shells — plus safe commands that must pass);
  9. file diff + backup + rollback in a temp dir;
  10. skill lifecycle create v1 → run → backup → update v2 → rollback v1 → rollback delete in a temp dir;
  11. skill environment isolation (a temp bash skill sees only `PATH`/`HOME`/`LANG`/`TMPDIR` plus shell internals; no parent secret leaks);
  12. LLM request/response sanity: endpoint URL handling, request body (tools, `tool_choice=auto`, `supports_tools=false`), parsing content/tool_calls/usage, tool-message format, fact-array parser;
  13. MCP binary discovery for enabled servers: `PASS` when resolvable, `SKIP` + `WARN` when missing (optional), `PASS` when none are enabled.
  
  `selftest` touches the real config/data dirs (it materializes missing built-in files and opens/creates `xyrion.db`); destructive checks use temp directories. It does not test audio devices, Piper, network access, or a live LLM.

---

## 16. Extension points and current limitations

**Add a built-in skill:** create `skills/<slug>/{manifest.json,run.*}`, add a `BuiltinSkill` entry in `src/backend/builtin_skills.rs`, rebuild. It materializes on startup/selftest. (Alternative without rebuilding: drop a skill under `~/.config/xyrion/skills/<slug>/`; it is loaded at startup.)

**Add a tool:** define the schema in `tools::builtin_tool_defs()`, add the name to `is_builtin_name`, add a dispatch arm in `Worker::execute_tool`, implement `tool_*` (usually in a submodule), call `require_permission` with the right category, log to Activity, and return `ToolOutcome`. Add the prompt guidance in `prompt.rs` if the model needs it.

**Add an MCP server:** add a `[[mcp.servers]]` block (Settings or config). Tools are discovered lazily; names map via `map_tool_name`; allowlist upstream names.

**Add an LLM provider:** add an `[[llm.profiles]]` entry with an OpenAI-compatible `base_url`; set `supports_tools=false` for models without function calling and `vision=true` for image support.

**Known limitations in 0.1.0:**
- No wake-word engine; only trigger/toggle/Mic/ask/typed input.
- No follow-up listening window; no per-language Piper voice map.
- No voice confirmation for approvals (UI modal only; typed/said "ya"/"tidak" is a normal message).
- No streaming LLM responses or incremental TTS.
- No desktop notifications (`notify-send` is not called); notifications are in-app toasts + Inbox.
- Diff/rollback list is in-memory for the running session; backups/history persist on disk.
- No onboarding wizard, in-app model downloader, or config export/import; model setup is via `install.sh`/manual download or Settings paths.
- No in-UI skill editor, enable/disable toggle, or reload button: hand-edited skill files load at app start; assistant-driven create/update and rollback take effect immediately.
- No conversation browser/search in the UI (history is stored in SQLite; the latest session is restored, older sessions remain in the DB).
- `screenshot` requires Wayland + `grim`; browser automation requires `bladebro`; `web_crawl` requires `donsetch`.
- `bash` is not a sandbox; Python/Bash skills are not sandboxed (Rhai is).
- Linux only; X11 support is best-effort, while `grim`/`wl-clipboard` features are Wayland-only.

---

## 17. Source map

| Concern | Files |
|---|---|
| CLI, paths, config | `src/main.rs`, `src/config.rs` |
| IPC | `src/ipc.rs`, `src/state.rs` (`BackendMsg`) |
| Backend core / turn loop | `src/backend/mod.rs`, `worker.rs`, `llm.rs`, `prompt.rs` |
| Tools | `src/backend/tools/{mod,bash,fs,web,system,jobs,skills_tools}.rs` |
| Skills | `src/backend/skills.rs`, `builtin_skills.rs`, `diff.rs`, `skills/*` |
| MCP | `src/backend/mcp.rs`, `proc.rs` |
| Voice | `src/voice.rs` |
| Persistence | `src/db.rs`, `src/config.rs` (`AppPaths`) |
| UI | `src/ui/*.rs`, `src/ui/orb.wgsl`, `src/i18n.rs` |
| Offline checks | `src/selftest.rs`, `src/backend/checks.rs` |
| Tests | `tests/core.rs`, `src/backend/tests.rs`, unit tests in `voice.rs` |
| Packaging/docs | `install.sh`, `packaging/*.desktop`, `assets/xyrion.svg`, `README.md`, `docs/architecture.md` |
