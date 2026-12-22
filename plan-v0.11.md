# Xyrion v0.11 — Plan: to-the-point, thinking off, wake feedback, screen context

**Status: SHIPPED v0.11 (22 Des 2026) — implemented, tested, CI green, nightly installed; sisa uji lapangan user (chat WhatsApp/false-trigger toast).** User menyetujui plan dan berkata "kerjakan".

Dasar: keluhan user 22 Des 2026 + jawaban grilling (semua keputusan di bawah). Repo: `xyrion`, branch `main`, melanjutkan v0.10 (commit `20c51a9` + fix `13f41ef` + docs `75d8c53`).


---

## Status implementasi (22 Des 2026, 18:xx)

| Fase | Status | Bukti |
|---|---|---|
| P0 turn diagnostics | ✅ | `src/turn_log.rs` + `logs/turn.jsonl` (kind, duration, tool calls, reasoning_tokens, thinking_off, screen_*), test rotasi/JSON line. |
| P1 thinking-off | ✅ | `reasoning_is_off` dipakai semua body; worker tidak menerima/menyimpan reasoning saat off; UI menyembunyikan live+historical Thinking; test reasoning-off (enable_thinking=false di semua request, thinking kosong, log flags) dan reasoning-on (thinking tetap ada). |
| P2 wake feedback | ✅ | `wake_listening_active` menampilkan orb listening selama verifikasi; reject memanggil `hide_orb` + overlay toast 1.2 dtk; test mapping; toast hanya orb mode, tidak mengganggu scene aktif. |
| P3 screen context | ✅ | Modul `screen_context`, capture full screen + pointer (niri), suspend overlay 400 ms, JPEG 1280×720 q80, prompt prefix, attach request pertama saja, OCR fallback vision=false, temp delete, config `[screen]`, Settings UI + i18n; test JPEG/prompt/log/config + live temp-app mock LLM (image + prefix terkirim, turn log `screen_attached:true`, file temp terhapus). |
| P4 prompt discipline | ✅ | Section "DISIPLIN AKSI" + `layar` description; cap 999/1000 tidak diubah; test prompt memuat aturan. |
| P5 release | ✅ | `cargo test --all-targets`: **486 lib passed, 0 failed, 7 ignored + 2 bin passed**; `cargo fmt` bersih; `xyrion selftest` PASS (27 tool); commit `c237330` + docs `76a68bd`; CI run `51052858641` **success**; nightly published `2026-12-22T12:09:31Z`, artifact SHA-256 OK, installed ke `~/.local/bin/xyrion` (backup local v0.11); app running hidden orb mode; `doctor` 26 ok / 1 warn / 0 fail / 1 skip; DB 279 messages max 300 integrity ok; wake model 16:50 preserved. |

**Live evidence (22 Des):**
- Screen context + real provider (temp app/data, voice off, real API): turn log `screen_attached:true`, `screen_capture_ms:1492`, `thinking_off:true`, `reasoning_tokens:0`; assistant menjawab **"Window aktif saat ini berjudul Xyrion"** dengan benar. Request berisi `data:image/jpeg;base64` + prefix window/kursor; file screenshot temp terhapus; `enable_thinking:false` di request utama & memory extraction.
- Prompt-only safe UI action: "Buka aplikasi Files (Nautilus)" → **2 tool calls** (`app_kontrol`, `layar`), 7,6 dtk, Nautilus terbuka; tidak ada scroll/baca/summarize tambahan.
- Wake feedback (virtual PipeWire source + clip wake baru): orb **"Mendengarkan…" terlihat pada poll pertama** (<~0,2 dtk) saat wake terdeteksi; screenshot `/tmp/xyrion-v011-shots/wake-orb-live.png`. Stop setelah screenshot (verifikasi tidak diselesaikan pada uji ini).
- Model wake user sudah **retrained 22 Des 16:50**: threshold 0.90, recall 0.8, far recall 1.0, FP 0, gate ON + high_conf_bypass; 134 klip sesi 3-jarak (40 positif + negatif). Ini menggantikan model lama 05:44.
- OCR fallback live (`vision=false`, temp app): `screen_attached:false`, `screen_ocr:true`, answer **"Teks besar yang terlihat di layar adalah XYRION"**; capture+OCR 7,3 dtk (fallback jarang; profil normal vision=true).
- Settings screenshot: `/tmp/xyrion-v011-shots/settings-screen-crop2.png` (Screen context: auto every foreground turn, max width 1280, JPEG 80, pointer, OCR fallback; AI/LLM limits tetap 999/1000).
- Test live belum: toast false-trigger rejection (butuh deteksi hard-negative yang lolos skor, tidak deterministik) dan "Buka chat Hafiz Simpati" pada WhatsApp (user-specific); keduanya diserahkan ke user setelah nightly terpasang.
- **Release:** CI `51052858641` success (dependensi sempat macet di run pertama, lalu sukses di run kedua); nightly `2026-12-22T12:09:31Z` terpasang.


