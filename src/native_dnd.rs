//! Native drag and drop with other applications on Wayland, which winit 0.30 lacks.
//!
//! A helper thread runs its own event queue on winit's `wl_display` (as smithay-clipboard
//! does) with a private `wl_pointer` (for button serials) and `wl_data_device`. Dragging a
//! [`FileDrag`] out of the window hands it to the compositor as `text/uri-list`; offers
//! dropped onto the window are delivered by [`NativeDnd::take_drops`]. Copy semantics only: Filespace never
//! deletes the sources of a drag that the target performed as a move. X11 is untouched
//! (winit already handles drops there); every failure degrades to "no native DnD".
//!
//! Mutter keeps the data devices of a client in two lists and routes a drag to just one
//! device. `get_data_device` from an unfocused client unlinks that client's previous device,
//! which would silently break smithay-clipboard's paste, so devices are only created while
//! we hold keyboard focus. Each focus-in reverses the client's list order, so on Mutter a
//! second device is created at the next focus-in: the order [ours, smithay's, ours] keeps
//! one of ours first in either direction. Until then, drops while unfocused go to
//! smithay-clipboard's device and are refused.

use crate::ui::FileDrag;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child,
};

const URI_LIST: &str = "text/uri-list";
/// Marks drags that Filespace itself started; when one comes back over the window it turns
/// into the internal drag again (folder, tab and sidebar targets).
const OWN_MIME: &str = "application/x-filespace-drag";
const BTN_LEFT: u32 = 0x110;
/// Outgoing data transfers running at once (see `wl_data_source::Event::Send`).
static SENDS: AtomicUsize = AtomicUsize::new(0);
const MAX_SENDS: usize = 8;
/// Concurrent readers of incoming URI lists, each of which can buffer MAX_OFFER_BYTES.
const MAX_READERS: usize = 4;
/// Most files taken from one incoming drop.
const MAX_DROP_PATHS: usize = 10_000;
/// Upper bound for an incoming uri list; larger offers are rejected in full.
const MAX_OFFER_BYTES: u64 = 16 << 20;

/// Threads that nobody waits for but that may still use the display (see [`join_detached`]).
static DETACHED: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Leave a thread that uses the display to end by itself. It is joined at exit, if it hasn't ended.
pub fn detach(thread: std::thread::JoinHandle<()>) {
    if let Ok(mut detached) = DETACHED.lock() {
        detached.retain(|thread| !thread.is_finished());
        detached.push(thread);
    }
}

/// Join the threads from [`detach`], so none outlives the window's display. Call from
/// `App::on_exit`. Their roundtrip returns once the compositor answers or the connection
/// fails; only a compositor that is alive but stuck can delay this (and the whole session).
pub fn join_detached() {
    let threads = DETACHED
        .lock()
        .map(|mut d| std::mem::take(&mut *d))
        .unwrap_or_default();
    for t in threads {
        let _ = t.join();
    }
}

/// Wayland drag-and-drop bridge. `None` from [`NativeDnd::new`] means "not available".
pub struct NativeDnd {
    conn: Connection,
    qh: QueueHandle<State>,
    manager: WlDataDeviceManager,
    surface: WlSurface,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    ctx: egui::Context,
    inner: Mutex<Inner>,
    /// Set when the bridge shuts down: pipe reads give up at once.
    closing: AtomicBool,
    /// Threads reading dropped uri lists; they own offers on the shared connection and are
    /// joined before the window's display goes away.
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct Inner {
    /// Serial of the left-button press currently held on our surface.
    press: Option<u32>,
    /// Our first data device, once keyboard focus allowed creating it.
    device: Option<WlDataDevice>,
    /// A native drag took over the pointer; egui still believes the button is down.
    release_pending: bool,
    /// An incoming drag is over the window.
    hovering: bool,
    /// The files of our own outgoing drag while the compositor carries it.
    own_drag: Option<OutgoingDrag>,
    /// Our own drag is over the window (restored as the internal egui drag).
    own_hover: bool,
    /// Incoming drops released since the app last looked (their uri lists are being read).
    drops_begun: Vec<(u64, f64, f64)>,
    /// Incoming drops whose files have been read, for the app ([`NativeDnd::take_drops`]).
    drops: Vec<NativeDrop>,
    next_drop: u64,
    /// Copy offers read but not finished yet: the user may still cancel the drop menu.
    held_offers: HashMap<DropOffer, WlDataOffer>,
    incoming: Vec<Incoming>,
}

struct OutgoingDrag {
    source: WlDataSource,
    files: FileDrag,
    /// The compositor has sent an event on this source or taken the pointer grab.
    observed: bool,
}

impl Inner {
    fn observe_handoff(&mut self, ctx: &egui::Context) {
        if let Some(drag) = &mut self.own_drag
            && !drag.observed
        {
            drag.observed = true;
            self.release_pending = true;
            ctx.request_repaint();
        }
    }

