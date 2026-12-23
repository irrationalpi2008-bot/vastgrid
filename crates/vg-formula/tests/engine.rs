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
fn isformula_and_formulatext_see_engine_formulas() {
    let p = Prov::default();
    p.set("A1", n(2.0));
    let mut e = eng();
    e.set_formula(S, at("B1"), "A1*10").unwrap();
    e.set_formula(S, at("C1"), "ISFORMULA(B1)").unwrap();
    e.set_formula(S, at("C2"), "ISFORMULA(A1)").unwrap();
    e.set_formula(S, at("C3"), "FORMULATEXT(B1)").unwrap();
    e.set_formula(S, at("C4"), "FORMULATEXT(A1)").unwrap();
    assert_eq!(e.ensure(&p, S, at("C1")), Value::Bool(true));
    assert_eq!(e.ensure(&p, S, at("C2")), Value::Bool(false));
    assert_eq!(e.ensure(&p, S, at("C3")), Value::Text("=A1*10".into()));
    // The text is the normalised print of the formula, not what was typed.
    e.set_formula(S, at("D1"), "sum( a1:a3 )+b1").unwrap();
    e.set_formula(S, at("D2"), "FORMULATEXT(D1)").unwrap();
    assert_eq!(
        e.ensure(&p, S, at("D2")),
        Value::Text("=SUM(A1:A3)+B1".into())
    );
    // Display form: spill references, the implicit-intersection operator and General numbers.
    e.set_dynamic_arrays(true);
    e.set_formula(S, at("H1"), "SEQUENCE(2)").unwrap();
    e.set_formula(S, at("H2"), "SUM(H1#)").unwrap();
    e.set_formula(S, at("H3"), "FORMULATEXT(H2)").unwrap();
    e.set_formula(S, at("I1"), "@A1:A3+1E+20+0.1+1.5E-7")
        .unwrap();
    e.set_formula(S, at("I2"), "FORMULATEXT(I1)").unwrap();
    assert_eq!(e.ensure(&p, S, at("H3")), Value::Text("=SUM(H1#)".into()));
    assert_eq!(
        e.ensure(&p, S, at("I2")),
        Value::Text("=@A1:A3+1E+20+0.1+1.5E-07".into())
    );
    // The stored (file) spelling is unchanged.
    assert_eq!(e.formula_text(S, at("H2")).as_deref(), Some("SUM(H1#)"));
    // Unverified: cells inside a spill range other than the anchor hold no formula of their own.
    e.set_dynamic_arrays(true);
    e.set_formula(S, at("F1"), "SEQUENCE(3)").unwrap();
    e.set_formula(S, at("G1"), "ISFORMULA(F2)").unwrap();
    e.set_formula(S, at("G2"), "FORMULATEXT(F2)").unwrap();
    assert_eq!(e.ensure(&p, S, at("G1")), Value::Bool(false));
    assert_eq!(
        e.ensure(&p, S, at("G2")),
        Value::Error(vg_core::ErrorKind::NA)
    );
    assert_eq!(
        e.ensure(&p, S, at("C4")),
        Value::Error(vg_core::ErrorKind::NA)
    );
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

fn iter_eng() -> Engine {
    Engine::new(
        Arc::new(vg_fn::default_registry()),
        CalcOptions {
            iterate: true,
            max_iter: 100,
            max_delta: 1e-9,
            ..CalcOptions::default()
        },
    )
}

fn assert_near(v: Option<Value>, want: f64) {
    match v {
        Some(Value::Number(x)) => assert!((x - want).abs() < 1e-6, "{x} != {want}"),
        v => panic!("{v:?} != {want}"),
    }
}

#[test]
fn address_only_references_are_not_cycles() {
    // ROW(B1) only looks at B1's address: no circular reference.
    for root in ["A1", "B1"] {
        let p = Prov::default();
        let mut e = eng();
        e.set_formula(S, at("A1"), "ROW(B1)*2").unwrap();
        e.set_formula(S, at("B1"), "A1+1").unwrap();
        e.ensure(&p, S, at(root));
        e.recalc(&p, Duration::from_secs(5), &Cancel::new());
        assert_eq!(e.value(S, at("A1")), Some(n(2.0)));
        assert_eq!(e.value(S, at("B1")), Some(n(3.0)));
        assert!(e.circular_cells().is_empty(), "{:?}", e.circular_cells());
    }
    // OFFSET(B1,1,0) reads B2, not B1.
    for root in ["A1", "B1"] {
        let p = Prov::default();
        p.set("B2", n(7.0));
        let mut e = eng();
        e.set_formula(S, at("A1"), "OFFSET(B1,1,0)").unwrap();
        e.set_formula(S, at("B1"), "A1+1").unwrap();
        e.ensure(&p, S, at(root));
        e.recalc(&p, Duration::from_secs(5), &Cancel::new());
        assert_eq!(e.value(S, at("A1")), Some(n(7.0)));
        assert_eq!(e.value(S, at("B1")), Some(n(8.0)));
        assert!(e.circular_cells().is_empty(), "{:?}", e.circular_cells());
    }
    // A real cycle through a value read is still reported.
    let p = Prov::default();
    let mut e = eng();
    e.set_formula(S, at("A1"), "ROW(B1)+B1").unwrap();
    e.set_formula(S, at("B1"), "A1+1").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.circular_cells(), vec![(S, at("A1")), (S, at("B1"))]);
}

