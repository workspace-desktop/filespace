//! Asset service (design doc 7.6): bounded cache of thumbnails and image previews, decoded on
//! background threads (image crate; EXIF orientation applied; decode sized to the request),
//! keyed by (path, mtime, size bucket). Stores loading/error state to avoid repeated failing work.
//!
//! Workers take the *newest* request first (LIFO) so the items currently on screen win, and
//! drop requests that were not re-requested within [`STALE_AFTER`] (scrolled out of view).

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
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
    Ready { tex: egui::TextureHandle, size: [usize; 2] },
    Failed(String),
}

/// Files larger than this are never decoded.
const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
/// Requests not repeated for this long are dropped by the workers.
const STALE_AFTER: Duration = Duration::from_secs(2);
const WORKERS: usize = 3;
const THUMB_BUCKETS: [u32; 4] = [64, 128, 256, 512];
const MAX_FAILED: usize = 4096;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Key {
    path: PathBuf,
    mtime: Option<SystemTime>,
    bucket: u32,
}

enum Slot {
    Loading { last_req: Arc<AtomicU64> },
    Ready { tex: egui::TextureHandle, size: [usize; 2], bytes: usize, last_used: u64 },
    Failed(String),
}

struct Job {
    key: Key,
    epoch: u64,
    last_req: Arc<AtomicU64>,
}

enum Done {
    Decoded { key: Key, epoch: u64, image: egui::ColorImage, dims: [u32; 2] },
    Failed { key: Key, epoch: u64, msg: String },
    Dropped { key: Key, epoch: u64 },
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    shutdown: AtomicBool,
    start: Instant,
}