    fn take_live_offer(&mut self, offer: DropOffer) -> Option<WlDataOffer> {
        self.held_offers.remove(&offer).filter(Proxy::is_alive)
    }
}

enum Incoming {
    /// Surface-local (logical) pointer position of an incoming drag.
    Motion(f64, f64),
    Leave,
    /// Drop `id` released at (x, y); the app fixes its target now, before the list is read.
    DropBegin(f64, f64, u64),
    Drop(NativeDrop),
    /// Our own drag entered (with its files, which may be gone from `Inner` by the time
    /// this is injected), left or was dropped onto the window.
    OwnEnter(f64, f64, Option<FileDrag>),
    OwnLeave,
    OwnDrop(f64, f64),
}

impl Shared {
    fn reject_read(&self, id: u64, offer: &WlDataOffer, conn: &Connection, message: &'static str) {
        offer.destroy();
        let _ = conn.flush();
        self.push(Incoming::Drop(NativeDrop {
            id,
            files: Err(message),
        }));
    }

    fn push(&self, e: Incoming) {
        if let Ok(mut i) = self.inner.lock() {
            match e {
                Incoming::Motion(..) => i.hovering = !i.own_hover,
                Incoming::Leave | Incoming::DropBegin(..) => i.hovering = false,
                Incoming::Drop(_) => {}
                Incoming::OwnEnter(..) => {
                    i.observe_handoff(&self.ctx);
                    (i.own_hover, i.hovering) = (true, false);
                }
                Incoming::OwnLeave | Incoming::OwnDrop(..) => i.own_hover = false,
            }
            i.incoming.push(e);
        }
        self.ctx.request_repaint();
    }
}

impl NativeDnd {
    /// Connect to the window's Wayland display; `None` on X11, without a seat or data
    /// device manager v3, or if setup fails.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Option<NativeDnd> {
        use raw_window_handle::{
            HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
        };
        let display = match cc.display_handle().ok()?.as_raw() {
            RawDisplayHandle::Wayland(h) => h.display,
            _ => return None,
        };
        let surface = match cc.window_handle().ok()?.as_raw() {
            RawWindowHandle::Wayland(h) => h.surface,
            _ => return None,
        };
        // SAFETY: `display` is winit's live `wl_display`; it outlives the app because eframe
        // drops the app (and with it our thread, see Drop) before the event loop.
        let conn = Connection::from_backend(unsafe {
            Backend::from_foreign_display(display.as_ptr().cast())
        });
        // SAFETY: `surface` is the window's live `wl_surface` proxy; it is used only for
        // `start_drag`, called from the UI thread while the window exists.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }.ok()?;
        let surface = WlSurface::from_id(&conn, id).ok()?;
        match Self::connect(conn, surface, cc.egui_ctx.clone()) {
            Ok(dnd) => Some(dnd),
            Err(e) => {
                eprintln!("filespace: native drag and drop unavailable: {e}");
                None
            }
        }
    }

