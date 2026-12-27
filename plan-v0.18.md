# Xyrion v0.18 — Sesi lama + UI modern + orb cancel + single-instance

> **Disusun:** 2026-12-27 · **Status:** disetujui lewat 3 ronde grill (question DSH) · **Rilis:** satu rilis besar (CI → nightly → install → restart).
> **Dasar:** permintaan user 27 Des 2026 ("user dapat mengakses sesi terdahulu", "ubah total UI agar lebih modern" dengan referensi dashboard gelap/glass, gradient ungu, neon; "saran fitur"; "tombol stop di orb overlay"; "launch desktop saat instance sudah jalan → buka dashboard").

## Keputusan grill

| # | Pertanyaan | Pilihan |
|---|---|---|
| Q1 (sesi) | Buka sesi lama | Baca dulu (transkrip read-only) + tombol **Lanjutkan** → sesi jadi aktif, riwayat DB otomatis dipakai LLM |
| Q2 (sesi) | Akses | **Sidebar** (grup Hari ini/Kemarin/Lebih lama + cari) **+ halaman penuh "Sessions"** (kartu) |
| Q3 (tema) | Arah visual | **3 preset**: `dark_glass` (default, ala IQON), `neon` (oranye/teal), `ungu` (ala Demd); color picker accent tetap ada sebagai override |
| Q4 (scope UI) | Redesign | **Restyle seluruh UI, fungsi tetap** (bukan rewrite) |
| Q5 (jendela) | Mode | **Hapus mode compact**; default = dashboard (1280×800, resizable) + orb overlay aktif; close → tray; orb/menu/tray bisa buka dashboard. **Tambah tombol Stop/Cancel di bubble orb + menu orb** |
| Q6 (fitur) | Tambahan | Command palette (Ctrl+K), aksi pesan (copy/regenerate/edit kirim ulang) + export Markdown, switcher model/brain + thinking di header chat (profil + reasoning effort + brain live + live thinking), pin sesi + preset tema |
| Q3 (sesi) | Detail | Cari judul+isi; hapus dengan konfirmasi; auto-judul dari pesan pertama user; rename; pin muncul di atas |
| Q5 (pesan) | Aksi | Copy + Regenerate + Edit pesan user lalu kirim ulang (pesan setelahnya dibuang) + Export `.md` |
| Q7 | Urutan | Satu rilis besar sekaligus |
| Q1 (single-instance) | Launch desktop | Socket hidup → IPC `dashboard` ke instance lama (buka+fokus dashboard) lalu exit 0; belum ada → start normal. Autostart pakai `xyrion --autostart` (start tersembunyi ke tray+orb; jika sudah ada instance → diam). |

## Workstream & file

### A. Sesi lama (backend + UI)
- `src/db.rs`
  - Migrasi idempoten `ALTER TABLE sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0` (abaikan duplicate column).
  - `SessionSummary { id, title, created_at, last_at, pinned, message_count, preview }`.
  - `list_sessions(&self) -> Result<Vec<SessionSummary>, String>` (pin desc, last_at desc), `search_sessions(q)` (title LIKE atau EXISTS message content LIKE), `session_messages(id)` (role, content, created_at), `rename_session`, `delete_session` (messages + session, transaksi), `set_session_pinned`, `maybe_auto_title(session_id, first_user_text)` (hanya bila judul generik: "Percakapan"/"Percakapan baru"/kosong), `insert_message` tetap.
  - Unit test DB: create/list/search/pin/rename/delete/auto-title.
- `src/state.rs`
  - `SharedState`: `sessions: Vec<SessionSummary>`, `viewing_session: Option<String>` (transkrip lama read-only), `session_query: String`, `confirm_delete_session: Option<String>`.
  - `BackendMsg` baru: `OpenSession(String)`, `ResumeSession(String)`, `NewChat` (pakai `NewSession` yang ada), `DeleteSession(String)`, `RenameSession { id, title }`, `PinSession { id, pinned }`, `SearchSessions(String)`, `RefreshSessions`, `ExportSession { id: Option<String> }`, `RegenerateLast`, `EditAndResend { db_id: i64, text: String }`.
  - `ChatMessage`: tambah `db_id: Option<i64>` (default None) agar edit/regenerate bisa menunjuk baris DB.
