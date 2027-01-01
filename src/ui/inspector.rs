//! Inspector (design doc 6.6): follows the focused panel's cursor unless pinned. Previews
//! images (fit / 1:1, zoom + pan, checkerboard for alpha, overview), text (bounded read,
//! line-ending aware, virtualized), embedded audio/video, documents and folders, plus properties.
//!
//! All filesystem work (stat, owner/group NSS lookups, MIME sniffing, reading text, listing
//! folders) happens on one long-lived worker thread per Inspector, fed by a channel. Only the
//! latest request matters: the worker drains its queue and keeps the newest, and every request
//! carries a generation tag so stale requests are skipped and stale results dropped. Each
//! request is keyed by (path, version); a newer key cancels the older one. Special files
//! (FIFOs, sockets, devices) are never opened: they get metadata only.

mod trim;

use crate::commands::{Action, CommandId};
use crate::config::InspectorDock;
use crate::fs::playlist::{self, Origin, Playlist};
use crate::fs::web::{Address, Fetched, WebAccess};
use crate::model::{Entry, EntryKind};
use crate::ui::assets::{Asset, AssetCache};
use crate::ui::audio_visual::{AudioView, ModuleView, TimeZoom, VisualKey};
use crate::ui::tips::Tip;
use crate::ui::{
    Shared, Theme, chrome, dialogs,
    markdown::{self, Document},
    menu::{self, Row},
    playlist_view::{ListView, Target},
    web_media::{self, Choice, Entry as WebEntry, Gate, Step, WebState},
};
use crate::workspace::{Destination, Workspace};
use egui::{
    Color32, FontId, Id, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2, pos2,
    scroll_area::ScrollBarVisibility, vec2,
};
use egui_phosphor::regular as ph;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Text files larger than this are not previewed as text.
pub const TEXT_MAX_FILE: u64 = 8 * 1024 * 1024;
/// Bytes of a text file that are read and shown.
pub const TEXT_READ_LIMIT: usize = 512 * 1024;
/// Bytes shown in the hex dump of binary files.
pub const HEX_LIMIT: usize = 4096;
/// Maximum children listed for a folder.
pub const FOLDER_LIMIT: usize = 5000;
/// Longest line (in chars) drawn in the text view; the rest is elided.
const MAX_DRAWN_COLS: usize = 4000;

#[derive(Default)]
pub struct InspectorState {
    pub pinned: Option<PathBuf>,
    /// Image zoom: image pixels → physical screen pixels (1.0 = actual size).
    pub zoom: f32,
    /// Offset of the image center from the view center, in points.
    pub pan: egui::Vec2,
    /// Fit-to-panel mode (false = manual zoom / 1:1).
    pub fit: bool,
    pub show_properties: bool,
    /// Hide the transparency checkerboard behind images.
    pub hide_checkerboard: bool,
    pub web: WebState,
    /// Loader / cache internals (opaque; public only so `..Default::default()` works).
    pub rt: InspectorRuntime,
    pub playback: Playback,
    pub model_view: super::model_preview::ViewState,
    /// Show 3D model files as text instead of the 3D preview (kept while browsing).
    pub model_source: bool,
}

#[derive(Default)]
pub struct Playback {
    trim: Option<trim::Trim>,
    /// Remembers whether the editor's Options drawer is expanded for this session.
    trim_options_open: bool,
    /// Survives file switches: recently shown and neighboring audio pictures.
    audio: crate::ui::audio_visual::AudioCache,
    picture: PictureTransition,
    zoom: TimeZoom,
    detail: crate::ui::audio_visual::DetailVisual,
    /// `ctx.input().time` of the last zoom/pan; the sharp window renders once it settles.
    zoom_changed: f64,
    detail_pixel_width: usize,
    follow_suspended: bool,
    visual_seek: Option<VisualSeek>,
    player: Option<crate::ui::media::Player>,
    /// The playlist on show.
    list: Option<ListView>,
    /// The player connects to the web.
    web: bool,
    midi_soundfont: String,
    playing: bool,
    volume: Option<f64>,
    seek: Option<f64>,
}

/// Keep the last actually displayed image and its crop during a cache miss.
#[derive(Default)]
struct PictureTransition {
    held: Option<(egui::TextureHandle, AudioView, TimeZoom)>,
    waiting: Option<(VisualKey, f64)>,
}

impl PictureTransition {
    /// Time left before a cold placeholder may show its spinner.
    fn spinner_delay(&mut self, key: &VisualKey, now: f64) -> Duration {
        let since = match &self.waiting {
            Some((waiting, since)) if waiting == key => *since,
            _ => {
                self.waiting = Some((key.clone(), now));
                now
            }
        };
        Duration::from_secs_f64((0.15 - (now - since)).max(0.0))
    }
}

/// Bridge the asynchronous player seek. A picture click also retains the window the user
/// clicked in for a short, finite transition to the normal centered position.
#[derive(Clone, Copy)]
struct VisualSeek {
    awaiting_from: Option<f64>,
    target: f64,
    issued: f64,
    origin: Option<TimeZoom>,
}

impl VisualSeek {
    fn position(&mut self, reported: f64, now: f64) -> f64 {
        // Until mpv catches up, keep showing the chosen time instead of bouncing back to
        // the old position. Fall back to the real clock if a decoder cannot seek exactly.
        let distance = (reported - self.target).abs();
        if self.awaiting_from.is_some_and(|from| {
            reported == from || (distance > now - self.issued && (reported - from).abs() < distance)
        }) {
            self.target
        } else {
            self.awaiting_from = None;
            reported
        }
    }

    fn glide(self, centered: TimeZoom, now: f64) -> Option<TimeZoom> {
        let origin = self.origin?;
        let t = ((now - self.issued) / 0.3).clamp(0.0, 1.0);
        if t >= 1.0 {
            return None;
        }
        let mut window = centered;
        window.pan((origin.start - centered.start) * (1.0 - t * t * (3.0 - 2.0 * t)));
        Some(window)
    }
}

impl Playback {
    /// Return whether the command resumed a manual pan, so the preference stays enabled.
    pub fn resume_follow(&mut self) -> bool {
        if let Some(trim) = &mut self.trim {
            trim.resume_follow()
        } else {
            std::mem::take(&mut self.follow_suspended)
        }
    }

    fn stop(&mut self) {
        self.player = None;
        self.web = false;
        self.seek = None;
        self.visual_seek = None;
    }

    /// The player for a file or web address, which starts if there is none yet. `web` holds the
    /// servers that a file leads to, once the user agreed to them.
    fn start(
        &mut self,
        ctx: &egui::Context,
        sh: &Shared,
        path: &Path,
        video: bool,
        web: Option<&[String]>,
    ) -> &crate::ui::media::Player {
        self.web = web.is_some();
        let volume = *self.volume.get_or_insert(70.);
        self.player.get_or_insert_with(|| {
            let options = crate::ui::media::StartOptions {
                soundfont: sh.cfg.midi_soundfont.as_str().into(),
                video,
                playing: self.playing,
                volume,
                graphics_card: sh.cfg.inspector_graphics_card,
                web: web.is_some(),
                hosts: web.unwrap_or_default().to_vec(),
            };
            crate::ui::media::Player::start(ctx, path.into(), options)
        })
    }

    fn switch_file(&mut self, keep_playing: bool, keep_view: bool, follow_playhead: bool) {
        if self.trim.take().is_some() {
            self.audio.cancel_unfinished();
            self.playing = false;
        }
        self.visual_seek = None;
        if keep_view {
            if follow_playhead && !self.follow_suspended && self.zoom.zoomed() {
                self.zoom.reset_to_start();
            }
            self.zoom_changed = 0.0;
        } else {
            self.follow_suspended = false;
            self.zoom = Default::default();
        }
        self.detail = Default::default();
        self.list = None;
        self.stop();
        if !keep_playing {
            self.playing = false;
        }
    }
}

impl InspectorState {
    /// Show a web address until it is closed. Nothing connects before the user agrees.
    pub fn open_web(&mut self, address: Address) {
        self.cancel_trim();
        self.playback.switch_file(false, false, false);
        self.playback.audio.cancel_unfinished();
        self.rt.load = None;
        self.rt.alt_load = None;
        self.web.open(address);
    }

    fn close_web(&mut self) {
        self.web.close();
        self.playback.switch_file(false, false, false);
        self.rt.load = None;
        self.rt.alt_load = None;
    }

    pub fn preview_kind(&self) -> Option<&'static str> {
        let data = self.rt.load.as_ref()?.slot.lock().ok()?;
        Some(match &data.as_ref()?.content {
            Content::Font(_) => "font",
            Content::Image => "image",
            Content::Model(_) => "model",
            Content::Text(_) => "text",
            Content::Media(_) => "media",
            Content::Playlist(_) => "playlist",
            Content::Preview { .. } => "document",
            Content::Hex { .. } => "hex",
            Content::Folder { .. } => "folder",
            Content::Unsupported { .. } => "unsupported",
        })
    }
    pub fn content_bytes(&self) -> u64 {
        [&self.rt.load, &self.rt.alt_load]
            .into_iter()
            .flatten()
            .filter_map(|load| load.slot.lock().ok())
            .filter_map(|data| data.as_ref().map(|data| data.content.estimated_bytes()))
            .sum()
    }
    pub fn cancel_trim(&mut self) {
        if self.playback.trim.take().is_some() {
            self.playback.detail.cancel();
            self.playback.audio.cancel_unfinished();
            self.playback.playing = false;
            if let Some(player) = &self.playback.player {
                trim::pause(player);
            }
        }
    }

    /// A pinned item can live outside the current listing, which then cannot
    /// supply a version. Re-read its metadata when its path is republished.
    pub fn refresh_pin(&mut self) {
        self.rt.load = None;
        self.rt.alt_load = None;
    }

    pub fn trimming(&self) -> bool {
        self.playback.trim.is_some()
    }

    pub fn toggle_trim(&mut self, ctx: &egui::Context) {
        if self.trimming() {
            self.cancel_trim();
            return;
        }
        let Some(load) = &self.rt.load else {
            return;
        };
        let Ok(inspection) = load.slot.lock() else {
            return;
        };
        if inspection.as_ref().is_some_and(Inspection::editable_media)
            && crate::fs::media_edit::tools_missing().is_none()
        {
            self.playback.playing = false;
            self.playback.seek = None;
            self.playback.detail.cancel();
            if let Some(player) = &self.playback.player {
                player.pause(true);
            }
            self.playback.trim = Some(trim::Trim::new(&load.key.path, ctx));
        }
    }

    pub fn automation_trim(&mut self, step: crate::automation::TrimStep) {
        use crate::automation::TrimStep;
        if let Some(trim) = &mut self.playback.trim {
            match step {
                TrimStep::Range(a, b) => {
                    if let Some(player) = &self.playback.player {
                        trim.set_range(a, b, player);
                    }
                }
                TrimStep::Exact => {
                    trim.set_exact();
                    self.playback.trim_options_open = true;
                }
                TrimStep::Replace => trim.replace(),
                TrimStep::Options(open) => self.playback.trim_options_open = open,
                TrimStep::Zoom(factor) => trim.set_zoom(factor),
                TrimStep::Save => trim.save(),
            }
        }
    }

    pub fn playhead(&self) -> Option<(f64, f64, bool)> {
        let status = self.playback.player.as_ref()?.status();
        Some((
            status.position,
            status.duration,
            status.paused || status.eof,
        ))
    }

    pub fn automation_play(&mut self, playing: bool) {
        self.playback.playing = playing;
        self.playback.volume = Some(0.);
        if let Some(player) = &self.playback.player {
            player.volume(0.);
            if playing && let Some(trim) = &mut self.playback.trim {
                trim.play(player);
            } else {
                player.pause(!playing);
            }
        }
    }
    /// The inspector closed: stop playback and any audio analysis still running.
    pub fn stop_playback(&mut self) {
        self.playback.picture = Default::default();
        self.playback.switch_file(false, false, false);
        self.playback.audio.cancel_unfinished();
        self.web.close();
        self.rt.markdown = None;
        self.rt.last_image = None;
        self.rt.font_texture = None;
        crate::ui::trim_heap();
    }

    /// The current preview request has produced a result.
    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.rt
            .load
            .as_ref()
            .is_some_and(|l| l.slot.lock().map(|s| s.is_some()).unwrap_or(false))
    }
}

#[derive(Default)]
pub struct InspectorRuntime {
    /// Where the properties were drawn in the last frame.
    properties: Option<InspectorDock>,
    /// Path the current zoom/pan belong to; switching files resets to fit.
    view_path: Option<PathBuf>,
    load: Option<Load>,
    /// The finished load for the same file in the other model view (3D preview or source),
    /// so toggling back does not mesh the model again.
    alt_load: Option<Load>,
    /// Listing snapshot (its entries' address) last checked for changed model dependencies.
    dependency_snapshot: usize,
    /// The background worker (spawned on first use; exits when this runtime is dropped).
    worker: Option<Worker>,
    /// Last decoded preview, shown while a different resolution is loading.
    last_image: Option<(PathBuf, egui::TextureHandle)>,
    checker: Option<egui::TextureHandle>,
    font_texture: Option<egui::TextureHandle>,
    /// The formatted Markdown file on show.
    markdown: Option<(LoadKey, Document)>,
    pictures: Option<Arc<markdown::Loader>>,
    /// Key whose loaded preview text was already scanned for lazy fallback fonts.
    fonts_checked_for: Option<LoadKey>,
    /// Nearby images already submitted for background `filespace-cache` prefetching.
    prefetched_images: Vec<(PathBuf, Option<SystemTime>, u32)>,
}

// ---------------------------------------------------------------------- background loading

#[derive(Clone, Debug, PartialEq)]
struct LoadKey {
    path: PathBuf,
    version: u64,
    /// Load a 3D model file as text instead of meshing it.
    source: bool,
}

struct Load {
    key: LoadKey,
    slot: Arc<Mutex<Option<Inspection>>>,
    cancel: Arc<AtomicBool>,
}

impl Load {
    fn is_finished(&self) -> bool {
        self.slot.lock().map(|s| s.is_some()).unwrap_or(false)
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Everything the worker found out about a path.
pub(crate) struct Inspection {
    pub(crate) entry: Option<Entry>,
    pub(crate) error: Option<String>,
    /// Shown above the content, e.g. why a 3D preview fell back to the file's text.
    pub(crate) notice: Option<String>,
    pub(crate) owner: String,
    pub(crate) group: String,
    pub(crate) mime: String,
    /// Hosts a playlist connects to when it plays.
    pub(crate) hosts: Vec<String>,
    pub(crate) content: Content,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Audio,
    Module,
    Midi,
    Video,
}

impl Inspection {
    fn editable_media(&self) -> bool {
        matches!(
            self.content,
            Content::Media(MediaKind::Audio | MediaKind::Video)
        ) && self.entry.as_ref().is_some_and(|e| {
            !e.is_symlink && e.kind == EntryKind::File && !playlist::is_playlist_name(&e.path)
        })
    }
}

impl MediaKind {
    /// Ordinary audio can show a cached picture immediately. A module waits for
    /// the player to choose its tracker stream or the plain libmpv fallback.
    fn ready_view(
        self,
        loaded: bool,
        has_tracker: bool,
        configured: ModuleView,
        audio: AudioView,
    ) -> Option<ModuleView> {
        match self {
            Self::Video | Self::Midi => None,
            Self::Module if !loaded => None,
            Self::Module if has_tracker => Some(match (configured, audio) {
                (ModuleView::Audio, AudioView::None) => ModuleView::Pattern,
                _ => configured,
            }),
            _ => Some(ModuleView::Audio),
        }
    }
}

pub(crate) enum Content {
    Image,
    Model(crate::fs::mesh::Model),
    Font(crate::fs::font::Specimen),
    Media(MediaKind),
    /// Songs or channels to choose from.
    Playlist(Arc<playlist::List>),
    Preview {
        title: &'static str,
        text: String,
        /// The text says why there is nothing, and isn't out of the file.
        is_message: bool,
        thumbnail: bool,
    },
    Text(TextDoc),
    Hex {
        lines: Vec<String>,
        total: u64,
    },
    Folder {
        children: Vec<Entry>,
        truncated: bool,
        error: Option<String>,
    },
    Unsupported {
        reason: Option<String>,
    },
}

impl Content {
    pub(crate) fn estimated_bytes(&self) -> u64 {
        match self {
            Self::Font(font) => (font.image.pixels.len() * 4) as u64,
            Self::Model(model) => model.estimated_bytes(),
            Self::Text(doc) => {
                (doc.text.capacity() + doc.lines.capacity() * std::mem::size_of::<Range<usize>>())
                    as u64
            }
            Self::Preview { text, .. } => text.capacity() as u64,
            Self::Hex { lines, .. } => lines
                .iter()
                .map(|s| s.capacity() as u64 + std::mem::size_of::<String>() as u64)
                .sum(),
            Self::Folder { children, .. } => crate::ui::diagnostics::entries_bytes(children),
            Self::Playlist(list) => list.estimated_bytes(),
            _ => 0,
        }
    }
}

pub struct TextDoc {
    pub text: String,
    pub lines: Vec<Range<usize>>,
    pub ending: LineEnding,
    pub truncated: bool,
    pub lossy: bool,
    pub encoding: &'static str,
    /// Longest line in chars (capped), for the horizontal scroll extent.
    pub max_cols: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    None,
    Lf,
    CrLf,
    Cr,
    Mixed,
}

impl LineEnding {
    fn label(self) -> &'static str {
        match self {
            LineEnding::None => "",
            LineEnding::Lf => "LF",
            LineEnding::CrLf => "CRLF",
            LineEnding::Cr => "CR",
            LineEnding::Mixed => "Mixed line endings",
        }
    }
}

/// One inspection request for the worker.
struct Request {
    generation: u64,
    path: PathBuf,
    is_image: bool,
    source: bool,
    slot: Arc<Mutex<Option<Inspection>>>,
    cancel: Arc<AtomicBool>,
}

/// Handle to the Inspector's single long-lived worker thread.
struct Worker {
    tx: crossbeam_channel::Sender<Request>,
    /// Generation of the newest request; anything older is stale.
    latest: Arc<AtomicU64>,
}

impl Worker {
    fn spawn(ctx: &egui::Context) -> Worker {
        let (tx, rx) = crossbeam_channel::unbounded::<Request>();
        let latest = Arc::new(AtomicU64::new(0));
        let (l2, ctx) = (latest.clone(), ctx.clone());
        let _ = std::thread::Builder::new()
            .name("inspector".into())
            .spawn(move || worker_loop(rx, l2, ctx));
        Worker { tx, latest }
    }
}

/// Coalescing worker: waits for a request, debounces briefly, drains the queue keeping only the
/// newest, inspects it, and publishes the result unless a newer request arrived meanwhile.
/// Ends when the owning [`Worker`] (its sender) is dropped.
fn worker_loop(
    rx: crossbeam_channel::Receiver<Request>,
    latest: Arc<AtomicU64>,
    ctx: egui::Context,
) {
    while let Ok(mut req) = rx.recv() {
        // tiny debounce: holding an arrow key sends many requests; only the last one is served
        std::thread::sleep(Duration::from_millis(30));
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }
        let stale = |r: &Request| {
            r.generation != latest.load(Ordering::Acquire) || r.cancel.load(Ordering::Relaxed)
        };
        if stale(&req) {
            continue;
        }
        let result = inspect(&req.path, req.is_image, req.source, &req.cancel);
        if stale(&req) {
            continue;
        }
        *req.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        crate::ui::wake::request(&ctx);
    }
}

#[derive(Debug, PartialEq)]
enum Selected {
    Unchanged,
    /// The same file in the other model view (3D preview or source).
    OtherView,
    OtherFile,
}

impl InspectorRuntime {
    fn has_model_dependencies(&self) -> bool {
        [&self.load, &self.alt_load].into_iter().flatten().any(|l| {
            l.slot.lock().is_ok_and(|s| {
                matches!(s.as_ref().map(|i| &i.content),
                    Some(Content::Model(m)) if !m.dependencies.is_empty())
            })
        })
    }

    /// Drop both model views if a file the loaded model was read from has changed.
    fn forget_stale_models(
        &mut self,
        listed: impl Fn(&Path) -> Option<(Option<SystemTime>, Option<u64>)>,
    ) {
        let stale = [&self.load, &self.alt_load].into_iter().flatten().any(|l| {
            l.slot.lock().is_ok_and(|s| {
                matches!(s.as_ref().map(|i| &i.content),
                    Some(Content::Model(m)) if m.dependency_changed(&listed))
            })
        });
        if stale {
            self.load = None;
            self.alt_load = None;
        }
    }

    /// Make `key` the current load, reusing the other model view's finished result.
    fn select(&mut self, ctx: &egui::Context, key: LoadKey, is_image: bool) -> Selected {
        if self.load.as_ref().map(|l| &l.key) == Some(&key) {
            return Selected::Unchanged;
        }
        let previous = self.load.take();
        let cached = self.alt_load.take().filter(|l| l.key == key);
        let same_file = previous
            .as_ref()
            .is_some_and(|l| l.key.path == key.path && l.key.version == key.version);
        // Keep the view being left only once it has finished: dropping an unfinished load
        // cancels it (and kills a STEP helper) so the requested view is not queued behind it.
        // Keep the displayed children while a same-folder refresh is in flight.
        let previous_folder = previous.as_ref().and_then(|load| {
            if load.key.path != key.path {
                return None;
            }
            load.slot
                .lock()
                .ok()?
                .take_if(|i| matches!(i.content, Content::Folder { .. }))
        });
        self.alt_load = previous.filter(|l| same_file && l.is_finished());
        self.load =
            Some(cached.unwrap_or_else(|| start_load(self, ctx, key, is_image, previous_folder)));
        self.font_texture = None;
        if same_file {
            Selected::OtherView
        } else {
            Selected::OtherFile
        }
    }
}

fn start_load(
    rt: &mut InspectorRuntime,
    ctx: &egui::Context,
    key: LoadKey,
    is_image: bool,
    previous_folder: Option<Inspection>,
) -> Load {
    let slot = Arc::new(Mutex::new(previous_folder));
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = rt.worker.get_or_insert_with(|| Worker::spawn(ctx));
    let generation = worker.latest.fetch_add(1, Ordering::AcqRel) + 1;
    let req = Request {
        generation,
        path: key.path.clone(),
        is_image,
        source: key.source,
        slot: slot.clone(),
        cancel: cancel.clone(),
    };
    if worker.tx.send(req).is_err() {
        // the worker died (panicked); start a fresh one next time
        rt.worker = None;
    }
    Load { key, slot, cancel }
}

