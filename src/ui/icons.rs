//! Drawing the icons of files and folders, and naming their types.

use crate::fs::archive::numbered_part;
use crate::model::{Entry, EntryKind};
use crate::ui::file_icon::FileIcon;
use crate::ui::folder_preview::Front;
use crate::ui::sysicons::OwnIcon;
use crate::ui::{Shared, Theme};
use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, TextureHandle, Vec2, vec2};
use egui_phosphor::regular as ph;

fn shade(c: Color32, theme: &Theme) -> Color32 {
    if theme.dark {
        c
    } else {
        // darken for light backgrounds
        let f = 0.78;
        Color32::from_rgb(
            (c.r() as f32 * f) as u8,
            (c.g() as f32 * f) as u8,
            (c.b() as f32 * f) as u8,
        )
    }
}

/// (glyph, color) for an entry in a line of text, where [`paint_entry_icon`] would be too much.
pub fn icon_for(entry: &Entry, theme: &Theme) -> (&'static str, Color32) {
    let Some(icon) = FileIcon::of(entry) else {
        return match entry.kind {
            EntryKind::Dir => (ph::FOLDER, theme.folder),
            EntryKind::BrokenLink => (ph::LINK_BREAK, theme.error),
            _ => (ph::FILE_DASHED, theme.text_dim),
        };
    };
    if icon == FileIcon::File {
        return (ph::FILE, theme.text_dim);
    }
    let (glyph, color) = icon.glyph();
    let [_, r, g, b] = color.to_be_bytes();
    (glyph, shade(Color32::from_rgb(r, g, b), theme))
}

/// Small glyph drawn inside the folder icon for home and the XDG folders (Downloads, Music …),
/// wherever they are and whatever they are called.
fn special_folder_badge(entry: &Entry, sh: &Shared) -> Option<&'static str> {
    if !entry.is_dir() {
        return None;
    }
    Some(match sh.assets.icons.special_folder(&entry.path)? {
        "user-home" => ph::HOUSE,
        "user-desktop" => ph::DESKTOP,
        "folder-download" => ph::DOWNLOAD_SIMPLE,
        "folder-documents" => ph::FILE_TEXT,
        "folder-pictures" => ph::IMAGE,
        "folder-music" => ph::MUSIC_NOTES,
        "folder-videos" => ph::FILM_STRIP,
        "folder-templates" => ph::FILE_PLUS,
        "folder-publicshare" => ph::USERS,
        _ => return None,
    })
}

/// Paint `entry`'s icon from the desktop icon theme (Adwaita, Breeze, Papirus, …) fitted into a
/// `size`×`size` square (logical px, aspect kept, pixel-snapped) centered in `rect`. While the
/// theme icon is loading — or if the theme has none — the Phosphor glyph is drawn instead.
/// Symlinks get an arrow badge; network mount points get `folder-remote`. No file I/O: lookups
/// and rasterization run in the background. By default folders and files have Filespace's own icons
/// instead, the folders with a badge for XDG and network folders.
pub fn paint_entry_icon(painter: &Painter, rect: Rect, entry: &Entry, sh: &mut Shared, size: f32) {
    let (drawn, front) = paint_entry_shape(painter, rect, entry, sh, size);
    paint_entry_marks(painter, drawn, front, entry, sh, size);
}

fn is_remote(entry: &Entry, sh: &Shared) -> bool {
    entry.is_dir()
        && !entry.is_symlink
        && sh
            .mounts
            .iter()
            .any(|m| m.mount_point == entry.path && crate::ui::sysicons::is_network_fs(&m.fs_type))
}

/// The icon alone, for callers that put something between it and [`paint_entry_marks`].
/// Returns where it was drawn, and what [`paint_folder_preview`] has to know about it.
///
/// [`paint_folder_preview`]: crate::ui::folder_preview::paint_folder_preview
pub fn paint_entry_shape(
    painter: &Painter,
    rect: Rect,
    entry: &Entry,
    sh: &mut Shared,
    size: f32,
) -> (Rect, Front) {
    let theme = sh.theme;
    let own = if entry.is_dir() {
        let colors = sh.cfg.folder_icons.colors(theme.accent);
        colors.map(OwnIcon::Folder)
    } else if sh.cfg.own_file_icons {
        FileIcon::of(entry).map(OwnIcon::File)
    } else {
        None
    };
    if let Some(tex) = own.and_then(|icon| sh.assets.icons.own(icon, size)) {
        let drawn = paint_texture(painter, tex, rect.center(), size, Color32::WHITE);
        return (drawn, Front::Own(tex.id()));
    }
    let remote = is_remote(entry, sh);
    sh.assets.icons.set_palette(theme.text, theme.accent);
    match sh.assets.icons.entry_icon(entry, size, remote) {
        Some(ic) => (
            paint_sys_icon(painter, &ic, rect.center(), size, theme.text),
            Front::Theme(ic.tex.id()),
        ),
        None => {
            paint_glyph(painter, rect, entry, sh, size);
            let drawn = Rect::from_center_size(rect.center(), vec2(size, size));
            (drawn, Front::Glyph)
        }
    }
}

