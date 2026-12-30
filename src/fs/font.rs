//! Font specimens rendered in isolation: no font installation or application font changes.
use std::{
    io::Read,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
const LIMIT: usize = 32 * 1024 * 1024;
/// The preview helper draws the specimen of a font when it is asked for a picture of this size.
pub const WIDTH: u32 = 1400;
const HEIGHT: u32 = 820;
pub struct Specimen {
    pub family: String,
    pub style: String,
    pub glyphs: u16,
    pub image: egui::ColorImage,
}
pub fn is_font(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    ext.is_some_and(|ext| {
        ["otf", "ttf", "woff"]
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    })
}
/// Whether the preview helper is asked for a specimen, and not for a picture.
pub fn is_specimen(path: &Path, width: u32) -> bool {
    width == WIDTH && is_font(path)
}
pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Specimen, String> {
    let (family, style, glyphs) = describe(&read(path)?)?;
    // A letter can be built from others in a way that takes any amount of time and memory.
    let image = match crate::ui::preload::shared() {
        Some(helper) => {
            let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            let stopped = || cancel.load(Ordering::Relaxed);
            helper.decoded(path, mtime, WIDTH, stopped)?.0
        }
        None => draw_file(path, cancel)?,
    };
    Ok(Specimen {
        family,
        style,
        glyphs,
        image,
    })
}
/// The picture of a specimen, drawn in this process.
pub fn draw_file(path: &Path, cancel: &AtomicBool) -> Result<egui::ColorImage, String> {
    draw(read(path)?, cancel)
}
fn read(path: &Path) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    super::launch::open_regular_file(path)
        .map_err(|e| e.to_string())?
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() > LIMIT {
        return Err("Font exceeds the 32 MiB preview limit".into());
    }
    if data.starts_with(b"wOFF") {
        data = unpack_woff(&data)?;
    }
    if data.starts_with(b"wOF2") {
        return Err("WOFF2 is not supported yet; use the OTF, TTF or WOFF version".into());
    }
    Ok(data)
}
fn u32be(data: &[u8], offset: usize) -> Result<usize, String> {
    Ok(u32::from_be_bytes(
        data.get(offset..offset + 4)
            .ok_or("Truncated WOFF")?
            .try_into()
            .unwrap(),
    ) as usize)
}
/// WOFF 1.0 table directory and zlib streams, with bounded expansion.
fn unpack_woff(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 44 || &data[..4] != b"wOFF" || u32be(data, 8)? != data.len() {
        return Err("Invalid WOFF header".into());
    }
    let n = u16::from_be_bytes(data[12..14].try_into().unwrap()) as usize;
    let total = u32be(data, 16)?;
    if n == 0 || n > 256 || total > LIMIT || data[14..16] != [0, 0] || data.len() < 44 + n * 20 {
        return Err("Invalid or oversized WOFF directory".into());
    }
    let mut out = vec![0; 12 + n * 16];
    out[..4].copy_from_slice(&data[4..8]);
    out[4..6].copy_from_slice(&(n as u16).to_be_bytes());
    let power = 1usize << n.ilog2();
    out[6..8].copy_from_slice(&((power * 16) as u16).to_be_bytes());
    out[8..10].copy_from_slice(&(n.ilog2() as u16).to_be_bytes());
    out[10..12].copy_from_slice(&((n * 16 - power * 16) as u16).to_be_bytes());
    let mut ranges = Vec::new();
    let mut tags = std::collections::HashSet::new();
    for i in 0..n {
        let d = 44 + i * 20;
        if !tags.insert(&data[d..d + 4]) {
            return Err("Duplicate WOFF table".into());
        }
        let offset = u32be(data, d + 4)?;
        let packed = u32be(data, d + 8)?;
        let length = u32be(data, d + 12)?;
        if offset < 44 + n * 20
            || offset % 4 != 0
            || packed > length
            || length > LIMIT
            || out.len() + length + 3 > LIMIT
        {
            return Err("Invalid or oversized WOFF table".into());
        }
        let end = offset.checked_add(packed).ok_or("Invalid WOFF range")?;
        let input = data.get(offset..end).ok_or("Truncated WOFF table")?;
        if ranges.iter().any(|&(a, b)| offset < b && end > a) {
            return Err("Overlapping WOFF tables".into());
        }
        ranges.push((offset, end));
        let start = out.len();
        let r = 12 + i * 16;
        out[r..r + 4].copy_from_slice(&data[d..d + 4]);
        out[r + 4..r + 8].copy_from_slice(&data[d + 16..d + 20]);
        out[r + 8..r + 12].copy_from_slice(&(start as u32).to_be_bytes());
        out[r + 12..r + 16].copy_from_slice(&(length as u32).to_be_bytes());
        if packed == length {
            out.extend_from_slice(input);
        } else {
            let mut decoded = Vec::new();
            flate2::read::ZlibDecoder::new(input)
                .take((length + 1) as u64)
                .read_to_end(&mut decoded)
                .map_err(|e| e.to_string())?;
            if decoded.len() != length {
                return Err("Invalid decompressed WOFF table size".into());
            }
            out.extend(decoded);
        }
        out.resize((out.len() + 3) & !3, 0);
    }
    if out.len() != total {
        return Err("Incorrect WOFF font size".into());
    }
    Ok(out)
}
fn parse(data: &[u8]) -> Result<ttf_parser::Face<'_>, String> {
    ttf_parser::Face::parse(data, 0).map_err(|e| format!("Cannot read font: {e:?}"))
}
/// The family, the style and how many glyphs there are. Reads only the two tables with that: some of
/// the others can keep `parse` busy for minutes.
fn describe(data: &[u8]) -> Result<(String, String, u16), String> {
    use ttf_parser::{RawFace, Tag, maxp, name, name_id};
    let font = RawFace::parse(data, 0).map_err(|e| format!("Cannot read font: {e:?}"))?;
    let table = |tag| font.table(Tag::from_bytes(tag));
    let sizes = table(b"maxp").and_then(maxp::Table::parse);
    let glyphs = sizes.ok_or("Cannot read font")?.number_of_glyphs.get();
    let names = table(b"name").and_then(name::Table::parse);
    let names = names.unwrap_or_default().names;
    // (there can be 65,535 names of 64 KB each)
    let name = |id| {
        names
            .into_iter()
            .filter(|n| n.name_id == id && n.is_unicode())
            .find_map(|n| {
                let units = n.name.as_chunks().0.iter().copied();
                char::decode_utf16(units.map(u16::from_be_bytes))
                    .take(200)
                    .collect::<Result<String, _>>()
                    .ok()
            })
    };
    let family = name(name_id::TYPOGRAPHIC_FAMILY)
        .or_else(|| name(name_id::FAMILY))
        .unwrap_or("Font preview".into());
    let style = name(name_id::TYPOGRAPHIC_SUBFAMILY)
        .or_else(|| name(name_id::SUBFAMILY))
        .unwrap_or_default();
    Ok((family, style, glyphs))
}
/// Hide the letters that are SVG documents, so that the plain ones are drawn that a font has beside
/// them. usvg would read such a document like any other: it can show files of the user, or lead usvg
/// around in circles.
fn hide_svg_letters(data: &mut [u8]) {
    // (a collection starts with the places of its fonts)
    let first = match data.starts_with(b"ttcf") {
        true => u32be(data, 12).unwrap_or(0),
        false => 0,
    };
    let Some(font) = data.get_mut(first..).filter(|font| font.len() > 12) else {
        return;
    };
    let (head, tables) = font.split_at_mut(12);
    let count = u16::from_be_bytes([head[4], head[5]]);
    for table in tables.as_chunks_mut::<16>().0.iter_mut().take(count.into()) {
        if table.starts_with(b"SVG ") {
            table[..4].copy_from_slice(b"SVG!"); // (they stay in order)
        }
    }
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
/// Upper bound on cmap work spent discovering sample characters.
const PROBE_WORK: usize = 1 << 26;
/// Rough cost of one `Face::glyph_index` lookup, which tries every Unicode subtable in turn.
/// Rejects character maps whose lookups would be pathologically slow (huge record lists, or
/// long linearly scanned format 13 subtables), since text shaping pays this per character too.
fn cmap_cost(face: &ttf_parser::Face) -> Result<usize, String> {
    let complex = || Err("This font has an unusually complex character map".to_string());
    let Some(cmap) = face.raw_face().table(ttf_parser::Tag::from_bytes(b"cmap")) else {
        return Ok(1);
    };
    let u16be = |o: usize| {
        cmap.get(o..o + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
    };
    let records = u16be(2).unwrap_or(0);
    if records > 64 {
        return complex();
    }
    let mut cost = 1;
    for r in 0..records {
        let Ok(offset) = u32be(cmap, 4 + r * 8 + 4) else {
            continue;
        };
        cost += match u16be(offset) {
            // Format 13 is searched group by group.
            Some(13) => u32be(cmap, offset + 12).unwrap_or(0),
            _ => 16,
        };
    }
    if cost > 1 << 16 {
        return complex();
    }
    Ok(cost)
}
/// Discover actual mapped ranges, so lookup budgets do not cut off supplementary planes.
fn cmap_samples(
    face: &ttf_parser::Face,
    cost: usize,
    cancel: &AtomicBool,
) -> Result<std::collections::BTreeSet<char>, String> {
    use ttf_parser::cmap::Format;
    let mut chars = std::collections::BTreeSet::new();
    let Some(cmap) = face.tables().cmap else {
        return Ok(chars);
    };
    let raw = face
        .raw_face()
        .table(ttf_parser::Tag::from_bytes(b"cmap"))
        .ok_or("Missing character map")?;
    let mut remaining = PROBE_WORK;
    let mut probe = |start: u32, end: u32| -> Result<bool, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        // Charge range visits too: malformed maps may contain millions of empty ranges.
        remaining = remaining
            .checked_sub(1)
            .ok_or("This font has an unusually complex character map")?;
        for code in start.max(0x21)..=end.min(0x10FFFF) {
            remaining = remaining
                .checked_sub(cost)
                .ok_or("This font has an unusually complex character map")?;
            if code % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            // Samples become SVG text: exclude XML-invalid scalars and the missing glyph.
            if let Some(c) = char::from_u32(code).filter(|c| {
                !c.is_control() && !c.is_whitespace() && !matches!(c, '\u{FFFE}' | '\u{FFFF}')
            }) && face.glyph_index(c).is_some_and(|glyph| glyph.0 != 0)
            {
                chars.insert(c);
                if chars.len() >= 96 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    let mut seen = std::collections::BTreeSet::new();
    'tables: for index in 0..cmap.subtables.len() {
        let Some(table) = cmap.subtables.get(index).filter(|table| table.is_unicode()) else {
            continue;
        };
        let offset = u32be(raw, 8 + index as usize * 8)?;
        // Unicode and Windows records commonly share the same subtable.
        if !seen.insert(offset) {
            continue;
        }
        match table.format {
            Format::SegmentedCoverage(_) | Format::ManyToOneRangeMappings(_) => {
                // Formats 12/13 share this group layout. Read the ranges directly because
                // ttf-parser's callback enumeration cannot stop inside an attacker-sized range.
                let data = raw.get(offset..).ok_or("Invalid character map offset")?;
                let count = u32be(data, 12)?;
                for group in data
                    .get(16..)
                    .ok_or("Truncated character map")?
                    .chunks_exact(12)
                    .take(count)
                {
                    if probe(u32be(group, 0)? as u32, u32be(group, 4)? as u32)? {
                        break 'tables;
                    }
                }
            }
            Format::TrimmedArray(table) => {
                if table.glyphs.is_empty() {
                    continue;
                }
                if probe(
                    table.first_code_point,
                    table
                        .first_code_point
                        .saturating_add(table.glyphs.len() - 1),
                )? {
                    break;
                }
            }
            Format::MixedCoverage | Format::UnicodeVariationSequences(_) => {}
            // All remaining supported formats have 16-bit (or smaller) character codes.
            _ => {
                if probe(0x21, 0xFFFF)? {
                    break;
                }
            }
        }
    }
    Ok(chars)
}
fn draw(mut data: Vec<u8>, cancel: &AtomicBool) -> Result<egui::ColorImage, String> {
    use resvg::{tiny_skia, usvg};
    use usvg::fontdb;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    hide_svg_letters(&mut data);
    let face = parse(&data)?;
    let cost = cmap_cost(&face)?;
    let latin = "AaBbCc".chars().all(|c| face.glyph_index(c).is_some());
    let samples: Vec<(u32, u32, String)> = if latin {
        vec![
            (150, 155, "Aa Bb Cc".into()),
            (66, 275, "ABCDEFGHIJKLMNOPQRSTUVWXYZ".into()),
            (66, 375, "abcdefghijklmnopqrstuvwxyz".into()),
            (70, 475, "0123456789  !? @#$% &*()".into()),
            (48, 590, "The quick brown fox jumps".into()),
            (48, 655, "over the lazy dog.".into()),
            (30, 755, "Sphinx of black quartz, judge my vow.".into()),
        ]
    } else {
        let chars = cmap_samples(&face, cost, cancel)?;
        if chars.is_empty() {
            return Err("This font has no supported Unicode characters to preview".into());
        }
        chars
            .into_iter()
            .collect::<Vec<_>>()
            .chunks(12)
            .enumerate()
            .map(|(i, row)| {
                (
                    76,
                    110 + i as u32 * 94,
                    row.iter()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join(""),
                )
            })
            .collect()
    };
    // Only the first font of a collection, whatever it calls itself.
    let mut db = fontdb::Database::new();
    db.push_face_info(fontdb::FaceInfo {
        id: fontdb::ID::dummy(),
        source: fontdb::Source::Binary(Arc::new(data)),
        index: 0,
        families: vec![("specimen".into(), fontdb::Language::English_UnitedStates)],
        post_script_name: String::new(),
        style: fontdb::Style::Normal,
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        monospaced: false,
    });
    let mut svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{WIDTH}' height='{HEIGHT}'><g fill='white' font-family='specimen'>"
    );
    for (size, y, text) in samples {
        svg.push_str(&format!(
            "<text x='35' y='{y}' font-size='{size}' letter-spacing='2'>{}</text>",
            xml(&text)
        ));
    }
    svg.push_str("</g></svg>");
    let options = usvg::Options {
        fontdb: Arc::new(db),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(&svg, &options).map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut pixels =
        tiny_skia::Pixmap::new(WIDTH, HEIGHT).ok_or("Could not allocate font preview")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixels.as_mut(),
    );
    if !pixels.data().chunks_exact(4).any(|p| p[3] > 0) {
        return Err("This font has no renderable outlines".into());
    }
    let size = [WIDTH as usize, HEIGHT as usize];
    Ok(egui::ColorImage::from_rgba_premultiplied(
        size,
        pixels.data(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_time::Work;
    use std::io::Write;
    fn fixture() -> Vec<u8> {
        egui::FontDefinitions::default()
            .font_data
            .values()
            .next()
            .unwrap()
            .font
            .to_vec()
    }
    fn woff(sfnt: &[u8]) -> Vec<u8> {
        let n = u16::from_be_bytes(sfnt[4..6].try_into().unwrap()) as usize;
        let mut out = vec![0; 44 + n * 20];
        out[..4].copy_from_slice(b"wOFF");
        out[4..8].copy_from_slice(&sfnt[..4]);
        out[12..14].copy_from_slice(&(n as u16).to_be_bytes());
        let mut total = 12 + n * 16;
        for i in 0..n {
            let r = 12 + i * 16;
            let start = u32be(sfnt, r + 8).unwrap();
            let len = u32be(sfnt, r + 12).unwrap();
            let raw = &sfnt[start..start + len];
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(raw).unwrap();
            let compressed = encoder.finish().unwrap();
            let packed = if compressed.len() < len {
                &compressed[..]
            } else {
                raw
            };
            let offset = out.len();
            let d = 44 + i * 20;
            out[d..d + 4].copy_from_slice(&sfnt[r..r + 4]);
            out[d + 4..d + 8].copy_from_slice(&(offset as u32).to_be_bytes());
            out[d + 8..d + 12].copy_from_slice(&(packed.len() as u32).to_be_bytes());
            out[d + 12..d + 16].copy_from_slice(&(len as u32).to_be_bytes());
            out[d + 16..d + 20].copy_from_slice(&sfnt[r + 4..r + 8]);
            out.extend_from_slice(packed);
            out.resize((out.len() + 3) & !3, 0);
            total += (len + 3) & !3;
        }
        let length = out.len() as u32;
        out[8..12].copy_from_slice(&length.to_be_bytes());
        out[16..20].copy_from_slice(&(total as u32).to_be_bytes());
        out
    }
    #[test]
    fn compressed_woff_renders_same_specimen_as_sfnt() {
        let data = fixture();
        let cancel = AtomicBool::new(false);
        let restored = unpack_woff(&woff(&data)).unwrap();
        assert_eq!(describe(&data), describe(&restored));
        let [original, restored] = [data, restored].map(|data| draw(data, &cancel).unwrap());
        assert_eq!(original.pixels, restored.pixels);
        assert!(original.pixels.iter().any(|p| p.a() > 0));
    }
    #[test]
    fn rejects_bad_woff_and_cancelled_draw() {
        let mut data = woff(&fixture());
        assert!(unpack_woff(&data[..43]).is_err());
        data[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(unpack_woff(&data).is_err());
        let mut data = woff(&fixture());
        data[48..52].copy_from_slice(&0u32.to_be_bytes());
        assert!(unpack_woff(&data).is_err());
        assert!(draw(fixture(), &AtomicBool::new(true)).is_err());
        assert!(draw(vec![0; 100], &AtomicBool::new(false)).is_err());
    }
    /// The fixture font with its `cmap` replaced by `records` copies of one subtable.
    fn with_cmap(records: u16, subtable: &[u8]) -> Vec<u8> {
        let mut data = fixture();
        let n = u16::from_be_bytes(data[4..6].try_into().unwrap()) as usize;
        let r = (0..n)
            .map(|i| 12 + i * 16)
            .find(|&r| &data[r..r + 4] == b"cmap")
            .unwrap();
        let mut cmap = vec![0, 0];
        cmap.extend(records.to_be_bytes());
        let offset = 4 + records as u32 * 8;
        for _ in 0..records {
            // Windows full-Unicode encoding, including supplementary planes.
            cmap.extend([0, 3, 0, 10]);
            cmap.extend(offset.to_be_bytes());
        }
        cmap.extend_from_slice(subtable);
        let start = data.len() as u32;
        data[r + 8..r + 12].copy_from_slice(&start.to_be_bytes());
        data[r + 12..r + 16].copy_from_slice(&(cmap.len() as u32).to_be_bytes());
        data.extend(cmap);
        data
    }
    fn groups(format: u16, groups: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut t = format.to_be_bytes().to_vec();
        t.extend([0, 0]);
        t.extend((16 + groups.len() as u32 * 12).to_be_bytes());
        t.extend([0; 4]);
        t.extend((groups.len() as u32).to_be_bytes());
        for &(a, b, g) in groups {
            t.extend(a.to_be_bytes());
            t.extend(b.to_be_bytes());
            t.extend(g.to_be_bytes());
        }
        t
    }
    #[test]
    fn hostile_cmaps_finish_quickly() {
        let cancel = AtomicBool::new(false);
        // One format 12 group covering almost all of u32: walking it would take billions of steps.
        let start = Work::now();
        let _ = draw(
            with_cmap(1, &groups(12, &[(0x100, 0xFFFF_FFF0, 1)])),
            &cancel,
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
        // Long linearly searched format 13 tables and huge record lists are rejected up front.
        let many: Vec<_> = (0..100_000)
            .map(|i| (0x1000_0000 + i * 2, 0x1000_0000 + i * 2, 1))
            .collect();
        assert!(
            draw(with_cmap(1, &groups(13, &many)), &cancel).is_err_and(|e| e.contains("complex"))
        );
        let one = groups(12, &[(0x100, 0x200, 1)]);
        assert!(draw(with_cmap(65, &one), &cancel).is_err_and(|e| e.contains("complex")));
    }
    #[test]
    fn supplementary_private_use_font_still_previews() {
        let original = fixture();
        let glyph = ttf_parser::Face::parse(&original, 0)
            .unwrap()
            .glyph_index('A')
            .unwrap()
            .0;
        for (records, code) in [(1, 0xF0001), (4, 0x100001), (5, 0xF0001), (64, 0x100001)] {
            let font = with_cmap(records, &groups(12, &[(code, code, glyph.into())]));
            draw(font, &AtomicBool::new(false))
                .unwrap_or_else(|e| panic!("{records} records, U+{code:X}: {e}"));
        }
    }
    #[test]
    fn symbol_samples_skip_missing_glyphs_and_non_xml_characters() {
        let original = fixture();
        let glyph = ttf_parser::Face::parse(&original, 0)
            .unwrap()
            .glyph_index('A')
            .unwrap()
            .0 as u32;
        let font = with_cmap(
            1,
            &groups(
                12,
                &[
                    (0xE0A0, 0xE0A0, glyph),
                    (0xE0B0, 0xE0B0, 0),
                    (0xFFFE, 0xFFFE, glyph),
                    (0xFFFF, 0xFFFF, 0),
                ],
            ),
        );
        let specimen = draw(font, &AtomicBool::new(false)).unwrap();
        let expected = draw(
            with_cmap(1, &groups(12, &[(0xE0A0, 0xE0A0, glyph)])),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(specimen.pixels, expected.pixels);
    }

    /// The fixture font with this table, for the place `at` of a file.
    fn with_table(tag: &[u8; 4], table: Vec<u8>, at: usize) -> Vec<u8> {
        let font = fixture();
        let count = u16::from_be_bytes([font[4], font[5]]);
        let mut tables = vec![(tag.to_vec(), table)];
        for record in font[12..].as_chunks::<16>().0.iter().take(count.into()) {
            let [start, length] = [8, 12].map(|at| u32be(record, at).unwrap());
            if !record.starts_with(tag) {
                tables.push((record[..4].to_vec(), font[start..start + length].to_vec()));
            }
        }
        tables.sort();
        let count = (tables.len() as u16).to_be_bytes();
        let mut out = [&font[..4], &count, &[0; 6]].concat();
        let start = at + out.len() + 16 * tables.len();
        let mut contents = Vec::new();
        for (tag, table) in tables {
            let place = [0, start + contents.len(), table.len()].map(|n| (n as u32).to_be_bytes());
            out.extend(tag.into_iter().chain(place.concat()));
            contents.extend(table);
            contents.resize(contents.len().next_multiple_of(4), 0);
        }
        out.extend(contents);
        out
    }
    fn letter_a() -> u16 {
        let font = fixture();
        parse(&font).unwrap().glyph_index('A').unwrap().0
    }
    #[test]
    fn letters_that_are_svg_documents_are_not_drawn() {
        let document =
            b"<svg xmlns='http://www.w3.org/2000/svg'><path d='M0 0h999v-999h-999z'/></svg>";
        let letter = letter_a().to_be_bytes();
        let list = [&[0, 1][..], &letter, &letter, &14u32.to_be_bytes()].concat();
        let length = (document.len() as u32).to_be_bytes();
        let table = [
            &[0, 0, 0, 0, 0, 10, 0, 0, 0, 0],
            &list[..],
            &length,
            document,
        ]
        .concat();
        let collection = [
            b"ttcf\0\x01\0\0\0\0\0\x01\0\0\0\x10",
            &with_table(b"SVG ", table.clone(), 16)[..],
        ];
        let cancel = AtomicBool::new(false);
        let plain = draw(fixture(), &cancel).unwrap();
        for font in [with_table(b"SVG ", table, 0), collection.concat()] {
            assert_eq!(describe(&font), describe(&fixture()));
            assert_eq!(draw(font, &cancel).unwrap().pixels, plain.pixels);
        }
        // Whatever is cut off, this doesn't fail.
        for length in 0..40 {
            for start in [&b"ttcf"[..], &[0, 1, 0, 0, 0xFF, 0xFF], &[0xFF; 40]] {
                let mut data = start.to_vec();
                data.resize(length, 0xFF);
                hide_svg_letters(&mut data);
            }
        }
    }
    /// 40,000 groups of letters that share 60 KB of settings, without the one that is looked for.
    fn groups_with_long_settings() -> Vec<u8> {
        const GROUPS: usize = 40_000;
        const SETTINGS: usize = 60_000;
        let number = |n: usize| [&[29][..], &(n as u32).to_be_bytes()].concat();
        let list = 26; // where the list of groups is, and the settings behind it
        let settings = list + 5 + (GROUPS + 1) * 4 + GROUPS * 11;
        let mut table = vec![2, 0, 5, 0, 13];
        table.extend([number(22), vec![17], number(list), vec![12, 36]].concat());
        table.extend([0; 8]); // no shared parts and no letters
        table.extend((GROUPS as u32).to_be_bytes());
        table.push(4);
        for group in 0..=GROUPS {
            table.extend((1 + group as u32 * 11).to_be_bytes());
        }
        let group = [number(SETTINGS), number(settings), vec![18]].concat();
        table.extend(group.repeat(GROUPS));
        assert_eq!(table.len(), settings);
        table.resize(settings + SETTINGS, 0);
        with_table(b"CFF2", table, 0)
    }
    /// As many names as there can be, all with the same 64 KB, which end in half a letter.
    fn endless_names(id: u16) -> Vec<u8> {
        let mut table = [0, u16::MAX, 0].map(u16::to_be_bytes).concat();
        let record = [3, 1, 0x409, id, u16::MAX - 1, 0].map(u16::to_be_bytes);
        table.extend(record.concat().repeat(u16::MAX.into()));
        table.extend([0, b'n'].repeat(usize::from(u16::MAX / 2) - 1));
        table.extend([0xD8, 0]);
        with_table(b"name", table, 0)
    }
    /// Filespace reads the name itself.
    #[test]
    fn the_name_of_a_hostile_font_is_found_quickly() {
        let (family, style, glyphs) = describe(&fixture()).unwrap();
        let long = "n".repeat(200);
        for (font, names) in [
            (groups_with_long_settings(), [&*family, &*style]),
            (endless_names(1), [&*long, ""]),
            (endless_names(17), ["Font preview", &*long]),
            (endless_names(9), ["Font preview", ""]),
        ] {
            let start = Work::now();
            let found = describe(&font).unwrap();
            assert!(start.elapsed() < std::time::Duration::from_secs(2));
            assert_eq!((names, glyphs), ([&*found.0, &*found.1], found.2));
        }
        // Names that can't be read don't hide the others.
        let name = |text: &[u8]| {
            let mut table = [0, 3, 42].map(u16::to_be_bytes).concat();
            let mut names = Vec::new();
            for (platform, name) in [(1, &b"Macintosh "[..]), (3, &[0xD8, 0]), (3, text)] {
                let [length, start] = [name, &names].map(|bytes| bytes.len() as u16);
                let record = [platform, platform / 3, 0, 1, length, start];
                table.extend(record.map(u16::to_be_bytes).concat());
                names.extend(name);
            }
            table.extend(names);
            describe(&with_table(b"name", table, 0)).unwrap().0
        };
        assert_eq!(name(&[0, b'O', 0xD8, 0x3D, 0xDE, 0x00, 0]), "O\u{1F600}");
        assert_eq!(name(&[0, b'O', 0xDE, 0x00]), "Font preview");
        // Without a list of its letters it isn't a font.
        assert!(describe(&with_table(b"maxp", Vec::new(), 0)).is_err());
    }
    /// An "A" of 60 layers, each of which shows the next one twice.
    fn endless() -> Vec<u8> {
        const LAYERS: usize = 60;
        let mut table = vec![0; 34];
        table[1] = 1; // version
        table[17] = 34; // where the list of letters is
        table.extend([0, 0, 0, 1]);
        table.extend(letter_a().to_be_bytes());
        table.extend(10u32.to_be_bytes());
        for _ in 0..LAYERS {
            table.extend([32, 0, 0, 8, 3, 0, 0, 8]);
        }
        table.extend([2, 0, 0, 0x40, 0]); // a color
        with_table(b"COLR", table, 0)
    }
    /// This test would end with Filespace if that drew the letters itself.
    #[test]
    fn only_a_font_in_its_own_size_is_a_specimen() {
        for (name, width, is_one) in [
            ("a.TTF", WIDTH, true),
            ("a.ttf", 64, false),
            ("a.png", WIDTH, false),
        ] {
            assert_eq!(is_specimen(name.as_ref(), width), is_one, "{name} {width}");
        }
    }

    #[test]
    fn a_hostile_font_only_fails() {
        use crate::ui::preload::helper_pid;
        const DIR: &str = "FILESPACE_TEST_FONTS";
        let Some(dir) = std::env::var_os(DIR).map(std::path::PathBuf::from) else {
            let tmp = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fs::font::tests::a_hostile_font_only_fails",
                    "--nocapture",
                ])
                .env(DIR, tmp.path())
                .env("FILESPACE_PRELOAD_HELPER", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };
        // The helper has this limit, too, instead of its own of gigabytes.
        let limit = libc::rlimit {
            rlim_cur: 600 << 20,
            rlim_max: 600 << 20,
        };
        // SAFETY: only reads `limit`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_DATA, &limit) }, 0);
        let [good, bad] = ["good.ttf", "bad.TTF"].map(|name| dir.join(name));
        std::fs::write(&good, fixture()).unwrap();
        std::fs::write(&bad, endless()).unwrap();
        let cancel = AtomicBool::new(false);
        let font = load(&good, &cancel).unwrap();
        assert_eq!(font.image, draw(fixture(), &cancel).unwrap());
        assert!(!font.family.is_empty() && font.glyphs > 100);
        let helper = helper_pid();
        assert!(helper.is_some());
        // Another file with the same name and date, which has a name but can't be drawn.
        let date = std::fs::metadata(&good).unwrap().modified().unwrap();
        let mut other = fixture();
        let head = other.windows(4).position(|tag| tag == b"head").unwrap();
        other[head] = b'x';
        for (font, is_drawn) in [(other, false), (fixture(), true)] {
            std::fs::write(&good, font).unwrap();
            let file = std::fs::File::options().write(true).open(&good).unwrap();
            file.set_modified(date).unwrap();
            assert_eq!(load(&good, &cancel).is_ok(), is_drawn);
        }
        assert_eq!(helper_pid(), helper);
        let failed = load(&bad, &cancel).err();
        println!("{failed:?}");
        assert!(failed.is_some());
        assert!(load(&good, &cancel).is_ok() && helper_pid() != helper);
        assert_eq!(
            load(&good, &AtomicBool::new(true)).err().as_deref(),
            Some("Cancelled")
        );
    }
}
