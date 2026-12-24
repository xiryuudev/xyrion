# Xyrion v0.15 — Plan: Gemini 4 Live sebagai otak utama (percakapan native audio) + tool penuh (builtin, skill, MCP)

**Status: PLAN ONLY (belum dikerjakan).** Basis: `c5aa45e` (v0.13 + plan v0.14).
Dokumen ini hasil grilling round 1 (10 keputusan) + revisi user ("live model bisa pakai tool, integrasikan tool juga, seperti skill, dll") + probe langsung ke Live API memakai key yang sudah tersimpan di config (key tidak pernah dicetak/di-log).
Tidak ada perubahan kode/config/user-data saat menyusun plan ini. Semua file probe ada di `/tmp/xyrion-v015/` (bukan di repo).

---

## 0. Urutan eksekusi (keputusan user)

User memilih: **kerjakan semua v0.14 dulu, baru Live.** Jadi:

| Fase | Isi | Dokumen |
|---|---|---|
| **v0.14** | fix copy clipboard (wl-copy+verify), Edge TTS streaming per kalimat, `voice.tts_order` default `edge,google,piper` | `plan-v0.14.md` (sudah ada, dieksekusi apa adanya) |
| **v0.15** | Live sebagai otak utama untuk percakapan + tool penuh, API DeepSeek jadi cadangan | dokumen ini |

`plan-v0.15.md` ini **tidak menggantikan** `plan-v0.14.md`; keduanya dikerjakan berurutan.

---

## 1. Keputusan hasil grilling

| # | Pertanyaan | Keputusan |
|---|---|---|
| Q1 | Cakupan otak Live | **Semua percakapan interaktif** (suara + teks yang diketik) → Live. Job latar, ekstraksi memori, maintenance skill → tetap API (butuh output JSON terstruktur, tanpa suara). |
| Q2 | Model & suara | `gemini-4-live` default, suara `id-id-assistant-1`, `language_code` per bahasa. `gemini-live-1` disimpan sebagai opsi. |
| Q3 | Siklus sesi | **Satu sesi hangat + resumption**, tutup saat idle. |
| Q4 | Gerbang mikrofon | **VAD lokal 800 ms + wake word, half-duplex** (echo TTS sendiri tidak masuk). |
| Q5 | Fallback | **Otomatis**, `brain=auto|live|api`; same-turn bila belum ada audio keluar, kalau sudah bicara → turn berikutnya. |
| Q6 | Prompt & toolset | Prompt suara khusus (bukan kontrak JSON `{speech,display,lang,show}`). Toolset: **direvisi oleh user → semua tool**, lihat §4. |
| Q7 | Transkrip & UI | Chat diisi `outputTranscription` + `inputTranscription`, orb caption pakai transkrip parsial, konten kaya lewat tool `tampilkan`/`overlay`. Teks yang diketik masuk ke sesi Live yang sama. |
| Q8 | Config | Blok baru `[llm.live]` + kartu **"Otak"** di Settings. |
| Q9 | Item v0.14 | Dikerjakan lebih dulu (§0). |
| Q10 | Langkah setelah grilling | Tulis plan (dokumen ini), belum coding. |

**Revisi Q6 (dari user, setelah baca dokumen Live):** Live mendukung function calling penuh → tool yang diekspos ke Live **tidak dibatasi 16**. Default: **semua** tool (27 builtin + `skill_<slug>` + MCP allowlist), dengan deskripsi dipadatkan otomatis (§4.3). Opsi `core` tetap disediakan untuk mode latensi-rendah.

---

## 2. Fakta hasil probe (bukan asumsi)

Semua diukur pada mesin ini, 23–24 Des 2026, `websockets` 17.1; bukti mentah `EVIDENCE.md` di `/tmp/xyrion-v015/`.

### 2.1 Protokol

- Endpoint: `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=…`
- Setup diterima: `model`, `generation_config.response_modalities`, `generation_config.thinking_config`, `generation_config.speech_config.{voice_config.prebuilt_voice_config.voice_name, language_code}`, `system_instruction`, `tools[].function_declarations`, `realtime_input_config.automatic_activity_detection.silence_duration_ms`, `context_window_compression.sliding_window.target_tokens`, `session_resumption`, `input_audio_transcription`, `output_audio_transcription`, `proactivity`.
- ⚠️ `language_code` **harus di dalam `speech_config`**, bukan `generation_config` (kalau salah → close 1007 "Unknown name language_code").
- ⚠️ `setup` hanya boleh dikirim **sekali** (close 1007 "Setup message must only be sent once"). **Tool tidak bisa ditambah/diubah di tengah sesi.** → §7.5.
- `contextUpdate.systemInstruction` di tengah sesi **berhasil** (diuji: model mengubah perilaku mengikuti instruksi baru).
- Output **hanya AUDIO**. `["TEXT"]` dan `["AUDIO","TEXT"]` ditolak 1007 di `gemini-4-live` **dan** `gemini-live-1`. Teks untuk UI wajib dari `outputTranscription` / `inputTranscription` (keduanya aktif dari default; eksplisit juga OK).
- Input yang bekerja: `clientContent.turns[].parts[].text`, `realtimeInput.audio` (16 kHz PCM s16le base64), `realtimeInput.audioStreamEnd`, `clientContent` dengan `inlineData` gambar (vision bekerja: model membaca PNG dashboard mock dengan benar).
- `realtimeInput.video` untuk gambar **tidak** bekerja di sesi teks (model jawab "tidak bisa lihat gambar"); gambar harus lewat `clientContent.parts[].inlineData`.
- Tool hasil bisa berisi gambar: `functionResponses[].parts[].inlineData` (image/png) → model mendeskripsikan screenshot yang dikembalikan tool `layar` dengan benar. **Ini yang dipakai untuk vision loop Xyrion.**

