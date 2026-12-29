//! A clock for tests of how much there is to do.

use std::time::Duration;

/// Like `Instant`, but it only counts while this thread computes. On a busy computer, the tests would fail otherwise.
pub struct Work(Duration);

impl Work {
    pub fn now() -> Self {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is valid for the duration of the call.
        let r = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
        assert_eq!(r, 0);
        Self(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
    }

    pub fn elapsed(&self) -> Duration {
        Self::now().0 - self.0
    }
}

#[test]
fn only_work_counts() {
    let (start, work) = (std::time::Instant::now(), Work::now());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        work.elapsed() < Duration::from_millis(200)
            && start.elapsed() >= Duration::from_millis(300)
    );
    while work.elapsed() < Duration::from_millis(20) {
        std::hint::black_box(0);
    }
    assert!(start.elapsed() >= Duration::from_millis(320));
}
