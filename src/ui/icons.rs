//! File-type icons using Phosphor glyphs and per-category colors.

use crate::model::{Entry, EntryKind};
use crate::ui::{Shared, Theme};
use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, vec2};
use egui_phosphor::regular as ph;

/// Broad file category (drives glyph and color).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Folder,
    Image,
    Video,
    Audio,
    Archive,
    Pdf,
    Code,
    Web,
    Text,
    Markdown,
    Spreadsheet,
    Presentation,
    Document,
    Font,
    DiskImage,
    Executable,
    Config,
    Database,
    Package,
    Key,
    BrokenLink,
    Special,
    Other,
}

pub fn category_of_ext(ext: &str) -> Category {
    use Category::*;
    match ext {
        "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "webp" | "bmp" | "ico" | "tif"
        | "tiff" | "tga" | "qoi" | "pbm" | "pgm" | "ppm" | "pnm" | "pam" | "exr" | "hdr"
        | "dds" | "ff" | "svg" | "svgz" | "avif" | "heic" | "heif" | "jxl" | "raw" | "cr2"
        | "nef" | "arw" | "dng" | "xcf" | "psd" | "kra" | "ora" => Image,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "3gp"
        | "ogv" | "ts_video" => Video,
        "mp3" | "flac" | "ogg" | "oga" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff"
        | "aif" | "mid" | "midi" | "ape" => Audio,
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "tbz" | "tbz2" | "xz" | "txz" | "zst" | "tzst"
        | "7z" | "rar" | "lz" | "lzma" | "lz4" | "cab" | "ar" | "cpio" | "z" => Archive,
        "deb" | "rpm" | "apk" | "flatpak" | "snap" | "pkg" | "whl" | "crate" | "gem" | "jar"
        | "war" => Package,
        "pdf" | "xps" | "djvu" => Pdf,
        "rs" | "py" | "pyw" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "c" | "h" | "cc"
        | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "go" | "java" | "kt" | "kts" | "scala"
        | "swift" | "m" | "mm" | "cs" | "fs" | "vb" | "rb" | "php" | "pl" | "pm" | "lua" | "r"
        | "jl" | "dart" | "zig" | "nim" | "hs" | "ml" | "mli" | "ex" | "exs" | "erl" | "clj"
        | "el" | "lisp" | "scm" | "sql" | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat"
        | "cmd" | "vim" | "asm" | "s" | "glsl" | "wgsl" | "hlsl" | "vue" | "svelte" | "cmake"
        | "mk" | "makefile" | "gradle" | "d" | "v" | "sv" | "vhd" | "tcl" | "awk" | "sed"
        | "patch" | "diff" => Code,
        "html" | "htm" | "xhtml" | "css" | "scss" | "sass" | "less" | "xml" | "xsl" | "wasm" => Web,
        "txt" | "text" | "log" | "nfo" | "rst" | "tex" | "srt" | "vtt" | "sub" | "asc" | "rtf" => {
            Text
        }
        "md" | "markdown" | "mdx" | "org" | "adoc" => Markdown,
        "csv" | "tsv" | "xls" | "xlsx" | "xlsm" | "ods" | "fods" | "numbers" => Spreadsheet,
        "ppt" | "pptx" | "odp" | "fodp" | "key" => Presentation,
        "doc" | "docx" | "odt" | "fodt" | "pages" | "epub" | "mobi" | "azw3" | "wpd" => Document,
        "ttf" | "otf" | "woff" | "woff2" | "pcf" | "bdf" | "pfb" => Font,
        "iso" | "img" | "dmg" | "qcow2" | "vdi" | "vmdk" | "vhd_disk" | "vhdx" | "squashfs"
        | "appimage" => DiskImage,
        "exe" | "msi" | "bin" | "run" | "elf" | "so" | "dll" | "o" | "a" | "ko" | "out" => {
            Executable
        }
        "json" | "jsonc" | "json5" | "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf"
        | "config" | "env" | "properties" | "desktop" | "service" | "rules" | "lock"
        | "editorconfig" | "gitignore" | "gitattributes" | "dockerignore" | "plist" | "reg" => {
            Config
        }
        "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" | "dbf" | "parquet" | "arrow" | "feather"
        | "h5" | "hdf5" | "npy" | "npz" => Database,
        "pem" | "crt" | "cer" | "der" | "key_file" | "pub" | "gpg" | "pgp" | "sig" | "p12"
        | "pfx" | "kdbx" => Key,
        _ => Other,
    }
}

