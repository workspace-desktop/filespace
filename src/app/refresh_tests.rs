use super::*;
use std::os::unix::ffi::OsStrExt;
use std::{fs, process::Command};

fn until(app: &mut FilespaceApp, ready: impl Fn(&FilespaceApp) -> bool) {
    let start = Instant::now();
    loop {
        app.process_events();
        app.recompute_visible();
        app.update_watches();
        if ready(app) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "directory worker timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The keys of `events` go up again after they were pressed. A key that stays down only repeats when
/// it is pressed the next time, and most keys do nothing then.
fn released(mut events: Vec<egui::Event>) -> Vec<egui::Event> {
    for i in 0..events.len() {
        let mut release = events[i].clone();
        if let egui::Event::Key { pressed, .. } = &mut release {
            *pressed = false;
            events.push(release);
        }
    }
    events
}

#[test]
fn typing_while_a_free_placement_folder_shrinks() {
    const PROFILE: &str = "FILESPACE_TEST_FREE_TYPING";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::typing_while_a_free_placement_folder_shrinks",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let dir = profile.join("listing");
    fs::create_dir_all(&dir).unwrap();
    for name in ["other.txt", "keep.txt"] {
        fs::write(dir.join(name), "x").unwrap();
    }
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    let prefs = &mut app.ws.tab_mut().prefs;
    prefs.mode = crate::model::ViewMode::Grid;
    prefs.free_placement = true;
    app.ws.tab_mut().visible_dirty = true;
    until(&mut app, |a| a.ws.tab().visible.order.len() == 2);
    assert!(app.ws.tab().free_active());

    // another program deletes files, and the text arrives together with the new listing
    for left in [1, 0] {
        let gone = if left == 1 { "other.txt" } else { "keep.txt" };
        fs::remove_file(dir.join(gone)).unwrap();
        let id = app.ws.tab().id;
        app.refresh_tab(id);
        let start = Instant::now();
        while app.ws.tab().listing.entries.len() != left {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            app.process_events();
        }
        assert_eq!(app.ws.tab().visible.order.len(), left + 1, "not yet drawn");
        let input = egui::RawInput {
            events: vec![egui::Event::Text("k".into())],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.handle_keys(ui.ctx()));
        output.textures_delta.clear();
        assert_eq!(app.ws.tab().visible.order.len(), left);
        if left == 1 {
            assert_eq!(app.ws.tab().cursor, Some(dir.join("keep.txt")));
        }
    }
}

/// `filespace --select FILE…`: each file is selected in the folder that it is in.
#[test]
fn files_are_selected_at_the_start() {
    const PROFILE: &str = "FILESPACE_TEST_SELECT_AT_START";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::files_are_selected_at_the_start",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let names = [&b"one"[..], b"two", b"\xff"].map(std::ffi::OsStr::from_bytes);
    let [one, two, three] = names.map(|name| profile.join(name));
    for dir in [&one, &two, &three] {
        fs::create_dir(dir).unwrap();
        for name in ["a", "b", "c", ".hidden"] {
            fs::write(dir.join(name), "x").unwrap();
        }
    }
    let files = [
        one.join("c"),
        two.join(".hidden"),
        two.join("b"),
        one.join("b"),
        one.join("gone"),
        // (these aren't folders)
        two.join("a/b"),
        profile.join("gone/b"),
        profile.join("gone/c"),
        profile.join("gone/../one/a"),
        three.join("a"),
        profile.join("gone/.."),
    ];
    let args = [
        &["--select".into()],
        &files.clone().map(PathBuf::into_os_string)[..],
    ];
    let start = crate::launch_args::Start::new(args.concat().into_iter());
    assert_eq!(start.folder.as_ref(), Some(&one));
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), start.folder, false);
    app.select_at_start(start.select);
    until(&mut app, |a| {
        a.ws.all_tabs().all(|t| t.pending_select.is_empty())
    });
    let tabs: Vec<_> = app.ws.all_tabs().collect();
    assert_eq!(tabs.len(), 3);
    assert_eq!(app.ws.tab().location, one, "the folder of the first one");
    for (tab, dir, selected) in [
        (tabs[0], &one, &[0, 3][..]),
        (tabs[1], &two, &[2, 1]),
        (tabs[2], &three, &[9]),
    ] {
        assert_eq!(&tab.location, dir);
        let selected: Vec<_> = selected.iter().map(|n| files[*n].clone()).collect();
        // (it is on one that is shown)
        assert_eq!(tab.cursor.as_ref(), Some(&selected[0]));
        assert_eq!(tab.selection, selected.into_iter().collect());
        assert!(tab.scroll_to_cursor && tab.reveal);
    }
    let said: Vec<_> = app.toasts.iter().map(|t| t.text.clone()).collect();
    assert_eq!(said.len(), 3, "{said:?}");
    for (said, folder, why) in [
        (&said[0], "gone/..", "it isn't there, or doesn't respond"),
        (&said[1], "two/a", "it is not a folder"),
        (&said[2], "gone", ""),
    ] {
        let error = format!("Cannot open {}: {why}", profile.join(folder).display());
        assert!(said.starts_with(&error), "{said}");
    }
    // (nobody visited these)
    assert!(app.user.recents.is_empty());

    // a slow folder doesn't change what the user has selected meanwhile, there or in another folder
    let ask_for = |app: &mut FilespaceApp, file: &Path| {
        app.select_at_start(vec![file.into()]);
        let panel = app.ws.focused_panel_mut();
        panel.active = panel.tabs.len() - 1;
        let tab = app.ws.tab_mut();
        assert!(tab.reveal && tab.pending_select == [file]);
        tab.id
    };
    let other = profile.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("a"), "x").unwrap();
    fs::write(other.join("b"), "x").unwrap();
    let id = ask_for(&mut app, &other.join("a"));
    app.ws.tab_mut().selection = [other.join("b")].into();
    until(&mut app, |a| a.ws.tab().pending_select.is_empty());
    assert_eq!(app.ws.tab().selection, [other.join("b")].into());
    assert!(!app.ws.tab().reveal);
    app.navigate(Some(id), one.clone(), Destination::CurrentTab);
    let id = ask_for(&mut app, &other.join("a"));
    app.ws.tab_mut().pending_rename = true;
    app.navigate(Some(id), one.clone(), Destination::CurrentTab);
    let tab = app.ws.tab();
    assert!(tab.pending_select.is_empty() && !tab.pending_rename && !tab.reveal);

    // it stays in view until the user does something, whatever changes its place, such as sizes that arrive later
    crate::ui::install_fonts(&ctx);
    app.cfg.show_inspector = false;
    let mut time = 0.;
    // whether it is on the screen after these events, and as long as the order still changes for so many frames
    let mut frames = |app: &mut FilespaceApp, count, height, mut events| {
        let (mut last_gen, mut same, mut is_there) = (0, 0, false);
        while same < count {
            time += 0.02;
            let size = egui::vec2(900., height);
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: released(std::mem::take(&mut events)),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let mut output = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            output.textures_delta.clear();
            let tab = app.ws.tab();
            let row = egui::Id::new(("row", tab.id, &tab.location.join("n199")));
            let row = ctx.read_response(row);
            is_there = row.is_some_and(|r| r.interact_rect.contains(r.rect.center()));
            same = if tab.visible_gen == last_gen || count == 1 {
                same + 1
            } else {
                0
            };
            last_gen = tab.visible_gen;
        }
        is_there
    };
    let sort = |app: &mut FilespaceApp, key, ascending| {
        let tab = app.ws.tab_mut();
        tab.prefs.sort = crate::model::SortSpec { key, ascending };
        tab.visible_dirty = true;
    };
    let place = |app: &FilespaceApp| {
        let tab = app.ws.tab();
        let is_it = |i: &usize| tab.listing.entries[*i].name == "n199";
        tab.visible.order.iter().position(is_it).unwrap()
    };
    let key = |key, modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let (mut id, mut dir) = (id, other);
    for view in [
        ViewMode::Details,
        ViewMode::List,
        ViewMode::Grid,
        ViewMode::Tree,
        ViewMode::Columns,
    ] {
        dir = profile.join(format!("{view:?}"));
        for n in 0..200 {
            fs::create_dir_all(dir.join(format!("n{n:03}"))).unwrap();
        }
        let last = dir.join("n199");
        id = ask_for(&mut app, &last);
        app.set_view(|prefs| prefs.mode = view);
        sort(&mut app, SortKey::Name, true);
        // (what is pressed before the folder is read doesn't change what is to be shown)
        frames(
            &mut app,
            1,
            600.,
            vec![key(egui::Key::F24, Default::default())],
        );
        until(&mut app, |a| a.ws.tab().pending_select.is_empty());
        assert_eq!(place(&app), 199);
        // (the order changes when the list has just begun to scroll to it)
        frames(&mut app, 1, 600., vec![]);
        sort(&mut app, SortKey::Name, false);
        assert!(frames(&mut app, 30, 600., vec![]), "{view:?}, first");
        sort(&mut app, SortKey::Size, true);
        app.dirs.request_stats(&last);
        until(&mut app, |a| place(a) < 100);
        assert!(frames(&mut app, 30, 600., vec![]), "{view:?}, size");
        sort(&mut app, SortKey::Name, true);
        assert!(frames(&mut app, 30, 600., vec![]), "{view:?}, last");
        assert!(frames(&mut app, 30, 330., vec![]), "{view:?}, window");
        assert!(app.ws.tab().reveal);
        // (Invert Selection: a shortcut is gone before anything is drawn)
        let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        let invert = key(egui::Key::I, ctrl);
        frames(&mut app, 1, 330., vec![invert]);
        assert_eq!(app.ws.tab().selection.len(), 199);
        assert!(!app.ws.tab().reveal);
        sort(&mut app, SortKey::Name, false);
        assert!(!frames(&mut app, 30, 330., vec![]), "{view:?}, user");
    }

    // what the user makes is selected as ever
    app.ws.tab_mut().reveal = true;
    let path = dir.join("new");
    let selection = [path.clone()].into();
    let job = app.ops.submit(OpRequest::CreateDir { path });
    app.result_tabs.insert(job, (id, false));
    until(&mut app, |a| a.ws.tab().selection == selection);

    // any of these is for one of the panels
    let tab = Tab::new(dir, Default::default());
    app.ws.split(app.ws.focused, tab, Axis::Horizontal, false);
    let pos = egui::pos2(450., 200.);
    let wheel = egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: egui::vec2(0., -1.),
        phase: egui::TouchPhase::Move,
        modifiers: Default::default(),
    };
    let button = egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Default::default(),
    };
    for (event, stays) in [
        (egui::Event::PointerMoved(pos), true),
        (wheel, false),
        (button, false),
        (key(egui::Key::F24, Default::default()), false),
    ] {
        for panel in &mut app.ws.panels {
            panel.tab_mut().reveal = true;
        }
        frames(&mut app, 1, 330., vec![event.clone()]);
        for panel in &app.ws.panels {
            assert_eq!(panel.tab().reveal, stays, "{event:?}");
        }
    }
}