- `src/backend/worker.rs`
  - Setelah user msg disimpan (typed + voice + wake): `db.maybe_auto_title`; lempar `db_id` ke pesan chat user/assistant.
  - `restore_or_create_session` → pakai `db.list_sessions` (tidak lagi query rusqlite langsung); muat `sessions` ke shared saat start.
  - `handle_open_session`: muat transkrip DB ke `s.conversation`, set `s.viewing_session = Some(id)`, jangan ubah `self.session_id`.
  - `handle_resume_session`: `self.session_id = id`, `s.active_session = id`, `s.viewing_session = None`, `self.live = None` (seed ulang history Live), muat transkrip; history HTTP otomatis dari DB (`recent_messages(session_id)`).
  - `handle_new_session`: sudah ada; tambah `viewing_session = None` + refresh list.
  - `DeleteSession`: hapus DB; jika sesi aktif → buat sesi baru; jika sedang viewing → tutup view; refresh list; toast.
  - `RenameSession`, `PinSession`, `SearchSessions`, `RefreshSessions`: DB + update shared `sessions`.
  - `ExportSession`: tulis Markdown ke `~/Downloads/xyrion-<slug>-<stamp>.md` (fallback `data_dir/exports/`), toast path; format: judul, tanggal, `## Kamu` / `## Xyrion`.
  - `RegenerateLast`: cari user message terakhir di sesi aktif (DB), hapus dari db_id user itu ke bawah, potong `s.conversation`, panggil `handle_user_text(user_text, true)`.
  - `EditAndResend`: validasi `db_id` milik sesi aktif user role; hapus `id >= db_id`; potong `conversation`; `handle_user_text(text, true)`; auto-title bila judul generik.
- `src/ui/chat.rs` + `src/ui/dashboard.rs` + halaman baru `src/ui/sessions.rs`
  - Sidebar: section "Riwayat" — search box (kirim `SearchSessions` saat berubah), daftar sesi grup Hari ini/Kemarin/Lebih lama, pin di atas, klik → `OpenSession`; tombol kecil rename/hapus/pin; link "Semua sesi →" ke halaman penuh.
  - Halaman "Sessions" (tab baru, ikon): kartu sesi (judul, tanggal, jumlah pesan, preview terakhir), cari, aksi pin/rename/hapus/export, tombol "Lanjutkan" / "Buka".
  - Chat: saat `viewing_session.is_some()` tampilkan banner "Melihat sesi lama (read-only)" + tombol **Lanjutkan percakapan**; composer disabled.
  - Header chat: switcher model/brain/thinking (lihat G), tombol Export.

### B. Orb overlay: Stop/Cancel
- `overlay/components/OrbBubble.qml`: tombol Stop (⏹/✕) muncul saat state aktif (`listening`, `thinking`, `executing`, `speaking`, `awaiting_*`), emit `orb_bubble_stop`.
- `overlay/components/OrbMenu.qml` (cek nama file menu): item "Stop / Batalkan" → emit event `orb_menu_stop` (atau `orb_action` id `stop`).
- `src/ui/mod.rs` handler event overlay: `orb_bubble_stop` / stop → set `snap.cancel = true` + kirim `BackendMsg::Stop` (dan jika sedang listening, worker menghentikan rekaman lalu batal).
- Verifikasi: QML syntax check / qs start; screenshot overlay jika memungkinkan; unit test handler event bila ada.

