# Xyrion v0.13 — Plan: stop over-verification, faster STT (Live streaming + quick wins), orb transcript/speech panel

**Status: IMPLEMENTED (2026-12-23).** Basis v0.12 (`72d616f`); shipped as commit `6dc486c` + follow-up `fix(v0.13)` (orb caption `panelEnabled` shadow + shipped status). CI run `51248294847` **success**; nightly published `2026-12-23T04:35:12Z`; nightly tarball SHA-256 verified and installed to `~/.local/bin/xyrion` (binary sha256 `15b24b8daf5eef10cd301691…`). App running from the nightly install.

---

## 0. Masalah yang dilaporkan

### Bug A — AI over-verifikasi overlay: 1–2 aksi jadi 13 langkah / 1m14s
Contoh nyata: user minta "tunjukkan ikon baterai" (23 Des 06:33). Turn `06:34:50` berdurasi **73,1 dtk**, **13 tool calls** (`layar`, `layar`, `bash`×3, `baca_file`, `overlay`×6, `layar` lagi), lalu menggerakkan kursor untuk "meyakinkan".

Akar masalah yang sudah dicek:
1. **Prompt v0.11 mewajibkan** "…lalu **satu** screenshot verifikasi" untuk perintah aksi UI (`src/backend/prompt.rs` §DISIPLIN AKSI).
2. `layar screenshot` memanggil `capture(path, focused, true)` → `capture_with(..., hide_overlay_ms=1500)` → `overlay::suspend(1500)`; **overlay + orb disembunyikan 1,5 dtk** (`src/backend/tools/layar.rs`). Jadi screenshot verifikasi tidak pernah memperlihatkan overlay yang baru ditampilkan; AI bingung, mengulang overlay, mencari lewat `layar`, dan menggerakkan kursor.
3. Tool result `overlay`/`tampilkan` tidak memberi tahu bahwa hasilnya final dan screenshot akan menyembunyikan overlay.

**Keputusan user:** overlay-family (`overlay`, `tampilkan`, pointer/highlight/draw/text/hud) **berhenti setelah sukses, tanpa screenshot verifikasi**; tool result = bukti. Aksi UI umum (klik/ketik/buka) **tidak wajib** screenshot verifikasi — opsional hanya bila hasilnya ambigu. Verifikasi overlay (jika user minta) lewat `overlay status`/`layar info`, bukan screenshot. **Prompt-only; tanpa cap/guard/timeout tool baru.**

### Bug B — STT terasa lambat
Benchmark langsung (3,38 dtk audio, 16 kHz, koneksi hangat; API yang sama dengan `src/stt.rs`):

| Jalur | Latensi | Catatan |
|---|---:|---|
| **Gemini batch** `gemini-transcribe-1` (auto saat ini dicoba **pertama**) | **3,0–3,3 dtk** | transkrip benar |
| **Groq batch** `whisper-large-v3` | **0,4–0,6 dtk** | transkrip "Sebukan" (sedikit beda) |
| **Groq batch** `whisper-large-v3-turbo` | **0,38–0,40 dtk** | transkrip "Sebuah" (sedikit lebih rendah) |
| **Gemini Live** `gemini-transcribe-live-1` (WebSocket; sudah diprototipe) | **final 0,30 dtk setelah audio selesai**; setup 0,23–1,11 dtk; interim muncul selama bicara | transkrip benar; memenuhi target |

Selain provider order, **verifikasi wake lokal** (`wake_verify_turn`) memakan **6–8 dtk** (kadang 13–25 dtk saat fallback penuh/CPU sibuk) dan berjalan **setelah** STT perintah, jadi wake turn terasa jauh lebih lambat. Gemini batch 3 dtk + verifikasi lokal 6–8 dtk = pengalaman ~10 dtk setelah bicara.

