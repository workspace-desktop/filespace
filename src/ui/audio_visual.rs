//! Cancellable, bounded whole-track audio pictures shared by both frontends.
mod module;

use crate::fs::{launch::cap_address_space, web::block_network};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioView {
    None,
    #[default]
    Waveform,
    Spectrogram,
}
impl AudioView {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Waveform => "Waveform",
            Self::Spectrogram => "Spectrogram",
        }
    }
}
/// What the Inspector shows for a tracker module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleView {
    #[default]
    Pattern,
    Samples,
    /// The waveform or spectrogram chosen as [`AudioView`].
    Audio,
}
const W: usize = 1200;
/// Longest track that gets a picture.
pub const MAX_SECONDS: f64 = 1800.;
pub const TOO_LONG: &str =
    "Audio visualization is limited to tracks up to 30 minutes. Playback is still available.";
const H: usize = 320;
pub(crate) const VISUAL_H: usize = H;
type ResultSlot = Arc<Mutex<Option<Result<egui::TextureHandle, String>>>>;

enum DetailOutput {
    Pixels(Vec<u8>),
    Err,
    Dropped,
}
type DetailPixels = Arc<Mutex<Option<DetailOutput>>>;

enum SlotOutput {
    Pixels(Vec<u8>),
    Prefetched,
    Err(String),
    Dropped,
}
type SlotPixels = Arc<Mutex<Option<SlotOutput>>>;

fn upload(ctx: &egui::Context, name: &str, width: usize, rgba: &[u8]) -> egui::TextureHandle {
    ctx.load_texture(
        name,
        egui::ColorImage::from_rgba_unmultiplied([width, H], rgba),
        egui::TextureOptions::LINEAR,
    )
}

/// Single picture without caching (the GPUI frontend).
#[derive(Default)]
#[allow(dead_code)]
pub struct AudioVisual {
    key: Option<(PathBuf, AudioView)>,
    cancel: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    job_id: Option<u64>,
    result: ResultSlot,
}
impl Drop for AudioVisual {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
    }
}
#[allow(dead_code)]
impl AudioVisual {
    pub fn sync(&mut self, path: &Path, mode: AudioView, duration: f64, ctx: &egui::Context) {
        if mode != AudioView::None && duration <= 0. {
            return;
        }
        if self.dropped.swap(false, Ordering::Relaxed) {
            self.key = None;
        }
        let key = (path.to_path_buf(), mode);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
        self.cancel = Arc::new(AtomicBool::new(false));
        self.dropped = Arc::new(AtomicBool::new(false));
        self.result = Arc::new(Mutex::new(None));
        self.key = Some(key.clone());
        if mode == AudioView::None {
            return;
        }
        if duration > MAX_SECONDS {
            *self.result.lock().unwrap() = Some(Err(TOO_LONG.into()));
            return;
        }
        let (cancel, dropped, out, ctx) = (
            self.cancel.clone(),
            self.dropped.clone(),
            self.result.clone(),
            ctx.clone(),
        );
        if let Some(client) = crate::ui::preload::shared() {
            let id = client.render_audio(
                crate::ui::preload::AudioRenderRequest {
                    path: key.0,
                    version: 0,
                    mode,
                    window: None,
                    width: W,
                    prefetch_only: false,
                },
                move |reply| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let res = match reply {
                        crate::ui::preload::AudioReply::Rendered(rgba) => Ok(ctx.load_texture(
                            "audio-visual",
                            egui::ColorImage::from_rgba_unmultiplied([W, H], &rgba),
                            egui::TextureOptions::LINEAR,
                        )),
                        crate::ui::preload::AudioReply::Prefetched => {
                            Err("Unexpected prefetch reply".into())
                        }
                        crate::ui::preload::AudioReply::Failed(e) => Err(e),
                        crate::ui::preload::AudioReply::Dropped => {
                            dropped.store(true, Ordering::Relaxed);
                            crate::ui::wake::request(&ctx);
                            return;
                        }
                    };
                    *out.lock().unwrap() = Some(res);
                    crate::ui::wake::request(&ctx);
                },
            );
            self.job_id = Some(id);
        } else {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let result = render(&key.0, mode, None, W, &cancel).map(|rgba| {
                    ctx.load_texture(
                        "audio-visual",
                        egui::ColorImage::from_rgba_unmultiplied([W, H], &rgba),
                        egui::TextureOptions::LINEAR,
                    )
                });
                if !cancel.load(Ordering::Relaxed) {
                    *out.lock().unwrap() = Some(result);
                    crate::ui::wake::request(&ctx);
                }
            });
        }
    }
    pub fn result(&self) -> Option<Result<egui::TextureHandle, String>> {
        self.result.lock().ok()?.clone()
    }
}
/// One audio picture: a file at a given modification version, in one view mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualKey {
    pub path: PathBuf,
    pub version: u64,
    pub mode: AudioView,
}

impl VisualKey {
    fn same_track(&self, other: &Self) -> bool {
        self.path == other.path && self.version == other.version
    }
}

/// Three views of the selected track plus the hover target and four arrow neighbors.
const NEIGHBOR_LIMIT: usize = 5;
const CACHE_LIMIT: usize = 3 + NEIGHBOR_LIMIT;
/// Maximum GPU textures kept alive in the main process when `filespace-preload` holds the
/// full RAM cache. Older visited visuals drop their local GPU texture while staying warm
/// in `filespace-preload`.
const MAIN_AUDIO_GPU_LIMIT: usize = 4;
const PREFETCH_PARALLEL: usize = 2;
const DEBOUNCE: Duration = Duration::from_millis(100);

/// The first key is the foreground request when there is a selection. The remaining
/// keys are considered in order once the foreground has produced a picture or error.
#[cfg(test)]
fn load_order(current: Option<&VisualKey>, neighbors: &[VisualKey]) -> Vec<VisualKey> {
    load_order_with_limits(current, neighbors, true, NEIGHBOR_LIMIT)
}

#[derive(Clone, Copy, Debug)]
pub struct PrefetchPolicy {
    pub modes: bool,
    pub max_slots: usize,
    pub max_neighbors: usize,
}

impl Default for PrefetchPolicy {
    fn default() -> Self {
        Self {
            modes: true,
            max_slots: CACHE_LIMIT,
            max_neighbors: NEIGHBOR_LIMIT,
        }
    }
}

fn load_order_with_limits(
    current: Option<&VisualKey>,
    neighbors: &[VisualKey],
    prefetch_modes: bool,
    max_neighbors: usize,
) -> Vec<VisualKey> {
    let mut keys = Vec::with_capacity(3 + max_neighbors);
    if let Some(key) = current {
        keys.push(key.clone());
        if prefetch_modes {
            for mode in [AudioView::Waveform, AudioView::Spectrogram, AudioView::None] {
                if mode != key.mode
                    && !crate::fs::tracker::is_module_name(&key.path)
                    && !crate::fs::midi::is_midi_name(&key.path)
                {
                    keys.push(VisualKey {
                        mode,
                        ..key.clone()
                    });
                }
            }
        }
    }
    for key in neighbors.iter().take(max_neighbors) {
        if !crate::fs::tracker::is_module_name(&key.path)
            && !crate::fs::midi::is_midi_name(&key.path)
            && !keys.contains(key)
        {
            keys.push(key.clone());
        }
    }
    keys
}