impl Queue {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

pub struct AssetCache {
    ctx: egui::Context,
    slots: HashMap<Key, Slot>,
    dims: HashMap<PathBuf, [u32; 2]>,
    queue: Arc<Queue>,
    rx: Receiver<Done>,
    budget: usize,
    used: usize,
    tick: u64,
    epoch: u64,
    failed: usize,
}

impl Drop for AssetCache {
    fn drop(&mut self) {
        self.queue.shutdown.store(true, Ordering::Relaxed);
        self.queue.cv.notify_all();
    }
}

impl AssetCache {
    pub fn new(ctx: egui::Context, budget_mb: u32) -> AssetCache {
        let queue = Arc::new(Queue {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            start: Instant::now(),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        for i in 0..WORKERS {
            let q = queue.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new().name(format!("cockpit-thumb-{i}")).spawn(move || worker(q, tx, ctx));
        }
        AssetCache {
            ctx,
            slots: HashMap::new(),
            dims: HashMap::new(),
            queue,
            rx,
            budget: budget_mb.max(16) as usize * 1024 * 1024,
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

    fn lookup(&mut self, path: &Path, mtime: Option<SystemTime>, bucket: u32) -> Asset {
        if !Self::is_image(path) {
            return Asset::None;
        }
        let key = Key { path: path.to_path_buf(), mtime, bucket };
        let tick = self.tick;
        let now = self.queue.now_ms();
        match self.slots.get_mut(&key) {
            Some(Slot::Ready { tex, size, last_used, .. }) => {
                *last_used = tick;
                return Asset::Ready { tex: tex.clone(), size: *size };
            }
            Some(Slot::Failed(m)) => return Asset::Failed(m.clone()),
            Some(Slot::Loading { last_req }) => {
                last_req.store(now, Ordering::Relaxed);
            }
            None => {
                let last_req = Arc::new(AtomicU64::new(now));
                self.slots.insert(key.clone(), Slot::Loading { last_req: last_req.clone() });
                self.queue.jobs.lock().push(Job { key: key.clone(), epoch: self.epoch, last_req });
                self.queue.cv.notify_one();
            }
        }
        // While loading, show another resolution of the same image if we have one.
        for b in THUMB_BUCKETS.iter().copied().chain([1024, 2048, 4096]) {
            if b == bucket {
                continue;
            }
            let k = Key { path: key.path.clone(), mtime, bucket: b };
            if let Some(Slot::Ready { tex, size, last_used, .. }) = self.slots.get_mut(&k) {
                *last_used = tick;
                return Asset::Ready { tex: tex.clone(), size: *size };
            }
        }
        Asset::Loading
    }

    /// Thumbnail no larger than `max_px` on its longest side (bucketed: 64/128/256/512).
    pub fn thumbnail(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        let b = Self::bucket_for(max_px, 512);
        self.lookup(path, mtime, b)
    }

    #[allow(dead_code)]
    /// Full preview image for the Inspector, decoded to at most `max_px` (longest side).
    /// Also returns original pixel dimensions via `image_dims` once decoded.
    pub fn image(&mut self, path: &Path, mtime: Option<SystemTime>, max_px: u32) -> Asset {
        let b = Self::bucket_for(max_px, 4096);
        self.lookup(path, mtime, b)
    }

    #[allow(dead_code)]
    /// Original image dimensions, if the image was decoded.
    pub fn image_dims(&self, path: &Path) -> Option<[u32; 2]> {
        self.dims.get(path).copied()
    }

    /// Whether we can decode this file as an image (by extension).
    pub fn is_image(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else { return false };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png"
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
                Slot::Loading { .. } => {}
            }
            false
        });
        self.used = self.used.saturating_sub(freed);
        self.failed = self.failed.saturating_sub(failed);
        self.dims.remove(path);
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.dims.clear();
        self.used = 0;
        self.failed = 0;
        self.epoch += 1;
        self.queue.jobs.lock().clear();
    }

    pub fn set_budget(&mut self, mb: u32) {
        self.budget = mb.max(16) as usize * 1024 * 1024;
    }

    /// Integrate finished decodes (upload textures) and evict beyond budget. Once per frame.
    pub fn poll(&mut self) {
        self.tick += 1;
        while let Ok(done) = self.rx.try_recv() {
            match done {
                Done::Decoded { key, epoch, image, dims } => {
                    if epoch != self.epoch || !matches!(self.slots.get(&key), Some(Slot::Loading { .. })) {
                        continue;
                    }
                    let size = image.size;
                    let bytes = size[0] * size[1] * 4;
                    let name = format!("thumb:{}@{}", key.path.display(), key.bucket);
                    let tex = self.ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
                    self.dims.insert(key.path.clone(), dims);
                    self.used += bytes;
                    self.slots.insert(key, Slot::Ready { tex, size, bytes, last_used: self.tick });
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
                    if epoch == self.epoch && matches!(self.slots.get(&key), Some(Slot::Loading { .. })) {
                        self.slots.remove(&key);
                    }
                }
            }
        }
        self.evict();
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
                Slot::Ready { last_used, bytes, .. } => Some((*last_used, k.clone(), *bytes)),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(t, _, _)| *t);
        let keep_after = self.tick.saturating_sub(1);
        for (t, k, bytes) in ready {
            if self.used <= self.budget * 9 / 10 || t >= keep_after {
                break;
            }
            self.slots.remove(&k);
            self.used = self.used.saturating_sub(bytes);
        }
    }
}

fn worker(q: Arc<Queue>, tx: Sender<Done>, ctx: egui::Context) {
    loop {
        let job = {
            let mut jobs = q.jobs.lock();
            loop {
                if q.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(j) = jobs.pop() {
                    break j;
                }
                q.cv.wait(&mut jobs);
            }
        };
        let now = q.now_ms();
        let last = job.last_req.load(Ordering::Relaxed);
        let msg = if now.saturating_sub(last) > STALE_AFTER.as_millis() as u64 {
            Done::Dropped { key: job.key, epoch: job.epoch }
        } else {
            match decode(&job.key.path, job.key.bucket) {
                Ok((image, dims)) => Done::Decoded { key: job.key, epoch: job.epoch, image, dims },
                Err(msg) => Done::Failed { key: job.key, epoch: job.epoch, msg },
            }
        };
        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Decode `path`, apply EXIF orientation, downscale so the longest side is at most `bucket`.
fn decode(path: &Path, bucket: u32) -> Result<(egui::ColorImage, [u32; 2]), String> {
    use image::ImageDecoder;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("File too large to preview".into());
    }
    let reader = image::ImageReader::open(path).map_err(|e| e.to_string())?.with_guessed_format().map_err(|e| e.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    let dims = [img.width(), img.height()];
    if img.width().max(img.height()) > bucket {
        img = img.thumbnail(bucket, bucket);
    }
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok((egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), dims))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets() {
        assert_eq!(AssetCache::bucket_for(10, 512), 64);
        assert_eq!(AssetCache::bucket_for(65, 512), 128);
        assert_eq!(AssetCache::bucket_for(256, 512), 256);
        assert_eq!(AssetCache::bucket_for(5000, 512), 512);
        assert_eq!(AssetCache::bucket_for(1500, 4096), 2048);
    }

    #[test]
    fn image_extensions() {
        assert!(AssetCache::is_image(Path::new("/a/b.PNG")));
        assert!(AssetCache::is_image(Path::new("x.jpeg")));
        assert!(!AssetCache::is_image(Path::new("x.txt")));
        assert!(!AssetCache::is_image(Path::new("png")));
    }
}