**Keputusan user:** kerjakan **quick wins + Gemini Live streaming dalam satu rilis v0.13**; target **transkrip final ≤1,5 dtk setelah berhenti bicara**, **respons awal ≤3 dtk di luar waktu LLM**. VAD tetap 800 ms (dengan Live final ~0,30 dtk → total ~1,1 dtk). Live default **auto** saat key Gemini ada; batch hanya fallback. Koneksi Live **per-utterance**, dibuka saat recording mulai, ditutup setelah final. Interim + teks speech AI tampil di **composer/chat** dan **bubble/panel di samping orb** (detail §3). Provider primary bisa diatur user; default **Groq**, fallback **primary → cloud lain yang punya key → lokal**. Wake verification **selalu cloud** (Live final untuk frasa+perintah; kalau Live off/gagal → Groq batch pre-roll; fallback lokal). **Tanpa cap tool.**

---

## 1. Ringkasan keputusan (grilling)

| Topik | Keputusan |
|---|---|
| Verifikasi overlay | Overlay-family: sukses → STOP, tanpa screenshot; aksi UI umum: verifikasi opsional, tidak wajib. Prompt-only, no cap. |
| Screenshot overlay | Perilaku screenshot tidak diubah; prompt/tool description tegas: screenshot menyembunyikan overlay 1,5 dtk → jangan dipakai verifikasi overlay; pakai `overlay status`/`layar info`. |
| STT scope | Quick wins + Gemini Live streaming dalam satu v0.13. |
| Target | Transkrip final ≤1,5 dtk setelah speech end; respons awal ≤3 dtk di luar LLM. |
| Live | `gemini-transcribe-live-1` WebSocket, default `auto` bila key Gemini; final Live = sumber utama; batch fallback; connection per-utterance saat recording mulai; VAD 800 ms. |
| Provider | Setting primary (default **Groq**): `auto/groq/gemini/local`; fallback otomatis primary → cloud lain → lokal; Live toggle terpisah (`auto/on/off`). |
| Wake verify | **Selalu cloud**: Live final (pre-roll + command) untuk cek frasa sekaligus transkrip; bila Live off/gagal → Groq batch pre-roll; fallback lokal. |
| Interim UI | Dashboard: interim di composer/chat, final auto-submit. Orb/overlay: bubble/panel di samping orb berisi interim user + final user sebentar + teks `speech` AI. |
| Panel | Lebar ≤360 px, maks ±6 baris, scroll untuk teks panjang, tetap tampil di atas scene fullscreen (pilihan user), auto-hide 4 dtk setelah TTS selesai, klik membuka chat/dashboard; tidak mengambil fokus keyboard. |
| TTS text | Seluruh teks `speech` ditampilkan sejak TTS mulai (bukan per-kalimat), auto-hide setelah selesai. |
| Dashboard | Speech panel tidak muncul di dashboard (chat biasa); interim di composer. |
| Tidak diubah | `max_tool_iterations=999`, `request_timeout_s=1000`, VAD 800 ms, model wake user, prompt-only philosophy tanpa guard/cap baru, screen context v0.11, dokumen overlay v0.12. |

---

## 2. Prompt & overlay behavior (P1)

### 2.1 `## DISIPLIN AKSI` v0.13
Ganti aturan v0.11 yang mewajibkan screenshot verifikasi dengan aturan eksplisit:

1. **Overlay-family** (`overlay` image/gallery/document/pointer/highlight/draw/text/hud, `tampilkan`): setelah tool mengembalikan sukses, **BERHENTI** — hasil tool adalah bukti. Jangan `layar screenshot`, jangan mengulang overlay, jangan menggerakkan kursor/klik "untuk memastikan". Expected 1–2 tool calls.
2. **Aksi UI umum** (buka/fokus/klik/ketik/cari): lakukan aksi minimum; **tidak ada kewajiban** screenshot verifikasi. Screenshot verifikasi hanya boleh **satu** bila hasil aksi benar-benar ambigu/tidak terlihat dari tool result — dan **jangan** saat overlay sedang tampil.
3. Kalau user secara eksplisit minta "cek/tunjukkan bahwa overlay muncul": gunakan `overlay status`/`layar info` (tidak menyembunyikan overlay), bukan screenshot.
4. Larangan "sekalian", scroll/read/summarize, buka tab/aplikasi lain tetap.
5. Tugas analisis/riset/koding tetap boleh banyak langkah; **tidak ada tool cap/guard**.
6. Tambahkan catatan bahwa `layar screenshot` **menyembunyikan overlay+orb 1,5 dtk** (agar model tidak salah tafsir).

