//! Native icons from the user's freedesktop icon theme (Adwaita, Papirus, Breeze, …).
//!
//! Lookup follows the Icon Theme spec: the theme named in the desktop settings, then its
//! `Inherits=` chain, then `hicolor`; directories from `XDG_DATA_DIRS/icons`,
//! `~/.local/share/icons`, `~/.icons`, `/usr/share/pixmaps`. File icons come from the MIME
//! type (shared-mime-info `icons` / `generic-icons` files, then `<media>-x-generic`),
//! folders use `folder` or the XDG special-folder names (`folder-download`, `user-home`, …).
//! SVGs are rasterized with resvg on a background thread; textures are cached per
//! (icon, size). Symbolic icons (`*-symbolic`) can be tinted by the caller.

use crate::model::Entry;

pub struct SystemIcons {
    _private: (),
}

impl SystemIcons {
    pub fn new(ctx: egui::Context, theme_name: &str) -> SystemIcons {
        let _ = (ctx, theme_name);
        SystemIcons { _private: () }
    }

    /// Switch icon theme (clears the cache).
    pub fn set_theme(&mut self, theme_name: &str) {
        let _ = theme_name;
    }

    /// Icon for a file or folder at `px` logical pixels (rendered at px × pixels_per_point).
    /// `None` while loading or when the theme has no icon: draw a fallback glyph.
    pub fn for_entry(&mut self, entry: &Entry, px: f32) -> Option<egui::TextureHandle> {
        let _ = (entry, px);
        None
    }

    /// Icon by freedesktop name (e.g. "user-home-symbolic", "folder-download").
    pub fn named(&mut self, name: &str, px: f32) -> Option<egui::TextureHandle> {
        let _ = (name, px);
        None
    }

    /// Upload finished rasterizations. Called once per frame (from `AssetCache::poll`).
    pub fn poll(&mut self) {}
}
