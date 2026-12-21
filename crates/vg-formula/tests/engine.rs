//! Recalc engine tests: long chains, diamonds, volatile, circular, iteration, range invalidation,
//! formula blocks over 100M virtual rows, budgets, manual mode.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, SheetId, Value,
};
use vg_formula::{CalcOptions, Engine, RecalcStatus};

/// Mutable sparse provider; optionally a procedural column A (A[r] = r) over `virtual_rows`.
#[derive(Default)]
struct Prov {
    cells: RwLock<BTreeMap<(u32, u64, u32), Value>>,
    virtual_rows: u64,
}

impl Prov {
    fn set(&self, a1: &str, v: Value) {
        let p = parse_a1(a1).unwrap();
        self.cells.write().unwrap().insert((0, p.row, p.col), v);
    }
}

impl CellProvider for Prov {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        if self.virtual_rows > 0 && sheet.0 == 0 && at.col == 0 && at.row < self.virtual_rows {
            return Value::Number(at.row as f64);
        }
        self.cells
            .read()
            .unwrap()
            .get(&(sheet.0, at.row, at.col))
            .cloned()
            .unwrap_or_default()
    }
    fn scan(
        &self,
        sheet: SheetId,
        range: CellRange,
        _c: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        let cells = self.cells.read().unwrap();
        for (&(s, row, col), v) in cells.range((sheet.0, range.r0, 0)..) {
            if s != sheet.0 || row > range.r1 {
                break;
            }
            if col >= range.c0
                && col <= range.c1
                && !matches!(v, Value::Empty)
                && !f(CellRef { row, col }, v)
            {
                break;
            }
        }
        Ok(())
    }
    fn used_range(&self, _sheet: SheetId) -> CellRange {
        let cells = self.cells.read().unwrap();
        let r1 = cells
            .keys()
            .map(|k| k.1)
            .max()
            .unwrap_or(0)
            .max(self.virtual_rows.saturating_sub(1));
        let c1 = cells.keys().map(|k| k.2).max().unwrap_or(0);
        CellRange {
            r0: 0,
            c0: 0,
            r1,
            c1,
        }
    }
    fn sheet_id(&self, name: &str) -> Option<SheetId> {
        match name.to_ascii_lowercase().as_str() {
            "sheet1" => Some(SheetId(0)),
            "sheet2" => Some(SheetId(1)),
            _ => None,
        }
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

const S: SheetId = SheetId(0);
fn at(a1: &str) -> CellRef {
    parse_a1(a1).unwrap()
}
fn eng() -> Engine {
    Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default())
}
fn n(x: f64) -> Value {
    Value::Number(x)
}

#[test]
fn simple_and_mark_changed() {
    let p = Prov::default();
    p.set("A1", n(2.0));
    let mut e = eng();
    e.set_formula(S, at("B1"), "A1*10").unwrap();
    e.set_formula(S, at("C1"), "B1+1").unwrap();
    assert_eq!(e.value(S, at("C1")), None);
    assert_eq!(e.ensure(&p, S, at("C1")), n(21.0));
    assert_eq!(e.value(S, at("B1")), Some(n(20.0)));
    p.set("A1", n(3.0));
    e.mark_changed(S, at("A1"));
    assert_eq!(
        e.recalc(&p, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
    assert_eq!(e.value(S, at("C1")), Some(n(31.0)));
    let ch = e.drain_changed();
    assert!(ch.iter().any(|(_, r)| r.contains(at("C1"))));
    assert!(e.drain_changed().is_empty());
    assert_eq!(e.formula_text(S, at("C1")).as_deref(), Some("B1+1"));
    assert_eq!(
        e.ensure(&p, S, at("A1")),
        n(3.0),
        "plain cells come from the provider"
    );
}

#[test]
fn chain_of_one_million_cells() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    let mut e = eng();
    const N: u64 = 1_000_000;
    for r in 1..N {
        e.set_formula(S, CellRef { row: r, col: 0 }, &format!("A{}+1", r))
            .unwrap();
    }
    // Run on a small stack to prove there is no recursion between cells.
    let v = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let v = e.ensure(&p, S, CellRef { row: N - 1, col: 0 });
            p.set("A1", n(10.0));
            e.mark_changed(S, at("A1"));
            let st = e.recalc(&p, Duration::from_secs(600), &Cancel::new());
            (v, st, e.value(S, CellRef { row: N - 1, col: 0 }))
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(v.0, n(N as f64));
    assert_eq!(v.1, RecalcStatus::Done);
    assert_eq!(v.2, Some(n(N as f64 + 9.0)));
}

#[test]
fn diamond_dependencies() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    let mut e = eng();
    e.set_formula(S, at("B1"), "A1+1").unwrap();
    e.set_formula(S, at("B2"), "A1*2").unwrap();
    e.set_formula(S, at("C1"), "B1+B2").unwrap();
    e.set_formula(S, at("D1"), "C1+B1").unwrap();
    assert_eq!(e.ensure(&p, S, at("D1")), n(6.0));
    p.set("A1", n(5.0));
    e.mark_changed(S, at("A1"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("D1")), Some(n(22.0)));
}

