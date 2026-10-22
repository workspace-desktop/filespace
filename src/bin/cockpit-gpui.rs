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
    gpui_ui::run();
}

#[path = "../launch_args.rs"]
mod launch_args;
