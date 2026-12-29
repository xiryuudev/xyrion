//! Non-interactive backend checks used by `xyrion selftest`.
//! No network, no API key, no LLM calls.

use crate::backend::{diff, llm, prompt, skills, tools};
use crate::config::{AppPaths, Config, LlmProfile};
use crate::db::Database;
use crate::state::DiffEntry;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn fail(msg: impl Into<String>) -> String {
    let msg = msg.into();
    println!("FAIL {msg}");
    msg
}

fn temp_root(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "xyrion-selftest-{}-{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ))
}

pub fn run(paths: &AppPaths) -> Result<(), String> {
    let cancel = Arc::new(AtomicBool::new(false));

    // 1) Config (never creates a config file).
    let config = match Config::load(paths) {
        Ok(c) => {
            let source = if paths.config_file().exists() {
                format!("dimuat dari {}", paths.config_file().display())
            } else {
                format!(
                    "default ({} belum ada; tidak dibuat)",
                    paths.config_file().display()
                )
            };
            println!(
                "PASS config: {} (profil aktif: {})",
                source,
                c.active_profile()
                    .map(|p| format!("{} / {}", p.name, p.model))
                    .unwrap_or_else(|_| "-".into())
            );
            c
        }
        Err(e) => {
            println!("PASS config: file config tidak valid ({e}); memakai default");
            Config::default()
        }
    };
    paths
        .ensure_dirs()
        .map_err(|e| fail(format!("gagal menyiapkan folder aplikasi: {e}")))?;
    println!(
        "PASS dirs: config={} data={}",
        paths.config_dir.display(),
        paths.data_dir.display()
    );

    // 2) Database.
    let db = Database::open(&paths.db_file()).map_err(|e| fail(format!("database: {e}")))?;
    let facts = db
        .list_facts()
        .map_err(|e| fail(format!("database list_facts: {e}")))?;
    let _usage = db
        .usage_totals()
        .map_err(|e| fail(format!("database usage_totals: {e}")))?;
    let jobs = db
        .list_jobs()
        .map_err(|e| fail(format!("database list_jobs: {e}")))?;
    println!(
        "PASS database: {} ({} fakta, {} job)",
        paths.db_file().display(),
        facts.len(),
        jobs.len()
    );

    // 3) Builtin skills materialization + registry.
    let written = skills::materialize_builtins(paths)
        .map_err(|e| fail(format!("materialize builtin: {e}")))?;
    let reg = skills::SkillRegistry::load(&paths.skills_dir());
    for slug in crate::backend::builtin_skills::BUILTIN_SLUGS {
        if reg.get(slug).is_none() {
            return Err(fail(format!(
                "skill bawaan '{}' tidak terdaftar setelah materialize ({} file ditulis) di {}",
                slug,
                written,
                paths.skills_dir().display()
            )));
        }
    }
    println!(
        "PASS builtin skills: 4 terdaftar (time, waktu_salat, cuaca, dadu; {} file baru ditulis) di {}",
        written,
        paths.skills_dir().display()
    );

    // 4) Run builtin `time` (python).
    let time_skill = reg.get("time").ok_or_else(|| fail("skill 'time' hilang"))?;
    let out = skills::run_skill(
        time_skill,
        &json!({}),
        config.skills.timeout_s,
        4000,
        &cancel,
    );
    if !out.ok {
        return Err(fail(format!("skill time (python) gagal: {}", out.output)));
    }
    let first = out.output.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() {
        return Err(fail("skill time (python) mengembalikan output kosong"));
    }
    println!(
        "PASS skill time (python): {}",
        crate::backend::truncate_exact(&first, 90)
    );

    // 5) Run builtin `dadu` (rhai sandbox + random_int host fn).
    let dadu = reg.get("dadu").ok_or_else(|| fail("skill 'dadu' hilang"))?;
    let out = skills::run_skill(dadu, &json!({}), config.skills.timeout_s, 4000, &cancel);
    if !out.ok {
        return Err(fail(format!("skill dadu (rhai) gagal: {}", out.output)));
    }
    let first = out.output.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() {
        return Err(fail("skill dadu (rhai) mengembalikan output kosong"));
    }
    if !first.to_ascii_lowercase().contains("dadu") {
        return Err(fail(format!(
            "skill dadu (rhai) output tidak terduga: {}",
            crate::backend::truncate_exact(&first, 120)
        )));
    }
    println!(
        "PASS skill dadu (rhai): {}",
        crate::backend::truncate_exact(&first, 90)
    );
    // With an explicit side count: parses JSON args through the standard input contract.
    let out6 = skills::run_skill(
        dadu,
        &json!({"sisi": 20}),
        config.skills.timeout_s,
        4000,
        &cancel,
    );
    if !out6.ok || !out6.output.contains("20") {
        return Err(fail(format!(
            "skill dadu (rhai) dengan args {{\"sisi\":20}} gagal: {}",
            out6.output
        )));
    }
    println!(
        "PASS skill dadu args: {}",
        crate::backend::truncate_exact(out6.output.trim(), 90)
    );

    // 6) Prompt assembly: skills-first policy + full enabled catalog + memory/inbox sections.
    let mut last_used: HashMap<String, String> = HashMap::new();
    last_used.insert("time".into(), "11:00:00".into());
    let infos = skills::skill_infos(&reg, &last_used);
    let default_cfg = Config::default();
    let sys_prompt = prompt::build_system_prompt(&default_cfg, &infos, &[], &[], false, None);
    // Built-in skills can be auto-upgraded in the user's config dir (version > 1),
    // so assert against the versions actually present in the registry rather than
    // hardcoding v1.
    let version_of = |slug: &str| -> u32 {
        infos
            .iter()
            .find(|s| s.slug == slug)
            .map(|s| s.version)
            .unwrap_or(1)
    };
    let needles: Vec<String> = vec![
        "KEBIJAKAN SKILLS-FIRST".into(),
        format!("`time` (v{}, python, builtin)", version_of("time")),
        format!(
            "`waktu_salat` (v{}, python, builtin)",
            version_of("waktu_salat")
        ),
        format!("`cuaca` (v{}, python, builtin)", version_of("cuaca")),
        format!("`dadu` (v{}, rhai, builtin)", version_of("dadu")),
        "skill_<slug>".into(),
        "ingat".into(),
        "buat_skill".into(),
        "update_skill".into(),
    ];
    for needle in &needles {
        if !sys_prompt.contains(needle.as_str()) {
            return Err(fail(format!(
                "system prompt tidak memuat '{}' (katalog/policy skill)",
                needle
            )));
        }
    }
    let bg_prompt = prompt::build_system_prompt(&default_cfg, &infos, &[], &[], true, None);
    if !bg_prompt.contains("Mode job latar") {
        return Err(fail(
            "system prompt mode job latar tidak memuat catatan job latar",
        ));
    }
    println!(
        "PASS prompt: skills-first + katalog 4 skill + memori/inbox/job-latar ({} karakter)",
        sys_prompt.chars().count()
    );

    // 7) Sensitive-path guard + bash hard blocks (deterministic default config).
    let ws = Config::default().workspace;
    if !tools::fs::is_sensitive_path(&ws, "~/.ssh/id_rsa") {
        return Err(fail(
            "guard: ~/.ssh/id_rsa tidak terdeteksi sebagai path sensitif",
        ));
    }
    if !tools::fs::is_sensitive_path(&ws, "~/.config/xyrion/config.toml") {
        return Err(fail(
            "guard: ~/.config/xyrion/config.toml tidak terdeteksi sebagai path sensitif",
        ));
    }
    if tools::fs::is_sensitive_path(&ws, "~/Documents/catatan.txt") {
        return Err(fail(
            "guard: ~/Documents/catatan.txt salah dianggap path sensitif",
        ));
    }
    let blocked_cases = [
        "rm -rf /",
        "rm -fr / --no-preserve-root",
        "rm -rf ~",
        "rm -r -f $HOME",
        "rm -rf .",
        "rm -rf ..",
        "rm -rf ~/..",
        "rm -rf $PWD/*",
        "rm -rf /tmp/x && rm -rf /",
        "sudo rm -rf /",
        "bash -c \"rm -rf /\"",
        "mkfs.ext4 /dev/sda1",
        "dd if=/dev/zero of=/dev/sda",
        "dd if=/etc/passwd of=/dev/sda",
        "sudo dd if=/dev/zero of=/dev/sda",
        ":(){ :|:& };:",
        "shutdown -h now",
        "systemctl reboot",
        "systemctl --no-wall poweroff",
        "sudo reboot",
        "poweroff",
        "bash -c 'shutdown -h now'",
        "cat ~/.ssh/id_rsa",
        "echo x > ~/.config/xyrion/config.toml",
    ];
    for cmd in blocked_cases {
        if tools::bash::check_command(&ws, cmd).is_ok() {
            return Err(fail(format!(
                "guard: perintah berbahaya tidak diblokir: {cmd}"
            )));
        }
    }
    let allowed_cases = [
        "echo halo",
        "ls -la",
        "rm -rf /tmp/xyrion-selftest-tmp",
        "rm -rf ./build",
        "rm -rf /tmp/xyrion-selftest-tmp/*",
        "git status",
        "grep -i reboot /var/log/syslog",
        "echo shutdown",
        "rg 'dd if=' scripts/",
        "bash -c 'echo halo'",
        "cat ~/Documents/catatan.txt",
    ];
    for cmd in allowed_cases {
        if let Err(e) = tools::bash::check_command(&ws, cmd) {
            return Err(fail(format!(
                "guard: perintah aman salah diblokir: {cmd} ({e})"
            )));
        }
    }
    println!(
        "PASS guard: path sensitif (~/.ssh, ~/.config/xyrion) diblokir; bash hard-block {} perintah; {} perintah aman lolos",
        blocked_cases.len(),
        allowed_cases.len()
    );

    // 8) File diff + backup + rollback (temp dir, no user data touched).
    let tmp = temp_root("fs");
    let tmp_paths = AppPaths {
        config_dir: tmp.join("config"),
        data_dir: tmp.join("data"),
        socket_path: tmp.join("xyrion.sock"),
    };
    let fs_result = (|| -> Result<(), String> {
        fs::create_dir_all(&tmp_paths.data_dir).map_err(|e| e.to_string())?;
        let target = tmp.join("catatan.txt");
        let old = "baris satu\nbaris dua\n";
        let new = "baris satu\nbaris dua diubah\nbaris tiga\n";
        fs::write(&target, old).map_err(|e| e.to_string())?;
        let di = diff::make_diff(old, new, "a/catatan.txt", "b/catatan.txt");
        if di.added != 2 || di.removed != 1 || !di.text.contains("+++ b/catatan.txt") {
            return Err(format!("diff stats salah: +{} -{}", di.added, di.removed));
        }
        let backup = diff::backup_file(&tmp_paths, &target, old.as_bytes())?;
        fs::write(&target, new).map_err(|e| e.to_string())?;
        let entry = DiffEntry {
            id: 1,
            time: "00:00:00".into(),
            path: target.to_string_lossy().to_string(),
            summary: "uji".into(),
            diff: di.text.clone(),
            before_exists: true,
            backup_path: Some(backup.to_string_lossy().to_string()),
            source: "file".into(),
            rolled_back: false,
        };
        diff::rollback_file_entry(&tmp_paths, &entry)?;
        if fs::read_to_string(&target).map_err(|e| e.to_string())? != old {
            return Err("rollback file tidak mengembalikan isi lama".into());
        }
        // New-file diff: rollback removes the file.
        let created = tmp.join("baru.txt");
        fs::write(&created, "hello\n").map_err(|e| e.to_string())?;
        let entry_new = DiffEntry {
            id: 2,
            time: "00:00:00".into(),
            path: created.to_string_lossy().to_string(),
            summary: "uji baru".into(),
            diff: String::new(),
            before_exists: false,
            backup_path: None,
            source: "file".into(),
            rolled_back: false,
        };
        diff::rollback_file_entry(&tmp_paths, &entry_new)?;
        if created.exists() {
            return Err("rollback file baru tidak menghapus file".into());
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    fs_result.map_err(|e| fail(format!("file diff/backup/rollback: {e}")))?;
    println!("PASS diff: unified diff + backup + rollback file (isi lama & hapus file baru)");

    // 9) Skill lifecycle in a temp dir: create v1 -> backup -> update v2 -> rollback.
    let tmp = temp_root("skill");
    let tmp_paths = AppPaths {
        config_dir: tmp.join("config"),
        data_dir: tmp.join("data"),
        socket_path: tmp.join("xyrion.sock"),
    };
    let lifecycle = (|| -> Result<String, String> {
        let dir = tmp.join("skills");
        let code_v1 = "#!/bin/bash\n# v1\ncat\n";
        let (slug, manifest_v1) = skills::prepare_new(
            "selftest_roundtrip",
            "Skill uji selftest (echo stdin)",
            "bash",
            code_v1,
            None,
            5,
            Some("selftest"),
        )?;
        if slug != "selftest_roundtrip" || manifest_v1.version != 1 {
            return Err("slug/versi awal salah".into());
        }
        skills::validate_code("bash", code_v1, &Arc::new(AtomicBool::new(false)))?;
        let s1 = skills::write_skill(&dir, &slug, &manifest_v1, code_v1)?;
        let reg1 = skills::SkillRegistry::load(&dir);
        let loaded1 = reg1
            .find("selftest_roundtrip")
            .ok_or("skill v1 tidak dimuat")?;
        let out1 = skills::run_skill(
            loaded1,
            &json!({"x": 1}),
            5,
            2000,
            &Arc::new(AtomicBool::new(false)),
        );
        if !out1.ok || !out1.output.contains("\"x\":1") {
            return Err(format!("skill v1 gagal saat dijalankan: {}", out1.output));
        }
        let backup = diff::backup_skill_dir(&tmp_paths, &slug, &s1.dir)?;
        let code_v2 = "#!/bin/bash\n# v2\ncat\n";
        let manifest_v2 = skills::prepare_update(
            loaded1,
            code_v2,
            Some("Skill uji selftest versi 2"),
            None,
            None,
            Some("selftest update"),
        )?;
        if manifest_v2.version != 2 || manifest_v2.changelog.len() < 2 {
            return Err("versi/changelog update salah".into());
        }
        let s2 = skills::write_skill(&dir, &slug, &manifest_v2, code_v2)?;
        let reg2 = skills::SkillRegistry::load(&dir);
        let loaded2 = reg2
            .find("selftest_roundtrip")
            .ok_or("skill v2 tidak dimuat")?;
        if loaded2.manifest.version != 2
            || loaded2.manifest.description != "Skill uji selftest versi 2"
        {
            return Err("manifest v2 tidak ter-update".into());
        }
        let di = diff::make_diff(
            code_v1,
            code_v2,
            "a/skills/selftest_roundtrip/run.sh",
            "b/skills/selftest_roundtrip/run.sh",
        );
        if di.added == 0 || di.removed == 0 {
            return Err("diff kode skill kosong".into());
        }
        // Rollback to v1 through the same helper `RollbackDiff` uses.
        diff::replace_dir_contents(&s2.dir, &backup)?;
        let reg3 = skills::SkillRegistry::load(&dir);
        let loaded3 = reg3
            .find("selftest_roundtrip")
            .ok_or("skill v1 tidak dimuat setelah rollback")?;
        if loaded3.manifest.version != 1 || loaded3.code != code_v1 {
            return Err("rollback skill tidak mengembalikan v1".into());
        }
        // Rollback of a newly created skill removes its directory.
        let bogus = DiffEntry {
            id: 9,
            time: "00:00:00".into(),
            path: dir
                .join("selftest_roundtrip")
                .join("run.sh")
                .to_string_lossy()
                .to_string(),
            summary: "uji".into(),
            diff: String::new(),
            before_exists: false,
            backup_path: None,
            source: "skill".into(),
            rolled_back: false,
        };
        diff::rollback_skill_entry(&bogus)?;
        if dir.join("selftest_roundtrip").exists() {
            return Err("rollback skill baru tidak menghapus folder skill".into());
        }
        Ok(format!("{} v1->v2->rollback v1", slug))
    })();
    let _ = fs::remove_dir_all(&tmp);
    let life = lifecycle.map_err(|e| fail(format!("lifecycle skill: {e}")))?;
    println!("PASS skill lifecycle: {life} (backup + diff + rollback)");

    // 10) Skill subprocess env isolation (only PATH/HOME/LANG/TMPDIR; never secrets).
    let tmp = temp_root("env");
    let env_result = (|| -> Result<(), String> {
        let dir = tmp.join("env_probe");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let code = "#!/bin/bash\nenv | cut -d= -f1 | sort\n";
        let entry = dir.join("run.sh");
        fs::write(&entry, code).map_err(|e| e.to_string())?;
        let manifest = skills::SkillManifest {
            name: "env_probe".into(),
            description: "probe env".into(),
            lang: "bash".into(),
            entry: "run.sh".into(),
            params: json!({"type": "object", "properties": {}}),
            timeout_s: 5,
            requires: vec![],
            version: 1,
            changelog: vec![],
            source: "learned".into(),
            enabled: true,
        };
        let skill = skills::Skill {
            slug: "env_probe".into(),
            manifest,
            code: code.into(),
            dir: dir.clone(),
            entry_path: entry,
        };
        let out = skills::run_skill(
            &skill,
            &json!({}),
            5,
            4000,
            &Arc::new(AtomicBool::new(false)),
        );
        if !out.ok {
            return Err(format!("env probe gagal: {}", out.output));
        }
        let names: HashSet<String> = out
            .output
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('(') && !l.starts_with("stderr"))
            .collect();
        if !names.contains("PATH") || !names.contains("HOME") {
            return Err(format!("env probe tidak melihat PATH/HOME: {:?}", names));
        }
        let allowed: HashSet<&str> = [
            "PATH", "HOME", "LANG", "TMPDIR", "PWD", "SHLVL", "_", "OLDPWD",
        ]
        .into_iter()
        .collect();
        let parent_keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        for k in parent_keys {
            if allowed.contains(k.as_str()) {
                continue;
            }
            if names.contains(&k) {
                return Err(format!(
                    "env bocor ke subprocess skill: '{}' (hanya PATH/HOME/LANG/TMPDIR yang boleh)",
                    k
                ));
            }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    env_result.map_err(|e| fail(format!("isolasi env skill: {e}")))?;
    println!("PASS skill env: hanya PATH/HOME/LANG/TMPDIR (+default shell); variabel rahasia tidak diwariskan");

    // 11) LLM request/response sanity (offline; no network, no API key needed).
    let mut profile = LlmProfile::default();
    profile.base_url = "https://api.deepseek.com/v1/".into();
    profile.model = "deepseek-chat".into();
    profile.api_key = "sk-selftest-not-used".into();
    profile.supports_tools = true;
    let endpoint = llm::endpoint_url(&profile.base_url)?;
    if endpoint != "https://api.deepseek.com/v1/chat/completions" {
        return Err(fail(format!("endpoint URL salah: {endpoint}")));
    }
    if llm::endpoint_url("https://contoh.test/v1/chat/completions")?
        != "https://contoh.test/v1/chat/completions"
    {
        return Err(fail(
            "endpoint URL yang sudah berakhiran /chat/completions berubah",
        ));
    }
    let defs = tools::builtin_tool_defs();
    let openai_tools: Vec<Value> = defs.iter().map(|d| d.to_openai()).collect();
    let expected_tools = [
        "bash",
        "baca_file",
        "tulis_file",
        "edit_file",
        "web_search",
        "web_fetch",
        "web_crawl",
        "sistem_info",
        "app_kontrol",
        "clipboard",
        "catatan",
        "ingat",
        "lupa",
        "buat_job",
        "ubah_job",
        "daftar_job",
        "hapus_job",
        "jalankan_job",
        "buat_skill",
        "update_skill",
        "test_skill",
        "tampilkan",
        "minta_input",
        "tanya_user",
    ];
    let tool_names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
    for t in expected_tools {
        if !tool_names.iter().any(|n| n == t) {
            return Err(fail(format!("definisi tool bawaan hilang: {t}")));
        }
    }
    for d in &defs {
        if d.parameters.get("type").and_then(|t| t.as_str()) != Some("object") {
            return Err(fail(format!("schema tool '{}' bukan object", d.name)));
        }
    }
    let msgs = vec![
        llm::OutgoingMessage::system("sistem"),
        llm::OutgoingMessage::user("halo"),
    ];
    let body = llm::build_request_body(&profile, &msgs, &openai_tools);
    if body.get("model").and_then(|m| m.as_str()) != Some("deepseek-chat") {
        return Err(fail("body LLM: model tidak terisi"));
    }
    if body.get("tool_choice").and_then(|t| t.as_str()) != Some("auto") {
        return Err(fail("body LLM: tool_choice bukan 'auto'"));
    }
    if body
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|a| a.len())
        .unwrap_or(0)
        != openai_tools.len()
    {
        return Err(fail("body LLM: jumlah tools tidak cocok"));
    }
    if body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|a| a.len())
        .unwrap_or(0)
        != 2
    {
        return Err(fail("body LLM: jumlah messages tidak cocok"));
    }
    // Tools are omitted when the profile does not support them.
    let mut no_tools_profile = profile.clone();
    no_tools_profile.supports_tools = false;
    let body2 = llm::build_request_body(&no_tools_profile, &msgs, &openai_tools);
    if body2.get("tools").is_some() {
        return Err(fail(
            "body LLM: tools tetap dikirim walau supports_tools=false",
        ));
    }
    // Reasoning mapping: explicit levels go out as `reasoning_effort` only;
    // "none" disables thinking via `enable_thinking: false` and omits
    // `reasoning_effort`; "" / "auto" sends neither.
    let mut effort_profile = profile.clone();
    effort_profile.reasoning_effort = "high".into();
    let body3 = llm::build_request_body(&effort_profile, &msgs, &openai_tools);
    if body3.get("reasoning_effort").and_then(|v| v.as_str()) != Some("high") {
        return Err(fail("body LLM: reasoning_effort 'high' tidak dikirim"));
    }
    if body3.get("enable_thinking").is_some() {
        return Err(fail(
            "body LLM: enable_thinking tidak boleh dikirim untuk effort 'high'",
        ));
    }
    effort_profile.reasoning_effort = "low".into();
    let body_low = llm::build_request_body(&effort_profile, &msgs, &openai_tools);
    if body_low.get("reasoning_effort").and_then(|v| v.as_str()) != Some("low")
        || body_low.get("enable_thinking").is_some()
    {
        return Err(fail(
            "body LLM: effort 'low' harus mengirim reasoning_effort tanpa enable_thinking",
        ));
    }
    effort_profile.reasoning_effort = "none".into();
    let body_none = llm::build_request_body(&effort_profile, &msgs, &openai_tools);
    if body_none.get("enable_thinking").and_then(|v| v.as_bool()) != Some(false) {
        return Err(fail(
            "body LLM: effort 'none' harus mengirim enable_thinking=false",
        ));
    }
    if body_none.get("reasoning_effort").is_some() {
        return Err(fail(
            "body LLM: effort 'none' tidak boleh mengirim reasoning_effort",
        ));
    }
    effort_profile.reasoning_effort = "auto".into();
    let body4 = llm::build_request_body(&effort_profile, &msgs, &openai_tools);
    if body4.get("reasoning_effort").is_some() || body4.get("enable_thinking").is_some() {
        return Err(fail(
            "body LLM: reasoning_effort 'auto' tidak boleh mengirim reasoning_effort/enable_thinking",
        ));
    }
    // Streaming body: stream=true + stream_options.include_usage (retry variant without it).
    let stream_body = llm::build_stream_request_body(&profile, &msgs, &openai_tools, true);
    if stream_body.get("stream").and_then(|v| v.as_bool()) != Some(true)
        || stream_body
            .get("stream_options")
            .and_then(|v| v.get("include_usage"))
            .and_then(|v| v.as_bool())
            != Some(true)
    {
        return Err(fail("body stream: stream/stream_options tidak sesuai"));
    }
    let stream_body_retry = llm::build_stream_request_body(&profile, &msgs, &openai_tools, false);
    if stream_body_retry.get("stream_options").is_some()
        || stream_body_retry.get("stream").and_then(|v| v.as_bool()) != Some(true)
    {
        return Err(fail(
            "body stream retry: stream_options seharusnya tidak dikirim",
        ));
    }
    // Streaming with effort "none": same enable_thinking=false mapping + stream=true.
    effort_profile.reasoning_effort = "none".into();
    let stream_none = llm::build_stream_request_body(&effort_profile, &msgs, &openai_tools, true);
    if stream_none.get("enable_thinking").and_then(|v| v.as_bool()) != Some(false)
        || stream_none.get("reasoning_effort").is_some()
        || stream_none.get("stream").and_then(|v| v.as_bool()) != Some(true)
    {
        return Err(fail(
            "body stream 'none': harus enable_thinking=false + stream=true tanpa reasoning_effort",
        ));
    }
    // Mock response parsing: content parts + tool_calls + usage.
    let mock = json!({
        "model": "mock-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Halo dari Xyrion"}],
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "skill_time", "arguments": "{}"}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 12, "completion_tokens": 7}
    });
    let parsed = llm::parse_response(&mock)?;
    if parsed.content != "Halo dari Xyrion"
        || parsed.tool_calls.len() != 1
        || parsed.tool_calls[0].function.name != "skill_time"
        || parsed.tool_calls[0].id != "call_1"
        || parsed.prompt_tokens != 12
        || parsed.completion_tokens != 7
    {
        return Err(fail("parse_response salah untuk respons mock"));
    }
    // Non-stream reasoning (`reasoning_content` / `reasoning`) is parsed too.
    let mock_reasoning = json!({
        "model": "mock-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Halo",
                "reasoning_content": "Mikir dulu."
            },
            "finish_reason": "stop"
        }]
    });
    let parsed_reasoning = llm::parse_response(&mock_reasoning)?;
    if parsed_reasoning.reasoning != "Mikir dulu." {
        return Err(fail("parse_response: reasoning_content tidak terbaca"));
    }
    // Final answer parser: structured JSON + plain-text fallback.
    let ans = crate::backend::worker::parse_final_answer(
        "```json\n{\"speech\":\"Halo!\",\"display\":\"# Halo\\n\\nIsi\",\"lang\":\"id\",\"show\":true}\n```",
    );
    if ans.speech != "Halo!" || ans.display != "# Halo\n\nIsi" || ans.lang != "id" || !ans.show {
        return Err(fail("parse_final_answer salah untuk JSON terstruktur"));
    }
    let plain = crate::backend::worker::parse_final_answer("Halo biasa saja.");
    if plain.display != "Halo biasa saja."
        || plain.speech.is_empty()
        || plain.lang != ""
        || plain.show
    {
        return Err(fail("parse_final_answer fallback teks biasa salah"));
    }
    // Context-budget helper: unknown window keeps history, tiny window drops it.
    let hist = vec![
        llm::OutgoingMessage::user("a".repeat(80)),
        llm::OutgoingMessage::user("b".repeat(80)),
    ];
    let kept = crate::backend::worker::trim_history_msgs(
        &hist,
        &"s".repeat(40),
        &"u".repeat(40),
        &[],
        50,
        0,
    );
    if kept.len() != 2 {
        return Err(fail(
            "trim_history: context_window=0 harus mempertahankan riwayat",
        ));
    }
    let dropped = crate::backend::worker::trim_history_msgs(
        &hist,
        &"s".repeat(40),
        &"u".repeat(40),
        &[],
        50,
        50,
    );
    if !dropped.is_empty() {
        return Err(fail(
            "trim_history: jendela terlalu kecil seharusnya mengosongkan riwayat",
        ));
    }
    // Tool-call message formatting: assistant content null + tool message fields.
    let assistant_msg = llm::OutgoingMessage::assistant("", Some(parsed.tool_calls.clone()));
    let am = serde_json::to_value(&assistant_msg).map_err(|e| fail(e.to_string()))?;
    if !am.get("content").map(|c| c.is_null()).unwrap_or(false)
        || am
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .map(|a| a.len())
            != Some(1)
    {
        return Err(fail("format pesan assistant tool_calls salah"));
    }
    let tool_msg = llm::OutgoingMessage::tool("call_1", "skill_time", "hasil");
    let tm = serde_json::to_value(&tool_msg).map_err(|e| fail(e.to_string()))?;
    if tm.get("role").and_then(|r| r.as_str()) != Some("tool")
        || tm.get("tool_call_id").and_then(|r| r.as_str()) != Some("call_1")
    {
        return Err(fail("format pesan tool salah"));
    }
    // Fact extraction parser.
    let facts = llm::parse_fact_array(
        "Berikut:\n```json\n[\"User suka kopi\", \"Kota user Bandung\"]\n```",
    );
    if facts.len() != 2 {
        return Err(fail(format!("parse_fact_array salah: {:?}", facts)));
    }
    let no_facts = llm::parse_fact_array("[]");
    if !no_facts.is_empty() {
        return Err(fail("parse_fact_array: [] seharusnya kosong"));
    }
    println!(
        "PASS llm: endpoint, body ({} tools, tool_choice=auto, supports_tools), parse content/tool_calls/usage, format pesan tool",
        defs.len()
    );

    // 12) MCP binaries discoverable (PATH / ~/.cargo/bin / ~/.local/bin) — not called.
    //     MCP is optional: a missing binary is reported as SKIP (the app falls back
    //     to the built-in web tools), never as a selftest failure.
    let mut checked = 0usize;
    let mut missing: Vec<String> = Vec::new();
    for scfg in config.mcp.servers.iter().filter(|s| s.enabled) {
        checked += 1;
        match crate::backend::proc::resolve_binary(&scfg.command) {
            Some(p) => println!("PASS mcp {}: {} ({})", scfg.name, scfg.command, p.display()),
            None => {
                missing.push(format!("{} ({})", scfg.name, scfg.command));
                println!(
                    "SKIP mcp {}: binary '{}' tidak ditemukan di PATH, ~/.cargo/bin, atau ~/.local/bin (opsional; web_* memakai fallback bawaan)",
                    scfg.name, scfg.command
                );
            }
        }
    }
    if checked == 0 {
        println!("PASS mcp: tidak ada server MCP yang enabled di config");
    } else if missing.is_empty() {
        println!(
            "PASS mcp: semua {} binary server MCP ditemukan (tidak dijalankan)",
            checked
        );
    } else {
        println!(
            "WARN mcp: {} dari {} binary server MCP tidak ditemukan (opsional): {}",
            missing.len(),
            checked,
            missing.join(", ")
        );
    }

    Ok(())
}
