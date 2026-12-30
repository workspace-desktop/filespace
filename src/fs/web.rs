//! Media from the web, shown in the Inspector: addresses and bounded downloads of pictures,
//! text and playlists.
//!
//! Nothing here connects on its own. The Inspector asks first (see [`WebAccess`]) and calls
//! [`Client::fetch`] or starts a player with web access only after consent.
use crate::fs::playlist::{self, List, Origin, Playlist};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// Largest picture or text file downloaded for the Inspector.
pub const DOWNLOAD_LIMIT: usize = 64 * 1024 * 1024;
/// How often one address may lead to the next.
pub const REDIRECT_LIMIT: usize = 5;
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

    /// Whether a question about one of them covers the other. A `www.` makes no difference.
    pub fn same_site(&self, other: &Self) -> bool {
        let (a, b) = (self.host(), other.host());
        a.strip_prefix("www.").unwrap_or(&a) == b.strip_prefix("www.").unwrap_or(&b)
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
const DOWNLOADS: &str = "filespace-web-";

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
    /// The same, but the stream names other servers, too. All of them, its own first.
    MediaFrom(Vec<String>),
    /// It leads to another server, which was not contacted.
    Moved(Address),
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

/// Ends the requests of the clients made with it: running ones at once, also where a server says
/// nothing, and no new ones start.
#[derive(Clone, Default)]
pub struct Stop(Arc<(AtomicBool, Mutex<Vec<Weak<ureq::Agent>>>)>);

impl Stop {
    pub fn stop(&self) {
        let (stopped, agents) = &*self.0;
        stopped.store(true, Ordering::SeqCst);
        // A client that is made later finds the mark above before its first request.
        let agents = std::mem::take(&mut *agents.lock().unwrap_or_else(|e| e.into_inner()));
        for agent in agents.iter().filter_map(Weak::upgrade) {
            ureq::Agent::clone(&agent).shutdown();
        }
    }

    pub fn stopped(&self) -> bool {
        self.0.0.load(Ordering::SeqCst)
    }
}

/// Fetches one or several addresses. Blocks; use it on a worker thread, after the user agreed
/// to connect.
pub struct Client {
    agent: Arc<ureq::Agent>,
    stop: Stop,
}

impl Client {
    pub fn new(stop: Stop) -> Result<Self, String> {
        let agent = Arc::new(agent()?);
        let mut agents = stop.0.1.lock().unwrap_or_else(|e| e.into_inner());
        agents.push(Arc::downgrade(&agent));
        drop(agents);
        Ok(Self { agent, stop })
    }

    /// Ask an address what it is and download it if it is a playlist, or a picture or text of
    /// at most `limit` bytes. Everything received is taken off `left`.
    pub fn fetch(
        &self,
        address: &Address,
        limit: usize,
        left: &AtomicUsize,
    ) -> Result<Fetched, String> {
        if address.is_media() {
            return Ok(Fetched::Media);
        }
        let host = address.host();
        let mut origin = address.clone();
        let mut redirects = 0;
        let mut response = loop {
            if self.stop.stopped() {
                return Err("Cancelled".to_owned());
            }
            let response = match self.agent.get(origin.as_str()).call() {
                Ok(response) => response,
                // Older radio servers answer `ICY 200 OK`, which is not HTTP. The player knows
                // it.
                Err(ureq::Error::Http(_) | ureq::Error::Protocol(_)) => return Ok(Fetched::Media),
                Err(error) => return Err(explain(&host, error)),
            };
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                break response;
            }
            let to = header(&response, "location")
                .and_then(|to| origin.join(to))
                .filter(Address::is_page)
                .ok_or_else(|| format!("{host} leads to a place that cannot be opened"))?;
            if !to.same_site(&origin) {
                return Ok(Fetched::Moved(to));
            }
            if redirects == REDIRECT_LIMIT {
                return Err(keeps_redirecting(&host));
            }
            redirects += 1;
            origin = to;
        };
        let mime = header(&response, "content-type")
            .and_then(|v| v.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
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
        let most = limit.min(left.load(Ordering::Relaxed));
        if response.body().content_length() > Some(most as u64) {
            return Err(too_large());
        }
        let mut body = response.body_mut().as_reader();
        let mut download = |out: &mut dyn Write| {
            let mut chunk = vec![0; 64 * 1024];
            let mut len = 0;
            loop {
                if self.stop.stopped() {
                    return Err("Cancelled".to_owned());
                }
                let n = body
                    .read(&mut chunk)
                    .map_err(|e| format!("The connection to {host} broke off: {e}"))?;
                if n == 0 {
                    return Ok(());
                }
                len += n;
                let take = |left: usize| left.checked_sub(n);
                let paid = left.try_update(Ordering::Relaxed, Ordering::Relaxed, take);
                if len > limit || paid.is_err() {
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
                Some(Playlist::Stream(mut hosts)) if hosts.iter().any(|h| *h != origin.host()) => {
                    hosts.retain(|host| *host != origin.host());
                    hosts.insert(0, origin.host());
                    Fetched::MediaFrom(hosts)
                }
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

fn header<'a>(response: &'a ureq::http::Response<ureq::Body>, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

pub fn keeps_redirecting(host: &str) -> String {
    format!("{host} keeps redirecting")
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
        .user_agent(concat!("Filespace/", env!("CARGO_PKG_VERSION")))
        // `Client::fetch` follows them, as far as the user agreed to.
        .max_redirects(0)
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
        error => {
            let detail = error.to_string();
            if detail.contains("certificate") {
                format!(
                    "{host} cannot prove who it is (its certificate is not valid), so Filespace did not connect"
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
/// Where it cannot be set, this fails, and the caller must not go on.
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
    install(&mut filter)
}

/// Set a filter for the calling thread, and the threads and processes it starts from then on.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn install(filter: &mut [libc::sock_filter]) -> std::io::Result<()> {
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

/// There is no filter for other processors, so the tools do not start there.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn block_network() -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
}

/// Let every later [`block_network`] of the calling thread, and of what it starts, fail as on
/// a system without such filters.
#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn refuse_filters() {
    let op = |code: u32, k: u32, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    install(&mut [
        op(LOAD, 0, 0, 0),
        op(EQ, libc::SYS_prctl as u32, 0, 3),
        op(LOAD, 16, 0, 0),
        op(EQ, libc::PR_SET_SECCOMP as u32, 0, 1),
        op(RETURN, libc::SECCOMP_RET_ERRNO | libc::EINVAL as u32, 0, 0),
        op(RETURN, libc::SECCOMP_RET_ALLOW, 0, 0),
    ])
    .unwrap();
    assert!(block_network().is_err());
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
        let client = Client::new(Stop::default()).unwrap();
        let left = AtomicUsize::new(1000);
        let get = |path: &str| client.fetch(&address(&format!("{base}{path}")), 100, &left);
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
        let received = [4, 39, 37, 10, 4].iter().sum::<usize>();
        assert_eq!(left.load(Ordering::Relaxed), 1000 - received);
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
        let client = Client::new(Stop::default()).unwrap();
        let left = AtomicUsize::new(100);
        let result = client.fetch(&file, 100, &left);
        assert!(result.is_err());
        server.join().unwrap();
    }

    #[test]
    fn other_servers_are_a_new_question() {
        let (other, never) = serve(vec![]);
        never.join().unwrap();
        let moved = |to: &str| response(&format!("302 Found\r\nLocation: {to}"), b"");
        let stream = |part: &str| {
            let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{part}\n");
            let head = "200 OK\r\nContent-Type: application/vnd.apple.mpegurl";
            response(head, text.as_bytes())
        };
        let (base, server) = serve(vec![
            moved(&format!("{other}/a.png")),
            stream("https://cdn.test/0.ts"),
            moved("/1"),
            moved("/2"),
            moved("/3"),
            moved("/4"),
            moved("/5"),
            moved("/6"),
            response("200 OK\r\nContent-Type: text/plain", &[b'x'; 60]),
            response("200 OK\r\nContent-Type: text/plain", &[b'x'; 60]),
        ]);
        let stop = Stop::default();
        let client = Client::new(stop.clone()).unwrap();
        let left = AtomicUsize::new(150);
        let get = |path: &str| client.fetch(&address(&format!("{base}{path}")), 100, &left);
        // The other server is gone: contacting it would be an error.
        let Ok(Fetched::Moved(to)) = get("/a.png") else {
            panic!("it should ask");
        };
        assert_eq!(to.as_str(), format!("{other}/a.png"));
        let Ok(Fetched::MediaFrom(hosts)) = get("/live.m3u8") else {
            panic!("it should ask");
        };
        assert_eq!(hosts, [address(&base).host(), "cdn.test".to_owned()]);
        assert!(get("/0").is_err_and(|e| e.contains("keeps redirecting")));
        // What was received counts, however it ended.
        assert!(get("/a.txt").is_ok());
        assert!(get("/b.txt").is_err_and(|e| e.contains("Too large")));
        assert_eq!(server.join().unwrap(), 10);
        stop.stop();
        assert!(get("/c.txt").is_err_and(|e| e == "Cancelled"), "no request");

        let site = |a: &str, b: &str| address(a).same_site(&address(b));
        assert!(site("http://a.test/x", "https://www.a.test/y"));
        assert!(!site("https://a.test", "https://a.test:8443"));
        assert!(!site("https://a.test", "https://b.a.test"));
    }

    #[test]
    fn a_silent_server_does_not_keep_a_stopped_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // Silent from the start, and in the middle of an answer.
        for start in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\nx",
        ] {
            let stop = Stop::default();
            let client = Client::new(stop.clone()).unwrap();
            let address = address(&format!("{base}/a.txt"));
            let request = std::thread::spawn(move || {
                let result = client.fetch(&address, 100, &AtomicUsize::new(100));
                (result.is_err(), std::time::Instant::now())
            });
            let (mut server, _) = listener.accept().unwrap();
            assert!(server.read(&mut [0; 4096]).unwrap() > 0);
            server.write_all(start.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            assert!(!request.is_finished());
            let stopped = std::time::Instant::now();
            stop.stop();
            let (failed, ended) = request.join().unwrap();
            assert!(failed && ended - stopped < Duration::from_secs(5));
            assert!(
                matches!(server.read(&mut [0; 1]), Ok(0) | Err(_)),
                "hung up"
            );
        }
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
