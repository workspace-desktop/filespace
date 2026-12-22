//! Media from the web, shown in the Inspector: addresses and bounded downloads of pictures,
//! text and playlists.
//!
//! Nothing here connects on its own. The Inspector asks first (see [`WebAccess`]) and calls
//! [`Client::fetch`] or starts a player with web access only after consent.
use crate::fs::playlist::{self, List, Origin, Playlist};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use ureq::ResponseExt;

/// Largest picture or text file downloaded for the Inspector.
pub const DOWNLOAD_LIMIT: usize = 64 * 1024 * 1024;
/// Addresses that only the player understands: cameras, broadcasts and network television.
const STREAMS: [&str; 7] = ["rtsp", "rtsps", "rtmp", "rtmps", "srt", "udp", "rtp"];

/// Whether the Inspector may connect to the web.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WebAccess {
    /// Ask before every address or streaming playlist.
    #[default]
    Ask,
    Allow,
    Off,
}

/// An `http` or `https` address, or one of a stream.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Address(url::Url);

impl Address {
    pub fn parse(text: &str) -> Option<Self> {
        Self::new(url::Url::parse(text.trim()).ok()?)
    }

    fn new(url: url::Url) -> Option<Self> {
        let known = matches!(url.scheme(), "http" | "https") || STREAMS.contains(&url.scheme());
        let host = url.host_str().is_some_and(|host| !host.is_empty());
        (known && host).then_some(Self(url))
    }

    /// The address a page or list at this one calls `target`.
    pub fn join(&self, target: &str) -> Option<Self> {
        Self::new(self.0.join(target).ok()?)
    }

    /// What FFmpeg may use to play this. Local files are never among it.
    pub fn protocols(&self) -> &'static str {
        match self.0.scheme() {
            "rtsp" | "rtsps" => "rtsp,rtp,srtp,udp,tcp,tls",
            "rtmp" | "rtmps" => "rtmp,rtmps,tcp,tls",
            "srt" => "srt",
            "udp" | "rtp" => "udp,rtp",
            _ => "crypto,data,http,https,httpproxy,tcp,tls",
        }
    }

    /// Whether a browser opens this, too.
    pub fn is_page(&self) -> bool {
        matches!(self.0.scheme(), "http" | "https")
    }

    pub fn is_camera(&self) -> bool {
        matches!(self.0.scheme(), "rtsp" | "rtsps")
    }

    /// Where it connects to, as `host` or `host:port`. International names stay in their
    /// `xn--` form, so a lookalike letter is visible.
    pub fn host(&self) -> String {
        let host = self.0.host_str().unwrap_or_default();
        match self.0.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    /// The last part of the path, or the host for a bare address.
    pub fn name(&self) -> String {
        let last = self.0.path().rsplit('/').find(|s| !s.is_empty());
        let name: String = last
            .map(decode_name)
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if name.trim().is_empty() {
            self.host()
        } else {
            name
        }
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    fn ext(&self) -> String {
        let name = self.name();
        match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
            _ => String::new(),
        }
    }

    /// Whether the name alone says this is for the player, so it needs no download first.
    pub fn is_media(&self) -> bool {
        let ext = self.ext();
        // Not `ts`: that is TypeScript as often as it is video, so the server decides.
        STREAMS.contains(&self.0.scheme())
            || matches!(
                ext.as_str(),
                "mpd"
                    | "mp4"
                    | "m4v"
                    | "mkv"
                    | "webm"
                    | "mov"
                    | "avi"
                    | "ogv"
                    | "mpg"
                    | "mpeg"
                    | "mp3"
                    | "flac"
                    | "ogg"
                    | "oga"
                    | "opus"
                    | "wav"
                    | "m4a"
                    | "aac"
            )
    }
}

/// Undo the `%20` form of names in addresses.
pub fn decode_name(segment: &str) -> String {
    let bytes = crate::fs::clipboard::percent_decode(segment);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Folders for downloads start with this.
const DOWNLOADS: &str = "cockpit-web-";

/// Whether [`Client::fetch`] made this file. It goes away with the view, so nothing about it
/// should stay on the disk.
pub fn is_download(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|folder| folder.as_encoded_bytes().starts_with(DOWNLOADS.as_bytes()))
}

