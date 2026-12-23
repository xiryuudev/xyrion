# Xyrion v0.14 — Plan: clipboard copy yang benar (Wayland), Edge TTS streaming, urutan provider TTS

**Status: PLAN ONLY (belum dikerjakan).** Basis v0.13 (`425a37c`). Dokumen ini hasil diagnosis + grilling dengan user; implementasi menunggu perintah "kerjakan".
Tidak ada perubahan kode/config/user-data yang dilakukan saat menyusun plan ini (probe sementara di `examples/` sudah dihapus, `Cargo.toml`/`Cargo.lock` kembali bersih).

---

## 0. Masalah yang dilaporkan (23 Des 2026)

### Bug A — Copy code block menghasilkan 1 byte (`'`)
User minta contoh kalimat "dalam bentuk code agar bisa copy". Xyrion membalas:

````
```text
Halo, senang bertemu denganmu. Apa kabar hari ini?
```
````

Klik tombol **Copy** di code block → clipboard (dan panel riwayat clipboard Noctalia) berisi **hanya `'`**. Bukti:

- Chat: pesan id `401` (user, 19:08:14) → id `402` (assistant, 19:08:24, isi tepat 62 byte, tanpa apostrof).
- `journalctl --user` XWayland 19:08:28: `new CLIPBOARD owner`, `got targets: ["UTF8_STRING", "text/plain;charset=utf-8", …]`, `CLIPBOARD set from X11`, lalu **`selection notify fail? CLIPBOARD`**.
- Noctalia log: 19:08:15 entri terakhir masih `latest_mime=image/png`; 19:08:31 menjadi `latest_mime=text/plain;charset=utf-8` (jadi ada yang ditulis, tapi isinya rusak/terpotong); 19:08:43 panel clipboard dibuka user.
- `arboard` (backend clipboard `egui`) diuji di sesi ini: `arboard set: ok`, dan **hanya terbaca dari Wayland selama proses owner hidup / jembatan berhasil**; X11→Wayland bridge yang gagal ditandai `selection notify fail? CLIPBOARD` tepat pada detik copy.

**Temuan inti:** jendela Xyrion sengaja dijalankan lewat **X11 (XWayland)** agar hide-to-tray + orb bekerja di niri (`src/ui/mod.rs:109–119`). Karena itu `egui-winit` membuat clipboard dengan *display handle X11* → jalur `arboard` X11; `smithay-clipboard` (Wayland asli) tidak dipakai (butuh `RawDisplayHandle::Wayland`). Jadi setiap `ui.ctx().copy_text()` harus melewati jembatan CLIPBOARD XWayland→Wayland.

Probe langsung di sesi ini (bukan teori): proses kecil dengan env persis mode X11 (`WAYLAND_DISPLAY` dihapus, `DISPLAY=:1`) **berhasil** menaruh teks penuh lewat `arboard`, dan `wl-paste` membacanya utuh **selama proses owner hidup**; setelah owner mati: `Selection owner destroyed, selection will be unset`. Artinya jembatan bisa bekerja, tapi rapuh dan bergantung proses owner — dan pada detik klik Copy, log mencatat `selection notify fail? CLIPBOARD` + entri clipboard Wayland menjadi `text/plain` rusak. Dua mekanisme yang mungkin: (a) jembatan gagal sesaat saat klik/fokus, (b) pembaca (Noctalia) menerima payload terpotong/encoding salah. Root cause pasti belum 100% terbukti, dan itu tidak menghalangi fix: menulis **langsung** ke Wayland + memverifikasi isi clipboard membuat hasilnya benar atau jujur gagal, apa pun penyebabnya.

### Bug B — TTS: Edge selalu error/fallback, dan bisa ~20 dtk
- Default config user tetap `voice.default_voice = "google:auto"` → suara Google Translate (robotik).
- Edge (kualitas bagus) sering gagal di app: log `tts-edge-failed: edge-tts helper error: 2 attempts failed: TimeoutError …` (18 Des 20:31, 20:35; 23 Des 18:49).
- Keluhan user: satu kalimat pendek bisa **~20 dtk**.
- Tapi `edge-tts` CLI langsung berhasil 0,9–2,2 dtk untuk kalimat yang sama.