---

## 0. Ringkasan keluhan → target

| # | Keluhan user (screenshot) | Akar yang ditemukan | Target v0.11 |
|---|---|---|---|
| 1 | Disuruh "Buka chat Hafiz Simpati" tapi AI malah scroll/baca isi chat, thinking 150 dtk, tidak to the point | `max_tool_iterations = 999` + `request_timeout_s = 1000` (tidak diubah); prompt tidak punya aturan disiplin aksi; tool description tidak membatasi scroll/read; tidak ada konteks layar awal sehingga AI mencari-cari | Prompt-only discipline + screenshot awal supaya AI tidak perlu eksplorasi; cap global **tetap 999/1000**; tidak ada guard/timeout baru (keputusan user) |
| 2 | Blok "Thinking · 150s" panjang padahal Reasoning effort = None | Provider **mendukung** `enable_thinking:false` (probe: `reasoning_tokens=0`, termasuk tools+SSE), jadi ada jalur request/UI yang belum menegakkan off atau menampilkan reasoning lama | Audit semua jalur request, paksa `enable_thinking:false`, buang `reasoning_content` dari UI+history saat off, tampilkan status langkah saja |
| 3 | Wake tidak memberi tanda apa pun; orb baru muncul setelah AI thinking | `sync_orb()` sengaja menyembunyikan orb selama `wake_verifying` (Listening/Thinking/Executing) | Orb "Mendengarkan…" **langsung** saat wake; setelah verifikasi lolos transisi "Mikir…"; false trigger hide ≤1 dtk + toast |
| 4 | AI tidak tahu isi layar, jadi perintah tidak jelas ("buka chat materi TI") ditafsirkan ngawur | Tidak ada screenshot per turn; `layar` baru dipanggil setelah AI mulai thinking | Screenshot otomatis setiap turn foreground, ditempel ke request **sebelum** thinking; overlay orb disembunyikan ~0,4 dtk saat capture; gambar tidak disimpan |

---

## 1. Keputusan yang sudah disepakati (grilling)

| Topik | Keputusan |
|---|---|
| Cap tool/turn | **Tidak diubah**: `max_tool_iterations=999`, `request_timeout_s=1000` tetap. Tidak ada guard/timeout baru (prompt-only). |
| Disiplin aksi | Prompt-only. Untuk perintah aksi UI: screenshot awal + `find`/OCR untuk cari target + **satu** klik/fokus + **satu** screenshot verifikasi. **Dilarang** scroll/ketik/baca isi/summarize kecuali diminta eksplisit. |
| Target tidak terlihat | Fokus/launch app yang relevan kalau jelas dari konteks layar, cari **sekali**, lalu tanya user kalau tetap tidak ketemu. |
| Thinking off | **Sembunyikan total** (UI + history), audit request; **jangan ganti model** apa pun. |
| Wake orb | Orb langsung "Mendengarkan…" saat wake (app cukup di tray); false trigger → orb hilang ≤1 dtk + overlay toast 1,2 dtk "Bukan panggilan — diabaikan". Wake hanya saat app berjalan di tray (bukan setelah Quit). |
| Screenshot per turn | **Setiap turn user foreground** (teks, voice, wake/hotkey). Bukan background job. |
| Privasi screenshot | Boleh dikirim ke provider LLM aktif (`api.openkodo.ai`), user sadar konsekuensinya. |
| Format screenshot | Full screen monitor utama, downscale ~1280×720 JPEG q80, overlay/orb disembunyikan, **pointer mouse ditampilkan**, tidak disimpan ke DB/history. |
| Fallback vision | Kalau `vision=false`/provider menolak gambar: kirim OCR teks layar + judul window sebagai teks; beri tahu sekali di Activity/status. |
| Waktu capture | Tepat sebelum request LLM pertama pada turn; overlay/orb disembunyikan ~0,4 dtk; full screen termasuk window Xyrion kalau terbuka; overlay kembali setelah capture. |
| Penyimpanan capture | File sementara di cache, langsung dihapus setelah di-encode; tidak masuk DB/history. |
| Rilis | **v0.11 nightly** (feature release) + docs/evidence; CI + install seperti v0.10. |
| Kalau prompt-only gagal | Laporkan bukti + opsi; **jangan tambah guard/timeout tanpa izin**. |
| Kursor | Tampilkan pointer di screenshot (niri `--show-pointer true`) supaya AI tahu yang sedang ditunjuk. |

