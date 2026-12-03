use crate::fs::launch::open_regular_file;
use crate::fs::sf2::{self, Instrument, Preset};
use rustysynth::SoundFont;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const MAX_FONT: u64 = 384 * 1024 * 1024;
// Peak pairs in FluidR3 GM and GeneralUser GS are 720 and 1,153 respectively.
const MAX_NOTE_PAIRS: usize = 4096;
const MAX_REGIONS: usize = 32_768;
const BASIC: &str = "built-in basic synth (choose a SoundFont in Options for real instruments)";

pub(super) fn basic_bank() -> Result<Vec<u8>, String> {
    let names = ["Sine", "Triangle", "Pulse", "Saw", "Drums"];
    let mut instruments = Vec::new();
    for (wave, name) in names.into_iter().enumerate() {
        let drums = wave == 4;
        let length = if drums { 4096 } else { 384 };
        let mut noise = 1u32;
        let pcm = (0..length)
            .map(|i| {
                let phase = (i % 128) as f32 / 128.;
                let value = match wave {
                    0 => (std::f32::consts::TAU * phase).sin(),
                    1 => 1. - 4. * (phase - 0.5).abs(),
                    2 => {
                        if phase < 0.5 {
                            0.6
                        } else {
                            -0.6
                        }
                    }
                    3 => 2. * phase - 1.,
                    _ => {
                        noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                        (noise as f32 / u32::MAX as f32 * 2. - 1.)
                            * (-6. * i as f32 / length as f32).exp()
                    }
                };
                (value * 16000.) as i16
            })
            .collect();
        instruments.push(Instrument {
            name,
            pcm,
            rate: 33_488,
            root_key: if drums { 42 } else { 60 },
            sustain_loop: (!drums).then_some(128..256),
            envelope: match wave {
                0 | 1 => [-9600, -1800, 100, -2600],
                2 | 3 => [-7200, -2400, 60, -3400],
                _ => [-12000, -4800, 500, -4800],
            },
        });
    }
    // One entry per family of eight GM programs, from pianos through sound effects.
    let families = [1, 0, 2, 1, 3, 3, 1, 3, 2, 0, 3, 1, 0, 2, 0, 3];
    let mut presets: Vec<_> = (0..128)
        .map(|program| {
            let instrument = families[program as usize / 8];
            Preset {
                name: names[instrument],
                bank: 0,
                program,
                instrument,
            }
        })
        .collect();
    presets.push(Preset {
        name: "Drums",
        bank: 128,
        program: 0,
        instrument: 4,
    });
    sf2::write(&instruments, &presets)
}

#[derive(PartialEq)]
enum Key {
    File {
        path: PathBuf,
        size: u64,
        modified: SystemTime,
    },
    Basic,
}

#[derive(Default)]
struct Cache(Option<(Key, Arc<SoundFont>)>);

// RustySynth allocates some tables from the declared RIFF lengths before it
// reads their contents. Check the actual enclosing slices before handing it a bank.
fn chunk<'a>(input: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let (header, rest) = input.split_at_checked(8)?;
    let len = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let (data, rest) = rest.split_at_checked(len)?;
    // RustySynth expects the SF2 chunks' lengths to include word alignment.
    if !len.is_multiple_of(2) {
        return None;
    }
    *input = rest;
    Some((&header[..4], data))
}

