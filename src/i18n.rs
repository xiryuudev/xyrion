//! Tiny dependency-free internationalisation layer for the Xyrion UI.
//!
//! `Lang` is resolved from the `ui.language` config setting ("auto" falls back
//! to the system locale via `LC_ALL` / `LC_MESSAGES` / `LANG`). Every visible
//! label in the UI goes through [`t`]; both languages are kept in the single
//! `dict!` table below so a missing translation is a compile error.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Id,
}

impl Lang {
    /// Short code for the language ("en" / "id").
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Id => "id",
        }
    }

    /// Native display name.
    pub fn label(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Id => "Bahasa Indonesia",
        }
    }
}

/// Resolve the configured language setting into a concrete [`Lang`].
///
/// * `"id"` / `"en"` force that language.
/// * anything else (normally `"auto"`) inspects `LC_ALL`, `LC_MESSAGES`, then
///   `LANG`; a value starting with `"id"` selects Indonesian, everything else
///   selects English.
pub fn resolve(setting: &str) -> Lang {
    match setting.trim().to_ascii_lowercase().as_str() {
        "id" | "ind" | "indonesian" | "bahasa" | "bahasa indonesia" => Lang::Id,
        "en" | "eng" | "english" => Lang::En,
        _ => {
            for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
                if let Ok(value) = std::env::var(var) {
                    let value = value.trim().to_ascii_lowercase();
                    if value.is_empty() {
                        continue;
                    }
                    return if value.starts_with("id") {
                        Lang::Id
                    } else {
                        Lang::En
                    };
                }
            }
            Lang::En
        }
    }
}

macro_rules! dict {
    ($($key:literal => $en:literal | $id:literal),* $(,)?) => {
        /// Translate `key` into `lang`. Unknown keys return an empty string.
        pub fn t(lang: Lang, key: &str) -> &'static str {
            match lang {
                Lang::En => match key {
                    $($key => $en,)*
                    _ => "",
                },
                Lang::Id => match key {
                    $($key => $id,)*
                    _ => "",
                },
            }
        }
    };
}