#[test]
fn iterate_updates_dependents_of_a_cycle() {
    for via_ensure in [true, false] {
        let p = Prov::default();
        let mut e = iter_eng();
        e.set_formula(S, at("A1"), "1+B1/2").unwrap();
        e.set_formula(S, at("B1"), "A1").unwrap();
        e.set_formula(S, at("C1"), "A1*10").unwrap();
        if via_ensure {
            match e.ensure(&p, S, at("C1")) {
                Value::Number(x) => assert!((x - 20.0).abs() < 1e-6, "{x}"),
                v => panic!("{v:?}"),
            }
        }
        assert_eq!(
            e.recalc(&p, Duration::from_secs(5), &Cancel::new()),
            RecalcStatus::Done
        );
        assert_near(e.value(S, at("A1")), 2.0);
        assert_near(e.value(S, at("B1")), 2.0);
        assert_near(e.value(S, at("C1")), 20.0);
        let circ = e.circular_cells();
        assert!(circ.contains(&(S, at("A1"))) && circ.contains(&(S, at("B1"))));
        assert!(!circ.contains(&(S, at("C1"))));
    }
    // Deadline in the middle of a slice: the cycle still converges and dependents follow.
    let p = Prov::default();
    let mut e = iter_eng();
    for r in 2..=200u64 {
        e.set_formula(S, CellRef { row: r - 1, col: 2 }, &format!("C{}+A1", r - 1))
            .unwrap();
    }
    e.set_formula(S, at("A1"), "1+B1/2").unwrap();
    e.set_formula(S, at("B1"), "A1").unwrap();
    e.set_formula(S, at("C1"), "A1*10").unwrap();
    let mut rounds = 0;
    while e.recalc(&p, Duration::from_nanos(1), &Cancel::new()) != RecalcStatus::Done {
        rounds += 1;
        assert!(rounds < 1_000_000);
    }
    assert_near(e.value(S, at("C1")), 20.0);
    assert_near(e.value(S, at("C200")), 20.0 + 199.0 * 2.0);
}

/// Column A = row index; B1 = A1, B2:B{rows} = running total B(n-1) + A(n).
fn running_total(rows: u64, cap: Option<usize>, probe: u64) {
    let p = Prov {
        virtual_rows: rows,
        ..Default::default()
    };
    let mut e = eng();
    if let Some(cap) = cap {
        e.set_block_cache_cap(cap);
    }
    e.set_formula(S, at("B1"), "A1").unwrap();
    e.set_formula_block(
        S,
        CellRange {
            r0: 1,
            c0: 1,
            r1: rows - 1,
            c1: 1,
        },
        "B1+A2",
    )
    .unwrap();
    let want = |r: u64| (r * (r + 1) / 2) as f64;
    let t = std::time::Instant::now();
    assert_eq!(
        e.ensure(&p, S, CellRef { row: probe, col: 1 }),
        n(want(probe))
    );
    assert_eq!(
        e.ensure(
            &p,
            S,
            CellRef {
                row: probe + 1,
                col: 1
            }
        ),
        n(want(probe + 1))
    );
    assert!(t.elapsed() < Duration::from_secs(120), "{:?}", t.elapsed());
}

