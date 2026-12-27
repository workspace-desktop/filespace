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
use egui::emath::GuiRounding as _;
use egui::load::{LoadError, SizedTexture, TexturePoll};
use egui::{TextureHandle, Vec2, vec2};
use egui_phosphor::regular as ph;
use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Larger files are shown as source: laying one out needs its whole text.
pub const LIMIT: usize = 256 * 1024;
/// The viewer gets a text in parts that have at least this many bytes.
const PART_SIZE: usize = 4 * 1024;
/// Or this many pictures: those of a part in view are all loaded.
const PART_PICTURES: usize = 8;
/// Bytes of the pictures that are loaded at a time. If they needed more, they are smaller.
const PICTURES_LIMIT: usize = 256 * 1024 * 1024;
/// How often the parser may look at an open list or quote: in each line it goes through all of them.
/// With more, a file is shown as source, too.
/// And how many pieces of a paragraph it may go through to read the titles of links.
const LOOKS_LIMIT: usize = 10_000_000;
/// The same for the levels of all list items: the viewer lays out spaces for each.
const LEVELS_LIMIT: usize = 100_000;
/// The same for what is in the definitions of a list: the viewer copies it for each one around it.
const COPIES_LIMIT: usize = 1_000_000;
/// The same for the cells of tables: the parser fills up each row to the width of its table.
const CELLS_LIMIT: usize = 100_000;
/// Bytes of link definitions in all parts together: each gets a copy of those it uses. A text that
/// needs more stays in one part.
const LINKS_LIMIT: usize = 1_000_000;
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
    /// What the viewer lays out.
    parts: Vec<Part>,
    /// Another one each time they are written, so that a click that is not over yet is not taken for
    /// one on the link that is in the place of the old one now.
    version: u64,
    pictures: Vec<Picture>,
    web: OnTheWeb,
    loader: Arc<Loader>,
    cache: egui_commonmark::CommonMarkCache,
    found: Option<(Sender<Found>, Receiver<Found>)>,
    /// Ends the work on pictures when the file is left.
    stop: Stop,
    /// Bytes that may still be downloaded.
    left: Arc<AtomicUsize>,
    /// The width laid out last. For a new one all parts are laid out once.
    laid_out: Option<f32>,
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
            parts: Vec::new(),
            version: new_version(),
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
        let parts = split_up(text, |image| {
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
        document.parts = parts.unwrap_or_else(|| {
            // (none of them is shown then)
            pictures.clear();
            source(text)
        });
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
        let parts = split_up(text, |image| {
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
        self.parts = parts.unwrap_or_else(|| source(text));
        self.version = new_version();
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
            let all = self.lay_out(ui, id);
            self.fill(ui, sh, all);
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

    /// Draw the parts in view, and those near it, whose pictures can load before they are seen.
    /// To know where each one is, all are laid out for a new width. Returns whether they were.
    fn lay_out(&mut self, ui: &mut egui::Ui, id: impl egui::AsIdSalt) -> bool {
        let area = egui::ScrollArea::vertical().id_salt(id);
        let area = area
            .auto_shrink([false, true])
            .show_viewport(ui, |ui, view| {
                let width = ui.available_width();
                let all = self.laid_out.replace(width) != Some(width);
                let near = view.expand2(vec2(0.0, view.height()));
                let line = ui.text_style_height(&egui::TextStyle::Body);
                let line = line.round_to_pixels(ui.pixels_per_point());
                let spacing = std::mem::take(&mut ui.spacing_mut().item_spacing.y);
                // Where the next part is, and where the last one that was drawn ends.
                let (mut top, mut end) = (0.0, 0.0);
                for (n, part) in self.parts.iter_mut().enumerate() {
                    if all || top <= near.bottom() && top + part.height >= near.top() {
                        ui.add_space(top - end);
                        let start = ui.cursor().top();
                        if n > 0 && !part.heading {
                            ui.add_space(line);
                        }
                        // (`push_id` would also count the parts that were drawn before it)
                        let id = egui::UiBuilder::new().id(ui.id().with((self.version, n)));
                        ui.scope_builder(id, |ui| {
                            // (one that is too wide would make more room for those below it)
                            ui.set_max_width(width);
                            ui.spacing_mut().item_spacing.y = spacing;
                            part.show(ui, &mut self.cache);
                        });
                        part.height = ui.cursor().top() - start;
                        end = top + part.height;
                    }
                    top += part.height;
                }
                ui.add_space(top - end);
                all
            });
        area.inner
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
            self.laid_out = None;
        }
    }

    /// Hand over the pictures that were drawn, and drop those that were not. After a layout of
    /// the whole file (`all`), which draws every picture, wait for a frame that tells.
    fn fill(&mut self, ui: &egui::Ui, sh: &mut Shared, all: bool) {
        let mut slots = self.loader.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut failed = false;
        let wanted_px = |slot: &Slot| {
            let shown = slot.size.map_or(ui.available_width(), |size| {
                size.max_elem()
                    .min(size.max_elem() * ui.available_width() / size.x.max(1.0))
            });
            (shown * ui.pixels_per_point()).ceil() as u32
        };
        let drawn = slots.iter().zip(&self.pictures);
        let drawn = drawn.filter_map(|(slot, picture)| match &picture.state {
            State::Ready(file) if slot.drawn => Some((file.size, wanted_px(slot))),
            _ => None,
        });
        let halvings = halvings(&drawn.collect::<Vec<_>>(), PICTURES_LIMIT);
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
            let px = longer_side(wanted_px(slot), halvings);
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

fn new_version() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The pixels to load for the longer side of a picture, if `px` are wanted. The asset cache makes none
/// larger than 4096.
fn longer_side(px: u32, halvings: u32) -> u32 {
    px.min(4096) >> halvings
}

/// How often the sides of pictures have to be halved to fit in `limit` bytes together. Each has its size and
/// the pixels wanted for its longer side.
fn halvings(pictures: &[([u32; 2], u32)], limit: usize) -> u32 {
    let bytes = |halvings: u32| {
        let bytes = |&([w, h], px): &([u32; 2], u32)| {
            // (as the asset cache rounds it)
            let side = longer_side(px, halvings).max(64).next_power_of_two() as usize;
            let [w, h] = [w, h].map(|n| n.max(1) as usize);
            4 * side * (side * w.min(h) / w.max(h)).max(1)
        };
        pictures.iter().map(bytes).sum::<usize>()
    };
    (0..6).find(|n| bytes(*n) <= limit).unwrap_or(6)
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

/// Some blocks of the text, which mean the same by themselves.
#[derive(Default)]
struct Part {
    text: String,
    /// Whether it starts with one. The viewer puts an empty line above those.
    heading: bool,
    /// Whether something in it only looks like an alert ("> [!NOTE]"), which the viewer can't draw.
    no_alerts: bool,
    /// As it was laid out last, with the empty line above it.
    height: f32,
}

impl Part {
    fn show(&self, ui: &mut egui::Ui, cache: &mut egui_commonmark::CommonMarkCache) {
        let mut viewer = egui_commonmark::CommonMarkViewer::new();
        if self.no_alerts {
            viewer = viewer.alerts(egui_commonmark::AlertBundle::empty());
        }
        viewer.show(ui, cache, &self.text);
    }
}

/// The text to lay out, in parts. `None` if the viewer must not get it, or if it takes too long: then
/// its [`source`] is shown.
fn split_up(text: &str, number: impl FnMut(&Image) -> Option<usize>) -> Option<Vec<Part>> {
    let parts = split(&rewrite(text, number)?, PART_SIZE)?;
    let parts: Option<Vec<_>> = parts.into_iter().map(improved).collect();
    Some(parts?.into_iter().flatten().collect())
}

/// This part with what the viewer needs to show all of it. `None` if the viewer can't read it.
fn improved(part: Part) -> Option<Vec<Part>> {
    let is_good = |parts: &Vec<Part>| parts.iter().all(|part| is_readable(&part.text));
    let (heading, better) = (part.heading, for_viewer(&part.text));
    let better = better.and_then(|text| split(&text, text.len()));
    let as_it_is = || Some(vec![part]).filter(is_good);
    let mut parts = better.filter(is_good).or_else(as_it_is)?;
    parts[0].heading = heading;
    Some(parts)
}

/// The text as it is, in a code block.
fn source(text: &str) -> Vec<Part> {
    let lines = text.replace("\r\n", "\n").replace('\r', "\n");
    vec![Part {
        text: lines.lines().map(|line| format!("    {line}\n")).collect(),
        ..Default::default()
    }]
}

/// Whole blocks in parts of at least `size` bytes. `None` if its lists have too many levels.
fn split(text: &str, size: usize) -> Option<Vec<Part>> {
    use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
    // Where each part starts, and what defines the links in it.
    let mut parts = vec![(0, Part::default(), BTreeSet::new())];
    let (mut open, mut lists, mut levels) = (0, 0, 0);
    let (mut definitions, mut copies) = (0, 0);
    // What can be the name of an alert: its events so far, whether a list starts in it, and its text.
    let mut name: Option<(usize, bool, String)> = None;
    // What starts in a quote, up to the first end of one, can confuse the viewer afterwards (see
    // `is_readable`): what follows has to be another part.
    let (mut quote, mut last) = (false, false);
    let mut events = Parser::new_ext(text, SYNTAX).into_offset_iter();
    // The viewer puts another space around these if they come first or last.
    let special = |event: &Event| {
        let end = matches!(
            event,
            Event::End(TagEnd::HtmlBlock | TagEnd::DefinitionList)
        );
        end || matches!(event, Event::Rule)
    };
    let mut after_special = false;
    // Where the line with the last block starts, and up to where it was looked for.
    let (mut start, mut seen) = (0, 0);
    let mut pictures = 0;
    while let Some((event, range)) = events.next() {
        let is_special = special(&event);
        if open == 0 && (last || !is_special && !after_special) {
            let new = text.get(seen..range.start);
            if let Some(at) = new.and_then(|new| new.rfind(['\n', '\r'])) {
                start = seen + at + 1;
            }
            seen = range.start;
            let from = parts[parts.len() - 1].0;
            let is_full = start > from && pictures >= PART_PICTURES;
            if last || is_full || start >= from + size.max(1) {
                pictures = 0;
                let heading = matches!(event, Event::Start(Tag::Heading { .. }));
                let part = Part {
                    heading,
                    ..Default::default()
                };
                parts.push((start, part, BTreeSet::new()));
                last = false;
            }
        }
        after_special = is_special;
        let (_, part, links) = parts.last_mut()?;
        // The viewer takes the name of an alert out of what comes first in a quote, up to an end or a
        // new line. It would fail at the items of a list whose start is gone, and take long for a lot.
        if let Some((events, list, text)) = &mut name {
            *events += 1;
            *list |= matches!(event, Event::Start(Tag::List(_)));
            if let Event::Text(more) = &event
                && text.len() < 2
            {
                *text += more;
            }
            part.no_alerts |= (*events > 64 || *list) && text.starts_with("[!");
        }
        match event {
            Event::Start(tag) => {
                open += 1;
                let waits = matches!(
                    tag,
                    Tag::DefinitionListDefinition | Tag::Item | Tag::Table(_)
                );
                last |= quote && waits;
                match tag {
                    Tag::BlockQuote(_) => {
                        name = name.or(Some(Default::default()));
                        quote |= open == 1;
                    }
                    Tag::Image { .. } => pictures += 1,
                    Tag::List(_) => lists += 1,
                    Tag::Item => levels += lists - 1,
                    Tag::DefinitionListDefinition => definitions += 1,
                    Tag::Link {
                        link_type: LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut,
                        id,
                        ..
                    } => {
                        let link = events.reference_definitions().get(&id);
                        links.extend(link.map(|link| (link.span.start, link.span.end)));
                    }
                    _ => {}
                }
            }
            Event::End(end) => {
                open -= 1;
                lists -= usize::from(matches!(end, TagEnd::List(_)));
                definitions -= usize::from(matches!(end, TagEnd::DefinitionListDefinition));
                quote &= !matches!(end, TagEnd::BlockQuote(_));
                name = None;
            }
            Event::SoftBreak | Event::HardBreak => name = None,
            _ => {}
        }
        copies += definitions;
        if levels > LEVELS_LIMIT || copies > COPIES_LIMIT {
            return None;
        }
    }
    let no_alerts = parts.iter().any(|(_, part, _)| part.no_alerts);
    let copied = parts.iter().flat_map(|(.., links)| links);
    if copied.map(|(from, to)| to - from).sum::<usize>() > LINKS_LIMIT {
        parts.clear();
    }
    let ends: Vec<_> = parts.iter().map(|(start, ..)| *start).skip(1).collect();
    let mut parts: Vec<_> = parts
        .into_iter()
        .zip(ends.into_iter().chain([text.len()]))
        .map(|((start, mut part, links), end)| {
            for (from, to) in links {
                // (in front, because the first definition of a name counts)
                if !(start..end).contains(&from) {
                    part.text += &text[from..to];
                    part.text += "\n\n";
                }
            }
            part.text += &text[start..end];
            part
        })
        .collect();
    // Footnotes, for example, need the rest of the file.
    let own = parts
        .iter()
        .flat_map(|part| Parser::new_ext(&part.text, SYNTAX));
    if parts.len() != 1 && !Parser::new_ext(text, SYNTAX).eq(own) {
        parts = vec![Part {
            text: text.to_owned(),
            no_alerts,
            ..Default::default()
        }];
    }
    Some(parts)
}

/// Whether the viewer gets all of a part right. This takes the events as it does: for a definition, an
/// item or a table those up to its end, and for a quote those up to the first end of one. But what
/// starts in a quote still waits for its content after that, and gets what comes next. If that is the
/// start of another quote or a table, the viewer leaves something out, or fails.
fn is_readable(text: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    /// What waits for its content.
    #[derive(Default)]
    struct Waiting {
        definition: bool,
        item: bool,
        table: bool,
    }
    fn start(event: &Event, waiting: &mut Waiting) {
        match event {
            Event::Start(Tag::DefinitionListDefinition) => waiting.definition = true,
            Event::Start(Tag::Item) => waiting.item = true,
            Event::Start(Tag::Table(_)) => waiting.table = true,
            _ => {}
        }
    }
    /// Take the events up to this end.
    fn content<'a>(events: &mut &'a [Event<'a>], is_end: fn(&Event) -> bool) -> &'a [Event<'a>] {
        let end = events.iter().position(is_end);
        let (content, rest) = events.split_at(end.map_or(events.len(), |end| end + 1));
        *events = rest;
        content
    }
    fn read<'a>(mut events: &'a [Event<'a>], waiting: &mut Waiting) -> Option<()> {
        while let Some((event, rest)) = events.split_first() {
            events = rest;
            let is_quote = matches!(event, Event::Start(Tag::BlockQuote(_)));
            if is_quote && (waiting.definition || waiting.item) {
                return None;
            }
            start(event, waiting);
            // (in the viewer's order)
            if std::mem::take(&mut waiting.definition) {
                let content = content(&mut events, |event| {
                    matches!(event, Event::End(TagEnd::DefinitionListDefinition))
                });
                read(content, waiting)?;
            }
            if std::mem::take(&mut waiting.item) {
                // (a list in it starts anew)
                let content = content(&mut events, |event| {
                    matches!(event, Event::End(TagEnd::Item) | Event::Start(Tag::List(_)))
                });
                read(content, waiting)?;
            }
            if std::mem::take(&mut waiting.table) {
                if !matches!(event, Event::Start(Tag::Table(_))) {
                    return None;
                }
                content(&mut events, |event| {
                    matches!(event, Event::End(TagEnd::Table))
                });
            }
            if is_quote {
                let content = content(&mut events, |event| {
                    matches!(event, Event::End(TagEnd::BlockQuote(_)))
                });
                content.iter().for_each(|event| start(event, waiting));
            }
        }
        Some(())
    }
    let events: Vec<_> = Parser::new_ext(text, SYNTAX).collect();
    read(&events, &mut Waiting::default()).is_some()
}

/// The text with only our pictures. `number` says which one to show in a place; without a number it
/// becomes its description. HTML tags go, keeping what is between them.
fn rewrite(text: &str, mut number: impl FnMut(&Image) -> Option<usize>) -> Option<String> {
    if takes_long(text) {
        return None;
    }
    let mut shown = replace_pictures(text, &mut |image| {
        let number = number(image);
        image.markdown(number)
    });
    // Taking a tag out can join what is around it into a new picture.
    for _ in 0..3 {
        if takes_long(&shown) || !has_other_pictures(&shown) {
            break;
        }
        shown = replace_pictures(&shown, &mut |image| {
            let number = image.target.strip_prefix(SCHEME);
            let number = number.and_then(|n| n.parse().ok());
            image.markdown(number)
        });
    }
    // (some are built to get around this)
    (!takes_long(&shown) && !has_other_pictures(&shown)).then_some(shown)
}

/// The text with what the viewer needs to show all of it, if that is anything.
fn for_viewer(text: &str) -> Option<String> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    /// What it says without them. Nothing else may be different.
    fn plain(text: &str) -> Vec<Event<'_>> {
        let (mut events, mut words) = (vec![], String::new());
        for event in Parser::new_ext(text, SYNTAX) {
            match event {
                Event::Text(more) => words += &more,
                Event::End(TagEnd::Heading(_))
                    if words.is_empty()
                        && matches!(events.last(), Some(Event::Start(Tag::Heading { .. }))) =>
                {
                    events.pop();
                }
                event => {
                    if !words.is_empty() {
                        events.push(Event::Text(std::mem::take(&mut words).into()));
                    }
                    events.push(event);
                }
            }
        }
        events
    }
    let (breaks, words) = (line_breaks(text), long_words(text));
    if breaks.is_empty() && words.is_empty() {
        return None;
    }
    let as_it_is = plain(text);
    // (A long word can be part of something else. Then the breaks are still good, or the other way around.)
    [(&breaks[..], &words[..]), (&breaks, &[]), (&[], &words)]
        .into_iter()
        .find_map(|(breaks, words)| {
            let mut changes: Vec<_> = breaks.iter().chain(words).collect();
            changes.sort_by_key(|(place, _)| place.start);
            let (mut out, mut copied) = (String::new(), 0);
            for (place, new) in changes {
                out += text.get(copied..place.start)?;
                out += new;
                copied = place.end;
            }
            out += &text[copied..];
            // (it can be much more work than the original)
            (out != text && !takes_long(&out) && plain(&out) == as_it_is).then_some(out)
        })
}

/// A line break in front of each block in an item of a list or in a footnote, but for the first one. The
/// viewer puts them all into one line: paragraphs run together, and what comes after a code block is out
/// of view. An empty heading is nothing but a line break for it, and can stand between any two blocks.
fn line_breaks(text: &str) -> Vec<(Range<usize>, String)> {
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
    let mut breaks = vec![];
    // Whether the last block in each item, footnote and quote that is open was text, and where it ends.
    let mut open: Vec<Option<(bool, usize)>> = vec![None];
    // Whether the viewer is writing into one line. It stops at the end of a list that isn't in another one,
    // of a footnote and of a definition, even if they are in an item.
    let (mut in_one_line, mut lists) = (false, 0);
    let mut inside = 0..0;
    for (event, range) in Parser::new_ext(text, SYNTAX).into_offset_iter() {
        let is_text = match &event {
            // (what a block consists of isn't one)
            _ if inside.start <= range.start && range.end <= inside.end => continue,
            Event::Start(Tag::List(_)) => {
                lists += 1;
                in_one_line = true;
                continue;
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                in_one_line = true;
                open.push(None);
                continue;
            }
            Event::Start(Tag::Item) => {
                open.push(None);
                continue;
            }
            Event::End(TagEnd::List(_)) => {
                lists -= 1;
                in_one_line &= lists > 0;
                false
            }
            Event::End(end) => {
                in_one_line &= !matches!(end, TagEnd::FootnoteDefinition);
                open.pop();
                continue;
            }
            Event::Start(
                Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::Table(_)
                | Tag::Heading { .. }
                | Tag::HtmlBlock
                | Tag::DefinitionList,
            )
            | Event::Rule => false,
            _ => true,
        };
        let previous = open
            .last_mut()
            .and_then(|last| last.replace((is_text, range.end)));
        let needs_break = in_one_line
            && match (&event, previous) {
                // (the viewer starts a new line for these)
                (Event::End(_) | Event::Start(Tag::Heading { .. }), _) | (_, None) => false,
                (Event::Start(Tag::Paragraph), _) => true,
                (_, Some((was_text, _))) => !(was_text && is_text),
            };
        match &event {
            Event::Start(Tag::BlockQuote(_)) => open.push(None),
            Event::Start(tag) => {
                inside = range.clone();
                in_one_line &= !matches!(tag, Tag::DefinitionList);
            }
            _ => {}
        }
        let Some((_, end)) = previous.filter(|_| needs_break) else {
            continue;
        };
        let line_end = text[..range.start].rfind(['\n', '\r']);
        let start = line_end.map_or(0, |at| at + 1);
        let Some(between) = text.get(text[..end].trim_end().len()..start) else {
            continue;
        };
        // (the first character of a text can be escaped)
        let mut margin = text[start..range.start].trim_end_matches('\\');
        if matches!(event, Event::Start(Tag::CodeBlock(CodeBlockKind::Indented))) {
            // As far right as the code, it would be code. Up to three columns less are fine.
            margin = margin.strip_suffix([' ', '\t']).unwrap_or(margin);
        }
        // An empty line stays one.
        let line_ends = between.replace("\r\n", "\n");
        let lines = 1 + usize::from(line_ends.matches(['\n', '\r']).count() > 1);
        let at = start + margin.len();
        breaks.push((at..at, format!("#\n{margin}").repeat(lines)));
    }
    breaks
}

/// What is in front of long words, written in such a way that a new text starts there for the viewer. If a
/// text starts further right than its next lines and has a word there that is wider than the view, egui
/// 0.36 moves all that follows out of view, unless that is its first word. From the first long word on,
/// each is a text of its own: the new ones start further right than the old one.
fn long_words(text: &str) -> Vec<(Range<usize>, String)> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    use unicode_segmentation::UnicodeSegmentation;
    // (with the space after it; at the usual size, as many of the widest letters fill the narrowest view)
    const LONG: usize = 13;
    let mut spaces = vec![];
    // How much is open that is code, or that the viewer puts together again: links and names of pictures.
    // And how many footnotes and definitions, which it starts with something else.
    let (mut open, mut lines) = (0, 0);
    // Whether the next text starts at the left. It is right as it is.
    let mut at_left = false;
    // In a quote, items and cells don't have a place of their own.
    let (mut quotes, mut is_item) = (0, false);
    for (event, range) in Parser::new_ext(text, SYNTAX).into_offset_iter() {
        let was_at_left = std::mem::take(&mut at_left);
        let starts_item = std::mem::take(&mut is_item);
        match event {
            Event::Start(Tag::Heading { .. }) | Event::HardBreak => at_left = true,
            Event::Start(Tag::TableCell) => at_left = quotes == 0,
            Event::Start(Tag::Item) => (at_left, is_item) = (quotes == 0, true),
            // (in front of the later ones in an item, there is a line break)
            Event::Start(Tag::Paragraph) => at_left = was_at_left || lines == 0 && !starts_item,
            Event::Start(Tag::BlockQuote(_)) => quotes += 1,
            Event::End(TagEnd::BlockQuote(_)) => quotes -= 1,
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => at_left = was_at_left,
            Event::Start(Tag::FootnoteDefinition(_) | Tag::DefinitionList) => lines += 1,
            Event::End(TagEnd::FootnoteDefinition | TagEnd::DefinitionList) => lines -= 1,
            Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. }) => open += 1,
            Event::End(TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image) => open -= 1,
            // (each text is drawn from left to right after the one before)
            Event::Text(words)
                if open == 0
                    && !was_at_left
                    && text[range.clone()] == *words
                    && !super::name_elision::rtl(&words) =>
            {
                let known = spaces.len();
                // The character before the word, where it starts, and how long it is.
                let (mut before, mut start, mut length) = (None, 0, 0);
                let mut rest = words.char_indices().peekable();
                while let Some((at, c)) = rest.next() {
                    let next = rest.peek().map(|(_, next)| *next);
                    length += 1;
                    if next.is_some_and(|next| !can_break(c, next)) {
                        continue;
                    }
                    // (one or two characters are never too wide)
                    if let Some(c) = before
                        && (length > LONG || spaces.len() > known && length > 2)
                    {
                        let end = range.start + start;
                        let mut start = end - char::len_utf8(c);
                        let mut new = format!("&#{};", u32::from(c));
                        // (A backslash would make it an escaped "&", unless it is one that is escaped.)
                        let word = &text[range.start..start];
                        let is_escaped = word.len() == 1 && text[..range.start].ends_with('\\');
                        if word.ends_with('\\') && !is_escaped {
                            start -= 1;
                            new.insert_str(0, "&#92;");
                        }
                        spaces.push((start..end, new));
                    }
                    (before, start, length) = (Some(c), at + c.len_utf8(), 0);
                }
                // Several characters can be drawn as one, such as a flag. No text may start within them.
                let mut starts = words.grapheme_indices(true).map(|(at, _)| range.start + at);
                // (both are in order, and there is a word between two of the places)
                let mut is_whole = |(place, _): &(Range<usize>, String)| {
                    starts.any(|at| at == place.start) && starts.any(|at| at == place.end)
                };
                if !words.is_ascii() && !spaces[known..].iter().all(&mut is_whole) {
                    spaces.truncate(known);
                }
            }
            _ => {}
        }
    }
    spaces
}

/// Whether egui 0.36 can start a new line between these (`RowBreakCandidates`), other than within a word
/// that is wider than the view. It also could after a letter in front of a Chinese or Japanese character,
/// but what is written out here is that letter, which would be torn from its word.
fn can_break(c: char, next: char) -> bool {
    const NOT_AT_THE_START: &str = ")]｝〕〉》」』】〙〗〟'\"｠»ヽヾーァィゥェォッャュョヮヵヶぁぃぅぇぉっゃゅょゎゕゖㇰㇱㇲㇳㇴㇵㇶㇷㇸㇹㇺㇻㇼㇽㇾㇿ々〻‐゠–〜?!‼⁇⁈⁉・、:;,。.";
    let is_cjk = |c: char| {
        matches!(c, '\u{4e00}'..='\u{9fff}' | '\u{3400}'..='\u{4dbf}' | '\u{2b740}'..='\u{2b81f}')
            || matches!(c, '\u{3040}'..='\u{30ff}')
    };
    if c.is_whitespace() {
        return c != '\u{a0}' || is_cjk(next);
    }
    let is_in_word = c.is_ascii_punctuation() || c.is_alphanumeric();
    is_cjk(c) && !NOT_AT_THE_START.contains(next) || !is_in_word && is_cjk(next)
}

/// Whether the viewer would see a picture that is not one of ours.
fn has_other_pictures(text: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new_ext(text, SYNTAX).any(|event| {
        matches!(event, Event::Start(Tag::Image { dest_url, .. })
            if dest_url.strip_prefix(SCHEME).is_none_or(|n| n.parse::<usize>().is_err()))
    })
}

/// Whether the parser would be busy for long, because it goes through all open lists and quotes in each
/// line, through a paragraph again in each line of a link's title, and fills up tables.
fn takes_long(text: &str) -> bool {
    let depths = text.split(['\n', '\r']).map(depth);
    let (lines, most) = depths.fold((0, 0), |(n, most), depth| (n + 1, most.max(depth)));
    lines * most > LOOKS_LIMIT || cells(text) > CELLS_LIMIT || title_looks(text) > LOOKS_LIMIT
}

/// How many pieces the parser goes through at most to read the titles of links, as in `[a](b "title")`: at
/// the end of each line it starts behind the `]` again. A title without an end goes on to that of the text.
fn title_looks(text: &str) -> usize {
    let text = text.as_bytes();
    let links = (0..text.len()).filter(|at| text[*at..].starts_with(b"]("));
    let looks = links.map(|link| {
        let looks = |start: usize| {
            let between = text[link..start].iter().map(|byte| pieces_at(*byte));
            looks_in_title(&text[start..], between.sum())
        };
        title_starts(text, link + 2).map(looks).sum::<usize>()
    });
    looks.sum()
}

/// Where the title of a link can start, if what is in its round brackets starts at `from`. There is more
/// than one place if it isn't clear which `>` belong to quotes that the link is in.
fn title_starts(text: &[u8], from: usize) -> impl Iterator<Item = usize> {
    let address = behind_gap(text, from);
    let start = |end: Option<usize>| {
        let start = behind_gap(text, end?);
        matches!(text.get(start), Some(b'"' | b'\'' | b'(')).then_some(start)
    };
    let none = start(Some(address));
    let marked = start(end_of_marked_address(text, address));
    let plain = start(end_of_address(text, address)).filter(|start| marked != Some(*start));
    [none, marked, plain].into_iter().flatten()
}

/// The place behind the blanks at `at`, which can go on in the next line, and there behind the marks of
/// quotes.
fn behind_gap(text: &[u8], at: usize) -> usize {
    let skip = |at: usize, is_gap: fn(&u8) -> bool| {
        at + text[at..].iter().take_while(|byte| is_gap(byte)).count()
    };
    let at = skip(at, |byte| matches!(byte, b' ' | b'\t' | 0x0b | 0x0c));
    let line = match text[at..] {
        [b'\r', b'\n', ..] => at + 2,
        [b'\n' | b'\r', ..] => at + 1,
        _ => return at,
    };
    skip(line, |byte| {
        matches!(byte, b' ' | b'\t' | 0x0b | 0x0c | b'>')
    })
}

/// The end of the address `<…>` that starts at `from`.
fn end_of_marked_address(text: &[u8], from: usize) -> Option<usize> {
    let rest = text[from..].strip_prefix(b"<")?;
    let mut escaped = false;
    for (n, byte) in rest.iter().enumerate() {
        match byte {
            b'\n' | b'\r' => return None,
            b'<' if !escaped => return None,
            b'>' if !escaped => return Some(from + n + 2),
            _ => escaped = *byte == b'\\' && !escaped,
        }
    }
    None
}

/// The end of the address without marks that starts at `from`: a blank, or a bracket that wasn't opened in
/// it. The parser takes up to 33 brackets in each other.
fn end_of_address(text: &[u8], from: usize) -> Option<usize> {
    let (mut open, mut escaped) = (0, false);
    for (n, byte) in text[from..].iter().enumerate() {
        match byte {
            0..=b' ' => return (open == 0).then_some(from + n),
            b'(' if !escaped && open > 32 => return None,
            b'(' if !escaped => open += 1,
            b')' if !escaped && open == 0 => return Some(from + n),
            b')' if !escaped => open -= 1,
            _ => {}
        }
        escaped = *byte == b'\\' && !escaped;
    }
    None
}

/// The same for the title at the start of this text, with as many `pieces` between it and its link.
fn looks_in_title(text: &[u8], pieces: usize) -> usize {
    let mut pieces = pieces + pieces_at(text[0]);
    let mut looks = 0;
    // Whether the line is empty so far, and how many blanks it has behind its last mark of a quote. With four
    // of them, a `>` is a part of the text. And whether the paragraph is over.
    let (mut empty, mut blanks, mut over) = (false, 0, false);
    // (In a line that starts with backslashes, the parser goes on behind the first one.)
    let (mut escaped, mut starts) = (false, false);
    for (last, byte) in text.iter().zip(&text[1..]) {
        let is_end = *byte == text[0] || (text[0], *byte) == (b'(', b')');
        if is_end && !escaped && !starts {
            break;
        }
        escaped = *byte == b'\\' && !escaped;
        starts = *byte == b'\\' && (starts || empty);
        if !over {
            pieces += pieces_at(*byte);
        }
        match byte {
            b'\n' | b'\r' => {
                looks += pieces;
                over |= empty && [*last, *byte] != *b"\r\n";
                (empty, blanks) = (true, 0);
            }
            b' ' => blanks += 1,
            b'\t' => blanks += 4,
            b'>' if blanks < 4 => blanks = 0,
            _ => empty = false,
        }
    }
    looks
}

/// How many pieces the parser makes at most of this byte and the words behind it. A long address is one.
fn pieces_at(byte: u8) -> usize {
    let is_in_word =
        byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'\t' | b'+' | b'/' | b'=');
    if is_in_word || !byte.is_ascii() { 0 } else { 2 }
}

