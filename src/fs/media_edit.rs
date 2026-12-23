//! Local media conversion. Probe and encode run on workers. A Job is also the contract
//! for Inspector trims. Submit it with OpRequest::Convert to publish and register Undo.
mod artwork;
mod helper;
use super::{launch, ops::rename_noreplace, ops_ident::Ident};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
    Picture,
    Other,
}
#[derive(Clone, Debug)]
pub struct Stream {
    pub index: u32,
    pub kind: Kind,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub pixel_format: String,
    pub frame_rate: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_rate: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct MediaInfo {
    pub duration: f64,
    pub format: String,
    pub size: u64,
    pub streams: Vec<Stream>,
}
impl MediaInfo {
    pub fn video(&self) -> Option<&Stream> {
        self.streams.iter().find(|s| s.kind == Kind::Video)
    }
    pub fn audio(&self) -> Option<&Stream> {
        self.streams.iter().find(|s| s.kind == Kind::Audio)
    }
}

// Exclude playlist and image-sequence demuxers that can open files beyond the selected fd.
const DEMUXERS: &str = "mov,matroska,webm,avi,asf,mpeg,mpegts,mpegvideo,flv,ogg,mp3,flac,wav,aac,aiff,ac3,eac3,dts,ape,wv,tta,au,caf,amr,3g2,3gp,m4a,mj2";
fn tool(name: &str) -> Result<Command, String> {
    launch::find_in_path(name)
        .map(Command::new)
        .ok_or_else(|| format!("Install {name} to convert media"))
}

pub fn tools_missing() -> Option<&'static str> {
    static MISSING: OnceLock<Option<&str>> = OnceLock::new();
    *MISSING.get_or_init(|| {
        ["ffmpeg", "ffprobe"]
            .into_iter()
            .find(|name| launch::find_in_path(name).is_none())
    })
}

#[allow(dead_code)] // Standalone probe for the Inspector; the dialog uses its cancellable form.
pub fn probe(path: &Path) -> Result<MediaInfo, String> {
    probe_cancel(path, &AtomicBool::new(false))
}
pub(crate) fn probe_cancel(path: &Path, cancel: &AtomicBool) -> Result<MediaInfo, String> {
    let input = launch::open_regular_file(path).map_err(|e| e.to_string())?;
    probe_file(input, cancel)
}
fn probe_file(input: File, cancel: &AtomicBool) -> Result<MediaInfo, String> {
    if crate::fs::midi::has_header(&input) {
        return Err("MIDI files cannot be converted or trimmed".into());
    }
    let size = input.metadata().map_err(|e| e.to_string())?.len();
    let bytes = helper::capture(
        tool("ffprobe")?.args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            DEMUXERS,
            "-i",
            "/proc/self/fd/0",
        ]),
        Some(input),
        cancel,
    )?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let format = &v["format"];
    let mut streams = Vec::new();
    for s in v["streams"]
        .as_array()
        .ok_or("Missing stream information")?
    {
        let kind = match s["codec_type"].as_str() {
            Some("video") if s["disposition"]["attached_pic"].as_u64() == Some(1) => Kind::Picture,
            Some("video") => Kind::Video,
            Some("audio") => Kind::Audio,
            Some("subtitle") => Kind::Subtitle,
            _ => Kind::Other,
        };
        let rate = s["avg_frame_rate"]
            .as_str()
            .and_then(|r| r.split_once('/'))
            .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
            .filter(|r| r.is_finite() && *r > 0.);
        let (mut width, mut height) = (
            s["width"].as_u64().unwrap_or(0) as u32,
            s["height"].as_u64().unwrap_or(0) as u32,
        );
        if s["side_data_list"].as_array().is_some_and(|values| {
            values.iter().any(|v| {
                v["rotation"]
                    .as_i64()
                    .is_some_and(|r| r.rem_euclid(180) == 90)
            })
        }) {
            std::mem::swap(&mut width, &mut height);
        }
        streams.push(Stream {
            index: s["index"].as_u64().ok_or("Missing stream index")? as u32,
            kind,
            codec: s["codec_name"].as_str().unwrap_or("unknown").into(),
            width,
            height,
            pixel_format: s["pix_fmt"].as_str().unwrap_or_default().into(),
            frame_rate: rate,
            channels: s["channels"].as_u64().map(|n| n as u32),
            sample_rate: s["sample_rate"].as_str().and_then(|x| x.parse().ok()),
            bit_rate: s["bit_rate"].as_str().and_then(|x| x.parse().ok()),
        });
    }
    Ok(MediaInfo {
        size,
        duration: format["duration"]
            .as_str()
            .and_then(|x| x.parse::<f64>().ok())
            .filter(|x| x.is_finite() && *x > 0.)
            .unwrap_or(0.),
        format: format["format_name"].as_str().unwrap_or("unknown").into(),
        streams,
    })
}

