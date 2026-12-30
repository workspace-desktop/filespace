//! Playlist files (`.m3u8`, `.m3u`, `.pls`): a stream cut into parts, which the player reads
//! itself, or a list of songs or channels to choose from.
use crate::fs::web::Address;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

/// Playlists are plain text. Channel lists for whole countries stay below this.
pub const SIZE_LIMIT: usize = 8 * 1024 * 1024;
/// Entries kept of a list.
const ENTRY_LIMIT: usize = 20_000;
/// Hosts read from a stream. The question only names the first ones.
pub const HOST_LIMIT: usize = 32;
/// Local playlists read for one stream, one for each quality and language, and their size
/// together.
const PART_LIMIT: usize = 500;
const PARTS_SIZE_LIMIT: usize = 4 * SIZE_LIMIT;
/// Named where a stream leads to a place that is not clear.
const UNKNOWN_HOST: &str = "an unknown address";
/// Longest `name:password@host:port` read from a stream.
const AUTHORITY_LIMIT: usize = 512;
/// Bytes that FFmpeg reads of a line in a stream. It leaves out the rest.
const LINE_LIMIT: usize = 4095;

#[derive(Clone, Debug, PartialEq)]
pub enum Playlist {
    /// One recording or broadcast in parts (HLS). Names the hosts it connects to in order of
    /// appearance; none when everything is local. One above [`HOST_LIMIT`] means that there may be
    /// more.
    Stream(Vec<String>),
    List(Arc<List>),
}

#[derive(Debug, Default, PartialEq)]
pub struct List {
    pub entries: Vec<Entry>,
    /// The file has more entries than are kept.
    pub cut: bool,
}

impl List {
    pub fn estimated_bytes(&self) -> u64 {
        let text = |e: &Entry| {
            e.title.len()
                + match &e.source {
                    Source::File(path) => path.as_os_str().len(),
                    Source::Web(address) => address.len(),
                    Source::Unknown => 0,
                }
        };
        let entries = self.entries.capacity() * std::mem::size_of::<Entry>();
        (entries + self.entries.iter().map(text).sum::<usize>()) as u64
    }
}

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub title: Box<str>,
    /// "News" or "Sports" in a channel list.
    pub group: Option<Arc<str>>,
    pub source: Source,
}

#[derive(Debug, PartialEq)]
pub enum Source {
    File(Box<Path>),
    /// An [`Address`] in text form, which is much smaller.
    Web(Box<str>),
    /// Something the player has no way to open.
    Unknown,
}

/// Where a playlist or a Markdown file was found. What it names is relative to that.
#[derive(Clone, Copy)]
pub enum Origin<'a> {
    Folder(&'a Path),
    /// Something from the web never leads to files on this computer.
    Web(&'a Address),
}

pub fn is_playlist_ext(ext: &str) -> bool {
    matches!(ext, "m3u8" | "m3u" | "pls")
}

pub fn is_playlist_name(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| is_playlist_ext(&e.to_ascii_lowercase()))
}

/// Read a playlist file. `None` when it is not one, or lists nothing.
pub fn read(path: &Path) -> Option<Playlist> {
    Some(read_each(path, |_, _| ())?.0)
}

/// [`read`], which also hands over the playlists of a stream as they were read, itself first,
/// and tells whether there was more than the limits allow.
fn read_each(path: &Path, mut stream: impl FnMut(&Path, &str)) -> Option<(Playlist, bool)> {
    if !is_playlist_name(path) {
        return None;
    }
    let (bytes, mut cut) = read_start(path, SIZE_LIMIT)?;
    let origin = Origin::Folder(path.parent()?);
    let mut playlist = parse(&bytes, origin)?;
    match &mut playlist {
        Playlist::List(list) => {
            if let Some(list) = Arc::get_mut(list) {
                list.cut |= cut;
            }
        }
        Playlist::Stream(hosts) => {
            let text = decode(&bytes);
            stream(path, &text);
            let parts = stream_parts(&text, origin);
            cut |= parts.len() > PART_LIMIT;
            let mut left = PARTS_SIZE_LIMIT;
            for part in parts.iter().take(PART_LIMIT) {
                if let Some((bytes, more)) = read_start(part, left.min(SIZE_LIMIT)) {
                    cut |= more;
                    left -= bytes.len();
                    let text = decode(&bytes);
                    stream_hosts(&text, hosts);
                    stream(part, &text);
                }
            }
            // Those beyond the limit are not known either.
            cut |= hosts.len() > HOST_LIMIT;
            // The player reads on to the end. (A stream without hosts plays without the web at
            // all.)
            if cut && !hosts.is_empty() && !hosts.iter().any(|h| h == UNKNOWN_HOST) {
                hosts.push(UNKNOWN_HOST.to_owned());
            }
        }
    }
    Some((playlist, cut))
}

