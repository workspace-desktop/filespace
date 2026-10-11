//! File-type icons using Phosphor glyphs and per-category colors.

use crate::model::Entry;
use crate::ui::Theme;
use egui::Color32;

/// (glyph, color) for an entry: folders, images, video, audio, archives, code, text, docs,
/// executables, links (link overlay handled by the caller via `is_symlink`), etc.
pub fn icon_for(entry: &Entry, theme: &Theme) -> (&'static str, Color32) {
    if entry.is_dir() {
        (egui_phosphor::regular::FOLDER, theme.folder)
    } else {
        (egui_phosphor::regular::FILE, theme.text_dim)
    }
}

/// Human type label: "Folder", "PNG image", "Rust source", "Text document"…
pub fn type_label(entry: &Entry) -> String {
    if entry.is_dir() { "Folder".into() } else { format!("{} file", entry.ext().to_uppercase()) }
}

/// Font family holding the Phosphor *fill* glyphs (same codepoints as regular).
pub fn fill_family() -> egui::FontFamily {
    egui::FontFamily::Name("phosphor-fill".into())
}