### 2.2 Tool description & result hints
- `layar screenshot` description: "Menyembunyikan overlay/orb ~1,5 dtk; jangan dipakai untuk memverifikasi overlay — gunakan `overlay status`/`layar info`."
- `overlay`/`tampilkan` result content ditambah suffix deterministik:
  - "Sukses. Jangan ambil screenshot untuk verifikasi (overlay disembunyikan saat screenshot); berhenti dan jawab singkat."
  - Untuk overlay scene: sertakan `overlay status` ringkas (`active`, `title`, `scene_id`) agar model punya bukti tanpa screenshot.
- Tidak mengubah permission atau tool schema lain.

### 2.3 Acceptance prompt
- Clear task "tunjukkan ikon baterai": **≤2 tool call** (`overlay pointer`/`highlight` + optional `layar info`), tidak ada screenshot setelah overlay, tidak ada 13-step.
- User minta "tampilkan PDF": 1 `tampilkan`/`overlay document`, tanpa screenshot; jawab singkat.
- Aksi UI umum yang sukses tanpa screenshot tidak dianggap gagal.

---

## 3. STT cepat + Live streaming (P2/P3)

### 3.1 Setting provider
- `voice.stt_provider` tetap ada, tetapi UI menjadi **"Primary STT"**: `auto` / `groq` / `gemini` / `local`; default baru **Groq** untuk voice.
  - `auto` = Groq (jika key) → Gemini (jika key) → local.
  - Explicit provider = itu dulu; fallback: cloud lain yang punya key → local.
  - `local` = tanpa cloud (kecuali user mengaktifkan Live? Lihat §3.3; jika primary local, Live tetap bisa dipakai karena Live punya setting sendiri; dokumentasikan).
- Setting baru `voice.stt_live = "auto" | "on" | "off"` (default `auto`): Live hanya jika key Gemini ada dan toggle tidak off.
- Setting baru `voice.wake_verify_cloud = "always" | "off" | "auto"` (default `always` sesuai pilihan user); `always` = cloud dulu (Live/groq), lokal fallback bila gagal.
- Model default: Groq `whisper-large-v3`; Gemini batch `gemini-transcribe-1`; Live `gemini-transcribe-live-1`.
- Settings UI: dropdown Primary STT, toggle Live, toggle Wake cloud verify, model/key/vocab tetap; label/hint EN/ID.
- Normalisasi config: valid values hanya yang dikenal; `auto` dipertahankan; fallback chain ditampilkan di hint.

### 3.2 Quick wins (batch & wake)
- **Groq first** default: benchmark 3,38 dtk → ~0,4–0,6 dtk vs Gemini ~3 dtk; Gemini tetap fallback.
- **Wake verification cloud-first/parallel**:
  - Verifikasi pre-roll dikirim ke provider cloud cepat (Groq primary; atau provider primary jika Groq tidak ada) secara paralel dengan STT perintah. Jangan menunggu verifikasi lokal 6–8 dtk.
  - Jika Live aktif: final Live (pre-roll + command) menjadi verifikasi frasa + transkrip; tidak ada request verifikasi terpisah.
  - Jika Live off/gagal: satu request Groq untuk pre-roll 3 dtk (strict phrase matcher yang sudah ada) + batch command STT; keduanya paralel.
  - Local Whisper hanya fallback bila cloud gagal/timeout; context tetap cached.
  - Hapus/geser local verify dari jalur kritis; `wake_verify_turn` strict decision tetap sama (phrase + command/energy).
- **Instrumentasi** `logs/turn.jsonl` (tanpa audio/teks sensitif): `vad_end_ms`, `stt_provider_used`, `stt_ms`, `stt_live` (bool), `live_setup_ms`, `live_final_ms`, `live_fallback_reason`, `wake_verify_provider`, `wake_verify_ms`, `llm_first_token_ms`; `turn.jsonl` tetap 5 MB rotation.
- VAD 800 ms dipertahankan; target diukur dari `speech_end` ke final transcript.
- `stt_provider=local` tetap tidak mengirim cloud untuk command, tetapi **wake verification always cloud** sesuai pilihan user; dokumentasikan konfliknya di hint (atau jika primary local, wake verify cloud tetap cloud; user bisa set off).