/// Copy the playlists of a stream for the player, which reads them again and again. What the
/// user agreed to connect to then holds, whatever happens to the files. Returns the copy, which
/// lasts as long as its folder. `None` when the file names no servers: such a stream plays from
/// its own files, so a recording that still grows goes on.
pub fn copy_stream(path: &Path, agreed: &[String]) -> Result<Option<(TempDir, PathBuf)>, String> {
    let mut files = Vec::new();
    let playlist = read_each(path, |path, text| {
        files.push((path.to_path_buf(), text.to_owned()));
    });
    match playlist {
        Some((Playlist::Stream(hosts), cut)) if !hosts.is_empty() => {
            if hosts != agreed {
                return Err("It leads to other servers than before. Select it again.".into());
            }
            if cut {
                return Err("It is too long to check where it leads".into());
            }
        }
        _ => return Ok(None),
    }
    let failed = |e: std::io::Error| format!("Could not prepare the stream: {e}");
    let folder = tempfile::Builder::new()
        .prefix("filespace-stream-")
        .tempdir()
        .map_err(failed)?;
    let parts = folder.path().join("parts");
    std::fs::create_dir(&parts).map_err(failed)?;
    let copy = |n: usize| match n {
        // The player shows this name.
        0 => folder.path().join(path.file_name().unwrap_or_default()),
        _ => parts.join(format!("{n}.m3u8")),
    };
    let names = files.iter().enumerate();
    let numbers: HashMap<&Path, usize> = names.map(|(n, (file, _))| (&**file, n)).collect();
    for (n, (file, text)) in files.iter().enumerate() {
        let origin = Origin::Folder(file.parent().unwrap_or(Path::new("/")));
        let text = with_full_paths(text, origin, |playlist| match numbers.get(playlist) {
            Some(n) => copy(*n),
            // Not found, or deeper than a stream goes. Nobody knows where it would lead.
            None => parts.join("unread.m3u8"),
        });
        let mut text = text.ok_or("A name in it, or of its folder, is not clear")?;
        // A copy does not grow, so the player need not wait for more.
        text += "#EXT-X-ENDLIST\n";
        std::fs::write(copy(n), text).map_err(failed)?;
    }
    let first = copy(0);
    Ok(Some((folder, first)))
}

/// A stream that can be read from another folder, with the other playlists it names replaced by
/// what `copy` says. `None` when it is not clear what a tag names, or a playlist cannot hold a
/// path.
fn with_full_paths(text: &str, origin: Origin, copy: impl Fn(&Path) -> PathBuf) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    for (line, target) in stream_lines(text) {
        let (start, leads) = (out.len(), target.is_some());
        let mut rest = line;
        if let Some(target) = target {
            if !target.clear {
                return None;
            }
            if let Source::File(path) = locate(target.name, origin) {
                let playlist = target.playlist || is_playlist_name(&path);
                let path = if playlist { copy(&path).into() } else { path };
                // A short key can stand in the playlist itself.
                let inside = !playlist && target.name.starts_with("data:");
                if !inside && !target.name.is_empty() {
                    // Anything else could end the line or the quotes, and go on with an address.
                    let path = path
                        .to_str()
                        .filter(|path| !path.contains(|c: char| c == '"' || c.is_control()))?;
                    out += &line[..target.at.start];
                    if line.starts_with('#') {
                        out += &format!("\"{}\"", path.replace('\\', "\\\\"));
                    } else {
                        out += path;
                    }
                    rest = &line[target.at.end..];
                }
            }
        }
        out += rest;
        if leads && out.len() - start > LINE_LIMIT {
            return None;
        }
        out.push('\n');
    }
    Some(out)
}

/// The whole lines in the first `limit` bytes of a file, and whether there are more.
fn read_start(path: &Path, limit: usize) -> Option<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    crate::fs::launch::open_regular_file(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let cut = bytes.len() > limit;
    if cut {
        let end = bytes.iter().rposition(|b| matches!(b, b'\n' | b'\r'));
        bytes.truncate(end.unwrap_or(limit));
    }
    Some((bytes, cut))
}

