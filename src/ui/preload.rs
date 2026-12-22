//! Out-of-process content preloader, decoder, and bounded RAM cache (`cockpit-preload`).
//!
//! Image/SVG/Blender decoding, freedesktop external thumbnailers, embedded audio cover
//! extraction, and ffmpeg/tracker waveform & spectrogram rendering all run inside a single
//! dedicated `cockpit-preload` child process. Its bounded LRU cache holds preloaded content
//! up to the user's "Keep max content in RAM" setting, keeping transient decode buffers,
//! system font databases (for SVGs), and preloaded audio/image caches completely out of the
//! main `cockpit` process's RSS.

use crate::fs::thumbnailer::ThumbCache;
use crate::ui::assets::{self, HelperContext, HelperLoad};
use crate::ui::audio_visual::{self, AudioView};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// First argument that turns the `cockpit` binary into the `cockpit-preload` helper.
pub const HELPER_ARG: &str = "--cockpit-preload-helper";

const DECODE_WORKERS: usize = 2;
const EXTERNAL_WORKERS: usize = 2;
const AUDIO_WORKERS: usize = 2;
const MAX_QUEUED_JOBS: usize = 512;
const MAX_IPC_FRAME: usize = 128 * 1024 * 1024;

const TAG_REQ: u8 = 0;
const TAG_ASSET_OK: u8 = 1;
const TAG_ASSET_PREFETCHED: u8 = 2;
const TAG_ASSET_ERR: u8 = 3;
const TAG_FOLDER_OK: u8 = 4;
const TAG_FOLDER_ERR: u8 = 5;
const TAG_AUDIO_OK: u8 = 6;
const TAG_AUDIO_PREFETCHED: u8 = 7;
const TAG_AUDIO_ERR: u8 = 8;
const TAG_STATS: u8 = 9;

static HELPER_PID: AtomicU32 = AtomicU32::new(0);
static CACHED_BYTES: AtomicU64 = AtomicU64::new(0);
static SHARED: OnceLock<Arc<PreloadClient>> = OnceLock::new();

/// PID of the active `cockpit-preload` process, if running (for the Diagnostics overlay).
pub fn helper_pid() -> Option<u32> {
    let pid = HELPER_PID.load(Ordering::Relaxed);
    (pid != 0).then_some(pid)
}

/// Bytes of decoded/preloaded content currently held in `cockpit-preload`'s RAM cache.
pub fn cached_bytes() -> u64 {
    CACHED_BYTES.load(Ordering::Relaxed)
}

fn use_helper_process() -> bool {
    if std::env::var_os("COCKPIT_PRELOAD_IN_PROCESS").is_some() {
        return false;
    }
    if std::env::var_os("COCKPIT_PRELOAD_HELPER").is_some() {
        return true;
    }
    !cfg!(test)
}

/// Shared client connected to the `cockpit-preload` child process (`None` under unit tests
/// or when disabled via `COCKPIT_PRELOAD_IN_PROCESS`).
pub fn shared() -> Option<Arc<PreloadClient>> {
    if !use_helper_process() {
        return None;
    }
    Some(SHARED.get_or_init(|| PreloadClient::new(256)).clone())
}

// ---------------------------------------------------------------------- time encoding

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimeStamp {
    pub secs: i64,
    pub nanos: u32,
}

pub fn encode_time(t: Option<SystemTime>) -> Option<TimeStamp> {
    t.map(|t| match t.duration_since(UNIX_EPOCH) {
        Ok(d) => TimeStamp {
            secs: d.as_secs().min(i64::MAX as u64) as i64,
            nanos: d.subsec_nanos(),
        },
        Err(e) => {
            let d = e.duration();
            TimeStamp {
                secs: -(d.as_secs().min(i64::MAX as u64) as i64),
                nanos: d.subsec_nanos(),
            }
        }
    })
}

pub fn decode_time(t: Option<TimeStamp>) -> Option<SystemTime> {
    t.map(|ts| {
        if ts.secs >= 0 {
            UNIX_EPOCH + Duration::new(ts.secs as u64, ts.nanos)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::new(ts.secs.unsigned_abs(), ts.nanos))
                .unwrap_or(UNIX_EPOCH)
        }
    })
}

// ---------------------------------------------------------------------- lossless wire paths

/// Losslessly serialize `PathBuf` over JSON even when Unix filenames contain non-UTF-8 bytes.
pub(crate) mod wire_path {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::path::{Path, PathBuf};

    #[cfg(unix)]
    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().serialize(serializer)
    }

    #[cfg(unix)]
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }

    #[cfg(not(unix))]
    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        path.serialize(serializer)
    }

    #[cfg(not(unix))]
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        PathBuf::deserialize(deserializer)
    }
}

// ---------------------------------------------------------------------- wire protocol

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Request {
    SetBudget {
        mb: u32,
    },
    DecodeAsset {
        id: u64,
        #[serde(with = "wire_path")]
        path: PathBuf,
        mtime: Option<TimeStamp>,
        bucket: u32,
        cover: bool,
        prefetch_only: bool,
    },
    ListFolder {
        id: u64,
        #[serde(with = "wire_path")]
        dir: PathBuf,
        mtime: Option<TimeStamp>,
    },
    RenderAudio {
        id: u64,
        #[serde(with = "wire_path")]
        path: PathBuf,
        version: u64,
        mode: AudioView,
        window: Option<(f64, f64)>,
        width: usize,
        prefetch_only: bool,
    },
    Cancel {
        id: u64,
    },
    Invalidate {
        #[serde(with = "wire_path")]
        path: PathBuf,
    },
    ClearUnfinished,
}