### 3.3 Gemini Live streaming
- Model: `gemini-transcribe-live-1`; WebSocket `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=…` (key jangan pernah ditulis ke log).
- Setup: `setup` → `model: models/gemini-transcribe-live-1`, `generationConfig.responseModalities:["TEXT"]`, `inputAudioTranscription: {languageCodes:["id-ID"] atau [], customVocabulary: stt_vocabulary}`.
- Audio input: raw PCM 16-bit mono 16 kHz, chunk **100 ms** (1.024–2.048 frame), base64 `realtimeInput.audio.data`, `mimeType: audio/pcm;rate=16000`; akhir: `realtimeInput.audioStreamEnd: true`.
- Events:
  - `serverContent.interimInputTranscription.text` → interim UI (composer + orb panel).
  - `serverContent.inputTranscription.text` → final authoritative transcript.
  - Setelah `audioStreamEnd`, tunggu final **≤1,5–2 dtk**; kalau timeout/kosong → fallback batch dengan sampel rekaman yang sama; tutup WS.
- Per-utterance lifecycle:
  - Recording mulai (wake terdeteksi / Mic / `xyrion trigger`): buka WS segera; setup berjalan overlap dengan ucapan.
  - Chunk dikirim dari audio callback/ring sambil merekam; VAD tetap 800 ms.
  - Untuk wake: feed **pre-roll 3 dtk yang sudah ada** lebih dulu, lalu command chunks; final Live dipakai untuk verifikasi frasa wake sekaligus command. Perlu fungsi `split_wake_command`: buang frasa wake di awal transcript (varian "Hei Xyrion", "Hey Seryjan", dll.) dan pakai sisanya sebagai command; kalau transcript hanya frasa → phrase-only accept.
  - Manual mic: tanpa pre-roll/wake verify; final Live = command.
  - Tutup WS setelah final/fallback.
- Fallback chain: Live gagal/timeout → batch primary (Groq default) → cloud lain → local; user tidak melihat error kecuali semua gagal. Live **tidak** mengirim audio ke batch kecuali fallback (tidak dobel).
- Implementasi: kemungkinan `tungstenite` (sync) di thread khusus + channel dari cpal callback; **bukan** menambah runtime async besar. Reconnect/error aman; tidak ada sesi persisten.
- Latency benchmark prototipe: final 0,298–0,307 dtk setelah stream end; setup 0,23–1,11 dtk; interim muncul <5 ms setelah chunk; target realistis.
- Risiko: WebSocket API quota/free tier, frame/SSL, glitch jaringan; fallback wajib; unit test dengan mock WS server + live test dengan key user.

### 3.4 Wake verification selalu cloud
- Live aktif: Live final `[pre-roll + command]` → phrase matcher yang sudah ada (v0.12 phonetic/name-only + strict) → terima hanya jika frasa wake ditemukan; command = sisa transcript; jika phrase tidak ada → strict reject (hard-negative seperti v0.12).
- Live off/gagal: Groq batch pre-roll 3 dtk (paralel dengan batch command STT) → phrase matcher; fallback local bila cloud gagal.
- **Privasi:** pre-roll wake (3 dtk, berisi suara wake) selalu dikirim ke cloud saat verifikasi; user memilih ini; dokumentasikan di Settings hint, README, architecture. Jangan kirim audio lain di luar pre-roll/command.
- `wake_verify_cloud=off` tetap disediakan untuk user yang ingin lokal saja (menyimpang dari default pilihan user); hint menjelaskan konsekuensi latency.

---

## 4. Interim transcript & orb caption panel (P4)

