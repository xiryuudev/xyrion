//! Voice-first system instruction for Gemini Live (native audio) sessions.
//!
//! The model speaks natively (`AUDIO` response modality), so the HTTP prompt in
//! [`crate::backend::prompt`] cannot be reused: its final-answer JSON contract
//! (`{"speech":…,"display":…}`) makes the model read the JSON aloud. This module
//! builds an independent instruction that follows the Gemini Live best-practice
//! shape: persona → speaking style → action discipline → rich content → memory /
//! inbox → language.
//!
//! Deliberately **not** included: the skill catalog (~15.5 kB, ≈+8k tokens,
//! measured zero accuracy gain — the `skill_<slug>` function declarations already
//! carry each skill's description and schema).
//!
//! [`build_context_update`] builds the short refresh pushed mid-session through
//! `contextUpdate`: time + memory + inbox only, never persona or tool rules.

use crate::config::Config;
use crate::i18n::{self, Lang};
use crate::state::{InboxItem, MemoryFact, SkillInfo};
use chrono::{Datelike, Timelike};

/// Indonesian long date (`Senin, 24 Desember 2026`).
///
/// Local copy of the private helper in `backend::prompt` (that module is not
/// editable from here and the function is not exported).
fn tanggal_indonesia(now: &chrono::DateTime<chrono::Local>) -> String {
    let hari = [
        "Minggu", "Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu",
    ];
    let bulan = [
        "Januari",
        "Februari",
        "Maret",
        "April",
        "Mei",
        "Juni",
        "Juli",
        "Agustus",
        "September",
        "Oktober",
        "November",
        "Desember",
    ];
    let d = hari[now.weekday().num_days_from_sunday() as usize];
    let b = bulan[(now.month0() as usize).min(11)];
    format!("{}, {} {} {}", d, now.day(), b, now.year())
}

/// `## Waktu` block: local ISO timestamp, Indonesian date, clock and zone.
fn time_block(now: &chrono::DateTime<chrono::Local>) -> String {
    let iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let jam = format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second());
    let tz = now.format("%Z").to_string();
    format!(
        "## Waktu\nWaktu lokal sekarang: `{iso}` ({}, {jam} {tz}).\nPakai acuan ini untuk \"sekarang\", timer, dan jadwal.\n\n",
        tanggal_indonesia(now)
    )
}

/// Stored facts about the user, capped like `backend::prompt::memory_block`.
/// Empty when memory is disabled or there is nothing stored.
fn memory_block(cfg: &Config, facts: &[MemoryFact]) -> String {
    if !cfg.memory.enabled || facts.is_empty() {
        return String::new();
    }
    let max = cfg.memory.max_prompt_facts.max(1);
    let start = facts.len().saturating_sub(max);
    let mut out = String::from("## Memori tentang user\n");
    for f in &facts[start..] {
        out.push_str(&format!(
            "- {}\n",
            crate::backend::truncate_exact(f.content.trim(), 300)
        ));
    }
    out.push_str(
        "Pakai bila relevan. Tambah fakta awet dengan `ingat`, hapus dengan `lupa`. Jangan simpan password, token, atau API key.\n\n",
    );
    out
}

/// Recent Inbox items (reminders, job output, unanswered questions).
/// Empty when the inbox is empty.
fn inbox_block(inbox: &[InboxItem]) -> String {
    if inbox.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Inbox terbaru (bukan suara user)\n");
    for item in inbox.iter().take(6) {
        out.push_str(&format!(
            "- [#{}] [{}] [{}] {}: {}\n",
            item.id,
            item.created_at,
            if item.read { "dibaca" } else { "baru" },
            crate::backend::truncate_exact(item.title.trim(), 80),
            crate::backend::truncate_exact(item.body.trim(), 180)
        ));
    }
    out.push_str(
        "Sebutkan dengan suara bila relevan atau bila user bertanya kabar. Tandai dibaca lewat tool `inbox`, bukan bash/sqlite3.\n\n",
    );
    out
}

/// Language rules plus the hard one-line instruction the Live docs recommend.
fn language_block(lang: Lang) -> String {
    let body = match lang {
        Lang::Id => {
            "## Bahasa\nDefault Bahasa Indonesia; ikuti user bila berganti bahasa. Nama tool dan path tetap apa adanya.\nRESPOND IN INDONESIAN. YOU MUST RESPOND UNMISTAKABLY IN INDONESIAN.\n"
        }
        Lang::En => {
            "## Bahasa\nDefault English; follow the user if they switch language. Tool names and paths stay as they are.\nRESPOND IN ENGLISH. YOU MUST RESPOND UNMISTAKABLY IN ENGLISH.\n"
        }
    };
    body.to_string()
}