/// Worker body. Reads bounded data, optionally using installed preview helpers. 3D model files
/// are shown as text when `source` is set; a model that cannot be previewed falls back to its
/// text with a notice saying why.
pub(crate) fn inspect(
    path: &Path,
    is_image: bool,
    source: bool,
    cancel: &AtomicBool,
) -> Inspection {
    let entry = Entry::from_path(path);
    let (entry, error) = match entry {
        Ok(e) => (Some(e), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let (owner, group) = entry
        .as_ref()
        .map(|e| (user_name(e.uid), group_name(e.gid)))
        .unwrap_or_default();
    let mime = if entry.is_some() {
        crate::fs::launch::mime_of(path)
    } else {
        String::new()
    };
    let mut out = Inspection {
        entry,
        error,
        notice: None,
        owner,
        group,
        mime,
        hosts: Vec::new(),
        content: Content::Unsupported { reason: None },
    };
    let Some(e) = &out.entry else { return out };
    if e.kind == EntryKind::File && playlist::is_playlist_name(path) {
        out.content = match playlist::read(path) {
            Some(Playlist::Stream(hosts)) => {
                out.hosts = hosts;
                // Played as video: whether a stream has a picture shows only once it runs.
                Content::Media(MediaKind::Video)
            }
            Some(Playlist::List(list)) => Content::Playlist(list),
            None => read_text_or_hex(path, e.size.unwrap_or(0)),
        };
        return out;
    }

    out.content = match e.kind {
        EntryKind::Dir => read_folder(path, cancel),
        EntryKind::BrokenLink => Content::Unsupported {
            reason: Some("Broken symbolic link".into()),
        },
        EntryKind::Special => Content::Unsupported {
            reason: Some("Special file (device, socket or pipe)".into()),
        },
        EntryKind::File if is_image => Content::Image,
        EntryKind::File => {
            let size = e.size.unwrap_or(0);
            let is_model = crate::fs::mesh::is_model_path(path);
            let mut model = None;
            if is_model && !source {
                match crate::fs::mesh::load(path, cancel) {
                    Ok(m) => model = Some(Content::Model(m)),
                    Err(reason) => {
                        // a reason comes from file contents; keep the notice to one short line
                        let reason: String = reason
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(300)
                            .collect();
                        out.notice = Some(format!("3D preview unavailable: {reason}"))
                    }
                }
            }
            // the source view always shows the file itself, never a thumbnailer's rendering
            let extended =
                || (!(is_model && source)).then(|| extended_preview(path, &out.mime, cancel));
            if let Some(model) = model {
                model
            } else if let Some(content) = extended().flatten() {
                content
            } else if known_binary_ext(&e.ext()) || known_binary_mime(&out.mime) {
                Content::Unsupported { reason: None }
            } else if size > TEXT_MAX_FILE && !out.mime.starts_with("text/") {
                Content::Unsupported {
                    reason: Some(format!(
                        "Too large to preview ({})",
                        crate::query::format_size(size)
                    )),
                }
            } else {
                read_text_or_hex(path, size)
            }
        }
    };
    out
}

fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac")
}

/// Only ordinary audio is rendered speculatively. Use names alone on the UI thread.
fn prefetchable_audio(path: &Path) -> bool {
    if crate::fs::tracker::is_module_name(path)
        || crate::fs::midi::is_midi_name(path)
        || playlist::is_playlist_name(path)
    {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    is_audio_ext(&ext)
        || mime_guess::from_ext(&ext)
            .first()
            .is_some_and(|m| m.type_() == "audio")
}

/// Prefer explicit readers, then desktop thumbnailers for formats such as office documents,
/// fonts, HEIF and RAW photos. Text and unknown binary files keep their existing previews.
fn extended_preview(path: &Path, mime: &str, cancel: &AtomicBool) -> Option<Content> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if let Ok(file) = crate::fs::launch::open_regular_file(path) {
        use crate::fs::midi::{self, Sequence};
        match midi::classify(&file, path, cancel) {
            Ok(Sequence::Midi(_)) => return Some(Content::Media(MediaKind::Midi)),
            Ok(Sequence::Module) => return Some(Content::Media(MediaKind::Module)),
            Err(reason) => {
                return Some(Content::Unsupported {
                    reason: Some(reason),
                });
            }
            Ok(Sequence::Other) => {}
        }
    }
    if crate::fs::font::is_font(path) {
        return Some(match crate::fs::font::load(path, cancel) {
            Ok(font) => Content::Font(font),
            Err(reason) => Content::Unsupported {
                reason: Some(reason),
            },
        });
    }
    // `go.mod` shares its extension with tracker modules and MPEG video, so desktop
    // thumbnailers claim it; it is text.
    let thumbnail = !(ext == "mod" && mime == "text/plain")
        && crate::fs::thumbnailer::registry().for_path(path).is_some();
    let video = mime.starts_with("video/")
        || matches!(
            ext.as_str(),
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "wmv"
        );
    let audio = mime.starts_with("audio/") || is_audio_ext(&ext);
    if video || audio {
        return Some(Content::Media(if video {
            MediaKind::Video
        } else {
            MediaKind::Audio
        }));
    }
    // (one part alone can't be listed)
    let name = path.file_name().and_then(std::ffi::OsStr::to_str);
    let part = name.is_some_and(|n| crate::fs::archive::numbered_part(n).is_some());
    let (title, result, thumbnail) = if mime == "application/pdf" || ext == "pdf" {
        (
            "PDF · text from the first 10 pages",
            crate::fs::preview::pdf(path, cancel),
            thumbnail,
        )
    } else if (crate::fs::archive::is_archive(path) && !part)
        || matches!(ext.as_str(), "jar" | "apk" | "epub")
    {
        (
            "Archive contents",
            crate::fs::preview::archive(path, cancel),
            false,
        )
    } else if thumbnail {
        return Some(Content::Preview {
            title: "Document preview",
            text: String::new(),
            is_message: false,
            thumbnail: true,
        });
    } else {
        return None;
    };
    let (text, is_message) = match result {
        Ok(result) => {
            let mut text = result.text;
            let is_empty = text.trim().is_empty();
            if is_empty {
                text = if mime == "application/pdf" || ext == "pdf" {
                    "No extractable text (this PDF may contain scanned pages)"
                } else {
                    "No entries"
                }
                .into();
            }
            if result.truncated {
                // (a no-break space, so that the unit isn't alone on the last line)
                text.push_str("\n… Preview truncated at 512\u{a0}KB");
            }
            (text, is_empty)
        }
        Err(error) => (error, true),
    };
    Some(Content::Preview {
        title,
        text,
        is_message,
        thumbnail,
    })
}

fn read_text_or_hex(path: &Path, size: u64) -> Content {
    use std::io::Read;
    let mut buf = Vec::with_capacity((size as usize).min(TEXT_READ_LIMIT));
    // regular files only (never blocks on a FIFO / device swapped in after the stat)
    let res = crate::fs::launch::open_regular_file(path)
        .and_then(|f| f.take(TEXT_READ_LIMIT as u64).read_to_end(&mut buf));
    if let Err(e) = res {
        return Content::Unsupported {
            reason: Some(format!("Could not read: {e}")),
        };
    }
    if !buf.starts_with(&[0xFF, 0xFE]) && !buf.starts_with(&[0xFE, 0xFF]) && looks_binary(&buf) {
        let n = buf.len().min(HEX_LIMIT);
        return Content::Hex {
            lines: hex_dump(&buf[..n], 0),
            total: size,
        };
    }
    let truncated = (buf.len() as u64) < size || size > TEXT_READ_LIMIT as u64;
    Content::Text(decode_text(buf, truncated))
}

/// Decode UTF-8 or BOM-marked UTF-16, flagging invalid sequences. A character cut by the
/// read limit is dropped rather than reported as invalid.
pub fn decode_text(mut buf: Vec<u8>, truncated: bool) -> TextDoc {
    if buf.starts_with(&[0xFF, 0xFE]) || buf.starts_with(&[0xFE, 0xFF]) {
        let little = buf[0] == 0xFF;
        let units: Vec<u16> = buf[2..]
            .chunks_exact(2)
            .map(|b| {
                if little {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            })
            .collect();
        let mut units = units;
        // A read boundary may cut a surrogate pair in half.
        if truncated && units.last().is_some_and(|u| (0xD800..=0xDBFF).contains(u)) {
            units.pop();
        }
        let lossy =
            String::from_utf16(&units).is_err() || (!truncated && !buf.len().is_multiple_of(2));
        let mut doc = decode_text(String::from_utf16_lossy(&units).into_bytes(), truncated);
        doc.lossy = lossy;
        doc.encoding = if little { "UTF-16 LE" } else { "UTF-16 BE" };
        return doc;
    }
    // strip a UTF-8 BOM
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        buf.drain(..3);
    }
    let (text, lossy) = match String::from_utf8(buf) {
        Ok(s) => (s, false),
        Err(e) => {
            let ue = e.utf8_error();
            let mut bytes = e.into_bytes();
            if truncated && ue.error_len().is_none() {
                bytes.truncate(ue.valid_up_to());
                match String::from_utf8(bytes) {
                    Ok(s) => (s, false),
                    Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
                }
            } else {
                (String::from_utf8_lossy(&bytes).into_owned(), true)
            }
        }
    };
    let (lines, ending) = split_lines(&text);
    let max_cols = lines
        .iter()
        .map(|r| text[r.clone()].chars().count().min(MAX_DRAWN_COLS))
        .max()
        .unwrap_or(0);
    TextDoc {
        text,
        lines,
        ending,
        truncated,
        lossy,
        encoding: "UTF-8",
        max_cols,
    }
}

fn read_folder(path: &Path, cancel: &AtomicBool) -> Content {
    let rd = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            return Content::Folder {
                children: vec![],
                truncated: false,
                error: Some(e.to_string()),
            };
        }
    };
    let mut children = Vec::new();
    let mut truncated = false;
    for de in rd.flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if children.len() >= FOLDER_LIMIT {
            truncated = true;
            break;
        }
        if let Ok(e) = Entry::from_path(&de.path()) {
            children.push(e);
        }
    }
    children.sort_by(|a, b| {
        b.is_dir()
            .cmp(&a.is_dir())
            .then_with(|| crate::query::natural_cmp(&a.name, &b.name))
    });
    Content::Folder {
        children,
        truncated,
        error: None,
    }
}

fn known_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "zip"
            | "gz"
            | "tgz"
            | "xz"
            | "bz2"
            | "zst"
            | "7z"
            | "rar"
            | "tar"
            | "iso"
            | "img"
            | "dmg"
            | "deb"
            | "rpm"
            | "apk"
            | "jar"
            | "mp3"
            | "flac"
            | "ogg"
            | "opus"
            | "wav"
            | "m4a"
            | "aac"
            | "mp4"
            | "mkv"
            | "webm"
            | "avi"
            | "mov"
            | "wmv"
            | "m4v"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "epub"
            | "psd"
            | "xcf"
            | "kra"
            | "blend"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "sqlite"
            | "db"
            | "exe"
            | "dll"
            | "msi"
            | "appimage"
            | "flatpak"
            | "snap"
    )
}

fn known_binary_mime(m: &str) -> bool {
    m.starts_with("video/")
        || m.starts_with("audio/")
        || m.starts_with("font/")
        || m == "application/pdf"
        || m.contains("zip")
}

/// Heuristic: NUL bytes or many control characters in the first 8 KB mean binary.
pub fn looks_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    if head.is_empty() {
        return false;
    }
    if head.contains(&0) {
        return true;
    }
    let ctrl = head
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | 0x1b | 0x08))
        .count();
    ctrl * 10 > head.len()
}

/// Split text into line ranges, recognizing `\n`, `\r\n` and lone `\r`. A trailing
/// terminator does not produce an extra empty line. Empty text has no lines.
pub fn split_lines(text: &str) -> (Vec<Range<usize>>, LineEnding) {
    let b = text.as_bytes();
    let mut lines = Vec::new();
    let (mut lf, mut crlf, mut cr) = (false, false, false);
    let mut start = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\n' => {
                lines.push(start..i);
                lf = true;
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(start..i);
                if b.get(i + 1) == Some(&b'\n') {
                    crlf = true;
                    i += 2;
                } else {
                    cr = true;
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() {
        lines.push(start..b.len());
    }
    let ending = match (lf, crlf, cr) {
        (false, false, false) => LineEnding::None,
        (true, false, false) => LineEnding::Lf,
        (false, true, false) => LineEnding::CrLf,
        (false, false, true) => LineEnding::Cr,
        _ => LineEnding::Mixed,
    };
    (lines, ending)
}

/// Classic hex dump: offset, 16 hex bytes (grouped by 8), ASCII column.
pub fn hex_dump(bytes: &[u8], base: usize) -> Vec<String> {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let mut s = format!("{:08x}  ", base + i * 16);
            for j in 0..16 {
                match chunk.get(j) {
                    Some(b) => s.push_str(&format!("{b:02x} ")),
                    None => s.push_str("   "),
                }
                if j == 7 {
                    s.push(' ');
                }
            }
            s.push_str(" |");
            s.extend(chunk.iter().map(|&b| {
                if (0x20..0x7f).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            }));
            s.push('|');
            s
        })
        .collect()
}

