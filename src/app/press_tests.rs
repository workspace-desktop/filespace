//! What is pressed while the computer is slow for a moment, and comes in one frame.

use super::*;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, vec2};
use std::{fs, process::Command};

const SIZE: egui::Vec2 = vec2(1100., 650.);

struct Screen {
    app: CockpitApp,
    ctx: egui::Context,
    time: f64,
}

impl Screen {
    /// Draw a frame as eframe does; returns where which text is in it.
    fn frame(&mut self, events: Vec<Event>) -> Vec<(String, Pos2)> {
        self.time += 0.3;
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, SIZE)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut self.app, &self.ctx, &mut input);
        let mut frame = eframe::Frame::_new_kittest();
        let mut output = self.ctx.run_ui(input, |ui| {
            eframe::App::ui(&mut self.app, ui, &mut frame);
        });
        output.textures_delta.clear();
        let texts = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => {
                let center = t.visual_bounding_rect().center();
                Some((t.galley.text().to_owned(), center))
            }
            _ => None,
        });
        texts.collect()
    }

    /// Draw frames until all of the folder and nothing else is shown.
    fn shows(&mut self, files: &[&PathBuf]) {
        let start = Instant::now();
        loop {
            self.frame(vec![]);
            let tab = self.app.ws.tab();
            let shown: Vec<_> = tab.visible_paths().collect();
            if shown == files && self.app.ops.jobs().iter().all(|j| j.state.is_finished()) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(8), "{shown:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Take `steps`, with the end of a frame after the first for the lowest bit of `ends`, and so
    /// on. Returns the file that was on the screen where the button was pressed last.
    fn take(&mut self, steps: &[Vec<Event>], ends: usize) -> Option<PathBuf> {
        let (mut frame, mut pressed) = (Vec::new(), None);
        for (i, step) in steps.iter().enumerate() {
            for event in step {
                if let Event::PointerButton {
                    pos, pressed: true, ..
                } = event
                {
                    let mut files = self.app.ws.tab().visible_paths();
                    let there = files.find(|f| self.row(f).is_some_and(|r| r.contains(*pos)));
                    pressed = there.cloned().or(pressed);
                }
            }
            frame.extend_from_slice(step);
            if ends & (1 << i) != 0 {
                self.frame(std::mem::take(&mut frame));
            }
        }
        self.frame(frame);
        pressed
    }

    fn row(&self, path: &Path) -> Option<egui::Rect> {
        let id = egui::Id::new(("row", self.app.ws.tab().id, path));
        Some(self.ctx.read_response(id)?.rect)
    }

    fn click(&self, path: &Path) -> [Vec<Event>; 3] {
        click(self.row(path).unwrap().center())
    }
}

/// A key is pressed and let go.
fn key(key: Key, modifiers: Modifiers) -> Vec<Event> {
    let event = |pressed| Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    };
    vec![event(true), event(false)]
}

/// The pointer moves to `pos`, the button is pressed, and let go.
fn click(pos: Pos2) -> [Vec<Event>; 3] {
    let button = |pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    [Event::PointerMoved(pos), button(true), button(false)].map(|e| vec![e])
}

