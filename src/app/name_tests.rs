use super::*;
use crate::fs::web::{Address, Fetched};
use crate::model::{GroupBy, ViewMode};
use crate::ui::batch_rename::{BatchRenameState, CaseMode, DateSource, InsertAt, Step};
use crate::ui::web_media;
use crate::workspace::TabId;
use egui::accesskit::{Action as Does, Node, NodeId, Role, Toggled, TreeUpdate};
use egui::{Event, Id, Key, Modifiers, Rect, pos2, vec2};
use std::{fs, process::Command};

struct Window {
    ctx: egui::Context,
    app: FilespaceApp,
    width: f32,
    time: f64,
    nameless: Vec<String>,
    /// Texts with a single word on the last line.
    lone: std::collections::BTreeSet<String>,
}

impl Window {
    fn frame(&mut self) -> TreeUpdate {
        self.frame_with(vec![])
    }

    fn frame_with(&mut self, events: Vec<Event>) -> TreeUpdate {
        self.time += 1.;
        let input = egui::RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(self.width, 900.))),
            events,
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let draw = |ui: &mut egui::Ui| eframe::App::ui(&mut self.app, ui, &mut frame);
        let mut output = self.ctx.run_ui(input, draw);
        output.textures_delta.clear();
        let lone = crate::ui::dialogs::bad_last_lines(&output.shapes);
        self.lone.extend(lone);
        let tree = output.platform_output.accesskit_update.unwrap();
        // (AccessKit panics without it)
        assert!(tree.nodes.iter().any(|(id, _)| *id == tree.focus));
        tree
    }

    /// What a screen reader says after `key`: what has the keyboard, or what the keys are at in there.
    fn press(&mut self, key: Key) -> String {
        let tree = self.frame_with(vec![self::key(key, true), self::key(key, false)]);
        let said = said_at_keys(&tree);
        // (or it would say something else in between)
        assert_eq!(said, self.now_at());
        said
    }

    fn click(&mut self, pos: egui::Pos2) -> TreeUpdate {
        let button = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame_with(vec![Event::PointerMoved(pos), button(true)]);
        // (a click is shorter than the time between two frames here)
        self.time -= 0.9;
        self.frame_with(vec![button(false)])
    }

    /// What the keys are at in the list below a field.
    fn row(&mut self) -> Option<NodeId> {
        let tree = self.frame();
        let field = tree.nodes.iter().find(|(id, _)| *id == tree.focus);
        field.unwrap().1.active_descendant()
    }

    fn now_at(&mut self) -> String {
        self.frame();
        said_at_keys(&self.frame())
    }

    /// Notes what can be clicked, changed or typed into, and has no name that a screen reader could say, or one with the
    /// keys in it. Returns the others: "role: name, description", with "pressed" or "not pressed" for buttons that stay
    /// pressed, "ticked" or "not ticked" for check boxes, "selected", and "off" for what is switched off.
    fn look(&mut self, place: &str) -> Vec<String> {
        // (what just opened isn't there at once)
        self.frame();
        self.frame();
        let tree = self.frame();
        let (panel, tab) = (self.app.ws.focused, self.app.ws.tab().id);
        // (what is around the buttons and files, and in a drop-down)
        let empty_places = [
            Id::new(("filespace-side-header", true)),
            Id::new(("filespace-side-header", false)),
            Id::new(("tabstrip_bg", panel)),
            Id::new(("view_bg", tab)),
            view_options(tab).with("move"),
            types(tab).with("move"),
        ];
        let empty_places = empty_places.map(|id| id.value());
        let mut said = vec![];
        for (id, node) in tree.nodes {
            let has_letters = |text: &str| text.contains(char::is_alphanumeric);
            let has_icon = |text: &str| text.contains(|c| ('\u{e000}'..='\u{f8ff}').contains(&c));
            // (the name of a text is what it says)
            let is_text = match node.role() {
                Role::Label => node
                    .value()
                    .is_none_or(|text| has_letters(text) || !has_icon(text)),
                role => role == Role::GenericContainer,
            };
            // (egui names no scroll bars, and the keys scroll, too)
            let is_bar = node.role() == Role::ScrollBar;
            // (what is switched off doesn't do anything. A window is, in its first frame, and the icons in it need no name.)
            let does = |action| node.supports_action(action);
            let is_heading = node.role() == Role::ColumnHeader;
            assert!(!is_heading || !does(Does::Click), "{place}: {node:?}");
            let is_off = node.is_disabled() && node.role() != Role::Label;
            let is_used = is_off || does(Does::Click) || does(Does::SetValue) || is_heading;
            if is_text || is_bar || !is_used {
                continue;
            }
            let name = node.label().unwrap_or_default();
            let has_role = node.role() != Role::Unknown;
            let has_keys = ["\n", "Ctrl+", "Alt+", "Shift+"].map(|part| name.contains(part));
            if has_role && has_letters(name) && !has_keys.contains(&true) {
                said.push(spoken(&node));
            } else if !empty_places.contains(&id.0) {
                let Rect { min, max } = node.bounds().map_or(Rect::NOTHING, |b| {
                    Rect::from_x_y_ranges(b.x0 as f32..=b.x1 as f32, b.y0 as f32..=b.y1 as f32)
                });
                let what = format!("{place}: {:?} {name:?} at {min:?} - {max:?}", node.role());
                self.nameless.push(what);
            }
        }
        said
    }

    fn wait_for(&mut self, inside: &str) {
        let start = Instant::now();
        while !self.look(inside).iter().any(|said| said == inside) {
            assert!(start.elapsed() < Duration::from_secs(60), "{inside}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for a text that is only there to be read.
    fn wait_for_text(&mut self, part: &str) {
        let start = Instant::now();
        let is_it = |node: &Node| node.value().is_some_and(|text| text.contains(part));
        while !self.frame().nodes.iter().any(|(_, node)| is_it(node)) {
            assert!(start.elapsed() < Duration::from_secs(60), "{part}");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.look(part);
    }
}

fn key(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn said_at_keys(tree: &TreeUpdate) -> String {
    let node = |at| &tree.nodes.iter().find(|(id, _)| *id == at).unwrap().1;
    let parent = |at: &NodeId| tree.nodes.iter().find(|(_, n)| n.children().contains(at));
    let at = node(tree.focus).active_descendant().unwrap_or(tree.focus);
    let mut said = spoken(node(at));
    if let Some(pos) = node(at).position_in_set() {
        let mut above = std::iter::successors(parent(&at), |(id, _)| parent(id));
        let count = above.find_map(|(_, node)| node.size_of_set()).unwrap();
        said += &format!(", {} of {count}", pos + 1);
    }
    said
}

fn view_options(tab: TabId) -> Id {
    Id::new(("hdr_view", tab)).with("popup")
}

fn types(tab: TabId) -> Id {
    Id::new(("types", tab))
}

fn spoken(node: &Node) -> String {
    let mut said = format!("{:?}: {}", node.role(), node.label().unwrap_or_default());
    if let Some(more) = node.description() {
        said += &format!(", {more}");
    }
    match (node.role(), node.toggled()) {
        (Role::Button | Role::RadioButton, Some(Toggled::True)) => said += ", pressed",
        (Role::Button | Role::RadioButton, Some(Toggled::False)) => said += ", not pressed",
        (Role::CheckBox, Some(Toggled::True)) => said += ", ticked",
        (Role::CheckBox, Some(Toggled::False)) => said += ", not ticked",
        _ => {}
    }
    if node.is_selected() == Some(true) {
        said += ", selected";
    }
    if node.is_disabled() {
        said += ", off";
    }
    said
}

/// Runs `test` again with folders of its own, which it gets there.
fn own_profile(test: &str) -> Option<PathBuf> {
    const PROFILE: &str = "FILESPACE_TEST_NAMES";
    if let Some(profile) = std::env::var_os(PROFILE) {
        let profile = PathBuf::from(profile);
        fs::write(profile.join("ran"), "").unwrap();
        return Some(profile);
    }
    let tmp = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("app::name_tests::{test}")])
        .arg("--nocapture")
        .env(PROFILE, tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .env("XDG_CACHE_HOME", tmp.path().join("cache"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
        // (with these, the window has no buttons of its own)
        .env_remove("FILESPACE_SYSTEM_DECORATIONS")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(tmp.path().join("ran").exists(), "there is no test {test}");
    None
}

fn wait_for_files(app: &mut FilespaceApp, count: usize) {
    let start = Instant::now();
    while app.ws.tab().listing.entries.len() != count {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
        app.process_events();
    }
}

fn open(dir: &Path, count: usize) -> Window {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.to_owned()), false);
    crate::ui::install_fonts(&ctx);
    // (the names don't come from the tooltips alone)
    app.cfg.show_tooltips = false;
    app.apply_config(&ctx);
    // (and the desktop decides which buttons a window has)
    app.theme.window_buttons_right = vec!["close".into()];
    app.mounts_refreshed = Some(Instant::now() + Duration::from_secs(3600));
    wait_for_files(&mut app, count);
    Window {
        ctx,
        app,
        width: 1300.,
        time: 0.,
        nameless: vec![],
        lone: Default::default(),
    }
}

/// The files and the rows below a field aren't widgets that the keyboard goes to.
#[test]
fn the_keys_say_where_they_are() {
    let Some(profile) = own_profile("the_keys_say_where_they_are") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir_all(dir.join("inside")).unwrap();
    let other = profile.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("more.txt"), "x").unwrap();
    for file in 1..=99 {
        fs::write(dir.join(format!("{file:02}.txt")), "x").unwrap();
    }
    let mut window = open(&dir, 100);
    let ctx = window.ctx.clone();
    let title = format!("Window: {} — Filespace", dir.display());
    assert_eq!(window.now_at(), title);
    for mode in [
        ViewMode::Details,
        ViewMode::List,
        ViewMode::Grid,
        ViewMode::Columns,
        ViewMode::Tree,
    ] {
        window.app.set_view(|prefs| prefs.mode = mode);
        window.app.run(&ctx, CommandId::SelectNone);
        window.app.ws.tab_mut().cursor = None;
        assert_eq!(window.now_at(), title, "{mode:?}");
        let first = match mode {
            ViewMode::Tree => "ListItem: inside, Folder, collapsed, selected, 1 of 100",
            _ => "ListItem: inside, Folder, selected, 1 of 100",
        };
        assert_eq!(window.press(Key::ArrowDown), first, "{mode:?}");
        // (or it would say the whole title after each menu)
        egui::Popup::open_id(&ctx, view_options(window.app.ws.tab().id));
        window.frame();
        assert_eq!(window.now_at(), first, "{mode:?}");
        egui::Popup::close_all(&ctx);
        window.frame();
        let last = "ListItem: 99.txt, selected, 100 of 100";
        assert_eq!(window.press(Key::End), last, "{mode:?}");
        let row = Id::new(("row", window.app.ws.tab().id, dir.join("99.txt")));
        let place = ctx.read_response(row).unwrap().rect;
        assert!(place.is_positive(), "{mode:?}: the pointer can't reach it");
        // (the name isn't written in the row before the next frame)
        window.app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
            path: dir.join("99.txt"),
            text: "99.txt".into(),
            just_started: true,
        });
        assert!(window.now_at().starts_with("TextInput: "), "{mode:?}");
        let tree = window.frame_with(vec![self::key(Key::Escape, true)]);
        assert_eq!(said_at_keys(&tree), last, "{mode:?}");
        window.frame_with(vec![self::key(Key::Escape, false)]);
    }

    // (the keys are still at the last file when another one is clicked, which isn't on the screen then)
    window.press(Key::Home);
    let row = |file: &str| Id::new(("row", window.app.ws.tab().id, dir.join(file)));
    let (clicked, last) = (row("03.txt"), row("99.txt"));
    let pos = ctx.read_response(clicked).unwrap().rect.center();
    window.app.ws.tab_mut().cursor = Some(dir.join("99.txt"));
    window.frame();
    assert!(!ctx.read_response(last).unwrap().rect.is_positive());
    let tree = window.click(pos);
    assert!(said_at_keys(&tree).starts_with("ListItem: 99.txt"));
    assert_eq!(window.now_at(), "ListItem: 03.txt, selected, 4 of 100");

    // (the files of the folder before are still shown while the next one opens)
    window.app.ws.tab_mut().listing_before = true;
    assert_eq!(window.now_at(), title);
    window.app.ws.tab_mut().listing_before = false;

    window.press(Key::Home);
    window.frame_with(vec![key(Key::ArrowRight, true)]);
    let open = "ListItem: inside, Folder, expanded, selected, 1 of 100";
    assert_eq!(window.now_at(), open);
    window.frame_with(vec![key(Key::ArrowLeft, true)]);
    window.press(Key::End);

    for filter in ["nothing has this name", ""] {
        let tab = window.app.ws.tab_mut();
        tab.query.text = filter.into();
        tab.visible_dirty = true;
        let none_is_there = window.now_at() == title;
        assert_eq!(none_is_there, !filter.is_empty());
    }

    // (the key that leaves the filter goes to the first file if the cursor isn't on one, and a click to another one)
    let filter = Id::new(("filter", window.app.ws.tab().id));
    let clicked = Id::new(("row", window.app.ws.tab().id, dir.join("97.txt")));
    let pos = ctx.read_response(clicked).unwrap().rect.center();
    let first = "ListItem: inside, Folder, collapsed, selected, 1 of 100";
    let clicked = "ListItem: 97.txt, selected, 98 of 100";
    for (cursor, by_click, said) in [
        ("gone.txt", false, first),
        ("99.txt", false, "ListItem: 99.txt, 100 of 100"),
        ("99.txt", true, clicked),
    ] {
        window.app.ws.tab_mut().cursor = Some(dir.join(cursor));
        ctx.memory_mut(|memory| memory.request_focus(filter));
        assert_eq!(window.now_at(), "TextInput: Filter");
        let tree = match by_click {
            false => window.frame_with(vec![key(Key::ArrowDown, true), key(Key::ArrowDown, false)]),
            true => window.click(pos),
        };
        assert_eq!(said_at_keys(&tree), said);
        assert_eq!(window.now_at(), said);
    }
    window.press(Key::End);

    // (the frame after the key that opens the list is the first one with it, and can already have Down)
    window.app.run(&ctx, CommandId::GoTo);
    let field = window.now_at();
    let second = window.press(Key::ArrowDown);
    assert!(field.starts_with("TextInput: ") && second.starts_with("ListBoxOption: "));
    window.app.popup = None;
    window.now_at();
    let mut open = key(Key::L, true);
    if let Event::Key { modifiers, .. } = &mut open {
        *modifiers = Modifiers::CTRL.plus(Modifiers::COMMAND);
    }
    window.frame_with(vec![open]);
    let tree = window.frame_with(vec![key(Key::ArrowDown, true)]);
    let now = said_at_keys(&tree);
    assert!(now.starts_with(&field), "{now}");
    assert_eq!(window.now_at(), second);
    window.app.popup = None;
    window.now_at();

    window.app.run(&ctx, CommandId::CommandPalette);
    assert_eq!(window.now_at(), "TextInput: Run a command");
    let second = "ListBoxOption: Forward, Go to the next location in this tab's history, selected";
    assert_eq!(window.press(Key::ArrowDown), second);
    let mut rows = vec![];
    for (typed, found) in [
        ("new f", "New Empty File, Create a new empty file"),
        ("older", "New Folder, Create a new folder"),
    ] {
        let field = window.ctx.memory(|memory| memory.focused()).unwrap();
        egui::TextEdit::load_state(&ctx, field).unwrap();
        let tree = window.frame_with(vec![Event::Text(typed.into())]);
        let found = format!("ListBoxOption: {found}, selected");
        assert_eq!(said_at_keys(&tree), found);
        assert_eq!(window.now_at(), found);
        rows.push(window.row());
    }
    // (they don't notice a row that is only called something else)
    assert_ne!(rows[0], rows[1]);
    window.app.popup = None;
    window.frame();
    assert_eq!(window.now_at(), "ListItem: 99.txt, selected, 100 of 100");

    // (this frame still has the files of the tab before)
    let (pane, tab) = (window.app.ws.focused, window.app.ws.tab().id);
    window.app.navigate(None, other, Destination::NewTab);
    wait_for_files(&mut window.app, 1);
    // (each new title is said once)
    window.frame();
    let more = "ListItem: more.txt, selected, 1 of 1";
    assert_eq!(window.press(Key::End), more);
    let filter = Id::new(("filter", window.app.ws.tab().id));
    ctx.memory_mut(|memory| memory.request_focus(filter));
    assert_eq!(window.now_at(), "TextInput: Filter");
    let tab_before = ctx.read_response(Id::new(("tab", pane, tab))).unwrap();
    let pos = tab_before.rect.left_center() + vec2(12., 0.);
    let tree = window.click(pos);
    assert_eq!(window.app.ws.tab().id, tab, "the click did nothing");
    assert_eq!(said_at_keys(&tree), title);
    assert_eq!(window.now_at(), "ListItem: 99.txt, selected, 100 of 100");
}