/// "drwxr-xr-x" style string including setuid/setgid/sticky bits.
pub fn permission_string(mode: u32, kind: EntryKind, is_symlink: bool) -> String {
    let t = if is_symlink {
        'l'
    } else {
        match kind {
            EntryKind::Dir => 'd',
            EntryKind::Special => 's',
            _ => '-',
        }
    };
    let bit = |m: u32, c: char| if mode & m != 0 { c } else { '-' };
    let exec = |x: u32, special: u32, set: char| match (mode & x != 0, mode & special != 0) {
        (true, true) => set,
        (false, true) => set.to_ascii_uppercase(),
        (true, false) => 'x',
        (false, false) => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(t);
    s.push(bit(0o400, 'r'));
    s.push(bit(0o200, 'w'));
    s.push(exec(0o100, 0o4000, 's'));
    s.push(bit(0o040, 'r'));
    s.push(bit(0o020, 'w'));
    s.push(exec(0o010, 0o2000, 's'));
    s.push(bit(0o004, 'r'));
    s.push(bit(0o002, 'w'));
    s.push(exec(0o001, 0o1000, 't'));
    s
}

// ---- owner / group names (cached; resolved on worker threads)

static NAMES: Mutex<Option<HashMap<(bool, u32), String>>> = Mutex::new(None);

fn cached_name(group: bool, id: u32, lookup: impl FnOnce() -> Option<String>) -> String {
    if let Some(n) = NAMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .get(&(group, id))
    {
        return n.clone();
    }
    let n = lookup().unwrap_or_else(|| id.to_string());
    NAMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert((group, id), n.clone());
    n
}

fn user_name(uid: u32) -> String {
    cached_name(false, uid, || {
        let mut size = 1024usize;
        loop {
            let mut buf = vec![0 as libc::c_char; size];
            // SAFETY: zeroed passwd is a valid out-param; buf outlives the call and is sized as passed.
            let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            let rc = unsafe {
                libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result)
            };
            if rc == libc::ERANGE && size < 1 << 20 {
                size *= 4;
                continue;
            }
            if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
                return None;
            }
            // SAFETY: pw_name points into buf, NUL-terminated by getpwuid_r.
            return Some(
                unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    })
}

fn group_name(gid: u32) -> String {
    cached_name(true, gid, || {
        let mut size = 1024usize;
        loop {
            let mut buf = vec![0 as libc::c_char; size];
            // SAFETY: as in user_name.
            let mut grp: libc::group = unsafe { std::mem::zeroed() };
            let mut result: *mut libc::group = std::ptr::null_mut();
            let rc = unsafe {
                libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut result)
            };
            if rc == libc::ERANGE && size < 1 << 20 {
                size *= 4;
                continue;
            }
            if rc != 0 || result.is_null() || grp.gr_name.is_null() {
                return None;
            }
            // SAFETY: gr_name points into buf, NUL-terminated.
            return Some(
                unsafe { std::ffi::CStr::from_ptr(grp.gr_name) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    })
}

// ---------------------------------------------------------------------- UI

fn time_version(t: Option<SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn entry_version(e: &Entry) -> u64 {
    time_version(e.modified)
        ^ e.size.unwrap_or(0).rotate_left(17)
        ^ e.dev_ino.0.rotate_left(31)
        ^ e.dev_ino.1.rotate_left(47)
}

pub fn show(ui: &mut egui::Ui, state: &mut InspectorState, sh: &mut Shared, ws: &Workspace) {
    let ctx = ui.ctx().clone();
    let tab = ws.tab();
    state.rt.properties = None;

    state.web.online = None;
    let download = state.web.advance(&ctx, sh.cfg).map(Path::to_path_buf);
    if state.web.item.is_some() && download.is_none() {
        web_item(ui, state, sh);
        return;
    }

    // ---- resolve the source
    let (path, hint): (PathBuf, Option<Entry>) = if let Some(file) = download {
        state.web.online = state
            .web
            .item
            .as_ref()
            .map(|item| format!("This was loaded from the web\n{}", item.address.host()));
        (file, None)
    } else if let Some(p) = &state.pinned {
        (p.clone(), tab.entry(p).cloned())
    } else if let Some(e) = tab.cursor_entry() {
        (e.path.clone(), Some(e.clone()))
    } else if let Some(c) = &tab.cursor {
        (c.clone(), None)
    } else {
        (tab.location.clone(), None)
    };
    if crate::fs::starred::is_virtual(&path) {
        state.playback.picture = Default::default();
        state.playback.audio.cancel_unfinished();
        state.playback.switch_file(
            sh.cfg.inspector_keep_playing,
            sh.cfg.inspector_keep_view,
            sh.cfg.inspector_follow_playhead,
        );
        state.rt.load = None;
        state.rt.alt_load = None;
        state.rt.last_image = None;
        state.rt.font_texture = None;
        state.rt.markdown = None;
        toolbar(ui, state, sh, &path, Tools::default());
        let rect = ui.available_rect_before_wrap();
        message(
            ui,
            sh.theme,
            rect,
            ph::INFO,
            "Select a file or folder to preview",
        );
        ui.advance_cursor_after_rect(rect);
        return;
    }
    let version = match &hint {
        Some(e) => entry_version(e),
        // folder fallback: the listing Arc changes whenever the folder reloads
        None if path == tab.location => Arc::as_ptr(&tab.listing.entries) as usize as u64,
        None => 0,
    };
    // only regular files are decoded (never a FIFO / device that happens to be named *.png)
    let is_image =
        AssetCache::is_image(&path) && hint.as_ref().is_none_or(|e| e.kind == EntryKind::File);
    let model_file = crate::fs::mesh::is_model_path(&path)
        && hint.as_ref().is_none_or(|e| e.kind == EntryKind::File);
    let key = LoadKey {
        path: path.clone(),
        version,
        source: model_file && state.model_source,
    };
    // A model read from other files (a .gltf file's buffers) reloads when the listing shows
    // that one of them changed, even though the model file itself did not. Checked once per
    // listing snapshot, through an index, so a model with many buffers cannot slow frames.
    let snapshot = Arc::as_ptr(&tab.listing.entries) as usize;
    // Wait for running loads: a model still loading has not recorded its buffers yet, and a
    // change the listing shows meanwhile must be checked once it has.
    let settled = [&state.rt.load, &state.rt.alt_load]
        .into_iter()
        .flatten()
        .all(Load::is_finished);
    if state.rt.dependency_snapshot != snapshot && settled {
        state.rt.dependency_snapshot = snapshot;
        if state.rt.has_model_dependencies() {
            let listed: HashMap<&Path, (Option<SystemTime>, Option<u64>)> = tab
                .listing
                .entries
                .iter()
                .map(|e| (e.path.as_path(), (e.modified, e.size)))
                .collect();
            state.rt.forget_stale_models(|p| listed.get(p).copied());
        }
    }
    if state.rt.select(&ctx, key.clone(), is_image) == Selected::OtherFile {
        state.rt.markdown = None;
        state.playback.switch_file(
            sh.cfg.inspector_keep_playing,
            sh.cfg.inspector_keep_view,
            sh.cfg.inspector_follow_playhead,
        );
    }
    if state.rt.view_path.as_ref() != Some(&path) {
        let first = state.rt.view_path.is_none();
        state.rt.view_path = Some(path.clone());
        state.rt.font_texture = None;
        if first || !sh.cfg.inspector_keep_view {
            state.model_view = Default::default();
            state.fit = true;
            state.pan = Vec2::ZERO;
        } else {
            state.model_view.clear_interaction();
        }
    }

    let slot = state.rt.load.as_ref().map(|l| l.slot.clone());
    let guard = slot
        .as_ref()
        .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()));
    let insp: Option<&Inspection> = guard.as_ref().and_then(|g| g.as_ref());
    let listed_mtime = hint.as_ref().and_then(|e| e.modified);
    let entry: Option<Entry> = insp.and_then(|i| i.entry.clone()).or(hint);
    let is_image = is_image
        && insp
            .and_then(|i| i.entry.as_ref())
            .is_none_or(|e| e.kind == EntryKind::File);
    let showing_image = is_image || matches!(insp.map(|i| &i.content), Some(Content::Image));
    if !showing_image {
        state.rt.last_image = None;
    }
    if let Some(i) = insp
        && state.rt.fonts_checked_for.as_ref() != Some(&key)
    {
        state.rt.fonts_checked_for = Some(key.clone());
        match &i.content {
            Content::Text(doc) => {
                let end = doc.text.floor_char_boundary(doc.text.len().min(32 * 1024));
                crate::ui::ensure_fonts_for_text(&ctx, &doc.text[..end]);
            }
            Content::Preview { title, text, .. } => {
                crate::ui::ensure_fonts_for_iter(&ctx, [*title, text.as_str()]);
            }
            _ => {}
        }
    }

    let hosts: &[String] = insp.map_or(&[], |i| &i.hosts);
    state.web.leave(&path);
    let gate = state.web.gate(&path, hosts, sh.cfg);
    if !hosts.is_empty() && gate == Gate::Open {
        state.web.online = Some(web_media::online_tip(hosts));
    }
    show_list_online(state);

    let markdown = markdown::is_markdown(&path)
        && matches!(insp.map(|i| &i.content), Some(Content::Text(doc)) if doc.text.len() <= markdown::LIMIT);

    if !(markdown && sh.cfg.inspector_markdown) {
        state.rt.markdown = None;
    }
    if let Some((_, document)) = &state.rt.markdown
        && let hosts = &document.web().connected
        && !hosts.is_empty()
    {
        let own = state.web.item.as_ref().map(|item| item.origin().host());
        let own = own.filter(|own| !hosts.contains(own));
        let hosts: Vec<String> = hosts.iter().cloned().chain(own).collect();
        state.web.online = Some(web_media::online_tip(&hosts));
    }

    // ---- toolbar
    let tools = Tools {
        image: showing_image,
        model: model_file,
        editable: insp.is_some_and(Inspection::editable_media),
        markdown,
    };
    toolbar(ui, state, sh, &path, tools);

    // ---- properties (docked opposite to the inspector's own dock direction)
    if state.show_properties && !state.trimming() && state.web.item.is_none() {
        state.rt.properties = Some(sh.cfg.inspector_dock);
        let card = crate::ui::glass::card(sh.theme).map(|card| card.outer_margin(8));
        let flat = card.is_none();
        let frame = card.unwrap_or_else(|| {
            egui::Frame::new()
                .fill(sh.theme.bg)
                .inner_margin(egui::Margin::symmetric(8, 6))
                // docked at the window's bottom-right corner (rounded with client-side decorations)
                .corner_radius(crate::ui::chrome::corners_at(
                    ui.ctx(),
                    false,
                    false,
                    false,
                    true,
                ))
        });
        // In a part of its own: egui makes a panel as large as what is in it, and a table only gets
        // narrower a frame later.
        let body = |ui: &mut egui::Ui, sh: &mut Shared| {
            let rect = ui.available_rect_before_wrap();
            let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            properties(&mut inside, sh, &path, entry.as_ref(), insp);
            ui.advance_cursor_after_rect(rect);
        };
        match sh.cfg.inspector_dock {
            InspectorDock::Right => {
                egui::Panel::bottom("inspector-properties")
                    .resizable(false) // see `properties_edge`
                    .default_size(230.0)
                    .min_size(60.0)
                    .show_separator_line(flat)
                    .frame(frame)
                    .show(ui, |ui| body(ui, sh));
            }
            InspectorDock::Bottom => {
                egui::Panel::right("inspector-properties-side")
                    .resizable(false)
                    .default_size(320.0)
                    .min_size(160.0)
                    // (so that its line stays away from the one of the sidebar)
                    .max_size((ui.available_width() - 40.0).max(160.0))
                    .show_separator_line(flat)
                    .frame(frame)
                    .show(ui, |ui| body(ui, sh));
            }
        }
    }

    // ---- content
    let rect = content_rect(ui);
    let mut content_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .id_salt("inspector-content"),
    );
    content_ui.set_clip_rect(rect.intersect(ui.clip_rect()));
    let ui2 = &mut content_ui;
    if gate != Gate::Open {
        state.playback.player = None;
        if state.web.ask(ui2, sh, rect, hosts, None, gate) == Some(Choice::Connect) {
            state.web.start(&path, hosts);
            state.playback.playing = true;
            ctx.request_repaint();
        }
        ui.advance_cursor_after_rect(rect);
        return;
    }
    if let Some(Content::Playlist(list)) = insp.map(|i| &i.content) {
        state.playback.audio.cancel_unfinished();
        state.playback.picture = Default::default();
        state.playback.detail.cancel();
        playlist_view(ui2, state, sh, &path, list, None);
        ui.advance_cursor_after_rect(rect);
        return;
    }
    // The listing already identifies regular audio files. Paint the same player shell on
    // the selection frame while the Inspector worker collects metadata.
    let media = match insp.map(|i| &i.content) {
        Some(Content::Media(kind)) => Some(*kind),
        None if prefetchable_audio(&path)
            && entry.as_ref().is_none_or(|e| e.kind == EntryKind::File) =>
        {
            Some(MediaKind::Audio)
        }
        _ => None,
    };
    let mode = if state.trimming() {
        AudioView::Waveform
    } else {
        sh.cfg.inspector_audio_view
    };
    let wants_picture = if let Some(trim) = state.playback.trim.as_mut() {
        trim.poll_waveform_eligibility(&path)
    } else {
        match media {
            Some(MediaKind::Audio) => true,
            Some(MediaKind::Module) => state.playback.player.as_ref().is_some_and(|p| {
                let status = p.status();
                mode != AudioView::None
                    && MediaKind::Module.ready_view(
                        status.loaded,
                        status.tracker.is_some(),
                        sh.cfg.inspector_module_view,
                        mode,
                    ) == Some(ModuleView::Audio)
            }),
            _ => false,
        }
    };
    let current = wants_picture.then(|| VisualKey {
        path: path.clone(),
        version,
        mode,
    });
    let neighbors = if state.pinned.is_none() && !state.trimming() {
        audio_prefetch(&ctx, tab, sh.cfg)
    } else {
        Vec::new()
    };
    let near: Vec<_> = neighbors
        .iter()
        .filter(|e| e.path != path)
        .map(|e| VisualKey {
            path: e.path.clone(),
            version: entry_version(e),
            mode,
        })
        .collect();
    let status = media.map(|kind| {
        if kind == MediaKind::Midi && state.playback.midi_soundfont != sh.cfg.midi_soundfont {
            state.playback.player = None;
            state
                .playback
                .midi_soundfont
                .clone_from(&sh.cfg.midi_soundfont);
        }
        let web = (!hosts.is_empty()).then_some(hosts);
        let video = kind == MediaKind::Video;
        state.playback.start(&ctx, sh, &path, video, web).status()
    });
    let (max_slots, max_neighbors) = sh.cfg.audio_preload_limits();
    let policy = crate::ui::audio_visual::PrefetchPolicy {
        modes: !state.trimming() && sh.cfg.preload_audio_views,
        max_slots,
        max_neighbors,
    };
    let picture = state.playback.audio.update_configured(
        current.as_ref(),
        status.as_ref().map_or(0., |s| s.duration),
        &near,
        policy,
        &ctx,
        |key, cancel, start| {
            let mtime = if key.path == path {
                listed_mtime
            } else {
                neighbors
                    .iter()
                    .find(|e| e.path == key.path)
                    .and_then(|e| e.modified)
            };
            sh.assets.audio_cover(&key.path, mtime, cancel, start)
        },
    );
    let trim_cover = if let Some(trim) = &mut state.playback.trim
        && media == Some(MediaKind::Audio)
    {
        match sh
            .assets
            .audio_cover(&path, listed_mtime, trim.cover_cancel(), true)
        {
            crate::ui::assets::Asset::Ready { tex, .. } => Some(tex),
            _ => None,
        }
    } else {
        None
    };
    if media.is_none() {
        state.playback.player = None;
    }
    if current.is_none() {
        state.playback.picture = Default::default();
        state.playback.detail.cancel();
    }
    // A model file shown as text (by choice or because it cannot be previewed) offers the
    // same "Show 3D model" checkbox as the 3D view, to switch back.
    if model_file
        && !showing_image
        && insp.is_some_and(|i| i.entry.is_some() && !matches!(i.content, Content::Model(_)))
    {
        let mut show_model = !state.model_source;
        egui::Frame::new()
            .fill(chrome::header_bg(sh.theme))
            .inner_margin(egui::Margin::symmetric(8, 3))
            .show(ui2, |ui| {
                ui.set_width(ui.available_width());
                dialogs::check_box(ui, &mut show_model, "Show 3D model");
            });
        state.model_source = !show_model;
    }
    if let Some(notice) = insp.and_then(|i| i.notice.as_deref())
        && !showing_image
    {
        note(ui2, sh.theme, &[notice.to_string()]);
    }
    if let Some((kind, status)) = media.zip(status) {
        player_view(
            ui2,
            &mut state.playback,
            sh,
            &status,
            kind,
            current.as_ref(),
            picture,
            trim_cover,
        );
    } else if showing_image {
        let mtime = entry.as_ref().and_then(|e| e.modified);
        drop(guard);
        image_view(ui2, state, sh, &path, mtime, rect);
        if state.pinned.is_none() {
            prefetch_neighbor_images(&ctx, tab, state, sh.cfg, &path, rect);
        }
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("blend"))
        {
            ui2.painter().text(
                rect.left_bottom() + vec2(10., -10.),
                egui::Align2::LEFT_BOTTOM,
                "Saved Blender preview",
                egui::FontId::proportional(12.),
                sh.theme.text_dim,
            );
        }
    } else {
        match insp {
            None => loading(ui2, sh.theme, rect),
            Some(i) if i.entry.is_none() => message(
                ui2,
                sh.theme,
                rect,
                ph::WARNING_CIRCLE,
                i.error.as_deref().unwrap_or("Not available"),
            ),
            Some(i) => match &i.content {
                Content::Media(_) | Content::Playlist(_) => unreachable!("shown above"),
                Content::Preview {
                    title,
                    text,
                    is_message,
                    thumbnail,
                } => {
                    let text = (text.as_str(), *is_message);
                    preview_view(ui2, sh, &path, entry.as_ref(), title, text, *thumbnail);
                }
                Content::Text(doc) if markdown && sh.cfg.inspector_markdown => {
                    markdown_view(ui2, state, sh, &key, &doc.text);
                }
                Content::Text(doc) => text_view(ui2, sh, doc),
                Content::Hex { lines, total } => hex_view(ui2, sh, &path, lines, *total),
                Content::Folder {
                    children,
                    truncated,
                    error,
                } => folder_view(ui2, sh, &path, children, *truncated, error.as_deref()),
                Content::Unsupported { reason } => {
                    unsupported(ui2, sh, &path, entry.as_ref(), reason.as_deref())
                }
                Content::Font(font) => {
                    let texture = state.rt.font_texture.get_or_insert_with(|| {
                        ui2.ctx().load_texture(
                            "inspector-font-specimen",
                            font.image.clone(),
                            egui::TextureOptions::LINEAR,
                        )
                    });
                    egui::Frame::NONE.inner_margin(12.).show(ui2, |ui| {
                        ui.heading(&font.family);
                        let about = format!("{} · {} glyphs", font.style, font.glyphs);
                        let about = dialogs::no_lone_word_in(ui, &about, egui::TextStyle::Body);
                        let about = egui::RichText::new(about);
                        ui.label(about.color(sh.theme.text_dim));
                        ui.add_space(12.);
                        // (with and without the bar: a lower picture could need none, and it would come and go)
                        let bar = ui.spacing().scroll.allocated_width();
                        let width = (ui.available_width() - bar).max(1.);
                        egui::ScrollArea::vertical()
                            .id_salt("font-specimen")
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Image::new((
                                        texture.id(),
                                        vec2(width, width * 820. / 1400.),
                                    ))
                                    .tint(sh.theme.text),
                                );
                            });
                    });
                }
                Content::Model(model) => {
                    let mut show_model = !state.model_source;
                    super::model_preview::show(
                        ui2,
                        model,
                        &mut state.model_view,
                        &mut show_model,
                        sh.cfg.show_orientation_gizmo,
                        sh.theme,
                    );
                    state.model_source = !show_model;
                }
                Content::Image => {}
            },
        }
    }
    ui.advance_cursor_after_rect(rect);
}

/// A web address that is not a downloaded file: the question, the wait, a player or a reason.
fn web_item(ui: &mut egui::Ui, state: &mut InspectorState, sh: &mut Shared) {
    let ctx = ui.ctx().clone();
    let Some(item) = &state.web.item else { return };
    let (address, hosts) = (item.address.clone(), item.hosts.clone());
    state.rt.load = None;
    state.rt.alt_load = None;
    state.rt.last_image = None;
    state.rt.font_texture = None;
    state.rt.markdown = None;
    if matches!(
        item.step,
        Step::Loading { .. } | Step::Ready(Ok(Fetched::Media))
    ) {
        state.web.online = Some(web_media::online_tip(&hosts));
    }
    show_list_online(state);
    toolbar(ui, state, sh, Path::new(address.as_str()), Tools::default());
    let rect = content_rect(ui);
    let mut content = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .id_salt("inspector-web"),
    );
    content.set_clip_rect(rect.intersect(ui.clip_rect()));
    ui.advance_cursor_after_rect(rect);
    let ui = &mut content;

    // `toolbar` may have closed it.
    let Some(item) = &state.web.item else { return };
    let (title, text, retry) = match &item.step {
        Step::Ask => {
            state.playback.list = None;
            state.playback.player = None;
            let gate = match sh.cfg.web_access {
                WebAccess::Off => Gate::Off,
                WebAccess::Allow => Gate::Press,
                WebAccess::Ask => Gate::Ask,
            };
            match state.web.ask(ui, sh, rect, &hosts, Some(&address), gate) {
                Some(Choice::Connect) => state.web.connect(&ctx),
                Some(Choice::Close) => state.close_web(),
                None => {}
            }
            return;
        }
        Step::Loading { .. } => {
            loading(ui, sh.theme, rect);
            return;
        }
        Step::Ready(Ok(Fetched::Media)) => {
            let playback = &mut state.playback;
            playback.playing |= playback.player.is_none();
            let path = Path::new(address.as_str());
            let status = playback.start(&ctx, sh, path, true, Some(&[])).status();
            let video = MediaKind::Video;
            player_view(ui, playback, sh, &status, video, None, None, None);
            return;
        }
        Step::Ready(Ok(Fetched::List(list))) => {
            let list = list.clone();
            let path = Path::new(address.as_str());
            playlist_view(ui, state, sh, path, &list, Some(&address));
            return;
        }
        // The Inspector's file views show a download, and `advance` handles the others.
        Step::Ready(Ok(Fetched::File { .. } | Fetched::MediaFrom(_) | Fetched::Moved(_))) => return,
        Step::Ready(Ok(Fetched::Page)) => (
            "This is a web page",
            "Filespace shows media only. A browser can open the page.".to_owned(),
            false,
        ),
        Step::Ready(Ok(Fetched::Other(mime))) => (
            "Cannot show this",
            if mime.is_empty() {
                "The address does not say what it holds.".to_owned()
            } else {
                format!("Filespace has no view for this type ({mime}).")
            },
            false,
        ),
        Step::Ready(Err(error)) => ("Cannot open this address", error.clone(), true),
    };
    let mut again = false;
    web_media::card(ui, sh.theme, rect, title, &text, |ui| {
        let size = vec2(140.0, 26.0);
        if retry {
            again = ui
                .add(egui::Button::new("Try again").min_size(size))
                .clicked();
        }
        const OPEN: &str = "Open in browser";
        let open = egui::Button::new(dialogs::on_button(ui, OPEN)).min_size(size);
        if ui.add(open).called(OPEN).clicked() {
            sh.act(Action::OpenInBrowser(address.clone()));
        }
    });
    if again {
        state.web.connect(&ctx);
    }
}

/// The globe while an entry of a playlist plays from the web.
fn show_list_online(state: &mut InspectorState) {
    let playback = &state.playback;
    let asked = state.web.entry_hosts();
    if (asked.is_some() || playback.web && playback.player.is_some())
        && let Some(target) = playback.list.as_ref().map(ListView::target)
        && let Some(target) = target.get()
    {
        let hosts = asked.unwrap_or(&target.hosts);
        state.web.online = Some(web_media::online_tip(hosts));
    }
}

/// A formatted Markdown file. Pictures from the web wait for a click, except those from the
/// address the user opened, unless web media was turned off since.
fn markdown_view(
    ui: &mut egui::Ui,
    state: &mut InspectorState,
    sh: &mut Shared,
    key: &LoadKey,
    text: &str,
) {
    let ctx = ui.ctx().clone();
    let address = state.web.item.as_ref().map(|item| item.origin().clone());
    let origin = match &address {
        Some(address) => Origin::Web(address),
        None => Origin::Folder(key.path.parent().unwrap_or(Path::new("/"))),
    };
    let shown = state.rt.markdown.take().filter(|(shown, _)| shown == key);
    let (key, mut document) = shown.unwrap_or_else(|| {
        let loader = state
            .rt
            .pictures
            .get_or_insert_with(|| markdown::Loader::install(&ctx));
        (key.clone(), Document::new(&ctx, loader, text, origin))
    });
    if sh.cfg.web_access == WebAccess::Off {
        document.disconnect(&ctx, text, origin);
    } else if document.web().waiting > 0 {
        let mut hosts = document.web().hosts.clone();
        let stopped = state.web.item.as_ref().is_some_and(|item| item.stopped);
        if let Some(address) = address.as_ref().filter(|_| !stopped) {
            let own = address.host();
            if sh.cfg.web_access == WebAccess::Allow {
                document.load_from(&ctx, text, origin, &hosts);
            } else if hosts.contains(&own) {
                document.load_from(&ctx, text, origin, std::slice::from_ref(&own));
            }
            hosts.retain(|host| *host != own);
        }
        let waiting = document.web().waiting;
        if waiting > 0 {
            if state.web.gate(&key.path, &hosts, sh.cfg) == Gate::Open {
                document.load_from(&ctx, text, origin, &hosts);
            } else if web_media::pictures_bar(ui, sh.theme, waiting, &hosts) {
                state.web.start(&key.path, &hosts);
                ctx.request_repaint();
            }
        }
    }
    document.show(ui, sh, (&key.path, key.version), text, origin);
    state.rt.markdown = Some((key, document));
}

/// The entries of a playlist, below the player for the chosen one. `from` is the web address
/// the list is from, which the user connected to already.
fn playlist_view(
    ui: &mut egui::Ui,
    state: &mut InspectorState,
    sh: &mut Shared,
    path: &Path,
    list: &Arc<playlist::List>,
    from: Option<&Address>,
) {
    let ctx = ui.ctx().clone();
    let shown = state.playback.list.take().filter(|view| view.is_for(list));
    let mut view = shown.unwrap_or_else(|| {
        state.playback.stop();
        state.playback.playing = from.is_some();
        state.web.forget_entry();
        ListView::new(&ctx, list.clone(), from.is_some())
    });
    let mut ended = false;
    let target = view.target();
    if let Some(Target {
        path: target,
        hosts,
    }) = target.get()
    {
        let mut gate = match from {
            Some(from) if web_media::same_site(from, target) => Gate::Open,
            _ => state.web.gate(path, hosts, sh.cfg),
        };
        // Choosing an entry starts it where that is allowed already.
        if std::mem::take(&mut view.pressed) && gate == Gate::Press {
            state.web.start(path, hosts);
            gate = Gate::Open;
        }
        let mut entry = match gate {
            Gate::Open => state.web.follow(&ctx, sh.cfg, path, target),
            _ => {
                state.web.forget_entry();
                WebEntry::Wait
            }
        };
        let space = ui.available_rect_before_wrap();
        // A picture gets its shape, sound one line, and the question all it says.
        let asks = gate != Gate::Open || matches!(entry, WebEntry::Ask(_) | WebEntry::Failed(_));
        let wanted = match view.picture {
            _ if asks => 235.0,
            true => space.width() * 9.0 / 16.0 + 110.0,
            false => 180.0,
        };
        let height = wanted.min(space.height() * 0.65);
        let rect = Rect::from_min_size(space.min, vec2(space.width(), height));
        let ui2 = &mut ui.new_child(egui::UiBuilder::new().id_salt("chosen").max_rect(rect));
        ui2.set_clip_rect(rect.intersect(ui.clip_rect()));
        ui.advance_cursor_after_rect(rect);
        let line = Stroke::new(1.0, sh.theme.separator);
        ui.painter().hline(rect.x_range(), rect.bottom(), line);
        let playback = &mut state.playback;
        match &mut entry {
            _ if gate != Gate::Open => {
                playback.stop();
                if state.web.ask(ui2, sh, rect, hosts, None, gate) == Some(Choice::Connect) {
                    state.web.start(path, hosts);
                    playback.playing = true;
                    ctx.request_repaint();
                }
            }
            WebEntry::Wait => {
                playback.stop();
                loading(ui2, sh.theme, rect);
            }
            WebEntry::Ask(hosts) => {
                playback.stop();
                let choice = state.web.ask(ui2, sh, rect, hosts, None, Gate::Ask);
                if choice == Some(Choice::Connect) {
                    state.web.allow_entry(path, std::mem::take(hosts));
                    playback.playing = true;
                    ctx.request_repaint();
                }
            }
            WebEntry::Failed(error) => {
                playback.stop();
                web_media::card(ui2, sh.theme, rect, "Cannot play this", error, |ui| {
                    let again = egui::Button::new("Try again").min_size(vec2(140.0, 26.0));
                    if ui.add(again).clicked() {
                        state.web.forget_entry();
                        ui.ctx().request_repaint();
                    }
                });
            }
            WebEntry::Play(target) => {
                let web = (!hosts.is_empty()).then_some(&hosts[..]);
                let mut status = playback.start(&ctx, sh, target, true, web).status();
                ended = playback.playing && status.eof;
                // Without a title of its own, mpv names the file.
                let file = target.file_name().map(|name| name.to_string_lossy());
                if status.title.is_none() || status.title.as_deref() == file.as_deref() {
                    status.title = view.title().map(str::to_owned);
                }
                if status.loaded && view.picture != status.has_video {
                    view.picture = status.has_video;
                    ctx.request_repaint();
                }
                let video = MediaKind::Video;
                player_view(ui2, playback, sh, &status, video, None, None, None);
            }
        }
    }
    let playback = &mut state.playback;
    if view.show(ui, sh.theme) || (ended && view.advance(&ctx)) {
        playback.stop();
        playback.playing = true;
        ctx.request_repaint();
    }
    playback.list = Some(view);
}

/// Audio files whose pictures are rendered ahead, respecting Cache & Preloading settings:
/// hovered file first (when `preload_on_hover` is on), then arrow-key neighbors and
/// surrounding tracks in order (when `preload_around_cursor` is on), capped by the
/// configured RAM allowance.
fn audio_prefetch(
    ctx: &egui::Context,
    tab: &crate::workspace::Tab,
    cfg: &crate::config::Config,
) -> Vec<Entry> {
    if !cfg.preload_audio_neighbors {
        return Vec::new();
    }
    fn push_audio(out: &mut Vec<Entry>, e: &Entry, max_neighbors: usize) {
        if out.len() < max_neighbors
            && e.kind == EntryKind::File
            && prefetchable_audio(&e.path)
            && !out.iter().any(|other| other.path == e.path)
        {
            out.push(e.clone());
        }
    }
    let (_, max_neighbors) = cfg.audio_preload_limits();
    let mut out: Vec<Entry> = Vec::with_capacity(max_neighbors);
    if cfg.preload_on_hover
        && let Some(hovered) =
            crate::ui::views::hovered_file(ctx, crate::ui::views::HOVER_DWELL_MS as f64 / 1000.0)
    {
        push_audio(&mut out, &hovered, max_neighbors);
    }
    if cfg.preload_around_cursor {
        for e in &tab.nav_neighbors.entries {
            push_audio(&mut out, e, max_neighbors);
        }
        // When the RAM allowance permits more than the 4 immediate arrow-key neighbors,
        // expand outward along the visible order around the cursor. This is done in each frame, so it doesn't
        // go far: in a large folder without audio files, it would go through all of it.
        const FAR: usize = 64;
        if out.len() < max_neighbors
            && let Some(pos) = tab.cursor_index()
        {
            for dist in 1..=FAR {
                if out.len() >= max_neighbors {
                    break;
                }
                if let Some(&idx) = tab.visible.order.get(pos + dist)
                    && let Some(e) = tab.listing.entries.get(idx)
                {
                    push_audio(&mut out, e, max_neighbors);
                }
                if let Some(prev) = pos.checked_sub(dist)
                    && let Some(&idx) = tab.visible.order.get(prev)
                    && let Some(e) = tab.listing.entries.get(idx)
                {
                    push_audio(&mut out, e, max_neighbors);
                }
            }
        }
    }
    out
}