/// Themes of the Workspace desktop in the whole window.
#[test]
fn borders_are_where_a_theme_has_them() {
    const PROFILE: &str = "FILESPACE_TEST_THEME_BORDERS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::borders_are_where_a_theme_has_them",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(profile), false);
    let size = egui::vec2(1100.0, 650.0);
    let mut time = 0.0;
    let mut draw = |app: &mut FilespaceApp| {
        time += 1.0;
        let input = egui::RawInput {
            time: Some(time),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.draw(ui));
        output.textures_delta.clear();
        type Found = (Vec<egui::epaint::RectShape>, Vec<egui::epaint::PathShape>);
        fn collect(shape: egui::Shape, found: &mut Found) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.into_iter().for_each(|s| collect(s, found)),
                egui::Shape::Rect(rect) => found.0.push(rect),
                egui::Shape::Path(line) => found.1.push(line),
                _ => {}
            }
        }
        let mut found = Found::default();
        for shape in output.shapes {
            collect(shape.shape, &mut found);
        }
        found
    };

    // The filter shows the keyboard like the fields that egui draws. A button with the pointer on
    // it has the border that shows it elsewhere.
    let css = "
        .settings-card button:hover { border: 1px solid #ff0000; }
        entry { border: 1px solid #00ff00; }";
    app.desktop.accent = [255, 0, 0];
    for glass in [false, true] {
        app.desktop.shell_theme = glass.then(|| crate::shell_theme::ShellTheme::parse(css));
        app.theme = crate::ui::theme::apply(&ctx, &app.cfg, &app.desktop);
        let accent = app.theme.accent;
        let shown = match glass {
            false => egui::Stroke::new(1.0, accent),
            true => egui::Stroke::new(2.0, accent.gamma_multiply(0.65)),
        };
        for focused in [false, true] {
            let filter = egui::Id::new(("filter", app.ws.tab().id));
            ctx.memory_mut(|m| match focused {
                true => m.request_focus(filter),
                false => m.surrender_focus(filter),
            });
            let mut found = draw(&mut app).0;
            found.retain(|r| r.rect.height() == 28.0);
            let has_it = found.iter().any(|r| r.stroke == shown);
            assert_eq!(has_it, focused, "{glass} {found:?}");
        }
    }

    // That of the sidebar goes around all of it below the header, next to egui's line between the
    // panels. The keys in the palette have the color of the sidebar, but not its border.
    app.run(&ctx, CommandId::CommandPalette);
    for _ in 0..3 {
        draw(&mut app); // it finds its size and fades in
    }
    let top = crate::ui::chrome::HEADER_H;
    let sidebar = egui::Rect::from_min_max(
        egui::pos2(0.0, top),
        egui::pos2(app.cfg.sidebar_width - 1.0, size.y),
    );
    for border in [
        "border: 2px solid #0000ff",
        "border-right: 3px solid #0000ff",
    ] {
        let css = format!(".settings-sidebar {{ {border}; }}");
        app.desktop.shell_theme = Some(crate::shell_theme::ShellTheme::parse(&css));
        app.theme = crate::ui::theme::apply(&ctx, &app.cfg, &app.desktop);
        let (rects, lines) = draw(&mut app);
        let key = egui::Stroke::new(1.0, app.theme.separator);
        assert!(
            rects
                .iter()
                .any(|r| r.stroke == key && r.corner_radius == 3.into())
        );
        let around = egui::Stroke::new(2.0, egui::Color32::BLUE);
        let around = rects.iter().filter(|r| r.stroke == around);
        let around: Vec<_> = around.map(|r| r.rect).collect();
        // (such a line can fade, unlike those of icons)
        let fades = |line: &&egui::epaint::PathShape| {
            matches!(line.stroke.color, egui::epaint::ColorMode::UV(_))
        };
        let lines = lines.iter().filter(fades).filter(|l| l.stroke.width == 3.0);
        let lines: Vec<_> = lines.map(|line| line.visual_bounding_rect()).collect();
        if border.starts_with("border:") {
            assert_eq!((&around[..], &lines[..]), (&[sidebar][..], &[][..]));
        } else {
            assert_eq!((around.len(), lines.len()), (0, 1), "{around:?} {lines:?}");
            assert_eq!(lines[0].right(), sidebar.right());
        }
    }
}

#[test]
fn watched_and_owned_changes_preserve_open_views() {
    // The controller normally reads the desktop profile. Isolate that initialization
    // in a child test process, without mutating the parallel test runner's environment.
    const PROFILE: &str = "FILESPACE_TEST_OPEN_VIEWS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::watched_and_owned_changes_preserve_open_views",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let tmp = tempfile::tempdir_in(profile).unwrap();
    let dir = tmp.path().join("listing");
    let sub = dir.join("child");
    let keep = dir.join("keep.txt");
    fs::create_dir_all(&sub).unwrap();
    fs::write(&keep, "old").unwrap();
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    app.egui_fonts = true; // exercise egui's arrival tracking without a window
    let first = app.ws.tab().id;
    let prefs = app.ws.tab().prefs.clone();
    let hidden = Tab::new(dir.clone(), prefs.clone());
    let background = hidden.id;
    app.ws.focused_panel_mut().tabs.push(hidden);
    let mut tree = Tab::new(dir.clone(), prefs);
    tree.prefs.mode = ViewMode::Tree;
    tree.tree_expanded.insert(sub.clone());
    let second = tree.id;
    app.ws.split(
        app.ws.focused,
        tree,
        crate::workspace::Axis::Horizontal,
        false,
    );
    app.load_tab(second);
    app.load_tab(background);
    until(&mut app, |a| {
        a.ws.all_tabs().all(|t| t.listing.state == ScanState::Done)
            && a.ws.all_tabs().any(|t| t.tree_children.contains_key(&sub))
    });
    let tree = app.tab_mut(second).unwrap();
    tree.cursor = Some(keep.clone());
    tree.anchor = tree.cursor.clone();
    tree.selection.insert(keep.clone());
    tree.rename = Some(crate::workspace::InlineRename {
        path: keep.clone(),
        text: "unfinished".into(),
        just_started: true,
    });
    tree.scroll_to_cursor = false;
    crate::ui::install_fonts(&ctx);
    let frame = |app: &mut FilespaceApp| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 650.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.draw(ui));
        output.textures_delta.clear();
        output.shapes
    };
    drop(frame(&mut app));
    drop(frame(&mut app));
    let editor = egui::Id::new(("inline_rename", second));
    assert!(ctx.memory(|m| m.has_focus(editor)));
    let tree = app.tab_mut(second).unwrap();
    let entries = tree.listing.entries.clone();
    app.refresh_tab(second);
    let tree = app.tab_mut(second).unwrap();
    assert_eq!(tree.listing.state, ScanState::Done);
    assert!(std::sync::Arc::ptr_eq(&tree.listing.entries, &entries));

    // Actual inotify events: a replacement at a known name, plus a new sibling.
    let temp = dir.join("save.tmp");
    fs::write(&temp, "replacement").unwrap();
    fs::rename(&temp, &keep).unwrap();
    let new = dir.join("external.txt");
    for i in 0..40 {
        fs::write(dir.join(format!("a{i}.txt")), "").unwrap();
    }
    fs::write(&new, "new").unwrap();
    until(&mut app, |a| {
        a.ws.all_tabs().all(|t| t.entry(&new).is_some())
    });
    for t in app.ws.all_tabs() {
        assert_eq!(
            t.new_files.sample(&new, Instant::now()).is_some(),
            t.id != background
        );
        assert!(t.new_files.sample(&keep, Instant::now()).is_none());
        assert!(t.new_files.sample(&temp, Instant::now()).is_none());
    }

    drop(frame(&mut app));
    drop(frame(&mut app));
    assert!(
        ctx.read_response(egui::Id::new(("row", second, &keep)))
            .is_none()
    );
    assert!(ctx.memory(|m| m.has_focus(editor)));
    assert_eq!(
        app.tab_mut(second).unwrap().rename.as_ref().unwrap().text,
        "unfinished"
    );

    // Descending in Columns leaves an independently watched ancestor on screen.
    let t = app.tab_mut(first).unwrap();
    t.prefs.mode = ViewMode::Columns;
    t.visible_dirty = true;
    app.recompute_visible();
    app.navigate(Some(first), sub.clone(), Destination::CurrentTab);
    until(&mut app, |a| {
        a.ws.all_tabs().all(|t| t.listing.state == ScanState::Done)
    });
    // The column of `dir` may still be loading, and what a first load finds is not new. A
    // refresh replaces that load, so both files below count as arrivals however late it is.
    app.refresh_tab(first);
    let in_root = dir.join("from-filespace.txt");
    app.execute(
        &ctx,
        Action::CreateFile {
            dir: dir.clone(),
            name: "from-filespace.txt".into(),
        },
    );
    let nested = sub.join("nested.txt");
    fs::write(&nested, "").unwrap();
    until(&mut app, |a| {
        !a.undo_stack.is_empty()
            && [first, second].iter().all(|id| {
                let t = a.ws.all_tabs().find(|t| t.id == *id).unwrap();
                [&in_root, &nested]
                    .iter()
                    .all(|p| t.new_files.sample(p, Instant::now()).is_some())
            })
    });
    let tree = app.tab_mut(second).unwrap();
    assert_eq!(tree.cursor.as_ref(), Some(&keep));
    assert_eq!(tree.anchor.as_ref(), Some(&keep));
    assert_eq!(tree.selection, [keep.clone()].into_iter().collect());
    assert_eq!(tree.rename.as_ref().unwrap().text, "unfinished");
    assert!(!tree.scroll_to_cursor);
    assert!(tree.tree_expanded.contains(&sub));

    app.run(&ctx, CommandId::ToggleHighlightNewFiles);
    app.recompute_visible();
    assert!(
        app.ws
            .all_tabs()
            .all(|t| t.new_files.sample(&in_root, Instant::now()).is_none())
    );
    fs::write(dir.join("off.txt"), "").unwrap();
    until(&mut app, |a| {
        a.ws.all_tabs()
            .find(|t| t.id == second)
            .unwrap()
            .entry(&dir.join("off.txt"))
            .is_some()
    });
    assert!(app.ws.all_tabs().all(|t| {
        t.new_files
            .sample(&dir.join("off.txt"), Instant::now())
            .is_none()
    }));

    let tree_panel = app
        .ws
        .panels
        .iter()
        .find(|p| p.tab().id == second)
        .unwrap()
        .id;
    app.ws.close_panel(tree_panel);
    app.cfg.highlight_new_files = true;
    app.cfg.animations = false; // one constant fill, independently identifiable in egui's paint output
    app.cfg.show_inspector = false;
    app.theme.accent = egui::Color32::GREEN;
    let tint = app.theme.accent.gamma_multiply(0.30);
    let shown = sub.join("visible.txt");
    fs::write(&shown, "").unwrap();
    app.refresh_tab(first);
    until(&mut app, |a| a.ws.tab().entry(&shown).is_some());
    for mode in [
        ViewMode::Details,
        ViewMode::List,
        ViewMode::Grid,
        ViewMode::Tree,
        ViewMode::Columns,
    ] {
        let tab = app.ws.tab_mut();
        tab.prefs.mode = mode;
        tab.visible_dirty = true;
        app.recompute_visible();
        let count = frame(&mut app)
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == tint))
            .count();
        assert_eq!(count, 1, "{mode:?} should tint exactly one item");
    }

    let selection = egui::Color32::from_rgb(35, 80, 115);
    app.theme.selection = selection;
    app.ws.tab_mut().selection.insert(shown);
    let shapes = frame(&mut app);
    assert!(
        shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == selection))
    );
    assert!(
        !shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == tint))
    );

    // A real watcher publication must feed the arrangement, visible generation and
    // sibling prefix index together, in both flowing and free icon layouts.
    let siblings = [
        "Zircon Observatory Spectral Survey - Nightfall",
        "Zircon Observatory Spectral Survey - Meridian",
        "Zircon Observatory Spectral Survey - Aurora",
        "Zircon Observatory Spectral Survey - Dawn",
    ]
    .map(|n| sub.join(format!("{n}.txt")));
    for file in &siblings[..2] {
        fs::write(file, "").unwrap();
    }
    until(&mut app, |a| {
        a.ws.tab().entry(&siblings[1]).is_some() && a.ws.tab().entry(&siblings[0]).is_some()
    });
    app.run(&ctx, CommandId::ViewGrid);
    app.run(&ctx, CommandId::SortManual);
    app.recompute_visible();
    app.reorder(first, vec![siblings[0].clone()], Some(siblings[1].clone()));
    app.cfg.shared_beginning_min_files = 3;
    app.recompute_visible();
    for (free, new) in [(false, &siblings[2]), (true, &siblings[3])] {
        if free {
            app.run(&ctx, CommandId::FreePlacement);
            app.recompute_visible();
            drop(frame(&mut app));
            let canvas = app.ws.tab().canvas.as_ref().unwrap().as_ref().clone();
            app.arrangements.set_canvas(&sub, canvas);
        }
        fs::write(new, "").unwrap();
        until(&mut app, |a| a.ws.tab().entry(new).is_some());
        let rank = app.arrangements.ranks(&sub);
        assert_eq!(
            rank.get(Path::new(new.file_name().unwrap())),
            Some(&(rank.len() - 1))
        );
        let tab = app.ws.tab();
        assert!(tab.new_files.sample(new, Instant::now()).is_some());
        if free {
            assert_eq!(
                tab.canvas.as_ref().unwrap().point(new),
                app.arrangements.canvas(&sub).unwrap().point(new)
            );
            assert!(tab.canvas.as_ref().unwrap().point(new).is_some());
        } else {
            assert_eq!(
                tab.listing.entries[*tab.visible.order.last().unwrap()].path,
                *new
            );
        }
        let generation = tab.visible_gen;
        let groups = ui::file_labels::ListingCache::for_tab(&ctx, app.ws.tab_mut(), &app.cfg);
        assert!(groups.prefix(app.ws.tab().entry(new).unwrap(), None) > 0);
        app.recompute_visible();
        assert_eq!(generation, app.ws.tab().visible_gen);
        let same = ui::file_labels::ListingCache::for_tab(&ctx, app.ws.tab_mut(), &app.cfg);
        assert!(Arc::ptr_eq(&groups, &same));
    }
}

