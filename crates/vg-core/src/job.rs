//! Cancellation, progress and background-job plumbing shared by every long-running operation.
use crate::error::{CoreError, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Called (from any thread) when background work has new results; the UI maps it to
/// `egui::Context::request_repaint`. Implementations must be cheap and may be called often.
pub trait Notifier: Send + Sync {
    fn wake(&self);
}

pub struct NoopNotifier;
impl Notifier for NoopNotifier {
    fn wake(&self) {}
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64).min(1.0) as f32
        }
    }
}

/// Cancel token + progress counters handed to a job body. Cheap to clone.
#[derive(Clone, Debug, Default)]
pub struct JobCtl {
    cancel: Cancel,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
}

impl JobCtl {
    pub fn new(total: u64) -> Self {
        let c = Self::default();
        c.total.store(total, Ordering::Relaxed);
        c
    }
    pub fn cancel_token(&self) -> &Cancel {
        &self.cancel
    }
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
    /// Err(Cancelled) if cancelled; call every ~64K rows inside hot loops.
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err(CoreError::Cancelled)
        } else {
            Ok(())
        }
    }
    pub fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }
    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }
    pub fn progress(&self) -> Progress {
        Progress {
            done: self.done.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
        }
    }
}

/// A running background job. Dropping the handle does NOT cancel the job.
pub struct JobHandle<T> {
    ctl: JobCtl,
    rx: Mutex<mpsc::Receiver<Result<T>>>,
}

impl<T: Send + 'static> JobHandle<T> {
    /// Runs `f` on a dedicated std thread; calls `notify.wake()` when it finishes.
    pub fn spawn<F>(name: &str, notify: Arc<dyn Notifier>, f: F) -> Self
    where
        F: FnOnce(&JobCtl) -> Result<T> + Send + 'static,
    {
        let ctl = JobCtl::default();
        let job_ctl = ctl.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let r = f(&job_ctl);
                let _ = tx.send(r);
                notify.wake();
            })
            .expect("failed to spawn job thread");
        JobHandle {
            ctl,
            rx: Mutex::new(rx),
        }
    }
    pub fn ctl(&self) -> &JobCtl {
        &self.ctl
    }
    pub fn cancel(&self) {
        self.ctl.cancel();
    }
    /// Non-blocking: Some(result) exactly once, after the job finished.
    pub fn try_take(&self) -> Option<Result<T>> {
        self.rx.lock().ok()?.try_recv().ok()
    }
    pub fn wait(self) -> Result<T> {
        let rx = self.rx.into_inner().map_err(|_| CoreError::Cancelled)?;
        rx.recv().unwrap_or(Err(CoreError::Cancelled))
    }
}
