//! Wheel notches animate on compositor frames, independently of background polling.
use super::*;
use std::time::Instant;
#[derive(Default)]
pub(super) struct WheelMotion {
    pending: f32,
    last: Option<Instant>,
}
impl WheelMotion {
    fn add(&mut self, delta: f32) {
        if self.pending.signum() != delta.signum() {
            self.pending = 0.;
        }
        self.pending += delta;
        self.last.get_or_insert_with(Instant::now);
    }
    fn step(&mut self, now: Instant) -> f32 {
        let seconds = self
            .last
            .replace(now)
            .map_or(0., |last| now.duration_since(last).as_secs_f32());
        let delta = advance(&mut self.pending, seconds);
        if self.pending == 0. {
            self.last = None;
        }
        delta
    }
}
fn advance(pending: &mut f32, seconds: f32) -> f32 {
    // Exponential easing is independent of monitor refresh rate (~95% in 150 ms).
    let delta = *pending * (1. - (-seconds * 20.).exp());
    *pending -= delta;
    if pending.abs() < 0.1 {
        let rest = *pending;
        *pending = 0.;
        delta + rest
    } else {
        delta
    }
}
impl Filespace {
    pub(super) fn wheel_scroll(
        &mut self,
        id: PanelId,
        delta: Point<Pixels>,
        smooth: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.core.ws.panel(id) else {
            return false;
        };
        let tab = panel.tab();
        let horizontal =
            tab.prefs.mode == ViewMode::List && !tab.query.flatten && tab.visible.groups.is_empty();
        if tab.columns_active() {
            return false;
        }
        let amount = if horizontal && delta.x != px(0.) {
            delta.x
        } else {
            delta.y
        };
        let amount = f32::from(amount) * self.core.cfg.scroll_speed;
        if smooth && self.core.cfg.animations {
            self.wheel_motions.entry(id).or_default().add(amount);
        } else {
            self.wheel_motions.remove(&id);
            self.apply_wheel(id, amount);
        }
        cx.notify();
        true
    }
    fn apply_wheel(&self, id: PanelId, amount: f32) {
        let Some(panel) = self.core.ws.panel(id) else {
            return;
        };
        let tab = panel.tab();
        if tab.prefs.mode == ViewMode::List && !tab.query.flatten && tab.visible.groups.is_empty() {
            if let Some(scroll) = self.column_scrolls.get(&id) {
                scroll.set_offset(scroll.offset() + point(px(amount), px(0.)));
            }
        } else if !tab.columns_active() {
            if let Some(scroll) = self.scrolls.get(&id) {
                scroll.scroll_by(px(-amount));
            }
        }
    }
    pub(super) fn animate_wheel(&mut self, window: &Window) {
        let now = Instant::now();
        let steps: Vec<_> = self
            .wheel_motions
            .iter_mut()
            .map(|(id, motion)| (*id, motion.step(now)))
            .collect();
        for (id, amount) in steps {
            self.apply_wheel(id, amount);
        }
        self.wheel_motions
            .retain(|id, motion| motion.pending != 0. && self.core.ws.panel(*id).is_some());
        if !self.wheel_motions.is_empty() {
            window.request_animation_frame();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::{WheelMotion, advance};
    #[test]
    fn same_distance_at_60_and_144_hz() {
        fn simulate(hz: usize) -> (f32, f32) {
            let mut remaining = 120.;
            let mut sum = 0.;
            for _ in 0..hz {
                sum += advance(&mut remaining, 1. / hz as f32);
            }
            (sum, remaining)
        }
        for hz in [60, 144] {
            let (sum, remaining) = simulate(hz);
            assert!((sum - 120.).abs() < 0.001);
            assert_eq!(remaining, 0.);
        }
    }
    #[test]
    fn reversing_wheel_discards_old_momentum() {
        let mut motion = WheelMotion::default();
        motion.add(100.);
        motion.add(-20.);
        assert_eq!(motion.pending, -20.);
    }
}
