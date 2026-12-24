//! Formatted Markdown in the Inspector, with its pictures.
//!
//! The viewer never sees where a picture is: every one is renamed to `cockpit-picture://N`
//! first, which only the [`Loader`] here knows. So nothing in a file can make the viewer open
//! a file or connect to the web by itself.
use crate::commands::Action;
use crate::fs::playlist::Origin;
use crate::fs::web::{Address, Client, Fetched, Stop, decode_name};
use crate::ui::Shared;
use crate::ui::assets::{Asset, AssetCache, natural_size};
use egui::load::{LoadError, SizedTexture, TexturePoll};
use egui::{TextureHandle, Vec2, vec2};
use egui_phosphor::regular as ph;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Larger files are shown as source: laying one out needs its whole text.
pub const LIMIT: usize = 256 * 1024;
/// Levels of indentation of all list items in a file, and the ends of lists in other lists. With
/// more, a file is shown as source, too: the viewer lays out spaces for each level, and compares
/// each of these ends with all those before.
const INDENTATION_LIMIT: usize = 100_000;
const LIST_ENDS_LIMIT: usize = 20_000;
/// Pictures shown of one file.
const PICTURE_LIMIT: usize = 500;
/// Servers that may lead from one to the next for one picture.
const MOVE_LIMIT: u8 = 3;
/// Bytes downloaded for one picture, and for one file.
const DOWNLOAD_LIMIT: usize = 16 * 1024 * 1024;
const TOTAL_LIMIT: usize = 128 * 1024 * 1024;
const WORKERS: usize = 4;
const SCHEME: &str = "cockpit-picture://";

pub fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// A Markdown file on show.
pub struct Document {
    /// What the viewer lays out, if that is not the file itself.
    text: Option<String>,
    pictures: Vec<Picture>,
    web: OnTheWeb,
    loader: Arc<Loader>,
    cache: egui_commonmark::CommonMarkCache,
    found: Option<(Sender<Found>, Receiver<Found>)>,
    /// Ends the work on pictures when the file is left.
    stop: Stop,
    /// Bytes that may still be downloaded.
    left: Arc<AtomicUsize>,
    /// The size laid out last. A new one makes the viewer lay out the whole file once.
    laid_out: Option<Vec2>,
}

impl Drop for Document {
    fn drop(&mut self) {
        self.stop.stop();
        self.loader.reset(0);
    }
}

/// The pictures that are on the web, counted when their state changes.
#[derive(Default)]
pub struct OnTheWeb {
    /// How many pictures wait for [`Document::load_from`], and the hosts they are on.
    pub waiting: usize,
    pub hosts: Vec<String>,
    /// The hosts that something was loaded from.
    pub connected: Vec<String>,
}

struct Picture {
    source: Source,
    /// The size its HTML tag asks for.
    wish: [Option<f32>; 2],
    state: State,
    /// How often its server led to another one.
    moves: u8,
}

#[derive(Clone, Debug, PartialEq)]
enum Source {
    File(PathBuf),
    Web(Address),
}

enum State {
    /// On the web, and not asked for yet. Shown as its description.
    Waiting,
    Loading,
    Ready(File),
    Failed,
}

struct File {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: [u32; 2],
    /// Removed with the document.
    _folder: Option<tempfile::TempDir>,
}

/// The number of a picture, and what became of it.
type Found = (usize, Outcome);

enum Outcome {
    File(File),
    /// It is on another server, which was not contacted.
    Moved(Address),
    Failed,
}

