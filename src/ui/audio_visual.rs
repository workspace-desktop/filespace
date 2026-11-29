//! Cancellable, bounded whole-track audio pictures shared by both frontends.
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioView {
    None,
    #[default]
    Waveform,
    Spectrogram,
}
impl AudioView {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Waveform => "Waveform",
            Self::Spectrogram => "Spectrogram",
        }
    }
}
/// What the Inspector shows for a tracker module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleView {
    #[default]
    Pattern,
    Samples,
    /// The waveform or spectrogram chosen as [`AudioView`].
    Audio,
}
const W: usize = 1200;
const H: usize = 320;
type ResultSlot = Arc<Mutex<Option<Result<egui::TextureHandle, String>>>>;
#[derive(Default)]
pub struct AudioVisual {
    key: Option<(PathBuf, AudioView)>,
    cancel: Arc<AtomicBool>,
    result: ResultSlot,
}
impl Drop for AudioVisual {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl AudioVisual {
    pub fn sync(&mut self, path: &Path, mode: AudioView, duration: f64, ctx: &egui::Context) {
        if mode != AudioView::None && duration <= 0. {
            return;
        }
        let key = (path.to_path_buf(), mode);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.result = Arc::new(Mutex::new(None));
        self.key = Some(key.clone());
        if mode == AudioView::None {
            return;
        }
        if duration > 1800. {
            *self.result.lock().unwrap() = Some(Err("Audio visualization is limited to tracks up to 30 minutes. Playback is still available.".into()));
            return;
        }
        let (cancel, out, ctx) = (self.cancel.clone(), self.result.clone(), ctx.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let result = render(&key.0, mode, &cancel).map(|rgba| {
                ctx.load_texture(
                    "audio-visual",
                    egui::ColorImage::from_rgba_unmultiplied([W, H], &rgba),
                    egui::TextureOptions::LINEAR,
                )
            });
            if !cancel.load(Ordering::Relaxed) {
                *out.lock().unwrap() = Some(result);
                crate::ui::wake::request(&ctx);
            }
        });
    }
    pub fn result(&self) -> Option<Result<egui::TextureHandle, String>> {
        self.result.lock().ok()?.clone()
    }
}
fn render(path: &Path, mode: AudioView, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let tool = crate::fs::launch::find_in_path("ffmpeg")
        .ok_or("Install ffmpeg to enable audio visualizations")?;
    let input = crate::fs::launch::open_regular_file(path).map_err(|e| e.to_string())?;
    let filter = match mode {
        AudioView::Waveform => {
            "aformat=channel_layouts=mono,aresample=22050,showwavespic=s=1200x320:colors=0xee813b:scale=sqrt:filter=peak,format=rgba"
        }
        _ => {
            "aformat=channel_layouts=mono,aresample=22050,showspectrumpic=s=1200x320:legend=0:scale=log:fscale=log:color=magma,format=rgba"
        }
    };
    let mut command = Command::new(tool);
    command
        .args([
            "-v",
            "error",
            "-nostdin",
            "-threads",
            "1",
            "-filter_complex_threads",
            "1",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
            "/proc/self/fd/0",
            "-t",
            "1800",
            "-filter_complex",
            filter,
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // The filters buffer decoded audio; cap helper address space as well as output and time.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 1024 * 1024 * 1024,
                rlim_max: 1024 * 1024 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let nonblocking = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let start = Instant::now();
    let result = (|| {
        if nonblocking == -1 {
            return Err("Could not read audio analysis".into());
        }
        let mut bytes = Vec::with_capacity(W * H * 4);
        let mut chunk = [0; 16384];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            if start.elapsed() > Duration::from_secs(30) {
                return Err("Audio analysis timed out; playback is still available".into());
            }
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                        if status.success() && bytes.len() == W * H * 4 {
                            return Ok(bytes);
                        }
                        return Err("Audio visualization unavailable for this file; playback is still available".into());
                    }
                }
                Ok(n) => {
                    if bytes.len() + n > W * H * 4 {
                        return Err("Invalid audio picture".into());
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.to_string()),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    result
}
pub fn fraction(position: f64, duration: f64) -> f32 {
    if position.is_finite() && duration.is_finite() && duration > 0. {
        (position / duration).clamp(0., 1.) as f32
    } else {
        0.
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn playhead_is_bounded() {
        assert_eq!(fraction(5., 10.), 0.5);
        assert_eq!(fraction(-2., 10.), 0.);
        assert_eq!(fraction(12., 10.), 1.);
        assert_eq!(fraction(f64::NAN, 10.), 0.);
        assert_eq!(fraction(1., 0.), 0.);
    }
    #[test]
    fn cancelled_analysis_never_starts_helper() {
        assert_eq!(
            render(
                Path::new("/nonexistent"),
                AudioView::Waveform,
                &AtomicBool::new(true)
            )
            .unwrap_err(),
            "Cancelled"
        );
    }
    /// Set COCKPIT_PLAYER_TEST to an audio fixture and put a delayed ffmpeg
    /// wrapper (sleep 5; exec /usr/bin/ffmpeg "$@") first in PATH.
    /// Runs the same workers as the inspectors without opening a desktop window.
    #[test]
    #[ignore]
    fn playback_during_pending_visualization() {
        let path = PathBuf::from(std::env::var("COCKPIT_PLAYER_TEST").unwrap());
        let ctx = egui::Context::default();
        for mode in [AudioView::Waveform, AudioView::Spectrogram] {
            let player = crate::ui::media::Player::new(&ctx, path.clone(), false, 0.);
            let deadline = Instant::now();
            while player.status().duration <= 0. {
                assert!(player.status().error.is_none());
                assert!(deadline.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut visual = AudioVisual::default();
            visual.sync(&path, mode, player.status().duration, &ctx);
            player.pause(false);
            let deadline = Instant::now();
            while player.status().position < 0.3 {
                assert!(player.status().error.is_none());
                assert!(deadline.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                visual.result().is_none(),
                "Helper must still be delayed for this test"
            );
            eprintln!(
                "{mode:?}: playback at {:.2}s while visualization is pending",
                player.status().position
            );
            while visual.result().is_none() {
                assert!(deadline.elapsed() < Duration::from_secs(12));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(visual.result().unwrap().is_ok());
            assert!(player.status().position > 1.);
        }
    }
    #[test]
    fn generated_audio_has_both_pictures() {
        if crate::fs::launch::find_in_path("ffmpeg").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("cockpit-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1",
                    "-y"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let wave = render(&path, AudioView::Waveform, &AtomicBool::new(false)).unwrap();
        let spectrum = render(&path, AudioView::Spectrogram, &AtomicBool::new(false)).unwrap();
        assert_eq!(wave.len(), W * H * 4);
        assert_eq!(spectrum.len(), W * H * 4);
        assert_ne!(wave, spectrum);
        assert!(spectrum.chunks_exact(4).any(|p| p[0] > 80));
        let _ = std::fs::remove_dir_all(dir);
    }
}
