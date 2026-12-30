//! Freedesktop Thumbnail Managing Standard: the shared thumbnail cache in
//! `$XDG_CACHE_HOME/thumbnails/{normal,large,x-large,xx-large}` (file name = MD5 of the file's
//! `file://` URI + ".png", validated by the `Thumb::MTime` / `Thumb::Size` tEXt chunks), the
//! per-application failure cache (`thumbnails/fail/filespace/`), and external thumbnailers
//! discovered from `$XDG_DATA_DIRS/thumbnailers/*.thumbnailer` (the same ones Nautilus,
//! Nemo, Thunar's tumbler and Dolphin-with-plugins use), run without a shell, at low CPU
//! priority, with a timeout.
//!
//! Everything here is blocking and meant for worker threads; nothing touches egui.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Wall-clock limit for one external thumbnailer run.
pub const THUMBNAILER_TIMEOUT: Duration = Duration::from_secs(10);
/// Cached thumbnails larger than this are ignored (a 1024² RGBA PNG is ~4 MB at worst).
const MAX_THUMB_FILE: u64 = 16 * 1024 * 1024;
/// Thumbnailer outputs larger than this are rejected.
const MAX_OUTPUT_FILE: u64 = 64 * 1024 * 1024;
/// Largest side accepted when decoding a thumbnailer's output.
const MAX_OUTPUT_SIDE: u32 = 8192;
/// Cover tags are untrusted even while they are being demuxed by external helpers.
const COVER_ADDRESS_SPACE: u64 = 512 << 20;
const APP_NAME: &str = "filespace";

// ---------------------------------------------------------------------------------------------
// Sizes and stamps

/// Spec size buckets (longest side in pixels).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum ThumbSize {
    Normal,
    Large,
    XLarge,
    XXLarge,
}

impl ThumbSize {
    pub const ALL: [ThumbSize; 4] = [
        ThumbSize::Normal,
        ThumbSize::Large,
        ThumbSize::XLarge,
        ThumbSize::XXLarge,
    ];

    pub fn px(self) -> u32 {
        match self {
            ThumbSize::Normal => 128,
            ThumbSize::Large => 256,
            ThumbSize::XLarge => 512,
            ThumbSize::XXLarge => 1024,
        }
    }

    pub fn dir_name(self) -> &'static str {
        match self {
            ThumbSize::Normal => "normal",
            ThumbSize::Large => "large",
            ThumbSize::XLarge => "x-large",
            ThumbSize::XXLarge => "xx-large",
        }
    }

    /// Smallest bucket that is at least `px` (xx-large for anything bigger).
    pub fn for_px(px: u32) -> ThumbSize {
        Self::ALL
            .into_iter()
            .find(|s| s.px() >= px)
            .unwrap_or(ThumbSize::XXLarge)
    }
}

/// What a cached thumbnail must match: the source's mtime (whole seconds) and size.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileStamp {
    pub mtime: i64,
    pub size: u64,
}