impl Document {
    pub fn new(ctx: &egui::Context, loader: &Arc<Loader>, text: &str, origin: Origin) -> Self {
        let mut document = Self {
            text: None,
            pictures: Vec::new(),
            web: Default::default(),
            loader: loader.clone(),
            cache: Default::default(),
            found: None,
            stop: Default::default(),
            left: Arc::new(AtomicUsize::new(TOTAL_LIMIT)),
            laid_out: None,
        };
        let pictures = &mut document.pictures;
        let shown = rewrite(text, |image| {
            if pictures.len() == PICTURE_LIMIT {
                return None;
            }
            let source = locate(&image.target, origin)?;
            let file = matches!(source, Source::File(_));
            pictures.push(Picture {
                source,
                wish: image.wish,
                state: State::Waiting,
                moves: 0,
            });
            file.then_some(pictures.len() - 1)
        });
        document.text = (shown != text).then_some(shown);
        loader.reset(document.pictures.len());
        document.load(ctx, |source| matches!(source, Source::File(_)));
        document.count();
        document
    }

    pub fn web(&self) -> &OnTheWeb {
        &self.web
    }

    fn count(&mut self) {
        self.web = OnTheWeb::default();
        let add = |hosts: &mut Vec<String>, host: &String| {
            if !hosts.contains(host) {
                hosts.push(host.clone());
            }
        };
        for picture in &self.pictures {
            let Source::Web(address) = &picture.source else {
                continue;
            };
            let host = address.host();
            match picture.state {
                State::Waiting => {
                    self.web.waiting += 1;
                    add(&mut self.web.hosts, &host);
                }
                _ => add(&mut self.web.connected, &host),
            }
        }
    }

    /// Get the pictures from the web, once the user agreed to connect to `hosts`.
    pub fn load_from(&mut self, ctx: &egui::Context, text: &str, origin: Origin, hosts: &[String]) {
        let allowed = |s: &Source| matches!(s, Source::Web(a) if hosts.contains(&a.host()));
        if self.load(ctx, allowed) {
            self.count();
            self.prepare(text, origin);
        }
    }

    /// Stop loading pictures from the web. What has arrived stays.
    pub fn disconnect(&mut self, ctx: &egui::Context, text: &str, origin: Origin) {
        let loading = |p: &Picture| matches!(p.state, State::Loading);
        let web = |p: &Picture| matches!(p.source, Source::Web(_));
        if !self.pictures.iter().any(|p| web(p) && loading(p)) {
            return;
        }
        self.stop.stop();
        self.stop = Default::default();
        self.found = None;
        for picture in self.pictures.iter_mut().filter(|p| loading(p)) {
            picture.state = State::Waiting;
        }
        self.load(ctx, |source| matches!(source, Source::File(_)));
        self.count();
        self.prepare(text, origin);
    }

    /// Find the size of the wanted pictures that wait, downloading them if needed.
    fn load(&mut self, ctx: &egui::Context, wanted: impl Fn(&Source) -> bool) -> bool {
        let mut jobs = VecDeque::new();
        for (n, picture) in self.pictures.iter_mut().enumerate() {
            if matches!(picture.state, State::Waiting) && wanted(&picture.source) {
                picture.state = State::Loading;
                jobs.push_back((n, picture.source.clone()));
            }
        }
        if jobs.is_empty() {
            return false;
        }
        let web = jobs.iter().any(|(_, s)| matches!(s, Source::Web(_)));
        let workers = if web { jobs.len().min(WORKERS) } else { 1 };
        let jobs = Arc::new(Mutex::new(jobs));
        // Reading the system's certificates takes a while: once is enough.
        let client = Arc::new(OnceLock::new());
        let (out, _) = self.found.get_or_insert_with(channel);
        for _ in 0..workers {
            let (jobs, out, ctx) = (jobs.clone(), out.clone(), ctx.clone());
            let (stop, left, client) = (self.stop.clone(), self.left.clone(), client.clone());
            // Without a thread the pictures stay empty, which is no worse than a slow one.
            let _ = std::thread::Builder::new()
                .name("markdown-pictures".into())
                .spawn(move || {
                    loop {
                        let job = jobs.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                        let Some((n, source)) = job else { return };
                        if stop.stopped() {
                            return;
                        }
                        let outcome = get(source, &client, &stop, &left);
                        let _ = out.send((n, outcome.unwrap_or(Outcome::Failed)));
                        crate::ui::wake::request(&ctx);
                    }
                });
        }
        true
    }

