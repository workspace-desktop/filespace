//! Poll both pipes without blocking so a stalled helper cannot defeat timeout or cancellation.
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) fn run(
    command: &mut Command,
    input: Option<File>,
    output_fd: Option<RawFd>,
    cancel: &AtomicBool,
    timeout: Duration,
    mut stdout: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let parent = std::process::id();
    command
        .stdin(input.map_or_else(Stdio::null, Stdio::from))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // Only async-signal-safe syscalls between fork and exec. Bound probing, but avoid
    // RLIMIT_AS for encoders: high-resolution pictures and thread stacks need multiple GiB.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0
                || libc::getppid() as u32 != parent
                || libc::setpriority(
                    libc::PRIO_PROCESS,
                    0,
                    libc::getpriority(libc::PRIO_PROCESS, 0).max(10),
                ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = output_fd {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else {
                let limit = libc::rlimit {
                    rlim_cur: 1024 * 1024 * 1024,
                    rlim_max: 1024 * 1024 * 1024,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut tail = Vec::new();
    let start = Instant::now();
    let mut reaped = false;
    let result = (|| {
        for fd in [out.as_raw_fd(), err.as_raw_fd()] {
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Canceled".into());
            }
            if start.elapsed() >= timeout {
                return Err("Media helper timed out".into());
            }
            let out_eof = drain(&mut out, &mut stdout)?;
            let err_eof = drain(&mut err, |bytes| {
                tail.extend_from_slice(bytes);
                tail.drain(..tail.len().saturating_sub(8192));
                Ok(())
            })?;
            if out_eof
                && err_eof
                && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
            {
                reaped = true;
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "Media helper exited with {status}: {}",
                    String::from_utf8_lossy(&tail).trim()
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })();
    if !reaped {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.wait();
    result
}

fn drain(
    r: &mut impl Read,
    mut consume: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<bool, String> {
    let mut buf = [0; 8192];
    // Yield to the other pipe and cancellation even if one pipe is continually full.
    for _ in 0..16 {
        match r.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => consume(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(false)
}

pub(super) fn capture(
    command: &mut Command,
    input: Option<File>,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut result = Vec::new();
    run(
        command,
        input,
        None,
        cancel,
        Duration::from_secs(12),
        |bytes| {
            if result.len() + bytes.len() > 2 * 1024 * 1024 {
                return Err("Media helper output too large".into());
            }
            result.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    Ok(result)
}
