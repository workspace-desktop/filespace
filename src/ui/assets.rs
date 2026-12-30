//! Asset service (design doc 7.6): bounded cache of thumbnails, image previews and folder
//! previews, produced on background threads and keyed by (path, mtime, size bucket). Stores
//! loading/error state to avoid repeated failing work.
//!
//! Thumbnails follow the freedesktop thumbnail spec ([`crate::fs::thumbnailer`]): a valid
//! thumbnail in `~/.cache/thumbnails` (ours or any other app's) is used first; images we can
//! decode are decoded in-process (EXIF orientation applied, decode sized to the request) and
//! the result is written back to the shared cache; other types (video, PDF, office, …) go to
//! the desktop's external thumbnailers, at most [`EXTERNAL_WORKERS`] processes at a time.
//!
//! Workers take the *newest* request first (LIFO) so the items currently on screen win, and
//! drop requests that were not re-requested within [`STALE_AFTER`] (scrolled out of view).

use crate::fs::thumbnailer::{self, FileStamp, ThumbCache, ThumbSize};
use crate::ui::folder_preview::{MAX_CARDS, tilt};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone)]
#[allow(dead_code)] // `Failed` text and `image*` APIs are consumed by the Inspector
pub enum Asset {
    /// Not supported for this file type (no thumbnail possible).
    None,
    Loading,
    Ready {
        tex: egui::TextureHandle,
        size: [usize; 2],
    },
    Failed(String),
}

/// Content preview of a folder (see [`AssetCache::folder_preview`] and
/// [`crate::ui::folder_preview::paint_folder_preview`]).
#[derive(Clone)]
#[allow(dead_code)] // consumed by the views (folder previews in Grid view)
pub enum FolderPreview {
    /// The folder could not be listed.
    None,
    Loading,
    /// `thumbs`: up to [`MAX_CARDS`] thumbnails of previewable children (may be empty), each with the
    /// [`tilt`](crate::ui::folder_preview::tilt) of its name;
    /// `count`: number of non-hidden children.
    Ready {
        thumbs: Vec<(egui::TextureHandle, f32)>,
        count: usize,
    },
}

/// Files larger than this are never decoded.
const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
/// Largest decode accepted: RGBA8 size of the image (256 MP) and the decoder's native buffer.
const MAX_DECODE_BYTES: u64 = 1 << 30;
/// Longest side accepted by the decoders (also enforced via `image::Limits`).
const MAX_SIDE: u32 = 65_535;
/// Aggregate memory that all workers together may reserve for decodes in flight.
pub(crate) const INFLIGHT_BUDGET: u64 = 2 * MAX_DECODE_BYTES;
/// Reserved from the in-flight budget while an external thumbnailer's output is decoded.
const EXTERNAL_DECODE_RESERVE: u64 = 64 * 1024 * 1024;
/// Requests not repeated for this long are dropped by the workers.
const STALE_AFTER: Duration = Duration::from_secs(2);
const WORKERS: usize = 3;
/// Concurrent external thumbnailer processes.
const EXTERNAL_WORKERS: usize = 2;
const THUMB_BUCKETS: [u32; 4] = [64, 128, 256, 512];
const MAX_FAILED: usize = 4096;
/// Folder previews: children scanned, candidates kept.
const FOLDER_SCAN_LIMIT: usize = 100_000;
const FOLDER_CANDIDATES: usize = 8;
const MAX_FOLDERS: usize = 4096;
/// Cap on GPU textures retained in the main `filespace` process when `filespace-preload` holds
/// the full configured RAM cache. Active on-screen textures are never evicted.
const MAIN_GPU_BUDGET_CAP_MB: u32 = 48;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Key {
    path: PathBuf,
    mtime: Option<SystemTime>,
    bucket: u32,
}

enum Slot {
    Loading {
        last_req: Arc<AtomicU64>,
        cover: Option<Arc<AtomicBool>>,
        job_id: Option<u64>,
    },
    Ready {
        tex: egui::TextureHandle,
        size: [usize; 2],
        bytes: usize,
        last_used: u64,
    },
    Failed(String),
}

/// Path, modification time and tilt.
type Children = Arc<[(PathBuf, Option<SystemTime>, f32)]>;

enum FolderSlot {
    Listing {
        mtime: Option<SystemTime>,
        last_req: Arc<AtomicU64>,
        job_id: Option<u64>,
    },
    Listed {
        mtime: Option<SystemTime>,
        count: usize,
        items: Children,
        last_used: u64,
    },
    Failed {
        mtime: Option<SystemTime>,
        last_used: u64,
    },
}

impl FolderSlot {
    fn mtime(&self) -> Option<SystemTime> {
        match self {
            FolderSlot::Listing { mtime, .. }
            | FolderSlot::Listed { mtime, .. }
            | FolderSlot::Failed { mtime, .. } => *mtime,
        }
    }
}

enum Task {
    Asset(Key, Option<Arc<AtomicBool>>),
    Folder {
        dir: PathBuf,
        mtime: Option<SystemTime>,
    },
}

struct Job {
    task: Task,
    epoch: u64,
    last_req: Arc<AtomicU64>,
}

struct Listing {
    count: usize,
    items: Vec<(PathBuf, Option<SystemTime>)>,
}

enum Done {
    Decoded {
        key: Key,
        epoch: u64,
        image: egui::ColorImage,
        dims: Option<[u32; 2]>,
    },
    Failed {
        key: Key,
        epoch: u64,
        msg: String,
    },
    Dropped {
        key: Key,
        epoch: u64,
    },
    /// `listing: None` = dropped as stale.
    Listed {
        dir: PathBuf,
        mtime: Option<SystemTime>,
        epoch: u64,
        listing: Option<Result<Listing, String>>,
    },
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    /// Jobs that need an external thumbnailer process.
    external: Mutex<Vec<Job>>,
    ext_cv: Condvar,
    shutdown: AtomicBool,
    start: Instant,
    mem: MemBudget,
    /// Shared freedesktop thumbnail cache (`None`: no cache dir; then nothing is persisted
    /// and external thumbnailers are not used).
    cache: Option<ThumbCache>,
}

/// Shared budget for decode buffers in flight across all worker threads. A decode reserves its
/// estimated peak before allocating and waits while others hold too much; a single decode is
/// always admitted when nothing else is in flight (each one is capped by [`MAX_DECODE_BYTES`]).
struct MemBudget {
    used: Mutex<u64>,
    cv: Condvar,
    cap: u64,
}

struct MemGuard<'a> {
    budget: &'a MemBudget,
    bytes: u64,
}

impl MemBudget {
    fn new(cap: u64) -> MemBudget {
        MemBudget {
            used: Mutex::new(0),
            cv: Condvar::new(),
            cap,
        }
    }

    /// Reserve `bytes`; `None` when `cancel` became true while waiting.
    fn acquire(&self, bytes: u64, cancel: &AtomicBool) -> Option<MemGuard<'_>> {
        let mut used = self.used.lock();
        while *used > 0 && *used + bytes > self.cap {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            self.cv.wait_for(&mut used, Duration::from_millis(100));
        }
        *used += bytes;
        Some(MemGuard {
            budget: self,
            bytes,
        })
    }
}

impl Drop for MemGuard<'_> {
    fn drop(&mut self) {
        *self.budget.used.lock() -= self.bytes;
        self.budget.cv.notify_all();
    }
}

impl Queue {
    fn new(cache: Option<ThumbCache>) -> Queue {
        Queue {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            external: Mutex::new(Vec::new()),
            ext_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            start: Instant::now(),
            mem: MemBudget::new(INFLIGHT_BUDGET),
            cache,
        }
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn is_stale(&self, last_req: &AtomicU64) -> bool {
        self.now_ms()
            .saturating_sub(last_req.load(Ordering::Relaxed))
            > STALE_AFTER.as_millis() as u64
    }

    /// Block until a job is available (LIFO); `None` on shutdown.
    fn pop(&self, jobs: &Mutex<Vec<Job>>, cv: &Condvar) -> Option<Job> {
        let mut jobs = jobs.lock();
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(j) = jobs.pop() {
                return Some(j);
            }
            cv.wait(&mut jobs);
        }
    }
}

pub struct AssetCache {
    /// Native file/folder/symbolic icons from the desktop icon theme.
    pub icons: crate::ui::sysicons::SystemIcons,
    ctx: egui::Context,
    slots: HashMap<Key, Slot>,
    dims: HashMap<PathBuf, [u32; 2]>,
    folders: HashMap<PathBuf, FolderSlot>,
    /// Lower-case extension → "an external thumbnailer handles it".
    ext_support: HashMap<OsString, bool>,
    queue: Arc<Queue>,
    tx: Sender<(Done, Option<Arc<AtomicBool>>)>,
    rx: Receiver<(Done, Option<Arc<AtomicBool>>)>,
    preload: Option<Arc<crate::ui::preload::PreloadClient>>,
    budget: usize,
    used: usize,
    tick: u64,
    epoch: u64,
    failed: usize,
}

impl Drop for AssetCache {
    fn drop(&mut self) {
        self.cancel_covers();
        if let Some(preload) = &self.preload {
            for slot in self.slots.values() {
                if let Slot::Loading {
                    job_id: Some(id), ..
                } = slot
                {
                    preload.cancel(*id);
                }
            }
            for slot in self.folders.values() {
                if let FolderSlot::Listing {
                    job_id: Some(id), ..
                } = slot
                {
                    preload.cancel(*id);
                }
            }
        }
        self.queue.shutdown.store(true, Ordering::Relaxed);
        self.queue.cv.notify_all();
        self.queue.ext_cv.notify_all();
    }
}

impl AssetCache {
    pub fn new(ctx: egui::Context, budget_mb: u32) -> AssetCache {
        Self::with_cache(ctx, budget_mb, ThumbCache::user())
    }