#[derive(Debug, Serialize, Deserialize)]
struct AssetErrWire {
    id: u64,
    msg: String,
    dropped: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct FolderItemWire {
    #[serde(with = "wire_path")]
    path: PathBuf,
    mtime: Option<TimeStamp>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FolderOkWire {
    id: u64,
    count: usize,
    items: Vec<FolderItemWire>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FolderErrWire {
    id: u64,
    dropped: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct AudioErrWire {
    id: u64,
    msg: String,
    dropped: bool,
}

fn write_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    w.write_all(&[tag])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn read_frame(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_IPC_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "preload IPC frame exceeds limit",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((tag, payload)))
}

fn write_asset_ok(
    w: &mut impl Write,
    id: u64,
    width: u32,
    height: u32,
    dims: Option<[u32; 2]>,
    cached_bytes: u64,
    rgba: &[u8],
) -> std::io::Result<()> {
    let header_len = 8 + 4 + 4 + 1 + 4 + 4 + 8;
    let total = u32::try_from(header_len + rgba.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "image too large"))?;
    w.write_all(&[TAG_ASSET_OK])?;
    w.write_all(&total.to_le_bytes())?;
    w.write_all(&id.to_le_bytes())?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    match dims {
        Some([dw, dh]) => {
            w.write_all(&[1])?;
            w.write_all(&dw.to_le_bytes())?;
            w.write_all(&dh.to_le_bytes())?;
        }
        None => {
            w.write_all(&[0])?;
            w.write_all(&0u32.to_le_bytes())?;
            w.write_all(&0u32.to_le_bytes())?;
        }
    }
    w.write_all(&cached_bytes.to_le_bytes())?;
    w.write_all(rgba)?;
    w.flush()
}

fn write_asset_prefetched(
    w: &mut impl Write,
    id: u64,
    dims: Option<[u32; 2]>,
    cached_bytes: u64,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(25);
    buf.extend_from_slice(&id.to_le_bytes());
    match dims {
        Some([dw, dh]) => {
            buf.push(1);
            buf.extend_from_slice(&dw.to_le_bytes());
            buf.extend_from_slice(&dh.to_le_bytes());
        }
        None => {
            buf.push(0);
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
        }
    }
    buf.extend_from_slice(&cached_bytes.to_le_bytes());
    write_frame(w, TAG_ASSET_PREFETCHED, &buf)
}

fn write_audio_ok(
    w: &mut impl Write,
    id: u64,
    width: u32,
    height: u32,
    cached_bytes: u64,
    rgba: &[u8],
) -> std::io::Result<()> {
    let header_len = 8 + 4 + 4 + 8;
    let total = u32::try_from(header_len + rgba.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "audio too large"))?;
    w.write_all(&[TAG_AUDIO_OK])?;
    w.write_all(&total.to_le_bytes())?;
    w.write_all(&id.to_le_bytes())?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    w.write_all(&cached_bytes.to_le_bytes())?;
    w.write_all(rgba)?;
    w.flush()
}

fn write_audio_prefetched(w: &mut impl Write, id: u64, cached_bytes: u64) -> std::io::Result<()> {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&id.to_le_bytes());
    buf[8..16].copy_from_slice(&cached_bytes.to_le_bytes());
    write_frame(w, TAG_AUDIO_PREFETCHED, &buf)
}

fn write_stats(w: &mut impl Write, cached_bytes: u64) -> std::io::Result<()> {
    write_frame(w, TAG_STATS, &cached_bytes.to_le_bytes())
}

// ---------------------------------------------------------------------- public reply types

pub enum AssetReply {
    Decoded {
        image: egui::ColorImage,
        dims: Option<[u32; 2]>,
    },
    Prefetched,
    Failed(String),
    Dropped,
}

pub struct AudioRenderRequest {
    pub path: PathBuf,
    pub version: u64,
    pub mode: AudioView,
    pub window: Option<(f64, f64)>,
    pub width: usize,
    pub prefetch_only: bool,
}

pub enum FolderListReply {
    Ok {
        count: usize,
        items: Vec<(PathBuf, Option<SystemTime>)>,
    },
    Failed,
    Dropped,
}

pub enum AudioReply {
    Rendered(Vec<u8>),
    Prefetched,
    Failed(String),
    Dropped,
}

enum PendingCallback {
    Asset(Box<dyn FnOnce(AssetReply) + Send>),
    Folder(Box<dyn FnOnce(FolderListReply) + Send>),
    Audio(Box<dyn FnOnce(AudioReply) + Send>),
}

impl PendingCallback {
    fn fail_disconnected(self) {
        match self {
            Self::Asset(cb) => cb(AssetReply::Dropped),
            Self::Folder(cb) => cb(FolderListReply::Dropped),
            Self::Audio(cb) => cb(AudioReply::Dropped),
        }
    }
}

// ---------------------------------------------------------------------- parent client

pub struct PreloadClient {
    next_id: AtomicU64,
    budget_mb: AtomicU32,
    pending: Arc<Mutex<HashMap<u64, PendingCallback>>>,
    tx: crossbeam_channel::Sender<Request>,
}

impl PreloadClient {
    fn new(initial_budget_mb: u32) -> Arc<Self> {
        let (tx, rx) = crossbeam_channel::unbounded::<Request>();
        let pending: Arc<Mutex<HashMap<u64, PendingCallback>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let budget_mb = Arc::new(AtomicU32::new(initial_budget_mb.clamp(16, 4096)));
        let pending_sup = pending.clone();
        let budget_sup = budget_mb.clone();
        let _ = std::thread::Builder::new()
            .name("cockpit-preload-link".into())
            .spawn(move || supervisor_loop(rx, pending_sup, budget_sup));
        let client = Arc::new(Self {
            next_id: AtomicU64::new(1),
            budget_mb: AtomicU32::new(initial_budget_mb.clamp(16, 4096)),
            pending,
            tx,
        });
        client.set_budget(initial_budget_mb);
        client
    }

    pub fn set_budget(&self, mb: u32) {
        let mb = mb.clamp(16, 4096);
        self.budget_mb.store(mb, Ordering::Relaxed);
        let _ = self.tx.send(Request::SetBudget { mb });
    }

    pub fn decode_asset(
        &self,
        path: PathBuf,
        mtime: Option<SystemTime>,
        bucket: u32,
        cover: bool,
        prefetch_only: bool,
        on_done: impl FnOnce(AssetReply) + Send + 'static,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .insert(id, PendingCallback::Asset(Box::new(on_done)));
        let _ = self.tx.send(Request::DecodeAsset {
            id,
            path,
            mtime: encode_time(mtime),
            bucket,
            cover,
            prefetch_only,
        });
        id
    }

