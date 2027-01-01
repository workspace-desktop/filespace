use super::*;
use crate::model::{GroupBy, ViewMode};
use crate::workspace::TabId;
use egui::accesskit::{Action as Does, Node, Role, Toggled, TreeUpdate};
use egui::{Id, Rect, pos2, vec2};
use std::{fs, process::Command};

struct Window {
    ctx: egui::Context,
    app: FilespaceApp,
    width: f32,
    time: f64,
    nameless: Vec<String>,
}

impl Window {
    fn frame(&mut self) -> TreeUpdate {
        self.time += 1.;
        let input = egui::RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(self.width, 900.))),
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let draw = |ui: &mut egui::Ui| eframe::App::ui(&mut self.app, ui, &mut frame);
        let mut output = self.ctx.run_ui(input, draw);
        output.textures_delta.clear();
        output.platform_output.accesskit_update.unwrap()
    }

    /// Notes what can be clicked, changed or typed into, and has no name that a screen reader could say, or one with the
    /// keys in it. Returns the others: "role: name, description", with "pressed" or "not pressed" for buttons that stay
    /// pressed, "ticked" or "not ticked" for check boxes, and "off" for what is switched off.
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
            // (what is switched off doesn't do anything)
            let does = |action| node.supports_action(action);
            let is_heading = node.role() == Role::ColumnHeader;
            assert!(!is_heading || !does(Does::Click), "{place}: {node:?}");
            let is_used =
                node.is_disabled() || does(Does::Click) || does(Does::SetValue) || is_heading;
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
    if node.is_disabled() {
        said += ", off";
    }
    said
}

/// Screen readers don't get to know the tooltips, and most buttons are only an icon.
#[test]
fn everything_has_a_name() {
    const PROFILE: &str = "FILESPACE_TEST_NAMES";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::name_tests::everything_has_a_name"])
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
        return;
    };
    let dir = profile.join("one/two with a long name/three with a long name/folder");
    fs::create_dir_all(dir.join("inside")).unwrap();
    fs::write(dir.join("inside/more.txt"), "x").unwrap();
    fs::write(dir.join("notes.md"), "# x\n").unwrap();
    fs::write(dir.join("plain.txt"), "x\n").unwrap();
    // (there is a field to search in it from twelve on)
    let songs = (1..=12).map(|song| format!("{song}.mp3\n"));
    fs::write(dir.join("songs.m3u"), songs.collect::<String>()).unwrap();
    let picture = dir.join("picture.png");
    image::RgbaImage::new(8, 8).save(picture).unwrap();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    crate::ui::install_fonts(&ctx);
    // (the names don't come from the tooltips alone)
    app.cfg.show_tooltips = false;
    app.apply_config(&ctx);
    // (and the desktop decides which buttons a window has)
    app.theme.window_buttons_right = vec!["close".into()];
    app.mounts_refreshed = Some(Instant::now() + Duration::from_secs(3600));
    let wait_for_files = |app: &mut FilespaceApp| {
        let start = Instant::now();
        while app.ws.tab().listing.entries.len() != 5 {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            app.process_events();
        }
    };
    wait_for_files(&mut app);
    let mut window = Window {
        ctx: ctx.clone(),
        app,
        width: 1300.,
        time: 0.,
        nameless: vec![],
    };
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
    wait_for_files(&mut window.app);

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
        ("inside", "Button: more.txt"),
    ] {
        let path = dir.join(name);
        let tab = window.app.ws.tab_mut();
        tab.cursor = Some(path.clone());
        tab.selection = [path].into();
        window.wait_for(inside);
    }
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
    wait_for_files(&mut window.app);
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
            "Button: Convert / Compress…, Select regular audio or video files, not pressed, off",
        ),
        (CommandId::GoTo, "Button: Parent folder"),
        (
            CommandId::SearchTabs,
            "Button: folder, Panel 1, ~/one/two with a long name/three with a long name/folder, pressed",
        ),
        (CommandId::NewFromTemplate, "Button: Empty File, pressed"),
        (CommandId::NewFolder, "TextInput: Name"),
        (CommandId::Compress, "ComboBox: Format"),
        (CommandId::Rename, "TextInput: New name"),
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

    let nameless = window.nameless;
    assert!(nameless.is_empty(), "without a name: {nameless:#?}");
}
