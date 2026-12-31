//! Filespace's own file icons, in the style of its folder icon.
use crate::fs::archive::numbered_part;
use crate::model::{Entry, EntryKind};
use egui_phosphor::regular as ph;
use std::ffi::OsStr;
use std::path::Path;

macro_rules! file_icons {
    ($($icon:ident $file:literal),* $(,)?) => {
        /// A drawing in `assets/files/`, written by `scripts/file-icons.py`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum FileIcon { $($icon),* }

        impl FileIcon {
            #[cfg(test)]
            pub const ALL: &[(Self, &str)] = &[$((Self::$icon, $file)),*];

            pub fn svg(self) -> &'static str {
                match self {
                    $(Self::$icon => include_str!(concat!("../../assets/files/", $file, ".svg"))),*
                }
            }
        }
    };
}

file_icons! {
    // Kinds of files
    App "app", Archive "archive", Audio "audio", Code "code", Config "config",
    Database "database", Diff "diff", Disk "disk", Document "document", Ebook "ebook",
    File "file", Font "font", Image "image", Json "json", Key "key", Mail "mail",
    Markdown "markdown", Model "model", Package "package", Pdf "pdf", Playlist "playlist",
    Presentation "presentation", Shell "shell", Spreadsheet "spreadsheet", Text "text",
    Video "video",
    // Languages and formats that go by their name
    Asm "asm", C "c", Cpp "cpp", Cs "cs", Css "css", Csv "csv", Dart "dart", Ex "ex",
    Glsl "glsl", Go "go", H "h", Hs "hs", Html "html", Ipynb "ipynb", Java "java", Jl "jl",
    Js "js", Jsx "jsx", Kt "kt", Lua "lua", Php "php", Ps1 "ps1", Py "py", R "r", Rb "rb",
    Rs "rs", Scala "scala", Scss "scss", Sql "sql", Svelte "svelte", Svg "svg", Swift "swift",
    Toml "toml", Ts "ts", Tsx "tsx", Vue "vue", Wasm "wasm", Xml "xml", Yaml "yaml", Zig "zig",
}

impl FileIcon {
    /// Whether it is a sheet of paper, which is narrower than the other drawings.
    pub fn is_page(self) -> bool {
        use FileIcon::*;
        !matches!(
            self,
            App | Archive
                | Database
                | Disk
                | Ebook
                | Image
                | Mail
                | Model
                | Package
                | Presentation
                | Shell
                | Video
        )
    }

    /// `None` for folders, broken links, and devices and the like.
    pub fn of(entry: &Entry) -> Option<Self> {
        if entry.kind != EntryKind::File {
            return None;
        }
        // A link shows the type of what it leads to.
        let target = entry.link_target.as_deref().filter(|_| entry.is_symlink);
        let target = target.and_then(Path::file_name).map(OsStr::to_string_lossy);
        let mut names = target.as_deref().into_iter().chain([entry.name.as_str()]);
        Some(names.find_map(Self::of_name).unwrap_or_else(|| {
            // As in `Entry::ext`, a leading dot only hides the file.
            let parts = entry.name.rsplit_once('.');
            let plain = parts.is_none_or(|(stem, _)| stem.is_empty());
            if plain && entry.mode & 0o111 != 0 {
                Self::App
            } else {
                Self::File
            }
        }))
    }

    fn of_name(name: &str) -> Option<Self> {
        let ends_with = |end: &str| {
            let start = name.len().checked_sub(end.len());
            let tail = start.and_then(|at| name.get(at..));
            tail.is_some_and(|tail| tail.eq_ignore_ascii_case(end))
        };
        let mut buffer = [0; 24];
        let icon = match lower(name, &mut buffer) {
            "makefile" | "dockerfile" | "containerfile" | "justfile" | "cmakelists.txt"
            | "pkgbuild" | "rakefile" => Self::Code,
            "readme" | "license" | "licence" | "copying" | "authors" | "changelog" | "news"
            | "todo" => Self::Text,
            ".gitignore" | ".gitattributes" | ".gitmodules" | ".dockerignore" | ".editorconfig"
            | ".env" => Self::Config,
            // (not music, as other .mod files are)
            "go.mod" | "go.sum" | "go.work" => Self::Go,
            // `name`, as a long one does not fit the buffer
            _ if name.starts_with('.') && (ends_with("rc") || ends_with("profile")) => Self::Config,
            _ => {
                let (stem, ext) = name.rsplit_once('.')?;
                if stem.is_empty() {
                    return None;
                }
                // (also "photos.zip.669", while "song.669" is music)
                if numbered_part(name).is_some() {
                    return Some(Self::Archive);
                }
                return Self::of_ext(lower(ext, &mut buffer));
            }
        };
        Some(icon)
    }