#[test]
fn block_beyond_cache_cap_terminates() {
    running_total(5000, Some(1000), 4000);
    running_total(5000, Some(0), 2500);
}

#[cfg(not(debug_assertions))]
#[test]
fn block_beyond_default_cache_cap_terminates() {
    running_total(2_000_000, None, 1_048_999);
}

#[test]
fn reevaluation_does_not_grow_the_range_index() {
    let p = Prov::default();
    for r in 1..=10 {
        p.set(&format!("A{r}"), n(1.0));
    }
    let mut e = eng();
    e.set_formula(S, at("B1"), "SUM(A1:A10)").unwrap();
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    for i in 0..5000 {
        p.set("A1", n(i as f64));
        e.mark_changed(S, at("A1"));
        e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    }
    assert_eq!(e.value(S, at("B1")), Some(n(4999.0 + 9.0)));
    assert_eq!(e.range_index_entries(S), 1);
    // Dependencies that move (OFFSET) leave tombstones, which compaction bounds.
    e.set_formula(S, at("C1"), "SUM(OFFSET(A1,0,0,D1,1))")
        .unwrap();
    for i in 0..5000u64 {
        p.set("D1", n((i % 7 + 2) as f64));
        e.mark_changed(S, at("D1"));
        e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    }
    assert!(
        e.range_index_entries(S) < 3000,
        "{}",
        e.range_index_entries(S)
    );
    p.set("A2", n(100.0));
    e.mark_changed(S, at("A2"));
    e.recalc(&p, Duration::from_secs(5), &Cancel::new());
    assert_eq!(e.value(S, at("B1")), Some(n(4999.0 + 108.0)));
}

/// Column A only, O(1) `used_range` (the BTreeMap mock's is O(n)).
struct ColA(RwLock<Vec<f64>>);

