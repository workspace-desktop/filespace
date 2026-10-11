//! Cockpit — a fast, keyboard- and mouse-friendly file explorer for Linux.

mod app;
mod commands;
mod config;
mod fs;
mod model;
mod query;
mod ui;
mod workspace;

use std::path::PathBuf;

fn main() -> eframe::Result {
    let start: Option<PathBuf> = std::env::args_os().nth(1).map(PathBuf::from).map(|p| {
        let p = if p.is_relative() { std::env::current_dir().unwrap_or_default().join(p) } else { p };
        app::normalize(&p)
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cockpit")
            .with_app_id("cockpit")
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Cockpit",
        options,
        Box::new(move |cc| {
            let mut fonts = egui::FontDefinitions::default();
            egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
            add_fill_variant(&mut fonts);
            cc.egui_ctx.set_fonts(fonts);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            Ok(Box::new(app::CockpitApp::new(cc, start)))
        }),
    )
}

/// Register the Phosphor "fill" variant as the named family `phosphor-fill`
/// (select with `RichText::family(ui::icons::fill_family())`).
fn add_fill_variant(fonts: &mut egui::FontDefinitions) {
    egui_phosphor::add_font_bytes_as_family(fonts, "phosphor-fill", egui_phosphor::Variant::Fill.font_bytes());
}