/// Pre-decode hovered and cursor-adjacent images into `filespace-cache`'s RAM cache without
/// allocating GPU textures in the main `filespace` process.
fn prefetch_neighbor_images(
    ctx: &egui::Context,
    tab: &crate::workspace::Tab,
    state: &mut InspectorState,
    cfg: &crate::config::Config,
    current: &Path,
    rect: Rect,
) {
    if !cfg.preload_on_hover && !cfg.preload_around_cursor {
        return;
    }
    let Some(client) = crate::ui::preload::shared() else {
        return;
    };
    let ppp = ctx.pixels_per_point();
    let bucket = decode_bucket(rect.width().max(rect.height()) * ppp).min(2048);
    let (_, max_neighbors) = cfg.audio_preload_limits();
    let limit = max_neighbors.min(6);
    let mut cands: Vec<Entry> = Vec::with_capacity(limit);
    let mut push = |e: &Entry| {
        if cands.len() < limit
            && e.kind == EntryKind::File
            && e.path != current
            && AssetCache::is_image(&e.path)
            && !cands.iter().any(|o| o.path == e.path)
        {
            cands.push(e.clone());
        }
    };
    if cfg.preload_on_hover
        && let Some(hovered) =
            crate::ui::views::hovered_file(ctx, crate::ui::views::HOVER_DWELL_MS as f64 / 1000.0)
    {
        push(&hovered);
    }
    if cfg.preload_around_cursor {
        for e in &tab.nav_neighbors.entries {
            push(e);
        }
    }
    for e in cands {
        let key = (e.path.clone(), e.modified, bucket);
        if state.rt.prefetched_images.contains(&key) {
            continue;
        }
        if state.rt.prefetched_images.len() >= 64 {
            state.rt.prefetched_images.remove(0);
        }
        state.rt.prefetched_images.push(key);
        client.decode_asset(e.path, e.modified, bucket, false, true, |_| {});
    }
}

const TOOL_BUTTON_SIZE: f32 = 30.0;

fn tool_button(
    ui: &mut egui::Ui,
    t: &Theme,
    glyph: &str,
    selected: impl Into<Option<bool>>,
    tip: &str,
) -> egui::Response {
    named_tool_button(ui, t, glyph, selected, tip, tip)
}

/// One with another name for screen readers than its tooltip: without its keys, or one that fits while it is pressed.
fn named_tool_button(
    ui: &mut egui::Ui,
    t: &Theme,
    glyph: &str,
    selected: impl Into<Option<bool>>,
    name: &str,
    tip: &str,
) -> egui::Response {
    let (rect, _) =
        ui.allocate_exact_size(vec2(TOOL_BUTTON_SIZE, TOOL_BUTTON_SIZE), Sense::hover());
    // (the tooltip changes when it is pressed, and it would be another button then)
    let id = ui.id().with(name);
    let button = chrome::header_button(ui, rect, id, glyph, true, selected, t);
    button.named(name).tip(tip)
}

fn tool_text_button(
    ui: &mut egui::Ui,
    t: &Theme,
    text: &str,
    selected: impl Into<Option<bool>>,
    tip: &str,
) -> egui::Response {
    let selected = selected.into();
    let s = TOOL_BUTTON_SIZE;
    let font = FontId::proportional((s * 0.5).round());
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, t.text);
    let (rect, resp) =
        ui.allocate_exact_size(vec2((galley.size().x + 10.0).max(s), s), Sense::click());
    if selected == Some(true) {
        ui.painter()
            .rect_filled(rect, t.corner_radius, t.accent.gamma_multiply(0.25));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, t.corner_radius, t.hover);
    }
    let color = if selected == Some(true) {
        t.accent
    } else if resp.hovered() {
        t.text
    } else {
        t.text_dim
    };
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    chrome::name_button(&resp, true, selected);
    resp.tip(tip).described(text)
}

/// Where the content goes. Without the properties below it, a list in there ends above the round
/// corner of the window, as the one in the sidebar does.
fn content_rect(ui: &mut egui::Ui) -> Rect {
    let mut rect = ui.available_rect_before_wrap();
    ui.expand_to_include_rect(rect); // (so that the panel stays as high)
    let round = chrome::corners(ui.ctx(), rect);
    rect.max.y -= f32::from(round.sw.max(round.se));
    rect
}

/// The line between the content and the properties. Call after [`show`].
pub fn properties_edge(ui: &egui::Ui, state: &InspectorState, theme: &Theme) {
    let Some(dock) = state.rt.properties else {
        return;
    };
    let (panel, dock, reach) = match dock {
        InspectorDock::Right => ("inspector-properties", chrome::Dock::Bottom, [4.0, 4.0]),
        InspectorDock::Bottom => ("inspector-properties-side", chrome::Dock::Right, [2.0, 5.0]),
    };
    chrome::panel_edge(ui, theme, panel, dock, reach);
}

/// Which groups of buttons fit the content.
#[derive(Clone, Copy, Default)]
struct Tools {
    image: bool,
    model: bool,
    editable: bool,
    markdown: bool,
}

fn toolbar(
    ui: &mut egui::Ui,
    state: &mut InspectorState,
    sh: &mut Shared,
    path: &Path,
    tools: Tools,
) {
    let Tools {
        image,
        model,
        editable,
        markdown,
    } = tools;
    let t = sh.theme;
    let h = chrome::TOOLBAR_H;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    ui.add_space(-ui.spacing().item_spacing.y);
    ui.painter().rect_filled(rect, 0.0, chrome::header_bg(t));
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, t.separator),
    );
    let (inset, gap) = if rect.width() < 285.0 {
        (10.0, 5.0)
    } else {
        (16.0, 11.0)
    };
    let mut bar = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(vec2(inset, (h - TOOL_BUTTON_SIZE) * 0.5)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    bar.set_clip_rect(rect.intersect(ui.clip_rect()));
    let ui = &mut bar;
    ui.spacing_mut().item_spacing.x = gap;

    if named_tool_button(
        ui,
        t,
        ph::X,
        None,
        "Close Inspector",
        &tip_with_key(sh, "Close Inspector", CommandId::ToggleInspector),
    )
    .clicked()
    {
        sh.run(CommandId::ToggleInspector);
    }
    let (dock_glyph, dock_tip) = match sh.cfg.inspector_dock {
        InspectorDock::Right => (ph::ROWS, "Dock at bottom"),
        InspectorDock::Bottom => (ph::COLUMNS, "Dock at side"),
    };
    if tool_button(ui, t, dock_glyph, None, dock_tip).clicked() {
        sh.run(CommandId::ToggleInspectorDock);
    }
    let collection = crate::fs::starred::is_virtual(path);
    let web = state.web.item.as_ref().map(|item| item.address.clone());
    let pinned = state.pinned.is_some() || web.is_some();
    let pin_tip = if web.is_some() {
        "Close this web address (follow the cursor again)"
    } else if pinned {
        "Unpin (follow the cursor again)"
    } else {
        "Pin this item"
    };
    if !collection
        && named_tool_button(
            ui,
            t,
            if pinned {
                ph::PUSH_PIN_SLASH
            } else {
                ph::PUSH_PIN
            },
            pinned,
            "Pin this item",
            pin_tip,
        )
        .described(if pinned { pin_tip } else { "" })
        .clicked()
    {
        if web.is_some() {
            state.close_web();
            state.pinned = None;
        } else if pinned {
            state.pinned = None;
        } else {
            state.pinned = Some(path.to_path_buf());
        }
    }
    separator(ui, t);
    // Keep image tools and file actions reachable in narrow inspectors.
    if image && rect.width() < 540.0 {
        let response = tool_button(ui, t, ph::MAGNIFYING_GLASS_PLUS, None, "Image view options");
        menu::popup(egui::Popup::menu(&response), |ui| {
            if ui.add(Row::new("", "Fit to panel")).clicked() {
                state.fit = true;
                state.pan = Vec2::ZERO;
                ui.close();
            }
            if ui.add(Row::new("", "Actual size (1:1)")).clicked() {
                state.fit = false;
                state.zoom = 1.0;
                state.pan = Vec2::ZERO;
                ui.close();
            }
            let checked = state.hide_checkerboard;
            if ui
                .add(Row::choice(checked, "Hide transparency checkerboard"))
                .clicked()
            {
                state.hide_checkerboard = !checked;
            }
        });
    } else if image {
        if tool_button(ui, t, ph::CORNERS_OUT, state.fit, "Fit to panel").clicked() {
            state.fit = true;
            state.pan = Vec2::ZERO;
        }
        let one = !state.fit && (state.zoom - 1.0).abs() < 1e-3;
        if tool_text_button(
            ui,
            t,
            "1:1",
            one,
            "Actual size (1 image pixel = 1 screen pixel)",
        )
        .clicked()
        {
            state.fit = false;
            state.zoom = 1.0;
            state.pan = Vec2::ZERO;
        }
        let pct = format!("{:.0}%", state.zoom.max(0.0) * 100.0);
        let z = tool_text_button(ui, t, &pct, None, "Zoom (mouse wheel). Click to fit");
        if z.clicked() {
            state.fit = true;
            state.pan = Vec2::ZERO;
        }
        if tool_button(
            ui,
            t,
            ph::CHECKERBOARD,
            !state.hide_checkerboard,
            "Transparency checkerboard",
        )
        .clicked()
        {
            state.hide_checkerboard = !state.hide_checkerboard;
        }
        separator(ui, t);
    }
    if model {
        if tool_button(ui, t, ph::CUBE, !state.model_source, "3D preview").clicked() {
            state.model_source = false;
        }
        if tool_button(ui, t, ph::FILE_TEXT, state.model_source, "File contents").clicked() {
            state.model_source = true;
        }
        separator(ui, t);
    }
    if markdown {
        let formatted = sh.cfg.inspector_markdown;
        let tip = if formatted {
            "Show the Markdown source"
        } else {
            "Show formatted"
        };
        if named_tool_button(
            ui,
            t,
            ph::MARKDOWN_LOGO,
            formatted,
            "Formatted Markdown",
            tip,
        )
        .clicked()
        {
            sh.run(CommandId::ToggleInspectorMarkdown);
        }
    }
    if !collection && web.is_none() {
        // Keep Edit and Open in the same positions while the editor occupies the properties pane.
        let enabled = !state.trimming();
        let size = vec2(TOOL_BUTTON_SIZE, TOOL_BUTTON_SIZE);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let info = chrome::header_button(
            ui,
            rect,
            ui.id().with("Properties"),
            ph::INFO,
            enabled,
            enabled && state.show_properties,
            t,
        )
        .named("Properties");
        let info = match enabled {
            true => info.tip("Properties"),
            false => {
                let why = "Close the trim editor to show properties";
                info.described(why).tip(why)
            }
        };
        if info.clicked() {
            info.surrender_focus();
            state.show_properties = !state.show_properties;
        }
    }
    if editable {
        let missing = crate::fs::media_edit::tools_missing();
        let size = vec2(TOOL_BUTTON_SIZE, TOOL_BUTTON_SIZE);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let edit = chrome::header_button(
            ui,
            rect,
            ui.id().with("trim"),
            ph::SCISSORS,
            missing.is_none(),
            state.trimming(),
            t,
        )
        .named("Trim or convert");
        let edit = match missing {
            None => edit.tip("Trim or convert"),
            Some(tool) => {
                let why = format!("Install {tool} to trim or convert");
                edit.described(&why).tip(why)
            }
        };
        if edit.clicked() {
            edit.surrender_focus();
            sh.run(CommandId::ToggleInspectorTrim);
        }
    }
    if !collection
        && tool_button(
            ui,
            t,
            ph::ARROW_SQUARE_OUT,
            None,
            if web.is_some() {
                "Open in browser"
            } else {
                "Open in default application"
            },
        )
        .clicked()
    {
        sh.act(match &web {
            Some(address) => Action::OpenInBrowser(address.clone()),
            None => Action::Open {
                path: path.to_path_buf(),
                dest: Destination::CurrentTab,
            },
        });
    }
    if let Some(tip) = &state.web.online {
        let globe = RichText::new(ph::GLOBE).size(17.0).color(t.accent);
        let globe = ui.add(egui::Label::new(globe).sense(Sense::hover()));
        globe.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, tip));
        globe.hover_text(tip);
    }
    // file name, right-aligned
    let name = if collection {
        if crate::fs::starred::is_starred(path) {
            "Starred".into()
        } else {
            "Recent".into()
        }
    } else if let Some(address) = &web {
        address.name()
    } else {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    };
    let avail = ui.available_width() - 6.0;
    if avail > 30.0 {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(4.0);
            let font = egui::TextStyle::Body.resolve(ui.style());
            let text = super::file_labels::plain(
                ui.ctx(),
                &name,
                &font,
                avail,
                sh.cfg.long_names,
                super::name_elision::stem_end(&name),
            );
            let resp = ui.add(
                egui::Label::new(RichText::new(text).font(font).color(t.text))
                    .truncate()
                    .show_tooltip_when_elided(false),
            );
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &name));
            resp.hover_text(&match &web {
                Some(address) => address.as_str().to_owned(),
                None => path.display().to_string(),
            });
        });
    }
}

fn tip_with_key(sh: &Shared, label: &str, id: CommandId) -> String {
    let k = sh.shortcut(id);
    if k.is_empty() {
        label.to_string()
    } else {
        format!("{label}  ({k})")
    }
}

fn separator(ui: &mut egui::Ui, t: &Theme) {
    let (r, _) = ui.allocate_exact_size(vec2(9.0, ui.spacing().interact_size.y), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(r.center().x, r.top() + 3.0),
            pos2(r.center().x, r.bottom() - 3.0),
        ],
        Stroke::new(1.0, t.separator),
    );
}

fn loading(ui: &mut egui::Ui, t: &Theme, rect: Rect) {
    let r = Rect::from_center_size(rect.center(), vec2(18.0, 18.0));
    egui::Spinner::new()
        .size(18.0)
        .color(t.text_dim)
        .paint_at(ui, r);
}

fn message(ui: &mut egui::Ui, t: &Theme, rect: Rect, icon: &str, text: &str) {
    let c = rect.center();
    ui.painter().text(
        c - vec2(0.0, 14.0),
        egui::Align2::CENTER_CENTER,
        icon,
        FontId::proportional(28.0),
        t.text_dim,
    );
    let (font, width) = (FontId::proportional(13.0), (rect.width() - 24.0).max(40.0));
    let text = dialogs::no_lone_word_within(ui, text, &font, width);
    let g = ui.painter().layout(text, font, t.text_dim, width);
    ui.painter()
        .galley(pos2(c.x - g.size().x / 2.0, c.y + 8.0), g, t.text_dim);
}

/// The bars of an area that scrolls both ways and has `all` in it. Each takes room from the other direction, which can make
/// that one necessary too. (egui doesn't see that, and the last line would be out of view without a bar.)
fn both_ways(ui: &egui::Ui, all: Vec2) -> ScrollBarVisibility {
    let (room, bar) = (ui.available_size(), ui.spacing().scroll.allocated_width());
    let over = |axis: usize, taken: f32| (room[axis] - taken).ceil() < all[axis];
    if (over(0, 0.0) && over(1, bar)) || (over(1, 0.0) && over(0, bar)) {
        ScrollBarVisibility::AlwaysVisible
    } else {
        ScrollBarVisibility::VisibleWhenNeeded
    }
}

fn note(ui: &mut egui::Ui, t: &Theme, parts: &[String]) {
    let parts: Vec<&String> = parts.iter().filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return;
    }
    let text = parts
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("  ·  ");
    egui::Frame::new()
        .fill(chrome::header_bg(t))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let text = dialogs::no_lone_word_in(ui, &text, egui::TextStyle::Small);
            ui.label(RichText::new(text).small().color(t.text_dim));
        });
}

// ---- text

fn mono_metrics(ui: &egui::Ui, font: &FontId) -> (f32, f32) {
    ui.ctx()
        .fonts_mut(|f| (f.row_height(font), f.glyph_width(font, '0')))
}

fn expand_tabs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut col = 0usize;
    for ch in s.chars().take(MAX_DRAWN_COLS) {
        if ch == '\t' {
            let n = 4 - col % 4;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else if ch.is_control() {
            out.push('\u{FFFD}');
            col += 1;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    out
}

fn text_view(ui: &mut egui::Ui, sh: &Shared, doc: &TextDoc) {
    let t = sh.theme;
    let mut notes = vec![
        format!("{} lines", doc.lines.len()),
        if doc.lossy {
            format!("{} (invalid characters replaced)", doc.encoding)
        } else {
            doc.encoding.into()
        },
        doc.ending.label().to_string(),
    ];
    if doc.truncated {
        notes.push(format!(
            "Truncated: first {}",
            crate::query::format_size(TEXT_READ_LIMIT as u64)
        ));
    }
    note(ui, t, &notes);
    if doc.lines.is_empty() {
        let r = ui.available_rect_before_wrap();
        message(ui, t, r, ph::FILE_DASHED, "Empty file");
        return;
    }
    let font = FontId::monospace(sh.cfg.inspector_font_size.clamp(6.0, 40.0));
    let (row_h, char_w) = mono_metrics(ui, &font);
    let digits = doc.lines.len().to_string().len().max(2);
    let gutter = digits as f32 * char_w + 14.0;
    let content_w = gutter + 8.0 + doc.max_cols as f32 * char_w + 16.0;
    let gutter_bg = chrome::header_bg(t);
    let line_no = t.text_dim.gamma_multiply(0.75);

    ui.spacing_mut().item_spacing.y = 0.0; // before the rows are counted
    let bars = both_ways(ui, vec2(content_w, doc.lines.len() as f32 * row_h));
    let out = egui::ScrollArea::both()
        .id_salt("inspector-text")
        .scroll_bar_visibility(bars)
        .auto_shrink([false, false])
        .show_rows(ui, row_h, doc.lines.len(), |ui, range| {
            let w = content_w.max(ui.available_width());
            ui.set_min_width(w);
            let clip = ui.clip_rect();
            for i in range {
                let (rect, _) = ui.allocate_exact_size(vec2(w, row_h), Sense::hover());
                let line = &doc.text[doc.lines[i].clone()];
                let shown = expand_tabs(line);
                let p = ui.painter();
                p.text(
                    pos2(rect.left() + gutter + 8.0, rect.top()),
                    egui::Align2::LEFT_TOP,
                    shown,
                    font.clone(),
                    t.text,
                );
                // sticky gutter at the visible left edge
                let gx = clip.left().max(rect.left());
                p.rect_filled(
                    Rect::from_min_size(pos2(gx, rect.top()), vec2(gutter, row_h)),
                    0.0,
                    gutter_bg,
                );
                p.text(
                    pos2(gx + gutter - 6.0, rect.top()),
                    egui::Align2::RIGHT_TOP,
                    (i + 1).to_string(),
                    font.clone(),
                    line_no,
                );
            }
        });
    let area = out.inner_rect;
    let resp = ui.interact(area, Id::new("inspector-text-menu"), Sense::click());
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_role(egui::accesskit::Role::Document);
        node.set_label("Text");
    });
    menu::context(&resp, |ui| {
        if ui.add(Row::new(ph::COPY, "Copy Text")).clicked() {
            ui.ctx().copy_text(doc.text.clone());
            ui.close();
        }
    });
}

fn hex_view(ui: &mut egui::Ui, sh: &mut Shared, path: &Path, lines: &[String], total: u64) {
    let t = sh.theme;
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "Binary file · first {} of {}",
                crate::query::format_size(HEX_LIMIT.min(total as usize) as u64),
                crate::query::format_size(total)
            ))
            .small()
            .color(t.text_dim),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button(format!("{}  Open", ph::ARROW_SQUARE_OUT))
                .hover_text("Open with the default application")
                .clicked()
            {
                sh.act(Action::Open {
                    path: path.to_path_buf(),
                    dest: Destination::CurrentTab,
                });
            }
        });
    });
    let font = FontId::monospace((sh.cfg.inspector_font_size - 1.0).clamp(6.0, 40.0));
    let (row_h, char_w) = mono_metrics(ui, &font);
    let w = 80.0 * char_w + 16.0;
    ui.spacing_mut().item_spacing.y = 0.0; // before the rows are counted
    let bars = both_ways(ui, vec2(w, lines.len() as f32 * row_h));
    egui::ScrollArea::both()
        .id_salt("inspector-hex")
        .scroll_bar_visibility(bars)
        .auto_shrink([false, false])
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            for i in range {
                let (rect, _) = ui
                    .allocate_exact_size(vec2(w.max(ui.available_width()), row_h), Sense::hover());
                let (off, rest) = lines[i].split_at(8);
                ui.painter().text(
                    pos2(rect.left() + 8.0, rect.top()),
                    egui::Align2::LEFT_TOP,
                    off,
                    font.clone(),
                    t.text_dim,
                );
                ui.painter().text(
                    pos2(rect.left() + 8.0 + 8.0 * char_w, rect.top()),
                    egui::Align2::LEFT_TOP,
                    rest,
                    font.clone(),
                    t.text,
                );
            }
        });
}

// ---- folder

