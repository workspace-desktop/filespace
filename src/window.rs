//! Runs the window, and gives Ctrl+C, Ctrl+X and Ctrl+V back.
//!
//! egui keeps these keys for text: it turns them into events that say nothing about Shift and
//! Alt, and drops Ctrl+V if the clipboard has no text, as after copying files. So each press is
//! preceded by one of a key that no keyboard has, which egui passes on in its place among the
//! others, and [`return_keys`] turns it into the key that was meant.

use eframe::UserEvent;
use egui::{Event, Key};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{
    Key as WinitKey, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey,
};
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
    options: eframe::NativeOptions,
    create: eframe::AppCreator<'_>,
) -> eframe::Result {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let app = eframe::create_native(name, options, create, &event_loop);
    let modifiers = ModifiersState::empty();
    event_loop.run_app(&mut Window { app, modifiers })?;
    Ok(())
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

/// The key that egui keeps for itself, and what stands in for it.
fn kept(
    logical: &WinitKey,
    physical: PhysicalKey,
    held: ModifiersState,
) -> Option<(Key, NamedKey)> {
    let WinitKey::Character(c) = logical else {
        return None;
    };
    // Without Latin letters on the keyboard, the place of the key counts.
    let letter = Key::from_name(c);
    let (key, _, stand_in, _) = KEPT.into_iter().find(|(key, code, ..)| {
        letter.map_or(physical == PhysicalKey::Code(*code), |letter| {
            letter == *key
        })
    })?;
    held.control_key().then_some((key, stand_in))
}

struct Window<'a> {
    app: eframe::EframeWinitApplication<'a>,
    modifiers: ModifiersState,
}

impl ApplicationHandler<UserEvent> for Window<'_> {
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::Focused(false) => self.modifiers = ModifiersState::empty(),
            WindowEvent::KeyboardInput {
                device_id,
                event: pressed,
                is_synthetic: false,
            } if pressed.state.is_pressed() => {
                if let Some((key, stand_in)) =
                    kept(&pressed.logical_key, pressed.physical_key, self.modifiers)
                {
                    if !pressed.repeat {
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
                    // With Shift or Alt it is another shortcut, which doesn't copy text.
                    let other = self.modifiers.shift_key() || self.modifiers.alt_key();
                    if other && key != Key::V {
                        return;
                    }
                }
            }
            _ => {}
        }
        self.app.window_event(event_loop, id, event);
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.app.exiting(event_loop);
        // As `eframe::run_native` does, while the connection to the desktop is still open.
        std::process::exit(0);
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
            assert_eq!(kept.map(|(key, _)| key), key, "{logical}");
        }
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