    /// Write the text the viewer gets, with a description for each picture it cannot show.
    fn prepare(&mut self, text: &str, origin: Origin) {
        let mut next = 0;
        let shown = rewrite(text, |image| {
            // The same order and filter as in `new`.
            if next == self.pictures.len() || locate(&image.target, origin).is_none() {
                return None;
            }
            next += 1;
            match self.pictures[next - 1].state {
                State::Loading | State::Ready(_) => Some(next - 1),
                State::Waiting | State::Failed => None,
            }
        });
        self.text = (shown != text).then_some(shown);
        self.cache = Default::default();
        self.laid_out = None;
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        sh: &mut Shared,
        id: (&Path, u64),
        text: &str,
        origin: Origin,
    ) {
        self.take_found(text, origin);
        let before = ui.output(|o| o.commands.len());
        egui::Frame::NONE.inner_margin(12.0).show(ui, |ui| {
            // The viewer lays out only what is in view, except in the first frame and in the
            // one after its size changed.
            let size = ui.available_size();
            let all = self.laid_out.is_none();
            let changed = self.laid_out.replace(size).is_some_and(|last| last != size);
            egui_commonmark::CommonMarkViewer::new().show_scrollable(
                id,
                ui,
                &mut self.cache,
                self.text.as_deref().unwrap_or(text),
            );
            self.fill(ui, sh, all);
            if changed {
                self.laid_out = None;
            }
        });
        // Links go to the browser. Anything but a web address (a file, a script) stays put.
        let mut links = Vec::new();
        ui.output_mut(|o| {
            for command in o.commands.split_off(before) {
                match command {
                    egui::OutputCommand::OpenUrl(open) => links.extend(link(&open.url, origin)),
                    other => o.commands.push(other),
                }
            }
        });
        for address in links {
            sh.act(Action::OpenInBrowser(address));
        }
    }

    fn take_found(&mut self, text: &str, origin: Origin) {
        let Some((_, found)) = &self.found else {
            return;
        };
        let (mut sized, mut rewrite) = (false, false);
        while let Ok((n, outcome)) = found.try_recv() {
            let picture = &mut self.pictures[n];
            picture.state = match outcome {
                Outcome::File(file) => {
                    self.loader.resize(n, picture.shown_size(file.size));
                    sized = true;
                    State::Ready(file)
                }
                Outcome::Moved(to) if picture.moves < MOVE_LIMIT => {
                    picture.moves += 1;
                    picture.source = Source::Web(to);
                    rewrite = true;
                    State::Waiting
                }
                Outcome::Moved(_) | Outcome::Failed => {
                    rewrite = true;
                    State::Failed
                }
            };
        }
        if rewrite {
            self.count();
            self.prepare(text, origin);
        } else if sized {
            self.cache.clear_scrollable();
            self.laid_out = None;
        }
    }

    /// Hand over the pictures that were drawn, and drop those that were not. After a layout of
    /// the whole file (`all`), which draws every picture, wait for a frame that tells.
    fn fill(&mut self, ui: &egui::Ui, sh: &mut Shared, all: bool) {
        let mut slots = self.loader.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut failed = false;
        for (slot, picture) in slots.iter_mut().zip(&mut self.pictures) {
            let drawn = std::mem::take(&mut slot.drawn);
            if all {
                continue;
            }
            let State::Ready(file) = &picture.state else {
                continue;
            };
            if !drawn {
                slot.texture = None;
                continue;
            }
            let shown = slot.size.map_or(ui.available_width(), |size| {
                size.max_elem()
                    .min(size.max_elem() * ui.available_width() / size.x.max(1.0))
            });
            let px = (shown * ui.pixels_per_point()).ceil() as u32;
            match sh.assets.image(&file.path, file.modified, px) {
                Asset::Ready { tex, .. } => {
                    if slot.texture.as_ref().map(|t| t.id()) != Some(tex.id()) {
                        ui.ctx().request_repaint();
                    }
                    slot.texture = Some(tex);
                }
                Asset::Loading => {}
                Asset::None | Asset::Failed(_) => {
                    picture.state = State::Failed;
                    failed = true;
                }
            }
        }
        drop(slots);
        if all || failed {
            ui.ctx().request_repaint();
        }
        if failed && let Some((out, _)) = &self.found {
            // Goes through `take_found`, which has the text to write it again.
            for (n, picture) in self.pictures.iter().enumerate() {
                if matches!(picture.state, State::Failed) {
                    let _ = out.send((n, Outcome::Failed));
                }
            }
        }
    }
}