    fn connect(
        conn: Connection,
        surface: WlSurface,
        ctx: egui::Context,
    ) -> Result<NativeDnd, String> {
        let shared = Arc::new(Shared {
            ctx,
            inner: Mutex::default(),
            closing: AtomicBool::new(false),
            workers: Mutex::default(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, sh, st) = (conn.clone(), shared.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("filespace-dnd".into())
            .spawn(move || {
                let (mut queue, mut state, handles) = match setup(&c, sh) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ = tx.send(Ok(handles));
                run(&c, &mut queue, &mut state, &st);
                state.release(&c);
            })
            .map_err(|e| e.to_string())?;
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ok((qh, manager))) => Ok(NativeDnd {
                conn,
                qh,
                manager,
                surface,
                shared,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                // the thread may still be in a roundtrip; it notices the flag, releases its
                // objects and exits on its own (joining here could block the UI). It still uses
                // the display, so it is kept and joined at exit ([`join_detached`]).
                stop.store(true, Ordering::Release);
                detach(thread);
                Err("compositor did not answer".into())
            }
        }
    }

    /// Ids and release positions of incoming drops released since the last call; their files
    /// follow (with the same id) from [`Self::take_drops`], so the app fixes each target at
    /// release.
    pub fn take_drops_begun(&self, ctx: &egui::Context) -> Vec<(u64, egui::Pos2)> {
        let zoom = ctx.zoom_factor().max(0.01);
        let begun = self
            .shared
            .inner
            .lock()
            .map(|mut i| std::mem::take(&mut i.drops_begun))
            .unwrap_or_default();
        // each drop keeps the position it was released at (surface-local → egui points)
        begun
            .into_iter()
            .map(|(id, x, y)| (id, egui::pos2(x as f32 / zoom, y as f32 / zoom)))
            .collect()
    }

    /// Incoming drops whose files were read (each keeps its id, paths and held offer together).
    pub fn take_drops(&self) -> Vec<NativeDrop> {
        self.shared
            .inner
            .lock()
            .map(|mut i| std::mem::take(&mut i.drops))
            .unwrap_or_default()
    }

    /// Acknowledge a submitted drop or abandon a rejected one. The accepted URI list has
    /// already been transferred, and finishing a negotiated Copy cannot remove source files.
    pub fn settle_drop(&self, offer: DropOffer, submitted: bool) {
        let held = self
            .shared
            .inner
            .lock()
            .ok()
            .and_then(|mut i| i.take_live_offer(offer));
        if let Some(o) = held {
            if submitted
                && o.data::<OfferData>()
                    .is_some_and(|d| d.action.load(Ordering::Acquire) == DndAction::Copy.bits())
            {
                o.finish();
            }
            o.destroy();
            let _ = self.conn.flush();
        }
    }

    /// Call once per frame: when a file drag leaves the window with the button held, hand
    /// it to the compositor so other applications can receive it.
    pub fn update(&self, ctx: &egui::Context) {
        let Some(drag) = egui::DragAndDrop::payload::<FileDrag>(ctx) else {
            return;
        };
        let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
        if !down || pos.is_none_or(|p| ctx.content_rect().contains(p)) || drag.paths.is_empty() {
            return;
        }
        let Some((serial, device)) = self
            .shared
            .inner
            .lock()
            .ok()
            .and_then(|i| Some((i.press?, i.device.clone()?)))
        else {
            return;
        };
        let payload = Arc::new(Payload::new(&drag.paths));
        let Ok(mut inner) = self.shared.inner.lock() else {
            return;
        };
        // Encoding a large selection can outlast the implicit button grab.
        if inner.press != Some(serial) {
            return;
        }
        let source = self.manager.create_data_source(&self.qh, payload);
        for mime in Payload::MIMES {
            source.offer(mime.into());
        }
        source.offer(OWN_MIME.into());
        source.set_actions(DndAction::Copy);
        // recorded before the drag starts: a compositor that cancels at once clears it again
        inner.press = None;
        inner.own_drag = Some(OutgoingDrag {
            source: source.clone(),
            files: (*drag).clone(),
            observed: false,
        });
        device.start_drag(Some(&source), &self.surface, None, serial);
        drop(inner);
        let _ = self.conn.flush();
        ctx.request_repaint();
    }

    /// Feed native events into egui (call from `App::raw_input_hook`): releases the button
    /// the compositor grabbed for an outgoing drag and turns incoming drags into pointer
    /// motion and `hovered_files` (their files come from [`Self::take_drops`]).
    pub fn inject(&self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Ok(mut inner) = self.shared.inner.lock() else {
            return;
        };
        let zoom = ctx.zoom_factor().max(0.01);
        let to_pos = |x: f64, y: f64| egui::pos2(x as f32 / zoom, y as f32 / zoom);
        let (latest, modifiers) = ctx.input(|i| (i.pointer.latest_pos(), i.modifiers));
        if std::mem::take(&mut inner.release_pending) {
            egui::DragAndDrop::clear_payload(ctx);
            let pos = latest.unwrap_or_default();
            raw.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            });
            raw.events.push(egui::Event::PointerGone);
            // the queued events wait a pass: a drag that already came back must not have its
            // restored payload seen together with this synthetic release (it'd drop at once)
            if !inner.incoming.is_empty() {
                ctx.request_repaint();
                return;
            }
        }
        for e in std::mem::take(&mut inner.incoming) {
            match e {
                Incoming::Motion(x, y) => raw.events.push(egui::Event::PointerMoved(to_pos(x, y))),
                Incoming::Leave => raw.events.push(egui::Event::PointerGone),
                Incoming::DropBegin(x, y, id) => {
                    inner.drops_begun.push((id, x, y));
                    raw.events.push(egui::Event::PointerMoved(to_pos(x, y)))
                }
                Incoming::Drop(drop) => {
                    // A late read must not move the pointer or end a newer drag.
                    // not egui's `dropped_files`: that would merge overlapping drops
                    inner.drops.push(drop);
                }
                Incoming::OwnEnter(x, y, drag) => {
                    if let Some(d) = drag {
                        egui::DragAndDrop::set_payload(ctx, d);
                    }
                    raw.events.push(egui::Event::PointerMoved(to_pos(x, y)));
                }
                Incoming::OwnLeave => {
                    egui::DragAndDrop::clear_payload(ctx);
                    raw.events.push(egui::Event::PointerGone);
                }
                Incoming::OwnDrop(x, y) => {
                    // the restored payload is dropped by the usual targets on this release
                    let pos = to_pos(x, y);
                    raw.events.push(egui::Event::PointerMoved(pos));
                    raw.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers,
                    });
                }
            }
        }
        if inner.hovering {
            raw.hovered_files = vec![egui::HoveredFile {
                path: None,
                mime: URI_LIST.into(),
            }];
        }
    }
}

