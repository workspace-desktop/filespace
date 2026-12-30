//! Standard MIDI and RIFF MIDI rendered to seekable 48 kHz stereo float PCM.
//! An optional anonymous disk file retains the leading PCM for fast rewinds.
mod bank;

use crate::fs::tracker::{FRAME_BYTES, SAMPLE_RATE};
use midly::{Format, MetaMessage, Timing, TrackEventKind};
use rustysynth::{Synthesizer, SynthesizerSettings};
use std::fs::File;
use std::io;
use std::os::{fd::AsRawFd, unix::fs::FileExt};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_EVENTS: usize = 1_000_000;
const MAX_FRAMES: u64 = 3600 * SAMPLE_RATE as u64;
const CACHE_BYTES: u64 = 220 * 1024 * 1024;
const BLOCK_BYTES: usize = BLOCK * FRAME_BYTES as usize;
const MAX_BLOCK_EVENTS: usize = 1024;
const DENSE: &str = "MIDI exceeds 1024 events in one audio block";
const TAIL: u64 = 2 * SAMPLE_RATE as u64;
const BLOCK: usize = 1024;
pub const DAMAGED: &str = "This MIDI file is damaged";

pub fn is_midi_name(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["mid", "midi", "kar", "rmi"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    })
}

/// Probe the open descriptor without changing the offset used by the decoder.
pub fn has_header(file: &File) -> bool {
    let mut head = [0; 14];
    let Ok(n) = file.read_at(&mut head, 0) else {
        return false;
    };
    if n >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"RMID" {
        return true;
    }
    if n != 14 || &head[..8] != b"MThd\0\0\0\x06" {
        return false;
    }
    let format = u16::from_be_bytes([head[8], head[9]]);
    let tracks = u16::from_be_bytes([head[10], head[11]]);
    let division = u16::from_be_bytes([head[12], head[13]]);
    let valid_division = if division & 0x8000 == 0 {
        division != 0
    } else {
        matches!(head[12] as i8, -24 | -25 | -29 | -30) && head[13] != 0
    };
    matches!((format, tracks), (0, 1) | (1 | 2, 1..)) && valid_division
}

/// Both preview workers use the same classification, including the parse fallback.
/// A module title can even contain the entire 14-byte SMF header.
pub(crate) enum Sequence {
    Midi(Song),
    Module,
    Other,
}

pub(crate) fn classify(file: &File, path: &Path, cancel: &AtomicBool) -> Result<Sequence, String> {
    let named_midi = is_midi_name(path);
    let error = if has_header(file) {
        match Song::load(file, cancel) {
            Ok(song) => return Ok(Sequence::Midi(song)),
            Err(e) => Some(e),
        }
    } else {
        None
    };
    if (named_midi || crate::fs::tracker::is_module_name(path))
        && crate::fs::tracker::has_header(file)
    {
        Ok(Sequence::Module)
    } else if named_midi {
        Err(error.unwrap_or_else(|| DAMAGED.into()))
    } else {
        Ok(Sequence::Other)
    }
}

#[derive(Clone, Copy)]
enum Message {
    Midi([u8; 3]),
    Tempo(u32),
    Reset,
    Release,
}

pub(crate) struct Song {
    // Absolute PCM frame positions, including tempo and SMPTE timing.
    events: Vec<(u64, Message)>,
    frames: u64,
}

impl Song {
    fn parse(data: &[u8], cancel: &AtomicBool) -> Result<Self, String> {
        std::panic::catch_unwind(|| Self::score(data, cancel)).map_err(|_| DAMAGED.to_owned())?
    }

