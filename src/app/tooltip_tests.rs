use super::*;
use crate::ui::batch_rename::{CaseMode, Step};
use egui::{Event, Id, Pos2, Rect, vec2};
use std::collections::HashMap;
use std::{fs, process::Command};

const LONG: &str = "This name is much longer than anything that fits into a card, a list or a column at the edge of \
                    the window, so it is cut off somewhere";
/// What isn't in a folder.
const OTHER: &str =
    "Something else that is far too long for the sidebar, a menu or the entry of a playlist";

struct Window {
    ctx: egui::Context,
    app: FilespaceApp,
    time: f64,
    width: f32,
    /// Each text that is cut off, and where it is.
    cut: Vec<(String, Rect)>,
    /// The same of all others.
    whole: Vec<(String, Rect)>,
    /// Where each text is that is only an icon.
    icons: Vec<(String, Pos2)>,
    colors: HashMap<String, egui::Color32>,
}

/// The tooltips of each item.
type Tips = HashMap<Id, Vec<String>>;

/// Without the no-break spaces of `dialogs::no_lone_word`.
fn plain(text: &str) -> String {
    text.replace('\u{a0}', " ")
}

fn texts_in(shape: &egui::Shape, to: &mut impl FnMut(&egui::epaint::TextShape)) {
    match shape {
        egui::Shape::Text(text) => to(text),
        egui::Shape::Vec(all) => all.iter().for_each(|shape| texts_in(shape, to)),
        _ => {}
    }
}

/// Whether no window lies in front of all that is in `layer`, as nothing there has a tooltip then.
fn is_in_front(app: &FilespaceApp, ctx: &egui::Context, layer: egui::LayerId) -> bool {
    let is_open = app.popup.is_some() || egui::Popup::is_any_open(ctx);
    let is_behind = is_open && layer.order == egui::Order::Background;
    !is_behind && ctx.memory(|memory| memory.is_above_modal_layer(layer))
}

impl Window {
    fn new(ctx: &egui::Context, app: FilespaceApp) -> Self {
        Self {
            ctx: ctx.clone(),
            app,
            time: 0.,
            width: 1200.,
            cut: vec![],
            whole: vec![],
            icons: vec![],
            colors: HashMap::new(),
        }
    }

