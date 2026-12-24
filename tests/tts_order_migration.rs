//! v0.14 migration: `voice.tts_order` must be introduced exactly once and must
//! not silently push a user who pinned a local Piper voice onto online engines.

use xyrion::config::{Config, TtsProvider, DEFAULT_TTS_ORDER};

fn temp_paths(label: &str) -> xyrion::config::AppPaths {
    let base = std::env::temp_dir().join(format!(
        "xyrion-tts-migrate-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&base);
    let mut paths = xyrion::config::AppPaths::discover();
    paths.config_dir = base;
    paths.data_dir = paths.config_dir.join("data");
    let _ = std::fs::create_dir_all(&paths.config_dir);
    paths
}

/// A pre-v0.14 `config.toml` has no `tts_order` key. `VoiceConfig` carries a
/// container-level `#[serde(default)]`, so without a field-level
/// `#[serde(default)]` the missing key would inherit `VoiceConfig::default()`
/// and look like a fresh config — that regression is what this guards.
#[test]
fn legacy_config_without_tts_order_deserializes_to_none() {
    let legacy = "[voice]\ndefault_voice = \"google:auto\"\n";
    let cfg: Config = toml::from_str(legacy).expect("parse legacy config");
    assert!(
        cfg.voice.tts_order.is_none(),
        "missing tts_order must be None, got {:?}",
        cfg.voice.tts_order
    );
    assert_eq!(
        Config::default().voice.tts_order.as_deref(),
        Some(DEFAULT_TTS_ORDER),
        "a fresh in-memory config is explicit about the default"
    );
}

#[test]
fn migration_keeps_a_pinned_piper_voice_local() {
    let paths = temp_paths("piper");
    std::fs::write(
        paths.config_file(),
        "[voice]\ndefault_voice = \"piper:id_ID-news_tts-medium.onnx\"\n",
    )
    .expect("write legacy config");
    let cfg = Config::ensure(&paths).expect("ensure");
    assert_eq!(
        cfg.voice.tts_order.as_deref(),
        Some("piper"),
        "a user pinned to local Piper must not gain online providers"
    );
    assert_eq!(cfg.voice.effective_tts_order(), vec![TtsProvider::Piper]);
    let on_disk = std::fs::read_to_string(paths.config_file()).unwrap_or_default();
    assert!(
        on_disk.contains("tts_order = \"piper\""),
        "migration must be persisted once: {on_disk}"
    );
    // Idempotent: a second load does not rewrite the value.
    let cfg2 = Config::ensure(&paths).expect("ensure again");
    assert_eq!(cfg2.voice.tts_order.as_deref(), Some("piper"));
    let _ = std::fs::remove_dir_all(&paths.config_dir);
}

#[test]
fn migration_defaults_a_legacy_online_config_to_the_chain() {
    let paths = temp_paths("online");
    std::fs::write(
        paths.config_file(),
        "[voice]\ndefault_voice = \"google:auto\"\n",
    )
    .expect("write legacy config");
    let cfg = Config::ensure(&paths).expect("ensure");
    assert_eq!(cfg.voice.tts_order.as_deref(), Some(DEFAULT_TTS_ORDER));
    assert_eq!(
        cfg.voice.effective_tts_order(),
        vec![TtsProvider::Edge, TtsProvider::Google, TtsProvider::Piper]
    );
    let _ = std::fs::remove_dir_all(&paths.config_dir);
}

#[test]
fn explicit_tts_order_is_never_overwritten() {
    let paths = temp_paths("explicit");
    std::fs::write(
        paths.config_file(),
        "[voice]\ntts_order = \"google,piper\"\ndefault_voice = \"piper:foo.onnx\"\n",
    )
    .expect("write explicit config");
    let cfg = Config::ensure(&paths).expect("ensure");
    assert_eq!(cfg.voice.tts_order.as_deref(), Some("google,piper"));
    assert_eq!(
        cfg.voice.effective_tts_order(),
        vec![TtsProvider::Google, TtsProvider::Piper]
    );
    let _ = std::fs::remove_dir_all(&paths.config_dir);
}

/// `default_voice` is user data: the migration must not touch it.
#[test]
fn migration_does_not_change_the_default_voice() {
    let paths = temp_paths("voice-untouched");
    std::fs::write(
        paths.config_file(),
        "[voice]\ndefault_voice = \"google:auto\"\n",
    )
    .expect("write legacy config");
    let cfg = Config::ensure(&paths).expect("ensure");
    assert_eq!(cfg.voice.default_voice, "google:auto");
    let _ = std::fs::remove_dir_all(&paths.config_dir);
}