fn valid_layout(mut data: &[u8]) -> Option<()> {
    let (id, body) = chunk(&mut data)?;
    if id != b"RIFF" {
        return None;
    }
    let mut lists = body.strip_prefix(b"sfbk")?;
    for kind in [b"INFO", b"sdta", b"pdta"] {
        let (id, list) = chunk(&mut lists)?;
        if id != b"LIST" {
            return None;
        }
        let mut fields = list.strip_prefix(kind)?;
        while !fields.is_empty() {
            let (id, field) = chunk(&mut fields)?;
            match kind {
                b"INFO" if matches!(id, b"ifil" | b"iver") && field.len() != 4 => return None,
                b"INFO" if field.len() > 65536 => return None,
                b"pdta" => {
                    // SF2 table references are 16-bit. Monotonic generator and bag
                    // indices prevent a malformed table expanding a zone repeatedly.
                    let (width, index) = match id {
                        b"phdr" => (38, Some(24)),
                        b"inst" => (22, Some(20)),
                        b"ibag" | b"pbag" => (4, Some(0)),
                        b"igen" | b"pgen" => (4, None),
                        b"imod" | b"pmod" => (10, None),
                        b"shdr" => (46, None),
                        _ => return None,
                    };
                    if !field.len().is_multiple_of(width) || field.len() / width > 65536 {
                        return None;
                    }
                    // A global zone's generators are reapplied to every local zone.
                    // SF2 defines fewer than 64 generator operators per zone.
                    if matches!(id, b"ibag" | b"pbag")
                        && field.windows(8).step_by(4).any(|r| {
                            let a = u16::from_le_bytes([r[0], r[1]]);
                            let b = u16::from_le_bytes([r[4], r[5]]);
                            b.saturating_sub(a) > 64
                        })
                    {
                        return None;
                    }
                    if let Some(i) = index
                        && !field
                            .chunks_exact(width)
                            .map(|r| u16::from_le_bytes([r[i], r[i + 1]]))
                            .is_sorted()
                    {
                        return None;
                    }
                }
                _ => {}
            }
        }
    }
    Some(())
}

fn validate_regions(font: &SoundFont) -> Result<(), String> {
    let instruments = font.get_instruments();
    let presets = font.get_presets();
    let regions = instruments
        .iter()
        .map(|i| i.get_regions().len())
        .sum::<usize>()
        + presets.iter().map(|p| p.get_regions().len()).sum::<usize>();
    if regions > MAX_REGIONS {
        return Err(format!("SoundFont exceeds {MAX_REGIONS} total regions"));
    }
    for preset in presets {
        let mut pairs = 0;
        for region in preset.get_regions() {
            // Even an instrument with zero local regions costs one outer-loop visit.
            pairs += instruments[region.get_instrument_id()]
                .get_regions()
                .len()
                .max(1);
            if pairs > MAX_NOTE_PAIRS {
                return Err(format!(
                    "SoundFont preset {} exceeds {MAX_NOTE_PAIRS} region pairs per note",
                    preset.get_name()
                ));
            }
        }
    }
    Ok(())
}