    fn score(data: &[u8], cancel: &AtomicBool) -> Result<Self, String> {
        let (header, tracks) = midly::parse(data).map_err(|_| DAMAGED)?;
        let expected = tracks.size_hint().0;
        if expected == 0 || (header.format == Format::SingleTrack && expected != 1) {
            return Err(DAMAGED.into());
        }
        let mut events = Vec::new();
        let mut end_tick = 0;
        let mut count = 0usize;
        let mut track_count = 0;
        for track in tracks {
            let mut tick = if header.format == Format::Sequential {
                end_tick
            } else {
                0
            };
            if header.format == Format::Sequential && track_count > 0 {
                events.push((tick, Message::Reset));
            }
            track_count += 1;
            let mut ended = false;
            let mut same_tick = 0;
            for event in track.map_err(|_| DAMAGED)? {
                if count.is_multiple_of(1024) && cancel.load(Ordering::Acquire) {
                    return Err("Cancelled".into());
                }
                count += 1;
                if count > MAX_EVENTS {
                    return Err("MIDI exceeds one million events".into());
                }
                let event = event.map_err(|_| DAMAGED)?;
                if event.delta.as_int() != 0 {
                    same_tick = 0;
                }
                same_tick += 1;
                if same_tick > MAX_BLOCK_EVENTS {
                    return Err(DENSE.into());
                }
                tick += u64::from(event.delta.as_int());
                match event.kind {
                    TrackEventKind::Midi { channel, message } => {
                        let mut bytes = [0; 3];
                        midly::live::LiveEvent::Midi { channel, message }
                            .write(&mut &mut bytes[..])
                            .map_err(|_| DAMAGED)?;
                        events.push((tick, Message::Midi(bytes)));
                    }
                    TrackEventKind::Meta(MetaMessage::Tempo(tempo)) => {
                        if tempo.as_int() == 0 {
                            return Err(DAMAGED.into());
                        }
                        events.push((tick, Message::Tempo(tempo.as_int())));
                    }
                    TrackEventKind::Meta(MetaMessage::EndOfTrack) => {
                        ended = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !ended {
                return Err(DAMAGED.into());
            }
            end_tick = end_tick.max(tick);
        }
        if track_count != expected {
            return Err(DAMAGED.into());
        }
        events.push((end_tick, Message::Release));
        // Stable ordering preserves simultaneous program, controller and note events.
        events.sort_by_key(|e| e.0);
        let mut seconds = 0.;
        let mut last_tick = 0;
        let mut tempo = 500_000;
        let mut block = 0;
        let mut block_events = 0;
        for (tick, message) in &mut events {
            let seconds_per_tick = match header.timing {
                Timing::Metrical(ppq) => f64::from(tempo) / (1e6 * f64::from(ppq.as_int())),
                Timing::Timecode(fps, subframes) => {
                    1. / (f64::from(fps.as_f32()) * f64::from(subframes))
                }
            };
            if !seconds_per_tick.is_finite() {
                return Err(DAMAGED.into());
            }
            seconds += (*tick - last_tick) as f64 * seconds_per_tick;
            last_tick = *tick;
            *tick = (seconds * f64::from(SAMPLE_RATE)).round() as u64;
            if *tick > MAX_FRAMES {
                return Err("MIDI exceeds the 60-minute playback limit".into());
            }
            let event_block = *tick / BLOCK as u64;
            if event_block != block {
                block_events = 0;
                block = event_block;
            }
            block_events += 1;
            if block_events > MAX_BLOCK_EVENTS {
                return Err(DENSE.into());
            }
            match message {
                Message::Tempo(value) => tempo = *value,
                Message::Reset => tempo = 500_000,
                _ => {}
            }
        }
        let frames = events.last().ok_or(DAMAGED)?.0 + TAIL;
        events.retain(|e| !matches!(e.1, Message::Tempo(_)));
        Ok(Self { events, frames })
    }

    fn load(file: &File, cancel: &AtomicBool) -> Result<Self, String> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size > MAX_FILE {
            return Err("MIDI exceeds the 16 MiB file limit".into());
        }
        let mut bytes = vec![0; size as usize];
        file.read_exact_at(&mut bytes, 0)
            .map_err(|e| e.to_string())?;
        Self::parse(&bytes, cancel)
    }
}

struct Renderer {
    synth: Synthesizer,
    event: usize,
    /// First frame past the buffered block (zero before the first render).
    rendered: u64,
    pcm: [u8; BLOCK_BYTES],
    // RustySynth exposes neither active voices nor its effect delay lines.
    // Never skip while a key or sustain pedal could keep a voice alive.
    keys: [u128; 16],
    pedals: u16,
    quiet_frames: u64,
    idle: bool,
}

impl Renderer {
    fn new(font: &Arc<rustysynth::SoundFont>) -> Result<Self, String> {
        let synth = Synthesizer::new(font, &SynthesizerSettings::new(SAMPLE_RATE as i32))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            synth,
            event: 0,
            rendered: 0,
            pcm: [0; BLOCK_BYTES],
            keys: [0; 16],
            pedals: 0,
            quiet_frames: 0,
            idle: true,
        })
    }