### C. Single-instance + autostart
- `src/ipc.rs`: perintah `dashboard` → set `s.window_show_request += 1` (+ `focus_chat_request`? tidak, cukup tampil dashboard) → balas `dashboard`; helper `pub fn try_existing(paths) -> bool` (connect + `ping` timeout pendek).
- `src/ui/mod.rs`: saat frame, jika `snap.window_show_request != last_window_show_request` → `open_dashboard(ctx, ui)` (reveal window + fokus). Saat ini field `window_show_request` cuma di-snapshot; tidak ada handler? cek: dipakai di mana; tambahkan di update loop.
- `src/main.rs`: `run_gui(paths, autostart)`:
  - cek IPC hidup (`ping`): jika ada → jika `!autostart` kirim `dashboard`; exit 0.
  - belum ada → start normal; `--autostart` → start tersembunyi (tray+orb), dashboard tidak muncul.
  - argumen `--autostart` di dispatch.
- `packaging/xyrion-autostart.desktop`: `Exec=xyrion --autostart`.
- Hapus mode compact: `src/ui/mod.rs` — hapus `compact.rs` (modul + file), `window_mode` dari config (atau abaikan; hapus field + migrasi normalize), `window_size_for` → default dashboard 1280×800, `start_hidden` default false, start selalu dashboard+orb.
  - `overlay::prewarm` selalu dipanggil (bukan hanya `window_mode=="orb"`).
  - `force_x11`: tray_enabled (bukan orb_mode_start).
  - `expanded` selalu true; hapus tombol Compact di sidebar/top bar.
  - `UiConfig`: hapus `window_mode`, `compact_size`; tambah `theme_preset` (default `"dark_glass"`), `start_hidden` default false.
  - Settings UI: hapus kontrol window mode/compact, update label start hidden.

### D. Tema & restyle seluruh UI
- `src/ui/theme.rs`: palet preset:
  - `dark_glass` (default): bg `#0b0d11`, sidebar `#0e1116`, panel `#10141a`, card `#151a22`, card_hi `#1b222c`, border `#222a35`, border_hi `#2f3a48`, text `#e9eef5`, muted `#98a3b3`, faint `#667080`, accent default `#3ddc97`, success `#3ddc97`, warn `#f5b84d`, error `#f26d6d`, violet `#a78bfa`.
  - `neon`: bg `#0c0a12`, sidebar `#110e18`, panel `#14101d`, card `#1a1427`, card_hi `#211a33`, border `#2c2242`, accent `#ff8a3d`, accent2/teal (pakai `accent_bright`/`violet`), success `#2dd4bf`.
  - `ungu`: bg `#0f0d18`, sidebar `#141120`, panel `#181426`, card `#1f1a30`, card_hi `#272040`, border `#332b52`, accent `#a78bfa`, accent_bright `#c4b5fd`, success `#34d399`.
  - `Theme::from_config`: palet dari `ui.theme_preset`; accent = override `ui.accent` bila non-empty dan bukan default lama? Aturan: `ui.accent` kosong/`"auto"` → accent preset; selain itu parse hex. Migrasi: saat preset diganti di Settings, set `ui.accent = ""` (atau preset accent) supaya preset terlihat; config lama `"#22d3ee"` di-normalize menjadi `""` saat normalize/migrate sekali? Lebih baik: `accent_from(ui)` → kalau `ui.accent.trim().is_empty()` atau `"auto"` → preset accent; jika tidak → override. Config lama berisi `#22d3ee` akan override dark_glass → cyan; agar default benar, migrasi config: jika `theme_preset` kosong dan `accent == "#22d3ee"` (default lama) → set `accent = ""`. Simpan `theme_preset` + accent default `""`.
  - `Theme::apply`: modern visuals — corner radius 12–16, spacing 10, padding, windows/panels, text sizes (Body 14.5, Heading 24, Small 11.5), scrollbar tipis, popups.
  - `card_frame`: radius 16–18, border subtle, inner padding 16–18, shadow ringan.