    /// The icon for an extension in lower case.
    pub fn of_ext(ext: &str) -> Option<Self> {
        Some(match ext {
            "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "webp" | "bmp" | "ico" | "tif"
            | "tiff" | "tga" | "qoi" | "pbm" | "pgm" | "ppm" | "pnm" | "pam" | "exr" | "hdr"
            | "dds" | "ff" | "avif" | "heic" | "heif" | "jxl" | "jp2" | "raw" | "cr2" | "cr3"
            | "nef" | "arw" | "orf" | "rw2" | "raf" | "dng" | "xcf" | "psd" | "kra" | "ora" => {
                Self::Image
            }
            "svg" | "svgz" => Self::Svg,
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg"
            | "3gp" | "ogv" | "m2ts" | "vob" | "mxf" => Self::Video,
            "mp3" | "flac" | "ogg" | "oga" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff"
            | "aif" | "mid" | "midi" | "kar" | "rmi" | "ape" | "mka" | "m4b" | "wv" | "ac3"
            | "mod" | "xm" | "s3m" | "it" | "mptm" | "stm" | "mtm" | "669" | "okt" | "ult"
            | "mo3" | "dsm" | "nst" | "m15" | "stk" | "med" => Self::Audio,
            "m3u" | "m3u8" | "pls" | "xspf" | "cue" => Self::Playlist,
            "obj" | "stl" | "ply" | "gltf" | "glb" | "3mf" | "step" | "stp" | "iges" | "igs"
            | "blend" | "fbx" | "dae" | "3ds" | "3dm" | "usd" | "usda" | "usdc" | "usdz"
            | "off" | "amf" | "wrl" | "x3d" | "c4d" | "skp" | "f3d" | "fcstd" | "dwg" | "dxf"
            | "vox" | "bbmodel" => Self::Model,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "tbz" | "tbz2" | "xz" | "txz" | "zst"
            | "tzst" | "7z" | "rar" | "lz" | "lzma" | "lz4" | "cab" | "ar" | "cpio" | "z" => {
                Self::Archive
            }
            "deb" | "rpm" | "apk" | "flatpak" | "snap" | "pkg" | "whl" | "crate" | "gem"
            | "jar" | "war" | "msix" | "xpi" | "crx" | "vsix" | "nupkg" => Self::Package,
            "iso" | "img" | "dmg" | "qcow2" | "vdi" | "vmdk" | "vhdx" | "squashfs" => Self::Disk,
            "appimage" | "exe" | "msi" | "bin" | "run" | "elf" | "so" | "dll" | "o" | "a"
            | "ko" | "out" => Self::App,
            "pdf" => Self::Pdf,
            "doc" | "docx" | "odt" | "fodt" | "rtf" | "pages" | "wpd" | "djvu" | "xps" => {
                Self::Document
            }
            "epub" | "mobi" | "azw" | "azw3" | "fb2" | "cbz" | "cbr" => Self::Ebook,
            "txt" | "text" | "log" | "nfo" | "rst" | "tex" | "srt" | "vtt" | "ass" | "sub"
            | "asc" => Self::Text,
            "md" | "markdown" | "mdx" | "org" | "adoc" => Self::Markdown,
            "csv" | "tsv" => Self::Csv,
            "xls" | "xlsx" | "xlsm" | "ods" | "fods" | "numbers" => Self::Spreadsheet,
            "ppt" | "pptx" | "odp" | "fodp" => Self::Presentation,
            "eml" | "msg" | "mbox" => Self::Mail,
            "ttf" | "otf" | "ttc" | "eot" | "woff" | "woff2" | "pcf" | "bdf" | "pfb" => Self::Font,
            "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" | "dbf" | "parquet" | "arrow"
            | "feather" | "h5" | "hdf5" | "npy" | "npz" => Self::Database,
            "key" | "pem" | "crt" | "cer" | "der" | "pub" | "gpg" | "pgp" | "sig" | "p12"
            | "pfx" | "kdbx" => Self::Key,
            "ini" | "cfg" | "conf" | "config" | "env" | "properties" | "desktop" | "service"
            | "rules" | "lock" | "reg" => Self::Config,
            "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" | "webmanifest" => {
                Self::Json
            }
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "xml" | "xsl" | "xslt" | "xsd" | "dtd" | "xaml" | "rss" | "atom" | "plist" => Self::Xml,
            "html" | "htm" | "xhtml" => Self::Html,
            "css" | "less" => Self::Css,
            "scss" | "sass" => Self::Scss,
            "sh" | "bash" | "zsh" | "fish" | "bat" | "cmd" => Self::Shell,
            "ps1" | "psm1" => Self::Ps1,
            "patch" | "diff" => Self::Diff,
            "asm" | "s" => Self::Asm,
            "c" => Self::C,
            "h" => Self::H,
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Self::Cpp,
            "cs" => Self::Cs,
            "dart" => Self::Dart,
            "ex" | "exs" => Self::Ex,
            "glsl" | "vert" | "frag" => Self::Glsl,
            "go" => Self::Go,
            "hs" => Self::Hs,
            "ipynb" => Self::Ipynb,
            "java" => Self::Java,
            "jl" => Self::Jl,
            "js" | "mjs" | "cjs" => Self::Js,
            "jsx" => Self::Jsx,
            "kt" | "kts" => Self::Kt,
            "lua" => Self::Lua,
            "php" => Self::Php,
            "py" | "pyw" | "pyi" => Self::Py,
            "r" => Self::R,
            "rb" => Self::Rb,
            "rs" => Self::Rs,
            "scala" => Self::Scala,
            "sql" => Self::Sql,
            "svelte" => Self::Svelte,
            "swift" => Self::Swift,
            "ts" => Self::Ts,
            "tsx" => Self::Tsx,
            "vue" => Self::Vue,
            "wasm" => Self::Wasm,
            "zig" => Self::Zig,
            "m" | "mm" | "fs" | "vb" | "pl" | "pm" | "nim" | "ml" | "mli" | "erl" | "clj"
            | "el" | "lisp" | "scm" | "vim" | "wgsl" | "hlsl" | "cmake" | "mk" | "makefile"
            | "gradle" | "groovy" | "d" | "v" | "sv" | "vhd" | "tcl" | "awk" | "sed" | "nix"
            | "proto" | "graphql" | "gql" | "astro" | "gd" | "tf" => Self::Code,
            _ => return None,
        })
    }

