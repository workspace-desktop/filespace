//! Media from the web, shown in the Inspector: addresses, playlists that stream from
//! elsewhere, and bounded downloads of pictures and text.
//!
//! Nothing here connects on its own. The Inspector asks first (see [`WebAccess`]) and calls
//! [`fetch`] or starts a player with web access only after consent.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Playlists are plain text. An address past this point is not offered for consent, so the
/// player's network guard refuses it.
const PLAYLIST_LIMIT: u64 = 1024 * 1024;
/// Hosts read from a playlist. The question only names the first ones.
pub const HOST_LIMIT: usize = 32;
/// Longest `name:password@host:port` read from a playlist.
const AUTHORITY_LIMIT: usize = 512;
/// Largest picture or text file downloaded for the Inspector.
const DOWNLOAD_LIMIT: usize = 64 * 1024 * 1024;

/// Whether the Inspector may connect to the web.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WebAccess {
    /// Ask before every address or streaming playlist.
    #[default]
    Ask,
    Allow,
    Off,
}

/// An `http` or `https` address.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Address(url::Url);

impl Address {
    pub fn parse(text: &str) -> Option<Self> {
        let url = url::Url::parse(text.trim()).ok()?;
        (matches!(url.scheme(), "http" | "https") && url.has_host()).then_some(Self(url))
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
            .map(decode)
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
        is_playlist_ext(&ext)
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

fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%'
            && let Some(high) = bytes.get(i + 1).copied().and_then(hex)
            && let Some(low) = bytes.get(i + 2).copied().and_then(hex)
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_playlist_ext(ext: &str) -> bool {
    matches!(ext, "m3u8" | "m3u" | "pls")
}

pub fn is_playlist_name(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| is_playlist_ext(&e.to_ascii_lowercase()))
}

/// A playlist file and the places it plays from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Playlist {
    /// Hosts it connects to, in order of appearance, up to [`HOST_LIMIT`]. Empty when
    /// everything is local.
    pub hosts: Vec<String>,
}

/// Read a playlist file. `None` when it is not one, or lists nothing.
pub fn playlist(path: &Path) -> Option<Playlist> {
    if !is_playlist_name(path) {
        return None;
    }
    let mut bytes = Vec::new();
    crate::fs::launch::open_regular_file(path)
        .ok()?
        .take(PLAYLIST_LIMIT)
        .read_to_end(&mut bytes)
        .ok()?;
    parse_playlist(&String::from_utf8_lossy(&bytes))
}

fn parse_playlist(text: &str) -> Option<Playlist> {
    let mut out = Playlist::default();
    let mut entries = false;
    // FFmpeg also ends a line at a lone carriage return or a zero byte.
    let lines = text
        .trim_start_matches('\u{feff}')
        .split(['\n', '\r', '\0']);
    for line in lines.map(str::trim) {
        // Channel lists carry logo and guide addresses in `#EXTINF`, which are never loaded.
        // `#EXT-X-` tags name keys, headers and alternate tracks, which are.
        let tag = line.starts_with('#');
        if line.is_empty() || (tag && !line.starts_with("#EXT-X-")) {
            continue;
        }
        entries |= !tag && (!line.starts_with('[') || line.contains("://"));
        for host in remote_hosts(line) {
            entries = true;
            if !out.hosts.contains(&host) {
                out.hosts.push(host);
                if out.hosts.len() == HOST_LIMIT {
                    return Some(out);
                }
            }
        }
    }
    entries.then_some(out)
}

/// The host of every address in a line, except `file://`. Read the way FFmpeg does, which is
/// looser than the URL standard: slashes are optional, and all before the last `@` is a name.
fn remote_hosts(line: &str) -> impl Iterator<Item = String> + '_ {
    line.match_indices(':').filter_map(|(at, _)| {
        let scheme = line[..at]
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .next()
            .unwrap_or_default();
        if scheme.is_empty() || scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        // `crypto+http:` opens the web too.
        let inner = scheme.rsplit('+').next().unwrap_or_default();
        let web = ["http", "https"]
            .iter()
            .any(|s| inner.eq_ignore_ascii_case(s));
        let rest = &line[at + 1..];
        let rest = match rest.strip_prefix("//") {
            Some(rest) => rest,
            None if web => rest.strip_prefix('/').unwrap_or(rest),
            None => return None,
        };
        Some(host_in(rest).unwrap_or_else(|| "an unknown address".to_owned()))
    })
}