- `src/ui/widgets.rs`: pill/dot/accent_button/ghost_button/icon_button/section_card/page_header/empty_state/banner/nav_row — radius & padding modern, nav_row dengan highlight rounded `accent_soft` + ikon; tombol primary rounded pill.
- `src/ui/dashboard.rs`: sidebar modern ala IQON: brand + orb kecil di atas (opsional lebih ringkas), tombol "+ Chat baru", nav (Chat, Sessions, Activity, Skills, Diff, Memory, Inbox, Jobs, Settings) berikon, section Riwayat, kontrol bawah (status/profile, tombol buka Settings/tray). 
- `src/ui/mod.rs`: shell/top bar modern (judul halaman + breadcrumb + tombol aksi; window minimize/close), hapus compact; tab baru Sessions; command palette; handler window_show_request.
- `src/ui/chat.rs`: header dengan switcher model (popover), export; bubble user kanan accent-soft rounded 18, asisten card rounded 16; composer modern rounded 16–20, input lebih tinggi, tombol Send bulat accent; action row (copy/regenerate/edit) di pesan; banner sesi lama; empty state welcome.
- `src/ui/sessions.rs` (baru): halaman penuh Sessions.
- `src/ui/settings.rs`: tambah pemilih tema (3 kartu preset + accent picker), hapus window mode/compact, update label start hidden; restyle otomatis via theme/widgets; cek combo & card tetap rapi.
- Halaman lain (`activity`, `skills`, `diff`, `memory`, `inbox`, `jobs`, `wake_train`, `markdown`, `media`, `artifacts`, `input`) — restyle mengikuti theme tokens & widgets; perbaiki hardcoded warna utama bila mencolok.
- `src/ui/compact.rs` dihapus; `src/ui/orb.rs` tetap (dipakai sidebar kecil? atau dihapus jika tidak perlu; sidebar modern tetap bisa memakai orb kecil — keep).

### E. Command palette (Ctrl+K)
- `src/ui/palette.rs` (baru) + state di `XyrionApp`: `palette_open: bool`, `palette_query: String`, `palette_sel: usize`.
- Ctrl+K di `update`: `ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K))` toggle; Esc close; panah atas/bawah; Enter jalankan.
- Hasil: halaman (Chat, Sessions, Activity, Skills, Diff, Memory, Inbox, Jobs, Settings), aksi (Chat baru, Stop, Export sesi, Tema: Dark Glass/Neon/Ungu, Buka dashboard), sesi (dari `shared.sessions`, maks ~8).
- UI modal: Area/Window tengah atas (rounded card, search field auto-focus, daftar item dengan ikon + subtitle + shortcut).

### F. Header chat: model/brain/thinking switcher
- `src/ui/chat.rs` header chip "Otak: ..." + "Sesi: ..." → popover (egui popup/Window) berisi:
  - Profil: radio/select `config.llm.profiles[].name`; ubah `config.llm.active_profile`.
  - Reasoning effort: `""` (default), `"none"`, `"low"`, `"medium"`, `"high"` — set ke profil aktif; sesuai `llm::reasoning_is_off` / nilai config yang ada (cek valid values di config/settings).
  - Brain: `auto` / `api` / `live` (`config.llm.live.brain`).
  - Live thinking: `""` (default) / `"minimal"` (`config.llm.live.thinking_level`).
  - Simpan: update shared config + `cfg.save(paths)` (butuh paths di UI; `XyrionApp` sudah punya paths? cek) + `BackendMsg::SettingsChanged`; bila brain/live berubah → worker handles settings changed (reconnect Live).
- Test: helper setting config values / validasi.

### G. Aksi pesan + export
- `chat.rs`: hover action row per bubble:
  - Copy: `clipboard::copy_text` + toast honest (existing pattern).
  - Regenerate (assistant terakhir): `BackendMsg::RegenerateLast`.
  - Edit (user): tombol membuka editor inline (TextEdit + Simpan & Kirim ulang / Batal) → `BackendMsg::EditAndResend { db_id, text }`.
  - Export: tombol di header chat + halaman sessions → `BackendMsg::ExportSession`.
- DB ChatMessage `db_id` diisi dari `insert_message` (return id) / restore.

