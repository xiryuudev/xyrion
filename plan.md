# Xyrion — Plan.md v2 (Personal Edition)

> **Disusun:** 2026-12-21 20:35 WIB · **Versi:** 2.2 · **Status:** **DISETUJUI 21 Des 21:20** — round 1–3 disetujui ("setuju semua"); **belum ada kode yang diubah** (menunggu perintah mulai).
> **Pengganti:** `~/Downloads/plan.md` (v1, 19:34 WIB — dipertahankan sebagai referensi; **tidak** ditimpa).
> **Sumber kebenaran:** `xyrion/plan.md` di repo (`git` commit `e00772a`, v0.9.3). Salinan audit: `~/Downloads/plan-personal.md`.
> **Dasar:** audit v1 terhadap repo, DB, metrik wake, dan kondisi laptop ini; 4 keputusan yang sudah di-grill ke user (20:30 WIB):
> 1. **Wake:** data nyata + hard-negative (opsi 1)
> 2. **Overlay:** Quickshell layer-shell + **interaktif penuh** (opsi 4)
> 3. **Lingkup gelombang 1:** dua pilar **Wake + Overlay** dulu (opsi 1)
> 4. **Repo personal-only:** pragmatis — CI/auto-update/installer/tes tetap, target publik dilepas (opsi 1)
>
> **Round 2 (21 Des 20:53):** semua rekomendasi §10.3 disetujui; satu item baru **Q7 — Akses diri (Inbox native + CLI)** ditambahkan setelah temuan 21 Des 19:19 (§2.4); audit item baru = **☑ Ya** semua; total item baru 27 (W10 + O10 + Q7) — lalu menjadi **30** setelah Round 3.
>
> **Round 3 (21 Des 21:20):** orb overlay + kursor AI + animasi disetujui (§10.3b): **orb overlay menggantikan compact sebagai mode default**, **O11–O13** ditambahkan; audit item baru = **☑ Ya** semua; total item baru **30** (W10 + O13 + Q7); estimasi gelombang 1 **± 9–12 hari**; compact & full tetap fallback; belum ada kode yang diubah.

---

## Status eksekusi — v0.10 wave 1 (22 Des 00:20, kode & rilis selesai; sisa uji lapangan user)

> Ringkas: **kode wave 1 sudah terpasang & tes otomatis hijau**; yang tersisa adalah uji lapangan user (rekam sesi 40 klip + 2 uji lapangan), uji LLM live untuk `layar`/`overlay`, verifikasi visual tray, commit/push/CI/nightly, dan pembaruan evidence/final plan. Detail per item di bawah; bukti utama di `/tmp/xyrion-v010-shots/` + `docs/architecture.md` §13.

| Area | Status | Bukti / catatan |
|---|---|---|
| **M0** baseline & O0 spike | ✅ | Quickshell layer-shell + `mask`/`keyboardFocus`/SocketServer + screenshot niri terbukti; `scripts/overlay_smoke.py` 11/11; baseline wake 05:44 tercatat di §2 |
| **W3** trainer/helper/eval Python | ✅ | `wake-python` report: `--synthetic-neg auto/off/force`, hard-neg dir, 3-distance + 3 neg classes, gate_policy/noise_gate, `wake_eval.py`; mini session 13/13, far 1/1, neg 0/14, fan 0 det; back-compat 36/5/2 |
| **W1/W2/W4/W5/W6/W8-backend** | ✅ | `wake-rust`: ring 15 s + pre-roll 3 s, strict/lenient/off `decide_verification`, auto-save `false-*`, `wake.jsonl`, breakers, `xyrion wake wrong/miss/log/test/status`, 6-phase recording + trainer args + metrics fields; tests `voice::` 36 + `wake_` 63 |
| **W7/W8 UI** | ✅ | `wake-ui`: 6-phase chips/progress, health card (far recall/gate/fan/bank/synthetic), tombol Salah deteksi/Tadi aku panggil, verify-mode + synthetic-neg settings, 44 key i18n; `ui::` 80 passed, `wake_train::` 28 |
| **W9/W10** data 3 jarak + uji lapangan | ⏳ | **Butuh user**: rekam sesi 40 klip (near 16/mid 12/far 12 + talk/media/ambient 4×5 dtk) & 2 uji lapangan (15 mnt YouTube/lofi, 10 mnt obrolan, panggilan jauh/dekat, fan). Model 05:44 lama belum punya `gate_policy`/far recall → wajib retrain untuk health card + `high_conf_bypass` |
| **Verifikasi live strict** | ✅/⚠️ | Saat tes live, model lama memicu false detection dari audio Discord (skor 0.83–0.97); **strict menolak semua** (`accepted:false`, `phrase_match:false`), auto-save `hard-negatives/false-20261221-2303*/2305*/2306*/2333*/2338*/2339*.wav`, tidak ada pesan ke LLM/TTS. Orb **tidak muncul** selama verifikasi (`wake_verifying`), baru fly-in saat diterima. Latensi 5,4–6,5 dtk saat load mesin tinggi (sudah pre-roll-only 3 dtk; perintah pakai transkrip STT utama) → **ukur ulang saat idle** (target ≤1,5 dtk; opsi `wake_verify_model="tiny"`). Bank hard-neg kini **14 klip** (0 near-miss) |
| **O0/O2–O6 QML** | ✅ | `overlay-qml`: host layer-shell + mask/focus dinamis, image zoom/pan/close, gallery/slides/actions, pointer/highlight/draw/write/text/toast/HUD (passive transparan), orb states + bubble + menu + drag + act/tether + card-pull + reduced motion + error; smoke 11/11 exit 0; screenshot `/tmp/xyrion-v010-shots/overlay-qml/` |
| **O1 `layar`** | ✅ (live LLM ⏳) | Tool native `layar info|windows|screenshot|ocr|find` + anchor `{text}/{region}/{window}`; screenshot men-suspend overlay 1,5 dtk; belum diuji lewat panggilan LLM nyata (uji live menyusul) |
| **O7/O8 tool + routing** | ✅ | `overlay` tool + permission; `tampilkan` images/gallery → overlay (`target` auto/overlay/window, fallback window); prompt diperbarui; test routing + `backend::tests` hijau |
| **O11–O13 orb + kursor + animasi** | ✅ | `window_mode="orb"` default; orb hidden/summon/state/auto-hide/pin, bubble input, menu, drag persist, fallback compact, prewarm; `orb_glide`/`orb_act` + absptr; card pull; `xyrion orb …` live (show/state/act/hide/bubble + screenshot) |
| **Q1 `layar`** | ✅ | lihat O1 |
| **Q2 `xyrion doctor`** | ✅ | 28 cek read-only; live: 24 ok, 2 warn (socket stale saat app mati, target 20,6 GB), 0 fail, 2 skip; `--json/--disk/--clean` wired |
| **Q3 redaksi rahasia** | ✅ | `redaction` 14 test; hook `tool-errors.log` + Activity; sudah-masked `••••••` dipertahankan; `minta_input` test hijau |
| **Q4 backup/restore** | ✅/⏳ | `backup now` live → `/mnt/xiryuudrive/xyrion-backup/20261221-225533` (57 file, 566 KB, DB+config+skills+model, MANIFEST sha256); `list` menampilkan metadata; restore diuji unit 18 test di temp dir (belum live di data asli; menolak saat app hidup; pre-restore backup). CI menemukan bug `dir_size` `du -sb` beda ext4 → diperbaiki `13f41ef` (hitung ukuran file saja) |
| **Q5 disk guard** | ✅ | `doctor --disk` & `--clean` dry-run/`--apply` (hanya cache aman; belum `--apply` di data asli) |
| **Q6 hotkey/tray/panic** | ✅/⏳ | niri keybinds `Mod+Shift+Space`/`Mod+Shift+O` ditambahkan (backup `keybinds.kdl.bak.xyrion-*`, reload); tray menu diperluas; `xyrion stop` clear+hide. Klik tray belum diuji manual |
| **Q7 Inbox native + CLI** | ✅ | Tool `inbox` + `xyrion inbox` + `[#id]` di `inbox_block` + prompt larang sqlite3 + refresh live; live: insert item sementara #7 → `list` → `read 7` → `clear` → DB kembali 0 item |
| **Tes otomatis** | ✅ | `cargo test --all-targets`: lib **477 passed, 0 failed, 7 ignored** + bin 2 passed; `cargo fmt --all -- --check` bersih; `xyrion selftest`: **semua PASS** (27 tool: +layar/overlay/inbox); overlay smoke **11/11** exit 0 |
| **Docs** | ✅ | README v0.10 highlights + CLI/config/hotkeys/known limits; `docs/architecture.md` §13; plan ini; evidence `/tmp/xyrion-v010-shots/lead/EVIDENCE.md`; screenshot Settings `settings-wake-tall.png` / `settings-wake-crop.png` (orb mode, verify combo, health card 8 tile, permissions overlay/inbox) |
| **Commit/push/CI/install** | ✅ | commit `20c51a9` → push `main`; CI pertama gagal 1 tes (`backup::list_backups` — `du -sb` beda ext4) → fix `13f41ef` → CI **success** run `50855274890`; nightly published `2026-12-21T17:17:21Z`; artifact `xyrion-linux-x86_64.tar.gz` SHA-256 OK → dipasang ke `~/.local/bin/xyrion` (backup nightly.34 & local release di `~/.local/share/xyrion/backups/`); app dijalankan hidden `window_mode="orb"`, overlay hidup dari salinan `tools/overlay` (md5 identik repo), orb idle hidden; `doctor`: 25 ok, 1 warn (target 20.9 GB), 0 fail, 2 skip; DB/model utuh |
| **Sisa (user/field)** | | rekam sesi 40 klip (near 16/mid 12/far 12 + talk/media/ambient 4×5 dtk) lalu **Retrain** — model 05:44 lama belum punya far recall + `gate_policy` dan masih false-trigger dari audio Discord (strict menolak + auto-save; 14 klip hard-neg sudah terkumpul untuk latihan berikutnya); 2 uji lapangan (15 mnt YouTube/lofi + 10 mnt obrolan sendiri, panggilan jauh/dekat, fan); ukur latensi verifikasi saat idle; uji live panggilan LLM `layar`/`overlay`/`tampilkan` (belum, TTS berbunyi saat user di call); tray click; restore live di app tertutup; double-click orb/menu selain pin |

## 0. Cara pakai & aturan keputusan

- **Audit per-ID:** tiap item punya ID dan rekomendasi. Default: ikuti rekomendasi. Kamu cukup menulis **perubahan** di catatan review, mis. *"A7 setuju; W5 Nanti; tambah: X"*. Item baru (W/O/Q) punya kotak `[ ] Ya [ ] Tidak [ ] Nanti`.
- **Label keputusan:**
  - ✅ **KERJAKAN** — masuk gelombang 1 (dua pilar + quick wins pendukung).
  - 🔁 **ADAPTASI** — gagasan v1 tetap dipakai, tapi diubah/digabung ke desain baru.
  - ♻️ **SUDAH ADA** — sudah ada di Xyrion v0.9.3; tidak perlu dibuat lagi (tidak dihapus).
  - ⏭️ **NANTI** — valid untuk laptop ini, tapi masuk backlog fase 2/3.
  - ❌ **TIDAK** — sengaja tidak dikerjakan (alasan: personal-only, tidak perlu, berat, atau berisiko).
- **ID v1 dipertahankan** (A1…N8) supaya audit lama tetap bisa dipakai. Pekerjaan baru memakai ID **W** (wake), **O** (overlay), **Q** (quick wins).
- **Effort:** S ≤ 1 jam · M 1–3 jam · L ½–1 hari · XL > 1 hari (perkiraan untuk laptop ini, tanpa hitung waktu kamu merekam data). **Risiko:** Rendah / Sedang / Tinggi.

---

## 1. Ringkasan eksekutif (keputusan yang kuusulkan)

### 1.1 Arah baru repo
Repo berubah dari **"produk Linux untuk umum"** menjadi **"asisten pribadi di laptop ini"**: niri 26.04 + Noctalia, layar eDP-1 1536×864 logis (1920×1080 @1.25), 1 user, 1 mesin. Konsekuensi:

- **Dilepas:** target Windows/macOS, packaging publik (`.deb`/AppImage/PKGBUILD/`.desktop`), onboarding umum, ekspansi dwibahasa, skill sharing/import-export, sinkron ponsel/Drive, integrasi yang tidak dipakai (email, GitHub, MQTT, Discord, Google Calendar).
- **Dipertahankan (pragmatis):** CI, auto-update/nightly, `install.sh`, tes Rust/Python, backup `.bak`, i18n ID/EN yang sudah ada (tidak diperluas), permission/approval yang sudah ada, skill & MCP yang sudah jalan.
- **Diperbaiki karena pribadi:** hal yang cuma masuk akal untuk satu user justru jadi prioritas: **wake word yang benar-benar bisa dipercaya**, **overlay visual untuk AI**, **backup/restore**, **redaksi rahasia**, **disk guard** (root 92%), **doctor**.

### 1.2 Dua pilar gelombang 1

| Pilar | Isi | Kenapa sekarang | Estimasi |
|---|---|---|---|
| **W — Wake Word 2.0** | Rekam data nyata 3 jarak + negatif nyata (obrolan, YouTube/lofi, kipas) + bank hard-negative + synthetic **negatif saja** + verifikasi 2 tahap via STT ring-buffer + gate/score policy + UI "Salah deteksi"/"Tadi aku panggil" + diagnostik + protokol uji lapangan | Bukti nyata: pesan **281 "Terima kasih telah menonton!"** (20:00:53) lolos jadi perintah; model 05:44 cuma punya 3 klip bicara negatif (15 dtk), synthetic off total, gate ON (`fan_raw_max_aug=0.501`), holdout neg `0.496`; panggilan jauh/pelan ter-gate | **2–3 hari** + ~25 menit rekam data |
| **O — Overlay 2.0** | Proses Quickshell/QML layer-shell **interaktif penuh** + **orb overlay (menggantikan compact default)**: orb melayang saat dipanggil, kursor AI (aktor independen + tether/absptr), gambar tanpa title bar, galeri/slide, pointer/highlight, coret-coret & tulis di layar, teks/HUD, tombol aksi, **animasi card-pull/draw-on/state orb**; tool `overlay` + CLI + permission + prompt; `tampilkan` diarahkan ulang (gambar/galeri→overlay; dokumen→jendela); `layar` native | 2 pilar yang diminta; orb + animasi membuat interaksi terasa hidup tanpa jendela compact yang menetap; overlay card bisa ditarik orb sepenuhnya, jendela nyata pakai animasi niri + gestur orb | **5–7 hari** |
| **Q — Quick wins pendukung** | Native `layar` (screenshot+OCR+window bounds, koordinat logis; dipakai overlay), `xyrion doctor`, redaksi rahasia di log, backup harian + restore, disk guard, hotkey/tray/panic, **akses diri: Inbox native + CLI (Q7)** | Diperlukan overlay (anchor OCR), menutup risiko nyata (rahasia bocor di log, disk 92%), murah; Q7 menutup celah AI mengubah DB langsung → UI basi & lambat | **0,5–1 hari** (Q7 +0,5–1) |

**Total gelombang 1: ± 9–12 hari kerja fokus** (di luar waktu kamu merekam data & uji lapangan; Q7 menambah 0,5–1 hari; orb + animasi O11–O13 menambah 2–3 hari). Urutan detail di §8.

### 1.3 Backlog fase 2 (ringkas — detail di §7)
Barge-in + VAD + audio ducking · watcher eLearning/RAISING berbasis diff + event trigger · MPRIS/`playerctl` + volume per-app · mode belajar (Pomodoro+lofi) · memory semantic search (model di `/mnt`) · indikator status Noctalia · systemd autostart · native niri IPC penuh · caption TTS · dll.

### 1.4 Yang **tidak** kukerjakan (ringkas)
LLM lokal & embedding di gelombang 1 (RAM 14 GB/8,8 GB terpakai, root 19 GB) · sinkron ponsel/Drive · email/GitHub/MQTT/HA/Discord/Google Calendar · knowledge graph · SQLCipher · speaker ID di gelombang 1 (opsional nanti) · packaging publik/PKGBUILD · Windows/macOS · ekspansi dwibahasa · onboarding umum · import/export skill · per-skill sandbox. Daftar ID lengkap di §6.

---

## 2. Koreksi fakta & kondisi aktual (v1 vs kenyataan)

v1 ditulis oleh Xyrion di chat (pesan 277–280) dan **tidak akurat** di beberapa titik. Plan v2 memakai data yang sudah kuverifikasi:

| Klaim v1 | Aktual (bukti) |
|---|---|
| "binary Go" | **Rust/egui** (`Cargo.toml`, `src/…`, eframe/egui 0.38); binary v0.2.0; repo `/home/xiryuu/deepseek-harness/default-workspace/xyrion`, commit `e00772a` (v0.9.3) |
| "binary `~/.local/bin/xyrion` v0.2.0" | Benar; terpasang nightly.34 (20 Des 18:54, sha256 `0ba9b208…f523`) |
| "62 fakta, 30 sesi, 258 pesan" | DB saat ini: **64 fakta, 30 sesi, 261 pesan**, 0 notes, 0 jobs, 0 inbox (`~/.local/share/xyrion/xyrion.db`) |
| "26 skill" | Benar: 26 skill di `~/.config/xyrion/skills/` (computer_use, cuaca, dadu, drive_almaata, eLearning×8, heroic_launch, keyboard_kunci, lokasi, RAISING×7, screenshot, time, waktu_salat) |
| "wake: 19 pos, 5 neg, 2 noise, recall 1.0 — data sangat tipis" | Model aktif dilatih **21 Des 05:44** dari sesi `20261221-054124`: **36 pos / 5 neg / 2 noise** (sesi sebelumnya `20261220-191447` juga 36/5/2). `threshold=0.80`; holdout pos 5/5 (0,949–0,999); holdout neg `neg_03=0.496`; fan raw 0,223/0,253; **`fan_raw_max_aug=0.501` → `noise_gate=true`** (gate ON); synthetic 0/0 |
| "`tampilkan` skill `computer_use`" | `tampilkan` adalah **24 built-in tool** (bukan skill); jendela artefak di `src/ui/artifacts.rs`; `computer_use` & `screenshot` adalah skill Python |
| "screenshot tool sengaja dihapus" (di chat 278) | Benar: screenshot ada di skill `screenshot`; `computer_use` juga bisa screenshot; belum native tool (→ Q0 `layar`) |
| "playerctl TIDAK ada" | Benar; `app_kontrol` media_* memang error sampai `playerctl` dipasang (E2 → fase 2) |
| "disk root 92% (19 GB), RAM 14,4 GB / 8,2 GB, load ~9, 12 hari uptime, baterai 79%" | Masih sama: `/` 92% (19G), `/mnt/xiryuudrive` 44% (529G); RAM 14Gi/8,8Gi terpakai; load 9,1; uptime 12 hari; baterai 79% |
| "Noctalia amber `#f6bb80`" | Palette Noctalia saat ini berubah: `mSurface #070722`, `mPrimary #fff59b`, `mSecondary #a9aefe`, `mTertiary #9bfece`, `mError #fd4663`; Xyrion `accent=#22d3ee`, orb `reactor` (J8 → adaptasi token, bukan amber literal) |
| "Xyrion tidak punya event trigger selain jadwal" | Benar; job hanya jadwal (`buat_job`); 0 job aktif |
| "tidak ada audit log / backup / validasi" | Sebagian sudah ada: Activity, `logs/tool-errors.log`, auto-update + backup `.bak`, backup skill/config di `backups/`, 9 kategori permission; **belum** ada backup DB harian, redaksi rahasia, disk guard, doctor |

### 2.1 Bukti masalah wake (dari data nyata)
1. **False accept YouTube:** pesan 281 (user) `"Terima kasih telah menonton!"` pukul 20:00:53, dibalas 282. Ini **bukan** ucapan user; audio YouTube memicu wake model, lalu lolos menjadi perintah.
2. **Mekanisme lolos:** sejak v0.9.2, `worker.rs` menerima "perintah setelah wake" walaupun frasa wake tidak ada di transkrip, asalkan ada energi bicara ≥ `WAKE_MIN_SPEECH_MS` (300 ms). Aturan itu memperbaiki kasus "frasa diucapkan sebelum perekaman", tapi juga meloloskan ucapan apa pun dari YouTube/obrolan ketika model salah terpicu. (Activity mencatat "Perintah setelah wake" untuk kasus ini.)
3. **Kenapa model terpicu:** model 05:44 hanya dilatih dengan **15 dtk bicara negatif** (3 klip `neg_01..05` yang bicara; 2 klip ambient) dan **0 sampel sintetis** (`synthetic off`); tidak ada contoh suara orang lain/YouTube/ending phrase. Frasa "Terima kasih telah menonton!" sebenarnya ada di daftar synthetic negative trainer, tapi synthetic sedang off.
4. **Kenapa panggilan jauh/pelan terlewat:**
   - `noise_gate=true`: gate energi fixed (quiet room: RMS ≥ 0,045 & ≥1,5×p20; fan/room: ≥0,060 atau ≥0,045 & ≥2,5×p20). Suara jauh/pelan (RMS ~0,01–0,03) sering di bawah/sekitar floor → **diblokir gate sebelum model menilai**.
   - `fan_raw_max_aug=0,501` > cap 0,30 → gate dipaksa ON; padahal full fan raw model ini 0,253 (< threshold 0,80), jadi gate-nya lebih konservatif dari yang diperlukan.
   - Data positif jauh hanya 12 klip di **satu jarak**; tidak ada klip "sedang"; holdout neg 0,496 cukup dekat dengan threshold 0,80 (margin 0,30).
   - Setelah false trigger berulang, `wake_paused_until` menjeda wake 60 dtk (relevan saat YouTube ramai).
5. **Tidak ada observability:** tidak tersimpan skor model, keputusan gate, atau alasan drop per trigger → sulit tahu apakah gagal karena model, gate, STT, atau verifikasi.

### 2.2 Kondisi yang relevan untuk overlay
- **niri 26.04** (`niri msg --json version`), output `eDP-1` 1536×864 logis @1.25; koordinat skill `computer_use` memakai ruang **logis** ini.
- **Quickshell** (`noctalia-qs 0.0.12`, `/usr/bin/qs`, `/usr/bin/quickshell`) + **Noctalia 5.6** (`noctalia` PID 2087) sudah berjalan; modul QML tersedia: `Quickshell.Wayland` (`PanelWindow`, `WlrLayershell`), `Quickshell.Io` (**`SocketServer`**, `Socket`, `Process`, `StdioCollector`), `Quickshell.Niri`, `QtQuick`, `Qt6/QtMultimedia`, dll.
- **gtk4-layer-shell 1.3** + Python `gi` GTK4/GdkPixbuf/PangoCairo tersedia (alternatif), tapi API `Gtk4LayerShell` 1.3 **tidak mengekspos input region/mask** → click-through sulit; Quickshell punya `mask`/input mode → dipilih untuk overlay interaktif penuh.
- Xyrion saat ini: `tampilkan` membuka jendela egui viewport (`ARTIFACT_W=700`, media `900×640`), floating; posisi diatur helper niri. Belum ada layer-shell, belum ada overlay interaktif, belum ada `layar` native.
- **Tesseract hanya punya `eng` + `osd`** (belum ada `ind`) — OCR teks Indonesia tetap bisa dengan `eng` (Latin), tapi idealnya pasang `tesseract-data-ind` bila tersedia; `q`/O0 mencatat ini.
- `xyrion-absptr` (uinput absolute pointer) + `ydotool` sudah ada untuk menggerakkan kursor nyata; overlay "pointer" bisa visual (ring/label) atau memanggil absptr.
- App **tidak sedang berjalan** saat plan ini ditulis (0 proses `xyrion`, 0 helper wake).

