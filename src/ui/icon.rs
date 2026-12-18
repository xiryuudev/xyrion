//! Window / application icon loaded from the bundled PNG (converted from the
//! user-supplied `xyrion_icons.jpeg`). The tray uses a dedicated orb crop
//! (`assets/xyrion-tray.png`, handled in `ui::tray`); windows use the full
//! rounded-square app icon.

use std::sync::{Arc, OnceLock};

use eframe::egui;

/// Bundle the full app icon at 256 px as an `egui::IconData` (RGBA8).
pub fn app_icon() -> Arc<egui::IconData> {
    static ICON: OnceLock<Arc<egui::IconData>> = OnceLock::new();
    ICON.get_or_init(|| {
        let bytes = include_bytes!("../../assets/xyrion.png");
        match image::load_from_memory(bytes) {
            Ok(img) => {
                let resized = img
                    .resize_exact(256, 256, image::imageops::FilterType::Lanczos3)
                    .to_rgba8();
                let (width, height) = resized.dimensions();
                Arc::new(egui::IconData {
                    rgba: resized.into_raw(),
                    width,
                    height,
                })
            }
            Err(_) => Arc::new(egui::IconData {
                rgba: vec![0, 0, 0, 255],
                width: 1,
                height: 1,
            }),
        }
    })
    .clone()
}