**Akar masalah Edge (terbukti lewat benchmark):** helper persistent memakai `edge_tts.Communicate(...).save(out)`. `save()` menunggu seluruh stream selesai dan **kadang stalls**: teks 364 karakter terukur **32,31 dtk** pada satu run (run lain 0,9–1,5 dtk), sedangkan `.stream()` untuk teks yang sama **0,42–0,69 dtk sampai audio pertama, total 0,85–1,0 dtk** (182 chunk). Helper memberi timeout 10 dtk ×2 percobaan → 20 dtk → persis angka "~20 dtk" yang dilaporkan, lalu kode `skip_cli=true` **tidak mencoba CLI sama sekali** dan langsung jatuh ke Piper.

### Benchmark lengkap (diukur di mesin ini, 23 Des 2026)

| Jalur | Audio pertama | Total | Catatan |
|---|---:|---:|---|
| Edge `stream()` Ardi, kalimat 50 char | **0,39–0,74 dtk** | 0,55–0,92 dtk | proses helper hangat |
| Edge `stream()` Ardi, kalimat 50 char (proses baru) | 0,97–1,10 dtk | ~1,2 dtk | import Python ikut |
| Edge `save()` teks 364 char | — | 0,81–1,53 dtk (5/6 run) / **32,31 dtk** (1/6) | penyebab timeout |
| Edge per-sentence berurutan (helper hangat) | 0,78 / 0,75 / 0,79 dtk | 2,32 dtk (3 kalimat) | pola chunk yang direncanakan |
| ffmpeg decode MP3→WAV mono 22,05 kHz (1 kalimat) | — | 0,17–0,18 dtk (run hangat) / 0,88 dtk (run dingin) | biaya per chunk Edge di jalur playback |
| Google Translate TTS chunk | 0,68 dtk (kalimat 1, TLS baru) | 0,19 dtk (kalimat 2, koneksi hangat) | sudah chunked + streaming di v0.12 |
| Piper `id_ID-news_tts-medium` | — | **3,35–3,63 dtk** | lokal, terakhir |
| Gemini TTS `gemini-3.8-flash-lite-tts` (uji, **tidak dipakai**) | 3,80 dtk (streaming) | 5,18 dtk (unary) | free tier; user: limit ~10/hari → skip |