struct Slot {
    key: VisualKey,
    cancel: Arc<AtomicBool>,
    result: Option<Result<egui::TextureHandle, String>>,
    pixels: SlotPixels,
    created: Instant,
    started: bool,
    /// True once a foreground pixel fetch was launched (distinguished from `prefetch_only`).
    started_fg: bool,
    /// True once `filespace-preload` confirmed this visual is rendered & cached in its RAM.
    prefetched: bool,
    /// Active helper job id (cancelled when the slot is dropped).
    job_id: Option<u64>,
    /// Shown at least once (kept in the visited LRU once finished).
    visited: bool,
    used: u64,
}
impl Slot {
    fn done(&self) -> bool {
        self.result.is_some()
    }
    fn bg_done(&self) -> bool {
        self.result.is_some() || self.prefetched
    }
    fn ok(&self) -> bool {
        matches!(self.result, Some(Ok(_)))
    }
    fn poll(
        &mut self,
        ctx: &egui::Context,
        foreground: bool,
        preload: Option<&Arc<crate::ui::preload::PreloadClient>>,
        cover: &mut impl FnMut(&VisualKey, &Arc<AtomicBool>, bool) -> super::assets::Asset,
    ) {
        // A dropped request never uploads unused pixels. The scheduler collects errors
        // separately so they can exclude both plot modes before starting more work.
        let taken = self
            .pixels
            .lock()
            .unwrap()
            .take_if(|r| !matches!(r, SlotOutput::Err(_) | SlotOutput::Dropped));
        match taken {
            Some(SlotOutput::Pixels(rgba)) => {
                self.result = Some(Ok(upload(ctx, "audio-visual", W, &rgba)));
                self.prefetched = true;
                self.job_id = None;
            }
            Some(SlotOutput::Prefetched) => {
                self.prefetched = true;
                self.job_id = None;
            }
            Some(SlotOutput::Err(_) | SlotOutput::Dropped) | None => {}
        }
        if self.done() {
            return;
        }
        // Background prefetch finished and cached in `filespace-preload`; nothing left until shown.
        if !foreground && self.prefetched {
            return;
        }
        // In-flight render: wait for it to finish (if a background prefetch finishes while
        // foreground is waiting, the next wake grabs the warm cache hit with zero debounce).
        if self.started
            && self.key.mode != AudioView::None
            && !(foreground && self.prefetched && !self.started_fg)
        {
            return;
        }
        // Background cover prefetch already started via `filespace-preload`: wait for it.
        if !foreground && self.started && self.key.mode == AudioView::None && preload.is_some() {
            return;
        }

        let warm_hit = foreground && self.prefetched && !self.started_fg;
        let delay = if warm_hit {
            Duration::ZERO
        } else {
            DEBOUNCE.saturating_sub(self.created.elapsed())
        };
        if !delay.is_zero() {
            ctx.request_repaint_after(delay);
        }
        if self.key.mode == AudioView::None {
            if !foreground && let Some(client) = preload {
                if !delay.is_zero() {
                    return;
                }
                self.started = true;
                let (cancel, out, ctx) = (self.cancel.clone(), self.pixels.clone(), ctx.clone());
                let id = client.decode_asset(
                    self.key.path.clone(),
                    None,
                    1024,
                    true,
                    true,
                    move |reply| {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let val = match reply {
                            crate::ui::preload::AssetReply::Prefetched
                            | crate::ui::preload::AssetReply::Decoded { .. } => {
                                SlotOutput::Prefetched
                            }
                            crate::ui::preload::AssetReply::Failed(_) => {
                                SlotOutput::Err("No cover art".into())
                            }
                            crate::ui::preload::AssetReply::Dropped => SlotOutput::Dropped,
                        };
                        *out.lock().unwrap() = Some(val);
                        crate::ui::wake::request(&ctx);
                    },
                );
                self.job_id = Some(id);
                return;
            }
            use super::assets::Asset;
            // A shared image cache clear or invalidation cancels its original job.
            if self.cancel.load(Ordering::Relaxed) {
                self.cancel = Default::default();
            }
            let result = match cover(&self.key, &self.cancel, delay.is_zero()) {
                Asset::Ready { tex, .. } => Ok(tex),
                Asset::None | Asset::Failed(_) => Err("No cover art".into()),
                Asset::Loading => {
                    self.started = delay.is_zero();
                    self.started_fg = foreground && delay.is_zero();
                    return;
                }
            };
            self.result = Some(result);
            self.started = true;
            self.started_fg = foreground;
            return;
        }
        if !delay.is_zero() {
            return;
        }
        self.started = true;
        self.started_fg = foreground;
        let (key, cancel, out, ctx) = (
            self.key.clone(),
            self.cancel.clone(),
            self.pixels.clone(),
            ctx.clone(),
        );
        if let Some(client) = preload {
            let prefetch_only = !foreground;
            let id = client.render_audio(
                crate::ui::preload::AudioRenderRequest {
                    path: key.path,
                    version: key.version,
                    mode: key.mode,
                    window: None,
                    width: W,
                    prefetch_only,
                },
                move |reply| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let val = match reply {
                        crate::ui::preload::AudioReply::Rendered(rgba) => SlotOutput::Pixels(rgba),
                        crate::ui::preload::AudioReply::Prefetched => SlotOutput::Prefetched,
                        crate::ui::preload::AudioReply::Failed(e) => SlotOutput::Err(e),
                        crate::ui::preload::AudioReply::Dropped => SlotOutput::Dropped,
                    };
                    *out.lock().unwrap() = Some(val);
                    crate::ui::wake::request(&ctx);
                },
            );
            self.job_id = Some(id);
        } else {
            std::thread::spawn(move || {
                let result = match render(&key.path, key.mode, None, W, &cancel) {
                    Ok(rgba) => SlotOutput::Pixels(rgba),
                    Err(e) => SlotOutput::Err(e),
                };
                if !cancel.load(Ordering::Relaxed) {
                    *out.lock().unwrap() = Some(result);
                    crate::ui::wake::request(&ctx);
                }
            });
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
    }
}

/// Both plot modes analyze the same audio. Keep recent failures by file version so
/// changing views or hovering the file cannot immediately start another analysis.
#[derive(Default)]
struct AnalysisFailures(std::collections::VecDeque<(VisualKey, String)>);

impl AnalysisFailures {
    fn record(&mut self, key: &VisualKey, reason: String) {
        self.0.retain(|(old, _)| !old.same_track(key));
        self.0.push_front((key.clone(), reason));
    }

    fn trim(&mut self, wanted: &[VisualKey], limit: usize) {
        let cap = limit.max(wanted.len()).max(CACHE_LIMIT);
        // Hovering more broken files must not evict the selected track's terminal state.
        while self.0.len() > cap {
            let Some(oldest) = self
                .0
                .iter()
                .rposition(|(key, _)| !wanted.iter().any(|w| w.same_track(key)))
            else {
                break;
            };
            self.0.remove(oldest);
        }
    }

    fn get(&self, key: &VisualKey) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.same_track(key))
            .map(|(_, reason)| reason.as_str())
    }
}

/// Whole-track pictures, prioritizing the current file and prefetches.
#[derive(Default)]
pub struct AudioCache {
    slots: Vec<Slot>,
    clock: u64,
    failures: AnalysisFailures,
}
impl AudioCache {
    /// Stop unfinished renders when the Inspector closes.
    pub fn cancel_unfinished(&mut self) {
        self.slots
            .retain(|s| s.visited && s.key.mode != AudioView::None && s.ok());
    }

    #[cfg(test)]
    pub fn update(
        &mut self,
        current: Option<&VisualKey>,
        duration: f64,
        neighbors: &[VisualKey],
        ctx: &egui::Context,
        cover: impl FnMut(&VisualKey, &Arc<AtomicBool>, bool) -> super::assets::Asset,
    ) -> Option<Result<egui::TextureHandle, String>> {
        self.update_configured(
            current,
            duration,
            neighbors,
            PrefetchPolicy::default(),
            ctx,
            cover,
        )
    }