impl CellProvider for ColA {
    fn value(&self, _s: SheetId, at: CellRef) -> Value {
        match (at.col, self.0.read().unwrap().get(at.row as usize)) {
            (0, Some(v)) => n(*v),
            _ => Value::Empty,
        }
    }
    fn scan(
        &self,
        _s: SheetId,
        r: CellRange,
        _c: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> vg_core::Result<()> {
        if r.c0 > 0 {
            return Ok(());
        }
        let v = self.0.read().unwrap();
        let end = (r.r1.saturating_add(1)).min(v.len() as u64);
        for row in r.r0..end {
            if !f(CellRef { row, col: 0 }, &n(v[row as usize])) {
                break;
            }
        }
        Ok(())
    }
    fn used_range(&self, _s: SheetId) -> CellRange {
        CellRange {
            r0: 0,
            c0: 0,
            r1: (self.0.read().unwrap().len() as u64).saturating_sub(1),
            c1: 0,
        }
    }
    fn sheet_id(&self, _n: &str) -> Option<SheetId> {
        None
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

#[test]
fn hundred_thousand_range_formulas_dirty_only_their_dependents() {
    const N: u64 = 100_000;
    let p = ColA(RwLock::new(vec![1.0; N as usize + 1]));
    let mut e = eng();
    for i in 1..=N {
        e.set_formula(
            S,
            CellRef { row: i - 1, col: 2 },
            &format!("SUM(A{i}:A{})", i + 1),
        )
        .unwrap();
    }
    assert_eq!(
        e.recalc(&p, Duration::from_secs(600), &Cancel::new()),
        RecalcStatus::Done
    );
    e.drain_changed();
    for (row, cells) in [(0u64, vec![0u64]), (500, vec![499, 500]), (N, vec![N - 1])] {
        p.0.write().unwrap()[row as usize] = 10.0;
        e.mark_changed(S, CellRef { row, col: 0 });
        let t = std::time::Instant::now();
        assert_eq!(
            e.recalc(&p, Duration::from_secs(60), &Cancel::new()),
            RecalcStatus::Done
        );
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let ch: Vec<u64> = e.drain_changed().iter().map(|(_, r)| r.r0).collect();
        assert_eq!(ch, cells);
        for r in &cells {
            assert_eq!(e.value(S, CellRef { row: *r, col: 2 }), Some(n(11.0)));
        }
        p.0.write().unwrap()[row as usize] = 1.0;
        e.mark_changed(S, CellRef { row, col: 0 });
        e.recalc(&p, Duration::from_secs(60), &Cancel::new());
        e.drain_changed();
    }
    assert_eq!(e.value(S, CellRef { row: 777, col: 2 }), Some(n(2.0)));
    assert_eq!(e.range_index_entries(S), N as usize);
}

#[test]
fn scans_over_large_blocks() {
    const R: u64 = 300_000;
    let p = Prov {
        virtual_rows: R,
        ..Default::default()
    };
    let mut e = eng();
    // Independent cells (parallel chunks): A*2 and A*$D$1 with D1 a formula cell.
    e.set_formula_block(
        S,
        CellRange {
            r0: 0,
            c0: 1,
            r1: R - 1,
            c1: 1,
        },
        "A1*2",
    )
    .unwrap();
    e.set_formula(S, at("D1"), "1+2").unwrap();
    e.set_formula_block(
        S,
        CellRange {
            r0: 0,
            c0: 4,
            r1: R - 1,
            c1: 4,
        },
        "A1*$D$1",
    )
    .unwrap();
    e.set_formula(S, at("F1"), &format!("SUM(B1:B{R})"))
        .unwrap();
    e.set_formula(S, at("F2"), &format!("SUM(E1:E{R})"))
        .unwrap();
    let s = (R * (R - 1) / 2) as f64;
    assert_eq!(e.ensure(&p, S, at("F1")), n(2.0 * s));
    assert_eq!(e.ensure(&p, S, at("F2")), n(3.0 * s));
    e.set_formula(S, at("D1"), "4").unwrap();
    e.recalc(&p, Duration::from_secs(60), &Cancel::new());
    assert_eq!(e.value(S, at("F2")), Some(n(4.0 * s)));
    // A block referencing its own cells (running total) stays sequential and exact.
    e.set_formula(S, at("G1"), "A1").unwrap();
    e.set_formula_block(
        S,
        CellRange {
            r0: 1,
            c0: 6,
            r1: 99_999,
            c1: 6,
        },
        "G1+A2",
    )
    .unwrap();
    e.set_formula(S, at("H1"), "SUM(G1:G100000)").unwrap();
    let want: f64 = (0..100_000u64).map(|r| (r * (r + 1) / 2) as f64).sum();
    assert_eq!(e.ensure(&p, S, at("H1")), n(want));
}

#[test]
fn nested_subtotals_are_skipped_through_the_engine() {
    // Excel: SUBTOTAL/AGGREGATE ignore cells that themselves hold SUBTOTAL/AGGREGATE.
    let p = Prov::default();
    p.set("A1", n(10.0));
    p.set("A3", n(5.0));
    let mut e = eng();
    e.set_formula(S, at("A2"), "SUBTOTAL(9,A1)").unwrap();
    e.set_formula(S, at("A4"), "SUBTOTAL(9,A1:A3)").unwrap();
    e.set_formula(S, at("A5"), "AGGREGATE(9,0,A1:A4)").unwrap();
    e.set_formula(S, at("A6"), "SUM(A1:A4)").unwrap();
    assert_eq!(e.ensure(&p, S, at("A4")), n(15.0));
    assert_eq!(e.ensure(&p, S, at("A5")), n(15.0));
    assert_eq!(e.ensure(&p, S, at("A6")), n(40.0));
}