impl Picture {
    fn shown_size(&self, [w, h]: [u32; 2]) -> Vec2 {
        let natural = vec2(w.max(1) as f32, h.max(1) as f32);
        match self.wish {
            [Some(w), Some(h)] => vec2(w, h),
            [Some(w), None] => natural * (w / natural.x),
            [None, Some(h)] => natural * (h / natural.y),
            [None, None] => natural,
        }
    }
}

fn get(
    source: Source,
    client: &OnceLock<Option<Client>>,
    stop: &Stop,
    left: &AtomicUsize,
) -> Option<Outcome> {
    let (path, folder) = match source {
        Source::File(path) => (path, None),
        Source::Web(address) => {
            let client = client
                .get_or_init(|| Client::new(stop.clone()).ok())
                .as_ref()?;
            match client.fetch(&address, DOWNLOAD_LIMIT, left).ok()? {
                Fetched::File { path, folder, .. } => (path, Some(folder)),
                Fetched::Moved(to) => return Some(Outcome::Moved(to)),
                _ => return None,
            }
        }
    };
    Some(Outcome::File(File {
        size: natural_size(&path, || stop.stopped())?,
        modified: std::fs::metadata(&path).ok()?.modified().ok(),
        path,
        _folder: folder,
    }))
}

/// Where a link leads, if that is on the web.
fn link(target: &str, origin: Origin) -> Option<Address> {
    Address::parse(target).or_else(|| match origin {
        Origin::Web(base) => base.join(target),
        Origin::Folder(_) => None,
    })
}

/// Where a picture is, if Cockpit can show it.
fn locate(target: &str, origin: Origin) -> Option<Source> {
    if let Some(address) = Address::parse(target) {
        return address.is_page().then_some(Source::Web(address));
    }
    let folder = match origin {
        Origin::Web(base) => {
            let address = base.join(target)?;
            return address.is_page().then_some(Source::Web(address));
        }
        Origin::Folder(folder) => folder,
    };
    let path = if let Ok(url) = url::Url::parse(target) {
        url.to_file_path().ok()?
    } else {
        // `picture.png?raw=true` is common in files written for a website.
        let name = target.split(['?', '#']).next().unwrap_or_default();
        folder.join(decode_name(name))
    };
    AssetCache::is_image(&path).then_some(Source::File(path))
}

// ------------------------------------------------------------------------------- textures

/// Gives the viewer the pictures of the document on show.
#[derive(Default)]
pub struct Loader {
    slots: Mutex<Vec<Slot>>,
}

#[derive(Clone, Default)]
struct Slot {
    size: Option<Vec2>,
    texture: Option<TextureHandle>,
    drawn: bool,
}

impl Loader {
    pub fn install(ctx: &egui::Context) -> Arc<Self> {
        let loader = Arc::new(Self::default());
        ctx.add_texture_loader(loader.clone());
        loader
    }

    fn reset(&self, pictures: usize) {
        *self.slots.lock().unwrap_or_else(|e| e.into_inner()) = vec![Slot::default(); pictures];
    }

    fn resize(&self, n: usize, size: Vec2) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(n) {
            slot.size = Some(size);
        }
    }
}

impl egui::load::TextureLoader for Loader {
    fn id(&self) -> &str {
        concat!(module_path!(), "::Loader")
    }