/// How an address turned out once it answered.
pub enum Fetched {
    /// Sound, video or a stream: the player opens the address itself.
    Media,
    /// Songs or channels to choose from.
    List(Arc<List>),
    /// A picture or text, downloaded into a folder that is removed with this value.
    File {
        path: PathBuf,
        /// Where it was after redirects. Names in it are relative to that.
        origin: Address,
        folder: tempfile::TempDir,
    },
    /// A page for a browser.
    Page,
    /// Something the Inspector does not show, with its type.
    Other(String),
}

/// Fetches one or several addresses. Blocks; use it on a worker thread, after the user agreed
/// to connect.
pub struct Client(ureq::Agent);

impl Client {
    pub fn new() -> Result<Self, String> {
        agent().map(Self)
    }

    /// Ask an address what it is and download it if it is a playlist, or a picture or text of
    /// at most `limit` bytes.
    pub fn fetch(
        &self,
        address: &Address,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Fetched, String> {
        if address.is_media() {
            return Ok(Fetched::Media);
        }
        let host = address.host();
        let mut response = match self.0.get(address.as_str()).call() {
            Ok(response) => response,
            // Older radio servers answer `ICY 200 OK`, which is not HTTP. The player knows it.
            Err(ureq::Error::Http(_) | ureq::Error::Protocol(_)) => return Ok(Fetched::Media),
            Err(error) => return Err(explain(&host, error)),
        };
        let mime = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let origin = Address::parse(&response.get_uri().to_string());
        let origin = origin.unwrap_or_else(|| address.clone());
        // The name after redirects says more, unless it is only a number on some server.
        let ext = Some(origin.ext()).filter(|ext| !ext.is_empty());
        let shown = shown_as(&mime, &ext.unwrap_or_else(|| address.ext()));
        let limit = match shown {
            Shown::Media => return Ok(Fetched::Media),
            Shown::Other if origin.is_media() => return Ok(Fetched::Media),
            Shown::Page => return Ok(Fetched::Page),
            Shown::Other => return Ok(Fetched::Other(mime)),
            Shown::Playlist => playlist::SIZE_LIMIT,
            Shown::File(_) => limit,
        };
        let too_large = || {
            let limit = crate::query::format_size(limit as u64);
            format!("Too large to show (over {limit})")
        };
        if response.body().content_length() > Some(limit as u64) {
            return Err(too_large());
        }
        let mut body = response.body_mut().as_reader();
        let mut download = |out: &mut dyn Write| {
            let mut chunk = vec![0; 64 * 1024];
            let mut len = 0;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".to_owned());
                }
                let n = body
                    .read(&mut chunk)
                    .map_err(|e| format!("The connection to {host} broke off: {e}"))?;
                if n == 0 {
                    return Ok(());
                }
                len += n;
                if len > limit {
                    return Err(too_large());
                }
                out.write_all(&chunk[..n]).map_err(not_kept)?;
            }
        };
        let Shown::File(ext) = shown else {
            let mut data = Vec::new();
            download(&mut data)?;
            return Ok(match playlist::parse(&data, Origin::Web(&origin)) {
                Some(Playlist::List(list)) => Fetched::List(list),
                // The player reads a stream itself, again and again while it runs.
                _ => Fetched::Media,
            });
        };
        let folder = tempfile::Builder::new().prefix(DOWNLOADS).tempdir();
        let folder = folder.map_err(not_kept)?;
        let path = folder.path().join(file_name(&address.name(), &ext));
        download(&mut std::fs::File::create(&path).map_err(not_kept)?)?;
        Ok(Fetched::File {
            path,
            origin,
            folder,
        })
    }
}

fn not_kept(error: std::io::Error) -> String {
    format!("Could not keep the download: {error}")
}

fn agent() -> Result<ureq::Agent, String> {
    let roots: Vec<_> = rustls_native_certs::load_native_certs()
        .certs
        .iter()
        .map(|c| ureq::tls::Certificate::from_der(c.as_ref()).to_owned())
        .collect();
    if roots.is_empty() {
        return Err("No system certificates found to check web addresses with".into());
    }
    // Marked deprecated for lacking post-quantum key exchange. The replacement needs a C and
    // assembly build that packagers would have to carry.
    #[allow(deprecated)]
    let crypto = rustls::crypto::ring::default_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(crypto))
        .root_certs(ureq::tls::RootCerts::Specific(Arc::new(roots)))
        .build();
    Ok(ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(concat!("Cockpit/", env!("CARGO_PKG_VERSION")))
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into())
}

