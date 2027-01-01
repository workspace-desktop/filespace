//! What is pressed while the computer is slow for a moment, and comes in one frame.

use super::*;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, ViewportCommand, pos2, vec2};
use std::{fs, process::Command};

const SIZE: egui::Vec2 = vec2(1100., 650.);

struct Screen {
    app: FilespaceApp,
    ctx: egui::Context,
    time: f64,
    /// How long a frame takes.
    step: f64,
    /// What the desktop was told to do with the window.
    grabs: Vec<ViewportCommand>,
    /// Something asks for one more pass in each frame, such as a new layout.
    again: bool,
    /// What a job asks about from this pass of the next frame on.
    asked: Option<(usize, OpRequest)>,
    size: egui::Vec2,
}

/// Start the test `name` again in a process of its own, with settings of its own in a new folder.
/// Returns that folder in there.
fn own_profile(name: &str) -> Option<PathBuf> {
    const PROFILE: &str = "FILESPACE_TEST_PRESSES";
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
        .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
        // (with these, only the desktop moves the window)
        .env_remove("FILESPACE_SYSTEM_DECORATIONS")
        .status()
        .unwrap();
    assert!(status.success());
    None
}

impl Screen {
    fn new(folder: PathBuf) -> Screen {
        let ctx = egui::Context::default();
        let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(folder), false);
        app.egui_fonts = true;
        app.cfg.confirm_trash = false;
        app.ws.tab_mut().prefs.mode = ViewMode::Details;
        crate::ui::install_fonts(&ctx);
        Screen {
            app,
            ctx,
            time: 0.,
            step: 0.3,
            grabs: vec![],
            again: false,
            asked: None,
            size: SIZE,
        }
    }

    /// Draw a frame as eframe does; returns where which text is in it.
    fn frame(&mut self, events: Vec<Event>) -> Vec<(String, Pos2)> {
        self.time += self.step;
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut self.app, &self.ctx, &mut input);
        let mut frame = eframe::Frame::_new_kittest();
        let mut pass = 0;
        let mut output = self.ctx.run_ui(input, |ui| {
            if let Some((_, request)) = self.asked.take_if(|(at, _)| *at == pass) {
                self.app.ops.submit(request);
                while !self.app.is_asking() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            pass += 1;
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

    /// From now on, this is a computer with a touch screen.
    fn touch(&mut self) {
        for phase in [egui::TouchPhase::Start, egui::TouchPhase::End] {
            self.frame(vec![Event::Touch {
                device_id: egui::TouchDeviceId(1),
                id: egui::TouchId(1),
                phase,
                pos: Pos2::ZERO,
                force: None,
            }]);
        }
    }

    /// Draw frames until all of the folder and nothing else is shown.
    fn shows(&mut self, files: &[&PathBuf]) {
        self.wait(&|app| app.ops.jobs().iter().all(|j| j.state.is_finished()));
        self.shows_while_asking(files);
    }

    /// As [`shows`](Self::shows), while jobs wait for an answer.
    fn shows_while_asking(&mut self, files: &[&PathBuf]) {
        self.wait(&|app| app.ws.tab().visible_paths().eq(files.iter().copied()));
    }

    fn wait(&mut self, until: &dyn Fn(&FilespaceApp) -> bool) {
        let start = Instant::now();
        loop {
            self.frame(vec![]);
            if until(&self.app) {
                return;
            }
            let shown: Vec<_> = self.app.ws.tab().visible_paths().collect();
            assert!(start.elapsed() < Duration::from_secs(60), "{shown:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A job that has to ask first, so that the ones after it wait.
    fn ask_something(&mut self, profile: &Path) -> crate::fs::ops::JobId {
        let [file, folder] = ["file", "elsewhere"].map(|name| profile.join(name));
        fs::create_dir_all(&folder).unwrap();
        fs::write(&file, "").unwrap();
        fs::write(folder.join("file"), "another one").unwrap();
        self.app.ops.submit(OpRequest::Copy {
            sources: vec![file],
            dest_dir: folder,
        })
    }

    /// Delete `files` with the cursor at the first. Returns where it is then.
    fn delete(&mut self, files: &[&PathBuf]) -> Option<PathBuf> {
        self.app.ws.tab_mut().cursor = Some(files[0].clone());
        let files = files.iter().map(|file| file.to_path_buf()).collect();
        let delete = Action::DeletePaths(SelectedSources::capture(files));
        self.app.execute(&self.ctx.clone(), delete);
        self.app.ws.tab().cursor.clone()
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

/// The bar at the bottom says how many of the selected files a filter hides, also when that changes.
#[test]
fn the_number_of_hidden_selected_files_is_up_to_date() {
    let name = "the_number_of_hidden_selected_files_is_up_to_date";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let files = ["a.txt", "b.txt", "c.md"].map(|name| dir.join(name));
    for file in &files {
        fs::write(file, "12345").unwrap();
    }
    let mut screen = Screen::new(dir);
    screen.shows(&[&files[0], &files[1], &files[2]]);
    let all: &[&PathBuf] = &[&files[0], &files[1], &files[2]];
    let hidden = "(1 hidden by filter)";
    for (selected, filter, shown, text) in [
        (&files[1..], "", all, "2 selected · 10 B"),
        (&files[1..], "txt", &all[..2], hidden),
        (&files[2..], "txt", &all[..2], hidden),
        (&files[..1], "txt", &all[..2], "1 selected · 5 B"),
        (&files[..1], "md", &all[2..], hidden),
        (&files[..1], "", all, "1 selected · 5 B"),
    ] {
        let tab = screen.app.ws.tab_mut();
        // (only what is different: each of the two alone changes the text)
        let selected = selected.iter().cloned().collect();
        if tab.selection != selected {
            tab.selection = selected;
        }
        if tab.query.text != filter {
            tab.query.text = filter.into();
            tab.visible_dirty = true;
        }
        screen.shows(shown);
        let texts = screen.frame(vec![]);
        let mut said = texts.iter().filter(|(t, _)| t.contains(" selected"));
        assert!(said.next().unwrap().0.ends_with(text), "{texts:?}");
    }
}

/// The size of a folder is counted in the background, so the bar can only have it later.
#[test]
fn the_size_of_a_selected_folder_is_up_to_date() {
    let Some(profile) = own_profile("the_size_of_a_selected_folder_is_up_to_date") else {
        return;
    };
    let dir = profile.join("folder");
    let inner = dir.join("inner");
    fs::create_dir_all(&inner).unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[&inner]);
    screen.app.ws.tab_mut().selection = [inner.clone()].into();
    for (file, text) in [("a", "1 selected · 5 B"), ("b", "1 selected · 10 B")] {
        fs::write(inner.join(file), "12345").unwrap();
        screen.app.dirs.invalidate_stats(&inner);
        let start = Instant::now();
        while !screen.frame(vec![]).iter().any(|(t, _)| t == text) {
            assert!(start.elapsed() < Duration::from_secs(60), "{text}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // the folders are only kept as long as they are selected
    let kept = |screen: &Screen| screen.app.ws.tab().selection_sums.borrow().dirs.len();
    assert_eq!(kept(&screen), 1);
    screen.app.ws.tab_mut().selection.clear();
    screen.frame(vec![]);
    assert_eq!(kept(&screen), 0);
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

    // a click on the name of the column turns the files around, also through a message
    let texts = screen.frame(vec![]);
    let (_, name) = texts.iter().find(|(text, _)| text == "Name").unwrap();
    let sort = click(*name);
    let message = Toast {
        text: ("x".repeat(60) + "\n").repeat(40),
        until: Instant::now() + Duration::from_secs(600),
        error: false,
    };
    for (file, messages) in [(&one, vec![]), (&three, vec![]), (&three, vec![message])] {
        screen.app.toasts = messages;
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
    screen.app.toasts.clear();

    // The last click is for a file that has moved. So it is forgotten, and so is Delete, also if
    // it is held on. Nothing stays selected.
    let on_three = screen.click(&three);
    let held = delete[0][..1].to_vec();
    let clicks = [sort.concat(), on_two.concat(), on_three.concat()];
    screen.take(&[clicks.concat(), held.clone()], 0);
    for events in [held.clone(), held, delete[0][1..].to_vec()] {
        screen.frame(events);
    }
    assert!(screen.app.ws.tab().targets().is_empty());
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
    screen.app.popup = Some(Popup::Dialog(Dialog::About { copied: false }));
    screen.frame(vec![]);
    screen.frame(vec![]);
    screen.take(&[&down[..], &enter].concat(), 0);
    assert!(screen.app.popup.is_none());
}

/// The row that was clicked isn't drawn any more once another tab is open, or once the files are
/// sorted the other way.
#[test]
fn a_click_that_gets_lost_does_not_delete_another_file() {
    let Some(profile) = own_profile("a_click_that_gets_lost_does_not_delete_another_file") else {
        return;
    };
    let [first, dir] = ["first", "files"].map(|name| profile.join(name));
    for dir in [&first, &dir] {
        fs::create_dir(dir).unwrap();
        for n in 100..300 {
            fs::write(dir.join(format!("{n}.txt")), "").unwrap();
        }
    }
    let files = |dir: &PathBuf| fs::read_dir(dir).unwrap().count();
    let shown = |screen: &mut Screen| {
        let start = Instant::now();
        while screen.app.ws.tab().visible_paths().count() < 200 {
            assert!(start.elapsed() < Duration::from_secs(60));
            screen.frame(vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        screen.frame(vec![]);
        screen.frame(vec![])
    };
    let mut screen = Screen::new(dir.clone());
    shown(&mut screen);
    let selected = dir.join("101.txt");
    let (on_selected, on_row) = (
        screen.click(&selected).concat(),
        screen.click(&dir.join("103.txt")).concat(),
    );
    let tab = |screen: &Screen| {
        let tab = screen.app.ws.tab().id;
        let id = egui::Id::new(("tab", screen.app.ws.focused, tab));
        click(screen.ctx.read_response(id).unwrap().rect.center()).concat()
    };
    let delete = key(Key::Delete, Modifiers::NONE);

    screen.frame(on_selected);
    screen
        .app
        .navigate(None, first.clone(), Destination::NewTab);
    shown(&mut screen);
    screen
        .app
        .ws
        .panel_mut(screen.app.ws.focused)
        .unwrap()
        .active = 0;
    screen.frame(vec![]);
    screen.frame(vec![]);
    assert_eq!(
        screen.app.ws.tab().targets(),
        std::slice::from_ref(&selected)
    );
    let open = tab(&screen);
    let select = |screen: &mut Screen| {
        screen.app.ws.tab_mut().selection.insert(selected.clone());
        screen.frame(vec![]);
        assert_eq!(
            screen.app.ws.tab().targets(),
            std::slice::from_ref(&selected)
        );
    };
    // (Delete comes in the same frame or in the next one)
    for ends in [0, 2] {
        // in another tab
        let focused = screen.app.ws.focused;
        screen.app.ws.panel_mut(focused).unwrap().active = 1;
        shown(&mut screen);
        screen.take(&[open.clone(), on_row.clone(), delete.clone()], ends);
        assert!(screen.app.ws.tab().location == dir, "{ends}");
        assert!(screen.app.ws.tab().targets().is_empty(), "{ends}");
        select(&mut screen);
        // sorted the other way
        let before = screen.app.ws.tab().prefs.sort.ascending;
        let texts = screen.frame(vec![]);
        let (_, name) = texts.iter().find(|(text, _)| text == "Name").unwrap();
        let sort = click(*name).concat();
        screen.take(&[sort, on_row.clone(), delete.clone()], ends);
        assert_ne!(screen.app.ws.tab().prefs.sort.ascending, before, "{ends}");
        assert!(screen.app.ws.tab().targets().is_empty(), "{ends}");
        select(&mut screen);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(screen.app.ops.jobs().is_empty());
    assert_eq!([&first, &dir].map(files), [200; 2]);
    // (it would have been deleted)
    screen.take(&[delete], 0);
    let start = Instant::now();
    while selected.exists() {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Screen readers still find the file with the cursor when it isn't on the screen any more, but egui must not.
#[test]
fn a_click_on_the_cursor_that_gets_lost_does_not_delete_another_file() {
    let name = "a_click_on_the_cursor_that_gets_lost_does_not_delete_another_file";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let dir = profile.join("files");
    let cursor = &dir.join("folder");
    fs::create_dir_all(cursor).unwrap();
    let files: Vec<PathBuf> = (100..300).map(|n| dir.join(format!("{n}.txt"))).collect();
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let mut screen = Screen::new(dir.clone());
    screen.ctx.enable_accesskit();
    screen.app.cfg.animations = false;
    screen.app.cfg.click_mode = crate::config::ClickMode::SingleFolders;
    // (or the button is held for too long to be a click)
    screen.step = 0.01;
    screen.shows(&[cursor].into_iter().chain(&files).collect::<Vec<_>>());
    let selected = &files[3];
    // (Delete comes in the same frame or in the next one, and the folder can be back by then)
    for (ends, is_back) in [(0, false), (1, false), (0, true), (1, true)] {
        let tab = screen.app.ws.tab_mut();
        tab.selection = [selected.clone()].into();
        tab.cursor = Some(cursor.clone());
        tab.jump = Some(Edge::Top);
        (0..4).for_each(|_| drop(screen.frame(vec![])));
        let [there, press, release] = screen.click(cursor);
        screen.take(&[there, press], 0);
        screen.app.ws.tab_mut().jump = Some(Edge::Bottom);
        (0..4).for_each(|_| drop(screen.frame(vec![])));
        assert_eq!(screen.row(cursor), None, "it is still on the screen");
        if is_back {
            screen.app.ws.tab_mut().jump = Some(Edge::Top);
            (0..4).for_each(|_| drop(screen.frame(vec![])));
            assert!(screen.row(cursor).is_some_and(|row| row.is_positive()));
        }
        assert_eq!(
            screen.app.ws.tab().targets(),
            std::slice::from_ref(selected)
        );
        screen.take(&[release, key(Key::Delete, Modifiers::NONE)], ends);
        assert_eq!(screen.app.ws.tab().location, dir, "{ends} {is_back}");
        assert!(screen.app.ws.tab().targets().is_empty(), "{ends} {is_back}");
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(screen.app.ops.jobs().is_empty());
    assert!(selected.exists());
}

/// Someone can choose a letter as a key, also for what can be done while a field has the keyboard.
#[test]
fn a_letter_that_is_a_key_is_not_typed() {
    let Some(profile) = own_profile("a_letter_that_is_a_key_is_not_typed") else {
        return;
    };
    let mut screen = Screen::new(profile.join("files"));
    let keys = &mut screen.app.cfg.keymap.overrides;
    keys.insert(CommandId::KeyboardShortcuts, vec!["?".into()]);
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::Filter);
    screen.frame(vec![]);
    screen.frame(vec![]);
    let letter = |k, text: &str| {
        let [press, release] = <[Event; 2]>::try_from(key(k, Modifiers::NONE)).unwrap();
        vec![press, Event::Text(text.into()), release]
    };
    screen.frame(letter(Key::A, "a"));
    assert!(screen.app.popup.is_none());
    screen.frame(letter(Key::Questionmark, "?"));
    screen.frame(vec![]);
    assert!(screen.app.popup.take().is_some());
    assert_eq!(screen.app.ws.tab().query.text, "a");

    // nor is anything pasted with one that has another meaning
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    let [press, release] = <[Event; 2]>::try_from(key(Key::V, ctrl)).unwrap();
    let paste = vec![press, Event::Paste("b".into()), release];
    for (key, text) in [("?", "ab"), ("Ctrl+V", "ab")] {
        let keys = &mut screen.app.cfg.keymap.overrides;
        keys.insert(CommandId::KeyboardShortcuts, vec![key.into()]);
        screen.app.bindings = screen.app.cfg.keymap.bindings();
        screen.app.run(&ctx, CommandId::Filter);
        (0..3).for_each(|_| drop(screen.frame(vec![])));
        screen.frame(paste.clone());
        screen.frame(vec![]);
        assert_eq!(screen.app.ws.tab().query.text, text, "{key}");
        assert_eq!(screen.app.popup.is_some(), key == "Ctrl+V");
    }
}

/// What is behind the window can be nearer than the next shortcut, and can't have the keyboard.
#[test]
fn the_arrow_keys_stay_in_the_list_of_shortcuts() {
    let Some(profile) = own_profile("the_arrow_keys_stay_in_the_list_of_shortcuts") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    for n in 100..200 {
        fs::write(dir.join(format!("{n}.txt")), "").unwrap();
    }
    let mut screen = Screen::new(dir);
    screen.size = vec2(800.0, 480.0);
    (0..10).for_each(|_| drop(screen.frame(vec![])));
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::KeyboardShortcuts);
    let mut press = |key| {
        let event = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        screen.frame(vec![event(true)]);
        screen.frame(vec![event(false)]);
        (0..3).for_each(|_| drop(screen.frame(vec![])));
        let at = screen.ctx.memory(|m| m.focused()).unwrap();
        screen.ctx.read_response(at).unwrap()
    };
    let field = press(Key::Home).id;
    let (mut row, mut ways) = (press(Key::Tab), vec![]);
    for way in [
        Key::ArrowDown,
        Key::ArrowRight,
        Key::ArrowUp,
        Key::ArrowLeft,
    ] {
        let mut steps = 0;
        loop {
            let next = press(way);
            if next.id == row.id || next.id == field {
                break;
            }
            let same_column = next.rect.left() == row.rect.left();
            let is_up_or_down = matches!(way, Key::ArrowUp | Key::ArrowDown);
            assert_eq!(same_column, is_up_or_down, "{way:?}: {row:?} {next:?}");
            (row, steps) = (next, steps + 1);
        }
        ways.push(steps);
    }
    // (up from the first one leads to the field, and nothing is beside that)
    assert!(ways[0] > 15 && ways[2] > 15, "{ways:?}");
    assert_eq!((ways[1], ways[3]), (1, 0));
    assert_eq!(screen.ctx.memory(|m| m.focused()), Some(field));
}

/// As if each had its own frame. And nothing that comes after the window is for the files.
#[test]
fn quick_keys_work_one_after_the_other_in_the_list_of_shortcuts() {
    let Some(profile) = own_profile("quick_keys_work_one_after_the_other_in_the_list_of_shortcuts")
    else {
        return;
    };
    let dir = profile.join("files");
    let file = &dir.join("file");
    fs::create_dir(&dir).unwrap();
    fs::write(file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.step = 0.01;
    screen.shows(&[file]);
    screen.app.ws.tab_mut().selection = [file.clone()].into();
    let [tab, enter, delete, escape, up, down, page] = [
        Key::Tab,
        Key::Enter,
        Key::Delete,
        Key::Escape,
        Key::ArrowUp,
        Key::ArrowDown,
        Key::PageDown,
    ]
    .map(|k| key(k, Modifiers::NONE));
    let held = [&down[..1], &down].concat();
    let typed = vec![Event::Text("copy as path".into())];
    for (pressed, command) in [
        (&[&tab, &enter][..], Some(CommandId::GoBack)),
        (&[&tab, &down, &enter], Some(CommandId::GoForward)),
        (&[&tab, &down, &down, &enter], Some(CommandId::GoUp)),
        (
            &[&tab, &down, &down, &up, &enter],
            Some(CommandId::GoForward),
        ),
        (&[&tab, &held, &enter], Some(CommandId::GoUp)),
        (&[&tab, &down, &enter, &down], Some(CommandId::GoForward)),
        // (the field is above the first one, and there these scroll)
        (&[&tab, &up, &down, &tab, &enter], Some(CommandId::GoBack)),
        (&[&tab, &up, &up, &tab, &enter], Some(CommandId::GoBack)),
        (&[&page, &tab, &down, &enter], Some(CommandId::GoForward)),
        (&[&typed, &tab, &enter], Some(CommandId::CopyPath)),
        (&[&tab, &enter, &delete], Some(CommandId::GoBack)),
        (&[&escape, &delete], None),
    ] {
        for at_once in [true, false] {
            let ctx = screen.ctx.clone();
            screen.app.run(&ctx, CommandId::KeyboardShortcuts);
            (0..3).for_each(|_| drop(screen.frame(vec![])));
            let mut keys = match at_once {
                true => vec![pressed.iter().copied().flatten().cloned().collect()],
                false => pressed.iter().map(|k| k.to_vec()).collect::<Vec<_>>(),
            }
            .into_iter();
            let is_open = |screen: &Screen| {
                let popup = &screen.app.popup;
                matches!(popup, Some(Popup::Dialog(Dialog::Shortcuts(_))))
            };
            for _ in 0..10 {
                if is_open(&screen) {
                    screen.frame(keys.next().unwrap_or_default());
                }
            }
            let what = format!("{pressed:?} {at_once}");
            match screen.app.popup.take() {
                Some(Popup::Options(options)) => assert_eq!(options.reveal, command, "{what}"),
                None => assert_eq!(command, None, "{what}"),
                _ => panic!("still open: {what}"),
            }
            screen.frame(vec![]);
            assert!(screen.app.ops.jobs().is_empty() && file.exists(), "{what}");
        }
    }
}

/// Another one is there by then, and the files behind the window have nothing to do with it.
#[test]
fn a_late_click_in_the_list_of_shortcuts_does_nothing() {
    let Some(profile) = own_profile("a_late_click_in_the_list_of_shortcuts_does_nothing") else {
        return;
    };
    let dir = profile.join("files");
    let file = &dir.join("file");
    fs::create_dir(&dir).unwrap();
    fs::write(file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[file]);
    screen.app.ws.tab_mut().selection = [file.clone()].into();
    screen.app.ws.tab_mut().cursor = Some(file.clone());
    let [typed, more] = ["copy", " as"].map(|t| vec![Event::Text(t.into())]);
    let page = key(Key::PageDown, Modifiers::NONE);
    for (before, late, on, opens) in [
        (&typed, &more, CommandId::Copy, None),
        (&vec![], &page, CommandId::GoBack, None),
        // (the list is still scrolled, but what was found can be seen at once)
        (&typed, &vec![], CommandId::Copy, Some(CommandId::Copy)),
    ] {
        let ctx = screen.ctx.clone();
        screen.app.run(&ctx, CommandId::KeyboardShortcuts);
        (0..3).for_each(|_| drop(screen.frame(vec![])));
        let texts = screen.frame(before.clone());
        let (_, at) = texts.iter().rfind(|(text, _)| text == on.label()).unwrap();
        screen.frame([late.clone(), click(*at).concat()].concat());
        (0..3).for_each(|_| drop(screen.frame(vec![])));
        let opened = match screen.app.popup.take() {
            Some(Popup::Options(options)) => options.reveal,
            Some(Popup::Dialog(Dialog::Shortcuts(_))) => None,
            _ => panic!("closed: {late:?}"),
        };
        assert_eq!(opened, opens, "{late:?}");
        let tab = screen.app.ws.tab();
        assert!(tab.selection.contains(file) && tab.cursor.as_ref() == Some(file));
        screen.frame(vec![]);
    }
}

/// The button that jumps to the bottom is still there then, but it does nothing any more.
#[test]
fn files_stay_selected_when_a_key_does_what_the_held_button_would() {
    let name = "files_stay_selected_when_a_key_does_what_the_held_button_would";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let files: Vec<PathBuf> = (100..300).map(|n| dir.join(format!("{n}.txt"))).collect();
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let mut screen = Screen::new(dir);
    screen.app.cfg.animations = false;
    screen.step = 0.01;
    screen.shows(&files.iter().collect::<Vec<_>>());
    screen.app.ws.tab_mut().selection = [files[3].clone()].into();
    let id = egui::Id::new(("f_jump", screen.app.ws.tab().id, CommandId::JumpToBottom));
    let button = |screen: &Screen| screen.ctx.read_response(id).unwrap();
    let [there, press, release] = click(button(&screen).rect.center());
    screen.take(&[there, press], 0);
    let keys = key(Key::ArrowDown, Modifiers::ALT | Modifiers::SHIFT);
    screen.frame(keys);
    (0..4).for_each(|_| drop(screen.frame(vec![])));
    assert!(
        !button(&screen).sense.interactive(),
        "it isn't at the bottom"
    );
    screen.frame(release);
    assert_eq!(screen.app.ws.tab().targets(), &files[3..4]);
}

/// A press right beside the row with the cursor is one on it for egui, also if it gets lost. (On a touch screen, what is
/// under the pointer there is the list.)
#[test]
fn a_click_beside_the_cursor_that_gets_lost_does_not_delete_another_file() {
    let name = "a_click_beside_the_cursor_that_gets_lost_does_not_delete_another_file";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let dir = profile.join("files");
    let cursor = &dir.join("folder");
    fs::create_dir_all(cursor).unwrap();
    let files: Vec<PathBuf> = (100..300).map(|n| dir.join(format!("{n}.txt"))).collect();
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let all: Vec<_> = [cursor].into_iter().chain(&files).collect();
    let selected = &files[3];
    for has_reader in [false, true] {
        let mut screen = Screen::new(dir.clone());
        if has_reader {
            screen.ctx.enable_accesskit();
        }
        screen.app.cfg.animations = false;
        screen.app.cfg.click_mode = crate::config::ClickMode::SingleFolders;
        // (or the button is held for too long to be a click)
        screen.step = 0.01;
        let ctx = screen.ctx.clone();
        screen.app.run(&ctx, CommandId::ViewColumns);
        screen.shows(&all);
        screen.touch();
        let press_beside = |screen: &mut Screen| {
            let tab = screen.app.ws.tab_mut();
            tab.selection = [selected.clone()].into();
            tab.cursor = Some(cursor.clone());
            tab.jump = Some(Edge::Top);
            (0..4).for_each(|_| drop(screen.frame(vec![])));
            let row = screen.row(cursor).unwrap();
            let [there, press, release] = click(row.center_bottom() + egui::vec2(0., 1.));
            screen.take(&[there, press], 0);
            release
        };
        for (ends, is_back) in [(0, false), (1, false), (0, true), (1, true)] {
            let release = press_beside(&mut screen);
            screen.app.ws.tab_mut().jump = Some(Edge::Bottom);
            for n in 0..6 {
                screen.frame(vec![]);
                // (it stays away for as long as the button is held)
                assert!(n < 3 || screen.row(cursor).is_none(), "{n}");
            }
            if is_back {
                screen.app.ws.tab_mut().jump = Some(Edge::Top);
                (0..4).for_each(|_| drop(screen.frame(vec![])));
                assert!(screen.row(cursor).is_some_and(|row| row.is_positive()));
            }
            screen.take(&[release, key(Key::Delete, Modifiers::NONE)], ends);
            let tab = screen.app.ws.tab();
            assert_eq!(tab.location, dir, "{has_reader} {ends} {is_back}");
            assert!(tab.targets().is_empty(), "{has_reader} {ends} {is_back}");
        }
        // (if it stays where it is, the folder opens)
        let release = press_beside(&mut screen);
        screen.frame(release);
        screen.frame(vec![]);
        assert_eq!(&screen.app.ws.tab().location, cursor);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(selected.exists());
}

/// As above, but a key that is held has opened the other tab, or the list scrolls after the click.
#[test]
fn a_click_that_gets_lost_later_does_not_delete_another_file_either() {
    let name = "a_click_that_gets_lost_later_does_not_delete_another_file_either";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let files: Vec<PathBuf> = (100..300).map(|n| dir.join(format!("{n}.txt"))).collect();
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let mut screen = Screen::new(dir.clone());
    screen.shows(&files.iter().collect::<Vec<_>>());
    let delete = key(Key::Delete, Modifiers::NONE);
    let targets = |screen: &Screen| screen.app.ws.tab().targets();
    let start = |screen: &mut Screen, file: &PathBuf| {
        let tab = screen.app.ws.tab_mut();
        tab.selection = [file.clone()].into();
        tab.cursor = Some(file.clone());
        tab.scroll_to_cursor = true;
        for _ in 0..20 {
            screen.frame(vec![]);
        }
    };
    for animated in [true, false] {
        screen.app.cfg.animations = animated;
        for (page, from) in [(Key::End, 0), (Key::PageDown, 0), (Key::Home, 199)] {
            // wherever a frame ends
            for ends in 0..4 {
                start(&mut screen, &files[from]);
                let clicked = files.iter().filter(|f| screen.row(f).is_some()).nth(3);
                let clicked = clicked.unwrap().clone();
                let [_, press, release] = screen.click(&clicked);
                let to = key(page, Modifiers::NONE).to_vec();
                let clicked = screen.take(&[to, press, release], ends);
                let left = targets(&screen);
                let place = format!("{page:?} {ends:b} {animated}");
                assert!(
                    left.is_empty() || left.first() == clicked.as_ref(),
                    "{place}: {left:?} {clicked:?}"
                );
            }
        }
    }

    // a second tab with a file selected, and Ctrl+Page Down held on
    let other = profile.join("other");
    fs::create_dir(&other).unwrap();
    let kept = other.join("1.txt");
    fs::write(&kept, "").unwrap();
    start(&mut screen, &files[0]);
    let first = screen.click(&files[2]);
    screen.app.navigate(None, other, Destination::NewTab);
    screen.shows(&[&kept]);
    let focused = screen.app.ws.focused;
    let next = key(Key::PageDown, Modifiers::CTRL);
    for ends in 0..32 {
        let panel = screen.app.ws.panel_mut(focused).unwrap();
        panel.active = 1;
        panel.tabs[1].selection = [kept.clone()].into();
        screen.frame(vec![]);
        screen.frame(next[..1].to_vec());
        assert_eq!(screen.app.ws.panel_mut(focused).unwrap().active, 0);
        screen.frame(vec![]);
        let [_, press, release] = first.clone();
        let steps = [
            next[..1].to_vec(),
            next[1..].to_vec(),
            press,
            release,
            delete.to_vec(),
        ];
        screen.take(&steps, ends);
        screen.frame(vec![]);
        assert!(
            kept.exists() && screen.app.ops.jobs().is_empty(),
            "{ends:b}"
        );
        assert_eq!(screen.app.ws.panel_mut(focused).unwrap().active, 1);
    }
}

/// Keys that come before the files of a folder are there don't choose any of the one before.
#[test]
fn the_folder_that_was_opened_is_not_deleted() {
    let Some(profile) = own_profile("the_folder_that_was_opened_is_not_deleted") else {
        return;
    };
    let dir = profile.join("files");
    let [a, b] = ["a", "b"].map(|name| dir.join(name));
    let inside = a.join("1.txt");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(&inside, "").unwrap();
    let mut screen = Screen::new(dir.clone());
    let press = |k| key(k, Modifiers::NONE).to_vec();
    for ends in 0..8 {
        screen.shows(&[&a, &b]);
        screen.frame(screen.click(&a).concat());
        let steps = [press(Key::Enter), press(Key::ArrowDown), press(Key::Delete)];
        // (the new listing arrives between two frames at the earliest)
        screen.take(&steps, ends);
        assert_eq!(screen.app.ws.tab().location, a, "{ends:b}");
        assert!(a.exists() && b.exists(), "{ends:b}");
        // (that one can have been there already)
        let start = Instant::now();
        while !screen.app.ops.jobs().iter().all(|j| j.state.is_finished()) {
            assert!(start.elapsed() < Duration::from_secs(60));
            screen.frame(vec![]);
        }
        assert!(a.exists() && b.exists(), "{ends:b}");
        fs::write(&inside, "").unwrap();
        screen
            .app
            .navigate(None, dir.clone(), Destination::CurrentTab);
    }
    // once they are there, any of them can be chosen, in a view of all folders in it too
    screen.shows(&[&a, &b]);
    screen.frame(key(Key::E, Modifiers::CTRL).to_vec());
    let start = Instant::now();
    while !screen.app.ws.tab().visible_paths().any(|p| *p == inside) {
        assert!(start.elapsed() < Duration::from_secs(60));
        screen.frame(vec![]);
    }
    screen.app.ws.tab_mut().selection = [inside.clone()].into();
    screen.frame(vec![]);
    assert_eq!(screen.app.ws.tab().targets(), [inside]);
}

/// A file is dropped where it was dragged to on the screen, not in the Trash that a key has shown.
#[test]
fn files_are_not_dropped_in_a_tab_that_was_not_seen() {
    let Some(profile) = own_profile("files_are_not_dropped_in_a_tab_that_was_not_seen") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir.clone());
    screen.shows(&[&file]);
    let trash = profile.join("data/Trash/files");
    fs::create_dir_all(&trash).unwrap();
    screen
        .app
        .navigate(None, trash.clone(), Destination::NewTab);
    let focused = screen.app.ws.focused;
    let button = |pos, pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    // (the last ones go back in the same tab, where the free space of the view stays the same)
    let other_tab =
        [(false, 0), (false, 1), (false, 2), (true, 7)].map(|(seen, ends)| (seen, ends, false));
    let same_tab = [(false, 0), (false, 1), (false, 2)].map(|(seen, ends)| (seen, ends, true));
    for (seen, ends, back) in same_tab.into_iter().chain(other_tab) {
        screen.app.ws.panel_mut(focused).unwrap().active = 0;
        if back {
            for folder in [&trash, &dir] {
                screen
                    .app
                    .navigate(None, folder.clone(), Destination::CurrentTab);
            }
        }
        screen.shows(&[&file]);
        let row = screen.row(&file).unwrap();
        let start = row.left_center() + vec2(16., 0.);
        let to = start + vec2(40., 200.);
        screen.frame(vec![Event::PointerMoved(start), button(start, true)]);
        screen.frame(vec![Event::PointerMoved(start + vec2(20., 20.))]);
        screen.frame(vec![Event::PointerMoved(to)]);
        assert!(egui::DragAndDrop::has_any_payload(&screen.ctx));
        let next = match back {
            true => key(Key::Backspace, Modifiers::NONE),
            false => key(Key::PageDown, Modifiers::CTRL),
        };
        let empty = if seen {
            vec![Event::PointerMoved(to)]
        } else {
            vec![]
        };
        screen.take(&[next, empty, vec![button(to, false)]], ends);
        assert_eq!(screen.app.ws.tab().location, trash, "{ends:b} {back}");
        let wait = Instant::now();
        while wait.elapsed() < Duration::from_millis(300) {
            screen.frame(vec![]);
        }
        assert_eq!(file.exists(), !seen, "{ends:b} {back}");
        if back {
            let there = dir.clone();
            screen.app.navigate(None, there, Destination::CurrentTab);
        }
    }
}

/// The field for a path gets the keyboard only when it is drawn. A key that comes before that, in the
/// same frame or in the next one, isn't for the files.
#[test]
fn delete_right_after_the_key_for_the_path_deletes_nothing() {
    let Some(profile) = own_profile("delete_right_after_the_key_for_the_path_deletes_nothing")
    else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[&file]);
    let (path, delete) = (
        key(Key::L, Modifiers::CTRL),
        key(Key::Delete, Modifiers::NONE),
    );
    for ends in 0..8 {
        screen.frame(screen.click(&file).concat());
        assert_eq!(screen.app.ws.tab().targets(), std::slice::from_ref(&file));
        let steps = [
            path[..1].to_vec(),
            path[1..].to_vec(),
            delete[..1].to_vec(),
            delete[1..].to_vec(),
        ];
        screen.take(&steps, ends);
        screen.frame(vec![]);
        assert!(screen.app.ws.tab().location_edit.is_some());
        assert!(
            file.exists() && screen.app.ops.jobs().is_empty(),
            "{ends:b}"
        );
        screen.frame(key(Key::Escape, Modifiers::NONE).to_vec());
        screen.frame(vec![]);
        assert!(screen.app.ws.tab().location_edit.is_none());
    }
}

/// The columns show no file twice while a folder is read, and none that isn't in it.
#[test]
fn columns_show_what_is_in_their_folder() {
    let Some(profile) = own_profile("columns_show_what_is_in_their_folder") else {
        return;
    };
    let dir = profile.join("files");
    let [a, b] = ["a", "b"].map(|name| dir.join(name));
    let (inside, deep) = (a.join("deep"), a.join("deep/1.txt"));
    fs::create_dir_all(&inside).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(&deep, "").unwrap();
    let mut screen = Screen::new(dir.clone());
    screen.app.ws.tab_mut().prefs.mode = ViewMode::Columns;
    screen.shows(&[&a, &b]);
    let columns = |screen: &Screen| -> Vec<(PathBuf, Vec<PathBuf>)> {
        let columns = crate::ui::views::columns::frames(screen.app.ws.tab()).into_iter();
        let paths = |c: &crate::workspace::BrowserColumn| {
            c.entries.iter().map(|e| e.path.clone()).collect()
        };
        columns.map(|c| (c.path.clone(), paths(&c))).collect()
    };
    let top = (dir.clone(), vec![a.clone(), b.clone()]);
    // one whose files aren't known yet
    screen
        .app
        .navigate(None, a.clone(), Destination::CurrentTab);
    screen.app.recompute_visible();
    assert_eq!(columns(&screen), [top.clone(), (a.clone(), vec![])]);
    screen.shows(&[&inside]);
    let middle = (a.clone(), vec![inside.clone()]);
    assert_eq!(columns(&screen), [top.clone(), middle.clone()]);
    // one that the last column has shown already
    screen.app.ws.tab_mut().cursor = Some(inside.clone());
    let start = Instant::now();
    while columns(&screen).last().unwrap().1 != [deep.clone()] {
        assert!(start.elapsed() < Duration::from_secs(60));
        screen.app.ws.tab_mut().visible_dirty = true;
        screen.frame(vec![]);
    }
    screen
        .app
        .navigate(None, inside.clone(), Destination::CurrentTab);
    screen.app.recompute_visible();
    let last = (inside.clone(), vec![deep.clone()]);
    assert_eq!(columns(&screen), [top.clone(), middle, last]);
    screen.shows(&[&deep]);
    // and back to the first one, with both clicks on a folder there in one frame
    let id = |screen: &Screen, path: &PathBuf| egui::Id::new(("row", screen.app.ws.tab().id, path));
    screen.frame(vec![]);
    let row = screen.ctx.read_response(id(&screen, &b)).unwrap().rect;
    let clicks = [click(row.center()), click(row.center())].concat().concat();
    screen.frame(clicks);
    assert_eq!(screen.app.ws.tab().location, b);
    screen.shows(&[]);
    assert_eq!(columns(&screen), [top, (b, vec![])]);
}

#[test]
fn a_key_that_is_held_on_does_not_delete_for_good() {
    let Some(profile) = own_profile("a_key_that_is_held_on_does_not_delete_for_good") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[&file]);
    screen.frame(screen.click(&file).concat());
    let enter = key(Key::Enter, Modifiers::NONE);
    screen.frame([key(Key::Delete, Modifiers::SHIFT), enter[..1].to_vec()].concat());
    for _ in 0..30 {
        screen.frame(enter[..1].to_vec());
        std::thread::sleep(Duration::from_millis(10));
    }
    // It doesn't press the button that has the keyboard, either.
    for _ in 0..2 {
        screen.frame(key(Key::Tab, Modifiers::NONE).to_vec());
        screen.frame(enter[..1].to_vec());
    }
    let Some(Popup::Dialog(Dialog::Confirm { then, .. })) = &screen.app.popup else {
        panic!("no question");
    };
    assert!(then.can_be_confirmed() && file.exists());
    screen.frame(enter[1..].to_vec());
    screen.frame(enter);
    screen.shows(&[]);
    assert!(!file.exists() && screen.app.popup.is_none());
}

#[test]
fn another_button_does_not_drop_files_in_the_trash() {
    let Some(profile) = own_profile("another_button_does_not_drop_files_in_the_trash") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    // (without it, the sidebar has no Trash)
    fs::create_dir_all(profile.join("data/Trash/files")).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[&file]);
    let texts = screen.frame(vec![]);
    let (_, trash) = texts.iter().find(|(text, _)| text == "Trash").unwrap();
    let from = screen.row(&file).unwrap().left_center() + vec2(16., 0.);
    let button = |button, pos, pressed| Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: Modifiers::NONE,
    };
    for (by, is_dropped) in [
        (PointerButton::Middle, false),
        (PointerButton::Primary, true),
    ] {
        let start = [
            Event::PointerMoved(from),
            button(PointerButton::Primary, from, true),
            Event::PointerMoved(from + vec2(0., 40.)),
        ];
        for event in start {
            screen.frame(vec![event]);
        }
        assert!(egui::DragAndDrop::has_any_payload(&screen.ctx));
        let away = pos2(550., 5.);
        screen.frame(vec![
            button(PointerButton::Middle, from, true),
            Event::PointerMoved(*trash),
            button(by, *trash, false),
            Event::PointerMoved(away),
            button(PointerButton::Primary, away, false),
        ]);
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        assert!(!egui::DragAndDrop::has_any_payload(&screen.ctx));
        assert_eq!(!screen.app.ops.jobs().is_empty(), is_dropped, "{by:?}");
        assert!(screen.app.popup.is_none());
    }
    screen.shows(&[]);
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
    let asks = |screen: &Screen, expected: bool| {
        let start = Instant::now();
        // (without a question, the files have to be there before they are written again)
        let is_done = || screen.app.ops.jobs().iter().all(|j| j.state.is_finished());
        while asks_now(screen) != expected || !expected && !is_done() {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let copy = || OpRequest::Copy {
        sources: vec![from.join("1.txt")],
        dest_dir: dir.clone(),
    };
    let ask = |screen: &mut Screen| {
        let id = screen.app.ops.submit(copy());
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
    let keys = [Key::ArrowDown, Key::ArrowUp].map(|k| key(k, Modifiers::NONE));
    let more = [Key::Tab, Key::Space, Key::Enter].map(|k| key(k, Modifiers::NONE));
    screen.app.cfg.breadcrumb_popup = true;
    let lists = [CommandId::GoTo, CommandId::KeyboardShortcuts].map(Some);
    let over = [None].into_iter().chain(lists);
    for (over, by) in over.flat_map(|over| [(over, &overwrite), (over, &more)]) {
        if let Some(list) = over {
            screen.app.run(&screen.ctx.clone(), list);
        }
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        assert_eq!(screen.app.popup.is_some(), over.is_some());
        ask(&mut screen);
        screen.take(&[&keys, &by[..]].concat(), 0);
        std::thread::sleep(Duration::from_millis(100));
        assert!(asks_now(&screen), "answered: {over:?}, {by:?}");
        // (Enter was for the list, where it has opened the options, and they are over the question)
        if let Some(Popup::Options(_)) = screen.app.popup {
            screen.app.popup = None;
            screen.frame(vec![]);
        }
        // now it has been on the screen
        screen.frame(vec![]);
        screen.take(&overwrite, 0);
        asks(&screen, false);
        screen.app.popup = None;
    }

    // In the list of shortcuts, the keyboard can be at one of them, or Tab leads there, and then on to the buttons of the
    // question. It is there before the first key, or comes between two of them.
    let [tab, _, enter] = &more;
    let starts = [
        (CommandId::GoTo, 0),
        (CommandId::KeyboardShortcuts, 0),
        (CommandId::KeyboardShortcuts, 1),
        (CommandId::KeyboardShortcuts, 2),
    ];
    for (start, at) in starts
        .into_iter()
        .flat_map(|s| (0..10).map(move |at| (s, at)))
    {
        screen.app.run(&screen.ctx.clone(), start.0);
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        for keys in [tab.clone(), vec![]].into_iter().take(start.1) {
            screen.frame(keys);
        }
        screen.asked = Some((at, copy()));
        screen.frame([vec![tab.clone(); 6].concat(), enter.clone()].concat());
        assert!(screen.asked.is_none(), "not asked: {start:?}, {at}");
        std::thread::sleep(Duration::from_millis(100));
        assert!(asks_now(&screen), "answered: {start:?}, {at}");
        screen.app.popup = None;
        (0..2).for_each(|_| drop(screen.frame(vec![])));
        screen.take(&overwrite, 0);
        asks(&screen, false);
    }

    // The next question comes right after an answer. What was pressed for this one isn't an answer to that.
    for (folder, text) in [(&from, "new"), (&dir, "old")] {
        for name in ["1.txt", "2.txt"] {
            fs::write(folder.join(name), text).unwrap();
        }
    }
    screen.app.run(&screen.ctx.clone(), CommandId::GoTo);
    screen.app.ops.submit(OpRequest::Copy {
        sources: ["1.txt", "2.txt"].map(|name| from.join(name)).into(),
        dest_dir: dir.clone(),
    });
    asks(&screen, true);
    screen.frame(vec![]);
    let texts = screen.frame(vec![]);
    let (_, skip) = texts.iter().find(|(text, _)| text == "Skip").unwrap();
    screen.take(&[click(*skip), overwrite].concat(), 0);
    let about_the_next = |screen: &Screen| {
        let jobs = screen.app.ops.jobs();
        jobs.iter().any(
            |j| matches!(&j.state, JobState::AwaitingDecision(c) if c.source == from.join("2.txt")),
        )
    };
    let start = Instant::now();
    while !about_the_next(&screen) {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(about_the_next(&screen));
    for name in ["1.txt", "2.txt"] {
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), "old", "{name}");
    }
}

fn ask_drop(screen: &mut Screen, file: &Path, dir: &Path, pos: Pos2) {
    fs::write(file, "").unwrap();
    let action = Action::AskDrop {
        placement: None,
        sources: vec![file.to_owned()],
        dest_dir: dir.to_owned(),
        offer: None,
        pos: Some(pos),
    };
    let ctx = screen.ctx.clone();
    screen.app.execute(&ctx, action);
}

/// The file that the menu for a drop is about, and which of `files` were moved.
fn dropped(screen: &Screen, files: &[PathBuf; 2]) -> (Option<PathBuf>, [bool; 2]) {
    let start = Instant::now();
    while !screen.app.ops.jobs().iter().all(|j| j.state.is_finished()) {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
    let menu = screen.app.drop_menu.as_ref();
    let menu = menu.map(|menu| menu.sources.paths()[0].clone());
    (menu, files.each_ref().map(|file| !file.exists()))
}

/// A key can scroll a folder to where the files are dropped, in the same moment.
#[test]
fn files_are_not_dropped_in_a_folder_that_was_beside_them() {
    let Some(profile) = own_profile("files_are_not_dropped_in_a_folder_that_was_beside_them")
    else {
        return;
    };
    let dir = profile.join("files");
    let folders: Vec<PathBuf> = (0..8).map(|n| dir.join(format!("folder {n}"))).collect();
    let files: Vec<PathBuf> = (100..200).map(|n| dir.join(format!("{n}.txt"))).collect();
    for folder in &folders {
        fs::create_dir_all(folder).unwrap();
    }
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let (folder, file) = (&folders[6], &files[0]);
    for by_touch in [false, true] {
        let mut screen = Screen::new(dir.clone());
        screen.app.cfg.animations = false;
        let ctx = screen.ctx.clone();
        screen.app.run(&ctx, CommandId::ViewColumns);
        screen.shows(&folders.iter().chain(&files).collect::<Vec<_>>());
        if by_touch {
            screen.touch();
        }
        for (is_beside, scrolls) in [(false, false), (true, false), (true, true)] {
            let tab = screen.app.ws.tab_mut();
            tab.selection.clear();
            tab.cursor = Some(file.clone());
            tab.jump = Some(Edge::Top);
            (0..4).for_each(|_| drop(screen.frame(vec![])));
            let start = screen.row(file).unwrap().left_center() + vec2(16., 0.);
            let scroll = Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0., -2.),
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::NONE,
            };
            screen.frame(vec![Event::PointerMoved(start), scroll]);
            (0..9).for_each(|_| drop(screen.frame(vec![])));
            let row = screen.row(folder).unwrap();
            let to = match is_beside {
                true => row.center_bottom() + vec2(0., 1.),
                false => row.center(),
            };
            let [_, press, _] = click(start);
            let [_, _, release] = click(to);
            screen.frame(press);
            screen.frame(vec![Event::PointerMoved(start - vec2(0., 20.))]);
            screen.frame(vec![Event::PointerMoved(to)]);
            assert!(egui::DragAndDrop::has_any_payload(&screen.ctx));
            let home = match scrolls {
                true => key(Key::Home, Modifiers::NONE),
                false => vec![],
            };
            screen.take(&[home, release], 0);
            (0..4).for_each(|_| drop(screen.frame(vec![])));
            let now = screen.row(folder).unwrap();
            assert_eq!(now.contains(to), !is_beside || scrolls, "{now} {to}");
            // (it asks what to do with them)
            let asks = screen.app.drop_menu.take().is_some();
            assert_eq!(asks, !is_beside, "{by_touch} {scrolls}");
            assert!(!egui::DragAndDrop::has_any_payload(&screen.ctx));
        }
    }
}

/// A tab goes to the edge of a panel, whatever is right there.
#[test]
fn a_tab_still_splits_the_panel_when_a_row_comes_under_it() {
    let Some(profile) = own_profile("a_tab_still_splits_the_panel_when_a_row_comes_under_it")
    else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let files: Vec<PathBuf> = (100..300).map(|n| dir.join(format!("{n}.txt"))).collect();
    for file in &files {
        fs::write(file, "").unwrap();
    }
    let mut screen = Screen::new(dir);
    screen.app.cfg.animations = false;
    let ctx = screen.ctx.clone();
    for command in [CommandId::NewTab, CommandId::ViewColumns] {
        screen.app.run(&ctx, command);
    }
    screen.shows(&files.iter().collect::<Vec<_>>());
    let tab = screen.app.ws.tab_mut();
    (tab.cursor, tab.jump) = (Some(files[0].clone()), Some(Edge::Top));
    (0..4).for_each(|_| drop(screen.frame(vec![])));
    let to = screen.row(&files[9]).unwrap().left_bottom() + vec2(20., 1.);
    let scroll = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0., -2.),
        phase: egui::TouchPhase::Move,
        modifiers: Modifiers::NONE,
    };
    screen.frame(vec![Event::PointerMoved(to), scroll]);
    (0..9).for_each(|_| drop(screen.frame(vec![])));
    let to = screen.row(&files[9]).unwrap().left_bottom() + vec2(20., 1.);
    let id = egui::Id::new(("tab", screen.app.ws.focused, screen.app.ws.tab().id));
    let start = screen.ctx.read_response(id).unwrap().rect.center();
    let ([_, press, _], [_, _, release]) = (click(start), click(to));
    screen.frame(vec![Event::PointerMoved(start)]);
    screen.frame(press);
    screen.frame(vec![Event::PointerMoved(start + vec2(20., 0.))]);
    screen.frame(vec![Event::PointerMoved(to)]);
    assert!(egui::DragAndDrop::has_any_payload(&screen.ctx));
    assert_eq!(screen.app.ws.panels.len(), 1);
    let row = screen.row(&files[9]).unwrap();
    assert!(!row.contains(to));
    screen.take(&[key(Key::Home, Modifiers::NONE), release], 0);
    assert_eq!(screen.app.ws.panels.len(), 2);
}

/// If files are dropped twice, the second menu comes right after an answer to the first.
#[test]
fn the_next_menu_for_a_drop_is_not_answered_unseen() {
    let Some(profile) = own_profile("the_next_menu_for_a_drop_is_not_answered_unseen") else {
        return;
    };
    let [from, dir] = ["from", "files"].map(|name| profile.join(name));
    fs::create_dir(&from).unwrap();
    fs::create_dir(&dir).unwrap();
    let mut screen = Screen::new(dir.clone());
    screen.app.cfg.breadcrumb_popup = true;
    let ctx = screen.ctx.clone();
    let files = ["1.txt", "2.txt"].map(|name| from.join(name));
    let escape = key(Key::Escape, Modifiers::NONE);
    let mut again = escape[0].clone();
    if let Event::Key { repeat, .. } = &mut again {
        *repeat = true;
    }
    let mut cases = vec![];
    // the first menu is answered with its first row, a click beside it, Escape, or Escape that is held;
    // the second one comes up in the same place or in another
    for how in ["row", "beside", "escape", "held"] {
        // in one frame, or with a frame for each step, that take(s) as long as this
        for step in [None, Some(0.02), Some(0.15)] {
            for over_goto in [false, true] {
                for x in [500., 150.] {
                    // (there, the rest of a double click is a click beside "Go to", which closes that)
                    if how != "row" || !over_goto || x == 500. {
                        cases.push((how, step, over_goto, pos2(x, 300.)));
                    }
                }
            }
        }
    }
    for case in cases {
        let (how, step, over_goto, second) = case;
        let moves = how == "row";
        screen.app.popup = None;
        if over_goto {
            screen.app.run(&ctx, CommandId::GoTo);
        }
        (0..3).for_each(|_| drop(screen.frame(vec![])));
        for (file, pos) in files.iter().zip([pos2(500., 300.), second]) {
            ask_drop(&mut screen, file, &dir, pos);
        }
        let answer = |screen: &mut Screen| {
            (0..3).for_each(|_| drop(screen.frame(vec![])));
            let texts = screen.frame(vec![]);
            let at = |text: &str| texts.iter().find(|(t, _)| t == text).unwrap().1;
            match how {
                "row" => click(at("Move Here")).to_vec(),
                // (that text is in "Go to", which stays behind the menu)
                "beside" if over_goto => click(at("dismiss")).to_vec(),
                "beside" => click(pos2(700., 250.)).to_vec(),
                _ => vec![escape.clone()],
            }
        };
        let first = answer(&mut screen);
        let twice = match how {
            "held" => {
                let mut events = vec![escape[0].clone()];
                events.extend(vec![again.clone(); 10]);
                events.push(escape[1].clone());
                events.into_iter().map(|event| vec![event]).collect()
            }
            _ => [&first[..], &first].concat(),
        };
        screen.step = step.unwrap_or(0.3);
        let ends = step.map_or(0, |_| (1 << (twice.len() - 1)) - 1);
        screen.take(&twice, ends);
        screen.step = 0.3;
        let expected = (Some(files[1].clone()), [moves, false]);
        assert_eq!(dropped(&screen, &files), expected, "{case:?}");
        // by now it has been on the screen
        let second = answer(&mut screen);
        screen.take(&second, 0);
        assert_eq!(dropped(&screen, &files), (None, [moves; 2]), "{case:?}");
        for file in &files {
            let _ = fs::remove_file(dir.join(file.file_name().unwrap()));
        }
        assert_eq!(screen.app.popup.is_some(), over_goto, "{case:?}");
    }

    screen.app.popup = None;

    // What was pressed before the second menu could be read isn't for it, no matter when it is let go. How long
    // each frame takes, and what happens in the next one:
    let [_, press, release] = click(Pos2::ZERO).map(|step| step[0].clone());
    let [_, press_beside, release_beside] = click(pos2(700., 250.)).map(|step| step[0].clone());
    let second = |mut event: Event| {
        if let Event::PointerButton { button, .. } = &mut event {
            *button = PointerButton::Secondary;
        }
        event
    };
    let [enter, tab, other] =
        [Key::Enter, Key::Tab, Key::A].map(|k| key(k, Modifiers::NONE)[0].clone());
    let long = vec![(0.1, vec![]); 5];
    let held = vec![(0.1, vec![enter.clone(), other.clone()]); 12];
    let click = vec![(0.02, vec![press.clone()]), (0.02, vec![release.clone()])];
    for (how, moves, delay, steps) in [
        (
            "a press on the first one, which Escape closes",
            false,
            0.3,
            [
                &[(0.02, vec![press.clone()]), (0.02, vec![escape[0].clone()])][..],
                &long,
                &[(0.2, vec![release.clone()])],
            ]
            .concat(),
        ),
        (
            "a press that is held on",
            true,
            0.3,
            [
                &click[..],
                &[(0.1, vec![press.clone()])],
                &long,
                &[(0.1, vec![release.clone()])],
            ]
            .concat(),
        ),
        (
            "a slow double click",
            true,
            0.9,
            [&click[..], &long, &long[..3], &click].concat(),
        ),
        (
            "a held Enter and other keys",
            true,
            0.3,
            [
                &[(0.02, vec![tab.clone()]), (0.02, vec![enter.clone()])][..],
                &held,
            ]
            .concat(),
        ),
        (
            "Enter that is held since before",
            true,
            0.3,
            [
                &click[..],
                &[(0.1, vec![enter])],
                &long,
                &long,
                &[(0.1, vec![tab])],
                &held,
            ]
            .concat(),
        ),
        (
            "an early press beside it, and another button later",
            true,
            0.3,
            [
                &click[..],
                &long[..3],
                &[(0.1, vec![press_beside.clone()])],
                &long,
                &[(
                    0.1,
                    vec![second(press_beside.clone()), release_beside.clone()],
                )],
            ]
            .concat(),
        ),
        (
            "a click while a frame takes long",
            true,
            0.3,
            [
                &click[..],
                &[(0.02, vec![]), (0.02, vec![])],
                &[(0.7, vec![press.clone(), release.clone()])],
                &[(0.02, vec![])],
            ]
            .concat(),
        ),
        (
            "Escape while a frame takes long",
            true,
            0.3,
            [
                &click[..],
                &[(0.02, vec![]), (0.02, vec![])],
                &[(0.7, escape.clone())],
            ]
            .concat(),
        ),
    ] {
        // the second drop is there before the answer to the first, or it comes a little later
        for late in [false, true] {
            screen.step = 0.3;
            (0..5).for_each(|_| drop(screen.frame(vec![])));
            ctx.options_mut(|o| o.input_options.max_double_click_delay = delay);
            let at = pos2(500., 300.);
            ask_drop(&mut screen, &files[0], &dir, at);
            fs::write(&files[1], "").unwrap();
            if !late {
                ask_drop(&mut screen, &files[1], &dir, at);
            }
            // (the first one can be answered at once)
            screen.step = 0.02;
            screen.frame(vec![]);
            let texts = screen.frame(vec![]);
            let row = texts.iter().find(|(t, _)| t == "Move Here").unwrap().1;
            screen.frame(vec![Event::PointerMoved(row)]);
            let mut waits = late;
            for (step, mut events) in steps.clone() {
                for event in &mut events {
                    if let Event::PointerButton { pos, .. } = event
                        && *pos == Pos2::ZERO
                    {
                        *pos = row;
                    }
                }
                screen.step = step;
                screen.frame(events);
                if waits && screen.app.drop_menu.is_none() {
                    waits = false;
                    ask_drop(&mut screen, &files[1], &dir, at);
                }
            }
            let expected = (Some(files[1].clone()), [moves, false]);
            assert_eq!(dropped(&screen, &files), expected, "{how}, late: {late}");
            // all is let go, and it is answered
            let up = |key| Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            screen.step = 0.3;
            screen.frame([Key::Enter, Key::Tab, Key::A, Key::Escape].map(up).to_vec());
            screen.frame(vec![second(release_beside.clone())]);
            (0..3).for_each(|_| drop(screen.frame(vec![])));
            screen.frame(vec![escape[0].clone()]);
            screen.frame(vec![up(Key::Escape)]);
            assert_eq!(dropped(&screen, &files), (None, [moves, false]), "{how}");
            let _ = fs::remove_file(dir.join("1.txt"));
        }
    }

    // The very first one is drawn once before anybody sees it.
    (0..5).for_each(|_| drop(screen.frame(vec![])));
    ctx.memory_mut(|m| m.reset_areas());
    ask_drop(&mut screen, &files[0], &dir, pos2(500., 300.));
    for _ in 0..3 {
        screen.frame(escape.clone());
        assert!(screen.app.drop_menu.is_some());
    }
    screen.frame(escape);
    assert!(screen.app.drop_menu.is_none());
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
            // It can be grabbed a bit beside the line, and then goes as far as the pointer.
            for by in [0., 30., -30.] {
                let before = size(&screen);
                let [there, press, _] = hand(&screen, before + 1.5);
                let [to, _, release] = hand(&screen, before + 1.5 + by);
                for step in [there, press, to, release, vec![], vec![]] {
                    screen.frame(step);
                }
                let moved = size(&screen) - before;
                assert!((moved - by).abs() < 0.01, "{panel} {by} {glass}: {moved}");
            }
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
        // (so that there is room again to drag it to both sides)
        crate::ui::chrome::set_panel_size(&screen.ctx, "sidebar", 250.);
    }
}

/// The panel menu also has what a narrow panel has no button for.
#[test]
fn the_panel_menu_opens_the_list_of_types() {
    use egui_phosphor::regular::CHECK;
    let Some(profile) = own_profile("the_panel_menu_opens_the_list_of_types") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    screen.shows(&[&file]);
    let menu = egui::Id::new(("hdr_menu", screen.app.ws.tab().id));
    let menu = screen.ctx.read_response(menu).unwrap().rect.center();
    let choose = |screen: &mut Screen, pos: Pos2| {
        // (what opens finds its place in the second frame)
        for step in click(pos).into_iter().chain([vec![], vec![]]) {
            screen.frame(step);
        }
        screen.frame(vec![])
    };
    let find = |texts: &[(String, Pos2)], text: &str| {
        let found = texts.iter().find(|(t, _)| t == text);
        found.unwrap_or_else(|| panic!("{text}: {texts:?}")).1
    };
    for is_filtered in [false, true] {
        let texts = choose(&mut screen, menu);
        let row = find(&texts, "Filter By Type");
        let mut checks = texts.iter().filter(|(t, _)| t == CHECK);
        let is_checked = checks.any(|(_, pos)| (pos.y - row.y).abs() < 5.);
        assert_eq!(is_checked, is_filtered);
        let texts = choose(&mut screen, row);
        let none = find(&texts, "Select none");
        choose(&mut screen, none);
        assert!(screen.app.ws.tab().query.types.is_some());
        screen.frame(key(Key::Escape, Modifiers::NONE));
        screen.frame(vec![]);
        screen.frame(vec![]);
    }
}

/// Where a panel is too narrow for the buttons, its menu goes back, forward and up.
#[test]
fn the_menu_of_a_narrow_panel_goes_back() {
    let Some(profile) = own_profile("the_menu_of_a_narrow_panel_goes_back") else {
        return;
    };
    let dir = profile.join("folder");
    let inner = dir.join("inner");
    fs::create_dir_all(&inner).unwrap();
    let mut screen = Screen::new(dir.clone());
    screen.shows(&[&inner]);
    let ctx = screen.ctx.clone();
    for narrow in [false, true] {
        if narrow {
            screen
                .app
                .navigate(None, dir.clone(), Destination::CurrentTab);
            for _ in 0..4 {
                screen.app.run(&ctx, CommandId::SplitRight);
            }
            screen.shows(&[&inner]);
        }
        screen
            .app
            .navigate(None, inner.clone(), Destination::CurrentTab);
        screen.shows(&[]);
        let tab = screen.app.ws.tab().id;
        for (name, button, folder) in [
            ("Back", "hdr_back", &dir),
            ("Forward", "hdr_fwd", &inner),
            ("Up", "hdr_up", &dir),
        ] {
            let button = ctx.read_response(egui::Id::new((button, tab)));
            assert_eq!(button.is_none(), narrow, "{name}");
            let menu = ctx.read_response(egui::Id::new(("hdr_menu", tab))).unwrap();
            for step in click(menu.rect.center())
                .into_iter()
                .chain([vec![], vec![]])
            {
                screen.frame(step);
            }
            let texts = screen.frame(vec![]);
            let row = texts.iter().find(|(text, _)| text == name);
            assert_eq!(row.is_some(), narrow, "{name}: {texts:?}");
            let Some((_, row)) = row else {
                screen.frame(key(Key::Escape, Modifiers::NONE));
                screen.frame(vec![]);
                continue;
            };
            for step in click(*row).into_iter().chain([vec![], vec![]]) {
                screen.frame(step);
            }
            assert_eq!(&screen.app.ws.tab().location, folder, "{name}");
            assert_eq!(screen.app.ws.tab().id, tab);
        }
    }
}

/// A path that is still being typed in one panel doesn't take the keys that are for a field in another.
#[test]
fn a_path_in_another_panel_takes_no_keys() {
    let Some(profile) = own_profile("a_path_in_another_panel_takes_no_keys") else {
        return;
    };
    let dir = profile.join("folder");
    let inner = dir.join("inner");
    fs::create_dir_all(&inner).unwrap();
    let mut screen = Screen::new(dir.clone());
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::SplitRight);
    screen.shows(&[&inner]);
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    let list = |id| ctx.read_response(egui::Id::new(("types", id))).is_some();
    // (one frame after the other field has opened, and after some more)
    for (again, frames) in [(false, 0), (false, 3), (true, 0), (true, 3)] {
        screen.again = again;
        for (field, pressed) in [
            (CommandId::TypeFilter, Key::Enter),
            (CommandId::TypeFilter, Key::Escape),
            (CommandId::Filter, Key::Enter),
            (CommandId::Filter, Key::Escape),
        ] {
            // once from the right panel to the left one, and once the other way around
            for _ in 0..2 {
                let case = format!("{again} {frames} {} {pressed:?}", field.label());
                screen.frame(key(Key::L, ctrl));
                screen.frame(vec![Event::Text(inner.display().to_string())]);
                let typed = screen.app.ws.tab().id;
                screen.frame(key(Key::F6, Modifiers::NONE));
                let other = screen.app.ws.tab().id;
                assert_ne!(typed, other);
                screen.app.run(&ctx, field);
                (0..=frames).for_each(|_| drop(screen.frame(vec![])));
                assert_eq!(list(other), field == CommandId::TypeFilter, "{case}");
                screen.frame(key(pressed, Modifiers::NONE));
                (0..3).for_each(|_| drop(screen.frame(vec![])));
                let tab = screen.app.tab_mut(typed).unwrap();
                assert_eq!(tab.location, dir, "{case}");
                let path = tab.location_edit.clone().unwrap_or_default().0;
                assert_eq!(path, inner.display().to_string(), "{case}");
                if pressed == Key::Escape {
                    assert!(!list(other), "{case}");
                } else {
                    screen.frame(key(Key::Escape, Modifiers::NONE));
                    (0..3).for_each(|_| drop(screen.frame(vec![])));
                }
                // then they are for the path again, back in its panel
                screen.frame(key(Key::F6, Modifiers::NONE));
                screen.frame(key(Key::Escape, Modifiers::NONE));
                screen.frame(vec![]);
                let tab = screen.app.tab_mut(typed).unwrap();
                assert!(tab.location_edit.is_none(), "{case}");
                screen.frame(key(Key::F6, Modifiers::NONE));
            }
        }
        // A path that has just opened takes them from the field that had the keyboard until then.
        for events in [
            vec![key(Key::L, ctrl), key(Key::Escape, Modifiers::NONE)],
            vec![[key(Key::L, ctrl), key(Key::Escape, Modifiers::NONE)].concat()],
        ] {
            screen.app.run(&ctx, CommandId::Filter);
            (0..3).for_each(|_| drop(screen.frame(vec![])));
            assert!(ctx.text_edit_focused());
            events
                .into_iter()
                .for_each(|events| drop(screen.frame(events)));
            screen.frame(vec![]);
            assert!(screen.app.ws.tab().location_edit.is_none(), "{again}");
        }
    }
}

/// The keys right after those that open a text field are for it, not for the files.
#[test]
fn a_key_after_those_for_a_field_is_typed_there() {
    let Some(profile) = own_profile("a_key_after_those_for_a_field_is_typed_there") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("1.txt");
    fs::write(&file, "").unwrap();
    let mut screen = Screen::new(dir);
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    for again in [false, true] {
        screen.again = again;
        for (name, open) in [
            ("types", key(Key::F, ctrl | Modifiers::SHIFT)),
            ("filter", key(Key::F, ctrl)),
            ("path", key(Key::L, ctrl)),
        ] {
            screen.shows(&[&file]);
            for step in screen.click(&file) {
                screen.frame(step);
            }
            assert!(screen.app.ws.tab().selection.contains(&file));
            screen.frame(open);
            let mut keys = key(Key::Delete, Modifiers::NONE);
            keys.push(Event::Text("t".into()));
            keys.extend(key(Key::Delete, Modifiers::NONE));
            keys.push(Event::Text("y".into()));
            screen.frame(keys);
            screen.frame(vec![Event::Text("x".into())]);
            let tab = screen.app.ws.tab();
            let searched = egui::Id::new(("type_search", tab.id));
            let searched = screen.ctx.data(|d| d.get_temp::<String>(searched));
            let path = tab.location_edit.clone().unwrap_or_default().0;
            let typed = [
                ("types", searched.unwrap_or_default()),
                ("filter", tab.query.text.clone()),
                ("path", path),
            ];
            for (field, text) in typed {
                let expected = if field == name { "tyx" } else { "" };
                assert_eq!(text, expected, "{field} after {name}, {again}");
            }
            assert!(file.exists() && screen.app.ops.jobs().is_empty(), "{name}");
            screen.frame(key(Key::Escape, Modifiers::NONE));
            let tab = screen.app.ws.tab_mut();
            tab.query.text.clear();
            tab.visible_dirty = true;
            let searched = egui::Id::new(("type_search", tab.id));
            screen.ctx.data_mut(|d| d.remove_temp::<String>(searched));
            if let Some(id) = screen.ctx.memory(|m| m.focused()) {
                screen.ctx.memory_mut(|m| m.surrender_focus(id));
            }
            screen.frame(vec![]);
            screen.frame(vec![]);
        }
        // What comes in the same frame after the key that closes the list of types is for the files again.
        for ends in [0, 1] {
            screen.again = false;
            screen.shows(&[&file]);
            let steps = [
                key(Key::F, ctrl | Modifiers::SHIFT),
                vec![Event::Text("t".into())],
                key(Key::Escape, Modifiers::NONE),
                key(Key::L, ctrl),
            ];
            screen.take(&steps, ends);
            screen.frame(vec![]);
            let tab = screen.app.ws.tab_mut();
            assert!(tab.location_edit.take().is_some(), "{ends}");
            let searched = egui::Id::new(("type_search", tab.id));
            screen.ctx.data_mut(|d| d.remove_temp::<String>(searched));
            screen.frame(vec![]);
            screen.frame(vec![]);
        }
    }
}

/// Those that move through the files as well, which are drawn before the field.
#[test]
fn an_arrow_after_the_keys_for_a_field_leaves_the_files_alone() {
    let Some(profile) = own_profile("an_arrow_after_the_keys_for_a_field_leaves_the_files_alone")
    else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let files = [dir.join("1.txt"), dir.join("2.txt")];
    files.iter().for_each(|file| fs::write(file, "").unwrap());
    let mut screen = Screen::new(dir.clone());
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    use crate::model::ViewMode::{Columns, Details};
    for (mode, pressed) in [
        (Columns, Key::ArrowLeft),
        (Columns, Key::Escape),
        (Details, Key::ArrowDown),
        (Details, Key::End),
        (Details, Key::Escape),
    ] {
        let types = key(Key::F, ctrl | Modifiers::SHIFT);
        let filter = key(Key::F, ctrl);
        for (open, later) in [
            (&types, false),
            (&types, true),
            (&filter, false),
            (&filter, true),
        ] {
            let tab = screen.app.ws.tab_mut();
            tab.prefs.mode = mode;
            tab.visible_dirty = true;
            tab.selection = [files[0].clone()].into_iter().collect();
            tab.cursor = Some(files[0].clone());
            screen.shows(&[&files[0], &files[1]]);
            assert_eq!(screen.app.ws.tab().selection.len(), 1);
            screen.frame(open.clone());
            if later {
                screen.frame(vec![]);
            }
            screen.frame(key(pressed, Modifiers::NONE));
            screen.frame(vec![]);
            let tab = screen.app.ws.tab();
            assert_eq!(tab.location, dir, "{mode:?} {pressed:?}");
            let chosen: Vec<_> = tab.selection.iter().collect();
            // (Escape in the empty filter is for the selection as well)
            let stays = pressed != Key::Escape || *open == types;
            assert_eq!(
                chosen,
                [&files[0]][usize::from(!stays)..],
                "{mode:?} {pressed:?} {later}"
            );
            for _ in 0..2 {
                screen.frame(key(Key::Escape, Modifiers::NONE));
                screen.frame(vec![]);
            }
            if let Some(id) = screen.ctx.memory(|m| m.focused()) {
                screen.ctx.memory_mut(|m| m.surrender_focus(id));
            }
            screen.frame(vec![]);
        }
    }
}

/// Only the field that was opened last gets the keys.
#[test]
fn a_path_that_is_not_finished_ends_with_the_next_field() {
    let Some(profile) = own_profile("a_path_that_is_not_finished_ends_with_the_next_field") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let mut screen = Screen::new(dir.clone());
    screen.shows(&[]);
    let ctx = screen.ctx.clone();
    let path = |screen: &Screen| {
        screen
            .app
            .ws
            .tab()
            .location_edit
            .clone()
            .map(|(path, _)| path)
    };
    for next in [CommandId::Filter, CommandId::TypeFilter] {
        for at_once in [false, true] {
            screen.app.run(&ctx, CommandId::GoTo);
            if !at_once {
                screen.frame(vec![Event::Text("/".into())]);
                screen.frame(vec![]);
                assert_eq!(path(&screen).as_deref(), Some("/"));
            }
            screen.app.run(&ctx, next);
            screen.frame(vec![Event::Text("x".into())]);
            screen.frame(vec![]);
            assert_eq!(path(&screen), None, "{next:?} {at_once}");
            screen.frame(key(Key::Enter, Modifiers::NONE));
            screen.frame(vec![]);
            assert_eq!(screen.app.ws.tab().location, dir, "{next:?} {at_once}");
            for _ in 0..2 {
                screen.frame(key(Key::Escape, Modifiers::NONE));
                screen.frame(vec![]);
            }
            screen.app.ws.tab_mut().query.text.clear();
        }
        // the other way round
        screen.app.run(&ctx, next);
        screen.app.run(&ctx, CommandId::GoTo);
        screen.frame(vec![Event::Text("x".into())]);
        screen.frame(vec![]);
        assert_eq!(path(&screen).as_deref(), Some("x"), "{next:?}");
        let types = egui::Id::new(("types", screen.app.ws.tab().id));
        assert!(!egui::Popup::is_id_open(&ctx, types), "{next:?}");
        assert_eq!(screen.app.ws.tab().query.text, "", "{next:?}");
        screen.frame(key(Key::Escape, Modifiers::NONE));
        screen.frame(vec![]);
        assert_eq!(path(&screen), None);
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
    // (between two steps of the sliders)
    for (panel, size) in [("inspector-bottom", 253.), ("sidebar", 191.)] {
        crate::ui::chrome::set_panel_size(&ctx, panel, size);
    }
    let sizes = |screen: &Screen| {
        let cfg = &screen.app.cfg;
        [cfg.default_view.zoom, cfg.sidebar_width, cfg.inspector_size]
    };
    let field = |screen: &mut Screen, name: &str| {
        let bottom = crate::config::InspectorDock::Bottom;
        screen.app.cfg.inspector_dock = bottom;
        let Some(Popup::Options(options)) = &mut screen.app.popup else {
            panic!("no options");
        };
        options.draft.inspector_dock = bottom;
        options.search = "nothing has this name".into();
        screen.frame(vec![]);
        screen.frame(vec![]);
        let before = sizes(screen);
        let Some(Popup::Options(options)) = &mut screen.app.popup else {
            panic!("no options");
        };
        options.search = name.into();
        screen.frame(vec![]);
        screen.frame(vec![]);
        let texts = screen.frame(vec![]);
        assert_eq!(sizes(screen), before, "{name} is only shown");
        texts.iter().rfind(|(text, _)| text == " px").unwrap().1
    };
    let settle = |screen: &mut Screen| {
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        sizes(screen)
    };
    let mut slide = |name: &str| {
        let unit = field(&mut screen, name);
        for step in click(unit + vec2(60., 0.)) {
            screen.frame(step);
        }
        settle(&mut screen)
    };
    let [zoom, sidebar, inspector] = slide("Default icon size");
    assert_ne!(zoom, crate::config::Config::default().default_view.zoom);
    assert_eq!([sidebar, inspector], [191., 253.]);
    let [same, sidebar, inspector] = slide("Inspector size");
    assert_eq!([same, sidebar], [zoom, 191.]);
    assert_ne!(inspector, 253.);
    let [same, sidebar, still] = slide("Sidebar width");
    assert_eq!([same, still], [zoom, inspector]);
    assert_ne!(sidebar, 191.);
    // The last value counts, also if it is the first one again right in the next frame.
    for name in ["Sidebar width", "Inspector size"] {
        let unit = field(&mut screen, name);
        let mut values = [100., 60.].map(|x| {
            for step in click(unit + vec2(x, 0.)) {
                screen.frame(step);
            }
            settle(&mut screen)
        });
        assert_ne!(values[0], values[1], "{name}");
        let [there, press, _] = click(unit + vec2(100., 0.));
        let [back, _, release] = click(unit + vec2(60., 0.));
        for step in [there, press, [back, release].concat()] {
            screen.frame(step);
        }
        values[0] = settle(&mut screen);
        assert_eq!(values[0], values[1], "{name}");
    }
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
        settle(&mut screen);
    }
    assert_eq!(sizes(&screen), [zoom, 240., 280.]);
}

/// In a small window the panels are smaller, but it isn't what somebody has set.
#[test]
fn a_small_window_squeezes_the_panels_only_for_a_while() {
    use crate::config::InspectorDock::{Bottom, Right};
    let name = "a_small_window_squeezes_the_panels_only_for_a_while";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let mut screen = Screen::new(profile);
    // Returns how the sidebar and the Inspector are drawn, and what is saved.
    let sizes = |screen: &mut Screen, size: egui::Vec2, events: Vec<Vec<Event>>| {
        screen.size = size;
        for events in events.into_iter().chain([vec![], vec![], vec![]]) {
            screen.frame(events);
        }
        let edge = |panel| egui::Id::new(panel).with("edge");
        let edge = |panel| screen.ctx.read_response(edge(panel)).unwrap().rect.min;
        let cfg = &screen.app.cfg;
        let inspector = match cfg.inspector_dock {
            _ if !cfg.show_inspector => 0.,
            Right => size.x - edge("inspector-right").x - 2.,
            Bottom => size.y - edge("inspector-bottom").y - 4.,
        };
        let drawn = [edge("sidebar").x + 2., inspector];
        (drawn, [cfg.sidebar_width, cfg.inspector_size])
    };
    let small = vec2(700., 500.);
    // as the sliders in Options do it
    let set = |screen: &mut Screen, panel: &str, size: f32| {
        crate::ui::chrome::set_panel_size(&screen.ctx, panel, size);
        screen.app.cfg.inspector_size = size;
    };
    for again in [false, true] {
        screen.again = again;
        screen.app.cfg.inspector_dock = Right;
        screen.app.cfg.show_inspector = true;
        set(&mut screen, "inspector-right", 200.);
        let own = [200., 240.]; // (its smallest size)
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        set(&mut screen, "inspector-right", 340.);
        let own = [200., 340.];
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        assert_eq!(sizes(&mut screen, small, vec![]), ([116., 264.], own));
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        // Set while it is hidden, and shown in the small window first.
        screen.app.cfg.show_inspector = false;
        sizes(&mut screen, small, vec![]);
        set(&mut screen, "inspector-right", 400.);
        sizes(&mut screen, small, vec![]);
        screen.app.cfg.show_inspector = true;
        let own = [200., 400.];
        assert_eq!(sizes(&mut screen, small, vec![]), ([116., 264.], own));
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        // A click on an edge changes nothing, but somebody who drags it means it.
        let clicks = [click(pos2(116., 300.)), click(pos2(436., 300.))].concat();
        assert_eq!(sizes(&mut screen, small, vec![]), ([116., 264.], own));
        assert_eq!(sizes(&mut screen, small, clicks), ([116., 264.], own));
        // Nor does it if there is no room to drag it to, or if the sidebar comes or goes while the
        // edge is held.
        let drag = |from: f32, to: f32| {
            let [there, press, _] = click(pos2(from, 300.));
            let [to, _, release] = click(pos2(to, 300.));
            vec![there, press, to, release]
        };
        let wider = [drag(116., 150.), drag(436., 400.)].concat();
        assert_eq!(sizes(&mut screen, small, wider), ([116., 264.], own));
        assert_eq!(sizes(&mut screen, small, drag(116., 90.)).1, own);
        for shown in [true, false] {
            screen.app.cfg.show_sidebar = !shown;
            for _ in 0..3 {
                screen.frame(vec![]);
            }
            let edge = egui::Id::new("inspector-right").with("edge");
            let line = screen.ctx.read_response(edge).unwrap().rect.min.x + 2.;
            let [there, press, release] = click(pos2(line, 300.));
            screen.frame(there);
            screen.frame(press);
            screen.app.cfg.show_sidebar = shown;
            // (a hand that isn't quite still, along the line)
            let along = vec![Event::PointerMoved(pos2(line, 310.))];
            for step in [vec![], vec![], along, vec![], release, vec![]] {
                screen.frame(step);
            }
            assert_eq!(screen.app.cfg.inspector_size, 400., "{shown}");
        }
        screen.app.cfg.show_sidebar = true;
        assert_eq!(sizes(&mut screen, small, vec![]), ([116., 264.], own));
        // Nor if a key hides it in the same moment, and there is more room when it is back.
        let [there, press, release] = click(pos2(436., 300.));
        let mut hide = key(Key::Space, Modifiers::NONE);
        hide.insert(0, Event::PointerMoved(pos2(426., 300.)));
        for step in [there, press, vec![], hide, vec![], release, vec![]] {
            screen.frame(step);
        }
        assert!(!screen.app.cfg.show_inspector);
        screen.app.cfg.show_inspector = true;
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        assert_eq!(sizes(&mut screen, small, vec![]), ([116., 264.], own));
        let [there, press, _] = click(pos2(436., 300.));
        let [to, _, release] = click(pos2(456., 300.));
        let own = [200., 244.];
        let dragged = sizes(&mut screen, small, vec![there, press, to, release]);
        assert_eq!(dragged, ([116., 244.], own));
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        // At the bottom it has a size of its own.
        screen.app.cfg.inspector_dock = Bottom;
        set(&mut screen, "inspector-bottom", 300.);
        let own = [200., 300.];
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        let (drawn, saved) = sizes(&mut screen, vec2(1100., 480.), vec![]);
        assert!(drawn[1] < 300., "{drawn:?}");
        assert_eq!(saved, own);
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
        screen.app.cfg.inspector_dock = Right;
        let own = [200., 244.];
        assert_eq!(sizes(&mut screen, SIZE, vec![]), (own, own));
    }
}

/// What is pressed runs what the options say, and no other command.
#[test]
fn keys_and_mouse_buttons_run_their_own_command() {
    let Some(profile) = own_profile("keys_and_mouse_buttons_run_their_own_command") else {
        return;
    };
    let [outer, inner] = ["files", "files/inner"].map(|name| profile.join(name));
    fs::create_dir_all(&inner).unwrap();
    let mut screen = Screen::new(inner.clone());
    let keys = vec!["Ctrl+Mouse4".to_string(), "Ctrl+Shift+Plus".to_string()];
    let overrides = &mut screen.app.cfg.keymap.overrides;
    overrides.insert(CommandId::ToggleHidden, keys);
    screen.app.apply_config(&screen.ctx.clone());
    screen.shows(&[]);

    let back = |modifiers| {
        let button = |pressed| Event::PointerButton {
            pos: Pos2::ZERO,
            button: PointerButton::Extra1,
            pressed,
            modifiers,
        };
        vec![button(true), button(false)]
    };
    let here = Destination::CurrentTab;
    screen.app.navigate(None, outer.clone(), here);
    screen.shows(&[&inner]);
    let hidden = screen.app.cfg.show_hidden;
    let both = Modifiers::CTRL | Modifiers::SHIFT;
    for (events, folder, is_other) in [
        (back(Modifiers::CTRL), &outer, true),
        (back(both), &outer, true),
        // (with and without Shift, as some keyboards need it for a "+")
        (key(Key::Plus, Modifiers::CTRL), &outer, false),
        (key(Key::Plus, both), &outer, true),
        (back(Modifiers::NONE), &inner, true),
    ] {
        screen.frame(events.clone());
        screen.frame(vec![]);
        assert_eq!(&screen.app.current_dir(), folder, "{events:?}");
        assert_eq!(screen.app.cfg.show_hidden != hidden, is_other, "{events:?}");
    }

    // Alt+Up in "Go to" goes to the folder above, and Up alone to another row.
    screen.app.cfg.breadcrumb_popup = true;
    screen.app.run(&screen.ctx.clone(), CommandId::GoTo);
    let text = |screen: &mut Screen| {
        screen.frame(vec![]);
        match &screen.app.popup {
            Some(Popup::GoTo(state)) => state.text.clone(),
            _ => panic!("closed"),
        }
    };
    let set = |screen: &mut Screen, to: &Path| match &mut screen.app.popup {
        Some(Popup::GoTo(state)) => state.text = format!("{}/", to.display()),
        _ => panic!("closed"),
    };
    set(&mut screen, &inner);
    let before = text(&mut screen);
    screen.frame(key(Key::ArrowUp, Modifiers::NONE));
    assert_eq!(text(&mut screen), before);
    screen.frame(key(Key::ArrowUp, Modifiers::ALT));
    assert_eq!(text(&mut screen), "~/files/");

    // One press counts after the other, whether the window was drawn in between or not. And nothing of the old list is used if
    // the new one takes long.
    let [other, third] = ["other", "third"].map(|name| outer.join(name));
    for path in [&other, &third] {
        fs::create_dir(path).unwrap();
        let bookmark = crate::config::Bookmark {
            path: path.clone(),
            label: None,
        };
        screen.app.user.bookmarks.push(bookmark);
    }
    let above = key(Key::ArrowUp, Modifiers::ALT);
    let [up, down, enter, tab] =
        [Key::ArrowUp, Key::ArrowDown, Key::Enter, Key::Tab].map(|name| key(name, Modifiers::NONE));
    let a = vec![Event::Text("a".into())];
    let all = key(Key::A, Modifiers::CTRL | Modifiers::COMMAND);
    let cut = vec![Event::Cut];
    let paste = vec![Event::Paste("other".into())];
    let word = vec![Event::Ime(egui::ImeEvent::Commit("other".into()))];
    let [quick, slow] = [false, true];
    // (the text at the start, what is pressed at once, and the folder that is opened, or else the text at the end)
    for (hangs, start, pressed, opens) in [
        (quick, "~/files/inner/", vec![&above, &enter], Ok(&outer)),
        (
            quick,
            "~/files/inner/",
            vec![&up, &above, &enter],
            Ok(&outer),
        ),
        (
            quick,
            "~/files/inner/",
            vec![&above, &above, &enter],
            Ok(&profile),
        ),
        (
            quick,
            "~/files/inner/",
            vec![&a, &above, &a],
            Err("~/files/a"),
        ),
        (quick, "~/files/", vec![&all, &above, &cut], Err("~/")),
        (
            quick,
            "~/files/inner/",
            vec![&above, &paste, &enter],
            Ok(&other),
        ),
        (quick, "~/files/", vec![&word, &enter], Ok(&other)),
        (quick, "~/files/ot", vec![&tab, &enter], Ok(&other)),
        // (the first row is the folder itself)
        (
            quick,
            "~/",
            vec![&paste, &all, &cut, &paste, &enter],
            Ok(&other),
        ),
        (slow, "~/files/inner/", vec![&above, &tab], Err("~/files/")),
        (slow, "~/files/inner/", vec![&above, &enter], Ok(&outer)),
        (slow, "", vec![&above, &enter], Ok(&outer)),
        // (bookmarks are known at once)
        (slow, "", vec![&above, &down, &enter], Ok(&third)),
        (slow, " -> other", vec![&enter], Ok(&other)),
        (
            slow,
            "~/files/ -> ~/files/none",
            vec![&enter],
            Err("~/files/none"),
        ),
    ] {
        for at_once in [true, false] {
            screen.app.navigate(None, inner.clone(), here);
            screen.app.popup = None;
            screen.app.run(&screen.ctx.clone(), CommandId::GoTo);
            let texts: Vec<_> = start.split(" -> ").collect();
            for (n, start) in texts.iter().enumerate() {
                if let Some(Popup::GoTo(state)) = &mut screen.app.popup {
                    state.text = start.to_string();
                }
                if n == 0 {
                    text(&mut screen);
                }
            }
            if let Some(Popup::GoTo(state)) = &mut screen.app.popup
                && hangs
            {
                state.hang();
            }
            let what = format!("{at_once} {hangs} {start} {pressed:?}");
            if at_once {
                screen.frame(pressed.iter().copied().flatten().cloned().collect());
            } else {
                for events in &pressed {
                    screen.frame(events.to_vec());
                }
            }
            for _ in 0..3 {
                screen.frame(vec![]);
            }
            match opens {
                Ok(folder) => assert!(screen.app.popup.is_none(), "{what}: not {folder:?}"),
                Err(end) => assert_eq!(text(&mut screen), end, "{what}"),
            }
            assert_eq!(&screen.app.current_dir(), opens.unwrap_or(&inner), "{what}");
        }
    }

    // What is pressed in the same frame after the key that closes it isn't for the files.
    let files = ["1", "2"].map(|name| inner.join(name));
    for path in &files {
        fs::write(path, "").unwrap();
    }
    screen.app.popup = None;
    screen.app.navigate(None, inner.clone(), here);
    screen.app.refresh_tab(screen.app.ws.tab().id);
    screen.shows(&[&files[0], &files[1]]);
    let [escape, delete] = [Key::Escape, Key::Delete].map(|name| key(name, Modifiers::NONE));
    let open = key(Key::L, Modifiers::CTRL | Modifiers::COMMAND);
    for (pressed, folder) in [
        (vec![&open, &escape, &delete], &inner),
        (vec![&open, &a, &delete], &inner),
        (vec![&open, &above, &paste, &enter, &delete], &other),
    ] {
        // (also if a name was being changed, and if a frame ends after some of these keys, but not after that one)
        for (renames, ends) in [false, true]
            .into_iter()
            .flat_map(|renames| (0..1 << (pressed.len() - 2)).map(move |ends| (renames, ends)))
        {
            let what = format!("{renames} {ends:b} {pressed:?}");
            screen.app.popup = None;
            screen.app.navigate(None, inner.clone(), here);
            screen.shows(&[&files[0], &files[1]]);
            screen.app.ws.tab_mut().selection = [files[0].clone()].into();
            screen.app.ws.tab_mut().cursor = Some(files[0].clone());
            if renames {
                screen.app.run(&screen.ctx.clone(), CommandId::Rename);
                screen.frame(vec![]);
                screen.frame(vec![]);
                assert!(screen.app.ws.tab().rename.is_some() && screen.ctx.text_edit_focused());
            }
            let steps: Vec<_> = pressed.iter().map(|keys| keys.to_vec()).collect();
            screen.take(&steps, ends);
            screen.frame(vec![]);
            assert!(screen.app.ops.jobs().is_empty(), "{what}");
            // (what comes with the key that opens it is forgotten)
            let folder = match ends & 1 {
                0 => &inner,
                _ => folder,
            };
            if ends < 2 {
                assert_eq!(&screen.app.current_dir(), folder, "{what}");
            }
            screen.app.ws.tab_mut().rename = None;
        }
    }

    // Nor is it for the field that gets the keyboard back.
    for typed in &[a, word] {
        screen.app.popup = None;
        screen.app.navigate(None, inner.clone(), here);
        screen.shows(&[&files[0], &files[1]]);
        screen.app.ws.tab_mut().selection = [files[0].clone()].into();
        screen.app.ws.tab_mut().cursor = Some(files[0].clone());
        for id in [CommandId::Rename, CommandId::GoTo] {
            screen.app.run(&screen.ctx.clone(), id);
            screen.frame(vec![]);
            screen.frame(vec![]);
        }
        screen.frame([&escape[..], typed].concat());
        screen.frame(vec![]);
        assert!(screen.app.popup.is_none() && screen.ctx.text_edit_focused());
        let rename = screen.app.ws.tab_mut().rename.take();
        assert_eq!(rename.map(|r| r.text).as_deref(), Some("1"), "{typed:?}");
    }

    // A letter alone can open it. Enter doesn't open the first row then, if letters before it got lost.
    let overrides = &mut screen.app.cfg.keymap.overrides;
    overrides.insert(CommandId::GoTo, vec!["G".into()]);
    screen.app.apply_config(&screen.ctx.clone());
    let letter = |name, text: &str| {
        let mut events = key(name, Modifiers::NONE);
        events.insert(1, Event::Text(text.into()));
        events
    };
    screen.app.navigate(None, inner.clone(), here);
    screen.shows(&[&files[0], &files[1]]);
    screen.frame([letter(Key::G, "g"), letter(Key::T, "t"), enter].concat());
    screen.frame(vec![]);
    assert!(screen.app.popup.is_some());
    assert_eq!(&screen.app.current_dir(), &inner);
    screen.app.cfg.keymap.overrides.remove(&CommandId::GoTo);

    // A click is for the row that was on the screen, and not for another one that is there by now.
    for (press, is_open) in [(vec![], false), (above, true)] {
        screen.app.popup = None;
        screen.app.navigate(None, inner.clone(), here);
        screen.app.run(&screen.ctx.clone(), CommandId::GoTo);
        // (the last one is in "Go to", and the first one in the sidebar)
        let row = |screen: &mut Screen| {
            let mut texts = screen.frame(vec![]).into_iter();
            texts.rfind(|(text, _)| text == "third").unwrap().1
        };
        row(&mut screen);
        let at = row(&mut screen);
        screen.frame([press, click(at).concat()].concat());
        screen.frame(vec![]);
        assert_eq!(screen.app.popup.is_some(), is_open);
        let folder = if is_open { &inner } else { &third };
        assert_eq!(&screen.app.current_dir(), folder);
    }
}

#[test]
fn a_new_star_shows_in_each_panel_at_once() {
    let Some(profile) = own_profile("a_new_star_shows_in_each_panel_at_once") else {
        return;
    };
    let dir = profile.join("files");
    let [a, b] = ["a", "b"].map(|name| dir.join(name));
    fs::create_dir(&dir).unwrap();
    fs::write(&a, "").unwrap();
    fs::write(&b, "").unwrap();
    let mut screen = Screen::new(dir);
    let ctx = screen.ctx.clone();
    screen.app.cfg.show_inspector = false;
    screen.app.run(&ctx, CommandId::SplitRight);
    // In how many panels the file has one.
    let stars = |screen: &mut Screen| {
        let mut texts = screen.frame(vec![]);
        texts.retain(|(text, _)| text == egui_phosphor::regular::STAR);
        let has_star = |tab: &&Tab| {
            let id = egui::Id::new(("row", tab.id, &a));
            let row = screen.ctx.read_response(id).unwrap().rect;
            texts.iter().any(|(_, pos)| row.contains(*pos))
        };
        screen.app.ws.all_tabs().filter(has_star).count()
    };
    let start = Instant::now();
    while !screen.app.ws.all_tabs().all(|t| t.visible.order.len() == 2) {
        assert!(start.elapsed() < Duration::from_secs(60));
        screen.frame(vec![]);
        std::thread::sleep(Duration::from_millis(5));
    }
    screen.frame(vec![]);
    assert_eq!(stars(&mut screen), 0);
    let tab = screen.app.ws.tab_mut();
    tab.selection = [a.clone()].into();
    tab.cursor = Some(a.clone());
    for expected in [2, 0] {
        let run = Action::Run(CommandId::ToggleStar);
        screen.app.actions.push(run);
        screen.frame(vec![]);
        assert_eq!(stars(&mut screen), expected);
    }
}

const JUMPS: [(CommandId, Key, Edge); 2] = [
    (CommandId::JumpToBottom, Key::ArrowDown, Edge::Bottom),
    (CommandId::JumpToTop, Key::ArrowUp, Edge::Top),
];

/// A folder with so many files that every view has to scroll.
fn long_folder(profile: &Path) -> (PathBuf, Vec<PathBuf>) {
    let dir = profile.join("long");
    fs::create_dir(&dir).unwrap();
    let files: Vec<PathBuf> = (1000..1600).map(|n| dir.join(format!("{n}.txt"))).collect();
    files.iter().for_each(|file| fs::write(file, "").unwrap());
    (dir, files)
}

impl Screen {
    fn jump_button(&self, tab: crate::workspace::TabId, command: CommandId) -> Option<egui::Rect> {
        let id = egui::Id::new(("f_jump", tab, command));
        Some(self.ctx.read_response(id)?.rect)
    }
}

/// With the buttons and with the keys, at once, and what is selected stays.
#[test]
fn every_view_jumps_to_the_top_and_the_bottom() {
    let Some(profile) = own_profile("every_view_jumps_to_the_top_and_the_bottom") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let short = profile.join("short");
    fs::create_dir(&short).unwrap();
    fs::write(short.join("1.txt"), "").unwrap();
    let mut screen = Screen::new(dir.clone());
    let all: Vec<_> = files.iter().collect();
    screen.shows(&all);
    // (an animation would take 0.2 seconds)
    screen.step = 0.005;
    let tab = screen.app.ws.tab().id;
    use crate::model::ViewMode::{Columns, Details, Grid, List, Tree};
    for (mode, free) in [
        (Details, false),
        (List, false),
        (Grid, false),
        (Grid, true),
        (Tree, false),
        (Columns, false),
    ] {
        let it = screen.app.ws.tab_mut();
        it.prefs.mode = mode;
        it.prefs.free_placement = free;
        it.visible_dirty = true;
        it.selection = [files[300].clone()].into();
        it.cursor = Some(files[300].clone());
        it.anchor = it.cursor.clone();
        for _ in 0..5 {
            screen.frame(vec![]);
        }
        // (a turn of the wheel right before doesn't stop the keys, and doesn't go on after them)
        // (nor does one that zooms)
        let zooms = Modifiers::CTRL | Modifiers::COMMAND;
        for (with_keys, wheel, modifiers) in [
            (false, 0.0, Modifiers::NONE),
            (true, 0.0, Modifiers::NONE),
            (true, 5.0, Modifiers::NONE),
            (true, -5.0, Modifiers::NONE),
            (true, 1.0, zooms),
            (true, -1.0, zooms),
        ] {
            screen.step = if modifiers == zooms { 1. / 60. } else { 0.005 };
            // (from the middle, too)
            for (n, (command, name, edge)) in JUMPS.into_iter().cycle().take(4).enumerate() {
                let place =
                    format!("{mode:?} {free} {edge:?} {with_keys} {wheel} {modifiers:?} {n}");
                screen.app.cfg.show_jump_buttons = !with_keys;
                // (egui still knows what was there a frame ago)
                screen.frame(vec![]);
                screen.frame(vec![]);
                let button = screen.jump_button(tab, command);
                assert_eq!(button.is_none(), with_keys, "{place}");
                if wheel != 0.0 {
                    let turn = Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: egui::Vec2::splat(wheel),
                        phase: egui::TouchPhase::Move,
                        modifiers,
                    };
                    let files = (SIZE / 2.0).to_pos2();
                    screen.frame(vec![Event::PointerMoved(files), turn]);
                }
                match button {
                    Some(at) => screen.take(&click(at.center()), 0b111),
                    None => {
                        let mut events = key(name, Modifiers::ALT | Modifiers::SHIFT);
                        // (what comes after the keys gets a pass of its own, for which no time goes by)
                        if n % 2 == 1 {
                            events.push(Event::PointerMoved((SIZE / 2.2).to_pos2()));
                        }
                        screen.take(&[events], 0)
                    }
                };
                // (egui needs two frames to get there, and draws the files there in the third)
                for _ in 0..3 {
                    screen.frame(vec![]);
                }
                let it = screen.app.ws.tab();
                let scrolled = it.scrolled.unwrap();
                assert!(scrolled.is_at(edge), "{place}: {scrolled:?}");
                let last = match edge {
                    Edge::Top => &files[0],
                    Edge::Bottom => &files[files.len() - 1],
                };
                let row = screen.ctx.read_response(egui::Id::new(("row", tab, last)));
                assert_eq!(it.selection, [files[300].clone()].into(), "{place}");
                assert_eq!(it.cursor.as_ref(), Some(&files[300]), "{place}");
                // (files that keep their places can be beside the view after a zoom)
                if free && modifiers == zooms {
                    continue;
                }
                let row = row.unwrap_or_else(|| panic!("{place}"));
                assert_eq!(row.rect.intersect(row.interact_rect), row.rect, "{place}");
            }
        }
        screen.app.cfg.show_jump_buttons = true;
    }
    // Nothing to scroll, and what was asked for in the other folder is forgotten
    screen.app.ws.tab_mut().jump_to(Edge::Bottom);
    screen
        .app
        .navigate(None, short.clone(), Destination::CurrentTab);
    assert_eq!(screen.app.ws.tab().jump, None);
    screen.shows(&[&short.join("1.txt")]);
    screen.frame(vec![]);
    screen.frame(vec![]);
    for (command, name, _) in JUMPS {
        assert_eq!(screen.jump_button(tab, command), None);
        screen.frame(key(name, Modifiers::ALT | Modifiers::SHIFT));
    }
    screen.frame(vec![]);
    assert_eq!(screen.app.ws.tab().jump, None);
}

#[test]
fn the_buttons_scroll_only_the_panel_they_are_in() {
    let Some(profile) = own_profile("the_buttons_scroll_only_the_panel_they_are_in") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    let all: Vec<_> = files.iter().collect();
    screen.shows(&all);
    screen.app.run(&screen.ctx.clone(), CommandId::SplitRight);
    screen.shows(&all);
    for _ in 0..3 {
        screen.frame(vec![]);
    }
    let tabs: Vec<_> = screen.app.ws.panels.iter().map(|p| p.tab().id).collect();
    let mut at = [Edge::Top; 2];
    for (panel, command, edge) in [
        (0, CommandId::JumpToBottom, Edge::Bottom),
        (1, CommandId::JumpToBottom, Edge::Bottom),
        (0, CommandId::JumpToTop, Edge::Top),
    ] {
        let button = screen.jump_button(tabs[panel], command).unwrap();
        screen.take(&click(button.center()), 0b111);
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        at[panel] = edge;
        for (shown, edge) in screen.app.ws.panels.iter().zip(at) {
            let scrolled = shown.tab().scrolled.unwrap();
            assert!(scrolled.is_at(edge), "{panel} {edge:?} {scrolled:?}");
        }
    }
}

/// There is room below the last files, which could fill such a panel.
#[test]
fn a_jump_in_a_small_panel_still_shows_the_last_file() {
    let Some(profile) = own_profile("a_jump_in_a_small_panel_still_shows_the_last_file") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    screen.shows(&files.iter().collect::<Vec<_>>());
    screen.app.cfg.show_sidebar = false;
    screen.app.cfg.show_inspector = false;
    let last = &files[files.len() - 1];
    use crate::model::ViewMode::{Columns, Details, Grid, List, Tree};
    for (mode, free) in [
        (Details, false),
        (List, false),
        (Grid, false),
        (Grid, true),
        (Tree, false),
        (Columns, false),
    ] {
        // (the free placement keeps its places when the window gets narrower)
        let narrow = [
            (vec2(160., 600.), 120.),
            (vec2(160., 600.), 256.),
            (vec2(300., 260.), 256.),
        ];
        // The lowest is what a divider allows. (There, these two have only room for their heading. Icons begin further
        // down, and a repository has a row of 24 points below them, so this leaves only 11 points for them.)
        let least = match mode {
            Details | Columns => 180,
            Grid if !free => 141,
            _ => 160,
        };
        let low = (least..240).step_by(5);
        let low = low.map(|h| (vec2(600., h as f32), 96.));
        for (size, zoom) in narrow.into_iter().chain(low) {
            let place = format!("{mode:?} {free} {size:?} {zoom}");
            screen.size = size;
            let tab = screen.app.ws.tab_mut();
            tab.prefs.mode = mode;
            tab.prefs.free_placement = free;
            tab.prefs.zoom = zoom;
            tab.visible_dirty = true;
            for edge in [Edge::Top, Edge::Bottom] {
                screen.app.ws.tab_mut().jump_to(edge);
                for _ in 0..4 {
                    screen.frame(vec![]);
                }
                let scrolled = screen.app.ws.tab().scrolled.unwrap();
                assert!(scrolled.is_at(edge), "{place}: {scrolled:?}");
            }
            let id = egui::Id::new(("row", screen.app.ws.tab().id, last));
            let row = screen.ctx.read_response(id);
            let row = row.unwrap_or_else(|| panic!("{place}"));
            // (a column can be wider than the window, and a row higher)
            let (row, seen) = (row.rect, row.interact_rect);
            assert!(
                row.width() > size.x || seen.left() == row.left(),
                "{place}: {row:?} {seen:?}"
            );
            assert!(seen.top() == row.top(), "{place}: {row:?} {seen:?}");
            assert!(
                seen.width() > 50. && seen.height() >= 10.,
                "{place}: {row:?} {seen:?}"
            );
            // The room behind the last file can be scrolled into view, and a jump leads back.
            if mode == List && size.x < 200. {
                let turn = Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: vec2(0., -99.),
                    phase: egui::TouchPhase::Move,
                    modifiers: Modifiers::NONE,
                };
                screen.frame(vec![Event::PointerMoved((size / 2.).to_pos2()), turn]);
                for _ in 0..9 {
                    screen.frame(vec![]);
                }
                assert!(screen.row(last).is_none(), "{place}");
                let scrolled = screen.app.ws.tab().scrolled.unwrap();
                assert!(!scrolled.is_at(Edge::Bottom), "{place}: {scrolled:?}");
            }
        }
    }
}

/// The files don't fit beside each other any more, so there is another scroll bar below them from then on.
#[test]
fn a_jump_counts_the_bar_that_comes_with_it() {
    let Some(profile) = own_profile("a_jump_counts_the_bar_that_comes_with_it") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    screen.shows(&files.iter().collect::<Vec<_>>());
    let tab = screen.app.ws.tab_mut();
    tab.prefs.mode = ViewMode::Grid;
    tab.prefs.free_placement = true;
    tab.visible_dirty = true;
    for larger in [1.0, 1.5, 1.0 / 1.5] {
        for _ in 0..5 {
            screen.frame(vec![]);
        }
        let tab = screen.app.ws.tab_mut();
        tab.prefs.zoom *= larger;
        tab.jump_to(Edge::Bottom);
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        let tab = screen.app.ws.tab();
        let scrolled = tab.scrolled.unwrap();
        assert!(scrolled.is_at(Edge::Bottom), "{larger}: {scrolled:?}");
        assert_eq!(tab.jump, None);
    }
}

/// egui panics at a press beside a handle that is longer than its bar.
#[test]
fn a_press_at_the_bar_of_a_low_panel_is_fine() {
    let Some(profile) = own_profile("a_press_at_the_bar_of_a_low_panel_is_fine") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    screen.shows(&files.iter().collect::<Vec<_>>());
    screen.app.cfg.show_sidebar = false;
    screen.app.cfg.show_inspector = false;
    screen.app.cfg.ui_font_follow_system = false;
    let first = egui::Id::new(("row", screen.app.ws.tab().id, &files[0]));
    use crate::model::ViewMode::{Columns, Details, Grid, Tree};
    for (font, density) in [(9., 0), (9., 1), (13., 1)] {
        screen.app.cfg.ui_font_size = font;
        screen.app.cfg.density = density;
        screen.app.apply_config(&screen.ctx.clone());
        for mode in [Details, Grid, Tree, Columns] {
            screen.app.ws.tab_mut().prefs.mode = mode;
            screen.app.ws.tab_mut().visible_dirty = true;
            let mut pressed = 0;
            for height in 150..260 {
                screen.size = vec2(600., height as f32);
                screen.app.ws.tab_mut().jump_to(Edge::Top);
                screen.frame(vec![]);
                screen.frame(vec![]);
                let Some(row) = screen.ctx.read_response(first) else {
                    continue;
                };
                let end = match mode {
                    Columns => row.rect.left() + 260.,
                    _ => screen.size.x,
                };
                screen.take(&click(pos2(end - 5., row.rect.top() - 2.)), 0b111);
                pressed += 1;
            }
            assert!(pressed > 50, "{mode:?} {font} {density}: {pressed}");
        }
    }
}

/// A turn of the wheel only ends if it is over the files that jump.
#[test]
fn a_jump_leaves_the_wheel_to_other_files() {
    let Some(profile) = own_profile("a_jump_leaves_the_wheel_to_other_files") else {
        return;
    };
    let (dir, mut files) = long_folder(&profile);
    let folder = dir.join("folder");
    fs::create_dir(&folder).unwrap();
    let inside: Vec<_> = (1000..1200).map(|n| folder.join(n.to_string())).collect();
    inside.iter().for_each(|file| fs::write(file, "").unwrap());
    files.insert(0, folder.clone());
    let mut screen = Screen::new(dir);
    screen.app.cfg.show_inspector = false;
    let all: Vec<_> = files.iter().collect();
    screen.shows(&all);
    screen.app.run(&screen.ctx.clone(), CommandId::SplitRight);
    screen.shows(&all);
    let [left, right] = [0, 1].map(|n: usize| screen.app.ws.panels[n].id);
    let tabs: Vec<_> = screen.app.ws.panels.iter().map(|p| p.tab().id).collect();
    // How far the files are scrolled, and where the first of them begins that is in view.
    let offset = |screen: &Screen, tab, files: &[PathBuf]| -> Option<(f32, Pos2)> {
        let row = |f| screen.ctx.read_response(egui::Id::new(("row", tab, f)));
        let rows = files.iter().enumerate();
        let mut rows = rows.filter_map(|(k, f)| Some((k, row(f)?.rect.min)));
        let ((k, first), (_, next)) = (rows.next()?, rows.next()?);
        Some((k as f32 * (next.y - first.y) - first.y, first))
    };
    use crate::model::ViewMode::{Columns, Details, List};
    // Beside the divider, in the middle of the other panel, and in the next column of the same one
    for (mode, tab, files, beside) in [
        (List, tabs[1], &files, 1.),
        (Details, tabs[1], &files, 200.),
        (Columns, tabs[0], &inside, 100.),
    ] {
        if mode == Columns {
            screen.app.ws.focused = right;
            screen.app.run(&screen.ctx.clone(), CommandId::ClosePanel);
        }
        screen.app.ws.focused = left;
        let it = screen.app.ws.tab_mut();
        it.prefs.mode = mode;
        it.visible_dirty = true;
        it.selection = [folder.clone()].into();
        it.cursor = Some(folder.clone());
        let start = Instant::now();
        while offset(&screen, tab, files).is_none() {
            assert!(start.elapsed() < Duration::from_secs(60), "{mode:?}");
            screen.frame(vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut moved = Vec::new();
        for jumps in [false, true] {
            screen.step = 0.3;
            screen.app.ws.tab_mut().jump_to(Edge::Top);
            for _ in 0..9 {
                screen.frame(vec![]);
            }
            screen.step = 0.005;
            let (before, first) = offset(&screen, tab, files).unwrap();
            let turn = Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0., -5.),
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::NONE,
            };
            let over = first + vec2(beside, 100.);
            screen.frame(vec![Event::PointerMoved(over), turn.clone()]);
            let mut events = vec![turn];
            if jumps {
                events.extend(key(Key::ArrowDown, Modifiers::ALT | Modifiers::SHIFT));
            }
            screen.frame(events);
            for _ in 0..200 {
                screen.frame(vec![]);
            }
            let scrolled = screen.app.ws.tab().scrolled.unwrap();
            assert_eq!(scrolled.is_at(Edge::Bottom), jumps, "{mode:?} {scrolled:?}");
            assert_eq!(scrolled.is_at(Edge::Top), !jumps, "{mode:?} {scrolled:?}");
            moved.push(offset(&screen, tab, files).unwrap().0 - before);
        }
        assert!(
            moved[0] > 100. && (moved[0] - moved[1]).abs() < 1.,
            "{mode:?} {moved:?}"
        );
    }
}

/// The number of files makes room for them, and so do the buttons of the filter.
#[test]
fn a_narrow_window_keeps_the_buttons_to_jump() {
    let Some(profile) = own_profile("a_narrow_window_keeps_the_buttons_to_jump") else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    screen.shows(&files.iter().collect::<Vec<_>>());
    screen.app.cfg.show_sidebar = false;
    screen.app.cfg.show_inspector = false;
    let tab = screen.app.ws.tab().id;
    let count = format!("{}  600", egui_phosphor::regular::FILE);
    let mut counted = Vec::new();
    for width in (crate::ui::workspace_view::MIN_PANEL as usize..700).step_by(20) {
        screen.size.x = width as f32;
        screen.frame(vec![]);
        let texts = screen.frame(vec![]);
        let buttons = JUMPS.map(|(command, ..)| screen.jump_button(tab, command).unwrap());
        let [bottom, top] = buttons;
        assert!(top.right() <= bottom.left() && bottom.right() <= width as f32);
        let before = ["filter", "f_expand", "f_types", "f_folders", "f_files"];
        for name in before {
            let other = screen.ctx.read_response(egui::Id::new((name, tab)));
            let end = other.map_or(0., |other| other.rect.right());
            assert!(end <= top.left(), "{name} at {width}: {end} {top:?}");
        }
        let shown = texts.iter().find(|(text, _)| *text == count);
        assert!(shown.is_none_or(|(_, at)| at.x < top.left()), "{width}");
        counted.push(shown.is_some());
    }
    assert!(!counted[0] && counted[counted.len() - 1]);
    // Such a panel comes from several splits. The filter stays there.
    for width in [45, 50, 77, 78, 100, 145, 146] {
        // (every file has that letter)
        for text in ["", "t"] {
            screen.size.x = width as f32;
            screen.app.ws.tab_mut().query.text = text.to_owned();
            screen.app.ws.tab_mut().visible_dirty = true;
            screen.frame(vec![]);
            screen.frame(vec![]);
            let shown = JUMPS.map(|(command, ..)| screen.jump_button(tab, command).is_some());
            assert_eq!(shown, [width >= 146; 2], "{width}");
            let field = screen.ctx.read_response(egui::Id::new(("filter", tab)));
            let field = field.unwrap().rect;
            assert!(
                field.width() > 5. && field.right() <= width as f32,
                "{width} {text}: {field:?}"
            );
        }
    }
}

/// It is wider than the bar, but beside the files, so a press is either for the one or for the other.
#[test]
fn a_scroll_bar_can_be_grabbed_beside_it_and_covers_no_file() {
    let name = "a_scroll_bar_can_be_grabbed_beside_it_and_covers_no_file";
    let Some(profile) = own_profile(name) else {
        return;
    };
    let (dir, files) = long_folder(&profile);
    let mut screen = Screen::new(dir);
    screen.shows(&files.iter().collect::<Vec<_>>());
    screen.app.cfg.show_sidebar = false;
    screen.app.cfg.show_inspector = false;
    let button = |pos, pressed| {
        vec![Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }]
    };
    let area = 12.;
    use crate::model::ViewMode::{Columns, Details, Grid, List, Tree};
    for wide in [false, true] {
        screen.app.cfg.wide_scroll_bars = wide;
        for mode in [Details, List, Grid, Tree, Columns] {
            let place = format!("{mode:?} {wide}");
            let tab = screen.app.ws.tab_mut();
            tab.prefs.mode = mode;
            tab.visible_dirty = true;
            tab.selection = [files[1].clone()].into();
            tab.cursor = Some(files[1].clone());
            tab.jump_to(Edge::Top);
            for _ in 0..5 {
                screen.frame(vec![]);
            }
            let row = |screen: &Screen, file| screen.row(file).unwrap();
            let first = row(&screen, &files[0]);
            // where the view ends, and the way along its bar
            let end = match mode {
                List => screen.size.y - 38.,
                Columns => first.left() + 260.,
                _ => screen.size.x,
            };
            // (icons have more room around them)
            let start = first.min - egui::Vec2::splat(if mode == Grid { 15. } else { 0. });
            let on_bar = |beside: f32, along: f32| match mode {
                List => pos2(start.x + along, end - beside),
                _ => pos2(end - beside, start.y + along),
            };
            // no file reaches below it
            let shown: Vec<_> = files.iter().filter_map(|f| screen.row(f)).collect();
            assert!(shown.len() > 9, "{place}");
            for row in shown {
                let last = if mode == List {
                    row.bottom()
                } else {
                    row.right()
                };
                assert!(last <= end - area, "{place}: {row:?} {end}");
            }
            // The handle is long enough to be grabbed below its middle: nothing moves yet.
            let from = on_bar(area - 1., 28.);
            screen.frame(vec![Event::PointerMoved(from)]);
            screen.frame(button(from, true));
            screen.frame(vec![]);
            let offset = |screen: &Screen| screen.app.ws.tab().scrolled.unwrap().offset;
            assert_eq!(offset(&screen), 0., "{place}");
            let to = on_bar(area - 1., 90.);
            screen.frame(vec![Event::PointerMoved(to)]);
            screen.frame(button(to, false));
            screen.frame(vec![]);
            assert!(offset(&screen) > 100., "{place}: {}", offset(&screen));
            let tab = screen.app.ws.tab();
            assert_eq!(tab.selection, [files[1].clone()].into(), "{place}");
            // Right beside it is the file.
            if matches!(mode, Details | Tree | Columns) {
                let seen = files.iter().filter(|f| screen.row(f).is_some()).nth(5);
                let file = seen.unwrap().clone();
                let at = pos2(end - area - 5., row(&screen, &file).center().y);
                screen.take(&click(at), 0b111);
                let tab = screen.app.ws.tab();
                assert_eq!(tab.selection, [file].into(), "{place}");
            }
        }
    }
}

/// Down in the filter goes to the files, and stays at the one that is selected, also in a folder of the tree.
#[test]
fn down_in_the_filter_keeps_what_is_selected() {
    let Some(profile) = own_profile("down_in_the_filter_keeps_what_is_selected") else {
        return;
    };
    let dir = profile.join("files");
    let folder = dir.join("a");
    fs::create_dir_all(&folder).unwrap();
    let [inside, below] = ["a/inside", "below"].map(|name| dir.join(name));
    fs::write(&inside, "").unwrap();
    fs::write(&below, "").unwrap();
    let mut screen = Screen::new(dir);
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::ViewTree);
    screen.app.ws.tab_mut().tree_expanded.insert(folder.clone());
    screen.app.run(&ctx, CommandId::Refresh);
    screen.shows(&[&folder, &inside, &below]);
    // (what the filter hides can't stay)
    let filtered = [
        ("", &inside, &inside),
        ("", &below, &below),
        ("below", &inside, &below),
    ];
    let keys = [Key::ArrowDown, Key::Enter];
    for (pressed, (text, from, to)) in keys.iter().flat_map(|k| filtered.map(|f| (*k, f))) {
        let tab = screen.app.ws.tab_mut();
        tab.query.text.clear();
        tab.visible_dirty = true;
        screen.shows(&[&folder, &inside, &below]);
        screen.frame(screen.click(from).concat());
        assert_eq!(screen.app.ws.tab().targets(), std::slice::from_ref(from));
        screen.app.run(&ctx, CommandId::Filter);
        screen.frame(vec![]);
        if !text.is_empty() {
            screen.frame(vec![Event::Text(text.into())]);
            screen.shows(&[&below]);
        }
        screen.frame(key(pressed, Modifiers::NONE));
        screen.frame(vec![]);
        let tab = screen.app.ws.tab();
        let now = (tab.cursor.as_ref(), tab.targets());
        assert_eq!(now, (Some(to), vec![to.clone()]), "{pressed:?} {text}");
    }
}

/// So the next Delete is never for a file far away.
#[test]
fn what_is_next_in_the_tree_is_selected_after_delete() {
    let Some(profile) = own_profile("what_is_next_in_the_tree_is_selected_after_delete") else {
        return;
    };
    let dir = profile.join("files");
    let paths = ["a", "b", "b/1", "b/2", "c", "d"].map(|name| dir.join(name));
    let [a, b, b1, b2, c, d] = &paths;
    let mut screen = Screen::new(dir.clone());
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::ViewTree);
    let all_again = |screen: &mut Screen| {
        // (folders come first)
        fs::create_dir_all(a).unwrap();
        fs::create_dir_all(b).unwrap();
        for file in [b1, b2, c, d] {
            fs::write(file, "").unwrap();
        }
        screen.app.ws.tab_mut().tree_expanded = [b.clone()].into();
        screen.app.run(&ctx, CommandId::Refresh);
        screen.shows(&paths.each_ref());
    };
    for (selected, cursor, next) in [
        (&[b1][..], b1, Some(b2)),
        (&[b2], b2, Some(c)),
        (&[d], d, Some(c)),
        (&[b2, c, d], c, Some(b1)),
        // what is in a folder goes with it
        (&[b], b, Some(c)),
        (&[b, b2], b2, Some(c)),
        (&[b], b1, Some(c)),
        (&[b, b1], c, Some(c)),
        (&[b, c, d], d, Some(a)),
        (&[a, b, c, d], a, None),
    ] {
        all_again(&mut screen);
        let tab = screen.app.ws.tab_mut();
        tab.selection = selected.iter().map(|path| path.to_path_buf()).collect();
        tab.cursor = Some(cursor.clone());
        screen.frame(key(Key::Delete, Modifiers::NONE));
        let tab = screen.app.ws.tab();
        assert_eq!(tab.cursor.as_ref(), next, "{selected:?}");
        let left = |path: &&PathBuf| !selected.iter().any(|gone| path.starts_with(gone));
        screen.shows(&paths.iter().filter(left).collect::<Vec<_>>());
        let targets = screen.app.ws.tab().targets();
        assert_eq!(targets, next.cloned().into_iter().collect::<Vec<_>>());
    }

    // what is still shown, as the folder wasn't read again yet, isn't next
    all_again(&mut screen);
    let tab = screen.app.ws.tab_mut();
    tab.selection = [b.clone()].into();
    tab.cursor = Some(b.clone());
    let delete = key(Key::Delete, Modifiers::NONE);
    screen.frame([delete.clone(), delete.clone(), delete].concat());
    screen.shows(&[a]);
    assert_eq!(screen.app.ws.tab().targets(), std::slice::from_ref(a));

    // nor is what waits behind another job, also if the folders were read again meanwhile
    all_again(&mut screen);
    let question = screen.ask_something(&profile);
    assert_eq!(screen.delete(&[c]).as_ref(), Some(d));
    assert_eq!(screen.delete(&[b1]).as_ref(), Some(b2));
    let new = [b.join("3"), dir.join("e")];
    new.iter().for_each(|file| fs::write(file, "").unwrap());
    screen.app.run(&ctx, CommandId::Refresh);
    screen.wait(&|app| {
        let is_shown = |new: &PathBuf| app.ws.tab().visible_paths().any(|p| p == new);
        new.iter().all(is_shown)
    });
    let all_others = [b2, d, &new[0], &new[1]];
    assert_eq!(screen.delete(&all_others).as_ref(), Some(b));

    // but it can be once that is canceled before it began
    let jobs = screen.app.deleting.keys().copied();
    for job in jobs.collect::<Vec<_>>().into_iter().chain([question]) {
        screen.app.ops.cancel(job);
    }
    screen.wait(&|app| {
        // (as nothing was deleted, no folder has to be read again first)
        assert!(app.ws.tab().deleted.is_empty());
        app.deleting.is_empty()
    });
    assert_eq!(screen.delete(&[&new[1]]).as_ref(), Some(d));
    assert!([b1, b2, c, d, &new[0]].iter().all(|file| file.exists()));
    fs::remove_file(&new[0]).unwrap();

    // the cursor is in a folder that was collapsed since
    all_again(&mut screen);
    screen.app.ws.tab_mut().tree_expanded.clear();
    screen.app.ws.tab_mut().visible_dirty = true;
    screen.shows(&[a, b, c, d]);
    let tab = screen.app.ws.tab_mut();
    tab.selection = [b.clone(), b1.clone(), b2.clone()].into();
    tab.cursor = Some(b2.clone());
    screen.frame(key(Key::Delete, Modifiers::NONE));
    let tab = screen.app.ws.tab();
    assert_eq!(
        (tab.cursor.as_ref(), tab.targets()),
        (Some(c), vec![c.clone()])
    );
    screen.shows(&[a, c, d]);

    // with a filter, the folders are only shown for what is in them, and deleting one deletes more
    let a2 = &a.join("2");
    for (deleted, cursor, next) in [
        (&[a2][..], a2, Some(b2)),
        (&[b2], b2, Some(a2)),
        (&[a2, b2], a2, None),
        // (the keyboard can be at one without selecting it)
        (&[a2], a, Some(b2)),
        (&[b2], a, Some(a2)),
        (&[a2, b2], b, None),
    ] {
        fs::create_dir_all(b).unwrap();
        fs::write(a2, "").unwrap();
        fs::write(b2, "").unwrap();
        let tab = screen.app.ws.tab_mut();
        tab.tree_expanded = [a.clone(), b.clone()].into();
        tab.query.text = "2".into();
        screen.app.run(&ctx, CommandId::Refresh);
        screen.shows(&[a, a2, b, b2]);
        let tab = screen.app.ws.tab_mut();
        tab.selection = deleted.iter().map(|path| path.to_path_buf()).collect();
        tab.cursor = Some(cursor.clone());
        screen.frame(key(Key::Delete, Modifiers::NONE));
        let left = next.map(|next| [next.parent().unwrap().to_path_buf(), next.clone()]);
        screen.shows(&left.iter().flatten().collect::<Vec<_>>());
        let tab = screen.app.ws.tab();
        let targets = next.cloned().into_iter().collect::<Vec<_>>();
        assert_eq!((tab.cursor.as_ref(), tab.targets()), (next, targets));
    }

    // what else is selected isn't shown, as its folder was collapsed since
    let [a12, other] = &["12", "other"].map(|name| a.join(name));
    fs::create_dir_all(b).unwrap();
    for file in [a2, a12, other, b2] {
        fs::write(file, "").unwrap();
    }
    screen.app.ws.tab_mut().tree_expanded = [a.clone(), b.clone()].into();
    screen.app.run(&ctx, CommandId::Refresh);
    screen.shows(&[a, a2, a12, b, b2]);
    let tab = screen.app.ws.tab_mut();
    tab.selection = [a2.clone(), b2.clone()].into();
    tab.cursor = Some(a2.clone());
    tab.tree_expanded.remove(b);
    tab.visible_dirty = true;
    screen.frame(vec![]);
    screen.frame(key(Key::ArrowUp, Modifiers::CTRL | Modifiers::COMMAND));
    assert_eq!(screen.app.ws.tab().cursor.as_ref(), Some(a));
    screen.frame(key(Key::Delete, Modifiers::NONE));
    assert_eq!(screen.app.ws.tab().cursor.as_ref(), Some(a12));
    screen.wait(&|app| !a2.exists() && app.ws.tab().selection.is_empty());
    assert_eq!(screen.app.ws.tab().targets(), std::slice::from_ref(a12));
    screen.frame(key(Key::Delete, Modifiers::NONE));
    screen.wait(&|app| !a12.exists() && app.deleting.is_empty());
    assert!(other.exists());
}

/// Whatever happens before the folders are read again.
#[test]
fn only_what_is_left_is_next_in_the_tree() {
    let Some(profile) = own_profile("only_what_is_left_is_next_in_the_tree") else {
        return;
    };
    let dir = profile.join("files");
    let paths = ["a", "b", "b/1", "b/2", "c"].map(|name| dir.join(name));
    let [a, b, b1, b2, c] = &paths;
    let all_again = |screen: &mut Screen| {
        // (or the last one could still delete what is written now)
        screen.wait(&|app| app.ops.jobs().iter().all(|j| j.state.is_finished()));
        fs::create_dir_all(a).unwrap();
        fs::create_dir_all(b).unwrap();
        for file in [b1, b2, c] {
            fs::write(file, "").unwrap();
        }
        let tab = screen.app.ws.tab_mut();
        tab.prefs.mode = ViewMode::Tree;
        tab.tree_expanded = [b.clone()].into();
        screen.app.run(&screen.ctx.clone(), CommandId::Refresh);
        screen.shows(&paths.each_ref());
    };
    fs::create_dir(&dir).unwrap();
    let mut screen = Screen::new(dir.clone());
    let ctx = screen.ctx.clone();

    // the folder is opened before it is deleted, and is there again later
    all_again(&mut screen);
    let question = screen.ask_something(&profile);
    assert_eq!(screen.delete(&[b]).as_ref(), Some(c));
    let here = Destination::CurrentTab;
    screen.app.navigate(None, b.clone(), here);
    screen.shows_while_asking(&[b1, b2]);
    screen.app.ops.cancel(question);
    screen.wait(&|app| app.deleting.is_empty());
    assert!(!b.exists());
    fs::create_dir(b).unwrap();
    for file in [b1, b2] {
        fs::write(file, "").unwrap();
    }
    screen.app.navigate(None, b.clone(), here);
    screen.app.run(&ctx, CommandId::Refresh);
    screen.shows(&[b1, b2]);
    assert_eq!(screen.delete(&[b1]).as_ref(), Some(b2));
    screen.shows(&[b2]);

    // the folder is collapsed before something in it is deleted, and that is undone
    screen.app.navigate(None, dir.clone(), here);
    all_again(&mut screen);
    let question = screen.ask_something(&profile);
    let trash = Action::TrashPaths(SelectedSources::capture(vec![b1.clone()]));
    screen.app.execute(&ctx, trash);
    let at_b = |screen: &mut Screen, arrow: Key| {
        let tab = screen.app.ws.tab_mut();
        tab.selection.clear();
        tab.cursor = Some(b.clone());
        screen.frame(key(arrow, Modifiers::NONE));
    };
    at_b(&mut screen, Key::ArrowLeft);
    screen.shows_while_asking(&[a, b, c]);
    screen.app.ops.cancel(question);
    screen.shows(&[a, b, c]);
    assert!(!b1.exists());
    at_b(&mut screen, Key::ArrowRight);
    screen.shows(&[a, b, b2, c]);
    at_b(&mut screen, Key::ArrowLeft);
    screen.app.run(&ctx, CommandId::Undo);
    screen.shows(&[a, b, c]);
    at_b(&mut screen, Key::ArrowRight);
    screen.shows(&paths.each_ref());
    assert_eq!(screen.delete(&[b2, c]).as_ref(), Some(b1));

    // it is collapsed after that, but before it was read again
    all_again(&mut screen);
    screen.delete(&[b1]);
    screen.wait(&|app| !app.ws.tab().deleted.is_empty());
    screen.app.ws.tab_mut().tree_expanded.clear();
    screen.wait(&|app| app.ws.tab().deleted.is_empty());
    assert!(!screen.app.ws.tab().tree_children.contains_key(b));
    screen.shows(&[a, b, c]);
    at_b(&mut screen, Key::ArrowRight);
    screen.shows(&[a, b, b2, c]);

    // a file is deleted twice, and the second time is canceled
    all_again(&mut screen);
    let question = screen.ask_something(&profile);
    (0..2).for_each(|_| drop(screen.delete(&[c])));
    let last = screen.app.ops.jobs().iter().map(|job| job.id).max();
    screen.app.ops.cancel(last.unwrap());
    screen.app.ops.cancel(question);
    screen.wait(&|app| {
        let tab = app.ws.tab();
        let is_shown = tab.visible_paths().any(|path| path == c);
        let waits = app.deleting.values().any(|paths| paths.contains(c));
        assert!(!is_shown || waits || tab.deleted.contains(c));
        app.deleting.is_empty()
    });
    screen.shows(&[a, b, b1, b2]);

    // another tab deletes it
    all_again(&mut screen);
    let first = screen.app.ws.tab().id;
    screen.app.run(&ctx, CommandId::NewTab);
    assert_ne!(screen.app.ws.tab().id, first);
    all_again(&mut screen);
    let question = screen.ask_something(&profile);
    assert_eq!(screen.delete(&[b]).as_ref(), Some(c));
    screen.app.run(&ctx, CommandId::NextTab);
    assert_eq!(screen.app.ws.tab().id, first);
    assert_eq!(screen.delete(&[c]).as_ref(), Some(a));
    screen.app.ops.cancel(question);
    screen.shows(&[a]);
}

/// Icons that were put somewhere only flow while there is a filter, whatever is chosen meanwhile.
#[test]
fn a_filter_keeps_where_icons_were_put() {
    use crate::fs::canvas::{Canvas, Point};
    let Some(profile) = own_profile("a_filter_keeps_where_icons_were_put") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let [ab, b, bc, x] = [("ab", 3), ("b", 1), ("bc", 2), ("x", 4)].map(|(name, size)| {
        let file = dir.join(name);
        fs::write(&file, vec![b'x'; size]).unwrap();
        file
    });
    let mut screen = Screen::new(dir.clone());
    screen.shows(&[&ab, &b, &bc, &x]);
    let ctx = screen.ctx.clone();
    let mut canvas = Canvas::empty(4, 1.);
    for (n, name) in ["x", "bc", "b", "ab"].into_iter().enumerate() {
        let place = Point::from_cells(n as f32, 0.);
        canvas.points.insert(name.into(), place);
    }
    screen.app.arrangements.set_canvas(&dir, canvas);
    screen.app.run(&ctx, CommandId::ViewGrid);
    screen.app.run(&ctx, CommandId::FreePlacement);
    let placed = [&x, &bc, &b, &ab];
    screen.shows(&placed);

    let filter = |screen: &mut Screen, text: &str| {
        let tab = screen.app.ws.tab_mut();
        tab.query.text = text.into();
        tab.visible_dirty = true;
    };
    let tab = screen.app.ws.tab().id;
    let options = egui::Id::new(("hdr_view", tab)).with("popup");
    // ("Sort by" is above "Group by", which has a "Size" as well)
    let choose = |screen: &mut Screen, label: &str| {
        egui::Popup::open_id(&ctx, options);
        for _ in 0..3 {
            screen.frame(vec![]);
        }
        let texts = screen.frame(vec![]);
        let at = texts.iter().filter(|(text, _)| text.ends_with(label));
        let at = at.map(|(_, at)| *at).min_by(|a, b| a.y.total_cmp(&b.y));
        screen.take(&click(at.unwrap_or_else(|| panic!("{texts:?}"))), 0b111);
        egui::Popup::close_all(&ctx);
        screen.frame(vec![]);
    };
    for in_options in [false, true] {
        screen.app.ws.tab_mut().prefs.sort = Default::default();
        filter(&mut screen, "b");
        screen.shows(&[&b, &bc, &ab]);
        if in_options {
            // (nothing is to turn around while the best match comes first)
            choose(&mut screen, "Z → A");
            assert!(screen.app.ws.tab().prefs.sort.ascending);
            choose(&mut screen, "Size");
        } else {
            screen.app.run(&ctx, CommandId::SortBySize);
        }
        screen.shows(&[&ab, &bc, &b]);
        filter(&mut screen, "");
        screen.shows(&placed);
    }
    // (a group can't be seen in the free placement, so that ends then, but not how they are sorted)
    filter(&mut screen, "b");
    screen.app.run(&ctx, CommandId::GroupByType);
    assert_eq!(screen.app.ws.tab().prefs.sort.key, SortKey::Size);
    filter(&mut screen, "");
    screen.shows(&[&x, &ab, &bc, &b]);
    // Without a filter, the icons flow from then on.
    screen.app.run(&ctx, CommandId::GroupNone);
    screen.app.run(&ctx, CommandId::FreePlacement);
    screen.shows(&placed);
    screen.app.run(&ctx, CommandId::SortByName);
    screen.shows(&[&ab, &b, &bc, &x]);
}

/// Also the last one, after which no file is left.
#[test]
fn every_group_can_be_collapsed_and_opened_again() {
    let Some(profile) = own_profile("every_group_can_be_collapsed_and_opened_again") else {
        return;
    };
    let dir = profile.join("files");
    fs::create_dir(&dir).unwrap();
    let [md, png] = ["a.md", "b.png"].map(|name| dir.join(name));
    fs::write(&md, "").unwrap();
    fs::write(&png, "").unwrap();
    let mut screen = Screen::new(dir);
    let ctx = screen.ctx.clone();
    screen.app.run(&ctx, CommandId::GroupByType);
    screen.shows(&[&md, &png]);
    let click_heading = |screen: &mut Screen, label: &str| {
        let texts = screen.frame(vec![]);
        let heading = texts.iter().find(|(text, _)| text == label);
        let at = heading.unwrap_or_else(|| panic!("{texts:?}")).1;
        screen.take(&click(at), 0b111);
    };
    for (label, left) in [("MD", vec![&png]), ("PNG", vec![])] {
        click_heading(&mut screen, label);
        screen.shows(&left);
    }
    screen.app.run(&ctx, CommandId::SelectAll);
    screen.frame(key(Key::ArrowDown, Modifiers::NONE));
    assert!(screen.app.ws.tab().targets().is_empty());
    for (label, back) in [("PNG", vec![&png]), ("MD", vec![&md, &png])] {
        click_heading(&mut screen, label);
        screen.shows(&back);
    }
    // (what the filter hides has no heading)
    screen.app.ws.tab_mut().query.text = "none".into();
    screen.app.ws.tab_mut().visible_dirty = true;
    screen.shows(&[]);
    let texts = screen.frame(vec![]);
    assert!(
        texts.iter().any(|(text, _)| text == "No matching items"),
        "{texts:?}"
    );
}

/// The files in the folders below come later, but those that are there already are in the new order at once.
#[test]
fn expanding_a_filtered_tree_sorts_it_at_once() {
    let Some(profile) = own_profile("expanding_a_filtered_tree_sorts_it_at_once") else {
        return;
    };
    let dir = profile.join("files");
    let folder = dir.join("ab");
    fs::create_dir_all(&folder).unwrap();
    let [inside, b] = ["ab/cb", "b"].map(|name| dir.join(name));
    fs::write(&inside, "").unwrap();
    fs::write(&b, "").unwrap();
    let mut screen = Screen::new(dir);
    let ctx = screen.ctx.clone();
    screen.app.cfg.folders_first = false;
    screen.app.run(&ctx, CommandId::ViewTree);
    let tab = screen.app.ws.tab_mut();
    tab.query.text = "b".into();
    tab.tree_expanded.insert(folder.clone());
    screen.app.run(&ctx, CommandId::Refresh);
    screen.shows(&[&folder, &inside, &b]);
    let now = |screen: &mut Screen| -> Vec<PathBuf> {
        screen.app.recompute_visible();
        screen.app.ws.tab().visible_paths().cloned().collect()
    };
    let tree = [folder.clone(), inside.clone(), b.clone()];
    // (also if the files from the folders below haven't come yet)
    screen.app.run(&ctx, CommandId::ToggleExpand);
    assert_eq!(now(&mut screen), [b.clone(), folder.clone()]);
    screen.app.run(&ctx, CommandId::ToggleExpand);
    assert_eq!(now(&mut screen), tree);
    screen.app.run(&ctx, CommandId::ToggleExpand);
    screen.shows(&[&b, &folder, &inside]);
    // The way back, those files aren't in the tree twice until this folder is read again.
    screen.app.run(&ctx, CommandId::ToggleExpand);
    assert_eq!(now(&mut screen), tree);
    screen.shows(&[&folder, &inside, &b]);

    // Nor are they in the column of this folder then: the one beside it has them.
    screen.app.run(&ctx, CommandId::ViewColumns);
    let tab = screen.app.ws.tab_mut();
    tab.query.text.clear();
    tab.cursor = Some(folder.clone());
    let columns = |screen: &mut Screen| -> Vec<Vec<PathBuf>> {
        screen.frame(vec![]);
        let columns = crate::ui::views::columns::frames(screen.app.ws.tab()).into_iter();
        let paths =
            |entries: &[crate::model::Entry]| entries.iter().map(|e| e.path.clone()).collect();
        columns
            .map(|column| paths(&column.entries))
            .rev()
            .take(2)
            .collect()
    };
    let both = [vec![inside.clone()], vec![folder.clone(), b.clone()]];
    let start = Instant::now();
    while columns(&mut screen) != both {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{:?}",
            columns(&mut screen)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    screen.app.run(&ctx, CommandId::ToggleExpand);
    screen.shows(&[&folder, &b, &inside]);
    screen.app.run(&ctx, CommandId::ToggleExpand);
    screen.app.recompute_visible();
    let now = crate::ui::views::columns::frames(screen.app.ws.tab()).into_iter();
    let now: Vec<_> = now
        .map(|c| c.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>())
        .rev()
        .collect();
    assert_eq!(now[..2], both);
}

/// "?" has Shift on most keyboards, but not on all.
#[test]
fn a_question_mark_shows_the_shortcuts() {
    let Some(profile) = own_profile("a_question_mark_shows_the_shortcuts") else {
        return;
    };
    let mut screen = Screen::new(profile);
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    for modifiers in [ctrl | Modifiers::SHIFT, ctrl] {
        screen.frame(vec![]);
        screen.frame(key(Key::Questionmark, modifiers));
        let popup = screen.app.popup.take();
        let is_shown = matches!(popup, Some(Popup::Dialog(Dialog::Shortcuts(_))));
        assert!(is_shown, "{modifiers:?}");
    }
}
