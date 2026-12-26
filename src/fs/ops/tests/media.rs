//! Exercise the real helpers through the same serial queue, fake Trash and Undo as file operations.
use super::*;
use media_edit::{
    Audio, AudioCodec, Container, Job as MediaJob, Mode, Save, Video, VideoCodec, probe,
};
use std::process::Command;

fn generate(path: &Path, inputs: &[&str]) {
    assert!(
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-filter_threads", "1"])
            .args(inputs)
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}
fn movie(path: &Path) {
    generate(
        path,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=319x741:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine",
            "-t",
            "2",
            "-c:v",
            "ffv1",
            "-threads:v",
            "2",
            "-c:a",
            "aac",
        ],
    );
}
fn h264() -> Mode {
    Mode::Encode {
        video: Some(Video {
            codec: VideoCodec::H264,
            quality: 65,
            max_height: Some(720),
        }),
        audio: Audio::Keep,
        container: Container::Mp4,
    }
}
fn audio(codec: AudioCodec, container: Container) -> Mode {
    Mode::Encode {
        video: None,
        audio: Audio::Encode { codec, kbps: None },
        container,
    }
}
fn job(path: &Path, mode: Mode) -> MediaJob {
    MediaJob {
        source: path.into(),
        trim: None,
        mode,
        save: Save::NewCopy,
    }
}

#[test]
fn media_roundtrips_and_undo() {
    if media_edit::tools_missing().is_some() {
        return;
    }
    let t = TempDir::new("media-roundtrip");
    let wav = t.p("-sample:50%.wav");
    generate(&wav, &["-f", "lavfi", "-i", "sine", "-t", "2"]);
    let mut s = svc();
    let mut run = |j| {
        let id = s.submit(OpRequest::Convert { jobs: vec![j] });
        let d = wait_with(&mut s, id, &[]);
        assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
        d
    };
    let enc = media_edit::encoders();
    if enc.audio(AudioCodec::Opus).is_ok() {
        fs::set_permissions(&wav, fs::Permissions::from_mode(0o664)).unwrap();
        let j = job(&wav, audio(AudioCodec::Opus, Container::Opus));
        let p = run(j.clone()).created.remove(0);
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o664, "a new copy gets the source's permissions");
        assert_eq!(probe(&p).unwrap().audio().unwrap().codec, "opus");
        assert_eq!(run(j).created, [t.p("-sample:50% (opus) 2.opus")]);
    }
    if enc.video(VideoCodec::H264).is_ok() && enc.audio(AudioCodec::Aac).is_ok() {
        let src = t.p("portrait.mkv");
        movie(&src);
        let converted = run(job(&src, h264())).created.remove(0);
        let i = probe(&converted).unwrap();
        let v = i.video().unwrap();
        assert_eq!((v.codec.as_str(), v.height, v.width % 2), ("h264", 720, 0));
        assert!(v.width <= 319 && i.audio().is_some());
        let mut cut = job(
            &converted,
            Mode::Copy {
                container: Container::Mp4,
            },
        );
        cut.trim = Some((0.4, 1.4));
        let fast = probe(&run(cut.clone()).created[0]).unwrap();
        assert!(fast.duration >= 1. && fast.duration < 2.);
        cut.mode = h264();
        let exact = probe(&run(cut).created[0]).unwrap();
        assert!((exact.duration - 1.).abs() < 0.12, "{}", exact.duration);
        let only = run(job(&src, audio(AudioCodec::Wav, Container::Wav)))
            .created
            .remove(0);
        assert!(probe(&only).unwrap().video().is_none());
    }
    if enc.audio(AudioCodec::Flac).is_ok() {
        fs::set_permissions(&wav, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::read(&wav).unwrap();
        let mut starred = vec![wav.clone()];
        let mut replace = job(&wav, audio(AudioCodec::Flac, Container::Flac));
        replace.save = Save::ReplaceOriginal;
        let d = run(replace);
        let flac = wav.with_extension("flac");
        assert!(!wav.exists());
        assert_eq!(d.created.as_slice(), std::slice::from_ref(&flac));
        assert_eq!(
            fs::metadata(&flac).unwrap().permissions().mode() & 0o777,
            0o640,
            "replacement must preserve source permissions"
        );
        assert_eq!(d.remapped, vec![(flac.clone(), wav.clone())]);
        assert!(crate::fs::starred::remap(&mut starred, &d.remapped));
        assert_eq!(starred, vec![flac.clone()]);
        assert_eq!(probe(&d.created[0]).unwrap().audio().unwrap().codec, "flac");
        assert!(matches!(
            d.undo,
            Some(UndoRecord::Replaced {
                ref moves,
                ref replaced,
                ref remapped,
                ..
            }) if moves.is_empty() && replaced.len() == 1 && remapped == &[(flac.clone(), wav.clone())]
        ));
        let id = s.undo(d.undo.unwrap());
        let undo_d = wait_with(&mut s, id, &[]);
        assert_eq!(undo_d.state, JobState::Completed);
        assert_eq!(undo_d.remapped, vec![(wav.clone(), flac.clone())]);
        assert!(crate::fs::starred::remap(&mut starred, &undo_d.remapped));
        assert_eq!(starred, vec![wav.clone()]);
        assert_eq!(fs::read(wav).unwrap(), before);
        assert!(!d.created[0].exists());
    }
}

