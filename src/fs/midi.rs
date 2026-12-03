//! Standard MIDI and RIFF MIDI rendered to seekable 48 kHz stereo float PCM.
//! Only the score and one block of audio are retained, regardless of duration.
mod bank;

use crate::fs::tracker::{FRAME_BYTES, SAMPLE_RATE};
use midly::{Format, MetaMessage, Timing, TrackEventKind};
use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_EVENTS: usize = 1_000_000;
const MAX_SECONDS: f64 = 3. * 3600.;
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
    let mut head = [0; 12];
    file.read_at(&mut head, 0).is_ok_and(|n| {
        head[..n].starts_with(b"MThd")
            || (n == 12 && &head[..4] == b"RIFF" && &head[8..] == b"RMID")
    })
}

#[derive(Clone, Copy)]
enum Message {
    Midi([u8; 3]),
    Tempo(u32),
    Reset,
    Release,
}

struct Song {
    // Absolute PCM frame positions, including tempo and SMPTE timing.
    events: Vec<(u64, Message)>,
    frames: u64,
}

impl Song {
    fn parse(data: &[u8]) -> Result<Self, String> {
        std::panic::catch_unwind(|| Self::score(data)).map_err(|_| DAMAGED.to_owned())?
    }

    fn score(data: &[u8]) -> Result<Self, String> {
        let (header, tracks) = midly::parse(data).map_err(|_| DAMAGED)?;
        let expected = tracks.size_hint().0;
        if expected == 0 || (header.format == Format::SingleTrack && expected != 1) {
            return Err(DAMAGED.into());
        }
        let mut events = Vec::new();
        let mut end_tick = 0;
        let mut count = 0;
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
            for event in track.map_err(|_| DAMAGED)? {
                count += 1;
                if count > MAX_EVENTS {
                    return Err("MIDI exceeds one million events".into());
                }
                let event = event.map_err(|_| DAMAGED)?;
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
            if seconds > MAX_SECONDS {
                return Err("MIDI exceeds the three-hour playback limit".into());
            }
            last_tick = *tick;
            *tick = (seconds * f64::from(SAMPLE_RATE)).round() as u64;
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

    fn load(file: &File) -> Result<Self, String> {
        let limit = "MIDI exceeds the 16 MiB file limit";
        if file.metadata().map_err(|e| e.to_string())?.len() > MAX_FILE {
            return Err(limit.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(limit.into());
        }
        Self::parse(&bytes)
    }
}

struct Renderer {
    synth: Synthesizer,
    event: usize,
    /// First frame past the buffered block (zero before the first render).
    rendered: u64,
    pcm: [u8; BLOCK * FRAME_BYTES as usize],
    offset: u64,
}

fn synth(font: &Arc<SoundFont>) -> Result<Synthesizer, String> {
    Synthesizer::new(font, &SynthesizerSettings::new(SAMPLE_RATE as i32)).map_err(|e| e.to_string())
}

impl Renderer {
    fn block(&mut self, song: &Song) {
        let mut left = [0.; BLOCK];
        let mut right = [0.; BLOCK];
        let end = self.rendered + BLOCK as u64;
        let mut start = 0;
        while let Some(&(frame, message)) = song.events.get(self.event) {
            if frame >= end {
                break;
            }
            let at = (frame - self.rendered) as usize;
            self.synth
                .render(&mut left[start..at], &mut right[start..at]);
            match message {
                Message::Midi([status, a, b]) => self.synth.process_midi_message(
                    (status & 15).into(),
                    (status & 0xf0).into(),
                    a.into(),
                    b.into(),
                ),
                Message::Reset => self.synth.reset(),
                Message::Release => {
                    for channel in 0..16 {
                        self.synth.process_midi_message(channel, 0xb0, 64, 0);
                    }
                    self.synth.note_off_all(false);
                }
                Message::Tempo(_) => unreachable!("tempo resolved when loading the score"),
            }
            self.event += 1;
            start = at;
        }
        self.synth.render(&mut left[start..], &mut right[start..]);
        for ((bytes, l), r) in self.pcm.chunks_exact_mut(8).zip(left).zip(right) {
            bytes[..4].copy_from_slice(&l.to_le_bytes());
            bytes[4..].copy_from_slice(&r.to_le_bytes());
        }
        self.rendered = end;
    }
}

pub struct Stream {
    song: Song,
    bank: bank::Bank,
    renderer: Mutex<Renderer>,
    stop: Arc<AtomicBool>,
}

impl Stream {
    pub fn open(
        file: &File,
        path: &Path,
        preferred: &Path,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Self::new(
            Song::load(file)?,
            bank::for_song(preferred, path, &stop)?,
            stop,
        )
    }

    fn new(song: Song, bank: bank::Bank, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let renderer = Renderer {
            synth: synth(&bank.font)?,
            event: 0,
            rendered: 0,
            pcm: [0; BLOCK * 8],
            offset: 0,
        };
        Ok(Self {
            song,
            bank,
            renderer: Mutex::new(renderer),
            stop,
        })
    }

    pub fn instruments(&self) -> (&str, Option<&str>) {
        (&self.bank.label, self.bank.warning.as_deref())
    }

    pub fn size(&self) -> u64 {
        self.song.frames * FRAME_BYTES
    }

    pub fn seek(&self, offset: u64) -> u64 {
        // libmpv also probes EOF. Defer synthesis until it actually requests bytes.
        let offset = offset.min(self.size());
        self.renderer.lock().unwrap().offset = offset;
        offset
    }

    pub fn read(&self, out: &mut [u8]) -> usize {
        let mut r = self.renderer.lock().unwrap();
        let len = (out.len() as u64).min(self.size() - r.offset) as usize;
        let mut written = 0;
        while written < len && !self.stop.load(Ordering::Relaxed) {
            let frame = r.offset / FRAME_BYTES;
            if frame < r.rendered.saturating_sub(BLOCK as u64) {
                // A fresh synth also resets effect delay lines and oscillator phase.
                let Ok(fresh) = synth(&self.bank.font) else {
                    break;
                };
                r.synth = fresh;
                r.event = 0;
                r.rendered = 0;
            }
            if frame >= r.rendered {
                r.block(&self.song);
                continue;
            }
            let start = (r.offset % r.pcm.len() as u64) as usize;
            let n = (r.pcm.len() - start).min(len - written);
            out[written..written + n].copy_from_slice(&r.pcm[start..start + n]);
            written += n;
            r.offset += n as u64;
        }
        written
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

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

    fn stream(data: &[u8]) -> Stream {
        let font = SoundFont::new(&mut bank::basic_bank().unwrap().as_slice()).unwrap();
        let bank = bank::Bank {
            font: Arc::new(font),
            label: String::new(),
            warning: None,
        };
        Stream::new(Song::parse(data).unwrap(), bank, Arc::default()).unwrap()
    }

    #[test]
    fn reads_and_seeks_are_byte_exact_including_release_and_eof() {
        let data = smf(0, 96, &[NOTES]);
        let s = stream(&data);
        assert_eq!(s.size(), (24000 + TAIL) * 8);
        let mut pcm = vec![0; s.size() as usize];
        assert_eq!(s.read(&mut pcm), pcm.len());
        assert_eq!(s.read(&mut [0; 1]), 0);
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
                assert_eq!(reader.seek(at), position);
                let mut chunk = [0; 9973];
                let n = reader.read(&mut chunk);
                assert_eq!(n, chunk.len().min(pcm.len() - position as usize));
                assert_eq!(&chunk[..n], &pcm[position as usize..position as usize + n]);
            }
        }
        s.seek(0);
        s.stop.store(true, Ordering::Relaxed);
        assert_eq!(s.read(&mut [0; 128]), 0);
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
            assert_eq!(player.read(&mut pcm), pcm.len());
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
        assert_eq!(Song::parse(&riff).unwrap().frames, 36000 + TAIL);
        assert_eq!(
            Song::parse(&smf(2, 96, &[NOTES, NOTES])).unwrap().frames,
            48000 + TAIL
        );
        // 24 fps and 4 ticks/frame: 96 ticks is exactly one second.
        assert_eq!(
            Song::parse(&smf(0, 0xe804, &[NOTES])).unwrap().frames,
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
            assert_eq!(Song::parse(&data).err().as_deref(), Some(DAMAGED));
        }
        let long = smf(0, 1, &[&[0xff, 0xff, 0xff, 0x7f, 0xff, 0x2f, 0]]);
        assert!(Song::parse(&long).err().unwrap().contains("three-hour"));
        let file = tempfile::tempfile().unwrap();
        file.set_len(MAX_FILE + 1).unwrap();
        assert!(Song::load(&file).err().unwrap().contains("16 MiB"));
    }
}
