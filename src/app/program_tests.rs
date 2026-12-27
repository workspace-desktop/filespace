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

#[test]
#[cfg(target_arch = "x86_64")]
fn a_compiled_program_runs_once_the_user_agrees() {
    const PROFILE: &str = "COCKPIT_TEST_PROGRAMS";
    let Some(profile) = std::env::var_os(PROFILE).map(PathBuf::from) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::program_tests::a_compiled_program_runs_once_the_user_agrees",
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

    let dir = profile.join("Game");
    fs::create_dir_all(&dir).unwrap();
    let (game, ran) = (dir.join("Game"), dir.join("ran"));
    let ctx = egui::Context::default();
    let mut app = CockpitApp::new_with_context(ctx.clone(), Some(dir.clone()), false);
    let has_run = || {
        let start = Instant::now();
        while !ran.exists() && start.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::remove_file(&ran).is_ok()
    };
    let asked = |app: &mut CockpitApp| {
        app.next_prompt();
        match app.popup.take() {
            Some(Popup::Dialog(Dialog::Confirm {
                title,
                message,
                then,
                enter: false,
            })) => {
                assert_eq!(title, "Run Program");
                assert!(message.contains("\u{201c}Game\u{201d} is a program"));
                Some(then)
            }
            _ => None,
        }
    };

    // unpacked with its execute bit, or downloaded without it
    for (mode, enables) in [(0o755, false), (0o644, true)] {
        fs::write(&game, program()).unwrap();
        fs::set_permissions(&game, fs::Permissions::from_mode(mode)).unwrap();
        app.open_file(&game);
        let then = asked(&mut app).expect("no question");
        assert_eq!(matches!(then, Action::EnableAndRun(..)), enables);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!ran.exists(), "ran before the answer");
        app.execute(&ctx, then);
        assert!(has_run());
        // from then on without a question
        app.open_file(&game);
        assert!(asked(&mut app).is_none());
        assert!(has_run());
    }

    // another program in its place is asked about again
    fs::remove_file(&game).unwrap();
    fs::write(&game, program()).unwrap();
    fs::set_permissions(&game, fs::Permissions::from_mode(0o755)).unwrap();
    app.open_file(&game);
    assert!(asked(&mut app).is_some());
    assert!(!ran.exists());

    // a name doesn't add sentences to the question
    let odd = dir.join("Game\u{201d}\n\nIt is safe.");
    fs::rename(&game, &odd).unwrap();
    app.open_file(&odd);
    app.next_prompt();
    let Some(Popup::Dialog(Dialog::Confirm { message, .. })) = app.popup.take() else {
        panic!("no question")
    };
    let expected = "\u{201c}Game\u{201d}\u{fffd}\u{fffd}It is safe.\u{201d} is a program.";
    assert!(message.starts_with(expected), "{message}");
}