impl Drop for NativeDnd {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shared.closing.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // after the event thread: it can't start new workers any more
        let workers = self
            .shared
            .workers
            .lock()
            .map(|mut w| std::mem::take(&mut *w))
            .unwrap_or_default();
        for w in workers {
            let _ = w.join();
        }
        if let Ok(mut inner) = self.shared.inner.lock()
            && let Some(drag) = inner.own_drag.take()
            && drag.source.is_alive()
        {
            drag.source.destroy();
        }
        // drops still waiting for the user end as cancelled
        let held = self
            .shared
            .inner
            .lock()
            .map(|mut i| std::mem::take(&mut i.held_offers))
            .unwrap_or_default();
        for (_, o) in held {
            o.destroy();
        }
        let _ = self.conn.flush();
    }
}

/// Result of reading the URI list for a release from [`NativeDnd::take_drops_begun`].
#[derive(Debug)]
pub struct NativeDrop {
    pub id: u64,
    pub files: Result<DroppedFiles, &'static str>,
}

#[derive(Debug)]
pub struct DroppedFiles {
    pub paths: Vec<PathBuf>,
    pub moved: bool,
    pub offer: Option<DropOffer>,
}

/// A dropped copy offer held open until the app decides (see [`NativeDnd::settle_drop`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DropOffer(u64);

// ------------------------------------------------------------------------- outgoing data

/// The serialized forms of an outgoing drag.
struct Payload {
    uri_list: Vec<u8>,
    gnome: Vec<u8>,
    plain: Vec<u8>,
}

impl Payload {
    const MIMES: [&str; 4] = [
        URI_LIST,
        "x-special/gnome-copied-files",
        "text/plain;charset=utf-8",
        "text/plain",
    ];

    fn new(paths: &[PathBuf]) -> Payload {
        let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
        let plain: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        Payload {
            uri_list: uris
                .iter()
                .map(|u| format!("{u}\r\n"))
                .collect::<String>()
                .into_bytes(),
            gnome: format!("copy\n{}", uris.join("\n")).into_bytes(),
            plain: plain.join("\n").into_bytes(),
        }
    }

    fn for_mime(&self, mime: &str) -> Option<&[u8]> {
        match mime {
            URI_LIST => Some(&self.uri_list[..]),
            "x-special/gnome-copied-files" => Some(&self.gnome[..]),
            "text/plain;charset=utf-8" | "text/plain" => Some(&self.plain[..]),
            OWN_MIME => Some(&[]),
            _ => None,
        }
    }
}

/// Switch `fd` to non-blocking mode so pipe I/O can be bounded by a deadline.
fn set_nonblocking(fd: &impl AsRawFd) -> bool {
    // SAFETY: plain fcntl calls on a descriptor we own for the duration of the call.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

/// Wait until `fd` is ready for `events` or `deadline` passes.
fn wait_fd(fd: &impl AsRawFd, events: libc::c_short, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return false;
    }
    let mut fds = [libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    }];
    // SAFETY: `fds` is a valid array of one initialized pollfd for the duration of the call.
    // short slices: callers re-check their shutdown flag between waits
    let n = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            1,
            left.as_millis().clamp(1, 100) as libc::c_int,
        )
    };
    n >= 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
}

