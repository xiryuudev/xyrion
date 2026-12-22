# Xyrion v0.12 — Plan: fix orb state, permission Auto, wake rejection; native document overlay & feedback training

**Status: IMPLEMENTED — v0.12 (2026-12-23).** Dieksekusi setelah user bilang "kerjakan"; hasil & bukti ada di `/tmp/xyrion-v012-evidence/EVIDENCE.md`, ringkasan di README §v0.12 dan `docs/architecture.md` §15. Basis: v0.11 (`ab6aea0`). Repo `xyrion`, branch `main`.

Ringkasan status: P0–P5 selesai; semua bug (orb, permission Auto, wake false-reject), feedback near-miss (verifikasi batch saat Retrain + `--near-miss-dir`), dan overlay dokumen non-gambar (PDF/Office via LibreOffice, Markdown/teks via Chromium; lazy ±1, cap 64, cache 7d/512MB) terimplementasi dan teruji live. `cargo test --all-targets`: 495 lib + 2 core passed, 0 failed, 7 ignored; fmt clean; overlay smoke 11/11; doctor 29 ok/1 warn/0 fail/1 skip.

**Rilis:** commit `dbff8f2`; CI run `51194482783` **success** (2026-12-22T23:10:20Z → 23:15:14Z); nightly release published `2026-12-22T23:15:11Z`; artifact `xyrion-linux-x86_64.tar.gz` SHA-256 verified (`b9e8c6a2716ef3840af1071c…`), installed to `~/.local/bin/xyrion`, app PID `246527` (qs `246591`), hidden orb; documents overlay + lazy pages re-verified from the nightly artifact (screenshots `21-nightly-md.png`, `22-nightly-page3.png`). Backups: `xyrion-pre-v012-20261223-050144`, `xyrion-local-v012-20261223-061605`.

---

## 0. Keluhan user & akar masalah yang sudah dicek

### Bug 1 — Orb tetap "Mendengarkan…" setelah selesai bicara
- Dashboard mengikuti state asli (`Listening → Thinking`), orb tidak.
- Akar: `src/overlay.rs::wake_listening_active()` sengaja mengembalikan `true` untuk `Listening | Thinking | Executing` selama `wake_verifying` (ditambahkan di v0.11 agar orb muncul cepat saat wake). `sync_orb()` lalu memetakan semuanya ke `"listening"` sampai verifikasi selesai. Karena verifikasi berjalan beberapa detik (Whisper lokal), orb tertahan di "Mendengarkan…".
- **Fix:** `wake_listening_active` hanya untuk state `Listening` (masih merekam). Begitu state menjadi `Thinking` (transkripsi/verifikasi), `map_state()` → `"thinking"` ("Mikir…"). False trigger tetap hide ≤1 dtk + toast seperti v0.11.

### Bug 2 — Permission Auto diabaikan untuk overlay
- Screenshot: semua kategori Auto, tapi `overlay` tetap memunculkan modal "Approval needed".
- Akar: `src/backend/tools/mod.rs::permission_mode()` hanya memetakan `file_read/file_write/bash/web/browser/skill_run/skill_manage/system/jobs`; kategori **`overlay` dan `inbox` tidak ada di match**, sehingga jatuh ke `_ => PermissionMode::Confirm`. Config `permissions.overlay="auto"` diabaikan.
- **Fix:** tambahkan `"overlay" => cfg.permissions.overlay`, `"inbox" => cfg.permissions.inbox`; audit semua kategori tool vs `PermissionsConfig`; test mapping semua kategori + test `require_permission` Auto tidak memanggil confirm. `Confirm`/`Block` tetap dihormati.

### Bug 3 — Perintah suara ditolak sebagai false positive wake
- Bukti `wake.jsonl` (22 Des 20:45–20:57): perintah nyata ditolak `verify_no_phrase` walau pre-roll terbaca "Hei, Seryjan!", "Hey, Sirions", "Hey, Zedion", "Hero sepion"; perintah sama diterima saat diulang dan kebetulan terbaca "¡Hey Serian!".
- Akar:
  1. `matches_wake_phrase()` (`src/voice.rs`) memakai `word_similarity` + threshold default 0.5; varian Whisper "seryjan/sirian/sirions" berada di bawah ambang, jadi strict verification menolak.
  2. Sejak v0.10 latency fix, verifikasi hanya memakai **pre-roll 3 dtk**; audio perintah tidak ikut diverifikasi. Kalau pre-roll terpotong/noise, tidak ada fallback.