/// The badge on Filespace's own folder icon and the link badge, over what
/// [`paint_entry_shape`] has drawn.
pub fn paint_entry_marks(
    painter: &Painter,
    drawn: Rect,
    front: Front,
    entry: &Entry,
    sh: &Shared,
    size: f32,
) {
    let mut shape = drawn;
    if matches!(front, Front::Own(_)) {
        let unit = drawn.height() / 128.0;
        if entry.is_dir() {
            // The drawing spans 22..108 of its 128 units, and its front panel 56..108.
            shape.max.y = drawn.top() + 110.0 * unit;
        } else {
            // The drawings of files stay 10 units away from the edges.
            shape = drawn.shrink(8.0 * unit);
        }
        let badge = if is_remote(entry, sh) {
            Some(ph::NETWORK)
        } else {
            special_folder_badge(entry, sh)
        };
        if let Some(badge) = badge {
            painter.text(
                drawn.center_top() + vec2(0.0, 82.0 * unit),
                Align2::CENTER_CENTER,
                badge,
                FontId::new(size * 0.34, fill_family()),
                Color32::from_white_alpha(215),
            );
        }
    }
    if entry.is_symlink && entry.kind != EntryKind::BrokenLink {
        paint_link_badge(painter, shape, size, sh.theme);
    }
}

/// Draw a theme icon fitted into a `size` square centered at `center`; symbolic icons are tinted
/// with `tint`. Returns the painted rect.
pub fn paint_sys_icon(
    painter: &Painter,
    icon: &crate::ui::sysicons::SysIcon,
    center: Pos2,
    size: f32,
    tint: Color32,
) -> Rect {
    let tint = if icon.symbolic { tint } else { Color32::WHITE };
    paint_texture(painter, &icon.tex, center, size, tint)
}

fn paint_texture(
    painter: &Painter,
    tex: &TextureHandle,
    center: Pos2,
    size: f32,
    tint: Color32,
) -> Rect {
    use egui::emath::GuiRounding;
    let [w, h] = tex.size();
    let s = size / (w.max(h).max(1) as f32);
    let ppp = painter.pixels_per_point();
    let r = Rect::from_center_size(center, vec2(w as f32 * s, h as f32 * s));
    let r = Rect::from_min_size(r.min.round_to_pixels(ppp), r.size());
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.image(tex.id(), r, uv, tint);
    r
}

/// Phosphor glyph for an entry (no link badge): fill-variant folders with a badge for XDG
/// folders, category glyphs for files.
fn paint_glyph(painter: &Painter, rect: Rect, entry: &Entry, sh: &Shared, size: f32) {
    let (glyph, color) = icon_for(entry, sh.theme);
    let c = rect.center();
    if entry.is_dir() {
        painter.text(
            c,
            Align2::CENTER_CENTER,
            glyph,
            FontId::new(size, fill_family()),
            color,
        );
        if let Some(badge) = special_folder_badge(entry, sh) {
            let dark = Color32::from_black_alpha(150);
            painter.text(
                c + vec2(0.0, size * 0.08),
                Align2::CENTER_CENTER,
                badge,
                FontId::proportional(size * 0.42),
                dark,
            );
        }
    } else {
        painter.text(
            c,
            Align2::CENTER_CENTER,
            glyph,
            FontId::proportional(size),
            color,
        );
    }
}

/// Link badge at the bottom right of an icon or picture in `rect`. Always drawn, because icon
/// themes often have this one as a tiny bitmap only.
pub fn paint_link_badge(painter: &Painter, rect: Rect, size: f32, theme: &Theme) {
    use egui::emath::GuiRounding;
    let s = (size * 0.45).clamp(10.0, 32.0);
    let min = rect.right_bottom() - Vec2::splat(s * 0.9);
    let r = Rect::from_min_size(
        min.round_to_pixels(painter.pixels_per_point()),
        Vec2::splat(s),
    );
    painter.rect(
        r,
        s * 0.2,
        theme.bg,
        Stroke::new(1.0, theme.text_dim),
        egui::StrokeKind::Inside,
    );
    painter.text(
        r.center(),
        Align2::CENTER_CENTER,
        ph::ARROW_UP_RIGHT,
        FontId::proportional(s * 0.8),
        theme.text,
    );
}