#[test]
fn only_the_file_that_was_selected_is_deleted() {
    const PROFILE: &str = "COCKPIT_TEST_PRESSES";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::press_tests::only_the_file_that_was_selected_is_deleted",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("COCKPIT_CONFIG_DIR", tmp.path().join("config/cockpit"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let [one, two, three] = ["1.txt", "2.txt", "3.txt"].map(|name| dir.join(name));
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    app.egui_fonts = true;
    app.cfg.confirm_trash = false;
    app.ws.tab_mut().prefs.mode = ViewMode::Details;
    crate::ui::install_fonts(&ctx);
    let mut screen = Screen { app, ctx, time: 0. };
    let refill = |screen: &mut Screen| {
        for file in [&one, &two, &three] {
            fs::write(file, "").unwrap();
        }
        let tab = screen.app.ws.tab_mut();
        tab.prefs.sort = Default::default();
        let id = tab.id;
        screen.app.refresh_tab(id);
        screen.shows(&[&one, &two, &three]);
        screen.frame(screen.click(&one).concat());
    };
    refill(&mut screen);
    let [delete, down, up, enter] =
        [Key::Delete, Key::ArrowDown, Key::ArrowUp, Key::Enter].map(|k| [key(k, Modifiers::NONE)]);
    let on_two = screen.click(&two);
    for (steps, left) in [
        ([&delete[..], &on_two].concat(), [&two, &three]),
        ([&on_two[..], &delete].concat(), [&one, &three]),
        ([&delete[..], &down].concat(), [&two, &three]),
        ([&down[..], &down, &delete, &up].concat(), [&one, &two]),
    ] {
        // wherever a frame ends
        for ends in 0..1 << (steps.len() - 1) {
            let pressed = screen.take(&steps, ends);
            if steps.ends_with(&on_two) {
                assert_eq!(
                    screen.app.ws.tab().targets(),
                    [pressed.unwrap()],
                    "{ends:b}"
                );
            }
            screen.shows(&left);
            refill(&mut screen);
        }
    }

    // a click on the name of the column turns the files around
    let texts = screen.frame(vec![]);
    let (_, name) = texts.iter().find(|(text, _)| text == "Name").unwrap();
    let sort = click(*name);
    for file in [&one, &three] {
        let steps = [sort.concat(), screen.click(file).concat(), delete.concat()];
        for ends in 0..1 << (steps.len() - 1) {
            let pressed = screen.take(&steps, ends);
            assert!(!screen.app.ws.tab().prefs.sort.ascending);
            while screen.app.ops.jobs().iter().any(|j| !j.state.is_finished()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut gone = [&one, &two, &three].into_iter().filter(|f| !f.exists());
            assert!(gone.all(|f| Some(f) == pressed.as_ref()), "{ends:b}");
            refill(&mut screen);
        }
    }

    // changes by others don't move the files away from the presses that are still to come
    let steps = [&on_two[..], &screen.click(&three), &delete].concat();
    fs::remove_file(&one).unwrap();
    let id = screen.app.ws.tab().id;
    screen.app.refresh_tab(id);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(screen.app.ws.tab().listing.entries.len(), 3, "too early");
    screen.take(&steps, 0);
    screen.shows(&[&two]);
    refill(&mut screen);

    // a new box gets all that is typed into it
    let new = dir.join("new.txt");
    let typed = |c: char| {
        let mut events = key(Key::from_name(&c.to_string()).unwrap(), Modifiers::NONE);
        events.insert(1, Event::Text(c.to_string()));
        events
    };
    let rename = [
        &[key(Key::F2, Modifiers::NONE)][..],
        &["new"].map(|t| t.chars().flat_map(typed).collect()),
        &enter,
    ]
    .concat();
    for ends in 0..1 << (rename.len() - 1) {
        screen.take(&rename, ends);
        screen.shows(&[&two, &three, &new]);
        fs::remove_file(&new).unwrap();
        refill(&mut screen);
    }

    // a question is only answered once it was on the screen
    screen.app.cfg.confirm_trash = true;
    screen.take(&[&delete[..], &enter].concat(), 0);
    assert!(screen.app.popup.is_some());
    screen.frame(vec![]);
    let texts = screen.frame(vec![]);
    let yes = texts.iter().rfind(|(text, _)| text == "Move to Trash");
    let yes = click(yes.expect("no question").1);
    screen.app.popup = None;
    screen.frame(vec![]);
    screen.take(&[&delete[..], &yes, &yes, &enter].concat(), 0);
    screen.shows(&[&one, &two, &three]);
    assert!(screen.app.popup.is_some());
    screen.take(&yes, 0);
    screen.shows(&[&two, &three]);
}
