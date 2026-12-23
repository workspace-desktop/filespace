//! On-demand tracker pictures use an independent libopenmpt reader so analysis
//! follows the player's decoder without seeking or muting the playing module.
use super::{AudioView, H, MAX_SECONDS, TOO_LONG};
use crate::fs::tracker::{FRAME_BYTES, SAMPLE_RATE, Stream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const WINDOW: usize = 1024;
const BANDS: usize = H / 4;

pub(super) fn render(
    file: &std::fs::File,
    mode: AudioView,
    window: Option<(f64, f64)>,
    width: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let stream = Stream::open(file)?;
    let rate = f64::from(SAMPLE_RATE);
    let duration = (stream.size() / FRAME_BYTES) as f64 / rate;
    if duration > MAX_SECONDS {
        return Err(TOO_LONG.into());
    }
    let (start, length) = window.unwrap_or((0., duration));
    let frames = (length.min(duration - start).max(0.) * rate).round() as u64;
    stream.seek((start * rate).round() as u64 * FRAME_BYTES);
    let mut pixels = vec![0; width * H * 4];
    let mut buf = [0; 1024 * FRAME_BYTES as usize];
    let mut history = [0.; WINDOW];
    let mut position = 0;
    let spectrum = (mode == AudioView::Spectrogram).then(Spectrum::new);
    let deadline = Instant::now() + Duration::from_secs(30);
    for x in 0..width {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let end = (x + 1) as u64 * frames / width as u64;
        let mut peak = 0.0_f32;
        while position < end {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            if Instant::now() > deadline {
                return Err("Audio analysis timed out".into());
            }
            let n = (end - position).min(1024) as usize * FRAME_BYTES as usize;
            let n = stream.read(&mut buf[..n]);
            if n == 0 {
                break;
            }
            for frame in buf[..n].chunks_exact(8) {
                let left = f32::from_le_bytes(frame[..4].try_into().unwrap());
                let right = f32::from_le_bytes(frame[4..].try_into().unwrap());
                let mono = (left + right) * 0.5;
                peak = peak.max(mono.abs());
                history[position as usize % WINDOW] = mono;
                position += 1;
            }
        }
        if let Some(spectrum) = &spectrum {
            spectrum.column(&history, position as usize % WINDOW, |band, level| {
                let rgb = [
                    (level * 2.).min(1.),
                    (level * level).powi(2),
                    (level * 3.).min(1.) * 0.45,
                ];
                for dy in 0..H / BANDS {
                    let y = H - 1 - (band * (H / BANDS) + dy);
                    let at = (y * width + x) * 4;
                    pixels[at..at + 3].copy_from_slice(&rgb.map(|c| (c * 255.) as u8));
                    pixels[at + 3] = 255;
                }
            });
        } else {
            let half = (peak.min(1.).sqrt() * (H / 2) as f32).round() as usize;
            for y in H / 2 - half..H / 2 + half {
                let at = (y * width + x) * 4;
                pixels[at..at + 4].copy_from_slice(&[238, 129, 59, 255]);
            }
        }
    }
    Ok(pixels)
}

/// Goertzel power in logarithmically spaced bands over a Hann-windowed mono slice.
struct Spectrum {
    hann: [f32; WINDOW],
    coeff: [f32; BANDS],
}

impl Spectrum {
    fn new() -> Self {
        use std::f32::consts::TAU;
        Self {
            hann: std::array::from_fn(|i| 0.5 - 0.5 * (TAU * i as f32 / (WINDOW - 1) as f32).cos()),
            coeff: std::array::from_fn(|i| {
                let hz = 40. * (11025_f32 / 40.).powf(i as f32 / (BANDS - 1) as f32);
                2. * (TAU * hz / SAMPLE_RATE as f32).cos()
            }),
        }
    }

    fn column(&self, history: &[f32; WINDOW], oldest: usize, mut paint: impl FnMut(usize, f32)) {
        let window: [f32; WINDOW] =
            std::array::from_fn(|i| history[(oldest + i) % WINDOW] * self.hann[i]);
        for (i, &coeff) in self.coeff.iter().enumerate() {
            let (mut prev, mut older) = (0., 0.);
            for &sample in &window {
                (prev, older) = (sample + coeff * prev - older, prev);
            }
            let power = (prev * prev + older * older - coeff * prev * older).max(0.);
            let magnitude = power.sqrt() * (4. / WINDOW as f32);
            paint(i, (1. + magnitude.max(1e-4).log10() / 4.).clamp(0., 1.));
        }
    }
}