    pub fn update_configured(
        &mut self,
        current: Option<&VisualKey>,
        duration: f64,
        neighbors: &[VisualKey],
        policy: PrefetchPolicy,
        ctx: &egui::Context,
        mut cover: impl FnMut(&VisualKey, &Arc<AtomicBool>, bool) -> super::assets::Asset,
    ) -> Option<Result<egui::TextureHandle, String>> {
        self.clock += 1;
        let clock = self.clock;
        let preload = crate::ui::preload::shared();
        let (max_slots, max_neighbors) = (policy.max_slots.max(4), policy.max_neighbors);
        // Collect completions before admitting any alternate view or neighbor.
        if let Some(key) = current
            && duration > MAX_SECONDS
            && self.failures.get(key) != Some(TOO_LONG)
        {
            self.failures.record(key, TOO_LONG.into());
        }
        for slot in &mut self.slots {
            match slot
                .pixels
                .lock()
                .unwrap()
                .take_if(|r| matches!(r, SlotOutput::Err(_) | SlotOutput::Dropped))
            {
                Some(SlotOutput::Err(reason)) => {
                    slot.job_id = None;
                    if slot.key.mode == AudioView::None {
                        // Cover failure does not invalidate waveform/spectrogram analysis.
                        slot.result = Some(Err(reason));
                    } else if self.failures.get(&slot.key).is_none() {
                        self.failures.record(&slot.key, reason);
                    }
                }
                Some(SlotOutput::Dropped) => {
                    // Canceled or dropped by refresh/helper restart: allow resubmission
                    // instead of recording a permanent failure for this track version.
                    slot.job_id = None;
                    slot.started = false;
                    slot.started_fg = false;
                }
                _ => {}
            }
        }
        let mut wanted = load_order_with_limits(current, neighbors, policy.modes, max_neighbors);
        self.failures.trim(&wanted, max_slots);
        wanted.retain(|key| {
            self.failures.get(key).is_none()
                || (key.mode == AudioView::None && current == Some(key))
        });
        self.slots.retain(|s| {
            let revisiting_failure =
                current == Some(&s.key) && s.visited && s.used != clock - 1 && s.done() && !s.ok();
            !revisiting_failure
                && (wanted.contains(&s.key)
                    || (s.visited
                        && s.key.mode != AudioView::None
                        && (s.ok() || (preload.is_some() && s.prefetched))
                        && self.failures.get(&s.key).is_none()))
        });
        let slot_limit = max_slots.max(wanted.len());
        // Make room before admitting new keys. Only finished, previously shown LRU
        // entries outside this frame's working set are eviction candidates.
        let missing = wanted
            .iter()
            .filter(|k| !self.slots.iter().any(|s| &s.key == *k))
            .count();
        while self.slots.len() + missing > slot_limit {
            let Some(oldest) = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| !wanted.contains(&s.key))
                .min_by_key(|(_, s)| s.used)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.slots.remove(oldest);
        }
        for key in &wanted {
            if !self.slots.iter().any(|s| &s.key == key) {
                self.slots.push(Slot {
                    key: key.clone(),
                    cancel: Default::default(),
                    result: Default::default(),
                    pixels: Default::default(),
                    created: Instant::now(),
                    started: false,
                    started_fg: false,
                    prefetched: false,
                    job_id: None,
                    visited: false,
                    used: clock,
                });
            }
        }
        for slot in &mut self.slots {
            let foreground = current == Some(&slot.key);
            if slot.started && !slot.done() {
                slot.poll(ctx, foreground, preload.as_ref(), &mut cover);
            }
        }
        let mut running = self
            .slots
            .iter()
            .filter(|s| current != Some(&s.key) && s.started && !s.bg_done())
            .count();
        let mut foreground_ready = true;
        let mut picture = current
            .filter(|key| key.mode != AudioView::None)
            .and_then(|key| self.failures.get(key))
            .map(|error| Err(error.to_owned()));
        for key in &wanted {
            let slot = self.slots.iter_mut().find(|s| &s.key == key).unwrap();
            let foreground = current == Some(key);
            let needs_poll = (!slot.started || (foreground && slot.prefetched && !slot.started_fg))
                && (foreground || (foreground_ready && running < PREFETCH_PARALLEL));
            if needs_poll {
                slot.poll(ctx, foreground, preload.as_ref(), &mut cover);
                if !foreground && slot.started && !slot.bg_done() {
                    running += 1;
                }
            }
            if current.is_some_and(|c| c.same_track(key)) {
                slot.used = clock;
            }
            if foreground {
                slot.visited = true;
                picture = slot.result.clone();
                foreground_ready = picture.is_some();
            }
        }
        // When `filespace-preload` holds the full RAM cache, cap the number of live GPU
        // textures kept in the main `filespace` process while leaving them warm in the helper.
        if preload.is_some() {
            let mut held: Vec<(u64, usize)> = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| current != Some(&s.key) && s.result.is_some())
                .map(|(i, s)| (s.used, i))
                .collect();
            if held.len() > MAIN_AUDIO_GPU_LIMIT {
                held.sort_by_key(|(u, _)| *u);
                let drop_n = held.len() - MAIN_AUDIO_GPU_LIMIT;
                for (_, idx) in held.into_iter().take(drop_n) {
                    let s = &mut self.slots[idx];
                    if s.ok() {
                        s.result = None;
                        s.prefetched = true;
                        s.started_fg = false;
                    }
                }
            }
        }
        picture
    }
    /// Pictures held (finished or in progress).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots.len()
    }
}

/// Width limits of the zoomed-in picture of a time window (pixels).
pub const DETAIL_MIN_W: usize = 256;
pub const DETAIL_MAX_W: usize = 8192;

/// Picture width for the window `start..end` seconds when `view` seconds span `px` pixels.
pub fn detail_width(px: f32, view: f64, start: f64, end: f64, texture_limit: usize) -> usize {
    let w = (px as f64 * (end - start) / view.max(1e-9)).ceil();
    (w as usize)
        .div_ceil(64)
        .saturating_mul(64)
        .clamp(DETAIL_MIN_W, DETAIL_MAX_W)
        .min(texture_limit)
}

/// A sharper picture of one time window, rendered when the view is zoomed in. The last
/// finished picture stays available while a newer window renders, so moving the view never
/// drops back to the coarse whole-track picture where the old one still covers it.
#[derive(Default)]
pub struct DetailVisual {
    request: Option<(VisualKey, f64, f64, usize)>,
    pending: bool,
    failed: bool,
    retried: bool,
    cancel: Arc<AtomicBool>,
    job_id: Option<u64>,
    result: DetailPixels,
    shown: Option<(VisualKey, f64, f64, egui::TextureHandle)>,
}
impl Drop for DetailVisual {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
    }
}
impl DetailVisual {
    /// Render `key` between `start` and `end` seconds, `width` pixels wide (replaces any
    /// previous request; the last finished picture stays shown until this one is ready).
    pub fn request(
        &mut self,
        key: &VisualKey,
        start: f64,
        end: f64,
        width: usize,
        ctx: &egui::Context,
    ) {
        let limit = ctx.input(|i| i.max_texture_side);
        let width = width.min(limit);
        if limit < H {
            return;
        }
        let request = (key.clone(), start, end, width);
        let same = self.request.as_ref() == Some(&request);
        if same && (!self.failed || self.retried) {
            return;
        }
        self.retried = same;
        self.failed = false;
        self.pending = true;
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
        self.cancel = Arc::new(AtomicBool::new(false));
        self.result = Arc::new(Mutex::new(None));
        self.request = Some(request);
        let (key, cancel, out, ctx) = (
            key.clone(),
            self.cancel.clone(),
            self.result.clone(),
            ctx.clone(),
        );
        if let Some(client) = crate::ui::preload::shared() {
            let id = client.render_audio(
                crate::ui::preload::AudioRenderRequest {
                    path: key.path,
                    version: key.version,
                    mode: key.mode,
                    window: Some((start, end - start)),
                    width,
                    prefetch_only: false,
                },
                move |reply| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let res = match reply {
                        crate::ui::preload::AudioReply::Rendered(rgba) => {
                            DetailOutput::Pixels(rgba)
                        }
                        crate::ui::preload::AudioReply::Prefetched
                        | crate::ui::preload::AudioReply::Failed(_) => DetailOutput::Err,
                        crate::ui::preload::AudioReply::Dropped => DetailOutput::Dropped,
                    };
                    *out.lock().unwrap() = Some(res);
                    crate::ui::wake::request(&ctx);
                },
            );
            self.job_id = Some(id);
        } else {
            std::thread::spawn(move || {
                let result = match render(
                    &key.path,
                    key.mode,
                    Some((start, end - start)),
                    width,
                    &cancel,
                ) {
                    Ok(rgba) => DetailOutput::Pixels(rgba),
                    Err(_) => DetailOutput::Err,
                };
                if !cancel.load(Ordering::Relaxed) {
                    *out.lock().unwrap() = Some(result);
                    crate::ui::wake::request(&ctx);
                }
            });
        }
    }
    /// Stop a running render and forget the pictures.
    pub fn cancel(&mut self) {
        if self.request.is_none() && self.shown.is_none() {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(id) = self.job_id.take()
            && let Some(client) = crate::ui::preload::shared()
        {
            client.cancel(id);
        }
        self.request = None;
        self.shown = None;
        self.result = Default::default();
    }
    /// Choose a detail span only when the previous request no longer covers the view and
    /// its look-ahead at sufficient resolution. Keep an overlapping in-flight follow render.
    pub fn next_window(
        &mut self,
        key: &VisualKey,
        view: std::ops::Range<f64>,
        duration: f64,
        px: f32,
        following: bool,
        texture_limit: usize,
    ) -> Option<(f64, f64, usize)> {
        let len = view.end - view.start;
        // Render two look-ahead intervals, renew with one still in reserve. The half-second
        // floor limits steady playback to two new spans per second even at maximum zoom.
        let ahead = if following { len.max(0.5) } else { 0.0 };
        let width = |s, e| detail_width(px, len, s, e, texture_limit);
        let covers = |s: f64, e: f64, w: usize| {
            w as f64 >= width(s, e) as f64 * 0.9
                && s <= view.start + 1e-6
                && e >= (view.end + ahead).min(duration) - 1e-6
        };
        if let Some((_, s, e, w)) = self.request.as_ref().filter(|r| &r.0 == key) {
            let sharp = *w as f64 >= width(*s, *e) as f64 * 0.9;
            if covers(*s, *e, *w) {
                return (self.failed && !self.retried).then_some((*s, *e, *w));
            }
            if following && sharp && self.pending && *e > view.start && *s < view.end {
                return None;
            }
        }
        if let Some((shown, start, end, tex)) = &self.shown
            && shown == key
            && covers(*start, *end, tex.size()[0])
        {
            self.cancel.store(true, Ordering::Relaxed);
            self.request = Some((key.clone(), *start, *end, tex.size()[0]));
            self.result = Default::default();
            self.pending = false;
            self.failed = false;
            self.retried = false;
            return None;
        }
        let start = (view.start - len * 0.25).max(0.0);
        let end = (view.end + (2.0 * ahead).max(len * 0.25)).min(duration);
        Some((start, end, width(start, end)))
    }
    /// The newest finished picture for `key` and its window.
    pub fn ready(
        &mut self,
        key: &VisualKey,
        view: std::ops::Range<f64>,
        ctx: &egui::Context,
    ) -> Option<(f64, f64, egui::TextureHandle)> {
        if let Some((k, start, end, width)) = self.request.clone()
            && k == *key
            && let Ok(mut r) = self.result.lock()
            && let Some(result) = r.take_if(|out| {
                (end > view.start && start < view.end) || matches!(out, DetailOutput::Dropped)
            })
        {
            drop(r);
            self.pending = false;
            match result {
                DetailOutput::Pixels(rgba) => {
                    self.shown = Some((k, start, end, upload(ctx, "audio-detail", width, &rgba)));
                }
                DetailOutput::Err => self.failed = true,
                DetailOutput::Dropped => {
                    self.request = None;
                    self.job_id = None;
                    self.failed = false;
                    self.retried = false;
                }
            }
        }
        self.shown
            .as_ref()
            .filter(|s| &s.0 == key)
            .map(|s| (s.1, s.2, s.3.clone()))
    }
}

