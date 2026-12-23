//! Waiting in headless UI tests. Background work (viewport fetches, host jobs, selection
//! summaries, file loading) finishes on other threads at its own pace, slower on a loaded CI
//! runner: tests run frames until a condition holds, with a generous deadline after which they
//! fail with what they were waiting for. Never a fixed number of frames or a fixed sleep.
#![allow(dead_code)]
use egui_kittest::Harness;
use std::time::{Duration, Instant};
use vg_app::VastgridApp;

/// How long any single wait may take before the test fails.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Runs frames until `done` holds; panics naming `what` after [`TIMEOUT`].
pub fn until<S>(h: &mut Harness<'_, S>, what: &str, mut done: impl FnMut(&S) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        h.run_steps(2);
        if done(h.state()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {TIMEOUT:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runs frames until the app has no background work left ([`VastgridApp::background_work`])
/// twice in a row, with frames in between, so results that arrived were applied and nothing
/// they started is still running. Panics naming the outstanding work after [`TIMEOUT`].
pub fn settle(h: &mut Harness<'_, VastgridApp>) {
    let deadline = Instant::now() + TIMEOUT;
    let mut quiet = 0;
    loop {
        h.run_steps(2);
        match h.state().background_work() {
            None => {
                quiet += 1;
                if quiet == 2 {
                    return;
                }
            }
            Some(work) => {
                quiet = 0;
                assert!(
                    Instant::now() < deadline,
                    "app still busy after {TIMEOUT:?}: {work}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}