    pub fn list_folder(
        &self,
        dir: PathBuf,
        mtime: Option<SystemTime>,
        on_done: impl FnOnce(FolderListReply) + Send + 'static,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .insert(id, PendingCallback::Folder(Box::new(on_done)));
        let _ = self.tx.send(Request::ListFolder {
            id,
            dir,
            mtime: encode_time(mtime),
        });
        id
    }

    pub fn render_audio(
        &self,
        req: AudioRenderRequest,
        on_done: impl FnOnce(AudioReply) + Send + 'static,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .insert(id, PendingCallback::Audio(Box::new(on_done)));
        let _ = self.tx.send(Request::RenderAudio {
            id,
            path: req.path,
            version: req.version,
            mode: req.mode,
            window: req.window,
            width: req.width,
            prefetch_only: req.prefetch_only,
        });
        id
    }

    pub fn cancel(&self, id: u64) {
        self.pending.lock().remove(&id);
        let _ = self.tx.send(Request::Cancel { id });
    }

    pub fn invalidate(&self, path: &Path) {
        let _ = self.tx.send(Request::Invalidate {
            path: path.to_path_buf(),
        });
    }

    pub fn clear_unfinished(&self) {
        let _ = self.tx.send(Request::ClearUnfinished);
    }
}

fn spawn_helper() -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    let parent_pid = unsafe { libc::getpid() };
    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg0("cockpit-preload")
        .arg(HELPER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("MALLOC_ARENA_MAX", "2");
    // SAFETY: only async-signal-safe syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            libc::setpriority(libc::PRIO_PROCESS, 0, 5);
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            // Its tools are told to read files only; this holds if one does not.
            let _ = crate::fs::web::block_network();
            Ok(())
        });
    }
    cmd.spawn()
}

fn supervisor_loop(
    rx: crossbeam_channel::Receiver<Request>,
    pending: Arc<Mutex<HashMap<u64, PendingCallback>>>,
    budget_mb: Arc<AtomicU32>,
) {
    let mut queued_first: Option<Request> = None;
    loop {
        let first = match queued_first.take() {
            Some(r) => r,
            None => match rx.recv() {
                Ok(r) => r,
                Err(_) => return,
            },
        };
        if let Request::SetBudget { mb } = &first {
            budget_mb.store(*mb, Ordering::Relaxed);
        }
        let Ok(mut child) = spawn_helper() else {
            // Drop pending work cleanly if spawning fails temporarily.
            let stale: Vec<_> = pending.lock().drain().collect();
            for (_, cb) in stale {
                cb.fail_disconnected();
            }
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let pid = child.id();
        HELPER_PID.store(pid, Ordering::Relaxed);

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            HELPER_PID.store(0, Ordering::Relaxed);
            continue;
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            HELPER_PID.store(0, Ordering::Relaxed);
            continue;
        };

        let dead = Arc::new(AtomicBool::new(false));
        let dead_reader = dead.clone();
        let pending_reader = pending.clone();
        let reader_handle = std::thread::Builder::new()
            .name("cockpit-preload-rx".into())
            .spawn(move || {
                let mut reader = BufReader::with_capacity(64 * 1024, stdout);
                while let Ok(Some((tag, payload))) = read_frame(&mut reader) {
                    dispatch_reply(tag, &payload, &pending_reader);
                }
                dead_reader.store(true, Ordering::Release);
            });

        let mut writer = BufWriter::with_capacity(32 * 1024, stdin);
        let init_budget = Request::SetBudget {
            mb: budget_mb.load(Ordering::Relaxed),
        };
        let mut alive = send_request(&mut writer, &init_budget).is_ok()
            && send_request(&mut writer, &first).is_ok();

        while alive && !dead.load(Ordering::Acquire) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(req) => {
                    if let Request::SetBudget { mb } = &req {
                        budget_mb.store(*mb, Ordering::Relaxed);
                    }
                    if send_request(&mut writer, &req).is_err() {
                        queued_first = Some(req);
                        alive = false;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    drop(writer);
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Ok(h) = reader_handle {
                        let _ = h.join();
                    }
                    HELPER_PID.store(0, Ordering::Relaxed);
                    CACHED_BYTES.store(0, Ordering::Relaxed);
                    return;
                }
            }
        }

        drop(writer);
        let _ = child.kill();
        let _ = child.wait();
        if let Ok(h) = reader_handle {
            let _ = h.join();
        }
        HELPER_PID.store(0, Ordering::Relaxed);
        CACHED_BYTES.store(0, Ordering::Relaxed);

        let stale: Vec<_> = pending.lock().drain().collect();
        for (_, cb) in stale {
            cb.fail_disconnected();
        }
    }
}

fn send_request(w: &mut impl Write, req: &Request) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(req).map_err(std::io::Error::other)?;
    write_frame(w, TAG_REQ, &bytes)
}

