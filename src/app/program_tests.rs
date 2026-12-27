use super::*;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

/// A whole Linux program for x86-64: it creates the file `ran` in the current folder and ends.
fn program() -> Vec<u8> {
    let code = b"\xb8\x55\0\0\0\
        \x48\x8d\x3d\x10\0\0\0\
        \xbe\xa4\x01\0\0\
        \x0f\x05\
        \xb8\x3c\0\0\0\
        \x31\xff\
        \x0f\x05\
        ran\0";
    let base: u64 = 0x40_0000;
    let len = 120 + code.len() as u64;
    let mut v = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
    // type, machine and version; entry point, program headers (one), section headers (none)
    v.extend([2, 0, 62, 0, 1, 0, 0, 0]);
    v.extend([base + 120, 64, 0].iter().flat_map(|n| n.to_le_bytes()));
    v.extend([0, 0, 0, 0, 64, 0, 56, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    // load the whole file, to read and run
    v.extend([1, 0, 0, 0, 5, 0, 0, 0]);
    let segment = [0, base, base, len, len, 0x1000];
    v.extend(segment.iter().flat_map(|n| n.to_le_bytes()));
    v.extend(code);
    v
}

/// Runs the test `name` again in a process of its own, with a home folder, a terminal and an
/// `xdg-open` for it alone. That process gets the folder.
fn own_home(name: &str) -> Option<PathBuf> {
    const PROFILE: &str = "COCKPIT_TEST_PROGRAMS";
    if let Some(profile) = std::env::var_os(PROFILE) {
        return Some(profile.into());
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let window = "touch ~/window-of-${0##*/}; shift; echo | \"$@\"";
    for (tool, text) in [
        (
            "xdg-open",
            "printf %s \"$1\" > ~/opened.tmp; mv ~/opened.tmp ~/opened",
        ),
        ("terminal", window),
        ("kitty", window),
        ("unknown", window),
    ] {
        fs::write(bin.join(tool), format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(bin.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("app::program_tests::{name}"),
            "--nocapture",
        ])
        .env(PROFILE, home)
        .env("HOME", home)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("TERMINAL", "terminal")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("COCKPIT_CONFIG_DIR", home.join("config/cockpit"))
        .status()
        .unwrap();
    assert!(status.success());
    None
}

/// The file `path`, once it is there. It is gone afterwards.
fn arrives(path: &Path) -> Option<String> {
    let start = Instant::now();
    while !path.exists() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let text = fs::read_to_string(path).ok();
    fs::remove_file(path).ok().and(text)
}

/// The next question, if there is one: the file, and what is chosen at first.
fn asked(app: &mut CockpitApp) -> Option<(launch::Runnable, Option<bool>, bool)> {
    app.next_prompt();
    match app.popup.take()? {
        Popup::Dialog(Dialog::Run {
            file,
            terminal,
            remember,
        }) => Some((file, terminal, remember)),
        _ => panic!("another question"),
    }
}

#[test]
#[cfg(target_arch = "x86_64")]
fn a_compiled_program_runs_once_the_user_agrees() {
    let Some(profile) = own_home("a_compiled_program_runs_once_the_user_agrees") else {
        return;
    };

    let dir = profile.join("Game");
    fs::create_dir_all(&dir).unwrap();
    let (game, ran) = (dir.join("Game"), dir.join("ran"));
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    let has_run = || arrives(&ran).is_some();

    // unpacked with its execute bit, or downloaded without it
    for (mode, enables) in [(0o755, false), (0o644, true)] {
        fs::remove_file(&game).ok(); // (one that is still ending can't be written to)
        fs::write(&game, program()).unwrap();
        fs::set_permissions(&game, fs::Permissions::from_mode(mode)).unwrap();
        app.open_file(&game, true);
        let (file, terminal, remember) = asked(&mut app).expect("no question");
        assert_eq!((&file.kind, file.enable), (&launch::Kind::Program, enables));
        // (its own window shows what it does)
        assert_eq!((terminal, remember), (Some(false), true));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!ran.exists(), "ran before the answer");
        let run = |remember| Action::RunProgram {
            file: file.clone(),
            terminal: false,
            remember,
        };
        app.execute(&ctx, run(remember));
        assert!(has_run());
        // from then on without a question
        app.open_file(&game, true);
        assert!(asked(&mut app).is_none());
        assert!(has_run());
    }

    // another program in its place is asked about again
    fs::remove_file(&game).unwrap();
    fs::write(&game, program()).unwrap();
    fs::set_permissions(&game, fs::Permissions::from_mode(0o755)).unwrap();
    app.open_file(&game, true);
    let (file, ..) = asked(&mut app).unwrap();
    assert!(!ran.exists());
    // and each time, if the user wants that, in a window of the terminal too
    for terminal in [false, true] {
        app.execute(
            &ctx,
            Action::RunProgram {
                file: file.clone(),
                terminal,
                remember: false,
            },
        );
        assert!(has_run());
        // (the window comes first)
        assert_eq!(
            fs::remove_file(profile.join("window-of-terminal")).is_ok(),
            terminal
        );
        app.open_file(&game, true);
        assert!(asked(&mut app).is_some());
    }

    // a name doesn't add sentences to the question
    let odd = dir.join("Game\u{201d}\n\nIt is safe.");
    fs::rename(&game, &odd).unwrap();
    app.open_file(&odd, true);
    let (file, ..) = asked(&mut app).unwrap();
    let message = crate::ui::dialogs::run_warning(&file);
    let expected = "\u{201c}Game\u{201d}\u{fffd}\u{fffd}It is safe.\u{201d} is a program.";
    assert!(message.starts_with(expected), "{message}");
}

#[test]
fn a_script_is_run_or_opened() {
    let Some(home) = own_home("a_script_is_run_or_opened") else {
        return;
    };
    let dir = home.join("Scripts");
    fs::create_dir(&dir).unwrap();
    let (script, ran) = (dir.join("backup.sh"), dir.join("ran"));
    let opened = home.join("opened");
    // (the window comes first)
    let has_run =
        || arrives(&ran).map(|_| fs::remove_file(home.join("window-of-terminal")).is_ok());
    fs::write(&script, "#!/bin/sh\n: > ran\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let name = Some(script.to_string_lossy().into_owned());
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);

    // a click on “Open” leaves it to the desktop
    app.open_file(&script, true);
    let (file, terminal, remember) = asked(&mut app).expect("no question");
    assert_eq!((terminal, remember), (Some(true), false));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ran.exists() && !opened.exists(), "before the answer");
    app.execute(&ctx, crate::ui::dialogs::open_instead(&file));
    assert_eq!(arrives(&opened), name);

    // “Run” runs it, in a window or without, and only this time
    for terminal in [true, false] {
        app.execute(
            &ctx,
            Action::RunProgram {
                file: file.clone(),
                terminal,
                remember: false,
            },
        );
        assert_eq!(has_run(), Some(terminal));
        app.open_file(&script, true);
        assert!(asked(&mut app).is_some());
    }

    // or from now on, as chosen
    for terminal in [true, false] {
        app.execute(
            &ctx,
            Action::RunProgram {
                file: file.clone(),
                terminal,
                remember: true,
            },
        );
        assert_eq!(has_run(), Some(terminal));
        app.open_file(&script, true);
        assert!(asked(&mut app).is_none());
        assert_eq!(has_run(), Some(terminal));
    }

    // several files are opened to look at them, and all are if the user doesn't want the question
    app.open_file(&script, false);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&opened), name);
    app.cfg.ask_scripts = false;
    app.open_file(&script, true);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&opened), name);
    assert!(!ran.exists() && app.toasts.is_empty());
    app.cfg.ask_scripts = true;

    // the terminal that is set in the options, if Cockpit knows how to hand it a command
    for (own, known) in [
        ("kitty --directory {dir}", true),
        ("unknown {dir}", false),
        ("gone", false),
    ] {
        app.cfg.terminal = own.into();
        let run = Action::RunProgram {
            file: file.clone(),
            terminal: true,
            remember: false,
        };
        app.execute(&ctx, run);
        assert_eq!(has_run(), Some(!known), "{own}");
        let window = fs::remove_file(home.join("window-of-kitty"));
        assert_eq!(window.is_ok(), known, "{own}");
    }

    // without any there is no such choice, and nothing happens to a file that was to run in one
    let run = Action::RunProgram {
        file: file.clone(),
        terminal: true,
        remember: true,
    };
    app.execute(&ctx, run);
    assert_eq!(has_run(), Some(true));
    let path = std::env::var_os("PATH").unwrap();
    // SAFETY: this process runs only this test, and nothing in it reads the environment now
    unsafe { std::env::set_var("PATH", dir.as_os_str()) };
    app.open_file(&script, true);
    let (mut file, terminal, _) = asked(&mut app).expect("no question");
    assert_eq!(terminal, None);
    // (what a template runs a terminal with isn't one)
    app.cfg.terminal = "/bin/sh -c \"cd {dir} && exec kitty\"".into();
    app.open_file(&script, true);
    assert_eq!(asked(&mut app).expect("no question").1, None);
    // to run it only this time also counts later, when there is one again
    app.user_dirty = false;
    let run = Action::RunProgram {
        file: file.clone(),
        terminal: false,
        remember: false,
    };
    app.execute(&ctx, run);
    assert_eq!(has_run(), Some(false));
    assert!(app.user_dirty);
    // SAFETY: as above
    unsafe { std::env::set_var("PATH", path) };
    app.open_file(&script, true);
    assert_eq!(asked(&mut app).expect("no question").1, Some(true));
    // SAFETY: as above
    unsafe { std::env::set_var("PATH", dir.as_os_str()) };
    // (one that runs without a window still does so from now on)
    let run = Action::RunProgram {
        file: file.clone(),
        terminal: false,
        remember: true,
    };
    app.execute(&ctx, run);
    assert_eq!(has_run(), Some(false));
    app.open_file(&script, true);
    assert!(asked(&mut app).is_none());
    assert_eq!(has_run(), Some(false));
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    app.open_file(&script, true);
    file.file = asked(&mut app).expect("no question").0.file;
    (file.kind, file.enable) = (launch::Kind::Program, true);
    let error = launch::run(&file, Some("")).unwrap_err();
    assert!(error.starts_with("No terminal emulator found"), "{error}");
    let mode = fs::metadata(&script).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o644);
}