    fn load(
        &self,
        _: &egui::Context,
        uri: &str,
        _: egui::TextureOptions,
        _: egui::SizeHint,
    ) -> egui::load::TextureLoadResult {
        let n = uri.strip_prefix(SCHEME).and_then(|n| n.parse().ok());
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = n
            .and_then(|n: usize| slots.get_mut(n))
            .ok_or(LoadError::NotSupported)?;
        slot.drawn = true;
        Ok(match (&slot.texture, slot.size) {
            (Some(texture), Some(size)) => TexturePoll::Ready {
                texture: SizedTexture::new(texture.id(), size),
            },
            (_, size) => TexturePoll::Pending { size },
        })
    }

    fn forget(&self, _: &str) {}

    fn forget_all(&self) {}

    fn byte_size(&self) -> usize {
        // Counted by the asset cache, which owns the textures.
        0
    }
}

// ----------------------------------------------------------------------------------- text

/// What the Markdown viewer understands. Reading a file any other way could miss a picture
/// that the viewer then sees.
const SYNTAX: pulldown_cmark::Options = pulldown_cmark::Options::ENABLE_TABLES
    .union(pulldown_cmark::Options::ENABLE_TASKLISTS)
    .union(pulldown_cmark::Options::ENABLE_STRIKETHROUGH)
    .union(pulldown_cmark::Options::ENABLE_FOOTNOTES)
    .union(pulldown_cmark::Options::ENABLE_DEFINITION_LIST);

/// A picture as the file names it.
#[derive(Default)]
struct Image {
    target: String,
    description: String,
    wish: [Option<f32>; 2],
}

/// The text to lay out. `number` says which picture to show in a place; without a number it
/// becomes its description. HTML tags go, keeping what is between them.
fn rewrite(text: &str, mut number: impl FnMut(&Image) -> Option<usize>) -> String {
    let mut shown = replace_pictures(text, &mut |image| {
        let number = number(image);
        image.markdown(number)
    });
    // Taking a tag out can join what is around it into a new picture.
    for _ in 0..3 {
        if !has_other_pictures(&shown) {
            break;
        }
        shown = replace_pictures(&shown, &mut |image| {
            let number = image.target.strip_prefix(SCHEME);
            let number = number.and_then(|n| n.parse().ok());
            image.markdown(number)
        });
    }
    if !has_other_pictures(&shown) && !is_too_nested(&shown) {
        return shown;
    }
    // Built to get around this: show the source, as a code block.
    text.replace('\r', "\n")
        .lines()
        .map(|line| format!("    {line}\n"))
        .collect()
}

/// Whether the viewer would see a picture that is not one of ours.
fn has_other_pictures(text: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new_ext(text, SYNTAX).any(|event| {
        matches!(event, Event::Start(Tag::Image { dest_url, .. })
            if dest_url.strip_prefix(SCHEME).is_none_or(|n| n.parse::<usize>().is_err()))
    })
}

/// Whether the lists in lists would keep the viewer busy for long.
fn is_too_nested(text: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let (mut depth, mut in_item) = (0, false);
    let (mut indentation, mut ends) = (0, 0);
    Parser::new_ext(text, SYNTAX).any(|event| {
        match event {
            Event::Start(Tag::List(_)) => {
                depth += 1;
                in_item = false;
            }
            Event::Start(Tag::Item) => {
                in_item = true;
                indentation += depth - 1;
            }
            Event::End(end) => {
                // (the viewer draws an item in one go, up to a list in it)
                ends += usize::from(depth > 0 && !in_item);
                match end {
                    TagEnd::List(_) => depth -= 1,
                    TagEnd::Item => in_item = false,
                    _ => {}
                }
            }
            _ => {}
        }
        indentation > INDENTATION_LIMIT || ends > LIST_ENDS_LIMIT
    })
}