### 2.3 Yang sudah ada di Xyrion (jangan dibuat ulang)
- 24 built-in tool: `bash`, `baca_file`, `tulis_file`, `edit_file`, `web_search`, `web_fetch`, `web_crawl`, `sistem_info`, `app_kontrol`, `clipboard`, `catatan`, `ingat`, `lupa`, `buat_job`, `ubah_job`, `daftar_job`, `hapus_job`, `jalankan_job`, `buat_skill`, `update_skill`, `test_skill`, `tampilkan`, `minta_input`, `tanya_user` (+ skill & MCP `donsetch`/`bladebro`).
- UI: orb compact + dashboard, chat markdown/tabel/kode/mermaid, thinking preview, jendela artefak + media viewer, Settings lengkap (Appearance, LLM, Voice & wake, Permissions, Workspace, Skills, Memory/Usage, Jobs/Inbox, Updates, Wake training), tray ksni dengan menu, Activity, Diff, Memory, Inbox, Jobs.
- Runtime: permission 9 kategori (Auto/Confirm/Block), approval modal, job 5 mode + snooze/pause/run/history, Inbox, memory facts/quick notes, MCP stdio, update checker + auto-update, backup `.bak`, wake custom (helper Python + trainer), KWS sherpa-onnx, Whisper tiny/base/small, Piper (2 suara), hot-reload model wake (mtime + retry 30 dtk), UI "Salah deteksi" **belum** ada (ini baru).

### 2.4 Temuan tambahan (21 Des 19:19–20:53): AI belum punya akses native ke state app sendiri (contoh: Inbox)

- **Kejadian:** pesan 275 `"Mark inbox saya as read."` (19:19:18) → balasan 276 (19:19:45, **27 dtk**) mengklaim "Item ditandai 1 · sisa belum dibaca 0 · Inbox sudah bersih", tetapi UI tidak langsung berubah dan prosesnya lambat.
- **Tidak ada jalur resmi untuk Inbox:** 24 built-in tool tidak memuat `inbox`; `src/ipc.rs` hanya melayani `ping`, `trigger`, `toggle`, `stop`, `ask <text>`; MCP yang ada hanya **client** (donsetch/bladebro), bukan server untuk Xyrion sendiri; tidak ada skill `inbox`. Prompt `inbox_block` (`src/backend/prompt.rs:99`) hanya menampilkan `[timestamp] [baru/dibaca] judul: isi` **tanpa ID** dan tanpa cara mengubahnya.
- **Satu-satunya jalan:** `bash` + `sqlite3` (atau skill buatan) → `UPDATE inbox SET read=1`; `SharedState.inbox` hanya di-refresh lewat `BackendMsg::MarkInboxRead`/`ClearInbox` atau job (`refresh_inbox`), tidak ada watcher/polling DB. Jadi data di SQLite berubah, tapi UI memakai snapshot lama sampai restart/refresh lain. (Tabel `inbox` sekarang kosong — kemungkinan sudah dibersihkan setelahnya.)
- **Kenapa thinking lama (27 dtk):** (a) `reasoning_effort` di config berubah menjadi `""` (Auto) sejak **20 Des 20:11** (bersamaan dengan `request_timeout_s=1000`; sebelumnya `"none"`); gateway openkodo lalu memakai default thinking (v0.9.3 hanya mematikan thinking bila effort `none`/`off`/`disabled` → `enable_thinking:false`); (b) tidak ada tool Inbox → model menjelajah DB/approval bash; (c) `bash` default Confirm → menunggu persetujuan.
- **Status 21 Des 20:58:** `reasoning_effort` kuset kembali ke `"none"` (backup: `~/.local/share/xyrion/backups/config-20261221-2055.toml`); app sedang tidak berjalan, jadi berlaku saat start berikutnya. (Kalau kamu sengaja mau Auto, tinggal bilang.)
- **Koreksi audit:** `audio.barge_in` (default `true`) **sudah ada** — `xyrion trigger`/`ask` saat TTS memotong ucapan (`pump_control` + `handle_speak`); yang belum: barge-in **otomatis** via VAD saat Xyrion ngomong + echo → A2 jadi **🔁 ADAPTASI** (bukan NANTI kosong).
- **Implikasi plan:** tambah **Q7 — Akses diri: tool Inbox native + CLI/IPC + prompt + refresh UI** (§6). Prinsip baru: **AI tidak boleh mengubah state app lewat SQLite/`bash`**; semua state app lewat tool native / `xyrion` CLI / IPC. `inbox_block` menyertakan `#id`; `refresh_inbox()` dipanggil tool; opsional polling ringan (mis. 5 dtk saat idle) sebagai jaring pengaman; **self-MCP server** (`xyrion mcp-serve`: inbox/jobs/overlay/wake untuk agent eksternal seperti DSH/opencode) masuk backlog §7.1.


### 2.5 Fakta orb, compact, animasi & kursor (21 Des 21:16)
- **Compact sekarang:** jendela egui fixed **420×420** (`window_mode="compact"`, `start_hidden=true`, `always_on_top` config) — orb besar + status + tombol Mic/Stop/Dashboard; ia **jendela nyata niri**, bukan layer-shell, jadi menempati ruang/floating dan terlihat saat aktif. Dashboard (`window_mode="full"`) jendela terpisah.
- **Orb visual:** `src/ui/orb.wgsl` **663 baris** (WGSL via `egui_wgpu`, fallback egui paint); preset `reactor` (default), `particles`, `default`; parameter accent/intensity/state. Untuk overlay perlu **port ke QML `ShaderEffect` (GLSL)** atau versi ringan — diuji di O0.
- **Kemampuan QML/Quickshell:** `QtQuick`, `Controls`, `Effects`, `Particles`, `Shapes`, `ShaderEffect` + `Quickshell.Wayland`/`Io`/`Niri` tersedia; `SocketServer`/`Socket` untuk IPC; `WlrLayershell` layer=Overlay; `mask` untuk input region.
- **niri:** animasi `window-open` 200 ms ease-out-quad, `window-close` 200 ms, `window-movement` spring (damping 1.0, stiffness 800), `window-resize` spring; action `move-floating-window` (x/y) tersedia. Apakah `move-floating-window` dianimasikan spring perlu diuji di O0 — jangan andalkan untuk "drag" jendela nyata.
- **Kursor nyata:** daemon `xyrion-absptr` melacak posisi kursor logis (`status` → `cursor`) dan bisa `move`/`click`/`drag`/`scroll`; `computer_use` memakainya. **Kursor OS (panah) tidak bisa disembunyikan/diganti global** di niri/Wayland: orb overlay ada di layer di atas, tetapi panah digambar compositor di atas segalanya; area orb yang interaktif bisa memakai kursor blank hanya saat pointer di atas orb, tapi klik di situ tidak tembus ke aplikasi bawah. Desain: orb = **aktor AI independen**; panah tetap ada.
- **Overlay card vs real window:** kartu overlay digambar QML → bisa dianimasikan penuh (scale/translate/opacity/tether); jendela nyata egui (`tampilkan` markdown/PDF/video) dikelola niri (open 200 ms + `move-floating-window`), tidak bisa di-scale/transparan dari orb.

---

## 3. Pilar W — Wake Word 2.0

**Tujuan:** wake yang **bisa dipercaya**: tidak menerima YouTube/obrolan sebagai perintah, dan mendeteksi panggilan sengaja terutama dari jauh/berdiri.

### 3.1 Prinsip desain
1. **Real voice untuk positif, banyak suara lain untuk negatif.** Synthetic **tidak** dipakai sebagai positif (temuan v0.9.3: suara sintetis membuat suara asli user lebih sulit dikenali). Synthetic tetap dipakai sebagai **negatif** (Edge 4 suara + Piper) — justru ini yang kurang saat synthetic dimatikan total.
2. **Verifikasi sebelum aksi.** Model wake bukan hakim tunggal; sebelum chat/LLM/TTS dijalankan, frasa wake harus terverifikasi di audio (ring-buffer + perintah) dengan STT lokal. Salah trigger → drop + otomatis jadi bahan latih (hard negative).
3. **Data dari kejadian nyata.** Setiap false trigger dan setiap panggilan terlewat bisa disimpan dengan satu aksi ("Salah deteksi" / "Tadi aku panggil") → bank data tumbuh dari pemakaian, tanpa harus merekam 36 klip berulang.
4. **Gate energi bukan tembok mati.** Gate hanya menolak keheningan/kipas berisiko rendah; kandidat dengan **skor tinggi** boleh melewati gate (high-confidence bypass) lalu tetap diverifikasi frasa. Ini membuka panggilan jauh/pelan tanpa meloloskan YouTube.
5. **Terukur.** Setiap event punya log (skor, gate, verifikasi, aksi); ada protokol uji lapangan dan target angka yang jelas; model lama & sesi lama tidak dihapus (rollback).

### 3.2 Pipeline baru (ringkas)

```
mic 16 kHz ──► ring buffer 15 dtk (Rust, wake loop)
                  │
                  ├─► helper wake_custom (fitur OWW, skor, gate) ──► "DETECTED WAKE <skor> <rms> <gate>"
                  │                                                        │
                  │                                               (trigger)
                  ▼                                                        ▼
         [A] rekam perintah seperti sekarang (VAD/capture)  ◄── pre-roll 3 dtk dari ring
                  │
                  ▼
         [B] STT verifikasi: (pre-roll 2.5–3 dtk + perintah) → teks
                  │
                  ├─ cocok frasa (matches_wake_phrase, ambang verifikasi) ──► ACCEPT → chat/LLM/TTS
                  │
                  └─ tidak cocok ──► DROP false trigger:
                        • tidak ada chat/LLM/TTS (ubah aturan v0.9.2)
                        • simpan klip (pre 3 dtk + perintah ≤6 dtk) + meta ke `wake-training/hard-negatives/`
                        • Activity/Inbox: "Wake salah deteksi diabaikan — klip disimpan"
                        • cooldown/pause singkat (existing) + hitung false trigger
                  │
                  ▼
         [C] mode lenient (opsional, default strict): jika skor ≥ threshold+margin & energi ≥300 ms
             → terima sebagai perintah (perilaku v0.9.2) — untuk kasus frasa diucapkan sebelum rekaman
```

**Catatan penting:** ring buffer ada di Rust (`voice.rs` wake loop) karena Rust yang menangkap & mengirim PCM ke helper; tidak perlu helper menyimpan audio. Helper cukup menambahkan skor/RMS/gate di baris `DETECTED WAKE` (backward-compatible: `DETECTED WAKE` tanpa angka tetap diterima).

### 3.3 Data latih baru (spesifikasi)

| Tahap | Target | Durasi | Instruksi | Disimpan |
|---|---|---|---|---|
| Positif **dekat** | 16 klip | 2 dtk + jeda 0,9 dtk | Duduk normal di depan laptop (~0,3–0,6 m), ucapkan "Hei Xyrion" jelas, volume biasa | `pos/near/pos_nn.wav` |
| Positif **sedang** | 12 klip | 2 dtk | Berdiri/duduk ~1,2–1,8 m dari laptop, volume normal | `pos/mid/pos_nn.wav` |
| Positif **jauh** | 12–16 klip | 2 dtk | Berdiri di posisi biasa memanggil (2,5–3,5 m), volume normal (jangan teriak); boleh 2 sesi (siang/malam, kipas on) | `pos/far/pos_nn.wav` |
| Negatif **obrolan** | 20–30 dtk | 4–6 × 5 dtk | Bicara biasa ke orang lain/telepon/hitung; **tanpa** frasa wake; boleh sambil mengetik | `neg/talk/neg_nn.wav` |
| Negatif **media** | 20–30 dtk | 4–6 × 5 dtk | Putar YouTube/lofi/video yang biasanya kamu tonton (volume normal), rekam lewat mic (bukan loopback) | `neg/media/neg_nn.wav` |
| **Ambient/kipas** | 20–30 dtk | 4–6 × 5 dtk | Diam; kipas/ruangan seperti biasa (sertakan saat kipas kencang); tanpa bicara | `noise/amb_nn.wav` + `neg/ambient/neg_nn.wav` |
| **Hard negative** | otomatis + manual | 5–15 dtk | Setiap false trigger (otomatis) atau "Salah deteksi" (manual) | `hard-negatives/*.wav` + `*.json` |
| **Near-miss** (opsional) | manual | 10–15 dtk | "Tadi aku panggil" → klip panggilan yang terlewat; hanya dipakai sebagai positif jika verifikasi STT menemukan frasa / user konfirmasi | `near-miss/*.wav` + `*.json` |
| Synthetic **negatif** | 4 suara Edge + Piper | — | Trainer yang generate; teks saja yang dikirim ke Edge (bukan rekaman); Piper lokal; bila offline/edge gagal → skip | in-memory |

**Total sesi lengkap:** ± 40–44 positif (≈2 menit) + 20–30 dtk bicara + 20–30 dtk media + 20–30 dtk ambient = **± 3 menit rekaman**, training+sintesis+eval ± **3–5 menit** → **± 6–8 menit** sekali latih. Sesi cepat (opsional): 36 klip seperti sekarang + tetap wajib negatif obrolan/media/ambient (tidak boleh synthetic off tanpa negatif nyata).

**Aturan penting:**
- **Synthetic positif = OFF** (tidak ada di UI; atau toggle tersembunyi "tidak disarankan").
- **Synthetic negatif = ON default** (Edge 4 suara + Piper; frasa ending YouTube, near-miss "Hey Siri/Jarvis", kalimat biasa, "Halo semuanya apa kabar?", "Terima kasih telah menonton!", "Jangan lupa like, comment, dan subscribe.", "Sampai jumpa di video berikutnya.", dll; boleh juga suara orang lain mengucapkan "Hei Xyrion" sebagai negatif? **jangan** — itu akan mengajari model menolak frasa; cukup near-miss & kalimat biasa).
- **Media negatif = wajib** saat sesi lengkap; ini menangkap YouTube/lofi/musik/suara orang lain yang tidak bisa ditiru TTS.
- **Hard-negative bank** selalu diikutkan saat retrain (bisa dimatikan di UI); review & hapus klip di Settings.
- **Holdout stratified per kelas** (near/mid/far/talk/media/ambient); metrik dilaporkan per kelas; `far recall` wajib ditampilkan.
- **Ambang & gate** ditentukan dari evaluasi: threshold; `fan_raw_max`, `fan_raw_max_aug`; `media_raw_max`; `hard_neg_raw_max`; `noise_gate`; `gate_policy` (`high_conf_bypass` dengan margin); semua ditulis ke `model.json` + `metrics.json` (field lama tetap ada; model lama tanpa field → default aman: gate ON tanpa bypass).
- **Data lama tetap kompatibel:** trainer membaca `pos/**/*.wav`, `neg/**/*.wav`, `noise/*.wav`, `hard-negatives/*.wav`; sesi lama 36/5/2 tetap bisa dilatih ulang; jika tidak ada `pos/mid`/`pos/far`, trainer menganggap semua positiv sebagai satu kelas (dengan peringatan bahwa far recall tidak terukur).
- **Privasi:** semua rekaman & hard-negative disimpan lokal di `~/.local/share/xyrion/wake-training/`; tidak pernah dikirim ke cloud; STT lokal; Edge TTS hanya menerima teks sintetis; hard-negative berisi audio YouTube/obrolan pribadi → default **tidak** ikut backup ke `/mnt` (opsional `--with-recordings`), retensi bisa dihapus dari UI; trainer default tidak menghapus sesi/model lama (simpan N terakhir, mis. 5 sesi / 3 model).

### 3.4 Verifikasi 2 tahap (mengganti aturan v0.9.2)

**Aturan sekarang (v0.9.2):** frase tidak ada di transkrip + energi bicara ≥300 ms → terima sebagai perintah. → YouTube lolos.

**Aturan baru (default `wake_verify = "strict"`):**
1. Saat helper mengirim `DETECTED WAKE` (dengan skor), Rust menyimpan:
   - `pre`: 2,5–3,0 dtk terakhir sebelum trigger dari ring buffer (berisi ucapan frasa wake);
   - `cmd`: rekaman perintah (seperti sekarang, VAD/capture).
2. STT lokal (Whisper **base** untuk verifikasi jika ada, fallback tiny/small sesuai config; model `ggml-base-q5_1.bin` sudah ada 57 MB) mentranskripsi `pre + cmd`.
3. `matches_wake_phrase(verify_text, phrase, verify_threshold)` — matcher fuzzy yang sudah ada ("hey xiryuu", "hei xiryu", "Hey, zero you", "heyziryuu"); ambang verifikasi terpisah (default 0,5; dapat diturunkan untuk verifikasi, mis. 0,4, setelah diuji far).
4. **Cocok** → ACCEPT: jika `cmd` berisi perintah, langsung jalankan (`handle_user_text`); jika tidak ada perintah (user cuma memanggil), jawab sapaan/ready seperti sekarang.
5. **Tidak cocok** → DROP (`DropFalseWake`): tidak ada chat/LLM/TTS; simpan klip `pre+cmd` + metadata (`ts`, `score`, `rms`, `gate`, `verify_text`, `reason="no_phrase"`) ke `hard-negatives/`; Activity mencatat "Wake salah deteksi diabaikan (klip disimpan)"; cooldown existing; jangan spam Inbox (ringkas 1 entri per beberapa menit).
6. **Pengecualian yang disengaja:**
   - Jika `verify_text` mengandung **perintah jelas + skor sangat tinggi** (≥ threshold + 0,15) dan **frasa tidak terdeteksi** karena STT meleset (umum di jauh), jangan langsung drop: coba `lenient` hanya jika mode `lenient`; di mode strict → drop + simpan ke `near-miss`/hard-negative? **Keputusan:** mode default strict; sediakan switch `lenient` di Settings ("Terima perintah setelah wake walau frasa tidak terbaca STT — risiko false accept YouTube") untuk situasi darurat; user bisa nyalakan sementara. Untuk panggilan jauh yang terverifikasi gagal, solusi utama adalah data latih + model verifikasi base/small + matcher; `near-miss` menampung kasus ini.
   - **Saat TTS/ngobrol:** wake loop sudah pause saat tidak idle; jangan ubah.
   - **Echo:** tidak perlu echo cancellation untuk wake karena helper tidak aktif saat TTS; (untuk barge-in fase 2 nanti).
7. **Biaya:** STT verifikasi hanya jalan saat trigger (bukan streaming); target tambahan latensi ≤ 1,2 dtk (base) / ≤ 0,6 dtk (tiny); ukur dan laporkan. Jika terlalu lambat di laptop, verifikasi bisa dijalankan paralel dengan capture perintah (STT `pre` mulai segera setelah trigger, sementara VAD merekam `cmd`) — detail implementasi di W4.

**Test kasus wajib:** (a) user bilang "Hei Xyrion, buka jadwal" → verify cocok; (b) audio "Terima kasih telah menonton!" (YouTube) → model trigger atau tidak; jika trigger → verify tidak cocok → drop + tersimpan; (c) user bilang "Hei Xyrion" lalu jeda lalu "buka jadwal" (frasa sebelum perekaman) → `pre` menangkap frasa → cocok; (d) panggilan jauh "Hei Xyrion" → cocok; (e) user bicara biasa tanpa frasa setelah trigger palsu → drop; (f) fan/silence trigger → tidak ada energi → drop seperti sekarang.

### 3.5 Gate & scoring v2
- Gate existing (fixed thresholds: quiet/fan/room) **tidak dihapus** untuk model lama (`noise_gate` absen/true tanpa `gate_policy`).
- Untuk model baru, trainer menulis `gate_policy`:
  ```json
  "noise_gate": true,
  "gate_policy": {"mode": "high_conf_bypass", "bypass_margin": 0.10, "min_window_rms": 0.012},
  "fan_raw_max": 0.641, "fan_raw_max_aug": 0.277, "media_raw_max": 0.22, "hard_neg_raw_max": 0.31
  ```
  Runtime (model dengan `gate_policy`):
  - `score >= threshold + bypass_margin` → **boleh** (high confidence), meski energi rendah; tetap lewat verifikasi frasa.
  - `score >= threshold` tapi bukan high-confidence → butuh gate existing (energi cukup).
  - `noise_gate=false` → gate dimatikan total (model + verifikasi yang menjaga).
  - `min_window_rms`: floor minimum anti-silence (0,012) menggantikan floor 0,045.
- **Keputusan `noise_gate=false`:** hanya jika `fan_raw_max_aug ≤ 0,30` **dan** `≤ threshold − 0,20` **dan** `media_raw_max`/`hard_neg_raw_max` ≤ threshold − 0,20. Jika tidak, gate ON + high_conf_bypass (default baru).
- Evaluasi wajib: fan25/fan60 (dan rekaman kipas baru), media clips, hard negatives, near/far; hitung deteksi **dengan** dan **tanpa** gate. Jangan hanya mengandalkan noise clip 10 dtk; hard-neg & media adalah uji nyata.
- **Target:** semua fan/media/hard-neg raw < threshold (margin ≥ 0,10; ideal ≥ 0,20); far recall ≥ 85% dengan kebijakan final (gate+bypass+verifikasi).

### 3.6 Hard-negative & near-miss capture ("Salah deteksi" / "Tadi aku panggil")

**Ring buffer:** 15 dtk PCM 16 kHz mono di memori (`voice.rs` wake loop; ±480 KB). Saat trigger, simpan snapshot 3 dtk pre + perintah; setelah selesai, buang. Saat aksi diminta, tulis 10–15 dtk terakhir (+2 dtk setelah) ke file.

**Aksi:**
- **Otomatis:** setiap trigger yang di-drop oleh verifikasi → simpan ke `wake-training/hard-negatives/hard-<YYYYMMDD-HHMMSS>-<reason>.wav` + `.json` (score, rms, gate, verify_text, phrase, model, timestamp).
- **Manual "Salah deteksi":** user menyadari Xyrion salah dengar (atau saat YouTube memicu tapi kebetulan lolos? — seharusnya sudah drop; untuk kasus model trigger tapi user mau melabeli) → `xyrion wake wrong [--note "..."]`, hotkey (`Mod+Shift+W`), tray menu, atau tombol di Settings/Inbox/Activity → simpan 12 dtk terakhir + 2 dtk; status: `hard-negatives/manual-*.wav`; juga **jeda wake 60 dtk** dan Activity.
- **Manual "Tadi aku panggil":** ketika panggilan terlewat (terutama jauh): `xyrion wake miss [--note "..."]`, hotkey (`Mod+Shift+M`), tray/Settings → simpan 12–15 dtk terakhir ke `wake-training/near-miss/`; trainer/verifier otomatis cek apakah frasa ada di klip (STT); jika ya → boleh masuk positif (atau user konfirmasi di UI "Ya, itu panggilan saya" / "Bukan"); jika tidak → hard negative.
- **Bank manager** di Settings: daftar klip (waktu, jenis, durasi, skor, transkrip), putar (jika ada player) / hapus / "Latih ulang sekarang"; toggle "Sertakan bank negatif saat latih" (default ON); toggle "Sertakan near-miss positif" (default ON, hanya yang terverifikasi).
- **Auto-pause:** false trigger berulang tetap dijeda 60 dtk seperti sekarang; tambah Activity "Wake dijeda 60 dtk — aktif lagi HH:MM" dan tray "Lanjutkan wake".

### 3.7 Recording wizard & model health UI (detail desain di §5)
- Sesi latih **Lengkap (disarankan)** vs **Cepat**; wizard multi-fase dengan chips & progress; pesan instruksi per fase di backend (ID) + fallback i18n (EN/ID); jeda/batal; validasi klip hening; preview hasil; latih.
- **Model health card**: threshold, holdout recall per kelas (dekat/sedang/jauh), far recall, false trigger test (hard-neg/media max), fan raw/aug & status gate, jumlah klip bank, sesi terakhir, "Latih ulang", "Salah deteksi", "Tadi aku panggil", "Diagnostik".
- **Peringatan cerdas:** "Gate ON: panggilan jauh/pelan bisa terlewat — tambah negatif media/kipas lalu latih ulang" / "Model belum diuji jauh — rekam klip jauh" / "False trigger test belum lulus (media max 0.72 vs threshold 0.80)".
- **Diagnostik:** 20 event terakhir (waktu, skor, RMS, gate, verifikasi, aksi), tombol "Salin log"/`xyrion wake log`.

