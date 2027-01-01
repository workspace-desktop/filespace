//! Embedded libmpv player. In normal runs the engine, libmpv, libopenmpt, and software
//! video renderer live in a dedicated `filespace-media` helper process so media libraries and
//! decoder buffers never bloat the main `filespace` process in system monitors and are fully
//! reclaimed by the OS when playback stops. libmpv is loaded at runtime so machines without
//! it retain all other inspector functionality.
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::fs::playlist::{self, Playlist};
use crate::fs::web::Address;
use crate::fs::{midi, tracker};

/// First argument that turns the `filespace` binary into the `filespace-media` playback helper.
pub const HELPER_ARG: &str = "--filespace-media-helper";

static ACTIVE_MEDIA_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// PIDs of currently active `filespace-media` helper processes (for the Diagnostics overlay).
pub fn helper_pids() -> Vec<u32> {
    ACTIVE_MEDIA_PIDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn register_helper_pid(pid: u32) {
    let mut pids = ACTIVE_MEDIA_PIDS.lock().unwrap_or_else(|e| e.into_inner());
    if !pids.contains(&pid) {
        pids.push(pid);
    }
}

fn unregister_helper_pid(pid: u32) {
    let mut pids = ACTIVE_MEDIA_PIDS.lock().unwrap_or_else(|e| e.into_inner());
    pids.retain(|&p| p != pid);
}

fn use_helper_process() -> bool {
    if std::env::var_os("FILESPACE_MEDIA_IN_PROCESS").is_some() {
        return false;
    }
    if std::env::var_os("FILESPACE_MEDIA_HELPER").is_some() {
        return true;
    }
    !cfg!(test)
}

#[derive(Clone, Default)]
pub struct Status {
    pub texture: Option<egui::TextureHandle>,
    pub position: f64,
    pub(super) clock: Option<PositionSample>,
    pub duration: f64,
    pub loaded: bool,
    pub seeking: bool,
    pub eof: bool,
    pub paused: bool,
    pub error: Option<String>,
    /// Present while a tracker module plays through libopenmpt.
    pub tracker: Option<TrackerStatus>,
    /// Why a file named like a tracker module has no pattern view.
    pub tracker_note: Option<String>,
    /// SoundFont label and any lookup failure (shown on hover).
    pub instruments: Option<(String, Option<String>)>,
    /// A video track is playing. False for sound only.
    pub has_video: bool,
    /// A broadcast from the web without an end, so there is nothing to seek in.
    pub live: bool,
    /// The title in the media, or its name. Radio streams update it with each song.
    pub title: Option<String>,
}

/// Keep animation continuous when mpv notifications arrive a few milliseconds early or late.
#[derive(Clone, Copy)]
pub(super) struct PositionSample {
    at: Instant,
    seconds: f64,
    rate: f64,
}

impl PositionSample {
    fn position(self, now: Instant) -> f64 {
        // A stalled decoder must not let the picture run indefinitely ahead of the sound.
        self.seconds
            + now
                .saturating_duration_since(self.at)
                .as_secs_f64()
                .min(0.35)
                * self.rate
    }
}

impl Status {
    fn sample_position(&mut self, seconds: f64, now: Instant) {
        self.position = seconds;
        let previous = self
            .clock
            .filter(|_| !self.paused && !self.seeking && !self.eof);
        let predicted = previous.map_or(seconds, |sample| sample.position(now));
        let error = seconds - predicted;
        self.clock = Some(if error.abs() < 0.1 {
            PositionSample {
                at: now,
                seconds: predicted,
                rate: 1.0 + (error / 0.25).clamp(-0.1, 0.1),
            }
        } else {
            PositionSample {
                at: now,
                seconds,
                rate: 1.0,
            }
        });
    }

    pub(super) fn display_position(&self, now: Instant) -> f64 {
        if self.loaded && !self.paused && !self.seeking && !self.eof && self.duration > 0.0 {
            self.clock.map_or(self.position, |sample| {
                sample.position(now).min(self.duration)
            })
        } else {
            self.position
        }
    }
}

/// The audible position of a tracker module and the patterns around it.
#[derive(Clone)]
pub struct TrackerStatus {
    pub info: Arc<tracker::Info>,
    pub mark: tracker::Mark,
    /// Patterns of the previous, current and next position in the order list.
    pub patterns: [Option<Arc<tracker::Pattern>>; 3],
    pub muted: Vec<bool>,
    pub can_mute: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum Command {
    Pause(bool),
    Seek(f64),
    End(Option<f64>),
    Volume(f64),
    Mute(usize, bool),
}

pub struct Player {
    tx: crossbeam_channel::Sender<Command>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    /// What plays instead of a file that leads to the web.
    copy: Arc<Mutex<Option<tempfile::TempDir>>>,
}

impl Player {
    #[cfg(test)]
    pub fn new(ctx: &egui::Context, path: PathBuf, playing: bool, volume: f64) -> Self {
        let options = StartOptions {
            playing,
            volume,
            video: true,
            ..Default::default()
        };
        Self::start(ctx, path, options)
    }
    /// Play a file, or a web address given as the path when `options.web` allows it.
    pub fn start(ctx: &egui::Context, path: PathBuf, opts: StartOptions) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let status = Arc::new(Mutex::new(Status::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (out, cancelled, ctx) = (status.clone(), stop.clone(), ctx.clone());
        let failed = status.clone();
        let copy = Arc::new(Mutex::new(None));
        let kept = copy.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("inspector-player".into())
            .spawn(move || {
                // Selection can change several times while an arrow key is held.
                std::thread::sleep(Duration::from_millis(35));
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let res = as_agreed(path, opts).and_then(|(path, opts, folder)| {
                    *kept.lock().unwrap_or_else(|e| e.into_inner()) = folder;
                    if use_helper_process() {
                        run_via_helper(&ctx, path, opts, rx, &out, &cancelled)
                    } else {
                        run(&ctx, path, opts, rx, &out, &cancelled)
                    }
                });
                if let Err(error) = res {
                    let mut status = out.lock().unwrap_or_else(|e| e.into_inner());
                    status.error = Some(error);
                    // (or a waveform that follows it is drawn again and again)
                    status.paused = true;
                    drop(status);
                    crate::ui::wake::request(&ctx);
                }
            })
        {
            failed.lock().unwrap().error = Some(format!("Could not start player: {e}"));
        }
        Self {
            tx,
            status,
            stop,
            copy,
        }
    }
    #[cfg(test)]
    pub(super) fn with_test_status(status: Status) -> Self {
        Self::test_channel(status).0
    }

    #[cfg(test)]
    pub(super) fn test_channel(status: Status) -> (Self, crossbeam_channel::Receiver<Command>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (
            Self {
                tx,
                status: Arc::new(Mutex::new(status)),
                stop: Default::default(),
                copy: Default::default(),
            },
            rx,
        )
    }

    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn pause(&self, paused: bool) {
        let _ = self.tx.send(Command::Pause(paused));
    }
    pub fn seek(&self, seconds: f64) {
        let _ = self.tx.send(Command::Seek(seconds));
    }
    pub fn end(&self, seconds: Option<f64>) {
        let _ = self.tx.send(Command::End(seconds));
    }
    pub fn volume(&self, volume: f64) {
        let _ = self.tx.send(Command::Volume(volume));
    }
    /// Silence or restore one channel of a tracker module.
    pub fn mute(&self, channel: usize, muted: bool) {
        let _ = self.tx.send(Command::Mute(channel, muted));
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Not left to the thread, which may not get to it when Filespace closes.
        self.copy.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// Give a local file access to the web only for the servers that the user agreed to.
fn as_agreed(
    path: PathBuf,
    mut options: StartOptions,
) -> Result<(PathBuf, StartOptions, Option<tempfile::TempDir>), String> {
    if !options.web || path.to_str().and_then(Address::parse).is_some() {
        return Ok((path, options, None));
    }
    Ok(match playlist::copy_stream(&path, &options.hosts)? {
        Some((folder, copy)) => (copy, options, Some(folder)),
        None => {
            options.web = false;
            (path, options, None)
        }
    })
}

// C ABI definitions from mpv/client.h and mpv/render.h. Each pointer stays on the
// creating worker thread. All calls after renderer creation use render-safe async APIs.
#[repr(C)]
struct Param {
    kind: c_int,
    data: *mut c_void,
}
#[repr(C)]
struct Event {
    id: c_int,
    error: c_int,
    userdata: u64,
    data: *mut c_void,
}
#[repr(C)]
struct Property {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}
#[repr(C)]
struct EndFile {
    reason: c_int,
    error: c_int,
}
/// `mpv_stream_cb_info` from mpv/stream_cb.h.
#[repr(C)]
struct StreamInfo {
    cookie: *mut c_void,
    read: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, u64) -> i64>,
    seek: Option<unsafe extern "C" fn(*mut c_void, i64) -> i64>,
    size: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    close: Option<unsafe extern "C" fn(*mut c_void)>,
    cancel: Option<unsafe extern "C" fn(*mut c_void)>,
}
type StreamOpen = unsafe extern "C" fn(*mut c_void, *mut c_char, *mut StreamInfo) -> c_int;

enum PcmSource {
    Module(Arc<tracker::Stream>),
    Midi(midi::Source),
}

impl PcmSource {
    fn reader(&self) -> Result<PcmStream, String> {
        match self {
            Self::Module(s) => {
                s.seek(0);
                Ok(PcmStream::Module(s.clone()))
            }
            Self::Midi(s) => s.reader().map(PcmStream::Midi),
        }
    }
}

enum PcmStream {
    Module(Arc<tracker::Stream>),
    Midi(Box<midi::Stream>),
}

impl PcmStream {
    fn size(&self) -> u64 {
        match self {
            Self::Module(s) => s.size(),
            Self::Midi(s) => s.size(),
        }
    }
    fn read(&self, out: &mut [u8]) -> i64 {
        match self {
            Self::Module(s) => s.read(out) as i64,
            Self::Midi(s) => s.read(out).map_or(-1, |n| n as i64),
        }
    }
    fn seek(&self, offset: u64) -> i64 {
        match self {
            Self::Module(s) => s.seek(offset) as i64,
            Self::Midi(s) => s.seek(offset).map_or(-1, |n| n as i64),
        }
    }
}

// The player keeps the source alive until engine destruction. Each cookie owns
// its reader, so cancelling a demuxer cannot cancel a later open of the URI.
unsafe extern "C" fn stream_open(
    user: *mut c_void,
    _uri: *mut c_char,
    info: *mut StreamInfo,
) -> c_int {
    let source = unsafe { &*user.cast::<PcmSource>() };
    let Ok(Ok(stream)) = std::panic::catch_unwind(|| source.reader()) else {
        return -13; // MPV_ERROR_LOADING_FAILED
    };
    unsafe {
        (*info).cancel = matches!(stream, PcmStream::Midi(_)).then_some(stream_cancel);
        (*info).cookie = Box::into_raw(Box::new(stream)).cast();
        (*info).read = Some(stream_read);
        (*info).seek = Some(stream_seek);
        (*info).size = Some(stream_size);
        (*info).close = Some(stream_close);
    }
    0
}
unsafe extern "C" fn stream_read(cookie: *mut c_void, buffer: *mut c_char, bytes: u64) -> i64 {
    let stream = cookie.cast_const().cast::<PcmStream>();
    let len = bytes.min(1 << 20) as usize;
    std::panic::catch_unwind(|| unsafe {
        (*stream).read(std::slice::from_raw_parts_mut(buffer.cast::<u8>(), len))
    })
    .unwrap_or(-1)
}
unsafe extern "C" fn stream_seek(cookie: *mut c_void, offset: i64) -> i64 {
    let stream = cookie.cast_const().cast::<PcmStream>();
    std::panic::catch_unwind(|| unsafe { (*stream).seek(offset.max(0) as u64) }).unwrap_or(-1)
}
unsafe extern "C" fn stream_size(cookie: *mut c_void) -> i64 {
    let stream = cookie.cast_const().cast::<PcmStream>();
    unsafe { (*stream).size() as i64 }
}
unsafe extern "C" fn stream_cancel(cookie: *mut c_void) {
    if let PcmStream::Midi(s) = unsafe { &*cookie.cast::<PcmStream>() } {
        s.cancel();
    }
}
unsafe extern "C" fn stream_close(cookie: *mut c_void) {
    unsafe { drop(Box::from_raw(cookie.cast::<PcmStream>())) };
}

type Handle = *mut c_void;
struct Api {
    library: Handle,
    create: unsafe extern "C" fn() -> Handle,
    initialize: unsafe extern "C" fn(Handle) -> c_int,
    option: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(Handle, u64, *const *const c_char) -> c_int,
    observe: unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int,
    wait: unsafe extern "C" fn(Handle, f64) -> *const Event,
    destroy: unsafe extern "C" fn(Handle),
    render_create: unsafe extern "C" fn(*mut Handle, Handle, *mut Param) -> c_int,
    render_update: unsafe extern "C" fn(Handle) -> u64,
    render: unsafe extern "C" fn(Handle, *mut Param) -> c_int,
    render_free: unsafe extern "C" fn(Handle),
    stream_add: unsafe extern "C" fn(Handle, *const c_char, *mut c_void, StreamOpen) -> c_int,
}
impl Api {
    fn load() -> Result<Self, String> {
        // RTLD_LOCAL keeps mpv's symbols private to this library.
        let library =
            unsafe { libc::dlopen(c"libmpv.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if library.is_null() {
            return Err("Install libmpv (mpv) to play audio and video in the inspector".into());
        }
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                let name = CString::new($name).unwrap();
                let ptr = unsafe { libc::dlsym(library, name.as_ptr()) };
                if ptr.is_null() {
                    unsafe {
                        libc::dlclose(library);
                    }
                    return Err(format!(
                        "libmpv is missing {}. Update mpv to enable playback",
                        $name
                    ));
                }
                // The declared signatures match libmpv's stable C ABI.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }
        Ok(Self {
            library,
            create: symbol!("mpv_create", unsafe extern "C" fn() -> Handle),
            initialize: symbol!("mpv_initialize", unsafe extern "C" fn(Handle) -> c_int),
            option: symbol!(
                "mpv_set_option_string",
                unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int
            ),
            command: symbol!(
                "mpv_command_async",
                unsafe extern "C" fn(Handle, u64, *const *const c_char) -> c_int
            ),
            observe: symbol!(
                "mpv_observe_property",
                unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int
            ),
            wait: symbol!(
                "mpv_wait_event",
                unsafe extern "C" fn(Handle, f64) -> *const Event
            ),
            destroy: symbol!("mpv_terminate_destroy", unsafe extern "C" fn(Handle)),
            render_create: symbol!(
                "mpv_render_context_create",
                unsafe extern "C" fn(*mut Handle, Handle, *mut Param) -> c_int
            ),
            render_update: symbol!(
                "mpv_render_context_update",
                unsafe extern "C" fn(Handle) -> u64
            ),
            render: symbol!(
                "mpv_render_context_render",
                unsafe extern "C" fn(Handle, *mut Param) -> c_int
            ),
            render_free: symbol!("mpv_render_context_free", unsafe extern "C" fn(Handle)),
            stream_add: symbol!(
                "mpv_stream_cb_add_ro",
                unsafe extern "C" fn(Handle, *const c_char, *mut c_void, StreamOpen) -> c_int
            ),
        })
    }
}
impl Drop for Api {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.library);
        }
    }
}
struct Engine {
    api: Api,
    handle: Handle,
    renderer: Handle,
}
/// The system's certificate list, where the common distributions keep it.
fn certificates() -> Option<&'static str> {
    [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ]
    .into_iter()
    .find(|path| std::path::Path::new(path).is_file())
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe {
            if !self.renderer.is_null() {
                (self.api.render_free)(self.renderer);
            }
            if !self.handle.is_null() {
                (self.api.destroy)(self.handle);
            }
        }
    }
}
impl Engine {
    /// `address`: what plays, unless it is a local file.
    fn new(
        options: &StartOptions,
        raw_pcm: bool,
        address: Option<&Address>,
    ) -> Result<Self, String> {
        let api = Api::load()?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return Err("Could not create media player".into());
        }
        let mut engine = Self {
            api,
            handle,
            renderer: std::ptr::null_mut(),
        };
        // What a playlist or container may open. A web address never reaches local files, and
        // a local file reaches the web only with permission.
        let protocols = match address {
            Some(address) => address.protocols(),
            None if options.web => "file,crypto,data,http,https,httpproxy,tcp,tls",
            None => "file,crypto,data",
        };
        let protocols = format!("protocol_whitelist=[{protocols}]");
        // Cameras differ in what they send over. This tries TCP, then UDP; mpv alone would
        // settle for one of them.
        let camera = address.is_some_and(Address::is_camera);
        let transport = if camera { ",rtsp_flags=prefer_tcp" } else { "" };
        let demuxer = format!("{protocols}{transport}");
        let rate = tracker::SAMPLE_RATE.to_string();
        let pcm: &[(&str, &str)] = if raw_pcm {
            &[
                ("demuxer", "rawaudio"),
                ("demuxer-rawaudio-rate", &rate),
                ("demuxer-rawaudio-channels", "stereo"),
                ("demuxer-rawaudio-format", "floatle"),
                // Little look-ahead, so muting a channel is heard promptly.
                ("cache", "no"),
                ("demuxer-readahead-secs", "0.1"),
                ("stream-buffer-size", "8192"),
            ]
        } else {
            &[]
        };
        let base = [
            ("config", "no"),
            ("terminal", "no"),
            ("vo", "libmpv"),
            ("vid", if options.video { "auto" } else { "no" }),
            ("idle", "yes"),
            ("keep-open", "yes"),
            ("audio-display", "no"),
            ("vd-lavc-threads", &decoder_threads().to_string()),
            ("ytdl", "no"),
            ("load-scripts", "no"),
            ("input-default-bindings", "no"),
            ("demuxer-lavf-o", &demuxer),
            ("stream-lavf-o", &protocols),
            ("rtsp-transport", "lavf"),
            ("tls-verify", "yes"),
            ("pause", if options.playing { "no" } else { "yes" }),
            ("volume", &options.volume.to_string()),
        ];
        for (name, value) in base.iter().chain(pcm).copied() {
            let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
            let result = unsafe { (engine.api.option)(handle, name.as_ptr(), value.as_ptr()) };
            if result < 0 {
                return Err(format!(
                    "Could not configure player ({})",
                    name.to_string_lossy()
                ));
            }
        }
        let hwdec = if options.graphics_card {
            "auto-copy-safe"
        } else {
            "no"
        };
        // Best-effort lean defaults: disable mpv's built-in Lua scripts (OSC, console, stats,
        // select, etc.) and cap demuxer buffers so playback uses minimal RAM and threads.
        let lean: &[(&str, &str)] = &[
            ("osc", "no"),
            ("osd-bar", "no"),
            ("load-stats-overlay", "no"),
            ("load-console", "no"),
            ("load-auto-profiles", "no"),
            ("load-commands", "no"),
            ("load-select", "no"),
            ("load-positioning", "no"),
            ("load-context-menu", "no"),
            // Only what the developers of mpv trust: they took Vulkan out again, as it showed broken
            // pictures or crashed with some drivers. The rest stays with the processor.
            ("hwdec", hwdec),
            // If it is still too slow, leave out pictures before they are decoded, so that the video
            // falls behind the sound less.
            ("framedrop", "decoder+vo"),
            ("cache", "no"),
            ("demuxer-max-bytes", "8MiB"),
            ("demuxer-max-back-bytes", "2MiB"),
        ];
        for (name, value) in lean.iter().copied() {
            if let (Ok(name), Ok(value)) = (CString::new(name), CString::new(value)) {
                unsafe { (engine.api.option)(handle, name.as_ptr(), value.as_ptr()) };
            }
        }
        if options.web {
            // Read ahead, so a slow connection does not interrupt playback.
            let mut web = vec![
                ("cache", "yes"),
                ("demuxer-max-bytes", "32MiB"),
                ("demuxer-readahead-secs", "20"),
                ("network-timeout", "20"),
            ];
            // The TLS library of some FFmpeg builds does not find the system's list itself.
            web.extend(certificates().map(|path| ("tls-ca-file", path)));
            for (name, value) in web {
                let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
                unsafe { (engine.api.option)(handle, name.as_ptr(), value.as_ptr()) };
            }
        }
        // headless tests and automation: FILESPACE_MPV_AO=null plays silently on a running clock
        if let Some(ao) = std::env::var("FILESPACE_MPV_AO")
            .ok()
            .filter(|v| !v.is_empty())
            && let Ok(ao) = CString::new(ao)
        {
            unsafe { (engine.api.option)(handle, c"ao".as_ptr(), ao.as_ptr()) };
        }
        if unsafe { (engine.api.initialize)(handle) } < 0 {
            return Err("Could not initialize media player".into());
        }
        let mut params = [
            Param {
                kind: 1,
                data: c"sw".as_ptr().cast_mut().cast(),
            },
            Param {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        if options.video
            && unsafe {
                (engine.api.render_create)(&mut engine.renderer, handle, params.as_mut_ptr())
            } < 0
        {
            return Err("This libmpv build cannot render embedded video".into());
        }
        for (id, name, format) in [
            (1, c"time-pos", 5),
            (2, c"duration", 5),
            (3, c"eof-reached", 3),
            (4, c"video-params/aspect", 5),
            (5, c"pause", 3),
            (6, c"seeking", 3),
            (7, c"vid", 4),
            (8, c"media-title", 1),
            (9, c"seekable", 3),
            (10, c"partially-seekable", 3),
            (11, c"file-size", 4),
            (12, c"file-format", 1),
        ] {
            unsafe {
                (engine.api.observe)(handle, id, name.as_ptr(), format);
            }
        }
        Ok(engine)
    }
    fn command(&self, args: &[&CStr]) -> Result<(), String> {
        let mut pointers: Vec<_> = args.iter().map(|s| s.as_ptr()).collect();
        pointers.push(std::ptr::null());
        let result = unsafe { (self.api.command)(self.handle, 0, pointers.as_ptr()) };
        if result < 0 {
            Err("Player command failed".into())
        } else {
            Ok(())
        }
    }
}

/// How many threads decode a video on the processor. Each of them keeps a picture of full size in memory: with 4K,
/// eight take about 170 MiB more than two, and sixteen as much again. Two are too slow for 4K with 60 pictures per second.
fn decoder_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |cores| cores.get().min(8))
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct StartOptions {
    #[serde(with = "crate::ui::preload::wire_path")]
    pub soundfont: PathBuf,
    pub video: bool,
    pub playing: bool,
    pub volume: f64,
    /// Decode videos on the graphics card if it can.
    pub graphics_card: bool,
    /// The user agreed to connect to the web for this. Without it, nothing the file refers
    /// to can reach the network.
    pub web: bool,
    /// The servers that a local stream named when the user agreed.
    pub hosts: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StartRequest {
    #[serde(with = "crate::ui::preload::wire_path")]
    path: PathBuf,
    options: StartOptions,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct WireMark {
    offset: u64,
    order: usize,
    pattern: u32,
    row: usize,
    speed: u32,
    bpm: f32,
    levels: Vec<u8>,
}

impl From<&tracker::Mark> for WireMark {
    fn from(m: &tracker::Mark) -> Self {
        Self {
            offset: m.offset,
            order: m.order,
            pattern: m.pattern,
            row: m.row,
            speed: m.speed,
            bpm: m.bpm,
            levels: m.levels.to_vec(),
        }
    }
}

impl From<WireMark> for tracker::Mark {
    fn from(m: WireMark) -> Self {
        Self {
            offset: m.offset,
            order: m.order,
            pattern: m.pattern,
            row: m.row,
            speed: m.speed,
            bpm: m.bpm,
            levels: Arc::from(m.levels),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct WireTrackerTick {
    mark: WireMark,
    pattern_ids: [Option<u32>; 3],
    muted: Vec<bool>,
    can_mute: bool,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct WireStatus {
    position: f64,
    position_seq: u64,
    clock_reset_seq: u64,
    duration: f64,
    loaded: bool,
    seeking: bool,
    eof: bool,
    paused: bool,
    has_video: bool,
    live: bool,
    title: Option<String>,
    error: Option<String>,
    tracker_note: Option<String>,
    instruments: Option<(String, Option<String>)>,
    tracker_tick: Option<WireTrackerTick>,
}

const FRAME_STATUS: u8 = 1;
const FRAME_TRACKER_INFO: u8 = 2;
const FRAME_TRACKER_PATTERN: u8 = 3;
const FRAME_VIDEO: u8 = 4;
const FRAME_FATAL: u8 = 5;
const MAX_IPC_FRAME: usize = 32 * 1024 * 1024;

fn write_ipc_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    w.write_all(&[tag])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn read_ipc_frame(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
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
            "media IPC frame exceeds limit",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((tag, payload)))
}

fn write_video_frame(
    w: &mut impl Write,
    width: usize,
    height: usize,
    pixels: &[u8],
) -> std::io::Result<()> {
    let payload_len = 8usize
        .checked_add(pixels.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "video too large"))?;
    w.write_all(&[FRAME_VIDEO])?;
    w.write_all(&payload_len.to_le_bytes())?;
    w.write_all(&(width as u32).to_le_bytes())?;
    w.write_all(&(height as u32).to_le_bytes())?;
    w.write_all(pixels)?;
    w.flush()
}

fn parse_video_frame(payload: &[u8]) -> Option<(usize, usize, &[u8])> {
    if payload.len() < 8 {
        return None;
    }
    let width = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
    let height = u32::from_le_bytes(payload[4..8].try_into().ok()?) as usize;
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    let pixels = &payload[8..];
    (pixels.len() == expected).then_some((width, height, pixels))
}

fn write_json_msg<T: serde::Serialize>(w: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    write_ipc_frame(w, 0, &bytes)
}

fn read_json_msg<T: serde::de::DeserializeOwned>(r: &mut impl Read) -> std::io::Result<Option<T>> {
    let Some((_, payload)) = read_ipc_frame(r)? else {
        return Ok(None);
    };
    let val = serde_json::from_slice(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

/// Entry point of the `filespace-media` child process.
pub fn helper_main() -> i32 {
    use std::os::fd::FromRawFd;
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"filespace-media".as_ptr(), 0, 0, 0);
    }
    // Move our IPC output off fd 1 and point stdout at /dev/null so stray logs from
    // libmpv / libopenmpt / PipeWire can never corrupt the binary protocol.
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
    let mut writer = BufWriter::with_capacity(64 * 1024, ipc_file);

    let mut stdin_reader = BufReader::new(std::io::stdin());
    let req: StartRequest = match read_json_msg(&mut stdin_reader) {
        Ok(Some(r)) => r,
        Ok(None) => return 0,
        Err(e) => {
            let _ = write_ipc_frame(&mut writer, FRAME_FATAL, e.to_string().as_bytes());
            return 1;
        }
    };

    let (tx, rx) = crossbeam_channel::unbounded::<Command>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = stop.clone();
    std::thread::spawn(move || {
        while let Ok(Some(cmd)) = read_json_msg::<Command>(&mut stdin_reader) {
            if tx.send(cmd).is_err() {
                break;
            }
        }
        stop_reader.store(true, Ordering::Release);
    });

    let mut info_sent = false;
    let mut sent_patterns: HashSet<u32> = HashSet::new();
    let mut sink_broken = false;

    let res = run_engine(
        req.path,
        req.options,
        rx,
        &stop,
        |wire, tracker_status, video| {
            if sink_broken {
                return;
            }
            if let Some(ts) = tracker_status {
                if !info_sent {
                    if let Ok(bytes) = serde_json::to_vec(&*ts.info)
                        && write_ipc_frame(&mut writer, FRAME_TRACKER_INFO, &bytes).is_err()
                    {
                        sink_broken = true;
                        stop.store(true, Ordering::Release);
                        return;
                    }
                    info_sent = true;
                }
                let pat_ids = [
                    ts.mark
                        .order
                        .checked_sub(1)
                        .and_then(|o| ts.info.orders.get(o).copied().flatten()),
                    Some(ts.mark.pattern),
                    ts.mark
                        .order
                        .checked_add(1)
                        .and_then(|o| ts.info.orders.get(o).copied().flatten()),
                ];
                for (pid, pat) in pat_ids.into_iter().zip(ts.patterns.iter()) {
                    if let (Some(pid), Some(pat)) = (pid, pat)
                        && sent_patterns.insert(pid)
                        && let Ok(bytes) = serde_json::to_vec(&(pid, pat.as_ref()))
                        && write_ipc_frame(&mut writer, FRAME_TRACKER_PATTERN, &bytes).is_err()
                    {
                        sink_broken = true;
                        stop.store(true, Ordering::Release);
                        return;
                    }
                }
            }
            if let Some((w, h, pixels)) = video
                && write_video_frame(&mut writer, w, h, pixels).is_err()
            {
                sink_broken = true;
                stop.store(true, Ordering::Release);
                return;
            }
            if let Ok(bytes) = serde_json::to_vec(wire)
                && write_ipc_frame(&mut writer, FRAME_STATUS, &bytes).is_err()
            {
                sink_broken = true;
                stop.store(true, Ordering::Release);
            }
        },
    );
    if let Err(err) = res {
        let _ = write_ipc_frame(&mut writer, FRAME_FATAL, err.as_bytes());
    }
    0
}

/// Sound sent to another computer needs the network even for local files.
fn needs_network(options: &StartOptions) -> bool {
    options.web || std::env::var("PULSE_SERVER").is_ok_and(|s| sound_over_network(&s))
}

/// Whether a `PULSE_SERVER` list names anything but sockets on this computer.
fn sound_over_network(servers: &str) -> bool {
    servers.split_whitespace().any(|server| {
        // An entry can start with the `{machine}` it is meant for.
        let server = server.rsplit('}').next().unwrap_or_default();
        !(server.starts_with('/') || server.starts_with("unix:"))
    })
}

fn run_via_helper(
    ctx: &egui::Context,
    path: PathBuf,
    options: StartOptions,
    rx: crossbeam_channel::Receiver<Command>,
    output: &Mutex<Status>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command as ProcCommand, Stdio};

    let parent_pid = unsafe { libc::getpid() };
    let network = needs_network(&options);
    let mut cmd = ProcCommand::new("/proc/self/exe");
    cmd.arg0("filespace-media")
        .arg(HELPER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("MALLOC_ARENA_MAX", "2");
    // SAFETY: only async-signal-safe syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            if !network {
                crate::fs::web::block_network()?;
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => {
            // Fall back to in-process playback if spawning the helper fails. A driver that crashes
            // must not take the window down.
            let options = StartOptions {
                graphics_card: false,
                ..options
            };
            return run(ctx, path, options, rx, output, stop);
        }
    };
    let pid = child.id();
    register_helper_pid(pid);
    struct PidGuard(u32);
    impl Drop for PidGuard {
        fn drop(&mut self) {
            unregister_helper_pid(self.0);
        }
    }
    let _pid_guard = PidGuard(pid);

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Could not connect to media helper".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not connect to media helper".to_string())?;

    let mut crash = "The player stopped unexpectedly.".to_owned();
    if options.video && options.graphics_card {
        crash += " If that happens again, turn off Options → Layout → \"Decode videos on the graphics card\".";
    }
    let req = StartRequest { path, options };
    if write_json_msg(&mut stdin, &req).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(crash);
    }

    let exited = Arc::new(AtomicBool::new(false));
    let exited_fwd = exited.clone();
    let stop_fwd = stop.clone();
    let _fwd = std::thread::Builder::new()
        .name("media-cmd".into())
        .spawn(move || {
            let mut writer = BufWriter::new(stdin);
            while let Ok(cmd) = rx.recv() {
                if stop_fwd.load(Ordering::Acquire) || write_json_msg(&mut writer, &cmd).is_err() {
                    break;
                }
            }
            drop(writer);
            // Give the helper a brief window to shut down libmpv cleanly, then force-kill if stuck.
            let deadline = Instant::now() + Duration::from_millis(500);
            while !exited_fwd.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });

    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut local = Status::default();
    let mut texture: Option<egui::TextureHandle> = None;
    let mut tracker_info: Option<Arc<tracker::Info>> = None;
    let mut tracker_patterns: HashMap<u32, Arc<tracker::Pattern>> = HashMap::new();
    let mut last_pos_seq = 0u64;
    let mut last_clock_reset_seq = 0u64;
    let mut fatal: Option<String> = None;

    while !stop.load(Ordering::Acquire) {
        match read_ipc_frame(&mut reader) {
            Ok(Some((FRAME_TRACKER_INFO, payload))) => {
                if let Ok(info) = serde_json::from_slice::<tracker::Info>(&payload) {
                    tracker_info = Some(Arc::new(info));
                }
            }
            Ok(Some((FRAME_TRACKER_PATTERN, payload))) => {
                if let Ok((id, pat)) = serde_json::from_slice::<(u32, tracker::Pattern)>(&payload) {
                    tracker_patterns.insert(id, Arc::new(pat));
                }
            }
            Ok(Some((FRAME_VIDEO, payload))) => {
                if let Some((width, height, pixels)) = parse_video_frame(&payload) {
                    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], pixels);
                    if let Some(t) = &mut texture {
                        t.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        texture = Some(ctx.load_texture(
                            "inspector-player",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    local.texture = texture.clone();
                }
            }
            Ok(Some((FRAME_STATUS, payload))) => {
                if let Ok(wire) = serde_json::from_slice::<WireStatus>(&payload) {
                    local.duration = wire.duration;
                    local.loaded = wire.loaded;
                    local.seeking = wire.seeking;
                    local.eof = wire.eof;
                    local.paused = wire.paused;
                    local.has_video = wire.has_video;
                    local.live = wire.live;
                    local.title = wire.title;
                    local.error = wire.error;
                    local.tracker_note = wire.tracker_note;
                    local.instruments = wire.instruments;
                    if wire.clock_reset_seq != last_clock_reset_seq {
                        last_clock_reset_seq = wire.clock_reset_seq;
                        local.clock = None;
                    }
                    if wire.position_seq != last_pos_seq {
                        last_pos_seq = wire.position_seq;
                        local.sample_position(wire.position, Instant::now());
                    }
                    if let (Some(tick), Some(info)) = (wire.tracker_tick, &tracker_info) {
                        local.tracker = Some(TrackerStatus {
                            info: info.clone(),
                            mark: tick.mark.into(),
                            patterns: [
                                tick.pattern_ids[0]
                                    .and_then(|id| tracker_patterns.get(&id).cloned()),
                                tick.pattern_ids[1]
                                    .and_then(|id| tracker_patterns.get(&id).cloned()),
                                tick.pattern_ids[2]
                                    .and_then(|id| tracker_patterns.get(&id).cloned()),
                            ],
                            muted: tick.muted,
                            can_mute: tick.can_mute,
                        });
                    }
                    *output.lock().unwrap_or_else(|e| e.into_inner()) = local.clone();
                    crate::ui::wake::request(ctx);
                }
            }
            Ok(Some((FRAME_FATAL, payload))) => {
                fatal = Some(String::from_utf8_lossy(&payload).into_owned());
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }

    if stop.load(Ordering::Acquire) {
        let _ = child.kill();
    }
    let crashed = child.wait().is_ok_and(|status| !status.success());
    exited.store(true, Ordering::Release);

    match fatal.or(crashed.then_some(crash)) {
        Some(err) if !stop.load(Ordering::Acquire) => Err(err),
        _ => Ok(()),
    }
}

fn open_pcm(
    file: &std::fs::File,
    path: &std::path::Path,
    soundfont: &std::path::Path,
    stop: &Arc<AtomicBool>,
    status: &mut Status,
) -> Result<Option<Box<PcmSource>>, String> {
    match midi::classify(file, path, stop)? {
        midi::Sequence::Midi(song) => match midi::Source::open(song, path, soundfont, stop.clone())
        {
            Ok(stream) => {
                let (label, warning) = stream.instruments();
                status.instruments = Some((label.into(), warning.map(str::to_owned)));
                return Ok(Some(Box::new(PcmSource::Midi(stream))));
            }
            Err(e) if midi::is_midi_name(path) => return Err(e),
            Err(_) if !tracker::is_module_name(path) => return Ok(None),
            Err(_) => {}
        },
        midi::Sequence::Module => {}
        midi::Sequence::Other => return Ok(None),
    }
    match tracker::Stream::open(file) {
        Ok(stream) => Ok(Some(Box::new(PcmSource::Module(Arc::new(stream))))),
        Err(_) => {
            status.tracker_note = tracker::unavailable();
            Ok(None)
        }
    }
}

/// Play in this process, on a thread that ends with the player.
fn run(
    ctx: &egui::Context,
    path: PathBuf,
    options: StartOptions,
    rx: crossbeam_channel::Receiver<Command>,
    output: &Mutex<Status>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    if !needs_network(&options) {
        // This covers the threads of the player too, which all start from this one.
        crate::fs::web::block_network()
            .map_err(|e| format!("Could not keep the player from using the network: {e}"))?;
    }
    let mut local = Status::default();
    let mut texture: Option<egui::TextureHandle> = None;
    let mut last_pos_seq = 0u64;
    let mut last_clock_reset_seq = 0u64;
    run_engine(path, options, rx, stop, |wire, tracker_status, video| {
        if let Some((width, height, pixels)) = video {
            let image = egui::ColorImage::from_rgba_unmultiplied([width, height], pixels);
            if let Some(t) = &mut texture {
                t.set(image, egui::TextureOptions::LINEAR);
            } else {
                texture =
                    Some(ctx.load_texture("inspector-player", image, egui::TextureOptions::LINEAR));
            }
            local.texture = texture.clone();
        }
        local.duration = wire.duration;
        local.loaded = wire.loaded;
        local.seeking = wire.seeking;
        local.eof = wire.eof;
        local.paused = wire.paused;
        local.has_video = wire.has_video;
        local.live = wire.live;
        local.title.clone_from(&wire.title);
        local.error = wire.error.clone();
        local.tracker_note = wire.tracker_note.clone();
        local.instruments = wire.instruments.clone();
        if wire.clock_reset_seq != last_clock_reset_seq {
            last_clock_reset_seq = wire.clock_reset_seq;
            local.clock = None;
        }
        if wire.position_seq != last_pos_seq {
            last_pos_seq = wire.position_seq;
            local.sample_position(wire.position, Instant::now());
        }
        if let Some(ts) = tracker_status {
            local.tracker = Some(ts.clone());
        }
        *output.lock().unwrap_or_else(|e| e.into_inner()) = local.clone();
        crate::ui::wake::request(ctx);
    })
}

fn run_engine(
    path: PathBuf,
    options: StartOptions,
    rx: crossbeam_channel::Receiver<Command>,
    stop: &Arc<AtomicBool>,
    mut emit: impl FnMut(&WireStatus, Option<&TrackerStatus>, Option<(usize, usize, &[u8])>),
) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let address = path.to_str().and_then(Address::parse);
    let mut web = address.is_some();
    let stream = match address.is_none().then(|| playlist::read(&path)).flatten() {
        Some(Playlist::Stream(hosts)) => {
            web |= !hosts.is_empty();
            true
        }
        // The Inspector plays its entries one by one.
        Some(Playlist::List(_)) => {
            return Err("This is another playlist. Select it to choose from it.".into());
        }
        None => false,
    };
    if web && !options.web {
        return Err("This plays from the web, which needs your permission first".into());
    }
    // Keep this descriptor alive until after the engine is destroyed; this also prevents
    // file replacement races and prevents opening a FIFO disguised as a media file.
    let file = match address {
        Some(_) => None,
        None => Some(
            crate::fs::launch::open_regular_file(&path)
                .map_err(|e| format!("Cannot open media: {e}"))?,
        ),
    };
    let mut status = Status::default();
    // Declared before the engine, so it outlives libmpv's use of the stream callbacks.
    let pcm = match &file {
        Some(file) if !stream => open_pcm(file, &path, &options.soundfont, stop, &mut status)?,
        _ => None,
    };
    let module = match pcm.as_deref() {
        Some(PcmSource::Module(s)) => Some(s),
        _ => None,
    };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let engine = Engine::new(&options, pcm.is_some(), address.as_ref())?;
    if let Some(stream) = &pcm {
        let added = unsafe {
            (engine.api.stream_add)(
                engine.handle,
                c"filespace-pcm".as_ptr(),
                std::ptr::from_ref(stream.as_ref()).cast_mut().cast(),
                stream_open,
            )
        };
        if added < 0 {
            return Err("Could not connect the PCM stream".into());
        }
        engine.command(&[c"loadfile", c"filespace-pcm://song"])?;
    } else {
        let input = match (&address, &file) {
            (Some(address), _) => address.as_str().as_bytes().to_vec(),
            // A stream names its parts relative to its own place.
            (None, _) if stream => path.as_os_str().as_bytes().to_vec(),
            (None, Some(file)) => format!("/proc/self/fd/{}", file.as_raw_fd()).into_bytes(),
            (None, None) => unreachable!("a path is an address or an open file"),
        };
        let input = CString::new(input).map_err(|_| "Cannot open media: invalid name")?;
        engine.command(&[c"loadfile", &input])?;
    }
    let mut follow = module.map(|stream| Follow::new(stream, !options.playing));
    let mut aspect = 16.0 / 9.0;
    let mut wire = WireStatus {
        tracker_note: status.tracker_note.clone(),
        instruments: status.instruments.clone(),
        ..Default::default()
    };
    let mut reach = Reach::default();
    let mut pixels: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let start = Instant::now();
        for command in rx.try_iter() {
            match command {
                Command::Pause(paused) => {
                    engine.command(&[c"set", c"pause", if paused { c"yes" } else { c"no" }])?;
                    if let Some(follow) = &mut follow {
                        // Keep the row that was showing until libmpv reports again.
                        let seconds = follow.seconds(wire.loaded && !wire.eof);
                        follow.heard(seconds);
                        follow.paused = paused;
                    }
                }
                Command::Mute(channel, muted) => {
                    if let Some(stream) = module {
                        stream.set_muted(channel, muted);
                        follow.iter_mut().for_each(|follow| follow.shown = None);
                    }
                }
                Command::Seek(seconds) => {
                    wire.clock_reset_seq += 1;
                    let seconds = seconds.max(0.0);
                    if let Some(follow) = &mut follow {
                        follow.heard(seconds);
                    }
                    let seconds = CString::new(seconds.to_string()).unwrap();
                    engine.command(&[c"seek", &seconds, c"absolute+exact"])?;
                }
                Command::End(seconds) => {
                    let end =
                        CString::new(seconds.map_or_else(|| "none".into(), |s| s.to_string()))
                            .unwrap();
                    engine.command(&[c"set", c"end", &end])?;
                }
                Command::Volume(volume) => {
                    let volume = CString::new(volume.clamp(0.0, 100.0).to_string()).unwrap();
                    engine.command(&[c"set", c"volume", &volume])?;
                }
            }
        }
        let mut changed = false;
        for _ in 0..128 {
            // Event data is borrowed from mpv until the next wait call only.
            let event = unsafe { &*(engine.api.wait)(engine.handle, 0.0) };
            if event.id == 0 {
                break;
            }
            changed = true;
            match event.id {
                8 => wire.loaded = true, // MPV_EVENT_FILE_LOADED
                7 if !event.data.is_null() => {
                    let end = unsafe { &*event.data.cast::<EndFile>() };
                    if end.reason == 4 {
                        wire.error = Some(
                            if wire.instruments.is_some() {
                                "Cannot play the synthesized MIDI stream"
                            } else if options.web {
                                "Cannot play this from the web (not reachable, or not media)"
                            } else {
                                "Cannot play this file (unsupported or damaged media)"
                            }
                            .into(),
                        );
                    }
                }
                22 if !event.data.is_null() => {
                    // MPV_EVENT_PROPERTY_CHANGE
                    let p = unsafe { &*event.data.cast::<Property>() };
                    if event.userdata == 7 {
                        // A track number, or nothing while there is no picture.
                        wire.has_video = p.format == 4 && !p.data.is_null();
                        continue;
                    }
                    if event.userdata == 11 {
                        reach.sized = p.format == 4 && !p.data.is_null();
                        continue;
                    }
                    if p.data.is_null() {
                        continue;
                    }
                    if p.format == 1 {
                        // SAFETY: a string property's data points at a C string pointer.
                        let text = unsafe { CStr::from_ptr(*p.data.cast::<*const c_char>()) };
                        let text = text.to_string_lossy();
                        match event.userdata {
                            8 => wire.title = Some(text.chars().take(200).collect()),
                            12 => reach.playlist = text == "hls",
                            _ => {}
                        }
                        continue;
                    }
                    if p.format == 3 && matches!(event.userdata, 9 | 10) {
                        let yes = unsafe { *p.data.cast::<c_int>() != 0 };
                        match event.userdata {
                            9 => reach.seekable = yes,
                            _ => reach.only_cached = yes,
                        }
                        continue;
                    }
                    if p.format == 5 {
                        let value = unsafe { *p.data.cast::<f64>() };
                        if value.is_finite() {
                            match event.userdata {
                                1 => {
                                    wire.position = value.max(0.0);
                                    wire.position_seq += 1;
                                    if let Some(follow) = &mut follow {
                                        follow.heard(wire.position);
                                    }
                                }
                                2 => wire.duration = value.max(0.0),
                                4 if value > 0.0 => aspect = value.clamp(0.1, 10.0),
                                _ => {}
                            }
                        }
                    } else if p.format == 3 && event.userdata == 3 {
                        wire.clock_reset_seq += 1;
                        wire.eof = unsafe { *p.data.cast::<c_int>() != 0 };
                    } else if p.format == 3 && event.userdata == 5 {
                        wire.clock_reset_seq += 1;
                        wire.paused = unsafe { *p.data.cast::<c_int>() != 0 };
                    } else if p.format == 3 && event.userdata == 6 {
                        wire.clock_reset_seq += 1;
                        wire.seeking = unsafe { *p.data.cast::<c_int>() != 0 };
                    }
                }
                _ if event.error < 0 => {
                    wire.error = Some("The player could not complete that action".into())
                }
                _ => {}
            }
        }
        wire.live = options.web && wire.loaded && reach.live();
        let mut video_dims: Option<(usize, usize)> = None;
        if !engine.renderer.is_null()
            && unsafe { (engine.api.render_update)(engine.renderer) } & 1 != 0
        {
            // Bound software conversion and upload cost independently of source resolution.
            let width = (640.0_f64 * aspect).min(960.0).round() as usize;
            let height = (width as f64 / aspect).round().max(1.0) as usize;
            let mut size = [width as c_int, height as c_int];
            let mut stride = width * 4;
            pixels.resize(stride * height, 0);
            let mut timing: c_int = 0;
            let mut params = [
                Param {
                    kind: 17,
                    data: size.as_mut_ptr().cast(),
                },
                Param {
                    kind: 18,
                    data: c"rgb0".as_ptr().cast_mut().cast(),
                },
                Param {
                    kind: 19,
                    data: (&mut stride as *mut usize).cast(),
                },
                Param {
                    kind: 20,
                    data: pixels.as_mut_ptr().cast(),
                },
                Param {
                    kind: 12,
                    data: (&mut timing as *mut c_int).cast(),
                },
                Param {
                    kind: 0,
                    data: std::ptr::null_mut(),
                },
            ];
            if unsafe { (engine.api.render)(engine.renderer, params.as_mut_ptr()) } < 0 {
                return Err("Could not render video frame".into());
            }
            for p in pixels.chunks_exact_mut(4) {
                p[3] = 255;
            }
            video_dims = Some((width, height));
            changed = true;
        }
        let mut tracker_update: Option<TrackerStatus> = None;
        if let Some(follow) = &mut follow
            && let Some(tracker) = follow.update(wire.loaded && !wire.eof)
        {
            let pattern_ids = [
                tracker
                    .mark
                    .order
                    .checked_sub(1)
                    .and_then(|o| tracker.info.orders.get(o).copied().flatten()),
                Some(tracker.mark.pattern),
                tracker
                    .mark
                    .order
                    .checked_add(1)
                    .and_then(|o| tracker.info.orders.get(o).copied().flatten()),
            ];
            wire.tracker_tick = Some(WireTrackerTick {
                mark: WireMark::from(&tracker.mark),
                pattern_ids,
                muted: tracker.muted.clone(),
                can_mute: tracker.can_mute,
            });
            tracker_update = Some(tracker);
            changed = true;
        }
        if changed {
            let video = video_dims.map(|(w, h)| (w, h, pixels.as_slice()));
            emit(&wire, tracker_update.as_ref(), video);
        }
        std::thread::sleep(Duration::from_millis(10).saturating_sub(start.elapsed()));
    }
    Ok(())
}

/// What libmpv says about moving around in the media, to tell a live stream from a recording.
#[derive(Default)]
struct Reach {
    seekable: bool,
    /// Seekable only inside what is already loaded.
    only_cached: bool,
    /// The server named a size.
    sized: bool,
    /// The size is that of an HLS playlist, not of the media.
    playlist: bool,
}

impl Reach {
    /// libmpv reports a duration for live streams too: that of the part it has loaded.
    fn live(&self) -> bool {
        (!self.seekable || self.only_cached) && (self.playlist || !self.sized)
    }
}

/// Keeps a tracker module's displayed position in step with what libmpv is playing.
struct Follow {
    stream: Arc<tracker::Stream>,
    paused: bool,
    /// Last position libmpv reported, and when.
    position: f64,
    reported: Instant,
    /// Stream offset and time of the mark last published.
    shown: Option<(u64, Instant)>,
    row: Option<(usize, usize)>,
}

impl Follow {
    fn new(stream: &Arc<tracker::Stream>, paused: bool) -> Self {
        Self {
            stream: stream.clone(),
            paused,
            position: 0.0,
            reported: Instant::now(),
            shown: None,
            row: None,
        }
    }

    fn heard(&mut self, position: f64) {
        self.position = position;
        self.reported = Instant::now();
    }

    /// The playback position now. libmpv reports it less often than rows change in a fast
    /// song, so time since the last report is added while playing.
    fn seconds(&self, running: bool) -> f64 {
        if running && !self.paused {
            self.position + self.reported.elapsed().as_secs_f64().min(0.25)
        } else {
            self.position
        }
    }

    /// The status to publish, when the audible position moved on.
    fn update(&mut self, running: bool) -> Option<TrackerStatus> {
        let offset = (self.seconds(running) * tracker::BYTES_PER_SECOND as f64) as u64;
        let mark = self.stream.at(offset)?;
        let row = (mark.order, mark.row);
        if let Some((shown, at)) = self.shown {
            // Levels alone refresh at most about sixty times a second.
            let fresh = at.elapsed() < Duration::from_millis(16);
            if shown == mark.offset || (fresh && self.row == Some(row)) {
                return None;
            }
        }
        self.shown = Some((mark.offset, Instant::now()));
        self.row = Some(row);
        let info = self.stream.info().clone();
        let at = |order: Option<usize>| {
            let pattern = (*info.orders.get(order?)?)?;
            self.stream.pattern(pattern)
        };
        Some(TrackerStatus {
            patterns: [
                at(mark.order.checked_sub(1)),
                self.stream.pattern(mark.pattern),
                at(mark.order.checked_add(1)),
            ],
            muted: self.stream.muted(),
            can_mute: self.stream.can_mute(),
            info,
            mark,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sound_on_another_computer_needs_the_network() {
        for local in ["", "/run/pulse", "unix:/run/pulse", "{ab12}unix:/run/pulse"] {
            assert!(!sound_over_network(local), "{local}");
        }
        for remote in [
            "tcp:nas:4713",
            "nas",
            "{ab12}tcp6:nas",
            "unix:/run/pulse nas",
        ] {
            assert!(sound_over_network(remote), "{remote}");
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn without_a_blocked_network_local_files_do_not_play() {
        let play = |web: bool, helper: bool| {
            std::thread::spawn(move || {
                crate::fs::web::refuse_filters();
                let (_tx, rx) = crossbeam_channel::unbounded();
                let options = StartOptions {
                    web,
                    ..Default::default()
                };
                let start = if helper { run_via_helper } else { run };
                let (output, stop) = (Mutex::default(), Arc::default());
                let path = PathBuf::from("/nowhere/song.mp3");
                start(&egui::Context::default(), path, options, rx, &output, &stop).unwrap_err()
            })
            .join()
            .unwrap()
        };
        for helper in [false, true] {
            let error = play(false, helper);
            assert!(error.contains("using the network"), "{error}");
        }
        let error = play(true, false);
        assert!(
            error.contains("Cannot open media"),
            "with permission: {error}"
        );
    }

    /// A driver of a graphics card can take the player down with it.
    #[test]
    fn a_player_that_crashes_says_so() {
        for (graphics_card, video, hint) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let options = StartOptions {
                graphics_card,
                video,
                web: true,
                ..Default::default()
            };
            let ctx = egui::Context::default();
            let (_tx, rx) = crossbeam_channel::unbounded();
            let (output, stop) = (Mutex::default(), Arc::default());
            // (the tests can't be a player, so it ends at once)
            let error = run_via_helper(&ctx, "/x.mp4".into(), options, rx, &output, &stop);
            let error = error.unwrap_err();
            assert!(error.starts_with("The player stopped"), "{error}");
            assert_eq!(error.contains("graphics card"), hint, "{error}");
        }
    }

    #[test]
    fn a_file_gets_the_web_only_for_what_was_agreed_to() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("live.m3u8");
        let options = |web: bool| StartOptions {
            web,
            hosts: vec!["a.test".to_owned()],
            ..Default::default()
        };
        let stream = |line: &str| {
            let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{line}\n");
            std::fs::write(&file, text).unwrap();
            as_agreed(file.clone(), options(true))
        };
        let (path, agreed, folder) = stream("http://a.test/1.ts").unwrap();
        assert!(agreed.web && path.starts_with(folder.unwrap().path()));
        assert!(stream("http://b.test/1.ts").is_err());
        let (path, agreed, folder) = stream("1.ts").unwrap();
        assert!(!agreed.web && path == file && folder.is_none());

        // A web address plays as it is, and a file without permission stays without it.
        let address = PathBuf::from("https://a.test/live");
        let (path, agreed, _) = as_agreed(address.clone(), options(true)).unwrap();
        assert!(agreed.web && path == address);
        assert!(stream("http://b.test/1.ts").is_err());
        let (path, agreed, _) = as_agreed(file.clone(), options(false)).unwrap();
        assert!(!agreed.web && path == file);
    }

    #[test]
    fn start_request_roundtrips_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let media_path = PathBuf::from(OsString::from_vec(vec![
            b'/', b'm', b'e', b'd', b'i', b'a', b'/', 0x80, 0xff, b'.', b'm', b'p', b'3',
        ]));
        let sf_path = PathBuf::from(OsString::from_vec(vec![
            b'/', b's', b'f', b'/', 0xfe, b'.', b's', b'f', b'2',
        ]));
        let req = StartRequest {
            path: media_path.clone(),
            options: StartOptions {
                soundfont: sf_path.clone(),
                video: false,
                playing: true,
                volume: 0.5,
                graphics_card: true,
                web: false,
                hosts: Vec::new(),
            },
        };
        let mut buf = Vec::new();
        write_json_msg(&mut buf, &req).unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let decoded: StartRequest = read_json_msg(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded.path, media_path);
        assert_eq!(decoded.options.soundfont, sf_path);
        assert!(decoded.options.playing);
        assert!(!decoded.options.video);
    }

    #[test]
    fn media_ipc_protocol_roundtrip() {
        let mut buf = Vec::new();
        let cmd = Command::Seek(12.5);
        write_json_msg(&mut buf, &cmd).unwrap();
        let pixels = vec![10u8, 20, 30, 255, 40, 50, 60, 255];
        write_video_frame(&mut buf, 2, 1, &pixels).unwrap();
        let wire = WireStatus {
            position: 12.5,
            position_seq: 3,
            clock_reset_seq: 1,
            duration: 99.0,
            loaded: true,
            paused: false,
            ..Default::default()
        };
        write_ipc_frame(&mut buf, FRAME_STATUS, &serde_json::to_vec(&wire).unwrap()).unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded_cmd: Command = read_json_msg(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded_cmd, cmd);
        let (tag, video_payload) = read_ipc_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(tag, FRAME_VIDEO);
        assert_eq!(
            parse_video_frame(&video_payload),
            Some((2, 1, pixels.as_slice()))
        );
        let (tag, status_payload) = read_ipc_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(tag, FRAME_STATUS);
        let decoded_wire: WireStatus = serde_json::from_slice(&status_payload).unwrap();
        assert_eq!(decoded_wire.position, 12.5);
        assert_eq!(decoded_wire.duration, 99.0);
        assert!(decoded_wire.loaded);
        assert!(read_ipc_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn follow_clock_advances_between_reports_and_resets_on_discontinuities() {
        let mut status = Status {
            loaded: true,
            duration: 30.,
            ..Default::default()
        };
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        status.sample_position(10., start);
        let window = crate::ui::audio_visual::TimeZoom {
            start: 0.,
            end: 0.02,
        };
        let mut previous = 0.;
        for frame in 1..=12 {
            let time = at(frame * 8);
            let before = status.display_position(time);
            if frame == 6 {
                // A slightly late report must not shift the texture backward.
                status.sample_position(10.04, time);
                assert_eq!(before, status.display_position(time));
            }
            let left = window.following(before / status.duration, true, true).start;
            assert!(left > previous);
            previous = left;
        }
        status.sample_position(2., at(100));
        assert_eq!(status.display_position(at(100)), 2.);
        assert_eq!(
            status.display_position(at(800)),
            status.display_position(at(900))
        );
        status.paused = true;
        assert_eq!(status.display_position(at(900)), 2.);
        status.paused = false;
        status.sample_position(29.95, at(1000));
        assert_eq!(status.display_position(at(1150)), 30.);
    }

    fn wait(player: &Player, condition: impl Fn(&Status) -> bool) -> Status {
        let start = Instant::now();
        loop {
            let status = player.status();
            assert!(status.error.is_none(), "{:?}", status.error);
            if condition(&status) {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "player timeout: loaded={} pos={} frame={}",
                status.loaded,
                status.position,
                status.texture.is_some()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// FILESPACE_PLAYER_TEST=/path/to/video.mp4 cargo test real_embedded_player -- --ignored
    #[test]
    #[ignore]
    fn real_embedded_player() {
        let path = PathBuf::from(std::env::var("FILESPACE_PLAYER_TEST").unwrap());
        let ctx = egui::Context::default();
        let player = Player::new(&ctx, path.clone(), false, 0.0);
        wait(&player, |s| s.loaded && s.texture.is_some());
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            player.status().position < 0.1,
            "initial load should be paused"
        );
        player.pause(false);
        wait(&player, |s| s.position > 0.2);
        player.pause(true);
        std::thread::sleep(Duration::from_millis(200));
        let paused = player.status().position;
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            (player.status().position - paused).abs() < 0.05,
            "pause should freeze playback"
        );
        player.seek(1.0);
        wait(&player, |s| (s.position - 1.0).abs() < 0.15);
        let old_stop = player.stop.clone();
        drop(player);
        assert!(old_stop.load(Ordering::Acquire));
        let deadline = Instant::now();
        while Arc::strong_count(&old_stop) > 1 {
            assert!(
                deadline.elapsed() < Duration::from_secs(3),
                "old player did not shut down"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let next = Player::new(&ctx, path, true, 0.0);
        wait(&next, |s| s.position > 0.2 && s.texture.is_some());
    }
    /// Check the bounded decoder still produces frames fast enough on a chosen fixture.
    /// FILESPACE_PLAYER_TEST=/path/to/60fps.mp4 FILESPACE_MIN_VIDEO_FPS=50 cargo test --release
    /// real_video_frame_cadence -- --ignored --nocapture
    /// With FILESPACE_PLAYER_GPU=1, on the graphics card.
    #[test]
    #[ignore]
    fn real_video_frame_cadence() {
        let path = PathBuf::from(std::env::var("FILESPACE_PLAYER_TEST").unwrap());
        let minimum: f64 = std::env::var("FILESPACE_MIN_VIDEO_FPS")
            .unwrap()
            .parse()
            .unwrap();
        let ctx = egui::Context::default();
        let options = StartOptions {
            video: true,
            playing: true,
            graphics_card: std::env::var_os("FILESPACE_PLAYER_GPU").is_some(),
            ..Default::default()
        };
        let player = Player::start(&ctx, path, options);
        wait(&player, |status| {
            status.position > 0.3 && status.texture.is_some()
        });
        ctx.tex_manager().write().take_delta().clear();
        let initial = player.status().position;
        let start = Instant::now();
        let mut frames = 0;
        while start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
            let mut delta = ctx.tex_manager().write().take_delta();
            frames += delta.set.values().map(|deltas| deltas.len()).sum::<usize>();
            delta.clear();
        }
        let elapsed = start.elapsed().as_secs_f64();
        let fps = frames as f64 / elapsed;
        eprintln!("Decoded preview output: {fps:.1} fps ({frames} frames / {elapsed:.2}s)");
        assert!(player.status().error.is_none());
        assert!(
            player.status().position - initial >= elapsed - 0.3,
            "Playback clock fell behind"
        );
        assert!(
            fps >= minimum,
            "Preview frames fell below the requested rate"
        );
    }
    #[test]
    fn sequence_stream_selection_and_fallback_without_a_player() {
        let dir = tempfile::tempdir().unwrap();
        let song = midi::tests::write_song_and_bank(dir.path());
        let bytes = std::fs::read(song).unwrap();
        let open = |name: &str, data: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            let file = std::fs::File::open(&path).unwrap();
            open_pcm(
                &file,
                &path,
                std::path::Path::new(""),
                &Arc::default(),
                &mut Status::default(),
            )
        };
        for name in ["real.mod", "real.bin"] {
            assert!(matches!(
                open(name, &bytes).unwrap().as_deref(),
                Some(PcmSource::Midi(_))
            ));
        }
        let mut module = tracker::test_module("MThd from Amiga", 4);
        for name in ["title.mod", "title.mid", "header.mod"] {
            if name == "header.mod" {
                module[..14].copy_from_slice(&bytes[..14]);
            }
            let stream = open(name, &module).unwrap();
            if tracker::unavailable().is_none() {
                let Some(PcmSource::Module(stream)) = stream.as_deref() else {
                    panic!("expected tracker for {name}");
                };
                assert_eq!(stream.read(&mut [0; 1024]), 1024);
            } else {
                assert!(stream.is_none()); // libmpv fallback
            }
        }
        assert_eq!(
            open("broken.mid", &bytes[..14]).err().as_deref(),
            Some(midi::DAMAGED)
        );
        assert!(open("other.wav", &bytes[..14]).unwrap().is_none());
    }

    #[test]
    fn midi_stream_callbacks_read_seek_and_release_without_a_device() {
        let dir = tempfile::tempdir().unwrap();
        let path = midi::tests::write_song_and_bank(dir.path());
        let file = crate::fs::launch::open_regular_file(&path).unwrap();
        let mut status = Status::default();
        let pcm = open_pcm(
            &file,
            &path,
            std::path::Path::new(""),
            &Arc::default(),
            &mut status,
        )
        .unwrap()
        .unwrap();
        assert_eq!(status.instruments, Some(("preview.sf2".into(), None)));
        let mut info = StreamInfo {
            cookie: std::ptr::null_mut(),
            read: None,
            seek: None,
            size: None,
            close: None,
            cancel: None,
        };
        unsafe {
            assert_eq!(
                stream_open(
                    std::ptr::from_ref(pcm.as_ref()).cast_mut().cast(),
                    std::ptr::null_mut(),
                    &mut info
                ),
                0
            );
            let cookie = info.cookie;
            let size = info.size.unwrap()(cookie);
            assert_eq!(size, 960_000); // half a second and a two-second tail
            let mut first = [0u8; 16384];
            assert_eq!(
                info.read.unwrap()(cookie, first.as_mut_ptr().cast(), 16384),
                16384
            );
            assert!(first.iter().any(|&v| v != 0));
            assert_eq!(info.seek.unwrap()(cookie, 31), 31);
            let mut again = [0u8; 200];
            assert_eq!(
                info.read.unwrap()(cookie, again.as_mut_ptr().cast(), 200),
                200
            );
            assert_eq!(first[31..231], again);
            assert_eq!(info.seek.unwrap()(cookie, size), size);
            assert_eq!(
                info.read.unwrap()(cookie, again.as_mut_ptr().cast(), 200),
                0
            );
            info.cancel.unwrap()(cookie);
            assert_eq!(info.seek.unwrap()(cookie, 0), -1);
            assert_eq!(
                info.read.unwrap()(cookie, again.as_mut_ptr().cast(), 200),
                -1
            );
            // libmpv may reopen the registered URI while the old cookie still exists.
            assert_eq!(
                stream_open(
                    std::ptr::from_ref(pcm.as_ref()).cast_mut().cast(),
                    std::ptr::null_mut(),
                    &mut info
                ),
                0
            );
            assert_ne!(info.cookie, cookie);
            assert_eq!(
                info.read.unwrap()(info.cookie, again.as_mut_ptr().cast(), 200),
                200
            );
            assert_eq!(again, first[..200]);
            info.close.unwrap()(info.cookie);
            info.close.unwrap()(cookie);
        }
    }

    /// Plays a generated module through libmpv and libopenmpt with the volume at zero.
    /// Needs both libraries and an audio device: cargo test real_module_player -- --ignored
    #[test]
    #[ignore]
    fn real_module_player() {
        let dir =
            std::env::temp_dir().join(format!("filespace-module-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.mod");
        std::fs::write(&path, tracker::test_module("player test", 4)).unwrap();
        let player = Player::new(&egui::Context::default(), path, false, 0.0);
        let loaded = wait(&player, |s| {
            s.loaded && s.duration > 0.0 && s.tracker.is_some()
        });
        assert!((loaded.duration - 38.4).abs() < 0.3, "{}", loaded.duration);
        let tracker = loaded.tracker.unwrap();
        assert_eq!(tracker.info.title, "player test");
        assert_eq!((tracker.mark.order, tracker.mark.row), (0, 0));
        assert!(tracker.patterns[0].is_none() && tracker.patterns[1].is_some());
        // Rows last 120 ms: the displayed row follows the playback clock.
        player.pause(false);
        let playing = wait(&player, |s| s.position > 1.0);
        let mark = playing.tracker.unwrap().mark;
        let expected = playing.position / 0.12;
        assert!(
            (mark.row as f64 - expected).abs() < 2.0,
            "row {} at {:.2}s",
            mark.row,
            playing.position
        );
        // Seeking to the third position in the order list shows its pattern at row 0.
        player.pause(true);
        player.seek(tracker.info.order_seek(2).unwrap());
        let sought = wait(&player, |s| {
            s.tracker.as_ref().is_some_and(|t| t.mark.order == 2)
        });
        let mark = sought.tracker.unwrap().mark;
        assert_eq!((mark.pattern, mark.row), (2, 0));
        player.mute(0, true);
        let muted = wait(&player, |s| s.tracker.as_ref().is_some_and(|t| t.muted[0]));
        assert!(muted.tracker.unwrap().can_mute);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    #[ignore]
    fn real_audio_player() {
        let path = PathBuf::from(std::env::var("FILESPACE_AUDIO_TEST").unwrap());
        let player = Player::new(&egui::Context::default(), path, false, 0.0);
        wait(&player, |s| s.loaded && s.duration > 0.0);
        assert!(player.status().position < 0.1);
        player.pause(false);
        wait(&player, |s| s.position > 0.2);
        player.pause(true);
        std::thread::sleep(Duration::from_millis(150));
        let position = player.status().position;
        std::thread::sleep(Duration::from_millis(150));
        assert!((player.status().position - position).abs() < 0.05);
    }
}