    /// Whether files of this type are text, for icon themes that do not know them.
    pub fn is_text(self) -> bool {
        use FileIcon::*;
        !matches!(
            self,
            App | Archive
                | Audio
                | Database
                | Disk
                | Document
                | Ebook
                | File
                | Font
                | Image
                | Key
                | Mail
                | Model
                | Package
                | Pdf
                | Playlist
                | Presentation
                | Spreadsheet
                | Video
                | Wasm
        )
    }

    /// A small symbol of one color, for text lines in dialogs and menus.
    pub fn glyph(self) -> (&'static str, u32) {
        match self {
            Self::App => (ph::APP_WINDOW, 0x7ed88c),
            Self::Archive => (ph::FILE_ZIP, 0xd89c5a),
            Self::Audio => (ph::FILE_AUDIO, 0x4ec9b8),
            Self::Config | Self::Json | Self::Toml | Self::Yaml => (ph::GEAR_SIX, 0x9ca8b6),
            Self::Csv => (ph::FILE_CSV, 0x4cc06c),
            Self::Database => (ph::DATABASE, 0xe5c07b),
            Self::Diff => (ph::FILE_CODE, 0x9cc57a),
            Self::Disk => (ph::DISC, 0xa8b4c0),
            Self::Document | Self::Ebook => (ph::FILE_DOC, 0x5a92e8),
            Self::File => (ph::FILE, 0xb4bcc6),
            Self::Font => (ph::TEXT_AA, 0xd0a8e0),
            Self::Image => (ph::FILE_IMAGE, 0xc08ce0),
            Self::Key => (ph::KEY, 0xe0c060),
            Self::Mail => (ph::ENVELOPE_SIMPLE, 0x5a92e8),
            Self::Markdown => (ph::FILE_MD, 0x8ab4f0),
            Self::Model => (ph::CUBE, 0xc08ce0),
            Self::Package => (ph::PACKAGE, 0xd89c5a),
            Self::Pdf => (ph::FILE_PDF, 0xe55b55),
            Self::Playlist => (ph::PLAYLIST, 0x4ec9b8),
            Self::Presentation => (ph::FILE_PPT, 0xf0883e),
            Self::Shell | Self::Ps1 => (ph::TERMINAL_WINDOW, 0x8cd06a),
            Self::Spreadsheet => (ph::FILE_XLS, 0x4cc06c),
            Self::Svg => (ph::FILE_SVG, 0xc08ce0),
            Self::Text => (ph::FILE_TXT, 0xb4bcc6),
            Self::Video => (ph::FILE_VIDEO, 0xe86a7a),
            Self::C | Self::H => (ph::FILE_C, 0x7ea6d8),
            Self::Cpp => (ph::FILE_CPP, 0x6c9ee0),
            Self::Cs => (ph::FILE_C_SHARP, 0x9b7bd8),
            Self::Css | Self::Scss => (ph::FILE_CSS, 0xa07ce0),
            Self::Go => (ph::FILE_CODE, 0x29bed8),
            Self::Html => (ph::FILE_HTML, 0xe8744f),
            Self::Java | Self::Kt | Self::Scala => (ph::FILE_CODE, 0xe08a4c),
            Self::Js => (ph::FILE_JS, 0xe8d44d),
            Self::Jsx => (ph::FILE_JSX, 0x61dafb),
            Self::Lua => (ph::FILE_CODE, 0x5d7be0),
            Self::Php => (ph::FILE_CODE, 0x8f93d8),
            Self::Py => (ph::FILE_PY, 0x5a9fd4),
            Self::Rb => (ph::FILE_CODE, 0xe05a5a),
            Self::Rs => (ph::FILE_RS, 0xdea584),
            Self::Sql => (ph::FILE_SQL, 0xe5c07b),
            Self::Ts => (ph::FILE_TS, 0x4a8fdb),
            Self::Tsx => (ph::FILE_TSX, 0x4a8fdb),
            Self::Vue => (ph::FILE_VUE, 0x41b883),
            Self::Wasm | Self::Xml => (ph::FILE_CODE, 0x9ab4c8),
            _ => (ph::FILE_CODE, 0x6cb6e8),
        }
    }
}