impl FileStamp {
    pub fn of(meta: &std::fs::Metadata) -> FileStamp {
        use std::os::unix::fs::MetadataExt;
        FileStamp {
            mtime: meta.mtime(),
            size: meta.len(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// MD5 (RFC 1321) — only used to name cache files.

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut st: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend(((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in msg.chunks_exact(64) {
        let m: Vec<u32> = chunk
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let [mut a, mut b, mut c, mut d] = st;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(MD5_S[i]));
        }
        st[0] = st[0].wrapping_add(a);
        st[1] = st[1].wrapping_add(b);
        st[2] = st[2].wrapping_add(c);
        st[3] = st[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, w) in st.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

pub fn md5_hex(data: &[u8]) -> String {
    md5(data).iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------
// URIs

/// Bytes GLib's `g_filename_to_uri` leaves unescaped in a path (RFC 2396 unreserved plus the
/// path-safe reserved set). Matching GLib exactly matters: the MD5 of this string is the cache
/// file name shared with every GLib/GIO application.
fn uri_path_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&b)
}

/// Absolute, lexically normalised path (`.`/`..` resolved, symlinks kept — like GIO).
pub fn absolute_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::from("/");
    for c in abs.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// `file://` URI of `path` as GLib builds it (percent-encoded, uppercase hex).
pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in absolute_path(path).as_os_str().as_bytes() {
        if uri_path_safe(b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// PNG text chunks

/// `tEXt` (Latin-1) and uncompressed `iTXt` (UTF-8) key/value pairs of a PNG, from anywhere in
/// the file. `None` if the data is not a PNG.
pub fn png_text_chunks(bytes: &[u8]) -> Option<Vec<(String, String)>> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIG) {
        return None;
    }
    let mut out = Vec::new();
    let mut pos = SIG.len();
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.checked_add(len)?;
        if end + 4 > bytes.len() {
            break;
        }
        let data = &bytes[start..end];
        match kind {
            b"tEXt" => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let latin1 = |s: &[u8]| s.iter().map(|&b| b as char).collect::<String>();
                    out.push((latin1(&data[..nul]), latin1(&data[nul + 1..])));
                }
            }
            b"iTXt" => {
                // keyword \0 compression-flag compression-method language \0 translated \0 text
                if let Some(nul) = data.iter().position(|&b| b == 0)
                    && data.len() > nul + 2
                    && data[nul + 1] == 0
                {
                    let rest = &data[nul + 3..];
                    let mut parts = rest.splitn(3, |&b| b == 0);
                    let (_lang, _tr, text) = (parts.next(), parts.next(), parts.next());
                    if let Some(text) = text {
                        out.push((
                            String::from_utf8_lossy(&data[..nul]).into_owned(),
                            String::from_utf8_lossy(text).into_owned(),
                        ));
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        pos = end + 4;
    }
    Some(out)
}

fn text_value<'a>(texts: &'a [(String, String)], key: &str) -> Option<&'a str> {
    texts.iter().find(|(k, _)| k == key).map(|(_, v)| v.trim())
}

/// Does this cached PNG describe the file with `stamp`? `Thumb::MTime` is required (integer
/// seconds; a fractional value is truncated), `Thumb::Size` is checked when present.
pub fn thumb_matches(bytes: &[u8], stamp: FileStamp) -> bool {
    let Some(texts) = png_text_chunks(bytes) else {
        return false;
    };
    let Some(mtime) = text_value(&texts, "Thumb::MTime") else {
        return false;
    };
    let mtime = mtime
        .parse::<i64>()
        .ok()
        .or_else(|| mtime.parse::<f64>().ok().map(|f| f as i64));
    if mtime != Some(stamp.mtime) {
        return false;
    }
    match text_value(&texts, "Thumb::Size") {
        Some(s) => s.parse::<u64>().ok() == Some(stamp.size),
        None => true,
    }
}

/// Original image dimensions recorded in a thumbnail (`Thumb::Image::Width/Height`).
pub fn thumb_image_dims(bytes: &[u8]) -> Option<[u32; 2]> {
    let texts = png_text_chunks(bytes)?;
    let w = text_value(&texts, "Thumb::Image::Width")?.parse().ok()?;
    let h = text_value(&texts, "Thumb::Image::Height")?.parse().ok()?;
    Some([w, h])
}

/// Encode RGBA8 pixels as PNG with the given tEXt chunks (Latin-1 values; non-Latin-1 text
/// goes into iTXt).
pub fn encode_png(img: &image::RgbaImage, texts: &[(&str, String)]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, img.width(), img.height());
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        for (k, v) in texts {
            let r = if v.chars().all(|c| (c as u32) < 256) {
                enc.add_text_chunk(k.to_string(), v.clone())
            } else {
                enc.add_itxt_chunk(k.to_string(), v.clone())
            };
            r.map_err(|e| e.to_string())?;
        }
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(img.as_raw())
            .map_err(|e| e.to_string())?;
        w.finish().map_err(|e| e.to_string())?;
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------------------------
// Cache

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn temp_name(dir: &Path, ext: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{APP_NAME}-{}-{n}.{ext}", std::process::id()))
}

/// Write `data` to `dest` atomically (temp file 0600 in the same directory, then rename).
fn write_atomic(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = dest
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent"))?;
    create_private_dir(dir)?;
    let tmp = temp_name(dir, "png");
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        drop(f);
        std::fs::rename(&tmp, dest)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// A thumbnail cache rooted at `root` (normally `~/.cache/thumbnails`).
#[derive(Clone, Debug)]
pub struct ThumbCache {
    root: PathBuf,
    /// Private scratch directory for raw thumbnailer output.
    scratch: PathBuf,
}

/// Embedded audio pictures can fall back to the desktop reader for container-specific art.
pub enum ThumbnailSource<'a> {
    Desktop(&'a Thumbnailer),
    EmbeddedCover(Option<&'a Thumbnailer>),
}

impl ThumbCache {
    pub fn new(root: PathBuf, scratch: PathBuf) -> ThumbCache {
        ThumbCache {
            root: absolute_path(&root),
            scratch,
        }
    }

    /// The user's shared cache (`$XDG_CACHE_HOME/thumbnails`).
    pub fn user() -> Option<ThumbCache> {
        let cache = dirs::cache_dir()?;
        let scratch = dirs::runtime_dir()
            .unwrap_or_else(|| cache.join(APP_NAME))
            .join("filespace-thumbnailer");
        Some(ThumbCache::new(cache.join("thumbnails"), scratch))
    }

    #[allow(dead_code)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Files inside the cache are never thumbnailed (spec requirement).
    pub fn contains(&self, path: &Path) -> bool {
        absolute_path(path).starts_with(&self.root)
    }

    pub fn thumb_path(&self, uri: &str, size: ThumbSize) -> PathBuf {
        self.root
            .join(size.dir_name())
            .join(format!("{}.png", md5_hex(uri.as_bytes())))
    }

    pub fn fail_path(&self, uri: &str) -> PathBuf {
        self.root
            .join("fail")
            .join(APP_NAME)
            .join(format!("{}.png", md5_hex(uri.as_bytes())))
    }

    fn read_small(path: &Path) -> Option<Vec<u8>> {
        let f = std::fs::File::open(path).ok()?;
        let meta = f.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_THUMB_FILE {
            return None;
        }
        let mut buf = Vec::with_capacity(meta.len() as usize);
        f.take(MAX_THUMB_FILE).read_to_end(&mut buf).ok()?;
        Some(buf)
    }

    /// PNG bytes of a valid cached thumbnail at `size` or larger (made by us or any other
    /// application), with the bucket it came from.
    pub fn lookup(
        &self,
        uri: &str,
        stamp: FileStamp,
        size: ThumbSize,
    ) -> Option<(Vec<u8>, ThumbSize)> {
        ThumbSize::ALL
            .into_iter()
            .filter(|s| *s >= size)
            .find_map(|s| {
                let bytes = Self::read_small(&self.thumb_path(uri, s))?;
                thumb_matches(&bytes, stamp).then_some((bytes, s))
            })
    }

    fn failure_version(mime: Option<&str>) -> &'static str {
        if mime.is_some_and(|m| m.starts_with("audio/")) {
            "3"
        } else {
            "2"
        }
    }

    /// Did a previous attempt for this exact file version fail?
    pub fn has_failed(&self, uri: &str, stamp: FileStamp) -> bool {
        Self::read_small(&self.fail_path(uri)).is_some_and(|b| {
            thumb_matches(&b, stamp)
                && png_text_chunks(&b).is_some_and(|texts| {
                    let mime = text_value(&texts, "Thumb::Mimetype");
                    text_value(&texts, "Filespace::PreviewVersion")
                        == Some(Self::failure_version(mime))
                })
        })
    }

    fn stamp_texts(uri: &str, stamp: FileStamp, mime: Option<&str>) -> Vec<(&'static str, String)> {
        let mut t = vec![
            ("Thumb::URI", uri.to_string()),
            ("Thumb::MTime", stamp.mtime.to_string()),
            ("Thumb::Size", stamp.size.to_string()),
        ];
        if let Some(m) = mime {
            t.push(("Thumb::Mimetype", m.to_string()));
        }
        t.push(("Software", "Filespace".to_string()));
        t
    }

    /// Remember that thumbnailing this file version failed (1×1 PNG in `fail/filespace/`).
    pub fn record_failure(
        &self,
        uri: &str,
        stamp: FileStamp,
        mime: Option<&str>,
    ) -> std::io::Result<()> {
        let img = image::RgbaImage::new(1, 1);
        let mut texts = Self::stamp_texts(uri, stamp, mime);
        texts.push((
            "Filespace::PreviewVersion",
            Self::failure_version(mime).into(),
        ));
        let png = encode_png(&img, &texts).map_err(std::io::Error::other)?;
        write_atomic(&self.fail_path(uri), &png)
    }

    /// Store a thumbnail (already scaled to fit `size`) with the spec's metadata.
    pub fn store(
        &self,
        uri: &str,
        stamp: FileStamp,
        mime: Option<&str>,
        size: ThumbSize,
        img: &image::RgbaImage,
        original_dims: Option<[u32; 2]>,
    ) -> std::io::Result<PathBuf> {
        let mut texts = Self::stamp_texts(uri, stamp, mime);
        if let Some([w, h]) = original_dims {
            texts.push(("Thumb::Image::Width", w.to_string()));
            texts.push(("Thumb::Image::Height", h.to_string()));
        }
        let png = encode_png(img, &texts).map_err(std::io::Error::other)?;
        let dest = self.thumb_path(uri, size);
        write_atomic(&dest, &png)?;
        Ok(dest)
    }

    /// Run the thumbnail source on `path`, store the result at `size` and return it (scaled to fit `size`).
    /// Failures (including timeouts) are recorded in the fail cache; cancellation is not.
    pub fn generate(
        &self,
        source: ThumbnailSource,
        path: &Path,
        mime: &str,
        size: ThumbSize,
        cancel: &AtomicBool,
    ) -> Result<image::RgbaImage, String> {
        if self.contains(path) {
            return Err("File is inside the thumbnail cache".into());
        }
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("Not a regular file".into());
        }
        let stamp = FileStamp::of(&meta);
        let uri = file_uri(path);
        create_private_dir(&self.scratch).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let generate = |t: &Thumbnailer| {
            let out = temp_name(&self.scratch, "png");
            let remaining = THUMBNAILER_TIMEOUT.saturating_sub(started.elapsed());
            let memory_limit =
                matches!(source, ThumbnailSource::EmbeddedCover(_)).then_some(COVER_ADDRESS_SPACE);
            let cmd = t.command(path, &uri, &out, size.px())?;
            let res = run_helper(cmd, &t.name, remaining, cancel, memory_limit)
                .and_then(|()| load_output(&out, size.px()));
            let _ = std::fs::remove_file(out);
            res
        };
        let res = match source {
            ThumbnailSource::EmbeddedCover(desktop) => {
                let out = temp_name(&self.scratch, "img");
                let res = match (extract_cover(path, &out, cancel), desktop) {
                    (Ok(()), _) => load_output(&out, size.px()),
                    (Err(_), Some(t)) => generate(t),
                    (Err(error), None) => Err(error),
                };
                let _ = std::fs::remove_file(out);
                res
            }
            ThumbnailSource::Desktop(t) => {
                let res = generate(t);
                // Some desktop thumbnailers fail on short clips. Try the first frame directly.
                if res.is_err()
                    && mime.starts_with("video/")
                    && let Some(fallback) = video_thumbnailer()
                    && t.name != fallback.name
                {
                    generate(fallback)
                } else {
                    res
                }
            }
        };
        match res {
            Ok(img) => {
                let _ = self.store(&uri, stamp, Some(mime), size, &img, None);
                Ok(img)
            }
            Err(e) => {
                if !cancel.load(Ordering::Relaxed) {
                    let _ = self.record_failure(&uri, stamp, Some(mime));
                }
                Err(e)
            }
        }
    }
}

/// Decode a thumbnailer's output (any format the image crate knows) and fit it into `max_px`.
fn load_output(out: &Path, max_px: u32) -> Result<image::RgbaImage, String> {
    let meta = std::fs::metadata(out).map_err(|_| "Thumbnailer produced no output".to_string())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("Thumbnailer produced no output".into());
    }
    if meta.len() > MAX_OUTPUT_FILE {
        return Err("Thumbnailer output too large".into());
    }
    let mut reader = image::ImageReader::open(out)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_OUTPUT_SIDE);
    limits.max_image_height = Some(MAX_OUTPUT_SIDE);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut img = reader.decode().map_err(|e| e.to_string())?;
    if img.width() == 0 || img.height() == 0 {
        return Err("Empty thumbnail".into());
    }
    if img.width().max(img.height()) > max_px {
        img = img.thumbnail(max_px, max_px);
    }
    Ok(img.to_rgba8())
}

// ---------------------------------------------------------------------------------------------
// .thumbnailer files

#[derive(Clone, Debug, PartialEq)]
pub struct Thumbnailer {
    /// File stem, for diagnostics.
    pub name: String,
    pub try_exec: Option<String>,
    /// Exec split into argv (field codes not yet substituted).
    pub exec: Vec<String>,
    pub mime_types: Vec<String>,
}

/// Desktop-entry string escapes (`\s \n \t \r \\`).
fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Split an Exec value into arguments per the Desktop Entry spec: whitespace separates
/// arguments; double quotes group, and inside them `\"`, `` \` ``, `\$`, `\\` are escapes.
/// Single quotes are accepted as a lenient extension. `None` on unbalanced quotes.
pub fn split_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = exec.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                have = true;
                loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            e @ ('"' | '`' | '$' | '\\') => cur.push(e),
                            e => {
                                cur.push('\\');
                                cur.push(e);
                            }
                        },
                        e => cur.push(e),
                    }
                }
            }
            '\'' => {
                have = true;
                loop {
                    match it.next()? {
                        '\'' => break,
                        e => cur.push(e),
                    }
                }
            }
            '\\' => {
                have = true;
                if let Some(e) = it.next() {
                    cur.push(e);
                }
            }
            c if c.is_whitespace() => {
                if have {
                    args.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        args.push(cur);
    }
    Some(args)
}

