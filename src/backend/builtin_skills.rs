//! Builtin skills embedded from the repository `skills/` folder at compile time.
//!
//! Layout in the repo (also mirrored to `~/.config/xyrion/skills/<slug>/` when
//! absent on startup / selftest):
//!   skills/<slug>/manifest.json + entry (run.py | run.sh | run.rhai)

pub struct BuiltinSkill {
    pub slug: &'static str,
    pub entry: &'static str,
    pub manifest: &'static str,
    pub code: &'static str,
}

pub const BUILTINS: &[BuiltinSkill] = &[
    BuiltinSkill {
        slug: "time",
        entry: "run.py",
        manifest: include_str!("../../skills/time/manifest.json"),
        code: include_str!("../../skills/time/run.py"),
    },
    BuiltinSkill {
        slug: "waktu_salat",
        entry: "run.py",
        manifest: include_str!("../../skills/waktu_salat/manifest.json"),
        code: include_str!("../../skills/waktu_salat/run.py"),
    },
    BuiltinSkill {
        slug: "cuaca",
        entry: "run.py",
        manifest: include_str!("../../skills/cuaca/manifest.json"),
        code: include_str!("../../skills/cuaca/run.py"),
    },
    BuiltinSkill {
        slug: "dadu",
        entry: "run.rhai",
        manifest: include_str!("../../skills/dadu/manifest.json"),
        code: include_str!("../../skills/dadu/run.rhai"),
    },
];

/// Slugs of the embedded builtin skills.
pub const BUILTIN_SLUGS: &[&str] = &["time", "waktu_salat", "cuaca", "dadu"];