/// Visible part of the track as fractions of its duration (time axis only).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeZoom {
    pub start: f64,
    pub end: f64,
}
impl Default for TimeZoom {
    fn default() -> Self {
        Self { start: 0., end: 1. }
    }
}
impl TimeZoom {
    pub fn len(&self) -> f64 {
        self.end - self.start
    }
    pub fn zoomed(&self) -> bool {
        self.len() < 0.999
    }
    /// Place the window directly from the playback clock, preserving its width at both ends.
    pub fn following(self, playhead: f64, enabled: bool, moving: bool) -> Self {
        if !enabled || !moving || !self.zoomed() {
            return self;
        }
        let len = self.len();
        let start = (playhead - len * 0.5).clamp(0., 1. - len);
        Self {
            start,
            end: start + len,
        }
    }

    /// Keep the playhead at its screen coordinate when changing scale. A seek or a paused
    /// toggle can leave it outside the old window, in which case bring it back into view.
    pub fn zoom_at(&mut self, factor: f64, x: f64, min_len: f64, playhead: Option<f64>) {
        let Some(p) = playhead else {
            self.zoom(factor, x, min_len);
            return;
        };
        if (self.start..=self.end).contains(&p) {
            self.zoom(factor, (p - self.start) / self.len(), min_len);
        } else {
            self.zoom(factor, 0.5, min_len);
            *self = self.following(p, true, true);
        }
    }

    /// Track fraction at `x` ∈ [0, 1] across the visible window.
    pub fn at(&self, x: f64) -> f64 {
        self.start + x.clamp(0., 1.) * self.len()
    }
    /// Scale the window by `factor` (> 1 zooms in) keeping the point at `x` ∈ [0, 1] fixed.
    /// `min_len` is the smallest window as a fraction of the track.
    pub fn zoom(&mut self, factor: f64, x: f64, min_len: f64) {
        if !(factor.is_finite() && factor > 0.) {
            return;
        }
        let x = x.clamp(0., 1.);
        let anchor = self.at(x);
        let len = (self.len() / factor).clamp(min_len.min(1.), 1.);
        self.start = anchor - x * len;
        self.end = self.start + len;
        self.clamp();
    }
    /// Shift the window by `delta` track fractions.
    pub fn pan(&mut self, delta: f64) {
        if delta.is_finite() {
            self.start += delta;
            self.end += delta;
            self.clamp();
        }
    }
    /// Keep the current zoom factor, anchored at the start of a newly selected track.
    pub fn reset_to_start(&mut self) {
        let len = self.len().clamp(0., 1.);
        self.start = 0.;
        self.end = len;
    }
    /// Widen the window around its center if a shorter track cannot zoom this far in.
    pub fn clamp_min_len(&mut self, min_len: f64) {
        let min_len = min_len.clamp(0., 1.);
        if self.len() < min_len {
            let center = (self.start + self.end) * 0.5;
            self.start = center - min_len * 0.5;
            self.end = self.start + min_len;
            self.clamp();
        }
    }
    fn clamp(&mut self) {
        let len = self.len().clamp(0., 1.);
        self.start = self.start.clamp(0., 1. - len);
        self.end = self.start + len;
    }
}

/// Render `mode` for the whole track, or for `window` (start, length in seconds), as a
/// `width` × `H` RGBA picture. Exposed for the `filespace-preload` helper process.
pub(crate) fn render_rgba(
    path: &Path,
    mode: AudioView,
    window: Option<(f64, f64)>,
    width: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    super::assets::contained(|| render(path, mode, window, width, cancel))
}

