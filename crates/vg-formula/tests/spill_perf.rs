//! Thousands of independent spilling formulas (`=SEQUENCE(1,3)` down a column): looking up
//! which spill covers a cell, and recalculating after edits, must not scan every spill.
//! A small run is checked by default; the timing harness runs more in release mode:
//! `VG_PERF_N=20000 cargo test --release -p vg-formula --test spill_perf -- --ignored --nocapture`
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, SheetId, Value};
use vg_formula::{CalcOptions, Engine, RecalcStatus};

const S: SheetId = SheetId(0);

struct Empty;

impl CellProvider for Empty {
    fn value(&self, _s: SheetId, _at: CellRef) -> Value {
        Value::Empty
    }
    fn scan(
        &self,
        _s: SheetId,
        _r: CellRange,
        _c: &Cancel,
        _f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: 0,
            c1: 0,
        }
    }
    fn sheet_id(&self, _n: &str) -> Option<SheetId> {
        Some(S)
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

fn at(row: u64, col: u32) -> CellRef {
    CellRef { row, col }
}

fn settle(e: &mut Engine, p: &Empty) {
    assert_eq!(
        e.recalc(p, Duration::from_secs(600), &Cancel::new()),
        RecalcStatus::Done
    );
}

/// Returns (build + recalc, read every cell, edit one anchor and recalc).
fn run(n: u64) -> (Duration, Duration, Duration) {
    let p = Empty;
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    e.set_dynamic_arrays(true);
    let t = Instant::now();
    for r in 0..n {
        e.set_formula(S, at(r, 0), "SEQUENCE(1,3)").unwrap();
    }
    settle(&mut e, &p);
    let t_build = t.elapsed();
    let t = Instant::now();
    for r in 0..n {
        for c in 0..4 {
            let v = e.value(S, at(r, c));
            let want = if c < 3 {
                Value::Number(c as f64 + 1.0)
            } else {
                Value::Empty
            };
            assert_eq!(v.unwrap_or_default(), want, "row {r} col {c}");
        }
    }
    let t_read = t.elapsed();
    let t = Instant::now();
    // Blocking and unblocking one spill wakes only the anchors it touches.
    e.set_formula(S, at(n / 2, 1), "5").unwrap();
    settle(&mut e, &p);
    assert_eq!(
        e.value(S, at(n / 2, 0)),
        Some(Value::Error(ErrorKind::Spill))
    );
    e.clear(
        S,
        CellRange {
            r0: n / 2,
            c0: 1,
            r1: n / 2,
            c1: 1,
        },
    );
    settle(&mut e, &p);
    assert_eq!(e.value(S, at(n / 2, 2)), Some(Value::Number(3.0)));
    (t_build, t_read, t.elapsed())
}

#[test]
fn many_spills_scale() {
    let (build, read, edit) = run(5_000);
    assert!(build < Duration::from_secs(20), "build {build:?}");
    assert!(read < Duration::from_secs(20), "read {read:?}");
    assert!(edit < Duration::from_secs(20), "edit {edit:?}");
}

#[test]
#[ignore = "timing harness; run manually in release mode"]
fn many_spills_timing() {
    let n: u64 = std::env::var("VG_PERF_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let (build, read, edit) = run(n);
    eprintln!(
        "{n} spills: build+recalc {:.0} ms, read {} cells {:.0} ms, block/unblock edit {:.0} ms",
        build.as_secs_f64() * 1e3,
        n * 4,
        read.as_secs_f64() * 1e3,
        edit.as_secs_f64() * 1e3
    );
}
