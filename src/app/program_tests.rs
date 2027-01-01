use super::*;
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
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

/// Runs the test `name` again in a process of its own, with a home folder, terminals, an `xdg-open`
/// and applications for it alone. That process gets the folder.
fn own_home(name: &str) -> Option<PathBuf> {
    own_home_on("GNOME", name)
}

fn own_home_on(desktop: &str, name: &str) -> Option<PathBuf> {
    const PROFILE: &str = "FILESPACE_TEST_PROGRAMS";
    if let Some(profile) = std::env::var_os(PROFILE) {
        return Some(profile.into());
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let opened = "me=${0##*/}; printf %s \"$1\" > ~/$me.tmp; mv ~/$me.tmp ~/opened-by-$me";
    let window = "touch ~/window-of-${0##*/}; shift; echo | \"$@\"";
    // (it takes the last line of a file without a name for its type)
    let content = "[ -e ~/slow ] && exec sleep 9; [ \"$1\" = info ] && [ -e ~/content-type ] && \
                   case $5 in /proc/*) echo \"standard::content-type: $(tail -n 1 $5)\" ;; \
                   *) cat ~/content-type ;; esac";
    // (the first one that is asked while `slow-types` is there waits until `held` is gone)
    let usual = "echo $3 >> ~/asked-types; mv ~/slow-types ~/held 2> /dev/null && \
                 while [ -e ~/held ]; do sleep 0.02; done; \
                 case $3 in text/csv|x/two|x/last|application/x-log) echo ide.desktop ;; \
                 text/*) echo vi.desktop ;; x/fails) exit 4 ;; esac";
    // (what it prints if it fails doesn't show in its exit code)
    // (nor does it see what another program has open)
    let magic = "case $5 in /proc/*) ;; *) kind=$(head -c 3 \"$5\") ;; esac; \
                 case $kind in PNG|SVG) echo image/png ;; *) echo cannot open a/b ;; esac";
    for (tool, text) in [
        ("xdg-open", opened),
        ("gio", content),
        ("xdg-mime", usual),
        ("file", magic),
        ("viewer", opened),
        ("editor", opened),
        ("ide", opened),
        ("another", opened),
        ("vi", opened),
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
        .env("XDG_CURRENT_DESKTOP", desktop)
        .env_remove("DESKTOP_SESSION")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        // (no applications but those of a test)
        .env("XDG_DATA_DIRS", home.join("none"))
        .env("XDG_CONFIG_DIRS", home.join("none"))
        .env("FILESPACE_CONFIG_DIR", home.join("config/filespace"))
        .status()
        .unwrap();
    assert!(status.success());
    None
}

/// The file `path`, once it is there. It is gone afterwards.
fn arrives(path: &Path) -> Option<String> {
    String::from_utf8(arrives_raw(path)?).ok()
}

fn arrives_raw(path: &Path) -> Option<Vec<u8>> {
    let start = Instant::now();
    while !path.exists() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let text = fs::read(path).ok();
    fs::remove_file(path).ok().and(text)
}

/// The next question, if there is one: the file, and what is chosen at first.
fn asked(app: &mut FilespaceApp) -> Option<(launch::Runnable, Option<bool>, bool)> {
    app.next_prompt();
    match app.popup.take()? {
        Popup::Dialog(Dialog::Run {
            file,
            terminal,
            remember,
            ..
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
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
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
    // (Filespace looks for the application itself there)
    let Some(home) = own_home_on("sway", "a_script_is_run_or_opened") else {
        return;
    };
    let dir = home.join("Scripts");
    fs::create_dir(&dir).unwrap();
    let (script, ran) = (dir.join("backup.sh"), dir.join("ran"));
    let opened = |by: &str| arrives(&home.join(format!("opened-by-{by}")));
    // (the window comes first)
    let has_run =
        || arrives(&ran).map(|_| fs::remove_file(home.join("window-of-terminal")).is_ok());
    fs::write(&script, "#!/bin/sh\n: > ran\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let name = Some(script.to_string_lossy().into_owned());
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);

    app.open_file(&script, true);
    let (file, terminal, remember) = asked(&mut app).expect("no question");
    assert_eq!((terminal, remember), (Some(true), false));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ran.exists(), "ran before the answer");

    // “Open” opens it in what the user has for scripts, or else in the text editor, and notices
    // each change of that
    let (apps, mime) = (home.join("data/applications"), home.join("data/mime"));
    fs::create_dir_all(apps.join("own")).unwrap();
    fs::create_dir(&mime).unwrap();
    let list =
        |defaults: &str| format!("[Default Applications]\n{defaults}text/plain=editor.desktop\n");
    let entry = |by: &str| format!("[Desktop Entry]\nType=Application\nName={by}\nExec={by} %f\n");
    let choice = home.join("config/mimeapps.list");
    let (editor, ide) = (apps.join("editor.desktop"), apps.join("ide.desktop"));
    let chosen = "text/x-shellscript=own-new.desktop;ide.desktop\n";
    fs::write(&choice, list(chosen)).unwrap();
    for (changed, text, by) in [
        (&editor, entry("editor"), "editor"),
        // (the type has another name)
        (&ide, entry("ide"), "editor"),
        (
            &mime.join("aliases"),
            "text/x-sh text/x-shellscript\n".into(),
            "ide",
        ),
        (&ide, entry("editor"), "editor"),
        (&apps.join("own/new.desktop"), entry("ide"), "ide"),
        (&choice, list(""), "editor"),
    ] {
        fs::write(changed, text).unwrap();
        app.execute(&ctx, crate::ui::dialogs::open_instead(&file));
        assert_eq!(opened(by), name, "{by}, {}", changed.display());
    }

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
    let other = dir.join("tool.tcl"); // (its type is not one of text)
    fs::copy(&script, &other).unwrap();
    for script in [&script, &other] {
        app.open_file(script, false);
        assert!(asked(&mut app).is_none());
        assert_eq!(opened("editor").as_deref(), script.to_str());
    }
    app.cfg.ask_scripts = false;
    app.open_file(&script, true);
    assert!(asked(&mut app).is_none());
    assert_eq!(opened("editor"), name);
    assert!(!ran.exists() && app.toasts.is_empty());
    app.cfg.ask_scripts = true;

    // the terminal that is set in the options, if Filespace knows how to hand it a command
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
fn files_open_in_their_application_on_every_desktop() {
    // (Filespace looks for the application itself where `xdg-open` can't)
    let desktops = [
        ("Workspace", true),
        ("sway", true),
        ("COSMIC", true),
        ("COSMIC:GNOME", true),
        ("", true),
        ("GNOME", false),
        ("ubuntu:GNOME", false),
        ("KDE", false),
        ("XFCE", false),
        ("X-Cinnamon", false),
        ("MATE", false),
        ("LXQt", false),
    ];
    let name = "files_open_in_their_application_on_every_desktop";
    let Some(home) = desktops.iter().find_map(|(on, _)| own_home_on(on, name)) else {
        return;
    };
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap();
    let own = desktops.contains(&(&*desktop, true));
    let apps = home.join("data/applications");
    fs::create_dir_all(&apps).unwrap();
    for (name, more) in [
        ("editor", ""),
        (
            "ide",
            "MimeType=text/csv;text/x-log;text/vnd.trolltech.linguist;x/two;\n",
        ),
        (
            "another",
            "MimeType=text/csv;application/x-log;text/x-diary;x/note;x/one;x/right;image/x-old;\n",
        ),
        ("vi", "MimeType=text/rust;text/x-log;\nTerminal=true\n"),
        // (the user chose it, but its program is no longer there)
        ("removed", "MimeType=text/csv;\n"),
        ("viewer", "MimeType=image/png;image/x-old;\n"),
    ] {
        let entry = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={name} %f\n");
        fs::write(apps.join(format!("{name}.desktop")), entry + more).unwrap();
    }
    let list = "[Default Applications]\ntext/plain=editor.desktop\nx/diary=ide.desktop\n\
                text/x-python3=ide.desktop\ntext/csv=removed.desktop\n\
                [Removed Associations]\nx/old=another.desktop\n";
    fs::write(apps.join("mimeapps.list"), list).unwrap();
    let (mime, names) = (
        home.join("data/mime"),
        "x/diary text/x-diary\nx/note text/x-note\napplication/x-log text/x-log\n\
         x/one x/real\nx/two x/real\nx/left x/right\nx/right x/left\n",
    );
    fs::create_dir(&mime).unwrap();
    fs::write(mime.join("aliases"), names).unwrap();
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx, Some(home.clone()), false);

    // (scripts open, too, without the question)
    app.cfg.ask_scripts = false;
    let file = |name: &str, content: &str| {
        let path = home.join(name);
        fs::write(&path, content).unwrap();
        if content.starts_with("#!") {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    };
    let pair = file("pair", "one");
    // (these two are in Latin-1)
    let level = file("level", "");
    fs::write(&level, b"[M\xe4rz]\nx/scene").unwrap();
    let old = home.join(OsStr::from_bytes(b"M\xe4rz"));
    fs::write(&old, "a,b").unwrap();
    let odd = home.join("a\n  standard::content-type: x");
    fs::create_dir(&odd).unwrap();
    let odd = odd.join("fake");
    fs::write(&odd, "a,b").unwrap();
    let files = [
        // the usual editor instead of the one for the terminal, which says that it is for this
        (file("main.rs", "fn"), "text/rust", "editor"),
        // of several, the one that other programs take, or else the first
        (file("table", "a,b"), "text/csv", "ide"),
        (file("log", "one"), "text/x-log", "another"),
        // TypeScript, and the translation that the desktops take it for
        (
            file("app.ts", "import"),
            "text/vnd.trolltech.linguist",
            "editor",
        ),
        (file("de.ts", "<?xml"), "text/vnd.trolltech.linguist", "ide"),
        // the user or the application calls the type by its other name
        (file("diary", "one"), "text/x-diary", "ide"),
        (file("note", "one"), "text/x-note", "another"),
        (pair.clone(), "x/real", "ide"),
        (file("key", "one"), "x/left", "another"),
        (file("tool", "#!python3"), "text/x-python3", "ide"),
        // copies and scripts with a name for which there is no application: by what is in them
        (
            file("notes.bak", "text/plain"),
            "application/x-trash",
            "editor",
        ),
        (file("table~", "text/csv"), "application/x-trash", "ide"),
        (
            file("setup.bin", "#!sh\ntext/x-sh"),
            "application/octet-stream",
            "editor",
        ),
        // (not with one that the user has removed for the first type)
        (file("photo.old", "image/x-old"), "x/old", "viewer"),
        // a text with a type of its own, for which there is no application
        (level, "x/scene", "editor"),
        // names that aren't in UTF-8, or look like a line of what `gio` prints
        (old, "text/csv", "ide"),
        (odd, "text/csv", "ide"),
        // known by its name or its first line, without `gio`
        (file("notes.txt", ""), "", "editor"),
        (file("update.bin", "#!sh\n\0"), "", "editor"),
        // or by what `file` says about it
        (file("photo", "PNG\0"), "", "viewer"),
        (file("photo.png~", "PNG\0"), "", "viewer"),
        // (also if there is no application for its name)
        (file("photo.tgz", "PNG\0"), "", "viewer"),
        // (which knows more kinds of text)
        (file("drawing", "SVG"), "", "viewer"),
    ];
    // (it only begins like a text)
    let model = file("model.xyz", &("a".repeat(2880) + "\0\nx/model"));
    let content_type = home.join("content-type");
    let opened = |by: &str| arrives(&home.join(format!("opened-by-{by}")));
    for (path, content, by) in &files {
        let info = format!("\n  standard::content-type: {content}\n");
        let info = [
            b"local path: ",
            path.as_os_str().as_bytes(),
            info.as_bytes(),
        ]
        .concat();
        let _ = fs::remove_file(&content_type);
        if !content.is_empty() {
            fs::write(&content_type, info).unwrap();
        }
        app.open_file(path, true);
        let by = if own { by } else { "xdg-open" };
        // (an application gets the path as it is, and a desktop an address if it isn't in UTF-8)
        let mut target = path.as_os_str().to_owned();
        if !own && path.to_str().is_none() {
            target = crate::fs::clipboard::path_to_uri(path).into();
        }
        let opened = arrives_raw(&home.join(format!("opened-by-{by}")));
        assert_eq!(opened, Some(target.into_vec()), "{by}, {path:?}, {desktop}");
    }
    // (`xdg-mime` takes its time. If there are several, it only gets the names that they use.)
    let asked = fs::read_to_string(home.join("asked-types")).unwrap_or_default();
    let several = ["text/csv", "text/x-log", "x/one", "x/two"];
    let none = [
        "application/x-trash",
        "application/octet-stream",
        "x/old",
        "x/scene",
        "application/x-compressed",
    ];
    let expected = [several.as_slice(), &none].concat();
    let expected = if own { expected } else { vec![] };
    assert_eq!(asked.lines().collect::<Vec<_>>(), expected, "{desktop}");
    // If it has no answer in time for one name, it isn't asked for the others. (One of the desktops
    // is enough for what takes its time.)
    if desktop == "Workspace" {
        fs::write(home.join("slow-types"), "").unwrap();
        fs::write(&content_type, "standard::content-type: x/real\n").unwrap();
        // (what is known is read again)
        fs::write(mime.join("aliases"), names).unwrap();
        app.open_file(&pair, true);
        assert_eq!(opened("another").as_deref(), pair.to_str());
        let more = fs::read_to_string(home.join("asked-types")).unwrap();
        assert_eq!(more.strip_prefix(&asked), Some("x/one\n"));
        fs::remove_file(&content_type).unwrap();
    }
    // Without an application for it, the user chooses one. Several files at once just say so.
    fs::write(&content_type, "standard::content-type: x/model\n").unwrap();
    for alone in [true, false] {
        app.open_file(&model, alone);
        if !own {
            assert_eq!(opened("xdg-open").as_deref(), model.to_str());
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            app.next_prompt();
            if !own || app.popup.is_some() || !app.toasts.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let chooses = match app.popup.take() {
            Some(Popup::Dialog(Dialog::OpenWith {
                paths, show_all, ..
            })) => paths == [model.clone()] && show_all,
            _ => false,
        };
        assert_eq!(chooses, own && alone, "{desktop}");
        assert_eq!(app.toasts.len(), usize::from(own && !alone), "{desktop}");
        app.toasts.clear();
    }
    // The window doesn't wait for the programs that are asked.
    if own && desktop != "Workspace" {
        return;
    }
    fs::write(home.join("slow"), "").unwrap();
    let quick = (0..3).any(|_| {
        let start = Instant::now();
        app.open_file(&files[0].0, true);
        let took = start.elapsed();
        assert!(opened(if own { "editor" } else { "xdg-open" }).is_some());
        took < Duration::from_millis(500)
    });
    assert!(quick, "{desktop}");
}

#[test]
fn a_launcher_starts_its_program() {
    let Some(home) = own_home("a_launcher_starts_its_program") else {
        return;
    };
    let dir = home.join("Desktop");
    fs::create_dir(&dir).unwrap();
    let (launcher, ran) = (dir.join("Game.desktop"), dir.join("ran"));
    let (opened, edited) = (
        home.join("opened-by-xdg-open"),
        home.join("opened-by-editor"),
    );
    let window = home.join("window-of-terminal");
    let editor = "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor %f\n\
                  MimeType=text/plain;\n";
    fs::create_dir_all(home.join("data/applications")).unwrap();
    fs::write(home.join("data/applications/editor.desktop"), editor).unwrap();
    // (Xfce has such an application, which adds launchers to the panel)
    let panel = "[Desktop Entry]\nType=Application\nName=Panel\nExec=another %u\n\
                 NoDisplay=true\nMimeType=application/x-desktop;\n";
    fs::write(home.join("data/applications/panel.desktop"), panel).unwrap();
    let known = "standard::content-type: application/x-desktop";
    fs::write(home.join("content-type"), known).unwrap();
    let write = |more: &str| {
        let text = "[Desktop Entry]\nType=Application\nName=Game\nExec=touch ran %U\n";
        fs::write(&launcher, format!("{text}Path={}\n{more}", dir.display())).unwrap();
    };
    write("");
    let name = Some(launcher.to_string_lossy().into_owned());
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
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

    // Or it opens like other files: in an application to choose, with others, or if the user
    // doesn't want the question. The desktop doesn't get it, as that could start it.
    app.execute(&ctx, crate::ui::dialogs::open_instead(&file));
    let popup = app.popup.take();
    assert!(matches!(
        popup,
        Some(Popup::Dialog(Dialog::OpenWith { .. }))
    ));
    app.open_file(&launcher, false);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&edited), name);
    app.cfg.ask_scripts = false;
    app.open_file(&launcher, true);
    assert!(asked(&mut app).is_none());
    assert_eq!(arrives(&edited), name);
    app.cfg.ask_scripts = true;
    // so does one whose command can't be shown
    let text = fs::read(&launcher).unwrap();
    let long = String::from_utf8_lossy(&text).replace(" %U", &" ran".repeat(2000));
    let big = [&b"# more\n".repeat(150_000)[..], &text].concat();
    let hidden = [&text[..], b"Hidden=true\n"].concat();
    let bus = b"[Desktop Entry]\nType=Application\nName=Bus\nDBusActivatable=true\n";
    let indented = String::from_utf8_lossy(&hidden).replace("Exec", " \tExec");
    for (name, text) in [
        ("long.desktop", long.into_bytes()),
        // (the last line is what `gio` says about one without a name, see `own_home`)
        (
            "typed.desktop",
            [&hidden[..], b"application/x-desktop\n"].concat(),
        ),
        ("hidden.desktop", hidden),
        ("indented.desktop", indented.into_bytes()),
        ("latin.desktop", [&text[..], b"Comment=\xfc\n"].concat()),
        // (one that starts it in another way than with a command)
        ("org.example.Bus.desktop", bus.to_vec()),
        ("LOUD.DESKTOP", text.clone()),
        (".desktop", text.clone()),
        ("closed.desktop", text),
    ] {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        if name == "closed.desktop" {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        app.open_file(&path, true);
        assert!(asked(&mut app).is_none(), "{name}");
        assert_eq!(arrives(&edited).as_deref(), path.to_str());
    }
    // one that is too large to be read says so, and opens if the user doesn't want the question
    let path = dir.join("big.desktop");
    fs::write(&path, big).unwrap();
    app.open_file(&path, true);
    assert!(asked(&mut app).is_none() && app.toasts.len() == 1);
    app.toasts.clear();
    app.open_file(&path, false);
    assert_eq!(arrives(&edited).as_deref(), path.to_str());
    // a link to a website can't start anything
    let link = dir.join("Site.desktop");
    fs::write(
        &link,
        "[Desktop Entry]\nType=Link\nURL=https://example.org/Exec\n",
    )
    .unwrap();
    app.open_file(&link, true);
    assert_eq!(arrives(&opened).as_deref(), link.to_str());
    assert!(!ran.exists() && app.toasts.is_empty());

    // a command adds no lines to the question, and hides nothing
    let unseen = "\n\u{ad}\u{34f}\u{61c}\u{115f}\u{1160}\u{17b4}\u{17b5}\u{180e}\u{200b}\u{200f}\
                  \u{2028}\u{202e}\u{2060}\u{206f}\u{2800}\u{3164}\u{feff}\u{ffa0}\u{fff9}\u{fffb}\
                  \u{1bca0}\u{1d173}\u{1d17a}\u{e0001}\u{e0020}\u{e007f}";
    let seen = " \u{fc}\u{2010}\u{2030}\u{fffc}\u{2764}\u{fe0f}";
    file.kind = launch::Kind::Launcher(format!("a{unseen}{seen}"));
    let message = crate::ui::dialogs::run_warning(&file);
    let shown = "\u{fffd}".repeat(unseen.chars().count());
    let shown = format!("command:\na{shown}{seen}");
    assert!(message.ends_with(&shown), "{message}");

    // Files that say by their name what they are open without a look at them. (A network drive
    // can take its time for one.)
    let looks = |path: &Path, app: &mut FilespaceApp| {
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
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(home), false);
    app.egui_fonts = true;
    crate::ui::install_fonts(&ctx);
    let mut time = 0.;
    // draws the app; returns the actions and where which text is
    let mut frame = |app: &mut FilespaceApp, wait: f64, event: Option<Event>| {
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
                // (without the no-break spaces of `dialogs::no_lone_word`)
                Some((t.galley.text().replace('\u{a0}', " "), center))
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
    let ask = |app: &mut FilespaceApp| {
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

    // a question with a long text begins at its start, wherever the one before was left, also if
    // it is the same one
    let mut starts = Vec::new();
    for name in ["one", "two", "two"] {
        let launcher = script.with_file_name(format!("{name}.desktop"));
        let text = "[Desktop Entry]\nType=Application\nName=Game\nExec=";
        fs::write(&launcher, format!("{text}{name}{}\n", " word".repeat(900))).unwrap();
        app.popup = None;
        app.open_file(&launcher, true);
        let mut place = |event| {
            let (_, texts) = frame(&mut app, 1., event);
            let mut texts = texts
                .iter()
                .filter(|(t, _)| t.contains("starts a program."));
            texts.next().map(|(_, at)| at.y)
        };
        let over = Event::PointerMoved(egui::pos2(550., 325.));
        for event in [None, None, Some(over)] {
            place(event);
        }
        let start = place(None).expect("no question");
        starts.push(start);
        place(Some(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0., -300.),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        }));
        let there = (0..5).filter_map(|_| place(None)).last().unwrap();
        assert!(there < start - 200., "not scrolled");
    }
    assert!(starts.iter().all(|start| *start == starts[0]), "{starts:?}");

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

fn put_pipe(home: &Path, at: &Path) {
    let other = home.join("pipe");
    let name = std::ffi::CString::new(other.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fs::rename(other, at).unwrap();
}

/// The other end of a pipe once somebody is there, which lets them go when it is dropped.
fn somebody_at(pipe: &Path, most: Duration) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let start = Instant::now();
    loop {
        let mut end = fs::File::options();
        let end = end.write(true).custom_flags(libc::O_NONBLOCK).open(pipe);
        if end.is_ok() || start.elapsed() > most {
            return end.ok();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Two wait for the first list. Once one has read it, the other one can do with that as well.
#[test]
fn the_first_list_of_applications_is_enough_for_all_who_wait() {
    let Some(home) = own_home("the_first_list_of_applications_is_enough_for_all_who_wait") else {
        return;
    };
    let apps = home.join("data/applications");
    fs::create_dir_all(&apps).unwrap();
    let entry = "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor %f\n";
    fs::write(apps.join("editor.desktop"), entry).unwrap();
    let pipe = apps.join("pipe.desktop");
    let long = Duration::from_secs(30);
    // the drive with one of the entries is gone, and is so again when the second one looks
    put_pipe(&home, &pipe);
    let wait = || {
        std::thread::spawn(|| {
            launch::refresh_apps();
            launch::all_apps().len()
        })
    };
    let first = wait();
    let hold = somebody_at(&pipe, long).unwrap();
    let second = wait();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!second.is_finished());
    put_pipe(&home, &pipe);
    drop(hold);
    assert_eq!(first.join().unwrap(), 1);
    let start = Instant::now();
    let hold = somebody_at(&pipe, long).unwrap();
    while !second.is_finished() {
        assert!(start.elapsed() < long);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(second.join().unwrap(), 1);
    drop(hold);
}

#[test]
fn nobody_gets_a_list_of_applications_that_is_too_old() {
    let Some(home) = own_home("nobody_gets_a_list_of_applications_that_is_too_old") else {
        return;
    };
    let apps = home.join("data/applications");
    fs::create_dir_all(&apps).unwrap();
    let entry = apps.join("editor.desktop");
    let install = |name: &str| {
        let text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec=editor %f\n");
        fs::write(&entry, text).unwrap();
    };
    let known = |name: &str| launch::all_apps().iter().any(|app| app.name == name);
    // Behind that entry comes a pipe. Whoever reads the entries stays there until it is let go.
    let pipe = apps.join("pipe.desktop");
    let put_pipe = || put_pipe(&home, &pipe);
    let somebody = |most: Duration| somebody_at(&pipe, most);
    let (long, moment) = (Duration::from_secs(30), Duration::from_millis(500));
    for (start, in_between) in [(true, true), (false, true), (false, false)] {
        install("Old");
        put_pipe();
        let found = std::thread::scope(|scope| {
            let first = scope.spawn(launch::refresh_apps);
            let hold = somebody(long);
            // The first one has read the old entry. Now there is a new one, and a second one looks.
            install("Newer");
            if in_between {
                put_pipe();
            } else {
                fs::remove_file(&pipe).unwrap();
            }
            let second = scope.spawn(|| {
                // (at the start there is no list yet, so whoever asks for it reads it)
                if !start {
                    launch::refresh_apps();
                }
                known("Newer")
            });
            // If they could read at the same time, the first one would be done while the second one
            // reads, or after it. (Otherwise the second one doesn't get to the pipe in that time.)
            let start = Instant::now();
            let hold_too = in_between.then(|| somebody(moment)).flatten();
            while !second.is_finished() && start.elapsed() < moment && !in_between {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(hold);
            first.join().unwrap();
            if in_between {
                drop(hold_too.or_else(|| somebody(long)));
            }
            second.join().unwrap() && known("Newer")
        });
        assert!(found, "at the start: {start}, in between: {in_between}");
    }
    // two changes right after each other can have the same time
    let time = entry.metadata().unwrap().modified().unwrap();
    install("Newest");
    let entry = fs::File::options().write(true).open(&entry).unwrap();
    entry.set_modified(time).unwrap();
    launch::refresh_apps();
    assert!(known("Newest"));
    // The drive with one of them is gone. The last list has to do, until it is back.
    put_pipe();
    let start = Instant::now();
    for _ in 0..2 {
        launch::refresh_apps();
        assert!(known("Newest") && start.elapsed() < long);
    }
    install("Last");
    let end = somebody(long).unwrap();
    fs::remove_file(&pipe).unwrap();
    drop(end);
    while !known("Last") {
        assert!(start.elapsed() < long * 2);
        launch::refresh_apps();
    }
}

#[test]
fn applications_are_those_whose_program_is_there() {
    let Some(home) = own_home("applications_are_those_whose_program_is_there") else {
        return;
    };
    let [own, system] = ["data", "none"].map(|folder| home.join(folder).join("applications"));
    fs::create_dir_all(&own).unwrap();
    fs::create_dir_all(&system).unwrap();
    let install = |folder: &Path, id: &str, name: &str, more: &str| {
        let text = format!("[Desktop Entry]\nType=Application\nName={name}\n{more}\n");
        fs::write(folder.join(format!("test-{id}.desktop")), text).unwrap();
    };
    // (without those that this computer has)
    let known = || {
        launch::refresh_apps();
        let apps = launch::all_apps().into_iter();
        let apps = apps.filter(|app| app.id.starts_with("test-"));
        apps.map(|app| app.name).collect::<Vec<_>>().join(" ")
    };
    // from now on, the drive of that program doesn't answer, until the end is dropped
    let silence = |program: &Path| {
        let (end, gone) = std::sync::mpsc::channel::<()>();
        let wait = move |_: &Path| gone.recv().is_err();
        let looked = crate::fs::mounts::look(&[program.to_owned()], wait);
        assert!(looked.is_err());
        end
    };
    let answers = |program: &Path| {
        while crate::fs::mounts::answers(program).is_err() {
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    // Nobody waits for such a drive: at first, all programs count as there.
    let (far, near) = (home.join("far"), home.join("bin/near"));
    let exec = format!("Exec={}", far.display());
    install(&system, "far", "Far", &exec);
    install(&system, "near", "Near", "Exec=near");
    let end = silence(&far);
    assert_eq!(known(), "Far Near");
    drop(end);
    answers(&far);
    assert_eq!(known(), "");
    for program in [&far, &near] {
        fs::copy(home.join("bin/editor"), program).unwrap();
    }
    assert_eq!(known(), "Far Near");
    // later the list stays as it was
    let end = silence(&far);
    fs::remove_file(&near).unwrap();
    assert_eq!(known(), "Far Near");
    drop(end);
    answers(&far);
    assert_eq!(known(), "Far");
    let end = silence(&far);
    assert_eq!(known(), "Far");
    // also if the list changes, except for what is new in it
    install(&system, "new", "New", "Exec=nowhere");
    assert_eq!(known(), "Far New");
    drop(end);
    answers(&far);
    assert_eq!(known(), "Far");

    // One in the folder of the user goes before that of the system with its name, and can hide it.
    // But not if its program is gone.
    for (id, more) in [
        ("a", "Exec=editor"),
        ("b", "Exec=nowhere"),
        ("c", "Exec=editor\nTryExec=nowhere"),
        ("d", "Exec=nowhere\nHidden=true"),
    ] {
        install(&own, id, "Own", more);
        install(&system, id, id, "Exec=editor");
    }
    assert_eq!(known(), "b c Far Own");

    // A part of `$PATH` can be in the folder where a program starts.
    fs::create_dir_all(home.join("there/tools")).unwrap();
    fs::copy(home.join("bin/editor"), home.join("there/tools/viewer2")).unwrap();
    let folder = format!("Path={}", home.join("there").display());
    install(
        &system,
        "there",
        "There",
        &format!("Exec=viewer2\n{folder}"),
    );
    install(
        &system,
        "wanted",
        "Wanted",
        &format!("Exec=editor\nTryExec=viewer2\n{folder}"),
    );
    install(&system, "usual", "Usual", "Exec=sh");
    let path = std::env::var_os("PATH").unwrap();
    let path = [PathBuf::from("tools")]
        .into_iter()
        .chain(std::env::split_paths(&path));
    // SAFETY: this process runs only this test, and nothing in it reads the environment now
    unsafe { std::env::set_var("PATH", std::env::join_paths(path).unwrap()) };
    assert_eq!(known(), "b c Far Own There Usual");
    // without one, the system goes by its own
    // SAFETY: as above
    unsafe { std::env::remove_var("PATH") };
    let known = known();
    assert!(
        known.contains("Usual") && !known.contains("There"),
        "{known}"
    );
}

/// An answer that comes too late for one list is there for the next.
#[test]
fn a_late_answer_does_not_count_for_less() {
    let Some(home) = own_home("a_late_answer_does_not_count_for_less") else {
        return;
    };
    let (apps, types) = (home.join("data/applications"), home.join("data/mime"));
    for folder in [&apps, &types] {
        fs::create_dir_all(folder).unwrap();
    }
    for (name, mimes) in [
        ("editor", "text/csv;x/one;x/fails;"),
        ("ide", "text/csv;x/two;x/last;"),
    ] {
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={name} %f\nMimeType={mimes}\n"
        );
        fs::write(apps.join(format!("{name}.desktop")), entry).unwrap();
    }
    fs::write(
        types.join("aliases"),
        "text/table text/csv\nx/one x/right\nx/two x/right\nx/fails x/left\nx/last x/left\n",
    )
    .unwrap();
    let (slow, held) = (home.join("slow-types"), home.join("held"));
    // (`xdg-mime` only knows an application for the second name of the other type, which isn't asked
    // for any more by then. It can also fail for the first one.)
    for (mime, asked, other_name) in [
        ("text/csv", "text/csv", "text/table"),
        ("x/right", "x/two", "x/one"),
        ("x/left", "x/last", "x/fails"),
    ] {
        fs::write(&slow, "").unwrap();
        let early = std::thread::spawn(move || default_of(mime));
        let start = Instant::now();
        while !held.exists() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        }
        // the first question hangs, and the next one has an answer, also by another name
        assert_eq!(default_of(asked), "ide");
        assert_eq!(early.join().unwrap(), "ide");
        fs::remove_file(&held).unwrap();
        assert_eq!(default_of(mime), "ide");
        // it goes by the same answers
        assert_eq!(default_of(other_name), "ide");
    }
}

/// The other name of a type can have another name itself.
#[test]
fn a_type_has_the_same_applications_by_all_its_names() {
    let Some(home) = own_home("a_type_has_the_same_applications_by_all_its_names") else {
        return;
    };
    let (apps, types) = (home.join("data/applications"), home.join("data/mime"));
    for folder in [&apps, &types] {
        fs::create_dir_all(folder).unwrap();
    }
    for name in ["editor", "ide"] {
        let entry = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={name} %f\n");
        let entry = entry + "MimeType=x/c;x/d;x/i;\n";
        fs::write(apps.join(format!("{name}.desktop")), entry).unwrap();
    }
    let names = "x/a x/b\nx/b x/c\nx/e x/d\nx/f x/e\nx/g x/h\nx/h x/i\nx/i x/g\n";
    fs::write(types.join("aliases"), names).unwrap();
    let chosen = "[Default Applications]\nx/a=ide.desktop\nx/f=ide.desktop\nx/h=ide.desktop\n";
    fs::write(apps.join("mimeapps.list"), chosen).unwrap();
    for name in "abcdefghi".chars() {
        assert_eq!(default_of(&format!("x/{name}")), "ide", "{name}");
    }
}

fn default_of(mime: &str) -> String {
    launch::apps_for_mime(mime).swap_remove(0).name
}

#[test]
fn open_with_knows_an_application_that_is_new() {
    use egui::{Event, PointerButton, Pos2, pos2, vec2};
    let Some(home) = own_home("open_with_knows_an_application_that_is_new") else {
        return;
    };
    let (dir, apps) = (home.join("files"), home.join("data/applications"));
    let file = dir.join("notes.txt");
    for folder in [&dir, &apps] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(&file, "one").unwrap();
    let install = |name: &str, more: &str| {
        let entry = format!("[Desktop Entry]\nType=Application\nName={name}\n{more}\n");
        let entry = entry + "MimeType=text/plain;\n";
        fs::write(apps.join(format!("{name}.desktop")), entry).unwrap();
    };
    // (these entries are there from the start, but their programs are not)
    let (editor, tool, late) = ("Exec=editor %f", home.join("bin/tool"), home.join("late"));
    install("Third", &format!("{editor}\nTryExec=tool"));
    install("Fourth", &format!("Exec={} %f", late.display()));
    fs::write(&late, "").unwrap();
    let ctx = egui::Context::default();
    let mut app = FilespaceApp::new_with_context(ctx.clone(), Some(dir), false);
    app.egui_fonts = true;
    crate::ui::install_fonts(&ctx);
    let mut time = 0.;
    let slowest = std::cell::Cell::new(Duration::ZERO);
    let shown = std::cell::RefCell::new(Vec::new());
    let newest = std::cell::Cell::new("First (default)");
    let mut frame = |events: Vec<Event>| {
        time += 0.3;
        let start = Instant::now();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(1100., 650.))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut window = eframe::Frame::_new_kittest();
        let mut output = ctx.run_ui(input, |ui| eframe::App::ui(&mut app, ui, &mut window));
        output.textures_delta.clear();
        slowest.set(slowest.get().max(start.elapsed()));
        let texts = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => {
                let center = t.visual_bounding_rect().center();
                let cut = if t.galley.elided { " (cut off)" } else { "" };
                Some((t.galley.text().to_owned() + cut, center))
            }
            _ => None,
        });
        *shown.borrow_mut() = texts.collect();
        // (one that the menu had before isn't shown in the meantime)
        let has = |text: &str| shown.borrow().iter().any(|(t, _)| t == text);
        assert!(!has("First (default)") || has(newest.get()), "an old list");
    };
    let place = |text: &str| shown.borrow().iter().find(|(t, _)| t == text).map(|t| t.1);
    // draws frames until this text is there; returns where
    let mut find = |text: &str, events: Vec<Event>| -> Pos2 {
        let start = Instant::now();
        frame(events);
        loop {
            if let Some(at) = place(text) {
                return at;
            }
            let waited = start.elapsed();
            assert!(waited < Duration::from_secs(30), "{text}: {shown:?}");
            std::thread::sleep(Duration::from_millis(5));
            frame(vec![]);
        }
    };
    let click = |pos, button| {
        let press = |pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Default::default(),
        };
        vec![Event::PointerMoved(pos), press(true), press(false)]
    };
    let outside = || click(pos2(700., 600.), PointerButton::Primary);

    // in the menu
    let row = find("notes.txt", vec![]);
    let slow = home.join("slow-types");
    let steps = [
        "First",
        "Second Image Manipulation Program",
        "Third",
        "Fourth",
        "Fourth",
    ];
    for (step, new) in steps.into_iter().enumerate() {
        match step {
            2 => {
                fs::copy(home.join("bin/editor"), &tool).unwrap();
            }
            3 => fs::set_permissions(&late, fs::Permissions::from_mode(0o755)).unwrap(),
            4 => fs::remove_file(&tool).unwrap(),
            _ => install(new, editor),
        }
        // (if there are several, it asks `xdg-mime` for the default, but never waits for it)
        if step == 1 {
            fs::write(&slow, "").unwrap();
        }
        if step > 0 {
            newest.set(new);
        }
        slowest.take();
        let menu = find("Open With", click(row, PointerButton::Secondary));
        find(newest.get(), vec![Event::PointerMoved(menu)]);
        if step == 1 {
            let slowest = slowest.get();
            assert!(slowest < Duration::from_secs(4), "{slowest:?}");
        }
        assert_eq!(place("Third").is_some(), [2, 3].contains(&step));
        // (it is gone after two more frames)
        for events in [outside(), vec![], vec![]] {
            find("notes.txt", events);
        }
    }
    // What was asked for an earlier menu can be known later than for the one that is open.
    install("Fifth", editor);
    fs::write(&slow, "").unwrap();
    find("Open With", click(row, PointerButton::Secondary));
    let (held, start) = (home.join("held"), Instant::now());
    while slow.exists() {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    for events in [outside(), vec![], vec![]] {
        find("notes.txt", events);
    }
    install("Sixth", editor);
    newest.set("Sixth");
    let menu = find("Open With", click(row, PointerButton::Secondary));
    find("Sixth", vec![Event::PointerMoved(menu)]);
    fs::remove_file(held).unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        find("Sixth", vec![]);
        std::thread::sleep(Duration::from_millis(5));
    }
    // in the list to choose from, and in that of all applications
    let others = find("Other Application\u{2026}", vec![]);
    install("Seventh", editor);
    find("Seventh", click(others, PointerButton::Primary));
    install("Eighth", editor);
    let all = find("Show all applications", vec![]);
    find("Eighth", click(all, PointerButton::Primary));
}
