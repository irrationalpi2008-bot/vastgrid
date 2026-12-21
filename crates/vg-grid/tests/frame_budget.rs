//! Frame budget: request + latest + layout math for a 50x30 window over a 100M-row DemoModel.
//! Also proves the UI-side frame loop does not allocate in steady state.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::NoopNotifier;
use vg_grid::{DemoModel, GridMetrics, Viewport, ViewportService};

struct CountingAlloc;
thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}
// SAFETY: forwards to the system allocator; only bumps a thread-local counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn allocs() -> u64 {
    ALLOCS.with(Cell::get)
}

/// One frame of UI-side work: scroll, compute visible ranges, request, take the latest window
/// and lay out every visible cell (rect math + text lookup).
fn frame(svc: &ViewportService, v: &mut Viewport, m: &GridMetrics, dy: f32) -> usize {
    let shape = svc.model().shape();
    v.scroll_by(0.0, dy, m, shape);
    let rows = v.visible_rows(m, shape);
    let cols = v.visible_cols(m, shape);
    svc.request(rows.clone(), cols.clone());
    let win = svc.latest();
    let mut acc = 0usize;
    let mut x = v.col_left(m, cols.start);
    for c in cols {
        let w = m.col_width(c);
        for r in rows.clone() {
            let y = v.row_top(m, r);
            if let Some((t, cell)) = win.get(r, c) {
                acc += t.len() + cell.flags.0 as usize + (x + y + w) as usize % 2;
            }
        }
        x += w;
    }
    acc
}

/// Makes this thread block once on a contended parking_lot lock.
fn warm_up_parking() {
    let lock = Arc::new(parking_lot::Mutex::new(()));
    let ready = Arc::new(std::sync::Barrier::new(2));
    let (other, go) = (Arc::clone(&lock), Arc::clone(&ready));
    let t = std::thread::spawn(move || {
        let _g = other.lock();
        go.wait();
        std::thread::sleep(Duration::from_millis(20));
    });
    ready.wait();
    drop(lock.lock());
    let _ = t.join();
}

#[test]
fn frame_budget_and_no_steady_state_allocation() {
    let model = Arc::new(DemoModel::new(100_000_000, 30));
    let svc = ViewportService::new(model, Arc::new(NoopNotifier));
    let m = GridMetrics {
        row_h: 20.0,
        header_h: 20.0,
        gutter_w: 80.0,
        default_col_w: 40.0,
        ..GridMetrics::default()
    };
    // 50 rows x 30 cols visible.
    let mut v = Viewport {
        first_row: 40_000_000,
        size_px: (80.0 + 30.0 * 40.0, 20.0 + 50.0 * 20.0),
        ..Viewport::default()
    };
    let shape = svc.model().shape();
    assert_eq!(
        v.visible_rows(&m, shape).end - v.visible_rows(&m, shape).start,
        50
    );
    assert_eq!(v.visible_cols(&m, shape), 0..30);
    // Warm up (first fetch, thread start, lazy statics). parking_lot allocates its per-thread
    // parking data the first time a thread blocks on a contended lock; force that once here so
    // a chance contention with the worker during the measured loop is not counted as a
    // steady-state allocation.
    warm_up_parking();
    for _ in 0..50 {
        frame(&svc, &mut v, &m, 7.0);
    }
    let g = svc.request(v.visible_rows(&m, shape), v.visible_cols(&m, shape));
    assert!(svc.wait_for(g, Duration::from_secs(10)));

    let mut times = Vec::with_capacity(3000);
    let mut sink = 0usize;
    let before = allocs();
    for i in 0..3000 {
        let t = Instant::now();
        // Scroll mostly down with occasional reversals, like a user on a trackpad.
        let dy = if i % 200 < 150 { 13.5 } else { -9.25 };
        sink += frame(&svc, &mut v, &m, dy);
        times.push(t.elapsed());
    }
    let allocated = allocs() - before;
    assert!(sink > 0);
    assert_eq!(
        allocated, 0,
        "UI-side frame loop allocated {allocated} times"
    );
    times.sort();
    let p99 = times[times.len() * 99 / 100];
    // Budget is 4 ms in release; debug builds on shared CI runners get a generous multiple.
    let budget = if cfg!(debug_assertions) {
        Duration::from_millis(40)
    } else {
        Duration::from_millis(4)
    };
    assert!(p99 < budget, "p99 frame {p99:?} exceeds {budget:?}");
}