### H. Tes & verifikasi
- `cargo test --lib` penuh + clippy + build 0 warning.
- Test baru: DB sessions (list/search/pin/rename/delete/auto-title), worker open/resume/delete/edit/regenerate/export (in-memory temp DB), theme preset resolution, command palette filter, single-instance IPC (socket ping + dashboard command test), orb stop event mapping.
- E2E terisolasi (`/tmp/xyrion-v015-run` + symlink wayland): buat beberapa sesi, buka sesi lama via IPC/UI, lanjutkan, edit/resend, regenerate, export file, single-instance launch kedua (jalankan `xyrion` saat instance test jalan → exit cepat + dashboard request naik), orb stop event.
- Screenshot UI via hook `XYRION_UI_SCREENSHOT_PATH` (cek cara) untuk verifikasi visual restyle (dashboard, chat, settings, sessions, palette) — bandingkan dengan referensi.
- Rilis: commit → push → CI sukses → nightly SHA → install → restart app; update evidence `/tmp/xyrion-v018/EVIDENCE.md`.

## Risiko & batasan
- Restyle 27k baris UI: fokus pada tokens/widgets/shell/chat/settings + halaman utama; halaman sekunder ikut palet otomatis; verifikasi screenshot utama.
- Edit/regenerate mengubah DB: selalu ber-`session_id` aktif; konfirmasi hapus sesi; backup? (soft: tidak ada backup otomatis — sama seperti New chat sekarang).
- Single-instance: socket basi (file ada, proses mati) → koneksi gagal → start normal + `ipc::spawn_server` menghapus file lama.
- Orb overlay QML: perlu tes `qs` jalan; screenshot bila memungkinkan (Xvfb/wayland). Tanpa itu, verifikasi event handler Rust + qml syntax.
- `window_mode` dihapus: config lama diabaikan oleh serde; `xyrion orb` CLI & tray tetap.

## Checklist eksekusi
- [x] A. DB sessions + BackendMsg + worker handlers + chat db_id + auto-title
- [x] A. UI sidebar Riwayat + halaman Sessions + preview/lanjutkan + rename/delete/pin/search + export
- [x] B. Orb bubble + menu Stop (QML `orb_bubble_stop` + menu `stop`, handler di `ui/mod.rs`)
- [x] C. IPC dashboard + main single-instance + autostart + hapus compact
- [x] D. Theme presets + modern tokens/widgets/shell/chat/settings/pages
- [x] E. Command palette Ctrl+K
- [x] F. Header chat switcher model/reasoning/brain/live-thinking
- [x] G. Message actions copy/regenerate/edit + export Markdown
- [x] H. Tests, e2e, screenshots, release


## Status eksekusi (2026-12-27)

Semua workstream selesai & terverifikasi offline:
- `cargo test --lib` → **613 passed** (7 ignored; 1 env-dependent wake_train test di-skip lokal), clippy 0 error, build 0 warning.
- Tes baru: DB sessions (`db::tests::sessions_list_search_pin_rename_delete_and_auto_title`), worker handlers (`v018_session_handlers_open_resume_rename_pin_export_delete`), migrasi config v0.18 (`v018_migration_resets_legacy_window_and_theme_once`), filter palette (`ui::palette::tests`), grup tanggal sessions (`ui::sessions::tests`).
- E2E terisolasi (`/tmp/xyrion-v015-run`): IPC `sessions`/`session open|resume|pin|export|delete` bekerja; export menulis Markdown ke Downloads (HOME temp); single-instance launch kedua keluar rc=0 dalam ~22 ms tanpa proses baru; overlay QML (termasuk Stop bubble/menu) boot bersih tanpa error.
- Screenshot UI (hook `XYRION_UI_SCREENSHOT`): chat, sessions, settings, palette, preview sesi lama, tema Neon & Ungu — di `/tmp/xyrion-v018/shots/`.
- Migrasi config nyata: legacy `window_mode` dibuang sekali, `start_hidden=true` lama direset ke `false` (dashboard tampil), accent lama dipertahankan bila kustom (#a78bfa user), `theme_preset=dark_glass`.
- Catatan: `src/ui/compact.rs` dihapus, `hint_key` pindah ke `widgets::hint_key`; config `window_mode`/`compact_size` dihapus dari struct (kunci lama diabaikan serde sampai save berikutnya).