    fn frame(&mut self, by: f64, event: Option<Event>) -> Tips {
        self.time += by;
        let input = egui::RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 800.))),
            events: event.into_iter().collect(),
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let mut tips = Tips::new();
        let (mut cut, mut whole, mut icons) = (vec![], vec![], vec![]);
        let mut colors = HashMap::new();
        let app = &mut self.app;
        let mut output = self.ctx.run_ui(input, |ui| {
            eframe::App::ui(app, ui, &mut frame);
            let ctx = ui.ctx().clone();
            let shown: Vec<_> = ctx.viewport(|now| {
                let all = &now.this_pass.tooltips.widget_tooltips;
                all.iter().map(|(id, s)| (*id, s.tooltip_count)).collect()
            });
            let texts_of = |layer, to: &mut dyn FnMut(&egui::epaint::TextShape, Rect)| {
                ctx.graphics(|graphics| {
                    for shape in graphics
                        .get(layer)
                        .into_iter()
                        .flat_map(|l| l.all_entries())
                    {
                        texts_in(&shape.shape, &mut |text| to(text, shape.clip_rect));
                    }
                });
            };
            // (it can take several passes)
            tips.clear();
            for (id, count) in shown {
                let texts = (0..count).map(|n| {
                    let mut all = String::new();
                    let layer = egui::LayerId::new(egui::Order::Tooltip, id.with(n));
                    texts_of(layer, &mut |text, _| {
                        all.push_str(&plain(text.galley.text()))
                    });
                    all
                });
                tips.insert(id, texts.collect());
            }
            (cut, whole, icons, colors) = Default::default();
            let layers: Vec<_> = ctx.memory(|memory| memory.layer_ids().collect());
            for layer in layers {
                if !is_in_front(app, &ctx, layer) {
                    continue;
                }
                texts_of(layer, &mut |text, clip| {
                    let all = &plain(text.galley.text());
                    if let Some(part) = text.galley.job.sections.first() {
                        colors.insert(all.to_owned(), part.format.color);
                    }
                    let at = text.galley.rect.translate(text.pos.to_vec2());
                    let at = at.intersect(clip);
                    // (others are that way, such as "Filter…")
                    let is_short = all.contains('…')
                        && all
                            .split('…')
                            .any(|part| part.len() > 4 && LONG.contains(part));
                    if at.width() <= 4. || at.height() <= 4. {
                    } else if text.galley.elided || is_short {
                        cut.push((all.to_owned(), at));
                    } else if all.chars().count() == 1 {
                        icons.push((all.to_owned(), at.center()));
                    } else {
                        whole.push((all.to_owned(), at));
                    }
                });
            }
        });
        output.textures_delta.clear();
        (self.cut, self.whole, self.icons) = (cut, whole, icons);
        self.colors = colors;
        tips
    }

    /// The tooltips after the pointer has come to `at` and rested there.
    fn rest(&mut self, at: Pos2) -> Vec<String> {
        self.frame(0.05, Some(Event::PointerMoved(at)));
        for by in [0.05, 0.05, 0.6] {
            self.frame(by, None);
        }
        self.frame(0.05, None).into_values().flatten().collect()
    }

    fn leave(&mut self) {
        self.frame(1., Some(Event::PointerGone));
        self.frame(1., None);
    }

    /// The tooltips of everything there is.
    fn all(&mut self) -> Tips {
        self.ctx.memory_mut(|m| m.set_everything_is_visible(true));
        // (a window comes first, then what is in it, then their tooltips)
        for _ in 0..3 {
            self.frame(0.05, None);
        }
        let all = self.frame(0.05, None);
        self.ctx.memory_mut(|m| m.set_everything_is_visible(false));
        self.leave();
        all
    }

    /// Press the button with this tooltip.
    fn press(&mut self, tip: &str) {
        let all = self.all();
        let (id, _) = all.iter().find(|(_, tips)| tips[0] == tip).unwrap();
        let at = self
            .ctx
            .viewport(|now| now.prev_pass.widgets.get(*id).map(|w| w.rect));
        let at = at.unwrap().center();
        self.frame(0.05, Some(Event::PointerMoved(at)));
        for pressed in [true, false] {
            let (button, modifiers) = (egui::PointerButton::Primary, Default::default());
            let event = Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers,
            };
            self.frame(0.05, Some(event));
        }
    }

    fn check(&mut self, what: &str) {
        self.check_with(what, &LONG[..9]);
    }

    /// Once `text` is somewhere.
    fn check_with(&mut self, what: &str, text: &str) {
        self.leave();
        // (what is in the folders comes from other threads)
        let (start, mut same) = (Instant::now(), 0);
        while same < 20 {
            let before = [&self.cut, &self.whole].map(Clone::clone);
            std::thread::sleep(Duration::from_millis(5));
            self.frame(0.05, None);
            let mut all = self.cut.iter().chain(&self.whole);
            let is_ready = all.any(|(all, _)| all.contains(text));
            same = match is_ready && before == [&self.cut, &self.whole].map(Clone::clone) {
                true => same + 1,
                false => 0,
            };
            assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        }
        // each item has one tooltip
        let all = self.all();
        for tips in all.values() {
            assert!(tips.len() == 1, "{what}: more than one tooltip: {tips:?}");
            assert!(!tips[0].is_empty(), "{what}: a tooltip without a text");
        }

        // all of what is cut off can be read, but only there
        let (cut, whole) = (
            std::mem::take(&mut self.cut),
            std::mem::take(&mut self.whole),
        );
        let start = |text: &str| match text.split('…').next().unwrap() {
            start if LONG.starts_with(start) => LONG.to_owned(),
            // (there, the tooltip has the paths)
            start => start.strip_prefix("from ~").unwrap_or(start).to_owned(),
        };
        for (text, at) in &cut {
            self.leave();
            let tips = self.rest(at.center());
            assert!(
                tips.len() == 1 && tips[0].contains(&start(text)),
                "{what}: “{text}” is cut off at {at:?}, but the tooltips there are {tips:?}"
            );
        }
        for (text, at) in whole {
            self.leave();
            let tips = self.rest(at.center());
            // (a card, a drive and the row of a menu have the one of their name everywhere, and a name the one of its path)
            let is_other = |tip: &String| {
                let of_another = cut.iter().any(|(cut, _)| tip.starts_with(&start(cut)));
                let is_card =
                    ["Grid", "recent locations"].contains(&what) || tip.ends_with("% used");
                *tip == text || of_another && !is_card && !tip.ends_with(&text)
            };
            assert!(
                tips.len() <= 1 && !tips.iter().any(is_other),
                "{what}: all of “{text}” can be read at {at:?}, but the tooltips there are {tips:?}"
            );
        }

        // from an item to a button inside of it, and on the edge between two of them
        let mut places: Vec<_> = self.ctx.viewport(|now| {
            let widgets = &now.prev_pass.widgets;
            let place = |id: &Id| widgets.get(*id).map(|w| (*id, w.interact_rect, w.layer_id));
            all.keys().filter_map(place).collect()
        });
        places.retain(|(_, _, layer)| is_in_front(&self.app, &self.ctx, *layer));
        for (n, (id, a, layer)) in places.iter().enumerate() {
            for (other, b, _) in places[n + 1..].iter().filter(|(_, _, l)| l == layer) {
                let edge = a.intersect(*b);
                if edge.is_negative() || edge.width().min(edge.height()) > 0.01 {
                    continue;
                }
                self.leave();
                let tips = self.rest(edge.center());
                assert!(
                    tips.len() <= 1,
                    "{what}: between {id:?} and {other:?}: {tips:?}"
                );
            }
        }
        for (outer, around, layer) in &places {
            let inside = |(id, at, l): &&(Id, Rect, egui::LayerId)| {
                id != outer && l == layer && around.contains_rect(*at) && at.is_positive()
            };
            let inside: Vec<_> = places.iter().filter(inside).collect();
            let free = |x: f32| {
                let at = around.lerp_inside(vec2(x, 0.5));
                let is_free = inside.iter().all(|(_, button, _)| !button.contains(at));
                is_free.then_some(at)
            };
            let Some(free) = [0.1, 0.5, 0.9].into_iter().find_map(free) else {
                continue;
            };
            for (button, at, _) in &inside {
                self.leave();
                assert_eq!(self.rest(free), all[outer], "{what}");
                assert_eq!(
                    self.rest(at.center()),
                    all[button],
                    "{what}: over {:?}",
                    all[outer]
                );
            }
        }
        self.leave();
    }
}

