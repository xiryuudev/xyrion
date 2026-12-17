//! Extra display windows opened by the assistant (`tampilkan` tool / `show`).
//!
//! Each artifact gets its own immediate egui viewport, so several can be open
//! at once. Artifact content is Markdown (rendered by [`crate::ui::markdown`]),
//! including fenced code blocks and Mermaid diagrams.

use std::collections::HashMap;

use eframe::egui;

use crate::state::{Artifact, Shared};
use crate::ui::markdown::{self, MarkdownCache};
use crate::ui::theme::Theme;

#[derive(Default)]
pub struct ArtifactWindows {
    caches: HashMap<u64, MarkdownCache>,
}

impl ArtifactWindows {
    /// Called every frame from the app. Opens/updates a viewport for each
    /// still-open artifact and removes caches for closed ones.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        shared: &Shared,
        artifacts: &[Artifact],
        theme: &Theme,
    ) {
        // Drop caches of artifacts that are no longer present or were closed.
        let live: std::collections::HashSet<u64> = artifacts
            .iter()
            .filter(|a| !a.closed)
            .map(|a| a.id)
            .collect();
        self.caches.retain(|id, _| live.contains(id));

        for art in artifacts {
            if art.closed {
                continue;
            }
            let cache = self.caches.entry(art.id).or_insert_with(MarkdownCache::new);
            let viewport_id = egui::ViewportId::from_hash_of(format!("xyrion-artifact-{}", art.id));
            let title = format!("Xyrion — {}", shorten_title(&art.title));
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([760.0, 560.0])
                .with_min_inner_size([360.0, 260.0])
                .with_resizable(true);
            let mut close_requested = false;
            ctx.show_viewport_immediate(viewport_id, builder, |vctx, _class| {
                if vctx.input(|i| i.viewport().close_requested()) {
                    close_requested = true;
                }
                let mut visuals = egui::Visuals::dark();
                visuals.panel_fill = theme.bg;
                visuals.window_fill = theme.panel;
                visuals.window_stroke = egui::Stroke::new(1.0, theme.border);
                visuals.hyperlink_color = theme.accent_bright;
                visuals.override_text_color = Some(theme.text);
                vctx.set_visuals(visuals);
                let frame = egui::Frame::NONE
                    .fill(theme.bg)
                    .inner_margin(egui::Margin::same(18));
                egui::CentralPanel::default().frame(frame).show(vctx, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            markdown::render(ui, &art.content, cache, theme.accent_bright);
                        });
                });
            });
            if close_requested {
                if let Ok(mut guard) = shared.lock() {
                    if let Some(found) = guard.artifacts.iter_mut().find(|a| a.id == art.id) {
                        found.closed = true;
                    }
                }
            }
        }
    }
}

fn shorten_title(title: &str) -> String {
    let single_line = title.trim().replace(['\n', '\r'], " ");
    if single_line.chars().count() <= 64 {
        single_line
    } else {
        let cut: String = single_line.chars().take(61).collect();
        format!("{cut}…")
    }
}