    fn midi(&mut self, status: u8, key: u8, value: u8) {
        let channel = usize::from(status & 15);
        match (status & 0xf0, key, value) {
            (0x80, _, _) | (0x90, _, 0) => self.keys[channel] &= !(1 << key),
            (0x90, _, _) => {
                self.keys[channel] |= 1 << key;
                self.idle = false;
                self.quiet_frames = 0;
            }
            (0xb0, 64, 64..) => self.pedals |= 1 << channel,
            (0xb0, 64 | 121, _) => self.pedals &= !(1 << channel),
            (0xb0, 120 | 123, _) => self.keys[channel] = 0,
            _ => {}
        }
        self.synth.process_midi_message(
            channel as i32,
            (status & 0xf0).into(),
            key.into(),
            value.into(),
        );
    }

    fn block(&mut self, song: &Song, stop: &AtomicBool, cancelled: &AtomicBool) -> io::Result<()> {
        let mut left = [0.; BLOCK];
        let mut right = [0.; BLOCK];
        let end = self.rendered + BLOCK as u64;
        let mut start = 0;
        while let Some(&(frame, message)) = song.events.get(self.event) {
            if frame >= end {
                break;
            }
            if stop.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let at = (frame - self.rendered) as usize;
            if !self.idle {
                self.synth
                    .render(&mut left[start..at], &mut right[start..at]);
            }
            match message {
                Message::Midi([status, a, b]) => self.midi(status, a, b),
                Message::Reset => {
                    self.synth.reset();
                    self.keys = [0; 16];
                    self.pedals = 0;
                    self.idle = true;
                }
                Message::Release => {
                    for channel in 0..16 {
                        self.synth.process_midi_message(channel, 0xb0, 64, 0);
                    }
                    self.synth.note_off_all(false);
                    self.keys = [0; 16];
                    self.pedals = 0;
                }
                Message::Tempo(_) => unreachable!("tempo resolved when loading the score"),
            }
            self.event += 1;
            start = at;
        }
        if !self.idle {
            self.synth.render(&mut left[start..], &mut right[start..]);
            // Let released notes and effects decay before eliding a rest. A
            // quiet attack, a held note and a sustained chord must keep running.
            if self.pedals == 0
                && self.keys == [0; 16]
                && left.iter().chain(&right).all(|s| s.abs() <= 1e-6)
            {
                self.quiet_frames += BLOCK as u64;
                if self.quiet_frames >= TAIL {
                    self.synth.note_off_all(true);
                    self.idle = true;
                }
            } else {
                self.quiet_frames = 0;
            }
        }
        for ((bytes, l), r) in self.pcm.chunks_exact_mut(8).zip(left).zip(right) {
            bytes[..4].copy_from_slice(&l.to_le_bytes());
            bytes[4..].copy_from_slice(&r.to_le_bytes());
        }
        self.rendered = end;
        Ok(())
    }
}

pub struct Source {
    song: Arc<Song>,
    bank: bank::Bank,
    stop: Arc<AtomicBool>,
    // Prepare the first reader here so decoder selection can fall back if it fails.
    first: Mutex<Option<Box<Stream>>>,
}

impl Source {
    pub fn open(
        song: Song,
        path: &Path,
        preferred: &Path,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let bank = bank::for_song(preferred, path, &stop)?;
        let song = Arc::new(song);
        let first = Stream::new(song.clone(), &bank, stop.clone())?;
        Ok(Self {
            song,
            bank,
            stop,
            first: Mutex::new(Some(Box::new(first))),
        })
    }

    pub fn reader(&self) -> Result<Box<Stream>, String> {
        if let Some(first) = self.first.lock().unwrap().take() {
            return Ok(first);
        }
        Stream::new(self.song.clone(), &self.bank, self.stop.clone()).map(Box::new)
    }