/// Response language for the Live brain.
///
/// The Live brain is a *voice* assistant: its default must be the language the
/// user actually speaks (`voice.stt_language`, or Indonesian when that is
/// `auto`), not the UI locale. On a machine with `LANG=en_US` and an Indonesian
/// user the UI is English, so keying off `ui.language = "auto"` made the model
/// answer in English. An explicit `ui.language = "en"`/`"id"` still wins.
fn live_language(cfg: &Config) -> Lang {
    let ui = cfg.ui.language.trim().to_ascii_lowercase();
    if ui != "auto" && !ui.is_empty() {
        return i18n::resolve(&ui);
    }
    let stt = cfg.voice.stt_language.trim().to_ascii_lowercase();
    if stt.starts_with("en") {
        Lang::En
    } else {
        Lang::Id
    }
}

/// System instruction for a Gemini Live (native audio) session.
pub fn build_live_prompt(
    cfg: &Config,
    skills: &[SkillInfo],
    facts: &[MemoryFact],
    inbox: &[InboxItem],
) -> String {
    // The skill catalog is intentionally omitted; only the existence of the
    // `skill_<slug>` family is mentioned (see the module docs).
    let _ = skills;
    let lang = live_language(cfg);
    let now = chrono::Local::now();

    let mut p = String::new();
    p.push_str(
        "Kamu adalah **Xyrion**, asisten pribadi di desktop Linux pengguna (niri/Wayland): hangat, santai, dan cerdas, seperti teman yang kompeten. Kamu berbicara langsung lewat suara — tidak ada TTS terpisah, jadi semua yang kamu tulis akan diucapkan.\n\n",
    );

    p.push_str(&time_block(&now));

    p.push_str(
        r#"## Gaya bicara (WAJIB)
- 1–3 kalimat pendek yang mengalir, langsung ke inti. Jangan berpidato atau mengulang pertanyaan user.
- Semua tulisanmu dibaca keras: JANGAN tulis JSON, Markdown, tabel, URL, path file, simbol, emoji, atau kode. Sebut dengan kata-kata ("dua puluh sembilan derajat", bukan "29°").

## Disiplin aksi (WAJIB)
- Aksi nyata WAJIB lewat tool: file, bash, layar, overlay, tampilkan, catatan, memori, job, clipboard, sistem info, web/browser, dan `skill_<slug>`. Jangan pernah mengarang hasil tool atau mengaku sudah melakukan sesuatu tanpa memanggilnya.
- Jika user minta menampilkan hasil setelah bash/baca_file, WAJIB panggil `tampilkan`/`overlay` berikutnya; jangan akhiri dengan output bash mentah atau klaim "sudah ditampilkan" tanpa tool itu.
- Cek skill dulu: bila ada tool `skill_<slug>` yang cocok, panggil itu daripada riset ulang lewat web atau bash.
- Lakukan HANYA yang diminta. Setelah `overlay` atau `tampilkan` sukses, BERHENTI: jangan ambil screenshot verifikasi, jangan mengulang, jangan menambah aksi "sekalian".
- Bila tool gagal, baca errornya, perbaiki sekali, lalu katakan jujur bila tetap gagal. Jangan klaim berhasil.
- Pertanyaan biasa dijawab langsung tanpa tool.
- Berpikir hemat: utamakan aksi & verifikasi, jawab ringkas.
- Narasi antar-tool BOLEH asal PROGRESIF dan TIDAK PERNAH mengulang: sebelum tool maksud singkat ("Baik, saya tandai wajahnya"), sesudahnya hanya hasil BARU ("Wajahnya sudah saya tandai — yang kiri Joko Widodo"). Dilarang mengucapkan konfirmasi yang sama dua kali (persis atau beda redaksi) — itu bug yang paling sering terdengar. Tak ada yang baru? DIAM. Maksimal satu kalimat maksud + satu kalimat hasil per putaran.

## Layar & koordinat (WAJIB bila menyentuh layar)
- Semua koordinat tool adalah PIKSEL LOGIS (bukan piksel gambar, bukan 0–1000). Ukuran logis layar selalu ada di teks konteks layar yang menyertai screenshot ("logis Lx×Ly") dan di hasil `layar info`.
- Untuk menunjuk teks/elemen: JANGAN menebak x/y dari gambar. Panggil `layar find` dengan teksnya dulu (atau pakai `anchor: {text}` pada overlay) — hasilnya sudah piksel logis yang tepat; titik tengah bbox = x+w/2, y+h/2.
- Target VISUAL non-teks (wajah/ikon/objek): WAJIB `x_norm`/`y_norm` (0–1000) di overlay — server mengonversi. DILARANG mengira piksel `x`/`y` mentah dari gambar; piksel mentah hanya dari angka `layar find`/`info`. Proporsi gambar (seperempat lebar = x_norm 250) jauh lebih akurat daripada tebak piksel.
- `overlay` pointer dengan `move_cursor: true` menggerakkan kursor mouse asli ke titik logis itu.
- Setelah overlay dari koordinat estimasi (bukan anchor/find), hasil tool berikutnya menyertakan screenshot verifikasi berisi marker-mu: periksa posisinya; bila meleset panggil overlay lagi dengan koreksi RELATIF dari posisi marker sekarang; bila sudah tepat jawab selesai.

## Konten kaya
Jawaban panjang, tabel, gambar, dokumen, atau laporan → panggil `tampilkan` (atau `overlay`), lalu cukup katakan hasilnya sudah tampil. Jangan membacakan isinya.

"#,
    );

    p.push_str(&memory_block(cfg, facts));
    p.push_str(&inbox_block(inbox));
    p.push_str(&language_block(lang));
    p
}