/// Render `mode` for the whole track, or for `window` (start, length in seconds), as a
/// `width` × `H` RGBA picture.
fn render(
    path: &Path,
    mode: AudioView,
    window: Option<(f64, f64)>,
    width: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let input = crate::fs::launch::open_regular_file(path).map_err(|e| e.to_string())?;
    // Check the open descriptor too: a neighbor may have an ordinary audio suffix.
    let tracker = crate::fs::tracker::has_header(&input);
    if crate::fs::midi::has_header(&input)
        && !(tracker
            && matches!(
                crate::fs::midi::classify(&input, path, cancel),
                Ok(crate::fs::midi::Sequence::Module)
            ))
    {
        return Err("MIDI has no audio visualization".into());
    }
    if tracker {
        if crate::fs::tracker::is_module_name(path) || crate::fs::midi::is_midi_name(path) {
            return module::render(&input, mode, window, width, cancel);
        }
        return Err("Tracker module skipped during audio prefetch".into());
    }
    let tool = crate::fs::launch::find_in_path("ffmpeg")
        .ok_or("Install ffmpeg to enable audio visualizations")?;
    // never decode more than MAX_SECONDS only to discard the picture of a longer track; a
    // length that can't be read is treated the same way (the decode would be unbounded)
    crate::fs::launch::find_in_path("ffprobe")
        .ok_or("Install ffprobe (part of ffmpeg) to enable audio visualizations")?;
    // probe the file that will be decoded, not whatever the path names by then
    match input
        .try_clone()
        .ok()
        .and_then(|f| probe_duration(f, cancel))
    {
        Some(d) if d > MAX_SECONDS => return Err(TOO_LONG.into()),
        Some(_) => {}
        None if cancel.load(Ordering::Relaxed) => return Err("Cancelled".into()),
        None => return Err("Could not read the length of this track".into()),
    }
    // short waveform windows keep more samples per pixel; spectrograms keep 22.05 kHz so a
    // zoomed detail shares the whole-track frequency axis (0–11.025 kHz)
    let rate = if window.is_some() && mode == AudioView::Waveform {
        44100
    } else {
        22050
    };
    let (seek, length) = window
        .map(|(start, len)| (start.max(0.), len.clamp(0.01, 1800.)))
        .unwrap_or((0., 1800.));
    let samples = (length * rate as f64).round() as usize;
    let filter = match mode {
        AudioView::Waveform if window.is_some() => {
            // showwavespic assigns the division remainder to its last column.
            // Pad to a whole number of equally sized bins, render those bins,
            // then scale and crop off the padded time at the right edge.
            let bin = samples.div_ceil(width);
            let columns = samples.div_ceil(bin);
            let padded = columns * bin;
            let scaled = (padded as u64 * width as u64).div_ceil(samples as u64);
            format!(
                "aformat=channel_layouts=mono,aresample={rate},apad=whole_len={padded},atrim=end_sample={padded},showwavespic=s={columns}x{H}:colors=0xee813b:scale=sqrt:filter=peak,format=rgba,scale={scaled}:{H}:flags=neighbor,crop={width}:{H}:0:0"
            )
        }
        AudioView::Waveform => format!(
            "aformat=channel_layouts=mono,aresample={rate},showwavespic=s={width}x{H}:colors=0xee813b:scale=sqrt:filter=peak,format=rgba"
        ),
        _ => format!(
            "aformat=channel_layouts=mono,aresample={rate},showspectrumpic=s={width}x{H}:legend=0:scale=log:fscale=log:color=magma,format=rgba"
        ),
    };
    let mut command = Command::new(tool);
    command.args([
        "-v",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-filter_complex_threads",
        "1",
        "-protocol_whitelist",
        "file,pipe",
    ]);
    if seek > 0. {
        command.args(["-ss", &format!("{seek:.9}")]);
    }
    command
        .args([
            "-t",
            &format!("{length:.9}"),
            "-i",
            "/proc/self/fd/0",
            "-filter_complex",
            &filter,
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // The filters buffer decoded audio; cap helper address space as well as output and time.
    // It is told to read files only; the blocked network holds if it does not.
    unsafe {
        command.pre_exec(|| {
            cap_address_space(1024 * 1024 * 1024)?;
            block_network()
        });
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let nonblocking = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let start = Instant::now();
    let result = (|| {
        if nonblocking == -1 {
            return Err("Could not read audio analysis".into());
        }
        let size = width * H * 4;
        let mut bytes = Vec::with_capacity(size);
        let mut chunk = [0; 16384];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            if start.elapsed() > Duration::from_secs(30) {
                return Err("Audio analysis timed out; playback is still available".into());
            }
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                        if status.success() && bytes.len() == size {
                            return Ok(bytes);
                        }
                        return Err("Audio visualization unavailable for this file; playback is still available".into());
                    }
                }
                Ok(n) => {
                    if bytes.len() + n > size {
                        return Err("Invalid audio picture".into());
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                    continue;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.to_string()),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    // only a helper that hasn't been reaped yet: a reaped one's pid (and group id) may be reused
    if matches!(child.try_wait(), Ok(None)) {
        // SAFETY: signals only the helper's own, still existing process group
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    let _ = child.wait();
    result
}
/// Track length from the container header via `ffprobe` (`None` if unavailable or slow);
/// `input` is the opened file to measure.
fn probe_duration(input: std::fs::File, cancel: &AtomicBool) -> Option<f64> {
    let tool = crate::fs::launch::find_in_path("ffprobe")?;
    let mut command = Command::new(tool);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
            "-i",
            "/proc/self/fd/0",
        ])
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // it also runs on hovered and neighbouring files: cap its address space like ffmpeg's
    // SAFETY: setrlimit and prctl are async-signal-safe
    unsafe {
        command.pre_exec(|| {
            cap_address_space(512 * 1024 * 1024)?;
            block_network()
        });
    }
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None)
                if !cancel.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => break None,
        }
    };
    let Some(status) = status else {
        // still running (timeout or cancel), so not reaped: its process group is still its own
        // SAFETY: signals only the helper's own process group (set by `process_group(0)`).
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
        return None;
    };
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    child
        .stdout
        .take()?
        .take(256)
        .read_to_string(&mut out)
        .ok()?;
    out.trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.)
}

