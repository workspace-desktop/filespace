//! Runs the window, and gives Ctrl+C, Ctrl+X and Ctrl+V back.
//!
//! egui keeps these keys for text: it turns them into events that say nothing about Shift and
//! Alt, and drops Ctrl+V if the clipboard has no text, as after copying files. So each press is
//! preceded by one of a key that no keyboard has, which egui passes on in its place among the
//! others, and [`return_keys`] turns it into the key that was meant.

use std::collections::HashMap;
use std::sync::Mutex;

use eframe::UserEvent;
use egui::{Event, Key, Vec2};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{
    Key as WinitKey, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey,
};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::platform::wayland::EventLoopExtWayland;
use winit::platform::x11::ActiveEventLoopExtX11;
use winit::window::WindowId;

/// The keys that egui keeps, and what stands in for them.
const KEPT: [(Key, KeyCode, NamedKey, Key); 3] = [
    (Key::C, KeyCode::KeyC, NamedKey::F33, Key::F33),
    (Key::X, KeyCode::KeyX, NamedKey::F34, Key::F34),
    (Key::V, KeyCode::KeyV, NamedKey::F35, Key::F35),
];

/// [`eframe::run_native`], which sees every key first.
pub fn run(
    name: &str,
    mut options: eframe::NativeOptions,
    create: eframe::AppCreator<'_>,
) -> eframe::Result {
    if log::set_logger(&LAST_ERROR).is_ok() {
        log::set_max_level(log::LevelFilter::Error);
    }
    // With this, a desktop hands over a connection, which winit takes. Only that one is sure to lead
    // to the desktop that gets the window, so it isn't asked for its screens then.
    let connected = std::env::var_os("WAYLAND_SOCKET").is_some();
    let mut event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    if event_loop.is_wayland()
        && !connected
        && let Some(size) = &mut options.viewport.inner_size
        && let Some(screens) = screens()
        && let Some(fitting) = fit(*size, &screens)
    {
        *size = fitting;
        options.viewport.clamp_size_to_monitor_size = Some(false);
    }
    let app = eframe::create_native(name, options, create, &event_loop);
    // As in `run_native`, the window is gone before the connection to the desktop.
    event_loop.run_app_on_demand(&mut Window {
        app,
        modifiers: ModifiersState::empty(),
        held: Held::default(),
        names: Names::default(),
    })?;
    match LAST_ERROR.0.lock().unwrap().take() {
        Some(error) => Err(eframe::Error::AppCreation(error.into())),
        None => Ok(()),
    }
}

/// `size`, or as much of it as fits on one of the screens. None without screens.
fn fit(size: Vec2, screens: &[Vec2]) -> Option<Vec2> {
    let sizes = screens.iter().map(|screen| size.min(*screen));
    sizes.max_by(|a, b| (a.x * a.y).total_cmp(&(b.x * b.y)))
}

/// The sizes of the screens in points, if the desktop tells them.
///
/// eframe makes no window larger than the screens. But it asks winit, which rounds the scale of a
/// screen up on Wayland: with 125% counted as 200%, the screen seems smaller than it is.
fn screens() -> Option<Vec<Vec2>> {
    let desktop = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Screens>(&desktop).ok()?;
    let handle = queue.handle();
    let manager: ZxdgOutputManagerV1 = globals.bind(&handle, 1..=3, ()).ok()?;
    let mut screens = Screens::default();
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let (number, version) = (screens.0.len(), global.version.min(2));
            let output = globals
                .registry()
                .bind(global.name, version, &handle, number);
            manager.get_xdg_output(&output, &handle, number);
            screens.0.push(Screen::default());
        }
    }
    queue.roundtrip(&mut screens).ok()?;
    Some(screens.0.iter().filter_map(Screen::points).collect())
}

/// What the desktop tells about its screens. Each has its number as the data of its objects.
#[derive(Default)]
struct Screens(Vec<Screen>);