### Catatan kandidat TTS online gratis (untuk konteks keputusan; **tidak dikerjakan di v0.14**)
Sumber: [Gemini TTS docs](https://ai.google.dev/gemini-api/docs/speech-generation), [rate limits](https://ai.google.dev/gemini-api/docs/rate-limits), [perbandingan free tier 2026](https://audexum.com/blog/best-text-to-speech-api-free-tier-2026).

| Kandidat | Gratis | Suara ID | Catatan |
|---|---|---|---|
| **Edge TTS** (dipakai) | ya, tanpa key | Ardi/Gadis (sangat bagus) | tidak resmi; ~0,4–1 dtk setelah fix streaming |
| **Google Translate TTS** (fallback) | ya, tanpa key | 1 suara (robotik) | chunk ≤180 char |
| Gemini TTS | tertulis "free of charge" di docs, tapi limit TTS tidak dipublikasikan jelas; laporan user ~10/hari | 130 bahasa | **skip** (keputusan user) |
| Google Cloud TTS | 1 jt char WaveNet/bulan | bagus | butuh billing + API key → kandidat v0.15 |
| ElevenLabs | 10 rb char/bulan, kartu | bagus | limit kecil, butuh kartu |
| Audexum | 2.000 + 250/hari, tanpa kartu | klaim 33 bahasa | kualitas/lisensi belum diverifikasi |

---

## 1. Ringkasan keputusan (grilling)

| Topik | Keputusan |
|---|---|
| Copy code block | Tulis lewat helper **`wl-copy` (Wayland native)** lalu **verifikasi `wl-paste`**; `egui` copy tetap fallback. |
| Feedback copy | "Copied!" hanya jika verifikasi berhasil; gagal → toast error yang jujur (tidak diam-diam menyalin salah). |
| Cakupan copy | Code block **dan** tombol copy path di media viewer (kelas bug sama). |
| Urutan TTS | **Dropdown primary + dropdown urutan fallback** (satu sumber kebenaran: daftar provider berurutan). |
| Default order | **Edge → Google Translate → Piper** (`edge,google,piper`). |
| Gemini TTS | **Tidak ditambahkan** (limit free tier terlalu kecil). |
| Edge fix | **Streaming (bukan `save()`) + fallback CLI + sintesis per kalimat** dengan playback berkelanjutan. |
| Migrasi config | Sekali jalan otomatis: config lama tanpa `tts_order` → `edge,google,piper` (kecuali user jelas pilih Piper-only), disimpan sekali sehingga tidak berulang. |
| Voice Edge default ID | **`id-ID-ArdiNeural`** (male). |
| Warm-up Edge | Prewarm import + **satu sintesis buang** saat app start (bila online voice aktif); gagal = diabaikan. |
| Tidak diubah | VAD 800 ms, `max_tool_iterations=999`, `request_timeout_s=1000`, model LLM, prompt v0.13 (tanpa cap/guard baru), wake verification, bank memori/model, window backend X11 (tetap, karena tray/orb). |

---

## 2. Bug A — clipboard copy (P1)

### 2.1 Desain
Modul baru `src/clipboard.rs`:

```rust
pub enum CopyOutcome { WaylandVerified, EguiFallback, Failed(String) }
pub fn copy_text(egui_ctx: &egui::Context, text: &str) -> CopyOutcome;
```

Urutan:
1. **`wl-copy`** (`--type text/plain;charset=utf-8`, stdin = teks) bila `WAYLAND_DISPLAY`/`WAYLAND_SOCKET` ada dan binary ditemukan.
   **Penting (jebakan terukur):** `wl-copy` melakukan fork; proses anak mewarisi stdout/stderr. Memakai `.output()`/pipe membuat panggilan menggantung sampai clipboard diganti (probe ini hang >60 dtk). Jadi: `stdout(Stdio::null())`, `stderr(Stdio::null())`, tulis stdin, tutup, `wait()` parent dengan batas **400 ms** (terukur 33 ms).
2. **Verifikasi** `wl-paste --no-newline` dengan batas **1 dtk**, bandingkan **persis** dengan teks (terukur 7,8 ms). Berhasil → `WaylandVerified`.
3. Kalau `wl-copy`/verifikasi gagal → `egui_ctx.copy_text(text)` sebagai fallback (perilaku lama), outcome `EguiFallback` (tetap dianggap "terkirim", tanpa toast error, tapi log debug).
4. Kalau keduanya tidak mungkin (binary hilang & Wayland tidak ada) → `Failed`, UI menampilkan toast.

Detail perilaku:
- Bila `WAYLAND_DISPLAY` kosong (mis. sesi X murni), langsung langkah 3 (tanpa error).
- Teks kosong tidak menulis apa pun.
- Jangan log isi clipboard/teks (privasi); log hanya panjang + jalur.

### 2.2 UI
- `src/ui/markdown.rs::plain_code_block` (~1716): ganti `ui.ctx().copy_text(code.to_owned())` → `crate::clipboard::copy_text(ui.ctx(), code)`; label "Copied!" **hanya** saat `WaylandVerified`/`EguiFallback`; saat `Failed` → `overlay::push_toast(ctx, t("toast_copy_failed"), true)` (butuh `Ctx`; `plain_code_block` saat ini hanya menerima `&mut Ui` → renderer dialirkan `Option<&Ctx>`/`&Shared` dari `render`/`render_with_media`; bila `None` (mis. media viewer) → toast dilewati, cukup label kembali normal).
- `src/ui/media.rs` (~1764) tombol copy path memakai helper yang sama.
- i18n baru: `toast_copy_failed` (EN "Copy failed — clipboard not updated", ID "Gagal menyalin — clipboard tidak berubah"); label `copied`/`copy` di media viewer sudah ada.
- `src/lib.rs`: `pub mod clipboard;`
- Doctor: check `wl-copy`/`wl-paste` (status warn + hint `install wl-clipboard`, karena copy code tetap berfungsi via fallback egui tapi bisa tidak terlihat di clipboard manager Wayland).

### 2.3 Acceptance
- Klik Copy pada code block berisi kalimat panjang → `wl-paste --no-newline` **sama persis** (byte-per-byte), panel Noctalia menampilkan teks lengkap.
- Simulasi gagal (`PATH` tanpa `wl-copy`, atau `WAYLAND_DISPLAY` dihapus) → toast error, tidak ada label "Copied!" palsu.
- Unit test: pemilihan strategi berdasarkan env/binary (pure function), normalisasi/komparasi teks, dan teks kosong. Test yang butuh sesi Wayland nyata **skipped** di CI bila `WAYLAND_DISPLAY`/binary tidak ada.
- Bukti live: screenshot dialog code block + `wl-paste` + entri Noctalia; simpan di `/tmp/xyrion-v014/`.

---

## 3. Bug B — Edge TTS: streaming per kalimat (P2)

### 3.1 Helper Edge baru (`src/voice.rs`, `EDGE_BRIDGE_SCRIPT`)
Perubahan pada helper Python:
1. **Pakai `.stream()`**, tulis chunk MP3 ke file sambil jalan (`f.write(chunk['data'])`, flush tiap chunk), kirim `{"ok": true}` setelah `audioStreamEnd`. Ini menghilangkan stall `save()` (32 dtk → ~1 dtk).
2. Satu percobaan per request dengan timeout **15 dtk** (bukan 2×10 dtk); error service tetap dilaporkan cepat.
3. Dukung parameter `rate` dari `voice.tts_speed` (Edge menerima `rate="+10%"`); `1.0` → `+0%`.
4. Respons tetap JSON per baris (protokol lama: `{voice,text,out}` → `{ok}` / `{ok:false,error}`), jadi Rust hanya perlu menyesuaikan timeout + rate.

### 3.2 Sintesis per kalimat + playback berkelanjutan
Refactor kecil dari pipeline Google (sudah streaming) menjadi generik:

- `split_tts_chunks(text, EDGE_TTS_MAX_CHARS=180)` (fungsi yang sudah ada) → 1–N chunk per balasan.
- Generalisasi `spawn_google_producer` → `spawn_tts_producer(shared, chunks, ffmpeg, fetch_fn)` dengan `fetch_fn(chunk) -> Result<Vec<u8> /* mp3 */, String>`; Edge: kirim request ke helper (serialized oleh mutex bridge), tunggu `{"ok"}`, baca mp3 file, verifikasi bukan kosong → bytes; Google: HTTP seperti sekarang.
- Generalisasi `GoogleChunkMsg`/`GoogleChunkAudio`/`play_google_stream_via_cpal` → tipe netral (`TtsChunkMsg`, `TtsChunkAudio`, `play_chunk_stream_via_cpal`), perilaku sama: audio pertama diputar langsung, chunk berikutnya menyambung di stream cpal yang sama, tanpa jeda download.
- Aturan fallback seragam: error **sebelum** audio pertama → boleh fallback ke provider berikutnya; error **setelah** audio mulai → selesai anggun (jangan bicara dua kali). Ini yang sekarang hanya ada di jalur Google; Edge harus ikut aturan ini (dengan streaming, Edge kini punya fase "sebelum audio").
- `is_cancelled(shared)` tetap dicek setiap 25 ms (barge-in/`xyrion stop` tetap instan).
- **ffmpeg per chunk** (MP3→WAV mono 22,05 kHz) berjalan di producer thread, bukan setelah audio pertama; terukur 0,17–0,18 dtk per chunk (0,88 dtk saat dingin), jadi audio pertama ≈ synth 0,4–0,8 dtk + decode ≈ **0,6–1,0 dtk** — masih di bawah target 1,5 dtk.
- `EDGE_HELPER_TIMEOUT` 26 dtk → **15 dtk per chunk**; `EDGE_CLI_TIMEOUT` 25 dtk → **15 dtk**; **hapus `skip_cli`** untuk timeout (CLI dicoba bila helper gagal sebelum audio; dengan chunk pendek, biayanya kecil).

### 3.3 Warm-up
`prewarm_edge`: setelah `ensure_edge_bridge`, jalankan **satu sintesis buang** (teks `"Halo."`, voice default locale) ke temp file lalu hapus; error diabaikan. Tujuan: koneksi TLS/WSS + sesi Edge siap, sehingga balasan pertama tidak 1,7–4 dtk. Tidak ada setting baru (keputusan user); tidak mengirim data user (teks tetap).

### 3.4 Acceptance
- `XYRION_TTS_DEBUG=1` menampilkan `xyrion tts: edge first audio ready at +Nms`; kalimat 40–60 char → **N ≤ 1500 ms** (target), balasan 3 kalimat → audio pertama ≤1,5 dtk, total wajar.
- Tidak ada lagi `tts-edge-failed` untuk balasan normal (uji 10 balasan beruntun: 0 fallback; uji teks 300+ char: 0 timeout).
- Simulasi gagal: `voice.edge_binary=/bin/false` → fallback ke Google lalu Piper, tanpa bicara ganda.
- Latensi Google tetap (chunk sudah streaming) dan Piper tetap terakhir.

---

## 4. Urutan provider TTS + settings (P3)

### 4.1 Config (`src/config.rs`)
```
[voice]
# Urutan provider TTS; yang pertama = primary. Nilai: edge, google, piper.
tts_order = "edge,google,piper"
```
- Field baru `VoiceConfig.tts_order: Option<String>` (`None` = config lama → migrasi).
- `effective_tts_order(&VoiceConfig) -> Vec<TtsProvider>`: parse, lowercase, trim, buang duplikat/nilai tak dikenal; kosong → default. `None` → `default_order_for(voice)` (Piper-only bila voice terpilih piper:* dan tidak ada voice online; selain itu `edge,google,piper`).
- Migrasi di `Config::ensure` (jalur GUI) **dan** saat Settings reload: bila `tts_order.is_none()` → set nilai efektif sesuai aturan di atas, `save()` sekali (dengan backup config otomatis yang sudah ada), lalu tidak pernah lagi.
- Voice id tetap: `default_voice` menentukan suara untuk provider-nya; provider lain memakai default bahasa:
  - `edge` → `edge_default_voice(language)` (id → **`id-ID-ArdiNeural`**, en → `en-US-AriaNeural`, lainnya → entri `EDGE_VOICES` pertama untuk bahasa itu);
  - `google` → `google:<normalized language>` (mekanisme `google:auto` sekarang);
  - `piper` → model lokal `tts_model`/default.
- `ResolvedVoice` tetap; tambah `resolve_chain(voice, paths, language) -> Vec<ResolvedVoice>` dan `speak_inner` menjalankan chain dengan aturan played-before-fallback.

### 4.2 Settings UI (`src/ui/settings.rs`, bagian Voice/TTS)
- **TTS utama (primary)**: combo `Edge (online)` / `Google Translate (online)` / `Piper (lokal)`; menulis elemen pertama `tts_order`.
- **Urutan fallback**: combo preset: `Edge → Google → Piper`, `Google → Edge → Piper`, `Edge → Piper`, `Google → Piper`, `Piper saja`, plus `Custom (dari config)` bila daftar tidak cocok preset; menulis seluruh `tts_order`.
- Voice dropdown yang ada tidak berubah; tambah hint kecil: "Suara yang dipilih dipakai saat provider-nya dicoba."
- `normalize()`: trim/lowercase/validasi `tts_order`, sinkronkan bila perlu; test EN+ID key i18n (pola test yang sudah ada).
- `SettingsChanged` tetap memicu `prewarm_edge` (worker.rs:1178) sehingga ganti provider langsung hangat.

### 4.3 Acceptance
- Default config baru = `edge,google,piper`; migrasi config user (saat ini `google:auto`, `language_voices={}`) menghasilkan `tts_order="edge,google,piper"` **sekali**, `default_voice` tetap `google:auto` (Google tetap jadi suara fallback), dan suara utama harian jadi Ardi.
- Mengubah primary ke Google → balasan berikutnya memakai Google, Edge tidak dipanggil.
- `piper` saja → tidak ada request jaringan (bisa diverifikasi log).
- Setelah app restart, setting persist.

---

## 5. File & area yang akan disentuh

| File | Perubahan |
|---|---|
| `src/clipboard.rs` (baru) | helper `wl-copy`+verifikasi, fallback egui, unit test |
| `src/lib.rs` | `pub mod clipboard;` |
| `src/ui/markdown.rs` | `plain_code_block` pakai helper + feedback jujur + toast; renderer meneruskan `Option<&Ctx>` |
| `src/ui/media.rs` | tombol copy path pakai helper |
| `src/i18n.rs` | `toast_copy_failed`, label TTS order/primary, hint |
| `src/voice.rs` | helper streaming, chunk per kalimat, pipeline playback generik, `resolve_chain`, `edge_default_voice`, rate, prewarm sintesis, timeout baru |
| `src/config.rs` | `tts_order`, `effective_tts_order`, migrasi di `ensure`, test |
| `src/ui/settings.rs` | dropdown primary + urutan fallback, normalize, test EN/ID |
| `src/doctor.rs` | check `wl-copy`/`wl-paste`; pesan edge-tts bila helper gagal |
| `docs/architecture.md`, `README.md` | dokumentasi fitur + angka benchmark |
| `plan-v0.14.md` | status PLAN → IMPLEMENTED saat rilis |

Tidak disentuh: prompt v0.13, `src/backend/prompt.rs`, VAD/`src/voice.rs` bagian recording, model/bank/feedback, `overlay/` QML (kecuali tidak ada perubahan), workflow CI (kecuali perlu).

---

## 6. Fase kerja & acceptance

| Fase | Isi | Gate |
|---|---|---|
| **P0** | Reproduksi & rekam bukti (clipboard gagal, log Edge, benchmark) | bukti di `/tmp/xyrion-v014/EVIDENCE.md` |
| **P1** | `src/clipboard.rs` + markdown/media + i18n + doctor + test | copy verified di app + test hijau |
| **P2** | Helper Edge streaming + chunk per kalimat + playback generik + timeout/CLI + prewarm | 10/10 balasan tanpa fallback; first audio ≤1,5 dtk (debug log) |
| **P3** | `tts_order`, `resolve_chain`, migrasi, settings dropdown, test | migrasi sekali; 3 preset berperilaku benar |
| **P4** | Docs + update evidence + `cargo fmt`, `cargo test --all-targets`, doctor | semua hijau |
| **P5** | Commit, push, CI hijau, nightly publish, install nightly, jalankan app, verifikasi live (copy + TTS) | CI success + evidence live |

**Definition of done:** `cargo fmt --check` bersih; 501+ lib test hijau (0 failed, 7 ignored tetap); `cargo test --all-targets` hijau; doctor tanpa fail; app nyata memakai config user (tanpa reset); copy code block → `wl-paste` persis; TTS harian Edge Ardi dengan first audio ≤1,5 dtk; fallback Google/Piper terbukti; CI `success`; nightly terpasang.

---

## 7. Risiko & catatan jujur

1. **Edge TTS tidak resmi** — Microsoft bisa mengubah/memblokir kapan saja; karena itu Google Translate tetap fallback kedua dan Piper terakhir. Tidak ada jaminan SLA.
2. **Copy: root cause pasti belum 100% terbukti** (payload rusak di jembatan XWayland atau saat dibaca clipboard manager), tapi fix tidak bergantung pada teori itu: menulis langsung via Wayland + verifikasi akan benar apa pun penyebabnya, dan bila gagal kita jujur (toast), bukan "Copied!" palsu. Catatan: probe `arboard` X11-only sempat **berhasil** terbaca (selama owner hidup), jadi perbaikan ini juga menutup kasus "owner sudah mati sebelum pembaca mengambil".
3. **Verifikasi clipboard menyinkron di thread UI** — dibatasi keras (≤400 ms + ≤1 dtk). Diterima karena hanya saat klik Copy; jika terukur mengganggu, verifikasi dipindah ke thread + toast asinkron.
4. **Streaming playback** menggabungkan banyak chunk ke satu stream cpal; resampling per chunk harus konsisten (Google: 24 kHz; Edge: ffmpeg → 22.050 Hz mono seperti sekarang). Perlu test integrasi mock producer (tanpa jaringan) untuk memastikan urutan & total sampel benar.
5. **Migrasi config** hanya menulis kunci `tts_order`; `default_voice` user tidak diubah. Bila user ingin Google sebagai primary, tinggal pilih di dropdown (tidak ada migrasi ulang karena `tts_order` sudah ada).
6. **Angka latensi bergantung jaringan** (Edge server Microsoft). Target 1,5 dtk adalah target lokal hari ini, bukan jaminan.
7. **Tidak ada perubahan prompt/tool-cap** — v0.14 murni dua bug + UX provider.

---

## 8. Evidence plan (`/tmp/xyrion-v014/EVIDENCE.md`)

- Clipboard: transcript `wl-paste` (media type + byte length + sha256 teks), entri Noctalia (screenshot), toast gagal saat simulasi, test log.
- TTS: `XYRION_TTS_DEBUG=1` log `edge first audio ready at +Nms` (10 balasan), `grep tts-edge-failed` = kosong, log fallback saat `edge_binary=/bin/false`, benchmark `edge_tts.stream()` vs `save()`.
- Config: diff `config.toml` sebelum/sesudah migrasi (tanpa API key), isi `tts_order`.
- Build: `cargo fmt --check`, `cargo test --all-targets` (ringkasan), `xyrion doctor`, CI run id, nightly SHA-256 + `--version`.
