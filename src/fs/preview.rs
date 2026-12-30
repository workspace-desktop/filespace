//! Bounded, cancellable readers for inspector previews. Helpers only read an already-open
//! regular file; no shell, extraction, playback, or execution of the selected file.
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIMIT: usize = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
const INPUT: &str = "/proc/self/fd/0";

pub struct PreviewText {
    pub text: String,
    pub truncated: bool,
}

pub fn archive(path: &Path, cancel: &AtomicBool) -> Result<PreviewText, String> {
    run("bsdtar", &["-tf", INPUT], path, cancel)
}

pub fn pdf(path: &Path, cancel: &AtomicBool) -> Result<PreviewText, String> {
    run(
        "pdftotext",
        &["-f", "1", "-l", "10", "-layout", "-nopgbrk", INPUT, "-"],
        path,
        cancel,
    )
}

fn run(
    program: &str,
    args: &[&str],
    path: &Path,
    cancel: &AtomicBool,
) -> Result<PreviewText, String> {
    let tool = crate::fs::launch::find_in_path(program)
        .ok_or_else(|| format!("Install {program} to enable this preview"))?;
    let file =
        crate::fs::launch::open_regular_file(path).map_err(|e| format!("Could not read: {e}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut command = Command::new(tool);
    command
        .args(args)
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    capture(command, cancel, TIMEOUT)
}

fn capture(
    mut command: Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<PreviewText, String> {
    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start preview helper: {e}"))?;
    let mut stdout = child.stdout.take().unwrap();
    // Only our pipe's read end is nonblocking, so cancellation never waits for helper output.
    let fd = stdout.as_raw_fd();
    let nonblocking = unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) };
    let start = Instant::now();
    let mut bytes = Vec::new();
    let result = (|| {
        if nonblocking == -1 {
            return Err("Could not read preview output".into());
        }
        let mut chunk = [0; 8192];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            if start.elapsed() > timeout {
                return Err("Preview timed out".into());
            }
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                        if !status.success() {
                            return Err(
                                "Could not preview this file (unsupported, damaged, or encrypted)"
                                    .into(),
                            );
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n.min(LIMIT + 1 - bytes.len())]);
                    if bytes.len() > LIMIT {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let truncated = bytes.len() > LIMIT;
        bytes.truncate(LIMIT);
        Ok(PreviewText {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated,
        })
    })();
    // Also reap helpers on cancellation, timeout, excessive output, and read errors.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run against a directory containing document.pdf and archive.zip.
    #[test]
    #[ignore]
    fn real_preview_helpers() {
        let dir = std::path::PathBuf::from(
            std::env::var("FILESPACE_PREVIEW_TEST").expect("fixture directory"),
        );
        let cancel = AtomicBool::new(false);
        assert!(
            pdf(&dir.join("document.pdf"), &cancel)
                .unwrap()
                .text
                .contains("PDF inspector preview")
        );
        assert!(
            archive(&dir.join("archive.zip"), &cancel)
                .unwrap()
                .text
                .contains("documents/notes.txt")
        );
    }

    #[test]
    fn bounds_output_and_stops_slow_helpers() {
        let cancel = AtomicBool::new(false);
        let mut command = Command::new("sh");
        command
            .args(["-c", "yes preview"])
            .stdout(Stdio::piped())
            .process_group(0);
        let result = capture(command, &cancel, Duration::from_secs(2)).unwrap();
        assert!(result.truncated);
        assert_eq!(result.text.len(), LIMIT);
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdout(Stdio::piped())
            .process_group(0);
        let start = Instant::now();
        assert!(
            capture(command, &cancel, Duration::from_millis(100))
                .err()
                .unwrap()
                .contains("timed out")
        );
        assert!(start.elapsed() < Duration::from_secs(20));
    }
}