### 2.2 Latensi (terukur)

| Jalur | Hasil |
|---|---|
| Connect → `setupComplete` | 0,34–0,93 s (kadang 1,4 s) |
| Audio realtime (100 ms chunk): chunk terakhir → audio pertama | **0,59–0,67 s** + VAD server 800 ms |
| Text turn di sesi hangat → audio pertama | **0,40 s** |
| Tool call: akhir ucapan → `toolCall` | 0,8–1,2 s |
| `toolResponse` → audio pertama | 0,35–1,5 s |
| Turn penuh (jawaban 4–9 s audio) | 7–13 s |

### 2.3 Batas & kuota

| Item | Nilai |
|---|---|
| `gemini-4-live` free | RPM **Not set**, TPM 65.000, RPD **Not set** → tanpa batas harian |
| `gemini-live-1` free | 5 RPM / 65k TPM / **20 RPD** (tidak layak harian) |
| Sesi bersamaan free | **5** (diuji: 6 terbuka, ke-7 gagal 1011 quota) |
| Idle tanpa aktivitas klien | **120 s → close 1008** (terukur 119,8 s). Ping/Pong WS **tidak** mereset. |
| Sesi audio-only tanpa kompresi | 15 menit; dengan `context_window_compression` bisa diperpanjang |
| Koneksi | ~60 menit (`goAway` ~57 menit) |
| Resumption | handle dari `sessionResumptionUpdate`; diuji 3 siklus tutup/buka → memori percakapan tetap ("Sinta suka teh melati") |
| Token per detik audio | ~25 token/s (docs) + biaya transkripsi |
| Billing | tiap turn **di-charge ulang** seluruh context window (compounding) |
| Google Search grounding | **tidak tersedia** di project ini (1011 quota) → jangan diandalkan |

### 2.4 Tool calling Live

- Function calling **didukung penuh**: sinkron (`behavior: BLOCKING`) dan asinkron (`NON_BLOCKING` + `scheduling: INTERRUPT|WHEN_IDLE|SILENT`).
- Default: `NON_BLOCKING`. Di mode default/`minimal`, keduanya boleh.
- **`thinking_level: low` / `medium` merusak tool calling**: dari 3 prompt aksi, **0 tool dipanggil**. Default dan `minimal` benar semua. → Live **tidak** menyetel `thinking_level` (atau maksimum `minimal`).
- `toolCallCancellation` dikirim saat user menyela ketika tool masih pending (diuji: `{"ids":["fc_..."]}` + `interrupted`).
- Hasil tool besar diterima (21 KB string, tanpa error).
- **Tool pending tidak boleh >120 s tanpa aktivitas klien** → close 1008. **Solusi teruji**: kirim `realtimeInput.audio` senyap (100 ms) tiap ≤30 s → sesi bertahan 152,9 s, `toolResponse` diterima, model lalu bicara normal.
- Tool yang lama (6 s, 25 s) tanpa keepalive tetap aman (di bawah 120 s).

### 2.5 Skala toolset (ini dasar keputusan §4)

| Set | Jumlah | Ukuran JSON | Token prompt/turn |
|---|---|---|---|
| 27 builtin (schema apa adanya) | 27 | 34.961 B | ~8.740 |
| + 26 skill user | 53 | 54.645 B | ~13.660 |
| + 6 MCP (web_screenshot + browser_act/see/state/run/vision) | 59 | 68.768 B | ~17.200 |
| 59 tool, deskripsi dipadatkan ~150 char | 59 | 53.417 B | **~11.400** (terukur 23.2k prompt total dgn prompt Live) |

- Dengan prompt penuh Xyrion (19.284 char = 12.723 token) + 59 tool: **42.265 token/turn** dan model **membacakan JSON** `{"speech":...}` → kontrak JSON v0.13 **harus dibuang** untuk Live.
- Prompt Live ringkas + 59 tool: **~31k token/turn**, pemilihan tool benar (bash, overlay, clipboard, sistem, skill, MCP browser).
- Skala 59 / 85 / 120 deklarasi: semua diterima dan tetap memilih tool yang tepat (1,05–1,55 s ke audio pertama).
- Pemilihan skill tanpa katalog di prompt: **7/7 benar** (`skill_cuaca`, `skill_raising_krs`, `skill_raising_nilai`, `skill_waktu_salat`, `skill_elearning_*`, `skill_screenshot`, `skill_dadu`), termasuk saat 53 tool aktif. Menambahkan katalog skill 15,5k char **tidak** memperbaiki akurasi (hanya +8k token) → katalog tidak dimasukkan ke prompt Live.

### 2.6 Batasan skema JSON tool (wajib disanitasi)

Ditolak server (close 1007) → **wajib dibersihkan**:

| Konstruksi | Status | Contoh di repo |
|---|---|---|
| `"type": ["boolean","string"]` (union) | ❌ tolak | `buat_job`/`ubah_job`: notify, open_window, sound, speak; `inbox.id` |
| `additionalProperties` | ❌ tolak | MCP schema |
| `$ref` / `$defs` | ❌ tolak | MCP schema |
| `const` | ❌ tolak | — |
| key root di luar skema (`target` di `tampilkan`) | ❌ tolak | **bug nyata**, lihat §11 |
| `array` tanpa `items` | ❌ tolak ("items: missing field") | `browser_run.steps[].else` |
| `anyOf` / `oneOf` | ✅ terima | alternatif untuk union |
| `nullable`, `format`, `default`, `title`, deskripsi 3.000 char | ✅ terima | — |

