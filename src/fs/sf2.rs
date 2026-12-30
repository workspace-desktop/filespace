//! Write a mono, single-zone SoundFont 2 bank. Presets can share instruments and
//! their PCM. All sample and loop positions are in sample points, not bytes.
use std::ops::Range;

const MAX_SAMPLE_POINTS: usize = 8 * 1024 * 1024;

pub(crate) struct Instrument<'a> {
    pub name: &'a str,
    pub pcm: Vec<i16>,
    pub rate: u32,
    pub root_key: u8,
    pub sustain_loop: Option<Range<usize>>,
    /// Volume envelope attack, decay and release in timecents, sustain in centibels.
    pub envelope: [i16; 4],
}

pub(crate) struct Preset<'a> {
    pub name: &'a str,
    pub bank: u16,
    pub program: u16,
    pub instrument: usize,
}

fn name(out: &mut Vec<u8>, value: &str) {
    let mut field = [0; 20];
    for (dst, src) in field.iter_mut().zip(value.bytes()) {
        *dst = if src.is_ascii() { src } else { b'?' };
    }
    out.extend(field);
}

fn pair(out: &mut Vec<u8>, a: u16, b: u16) {
    out.extend(a.to_le_bytes());
    out.extend(b.to_le_bytes());
}

fn chunk(out: &mut Vec<u8>, id: &[u8; 4], bytes: &[u8]) -> Result<(), String> {
    let size = u32::try_from(bytes.len()).map_err(|_| "SoundFont chunk exceeds 4 GiB")?;
    out.extend(id);
    out.extend(size.to_le_bytes());
    out.extend(bytes);
    if size % 2 != 0 {
        out.push(0);
    }
    Ok(())
}

