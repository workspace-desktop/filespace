//! What is pressed while the computer is slow for a moment, and comes in one frame.

use super::*;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, ViewportCommand, pos2, vec2};
use std::{fs, process::Command};

const SIZE: egui::Vec2 = vec2(1100., 650.);

struct Screen {
    app: CockpitApp,
    ctx: egui::Context,
    time: f64,
    /// What the desktop was told to do with the window.
    grabs: Vec<ViewportCommand>,
    /// Something asks for one more pass in each frame, such as a new layout.
    again: bool,
}

/// Start the test `name` again in a process of its own, with settings of its own in a new folder.
/// Returns that folder in there.
fn own_profile(name: &str) -> Option<PathBuf> {
    const PROFILE: &str = "COCKPIT_TEST_PRESSES";
    if let Some(profile) = std::env::var_os(PROFILE) {
        return Some(profile.into());
    }
    let tmp = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("app::press_tests::{name}"),
            "--nocapture",
        ])
        .env(PROFILE, tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .env("XDG_CACHE_HOME", tmp.path().join("cache"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("COCKPIT_CONFIG_DIR", tmp.path().join("config/cockpit"))
        // (with these, only the desktop moves the window)
        .env_remove("COCKPIT_SYSTEM_DECORATIONS")
        .status()
        .unwrap();
    assert!(status.success());
    None
}

impl Screen {
    fn new(folder: PathBuf) -> Screen {
        let ctx = egui::Context::default();
        let mut app = CockpitApp::new_with_context(ctx.clone(), Some(folder), false);
        app.egui_fonts = true;
        app.cfg.confirm_trash = false;
        app.ws.tab_mut().prefs.mode = ViewMode::Details;
        crate::ui::install_fonts(&ctx);
        Screen {
            app,
            ctx,
            time: 0.,
            grabs: vec![],
            again: false,
        }
    }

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
            if self.again {
                ui.ctx().request_discard("a new layout");
            }
        });
        output.textures_delta.clear();
        for window in output.viewport_output.into_values() {
            let grab = |c: &_| {
                matches!(
                    c,
                    ViewportCommand::StartDrag | ViewportCommand::BeginResize(_)
                )
            };
            self.grabs.extend(window.commands.into_iter().filter(grab));
        }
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
    let Some(profile) = own_profile("only_the_file_that_was_selected_is_deleted") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let [one, two, three] = ["1.txt", "2.txt", "3.txt"].map(|name| dir.join(name));
    let mut screen = Screen::new(dir.clone());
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

    // The last click is for a file that has moved. So it is forgotten, and so is Delete, also if
    // it is held on.
    let on_three = screen.click(&three);
    let held = delete[0][..1].to_vec();
    let clicks = [sort.concat(), on_two.concat(), on_three.concat()];
    screen.take(&[clicks.concat(), held.clone()], 0);
    for events in [held.clone(), held, delete[0][1..].to_vec()] {
        screen.frame(events);
    }
    assert_eq!(screen.app.ws.tab().targets(), std::slice::from_ref(&two));
    screen.shows(&[&three, &two, &one]);
    refill(&mut screen);

    // Changes by others don't move the files away from what is pressed, and don't select another
    // one for it.
    for (before, steps) in [
        (vec![], [&on_two[..], &on_three, &delete].concat()),
        (on_three.concat(), delete.to_vec()),
    ] {
        screen.frame(before);
        fs::remove_file(&one).unwrap();
        let tab = screen.app.ws.tab_mut();
        tab.pending_select = vec![two.clone()];
        let id = tab.id;
        screen.app.refresh_tab(id);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(screen.app.ws.tab().listing.entries.len(), 3, "too early");
        screen.take(&steps, 0);
        screen.shows(&[&two]);
        refill(&mut screen);
    }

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

    // and one that was there gets every key
    screen.app.popup = Some(Popup::Dialog(Dialog::Message {
        title: "Done".into(),
        message: String::new(),
    }));
    screen.frame(vec![]);
    screen.frame(vec![]);
    screen.take(&[&down[..], &enter].concat(), 0);
    assert!(screen.app.popup.is_none());
}