pub fn fraction(position: f64, duration: f64) -> f32 {
    if position.is_finite() && duration.is_finite() && duration > 0. {
        (position / duration).clamp(0., 1.) as f32
    } else {
        0.
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn playhead_is_bounded() {
        assert_eq!(fraction(5., 10.), 0.5);
        assert_eq!(fraction(-2., 10.), 0.);
        assert_eq!(fraction(12., 10.), 1.);
        assert_eq!(fraction(f64::NAN, 10.), 0.);
        assert_eq!(fraction(1., 0.), 0.);
    }
    #[test]
    fn time_zoom_keeps_anchor_and_bounds() {
        let mut z = TimeZoom::default();
        z.zoom(4., 0.5, 0.001);
        assert!((z.start - 0.375).abs() < 1e-9 && (z.end - 0.625).abs() < 1e-9);
        z.zoom(2., 0., 0.001);
        assert!((z.start - 0.375).abs() < 1e-9 && (z.len() - 0.125).abs() < 1e-9);
        z.pan(10.);
        assert_eq!((z.start, z.end), (0.875, 1.));
        z.pan(-10.);
        assert_eq!(z.start, 0.);
        z.zoom(1e9, 0.3, 0.01);
        assert!((z.len() - 0.01).abs() < 1e-9);
        z.zoom(1e-9, 0.3, 0.01);
        assert_eq!(z, TimeZoom::default());
        z.zoom(f64::NAN, 0.5, 0.01);
        assert_eq!(z, TimeZoom::default());
    }
    #[test]
    fn follow_centers_clamps_and_stands_still() {
        let view = TimeZoom {
            start: 0.25,
            end: 0.5,
        };
        assert_eq!(
            view.following(0.625, true, true),
            TimeZoom {
                start: 0.5,
                end: 0.75
            }
        );
        assert_eq!(
            view.following(0.01, true, true),
            TimeZoom {
                start: 0.,
                end: 0.25
            }
        );
        assert_eq!(
            view.following(0.99, true, true),
            TimeZoom {
                start: 0.75,
                end: 1.
            }
        );
        assert_eq!(view.following(0.9, true, false), view); // paused
        assert_eq!(view.following(0.9, false, true), view); // off or suspended
        let full = TimeZoom::default();
        assert_eq!(full.following(0.8, true, true), full);
    }

    #[test]
    fn follow_zoom_anchors_at_playhead_even_with_pointer_elsewhere() {
        let mut view = TimeZoom::default();
        for factor in [4.0, 0.5] {
            view.zoom_at(factor, 0.1, 0.001, Some(0.75));
            assert_eq!(view.at(0.75), 0.75);
        }
        view.zoom_at(2.0, 0.1, 0.001, Some(0.25));
        assert_eq!(view.at(0.5), 0.25); // playhead was outside the paused window
    }

    #[test]
    fn scrolling_detail_requests_follow_distance_instead_of_frame_rate() {
        let key = VisualKey {
            path: "track".into(),
            version: 1,
            mode: AudioView::Spectrogram,
        };
        for len in [0.25_f64, 2.0] {
            let mut detail = DetailVisual::default();
            let mut requests = Vec::new();
            for frame in 0..600 {
                let s = frame as f64 / 60.0;
                if let Some((a, b, w)) =
                    detail.next_window(&key, s..s + len, 100., 500., true, 4096)
                {
                    detail.request = Some((key.clone(), a, b, w));
                    requests.push(s);
                }
            }
            assert!(requests.len() >= 2);
            assert!(requests.windows(2).all(|p| p[1] - p[0] >= len.max(0.5)));
        }
    }

    impl AudioCache {
        fn sync(
            &mut self,
            key: &VisualKey,
            neighbors: &[VisualKey],
            ctx: &egui::Context,
        ) -> Option<Result<egui::TextureHandle, String>> {
            self.update(Some(key), 0., neighbors, ctx, |_, _, _| {
                super::super::assets::Asset::None
            })
        }
        fn prefetch(&mut self, neighbors: &[VisualKey], ctx: &egui::Context) {
            self.update(None, 0., neighbors, ctx, |_, _, _| {
                super::super::assets::Asset::None
            });
        }
    }

    #[test]
    fn plan_prioritizes_the_selected_view_and_limits_neighbors_to_that_view() {
        for mode in [AudioView::None, AudioView::Waveform, AudioView::Spectrogram] {
            let key = |n: &str| VisualKey {
                path: n.into(),
                version: 3,
                mode,
            };
            let current = key("selected.flac");
            let neighbors = [
                key("1.flac"),
                key("2.flac"),
                key("3.flac"),
                key("4.flac"),
                key("5.flac"),
            ];
            let order = load_order(Some(&current), &neighbors);
            assert_eq!(order.len(), CACHE_LIMIT);
            assert_eq!(order[0], current);
            for mode in [AudioView::Waveform, AudioView::Spectrogram, AudioView::None] {
                assert!(order[..3].contains(&VisualKey {
                    mode,
                    ..current.clone()
                }));
            }
            assert_eq!(order[3..], neighbors);
            assert_eq!(load_order(None, &neighbors), neighbors);
            for name in [
                "tracker.XM",
                "demo.s3m",
                "music.mod",
                "theme.IT",
                "mod.demo.mp3",
                "score.MID",
                "piece.KAR",
            ] {
                let tracker = key(name);
                assert!(load_order(None, std::slice::from_ref(&tracker)).is_empty());
                assert_eq!(load_order(Some(&tracker), &[]), [tracker]);
            }
        }
    }

    #[test]
    fn fast_selections_cancel_cold_requests_before_starting_any_worker() {
        let ctx = egui::Context::default();
        let mut cache = AudioCache::default();
        let mut previous: Option<Arc<AtomicBool>> = None;
        for i in 0..10 {
            let current = VisualKey {
                path: format!("{i}.wav").into(),
                version: 1,
                mode: AudioView::Waveform,
            };
            cache.sync(&current, &[], &ctx);
            assert!(cache.slots.iter().all(|s| !s.started));
            if let Some(cancel) = previous.take() {
                assert!(cancel.load(Ordering::Relaxed));
            }
            previous = Some(cache.slots[0].cancel.clone());
        }
    }

    #[test]
    fn prefetched_neighbor_survives_inspector_loading_pass() {
        let ctx = egui::Context::default();
        let key = |name: &str| VisualKey {
            path: name.into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        let (a, b, c) = (key("a.wav"), key("b.wav"), key("c.wav"));
        let mut cache = AudioCache::default();
        // A is visible; B is the next arrow-key target.
        cache.sync(&a, std::slice::from_ref(&b), &ctx);
        let prefetched = cache
            .slots
            .iter()
            .find(|s| s.key == b)
            .unwrap()
            .cancel
            .clone();
        // Finish A so the normal scheduler starts B's render.
        cache.slots[0].result = Some(Ok(ctx.load_texture(
            "A",
            egui::ColorImage::filled([1, 1], egui::Color32::WHITE),
            Default::default(),
        )));
        for slot in &mut cache.slots {
            slot.created -= DEBOUNCE;
        }
        cache.sync(&a, std::slice::from_ref(&b), &ctx);
        assert!(cache.slots.iter().any(|s| s.key == b && s.started));
        // (b.wav doesn't exist, and a render that has failed has no slot any more: this one goes on)
        for slot in &mut cache.slots {
            slot.pixels = Default::default();
        }
        // The views moved the cursor to B after drawing the Inspector. Its
        // inspection is pending, and its freshly computed neighbors exclude B.
        // The same foreground update now runs during inspection and after metadata arrives.
        cache.sync(&b, &[a, c], &ctx);
        let selected = cache.slots.iter().find(|s| s.key == b).unwrap();
        assert!(
            Arc::ptr_eq(&prefetched, &selected.cancel),
            "render was replaced"
        );
    }
    #[test]
    fn cache_bounds_visited_and_drops_unvisited_neighbors() {
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("filespace-audio-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tone = dir.join("tone.wav");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=0.2",
                    "-y"
                ])
                .arg(&tone)
                .status()
                .unwrap()
                .success()
        );
        for n in (0..10).chain(20..26).chain([30]) {
            std::fs::copy(&tone, dir.join(format!("{n}.wav"))).unwrap();
        }
        let ctx = egui::Context::default();
        let key = |n: usize| VisualKey {
            path: dir.join(format!("{n}.wav")),
            version: 0,
            mode: AudioView::Waveform,
        };
        let mut cache = AudioCache::default();
        let wait = |cache: &mut AudioCache, k: &VisualKey, n: &[VisualKey]| {
            let start = Instant::now();
            while cache.sync(k, n, &ctx).is_none() {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        for i in 0..10 {
            wait(&mut cache, &key(i), &[]);
        }
        assert_eq!(cache.len(), CACHE_LIMIT);
        // neighbors are added; unvisited ones vanish once they are no longer adjacent
        let neighbors: Vec<_> = (21..=25).map(key).collect();
        wait(&mut cache, &key(20), &neighbors);
        for wanted in load_order(Some(&key(20)), &neighbors) {
            assert!(cache.slots.iter().any(|s| s.key == wanted));
        }
        assert_eq!(cache.len(), CACHE_LIMIT);
        assert!(cache.slots.iter().any(|s| s.key == key(21)));
        wait(&mut cache, &key(30), &[]);
        assert!(
            !cache
                .slots
                .iter()
                .any(|s| s.key == key(21) || s.key == key(22))
        );
        assert!(cache.slots.iter().any(|s| s.key == key(20)));
        assert!(cache.len() <= CACHE_LIMIT);
        // a hovered file renders while nothing is shown and is ready once it is selected
        let start = Instant::now();
        while !cache.slots.iter().any(|s| s.key == key(22) && s.done()) {
            cache.prefetch(&[key(22)], &ctx);
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let hovered = cache.slots.iter().find(|s| s.key == key(22)).unwrap();
        let cached = hovered.result.clone().unwrap().unwrap();
        assert_eq!(
            cache.sync(&key(22), &[], &ctx).unwrap().unwrap().id(),
            cached.id()
        );
        let alternate = VisualKey {
            mode: AudioView::Spectrogram,
            ..key(22)
        };
        let start = Instant::now();
        while !cache.slots.iter().any(|s| s.key == alternate && s.ok()) {
            cache.sync(&key(22), &[], &ctx);
            assert!(start.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(10));
        }
        let tex = cache
            .slots
            .iter()
            .find(|s| s.key == alternate)
            .unwrap()
            .result
            .clone()
            .unwrap()
            .unwrap();
        ctx.tex_manager().write().take_delta().clear();
        for _ in 0..4 {
            assert_eq!(
                cache.sync(&alternate, &[], &ctx).unwrap().unwrap().id(),
                tex.id()
            );
            assert_eq!(
                cache.sync(&key(22), &[], &ctx).unwrap().unwrap().id(),
                cached.id()
            );
        }
        let mut delta = ctx.tex_manager().write().take_delta();
        assert!(
            delta.set.is_empty(),
            "warm view switches uploaded a texture"
        );
        delta.clear();
        cache.prefetch(&[key(21)], &ctx);
        assert!(cache.slots.iter().any(|s| s.key == key(21)));
        cache.prefetch(&[], &ctx);
        assert!(!cache.slots.iter().any(|s| s.key == key(21)));
        assert!(cache.slots.iter().any(|s| s.key == key(22)));
        assert!(cache.slots.iter().all(|s| s.visited));
        // failed pictures are not kept once the file is left
        let missing = VisualKey {
            path: dir.join("missing.wav"),
            version: 0,
            mode: AudioView::Waveform,
        };
        wait(&mut cache, &missing, &[]);
        wait(&mut cache, &key(31), &[]);
        assert!(!cache.slots.iter().any(|s| s.key == missing));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn audio_without_an_attachment_settles_on_no_cover_art() {
        use crate::fs::thumbnailer::ThumbCache;
        use crate::ui::assets::AssetCache;

        if crate::fs::launch::find_in_path("ffmpeg").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let key = VisualKey {
            path: dir.path().join("bare.mp3"),
            version: 1,
            mode: AudioView::None,
        };
        assert!(
            Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=0.1"])
                .arg(&key.path)
                .status()
                .unwrap()
                .success()
        );
        let ctx = egui::Context::default();
        let disk = ThumbCache::new(dir.path().join("cache"), dir.path().join("scratch"));
        let mut assets = AssetCache::with_cache(ctx.clone(), 32, Some(disk));
        let mut cache = AudioCache::default();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            assets.poll();
            if let Some(result) = cache.update(Some(&key), 0., &[], &ctx, |k, c, start| {
                assets.audio_cover(&k.path, None, c, start)
            }) {
                assert_eq!(result.err().as_deref(), Some("No cover art"));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn embedded_cover_and_both_plots_share_their_original_uploads() {
        use crate::fs::thumbnailer::ThumbCache;
        use crate::ui::assets::AssetCache;
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join("cover.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([190, 80, 40, 255]))
            .save(&cover)
            .unwrap();
        let path = dir.path().join("track.flac");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=0.25",
                    "-i"
                ])
                .arg(&cover)
                .args([
                    "-map",
                    "0:a",
                    "-map",
                    "1:v",
                    "-c:v",
                    "copy",
                    "-disposition:v",
                    "attached_pic"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let ctx = egui::Context::default();
        let shared = ThumbCache::new(dir.path().join("cache"), dir.path().join("scratch"));
        let mut assets = AssetCache::with_cache(ctx.clone(), 32, Some(shared));
        let current = VisualKey {
            path,
            version: 1,
            mode: AudioView::Waveform,
        };
        let next = VisualKey {
            path: dir.path().join("neighbor.flac"),
            ..current.clone()
        };
        std::fs::copy(&current.path, &next.path).unwrap();
        let mut frame = |cache: &mut AudioCache, key: &VisualKey, near: &[VisualKey]| {
            assets.poll();
            cache.update(Some(key), 0., near, &ctx, |k, c, start| {
                assets.audio_cover(&k.path, None, c, start)
            })
        };
        let mut cache = AudioCache::default();
        for (key, near) in [(&current, std::slice::from_ref(&next)), (&next, &[][..])] {
            let first_frame = frame(&mut cache, key, near);
            if key == &next {
                assert!(
                    first_frame.unwrap().is_ok(),
                    "prefetched neighbor missing on selection frame"
                );
                let mut delta = ctx.tex_manager().write().take_delta();
                assert!(
                    delta.set.is_empty(),
                    "selection uploaded the prefetched image again"
                );
                delta.clear();
            }
            let deadline = Instant::now() + Duration::from_secs(12);
            while !cache.slots.iter().all(Slot::done) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
                frame(&mut cache, key, near);
            }
            let mut delta = ctx.tex_manager().write().take_delta();
            for slot in &cache.slots {
                let id = slot.result.as_ref().unwrap().as_ref().unwrap().id();
                let new_upload =
                    key == &current || (slot.key.path == next.path && slot.key.mode != next.mode);
                assert_eq!(delta.set.contains_key(&id), new_upload, "{:?}", slot.key);
            }
            delta.clear();
        }
        let loaded: Vec<_> = cache
            .slots
            .iter()
            .filter(|s| s.key.path == next.path)
            .map(|s| (s.key.clone(), s.result.clone().unwrap().unwrap().id()))
            .collect();
        assert_eq!(loaded.len(), 3);
        for (key, id) in loaded.iter().rev().chain(&loaded) {
            assert_eq!(
                cache
                    .update(Some(key), 0., &[], &ctx, |_, _, _| panic!(
                        "warm cover requested again"
                    ))
                    .unwrap()
                    .unwrap()
                    .id(),
                *id
            );
        }
        let mut delta = ctx.tex_manager().write().take_delta();
        assert!(delta.set.is_empty());
        delta.clear();
    }

    #[test]
    fn known_long_duration_cancels_pending_analysis_and_excludes_neighbor_requests() {
        let ctx = egui::Context::default();
        let key = VisualKey {
            path: "podcast.mp3".into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        let mut cache = AudioCache::default();
        assert!(cache.sync(&key, &[], &ctx).is_none());
        let cancelled = cache.slots[0].cancel.clone();
        let picture = cache.update(Some(&key), MAX_SECONDS + 1., &[], &ctx, |_, _, _| {
            panic!("scheduled an unavailable track")
        });
        assert_eq!(picture.unwrap().err().as_deref(), Some(TOO_LONG));
        assert!(cancelled.load(Ordering::Relaxed));
        for mode in [AudioView::Waveform, AudioView::Spectrogram, AudioView::None] {
            let neighbor = VisualKey {
                mode,
                ..key.clone()
            };
            cache.prefetch(std::slice::from_ref(&neighbor), &ctx);
            assert!(cache.slots.is_empty());
            if mode != AudioView::None {
                assert_eq!(
                    cache.sync(&neighbor, &[], &ctx).unwrap().err().as_deref(),
                    Some(TOO_LONG)
                );
                assert!(cache.slots.is_empty());
            }
        }
        // A succession of other broken neighbors cannot turn this message back into a spinner.
        for n in 0..CACHE_LIMIT + 2 {
            let neighbor = VisualKey {
                path: format!("{n}.mp3").into(),
                ..key.clone()
            };
            cache.failures.record(&neighbor, "unavailable".into());
            assert_eq!(
                cache
                    .sync(&key, &[neighbor], &ctx)
                    .unwrap()
                    .err()
                    .as_deref(),
                Some(TOO_LONG)
            );
            assert!(cache.failures.0.len() <= CACHE_LIMIT);
        }
        // Cover art itself does not analyze audio and remains available on demand.
        let cover = VisualKey {
            mode: AudioView::None,
            ..key
        };
        cache.sync(&cover, &[], &ctx);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.slots[0].key, cover);
    }

    #[test]
    fn broken_and_removed_tracks_settle_and_new_versions_can_render() {
        use std::os::unix::fs::PermissionsExt;
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut cache = AudioCache::default();
        for (name, bytes) in [
            ("empty", &b""[..]),
            ("corrupt", &b"bad audio"[..]),
            ("unreadable", &b"audio"[..]),
            ("removed", &b"audio"[..]),
        ] {
            let key = VisualKey {
                path: dir.path().join(format!("{name}.mp3")),
                version: 1,
                mode: AudioView::Waveform,
            };
            std::fs::write(&key.path, bytes).unwrap();
            assert!(cache.sync(&key, &[], &ctx).is_none());
            if name == "removed" {
                std::fs::remove_file(&key.path).unwrap();
            } else if name == "unreadable" {
                std::fs::set_permissions(&key.path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            let error = loop {
                if let Some(result) = cache.sync(&key, &[], &ctx) {
                    break result.err().expect("broken audio returned pixels");
                }
                assert!(Instant::now() < deadline, "{name} still loading");
                std::thread::sleep(Duration::from_millis(10));
            };
            let alternate = VisualKey {
                mode: AudioView::Spectrogram,
                ..key.clone()
            };
            cache.prefetch(std::slice::from_ref(&alternate), &ctx);
            assert!(cache.slots.is_empty(), "{name} prefetched again");
            assert_eq!(
                cache.sync(&alternate, &[], &ctx).unwrap().err(),
                Some(error)
            );
            let changed = VisualKey { version: 2, ..key };
            assert!(cache.sync(&changed, &[], &ctx).is_none());
            assert!(cache.slots.iter().any(|s| s.key == changed));
        }
    }

    #[test]
    fn missing_cover_is_retried_once_per_visit() {
        let ctx = egui::Context::default();
        let a = VisualKey {
            path: "a.wav".into(),
            version: 1,
            mode: AudioView::None,
        };
        let b = VisualKey {
            path: "b.wav".into(),
            ..a.clone()
        };
        let mut cache = AudioCache::default();
        cache.sync(&a, &[], &ctx);
        let first = cache.slots[0].cancel.clone();
        cache.slots[0].result = Some(Err("fixture".into()));
        cache.sync(&b, std::slice::from_ref(&a), &ctx);
        cache.sync(&a, &[], &ctx);
        let second = cache
            .slots
            .iter()
            .find(|s| s.key == a)
            .unwrap()
            .cancel
            .clone();
        assert!(!Arc::ptr_eq(&first, &second));
        cache.slots.iter_mut().find(|s| s.key == a).unwrap().result = Some(Err("fixture".into()));
        assert!(cache.sync(&a, &[], &ctx).unwrap().is_err());
        assert!(Arc::ptr_eq(
            &second,
            &cache.slots.iter().find(|s| s.key == a).unwrap().cancel
        ));
    }

    #[test]
    fn panning_back_reuses_the_shown_detail_and_discards_the_unused_pixels() {
        let ctx = egui::Context::default();
        let key = VisualKey {
            path: "track.wav".into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        let shown = ctx.load_texture(
            "detail",
            egui::ColorImage::filled([512, H], egui::Color32::WHITE),
            Default::default(),
        );
        let id = shown.id();
        let mut detail = DetailVisual::default();
        detail.shown = Some((key.clone(), 0., 2., shown));
        detail.request = Some((key.clone(), 4., 6., 512));
        detail.pending = true;
        *detail.result.lock().unwrap() = Some(DetailOutput::Pixels(vec![0; 512 * H * 4]));
        let view = 0.5..1.5;
        assert_eq!(detail.ready(&key, view.clone(), &ctx).unwrap().2.id(), id);
        assert!(
            detail
                .next_window(&key, view, 10., 256., false, 4096)
                .is_none()
        );
        assert_eq!(detail.request, Some((key, 0., 2., 512)));
        assert!(detail.result.lock().unwrap().is_none());
    }

    #[test]
    fn detail_failure_allows_one_retry_for_the_same_window() {
        let ctx = egui::Context::default();
        let key = VisualKey {
            path: "missing.wav".into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        let width = detail_width(3000.0, 1.0, 0.0, 1.5, 4096);
        assert_eq!(width, 4096);
        let mut detail = DetailVisual::default();
        detail.request(&key, 0., 1., width, &ctx);
        for retried in [false, true] {
            let previous = detail.result.clone();
            *previous.lock().unwrap() = Some(DetailOutput::Err);
            detail.ready(&key, 0.0..1.0, &ctx);
            assert!(detail.failed);
            detail.request(&key, 0., 1., width, &ctx);
            assert_eq!(Arc::ptr_eq(&previous, &detail.result), retried);
        }
    }

    #[test]
    fn canceled_audio_analysis_retries_instead_of_recording_failure() {
        let ctx = egui::Context::default();
        let key = VisualKey {
            path: "refresh.wav".into(),
            version: 1,
            mode: AudioView::Waveform,
        };
        let mut cache = AudioCache::default();
        assert!(cache.sync(&key, &[], &ctx).is_none());
        let slot = cache.slots.iter_mut().find(|s| s.key == key).unwrap();
        // Simulate an in-flight helper job cancelled by F5 (ClearUnfinished).
        slot.started = true;
        slot.started_fg = true;
        slot.job_id = Some(42);
        *slot.pixels.lock().unwrap() = Some(SlotOutput::Dropped);

        assert!(cache.sync(&key, &[], &ctx).is_none());
        assert!(
            cache.failures.get(&key).is_none(),
            "canceled analysis must not poison AnalysisFailures"
        );
        let slot = cache.slots.iter().find(|s| s.key == key).unwrap();
        assert!(slot.job_id.is_none());
        assert!(!slot.started);

        // Switching to the alternate mode must also remain unblocked.
        let alternate = VisualKey {
            mode: AudioView::Spectrogram,
            ..key.clone()
        };
        assert!(cache.sync(&alternate, &[], &ctx).is_none());
        assert!(cache.slots.iter().any(|s| s.key == alternate));

        // DetailVisual must similarly allow resubmission without burning its retry budget.
        let mut detail = DetailVisual::default();
        detail.request(&key, 0.0, 1.0, 512, &ctx);
        // (in a new place, as that render fails some time later)
        detail.result = Arc::new(Mutex::new(Some(DetailOutput::Dropped)));
        assert!(detail.ready(&key, 0.0..1.0, &ctx).is_none());
        assert!(!detail.failed);
        assert!(!detail.retried);
        assert!(detail.request.is_none());
        assert!(
            detail
                .next_window(&key, 0.0..1.0, 10.0, 256.0, false, 4096)
                .is_some()
        );
    }

    #[test]
    fn tracker_views_render_from_module_pcm_and_disguised_neighbors_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let data = crate::fs::tracker::test_module("visual fixture", 4);
        let path = dir.path().join("song.mod");
        std::fs::write(&path, &data).unwrap();
        if crate::fs::tracker::unavailable().is_some() {
            return;
        }
        let cancel = AtomicBool::new(false);
        for mode in [AudioView::Waveform, AudioView::Spectrogram] {
            let rgba = render(&path, mode, Some((0., 0.5)), 64, &cancel).unwrap();
            assert_eq!(rgba.len(), 64 * H * 4);
            assert!(rgba.chunks_exact(4).any(|p| p[0] > 30));
        }
        let neighbor = dir.path().join("neighbor.mp3");
        std::fs::write(&neighbor, data).unwrap();
        assert!(
            render(&neighbor, AudioView::Waveform, None, W, &cancel)
                .unwrap_err()
                .contains("prefetch")
        );
        let midi = crate::fs::midi::tests::write_song_and_bank(dir.path());
        std::fs::copy(midi, &neighbor).unwrap();
        assert!(
            render(&neighbor, AudioView::Waveform, None, W, &cancel)
                .unwrap_err()
                .contains("MIDI")
        );
    }

    #[test]
    fn long_tracks_are_not_decoded() {
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("filespace-audio-long-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("long.flac");
        // 31 minutes of silence encodes quickly and small (FLAC is built into every ffmpeg)
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=8000:cl=mono",
                    "-t",
                    "1860",
                    "-c:a",
                    "flac",
                    "-y"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            probe_duration(std::fs::File::open(&path).unwrap(), &AtomicBool::new(false))
                .is_some_and(|d| d > MAX_SECONDS)
        );
        let start = Instant::now();
        assert_eq!(
            render(&path, AudioView::Waveform, None, W, &AtomicBool::new(false)).unwrap_err(),
            TOO_LONG
        );
        assert_eq!(
            render(
                &path,
                AudioView::Waveform,
                Some((1., 0.5)),
                W,
                &AtomicBool::new(false)
            )
            .unwrap_err(),
            TOO_LONG
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn address_space_cap_respects_a_lower_inherited_limit() {
        use std::os::unix::process::CommandExt;
        // Exercise both an inherited hard cap and a lower soft cap without
        // asking the child to raise either limit of this test runner.
        let mut inherited = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut inherited) },
            0
        );
        for hard in [true, false] {
            let soft = inherited
                .rlim_cur
                .min(if hard { 256 << 20 } else { 128 << 20 });
            let low = libc::rlimit {
                rlim_cur: soft,
                rlim_max: if hard { soft } else { inherited.rlim_max },
            };
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "ulimit -Sv"]).stdout(Stdio::piped());
            // SAFETY: only async-signal-safe calls in the child.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setrlimit(libc::RLIMIT_AS, &low) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    cap_address_space(512 << 20)
                });
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                (soft >> 10).to_string()
            );
        }
    }
    #[test]
    fn cancelled_analysis_never_starts_helper() {
        assert_eq!(
            render(
                Path::new("/nonexistent"),
                AudioView::Waveform,
                None,
                W,
                &AtomicBool::new(true)
            )
            .unwrap_err(),
            "Cancelled"
        );
    }
    /// Set FILESPACE_PLAYER_TEST to an audio fixture and put a delayed ffmpeg
    /// wrapper (sleep 5; exec /usr/bin/ffmpeg "$@") first in PATH.
    /// Runs the same workers as the inspectors without opening a desktop window.
    #[test]
    #[ignore]
    fn playback_during_pending_visualization() {
        let path = PathBuf::from(std::env::var("FILESPACE_PLAYER_TEST").unwrap());
        let ctx = egui::Context::default();
        for mode in [AudioView::Waveform, AudioView::Spectrogram] {
            let player = crate::ui::media::Player::new(&ctx, path.clone(), false, 0.);
            let deadline = Instant::now();
            while player.status().duration <= 0. {
                assert!(player.status().error.is_none());
                assert!(deadline.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut visual = AudioVisual::default();
            visual.sync(&path, mode, player.status().duration, &ctx);
            player.pause(false);
            let deadline = Instant::now();
            while player.status().position < 0.3 {
                assert!(player.status().error.is_none());
                assert!(deadline.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                visual.result().is_none(),
                "Helper must still be delayed for this test"
            );
            eprintln!(
                "{mode:?}: playback at {:.2}s while visualization is pending",
                player.status().position
            );
            while visual.result().is_none() {
                assert!(deadline.elapsed() < Duration::from_secs(12));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(visual.result().unwrap().is_ok());
            assert!(player.status().position > 1.);
        }
    }
    #[test]
    fn detail_waveform_places_a_pulse_at_its_track_time() {
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pulse.wav");
        // A 1 ms pulse at 250 ms in a 375 ms window with a non-integral
        // samples-to-pixels ratio. A last-column remainder shifts it by ~200 px.
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=if(between(t\\,0.250\\,0.251)\\,0.9\\,0):s=44100:d=0.375",
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let width = 2432;
        let rgba = render(
            &path,
            AudioView::Waveform,
            Some((0., 0.375)),
            width,
            &AtomicBool::new(false),
        )
        .unwrap();
        let row = &rgba[(H / 4) * width * 4..][..width * 4];
        let first = row.chunks_exact(4).position(|p| p[3] != 0).unwrap();
        assert!(first.abs_diff(width * 2 / 3) <= 2, "pulse at {first}");
    }

    #[test]
    fn generated_audio_has_both_pictures() {
        if crate::fs::launch::find_in_path("ffmpeg").is_none()
            || crate::fs::launch::find_in_path("ffprobe").is_none()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("filespace-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1",
                    "-y"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let wave = render(&path, AudioView::Waveform, None, W, &AtomicBool::new(false)).unwrap();
        let spectrum = render(
            &path,
            AudioView::Spectrogram,
            None,
            W,
            &AtomicBool::new(false),
        )
        .unwrap();
        let detail = render(
            &path,
            AudioView::Waveform,
            Some((0.25, 0.5)),
            DETAIL_MAX_W,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(detail.len(), DETAIL_MAX_W * H * 4);
        assert!(detail.chunks_exact(4).any(|p| p[3] > 0 && p[0] > 80));
        assert_eq!(wave.len(), W * H * 4);
        assert_eq!(spectrum.len(), W * H * 4);
        assert_ne!(wave, spectrum);
        assert!(spectrum.chunks_exact(4).any(|p| p[0] > 80));
        let _ = std::fs::remove_dir_all(dir);
    }
}