### 3.8 Implementasi teknis (file & kontrak)
| File | Perubahan |
|---|---|
| `src/voice.rs` | ring buffer 15 dtk di wake loop; parse `DETECTED WAKE <score> <rms> <gate>` (backward compat); `save_wake_clip`; helper protocol; `wake_capture` pre-roll; knobs `wake_ring_seconds=15`, `wake_pre_roll_ms=3000`; pause logic; debug log |
| `src/backend/worker.rs` | jalur wake: verifikasi STT `pre+cmd`; `WakeTranscriptOutcome` baru (`AcceptPhrase`, `AcceptCommandVerified`, `DropFalseWake{reason}`); strict/lenient/off; auto-save hard-negative; Activity/Inbox; tidak memanggil LLM/TTS saat drop; `handle_user_text` hanya saat accept |
| `src/wake_train.rs` | state baru: `phase`, `pos_near_done/target`, `pos_mid_*`, `pos_far_*`, `neg_talk_*`, `neg_media_*`, `ambient_*`, `hard_neg_count`, `eval`; `WakeTrainStart { phrase, synthetic_neg, include_hard_neg, plan }`; sesi layout `pos/{near,mid,far}`, `neg/{talk,media,ambient}`, `noise/ambient`; siapkan `hard-negatives/`; arg trainer baru; parsing metrics baru; simpan model + metrics; rollback model lama (opsional) |
| `scripts/wake_train.py` | loader multi-kelas; holdout stratified per kelas; synthetic **negatif** (`--synthetic-neg auto|off|force`, legacy `--synthetic`); `--hard-neg-dir`; far augmentation; evaluasi per kelas + media/hard-neg/fan; threshold; `gate_policy`; tulis `fan_raw_max`, `fan_raw_max_aug`, `media_raw_max`, `hard_neg_raw_max`, `gate_policy`; backward compat; `--dry-run`/`--eval-only` |
| `scripts/wake_custom.py` | baris `DETECTED WAKE <score> <rms> <gate>`; model `gate_policy`/`noise_gate`; `--test-wav` tetap; `--debug`; backward compat (baris tanpa angka) |
| `scripts/wake_eval.py` (baru) | replay dataset (pos/neg/hard-neg/media/fan) → tabel skor/gate/verifikasi (verifikasi via `xyrion wake test` atau logika matcher bersama; untuk offline cukup skor model & gate; verifikasi diuji Rust integration) |
| `src/main.rs` | CLI: `xyrion wake wrong|miss|log|test <wav>|status`; `xyrion overlay …`; `xyrion doctor`; `xyrion backup|restore` |
| `src/ui/wake_train.rs`, `src/ui/settings.rs`, `src/i18n.rs` | wizard, health card, bank manager, diagnostik, toggle verifikasi, tombol aksi; kunci i18n EN+ID (tes kunci) |
| `src/config.rs` | `[audio] wake_verify="strict"`, `wake_verify_threshold=0.5`, `wake_verify_model="base"`, `wake_bypass_margin=0.10`, `wake_min_window_rms=0.012`, `wake_pause_after_false_ms`; docs |
| `src/state.rs` | `WakeTrainState` baru; `wake_diag` ring terakhir; `wake_bank` info; `overlay` state (untuk O) |
| `src/backend/tools/` | tidak ada tool LLM baru untuk wake (runtime), kecuali `xyrion wake` CLI; Activity & Inbox |
| `README.md`, `docs/architecture.md` | dokumentasi wake 2.0, data, gate, privasi, protokol uji |

**Test (wajib):**
- Rust unit: ring buffer & pre-roll slicing; protokol helper parse; `classify` strict/lenient/off; matcher far; auto-save hard-negative (file + meta); gate policy high-conf bypass (score tinggi/mid/low, fan/room floor); `AcceptCommand` tidak lagi menerima speech tanpa verifikasi di mode strict.
- Python: `wake_train.py` dengan sesi mini buatan (4 pos per kelas, neg talk/media/ambient, hard-neg, noise) → holdout, synthetic neg, gate policy; backward compat sesi lama 36/5/2; `--synthetic-neg off`; eval.
- Integration: mock WAV melalui pipeline (bisa pakai TTS/utterance sintetis + `xyrion wake test`); test full `cargo test --all-targets`; `xyrion selftest` ditambah cek konfigurasi wake/overlay/doctor.
- Lapangan: protokol §3.9.

### 3.9 Protokol uji lapangan & kriteria lulus
**Fase 0 (baseline, setelah W1–W2 ada logging tetapi sebelum ganti model):** 10 menit YouTube campuran (lofi + video bicara) + 10 menit obrolan sendiri tanpa frasa wake + 20 panggilan jauh (2,5–3,5 m) + 20 dekat, dengan model 05:44 → catat false accept, false trigger, miss, alasan (gate/model/STT/verifikasi).

**Setelah retrain (kriteria lulus gelombang 1):**
| Uji | Target |
|---|---|
| YouTube/lofi 15 menit (tanpa frasa wake) | **0 perintah diterima**; false trigger mentah (model) ideal ≤ 2, semua di-drop verifikasi & tersimpan hard-negative; tidak ada chat/TTS |
| Obrolan sendiri 10 menit (tanpa frasa wake) | **0 perintah diterima**; false trigger ideal 0–1 |
| Fan25/fan60 + ambient baru | **0 deteksi** (dengan/tanpa gate) |
| Panggilan dekat 20× | ≥ 19/20 diterima (trigger + verifikasi) |
| Panggilan jauh 20× (2,5–3,5 m, kipas/ruangan normal) | **≥ 17/20 (85%)** diterima; miss dicatat & klip `near-miss` |
| Frasa sebelum perekaman ("Hei Xyrion" … jeda … perintah) | ≥ 9/10 diterima (pre-roll menangkap frasa) |
| Latensi tambahan verifikasi | ≤ 1,5 dtk (base) / ≤ 0,8 dtk (tiny); tidak memblokir capture perintah |
| Regresi | near recall tidak turun; model lama tetap bisa di-rollback; `cargo test` hijau |

**Skenario lapangan:** 2 sesi berbeda (mis. siang kipas, malam tenang); satu sesi sambil YouTube lofi 70%; catat di `docs/` atau `plan.md` evidence log. Lulus 2 sesi berturut-turut → W dianggap selesai; jika belum, analisis log (gate vs model vs verifikasi) dan iterasi data/threshold.

### 3.10 Estimasi & risiko W
| Item | Estimasi | Risiko | Mitigasi |
|---|---|---|---|
| W1 ring buffer + protokol + auto-save | M–L (0,5–1 hari) | Sedang (ring buffer di jalur audio; memori/CPU) | buffer 16 kHz mono 15 dtk ≈ 480 KB; lock ringan; tes unit; fallback jika ring gagal → perilaku lama |
| W2 trainer v2 (kelas, synthetic neg, hard-neg, gate policy) | L (1 hari) | Sedang (kompleksitas training/eval) | backward compat; `--eval-only`; tes sesi mini; simpan metrics lengkap |
| W4 verifikasi 2 tahap | L (1 hari) | Tinggi (far STT bisa meleset; latensi) | base model; matcher toleran; `lenient` switch; near-miss; uji far nyata; paralelkan STT pre dengan capture |
| W5 hard-neg/near-miss capture & aksi | M (0,5 hari) | Rendah | file+JSON; bank manager; toggle; privasi |
| W7/W8 UI wizard + health card | L (1 hari) | Sedang (banyak state UI + i18n + tes) | reuse pola wake UI; tes kunci; pesan backend ID + fallback EN |
| W9 uji lapangan & tuning | 0,5–1 hari + waktu user | Sedang (hasil tergantung data) | protokol jelas; target longgar di jauh (85%); iterasi data |
| **Total** | **± 3–4 hari** (target 2–3 hari fokus + paralel) | | |

**Risiko produk:** (1) verifikasi strict menolak far call karena STT tidak menangkap "Hei Xyrion" → mitigasi: base/small, matcher, latih data jauh, `lenient` switch, near-miss; (2) YouTube tetap lolos jika model menilai tinggi & STT halusinasi frasa → hard-neg + media neg + synthetic neg + speaker ID nanti; (3) merekam obrolan/YouTube di negatif berisiko privasi → lokal, tidak di-backup default, retensi/hapus; (4) retrain berulang bikin model lama hilang → simpan 3 model terakhir + rollback di UI; (5) waktu user merekam → sesi dirancang ≤ 8 menit, bisa dilakukan 1–2 kali.

---

## 4. Pilar O — Overlay 2.0 (Quickshell layer-shell, interaktif penuh)

**Tujuan:** lapisan visual interaktif di atas semua jendela untuk "mata & tangan" AI: menunjukkan gambar **langsung tanpa title bar/teks** (hanya gambar + kontrol minimal), galeri/slide, pointer/highlight, corat-coret & tulis di layar, teks/HUD, tombol aksi; sekaligus **menggantikan peran `tampilkan` untuk gambar/galeri** (dokumen panjang tetap jendela artefak). Overlay harus terasa seperti bagian dari Xyrion: gelap, tenang, cyan sebagai aksen AI, amber untuk perhatian, animasi halus, tidak pernah "nyangkut" atau merebut klik tanpa izin.

### 4.1 Prinsip desain overlay
1. **Dua mode input eksplisit:**
   - **`passive` (click-through):** pointer, highlight, draw/ink, teks/HUD, toast. Tidak menerima klik/keyboard; klik tembus ke aplikasi di bawahnya; auto-hide.
   - **`interactive` (penuh):** viewer gambar, galeri, slide, pilihan/tombol. Menerima klik, scroll, drag, keyboard; **modal** — overlay menutupi layar, klik di luar gambar/Esc menutup, fokus keyboard kembali ke jendela sebelumnya. Default untuk gambar/galeri/slide = interactive (sesuai pilihan "interaktif penuh"); AI bisa minta `mode="passive"` bila gambar hanya ingin ditunjukkan sekilas tanpa merebut input.
2. **Satu scene, banyak layer.** Scene = susunan layer ber-z (backdrop → konten → anotasi → pointer → HUD → kontrol). Perintah `show` mengganti scene; `append`/`update`/`clear` untuk layer tertentu; tiap layer bisa `ttl_ms`.
3. **Proses terpisah, bukan di dalam egui.** Overlay berjalan sebagai proses **Quickshell/QML** (`qs -p <data>/tools/overlay`), di-spawn lazy oleh core, berkomunikasi lewat Unix socket JSON-lines; jika gagal → fallback ke `tampilkan` window + pesan jelas.
4. **Layer-shell native niri:** `WlrLayershell.layer = Overlay`, `exclusionMode = Ignore` (tidak menggeser tata letak), `keyboardFocus = None` (passive) / `Exclusive` (interactive), `mask = Region{}` kosong (passive, click-through) / penuh (interactive). Anchors semua tepi, margin 0, ukuran = output; koordinat = **ruang logis** (1536×864; skala 1.25).
5. **Aman & bisa dihentikan:** `Esc` (interactive), klik luar, tombol ×, `xyrion stop`, hotkey panic niri, menu tray "Tutup overlay", atau watchdog (default 10 menit) selalu menutup overlay; overlay tidak pernah aktif tanpa scene; tidak ada overlay "hantu".
6. **Lokal & privat:** hanya core lokal yang bisa mengirim perintah (socket 0600); gambar URL diunduh/di-cache oleh core atau ditolak (default: hanya path lokal + URL yang diizinkan); tidak ada remote control; tidak meniru dialog sistem/keamanan.
7. **Ekstensibel:** layer types = registry komponen QML; skill/CLI bisa memanggil `xyrion overlay …`; ke depan: caption TTS, timer/progress, whiteboard, papan skor, dsb.
8. **Orb sebagai aktor & kursor AI (O11–O13):** orb adalah lapisan persisten di atas scene overlay; ia yang "memimpin" animasi (terbang, menunjuk, menarik kartu, melingkari). Orb **tidak** menggantikan panah OS; ia aktor visual + status; pointer nyata digerakkan `xyrion-absptr` saat AI perlu menunjuk/mengklik. Compact window tetap fallback bila overlay gagal.

### 4.2 Arsitektur & komponen

```
┌─ Xyrion (Rust, egui) ──────────────────────────────────────────────┐
│  LLM tool `overlay` / `tampilkan` / `xyrion overlay` CLI / skills   │
│        │                                                            │
│        ▼                                                            │
│  src/overlay.rs  (OverlayClient: spawn lazy, socket JSON-lines,     │
│                   request/response, events, watchdog, fallback)     │
│        │  $XDG_RUNTIME_DIR/xyrion-overlay.sock                      │
│        ▼                                                            │
│  qs -p <data>/tools/overlay --allow-duplicate  (Quickshell/QML)     │
│    shell.qml → OverlayHost.qml (PanelWindow layer=Overlay)          │
│    SocketServer → SceneStore → layer components                     │
│    theme/Theme.qml (token Xyrion + Noctalia)                        │
│    components: Backdrop, ImageViewer, Gallery, Pointer, Highlight,  │
│                DrawLayer, TextLayer, HudLayer, Controls              │
└─────────────────────────────────────────────────────────────────────┘
```

**Kenapa Quickshell + bukan GTK4/egui:**
- Quickshell (`noctalia-qs 0.0.12`) sudah terpasang & dipakai Noctalia; modul `Quickshell.Wayland` (`PanelWindow`/`WlrLayershell`), `Quickshell.Io` (`SocketServer`, `Socket`), `Quickshell.Niri` tersedia; QML punya animasi/scene-graph GPU, `Image`, `Canvas`/`Shape`, `Text`, mouse/keyboard events, dan **mask/input region** untuk click-through.
- `gtk4-layer-shell 1.3` + Python gi tidak mengekspos `set_input_region` (tidak ada di binding) → click-through sulit; egui/eframe tidak mendukung wlr-layer-shell/always-on-top di Wayland.
- Proses QML idle saat overlay tersembunyi; startup pertama ± 0,3–0,7 dtk (prewarm opsional); memori ± 60–120 MB hanya saat aktif; mati otomatis setelah idle 5 menit.

**File & modul (rencana):**
| Lokasi | Isi |
|---|---|
| `overlay/shell.qml` | root `ShellRoot`/`PanelWindow`; instance tunggal; `SocketServer` di `$XDG_RUNTIME_DIR/xyrion-overlay.sock`; handshake `{"event":"ready","v":1}`; routing request→SceneStore; shutdown bersih |
| `overlay/OverlayHost.qml` | `PanelWindow` per screen (default: focused output; multi-screen nanti), layer-shell props (`WlrLayershell.layer: WlrLayer.Overlay`, `exclusionMode: Ignore`, `keyboardFocus` None/Exclusive, `mask`), background transparan, anchors, animasi root, keyboard handler (Esc/arrow/zoom), mouse handler |
| `overlay/SceneStore.qml` | state scene: `mode`, `dim`, `layers[]`, `actions`, `close_on_click_outside`, `watchdog`; methods `show/replace/append/update/clear/close`; events ke socket (`closed`, `action`, `navigate`) |
| `overlay/components/Backdrop.qml` | dim `#02060c` 0–80% + vignette halus; fade |
| `overlay/components/ImageViewer.qml` | gambar fit/cover/actual; zoom (wheel 1×–5×, pinch opsional), pan (drag), double-click reset, tombol zoom +/−/fit, caption pill, shadow/rounded/border; fallback placeholder/error |
| `overlay/components/Gallery.qml` | strip thumbnail / panah, counter `2/5`, slide auto-advance, progress dots, keyboard ←/→, swipe (trackpad opsional), actions/buttons |
| `overlay/components/Pointer.qml` | ring/pulse/arrow/spotlight + label pill; animasi masuk & pulse; multi-step sequence (`steps: [{x,y,label,duration_ms}]`); passive |
| `overlay/components/Highlight.qml` | kotak/elips/region dengan glow + label; anchor dari OCR/window/region; passive |
| `overlay/components/DrawLayer.qml` | stroke bebas (points, smoothing, round cap, glow), shapes (line/arrow/rect/ellipse/underline), teks callout; draw-on animation; `ttl_ms`/fade; passive |
| `overlay/components/TextLayer.qml` | teks/HUD pill (posisi top/center/bottom/at), judul+body, progress bar, status; passive |
| `overlay/components/Controls.qml` | tombol tutup (×), hint bar (`Esc tutup · scroll zoom · drag geser`), tombol aksi (primary/secondary), counter; hanya interactive |
| `overlay/OrbLayer.qml` + `OrbBubble.qml` + `OrbMenu.qml` | **O11–O13:** orb persisten (state machine hidden/arriving/idle/listening/thinking/speaking/acting/awaiting/error), hit area orb saja, drag + simpan posisi, bubble input mini, context menu klik kanan, tooltip, mask dinamis (orb ± bubble); z di atas scene |
| `overlay/components/OrbVisual.qml` | port preset `reactor` ke `ShaderEffect` (uniform time/resolution/accent/intensity/state/preset) + fallback `Canvas`/ring sederhana; 30–60 fps; berhenti saat hidden |
| `overlay/components/PointerTether.qml` + `Motion.qml` | tether/arc orb→target, trail, ring/ripple; token durasi/easing/spring & `reduced_motion`; koreografi card-pull, draw-on, state orb |
| `src/cursor.rs` (atau di `overlay.rs`) | bridge `xyrion-absptr` (socket `$XDG_RUNTIME_DIR/xyrion-absptr.sock`): baca posisi kursor (`status`), `move/click` untuk `move_cursor` & `xyrion orb act`; tidak dipakai saat user menggerakkan mouse sendiri |
| `overlay/theme/Theme.qml` | token warna/radius/shadow/font/durasi (lihat §5.2); mengikuti accent Xyrion; palet Noctalia sebagai aksen perhatian |
| `src/overlay.rs` | `OverlayClient`: materialize QML (embed via `include_str!` / daftar file), spawn `qs -p <dir> --allow-duplicate`, cek socket, `show/update/clear/ping/shutdown`, timeout, event callback → `SharedState` (Activity/overlay status), auto-restart (maks 3× backoff), fallback |
| `src/backend/tools/overlay.rs` | tool LLM `overlay` + validasi + anchor resolution (`layar`) + Activity + error messages; permission `overlay` |
| `src/backend/tools/layar.rs` | native `layar` (Q0/O1): `info`, `windows`, `screenshot`, `ocr`, `find`; hide overlay sebelum capture; koordinat logis; cache screenshot |
| `src/ui/artifacts.rs` + `src/media/mod.rs` + `src/backend/tools/system.rs` | routing `tampilkan` → overlay/window (`target: auto|overlay|window`), fallback, title/caption, Activity; `plan_tampilkan` tetap sumber klasifikasi |
| `src/main.rs` / `src/ipc.rs` | `xyrion overlay …`, `xyrion stop` → clear overlay, `xyrion doctor`, forwarding IPC saat app berjalan; mode standalone untuk debug |
| `src/config.rs` | `[overlay] enabled=true`, `default_mode="interactive"`, `max_session_s=600`, `idle_shutdown_s=300`, `qml_dir=""`, `image_cache_dir=""`, `allow_remote_images=false`, `dim=45`; `[audio]` wake settings |
| `src/state.rs` | `overlay: {active, scene_id, mode, title, since}`, event ring untuk Activity; dipakai tray/CLI |
| `assets/` atau `overlay/` | file QML dibundel/di-embed; `materialize_overlay` menulis ke `<data>/tools/overlay/` bila berubah (pola sama dengan `wake_*.py`) |

**Orb layer (O11–O13):** orb **bukan** salah satu scene layer biasa; ia layer persisten di `OverlayHost` (satu orb per output fokus) di atas scene; state & posisi disimpan core (`overlay.rs`), overlay menggambar & menganimasikan; perintah `orb show|hide|state|pos|pin|bubble|menu` dan event `orb_click|orb_bubble_send|orb_bubble_mic|orb_menu|orb_moved|orb_double_click`; kartu interaktif = scene seperti biasa.

**Protokol IPC (JSON-lines, v1) — draft:**
```json
// core → overlay
{"v":1,"id":"r7","op":"show","scene":{
   "mode":"interactive","dim":0.55,"close_on_click_outside":true,
   "watchdog_ms":600000,"clear_on_new_turn":false,
   "layers":[
     {"type":"image","src":"/home/xiryuu/Pictures/hasil.png","title":"Hasil","fit":"contain","interactive":true},
     {"type":"text","text":"Hasil analisis","position":"top","ttl_ms":3000}
   ],
   "actions":[{"id":"buka","label":"Buka file"},{"id":"tutup","label":"Tutup","role":"close"}]
}}
// overlay → core
{"event":"ready","v":1}
{"id":"r7","ok":true,"mode":"interactive"}
{"event":"closed","reason":"escape|click_outside|close_button|timeout|clear|action"}
{"event":"action","id":"buka","label":"Buka file"}
{"event":"error","id":"r8","message":"image not found: …"}
```
- `op`: `show` (ganti scene), `update` (patch field), `append` (tambah layer), `clear` (`all`/`layer_id`), `ping`, `shutdown`, `suspend` (`ms` — sembunyikan sementara untuk screenshot).
- `show`/`append` idempoten by `id`; core membatasi ukuran scene (mis. ≤ 32 layer, ≤ 4 MB JSON), path gambar harus ada & diizinkan; URL `http(s)` hanya jika `allow_remote_images` & diunduh ke `~/.cache/xyrion/overlay/` dulu (QML hanya load `file://`).
- Event `action`: core menambahkan pesan user sintetis `[overlay] <label>` ke chat (atau Activity + injeksi turn; hanya untuk `actions` yang didefinisikan AI; `role:"close"` menutup tanpa kirim) — keputusan final di W/O audit (lihat §10 open questions).
- Mode `interactive` default untuk `image`/`gallery`/`slides`; `passive` untuk `pointer`/`highlight`/`draw`/`text`/`hud`; `show` boleh `mixed` (layer interaktif + pasif sekaligus) — input aktif jika ada layer interaktif.

### 4.3 Layer types & kemampuan

| Layer | Param utama | Perilaku | Mode |
|---|---|---|---|
| `backdrop` | `dim` 0–0.8, `vignette` | Gelap di belakang konten; pada pointer/spotlight bisa dicampur | — |
| `image` | `src/path`, `fit` (`contain`/`cover`/`actual`), `rect?`, `title?`, `caption?`, `radius`, `shadow`, `zoom` (`min/max`), `pan`, `controls` | Viewer interaktif; zoom wheel/drag; double-click reset; caption pill; tombol ×; klik luar tutup; `Esc`; pan hanya jika zoom > fit | interactive (atau passive sekilas) |
| `gallery` | `items:[{src,title?,caption?}]` atau `paths`, `index`, `interval_ms?`, `loop`, `thumbnails`, `actions` | Slide/gallery; ←/→, klik panah, dots/counter; tombol aksi; auto-advance opsional | interactive |
| `slides` | alias gallery dengan `interval_ms` + `progress` | Presentasi otomatis/manual | interactive |
| `pointer` | `x,y` atau `anchor{text|window|region}`, `label`, `style` (`ring`/`pulse`/`arrow`/`spotlight`), `radius`, `color`, `duration_ms`, `steps[]` | Ring/glow + pulse + label; sequence untuk tur; tidak merebut input; auto-hide; `move_cursor?` (panggil absptr) | passive |
| `highlight` | `rect{x,y,w,h}` atau `anchor`, `shape` (`box`/`ellipse`), `label`, `color` | Kotak/elips glow + label; cocok untuk OCR bbox/tombol | passive |
| `draw` | `strokes:[{points,color,width,arrow,close,smooth}]`, `shapes:[{type,rect/from-to,color,width}]`, `write:[{x,y,text,size,color}]` | Ink/annotation; draw-on; glow; fade/ttl; persisten sampai scene diganti/clear | passive |
| `text` | `text`, `title?`, `position` (`top`/`center`/`bottom`/`at x,y`), `style` (`banner`/`pill`/`card`), `ttl_ms` | HUD/teks singkat; max-width 70%; word-wrap | passive |
| `hud` | `text`, `progress` 0–1, `icon?`, `ttl_ms` | Status/progress kecil (mis. "Mencari… 60%") | passive |
| `toast` | `text`, `action?` | Notifikasi singkat pojok (mis. "Salah deteksi? Simpan") — untuk gelombang 2; v1 pakai tray/Inbox | passive/interactive |
| `actions` | `[{id,label,role?}]` | Tombol di Controls (bawah/tengah); klik → event `action` | interactive |
| `orb` (persisten, bukan scene) | state, posisi, pinned, autohide, bubble/menu; lihat §4.6 | Orb AI/kursor: terbang, menunjuk, tether, menarik kartu; tidak merebut klik di luar area orb; di atas scene | interactive hanya area orb/bubble |

