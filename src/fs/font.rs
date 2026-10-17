//! Font specimens rendered in isolation: no font installation or application font changes.
use std::{
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
const LIMIT: usize = 32 * 1024 * 1024;
pub struct Specimen {
    pub family: String,
    pub style: String,
    pub glyphs: u16,
    pub image: egui::ColorImage,
}
pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Specimen, String> {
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
    render(data, cancel)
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
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn render(data: Vec<u8>, cancel: &AtomicBool) -> Result<Specimen, String> {
    use resvg::{tiny_skia, usvg};
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let face = ttf_parser::Face::parse(&data, 0).map_err(|e| format!("Cannot read font: {e:?}"))?;
    let name = |id| {
        face.names()
            .into_iter()
            .filter(|n| n.name_id == id)
            .find_map(|n| n.to_string())
    };
    let family = name(ttf_parser::name_id::TYPOGRAPHIC_FAMILY)
        .or_else(|| name(ttf_parser::name_id::FAMILY))
        .unwrap_or("Font preview".into());
    let style = name(ttf_parser::name_id::TYPOGRAPHIC_SUBFAMILY)
        .or_else(|| name(ttf_parser::name_id::SUBFAMILY))
        .unwrap_or_default();
    let glyphs = face.number_of_glyphs();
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
        let mut chars = std::collections::BTreeSet::new();
        if let Some(cmap) = face.tables().cmap {
            for table in cmap.subtables {
                if table.is_unicode() {
                    table.codepoints(|code| {
                        if chars.len() < 96 {
                            if let Some(c) = char::from_u32(code)
                                .filter(|c| !c.is_control() && !c.is_whitespace())
                            {
                                if face.glyph_index(c).is_some() {
                                    chars.insert(c);
                                }
                            }
                        }
                    });
                }
            }
        }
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
    let mut db = usvg::fontdb::Database::new();
    db.load_font_data(data);
    let render_family = db
        .faces()
        .next()
        .and_then(|f| f.families.first())
        .map(|f| f.0.clone())
        .ok_or("No usable font face")?;
    let mut svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='1400' height='820'><g fill='white' font-family='{}'>",
        xml(&render_family)
    );
    for (size, y, text) in samples {
        svg.push_str(&format!(
            "<text x='35' y='{y}' font-size='{size}' letter-spacing='2'>{}</text>",
            xml(&text)
        ));
    }
    svg.push_str("</g></svg>");
    let mut options = usvg::Options::default();
    options.fontdb = std::sync::Arc::new(db);
    let tree = usvg::Tree::from_str(&svg, &options).map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut pixels = tiny_skia::Pixmap::new(1400, 820).ok_or("Could not allocate font preview")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixels.as_mut(),
    );
    if !pixels.data().chunks_exact(4).any(|p| p[3] > 0) {
        return Err("This font has no renderable outlines".into());
    }
    Ok(Specimen {
        family,
        style,
        glyphs,
        image: egui::ColorImage::from_rgba_premultiplied([1400, 820], pixels.data()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let original = render(data.clone(), &cancel).unwrap();
        let restored = render(unpack_woff(&woff(&data)).unwrap(), &cancel).unwrap();
        assert_eq!(original.family, restored.family);
        assert_eq!(original.glyphs, restored.glyphs);
        assert_eq!(original.image.pixels, restored.image.pixels);
        assert!(original.image.pixels.iter().any(|p| p.a() > 0));
    }
    #[test]
    fn rejects_bad_woff_and_cancelled_render() {
        let mut data = woff(&fixture());
        assert!(unpack_woff(&data[..43]).is_err());
        data[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(unpack_woff(&data).is_err());
        let mut data = woff(&fixture());
        data[48..52].copy_from_slice(&0u32.to_be_bytes());
        assert!(unpack_woff(&data).is_err());
        assert!(render(fixture(), &AtomicBool::new(true)).is_err());
        assert!(render(vec![0; 100], &AtomicBool::new(false)).is_err());
    }
}
