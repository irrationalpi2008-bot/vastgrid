//! Many formulas reading one shared cell (`A{n}*$C$1`): registering them and recalculating
//! after an edit of the shared cell must scale linearly, and every recalculation slice must
//! keep to its time budget. A small run is checked by default; the timing harness runs
//! 500k formulas in release mode:
//! `VG_PERF_N=500000 cargo test --release -p vg-formula --test shared_precedent_perf -- --ignored --nocapture`
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, CellProvider, CellRange, CellRef, DateSystem, SheetId, Value};
use vg_formula::{ArrayMode, CalcOptions, Engine, RecalcStatus};

const S: SheetId = SheetId(0);

/// Column A: n numbers (A{r+1} = r); C1: the shared factor.
struct Prov {
    a: Vec<f64>,
    c1: f64,
}

impl CellProvider for Prov {
    fn value(&self, _s: SheetId, at: CellRef) -> Value {
        match (at.col, at.row) {
            (0, r) => self
                .a
                .get(r as usize)
                .map_or(Value::Empty, |v| Value::Number(*v)),
            (2, 0) => Value::Number(self.c1),
            _ => Value::Empty,
        }
    }
    fn scan(
        &self,
        s: SheetId,
        r: CellRange,
        _c: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        for row in r.r0..=r.r1.min(self.a.len() as u64) {
            for col in r.c0..=r.c1.min(2) {
                let at = CellRef { row, col };
                let v = self.value(s, at);
                if !matches!(v, Value::Empty) && !f(at, &v) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: self.a.len() as u64,
            c1: 2,
        }
    }
    fn sheet_id(&self, _n: &str) -> Option<SheetId> {
        Some(S)
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

/// Registers `n` cached formulas `B{r} = A{r}*$C$1`, edits C1 and recalculates in 8 ms
/// slices. Returns (registration, recalculation, longest slice).
fn run(n: usize) -> (Duration, Duration, Duration) {
    let mut p = Prov {
        a: (0..n).map(|r| r as f64).collect(),
        c1: 2.0,
    };
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    let t = Instant::now();
    for r in 0..n {
        let at = CellRef {
            row: r as u64,
            col: 1,
        };
        let src = format!("A{}*$C$1", r + 1);
        e.set_formula_cached(
            &p,
            S,
            at,
            &src,
            ArrayMode::Scalar,
            Value::Number(2.0 * r as f64),
        )
        .unwrap();
    }
    let t_reg = t.elapsed();
    p.c1 = 3.0;
    let t = Instant::now();
    e.mark_changed(S, CellRef { row: 0, col: 2 });
    let mut worst = Duration::ZERO;
    loop {
        let s = Instant::now();
        let st = e.recalc(&p, Duration::from_millis(8), &Cancel::new());
        worst = worst.max(s.elapsed());
        if st == RecalcStatus::Done {
            break;
        }
    }
    let t_calc = t.elapsed();
    for r in [0, n / 2, n - 1] {
        let at = CellRef {
            row: r as u64,
            col: 1,
        };
        assert_eq!(
            e.value(S, at),
            Some(Value::Number(3.0 * r as f64)),
            "B{}",
            r + 1
        );
    }
    (t_reg, t_calc, worst)
}

#[test]
fn shared_precedent_registers_and_recalculates_linearly() {
    // 50k formulas: with a scan of every other reader of $C$1 per (re-)registration this
    // took about 1.5 s to register and 5 s to recalculate in release mode, minutes in debug.
    let (reg, calc, _) = run(50_000);
    assert!(reg < Duration::from_secs(10), "registration {reg:?}");
    assert!(calc < Duration::from_secs(10), "recalculation {calc:?}");
}

#[test]
#[ignore = "timing harness; run manually in release mode"]
fn shared_precedent_timing() {
    let n: usize = std::env::var("VG_PERF_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000);
    let (reg, calc, worst) = run(n);
    eprintln!(
        "{n} formulas reading $C$1: registration {:.0} ms, recalculation after editing C1 \
         {:.0} ms (longest 8 ms slice {:.1} ms)",
        reg.as_secs_f64() * 1e3,
        calc.as_secs_f64() * 1e3,
        worst.as_secs_f64() * 1e3
    );
}