/// Write `data` to a pipe the receiver gave us; gives up after 10 s so a stalled receiver
/// can't keep the thread forever.
fn write_pipe(fd: OwnedFd, data: &[u8]) {
    let mut f = std::fs::File::from(fd);
    if !set_nonblocking(&f) {
        return;
    }
    let (mut rest, deadline) = (data, Instant::now() + Duration::from_secs(10));
    while !rest.is_empty() && Instant::now() < deadline {
        match f.write(rest) {
            Ok(0) => break,
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_fd(&f, libc::POLLOUT, deadline) {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// Read a complete offer within the byte and time limits.
fn read_pipe(
    r: &mut std::io::PipeReader,
    limit: u64,
    closing: &AtomicBool,
) -> Result<Vec<u8>, &'static str> {
    if !set_nonblocking(r) {
        return Err("Could not read the dropped files");
    }
    let (mut buf, mut chunk, deadline) = (
        Vec::new(),
        [0u8; 16384],
        Instant::now() + Duration::from_secs(10),
    );
    loop {
        if closing.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err("Could not read the dropped files");
        }
        match r.read(&mut chunk) {
            Ok(0) => return Ok(buf),
            Ok(n) => {
                if buf.len() as u64 + n as u64 > limit {
                    return Err("Dropped file list exceeds the byte limit");
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_fd(r, libc::POLLIN, deadline) {
                    return Err("Could not read the dropped files");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err("Could not read the dropped files"),
        }
    }
}

// ------------------------------------------------------------------------- wayland thread

struct State {
    shared: Arc<Shared>,
    seat: WlSeat,
    manager: WlDataDeviceManager,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    devices: Vec<WlDataDevice>,
    /// 2 on Mutter (see the module docs), else 1.
    max_devices: usize,
    /// The offer of the drag currently over the window, and whether we accepted it.
    offer: Option<(WlDataOffer, bool)>,
    /// Last incoming-drag position (surface-local, logical pixels).
    pos: (f64, f64),
    /// The current offer was dropped; the following `leave` must not destroy it.
    dropped: bool,
    /// The current offer is our own drag coming back.
    own: bool,
}

impl State {
    /// Release the input devices and data devices so no further events queue up for them
    /// once nobody dispatches this queue.
    fn release(&mut self, conn: &Connection) {
        if let Some((offer, _)) = self.offer.take() {
            offer.destroy();
        }
        if let Some(p) = self.pointer.take()
            && p.version() >= 3
        {
            p.release();
        }
        if let Some(k) = self.keyboard.take()
            && k.version() >= 3
        {
            k.release();
        }
        for d in self.devices.drain(..) {
            d.release();
        }
        if let Ok(mut i) = self.shared.inner.lock() {
            i.device = None;
        }
        let _ = conn.flush();
    }
}

#[derive(Default)]
struct OfferData {
    mimes: Mutex<Vec<String>>,
    /// Last `DndAction` bits chosen by the compositor.
    action: AtomicU32,
}

type Handles = (QueueHandle<State>, WlDataDeviceManager);

fn setup(
    conn: &Connection,
    shared: Arc<Shared>,
) -> Result<(EventQueue<State>, State, Handles), String> {
    let (globals, mut queue) = registry_queue_init::<State>(conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let manager: WlDataDeviceManager = globals
        .bind(&qh, 3..=3, ())
        .map_err(|e| format!("wl_data_device_manager v3: {e}"))?;
    let seat: WlSeat = globals
        .bind(&qh, 1..=5, ())
        .map_err(|e| format!("wl_seat: {e}"))?;
    let mutter = globals
        .contents()
        .with_list(|l| l.iter().any(|g| g.interface == "gtk_shell1"));
    let mut state = State {
        shared,
        seat,
        manager: manager.clone(),
        pointer: None,
        keyboard: None,
        devices: Vec::new(),
        max_devices: if mutter { 2 } else { 1 },
        offer: None,
        pos: (0.0, 0.0),
        dropped: false,
        own: false,
    };
    // delivers the seat capabilities; pointer and keyboard are created once the seat has them
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    Ok((queue, state, (qh, manager)))
}

/// Dispatch our queue until `stop` is set. Polls with a timeout instead of blocking so the
/// thread exits before winit closes the display.
fn run(conn: &Connection, queue: &mut EventQueue<State>, state: &mut State, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        if queue.dispatch_pending(state).is_err() {
            return;
        }
        let _ = conn.flush();
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: `fds` is a valid array of one initialized pollfd for the duration of the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) };
        if n > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return,
            }
        } else if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return;
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: <WlDataDeviceManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            // a capability that goes away takes its object with it; get a new one when it returns
            if !caps.contains(wl_seat::Capability::Pointer) {
                if let Some(p) = state.pointer.take()
                    && p.version() >= 3
                {
                    p.release();
                }
                if let Ok(mut i) = state.shared.inner.lock() {
                    i.press = None;
                }
            } else if state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if !caps.contains(wl_seat::Capability::Keyboard) {
                if let Some(k) = state.keyboard.take()
                    && k.version() >= 3
                {
                    k.release();
                }
            } else if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Ok(mut i) = state.shared.inner.lock() else {
            return;
        };
        match event {
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: WEnum::Value(s),
                ..
            } => {
                // An ignored start_drag has no terminal event. A real button event
                // without a pointer leave or source event means the grab was not taken.
                if i.own_drag.as_ref().is_some_and(|d| !d.observed)
                    && let Some(drag) = i.own_drag.take()
                {
                    drag.source.destroy();
                    i.release_pending = false;
                }
                i.press = (s == wl_pointer::ButtonState::Pressed).then_some(serial);
            }
            wl_pointer::Event::Leave { .. } => {
                i.press = None;
                i.observe_handoff(&state.shared.ctx);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // focused: creating a device cannot unlink another one (see the module docs)
        if matches!(event, wl_keyboard::Event::Enter { .. })
            && state.devices.len() < state.max_devices
        {
            let device = state.manager.get_data_device(&state.seat, qh, ());
            if let Ok(mut i) = state.shared.inner.lock() {
                i.device.get_or_insert_with(|| device.clone());
            }
            state.devices.push(device);
        }
    }
}

impl Dispatch<WlDataSource, Arc<Payload>> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        payload: &Arc<Payload>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Ok(mut i) = state.shared.inner.lock()
            && i.own_drag.as_ref().is_some_and(|d| &d.source == source)
        {
            i.observe_handoff(&state.shared.ctx);
        }
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                // a destination may ask again and again during one drag: share the payload and
                // cap concurrent transfers (excess requests just get their pipe closed)
                if SENDS.fetch_add(1, Ordering::AcqRel) >= MAX_SENDS {
                    SENDS.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
                let payload = payload.clone();
                let spawned = std::thread::Builder::new()
                    .name("filespace-dnd-send".into())
                    .spawn(move || {
                        write_pipe(fd, payload.for_mime(&mime_type).unwrap_or_default());
                        SENDS.fetch_sub(1, Ordering::AcqRel);
                    });
                if spawned.is_err() {
                    SENDS.fetch_sub(1, Ordering::AcqRel);
                }
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                if source.is_alive() {
                    source.destroy();
                }
                if let Ok(mut i) = state.shared.inner.lock()
                    && i.own_drag.as_ref().is_some_and(|d| &d.source == source)
                {
                    i.own_drag = None;
                    if matches!(event, wl_data_source::Event::Cancelled) && i.own_hover {
                        i.own_hover = false;
                        i.incoming.push(Incoming::OwnLeave);
                        state.shared.ctx.request_repaint();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, OfferData> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                // only the types Filespace reads are kept (a source may advertise any number)
                if (mime_type == URI_LIST || mime_type == OWN_MIME)
                    && let Ok(mut m) = data.mimes.lock()
                    && !m.contains(&mime_type)
                {
                    m.push(mime_type);
                }
            }
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(a),
            } => data.action.store(a.bits(), Ordering::Release),
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial, x, y, id, ..
            } => {
                if let Some((old, _)) = state.offer.take() {
                    old.destroy();
                }
                state.dropped = false;
                state.own = false;
                state.pos = (x, y);
                if let Some(offer) = id {
                    let has = |mime: &str| {
                        offer.data::<OfferData>().is_some_and(|d| {
                            d.mimes.lock().is_ok_and(|m| m.iter().any(|m| m == mime))
                        })
                    };
                    let files = has(URI_LIST);
                    let own_drag = if has(OWN_MIME) {
                        state
                            .shared
                            .inner
                            .lock()
                            .ok()
                            .and_then(|i| i.own_drag.as_ref().map(|d| d.files.clone()))
                    } else {
                        None
                    };
                    if let Some(drag) = own_drag {
                        offer.accept(serial, Some(OWN_MIME.into()));
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                        state.offer = Some((offer, true));
                        state.own = true;
                        state.shared.push(Incoming::OwnEnter(x, y, Some(drag)));
                        return;
                    }
                    if files {
                        offer.accept(serial, Some(URI_LIST.into()));
                        offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    } else {
                        offer.accept(serial, None);
                    }
                    state.offer = Some((offer, files));
                    if files {
                        state.shared.push(Incoming::Motion(x, y));
                    }
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                state.pos = (x, y);
                if state.offer.as_ref().is_some_and(|(_, ok)| *ok) {
                    state.shared.push(Incoming::Motion(x, y));
                }
            }
            wl_data_device::Event::Leave => {
                let accepted = state.offer.as_ref().is_some_and(|(_, ok)| *ok);
                if let Some((offer, _)) = state.offer.take() {
                    offer.destroy();
                }
                if accepted && !std::mem::take(&mut state.dropped) {
                    state.shared.push(if state.own {
                        Incoming::OwnLeave
                    } else {
                        Incoming::Leave
                    });
                }
                state.dropped = false;
                state.own = false;
            }
            wl_data_device::Event::Drop => {
                let Some((offer, accepted)) = state.offer.take() else {
                    return;
                };
                if !accepted {
                    offer.destroy();
                    return;
                }
                state.dropped = true;
                if state.own {
                    // the files are already ours: finish (when an action was negotiated) and let
                    // the internal drop targets handle it
                    if offer
                        .data::<OfferData>()
                        .is_some_and(|d| d.action.load(Ordering::Acquire) != 0)
                    {
                        offer.finish();
                    }
                    offer.destroy();
                    let _ = conn.flush();
                    state
                        .shared
                        .push(Incoming::OwnDrop(state.pos.0, state.pos.1));
                    return;
                }
                let id = state.shared.inner.lock().map(|mut i| {
                    i.next_drop += 1;
                    i.next_drop
                });
                let id = id.unwrap_or_default();
                state
                    .shared
                    .push(Incoming::DropBegin(state.pos.0, state.pos.1, id));
                receive_drop(conn.clone(), offer, id, state.shared.clone());
            }
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferData::default())]);
}