pub(crate) fn write(
    instruments: &[Instrument<'_>],
    presets: &[Preset<'_>],
) -> Result<Vec<u8>, String> {
    if instruments.is_empty()
        || presets.is_empty()
        || presets.len() > u16::MAX as usize
        || instruments.len() > u16::MAX as usize / 6
    {
        return Err("Invalid SoundFont table size".into());
    }
    // Bound the PCM before constructing the nested RIFF buffers. Include the
    // interpolation guard appended to each instrument in the sample offsets.
    let points = instruments
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.pcm.len())?.checked_add(46));
    if points.is_none_or(|n| n > MAX_SAMPLE_POINTS) {
        return Err("Generated SoundFont exceeds 16 MiB of sample data".into());
    }
    let mut phdr = Vec::new();
    let mut pbag = Vec::new();
    let mut pgen = Vec::new();
    for (i, p) in presets.iter().enumerate() {
        if p.instrument >= instruments.len() || p.program > 127 {
            return Err("Invalid SoundFont preset".into());
        }
        name(&mut phdr, p.name);
        pair(&mut phdr, p.program, p.bank);
        phdr.extend((i as u16).to_le_bytes());
        phdr.extend([0; 12]); // library, genre, morphology
        pair(&mut pbag, i as u16, 0);
        pair(&mut pgen, 41, p.instrument as u16); // instrument
    }
    name(&mut phdr, "EOP");
    pair(&mut phdr, 0, 0);
    phdr.extend((presets.len() as u16).to_le_bytes());
    phdr.extend([0; 12]);
    pair(&mut pbag, presets.len() as u16, 0);
    pair(&mut pgen, 0, 0);

    let mut inst = Vec::new();
    let mut ibag = Vec::new();
    let mut igen = Vec::new();
    let mut smpl = Vec::new();
    let mut shdr = Vec::new();
    for (i, s) in instruments.iter().enumerate() {
        if s.pcm.is_empty()
            || s.rate == 0
            || s.root_key > 127
            || s.sustain_loop
                .as_ref()
                .is_some_and(|r| r.is_empty() || r.end > s.pcm.len())
        {
            return Err("Invalid SoundFont sample".into());
        }
        name(&mut inst, s.name);
        inst.extend((i as u16).to_le_bytes());
        pair(&mut ibag, (igen.len() / 4) as u16, 0);
        for (op, value) in [34, 36, 37, 38].into_iter().zip(s.envelope) {
            pair(&mut igen, op, value as u16);
        }
        pair(&mut igen, 54, u16::from(s.sustain_loop.is_some())); // sampleModes
        pair(&mut igen, 53, i as u16); // sampleID must be last
        let start = smpl.len() / 2;
        let range = s.sustain_loop.clone().unwrap_or(0..s.pcm.len());
        name(&mut shdr, s.name);
        for offset in [0, s.pcm.len(), range.start, range.end] {
            let index =
                u32::try_from(start + offset).map_err(|_| "Too many SoundFont sample points")?;
            shdr.extend(index.to_le_bytes());
        }
        shdr.extend(s.rate.to_le_bytes());
        shdr.extend([s.root_key, 0]); // pitch correction
        pair(&mut shdr, 0, 1); // unlinked mono
        smpl.extend(s.pcm.iter().flat_map(|v| v.to_le_bytes()));
        smpl.extend([0; 46 * 2]); // SF2 interpolation guard
    }
    name(&mut inst, "EOI");
    inst.extend((instruments.len() as u16).to_le_bytes());
    pair(&mut ibag, (igen.len() / 4) as u16, 0);
    pair(&mut igen, 0, 0);
    name(&mut shdr, "EOS");
    shdr.extend([0; 26]);

    let mut info = b"INFO".to_vec();
    chunk(&mut info, b"ifil", &[2, 0, 1, 0])?;
    chunk(&mut info, b"isng", b"EMU8000\0")?;
    chunk(&mut info, b"INAM", b"Filespace bank\0\0")?;
    let mut sdta = b"sdta".to_vec();
    chunk(&mut sdta, b"smpl", &smpl)?;
    let mut pdta = b"pdta".to_vec();
    for (id, bytes) in [
        (b"phdr", phdr.as_slice()),
        (b"pbag", &pbag),
        (b"pmod", &[0; 10]),
        (b"pgen", &pgen),
        (b"inst", &inst),
        (b"ibag", &ibag),
        (b"imod", &[0; 10]),
        (b"igen", &igen),
        (b"shdr", &shdr),
    ] {
        chunk(&mut pdta, id, bytes)?;
    }
    let mut bank = b"sfbk".to_vec();
    for list in [info, sdta, pdta] {
        chunk(&mut bank, b"LIST", &list)?;
    }
    let mut riff = Vec::new();
    chunk(&mut riff, b"RIFF", &bank)?;
    Ok(riff)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_sample_and_preset() {
        let mut sample = Instrument {
            name: "test",
            pcm: (0..256).collect(),
            rate: 22050,
            root_key: 60,
            sustain_loop: Some(32..224),
            envelope: [-8000, -1200, 0, -2400],
        };
        let preset = Preset {
            name: "patch",
            bank: 2,
            program: 17,
            instrument: 0,
        };
        let bank = write(std::slice::from_ref(&sample), std::slice::from_ref(&preset)).unwrap();
        let parsed = rustysynth::SoundFont::new(&mut bank.as_slice()).unwrap();
        let p = &parsed.get_presets()[0];
        assert_eq!(
            (p.get_name(), p.get_bank_number(), p.get_patch_number()),
            ("patch", 2, 17)
        );
        let s = &parsed.get_sample_headers()[0];
        assert_eq!(
            (s.get_start_loop(), s.get_end_loop(), s.get_sample_rate()),
            (32, 224, 22050)
        );
        assert_eq!(&parsed.get_wave_data()[..256], sample.pcm);
        sample.pcm.resize(MAX_SAMPLE_POINTS, 0);
        assert!(
            write(std::slice::from_ref(&sample), std::slice::from_ref(&preset))
                .unwrap_err()
                .contains("16 MiB")
        );
        sample.pcm.truncate(256);
        sample.sustain_loop = Some(32..257);
        assert!(write(&[sample], &[preset]).is_err());
    }
}
