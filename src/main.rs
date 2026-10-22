//! Cockpit — a fast, keyboard- and mouse-friendly file explorer for Linux.

mod app;
mod automation;
mod commands;
mod config;
mod desktop;
mod fs;
mod launch_args;
mod model;
mod native_dnd;
mod query;
mod ui;
mod wire;
mod workspace;

use std::path::PathBuf;

fn main() -> eframe::Result {
    if std::env::args_os().nth(1).is_some_and(|a| a == fs::root::HELPER_ARG) {
        std::process::exit(fs::root::helper::main());
    }
    let start: Option<PathBuf> = std::env::args_os().nth(1).map(launch_args::arg_to_path).map(|p| {
        let p = if p.is_relative() { std::env::current_dir().unwrap_or_default().join(p) } else { p };
        app::normalize(&p)
    });

    let options = eframe::NativeOptions {
        // client-side decorations: the header bar draws the window controls (see ui::chrome)
        viewport: ui::chrome::viewport(
            egui::ViewportBuilder::default()
                .with_title("Cockpit")
                .with_app_id("cockpit")
                .with_inner_size([1200.0, 760.0])
                .with_min_inner_size([800.0, 480.0])
                .with_drag_and_drop(true),
        ),
        ..Default::default()
    };
    eframe::run_native(
        "Cockpit",
        options,
        Box::new(move |cc| {
            ui::install_fonts(&cc.egui_ctx);
            Ok(Box::new(app::CockpitApp::new(cc, start)))
        }),
    )
}
