//! Runs the window, and gives Ctrl+C, Ctrl+X and Ctrl+V back.
//!
//! egui keeps these keys for text: it turns them into events that say nothing about Shift and
//! Alt, and drops Ctrl+V if the clipboard has no text, as after copying files. So each press is
//! preceded by one of a key that no keyboard has, which egui passes on in its place among the
//! others, and [`return_keys`] turns it into the key that was meant.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Mutex;

use eframe::UserEvent;
use egui::{Event, Key};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{
    Key as WinitKey, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey,
};
use winit::monitor::MonitorHandle;
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::platform::wayland::ActiveEventLoopExtWayland;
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
    let mut event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    // eframe makes a window no larger than the screen. But on Wayland winit rounds the scale up: with
    // 125% taken for 200%, the screen seems smaller than it is. There, the window keeps its size, and
    // the desktop says how much room there is for it.
    let rounded_scale = Rc::new(Cell::new(false));
    let (rounded, size) = (rounded_scale.clone(), options.viewport.inner_size);
    options.window_builder = Some(Box::new(move |mut window| {
        if rounded.get() {
            window.inner_size = size;
        }
        window
    }));
    let app = eframe::create_native(name, options, create, &event_loop);
    // As in `run_native`, the window is gone before the connection to the desktop.
    event_loop.run_app_on_demand(&mut Window {
        app,
        modifiers: ModifiersState::empty(),
        held: Held::default(),
        rounded_scale,
    })?;
    match LAST_ERROR.0.lock().unwrap().take() {
        Some(error) => Err(eframe::Error::AppCreation(error.into())),
        None => Ok(()),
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

/// Keys that were already down when the window got the keyboard. X11 reports them once more, and
/// winit doesn't mark the first of their repeats as one.
#[derive(Default)]
struct Held(HashSet<PhysicalKey>);

impl Held {
    /// Takes note of the key, and tells whether it is held on instead of pressed.
    fn holds(&mut self, key: PhysicalKey, pressed: bool, synthetic: bool) -> bool {
        if !pressed {
            self.0.remove(&key);
        } else if synthetic {
            self.0.insert(key);
        }
        self.0.contains(&key)
    }
}

struct Window<'a> {
    app: eframe::EframeWinitApplication<'a>,
    modifiers: ModifiersState,
    held: Held,
    /// Whether the scale of a screen is larger than 100%, and perhaps rounded up.
    rounded_scale: Rc<Cell<bool>>,
}

impl ApplicationHandler<UserEvent> for Window<'_> {
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::Focused(false) => {
                self.modifiers = ModifiersState::empty();
                self.held.0.clear();
            }
            WindowEvent::KeyboardInput {
                device_id,
                event: pressed,
                is_synthetic,
            } => {
                let down = pressed.state.is_pressed();
                let held = self.held.holds(pressed.physical_key, down, *is_synthetic);
                if down
                    && !is_synthetic
                    && let Some(stand_in) =
                        kept(&pressed.logical_key, pressed.physical_key, self.modifiers)
                {
                    if pressed.repeat || held {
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
        let scaled = |screen: MonitorHandle| screen.scale_factor() > 1.0;
        let any = event_loop.available_monitors().any(scaled);
        self.rounded_scale.set(event_loop.is_wayland() && any);
        self.app.resumed(event_loop); // (makes the window)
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
        self.app.device_event(event_loop, id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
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
        assert!(!held.holds(v, true, false));
        assert!(!held.holds(v, false, false));
        held.holds(v, true, true); // the window gets the keyboard
        assert!(held.holds(v, true, false));
        assert!(!held.holds(c, true, false));
        assert!(held.holds(v, true, false));
        assert!(!held.holds(v, false, false));
        assert!(!held.holds(v, true, false));
        held.holds(v, true, true);
        held.holds(v, false, true); // the window loses it again
        assert!(!held.holds(v, true, false));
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