/// `text` in lower case, or nothing if it is longer than every name in the tables. This runs
/// for each visible file on every frame, so it does not allocate.
fn lower<'a>(text: &str, buffer: &'a mut [u8; 24]) -> &'a str {
    let Some(buffer) = buffer.get_mut(..text.len()) else {
        return "";
    };
    buffer.copy_from_slice(text.as_bytes());
    buffer.make_ascii_lowercase();
    std::str::from_utf8(buffer).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, os::unix::ffi::OsStrExt};

    fn icon(name: &str) -> FileIcon {
        FileIcon::of(&crate::ui::goto::fake_entry(name.as_ref(), false)).unwrap()
    }

    #[test]
    fn files_get_the_icon_of_their_type() {
        for (name, expected) in [
            ("main.rs", FileIcon::Rs),
            ("window.h", FileIcon::H),
            ("feed.XML", FileIcon::Xml),
            ("Info.plist", FileIcon::Xml),
            ("build.nix", FileIcon::Code),
            ("Makefile", FileIcon::Code),
            ("run.sh", FileIcon::Shell),
            ("fix.patch", FileIcon::Diff),
            ("package.json", FileIcon::Json),
            ("Cargo.lock", FileIcon::Config),
            (".bashrc", FileIcon::Config),
            (".gitignore", FileIcon::Config),
            (".hidden", FileIcon::File),
            (".Zprofile", FileIcon::Config),
            (".very-long-application-settingsRC", FileIcon::Config),
            (".ein-sehr-langer-name-für-ö", FileIcon::File),
            ("CMakeLists.txt", FileIcon::Code),
            ("server.key", FileIcon::Key),
            ("a name that is longer than the buffer.PY", FileIcon::Py),
            ("notes.txt", FileIcon::Text),
            ("README", FileIcon::Text),
            ("letter.odt", FileIcon::Document),
            ("novel.epub", FileIcon::Ebook),
            ("table.csv", FileIcon::Csv),
            ("table.ods", FileIcon::Spreadsheet),
            ("chair.stl", FileIcon::Model),
            ("scene.blend", FileIcon::Model),
            ("radio.m3u8", FileIcon::Playlist),
            ("photo.heic", FileIcon::Image),
            ("logo.svg", FileIcon::Svg),
            ("film.mkv", FileIcon::Video),
            ("song.xm", FileIcon::Audio),
            ("Song.MOD", FileIcon::Audio),
            ("song.669", FileIcon::Audio),
            ("photos.zip.669", FileIcon::Archive),
            ("karaoke.kar", FileIcon::Audio),
            ("go.mod", FileIcon::Go),
            ("go.sum", FileIcon::Go),
            ("bracket.stp", FileIcon::Model),
            ("Game.AppImage", FileIcon::App),
            ("arch.iso", FileIcon::Disk),
            ("Photos.ZIP.001", FileIcon::Archive),
            ("notes.txt.001", FileIcon::File),
            ("hello.eml", FileIcon::Mail),
            ("something.unheard-of", FileIcon::File),
            ("something", FileIcon::File),
        ] {
            assert_eq!(icon(name), expected, "{name}");
        }
        let mut entry = crate::ui::goto::fake_entry("tool".as_ref(), false);
        entry.mode = 0o755;
        assert_eq!(FileIcon::of(&entry), Some(FileIcon::App));
        for (name, expected) in [(".tool", FileIcon::App), ("tool.odd", FileIcon::File)] {
            entry.name = name.into();
            assert_eq!(FileIcon::of(&entry), Some(expected), "{name}");
        }
        entry.is_symlink = true;
        // (the second name is not UTF-8)
        for target in [&b"../src/tool.py"[..], b"../src/caf\xe9.py"] {
            entry.link_target = Some(OsStr::from_bytes(target).into());
            assert_eq!(FileIcon::of(&entry), Some(FileIcon::Py));
        }
        entry.kind = EntryKind::BrokenLink;
        assert_eq!(FileIcon::of(&entry), None);
        assert_eq!(
            FileIcon::of(&crate::ui::goto::fake_entry("src.rs".as_ref(), true)),
            None
        );
    }

    #[test]
    fn pages_are_the_drawings_with_a_sheet_of_paper() {
        for (icon, file) in FileIcon::ALL {
            let has_sheet = icon.svg().contains(r#"d="M22 18Q22 10 30 10L68 10"#);
            assert_eq!(icon.is_page(), has_sheet, "{file}");
        }
    }

    #[test]
    fn every_icon_is_its_own_drawing_and_every_drawing_is_used() {
        let drawings: HashSet<_> = FileIcon::ALL.iter().map(|(icon, _)| icon.svg()).collect();
        assert_eq!(drawings.len(), FileIcon::ALL.len());
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/files");
        let files: HashSet<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        let used = FileIcon::ALL.iter().map(|(_, file)| format!("{file}.svg"));
        assert_eq!(files, used.collect());
    }
}