### 2.7 Suara

`GET /v1beta/voices` = **2.150 voice, 53 bahasa**. Indonesia (6): `id-id-assistant-1` (male, Jakarta Gaul, "Digital Assistant 1"), `id-id-podcaster-1/2/3`, `id-id-storyteller-1`, `id-id-tutor-1`. `id-id-assistant-1` diuji natural untuk percakapan; `Zephyr` juga bisa (multibahasa).

### 2.8 Perilaku lain yang terverifikasi

- Barge-in suara saat model bicara → `interrupted` (5,47 s di tengah kalimat), audio lama berhenti.
- **Teks yang diketik saat model bicara juga memicu `interrupted`** (0,34 s) → input teks bisa dipakai untuk menyela.
- Awal turn kadang mengirim chunk PCM nol/≤4 byte → **harus difilter** sebelum resampling/TTFA (docs best practice).
- `proactivity: {proactive_audio: true}` diterima (default aktif di 4-live; jangan disetel `false` → error).

---

## 3. Arsitektur

### 3.1 Prinsip

1. **Satu jalur suara baru, API tidak diubah.** Kode turn API (`run_turn_inner`) tetap utuh untuk fallback + job latar. Live adalah jalur alternatif di level `Brain`, bukan refactor.
2. **Semua I/O jaringan di thread sendiri**, worker tetap sinkron & responsif terhadap Stop/barge-in (sama seperti pola `stt_live.rs`).
3. **Tidak ada tokio** — `tungstenite` blocking + `mpsc` + read-timeout polling, mengikuti gaya repo.
4. **Audio tidak pernah di-buffer besar**: kirim 100 ms chunk, putar begitu datang.

### 3.2 Modul baru

```
src/live/
  mod.rs          pub mod tools; pub mod prompt; pub mod session; pub mod engine; pub mod speaker;
                  pub use engine::{LiveEngine, LiveEvent, LiveCmd};
  tools.rs        sanitizer JSON-Schema→Gemini + deklarasi function (dari ToolDef) + fingerprint toolset
  prompt.rs       build_live_prompt(cfg, skills, facts, inbox) -> String  (tanpa kontrak JSON)
  session.rs      LiveSession: koneksi tungstenite, setup, kirim/terima, keepalive, resumption, goAway
  speaker.rs      LiveSpeaker: playback 24 kHz streaming di atas cpal (reuse voice.rs)
  engine.rs       orkestrasi per-turn: input audio/teks, toolCall→Worker, toolResponse, transkrip, cancel
```

`src/lib.rs`: tambah `pub mod live;`.

### 3.3 Alur satu turn (Live)

```
Worker (thread utama)                    LiveEngine (thread ws)             Speaker (thread audio)
────────────────────────                 ──────────────────────            ─────────────────────
handle_start_listening
  ├─ ensure_session()  ────────────────► pastikan sesi hangat
  │   (connect di paralel dgn rekaman)   (setup 0,3–0,9 s)
  ├─ record_utterance_inner(live_tx) ──► buffered sampai setupComplete
  │   tiap ~40 ms mono 16 kHz               → realtimeInput.audio
  ├─ VAD end (800 ms)
  │   └─ audioStreamEnd ───────────────►
  │                                      inputTranscription ────────────► orb "interim"/"user", chat user
  │                                      toolCall ──────────────────────► LiveEvent::ToolCall
  ├─ execute_tool (worker thread)                                            (ditahan)
  │   └─ LiveCmd::ToolResponse ────────► toolResponse (+image parts)
  │                                      modelTurn inlineData 24 kHz ───► push PCM → putar
  │                                      outputTranscription ──────────► orb "assistant", teks chat
  │                                      toolCallCancellation ─────────► batalkan tool (cancel flag)
  │                                      turnComplete ─────────────────► LiveEvent::Done
  └─ finalisasi: simpan transkrip ke DB, memory extraction (API), Idle
```

Transisi state orb: `Listening` → `Thinking` (setelah `audioStreamEnd`, menunggu) → `Executing` (saat tool) → `Speaking` (audio pertama) → `Idle`.

### 3.4 Tipe inti (sketsa)

```rust
// engine.rs
pub enum LiveCmd {
    Open,                                  // buka/segarkan sesi (non-blocking)
    TextTurn(String),                      // chat yang diketik
    Audio(Vec<f32>),                       // 16 kHz mono (di-buffer sampai setupComplete)
    AudioEnd,                              // VAD selesai
    ToolResponse { id: String, name: String, result: ToolReply },
    Interrupt,                             // barge-in: stop playback, kirim sinyal
    Close,
    RefreshTools(ToolFingerprint),         // paksa reconnect bila toolset berubah
}

pub enum LiveEvent {
    SetupDone { ms: u64 },
    UserTranscript(String),                // inputTranscription (final per frasa)
    AssistantPartial(String),              // outputTranscription (interim, utk orb)
    AssistantAudio(Vec<f32>, u32),          // 24 kHz mono
    AssistantDone(String),                  // teks akhir turn (gabungan transkrip)
    ToolCall { calls: Vec<LiveToolCall> },
    ToolCancelled(Vec<String>),
    Interrupted,
    TurnComplete,
    Reconnect { in_ms: u64 },               // goAway
    Error(String),
}

pub struct ToolReply { pub result: String, pub images: Vec<(String /*mime*/, Vec<u8>)> }
```