**Bukan bagian plan ini:** mengubah cap global, menambah hard guard/timeout, ganti model/provider, background service setelah app di-Quit, menyimpan screenshot jangka panjang, screenshot untuk background job, blur area sensitif.

---

## 2. Fakta teknis yang sudah dicek

- Config live: `max_tool_iterations = 999`, `request_timeout_s = 1000`, `reasoning_effort = "none"`, profil aktif `deepseek / deepseek-v4.1-flash-1214`, `supports_tools=true`, `vision=true`, endpoint `https://api.openkodo.ai/v1`.
- `build_request_body()`/`build_stream_request_body()` di `src/backend/llm.rs` sudah memetakan `"none"` → `enable_thinking:false` (tanpa `reasoning_effort`). Probe langsung provider: `enable_thinking:false` → `reasoning_tokens=0`, termasuk request dengan tools dan SSE. Artinya masalah "thinking muncul" kemungkinan bukan provider, tetapi jalur request/UI atau sesi lama → wajib audit.
- `src/ui/chat.rs` menampilkan live thinking dari `snap.thinking` dan blok thinking pada pesan (`msg.thinking`) tanpa melihat setting reasoning; `src/backend/worker.rs` menerima delta reasoning lewat `on_reasoning` selama `!background`, belum melihat setting off.
- `src/overlay.rs::sync_orb()` menyembunyikan orb saat `wake_verifying` dan state `Listening/Thinking/Executing`; ini penyebab wake terasa bisu.
- `layar::capture(path, focused_window, hide_overlay)` sudah bisa screenshot via niri, suspend overlay 1,5 dtk, dan menunggu file; saat ini `--show-pointer false`. Belum ada pipeline downscale/JPEG/auto-attach.
- `llm::OutgoingMessage::user_with_images()` + `VisionAttachment` sudah ada; `worker.pending_images` hanya dipakai tool round (`baca_file`/`layar`), belum ada gambar yang ditempel ke pesan user pertama turn.
- History chat hanya menyimpan role+content; belum ada kolom gambar → screenshot baru tidak akan masuk DB kalau hanya dilampirkan ke request.
- `src/backend/prompt.rs` belum punya aturan "lakukan hanya yang diminta / jangan scroll-baca-summarize" yang eksplisit.
- Skill `computer_use` dan tool `layar` dipakai AI untuk aksi UI; perlu update deskripsi/prompt agar aksi minimal.

---

## 3. Desain solusi

### 3.1 Thinking off (P1)

**Tujuan:** saat `reasoning_effort` bernilai `none/off/disabled`, tidak ada blok Thinking, tidak ada reasoning_content yang masuk UI/history, dan semua request benar-benar meminta thinking off.