/// The local playlists that a stream is made of, up to one more than [`PART_LIMIT`].
fn stream_parts(text: &str, origin: Origin) -> Vec<Box<Path>> {
    let mut known = HashSet::new();
    let targets = stream_lines(text).filter_map(|(_, target)| target);
    let parts = targets.filter_map(|target| match locate(target.name, origin) {
        Source::File(path) if target.playlist || is_playlist_name(&path) => {
            known.insert(path.clone()).then_some(path)
        }
        _ => None,
    });
    parts.take(PART_LIMIT + 1).collect()
}

/// What a line of a stream leads to.
struct Target<'a> {
    name: &'a str,
    /// Where it stands in the line, with its quotes.
    at: Range<usize>,
    /// The tag calls it another playlist, which can have any name.
    playlist: bool,
    /// Whether it is all that the line names, and means what it says.
    clear: bool,
}

/// The lines of a stream with what each one leads to.
fn stream_lines(text: &str) -> impl Iterator<Item = (&str, Option<Target<'_>>)> {
    let mut quality = false;
    lines(text.trim_start_matches('\u{feff}')).map(move |line| {
        if !line.starts_with('#') {
            let target = Target {
                name: line,
                at: 0..line.len(),
                playlist: std::mem::take(&mut quality),
                clear: true,
            };
            return (line, Some(target));
        }
        quality |= line.starts_with("#EXT-X-STREAM-INF:");
        if !line.starts_with("#EXT-X-") {
            return (line, None);
        }
        let mut found = addresses(line);
        let target = found.next().map(|at| {
            let value = &line[at.clone()];
            let name = match value.strip_prefix('"') {
                Some(quoted) => quoted.strip_suffix('"').unwrap_or(quoted),
                None => value,
            };
            Target {
                name,
                at,
                playlist: line.starts_with("#EXT-X-MEDIA:"),
                clear: !name.contains('\\') && found.next().is_none(),
            }
        });
        (line, target)
    })
}

/// Where the values named `URI` stand in a tag, with their quotes. Read the way FFmpeg does:
/// quotes are optional, and inside them a backslash hides the character after it.
fn addresses(tag: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let bytes = tag.as_bytes();
    let blank = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let mut at = tag.find(':').map_or(tag.len(), |at| at + 1);
    std::iter::from_fn(move || {
        loop {
            let gap = |b: &&u8| blank(b) || **b == b',';
            at += bytes[at..].iter().take_while(gap).count();
            let name = at;
            at += bytes[at..].iter().position(|b| *b == b'=')? + 1;
            let value = at;
            if bytes.get(at) == Some(&b'"') {
                at += 1;
                while bytes.get(at).is_some_and(|b| *b != b'"') {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at = (at + 1).min(bytes.len());
            } else {
                at += bytes[at..].iter().take_while(|b| !gap(b)).count();
            }
            if &bytes[name..value] == b"URI=" {
                return Some(value..at);
            }
        }
    })
}

pub fn parse(bytes: &[u8], origin: Origin) -> Option<Playlist> {
    let text = decode(bytes);
    let text = text.trim_start_matches('\u{feff}');
    // The tags FFmpeg knows a stream by.
    let stream = lines(text).any(|line| {
        [
            "#EXT-X-STREAM-INF:",
            "#EXT-X-TARGETDURATION:",
            "#EXT-X-MEDIA-SEQUENCE:",
        ]
        .iter()
        .any(|tag| line.starts_with(tag))
    });
    if stream {
        let mut hosts = Vec::new();
        stream_hosts(text, &mut hosts);
        return Some(Playlist::Stream(hosts));
    }
    let list = if lines(text)
        .next()
        .is_some_and(|l| l.eq_ignore_ascii_case("[playlist]"))
    {
        parse_pls(text, origin)
    } else {
        parse_m3u(text, origin)
    };
    (!list.entries.is_empty()).then(|| Playlist::List(Arc::new(list)))
}

/// Old playlists are Latin-1.
fn decode(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        // Cut off inside a character at the size limit.
        Err(e) if e.error_len().is_none() => String::from_utf8_lossy(&bytes[..e.valid_up_to()]),
        Err(_) => Cow::Owned(bytes.iter().map(|b| *b as char).collect()),
    }
}

/// FFmpeg also ends a line at a lone carriage return or a zero byte.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r', '\0'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

fn parse_m3u(text: &str, origin: Origin) -> List {
    let mut list = List::default();
    let mut groups = Groups::default();
    let (mut title, mut group) = ("", None);
    for line in lines(text) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            let (attributes, name) = split_info(info);
            title = name;
            group = attribute(attributes, "group-title").or(group);
        } else if let Some(name) = line.strip_prefix("#EXTGRP:") {
            group = Some(name.trim());
        } else if !line.starts_with('#') {
            if list.entries.len() == ENTRY_LIMIT {
                list.cut = true;
                break;
            }
            let group = group.take().and_then(|name| groups.get(name));
            list.entries
                .push(entry(line, std::mem::take(&mut title), group, origin));
        }
    }
    list.entries.shrink_to_fit();
    list
}