    pub fn instruments(&self) -> (&str, Option<&str>) {
        (&self.bank.label, self.bank.warning.as_deref())
    }
}

/// Holes in the prefix represent silent blocks. Only bytes below `valid` have
/// been synthesized. Dropping this optional cache never affects the live renderer.
struct PrefixCache {
    file: File,
    limit: u64,
    valid: u64,
}

impl PrefixCache {
    fn open(dir: &Path, limit: u64) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let file = tempfile::tempfile_in(dir)?;
        let mut stat = std::mem::MaybeUninit::uninit();
        // fstatfs initializes stat on success. XDG_CACHE_HOME can itself be tmpfs.
        if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        const RAMFS_MAGIC: libc::c_long = 0x858458f6_u32 as libc::c_long; // linux/magic.h
        if matches!(
            unsafe { stat.assume_init() }.f_type,
            libc::TMPFS_MAGIC | RAMFS_MAGIC
        ) {
            return Err(io::Error::other("Memory-backed cache directory"));
        }
        file.set_len(limit)?;
        Ok(Self {
            file,
            limit,
            valid: 0,
        })
    }

    fn extend(&mut self, render: &Renderer, silent: bool) -> io::Result<()> {
        let end = (render.rendered * FRAME_BYTES).min(self.limit);
        if end > self.valid {
            if !silent {
                self.file
                    .write_all_at(&render.pcm[..(end - self.valid) as usize], self.valid)?;
            }
            self.valid = end;
        }
        Ok(())
    }
}

struct Reader {
    render: Renderer,
    cache: Option<PrefixCache>,
}

pub struct Stream {
    song: Arc<Song>,
    font: Arc<rustysynth::SoundFont>,
    reader: Mutex<Reader>,
    offset: Mutex<u64>,
    stop: Arc<AtomicBool>,
    cancelled: AtomicBool,
}

impl Stream {
    fn new(song: Arc<Song>, bank: &bank::Bank, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let dir = dirs::cache_dir().map(|dir| dir.join("filespace"));
        Self::with_cache(song, bank, stop, dir.as_deref(), CACHE_BYTES)
    }

    fn with_cache(
        song: Arc<Song>,
        bank: &bank::Bank,
        stop: Arc<AtomicBool>,
        dir: Option<&Path>,
        budget: u64,
    ) -> Result<Self, String> {
        let limit = budget.min(song.frames * FRAME_BYTES);
        let cache = dir.and_then(|dir| PrefixCache::open(dir, limit).ok());
        Ok(Self {
            song,
            font: bank.font.clone(),
            reader: Mutex::new(Reader {
                render: Renderer::new(&bank.font)?,
                cache,
            }),
            offset: Mutex::new(0),
            stop,
            cancelled: AtomicBool::new(false),
        })
    }

    pub fn size(&self) -> u64 {
        self.song.frames * FRAME_BYTES
    }