    /// Like [`AssetCache::new`] with an explicit thumbnail cache (`None`: in-memory only).
    pub fn with_cache(ctx: egui::Context, budget_mb: u32, cache: Option<ThumbCache>) -> AssetCache {
        let preload = crate::ui::preload::shared();
        let queue = Arc::new(Queue::new(if preload.is_some() { None } else { cache }));
        let (tx, rx) = crossbeam_channel::unbounded();
        let local_budget_mb = if let Some(client) = &preload {
            client.set_budget(budget_mb);
            budget_mb.clamp(16, MAIN_GPU_BUDGET_CAP_MB)
        } else {
            // In-process fallback (unit tests or FILESPACE_PRELOAD_IN_PROCESS): spawn local workers.
            let _ = std::thread::Builder::new()
                .name("filespace-thumb-registry".into())
                .spawn(|| {
                    thumbnailer::registry();
                });
            for i in 0..WORKERS {
                let q = queue.clone();
                let tx = tx.clone();
                let ctx = ctx.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("filespace-thumb-{i}"))
                    .spawn(move || worker(q, tx, ctx));
            }
            for i in 0..EXTERNAL_WORKERS {
                let q = queue.clone();
                let tx = tx.clone();
                let ctx = ctx.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("filespace-thumbext-{i}"))
                    .spawn(move || external_worker(q, tx, ctx));
            }
            budget_mb.max(16)
        };
        AssetCache {
            icons: crate::ui::sysicons::SystemIcons::new(ctx.clone(), "Adwaita"),
            ctx,
            slots: HashMap::new(),
            dims: HashMap::new(),
            folders: HashMap::new(),
            ext_support: HashMap::new(),
            queue,
            tx,
            rx,
            preload,
            budget: local_budget_mb as usize * 1024 * 1024,
            used: 0,
            tick: 0,
            epoch: 0,
            failed: 0,
        }
    }

    fn bucket_for(max_px: u32, cap: u32) -> u32 {
        let mut b = 64;
        while b < max_px && b < cap {
            b *= 2;
        }
        b
    }

    fn lookup(
        &mut self,
        path: &Path,
        mtime: Option<SystemTime>,
        bucket: u32,
        cover: Option<&Arc<AtomicBool>>,
        start: bool,
    ) -> Asset {
        if cover.is_none() && !self.can_thumbnail(path) {
            return Asset::None;
        }
        let key = Key {
            path: path.to_path_buf(),
            mtime,
            bucket,
        };
        let tick = self.tick;
        let now = self.queue.now_ms();
        if matches!(self.slots.get(&key), Some(Slot::Loading { cover: Some(c), .. }) if c.load(Ordering::Relaxed))
        {
            self.slots.remove(&key);
        }
        match self.slots.get_mut(&key) {
            Some(Slot::Ready {
                tex,
                size,
                last_used,
                ..
            }) => {
                *last_used = tick;
                return Asset::Ready {
                    tex: tex.clone(),
                    size: *size,
                };
            }
            Some(Slot::Failed(m)) => return Asset::Failed(m.clone()),
            Some(Slot::Loading { last_req, .. }) => {
                last_req.store(now, Ordering::Relaxed);
            }
            None if !start => return Asset::Loading,
            None => {
                let last_req = Arc::new(AtomicU64::new(now));
                let job_id = if let Some(client) = &self.preload {
                    let tx = self.tx.clone();
                    let ctx = self.ctx.clone();
                    let k = key.clone();
                    let epoch = self.epoch;
                    let cov = cover.cloned();
                    Some(client.decode_asset(
                        key.path.clone(),
                        key.mtime,
                        key.bucket,
                        cover.is_some(),
                        false,
                        move |reply| {
                            use crate::ui::preload::AssetReply;
                            let done = match reply {
                                AssetReply::Decoded { image, dims } => Done::Decoded {
                                    key: k,
                                    epoch,
                                    image,
                                    dims,
                                },
                                AssetReply::Prefetched | AssetReply::Dropped => {
                                    Done::Dropped { key: k, epoch }
                                }
                                AssetReply::Failed(msg) => Done::Failed { key: k, epoch, msg },
                            };
                            let _ = tx.send((done, cov));
                            crate::ui::wake::request(&ctx);
                        },
                    ))
                } else {
                    self.queue.jobs.lock().push(Job {
                        task: Task::Asset(key.clone(), cover.cloned()),
                        epoch: self.epoch,
                        last_req: last_req.clone(),
                    });
                    self.queue.cv.notify_one();
                    None
                };
                self.slots.insert(
                    key.clone(),
                    Slot::Loading {
                        last_req,
                        cover: cover.cloned(),
                        job_id,
                    },
                );
            }
        }
        // Audio slots retain their finished texture, so only publish the intended bucket.
        if cover.is_some() {
            return Asset::Loading;
        }
        // While loading, show another resolution of the same image if we have one.
        for b in THUMB_BUCKETS.iter().copied().chain([1024, 2048, 4096]) {
            if b == bucket {
                continue;
            }
            let k = Key {
                path: key.path.clone(),
                mtime,
                bucket: b,
            };
            if let Some(Slot::Ready {
                tex,
                size,
                last_used,
                ..
            }) = self.slots.get_mut(&k)
            {
                *last_used = tick;
                return Asset::Ready {
                    tex: tex.clone(),
                    size: *size,
                };
            }
        }
        Asset::Loading
    }

    /// Thumbnail no larger than `max_px` (physical pixels) on its longest side, for any regular
    /// file type that can be thumbnailed (images in-process; video, PDF, … via the desktop's
    /// thumbnailers; existing freedesktop-cache thumbnails are reused). Never blocks.
    /// Images are bucketed 64/128/256/512, other types 128/256/512 (the spec's cache sizes).
    /// `Asset::None` = nothing can thumbnail this type; `Failed` = this file could not be.
    pub fn thumbnail(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        let mut b = Self::bucket_for(max_px, 512);
        if !Self::is_image(path) {
            b = ThumbSize::for_px(b).px();
        }
        self.lookup(path, mtime, b, None, true)
    }

    #[allow(dead_code)]
    /// Full preview image for the Inspector, decoded to at most `max_px` (longest side).
    /// Non-image files get their largest thumbnail (up to 1024 px).
    /// Also returns original pixel dimensions via `image_dims` once decoded.
    pub fn image(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        let mut b = Self::bucket_for(max_px, 4096);
        if !Self::is_image(path) {
            b = ThumbSize::for_px(b.min(1024)).px();
        }
        self.lookup(path, mtime, b, None, true)
    }

    /// Share the Inspector image bucket and texture with ordinary previews. A cold
    /// request waits for the audio scheduler's debounce; a cache hit is immediate.
    pub fn audio_cover(
        &mut self,
        path: &Path,
        mtime: Option<SystemTime>,
        cancel: &Arc<AtomicBool>,
        start: bool,
    ) -> Asset {
        self.lookup(path, mtime, 1024, Some(cancel), start)
    }

    fn cancel_covers(&self) {
        for slot in self.slots.values() {
            if let Slot::Loading {
                cover: Some(cancel),
                ..
            } = slot
            {
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    #[allow(dead_code)]
    /// Original image dimensions, if the image was decoded.
    pub fn image_dims(&self, path: &Path) -> Option<[u32; 2]> {
        self.dims.get(path).copied()
    }

    /// Whether we can decode this file as an image (by extension).
    pub fn is_image(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "svg"
                | "svgz"
                | "blend"
                | "png"
                | "jpg"
                | "jpeg"
                | "jpe"
                | "jfif"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "tif"
                | "tiff"
                | "tga"
                | "qoi"
                | "pbm"
                | "pgm"
                | "ppm"
                | "pnm"
                | "pam"
                | "exr"
                | "hdr"
                | "dds"
                | "ff"
        )
    }

    /// Whether a thumbnail can be produced for this file name: an image we decode, or a type
    /// an installed freedesktop thumbnailer handles (cached per extension).
    pub fn can_thumbnail(&mut self, path: &Path) -> bool {
        if Self::is_image(path) {
            return true;
        }
        let Some(ext) = path.extension() else {
            return false;
        };
        let ext = ext.to_ascii_lowercase();
        if let Some(&b) = self.ext_support.get(&ext) {
            return b;
        }
        let b = thumbnailer::registry().for_path(path).is_some();
        self.ext_support.insert(ext, b);
        b
    }

    /// Content preview of folder `dir` whose mtime is `mtime` (from its `Entry`): the folder is
    /// listed on a worker (non-recursive, hidden entries skipped) and up to
    /// [`MAX_CARDS`] previewable children (images first, then videos, documents, …) are
    /// thumbnailed for `px` physical pixels through the same pipeline. Cached per (dir, mtime); a new mtime starts over. Never blocks.
    pub fn folder_preview(
        &mut self,
        dir: &Path,
        mtime: Option<SystemTime>,
        px: u32,
    ) -> FolderPreview {
        let tick = self.tick;
        let now = self.queue.now_ms();
        let (count, items) = match self.folders.get_mut(dir) {
            Some(FolderSlot::Listed {
                mtime: m,
                count,
                items,
                last_used,
            }) if *m == mtime => {
                *last_used = tick;
                (*count, items.clone())
            }
            Some(FolderSlot::Failed {
                mtime: m,
                last_used,
            }) if *m == mtime => {
                *last_used = tick;
                return FolderPreview::None;
            }
            Some(FolderSlot::Listing {
                mtime: m, last_req, ..
            }) if *m == mtime => {
                last_req.store(now, Ordering::Relaxed);
                return FolderPreview::Loading;
            }
            _ => {
                if self.folders.len() >= MAX_FOLDERS {
                    let keep_after = tick.saturating_sub(1);
                    self.folders.retain(|_, s| match s {
                        FolderSlot::Listing { .. } => true,
                        FolderSlot::Listed { last_used, .. }
                        | FolderSlot::Failed { last_used, .. } => *last_used >= keep_after,
                    });
                }
                let last_req = Arc::new(AtomicU64::new(now));
                let job_id = if let Some(client) = &self.preload {
                    let tx = self.tx.clone();
                    let ctx = self.ctx.clone();
                    let d = dir.to_path_buf();
                    let epoch = self.epoch;
                    Some(client.list_folder(d.clone(), mtime, move |reply| {
                        use crate::ui::preload::FolderListReply;
                        let listing = match reply {
                            FolderListReply::Ok { count, items } => {
                                Some(Ok(Listing { count, items }))
                            }
                            FolderListReply::Failed => Some(Err(String::new())),
                            FolderListReply::Dropped => None,
                        };
                        let _ = tx.send((
                            Done::Listed {
                                dir: d,
                                mtime,
                                epoch,
                                listing,
                            },
                            None,
                        ));
                        crate::ui::wake::request(&ctx);
                    }))
                } else {
                    let task = Task::Folder {
                        dir: dir.to_path_buf(),
                        mtime,
                    };
                    self.queue.jobs.lock().push(Job {
                        task,
                        epoch: self.epoch,
                        last_req: last_req.clone(),
                    });
                    self.queue.cv.notify_one();
                    None
                };
                self.folders.insert(
                    dir.to_path_buf(),
                    FolderSlot::Listing {
                        mtime,
                        last_req,
                        job_id,
                    },
                );
                return FolderPreview::Loading;
            }
        };
        let mut thumbs = Vec::with_capacity(MAX_CARDS.min(items.len()));
        let mut loading = 0;
        for (p, m, tilt) in items.iter() {
            // A picture that is still loading takes a place too, so that no picture is decoded
            // that will not be shown. One that fails leaves its place to the next candidate.
            if thumbs.len() + loading >= MAX_CARDS {
                break;
            }
            match self.thumbnail(p, *m, px) {
                Asset::Ready { tex, .. } => thumbs.push((tex, *tilt)),
                Asset::Loading => loading += 1,
                Asset::None | Asset::Failed(_) => {}
            }
        }
        if loading > 0 {
            return FolderPreview::Loading;
        }
        FolderPreview::Ready { thumbs, count }
    }

    #[allow(dead_code)]
    pub fn invalidate(&mut self, path: &Path) {
        let mut freed = 0;
        let mut failed = 0;
        self.slots.retain(|k, s| {
            if k.path != path {
                return true;
            }
            match s {
                Slot::Ready { bytes, .. } => freed += *bytes,
                Slot::Failed(_) => failed += 1,
                Slot::Loading {
                    cover: Some(cancel),
                    ..
                } => cancel.store(true, Ordering::Relaxed),
                Slot::Loading { .. } => {}
            }
            false
        });
        self.used = self.used.saturating_sub(freed);
        self.failed = self.failed.saturating_sub(failed);
        self.dims.remove(path);
        self.folders.remove(path);
        if let Some(client) = &self.preload {
            client.invalidate(path);
        }
    }

    /// F5 retries failed and pending previews. Ready entries already include their mtime.
    pub fn retry_unfinished(&mut self) {
        self.cancel_covers();
        self.slots
            .retain(|_, slot| matches!(slot, Slot::Ready { .. }));
        self.folders
            .retain(|_, slot| matches!(slot, FolderSlot::Listed { .. }));
        self.ext_support.clear();
        self.failed = 0;
        self.epoch += 1;
        self.queue.jobs.lock().clear();
        self.queue.external.lock().clear();
        if let Some(client) = &self.preload {
            client.clear_unfinished();
        }
    }

    pub fn set_budget(&mut self, mb: u32) {
        if let Some(client) = &self.preload {
            client.set_budget(mb);
            self.budget = mb.clamp(16, MAIN_GPU_BUDGET_CAP_MB) as usize * 1024 * 1024;
        } else {
            self.budget = mb.max(16) as usize * 1024 * 1024;
        }
    }

    /// Integrate finished decodes (upload textures) and evict beyond budget. Once per frame.
    pub fn poll(&mut self) {
        self.icons.poll();
        self.tick += 1;
        while let Ok((done, cover)) = self.rx.try_recv() {
            if let Some(cancel) = cover
                && cancel.load(Ordering::Relaxed)
            {
                let key = match &done {
                    Done::Decoded { key, .. }
                    | Done::Failed { key, .. }
                    | Done::Dropped { key, .. } => key,
                    Done::Listed { .. } => unreachable!(),
                };
                if matches!(self.slots.get(key), Some(Slot::Loading {cover: Some(active), ..}) if Arc::ptr_eq(active, &cancel))
                {
                    self.slots.remove(key);
                }
                continue;
            }
            match done {
                Done::Decoded {
                    key,
                    epoch,
                    image,
                    dims,
                } => {
                    if epoch != self.epoch
                        || !matches!(self.slots.get(&key), Some(Slot::Loading { .. }))
                    {
                        continue;
                    }
                    let size = image.size;
                    let bytes = size[0] * size[1] * 4;
                    let name = format!("thumb:{}@{}", key.path.display(), key.bucket);
                    let tex = self
                        .ctx
                        .load_texture(name, image, egui::TextureOptions::LINEAR);
                    if let Some(dims) = dims {
                        self.dims.insert(key.path.clone(), dims);
                    }
                    self.used += bytes;
                    self.slots.insert(
                        key,
                        Slot::Ready {
                            tex,
                            size,
                            bytes,
                            last_used: self.tick,
                        },
                    );
                }
                Done::Failed { key, epoch, msg } => {
                    if epoch != self.epoch {
                        continue;
                    }
                    if self.failed >= MAX_FAILED {
                        self.slots.retain(|_, s| !matches!(s, Slot::Failed(_)));
                        self.failed = 0;
                    }
                    self.failed += 1;
                    self.slots.insert(key, Slot::Failed(msg));
                }
                Done::Dropped { key, epoch } => {
                    if epoch == self.epoch
                        && matches!(self.slots.get(&key), Some(Slot::Loading { .. }))
                    {
                        self.slots.remove(&key);
                    }
                }
                Done::Listed {
                    dir,
                    mtime,
                    epoch,
                    listing,
                } => {
                    let pending = matches!(self.folders.get(&dir), Some(s @ FolderSlot::Listing { .. }) if s.mtime() == mtime);
                    if epoch != self.epoch || !pending {
                        continue;
                    }
                    let last_used = self.tick;
                    match listing {
                        None => {
                            self.folders.remove(&dir);
                        }
                        Some(Ok(l)) => {
                            let slot = FolderSlot::Listed {
                                mtime,
                                count: l.count,
                                items: l
                                    .items
                                    .into_iter()
                                    .map(|(path, mtime)| {
                                        let tilt = tilt(&path);
                                        (path, mtime, tilt)
                                    })
                                    .collect(),
                                last_used,
                            };
                            self.folders.insert(dir, slot);
                        }
                        Some(Err(_)) => {
                            self.folders
                                .insert(dir, FolderSlot::Failed { mtime, last_used });
                        }
                    }
                }
            }
        }
        if let Some(client) = &self.preload {
            let q = &self.queue;
            self.slots.retain(|_, s| match s {
                Slot::Loading {
                    last_req,
                    cover,
                    job_id,
                } => {
                    let stale = q.is_stale(last_req)
                        || cover.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
                    if stale {
                        if let Some(id) = job_id {
                            client.cancel(*id);
                        }
                        false
                    } else {
                        true
                    }
                }
                _ => true,
            });
            self.folders.retain(|_, s| match s {
                FolderSlot::Listing {
                    last_req, job_id, ..
                } if q.is_stale(last_req) => {
                    if let Some(id) = job_id {
                        client.cancel(*id);
                    }
                    false
                }
                _ => true,
            });
        }
        self.evict();
        // Keep frames coming while work is pending so visible requests stay fresh (an idle UI
        // would otherwise let them go stale behind slow thumbnailers).
        let pending = self
            .slots
            .values()
            .any(|s| matches!(s, Slot::Loading { .. }))
            || self
                .folders
                .values()
                .any(|s| matches!(s, FolderSlot::Listing { .. }));
        if pending {
            crate::ui::wake::request_after(&self.ctx, Duration::from_millis(300));
        }
    }

    /// LRU eviction of textures by byte budget; textures used in the last frame are kept.
    fn evict(&mut self) {
        if self.used <= self.budget {
            return;
        }
        let mut ready: Vec<(u64, Key, usize)> = self
            .slots
            .iter()
            .filter_map(|(k, s)| match s {
                Slot::Ready {
                    last_used, bytes, ..
                } => Some((*last_used, k.clone(), *bytes)),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(t, _, _)| *t);
        let keep_after = self.tick.saturating_sub(1);
        let mut evicted = false;
        for (t, k, bytes) in ready {
            if self.used <= self.budget * 9 / 10 || t >= keep_after {
                break;
            }
            self.slots.remove(&k);
            self.used = self.used.saturating_sub(bytes);
            evicted = true;
        }
        if evicted {
            crate::ui::trim_heap();
        }
    }
}

// ---------------------------------------------------------------------- helper-process bridge

pub(crate) struct DecodedRgba {
    pub width: u32,
    pub height: u32,
    /// As in a `Color32`, already multiplied by the opacity.
    pub rgba: Vec<u8>,
    pub dims: Option<[u32; 2]>,
}

pub(crate) enum HelperLoad {
    Ready(DecodedRgba),
    NeedsExternal,
    Failed(String),
}

pub(crate) struct HelperContext {
    queue: Queue,
}

impl HelperContext {
    pub(crate) fn new(cache: Option<ThumbCache>) -> Self {
        Self {
            queue: Queue::new(cache),
        }
    }

    pub(crate) fn shutdown(&self) {
        self.queue.shutdown.store(true, Ordering::Relaxed);
    }

    pub(crate) fn load(
        &self,
        path: &Path,
        bucket: u32,
        cover: bool,
        cancel: &AtomicBool,
    ) -> HelperLoad {
        let key = Key {
            path: path.to_path_buf(),
            mtime: None,
            bucket,
        };
        match load(&self.queue, &key, cover.then_some(cancel)) {
            Loaded::Image(img, dims) => HelperLoad::Ready(color_image_to_rgba(img, dims)),
            Loaded::NeedsExternal => HelperLoad::NeedsExternal,
            Loaded::Failed(msg) => HelperLoad::Failed(msg),
        }
    }

    pub(crate) fn load_external(
        &self,
        path: &Path,
        bucket: u32,
        cover: bool,
        cancel: &AtomicBool,
    ) -> Result<DecodedRgba, String> {
        let key = Key {
            path: path.to_path_buf(),
            mtime: None,
            bucket,
        };
        let (img, dims) = load_external(&self.queue, &key, cover.then_some(cancel))?;
        Ok(color_image_to_rgba(img, dims))
    }
}

fn color_image_to_rgba(img: egui::ColorImage, dims: Option<[u32; 2]>) -> DecodedRgba {
    let [w, h] = img.size;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for px in img.pixels {
        rgba.extend_from_slice(&px.to_array());
    }
    DecodedRgba {
        width: w as u32,
        height: h as u32,
        rgba,
        dims,
    }
}

pub(crate) type FolderItems = Vec<(PathBuf, Option<SystemTime>)>;

pub(crate) fn helper_list_folder(dir: &Path) -> Result<(usize, FolderItems), String> {
    let l = contained(|| list_folder(dir))?;
    Ok((l.count, l.items))
}

/// In-process worker: cache lookups, image decodes, folder listings. Jobs that need an
/// external thumbnailer are handed to the external queue.
fn worker(q: Arc<Queue>, tx: Sender<(Done, Option<Arc<AtomicBool>>)>, ctx: egui::Context) {
    while let Some(Job {
        task,
        epoch,
        last_req,
    }) = q.pop(&q.jobs, &q.cv)
    {
        let cover = match &task {
            Task::Asset(_, cover) => cover.clone(),
            Task::Folder { .. } => None,
        };
        let stale =
            q.is_stale(&last_req) || cover.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
        let msg = match task {
            Task::Folder { dir, mtime } => {
                let listing = (!stale).then(|| list_folder(&dir));
                Done::Listed {
                    dir,
                    mtime,
                    epoch,
                    listing,
                }
            }
            Task::Asset(key, _) if stale => Done::Dropped { key, epoch },
            Task::Asset(key, _) => match load(&q, &key, cover.as_deref()) {
                Loaded::Image(image, dims) => Done::Decoded {
                    key,
                    epoch,
                    image,
                    dims,
                },
                Loaded::Failed(msg) => Done::Failed { key, epoch, msg },
                Loaded::NeedsExternal => {
                    q.external.lock().push(Job {
                        task: Task::Asset(key, cover),
                        epoch,
                        last_req,
                    });
                    q.ext_cv.notify_one();
                    continue;
                }
            },
        };
        if tx.send((msg, cover)).is_err() {
            return;
        }
        crate::ui::wake::request(&ctx);
    }
}

/// Runs external thumbnailers, one process per worker ([`EXTERNAL_WORKERS`] in total).
fn external_worker(q: Arc<Queue>, tx: Sender<(Done, Option<Arc<AtomicBool>>)>, ctx: egui::Context) {
    while let Some(Job {
        task,
        epoch,
        last_req,
    }) = q.pop(&q.external, &q.ext_cv)
    {
        let Task::Asset(key, cover) = task else {
            continue;
        };
        let msg =
            if q.is_stale(&last_req) || cover.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                Done::Dropped { key, epoch }
            } else {
                match load_external(&q, &key, cover.as_deref()) {
                    Ok((image, dims)) => Done::Decoded {
                        key,
                        epoch,
                        image,
                        dims,
                    },
                    Err(msg) => Done::Failed { key, epoch, msg },
                }
            };
        if tx.send((msg, cover)).is_err() {
            return;
        }
        crate::ui::wake::request(&ctx);
    }
}

enum Loaded {
    Image(egui::ColorImage, Option<[u32; 2]>),
    Failed(String),
    NeedsExternal,
}

/// Runs `work` on a file. A decoder that crashes on it fails this file instead of ending the
/// thread, which would never answer again.
pub(crate) fn contained<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err("Decoder crashed".into()))
}