Perubahan:
1. **Helper tunggal** di `src/backend/llm.rs` (atau config): `reasoning_is_off(profile)`; expose untuk worker/UI. Semua request path (blocking, streaming, tool round, background job, memory extraction) memakai `build_request_body`/`build_stream_request_body` yang sudah mengirim `enable_thinking:false`.
2. **Worker:** `accept_reasoning = !background && !reasoning_is_off(profile)`; callback `on_reasoning` langsung return kalau off; `outcome.thinking` tidak disimpan ke state.
3. **UI chat:** live thinking hanya dirender kalau reasoning off = false; blok `msg.thinking` lama disembunyikan saat off; ganti dengan indikator langkah/tool yang singkat.
4. **Audit test:** unit test baru memastikan body blocking & stream (termasuk dengan tools/vision) berisi `enable_thinking:false` untuk profil `none`; test bahwa reasoning delta diabaikan saat off; test UI/state tidak menyimpan reasoning.
5. **Instrumentasi:** log `logs/turn.jsonl` mencatat `reasoning_tokens` (angka saja, tanpa isi) + `thinking_off`; dipakai untuk verifikasi lapangan.
6. **Kalau audit menemukan jalur yang lupa:** perbaiki jalur itu, bukan menambah model/parameter baru. Sesuai keputusan user, model tidak diganti.

Acceptance: setting Reasoning effort = None → tidak ada blok Thinking, `reasoning_tokens` 0 di log/usage, respons tetap normal.

### 3.2 Wake feedback (P2)

**Tujuan:** wake dari tray selalu memberi tanda orb instan; false trigger tidak mengganggu.

Perubahan:
1. `src/overlay.rs::sync_orb()`:
   - Jangan suppress state `Listening` saat `wake_verifying`. Tampilkan orb `listening` dengan label "Mendengarkan…" segera setelah `WakeDetected` (target <500 ms; overlay sudah prewarm).
   - Selama verifikasi, pertahankan label listening (jangan "Mikir…" dulu).
   - Setelah verifikasi lolos → `wake_verifying=false` → state Thinking → orb "Mikir…".
2. Reject path (`handle_verified_wake_reject`): `wake_verifying=false`, state Idle → orb hide; tambahan toast overlay 1,2 dtk "Bukan panggilan — diabaikan" (native `overlay::toast`, fallback Activity/app toast); tidak boleh memanggil LLM/TTS.
3. Pastikan wake saat app hidden/tray: `ensure_started` overlay + `orb_show` berjalan tanpa memunculkan window; fallback compact hanya jika overlay mati (tetap ada feedback).
4. Test: pure logic `orb_should_show(wake_verifying, state)`; integration event sequence `WakeDetected → orb listening → verification accepted/rejected`; manual tray wake di live.

Acceptance: wake dari tray → orb muncul <500 ms; wake phrase-only accepted → orb "Mikir…"; false trigger → hilang ≤1 dtk + toast, tidak ada pesan user baru.

### 3.3 Screenshot otomatis per turn (P3)

**Tujuan:** setiap turn foreground mengirim konteks layar **sebelum** LLM thinking, tanpa menyimpan gambar.

Pipeline baru (modul `src/backend/screen_context.rs`, dipanggil worker):
1. **Capture:** `layar` capture full screen dengan `--show-pointer true`; overlay/orb `suspend(400)` + tunggu ~100 ms; path sementara `~/.cache/xyrion/screenshots/turn-<id>.png`.
2. **Encode:** resize ke lebar maksimum 1280 (tinggi proporsional), JPEG q80; base64 data URL; hapus file asli + file sementara segera setelah encode.
3. **Metadata:** `layar::screen_info()` + window aktif (judul/app-id) + posisi kursor; masukkan sebagai teks konteks (bukan gambar hanya jika vision gagal).
4. **Attach:** worker `run_turn_inner` sebelum loop LLM (hanya `!background`): kalau `cfg.screen.auto_context` dan profil vision, panggil `OutgoingMessage::user_with_images(user_text, &[data_url])` untuk pesan user pertama; gambar tidak dimasukkan ke `history_msgs`/DB. Kalau vision=false: pakai `layar::ocr_image()` → teks OCR + window title sebagai prefix teks; catat Activity sekali per sesi ("Model tanpa vision: konteks layar dikirim sebagai teks OCR").
5. **Config baru `[screen]`:** `auto_context = true`, `max_width = 1280`, `jpeg_quality = 80`, `hide_overlay_ms = 400`, `include_pointer = true`, `ocr_fallback = true`. Settings UI + i18n + normalisasi; toggle untuk mematikan; copy peringatan "screenshot dikirim ke provider".
6. **Kegagalan capture:** jangan gagalkan turn; log + lanjut tanpa gambar.
7. **Background job:** skip (hanya turn user foreground, sesuai keputusan).
8. **Efek samping yang diterima:** orb berkedip ~0,4 dtk tiap turn, tambahan ~0,5–1 dtk + token gambar per turn; diukur di acceptance.
9. **Prompt:** pesan user diberi prefix konteks:
   ```
   [Konteks layar otomatis — diambil <waktu>, window aktif: <judul>, kursor: <x,y>]
   Gunakan konteks ini hanya untuk memahami target yang diminta. Jangan membaca/meringkas isi layar kecuali user minta.
   ```