fn friendly_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "PNG image",
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG image",
        "gif" => "GIF image",
        "webp" => "WebP image",
        "bmp" => "Bitmap image",
        "ico" => "Icon image",
        "tif" | "tiff" => "TIFF image",
        "svg" | "svgz" => "SVG image",
        "avif" => "AVIF image",
        "heic" | "heif" => "HEIF image",
        "psd" => "Photoshop image",
        "xcf" => "GIMP image",
        "exr" => "OpenEXR image",
        "hdr" => "HDR image",
        "mp4" | "m4v" => "MPEG-4 video",
        "mkv" => "Matroska video",
        "webm" => "WebM video",
        "avi" => "AVI video",
        "mov" => "QuickTime video",
        "m3u8" => "Stream playlist",
        "m3u" | "pls" => "Playlist",
        "mp3" => "MP3 audio",
        "flac" => "FLAC audio",
        "ogg" | "oga" => "Ogg audio",
        "opus" => "Opus audio",
        "wav" => "WAV audio",
        "m4a" | "aac" => "AAC audio",
        "zip" => "ZIP archive",
        "tar" => "Tar archive",
        "gz" | "tgz" => "Gzip archive",
        "bz2" | "tbz" | "tbz2" => "Bzip2 archive",
        "xz" | "txz" => "XZ archive",
        "zst" | "tzst" => "Zstandard archive",
        "7z" => "7-Zip archive",
        "rar" => "RAR archive",
        "deb" => "Debian package",
        "rpm" => "RPM package",
        "jar" => "Java archive",
        "pdf" => "PDF document",
        "rs" => "Rust source",
        "py" | "pyw" => "Python script",
        "js" | "mjs" | "cjs" => "JavaScript",
        "jsx" => "JSX source",
        "ts" => "TypeScript",
        "tsx" => "TSX source",
        "c" => "C source",
        "h" => "C header",
        "cc" | "cpp" | "cxx" => "C++ source",
        "hpp" | "hh" | "hxx" => "C++ header",
        "cs" => "C# source",
        "go" => "Go source",
        "java" => "Java source",
        "kt" | "kts" => "Kotlin source",
        "rb" => "Ruby script",
        "php" => "PHP script",
        "lua" => "Lua script",
        "sh" | "bash" | "zsh" => "Shell script",
        "fish" => "Fish script",
        "sql" => "SQL script",
        "html" | "htm" | "xhtml" => "HTML document",
        "css" => "CSS stylesheet",
        "scss" | "sass" => "Sass stylesheet",
        "xml" => "XML document",
        "txt" | "text" => "Text document",
        "log" => "Log file",
        "md" | "markdown" | "mdx" => "Markdown document",
        "csv" => "CSV spreadsheet",
        "tsv" => "TSV spreadsheet",
        "xls" | "xlsx" | "xlsm" => "Excel spreadsheet",
        "ods" | "fods" => "Calc spreadsheet",
        "ppt" | "pptx" => "PowerPoint presentation",
        "odp" | "fodp" => "Impress presentation",
        "doc" | "docx" => "Word document",
        "odt" | "fodt" => "Writer document",
        "epub" => "EPUB book",
        "ttf" => "TrueType font",
        "otf" => "OpenType font",
        "woff" | "woff2" => "Web font",
        "iso" => "Disc image",
        "img" => "Disk image",
        "appimage" => "AppImage application",
        "exe" => "Windows program",
        "so" => "Shared library",
        "json" | "jsonc" | "json5" => "JSON file",
        "toml" => "TOML file",
        "yaml" | "yml" => "YAML file",
        "ini" | "cfg" | "conf" | "config" => "Configuration file",
        "desktop" => "Desktop entry",
        "lock" => "Lock file",
        "db" | "sqlite" | "sqlite3" => "Database",
        "torrent" => "Torrent",
        "pem" | "crt" | "cer" => "Certificate",
        _ => return None,
    })
}

/// Friendly label for an extension as used by the type filter ("/" = folders, "" = no extension).
pub fn type_label_ext(ext: &str) -> String {
    match ext {
        "/" => "Folder".into(),
        "" => "File".into(),
        e => friendly_ext(e)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} file", e.to_uppercase())),
    }
}

/// Human type label: "Folder", "PNG image", "Rust source", "Text document"…
pub fn type_label(entry: &Entry) -> String {
    match entry.kind {
        EntryKind::Dir => {
            if entry.is_symlink {
                "Folder link".into()
            } else {
                "Folder".into()
            }
        }
        EntryKind::BrokenLink => "Broken link".into(),
        EntryKind::Special => "Special file".into(),
        EntryKind::File => {
            let ext = entry.ext();
            if ext.is_empty() {
                if FileIcon::of(entry) == Some(FileIcon::App) {
                    "Program".into()
                } else {
                    "File".into()
                }
            } else if let Some((whole, n)) = numbered_part(&entry.name) {
                let ext = whole.rsplit('.').next().unwrap_or_default();
                let label = type_label_ext(&ext.to_lowercase());
                // (short, so that the number fits into the column)
                format!("{} part {n}", label.trim_end_matches(" archive"))
            } else {
                type_label_ext(&ext)
            }
        }
    }
}

/// Font family holding the Phosphor *fill* glyphs (same codepoints as regular).
pub fn fill_family() -> egui::FontFamily {
    egui::FontFamily::Name("phosphor-fill".into())
}