/// Cut and Paste move files, so they must not run when the text field that the user has just
/// opened is meant, even if both keys arrive at once because the window was busy.
#[test]
fn clipboard_keys_are_for_the_files_only_while_these_have_the_keyboard() {
    const PROFILE: &str = "FILESPACE_TEST_CLIPBOARD_KEYS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::clipboard_keys_are_for_the_files_only_while_these_have_the_keyboard",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let (from, to) = (profile.join("from"), profile.join("to"));
    for dir in [&from, &to] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(from.join("cut"), "x").unwrap();
    fs::write(to.join("here"), "x").unwrap();
    let ctx = egui::Context::default();
    crate::ui::install_fonts(&ctx);
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(to.clone()), false);
    app.egui_fonts = true;
    until(&mut app, |a| a.ws.tab().visible.order.len() == 1);
    app.bindings = app.cfg.keymap.bindings();
    app.clipboard.set(vec![from.join("cut")], true);
    let key = |key, modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
    let paste = key(egui::Key::V, ctrl);
    let none = egui::Modifiers::NONE;
    let frame = |app: &mut FilespaceApp, events: Vec<egui::Event>| {
        let events = released(events);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 650.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            app.handle_keys(ui.ctx());
            app.draw(ui);
            app.execute_all(ui.ctx());
        });
        output.textures_delta.clear();
        app.recompute_visible();
    };
    frame(&mut app, vec![]);
    app.ws.tab_mut().cursor = Some(to.join("here"));

    for (popup, first) in [
        (false, key(egui::Key::L, ctrl)),
        (true, key(egui::Key::L, ctrl)),
        (false, key(egui::Key::F, ctrl)),
        (false, key(egui::Key::F, ctrl | egui::Modifiers::SHIFT)),
        (false, key(egui::Key::F2, none)),
        (false, key(egui::Key::P, ctrl | egui::Modifiers::SHIFT)),
        (false, egui::Event::Text("h".into())),
    ] {
        app.cfg.breadcrumb_popup = popup;
        for together in [true, false] {
            if together {
                frame(&mut app, vec![first.clone(), paste.clone()]);
            } else {
                frame(&mut app, vec![first.clone()]);
                frame(&mut app, vec![paste.clone()]);
            }
            let tab = app.ws.tab();
            assert!(
                app.popup.is_some()
                    || tab.location_edit.is_some()
                    || tab.rename.is_some()
                    || tab.focus_filter
                    || tab.open_types
                    || ctx.text_edit_focused(),
                "{first:?} opened nothing"
            );
            assert!(app.ops.jobs().is_empty(), "{first:?}, together: {together}");
            // back to the files
            app.popup = None;
            egui::Popup::close_all(&ctx);
            let tab = app.ws.tab_mut();
            (tab.location_edit, tab.rename) = (None, None);
            (tab.focus_filter, tab.open_types) = (false, false);
            tab.query.text.clear();
            tab.visible_dirty = true;
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            frame(&mut app, vec![]);
        }
    }
    // A key that did something with files doesn't copy text, too, and one for a text field does.
    let path = key(egui::Key::C, ctrl | egui::Modifiers::SHIFT);
    for typing in [false, true] {
        if typing {
            frame(&mut app, vec![key(egui::Key::F, ctrl)]);
            frame(&mut app, vec![]);
        }
        let input = egui::RawInput {
            events: vec![path.clone(), egui::Event::Copy],
            ..Default::default()
        };
        let mut text = false;
        let mut output = ctx.run_ui(input, |ui| {
            app.handle_keys(ui.ctx());
            text = ui.input(|i| i.events.contains(&egui::Event::Copy));
        });
        output.textures_delta.clear();
        assert_eq!((text, app.actions.is_empty()), (typing, typing));
        app.actions.clear();
    }
    if let Some(id) = ctx.memory(|m| m.focused()) {
        ctx.memory_mut(|m| m.surrender_focus(id));
    }
    // The text of a label that was clicked is copied instead of the file, until an arrow key goes
    // on with the files.
    let copy = released(vec![key(egui::Key::C, ctrl), egui::Event::Copy]);
    for arrow in [false, true] {
        let at = std::cell::Cell::new(egui::Pos2::ZERO);
        let run = |app: &mut FilespaceApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.handle_keys(ui.ctx());
                at.set(ui.label("words").rect.center());
                crate::ui::views::take_nav_keys(ui);
                app.execute_all(ui.ctx());
            });
            output.textures_delta.clear();
            let text = |c: &_| matches!(c, egui::OutputCommand::CopyText(t) if t == "words");
            output.platform_output.commands.iter().any(text)
        };
        run(&mut app, vec![]);
        for pressed in [true, false] {
            let click = egui::Event::PointerButton {
                pos: at.get(),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: none,
            };
            run(&mut app, vec![egui::Event::PointerMoved(at.get()), click]);
        }
        if arrow {
            run(&mut app, vec![key(egui::Key::ArrowDown, none)]);
        }
        assert_eq!(run(&mut app, copy.clone()), !arrow);
        assert_eq!(app.clipboard.peek().unwrap().cut, !arrow);
    }
    // Nothing runs behind a question about another operation.
    app.clipboard.set(vec![from.join("cut")], true);
    let mut asked = None;
    for events in [vec![], released(vec![paste.clone()])] {
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            app.handle_keys(ui.ctx());
            egui::Modal::new("question".into()).show(ui.ctx(), |ui| ui.label("Replace?"));
            app.execute_all(ui.ctx());
        });
        output.textures_delta.clear();
        asked = Some(app.ops.jobs().len());
    }
    assert_eq!(asked, Some(0));
    frame(&mut app, vec![]);
    frame(&mut app, vec![paste]);
    until(&mut app, |a| a.ws.tab().entry(&to.join("cut")).is_some());
    assert!(!from.join("cut").exists());
}

