//! `ViewportService`: the only caller of `GridModel::fetch`, on a dedicated thread.
//!
//! The UI thread calls [`ViewportService::request`] with the visible range every frame (cheap,
//! allocation-free and non-blocking) and draws [`ViewportService::latest`]. The worker widens the
//! request by two pages in the scroll direction, skips the fetch when the published window still
//! covers the request with margin, coalesces bursts (only the newest request is served) and
//! publishes the result by swapping an `Arc` behind a `RwLock` that is held only for the swap.
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::{Mutex, RwLock};
use std::ops::Range;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, Col, GridModel, Notifier};

/// Pages fetched ahead of the visible rows in the scroll direction.
const AHEAD_PAGES: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Req {
    gen: u64,
    rows: Range<u64>,
    cols: Range<Col>,
    /// -1 scrolling up, 1 down, 0 unknown.
    dir: i8,
}

#[derive(Default)]
struct Slot {
    pending: Option<Req>,
    invalidate: bool,
    shutdown: bool,
    gen: u64,
    last_rows: Range<u64>,
    last_cols: Range<Col>,
    last_epoch: u64,
    dir: i8,
    /// Cell whose edit text the UI wants, with its request ticket.
    edit_req: Option<(u64, Col, u64)>,
    /// Last edit-text ticket handed out.
    edit_ticket: u64,
}

struct Published {
    gen: u64,
    epoch: u64,
    window: Arc<CellWindow>,
    /// Edit text answered by the worker.
    edit: Option<EditAnswer>,
}

struct EditAnswer {
    row: u64,
    col: Col,
    /// Model epoch read just before the text was computed.
    epoch: u64,
    /// Newest request ticket this answer satisfies.
    ticket: u64,
    text: Arc<str>,
}

struct Shared {
    slot: Mutex<Slot>,
    published: RwLock<Published>,
}