/// The host at the start of what follows a scheme. `None` for anything unusual, where the
/// player could see another host than the one named here.
fn host_in(rest: &str) -> Option<String> {
    let end = rest
        .bytes()
        .take(AUTHORITY_LIMIT)
        .position(|b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let odd = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '"' | '\'' | ',');
    if end > AUTHORITY_LIMIT || rest[..end].contains(odd) {
        return None;
    }
    let host = rest[..end].rsplit('@').next()?;
    Address::parse(&format!("http://{host}")).map(|address| address.host())
}

/// How an address turned out once it answered.
pub enum Fetched {
    /// Sound, video or a stream: the player opens the address itself.
    Media,
    /// A picture or text, downloaded into a folder that is removed with this value.
    File {
        path: PathBuf,
        _folder: tempfile::TempDir,
    },
    /// A page for a browser.
    Page,
    /// Something the Inspector does not show, with its type.
    Other(String),
}

/// Ask an address what it is and download it if it is a picture or text. Blocks; run it on
/// a worker thread after the user agreed to connect.
pub fn fetch(address: &Address, cancel: &AtomicBool) -> Result<Fetched, String> {
    if address.is_media() {
        return Ok(Fetched::Media);
    }
    let host = address.host();
    let mut response = match agent()?.get(address.as_str()).call() {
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
    let name = match shown_as(&mime, &address.ext()) {
        Shown::Media => return Ok(Fetched::Media),
        Shown::Page => return Ok(Fetched::Page),
        Shown::Other => return Ok(Fetched::Other(mime)),
        Shown::File(ext) => file_name(&address.name(), &ext),
    };
    let mut body = response.body_mut().as_reader();
    let mut data = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let n = body
            .read(&mut chunk)
            .map_err(|e| format!("The connection to {host} broke off: {e}"))?;
        if n == 0 {
            break;
        }
        if data.len() + n > DOWNLOAD_LIMIT {
            return Err(format!(
                "Too large to show (over {})",
                crate::query::format_size(DOWNLOAD_LIMIT as u64)
            ));
        }
        data.extend_from_slice(&chunk[..n]);
    }
    let save = || -> std::io::Result<Fetched> {
        let folder = tempfile::Builder::new().prefix("cockpit-web-").tempdir()?;
        let path = folder.path().join(name);
        std::fs::write(&path, data)?;
        Ok(Fetched::File {
            path,
            _folder: folder,
        })
    };
    save().map_err(|e| format!("Could not keep the download: {e}"))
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
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "svg"
                | "ico"
                | "tif"
                | "tiff"
                | "avif"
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
        | "application/dash+xml"
        | "application/ogg" => Shown::Media,
        "image/png" | "image/apng" => Shown::File("png".into()),
        "image/jpeg" => Shown::File("jpg".into()),
        "image/gif" => Shown::File("gif".into()),
        "image/webp" => Shown::File("webp".into()),
        "image/bmp" => Shown::File("bmp".into()),
        "image/svg+xml" => Shown::File("svg".into()),
        "image/avif" => Shown::File("avif".into()),
        "image/tiff" => Shown::File("tiff".into()),
        "image/x-icon" | "image/vnd.microsoft.icon" => Shown::File("ico".into()),
        "text/markdown" | "text/x-markdown" => Shown::File("md".into()),
        "application/json" => Shown::File("json".into()),
        "application/xml" => Shown::File("xml".into()),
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
            "javascript:alert(1)",
            "https://",
            "",
        ] {
            assert_eq!(Address::parse(text), None, "{text}");
        }
        let a = address("  HTTPS://Example.com:8443/live/My%20show.m3u8?key=1 ");
        assert_eq!(a.host(), "example.com:8443");
        assert_eq!(a.name(), "My show.m3u8");
        assert!(a.is_media());
        assert_eq!(address("https://example.com/").name(), "example.com");
        // The password part is not the host, and lookalike letters show.
        assert_eq!(address("https://bank.com@evil.test/x").host(), "evil.test");
        assert_eq!(
            address("https://ex\u{430}mple.com/").host(),
            "xn--exmple-4nf.com"
        );
        assert!(!address("https://example.com/main.ts").is_media());
        assert!(!address("https://example.com/README.md").is_media());
    }

    #[test]
    fn playlists_name_every_place_they_play_from() {
        let hosts = |text: &str| parse_playlist(text).map(|p| p.hosts);
        assert_eq!(
            hosts("#EXTM3U\n#EXTINF:4,\nseg0.ts\n../b/seg1.ts\n"),
            Some(vec![])
        );
        assert_eq!(
            hosts(
                "\u{feff}#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.test/k\",IV=0x1\n\
                 #EXTINF:4,\nhttp://cdn.test:8080/seg0.ts\nHTTP://cdn.test:8080/seg1.ts\n"
            ),
            Some(vec!["keys.test".into(), "cdn.test:8080".into()])
        );
        // Channel logos are never loaded, so they are not worth asking about.
        assert_eq!(
            hosts("#EXTM3U\n#EXTINF:-1 tvg-logo=\"https://logo.test/a.png\",One\nfile:///a.mp3\n"),
            Some(vec![])
        );
        assert_eq!(
            hosts("[playlist]\nNumberOfEntries=1\nFile1=http://radio.test/live\n"),
            Some(vec!["radio.test".into()])
        );
        assert_eq!(hosts("rtsp://cam.test/1"), Some(vec!["cam.test".into()]));
        assert_eq!(hosts("#EXTM3U\n\n# nothing\n"), None);
    }

    #[test]
    fn a_playlist_cannot_hide_where_it_connects() {
        let hosts = |text: &str| parse_playlist(text).unwrap().hosts;
        let unknown = "an unknown address";
        for (line, host) in [
            ("http://bank.test@evil.test/a", "evil.test"),
            ("http://a@b@evil.test/a", "evil.test"),
            ("http:evil.test/a", "evil.test"),
            ("HTTPS:/evil.test/a", "evil.test"),
            ("crypto+http:evil.test/a", "evil.test"),
            ("http://bank.test,@evil.test/a", unknown),
            ("http://bank.test'@evil.test/a", unknown),
            ("http://bank.test\"@evil.test/a", unknown),
            ("http://bank.test\\@evil.test/a", unknown),
            ("http://bank.test @evil.test/a", unknown),
            ("http:///evil.test/a", unknown),
            (
                "#EXT-X-MAP:URI=\"http://bank.test\\\"@evil.test/a\"",
                unknown,
            ),
            ("# note\rhttp://evil.test/a", "evil.test"),
            ("# note\0http://evil.test/a", "evil.test"),
        ] {
            assert_eq!(hosts(line), [host], "{line}");
        }
        let long = format!("http://{}@evil.test/a", "a".repeat(AUTHORITY_LIMIT));
        assert_eq!(hosts(&long), [unknown]);
    }

    #[test]
    fn huge_playlists_are_read_quickly() {
        let many: String = (0..80_000).map(|i| format!("http://h{i}.test\n")).collect();
        let size = PLAYLIST_LIMIT as usize;
        for text in [
            many,
            "a://".repeat(size / 4),
            "http:".repeat(size / 5),
            "http://a.test,".repeat(size / 14),
        ] {
            let started = std::time::Instant::now();
            assert!(parse_playlist(&text).unwrap().hosts.len() <= HOST_LIMIT);
            assert!(started.elapsed() < Duration::from_secs(5));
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
        assert_eq!(shown_as("application/vnd.apple.mpegurl", ""), Shown::Media);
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
            b"ICY 200 OK\r\nicy-name: Radio\r\n\r\nxx".to_vec(),
        ]);
        let get = |path: &str| fetch(&address(&format!("{base}{path}")), &go);
        let Ok(Fetched::File { path, _folder }) = get("/README.md") else {
            panic!("markdown should be downloaded");
        };
        assert_eq!(path.file_name().unwrap(), "README.md");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Hi");
        drop(_folder);
        assert!(!path.exists(), "the download goes away with the view");
        assert!(matches!(get("/page"), Ok(Fetched::Page)));
        assert!(matches!(get("/stream"), Ok(Fetched::Media)));
        assert!(get("/gone").is_err_and(|e| e.contains("nothing at this address")));
        assert!(matches!(get("/radio"), Ok(Fetched::Media)));
        assert_eq!(server.join().unwrap(), 5);
        // A media name goes straight to the player, without a request.
        assert!(matches!(get("/a.m3u8"), Ok(Fetched::Media)));
    }

    #[test]
    fn a_redirect_cannot_leave_the_web() {
        let (base, server) = serve(vec![response(
            "302 Found\r\nLocation: file:///etc/hostname",
            b"",
        )]);
        assert!(fetch(&address(&format!("{base}/x")), &AtomicBool::new(false)).is_err());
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