    fn interrupted(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire)
    }

    pub fn seek(&self, offset: u64) -> io::Result<u64> {
        if self.interrupted() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // libmpv also probes EOF. Defer synthesis until it actually requests bytes.
        let offset = offset.min(self.size());
        *self.offset.lock().unwrap() = offset;
        Ok(offset)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn read(&self, out: &mut [u8]) -> io::Result<usize> {
        if self.interrupted() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut reader = self.reader.lock().unwrap();
        let Reader { render: r, cache } = &mut *reader;
        let offset = *self.offset.lock().unwrap();
        let len = (out.len() as u64).min(self.size() - offset) as usize;
        if len == 0 {
            return Ok(0);
        }
        let mut written = 0;
        while written < len {
            if self.interrupted() || *self.offset.lock().unwrap() != offset {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let pos = offset + written as u64;
            let block_end = r.rendered * FRAME_BYTES;
            if pos < block_end.saturating_sub(BLOCK_BYTES as u64) {
                if let Some(prefix) = cache
                    && pos < prefix.valid
                {
                    let n = (len - written).min((prefix.valid - pos) as usize);
                    if prefix
                        .file
                        .read_exact_at(&mut out[written..written + n], pos)
                        .is_ok()
                    {
                        written += n;
                        continue;
                    }
                    *cache = None;
                }
                // RustySynth's reset does not rewind its effect phases. Recreate
                // the synth so replay matches the original render byte for byte.
                *r = Renderer::new(&self.font).map_err(io::Error::other)?;
                continue;
            }
            if pos < block_end {
                let start = (pos % BLOCK_BYTES as u64) as usize;
                let n = (len - written).min(BLOCK_BYTES - start);
                out[written..written + n].copy_from_slice(&r.pcm[start..start + n]);
                written += n;
                continue;
            }
            let target_block = pos / BLOCK_BYTES as u64;
            let next_event_block = self
                .song
                .events
                .get(r.event)
                .map_or(u64::MAX, |e| e.0 / BLOCK as u64);
            let until = (target_block + 1).min(next_event_block) * BLOCK as u64;
            let silent = r.idle && until > r.rendered;
            if silent {
                r.pcm.fill(0);
                r.rendered = until;
            } else {
                r.block(&self.song, &self.stop, &self.cancelled)?;
            }
            if let Some(prefix) = cache
                && prefix.extend(r, silent).is_err()
            {
                *cache = None;
            }
        }
        let mut cursor = self.offset.lock().unwrap();
        if self.interrupted() || *cursor != offset {
            return Err(io::ErrorKind::Interrupted.into());
        }
        *cursor += len as u64;
        Ok(len)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_time::Work;
    use rustysynth::SoundFont;
    use std::io::Write;

    fn parse(data: &[u8]) -> Result<Song, String> {
        Song::parse(data, &AtomicBool::new(false))
    }

    fn smf(format: u16, division: u16, tracks: &[&[u8]]) -> Vec<u8> {
        let mut bytes = b"MThd\0\0\0\x06".to_vec();
        for word in [format, tracks.len() as u16, division] {
            bytes.extend(word.to_be_bytes());
        }
        for track in tracks {
            bytes.extend(b"MTrk");
            bytes.extend((track.len() as u32).to_be_bytes());
            bytes.extend(*track);
        }
        bytes
    }
    const NOTES: &[u8] = &[0, 0x90, 60, 110, 96, 0x80, 60, 0, 0, 0xff, 0x2f, 0];

    pub(crate) fn write_song_and_bank(folder: &Path) -> std::path::PathBuf {
        let path = folder.join("preview.mid");
        std::fs::write(&path, smf(0, 96, &[NOTES])).unwrap();
        std::fs::write(path.with_extension("sf2"), bank::basic_bank().unwrap()).unwrap();
        path
    }

    fn test_bank() -> bank::Bank {
        let font = SoundFont::new(&mut bank::basic_bank().unwrap().as_slice()).unwrap();
        bank::Bank {
            font: Arc::new(font),
            label: String::new(),
            warning: None,
        }
    }

    fn stream(data: &[u8]) -> Stream {
        Stream::new(Arc::new(parse(data).unwrap()), &test_bank(), Arc::default()).unwrap()
    }

    #[test]
    fn reads_and_seeks_are_byte_exact_including_release_and_eof() {
        let data = smf(0, 96, &[NOTES]);
        let s = stream(&data);
        assert_eq!(s.size(), (24000 + TAIL) * 8);
        let mut pcm = vec![0; s.size() as usize];
        assert_eq!(s.read(&mut pcm).unwrap(), pcm.len());
        assert_eq!(s.read(&mut [0; 1]).unwrap(), 0);
        let samples: Vec<_> = pcm
            .chunks_exact(4)
            .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
            .collect();
        assert!(samples.iter().all(|v| v.is_finite()));
        for part in [&samples[..48000], &samples[48000..]] {
            assert!(part.iter().any(|v| v.abs() > 0.0001));
        }
        let other = stream(&data);
        for at in [
            0,
            12345,
            193757,
            4483,
            pcm.len() - 17,
            pcm.len(),
            usize::MAX,
        ] {
            let at = at as u64;
            let position = at.min(s.size());
            for reader in [&s, &other] {
                assert_eq!(reader.seek(at).unwrap(), position);
                let mut chunk = [0; 9973];
                let n = reader.read(&mut chunk).unwrap();
                assert_eq!(n, chunk.len().min(pcm.len() - position as usize));
                assert_eq!(&chunk[..n], &pcm[position as usize..position as usize + n]);
            }
        }
        s.seek(0).unwrap();
        s.stop.store(true, Ordering::Relaxed);
        assert_eq!(
            s.read(&mut [0; 128]).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    fn delta(ticks: u32) -> Vec<u8> {
        let mut bytes = vec![(ticks & 127) as u8];
        let mut n = ticks >> 7;
        while n > 0 {
            bytes.push((n as u8 & 127) | 128);
            n >>= 7;
        }
        bytes.reverse();
        bytes
    }

    #[test]
    fn hour_long_sparse_song_opens_plays_and_seeks_to_the_last_note() {
        let mut track = NOTES[..8].to_vec();
        track.extend(delta(3600 * 192 - 192));
        track.extend_from_slice(&NOTES[1..]);
        let dir = tempfile::tempdir().unwrap();
        let path = write_song_and_bank(dir.path());
        std::fs::write(&path, smf(0, 96, &[&track])).unwrap();
        let stop = AtomicBool::new(false);
        let Sequence::Midi(song) = classify(&File::open(&path).unwrap(), &path, &stop).unwrap()
        else {
            panic!("expected MIDI");
        };
        let player = Source::open(song, &path, Path::new(""), Arc::new(stop))
            .unwrap()
            .reader()
            .unwrap();
        assert_eq!(player.size(), (MAX_FRAMES + TAIL) * FRAME_BYTES);
        for at in [0, (MAX_FRAMES - 24000) * FRAME_BYTES] {
            player.seek(at).unwrap();
            let mut pcm = [0; 32000];
            assert_eq!(player.read(&mut pcm).unwrap(), pcm.len());
            assert!(pcm.iter().any(|&b| b != 0));
        }
        let reader = player.reader.lock().unwrap();
        if let Some(cache) = &reader.cache {
            use std::os::unix::fs::MetadataExt;
            let stat = cache.file.metadata().unwrap();
            assert_eq!(stat.nlink(), 0);
            assert_eq!(stat.len(), CACHE_BYTES);
            assert!(stat.blocks() * 512 < 4 * 1024 * 1024);
        }
    }

    #[test]
    fn bounded_prefix_and_uncached_rewinds_match_a_linear_render() {
        let data = smf(0, 96, &[NOTES]);
        let linear = stream(&data);
        let mut pcm = vec![0; linear.size() as usize];
        linear.read(&mut pcm).unwrap();
        const BUDGET: u64 = 3 * BLOCK_BYTES as u64;
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("regular-file");
        File::create(&invalid).unwrap();
        for failure in ["none", "create", "write", "read"] {
            let path = if failure == "create" {
                &invalid
            } else {
                dir.path()
            };
            let player = Stream::with_cache(
                Arc::new(parse(&data).unwrap()),
                &test_bank(),
                Arc::default(),
                Some(path),
                BUDGET,
            )
            .unwrap();
            {
                let mut reader = player.reader.lock().unwrap();
                if failure == "create" {
                    assert!(reader.cache.is_none());
                } else {
                    // Exercise the file I/O paths even on builders with a tmpfs cache directory.
                    let file = tempfile::tempfile_in(dir.path()).unwrap();
                    file.set_len(BUDGET).unwrap();
                    reader.cache = Some(PrefixCache {
                        file,
                        limit: BUDGET,
                        valid: 0,
                    });
                    if failure == "write" {
                        reader.cache.as_mut().unwrap().file =
                            File::options().write(true).open("/dev/full").unwrap();
                    }
                }
            }
            for at in [91111, 177, BUDGET - 153, 80123, 12345] {
                player.seek(at).unwrap();
                let mut got = [0; 9973];
                assert_eq!(player.read(&mut got).unwrap(), got.len());
                assert_eq!(
                    &got,
                    &pcm[at as usize..at as usize + got.len()],
                    "{failure} at {at}"
                );
                let mut reader = player.reader.lock().unwrap();
                if failure == "read" && at == 91111 {
                    reader.cache.as_mut().unwrap().file.set_len(0).unwrap();
                } else if failure == "none" {
                    let cache = reader.cache.as_ref().unwrap();
                    assert_eq!(cache.file.metadata().unwrap().len(), BUDGET);
                    assert_eq!(cache.valid, BUDGET);
                } else {
                    assert!(reader.cache.is_none());
                }
            }
        }
    }

    #[test]
    fn rejects_a_million_simultaneous_events_and_density_across_tracks() {
        let mut track = [0, 0xb0, 7, 100].repeat(1_000_000);
        track.extend([0, 0xff, 0x2f, 0]);
        let data = smf(0, 96, &[&track]);
        let start = Work::now();
        assert_eq!(parse(&data).err().as_deref(), Some(DENSE));
        eprintln!("Dense score rejected in {:?}", start.elapsed());
        assert!(start.elapsed() < std::time::Duration::from_millis(500));

        let mut small = [0, 0xb0, 7, 100].repeat(MAX_BLOCK_EVENTS / 2);
        small.extend([1, 0xff, 0x2f, 0]);
        assert_eq!(
            parse(&smf(1, 96, &[&small, &small, &small]))
                .err()
                .as_deref(),
            Some(DENSE)
        );
    }

    fn dense_song() -> Vec<u8> {
        let mut track = vec![0, 0xc0, 16];
        for key in 32..96 {
            track.extend([0, 0x90, key, 100]);
        }
        for tick in 0..60_000 {
            track.extend([1, 0xb0, 1, (tick % 128) as u8]);
        }
        track.extend([0, 0xff, 0x2f, 0]);
        smf(0, 50, &[&track])
    }

    #[test]
    fn cancel_and_player_drop_interrupt_in_flight_catchup() {
        use std::time::{Duration, Instant};
        for drop_player in [false, true] {
            let player = Arc::new(stream(&dense_song()));
            player.seek(player.size() - 8).unwrap();
            let worker = player.clone();
            let done = std::thread::spawn(move || worker.read(&mut [0; 8]));
            let start = Instant::now();
            while player.reader.try_lock().is_ok() {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            let start = Instant::now();
            if drop_player {
                player.stop.store(true, Ordering::Release);
            } else {
                player.cancel();
            }
            assert_eq!(
                done.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            assert!(player.seek(0).is_err());
            eprintln!("Catch-up stopped in {:?}", start.elapsed());
            assert!(start.elapsed() < Duration::from_millis(250));
        }
    }

    /// Device-free release benchmark at the duration and polyphony limits.
    #[test]
    #[ignore]
    fn dense_midi_seek_timing() {
        use std::time::{Duration, Instant};
        let player = stream(&dense_song());
        let start = Instant::now();
        player.seek(player.size() - 8).unwrap();
        assert_eq!(player.read(&mut [0; 8]).unwrap(), 8);
        let cold = start.elapsed();
        let start = Instant::now();
        let bytes = 1024 * 1024;
        player
            .seek(player.size() - TAIL * FRAME_BYTES - bytes)
            .unwrap();
        let mut pcm = vec![0; bytes as usize];
        assert_eq!(player.read(&mut pcm).unwrap(), pcm.len());
        let rewind = start.elapsed();
        assert!(pcm.iter().any(|b| *b != 0));
        eprintln!(
            "10 min, 64 voices, 60k controllers: cold seek {cold:?}, backward seek + 1 MiB read {rewind:?}"
        );
        assert!(rewind < Duration::from_millis(100));
    }

    /// Fresh reader for each seek. Render to memory only, including the first
    /// output block at the target, with the production disk-cache settings.
    #[test]
    #[ignore]
    fn sixteen_voice_cold_seek_timing() {
        let mut track = Vec::new();
        // Four instrumental sections, each with a four-note chord. Revoice
        // every two seconds at 120 BPM instead of sustaining a single chord.
        for (ch, program) in [0, 24, 48, 73].into_iter().enumerate() {
            track.extend([0, 0xc0 + ch as u8, program]);
        }
        for bar in 0..1800 {
            let root = [48, 53, 55, 50][bar % 4];
            for edge in [0x90, 0x80] {
                for ch in 0..4 {
                    for (i, interval) in [0, 4, 7, 12].into_iter().enumerate() {
                        track.extend(delta(if edge == 0x80 && ch == 0 && i == 0 {
                            384
                        } else {
                            0
                        }));
                        track.extend([edge + ch, root + ch * 5 + interval, 80]);
                    }
                }
            }
        }
        track.extend([0, 0xff, 0x2f, 0]);
        let data = smf(0, 96, &[&track]);
        for minutes in [10, 30, 60] {
            let player = stream(&data);
            assert!(
                player.reader.lock().unwrap().cache.is_some(),
                "benchmark requires a disk cache"
            );
            let start = std::time::Instant::now();
            player
                .seek(minutes * 60 * SAMPLE_RATE as u64 * FRAME_BYTES)
                .unwrap();
            let mut pcm = [0; BLOCK_BYTES];
            assert_eq!(player.read(&mut pcm).unwrap(), pcm.len());
            assert!(pcm.iter().any(|&b| b != 0));
            eprintln!("{minutes} min, 16 voices: {:?}", start.elapsed());
        }
    }

    #[test]
    fn basic_bank_responds_to_program_changes_and_channel_ten() {
        let audition = |channel, program| {
            let mut notes = vec![0, 0xc0 | channel, program];
            let mut track = NOTES.to_vec();
            track[1] |= channel;
            track[5] |= channel;
            notes.extend(track);
            let player = stream(&smf(0, 96, &[&notes]));
            let mut pcm = vec![0; 32000];
            assert_eq!(player.read(&mut pcm).unwrap(), pcm.len());
            assert!(
                pcm.chunks_exact(4)
                    .any(|s| f32::from_le_bytes(s.try_into().unwrap()).abs() > 0.001)
            );
            pcm
        };
        let piano = audition(0, 0);
        let organ = audition(0, 16);
        let drums = audition(9, 0);
        assert!(piano != organ && piano != drums && organ != drums);
    }

    #[test]
    fn handles_rmid_tempo_map_smpte_and_independent_tracks() {
        let tempo = [48, 0xff, 0x51, 3, 0x0f, 0x42, 0x40, 0, 0xff, 0x2f, 0];
        let midi = smf(1, 96, &[&tempo, NOTES]);
        let mut body = b"RMIDJUNK\x01\0\0\0x\0data".to_vec();
        body.extend((midi.len() as u32).to_le_bytes());
        body.extend(&midi);
        if midi.len() % 2 == 1 {
            body.push(0);
        }
        let mut riff = b"RIFF".to_vec();
        riff.extend((body.len() as u32).to_le_bytes());
        riff.extend(body);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&riff).unwrap();
        assert!(has_header(&file));
        assert_eq!(parse(&riff).unwrap().frames, 36000 + TAIL);
        assert_eq!(
            parse(&smf(2, 96, &[NOTES, NOTES])).unwrap().frames,
            48000 + TAIL
        );
        // 24 fps and 4 ticks/frame: 96 ticks is exactly one second.
        assert_eq!(
            parse(&smf(0, 0xe804, &[NOTES])).unwrap().frames,
            48000 + TAIL
        );
    }

    #[test]
    fn rejects_damaged_and_oversized_scores_before_synthesis() {
        for data in [
            b"junk".to_vec(),
            b"MThd".to_vec(),
            smf(0, 0, &[NOTES]),
            smf(1, 96, &[]),
            smf(0, 96, &[&[0, 0x90, 60]]),
            smf(0, 96, &[&[0, 0xff, 1, 0xff, 0xff, 0xff, 0x7f]]),
            smf(0, 96, &[&NOTES[..8]]),
            smf(0, 96, &[&[0, 0xff, 0x51, 3, 0, 0, 0, 0, 0xff, 0x2f, 0]]),
        ] {
            assert_eq!(parse(&data).err().as_deref(), Some(DAMAGED));
        }
        let long = smf(0, 1, &[&[0xff, 0xff, 0xff, 0x7f, 0xff, 0x2f, 0]]);
        assert!(parse(&long).err().unwrap().contains("60-minute"));
        let file = tempfile::tempfile().unwrap();
        file.set_len(MAX_FILE + 1).unwrap();
        assert!(
            Song::load(&file, &AtomicBool::new(false))
                .err()
                .unwrap()
                .contains("16 MiB")
        );
    }
}