/// How many cells the tables can have at most.
fn cells(text: &str) -> usize {
    let lines = text.split('\n').flat_map(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        line.split('\r')
    });
    let mut columns = 0;
    let row = |line: &str| {
        let has_only = |marks: &str| line.chars().all(|c| marks.contains(c));
        if has_only(" \t>") {
            columns = 0;
        } else if has_only(" \t>|-:") {
            // the line below the head, which says how many there are, or just another row
            let marked = line.split('|').filter(|cell| cell.contains(['-', ':']));
            columns = columns.max(marked.count());
        }
        columns
    };
    lines.map(row).sum()
}

/// How many lists and quotes can be open in a line at most: each needs a mark at its start, or a column
/// of space.
fn depth(line: &str) -> usize {
    let (mut most, mut rest) = (0, line);
    loop {
        most += match rest.as_bytes() {
            // (the last two only after the name of a footnote)
            [b' ' | b'>' | b':' | b'\x0b' | b'\x0c', ..] => 1,
            [b'\t', ..] => 4,
            [b'-' | b'+' | b'*' | b'.' | b')'] => 1,
            [b'-' | b'+' | b'*' | b'.' | b')', b' ' | b'\t', ..] => 1,
            [b'-' | b'+' | b'*' | b'.' | b')' | b'0'..=b'9', ..] => 0,
            // (more can follow the name of a footnote)
            [b'[', b'^', ..] => {
                let mut escaped = false;
                let end = rest.bytes().position(|byte| {
                    let is_end = byte == b']' && !escaped;
                    escaped = byte == b'\\' && !escaped;
                    is_end
                });
                rest = &rest[end.map_or(rest.len(), |end| end + 1)..];
                if !rest.starts_with(':') {
                    return most;
                }
                1
            }
            _ => return most,
        };
        rest = &rest[1..];
    }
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
    let mut picture: Option<(Range<usize>, Image)> = None;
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
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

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
            assert_eq!(rewrite(text, |_| None).unwrap(), shown);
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
            for part in split_up(text, |_| None).unwrap_or_else(|| source(text)) {
                assert!(!has_other_pictures(&part.text), "{text}");
            }
        }
        // One more picture each time tags are taken out.
        let shown = |pictures| {
            let picture = |n| format!("!{}<b>{}[x](p.png) ", "<".repeat(n), "b>".repeat(n));
            rewrite(&(0..pictures).map(picture).collect::<String>(), |_| None)
        };
        assert!(shown(3).is_some_and(|text| !has_other_pictures(&text)) && shown(4).is_none());
    }

    /// The viewer would need minutes and gigabytes for these.
    #[test]
    fn lists_with_very_many_levels_are_shown_as_source() {
        let shown = |text: &str| split_up(text, |_| None);
        // 447 levels need 0 + 1 + … + 446 of indentation.
        for part in ["- ", "1. ", "-\t> ", "<i>- </i>"] {
            let [fine, more] = [447, 448].map(|n| part.repeat(n) + "a");
            assert!(shown(&fine).is_some() && shown(&more).is_none(), "{part}");
        }
        // The parser goes through all open ones in each line. (Some only show once the tags are gone.)
        for (start, mark) in [
            ("", "- "),
            ("[^a]: ", "- "),
            ("[^\\]:a]: ", "> "),
            ("[^a]:\x0c", "> "),
            ("", "<b></b>- "),
        ] {
            let started = Instant::now();
            let text = start.to_owned() + &mark.repeat(5_000) + &"a\n".repeat(100_000);
            assert!(shown(&text).is_none());
            assert!(started.elapsed().as_secs() < 5);
        }
        // (many blocks in one line)
        let started = Instant::now();
        assert!(shown(&"[^a]: ".repeat(40_000)).is_some());
        assert!(started.elapsed().as_secs() < 5);
        for (line, most) in [
            ("  - 1. a - - -", 6),
            ("\t> >:*\t[^a - b]: [^c]:+", 17),
            ("-----", 1),
            ("[^a - - -", 0),
            ("[^a] - - -", 0),
            ("[^\\]:a]:> >", 4),
            ("[^\\\\]:> >", 4),
            ("[^a]:\x0b>\x0c>", 5),
            ("", 0),
        ] {
            assert_eq!(depth(line), most, "{line}");
        }
        // The viewer copies what is in a definition for each one around it.
        for (levels, is_shown) in [(20, true), (30, false)] {
            let lines = (0..levels).map(|level| " ".repeat(level) + ":a\n");
            let text = format!("a\n{}\n{}", lines.collect::<String>(), "]".repeat(40_000));
            let last = text.replace(":a\n\n", ":");
            assert_eq!(shown(&last).is_some(), is_shown, "{levels}");
        }
        // How many there are doesn't matter otherwise.
        for many in [
            "- a\n",
            "- a\n  - b\n",
            "a\n: b\n\n",
            "a\n\n",
            "1234567890\n",
        ] {
            let many = many.repeat(20_000);
            let parts = shown(&many).unwrap();
            assert!(parts.iter().map(|part| &*part.text).collect::<String>() == many);
        }
        // There is nothing to load for the source.
        let ctx = egui::Context::default();
        let loader = Loader::install(&ctx);
        for (levels, waiting) in [(447, 1), (448, 0)] {
            let text = "- ".repeat(levels) + "![a](a.png) ![b](https://x.test/b.png)";
            let document = Document::new(&ctx, &loader, &text, Origin::Folder(Path::new("/docs")));
            assert_eq!(document.web().waiting, waiting);
            assert_eq!(document.pictures.len(), 2 * waiting);
            let source = document.parts[0].text == format!("    {text}\n");
            assert_eq!(source, waiting == 0);
        }
        assert_eq!(source("a\r\nb\rc")[0].text, "    a\n    b\n    c\n");
    }

    /// The texts in view, and where they are in a window of this height, after scrolling `down`.
    fn frame(
        ctx: &egui::Context,
        height: f32,
        down: f32,
        draw: impl FnMut(&mut egui::Ui),
    ) -> Vec<(String, egui::Pos2)> {
        let mut texts = vec![];
        for shape in shapes(ctx, height, down, draw) {
            add(&shape.shape, shape.clip_rect, &mut texts);
        }
        return texts;

        fn add(shape: &egui::Shape, view: egui::Rect, texts: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| add(s, view, texts)),
                egui::Shape::Text(shape) if view.intersects(shape.visual_bounding_rect()) => {
                    let text = shape.galley.text().trim_matches([' ', '\n', '\u{200b}']);
                    if !text.is_empty() {
                        texts.push((text.to_owned(), shape.pos));
                    }
                }
                egui::Shape::LineSegment { points, .. } if view.contains(points[0]) => {
                    texts.push(("line".to_owned(), points[0]));
                }
                _ => {}
            }
        }
    }

    /// What is drawn in a window of this height after scrolling `down`.
    fn shapes(
        ctx: &egui::Context,
        height: f32,
        down: f32,
        draw: impl FnMut(&mut egui::Ui),
    ) -> Vec<egui::epaint::ClippedShape> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Default::default(),
                vec2(400.0, height),
            )),
            events: vec![
                egui::Event::PointerMoved(egui::pos2(200.0, 100.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -down),
                    modifiers: Default::default(),
                    phase: egui::TouchPhase::Move,
                },
            ],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, draw);
        output.textures_delta.clear();
        output.shapes
    }

    /// The rows of text that a document has, and where they are in a view 400 wide.
    fn rows(text: &str) -> Vec<(String, egui::Rect)> {
        rows_in(&egui::Context::default(), 400.0, text)
    }

    fn rows_in(ctx: &egui::Context, width: f32, text: &str) -> Vec<(String, egui::Rect)> {
        fn add(shape: &egui::Shape, rows: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| add(shape, rows)),
                egui::Shape::Text(shape) => rows.extend(shape.galley.rows.iter().map(|row| {
                    let rect = row.rect_without_leading_space();
                    (row.text(), rect.translate(shape.pos.to_vec2()))
                })),
                egui::Shape::LineSegment { points, .. } => {
                    rows.push((
                        "line".to_owned(),
                        egui::Rect::from_two_pos(points[0], points[1]),
                    ));
                }
                _ => {}
            }
        }
        let loader = Loader::install(ctx);
        let mut document = Document::new(ctx, &loader, text, Origin::Folder(Path::new("/")));
        let shapes = shapes(ctx, 3_000.0, 0.0, |ui| {
            ui.set_max_width(width);
            document.lay_out(ui, "x");
        });
        let mut rows = vec![];
        shapes.iter().for_each(|shape| add(&shape.shape, &mut rows));
        rows
    }

    /// Scrolling a list in a list used to end Cockpit.
    #[test]
    fn only_the_parts_in_view_are_laid_out() {
        let blocks = [
            "# Heading %",
            "Some *text* % with `code %` and a [link %][here].",
            "- item %\n  - inner %\n    1. deep %\n- last %",
            "3. third %\n4. fourth %",
            "Title %\n: definition %",
            "> [!NOTE]\n> alert %",
            // (with a list in it, the viewer would put all of the rest into its last item)
            "> quote %\n>\n> more %",
            "```rust\nlet n = %;\n```",
            "    code block %",
            "| head % | b |\n| --- | --- |\n| cell % | d |",
            "---",
            "## [Second %]",
            "Underlined %\n---",
            "<p>\nhtml %\n</p>",
            "- [x] done %",
            "[^%]: note %",
            // (where it leads was said first in the first of these)
            "See [this] %.\n\n[this]: https://%.test/",
        ];
        // Every block is after every other one once, as their number is a prime.
        let steps = (1..blocks.len()).flat_map(|step| (0..blocks.len()).map(move |n| n * step));
        let texts = steps.enumerate().map(|(n, block)| {
            let block = blocks[block % blocks.len()];
            block.replace('%', &format!("no{n}")) + "\n\n"
        });
        let text = texts.collect::<String>()
            + "[here]: https://x.test/ 'x'\n[second no11]: https://y.test/\n";

        // (some of them belong to the one before)
        for (size, count) in [(0, 201), (PART_SIZE, 2)] {
            let ctx = egui::Context::default();
            let loader = Loader::install(&ctx);
            let mut cache = Default::default();
            let mut document = Document::new(&ctx, &loader, &text, Origin::Folder(Path::new("/")));
            document.parts = split(&text, size).unwrap();
            assert_eq!(document.parts.len(), count);
            // It looks as if the viewer had got the whole text.
            let whole = frame(&ctx, 30_000.0, 0.0, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    egui_commonmark::CommonMarkViewer::new().show(ui, &mut cache, &text);
                });
            });
            let parts = frame(&ctx, 30_000.0, 0.0, |ui| {
                document.lay_out(ui, ("whole", size));
            });
            assert_eq!(whole.len(), parts.len());
            for (one, other) in whole.iter().zip(&parts) {
                assert_eq!(one.0, other.0);
                assert!(one.1.distance(other.1) < 0.5, "{one:?} {other:?}");
            }
            // The end can be reached at once. (egui gets there in the frame after the next one.)
            let steps = [-1e6, 0.0, 0.0].map(|down| {
                frame(&ctx, 500.0, 0.0, |ui| {
                    let at_once = egui::style::ScrollAnimation::none();
                    ui.scroll_with_delta_animation(vec2(0.0, down), at_once);
                    document.lay_out(ui, ("end", size));
                })
            });
            let last = |texts: &[(String, _)]| texts.last().unwrap().0.clone();
            assert_eq!(last(&steps[2]), last(&whole));
            // Everything stays where it is while scrolling.
            let places: HashMap<_, _> = whole.iter().map(|(text, at)| (text, at.y)).collect();
            document.laid_out = None;
            let (mut seen, mut links) = (HashSet::new(), HashMap::new());
            let mut last = f32::NAN;
            for step in 0..1_000 {
                let mut all = false;
                let texts = frame(&ctx, 500.0, 200.0, |ui| {
                    all = document.lay_out(ui, ("part", size))
                });
                assert_eq!(all, step == 0);
                let numbered = texts.iter().filter(|(text, _)| text.contains("no"));
                let offsets: Vec<_> = numbered.map(|(text, at)| places[text] - at.y).collect();
                assert!(
                    offsets.iter().all(|o| (o - offsets[0]).abs() < 0.5),
                    "{texts:?}"
                );
                // (what is selected or pressed is known by its number)
                ctx.viewport(|viewport| {
                    let widgets = &viewport.prev_pass.widgets;
                    let drawn: Vec<_> = widgets
                        .layer_ids()
                        .flat_map(|layer| widgets.get_layer(layer))
                        .filter(|widget| widget.sense == egui::Sense::click())
                        .collect();
                    // (and only some of them are drawn)
                    assert!(all || size > 0 || drawn.len() < 12, "{}", drawn.len());
                    for link in drawn {
                        let place = link.rect.top() + offsets[0];
                        let known = links.entry(link.id).or_insert(place);
                        assert!((*known - place).abs() < 0.5, "{link:?}");
                    }
                });
                seen.extend(texts.into_iter().map(|(text, _)| text));
                if step > 10 && offsets[0] == last {
                    break;
                }
                last = offsets[0];
            }
            assert_eq!(seen.len(), places.len());
            assert!(links.len() > 24);
            // (the number stays the same, too: each of them has a line of its own)
            let mut places: Vec<f32> = links.into_values().collect();
            places.sort_by(f32::total_cmp);
            assert!(places.windows(2).all(|two| two[1] - two[0] > 1.0));
            // With another width all of it moves.
            let mut all = false;
            frame(&ctx, 500.0, 0.0, |ui| {
                ui.set_max_width(300.0);
                all = document.lay_out(ui, ("part", size));
            });
            assert!(all);
        }
    }

    /// The viewer lets everything below something that is too wide run out of the view as well.
    #[test]
    fn what_is_too_wide_changes_nothing_below_it() {
        let ctx = egui::Context::default();
        let loader = Loader::install(&ctx);
        let words = "word ".repeat(100);
        let [head, line] = ["| head ", "| --- "].map(|cell| cell.repeat(60));
        let text = format!("{words}\n\nfirst\n\n{head}|\n{line}|\n\n{words}\n\nsecond");
        let mut document = Document::new(&ctx, &loader, &text, Origin::Folder(Path::new("/")));
        document.parts = split(&text, 0).unwrap();
        let texts = frame(&ctx, 2_000.0, 0.0, |ui| {
            document.lay_out(ui, "x");
        });
        let at = |name: &str| {
            let all = texts.iter().filter(|(text, _)| text == name);
            all.map(|(_, at)| at.y).collect::<Vec<_>>()
        };
        let words = at(words.trim());
        assert_eq!(at("first")[0] - words[0], at("second")[0] - words[1]);
    }

    /// Only the whole text tells what these are.
    #[test]
    fn footnotes_stay_with_their_text() {
        for (text, count) in [
            ("a[^1]\n\nb\n\n[^1]: c", 1),
            ("a[^1]\n\nb\n\n[^2]: c", 3),
            ("a[1]\n\nb\n\n[1]: c", 2),
        ] {
            assert_eq!(split(text, 0).unwrap().len(), count, "{text}");
        }
    }

    /// All texts of a short document, and how many parts it has.
    fn shown(text: &str) -> (Vec<String>, usize) {
        let ctx = egui::Context::default();
        let loader = Loader::install(&ctx);
        let mut document = Document::new(&ctx, &loader, text, Origin::Folder(Path::new("/")));
        let texts = frame(&ctx, 500.0, 0.0, |ui| {
            document.lay_out(ui, "x");
        });
        let texts = texts.into_iter().map(|(text, _)| text).collect();
        (texts, document.parts.len())
    }

    /// The viewer would leave out what follows such a quote, or end Cockpit.
    #[test]
    fn nothing_after_a_quote_gets_lost() {
        let table = "> | a |\n> |---|\n> | b |\n";
        for (rest, texts, count) in [
            ("", &["line", "a", "b"][..], 1),
            ("\n- c\n- d", &["line", "a", "b", "c", "d"], 2),
            ("\n---\n\nc", &["line", "a", "b", "line", "c"], 2),
            (">\n> c\n\n> d", &["line", "a", "b", "c", "line", "d"], 2),
            ("\n| c |\n|---|\n\nd", &["line", "a", "b", "c", "d"], 2),
        ] {
            let text = table.to_owned() + rest;
            assert_eq!(
                shown(&text),
                (texts.iter().map(|t| t.to_string()).collect(), count)
            );
        }
        // Items and definitions there would take the start of the next quote or table away.
        for (text, texts, count) in [
            (
                "> t\n> : d\n\n>\n\n- [!NOTE]\n- b",
                "line t d line [ !NOTE ] b",
                2,
            ),
            (
                "> t\n> : d\n\n> |a|\n> |-|\n>\n> - [!NOTE]\n> - b",
                "line t d line a [ !NOTE ] b",
                2,
            ),
            (
                "> - a\n\n>\n\n|b|\n|-|\n\nc\n\n- d\n- e",
                "line a line b c d e",
                2,
            ),
            ("> - a\n\n> [!TIP]\n> b", "line a line \u{1f4a1} Tip b", 2),
            ("> - a\n\n|b|\n|-|", "line a b", 2),
            ("- > - a\n\nb", "line a b", 1),
            // (with a line break in between, it isn't the next)
            ("- > |a|\n  > |-|\n\n  |b|\n  |-|", "line a b", 1),
            // (a list in an item doesn't belong to the quote, and none of the item's either)
            ("- a\n  > - b\n\n  > c", "a line b line c", 1),
            (
                "- a\n  - b\n\n  > - c\n\n> - |d|\n>   |-|",
                "a b line c line d",
                1,
            ),
        ] {
            let (all, parts) = shown(text);
            assert_eq!((&*all.join(" "), parts), (texts, count), "{text}");
        }
        // Where something else goes on after the quote, there can't be another part.
        let is_source = |text: &str| split_up(text, |_| None).is_none();
        for text in [
            "- > | a |\n  > |---|\n\n  b\n\n  - c\n- d",
            "- > t\n  > : d\n\n  > b",
            "> - | a |\n>   |---|\n>\n> > b\n>\n> c\n\n- d",
            "> > | a |\n> > |---|\n\nb",
            "a[^1]\n\n> | b |\n> |---|\n\n[^1]: c",
            "a[^1]\n\n> - b\n\n> c\n\n[^1]: d",
            "> > - a\n>\n> |b|\n> |-|",
            "> > t\n> > : d\n>\n> >\n>\n> - [!NOTE]\n> - b",
            "|a|\n|-|\n\n> > - b\n>\n> > c",
            // the definition ends in the quote, and so does what the item waits for
            "t\n: > |a|\n  > |-|\n  >\n  > t\n  > : d\n\nb",
            "> t\n> : d\n>\n> > - a\n>\n> ---\n>\n> > b",
        ] {
            assert!(is_source(text), "{text}");
            assert_eq!(shown(text).1, 1);
        }
        for text in [
            "> > a\n>\n> | b |\n> |---|\n\nc",
            "- | a |\n  |---|\n\nb",
            "> > - a\n>\n> b\n>\n> > c",
            "a[^1]\n\n> - b\n\nc\n\n> d\n\n[^1]: e",
            "- > - a\n  > - b\n- > - c\n\n  |d|\n  |-|",
        ] {
            assert!(!is_source(text), "{text}");
        }
    }

    #[test]
    fn tables_with_very_many_cells_are_shown_as_source() {
        let shown = |text: &str| split_up(text, |_| None).is_some();
        // Three thousand bytes that took half a gigabyte.
        let (head, line) = ("|a".repeat(362), "|-".repeat(362));
        let table = format!("{head}\n{line}\n{}\n", "b\n".repeat(724));
        let started = Instant::now();
        for text in [
            table.clone(),
            table.replace('\n', "\r\n"),
            table.replace('\n', "\r"),
            table.replace("b\n", "--\n"),
            table.replace("b\n", "|-|\n"),
            table.replace("|-", "|<b>-</b>"),
            format!("> {}", table.trim().replace('\n', "\n> ")),
            table.repeat(80),
        ] {
            assert!(!shown(&text), "{}", &text[..20]);
        }
        assert!(started.elapsed().as_secs() < 5);
        for (rows, is_shown) in [(999, true), (1_000, false)] {
            let (head, line) = ("|a".repeat(100), "|:-:".repeat(100));
            let text = format!("{head}\n{line}\n{}", "b\n".repeat(rows));
            assert_eq!(shown(&text), is_shown, "{rows}");
        }
        for (text, most) in [
            ("|a|b|\n|-|-|\n|c|d|", 4),
            ("a|b\n-|:\n--\nc\n\nd", 6),
            ("> a|b\r\n> -|-\r\n> c\r\n>\r\n> d\r\n", 4),
            ("a|b\r\t-|-\rc\r\rd", 4),
            ("a\n---\nb", 2),
            ("a | b", 0),
        ] {
            assert_eq!(cells(text), most, "{text}");
        }
    }

    #[test]
    fn long_titles_of_links_are_shown_as_source() {
        let shown = |text: &str| split_up(text, |_| None).is_some();
        // The parser needed minutes for these.
        let started = Instant::now();
        for start in ["[a](u \"", "[a](u '", "[a](u (", "[a](\nu\n\"", "[a](<u>\""] {
            for line in ["a\n", "a\r\n", "\\\"\\'\\)\n", "> a\n"] {
                let lines = line.repeat(200_000 / line.len());
                assert!(!shown(&format!("{start}{lines}x\")")), "{start}{line}");
            }
        }
        // Each time, it goes through what is between the link and its title as well.
        for title in ["\"", "'", "("] {
            let lines = "a\n".repeat(3_000);
            for address in [
                "*_".repeat(100_000) + " ",
                format!("<{}>", "*_".repeat(100_000)),
                "\n> ".to_owned() + &"*_".repeat(100_000) + "\n> ",
                "*_".repeat(100_000) + "\x0c",
                "*_".repeat(100_000) + "\x0b",
            ] {
                assert!(!shown(&format!("> [a]({address}{title}{lines}x{title})")));
            }
        }
        // It looks for the end of the title behind the paragraph, too.
        let text = format!("[a](u \"{}\n{}", "*a ".repeat(20_000), "\n".repeat(60_000));
        assert!(!shown(&text));
        // The parser goes on behind the first backslash of a line, and a `>` behind four blanks is a word.
        let lines = "a\n".repeat(120_000);
        for title in [
            format!("a\n\\\\\"{lines}x"),
            format!("a\n    >\n{lines}z"),
            format!("a\n\t>\n{lines}z"),
            format!("a\n    >\n{}\n{lines}x", "*_".repeat(60_000)),
        ] {
            assert!(!shown(&format!("[a](u \"{title}\")")));
        }
        assert!(started.elapsed().as_secs() < 30); // (on a busy computer)
        // What follows a link in quotation marks isn't its title, also behind a `>`.
        let entries = (0..1_250).map(|n| format!("- [Entry {n}](docs/{n}.md)\n"));
        let list = "- [Mail](mail.md) uses \"Name <me@example.org>\"\n".to_owned();
        assert!(shown(&(list + &entries.collect::<String>())));
        // Many short ones are fine, and so is one without an end in a usual text.
        assert!(shown(&"[a](u \"a\nb\") (a) 'b' \"c\"\n".repeat(9_000)));
        let text = "A [link](u) \"with a line\nor two.\n\n".repeat(7);
        assert!(shown(&(text + &"Some words.\n\n".repeat(15_000))));
        let picture = "AB+/12".repeat(20_000);
        let text = format!("![x](data:image/png;base64,{picture}==)\n\n'Tis a picture.\n");
        assert!(shown(&(text + &"Some words.\n\n".repeat(9_000))));
        for (text, looks) in [
            // (the ends of the lines, and what is before each: two for all but words and spaces)
            ("[a](u \"b\nc\")", 8),
            ("[a](<u> \"b\nc\")", 12),
            ("[a](u \"b\nc\nd\")", 8 + 10),
            ("[a](u \"b\r\nc\")", 8 + 10),
            ("[a](u \"b\n\nc\nd\")", 8 + 10 + 10),
            ("[a](u \"b\\\"\nc\")", 12),
            ("[a](\r\nu\r\n'b\nc')", 16),
            ("[a](u (b\nc)\nd", 8),
            ("[a](u) (b\nc)", 0),
            ("[a](u)\n\n\n\n\n(b\nc)", 0),
            ("[a](u\"b\nc)", 0),
            ("a \"b\nc\"", 0),
            ("[a](u \"", 0),
            ("[a](u*v \"b\nc\")", 10),
            ("[a](u/+=v \"b\nc\")", 8),
            ("[a](<u v>\"b\nc\")", 12),
            ("[a](u\x0b\"b\nc\")", 10),
            ("[a](u\x0c\"b\nc\")", 10),
            ("[a](x](y) \"b\nc\")", 14),
            ("[a](*\n[b](u \"b\nc\")", 8),
            ("[a](\n> > \"b\nc\")", 14),
            ("[a](\n> <u \"b\nc\")", 14),
            ("[a](u\\) \"b\nc\")", 12),
            ("[a](u) uses \"b\nc\"", 0),
            ("[a](<u v\n> \"b\nc\")", 0),
            // (behind the start of a line with backslashes, and where `>` is no mark)
            ("[a](u \"b\n\\\\\"\nc\")", 8 + 16),
            ("[a](u \"b\n    >\nc\nd\")", 8 + 12 + 14),
            ("[a](u \"b\n >   >\nc\nd\")", 8 + 14 + 14),
        ] {
            assert_eq!(title_looks(text), looks, "{text}");
        }
    }

    /// Between the press and the release, the text can be written anew.
    #[test]
    fn a_click_never_opens_another_link() {
        let dir = tempfile::tempdir().unwrap();
        let origin = Origin::Folder(dir.path());
        // The first part ends before the first link, unless the picture gets shorter.
        let pad = "x".repeat(4_071);
        let text =
            format!("[pad]: {pad}\n\n![x](p.png)\n\n[A](https://a.test/)\n\n[B](https://b.test/)");
        for is_new in [false, true] {
            let ctx = egui::Context::default();
            let loader = Loader::install(&ctx);
            let mut document = Document::new(&ctx, &loader, &text, origin);
            assert_eq!(document.parts.len(), 2);
            let mut texts = Vec::new();
            for _ in 0..3 {
                texts = frame(&ctx, 500.0, 0.0, |ui| {
                    document.lay_out(ui, "x");
                });
            }
            let at = texts.iter().find(|(text, _)| text == "A").unwrap().1 + vec2(3.0, 5.0);
            let mut opened = Vec::new();
            for pressed in [true, false] {
                let button = egui::PointerButton::Primary;
                let modifiers = Default::default();
                let input = egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(at),
                        egui::Event::PointerButton {
                            pos: at,
                            button,
                            pressed,
                            modifiers,
                        },
                    ],
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    document.lay_out(ui, "x");
                });
                output.textures_delta.clear();
                for command in output.platform_output.commands {
                    if let egui::OutputCommand::OpenUrl(open) = command {
                        opened.push(open.url);
                    }
                }
                let started = Instant::now();
                while is_new && matches!(document.pictures[0].state, State::Loading) {
                    assert!(started.elapsed().as_secs() < 20);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    document.take_found(&text, origin);
                }
            }
            let usual = ["https://a.test/"];
            assert_eq!(opened, if is_new { &[][..] } else { &usual[..] });
        }
    }

    #[test]
    fn very_many_pictures_do_not_fill_the_memory() {
        // Those of a part are loaded together.
        let lists: Vec<_> = (0..128)
            .map(|n| format!("{} ![](https://x.test/{n}.png)\n\n", ["-", "+"][n % 2]))
            .collect();
        let mut number = 0;
        let parts = split_up(&lists.concat(), |_| {
            number += 1;
            Some(number - 1)
        });
        let parts = parts.unwrap();
        assert_eq!(parts.len(), 128 / PART_PICTURES);
        let pictures = |part: &Part| part.text.matches(SCHEME).count();
        assert!(parts.iter().all(|part| pictures(part) == PART_PICTURES));
        // If there are too many in one, they are smaller.
        let mb = 1024 * 1024;
        let tall = ([1024, 4096], 4096);
        for (pictures, limit, times) in [
            (vec![], 0, 0),
            (vec![tall; 16], 256 * mb, 0),
            (vec![tall; 17], 256 * mb, 1),
            (vec![tall; 128], 256 * mb, 2),
            (vec![([4000, 1000], 2049); 16], 256 * mb, 0),
            (vec![([4000, 1000], 2048); 16], 64 * mb, 0),
            (vec![([4000, 1000], 2049); 16], 128 * mb, 1),
            (vec![([0, 0], 0); 500], 256 * mb, 0),
            (vec![([u32::MAX, u32::MAX], u32::MAX); 500], mb, 6),
            (vec![([512, 512], 20_000); 500], 256 * mb, 4),
        ] {
            assert_eq!(halvings(&pictures, limit), times, "{pictures:?}");
        }
        assert_eq!([4, 6].map(|times| longer_side(20_000, times)), [256, 64]);
    }

    #[test]
    fn long_definitions_of_links_are_not_copied_very_often() {
        let texts = |text: &str| {
            let parts = split_up(text, |_| None)?;
            Some(parts.into_iter().map(|part| part.text).collect::<Vec<_>>())
        };
        let with = |blocks: String, spaces| format!("{blocks}[y]:{}u\n", " ".repeat(spaces));
        // Each of these quotes is a part of its own: 16 KB took 8 MB, and 256 KB two gigabytes.
        let quotes = ">- [y]\n\n".repeat(1_000);
        assert_eq!(texts(&with(quotes.clone(), 8_000)), None);
        let parts = texts(&with(quotes, 900)).unwrap();
        assert!(parts.len() == 1_000 && parts.iter().all(|part| part.contains("]: ")));
        // What the viewer can read as a whole stays one part.
        let text = with("[y]\n\n".repeat(20_000), 100_000);
        assert_eq!(texts(&text), Some(vec![text]));
    }

    #[test]
    fn quotes_that_only_look_like_alerts_are_shown() {
        let shown = |text: &str| shown(text).0;
        let tip = ["line", "\u{1f4a1}", "Tip", "a"];
        assert_eq!(shown("> [!TIP]\n> a"), tip);
        assert_eq!(shown("> [!TIP]\n>\n> - a"), tip);
        // (what else is in the same part doesn't matter)
        for quote in ["- b", "- b [!NOTE]", &"b_".repeat(100)] {
            assert_eq!(shown(&format!("> [!TIP]\n> a\n\n> {quote}"))[..4], tip);
        }
        let long = shown(&("> [!TIP]\n> ".to_owned() + &"[a ".repeat(100)));
        assert_eq!(long[..3], ["line", "\u{1f4a1}", "Tip"]);
        // This one ended Cockpit.
        assert_eq!(
            shown("> - [!NOTE]\n> - b"),
            ["line", "[", "!NOTE", "]", "b"]
        );
        // The viewer needed seconds for each frame of these.
        for start in [">".repeat(60_000), "> ".to_owned() + &"[^1]".repeat(60_000)] {
            let parts = split_up(&(start + "*[!NOTE]*\n\n[^1]: a"), |_| None).unwrap();
            assert!(parts[0].text.contains("[!NOTE]") && parts[0].no_alerts);
        }
    }

    #[test]
    fn pictures_are_numbered_and_never_named() {
        let text = "![a](one.png) <img alt='b \"]c' width=\"40\" src='https://x.test/2.png?a=1&amp;b=2'>\n\n\
                    ![no](ftp://x.test/3.png)\n\n<p align=center>\n  <IMG src=/4.png height=20px>\n</p>\n\n\
                    ![fake](cockpit-picture://7)\n";
        let mut images = Vec::new();
        let _ = rewrite(text, |image| {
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
        let shown = shown.unwrap();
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
        let started = Instant::now();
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
            document.parts[0].text,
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
        // Its server leads to another one: that is a new question, and a new text to lay out.
        document.laid_out = Some(400.0);
        let (out, _) = document.found.get_or_insert_with(channel);
        let to = Address::parse("https://cdn.test/b.png").unwrap();
        out.send((1, Outcome::Moved(to))).unwrap();
        document.take_found(text, origin);
        assert_eq!(document.web().hosts, ["cdn.test"]);
        assert_eq!(document.web().waiting, 1);
        assert!(document.laid_out.is_none());
        // Once the size of a picture is known, everything below it moves.
        document.laid_out = Some(400.0);
        let (out, _) = document.found.get_or_insert_with(channel);
        let file = File {
            path: dir.path().join("a.png"),
            modified: None,
            size: [30, 20],
            _folder: None,
        };
        out.send((0, Outcome::File(file))).unwrap();
        document.take_found(text, origin);
        assert!(document.laid_out.is_none());
        document.pictures[0].wish = [Some(60.0), None];
        assert_eq!(document.pictures[0].shown_size([30, 20]), vec2(60.0, 40.0));
    }

    /// The viewer writes all blocks of an item, or of a footnote, into one line. Paragraphs ran together, and
    /// what comes after a code block was out of view.
    #[test]
    fn every_block_in_a_list_starts_a_new_line() {
        for text in [
            "- one\n\n  two\n\n  three\n- four",
            "- one\n\n  ```sh\n  two\n  ```\n\n  three\n- four",
            "1. one\n   ```sh\n   two\n   ```\n   three\n2. four",
            "- ```\n  one\n  ```\n  ```\n  two\n  ```\n\n  ```\n  three\n  ```\n- four",
            "- one\n\n      two\n\n  three\n\n  four",
            "- one\n\n  # two\n\n  three\n\n  four",
            "- one\n\n  |two|\n  |-|\n  |three|\n\n  four",
            "> - one\n>\n>   > two\n>   >\n>   > three\n>\n>   four",
            "- one\n  - two\n\n    ```\n    three\n    ```\n\n    four",
            "- one\n  - two\n\n  three\n\n  ```\n  four\n  ```",
            "- [ ] one\n\n  two *more* [link](x)\n- [x] three\n\n  ```\n  four\n  ```",
            "- one\n\n  > two\n  ```\n  three\n  ```\n\n  four",
            "- one\n\n  two\n  : x\n\n  three\n- four",
            "text[^1]\n\n[^1]: one\n\n    ```\n    two\n    ```\n\n    three\n\n    four",
            "- one\r\n\r\n  two\r\n\r\n  three\r\n- four",
            "- one\r\r  two\r\r  three\r- four",
        ] {
            let rows = rows(text);
            let mut last = 0.0;
            for word in ["one", "two", "three", "four"] {
                let found = rows.iter().filter(|(text, _)| text.starts_with(word));
                let [(_, at)] = *found.collect::<Vec<_>>() else {
                    panic!("{word} in {text:?}: {rows:?}");
                };
                let in_view = at.left() >= 0.0 && at.right() <= 400.0;
                assert!(at.top() >= last && in_view, "{word} in {text:?}: {rows:?}");
                last = at.bottom();
            }
        }
        // (a rule goes through the whole view)
        let mut rows = rows("- one\n\n  ---\n\n  two");
        rows.retain(|(text, _)| ["one", "line", "two"].contains(&text.as_str()));
        let [(_, one), (_, line), (_, two)] = rows[..] else {
            panic!("{rows:?}");
        };
        assert!(line.width() > 350.0 && two.right() < 400.0, "{rows:?}");
        assert!(
            one.bottom() <= line.top() && line.bottom() <= two.top(),
            "{rows:?}"
        );
    }

    /// An empty line stays one, also in a list.
    #[test]
    fn blocks_in_a_list_are_as_far_apart_as_in_the_file() {
        let gap = |text| {
            let rows = rows(text);
            let top = |word| rows.iter().find(|(text, _)| text == word).unwrap().1.top();
            top("two") - top("one")
        };
        let line = gap("- one\n- two");
        assert!((gap("- one\n\n  two") - 2.0 * line).abs() < 6.0);
        let code = gap("- one\n  ```\n  two\n  ```");
        assert!((gap("- one\n\n  ```\n  two\n  ```") - code - line).abs() < 6.0);
        assert!(code < 2.0 * line);
    }

    /// egui 0.36 moves all that follows a word like that to the left, out of view.
    #[test]
    fn a_long_word_moves_nothing_out_of_view() {
        let long = "https://example.test/".to_owned() + &"x".repeat(80);
        for text in [
            format!("**Some** words {long} and more words after it, some of them in the next line"),
            format!("- *Some* words {long} and more words after it, some of them in the next line"),
            format!(
                "*Some* words\u{2009}{long} and more words after it, some of them in the next line"
            ),
            // (a line can end after each of these)
            format!("*Some* 言葉{long} and more words after it, some of them in the next line"),
            format!("*Some* 言葉。{long}言葉 {long} and more words after it"),
            // (but not here)
            format!(
                "*Some* words https://example.test/ https://{} {long}",
                "example.言.".repeat(10)
            ),
            format!("*Some* words a-word-that-is-too-long\\ {long} and more words after it"),
            format!(
                "*Some* words\\\\ {long} and more words after it, some of them in the next line"
            ),
            // (cells and items are different in a quote)
            format!("> |a|b|\n> |-|-|\n> |some name|see https://example.test/ {long} and more|"),
            format!("> - some words https://example.test/ {long} and more words after it"),
            // These start at the left, where it is right as it is.
            format!("Some words https://example.test/ {long} and more words after it"),
            format!("**Some words https://example.test/ {long}** and more words after it"),
        ] {
            let rows = rows(&text);
            assert!(rows.iter().all(|(_, at)| at.left() >= 0.0), "{rows:?}");
            let shown = rows.into_iter().map(|(text, _)| text).collect::<String>();
            assert!(shown.contains(&long), "{shown}");
        }
        // With large letters, shorter words are too wide as well.
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style
                .text_styles
                .get_mut(&egui::TextStyle::Body)
                .unwrap()
                .size = 24.0;
        });
        for before in ["- ", "- one\n\n  ", "1. - ", "**W** ", "- *W* "] {
            let text = format!("{before}WWWW iiiiiiiiiiiiii WWWWWWWWWWWW iiii WWWWWWWWWWWW");
            let rows = rows_in(&ctx, 225.0, &text);
            assert!(rows.iter().all(|(_, at)| at.left() >= 0.0), "{rows:?}");
        }
    }

    #[test]
    fn what_the_viewer_gets_says_the_same() {
        for (text, better) in [
            // Nothing is missing in these.
            (
                "one\n\ntwo\n\n```\nthree\n```\n\n> four\n>\n> five\n\n---",
                None,
            ),
            (
                "- one\n  - two\n- three\n  four\n\n1. five  \n   six\\\n   seven",
                None,
            ),
            ("- # one\n- > two\n- ---\n- one\n  # two\n  - three", None),
            ("- one\n  *two*\n  [three](x)\n  `four`", None),
            (
                "- one\n  *two*\n  ```\n  three\n  ```",
                Some("- one\n  *two*\n  #\n  ```\n  three\n  ```"),
            ),
            (
                "- one\n  - two\n  ```\n  three\n  ```\n  four",
                Some("- one\n  - two\n  #\n  ```\n  three\n  ```\n  #\n  four"),
            ),
            (
                "- one\n  > two\n  ```\n  three\n  ```\n  |four|\n  |-|\n  ---",
                Some(
                    "- one\n  #\n  > two\n  #\n  ```\n  three\n  ```\n  #\n  |four|\n  |-|\n  #\n  ---",
                ),
            ),
            (
                "- ```\n  one\n  ```\n\n      two\n\n  three",
                Some("- ```\n  one\n  ```\n\n     #\n     #\n      two\n\n  #\n  #\n  three"),
            ),
            (
                "- one\n\n\t\ttwo\n\n\tthree",
                Some("- one\n\n\t#\n\t#\n\t\ttwo\n\n\t#\n\t#\n\tthree"),
            ),
            // (this is code, too)
            ("- one\n\n\t  two", Some("- one\n\n\t #\n\t #\n\t  two")),
            (
                "- ```\n  one\n  ```\n  \\* two",
                Some("- ```\n  one\n  ```\n  #\n  \\* two"),
            ),
            (
                "- one\\\n\n  ```\n  two\n  ```",
                Some("- one\\\n\n  #\n  #\n  ```\n  two\n  ```"),
            ),
            ("- one\n\n  two", Some("- one\n\n  #\n  #\n  two")),
            (
                "- one\r\n  ***\r\n\r\n  two",
                Some("- one\r\n  #\n  ***\r\n\r\n  #\n  #\n  two"),
            ),
            (
                "- one\r  ***\r\r  two",
                Some("- one\r  #\n  ***\r\r  #\n  #\n  two"),
            ),
            ("- one\n  ***\n  two", Some("- one\n  #\n  ***\n  #\n  two")),
            // After these, the viewer starts new lines by itself.
            ("[^1]: one\n\ntwo[^1]\n\nthree", None),
            (
                "[^1]: one\n\n    - two\n\n    three\n\n    four\n\nfive[^1]",
                None,
            ),
            (
                "- one\n\n  two\n  : three\n\n  four\n- five\n  - six\n\n    seven",
                Some(
                    "- one\n\n  #\n  #\n  two\n  : three\n\n  four\n- five\n  - six\n\n    #\n    #\n    seven",
                ),
            ),
            // Code stays as it is, and so does what a link or a picture is called.
            ("`one a-word-that-is-too-long`", None),
            ("[one a-word-that-is-too-long](x)", None),
            ("![one a-word-that-is-too-long](x)", None),
            // No line ends at this space, but between these characters.
            (
                "*-* one\u{a0}a-word-that-is-too-long",
                Some("*-*&#32;one\u{a0}a-word-that-is-too-long"),
            ),
            ("*-* one two-words short-ones", None),
            ("*-* one twelve-chars言葉", None),
            ("*-* one twelve-chars two", None),
            ("> one\n\n- two a-word-that-is-too-long", None),
            // (nor within a flag, or a letter with its accent)
            ("*-* \u{1f1e9}\u{1f1ea}言.a-word-that-is-too-long", None),
            ("*-* one \u{301}a-word-that-is-too-long two-words", None),
            ("*-* ❤\u{fe0f}言.a-word-that-is-too-long", None),
            ("**x**❤\u{fe0f}言.a-word-that-is-too-long", None),
            // (nor within a word)
            ("**x**hello言.a-word-that-is-too-long", None),
            (
                "*-* one hello言.a-word-that-is-too-long",
                Some("*-* one&#32;hello言.a-word-that-is-too-long"),
            ),
            // The order would be another one.
            ("*-* one לא a-word-that-is-too-long", None),
            (
                "*-* one 言.言.言.言.言.言.言.言",
                Some("*-* one&#32;言.言.言.言.言.言.言.言"),
            ),
            (
                "*-* one thirteen-char two",
                Some("*-* one&#32;thirteen-char&#32;two"),
            ),
            (
                "*-* one two a-word-that-is-too-long a 言葉 four 言 five",
                Some("*-* one two&#32;a-word-that-is-too-long a 言葉&#32;four 言&#32;five"),
            ),
            (
                "*-* one\u{2009}a-word-that-is-too-long言葉a-word-that-is-too-long",
                Some("*-* one&#8201;a-word-that-is-too-long言&#33865;a-word-that-is-too-long"),
            ),
            (
                "*-* one\u{a0}言。a-word-that-is-too-long",
                Some("*-* one&#160;言。a-word-that-is-too-long"),
            ),
            (
                "*-*\n\n    one a-word-that-is-too-long\n\n*-* one a-word-that-is-too-long",
                Some(
                    "*-*\n\n    one a-word-that-is-too-long\n\n*-* one&#32;a-word-that-is-too-long",
                ),
            ),
            // What starts at the left needs nothing, but what comes after it does.
            ("one a-word-that-is-too-long", None),
            ("# **one a-word-that-is-too-long**", None),
            ("one  \ntwo a-word-that-is-too-long", None),
            (
                "one a-word-that-is-too-long\ntwo a-word-that-is-too-long",
                Some("one a-word-that-is-too-long\ntwo&#32;a-word-that-is-too-long"),
            ),
            (
                "- one a-word-that-is-too-long\n- [ ] two a-word-that-is-too-long\n- - *three a-word-that-is-too-long*",
                Some(
                    "- one a-word-that-is-too-long\n- [ ] two&#32;a-word-that-is-too-long\n- - *three a-word-that-is-too-long*",
                ),
            ),
            (
                "> - one a-word-that-is-too-long\n> - two\n>\n>   three a-word-that-is-too-long",
                Some(
                    "> - one&#32;a-word-that-is-too-long\n> - two\n>\n>   #\n>   #\n>   three a-word-that-is-too-long",
                ),
            ),
            (
                "> - one a-word-that-is-too-long\n>\n> two a-word-that-is-too-long",
                Some("> - one&#32;a-word-that-is-too-long\n>\n> two a-word-that-is-too-long"),
            ),
            (
                "> - one a-word-that-is-too-long\n>\n> - two a-word-that-is-too-long",
                Some("> - one&#32;a-word-that-is-too-long\n>\n> - two&#32;a-word-that-is-too-long"),
            ),
            (
                "|one|two|\n|-|-|\n|three|four a-word-that-is-too-long|",
                None,
            ),
            (
                "> |one|two|\n> |-|-|\n> |three|four a-word-that-is-too-long|",
                Some("> |one|two|\n> |-|-|\n> |three|four&#32;a-word-that-is-too-long|"),
            ),
            (
                "- one\n\n  two a-word-that-is-too-long",
                Some("- one\n\n  #\n  #\n  two a-word-that-is-too-long"),
            ),
            (
                "one[^1]\n\n[^1]: one a-word-that-is-too-long",
                Some("one[^1]\n\n[^1]: one&#32;a-word-that-is-too-long"),
            ),
            (
                "[one a-word-that-is-too-long] a-word-that-is-too-long\n\n[one a-word-that-is-too-long]: x",
                Some(
                    "[one a-word-that-is-too-long]&#32;a-word-that-is-too-long\n\n[one a-word-that-is-too-long]: x",
                ),
            ),
            (
                "*-* one a-word-that-is-too-long\ta-word-that-is-too-long",
                Some("*-* one&#32;a-word-that-is-too-long&#9;a-word-that-is-too-long"),
            ),
            // (one backslash is itself, two are one)
            (
                "*-* one\\ a-word-that-is-too-long a-word-that-is-too-long",
                Some("*-* one&#92;&#32;a-word-that-is-too-long&#32;a-word-that-is-too-long"),
            ),
            (
                "*-* one\\\\ a-word-that-is-too-long",
                Some("*-* one\\\\&#32;a-word-that-is-too-long"),
            ),
            // Where that would be the start of an emphasis or an address, the rest still helps.
            (
                "- *-* one * a-word-that-is-too-long* two\n\n  three",
                Some("- *-* one * a-word-that-is-too-long* two\n\n  #\n  #\n  three"),
            ),
            (
                "- *-* one<two:three, a-word-that-is-too-long>\n\n  four",
                Some("- *-* one<two:three, a-word-that-is-too-long>\n\n  #\n  #\n  four"),
            ),
            // The same where a break would end the list.
            (
                "- *-* one a-word-that-is-too-long\n\n  [x]: y\n two",
                Some("- *-* one&#32;a-word-that-is-too-long\n\n  [x]: y\n two"),
            ),
        ] {
            assert_eq!(for_viewer(text).as_deref(), better, "{text:?}");
        }
    }

    #[test]
    fn a_heading_that_starts_a_part_stays_one() {
        let text = "word ".repeat(1_000) + "\n\n# head\n\n- one\n\n  two";
        let parts = split_up(&text, |_| None).unwrap();
        let headings: Vec<_> = parts.iter().map(|part| part.heading).collect();
        assert_eq!(headings, [false, true]);
        assert!(parts[1].text.contains("  #\n  two"));
    }

    #[test]
    fn what_takes_too_long_with_line_breaks_goes_without() {
        // (each line counts as much as the one with the most space in front)
        let space = " ".repeat(5_000) + &"\n".repeat(1_990);
        let text = format!("- a\n{space}\n  b\n\n  c\n\n  d");
        assert!(!takes_long(&text) && for_viewer(&text).is_none());
        let parts = split_up(&text, |_| None).unwrap();
        assert!(parts.iter().all(|part| !part.text.contains('#')));
    }
}