#[test]
fn range_invalidation_and_whole_columns() {
    let p = Prov::default();
    for r in 1..=100 {
        p.set(&format!("A{r}"), n(r as f64));
    }
    let mut e = eng();
    e.set_formula(S, at("C1"), "SUM(A:A)").unwrap();
    e.set_formula(S, at("C2"), "SUM(A10:A20)").unwrap();
    e.set_formula(S, at("C3"), "C1-C2").unwrap();
    assert_eq!(e.ensure(&p, S, at("C3")), n(5050.0 - 165.0));
    // Edit outside A10:A20 but inside A:A.
    p.set("A5", n(1005.0));
    e.mark_changed(S, at("A5"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(n(6050.0)));
    assert_eq!(e.value(S, at("C2")), Some(n(165.0)));
    assert_eq!(e.value(S, at("C3")), Some(n(6050.0 - 165.0)));
    // Edit far below the used range still dirties A:A.
    p.set("A2000000", n(1.0));
    e.mark_changed(S, at("A2000000"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(n(6051.0)));
    // Formula cells inside the summed range are included.
    e.set_formula(S, at("A101"), "1000").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(n(7051.0)));
}

#[test]
fn volatile_reevaluates_every_recalc() {
    let p = Prov::default();
    let mut e = eng();
    e.set_formula(S, at("A1"), "RAND()").unwrap();
    e.set_formula(S, at("A2"), "A1*0+1").unwrap();
    e.set_formula(S, at("A3"), "NOW()").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    let a = e.value(S, at("A1")).unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    let b = e.value(S, at("A1")).unwrap();
    assert_ne!(a, b, "RAND recomputed");
    assert!(matches!(e.value(S, at("A3")), Some(Value::Number(x)) if x > 45000.0));
    assert_eq!(e.value(S, at("A2")), Some(n(1.0)));
}

#[test]
fn offset_and_indirect_dependencies_found_at_eval_time() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("B1", n(1.0));
    p.set("B2", n(7.0));
    let mut e = eng();
    e.set_formula(S, at("C1"), "INDIRECT(\"B\"&(A1+1))")
        .unwrap();
    e.set_formula(S, at("C2"), "SUM(OFFSET(B1,0,0,A1+1,1))")
        .unwrap();
    assert_eq!(e.ensure(&p, S, at("C1")), n(7.0));
    assert_eq!(e.ensure(&p, S, at("C2")), n(8.0));
    p.set("B2", n(9.0));
    e.mark_changed(S, at("B2"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(n(9.0)));
    assert_eq!(e.value(S, at("C2")), Some(n(10.0)));
}

#[test]
fn if_branch_dependencies() {
    let p = Prov::default();
    p.set("A1", Value::Bool(true));
    let mut e = eng();
    e.set_formula(S, at("B1"), "10").unwrap();
    e.set_formula(S, at("B2"), "1/0").unwrap();
    e.set_formula(S, at("C1"), "IF(A1,B1,B2)").unwrap();
    assert_eq!(e.ensure(&p, S, at("C1")), n(10.0));
    assert_eq!(e.value(S, at("B2")), None, "untaken branch never evaluated");
    p.set("A1", Value::Bool(false));
    e.mark_changed(S, at("A1"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(Value::Error(ErrorKind::Div0)));
}

#[test]
fn circular_reference_gives_zero_and_flag() {
    let p = Prov::default();
    let mut e = eng();
    e.set_formula(S, at("A1"), "B1+1").unwrap();
    e.set_formula(S, at("B1"), "A1+1").unwrap();
    e.set_formula(S, at("C1"), "A1+100").unwrap();
    e.set_formula(S, at("D1"), "D1").unwrap();
    assert_eq!(e.ensure(&p, S, at("C1")), n(100.0));
    assert_eq!(e.ensure(&p, S, at("D1")), n(0.0));
    let circ = e.circular_cells();
    assert!(circ.contains(&(S, at("A1"))));
    assert!(circ.contains(&(S, at("B1"))));
    assert!(circ.contains(&(S, at("D1"))));
    assert!(!circ.contains(&(S, at("C1"))));
    // Breaking the cycle clears the flag.
    e.set_formula(S, at("B1"), "5").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("C1")), Some(n(106.0)));
    assert!(!e.circular_cells().contains(&(S, at("A1"))));
}

#[test]
fn iterative_calculation_converges() {
    let p = Prov::default();
    let mut e = Engine::new(
        Arc::new(vg_fn::default_registry()),
        CalcOptions {
            iterate: true,
            max_iter: 100,
            max_delta: 1e-9,
            ..CalcOptions::default()
        },
    );
    // x = 1 + x/2 converges to 2.
    e.set_formula(S, at("A1"), "1+B1/2").unwrap();
    e.set_formula(S, at("B1"), "A1").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    match e.value(S, at("A1")) {
        Some(Value::Number(x)) => assert!((x - 2.0).abs() < 1e-6, "{x}"),
        v => panic!("{v:?}"),
    }
}

