//! Skill meta-tools (`buat_skill`, `update_skill`, `test_skill`) and the dynamic
//! `skill_<slug>` runner, including diff/backup/rollback bookkeeping.

use super::ToolOutcome;
use crate::backend::diff::{self, DiffInfo};
use crate::backend::skills::{self, Skill, SkillManifest};
use crate::backend::{truncate_chars, truncate_exact, Worker};
use crate::config::Config;
use crate::state::ActivityKind;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

fn obj_arg(args: &Value, key: &str) -> Result<Option<Value>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) if v.is_object() => Ok(Some(v.clone())),
        Some(_) => Err(format!(
            "Argumen '{}' harus berupa objek JSON (mis. {{\"kota\":\"Jakarta\"}}).",
            key
        )),
    }
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn entry_abs(skills_dir: &Path, slug: &str, entry: &str) -> PathBuf {
    skills_dir.join(slug).join(entry)
}

struct CombinedDiff {
    info: DiffInfo,
}

fn build_skill_diff(
    slug: &str,
    old: Option<&Skill>,
    new_manifest: &SkillManifest,
    new_code: &str,
) -> Result<CombinedDiff, String> {
    let dir_rel = format!("skills/{slug}/");
    let new_manifest_json = skills::manifest_json(new_manifest)?;
    let mut text = String::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    match old {
        None => {
            let d1 = diff::make_diff(
                "",
                &new_manifest_json,
                "/dev/null",
                &format!("b/{dir_rel}manifest.json"),
            );
            let d2 = diff::make_diff(
                "",
                new_code,
                "/dev/null",
                &format!("b/{dir_rel}{}", new_manifest.entry),
            );
            text.push_str(&d1.text);
            text.push_str(&d2.text);
            added = d1.added + d2.added;
            removed = d1.removed + d2.removed;
        }
        Some(old_s) => {
            let old_manifest_json = skills::manifest_json(&old_s.manifest)?;
            if old_manifest_json != new_manifest_json {
                let d = diff::make_diff(
                    &old_manifest_json,
                    &new_manifest_json,
                    &format!("a/{dir_rel}manifest.json"),
                    &format!("b/{dir_rel}manifest.json"),
                );
                text.push_str(&d.text);
                added += d.added;
                removed += d.removed;
            }
            if old_s.code != new_code || old_s.manifest.entry != new_manifest.entry {
                let old_entry = if old_s.manifest.entry.trim().is_empty() {
                    "run.py".to_string()
                } else {
                    old_s.manifest.entry.clone()
                };
                let d = diff::make_diff(
                    &old_s.code,
                    new_code,
                    &format!("a/{dir_rel}{old_entry}"),
                    &format!("b/{dir_rel}{}", new_manifest.entry),
                );
                text.push_str(&d.text);
                added += d.added;
                removed += d.removed;
            }
        }
    }
    if text.trim().is_empty() {
        let d = diff::make_diff(
            old.map(|s| s.code.as_str()).unwrap_or(""),
            new_code,
            old.map(|s| format!("a/{dir_rel}{}", s.manifest.entry))
                .unwrap_or_else(|| "/dev/null".into())
                .as_str(),
            &format!("b/{dir_rel}{}", new_manifest.entry),
        );
        text = d.text.clone();
        added = d.added;
        removed = d.removed;
    }
    Ok(CombinedDiff {
        info: DiffInfo {
            text,
            added,
            removed,
        },
    })
}

impl Worker {
    fn skill_activity(
        &mut self,
        title: &str,
        summary: impl Into<String>,
        detail: Option<String>,
        ok: bool,
    ) {
        let title = title.to_string();
        let summary = summary.into();
        crate::state::with_shared(&self.shared, |s| {
            s.add_activity(ActivityKind::Skill, title, summary, detail, ok);
        });
    }