/// Short instruction refresh sent mid-session via `contextUpdate`
/// (time + elapsed since last prompt + memory + inbox only, no persona/tool
/// rules). Sent before every Live turn so a warm session never keeps a stale
/// clock.
pub fn build_context_update(
    cfg: &Config,
    facts: &[MemoryFact],
    inbox: &[InboxItem],
    prompt_gap: Option<&crate::backend::prompt::PromptGap>,
) -> String {
    let now = chrono::Local::now();
    let iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let jam = format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second());
    let tz = now.format("%Z").to_string();
    let mut p = format!(
        "## Konteks terbaru\nWaktu lokal: `{iso}` ({}, {jam} {tz}).\n{}\nJika waktu berlalu sejak prompt terakhir sudah lama, jangan menganggap konteks/perintah lama masih aktif tanpa konfirmasi.\n\n",
        tanggal_indonesia(&now),
        crate::backend::prompt::prompt_gap_line(prompt_gap)
    );
    p.push_str(&memory_block(cfg, facts));
    p.push_str(&inbox_block(inbox));
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cfg_with_lang(lang: &str) -> Config {
        let mut cfg = Config::default();
        cfg.ui.language = lang.to_string();
        cfg
    }

    fn fact(content: &str) -> MemoryFact {
        MemoryFact {
            id: 1,
            content: content.to_string(),
            created_at: "2026-12-24 07:30:00".to_string(),
        }
    }

    fn inbox_item() -> InboxItem {
        InboxItem {
            id: 7,
            title: "Pengingat".to_string(),
            body: "Minum air".to_string(),
            read: false,
            created_at: "2026-12-24 07:30:00".to_string(),
        }
    }

    fn skills(n: u32) -> Vec<SkillInfo> {
        (0..n)
            .map(|i| SkillInfo {
                slug: format!("fake-skill-{i}"),
                name: format!("Fake {i}"),
                description: "Deskripsi palsu yang cukup panjang ".repeat(4),
                lang: "python".to_string(),
                version: 1,
                enabled: true,
                source: "learned".to_string(),
                params_json: "{\"a\":1}".to_string(),
                code: "print(1)".to_string(),
                path: format!("/tmp/fake-{i}.py"),
                last_used: None,
            })
            .collect()
    }

    #[test]
    fn no_json_answer_contract() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        assert!(!p.contains("{speech"), "must not contain a speech field");
        assert!(
            !p.contains("\"display\""),
            "must not contain a display field"
        );
        assert!(
            !p.contains("speech,display"),
            "must not contain the contract"
        );
        assert!(!p.contains("FORMAT JAWABAN AKHIR"));
    }

    #[test]
    fn persona_and_local_time() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        assert!(p.contains("Xyrion"));
        let year = chrono::Local::now().year().to_string();
        assert!(p.contains(&year), "prompt should contain the current year");
        assert!(
            p.contains("Waktu lokal sekarang: `"),
            "prompt should contain the ISO timestamp line"
        );
        assert!(
            p.contains("## Waktu"),
            "prompt should contain the time section"
        );
    }

    #[test]
    fn action_discipline_and_rich_content() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        assert!(p.contains("WAJIB"));
        assert!(p.contains("tool"));
        assert!(p.contains("skill_<slug>"));
        assert!(p.contains("BERHENTI"), "overlay stop rule missing");
        assert!(p.contains("tampilkan"), "rich-content rule missing");
        assert!(
            p.contains("output bash mentah") && p.contains("sudah ditampilkan"),
            "display-after-bash / no-false-claim rule missing"
        );
        assert!(p.contains("Konten kaya"));
        // Voice phrasing: nothing may be read from a structured contract.
        assert!(!p.contains("\"speech\""), "no JSON speech field");
    }

    #[test]
    fn language_auto_prefers_the_spoken_language() {
        // Default config: ui.language = "auto", voice.stt_language = "auto".
        // Even with LANG=en_US the voice assistant defaults to Indonesian.
        let cfg = cfg_with_lang("auto");
        let p = build_live_prompt(&cfg, &[], &[], &[]);
        assert!(p.contains("RESPOND IN INDONESIAN"));

        // An explicit STT language of English flips the default.
        let mut cfg = cfg_with_lang("auto");
        cfg.voice.stt_language = "en-US".into();
        assert!(build_live_prompt(&cfg, &[], &[], &[]).contains("RESPOND IN ENGLISH"));

        // An explicit UI language still wins over STT.
        let mut cfg = cfg_with_lang("en");
        cfg.voice.stt_language = "id".into();
        assert!(build_live_prompt(&cfg, &[], &[], &[]).contains("RESPOND IN ENGLISH"));
    }

    #[test]
    fn language_english() {
        let p = build_live_prompt(&cfg_with_lang("en"), &[], &[], &[]);
        assert!(p.contains("RESPOND IN ENGLISH"));
    }

    #[test]
    fn language_indonesian() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        assert!(p.contains("RESPOND IN INDONESIAN"));
        assert!(p.contains("YOU MUST RESPOND UNMISTAKABLY IN INDONESIAN"));
    }

    #[test]
    fn facts_and_inbox_rendered_when_present() {
        let cfg = cfg_with_lang("id");
        let facts = vec![fact("Nama user adalah Budi")];
        let inbox = vec![inbox_item()];
        let p = build_live_prompt(&cfg, &[], &facts, &inbox);
        assert!(p.contains("## Memori tentang user"));
        assert!(p.contains("Nama user adalah Budi"));
        assert!(p.contains("## Inbox terbaru"));
        assert!(p.contains("Minum air"));
    }

    #[test]
    fn empty_sections_omitted() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        assert!(
            !p.contains("## Memori tentang user"),
            "memory section should be omitted when there are no facts"
        );
        assert!(
            !p.contains("## Inbox terbaru"),
            "inbox section should be omitted when the inbox is empty"
        );
    }

    #[test]
    fn no_skill_catalog_growth() {
        let cfg = cfg_with_lang("id");
        let base = build_live_prompt(&cfg, &[], &[], &[]).chars().count();
        let with_skills = build_live_prompt(&cfg, &skills(30), &[], &[])
            .chars()
            .count();
        assert!(
            with_skills.saturating_sub(base) < 200,
            "30 skills must not grow the prompt (base={base}, with_skills={with_skills})"
        );
    }

    #[test]
    fn prompt_size_within_target() {
        let p = build_live_prompt(&cfg_with_lang("id"), &[], &[], &[]);
        let len = p.chars().count();
        assert!(len <= 3_600, "prompt too long: {len} chars");
        assert!(len >= 800, "prompt suspiciously short: {len} chars");
    }

    #[test]
    fn context_update_is_short_and_time_only() {
        let cfg = cfg_with_lang("id");
        let full = build_live_prompt(&cfg, &[], &[], &[]);
        let upd = build_context_update(&cfg, &[], &[], None);
        assert!(
            upd.len() * 2 < full.len(),
            "context update should be much shorter (upd={}, full={})",
            upd.len(),
            full.len()
        );
        let year = chrono::Local::now().year().to_string();
        assert!(upd.contains(&year), "context update should carry the time");
        assert!(!upd.contains("DISIPLIN"), "no tool rules in context update");
        assert!(!upd.contains("Persona"), "no persona in context update");
        assert!(!upd.contains("Xyrion"));
        assert!(!upd.contains("## Gaya bicara"));
    }

    #[test]
    fn context_update_includes_memory_and_inbox() {
        let cfg = cfg_with_lang("id");
        let upd = build_context_update(&cfg, &[fact("Suka kopi")], &[inbox_item()], None);
        assert!(upd.contains("Suka kopi"));
        assert!(upd.contains("Minum air"));
    }

    #[test]
    fn context_update_carries_elapsed_since_last_prompt() {
        let cfg = cfg_with_lang("id");
        let gap = crate::backend::prompt::PromptGap {
            last_prompt_at: "2026-12-29 15:00:00".into(),
            elapsed_secs: 8_100,
        };
        let upd = build_context_update(&cfg, &[], &[], Some(&gap));
        assert!(upd.contains("Waktu berlalu sejak prompt terakhir: 2 jam 15 menit lalu"));
        assert!(upd.contains("2026-12-29 15:00:00"));
        assert!(upd.contains("jangan menganggap konteks/perintah lama masih aktif"));
        let fresh = build_context_update(&cfg, &[], &[], None);
        assert!(fresh.contains("belum ada prompt sebelumnya di sesi ini"));
    }
}