dict! {
    // ── Window chrome ─────────────────────────────────────────────────────
    "minimize" => "Minimize" | "Perkecil",
    "close" => "Close" | "Tutup",
    "close_window" => "Close window" | "Tutup jendela",
    "collapse" => "Compact" | "Ringkas",
    "expand" => "Dashboard" | "Dasbor",
    "dashboard" => "Dashboard" | "Dasbor",
    "back" => "Back" | "Kembali",
    "save" => "Save" | "Simpan",
    "cancel" => "Cancel" | "Batal",
    "reset" => "Reset" | "Reset",
    "saved" => "Saved" | "Tersimpan",
    "add" => "Add" | "Tambah",
    "remove" => "Remove" | "Hapus",
    "delete" => "Delete" | "Hapus",
    "reload" => "Reload" | "Muat ulang",
    "run" => "Run" | "Jalankan",
    "open" => "Open" | "Buka",
    "dismiss" => "Dismiss" | "Tutup",
    "more" => "More" | "Lainnya",
    "none" => "None" | "Tidak ada",
    "on" => "on" | "aktif",
    "off" => "off" | "nonaktif",
    "enabled" => "Enabled" | "Aktif",
    "ok" => "OK" | "OK",

    // ── Assistant states ──────────────────────────────────────────────────
    "state_booting" => "Starting" | "Menyala",
    "state_idle" => "Idle" | "Siaga",
    "state_listening" => "Listening" | "Mendengarkan",
    "state_thinking" => "Thinking" | "Berpikir",
    "state_executing" => "Executing" | "Menjalankan",
    "state_speaking" => "Speaking" | "Berbicara",
    "state_awaiting_confirm" => "Needs approval" | "Butuh izin",
    "state_awaiting_input" => "Awaiting input" | "Menunggu input",
    "state_error" => "Error" | "Kesalahan",
    "state_offline" => "Offline" | "Luring",

    "hint_booting" => "Waking up the core…" | "Menyalakan inti…",
    "hint_idle" => "Press Mic, or run `xyrion trigger`" | "Tekan Mik, atau jalankan `xyrion trigger`",
    "hint_idle_idle" => "Ready when you are — press Mic" | "Siap saat kamu siap — tekan Mik",
    "hint_listening" => "Listening… speak now" | "Mendengarkan… silakan bicara",
    "hint_thinking" => "Thinking it through…" | "Sedang berpikir…",
    "hint_executing" => "Working on it…" | "Sedang mengerjakan…",
    "hint_speaking" => "Speaking…" | "Sedang berbicara…",
    "hint_awaiting" => "Waiting for your approval" | "Menunggu persetujuanmu",
    "hint_awaiting_input" => "Waiting for your input…" | "Menunggu input dari kamu…",
    "hint_error" => "Something went wrong" | "Ada yang tidak beres",
    "hint_offline" => "Offline — check connection or settings" | "Luring — periksa koneksi atau pengaturan",
    "hint_no_key" => "Set your API key in Settings" | "Atur API key di Pengaturan",
    "hint_no_key_short" => "API key missing" | "API key belum diatur",
    "hint_no_key_click" => "Click to open Settings" | "Klik untuk membuka Pengaturan",

    // ── Compact controls ──────────────────────────────────────────────────
    "btn_trigger" => "Mic" | "Mik",
    "btn_trigger_tip" => "Start listening" | "Mulai mendengarkan",
    "btn_stop" => "Stop" | "Berhenti",
    "btn_stop_tip" => "Stop speaking and cancel the current request" | "Hentikan ucapan dan batalkan permintaan saat ini",
    "btn_dashboard" => "Dashboard" | "Dasbor",
    "btn_dashboard_tip" => "Open the full dashboard" | "Buka dasbor penuh",
    "btn_new_chat" => "New chat" | "Obrolan baru",
    "btn_new_chat_tip" => "Start a fresh conversation" | "Mulai percakapan baru",
    "unread" => "unread" | "belum dibaca",
    "new" => "new" | "baru",
    "jobs_active" => "jobs active" | "job aktif",
    "jobs_active_one" => "job active" | "job aktif",
    "self_test_ok" => "SELF TEST OK" | "UJI MANDIRI OK",

    // ── Tabs ──────────────────────────────────────────────────────────────
    "tab_chat" => "Chat" | "Obrolan",
    "tab_activity" => "Activity" | "Aktivitas",
    "tab_skills" => "Skills" | "Skill",
    "tab_diff" => "Diff" | "Diff",
    "tab_memory" => "Memory" | "Memori",
    "tab_inbox" => "Inbox" | "Inbox",
    "tab_settings" => "Settings" | "Pengaturan",
    "tab_chat_sub" => "Talk to Xyrion by text or voice" | "Bicara dengan Xyrion lewat teks atau suara",
    "tab_activity_sub" => "Every step the assistant takes, live" | "Semua langkah asisten, langsung",
    "tab_skills_sub" => "Abilities the assistant has learned and can grow" | "Kemampuan yang dipelajari dan bisa dikembangkan asisten",
    "tab_diff_sub" => "Every file the assistant changed — rollback any time" | "Semua file yang diubah asisten — bisa dikembalikan kapan saja",
    "tab_memory_sub" => "Facts, preferences and usage across conversations" | "Fakta, preferensi, dan pemakaian lintas percakapan",
    "tab_inbox_sub" => "Silent results from background jobs and proactive suggestions" | "Hasil senyap dari job latar dan saran proaktif",
    "tab_settings_sub" => "Everything is saved to config.toml — no restart needed" | "Semua disimpan ke config.toml — tanpa perlu restart",

    // ── Chat ──────────────────────────────────────────────────────────────
    "chat_empty_title" => "Start a conversation" | "Mulai percakapan",
    "chat_empty_body" => "Type a message below or press Mic. Xyrion answers by voice and keeps the full detail here." | "Ketik pesan di bawah atau tekan Mik. Xyrion menjawab lewat suara dan detail lengkapnya ada di sini.",
    "chat_input_hint" => "Ask anything…  (Enter to send, Shift+Enter for a new line)" | "Tanya apa saja…  (Enter kirim, Shift+Enter baris baru)",
    "chat_input_hint_listening" => "Listening… speak now, or press Enter to send the spoken transcript" | "Mendengarkan… bicara sekarang, atau tekan Enter untuk mengirim hasil suara",
    "chat_send" => "Send" | "Kirim",
    "chat_send_tip" => "Send message (Enter)" | "Kirim pesan (Enter)",
    "chat_send_voice" => "Send voice" | "Kirim suara",
    "chat_send_voice_tip" => "Stop recording and send the spoken transcript (Enter)" | "Hentikan rekaman dan kirim hasil transkrip suara (Enter)",
    "chat_you" => "You" | "Kamu",
    "chat_assistant" => "Xyrion" | "Xyrion",
    "chat_system" => "System" | "Sistem",
    "chat_steps" => "steps" | "langkah",
    "chat_steps_one" => "step" | "langkah",
    "chat_thinking" => "Thinking…" | "Berpikir…",
    "chat_talking" => "Speaking…" | "Sedang bicara…",
    "chat_listening" => "Listening…" | "Mendengarkan…",
    "chat_working" => "Working…" | "Sedang bekerja…",
    "chat_awaiting" => "Waiting for your approval…" | "Menunggu persetujuanmu…",
    "chat_error_badge" => "Error" | "Galat",
    "chat_you_hint" => "Reply by voice or type below" | "Balas lewat suara atau ketik di bawah",
    "chat_session" => "Session" | "Sesi",
    "chat_steps_tip" => "Full step details are in Activity" | "Detail tiap langkah ada di Aktivitas",

    // ── Activity ──────────────────────────────────────────────────────────
    "act_filter_all" => "All" | "Semua",
    "act_filter" => "Filter by kind" | "Saring jenis",
    "act_empty_title" => "Nothing here yet" | "Belum ada apa-apa",
    "act_empty_body" => "Activity appears as the assistant wakes, listens, thinks and works. Every tool call, LLM request and file change lands here." | "Aktivitas muncul saat asisten bangun, mendengar, berpikir, dan bekerja. Setiap panggilan tool, permintaan LLM, dan perubahan file tercatat di sini.",
    "act_count" => "entries" | "entri",
    "act_count_one" => "entry" | "entri",
    "act_detail" => "Details" | "Detail",
    "act_ok" => "ok" | "ok",
    "act_failed" => "failed" | "gagal",
    "act_no_detail" => "No extra detail for this step." | "Tidak ada detail tambahan untuk langkah ini.",
    "kind_wake" => "wake" | "bangun",
    "kind_stt" => "speech" | "suara",
    "kind_llm" => "llm" | "llm",
    "kind_tool" => "tool" | "tool",
    "kind_bash" => "bash" | "bash",
    "kind_web" => "web" | "web",
    "kind_skill" => "skill" | "skill",
    "kind_file" => "file" | "file",
    "kind_tts" => "voice" | "suara",
    "kind_job" => "job" | "job",
    "kind_memory" => "memory" | "memori",
    "kind_system" => "system" | "sistem",
    "kind_error" => "error" | "galat",
    "kind_inbox" => "inbox" | "inbox",
    "kind_confirm" => "confirm" | "izin",

    // ── Skills ────────────────────────────────────────────────────────────
    "skills_empty_title" => "No skills yet" | "Belum ada skill",
    "skills_empty_body" => "Skills are auto-created and updated by the assistant when it finds a repeatable task. Ask it to do something twice and it may learn a skill." | "Skill dibuat dan diperbarui otomatis oleh asisten saat menemukan tugas berulang. Minta hal yang sama dua kali dan ia mungkin mempelajarinya.",
    "skills_hint" => "Skills are auto-created and updated by the assistant. Full skill instructions live in the README." | "Skill dibuat dan diperbarui otomatis oleh asisten. Panduan lengkap ada di README.",
    "skills_select" => "Select a skill to inspect its manifest, code and test playground." | "Pilih skill untuk melihat manifest, kode, dan playground ujinya.",
    "skills_enabled" => "Enabled" | "Aktif",
    "skills_disabled" => "Disabled" | "Nonaktif",
    "skills_version" => "Version" | "Versi",
    "skills_lang" => "Language" | "Bahasa",
    "skills_source" => "Source" | "Sumber",
    "skills_last_used" => "Last used" | "Terakhir dipakai",
    "skills_never" => "never" | "belum pernah",
    "skills_path" => "Path" | "Lokasi",
    "skills_description" => "Description" | "Deskripsi",
    "skills_params" => "Parameters (JSON)" | "Parameter (JSON)",
    "skills_params_empty" => "No parameters" | "Tanpa parameter",
    "skills_code" => "Code" | "Kode",
    "skills_code_empty" => "No source code attached to this skill." | "Skill ini tidak punya kode sumber.",
    "skills_test" => "Test run" | "Uji coba",
    "skills_test_args" => "Test args (JSON)" | "Argumen uji (JSON)",
    "skills_run_test" => "Run test" | "Jalankan uji",
    "skills_test_hint" => "Runs the skill with this JSON on stdin; the result lands in Activity." | "Menjalankan skill dengan JSON ini di stdin; hasilnya muncul di Aktivitas.",
    "skills_test_invalid" => "Args must be a valid JSON object, e.g. {\"kota\": \"Jakarta\"}." | "Argumen harus objek JSON yang valid, mis. {\"kota\": \"Jakarta\"}.",
    "skills_test_sent" => "Test started for" | "Uji dimulai untuk",
    "skills_loaded" => "skills loaded" | "skill dimuat",
    "skills_loaded_one" => "skill loaded" | "skill dimuat",

    // ── Diff ──────────────────────────────────────────────────────────────
    "diff_empty_title" => "No changes yet" | "Belum ada perubahan",
    "diff_empty_body" => "When the assistant writes or edits a file, the unified diff shows up here and can be rolled back." | "Saat asisten menulis atau mengubah file, unified diff-nya muncul di sini dan bisa dikembalikan.",
    "diff_rollback" => "Rollback" | "Kembalikan",
    "diff_rolled_back" => "rolled back" | "dikembalikan",
    "diff_source" => "Source" | "Sumber",
    "diff_original" => "New file" | "File baru",
    "diff_changes" => "changes" | "perubahan",
    "diff_changes_one" => "change" | "perubahan",
    "diff_rollback_tip" => "Restore the file to its state before this change" | "Kembalikan file ke kondisi sebelum perubahan ini",
    "diff_no_code" => "No diff content was recorded for this change." | "Tidak ada isi diff yang tercatat untuk perubahan ini.",

    // ── Memory ────────────────────────────────────────────────────────────
    "memory_add_ph" => "Add a fact… e.g. “I prefer short answers”" | "Tambah fakta… mis. “Aku lebih suka jawaban singkat”",
    "memory_add" => "Add fact" | "Tambah fakta",
    "memory_facts" => "Facts" | "Fakta",
    "memory_notes" => "Quick notes" | "Catatan cepat",
    "memory_empty_facts" => "No facts yet. The assistant extracts them automatically after conversations, or you can add one above." | "Belum ada fakta. Asisten mengekstraknya otomatis setelah percakapan, atau tambahkan sendiri di atas.",
    "memory_empty_notes" => "No notes yet. Ask the assistant to save a quick note." | "Belum ada catatan. Minta asisten menyimpan catatan cepat.",
    "memory_usage" => "Usage" | "Pemakaian",
    "memory_usage_requests" => "Requests" | "Permintaan",
    "memory_usage_prompt" => "Prompt tokens" | "Token prompt",
    "memory_usage_completion" => "Completion tokens" | "Token jawaban",
    "memory_usage_total" => "Total tokens" | "Total token",
    "memory_facts_count" => "facts" | "fakta",
    "memory_facts_one" => "fact" | "fakta",
    "memory_notes_count" => "notes" | "catatan",
    "memory_delete_tip" => "Forget this" | "Lupakan ini",
    "memory_created" => "since" | "sejak",

    // ── Inbox & jobs ──────────────────────────────────────────────────────
    "inbox_empty_title" => "Inbox is empty" | "Inbox kosong",
    "inbox_empty_body" => "Background jobs never speak unless you wake the assistant; their results land here quietly." | "Job latar tidak pernah bersuara kecuali kamu memanggil asisten; hasilnya masuk ke sini dengan tenang.",
    "inbox_unread" => "unread" | "belum dibaca",
    "inbox_read" => "read" | "dibaca",
    "inbox_mark_read" => "Mark as read" | "Tandai dibaca",
    "inbox_clear_all" => "Clear all" | "Hapus semua",
    "inbox_jobs" => "Scheduled jobs" | "Job terjadwal",
    "inbox_jobs_hint" => "Jobs run silently in the background. Output goes to the Inbox — never to voice — unless you ask the assistant about it." | "Job berjalan senyap di latar. Hasilnya masuk Inbox — tidak pernah ke suara — kecuali kamu bertanya pada asisten.",
    "inbox_jobs_empty" => "No scheduled jobs. Ask the assistant for a timer, reminder or routine." | "Belum ada job terjadwal. Minta asisten membuat timer, pengingat, atau rutinitas.",
    "inbox_job_next" => "next" | "berikutnya",
    "inbox_job_every" => "every" | "tiap",
    "inbox_job_once" => "one-shot" | "sekali",
    "inbox_job_paused" => "paused" | "jeda",
    "inbox_run_now" => "Run now" | "Jalankan sekarang",
    "inbox_run_now_tip" => "Run this job immediately in the background" | "Jalankan job ini sekarang juga di latar",
    "inbox_delete_job_tip" => "Delete this job" | "Hapus job ini",
    "inbox_job_kind" => "Kind" | "Jenis",
    "inbox_job_prompt" => "Task" | "Tugas",
    "inbox_count" => "items" | "item",

    // ── Confirm modal ─────────────────────────────────────────────────────
    "confirm_title" => "Approval needed" | "Butuh persetujuan",
    "confirm_subtitle" => "The assistant wants to run an action that needs your permission." | "Asisten ingin menjalankan aksi yang butuh izinmu.",
    "confirm_category" => "Category" | "Kategori",
    "confirm_detail" => "Action details" | "Detail aksi",
    "confirm_approve" => "Approve" | "Setujui",
    "confirm_reject" => "Reject" | "Tolak",
    "confirm_key_hint" => "Enter = approve · Esc = reject" | "Enter = setujui · Esc = tolak",
    "confirm_pending_other" => "Another confirmation is waiting" | "Masih ada konfirmasi lain menunggu",

    // ── Settings: shared ──────────────────────────────────────────────────
    "settings_save" => "Save changes" | "Simpan perubahan",
    "settings_saved" => "Settings saved" | "Pengaturan tersimpan",
    "settings_save_failed" => "Could not save config" | "Gagal menyimpan config",
    "settings_reload" => "Reload from disk" | "Muat ulang dari disk",
    "settings_reloaded" => "Reloaded config from disk" | "Config dimuat ulang dari disk",
    "settings_reload_failed" => "Could not load config" | "Gagal memuat config",
    "settings_config_path" => "Config file" | "File config",
    "settings_language_note" => "Language changes apply from the saved config: press Save and the UI switches immediately." | "Perubahan bahasa berlaku dari config tersimpan: tekan Simpan dan UI langsung berganti.",
    "settings_dirty" => "Unsaved changes" | "Ada perubahan belum disimpan",
    "settings_clean" => "All changes saved" | "Semua perubahan tersimpan",
    "settings_reset_defaults" => "Reset to defaults" | "Kembalikan ke default",
    "settings_reset_confirm" => "Reset the whole draft to defaults? This does not save until you press Save." | "Kembalikan seluruh draf ke default? Belum tersimpan sampai kamu menekan Simpan.",
    "settings_reset_done" => "Draft reset to defaults — press Save to apply." | "Draf dikembalikan ke default — tekan Simpan untuk menerapkan.",
    "settings_save_note" => "Saving writes config.toml and tells the backend to reload settings." | "Menyimpan menulis config.toml dan meminta backend memuat ulang pengaturan.",
    "settings_apply_window" => "Window placement is applied when you save." | "Posisi jendela diterapkan saat kamu menyimpan.",

    // ── Settings section headings ─────────────────────────────────────────
    "sec_appearance" => "Appearance" | "Tampilan",
    "sec_ai" => "AI / LLM" | "AI / LLM",
    "sec_voice" => "Voice" | "Suara",
    "sec_permissions" => "Permissions" | "Izin",
    "sec_workspace" => "Workspace" | "Ruang kerja",
    "sec_skills_memory" => "Skills, memory & jobs" | "Skill, memori & job",
    "sec_mcp" => "MCP servers" | "Server MCP",

    // ── Settings: appearance ──────────────────────────────────────────────
    "set_language" => "Language" | "Bahasa",
    "lang_auto" => "Auto (system locale)" | "Otomatis (locale sistem)",
    "lang_en" => "English" | "English",
    "lang_id" => "Bahasa Indonesia" | "Bahasa Indonesia",
    "set_orb_preset" => "Orb preset" | "Preset orb",
    "preset_plasma" => "Plasma orb" | "Orb plasma",
    "preset_reactor" => "Reactor rings" | "Cincin reaktor",
    "preset_particles" => "Particle sphere" | "Bola partikel",
    "preset_plasma_short" => "plasma" | "plasma",
    "preset_reactor_short" => "reactor" | "reaktor",
    "preset_particles_short" => "particles" | "partikel",
    "set_accent" => "Accent color" | "Warna aksen",
    "set_accent_hint" => "#rrggbb" | "#rrggbb",
    "set_accent_invalid" => "Invalid hex — the orb falls back to #22d3ee until fixed." | "Hex tidak valid — orb memakai #22d3ee sampai diperbaiki.",
    "set_intensity" => "Effect intensity" | "Intensitas efek",
    "set_window_mode" => "Startup window mode" | "Mode jendela saat mulai",
    "set_window_mode_hint" => "Applied on next launch. The Compact button always switches instantly." | "Berlaku saat peluncuran berikutnya. Tombol Ringkas selalu berganti seketika.",
    "mode_compact" => "Compact orb" | "Orb ringkas",
    "mode_full" => "Full dashboard" | "Dasbor penuh",
    "set_always_on_top" => "Always on top" | "Selalu di atas",
    "set_compact_size" => "Compact window size" | "Ukuran jendela ringkas",
    "set_compact_size_hint" => "300–700 px" | "300–700 px",
    "set_orb_preview" => "Live preview" | "Pratinjau langsung",

    // ── Settings: AI ──────────────────────────────────────────────────────
    "set_active_profile" => "Active profile" | "Profil aktif",
    "set_profiles" => "Profiles" | "Profil",
    "set_add_profile" => "Add profile" | "Tambah profil",
    "set_remove_profile" => "Remove" | "Hapus",
    "set_profile_name" => "Name" | "Nama",
    "set_profile_base_url" => "Base URL" | "Base URL",
    "set_profile_api_key" => "API key" | "API key",
    "set_show_key" => "Show key" | "Tampilkan key",
    "set_hide_key" => "Hide key" | "Sembunyikan key",
    "set_profile_model" => "Model" | "Model",
    "set_profile_temperature" => "Temperature" | "Temperature",
    "set_profile_max_tokens" => "Max output tokens" | "Maks token output",
    "set_profile_tools" => "Supports tools" | "Dukung tools",
    "set_profile_caps" => "Capabilities" | "Kemampuan",
    "set_profile_vision" => "Supports vision" | "Dukung visi",
    "set_profile_active_badge" => "active" | "aktif",
    "set_profile_key_env_hint" => "Leave empty to read the key from the environment (DEEPSEEK_API_KEY / XYRION_API_KEY)." | "Kosongkan untuk membaca key dari environment (DEEPSEEK_API_KEY / XYRION_API_KEY).",
    "set_profile_last" => "At least one profile is required." | "Minimal satu profil diperlukan.",
    "set_profile_new_name" => "profile" | "profil",
    "set_profile_untitled" => "Profile" | "Profil",
    "set_api_key_missing" => "No API key for the active profile yet — add one below or set DEEPSEEK_API_KEY." | "Belum ada API key untuk profil aktif — tambahkan di bawah atau set DEEPSEEK_API_KEY.",
    "set_llm_limits" => "Limits" | "Batas",
    "set_max_tool_iterations" => "Max tool iterations" | "Maks iterasi tool",
    "set_history_limit" => "History limit" | "Batas riwayat",
    "set_request_timeout" => "Request timeout (s)" | "Timeout permintaan (dtk)",
    "set_max_tool_iterations_hint" => "Click the number to type any value (1–10000; default 12). Runtime honors up to 10000 rounds." | "Klik angkanya untuk mengetik bebas (1–10000; default 12). Runtime memakai sampai 10.000 putaran.",
    "set_request_timeout_hint" => "Click the number to type any value (5–86400 s = 24 hours; default 120). Memory extraction caps at 600 s." | "Klik angkanya untuk mengetik bebas (5–86.400 dtk = 24 jam; default 120). Ekstraksi memori dibatasi 600 dtk.",
    "set_llm_limits_hint" => "Both fields accept free typed input — no tiny slider cap: tool iterations 1–10000, request timeout 5–86400 s (24 h)." | "Kedua kolom menerima ketikan bebas — tanpa batas kecil: iterasi tool 1–10.000, timeout permintaan 5–86.400 dtk (24 jam).",
    "set_temperature_hint" => "0.0 = focused · 1.0 = creative" | "0.0 = fokus · 1.0 = kreatif",

    // ── Settings: voice ───────────────────────────────────────────────────
    "set_voice_enabled" => "Voice mode" | "Mode suara",
    "set_voice_hint" => "Speech-to-text with Whisper and text-to-speech with Google Translate (free, online), online Edge voices, or local Piper. The catalog below shows what is installed or downloadable; wake word uses Whisper tiny + VAD." | "Speech-to-text dengan Whisper dan text-to-speech dengan Google Translate (gratis, online), suara Edge online, atau Piper lokal. Katalog di bawah menunjukkan apa yang terpasang atau bisa diunduh; wake word memakai Whisper tiny + VAD.",
    "set_stt_model" => "STT model path" | "Path model STT",
    "set_stt_language" => "STT language" | "Bahasa STT",
    "set_stt_auto" => "Auto-detect" | "Deteksi otomatis",
    "set_stt_initial_prompt" => "STT initial prompt" | "Prompt awal STT",
    "set_tts_binary" => "Legacy Piper binary" | "Binary Piper lama",
    "set_tts_model" => "Legacy Piper voice model" | "Model suara Piper lama",
    "set_tts_speed" => "Speech speed" | "Kecepatan bicara",
    "set_volume" => "Volume" | "Volume",
    "set_audio_section" => "Audio & wake word" | "Audio & wake word",
    "set_input_device" => "Input device" | "Perangkat input",
    "set_output_device" => "Output device" | "Perangkat output",
    "set_device_default" => "System default" | "Default sistem",
    "set_vad_threshold" => "VAD threshold (min; auto-lifts above mic noise)" | "Ambang VAD (min; otomatis naik di atas noise mic)",
    "set_silence_ms" => "Silence (ms)" | "Keheningan (ms)",
    "set_max_record_ms" => "Max record (ms)" | "Maks rekam (ms)",
    "set_follow_up_ms" => "Follow-up window (ms)" | "Jendela lanjutan (ms)",
    "set_wake_enabled" => "Wake word detection" | "Deteksi wake word",
    "set_wake_phrase" => "Wake phrase" | "Frasa wake",
    "set_wake_model" => "Wake Whisper model path" | "Path model Whisper wake",
    "set_wake_threshold" => "Wake match threshold" | "Ambang cocok wake",
    "set_barge_in" => "Barge-in (interrupt speech)" | "Barge-in (potong ucapan)",
    "set_wake_section" => "Active wake (Whisper tiny + VAD)" | "Wake aktif (Whisper tiny + VAD)",
    "set_wake_note" => "Wake detection is active in this build: the mic is monitored with VAD, short windows are transcribed with Whisper tiny, and the result is fuzzy-matched against the wake phrase. An empty model path uses ggml-tiny-q5_1.bin under ~/.local/share/xyrion/models." | "Deteksi wake aktif di build ini: mikrofon dipantau dengan VAD, jendela pendek ditranskripsi dengan Whisper tiny, lalu hasilnya dicocokkan secara fuzzy dengan frasa wake. Path model kosong memakai ggml-tiny-q5_1.bin di ~/.local/share/xyrion/models.",

    // ── Settings: permissions ─────────────────────────────────────────────
    "perm_intro" => "Auto runs without asking, Confirm asks for approval first, Block disables the category." | "Auto langsung jalan, Konfirmasi minta izin dulu, Blokir menonaktifkan kategori.",
    "perm_auto" => "Auto" | "Auto",
    "perm_confirm" => "Confirm" | "Konfirmasi",
    "perm_block" => "Block" | "Blokir",
    "perm_auto_desc" => "No confirmation" | "Tanpa konfirmasi",
    "perm_confirm_desc" => "Ask first" | "Tanya dulu",
    "perm_block_desc" => "Disabled" | "Dinonaktifkan",
    "perm_file_read" => "Read files" | "Baca file",
    "perm_file_write" => "Write / edit files" | "Tulis / ubah file",
    "perm_bash" => "Shell / bash" | "Shell / bash",
    "perm_web" => "Web (search, fetch, crawl)" | "Web (cari, ambil, crawl)",
    "perm_browser" => "Browser automation" | "Otomasi browser",
    "perm_screenshot" => "Screenshot" | "Tangkapan layar",
    "perm_skill_run" => "Run skills" | "Jalankan skill",
    "perm_skill_manage" => "Create / update skills" | "Buat / perbarui skill",
    "perm_system" => "System info & control" | "Info & kontrol sistem",
    "perm_jobs" => "Schedule jobs" | "Jadwalkan job",
    "perm_safety_note" => "bash is not a sandbox — the default is Confirm for a reason. Sensitive paths stay blocked for file and shell tools." | "bash bukan sandbox — default-nya Konfirmasi karena alasan itu. Folder sensitif tetap diblokir untuk tool file dan shell.",

    // ── Settings: workspace ───────────────────────────────────────────────
    "set_workspace_root" => "Working directory" | "Direktori kerja",
    "set_workspace_root_hint" => "Use ~ for home. The assistant works here unless a task says otherwise." | "Pakai ~ untuk home. Asisten bekerja di sini kecuali tugas menyebut lain.",
    "set_sensitive_paths" => "Sensitive paths (one per line)" | "Folder sensitif (satu per baris)",
    "set_sensitive_paths_hint" => "Blocked for file and shell tools. ~ expands to your home directory." | "Diblokir untuk tool file dan shell. ~ mengembang ke direktori home.",
    "set_bash_timeout" => "Bash timeout (s)" | "Timeout bash (dtk)",
    "set_max_output" => "Max output chars" | "Maks karakter output",

    // ── Settings: skills / memory / jobs ──────────────────────────────────
    "set_skills_auto_create" => "Auto-create skills" | "Buat skill otomatis",
    "set_skills_auto_update" => "Auto-update skills" | "Perbarui skill otomatis",
    "set_skills_timeout" => "Skill timeout (s)" | "Timeout skill (dtk)",
    "set_skills_note" => "Auto-created and updated skills always produce a diff and an activity entry, and can be rolled back from the Diff tab." | "Skill yang dibuat/diperbarui otomatis selalu menghasilkan diff dan catatan aktivitas, serta bisa dikembalikan dari tab Diff.",
    "set_memory_enabled" => "Long-term memory" | "Memori jangka panjang",
    "set_memory_auto_extract" => "Auto-extract facts" | "Ekstrak fakta otomatis",
    "set_memory_max_prompt_facts" => "Max facts in prompt" | "Maks fakta di prompt",
    "set_jobs_enabled" => "Background jobs" | "Job latar",
    "set_jobs_poll" => "Job poll interval (ms)" | "Interval polling job (ms)",

    // ── Settings: MCP ─────────────────────────────────────────────────────
    "set_mcp_hint" => "donsetch and bladebro are auto-detected in ~/.cargo/bin. An empty allowlist exposes every tool the server offers." | "donsetch dan bladebro terdeteksi otomatis di ~/.cargo/bin. Allowlist kosong mengekspos semua tool dari server.",
    "set_mcp_add" => "Add server" | "Tambah server",
    "set_mcp_empty" => "No MCP servers configured yet." | "Belum ada server MCP.",
    "set_mcp_name" => "Name" | "Nama",
    "set_mcp_command" => "Command" | "Perintah",
    "set_mcp_args" => "Args (space-separated)" | "Argumen (pisahkan spasi)",
    "set_mcp_enabled" => "Enabled" | "Aktif",
    "set_mcp_allowlist" => "Allowlist (comma-separated)" | "Allowlist (pisahkan koma)",
    "set_mcp_allow_hint" => "empty = all tools" | "kosong = semua tool",
    "set_mcp_new_name" => "server" | "server",

    // ── Settings: tray / window behavior (v0.2) ───────────────────────────
    "set_tray_enabled" => "System tray icon" | "Ikon system tray",
    "set_tray_enabled_hint" => "Keep a StatusNotifierItem tray icon while Xyrion runs." | "Tampilkan ikon tray StatusNotifierItem selama Xyrion berjalan.",
    "set_close_to_tray" => "Close to tray" | "Tutup ke tray",
    "set_close_to_tray_hint" => "Closing the window hides it to the tray instead of quitting." | "Menutup jendela menyembunyikannya ke tray, bukan keluar.",
    "set_minimize_to_tray" => "Minimize to tray" | "Minimalkan ke tray",
    "set_minimize_to_tray_hint" => "Minimizing the window hides it to the tray." | "Meminimalkan jendela menyembunyikannya ke tray.",
    "set_start_hidden" => "Start hidden in tray" | "Mulai tersembunyi di tray",
    "set_start_hidden_hint" => "Launch without showing the window; the wake word, tray menu, or `xyrion trigger` shows it." | "Mulai tanpa menampilkan jendela; wake word, menu tray, atau `xyrion trigger` menampilkannya.",
    "set_tray_note" => "Tray behavior requires a StatusNotifierItem host. If the tray cannot start, Xyrion stays visible and closing the window quits normally." | "Perilaku tray membutuhkan host StatusNotifierItem. Jika tray gagal dimulai, Xyrion tetap terlihat dan menutup jendela keluar seperti biasa.",

    // ── Settings: AI / model catalog (v0.2) ───────────────────────────────
    "set_profile_fetch_models" => "Fetch models" | "Ambil model",
    "set_profile_fetching" => "Fetching models…" | "Mengambil model…",
    "set_profile_fetch_hint" => "Fetch models uses the draft Base URL and API key — no need to save first. Picking a model fills only the metadata the provider reports." | "Ambil model memakai Base URL dan API key dari draf — belum perlu disimpan. Memilih model hanya mengisi metadata yang dilaporkan penyedia.",
    "set_profile_model_current" => "(current)" | "(saat ini)",
    "set_profile_model_none" => "Select a model…" | "Pilih model…",
    "set_profile_fetch_error" => "Could not fetch models" | "Gagal mengambil model",
    "set_profile_context_window" => "Context window" | "Jendela konteks",
    "set_profile_context_window_hint" => "Total context (input + output) in tokens. 0 = unknown." | "Total konteks (input + output) dalam token. 0 = tidak diketahui.",
    "set_profile_context_unknown" => "unknown" | "tidak diketahui",
    "set_profile_max_output_hint" => "Upper limit for one reply. Filled from the model catalog when known." | "Batas atas satu balasan. Diisi dari katalog model jika diketahui.",
    "set_profile_max_input" => "Max input ≈ context − output" | "Maks input ≈ konteks − output",
    "set_profile_max_input_hint" => "Derived read-only estimate: context window minus max output tokens." | "Perkiraan turunan hanya-baca: jendela konteks dikurangi maks token output.",
    "set_profile_max_input_unknown" => "Unknown — set the context window first" | "Tidak diketahui — isi jendela konteks dulu",
    "set_profile_reasoning" => "Reasoning effort" | "Tingkat penalaran",
    "set_profile_reasoning_hint" => "Sent to providers that support reasoning effort. Auto leaves it to the model." | "Dikirim ke penyedia yang mendukung reasoning effort. Auto diserahkan ke model.",
    "set_profile_reasoning_auto" => "Auto" | "Auto",
    "set_effort_low" => "Low" | "Rendah",
    "set_effort_medium" => "Medium" | "Sedang",
    "set_effort_high" => "High" | "Tinggi",
    "set_effort_max" => "Max" | "Maks",
    "unit_tokens" => "tokens" | "token",

    // ── Settings: voice (v0.2) ────────────────────────────────────────────
    "set_voice_default" => "Default voice" | "Suara default",
    "set_voice_default_hint" => "Used for speech unless a per-language mapping or the answer's language picks another voice. `google:auto` follows the answer's language." | "Dipakai untuk ucapan kecuali mapping per-bahasa atau bahasa jawaban memilih suara lain. `google:auto` mengikuti bahasa jawaban.",
    "set_voice_none" => "None — use legacy Piper model" | "Tidak ada — pakai model Piper lama",
    "set_voice_current_missing" => "(current, not in catalog)" | "(saat ini, tidak ada di katalog)",
    "set_voice_status_installed" => "installed" | "terpasang",
    "set_voice_status_local" => "installed (local)" | "terpasang (lokal)",
    "set_voice_status_available" => "not installed" | "belum terpasang",
    "set_voice_status_missing" => "not installed" | "belum terpasang",
    "set_voice_status_edge_ready" => "edge-tts ready" | "edge-tts siap",
    "set_voice_status_edge_missing" => "needs edge-tts" | "butuh edge-tts",
    "set_voice_status_google_ready" => "Google online ready" | "Google online siap",
    "set_voice_status_google_missing" => "needs ffmpeg + internet" | "butuh ffmpeg + internet",
    "set_voice_not_installed_warn" => "Selected default voice is not installed yet — download it from the catalog below or pick another voice." | "Suara default yang dipilih belum terpasang — unduh dari katalog di bawah atau pilih suara lain.",
    "set_voice_not_installed_edge" => "The selected Edge voice needs `edge-tts` (plus ffmpeg and internet). Install it or pick another voice." | "Suara Edge yang dipilih membutuhkan `edge-tts` (plus ffmpeg dan internet). Pasang dulu atau pilih suara lain.",
    "set_voice_not_installed_google" => "The selected Google voice needs ffmpeg and an internet connection. Install ffmpeg (./install.sh) or pick another voice." | "Suara Google yang dipilih membutuhkan ffmpeg dan koneksi internet. Pasang ffmpeg (./install.sh) atau pilih suara lain.",
    "set_voice_unknown_warn" => "This voice id is not in the catalog; Xyrion will try to use it as-is." | "ID suara ini tidak ada di katalog; Xyrion akan mencoba memakainya apa adanya.",
    "set_voice_provider_info" => "Selected provider" | "Penyedia terpilih",
    "set_voice_provider_piper" => "Piper — local, offline" | "Piper — lokal, offline",
    "set_voice_provider_edge" => "Edge — online, needs edge-tts + ffmpeg" | "Edge — online, butuh edge-tts + ffmpeg",
    "set_voice_provider_google" => "Google Translate — online, free, no API key (needs ffmpeg + internet)" | "Google Translate — online, gratis, tanpa API key (butuh ffmpeg + internet)",
    "set_voice_provider_legacy" => "Legacy Piper model path (tts_model)" | "Path model Piper lama (tts_model)",
    "set_voice_fallback_hint" => "Online voices fall back automatically: Google → Edge → local Piper. Local Piper is used directly when selected." | "Suara online otomatis beralih: Google → Edge → Piper lokal. Piper lokal dipakai langsung bila dipilih.",
    "set_voice_lang_voices" => "Per-language voices" | "Suara per bahasa",
    "set_voice_lang_hint" => "Automatic per-language voice: Xyrion reads `lang` from the AI's structured answer and uses the matching mapping, falling back to the default voice. Use * as a catch-all; `id` also matches `id-ID`. `google:auto` follows the answer's language." | "Suara otomatis per bahasa: Xyrion membaca `lang` dari jawaban terstruktur AI lalu memakai mapping yang cocok, jatuh ke suara default bila tidak ada. Pakai * untuk semua; `id` juga cocok dengan `id-ID`. `google:auto` mengikuti bahasa jawaban.",
    "set_voice_lang_empty" => "No per-language mappings yet." | "Belum ada mapping per bahasa.",
    "set_voice_lang_code_hint" => "lang code (id, en, *)" | "kode bahasa (id, en, *)",
    "set_voice_add_mapping" => "Add mapping" | "Tambah mapping",
    "set_voice_remove_mapping" => "Remove mapping" | "Hapus mapping",
    "set_voice_catalog" => "Voice catalog" | "Katalog suara",
    "set_voice_catalog_hint" => "Install or download voices here. Piper voices download locally; Google and Edge voices use online services (Google Translate TTS / edge-tts)." | "Pasang atau unduh suara di sini. Suara Piper diunduh lokal; suara Google dan Edge memakai layanan online (Google Translate TTS / edge-tts).",
    "set_voice_catalog_missing" => "Voice catalog is empty — save settings to refresh it." | "Katalog suara kosong — simpan pengaturan untuk memperbaruinya.",
    "set_voice_download" => "Download" | "Unduh",
    "set_voice_google_hint" => "Google entries use the free Google Translate TTS service (online, no API key; needs ffmpeg). `google:auto` follows the answer's language." | "Entri Google memakai layanan gratis Google Translate TTS (online, tanpa API key; butuh ffmpeg). `google:auto` mengikuti bahasa jawaban.",
    "set_voice_edge_hint" => "Edge entries are online and need the `edge-tts` binary and ffmpeg. Piper entries download locally." | "Entri Edge bersifat online dan butuh binary `edge-tts` serta ffmpeg. Entri Piper diunduh lokal.",
    "set_voice_legacy" => "Advanced / legacy" | "Lanjutan / lama",
    "set_voice_legacy_hint" => "Legacy Piper settings, used only when Default voice is empty." | "Pengaturan Piper lama, hanya dipakai jika Suara default kosong.",
    "set_voice_stt_section" => "Speech recognition (Whisper)" | "Pengenalan suara (Whisper)",
    "set_voice_tts_section" => "Speech output (TTS)" | "Keluaran suara (TTS)",
    "set_voice_edge_binary" => "edge-tts binary" | "Binary edge-tts",
    "set_voice_edge_binary_hint" => "Executable used for edge:* voices. Empty = search PATH." | "Eksekutable untuk suara edge:*. Kosong = cari di PATH.",

    // ── Settings: updates (v0.2) ──────────────────────────────────────────
    "sec_updates" => "Updates" | "Pembaruan",
    "set_updates_hint" => "Xyrion checks GitHub releases (xiryuudev/xyrion) and can download, verify and install a newer build for you." | "Xyrion memeriksa rilis GitHub (xiryuudev/xyrion) dan bisa mengunduh, memverifikasi, serta memasang build lebih baru untukmu.",
    "set_updates_current" => "Current version" | "Versi saat ini",
    "set_updates_local_build" => "local build" | "build lokal",
    "set_updates_channel" => "Update channel" | "Kanal pembaruan",
    "set_updates_channel_hint" => "Stable = final releases; RC / Beta / Alpha also offer pre-releases; Nightly tracks nightly builds." | "Stabil = rilis final; RC / Beta / Alpha juga menawarkan pra-rilis; Nightly mengikuti build nightly.",
    "update_channel_stable" => "Stable" | "Stabil",
    "update_channel_rc" => "RC" | "RC",
    "update_channel_beta" => "Beta" | "Beta",
    "update_channel_alpha" => "Alpha" | "Alpha",
    "update_channel_nightly" => "Nightly" | "Nightly",
    "set_updates_auto_check" => "Check for updates automatically" | "Periksa pembaruan otomatis",
    "set_updates_auto_check_hint" => "Check on startup and every interval below while idle." | "Periksa saat mulai dan setiap interval di bawah saat idle.",
    "set_updates_interval" => "Check interval" | "Interval pemeriksaan",
    "set_updates_interval_hint" => "Hours between automatic checks." | "Jam antara pemeriksaan otomatis.",
    "set_updates_last_checked" => "Last checked" | "Terakhir diperiksa",
    "set_updates_never" => "Never" | "Belum pernah",
    "set_updates_check_now" => "Check now" | "Periksa sekarang",
    "set_updates_checking" => "Checking for updates…" | "Memeriksa pembaruan…",
    "set_updates_up_to_date" => "You are on the latest version for this channel." | "Kamu sudah memakai versi terbaru di kanal ini.",
    "set_updates_error" => "Update check failed" | "Pemeriksaan pembaruan gagal",
    "set_updates_available" => "Update available" | "Pembaruan tersedia",
    "set_updates_prerelease" => "pre-release" | "pra-rilis",
    "set_updates_published" => "Published" | "Dipublikasikan",
    "set_updates_notes" => "Release notes" | "Catatan rilis",
    "set_updates_no_notes" => "No release notes provided." | "Tidak ada catatan rilis.",
    "set_updates_install" => "Install & restart" | "Pasang & mulai ulang",
    "set_updates_install_hint" => "Downloads the release, verifies its SHA-256 checksum, replaces the binary and restarts Xyrion." | "Mengunduh rilis, memverifikasi checksum SHA-256, mengganti binary, dan memulai ulang Xyrion.",
    "set_updates_installing" => "Installing update… the app will restart." | "Memasang pembaruan… aplikasi akan mulai ulang.",
    "set_updates_check_hint" => "Checks never install anything on their own; you confirm the install above." | "Pemeriksaan tidak pernah memasang apa pun sendiri; kamu mengonfirmasi pemasangan di atas.",

    // ── Misc / toasts ─────────────────────────────────────────────────────
    "toast_settings_saved" => "Settings saved" | "Pengaturan tersimpan",
    "toast_settings_error" => "Could not save settings" | "Gagal menyimpan pengaturan",
    "toast_settings_reloaded" => "Config reloaded from disk" | "Config dimuat ulang dari disk",
    "toast_reload_error" => "Could not load config" | "Gagal memuat config",
    "toast_test_started" => "Skill test started" | "Uji skill dimulai",
    "toast_rollback_sent" => "Rollback requested" | "Permintaan rollback dikirim",
    "toast_stopped" => "Stopped" | "Dihentikan",
    "footer_made_for" => "local-first · voice-first · yours" | "lokal · suara · milikmu",
    "no_profile" => "no profile" | "tanpa profil",
    "model_label" => "model" | "model",
    "confirm_required" => "needs your approval" | "butuh persetujuanmu",
}