- Bukan karena model wake: deteksi helper benar (skor 0.90–0.96, gate ON).
- **Fix (keputusan user: tetap strict):**
  - Perkuat `matches_wake_phrase` dengan normalisasi phonetik/typo untuk nama "Xyrion" (x/s/sh, y/i, j/z, dsb.) + threshold per-token yang lebih toleran untuk kata nama, tetapi tetap mewajibkan token sapaan ("hei/hey/hai") dan token nama mirip; "Hey, gentlemen", "Hey Jarvis", "Halo semuanya" harus tetap ditolak.
  - Fallback **transkripsi audio lengkap** (`pre-roll + command`, sudah dibangun sebagai `combined`) hanya jika pre-roll tidak memuat frasa dan command punya energi bicara ≥300 ms; bila ketemu → terima; bila tidak → strict reject seperti sekarang. Catat `verify_scope: "pre"|"full"` + `verify_ms` di `wake.jsonl`.
  - Tidak ada auto-accept berdasarkan skor deteksi saja, tidak ada retry tanpa wake, tidak ada model switch (keputusan user).
  - Test dengan transkrip nyata di atas (accept) dan transkrip negatif ("Hey, gentlemen.", "Hey Jarvis", "Halo semuanya", media/hard negatives) — pastikan tidak menambah false accept.

### Permintaan 4 — Dokumen non-image tampil native di overlay (PDF, Office, Markdown/teks)
- Fakta mesin: **LibreOffice/soffice belum terpasang** (paket Arch `libreoffice-fresh`: ~156 MB download / ~446 MB terpasang), `pandoc`/`wkhtmltopdf` tidak ada; **Chromium 158** ada; `pdftoppm`/`pdfinfo` ada; ekstraksi Office Python sudah ada di `src/media/office.rs`.
- Keputusan user: **semua dokumen non-image** masuk overlay; Office memakai **LibreOffice**; Markdown/teks memakai **Chromium HTML→PDF**; render **lazy ±1 halaman**, cache kecil, **cap 64 halaman**; cache **TTL 7 hari + size cap**.
- Overlay QML sudah punya `GalleryViewer` slide/arrow/keyboard; PDF/viewer baru bisa memanfaatkan pola yang sama atau layer `document` dengan lazy page events.

### Pertanyaan user — apakah clip "Salah deteksi" & "Tadi aku panggil" dipakai training?
**Jawaban faktual dari kode saat ini:**
- **"Salah deteksi"** (`wrong`): disimpan ke `<data>/wake-training/hard-negatives/wrong-<ts>.wav` + JSON; trainer menerima `--hard-neg-dir <data>/wake-training/hard-negatives` dan **memasukkan semua klip hard-negatif** ke training + evaluasi. **Ya, dipakai** pada Retrain berikutnya. `wrong` juga menjeda wake 60 dtk.
- **"Tadi aku panggil"** (`miss`): disimpan ke `<data>/wake-training/near-miss/miss-<ts>.wav` + JSON. Trainer hanya membaca `near-miss/` **di dalam folder sesi latihan** (`session_dir/near-miss`) dan hanya memakai yang `verified`; runtime menyimpan ke **root bank** `<data>/wake-training/near-miss`, dan `wake_train.rs` tidak menyalurkan bank itu ke trainer. **Saat ini belum dipakai training** — hanya dihitung di health card/metrik. Ini gap yang akan diperbaiki di v0.12.
- **Tidak ada auto-retrain**: kedua bank hanya dipakai saat user menekan **Retrain**. (Keputusan user: tetap manual.)

---

## 1. Keputusan yang sudah disepakati (grilling)