fn folder_view(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    path: &Path,
    children: &[Entry],
    truncated: bool,
    error: Option<&str>,
) {
    let t = sh.theme;
    if let Some(e) = error {
        let r = ui.available_rect_before_wrap();
        message(
            ui,
            t,
            r,
            ph::WARNING_CIRCLE,
            &format!("Cannot read folder: {e}"),
        );
        return;
    }
    let show_hidden = sh.cfg.show_hidden;
    let visible: Vec<&Entry> = children
        .iter()
        .filter(|e| show_hidden || !e.hidden)
        .collect();
    // The numbers are those of the list below.
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let n_dirs = visible.iter().filter(|e| e.is_dir()).count();
    let n_files = visible.len() - n_dirs;
    let mut notes = vec![plural(n_dirs, "folder"), plural(n_files, "file")];
    if n_files > 0 {
        let bytes = visible.iter().filter_map(|e| e.size).sum();
        notes.push(crate::query::format_size(bytes));
    }
    if visible.len() < children.len() {
        notes.push(format!("{} hidden", children.len() - visible.len()));
    }
    if truncated {
        notes.push(format!("only the first {FOLDER_LIMIT} counted"));
    }
    note(ui, t, &notes);
    if visible.is_empty() {
        let r = ui.available_rect_before_wrap();
        let text = if children.is_empty() {
            "Empty folder"
        } else {
            "Hidden files are not shown"
        };
        message(ui, t, r, ph::FOLDER_OPEN, text);
        return;
    }
    let fs = sh.cfg.ui_font_size;
    let row_h = t.row_height;
    let mut clicked: Option<(PathBuf, bool)> = None;
    ui.spacing_mut().item_spacing.y = 0.0; // before the rows are counted
    egui::ScrollArea::vertical()
        .id_salt(("inspector-folder", path))
        .auto_shrink([false, false])
        .show_rows(ui, row_h, visible.len(), |ui, range| {
            for i in range {
                let e = visible[i];
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                let resp = resp.named(&e.name);
                if resp.hovered() {
                    ui.painter().rect_filled(rect, 0.0, t.hover);
                } else if sh.cfg.alternating_rows && i % 2 == 1 {
                    ui.painter().rect_filled(rect, 0.0, t.alt_row);
                }
                let ix = rect.left() + 10.0 + fs * 0.55;
                let icon_px = (fs + 2.0).round().max(16.0);
                let icon_rect =
                    egui::Rect::from_center_size(pos2(ix, rect.center().y), vec2(icon_px, icon_px));
                crate::ui::icons::paint_entry_icon(ui.painter(), icon_rect, e, sh, icon_px);
                let size_text = if e.is_dir() {
                    String::new()
                } else {
                    e.size.map(crate::query::format_size).unwrap_or_default()
                };
                let size_g = ui.painter().layout_no_wrap(
                    size_text,
                    FontId::proportional(fs * 0.9),
                    t.text_dim,
                );
                let size_w = size_g.size().x;
                ui.painter().galley(
                    pos2(
                        rect.right() - 10.0 - size_w,
                        rect.center().y - size_g.size().y / 2.0,
                    ),
                    size_g,
                    t.text_dim,
                );
                let tx = rect.left() + 10.0 + fs * 1.1 + 8.0;
                let mut job = egui::text::LayoutJob::simple_singleline(
                    e.name.clone(),
                    FontId::proportional(fs),
                    if e.hidden { t.text_dim } else { t.text },
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(
                    (rect.right() - 20.0 - size_w - tx).max(20.0),
                );
                let g = ui.painter().layout_job(job);
                resp.tip_if_cut(rect.with_max_x(rect.right() - 15.0 - size_w), &g);
                ui.painter()
                    .galley(pos2(tx, rect.center().y - g.size().y / 2.0), g, t.text);
                if resp.double_clicked() {
                    clicked = Some((e.path.clone(), e.is_dir()));
                }
            }
        });
    if let Some((p, is_dir)) = clicked {
        if is_dir {
            sh.act(Action::Navigate {
                tab: None,
                path: p,
                dest: Destination::CurrentTab,
            });
        } else {
            sh.act(Action::Reveal {
                path: p,
                dest: Destination::CurrentTab,
            });
        }
    }
}

// ---- embedded audio / video

fn timestamp(seconds: f64) -> String {
    let n = seconds.max(0.0) as u64;
    if n >= 3600 {
        format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
    } else {
        format!("{}:{:02}", n / 60, n % 60)
    }
}

fn clock(seconds: f64, precise: bool) -> String {
    if !precise {
        return timestamp(seconds);
    }
    // round once to tenths so 59.96 s reads 1:00.0, not 0:60.0
    let tenths = (seconds.max(0.0) * 10.0).round() as u64;
    format!("{}:{:02}.{}", tenths / 600, tenths % 600 / 10, tenths % 10)
}

#[allow(clippy::too_many_arguments)]
fn player_view(
    ui: &mut egui::Ui,
    playback: &mut Playback,
    sh: &mut Shared,
    status: &crate::ui::media::Status,
    kind: MediaKind,
    key: Option<&VisualKey>,
    visual: Option<Result<egui::TextureHandle, String>>,
    trim_cover: Option<egui::TextureHandle>,
) {
    let video = kind == MediaKind::Video;
    let volume = playback.volume.unwrap_or(70.);
    let player = playback.player.as_ref().expect("media has a player");
    let t = sh.theme;
    if let Some(trim) = &mut playback.trim {
        if !trim.show(
            ui,
            sh,
            player,
            status,
            kind,
            key,
            visual,
            trim_cover.as_ref(),
            &mut playback.detail,
            &mut playback.trim_options_open,
        ) {
            trim::pause(player);
            playback.audio.cancel_unfinished();
            playback.detail.cancel();
            playback.playing = false;
            playback.trim = None;
        }
        return;
    }
    let now = ui.input(|i| i.time);
    playback.visual_seek = playback.visual_seek.filter(|seek| now - seek.issued < 1.0);
    let mut position = playback.seek.unwrap_or_else(|| {
        playback
            .visual_seek
            .as_mut()
            .map_or(status.position, |s| s.position(status.position, now))
    });
    let mut slider_seek = false;
    // Anchor the transport at the bottom using this frame's widget sizes. A bottom
    // Panel uses the preceding frame's height and moves the plot after the first pass.
    let available = ui.available_rect_before_wrap();
    let mut controls = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("inspector-player-controls")
            .max_rect(available.shrink(8.))
            .layout(egui::Layout::bottom_up(egui::Align::Min)),
    );
    {
        let ui = &mut controls;
        let mut keep = sh.cfg.inspector_keep_playing;
        const KEEP: &str = "Keep playing when switching files";
        let follow = dialogs::check_box(ui, &mut keep, KEEP)
                .hover_text("While playing, start the next selected media file automatically. Pause to stop. Other files stop sound but preserve this play state.");
        if follow.changed() {
            if follow.contains_pointer() {
                follow.surrender_focus();
            }
            sh.run(CommandId::ToggleInspectorKeepPlaying);
        }
        // A broadcast has nothing to seek in.
        if !status.live {
            ui.spacing_mut().slider_width = ui.available_width();
            let seek = ui
                .add_enabled(
                    status.duration > 0.0 && status.error.is_none(),
                    egui::Slider::new(&mut position, 0.0..=status.duration.max(0.01))
                        .show_value(false),
                )
                .tip("Seek");
            if seek.changed() || seek.drag_stopped() {
                slider_seek = true;
                playback.follow_suspended = false;
                playback.visual_seek = None;
                if seek.dragged() {
                    playback.seek = Some(position);
                } else {
                    seek.surrender_focus();
                    player.seek(position);
                    playback.seek = None;
                    playback.visual_seek = Some(VisualSeek {
                        awaiting_from: Some(status.position),
                        target: position,
                        issued: now,
                        origin: None,
                    });
                }
            }
        }
        ui.horizontal(|ui| {
            let playing = playback.playing && !status.eof;
            let label = if playing {
                format!("{} Pause", ph::PAUSE)
            } else {
                format!("{} Play", ph::PLAY)
            };
            let font = egui::TextStyle::Button.resolve(ui.style());
            let max_label_w = [format!("{} Pause", ph::PAUSE), format!("{} Play", ph::PLAY)]
                .into_iter()
                .map(|text| {
                    ui.painter()
                        .layout_no_wrap(text, font.clone(), t.text)
                        .size()
                        .x
                })
                .fold(0.0f32, f32::max);
            let min_w = (max_label_w + 2.0 * ui.spacing().button_padding.x + 2.0).ceil();
            let play = ui.add_enabled(
                status.error.is_none(),
                egui::Button::new(label).min_size(vec2(min_w, 0.0)),
            );
            if play.clicked() {
                if play.contains_pointer() {
                    play.surrender_focus();
                }
                playback.playing = !playing;
                if status.eof && playback.playing {
                    player.seek(0.0);
                }
                player.pause(!playback.playing);
            }
            ui.add(
                egui::Label::new(
                    RichText::new(if status.live {
                        format!("{} · Live", timestamp(status.position))
                    } else {
                        format!(
                            "{} / {}",
                            timestamp(status.position),
                            timestamp(status.duration)
                        )
                    })
                    .small(),
                )
                .truncate(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut volume = volume;
                ui.spacing_mut().slider_width = 55.0;
                let slider = ui
                    .add(egui::Slider::new(&mut volume, 0.0..=100.0).show_value(false))
                    .tip("Volume");
                if slider.drag_stopped() || slider.clicked() {
                    slider.surrender_focus();
                }
                if slider.changed() {
                    playback.volume = Some(volume);
                    player.volume(volume);
                }
                ui.label(if volume == 0.0 {
                    ph::SPEAKER_SLASH
                } else {
                    ph::SPEAKER_HIGH
                });
            });
        });
    }
    let top = (controls.min_rect().top() - 8.).max(available.top());
    let rect = Rect::from_min_max(available.min, pos2(available.right(), top));
    let mut body = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    body.set_clip_rect(rect.intersect(ui.clip_rect()));
    let ui = &mut body;
    if kind != MediaKind::Audio
        && let Some(error) = &status.error
    {
        message(ui, t, rect, ph::WARNING_CIRCLE, error);
        return;
    } else if kind == MediaKind::Midi {
        if let Some((label, warning)) = &status.instruments {
            let margin = egui::Margin {
                left: 10,
                right: 10,
                top: 8,
                bottom: 2,
            };
            egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                // (as it is: people can copy it, and it is the name of a file)
                let text = format!("Instruments: {label}");
                let line = ui.label(RichText::new(text).small().color(t.text_dim));
                if let Some(warning) = warning {
                    line.hover_text(warning);
                }
            });
            let rect = ui.available_rect_before_wrap();
            if status.seeking {
                loading(ui, t, rect);
            } else {
                message(ui, t, rect, ph::MUSIC_NOTES, "MIDI");
            }
        } else {
            loading(ui, t, rect);
        }

        return;
    }
    // Keep view tabs and right-hand controls clear of the panel's edges and toolbar divider.
    let tab_margin = egui::Margin {
        left: 10,
        right: 10,
        top: 8,
        bottom: 2,
    };
    let mut audio_plot_state = None;
    if !video && let Some(key) = key {
        let mode = key.mode;
        let dur = if status.loaded { status.duration } else { 0.0 };
        // smallest window: a quarter second (or the whole track if shorter)
        let min_len = if dur > 0.0 {
            (0.25 / dur).min(1.0)
        } else {
            1.0
        };
        if dur > 0.0 {
            playback.zoom.clamp_min_len(min_len);
        }
        let enabled = sh.cfg.inspector_follow_playhead;
        let playing = playback.playing && !status.eof;
        let following_clock = enabled
            && !playback.follow_suspended
            && playing
            && playback.zoom.zoomed()
            && playback.seek.is_none()
            && !slider_seek
            && playback
                .visual_seek
                .is_none_or(|seek| seek.awaiting_from.is_none());
        let shown_time = if following_clock {
            status.display_position(std::time::Instant::now())
        } else {
            position
        };
        let pf = f64::from(crate::ui::audio_visual::fraction(shown_time, dur));
        if slider_seek {
            // The seek bar also works while a newly selected visualization is still rendering.
            playback.zoom = playback.zoom.following(pf, enabled, true);
            playback.zoom_changed = now;
        }
        let can_zoom = mode != AudioView::None
            && matches!(visual, Some(Ok(_)))
            && dur > 0.0
            && dur <= crate::ui::audio_visual::MAX_SECONDS;
        audio_plot_state = Some((key, mode, dur, min_len, enabled, playing, pf, can_zoom));
    }
    let draw_zoom_cluster = |ui: &mut egui::Ui,
                             zoom: &mut TimeZoom,
                             zoom_changed: &mut f64,
                             visual_seek: &mut Option<VisualSeek>,
                             follow_suspended: bool,
                             sh: &mut Shared,
                             can_zoom: bool,
                             enabled: bool,
                             min_len: f64,
                             pf: f64| {
        // Keep the entire cluster together, wrapping only when the actual tabs leave
        // too little width. The fixed control widths are independent of their state.
        let row_h = ui.spacing().interact_size.y;
        let button_width = row_h.min(26.0);
        let gap = 4.0;
        let buttons = 4. * button_width + 3. * gap;
        let remaining = ui.available_size_before_wrap().x;
        let width = if remaining >= buttons {
            remaining
        } else {
            ui.max_rect().width()
        };
        let show_factor = width >= buttons + 52. + gap;
        ui.allocate_ui_with_layout(
            vec2(width, row_h),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = gap;
                if !can_zoom {
                    ui.disable();
                }
                let zoomed = zoom.zoomed();
                let (glyph, color) = match (enabled, follow_suspended) {
                    (false, _) => (ph::CROSSHAIR_SIMPLE, t.text_dim),
                    (true, true) => (ph::CROSSHAIR, t.accent.gamma_multiply(0.55)),
                    (true, false) => (ph::CROSSHAIR, t.accent),
                };
                let follow = ui
                    .add(
                        egui::Button::new(RichText::new(glyph).color(color))
                            .frame(false)
                            .min_size(vec2(button_width, row_h))
                            .selected(enabled),
                    )
                    .tip(if enabled && follow_suspended {
                        "Follow playhead (suspended by panning — click to resume)"
                    } else {
                        "Follow playhead"
                    });
                if follow.clicked() {
                    sh.run(CommandId::ToggleInspectorFollowPlayhead);
                }
                let anchor = (enabled && !follow_suspended).then_some(pf);
                let reset = ui
                    .add_enabled(
                        zoomed,
                        egui::Button::new(ph::ARROWS_OUT_LINE_HORIZONTAL)
                            .frame(false)
                            .min_size(vec2(button_width, row_h)),
                    )
                    .named("Show the whole track")
                    .tip("Show the whole track (double-click)");
                let zin = ui
                    .add_enabled(
                        zoom.len() > min_len + 1e-9,
                        egui::Button::new(ph::MAGNIFYING_GLASS_PLUS)
                            .frame(false)
                            .min_size(vec2(button_width, row_h)),
                    )
                    .named("Zoom in")
                    .tip("Zoom in (scroll over the picture)");
                let zout = ui
                    .add_enabled(
                        zoomed,
                        egui::Button::new(ph::MAGNIFYING_GLASS_MINUS)
                            .frame(false)
                            .min_size(vec2(button_width, row_h)),
                    )
                    .tip("Zoom out");
                let before = *zoom;
                if reset.clicked() {
                    *zoom = Default::default();
                }
                if zin.clicked() {
                    zoom.zoom_at(2.0, 0.5, min_len, anchor);
                }
                if zout.clicked() {
                    zoom.zoom_at(0.5, 0.5, min_len, anchor);
                }
                for r in [follow, reset, zin, zout] {
                    if r.clicked() {
                        r.surrender_focus();
                    }
                }
                if *zoom != before {
                    *zoom_changed = now;
                    if let Some(seek) = visual_seek {
                        seek.origin = None;
                    }
                }
                if show_factor {
                    ui.add_sized(
                        [52., row_h],
                        egui::Label::new(
                            RichText::new(format!("{:.1}×", 1.0 / zoom.len()))
                                .small()
                                .color(t.text_dim),
                        )
                        .truncate(),
                    );
                }
            },
        );
    };
    if kind == MediaKind::Module {
        let module = status.tracker.as_ref();
        let mode = sh.cfg.inspector_audio_view;
        let Some(module_view) = kind.ready_view(
            status.loaded,
            module.is_some(),
            sh.cfg.inspector_module_view,
            mode,
        ) else {
            loading(ui, t, rect);
            return;
        };
        // (selected, label, command) of each tab; modules put their views in front.
        let mut tabs = Vec::new();
        if let Some(module) = module {
            tabs.push((
                module_view == ModuleView::Pattern,
                "Pattern",
                CommandId::ModuleViewPattern,
            ));
            tabs.push((
                module_view == ModuleView::Samples,
                module.info.voices().0,
                CommandId::ModuleViewSamples,
            ));
        }
        for (mode, command) in [
            (AudioView::None, CommandId::AudioViewNone),
            (AudioView::Waveform, CommandId::AudioViewWaveform),
            (AudioView::Spectrogram, CommandId::AudioViewSpectrogram),
        ] {
            if module.is_none() || mode != AudioView::None {
                let selected =
                    module_view == ModuleView::Audio && sh.cfg.inspector_audio_view == mode;
                tabs.push((selected, mode.label(), command));
            }
        }
        let show_pattern_switches = module.is_some() && module_view == ModuleView::Pattern;
        egui::Frame::new().inner_margin(tab_margin).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                // Slightly smaller text keeps four tabs on one line in a narrow Inspector.
                let mut font = egui::TextStyle::Button.resolve(ui.style());
                let smallest = (font.size * 0.85).max(9.0);
                let padding = ui.spacing().button_padding.x;
                let gap = ui.spacing().item_spacing.x;
                let room = ui.available_width();
                let measure_tab = |ui: &egui::Ui, label: &str, font: &FontId| {
                    ui.painter()
                        .layout_no_wrap(label.to_owned(), font.clone(), Color32::WHITE)
                        .size()
                        .x
                        + 2.0 * padding
                };
                loop {
                    let text: f32 = tabs
                        .iter()
                        .map(|(_, label, _)| measure_tab(ui, label, &font))
                        .sum();
                    let gaps = gap * tabs.len().saturating_sub(1) as f32;
                    if text + gaps <= room || font.size <= smallest {
                        break;
                    }
                    font.size = (font.size - 0.5).max(smallest);
                }
                for (selected, label, command) in tabs {
                    let text = RichText::new(label).font(font.clone());
                    let response = ui.selectable_label(selected, text);
                    if response.clicked() {
                        response.surrender_focus();
                        sh.run(command);
                        let audio = matches!(
                            command,
                            CommandId::AudioViewNone
                                | CommandId::AudioViewWaveform
                                | CommandId::AudioViewSpectrogram
                        );
                        if module.is_some() && audio {
                            sh.run(CommandId::ModuleViewAudio);
                        }
                    }
                }
                if show_pattern_switches {
                    let row_h = ui.spacing().interact_size.y;
                    let switches_w = measure_tab(ui, "Compact", &font)
                        + measure_tab(ui, "Fit", &font)
                        + gap;
                    let remaining = ui.available_size_before_wrap().x;
                    let width = if remaining >= switches_w {
                        remaining
                    } else {
                        ui.max_rect().width()
                    };
                    ui.allocate_ui_with_layout(
                        vec2(width, row_h),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            let fit = ui
                                .selectable_label(
                                    sh.cfg.inspector_module_fit,
                                    RichText::new("Fit").font(font.clone()),
                                )
                                .hover_text("Squeeze all channels into the panel, dropping detail when they do not fit");
                            if fit.clicked() {
                                fit.surrender_focus();
                                sh.run(CommandId::ToggleModuleFit);
                            }
                            let compact = ui
                                .selectable_label(
                                    sh.cfg.inspector_module_compact,
                                    RichText::new("Compact").font(font.clone()),
                                )
                                .hover_text("Show only notes and instruments, to fit more channels");
                            if compact.clicked() {
                                compact.surrender_focus();
                                sh.run(CommandId::ToggleModuleCompact);
                            }
                        },
                    );
                } else if module_view == ModuleView::Audio
                    && let Some((_, _, _, min_len, enabled, _, pf, can_zoom)) = audio_plot_state
                {
                    draw_zoom_cluster(
                        ui,
                        &mut playback.zoom,
                        &mut playback.zoom_changed,
                        &mut playback.visual_seek,
                        playback.follow_suspended,
                        sh,
                        can_zoom,
                        enabled,
                        min_len,
                        pf,
                    );
                }
            });
        });
        if let Some(module) = module
            && module_view != ModuleView::Audio
        {
            let size = sh.cfg.inspector_font_size;
            let actions = if module_view == ModuleView::Samples {
                crate::ui::tracker_view::samples(ui, t, module, size)
            } else {
                let view = crate::ui::tracker_view::View {
                    compact: sh.cfg.inspector_module_compact,
                    fit: sh.cfg.inspector_module_fit,
                };
                crate::ui::tracker_view::pattern(ui, t, module, view, size)
            };
            if let Some(seconds) = actions.seek {
                player.seek(seconds);
            }
            if let Some((channel, muted)) = actions.mute {
                player.mute(channel, muted);
            }
            return;
        }
        if let Some(note) = &status.tracker_note {
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(10, 2))
                .show(ui, |ui| {
                    let note = dialogs::no_lone_word_in(ui, note, egui::TextStyle::Small);
                    ui.label(RichText::new(note).small().color(t.text_dim));
                });
        }
        if mode == AudioView::None {
            message(
                ui,
                t,
                ui.available_rect_before_wrap(),
                ph::MUSIC_NOTES,
                "Audio",
            );
            return;
        }
    }
    if video {
        if let Some(tex) = &status.texture {
            let size = tex.size_vec2();
            let scale = (rect.width() / size.x).min(rect.height() / size.y).max(0.0);
            ui.painter().image(
                tex.id(),
                Rect::from_center_size(rect.center(), size * scale),
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else if status.loaded && !status.has_video {
            let title = status.title.as_deref().unwrap_or("Audio");
            message(ui, t, rect, ph::MUSIC_NOTES, title);
        } else {
            loading(ui, t, rect);
        }
    } else if let Some((key, mode, dur, min_len, enabled, playing, mut pf, can_zoom)) =
        audio_plot_state
    {
        if kind == MediaKind::Audio {
            egui::Frame::new().inner_margin(tab_margin).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                    for (mode, command) in [
                        (AudioView::None, CommandId::AudioViewNone),
                        (AudioView::Waveform, CommandId::AudioViewWaveform),
                        (AudioView::Spectrogram, CommandId::AudioViewSpectrogram),
                    ] {
                        let response =
                            ui.selectable_label(sh.cfg.inspector_audio_view == mode, mode.label());
                        if response.clicked() {
                            response.surrender_focus();
                            sh.run(command);
                        }
                    }
                    draw_zoom_cluster(
                        ui,
                        &mut playback.zoom,
                        &mut playback.zoom_changed,
                        &mut playback.visual_seek,
                        playback.follow_suspended,
                        sh,
                        can_zoom,
                        enabled,
                        min_len,
                        pf,
                    );
                });
            });
        }
        let area = ui.available_rect_before_wrap().shrink2(vec2(16., 28.));
        let plot = Rect::from_center_size(
            area.center() - vec2(0., 11.),
            vec2(area.width().max(1.), (area.height() - 22.).clamp(1., 320.)),
        );
        let show_surface = mode != AudioView::None
            || (visual.is_none()
                && matches!(
                    &playback.picture.held,
                    Some((_, previous, _)) if *previous != AudioView::None
                ));
        if show_surface {
            ui.painter().rect_filled(plot, 0., t.surface);
        }
        let mut status_line = status.error.as_deref();
        if mode == AudioView::None || !playback.zoom.zoomed() || !matches!(visual, Some(Ok(_))) {
            playback.detail.cancel();
        }
        match visual {
            Some(Ok(texture)) if mode == AudioView::None => {
                paint_audio_picture(
                    ui,
                    plot,
                    &texture,
                    mode,
                    TimeZoom::default(),
                    Color32::WHITE,
                );
                playback.picture.held = Some((texture, mode, TimeZoom::default()));
                playback.picture.waiting = None;
            }
            Some(Ok(texture)) => {
                let hit = ui.allocate_rect(plot, Sense::click_and_drag());
                hit.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Image, true, mode.label())
                });
                let hit = hit.tip("Click to seek · Scroll to zoom · Shift+scroll to pan · Double-click for the whole track");
                let before = playback.zoom;
                if dur > 0.0 && hit.hovered() {
                    let (scroll, pinch, pointer) = ui
                        .input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.pointer.hover_pos()));
                    let x = pointer
                        .map(|p| ((p.x - plot.left()) / plot.width()) as f64)
                        .unwrap_or(0.5);
                    let factor = pinch as f64 * (scroll.y as f64 * 0.004).exp();
                    if (factor - 1.0).abs() > 1e-6 {
                        let anchor = (enabled && !playback.follow_suspended).then_some(pf);
                        playback.zoom.zoom_at(factor, x, min_len, anchor);
                        if let Some(seek) = &mut playback.visual_seek {
                            seek.origin = None;
                        }
                    }
                    if scroll.x != 0.0 && playback.zoom.zoomed() {
                        playback.follow_suspended = enabled;
                        playback
                            .zoom
                            .pan(-(scroll.x / plot.width()) as f64 * playback.zoom.len());
                    }
                    if scroll != Vec2::ZERO {
                        ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
                    }
                }
                if hit.double_clicked() {
                    playback.zoom = Default::default();
                }
                // only the user's zooming and panning waits for the view to settle
                if playback.zoom != before {
                    playback.zoom_changed = now;
                }
                // Map the gesture through the picture actually under the pointer. Hold
                // that window throughout a drag so a stationary pointer cannot seek again
                // just because playback advanced.
                let scrubbing = hit.is_pointer_button_down_on() || hit.dragged();
                let picture_seek = !hit.double_clicked()
                    && (hit.clicked() || hit.dragged() || hit.drag_stopped())
                    && dur > 0.0;
                if picture_seek && let Some(pos) = hit.interact_pointer_pos() {
                    pf = playback
                        .zoom
                        .at(((pos.x - plot.left()) / plot.width()) as f64);
                    let target = pf * dur;
                    player.seek(target);
                    playback.follow_suspended = false;
                    playback.visual_seek = Some(VisualSeek {
                        awaiting_from: Some(status.position),
                        target,
                        issued: now,
                        origin: playing.then_some(playback.zoom),
                    });
                    playback.zoom_changed = now;
                }
                let following = enabled && !playback.follow_suspended;
                if !scrubbing {
                    playback.zoom = playback
                        .zoom
                        .following(pf, following, playing || picture_seek);
                    if playing && following && playback.zoom.zoomed() && !status.paused {
                        if let Some(window) = playback
                            .visual_seek
                            .and_then(|seek| seek.glide(playback.zoom, now))
                        {
                            playback.zoom = window;
                        }
                        ui.ctx().request_repaint();
                    }
                }
                let z = playback.zoom;
                let painter = ui.painter_at(plot);
                // the whole-track picture stretched, then the sharp window on top once rendered
                paint_audio_picture(ui, plot, &texture, mode, z, Color32::WHITE);
                playback.picture.held = Some((texture, mode, z));
                playback.picture.waiting = None;
                if z.zoomed() && dur > 0.0 {
                    let (s, e) = (z.start * dur, z.end * dur);
                    if let Some((ds, de, tex)) = playback.detail.ready(key, s..e, ui.ctx()) {
                        let (a, b) = (s.max(ds), e.min(de));
                        if b > a {
                            let sx =
                                |v: f64| plot.left() + ((v - s) / (e - s)) as f32 * plot.width();
                            let u = |v: f64| ((v - ds) / (de - ds)) as f32;
                            let r = Rect::from_x_y_ranges(sx(a)..=sx(b), plot.y_range());
                            // the waveform picture is transparent around the wave: hide the stretched one below
                            painter.rect_filled(r, 0., t.surface);
                            painter.image(
                                tex.id(),
                                r,
                                Rect::from_min_max(pos2(u(a), 0.), pos2(u(b), 1.)),
                                Color32::WHITE,
                            );
                        }
                    }
                    let px = plot.width() * ui.ctx().pixels_per_point();
                    let width_bucket = (px.ceil() as usize).div_ceil(64);
                    if width_bucket != playback.detail_pixel_width {
                        playback.detail_pixel_width = width_bucket;
                        playback.zoom_changed = now;
                    }
                    let remaining = playback.zoom_changed + 0.25 - now;
                    if remaining <= 0.0 {
                        if let Some((start, end, width)) = playback.detail.next_window(
                            key,
                            s..e,
                            dur,
                            px,
                            playing && following,
                            ui.input(|i| i.max_texture_side),
                        ) {
                            playback.detail.request(key, start, end, width, ui.ctx());
                        }
                    } else {
                        ui.ctx()
                            .request_repaint_after(Duration::from_secs_f64(remaining));
                    }
                } else {
                    // back to the whole track: stop a running detail render, drop the picture
                    playback.detail.cancel();
                }
                if (z.start..=z.end).contains(&pf) {
                    let x = plot.left() + plot.width() * ((pf - z.start) / z.len()) as f32;
                    painter.line_segment(
                        [pos2(x, plot.top()), pos2(x, plot.bottom())],
                        egui::Stroke::new(4., Color32::BLACK),
                    );
                    painter.line_segment(
                        [pos2(x, plot.top()), pos2(x, plot.bottom())],
                        egui::Stroke::new(2., Color32::WHITE),
                    );
                }
                if z.zoomed() {
                    // scroll bar: where the visible window sits in the track; drag the thumb to
                    // pan, press the track to jump there (the hit area is taller than the bar)
                    let strip = Rect::from_x_y_ranges(
                        plot.x_range(),
                        plot.bottom() + 8.0..=plot.bottom() + 18.0,
                    );
                    let bar = ui.interact(
                        strip.expand2(vec2(0.0, 5.0)),
                        ui.id().with("audio_scrollbar"),
                        Sense::click_and_drag(),
                    );
                    bar.widget_info(|| {
                        let name = "Visible part of the track";
                        egui::WidgetInfo::labeled(egui::WidgetType::ScrollBar, true, name)
                    });
                    let thumb_w = (strip.width() * z.len() as f32)
                        .max(24.0)
                        .min(strip.width());
                    // the thumb keeps a minimum width: map positions through the free track length
                    let free = (strip.width() - thumb_w).max(1.0);
                    let span = (1.0 - z.len()).max(1e-9);
                    let thumb_x = |z: &TimeZoom| strip.left() + free * (z.start / span) as f32;
                    let thumb =
                        Rect::from_x_y_ranges(thumb_x(&z)..=thumb_x(&z) + thumb_w, strip.y_range());
                    if bar.is_pointer_button_down_on() || bar.dragged() {
                        if let Some(p) = bar.interact_pointer_pos() {
                            if bar.drag_started() && !thumb.expand2(vec2(0.0, 5.0)).contains(p) {
                                // jump: center the thumb under the pointer
                                let start =
                                    ((p.x - strip.left() - thumb_w / 2.0) / free) as f64 * span;
                                playback
                                    .zoom
                                    .pan(start.clamp(0.0, span) - playback.zoom.start);
                            } else if bar.dragged() {
                                playback.zoom.pan((bar.drag_delta().x / free) as f64 * span);
                            }
                        }
                    } else if bar.clicked()
                        && let Some(p) = bar.interact_pointer_pos()
                        && !thumb.contains(p)
                    {
                        let start = ((p.x - strip.left() - thumb_w / 2.0) / free) as f64 * span;
                        playback
                            .zoom
                            .pan(start.clamp(0.0, span) - playback.zoom.start);
                    }
                    if playback.zoom != z {
                        playback.follow_suspended = enabled;
                        playback.zoom_changed = now;
                        ui.ctx().request_repaint();
                    }
                    let active = bar.hovered() || bar.dragged();
                    if active {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                    if bar.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                    ui.painter().rect_filled(
                        strip,
                        5.0,
                        t.text.gamma_multiply(if active { 0.18 } else { 0.12 }),
                    );
                    let thumb = Rect::from_x_y_ranges(
                        thumb_x(&playback.zoom)..=thumb_x(&playback.zoom) + thumb_w,
                        strip.y_range(),
                    );
                    ui.painter().rect_filled(
                        thumb,
                        5.0,
                        if active {
                            t.accent
                        } else {
                            t.accent.gamma_multiply(0.85)
                        },
                    );
                }
                if mode == AudioView::Spectrogram && status_line.is_none() {
                    status_line = Some("Frequency: low → high (bottom to top)");
                }
            }
            Some(Err(error)) => {
                playback.picture = Default::default();
                message(
                    ui,
                    t,
                    plot,
                    if mode == AudioView::None {
                        ph::MUSIC_NOTES
                    } else {
                        ph::WARNING_CIRCLE
                    },
                    &error,
                );
            }
            None => {
                if let Some((texture, previous, crop)) = &playback.picture.held {
                    paint_audio_picture(
                        ui,
                        plot,
                        texture,
                        *previous,
                        *crop,
                        Color32::from_white_alpha(145),
                    );
                } else {
                    let delay = playback.picture.spinner_delay(key, now);
                    if delay.is_zero() {
                        loading(ui, t, plot);
                    } else {
                        ui.ctx().request_repaint_after(delay);
                    }
                }
            }
        }
        if let Some(text) = status_line {
            ui.painter().text(
                plot.left_top() - vec2(0., 8.),
                egui::Align2::LEFT_BOTTOM,
                text,
                FontId::proportional(12.),
                t.text_dim,
            );
        }
        if mode != AudioView::None {
            let z = playback.zoom;
            let precise = z.zoomed() && z.len() * dur < 60.0;
            let label_y = plot.bottom() + 24.;
            for (x, align, fraction) in [
                (plot.left(), egui::Align2::LEFT_TOP, z.start),
                (plot.right(), egui::Align2::RIGHT_TOP, z.end),
            ] {
                let text = if dur > 0. {
                    clock(fraction * dur, precise)
                } else {
                    "–:––".into()
                };
                ui.painter().text(
                    pos2(x, label_y),
                    align,
                    text,
                    FontId::proportional(12.),
                    t.text_dim,
                );
            }
        }
    }
}