pub fn category(entry: &Entry) -> Category {
    match entry.kind {
        EntryKind::Dir => Category::Folder,
        EntryKind::BrokenLink => Category::BrokenLink,
        EntryKind::Special => Category::Special,
        EntryKind::File => {
            let ext = entry.ext();
            let c = category_of_ext(&ext);
            if c == Category::Other {
                let lower = entry.name.to_ascii_lowercase();
                match lower.as_str() {
                    "makefile" | "dockerfile" | "containerfile" | "justfile" | "cmakelists.txt"
                    | "pkgbuild" | "rakefile" => {
                        return Category::Code;
                    }
                    "readme" | "license" | "licence" | "copying" | "authors" | "changelog"
                    | "news" | "todo" => {
                        return Category::Text;
                    }
                    _ => {}
                }
                if ext.is_empty() && entry.mode & 0o111 != 0 {
                    return Category::Executable;
                }
                if lower.starts_with('.') && (lower.ends_with("rc") || lower.ends_with("profile")) {
                    return Category::Config;
                }
            }
            c
        }
    }
}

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

fn code_glyph(ext: &str) -> (&'static str, Color32) {
    let rgb = Color32::from_rgb;
    match ext {
        "rs" => (ph::FILE_RS, rgb(0xde, 0xa5, 0x84)),
        "py" | "pyw" => (ph::FILE_PY, rgb(0x5a, 0x9f, 0xd4)),
        "js" | "mjs" | "cjs" => (ph::FILE_JS, rgb(0xe8, 0xd4, 0x4d)),
        "jsx" => (ph::FILE_JSX, rgb(0x61, 0xda, 0xfb)),
        "ts" => (ph::FILE_TS, rgb(0x4a, 0x8f, 0xdb)),
        "tsx" => (ph::FILE_TSX, rgb(0x4a, 0x8f, 0xdb)),
        "c" | "h" => (ph::FILE_C, rgb(0x7e, 0xa6, 0xd8)),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => (ph::FILE_CPP, rgb(0x6c, 0x9e, 0xe0)),
        "cs" => (ph::FILE_C_SHARP, rgb(0x9b, 0x7b, 0xd8)),
        "go" => (ph::FILE_CODE, rgb(0x29, 0xbe, 0xd8)),
        "java" | "kt" | "kts" | "scala" => (ph::FILE_CODE, rgb(0xe0, 0x8a, 0x4c)),
        "sql" => (ph::FILE_SQL, rgb(0xe5, 0xc0, 0x7b)),
        "vue" => (ph::FILE_VUE, rgb(0x41, 0xb8, 0x83)),
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" => {
            (ph::TERMINAL_WINDOW, rgb(0x8c, 0xd0, 0x6a))
        }
        "rb" => (ph::FILE_CODE, rgb(0xe0, 0x5a, 0x5a)),
        "php" => (ph::FILE_CODE, rgb(0x8f, 0x93, 0xd8)),
        "lua" => (ph::FILE_CODE, rgb(0x5d, 0x7b, 0xe0)),
        "patch" | "diff" => (ph::FILE_CODE, rgb(0x9c, 0xc5, 0x7a)),
        _ => (ph::FILE_CODE, rgb(0x6c, 0xb6, 0xe8)),
    }
}

