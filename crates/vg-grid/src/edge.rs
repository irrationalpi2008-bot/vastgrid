//! Ctrl+Arrow "jump to the data edge" off the UI thread.
//!
//! [`scan_edge`] implements Excel's data-edge rule over any `GridModel` by fetching the active
//! column (or row) in chunks; [`EdgeSeeker`] runs jumps on its own thread, one at a time and in
//! order, so holding Ctrl+Down on a 100M-row file never stalls a frame.
//!
//! The rule, for Ctrl+Down from `(r, c)` (the other directions are symmetric):
//!
//! - at the last row nothing moves;
//! - if `(r, c)` and `(r + 1, c)` are both non-empty, go to the last non-empty cell of that
//!   contiguous run;
//! - otherwise go to the next non-empty cell below `r`, or to the last row if there is none.
//!
//! A cell is empty when its display text is empty and it is neither a formula nor pending.
use crate::{Cursor, NavKey};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vg_core::{Cancel, CellFlags, CellWindow, Col, GridModel, Notifier};

/// A model-specific fast path for the edge search (for example `DemoModel::data_edge`).
/// Returns `None` when cancelled.
pub type EdgeFn = Arc<dyn Fn(Cursor, NavKey, &Cancel) -> Option<Cursor> + Send + Sync>;

/// First and largest chunk (in cells) fetched along a column.
const V_CHUNK: (u64, u64) = (256, 65_536);
/// First and largest chunk (in cells) fetched along a row.
const H_CHUNK: (u64, u64) = (64, 4_096);

/// Excel's Ctrl+Arrow target from `from` (only `NavKey::Ctrl{Up,Down,Left,Right}`; other keys
/// return `Some(from)`). `None` when `cancel` fired first.
///
/// Cells are read only through `GridModel::fetch`, in chunks that grow from a few hundred to
/// 64K cells, and `cancel` is checked between chunks. The shape is sampled once at the start.
pub fn scan_edge(
    model: &dyn GridModel,
    from: Cursor,
    key: NavKey,
    cancel: &Cancel,
) -> Option<Cursor> {
    let mut win = CellWindow::default();
    scan_edge_with(model, from, key, cancel, &mut win)
}

fn is_filled(win: &CellWindow, row: u64, col: Col) -> bool {
    match win.get(row, col) {
        Some((text, cell)) => {
            !text.is_empty()
                || cell.flags.contains(CellFlags::FORMULA)
                || cell.flags.contains(CellFlags::PENDING)
        }
        // The model returned fewer cells than asked (the table shrank): treat as blank.
        None => false,
    }
}

/// [`scan_edge`] with a caller-owned window so a worker thread reuses its buffers.
fn scan_edge_with(
    model: &dyn GridModel,
    from: Cursor,
    key: NavKey,
    cancel: &Cancel,
    win: &mut CellWindow,
) -> Option<Cursor> {
    let (vertical, forward) = match key {
        NavKey::CtrlUp => (true, false),
        NavKey::CtrlDown => (true, true),
        NavKey::CtrlLeft => (false, false),
        NavKey::CtrlRight => (false, true),
        _ => return Some(from),
    };
    if cancel.is_cancelled() {
        return None;
    }
    let shape = model.shape();
    if shape.rows == 0 || shape.cols == 0 {
        return Some(from);
    }
    // Clamp the start into the table, then work on a 1-D line of `len` positions.
    let from = Cursor::new(from.row.min(shape.rows - 1), from.col.min(shape.cols - 1));
    let (len, start) = if vertical {
        (shape.rows, from.row)
    } else {
        (shape.cols as u64, from.col as u64)
    };
    let at = |pos: u64| {
        if vertical {
            Cursor::new(pos, from.col)
        } else {
            Cursor::new(from.row, pos as Col)
        }
    };
    let last = if forward { len - 1 } else { 0 };
    if start == last {
        return Some(from);
    }
    let (mut chunk, max_chunk) = if vertical { V_CHUNK } else { H_CHUNK };

    // Positions to visit along the line, `start` itself included.
    let total = if forward { len - start } else { start + 1 };
    let mut visited = 0u64;
    let mut start_filled = false;
    // `None` until the first neighbour decides between "run" and "seek" mode.
    let mut in_run: Option<bool> = None;
    let mut prev = start;
    while visited < total {
        if cancel.is_cancelled() {
            return None;
        }
        let n = chunk.min(total - visited);
        // Half-open span of positions covered by this chunk.
        let (lo, hi) = if forward {
            (start + visited, start + visited + n)
        } else {
            (start + 1 - visited - n, start + 1 - visited)
        };
        let (rows, cols) = if vertical {
            (lo..hi, from.col..from.col + 1)
        } else {
            (from.row..from.row + 1, lo as Col..hi as Col)
        };
        win.rows = rows.clone();
        win.cols = cols.clone();
        win.clear();
        model.fetch(rows, cols, win);
        for i in 0..n {
            let pos = if forward {
                start + visited + i
            } else {
                start - visited - i
            };
            let c = at(pos);
            let filled = is_filled(win, c.row, c.col);
            if pos == start {
                start_filled = filled;
                continue;
            }
            let run = *in_run.get_or_insert(start_filled && filled);
            if run {
                if !filled {
                    return Some(at(prev));
                }
            } else if filled {
                return Some(c);
            }
            prev = pos;
        }
        visited += n;
        chunk = (chunk * 4).min(max_chunk);
    }
    Some(at(last))
}