| Topik | Keputusan |
|---|---|
| Orb saat STT/verifikasi | `Mendengarkan…` hanya saat recording; begitu transkripsi mulai → `Mikir…` (mengikuti state asli). Tidak ada state/label baru; tidak ada hide saat verifikasi. |
| Verifikasi wake | Fuzzy/phonetic + fallback transkripsi pre-roll+command; **tetap strict**; tanpa auto-retry tanpa wake; tanpa toleransi berbasis skor deteksi. |
| Feedback training | `wrong` tetap hard-negatif; `miss` ikut training sebagai **positif tambahan setelah diverifikasi**; verifikasi **batch saat Retrain**; retrain **manual**. |
| Cakupan dokumen | **Semua dokumen non-image**: PDF, Office (DOCX/XLSX/PPTX/ODT/ODS/ODP/RTF), Markdown/teks/code/CSV/JSON/HTML; gambar tetap gallery; audio/video tetap jendela/player. |
| Office | Install **LibreOffice** (`libreoffice-fresh`), konversi ke PDF (reuse `media::office`), lalu viewer halaman overlay. |
| Markdown/teks | Render HTML → **Chromium headless print-to-PDF** → viewer halaman overlay. |
| Render halaman | Lazy ±1 halaman, cache kecil, **cap 64 halaman**; lebih dari 64 / konversi gagal → fallback jendela artifact dengan pesan. |
| Cache dokumen | `~/.cache/xyrion/doc-cache/<hash>/`, TTL 7 hari, size cap; `xyrion doctor --clean` bisa membersihkan. |
| Prioritas/rilis | Semua (3 bug + feedback training + overlay dokumen) dalam **satu v0.12 nightly**. |
| Tidak diubah | `max_tool_iterations=999`, `request_timeout_s=1000`, screenshot per-turn v0.11, model wake/LLM, config/DB user, prinsip prompt-only, non-goal auto-retrain/background service. |

---

## 2. Desain per area

### 2.1 Orb state (fix kecil)
- `src/overlay.rs`:
  - `wake_listening_active(wake_verifying, state)` → hanya `wake_verifying && state == AssistantState::Listening`.
  - `sync_orb`: saat state `Thinking` (transkripsi/verifikasi) → mapped `"thinking"`; saat rejected → `wake_verifying=false`, state `Idle`, worker `hide_orb()` + toast 1,2 dtk (sudah ada).
  - `Executing` tidak pernah dianggap listening.
- Verifikasi state transition: `handle_start_listening` harus `set_state(Thinking,"Mentranskripsi…")` segera setelah rekaman selesai; cek tidak ada jeda state `Listening` setelah audio selesai.
- Test: `wake_verifying=true + Listening → listening`; `+ Thinking → thinking`; `+ Executing → executing`; false `wake_verifying=false` normal; live wake test (virtual PipeWire source) merekam screenshot saat transkripsi → label "Mikir…".

### 2.2 Permission Auto (fix kecil, dampak besar)
- `src/backend/tools/mod.rs::permission_mode`:
  ```rust
  "overlay" => cfg.permissions.overlay,
  "inbox" => cfg.permissions.inbox,
  ```
- Audit semua nama kategori yang dipakai `require_permission`/`tool_def` vs field `PermissionsConfig` + `permission_mode`; tambahkan test yang memetakan **setiap** kategori:
  - `auto` → `Ok(())` tanpa confirm/modal; `confirm` → modal; `block` → error.
  - Test khusus overlay: `config.permissions.overlay = Auto`, panggil tool `overlay`/`tampilkan`-route → tidak ada `ConfirmRequest` di shared state.
  - Test khusus inbox (Auto) juga.
- Tidak mengubah default: Auto untuk overlay/inbox; Confirm untuk bash/file_write/browser tetap.
- Cek `tampilkan` routing overlay tidak memanggil permission lain yang jatuh ke Confirm (mis. `system` Auto; pastikan kategori yang dipakai benar).

### 2.3 Wake verification: fuzzy/phonetic + full-audio fallback
- `src/voice.rs::matches_wake_phrase`:
  - Normalisasi huruf (lowercase, buang aksen/tanda baca), petakan ekuivalen fonetik umum untuk nama: `x/s/sh/z`, `y/i`, `j/z`, `c/k`, `ph/f`, `v/f`, dsb. Contoh target: "xyrion" ~ "seryjan/sirian/sirions/zedion/sepion/serion".
  - Token sapaan ("hei/hey/hai/hay") + token nama; wajib ada sapaan yang mirip + nama yang mirip; gunakan similarity per-token + seluruh frasa; `threshold` tetap configurable (`wake_verify_threshold`, default 0.5) tetapi skor nama memakai normalisasi phonetik.
  - Jangan menerima "Hey Jarvis"/"Halo semuanya"/"Hey, gentlemen"/"Terima kasih telah menonton".