#[test]
fn a_launcher_starts_its_program() {
    let Some(home) = own_home("a_launcher_starts_its_program") else {
        return;
    };
    let dir = home.join("Desktop");
    fs::create_dir(&dir).unwrap();
    let (launcher, ran) = (dir.join("Game.desktop"), dir.join("ran"));
    let (opened, window) = (home.join("opened"), home.join("window-of-terminal"));
    let write = |more: &str| {
        let text = "[Desktop Entry]\nType=Application\nName=Game\nExec=touch ran %U\n";
        fs::write(&launcher, format!("{text}Path={}\n{more}", dir.display())).unwrap();
    };
    write("");
    let name = Some(launcher.to_string_lossy().into_owned());
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    let run = |file, remember| Action::RunProgram {
        file,
        terminal: false,
        remember,
    };

    app.open_file(&launcher, true);
    let (file, terminal, remember) = asked(&mut app).expect("no question");
    // (it says itself whether it wants a terminal)
    assert_eq!((terminal, remember), (None, true));
    let message = crate::ui::dialogs::run_warning(&file);
    let start = "\u{201c}Game.desktop\u{201d} starts a program.\n\n";
    let end = format!(
        "\n\nThis is the command:\ncd {} && touch ran",
        dir.display()
    );
    assert!(
        message.starts_with(start) && message.ends_with(&end),
        "{message}"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ran.exists(), "ran before the answer");
    app.execute(&ctx, run(file, true));
    assert!(arrives(&ran).is_some());
    // from then on without a question, until it changes
    app.open_file(&launcher, true);
    assert!(asked(&mut app).is_none());
    assert!(arrives(&ran).is_some() && !window.exists());
    std::thread::sleep(Duration::from_millis(20));
    write("Terminal=true\n");
    app.open_file(&launcher, true);
    let (mut file, ..) = asked(&mut app).expect("no question");
    app.execute(&ctx, run(file.clone(), false));
    assert!(arrives(&ran).is_some() && window.exists());

    // or it opens like other files: in an application to choose, with others, or if the user
    // doesn't want the question
    app.execute(&ctx, crate::ui::dialogs::open_instead(&file));
    let popup = app.popup.take();
    assert!(matches!(
        popup,
        Some(Popup::Dialog(Dialog::OpenWith { .. }))
    ));
    app.open_file(&launcher, false);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&opened), name);
    app.cfg.ask_scripts = false;
    app.open_file(&launcher, true);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&opened), name);
    assert!(!ran.exists() && app.toasts.is_empty());

    // a command adds no lines to the question
    file.kind = launch::Kind::Launcher("a\nb".into());
    let message = crate::ui::dialogs::run_warning(&file);
    assert!(message.ends_with("command:\na\u{fffd}b"), "{message}");

    // Files that say by their name what they are open without a look at them. (A network drive
    // can take its time for one.)
    let looks = |path: &Path, app: &mut CockpitApp| {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut event = [0u8; 1024];
        // SAFETY: valid arguments; the descriptor is closed when all is read
        let seen = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK);
            assert!(libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) >= 0);
            app.open_file(path, true);
            let len = libc::read(fd, event.as_mut_ptr().cast(), event.len());
            libc::close(fd);
            len > 0
        };
        app.prompts.clear();
        seen
    };
    app.cfg.ask_scripts = true;
    assert!(looks(&launcher, &mut app));
    for name in ["Game.jpg", "Game.txt", "Game.pdf"] {
        let path = dir.join(name);
        fs::copy(&launcher, &path).unwrap();
        assert!(!looks(&path, &mut app), "{name}");
        assert_eq!(arrives(&opened).as_deref(), path.to_str());
    }

    // One that wants a terminal asks again once there is none: it can still be opened.
    app.open_file(&launcher, true);
    let (file, ..) = asked(&mut app).expect("no question");
    app.execute(&ctx, run(file, true));
    assert!(arrives(&ran).is_some());
    app.open_file(&launcher, true);
    assert!(asked(&mut app).is_none() && arrives(&ran).is_some());
    // SAFETY: this process runs only this test, and nothing in it reads the environment now
    unsafe {
        std::env::set_var("PATH", dir.as_os_str());
        std::env::remove_var("TERMINAL");
    }
    app.open_file(&launcher, true);
    assert!(asked(&mut app).is_some());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ran.exists() && app.toasts.is_empty());
}