/// It comes up by itself, at any time, and its button could be right under the pointer.
#[test]
fn the_question_of_a_job_is_not_answered_unseen() {
    let Some(profile) = own_profile("the_question_of_a_job_is_not_answered_unseen") else {
        return;
    };
    let [from, dir] = ["from", "files"].map(|name| profile.join(name));
    for dir in [&from, &dir] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("1.txt"), "").unwrap();
    }
    let mut screen = Screen::new(dir.clone());
    screen.shows(&[&dir.join("1.txt")]);
    let asks_now = |screen: &Screen| {
        let jobs = screen.app.ops.jobs();
        jobs.iter()
            .any(|j| matches!(j.state, JobState::AwaitingDecision(_)))
    };
    let asks = |screen: &Screen, expected| {
        let start = Instant::now();
        while asks_now(screen) != expected {
            assert!(start.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let ask = |screen: &mut Screen| {
        let id = screen.app.ops.submit(OpRequest::Copy {
            sources: vec![from.join("1.txt")],
            dest_dir: dir.clone(),
        });
        asks(screen, true);
        id
    };
    let id = ask(&mut screen);
    screen.frame(vec![]);
    let texts = screen.frame(vec![]);
    let (_, overwrite) = texts.iter().find(|(text, _)| text == "Overwrite").unwrap();
    let overwrite = click(*overwrite);
    screen.app.ops.cancel(id);
    asks(&screen, false);
    for _ in 0..3 {
        screen.frame(vec![]);
    }

    // (egui makes a new question ready in two passes, so there is a key for each)
    ask(&mut screen);
    let keys = [Key::ArrowDown, Key::ArrowUp].map(|k| key(k, Modifiers::NONE));
    screen.take(&[&keys[..], &overwrite].concat(), 0);
    std::thread::sleep(Duration::from_millis(100));
    assert!(asks_now(&screen), "answered");
    // now it has been on the screen
    screen.frame(vec![]);
    screen.take(&overwrite, 0);
    asks(&screen, false);
}

#[test]
fn the_window_moves_only_while_the_button_is_down() {
    let Some(profile) = own_profile("the_window_moves_only_while_the_button_is_down") else {
        return;
    };
    let mut screen = Screen::new(profile);
    for _ in 0..3 {
        screen.frame(vec![]);
    }
    let resize = ViewportCommand::BeginResize(egui::ResizeDirection::East);
    // (The edge can't be clicked, so it is dragged from the press on: the second step.)
    let (edge, header) = (pos2(SIZE.x - 1., 300.), pos2(400., 20.));
    for (again, at, command, from) in [
        (false, edge, resize.clone(), 1),
        (true, edge, resize, 1),
        (false, header, ViewportCommand::StartDrag, 2),
        (true, header, ViewportCommand::StartDrag, 2),
    ] {
        screen.again = again;
        let to = |x| vec![Event::PointerMoved(at + vec2(x, 0.))];
        let [there, press, release] = click(at);
        let steps = [there, press, to(-20.), to(-40.), release];
        for ends in 0..1 << (steps.len() - 1) {
            screen.take(&steps, ends);
            screen.frame(vec![]);
            let grabs = std::mem::take(&mut screen.grabs);
            let still_down = ends >> from != 0;
            let expected = still_down.then_some(command.clone());
            assert_eq!(grabs, Vec::from_iter(expected), "{ends:b}");
        }
        // the desktop keeps the release for itself
        screen.take(&steps[..4], 0);
        assert_eq!(std::mem::take(&mut screen.grabs), [command]);
        screen.frame(vec![]);
        assert!(!screen.ctx.input(|i| i.pointer.any_down()));
        // another button does nothing
        let other = |mut step: Vec<Event>| {
            if let Event::PointerButton { button, .. } = &mut step[0] {
                *button = PointerButton::Middle;
            }
            step
        };
        screen.take(&steps.map(other), 0b1111);
        assert_eq!(screen.grabs, []);
    }
}

/// Whether it is held still first, let go at once, or in the very frame in which it was moved.
#[test]
fn the_line_of_a_panel_stays_where_it_is_dropped() {
    let Some(profile) = own_profile("the_line_of_a_panel_stays_where_it_is_dropped") else {
        return;
    };
    // (its path is wider than the properties)
    let dir = profile.join("a folder with a long name ".repeat(4));
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.app.cfg.show_inspector = true;
    screen.shows(&[&file]);
    screen.frame(screen.click(&file).concat());

    use crate::config::InspectorDock::{Bottom, Right};
    let css = ".settings-card { background: #202020; }";
    for glass in [false, true] {
        let theme = glass.then(|| crate::shell_theme::ShellTheme::parse(css));
        screen.app.desktop.shell_theme = theme;
        let (cfg, desktop) = (&screen.app.cfg, &screen.app.desktop);
        screen.app.theme = crate::ui::theme::apply(&screen.ctx, cfg, desktop);
        assert_eq!(crate::ui::glass::card(&screen.app.theme).is_some(), glass);
        // Each with the side of the window where it is, how far before its line that can be grabbed,
        // and sizes down to its smallest one.
        for (dock, panel, axis, side, reach, sizes) in [
            (Right, "sidebar", 0, 0., 2., [250., 180., 141.]),
            (Right, "inspector-right", 0, 1100., 2., [400., 300., 241.]),
            (Right, "inspector-properties", 1, 650., 4., [150., 80., 61.]),
            (Bottom, "inspector-bottom", 1, 650., 4., [300., 200., 161.]),
            (
                Bottom,
                "inspector-properties-side",
                0,
                1100.,
                2.,
                [250., 200., 161.],
            ),
        ] {
            screen.app.cfg.inspector_dock = dock;
            for _ in 0..3 {
                screen.frame(vec![]);
            }
            let edge = |screen: &Screen| {
                let id = egui::Id::new(panel).with("edge");
                screen.ctx.read_response(id).unwrap().rect
            };
            // (between two frames, egui says where something was in the one before the last)
            let size = |screen: &Screen| (edge(screen).min[axis] + reach - side).abs();
            let hand = |screen: &Screen, size: f32| {
                let mut pos = edge(screen).center();
                pos[axis] = (side - size).abs();
                click(pos)
            };
            for way in ["held", "let go", "in one frame"] {
                let [there, press, _] = hand(&screen, size(&screen));
                screen.frame(there);
                screen.frame(press);
                for wanted in sizes {
                    let [to, _, release] = hand(&screen, wanted);
                    let last = wanted == sizes[2];
                    if last && way == "in one frame" {
                        screen.frame([to, release].concat());
                        continue;
                    }
                    screen.frame(to);
                    if way == "held" {
                        screen.frame(vec![]);
                        for _ in 0..3 {
                            screen.frame(vec![]);
                            assert_eq!(size(&screen), wanted, "{panel} {way} {glass}");
                        }
                    }
                    if last {
                        screen.frame(release);
                    }
                }
                for _ in 0..3 {
                    screen.frame(vec![]);
                    assert_eq!(size(&screen), sizes[2], "{panel} {way} {glass}");
                }
            }
        }
        // As wide as they can be, the lines of the sidebar and of the properties are still apart.
        let panels = ["sidebar", "inspector-properties-side"];
        for (panel, size) in panels.into_iter().zip([777., 320.]) {
            crate::ui::chrome::set_panel_size(&screen.ctx, panel, size);
        }
        let lines = |screen: &mut Screen| {
            for _ in 0..3 {
                screen.frame(vec![]);
            }
            let edge = |panel| egui::Id::new(panel).with("edge");
            panels.map(|panel| screen.ctx.read_response(edge(panel)).unwrap().rect)
        };
        let [sidebar, properties] = lines(&mut screen);
        assert_eq!(sidebar.left(), 775.);
        assert!(sidebar.right() < properties.left(), "{properties}");
        let by = egui::vec2(30., 0.);
        let line = pos2(properties.left() + 2., properties.center().y);
        let [there, press, _] = click(line);
        let [to, _, release] = click(line + by);
        for step in [there, press, to, release] {
            screen.frame(step);
        }
        assert_eq!(lines(&mut screen), [sidebar, properties.translate(by)]);
    }
}

/// The sizes change while Options is open: the Inspector goes to the bottom, where it had another one
/// before, and the sidebar gives way in a smaller window.
#[test]
fn only_its_slider_changes_the_size_of_a_panel() {
    let Some(profile) = own_profile("only_its_slider_changes_the_size_of_a_panel") else {
        return;
    };
    let mut screen = Screen::new(profile);
    screen.app.cfg.show_inspector = true;
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::Options);
    screen.frame(vec![]);
    screen.frame(vec![]);
    for (panel, size) in [("inspector-bottom", 250.), ("sidebar", 190.)] {
        crate::ui::chrome::set_panel_size(&ctx, panel, size);
    }
    let field = |screen: &mut Screen, name: &str| {
        let bottom = crate::config::InspectorDock::Bottom;
        screen.app.cfg.inspector_dock = bottom;
        let Some(Popup::Options(options)) = &mut screen.app.popup else {
            panic!("no options");
        };
        options.draft.inspector_dock = bottom;
        options.search = name.into();
        screen.frame(vec![]);
        screen.frame(vec![]);
        let texts = screen.frame(vec![]);
        texts.iter().rfind(|(text, _)| text == " px").unwrap().1
    };
    let sizes = |screen: &mut Screen| {
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        let cfg = &screen.app.cfg;
        [cfg.default_view.zoom, cfg.sidebar_width, cfg.inspector_size]
    };
    let mut slide = |name: &str| {
        let unit = field(&mut screen, name);
        for step in click(unit + vec2(60., 0.)) {
            screen.frame(step);
        }
        sizes(&mut screen)
    };
    let [zoom, sidebar, inspector] = slide("Default icon size");
    assert_ne!(zoom, crate::config::Config::default().default_view.zoom);
    assert_eq!([sidebar, inspector], [190., 250.]);
    let [same, sidebar, inspector] = slide("Inspector size");
    assert_eq!([same, sidebar], [zoom, 190.]);
    assert_ne!(inspector, 250.);
    let [same, sidebar, still] = slide("Sidebar width");
    assert_eq!([same, still], [zoom, inspector]);
    assert_ne!(sidebar, 190.);
    // or the number typed there, once it is complete
    for (name, number) in [("Sidebar width", "240"), ("Inspector size", "280")] {
        let unit = field(&mut screen, name);
        for step in click(unit) {
            screen.frame(step);
        }
        for digit in number.chars() {
            screen.frame(vec![Event::Text(digit.into())]);
            screen.frame(vec![]);
        }
        screen.frame(key(Key::Enter, Modifiers::NONE));
        sizes(&mut screen);
    }
    assert_eq!(sizes(&mut screen), [zoom, 240., 280.]);
}
