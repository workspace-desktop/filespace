//! FFmpeg's Opus muxer takes a Vorbis METADATA_BLOCK_PICTURE comment rather than
//! an attached video stream. Supply it as a bounded ffmetadata input on an anonymous fd
//! (large covers exceed the kernel limit on a single command-line argument).
use super::*;
use std::io::{Seek, Write};
use std::os::fd::FromRawFd;

pub(super) fn opus_picture(job: &Job, info: &MediaInfo) -> Result<Option<&'static str>, String> {
    if job.container() != Container::Opus || info.video().is_some() {
        return Ok(None);
    }
    let mut pictures = info.streams.iter().filter(|s| s.kind == Kind::Picture);
    let Some(pic) = pictures.next() else {
        return Ok(None);
    };
    if pictures.next().is_some() {
        return Err("Choose FLAC or MP3 to retain multiple cover pictures".into());
    }
    Ok(Some(if pic.codec == "mjpeg" {
        "image/jpeg"
    } else {
        "image/png"
    }))
}

pub(super) fn comments(
    job: &Job,
    info: &MediaInfo,
    input: &File,
    cancel: &AtomicBool,
) -> Result<Option<File>, String> {
    let Some(mime) = opus_picture(job, info)? else {
        return Ok(None);
    };
    let pic = info
        .streams
        .iter()
        .find(|s| s.kind == Kind::Picture)
        .unwrap();
    let codec = if matches!(pic.codec.as_str(), "mjpeg" | "png") {
        "copy"
    } else {
        "png"
    };
    let mut picture = Vec::new();
    helper::run(
        tool("ffmpeg")?.args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            DEMUXERS,
            "-i",
            "/proc/self/fd/0",
            "-map",
            &format!("0:{}", pic.index),
            "-frames:v",
            "1",
            "-c:v",
            codec,
            "-threads:v",
            "1",
            "-f",
            "image2pipe",
            "pipe:1",
        ]),
        Some(input.try_clone().map_err(|e| e.to_string())?),
        None,
        cancel,
        Duration::from_secs(12),
        |chunk| {
            if picture.len() + chunk.len() > 16 * 1024 * 1024 {
                return Err("Cover exceeds the 16 MiB Opus picture limit".into());
            }
            picture.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    if picture.is_empty() {
        return Err("Could not read the embedded cover".into());
    }

    // FLAC picture block (Xiph Vorbis comment specification), network byte order.
    let mut block = Vec::with_capacity(32 + mime.len() + picture.len());
    block.extend(3u32.to_be_bytes()); // front cover
    block.extend((mime.len() as u32).to_be_bytes());
    block.extend(mime.as_bytes());
    for value in [0, pic.width, pic.height, 24, 0, picture.len() as u32] {
        block.extend(value.to_be_bytes());
    }
    block.extend(picture);
    let fd = unsafe { libc::memfd_create(c"filespace-cover".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    writeln!(
        file,
        ";FFMETADATA1\nMETADATA_BLOCK_PICTURE={}",
        base64::display::Base64Display::new(&block, &base64::engine::general_purpose::STANDARD)
    )
    .map_err(|e| e.to_string())?;
    file.rewind().map_err(|e| e.to_string())?;
    Ok(Some(file))
}