10. **Test:** unit encode/resize/cleanup; mock LLM server menerima `image_url` di request pertama; `vision=false` menerima teks OCR; config off = tidak capture; screenshot tidak ada di DB/history; temp file terhapus.

Acceptance: setiap turn foreground menghasilkan log `screen_attached=true` / fallback OCR; perintah tidak jelas terbantu; tidak ada file screenshot tersisa setelah turn.

### 3.4 Prompt-only discipline (P4)

**Tujuan:** AI berhenti setelah aksi yang diminta; tidak scroll/baca/summarize/eksplorasi di luar perintah.

Perubahan (semua prompt/deskripsi, tanpa guard):
1. `src/backend/prompt.rs` — section baru "Disiplin aksi":
   - Lakukan **hanya** yang diminta. Untuk perintah aksi UI: satu fokus/klik/ketik yang diperlukan + satu screenshot verifikasi; lalu **berhenti**.
   - Jangan scroll, membaca isi, atau meringkas isi layar kecuali user meminta eksplisit.
   - Jangan melakukan aksi tambahan "sekalian" (buka tab lain, cek isi chat, baca pesan, dsb).
   - Kalau target tidak terlihat: cari sekali; kalau tidak ada, tanya user; jangan menebak/scroll berulang.
   - Kalau user memberi perintah tidak jelas, gunakan screenshot awal sebagai konteks dan tanya hanya jika target tetap ambigu.
   - Contoh benar/salah singkat (buka chat → fokus/klik → verifikasi → jawab; bukan scroll daftar chat).
2. Tool descriptions (`layar`, browser/computer_use di prompt) — tegaskan `ocr/find/screenshot` untuk mencari target, bukan untuk membaca/menyimpulkan isi; `scroll` hanya jika user minta.
3. **Tidak** menambah guard, cap, timeout, atau approval baru. Config 999/1000 tetap.
4. Prompt harus tetap ringkas: aturan disiplin ditempatkan dekat bagian tool/aksi; jangan menambah 10 KB.
5. Acceptance/eval manual: 5 skenario aksi UI (buka chat existing, buka app belum terbuka, buka halaman web, tanya isi layar (boleh baca), perintah ambigu) + skenario tugas panjang (boleh banyak langkah). Catat jumlah tool call/durasi/aksi ekstra di `logs/turn.jsonl`.
6. Kalau evaluation menunjukkan AI masih scroll/baca ekstra: **stop**, laporkan bukti + opsi guard ringan (sesuai keputusan user), jangan implementasi guard sendiri.

Acceptance: "Buka chat Hafiz Simpati" ≤10 dtk, ≤3 tool call, tidak scroll/baca isi/summarize; perintah analisis/panjang tetap bisa banyak langkah.

### 3.5 Instrumentasi & evaluasi (P0)

- Tambah `logs/turn.jsonl` (bukan DB): `turn_id`, `kind` (text/voice/wake/job), `started_at`, `duration_ms`, `tool_calls`, `tool_names` (ringkas), `screen_attached`, `screen_fallback`, `capture_ms`, `reasoning_tokens`, `thinking_off`, `final_state`, `abort_reason`. Tanpa isi screenshot/percakapan.
- Log ini dipakai untuk membuktikan acceptance (bukan mengandalkan perasaan).
- Script evaluasi manual `scripts/acceptance_v011.md` berisi daftar perintah + expected (tidak wajib script otomatis di awal; bisa jadi test manual).

---

## 4. Urutan kerja (saat user bilang "kerjakan")