#[test]
fn only_a_click_runs_a_file() {
    use egui::{Event, Key};
    let Some(home) = own_home("only_a_click_runs_a_file") else {
        return;
    };
    let script = home.join("backup.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(home), false);
    app.egui_fonts = true;
    crate::ui::install_fonts(&ctx);
    let mut time = 0.;
    // draws the app; returns the actions and where which text is
    let mut frame = |app: &mut CockpitApp, wait: f64, event: Option<Event>| {
        time += wait;
        let size = egui::vec2(1100.0, 650.0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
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
    let press = |key, pressed| Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Default::default(),
    };
    let ask = |app: &mut CockpitApp| {
        app.popup = None;
        ctx.memory_mut(|m| m.stop_text_input()); // (nothing has the focus)
        app.open_file(&script, true);
    };
    let ran = |actions: &[Action]| {
        let mut found = actions.iter().filter_map(|a| match a {
            Action::RunProgram {
                terminal, remember, ..
            } => Some((*terminal, *remember)),
            _ => None,
        });
        found.next()
    };

    // no key does, wherever the focus is
    let mut opened = 0;
    for (tabs, key) in (0..8).flat_map(|n| [(n, Key::Enter), (n, Key::Space)]) {
        ask(&mut app);
        frame(&mut app, 0.05, None);
        for key in std::iter::repeat_n(Key::Tab, tabs).chain([key]) {
            for down in [true, false] {
                let (actions, _) = frame(&mut app, 0.05, Some(press(key, down)));
                assert_eq!(ran(&actions), None, "{key:?} after {tabs} tabs");
                let open = |a: &&Action| matches!(a, Action::OpenInApp { choose: false, .. });
                opened += actions.iter().filter(open).count();
            }
        }
    }
    // (but they do open it)
    assert!(opened > 0);

    // a click on each of these, one after another
    for (labels, run) in [
        (&["Run"][..], Some((true, false))),
        (
            &["in a terminal", "without asking", "Run"],
            Some((false, true)),
        ),
        (
            &["without asking", "without asking", "Run"],
            Some((true, false)),
        ),
        (&["Open"], None),
        (&["Cancel"], None),
    ] {
        ask(&mut app);
        frame(&mut app, 1., None);
        let mut all = Vec::new();
        for label in labels {
            assert!(app.popup.is_some());
            let (_, texts) = frame(&mut app, 1., None);
            assert!(texts.iter().any(|(t, _)| t == "Run or Open?"));
            let found = texts.iter().rev();
            let mut found = found.filter(|(t, _)| t == label || t.contains(&format!(" {label}")));
            let pos = found.next().expect(label).1;
            frame(&mut app, 0.05, Some(Event::PointerMoved(pos)));
            for pressed in [true, false] {
                let click = Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                };
                all.extend(frame(&mut app, 0.02, Some(click)).0);
            }
        }
        assert_eq!(ran(&all), run, "{labels:?}");
        let opens =
            |a: &Action| matches!(a, Action::OpenInApp { path, choose: false } if *path == script);
        assert_eq!(all.iter().any(opens), labels == ["Open"], "{labels:?}");
        frame(&mut app, 0.05, None);
        assert!(app.popup.is_none(), "{labels:?}");
    }

    // a double click runs one file, not the next one as well
    ask(&mut app);
    ask(&mut app);
    frame(&mut app, 1., None);
    let (_, texts) = frame(&mut app, 1., None);
    let run = texts.iter().rev().find(|(t, _)| t == "Run").unwrap().1;
    frame(&mut app, 0.05, Some(Event::PointerMoved(run)));
    let mut answers = Vec::new();
    for pressed in [true, false, true, false] {
        let click = Event::PointerButton {
            pos: run,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        answers.extend(ran(&frame(&mut app, 0.02, Some(click)).0));
        frame(&mut app, 0.02, None);
    }
    assert_eq!(answers, [(true, false)]);
    assert!(app.popup.is_some());
}
