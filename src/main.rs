//! Cockpit — a fast, keyboard- and mouse-friendly file explorer for Linux.

mod app;
mod automation;
mod commands;
mod config;
mod fs;
mod model;
mod query;
mod ui;
mod workspace;

use std::path::PathBuf;

fn main() -> eframe::Result {
    let start: Option<PathBuf> = std::env::args_os().nth(1).map(arg_to_path).map(|p| {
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

/// Accept plain paths and `file://` URIs (desktop launchers pass `%U`).
fn arg_to_path(arg: std::ffi::OsString) -> PathBuf {
    let s = arg.to_string_lossy();
    if let Some(rest) = s.strip_prefix("file://") {
        // strip an optional host ("file://localhost/x")
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or(rest);
        return PathBuf::from(percent_decode(path));
    }
    PathBuf::from(arg)
}

fn percent_decode(s: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    std::ffi::OsString::from_vec(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_args() {
        assert_eq!(arg_to_path("file:///home/a%20b".into()), PathBuf::from("/home/a b"));
        assert_eq!(arg_to_path("file://localhost/tmp".into()), PathBuf::from("/tmp"));
        assert_eq!(arg_to_path("/x/%41".into()), PathBuf::from("/x/%41"));
        assert_eq!(arg_to_path("file:///x%".into()), PathBuf::from("/x%"));
    }
}