fn paint_audio_picture(
    ui: &egui::Ui,
    plot: Rect,
    texture: &egui::TextureHandle,
    mode: AudioView,
    crop: TimeZoom,
    tint: Color32,
) {
    let dest = if mode == AudioView::None {
        let size = texture.size_vec2();
        let scale = (plot.width() / size.x).min(plot.height() / size.y);
        Rect::from_center_size(plot.center(), size * scale)
    } else {
        plot
    };
    ui.painter_at(plot).image(
        texture.id(),
        dest,
        Rect::from_min_max(pos2(crop.start as f32, 0.), pos2(crop.end as f32, 1.)),
        tint,
    );
}

// ---- media, documents and archives

fn preview_view(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    path: &Path,
    entry: Option<&Entry>,
    title: &str,
    (text, is_message): (&str, bool),
    thumbnail: bool,
) {
    note(ui, sh.theme, &[title.into()]);
    if thumbnail {
        let available = ui.available_rect_before_wrap();
        let height = if text.is_empty() {
            available.height()
        } else {
            (available.height() * 0.58).max(0.0)
        };
        let (rect, _) = ui.allocate_exact_size(vec2(available.width(), height), Sense::hover());
        match sh.assets.image(path, entry.and_then(|e| e.modified), 1024) {
            Asset::Ready { tex, .. } => {
                let size = tex.size_vec2();
                let area = rect.shrink(12.0);
                let scale = (area.width() / size.x)
                    .min(area.height() / size.y)
                    .clamp(0.0, 1.0);
                let dest = Rect::from_center_size(rect.center(), size * scale);
                ui.painter().image(
                    tex.id(),
                    dest,
                    Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            Asset::Loading => loading(ui, sh.theme, rect),
            Asset::Failed(_) | Asset::None => message(
                ui,
                sh.theme,
                rect,
                ph::FILE,
                "Visual preview unavailable · open externally to view",
            ),
        }
    }
    if !text.is_empty() {
        egui::ScrollArea::both()
            .id_salt(("inspector-preview", path))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new().inner_margin(12.0).show(ui, |ui| {
                    let font = FontId::monospace(sh.cfg.inspector_font_size);
                    let text = match is_message {
                        true => dialogs::no_lone_word_within(ui, text, &font, ui.available_width()),
                        false => text.to_owned(),
                    };
                    let text = RichText::new(text).font(font).color(sh.theme.text);
                    ui.add(egui::Label::new(text).selectable(true));
                });
            });
    }
}

// ---- unsupported

fn unsupported(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    path: &Path,
    entry: Option<&Entry>,
    reason: Option<&str>,
) {
    let t = sh.theme;
    let rect = ui.available_rect_before_wrap();
    let c = rect.center() - vec2(0.0, 30.0);
    match entry {
        Some(e) => {
            // large theme icon (Phosphor glyph while it loads)
            crate::ui::icons::paint_entry_icon(
                ui.painter(),
                Rect::from_center_size(c, vec2(64.0, 64.0)),
                e,
                sh,
                64.0,
            );
        }
        None => {
            ui.painter().text(
                c,
                egui::Align2::CENTER_CENTER,
                ph::FILE,
                FontId::proportional(64.0),
                t.text_dim,
            );
        }
    }
    let label = entry.map(crate::ui::icons::type_label).unwrap_or_default();
    let mut y = c.y + 44.0;
    for (text, col) in [
        (label, t.text),
        (
            reason.unwrap_or("No preview available").to_string(),
            t.text_dim,
        ),
    ] {
        if text.is_empty() {
            continue;
        }
        let font = FontId::proportional(sh.cfg.ui_font_size);
        let width = (rect.width() - 24.0).max(40.0);
        let text = dialogs::no_lone_word_within(ui, &text, &font, width);
        let g = ui.painter().layout(text, font, col, width);
        ui.painter()
            .galley(pos2(c.x - g.size().x / 2.0, y), g.clone(), col);
        y += g.size().y + 4.0;
    }
    let is_dir = entry.is_some_and(|e| e.is_dir());
    if entry.is_some() && !is_dir {
        let label = format!("{}  Open externally", ph::ARROW_SQUARE_OUT);
        let font = FontId::proportional(sh.cfg.ui_font_size);
        let width = (ui
            .painter()
            .layout_no_wrap(label.clone(), font, t.text)
            .size()
            .x
            + 24.0)
            .min(rect.width() - 24.0);
        let b = Rect::from_center_size(pos2(c.x, y + 24.0), vec2(width, chrome::BUTTON));
        let resp = ui
            .put(
                b,
                egui::Button::new(label).wrap_mode(egui::TextWrapMode::Truncate),
            )
            .hover_text("Open in the default application for this file type");
        if resp.clicked() {
            sh.act(Action::Open {
                path: path.to_path_buf(),
                dest: Destination::CurrentTab,
            });
        }
    }
}

// ---- image

/// Smallest decode bucket that covers `needed` physical pixels (512 … 4096).
pub fn decode_bucket(needed: f32) -> u32 {
    let mut b = 512u32;
    while (b as f32) < needed && b < 4096 {
        b *= 2;
    }
    b
}

/// Zoom (image px → physical px) that fits `dims` into `view` points, never enlarging.
pub fn fit_zoom(dims: Vec2, view: Vec2, ppp: f32) -> f32 {
    if dims.x <= 0.0 || dims.y <= 0.0 {
        return 1.0;
    }
    ((view.x / dims.x).min(view.y / dims.y) * ppp).clamp(1e-4, 1.0)
}

/// New pan so that the image point under `pointer` (relative to view center) stays fixed
/// when the display scale changes from `old_scale` to `new_scale` (points per image px).
pub fn zoom_pan(pan: Vec2, pointer: Vec2, old_scale: f32, new_scale: f32) -> Vec2 {
    let u = (pointer - pan) / old_scale;
    pointer - u * new_scale
}

/// Clamp pan so the image never leaves more empty space than necessary.
pub fn clamp_pan(pan: Vec2, disp: Vec2, view: Vec2) -> Vec2 {
    let mx = ((disp.x - view.x) / 2.0).max(0.0);
    let my = ((disp.y - view.y) / 2.0).max(0.0);
    vec2(pan.x.clamp(-mx, mx), pan.y.clamp(-my, my))
}

fn checker_texture(state: &mut InspectorState, ctx: &egui::Context) -> egui::TextureId {
    state
        .rt
        .checker
        .get_or_insert_with(|| {
            let (a, b) = (Color32::from_gray(255), Color32::from_gray(214));
            let img = egui::ColorImage::new([2, 2], vec![a, b, b, a]);
            ctx.load_texture(
                "inspector-checker",
                img,
                egui::TextureOptions::NEAREST_REPEAT,
            )
        })
        .id()
}