```rust
// config.rs — blok baru
pub struct LiveConfig {
    pub enabled: bool,              // default true
    pub brain: String,              // auto|live|api  (default auto)
    pub model: String,              // gemini-4-live
    pub voice: String,              // id-id-assistant-1
    pub language_code: String,      // "" = biarkan model; "id-ID" utk aksen Indonesia
    pub api_key: String,            // kosong → voice.stt_gemini_api_key → GEMINI_API_KEY → GOOGLE_API_KEY
    pub thinking_level: String,     // "" (default) | minimal  (JANGAN low/medium)
    pub tools: String,              // all (default) | core
    pub tool_desc_chars: usize,     // 150; 0 = jangan padatkan
    pub idle_close_s: u64,          // 90  (<120 s idle server, hindari billing silence)
    pub keepalive_s: u64,           // 30  (hanya saat tool pending)
    pub context_tokens: u32,        // 24000 → context_window_compression
    pub history_turns: usize,       // 12  (seed percakapan saat sesi dingin)
    pub fallback_same_turn: bool,   // true
}
```

---

## 4. Jembatan tool (inti permintaan user)

### 4.1 Sumber deklarasi

`tools::build_tool_defs(&self.skills, &mcp_tools)` (tools/mod.rs:735) sudah menghasilkan **semua** tool: 27 builtin + `skill_<slug>` untuk tiap skill enabled + MCP allowlist. Tambah satu method:

```rust
impl ToolDef {
    /// JSON-Schema OpenAI -> Gemini FunctionDeclaration (sudah disanitasi).
    pub fn to_gemini(&self, desc_chars: usize) -> Value;
}
```

`live::tools::declarations(&[ToolDef], desc_chars) -> Vec<Value>` = map + sanitasi + dedupe (builtin menang atas MCP, sama seperti sekarang).

### 4.2 Sanitizer (wajib, kalau tidak socket ditutup 1007)

Aturan `sanitize_schema` (rekursif, sudah divalidasi terhadap 59 tool nyata):

1. `type: [..]` → ambil tipe pertama non-`null` (union boolean+string → `boolean`; dokumen menyebut `anyOf` juga sah, tapi tipe pertama lebih mudah untuk model).
2. Buang key yang tidak dikenal Gemini di level objek: `additionalProperties`, `$ref`, `$defs`, `const`, `examples`, `$schema`, `patternProperties`, `unevaluatedProperties`.
3. `type: "array"` tanpa `items` → tambahkan `items: {type:"string"}`.
4. Hanya bolehkan key ini di root parameter: `type, properties, required, description, items, enum, format, default, nullable, anyOf, oneOf`.
5. Buang `properties` kosong + `required` yang menunjuk properti yang sudah tidak ada.
6. `desc_chars > 0` → potong deskripsi tool & properti di batas kata (~150 char) supaya token turun ~35% (terukur 68.768 B → 53.417 B) tanpa kehilangan akurasi pemilihan tool.

Unit test wajib: fixture 59 tool nyata (disimpan di `src/live/tests/fixtures/`) → hasil sanitasi selalu diterima server (dites via mock: assert tidak ada key terlarang; opsional integration `#[ignore]` yang benar-benar connect).

### 4.3 Toolset default & opsi

- **Default `tools = "all"`** (permintaan user): 27 builtin + semua `skill_<slug>` + MCP allowlist. Terukur ~11.400 token (dengan pemadatan) – ~17.200 (tanpa).
- **`tools = "core"`**: 16 tool inti (bash, baca_file, tulis_file, edit_file, web_search, web_fetch, layar, overlay, tampilkan, catatan, ingat, buat_job, sistem_info, app_kontrol, clipboard, inbox) → ~4,6k token, untuk jaringan lambat/kuota ketat.
- Tidak ada pemotongan tool berdasarkan "kecocokan" — pemilihan diserahkan ke model (terbukti benar).

### 4.4 Eksekusi & hasil

- `execute_tool` tetap milik `Worker` (butuh `&mut self`, akses config/DB/skills). Engine mengirim `LiveEvent::ToolCall` ke worker; worker memanggil `execute_tool`, lalu mengirim `LiveCmd::ToolResponse`.
- Format balasan:
  ```json
  {"functionResponses":[{"id":"fc_…","name":"layar",
     "response":{"result":"<ToolOutcome.content dipotong ±8 KB>"},
     "parts":[{"inlineData":{"mimeType":"image/png","data":"<base64>"}}],
     "scheduling":"INTERRUPT"}]}
  ```
  (`parts` hanya untuk tool yang menghasilkan gambar — `layar`/`browser_see`/`vision`; `scheduling` hanya untuk `NON_BLOCKING`.)
- **Behavior default: `BLOCKING`** untuk semua tool. Alasan: hasil terukur — dengan `BLOCKING` model menunggu hasil lalu bicara (benar), sedangkan `NON_BLOCKING` berisiko model "mengarang" jawaban sebelum hasil datang untuk tool cepat. Kecuali: tool yang bisa >20 s (`bash`, `jalankan_job`, `web_crawl`, `buat_skill`, `test_skill`, `minta_input`, `tanya_user`) ditandai `NON_BLOCKING` + `scheduling: INTERRUPT` supaya user bisa menyela dan model tidak mengarang.
- **`toolCallCancellation`** → set `shared.cancel`, batalkan proses anak (pakai mekanisme `proc.rs`/cancel yang ada), kirim toast "dibatalkan", jangan kirim `toolResponse` untuk id itu.
- Batas iterasi tool: tetap `cfg.llm.max_tool_iterations` (default 12, maks 10.000) — **tidak diubah**.
- Tool `minta_input` / `tanya_user`: modal tetap jalan (`AwaitingInput`), dan selama menunggu engine mengirim keepalive senyap (§7.3) supaya sesi tidak mati.