    /// `buat_skill(name, description, lang, code, params?, test_args?, reason?)`
    pub(crate) fn tool_buat_skill(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Skill;
        let name = str_arg(args, "name").unwrap_or_default();
        let description = str_arg(args, "description").unwrap_or_default();
        let lang = str_arg(args, "lang").unwrap_or_default();
        let code = args
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let reason = str_arg(args, "reason");
        let test_args = match obj_arg(args, "test_args") {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let params = match obj_arg(args, "params") {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        if name.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'name' wajib diisi.");
        }
        if description.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'description' wajib diisi.");
        }
        if lang.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'lang' wajib diisi: python | bash | rhai.");
        }
        if code.trim().is_empty() {
            return ToolOutcome::err(kind, "Argumen 'code' wajib diisi.");
        }
        let (slug, manifest) = match skills::prepare_new(
            &name,
            &description,
            &lang,
            &code,
            params.as_ref(),
            cfg.skills.timeout_s,
            reason.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        if let Some(existing) = self.skills.get(&slug) {
            return ToolOutcome::err(
                kind,
                format!(
                    "Skill '{}' sudah ada (versi {}). Gunakan update_skill(name='{}', code=..., ...) untuk mengubahnya, lalu panggil skill_{}.",
                    slug, existing.manifest.version, slug, slug
                ),
            );
        }
        // 1) Syntax validation before asking for anything.
        if let Err(e) = skills::validate_code(&manifest.lang, &code, &self.cancel) {
            return ToolOutcome::err(
                kind,
                format!("Skill '{}' tidak disimpan karena syntax error:\n{e}", slug),
            );
        }
        // 2) Diff + confirmation.
        let diff = match build_skill_diff(&slug, None, &manifest, &code) {
            Ok(d) => d,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let skills_dir = self.paths.skills_dir();
        let entry_path = entry_abs(&skills_dir, &slug, &manifest.entry);
        let test_note = test_args
            .as_ref()
            .map(|a| {
                format!(
                    "Akan diuji dengan args: {}",
                    truncate_exact(&a.to_string(), 300)
                )
            })
            .unwrap_or_else(|| "Tidak diuji otomatis (test_args tidak diberikan).".to_string());
        let detail = format!(
            "Skill BARU: {} ({}) v1\nDeskripsi: {}\n{}\n\n{}",
            slug,
            manifest.lang,
            manifest.description,
            test_note,
            truncate_chars(&diff.info.text, 3000)
        );
        if let Err(e) = self.require_skill_manage(
            cfg,
            cfg.skills.auto_create,
            &format!("Buat skill baru: {} v1 ({})", slug, manifest.lang),
            &detail,
        ) {
            return ToolOutcome::err(kind, e);
        }
        // 3) Write.
        let skill = match skills::write_skill(&skills_dir, &slug, &manifest, &code) {
            Ok(s) => s,
            Err(e) => {
                let _ = diff::remove_path(&skills_dir.join(&slug));
                return ToolOutcome::err(kind, format!("Gagal menyimpan skill '{}': {e}", slug));
            }
        };
        // 4) Test-run when test_args provided; rollback on failure.
        let test_text = if let Some(targs) = &test_args {
            let outcome = skills::run_skill(
                &skill,
                targs,
                cfg.skills.timeout_s,
                cfg.workspace.max_output_chars,
                &self.cancel,
            );
            if !outcome.ok {
                let _ = diff::remove_path(&skills_dir.join(&slug));
                self.reload_skills_state();
                let err_text = format!(
                    "Skill '{}' gagal dites dan TIDAK disimpan (tidak ada perubahan).\nArgs uji: {}\n\n{}",
                    slug,
                    truncate_exact(&targs.to_string(), 400),
                    outcome.output
                );
                self.skill_activity(
                    "Skill gagal dites",
                    format!("{} v1 tidak disimpan", slug),
                    Some(err_text.clone()),
                    false,
                );
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(
                        format!("Skill '{}' gagal dites; tidak disimpan", slug),
                        true,
                    );
                });
                return ToolOutcome::err(kind, err_text);
            }
            format!(
                "OK (args {}):\n{}",
                truncate_exact(&targs.to_string(), 200),
                truncate_chars(outcome.output.trim(), 1200)
            )
        } else {
            "Tidak dijalankan (test_args tidak diberikan). Panggil skill_{} atau test_skill untuk mencoba.".to_string()
        };
        // 5) Publish: reload registry, diff entry, activity, toast.
        self.reload_skills_state();
        let summary = format!("Skill baru: {} v1 ({})", slug, manifest.lang);
        let toast = format!("Skill baru dibuat: {} v1 (diff tersimpan)", slug);
        let _ = diff::push_diff(
            &self.shared,
            &entry_path,
            &diff.info.text,
            &summary,
            false,
            None,
            "skill",
            Some(&toast),
        );
        let detail_activity = format!(
            "Skill: {} v1 ({}, source=learned)\nAlasan: {}\nTest: {}\n\n{}",
            slug,
            manifest.lang,
            reason.as_deref().unwrap_or("-"),
            test_text,
            truncate_chars(&code, 2500)
        );
        self.skill_activity("Skill dibuat", summary.clone(), Some(detail_activity), true);
        let content = format!(
            "Skill '{}' v1 dibuat (lang={}, source=learned, entry={}).\nTest: {}\nTool `skill_{}` sekarang tersedia — panggil langsung untuk memakainya. Diff & backup tersimpan; bisa di-rollback.",
            slug, manifest.lang, manifest.entry, test_text, slug
        );
        ToolOutcome::ok(
            kind,
            content,
            format!(
                "buat skill {} v1 ({} {} baris)",
                slug, manifest.lang, diff.info.added
            ),
        )
    }

    /// `update_skill(name, code, description?, params?, lang?, test_args?, reason?)`
    pub(crate) fn tool_update_skill(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Skill;
        let name = str_arg(args, "name")
            .or_else(|| str_arg(args, "slug"))
            .or_else(|| str_arg(args, "skill"))
            .unwrap_or_default();
        if name.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'name' (nama atau slug skill) wajib diisi.");
        }
        let Some(code) = args.get("code").and_then(|v| v.as_str()) else {
            return ToolOutcome::err(
                kind,
                "Argumen 'code' wajib diisi (kode lengkap versi baru).",
            );
        };
        let code = code.to_string();
        let description = str_arg(args, "description");
        let lang = str_arg(args, "lang");
        let reason = str_arg(args, "reason");
        let test_args = match obj_arg(args, "test_args") {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let params = match obj_arg(args, "params") {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let Some(old) = self.skills.find(&name).cloned() else {
            let available = self.skills.slugs().join(", ");
            return ToolOutcome::err(
                kind,
                format!(
                    "Skill '{}' tidak ditemukan. Skill yang tersedia: {}. Gunakan buat_skill untuk membuat skill baru.",
                    name,
                    if available.is_empty() { "(belum ada)" } else { &available }
                ),
            );
        };
        let slug = old.slug.clone();
        let new_manifest = match skills::prepare_update(
            &old,
            &code,
            description.as_deref(),
            params.as_ref(),
            lang.as_deref(),
            reason.as_deref(),
        ) {
            Ok(m) => m,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let old_v = old.manifest.version;
        let new_v = new_manifest.version;
        // No-op detection: identical code/lang/description/params.
        if old.code == code
            && old.manifest.lang == new_manifest.lang
            && old.manifest.description == new_manifest.description
            && old.manifest.params == new_manifest.params
            && old.manifest.entry == new_manifest.entry
        {
            return ToolOutcome::ok(
                kind,
                format!(
                    "Tidak ada perubahan pada skill '{}' (masih v{}); versi tidak dinaikkan. Panggil skill_{} untuk memakainya atau test_skill untuk menguji.",
                    slug, old_v, slug
                ),
                format!("update {} (tidak berubah)", slug),
            );
        }
        // Syntax validation.
        if let Err(e) = skills::validate_code(&new_manifest.lang, &code, &self.cancel) {
            return ToolOutcome::err(
                kind,
                format!(
                    "Update skill '{}' ditolak karena syntax error (versi lama v{} tetap dipakai):\n{}",
                    slug, old_v, e
                ),
            );
        }
        let diff = match build_skill_diff(&slug, Some(&old), &new_manifest, &code) {
            Ok(d) => d,
            Err(e) => return ToolOutcome::err(kind, e),
        };
        if diff.info.text.trim().is_empty() {
            return ToolOutcome::ok(
                kind,
                format!(
                    "Tidak ada perubahan isi pada skill '{}' (masih v{}).",
                    slug, old_v
                ),
                format!("update {} (tidak berubah)", slug),
            );
        }
        let skills_dir = self.paths.skills_dir();
        let new_entry_path = entry_abs(&skills_dir, &slug, &new_manifest.entry);
        let test_note = test_args
            .as_ref()
            .map(|a| {
                format!(
                    "Akan diuji dengan args: {}",
                    truncate_exact(&a.to_string(), 300)
                )
            })
            .unwrap_or_else(|| "Tidak diuji otomatis (test_args tidak diberikan).".to_string());
        let detail = format!(
            "Perbarui skill: {} v{} → v{} ({} → {})\nDeskripsi: {}\n{}\nBackup versi lama: skills-history/{}/\n\n{}",
            slug,
            old_v,
            new_v,
            old.manifest.lang,
            new_manifest.lang,
            new_manifest.description,
            test_note,
            slug,
            truncate_chars(&diff.info.text, 3000)
        );
        if let Err(e) = self.require_skill_manage(
            cfg,
            cfg.skills.auto_update,
            &format!("Perbarui skill: {} v{} → v{}", slug, old_v, new_v),
            &detail,
        ) {
            return ToolOutcome::err(kind, e);
        }
        // Backup old version dir.
        let backup_dir = match diff::backup_skill_dir(&self.paths, &slug, &old.dir) {
            Ok(p) => p,
            Err(e) => {
                return ToolOutcome::err(
                    kind,
                    format!("Gagal mem-backup skill lama '{}': {e}", slug),
                );
            }
        };
        // Write new version.
        let new_skill = match skills::write_skill(&skills_dir, &slug, &new_manifest, &code) {
            Ok(s) => s,
            Err(e) => {
                let restore = diff::replace_dir_contents(&old.dir, &backup_dir);
                self.reload_skills_state();
                let mut msg = format!("Gagal menulis skill '{}': {e}.", slug);
                match restore {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&backup_dir);
                        msg.push_str(&format!(" Versi lama v{} dipulihkan.", old_v));
                    }
                    Err(re) => msg.push_str(&format!(
                        " PERINGATAN: gagal memulihkan versi lama ({re}); backup ada di {}.",
                        backup_dir.display()
                    )),
                }
                return ToolOutcome::err(kind, msg);
            }
        };
        // Test-run new version when test_args provided; rollback on failure.
        let test_text = if let Some(targs) = &test_args {
            let outcome = skills::run_skill(
                &new_skill,
                targs,
                cfg.skills.timeout_s,
                cfg.workspace.max_output_chars,
                &self.cancel,
            );
            if !outcome.ok {
                let restore = diff::replace_dir_contents(&old.dir, &backup_dir);
                self.reload_skills_state();
                let mut err_text = format!(
                    "Update skill '{}' gagal dites; versi lama v{} tetap dipakai.\nArgs uji: {}\n\n{}",
                    slug,
                    old_v,
                    truncate_exact(&targs.to_string(), 400),
                    outcome.output
                );
                match restore {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&backup_dir);
                    }
                    Err(re) => {
                        err_text.push_str(&format!(
                            "\nPERINGATAN: gagal memulihkan versi lama ({re}); backup ada di {}.",
                            backup_dir.display()
                        ));
                    }
                }
                self.skill_activity(
                    "Update skill gagal dites",
                    format!(
                        "{} v{} → v{} dibatalkan; v{} dipakai",
                        slug, old_v, new_v, old_v
                    ),
                    Some(err_text.clone()),
                    false,
                );
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(
                        format!("Update skill '{}' gagal dites; v{} dipulihkan", slug, old_v),
                        true,
                    );
                });
                return ToolOutcome::err(kind, err_text);
            }
            format!(
                "OK (args {}):\n{}",
                truncate_exact(&targs.to_string(), 200),
                truncate_chars(outcome.output.trim(), 1200)
            )
        } else {
            "Tidak dijalankan (test_args tidak diberikan). Panggil skill_{} atau test_skill untuk mencoba.".to_string()
        };
        // Publish.
        self.reload_skills_state();
        let backup_str = backup_dir.to_string_lossy().to_string();
        let summary = format!(
            "Skill {}: v{} → v{} ({})",
            slug, old_v, new_v, new_manifest.lang
        );
        let toast = format!(
            "Skill diperbarui: {} v{} → v{} (diff & backup tersimpan)",
            slug, old_v, new_v
        );
        let _ = diff::push_diff(
            &self.shared,
            &new_entry_path,
            &diff.info.text,
            &summary,
            true,
            Some(backup_str),
            "skill",
            Some(&toast),
        );
        let detail_activity = format!(
            "Skill: {} v{} → v{} ({})\nAlasan: {}\nBackup: {}\nTest: {}\n\n{}",
            slug,
            old_v,
            new_v,
            new_manifest.lang,
            reason.as_deref().unwrap_or("-"),
            backup_dir.display(),
            test_text,
            truncate_chars(&diff.info.text, 2500)
        );
        self.skill_activity(
            "Skill diperbarui",
            summary.clone(),
            Some(detail_activity),
            true,
        );
        let content = format!(
            "Skill '{}' diperbarui: v{} → v{} (lang={}, entry={}).\nTest: {}\nPanggil `skill_{}` untuk memakai versi baru. Diff, backup & rollback tersedia.",
            slug, old_v, new_v, new_manifest.lang, new_manifest.entry, test_text, slug
        );
        ToolOutcome::ok(
            kind,
            content,
            format!(
                "update skill {} v{} → v{} ({} +{} -{})",
                slug, old_v, new_v, new_manifest.lang, diff.info.added, diff.info.removed
            ),
        )
    }

    /// `test_skill(name, args?)` — run a skill without changing it.
    pub(crate) fn tool_test_skill(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Skill;
        let name = str_arg(args, "name")
            .or_else(|| str_arg(args, "slug"))
            .or_else(|| str_arg(args, "skill"))
            .unwrap_or_default();
        if name.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'name' (nama atau slug skill) wajib diisi.");
        }
        let test_args = match obj_arg(args, "args").or_else(|_| obj_arg(args, "test_args")) {
            Ok(v) => v.unwrap_or_else(|| serde_json::json!({})),
            Err(e) => return ToolOutcome::err(kind, e),
        };
        let Some(skill) = self.skills.find(&name).cloned() else {
            return ToolOutcome::err(
                kind,
                format!(
                    "Skill '{}' tidak ditemukan. Skill yang tersedia: {}.",
                    name,
                    self.skills.slugs().join(", ")
                ),
            );
        };
        let slug = skill.slug.clone();
        let detail = format!(
            "Skill: {} v{} ({})\nArgs: {}",
            slug,
            skill.manifest.version,
            skill.manifest.lang,
            truncate_exact(&test_args.to_string(), 700)
        );
        if let Err(e) =
            self.require_permission(cfg, "skill_run", &format!("Test skill: {}", slug), &detail)
        {
            return ToolOutcome::err(kind, e);
        }
        let outcome = skills::run_skill(
            &skill,
            &test_args,
            cfg.skills.timeout_s,
            cfg.workspace.max_output_chars,
            &self.cancel,
        );
        if outcome.ok {
            let content = format!(
                "Test skill '{}' v{} OK.\nArgs: {}\nHasil:\n{}",
                slug,
                skill.manifest.version,
                test_args,
                truncate_chars(
                    outcome.output.trim(),
                    cfg.workspace.max_output_chars.max(1000)
                )
            );
            ToolOutcome::ok(
                kind,
                content,
                format!("test {} v{} OK", slug, skill.manifest.version),
            )
        } else {
            let content = format!(
                "Test skill '{}' v{} GAGAL.\nArgs: {}\n{}",
                slug, skill.manifest.version, test_args, outcome.output
            );
            ToolOutcome {
                ok: false,
                content,
                kind,
                summary: format!("test {} v{} gagal", slug, skill.manifest.version),
            }
        }
    }

    /// Dynamic `skill_<slug>` tool.
    pub(crate) fn tool_run_skill(&mut self, cfg: &Config, name: &str, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Skill;
        let slug = name.strip_prefix("skill_").unwrap_or(name).to_string();
        if self.skills.get(&slug).is_none() {
            // Tool list may be stale after a manual add/remove; reload once.
            self.reload_skills_state();
        }
        let Some(skill) = self.skills.get(&slug).cloned() else {
            return ToolOutcome::err(
                kind,
                format!(
                    "Skill '{}' tidak ditemukan. Skill yang tersedia: {}.",
                    slug,
                    self.skills.slugs().join(", ")
                ),
            );
        };
        if !skill.manifest.enabled {
            return ToolOutcome::err(
                kind,
                format!(
                    "Skill '{}' sedang dinonaktifkan (enabled=false). Aktifkan dulu di panel Skills atau minta user mengaktifkannya.",
                    slug
                ),
            );
        }
        let args_obj = if args.is_object() {
            args.clone()
        } else {
            serde_json::json!({})
        };
        let detail = format!(
            "Skill: {} v{} ({})\nArgs: {}",
            slug,
            skill.manifest.version,
            skill.manifest.lang,
            truncate_exact(&args_obj.to_string(), 800)
        );
        if let Err(e) = self.require_permission(
            cfg,
            "skill_run",
            &format!("Jalankan skill: {}", slug),
            &detail,
        ) {
            return ToolOutcome::err(kind, e);
        }
        let outcome = skills::run_skill(
            &skill,
            &args_obj,
            cfg.skills.timeout_s,
            cfg.workspace.max_output_chars,
            &self.cancel,
        );
        // Track last use (in-memory; merged into shared.skills).
        self.last_used
            .insert(slug.clone(), crate::state::SharedState::now_time());
        self.publish_skills();
        if outcome.ok {
            let first = outcome
                .output
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_string();
            ToolOutcome::ok(
                kind,
                outcome.output,
                format!(
                    "{} v{} · {}",
                    slug,
                    skill.manifest.version,
                    truncate_exact(&first, 90)
                ),
            )
        } else {
            let first = outcome
                .output
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_string();
            ToolOutcome {
                ok: false,
                content: outcome.output,
                kind,
                summary: format!(
                    "{} v{} gagal · {}",
                    slug,
                    skill.manifest.version,
                    truncate_exact(&first, 80)
                ),
            }
        }
    }

    /// `BackendMsg::RunSkillTest` (user-triggered from the Skills playground).
    pub(crate) fn handle_run_skill_test(&mut self, slug: &str, args_json: &str) {
        let cfg = self.config();
        let Some(skill) = self.skills.find(slug).cloned() else {
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Error,
                    "Test skill gagal",
                    format!("Skill '{}' tidak ditemukan", slug),
                    None,
                    false,
                );
                s.toast(format!("Skill '{}' tidak ditemukan", slug), true);
            });
            return;
        };
        let slug = skill.slug.clone();
        let raw = args_json.trim();
        let args: Value = if raw.is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str::<Value>(raw) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Error,
                            "Test skill gagal",
                            format!("Argumen untuk '{}' harus objek JSON", slug),
                            Some(raw.to_string()),
                            false,
                        );
                        s.toast(
                            "Argumen test harus objek JSON, mis. {\"kota\":\"Jakarta\"}",
                            true,
                        );
                    });
                    return;
                }
                Err(e) => {
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Error,
                            "Test skill gagal",
                            format!("JSON argumen tidak valid: {e}"),
                            Some(raw.to_string()),
                            false,
                        );
                        s.toast(format!("JSON argumen tidak valid: {e}"), true);
                    });
                    return;
                }
            }
        };
        let outcome = skills::run_skill(
            &skill,
            &args,
            cfg.skills.timeout_s,
            cfg.workspace.max_output_chars,
            &self.cancel,
        );
        let pretty_args = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
        let detail = format!(
            "Skill: {} v{} ({})\nArgs:\n{}\n\nHasil ({} ms):\n{}",
            slug,
            skill.manifest.version,
            skill.manifest.lang,
            pretty_args,
            outcome.duration_ms,
            outcome.output
        );
        let first = outcome
            .output
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        crate::state::with_shared(&self.shared, |s| {
            if outcome.ok {
                s.add_activity(
                    ActivityKind::Skill,
                    format!("Test skill: {}", slug),
                    format!("OK · {}", truncate_exact(&first, 120)),
                    Some(detail.clone()),
                    true,
                );
                s.toast(
                    format!("Skill '{}' OK: {}", slug, truncate_exact(&first, 80)),
                    false,
                );
            } else {
                s.add_activity(
                    ActivityKind::Skill,
                    format!("Test skill: {}", slug),
                    format!("GAGAL · {}", truncate_exact(&first, 120)),
                    Some(detail.clone()),
                    false,
                );
                s.toast(
                    format!("Skill '{}' gagal: {}", slug, truncate_exact(&first, 100)),
                    true,
                );
                let paths = self.paths.clone();
                let log_line = format!(
                    "{} | {}",
                    truncate_exact(&detail, 200),
                    truncate_exact(&outcome.output, 400)
                );
                crate::backend::tools::log_tool_error(&paths, "skill-test", &log_line);
            }
        });
    }
}