impl Cache {
    fn load(&mut self, path: &Path) -> Result<Arc<SoundFont>, String> {
        let file = open_regular_file(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let key = Key::File {
            path: path.into(),
            size: meta.len(),
            modified: meta.modified().map_err(|e| e.to_string())?,
        };
        if let Some((cached, font)) = &self.0
            && *cached == key
        {
            return Ok(font.clone());
        }
        let limit = "SoundFont exceeds the 384 MiB limit";
        if meta.len() > MAX_FONT {
            return Err(limit.into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_FONT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_FONT {
            return Err(limit.into());
        }
        valid_layout(&bytes).ok_or("Invalid SoundFont chunk or table size")?;
        let font = std::panic::catch_unwind(|| SoundFont::new(&mut bytes.as_slice()))
            .map_err(|_| "Damaged SoundFont tables")?
            .map_err(|e| e.to_string())?;
        validate_regions(&font)?;
        let font = Arc::new(font);
        self.0 = Some((key, font.clone()));
        Ok(font)
    }
    fn basic(&mut self) -> Result<Arc<SoundFont>, String> {
        if let Some((Key::Basic, font)) = &self.0 {
            return Ok(font.clone());
        }
        let font =
            Arc::new(SoundFont::new(&mut basic_bank()?.as_slice()).map_err(|e| e.to_string())?);
        validate_regions(&font)?;
        self.0 = Some((Key::Basic, font.clone()));
        Ok(font)
    }
}

fn is_sf2(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sf2"))
}

fn fonts_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_sf2(p) && p.is_file())
}

fn nearby(song: &Path) -> Option<PathBuf> {
    let exact = song.with_extension("sf2");
    if exact.is_file() {
        return Some(exact);
    }
    let mut only = None;
    let mut count = 0;
    for font in fonts_in(song.parent()?) {
        if font.file_stem() == song.file_stem() {
            return Some(font);
        }
        count += 1;
        only = Some(font);
    }
    if count == 1 { only } else { None }
}

fn system_fonts(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut fonts = Vec::new();
    for root in roots {
        for folder in ["soundfonts", "sounds/sf2", "sf2"] {
            let mut candidates: Vec<_> = fonts_in(&root.join(folder)).collect();
            candidates.sort();
            fonts.extend(candidates);
        }
    }
    let defaults = [
        "default-GM.sf2",
        "FluidR3_GM.sf2",
        "GeneralUser GS.sf2",
        "TimGM6mb.sf2",
    ];
    fonts.sort_by_key(|p| {
        defaults
            .iter()
            .position(|name| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .unwrap_or(defaults.len())
    });
    fonts
}

pub(super) struct Bank {
    pub font: Arc<SoundFont>,
    pub label: String,
    pub warning: Option<String>,
}

fn resolve(
    preferred: &Path,
    song: &Path,
    roots: &[PathBuf],
    cache: &mut Cache,
) -> Result<Bank, String> {
    let chosen = !preferred.as_os_str().is_empty()
        && !preferred
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sf3"));
    let candidates = chosen
        .then(|| preferred.to_owned())
        .into_iter()
        .chain(std::iter::once_with(|| nearby(song)).flatten())
        .chain(std::iter::once_with(|| system_fonts(roots)).flatten());
    let mut warnings = Vec::new();
    let mut tried = HashSet::new();
    let selected = candidates
        .filter(|path| tried.insert(path.clone()))
        .find_map(|path| {
            let label = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            match cache.load(&path) {
                Ok(font) => Some((font, label)),
                Err(e) => {
                    warnings.push(format!("{label}: {e}"));
                    None
                }
            }
        });
    let (font, label) = match selected {
        Some(bank) => bank,
        None => (cache.basic()?, BASIC.into()),
    };
    Ok(Bank {
        font,
        label,
        warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
    })
}

pub(super) fn for_song(
    preferred: &Path,
    song: &Path,
    stop: &super::AtomicBool,
) -> Result<Bank, String> {
    static CACHE: Mutex<Cache> = Mutex::new(Cache(None));
    let mut roots = crate::fs::thumbnailer::data_dirs();
    if !roots.iter().any(|r| r == Path::new("/usr/share")) {
        roots.push("/usr/share".into());
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if stop.load(super::Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    resolve(preferred, song, &roots, &mut cache)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_and_loads_each_source_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("music");
        let system = dir.path().join("xdg-root");
        let sounds = system.join("sounds/sf2");
        fs::create_dir(&local).unwrap();
        fs::create_dir_all(&sounds).unwrap();
        let roots = [system.clone()];
        let song = local.join("example.mid");
        let chosen = dir.path().join("chosen.sf2");
        let same = local.join("example.SF2");
        let other = local.join("other.sf2");
        let gm = sounds.join("FluidR3_GM.sf2");
        let first = sounds.join("A.sf2");
        let bank = basic_bank().unwrap();
        for p in [&chosen, &same, &other, &gm, &first] {
            fs::write(p, &bank).unwrap();
        }
        let mut cache = Cache::default();
        let mut load = || resolve(&chosen, &song, &roots, &mut cache).unwrap();
        let first_load = load();
        assert_eq!(first_load.label, "chosen.sf2");
        assert!(Arc::ptr_eq(&load().font, &first_load.font));
        fs::write(&chosen, b"broken").unwrap();
        let fallback = load();
        assert_eq!(fallback.label, "example.SF2");
        assert!(fallback.warning.unwrap().contains("chosen.sf2"));
        fs::remove_file(same).unwrap();
        assert_eq!(load().label, "other.sf2");
        fs::write(local.join("ambiguous.sf2"), &bank).unwrap();
        assert_eq!(load().label, "FluidR3_GM.sf2");
        fs::remove_file(gm).unwrap();
        assert_eq!(load().label, "A.sf2");
        fs::remove_file(first).unwrap();
        fs::write(sounds.join("ignore.sf3"), &bank).unwrap();
        let builtin = load();
        assert_eq!(builtin.label, BASIC);
        assert!(Arc::ptr_eq(&load().font, &builtin.font));
        assert_eq!(builtin.font.get_presets().len(), 129);
        assert!(
            builtin
                .font
                .get_presets()
                .iter()
                .any(|p| p.get_bank_number() == 128)
        );
        for folder in ["soundfonts", "sf2"] {
            let place = system.join(folder);
            fs::create_dir(&place).unwrap();
            fs::write(place.join("valid.sf2"), &bank).unwrap();
            assert_eq!(load().label, "valid.sf2");
            fs::remove_dir_all(place).unwrap();
        }
    }

    /// Fold the one-zone writer's headers into a single layered preset and
    /// instrument, keeping the original bags, generators and sample guards.
    fn layered_bank(layers: usize, samples: usize) -> Vec<u8> {
        let instruments: Vec<_> = (0..samples)
            .map(|_| Instrument {
                name: "layer",
                pcm: vec![0; 128],
                rate: 48_000,
                root_key: 60,
                sustain_loop: None,
                envelope: [0; 4],
            })
            .collect();
        let presets: Vec<_> = (0..layers)
            .map(|_| Preset {
                name: "ensemble",
                bank: 0,
                program: 0,
                instrument: 0,
            })
            .collect();
        let mut bytes = sf2::write(&instruments, &presets).unwrap();
        let pdta = bytes.windows(4).position(|w| w == b"pdta").unwrap();
        for (id, width, count) in [(b"phdr", 38, layers), (b"inst", 22, samples)] {
            let at = pdta + bytes[pdta..].windows(4).position(|w| w == id).unwrap();
            bytes.drain(at + 8 + width..at + 8 + width * count);
            bytes[at + 4..at + 8].copy_from_slice(&(2 * width as u32).to_le_bytes());
        }
        let size = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&(size - 8).to_le_bytes());
        bytes[pdta - 4..pdta].copy_from_slice(&(size - pdta as u32).to_le_bytes());
        bytes
    }

    #[test]
    fn layered_neighbor_is_checked_before_playback_and_falls_back_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("ensemble.mid");
        let path = song.with_extension("sf2");
        fs::write(&path, layered_bank(4, 8)).unwrap();
        let load = || resolve(Path::new(""), &song, &[], &mut Cache::default()).unwrap();
        let ok = load();
        assert_eq!(ok.label, "ensemble.sf2");
        assert_eq!(ok.font.get_presets()[0].get_regions().len(), 4);
        assert_eq!(ok.font.get_instruments()[0].get_regions().len(), 8);

        fs::write(&path, layered_bank(65, 64)).unwrap();
        let started = std::time::Instant::now();
        let fallback = load();
        assert_eq!(fallback.label, BASIC);
        assert!(
            fallback
                .warning
                .unwrap()
                .contains("4096 region pairs per note")
        );
        eprintln!(
            "Over-budget neighbor rejected, fallback ready in {:?}",
            started.elapsed()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        let missing = dir.path().join("missing.sf2");
        let fallback = resolve(&missing, &song, &[], &mut Cache::default()).unwrap();
        let warning = fallback.warning.unwrap();
        assert!(warning.contains("missing.sf2") && warning.contains("4096 region pairs per note"));
    }

    #[test]
    fn cache_tracks_mtime_and_rejects_bad_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chosen.sf2");
        let mut bytes = basic_bank().unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut cache = Cache::default();
        let font = cache.load(&path).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert!(!Arc::ptr_eq(&font, &cache.load(&path).unwrap()));
        file.set_len(MAX_FONT + 1).unwrap();
        assert!(cache.load(&path).unwrap_err().contains("384 MiB"));
        let at = bytes.windows(4).position(|w| w == b"smpl").unwrap();
        bytes[at + 4..at + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        assert!(cache.load(&path).unwrap_err().contains("chunk"));
    }
}