### 4.5 Vision loop

`layar screenshot` mengembalikan path; worker membaca PNG, kirim sebagai `parts[].inlineData` pada `toolResponse` (terverifikasi model bisa membacanya). Batas 1 gambar per respons tool, JPEG/PNG ≤ ~3,5 MB (kalau lebih: turunkan resolusi via `image` crate yang sudah ada, atau kirim teks saja + instruksi memakai `layar ocr`).

### 4.6 Toolset berubah di tengah sesi (skills baru / MCP baru)

`setup` hanya sekali dan tidak ada update tool. Solusi: `fingerprint = sha256(nama+deskripsi+schema tool yang diekspos)`. Sebelum tiap turn, engine membandingkan fingerprint; kalau beda → `Close` + connect ulang dengan `session_resumption.handle` (konteks percakapan tetap, terverifikasi). Ini terjadi hanya saat user membuat/mengubah skill atau MCP berubah — bukan tiap turn.

---

## 5. Prompt Live (`src/live/prompt.rs`)

Bukan turunan prompt v0.13 (kontrak JSON-nya merusak output native — terbukti: model membacakan `{"speech":…}`). Struktur mengikuti best practice docs (persona → aturan percakapan → aturan tool → guardrail → bahasa):

```
Kamu **Xyrion**, asisten suara desktop Linux (niri/Wayland) berbahasa Indonesia.
Kamu berbicara langsung dengan suara; tidak ada TTS terpisah. Jawab 1–3 kalimat pendek yang enak didengar.
Jangan pernah mengucapkan JSON, Markdown, path file, URL, atau simbol; sebutkan dengan kata biasa.

## Waktu
Waktu lokal sekarang: {iso} ({tgl}, {jam} {tz}).

## Aturan aksi (WAJIB)
- WAJIB pakai tool untuk aksi nyata: file, bash, layar/screenshot, overlay, tampilkan, catatan, memori, job, clipboard, info sistem, web/browser, skill. JANGAN mengarang hasil tool.
- Skill dulu: kalau ada `skill_<slug>` yang cocok (lihat daftar tool), panggil itu; jangan riset ulang.
- Setelah tool sukses, ringkas hasilnya dengan suara lalu BERHENTI. Jangan menambah aksi "sekalian".
- Overlay/tampilkan: begitu sukses, berhenti. Jangan screenshot untuk memverifikasi overlay.
- Kalau tool gagal, katakan jujur penyebabnya; jangan mengaku berhasil.
- Untuk pertanyaan biasa tanpa aksi, jawab langsung tanpa tool.
- Konten panjang/tabel/gambar/dokumen: panggil `tampilkan`, lalu cukup bilang "sudah saya tampilkan".

## Memori & konteks
{fakta user}
{inbox bila ada}

## Bahasa
RESPOND IN INDONESIAN. YOU MUST RESPOND UNMISTAKABLY IN INDONESIAN.
Ikuti bahasa user bila ia beralih bahasa.
```

- Ukuran target: **≈1.300–1.800 char** (97–450 token) — vs 12.723 token prompt v0.13.
- Katalog skill **tidak** dimasukkan (terukur tidak menambah akurasi; deskripsi tool `skill_<slug>` sudah cukup).
- Waktu/fakta/inbox di-refresh lewat `contextUpdate` saat sesi sudah hangat (tanpa reconnect), dan disertakan penuh saat setup/reconnect.
- `pemanggilan tool` juga harus disebut eksplisit kapan (docs: "be specific under what conditions a tool should be invoked") — bagian "Aturan aksi" melakukannya.

---

## 6. Pipeline audio

### 6.1 Input (mikrofon → Live)

- Reuse `record_utterance_inner` (voice.rs:1013) yang sudah melakukan: downmix → resample ke `TARGET_SAMPLE_RATE` 16 kHz → kirim ke `live_tx`. **Tidak ada perubahan** pada VAD, kalibrasi noise, atau level orb.
- Chunk: 100 ms (1.600 sampel) — sudah pola `stt_live.rs`. Docs menyarankan 20–100 ms; 100 ms dipilih agar hemat CPU (sama seperti v0.13).
- Pre-roll wake: kirim `wake_pre_roll_ms` sampel dulu (seperti `initial` pada `record_utterance_live_until`), lalu stream.
- `audioStreamEnd` dikirim saat VAD berhenti / `FinishListening` (Enter). Tanpa itu server menunggu silence-nya sendiri.

### 6.2 Output (Live → speaker)

- Live mengirim PCM **24 kHz mono s16le**. Filter chunk nol/≤4 byte di awal turn (cegah klik + TTFA meleset).
- `s16 → f32` → `LiveSpeaker::push` → `append_playback_samples(state, samples, 24000, device_rate, volume)` (voice.rs:2854) → resample ke rate device, volume, level orb.
- `LiveSpeaker` = pembungkus tipis `open_output_session` (voice.rs:2894) + `append_playback_samples`, diekspos `pub(crate)` dari `voice.rs` (jangan duplikasi kode cpal).
- Container/stream dibuat sekali per turn (bukan per chunk) supaya tidak ada gap; ditutup saat `turnComplete` + drain grace (pola `play_google_stream_via_cpal`).
- **Barge-in**: `interrupted` → `LiveSpeaker::stop()` segera (kosongkan buffer, hentikan stream), set state `Listening`, jangan pernah memutar sisa audio turn yang diinterupsi (buang chunk yang datang setelah `interrupted` sampai `turnComplete`).
- Volume mengikuti `voice.volume` / `audio.output_device` yang sudah ada.

### 6.3 Echo

