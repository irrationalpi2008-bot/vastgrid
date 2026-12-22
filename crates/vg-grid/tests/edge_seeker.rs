//! Ctrl+Arrow data-edge semantics (`scan_edge`) and the background `EdgeSeeker`.
use proptest::prelude::*;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, CellFlags, CellWindow, Col, GridModel, NoopNotifier, Notifier, Shape};
use vg_grid::{scan_edge, Cursor, DemoModel, EdgeFn, EdgeMove, EdgeSeeker, NavKey};

/// Grid from a picture: `#` filled, `f` formula with empty text, `p` pending, `.` blank.
struct Pic {
    rows: Vec<Vec<char>>,
}

impl Pic {
    fn new(lines: &[&str]) -> Self {
        Pic {
            rows: lines.iter().map(|l| l.chars().collect()).collect(),
        }
    }
}

impl GridModel for Pic {
    fn shape(&self) -> Shape {
        Shape {
            rows: self.rows.len() as u64,
            cols: self.rows.first().map_or(0, |r| r.len() as Col),
            rows_exact: true,
        }
    }
    fn col_header(&self, _c: Col) -> String {
        String::new()
    }
    fn epoch(&self) -> u64 {
        0
    }
    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        out.clear();
        for r in rows {
            for c in cols.clone() {
                match self.rows[r as usize][c as usize] {
                    '#' => out.push("x", CellFlags::default()),
                    'f' => out.push("", CellFlags::FORMULA),
                    'p' => out.push("", CellFlags::PENDING),
                    _ => out.push("", CellFlags::NUMBER),
                }
            }
        }
    }
    fn edit_text(&self, _r: u64, _c: Col) -> String {
        String::new()
    }
}

/// A gate `fetch` waits on: closed, each fetch blocks until it opens or `hold` elapses.
#[derive(Default)]
struct Gate {
    open: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn wait(&self, hold: Duration) {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .cv
            .wait_timeout_while(open, hold, |open| !*open)
            .unwrap_or_else(|e| e.into_inner());
    }

    fn open(&self) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }
}

/// Every cell filled; optionally blocks in `fetch` (up to `sleep`, or until `gate` opens) or
/// cancels a token after some fetches.
struct Filled {
    rows: u64,
    cols: Col,
    sleep: Duration,
    gate: Arc<Gate>,
    fetches: AtomicU64,
    cancel_after: Option<(u64, Cancel)>,
}

impl Filled {
    fn new(rows: u64, cols: Col) -> Self {
        Filled {
            rows,
            cols,
            sleep: Duration::ZERO,
            gate: Arc::default(),
            fetches: AtomicU64::new(0),
            cancel_after: None,
        }
    }
}

impl GridModel for Filled {
    fn shape(&self) -> Shape {
        Shape {
            rows: self.rows,
            cols: self.cols,
            rows_exact: false,
        }
    }
    fn col_header(&self, _c: Col) -> String {
        String::new()
    }
    fn epoch(&self) -> u64 {
        0
    }
    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        let n = self.fetches.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some((after, c)) = &self.cancel_after {
            if n >= *after {
                c.cancel();
            }
        }
        if !self.sleep.is_zero() {
            self.gate.wait(self.sleep);
        }
        out.clear();
        for _ in rows {
            for _ in cols.clone() {
                out.push("7", CellFlags::NUMBER);
            }
        }
    }
    fn edit_text(&self, _r: u64, _c: Col) -> String {
        String::new()
    }
}