/// The list of types takes the keyboard back in a frame that doesn't draw it.
#[test]
fn what_has_the_keyboard_is_in_the_tree() {
    let Some(profile) = own_profile("what_has_the_keyboard_is_in_the_tree") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("notes.md"), "").unwrap();
    let mut window = open(&dir, 1);
    let ctx = window.ctx.clone();
    window.app.run(&ctx, CommandId::TypeFilter);
    window.now_at();
    window.app.run(&ctx, CommandId::CommandPalette);
    window.now_at();
    window.frame_with(vec![Event::Text("Go To".into())]);
    window.frame_with(vec![key(Key::Enter, true)]);
    assert_eq!(window.now_at(), "TextInput: Open or expand a folder");
    window.frame_with(vec![key(Key::Escape, true)]);
    assert!(window.now_at().starts_with("Window: "));
}

/// Screen readers don't get to know the tooltips, and most buttons are only an icon.
#[test]
fn everything_has_a_name() {
    let Some(profile) = own_profile("everything_has_a_name") else {
        return;
    };
    let nameless = everywhere(&profile, None).nameless;
    assert!(nameless.is_empty(), "without a name: {nameless:#?}");
}

/// With large letters, as more texts have several lines then.
#[test]
fn no_text_ends_with_a_single_word() {
    let Some(profile) = own_profile("no_text_ends_with_a_single_word") else {
        return;
    };
    // (an Inspector on the right is never narrower than 240)
    for size in [
        (13., 300.),
        (16., 270.),
        (20., 340.),
        (24., 240.),
        (32., 240.),
    ] {
        let mut lone = everywhere(&profile, Some(size)).lone;
        // (people copy what went wrong, so it is shown as it is)
        lone.retain(|text| !text.starts_with("Failed: "));
        assert!(lone.is_empty(), "{size:?}: {lone:#?}");
    }
}