impl Image {
    fn markdown(&self, number: Option<usize>) -> String {
        let mut out = String::new();
        for c in self.description.trim().chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(if c.is_control() { ' ' } else { c });
        }
        match number {
            Some(n) => format!("![{out}]({SCHEME}{n})"),
            None if out.is_empty() => format!("{} picture", ph::IMAGE),
            None => format!("{} {out}", ph::IMAGE),
        }
    }

    /// From an `<img>` tag.
    fn from_tag(tag: &str) -> Option<Self> {
        let (name, rest) = tag.split_at_checked(4)?;
        if !name.eq_ignore_ascii_case("<img") || rest.starts_with(char::is_alphanumeric) {
            return None;
        }
        let mut image = Self::default();
        for (name, value) in attributes(rest) {
            let number = || {
                let value = value.trim().trim_end_matches("px").parse::<f32>().ok();
                value.filter(|v| (1.0..=10_000.0).contains(v))
            };
            match name.to_ascii_lowercase().as_str() {
                "src" => image.target = value.trim().replace("&amp;", "&"),
                "alt" => image.description = value.to_owned(),
                "width" => image.wish[0] = number(),
                "height" => image.wish[1] = number(),
                _ => {}
            }
        }
        Some(image)
    }
}

/// `name="value"` pairs of an HTML tag.
fn attributes(mut rest: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let (name, after) = rest.split_once('=')?;
        let name = name.rsplit(char::is_whitespace).next()?;
        let after = after.trim_start();
        let (value, left) = match after.chars().next()? {
            quote @ ('"' | '\'') => after[1..].split_once(quote)?,
            _ => {
                let end = after.find(|c: char| c.is_whitespace() || c == '>');
                after.split_at(end.unwrap_or(after.len()))
            }
        };
        rest = left;
        Some((name, value))
    })
}

