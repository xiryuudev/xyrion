//! Native `inbox` tool (Q7): the AI's own access to the app Inbox without
//! touching SQLite through bash. Every mutation refreshes `SharedState.inbox`
//! so the Inbox tab updates live.

use crate::backend::tools::ToolOutcome;
use crate::backend::{truncate_exact, Worker};
use crate::config::Config;
use crate::state::ActivityKind;
use serde_json::Value;

fn id_arg(args: &Value) -> Option<i64> {
    match args.get("id") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().trim_start_matches('#').parse::<i64>().ok(),
        _ => None,
    }
}

fn format_items(items: &[crate::state::InboxItem], limit: usize) -> String {
    if items.is_empty() {
        return "Inbox kosong.".into();
    }
    let unread = items.iter().filter(|i| !i.read).count();
    let mut out = format!("Inbox ({} item, {} belum dibaca):\n", items.len(), unread);
    for it in items.iter().take(limit) {
        let body: String = it.body.replace('\n', " ").chars().take(240).collect();
        out.push_str(&format!(
            "#{} [{}] {} · {}: {}\n",
            it.id,
            if it.read { "dibaca" } else { "baru" },
            it.created_at,
            truncate_exact(it.title.trim(), 80),
            body
        ));
    }
    if items.len() > limit {
        out.push_str(&format!("… dan {} item lain.\n", items.len() - limit));
    }
    out
}

impl Worker {
    pub(crate) fn tool_inbox(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action_raw = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list")
            .trim()
            .to_ascii_lowercase();
        if let Err(e) = self.require_permission(
            cfg,
            "inbox",
            &format!(
                "Inbox: {}",
                if action_raw.is_empty() {
                    "list"
                } else {
                    &action_raw
                }
            ),
            "Akses native Inbox aplikasi (list/tandai dibaca/bersihkan).",
        ) {
            return ToolOutcome::err(kind, e);
        }
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list")
            .trim()
            .to_ascii_lowercase();
        let action = if action.is_empty() {
            "list".to_string()
        } else {
            action
        };
        let limit = cfg.jobs.inbox_limit.clamp(20, 2000);
        let reload = |worker: &Worker| -> Result<Vec<crate::state::InboxItem>, String> {
            let list = worker.db.list_inbox(limit)?;
            crate::state::with_shared(&worker.shared, |s| s.inbox = list.clone());
            Ok(list)
        };
        match action.as_str() {
            "list" => match reload(self) {
                Ok(items) => {
                    let unread = items.iter().filter(|i| !i.read).count();
                    ToolOutcome::ok(
                        kind,
                        format_items(&items, 30),
                        format!("inbox: {} item ({} baru)", items.len(), unread),
                    )
                }
                Err(e) => ToolOutcome::err(kind, format!("inbox list gagal: {e}")),
            },
            "mark_read" | "read" => {
                let Some(id) = id_arg(args) else {
                    return ToolOutcome::err(kind, "inbox mark_read butuh 'id' (nomor item, mis. #{12}).");
                };
                match self.db.mark_inbox_read(id) {
                    Ok(()) => {
                        let msg = match reload(self) {
                            Ok(items) => {
                                let target = items.iter().find(|i| i.id == id);
                                if let Some(it) = target {
                                    format!(
                                        "Item #{} ditandai sudah dibaca ({}): {}",
                                        id,
                                        if it.read { "dibaca" } else { "masih baru" },
                                        truncate_exact(it.title.trim(), 80)
                                    )
                                } else {
                                    format!("Item #{} ditandai sudah dibaca.", id)
                                }
                            }
                            Err(e) => format!("Item #{} ditandai, tetapi gagal memuat ulang: {e}", id),
                        };
                        ToolOutcome::ok(kind, msg, format!("inbox: #{} dibaca", id))
                    }
                    Err(e) => ToolOutcome::err(kind, format!("inbox mark_read gagal: {e}")),
                }
            }
            "mark_all_read" | "read_all" | "read-all" => {
                let items = match self.db.list_inbox(limit) {
                    Ok(v) => v,
                    Err(e) => return ToolOutcome::err(kind, format!("inbox mark_all_read gagal: {e}")),
                };
                let unread: Vec<i64> = items.iter().filter(|i| !i.read).map(|i| i.id).collect();
                let mut ok_n = 0usize;
                for id in &unread {
                    if self.db.mark_inbox_read(*id).is_ok() {
                        ok_n += 1;
                    }
                }
                let msg = match reload(self) {
                    Ok(_) => format!(
                        "{} item ditandai sudah dibaca; {} item tersisa di Inbox.",
                        ok_n,
                        items.len()
                    ),
                    Err(e) => format!("{} item ditandai, tetapi gagal memuat ulang: {e}", ok_n),
                };
                ToolOutcome::ok(kind, msg, format!("inbox: {} item dibaca", ok_n))
            }
            "clear" => match self.db.clear_inbox() {
                Ok(()) => {
                    let _ = reload(self);
                    ToolOutcome::ok(kind, "Inbox dibersihkan (0 item).", "inbox: dibersihkan")
                }
                Err(e) => ToolOutcome::err(kind, format!("inbox clear gagal: {e}")),
            },
            other => ToolOutcome::err(
                kind,
                format!(
                    "inbox: action tidak dikenal '{other}' (pakai list|mark_read|mark_all_read|clear; id untuk mark_read)."
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_arg_accepts_number_and_hash_string() {
        assert_eq!(id_arg(&json!({"id": 12})), Some(12));
        assert_eq!(id_arg(&json!({"id": " #7 "})), Some(7));
        assert_eq!(id_arg(&json!({"id": "abc"})), None);
        assert_eq!(id_arg(&json!({})), None);
    }

    #[test]
    fn format_items_shows_ids_and_counts() {
        let items = vec![crate::state::InboxItem {
            id: 5,
            title: "Pengingat".into(),
            body: "Isi".into(),
            read: false,
            created_at: "2026-12-21 20:00:00".into(),
        }];
        let t = format_items(&items, 30);
        assert!(t.contains("#5 [baru]"));
        assert!(t.contains("1 belum dibaca"));
    }
}
