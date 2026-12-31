//! Experimental native GPUI frontend; egui is the primary application. Shared model and file services, separate window renderer.
#![allow(dead_code)]
#[path = "../app.rs"]
mod app;
#[path = "../automation.rs"]
mod automation;
#[path = "../commands.rs"]
mod commands;
#[path = "../config.rs"]
mod config;
#[path = "../desktop.rs"]
mod desktop;
#[path = "../fs/mod.rs"]
mod fs;
#[path = "../gpui_ui/mod.rs"]
mod gpui_ui;
#[path = "../model.rs"]
mod model;
#[path = "../native_dnd.rs"]
mod native_dnd;
#[path = "../native_menu/mod.rs"]
mod native_menu;
#[path = "../new_files.rs"]
mod new_files;
#[path = "../query.rs"]
mod query;
#[path = "../shell_theme/mod.rs"]
mod shell_theme;
#[cfg(test)]
#[path = "../test_time.rs"]
mod test_time;
#[path = "../ui/mod.rs"]
mod ui;
#[path = "../window.rs"]
mod window;
#[path = "../workspace.rs"]
mod workspace;
fn main() {
    ui::configure_allocator();
    // The shared Inspector loader meshes STEP files and plays media in child processes.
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
    gpui_ui::run();
}

#[path = "../launch_args.rs"]
mod launch_args;
