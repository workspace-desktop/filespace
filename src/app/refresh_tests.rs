use super::*;
use std::{fs, process::Command};

fn until(app: &mut CockpitApp, ready: impl Fn(&CockpitApp) -> bool) {
    let start = Instant::now();
    loop {
        app.process_events();
        app.recompute_visible();
        app.update_watches();
        if ready(app) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "directory worker timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn typing_while_a_free_placement_folder_shrinks() {
    const PROFILE: &str = "COCKPIT_TEST_FREE_TYPING";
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
            .env("COCKPIT_CONFIG_DIR", tmp.path().join("config/cockpit"))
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
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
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
            assert!(start.elapsed() < Duration::from_secs(8));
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

#[test]
fn watched_and_owned_changes_preserve_open_views() {
    // The controller normally reads the desktop profile. Isolate that initialization
    // in a child test process, without mutating the parallel test runner's environment.
    const PROFILE: &str = "COCKPIT_TEST_OPEN_VIEWS";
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
            .env("COCKPIT_CONFIG_DIR", tmp.path().join("config/cockpit"))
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
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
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
    let frame = |app: &mut CockpitApp| {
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
    let in_root = dir.join("from-cockpit.txt");
    app.execute(
        &ctx,
        Action::CreateFile {
            dir: dir.clone(),
            name: "from-cockpit.txt".into(),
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