fn image_view(
    ui: &mut egui::Ui,
    state: &mut InspectorState,
    sh: &mut Shared,
    path: &Path,
    mtime: Option<SystemTime>,
    rect: Rect,
) {
    let t = sh.theme;
    let ppp = ui.ctx().pixels_per_point();
    let view = rect.shrink(1.0);
    if view.width() < 8.0 || view.height() < 8.0 {
        return;
    }
    if state.zoom <= 0.0 {
        state.zoom = 1.0;
    }

    // dims first (from a previous decode) to decide the decode size
    let known_dims = sh
        .assets
        .image_dims(path)
        .map(|d| vec2(d[0] as f32, d[1] as f32));
    let fit_needed = view.width().max(view.height()) * ppp;
    let needed = match (state.fit, known_dims) {
        (false, Some(d)) => (d.x.max(d.y) * state.zoom)
            .min(4096.0)
            .max(fit_needed.min(d.x.max(d.y))),
        _ => fit_needed,
    };
    let asset = sh.assets.image(path, mtime, decode_bucket(needed));
    let tex = match asset {
        Asset::Ready { tex, .. } => {
            state.rt.last_image = Some((path.to_path_buf(), tex.clone()));
            Some(tex)
        }
        Asset::Loading => {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            state
                .rt
                .last_image
                .as_ref()
                .filter(|(p, _)| p == path)
                .map(|(_, t)| t.clone())
        }
        Asset::Failed(e) => {
            message(
                ui,
                t,
                rect,
                ph::WARNING_CIRCLE,
                &format!("Cannot decode image: {e}"),
            );
            return;
        }
        Asset::None => {
            message(ui, t, rect, ph::IMAGE, "No preview available");
            return;
        }
    };
    let Some(tex) = tex else {
        loading(ui, t, rect);
        return;
    };
    let dims = known_dims.unwrap_or_else(|| tex.size_vec2());

    let fitz = fit_zoom(dims, view.size(), ppp);
    if state.fit {
        state.zoom = fitz;
        state.pan = Vec2::ZERO;
    }
    let scale = |z: f32| z / ppp; // points per image pixel

    // ---- interaction
    let id = Id::new("inspector-image");
    let resp = ui.interact(view, id, Sense::click_and_drag());
    let picture = |name| move || egui::WidgetInfo::labeled(egui::WidgetType::Image, true, name);
    resp.widget_info(picture("Preview"));
    let pointer = resp.hover_pos();
    if let Some(p) = pointer {
        let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
        let factor = (scroll * 0.0025).exp() * pinch;
        if (factor - 1.0).abs() > 1e-4 {
            let new_zoom = (state.zoom * factor).clamp(fitz.min(0.05), 32.0);
            let rel = p - view.center();
            state.pan = zoom_pan(state.pan, rel, scale(state.zoom), scale(new_zoom));
            state.zoom = new_zoom;
            state.fit = false;
        }
    }
    if resp.dragged() {
        state.pan += resp.drag_delta();
        state.fit = false;
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if resp.hovered() && dims.x * scale(state.zoom) > view.width() + 0.5 {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    if resp.double_clicked() {
        if state.fit || (state.zoom - fitz).abs() < 1e-3 {
            let rel = pointer.map(|p| p - view.center()).unwrap_or(Vec2::ZERO);
            state.pan = zoom_pan(state.pan, rel, scale(state.zoom), scale(1.0));
            state.zoom = 1.0;
            state.fit = false;
        } else {
            state.fit = true;
            state.zoom = fitz;
            state.pan = Vec2::ZERO;
        }
    }
    let disp = dims * scale(state.zoom);
    state.pan = clamp_pan(state.pan, disp, view.size());
    let img_rect = Rect::from_center_size(view.center() + state.pan, disp);

    // ---- paint
    let painter = ui.painter_at(view);
    let shown = img_rect.intersect(view);
    if !state.hide_checkerboard && shown.is_positive() {
        let cell = 8.0;
        let tint = if t.dark {
            Color32::from_gray(66)
        } else {
            Color32::WHITE
        };
        let tex_id = checker_texture(state, ui.ctx());
        let uv = Rect::from_min_max(
            pos2(
                (shown.left() - img_rect.left()) / (2.0 * cell),
                (shown.top() - img_rect.top()) / (2.0 * cell),
            ),
            pos2(
                (shown.right() - img_rect.left()) / (2.0 * cell),
                (shown.bottom() - img_rect.top()) / (2.0 * cell),
            ),
        );
        painter.image(tex_id, shown, uv, tint);
    }
    painter.image(
        tex.id(),
        img_rect,
        Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
        Color32::WHITE,
    );

    // ---- overview mini-map when zoomed past the view
    if disp.x > view.width() + 1.0 || disp.y > view.height() + 1.0 {
        let max_side = (view.width().min(view.height()) * 0.28).clamp(60.0, 150.0);
        let mscale = (max_side / dims.x).min(max_side / dims.y);
        let msize = dims * mscale;
        let mrect = Rect::from_min_size(view.right_bottom() - msize - vec2(8.0, 8.0), msize);
        painter.rect_filled(mrect.expand(2.0), 2.0, t.bg.gamma_multiply(0.9));
        painter.image(
            tex.id(),
            mrect,
            Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        // visible part of the image in minimap coordinates
        let to_m = |p: Pos2| mrect.min + (p - img_rect.min) / disp * msize;
        let vis = Rect::from_min_max(to_m(shown.min), to_m(shown.max));
        painter.rect_filled(vis, 0.0, Color32::from_white_alpha(18));
        painter.rect_stroke(vis, 0.0, Stroke::new(1.5, t.accent), StrokeKind::Inside);
        painter.rect_stroke(
            mrect.expand(2.0),
            2.0,
            Stroke::new(1.0, t.separator),
            StrokeKind::Outside,
        );
        // drag / click on the overview moves the view
        let mresp = ui.interact(mrect, id.with("overview"), Sense::click_and_drag());
        mresp.widget_info(picture("Overview"));
        if let Some(p) = mresp
            .interact_pointer_pos()
            .filter(|_| mresp.dragged() || mresp.clicked())
        {
            let frac = (p - mrect.min) / msize; // 0..1 across the image
            let target = img_rect.min + frac * disp; // screen point that should be centered
            state.pan = clamp_pan(state.pan + (view.center() - target), disp, view.size());
            state.fit = false;
        }
    }
}

// ---- properties

fn format_time(t: Option<SystemTime>, fmt: &str) -> String {
    match t {
        Some(t) => {
            let dt = chrono::DateTime::<chrono::Local>::from(t);
            let fmt = if fmt.trim().is_empty() {
                "%Y-%m-%d %H:%M"
            } else {
                fmt
            };
            let mut s = String::new();
            use std::fmt::Write;
            if write!(s, "{}", dt.format(fmt)).is_err() {
                s = dt.format("%Y-%m-%d %H:%M").to_string();
            }
            s
        }
        None => "—".into(),
    }
}

fn properties(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    path: &Path,
    entry: Option<&Entry>,
    insp: Option<&Inspection>,
) {
    let t = sh.theme;
    let mut rows: Vec<(&'static str, String)> = vec![("Path", path.display().to_string())];
    if let Some(repo) = super::source_control::get(ui.ctx(), sh.cfg, path) {
        rows.push(("Source control", repo.system.clone()));
        rows.push(("Repository", repo.root.display().to_string()));
        rows.push(("Branch / revision", repo.branch.clone()));
        rows.push(("Working state", repo.state.clone()));
        rows.push(("Status details", repo.details.clone()));
        if !repo.selection.is_empty() {
            rows.push(("Selection status", repo.selection.clone()));
        }
    }

    if let Some(e) = entry {
        let mut ty = crate::ui::icons::type_label(e);
        if let Some(i) = insp.filter(|i| !i.mime.is_empty()) {
            ty = format!("{ty} ({})", i.mime);
        }
        rows.push(("Type", ty));
        if e.is_dir() {
            sh.dirs.request_stats(&e.path);
            let v = match sh.dirs.stats(&e.path) {
                Some(s) => {
                    let mut v = format!(
                        "{} · {} files, {} folders",
                        crate::query::format_size(s.bytes),
                        s.files,
                        s.dirs
                    );
                    if !s.done {
                        v.push_str(" (counting…)");
                    }
                    if s.errors > 0 {
                        v.push_str(&format!(" · {} unreadable", s.errors));
                    }
                    v
                }
                None => "Calculating…".into(),
            };
            rows.push(("Size", v));
        } else if let Some(s) = e.size {
            rows.push((
                "Size",
                format!(
                    "{} ({} bytes)",
                    crate::query::format_size(s),
                    group_digits(s)
                ),
            ));
        }
        if let Some(d) = sh.assets.image_dims(path) {
            rows.push(("Dimensions", format!("{} × {} px", d[0], d[1])));
        }
        let fmt = sh.cfg.date_format.clone();
        rows.push(("Modified", format_time(e.modified, &fmt)));
        rows.push(("Created", format_time(e.created, &fmt)));
        rows.push(("Accessed", format_time(e.accessed, &fmt)));
        rows.push((
            "Permissions",
            format!(
                "{}  {:04o}",
                permission_string(e.mode, e.kind, e.is_symlink),
                e.mode & 0o7777
            ),
        ));
        match insp {
            Some(i) if i.entry.is_some() => {
                rows.push(("Owner", format!("{} ({})", i.owner, e.uid)));
                rows.push(("Group", format!("{} ({})", i.group, e.gid)));
            }
            _ => {
                rows.push(("Owner", e.uid.to_string()));
                rows.push(("Group", e.gid.to_string()));
            }
        }
        if let Some(target) = &e.link_target {
            let broken = if e.kind == EntryKind::BrokenLink {
                " (broken)"
            } else {
                ""
            };
            rows.push(("Link target", format!("{}{broken}", target.display())));
        }
    } else if let Some(err) = insp.and_then(|i| i.error.as_deref()) {
        rows.push(("Error", err.to_string()));
    }

    let small = sh.cfg.ui_font_size * 0.92;
    egui::ScrollArea::vertical()
        .id_salt("inspector-props-scroll")
        .auto_shrink([false, false])
        .min_scrolled_height(0.0)
        .show(ui, |ui| {
            egui::Grid::new("inspector-props-grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .striped(false)
                .show(ui, |ui| {
                    for (k, v) in rows {
                        ui.label(RichText::new(k).size(small).color(t.text_dim));
                        let r = ui.add(
                            egui::Label::new(RichText::new(&v).size(small).color(t.text))
                                .truncate()
                                .sense(Sense::click()),
                        );
                        menu::context(&r, |ui| {
                            if ui.add(Row::new(ph::COPY, "Copy")).clicked() {
                                ui.ctx().copy_text(v.clone());
                                ui.close();
                            }
                        });
                        ui.end_row();
                    }
                });
        });
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts that `view` writes into a preview of 500 × 900 points, and where.
    fn written(view: impl Fn(&mut egui::Ui, &mut Shared)) -> Vec<(String, Rect)> {
        written_with(&Default::default(), view)
    }

    fn written_with(
        cfg: &crate::config::Config,
        view: impl Fn(&mut egui::Ui, &mut Shared),
    ) -> Vec<(String, Rect)> {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let theme = crate::ui::theme::apply(&ctx, cfg, &Default::default());
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 32);
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut texts = vec![];
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(500.0, 900.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let mut sh = Shared {
                    cfg,
                    user: &Default::default(),
                    theme: &theme,
                    dirs: &dirs,
                    clipboard: &Default::default(),
                    templates: &[],
                    mounts: &[],
                    places: &[],
                    assets: &mut assets,
                    actions: &mut vec![],
                    open_popup: &mut None,
                    focused_panel: crate::workspace::PanelId(1),
                };
                view(ui, &mut sh);
            });
            out.textures_delta.clear();
            let text = |shape: &egui::Shape| match shape {
                egui::Shape::Text(t) => {
                    // (without the no-break spaces of `dialogs::no_lone_word`)
                    let text = t.galley.text().replace('\u{a0}', " ");
                    Some((text, t.visual_bounding_rect()))
                }
                _ => None,
            };
            texts = out.shapes.iter().filter_map(|s| text(&s.shape)).collect();
        }
        texts
    }

    #[test]
    fn long_texts_and_folders_fill_the_whole_preview() {
        let lines: Vec<String> = (0..500).map(|i| format!("{i:08x}  61 62 63")).collect();
        let doc = decode_text(lines.join("\n").into_bytes(), false);
        let mut sample = Entry::from_path(Path::new("Cargo.toml")).unwrap();
        let children = (0..500).map(|i| {
            sample.name = format!("File {i}.txt");
            sample.clone()
        });
        let children: Vec<Entry> = children.collect();
        let folder = Path::new("/demo");
        for what in ["text", "bytes", "folder"] {
            let row_h = std::cell::Cell::new(0.0);
            let mut rows = written(|ui, sh| {
                let size = sh.cfg.inspector_font_size;
                let mono = |smaller| mono_metrics(ui, &FontId::monospace(size - smaller)).0;
                row_h.set(match what {
                    "text" => mono(0.0),
                    "bytes" => mono(1.0),
                    _ => sh.theme.row_height,
                });
                match what {
                    "text" => text_view(ui, sh, &doc),
                    "bytes" => hex_view(ui, sh, folder, &lines, 8000),
                    _ => folder_view(ui, sh, folder, &children, false, None),
                }
            });
            rows.retain(|(text, _)| text.contains("61 62 63") || text.starts_with("File "));
            let lowest = rows.last().unwrap().1.bottom();
            assert!(lowest > 860.0, "the {what} ends at {lowest} of 900");
            let n = rows.len();
            assert!(n as f32 * row_h.get() > 840.0, "{what}: only {n} rows");
        }
    }

    #[test]
    fn the_bar_below_long_lines_hides_none_of_them() {
        let line = |i| format!("{i:08x}  {}", "61 ".repeat(60));
        let lines: Vec<String> = (0..20).map(line).collect();
        let doc = decode_text(lines.join("\n").into_bytes(), false);
        for what in ["inspector-text", "inspector-hex"] {
            let mut shown = [false; 2];
            for height in (320..400).step_by(4) {
                let height = height as f32;
                let bars = std::cell::Cell::new([false; 2]);
                let texts = written(|ui, sh| {
                    let area = Rect::from_min_size(Pos2::ZERO, vec2(300.0, height));
                    let area = egui::UiBuilder::new().max_rect(area);
                    ui.scope_builder(area, |ui| {
                        let id = ui.make_persistent_id(egui::IdSalt::new(what));
                        if what == "inspector-text" {
                            text_view(ui, sh, &doc);
                        } else {
                            hex_view(ui, sh, Path::new("/demo"), &lines, 8000);
                        }
                        let bar = |axis: usize| ui.ctx().read_response(id.with(axis)).is_some();
                        bars.set([0, 1].map(bar));
                    });
                });
                let [below, beside] = bars.get();
                assert!(below, "{what} {height}");
                let rows = texts.iter().filter(|(text, _)| text.contains("61 61"));
                let ends: Vec<f32> = rows.map(|(_, at)| at.bottom()).collect();
                let all = ends.len() == 20 && ends[19] <= height - 12.0;
                assert!(all || beside, "{what} {height}: {ends:?}");
                shown[beside as usize] = true;
            }
            assert_eq!(shown, [true; 2], "{what}");
        }
    }

    #[test]
    fn a_folder_is_counted_as_it_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["one", "two", ".three"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        for (file, len) in [("a", 1000), (".b", 5000), (".c", 0)] {
            std::fs::write(dir.path().join(file), vec![b'x'; len]).unwrap();
        }
        let shown = |names: &[&str], show_hidden| -> Vec<String> {
            let Content::Folder { mut children, .. } =
                read_folder(dir.path(), &AtomicBool::new(false))
            else {
                panic!("not a folder")
            };
            children.retain(|e| names.contains(&e.name.as_str()));
            let cfg = crate::config::Config {
                show_hidden,
                ..Default::default()
            };
            let texts = written_with(&cfg, |ui, sh| {
                folder_view(ui, sh, dir.path(), &children, false, None);
            });
            texts.into_iter().map(|(text, _)| text).collect()
        };
        let all = ["one", "two", ".three", "a", ".b", ".c"];
        let has = |texts: &[String], text: &str| texts.iter().any(|t| t == text);
        let texts = shown(&all, false);
        let numbers = "2 folders  ·  1 file  ·  1.0 KB  ·  3 hidden";
        assert!(has(&texts, numbers) && !has(&texts, ".b"), "{texts:?}");
        let texts = shown(&all, true);
        let numbers = "3 folders  ·  3 files  ·  6.0 KB";
        assert!(has(&texts, numbers) && has(&texts, ".b"), "{texts:?}");
        // Without a list, the reason is there.
        let texts = shown(&[".b"], false);
        assert!(
            has(&texts, "0 folders  ·  0 files  ·  1 hidden"),
            "{texts:?}"
        );
        assert!(has(&texts, "Hidden files are not shown"), "{texts:?}");
        assert!(has(&shown(&[], false), "Empty folder"));
    }

    #[test]
    fn a_playlist_names_what_it_connects_to() {
        let dir = tempfile::tempdir().unwrap();
        let go = AtomicBool::new(false);
        let path = dir.path().join("stream.m3u8");
        let head = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n";
        std::fs::write(&path, format!("{head}https://cdn.test/0.ts\n")).unwrap();
        let remote = inspect(&path, false, false, &go);
        assert_eq!(remote.hosts, ["cdn.test"]);
        assert!(matches!(remote.content, Content::Media(MediaKind::Video)));
        assert!(!remote.editable_media() && !prefetchable_audio(&path));

        std::fs::write(&path, format!("{head}0.ts\n")).unwrap();
        assert!(inspect(&path, false, false, &go).hosts.is_empty());

        // Songs or channels are listed. Each asks when it is chosen.
        std::fs::write(
            &path,
            "#EXTM3U\n#EXTINF:-1,News\nhttps://news.test/a\nb.mp3\n",
        )
        .unwrap();
        let channels = inspect(&path, false, false, &go);
        assert!(channels.hosts.is_empty() && !channels.editable_media());
        let Content::Playlist(list) = channels.content else {
            panic!("channels are listed");
        };
        let ctx = egui::Context::default();
        assert!(
            ListView::new(&ctx, list.clone(), false)
                .target()
                .get()
                .is_none()
        );
        let mut view = ListView::new(&ctx, list, true);
        let news = view.target();
        assert_eq!(news.get().unwrap().path, Path::new("https://news.test/a"));
        assert_eq!(news.get().unwrap().hosts, ["news.test"]);
        assert!(view.advance(&ctx));
        let song = view.target();
        assert_eq!(song.get().unwrap().path, dir.path().join("b.mp3"));
        assert!(song.get().unwrap().hosts.is_empty());
        assert!(!view.advance(&ctx), "that was the last one");

        // A stream in a file of its own says where it connects to before it plays.
        let songs = dir.path().join("list.m3u");
        std::fs::write(&songs, "stream.m3u8\n").unwrap();
        std::fs::write(&path, format!("{head}https://cdn.test/0.ts\n")).unwrap();
        let Content::Playlist(list) = inspect(&songs, false, false, &go).content else {
            panic!("a list with one stream");
        };
        let target = ListView::new(&ctx, list, false).target();
        assert_eq!(target.wait().hosts, ["cdn.test"]);

        std::fs::write(&path, "").unwrap();
        assert!(!matches!(
            inspect(&path, false, false, &go).content,
            Content::Media(_)
        ));
    }

    #[test]
    fn prefetch_skips_tracker_names_even_with_an_audio_extension() {
        for name in [
            "song.MID",
            "song.midi",
            "song.KAR",
            "song.rmi",
            "song.XM",
            "song.it",
            "mod.demo.mp3",
            "song.MOD",
            "notes.txt",
        ] {
            assert!(!prefetchable_audio(Path::new(name)), "{name}");
        }
        for name in ["song.FLAC", "song.mp3", "song.aiff"] {
            assert!(prefetchable_audio(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn midi_uses_the_player_without_ffmpeg_edit_or_visuals() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = crate::workspace::Tab::new(dir.path().into(), Default::default());
        let cancel = AtomicBool::new(false);
        let song = crate::fs::midi::tests::write_song_and_bank(dir.path());
        for name in [
            "song.MID",
            "mislabeled.mod",
            "song.midi",
            "song.KAR",
            "song.rmi",
            "unknown.bin",
        ] {
            let path = dir.path().join(name);
            std::fs::copy(&song, &path).unwrap();
            let inspection = inspect(&path, false, false, &cancel);
            assert!(matches!(
                inspection.content,
                Content::Media(MediaKind::Midi)
            ));
            assert!(!inspection.editable_media());
            Arc::make_mut(&mut tab.listing.entries).push(inspection.entry.unwrap());
            assert!(!crate::ui::convert::eligible(
                &tab,
                std::slice::from_ref(&path)
            ));
        }
        let module = dir.path().join("title.mod");
        std::fs::write(
            &module,
            crate::fs::tracker::test_module("MThd from Amiga", 4),
        )
        .unwrap();
        assert!(matches!(
            inspect(&module, false, false, &cancel).content,
            Content::Media(MediaKind::Module)
        ));
        let damaged = dir.path().join("broken.mid");
        std::fs::write(&damaged, b"broken header").unwrap();
        assert!(matches!(inspect(&damaged, false, false, &cancel).content,
            Content::Unsupported { reason: Some(e) } if e == crate::fs::midi::DAMAGED));
        assert_eq!(
            MediaKind::Midi.ready_view(true, false, ModuleView::Audio, AudioView::Waveform),
            None
        );
    }

    #[test]
    fn tracker_pictures_wait_for_the_player_and_the_audio_tab() {
        for audio in [AudioView::Waveform, AudioView::Spectrogram] {
            for tab in [ModuleView::Pattern, ModuleView::Samples, ModuleView::Audio] {
                assert_eq!(MediaKind::Module.ready_view(false, false, tab, audio), None);
                assert_eq!(
                    MediaKind::Module.ready_view(true, true, tab, audio),
                    Some(tab)
                );
                assert_eq!(
                    MediaKind::Audio.ready_view(false, false, tab, audio),
                    Some(ModuleView::Audio)
                );
            }
        }
        assert_eq!(
            MediaKind::Module.ready_view(true, true, ModuleView::Audio, AudioView::None),
            Some(ModuleView::Pattern)
        );
        assert_eq!(
            MediaKind::Module.ready_view(true, false, ModuleView::Pattern, AudioView::Waveform),
            Some(ModuleView::Audio)
        );
    }

    #[test]
    fn cold_spinner_waits_for_a_continuous_miss_on_the_same_key() {
        let mut picture = PictureTransition::default();
        let mut key = VisualKey {
            path: "one.wav".into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        assert_eq!(picture.spinner_delay(&key, 1.), Duration::from_millis(150));
        assert!(!picture.spinner_delay(&key, 1.14).is_zero());
        assert!(picture.spinner_delay(&key, 1.16).is_zero());
        key.mode = AudioView::Spectrogram;
        assert_eq!(picture.spinner_delay(&key, 2.), Duration::from_millis(150));
    }

    /// People can copy it, and it is the name of a file.
    #[test]
    fn the_name_of_a_sound_font_is_shown_as_it_is() {
        use crate::ui::media::{Player, Status};
        let ctx = egui::Context::default();
        let theme = Theme::filespace_dark();
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = AssetCache::with_cache(ctx.clone(), 16, None);
        let status = Status {
            loaded: true,
            duration: 90.,
            instruments: Some(("My Piano.sf2".into(), None)),
            ..Default::default()
        };
        let mut playback = Playback {
            player: Some(Player::with_test_status(status.clone())),
            ..Default::default()
        };
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let mut sh = Shared {
                cfg: &Default::default(),
                user: &Default::default(),
                theme: &theme,
                dirs: &dirs,
                clipboard: &Default::default(),
                templates: &[],
                mounts: &[],
                places: &[],
                assets: &mut assets,
                actions: &mut Vec::new(),
                open_popup: &mut None,
                focused_panel: crate::workspace::PanelId(1),
            };
            let kind = MediaKind::Midi;
            player_view(ui, &mut playback, &mut sh, &status, kind, None, None, None);
        });
        output.textures_delta.clear();
        let is_it = |shape: &egui::Shape| match shape {
            egui::Shape::Text(text) => text.galley.text() == "Instruments: My Piano.sf2",
            _ => false,
        };
        assert!(output.shapes.iter().any(|drawn| is_it(&drawn.shape)));
    }

    #[test]
    fn audio_switch_frames_preserve_toolbar_plot_and_time_label_geometry() {
        use crate::ui::media::{Player, Status};
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let theme = Theme::filespace_dark();
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = AssetCache::with_cache(ctx.clone(), 16, None);
        let mut playback = Playback::default();
        let mut cfg = crate::config::Config::default();
        let texture = |name| {
            ctx.load_texture(
                name,
                egui::ColorImage::filled([8, 2], Color32::WHITE),
                Default::default(),
            )
        };
        let first = texture("track A waveform");
        let second = texture("track B spectrogram");
        for width in [240., 340., 405., 750.] {
            let frame = |playback: &mut Playback,
                         cfg: &crate::config::Config,
                         assets: &mut AssetCache,
                         duration,
                         picture: Option<Result<&egui::TextureHandle, &str>>,
                         expected: Result<&egui::TextureHandle, &str>| {
                let status = Status {
                    loaded: duration > 0.,
                    duration,
                    ..Default::default()
                };
                playback.player = Some(Player::with_test_status(status.clone()));
                let key = VisualKey {
                    path: "track".into(),
                    version: 1,
                    mode: cfg.inspector_audio_view,
                };
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 630.))),
                        ..Default::default()
                    },
                    |ui| {
                        let mut sh = Shared {
                            cfg,
                            user: &Default::default(),
                            theme: &theme,
                            dirs: &dirs,
                            clipboard: &Default::default(),
                            templates: &[],
                            mounts: &[],
                            places: &[],
                            assets,
                            actions: &mut Vec::new(),
                            open_popup: &mut None,
                            focused_panel: crate::workspace::PanelId(1),
                        };
                        player_view(
                            ui,
                            playback,
                            &mut sh,
                            &status,
                            MediaKind::Audio,
                            Some(&key),
                            picture.map(|r| r.cloned().map_err(str::to_owned)),
                            None,
                        );
                    },
                );
                let mut toolbar = Vec::new();
                let mut label_y = Vec::new();
                let mut plot = None;
                let mut message = false;
                let expected_text = expected.err().map(|text| dialogs::no_lone_word(&ctx, text));
                for shape in &out.shapes {
                    match &shape.shape {
                        egui::Shape::Text(t) => {
                            let text = t.galley.text();
                            message |= expected_text.as_deref() == Some(text);
                            if [
                                "None",
                                "Waveform",
                                "Spectrogram",
                                ph::CROSSHAIR,
                                ph::ARROWS_OUT_LINE_HORIZONTAL,
                                ph::MAGNIFYING_GLASS_PLUS,
                                ph::MAGNIFYING_GLASS_MINUS,
                            ]
                            .contains(&text)
                            {
                                toolbar.push((text.to_owned(), t.pos));
                            } else if text.contains(':')
                                && !text.contains(" / ")
                                && !text.starts_with("Frequency")
                            {
                                label_y.push(t.pos.y);
                            }
                        }
                        egui::Shape::Mesh(m)
                            if [first.id(), second.id()].contains(&m.texture_id) =>
                        {
                            assert_eq!(
                                Some(m.texture_id),
                                expected.ok().map(|t| t.id()),
                                "stale picture"
                            );
                            assert_eq!(
                                m.vertices[0].color,
                                if picture.is_none() {
                                    Color32::from_white_alpha(145)
                                } else {
                                    Color32::WHITE
                                }
                            );
                            plot = Some(m.calc_bounds());
                        }
                        _ => {}
                    }
                }
                out.textures_delta.clear();
                assert_eq!(toolbar.len(), 7);
                for (name, pos) in &toolbar {
                    assert!(
                        (10.0..width).contains(&pos.x),
                        "clipped or flush-left audio control {name:?} at {width} pt: {pos:?}"
                    );
                    assert!(
                        pos.y >= 8.0,
                        "flush-top audio control {name:?} at {width} pt: {pos:?}"
                    );
                    if width >= 405. {
                        assert!(
                            (pos.y - toolbar[0].1.y).abs() < 4.,
                            "wrapped audio controls at {width} pt"
                        );
                    }
                }
                assert_eq!(label_y.len(), 2);
                assert_eq!(plot.is_some(), expected.is_ok());
                assert_eq!(message, expected.is_err());
                (toolbar, label_y, plot)
            };
            cfg.inspector_audio_view = AudioView::Waveform;
            let ready = frame(
                &mut playback,
                &cfg,
                &mut assets,
                90.,
                Some(Ok(&first)),
                Ok(&first),
            );
            playback.switch_file(false, false, false);
            cfg.inspector_audio_view = AudioView::Spectrogram;
            let pending = frame(&mut playback, &cfg, &mut assets, 0., None, Ok(&first));
            assert_eq!(pending, ready);
            for (duration, error) in [
                (1801., crate::ui::audio_visual::TOO_LONG),
                (0., "Could not read the length of this track"),
            ] {
                let terminal = frame(
                    &mut playback,
                    &cfg,
                    &mut assets,
                    duration,
                    Some(Err(error)),
                    Err(error),
                );
                assert_eq!((&terminal.0, &terminal.1), (&ready.0, &ready.1));
                assert!(playback.picture.held.is_none() && playback.picture.waiting.is_none());
            }
            let cached = frame(
                &mut playback,
                &cfg,
                &mut assets,
                0.,
                Some(Ok(&second)),
                Ok(&second),
            );
            assert_eq!(cached, ready);
            playback.zoom.zoom(2., 0.5, 0.01);
            let zoomed = frame(
                &mut playback,
                &cfg,
                &mut assets,
                90.,
                Some(Ok(&second)),
                Ok(&second),
            );
            assert_eq!(zoomed, ready);
            playback.switch_file(false, false, false);
        }
    }

    #[test]
    fn audio_cover_view_has_no_surface_backdrop() {
        use crate::ui::media::{Player, Status};
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let theme = Theme::filespace_dark();
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = AssetCache::with_cache(ctx.clone(), 16, None);
        let status = Status {
            loaded: true,
            duration: 90.,
            ..Default::default()
        };
        let mut playback = Playback {
            player: Some(Player::with_test_status(status.clone())),
            ..Default::default()
        };
        let cfg = crate::config::Config {
            inspector_audio_view: AudioView::None,
            ..Default::default()
        };
        let cover = ctx.load_texture(
            "cover",
            egui::ColorImage::filled([64, 64], Color32::RED),
            Default::default(),
        );
        let key = VisualKey {
            path: "track.mp3".into(),
            version: 1,
            mode: AudioView::None,
        };
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600., 600.))),
                ..Default::default()
            },
            |ui| {
                let mut sh = Shared {
                    cfg: &cfg,
                    user: &Default::default(),
                    theme: &theme,
                    dirs: &dirs,
                    clipboard: &Default::default(),
                    templates: &[],
                    mounts: &[],
                    places: &[],
                    assets: &mut assets,
                    actions: &mut Vec::new(),
                    open_popup: &mut None,
                    focused_panel: crate::workspace::PanelId(1),
                };
                player_view(
                    ui,
                    &mut playback,
                    &mut sh,
                    &status,
                    MediaKind::Audio,
                    Some(&key),
                    Some(Ok(cover.clone())),
                    None,
                );
            },
        );
        out.textures_delta.clear();
        let has_surface_box = out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Rect(r) => r.fill == theme.surface && r.rect.height() > 100.,
            _ => false,
        });
        assert!(
            !has_surface_box,
            "AudioView::None must not paint a light surface backdrop behind cover art"
        );
    }

    #[test]
    fn precise_clock_rolls_over_minutes() {
        assert_eq!(clock(59.96, true), "1:00.0");
        assert_eq!(clock(125.34, true), "2:05.3");
        assert_eq!(clock(0.0, true), "0:00.0");
    }

    fn lines_of(s: &str) -> Vec<&str> {
        let (r, _) = split_lines(s);
        r.into_iter().map(|r| &s[r]).collect()
    }

    #[test]
    fn line_endings() {
        assert_eq!(lines_of("a\nb\n"), vec!["a", "b"]);
        assert_eq!(split_lines("a\nb\n").1, LineEnding::Lf);
        assert_eq!(lines_of("a\r\nb\r\nc"), vec!["a", "b", "c"]);
        assert_eq!(split_lines("a\r\nb").1, LineEnding::CrLf);
        assert_eq!(lines_of("old\rmac\r"), vec!["old", "mac"]);
        assert_eq!(split_lines("old\rmac").1, LineEnding::Cr);
        assert_eq!(lines_of("x\n\ny"), vec!["x", "", "y"]);
        assert_eq!(lines_of("x\r\r\ny\n"), vec!["x", "", "y"]);
        assert_eq!(split_lines("x\r\r\ny\n").1, LineEnding::Mixed);
        assert!(lines_of("").is_empty());
        assert_eq!(split_lines("single").1, LineEnding::None);
        assert_eq!(lines_of("\n"), vec![""]);
    }

    #[test]
    fn hex_dump_format() {
        let d = hex_dump(b"Hello, World!\x00\x01\x02ABC", 0);
        assert_eq!(d.len(), 2);
        assert_eq!(
            d[0],
            "00000000  48 65 6c 6c 6f 2c 20 57  6f 72 6c 64 21 00 01 02  |Hello, World!...|"
        );
        assert!(d[1].starts_with("00000010  41 42 43 "));
        assert!(d[1].ends_with("|ABC|"));
        assert_eq!(d[1].len(), d[0].len() - 13); // short last line keeps the ASCII column aligned
    }

    #[test]
    fn permissions() {
        assert_eq!(
            permission_string(0o755, EntryKind::Dir, false),
            "drwxr-xr-x"
        );
        assert_eq!(
            permission_string(0o644, EntryKind::File, false),
            "-rw-r--r--"
        );
        assert_eq!(
            permission_string(0o4755, EntryKind::File, false),
            "-rwsr-xr-x"
        );
        assert_eq!(
            permission_string(0o2644, EntryKind::File, false),
            "-rw-r-Sr--"
        );
        assert_eq!(
            permission_string(0o1777, EntryKind::Dir, false),
            "drwxrwxrwt"
        );
        assert_eq!(
            permission_string(0o1776, EntryKind::Dir, false),
            "drwxrwxrwT"
        );
        assert_eq!(
            permission_string(0o777, EntryKind::File, true),
            "lrwxrwxrwx"
        );
    }

    #[test]
    fn binary_sniff_and_decode() {
        assert!(looks_binary(b"abc\0def"));
        assert!(!looks_binary(b"plain text\nwith lines\r\n\ttab"));
        assert!(!looks_binary(b""));
        // truncated in the middle of "é" (C3 A9): dropped, not lossy
        let doc = decode_text(b"caf\xC3".to_vec(), true);
        assert_eq!(doc.text, "caf");
        assert!(!doc.lossy);
        let doc = decode_text(b"bad \xFF byte".to_vec(), false);
        assert!(doc.lossy);
        assert!(doc.text.contains('\u{FFFD}'));
        let doc = decode_text(b"\xEF\xBB\xBFbom\r\nx".to_vec(), false);
        assert_eq!(doc.text, "bom\r\nx");
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.ending, LineEnding::CrLf);
    }

    #[test]
    fn image_math() {
        assert_eq!(decode_bucket(300.0), 512);
        assert_eq!(decode_bucket(1500.0), 2048);
        assert_eq!(decode_bucket(99999.0), 4096);
        // 2000x1000 image into 500x500 view at ppp 1 -> 0.25
        assert!((fit_zoom(vec2(2000.0, 1000.0), vec2(500.0, 500.0), 1.0) - 0.25).abs() < 1e-6);
        // never upscale
        assert_eq!(fit_zoom(vec2(10.0, 10.0), vec2(500.0, 500.0), 2.0), 1.0);
        // zooming around the center keeps pan at zero
        assert_eq!(zoom_pan(Vec2::ZERO, Vec2::ZERO, 1.0, 2.0), Vec2::ZERO);
        // point under the cursor stays fixed
        let pan = zoom_pan(Vec2::ZERO, vec2(100.0, 0.0), 1.0, 2.0);
        assert_eq!(pan, vec2(-100.0, 0.0));
        assert_eq!(
            clamp_pan(vec2(500.0, -500.0), vec2(800.0, 300.0), vec2(400.0, 400.0)),
            vec2(200.0, 0.0)
        );
    }

    #[test]
    fn digits() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(1234), "1,234");
        assert_eq!(group_digits(1234567), "1,234,567");
    }

    #[test]
    fn click_seek_glides_from_the_clicked_window_then_tracks_the_clock() {
        let origin = TimeZoom {
            start: 0.25,
            end: 0.5,
        };
        let centered = origin.following(0.4375, true, true);
        let mut seek = VisualSeek {
            awaiting_from: Some(44.),
            target: 43.75,
            issued: 0.,
            origin: Some(origin),
        };
        assert_eq!(seek.position(44., 0.01), 43.75);
        assert_eq!(seek.position(43.76, 0.02), 43.76);
        assert_eq!(seek.position(43.99, 0.25), 43.99); // passing the old clock after a backward seek
        assert_eq!(seek.glide(centered, 0.), Some(origin));
        assert_eq!(
            seek.glide(centered, 0.15).unwrap().start,
            (origin.start + centered.start) * 0.5
        );
        assert_eq!(seek.glide(centered, 0.3), None);
    }

    #[test]
    fn manual_pan_can_resume_and_respects_keep_view_setting_on_file_switch() {
        let mut playback = Playback {
            follow_suspended: true,
            zoom: TimeZoom {
                start: 0.4,
                end: 0.65,
            },
            ..Default::default()
        };
        assert!(playback.resume_follow());
        assert!(!playback.resume_follow());

        // Keeping view with follow active preserves zoom factor and anchors at track start.
        playback.switch_file(true, true, true);
        assert!(!playback.follow_suspended);
        assert_eq!(
            playback.zoom,
            TimeZoom {
                start: 0.0,
                end: 0.25
            }
        );

        // Keeping view while follow is suspended preserves both suspension and zoom window.
        playback.follow_suspended = true;
        playback.zoom = TimeZoom {
            start: 0.3,
            end: 0.55,
        };
        playback.switch_file(true, true, true);
        assert!(playback.follow_suspended);
        assert_eq!(
            playback.zoom,
            TimeZoom {
                start: 0.3,
                end: 0.55
            }
        );

        // Resetting view on switch clears both zoom and follow suspension.
        playback.switch_file(true, false, true);
        assert!(!playback.follow_suspended);
        assert_eq!(playback.zoom, TimeZoom::default());
    }

    #[test]
    fn playback_intent_follows_selection_only_when_enabled() {
        let mut playback = Playback::default();
        playback.switch_file(true, false, true);
        assert!(
            !playback.playing,
            "enabling the setting must not autoplay before Play"
        );
        playback.playing = true;
        playback.switch_file(true, false, true);
        assert!(
            playback.playing,
            "keep playing across media and non-media selections"
        );
        playback.playing = false;
        playback.switch_file(true, false, true);
        assert!(!playback.playing, "Pause must stick across selections");
        playback.playing = true;
        playback.switch_file(false, false, true);
        assert!(
            !playback.playing,
            "without the setting, every selection starts paused"
        );
        let mut inspector = InspectorState::default();
        inspector.playback.playing = true;
        inspector.stop_playback();
        assert!(
            !inspector.playback.playing,
            "closing the inspector clears playback intent"
        );
        let mut cfg = crate::config::Config::default();
        assert!(!cfg.inspector_keep_playing);
        assert!(cfg.inspector_keep_view);
        cfg.inspector_keep_playing = true;
        cfg.inspector_keep_view = false;
        let restored: crate::config::Config =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(restored.inspector_keep_playing);
        assert!(!restored.inspector_keep_view);
    }

    #[test]
    fn utf16_text_previews_and_read_boundaries() {
        for little in [true, false] {
            let mut bytes = if little {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in "Hello 🌍\r\nworld".encode_utf16() {
                bytes.extend(if little {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            let doc = decode_text(bytes, false);
            assert_eq!(doc.text, "Hello 🌍\r\nworld");
            assert_eq!(doc.ending, LineEnding::CrLf);
            assert!(!doc.lossy);
            assert!(doc.encoding.starts_with("UTF-16"));
        }
        let doc = decode_text(vec![0xFF, 0xFE, b'A', 0, 0x3C, 0xD8], true);
        assert_eq!(doc.text, "A");
        assert!(!doc.lossy);
        assert!(decode_text(vec![0xFF, 0xFE, b'A'], false).lossy);
    }

    #[test]
    fn preview_routing_handles_media_documents_and_archives() {
        // Cancellation skips helper work, but routing must still produce the appropriate UI.
        let cancel = AtomicBool::new(true);
        for (name, mime, expected) in [
            ("clip.MP4", "video/mp4", "Video"),
            ("sound.flac", "audio/flac", "Audio information"),
            ("report.pdf", "application/pdf", "PDF"),
            ("files.tar.gz", "application/gzip", "Archive contents"),
            ("book.epub", "application/epub+zip", "Archive contents"),
        ] {
            match extended_preview(Path::new(name), mime, &cancel) {
                Some(Content::Media(kind)) => {
                    assert_eq!(kind == MediaKind::Video, mime.starts_with("video/"))
                }
                Some(Content::Preview { title, .. }) => {
                    assert!(title.starts_with(expected), "{name}: {title}")
                }
                _ => panic!("no preview for {name}"),
            }
        }
        assert!(extended_preview(Path::new("code.rs"), "text/plain", &cancel).is_none());
    }

    #[test]
    fn special_files_get_metadata_only() {
        let d = std::env::temp_dir().join(format!("filespace-insp-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for name in ["pipe.txt", "pipe.png", "pipe"] {
            let p = d.join(name);
            let c = std::ffi::CString::new(p.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let t = std::time::Instant::now();
            let i = inspect(&p, name.ends_with(".png"), false, &AtomicBool::new(false));
            assert!(t.elapsed() < Duration::from_millis(500), "{name} blocked");
            assert_eq!(i.entry.as_ref().map(|e| e.kind), Some(EntryKind::Special));
            assert_eq!(i.mime, "inode/fifo");
            assert!(
                matches!(i.content, Content::Unsupported { reason: Some(_) }),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn worker_coalesces_and_drops_stale() {
        let d = std::env::temp_dir().join(format!("filespace-insp-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..20 {
            std::fs::write(d.join(format!("f{i}.txt")), format!("file {i}")).unwrap();
        }
        let ctx = egui::Context::default();
        let mut rt = InspectorRuntime::default();
        let loads: Vec<Load> = (0..20)
            .map(|i| {
                start_load(
                    &mut rt,
                    &ctx,
                    LoadKey {
                        path: d.join(format!("f{i}.txt")),
                        version: 0,
                        source: false,
                    },
                    false,
                    None,
                )
            })
            .collect();
        let last = loads.last().unwrap().slot.clone();
        let t = std::time::Instant::now();
        while last.lock().unwrap().is_none() {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "worker never answered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        match &last.lock().unwrap().as_ref().unwrap().content {
            Content::Text(doc) => assert_eq!(doc.text, "file 19"),
            _ => panic!("expected text"),
        }
        // all earlier requests were coalesced away (never inspected / published)
        let served = loads
            .iter()
            .filter(|l| l.slot.lock().unwrap().is_some())
            .count();
        assert!(served < 5, "{served} requests served");
        // one worker for all of them
        assert!(rt.worker.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn wait(load: &Load) {
        let t = std::time::Instant::now();
        while !load.is_finished() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "worker never answered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn refreshing_a_folder_keeps_its_children_visible_until_the_worker_replies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first"), "").unwrap();
        let ctx = egui::Context::default();
        let mut rt = InspectorRuntime::default();
        let key = |version| LoadKey {
            path: dir.path().to_owned(),
            version,
            source: false,
        };
        rt.select(&ctx, key(1), false);
        wait(rt.load.as_ref().unwrap());
        std::fs::write(dir.path().join("second"), "").unwrap();
        rt.select(&ctx, key(2), false);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let slot = rt.load.as_ref().unwrap().slot.lock().unwrap();
            let Some(Content::Folder { children, .. }) = slot.as_ref().map(|i| &i.content) else {
                panic!("folder preview disappeared during refresh")
            };
            assert_eq!(children[0].name, "first");
            if children.len() == 2 {
                break;
            }
            drop(slot);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn model_files_preview_fall_back_and_show_source() {
        let d = std::env::temp_dir().join(format!("filespace-insp-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let cancel = AtomicBool::new(false);
        let obj = d.join("quad.obj");
        std::fs::write(&obj, "v 0 0 0\nv 1 0 0\nv 1 1 0\nf 1 2 3\n").unwrap();
        let preview = inspect(&obj, false, false, &cancel);
        assert!(matches!(preview.content, Content::Model(_)));
        assert!(preview.notice.is_none());
        let source = inspect(&obj, false, true, &cancel);
        assert!(matches!(&source.content, Content::Text(doc) if doc.text.starts_with("v 0 0 0")));
        assert!(source.notice.is_none());
        // a model that cannot be meshed shows its text with the reason
        let broken = d.join("broken.ply");
        std::fs::write(&broken, "ply\nformat ascii 1.0\nend_header\n").unwrap();
        let fallback = inspect(&broken, false, false, &cancel);
        assert!(matches!(&fallback.content, Content::Text(doc) if doc.text.starts_with("ply")));
        let notice = fallback.notice.unwrap();
        assert!(notice.starts_with("3D preview unavailable: "), "{notice}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn toggling_model_views_reuses_finished_loads() {
        let d = std::env::temp_dir().join(format!("filespace-insp-toggle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let obj = d.join("quad.obj");
        std::fs::write(&obj, "v 0 0 0\nv 1 0 0\nv 1 1 0\nf 1 2 3\n").unwrap();
        let ctx = egui::Context::default();
        let mut rt = InspectorRuntime::default();
        let key = |source| LoadKey {
            path: obj.clone(),
            version: 1,
            source,
        };
        assert_eq!(rt.select(&ctx, key(false), false), Selected::OtherFile);
        assert_eq!(rt.select(&ctx, key(false), false), Selected::Unchanged);
        wait(rt.load.as_ref().unwrap());
        let preview_slot = rt.load.as_ref().unwrap().slot.clone();
        assert_eq!(rt.select(&ctx, key(true), false), Selected::OtherView);
        wait(rt.load.as_ref().unwrap());
        assert!(matches!(
            rt.load
                .as_ref()
                .unwrap()
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .content,
            Content::Text(_)
        ));
        // back to the preview: the finished model is reused, not loaded again
        assert_eq!(rt.select(&ctx, key(false), false), Selected::OtherView);
        assert!(Arc::ptr_eq(&rt.load.as_ref().unwrap().slot, &preview_slot));
        assert!(rt.alt_load.is_some());
        // an unfinished view is cancelled rather than kept
        let unfinished = Load {
            key: key(true),
            slot: Arc::new(Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let cancel = unfinished.cancel.clone();
        rt.load = Some(unfinished);
        rt.select(&ctx, key(false), false);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(rt.alt_load.is_none());
        // a changed buffer of the loaded model forgets both views
        let model = |dependencies| Inspection {
            entry: None,
            error: None,
            notice: None,
            owner: String::new(),
            group: String::new(),
            mime: String::new(),
            hosts: Vec::new(),
            content: Content::Model(crate::fs::mesh::Model {
                triangles: vec![[[0.; 3]; 3]],
                note: None,
                dependencies,
            }),
        };
        let dep = crate::fs::mesh::Dependency {
            path: d.join("quad.bin"),
            modified: None,
            size: Some(60),
        };
        wait(rt.load.as_ref().unwrap()); // the worker must not overwrite the injected result
        *rt.load.as_ref().unwrap().slot.lock().unwrap() = Some(model(vec![dep.clone()]));
        assert!(rt.has_model_dependencies());
        rt.forget_stale_models(|_| Some((None, Some(60))));
        assert!(rt.load.is_some(), "unchanged buffer keeps the preview");
        rt.forget_stale_models(|_| Some((None, Some(61))));
        assert!(rt.load.is_none() && rt.alt_load.is_none());
        assert_eq!(rt.select(&ctx, key(false), false), Selected::OtherFile);
        // another file drops both
        let other = LoadKey {
            path: d.join("other.obj"),
            version: 1,
            source: false,
        };
        assert_eq!(rt.select(&ctx, other, false), Selected::OtherFile);
        assert!(rt.alt_load.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tabs_expand() {
        assert_eq!(expand_tabs("a\tb"), "a   b");
        assert_eq!(expand_tabs("\tx"), "    x");
    }

    #[test]
    fn audio_prefetch_honors_settings_and_ram_allowance() {
        let ctx = egui::Context::default();
        let mut ws = Workspace::new(PathBuf::from("/music"), Default::default());
        let tab = ws.tab_mut();
        let mut entries = Vec::new();
        for i in 0..20 {
            let name = format!("track_{i:02}.flac");
            entries.push(Entry {
                path: PathBuf::from("/music").join(&name),
                name,
                kind: EntryKind::File,
                size: Some(1024),
                modified: None,
                created: None,
                accessed: None,
                mode: 0o644,
                uid: 0,
                gid: 0,
                dev_ino: (0, i as u64),
                hidden: false,
                is_symlink: false,
                link_target: None,
                rel_parent: None,
            });
        }
        tab.cursor = Some(entries[10].path.clone());
        tab.visible.order = (0..entries.len()).collect();
        tab.nav_neighbors.entries = vec![entries[11].clone(), entries[9].clone()];
        tab.listing.entries = Arc::new(entries);

        let mut cfg = crate::config::Config {
            preload_audio_neighbors: false,
            ..Default::default()
        };
        assert!(audio_prefetch(&ctx, tab, &cfg).is_empty());

        cfg.preload_audio_neighbors = true;
        cfg.preload_around_cursor = false;
        assert!(audio_prefetch(&ctx, tab, &cfg).is_empty());

        cfg.preload_around_cursor = true;
        cfg.asset_cache_mb = 32;
        assert_eq!(audio_prefetch(&ctx, tab, &cfg).len(), 1);
        cfg.asset_cache_mb = 256;
        assert_eq!(audio_prefetch(&ctx, tab, &cfg).len(), 6);
        cfg.asset_cache_mb = 1000;
        assert_eq!(audio_prefetch(&ctx, tab, &cfg).len(), 10);

        // it doesn't look at all files of a large folder
        let mut entries = vec![tab.listing.entries[0].clone(); 200];
        for (i, entry) in entries.iter_mut().enumerate().skip(1) {
            entry.path = format!("/music/{i}.txt").into();
        }
        tab.visible.order = (0..entries.len()).collect();
        tab.listing.entries = Arc::new(entries);
        tab.nav_neighbors.entries.clear();
        for (cursor, found) in [(20, 1), (150, 0)] {
            tab.cursor = Some(tab.listing.entries[cursor].path.clone());
            assert_eq!(audio_prefetch(&ctx, tab, &cfg).len(), found);
        }
    }
}
