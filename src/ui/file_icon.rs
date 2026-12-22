//! Cockpit's own file icons, in the style of its folder icon.
use crate::model::Entry;
use crate::ui::icons::{Category, category_for};

macro_rules! file_icons {
    ($($icon:ident $file:literal),* $(,)?) => {
        /// A drawing in `assets/files/`, written by `scripts/file-icons.py`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum FileIcon { $($icon),* }

        impl FileIcon {
            #[cfg(test)]
            const ALL: &[(Self, &str)] = &[$((Self::$icon, $file)),*];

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
    /// `None` for folders, broken links, and devices and the like.
    pub fn of(entry: &Entry) -> Option<Self> {
        let ext = entry.ext();
        Some(match category_for(entry, &ext) {
            Category::Folder | Category::BrokenLink | Category::Special => return None,
            Category::Code | Category::Web => Self::of_code(&ext),
            Category::Config => match ext.as_str() {
                "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" | "webmanifest" => {
                    Self::Json
                }
                "toml" => Self::Toml,
                "yaml" | "yml" => Self::Yaml,
                "plist" => Self::Xml,
                _ => Self::Config,
            },
            Category::Image if matches!(ext.as_str(), "svg" | "svgz") => Self::Svg,
            Category::Image => Self::Image,
            Category::Video => Self::Video,
            Category::Audio => Self::Audio,
            Category::Playlist => Self::Playlist,
            Category::Model => Self::Model,
            Category::Archive => Self::Archive,
            Category::Package => Self::Package,
            Category::Pdf => Self::Pdf,
            Category::Text => Self::Text,
            Category::Markdown => Self::Markdown,
            Category::Spreadsheet if matches!(ext.as_str(), "csv" | "tsv") => Self::Csv,
            Category::Spreadsheet => Self::Spreadsheet,
            Category::Presentation => Self::Presentation,
            Category::Document => match ext.as_str() {
                "epub" | "mobi" | "azw" | "azw3" | "fb2" | "cbz" | "cbr" => Self::Ebook,
                _ => Self::Document,
            },
            Category::Mail => Self::Mail,
            Category::Font => Self::Font,
            Category::DiskImage if ext == "appimage" => Self::App,
            Category::DiskImage => Self::Disk,
            Category::Executable => Self::App,
            Category::Database => Self::Database,
            Category::Key => Self::Key,
            Category::Other => Self::File,
        })
    }

    fn of_code(ext: &str) -> Self {
        match ext {
            "asm" | "s" => Self::Asm,
            "c" => Self::C,
            "h" => Self::H,
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Self::Cpp,
            "cs" => Self::Cs,
            "css" | "less" => Self::Css,
            "dart" => Self::Dart,
            "ex" | "exs" => Self::Ex,
            "glsl" | "vert" | "frag" => Self::Glsl,
            "go" => Self::Go,
            "hs" => Self::Hs,
            "html" | "htm" | "xhtml" => Self::Html,
            "ipynb" => Self::Ipynb,
            "java" => Self::Java,
            "jl" => Self::Jl,
            "js" | "mjs" | "cjs" => Self::Js,
            "jsx" => Self::Jsx,
            "kt" | "kts" => Self::Kt,
            "lua" => Self::Lua,
            "php" => Self::Php,
            "ps1" | "psm1" => Self::Ps1,
            "py" | "pyw" | "pyi" => Self::Py,
            "r" => Self::R,
            "rb" => Self::Rb,
            "rs" => Self::Rs,
            "scala" => Self::Scala,
            "scss" | "sass" => Self::Scss,
            "sql" => Self::Sql,
            "svelte" => Self::Svelte,
            "swift" => Self::Swift,
            "ts" => Self::Ts,
            "tsx" => Self::Tsx,
            "vue" => Self::Vue,
            "wasm" => Self::Wasm,
            "xml" | "xsl" | "xslt" | "xsd" | "dtd" | "xaml" | "rss" | "atom" => Self::Xml,
            "zig" => Self::Zig,
            "sh" | "bash" | "zsh" | "fish" | "bat" | "cmd" => Self::Shell,
            "patch" | "diff" => Self::Diff,
            _ => Self::Code,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EntryKind;
    use std::collections::HashSet;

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
            ("Game.AppImage", FileIcon::App),
            ("arch.iso", FileIcon::Disk),
            ("hello.eml", FileIcon::Mail),
            ("something.unheard-of", FileIcon::File),
            ("something", FileIcon::File),
        ] {
            assert_eq!(icon(name), expected, "{name}");
        }
        let mut entry = crate::ui::goto::fake_entry("main.rs".as_ref(), false);
        entry.kind = EntryKind::BrokenLink;
        assert_eq!(FileIcon::of(&entry), None);
        assert_eq!(
            FileIcon::of(&crate::ui::goto::fake_entry("src.rs".as_ref(), true)),
            None
        );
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