**Tabel routing `tampilkan` → overlay/jendela (default `target="auto"`):**

| Permintaan / format | Tujuan default | Catatan |
|---|---|---|
| `format="image"` (1 path/URL) | **overlay viewer interaktif** | tanpa title bar; caption = `title`; fallback window bila overlay mati |
| `paths` >1 gambar / `format="gallery"` | **overlay gallery** | `title` jadi caption; fallback window |
| `format="mermaid"`, `markdown`, `text`, `csv`, `json`, `document`, `office`, `pdf`, `audio`, `video` | **jendela artefak** (seperti sekarang) | dokumen panjang/tabel/kode tetap lebih nyaman & persisten |
| `target="window"` / `target="overlay"` | paksa | `tampilkan(target="window")` untuk gambar = perilaku lama |
| `content` teks biasa yang terdeteksi path gambar | overlay image | `auto` mengikuti klasifikasi `media::plan_tampilkan` |
| `overlay` tool (`pointer`,`highlight`,`draw`,`image`,`gallery`,`slides`,`text`,`hud`,`clear`) | overlay | aksi visual/annotasi; tidak membuka jendela |

- **Prompt guidance baru:** "Untuk menunjukkan gambar ke user → `tampilkan`/`overlay image` (overlay, tanpa title bar). Untuk menunjuk/melingkari/menulis di layar → `overlay` (butuh koordinat; panggil `layar ocr` dulu, jangan menebak). Untuk laporan/tabel/dokumen → `tampilkan` (jendela). Bersihkan overlay saat selesai bila mengganggu → `overlay clear`. Jangan memakai overlay untuk meniru dialog sistem."
- **`layar` native (Q0/O1)** — prasyarat anchor:
  - `layar(action="info")` → output logis & skala, ukuran, window fokus, status overlay.
  - `layar(action="windows")` → daftar window niri (id, app_id, title, workspace, fokus).
  - `layar(action="screenshot", path?="")` → sembunyikan overlay (suspend) dulu, `niri msg action screenshot-screen --path`, kembalikan path + ukuran fisik/logis; cache `~/.local/share/xyrion/screenshots/last.png`.
  - `layar(action="ocr", query?="", path?="")` → tesseract TSV (`eng` dulu; `ind` bila terpasang) → baris teks + bbox **logis** (`x,y,w,h`, center); jika `query` → filter/skor kecocokan, urutkan; bisa dipakai `overlay pointer --text "Unduh"`.
  - `layar(action="find", text="…")` → kandidat terbaik (center, bbox, confidence, text); error jika tidak ada/ambigu (kembalikan kandidat).
  - `overlay` anchor: `anchor: {text: "…"}` → core panggil `layar find` → koordinat; `anchor: {window: "…"}` → bbox window (dari niri; bila tidak tersedia → error + minta OCR); `anchor: {region: [x,y,w,h]}`.
- **Interaksi dengan screenshot skill:** `computer_use`/`screenshot` dapat memanggil `xyrion overlay suspend 1500` (atau core menyediakan penanda) sebelum capture agar overlay tidak menutupi layar; `layar` selalu hide/restore. Overlay aktif tidak boleh membuat OCR membaca teks overlay sendiri.
- **Multi-output:** target default = output fokus (`niri msg --json focused-output` / Quickshell `Screens`); `screen: "eDP-1"` opsional; layer di output lain nanti (server single output dulu; struktur `OverlayHost` per screen sudah disiapkan).
- **Screen lock / fullscreen:** uji overlay di atas aplikasi fullscreen (Zen/YouTube fullscreen, game) & saat layar terkunci; jika layer-shell muncul di lockscreen → hide via watchdog/`loginctl`/niri event; minimal TTL + panic. Catat sebagai QA wajib.
- **Tampilan gambar & media:** format didukung Qt: PNG, JPEG, WebP, GIF (AnimatedImage bila mudah), SVG; tidak untuk PDF/video di overlay v1 (tetap jendela). Ukuran file dibatasi (mis. ≤ 40 MB) & di-cache; path via `~`/absolut; URL hanya jika diizinkan.

### 4.4 Tool `overlay` — kontrak untuk LLM

**Nama:** `overlay` (built-in tool baru, total 24 → 25 + `layar` → 26; atau `layar` terpisah). Permission: kategori baru **`overlay`** (default **Auto**; bisa Confirm/Block). Activity: satu entri per panggilan (`Overlay: image — Hasil`, `Overlay: pointer — Unduh`, `Overlay: clear`).

**Skema (ringkas; detail final di kode):**
```
overlay(
  action: "image" | "gallery" | "slides" | "pointer" | "highlight" | "draw" | "text" | "hud" | "show" | "update" | "clear" | "close" | "status",
  # umum
  id?, title?, caption?, mode?: "interactive"|"passive", dim?: 0..80, screen?, ttl_ms?, clear_on_new_turn?,
  # image/gallery/slides
  path?, paths?: string[], index?, fit?: "contain"|"cover"|"actual", interval_ms?, loop?, thumbnails?: bool,
  actions?: [{id, label, role?: "primary"|"secondary"|"close"}],
  # pointer/highlight (pilih salah satu anchor)
  x?, y?, anchor?: {text?|window?|region?: [x,y,w,h]}, label?, color?, style?, radius?, duration_ms?,
  steps?: [{x?, y?, anchor?, label?, duration_ms?}],
  # draw
  strokes?: [{points: [[x,y],…] | [{x,y},…], color?, width?, arrow?: bool, close?: bool}],
  shapes?: [{type: "line"|"arrow"|"rect"|"ellipse"|"underline", from?: [x,y], to?: [x,y], rect?: [x,y,w,h], color?, width?}],
  write?: [{x, y, text, size?, color?}],   # tulis teks di kanvas (bukan input keyboard)
  # text/hud
  text?, position?: "top"|"center"|"bottom"|[x,y], style?: "banner"|"pill"|"card", progress?: 0..1,
  # scene mentah
  scene?: {mode?, dim?, layers?: […], actions?: […], close_on_click_outside?, watchdog_ms?}
)
```
**Contoh pemakaian AI:**
- `overlay(action="image", path="~/Pictures/Screenshots/hasil.png", title="Hasil analisis", mode="interactive")`
- `overlay(action="gallery", paths=["~/Pictures/a.png","~/Pictures/b.png"], title="Perbandingan", interval_ms=0)` → navigasi manual
- `overlay(action="pointer", anchor={text:"Unduh"}, label="Klik di sini", duration_ms=6000)`
- `overlay(action="highlight", anchor={text:"Masuk"}, label="Tombol login")`
- `overlay(action="draw", shapes=[{type:"arrow", from:[420,210], to:[980,360]}], write=[{x:430,y:180,text:"Alur login"}])`
- `overlay(action="text", text="Jadwal besok: 2 kelas · mulai 07.30", position="top", ttl_ms=8000)`
- `overlay(action="show", scene={mode:"interactive", layers:[{type:"image",...},{type:"pointer",...}]})`
- `overlay(action="clear")` / `close`

**Aturan untuk AI (masuk prompt):**
1. Koordinat selalu **logis** (1536×864); jangan menebak — panggil `layar ocr`/`find` dulu; lebih baik pakai `anchor.text` daripada `x,y`.
2. `interactive` hanya untuk gambar/galeri/slide/tombol; pointer/highlight/draw/text/hud → passive (jangan merebut input).
3. Gambar tunggal → overlay; laporan/tabel/kode/PDF/video → `tampilkan` jendela; jangan buka window untuk gambar biasa.
4. Bersihkan overlay bila sudah selesai/diganti (`overlay clear`) atau biarkan auto-hide; jangan menumpuk scene lama.
5. Jangan menampilkan konten sensitif (password/token) di overlay; jangan meniru dialog sistem.
6. **Orb bukan tool LLM:** AI memicu animasi orb lewat `overlay image/gallery/pointer/draw` dan `tampilkan` (card pull); `xyrion orb act x y` hanya untuk skill `computer_use`/CLI; jangan meminta AI mengatur posisi orb kecuali lewat tool overlay terkait.

### 4.5 Implementasi & QA overlay
**Tahapan (rinci di §8):**
- **O0 — Spike (0,5 hari):** buktikan layer-shell Quickshell di niri: window transparan full-screen, `layer=Overlay`, `exclusionMode=Ignore`, passive (mask kosong, klik tembus) & interactive (`keyboardFocus=Exclusive`, mask penuh, Esc/klik luar), ambil screenshot untuk bukti; ukur startup/CPU/memori. Risiko utama diuji paling awal.
- **O1 — `layar` native** (Q0): tool + CLI + tes OCR + anchor; hide overlay.
- **O2 — Host overlay & IPC:** `src/overlay.rs`, QML host, SocketServer, protocol, spawn/lifecycle/watchdog/fallback, theme tokens, `xyrion overlay ping/status/clear`, `xyrion stop` clear; tes Rust.
- **O3 — Image viewer interaktif:** image layer, zoom/pan/close/caption/hint/backdrop/shadow; fallback error; tes manual + screenshot.
- **O4 — Gallery/slides/actions:** navigasi, counter, dots, thumbnails, auto-advance, tombol; event `action`.
- **O5 — Pointer/highlight/anchor:** OCR anchor, window/region, pulse/sequence, spotlight; `layar` → `overlay`.
- **O6 — Draw/ink/shapes/text/HUD:** smoothing, arrow, write, draw-on, ttl/fade, scene composition.
- **O7 — Tool `overlay`, routing `tampilkan`, prompt, permission, Activity:** update `tools/mod.rs`, `system.rs` `tool_tampilkan`, `media::plan_tampilkan` (target), `prompt.rs`, `checks.rs`/selftest, README; fallback window.
- **O8 — QA & hardening:** matriks uji, perf, crash/kill, lock/fullscreen, layar kecil/besar, screenshot exclusion, pointer accuracy, docs/evidence.

**QA matrix (wajib):**
| Kasus | Harapan |
|---|---|
| `overlay image` di desktop & di atas jendela fullscreen (Zen/YouTube) | Muncul di atas; tanpa title bar; gambar tidak terpotong; Esc/klik luar/× menutup; fokus kembali |
| `overlay pointer anchor text` | OCR menemukan teks → ring+label di posisi benar (logis); klik di area overlay **tembus** ke tombol di bawahnya |
| `overlay draw` di atas aplikasi apapun | Coretan tampil; klik tembus; auto-fade/clear; tidak ada sisa |
| `overlay text/hud` | Pill tidak menutupi konten penting; word-wrap; auto-hide |
| Gallery 3 gambar | ←/→, klik panah, counter, tombol aksi → event ke chat/Activity |
| `tampilkan` gambar tunggal | Overlay (bukan window); `target="window"` → window |
| `tampilkan` markdown/tabel/PDF | Tetap jendela seperti sekarang |
| Overlay mati/di-kill | Tool error jelas; `tampilkan` image fallback window; restart ≤3× backoff; tidak crash |
| `xyrion stop` / hotkey panic / tray "Tutup overlay" | Overlay langsung hilang; wake/TTS/cancel sesuai |
| Screenshot (`layar`/`computer_use`/`screenshot`) saat overlay aktif | Overlay tidak ikut tertangkap (suspend/restore) |
| Layar terkunci / idle lama | Overlay tidak nyangkut di lockscreen; watchdog menutup |
| Noctalia/Quickshell bersamaan | Tidak saling mengganggu (instance config terpisah; `--allow-duplicate`) |
| Multi-monitor (bila tersedia) | Default output fokus; `screen` eksplisit; tidak muncul di output salah |
| **Orb summon** (wake/hotkey/tray) | Orb terbang masuk 240–300 ms dari tepi/posisi terakhir; label status tampil; tidak ada jendela compact yang muncul |
| **Orb state** | Listening rings / Thinking swirl / Speaking pulse / Executing acting / Error pink — sesuai `AssistantState`; tidak ada flicker saat transisi |
| **Klik orb → bubble** | Bubble kecil muncul di dekat orb (clamp layar); input fokus; Enter kirim, Esc/klik luar tutup; klik di luar orb+bubble tembus ke aplikasi |
| **Drag orb** | Orb mengikuti pointer; lepas → posisi disimpan; tidak memblokir klik aplikasi lain di luar area orb; posisi di-clamp safe area |
| **Klik kanan / double-click orb** | Menu konteks (Salah deteksi, Tadi aku panggil, Pin, Tutup overlay, Buka dashboard, Keluar); double-click → dashboard |
| **Orb = kursor AI** | `overlay pointer`/`overlay image`: orb meluncur + tether; pointer nyata bergerak via absptr hanya bila `move_cursor`/`orb act`; user menggerakkan mouse → orb berhenti mengejar |
| **Card pull** | Orb terbang ke anchor → tether → kartu scale/translate/opacity spring 260–320 ms; kartu bisa di-zoom/pan/close; close → orb kembali/dock |
| **Real window** | Orb gestur ke titik spawn + niri `window-open` 200 ms; tidak ada klaim "ditarik pixel-perfect"; `move-floating-window` diuji |
| **Reduced motion** | Fade 80–120 ms; tanpa spring/trail/pulse/draw-on; orb tetap berfungsi |
| **Orb fallback** | Overlay mati → compact window 420×420 muncul (fallback); setelah overlay hidup lagi, orb kembali (tidak ada dua-duanya) |
| **Performa orb** | Hidden: CPU ~0; aktif idle ≤ 2–4% CPU; animasi 30–60 fps; memori overlay ≤ 150 MB; baterai tidak boros |

**Test otomatis:** Rust unit — scene/protocol serde, validasi tool (action/arg), anchor resolution (mock OCR), routing `tampilkan` (image→overlay; markdown→window; target override; fallback), `layar` OCR bbox→logis, permission; orb state mapping (`AssistantState`→orb state, auto-hide, pin, posisi clamp, `window_mode` `"orb"` → tidak menampilkan compact), CLI/IPC `xyrion orb`; integration lokal `scripts/overlay_smoke.sh` (spawn `qs`, kirim `show image` + `orb show`, cek socket & screenshot niri, kirim `clear`/`orb hide`); QML diuji manual + screenshot evidence; `cargo test --all-targets` tetap hijau.

**Estimasi & risiko O:**
| Item | Estimasi | Risiko | Mitigasi |
|---|---|---|---|
| O0 spike | 0,5 hari | Tinggi (API Quickshell/niri belum terbukti) | uji paling awal; fallback GTK4/egui-window bila gagal (keputusan ulang) |
| O1 `layar` | 0,5 hari | Sedang (OCR akurasi, skala 1.25, `eng` saja) | pakai TSV; uji pada layar nyata; pasang `ind` bila ada; confidence + kandidat |
| O2 host+IPC | 1 hari | Sedang (lifecycle/socket/crash) | watchdog, batas restart, fallback window, tes |
| O3–O6 layers | 1,5–2 hari | Sedang (QML interaksi, animasi, koordinat) | mulai viewer → pointer → draw; komponen kecil; QA screenshot |
| O7 tool+routing+prompt | 0,5–1 hari | Rendah–Sedang (prompt behavior) | skenario uji nyata dengan LLM; fallback; prompt eksplisit |
| O8 QA+hardening | 0,5–1 hari | Sedang (focus/lock/fullscreen) | matriks; panic; TTL |
| **O11 orb overlay & state** | 0,5–1 hari | Sedang (layer persisten, input/mask, posisi, fallback compact) | spike O0; hit area kecil; simpan posisi; fallback compact; tes |
| **O12 kursor AI + animasi** | 1 hari | Tinggi (port shader, springs, absptr, persepsi gerak) | port `reactor` dulu; fallback Canvas; QA screenshot; `reduced_motion`; batas FPS |
| **O13 card pull & transisi** | 0,5–1 hari | Sedang (sinkronisasi orb↔scene, window nyata terbatas) | dua kelas (kartu vs jendela); storyboard; uji niri; fallback fade |
| **Total** | **± 5–7 hari** (O0–O8 ±3–4 + O11–O13 ±2–3) | | |

**Risiko produk overlay:** (1) overlay interaktif merebut fokus/klik → default hanya untuk gambar/galeri; orb/bubble hanya area kecil; hint jelas; Esc/klik luar; panic; QA fokus; (2) Quickshell conflict dengan Noctalia → config path terpisah, `--allow-duplicate`, uji; (3) API layer-shell/Quickshell berubah → pin versi; spike dulu; fallback window/compact; (4) gambar besar/zoom bikin berat → batas ukuran, cache, zoom GPU; (5) overlay menutupi layar saat screenshot/OCR → suspend/hide; (6) screen lock → watchdog/hide; (7) prompt model salah koordinat → anchor OCR + `layar`; (8) privasi gambar → lokal, cache di `~/.cache/xyrion/overlay`, hapus otomatis; (9) **harapan kursor/orb** → panah OS tetap ada; orb aktor independen; dokumentasikan & QA; (10) **port orb shader** → spike O0; fallback Canvas/versi ringan/compact; (11) **animasi berlebihan/motion sickness** → gaya calm, `reduced_motion`, durasi ≤350 ms, tanpa shake/confetti; (12) **jendela nyata tidak bisa ditarik penuh** → kartu overlay untuk visual; jendela nyata pakai niri + gestur; uji `move-floating-window`; (13) **baterai/CPU** → orb berhenti saat hidden, idle animation ringan, FPS dibatasi; (14) **startup overlay** → prewarm process saat mode orb; fallback compact bila belum siap.


### 4.6 Orb overlay, kursor AI & animasi (O11–O13)

#### 4.6.1 Mode `orb` & lifecycle (menggantikan compact sebagai default)
- **Mode baru `[ui] window_mode = "orb"`** menjadi default untuk laptop ini; `compact` (jendela 420×420) dan `full` tetap ada sebagai opsi fallback. Dashboard/Settings tetap jendela terpisah (dibuka dari bubble orb, double-click, tray, atau `xyrion trigger`/`toggle`).
- **Orb = layer persisten** di `OverlayHost` (bukan scene layer), satu per output fokus; posisi disimpan di `~/.local/share/xyrion/overlay/orb.json` (logis, di-clamp safe area 24 px); default pertama kali di dekat kanan-bawah layar; `xyrion orb reset` mengembalikan.
- **State machine:**
  | State | Kapan | Tampilan |
  |---|---|---|
  | `hidden` | idle setelah `orb_auto_hide_ms` (default 6000) / `xyrion orb hide` / `xyrion stop` | layer tidak di-map; mask kosong; proses overlay tetap hidup (prewarm) |
  | `arriving` | summon: wake terdeteksi, `xyrion trigger`, tray "Salam", hotkey | terbang masuk dari tepi terdekat/posisi terakhir 240–300 ms, scale 0.6→1, fade; label status |
  | `idle` | visible & pinned / di antara giliran | bob ±3 px 4 dtk, glow 3 dtk, ukuran 64 px |
  | `listening` | `AssistantState::Listening` | 88 px, rings keluar 1,2 dtk, label "Mendengarkan…" |
  | `thinking` | `Thinking`/`Executing` | 88 px, ring orbit/swirl pelan, label "Mikir…"/"Mengerjakan…" |
  | `speaking` | `Speaking` | 88 px, pulse/wave ring mengikuti irama TTS (level opsional; minimal on/off), label "Ngobrol…" |
  | `acting` | AI menunjuk/draw/card pull | orb condong, trail halus, tether ke target, ukuran 72–88 px; label opsional |
  | `awaiting` | `AwaitingConfirm`/`AwaitingInput` | 88 px, ring amber double-pulse; label "Butuh jawabanmu" |
  | `error` | `Error`/`Offline` | ring pink 2× + getar halus 1×, label error singkat |
  | `hiding` | auto-hide/stop | scale 0.85 + fade 180 ms → hidden |
- **Summon & auto-hide:** wake/hotkey/tray/hotkey `Mod+Shift+Space` → `arriving`; tetap tampil selama state aktif + 6 dtk setelah kembali idle; **pinned** (`xyrion orb pin`, tray, Settings) = tidak auto-hide; `xyrion stop` → hide & cancel; `xyrion orb show|hide|toggle|pin|reset`.
- **Saat kartu interaktif terbuka:** orb tetap di atas scene (mengecil 48 px di posisi terakhir/pojok kartu) sebagai status; klik orb → bubble (di atas kartu); tombol ×/Esc/klik luar tetap menutup kartu; setelah kartu tutup orb kembali ke posisi normal / auto-hide.
- **Fallback:** overlay gagal start/mati → `window_mode="orb"` jatuh ke **compact 420×420** (perilaku lama) + log/Activity; retry overlay di background (maks 3× backoff); tidak pernah dua-duanya tampil bersamaan.
- **Config & UI:** `[ui] window_mode="orb"`, `orb_auto_hide_ms=6000`, `orb_size=64` (base), `orb_pin=false`; `[overlay] orb_enabled=true`, `orb_persist_position=true`, `reduced_motion=false`; Settings → Appearance: combo "Startup window mode" (`Orb overlay (melayang)` default / `Compact window` / `Full dashboard`), toggle "Orb selalu terlihat (pin)", slider auto-hide 2–30 dtk, "Kurangi animasi"; `[overlay]` section di config reference.
- **Preheat:** pada mode orb, overlay process di-spawn saat startup (hidden, no layer mapped) supaya summon pertama < 120 ms; jika prewarm gagal → fallback compact saat summon.

#### 4.6.2 Orb sebagai kursor AI (aktor independen)
- **Panah asli tetap milik user**; orb adalah aktor AI yang bergerak, menunjuk, menarik kartu, melingkari. Tidak ada upaya menutupi/mengganti panah OS global (tidak mungkin di niri/Wayland; lihat §2.5).
- **Koordinasi pointer nyata:** `src/cursor.rs` memakai daemon `xyrion-absptr` (`status` → posisi kursor; `move`/`click`). Saat AI perlu menunjuk/mengklik (`overlay pointer move_cursor=true`, `xyrion orb act x y`, atau skill `computer_use`), core menggerakkan pointer nyata ke target dan overlay menggerakkan orb (spring) ke target/tether; saat orb sampai → ring pulse/ripple. Saat **user** menggerakkan mouse > 6 px, orb berhenti mengejar (mode user) dan kembali ke posisi idle/pin; orb tidak pernah "berkelahi" dengan pointer.
- **Mode ai-act vs user:** orb hanya berada di dekat pointer saat AI aktif (pointer/act/card); di luar itu orb di posisi tersimpan (atau mengambang dekat orb bubble). Tidak ada overlay yang menangkap klik di area luas; hit area orb = ukuran orb + 8 px (dengan mask dinamis).
- **Hook computer_use (opsional dalam O12):** sebelum `move/click/drag` di skill `computer_use`, panggil `xyrion orb act x y` (CLI ringan; non-blocking) agar orb ikut meluncur; jika CLI gagal, skill tetap jalan seperti biasa. Tidak wajib untuk semua aksi (`ocr/info/windows` tidak).
- **Jalur gerak:** posisi orb = spring (`stiffness ~460`, `damping ~0.86`) menuju target; path melengkung ringan (quadratic bezier) untuk jarak jauh; trail 6 titik memudar (opsional, nonaktif saat reduced motion); tether = kurva bezier 2 px gradient accent→transparent dari orb ke target, animasi draw-on 180 ms + pulse 2×; ripple 180 ms saat "klik"/arrive.
- **Batasan jujur:** orb tidak bisa membuat aplikasi lain mengikuti kursor; ia hanya visual di atas layar + menggerakkan pointer nyata via uinput. Jika user butuh klik nyata, itu tetap `xyrion-absptr`/computer_use (yang sudah ada).

