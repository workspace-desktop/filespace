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
/// Largest decode accepted: RGBA8 size of the image (256 MP) and the decoder's native buffer.
const MAX_DECODE_BYTES: u64 = 1 << 30;
/// Longest side accepted by the decoders (also enforced via `image::Limits`).
const MAX_SIDE: u32 = 65_535;
/// Aggregate memory that all workers together may reserve for decodes in flight.
const INFLIGHT_BUDGET: u64 = 2 * MAX_DECODE_BYTES;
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
    mem: MemBudget,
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
        MemBudget { used: Mutex::new(0), cv: Condvar::new(), cap }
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
        Some(MemGuard { budget: self, bytes })
    }
}

impl Drop for MemGuard<'_> {
    fn drop(&mut self) {
        *self.budget.used.lock() -= self.bytes;
        self.budget.cv.notify_all();
    }
}

impl Queue {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

pub struct AssetCache {
    /// Native file/folder/symbolic icons from the desktop icon theme.
    pub icons: crate::ui::sysicons::SystemIcons,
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
            mem: MemBudget::new(INFLIGHT_BUDGET),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        for i in 0..WORKERS {
            let q = queue.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new().name(format!("cockpit-thumb-{i}")).spawn(move || worker(q, tx, ctx));
        }
        AssetCache {
            icons: crate::ui::sysicons::SystemIcons::new(ctx.clone(), "Adwaita"),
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
        self.icons.poll();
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
            match decode(&job.key.path, job.key.bucket, &q.mem, &q.shutdown) {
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
            if s.to_ascii_lowercase().contains("too large") { TOO_LARGE.into() } else { s }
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

/// Decode `path`, apply EXIF orientation, downscale so the longest side is at most `bucket`.
///
/// Decompression-bomb safe: only regular files are opened (never FIFOs/devices); the header
/// is read first and images whose RGBA size exceeds [`MAX_DECODE_BYTES`] (or any side exceeds
/// [`MAX_SIDE`]) fail with "Image too large" before pixels are allocated; `image::Limits` are
/// set on the decoder as well; and the estimated peak is reserved from the shared `mem` budget.
/// JPEG: the image crate's zune-jpeg wrapper exposes no scaled (DCT) decode, so JPEGs are
/// decoded at full size (within the limits above) and then resized.
fn decode(path: &Path, bucket: u32, mem: &MemBudget, cancel: &AtomicBool) -> Result<(egui::ColorImage, [u32; 2]), String> {
    use image::ImageDecoder;
    let file = crate::fs::launch::open_regular_file(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("File too large to preview".into());
    }
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file));
    if let Ok(f) = image::ImageFormat::from_path(path) {
        reader.set_format(f); // formats without magic bytes (TGA) rely on the extension
    }
    let mut reader = reader.with_guessed_format().map_err(|e| e.to_string())?;
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().map_err(image_err)?;
    let (w, h) = decoder.dimensions();
    let cost = decode_cost(w, h, decoder.total_bytes())?;
    let Some(_reserved) = mem.acquire(cost, cancel) else { return Err("Cancelled".into()) };
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(image_err)?;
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

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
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
        let d = std::env::temp_dir().join(format!("cockpit-assets-{name}-{}", std::process::id()));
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
            assert!(t.elapsed() < Duration::from_millis(500), "{name} took {:?}", t.elapsed());
            match r {
                Err(e) => assert_eq!(e, TOO_LARGE, "{name}"),
                Ok(_) => panic!("{name} decoded"),
            }
            assert_eq!(*mem.used.lock(), 0);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn decodes_normal_images_and_skips_fifos() {
        let d = tmp_dir("ok");
        let p = d.join("small.png");
        image::RgbaImage::from_pixel(300, 100, image::Rgba([10, 20, 30, 255])).save(&p).unwrap();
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
        let _ = std::fs::remove_dir_all(d);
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