fn load(q: &Queue, key: &Key, cover: Option<&AtomicBool>) -> Loaded {
    contained(|| Ok(load_file(q, key, cover))).unwrap_or_else(Loaded::Failed)
}

/// Everything short of running an external program: a valid shared-cache thumbnail, else an
/// in-process image decode (stored back into the shared cache), else `NeedsExternal` when a
/// thumbnailer handles the type and no failure is recorded for this file version.
fn load_file(q: &Queue, key: &Key, cover: Option<&AtomicBool>) -> Loaded {
    let path = &key.path;
    let cancel = cover.unwrap_or(&q.shutdown);
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return Loaded::Failed(e.to_string()),
    };
    if !meta.is_file() {
        return Loaded::Failed("Not a regular file".into());
    }
    if crate::fs::font::is_specimen(path, key.bucket) {
        return match crate::fs::font::draw_file(path, cancel) {
            Ok(image) => Loaded::Image(image, None),
            Err(e) => Loaded::Failed(e),
        };
    }
    if cover.is_some()
        && crate::fs::launch::open_regular_file(path)
            .is_ok_and(|f| crate::fs::midi::has_header(&f) || crate::fs::tracker::has_header(&f))
    {
        return Loaded::Failed("No cover art".into());
    }
    let image = AssetCache::is_image(path);
    // Inspector-sized previews of images: direct decode, the cache stops at 1024 px.
    let vector = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"));
    if vector || (key.bucket > ThumbSize::XLarge.px() && image) {
        return match decode_file(path, key.bucket, &q.mem, cancel) {
            Ok((rgba, dims)) => Loaded::Image(to_color_image(&rgba), Some(dims)),
            Err(e) => Loaded::Failed(e),
        };
    }
    let size = ThumbSize::for_px(key.bucket);
    // Never read or write the cache for files inside the cache itself, or for downloads,
    // which leave nothing behind.
    let cache = q.cache.as_ref();
    let cache = cache.filter(|c| !c.contains(path) && !crate::fs::web::is_download(path));
    let stamp = FileStamp::of(&meta);
    let uri = thumbnailer::file_uri(path);
    if let Some(c) = cache
        && let Some((bytes, _)) = c.lookup(&uri, stamp, size)
        && let Ok((rgba, _)) = decode_png_bytes(&bytes, key.bucket, &q.mem, cancel)
    {
        let dims = if image {
            thumbnailer::thumb_image_dims(&bytes)
        } else {
            None
        };
        return Loaded::Image(to_color_image(&rgba), dims);
    }
    let external = thumbnailer::registry().for_path(path).is_some();
    if image {
        match decode_file(path, size.px(), &q.mem, cancel) {
            Ok((rgba, dims)) => {
                if let Some(c) = cache
                    && dims[0].max(dims[1]) > size.px()
                {
                    let mime = thumbnailer::registry().mime_for(path);
                    let _ = c.store(&uri, stamp, mime.as_deref(), size, &rgba, Some(dims));
                }
                return Loaded::Image(to_color_image(&fit(rgba, key.bucket)), Some(dims));
            }
            // a format variant our decoders reject may still work with the desktop's thumbnailer
            Err(e) if e == TOO_LARGE || !external || cache.is_none() => return Loaded::Failed(e),
            Err(_) => {}
        }
    }
    let Some(c) = cache else {
        return Loaded::Failed("No thumbnail".into());
    };
    if !external && cover.is_none() {
        return Loaded::Failed("No thumbnailer for this type".into());
    }
    if c.has_failed(&uri, stamp) {
        return Loaded::Failed("Thumbnailer failed".into());
    }
    Loaded::NeedsExternal
}