/// Fill-handle double-click support: from `from` (a cell of the column next to the filled
/// selection, on the selection's last row) returns the last cell of the contiguous run of
/// non-empty cells that continues below it, or `from` itself when `from` or the cell under it is
/// empty (no data to follow). Same chunked, cancellable scan as Ctrl+Down; `None` when
/// cancelled.
pub fn scan_fill_end(model: &dyn GridModel, from: Cursor, cancel: &Cancel) -> Option<Cursor> {
    let shape = model.shape();
    if from.row.checked_add(1).is_none_or(|n| n >= shape.rows) || from.col >= shape.cols {
        return Some(from);
    }
    let mut win = CellWindow {
        rows: from.row..from.row + 2,
        cols: from.col..from.col + 1,
        ..CellWindow::default()
    };
    win.clear();
    model.fetch(win.rows.clone(), win.cols.clone(), &mut win);
    if !is_filled(&win, from.row, from.col) || !is_filled(&win, from.row + 1, from.col) {
        return Some(from);
    }
    scan_edge_with(model, from, NavKey::CtrlDown, cancel, &mut win)
}

/// A finished jump, in the order the keys were pushed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EdgeMove {
    pub key: NavKey,
    /// Shift was held: extend the selection instead of moving it.
    pub extend: bool,
    pub target: Cursor,
}

/// A queued jump; its start is taken from the seeker state when it begins (see `State`).
struct Job {
    key: NavKey,
    extend: bool,
}

#[derive(Default)]
struct State {
    /// Bumped by `cancel`; jobs and results of older generations are discarded.
    gen: u64,
    queue: VecDeque<Job>,
    /// Generation and cancel token of the job the worker is running.
    running: Option<(u64, Cancel)>,
    results: VecDeque<EdgeMove>,
    /// Where chained jumps start: plain (non-extending) jumps from `last_active`, extending ones
    /// from `last_corner`. An extending jump moves only the corner; a plain jump sets both to
    /// its target. Set from the caller's points when a push finds the seeker idle.
    last_active: Cursor,
    last_corner: Cursor,
    shutdown: bool,
}

impl State {
    fn busy(&self) -> bool {
        !self.queue.is_empty() || self.running.is_some() || !self.results.is_empty()
    }
}

struct Shared {
    state: Mutex<State>,
    /// Signals the worker: a new job or shutdown.
    work: Condvar,
    /// Signals pollers: a job finished or was cancelled.
    done: Condvar,
}

/// Background Ctrl+Arrow worker. See the module docs.
///
/// `push`, `busy` and `cancel` never wait for a running scan: they only take a short internal
/// lock that the worker never holds while scanning. Dropping the seeker never waits either: it
/// cancels the running scan, tells the worker to exit and detaches it (the worker stops at its
/// next cancellation check, between fetched chunks, and then releases the model).
pub struct EdgeSeeker {
    shared: Arc<Shared>,
    /// Kept only so tests can tell when the detached worker has exited.
    worker: Option<JoinHandle<()>>,
}

impl EdgeSeeker {
    /// `fast` replaces [`scan_edge`] when given. `notify.wake()` is called when a move is ready.
    pub fn new(model: Arc<dyn GridModel>, fast: Option<EdgeFn>, notify: Arc<dyn Notifier>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("vg-edge-seeker".into())
            .spawn(move || worker_loop(&worker_shared, &*model, fast.as_ref(), &*notify))
            .expect("failed to spawn edge seeker thread");
        EdgeSeeker {
            shared,
            worker: Some(worker),
        }
    }