#[test]
fn keys_are_for_the_dialog_in_front() {
    const PROFILE: &str = "FILESPACE_TEST_DIALOG_KEYS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::keys_are_for_the_dialog_in_front",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let dir = profile.join("listing");
    fs::create_dir(&dir).unwrap();
    let files: [_; 9] = std::array::from_fn(|i| dir.join(format!("{}.txt", i + 1)));
    for path in &files {
        fs::write(path, "x").unwrap();
    }
    let [first, second, .., last] = files;
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir), false);
    until(&mut app, |a| a.ws.tab().visible.order.len() == 9);
    app.egui_fonts = true;
    crate::ui::install_fonts(&ctx);
    app.bindings = app.cfg.keymap.bindings();
    let tab = app.ws.tab_mut();
    tab.selection.insert(first.clone());
    tab.cursor = Some(first.clone());

    let window = |height| egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, height));
    let screen = std::cell::Cell::new(window(900.0));
    // egui can draw a frame twice, and only the first time has the keys.
    let passes = std::cell::Cell::new(1);
    // (is it this window that has the keyboard?)
    let focused = std::cell::Cell::new(true);
    let keys = |app: &mut FilespaceApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(screen.get()),
            focused: focused.get(),
            events: released(events),
            ..Default::default()
        };
        // (a key can wait for the next pass, which these frames don't have; see `press_tests`)
        crate::ui::presses::together(&ctx, true);
        ctx.options_mut(|o| o.max_passes = std::num::NonZero::new(passes.get()).unwrap());
        let mut output = ctx.run_ui(input, |ui| {
            app.handle_keys(ui.ctx());
            app.draw(ui);
            ui.ctx().request_discard("test");
        });
        assert_eq!(output.platform_output.num_completed_passes, passes.get());
        output.textures_delta.clear();
        std::mem::take(&mut app.actions)
    };
    let frame =
        |app: &mut FilespaceApp, event: Option<egui::Event>| keys(app, event.into_iter().collect());
    let press = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Default::default(),
    };
    let message = || Some(Popup::Dialog(Dialog::About { copied: false }));
    let open = |app: &mut FilespaceApp| {
        app.popup = message();
        frame(app, None);
        assert!(frame(app, None).is_empty());
    };
    let close = |app: &mut FilespaceApp| {
        assert!(frame(app, Some(press(Key::Escape))).is_empty());
        assert!(app.popup.is_none(), "Escape closes the dialog");
        frame(app, None);
    };
    use egui::Key;
    let none = egui::Modifiers::NONE;

    // the list has the arrow keys and Escape, but not while a dialog is open
    frame(&mut app, None);
    open(&mut app);
    frame(&mut app, Some(press(Key::ArrowDown)));
    close(&mut app);
    assert_eq!(app.ws.tab().cursor.as_ref(), Some(&first));
    assert!(app.ws.tab().selection.contains(&first));
    frame(&mut app, Some(press(Key::ArrowDown)));
    assert_eq!(app.ws.tab().cursor.as_ref(), Some(&second));

    // a dialog that comes while a name is typed doesn't finish it
    app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
        path: second.clone(),
        text: "2.txt".into(),
        just_started: true,
    });
    let text = |text: &str| Some(egui::Event::Text(text.into()));
    frame(&mut app, None);
    frame(&mut app, text("ne"));
    open(&mut app);
    close(&mut app);
    frame(&mut app, text("w"));
    let actions = frame(&mut app, Some(press(Key::Enter)));
    let [Action::RenameMany(renamed)] = &actions[..] else {
        panic!("{} actions", actions.len());
    };
    assert_eq!(renamed[..], [(second, "new.txt".to_string())]);

    // nor do its Escape and Enter close the path field or go there
    let path = |app: &FilespaceApp| app.ws.tab().location_edit.clone().unwrap_or_default().0;
    app.ws.tab_mut().location_edit = Some(("/".into(), true));
    frame(&mut app, None);
    frame(&mut app, text("/tm"));
    open(&mut app);
    close(&mut app);
    open(&mut app);
    assert!(frame(&mut app, Some(press(Key::Enter))).is_empty());
    assert!(app.popup.is_none(), "Enter closes the dialog");
    frame(&mut app, None);
    frame(&mut app, text("p"));
    assert_eq!(path(&app), "/tmp");

    // the first key after the dialog is for the field, too, and not for the selected files
    for wait in [false, true] {
        open(&mut app);
        frame(&mut app, Some(press(Key::Escape)));
        if wait {
            frame(&mut app, None);
        }
        let actions = frame(&mut app, Some(press(Key::Delete)));
        assert!(actions.is_empty() && !app.ws.tab().selection.is_empty());
    }
    assert_eq!(path(&app), "/tmp");

    // but it is for the files if the field was closed meanwhile, or didn't have the keyboard before
    open(&mut app);
    app.ws.tab_mut().location_edit = None;
    close(&mut app);
    assert_eq!(frame(&mut app, Some(press(Key::Delete))).len(), 1);
    // (a key can take it away just as the dialog comes)
    for together in [false, true] {
        app.run(&ctx, CommandId::Filter);
        frame(&mut app, None);
        if together {
            app.popup = message();
        }
        frame(&mut app, Some(press(Key::ArrowDown)));
        if !together {
            open(&mut app);
        }
        close(&mut app);
        let actions = frame(&mut app, Some(press(Key::Delete)));
        assert_eq!(actions.len(), 1, "together: {together}");
    }

    // a field that opens together with a dialog, or behind it, is ready to be typed in afterwards
    for (rename, behind) in [(false, false), (false, true), (true, false), (true, true)] {
        if behind {
            open(&mut app);
        }
        let tab = app.ws.tab_mut();
        tab.location_edit = (!rename).then(|| ("/".into(), true));
        tab.rename = rename.then(|| crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        if behind {
            frame(&mut app, None);
        } else {
            open(&mut app);
        }
        close(&mut app);
        frame(&mut app, text("x"));
        match &app.ws.tab().rename {
            Some(name) => assert_eq!(name.text, "x.txt", "behind: {behind}"),
            None => assert_eq!(path(&app), "x", "behind: {behind}"),
        }
    }
    app.ws.tab_mut().rename = None;

    // one that a command from the palette opens gets the keyboard, and not the one before it
    use CommandId::{Filter, GoTo};
    for (rename, command, wait) in [
        (true, GoTo, false),
        (true, Filter, false),
        (false, Filter, false),
        (true, GoTo, true),
        (true, Filter, true),
    ] {
        let tab = app.ws.tab_mut();
        tab.location_edit = (!rename).then(|| ("/".into(), true));
        tab.rename = rename.then(|| crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        frame(&mut app, None);
        frame(&mut app, text("ne"));
        open(&mut app);
        assert!(frame(&mut app, Some(press(Key::Escape))).is_empty());
        if wait {
            // (the one before it has the keyboard again when the next frame starts)
            assert!(frame(&mut app, None).is_empty());
        }
        app.run(&ctx, command);
        let mut actions = frame(&mut app, None);
        actions.extend(frame(&mut app, text("x")));
        let tab = app.ws.tab_mut();
        let filter = std::mem::take(&mut tab.query.text);
        let path = tab.location_edit.take().map(|(path, _)| path);
        let expected = match command {
            GoTo => (Some("x"), ""),
            // (a path that isn't finished ends, so that it can't take the keys for the filter)
            _ => (None, "x"),
        };
        assert_eq!((path.as_deref(), &*filter), expected, "{rename} {wait}");
        // the name ends as it does when the field is opened without the palette
        assert!(tab.rename.is_none(), "{wait}");
        assert_eq!(actions.len(), rename as usize);
        for action in actions {
            let Action::RenameMany(renamed) = action else {
                panic!("not renamed")
            };
            assert_eq!(renamed, [(first.clone(), "ne.txt".to_string())]);
        }
        app.recompute_visible();
        frame(&mut app, None);
    }

    // a name that is left open without the keyboard stays as it is
    app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
        path: first.clone(),
        text: "half".into(),
        just_started: false,
    });
    ctx.memory_mut(|m| m.focused().map(|id| m.surrender_focus(id)));
    frame(&mut app, None);
    open(&mut app);
    close(&mut app);
    assert!(frame(&mut app, None).is_empty());
    assert_eq!(app.ws.tab_mut().rename.take().unwrap().text, "half");

    // a dialog with a text field of its own doesn't change who gets the keyboard back
    app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
        path: first.clone(),
        text: "1.txt".into(),
        just_started: true,
    });
    frame(&mut app, None);
    frame(&mut app, text("ne"));
    app.run(&ctx, CommandId::CommandPalette);
    for event in [None, None, text("zz")] {
        assert!(frame(&mut app, event).is_empty());
    }
    close(&mut app);
    frame(&mut app, text("w"));
    assert_eq!(app.ws.tab_mut().rename.take().unwrap().text, "new.txt");
    frame(&mut app, None);

    // the keys of its second frame are for the dialog already, and not for the name
    app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
        path: first.clone(),
        text: "1.txt".into(),
        just_started: true,
    });
    frame(&mut app, None);
    frame(&mut app, text("ne"));
    app.popup = message();
    frame(&mut app, None);
    assert!(frame(&mut app, text("zz")).is_empty());
    close(&mut app);
    frame(&mut app, text("w"));
    assert_eq!(app.ws.tab_mut().rename.take().unwrap().text, "new.txt");
    frame(&mut app, None);

    // nor for the filter
    for key in [Key::ArrowDown, Key::Enter, Key::Escape] {
        app.run(&ctx, CommandId::Filter);
        frame(&mut app, None);
        frame(&mut app, text("1"));
        app.recompute_visible();
        app.ws.tab_mut().cursor = Some(last.clone());
        app.popup = message();
        frame(&mut app, None);
        assert!(frame(&mut app, Some(press(key))).is_empty());
        assert_eq!(app.popup.is_none(), key != Key::ArrowDown);
        app.popup = None;
        frame(&mut app, None);
        frame(&mut app, text("x"));
        let tab = app.ws.tab_mut();
        assert_eq!(std::mem::take(&mut tab.query.text), "1x", "{key:?}");
        assert_eq!(tab.cursor.as_ref(), Some(&last), "{key:?}");
        app.recompute_visible();
        frame(&mut app, None);
    }

    // A field that has just got the keyboard, or got it back, treats keys as always: arrows move the
    // caret, Enter and Tab end the name, and Escape drops it. (egui would go to another widget with
    // the arrows, and doesn't tell that a new field has lost the keyboard.) Only in the first frame
    // without the dialog (0) they still are for that.
    let cases = |dialog| {
        let keys = [Key::ArrowDown, Key::Enter, Key::Tab, Key::Escape];
        let frames = (0..4).flat_map(move |frames| keys.map(|key| (dialog, frames, key)));
        // (in the frame in which the name opens, these may have been meant for the files)
        let opens = |frames, key| frames == 0 && matches!(key, Key::Tab | Key::Escape);
        frames.filter(move |(_, frames, key)| dialog || !opens(*frames, *key))
    };
    // The field has the keyboard again when it is drawn for the second time without the dialog, so
    // with a key or without one.
    for (most, (dialog, frames, key)) in [1, 2]
        .into_iter()
        .flat_map(|most| [false, true].map(|dialog| (most, dialog)))
        .flat_map(|(most, dialog)| cases(dialog).map(move |case| (most, case)))
    {
        passes.set(most);
        app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        if dialog {
            frame(&mut app, None);
            frame(&mut app, text("ne"));
            open(&mut app);
            app.popup = None;
        }
        for _ in 0..frames {
            frame(&mut app, None);
        }
        let mut actions = Vec::new();
        for event in [Some(press(key)), None, None] {
            actions.extend(frame(&mut app, event));
        }
        let case = format!("{most} {dialog} {frames} {key:?}");
        let stays = key == Key::ArrowDown || dialog && frames == 0;
        if stays {
            frame(&mut app, text("w"));
        }
        let name = app.ws.tab_mut().rename.take().map(|name| name.text);
        let expected = match (dialog, key) {
            (true, Key::ArrowDown) if frames > 0 => "ne.txtw",
            (true, _) => "new.txt",
            (false, _) => "1.txtw",
        };
        assert_eq!(name.as_deref(), stays.then_some(expected), "{case}");
        let applied = dialog && !stays && key != Key::Escape;
        assert_eq!(actions.len(), applied as usize, "{case}");
        for action in actions {
            let Action::RenameMany(renamed) = action else {
                panic!("not renamed: {case}")
            };
            assert_eq!(renamed, [(first.clone(), "ne.txt".to_string())], "{case}");
        }
        frame(&mut app, None);
    }

    // and Enter in the filter goes to the first of the files
    for (most, frames) in [1, 2]
        .into_iter()
        .flat_map(|most| [1, 2, 3].map(|n| (most, n)))
    {
        passes.set(most);
        app.run(&ctx, CommandId::Filter);
        frame(&mut app, None);
        frame(&mut app, text("1"));
        app.recompute_visible();
        app.ws.tab_mut().cursor = Some(last.clone());
        open(&mut app);
        app.popup = None;
        for _ in 0..frames {
            frame(&mut app, None);
        }
        assert!(frame(&mut app, Some(press(Key::Enter))).is_empty());
        let tab = app.ws.tab_mut();
        assert_eq!(tab.cursor.as_ref(), Some(&first), "{most} {frames}");
        assert_eq!(std::mem::take(&mut tab.query.text), "1");
        tab.visible_dirty = true;
        app.recompute_visible();
        frame(&mut app, None);
    }

    // A name stays open while another window has the keyboard, also if a dialog comes and goes then.
    // Escape ends it only without Shift, right after a dialog, too. Tab ends it even together with an
    // arrow key.
    for most in [1, 2] {
        passes.set(most);
        app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        frame(&mut app, None);
        frame(&mut app, text("n"));
        focused.set(false);
        assert!(frame(&mut app, None).is_empty());
        open(&mut app);
        app.popup = None;
        for here in [false, false, true] {
            focused.set(here);
            assert!(frame(&mut app, None).is_empty());
        }
        frame(&mut app, text("e"));
        open(&mut app);
        app.popup = None;
        frame(&mut app, None);
        let shift = egui::Modifiers::SHIFT;
        let mut escape = press(Key::Escape);
        if let egui::Event::Key { modifiers, .. } = &mut escape {
            *modifiers = shift;
        }
        let holds = egui::Event::ModifiersChanged;
        assert!(keys(&mut app, vec![holds(shift), escape, holds(none)]).is_empty());
        frame(&mut app, text("w"));
        let tab = |held| {
            let mut tab = press(Key::Tab);
            if let egui::Event::Key { modifiers, .. } = &mut tab {
                *modifiers = held;
            }
            tab
        };
        // (Ctrl+Tab doesn't)
        let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        open(&mut app);
        app.popup = None;
        frame(&mut app, None);
        let both = vec![press(Key::ArrowDown), holds(ctrl), tab(ctrl), holds(none)];
        assert!(keys(&mut app, both).is_empty());
        assert!(frame(&mut app, None).is_empty());
        let held = if most == 1 { shift } else { none };
        let both = vec![press(Key::ArrowLeft), holds(held), tab(held), holds(none)];
        let mut actions = keys(&mut app, both);
        // (each of them has a pass of its own, so Tab can come with the next frame)
        for _ in 0..2 {
            actions.extend(frame(&mut app, None));
        }
        let [Action::RenameMany(renamed)] = &actions[..] else {
            panic!("{most}: {} actions", actions.len());
        };
        assert_eq!(renamed[..], [(first.clone(), "new.txt".to_string())]);
        assert!(app.ws.tab().rename.is_none());
    }
    passes.set(1);

    // Tab and Shift+Tab go to the widgets next to the name, as soon as it has the keyboard again.
    for most in [1, 2] {
        passes.set(most);
        let mut next_to_it = Vec::new();
        for held in [none, egui::Modifiers::SHIFT] {
            let mut reached = [1, 2, 3].map(|frames| {
                app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
                    path: first.clone(),
                    text: "1.txt".into(),
                    just_started: true,
                });
                frame(&mut app, None);
                open(&mut app);
                app.popup = None;
                for _ in 0..frames {
                    frame(&mut app, None);
                }
                let mut tab = press(Key::Tab);
                if let egui::Event::Key { modifiers, .. } = &mut tab {
                    *modifiers = held;
                }
                let holds = egui::Event::ModifiersChanged;
                keys(&mut app, vec![holds(held), tab, holds(none)]);
                for _ in 0..2 {
                    frame(&mut app, None);
                }
                assert!(app.ws.tab_mut().rename.take().is_none());
                let reached = ctx.memory(|m| m.focused());
                frame(&mut app, None);
                reached
            });
            assert!(reached[2].is_some(), "{most} {held:?}");
            assert_eq!(reached, [reached[2]; 3], "{most} {held:?}");
            next_to_it.push(reached[2].take());
        }
        assert_ne!(next_to_it[0], next_to_it[1], "{most}");
    }
    passes.set(1);

    // (the keys only reach "Cancel" in this one)
    let ask = |app: &mut FilespaceApp| {
        app.popup = Some(Popup::Dialog(Dialog::Confirm {
            title: "Done".into(),
            message: String::new(),
            then: Action::Run(CommandId::SelectNone),
            enter: false,
        }));
        frame(app, None);
        assert!(frame(app, None).is_empty());
    };

    // Tab on the only button of a dialog lets go of it and looks for another widget, also after the
    // dialog. (In the second pass that is the button again.)
    for most in [1, 2] {
        passes.set(most);
        app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        frame(&mut app, None);
        frame(&mut app, text("ne"));
        ask(&mut app);
        for has_it in [true, most == 2] {
            frame(&mut app, None);
            frame(&mut app, Some(press(Key::Tab)));
            assert_eq!(ctx.memory(|m| m.focused()).is_some(), has_it, "{most}");
        }
        close(&mut app);
        for event in [None, text("w"), None] {
            assert!(frame(&mut app, event).is_empty(), "{most}");
        }
        let name = app.ws.tab_mut().rename.take().map(|name| name.text);
        assert_eq!(name.as_deref(), Some("new.txt"), "{most}");
        frame(&mut app, None);
    }
    passes.set(1);

    // Tab on the last button also gives the keyboard to the next widget that wants it. If the dialog is
    // closed then, that is the field with the name, also if Ctrl+Tab is pressed just now: it doesn't go
    // to another widget.
    let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
    let held = [ctrl, egui::Modifiers::ALT, ctrl | egui::Modifiers::SHIFT];
    let cases = [1, 2]
        .into_iter()
        .flat_map(|most| [false, true].map(|click| (most, click)));
    for ((most, click), held) in cases.flat_map(|case| held.map(|held| (case, held))) {
        passes.set(most);
        app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        frame(&mut app, None);
        frame(&mut app, text("ne"));
        ask(&mut app);
        frame(&mut app, None);
        frame(&mut app, Some(press(Key::Tab)));
        let button = ctx.memory(|m| m.focused()).unwrap();
        let pos = ctx.read_response(button).unwrap().rect.center();
        let mouse = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: none,
        };
        if click {
            frame(&mut app, Some(egui::Event::PointerMoved(pos)));
            keys(&mut app, vec![press(Key::Tab), mouse(true), mouse(false)]);
        } else {
            frame(&mut app, Some(press(Key::Tab)));
            frame(&mut app, Some(press(Key::Escape)));
        }
        assert!(app.popup.is_none(), "{most} {click}");
        let mut tab = press(Key::Tab);
        if let egui::Event::Key { modifiers, .. } = &mut tab {
            *modifiers = held;
        }
        let holds = egui::Event::ModifiersChanged;
        let case = format!("{most} {click} {held:?}");
        assert!(
            keys(&mut app, vec![holds(held), tab, holds(none)]).is_empty(),
            "{case}"
        );
        for event in [None, text("w"), None] {
            assert!(frame(&mut app, event).is_empty(), "{case}");
        }
        let name = app.ws.tab_mut().rename.take().map(|name| name.text);
        assert_eq!(name.as_deref(), Some("new.txt"), "{case}");
        frame(&mut app, None);
    }
    passes.set(1);

    // nor does a name end whose row goes out of sight behind a dialog
    app.ws.tab_mut().rename = Some(crate::workspace::InlineRename {
        path: last.clone(),
        text: "9.txt".into(),
        just_started: true,
    });
    frame(&mut app, None);
    frame(&mut app, text("ne"));
    open(&mut app);
    screen.set(window(100.0));
    frame(&mut app, None);
    close(&mut app);
    frame(&mut app, text("w"));
    let name = app.ws.tab_mut().rename.take().map(|name| name.text);
    assert_eq!(name.as_deref(), Some("new.txt"));
    screen.set(window(900.0));
    frame(&mut app, None);

    // a filter that is clicked in the frame in which a dialog comes gets the keyboard afterwards, in
    // the same panel as the list or the name that had it before, or in the next one
    let tab = Tab::new(app.ws.tab().location.clone(), app.ws.tab().prefs.clone());
    let tabs = [app.ws.tab().id, tab.id];
    let axis = crate::workspace::Axis::Horizontal;
    let mut next = Some(tab);
    let panel = app.ws.focused;
    // (the last one is quick enough to close the dialog with the button still down)
    for (tab, rename, quick) in [
        (0, false, false),
        (0, true, false),
        (1, true, false),
        (1, false, false),
        (1, true, true),
    ] {
        if tab == 1
            && let Some(next) = next.take()
        {
            app.ws.split(panel, next, axis, false);
            frame(&mut app, None);
        }
        ctx.memory_mut(|m| m.focused().map(|id| m.surrender_focus(id)));
        app.tab_mut(tabs[0]).unwrap().rename = rename.then(|| crate::workspace::InlineRename {
            path: first.clone(),
            text: "1.txt".into(),
            just_started: true,
        });
        frame(&mut app, None);
        if rename {
            frame(&mut app, text("ne"));
        }
        let filter = egui::Id::new(("filter", tabs[tab]));
        let pos = ctx.read_response(filter).unwrap().rect.center();
        let mouse = |pressed| {
            Some(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: none,
            })
        };
        frame(&mut app, Some(egui::Event::PointerMoved(pos)));
        app.popup = message();
        let mut actions = frame(&mut app, mouse(true));
        let mut then = [mouse(false), Some(press(Key::Escape))];
        if quick {
            then.reverse();
        }
        for event in then.into_iter().chain([None, text("x")]) {
            actions.extend(frame(&mut app, event));
        }
        assert!(app.popup.is_none());
        let typed = std::mem::take(&mut app.tab_mut(tabs[tab]).unwrap().query.text);
        assert_eq!(typed, "x", "{tab} {rename}");
        assert!(app.tab_mut(tabs[0]).unwrap().rename.is_none());
        let renamed = actions
            .iter()
            .filter(|a| matches!(a, Action::RenameMany(..)));
        assert_eq!(renamed.count(), rename as usize, "{tab}");
        app.recompute_visible();
        frame(&mut app, None);
    }

    // with a path field open in two panels, the one that had the keyboard gets it back
    for typed in tabs {
        for id in tabs {
            app.tab_mut(id).unwrap().location_edit = Some(("/".into(), false));
        }
        frame(&mut app, None);
        ctx.memory_mut(|m| m.request_focus(egui::Id::new(("location-text", typed))));
        frame(&mut app, None);
        open(&mut app);
        close(&mut app);
        frame(&mut app, text("x"));
        let path = |t: &Tab| t.location_edit.clone().unwrap_or_default().0;
        let typed_in: Vec<_> = app
            .ws
            .all_tabs()
            .filter(|t| path(t).contains('x'))
            .map(|t| t.id)
            .collect();
        assert_eq!(typed_in, [typed]);
    }
    for id in tabs {
        app.tab_mut(id).unwrap().location_edit = None;
    }
    frame(&mut app, None);

    // the list of file types opens with its search ready for typing, whoever had the keyboard, and
    // also if the panel is too narrow for its button
    let cases = [(false, false), (true, false), (false, true), (true, true)];
    let cases =
        [false, true].map(|narrow| cases.map(|(filter, palette)| (narrow, filter, palette)));
    for (narrow, filter, palette) in cases.into_iter().flatten() {
        if narrow && screen.get().width() > 800.0 {
            screen.set(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 900.0),
            ));
            app.run(&ctx, CommandId::SplitRight);
            app.run(&ctx, CommandId::SplitRight);
        }
        frame(&mut app, None);
        if filter {
            app.run(&ctx, CommandId::Filter);
            frame(&mut app, None);
        }
        if palette {
            open(&mut app);
            app.popup = None;
        }
        app.run(&ctx, CommandId::TypeFilter);
        frame(&mut app, None);
        frame(&mut app, text("tx"));
        let case = format!("{narrow} {filter} {palette}");
        let tab = app.ws.tab();
        assert_eq!(tab.query.text, "", "{case}");
        let button = ctx.read_response(egui::Id::new(("f_types", tab.id)));
        assert_eq!(button.is_some(), !narrow, "{case}");
        // (this stays in the field, and has to be gone when the list is opened again)
        let searched = egui::Id::new(("type_search", tab.id));
        let searched = ctx.data(|d| d.get_temp::<String>(searched));
        assert_eq!(searched.as_deref(), Some("tx"), "{case}");
        let list = egui::Id::new(("types", tab.id));
        let list = || ctx.read_response(list).map(|r| r.rect);
        let window = screen.get();
        assert!(list().is_some_and(|r| window.contains_rect(r)), "{case}");
        frame(&mut app, Some(press(Key::Escape)));
        // (egui still knows what the frame before had)
        frame(&mut app, None);
        frame(&mut app, None);
        assert_eq!(list(), None, "{case}");
    }
}