#### 4.6.3 Animasi & koreografi
**Token gerak:** micro 120 ms · short 180–240 ms · medium 280–320 ms · draw-on 300–700 ms; easing utama `OutCubic` (`cubic-bezier(0.22,1,0.36,1)`), spring untuk orb/kartu (`stiffness 380–520`, `damping 0.82–0.90`); stagger 40 ms; **reduced motion** → fade 80–120 ms, tanpa spring/trail/pulse/draw-on/shake.

| Event | Animasi | Durasi | Catatan |
|---|---|---|---|
| Summon orb | fly-in dari tepi/posisi terakhir + scale 0.6→1 + fade + label status | 240–300 ms | wake/hotkey/tray; tidak ada jendela compact |
| Transisi state orb | crossfade ring/morph; label slide 8 px | 180–240 ms | listening↔thinking↔speaking↔acting |
| Orb menunjuk target | orb glide (spring) ke target (offset 24 px dari label), tether draw-on, ring pulse ×2, label pill | glide 240–320 ms + hold | target dari `overlay pointer`/anchor OCR/absptr |
| **Card pull (kartu overlay)** | (1) orb terbang ke anchor 200 ms → (2) tether/arc menyala 180 ms → (3) kartu scale 0.86→1, translate 12→0 px, opacity 0→1 (spring 260–320 ms) → (4) orb settle di pojok kartu 48 px | total ~420–520 ms (konten terlihat ≤ 120 ms) | gambar/galeri/slide/ringkasan; tanpa jendela nyata |
| **Real window** | orb terbang ke titik spawn/posisi target 200 ms → tether/pulse → niri `window-open` 200 ms → orb geser ke pojok jendela/status | ~400–500 ms | jendela nyata (markdown/PDF/video); `move-floating-window` diuji; tidak ada klaim drag pixel-perfect |
| Circle/underline teks | stroke draw-on mengelilingi bbox (ellipse/rounded rect) + arrow/underline opsional; orb mengorbit ringan di sekeliling | 500–900 ms | dari `overlay highlight/draw`; glow tipis; fade 6 dtk |
| Ink/freehand & shapes | stroke draw-on per panjang (300–700 ms), arrowhead pop 120 ms, write text fade/slide 160 ms | ≤ 700 ms | dari `overlay draw` |
| Highlight | rect/ellipse stroke draw-on + fill 10% + label | 180–260 ms | auto-fade 6 dtk |
| Gallery/slide | crossfade gambar 160 ms + slide horizontal 8 px + scale 0.98→1 | 220 ms | counter/dots ikut fade |
| Bubble buka/tutup | scale 0.96→1 + fade + translate 8 px | 140–180 ms | anchor dekat orb; clamp layar |
| Kartu tutup | fade/scale 140 ms; tether snap; orb kembali ke posisi/dock 220 ms | 140–220 ms | Esc/klik luar/×/action close |
| HUD/teks | fade/slide 120–160 ms; progress interpolasi linear | — | auto-hide |
| Error/deny | ring pink 2× + getar halus 180 ms (tanpa shake keras) | 180 ms | label error singkat |
| Idle | bob ±3 px 4 dtk, glow 3 dtk | loop | nonaktif saat hidden/reduced motion |
| Trail/ripple | 6 titik memudar 240 ms; ripple 180 ms | — | opsional; nonaktif reduced motion |

**Aturan:** (1) **tanpa confetti/particle random/screen shake**; (2) animasi tidak boleh menunda konten interaktif > 350 ms — konten kartu sudah terlihat saat animasi mulai; (3) maksimal 2 objek bergerak besar sekaligus (orb + kartu); (4) jangan beranimasi saat user mengetik/membaca; (5) hormati `reduced_motion`; (6) berhenti total saat overlay hidden / app idle lama; (7) tidak beranimasi saat screenshot/OCR (`suspend`); (8) **animasi in-app egui** hanya polish ringan (fade/slide panel 120–180 ms, pesan baru fade, transisi tab); tidak ada rewrite animasi egui — fokus overlay/orb.

**Choreography card pull (detail):** orb di posisi P0 → target anchor A = pusat kartu (atau tepi atas kartu) → orb fly P0→A (200 ms, scale 1→0.8), saat 60% tether mulai draw (180 ms) → kartu muncul dari A dengan scale 0.86, opacity 0, translate +12 px → spring ke 1/1/0 (280 ms) → orb pindah ke pojok kartu (48 px, 180 ms) + status label; saat ditutup: kartu fade/scale 140 ms, tether memudar, orb kembali ke P0 (spring 220 ms) lalu idle/auto-hide. Reduced motion: kartu & orb fade 100 ms, tanpa tether/scale/translate.

#### 4.6.4 Implementasi & file (O11–O13)
- **QML:** `OrbLayer.qml` (state machine, posisi, drag, hit area, mask dinamis, klik/hover/kanan/double-click, sinkron state), `OrbVisual.qml` (ShaderEffect reactor + fallback Canvas/ring), `OrbBubble.qml` (input mini: TextEdit auto-grow, Mic/Stop, Send, "Buka dashboard"; fokus keyboard hanya saat bubble terbuka), `OrbMenu.qml` (menu konteks), `PointerTether.qml`, `Motion.qml` (token + reduced motion + helper spring/bezier), transisi card pull di `OverlayHost`/`SceneStore`.
- **Rust:** `src/overlay.rs` — state orb (`visible/pinned/state/x/y/bubble_open`), prewarm, `orb_show/hide/toggle/pin/state/pos`, event → `BackendMsg` (bubble send → `UserText`; mic → `StartListening/Stop`; dashboard → `OpenDashboard`/show window; menu → `wake wrong/miss`, `overlay clear`, `quit`); fallback compact; `src/cursor.rs` — absptr bridge (`status/move/click`) untuk `move_cursor` & `xyrion orb act`; `src/ui/mod.rs` — mode `orb`: jendela dashboard dibuat hidden/tidak ditampilkan sampai diminta; compact hanya fallback; `src/state.rs` — `orb` state + `WindowMode`; `src/config.rs` — field baru + defaults; `src/main.rs`/`src/ipc.rs` — `xyrion orb …`, `xyrion stop` hide orb + clear overlay, `trigger` summon; `src/ui/tray.rs` — item orb (Tampilkan/Sembunyikan, Pin/Unpin, Buka dashboard, Salah deteksi, Tadi aku panggil, Tutup overlay, Keluar) + tooltip state; `src/ui/settings.rs`/`i18n.rs` — combo mode, pin, auto-hide, reduced motion; `computer_use` skill — hook opsional `xyrion orb act`.
- **Test:** Rust unit — orb state mapping (semua `AssistantState`), auto-hide timer/pin, posisi clamp & persist, mode orb tidak membuat compact window, CLI/IPC orb, fallback compact, `xyrion stop`; QML manual + screenshot evidence (summon, bubble, card pull, circle, reduced motion, fallback); QA matrix §4.5; `cargo test --all-targets` hijau.
- **Estimasi:** O11 0,5–1 hari · O12 1 hari · O13 0,5–1 hari → **+2–3 hari**; total O **±5–7 hari**; total gelombang 1 **±9–12 hari**.
- **Urutan:** O0 spike (termasuk uji port shader orb sekilas + `move-floating-window`) → O1 `layar` → O2 host/IPC → **O11 orb layer + state + fallback** → O12 kursor/animasi → O3–O6 viewer/pointer/draw (memakai orb/tether) → O13 card pull & transisi → O7–O8 tool/routing/QA. (Jika waktu mepet: O11+O3+O7 dulu; O12/O13 bisa disusulkan.)

---

## 5. UI / UX / Desain

### 5.1 Prinsip
- **Tenang & gelap:** Xyrion adalah asisten pribadi yang menemani; overlay tidak boleh terasa seperti pop-up iklan. Latar gelap, glass tipis, aksen cyan; amber hanya untuk "perhatikan ini"; tidak ada flashing/particle berlebihan.
- **Cepat & bisa dilewati:** semua animasi 150–240 ms; `Esc`/klik luar/× selalu menutup; overlay passive tidak pernah menghalangi kerja.
- **Jelas status:** pengguna selalu tahu apakah Xyrion mendengarkan, mikir, ngomong, atau overlay aktif; wake yang diabaikan/dijeda terlihat di Inbox/Activity/tray (bukan diam-diam).
- **Bahasa Indonesia utama** untuk copy baru; kunci i18n EN tetap ditambahkan (tes paritas kunci tetap jalan), terjemahan EN boleh ringkas.
- **Tidak menambah setting yang tidak perlu:** overlay punya 3–4 toggle; wake punya wizard + health card; tidak ada theme editor/light mode/kustomisasi berat.

### 5.2 Token desain
| Token | Nilai | Pemakaian |
|---|---|---|
| `bg` | `#050b12` | latar app/overlay solid |
| `surface` | `#0b1622` / rgba(11,22,34,0.92) | kartu, pill, panel |
| `border` | `#1c2c3a` / rgba(255,255,255,0.08) | garis, outline |
| `text` | `#e2eefa` | teks utama |
| `muted` | `#8b9bab` | teks sekunder |
| `accent` | `#22d3ee` (mengikuti `ui.accent`) | aksen AI, pointer, tombol primer, progress |
| `accent-bright` | `#67e8f9` | hover/glow |
| `attention` | `#fff59b` (Noctalia `mPrimary`) | highlight/peringatan "lihat ini", callout |
| `success` | `#9bfece` (Noctalia `mTertiary`) | status selesai/berhasil |
| `error` | `#fd4663` (Noctalia `mError`) | error, tolak, stop |
| `overlay-dim` | `#02060c` @ 0–80% | backdrop gelap |
| `scrim` | rgba(2,6,12,0.55) | default backdrop image viewer |
| Radius | 10 (pill/kartu kecil), 14 (panel), 18 (gambar), 999 (pill) | |
| Shadow | `0 18px 48px rgba(0,0,0,0.45)` | gambar/kartu overlay |
| Font | sans sistem (Inter/Noto Sans/DejaVu Sans); mono (JetBrains/DejaVu Sans Mono) untuk label teknis | fallback aman di Qt |
| Motion | micro 120 ms · short 180–240 ms · medium 280–320 ms · draw-on 300–700 ms; `OutCubic`; spring orb/kartu; stagger 40 ms; tanpa shake/confetti | hormati `reduced_motion` (`[overlay] reduced_motion=true` → fade 80–120 ms) |
| Safe area | 5% / min 24 px dari tepi; kontrol di pojok kanan atas (× 36 px); orb di-clamp 24 px | hindari notch/panel Noctalia |
| `orb-glow` | `accent` 32–48 px blur, opacity 0.35–0.55; inner ring `#67e8f9` 1.5 px | orb, ring pulse, tether |
| `tether` | gradient `accent` 0.9 → transparent; width 2 px; glow 1.5 | orb→target/card/pointer |
| `orb-size` | idle 64 px · active 88 px · card-open 48 px · bubble 360–420 px | §4.6.1 |
| `spring` | orb `stiffness 460 / damping 0.86`; kartu `480 / 0.84`; reduced → none | §4.6.3 |

Palet Noctalia saat ini (`#070722`, `#fff59b`, `#a9aefe`, `#9bfece`, `#fd4663`) dipakai sebagai aksen perhatian & status; Xyrion tetap memakai `accent` di `config.toml` untuk identitas AI. (J8: bukan "amber #f6bb80" literal; sinkron penuh dengan tema Noctalia = opsional nanti.)

### 5.3 Spesifikasi overlay per komponen

**A. Image viewer (interactive, default untuk `image`):**
```
┌──────────────────────────────────────────────────────────────────────┐
│  backdrop #02060c 55% + vignette                       (×) 36px      │
│                                                                      │
│          ╭──────────────────────────────────────────────╮            │
│          │                                              │            │
│          │                  GAMBAR                      │            │
│          │      contain ≤ 88% layar; radius 18;          │            │
│          │      border rgba(255,255,255,.08);            │            │
│          │      shadow 0 18 48 rgba(0,0,0,.45)           │            │
│          │                                              │            │
│          ╰──────────────────────────────────────────────╯            │
│                    ╭──────────────────────────╮                      │
│                    │  Judul · caption (pill)  │                      │
│                    ╰──────────────────────────╯                      │
│        ╭──────────────────────────────────────────────╮              │
│        │  Esc tutup · scroll zoom · drag geser · 0 fit │  hint       │
│        ╰──────────────────────────────────────────────╯              │
└──────────────────────────────────────────────────────────────────────┘
```
- Ukuran: `contain` dalam area 88% lebar × 82% tinggi (sisakan caption & hint); `cover` hanya jika `fit="cover"`; `actual` 1:1 dengan pan.
- Zoom: wheel di atas gambar (1×–5×, anchor di posisi kursor), `+`/`-`/`0`, double-click reset; pan dengan drag saat zoom > fit; cursor `grab`/`grabbing` (di dalam area gambar).
- Klik di luar gambar / `Esc` / × → tutup; klik dalam gambar tidak menutup (kecuali `close_on_click_outside=false` → hanya ×/Esc).
- Hint hilang otomatis setelah 3 dtk; muncul lagi saat hover kontrol.
- Error gambar (file hilang/format): kartu error kecil `Gambar tidak bisa dimuat: <alasan>` + tombol Tutup; fallback ke `tampilkan` window bila overlay gagal total.
- Caption: judul dari `title`; `caption` opsional; auto-hide bila `title` kosong.
- `actions`: tombol pill di bawah caption (primary cyan, secondary glass, close ghost); klik → event action.

**B. Gallery / slides (interactive):**
```
│   ╭───────────────────────────────────────────────╮   │
│   │                 GAMBAR / SLIDE                │   │
│   ╰───────────────────────────────────────────────╯   │
│     ‹        ● ○ ○ ○        2 / 5        ›            │
│   [ thumb ][ thumb ][ thumb ][ thumb ]  (opsional)    │
│   [ Buka file ] [ Tandai ]                  (actions) │
```
- Navigasi: ←/→, klik panah, klik thumbnail, scroll horizontal (trackpad), counter & dots; auto-advance `interval_ms` (0 = manual); loop opsional; progress bar tipis di atas untuk slides.
- Swipe trackpad opsional (QML TouchArea/DragHandler) — kalau ribet, klik/keys dulu.
- `actions` klik → event; `role:"close"` menutup tanpa kirim.

**C. Pointer (passive):**
```
       ╭──────────────────╮
       │ Klik di sini  ▸  │   label pill (surface 92%, border, 12.5px)
       ╰────────┬─────────╯
                ╰───►  ◎    ring 48px accent 2px + glow (2 lapis) + dot 4px
                       pulsing 1.1s ×2; fade out 8 dtk (default)
```
- `style`: `ring` (default), `pulse` (ring + ripple), `arrow` (panah dari label ke titik), `spotlight` (backdrop dim 55% + lingkaran terang 140px + ring).
- `steps`: sequence; tiap langkah `duration_ms` default 3500; total auto-hide; label di atas/tengah; hindari label menutupi target (offset 16px).
- Koordinat dari `anchor.text`/`window`/`region`/`x,y`; clamp ke layar; error jelas bila anchor tidak unik (`anchor ambigu: 2 kandidat — "Unduh" di (320,640) & (900,120)`) → AI bisa pakai `x,y` atau label lebih spesifik.
- Tidak menangkap klik; pointer mouse nyata tidak digerakkan kecuali `move_cursor=true` (via `xyrion-absptr`; default false; berguna untuk "tunjukkan lalu klik" di computer_use).

**D. Highlight (passive):**
- Kotak/elips di bbox target: stroke 2px `attention` (amber) atau `accent`; fill 10%; glow tipis; label pill di atas-tengah (atau bawah bila mepet tepi); corner radius 10; animasi 160 ms; auto-fade 6 dtk; `ttl_ms` bisa diatur.
- Untuk OCR multi-baris: bungkus bbox union; `shape="ellipse"` untuk area bulat.

**E. Draw / ink / tulis di layar (passive):**
- Stroke: `points` (logis), smoothing (Catmull-Rom/Bezier), round cap, width 3–6, glow 1.5px, warna `accent`/`attention`/`#e2eefa`; draw-on 300–700 ms (path trimming); arrow opsional; `close` untuk bentuk tertutup.
- Shapes: line/arrow/rect/ellipse/underline; arrowhead segitiga; underline untuk menegaskan teks.
- `write`: teks callout di kanvas (bukan keyboard input) — font 14–18px, pill gelap/teks terang, posisi (x,y).
- Semua layer draw dalam satu scene; `ttl_ms` default 12 dtk atau sampai `clear`; fade 200 ms; tidak ada input.

**F. Teks/HUD (passive):**
- `banner`: pill atas-tengah (di bawah safe area), lebar maks 70%, teks 14–15px, ikon opsional; `ttl_ms` default 5000.
- `card`: kartu kiri-atas/kanan-atas untuk ringkasan (judul + 2–3 baris); maks 420px.
- `hud`: progress bar tipis + label (mis. "Mengunduh… 60%"), pojok bawah-tengah; `progress` 0..1; auto-update.
- `position: [x,y]` untuk teks di titik tertentu (mis. label callout).

**G. Kontrol & hint (interactive):**
- × pojok kanan atas 36px (lingkaran glass, hover accent); selalu ada di interactive.
- Hint bar bawah-tengah (pill gelap): `Esc tutup · scroll zoom · drag geser · 0 fit`; auto-hide 3 dtk, hover muncul.
- Tombol aksi: pill 36px; primary `accent` teks gelap; secondary glass border; maks 3 tombol; jarak 10px; keyboard `Enter`/`←/→` opsional.
- Indikator kecil "Overlay interaktif" (dot cyan + teks 11px) di pojok kiri atas selama 2 dtk pertama → memberi tahu user bahwa input sedang ditangkap; hilang otomatis.

**H. Mode input (matrix):**
| Aspek | passive (pointer/highlight/draw/text/hud) | interactive (image/gallery/slides/actions) |
|---|---|---|
| Klik mouse | tembus ke aplikasi bawah | diterima overlay (zoom/pan/tombol/klik luar) |
| Scroll | tembus | zoom gambar / ganti slide |
| Keyboard | tidak difokuskan | `Exclusive`: Esc, ←/→, +/-, 0, Enter |
| Layer-shell | `keyboardFocus=None`, `mask=Region{}` | `keyboardFocus=Exclusive`, `mask=null` (penuh) |
| Fokus | tidak berubah | diambil saat tampil; dikembalikan saat tutup |
| Auto-tutup | `ttl_ms` (default 6–8 dtk) / click baru | sampai user tutup / `clear` / new turn (policy) / watchdog 10 mnt |
| Panic | `xyrion stop` / hotkey / tray | sama + Esc/klik luar/× |
| Pointer kursor | tidak diubah (kecuali `move_cursor`) | default arrow; `grab` saat pan |

**I. Scene & lifecycle policy:**
- Perintah baru `show` mengganti scene lama (fade out 120 ms → fade in 180 ms); `append` menambah layer; `clear` menghapus.
- `clear_on_new_turn` (default **true** untuk layer passive; **false** untuk interactive): saat user mengirim pesan/berbicara baru, layer passive dibersihkan otomatis (agar coretan lama tidak nyangkut); gambar/galeri tetap sampai ditutup/diganti; `xyrion stop`/panic selalu clear semua.
- Watchdog: interactive auto-close 10 menit (config); passive ttl per layer; idle overlay process shutdown 5 menit setelah scene kosong.
- Saat overlay interactive tampil: wake listener **tetap** bisa memicu (assistant idle) — jika user memanggil "Hei Xyrion" saat gambar tampil, overlay tetap; perintah baru bisa `update`/`clear` atau membuka overlay baru; jika `clear_on_new_turn` true untuk passive, layer passive hilang; untuk interactive, biarkan sampai assistant mengganti/menutup (atau set `clear_on_new_turn=true` jika AI mau). Uji skenario ini.
- Screenshot/OCR: `overlay suspend <ms>` → host sembunyikan sementara & restore; dipanggil `layar` & skill screenshot/computer_use (via CLI) sebelum capture.

### 5.4 Wake UI (Settings → Voice & wake, kartu "Wake word")

**A. Model health card (menggantikan kartu metrik lama yang statis):**
```
┌─ Wake word ──────────────────────────────────────────────────────────────┐
│  [● Aktif]  Hei Xyrion · model 21 Des 05:44 · threshold 0.80            │
│  Gate: ON (fan 0.50)  ⚠ panggilan jauh/pelan bisa terlewat              │
│  ┌────────────┬────────────┬────────────┬────────────┐                  │
│  │ Dekat      │ Sedang     │ Jauh       │ False trig │                  │
│  │ 5/5 holdout│ — belum    │ — belum    │ media 0.72 │                  │
│  └────────────┴────────────┴────────────┴────────────┘                  │
│  Bank: 3 hard-neg · 1 near-miss    Sesi: 21 Des 05:44 (36/5/2)          │
│  [ Latih ulang ] [ Sesi lengkap ] [ Salah deteksi ] [ Tadi aku panggil ]│
│  ▸ Diagnostik (20 event terakhir)   ▸ Pengaturan verifikasi             │
└──────────────────────────────────────────────────────────────────────────┘
```
- Warna: `success` untuk metrik lulus, `attention` untuk peringatan (gate ON / data jauh belum ada), `error` untuk false trigger tinggi; angka monospace.
- Peringatan kontekstual: gate ON + belum ada data jauh → "Rekam klip jauh & negatif media/kipas, lalu latih ulang agar gate bisa aman dimatikan."; holdout neg dekat threshold → "Margin negatif tipis (0.50 vs 0.80)".
- Tombol "Sesi lengkap" membuka wizard; "Sesi cepat" ada di menu sekunder; "Salah deteksi"/"Tadi aku panggil" menyimpan klip dan menampilkan toast "Klip tersimpan di bank (12 dtk)"; "Diagnostik" expand tabel event.
- Toggle: "Verifikasi frasa (strict)" (default ON) + penjelasan singkat & peringatan bila off; "Sertakan bank hard-negative saat latih" (default ON); "Sertakan synthetic negatif" (default ON); "Synthetic positif" **tidak ada** (atau advanced: off, "tidak disarankan").
- Riwayat sesi: daftar sesi (tanggal, jumlah klip, recall, threshold, gate) + "Pakai model ini" (rollback ke 3 model terakhir) + "Hapus sesi" (hati-hati, konfirmasi).