    /// Queues a jump. `active` is the selection's active cell and `corner` its moving corner
    /// (equal for a single-cell selection). When idle, a plain jump starts from `active` and an
    /// extending one from `corner`; while earlier jumps are pending, a jump starts from where the
    /// previous ones left that point: a plain jump from the active cell (set by the last plain
    /// jump), an extending jump from the corner. So Ctrl+Shift+Right then Ctrl+Down walks down
    /// from the unmoved active cell, and repeated Ctrl+Down walks block by block.
    ///
    /// "Pending" includes finished moves that have not been polled yet. Keys other than
    /// Ctrl+Arrow complete with `target == from`.
    pub fn push(&mut self, active: Cursor, corner: Cursor, key: NavKey, extend: bool) {
        let mut st = self.shared.state.lock();
        if !st.busy() {
            st.last_active = active;
            st.last_corner = corner;
        }
        st.queue.push_back(Job { key, extend });
        drop(st);
        self.shared.work.notify_one();
    }

    /// Next finished move, waiting at most `wait` (use `Duration::ZERO` on the UI thread except
    /// for a tiny budget right after a push).
    pub fn poll(&mut self, wait: Duration) -> Option<EdgeMove> {
        let deadline = Instant::now().checked_add(wait);
        let mut st = self.shared.state.lock();
        loop {
            if let Some(m) = st.results.pop_front() {
                return Some(m);
            }
            if st.queue.is_empty() && st.running.is_none() {
                return None;
            }
            match deadline {
                Some(d) => {
                    if self.shared.done.wait_until(&mut st, d).timed_out() {
                        return st.results.pop_front();
                    }
                }
                None => self.shared.done.wait(&mut st),
            }
        }
    }

    /// Jumps are queued or running, or finished moves have not been polled yet.
    pub fn busy(&self) -> bool {
        self.shared.state.lock().busy()
    }

    /// Drops queued jumps and cancels the running one (Esc, a click, a model change).
    /// Unpolled results are discarded too.
    pub fn cancel(&mut self) {
        let mut st = self.shared.state.lock();
        st.gen = st.gen.wrapping_add(1);
        st.queue.clear();
        st.results.clear();
        if let Some((_, c)) = st.running.take() {
            c.cancel();
        }
        drop(st);
        // Wake pollers waiting for jobs that no longer exist.
        self.shared.done.notify_all();
    }
}

impl EdgeSeeker {
    /// Shuts the worker down like `drop` does and returns its thread handle, so a caller (a
    /// test) can join it to observe that it really exits.
    pub fn shut_down(mut self) -> Option<JoinHandle<()>> {
        self.stop();
        self.worker.take()
    }

    fn stop(&mut self) {
        self.cancel();
        self.shared.state.lock().shutdown = true;
        self.shared.work.notify_all();
    }
}

impl Drop for EdgeSeeker {
    fn drop(&mut self) {
        // Never join here: a model fetch blocked on slow IO would freeze the UI thread, which
        // drops the seeker when another document is opened. Dropping the handle detaches.
        self.stop();
    }
}

fn worker_loop(
    shared: &Shared,
    model: &dyn GridModel,
    fast: Option<&EdgeFn>,
    notify: &dyn Notifier,
) {
    let mut win = CellWindow::default();
    loop {
        let (job, gen, from, cancel) = {
            let mut st = shared.state.lock();
            let job = loop {
                if st.shutdown {
                    return;
                }
                if let Some(job) = st.queue.pop_front() {
                    break job;
                }
                shared.work.wait(&mut st);
            };
            let from = if job.extend {
                st.last_corner
            } else {
                st.last_active
            };
            let cancel = Cancel::new();
            st.running = Some((st.gen, cancel.clone()));
            (job, st.gen, from, cancel)
        };
        // A panicking model or fast path must not kill the worker (that would leave `running`
        // set: `busy()` true forever and long `poll`s hanging). Treat it as "no movement".
        let scan = std::panic::catch_unwind(AssertUnwindSafe(|| match fast {
            Some(f) => f(from, job.key, &cancel),
            None => scan_edge_with(model, from, job.key, &cancel, &mut win),
        }));
        let target = scan.unwrap_or(Some(from));
        let published = {
            let mut st = shared.state.lock();
            if st.running.as_ref().is_some_and(|(g, _)| *g == gen) {
                st.running = None;
            }
            if st.gen == gen && !cancel.is_cancelled() {
                // A fast path that gave up without being cancelled leaves the cursor in place.
                let target = target.unwrap_or(from);
                st.last_corner = target;
                if !job.extend {
                    st.last_active = target;
                }
                st.results.push_back(EdgeMove {
                    key: job.key,
                    extend: job.extend,
                    target,
                });
                true
            } else {
                false
            }
        };
        shared.done.notify_all();
        if published {
            notify.wake();
        }
    }
}
