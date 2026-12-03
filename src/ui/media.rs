//! Embedded libmpv player. The engine and software renderer live entirely on a worker;
//! only bounded egui textures and status cross into the UI. libmpv is loaded at runtime
//! so machines without it retain all other inspector functionality.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
pub struct Status {
    pub texture: Option<egui::TextureHandle>,
    pub position: f64,
    pub duration: f64,
    pub loaded: bool,
    pub eof: bool,
    pub error: Option<String>,
}

enum Command {
    Pause(bool),
    Seek(f64),
    Volume(f64),
}

pub struct Player {
    tx: crossbeam_channel::Sender<Command>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
}

impl Player {
    #[allow(dead_code)] // GPUI and integration tests use automatic decoder threading.
    pub fn new(ctx: &egui::Context, path: PathBuf, playing: bool, volume: f64) -> Self {
        Self::with_decoder_threads(ctx, path, playing, volume, 0, true)
    }
    /// Frontend-specific software decode budget. Zero keeps libmpv's automatic choice.
    /// Measure both active and retained RAM: a smaller decode queue does not guarantee
    /// lower idle memory with every renderer/allocator combination.
    pub fn with_decoder_threads(
        ctx: &egui::Context,
        path: PathBuf,
        playing: bool,
        volume: f64,
        decoder_threads: usize,
        video: bool,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let status = Arc::new(Mutex::new(Status::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (out, cancelled, ctx) = (status.clone(), stop.clone(), ctx.clone());
        let failed = status.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("inspector-player".into())
            .spawn(move || {
                // Selection can change several times while an arrow key is held.
                std::thread::sleep(Duration::from_millis(35));
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                if let Err(error) = run(
                    &ctx,
                    path,
                    StartOptions {
                        playing,
                        volume,
                        decoder_threads,
                        video,
                    },
                    rx,
                    &out,
                    &cancelled,
                ) {
                    out.lock().unwrap_or_else(|e| e.into_inner()).error = Some(error);
                    crate::ui::wake::request(&ctx);
                }
            })
        {
            failed.lock().unwrap().error = Some(format!("Could not start player: {e}"));
        }
        Self { tx, status, stop }
    }
    #[cfg(test)]
    pub(super) fn with_test_status(status: Status) -> Self {
        Self {
            tx: crossbeam_channel::unbounded().0,
            status: Arc::new(Mutex::new(status)),
            stop: Default::default(),
        }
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
    pub fn volume(&self, volume: f64) {
        let _ = self.tx.send(Command::Volume(volume));
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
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
    fn new(options: StartOptions) -> Result<Self, String> {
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
        for (name, value) in [
            ("config", "no"),
            ("terminal", "no"),
            ("vo", "libmpv"),
            ("vid", if options.video { "auto" } else { "no" }),
            ("idle", "yes"),
            ("keep-open", "yes"),
            ("audio-display", "no"),
            // Frame threading retains full-resolution surfaces despite the smaller
            // rendered preview. Let each frontend choose its measured memory budget.
            ("vd-lavc-threads", &options.decoder_threads.to_string()),
            ("ytdl", "no"),
            ("load-scripts", "no"),
            ("input-default-bindings", "no"),
            ("pause", if options.playing { "no" } else { "yes" }),
            ("volume", &options.volume.to_string()),
        ] {
            let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
            let result = unsafe { (engine.api.option)(handle, name.as_ptr(), value.as_ptr()) };
            if result < 0 {
                return Err(format!(
                    "Could not configure player ({})",
                    name.to_string_lossy()
                ));
            }
        }
        // headless tests and automation: COCKPIT_MPV_AO=null plays silently on a running clock
        if let Some(ao) = std::env::var("COCKPIT_MPV_AO")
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

struct StartOptions {
    video: bool,
    playing: bool,
    volume: f64,
    decoder_threads: usize,
}

fn run(
    ctx: &egui::Context,
    path: PathBuf,
    options: StartOptions,
    rx: crossbeam_channel::Receiver<Command>,
    output: &Mutex<Status>,
    stop: &AtomicBool,
) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    // Keep this descriptor alive until after the engine is destroyed; this also prevents
    // file replacement races and prevents opening a FIFO disguised as a media file.
    let file = crate::fs::launch::open_regular_file(&path)
        .map_err(|e| format!("Cannot open media: {e}"))?;
    let engine = Engine::new(options)?;
    let input = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()).as_bytes()).unwrap();
    engine.command(&[c"loadfile", &input])?;
    let mut status = Status::default();
    let mut aspect = 16.0 / 9.0;
    let mut texture: Option<egui::TextureHandle> = None;
    while !stop.load(Ordering::Acquire) {
        for command in rx.try_iter() {
            match command {
                Command::Pause(paused) => {
                    engine.command(&[c"set", c"pause", if paused { c"yes" } else { c"no" }])?
                }
                Command::Seek(seconds) => {
                    let seconds = CString::new(seconds.max(0.0).to_string()).unwrap();
                    engine.command(&[c"seek", &seconds, c"absolute+exact"])?;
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
                8 => status.loaded = true, // MPV_EVENT_FILE_LOADED
                7 if !event.data.is_null() => {
                    let end = unsafe { &*event.data.cast::<EndFile>() };
                    if end.reason == 4 {
                        status.error =
                            Some("Cannot play this file (unsupported or damaged media)".into());
                    }
                }
                22 if !event.data.is_null() => {
                    // MPV_EVENT_PROPERTY_CHANGE
                    let p = unsafe { &*event.data.cast::<Property>() };
                    if p.data.is_null() {
                        continue;
                    }
                    if p.format == 5 {
                        let value = unsafe { *p.data.cast::<f64>() };
                        if value.is_finite() {
                            match event.userdata {
                                1 => status.position = value.max(0.0),
                                2 => status.duration = value.max(0.0),
                                4 if value > 0.0 => aspect = value.clamp(0.1, 10.0),
                                _ => {}
                            }
                        }
                    } else if p.format == 3 && event.userdata == 3 {
                        status.eof = unsafe { *p.data.cast::<c_int>() != 0 };
                    }
                }
                _ if event.error < 0 => {
                    status.error = Some("The player could not complete that action".into())
                }
                _ => {}
            }
        }
        if !engine.renderer.is_null()
            && unsafe { (engine.api.render_update)(engine.renderer) } & 1 != 0
        {
            // Bound software conversion and upload cost independently of source resolution.
            let width = (640.0_f64 * aspect).min(960.0).round() as usize;
            let height = (width as f64 / aspect).round().max(1.0) as usize;
            let mut size = [width as c_int, height as c_int];
            let mut stride = width * 4;
            let mut pixels = vec![0u8; stride * height];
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
            let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &pixels);
            if let Some(t) = &mut texture {
                t.set(image, egui::TextureOptions::LINEAR);
            } else {
                texture =
                    Some(ctx.load_texture("inspector-player", image, egui::TextureOptions::LINEAR));
            }
            status.texture = texture.clone();
            changed = true;
        }
        if changed {
            *output.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
            crate::ui::wake::request(ctx);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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

    /// COCKPIT_PLAYER_TEST=/path/to/video.mp4 cargo test real_embedded_player -- --ignored
    #[test]
    #[ignore]
    fn real_embedded_player() {
        let path = PathBuf::from(std::env::var("COCKPIT_PLAYER_TEST").unwrap());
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
    /// COCKPIT_PLAYER_TEST=/path/to/60fps.mp4 COCKPIT_MIN_VIDEO_FPS=50 cargo test --release
    /// real_video_frame_cadence -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_video_frame_cadence() {
        let path = PathBuf::from(std::env::var("COCKPIT_PLAYER_TEST").unwrap());
        let minimum: f64 = std::env::var("COCKPIT_MIN_VIDEO_FPS")
            .unwrap()
            .parse()
            .unwrap();
        let ctx = egui::Context::default();
        let player = Player::with_decoder_threads(&ctx, path, true, 0., 4, true);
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
    #[ignore]
    fn real_audio_player() {
        let path = PathBuf::from(std::env::var("COCKPIT_AUDIO_TEST").unwrap());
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