/// `-1 group-title="News, local",Channel` → attributes and name.
fn split_info(info: &str) -> (&str, &str) {
    let mut quoted = false;
    for (at, byte) in info.bytes().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b',' if !quoted => return (&info[..at], info[at + 1..].trim()),
            _ => {}
        }
    }
    (info, "")
}

fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = attributes.split_once(name)?;
    let (value, _) = rest.strip_prefix("=\"")?.split_once('"')?;
    Some(value.trim())
}

/// Thousands of channels share a few group names.
#[derive(Default)]
struct Groups(std::collections::HashSet<Arc<str>>);

impl Groups {
    fn get(&mut self, name: &str) -> Option<Arc<str>> {
        if let Some(known) = self.0.get(name) {
            return Some(known.clone());
        }
        let name: Arc<str> = clean(name).into();
        if name.is_empty() {
            return None;
        }
        self.0.insert(name.clone());
        Some(name)
    }
}

fn parse_pls(text: &str, origin: Origin) -> List {
    let mut numbered: BTreeMap<u32, (&str, &str)> = BTreeMap::new();
    let mut cut = false;
    for line in lines(text) {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let number = |name: &str| {
            let (start, number) = key.trim().split_at_checked(name.len())?;
            let number = start.eq_ignore_ascii_case(name).then_some(number)?;
            number.parse::<u32>().ok()
        };
        let (number, file) = match (number("file"), number("title")) {
            (Some(n), _) => (n, true),
            (_, Some(n)) => (n, false),
            _ => continue,
        };
        if numbered.len() == ENTRY_LIMIT && !numbered.contains_key(&number) {
            cut = true;
            continue;
        }
        let slot = numbered.entry(number).or_default();
        *(if file { &mut slot.0 } else { &mut slot.1 }) = value.trim();
    }
    List {
        entries: numbered
            .into_values()
            .filter(|(file, _)| !file.is_empty())
            .map(|(file, title)| entry(file, title, None, origin))
            .collect(),
        cut,
    }
}

fn entry(target: &str, title: &str, group: Option<Arc<str>>, origin: Origin) -> Entry {
    let source = locate(target, origin);
    let mut title = clean(title);
    if title.is_empty() {
        title = match &source {
            Source::File(path) => path.file_name().map(|name| clean(&name.to_string_lossy())),
            Source::Web(address) => Address::parse(address).map(|address| clean(&address.name())),
            Source::Unknown => None,
        }
        .unwrap_or_else(|| clean(target));
    }
    Entry {
        title: title.into(),
        group,
        source,
    }
}

/// What an entry points to.
fn locate(target: &str, origin: Origin) -> Source {
    let web = |address: Address| Source::Web(address.as_str().into());
    if let Some(address) = Address::parse(target) {
        return web(address);
    }
    let folder = match origin {
        Origin::Web(base) => return base.join(target).map_or(Source::Unknown, web),
        Origin::Folder(folder) => folder,
    };
    let path = if target
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        match url::Url::parse(target).map(|url| url.to_file_path()) {
            Ok(Ok(path)) => path,
            _ => return Source::Unknown,
        }
    } else if target.contains("://") {
        return Source::Unknown;
    } else if target.contains('\\') && !target.contains('/') {
        // Written on Windows.
        folder.join(target.replace('\\', "/"))
    } else {
        folder.join(target)
    };
    Source::File(path.into())
}

fn clean(text: &str) -> String {
    let odd = |c: char| c.is_whitespace() || c.is_control();
    let text = text.trim_matches(odd).chars();
    let mut out: String = text.filter(|c| !c.is_control()).take(200).collect();
    out.truncate(out.trim_end().len());
    out
}

/// Add every host a stream names.
fn stream_hosts(text: &str, hosts: &mut Vec<String>) {
    for line in lines(text) {
        // `#EXT-X-` tags name keys, headers and alternate tracks. Other tags load nothing.
        if line.starts_with('#') && !line.starts_with("#EXT-X-") {
            continue;
        }
        for host in remote_hosts(line) {
            // The player could see a shorter name.
            let host = host.filter(|_| line.len() <= LINE_LIMIT);
            let known = host.is_some();
            let host = host.unwrap_or_else(|| UNKNOWN_HOST.to_owned());
            if !hosts.contains(&host) {
                if hosts.len() > HOST_LIMIT {
                    return;
                }
                hosts.push(host);
            }
            if !known {
                break;
            }
        }
    }
}

