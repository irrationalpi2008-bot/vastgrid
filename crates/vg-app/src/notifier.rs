//! `vg_core::Notifier` for egui: background work wakes the UI with a rate-limited repaint.
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Minimum spacing between repaints requested by background work (about 30 Hz).
pub const MIN_WAKE_INTERVAL: Duration = Duration::from_millis(33);

/// Wakes egui with `request_repaint`, at most about 30 times per second: wake-ups inside the
/// interval are folded into one delayed repaint, so busy jobs cannot spin the UI.
pub struct EguiNotifier {
    ctx: egui::Context,
    last: Mutex<Option<Instant>>,
}

impl EguiNotifier {
    pub fn new(ctx: egui::Context) -> Self {
        EguiNotifier {
            ctx,
            last: Mutex::new(None),
        }
    }

    /// Delay before the next repaint for a wake-up at `now`, updating the last-wake time.
    /// `None` means repaint immediately.
    fn delay(&self, now: Instant) -> Option<Duration> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            Some(t) if now.saturating_duration_since(t) < MIN_WAKE_INTERVAL => {
                Some(MIN_WAKE_INTERVAL - now.saturating_duration_since(t))
            }
            _ => {
                *last = Some(now);
                None
            }
        }
    }
}

impl vg_core::Notifier for EguiNotifier {
    fn wake(&self) {
        match self.delay(Instant::now()) {
            None => self.ctx.request_repaint(),
            Some(d) => self.ctx.request_repaint_after(d),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::Notifier;

    #[test]
    fn rate_limits_wakeups() {
        let n = EguiNotifier::new(egui::Context::default());
        let t0 = Instant::now();
        assert_eq!(n.delay(t0), None);
        let d = n.delay(t0 + Duration::from_millis(10)).unwrap();
        assert_eq!(d, Duration::from_millis(23));
        assert_eq!(n.delay(t0 + Duration::from_millis(40)), None);
        n.wake();
    }
}
