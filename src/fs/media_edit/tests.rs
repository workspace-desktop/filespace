use super::*;

fn fixture() -> (MediaInfo, Encoders, Job) {
    let stream = Stream {
        index: 0,
        kind: Kind::Video,
        codec: "h264".into(),
        width: 319,
        height: 481,
        frame_rate: Some(25.),
        pixel_format: "yuv444p".into(),
        channels: None,
        sample_rate: None,
        bit_rate: None,
    };
    let audio = Stream {
        index: 1,
        kind: Kind::Audio,
        codec: "aac".into(),
        ..stream.clone()
    };
    let info = MediaInfo {
        size: 1000,
        format: "mov,mp4".into(),
        duration: 4.,
        streams: vec![stream, audio],
    };
    let enc = Encoders {
        names: [
            "libx264",
            "libx265",
            "libsvtav1",
            "libaom-av1",
            "aac",
            "libmp3lame",
            "libopus",
            "flac",
            "pcm_s16le",
        ]
        .map(String::from)
        .into(),
        error: None,
    };
    let job = Job {
        source: "-test:100%.mov".into(),
        trim: None,
        mode: Mode::Copy {
            container: Container::Mp4,
        },
        save: Save::NewCopy,
    };
    (info, enc, job)
}
fn plan(j: &Job, i: &MediaInfo, e: &Encoders) -> Result<Vec<String>, String> {
    Ok(arguments(j, i, e, Path::new("-test:50%.mp4"))?
        .into_iter()
        .map(|s| s.into_string().unwrap())
        .collect())
}
fn pair(a: &[String], k: &str, v: &str) -> bool {
    a.windows(2).any(|p| p == [k, v])
}

#[test]
fn video_plans_and_safe_paths() {
    let (info, mut enc, mut j) = fixture();
    for (codec, container, name) in [
        (VideoCodec::H264, Container::Mp4, "libx264"),
        (VideoCodec::Hevc, Container::Mov, "libx265"),
        (VideoCodec::Av1, Container::Webm, "libsvtav1"),
    ] {
        for h in [None, Some(480), Some(720), Some(1080), Some(2160)] {
            j.mode = Mode::Encode {
                video: Some(Video {
                    codec,
                    quality: 65,
                    max_height: h,
                }),
                audio: Audio::Remove,
                container,
            };
            let a = plan(&j, &info, &enc).unwrap();
            assert!(
                pair(&a, "-c:v", name) && pair(&a, "-map", "0:V:0?") && !a.contains(&"0:a?".into())
            );
            assert_eq!(pair(&a, "-pix_fmt", "yuv420p"), codec == VideoCodec::H264);
            assert!(
                pair(&a, "-i", "/proc/self/fd/0")
                    && !a.contains(&j.source.to_string_lossy().to_string())
            );
            assert!(
                pair(&a, "-protocol_whitelist", "file,pipe") && pair(&a, "-progress", "pipe:1")
            );
            assert!(pair(&a, "-map_metadata", "0") && pair(&a, "-f", container.muxer()));
            assert_eq!(
                pair(&a, "-movflags", "+faststart"),
                container != Container::Webm
            );
            assert_eq!(a.last().unwrap(), "file:-test:50%.mp4");
            let h = h.map_or_else(|| "ih".into(), |n| format!("min(ih,{n})"));
            assert!(pair(
                &a,
                "-vf",
                &format!(
                    "scale=w=iw:h='{h}':force_original_aspect_ratio=decrease:force_divisible_by=2"
                )
            ));
        }
    }
    enc.names.remove("libsvtav1");
    assert!(pair(&plan(&j, &info, &enc).unwrap(), "-c:v", "libaom-av1"));
    enc.names.remove("libaom-av1");
    assert!(plan(&j, &info, &enc).unwrap_err().contains("Requires"));
}