fn dispatch_reply(tag: u8, payload: &[u8], pending: &Mutex<HashMap<u64, PendingCallback>>) {
    match tag {
        TAG_ASSET_OK => {
            if payload.len() < 33 {
                return;
            }
            let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let width = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
            let height = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
            let dims = if payload[16] != 0 {
                Some([
                    u32::from_le_bytes(payload[17..21].try_into().unwrap()),
                    u32::from_le_bytes(payload[21..25].try_into().unwrap()),
                ])
            } else {
                None
            };
            let cached = u64::from_le_bytes(payload[25..33].try_into().unwrap());
            CACHED_BYTES.store(cached, Ordering::Relaxed);
            let rgba = &payload[33..];
            if width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
                return;
            }
            let image = egui::ColorImage::from_rgba_unmultiplied([width, height], rgba);
            if let Some(PendingCallback::Asset(cb)) = pending.lock().remove(&id) {
                cb(AssetReply::Decoded { image, dims });
            }
        }
        TAG_ASSET_PREFETCHED => {
            if payload.len() < 25 {
                return;
            }
            let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let cached = u64::from_le_bytes(payload[17..25].try_into().unwrap());
            CACHED_BYTES.store(cached, Ordering::Relaxed);
            if let Some(PendingCallback::Asset(cb)) = pending.lock().remove(&id) {
                cb(AssetReply::Prefetched);
            }
        }
        TAG_ASSET_ERR => {
            if let Ok(err) = serde_json::from_slice::<AssetErrWire>(payload)
                && let Some(PendingCallback::Asset(cb)) = pending.lock().remove(&err.id)
            {
                if err.dropped {
                    cb(AssetReply::Dropped);
                } else {
                    cb(AssetReply::Failed(err.msg));
                }
            }
        }
        TAG_FOLDER_OK => {
            if let Ok(ok) = serde_json::from_slice::<FolderOkWire>(payload)
                && let Some(PendingCallback::Folder(cb)) = pending.lock().remove(&ok.id)
            {
                let items = ok
                    .items
                    .into_iter()
                    .map(|item| (item.path, decode_time(item.mtime)))
                    .collect();
                cb(FolderListReply::Ok {
                    count: ok.count,
                    items,
                });
            }
        }
        TAG_FOLDER_ERR => {
            if let Ok(err) = serde_json::from_slice::<FolderErrWire>(payload)
                && let Some(PendingCallback::Folder(cb)) = pending.lock().remove(&err.id)
            {
                if err.dropped {
                    cb(FolderListReply::Dropped);
                } else {
                    cb(FolderListReply::Failed);
                }
            }
        }
        TAG_AUDIO_OK => {
            if payload.len() < 24 {
                return;
            }
            let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let width = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
            let height = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
            let cached = u64::from_le_bytes(payload[16..24].try_into().unwrap());
            CACHED_BYTES.store(cached, Ordering::Relaxed);
            let rgba = &payload[24..];
            if width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
                return;
            }
            if let Some(PendingCallback::Audio(cb)) = pending.lock().remove(&id) {
                cb(AudioReply::Rendered(rgba.to_vec()));
            }
        }
        TAG_AUDIO_PREFETCHED => {
            if payload.len() < 16 {
                return;
            }
            let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let cached = u64::from_le_bytes(payload[8..16].try_into().unwrap());
            CACHED_BYTES.store(cached, Ordering::Relaxed);
            if let Some(PendingCallback::Audio(cb)) = pending.lock().remove(&id) {
                cb(AudioReply::Prefetched);
            }
        }
        TAG_AUDIO_ERR => {
            if let Ok(err) = serde_json::from_slice::<AudioErrWire>(payload)
                && let Some(PendingCallback::Audio(cb)) = pending.lock().remove(&err.id)
            {
                if err.dropped {
                    cb(AudioReply::Dropped);
                } else {
                    cb(AudioReply::Failed(err.msg));
                }
            }
        }
        TAG_STATS if payload.len() >= 8 => {
            let cached = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            CACHED_BYTES.store(cached, Ordering::Relaxed);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------- helper-side cache

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct AssetKey {
    path: PathBuf,
    mtime: Option<TimeStamp>,
    bucket: u32,
    cover: bool,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct AudioKey {
    path: PathBuf,
    version: u64,
    mode: AudioView,
    width: usize,
}

#[derive(Clone)]
struct CachedAsset {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
    dims: Option<[u32; 2]>,
    bytes: usize,
    last_used: u64,
}

#[derive(Clone)]
struct CachedAudio {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
    bytes: usize,
    last_used: u64,
}

#[derive(Clone)]
enum CacheEntryKey {
    Asset(AssetKey),
    Audio(AudioKey),
}

struct ContentCache {
    assets: HashMap<AssetKey, CachedAsset>,
    audio: HashMap<AudioKey, CachedAudio>,
    budget_bytes: usize,
    used_bytes: usize,
    tick: u64,
}

impl ContentCache {
    fn new(budget_mb: u32) -> Self {
        Self {
            assets: HashMap::new(),
            audio: HashMap::new(),
            budget_bytes: budget_mb.clamp(16, 4096) as usize * 1024 * 1024,
            used_bytes: 0,
            tick: 0,
        }
    }

    fn set_budget_mb(&mut self, mb: u32) -> bool {
        self.budget_bytes = mb.clamp(16, 4096) as usize * 1024 * 1024;
        self.evict_to(self.budget_bytes)
    }

    fn get_asset(&mut self, key: &AssetKey) -> Option<CachedAsset> {
        self.tick += 1;
        let entry = self.assets.get_mut(key)?;
        entry.last_used = self.tick;
        Some(entry.clone())
    }

    fn insert_asset(
        &mut self,
        key: AssetKey,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
        dims: Option<[u32; 2]>,
    ) -> bool {
        let bytes = rgba.len();
        if bytes > self.budget_bytes {
            return false;
        }
        self.tick += 1;
        if let Some(old) = self.assets.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        self.used_bytes += bytes;
        self.assets.insert(
            key,
            CachedAsset {
                width,
                height,
                rgba,
                dims,
                bytes,
                last_used: self.tick,
            },
        );
        if self.used_bytes > self.budget_bytes {
            self.evict_to(self.budget_bytes * 9 / 10)
        } else {
            false
        }
    }

    fn get_audio(&mut self, key: &AudioKey) -> Option<CachedAudio> {
        self.tick += 1;
        let entry = self.audio.get_mut(key)?;
        entry.last_used = self.tick;
        Some(entry.clone())
    }

    fn insert_audio(&mut self, key: AudioKey, width: u32, height: u32, rgba: Arc<[u8]>) -> bool {
        let bytes = rgba.len();
        if bytes > self.budget_bytes {
            return false;
        }
        self.tick += 1;
        if let Some(old) = self.audio.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        self.used_bytes += bytes;
        self.audio.insert(
            key,
            CachedAudio {
                width,
                height,
                rgba,
                bytes,
                last_used: self.tick,
            },
        );
        if self.used_bytes > self.budget_bytes {
            self.evict_to(self.budget_bytes * 9 / 10)
        } else {
            false
        }
    }

    fn invalidate(&mut self, path: &Path) -> bool {
        let mut freed = 0usize;
        self.assets.retain(|k, v| {
            if k.path == path {
                freed += v.bytes;
                false
            } else {
                true
            }
        });
        self.audio.retain(|k, v| {
            if k.path == path {
                freed += v.bytes;
                false
            } else {
                true
            }
        });
        self.used_bytes = self.used_bytes.saturating_sub(freed);
        freed > 0
    }

    fn evict_to(&mut self, target: usize) -> bool {
        if self.used_bytes <= target {
            return false;
        }
        let mut items: Vec<(u64, CacheEntryKey, usize)> = self
            .assets
            .iter()
            .map(|(k, v)| (v.last_used, CacheEntryKey::Asset(k.clone()), v.bytes))
            .chain(
                self.audio
                    .iter()
                    .map(|(k, v)| (v.last_used, CacheEntryKey::Audio(k.clone()), v.bytes)),
            )
            .collect();
        items.sort_by_key(|(t, _, _)| *t);
        let mut evicted = false;
        for (_, key, bytes) in items {
            if self.used_bytes <= target {
                break;
            }
            match key {
                CacheEntryKey::Asset(k) => {
                    self.assets.remove(&k);
                }
                CacheEntryKey::Audio(k) => {
                    self.audio.remove(&k);
                }
            }
            self.used_bytes = self.used_bytes.saturating_sub(bytes);
            evicted = true;
        }
        evicted
    }
}

// ---------------------------------------------------------------------- helper process

enum DecodeJob {
    Asset {
        id: u64,
        key: AssetKey,
        prefetch_only: bool,
        cancel: Arc<AtomicBool>,
    },
    Folder {
        id: u64,
        dir: PathBuf,
        cancel: Arc<AtomicBool>,
    },
}

impl DecodeJob {
    fn is_prefetch(&self) -> bool {
        matches!(
            self,
            Self::Asset {
                prefetch_only: true,
                ..
            }
        )
    }

    fn id(&self) -> u64 {
        match self {
            Self::Asset { id, .. } | Self::Folder { id, .. } => *id,
        }
    }
}

struct AudioJob {
    id: u64,
    key: AudioKey,
    window: Option<(f64, f64)>,
    prefetch_only: bool,
    cancel: Arc<AtomicBool>,
}

struct Queues<T> {
    fg: VecDeque<T>,
    bg: VecDeque<T>,
}

struct PriorityQueue<T> {
    queues: Mutex<Queues<T>>,
    cv: Condvar,
    shutdown: AtomicBool,
}

impl<T> PriorityQueue<T> {
    fn new() -> Self {
        Self {
            queues: Mutex::new(Queues {
                fg: VecDeque::new(),
                bg: VecDeque::new(),
            }),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
        }
    }

    fn push(&self, item: T, background: bool) -> Option<T> {
        let mut queues = self.queues.lock();
        let q = if background {
            &mut queues.bg
        } else {
            &mut queues.fg
        };
        let dropped = (q.len() >= MAX_QUEUED_JOBS)
            .then(|| q.pop_front())
            .flatten();
        q.push_back(item);
        drop(queues);
        self.cv.notify_one();
        dropped
    }

    fn pop(&self) -> Option<T> {
        let mut queues = self.queues.lock();
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return None;
            }
            // Foreground LIFO so the newest visible item wins immediately.
            if let Some(item) = queues.fg.pop_back() {
                return Some(item);
            }
            if let Some(item) = queues.bg.pop_front() {
                return Some(item);
            }
            self.cv.wait(&mut queues);
        }
    }

    fn clear(&self) -> Vec<T> {
        let mut queues = self.queues.lock();
        let mut out = Vec::with_capacity(queues.fg.len() + queues.bg.len());
        out.extend(queues.fg.drain(..));
        out.extend(queues.bg.drain(..));
        out
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }
}