### 4.1 Dashboard/composer
- Saat Live interim: teks abu-abu di composer/chat (bukan pesan final), final menggantikan interim dan auto-submit seperti voice v0.12.
- Final user text masuk chat seperti biasa; tidak ada panel orb saat dashboard.
- Jangan mengambil fokus keyboard saat interim update; tombol Mic/Stop tetap berfungsi; `Esc`/Stop membatalkan turn dan menutup Live WS.
- Speech AI text tidak ditambahkan ke chat (user memilih panel orb saja); `display` tetap chat seperti biasa.

### 4.2 Orb caption/bubble panel
- QML baru `overlay/components/OrbCaption.qml` (di samping `OrbBubble`), z di atas scene (user memilih tetap tampil di atas dokumen fullscreen), anchored ke orb dengan flip atas/bawah, lebar ≤360, maks ±6 baris, scroll, tanpa fokus keyboard.
- Konten:
  - Interim user (abu-abu, label "Kamu").
  - Final user singkat (label "Kamu", tetap tampil sampai AI mulai menjawab).
  - Teks `speech` AI saat TTS mulai (label "Xyrion"), seluruh teks di awal, auto-scroll; auto-hide 4 dtk setelah TTS selesai.
- Klik panel → buka chat/dashboard; tombol X kecil opsional; jangan menutupi orb; jangan menangkap klik di luar panel.
- API overlay baru: `orb` action `caption` (dan `caption_clear` atau caption dengan ttl), payload `{text, role: "user"|"assistant"|"interim", ttl_ms?, sticky?}`; backend worker mengirim:
  - interim dari STT Live (throttle ~100–200 ms agar QML tidak spam),
  - final user,
  - saat TTS mulai: `speech`,
  - saat TTS selesai/stop: clear/ttl.
- Panel tetap muncul saat overlay dokumen fullscreen (pilihan user) tetapi harus tidak menghalangi interaksi halaman; posisi auto-flip/clamp; jika menutupi, user bisa close panel (X). Bisa ditambahkan opsi hide-while-scene nanti tanpa mengubah default.
- TTS text juga dipakai untuk **bubble** di mode compact? Hanya overlay orb (window_mode=orb); compact fallback tetap label.
- Unit/QML smoke: caption show/update/clear, panjang/wrap/scroll, auto-hide, click opens dashboard, tidak mengganggu scene klik.

---

## 5. File & area yang akan disentuh

- Prompt/overlay: `src/backend/prompt.rs` (DISIPLIN AKSI v0.13), `src/backend/tools/mod.rs` (deskripsi `layar`/`overlay`/`tampilkan`), `src/backend/tools/overlay.rs`/`system.rs` (suffix result).
- STT: `src/stt.rs` (provider plan/fallback, Live WebSocket client/protocol, tests), `src/voice.rs` (record callback tee/chunks, wake flow, split_wake_command, config resolution), `src/backend/worker.rs` (parallel verification, stage timing, live events), `src/wake_runtime.rs`/`wake_train.rs` jika perlu.
- Config/UI: `src/config.rs` (`stt_live`, `wake_verify_cloud`, defaults/normalize), `src/ui/settings.rs` + `src/i18n.rs` (Primary STT/Live/Wake cloud + hints), `src/state.rs` (live interim, caption state).
- Overlay/QML: `overlay/shell.qml`, new `overlay/components/OrbCaption.qml`, `src/overlay.rs` (caption commands/events), maybe `src/ui/mod.rs` (forward interim/speech to overlay; click opens dashboard).
- Docs/tests: `README.md`, `docs/architecture.md`, `src/turn_log.rs`, tests (`src/stt.rs` mock WS, worker tests, qml smoke), `scripts/overlay_smoke.py` doc/caption, `plan-v0.13.md`.
- Dependencies: `tungstenite` (WebSocket sync) atau alternatif ringan; tidak menambah runtime async besar; review fitur TLS (rustls/native-tls) agar konsisten dengan reqwest rustls.

---

## 6. Fase kerja & acceptance