fn load_external(
    q: &Queue,
    key: &Key,
    cover: Option<&AtomicBool>,
) -> Result<(egui::ColorImage, Option<[u32; 2]>), String> {
    contained(|| generate(q, key, cover))
}

fn generate(
    q: &Queue,
    key: &Key,
    cover: Option<&AtomicBool>,
) -> Result<(egui::ColorImage, Option<[u32; 2]>), String> {
    let path = &key.path;
    let cancel = cover.unwrap_or(&q.shutdown);
    let cache = q.cache.as_ref().ok_or("No thumbnail cache")?;
    let size = ThumbSize::for_px(key.bucket.min(ThumbSize::XXLarge.px()));
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let uri = thumbnailer::file_uri(path);
    // another request (other bucket, other app) may have produced it meanwhile
    if let Some((bytes, _)) = cache.lookup(&uri, FileStamp::of(&meta), size)
        && let Ok((rgba, _)) = decode_png_bytes(&bytes, key.bucket, &q.mem, cancel)
    {
        return Ok((to_color_image(&rgba), None));
    }
    let Some(_reserved) = q.mem.acquire(EXTERNAL_DECODE_RESERVE, cancel) else {
        return Err("Cancelled".into());
    };
    let registry = thumbnailer::registry();
    use thumbnailer::ThumbnailSource;
    let (source, mime) = match registry.for_path(path) {
        Some((t, mime)) if cover.is_some() || mime.starts_with("audio/") => {
            (ThumbnailSource::EmbeddedCover(Some(t)), mime)
        }
        Some((t, mime)) => (ThumbnailSource::Desktop(t), mime),
        None if cover.is_some() => (
            ThumbnailSource::EmbeddedCover(None),
            registry.mime_for(path).ok_or("Unknown file type")?,
        ),
        None => return Err("No thumbnailer for this type".into()),
    };
    let rgba = cache.generate(source, path, &mime, size, cancel)?;
    Ok((to_color_image(&fit(rgba, key.bucket)), None))
}

/// Preview priority of a child (lower is better); `None` = not previewable.
fn preview_rank(path: &Path) -> Option<u8> {
    if AssetCache::is_image(path) {
        return Some(0);
    }
    let (_, mime) = thumbnailer::registry().for_path(path)?;
    Some(if mime.starts_with("video/") {
        1
    } else if mime == "application/pdf" || mime.starts_with("image/") {
        2
    } else if mime.starts_with("audio/") {
        4 // only works when there is cover art
    } else {
        3
    })
}

/// Count non-hidden children and pick preview candidates (cheap: `d_type` only, then a stat
/// for the few candidates).
fn list_folder(dir: &Path) -> Result<Listing, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut count = 0;
    let mut cands: Vec<(u8, OsString)> = Vec::new();
    for e in rd.take(FOLDER_SCAN_LIMIT).flatten() {
        let name = e.file_name();
        if name.as_encoded_bytes().first() == Some(&b'.') {
            continue;
        }
        count += 1;
        let Ok(ft) = e.file_type() else { continue };
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        if let Some(rank) = preview_rank(Path::new(&name)) {
            cands.push((rank, name));
        }
    }
    cands.sort_unstable();
    let items = cands
        .into_iter()
        .filter_map(|(_, name)| {
            let p = dir.join(name);
            let m = std::fs::metadata(&p).ok()?;
            (m.is_file() && m.len() > 0).then(|| (p, m.modified().ok()))
        })
        .take(FOLDER_CANDIDATES)
        .collect();
    Ok(Listing { count, items })
}

const TOO_LARGE: &str = "Image too large";

fn decode_limits() -> image::Limits {
    let mut l = image::Limits::default();
    l.max_image_width = Some(MAX_SIDE);
    l.max_image_height = Some(MAX_SIDE);
    l.max_alloc = Some(MAX_DECODE_BYTES);
    l
}

fn image_err(e: image::ImageError) -> String {
    match e {
        image::ImageError::Limits(_) => TOO_LARGE.into(),
        // some decoders (BMP) enforce their own size limits as format errors
        e => {
            let s = e.to_string();
            if s.to_ascii_lowercase().contains("too large") {
                TOO_LARGE.into()
            } else {
                s
            }
        }
    }
}

/// Peak memory to reserve for decoding a `w`×`h` image whose decoder buffer is `native`
/// bytes, or `Err("Image too large")`. Checked from the header, before any pixel allocation.
fn decode_cost(w: u32, h: u32, native: u64) -> Result<u64, String> {
    let rgba = w as u64 * h as u64 * 4;
    if w == 0 || h == 0 {
        return Err("Empty image".into());
    }
    if w > MAX_SIDE || h > MAX_SIDE || rgba > MAX_DECODE_BYTES || native > MAX_DECODE_BYTES {
        return Err(TOO_LARGE.into());
    }
    // decoder buffer + one full-size RGBA-sized copy (orientation / conversion)
    Ok(native + rgba)
}

fn to_color_image(rgba: &image::RgbaImage) -> egui::ColorImage {
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

/// Downscale so the longest side is at most `max_side` (aspect kept).
fn fit(rgba: image::RgbaImage, max_side: u32) -> image::RgbaImage {
    if rgba.width().max(rgba.height()) <= max_side {
        return rgba;
    }
    image::DynamicImage::ImageRgba8(rgba)
        .thumbnail(max_side, max_side)
        .to_rgba8()
}

/// Decode with limits and the shared memory budget, apply EXIF orientation, fit `max_side`.
/// Returns the pixels and the original (oriented) dimensions.
fn decode_reader<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
    max_side: u32,
    mem: &MemBudget,
    cancel: &AtomicBool,
) -> Result<(image::RgbaImage, [u32; 2]), String> {
    use image::ImageDecoder;
    let mut reader = reader.with_guessed_format().map_err(|e| e.to_string())?;
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().map_err(image_err)?;
    let (w, h) = decoder.dimensions();
    let cost = decode_cost(w, h, decoder.total_bytes())?;
    let Some(_reserved) = mem.acquire(cost, cancel) else {
        return Err("Cancelled".into());
    };
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(image_err)?;
    img.apply_orientation(orientation);
    let dims = [img.width(), img.height()];
    if img.width().max(img.height()) > max_side {
        img = img.thumbnail(max_side, max_side);
    }
    Ok((img.to_rgba8(), dims))
}

/// Decode `path`, apply EXIF orientation, downscale so the longest side is at most `max_side`.
///
/// Decompression-bomb safe: only regular files are opened (never FIFOs/devices); the header
/// is read first and images whose RGBA size exceeds [`MAX_DECODE_BYTES`] (or any side exceeds
/// [`MAX_SIDE`]) fail with "Image too large" before pixels are allocated; `image::Limits` are
/// set on the decoder as well; and the estimated peak is reserved from the shared `mem` budget.
/// JPEG: the image crate's zune-jpeg wrapper exposes no scaled (DCT) decode, so JPEGs are
/// decoded at full size (within the limits above) and then resized.
fn decode_file(
    path: &Path,
    max_side: u32,
    mem: &MemBudget,
    cancel: &AtomicBool,
) -> Result<(image::RgbaImage, [u32; 2]), String> {
    let file = crate::fs::launch::open_regular_file(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("File too large to preview".into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "svg" | "svgz") {
        return decode_svg(file, &ext, max_side, mem, cancel);
    }
    if ext == "blend" {
        let rgba = crate::fs::blend::thumbnail(file, cancel)?;
        let dims = [rgba.width(), rgba.height()];
        return Ok((fit(rgba, max_side), dims));
    }
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file));
    if let Ok(f) = image::ImageFormat::from_path(path) {
        reader.set_format(f); // formats without magic bytes (TGA) rely on the extension
    }
    decode_reader(reader, max_side, mem, cancel)
}

