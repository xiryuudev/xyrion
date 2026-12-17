use crate::config::AppPaths;

/// Non-interactive checks. Used by `xyrion selftest`.
pub fn run(paths: &AppPaths) -> Result<(), String> {
    println!("Xyrion {} selftest", env!("CARGO_PKG_VERSION"));
    println!("config dir: {}", paths.config_dir.display());
    println!("data dir:   {}", paths.data_dir.display());
    crate::backend::selftest(paths)?;
    println!("All checks passed.");
    Ok(())
}
