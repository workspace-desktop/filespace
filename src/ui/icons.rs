//! File-type icons using Phosphor glyphs and per-category colors.

use crate::model::{Entry, EntryKind};
use crate::ui::file_icon::FileIcon;
use crate::ui::folder_preview::Front;
use crate::ui::sysicons::OwnIcon;
use crate::ui::{Shared, Theme};
use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Stroke, TextureHandle, Vec2, vec2};
use egui_phosphor::regular as ph;

/// Broad file category (drives glyph and color).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Folder,
    Image,
    Video,
    Audio,
    Playlist,
    Model,
    Archive,
    Pdf,
    Code,
    Web,
    Text,
    Markdown,
    Spreadsheet,
    Presentation,
    Document,
    Mail,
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
        | "cr3" | "nef" | "arw" | "orf" | "rw2" | "raf" | "dng" | "jp2" | "xcf" | "psd" | "kra"
        | "ora" => Image,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "3gp"
        | "ogv" | "ts_video" | "m2ts" | "vob" | "mxf" => Video,
        "mp3" | "flac" | "ogg" | "oga" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff"
        | "aif" | "mid" | "midi" | "ape" | "mka" | "m4b" | "wv" | "ac3" | "xm" | "s3m" | "it"
        | "mptm" => Audio,
        "m3u" | "m3u8" | "pls" | "xspf" | "cue" => Playlist,
        "obj" | "stl" | "ply" | "gltf" | "glb" | "3mf" | "step" | "stp" | "iges" | "igs"
        | "blend" | "fbx" | "dae" | "3ds" | "3dm" | "usd" | "usda" | "usdc" | "usdz" | "off"
        | "amf" | "wrl" | "x3d" | "c4d" | "skp" | "f3d" | "fcstd" | "dwg" | "dxf" | "vox"
        | "bbmodel" => Model,
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "tbz" | "tbz2" | "xz" | "txz" | "zst" | "tzst"
        | "7z" | "rar" | "lz" | "lzma" | "lz4" | "cab" | "ar" | "cpio" | "z" => Archive,
        "deb" | "rpm" | "apk" | "flatpak" | "snap" | "pkg" | "whl" | "crate" | "gem" | "jar"
        | "war" | "msix" | "xpi" | "crx" | "vsix" | "nupkg" => Package,
        "pdf" | "xps" | "djvu" => Pdf,
        "rs" | "py" | "pyw" | "pyi" | "ipynb" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx"
        | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "go" | "java" | "kt"
        | "kts" | "scala" | "swift" | "m" | "mm" | "cs" | "fs" | "vb" | "rb" | "php" | "pl"
        | "pm" | "lua" | "r" | "jl" | "dart" | "zig" | "nim" | "hs" | "ml" | "mli" | "ex"
        | "exs" | "erl" | "clj" | "el" | "lisp" | "scm" | "sql" | "sh" | "bash" | "zsh"
        | "fish" | "ps1" | "bat" | "cmd" | "vim" | "asm" | "s" | "glsl" | "wgsl" | "hlsl"
        | "vue" | "svelte" | "cmake" | "mk" | "makefile" | "gradle" | "d" | "v" | "sv" | "vhd"
        | "tcl" | "awk" | "sed" | "patch" | "diff" | "psm1" | "vert" | "frag" | "nix" | "proto"
        | "graphql" | "gql" | "astro" | "gd" | "groovy" | "tf" => Code,
        "html" | "htm" | "xhtml" | "css" | "scss" | "sass" | "less" | "xml" | "xsl" | "xslt"
        | "xsd" | "dtd" | "xaml" | "rss" | "atom" | "wasm" => Web,
        "txt" | "text" | "log" | "nfo" | "rst" | "tex" | "srt" | "vtt" | "ass" | "sub" | "asc" => {
            Text
        }
        "md" | "markdown" | "mdx" | "org" | "adoc" => Markdown,
        "csv" | "tsv" | "xls" | "xlsx" | "xlsm" | "ods" | "fods" | "numbers" => Spreadsheet,
        "ppt" | "pptx" | "odp" | "fodp" | "key" => Presentation,
        "doc" | "docx" | "odt" | "fodt" | "rtf" | "pages" | "wpd" | "epub" | "mobi" | "azw"
        | "azw3" | "fb2" | "cbz" | "cbr" => Document,
        "eml" | "msg" | "mbox" => Mail,
        "ttf" | "otf" | "ttc" | "eot" | "woff" | "woff2" | "pcf" | "bdf" | "pfb" => Font,
        "iso" | "img" | "dmg" | "qcow2" | "vdi" | "vmdk" | "vhd_disk" | "vhdx" | "squashfs"
        | "appimage" => DiskImage,
        "exe" | "msi" | "bin" | "run" | "elf" | "so" | "dll" | "o" | "a" | "ko" | "out" => {
            Executable
        }
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" | "webmanifest" | "toml"
        | "yaml" | "yml" | "ini" | "cfg" | "conf" | "config" | "env" | "properties" | "desktop"
        | "service" | "rules" | "lock" | "editorconfig" | "gitignore" | "gitattributes"
        | "dockerignore" | "plist" | "reg" => Config,
        "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" | "dbf" | "parquet" | "arrow" | "feather"
        | "h5" | "hdf5" | "npy" | "npz" => Database,
        "pem" | "crt" | "cer" | "der" | "key_file" | "pub" | "gpg" | "pgp" | "sig" | "p12"
        | "pfx" | "kdbx" => Key,
        _ => Other,
    }
}

pub fn category(entry: &Entry) -> Category {
    category_for(entry, &entry.ext())
}

/// [`category`] for callers that already have `ext`, the entry's extension.
pub fn category_for(entry: &Entry, ext: &str) -> Category {
    match entry.kind {
        EntryKind::Dir => Category::Folder,
        EntryKind::BrokenLink => Category::BrokenLink,
        EntryKind::Special => Category::Special,
        EntryKind::File => {
            let c = category_of_ext(ext);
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
    let (g, c) = match category_for(entry, &ext) {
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
        Playlist => (ph::PLAYLIST, rgb(0x4e, 0xc9, 0xb8)),
        Model => (ph::CUBE, rgb(0xc0, 0x8c, 0xe0)),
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
        Mail => (ph::ENVELOPE_SIMPLE, rgb(0x5a, 0x92, 0xe8)),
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
/// and rasterization run in the background. By default folders and files have Cockpit's own icons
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

/// The badge on Cockpit's own folder icon and the link badge, over what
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
                if category_for(entry, &ext) == Category::Executable {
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