/// Largest raster an SVG may embed, and the total raster pixels decoded to render one document.
const SVG_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;
const SVG_DOCUMENT_PIXELS: u64 = 64 * 1024 * 1024;
/// Largest SVG text, decompressed, including all nested SVG images of one document.
const SVG_MAX_BYTES: usize = 16 * 1024 * 1024;
/// SVG images may nest this deep (each level is a full recursive parse).
const SVG_NESTING: usize = 3;
/// Node visits allowed when rendering one document (patterns, clips and masks render per use).
const SVG_RENDER_NODES: usize = 1_000_000;
/// Pixels of all the pictures that rendering one document may have in memory at a time (4 bytes
/// each), and may go through in total: the result, and one for each layer, mask, clip path, filter
/// step and pattern tile.
const SVG_LAYER_PIXELS: u64 = 128 * 1024 * 1024;
const SVG_TOTAL_PIXELS: u64 = 2 * 1024 * 1024 * 1024;
const GZIP: [u8; 2] = [0x1f, 0x8b];

/// Inflate at most `cap` bytes; `None` when the data is invalid or inflates past `cap`.
fn gunzip_capped(data: &[u8], cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .take(cap as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() <= cap).then_some(out)
}

/// First image descriptor's size in a GIF. resvg decodes this frame, which may be larger than
/// the logical screen size that image headers report.
fn gif_first_frame(data: &[u8]) -> Option<(u32, u32)> {
    let u16le = |i: usize| {
        data.get(i..i + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]) as u32)
    };
    let flags = *data.get(10)?;
    let mut i = 13
        + if flags & 0x80 != 0 {
            3 << ((flags & 7) + 1)
        } else {
            0
        };
    loop {
        match *data.get(i)? {
            0x2C => return Some((u16le(i + 5)?, u16le(i + 7)?)),
            0x21 => {
                i += 2;
                loop {
                    let n = *data.get(i)? as usize;
                    i += 1 + n;
                    if n == 0 {
                        break;
                    }
                }
            }
            _ => return None,
        }
    }
}

/// Size of the largest lossy frame in a WebP. The decoder decodes such a frame at its own size,
/// and only then compares that with the size of the picture that image headers report.
fn webp_largest_frame(data: &[u8]) -> (u32, u32) {
    let u32le = |i: usize| {
        data.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    // name, start of the content, and the next chunk
    let chunk = |at: usize| {
        let size = u32le(at + 4)? as usize;
        Some((&data[at..at + 4], at + 8, at + 8 + size + (size & 1)))
    };
    let mut largest = (0, 0);
    let mut at = 12;
    while let Some((name, content, next)) = chunk(at) {
        let frame = match name {
            b"VP8 " => Some(content),
            // an animation has its frames inside, each of them after its alpha channel, if any
            b"ANMF" => chunk(content + 16).and_then(|(name, content, next)| match name {
                b"VP8 " => Some(content),
                b"ALPH" => chunk(next).map(|(_, content, _)| content),
                _ => None,
            }),
            _ => None,
        };
        // 3 bytes of flags, the start code, and 14 bits each for width and height
        if let Some(frame) = frame
            && data.get(frame + 3..frame + 6) == Some(&[0x9d, 0x01, 0x2a])
            && let Some(size) = u32le(frame + 6)
        {
            let (w, h) = (size & 0x3FFF, (size >> 16) & 0x3FFF);
            if w * h > largest.0 * largest.1 {
                largest = (w, h);
            }
        }
        at = next;
    }
    largest
}

/// Pixels resvg allocates to decode an embedded PNG, JPEG, GIF or WebP, from its header.
fn raster_pixels(data: &[u8]) -> Option<u64> {
    let reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let format = reader.format();
    let (w, h) = reader.into_dimensions().ok()?;
    let (inner_w, inner_h) = match format {
        Some(image::ImageFormat::Gif) => gif_first_frame(data)?,
        Some(image::ImageFormat::WebP) => webp_largest_frame(data),
        _ => (0, 0),
    };
    Some((w as u64 * h as u64).max(inner_w as u64 * inner_h as u64))
}

/// usvg options for untrusted SVGs, without fonts, which take a while to load. Linked files are
/// never read. Embedded rasters are skipped when their header is unreadable, larger than
/// [`SVG_IMAGE_PIXELS`], or would take the document past [`SVG_DOCUMENT_PIXELS`]: resvg decodes
/// them at full size on every render. Nested SVG images are limited to [`SVG_NESTING`] levels and
/// [`SVG_MAX_BYTES`] of decompressed text.
pub(crate) fn svg_options() -> resvg::usvg::Options<'static> {
    use image::ImageFormat as F;
    use resvg::usvg::{ImageKind, Options, Tree};
    use std::sync::atomic::AtomicUsize;
    let mut options = Options::default();
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let (used, depth, inflated) = (AtomicU64::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    options.image_href_resolver.resolve_data = Box::new(move |mime, data, opts| {
        // Classify by content, as resvg's decoders do, so the size check can't be sidestepped by the MIME type.
        let kind: fn(Arc<Vec<u8>>) -> ImageKind = match image::guess_format(&data).ok() {
            Some(F::Png) => ImageKind::PNG,
            Some(F::Jpeg) => ImageKind::JPEG,
            Some(F::Gif) => ImageKind::GIF,
            Some(F::WebP) => ImageKind::WEBP,
            _ if matches!(mime, "image/svg+xml" | "text/plain") => {
                if depth.load(Ordering::Relaxed) >= SVG_NESTING {
                    return None;
                }
                // Every nested document is parsed again per `<use>`, so all of them share one text budget.
                let left = SVG_MAX_BYTES.saturating_sub(inflated.load(Ordering::Relaxed));
                let unpacked;
                let text: &[u8] = if data.starts_with(&GZIP) {
                    unpacked = gunzip_capped(&data, left)?;
                    &unpacked
                } else if data.len() <= left {
                    &data
                } else {
                    return None;
                };
                inflated.fetch_add(text.len(), Ordering::Relaxed);
                // usvg would inflate a second gzip layer without any limit
                if text.starts_with(&GZIP) {
                    return None;
                }
                depth.fetch_add(1, Ordering::Relaxed);
                let tree = Tree::from_data_nested(text, opts);
                depth.fetch_sub(1, Ordering::Relaxed);
                return tree.ok().map(ImageKind::SVG);
            }
            _ => return None,
        };
        let pixels = raster_pixels(&data)?;
        if pixels > SVG_IMAGE_PIXELS
            || used.fetch_add(pixels, Ordering::Relaxed) + pixels > SVG_DOCUMENT_PIXELS
        {
            return None;
        }
        Some(kind(data))
    });
    options
}

/// Can `tree` be rendered at `scale` on a picture of `size` within the limits above? resvg renders
/// a pattern, clip path or mask (and decodes the images in it) once per use, each on a picture of
/// its own, so a few shared or nested definitions can multiply the work and the memory enormously.
/// This goes the way of resvg's own code, without the pixels, and counts what that allocates.
fn svg_render_bounded(tree: &resvg::usvg::Tree, scale: f32, size: [u32; 2]) -> bool {
    use resvg::tiny_skia::Transform;
    use resvg::usvg::{Group, ImageKind, Node, Paint, filter};

    #[derive(Clone, Copy)]
    struct Step<'a> {
        /// The group whose children are rendered.
        group: &'a Group,
        /// It is the root of a document, pattern, clip path or mask, which has no layer.
        root: bool,
        transform: Transform,
        /// Size of the picture it is rendered on.
        on: [u64; 2],
        /// Largest size of a layer. In a clip path they are all as large as the picture.
        most: Option<[u64; 2]>,
        /// Pixels in memory by then.
        held: u64,
    }
    let area = |[w, h]: [u64; 2]| w.saturating_mul(h);
    let on = size.map(u64::from);
    let (mut decoded, mut total, mut nodes) = (0u64, area(on), 0usize);
    let mut todo = vec![Step {
        group: tree.root(),
        root: true,
        transform: Transform::from_scale(scale, scale),
        on,
        most: Some(on.map(|side| side * 5)),
        held: area(on),
    }];
    while let Some(mut at) = todo.pop() {
        let group = at.group;
        if !at.root {
            at.transform = at.transform.pre_concat(group.transform());
        }
        if !at.root && group.should_isolate() {
            if let Some(most) = at.most {
                at.on = match group.layer_bounding_box().transform(at.transform) {
                    // (what is too far outside of the picture is left out, so it may be smaller)
                    Some(b) => [(b.width(), most[0]), (b.height(), most[1])]
                        .map(|(side, most)| (side.ceil() as u64).saturating_add(4).min(most)),
                    None => most,
                };
            }
            let layer = area(at.on);
            at.held = at.held.saturating_add(layer);
            total = total.saturating_add(layer);
            for filter in group.filters() {
                // Each step copies what it uses, and keeps its result until the last one is done.
                let steps = filter.primitives().len();
                let held = at
                    .held
                    .saturating_add(layer.saturating_mul(steps as u64 + 4));
                if held > SVG_LAYER_PIXELS {
                    return false;
                }
                total = total.saturating_add(layer.saturating_mul(steps as u64 * 4));
                nodes += steps;
                for step in filter.primitives() {
                    if let filter::Kind::Image(image) = step.kind() {
                        let (x, y) = at.transform.get_scale();
                        todo.push(Step {
                            group: image.root(),
                            root: true,
                            transform: Transform::from_scale(x, y),
                            most: Some(at.on),
                            held,
                            ..at
                        });
                    }
                }
            }
            // Both need a picture as large as the layer, and a mask made of it. One that has another
            // one itself keeps them meanwhile.
            let mut held = at.held;
            let mut clip = group.clip_path();
            while let Some(c) = clip {
                held = held.saturating_add(layer.saturating_mul(2));
                total = total.saturating_add(layer.saturating_mul(2));
                todo.push(Step {
                    group: c.root(),
                    root: true,
                    transform: at.transform.pre_concat(c.transform()),
                    most: None,
                    held,
                    ..at
                });
                clip = c.clip_path();
            }
            held = at.held;
            let mut mask = group.mask();
            while let Some(m) = mask {
                held = held.saturating_add(layer.saturating_mul(2));
                total = total.saturating_add(layer.saturating_mul(2));
                todo.push(Step {
                    group: m.root(),
                    root: true,
                    held,
                    ..at
                });
                mask = m.mask();
            }
        }
        nodes += 1 + group.children().len();
        if at.held > SVG_LAYER_PIXELS || total > SVG_TOTAL_PIXELS || nodes > SVG_RENDER_NODES {
            return false;
        }
        for node in group.children() {
            match node {
                Node::Group(group) => todo.push(Step {
                    group,
                    root: false,
                    ..at
                }),
                Node::Text(text) => todo.push(Step {
                    group: text.flattened(),
                    root: false,
                    ..at
                }),
                Node::Path(path) => {
                    let fill = path.fill().map(|f| f.paint());
                    let stroke = path.stroke().map(|s| s.paint());
                    for paint in [fill, stroke].into_iter().flatten() {
                        let Paint::Pattern(pattern) = paint else {
                            continue;
                        };
                        // A tile is as large as the document says.
                        let (x, y) = at.transform.pre_concat(pattern.transform()).get_scale();
                        let rect = pattern.rect();
                        let on = [rect.width() * x, rect.height() * y].map(|s| s.round() as u64);
                        total = total.saturating_add(area(on));
                        todo.push(Step {
                            group: pattern.root(),
                            root: true,
                            transform: Transform::from_scale(x, y),
                            on,
                            held: at.held.saturating_add(area(on)),
                            ..at
                        });
                    }
                }
                Node::Image(image) => match image.kind() {
                    ImageKind::SVG(tree) => {
                        total = total.saturating_add(area(at.on));
                        todo.push(Step {
                            group: tree.root(),
                            root: true,
                            most: Some(at.on.map(|side| side.saturating_mul(5))),
                            held: at.held.saturating_add(area(at.on)),
                            ..at
                        });
                    }
                    ImageKind::PNG(data)
                    | ImageKind::JPEG(data)
                    | ImageKind::GIF(data)
                    | ImageKind::WEBP(data) => {
                        decoded = decoded.saturating_add(raster_pixels(data).unwrap_or(u64::MAX));
                        if decoded > SVG_DOCUMENT_PIXELS {
                            return false;
                        }
                    }
                },
            }
        }
    }
    true
}