#[derive(Default)]
struct Screen {
    /// The width and height in pixels, perhaps not turned like the screen.
    pixels: (i32, i32),
    /// The scale, rounded up.
    scale: i32,
    /// The width and height that the desktop counts with.
    size: (i32, i32),
}

impl Screen {
    /// The size in points. GNOME 49 and older count in pixels, unless their setting for scales such
    /// as 125% is on. Without it, there are only whole scales. (GTK looks at the same.)
    fn points(&self) -> Option<Vec2> {
        let (width, height) = self.size;
        let in_pixels = [(width, height), (height, width)].contains(&self.pixels);
        let scale = if in_pixels { self.scale.max(1) } else { 1 };
        let points = Vec2::new(width as f32, height as f32) / scale as f32;
        (points.min_elem() > 0.0).then_some(points)
    }
}

impl Dispatch<WlOutput, usize> for Screens {
    fn event(
        screens: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        number: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let screen = &mut screens.0[*number];
        match event {
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => screen.pixels = (width, height),
            wl_output::Event::Scale { factor } => screen.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Screens {
    fn event(
        screens: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        number: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalSize { width, height } = event {
            screens.0[*number].size = (width, height);
        }
    }
}

delegate_noop!(Screens: ZxdgOutputManagerV1);

impl Dispatch<WlRegistry, GlobalListContents> for Screens {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The error that ended eframe, for example because there is no OpenGL. An app from
/// [`eframe::create_native`] only logs it, so this depends on eframe's words: look at
/// `handle_event_result` in its `native/run.rs` after an update.
struct LastError(Mutex<Option<String>>);

static LAST_ERROR: LastError = LastError(Mutex::new(None));

impl log::Log for LastError {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() == log::Level::Error && metadata.target().starts_with("eframe::")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata())
            && let message = record.args().to_string()
            && let Some(error) = message.strip_prefix("Exiting because of error: ")
        {
            *self.0.lock().unwrap() = Some(error.to_string());
        }
    }

    fn flush(&self) {}
}

/// Call from `App::raw_input_hook`.
pub fn return_keys(raw: &mut egui::RawInput) {
    for event in &mut raw.events {
        if let Event::Key { key, modifiers, .. } = event
            && modifiers.command
            && let Some((meant, ..)) = KEPT.iter().find(|(.., stand_in)| stand_in == key)
        {
            *key = *meant;
        }
    }
}

/// What stands in for the key, if egui keeps it for itself.
fn kept(logical: &WinitKey, physical: PhysicalKey, held: ModifiersState) -> Option<NamedKey> {
    let WinitKey::Character(c) = logical else {
        return None;
    };
    // Without Latin letters on the keyboard, the place of the key counts.
    let letter = Key::from_name(c);
    let (_, _, stand_in, _) = KEPT.into_iter().find(|(key, code, ..)| {
        letter.map_or(physical == PhysicalKey::Code(*code), |letter| {
            letter == *key
        })
    })?;
    held.control_key().then_some(stand_in)
}

/// Keys that were already down when the window got the keyboard, and whether they have repeated
/// since. X11 reports them once more, and then their repeats, without a mark on the first one. egui
/// would take that for a press, and it could answer a question that nobody has read.
///
/// winit asks which keys are down a moment after the window got the keyboard. If one was let go in
/// between, winit doesn't know of it, but its repeats are already waiting among the other events. So
/// a press counts as held as long as the window `is_new` to the keyboard: until all of those have
/// come. That can also be a key that was really pressed in that moment.
#[derive(Default)]
struct Held {
    keys: HashMap<PhysicalKey, bool>,
    is_new: bool,
}

impl Held {
    /// Takes note of the key, and tells whether it is held on instead of pressed.
    fn holds(&mut self, key: PhysicalKey, pressed: bool, repeat: bool, synthetic: bool) -> bool {
        if !pressed {
            self.keys.remove(&key);
        } else if synthetic || (self.is_new && !repeat) {
            self.keys.insert(key, !synthetic);
        } else if let Some(has_repeated) = self.keys.get_mut(&key)
            && std::mem::replace(has_repeated, true)
            && !repeat
        {
            // Only the first repeat has no mark, so this is a new press. That the key was let go
            // went to another program.
            self.keys.remove(&key);
        }
        self.keys.contains_key(&key)
    }
}

/// What the keys that are down were called when they were pressed. They repeat, and are let go, under that name.
///
/// If Shift is let go before it, "?" goes on and ends as "/". For egui, that would be another key, "?" would be held from
/// then on, and the next one a repeat. egui itself can't pair them: it has one place for "2" and "2" on the keypad, and
/// none for the "/" of Brazilian keyboards.
#[derive(Default)]
struct Names(HashMap<PhysicalKey, WinitKey>);

impl Names {
    fn pair(&mut self, key: PhysicalKey, name: &mut WinitKey, pressed: bool, repeat: bool) {
        match (pressed, repeat) {
            (true, false) => {
                self.0.insert(key, name.clone());
            }
            (true, true) => {
                if let Some(before) = self.0.get(&key) {
                    name.clone_from(before);
                }
            }
            (false, _) => {
                if let Some(before) = self.0.remove(&key) {
                    *name = before;
                }
            }
        }
    }
}

struct Window<'a> {
    app: eframe::EframeWinitApplication<'a>,
    modifiers: ModifiersState,
    held: Held,
    names: Names,
}

impl ApplicationHandler<UserEvent> for Window<'_> {
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, mut event: WindowEvent) {
        match &mut event {
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::Focused(true) => self.held.is_new = event_loop.is_x11(),
            WindowEvent::Focused(false) => {
                self.modifiers = ModifiersState::empty();
                self.held = Held::default();
                self.names = Names::default();
            }
            WindowEvent::KeyboardInput {
                device_id,
                event: pressed,
                is_synthetic,
            } => {
                let down = pressed.state.is_pressed();
                let (key, repeat) = (pressed.physical_key, pressed.repeat);
                let is_synthetic = *is_synthetic;
                if self.held.holds(key, down, repeat, is_synthetic) && !is_synthetic {
                    // Wayland doesn't report it at all until it is let go.
                    return;
                }
                self.names.pair(key, &mut pressed.logical_key, down, repeat);
                if down
                    && !is_synthetic
                    && let Some(stand_in) =
                        kept(&pressed.logical_key, pressed.physical_key, self.modifiers)
                {
                    if repeat {
                        // Files are never pasted again, only text. And copying once is enough:
                        // egui would copy the text, whichever shortcut is held.
                        if stand_in == NamedKey::F35 {
                            self.app.window_event(event_loop, id, event);
                        }
                        return;
                    }
                    let mut event = pressed.clone();
                    event.physical_key = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
                    event.logical_key = WinitKey::Named(stand_in);
                    event.text = None;
                    let stand_in = WindowEvent::KeyboardInput {
                        device_id: *device_id,
                        event,
                        is_synthetic: false,
                    };
                    self.app.window_event(event_loop, id, stand_in);
                }
            }
            _ => {}
        }
        self.app.window_event(event_loop, id, event);
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.app.exiting(event_loop);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.app.resumed(event_loop);
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.app.suspended(event_loop);
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.app.new_events(event_loop, cause);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        self.app.user_event(event_loop, event);
    }

    fn device_event(&mut self, event_loop: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        // If a shortcut of the desktop has given the window the keyboard, only the desktop gets the
        // event of the window when its key is let go.
        if let DeviceEvent::Key(key) = &event
            && !key.state.is_pressed()
        {
            self.held.keys.remove(&key.physical_key);
        }
        self.app.device_event(event_loop, id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.held.is_new = false;
        self.app.about_to_wait(event_loop);
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.app.memory_warning(event_loop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;

    #[test]
    fn the_window_fits_on_one_of_the_screens() {
        let fits = |screens: &[(f32, f32)]| {
            let screens: Vec<Vec2> = screens.iter().map(|&s| s.into()).collect();
            fit(Vec2::new(1200.0, 760.0), &screens).map(|size| (size.x, size.y))
        };
        assert_eq!(fits(&[]), None);
        assert_eq!(fits(&[(1024.0, 640.0)]), Some((1024.0, 640.0)));
        // Not the width of one and the height of the other, whatever comes first.
        let two = [(1280.0, 720.0), (1024.0, 768.0)];
        assert_eq!(fits(&two), Some((1200.0, 720.0)));
        assert_eq!(fits(&[two[1], two[0]]), Some((1200.0, 720.0)));
        assert_eq!(fits(&[two[0], (1536.0, 864.0)]), Some((1200.0, 760.0)));
    }

    #[test]
    fn a_screen_is_counted_in_points() {
        let points = |pixels, scale, size| {
            let screen = Screen {
                pixels,
                scale,
                size,
            };
            screen.points().map(|size| (size.x, size.y))
        };
        let hd = (1920, 1080);
        assert_eq!(points(hd, 1, hd), Some((1920.0, 1080.0)));
        assert_eq!(points(hd, 2, (1280, 720)), Some((1280.0, 720.0))); // 150%
        assert_eq!(points(hd, 2, (720, 1280)), Some((720.0, 1280.0))); // and turned
        assert_eq!(points(hd, 2, (960, 540)), Some((960.0, 540.0)));
        // GNOME 49 and older with 200%
        assert_eq!(points(hd, 2, hd), Some((960.0, 540.0)));
        assert_eq!(points(hd, 2, (1080, 1920)), Some((540.0, 960.0)));
        assert_eq!(points(hd, 0, hd), Some((1920.0, 1080.0))); // no scale told
        assert_eq!(points(hd, 2, (0, 0)), None);
    }

    /// If Shift is let go first, the key for "?" goes on as "/".
    #[test]
    fn a_key_keeps_its_name_until_it_is_let_go() {
        let (pressed, held, let_go) = ((true, false), (true, true), (false, false));
        let mut names = Names::default();
        let mut is_called = |code, name: &str, (pressed, repeat), expected: &str| {
            let mut name = WinitKey::Character(name.into());
            names.pair(PhysicalKey::Code(code), &mut name, pressed, repeat);
            assert_eq!(name, WinitKey::Character(expected.into()));
        };
        // (the second one is on Brazilian keyboards)
        for slash in [KeyCode::Slash, KeyCode::IntlRo] {
            is_called(slash, "?", pressed, "?");
            is_called(slash, "?", held, "?");
            is_called(slash, "/", held, "?");
            is_called(slash, "/", let_go, "?");
            is_called(slash, "/", pressed, "/");
            is_called(slash, "?", let_go, "/");
        }
        // two keys that are the same one for egui
        is_called(KeyCode::Numpad2, "down", pressed, "down");
        is_called(KeyCode::Digit2, "2", pressed, "2");
        is_called(KeyCode::Digit2, "@", let_go, "2");
        is_called(KeyCode::Numpad2, "2", let_go, "down");
        // that it was let go can get lost
        is_called(KeyCode::Slash, "?", pressed, "?");
        is_called(KeyCode::Slash, "/", pressed, "/");
        is_called(KeyCode::Slash, "/", let_go, "/");
        is_called(KeyCode::Slash, "?", let_go, "?");
    }

    #[test]
    fn only_the_keys_that_egui_keeps_are_replaced() {
        let character = |c: &str| WinitKey::Character(c.into());
        let ctrl = ModifiersState::CONTROL;
        let shift = ctrl | ModifiersState::SHIFT;
        let alt = ctrl | ModifiersState::ALT;
        for (logical, physical, held, key) in [
            ("c", KeyCode::KeyC, ctrl, Some(Key::C)),
            ("C", KeyCode::KeyC, shift, Some(Key::C)),
            ("v", KeyCode::KeyV, alt, Some(Key::V)),
            // Dvorak: the letter counts, not the place.
            ("x", KeyCode::KeyB, ctrl, Some(Key::X)),
            ("j", KeyCode::KeyC, ctrl, None),
            // Cyrillic
            ("с", KeyCode::KeyC, ctrl, Some(Key::C)),
            ("c", KeyCode::KeyC, ModifiersState::empty(), None),
            ("c", KeyCode::KeyC, ModifiersState::SUPER, None),
            ("a", KeyCode::KeyA, ctrl, None),
        ] {
            let kept = kept(&character(logical), PhysicalKey::Code(physical), held);
            let meant = KEPT
                .iter()
                .find(|(_, _, stand_in, _)| kept == Some(*stand_in));
            assert_eq!(meant.map(|(key, ..)| *key), key, "{logical}");
        }
    }

    #[test]
    fn a_key_held_since_before_the_focus_is_not_a_press() {
        let mut held = Held::default();
        let [v, c] = [KeyCode::KeyV, KeyCode::KeyC].map(PhysicalKey::Code);
        assert!(!held.holds(v, true, false, false));
        assert!(!held.holds(v, true, true, false));
        assert!(!held.holds(v, false, false, false));
        held.holds(v, true, false, true); // the window gets the keyboard
        assert!(held.holds(v, true, false, false));
        assert!(!held.holds(c, true, false, false));
        assert!(held.holds(v, true, true, false));
        assert!(!held.holds(v, false, false, false));
        assert!(!held.holds(v, true, false, false));
        held.holds(v, true, false, true);
        held.holds(v, false, false, true); // the window loses it again
        assert!(!held.holds(v, true, false, false));
        // Without a word that it was let go, it isn't lost for good.
        held.holds(v, true, false, true);
        assert!(held.holds(v, true, false, false));
        assert!(!held.holds(v, true, false, false));
        assert!(!held.holds(v, true, true, false));
        assert!(!held.holds(v, false, false, false));
        // Let go before winit asks: only the events that were waiting tell of it.
        held.is_new = true;
        assert!(held.holds(v, true, false, false));
        assert!(!held.holds(v, false, false, false));
        assert!(held.holds(c, true, false, false));
        held.is_new = false;
        assert!(held.holds(c, true, true, false));
        assert!(!held.holds(v, true, false, false));
        assert!(!held.holds(c, false, false, false));
        assert!(!held.holds(c, true, false, false));
    }

    #[test]
    fn every_press_is_returned_in_its_place() {
        let press = |key, pressed, modifiers| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        let ctrl = Modifiers::COMMAND;
        let down = |key| press(key, true, ctrl);
        let up = |key| press(key, false, ctrl);
        // Pasted here, and then the next folder is opened, before V is released.
        let events = vec![
            down(Key::F33),
            Event::Copy,
            up(Key::C),
            down(Key::F33),
            Event::Copy,
            up(Key::C),
            down(Key::F35),
            press(Key::Enter, true, Modifiers::NONE),
            up(Key::V),
            press(Key::F34, true, Modifiers::NONE),
        ];
        let mut raw = egui::RawInput {
            events,
            ..Default::default()
        };
        return_keys(&mut raw);
        let mut keys = Vec::new();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(raw, |ui| {
            keys = ui.input(|i| {
                let pressed = i.events.iter().filter_map(|e| match e {
                    Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        ..
                    } => Some(*key),
                    _ => None,
                });
                pressed.collect()
            });
        });
        output.textures_delta.clear();
        assert_eq!(keys, [Key::C, Key::C, Key::V, Key::Enter, Key::F34]);
    }
}