| Fase | Isi | Verifikasi |
|---|---|---|
| **P0** | Instrumentasi STT stage + baseline 5–10 ucapan voice/wake; simpan metrik | log `stt_ms`, `wake_verify_ms`, `live_*`; baseline provider |
| **P1** | Prompt/tool result anti-verifikasi overlay (no cap) | unit prompt string; live UI action: ≤2 tools, tanpa screenshot; screenshot descriptor warning |
| **P2** | Provider setting primary/fallback + Groq default + wake cloud verify/parallel + local fallback | unit fallback chain; live STT provider; wake log; latency turun; Settings tampil |
| **P3** | Gemini Live WebSocket: setup/stream/interim/final/timeout/fallback/per-utterance; split wake command; siempre cloud verify | mock WS tests; live Gemini key: final ≤1,5 dtk; fallback; wake dengan virtual audio; strict false-accept test |
| **P4** | Composer interim + orb caption + speech text + TTS lifecycle + click dashboard; panel above scene | QML smoke/caption; live voice + TTS; screenshot; auto-hide |
| **P5** | Full tests/fmt/smoke/doctor; docs/evidence; commit/CI/nightly v0.13; install/live acceptance | `cargo test --all-targets`, overlay smoke, real live STT measurement, doctor, user data preserved |

**Acceptance:**
1. "Tunjukkan ikon baterai" → **≤2 tool calls**, tidak ada screenshot setelah `overlay`, kursor tidak digerakkan "untuk memastikan"; jawaban ≤5 dtk (di luar LLM).
2. Voice/wake: final transcript **≤1,5 dtk** setelah speech end (Live), fallback batch saat Live gagal; respons awal ≤3 dtk di luar LLM; provider primary bisa diganti di Settings (default Groq) dan fallback terlihat.
3. Wake: selalu cloud verify (Live final atau Groq pre-roll); strict matcher v0.12 tetap menolak media/hard-negative; local fallback saat cloud mati; tidak ada repeat 2–3x.
4. Interim user tampil di composer/chat; final auto-submit; orb caption menampilkan interim/final user + teks `speech` AI, 6 baris/scroll, auto-hide 4 dtk, klik membuka chat; tetap di atas scene fullscreen.
5. TTS text terlihat saat mendengar; panel hilang setelah selesai/stop.
6. Tidak ada tool cap/guard baru; `999/1000` dan VAD 800 ms dipertahankan; model wake, DB, config, feedback bank user utuh.
7. Full tests + fmt + overlay smoke + doctor; dokumen/evidence; CI/nightly v0.13.

---

## 7. Risiko & catatan jujur

- **Gemini Live**: API key/quota free tier; WebSocket/gaya jaringan; setup 0,2–1,1 dtk dan timeout; fallback batch/local wajib. Model `gemini-transcribe-live-1` sudah diprototipe sukses di mesin ini (final 0,30 dtk), tetapi implementasi di app tetap perlu mock + live test.
- **Selalu cloud verify**: pre-roll wake 3 dtk dikirim ke cloud pada setiap wake; user memilih ini. Hint privasi wajib.
- **Live final vs command**: transcript Live mencakup pre-roll wake; `split_wake_command` harus diuji untuk varian "Hei Xyrion/Hey Seryjan" dan phrase-only; risiko salah potong/duplikasi.
- **Panel di atas fullscreen** (pilihan user) bisa menutupi sebagian dokumen; desain 6 baris/auto-hide/scroll/close; opsi hide saat scene bisa ditambahkan nanti.
- **TTS text** penuh di awal tidak sinkron per kata; user memilih ini; tidak perlu progres TTS.
- **Target ≤1,5 dtk** diukur dari speech end ke final; setup Live overlap saat bicara; jika setup telat/UCapan pendek, fallback batch 0,4 dtk masih di bawah target.
- **Screen context** ~1,8–2,4 dtk tetap ada dan tidak termasuk STT; "respons awal ≤3 dtk di luar LLM" harus diukur terpisah.
- **Provider primary** default Groq; jika user memilih Gemini, Live/Gemini bisa ~3 dtk batch fallback; tuning/perbandingan kualitas tetap perlu evaluasi user.
- **Tidak termasuk:** perubahan model wake, cap tool, auto-retrain, stop background service, perubahan dokumen overlay v0.12, atau memaksa screenshot overlay terlihat (pilihan user: prompt-only).

---

*Plan ini belum mengubah kode/config/DB. Menunggu perintah "kerjakan".*