/// Parse an untrusted SVG (`options` from [`svg_options`]).
pub(crate) fn parse_svg(
    bytes: &[u8],
    options: &resvg::usvg::Options,
) -> Result<resvg::usvg::Tree, String> {
    let unpacked;
    let mut bytes = bytes;
    // usvg inflates gzip data itself, without a limit
    if bytes.starts_with(&GZIP) {
        unpacked =
            gunzip_capped(bytes, SVG_MAX_BYTES).ok_or("SVG exceeds the 16 MiB preview limit")?;
        bytes = &unpacked;
    }
    if bytes.starts_with(&GZIP) {
        return Err("Invalid SVG".into());
    }
    resvg::usvg::Tree::from_data(bytes, options).map_err(|e| e.to_string())
}

/// The scale, and the size of the picture, at which the longest side of an SVG is `side`, or shorter
/// if that would take too much.
fn svg_scale(tree: &resvg::usvg::Tree, mut side: u32) -> Result<(f32, [u32; 2]), String> {
    let size = [tree.size().width(), tree.size().height()];
    loop {
        let scale = side as f32 / size[0].max(size[1]);
        let on = size.map(|s| (s * scale).round().clamp(1., side as f32) as u32);
        if svg_render_bounded(tree, scale, on) {
            return Ok((scale, on));
        }
        side /= 2;
        if side < 64 {
            return Err("SVG too complex to preview".into());
        }
    }
}

/// Render an SVG at the size of [`svg_scale`].
pub(crate) fn render_svg(
    tree: &resvg::usvg::Tree,
    side: u32,
) -> Result<resvg::tiny_skia::Pixmap, String> {
    use resvg::tiny_skia::{Pixmap, Transform};
    let (scale, [w, h]) = svg_scale(tree, side)?;
    let mut pixmap = Pixmap::new(w, h).ok_or("SVG raster allocation failed")?;
    let transform = Transform::from_scale(scale, scale);
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Ok(pixmap)
}

fn decode_svg(
    file: std::fs::File,
    ext: &str,
    max_side: u32,
    mem: &MemBudget,
    cancel: &AtomicBool,
) -> Result<(image::RgbaImage, [u32; 2]), String> {
    use resvg::usvg;
    let Some(_reserved) = mem.acquire(160 * 1024 * 1024 + SVG_LAYER_PIXELS * 4, cancel) else {
        return Err("Cancelled".into());
    };
    let bytes = read_svg(file, ext)?;
    let mut options = svg_options();
    static FONTS: std::sync::OnceLock<Arc<usvg::fontdb::Database>> = std::sync::OnceLock::new();
    options.fontdb = FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone();
    let tree = parse_svg(&bytes, &options)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let pixmap = render_svg(&tree, max_side)?;
    let (w, h) = (pixmap.width(), pixmap.height());
    let mut rgba = pixmap.take();
    for pixel in rgba.chunks_exact_mut(4) {
        let a = pixel[3] as u32;
        for c in &mut pixel[..3] {
            if let Some(value) = (*c as u32 * 255 + a / 2).checked_div(a) {
                *c = value.min(255) as u8;
            }
        }
    }
    Ok((
        image::RgbaImage::from_raw(w, h, rgba).ok_or("Invalid SVG raster")?,
        svg_dims(&tree),
    ))
}

fn read_svg(file: std::fs::File, ext: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let reader: Box<dyn Read> = if ext == "svgz" {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut bytes = Vec::new();
    reader
        .take(SVG_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > SVG_MAX_BYTES {
        return Err("SVG exceeds the 16 MiB preview limit".into());
    }
    Ok(bytes)
}

fn svg_dims(tree: &resvg::usvg::Tree) -> [u32; 2] {
    let size = tree.size();
    [size.width(), size.height()].map(|side| side.ceil().max(1.) as u32)
}

/// Width and height a picture is shown at, without decoding it. An SVG has to be parsed for that,
/// which is up to the helper: some of them crash usvg. Gives up when `stopped`.
pub(crate) fn natural_size(path: &Path, stopped: impl Fn() -> bool) -> Option<[u32; 2]> {
    use image::{ImageDecoder, metadata::Orientation};
    let file = crate::fs::launch::open_regular_file(path).ok()?;
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if matches!(ext.as_str(), "svg" | "svgz") {
        if let Some(helper) = crate::ui::preload::shared() {
            return helper.picture_size(path, file.metadata().ok()?.modified().ok(), stopped);
        }
        let bytes = read_svg(file, &ext).ok()?;
        let tree = parse_svg(&bytes, &svg_options()).ok()?;
        return Some(svg_dims(&tree));
    }
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file));
    if let Ok(format) = image::ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    let mut reader = reader.with_guessed_format().ok()?;
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    let turned = matches!(
        decoder.orientation(),
        Ok(Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH)
    );
    Some(if turned { [h, w] } else { [w, h] })
}

/// Decode a cached thumbnail PNG.
fn decode_png_bytes(
    bytes: &[u8],
    max_side: u32,
    mem: &MemBudget,
    cancel: &AtomicBool,
) -> Result<(image::RgbaImage, [u32; 2]), String> {
    let reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    decode_reader(reader, max_side, mem, cancel)
}

