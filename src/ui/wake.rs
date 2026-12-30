//! Wake the active frontend without requiring an egui frame to drain repaint requests.
//! The shared services retain egui's CPU texture handles, but GPUI owns its rendering.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

pub struct NativeWake {
    ready: Arc<AtomicBool>,
    deadline: Mutex<Option<Instant>>,
    notified: AtomicBool,
    waiter: Mutex<Option<Waker>>,
}
#[allow(dead_code)] // The default binary only uses the egui forwarding path.
impl NativeWake {
    pub fn install(ctx: &egui::Context, ready: Arc<AtomicBool>) -> Arc<Self> {
        let wake = Arc::new(Self {
            ready,
            deadline: Mutex::new(None),
            notified: AtomicBool::new(false),
            waiter: Mutex::new(None),
        });
        ctx.data_mut(|data| data.insert_temp(egui::Id::new("filespace-native-wake"), wake.clone()));
        wake
    }
    pub fn signal(&self) {
        self.ready.store(true, Ordering::Release);
        self.notified.store(true, Ordering::Release);
        let waker = self.waiter.lock().unwrap().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
    pub fn wait(self: &Arc<Self>) -> WakeFuture {
        WakeFuture(self.clone())
    }
    pub fn take_ready(&self) -> bool {
        let mut deadline = self.deadline.lock().unwrap();
        if deadline.is_some_and(|time| time <= Instant::now()) {
            *deadline = None;
            self.ready.store(true, Ordering::Release);
        }
        self.ready.swap(false, Ordering::AcqRel)
    }
}
fn native(ctx: &egui::Context) -> Option<Arc<NativeWake>> {
    ctx.data(|data| data.get_temp(egui::Id::new("filespace-native-wake")))
}
pub fn request(ctx: &egui::Context) {
    if let Some(wake) = native(ctx) {
        wake.signal();
    } else {
        ctx.request_repaint();
    }
}
pub fn request_after(ctx: &egui::Context, delay: Duration) {
    if let Some(wake) = native(ctx) {
        let when = Instant::now() + delay;
        let mut deadline = wake.deadline.lock().unwrap();
        if deadline.is_none_or(|old| when < old) {
            *deadline = Some(when);
        }
    } else {
        ctx.request_repaint_after(delay);
    }
}

/// Register before checking the flag so a worker cannot wake between those operations.
pub struct WakeFuture(Arc<NativeWake>);
impl Future for WakeFuture {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut waiter = self.0.waiter.lock().unwrap();
        if self.0.notified.swap(false, Ordering::AcqRel) {
            *waiter = None;
            Poll::Ready(())
        } else {
            *waiter = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_wakes_repeatedly_without_egui_frames() {
        let ctx = egui::Context::default();
        let wake = NativeWake::install(&ctx, Arc::new(AtomicBool::new(false)));
        for _ in 0..100 {
            request(&ctx);
            assert!(wake.take_ready());
            assert!(!wake.take_ready());
        }
    }
    #[test]
    fn worker_signal_wakes_waiter_and_coalesces_bursts() {
        use std::sync::atomic::AtomicUsize;
        struct Counter(AtomicUsize);
        impl std::task::Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let ctx = egui::Context::default();
        let wake = NativeWake::install(&ctx, Arc::new(AtomicBool::new(false)));
        let count = Arc::new(Counter(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut task = Context::from_waker(&waker);
        let mut waiting = Box::pin(wake.wait());
        assert!(waiting.as_mut().poll(&mut task).is_pending());
        for _ in 0..100 {
            request(&ctx);
        }
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert!(waiting.as_mut().poll(&mut task).is_ready());
        assert!(Box::pin(wake.wait()).as_mut().poll(&mut task).is_pending());
        request(&ctx);
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn signal_before_registration_is_not_lost() {
        let ctx = egui::Context::default();
        let wake = NativeWake::install(&ctx, Arc::new(AtomicBool::new(false)));
        request(&ctx);
        let mut task = Context::from_waker(Waker::noop());
        assert!(Box::pin(wake.wait()).as_mut().poll(&mut task).is_ready());
    }
    #[test]
    fn delayed_wake_is_consumed_once() {
        let ctx = egui::Context::default();
        let wake = NativeWake::install(&ctx, Arc::new(AtomicBool::new(false)));
        request_after(&ctx, Duration::ZERO);
        assert!(wake.take_ready());
        assert!(!wake.take_ready());
    }
}