/// The offers to delete what cannot go to the Trash come by themselves, at any time, as do the
/// questions of a running job.
#[test]
fn offers_to_delete_wait_and_need_a_click() {
    const PROFILE: &str = "FILESPACE_TEST_OFFERS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::offers_to_delete_wait_and_need_a_click",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(profile.clone()), false);
    let offered = |app: &FilespaceApp| match &app.popup {
        Some(Popup::Dialog(Dialog::Confirm {
            then: Action::DeletePaths(s),
            enter: false,
            ..
        })) => s.paths().to_vec(),
        _ => Vec::new(),
    };
    let (one, two) = (profile.join("one"), profile.join("two"));
    app.popup = Some(Popup::Palette(Default::default()));
    let item = |path: &PathBuf| SelectedSources::capture(vec![path.clone()]);
    app.offer_deletion(Default::default());
    app.offer_deletion(item(&one));
    app.offer_deletion(item(&two));
    app.next_prompt();
    assert!(matches!(app.popup, Some(Popup::Palette(_))));
    for path in [&one, &two] {
        app.popup = None;
        app.next_prompt();
        assert_eq!(offered(&app), std::slice::from_ref(path));
    }
    app.popup = None;
    app.next_prompt();
    assert!(app.popup.is_none());

    app.egui_fonts = true;
    crate::ui::install_fonts(&ctx);
    app.bindings = app.cfg.keymap.bindings();
    let mut time = 0.;
    // draws the app; returns the actions and where which text is
    let mut frame = |app: &mut FilespaceApp, wait: f64, event: Option<egui::Event>| {
        time += wait;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 650.0),
            )),
            time: Some(time),
            events: event.into_iter().collect(),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            app.handle_keys(ui.ctx());
            app.draw(ui);
        });
        output.textures_delta.clear();
        let texts = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => {
                let center = t.visual_bounding_rect().center();
                Some((t.galley.text().to_owned(), center))
            }
            _ => None,
        });
        (std::mem::take(&mut app.actions), texts.collect::<Vec<_>>())
    };
    // (the title of an offer has the same text as the button after it)
    let button = |texts: &[(String, egui::Pos2)], label: &str| {
        let found = texts.iter().rev().find(|(text, _)| text == label);
        found.map(|(_, at)| *at)
    };
    let press = |key, pressed| egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Default::default(),
    };
    let mouse = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    use egui::Key;

    // Shortcuts belong to the question of a running job, and a double click or a held key answers
    // one question, not the next one as well.
    let (src, dst) = (profile.join("src"), profile.join("dst"));
    let names = ["1", "2", "3", "4"];
    for dir in [&src, &dst] {
        fs::create_dir(dir).unwrap();
        for name in names {
            fs::write(dir.join(name), dir.as_os_str().as_encoded_bytes()).unwrap();
        }
    }
    frame(&mut app, 1., None);
    let (actions, _) = frame(&mut app, 0.05, Some(press(Key::Delete, true)));
    assert!(matches!(actions[..], [Action::Run(CommandId::Trash)]));
    // (a key that stays down only repeats)
    frame(&mut app, 0.05, Some(press(Key::Delete, false)));
    let id = app.ops.submit(OpRequest::Copy {
        sources: names.map(|name| src.join(name)).to_vec(),
        dest_dir: dst.clone(),
    });
    let asked = |app: &FilespaceApp, about: Option<&str>| {
        let start = Instant::now();
        loop {
            let jobs = app.ops.jobs();
            let now = jobs.iter().find_map(|j| match &j.state {
                JobState::AwaitingDecision(c) => c.dest.file_name(),
                _ => None,
            });
            if now == about.map(std::ffi::OsStr::new) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "{now:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    asked(&app, Some("1"));
    app.offer_deletion(item(&one));
    frame(&mut app, 0.05, None);
    let (_, texts) = frame(&mut app, 0.05, None);
    assert!(app.popup.is_none(), "one question at a time");
    let overwrite = button(&texts, "Overwrite").unwrap();
    let (actions, _) = frame(&mut app, 0.05, Some(press(Key::Delete, true)));
    assert!(actions.is_empty());
    for (wait, next) in [(1., "2"), (0.02, "2"), (0.02, "2"), (1., "3")] {
        frame(&mut app, wait, Some(egui::Event::PointerMoved(overwrite)));
        frame(&mut app, 0.02, Some(mouse(overwrite, true)));
        frame(&mut app, 0.02, Some(mouse(overwrite, false)));
        asked(&app, Some(next));
        frame(&mut app, 0.02, None);
    }
    let focused = || {
        let id = ctx.memory(|m| m.focused())?;
        Some(ctx.read_response(id)?.rect.contains(overwrite))
    };
    for _ in 0..10 {
        if focused() != Some(true) {
            frame(&mut app, 0.05, Some(press(Key::Tab, true)));
        }
    }
    assert_eq!(focused(), Some(true));
    for _ in 0..5 {
        frame(&mut app, 0.05, Some(press(Key::Enter, true)));
    }
    asked(&app, Some("4"));
    app.ops.cancel(id);
    asked(&app, None);
    frame(&mut app, 0.05, None);
    assert_eq!(offered(&app), std::slice::from_ref(&one));

    // no key confirms an offer, wherever the focus is
    let accepted = |actions: Vec<Action>| {
        let mut paths = Vec::new();
        for action in actions {
            if let Action::DeletePaths(s) = action {
                paths.extend_from_slice(s.paths());
            }
        }
        paths
    };
    for (tabs, key) in (0..4).flat_map(|n| [(n, Key::Enter), (n, Key::Space)]) {
        app.popup = None;
        app.prompts.clear();
        app.offer_deletion(item(&one));
        app.offer_deletion(item(&two));
        frame(&mut app, 0.05, None);
        for key in std::iter::repeat_n(Key::Tab, tabs).chain([key]) {
            for down in [true, false] {
                let (actions, _) = frame(&mut app, 0.05, Some(press(key, down)));
                assert!(accepted(actions).is_empty(), "{key:?} after {tabs} tabs");
            }
        }
    }

    // and a double click confirms one of them, not the next one as well (also a slower one, where the
    // desktop wants quick ones)
    for (double_click_ms, pause) in [(400, 0.02), (100, 0.2)] {
        let desktop = crate::desktop::DesktopSettings {
            double_click_ms,
            ..app.desktop.clone()
        };
        app.theme = ui::theme::apply(&ctx, &app.cfg, &desktop);
        app.popup = None;
        app.prompts.clear();
        app.offer_deletion(item(&one));
        app.offer_deletion(item(&two));
        frame(&mut app, 1., None);
        let (_, texts) = frame(&mut app, 0.05, None);
        let delete = button(&texts, "Delete Permanently").unwrap();
        for (wait, confirmed) in [
            (1., Some(&one)),
            (pause, None),
            (pause, None),
            (1., Some(&two)),
        ] {
            frame(&mut app, wait, Some(egui::Event::PointerMoved(delete)));
            frame(&mut app, 0.02, Some(mouse(delete, true)));
            let (actions, _) = frame(&mut app, 0.02, Some(mouse(delete, false)));
            let expected: Vec<_> = confirmed.into_iter().cloned().collect();
            assert_eq!(accepted(actions), expected, "{double_click_ms} ms");
            frame(&mut app, 0.02, None);
        }
    }
}

/// Otherwise a folder that is opened with a double click, and then again after Back, would only get
/// the clicks three and four.
#[test]
fn clicks_count_only_in_the_folder_they_were_in() {
    let mut tab = Tab::new("/a".into(), Default::default());
    tab.last_click = Some(crate::workspace::LastClick {
        target: "/a/b".into(),
        time: 1.,
        number: 2,
        count: 2,
    });
    reset_for_location(&mut tab, Default::default());
    assert_eq!(tab.last_click, None);
}

/// The first click makes that column the current one, and then its files are read.
#[test]
fn a_double_click_opens_a_file_in_any_column() {
    use egui::{Event, Pos2};
    const PROFILE: &str = "FILESPACE_TEST_COLUMNS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::refresh_tests::a_double_click_opens_a_file_in_any_column",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let dir = profile.join("files");
    let inner = dir.join("inner");
    fs::create_dir_all(&inner).unwrap();
    let (above, below) = (dir.join("above.txt"), inner.join("below.txt"));
    for file in [&above, &below] {
        fs::write(file, "").unwrap();
    }
    let ctx = egui::Context::default();
    crate::ui::install_fonts(&ctx);
    let mut time = 0.;
    // draws the app; returns the files that are to be opened, and where which text is
    let mut frame = |app: &mut FilespaceApp, wait: f64, events: Vec<Event>| {
        time += wait;
        let size = egui::vec2(1100.0, 650.0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(time),
            events,
            ..Default::default()
        };
        app.process_events();
        app.recompute_visible();
        let mut output = ctx.run_ui(input, |ui| app.draw(ui));
        output.textures_delta.clear();
        let mut opened = Vec::new();
        for action in std::mem::take(&mut app.actions) {
            match action {
                Action::Open { path, .. } => opened.push(path),
                action => app.execute(&ctx, action),
            }
        }
        app.recompute_visible();
        let texts = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => {
                let center = t.visual_bounding_rect().center();
                Some((t.galley.text().to_owned(), center))
            }
            _ => None,
        });
        (opened, texts.collect::<Vec<_>>())
    };
    let click = |pos| {
        let button = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        [
            vec![Event::PointerMoved(pos), button(true)],
            vec![button(false)],
        ]
    };
    // a file in the folder that is selected in the current one, and one beside the current folder
    for (file, current) in [(&below, &dir), (&above, &inner)] {
        let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
        app.egui_fonts = true;
        app.cfg.show_inspector = false;
        app.cfg.show_sidebar = false;
        app.ws.tab_mut().prefs.mode = crate::model::ViewMode::Columns;
        let mut find = |app: &mut FilespaceApp, text: &str| {
            let start = Instant::now();
            loop {
                let (_, texts) = frame(app, 0.05, vec![]);
                if let Some((_, pos)) = texts.iter().rfind(|(t, _)| t == text) {
                    return *pos;
                }
                assert!(start.elapsed() < Duration::from_secs(60), "no {text}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let folder = find(&mut app, "inner");
        find(&mut app, "above.txt");
        if *current == inner {
            app.navigate(None, inner.clone(), Destination::CurrentTab);
        } else {
            app.ws.tab_mut().cursor = Some(inner.clone());
            app.ws.tab_mut().selection = [inner.clone()].into();
        }
        find(&mut app, "below.txt");
        let pos = find(&mut app, file.file_name().unwrap().to_str().unwrap());
        assert!(pos.distance(folder) > 10. && app.ws.tab().location == *current);
        for events in click(pos) {
            assert!(frame(&mut app, 0.5, events).0.is_empty());
        }
        let start = Instant::now();
        while !app.ws.tab().targets().contains(file) {
            assert!(start.elapsed() < Duration::from_secs(60), "not selected");
            std::thread::sleep(Duration::from_millis(5));
            frame(&mut app, 0.001, vec![]);
        }
        assert_eq!(app.ws.tab().location, file.parent().unwrap());
        let [pressed, released] = click(pos);
        frame(&mut app, 0.1, pressed);
        let (opened, _) = frame(&mut app, 0.05, released);
        assert_eq!(opened, std::slice::from_ref(file));
    }
}

/// Start the test `name` again in a process of its own, with settings of its own in a new folder.
/// Returns that folder in there.
fn own_profile(name: &str) -> Option<PathBuf> {
    const PROFILE: &str = "FILESPACE_TEST_SLOW_SETTINGS";
    if let Some(profile) = std::env::var_os(PROFILE) {
        return Some(profile.into());
    }
    let tmp = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("app::refresh_tests::{name}"),
            "--nocapture",
        ])
        .env(PROFILE, tmp.path())
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_DATA_HOME", tmp.path().join("data"))
        .env("XDG_CACHE_HOME", tmp.path().join("cache"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
        .status()
        .unwrap();
    assert!(status.success());
    None
}

/// Finding the folder of templates means reading a file, which can take long.
#[test]
fn the_folder_of_templates_is_not_looked_up_while_drawing() {
    let Some(profile) = own_profile("the_folder_of_templates_is_not_looked_up_while_drawing")
    else {
        return;
    };
    let [one, two] = ["one", "two"].map(|name| profile.join(name));
    let settings = profile.join("config/user-dirs.dirs");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let choose = |name: &str| {
        fs::create_dir_all(profile.join(name)).unwrap();
        fs::write(&settings, format!("XDG_TEMPLATES_DIR=\"$HOME/{name}\"\n")).unwrap();
    };
    choose("one");
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx, Some(profile.clone()), false);
    let mut found = |dir: &PathBuf| {
        app.refresh_templates(true);
        let start = Instant::now();
        while !app.watched.contains(dir) {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            app.refresh_templates(false);
            app.update_watches();
        }
        // from now on, it is another one
        choose("two");
        app.update_watches();
        assert!(app.watched.contains(dir));
    };
    found(&one);
    found(&two);
    assert!(!app.watched.contains(&one));
}

#[test]
fn color_schemes_on_a_slow_drive_do_not_hold_up_the_window() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let Some(profile) = own_profile("color_schemes_on_a_slow_drive_do_not_hold_up_the_window")
    else {
        return;
    };
    let themes = profile.join("config/filespace/themes");
    fs::create_dir_all(&themes).unwrap();
    let scheme = |name: &str, bg: &str| format!(r#"{{"name":"{name}","dark":true,"bg":"{bg}"}}"#);
    let mine = |bg: &str| fs::write(themes.join("mine.json"), scheme("Mine", bg)).unwrap();
    let [red, green] =
        [[0x40, 0, 0], [0, 0x40, 0]].map(|[r, g, b]| egui::Color32::from_rgb(r, g, b));
    mine("#400000");
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(profile.clone()), false);
    app.cfg.theme = config::ThemeChoice::Dark;
    app.cfg.dark_scheme = "Mine".into();
    app.apply_config(&ctx);
    assert_eq!(app.theme.bg, red);
    // they are read again after 2 seconds, if a setting changes
    std::thread::sleep(Duration::from_millis(2100));
    mine("#004000");
    let slow = themes.join("slow.json");
    let path = std::ffi::CString::new(slow.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let answers = AtomicBool::new(false);
    std::thread::scope(|threads| {
        // the drive answers when the window has been drawn, or after 10 seconds
        let (drawn, wait) = std::sync::mpsc::channel::<()>();
        let (answers, slow, scheme) = (&answers, &slow, &scheme);
        threads.spawn(move || {
            let _ = wait.recv_timeout(Duration::from_secs(10));
            answers.store(true, SeqCst);
            // (without waiting for the one who reads it: maybe nobody does)
            let start = Instant::now();
            let mut file = loop {
                let mut options = fs::File::options();
                match options
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(slow)
                {
                    Ok(file) => break file,
                    Err(e) => assert!(start.elapsed() < Duration::from_secs(60), "{e}"),
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            file.write_all(scheme("Slow", "#000040").as_bytes())
                .unwrap();
        });
        app.cfg.scroll_speed += 0.5;
        app.apply_config(&ctx);
        assert!(!answers.load(SeqCst));
        assert_eq!(app.theme.bg, red);
        drawn.send(()).unwrap();
        // and then the window follows without another change
        let start = Instant::now();
        while app.theme.bg != green {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            app.apply_config(&ctx);
        }
    });
    assert!(ui::theme::scheme_names().contains(&"Slow".into()));
}
