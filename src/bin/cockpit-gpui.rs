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
#[path = "../query.rs"]
mod query;
#[path = "../ui/mod.rs"]
mod ui;
#[path = "../wire.rs"]
mod wire;
#[path = "../workspace.rs"]
mod workspace;
fn main() {
    if std::env::args_os().nth(1).is_some_and(|a| a == fs::root::HELPER_ARG) {
        std::process::exit(fs::root::helper::main());
    }
    gpui_ui::run();
}

#[path = "../launch_args.rs"]
mod launch_args;