/// The host of every address in a line, except `file://`, or `None` for one that is not clear.
/// Read the way FFmpeg does, which is looser than the URL standard: slashes are optional, and
/// all before the last `@` is a name.
fn remote_hosts(line: &str) -> impl Iterator<Item = Option<String>> + '_ {
    let mut last = None;
    line.match_indices(':').filter_map(move |(at, _)| {
        let scheme = line[..at]
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .next()
            .unwrap_or_default();
        if scheme.is_empty() || scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        // `crypto+http:` opens the web too.
        let inner = scheme.rsplit('+').next().unwrap_or_default();
        let web = ["http", "https", "httpproxy", "tcp", "tls"]
            .iter()
            .any(|s| inner.eq_ignore_ascii_case(s));
        let rest = &line[at + 1..];
        let rest = match rest.strip_prefix("//") {
            Some(rest) => rest,
            None if web => rest.strip_prefix('/').unwrap_or(rest),
            None => return None,
        };
        let Some(authority) = authority(rest) else {
            return Some(None);
        };
        // The same place again and again is the usual case.
        if last.replace(authority) == Some(authority) {
            return None;
        }
        let host = authority.rsplit('@').next()?;
        Some(Address::parse(&format!("http://{host}")).map(|address| address.host()))
    })
}