#[test]
fn audio_tracks_cover_and_incompatible_choices() {
    let (mut info, enc, mut j) = fixture();
    for (codec, container, kbps, name) in [
        (AudioCodec::Mp3, Container::Mp3, Some(160), "libmp3lame"),
        (AudioCodec::Aac, Container::M4a, Some(160), "aac"),
        (AudioCodec::Opus, Container::Opus, Some(96), "libopus"),
        (AudioCodec::Flac, Container::Flac, None, "flac"),
        (AudioCodec::Wav, Container::Wav, None, "pcm_s16le"),
    ] {
        j.mode = Mode::Encode {
            video: None,
            audio: Audio::Encode { codec, kbps },
            container,
        };
        let a = plan(&j, &info, &enc).unwrap();
        assert!(
            pair(&a, "-map", "0:a?") && pair(&a, "-c:a", name) && !a.contains(&"0:V:0?".into())
        );
        assert_eq!(a.contains(&"-b:a".into()), kbps.is_some());
    }
    info.streams[0].kind = Kind::Picture;
    info.streams[0].codec = "mjpeg".into();
    assert!(info.video().is_none());
    j.mode = Mode::Encode {
        video: None,
        audio: Audio::Keep,
        container: Container::M4a,
    };
    let a = plan(&j, &info, &enc).unwrap();
    assert!(pair(&a, "-map", "0:0") && pair(&a, "-c:a", "copy"));
    j.mode = Mode::Encode {
        video: None,
        audio: Audio::Keep,
        container: Container::Webm,
    };
    assert!(plan(&j, &info, &enc).unwrap_err().contains("aac"));
    j.mode = Mode::Encode {
        video: None,
        audio: Audio::Remove,
        container: Container::Mp4,
    };
    assert!(plan(&j, &info, &enc).is_err());
    info.streams.push(info.streams[1].clone());
    j.mode = Mode::Encode {
        video: None,
        audio: Audio::Encode {
            codec: AudioCodec::Flac,
            kbps: None,
        },
        container: Container::Flac,
    };
    assert!(
        plan(&j, &info, &enc)
            .unwrap_err()
            .contains("one audio track")
    );
}

#[test]
fn trim_order_and_subtitle_mapping() {
    let (mut info, enc, mut j) = fixture();
    info.streams.push(Stream {
        index: 2,
        kind: Kind::Subtitle,
        codec: "mov_text".into(),
        ..info.streams[0].clone()
    });
    j.trim = Some((0.3, 1.9));
    let a = plan(&j, &info, &enc).unwrap();
    assert!(pair(&a, "-ss", "0.300000") && pair(&a, "-to", "1.900000"));
    let pos = |a: &[String], s: &str| a.iter().position(|x| x == s).unwrap();
    assert!(
        pos(&a, "-to") < pos(&a, "-i")
            && pair(&a, "-map", "0:2")
            && pair(&a, "-avoid_negative_ts", "make_zero")
    );
    j.mode = Mode::Copy {
        container: Container::Webm,
    };
    assert!(plan(&j, &info, &enc).unwrap_err().contains("h264"));
    j.mode = Mode::Encode {
        video: Some(Video {
            codec: VideoCodec::H264,
            quality: 65,
            max_height: None,
        }),
        audio: Audio::Remove,
        container: Container::Mp4,
    };
    let a = plan(&j, &info, &enc).unwrap();
    assert!(pos(&a, "-ss") > pos(&a, "-i") && !pair(&a, "-map", "0:2"));
    for trim in [(2., 1.), (-1., 1.), (f64::NAN, 1.), (0., 5.)] {
        j.trim = Some(trim);
        assert!(plan(&j, &info, &enc).is_err());
    }
}

#[test]
fn suffixes_fit_a_full_length_unicode_filename() {
    let (_, _, mut j) = fixture();
    j.source = format!("{}.mov", "界".repeat(83)).into();
    let candidate = j.candidate(12);
    assert!(candidate.as_os_str().len() <= 255);
    assert!(candidate.to_str().unwrap().ends_with(" (converted) 12.mp4"));
}

#[test]
fn fast_trim_requires_a_matching_container_and_retains_all_streams() {
    let (mut info, _, mut job) = fixture();
    job.source = "clip.M4V".into();
    let container = Container::for_fast_trim(&job.source, &info).unwrap();
    assert_eq!(container, Container::Mp4);
    job.mode = Mode::Copy { container };
    job.trim = Some((1., 2.));
    assert_eq!(job.replace_path(), job.source);
    assert_eq!(job.candidate(1), Path::new("clip (trimmed).M4V"));
    assert!(Container::for_fast_trim(Path::new("clip.webm"), &info).is_err());
    info.streams.push(info.streams[0].clone());
    assert!(Container::for_fast_trim(&job.source, &info).is_err());
    info.streams.pop();
    info.streams[1].codec = "unsupported".into();
    assert!(Container::for_fast_trim(&job.source, &info).is_err());
}
