//! Filespace — a fast, keyboard- and mouse-friendly file explorer for Linux.

mod app;
mod automation;
mod commands;
mod config;
mod desktop;
mod fs;
mod launch_args;
mod model;
mod native_dnd;
mod native_menu;
mod new_files;
mod query;
mod shell_theme;
#[cfg(test)]
mod test_time;
mod ui;
mod window;
mod workspace;

use std::io::Write;

fn main() -> eframe::Result {
    ui::configure_allocator();
    // The Inspector meshes STEP files and plays media in child processes running this binary.
    match std::env::args_os().nth(1).as_deref() {
        Some(a) if a == std::ffi::OsStr::new(fs::mesh::step::HELPER_ARG) => {
            std::process::exit(fs::mesh::step::helper_main());
        }
        Some(a) if a == std::ffi::OsStr::new(ui::media::HELPER_ARG) => {
            std::process::exit(ui::media::helper_main());
        }
        Some(a) if a == std::ffi::OsStr::new(ui::preload::HELPER_ARG) => {
            std::process::exit(ui::preload::helper_main());
        }
        _ => {}
    }
    if let Some(text) = std::env::args_os()
        .nth(1)
        .and_then(|arg| launch_args::answer(&arg))
    {
        // (nobody has to read it to the end)
        let _ = writeln!(std::io::stdout(), "{text}");
        return Ok(());
    }
    let address = std::env::args_os()
        .nth(1)
        .and_then(|a| fs::web::Address::parse(&a.to_string_lossy()));
    let args = std::env::args_os().skip(1);
    let start = launch_args::Start::new(args.filter(|_| address.is_none()));

    let options = eframe::NativeOptions {
        // client-side decorations: the header bar draws the window controls (see ui::chrome)
        viewport: ui::chrome::viewport(
            egui::ViewportBuilder::default()
                .with_title("Filespace")
                .with_app_id("filespace")
                .with_inner_size([1200.0, 760.0])
                .with_min_inner_size([800.0, 480.0])
                .with_drag_and_drop(true),
        ),
        ..Default::default()
    };
    window::run(
        "Filespace",
        options,
        Box::new(move |cc| {
            ui::install_fonts(&cc.egui_ctx);
            let mut app = app::FilespaceApp::new(cc, start.folder);
            app.select_at_start(start.select);
            if let Some(address) = address {
                app.open_web(address);
            }
            Ok(Box::new(app))
        }),
    )
}