/// The bar beside a long one takes some of the width.
#[test]
fn the_last_words_of_a_long_command_are_not_cut() {
    let Some(profile) = own_profile("the_last_words_of_a_long_command_are_not_cut") else {
        return;
    };
    let dir = profile.join("folder");
    fs::create_dir(&dir).unwrap();
    let script = dir.join("script.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    let mut window = open(&dir, 1);
    window.app.cfg.ui_font_follow_system = false;
    window.app.cfg.ui_font_size = 24.;
    window.app.apply_config(&window.ctx.clone());
    window.app.cfg.ask_scripts = true;
    window.app.open_file(&script, true);
    window.app.next_prompt();
    // (one of these pairs fits without the bar only)
    for (wide, thin) in (17..=19).flat_map(|wide| (1..=6).map(move |thin| (wide, thin))) {
        let Some(Popup::Dialog(Dialog::Run { file, .. })) = &mut window.app.popup else {
            panic!("no question");
        };
        let long = "word ".repeat(200);
        let command = format!("{long}{} {}", "m".repeat(wide), "i".repeat(thin));
        file.kind = launch::Kind::Launcher(command);
        window.frame();
    }
    assert!(window.lone.is_empty(), "{:#?}", window.lone);
}

/// Opens one thing after the other. `size`: how large the letters are, and how wide the Inspector is.
fn everywhere(profile: &Path, size: Option<(f32, f32)>) -> Window {
    let dir = profile.join("one/two with a long name/three with a long name/folder");
    fs::create_dir_all(dir.join("inside")).unwrap();
    fs::write(dir.join("inside/more.txt"), "x").unwrap();
    fs::write(dir.join("notes.md"), "# x\n").unwrap();
    fs::write(dir.join("plain.txt"), "x\n").unwrap();
    // (there is a field to search in it from twelve on)
    let songs = (1..=12).map(|song| format!("{song}.mp3\n"));
    fs::write(dir.join("songs.m3u"), songs.collect::<String>()).unwrap();
    fs::write(dir.join("song.mid"), "damaged").unwrap();
    fs::write(dir.join("program.bin"), [0, 1, 255]).unwrap();
    fs::write(dir.join("scan.pdf"), "damaged").unwrap();
    let cube = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
    fs::write(dir.join("cube.obj"), cube).unwrap();
    let picture = dir.join("picture.png");
    image::RgbaImage::new(8, 8).save(picture).unwrap();
    let mut window = open(&dir, 9);
    let ctx = window.ctx.clone();
    if let Some((letters, inspector)) = size {
        let cfg = &mut window.app.cfg;
        cfg.ui_font_follow_system = false;
        cfg.ui_font_size = letters;
        cfg.inspector_size = inspector;
        window.app.apply_config(&ctx);
    }
    let has = |said: &[String], what: &[&str]| {
        for what in what {
            assert!(said.iter().any(|said| said == what), "{what}: {said:#?}");
        }
    };

    for mode in [ViewMode::List, ViewMode::Grid, ViewMode::Columns] {
        window.app.set_view(|prefs| prefs.mode = mode);
        let said = window.look(&format!("{mode:?}"));
        has(
            &said,
            &["Button: Back, off", "Button: Up", "Button: New tab"],
        );
        has(
            &said,
            &["Button: Close", "Button: Main menu", "TextInput: Filter"],
        );
    }
    window.app.set_view(|prefs| prefs.mode = ViewMode::Tree);
    has(&window.look("Tree"), &["Button: Expand, inside"]);
    window.app.set_view(|prefs| {
        prefs.mode = ViewMode::Details;
        prefs.group = GroupBy::Type;
    });
    has(
        &window.look("Details"),
        &["Button: Name, Sorted, ascending", "Button: Size"],
    );
    window.app.ws.tab_mut().query.text = "s".into();
    window.app.ws.tab_mut().visible_dirty = true;
    let said = window.look("filter");
    has(&said, &["Button: Name, Sorted, best match first"]);
    has(
        &said,
        &["Button: Clear the filter", "Button: Folders, Expanded"],
    );

    // (nothing sorts by the folder that a file is in)
    window.app.run(&ctx, CommandId::ToggleExpand);
    has(&window.look("subfolders"), &["ColumnHeader: Folder"]);
    window.app.set_view(|prefs| {
        prefs.mode = ViewMode::Grid;
        prefs.free_placement = true;
    });
    let said = window.look("free placement");
    has(&said, &["Button: Name, Sorted, best match first"]);
    window.app.set_view(|prefs| {
        prefs.mode = ViewMode::Details;
        prefs.free_placement = false;
    });
    window.app.run(&ctx, CommandId::ToggleExpand);
    wait_for_files(&mut window.app, 9);

    window.width = 600.;
    let said = window.look("narrow");
    has(&said, &["Button: More folders"]);
    // (in the sidebar, and in the path, where it is only an icon now)
    has(&said, &["Button: Home, not pressed", "Button: Home"]);
    window.width = 1300.;

    let tab = window.app.ws.tab().id;
    egui::Popup::open_id(&ctx, view_options(tab));
    let said = window.look("view options");
    has(
        &said,
        &[
            "CheckBox: Show hidden files, not ticked",
            "Slider: Icon size",
        ],
    );
    has(
        &said,
        &[
            "RadioButton: Name, pressed",
            "RadioButton: Size, not pressed",
            "RadioButton: Manual, Clear the filters and turn off Expand to arrange items., not pressed, off",
            "Button: Reset, Forget the saved view for this folder",
        ],
    );
    egui::Popup::open_id(&ctx, types(tab));
    let said = window.look("types");
    has(&said, &["TextInput: Filter types"]);
    let is_type = |said: &String| said.contains(".md") && said.ends_with(", ticked");
    assert!(said.iter().any(is_type), "no types: {said:#?}");
    egui::Popup::close_all(&ctx);

    window.app.cfg.show_inspector = true;
    for (name, inside) in [
        ("notes.md", "Button: Formatted Markdown, pressed"),
        ("plain.txt", "Document: Text"),
        ("picture.png", "Image: Preview"),
        ("songs.m3u", "TextInput: Search entries"),
        ("song.mid", "Button: \u{e5de}  Open externally"),
        ("program.bin", "Button: \u{e5de}  Open"),
        ("cube.obj", "CheckBox: Wireframe, not ticked"),
        ("inside", "Button: more.txt"),
    ] {
        let path = dir.join(name);
        let tab = window.app.ws.tab_mut();
        tab.cursor = Some(path.clone());
        tab.selection = [path].into();
        window.wait_for(inside);
    }
    let path = dir.join("scan.pdf");
    let tab = window.app.ws.tab_mut();
    tab.cursor = Some(path.clone());
    tab.selection = [path].into();
    // (below it is why there is nothing to read)
    window.wait_for_text("PDF · text from the first");
    let page = Address::parse("https://example.test/page").unwrap();
    window.app.inspector.web.open(page);
    has(
        &window.look("a web address"),
        &["CheckBox: Never ask again, not ticked", "Button: Connect"],
    );
    for (answer, button) in [
        (Ok(Fetched::Page), "Button: Open in browser"),
        (Err("It did not answer".to_owned()), "Button: Try again"),
    ] {
        window.app.inspector.web.item.as_mut().unwrap().step = web_media::Step::Ready(answer);
        has(&window.look("no media"), &[button]);
    }
    window.app.inspector.web.close();
    window.app.cfg.show_inspector = false;
    window.app.ws.tab_mut().query.show_folders = false;
    // (one that fails is shown until it is dismissed)
    window.app.ops.submit(crate::fs::ops::OpRequest::Copy {
        sources: vec![dir.join("missing")],
        dest_dir: dir.join("inside"),
    });
    let said = window.look("a file operation");
    has(
        &said,
        &[
            "Button: Hide folders, pressed",
            "Button: Hide files, not pressed",
        ],
    );
    let cards = ["Button: Cancel, Cop", "Button: Dismiss, Cop"];
    let is_card = |said: &String| cards.iter().any(|card| said.starts_with(card));
    assert!(said.iter().any(is_card), "no card: {said:#?}");
    window.app.ws.tab_mut().query.show_folders = true;

    window.app.run(&ctx, CommandId::NewTab);
    wait_for_files(&mut window.app, 9);
    has(&window.look("tabs"), &["Button: Close tab, folder"]);
    let path = dir.display().to_string();
    window.app.ws.tab_mut().location_edit = Some((path, true));
    has(&window.look("path"), &["TextInput: Path"]);
    window.app.ws.tab_mut().location_edit = None;
    for (command, inside) in [
        (CommandId::CommandPalette, "TextInput: Run a command"),
        // (the files that it is for aren't selected)
        (
            CommandId::CommandPalette,
            "ListBoxOption: Convert / Compress…, Select regular audio or video files, off",
        ),
        (CommandId::GoTo, "Button: Parent folder"),
        (
            CommandId::SearchTabs,
            "ListBoxOption: folder, Panel 1, ~/one/two with a long name/three with a long name/folder, selected",
        ),
        (
            CommandId::NewFromTemplate,
            "ListBoxOption: Empty File, selected",
        ),
        (CommandId::NewFolder, "TextInput: Name"),
        (CommandId::Compress, "ComboBox: Format"),
        (CommandId::Rename, "TextInput: New name"),
        (
            CommandId::About,
            "Button: Ask or report a problem, https://github.com/workspace-desktop/filespace/discussions",
        ),
        (
            CommandId::About,
            "Button: Copy Details, The version and your system, for a report about a problem",
        ),
        (
            CommandId::KeyboardShortcuts,
            "Button: Home Folder, Alt+Home, Go to your home folder",
        ),
    ] {
        let path = dir.join("notes.md");
        let tab = window.app.ws.tab_mut();
        tab.cursor = Some(path.clone());
        tab.selection = [path].into();
        window.app.run(&ctx, command);
        has(&window.look(command.label()), &[inside]);
        window.app.popup = None;
    }
    window.app.ws.tab_mut().rename = None;
    window.app.run(&ctx, CommandId::NewFolder);
    window.frame();
    window.frame_with(vec![Event::Text("inside".into())]);
    window.look("a folder that is there already");
    window.app.popup = None;
    window.app.run(&ctx, CommandId::DeletePermanently);
    has(&window.look("Delete"), &["Button: Delete Permanently"]);
    window.app.popup = None;
    let script = dir.join("inside/script.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    window.app.cfg.ask_scripts = true;
    window.app.open_file(&script, true);
    window.app.next_prompt();
    let Some(Popup::Dialog(Dialog::Run { terminal, .. })) = &mut window.app.popup else {
        panic!("no question");
    };
    // (also where there is no terminal)
    *terminal = Some(false);
    has(&window.look("Run or Open?"), &["Button: Run"]);
    window.app.popup = None;
    fs::write(dir.join("inside/notes.md"), "").unwrap();
    let copy = window.app.ops.submit(crate::fs::ops::OpRequest::Copy {
        sources: vec![dir.join("notes.md")],
        dest_dir: dir.join("inside"),
    });
    window.wait_for("CheckBox: Apply to all remaining conflicts, not ticked");
    window.app.ops.cancel(copy);

    let files = ["notes.md", "plain.txt"].map(|name| dir.join(name));
    window.app.ws.tab_mut().selection = files.into_iter().collect();
    window.app.run(&ctx, CommandId::BatchRename);
    let Some(Popup::BatchRename(batch)) = &mut window.app.popup else {
        panic!("no batch rename");
    };
    let text = String::new;
    batch.steps = vec![
        Step::Replace {
            find: text(),
            replace: text(),
            case_sensitive: false,
        },
        Step::Remove { first: 0, last: 0 },
        Step::Insert {
            text: text(),
            at: InsertAt::Position(2),
        },
        Step::Number {
            start: 1,
            step: 1,
            pad: 2,
            at: InsertAt::Start,
            template: text(),
        },
        Step::Date {
            source: DateSource::Today,
            format: text(),
            at: InsertAt::End,
            template: text(),
        },
        Step::Case(CaseMode::Upper),
        Step::Trim { collapse: true },
    ];
    batch.manual[0] = Some("a/b".into());
    let said = window.look("Batch Rename");
    has(
        &said,
        &[
            "Button: Undo, off",
            "Button: Add step: Find & Replace",
            "TextInput: Find, step 1",
            "Button: Case sensitive, step 1, not pressed",
            "Button: Move step 1 down",
            "TextInput: New name for plain.txt",
        ],
    );
    has(
        &said,
        &[
            "SpinButton: First characters to remove, step 2",
            "SpinButton: Position, step 3",
            "ComboBox: Which date, step 5",
            "Button: Discard the new name for notes.md",
        ],
    );
    let is_wrong = |said: &String| said.starts_with("TextInput: New name for notes.md, ");
    assert!(said.iter().any(is_wrong), "nothing says why: {said:#?}");
    let Some(Popup::BatchRename(batch)) = &mut window.app.popup else {
        panic!("no batch rename");
    };
    let insert = batch.steps[2].clone();
    batch.steps = vec![insert.clone(), insert];
    let mut said = window.look("two steps of the same kind");
    for step in ["step 1", "step 2"] {
        for field in [
            "TextInput: Text to insert",
            "SpinButton: Position",
            "ComboBox: Where",
        ] {
            has(&said, &[&format!("{field}, {step}")]);
        }
    }
    said.retain(|said| said.contains("step "));
    said.sort();
    let count = said.len();
    said.dedup();
    assert!(said.len() == count && count > 6, "{said:#?}");
    // (a single step needs no number)
    let Some(Popup::BatchRename(batch)) = &mut window.app.popup else {
        panic!("no batch rename");
    };
    batch.steps.truncate(1);
    has(&window.look("Batch Rename"), &["TextInput: Text to insert"]);
    // (the same name in two folders)
    let folders = [dir.clone(), dir.join("inside")];
    let files = folders.each_ref().map(|folder| folder.join("notes.md"));
    let mut batch = BatchRenameState::new(files.to_vec()).unwrap();
    batch.manual = vec![Some("new.md".into()); 2];
    window.app.popup = Some(Popup::BatchRename(batch));
    let said = window.look("two files with the same name");
    for folder in &folders {
        let file = format!("notes.md in {}", crate::ui::goto::display_path(folder));
        has(
            &said,
            &[
                &format!("TextInput: New name for {file}"),
                &format!("Button: Discard the new name for {file}"),
            ],
        );
    }
    let convert = crate::ui::convert::Dialog::of_video(
        dir.join("video.mp4"),
        window.app.cfg.media_convert,
        ctx.clone(),
    );
    window.app.popup = Some(Popup::Convert(convert));
    has(
        &window.look("Convert"),
        &[
            "Slider: Quality",
            "RadioButton: Replace the original, not pressed",
            "Button: Remove, Audio, not pressed",
            // (the video isn't that large)
            "Button: 1080p, Resolution, not pressed, off",
        ],
    );
    window.app.popup = None;

    window.app.run(&ctx, CommandId::Properties);
    window.wait_for("CheckBox: Owner: Read, ticked");
    window.app.popup = None;
    window.app.run(&ctx, CommandId::Options);
    let mut said = vec![];
    for category in crate::ui::options::Category::ALL {
        let Some(Popup::Options(options)) = &mut window.app.popup else {
            panic!("no options");
        };
        options.category = category;
        said.extend(window.look(category.label()));
    }
    has(
        &said,
        &[
            "CheckBox: Folders first, ticked",
            "ComboBox: Dark color scheme",
        ],
    );
    has(
        &said,
        &["Slider: Inspector size", "SpinButton: Inspector size"],
    );
    has(
        &said,
        &[
            "TextInput: Terminal command",
            "Button: Add a key binding, New Tab",
        ],
    );

    window
}