fn explain(host: &str, error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(404 | 410) => format!("{host} has nothing at this address"),
        ureq::Error::StatusCode(401 | 403) => format!("{host} does not allow opening this"),
        ureq::Error::StatusCode(code) => format!("{host} answered with error {code}"),
        ureq::Error::HostNotFound => format!("Cannot find {host}"),
        ureq::Error::Timeout(_) => format!("{host} did not answer in time"),
        ureq::Error::TooManyRedirects => format!("{host} keeps redirecting"),
        error => {
            let detail = error.to_string();
            if detail.contains("certificate") {
                format!(
                    "{host} cannot prove who it is (its certificate is not valid), so Cockpit did not connect"
                )
            } else {
                format!("Cannot connect to {host}: {detail}")
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Shown {
    Media,
    Page,
    Playlist,
    /// Kept with this extension, which decides how the Inspector reads it.
    File(String),
    Other,
}

/// Decide from the server's type, and from the name only where the type says nothing. The
/// extension always comes from this list, so a server cannot pick another file reader.
fn shown_as(mime: &str, ext: &str) -> Shown {
    let image = |ext: &str| {
        matches!(
            ext,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
        )
    };
    let text = |ext: &str| {
        matches!(
            ext,
            "md" | "markdown"
                | "txt"
                | "log"
                | "csv"
                | "json"
                | "xml"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "css"
                | "js"
                | "ts"
                | "rs"
                | "py"
                | "sh"
                | "c"
                | "h"
                | "cpp"
                | "go"
        )
    };
    let keep =
        |known: bool, fallback: &str| Shown::File(if known { ext } else { fallback }.to_owned());
    match mime {
        "text/html" | "application/xhtml+xml" => Shown::Page,
        "application/vnd.apple.mpegurl"
        | "application/x-mpegurl"
        | "application/mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl"
        | "audio/x-scpls" => Shown::Playlist,
        "application/dash+xml" | "application/ogg" => Shown::Media,
        "image/png" | "image/apng" => Shown::File("png".into()),
        "image/jpeg" => Shown::File("jpg".into()),
        "image/gif" => Shown::File("gif".into()),
        "image/webp" => Shown::File("webp".into()),
        "image/bmp" => Shown::File("bmp".into()),
        "image/svg+xml" => Shown::File("svg".into()),
        "image/tiff" => Shown::File("tiff".into()),
        "image/x-icon" | "image/vnd.microsoft.icon" => Shown::File("ico".into()),
        "text/markdown" | "text/x-markdown" => Shown::File("md".into()),
        "application/json" => Shown::File("json".into()),
        "application/xml" => Shown::File("xml".into()),
        "" | "application/octet-stream" | "binary/octet-stream" | "text/plain"
            if playlist::is_playlist_ext(ext) =>
        {
            Shown::Playlist
        }
        "" | "application/octet-stream" | "binary/octet-stream" if image(ext) || text(ext) => {
            keep(true, ext)
        }
        _ if mime.starts_with("audio/") || mime.starts_with("video/") => Shown::Media,
        _ if mime.starts_with("text/")
            || mime.ends_with("+json")
            || mime.ends_with("+xml")
            || matches!(
                mime,
                "application/yaml"
                    | "application/x-yaml"
                    | "application/toml"
                    | "application/javascript"
            ) =>
        {
            keep(text(ext), "txt")
        }
        _ => Shown::Other,
    }
}

/// A plain local name ending in `ext`.
fn file_name(name: &str, ext: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    };
    let stem: String = stem
        .chars()
        .map(|c| if c == '/' || c.is_control() { '_' } else { c })
        .take(60)
        .collect();
    let stem = stem.trim_start_matches('.').trim();
    format!("{}.{ext}", if stem.is_empty() { "download" } else { stem })
}

/// Take network access away from the calling process: it can then create local sockets only
/// (sound servers, desktop services). This keeps media libraries from connecting because a
/// file told them to; it is not a sandbox against exploited code. The filter survives `exec`.
///
/// Async-signal-safe, for use between `fork` and `exec`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn block_network() -> std::io::Result<()> {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xC000_00B7;
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const EQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const AT_LEAST: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
    /// Set in the numbers of the x32 system calls, a second way to reach each call.
    const X32: u32 = 0x4000_0000;
    const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
    let op = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    // seccomp_data: nr at 0, arch at 4, low half of the first argument at 16.
    let mut filter = [
        op(LOAD, 4, 0, 0),
        op(EQ, ARCH, 0, 7),
        op(LOAD, 0, 0, 0),
        op(AT_LEAST, X32, 5, 0),
        op(EQ, libc::SYS_socket as u32, 0, 3),
        op(LOAD, 16, 0, 0),
        op(EQ, libc::AF_UNIX as u32, 1, 0),
        op(EQ, libc::AF_NETLINK as u32, 0, 1),
        op(RETURN, libc::SECCOMP_RET_ALLOW, 0, 0),
        op(RETURN, DENY, 0, 0),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the program outlives both calls, which copy it.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn block_network() -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    fn address(text: &str) -> Address {
        Address::parse(text).unwrap()
    }

    #[test]
    fn only_web_addresses_are_accepted() {
        for text in [
            "/home/me/a.mp4",
            "~/a.mp4",
            "a.mp4",
            "starred://",
            "file:///etc/passwd",
            "ftp://example.com/a",
            "rtsp:///a",
            "udp:a",
            "javascript:alert(1)",
            "https://",
            "",
        ] {
            assert_eq!(Address::parse(text), None, "{text}");
        }
        let a = address("  HTTPS://Example.com:8443/live/My%20show.mp4?key=1 ");
        assert_eq!(a.host(), "example.com:8443");
        assert_eq!(a.name(), "My show.mp4");
        assert!(a.is_media());
        // A playlist is read first: it may be a list to choose from.
        assert!(!address("https://example.com/live.m3u8").is_media());
        assert_eq!(address("https://example.com/").name(), "example.com");
        // The password part is not the host, and lookalike letters show.
        assert_eq!(address("https://bank.com@evil.test/x").host(), "evil.test");
        assert_eq!(
            address("https://ex\u{430}mple.com/").host(),
            "xn--exmple-4nf.com"
        );
        assert!(!address("https://example.com/main.ts").is_media());
        assert!(!address("https://example.com/README.md").is_media());
        let camera = address("rtsp://me:secret@cam.test:554/1");
        assert!(camera.is_media() && camera.host() == "cam.test:554");
        assert_eq!(address("udp://@239.0.0.1:1234").host(), "239.0.0.1:1234");
        for text in [
            "https://a.test",
            "rtsp://a.test",
            "rtmp://a.test/x",
            "srt://a.test:1",
        ] {
            assert!(!address(text).protocols().contains("file"), "{text}");
        }
    }

    #[test]
    fn the_server_type_decides_and_never_picks_another_reader() {
        let file = |ext: &str| Shown::File(ext.into());
        assert_eq!(shown_as("text/html", "md"), Shown::Page);
        assert_eq!(shown_as("image/png", "ttf"), file("png"));
        assert_eq!(shown_as("text/plain", "blend"), file("txt"));
        assert_eq!(shown_as("text/plain", "rs"), file("rs"));
        assert_eq!(shown_as("text/markdown", ""), file("md"));
        assert_eq!(shown_as("application/octet-stream", "png"), file("png"));
        assert_eq!(shown_as("", "step"), Shown::Other);
        assert_eq!(shown_as("application/zip", "png"), Shown::Other);
        assert_eq!(shown_as("audio/mpeg", ""), Shown::Media);
        assert_eq!(
            shown_as("application/vnd.apple.mpegurl", ""),
            Shown::Playlist
        );
        assert_eq!(shown_as("text/plain", "m3u"), Shown::Playlist);
        assert_eq!(shown_as("text/html", "m3u"), Shown::Page);
        assert_eq!(shown_as("audio/mpeg", "m3u"), Shown::Media);
        for name in ["../../etc/passwd", "/etc/passwd", "...", "a\n/b"] {
            let kept = file_name(name, "txt");
            assert!(
                !kept.contains(['/', '\n']) && !kept.starts_with('.'),
                "{kept}"
            );
        }
        assert_eq!(file_name("a/b.png", "png"), "a_b.png");
        assert_eq!(file_name("..", "png"), "download.png");
    }

    /// Answers each connection with the next response, and counts them.
    fn serve(responses: Vec<Vec<u8>>) -> (String, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let mut served = 0;
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(&response);
                served += 1;
            }
            served
        });
        (base, thread)
    }

    fn response(head: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn fetch_downloads_pictures_and_text_only() {
        let go = AtomicBool::new(false);
        let (base, server) = serve(vec![
            response(
                "200 OK\r\nContent-Type: text/markdown; charset=utf-8",
                b"# Hi",
            ),
            response("200 OK\r\nContent-Type: text/html", b"<p>page"),
            response("200 OK\r\nContent-Type: audio/mpeg", b"xx"),
            response("404 Not Found", b""),
            response(
                "200 OK\r\nContent-Type: audio/x-scpls",
                b"[playlist]\nFile1=/live.mp3\nTitle1=Live\n",
            ),
            response(
                "200 OK\r\nContent-Type: application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n0.ts\n",
            ),
            b"ICY 200 OK\r\nicy-name: Radio\r\n\r\nxx".to_vec(),
            response("200 OK\r\nContent-Type: image/png", &[0; 101]),
            response("302 Found\r\nLocation: /docs/README.md", b""),
            response("200 OK\r\nContent-Type: text/plain", b"![](a.png)"),
            response("302 Found\r\nLocation: /files/7", b""),
            response("200 OK\r\nContent-Type: text/plain", b"# Hi"),
            response("302 Found\r\nLocation: /film.mp4", b""),
            response("200 OK\r\nContent-Type: application/octet-stream", b"xx"),
        ]);
        let client = Client::new().unwrap();
        let get = |path: &str| client.fetch(&address(&format!("{base}{path}")), 100, &go);
        let Ok(Fetched::File { path, folder, .. }) = get("/README.md") else {
            panic!("markdown should be downloaded");
        };
        assert_eq!(path.file_name().unwrap(), "README.md");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Hi");
        assert!(is_download(&path) && !is_download(Path::new("/home/me/README.md")));
        drop(folder);
        assert!(!path.exists(), "the download goes away with the view");
        assert!(matches!(get("/page"), Ok(Fetched::Page)));
        assert!(matches!(get("/stream"), Ok(Fetched::Media)));
        assert!(get("/gone").is_err_and(|e| e.contains("nothing at this address")));
        let Ok(Fetched::List(list)) = get("/radio.pls") else {
            panic!("a list should be shown");
        };
        assert_eq!(&*list.entries[0].title, "Live");
        let live = playlist::Source::Web(format!("{base}/live.mp3").into());
        assert_eq!(list.entries[0].source, live);
        assert!(matches!(get("/a.m3u8"), Ok(Fetched::Media)));
        assert!(matches!(get("/radio"), Ok(Fetched::Media)));
        assert!(get("/big.png").is_err_and(|e| e.contains("Too large")));
        // Either name may tell what plain text is.
        for (asked, to) in [("/latest", "/docs/README.md"), ("/a.md", "/files/7")] {
            let Ok(Fetched::File { origin, path, .. }) = get(asked) else {
                panic!("a redirect should be followed");
            };
            assert_eq!(origin.as_str(), format!("{base}{to}"));
            assert_eq!(path.extension().unwrap(), "md");
        }
        assert!(matches!(get("/trailer"), Ok(Fetched::Media)));
        assert_eq!(server.join().unwrap(), 14);
        // A media name goes straight to the player, without a request.
        assert!(matches!(get("/a.mp4"), Ok(Fetched::Media)));
    }

    #[test]
    fn a_redirect_cannot_leave_the_web() {
        let (base, server) = serve(vec![response(
            "302 Found\r\nLocation: file:///etc/hostname",
            b"",
        )]);
        let file = address(&format!("{base}/x"));
        let client = Client::new().unwrap();
        assert!(client.fetch(&file, 100, &AtomicBool::new(false)).is_err());
        server.join().unwrap();
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn the_guard_blocks_the_network_but_not_local_sockets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        // The filter covers the thread that sets it, so the other tests keep their network.
        std::thread::spawn(move || {
            assert!(std::net::TcpStream::connect(to).is_ok());
            block_network().unwrap();
            let error = std::net::TcpStream::connect(to).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(std::net::UdpSocket::bind("127.0.0.1:0").is_err());
            assert!(std::os::unix::net::UnixDatagram::unbound().is_ok());
        })
        .join()
        .unwrap();
    }
}