/// Parse the `[Thumbnailer Entry]` group of a `.thumbnailer` file.
pub fn parse_thumbnailer(name: &str, text: &str) -> Option<Thumbnailer> {
    let mut in_group = false;
    let (mut try_exec, mut exec, mut mimes) = (None, None, None);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_group = line == "[Thumbnailer Entry]";
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = unescape_value(v.trim());
        match k.trim() {
            "TryExec" => try_exec = Some(v),
            "Exec" => exec = Some(v),
            "MimeType" => mimes = Some(v),
            _ => {}
        }
    }
    let exec = split_exec(&exec?)?;
    if exec.is_empty() {
        return None;
    }
    let mime_types: Vec<String> = mimes?
        .split(';')
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty())
        .collect();
    if mime_types.is_empty() {
        return None;
    }
    Some(Thumbnailer {
        name: name.to_string(),
        try_exec: try_exec.filter(|s| !s.is_empty()),
        exec,
        mime_types,
    })
}

/// Substitute field codes (`%i` path, `%u` URI, `%o` output, `%s` size, `%%`). Substitution
/// happens inside already-split arguments, so a path with spaces or quotes stays a single argv
/// element. Unknown field codes are removed.
pub fn expand_exec(
    args: &[String],
    input: &Path,
    uri: &str,
    output: &Path,
    size: u32,
) -> Vec<OsString> {
    args.iter()
        .map(|a| {
            let mut out: Vec<u8> = Vec::with_capacity(a.len());
            let mut it = a.chars();
            while let Some(c) = it.next() {
                if c != '%' {
                    let mut b = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                    continue;
                }
                match it.next() {
                    Some('i') => out.extend_from_slice(input.as_os_str().as_bytes()),
                    Some('u') => out.extend_from_slice(uri.as_bytes()),
                    Some('o') => out.extend_from_slice(output.as_os_str().as_bytes()),
                    Some('s') => out.extend_from_slice(size.to_string().as_bytes()),
                    Some('%') => out.push(b'%'),
                    _ => {}
                }
            }
            OsString::from_vec(out)
        })
        .collect()
}

