//! Memory of the pivot aggregation: bounded by what is shown, not by the source's rows. Alone in
//! its test binary, since it counts every allocation.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use vg_core::{Cancel, CellRange, JobCtl, PivotAgg, PivotRows, PivotSpec, PivotValue, Raw, Result};
use vg_query::compute_pivot;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; only sizes are counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let now = NOW.fetch_add(l.size(), Ordering::Relaxed) + l.size();
        PEAK.fetch_max(now, Ordering::Relaxed);
        // SAFETY: the caller's contract is the system allocator's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        NOW.fetch_sub(l.size(), Ordering::Relaxed);
        // SAFETY: as above.
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const ROWS: u64 = 1_000_000;

/// Column 0: one of 5 numbers; column 1: a different number on every row.
struct Gen;

impl PivotRows for Gen {
    fn read_rows(
        &self,
        _sheet: &str,
        range: CellRange,
        _cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()> {
        for r in range.r0..=range.r1 {
            if r == 0 {
                f(0, &[Raw::Text("k".into()), Raw::Text("x".into())]);
            } else {
                f(r, &[Raw::Number((r % 5) as f64), Raw::Number(r as f64)]);
            }
        }
        Ok(())
    }
}

#[test]
fn a_grouping_that_is_not_shown_takes_no_memory_per_row() {
    let mut spec = PivotSpec {
        rows: vec![0],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        ..Default::default()
    };
    spec.group_numbers(1, 100_000.0, None, None, 2);
    let range = CellRange {
        r0: 0,
        c0: 0,
        r1: ROWS,
        c1: 1,
    };
    let before = NOW.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let o = compute_pivot(&Gen, "s", range, &spec, &JobCtl::default()).unwrap();
    let peak = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(o.layout.row_lines.len(), 6);
    // Its groups are still known, for the file.
    assert_eq!(o.layout.items_of(1).unwrap().items.len(), 12);
    assert!(peak < 1 << 20, "{peak} bytes for {ROWS} rows");
}