/// As the user sees them: the pointer rests on things in the window.
#[test]
fn everything_has_one_tooltip_that_says_all() {
    const PROFILE: &str = "FILESPACE_TEST_TOOLTIPS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tooltip_tests::everything_has_one_tooltip_that_says_all",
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
    let dir = profile.join("folder");
    let long = format!("{LONG}.txt");
    fs::create_dir_all(dir.join("inside").join(LONG)).unwrap();
    fs::write(dir.join("inside").join(&long), "x").unwrap();
    fs::write(dir.join(&long), "x").unwrap();
    fs::write(dir.join("notes.md"), "x").unwrap();
    let list = format!(
        "#EXTM3U\n#EXTINF:-1 group-title=\"Group: {OTHER}\",Station: {OTHER}\nhttps://example.org/a.mp3\n\
         #EXTINF:-1 group-title=\"Kind: {OTHER}\",Broken: {OTHER}\nftp://example.org/b.mp3\n"
    );
    fs::write(dir.join("radio.m3u"), list).unwrap();

    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    crate::ui::install_fonts(&ctx);
    app.apply_config(&ctx);
    app.cfg.show_inspector = false;
    // (not those of this computer)
    app.mounts_refreshed = Some(Instant::now() + Duration::from_secs(3600));
    app.mounts_cache = [("stick", "Stick"), ("disk", OTHER)]
        .map(|(name, label)| Mount {
            mount_point: dir.join(name),
            device: format!("/dev/{name}"),
            fs_type: "ext4".into(),
            label: label.into(),
            total: 100 << 30,
            free: 25 << 30,
            removable: true,
        })
        .into();
    app.places = vec![
        ("Home".into(), profile.clone()),
        (format!("Place: {OTHER}"), dir.join("place")),
    ];
    app.user.bookmarks = vec![crate::config::Bookmark {
        path: dir.join("mark"),
        label: Some(format!("Mark: {OTHER}")),
    }];
    let mut window = Window::new(&ctx, app);
    for mode in [
        ViewMode::List,
        ViewMode::Grid,
        ViewMode::Tree,
        ViewMode::Columns,
        ViewMode::Details,
    ] {
        window.app.set_view(|prefs| prefs.mode = mode);
        window.check(&format!("{mode:?}"));
    }

    window.app.cfg.show_inspector = true;
    for name in [&*long, "inside"] {
        let path = dir.join(name);
        let tab = window.app.ws.tab_mut();
        tab.cursor = Some(path.clone());
        tab.selection = [path].into();
        window.check(&format!("Inspector: {name}"));
    }
    let path = dir.join("radio.m3u");
    let tab = window.app.ws.tab_mut();
    tab.cursor = Some(path.clone());
    tab.selection = [path].into();
    window.check_with("Inspector: radio.m3u", "Station: ");
    let all = window.all();
    for text in ["Filespace cannot open this kind of address", "/folder/mark"] {
        assert!(all.values().any(|tips| tips[0].contains(text)), "{text}");
    }
    window.app.cfg.show_inspector = false;

    // a menu with a large font: some things in it are cut off, and some are switched off
    window.app.set_view(|prefs| prefs.mode = ViewMode::Grid);
    window.app.cfg.ui_font_follow_system = false;
    let size = std::mem::replace(&mut window.app.cfg.ui_font_size, 24.);
    window.app.apply_config(&ctx);
    window.press("View and sort options");
    window.check_with("view", "Same");
    assert_eq!(window.colors["Free placement"], window.colors["Date"]);
    window.app.ws.tab_mut().query.show_folders = false;
    window.check_with("view without folders", "Same");
    // (what can't be chosen looks like that)
    assert_ne!(window.colors["Free placement"], window.colors["Date"]);
    let why = crate::fs::arrangements::unavailable(window.app.ws.tab()).unwrap();
    let all = window.all();
    // ("Free placement" and "Manual")
    let are_off = all.values().filter(|tips| tips[0].contains(why));
    assert_eq!(are_off.count(), 2, "{all:?}");
    let manual = window.whole.iter().find(|(text, _)| text == "Manual");
    let at = manual.unwrap().1.center();
    assert_eq!(window.rest(at), [why]);
    window.app.ws.tab_mut().query.show_folders = true;
    egui::Popup::close_all(&ctx);
    window.app.cfg.ui_font_size = size;
    window.app.apply_config(&ctx);
    window.app.set_view(|prefs| prefs.mode = ViewMode::Details);

    // a folder that could not be read again
    window.app.ws.tab_mut().listing.state = ScanState::Error(OTHER.to_owned());
    window.frame(0.05, None);
    let mut all = window.whole.iter();
    let error = all.find(|(text, _)| text.contains(&OTHER[..48])).unwrap();
    let (text, at) = (error.0.clone(), error.1.center());
    assert!(text.ends_with('…'), "{text}");
    window.leave();
    assert_eq!(window.rest(at), [OTHER]);
    window.app.ws.tab_mut().listing.state = ScanState::Done;

    window.app.run(&ctx, CommandId::NewTab);
    window.check("tabs");
    let close = |window: &Window| {
        let mut all = window.icons.iter();
        let (_, at) = all
            .find(|(text, _)| text == egui_phosphor::regular::X)
            .unwrap();
        *at
    };
    let at = close(&window);
    window.leave();
    assert_eq!(window.rest(at), ["Close tab  (Ctrl+W)"]);
    // (the keys would close the other one)
    window.app.run(&ctx, CommandId::PrevTab);
    window.leave();
    window.rest(at);
    assert_eq!(window.rest(at), ["Close tab"]);
    window.app.run(&ctx, CommandId::NextTab);

    // keys that another command has taken over
    let keys = ["Ctrl+T", "Ctrl+W", "F5"].map(String::from);
    let set = &mut window.app.cfg.keymap.overrides;
    set.insert(CommandId::NewTab, keys.into());
    window.leave();
    assert_eq!(window.rest(at), ["Close tab  (Ctrl+F4)"]);
    let all = window.all();
    let mut all = all.values().map(|tips| &*tips[0]);
    assert!(all.any(|tip| tip.ends_with("Newest 1,000; refresh with Ctrl+R.")));
    for (query, found, other) in [
        ("Close Tab", ["Close Tab", "Ctrl+F4"], "Ctrl+W"),
        ("Ctrl+W", ["New Tab", "Ctrl+T"], "Close Tab"),
    ] {
        window.app.popup = None;
        window.app.run(&ctx, CommandId::CommandPalette);
        let Some(Popup::Palette(palette)) = &mut window.app.popup else {
            panic!("no palette");
        };
        palette.text = query.into();
        window.check_with("palette", found[1]);
        let has = |text| window.whole.iter().any(|(all, _)| all == text);
        assert!(found.into_iter().all(has) && !has(other), "{query}");
    }
    window.app.run(&ctx, CommandId::Options);
    let Some(Popup::Options(options)) = &mut window.app.popup else {
        panic!("no options");
    };
    options.search = "close tab".into();
    window.check_with("Key Bindings", "Ctrl+F4");
    let all = window.all();
    let mut all = all.values().map(|tips| &*tips[0]);
    assert!(all.any(|tip| tip == "Also bound to: New Tab"));
    window.app.popup = None;
    window.app.cfg.keymap.overrides.clear();

    window.width = 500.;
    let deep = dir.join("inside").join(LONG);
    window.app.navigate(None, deep, Destination::CurrentTab);
    window.press("Recent locations in this tab");
    window.check("recent locations");
    egui::Popup::close_all(&ctx);
    for (command, text) in [
        (CommandId::CommandPalette, ""),
        (CommandId::SearchTabs, &LONG[..9]),
    ] {
        window.app.popup = None;
        window.app.run(&ctx, command);
        window.check_with(&format!("{command:?}"), text);
    }

    // these are switched off, and only an icon
    window.app.popup = None;
    window.width = 1200.;
    window.app.run(&ctx, CommandId::PrevTab);
    window.app.run(&ctx, CommandId::SelectAll);
    window.app.run(&ctx, CommandId::BatchRename);
    let Some(Popup::BatchRename(rename)) = &mut window.app.popup else {
        panic!("no window to rename the files");
    };
    rename.steps.push(Step::Case(CaseMode::Upper));
    window.check("Batch Rename");
    let icons = std::mem::take(&mut window.icons);
    use egui_phosphor::regular as ph;
    for (icon, tip) in [
        (ph::ARROW_COUNTER_CLOCKWISE, "Undo (Ctrl+Z)"),
        (ph::ARROW_CLOCKWISE, "Redo (Ctrl+Shift+Z)"),
        (ph::CARET_UP, "Move step up"),
        (ph::CARET_DOWN, "Move step down"),
    ] {
        let (_, at) = icons.iter().find(|(text, _)| text == icon).expect(tip);
        window.leave();
        assert_eq!(window.rest(*at), [tip]);
    }

    // the question after a drop says where the files come from
    window.app.popup = None;
    let from = dir.join("inside").join(LONG);
    window.app.execute(
        &ctx,
        crate::commands::Action::AskDrop {
            placement: None,
            pos: Some(egui::pos2(400., 300.)),
            sources: vec![from.join("file")],
            dest_dir: dir.clone(),
            offer: None,
        },
    );
    window.check("drop");
    window.app.close_drop_menu(None);

    // a job that could not be done keeps its card, and one that has a question is a window
    window.app.popup = None;
    for from in ["nowhere", "."] {
        window.app.ops.submit(OpRequest::Copy {
            sources: vec![dir.join(from).join(&long)],
            dest_dir: dir.join("inside"),
        });
        let start = Instant::now();
        while window.app.ops.jobs().iter().any(|job| {
            !job.state.is_finished() && !matches!(job.state, JobState::AwaitingDecision(_))
        }) {
            assert!(start.elapsed() < Duration::from_secs(60));
            window.frame(0.01, None);
            std::thread::sleep(Duration::from_millis(5));
        }
        window.check(&format!("copy from {from}"));
        assert!(!window.app.ops.jobs().is_empty());
    }
}