Half-duplex (keputusan Q4): mikrofon hanya aktif saat `Listening`, dan sesi Live hanya menerima audio saat turn user. Saat speaker memutar, `record_utterance_inner` tidak berjalan → tidak ada echo. Untuk barge-in, user menekan wake/hotkey dulu (memicu `StartListening` → `cancel` → playback berhenti), atau mengetik (memicu `interrupted` — terverifikasi).

---

## 7. Manajemen sesi

### 7.1 Siklus hidup

| Kejadian | Aksi |
|---|---|
| Turn mulai | kalau tidak ada sesi: `Open` **paralel** dengan rekaman (setup 0,3–0,9 s tersembunyi di balik bicara user); chunk audio di-buffer sampai `setupComplete` lalu di-flush |
| Turn selesai | sesi tetap terbuka (`idle_close_s` = 90 s) |
| Idle > 90 s | `Close` (1000). Tidak mengirim silence saat idle — docs: jangan prewarm idle pool, dan silence ditagih tarif audio |
| `goAway` | catat `timeLeft`; kalau < 30 s → reconnect dengan handle setelah turn selesai |
| Close tak terduga (1006/1011) | reconnect dengan handle, maks 2 percobaan; kalau gagal → fallback API |
| Sesi > 15 menit | dicegah `context_window_compression` (target 24k token) + reconnect saat `goAway` |
| App shutdown / `xyrion stop` | `Close` bersih |

### 7.2 Resumption & seeding

- Simpan `session_resumption.handle` terakhir di memori engine (bukan di config, bukan rahasia).
- Reconnect: `session_resumption: {handle}` → konteks percakapan tetap (diuji 3 siklus).
- **Cold start** (tanpa handle / handle kedaluwarsa 2 jam): seed dari DB via `clientContent.turns` berisi `history_turns` (12) pertukaran terakhir dengan role `user`/`model` (terverifikasi memori terbaca), lalu kirim turn baru.
- Handle tidak pernah ditulis ke log (bisa dipakai membajak sesi).

### 7.3 Keepalive saat tool panjang

Kalau `toolCall` sudah diterima dan belum ada `toolResponse` > 60 s (mis. `bash` lama, `minta_input` menunggu user): kirim `realtimeInput.audio` senyap 100 ms tiap `keepalive_s` (30 s) — **terverifikasi** sesi bertahan 152,9 s lalu model tetap menjawab setelah `toolResponse`. Biaya: ~25 token/30 s (tidak signifikan).

### 7.4 Batas 5 sesi

Hanya satu sesi milik Xyrion (engine tunggal) + satu untuk verifikasi wake (`stt_live` v0.13) = maksimum 2. Tidak ada pool. Kalau wake verification berjalan bersamaan dengan sesi Live, tetap ≤2.

### 7.5 Toolset & system instruction dinamis

- Tool: fixed per sesi → reconnect bila fingerprint berubah (§4.6).
- System instruction: `contextUpdate.systemInstruction` untuk refresh waktu/memori/inbox (tanpa reconnect) — terverifikasi berhasil.

---

## 8. Fallback ke API

```
brain = auto   : coba Live → gagal → API (same-turn bila belum ada audio)
brain = live   : Live saja (error dilaporkan jujur ke user)
brain = api    : API saja (perilaku v0.13, STT+TTS lama)
```

- Trigger fallback: `llm.live.enabled=false`, tidak ada API key, gagal connect (2x), close 1007/1008/1011 sebelum audio, error setup, timeout setup >5 s, rate limit.
- **Same-turn**: kalau belum ada audio diputar dan sudah ada teks user (dari `inputTranscription`) → jalankan `run_turn_api(text)` normal. Kalau belum ada transkrip → pakai sampel rekaman yang sudah tersedia → `stt::transcribe` (Groq/Gemini/local) → `run_turn_api`.
- Kalau audio sudah diputar (model sudah mulai jawab) → selesaikan turn Live; fallback hanya untuk turn berikutnya. Turn yang terputus ditandai di chat ("koneksi Live terputus — dilanjutkan lewat otak API").
- Saat fallback aktif, **TTS lama** (Piper/Edge/Google per `voice.tts_order` v0.14) dan **STT lama** dipakai seperti v0.13.
- Indikator di UI: chip "Otak: Live / API" + alasan terakhir fallback (hover), bukan toast yang mengganggu.

---

## 9. Config & Settings UI

### 9.1 Config (`src/config.rs`)

- Blok baru `[llm.live]` (struct `LiveConfig`, semua `#[serde(default)]`).
- Key resolution: `llm.live.api_key` → `voice.stt_gemini_api_key` → `GEMINI_API_KEY` → `GOOGLE_API_KEY`. **Tidak** menyalin key ke tempat lain, tidak menulis ke log.
- Normalisasi di `Config::normalize` (pola yang ada): `brain` ∈ {auto,live,api}; `tools` ∈ {all,core}; `thinking_level` ∈ {"", minimal} (low/medium dipaksa "" + peringatan di Settings, karena merusak tool calling); clamp `idle_close_s` 30..=110 (harus < 120); `keepalive_s` 15..=60; `tool_desc_chars` 0..=400; `context_tokens` 8_000..=100_000.
- **Tanpa migrasi destruktif**: config user yang ada tetap; `[llm.live]` muncul dengan default. `llm.active_profile` tidak disentuh.

### 9.2 Settings UI (`src/ui/settings.rs`)

Kartu baru **"Otak"** (`sec_brain`), sebelum kartu Voice:

| Kontrol | Field |
|---|---|
| Status koneksi | chip: `Live siap` / `Live: <alasan>` / `API` + tombol **Tes koneksi** (connect + setup + tutup, tampilkan latensi) |
| Urutan otak | combo `auto` / `live` / `api` (`live.brain`) |
| Model | combo `gemini-4-live` (default) / `gemini-live-1` (peringatan 20 RPD) |
| Suara | combo 2.150 voice — default tampilkan 6 voice Indonesia lebih dulu, lalu pencarian; preview 2 detik (pakai PCM Live, bukan TTS) |
| Bahasa | combo `auto` / `id-ID` / `en-US` (→ `speech_config.language_code`) |
| Toolset | combo `Semua tool (lambat, lengkap)` / `Inti (cepat)`; tampilkan jumlah tool + estimasi token |
| Thinking | combo `Default (disarankan)` / `Minimal`; low/medium **tidak ditampilkan** (merusak tool) |
| API key | field masked, placeholder "pakai key Gemini yang tersimpan"; tombol "hapus override" |
| Fallback | checkbox `fallback_same_turn` + teks penjelasan |
| Idle close | slider 30–110 s |

i18n: setiap label butuh EN + ID di `src/i18n.rs` (`dict!`). Teks bantuan wajib jujur soal biaya/kuota (5 sesi, 15 menit, TPM).

### 9.3 Doctor (`xyrion doctor`)

Check baru (tanpa mencetak key):
- `llm.live.api_key` ada / tidak (hanya "ada"/"tidak ada")
- connect + setup Live (5 s timeout) → PASS + latensi, atau FAIL + alasan
- jumlah tool yang diekspos + token estimasi
- peringatan bila `thinking_level` tidak valid, `idle_close_s ≥ 120`, atau `brain=auto` tanpa key

---

## 10. UI, chat, orb

- **Chat**: user = `inputTranscription` final; assistant = `outputTranscription` final turn. Disimpan ke DB lewat jalur yang sama (`db.insert_message`) supaya riwayat/backup tetap utuh.
- **Interim**: `voice_interim` dipakai untuk user (sudah ada, dipakai v0.13) dan field baru `assistant_interim` untuk orb/caption "assistant" saat model bicara (sekarang caption assistant hanya diisi `speak_reply`). Caption assistant di-update bertahap dari `outputTranscription`, di-hide 4 s setelah turn selesai (pola `orb_caption_hide`).
- **Konten kaya**: tidak ada `display`/`show` dari Live. Kalau jawaban butuh tabel/gambar/dokumen, model memanggil `tampilkan`/`overlay` (terverifikasi model melakukannya dengan prompt yang benar). Chat tetap berisi versi ucapan.
- **Artefak**: `outcome.show` tidak dipakai di jalur Live; `add_artifact` hanya dari tool.
- **Activity/timeline**: `ActivityKind::Tts`/`Tool` tetap dicatat (`log_tool_activity`), plus entri baru "Otak: Live" saat turn Live.
- **Stop**: `xyrion stop` / tombol Stop → cancel → playback berhenti + `Interrupt` + state Idle (tidak menutup sesi).

---

## 11. Bug yang ditemukan saat probe (ikut diperbaiki di v0.15)

**`tampilkan.parameters.target` berada di luar `properties`** (tools/mod.rs:675–686):
```rust
json!({ "type": "object", "properties": {...}, "target": { ... }, "required": ["title"] })
```
Akibatnya: `target` bukan parameter yang dikenal model API mana pun (OpenAI juga mengabaikannya), dan Gemini **menolak seluruh sesi** (1007 "Unknown name target"). Fix: pindahkan `target` ke dalam `properties`. Cek juga key root serupa di tool lain (audit otomatis: test yang memastikan setiap `parameters` hanya berisi key skema yang sah, dan setiap item `properties` punya `type`).

---

## 12. Test

Tanpa jaringan (wajib untuk CI):

1. `live::tools::tests` — sanitizer: union type, `additionalProperties`, `$ref`, `const`, array tanpa items, key root terlarang, `tampilkan` setelah fix; snapshot 59 fixture → tidak ada key terlarang.
2. `live::prompt::tests` — prompt tidak mengandung `{speech`/`display`/JSON contract; memuat waktu, bahasa, aturan tool; ≤2.000 char.
3. `live::session::tests` — **mock WebSocket** (pola `stt_live.rs:470`: `TcpListener` + `tungstenite::accept` + `ws_url` override):
   - setup benar (model, voice, language_code di speech_config, tools, compression, resumption)
   - `clientContent` teks terkirim; `realtimeInput.audio` chunk 100 ms; `audioStreamEnd`
   - `toolCall` → client mengirim `toolResponse` bentuk benar (id, name, response.result, parts gambar)
   - `toolCallCancellation` → cancel flag ter-set, tidak ada `toolResponse` untuk id itu
   - `outputTranscription`/`inputTranscription` → event transkrip
   - `interrupted` → playback stop dipanggil, chunk setelahnya dibuang
   - `goAway` → reconnect dengan handle yang sama
   - keepalive: setelah 60 s tool pending, ada `realtimeInput.audio` senyap
4. `backend/tests.rs` — fallback: mock WS yang menutup 1007 saat setup + `MockServer` API → turn dijawab API, chat menandai fallback, `speech` terisi.
5. Config roundtrip `[llm.live]` + normalisasi (clamp, thinking invalid → "").
6. Settings normalize + i18n key lengkap EN/ID (test yang sudah ada pola-nya).
7. `xyrion selftest` / `checks.rs`: deklarasi Gemini untuk semua tool berhasil dibangun dan tidak memuat key terlarang.