- `src/backend/worker.rs::verify_wake_turn`:
  - Tahap 1: transkripsi pre-roll 3 dtk (seperti sekarang).
  - Jika phrase tidak ketemu **dan** `speech_ms >= 300` (command nyata) **dan** `combined` tersedia: tahap 2 transkripsi `pre-roll + command` (model sama, lokal); jika phrase ketemu → terima; log `verify_scope:"full"`.
  - Jika tahap 1 ketemu → `verify_scope:"pre"` (cepat, tanpa biaya tambahan).
  - Jika keduanya tidak → strict reject seperti sekarang (auto-save hard-negative, breaker, toast).
  - Tidak mengubah aturan `decide_verification`: strict tetap butuh phrase; `off`/`lenient` tidak berubah.
- `wake.jsonl`: tambah `verify_scope`, `verify_ms`, `pre_text`, `full_text` (jika fallback), `phrase_match`; metrik health card tetap.
- Test unit:
  - Transkrip nyata dari log: `"Hei, Seryjan!"`, `"Hey, Sirions"`, `"¡Hey Serion!"`, `"Hey, Zedion"`, `"Hero sepion"` → cocok dengan phrase "Hei Xyrion".
  - Negatif: `"Hey, gentlemen."`, `"Hey Jarvis"`, `"Halo semuanya"`, `"Terima kasih telah menonton!"`, `"sa yung senang kadak, bys."` → tidak cocok.
  - Fallback full-audio: mock/pre-roll gagal, combined berhasil; `speech_ms=0` tidak memicu fallback.
  - Evaluasi pada `hard-negatives/` + false clips yang ada: tidak ada kenaikan false accept (buat skrip eval/replay; `wake_eval.py` atau test Rust).
- Tidak menambah auto-retry/retry-without-wake.

### 2.4 Feedback training: near-miss batch verification
- **Saat Retrain** (bukan saat klik; keputusan user):
  1. `wake_train.rs` sebelum spawn trainer: kumpulkan `miss-*.wav` di `<data>/wake-training/near-miss` yang belum `verified`; jalankan verifikasi lokal (whisper-rs `verify_wake_local`, model `wake_verify_model` default base) untuk cek frasa wake; tulis `verified: true/false`, `verify_text`, `verified_at`, `verify_model`, `verify_ms` ke JSON masing-masing.
  2. Trainer (`scripts/wake_train.py`) diberi arg baru **`--near-miss-dir <data>/wake-training/near-miss`** (atau copy ke sesi); `load_dataset` membaca bank root + sesi; hanya `verified=true` yang ditambahkan ke `pos_classes["near"]`; yang tidak verified tetap dihitung/dievaluasi tapi tidak jadi positif. `near_miss` metrics mencakup verified/unverified.
  3. `wrong-*.wav` di `hard-negatives` tetap masuk `hard_clips` lewat `--hard-neg-dir` (sudah jalan).
  4. `wake_train.rs` menampilkan stage "Memverifikasi near-miss…" / progress; tidak auto-retrain; user menekan Retrain.
  5. Copy UI/i18n diperbarui: "Salah deteksi → bank negatif; Tadi aku panggil → bank near-miss (diverifikasi saat Retrain)"; health card tampilkan verified/total.
- Test: bank temp dengan `miss` verified/unverified + `wrong`; jalankan `load_dataset`/trainer dry-run; assert verified miss masuk positif, unverified tidak; arg `--near-miss-dir` diteruskan; metadata JSON; `wrong` tetap hard-neg.
- Manual: klik "Tadi aku panggil" saat retrain berikutnya → cek metrics `near_miss.verified_positives` naik.

### 2.5 Native document overlay (PDF, Office, Markdown/teks)