/// Read a dropped URI list and hand its negotiated Copy offer to the app for settlement.
fn receive_drop(conn: Connection, offer: WlDataOffer, id: u64, shared: Arc<Shared>) {
    let mut workers = shared.workers.lock().unwrap();
    workers.retain(|t| !t.is_finished());
    if workers.len() >= MAX_READERS {
        shared.reject_read(id, &offer, &conn, "Too many drops in progress");
        return;
    }
    let Ok((mut reader, writer)) = std::io::pipe() else {
        shared.reject_read(id, &offer, &conn, "Could not read the dropped files");
        return;
    };
    offer.receive(URI_LIST.into(), writer.as_fd());
    let _ = conn.flush();
    drop(writer);
    let sh = shared.clone();
    let worker_offer = offer.clone();
    let worker_conn = conn.clone();
    let worker = std::thread::Builder::new()
        .name("filespace-dnd-read".into())
        .spawn(move || {
            let offer = worker_offer;
            let received = read_pipe(&mut reader, MAX_OFFER_BYTES, &sh.closing);
            let action = offer
                .data::<OfferData>()
                .map_or(0, |d| d.action.load(Ordering::Acquire));
            let moved = action == DndAction::Move.bits();
            let paths = match received.and_then(|buf| {
                if action == 0 {
                    Ok(Vec::new())
                } else {
                    parse_uri_list(&buf)
                }
            }) {
                Ok(paths) => paths,
                Err(message) => {
                    sh.reject_read(id, &offer, &worker_conn, message);
                    return;
                }
            };
            // Only a negotiated Copy can be acknowledged at submission. Finishing a Move
            // would let the source delete its files while Filespace still needs them.
            let held = if !paths.is_empty()
                && action == DndAction::Copy.bits()
                && !sh.closing.load(Ordering::Acquire)
            {
                sh.inner.lock().ok().map(|mut i| {
                    i.held_offers.insert(DropOffer(id), offer.clone());
                    DropOffer(id)
                })
            } else {
                None
            };
            if held.is_none() {
                offer.destroy();
                let _ = worker_conn.flush();
            }
            sh.push(Incoming::Drop(NativeDrop {
                id,
                files: Ok(DroppedFiles {
                    paths,
                    moved,
                    offer: held,
                }),
            }));
        });
    match worker {
        Ok(worker) => workers.push(worker),
        Err(_) => shared.reject_read(id, &offer, &conn, "Could not read the dropped files"),
    }
}