fn replace_pictures(text: &str, replace: &mut dyn FnMut(&mut Image) -> String) -> String {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut picture: Option<(std::ops::Range<usize>, Image)> = None;
    for (event, range) in Parser::new_ext(text, SYNTAX).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) if picture.is_none() => {
                out.push_str(&text[copied..range.start]);
                copied = range.end;
                let image = Image {
                    target: dest_url.into_string(),
                    ..Default::default()
                };
                picture = Some((range, image));
            }
            Event::Start(Tag::HtmlBlock) => {
                out.push_str(&text[copied..range.start]);
                copied = range.end;
                // Without the indentation, which would make a code block of what is left.
                for line in without_tags(&text[range], replace).lines() {
                    out.push_str(line.trim_start());
                    out.push('\n');
                }
            }
            Event::InlineHtml(tag) if picture.is_none() => {
                out.push_str(&text[copied..range.start]);
                copied = range.end;
                if let Some(mut image) = Image::from_tag(&tag) {
                    out.push_str(&replace(&mut image));
                }
            }
            Event::Text(part) | Event::Code(part) => {
                if let Some((_, image)) = &mut picture {
                    image.description.push_str(&part);
                }
            }
            Event::End(TagEnd::Image) if picture.as_ref().is_some_and(|(r, _)| *r == range) => {
                if let Some((_, mut image)) = picture.take() {
                    out.push_str(&replace(&mut image));
                }
            }
            _ => {}
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn without_tags(html: &str, replace: &mut dyn FnMut(&mut Image) -> String) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = if rest.starts_with("<!--") { "-->" } else { ">" };
        let Some(at) = rest.find(end) else {
            return out;
        };
        let (tag, after) = rest.split_at(at + end.len());
        if let Some(mut image) = Image::from_tag(tag) {
            out.push_str(&replace(&mut image));
        }
        rest = after;
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_shows_descriptions_and_no_tags() {
        let icon = ph::IMAGE;
        for (text, shown) in [
            (
                "no pictures, just *text*",
                "no pictures, just *text*".to_owned(),
            ),
            (
                "a ![cat](https://x.test/c.png) b ![](c.png)",
                format!("a {icon} cat b {icon} picture"),
            ),
            (
                "[![Build](https://x.test/b.svg)](https://x.test/ci) é",
                format!("[{icon} Build](https://x.test/ci) é"),
            ),
            (
                "![a_b `c`][ref]\n\n[ref]: https://x.test/c.png\n",
                format!("{icon} a\\_b c\n\n[ref]: https://x.test/c.png\n"),
            ),
            ("`![not](one)`", "`![not](one)`".to_owned()),
            (
                "<div align=\"center\">\n    <h1>Title</h1>\n    <!-- a\n > b -->\n</div>\n\nx<br>y",
                "\nTitle\n\n\n\nxy".to_owned(),
            ),
            // A letter of two bytes where `<img` would end.
            ("<div>\n<ab\u{e9}>x</div>", "\nx\n".to_owned()),
        ] {
            assert_eq!(rewrite(text, |_| None), shown);
        }
    }

    #[test]
    fn markdown_never_ends_up_with_a_picture() {
        let nested = (0..6).fold("!".to_owned(), |s, _| format!("{s}<b<b></b>></b>"));
        for text in [
            "!<b></b>[x](https://t.test/p.png)",
            "<div>\n![x](https://t.test/p.png)\n</div>",
            "<div>\n!<b>[x](https://t.test/p.png)</b>\n</div>",
            "$![x](https://t.test/p.png)$",
            "---\n![x](https://t.test/p.png)\n---\n",
            "<p>\n<<b>p>\n!<<b>b>[x](https://t.test/p.png)\n</p>",
            &format!("{nested}[x](https://t.test/p.png)"),
        ] {
            assert!(!has_other_pictures(&rewrite(text, |_| None)), "{text}");
        }
    }

    /// The viewer would need minutes and gigabytes for these.
    #[test]
    fn lists_with_very_many_levels_are_shown_as_source() {
        let shown = |text: &str| rewrite(text, |_| None);
        // 447 levels need 0 + 1 + … + 446 of indentation. Each of the pairs has two ends, and the
        // list around them one.
        for (part, most) in [
            ("- ", 447),
            ("1. ", 447),
            ("-\t> ", 447),
            ("<i>- </i>", 447),
            ("- a\n  - b\n", 9_999),
        ] {
            let [fine, more] = [most, most + 1].map(|n| part.repeat(n) + "a");
            assert!(shown(&fine).starts_with(['-', '1']), "{part}");
            let source: String = more.lines().map(|line| format!("    {line}\n")).collect();
            assert!(shown(&more) == source, "{part}");
        }
        // How many there are doesn't matter otherwise.
        for many in ["- a\n", "a\n\n"] {
            let many = many.repeat(60_000);
            assert!(shown(&many) == many);
        }
    }

    #[test]
    fn pictures_are_numbered_and_never_named() {
        let text = "![a](one.png) <img alt='b \"]c' width=\"40\" src='https://x.test/2.png?a=1&amp;b=2'>\n\n\
                    ![no](ftp://x.test/3.png)\n\n<p align=center>\n  <IMG src=/4.png height=20px>\n</p>\n\n\
                    ![fake](cockpit-picture://7)\n";
        let mut images = Vec::new();
        rewrite(text, |image| {
            images.push((image.target.clone(), image.description.clone(), image.wish));
            None
        });
        let targets: Vec<&str> = images.iter().map(|i| &*i.0).collect();
        assert_eq!(
            targets,
            [
                "one.png",
                "https://x.test/2.png?a=1&b=2",
                "ftp://x.test/3.png",
                "/4.png",
                "cockpit-picture://7",
            ]
        );
        assert_eq!(images[1].1, "b \"]c");
        assert_eq!(images[1].2, [Some(40.0), None]);
        assert_eq!(images[3].2, [None, Some(20.0)]);

        let mut n = 0;
        let shown = rewrite(text, |image| {
            n += 1;
            (!image.target.contains("://x.test/3") && !image.target.starts_with("cockpit"))
                .then_some(n)
        });
        assert!(shown.starts_with("![a](cockpit-picture://1) ![b \\\"\\]c](cockpit-picture://2)"));
        assert!(shown.contains("![](cockpit-picture://4)"), "{shown}");
        assert!(!has_other_pictures(&shown) && !shown.contains("picture://7"));
    }

    #[test]
    fn pictures_are_found_where_the_file_is() {
        let folder = Origin::Folder(Path::new("/docs/a"));
        let file = |path: &str| Some(Source::File(path.into()));
        assert_eq!(locate("my%20cat.png", folder), file("/docs/a/my cat.png"));
        assert_eq!(
            locate("../x.svg?raw=true", folder),
            file("/docs/a/../x.svg")
        );
        assert_eq!(locate("file:///b/c.png", folder), file("/b/c.png"));
        for target in [
            "",
            "run.desktop",
            "data:image/png;base64,AAAA",
            "rtsp://cam.test/a.png",
        ] {
            assert_eq!(locate(target, folder), None, "{target}");
        }
        let page = Address::parse("https://x.test/docs/README.md").unwrap();
        let web = |target| locate(target, Origin::Web(&page));
        let address = |text| Address::parse(text).map(Source::Web);
        assert_eq!(web("a/b.png"), address("https://x.test/docs/a/b.png"));
        assert_eq!(web("/b.png"), address("https://x.test/b.png"));
        assert_eq!(web("file:///etc/passwd"), None);

        let link = |target, origin| link(target, origin).map(|a| a.as_str().to_owned());
        let page = Origin::Web(&page);
        for (target, to) in [
            ("guide.md", Some("https://x.test/docs/guide.md")),
            ("/", Some("https://x.test/")),
            ("https://y.test/", Some("https://y.test/")),
            ("file:///etc/passwd", None),
            ("javascript:alert(1)", None),
        ] {
            assert_eq!(link(target, page).as_deref(), to, "{target}");
        }
        assert_eq!(link("guide.md", folder), None);
    }

    #[test]
    fn local_pictures_load_and_web_pictures_wait() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::new(30, 20)
            .save(dir.path().join("a.png"))
            .unwrap();
        let text = "![a](a.png) ![b](https://x.test/b.png) ![gone](gone.png)";
        let origin = Origin::Folder(dir.path());
        let ctx = egui::Context::default();
        let loader = Loader::install(&ctx);
        let mut document = Document::new(&ctx, &loader, text, origin);
        assert_eq!(document.web().waiting, 1);
        assert_eq!(document.web().hosts, ["x.test"]);
        assert!(document.web().connected.is_empty(), "not connected");
        let started = std::time::Instant::now();
        while document
            .pictures
            .iter()
            .any(|p| matches!(p.state, State::Loading))
        {
            assert!(started.elapsed().as_secs() < 20);
            std::thread::sleep(std::time::Duration::from_millis(5));
            document.take_found(text, origin);
        }
        let icon = ph::IMAGE;
        assert_eq!(
            document.text.as_deref().unwrap(),
            format!("![a](cockpit-picture://0) {icon} b {icon} gone")
        );
        assert_eq!(loader.slots.lock().unwrap()[0].size, Some(vec2(30.0, 20.0)));
        // Turning the web off while something loads: what is there stays, the rest waits again.
        document.pictures[1].state = State::Loading;
        document.count();
        assert_eq!(document.web().connected, ["x.test"]);
        let stop = document.stop.clone();
        document.disconnect(&ctx, text, origin);
        assert!(stop.stopped() && !document.stop.stopped());
        assert!(matches!(document.pictures[0].state, State::Ready(_)));
        assert_eq!(document.web().waiting, 1);
        assert!(document.web().connected.is_empty());
        // Its server leads to another one: that is a new question.
        let (out, _) = document.found.get_or_insert_with(channel);
        let to = Address::parse("https://cdn.test/b.png").unwrap();
        out.send((1, Outcome::Moved(to))).unwrap();
        document.take_found(text, origin);
        assert_eq!(document.web().hosts, ["cdn.test"]);
        assert_eq!(document.web().waiting, 1);
        document.pictures[0].wish = [Some(60.0), None];
        assert_eq!(document.pictures[0].shown_size([30, 20]), vec2(60.0, 40.0));
    }
}