**Pipeline & routing**
- Tambah `src/media/document.rs` (atau `doc_overlay.rs`) dengan API:
  ```rust
  pub struct DocumentView { pub doc_id, pub title, pub pages: u32, pub pages_dir: PathBuf, ... }
  pub fn prepare_document(path_or_markdown, kind, cfg) -> Result<DocumentView, String>
  pub fn ensure_page(view, page) -> Result<PathBuf, String>          // lazy ±1
  ```
- Klasifikasi `tampilkan`:
  - PDF (`MediaKind::Pdf`) → document overlay (jika overlay enabled & target != window).
  - Office (`MediaKind::Office`) → `media::office::load` (LibreOffice → PDF; jika tidak ada/konversi gagal → fallback jendela + pesan; ekstraksi teks tidak dijadikan halaman demi kualitas).
  - Markdown/teks/code/CSV/JSON/HTML → render HTML (Markdown → HTML; teks → `<pre>`; CSS halaman A4/landscape) → Chromium headless `--print-to-pdf` → PDF → viewer.
  - Gambar/gallery tetap jalur lama; audio/video/URL media tetap jendela/player.
  - `target:"window"` tetap memaksa jendela artifact; fallback otomatis jika konversi gagal / >64 halaman / LibreOffice/Chromium tidak ada → **jendela artifact** dengan pesan yang jelas (tidak pernah error mentah).
  - `content` Markdown (tanpa path) juga diperlakukan sebagai dokumen → overlay (default), kecuali target window.
- Markdown content/title: HTML template dengan CSS (`@page { size: A4; margin: 18mm }`, font system, tabel/code/blockquote); sanitasi HTML dasar; halaman PDF dihitung `pdfinfo`.

**Viewer overlay (QML)**
- Layer baru `document` (atau perluasan gallery dengan lazy): field `doc_id`, `title`, `pages`, `index`, `images` (hanya yang sudah siap), `loading`, `error`; event `doc_page {index}` dari QML saat navigasi; core membalas `overlay doc_page_ready {index, path}`/`error`.
- Navigasi: ArrowLeft/Right, klik panah, swipe/trackpad, nomor halaman `3 / 12`, thumbnail strip opsional (hanya page yang sudah di-cache), zoom/pan seperti image viewer (1–5×), Esc/klik luar/×, watchdog.
- Render lazy ±1: saat buka render halaman `index` dulu (spinner) lalu preload `index±1`; page PNG di `<cache>/<hash>/page-0001.png` (lebar render 1280); QML hanya menerima path siap; halaman belum siap = spinner/placeholder (bukan crash).
- Card pull/tether orbs tetap seperti scene lain; close melepas file handle; halaman cached tetap di cache (TTL).

**Konversi & cache**
- Install LibreOffice saat implementasi: `sudo pacman -S --needed libreoffice-fresh` (butuh izin/password user bila diminta; jika gagal → fitur Office fallback jendela + catatan di doctor/README). `doctor` cek `soffice`, `chromium`, `pdftoppm`, `pdfinfo`.
- Cache: `~/.cache/xyrion/doc-cache/<hash>/` (`hash = sha256(path+mtime+size+kind+render_width)`), `meta.json` (source, title, pages, created, kind); TTL 7 hari; size cap 512 MB (evict LRU/oldest); `xyrion doctor --clean` ikut membersihkan; cache tidak masuk backup.
- Konversi Office reuse `media::office::load` (PDF path di `media-cache/office` atau doc-cache); Markdown/HTML → Chromium `--headless=new --disable-gpu --no-sandbox? --print-to-pdf=... file://...` (flag disesuaikan; uji di mesin); PDF page → `pdftoppm -png -r 96/120 -f N -l N` atau `media::pdf::render_page` (reuse; width 1280).
- Cap 64 halaman: jika `pages > 64` → fallback jendela artifact (bisa dibuka di window) + log; tidak render 64+ diam-diam.
- Config baru `[documents]`:
  ```toml
  [documents]
  overlay = true
  max_pages = 64
  render_width = 1280
  cache_dir = ""
  cache_ttl_days = 7
  cache_max_mb = 512
  chromium_bin = ""
  libreoffice_bin = ""
  ```
  Settings → AI/LLM atau bagian baru "Documents": toggle overlay, max pages, cache info; i18n.