/// The message after a drive was ejected doesn't wait for the sidebar.
#[test]
fn a_hidden_sidebar_says_what_became_of_a_drive() {
    const PROFILE: &str = "FILESPACE_TEST_EJECT_HIDDEN";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tooltip_tests::a_hidden_sidebar_says_what_became_of_a_drive",
                "--nocapture",
            ])
            .env(PROFILE, tmp.path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_DATA_HOME", tmp.path().join("data"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("FILESPACE_CONFIG_DIR", tmp.path().join("config/filespace"))
            // (so there is no program that could eject anything)
            .env("PATH", tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(profile.clone()), false);
    crate::ui::install_fonts(&ctx);
    app.apply_config(&ctx);
    app.mounts_refreshed = Some(Instant::now() + Duration::from_secs(3600));
    app.mounts_cache = vec![Mount {
        mount_point: profile.join("stick"),
        device: "none".into(),
        fs_type: "ext4".into(),
        label: "Stick".into(),
        total: 100,
        free: 50,
        removable: true,
    }];
    let mut window = Window::new(&ctx, app);
    window.frame(0.05, None);
    window.press("Eject");
    window.app.cfg.show_sidebar = false;
    let start = Instant::now();
    let messages = |app: &FilespaceApp| {
        let said = app.toasts.iter().map(|toast| &toast.text);
        said.filter(|text| text.starts_with("Could not eject Stick: "))
            .count()
    };
    while messages(&window.app) == 0 {
        assert!(start.elapsed() < Duration::from_secs(60), "no message");
        std::thread::sleep(Duration::from_millis(5));
        window.frame(0.05, None);
    }
    window.frame(0.05, None);
    assert_eq!(messages(&window.app), 1);
}