/// Dedicated thread that calls `GridModel::fetch` so the UI thread never touches mmap or disk.
/// Requests are generation-tagged; stale blocks keep being drawn until a fresh one arrives.
pub struct ViewportService {
    shared: Arc<Shared>,
    model: Arc<dyn GridModel>,
    wake: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl ViewportService {
    pub fn new(model: Arc<dyn GridModel>, notify: Arc<dyn Notifier>) -> Self {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot {
                last_epoch: u64::MAX,
                ..Slot::default()
            }),
            published: RwLock::new(Published {
                gen: 0,
                epoch: u64::MAX,
                window: Arc::new(CellWindow::default()),
                edit: None,
            }),
        });
        let (wake, rx) = bounded(1);
        let worker_shared = shared.clone();
        let worker_model = model.clone();
        let thread = std::thread::Builder::new()
            .name("vg-viewport".into())
            .spawn(move || worker(worker_shared, worker_model, notify, rx))
            .ok();
        ViewportService {
            shared,
            model,
            wake,
            thread,
        }
    }

    /// Non-blocking. Fetches visible +/- 2 pages (prefetch). Returns the generation number.
    ///
    /// Repeating the same range without an epoch change or invalidation returns the previous
    /// generation and does not wake the worker.
    pub fn request(&self, rows: Range<u64>, cols: Range<Col>) -> u64 {
        let rows = rows.start..rows.end.max(rows.start);
        let cols = cols.start..cols.end.max(cols.start);
        let epoch = self.model.epoch();
        let mut s = self.shared.slot.lock();
        if s.gen > 0
            && rows == s.last_rows
            && cols == s.last_cols
            && epoch == s.last_epoch
            && !s.invalidate
        {
            return s.gen;
        }
        if s.gen > 0 && rows.start != s.last_rows.start {
            s.dir = if rows.start > s.last_rows.start {
                1
            } else {
                -1
            };
        }
        s.gen += 1;
        s.last_rows = rows.clone();
        s.last_cols = cols.clone();
        s.last_epoch = epoch;
        s.pending = Some(Req {
            gen: s.gen,
            rows,
            cols,
            dir: s.dir,
        });
        let gen = s.gen;
        drop(s);
        let _ = self.wake.try_send(());
        gen
    }

    /// Latest completed window (may be stale or empty; never blocks).
    pub fn latest(&self) -> Arc<CellWindow> {
        self.shared.published.read().window.clone()
    }

    /// Asks the worker for `GridModel::edit_text(row, col)` so the UI thread never calls the
    /// model itself (it may touch disk). Returns a ticket for [`ViewportService::edit_text`].
    /// Cheap and idempotent: an answer already computed at the model's current epoch, or a
    /// pending request for the same cell, is reused. Tickets are used instead of epochs because
    /// a model's epoch is only a change token (vg-doc's moves both ways while a file indexes).
    pub fn request_edit_text(&self, row: u64, col: Col) -> u64 {
        let epoch = self.model.epoch();
        {
            let p = self.shared.published.read();
            if let Some(a) = &p.edit {
                if (a.row, a.col, a.epoch) == (row, col, epoch) {
                    return a.ticket;
                }
            }
        }
        let mut s = self.shared.slot.lock();
        if let Some((r, c, t)) = s.edit_req {
            if (r, c) == (row, col) {
                return t;
            }
        }
        s.edit_ticket += 1;
        let ticket = s.edit_ticket;
        s.edit_req = Some((row, col, ticket));
        drop(s);
        let _ = self.wake.try_send(());
        ticket
    }

    /// The edit text of `(row, col)` once the worker has answered request `ticket` (or a later
    /// one for the same cell); `None` while pending. Never blocks on the model and does not
    /// allocate.
    pub fn edit_text(&self, row: u64, col: Col, ticket: u64) -> Option<Arc<str>> {
        match &self.shared.published.read().edit {
            Some(a) if (a.row, a.col) == (row, col) && a.ticket >= ticket => Some(a.text.clone()),
            _ => None,
        }
    }

    /// Generation of the newest request the published window answers (0 before the first).
    pub fn generation(&self) -> u64 {
        self.shared.published.read().gen
    }

    /// Model epoch changed (edit/sort/filter): drop caches and refetch.
    pub fn invalidate(&self) {
        let mut s = self.shared.slot.lock();
        s.invalidate = true;
        if s.pending.is_none() && s.gen > 0 {
            s.gen += 1;
            s.pending = Some(Req {
                gen: s.gen,
                rows: s.last_rows.clone(),
                cols: s.last_cols.clone(),
                dir: s.dir,
            });
        }
        drop(s);
        let _ = self.wake.try_send(());
    }

    /// The model this service fetches from (for cheap, non-fetching queries such as `shape`).
    pub fn model(&self) -> &Arc<dyn GridModel> {
        &self.model
    }

    /// Blocks until generation `gen` (or newer) is published or `timeout` passes. For tests and
    /// headless tools only: the UI thread must never wait on the service.
    pub fn wait_for(&self, gen: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.generation() >= gen {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for ViewportService {
    fn drop(&mut self) {
        // Detach rather than join: the worker may be inside a slow `fetch` (page faults on a
        // huge file) and the UI thread must not wait for it. It exits at its next wake-up, or
        // as soon as the channel disconnects, and drops its model reference then.
        self.shared.slot.lock().shutdown = true;
        let _ = self.wake.try_send(());
        drop(self.thread.take());
    }
}

/// Fetch range for a request: two pages ahead in the scroll direction, half a page behind
/// (one page each way when the direction is unknown), clamped to `0..limit`.
pub fn widen(range: &Range<u64>, dir: i8, limit: u64) -> Range<u64> {
    let page = (range.end - range.start).max(1);
    let (before, after) = match dir {
        1 => (page / 2, AHEAD_PAGES * page),
        -1 => (AHEAD_PAGES * page, page / 2),
        _ => (page, page),
    };
    let start = range.start.saturating_sub(before).min(limit);
    let end = range.end.saturating_add(after).min(limit);
    start..end.max(start)
}

fn widen_cols(range: &Range<Col>, limit: Col) -> Range<Col> {
    let pad = ((range.end - range.start) / 2).max(2);
    let start = range.start.saturating_sub(pad).min(limit);
    start..range.end.saturating_add(pad).min(limit).max(start)
}

/// Whether `win` answers `req` without a refetch: it covers the clamped request and still has
/// at least half a page of slack in the scroll direction (unless it reaches the table end).
fn covers(win: &CellWindow, rows: &Range<u64>, cols: &Range<Col>, dir: i8, nrows: u64) -> bool {
    if rows.start < win.rows.start || rows.end > win.rows.end {
        return false;
    }
    if cols.start < win.cols.start || cols.end > win.cols.end {
        return false;
    }
    let slack = (rows.end - rows.start) / 2;
    match dir {
        1 => win.rows.end >= nrows || win.rows.end - rows.end >= slack,
        -1 => win.rows.start == 0 || rows.start - win.rows.start >= slack,
        _ => true,
    }
}

fn worker(
    shared: Arc<Shared>,
    model: Arc<dyn GridModel>,
    notify: Arc<dyn Notifier>,
    rx: Receiver<()>,
) {
    let mut spare: Option<Arc<CellWindow>> = None;
    while rx.recv().is_ok() {
        let (req, invalidate, edit_req) = {
            let mut s = shared.slot.lock();
            if s.shutdown {
                return;
            }
            let inv = std::mem::take(&mut s.invalidate);
            (s.pending.take(), inv, s.edit_req.take())
        };
        if let Some((row, col, ticket)) = edit_req {
            // Small and latency-sensitive (formula bar, F2): answer before the window fetch.
            let epoch = model.epoch();
            let text: Arc<str> = model.edit_text(row, col).into();
            shared.published.write().edit = Some(EditAnswer {
                row,
                col,
                epoch,
                ticket,
                text,
            });
            notify.wake();
        }
        let Some(req) = req else { continue };
        let epoch = model.epoch();
        let shape = model.shape();
        let rows = req.rows.start.min(shape.rows)..req.rows.end.min(shape.rows);
        let cols = req.cols.start.min(shape.cols)..req.cols.end.min(shape.cols);
        {
            let p = shared.published.read();
            let fresh = !invalidate && p.epoch == epoch;
            if fresh && covers(&p.window, &rows, &cols, req.dir, shape.rows) {
                drop(p);
                shared.published.write().gen = req.gen;
                continue;
            }
        }
        let fetch_rows = widen(&rows, req.dir, shape.rows);
        let fetch_cols = widen_cols(&cols, shape.cols);
        let mut win = spare
            .take()
            .and_then(|a| Arc::try_unwrap(a).ok())
            .unwrap_or_default();
        win.rows = fetch_rows.clone();
        win.cols = fetch_cols.clone();
        win.clear();
        win.epoch = epoch;
        model.fetch(fetch_rows, fetch_cols, &mut win);
        let old = {
            let mut p = shared.published.write();
            p.gen = req.gen;
            p.epoch = epoch;
            std::mem::replace(&mut p.window, Arc::new(win))
        };
        spare = Some(old);
        notify.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoModel;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use vg_core::{NoopNotifier, Shape};

    const T: Duration = Duration::from_secs(10);

    /// Model whose fetch blocks while `gate` is closed and counts calls.
    struct SlowModel {
        inner: DemoModel,
        gate: AtomicBool,
        fetches: AtomicUsize,
        delay_ms: u64,
    }

    impl SlowModel {
        fn new(delay_ms: u64) -> Self {
            SlowModel {
                inner: DemoModel::new(1_000_000, 20),
                gate: AtomicBool::new(true),
                fetches: AtomicUsize::new(0),
                delay_ms,
            }
        }
    }

    impl GridModel for SlowModel {
        fn shape(&self) -> Shape {
            self.inner.shape()
        }
        fn col_header(&self, col: Col) -> String {
            self.inner.col_header(col)
        }
        fn epoch(&self) -> u64 {
            self.inner.epoch()
        }
        fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
            while !self.gate.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            self.fetches.fetch_add(1, Ordering::Relaxed);
            self.inner.fetch(rows, cols, out)
        }
        fn edit_text(&self, row: u64, col: Col) -> String {
            self.inner.edit_text(row, col)
        }
    }

    struct CountingNotifier(AtomicU64);
    impl Notifier for CountingNotifier {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn serves_requests_in_generation_order() {
        let notes = Arc::new(CountingNotifier(AtomicU64::new(0)));
        let svc = ViewportService::new(Arc::new(DemoModel::new(1000, 10)), notes.clone());
        assert_eq!(svc.generation(), 0);
        assert!(svc.latest().cells.is_empty());
        let g1 = svc.request(0..20, 0..5);
        assert!(svc.wait_for(g1, T));
        let w = svc.latest();
        assert!(w.rows.start == 0 && w.rows.end >= 40);
        assert_eq!(w.get(3, 3).map(|c| c.0), Some("row 3 col 3"));
        assert!(notes.0.load(Ordering::Relaxed) >= 1);
        // Same request: same generation, no new work.
        assert_eq!(svc.request(0..20, 0..5), g1);
        let g2 = svc.request(500..520, 0..5);
        assert!(g2 > g1);
        assert!(svc.wait_for(g2, T));
        assert!(svc.latest().rows.contains(&519));
        // Request past the end is clamped.
        let g3 = svc.request(990..1100, 8..30);
        assert!(svc.wait_for(g3, T));
        let w = svc.latest();
        assert_eq!(w.rows.end, 1000);
        assert_eq!(w.cols.end, 10);
    }

    #[test]
    fn prefetches_in_scroll_direction() {
        assert_eq!(widen(&(100..150), 1, 10_000), 75..250);
        assert_eq!(widen(&(100..150), -1, 10_000), 0..175);
        assert_eq!(widen(&(100..150), 0, 120), 50..120);
        assert_eq!(widen(&(5..5), 0, 0), 0..0);
        let model = Arc::new(SlowModel::new(0));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        let g = svc.request(1000..1050, 0..10);
        assert!(svc.wait_for(g, T));
        let g = svc.request(1060..1110, 0..10);
        assert!(svc.wait_for(g, T));
        let w = svc.latest();
        assert_eq!(w.rows, 1035..1210);
        // Small moves inside the prefetched block do not refetch.
        let before = model.fetches.load(Ordering::Relaxed);
        let g = svc.request(1065..1115, 0..10);
        assert!(svc.wait_for(g, T));
        assert_eq!(model.fetches.load(Ordering::Relaxed), before);
    }

    #[test]
    fn stale_window_while_fetching_and_latest_never_blocks() {
        let model = Arc::new(SlowModel::new(0));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        let g1 = svc.request(0..30, 0..5);
        assert!(svc.wait_for(g1, T));
        model.gate.store(false, Ordering::Release);
        let g2 = svc.request(500_000..500_030, 0..5);
        // The worker is stuck in fetch; latest() still answers instantly with the old window.
        for _ in 0..50 {
            let t = Instant::now();
            let w = svc.latest();
            assert!(t.elapsed() < Duration::from_millis(50));
            assert_eq!(w.rows.start, 0);
            assert!(svc.generation() < g2);
            std::thread::sleep(Duration::from_millis(1));
        }
        model.gate.store(true, Ordering::Release);
        assert!(svc.wait_for(g2, T));
        assert!(svc.latest().rows.contains(&500_000));
    }

    #[test]
    fn coalesces_bursts() {
        let model = Arc::new(SlowModel::new(0));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        model.gate.store(false, Ordering::Release);
        let mut last = 0;
        for i in 0..200u64 {
            last = svc.request(i * 1000..i * 1000 + 40, 0..8);
        }
        model.gate.store(true, Ordering::Release);
        assert!(svc.wait_for(last, T));
        assert_eq!(svc.generation(), last);
        assert!(svc.latest().rows.contains(&199_000));
        // The first request may already have been taken; everything else collapsed into one.
        assert!(model.fetches.load(Ordering::Relaxed) <= 2);
    }

    #[test]
    fn invalidate_and_epoch_refetch() {
        let model = Arc::new(SlowModel::new(0));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        let g = svc.request(0..20, 0..4);
        assert!(svc.wait_for(g, T));
        let n = model.fetches.load(Ordering::Relaxed);
        svc.invalidate();
        let deadline = Instant::now() + T;
        while model.fetches.load(Ordering::Relaxed) == n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(model.fetches.load(Ordering::Relaxed), n + 1);
        // An edit bumps the epoch; the same visible range is then refetched.
        model.inner.set(3, 3, "changed");
        let g = svc.request(0..20, 0..4);
        assert!(svc.wait_for(g, T));
        assert_eq!(svc.latest().get(3, 3).map(|c| c.0), Some("changed"));
    }

    #[test]
    fn shuts_down_on_drop() {
        let model = Arc::new(SlowModel::new(5));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        svc.request(0..20, 0..4);
        drop(svc);
        let deadline = Instant::now() + T;
        while Arc::strong_count(&model) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(Arc::strong_count(&model), 1);
    }

    #[test]
    fn drop_does_not_wait_for_a_slow_fetch() {
        let model = Arc::new(SlowModel::new(0));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        model.gate.store(false, Ordering::Release);
        svc.request(0..20, 0..4);
        std::thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        drop(svc);
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        model.gate.store(true, Ordering::Release);
        let deadline = Instant::now() + T;
        while Arc::strong_count(&model) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(Arc::strong_count(&model), 1);
    }

    #[test]
    fn edit_text_is_answered_off_thread_by_ticket() {
        let model = Arc::new(DemoModel::new(1000, 10));
        let svc = ViewportService::new(model.clone(), Arc::new(NoopNotifier));
        let wait = |t: u64, row: u64, col: Col| {
            let deadline = Instant::now() + T;
            loop {
                if let Some(text) = svc.edit_text(row, col, t) {
                    return text;
                }
                assert!(Instant::now() < deadline, "no answer");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let t1 = svc.request_edit_text(5, 1);
        assert_eq!(svc.request_edit_text(5, 1), t1, "pending request reused");
        assert_eq!(&*wait(t1, 5, 1), "12.75");
        assert!(svc.edit_text(5, 2, t1).is_none(), "other cell");
        // Same cell at the same epoch: the answer is reused.
        assert_eq!(svc.request_edit_text(5, 1), t1);
        // An edit changes the epoch: a new ticket, and the old answer does not satisfy it.
        model.set(5, 1, "hello");
        let t2 = svc.request_edit_text(5, 1);
        assert!(t2 > t1);
        assert_eq!(&*wait(t2, 5, 1), "hello");
    }
}