- Permission: overlay document memakai kategori `overlay` (Auto setelah fix 2.2); `tampilkan` routing wajib cek permission yang sama; `Confirm`/`Block` dihormati.
- Keamanan: hanya path lokal yang diizinkan (kebijakan path sensitif existing), tidak mengeksekusi konten; Chromium dijalankan dengan file HTML lokal + `--no-network`? minimal tanpa remote resource; sanitasi; hapus file HTML temp setelah PDF jadi.
- Smoke test overlay: tambah dokument viewer (PDF 3 halaman, slide kiri/kanan, spinner/lazy, zoom, close, fallback >64, Office/Markdown sample) ke `scripts/overlay_smoke.py` / mode `--docs`.
- Test Rust: planning/classification semua ekstensi; cache hash/TTL/size/cleanup; page cap fallback; conversion Markdown→PDF (jika chromium ada, skip jika tidak); Office conversion (skip jika soffice tidak ada); QML event schema pure test; permission Auto tidak prompt.

---

## 3. File yang akan disentuh

- Orb: `src/overlay.rs` (mapping + tests), mungkin `src/backend/worker.rs` (pastikan state Thinking cepat).
- Permission: `src/backend/tools/mod.rs` (+ tests di `src/backend/tests.rs`/mod tests).
- Wake: `src/voice.rs` (`matches_wake_phrase`, tests), `src/backend/worker.rs` (`verify_wake_turn`, `wake.jsonl`), `scripts/wake_eval.py` (opsional evaluasi), `wake_train.rs` (metrik/copy).
- Feedback: `src/wake_train.rs` (batch verify + args + stage), `scripts/wake_train.py` (`--near-miss-dir`, load_dataset, metrics), tests `wake_train.rs`/Python; `src/ui/wake_train.rs`/`i18n.rs` copy.
- Documents: `src/media/document.rs` baru, `src/media/office.rs`/`pdf.rs` (reuse/ekspos), `src/media/mod.rs` (`TampilkanPlan`/klasifikasi), `src/backend/tools/system.rs` (routing `tampilkan`), `src/backend/tools/overlay.rs` (action document/page events), `src/overlay.rs` (protocol doc_page events), `overlay/shell.qml` + `overlay/components/DocumentViewer.qml` + `theme` + `overlay/README.md`, `src/config.rs`, `src/ui/settings.rs`, `src/i18n.rs`, `src/doctor.rs` (cek tools/cache), `scripts/overlay_smoke.py`, `README/architecture`.
- Release: `plan-v0.12.md` status, docs, evidence, commit/CI/nightly v0.12, install & live tests.

---

## 4. Urutan kerja & estimasi (saat user bilang "kerjakan")

| Fase | Isi | Verifikasi |
|---|---|---|
| **P0** | Baseline & reproduksi: cek log, permission mapping, orb mapping; siapkan branch/commit (tanpa ubah data user) | test reproduksi gagal sebelum fix (permission mapping, phrase variants, orb mapping) |
| **P1** | Permission Auto fix + audit semua kategori | unit test mapping + live: overlay tanpa modal saat Auto |
| **P2** | Orb state fix + live wake | unit mapping + live virtual-source: Mikir setelah bicara, false hide+toast |
| **P3** | Wake fuzzy/phonetic + full-audio fallback | test transkrip nyata/negatif + replay hard-negatives; live wake 2–3 perintah |
| **P4** | Feedback miss batch verify + trainer `--near-miss-dir` | test bank verified/unverified; dry-run trainer; UI copy |
| **P5** | Dokumen overlay: install LibreOffice, pipeline PDF/Office/MD, DocumentViewer QML, lazy/cache/cap, routing `tampilkan`, config/settings/doctor, smoke | test klasifikasi/cache/konversi; smoke overlay docs; live PDF/DOCX/XLSX/PPTX/MD |
| **P6** | Full tests, docs, evidence, commit/CI/nightly v0.12, install, live acceptance, laporan | `--all-targets`, fmt, selftest, doctor, smoke, live |

**Estimasi kasar:** P1–P3 ±1–2 jam; P4 ±1 jam; P5 ±2–4 jam (QML + konversi + LibreOffice install); P6 ±1 jam. Bisa memakai subagent terbatas untuk P5 QML/DocumentViewer dan test konversi, lead mengintegrasikan.