#[derive(Default)]
pub struct Encoders {
    names: HashSet<String>,
    pub error: Option<String>,
}
pub fn encoders() -> &'static Encoders {
    static CACHE: OnceLock<Encoders> = OnceLock::new();
    CACHE.get_or_init(|| {
        let bytes = tool("ffmpeg").and_then(|mut cmd| {
            helper::capture(
                cmd.args(["-hide_banner", "-encoders"]),
                None,
                &AtomicBool::new(false),
            )
        });
        match bytes {
            Ok(data) => Encoders {
                names: String::from_utf8_lossy(&data)
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split_whitespace();
                        let flags = fields.next()?;
                        (flags.len() == 6 && flags.starts_with(['V', 'A']))
                            .then(|| fields.next())
                            .flatten()
                            .map(str::to_owned)
                    })
                    .collect(),
                error: None,
            },
            Err(e) => Encoders {
                error: Some(e),
                ..Default::default()
            },
        }
    })
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AudioCodec {
    Aac,
    Mp3,
    Opus,
    Flac,
    Wav,
}
impl Encoders {
    pub fn video(&self, codec: VideoCodec) -> Result<&'static str, String> {
        let choices: &[&str] = match codec {
            VideoCodec::H264 => &["libx264"],
            VideoCodec::Hevc => &["libx265"],
            VideoCodec::Av1 => &["libsvtav1", "libaom-av1"],
        };
        choices
            .iter()
            .copied()
            .find(|c| self.names.contains(*c))
            .ok_or_else(|| format!("Requires {}", choices.join(" or ")))
    }
    pub fn audio(&self, codec: AudioCodec) -> Result<&'static str, String> {
        let name = match codec {
            AudioCodec::Aac => "aac",
            AudioCodec::Mp3 => "libmp3lame",
            AudioCodec::Opus => "libopus",
            AudioCodec::Flac => "flac",
            AudioCodec::Wav => "pcm_s16le",
        };
        self.names
            .contains(name)
            .then_some(name)
            .ok_or_else(|| format!("Requires {name}"))
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Container {
    Mp4,
    Mov,
    Webm,
    Matroska,
    Mp3,
    Opus,
    Flac,
    Wav,
    M4a,
}
impl Container {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Webm => "webm",
            Self::Matroska => "mkv",
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::M4a => "m4a",
        }
    }
    /// The demuxer identifies the family. For families with several muxers, the
    /// suffix distinguishes MOV from MP4 and WebM from general Matroska.
    pub fn for_fast_trim(path: &Path, info: &MediaInfo) -> Result<Self, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let formats: Vec<_> = info.format.split(',').collect();
        let container = match ext.as_str() {
            "mp4" | "m4v" if formats.contains(&"mov") => Self::Mp4,
            "mov" if formats.contains(&"mov") => Self::Mov,
            "m4a" | "m4b" if formats.contains(&"mov") => Self::M4a,
            "mkv" | "mka" if formats.contains(&"matroska") => Self::Matroska,
            "webm" if formats.contains(&"webm") => Self::Webm,
            "opus" | "ogg" | "oga" if formats.contains(&"ogg") => Self::Opus,
            "mp3" if formats.contains(&"mp3") => Self::Mp3,
            "flac" if formats.contains(&"flac") => Self::Flac,
            "wav" | "wave" if formats.contains(&"wav") => Self::Wav,
            _ => {
                return Err(format!(
                    "Fast cut is unavailable for this container ({}).",
                    info.format
                ));
            }
        };
        // The stream-copy planner maps a single movie and all audio tracks.
        // Offer Fast only if those maps also retain every auxiliary stream.
        if info
            .streams
            .iter()
            .filter(|s| s.kind == Kind::Video)
            .count()
            > 1
        {
            return Err("Fast cut cannot retain multiple video streams.".into());
        }
        for stream in &info.streams {
            let supported = match stream.kind {
                Kind::Picture => {
                    info.video().is_none()
                        && (container.supports(Kind::Picture, &stream.codec)
                            || container == Self::Opus
                                && matches!(stream.codec.as_str(), "png" | "mjpeg"))
                }
                kind => container.supports(kind, &stream.codec),
            };
            if !supported {
                return Err(format!(
                    "Cannot stream-copy {} into {}.",
                    stream.codec,
                    container.ext()
                ));
            }
        }
        Ok(container)
    }

    fn muxer(self) -> &'static str {
        match self {
            Self::Matroska => "matroska",
            Self::M4a => "ipod",
            x => x.ext(),
        }
    }
    fn supports(self, kind: Kind, codec: &str) -> bool {
        use Container::*;
        match kind {
            Kind::Video => match self {
                Mp4 | Mov => {
                    matches!(codec, "h264" | "hevc" | "mpeg4" | "av1" | "mjpeg")
                        || (self == Mov && codec == "prores")
                }
                Webm => matches!(codec, "av1" | "vp8" | "vp9"),
                Matroska => matches!(
                    codec,
                    "h264"
                        | "hevc"
                        | "av1"
                        | "vp8"
                        | "vp9"
                        | "mpeg4"
                        | "mpeg1video"
                        | "mpeg2video"
                        | "ffv1"
                        | "prores"
                        | "theora"
                        | "mjpeg"
                        | "vc1"
                ),
                _ => false,
            },
            Kind::Audio => match self {
                Mp4 | M4a | Mov => {
                    matches!(codec, "aac" | "mp3" | "alac" | "ac3" | "eac3")
                        || (self == Mov && codec.starts_with("pcm_"))
                }
                Webm => matches!(codec, "opus" | "vorbis"),
                Matroska => {
                    matches!(
                        codec,
                        "aac"
                            | "mp2"
                            | "mp3"
                            | "opus"
                            | "vorbis"
                            | "flac"
                            | "alac"
                            | "ac3"
                            | "eac3"
                            | "dts"
                            | "truehd"
                            | "wavpack"
                    ) || codec.starts_with("pcm_")
                }
                Mp3 => codec == "mp3",
                Opus => codec == "opus",
                Flac => codec == "flac",
                Wav => codec.starts_with("pcm_"),
            },
            Kind::Subtitle => match self {
                Mp4 | Mov => codec == "mov_text",
                Webm => codec == "webvtt",
                Matroska => matches!(
                    codec,
                    "ass"
                        | "ssa"
                        | "subrip"
                        | "webvtt"
                        | "dvd_subtitle"
                        | "dvb_subtitle"
                        | "hdmv_pgs_subtitle"
                ),
                _ => false,
            },
            Kind::Picture => {
                matches!(self, Mp3 | Flac | Mp4 | Mov | M4a) && matches!(codec, "mjpeg" | "png")
            }
            Kind::Other => false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Video {
    pub codec: VideoCodec,
    pub quality: u8,
    pub max_height: Option<u32>,
}
impl Video {
    pub fn crf(self) -> u8 {
        let (low, high) = match self.codec {
            VideoCodec::H264 => (16, 36),
            VideoCodec::Hevc => (18, 40),
            VideoCodec::Av1 => (20, 48),
        };
        high - ((high - low) as u16 * self.quality.min(100) as u16 / 100) as u8
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Audio {
    Keep,
    Encode {
        codec: AudioCodec,
        kbps: Option<u32>,
    },
    Remove,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Copy {
        container: Container,
    },
    Encode {
        video: Option<Video>,
        audio: Audio,
        container: Container,
    },
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Save {
    NewCopy,
    ReplaceOriginal,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub source: PathBuf,
    pub trim: Option<(f64, f64)>,
    pub mode: Mode,
    pub save: Save,
}

impl Job {
    pub fn container(&self) -> Container {
        match self.mode {
            Mode::Copy { container } | Mode::Encode { container, .. } => container,
        }
    }
    fn output_extension(&self) -> &std::ffi::OsStr {
        let container = self.container();
        if matches!(self.mode, Mode::Copy { .. })
            && let Some(ext) = self.source.extension()
            && (ext.eq_ignore_ascii_case(container.ext())
                || matches!(
                    (container, ext.to_ascii_lowercase().to_str()),
                    (Container::Mp4, Some("m4v"))
                        | (Container::M4a, Some("m4b"))
                        | (Container::Opus, Some("ogg" | "oga"))
                        | (Container::Matroska, Some("mka"))
                        | (Container::Wav, Some("wave"))
                ))
        {
            return ext;
        }
        container.ext().as_ref()
    }

    pub fn replace_path(&self) -> PathBuf {
        self.source.with_extension(self.output_extension())
    }

    fn label(&self) -> &str {
        if self.trim.is_some() {
            "trimmed"
        } else {
            match self.mode {
                Mode::Encode {
                    video:
                        Some(Video {
                            max_height: Some(h),
                            ..
                        }),
                    ..
                } => match h {
                    480 => "480p",
                    720 => "720p",
                    1080 => "1080p",
                    2160 => "2160p",
                    _ => "converted",
                },
                Mode::Encode { video: None, .. } => self.container().ext(),
                _ => "converted",
            }
        }
    }
    pub(crate) fn candidate(&self, n: u64) -> PathBuf {
        let mut suffix = format!(" ({})", self.label());
        if n > 1 {
            suffix.push_str(&format!(" {n}"));
        }
        suffix.push('.');
        suffix.push_str(&self.output_extension().to_string_lossy());
        let stem = self.source.file_stem().unwrap_or_default();
        let mut len = stem.len().min(255 - suffix.len());
        if let Some(text) = stem.to_str() {
            len = text.floor_char_boundary(len);
        }
        let mut name = OsString::from_vec(stem.as_bytes()[..len].to_vec());
        name.push(suffix);
        self.source.with_file_name(name)
    }
    pub fn preview_name(&self) -> PathBuf {
        (1..)
            .map(|n| self.candidate(n))
            .find(|p| p.symlink_metadata().is_err())
            .unwrap()
    }
}

/// Plan without opening either path. Output must be a private staging file owned by the
/// caller; the runner supplies an inherited fd. Reject incompatible audio rather than
/// silently re-encoding it or dropping tracks. For an attached cover in Opus output,
/// the plan reads the Xiph picture comment from an ffmetadata input on fd 3.
pub fn arguments(
    job: &Job,
    info: &MediaInfo,
    enc: &Encoders,
    output: &Path,
) -> Result<Vec<OsString>, String> {
    arguments_with_artwork_fd(job, info, enc, output, 3)
}

// Public plans use fd 3 for the optional Opus picture comment input. The runner
// uses its actual anonymous fd to avoid reserving a descriptor in the GUI process.
fn arguments_with_artwork_fd(
    job: &Job,
    info: &MediaInfo,
    enc: &Encoders,
    output: &Path,
    art_fd: i32,
) -> Result<Vec<OsString>, String> {
    let container = job.container();
    let mut args = Vec::<OsString>::new();
    macro_rules! add { ($($x:expr),+ $(,)?) => { $(args.push(OsString::from($x));)+ }; }
    add!(
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-protocol_whitelist",
        "file,pipe",
        "-format_whitelist",
        DEMUXERS,
        "-threads",
        "4",
        "-filter_threads",
        "2"
    );
    let copy = matches!(job.mode, Mode::Copy { .. });
    let mut trim = Vec::new();
    if let Some((a, b)) = job.trim {
        if !(a.is_finite()
            && b.is_finite()
            && a >= 0.
            && a < b
            && (info.duration == 0. || b <= info.duration + 0.001))
        {
            return Err("Choose a start and end within the media duration".into());
        }
        trim = vec![
            "-ss".into(),
            format!("{a:.6}").into(),
            "-to".into(),
            format!("{b:.6}").into(),
        ];
    }
    if copy {
        args.append(&mut trim);
    }
    add!("-i", "/proc/self/fd/0");
    let opus_picture = artwork::opus_picture(job, info)?.is_some();
    if opus_picture {
        add!(
            "-protocol_whitelist",
            "pipe",
            "-f",
            "ffmetadata",
            "-i",
            format!("pipe:{art_fd}")
        );
    }
    args.append(&mut trim);
    let tracks = info
        .streams
        .iter()
        .filter(|s| s.kind == Kind::Audio)
        .count();
    let (video, audio) = match job.mode {
        Mode::Copy { .. } => {
            if job.trim.is_none()
                && job
                    .source
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(container.ext()))
            {
                return Err("Choose a trim range or a different container for stream copy".into());
            }
            if let Some(v) = info.video() {
                compatible(container, Kind::Video, &v.codec)?;
                add!("-map", "0:V:0?");
            }
            add!("-c", "copy", "-avoid_negative_ts", "make_zero");
            for s in &info.streams {
                if s.kind == Kind::Subtitle && container.supports(s.kind, &s.codec) {
                    add!("-map", format!("0:{}", s.index));
                }
            }
            (info.video().is_some(), Audio::Keep)
        }
        Mode::Encode { video, audio, .. } => {
            if let Some(v) = video {
                let src = info.video().ok_or("Source has no video stream")?;
                if v.quality > 100 || !matches!(v.max_height, None | Some(480 | 720 | 1080 | 2160))
                {
                    return Err("Unsupported quality or resolution".into());
                }
                compatible(
                    container,
                    Kind::Video,
                    match v.codec {
                        VideoCodec::H264 => "h264",
                        VideoCodec::Hevc => "hevc",
                        VideoCodec::Av1 => "av1",
                    },
                )?;
                let encoder = enc.video(v.codec)?;
                // Capital V excludes attached pictures, including covers before the movie stream.
                add!(
                    "-map",
                    "0:V:0?",
                    "-c:v",
                    encoder,
                    "-crf",
                    v.crf().to_string(),
                    "-threads:v",
                    "4"
                );
                if encoder == "libx265" {
                    add!("-x265-params", "pools=4");
                }
                if encoder == "libaom-av1" {
                    add!("-b:v", "0", "-cpu-used", "6");
                }
                let h = v
                    .max_height
                    .map_or_else(|| "ih".into(), |h| format!("min(ih,{h})"));
                add!(
                    "-vf",
                    format!(
                        "scale=w=iw:h='{h}':force_original_aspect_ratio=decrease:force_divisible_by=2"
                    )
                );
                if v.codec == VideoCodec::H264 && src.pixel_format != "yuv420p" {
                    add!("-pix_fmt", "yuv420p");
                }
            }
            (video.is_some(), audio)
        }
    };
    if !copy && job.trim.is_some() && !video && audio == Audio::Keep {
        return Err("Choose an audio encoder for an exact cut, or use stream copy".into());
    }
    if audio != Audio::Remove && tracks > 0 {
        if tracks > 1 && matches!(container, Container::Mp3 | Container::Flac | Container::Wav) {
            return Err(format!("{} supports only one audio track", container.ext()));
        }
        add!("-map", "0:a?");
        match audio {
            Audio::Keep => {
                for s in info.streams.iter().filter(|s| s.kind == Kind::Audio) {
                    compatible(container, Kind::Audio, &s.codec)?;
                }
                add!("-c:a", "copy");
            }
            Audio::Encode { codec, kbps } => {
                let id = match codec {
                    AudioCodec::Mp3 => "mp3",
                    AudioCodec::Aac => "aac",
                    AudioCodec::Opus => "opus",
                    AudioCodec::Flac => "flac",
                    AudioCodec::Wav => "pcm_s16le",
                };
                compatible(container, Kind::Audio, id)?;
                add!("-c:a", enc.audio(codec)?);
                if let Some(rate) = kbps {
                    if !(8..=512).contains(&rate)
                        || matches!(codec, AudioCodec::Flac | AudioCodec::Wav)
                    {
                        return Err("Unsupported audio bit rate".into());
                    }
                    add!("-b:a", format!("{rate}k"));
                }
            }
            Audio::Remove => unreachable!(),
        }
    } else if !video {
        return Err("No audio or video would be written".into());
    }
    if info.video().is_none()
        && matches!(
            container,
            Container::Mp3 | Container::Flac | Container::Mp4 | Container::Mov | Container::M4a
        )
    {
        for (n, s) in info
            .streams
            .iter()
            .filter(|s| s.kind == Kind::Picture)
            .enumerate()
        {
            let codec = if container.supports(s.kind, &s.codec) {
                "copy"
            } else if copy {
                return Err(format!(
                    "Cannot stream-copy a {} cover into {}",
                    s.codec,
                    container.ext()
                ));
            } else {
                "png"
            };
            add!(
                "-map",
                format!("0:{}", s.index),
                format!("-c:v:{n}"),
                codec,
                format!("-disposition:v:{n}"),
                "attached_pic"
            );
        }
    }
    add!("-map_metadata", "0");
    if opus_picture {
        add!("-map_metadata:s:a:0", "1:g");
        for (n, stream) in info
            .streams
            .iter()
            .filter(|s| s.kind == Kind::Audio)
            .enumerate()
        {
            add!(
                format!("-map_metadata:s:a:{n}"),
                format!("0:s:{}", stream.index)
            );
        }
    }
    if matches!(container, Container::Mp4 | Container::Mov | Container::M4a) {
        add!("-movflags", "+faststart");
    }
    let mut dest = OsString::from("file:");
    dest.push(output);
    add!(
        "-progress",
        "pipe:1",
        "-nostats",
        "-f",
        container.muxer(),
        dest
    );
    Ok(args)
}
fn compatible(container: Container, kind: Kind, codec: &str) -> Result<(), String> {
    container
        .supports(kind, codec)
        .then_some(())
        .ok_or_else(|| {
            format!(
                "{} cannot keep {codec} {kind:?}; choose another format or re-encode",
                container.ext()
            )
        })
}

/// Exclusive same-directory staging. ffmpeg reopens the descriptor (including for
/// faststart), never the directory entry. Only unlink or publish our own inode.
pub(super) struct Staged {
    path: PathBuf,
    file: File,
    pub source_id: Ident,
    source: File,
}
impl Staged {
    /// `source`: the opened source file, whose access rules a replacement takes over.
    fn new(job: &Job, source_id: Ident, source: File) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = job.source.with_file_name(format!(
                ".cockpit-media-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file,
                        source_id,
                        source,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn output_identity(&self) -> io::Result<Ident> {
        self.file.metadata().map(|m| Ident::of(&m))
    }
    /// Give the replacement the access rules of the file it replaces (group, permission bits,
    /// ACL), directly on the open descriptors and before it is published. Never lets anyone
    /// in whom the original kept out, even when this fails.
    pub(super) fn restore_source_permissions(&self) -> io::Result<()> {
        super::ops_ident::copy_access(&self.source, &self.file)
    }
    /// Restore private staging permissions if replacement publication fails and we fall back
    /// to publishing a new copy.
    pub(super) fn make_private(&self) -> io::Result<()> {
        self.file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
    }

    fn owns_path(&self) -> bool {
        self.file
            .metadata()
            .ok()
            .zip(self.path.symlink_metadata().ok())
            .is_some_and(|(a, b)| Ident::of(&a).same_object(&b))
    }
    pub(super) fn publish(&self, dest: &Path) -> io::Result<()> {
        if !self.owns_path() {
            return Err(io::Error::other("Staging file changed"));
        }
        rename_noreplace(&self.path, dest)
    }
    pub(super) fn publish_copy(&self, job: &Job) -> io::Result<PathBuf> {
        for n in 1.. {
            let path = job.candidate(n);
            match self.publish(&path) {
                Ok(()) => return Ok(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if self.owns_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Probe and encode the same open inode. The operations worker owns the subsequent
/// Trash transaction; nothing here ever opens a final destination for writing.
pub(super) fn encode(
    job: &Job,
    selected: Ident,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<Staged, String> {
    let input = launch::open_regular_file(&job.source).map_err(|e| e.to_string())?;
    let meta = input.metadata().map_err(|e| e.to_string())?;
    if !selected.unchanged(&meta) {
        return Err("Source changed since selection".into());
    }
    let info = probe_file(input.try_clone().map_err(|e| e.to_string())?, cancel)?;
    let source = input.try_clone().map_err(|e| e.to_string())?;
    let stage = Staged::new(job, Ident::of(&meta), source).map_err(|e| e.to_string())?;
    let fd = stage.file.as_raw_fd();
    let cover = artwork::comments(job, &info, &input, cancel)?;
    let mut ffmpeg = tool("ffmpeg")?;
    if let Some(file) = &cover {
        use std::os::unix::process::CommandExt;
        let cover_fd = file.as_raw_fd();
        // Clear CLOEXEC only in the child. Keep the parent File alive through run().
        unsafe {
            ffmpeg.pre_exec(move || {
                if libc::fcntl(cover_fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let args = arguments_with_artwork_fd(
        job,
        &info,
        encoders(),
        Path::new(&format!("/proc/self/fd/{fd}")),
        cover.as_ref().map_or(3, AsRawFd::as_raw_fd),
    )?;
    let duration = job.trim.map_or(info.duration, |(a, b)| b - a);
    let mut line = Vec::new();
    helper::run(
        ffmpeg.args(args),
        Some(input),
        Some(fd),
        cancel,
        Duration::from_secs(24 * 60 * 60),
        |bytes| {
            for &b in bytes {
                if b == b'\n' {
                    if let Some(us) = std::str::from_utf8(&line)
                        .ok()
                        .and_then(|s| s.strip_prefix("out_time_us="))
                        .and_then(|n| n.parse::<u64>().ok())
                        && duration > 0.
                    {
                        progress((us as f64 / 1e6 / duration).clamp(0., 1.) as f32);
                    }
                    line.clear();
                } else if line.len() < 4096 {
                    line.push(b);
                } else {
                    return Err("Invalid progress record".into());
                }
            }
            Ok(())
        },
    )?;
    if stage.file.metadata().map_err(|e| e.to_string())?.len() == 0 {
        return Err("Encoder produced an empty file".into());
    }
    stage.file.sync_all().map_err(|e| e.to_string())?;
    Ok(stage)
}

#[cfg(test)]
mod tests;