#[cfg(test)]
fn decode(
    path: &Path,
    bucket: u32,
    mem: &MemBudget,
    cancel: &AtomicBool,
) -> Result<(egui::ColorImage, [u32; 2]), String> {
    decode_file(path, bucket, mem, cancel).map(|(rgba, dims)| (to_color_image(&rgba), dims))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real 1×1 PNG, then the same header claiming `w`×`h` (IHDR CRC recomputed).
    fn sized_png(w: u32, h: u32) -> Vec<u8> {
        let mut p = Vec::new();
        image::RgbaImage::new(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut p), image::ImageFormat::Png)
            .unwrap();
        p[16..20].copy_from_slice(&w.to_be_bytes());
        p[20..24].copy_from_slice(&h.to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(&p[12..29]);
        p[29..33].copy_from_slice(&crc.sum().to_be_bytes());
        p
    }

    fn data_uri(mime: &str, data: &[u8]) -> String {
        let mut uri = format!("data:{mime},");
        for &b in data {
            uri.push_str(&format!("%{b:02X}"));
        }
        uri
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn svg_limits_frames_nesting_gzip_and_reuse() {
        let options = svg_options();
        let resolve = |mime: &str, data: Vec<u8>| {
            (options.image_href_resolver.resolve_data)(mime, Arc::new(data), &options)
        };
        // GIF whose 1×1 logical screen hides a 5000×5000 first frame.
        let mut gif = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
        gif.extend(b"\x21\xF9\x04\0\0\0\0\0\x2C\0\0\0\0\x88\x13\x88\x13\0\x02\x02\x44\x01\0\x3B");
        assert_eq!(gif_first_frame(&gif), Some((5000, 5000)));
        assert!(resolve("image/gif", gif).is_none());
        let mut small = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut small),
                image::ImageFormat::Gif,
            )
            .unwrap();
        assert!(resolve("image/gif", small).is_some());
        // WebPs of 1×1 with a 5000×5000 frame, one of them animated, with an alpha channel.
        let chunk = |name: &[u8], content: &[&[u8]]| {
            let content = content.concat();
            [name, &(content.len() as u32).to_le_bytes(), &content].concat()
        };
        let webp = |flags: u8, chunks: &[&[u8]]| {
            let canvas = chunk(b"VP8X", &[&[flags, 0, 0, 0, 0, 0, 0, 0, 0, 0]]);
            chunk(b"RIFF", &[b"WEBP", &canvas, &chunks.concat()])
        };
        let frame = chunk(b"VP8 ", &[b"\x10\0\0\x9D\x01\x2A\x88\x13\x88\x13"]);
        let alpha = chunk(b"ALPH", &[&[0, 0]]);
        let animation = chunk(b"ANMF", &[&[0; 16], &alpha, &frame]);
        for webp in [
            webp(0, &[&frame]),
            webp(2, &[&chunk(b"ANIM", &[&[0; 6]]), &animation]),
        ] {
            assert_eq!(webp_largest_frame(&webp), (5000, 5000));
            assert_eq!(raster_pixels(&webp), Some(25_000_000));
            assert!(resolve("image/webp", webp).is_none());
        }
        let mut small = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut small),
                image::ImageFormat::WebP,
            )
            .unwrap();
        assert!(resolve("image/webp", small).is_some());

        // Nested SVG images stop at SVG_NESTING levels.
        let mut svg =
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#.to_string();
        for _ in 0..6 {
            svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><image width="1" height="1" href="{}"/></svg>"#,
                data_uri("image/svg+xml", svg.as_bytes())
            );
        }
        fn depth(tree: &resvg::usvg::Tree) -> usize {
            let mut stack = vec![tree.root()];
            while let Some(g) = stack.pop() {
                for node in g.children() {
                    match node {
                        resvg::usvg::Node::Group(g) => stack.push(g),
                        resvg::usvg::Node::Image(i) => {
                            if let resvg::usvg::ImageKind::SVG(t) = i.kind() {
                                return 1 + depth(t);
                            }
                        }
                        _ => {}
                    }
                }
            }
            0
        }
        let Some(resvg::usvg::ImageKind::SVG(tree)) = resolve("image/svg+xml", svg.into_bytes())
        else {
            panic!("nested SVG not resolved")
        };
        assert_eq!(1 + depth(&tree), SVG_NESTING);
        // One gzip layer is fine; a second (which usvg would inflate without a limit) is not.
        let plain = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
        assert!(resolve("image/svg+xml", gzip(plain)).is_some());
        assert!(resolve("image/svg+xml", gzip(&gzip(plain))).is_none());

        let dir = std::env::temp_dir().join(format!("filespace-svg-limits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mem, cancel) = (MemBudget::new(INFLIGHT_BUDGET), AtomicBool::new(false));
        let file = dir.join("double.svg");
        std::fs::write(&file, gzip(&gzip(plain))).unwrap();
        assert_eq!(
            decode_file(&file, 64, &mem, &cancel).unwrap_err(),
            "Invalid SVG"
        );
        std::fs::write(&file, gzip(plain)).unwrap();
        assert!(decode_file(&file, 64, &mem, &cancel).is_ok());
        // A pattern holding one 4 MP image, filled into 32 shapes: 128 MP of decoding.
        let pattern = |uses: usize| {
            let rects: String = (0..uses)
                .map(|i| format!(r#"<rect x="{i}" width="1" height="1" fill="url(#p)"/>"#))
                .collect();
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="1"><pattern id="p" width="1" height="1"><image width="1" height="1" href="{}"/></pattern>{rects}</svg>"#,
                data_uri("image/png", &sized_png(2048, 2048))
            )
        };
        std::fs::write(&file, pattern(32)).unwrap();
        assert_eq!(
            decode_file(&file, 64, &mem, &cancel).unwrap_err(),
            "SVG too complex to preview"
        );
        std::fs::write(&file, pattern(8)).unwrap();
        assert!(decode_file(&file, 64, &mem, &cancel).is_ok());
        // One filter with 2000 primitives applied to 600 shapes: 1.2 million primitive runs.
        let offsets = "<feOffset dx=\"0\"/>".repeat(2000);
        let shapes = r#"<rect width="1" height="1" filter="url(#f)"/>"#.repeat(600);
        let filtered = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><filter id="f">{offsets}</filter>{shapes}</svg>"#
        );
        let tree = parse_svg(filtered.as_bytes(), &svg_options()).unwrap();
        assert_eq!(
            render_svg(&tree, 64).unwrap_err(),
            "SVG too complex to preview"
        );
        // A 1 MiB nested SVG instantiated 20 times: each `<use>` parses it again, within 16 MiB in total.
        let big = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><!--{}--></svg>"#,
            "x".repeat(1 << 20)
        );
        let uses = r##"<use href="#i"/>"##.repeat(20);
        let reused = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><defs><image id="i" width="1" height="1" href="{}"/></defs>{uses}</svg>"#,
            data_uri("image/svg+xml", big.as_bytes())
        );
        let tree = parse_svg(reused.as_bytes(), &svg_options()).unwrap();
        let mut nested = 0;
        let mut stack = vec![tree.root()];
        while let Some(g) = stack.pop() {
            for node in g.children() {
                match node {
                    resvg::usvg::Node::Group(g) => stack.push(g),
                    resvg::usvg::Node::Image(i) => {
                        nested += matches!(i.kind(), resvg::usvg::ImageKind::SVG(_)) as usize
                    }
                    _ => {}
                }
            }
        }
        assert!(
            (1..16).contains(&nested),
            "{nested} nested documents parsed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Everything that resvg gives a picture of its own counts, as large as it is there.
    #[test]
    fn svg_memory_is_bounded() {
        let tree = |content: &str| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">{content}</svg>"##
            );
            parse_svg(svg.as_bytes(), &svg_options()).unwrap()
        };
        let side =
            |content: &str, side: u32| svg_scale(&tree(content), side).map(|(_, [width, _])| width);
        let refused = || Err("SVG too complex to preview".to_string());
        // A pattern has tiles as large as it says, for a fill or a stroke, also inside of another.
        let tile = r##"<pattern id="p" width="1e6" height="1e6" patternUnits="userSpaceOnUse"><path d="M0 0h1v1z"/></pattern>"##;
        let inner = r##"<pattern id="q" width="1" height="1"><path d="M0 0h9v9z" fill="url(#p)"/></pattern>"##;
        for paint in ["fill", "stroke"] {
            let path = format!(r##"{tile}<path d="M0 0h9v9z" {paint}="url(#p)"/>"##);
            assert_eq!(side(&path, 64), refused());
        }
        let nested = format!(r##"{tile}{inner}<path d="M0 0h9v9z" fill="url(#q)"/>"##);
        assert_eq!(side(&nested, 64), refused());
        // One that is only too large at 128 is drawn at 64.
        let large = tile.replace("1e6", "1e3");
        let large = tree(&format!(r##"{large}<path d="M0 0h9v9z" fill="url(#p)"/>"##));
        assert_eq!(render_svg(&large, 128).unwrap().width(), 64);
        // Many small ones are fine.
        let small = tile.replace("1e6", "2");
        let paths = r##"<path d="M0 0h9v9z" fill="url(#p)"/>"##.repeat(1000);
        assert_eq!(side(&format!("{small}{paths}"), 1024), Ok(1024));

        // A layer is up to five times as wide and high as the picture. 30 of them inside of each
        // other are too much at 1024, but not at 256.
        let big = r##"<rect x="-100" y="-100" width="200" height="200"/>"##;
        let layers = |n: usize, attribute: &str, content: &str| {
            format!(
                "{}{content}{}",
                format!("<g {attribute}>").repeat(n),
                "</g>".repeat(n)
            )
        };
        assert_eq!(side(&layers(4, r#"opacity=".9""#, big), 1024), Ok(1024));
        assert_eq!(side(&layers(30, r#"opacity=".9""#, big), 1024), Ok(256));
        // One of them with a mask, a clip path or a filter needs more.
        let defs = format!(
            r##"<mask id="m" x="-9" y="-9" width="20" height="20">{big}</mask><clipPath id="c">{big}</clipPath><filter id="f" x="-9" y="-9" width="20" height="20">{}</filter>"##,
            "<feOffset dx=\"1\"/>".repeat(15)
        );
        for attribute in [
            "mask=\"url(#m)\"",
            "clip-path=\"url(#c)\"",
            "filter=\"url(#f)\"",
        ] {
            let one = layers(1, attribute, big);
            let outer = layers(
                if attribute.starts_with('f') { 0 } else { 3 },
                r#"opacity=".9""#,
                &one,
            );
            assert_eq!(
                side(&format!("{defs}{outer}"), 1024),
                Ok(512),
                "{attribute}"
            );
        }
        // An SVG in one gets a picture as large as the layer, and layers five times as large as that.
        let inner = r##"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><g opacity=".9"><rect x="-1e3" y="-1e3" width="2e3" height="2e3"/></g></svg>"##;
        let image = format!(
            r##"<image width="1" height="1" style="overflow:visible" href="{}"/>"##,
            data_uri("image/svg+xml", inner.as_bytes())
        );
        let content = layers(1, r#"opacity=".9""#, &format!("{big}{image}"));
        assert_eq!(side(&content, 1024), Ok(256));
    }

    #[test]
    fn a_decoder_that_crashes_fails_one_file() {
        let file = std::env::temp_dir().join(format!("filespace-crash-{}.svg", std::process::id()));
        std::fs::write(
            &file,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#,
        )
        .unwrap();
        let (helper, cancel) = (HelperContext::new(None), AtomicBool::new(false));
        // (a side of 0 makes the renderer crash)
        let HelperLoad::Failed(msg) = helper.load(&file, 0, false, &cancel) else {
            panic!("rendered")
        };
        assert_eq!(msg, "Decoder crashed");
        let again = helper.load(&file, 64, false, &cancel);
        assert!(matches!(again, HelperLoad::Ready(_)));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn svg_options_skip_oversized_embedded_rasters() {
        let sized = |w, h| Arc::new(sized_png(w, h));
        let options = svg_options();
        let resolve = |mime: &str, data| {
            (options.image_href_resolver.resolve_data)(mime, data, &options).is_some()
        };
        assert!(resolve("image/png", sized(1, 1)));
        assert!(!resolve("image/png", sized(20_000, 20_000)));
        // The MIME type doesn't matter: content decides how resvg decodes it.
        assert!(!resolve("image/svg+xml", sized(20_000, 20_000)));
        assert!(!resolve("text/plain", sized(20_000, 20_000)));
        assert!(!resolve("image/jpeg", Arc::new(b"not an image".to_vec())));
        // Per-document budget of 64 MP: with the 1×1 above, a fourth 16 MP image no longer fits.
        for _ in 0..3 {
            assert!(resolve("image/png", sized(4096, 4096)));
        }
        assert!(!resolve("image/png", sized(4096, 4096)));
        // Nested SVGs still resolve; linked files never do.
        let nested = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#.to_vec();
        assert!(resolve("image/svg+xml", Arc::new(nested)));
        assert!((options.image_href_resolver.resolve_string)("/etc/hostname", &options).is_none());
    }

    #[test]
    fn svg_rerasterizes_for_zoom_and_preserves_intrinsic_size() {
        let path = std::env::temp_dir().join(format!("filespace-svg-{}.svg", std::process::id()));
        std::fs::write(&path, r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#ff0000" fill-opacity="0.5"/></svg>"##).unwrap();
        let mem = MemBudget::new(INFLIGHT_BUDGET);
        let cancel = AtomicBool::new(false);
        for size in [128, 1024] {
            let (image, dims) = decode_file(&path, size, &mem, &cancel).unwrap();
            assert_eq!(dims, [40, 20]);
            assert_eq!(image.dimensions(), (size, size / 2));
            let pixel = image.get_pixel(size / 2, size / 4);
            assert_eq!(pixel[0], 255);
            assert!((127..=129).contains(&pixel[3]));
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn buckets() {
        assert_eq!(AssetCache::bucket_for(10, 512), 64);
        assert_eq!(AssetCache::bucket_for(65, 512), 128);
        assert_eq!(AssetCache::bucket_for(256, 512), 256);
        assert_eq!(AssetCache::bucket_for(5000, 512), 512);
        assert_eq!(AssetCache::bucket_for(1500, 4096), 2048);
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    fn png_bomb(w: u32, h: u32) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]); // 8-bit RGBA
        v.extend(13u32.to_be_bytes());
        v.extend(&ihdr);
        v.extend(crc32(&ihdr).to_be_bytes());
        let idat = b"IDAT\x78\x9c\x03\x00\x00\x00\x00\x01".to_vec();
        v.extend(((idat.len() - 4) as u32).to_be_bytes());
        v.extend(&idat);
        v.extend(crc32(&idat).to_be_bytes());
        v
    }

    fn bmp_bomb(w: i32, h: i32) -> Vec<u8> {
        let mut v = b"BM".to_vec();
        v.extend(70u32.to_le_bytes()); // file size
        v.extend([0u8; 4]);
        v.extend(54u32.to_le_bytes()); // pixel data offset
        v.extend(40u32.to_le_bytes()); // BITMAPINFOHEADER
        v.extend(w.to_le_bytes());
        v.extend(h.to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(32u16.to_le_bytes());
        v.extend([0u8; 24]); // BI_RGB, sizes, resolution, palette counts
        v.extend([0u8; 16]); // a few pixels
        v
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("filespace-assets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn decompression_bombs_fail_fast() {
        let d = tmp_dir("bomb");
        let mem = MemBudget::new(INFLIGHT_BUDGET);
        let cancel = AtomicBool::new(false);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("huge.png", png_bomb(100_000, 100_000)),
            ("wide.png", png_bomb(60_000, 60_000)), // within MAX_SIDE but 14 GB of RGBA
            ("huge.bmp", bmp_bomb(100_000, 100_000)),
            ("wide.bmp", bmp_bomb(60_000, 60_000)),
        ];
        for (name, bytes) in cases {
            let p = d.join(name);
            std::fs::write(&p, bytes).unwrap();
            let t = Instant::now();
            let r = decode(&p, 256, &mem, &cancel);
            assert!(
                t.elapsed() < Duration::from_millis(500),
                "{name} took {:?}",
                t.elapsed()
            );
            match r {
                Err(e) => assert_eq!(e, TOO_LARGE, "{name}"),
                Ok(_) => panic!("{name} decoded"),
            }
            assert_eq!(*mem.used.lock(), 0);
        }
        // a bomb in the thumbnail cache is rejected the same way
        let t = Instant::now();
        assert_eq!(
            decode_png_bytes(&png_bomb(60_000, 60_000), 128, &mem, &cancel).unwrap_err(),
            TOO_LARGE
        );
        assert!(t.elapsed() < Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn decodes_normal_images_and_skips_fifos() {
        let d = tmp_dir("ok");
        let p = d.join("small.png");
        image::RgbaImage::from_pixel(300, 100, image::Rgba([10, 20, 30, 255]))
            .save(&p)
            .unwrap();
        let mem = MemBudget::new(INFLIGHT_BUDGET);
        let cancel = AtomicBool::new(false);
        let (img, dims) = decode(&p, 128, &mem, &cancel).unwrap();
        assert_eq!(dims, [300, 100]);
        assert_eq!(img.size[0], 128);
        assert_eq!(*mem.used.lock(), 0);
        // a FIFO named like an image fails immediately instead of blocking a worker
        let fifo = d.join("pipe.png");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let t = Instant::now();
        assert!(decode(&fifo, 128, &mem, &cancel).is_err());
        assert!(t.elapsed() < Duration::from_millis(500));
        let q = Queue::new(Some(ThumbCache::new(
            d.join("thumbnails"),
            d.join("scratch"),
        )));
        let key = Key {
            path: fifo,
            mtime: None,
            bucket: 128,
        };
        assert!(matches!(load(&q, &key, None), Loaded::Failed(_)));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn images_are_written_to_and_read_from_the_shared_cache() {
        let d = tmp_dir("pipeline");
        let cache = ThumbCache::new(d.join("thumbnails"), d.join("scratch"));
        let q = Queue::new(Some(cache.clone()));
        let p = d.join("photo 1.png");
        image::RgbaImage::from_pixel(800, 400, image::Rgba([9, 99, 199, 255]))
            .save(&p)
            .unwrap();
        let key = Key {
            path: p.clone(),
            mtime: None,
            bucket: 64,
        };
        let Loaded::Image(img, dims) = load(&q, &key, None) else {
            panic!("not decoded")
        };
        assert_eq!((img.size, dims), ([64, 32], Some([800, 400])));
        // stored at the spec bucket (normal = 128), with the original dimensions
        let uri = thumbnailer::file_uri(&p);
        let stamp = FileStamp::of(&std::fs::metadata(&p).unwrap());
        let (bytes, s) = cache.lookup(&uri, stamp, ThumbSize::Normal).unwrap();
        assert_eq!(s, ThumbSize::Normal);
        assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 128);
        assert_eq!(thumbnailer::thumb_image_dims(&bytes), Some([800, 400]));
        // a second request is served from the cache: replace the cached pixels to prove it
        let marker = image::RgbaImage::from_pixel(128, 64, image::Rgba([255, 0, 0, 255]));
        cache
            .store(
                &uri,
                stamp,
                None,
                ThumbSize::Normal,
                &marker,
                Some([800, 400]),
            )
            .unwrap();
        let Loaded::Image(img, dims) = load(
            &q,
            &Key {
                bucket: 128,
                ..key.clone()
            },
            None,
        ) else {
            panic!()
        };
        assert_eq!(
            (img.size, dims, img.pixels[0]),
            ([128, 64], Some([800, 400]), egui::Color32::RED)
        );
        // small images are not cached (the image is its own thumbnail)
        let small = d.join("small.png");
        image::RgbaImage::new(50, 50).save(&small).unwrap();
        assert!(matches!(
            load(
                &q,
                &Key {
                    path: small.clone(),
                    mtime: None,
                    bucket: 128
                },
                None,
            ),
            Loaded::Image(..)
        ));
        assert!(
            !cache
                .thumb_path(&thumbnailer::file_uri(&small), ThumbSize::Normal)
                .exists()
        );
        // files inside the cache are decoded but never cached
        let inside = cache.thumb_path(&uri, ThumbSize::Normal);
        assert!(matches!(
            load(
                &q,
                &Key {
                    path: inside.clone(),
                    mtime: None,
                    bucket: 64
                },
                None,
            ),
            Loaded::Image(..)
        ));
        assert!(
            !cache
                .thumb_path(&thumbnailer::file_uri(&inside), ThumbSize::Normal)
                .exists()
        );
        // no thumbnailer for plain text
        let txt = d.join("notes.txt");
        std::fs::write(&txt, "hi").unwrap();
        assert!(matches!(
            load(
                &q,
                &Key {
                    path: txt,
                    mtime: None,
                    bucket: 128
                },
                None,
            ),
            Loaded::Failed(_)
        ));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn folder_listing_picks_images_first() {
        let d = tmp_dir("folder");
        for n in [
            "b.png",
            "a.jpg",
            "z.txt",
            ".hidden.png",
            "c.gif",
            "d.webp",
            "e.png",
            "f.png",
            "g.png",
            "h.png",
            "i.png",
        ] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        std::fs::write(d.join("empty.png"), b"").unwrap();
        std::fs::create_dir(d.join("sub.png")).unwrap();
        let l = list_folder(&d).unwrap();
        assert_eq!(l.count, 12); // everything but .hidden.png
        let names: Vec<String> = l
            .items
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "a.jpg", "b.png", "c.gif", "d.webp", "e.png", "f.png", "g.png", "h.png"
            ]
        );
        assert!(list_folder(&d.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn refresh_retains_the_ready_thumbnail_texture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        image::RgbaImage::new(8, 8).save(&path).unwrap();
        let mtime = path.metadata().unwrap().modified().ok();
        let ctx = egui::Context::default();
        let mut assets = AssetCache::with_cache(ctx, 16, None);
        let start = Instant::now();
        let original = loop {
            assets.poll();
            if let Asset::Ready { tex, .. } = assets.thumbnail(&path, mtime, 64) {
                break tex.id();
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        };
        assets.retry_unfinished();
        let Asset::Ready { tex, .. } = assets.thumbnail(&path, mtime, 64) else {
            panic!("refresh dropped the thumbnail")
        };
        assert_eq!(tex.id(), original);
    }

    #[test]
    fn a_folder_preview_decodes_only_the_pictures_it_shows() {
        // How many of the eight pictures are damaged, and how many get requested for three cards.
        for (damaged, requested) in [(0, 3), (2, 5), (6, 8)] {
            let dir = tempfile::tempdir().unwrap();
            for i in 0..FOLDER_CANDIDATES {
                let path = dir.path().join(format!("{i}.png"));
                if i < damaged {
                    std::fs::write(path, "not a picture").unwrap();
                } else {
                    image::RgbaImage::from_pixel(40, 30, image::Rgba([9, 99, 199, 255]))
                        .save(path)
                        .unwrap();
                }
            }
            let mut assets = AssetCache::with_cache(egui::Context::default(), 64, None);
            let start = Instant::now();
            let thumbs = loop {
                assets.poll();
                if let FolderPreview::Ready { thumbs, .. } =
                    assets.folder_preview(dir.path(), None, 128)
                {
                    break thumbs;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "timed out");
                std::thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(thumbs.len(), MAX_CARDS.min(FOLDER_CANDIDATES - damaged));
            assert_eq!(assets.slots.len(), requested, "{damaged} damaged");
        }
    }

    /// End-to-end through the worker threads with a temporary cache:
    /// `FILESPACE_THUMB_DIR=/dir/with/media cargo test end_to_end -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn end_to_end_thumbnails_and_folder_preview() {
        let d = tmp_dir("e2e");
        let media = std::env::var("FILESPACE_THUMB_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                for i in 0..3 {
                    image::RgbaImage::from_pixel(640, 480, image::Rgba([60 * i, 120, 200, 255]))
                        .save(d.join(format!("img{i}.png")))
                        .unwrap();
                }
                d.clone()
            });
        let ctx = egui::Context::default();
        let cache = ThumbCache::new(d.join("thumbnails"), d.join("scratch"));
        let mut assets = AssetCache::with_cache(ctx.clone(), 256, Some(cache));
        let mtime = std::fs::metadata(&media).unwrap().modified().ok();
        let files: Vec<PathBuf> = std::fs::read_dir(&media)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        let t0 = Instant::now();
        let preview = loop {
            assets.poll();
            for f in &files {
                let m = std::fs::metadata(f).unwrap().modified().ok();
                let _ = assets.thumbnail(f, m, 256);
            }
            let p = assets.folder_preview(&media, mtime, 128);
            if let FolderPreview::Ready { .. } = p
                && !assets
                    .slots
                    .values()
                    .any(|s| matches!(s, Slot::Loading { .. }))
            {
                break p;
            }
            assert!(t0.elapsed() < Duration::from_secs(60), "timed out");
            std::thread::sleep(Duration::from_millis(20));
        };
        let FolderPreview::Ready { thumbs, count } = preview else {
            unreachable!()
        };
        println!(
            "folder {}: {count} items, {} preview thumbs in {:?}",
            media.display(),
            thumbs.len(),
            t0.elapsed()
        );
        for f in &files {
            let m = std::fs::metadata(f).unwrap().modified().ok();
            let r = match assets.thumbnail(f, m, 256) {
                Asset::Ready { size, .. } => format!("{}x{}", size[0], size[1]),
                Asset::Failed(e) => format!("failed: {e}"),
                Asset::None => "none".into(),
                Asset::Loading => "loading".into(),
            };
            println!("  {}: {r}", f.file_name().unwrap().to_string_lossy());
        }
        assert!(!thumbs.is_empty());
        println!("cache: {}", d.join("thumbnails").display());
    }

    #[test]
    fn memory_budget_waits_and_cancels() {
        let mem = Arc::new(MemBudget::new(100));
        let cancel = AtomicBool::new(false);
        let a = mem.acquire(80, &cancel).unwrap();
        // a single oversized reservation is admitted when nothing else is in flight
        assert_eq!(*mem.used.lock(), 80);
        let m2 = mem.clone();
        let h = std::thread::spawn(move || {
            let c = AtomicBool::new(false);
            let g = m2.acquire(50, &c).unwrap();
            assert_eq!(g.bytes, 50);
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!h.is_finished(), "must wait for budget");
        drop(a);
        h.join().unwrap();
        assert_eq!(*mem.used.lock(), 0);
        let _big = mem.acquire(90, &cancel).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(mem.acquire(50, &cancel).is_none());
        assert_eq!(decode_cost(100_000, 100_000, 0), Err(TOO_LARGE.into()));
        assert_eq!(decode_cost(16_384, 16_384, 0), Ok(1 << 30));
        assert!(decode_cost(16_385, 16_384, 0).is_err());
    }

    #[test]
    fn image_extensions() {
        assert!(AssetCache::is_image(Path::new("/a/b.PNG")));
        assert!(AssetCache::is_image(Path::new("x.jpeg")));
        assert!(!AssetCache::is_image(Path::new("x.txt")));
        assert!(!AssetCache::is_image(Path::new("png")));
    }
}