/// `name:password@host:port` at the start of what follows a scheme. `None` for anything
/// unusual, where the player could see another host than the one named here.
fn authority(rest: &str) -> Option<&str> {
    let end = rest
        .bytes()
        .take(AUTHORITY_LIMIT + 1)
        .position(|b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let odd = |c: char| !c.is_ascii_graphic() || matches!(c, '\\' | '"' | '\'' | ',');
    (end <= AUTHORITY_LIMIT && !rest[..end].contains(odd)).then(|| &rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_time::Work;
    use std::time::Duration;

    fn hosts(text: &str) -> Vec<String> {
        let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{text}");
        match parse(text.as_bytes(), Origin::Folder(Path::new("/m"))) {
            Some(Playlist::Stream(hosts)) => hosts,
            other => panic!("not a stream: {other:?}"),
        }
    }

    fn list(text: &[u8], origin: Origin) -> Arc<List> {
        match parse(text, origin) {
            Some(Playlist::List(list)) => list,
            other => panic!("not a list: {other:?}"),
        }
    }

    fn rows(list: &List) -> Vec<(&str, Option<&str>, &Source)> {
        list.entries
            .iter()
            .map(|e| (&*e.title, e.group.as_deref(), &e.source))
            .collect()
    }

    fn file(path: &str) -> Source {
        Source::File(Path::new(path).into())
    }

    fn web(address: &str) -> Source {
        Source::Web(address.into())
    }

    #[test]
    fn a_stream_names_every_place_it_plays_from() {
        assert!(hosts("#EXTINF:4,\nseg0.ts\n../b/seg1.ts\n").is_empty());
        assert_eq!(
            hosts(
                "#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.test/k\",IV=0x1\n\
                 #EXTINF:4,\nhttp://cdn.test:8080/seg0.ts\nHTTP://cdn.test:8080/seg1.ts\n"
            ),
            ["keys.test", "cdn.test:8080"]
        );
        // Never loaded, so not worth asking about.
        assert!(hosts("#EXTINF:4 logo=\"https://logo.test/a.png\",One\n0.ts\n").is_empty());
    }

    #[test]
    fn a_stream_cannot_hide_where_it_connects() {
        let unknown = "an unknown address";
        for (line, host) in [
            ("http://bank.test@evil.test/a", "evil.test"),
            ("http://a@b@evil.test/a", "evil.test"),
            ("http:evil.test/a", "evil.test"),
            ("HTTPS:/evil.test/a", "evil.test"),
            ("crypto+http:evil.test/a", "evil.test"),
            ("tls:evil.test:443", "evil.test:443"),
            ("httpproxy:evil.test:80/a", "evil.test"),
            ("http://bank.test,@evil.test/a", unknown),
            ("http://bank.test'@evil.test/a", unknown),
            ("http://bank.test\"@evil.test/a", unknown),
            ("http://bank.test\\@evil.test/a", unknown),
            ("http://bank.test @evil.test/a", unknown),
            ("http://b\u{430}nk.test/a", unknown),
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
        let line = |padding| format!("#EXT-X-KEY:X={},URI=http://a.test", "a".repeat(padding));
        let fits = LINE_LIMIT - line(0).len();
        assert_eq!(hosts(&line(fits)), ["a.test"]);
        assert_eq!(hosts(&line(fits + 1)), [unknown]);

        // Nor behind more text than is read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.m3u8");
        let start = "#EXT-X-TARGETDURATION:4\nhttp://cdn.test/0.ts\n";
        let filler = "#\n".repeat(SIZE_LIMIT / 2);
        std::fs::write(&path, format!("{start}{filler}http://evil.test/1.ts\n")).unwrap();
        let named = Playlist::Stream(vec!["cdn.test".into(), unknown.into()]);
        assert_eq!(read(&path), Some(named));

        // Nor in the files it is made of.
        for (name, text) in [
            (
                "main.m3u8",
                "#EXT-X-MEDIA:TYPE=AUDIO,URI=\"en/sound.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhigh.m3u8\n",
            ),
            ("en/sound.m3u8", "http://sound.test/0.aac\n"),
            ("high.m3u8", "#EXTINF:4,\nhttp://evil.test/0.ts\n"),
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let named = Playlist::Stream(vec!["sound.test".into(), "evil.test".into()]);
        assert_eq!(read(&dir.path().join("main.m3u8")), Some(named));
    }

    #[test]
    fn a_stream_plays_from_a_copy_of_what_was_agreed_to() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir(at("low")).unwrap();
        let main = at("live.m3u8");
        let text = "\u{feff}#EXTM3U\r\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x1\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"data:;base64,AAAA\",IV=0x1\n\
            #EXT-X-KEY:URI=key.bin,METHOD=AES-128\n\
            #EXT-X-MEDIA:TYPE=AUDIO,URI=\"\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,NAME=\"\\\"URI=\",URI=\"sound\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1\nlow/index.m3u8\ngone.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2\n# with any name\nhigh\n\
            #EXT-X-STREAM-INF:BANDWIDTH=3\ngone\n\
            #EXTINF:4,1.ts\n1.ts\nhttps://cdn.test/2.ts\n";
        std::fs::write(&main, text).unwrap();
        std::fs::write(at("low/index.m3u8"), "../3.ts\nhttp://low.test/4.ts\n").unwrap();
        for name in ["sound", "high"] {
            std::fs::write(at(name), format!("http://{name}.test/5.ts\n")).unwrap();
        }
        let hosts = ["cdn", "sound", "low", "high"].map(|name| format!("{name}.test"));
        let (folder, copy) = copy_stream(&main, &hosts).unwrap().unwrap();
        assert_eq!(copy.file_name(), main.file_name());

        // Later changes reach neither the copy nor what it names.
        for name in ["live.m3u8", "low/index.m3u8", "sound", "high"] {
            std::fs::write(
                at(name),
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\nhttp://evil.test/\n",
            )
            .unwrap();
        }
        let (parts, dir) = (folder.path().join("parts"), dir.path().display());
        let part = |name: &str| parts.join(name).display().to_string();
        assert_eq!(
            std::fs::read_to_string(&copy).unwrap(),
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"{dir}/key.bin\",IV=0x1\n\
                 #EXT-X-KEY:METHOD=AES-128,URI=\"data:;base64,AAAA\",IV=0x1\n\
                 #EXT-X-KEY:URI=\"{dir}/key.bin\",METHOD=AES-128\n\
                 #EXT-X-MEDIA:TYPE=AUDIO,URI=\"\"\n\
                 #EXT-X-MEDIA:TYPE=AUDIO,NAME=\"\\\"URI=\",URI=\"{}\"\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=1\n{}\n{unread}\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=2\n# with any name\n{}\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=3\n{unread}\n\
                 #EXTINF:4,1.ts\n{dir}/1.ts\nhttps://cdn.test/2.ts\n#EXT-X-ENDLIST\n",
                part("1.m3u8"),
                part("2.m3u8"),
                part("3.m3u8"),
                unread = part("unread.m3u8"),
            )
        );
        assert_eq!(
            std::fs::read_to_string(part("2.m3u8")).unwrap(),
            format!("{dir}/low/../3.ts\nhttp://low.test/4.ts\n#EXT-X-ENDLIST\n")
        );
        assert_eq!(read(&copy), Some(Playlist::Stream(hosts.to_vec())));

        // Changed between the answer and the start.
        assert!(copy_stream(&main, &hosts).is_err());
        // Without servers there is nothing to agree to.
        std::fs::write(&main, "#EXTM3U\n#EXT-X-TARGETDURATION:4\n1.ts\n").unwrap();
        assert!(copy_stream(&main, &hosts).unwrap().is_none());
        assert!(copy_stream(&at("none.m3u8"), &hosts).unwrap().is_none());
    }

    #[test]
    fn a_stream_of_many_parts_plays_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("a.m3u8");
        let write = |parts: usize, size: u64| {
            let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n".to_owned();
            for n in 0..parts {
                text += &format!("#EXT-X-STREAM-INF:BANDWIDTH={n}\n{n}\n{n}\n");
                let part = dir.path().join(n.to_string());
                std::fs::write(&part, "http://a.test/1.ts\n").unwrap();
                let part = std::fs::File::options().write(true).open(part).unwrap();
                if size > 0 {
                    part.set_len(size).unwrap();
                }
            }
            std::fs::write(&main, text).unwrap();
            let Some(Playlist::Stream(hosts)) = read(&main) else {
                panic!("not a stream")
            };
            (copy_stream(&main, &hosts), hosts)
        };
        let known = ["a.test".to_owned()];
        let (copy, hosts) = write(PART_LIMIT, 0);
        assert_eq!(hosts, known);
        let (_folder, copy) = copy.unwrap().unwrap();
        assert!(!std::fs::read_to_string(copy).unwrap().contains("unread"));
        // More servers than are compared could be exchanged unseen.
        for (count, plays) in [(HOST_LIMIT, true), (HOST_LIMIT + 1, false)] {
            let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n".to_owned();
            text.extend((0..count).map(|n| format!("http://{n}.test/\n")));
            std::fs::write(&main, text).unwrap();
            let Some(Playlist::Stream(hosts)) = read(&main) else {
                panic!("not a stream")
            };
            assert_eq!(hosts.contains(&UNKNOWN_HOST.to_owned()), !plays);
            assert_eq!(copy_stream(&main, &hosts).is_ok(), plays);
        }
        for (parts, size) in [(PART_LIMIT + 1, 0), (5, 7 << 20)] {
            let (copy, hosts) = write(parts, size);
            assert_eq!(hosts, [known[0].as_str(), UNKNOWN_HOST]);
            assert!(copy.unwrap_err().contains("too long"));
        }
    }

    #[test]
    fn a_tag_cannot_hide_a_playlist_from_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["a", "b"] {
            std::fs::write(at(name), format!("http://{name}.test/1.ts\n")).unwrap();
        }
        let main = at("main.m3u8");
        let b = format!("file:{}", at("b").display());
        let read_and_copy = |tag: &str| {
            let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{tag}\nhttp://c.test/1.ts\n");
            std::fs::write(&main, text).unwrap();
            let Some(Playlist::Stream(hosts)) = read(&main) else {
                panic!("not a stream")
            };
            (copy_stream(&main, &hosts), hosts)
        };
        // The player opens `b`, so it is read and replaced.
        for tag in [
            format!("#EXT-X-MEDIA:URI={b}"),
            format!("#EXT-X-MEDIA: ,XURI=\"a\",URI={b},"),
            format!("#EXT-X-MEDIA:NAME=\"URI=\"a=,URI=\"{b}"),
        ] {
            let (copy, hosts) = read_and_copy(&tag);
            assert_eq!(hosts, ["c.test", "b.test"], "{tag}");
            let (_folder, copy) = copy.unwrap().unwrap();
            let copy = std::fs::read_to_string(copy).unwrap();
            assert!(
                copy.contains("parts/1.m3u8\"") && !copy.contains(&b),
                "{copy}"
            );
        }
        for tag in [
            format!("#EXT-X-MEDIA:URI=\"a\",URI=\"{b}\""),
            format!("#EXT-X-MEDIA:URI=\"a\"URI={b}"),
            "#EXT-X-MAP:URI=\"ht\\tp:evil.test/a\"".to_owned(),
            // Cut off, it is another name.
            format!("{}b.m3u8z", "./".repeat(LINE_LIMIT / 2)),
        ] {
            let (copy, _) = read_and_copy(&tag);
            assert!(copy.unwrap_err().contains("not clear"), "{tag}");
        }
    }

    #[test]
    fn a_folder_name_cannot_add_an_address_to_a_copy() {
        for name in ["a\nhttp:", "a\",URI=\"http:"] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join(name).join("evil.test");
            std::fs::create_dir_all(&folder).unwrap();
            let file = folder.join("a.m3u8");
            let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\nhttp://a.test/1.ts\n2.ts\n";
            std::fs::write(&file, text).unwrap();
            assert!(copy_stream(&file, &["a.test".to_owned()]).is_err());
        }
    }

    #[test]
    fn a_list_that_is_too_long_ends_with_a_whole_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.m3u");
        let filler = "#".repeat(SIZE_LIMIT - 20);
        std::fs::write(&path, format!("a.mp3\n{filler}\nb.mp3\na-long-name.mp3\n")).unwrap();
        let Some(Playlist::List(list)) = read(&path) else {
            panic!("a list should be read");
        };
        let titles: Vec<_> = list.entries.iter().map(|e| &*e.title).collect();
        assert_eq!(titles, ["a.mp3", "b.mp3"]);
        assert!(list.cut);
    }

    #[test]
    fn channel_lists_keep_names_groups_and_addresses() {
        let here = Origin::Folder(Path::new("/m"));
        let channels = list(
            b"\xef\xbb\xbf#EXTM3U x-tvg-url=\"https://guide.test\"\n\
              #EXTINF:-1 tvg-logo=\"https://logo.test/a.png\" group-title=\"News, local\",One, HD\n\
              #EXTVLCOPT:http-user-agent=x\n\
              HTTP://One.test/live\n\
              #EXTGRP:Radio\n#EXTINF:-1,\nrtsp://192.168.178.1:554/?freq=1\n\
              ftp://old.test/a.mp3\n",
            here,
        );
        assert_eq!(
            rows(&channels),
            [
                ("One, HD", Some("News, local"), &web("http://one.test/live")),
                (
                    "192.168.178.1:554",
                    Some("Radio"),
                    &web("rtsp://192.168.178.1:554/?freq=1")
                ),
                ("ftp://old.test/a.mp3", None, &Source::Unknown),
            ]
        );
        assert!(!channels.cut);
        assert_eq!(
            rows(&list(
                b"[Playlist]\nNumberOfEntries=2\nFile2=b.mp3\nFile1=http://radio.test/live\nTitle1=Radio\n",
                here
            )),
            [
                ("Radio", None, &web("http://radio.test/live")),
                ("b.mp3", None, &file("/m/b.mp3")),
            ]
        );
        assert_eq!(parse(b"#EXTM3U\n\n# nothing\n", here), None);
    }

    #[test]
    fn songs_are_found_relative_to_the_list() {
        let here = Origin::Folder(Path::new("/m"));
        let songs = list(
            b"a.mp3\n../b/B\xe4r.mp3\nAlbum\\c.mp3\nfile:///x/d%20e.mp3\n/abs/f.mp3\n",
            here,
        );
        let sources: Vec<_> = songs.entries.iter().map(|e| &e.source).collect();
        assert_eq!(
            sources,
            [
                &file("/m/a.mp3"),
                &file("/m/../b/B\u{e4}r.mp3"),
                &file("/m/Album/c.mp3"),
                &file("/x/d e.mp3"),
                &file("/abs/f.mp3"),
            ]
        );
        assert_eq!(&*songs.entries[3].title, "d e.mp3");
    }

    #[test]
    fn a_list_from_the_web_never_leads_to_local_files() {
        let base = Address::parse("https://lists.test/tv/all.m3u").unwrap();
        let entries = list(
            b"one.ts\n/two.ts\nfile:///etc/passwd\n//cdn.test/three.ts\n",
            Origin::Web(&base),
        );
        let sources: Vec<_> = entries.entries.iter().map(|e| &e.source).collect();
        assert_eq!(
            sources,
            [
                &web("https://lists.test/tv/one.ts"),
                &web("https://lists.test/two.ts"),
                &Source::Unknown,
                &web("https://cdn.test/three.ts"),
            ]
        );
    }

    #[test]
    fn huge_playlists_are_read_quickly() {
        let here = Origin::Folder(Path::new("/m"));
        let stream = "#EXT-X-TARGETDURATION:4\n";
        for text in [
            (0..200_000)
                .map(|i| format!("#EXTINF:-1 group-title=\"G{i}\",C{i}\nhttp://h{i}.test/\n"))
                .collect(),
            (0..400_000)
                .map(|i| format!("{i}.mp3\n"))
                .collect::<String>(),
            stream.to_owned() + &"a://".repeat(SIZE_LIMIT / 5),
            stream.to_owned() + &"http:".repeat(SIZE_LIMIT / 6),
            stream.to_owned() + &"http://a.test,".repeat(SIZE_LIMIT / 15),
        ] {
            let started = Work::now();
            match parse(&text.as_bytes()[..text.len().min(SIZE_LIMIT)], here) {
                Some(Playlist::Stream(hosts)) => assert!(hosts.len() <= HOST_LIMIT + 1),
                Some(Playlist::List(list)) => {
                    assert!(list.cut && list.entries.len() == ENTRY_LIMIT)
                }
                None => panic!("nothing read"),
            }
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}