**B. Recording wizard (modal penuh / panel):**
```
┌─ Latih wake word — Sesi lengkap ──────────────────────────────── [×] ─┐
│  Fase 2 dari 6 · [Dekat ✓] [Sedang ●] [Jauh ○] [Obrolan ○] [Media ○] [Kipas ○] │
│  ████████████░░░░░░░░░░░░░░ 42%                                      │
│                                                                       │
│  REKAM 7/12 — SEDANG                                                  │
│  Berdiri/duduk sekitar 1,2–1,8 m dari laptop.                        │
│  Ucapkan "Hei Xyrion" dengan jelas, volume biasa.                     │
│  (2 dtk · otomatis; jeda 0,9 dtk)                                     │
│                                                                       │
│  [ Jeda ]   [ Batal ]                                                 │
└───────────────────────────────────────────────────────────────────────┘
```
- Fase: `Dekat 16×` → `Sedang 12×` → `Jauh 12×` → `Obrolan 20–30 dtk` → `Media (putar YouTube/lofi) 20–30 dtk` → `Kipas/ruangan 20–30 dtk` → `Training & evaluasi`.
- Untuk fase negatif media/obrolan: UI menampilkan instruksi + timer 5 dtk per klip; user bisa menekan "Lewati fase ini" (tidak disarankan; model card menandai "tanpa media negatif → false trigger test belum lengkap"); ambient wajib untuk gate.
- Setelah rekam: layar "Ringkasan data" (jumlah klip per kelas, durasi total, cek hening) → "Mulai latih" → progress bar training (tahap: ekstraksi fitur → synthetic negatif → fitting → evaluasi → gate) → "Hasil" (angka + badge Lulus/Perlu data lagi; tombol "Uji sekarang" / "Salah deteksi").
- Instruksi memakai backend message (ID) + fallback i18n EN; tombol & status i18n.
- Aksesibilitas: tombol ≥ 36px; fokus keyboard; Esc menutup wizard (konfirmasi bila sedang merekam); teks kontras.

**C. Umpan balik wake di luar Settings:**
- **Activity** (existing): entri "Wake: diterima (skor 0.96, gate bypass, verifikasi ✓)" / "Wake: salah deteksi diabaikan (klip disimpan)" / "Wake dijeda 60 dtk" / "Near-miss disimpan".
- **Inbox**: ringkasan false trigger yang diabaikan (maks 1 entri / 5 menit, tidak spam); near-miss tersimpan.
- **Tray (Q5):** menu: `Salam (Mulai dengar)`, `Salah deteksi — simpan klip`, `Tadi aku panggil — simpan klip`, `Lanjutkan wake` (saat dijeda), `Tutup overlay`, `Jeda wake 1 jam`, `Keluar`; tooltip status (Idle/Listening/Thinking/Speaking/Wake dijeda/Overlay aktif).
- **Hotkey niri (usulan, ditambahkan ke `~/.config/niri/cfg/keybinds.kdl` atau file include lokal):**
  - `Mod+Shift+O` → `xyrion overlay clear` (tutup overlay)
  - `Mod+Shift+W` → `xyrion wake wrong`
  - `Mod+Shift+M` → `xyrion wake miss`
  - `Mod+Shift+X` → `xyrion stop` (panic: stop TTS + cancel + clear overlay)
  - `Mod+Shift+Space` → `xyrion trigger` (sudah ada; bind bila belum) — untuk fallback bicara saat ramai.
- **Toast/window**: `xyrion wake wrong/miss` → `notify-send` ringan "Klip tersimpan ke bank negatif"; tidak perlu overlay v1.
- **Status bar Noctalia** (nanti/fase 2): ikon kecil wake/overlay; J1.

### 5.5 CLI, error & copy
- CLI baru: `xyrion overlay <image|gallery|pointer|highlight|draw|text|hud|show|clear|status|suspend>`; `xyrion wake <wrong|miss|log|test|status>`; `xyrion doctor [--json]`; `xyrion backup [now|list]`; `xyrion restore <tanggal>`.
- Pesan error overlay: jelas & actionable (`overlay tidak tersedia: proses Quickshell gagal start (…); gambar ditampilkan di jendela sebagai gantinya`). Wake: `Verifikasi frasa gagal — klip disimpan ke bank negatif. Kalau tadi memang memanggil, tekan Mod+Shift+M atau jalankan 'xyrion wake miss'.`
- Copy ID singkat, tidak menyalahkan user; hindari istilah teknis di UI utama (detail di expandable).
- Error/empty states: mic tidak ada; model belum ada; sesi batal; overlay mati; gambar hilang; OCR tidak menemukan teks; anchor ambigu; disk hampir penuh; backup gagal; restore butuh app ditutup.

### 5.6 Aksesibilitas & motion
- Kontras teks utama ≥ 7:1 di atas surface; teks sekunder ≥ 4.5:1; jangan hanya mengandalkan warna (ikon/label).
- Target klik ≥ 36×36 px; navigasi keyboard penuh di overlay interactive & wizard; fokus terlihat.
- `overlay reduced_motion`: matikan draw-on/pulse/scale/trail/shake (fade 80–120 ms); orb tetap muncul/hilang & berfungsi; dihormati di QML (`Motion.qml`) dan animasi egui ringan.
- Hindari autoplay suara; overlay/orb tidak mengeluarkan bunyi (kecuali fitur suara lain yang memang diminta).
- Orb & bubble: hit area orb ≥ 56×56 px (ukuran orb + 8 px), tombol bubble ≥ 36 px; fokus keyboard terlihat; Esc selalu menutup bubble/menu/kartu.
- Teks status orb singkat (≤ 24 karakter) + ikon state; jangan mengandalkan warna orb saja untuk status.

### 5.7 Orb overlay, kursor AI & animasi — spesifikasi UI/design

#### 5.7.1 Orb & status
```
        ╭──────────────────╮
        │ ● Mendengarkan…  │   label pill (surface 90%, border, 12px)
        ╰──────────────────╯
                 ◎              orb 88px (listening): ring keluar, glow accent
        (idle: bob ±3px; thinking: ring orbit; speaking: pulse; acting: condong + trail)
```
- **Ukuran & posisi:** hidden → tidak ada; arriving/idle 64 px; listening/thinking/speaking/awaiting 88 px; acting 72–88 px; saat kartu terbuka 48 px di pojok kartu/posisi terakhir. Posisi di-clamp 24 px safe area; default kanan-bawah (x = W−24−64, y = H−24−64); drag bebas; posisi disimpan saat lepas; `xyrion orb reset`.
- **Label status:** pill di dekat orb (atas-tengah/kanan, flip bila mepet tepi), teks: "Mendengarkan…", "Mikir…", "Mengerjakan…", "Ngobrol…", "Butuh jawabanmu", "Error"; auto-hide saat idle setelah 2 dtk; tidak menutupi input.
- **Glow/ring:** mengikuti token `accent`/`accent-bright`; state error pakai `error`; awaiting pakai `attention`; satu orb saja (tidak ada orb ganda); z tertinggi di overlay.
- **Preheat:** proses overlay sudah hidup saat app start (mode orb) → summon < 120 ms.

#### 5.7.2 Bubble input mini (klik kiri orb)
```
            ╭──────────────────────────────────────────────╮
            │  Tanya Xyrion…                     (auto-grow)│   ← TextEdit 1–4 baris
            │  [🎙 Mic] [Kirim]            [Buka dashboard] │   ← tombol 36px
            ╰──────────────────────────────────────────────╯
                 (anchor dekat orb; clamp layar; flip atas/bawah)
```
- Lebar 360–420 px; padding 12; radius 14; `surface` 94% + border + shadow; muncul 140–180 ms scale 0.96→1 + fade; posisi di dekat orb (kanan/kiri/atas/bawah sesuai ruang), tidak keluar layar.
- Input: Enter kirim, Shift+Enter baris baru, Esc tutup; placeholder "Tanya Xyrion…" / "Tanya atau perintah…"; tombol Mic = toggle listening (state teks berubah "Stop"/"Bicara"); Kirim disabled bila kosong; "Buka dashboard" = buka jendela dashboard (chat penuh).
- Fokus keyboard: hanya saat bubble terbuka (`keyboardFocus = OnDemand/Exclusive` pada panel; mask = orb + bubble); klik luar/Esc menutup & mengembalikan fokus; setelah kirim bubble tetap terbuka? → **rekomendasi:** bubble menutup setelah kirim (turn berjalan; orb pindah ke state thinking/speaking) — pesan muncul di chat/dashboard; `xyrion ask` juga memicu orb.
- Saat Mic ditekan dari bubble: bubble tetap terbuka menampilkan "Mendengarkan…" + Stop; hasil STT dikirim seperti biasa; Esc/Stop menutup.
- Error kirim (app tidak merespons): teks kecil "Gagal mengirim — coba lagi" di bubble; tombol tetap aktif.
- Saat overlay kartu interaktif terbuka, bubble muncul di atas kartu (z tertinggi) agar tetap bisa bertanya lanjutan.

#### 5.7.3 Menu klik kanan & hover
```
┌──────────────────────────┐
│ 🎯 Salah deteksi         │  → xyrion wake wrong (simpan klip)
│ 🙋 Tadi aku panggil      │  → xyrion wake miss (simpan near-miss)
│ ──────────────────────── │
│ 📌 Pin orb               │  → toggle pin (auto-hide off)
│ 🪟 Buka dashboard        │
│ ✖ Tutup overlay          │  → clear scene + hide orb
│ ⏻ Keluar                 │  → quit app (konfirmasi?)
└──────────────────────────┘
```
- Menu: `surface` 94%, radius 12, border, shadow; item 32–36 px; ikon opsional; keyboard ↑/↓/Enter/Esc; klik luar tutup; posisi di dekat orb (flip).
- Hover orb 400 ms → tooltip kecil: status + "Klik: tanya/bicara · Kanan: menu · Drag: pindah".
- Double-click orb → buka dashboard (jendela `full`); single click menunggu ~220 ms untuk membedakan drag/double-click (atau drag threshold 6 px).
- Drag: orb mengikuti pointer dengan spring ringan; kursor `grabbing`; lepas simpan posisi; jika di-drag saat bubble/menu terbuka → tutup dulu.

#### 5.7.4 Kursor AI & animasi (ringkas; detail §4.6.3)
```
   orb  ──╮
          ╰──────────────►  ◎  target (ring pulse)
   (tether bezier 2px gradient, draw-on 180ms; trail 6 titik memudar)
```
```
   Card pull:
   P0 ● ──►  A ● ──►  ╭────────────────╮
                      │  KARTU GAMBAR  │   orb di pojok kartu (48px)
                      ╰────────────────╯
```
- **Style:** calm holographic — gerakan sedikit, jelas tujuannya; tidak ada confetti, particle random, shake keras; orbit/ring tipis; glow accent; amber untuk perhatian; pink untuk error.
- **Durasi:** summon 240–300 ms; state 180–240 ms; orb glide 240–320 ms; card pull total ~420–520 ms (konten terlihat ≤ 120 ms); draw-on 300–700 ms; fade 120–180 ms; reduced motion 80–120 ms.
- **Trail/tether:** trail hanya saat orb bergerak cepat/jauh (6 titik, 240 ms); tether draw-on 180 ms + 2 pulse; mati saat reduced motion.
- **Tidak beranimasi saat:** overlay hidden; screenshot/OCR (`suspend`); user mengetik di bubble; `reduced_motion`; baterai sangat rendah (opsional: kurangi idle bob).
- **Animasi egui (in-app):** hanya polish ringan — panel/tab fade+slide 120–180 ms, pesan baru fade 160 ms, toast slide 160 ms, modal backdrop fade 140 ms; tidak menambah dependency animasi besar; hormati reduced motion.
- **Copy ID:** "Mendengarkan…", "Mikir…", "Mengerjakan…", "Ngobrol…", "Butuh jawabanmu", "Salah deteksi", "Tadi aku panggil", "Pin orb", "Buka dashboard", "Tutup overlay", "Kurangi animasi", "Orb selalu terlihat". Kunci i18n EN tetap ditambahkan.

#### 5.7.5 Edge case & fallback UX
- **Overlay gagal start / crash:** orb tidak muncul; fallback **compact 420×420** muncul otomatis (tidak ada pesan error keras; catat Activity "Overlay tidak tersedia — memakai compact"); setelah overlay pulih, orb kembali & compact disembunyikan.
- **Wake saat bubble/kartu terbuka:** orb tetap; state berubah; bubble tetap (atau menutup bila turn baru dimulai — `clear_on_new_turn`); tidak ada dua orb.
- **User menggerakkan mouse saat orb acting:** orb berhenti mengejar, tether memudar, orb kembali ke posisi idle/pin; pointer nyata tidak dilawan.
- **Kartu interaktif + TTS:** TTS tetap jalan; orb pulse; status label tidak menutupi caption kartu.
- **Lockscreen / idle lama:** orb & overlay disembunyikan/ditutup; watchdog; `xyrion stop`/hotkey panic selalu bekerja.
- **Baterai/CPU:** hidden → animasi & timer orb berhenti; idle loop dibatasi 30 fps; saat speaking/acting 60 fps; overlay process shutdown setelah 5 mnt tanpa scene & orb hidden (kecuali mode orb prewarm; bisa dimatikan di config).
- **Multi-monitor (nanti):** orb pindah output mengikuti layar fokus; posisi per-output disimpan.

---

## 6. Quick wins pendukung (Q)

| ID | Item | Isi | Estimasi | Alasan |
|---|---|---|---|---|
| Q1 | **`layar` native** (sebagian E5/E6) | Tool native: `info`, `windows`, `screenshot`, `ocr`, `find`; koordinat logis; hide/restore overlay; cache screenshot; `ocr` tesseract `eng` (+ `ind` bila ada); tes | M (0,5 hari) | Prasyarat overlay pointer/highlight & prompt "tunjuk ini"; menggantikan ketergantungan skill `computer_use` untuk baca layar |
| Q2 | **`xyrion doctor`** (H10/K2/K4) | Cek: config valid; socket app; mic (rekam 0,3 dtk, RMS); speaker/piper; whisper model; wake model/helper/gate; overlay QML/`qs`/socket & mode orb (state/posisi/reduced motion); niri socket; ydotool/absptr; `playerctl` (opsional); disk (<15 GB warning); battery; versi; exit code; `--json`; saran perbaikan | M (0,5 hari) | Satu perintah untuk diagnosis cepat; melengkapi `selftest` |
| Q3 | **Redaksi rahasia** (H3/D8) | Filter sebelum tulis `logs/tool-errors.log` & Activity: `token|key|password|secret|Bearer|api[_-]?key` + pola `sk-…`, `ghp_…`, `xoxb-…`, `AKIA…`; redaksi argumen bash/file/URL; tes dengan token palsu; **tidak** mengubah data DB | S–M (0,5 hari) | `tool-errors.log` pernah mencatat command lengkap berisi kunci; risiko nyata |
| Q4 | **Backup harian + restore** (H4/H5/D11) | Backup ke `/mnt/xiryuudrive/xyrion-backup/YYYYMMDD-HHMMSS/`: DB (sqlite `.backup` online), config, skills, wake model+metrics, facts/notes (dalam DB), manifest + sha256; rotasi 14 hari; **tanpa** rekaman wake default (`--with-recordings` opsional); `xyrion backup now/list`, `xyrion restore <tanggal>` (konfirmasi, backup pre-restore, app harus berhenti/restart); systemd timer harian atau cek saat app start (>24 jam); tes restore ke temp dir | M (0,5–1 hari) | Root 92%; backup di `/mnt` 529 GB; rollback model/config |
| Q5 | **Disk guard** (K3) | `xyrion doctor --disk`: laporan pemakaian (`/`, `~/.cache/xyrion`, `~/.local/share/xyrion/{screenshots,backups,wake-training}`, `target/` repo, `/tmp/xyrion-*`); `--clean` hanya cache aman (tts/web/overlay >7 hari, screenshot xyrion >30 hari, temp), dry-run default; **tidak** menyentuh `~/Pictures`, DB, model, wake-training, skills; peringatan < 15 GB; sarankan `cargo clean`/pindah `target` ke `/mnt` | M (0,5 hari) | Root 19 GB tersisa; cegah disk penuh |
| Q6 | **Hotkey/tray/panic** (C13/H6/J1/B6) | `xyrion stop` juga clear overlay + cancel + stop TTS; tray menu baru (Salam, Salah deteksi, Tadi aku panggil, Lanjutkan wake, Tampilkan/Sembunyikan orb, Pin orb, Tutup overlay, Jeda wake 1 jam, Keluar); tooltip status; hotkey niri di atas + `Mod+Shift+Space` (trigger/orb); `xyrion wake pause/resume`; `xyrion orb show/hide/pin`; Activity log | S–M (0,5 hari) | Kontrol cepat saat overlay/wake bermasalah; panic selalu tersedia |
| Q7 | **Akses diri: Inbox native + CLI** (baru, temuan §2.4) | Tool `inbox(action=list|mark_read|mark_all_read|clear, id?)` di worker → `db.*` + `refresh_inbox()` (UI langsung update tanpa restart); `inbox_block` menyertakan `#id`; `xyrion inbox list|read <id>|read-all|clear` via IPC; prompt rule: dilarang `sqlite3`/`bash` untuk state app; tes unread 0 tanpa restart; opsional refresh periodik saat idle; self-MCP `xyrion mcp-serve` → backlog | S–M (0,5–1 hari) | Menutup celah nyata: "mark inbox as read" jadi 1 tool call cepat, UI sinkron, tanpa thinking/approval DB; pola yang sama untuk state lain (jobs/memory/overlay sudah punya tool) |

**Catatan:** Q1 (`layar`) juga dihitung sebagai bagian dari dependensi O (O1); Q4 backup menyertakan model wake agar rollback mudah; Q3 redaksi wajib sebelum fitur baru menambah log.

---

## 7. Backlog fase 2/3 & daftar "tidak dikerjakan"

### 7.1 Backlog fase 2 (valid, tapi tidak di gelombang 1 — urutan indikatif)
1. **Barge-in otomatis + VAD + audio ducking** (A2/A3/A4/A8): barge-in **manual** sudah ada (`audio.barge_in`, `xyrion trigger`/`ask` saat TTS); yang ditambahkan: deteksi suara otomatis saat Xyrion ngomong (VAD ringan), volume lofi turun saat ngomong (ducking), echo cancellation bila perlu. *Butuh VAD yang juga dipakai wake; kerjakan setelah wake stabil.*
2. **Watcher eLearning/RAISING berbasis diff + event trigger** (C2/C3/M4): job rutin → snapshot hash → notif hanya jika ada perubahan; event trigger file/app/jaringan. *Nilai tinggi untuk kuliah; menyusul setelah W/O.*
3. **MPRIS/`playerctl` + volume per-app** (E2/E3): `sudo pacman -S playerctl` (atau `paru -S playerctl`), `app_kontrol` sudah siap; volume per-app untuk lofi 70%.
4. **Mode belajar** (M1): Pomodoro 25/5 + lofi 70% + DND + catat sesi; bisa memakai skill yang ada + job.
5. **Memory semantic search** (D1/I8/D7): embedding model kecil di `/mnt/xiryuudrive/models` (bukan `/`), cosine top-k, hybrid FTS; D2/D4/D5.
6. **Briefing pagi/malam & matriks deadline** (C7/C8/C9), **absensi guard** (M5), **asisten tugas** (M3).
7. **Indikator Noctalia + sinkron tema** (J1/J8): orb overlay sudah jadi indikator status utama (O11); indikator di bar Noctalia & sinkron palet penuh nanti.
8. **Systemd autostart** (E13/N2) + `xyrion doctor` health job (K2); native niri IPC penuh (E1); chat search/pin/export (J3); caption TTS/transkrip live di orb (J5); launcher overlay besar (J2); PTT hotkey (A12); partial transcript (A11); multi-frasa wake (A1, evaluasi data); speaker ID opsional (A5) **hanya jika** YouTube/other voice masih lolos setelah hard-neg; audit log (H2); budget alert (H8); RAG materi (F5); `xyrion transcribe` (I7).
9. **Orb & overlay lanjutan:** multi-output orb/overlay; orb mengikuti semua aksi `computer_use` (bukan hanya overlay/`orb act`); whiteboard interaktif (user menggambar di overlay); skin/preset orb tambahan; caption TTS & transkrip live; `tampilkan` markdown/tabel ringkas sebagai kartu overlay (butuh renderer; opsional).

### 7.2 Tidak dikerjakan (sengaja dilepas)
- **Target publik:** Windows/macOS, packaging `.deb`/AppImage/PKGBUILD/`.desktop` (rilis tetap via CI/nightly untuk laptop ini; `install.sh` dipertahankan), onboarding umum, ekspansi dwibahasa (EN yang ada dibiarkan; tidak ada fitur baru khusus EN), skill import/export/share, sinkron antar perangkat.
- **Integrasi tidak terpakai:** Discord (L1), notif ponsel/Telegram/ntfy (L2), email IMAP (L3), Google Calendar (C12/L4), YouTube Music/Spotify API (L5 — cukup browser/computer_use + MPRIS nanti), GitHub notif (L6), MQTT/HA (L7), Drive sync (N3), akses ponsel/Tailscale (N4).
- **Berat/tidak perlu untuk laptop ini:** LLM lokal (I2), embedding di gelombang 1, SQLCipher (H7), knowledge graph (D10), vault markdown (F3), index file lokal (F2, `fd`/`rg` cukup), bwrap sandbox per skill (G2), per-skill permission (G1), secrets vault (G8), plugin Go (N8 — repo Rust), audit E2E CI besar (N6 — tes regresi + test baru tetap).
- **Low-value/fitur yang sudah tercakup:** ICS export (C11), ETA berangkat (C6), email/calendar, wallpaper rotasi (M10), backup save game (M9), KRS planner (M6), reading list (M7), TTS sink/cache/history (B4/B5/B7), brightness/night light (E4), wtype fallback (E7), clipboard history (E8), WiFi/BT/power toggle (E10), battery guard (E11), notification center (E12), crash recovery job (K5), weekly report (K7), cheatsheet (J7), mode fokus (J10), persona (I6), fail-fast offline (H9), TTL memori (D9), attachment file ke memori (D6), playlist lofi by waktu (M2), salat reminder (M11 — skill `waktu_salat` + job manual sudah bisa), game launcher (M8 — `heroic_launch` ada; Steam nanti), pengingat/absensi manual (skill+job sudah ada), dll.
- **Yang tidak dihapus:** i18n EN, CI/nightly, auto-update, installer, permission/approval, fitur publik yang sudah ada — dibiarkan selama tidak mengganggu (pragmatis).

---

## 8. Roadmap gelombang 1, milestone & acceptance

### 8.1 Urutan eksekusi (estimasi 9–12 hari kerja fokus + waktu user)
| Hari | Fokus | Deliverable |
|---|---|---|
| **H1** | **Fase 0** — baseline & de-risk | O0 spike overlay di niri (passive/interactive, **uji sekilas port shader orb + `move-floating-window`**, screenshot bukti); Q1 `layar` native; baseline wake 05:44: 10 mnt YouTube + 10 mnt obrolan + 20 dekat + 20 jauh (catat skor/gate/miss via debug log); backup & evidence dir |
| **H2–H3** | **W1–W4** | Ring buffer + protokol helper + auto-save hard-neg; trainer v2 (kelas, synthetic neg, hard-neg, gate policy, eval); `wake_eval.py`; verifikasi 2 tahap (strict/lenient); CLI `xyrion wake wrong/miss/log/test`; tes Rust/Python |
| **H4** | **W7–W8** (UI) | Wizard 6 fase + health card + bank manager + diagnostik + i18n + tes |
| **H4–H7** (paralel/bergantian) | **O2–O8, O11–O13** | Host overlay + IPC + lifecycle; **orb overlay + state + fallback (O11)**; **kursor AI/tether/animasi (O12)**; image viewer; gallery/actions; pointer/highlight/anchor; draw/text/hud; **card pull & transisi (O13)**; tool `overlay` + routing `tampilkan` + prompt + permission + Activity |
| **H7–H8** | **Q2–Q7** | Doctor, redaksi, backup/restore, disk guard, tray/hotkey/panic + orb menu, **tool Inbox + CLI + prompt rule**; update README/architecture/selftest; `cargo test --all-targets`; CI |
| **H8–H9** | **Uji lapangan & rilis** | User: sesi rekam lengkap (1–2×) + uji lapangan 2 sesi (target §3.9) + uji overlay/orb/animasi nyata dengan LLM; perbaiki temuan; rilis **v0.10.0** (nightly.35+); evidence & plan update |