Integration `#[ignore]` (butuh key, dijalankan manual):
- `live_smoke`: connect, teks turn, tool `layar` dengan gambar balik, verifikasi pertama audio <2 s.
- `live_tools_discipline`: 6 prompt aksi (bash/layar/overlay/clipboard/skill/job) → tool benar; 1 prompt biasa → tanpa tool.

---

## 13. Fase kerja & acceptance

| Fase | Isi | Acceptance |
|---|---|---|
| **F0** | Eksekusi `plan-v0.14.md` (clipboard, Edge streaming, tts_order) | Acceptance v0.14 terpenuhi; CI hijau |
| **F1** | `src/live/{tools,prompt}.rs` + fix `tampilkan.target` + config `[llm.live]` + test | `cargo test` hijau; deklarasi 59 tool lolos sanitizer; tidak ada perubahan perilaku API |
| **F2** | `session.rs` + `speaker.rs` + engine teks: chat yang diketik lewat Live, transkrip, orb | Chat ketik → jawaban suara Live; transkrip benar; Stop berhenti <300 ms |
| **F3** | Input mikrofon (wake/hotkey/PTT) + barge-in + tool call semua tool + cancel + vision (`layar`) | 6 prompt aksi memanggil tool benar; barge-in menghentikan audio & membatalkan tool; screenshot tool terbaca model |
| **F4** | Resumption, seeding history, reconnect `goAway`, toolset refresh, keepalive, compression | 3 siklus close/reopen memori tetap; tool 150 s tetap hidup; sesi >15 menit tidak mati |
| **F5** | Fallback API + kartu "Otak" + doctor + i18n | Matikan key → semua turn jatuh ke API tanpa kehilangan jawaban; fallback same-turn terbukti |
| **F6** | e2e nightly, benchmark ulang, evidence, CI | CI hijau; nightly terpasang; `EVIDENCE.md` v0.15 |

Estimasi: F1–F2 = bagian terbesar (protokol + audio), F3 = tool bridging, F4/F5 penyempurnaan.

**Target metrik yang harus dibuktikan di akhir:**

| Metrik | Target |
|---|---|
| Wake → suara pertama | ≤ 1,8 s (VAD 800 ms + 0,6 s + jitter) |
| Chat ketik → suara pertama | ≤ 1,2 s (sesi hangat) |
| Tool call benar (6 prompt aksi) | 6/6 |
| Prompt biasa tanpa tool | 5/5 |
| Tool pending 150 s | tidak putus (keepalive) |
| Fallback (key dicabut) | 100% turn tetap dijawab |
| Token/turn (toolset all, deskripsi padat) | ≤ 25.000 |
| Sisa sesi bersamaan | ≤ 2 dari 5 |

---

## 14. Risiko & catatan jujur

1. **Kuota bisa berubah.** `gemini-4-live` free tercatat RPM/RPD "Not set" dan uji burst 1,13 juta token/menit tidak kena 429 — tapi TPM tertulis 65.000. Kalau Google menegakkan TPM, percakapan panjang (context 31k) bisa kena limit ~2 turn/menit. Mitigasi: `tools=core`, prompt ringkas, compression, dan fallback otomatis.
2. **5 sesi bersamaan.** Jangan pernah membuka pool/prewarm lebih dari 1.
3. **Tool fixed per sesi.** Skill/MCP baru butuh reconnect (memakai resumption, jadi konteks aman).
4. **Biaya compounding.** Tiap turn ditagih ulang seluruh context. Sesi panjang makin mahal; `context_window_compression` target 24k wajib aktif. Free tier tetap gratis, tapi kalau nanti berbayar: ~$0,02–0,05/turn pada konteks 31k.
5. **`thinking_level` jebakan.** low/medium mematikan tool calling (terbukti). UI tidak menawarkan opsi itu.
6. **Model bisa "mengarang" saat tool lambat.** Mitigasi: `BLOCKING` untuk tool cepat, `NON_BLOCKING+INTERRUPT` hanya untuk tool yang memang lama.
7. **Transkrip ≠ teks kaya.** Chat dari `outputTranscription` kehilangan format (tabel/kode) — konten kaya harus lewat `tampilkan`. Ini konsekuensi AUDIO-only, bukan bug.
8. **Echo** bisa muncul kalau user memakai speaker keras + barge-in agresif. Half-duplex menutup kasus normal; AEC tidak dikerjakan di v0.15.
9. **Bahasa/aksen**: `language_code` di `speech_config` mengunci aksen. Kalau user campur Inggris, biarkan `auto` (default).
10. **Jaringan Indonesia**: 0,6 s adalah hasil pengukuran di mesin ini; RTT ke Google bisa menambah 200–600 ms. Tetap lebih cepat dari jalur API+STT+TTS v0.13 (yang butuh transkripsi + LLM + TTS berurutan).
11. **Google Search grounding** tidak tersedia di project ini → pencarian tetap lewat `web_search`/MCP (sudah ada).

---

## 15. Evidence plan (`/tmp/xyrion-v015/EVIDENCE.md`)

Sudah ada (probe hari ini): protokol, modalitas, latensi, kuota, voice, skala tool, sanitizer, tool cancel, keepalive, resumption, vision. Yang ditambahkan saat implementasi:

- Rekaman sesi nyata: WAV input + PCM output + log timestamp per fase (wake → audio pertama → tool → audio akhir).
- Tabel sebelum/sesudah: latensi & token v0.13 (API+STT+TTS) vs v0.15 (Live).
- Bukti fallback: log saat key dicabut, turn tetap dijawab API.
- Output `xyrion doctor` (tanpa key).
- Hasil `cargo test` (jumlah lulus/gagal) + CI run id + nightly SHA-256.