#[derive(Default)]
struct Count(AtomicUsize);
impl Notifier for Count {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn edge(m: &dyn GridModel, r: u64, c: Col, key: NavKey) -> (u64, Col) {
    let t = scan_edge(m, Cursor::new(r, c), key, &Cancel::new()).expect("not cancelled");
    (t.row, t.col)
}

#[test]
fn semantics_table() {
    use NavKey::*;
    let m = Pic::new(&[
        "#.##.", // row 0
        "#....", // row 1
        "#..f.", // row 2
        ".....", // row 3
        "#.p..", // row 4
        "#....", // row 5
        ".....", // row 6
    ]);
    // (row, col, key, expected)
    let cases: &[(u64, Col, NavKey, (u64, Col))] = &[
        // Inside a run: to its end.
        (0, 0, CtrlDown, (2, 0)),
        (1, 0, CtrlDown, (2, 0)),
        // End of a run: next filled cell below.
        (2, 0, CtrlDown, (4, 0)),
        (4, 0, CtrlDown, (5, 0)),
        // Nothing below: last row.
        (5, 0, CtrlDown, (6, 0)),
        (6, 0, CtrlDown, (6, 0)),
        // From a blank: the next filled cell.
        (3, 0, CtrlDown, (4, 0)),
        (3, 0, CtrlUp, (2, 0)),
        (6, 0, CtrlUp, (5, 0)),
        (4, 0, CtrlUp, (2, 0)),
        (2, 0, CtrlUp, (0, 0)),
        (0, 0, CtrlUp, (0, 0)),
        // Empty column: straight to the edge.
        (2, 1, CtrlDown, (6, 1)),
        (5, 1, CtrlUp, (0, 1)),
        // Formula / pending cells with empty text count as filled.
        (0, 3, CtrlDown, (2, 3)),
        (0, 2, CtrlDown, (4, 2)),
        // Rows.
        (0, 0, CtrlRight, (0, 2)),
        (0, 2, CtrlRight, (0, 3)),
        (0, 3, CtrlRight, (0, 4)),
        (0, 4, CtrlRight, (0, 4)),
        (0, 4, CtrlLeft, (0, 3)),
        (0, 3, CtrlLeft, (0, 2)),
        (0, 2, CtrlLeft, (0, 0)),
        (2, 4, CtrlLeft, (2, 3)),
        (1, 0, CtrlRight, (1, 4)),
        // Non-Ctrl keys stay put.
        (3, 3, Down, (3, 3)),
        (3, 3, CtrlEnd, (3, 3)),
    ];
    for &(r, c, key, want) in cases {
        assert_eq!(edge(&m, r, c, key), want, "{key:?} from ({r},{c})");
    }
    // Out-of-table starts are clamped; empty tables never move.
    assert_eq!(edge(&m, 100, 0, CtrlUp), (5, 0));
    let empty = Pic::new(&[]);
    assert_eq!(edge(&empty, 3, 3, CtrlDown), (3, 3));
}

#[test]
fn cancelled_scan_returns_none() {
    let c = Cancel::new();
    c.cancel();
    let m = Filled::new(100, 1);
    assert_eq!(scan_edge(&m, Cursor::new(0, 0), NavKey::CtrlDown, &c), None);
}

fn demo_with_blanks() -> DemoModel {
    let m = DemoModel::new(57, 9);
    // Carve longer blank runs and an isolated value on top of DemoModel's diagonal blanks.
    for r in 20..35 {
        m.set(r, 3, "");
    }
    for c in 2..7 {
        m.set(40, c, "");
    }
    m.set(27, 3, "lonely");
    m
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn scan_matches_demo_data_edge(row in 0u64..57, col in 0u32..9, k in 0usize..4) {
        let m = demo_with_blanks();
        let key = [NavKey::CtrlUp, NavKey::CtrlDown, NavKey::CtrlLeft, NavKey::CtrlRight][k];
        let from = Cursor::new(row, col);
        let got = scan_edge(&m, from, key, &Cancel::new());
        prop_assert_eq!(got, Some(m.data_edge(from, key)));
    }
}

fn poll_all(s: &mut EdgeSeeker, n: usize) -> Vec<EdgeMove> {
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while out.len() < n && Instant::now() < deadline {
        if let Some(m) = s.poll(Duration::from_millis(100)) {
            out.push(m);
        }
    }
    out
}

fn chain(fast: bool) {
    let model = Arc::new(DemoModel::new(100, 4));
    let fast_fn: Option<EdgeFn> = fast.then(|| {
        let m = Arc::clone(&model);
        Arc::new(move |from, key, _c: &Cancel| Some(m.data_edge(from, key))) as EdgeFn
    });
    let notify = Arc::new(Count::default());
    let mut s = EdgeSeeker::new(model, fast_fn, notify.clone());
    assert!(!s.busy());
    assert_eq!(s.poll(Duration::ZERO), None);
    // Column 0 is blank at rows 0, 11, 22, ...
    s.push(
        Cursor::new(1, 0),
        Cursor::new(1, 0),
        NavKey::CtrlDown,
        false,
    );
    // Later `from`s are ignored while busy: the chain continues from the previous target.
    s.push(
        Cursor::new(90, 0),
        Cursor::new(90, 0),
        NavKey::CtrlDown,
        true,
    );
    s.push(
        Cursor::new(90, 0),
        Cursor::new(90, 0),
        NavKey::CtrlDown,
        false,
    );
    assert!(s.busy());
    let got = poll_all(&mut s, 3);
    let targets: Vec<_> = got.iter().map(|m| (m.target.row, m.extend)).collect();
    // The extending jump moved only the corner: the plain jump chains from the active cell (10).
    assert_eq!(targets, [(10, false), (12, true), (12, false)]);
    assert!(!s.busy());
    // `wake` runs right after a result is published, possibly just after we polled it.
    let t = Instant::now();
    while notify.0.load(Ordering::Relaxed) < 3 && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(notify.0.load(Ordering::Relaxed), 3);
    // Idle again: the next push starts from its own `from`.
    s.push(
        Cursor::new(23, 0),
        Cursor::new(23, 0),
        NavKey::CtrlUp,
        false,
    );
    assert_eq!(poll_all(&mut s, 1)[0].target, Cursor::new(21, 0));
    // Non-Ctrl keys complete in place.
    s.push(
        Cursor::new(5, 2),
        Cursor::new(5, 2),
        NavKey::PageDown,
        false,
    );
    assert_eq!(poll_all(&mut s, 1)[0].target, Cursor::new(5, 2));
}

/// Ctrl+Shift+Right then Ctrl+Down, pushed back to back: the extending jump moves only the corner,
/// so the plain jump starts at the unmoved active cell (A1) and lands on A10, not E10.
#[test]
fn plain_jump_after_extending_jump_starts_from_active_cell() {
    let row = "#####.";
    let lines: Vec<&str> = (0..10).map(|_| row).chain(["......"]).collect();
    let a1 = Cursor::new(0, 0);
    for extend_first in [true, false] {
        let mut s = EdgeSeeker::new(Arc::new(Pic::new(&lines)), None, Arc::new(NoopNotifier));
        s.push(a1, a1, NavKey::CtrlRight, extend_first);
        s.push(a1, a1, NavKey::CtrlDown, false);
        let got = poll_all(&mut s, 2);
        assert_eq!(got[0].target, Cursor::new(0, 4));
        let want = if extend_first {
            Cursor::new(9, 0)
        } else {
            Cursor::new(9, 4)
        };
        assert_eq!(got[1].target, want, "extend_first={extend_first}");
    }
    // Extending jumps chain from the moved corner, plain pushes use the caller's active cell.
    let mut s = EdgeSeeker::new(Arc::new(Pic::new(&lines)), None, Arc::new(NoopNotifier));
    s.push(a1, a1, NavKey::CtrlRight, true);
    s.push(a1, a1, NavKey::CtrlDown, true);
    let got = poll_all(&mut s, 2);
    assert_eq!(got[1].target, Cursor::new(9, 4));
}

#[test]
fn chaining_keeps_push_order_generic() {
    chain(false);
}

#[test]
fn chaining_keeps_push_order_fast() {
    chain(true);
}

/// Each fetch blocks for 5 s (or until the gate opens) on an endless column.
fn slow_model() -> Arc<Filled> {
    let mut m = Filled::new(u64::MAX / 2, 3);
    m.sleep = Duration::from_secs(5);
    Arc::new(m)
}

/// Generous bound for a call that must not wait for the worker: far below the 5 s fetch, far
/// above scheduler noise on a loaded CI runner.
const UI_CALL: Duration = Duration::from_millis(50);

#[test]
fn ui_calls_never_wait_for_a_slow_scan() {
    let model = slow_model();
    let gate = Arc::clone(&model.gate);
    let mut s = EdgeSeeker::new(model, None, Arc::new(NoopNotifier));
    s.push(
        Cursor::new(0, 0),
        Cursor::new(0, 0),
        NavKey::CtrlDown,
        false,
    );
    // The worker is now blocked inside its first 5 s fetch.
    std::thread::sleep(Duration::from_millis(60));
    for _ in 0..20 {
        let t = Instant::now();
        s.push(
            Cursor::new(0, 1),
            Cursor::new(0, 1),
            NavKey::CtrlDown,
            false,
        );
        assert!(s.busy());
        assert_eq!(s.poll(Duration::ZERO), None);
        assert!(t.elapsed() < UI_CALL, "{:?}", t.elapsed());
    }
    let t = Instant::now();
    s.cancel();
    assert!(t.elapsed() < UI_CALL, "{:?}", t.elapsed());
    // Cancelled: nothing comes out.
    let t = Instant::now();
    assert_eq!(s.poll(Duration::from_millis(150)), None);
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(!s.busy());
    // Let fetches return at once: the next scan walks the endless column chunk by chunk.
    s.push(
        Cursor::new(0, 0),
        Cursor::new(0, 0),
        NavKey::CtrlDown,
        false,
    );
    gate.open();
    std::thread::sleep(Duration::from_millis(10));
    let t = Instant::now();
    let worker = s.shut_down().expect("worker thread");
    assert!(t.elapsed() < UI_CALL, "{:?}", t.elapsed());
    // Shutting down cancels the endless scan between chunks: the worker exits soon.
    worker.join().expect("worker exits cleanly");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn drop_never_waits_for_a_blocked_fetch() {
    let model = slow_model();
    let mut s = EdgeSeeker::new(model, None, Arc::new(NoopNotifier));
    s.push(
        Cursor::new(0, 0),
        Cursor::new(0, 0),
        NavKey::CtrlDown,
        false,
    );
    // The worker is now blocked inside a 5 s fetch.
    std::thread::sleep(Duration::from_millis(60));
    let t = Instant::now();
    drop(s);
    assert!(t.elapsed() < UI_CALL, "{:?}", t.elapsed());
}

#[test]
fn panicking_scan_keeps_the_worker_alive() {
    let model = Arc::new(DemoModel::new(100, 4));
    let m = Arc::clone(&model);
    let fast: EdgeFn = Arc::new(move |from: Cursor, key, _c: &Cancel| {
        if from.row == 13 {
            panic!("edge fast path exploded (expected by the test)");
        }
        Some(m.data_edge(from, key))
    });
    let mut s = EdgeSeeker::new(model, Some(fast), Arc::new(NoopNotifier));
    s.push(
        Cursor::new(13, 0),
        Cursor::new(13, 0),
        NavKey::CtrlDown,
        false,
    );
    // The panic counts as "no movement" for that job.
    let got = s
        .poll(Duration::from_secs(10))
        .expect("a move despite the panic");
    assert_eq!(got.target, Cursor::new(13, 0));
    assert!(!s.busy());
    assert_eq!(s.poll(Duration::from_millis(50)), None);
    // The worker is still alive and chains on.
    s.push(
        Cursor::new(1, 0),
        Cursor::new(1, 0),
        NavKey::CtrlDown,
        false,
    );
    assert_eq!(poll_all(&mut s, 1)[0].target, Cursor::new(10, 0));
}

#[test]
fn cancel_discards_queued_and_unpolled() {
    let model = Arc::new(DemoModel::new(100, 4));
    let mut s = EdgeSeeker::new(model, None, Arc::new(NoopNotifier));
    s.push(
        Cursor::new(1, 0),
        Cursor::new(1, 0),
        NavKey::CtrlDown,
        false,
    );
    s.push(
        Cursor::new(1, 0),
        Cursor::new(1, 0),
        NavKey::CtrlDown,
        false,
    );
    // Let both finish but do not poll them.
    std::thread::sleep(Duration::from_millis(100));
    assert!(s.busy());
    s.cancel();
    assert!(!s.busy());
    assert_eq!(s.poll(Duration::from_millis(50)), None);
    // A fresh push after cancel starts from its own `from`, not the discarded chain.
    s.push(
        Cursor::new(30, 0),
        Cursor::new(30, 0),
        NavKey::CtrlDown,
        false,
    );
    assert_eq!(poll_all(&mut s, 1)[0].target, Cursor::new(32, 0));
}

#[test]
fn fast_path_on_100m_rows() {
    let model = Arc::new(DemoModel::new(100_000_000, 8));
    let m = Arc::clone(&model);
    let fast: EdgeFn =
        Arc::new(move |from, key, c: &Cancel| (!c.is_cancelled()).then(|| m.data_edge(from, key)));
    let mut s = EdgeSeeker::new(model.clone(), Some(fast), Arc::new(NoopNotifier));
    s.push(
        Cursor::new(99_999_990, 1),
        Cursor::new(99_999_990, 1),
        NavKey::CtrlDown,
        false,
    );
    s.push(Cursor::new(0, 0), Cursor::new(0, 0), NavKey::CtrlUp, true);
    s.push(
        Cursor::new(0, 0),
        Cursor::new(0, 0),
        NavKey::CtrlRight,
        false,
    );
    let got = poll_all(&mut s, 3);
    let want_down = model.data_edge(Cursor::new(99_999_990, 1), NavKey::CtrlDown);
    let want_up = model.data_edge(want_down, NavKey::CtrlUp);
    // The extending Ctrl+Up moved only the corner: the plain jump starts at the active cell.
    let want_right = model.data_edge(want_down, NavKey::CtrlRight);
    assert_eq!(
        got.iter().map(|m| m.target).collect::<Vec<_>>(),
        [want_down, want_up, want_right]
    );
    assert!(want_down.row > 99_999_990);
}

#[test]
fn generic_scan_of_10m_filled_rows() {
    let m = Filled::new(10_000_000, 2);
    let t = scan_edge(&m, Cursor::new(0, 1), NavKey::CtrlDown, &Cancel::new());
    assert_eq!(t, Some(Cursor::new(9_999_999, 1)));
    // Chunks grow to 64K rows, so 10M rows take a few hundred fetches, not millions.
    let fetches = m.fetches.load(Ordering::Relaxed);
    assert!(fetches < 400, "{fetches} fetches");
    let t = scan_edge(
        &m,
        Cursor::new(9_999_999, 1),
        NavKey::CtrlUp,
        &Cancel::new(),
    );
    assert_eq!(t, Some(Cursor::new(0, 1)));
}

#[test]
fn generic_scan_of_10m_rows_is_cancellable() {
    let cancel = Cancel::new();
    let mut m = Filled::new(10_000_000, 1);
    m.cancel_after = Some((5, cancel.clone()));
    let t = scan_edge(&m, Cursor::new(0, 0), NavKey::CtrlDown, &cancel);
    assert_eq!(t, None);
    assert_eq!(m.fetches.load(Ordering::Relaxed), 5);
}

#[test]
fn horizontal_scan_over_wide_rows() {
    let m = Filled::new(3, 100_000);
    assert_eq!(edge(&m, 1, 5, NavKey::CtrlRight), (1, 99_999));
    assert_eq!(edge(&m, 1, 99_999, NavKey::CtrlLeft), (1, 0));
}