> Jika waktu mepet: urutan prioritas = **W1–W4 + O0–O3 + O11 + O7** dulu (wake bisa dipakai, orb overlay + gambar/pointer jalan), lalu O12–O13, O4–O6 & Q. Tidak ada gunanya menambah fitur sebelum W lulus uji lapangan.

### 8.2 Milestone & definition of done
| Milestone | Selesai bila |
|---|---|
| M0 Baseline & spike | O0 terbukti di niri (screenshot passive click-through & interactive Esc); uji sekilas port shader orb (`reactor`→QML) & `move-floating-window`; baseline wake tercatat; `layar` jalan; keputusan port orb/fallback |
| M1 Wake data & evaluasi | Trainer v2 + eval melaporkan per kelas & hard-neg/media/fan; sesi 36 lama & sesi baru bisa dilatih; synthetic negatif jalan; gate policy ditulis |
| M2 Wake runtime | Ring buffer + verifikasi 2 tahap + auto-save hard-neg + CLI aksi + log; test strict/lenient; tidak ada chat/TTS untuk false trigger |
| M3 Wake UI | Wizard 6 fase, health card, bank manager, diagnostik, tombol aksi; tes i18n hijau |
| M4 Overlay host, viewer & orb | `xyrion overlay image` tampil interaktif di niri; **mode orb: summon/hide/state/bubble/menu/drag, fallback compact, `window_mode="orb"` tidak membuka jendela compact**; zoom/pan/close; crash recovery; `tampilkan` gambar → overlay |
| M5 Overlay lengkap + kursor AI | Gallery/slides/actions, pointer/highlight/anchor OCR, draw/text/HUD, tool `overlay` + prompt; **orb kursor/tether/absptr, card pull, animasi state, reduced motion**; `tampilkan` docs tetap window; QA matrix (termasuk orb) lulus |
| M6 Quick wins | `xyrion doctor`, redaksi, backup/restore teruji, disk guard, hotkey/tray/panic, **tool `inbox` + CLI `xyrion inbox` (mark read → UI langsung sinkron)**; `xyrion selftest` diperluas; `cargo test` hijau |
| M7 Uji lapangan & rilis | Target §3.9 lulus 2 sesi; overlay QA lulus; build/CI/install nightly.35; DB/model/recording aman; plan & evidence diperbarui; user konfirmasi |

### 8.3 Acceptance ringkas (gelombang 1)
- **Wake:** 0 perintah diterima dari 15 mnt YouTube/lofi + 10 mnt obrolan; ≥ 85% panggilan jauh (20×) & ≥ 95% dekat diterima; 0 deteksi fan; semua false trigger tersimpan & di-drop; latensi verifikasi ≤ 1,5 dtk; rollback model berfungsi.
- **Overlay:** gambar tanpa title bar < 700 ms (pertama) / < 150 ms (berikutnya); Esc/klik luar/×/panic menutup & fokus kembali; passive benar-benar click-through; gallery/zoom/pan/tombol berfungsi; `tampilkan` routing benar (gambar→overlay, dokumen→window, fallback); crash tidak mematikan app; screenshot tidak menangkap overlay.
- **Orb & animasi:** wake/hotkey/tray memunculkan orb (bukan jendela compact) < 300 ms; state orb sinkron dengan `AssistantState`; klik orb → bubble input fokus & kirim; drag/posisi tersimpan; klik kanan/double-click berfungsi; klik di luar area orb+bubble tembus; orb kursor + tether + card pull halus (30–60 fps, tanpa nge-lag); `reduced_motion` mematikan spring/trail; overlay mati → fallback compact (tidak dua-duanya); `window_mode="orb"` tidak membuat jendela compact saat startup; screenshot/OCR menyembunyikan orb.
- **Q:** doctor mendeteksi masalah umum (+ menampilkan `reasoning_effort` aktif); token di log teredaksi; backup → restore teruji di temp dir; disk guard hanya menghapus cache; hotkey/tray berfungsi; **tool `inbox` menandai dibaca → `SharedState.inbox`/UI unread 0 tanpa restart; AI tidak memakai `sqlite3` untuk state app** (tes prompt/skenario).
- **Regresi:** `cargo fmt --all -- --check`, `cargo test --all-targets` (jumlah tes lama + baru, 0 gagal), `xyrion selftest`; CI success; rilis nightly.35 terpasang; DB/model lama utuh; backup `.bak`.

### 8.4 Rollback & data safety
- Sebelum retrain: backup model lama (`models/wake-custom.bak-<ts>`) & sesi tidak dihapus; UI "Pakai model ini" untuk 3 model terakhir; `--synthetic-neg off` & `--eval-only` untuk eksperimen tanpa menyentuh model aktif? (trainer menulis ke out-dir; UI baru menyimpan setelah lulus).
- Sebelum overlay: `tampilkan` tetap jalan; feature flag `[overlay] enabled=false` → semua gambar kembali ke jendela; QML di `tools/overlay` bisa dihapus & di-materialize ulang.
- Sebelum orb/animasi: `window_mode="compact"` (jendela 420×420) tetap berfungsi sebagai fallback; `[overlay] orb_enabled=false` → mode orb jatuh ke compact; `reduced_motion=true` mematikan animasi berat; posisi orb di `overlay/orb.json` bisa dihapus (`xyrion orb reset`); tidak ada perubahan DB untuk orb/animasi.
- Sebelum Q3 restore: backup pre-restore otomatis; restore ke temp dir untuk uji; app dihentikan saat restore; checksum manifest.
- DB: tidak ada migrasi skema untuk W/O/Q (semua file/JSONL) kecuali bila perlu; jika ada kolom baru → migrasi idempoten + backup.

### 8.5 Evidence & dokumentasi
- Evidence dir: `/tmp/xyrion-v010-shots/` (screenshot overlay, tabel eval wake, log lapangan, video/screen recording opsional, DB snapshot, CI log, checksum).
- `README.md` + `docs/architecture.md`: update wake 2.0 (data, verifikasi, gate, privasi), overlay (arsitektur, protokol, routing, QA), quick wins, test count, changelog; `plan.md` status diupdate.
- Hindsight `sync_retain` ringkasan rilis.

---

## 9. Audit v1 (133 item) — rekomendasi keputusan

> Default: ikuti kolom **Keputusan**. Kamu bisa override ID mana pun. **Peta** menunjukkan ke mana item pergi di plan v2.

### 9.1 A. Telinga & wake word
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| A1 | Multi-frasa wake | ⏭️ NANTI | Evaluasi setelah data 3 jarak; multi-frasa bisa menaikkan FP; single phrase dulu | Fase 2 / W |
| A2 | Barge-in | 🔁 ADAPTASI | **Manual sudah ada**: `audio.barge_in=true`, `xyrion trigger`/`ask` saat TTS memotong ucapan (`pump_control`); yang belum: barge-in otomatis via VAD saat TTS + echo | Fase 2 |
| A3 | VAD ringan | 🔁 ADAPTASI | Ring-buffer + energy/high-conf gate di W; VAD penuh untuk barge-in | W / Fase 2 |
| A4 | Audio ducking | ⏭️ NANTI | Bareng barge-in | Fase 2 |
| A5 | Speaker ID | ⏭️ NANTI | Opsional; +model/CPU; coba hard-neg + synthetic neg dulu | Fase 2/3 |
| A6 | Hot-reload wake model | ♻️ SUDAH ADA | `wake_loop` pantau mtime model → respawn helper; retry 30 dtk | — |
| A7 | Hard-negative mining | ✅ KERJAKAN | Auto-save false trigger + "Salah deteksi" + bank hard-neg; bukan retrain mingguan | W1/W5 |
| A8 | Echo cancellation | ⏭️ NANTI | Wake pause saat TTS; perlu saat barge-in | Fase 2 |
| A9 | Ganti mic dinamis | ❌ TIDAK | Mic laptop tetap; reload config/restart cukup | — |
| A10 | Beep/state feedback | ⏭️ NANTI | Status via tray/Activity/overlay nanti; beep opsional | Fase 2 |
| A11 | Partial transcript | ⏭️ NANTI | Tidak di gelombang 1 | Fase 2 |
| A12 | Push-to-talk hotkey | ⏭️ NANTI | Fallback berguna saat ramai; `xyrion trigger` sudah ada; PTT nanti | Fase 2 |

### 9.2 B. Suara (TTS) & kontrol audio
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| B1 | Registry suara TTS | ⏭️ NANTI | Pilih voice via config/settings; map konteks nanti | Fase 2 |
| B2 | Streaming TTS | ⏭️ NANTI | Belum perlu; TTS sekarang cukup | Fase 2 |
| B3 | Profil kecepatan/mood | ⏭️ NANTI | Low value dulu | Fase 2 |
| B4 | TTS ke sink tertentu | ❌ TIDAK | Satu laptop/satu sink | — |
| B5 | Cache TTS | ❌ TIDAK | Hemat kecil, jarang berulang | — |
| B6 | Global stop TTS | ♻️ SUDAH ADA | `xyrion stop`; hotkey/overlay clear ditambah di Q6 | Q6 |
| B7 | Riwayat ucapan | ❌ TIDAK | Activity sudah ada; replay chat cukup | — |

### 9.3 C. Kalender, jadwal, proaktivitas
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| C1 | Chain job | ⏭️ NANTI | Job 0 aktif; butuh event/chain nanti | Fase 2 |
| C2 | Event trigger | ⏭️ NANTI | Prasyarat watcher; fase 2 | Fase 2 |
| C3 | Watcher eLearning diff | ⏭️ NANTI | Kandidat kuat fase 2 (M4) | Fase 2 |
| C4 | Reminder dari RAISING | ⏭️ NANTI | Skill ada; job manual bisa; auto sync nanti | Fase 2 |
| C5 | Kalender libur | ⏭️ NANTI | Low | Fase 3 |
| C6 | Reminder berangkat | ❌ TIDAK | ETA/lokasi overkill | — |
| C7 | Morning/nightly briefing | ⏭️ NANTI | Murah, berguna; fase 2 | Fase 2 |
| C8 | Matriks deadline | ⏭️ NANTI | Fase 2 | Fase 2 |
| C9 | DND & smart hold | ⏭️ NANTI | Bareng proaktivitas fase 2 | Fase 2 |
| C10 | Snooze & riwayat job | ♻️ SUDAH ADA | Jobs panel: run/pause/snooze/edit/delete + `job_runs` | — |
| C11 | Export ICS | ❌ TIDAK | Tidak perlu | — |
| C12 | Google Calendar sync | ❌ TIDAK | Personal; kalender kampus manual | — |
| C13 | Kill-switch proaktif | 🔁 ADAPTASI | `xyrion stop` + clear overlay + opsional pause wake/jobs (Q6) | Q6 |

### 9.4 D. Memori & pengetahuan
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| D1 | Pencarian semantik | ⏭️ NANTI | Embedding di `/mnt`; fase 2/3 | Fase 2/3 |
| D2 | Metadata memori | ⏭️ NANTI | Fase 2 | Fase 2 |
| D3 | UI review memori | ♻️ SUDAH ADA | Memory panel (fakta, quick notes, usage, tambah/lupa) | — |
| D4 | Konsolidasi/dedupe | ⏭️ NANTI | Fase 2/3 | Fase 2 |
| D5 | Memori episodik | ⏭️ NANTI | Fase 2 | Fase 2 |
| D6 | Attachment file ke memori | ❌ TIDAK | `baca_file` + `ingat` manual cukup | — |
| D7 | Hybrid retrieval | ⏭️ NANTI | Ikut D1 | Fase 3 |
| D8 | Redaksi PII | 🔁 ADAPTASI | Redaksi rahasia log/Activity di Q3; filter `ingat` opsional | Q3 |
| D9 | TTL memori | ❌ TIDAK | Personal, 64 fakta; manual cukup | — |
| D10 | Graf pengetahuan | ❌ TIDAK | Overkill | — |
| D11 | Export/backup memori | 🔁 ADAPTASI | Masuk Q4 backup harian; export markdown opsional | Q4 |

### 9.5 E. Tangan: niri, media, sistem
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| E1 | Niri IPC native | 🔁 ADAPTASI | `layar` + overlay CLI dulu; wrapper niri penuh nanti | Q1 / Fase 2 |
| E2 | MPRIS/playerctl | ⏭️ NANTI | Tinggal install + `app_kontrol` siap; fase 2 | Fase 2 |
| E3 | Volume per-app | ⏭️ NANTI | Bareng ducking | Fase 2 |
| E4 | Brightness/night light | ❌ TIDAK | Tidak perlu | — |
| E5 | Screenshot/OCR native | ✅ KERJAKAN | Q1 `layar` (screenshot, windows, OCR, find, logical coords) | Q1/O |
| E6 | Klik berbasis teks | 🔁 ADAPTASI | Anchor OCR → pointer/highlight overlay; klik tetap via computer_use/absptr | Q1/O5 |
| E7 | Typing fallback wtype | ❌ TIDAK | ydotool/absptr stabil; wtype tidak terpasang | — |
| E8 | Clipboard history | ❌ TIDAK | Privasi; low value | — |
| E9 | App lifecycle focus/close | ⏭️ NANTI | `open_app` ada; focus/close via computer_use/niri nanti | Fase 2 |
| E10 | WiFi/BT/power toggle | ❌ TIDAK | GUI OS cukup | — |
| E11 | Battery guard | ❌ TIDAK | Notifikasi baterai OS cukup | — |
| E12 | Pusat notifikasi | ❌ TIDAK | Noctalia sudah menangani | — |
| E13 | Autostart systemd | ⏭️ NANTI | Fase 2 (setelah stabil) | Fase 2 |

### 9.6 F. Pencarian & dokumen
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| F1 | Unified search | ⏭️ NANTI | Fase 2/3 | Fase 2 |
| F2 | Index file lokal | ❌ TIDAK | `fd`/`rg` sudah cepat | — |
| F3 | Vault markdown | ❌ TIDAK | Catatan SQLite cukup | — |
| F4 | Cache web markdown | ❌ TIDAK | `web_fetch` cukup; cache kecil | — |
| F5 | RAG materi kuliah | ⏭️ NANTI | Butuh embedding; taruh model di `/mnt`; fase 3 | Fase 3 |
| F6 | Atribusi sumber | ⏭️ NANTI | Fase 2/3 | Fase 2 |

### 9.7 G. Skill engine
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| G1 | Scope izin per skill | ❌ TIDAK | 9 kategori global + 1 user cukup | — |
| G2 | Sandbox bwrap | ❌ TIDAK | Personal single-user; bash bukan sandbox | — |
| G3 | Hot-reload skill | ⏭️ NANTI | Restart/reload manual cukup | Fase 2 |
| G4 | Dependency/pipeline skill | ⏭️ NANTI | Fase 2 | Fase 2 |
| G5 | Test harness skill | ♻️ SUDAH ADA | `test_skill` + `test_args` + versi/diff/backup | — |
| G6 | Import/export skill | ❌ TIDAK | Tidak berbagi skill | — |
| G7 | Metrik skill | ❌ TIDAK | Low value | — |
| G8 | Secrets vault | ❌ TIDAK | `~/.secrets` + redaksi Q3 cukup | Q3 |
| G9 | Scheduler internal skill | ❌ TIDAK | `buat_job` cukup | — |
| G10 | Compose multi-skill paralel | ⏭️ NANTI | Tool paralel sudah bisa; agregasi nanti | Fase 2 |

### 9.8 H. Keamanan, privasi, keandalan
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| H1 | Kebijakan izin per kategori | ♻️ SUDAH ADA | 9 kategori Auto/Confirm/Block di Settings | — |
| H2 | Audit log aksi | ⏭️ NANTI | Activity + `wake.jsonl` dulu; audit penuh nanti | Fase 2 |
| H3 | Redaksi rahasia log | ✅ KERJAKAN | Q3 (tool-errors.log/Activity) | Q3 |
| H4 | Backup harian | ✅ KERJAKAN | Q4 ke `/mnt` + rotasi 14 | Q4 |
| H5 | Restore/rollback | ✅ KERJAKAN | Q4 `xyrion restore` + pre-restore backup | Q4 |
| H6 | Kill-switch senyap | 🔁 ADAPTASI | Q6 `xyrion stop`: TTS + cancel + overlay clear + opsional pause wake | Q6 |
| H7 | Enkripsi DB SQLCipher | ❌ TIDAK | Overkill; laptop pribadi | — |
| H8 | Kuota/budget token | ⏭️ NANTI | Usage sudah ada; alert nanti | Fase 2 |
| H9 | Fail-fast offline | ❌ TIDAK | Low; timeout existing cukup | — |
| H10 | Doctor command | ✅ KERJAKAN | Q2 `xyrion doctor` | Q2 |

### 9.9 I. Model, routing, biaya
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| I1 | Routing model | ⏭️ NANTI | Satu profil cloud cukup dulu | Fase 2 |
| I2 | LLM lokal | ❌ TIDAK | RAM/disk berat; tetap cloud | — |
| I3 | Manajemen konteks | ⏭️ NANTI | Konteks 1M; ringkas nanti | Fase 2 |
| I4 | Streaming token final | ⏭️ NANTI | Thinking sudah stream; final jawaban utuh cukup | Fase 2 |
| I5 | Dashboard biaya | ♻️ SUDAH ADA | Usage panel (requests/token); alert opsional | — |
| I6 | Persona/preset | ❌ TIDAK | Prompt config cukup | — |
| I7 | Transkripsi lokal | ⏭️ NANTI | Model whisper ada; CLI nanti | Fase 2 |
| I8 | Embedding lokal | ⏭️ NANTI | Ikut D1/F5; simpan di `/mnt` | Fase 2/3 |

### 9.10 J. UI/UX
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| J1 | Tray/indikator status | 🔁 ADAPTASI | Tray ksni ada + menu Q6; **status utama kini orb overlay (O11)**; indikator Noctalia nanti | Q6 / O11 |
| J2 | Overlay input cepat/launcher | ⏭️ NANTI | Sebagian terwujud sebagai **orb bubble input (O11)**; launcher overlay besar nanti | O11 / Fase 2 |
| J3 | Chat search/pin/rename/export | ⏭️ NANTI | Fase 2 | Fase 2 |
| J4 | Artefak interaktif | ♻️ SUDAH ADA | Markdown/mermaid/tabel/kode/media sudah; overlay menambah viewer gambar interaktif | O |
| J5 | Caption TTS | ⏭️ NANTI | Label status di orb (O11); caption TTS/transkrip live penuh nanti | O11 / Fase 2 |
| J6 | Onboarding/settings UI | ♻️ SUDAH ADA | Settings kompleks sudah ada | — |
| J7 | Cheatsheet shortcut | ❌ TIDAK | README + `xyrion --help` cukup | — |
| J8 | Tema Noctalia amber | 🔁 ADAPTASI | Palet Noctalia sekarang beda; overlay pakai token Xyrion + Noctalia; sinkron penuh nanti | O5/§5 |
| J9 | Notif job dengan tombol | ⏭️ NANTI | Fase 2 | Fase 2 |
| J10 | Mode fokus | ❌ TIDAK | Low value | — |

### 9.11 K. Observability & pemeliharaan
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| K1 | Log terstruktur + rotasi | 🔁 ADAPTASI | `logs/wake.jsonl` + rotasi; JSONL penuh nanti | W / Fase 2 |
| K2 | Health-check job harian | 🔁 ADAPTASI | Q2 doctor + opsional job nanti | Q2 |
| K3 | Disk guard | ✅ KERJAKAN | Q5 | Q5 |
| K4 | Self-test lengkap | 🔁 ADAPTASI | `selftest` + Q2 doctor | Q2 |
| K5 | Crash recovery job | ❌ TIDAK | Job 0 aktif | — |
| K6 | Update checker + backup | ♻️ SUDAH ADA | Update checker/auto-update + `.bak`; backup DB di Q4 | Q4 |
| K7 | Ringkasan mingguan | ❌ TIDAK | Low value | — |

### 9.12 L. Integrasi eksternal
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| L1 | Discord | ❌ TIDAK | Personal; tidak dipakai | — |
| L2 | Notif ke ponsel | ❌ TIDAK | Tidak dipakai | — |
| L3 | Email IMAP | ❌ TIDAK | Tidak dipakai | — |
| L4 | Google Calendar | ❌ TIDAK | Tidak dipakai | — |
| L5 | YT Music/Spotify | ❌ TIDAK | Browser/computer_use + MPRIS cukup | — |
| L6 | GitHub notif | ❌ TIDAK | Tidak dipakai | — |
| L7 | MQTT/Home Assistant | ❌ TIDAK | Tidak dipakai | — |

### 9.13 M. Fitur khusus (studi, lofi, game, wallpaper)
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| M1 | Mode Belajar | ⏭️ NANTI | Kandidat kuat fase 2 | Fase 2 |
| M2 | Playlist lofi by waktu | ❌ TIDAK | User pilih sendiri | — |
| M3 | Asisten tugas | ⏭️ NANTI | Fase 2/3 | Fase 2 |
| M4 | Watcher eLearning | ⏭️ NANTI | Sama dengan C3 | Fase 2 |
| M5 | Absensi guard | ⏭️ NANTI | Fase 2 | Fase 2 |
| M6 | Rencana KRS | ❌ TIDAK | Low value | — |
| M7 | Reading list & sitasi | ❌ TIDAK | Low value | — |
| M8 | Game launcher terpadu | ⏭️ NANTI | `heroic_launch` sudah; Steam nanti | Fase 2 |
| M9 | Backup save game | ❌ TIDAK | Low value | — |
| M10 | Rotasi wallpaper | ❌ TIDAK | Sudah ada 46 wallpaper; manual | — |
| M11 | Reminder salat | ⏭️ NANTI | Skill `waktu_salat` + job manual sudah bisa | Fase 2 |

### 9.14 N. Infrastruktur & paket
| ID | Fitur | Keputusan | Alasan singkat | Peta |
|---|---|---|---|---|
| N1 | Config schema/migrasi | ⏭️ NANTI | Defaults sudah handle; migrasi nanti | Fase 2 |
| N2 | systemd user units | ⏭️ NANTI | Autostart fase 2 | Fase 2 |
| N3 | Sinkron Drive | ❌ TIDAK | Satu laptop; backup Q4 cukup | — |
| N4 | Akses dari ponsel | ❌ TIDAK | Tidak dipakai | — |
| N5 | Packaging/PKGBUILD | ❌ TIDAK | Rilis nightly cukup; PRAGMATIS | — |
| N6 | Test E2E core | 🔁 ADAPTASI | Tes regresi + test W/O/Q wajib; CI E2E besar tidak | W/O/Q |
| N7 | Dwibahasa ID/EN | ❌ TIDAK | ID utama; EN existing dibiarkan | — |
| N8 | Plugin Go native | ❌ TIDAK | Repo Rust; tidak relevan | — |

