use std::path::PathBuf;
use xyrion::config::{AppPaths, Config, PermissionMode};
use xyrion::db::Database;

fn temp_paths(tag: &str) -> AppPaths {
    let base = std::env::temp_dir().join(format!(
        "xyrion-test-{tag}-{}-{}",
        std::process::id(),
        chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    AppPaths {
        config_dir: base.join("config"),
        data_dir: base.join("data"),
        socket_path: base.join("xyrion.sock"),
    }
}

#[test]
fn config_roundtrip_and_permissions() {
    let paths = temp_paths("config");
    let cfg = Config::ensure(&paths).expect("default config created");
    assert_eq!(cfg.llm.active_profile, "deepseek");
    assert!(paths.config_file().exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(paths.config_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "config should be private");
    }

    let mut cfg2 = cfg.clone();
    cfg2.permissions.bash = PermissionMode::Auto;
    cfg2.ui.orb_preset = "reactor".into();
    cfg2.save(&paths).expect("save");
    let loaded = Config::load(&paths).expect("load");
    assert_eq!(loaded.permissions.bash, PermissionMode::Auto);
    assert_eq!(loaded.ui.orb_preset, "reactor");
    // Defaults for omitted new fields still work through serde(default).
    let _ = std::fs::remove_dir_all(paths.config_dir.parent().unwrap());
}

#[test]
fn db_crud_flow() {
    let db = Database::open_in_memory().expect("db");
    let session = db.create_session("test").expect("session");
    db.insert_message(&session, "user", "halo").unwrap();
    db.insert_message(&session, "assistant", "hai").unwrap();
    let msgs = db.recent_messages(&session, 10).unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].0, "user");
    assert_eq!(msgs[1].1, "hai");

    assert!(db.add_fact("Suka kopi").unwrap());
    assert!(!db.add_fact("Suka kopi").unwrap());
    let facts = db.list_facts().unwrap();
    assert_eq!(facts.len(), 1);
    db.delete_fact(facts[0].id).unwrap();
    assert!(db.list_facts().unwrap().is_empty());

    let note_id = db.add_note("judul", "isi").unwrap();
    assert_eq!(db.list_notes().unwrap().len(), 1);
    db.delete_note(note_id).unwrap();

    let job = db
        .add_job(&xyrion::db::JobInput {
            prompt: "ingatkan minum".into(),
            kind: "notify".into(),
            deliver: "inbox".into(),
            schedule_kind: "once".into(),
            next_run: "2026-01-01 00:00:00".into(),
            enabled: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(db.due_jobs("2026-01-02 00:00:00").unwrap().len(), 1);
    assert!(db.due_jobs("2025-12-31 23:59:59").unwrap().is_empty());
    db.update_job_next(job, "2026-02-01 00:00:00").unwrap();
    assert!(db.due_jobs("2026-01-02 00:00:00").unwrap().is_empty());
    let stored = db.get_job(job).unwrap().expect("job");
    assert_eq!(stored.kind, "notify");
    assert!(stored.enabled);
    db.delete_job(job).unwrap();

    let inbox = db.add_inbox("judul", "isi").unwrap();
    assert_eq!(db.list_inbox(10).unwrap()[0].read, false);
    db.mark_inbox_read(inbox).unwrap();
    assert!(db.list_inbox(10).unwrap()[0].read);
    db.clear_inbox().unwrap();
    assert!(db.list_inbox(10).unwrap().is_empty());

    db.record_usage("p", "m", 10, 5).unwrap();
    let usage = db.usage_totals().unwrap();
    assert_eq!(usage.requests, 1);
    assert_eq!(usage.prompt_tokens, 10);
    assert_eq!(usage.completion_tokens, 5);
}

#[allow(dead_code)]
fn _assert_paths(_: PathBuf) {}