#[test]
fn media_cancel_change_and_trash_fallback() {
    if media_edit::tools_missing().is_some()
        || media_edit::encoders().video(VideoCodec::H264).is_err()
        || media_edit::encoders().audio(AudioCodec::Aac).is_err()
    {
        return;
    }
    let t = TempDir::new("media-interruption");
    let stage_exists = || {
        fs::read_dir(&t.0).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".cockpit-media-")
        })
    };
    let mut s = svc();
    for case in ["cancel", "changed", "notrash", "occupied"] {
        let src = t.p(&format!("{case}.mkv"));
        movie(&src);
        if case == "occupied" {
            fs::write(src.with_extension("mp4"), "existing").unwrap();
        }
        let mut j = job(&src, h264());
        j.save = Save::ReplaceOriginal;
        let id = s.submit(OpRequest::Convert {
            jobs: vec![j.clone()],
        });
        if matches!(case, "cancel" | "changed") {
            let start = Instant::now();
            while !stage_exists() {
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "never reached encode: {:?}",
                    s.jobs()
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            if case == "cancel" {
                s.cancel(id);
            } else {
                fs::rename(&src, t.p("previous.mkv")).unwrap();
                fs::write(&src, "changed").unwrap();
            }
        }
        let d = wait_with(&mut s, id, &[]);
        if case == "cancel" {
            assert_eq!(d.state, JobState::Canceled);
            assert!(d.created.is_empty() && !src.with_extension("mp4").exists());
        } else {
            assert_eq!(d.state, JobState::Partial, "{:?}", d.status.errors);
            assert_eq!(d.created, [t.p(&format!("{case} (720p).mp4"))]);
            if case == "changed" {
                assert_eq!(fs::read(&src).unwrap(), b"changed");
            }
            if case == "occupied" {
                assert_eq!(fs::read(src.with_extension("mp4")).unwrap(), b"existing");
            }
        }
        assert!(src.exists() && !stage_exists());
    }
}

#[test]
fn media_preserves_artwork_tracks_and_batch_results() {
    if media_edit::tools_missing().is_some() {
        return;
    }
    let enc = media_edit::encoders();
    if enc.audio(AudioCodec::Mp3).is_err()
        || enc.audio(AudioCodec::Opus).is_err()
        || enc.audio(AudioCodec::Flac).is_err()
    {
        return;
    }
    let t = TempDir::new("media-cover");
    let source = t.p("cover.mp3");
    generate(
        &source,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.4",
            "-f",
            "lavfi",
            "-i",
            "color=size=32x32:duration=0.1",
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-frames:v",
            "1",
            "-c:a",
            "libmp3lame",
            "-c:v",
            "mjpeg",
            "-threads:v",
            "1",
            "-disposition:v",
            "attached_pic",
            "-metadata",
            "title=Cover test",
        ],
    );
    let both = t.p("tracks.mkv");
    generate(
        &both,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.4",
            "-map",
            "0:a",
            "-map",
            "0:a",
            "-c:a",
            "flac",
        ],
    );
    assert!(probe(&source).unwrap().video().is_none());
    let mut s = svc();
    let mut broken = job(&both, audio(AudioCodec::Flac, Container::Flac));
    broken.trim = Some((1., 0.));
    let jobs = vec![
        job(&source, audio(AudioCodec::Opus, Container::Opus)),
        broken,
        job(&source, audio(AudioCodec::Flac, Container::Flac)),
        job(&both, audio(AudioCodec::Opus, Container::Opus)),
    ];
    let id = s.submit(OpRequest::Convert { jobs });
    let d = wait_with(&mut s, id, &[]);
    assert_eq!(d.state, JobState::Partial, "{:?}", d.status.errors);
    assert_eq!(d.status.errors.len(), 1, "{:?}", d.status.errors);
    assert_eq!(d.created.len(), 3);
    for p in &d.created[..2] {
        let i = probe(p).unwrap();
        assert!(
            i.video().is_none()
                && i.streams
                    .iter()
                    .any(|s| s.kind == media_edit::Kind::Picture && s.codec == "mjpeg")
        );
    }
    assert_eq!(
        probe(&d.created[2])
            .unwrap()
            .streams
            .iter()
            .filter(|s| s.kind == media_edit::Kind::Audio)
            .count(),
        2
    );
}

#[test]
fn media_same_name_replacement_never_upscales_and_undo_restores_bytes() {
    if media_edit::tools_missing().is_some()
        || media_edit::encoders().video(VideoCodec::H264).is_err()
    {
        return;
    }
    let t = TempDir::new("media-small");
    let source = t.p("small.mp4");
    generate(
        &source,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x240:duration=0.4",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
        ],
    );
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
    let original = fs::read(&source).unwrap();
    let mut j = job(&source, h264());
    j.save = Save::ReplaceOriginal;
    let mut s = svc();
    let id = s.submit(OpRequest::Convert { jobs: vec![j] });
    let d = wait_with(&mut s, id, &[]);
    assert_eq!(d.state, JobState::Completed, "{:?}", d.status.errors);
    assert_eq!(d.created.as_slice(), std::slice::from_ref(&source));
    assert!(d.remapped.is_empty());
    assert_eq!(
        fs::metadata(&source).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let info = probe(&source).unwrap();
    let v = info.video().unwrap();
    assert_eq!((v.width, v.height), (160, 240));
    assert_ne!(original, fs::read(&source).unwrap());
    let id = s.undo(d.undo.unwrap());
    assert_eq!(wait_with(&mut s, id, &[]).state, JobState::Completed);
    assert_eq!(original, fs::read(&source).unwrap());
}