// ------------------------------------------------------------------------- file URIs

/// `file://` URI of an absolute path, percent-encoding every byte but unreserved ones and `/`.
pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Path of a local `file:` URI (empty, `localhost` or no authority); `None` otherwise.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    // schemes are case-insensitive (RFC 3986 §3.1)
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    if rest.contains(['#', '?']) {
        return None;
    }
    let path = match rest.strip_prefix("//") {
        Some(auth) => {
            let slash = auth.find('/')?;
            let host = &auth[..slash];
            if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
                return None;
            }
            &auth[slash..]
        }
        None if rest.starts_with('/') => rest,
        None => return None,
    };
    let bytes = crate::fs::clipboard::percent_decode(path);
    if bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// Local paths of a `text/uri-list` body (RFC 2483: CRLF lines, `#` comments).
pub fn parse_uri_list(data: &[u8]) -> Result<Vec<PathBuf>, &'static str> {
    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let path = std::str::from_utf8(line)
            .ok()
            .and_then(uri_to_path)
            .ok_or("Drop contains an invalid or non-local file URI")?;
        if seen.insert(path.clone()) {
            if paths.len() == MAX_DROP_PATHS {
                return Err("Too many files in one drop");
            }
            paths.push(path);
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_settlement_leaves_a_later_offer_alone() {
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let dead = WlDataOffer::inert(conn.backend().downgrade());
        let mut inner = Inner::default();
        inner.held_offers.insert(DropOffer(2), dead);

        assert!(inner.take_live_offer(DropOffer(1)).is_none());
        assert!(inner.held_offers.contains_key(&DropOffer(2)));
        assert!(inner.take_live_offer(DropOffer(2)).is_none());
        assert!(inner.held_offers.is_empty());
    }

    #[test]
    fn reader_limit_reports_the_rejected_drop() {
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let offer = WlDataOffer::inert(conn.backend().downgrade());
        // Hold the readers until receive_drop has checked the limit.
        let (release, wait) = crossbeam_channel::bounded::<()>(0);
        let workers = (0..MAX_READERS)
            .map(|_| {
                let wait = wait.clone();
                std::thread::spawn(move || {
                    let _ = wait.recv();
                })
            })
            .collect();
        let shared = Arc::new(Shared {
            ctx: egui::Context::default(),
            inner: Mutex::default(),
            closing: AtomicBool::new(false),
            workers: Mutex::new(workers),
        });

        receive_drop(conn, offer, 5, shared.clone());
        drop(release);
        for worker in shared.workers.lock().unwrap().drain(..) {
            worker.join().unwrap();
        }
        let inner = shared.inner.lock().unwrap();
        assert!(matches!(
            inner.incoming.as_slice(),
            [Incoming::Drop(NativeDrop {
                id: 5,
                files: Err("Too many drops in progress")
            })]
        ));
        assert!(inner.held_offers.is_empty());
    }

    #[test]
    fn uri_lists_are_deduplicated_and_capped() {
        assert_eq!(
            parse_uri_list(b"file:///a\r\nfile:///a\r\nfile:///b\r\n").unwrap(),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
        let mut many: String = (0..MAX_DROP_PATHS)
            .map(|i| format!("file:///f{i}\n"))
            .collect();
        assert_eq!(
            parse_uri_list(many.as_bytes()).unwrap().len(),
            MAX_DROP_PATHS
        );
        many.push_str("file:///extra\n");
        assert_eq!(
            parse_uri_list(many.as_bytes()),
            Err("Too many files in one drop")
        );
    }

    #[test]
    fn read_pipe_rejects_overflow_and_accepts_exact_limit() {
        let (mut r, mut w) = std::io::pipe().unwrap();
        w.write_all(b"file:///a\nfile:///home/u/report.pdf\n")
            .unwrap();
        drop(w);
        assert_eq!(
            read_pipe(&mut r, 20, &AtomicBool::new(false)),
            Err("Dropped file list exceeds the byte limit")
        );
        let (mut r, mut w) = std::io::pipe().unwrap();
        w.write_all(b"file:///a\n").unwrap();
        drop(w);
        assert_eq!(
            read_pipe(&mut r, 10, &AtomicBool::new(false)).unwrap(),
            b"file:///a\n"
        );
    }

    #[test]
    fn full_size_offer_requires_eof_at_the_byte_limit() {
        for extra in [0, 1] {
            let (mut reader, mut writer) = std::io::pipe().unwrap();
            let sender = std::thread::spawn(move || {
                std::io::copy(
                    &mut std::io::repeat(b'x').take(MAX_OFFER_BYTES + extra),
                    &mut writer,
                )
                .unwrap();
            });
            let result = read_pipe(&mut reader, MAX_OFFER_BYTES, &AtomicBool::new(false));
            drop(reader);
            sender.join().unwrap();
            assert_eq!(
                result.map(|bytes| bytes.len() as u64),
                if extra == 0 {
                    Ok(MAX_OFFER_BYTES)
                } else {
                    Err("Dropped file list exceeds the byte limit")
                }
            );
        }
    }

    #[test]
    fn uri_round_trip() {
        let odd = PathBuf::from(OsString::from_vec(b"/tmp/bad\xff\xfe name".to_vec()));
        for p in [
            PathBuf::from("/home/u/My Files/a b.txt"),
            PathBuf::from("/tmp/100% done#1?.txt"),
            PathBuf::from("/tmp/ünï cödé/日本.png"),
            PathBuf::from("/tmp/a+b=c&d;e,f'g(h)"),
            odd,
        ] {
            let uri = file_uri(&p);
            assert!(
                uri.is_ascii() && !uri.contains(' ') && !uri[7..].contains(['#', '?']),
                "{uri}"
            );
            assert_eq!(uri_to_path(&uri).as_deref(), Some(p.as_path()));
        }
        assert_eq!(file_uri(Path::new("/a b/%")), "file:///a%20b/%25");
    }

    #[test]
    fn uri_forms() {
        assert_eq!(uri_to_path("file:///x/y"), Some("/x/y".into()));
        assert_eq!(uri_to_path("file://localhost/x%20y"), Some("/x y".into()));
        assert_eq!(uri_to_path("file:/x/y"), Some("/x/y".into()));
        assert_eq!(uri_to_path("file:///x/y#frag"), None);
        assert_eq!(uri_to_path("file:///x/y?q"), None);
        assert_eq!(uri_to_path("file:///x%23y%3Fz"), Some("/x#y?z".into()));
        assert_eq!(uri_to_path("file:///x/%zz%4"), Some("/x/%zz%4".into()));
        assert_eq!(uri_to_path("file://otherhost/x"), None);
        assert_eq!(uri_to_path("https://example.com/x"), None);
        assert_eq!(uri_to_path("file:relative"), None);
        assert_eq!(uri_to_path("File:///x/y"), Some("/x/y".into()));
        assert_eq!(uri_to_path("FILE:///x/y"), Some("/x/y".into()));
        assert_eq!(uri_to_path("files:///x/y"), None);
    }

    #[test]
    fn uri_list_parsing() {
        let body = b"# a comment\r\nfile:///a%20b\r\n\r\nfile:///c\nfile:///d%23e\r\n";
        assert_eq!(
            parse_uri_list(body).unwrap(),
            vec![PathBuf::from("/a b"), "/c".into(), "/d#e".into()]
        );
        assert!(parse_uri_list(b"").unwrap().is_empty());
        // Malformed input must not be rewritten into another local filename.
        for invalid in [
            b"file:///bad\xffname".as_slice(),
            b"file:///bad%00name",
            b"https://example.com/",
            b"file:///u/C#/x",
            b"file:///u/a?b",
        ] {
            assert!(parse_uri_list(&[b"file:///valid\n", invalid].concat()).is_err());
        }
    }

    #[test]
    fn payload_formats() {
        let p = Payload::new(&[PathBuf::from("/a b"), PathBuf::from("/c")]);
        assert_eq!(
            p.for_mime(URI_LIST),
            Some(&b"file:///a%20b\r\nfile:///c\r\n"[..])
        );
        assert_eq!(
            p.for_mime("x-special/gnome-copied-files"),
            Some(&b"copy\nfile:///a%20b\nfile:///c"[..])
        );
        assert_eq!(p.for_mime("text/plain"), Some(&b"/a b\n/c"[..]));
        assert_eq!(p.for_mime("image/png"), None);
        assert_eq!(
            parse_uri_list(&p.uri_list).unwrap(),
            vec![PathBuf::from("/a b"), "/c".into()]
        );
    }
}