/// (glyph, color) for an entry: folders, images, video, audio, archives, code, text, docs,
/// executables, links (link overlay handled by the caller via `is_symlink`), etc.
pub fn icon_for(entry: &Entry, theme: &Theme) -> (&'static str, Color32) {
    use Category::*;
    let rgb = Color32::from_rgb;
    let ext = entry.ext();
    let (g, c) = match category(entry) {
        Folder => return (ph::FOLDER, theme.folder),
        BrokenLink => return (ph::LINK_BREAK, theme.error),
        Special => return (ph::FILE_DASHED, theme.text_dim),
        Image => (
            match ext.as_str() {
                "png" => ph::FILE_PNG,
                "jpg" | "jpeg" | "jpe" | "jfif" => ph::FILE_JPG,
                "svg" | "svgz" => ph::FILE_SVG,
                _ => ph::FILE_IMAGE,
            },
            rgb(0xc0, 0x8c, 0xe0),
        ),
        Video => (ph::FILE_VIDEO, rgb(0xe8, 0x6a, 0x7a)),
        Audio => (ph::FILE_AUDIO, rgb(0x4e, 0xc9, 0xb8)),
        Archive => (ph::FILE_ZIP, rgb(0xd8, 0x9c, 0x5a)),
        Package => (ph::PACKAGE, rgb(0xd8, 0x9c, 0x5a)),
        Pdf => (ph::FILE_PDF, rgb(0xe5, 0x5b, 0x55)),
        Code => code_glyph(&ext),
        Web => (
            match ext.as_str() {
                "html" | "htm" | "xhtml" => ph::FILE_HTML,
                "css" | "scss" | "sass" | "less" => ph::FILE_CSS,
                _ => ph::FILE_CODE,
            },
            match ext.as_str() {
                "html" | "htm" | "xhtml" => rgb(0xe8, 0x74, 0x4f),
                "css" | "scss" | "sass" | "less" => rgb(0xa0, 0x7c, 0xe0),
                _ => rgb(0x9a, 0xb4, 0xc8),
            },
        ),
        Text => (ph::FILE_TXT, rgb(0xb4, 0xbc, 0xc6)),
        Markdown => (ph::FILE_MD, rgb(0x8a, 0xb4, 0xf0)),
        Spreadsheet => (
            if ext == "csv" || ext == "tsv" {
                ph::FILE_CSV
            } else {
                ph::FILE_XLS
            },
            rgb(0x4c, 0xc0, 0x6c),
        ),
        Presentation => (ph::FILE_PPT, rgb(0xf0, 0x88, 0x3e)),
        Document => (ph::FILE_DOC, rgb(0x5a, 0x92, 0xe8)),
        Font => (ph::TEXT_AA, rgb(0xd0, 0xa8, 0xe0)),
        DiskImage => (ph::DISC, rgb(0xa8, 0xb4, 0xc0)),
        Executable => (ph::APP_WINDOW, rgb(0x7e, 0xd8, 0x8c)),
        Config => (ph::GEAR_SIX, rgb(0x9c, 0xa8, 0xb6)),
        Database => (ph::DATABASE, rgb(0xe5, 0xc0, 0x7b)),
        Key => (ph::KEY, rgb(0xe0, 0xc0, 0x60)),
        Other => (ph::FILE, theme.text_dim),
    };
    (g, shade(c, theme))
}

/// Small glyph drawn inside the folder icon for well-known XDG folders in the home directory.
pub fn special_folder_badge(entry: &Entry) -> Option<&'static str> {
    if !entry.is_dir() {
        return None;
    }
    static HOME: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(dirs::home_dir).as_deref()?;
    if entry.path == home {
        return Some(ph::HOUSE);
    }
    if entry.path.parent() != Some(home) {
        return None;
    }
    Some(match entry.name.as_str() {
        "Desktop" => ph::DESKTOP,
        "Downloads" => ph::DOWNLOAD_SIMPLE,
        "Documents" => ph::FILE_TEXT,
        "Pictures" => ph::IMAGE,
        "Music" => ph::MUSIC_NOTES,
        "Videos" => ph::FILM_STRIP,
        "Templates" => ph::FILE_PLUS,
        "Public" => ph::USERS,
        _ => return None,
    })
}

/// Cockpit's folder for a folder entry, unless the desktop's icons are chosen for them.
pub fn folder_icon(
    entry: &Entry,
    sh: &mut Shared,
    size: f32,
) -> Option<crate::ui::sysicons::SysIcon> {
    let colors = entry
        .is_dir()
        .then(|| sh.cfg.folder_icons.colors(sh.theme.accent))??;
    sh.assets.icons.folder(colors, size)
}