#[test]
fn block_over_100m_virtual_rows_is_lazy() {
    let p = Prov {
        virtual_rows: 100_000_000,
        ..Default::default()
    };
    p.set("D1", n(3.0));
    let mut e = eng();
    let block = CellRange {
        r0: 0,
        c0: 1,
        r1: 99_999_999,
        c1: 1,
    };
    e.set_formula_block(S, block, "A1*$D$1").unwrap();
    assert_eq!(
        e.ensure(
            &p,
            S,
            CellRef {
                row: 99_999_999,
                col: 1
            }
        ),
        n(299_999_997.0)
    );
    assert_eq!(e.ensure(&p, S, CellRef { row: 5, col: 1 }), n(15.0));
    assert_eq!(
        e.value(S, CellRef { row: 7, col: 1 }),
        None,
        "not materialised"
    );
    assert_eq!(
        e.formula_text(S, CellRef { row: 41, col: 1 }).as_deref(),
        Some("A42*$D$1")
    );
    // A formula reading a block cell, and invalidation through the block's footprint.
    e.set_formula(S, at("E1"), "B11+1").unwrap();
    assert_eq!(e.ensure(&p, S, at("E1")), n(31.0));
    p.set("D1", n(4.0));
    e.mark_changed(S, at("D1"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("E1")), Some(n(41.0)));
    assert!(e.drain_changed().iter().any(|(_, r)| *r == block));
    // Clearing part of a block splits it.
    e.clear(
        S,
        CellRange {
            r0: 10,
            c0: 1,
            r1: 10,
            c1: 1,
        },
    );
    assert_eq!(e.formula_text(S, CellRef { row: 10, col: 1 }), None);
    assert_eq!(e.ensure(&p, S, CellRef { row: 11, col: 1 }), n(44.0));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("E1")), Some(n(1.0)), "B11 is now empty");
}

#[test]
fn running_total_block() {
    let p = Prov::default();
    for r in 1..=1000 {
        p.set(&format!("A{r}"), n(1.0));
    }
    let mut e = eng();
    e.set_formula(S, at("B1"), "A1").unwrap();
    e.set_formula_block(
        S,
        CellRange {
            r0: 1,
            c0: 1,
            r1: 999,
            c1: 1,
        },
        "B1+A2",
    )
    .unwrap();
    assert_eq!(e.ensure(&p, S, at("B1000")), n(1000.0));
    e.set_formula(S, at("C1"), "SUM(B1:B1000)").unwrap();
    assert_eq!(e.ensure(&p, S, at("C1")), n(500_500.0));
}

#[test]
fn recalc_budget_and_cancel() {
    let p = Prov::default();
    let mut e = eng();
    for r in 0..20_000u64 {
        e.set_formula(S, CellRef { row: r, col: 0 }, "SUM(1,2,3)")
            .unwrap();
    }
    let st = e.recalc(&p, Duration::from_nanos(1), &Cancel::new());
    assert!(matches!(st, RecalcStatus::Partial { remaining } if remaining > 0));
    let c = Cancel::new();
    c.cancel();
    assert_eq!(
        e.recalc(&p, Duration::from_secs(5), &c),
        RecalcStatus::Cancelled
    );
    let mut rounds = 0;
    while e.recalc(&p, Duration::from_millis(5), &Cancel::new()) != RecalcStatus::Done {
        rounds += 1;
        assert!(rounds < 100_000);
    }
    assert_eq!(
        e.value(
            S,
            CellRef {
                row: 19_999,
                col: 0
            }
        ),
        Some(n(6.0))
    );
}

#[test]
fn manual_mode_returns_cached_values() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    let mut e = Engine::new(
        Arc::new(vg_fn::default_registry()),
        CalcOptions {
            manual: true,
            ..CalcOptions::default()
        },
    );
    e.set_formula(S, at("B1"), "A1+1").unwrap();
    assert_eq!(
        e.ensure(&p, S, at("B1")),
        n(2.0),
        "first evaluation happens"
    );
    p.set("A1", n(5.0));
    e.mark_changed(S, at("A1"));
    assert_eq!(
        e.ensure(&p, S, at("B1")),
        n(2.0),
        "manual: stale until recalc"
    );
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.ensure(&p, S, at("B1")), n(6.0));
}

#[test]
fn clear_and_cross_sheet() {
    let p = Prov::default();
    p.cells.write().unwrap().insert((1, 0, 0), n(4.0));
    let mut e = eng();
    e.set_formula(S, at("A1"), "Sheet2!A1*2").unwrap();
    e.set_formula(S, at("A2"), "A1+1").unwrap();
    assert_eq!(e.ensure(&p, S, at("A2")), n(9.0));
    p.cells.write().unwrap().insert((1, 0, 0), n(5.0));
    e.mark_changed(SheetId(1), at("A1"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("A2")), Some(n(11.0)));
    e.clear(
        S,
        CellRange {
            r0: 0,
            c0: 0,
            r1: 0,
            c1: 0,
        },
    );
    assert_eq!(e.formula_text(S, at("A1")), None);
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("A2")), Some(n(1.0)));
    assert!(e.set_formula(S, at("A3"), "1+").is_err());
}