/// Resolve a program name like the shell would (absolute/relative paths as-is, else `$PATH`).
pub fn find_program(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let exe = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        let p = PathBuf::from(name);
        return exe(&p).then_some(p);
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| exe(p))
}

impl Thumbnailer {
    fn command(
        &self,
        input: &Path,
        uri: &str,
        output: &Path,
        size: u32,
    ) -> Result<std::process::Command, String> {
        use std::os::unix::process::CommandExt;
        let argv = expand_exec(&self.exec, input, uri, output, size);
        let prog = find_program(&argv[0].to_string_lossy())
            .ok_or_else(|| format!("{} not found", argv[0].to_string_lossy()))?;
        let mut cmd = std::process::Command::new(prog);
        cmd.arg0(&argv[0]).args(&argv[1..]);
        Ok(cmd)
    }
}

/// Run the helper in its own process group and kill the group on timeout or cancellation.
fn run_helper(
    mut cmd: std::process::Command,
    name: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    address_space: Option<u64>,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if timeout.is_zero() {
        return Err(format!("{name} timed out"));
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    // SAFETY: only async-signal-safe syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if let Some(bytes) = address_space {
                super::launch::cap_address_space(bytes)?;
            }
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // A file can hold a playlist whatever its name says.
            super::web::block_network()
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("{name}: {e}"))?;
    let pid = child.id() as i32;
    let start = Instant::now();
    let mut sleep = Duration::from_millis(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{name} failed ({status})")),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        let cancelled = cancel.load(Ordering::Relaxed);
        if cancelled || start.elapsed() >= timeout {
            // SAFETY: plain kill(2) on the child's own process group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(if cancelled {
                "Cancelled".into()
            } else {
                format!("{name} timed out")
            });
        }
        std::thread::sleep(sleep);
        sleep = (sleep * 2).min(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------------------------
// Registry: thumbnailers + MIME detection

/// `$XDG_DATA_HOME` then `$XDG_DATA_DIRS` (spec defaults), most important first.
pub fn data_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    match std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        Some(h) => v.push(PathBuf::from(h)),
        None => {
            if let Some(h) = dirs::home_dir() {
                v.push(h.join(".local/share"));
            }
        }
    }
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for d in sys.split(':').filter(|d| !d.is_empty()) {
        let p = PathBuf::from(d);
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

#[derive(Default, Debug)]
pub struct Registry {
    thumbnailers: Vec<Thumbnailer>,
    /// canonical MIME → index into `thumbnailers`
    by_mime: HashMap<String, usize>,
    /// lowercase glob suffix ("pdf", "tar.gz") → MIME, from shared-mime-info `globs2`
    globs: HashMap<String, String>,
    /// alias → canonical MIME
    aliases: HashMap<String, String>,
}

impl Registry {
    pub fn load() -> Registry {
        Self::load_from(&data_dirs(), true)
    }

    /// Load from `dirs` (most important first). `check_exec`: drop entries whose TryExec /
    /// program is not installed.
    pub fn load_from(dirs: &[PathBuf], check_exec: bool) -> Registry {
        let mut r = Registry::default();
        for d in dirs {
            r.load_mime_dir(&d.join("mime"));
        }
        for d in dirs {
            let Ok(rd) = std::fs::read_dir(d.join("thumbnailers")) else {
                continue;
            };
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "thumbnailer"))
                .collect();
            files.sort();
            for f in files {
                let Ok(text) = std::fs::read_to_string(&f) else {
                    continue;
                };
                let name = f
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let Some(t) = parse_thumbnailer(&name, &text) else {
                    continue;
                };
                if check_exec
                    && (t
                        .try_exec
                        .as_deref()
                        .is_some_and(|te| find_program(te).is_none())
                        || find_program(&t.exec[0]).is_none())
                {
                    continue;
                }
                r.add(t);
            }
        }
        r
    }

    fn load_mime_dir(&mut self, dir: &Path) {
        if let Ok(text) = std::fs::read_to_string(dir.join("aliases")) {
            for line in text.lines() {
                if let Some((a, c)) = line.trim().split_once(' ') {
                    self.aliases
                        .entry(a.to_ascii_lowercase())
                        .or_insert_with(|| c.trim().to_ascii_lowercase());
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(dir.join("globs2")) {
            // weight:mime:pattern[:flags], sorted by descending weight → first wins
            for line in text.lines() {
                if line.starts_with('#') {
                    continue;
                }
                let mut parts = line.splitn(4, ':');
                let (Some(_w), Some(mime), Some(pat)) = (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let Some(suffix) = pat.strip_prefix("*.") else {
                    continue;
                };
                if suffix.is_empty() || suffix.contains(['*', '?', '[']) {
                    continue;
                }
                self.globs
                    .entry(suffix.to_ascii_lowercase())
                    .or_insert_with(|| mime.to_ascii_lowercase());
            }
        }
    }

    /// Register a thumbnailer; MIME types already claimed by an earlier one are kept.
    pub fn add(&mut self, t: Thumbnailer) {
        let idx = self.thumbnailers.len();
        let mut used = false;
        for m in &t.mime_types {
            let m = self.canonical(m).to_string();
            if let std::collections::hash_map::Entry::Vacant(e) = self.by_mime.entry(m) {
                e.insert(idx);
                used = true;
            }
        }
        if used {
            self.thumbnailers.push(t);
        }
    }

    pub fn canonical<'a>(&'a self, mime: &'a str) -> &'a str {
        self.aliases.get(mime).map(String::as_str).unwrap_or(mime)
    }

    /// MIME type from the file name (shared-mime-info globs, then `mime_guess`).
    pub fn mime_for(&self, path: &Path) -> Option<String> {
        let name = path.file_name()?.to_string_lossy().to_lowercase();
        for (i, _) in name.match_indices('.') {
            if let Some(m) = self.globs.get(&name[i + 1..]) {
                return Some(self.canonical(m).to_string());
            }
        }
        let g = mime_guess::from_path(path).first_raw()?;
        Some(self.canonical(&g.to_ascii_lowercase()).to_string())
    }

    pub fn for_mime(&self, mime: &str) -> Option<&Thumbnailer> {
        let m = mime.to_ascii_lowercase();
        self.by_mime
            .get(self.canonical(&m))
            .map(|&i| &self.thumbnailers[i])
    }

    /// The thumbnailer for this file name and its MIME type.
    pub fn for_path(&self, path: &Path) -> Option<(&Thumbnailer, String)> {
        // Nothing to picture: a thumbnailer has no network to follow a playlist with.
        if crate::fs::playlist::is_playlist_name(path) {
            return None;
        }
        let mime = self.mime_for(path)?;
        self.for_mime(&mime)
            .or_else(|| mime.starts_with("video/").then(video_thumbnailer).flatten())
            .map(|t| (t, mime))
    }

    #[allow(dead_code)]
    pub fn thumbnailers(&self) -> &[Thumbnailer] {
        &self.thumbnailers
    }
}

/// Built-in video still reader when no desktop thumbnailer is installed or it fails.
fn video_thumbnailer() -> Option<&'static Thumbnailer> {
    static T: OnceLock<Option<Thumbnailer>> = OnceLock::new();
    T.get_or_init(|| {
        find_program("ffmpeg")?;
        Some(Thumbnailer {
            name: "filespace-ffmpeg".into(),
            try_exec: None,
            // Local files only: playlists inside untrusted videos must not fetch URLs.
            // Audio, subtitle and data streams are never decoded.
            exec: [
                "ffmpeg",
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-protocol_whitelist",
                "file",
                "-i",
                "%i",
                "-an",
                "-sn",
                "-dn",
                "-frames:v",
                "1",
                "-vf",
                "scale=%s:%s:force_original_aspect_ratio=decrease",
                "-threads",
                "1",
                "%o",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            mime_types: Vec::new(),
        })
    })
    .as_ref()
}

/// Stream-copy one attached picture without asking ffmpeg to decode its pixels.
fn extract_cover(input: &Path, output: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let started = Instant::now();
    let extract = |stream: &str| {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-protocol_whitelist",
            "file,pipe",
            "-max_alloc",
            &MAX_OUTPUT_FILE.to_string(),
            "-threads",
            "1",
            "-i",
        ])
        .arg(input)
        .args([
            "-map",
            stream,
            "-fs",
            &MAX_OUTPUT_FILE.to_string(),
            "-frames:v",
            "1",
            "-c:v",
            "copy",
            "-f",
            "image2pipe",
        ])
        .arg(output);
        run_helper(
            cmd,
            "ffmpeg",
            THUMBNAILER_TIMEOUT.saturating_sub(started.elapsed()),
            cancel,
            Some(COVER_ADDRESS_SPACE),
        )
    };
    // ffmpeg normalizes ID3, FLAC and Xiph picture types to the same comment.
    extract("0:disp:attached_pic:m:comment:Cover (front)")
        .or_else(|_| extract("0:disp:attached_pic:0"))
}

/// The system registry, loaded once (call early from a background thread to warm it).
pub fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(Registry::load)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "filespace-thumbnailer-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn md5_vectors() {
        let v = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
            (
                "The quick brown fox jumps over the lazy dog",
                "9e107d9d372bb6826bd81d3542a419d6",
            ),
            // spec example
            (
                "file:///home/jens/photos/me.png",
                "c6ee772d9e49320e97ec29a7eb5b1697",
            ),
        ];
        for (s, h) in v {
            assert_eq!(md5_hex(s.as_bytes()), h, "{s:?}");
        }
        // padding boundaries
        for n in [55, 56, 57, 63, 64, 65, 119, 120] {
            assert_eq!(md5(&vec![b'x'; n]).len(), 16);
        }
        assert_eq!(md5_hex(&[b'a'; 64]), "014842d480b571495a4a0363793f7367");
    }

    #[test]
    fn uri_encoding_matches_glib() {
        assert_eq!(
            file_uri(Path::new("/home/jens/photos/me.png")),
            "file:///home/jens/photos/me.png"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/a b/c#d%e.png")),
            "file:///tmp/a%20b/c%23d%25e.png"
        );
        assert_eq!(
            file_uri(Path::new("/x/!$&'()*+,-.:=@_~.png")),
            "file:///x/!$&'()*+,-.:=@_~.png"
        );
        assert_eq!(
            file_uri(Path::new("/x/a;b?c\"[]{}^`|<>.png")),
            "file:///x/a%3Bb%3Fc%22%5B%5D%7B%7D%5E%60%7C%3C%3E.png"
        );
        assert_eq!(
            file_uri(Path::new("/x/Ünï.jpg")),
            "file:///x/%C3%9Cn%C3%AF.jpg"
        );
        assert_eq!(file_uri(Path::new("/x/./y/../z.png")), "file:///x/z.png");
        let rel = file_uri(Path::new("rel.png"));
        assert!(rel.starts_with("file:///") && rel.ends_with("/rel.png"));
    }

    #[test]
    fn exec_splitting_and_substitution() {
        assert_eq!(
            split_exec("evince-thumbnailer -s %s %u %o").unwrap(),
            ["evince-thumbnailer", "-s", "%s", "%u", "%o"]
        );
        assert_eq!(
            split_exec(r#"a "b c" "d\"e" 'f g' h\ i"#).unwrap(),
            ["a", "b c", "d\"e", "f g", "h i"]
        );
        assert_eq!(
            split_exec(r#""/opt/My Tool/bin" --size=%s"#).unwrap(),
            ["/opt/My Tool/bin", "--size=%s"]
        );
        assert!(split_exec(r#"a "unterminated"#).is_none());
        assert_eq!(split_exec("  ").unwrap(), Vec::<String>::new());

        let args = split_exec("thumb -i %i -o %o -s %s --uri=%u 100%% %x").unwrap();
        let input = Path::new("/tmp/my \"weird\" file's name.mp4");
        let out = Path::new("/run/user/1000/out file.png");
        let uri = file_uri(input);
        let argv = expand_exec(&args, input, &uri, out, 256);
        let s: Vec<String> = argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            [
                "thumb",
                "-i",
                "/tmp/my \"weird\" file's name.mp4",
                "-o",
                "/run/user/1000/out file.png",
                "-s",
                "256",
                &format!("--uri={uri}"),
                "100%",
                "",
            ]
        );
        assert_eq!(uri, "file:///tmp/my%20%22weird%22%20file's%20name.mp4");
    }

    #[test]
    fn thumbnailer_file_parsing() {
        let text = "# comment\n[Desktop Entry]\nExec=wrong\n\n[Thumbnailer Entry]\nTryExec=ffmpegthumbnailer\nExec=ffmpegthumbnailer -i %i -o %o -s %s -f\nMimeType=video/mp4;Video/X-Matroska;;\n";
        let t = parse_thumbnailer("ffmpeg", text).unwrap();
        assert_eq!(t.try_exec.as_deref(), Some("ffmpegthumbnailer"));
        assert_eq!(
            t.exec,
            [
                "ffmpegthumbnailer",
                "-i",
                "%i",
                "-o",
                "%o",
                "-s",
                "%s",
                "-f"
            ]
        );
        assert_eq!(t.mime_types, ["video/mp4", "video/x-matroska"]);
        assert!(parse_thumbnailer("x", "[Thumbnailer Entry]\nMimeType=a/b;\n").is_none());
        assert!(parse_thumbnailer("x", "[Thumbnailer Entry]\nExec=foo\n").is_none());
        let esc = parse_thumbnailer(
            "x",
            "[Thumbnailer Entry]\nExec=\"/opt/a\\sb/t\" %i\nMimeType=a/b\n",
        )
        .unwrap();
        assert_eq!(esc.exec, ["/opt/a b/t", "%i"]);
    }

    #[test]
    fn registry_from_data_dirs() {
        let d = tmp_dir("registry");
        let user = d.join("user");
        let sys = d.join("sys");
        for dir in [
            user.join("thumbnailers"),
            sys.join("thumbnailers"),
            sys.join("mime"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            user.join("thumbnailers/mine.thumbnailer"),
            "[Thumbnailer Entry]\nExec=mine %i %o\nMimeType=application/pdf;\n",
        )
        .unwrap();
        std::fs::write(
            sys.join("thumbnailers/sys.thumbnailer"),
            "[Thumbnailer Entry]\nExec=sys %u %o\nMimeType=application/pdf;video/x-flv;\n",
        )
        .unwrap();
        std::fs::write(
            sys.join("thumbnailers/ignored.txt"),
            "[Thumbnailer Entry]\nExec=x\nMimeType=a/b;\n",
        )
        .unwrap();
        std::fs::write(
            sys.join("mime/aliases"),
            "application/x-pdf application/pdf\nvideo/flv video/x-flv\n",
        )
        .unwrap();
        std::fs::write(sys.join("mime/globs2"), "# hdr\n50:video/flv:*.flv\n50:application/x-gzip:*.gz\n55:application/x-compressed-tar:*.tar.gz\n")
            .unwrap();
        let r = Registry::load_from(&[user, sys], false);
        assert_eq!(r.thumbnailers().len(), 2);
        assert_eq!(r.for_mime("application/pdf").unwrap().name, "mine"); // user dir wins
        assert_eq!(r.for_mime("application/x-pdf").unwrap().name, "mine"); // alias
        let (t, mime) = r.for_path(Path::new("/v/Clip.FLV")).unwrap();
        assert_eq!((t.name.as_str(), mime.as_str()), ("sys", "video/x-flv"));
        assert_eq!(
            r.mime_for(Path::new("a.tar.gz")).as_deref(),
            Some("application/x-compressed-tar")
        );
        assert_eq!(
            r.mime_for(Path::new("a.gz")).as_deref(),
            Some("application/x-gzip")
        );
        assert_eq!(
            r.mime_for(Path::new("doc.pdf")).as_deref(),
            Some("application/pdf")
        ); // mime_guess fallback
        assert!(r.for_path(Path::new("notes.txt")).is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn cache_validity_and_failures() {
        let d = tmp_dir("cache");
        let cache = ThumbCache::new(d.join("thumbnails"), d.join("scratch"));
        let src = d.join("photo with space.png");
        std::fs::write(&src, b"not really").unwrap();
        let meta = std::fs::metadata(&src).unwrap();
        let stamp = FileStamp::of(&meta);
        let uri = file_uri(&src);
        assert!(cache.lookup(&uri, stamp, ThumbSize::Normal).is_none());

        let img = image::RgbaImage::from_pixel(200, 100, image::Rgba([1, 2, 3, 255]));
        let p = cache
            .store(
                &uri,
                stamp,
                Some("image/png"),
                ThumbSize::Large,
                &img,
                Some([4000, 2000]),
            )
            .unwrap();
        assert_eq!(
            p,
            d.join("thumbnails/large")
                .join(format!("{}.png", md5_hex(uri.as_bytes())))
        );
        let bytes = std::fs::read(&p).unwrap();
        let texts = png_text_chunks(&bytes).unwrap();
        assert_eq!(text_value(&texts, "Thumb::URI"), Some(uri.as_str()));
        assert_eq!(
            text_value(&texts, "Thumb::MTime"),
            Some(stamp.mtime.to_string().as_str())
        );
        assert_eq!(text_value(&texts, "Software"), Some("Filespace"));
        assert_eq!(thumb_image_dims(&bytes), Some([4000, 2000]));
        // pixels round-trip through a regular decoder
        let back = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(
            (back.width(), back.height(), back.get_pixel(5, 5).0),
            (200, 100, [1, 2, 3, 255])
        );
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(p.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        // a large thumbnail also satisfies a normal-size request; not an x-large one
        assert_eq!(
            cache.lookup(&uri, stamp, ThumbSize::Normal).unwrap().1,
            ThumbSize::Large
        );
        assert!(cache.lookup(&uri, stamp, ThumbSize::XLarge).is_none());
        // mtime or size change invalidates
        assert!(
            cache
                .lookup(
                    &uri,
                    FileStamp {
                        mtime: stamp.mtime + 1,
                        ..stamp
                    },
                    ThumbSize::Normal
                )
                .is_none()
        );
        assert!(
            cache
                .lookup(
                    &uri,
                    FileStamp {
                        size: stamp.size + 1,
                        ..stamp
                    },
                    ThumbSize::Normal
                )
                .is_none()
        );
        // Thumb::Size is optional
        let no_size = encode_png(
            &img,
            &[
                ("Thumb::URI", uri.clone()),
                ("Thumb::MTime", stamp.mtime.to_string()),
            ],
        )
        .unwrap();
        assert!(thumb_matches(&no_size, FileStamp { size: 999, ..stamp }));
        assert!(!thumb_matches(&encode_png(&img, &[]).unwrap(), stamp));
        assert!(!thumb_matches(b"garbage", stamp));

        // failure cache
        assert!(!cache.has_failed(&uri, stamp));
        let legacy = encode_png(
            &image::RgbaImage::new(1, 1),
            &ThumbCache::stamp_texts(&uri, stamp, None),
        )
        .unwrap();
        write_atomic(&cache.fail_path(&uri), &legacy).unwrap();
        assert!(
            !cache.has_failed(&uri, stamp),
            "old failures must retry the new reader"
        );
        cache.record_failure(&uri, stamp, None).unwrap();
        assert!(
            d.join("thumbnails/fail/filespace")
                .join(format!("{}.png", md5_hex(uri.as_bytes())))
                .is_file()
        );
        assert!(cache.has_failed(&uri, stamp));
        assert!(!cache.has_failed(
            &uri,
            FileStamp {
                mtime: stamp.mtime + 5,
                ..stamp
            }
        ));

        assert!(cache.contains(&d.join("thumbnails/large/x.png")));
        assert!(!cache.contains(&src));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn embedded_pictures_are_extracted_by_content_and_prefer_the_front() {
        use std::process::Command;

        if find_program("ffmpeg").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cache = ThumbCache::new(dir.path().join("cache"), dir.path().join("scratch"));
        let pixels = image::RgbImage::from_pixel(32, 24, image::Rgb([200, 30, 60]));
        let make_track = |name: &str, covers: &[&str], extra: &[&str]| {
            let path = dir.path().join(name);
            let mut cmd = Command::new("ffmpeg");
            cmd.current_dir(dir.path()).args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=0.1",
            ]);
            for cover in covers {
                cmd.args(["-i", cover]);
            }
            cmd.args(["-map", "0:a"]);
            for i in 1..=covers.len() {
                cmd.args(["-map", &format!("{i}:v")]);
            }
            if !covers.is_empty() {
                cmd.args(["-c:v", "copy", "-disposition:v", "attached_pic"]);
            }
            let out = cmd.args(extra).arg(&path).output().unwrap();
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            path
        };
        let extract = |path: &Path| {
            cache.generate(
                ThumbnailSource::EmbeddedCover(None),
                path,
                "audio/test",
                ThumbSize::Normal,
                &AtomicBool::new(false),
            )
        };
        for ext in ["jpg", "png", "bmp", "gif", "webp"] {
            let cover = format!("cover.{ext}");
            pixels.save(dir.path().join(&cover)).unwrap();
            let containers: &[&str] = match ext {
                "jpg" => &["mp3", "m4a", "flac"],
                "png" => &["mp3", "flac"],
                _ => &["mp3"],
            };
            for container in containers {
                let name = format!("{ext}.{container}");
                let track = make_track(&name, &[&cover], &[]);
                assert_eq!(extract(&track).unwrap().dimensions(), (32, 24), "{name}");
            }
        }
        // A 3x2 red PNG in a base64-encoded FLAC PICTURE block (picture type 3).
        let tag = concat!(
            "METADATA_BLOCK_PICTURE=AAAAAwAAAAlpbWFnZS9wbmcAAAAAAAAAAwAAAAIAAAAYAAAAAAAAAEuJ",
            "UE5HDQoaCgAAAA1JSERSAAAAAwAAAAIIAgAAABIW8U0AAAASSURBVHicY/jPwABBUOo/AwMAQdIF+yXRfCYAAAAASUVORK5CYII="
        );
        for name in ["comment.opus", "comment.ogg"] {
            let track = make_track(name, &[], &["-metadata", tag]);
            assert_eq!(extract(&track).unwrap().dimensions(), (3, 2), "{name}");
        }
        image::RgbImage::new(8, 8)
            .save(dir.path().join("back.png"))
            .unwrap();
        let two = make_track(
            "two.mp3",
            &["back.png", "cover.jpg"],
            &[
                "-metadata:s:v:0",
                "comment=Cover (back)",
                "-metadata:s:v:1",
                "comment=Cover (front)",
            ],
        );
        assert_eq!(extract(&two).unwrap().dimensions(), (32, 24));

        let bare = make_track("bare.mp3", &[], &[]);
        assert!(extract(&bare).is_err());
        // A desktop reader can supply other kinds of artwork within the same cap, but
        // must never re-decode an embedded picture rejected by our reader's size limits.
        let desktop = Thumbnailer {
            name: "test desktop reader".into(),
            exec: vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "test \"$(ulimit -v)\" -le {} && cp \"$1\" \"$2\"",
                    COVER_ADDRESS_SPACE >> 10
                ),
                "sh".into(),
                dir.path().join("back.png").to_str().unwrap().into(),
                "%o".into(),
            ],
            try_exec: None,
            mime_types: Vec::new(),
        };
        let with_desktop = |path: &Path| {
            cache.generate(
                ThumbnailSource::EmbeddedCover(Some(&desktop)),
                path,
                "audio/test",
                ThumbSize::Normal,
                &AtomicBool::new(false),
            )
        };
        assert_eq!(with_desktop(&bare).unwrap().dimensions(), (8, 8));
        image::RgbImage::new(MAX_OUTPUT_SIDE + 1, 1)
            .save(dir.path().join("oversize.png"))
            .unwrap();
        let oversize = make_track("oversize.mp3", &["oversize.png"], &[]);
        assert!(with_desktop(&oversize).is_err());
        let cancel = AtomicBool::new(true);
        assert_eq!(
            extract_cover(&two, &dir.path().join("cancelled.img"), &cancel).unwrap_err(),
            "Cancelled"
        );
        assert!(!dir.path().join("cancelled.img").exists());
    }

    #[test]
    fn cover_reader_bounds_encoded_size_and_dimensions_before_scaling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_OUTPUT_FILE + 1)
            .unwrap();
        assert_eq!(
            load_output(&path, 128).unwrap_err(),
            "Thumbnailer output too large"
        );
        image::RgbImage::new(MAX_OUTPUT_SIDE + 1, 1)
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        assert!(load_output(&path, 128).is_err());
    }

    #[test]
    fn generate_runs_thumbnailer_and_caches_failures() {
        let d = tmp_dir("gen");
        let cache = ThumbCache::new(d.join("thumbnails"), d.join("scratch"));
        // a fake thumbnailer that copies a PNG to %o; the input path has spaces and quotes
        let png = d.join("fixture.png");
        image::RgbaImage::from_pixel(600, 300, image::Rgba([200, 10, 10, 255]))
            .save(&png)
            .unwrap();
        let src = d.join("my \"clip\" 's.mp4");
        std::fs::write(&src, b"video").unwrap();
        let ok = Thumbnailer {
            name: "fake".into(),
            try_exec: None,
            exec: vec![
                "sh".into(),
                "-c".into(),
                "test -f \"$1\" && cp \"$2\" \"$3\"".into(),
                "sh".into(),
                "%i".into(),
                png.to_string_lossy().into(),
                "%o".into(),
            ],
            mime_types: vec!["video/mp4".into()],
        };
        let cancel = AtomicBool::new(false);
        let img = cache
            .generate(
                ThumbnailSource::Desktop(&ok),
                &src,
                "video/mp4",
                ThumbSize::Large,
                &cancel,
            )
            .unwrap();
        assert_eq!((img.width(), img.height()), (256, 128));
        let stamp = FileStamp::of(&std::fs::metadata(&src).unwrap());
        let uri = file_uri(&src);
        let (bytes, s) = cache.lookup(&uri, stamp, ThumbSize::Large).unwrap();
        assert_eq!(s, ThumbSize::Large);
        let texts = png_text_chunks(&bytes).unwrap();
        assert_eq!(text_value(&texts, "Thumb::Mimetype"), Some("video/mp4"));
        // scratch output was cleaned up
        assert_eq!(std::fs::read_dir(d.join("scratch")).unwrap().count(), 0);

        // failing thumbnailer → fail cache entry
        let src2 = d.join("broken.mp4");
        std::fs::write(&src2, b"x").unwrap();
        let bad = Thumbnailer {
            exec: vec!["false".into()],
            ..ok.clone()
        };
        assert!(
            cache
                .generate(
                    ThumbnailSource::Desktop(&bad),
                    &src2,
                    "video/mp4",
                    ThumbSize::Normal,
                    &cancel
                )
                .is_err()
        );
        let stamp2 = FileStamp::of(&std::fs::metadata(&src2).unwrap());
        assert!(cache.has_failed(&file_uri(&src2), stamp2));

        // timeout kills the process group
        let slow = Thumbnailer {
            exec: vec!["sh".into(), "-c".into(), "sleep 30".into()],
            ..ok.clone()
        };
        let t = Instant::now();
        let r = run_helper(
            slow.command(&src, "u", &d.join("o.png"), 128).unwrap(),
            &slow.name,
            Duration::from_millis(200),
            &cancel,
            None,
        );
        assert!(r.unwrap_err().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(3));

        // no network, whatever the file makes a thumbnailer do
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connect = || {
            let mut cmd = std::process::Command::new("bash");
            cmd.args(["-c", &format!("exec 3<>/dev/tcp/127.0.0.1/{port}")]);
            cmd
        };
        assert!(connect().status().unwrap().success());
        let limit = Duration::from_secs(10);
        assert!(run_helper(connect(), "bash", limit, &cancel, None).is_err());
        // and it does not start where the network cannot be blocked
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        std::thread::scope(|scope| {
            let run = || {
                run_helper(
                    std::process::Command::new("true"),
                    "true",
                    limit,
                    &cancel,
                    None,
                )
            };
            assert!(run().is_ok());
            scope.spawn(move || {
                crate::fs::web::refuse_filters();
                assert!(run().is_err());
            });
        });

        // never thumbnail inside the cache
        let inside = d.join("thumbnails/large/x.mp4");
        std::fs::write(&inside, b"x").unwrap();
        assert!(
            cache
                .generate(
                    ThumbnailSource::Desktop(&ok),
                    &inside,
                    "video/mp4",
                    ThumbSize::Normal,
                    &cancel
                )
                .is_err()
        );
        let _ = std::fs::remove_dir_all(d);
    }

    /// Manual check against the real system (thumbnailers in /usr/share, a temporary cache).
    /// `FILESPACE_THUMB_TEST=/path/to/file cargo test real_thumbnailers -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_thumbnailers() {
        let d = tmp_dir("real");
        let cache = ThumbCache::new(d.join("thumbnails"), d.join("scratch"));
        let reg = registry();
        for t in reg.thumbnailers() {
            println!("thumbnailer {} -> {:?}", t.name, t.exec);
        }
        let files: Vec<PathBuf> = std::env::var("FILESPACE_THUMB_TEST")
            .map(|v| v.split(':').map(PathBuf::from).collect())
            .unwrap_or_else(|_| vec![PathBuf::from("/usr/share/doc/speex/manual.pdf")]);
        let cancel = AtomicBool::new(false);
        for f in files {
            let (t, mime) = reg.for_path(&f).expect("no thumbnailer");
            let t0 = Instant::now();
            let img = cache
                .generate(
                    ThumbnailSource::Desktop(t),
                    &f,
                    &mime,
                    ThumbSize::Large,
                    &cancel,
                )
                .unwrap();
            println!(
                "{} [{mime}] via {}: {}x{} in {:?}",
                f.display(),
                t.name,
                img.width(),
                img.height(),
                t0.elapsed()
            );
            let stamp = FileStamp::of(&std::fs::metadata(&f).unwrap());
            assert!(
                cache
                    .lookup(&file_uri(&f), stamp, ThumbSize::Large)
                    .is_some()
            );
        }
        println!("cache: {}", d.display());
    }

    /// Read-only check that thumbnails made by other apps in ~/.cache/thumbnails are found.
    #[test]
    #[ignore]
    fn reuses_existing_user_thumbnails() {
        let cache = ThumbCache::user().unwrap();
        let mut checked = 0;
        let mut valid = 0;
        for size in ThumbSize::ALL {
            let Ok(rd) = std::fs::read_dir(cache.root().join(size.dir_name())) else {
                continue;
            };
            for e in rd.flatten().take(200) {
                let Ok(bytes) = std::fs::read(e.path()) else {
                    continue;
                };
                let Some(texts) = png_text_chunks(&bytes) else {
                    continue;
                };
                let Some(uri) = text_value(&texts, "Thumb::URI") else {
                    continue;
                };
                // the file name is the MD5 of the URI
                assert_eq!(
                    e.file_name().to_string_lossy(),
                    format!("{}.png", md5_hex(uri.as_bytes())),
                    "{uri}"
                );
                checked += 1;
                let Some(path) = uri.strip_prefix("file://") else {
                    continue;
                };
                let raw: Vec<u8> = {
                    let b = path.as_bytes();
                    let mut v = Vec::new();
                    let mut i = 0;
                    while i < b.len() {
                        if b[i] == b'%' && i + 2 < b.len() {
                            v.push(
                                u8::from_str_radix(
                                    std::str::from_utf8(&b[i + 1..i + 3]).unwrap(),
                                    16,
                                )
                                .unwrap(),
                            );
                            i += 3;
                        } else {
                            v.push(b[i]);
                            i += 1;
                        }
                    }
                    v
                };
                let p = PathBuf::from(OsString::from_vec(raw));
                assert_eq!(file_uri(&p), uri, "our URI encoding differs");
                if let Ok(m) = std::fs::metadata(&p)
                    && cache.lookup(uri, FileStamp::of(&m), size).is_some()
                {
                    valid += 1;
                }
            }
        }
        println!("checked {checked} cached thumbnails, {valid} valid for their current files");
    }
}