### 9.15 Rekap keputusan v1 (133 item)
- **✅ KERJAKAN (7):** A7, E5, H3, H4, H5, H10, K3 — item v1 yang masuk gelombang 1 (sebagian lewat Q/O: E5→Q1/O, H3→Q3, H4/H5→Q4, H10→Q2, K3→Q5, A7→W).
- **🔁 ADAPTASI (14):** A2, A3, C13, D8, D11, E1, E6, H6, J1, J8, K1, K2, K4, N6.
- **♻️ SUDAH ADA (10):** A6, B6, C10, D3, G5, H1, I5, J4, J6, K6.
- **⏭️ NANTI (52):** A1, A4, A5, A8, A10, A11, A12, B1, B2, B3, C1, C2, C3, C4, C5, C7, C8, C9, D1, D2, D4, D5, D7, E2, E3, E9, E13, F1, F5, F6, G3, G4, G10, H2, H8, I1, I3, I4, I7, I8, J2, J3, J5, J9, M1, M3, M4, M5, M8, M11, N1, N2.
- **❌ TIDAK (50):** A9, B4, B5, B7, C6, C11, C12, D6, D9, D10, E4, E7, E8, E10, E11, E12, F2, F3, F4, G1, G2, G6, G7, G8, G9, H7, H9, I2, I6, J7, J10, K5, K7, L1, L2, L3, L4, L5, L6, L7, M2, M6, M7, M9, M10, N3, N4, N5, N7, N8.
- **Total v1:** 7 + 14 + 10 + 52 + 50 = **133**. Item baru gelombang 1: **W1–W10, O1–O13, Q1–Q7 = 30** (semua **☑ Ya**; O11–O13 ditambahkan round 3, 21 Des 21:20).

### 9.16 Lembar audit item baru (W / O / Q) — **DISETUJUI 21 Des 21:20: ☑ Ya semua (O11–O13 ditambahkan)**
| ID | Item | Keputusan |
|---|---|---|
| W1 | Ring buffer 15 dtk + snapshot pre-roll + auto-save klip false trigger | ☑ Ya ☐ Tidak ☐ Nanti |
| W2 | Protokol helper `DETECTED WAKE <skor> <rms> <gate>` + `logs/wake.jsonl` + `xyrion wake log/status` | ☑ Ya ☐ Tidak ☐ Nanti |
| W3 | Trainer v2: 3 jarak, negatif talk/media/ambient, synthetic negatif saja, hard-neg, holdout per kelas, metrik far/media/fan, gate policy | ☑ Ya ☐ Tidak ☐ Nanti |
| W4 | Verifikasi 2 tahap (ring-buffer + perintah via STT base/tiny), strict/lenient/off, drop tanpa chat/TTS | ☑ Ya ☐ Tidak ☐ Nanti |
| W5 | Aksi "Salah deteksi" + "Tadi aku panggil" (CLI/tray/hotkey) + bank manager + auto-save | ☑ Ya ☐ Tidak ☐ Nanti |
| W6 | Gate policy v2 (high-confidence bypass + min RMS; evaluasi fan/media/hard-neg; gate off hanya jika aman) | ☑ Ya ☐ Tidak ☐ Nanti |
| W7 | Wizard rekam 6 fase (dekat/sedang/jauh/obrolan/media/kipas), sesi lengkap vs cepat, validasi hening | ☑ Ya ☐ Tidak ☐ Nanti |
| W8 | Model health card (recall per kelas, far, false trigger, gate), diagnostik 20 event, peringatan, riwayat/rollback model | ☑ Ya ☐ Tidak ☐ Nanti |
| W9 | `scripts/wake_eval.py` + `xyrion wake test` + protokol & target uji lapangan | ☑ Ya ☐ Tidak ☐ Nanti |
| W10 | Tes Rust/Python, migrasi sesi lama (36/5/2), dokumentasi & privasi data | ☑ Ya ☐ Tidak ☐ Nanti |
| O1 | Spike Quickshell layer-shell (passive click-through + interactive Esc/klik luar) & ukur performa | ☑ Ya ☐ Tidak ☐ Nanti |
| O2 | Host overlay: IPC JSON-lines, spawn/lifecycle/watchdog/fallback, materialize QML, theme token | ☑ Ya ☐ Tidak ☐ Nanti |
| O3 | Image viewer interaktif: fit/zoom/pan/close/caption/backdrop/hint/error | ☑ Ya ☐ Tidak ☐ Nanti |
| O4 | Gallery/slides: navigasi, counter, dots/thumbnail, auto-advance, actions/buttons → event | ☑ Ya ☐ Tidak ☐ Nanti |
| O5 | Pointer/highlight: anchor OCR/window/region, pulse/sequence/spotlight, `move_cursor` opsional | ☑ Ya ☐ Tidak ☐ Nanti |
| O6 | Draw/ink/shapes/write + text/HUD + ttl/fade + komposisi scene | ☑ Ya ☐ Tidak ☐ Nanti |
| O7 | Tool `overlay` + CLI `xyrion overlay` + permission `overlay` + prompt + Activity + `xyrion stop` clear | ☑ Ya ☐ Tidak ☐ Nanti |
| O8 | Routing `tampilkan`: image/gallery→overlay; dokumen→window; `target`; fallback; prompt; tes | ☑ Ya ☐ Tidak ☐ Nanti |
| O9 | QA matrix overlay, performa, crash/kill, lockscreen/fullscreen, screenshot exclusion, docs/evidence | ☑ Ya ☐ Tidak ☐ Nanti |
| O10 | Multi-output overlay (explicit screen) — bisa menyusul setelah single-output stabil | ☑ Ya ☐ Tidak ☐ Nanti |
| O11 | Orb overlay + mode `window_mode="orb"` default (hidden/summon/state/auto-hide/pin/posisi), bubble input, menu klik kanan, drag, fallback compact, prewarm | ☑ Ya ☐ Tidak ☐ Nanti |
| O12 | Kursor AI: orb aktor independen, tether/glide/ripple/trail, bridge `xyrion-absptr`, `xyrion orb act`, hook opsional computer_use, port shader `reactor` ke QML + fallback Canvas | ☑ Ya ☐ Tidak ☐ Nanti |
| O13 | Card pull & koreografi animasi: orb tarik kartu overlay, real-window gesture + niri open, circle/draw-on/highlight, state transitions, `reduced_motion`, animasi egui ringan | ☑ Ya ☐ Tidak ☐ Nanti |
| Q1 | `layar` native (info/windows/screenshot/ocr/find; koordinat logis; hide overlay) — juga prasyarat O5 | ☑ Ya ☐ Tidak ☐ Nanti |
| Q2 | `xyrion doctor` (config, mic, speaker, wake, overlay, niri, ydotool, disk, playerctl opsional) + `--json` | ☑ Ya ☐ Tidak ☐ Nanti |
| Q3 | Redaksi rahasia di `tool-errors.log`/Activity (token/key/password/Bearer/pola token) + tes | ☑ Ya ☐ Tidak ☐ Nanti |
| Q4 | Backup harian ke `/mnt/xiryuudrive/xyrion-backup` + rotasi 14 + `xyrion restore` + pre-restore backup | ☑ Ya ☐ Tidak ☐ Nanti |
| Q5 | Disk guard: laporan + `--clean` cache aman (dry-run default), warning < 15 GB, saran `cargo clean` | ☑ Ya ☐ Tidak ☐ Nanti |
| Q6 | Hotkey niri (overlay clear, wake wrong/miss, stop) + tray menu/tooltip status + `xyrion wake pause/resume` | ☑ Ya ☐ Tidak ☐ Nanti |
| Q7 | Akses diri: tool `inbox` native + `xyrion inbox` CLI/IPC + `inbox_block` ber-ID + prompt rule larang `sqlite3` + refresh UI + tes | ☑ Ya ☐ Tidak ☐ Nanti |

---

## 10. Bagaimana plan.md ini dibuat & dikelola

### 10.1 Proses penyusunan (yang sudah kulakukan)
1. **Baca v1** (`~/Downloads/plan.md`, 445 baris, 133 item) dan pesan asalnya (277–280).
2. **Verifikasi fakta** — bukan percaya klaim v1: cek repo (`Cargo.toml`, `src/…`, `git log`), DB (`sqlite3`), model & metrics (`model.json`/`metrics.json`, sesi `wake-training/`), proses & helper, layanan/desktop (`niri`, `pacs`, `qs`, `gi`, `tesseract`, `playerctl`), disk/RAM/baterai, config & skill, kode `tampilkan`/artefak/`app_kontrol`/wake/worker.
3. **Temukan bukti masalah** — DB menunjukkan pesan 281/282 (false trigger YouTube); metrics menunjukkan gate ON/fan_aug 0.501/holdout neg 0.496; kode worker menunjukkan aturan accept-command v0.9.2; kode gate menunjukkan threshold tetap 0,045/0,060.
4. **Inventaris fitur yang sudah ada** (§2.3) agar tidak mengulang pekerjaan (10 item v1 ternyata sudah ada; 13 cukup diadaptasi).
5. **Grill keputusan** (round 1, 20:30): 4 pertanyaan — wake (data nyata + hard-negative), overlay (Quickshell + interaktif penuh), lingkup (dua pilar dulu), repo (pragmatis). **Round 2 (21 Des 20:53):** user menjawab "sesuai rekomendasi mu saja" → semua rekomendasi §10.3 disetujui; plan menjadi **v2.1**; temuan 19:19 (Inbox) ditambahkan sebagai Q7 & §2.4. **Round 3 (21 Des 21:20):** user "setuju semua" → orb overlay menggantikan compact default, kursor AI + animasi (O11–O13) ditambahkan; plan **v2.2**; §2.5 + §4.6 + §5.7 ditambahkan.
6. **Rancang W & O dari nol** karena v1 tidak punya item overlay & solusi wake-nya (A7/A1/A5) belum menjawab bukti (verifikasi 2 tahap, synthetic negatif, ring buffer, gate high-conf).
7. **Petakan 133 item v1** ke 5 label keputusan + peta tujuan; tambah item baru **W1–W10, O1–O13, Q1–Q7 = 30** (Q7 round 2; O11–O13 round 3).
8. **Rancang UI/design** (§5) dan **arsitektur/protokol** (§3.8, §4.2–4.4) supaya bisa langsung dieksekusi.
9. **Roadmap, acceptance, risiko, rollback, evidence** (§8) + **cara audit & maintenance** (§10.2–10.4).
10. **Tulis v2 di repo** (`xyrion/plan.md`), salin ke `~/Downloads/plan-personal.md`; v1 tidak diubah. **21 Des 20:53:** user menyetujui semua rekomendasi → v2.1 (Q7 + §2.4 + koreksi A2) di-commit di repo (`docs(plan): personal roadmap v2.1 (accepted)`); salinan Downloads diperbarui. **21 Des 21:20:** user "setuju semua" round 3 → v2.2: O11–O13 (orb overlay default, kursor AI, animasi/card pull), §2.5, §4.6, §5.7, update estimasi 9–12 hari; di-commit `docs(plan): v2.2 — orb overlay, AI cursor & animation design`. **Belum ada kode fitur yang diubah** — eksekusi menunggu perintah "mulai".

### 10.2 Apa yang berubah dari v1 (ringkas)
| Aspek | v1 (`~/Downloads/plan.md`) | v2 (file ini) |
|---|---|---|
| Basis fakta | Sebagian salah/stale (Go, 19 pos, 62 fakta, amber, dll) | Diverifikasi dari repo/DB/model/sistem; tabel koreksi §2 |
| Arah | Umum, 133 item tersebar, "kalau semuanya boleh" | Personal laptop; 2 pilar + quick wins; sisanya backlog/tidak |
| Wake | A1/A7/A5/A3/A6 (multi-frasa, hard-neg, speaker ID, VAD, hot-reload) | **W1–W10**: data 3 jarak + negatif media/obrolan/kipas, synthetic **negatif**, ring buffer, verifikasi 2 tahap, gate high-conf bypass, hard-neg/near-miss, diagnostik, protokol uji |
| Overlay | Tidak ada (hanya J2 launcher, J5 caption, J4 artefak) | **O1–O13**: Quickshell layer-shell interaktif, scene/layer, tool/CLI, routing `tampilkan`, anchor OCR, QA |
| Orb & animasi | Tidak ada (hanya compact 420×420 + shader orb egui) | **O11–O13**: orb overlay default menggantikan compact, kursor AI aktor independen, card pull/draw-on/state orb, calm motion + reduced motion; compact fallback |
| Item sudah ada | Ditulis sebagai "belum ada" (memory UI, settings, jobs, dll) | Ditandai ♻️ (10 item) + adaptasi (14); A2 barge-in ternyata sudah ada (manual) |
| Item publik | Banyak (packaging, sync, lintas platform, bilingual, integrasi) | Dilepas/ditunda eksplisit (§7.2) |
| UI/desain | Hampir tidak ada (satu baris J8) | §5 lengkap: token, wireframe overlay, mode input, wake health card, wizard, tray/hotkey, copy, error states |
| Acceptance | Tidak ada angka | §3.9 (wake: 0 false accept YouTube/obrolan, far ≥85%, fan 0, latensi) & §8.3 (overlay/Q) |
| Audit | 133 baris kosong ☐ | Rekomendasi per ID + peta; audit baru W/O/Q |
| Risiko | 7 poin umum | Per-pilar + rollback + data safety + privasi |

### 10.3 Keputusan round 2 — **DISETUJUI SEMUA (21 Des 20:53)**
User: *"sesuai rekomendasi mu saja."* Plan v2.1 memakai seluruh rekomendasi di bawah; tidak ada perubahan. Daftar ini dipertahankan sebagai catatan keputusan. Tambahan setelah round 2: **Q7** (Inbox native + CLI, §2.4/§6) — ikut disetujui karena user mengeluhkan kejadian 19:19.

1. **Verifikasi strict vs lenient saat panggilan jauh:**
   - **Rekomendasi:** default **strict** — kalau STT verifikasi tidak menemukan "Hei Xyrion" di pre-roll+perintah, trigger **di-drop** + klip disimpan ke `near-miss`/hard-neg; sediakan switch `lenient` (skor ≥ threshold+0,15 & energi ≥300 ms → terima) untuk dinyalakan sementara bila perlu; PTT (`xyrion trigger`/hotkey) tetap ada sebagai fallback.
   - Alternatif: default lenient (lebih responsif, risiko YouTube lolos lebih tinggi) / strict tanpa lenient.
2. **Privasi auto-save klip false trigger:**
   - **Rekomendasi:** auto-save 5–15 dtk klip lokal saat trigger di-drop (termasuk audio YouTube/obrolan) ke `hard-negatives/`; **tidak** ikut backup ke `/mnt` default; retensi 30 hari atau sampai dihapus; tombol hapus di Settings; trainer tidak mengirim audio ke mana pun (Edge TTS hanya teks sintetis; Piper lokal).
   - Alternatif: hanya simpan saat kamu tekan "Salah deteksi" (lebih privat, data lebih sedikit), atau retensi lebih pendek.
3. **Input overlay interaktif & fokus:**
   - **Rekomendasi:** gambar/galeri/slide = **modal interaktif penuh** (mask penuh, keyboard `Exclusive`, Esc/klik luar/× menutup, fokus kembali); pointer/highlight/draw/text/HUD = **passive click-through**; watchdog 10 mnt; panic `xyrion stop`/hotkey selalu jalan; `clear_on_new_turn` true untuk passive, false untuk interactive.
   - Alternatif: semua overlay passive kecuali tombol/area kecil (lebih tidak mengganggu, tapi zoom/pan/tombol lebih terbatas); atau semua interaktif termasuk pointer (tidak disarankan).
4. **Apakah tabel/markdown juga harus bisa muncul di overlay?**
   - **Rekomendasi:** **tidak** di gelombang 1 — dokumen/tabel/kode/PDF/video tetap di jendela artefak (`tampilkan`); overlay untuk gambar/galeri/slide/pointer/highlight/draw/teks-HUD. Tambah `tampilkan(target="overlay")` hanya untuk gambar/galeri; overlay teks singkat (`text`/`hud`) untuk pengumuman 1–3 baris. (User messages 262/266/268 "tampilkan jadwal di layar" tetap membuka jendela artefak; jika maunya benar-benar di overlay, perlu renderer tabel/markdown di QML = fase 2.)
   - Alternatif: buat renderer markdown/tabel sederhana di overlay sekarang (menambah ±1–2 hari; scroll/tabel lebar terbatas).
5. **Aksi tombol overlay (actions):**
   - **Rekomendasi:** klik tombol aksi → core menyuntik pesan user `[overlay] <label>` ke chat (seperti user menjawab), navigasi/slide/zoom/close ditangani lokal tanpa mengirim apa pun; `role:"close"` hanya menutup.
   - Alternatif: semua tombol hanya lokal (tidak mengirim ke chat) — lebih sederhana; atau callback khusus yang tidak masuk riwayat chat.
6. **Komitmen data & uji lapangan:**
   - **Rekomendasi:** kamu merekam **1 sesi lengkap ± 8 menit** (40–44 positif 3 jarak + 20–30 dtk obrolan + 20–30 dtk media YouTube + 20–30 dtk kipas) sebelum W dianggap selesai; lalu uji lapangan 2 sesi (masing-masing: 15 mnt YouTube/lofi + 10 mnt obrolan + 20 panggilan jauh + 20 dekat) dan kirim hasil/log; retrain berikutnya hanya saat perlu (setelah bank hard-neg terkumpul), **bukan** otomatis mingguan.
   - Alternatif: mulai dari sesi cepat (36 klip lama + negatif media/kipas) dulu, sesi 3 jarak menyusul; atau retrain otomatis mingguan.
7. **Kapan plan di-commit?**
   - **Rekomendasi:** setelah kamu audit/setuju (v2.1), commit `docs(plan): personal roadmap v2`; sekarang `plan.md` masih untracked supaya bebas diedit. Salinan audit di `~/Downloads/plan-personal.md`; v1 di Downloads tidak ditimpa.
8. **Overlay `tampilkan` untuk "di layar" user (pesan 262/266/268):** apakah kamu ingin saat bilang "tampilkan … di layar" Xyrion otomatis memilih overlay untuk **gambar** saja (rekomendasi) atau juga untuk **tabel/jadwal** (butuh renderer tambahan, lihat #4)? Rekomendasi: gambar → overlay; tabel/jadwal → jendela (lebih terbaca) sampai ada permintaan khusus.

### 10.3b Keputusan round 3 — **DISETUJUI SEMUA (21 Des 21:20)**
User: *"setuju semua."* Plan v2.2 memakai seluruh rekomendasi round 3:
1. **Q1** — Orb overlay jadi mode default baru (`window_mode="orb"`); dashboard/Settings tetap jendela; `compact` & `full` tetap opsi fallback; overlay gagal → compact otomatis.
2. **Q2** — Orb tersembunyi saat idle; terbang masuk saat wake/hotkey/tray; tetap selama Listening/Thinking/Speaking/Executing + ±6 dtk; bisa di-pin; posisi terakhir diingat; label status kecil; prewarm.
3. **Q3** — Port preset `reactor` ke QML `ShaderEffect` (parameter sama; spike O0); `particles`/fallback disederhanakan; fallback Canvas/versi ringan/compact bila perlu.
4. **Q4** — Orb = aktor AI independen; panah OS tetap milik user; `xyrion-absptr` menggerakkan pointer nyata saat AI menunjuk/klik; orb meluncur/tether; user gerakkan mouse → orb tidak mengejar; hit area orb kecil saja.
5. **Q5** — Dua kelas: kartu overlay (gambar/galeri/slide/ringkasan) ditarik orb penuh; jendela nyata (markdown/tabel/kode/PDF/video) pakai niri `window-open` 200 ms + gestur/tether orb; `tampilkan(target="overlay")` untuk konten ringkas; renderer markdown/tabel QML tidak sekarang.
6. **Q6** — Klik kiri orb = bubble kecil (input teks + Mic/Stop + Buka dashboard); hover tooltip; drag pindah (simpan posisi); klik kanan menu (Salah deteksi, Tadi aku panggil, Pin, Tutup overlay, Buka dashboard, Keluar); double-click dashboard; hanya area orb+bubble yang menangkap klik.
7. **Q7** — Gaya "calm holographic, purposeful": state orb, fly-in/out, pointer glide+tether, highlight/draw-on, card pull, circle/underline draw-on, fade; tanpa confetti/random; ≤350 ms kecuali draw-on; `reduced_motion`; animasi egui hanya polish ringan.
8. **Q8** — Masuk gelombang 1 sebagai **O11–O13**, dikerjakan setelah O0/O2, sebelum/bersamaan O3–O6; compact fallback; +2–3 hari → total **±9–12 hari**.

### 10.4 Cara audit & maintenance plan ini
- **Audit:** round 1–3 selesai (21 Des 20:30 / 20:53 / 21:20) dan plan v2.2 disetujui; override masih bisa kapan saja sebelum/di tengah eksekusi — cukup tulis ID + keputusan baru, mis. `"O12 Nanti; #2: klip false trigger retensi 14 hari"`. Default: ikuti rekomendasi; override hanya yang berbeda.
- **Eksekusi:** setelah kamu bilang **"mulai"**, aku mulai **M0** (baseline & spike); status tiap item diubah `☐ belum` → `❕ sedang` → `✅ selesai (bukti)` di plan; item baru ditambah dengan ID & alasan; perubahan lingkup dicatat di changelog; tiap milestone punya evidence + update plan.
- **Sumber kebenaran:** `xyrion/plan.md` (repo). Salinan `~/Downloads/plan-personal.md` untuk dibaca; `~/Downloads/plan.md` (v1) tetap sebagai arsip.
- **Evidence:** tiap milestone menulis bukti ke `/tmp/xyrion-v010-shots/` (+ log/test) dan dirujuk di plan; rencana & kenyataan dibandingkan di akhir gelombang 1.
- **Aturan:** tidak menambah item baru tanpa ID & alasan; tidak mengubah keputusan ❌ tanpa persetujuan; item ✅ tidak dihapus dari plan (hanya status); jangan mulai implementasi sebelum user bilang mulai.

### 10.5 Changelog
- **v2.2 (2026-12-21 21:20 WIB, DISETUJUI):** round 3 "setuju semua": **orb overlay + kursor AI + animasi**; mode `window_mode="orb"` default (compact/full fallback); **O11–O13** (§4.6, §5.7, audit ☑ Ya); fakta orb/compact/niri/QML/absptr (§2.5); routing `tampilkan` & real-window tetap (O8); estimasi O 5–7 hari, gelombang 1 **9–12 hari**; total item baru **30** (W10 + O13 + Q7); commit lokal.
- **v2.1 (2026-12-21 20:58 WIB, DISETUJUI):** round 2 disetujui semua ("sesuai rekomendasi mu saja"); audit W/O/Q = ☑ Ya; **Q7 — Akses diri: Inbox native + CLI** (§2.4, §6) setelah temuan 21 Des 19:19 (AI ubah DB langsung → UI basi; thinking 27 dtk karena config Auto); koreksi **A2** (barge-in manual sudah ada via `audio.barge_in` → ADAPTASI); rekap v1: ✅7 · 🔁14 · ♻️10 · ⏭️52 · ❌50; item baru 27; total gelombang 1 ± 7–9 hari; `reasoning_effort` diset kembali ke `"none"` (backup config 21 Des 20:58). Di-commit di repo; belum ada kode fitur yang diubah.
- **v2 (2026-12-21 20:35 WIB, DRAFT):** ditulis ulang dari v1; koreksi fakta; 2 pilar W/O + Q; audit 133 item + 26 item baru; UI/design; acceptance; roadmap; open questions round 2.
- **v1 (2026-12-21 19:34 WIB, arsip):** `~/Downloads/plan.md` — 133 item ide; dibuat Xyrion di chat; beberapa fakta stale.

---

*Selesai v2.2 (DISETUJUI 21 Des 21:20). Total item v1: 133 (✅ 7 · 🔁 14 · ♻️ 10 · ⏭️ 52 · ❌ 50) · item baru: **30** (W10 + O13 + Q7; ☑ Ya semua). Salinan audit: `~/Downloads/plan-personal.md`. Status: **disetujui; di-commit di repo; belum ada kode fitur yang diubah** — eksekusi menunggu perintah mulai. Temuan operasional 21 Des: §2.4; fakta orb/animasi: §2.5; orb/kursor/animasi: §4.6 & §5.7.*