/// Paint `entry`'s icon from the desktop icon theme (Adwaita, Breeze, Papirus, …) fitted into a
/// `size`×`size` square (logical px, aspect kept, pixel-snapped) centered in `rect`. While the
/// theme icon is loading — or if the theme has none — the Phosphor glyph is drawn instead.
/// Symlinks get the theme's `emblem-symbolic-link` emblem (or the arrow overlay); network mount
/// points get `folder-remote`. No file I/O: lookups and rasterization run in the background.
/// Folders are drawn with [`folder_icon`] by default, with a badge for XDG and network folders.
pub fn paint_entry_icon(painter: &Painter, rect: Rect, entry: &Entry, sh: &mut Shared, size: f32) {
    let drawn = paint_entry_shape(painter, rect, entry, sh, size);
    paint_entry_marks(painter, drawn, entry, sh, size);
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
/// Returns where it was drawn.
pub fn paint_entry_shape(
    painter: &Painter,
    rect: Rect,
    entry: &Entry,
    sh: &mut Shared,
    size: f32,
) -> Rect {
    let theme = sh.theme;
    let remote = is_remote(entry, sh);
    sh.assets.icons.set_palette(theme.text, theme.accent);
    match folder_icon(entry, sh, size).or_else(|| sh.assets.icons.entry_icon(entry, size, remote)) {
        Some(ic) => paint_sys_icon(painter, &ic, rect.center(), size, theme.text),
        None => {
            paint_glyph(painter, rect, entry, theme, size);
            Rect::from_center_size(rect.center(), vec2(size, size))
        }
    }
}

/// The badge of Cockpit's own folder icon and the link emblem, over an icon in `drawn`.
pub fn paint_entry_marks(
    painter: &Painter,
    drawn: Rect,
    entry: &Entry,
    sh: &mut Shared,
    size: f32,
) {
    let mut shape = drawn;
    if folder_icon(entry, sh, size).is_some() {
        // The drawing spans 22..108 of its 128 units, and its front panel 56..108.
        let unit = drawn.height() / 128.0;
        shape.max.y = drawn.top() + 110.0 * unit;
        let badge = if is_remote(entry, sh) {
            Some(ph::NETWORK)
        } else {
            special_folder_badge(entry)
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
        paint_link_emblem(painter, shape, size, sh);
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
    use egui::emath::GuiRounding;
    let [w, h] = icon.tex.size();
    let s = size / (w.max(h).max(1) as f32);
    let ppp = painter.pixels_per_point();
    let r = Rect::from_center_size(center, vec2(w as f32 * s, h as f32 * s));
    let r = Rect::from_min_size(r.min.round_to_pixels(ppp), r.size());
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.image(
        icon.tex.id(),
        r,
        uv,
        if icon.symbolic { tint } else { Color32::WHITE },
    );
    r
}

/// Link emblem at the bottom-right of an icon drawn in `icon_rect`.
fn paint_link_emblem(painter: &Painter, icon_rect: Rect, size: f32, sh: &mut Shared) {
    let es = (size * 0.45).clamp(10.0, 32.0).round();
    match sh.assets.icons.named_icon(&["emblem-symbolic-link"], es) {
        Some(ic) => {
            let c = icon_rect.right_bottom() - vec2(es * 0.4, es * 0.4);
            paint_sys_icon(painter, &ic, c, es, sh.theme.text);
        }
        None => paint_link_overlay(painter, icon_rect.left_bottom(), size, sh.theme),
    }
}

/// Paint an entry icon centered in `rect` with glyph height `size`: fill-variant folders
/// (with a badge for XDG folders), category glyphs for files, and a link arrow overlay for symlinks.
#[allow(dead_code)]
pub fn paint_icon(painter: &Painter, rect: Rect, entry: &Entry, theme: &Theme, size: f32) {
    paint_glyph(painter, rect, entry, theme, size);
    if entry.is_symlink && entry.kind != EntryKind::BrokenLink {
        let c = rect.center();
        paint_link_overlay(
            painter,
            Pos2::new(c.x - size * 0.5, c.y + size * 0.5),
            size,
            theme,
        );
    }
}

/// Phosphor glyph for an entry (no link overlay).
fn paint_glyph(painter: &Painter, rect: Rect, entry: &Entry, theme: &Theme, size: f32) {
    let (glyph, color) = icon_for(entry, theme);
    let c = rect.center();
    if entry.is_dir() {
        painter.text(
            c,
            Align2::CENTER_CENTER,
            glyph,
            FontId::new(size, fill_family()),
            color,
        );
        if let Some(badge) = special_folder_badge(entry) {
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

/// Small arrow badge in the bottom-left corner (anchor = bottom-left of the icon).
pub fn paint_link_overlay(painter: &Painter, bottom_left: Pos2, size: f32, theme: &Theme) {
    let s = (size * 0.48).max(8.0);
    let r = Rect::from_min_size(
        Pos2::new(bottom_left.x - 1.0, bottom_left.y - s + 1.0),
        vec2(s, s),
    );
    painter.rect(
        r,
        2.0,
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
                if category(entry) == Category::Executable {
                    "Program".into()
                } else {
                    "File".into()
                }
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
