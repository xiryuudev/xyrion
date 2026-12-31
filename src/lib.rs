pub mod backend;
pub mod backup;
pub mod clipboard;
pub mod config;
pub mod cursor;
pub mod db;
pub mod dictation;
pub mod doctor;
pub mod files;
pub mod hold_key;
pub mod i18n;
pub mod ipc;
pub mod live;
pub mod media;
pub mod overlay;
pub mod redaction;
pub mod schedule;
pub mod selftest;
pub mod state;
pub mod stt;
pub mod stt_live;
pub mod turn_log;
pub mod ui;
pub mod voice;
pub mod wake_runtime;
pub mod wake_train;

/// App version string. CI sets `XYRION_BUILD_VERSION` so nightly builds can
/// advertise e.g. `0.2.0-nightly.123`; local builds fall back to Cargo.toml.
pub fn version() -> &'static str {
    option_env!("XYRION_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// Git commit the binary was built from (empty for local builds).
pub fn git_sha() -> &'static str {
    option_env!("XYRION_GIT_SHA").unwrap_or("")
}