struct HelperState {
    cache: Mutex<ContentCache>,
    ctx: HelperContext,
    decode_q: PriorityQueue<DecodeJob>,
    ext_q: PriorityQueue<DecodeJob>,
    audio_q: PriorityQueue<AudioJob>,
    cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    out: Mutex<BufWriter<std::fs::File>>,
}

impl HelperState {
    fn register_cancel(&self, id: u64) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancels.lock().insert(id, flag.clone());
        flag
    }

    fn finish_cancel(&self, id: u64) {
        self.cancels.lock().remove(&id);
    }

    fn cancel_id(&self, id: u64) {
        if let Some(flag) = self.cancels.lock().remove(&id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn send_asset_err(&self, id: u64, msg: String, dropped: bool) {
        if let Ok(bytes) = serde_json::to_vec(&AssetErrWire { id, msg, dropped }) {
            let mut out = self.out.lock();
            let _ = write_frame(&mut *out, TAG_ASSET_ERR, &bytes);
        }
    }

    fn send_folder_err(&self, id: u64, dropped: bool) {
        if let Ok(bytes) = serde_json::to_vec(&FolderErrWire { id, dropped }) {
            let mut out = self.out.lock();
            let _ = write_frame(&mut *out, TAG_FOLDER_ERR, &bytes);
        }
    }

    fn send_audio_err(&self, id: u64, msg: String, dropped: bool) {
        if let Ok(bytes) = serde_json::to_vec(&AudioErrWire { id, msg, dropped }) {
            let mut out = self.out.lock();
            let _ = write_frame(&mut *out, TAG_AUDIO_ERR, &bytes);
        }
    }

    fn reply_dropped_decode(&self, job: DecodeJob) {
        self.finish_cancel(job.id());
        match job {
            DecodeJob::Asset { id, .. } => self.send_asset_err(id, String::new(), true),
            DecodeJob::Folder { id, .. } => self.send_folder_err(id, true),
        }
    }
}

/// Entry point of the `cockpit-preload` child process.
pub fn helper_main() -> i32 {
    use std::os::fd::FromRawFd;
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"cockpit-preload".as_ptr(), 0, 0, 0);
    }
    // Move our binary IPC writer off fd 1 and redirect stdout to /dev/null so stray writes
    // from external thumbnailers, ffmpeg, or C libraries can never corrupt the IPC stream.
    let ipc_fd = unsafe { libc::dup(1) };
    if ipc_fd < 0 {
        return 1;
    }
    unsafe {
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
        if devnull >= 0 {
            libc::dup2(devnull, 1);
            libc::close(devnull);
        }
    }
    let ipc_file = unsafe { std::fs::File::from_raw_fd(ipc_fd) };
    let state = Arc::new(HelperState {
        cache: Mutex::new(ContentCache::new(256)),
        ctx: HelperContext::new(ThumbCache::user()),
        decode_q: PriorityQueue::new(),
        ext_q: PriorityQueue::new(),
        audio_q: PriorityQueue::new(),
        cancels: Mutex::new(HashMap::new()),
        out: Mutex::new(BufWriter::with_capacity(64 * 1024, ipc_file)),
    });

    // Warm thumbnailer registry off the dispatch loop.
    std::thread::spawn(|| {
        crate::fs::thumbnailer::registry();
    });

    for i in 0..DECODE_WORKERS {
        let st = state.clone();
        let _ = std::thread::Builder::new()
            .name(format!("preload-dec-{i}"))
            .spawn(move || decode_worker(st));
    }
    for i in 0..EXTERNAL_WORKERS {
        let st = state.clone();
        let _ = std::thread::Builder::new()
            .name(format!("preload-ext-{i}"))
            .spawn(move || external_worker(st));
    }
    for i in 0..AUDIO_WORKERS {
        let st = state.clone();
        let _ = std::thread::Builder::new()
            .name(format!("preload-aud-{i}"))
            .spawn(move || audio_worker(st));
    }

    let mut stdin = BufReader::with_capacity(32 * 1024, std::io::stdin());
    while let Ok(Some((_, payload))) = read_frame(&mut stdin) {
        let Ok(req) = serde_json::from_slice::<Request>(&payload) else {
            continue;
        };
        match req {
            Request::SetBudget { mb } => {
                let (evicted, used) = {
                    let mut cache = state.cache.lock();
                    let evicted = cache.set_budget_mb(mb);
                    (evicted, cache.used_bytes as u64)
                };
                if evicted {
                    crate::ui::trim_heap();
                }
                let mut out = state.out.lock();
                let _ = write_stats(&mut *out, used);
            }
            Request::DecodeAsset {
                id,
                path,
                mtime,
                bucket,
                cover,
                prefetch_only,
            } => {
                let key = AssetKey {
                    path,
                    mtime,
                    bucket,
                    cover,
                };
                let hit = {
                    let mut cache = state.cache.lock();
                    cache.get_asset(&key).map(|c| (c, cache.used_bytes as u64))
                };
                if let Some((cached, used)) = hit {
                    let mut out = state.out.lock();
                    if prefetch_only {
                        let _ = write_asset_prefetched(&mut *out, id, cached.dims, used);
                    } else {
                        let _ = write_asset_ok(
                            &mut *out,
                            id,
                            cached.width,
                            cached.height,
                            cached.dims,
                            used,
                            &cached.rgba,
                        );
                    }
                    continue;
                }
                let cancel = state.register_cancel(id);
                let job = DecodeJob::Asset {
                    id,
                    key,
                    prefetch_only,
                    cancel,
                };
                if let Some(dropped) = state.decode_q.push(job, prefetch_only) {
                    state.reply_dropped_decode(dropped);
                }
            }
            Request::ListFolder { id, dir, .. } => {
                let cancel = state.register_cancel(id);
                let job = DecodeJob::Folder { id, dir, cancel };
                if let Some(dropped) = state.decode_q.push(job, false) {
                    state.reply_dropped_decode(dropped);
                }
            }
            Request::RenderAudio {
                id,
                path,
                version,
                mode,
                window,
                width,
                prefetch_only,
            } => {
                let key = AudioKey {
                    path,
                    version,
                    mode,
                    width,
                };
                if window.is_none() {
                    let hit = {
                        let mut cache = state.cache.lock();
                        cache.get_audio(&key).map(|c| (c, cache.used_bytes as u64))
                    };
                    if let Some((cached, used)) = hit {
                        let mut out = state.out.lock();
                        if prefetch_only {
                            let _ = write_audio_prefetched(&mut *out, id, used);
                        } else {
                            let _ = write_audio_ok(
                                &mut *out,
                                id,
                                cached.width,
                                cached.height,
                                used,
                                &cached.rgba,
                            );
                        }
                        continue;
                    }
                }
                let cancel = state.register_cancel(id);
                let job = AudioJob {
                    id,
                    key,
                    window,
                    prefetch_only,
                    cancel,
                };
                if let Some(dropped) = state.audio_q.push(job, prefetch_only) {
                    state.finish_cancel(dropped.id);
                    state.send_audio_err(dropped.id, String::new(), true);
                }
            }
            Request::Cancel { id } => {
                state.cancel_id(id);
            }
            Request::Invalidate { path } => {
                let (freed, used) = {
                    let mut cache = state.cache.lock();
                    let freed = cache.invalidate(&path);
                    (freed, cache.used_bytes as u64)
                };
                if freed {
                    crate::ui::trim_heap();
                }
                let mut out = state.out.lock();
                let _ = write_stats(&mut *out, used);
            }
            Request::ClearUnfinished => {
                for job in state.decode_q.clear() {
                    state.reply_dropped_decode(job);
                }
                for job in state.ext_q.clear() {
                    state.reply_dropped_decode(job);
                }
                for job in state.audio_q.clear() {
                    state.finish_cancel(job.id);
                    state.send_audio_err(job.id, String::new(), true);
                }
                for flag in state.cancels.lock().values() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    state.ctx.shutdown();
    state.decode_q.shutdown();
    state.ext_q.shutdown();
    state.audio_q.shutdown();
    0
}

fn finish_decoded_asset(
    state: &HelperState,
    id: u64,
    key: AssetKey,
    prefetch_only: bool,
    decoded: assets::DecodedRgba,
) {
    let rgba: Arc<[u8]> = Arc::from(decoded.rgba);
    let (evicted, used) = {
        let mut cache = state.cache.lock();
        let evicted = cache.insert_asset(
            key,
            decoded.width,
            decoded.height,
            rgba.clone(),
            decoded.dims,
        );
        (evicted, cache.used_bytes as u64)
    };
    {
        let mut out = state.out.lock();
        if prefetch_only {
            let _ = write_asset_prefetched(&mut *out, id, decoded.dims, used);
        } else {
            let _ = write_asset_ok(
                &mut *out,
                id,
                decoded.width,
                decoded.height,
                decoded.dims,
                used,
                &rgba,
            );
        }
    }
    if evicted {
        crate::ui::trim_heap();
    }
}

fn decode_worker(state: Arc<HelperState>) {
    while let Some(job) = state.decode_q.pop() {
        match job {
            DecodeJob::Folder { id, dir, cancel } => {
                if cancel.load(Ordering::Relaxed) {
                    state.finish_cancel(id);
                    state.send_folder_err(id, true);
                    continue;
                }
                let res = assets::helper_list_folder(&dir);
                state.finish_cancel(id);
                if cancel.load(Ordering::Relaxed) {
                    state.send_folder_err(id, true);
                    continue;
                }
                match res {
                    Ok((count, items)) => {
                        let wire = FolderOkWire {
                            id,
                            count,
                            items: items
                                .into_iter()
                                .map(|(path, t)| FolderItemWire {
                                    path,
                                    mtime: encode_time(t),
                                })
                                .collect(),
                        };
                        if let Ok(bytes) = serde_json::to_vec(&wire) {
                            let mut out = state.out.lock();
                            let _ = write_frame(&mut *out, TAG_FOLDER_OK, &bytes);
                        }
                    }
                    Err(_) => state.send_folder_err(id, false),
                }
            }
            DecodeJob::Asset {
                id,
                key,
                prefetch_only,
                cancel,
            } => {
                if cancel.load(Ordering::Relaxed) {
                    state.finish_cancel(id);
                    state.send_asset_err(id, String::new(), true);
                    continue;
                }
                match state.ctx.load(&key.path, key.bucket, key.cover, &cancel) {
                    HelperLoad::Ready(decoded) => {
                        state.finish_cancel(id);
                        finish_decoded_asset(&state, id, key, prefetch_only, decoded);
                    }
                    HelperLoad::Failed(msg) => {
                        state.finish_cancel(id);
                        if cancel.load(Ordering::Relaxed) {
                            state.send_asset_err(id, String::new(), true);
                        } else {
                            state.send_asset_err(id, msg, false);
                        }
                    }
                    HelperLoad::NeedsExternal => {
                        let job = DecodeJob::Asset {
                            id,
                            key,
                            prefetch_only,
                            cancel,
                        };
                        let bg = job.is_prefetch();
                        if let Some(dropped) = state.ext_q.push(job, bg) {
                            state.reply_dropped_decode(dropped);
                        }
                    }
                }
            }
        }
    }
}

fn external_worker(state: Arc<HelperState>) {
    while let Some(job) = state.ext_q.pop() {
        let DecodeJob::Asset {
            id,
            key,
            prefetch_only,
            cancel,
        } = job
        else {
            continue;
        };
        if cancel.load(Ordering::Relaxed) {
            state.finish_cancel(id);
            state.send_asset_err(id, String::new(), true);
            continue;
        }
        let res = state
            .ctx
            .load_external(&key.path, key.bucket, key.cover, &cancel);
        state.finish_cancel(id);
        match res {
            Ok(decoded) => finish_decoded_asset(&state, id, key, prefetch_only, decoded),
            Err(msg) => {
                if cancel.load(Ordering::Relaxed) {
                    state.send_asset_err(id, String::new(), true);
                } else {
                    state.send_asset_err(id, msg, false);
                }
            }
        }
    }
}

fn audio_worker(state: Arc<HelperState>) {
    while let Some(job) = state.audio_q.pop() {
        if job.cancel.load(Ordering::Relaxed) {
            state.finish_cancel(job.id);
            state.send_audio_err(job.id, String::new(), true);
            continue;
        }
        let res = audio_visual::render_rgba(
            &job.key.path,
            job.key.mode,
            job.window,
            job.key.width,
            &job.cancel,
        );
        state.finish_cancel(job.id);
        if job.cancel.load(Ordering::Relaxed) {
            state.send_audio_err(job.id, String::new(), true);
            continue;
        }
        match res {
            Ok(rgba) => {
                let width = job.key.width as u32;
                let height = audio_visual::VISUAL_H as u32;
                let rgba: Arc<[u8]> = Arc::from(rgba);
                let (evicted, used) = if job.window.is_none() {
                    let mut cache = state.cache.lock();
                    let evicted = cache.insert_audio(job.key, width, height, rgba.clone());
                    (evicted, cache.used_bytes as u64)
                } else {
                    (false, state.cache.lock().used_bytes as u64)
                };
                {
                    let mut out = state.out.lock();
                    if job.prefetch_only {
                        let _ = write_audio_prefetched(&mut *out, job.id, used);
                    } else {
                        let _ = write_audio_ok(&mut *out, job.id, width, height, used, &rgba);
                    }
                }
                if evicted {
                    crate::ui::trim_heap();
                }
            }
            Err(msg) => state.send_audio_err(job.id, msg, false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_cache_respects_budget_and_evicts_lru() {
        let mut cache = ContentCache::new(16);
        // Shrink internal budget to 100 bytes directly to exercise LRU behavior precisely.
        cache.budget_bytes = 100;
        let a = AssetKey {
            path: "a.png".into(),
            mtime: None,
            bucket: 64,
            cover: false,
        };
        let b = AssetKey {
            path: "b.png".into(),
            ..a.clone()
        };
        let c = AudioKey {
            path: "c.flac".into(),
            version: 1,
            mode: AudioView::Waveform,
            width: 10,
        };
        assert!(!cache.insert_asset(a.clone(), 5, 2, Arc::from(vec![1u8; 40]), None));
        assert!(!cache.insert_asset(b.clone(), 5, 2, Arc::from(vec![2u8; 40]), None));
        // Touch `a` so `b` becomes LRU.
        assert!(cache.get_asset(&a).is_some());
        assert!(cache.insert_audio(c.clone(), 5, 2, Arc::from(vec![3u8; 40])));
        assert!(cache.used_bytes <= 90);
        assert!(cache.get_asset(&b).is_none());
        assert!(cache.get_asset(&a).is_some());
        assert!(cache.get_audio(&c).is_some());
        assert!(cache.invalidate(Path::new("a.png")));
        assert!(cache.get_asset(&a).is_none());
        assert_eq!(cache.used_bytes, 40);
    }

    #[test]
    fn priority_queue_serves_foreground_before_background() {
        let q = PriorityQueue::new();
        q.push("bg1", true);
        q.push("bg2", true);
        q.push("fg1", false);
        q.push("fg2", false);
        // Foreground pops LIFO, then background pops FIFO.
        assert_eq!(q.pop(), Some("fg2"));
        assert_eq!(q.pop(), Some("fg1"));
        assert_eq!(q.pop(), Some("bg1"));
        assert_eq!(q.pop(), Some("bg2"));
    }

    #[test]
    fn preload_wire_frames_roundtrip() {
        let mut buf = Vec::new();
        let pixels = vec![11u8, 22, 33, 255, 44, 55, 66, 255];
        write_asset_ok(&mut buf, 7, 2, 1, Some([200, 100]), 1234, &pixels).unwrap();
        write_audio_prefetched(&mut buf, 9, 5678).unwrap();

        let pending: Mutex<HashMap<u64, PendingCallback>> = Mutex::new(HashMap::new());
        let got_asset = Arc::new(Mutex::new(None));
        let got_audio = Arc::new(AtomicBool::new(false));
        let ga = got_asset.clone();
        pending.lock().insert(
            7,
            PendingCallback::Asset(Box::new(move |r| {
                if let AssetReply::Decoded { image, dims } = r {
                    *ga.lock() = Some((image.size, dims));
                }
            })),
        );
        let gaud = got_audio.clone();
        pending.lock().insert(
            9,
            PendingCallback::Audio(Box::new(move |r| {
                if matches!(r, AudioReply::Prefetched) {
                    gaud.store(true, Ordering::Relaxed);
                }
            })),
        );

        let mut cursor = std::io::Cursor::new(buf);
        while let Ok(Some((tag, payload))) = read_frame(&mut cursor) {
            dispatch_reply(tag, &payload, &pending);
        }
        assert_eq!(*got_asset.lock(), Some(([2, 1], Some([200, 100]))));
        assert!(got_audio.load(Ordering::Relaxed));
        assert_eq!(cached_bytes(), 5678);
    }

    #[test]
    fn preload_wire_protocol_preserves_non_utf8_paths_and_dropped_audio() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let raw = PathBuf::from(OsString::from_vec(vec![
            b'/', b't', b'm', b'p', b'/', 0xff, 0xfe, b'.', b'p', b'n', b'g',
        ]));
        for req in [
            Request::DecodeAsset {
                id: 1,
                path: raw.clone(),
                mtime: None,
                bucket: 128,
                cover: false,
                prefetch_only: false,
            },
            Request::ListFolder {
                id: 2,
                dir: raw.clone(),
                mtime: None,
            },
            Request::RenderAudio {
                id: 3,
                path: raw.clone(),
                version: 7,
                mode: AudioView::Waveform,
                window: None,
                width: 1200,
                prefetch_only: true,
            },
            Request::Invalidate { path: raw.clone() },
        ] {
            let mut buf = Vec::new();
            send_request(&mut buf, &req).unwrap();
            let mut cursor = std::io::Cursor::new(buf);
            let (tag, payload) = read_frame(&mut cursor).unwrap().unwrap();
            assert_eq!(tag, TAG_REQ);
            let decoded: Request = serde_json::from_slice(&payload).unwrap();
            let got = match decoded {
                Request::DecodeAsset { path, .. }
                | Request::RenderAudio { path, .. }
                | Request::Invalidate { path } => path,
                Request::ListFolder { dir, .. } => dir,
                _ => unreachable!(),
            };
            assert_eq!(got, raw);
        }

        let mut buf = Vec::new();
        let folder = FolderOkWire {
            id: 10,
            count: 1,
            items: vec![FolderItemWire {
                path: raw.clone(),
                mtime: None,
            }],
        };
        write_frame(
            &mut buf,
            TAG_FOLDER_OK,
            &serde_json::to_vec(&folder).unwrap(),
        )
        .unwrap();
        let dropped = AudioErrWire {
            id: 11,
            msg: String::new(),
            dropped: true,
        };
        write_frame(
            &mut buf,
            TAG_AUDIO_ERR,
            &serde_json::to_vec(&dropped).unwrap(),
        )
        .unwrap();
        let failed = AudioErrWire {
            id: 12,
            msg: "decode error".into(),
            dropped: false,
        };
        write_frame(
            &mut buf,
            TAG_AUDIO_ERR,
            &serde_json::to_vec(&failed).unwrap(),
        )
        .unwrap();

        let pending: Mutex<HashMap<u64, PendingCallback>> = Mutex::new(HashMap::new());
        let got_folder = Arc::new(Mutex::new(None));
        let gf = got_folder.clone();
        pending.lock().insert(
            10,
            PendingCallback::Folder(Box::new(move |r| {
                if let FolderListReply::Ok { items, .. } = r {
                    *gf.lock() = items.into_iter().next().map(|(p, _)| p);
                }
            })),
        );
        let got_dropped = Arc::new(AtomicBool::new(false));
        let gd = got_dropped.clone();
        pending.lock().insert(
            11,
            PendingCallback::Audio(Box::new(move |r| {
                if matches!(r, AudioReply::Dropped) {
                    gd.store(true, Ordering::Relaxed);
                }
            })),
        );
        let got_failed = Arc::new(Mutex::new(None));
        let gfail = got_failed.clone();
        pending.lock().insert(
            12,
            PendingCallback::Audio(Box::new(move |r| {
                if let AudioReply::Failed(msg) = r {
                    *gfail.lock() = Some(msg);
                }
            })),
        );

        let mut cursor = std::io::Cursor::new(buf);
        while let Ok(Some((tag, payload))) = read_frame(&mut cursor) {
            dispatch_reply(tag, &payload, &pending);
        }
        assert_eq!(*got_folder.lock(), Some(raw));
        assert!(got_dropped.load(Ordering::Relaxed));
        assert_eq!(got_failed.lock().as_deref(), Some("decode error"));
    }
}
