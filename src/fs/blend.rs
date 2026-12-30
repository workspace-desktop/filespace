//! Read the saved Blender thumbnail without loading scenes or executing Python.
use std::{
    io::{BufRead, BufReader, Read},
    sync::atomic::{AtomicBool, Ordering},
};
pub fn thumbnail(file: std::fs::File, cancel: &AtomicBool) -> Result<image::RgbaImage, String> {
    let mut input = BufReader::new(file);
    let magic = input.fill_buf().map_err(|e| e.to_string())?;
    let reader: Box<dyn Read> = if magic.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(input))
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let mut decoder = zstd::stream::read::Decoder::new(input).map_err(|e| e.to_string())?;
        decoder.window_log_max(25).map_err(|e| e.to_string())?;
        Box::new(decoder)
    } else {
        Box::new(input)
    };
    read_thumbnail(reader.take(32 * 1024 * 1024), cancel)
}
fn read_thumbnail(mut input: impl Read, cancel: &AtomicBool) -> Result<image::RgbaImage, String> {
    let mut header = [0; 12];
    input.read_exact(&mut header).map_err(|e| e.to_string())?;
    if &header[..7] != b"BLENDER" {
        return Err("Unsupported Blender file header".into());
    }
    let modern = &header[7..12] == b"17-01";
    let (block_size, little) = if modern {
        let mut rest = [0; 5];
        input.read_exact(&mut rest).map_err(|e| e.to_string())?;
        if rest[0] != b'v' || !rest[1..].iter().all(u8::is_ascii_digit) {
            return Err("Unsupported Blender file version".into());
        }
        (32, true)
    } else {
        let size = match header[7] {
            b'_' => 20,
            b'-' => 24,
            _ => return Err("Unsupported Blender file version".into()),
        };
        let little = match header[8] {
            b'v' => true,
            b'V' => false,
            _ => return Err("Invalid Blender byte order".into()),
        };
        (size, little)
    };
    let number = |b: &[u8]| -> u32 {
        let b: [u8; 4] = b.try_into().unwrap();
        if little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let mut block = vec![0; block_size];
        input
            .read_exact(&mut block)
            .map_err(|_| "No saved preview in this Blender file")?;
        let len = if modern {
            u64::from_le_bytes(block[16..24].try_into().unwrap())
        } else {
            number(&block[4..8]) as u64
        };
        match &block[..4] {
            b"TEST" => {
                let mut shape = [0; 8];
                input.read_exact(&mut shape).map_err(|e| e.to_string())?;
                let (w, h) = (number(&shape[..4]), number(&shape[4..]));
                if w == 0 || h == 0 || w > 4096 || h > 4096 {
                    return Err("Invalid Blender preview dimensions".into());
                }
                let count = w as u64 * h as u64 * 4;
                if w == 0
                    || h == 0
                    || w > 4096
                    || h > 4096
                    || count > 16 * 1024 * 1024
                    || count + 8 != len
                {
                    return Err("Invalid Blender preview dimensions".into());
                }
                let mut pixels = vec![0; count as usize];
                input.read_exact(&mut pixels).map_err(|e| e.to_string())?;
                let mut image =
                    image::RgbaImage::from_raw(w, h, pixels).ok_or("Invalid preview pixels")?;
                image::imageops::flip_vertical_in_place(&mut image);
                return Ok(image);
            }
            b"REND" if len < 1024 * 1024 => {
                std::io::copy(&mut input.by_ref().take(len), &mut std::io::sink())
                    .map_err(|e| e.to_string())?;
            }
            _ => return Err(
                "No saved preview. Enable Save Preview Images in Blender and save the file again."
                    .into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modern_header_and_compressed_previews() {
        use std::io::Write;
        let mut bytes = b"BLENDER17-01v0500".to_vec();
        bytes.extend(b"TEST");
        bytes.extend([0; 12]);
        bytes.extend(12u64.to_le_bytes());
        bytes.extend(1u64.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend([20, 40, 60, 255]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&bytes).unwrap();
        for (i, data) in [
            bytes.clone(),
            gzip.finish().unwrap(),
            zstd::stream::encode_all(bytes.as_slice(), 1).unwrap(),
        ]
        .into_iter()
        .enumerate()
        {
            let path = std::env::temp_dir()
                .join(format!("filespace-blend-{}-{i}.blend", std::process::id()));
            std::fs::write(&path, data).unwrap();
            let image =
                thumbnail(std::fs::File::open(&path).unwrap(), &AtomicBool::new(false)).unwrap();
            assert_eq!(image.get_pixel(0, 0).0, [20, 40, 60, 255]);
            std::fs::remove_file(path).unwrap();
        }
    }
    #[test]
    fn embedded_preview_is_bounded_and_flipped() {
        for pointer in [b'_', b'-'] {
            let mut bytes = b"BLENDER-v400".to_vec();
            bytes[7] = pointer;
            bytes.extend(b"TEST");
            bytes.extend(16u32.to_le_bytes());
            bytes.extend(vec![0; if pointer == b'-' { 16 } else { 12 }]);
            bytes.extend(1u32.to_le_bytes());
            bytes.extend(2u32.to_le_bytes());
            bytes.extend([255, 0, 0, 255, 0, 0, 255, 255]);
            let image = read_thumbnail(bytes.as_slice(), &AtomicBool::new(false)).unwrap();
            assert_eq!(image.get_pixel(0, 0).0, [0, 0, 255, 255]);
            let offset = 12 + if pointer == b'-' { 24 } else { 20 };
            bytes[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(read_thumbnail(bytes.as_slice(), &AtomicBool::new(false)).is_err());
        }
    }
}