| Fase | Isi | File utama | Output |
|---|---|---|---|
| **P0** | Baseline & instrumentasi: log request reasoning, turn metrics, reproduksi 2 keluhan | `worker.rs`, `llm.rs`, config/log | log baseline + bukti thinking/aksi |
| **P1** | Thinking off: audit body, suppress reasoning, hide UI/history, test | `llm.rs`, `worker.rs`, `ui/chat.rs`, tests | no Thinking + reasoning_tokens 0 |
| **P2** | Wake feedback: orb listening, transisi Mikir, toast reject, fallback tray | `overlay.rs`, `worker.rs`, `ui/mod.rs`, tests | orb <500 ms; false hide ≤1 dtk |
| **P3** | Screen context: capture/JPEG/OCR/attach/config/settings/tests | `screen_context.rs` baru, `layar.rs`, `worker.rs`, `config.rs`, `ui/settings.rs`, `i18n.rs`, tests | screenshot tiap turn, tanpa simpan |
| **P4** | Prompt discipline + tool descriptions + eval manual | `prompt.rs`, `layar.rs`, docs | AI to the point (atau laporan kalau gagal) |
| **P5** | Full tests, docs, evidence, CI, nightly v0.11, install, live verify | README, architecture, plan, CI | rilis + bukti |

Setiap fase: `cargo fmt --all -- --check`, `cargo test --lib`, targeted tests; P5: `cargo test --all-targets`, `xyrion selftest`, doctor, overlays smoke, live screenshots/logs.

---

## 5. Acceptance matrix (dipilih user)

1. **To-the-point:** perintah "Buka chat Hafiz Simpati" selesai ≤10 dtk, ≤3 aksi UI, hanya satu klik/fokus + satu verifikasi, **tanpa** scroll/baca isi/summarize.
2. **Thinking off:** setting Reasoning effort = None → tidak ada blok Thinking dan `reasoning_tokens=0`; tidak mengganti model.
3. **Wake:** dari tray, wake → orb "Mendengarkan…" <500 ms; false trigger → orb hilang ≤1 dtk + toast 1,2 dtk, tidak ada pesan user/LLM/TTS.
4. **Screen context:** setiap turn foreground mengirim screenshot (log `screen_attached=true`); AI menjawab target yang ada di layar; fallback `vision=false` mengirim OCR + title dan memberi tahu sekali.
5. **Regresi:** semua test lama hijau + test baru; docs/evidence diperbarui; rilis v0.11 nightly lewat CI dan terpasang.

---

## 6. Risiko & catatan jujur

- **Prompt-only bisa gagal** menahan eksplorasi; user memilih untuk mencoba prompt-only dulu. Kalau acceptance gagal, plan berhenti dan melapor dengan bukti (tidak menambah guard diam-diam).
- Screenshot setiap turn mengirim isi layar ke cloud provider; user sudah menyetujui dan akan diberi toggle + peringatan di Settings/docs. Jangan simpan gambar ke DB/history.
- Capture menambah latency/token (~0,5–1 dtk + image tokens) dan orb berkedip ~0,4 dtk; diukur di acceptance; kalau terlalu mahal, laporkan, jangan otomatis mematikan.
- Overlay/orb harus prewarm untuk memenuhi target wake <500 ms; kalau cold start, target mungkin >500 ms — ukur dan catat.
- Wake setelah app benar-benar di-Quit **tidak** termasuk scope (butuh background service); hanya close-to-tray.
- Screenshot full screen bisa menampilkan window Xyrion sendiri; diterima user. Tesseract mungkin tidak terpasang → fallback hanya title + info.
- Cap global 999/1000 tetap; jangan mengubah config user tanpa izin.

---

## 7. Evidence yang akan dikumpulkan saat implementasi

- `logs/turn.jsonl` (turn metrics, reasoning tokens, screen attach).
- Screenshot hasil capture (hanya sementara; untuk evidence internal boleh dipertahankan di `/tmp`/evidence dir dengan izin; bukan DB).
- Log `wake.jsonl` untuk false trigger reject + toast; screenshot orb listening/mikir.
- Test output: `cargo test --all-targets`, `xyrion selftest`, `xyrion doctor`, overlay smoke.
- CI run + nightly v0.11 artifact; `~/.local/bin/xyrion --version`.
- Live acceptance 4 skenario + field wake (tray) + false trigger.

---

*Plan ini belum mengubah kode/config/DB user. Menunggu "kerjakan" dari user.*