---

## 5. Acceptance matrix

1. **Orb:** setelah user selesai bicara (rekaman stop), orb berubah ke "Mikir…" selambat-lambatnya ~300 ms setelah state `Thinking`; tidak lagi "Mendengarkan…" selama transkripsi; saat verified → alur normal; false trigger → hide ≤1 dtk + toast 1,2 dtk. Live dengan virtual PipeWire + klip wake.
2. **Permission:** dengan `[permissions] overlay="auto"` (dan `inbox="auto"`), tool `overlay` dan `tampilkan` dokumen tidak memunculkan modal; `confirm` tetap modal; `block` tetap error; test semua kategori.
3. **Wake:** perintah nyata seperti "Tampilkan jadwalnya di layar" / "Tampilkan PDF..." diterima pada percobaan pertama untuk varian transkrip "Hei, Seryjan!", "Hey Sirions", "Hey Zedion"; `Hey, gentlemen/Jarvis`, media, dan hard-negatives tetap ditolak; full-audio fallback tidak menambah false accept; `wake.jsonl` menunjukkan `verify_scope`; tidak ada auto-retry.
4. **Feedback:** `wrong` → hard-negatif dan ikut training; `miss` diverifikasi batch saat Retrain dan yang verified masuk positif; unverified tidak; tidak ada auto-retrain; UI copy akurat; metrics `near_miss.verified_positives` naik.
5. **Dokumen:** PDF, DOCX, XLSX, PPTX, ODT/ODS/ODP/RTF, Markdown, teks/code/CSV/JSON/HTML terbuka di overlay dan halaman bisa digeser kiri/kanan (arrow/swipe/klik), nomor halaman, zoom/pan, lazy ±1, cache TTL/size, cap 64 → fallback jendela + pesan; `target:"window"` tetap; gambar/gallery lama tidak regresi; video/audio tetap player/jendela; permission overlay Auto.
6. **Regresi & rilis:** semua test lama + baru hijau; `fmt`; `selftest`; `doctor`; overlay smoke; docs/evidence; commit/push; CI; nightly v0.12; terpasang; app jalan; DB/config/model wake user utuh.
7. **Field:** user mencoba "Buka chat Hafiz Simpati" dan perintah wake nyata; kalau prompt-only masih over-action, tidak ada guard tambahan tanpa izin.

---

## 6. Risiko & catatan jujur

- **LibreOffice:** ~156 MB download / ~446 MB terpasang; butuh `sudo`/password (user mungkin harus memasukkan); konversi bisa lambat (1–5 dtk) dan bergantung font. Fallback: jendela artifact + pesan; fitur PDF/Markdown tetap jalan tanpa LibreOffice.
- **Chromium headless:** flag sandbox/print-to-pdf bisa beda versi; Markdown dengan gambar/remote resource membutuhkan penanganan; fallback jendela/tidak render remote.
- **Fuzzy matching:** pelonggaran bisa menaikkan false accept; wajib dievaluasi pada hard-negatives/media sebelum rilis; strict tidak diubah; tidak otomatis menerima berdasarkan skor.
- **Overlay QML lazy pages:** event race/placeholder; smoke test wajib; card pull tetap; tidak mengubah perilaku image/gallery.
- **Cache dokumen:** berisi salinan dokumen user di `~/.cache`; TTL 7 hari + size cap + `doctor --clean`; tidak masuk backup; user bisa hapus manual.
- **Near-miss positives:** klip pendek/noise dapat mengganggu positif; verifikasi frasa lokal + holdout/evaluasi; kalau verified salah, user bisa hapus bank; tidak auto-retrain.
- **Cap 64 halaman:** PDF >64 tidak ditampilkan di overlay (fallback jendela); bisa dinaikkan via config, tapi default menjaga memori.
- **Tidak termasuk:** auto-retrain, mengganti model, mengubah cap 999/1000, background service setelah Quit, overlay video/audio/game, screenshot per-turn (tetap v0.11).

---

*Plan ini belum mengubah kode/config/DB user. Menunggu perintah "kerjakan" dari user.*
