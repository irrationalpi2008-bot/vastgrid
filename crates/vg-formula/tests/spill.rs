//! Dynamic arrays in the recalc engine: spilling, #SPILL! blocking and unblocking, readers of
//! spilled cells, `A1#` references, and legacy (non-spilling) formulas next to dynamic ones.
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
fn n(x: f64) -> Value {
    Value::Number(x)
}
fn dyn_eng() -> Engine {
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    e.set_dynamic_arrays(true);
    e
}
fn recalc(e: &mut Engine, p: &Prov) {
    assert_eq!(
        e.recalc(p, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
}
fn rng(a: &str, b: &str) -> CellRange {
    CellRange::new(at(a), at(b))
}

#[test]
fn array_constant_spills() {
    let p = Prov::default();
    let mut e = dyn_eng();
    e.set_formula(S, at("B2"), "{1,2;3,4}").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B2")), Some(n(1.0)));
    assert_eq!(e.value(S, at("C2")), Some(n(2.0)));
    assert_eq!(e.value(S, at("B3")), Some(n(3.0)));
    assert_eq!(e.value(S, at("C3")), Some(n(4.0)));
    assert_eq!(e.value(S, at("D2")), None);
    assert_eq!(e.spill_range(S, at("B2")), Some(rng("B2", "C3")));
    assert_eq!(e.spill_anchor(S, at("C3")), Some(at("B2")));
    assert_eq!(e.ensure(&p, S, at("C3")), n(4.0));
    assert!(e.drain_changed().iter().any(|(_, r)| r.contains(at("C3"))));
}

#[test]
fn legacy_formulas_do_not_spill() {
    let p = Prov::default();
    let mut e = Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default());
    e.set_formula(S, at("A1"), "{1,2;3,4}").unwrap();
    e.set_formula_dynamic(S, at("A5"), "{5;6}", true).unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(1.0)));
    assert_eq!(e.spill_range(S, at("A1")), None);
    assert_eq!(e.value(S, at("B1")), None);
    assert_eq!(e.value(S, at("A6")), Some(n(6.0)));
}

#[test]
fn readers_of_spilled_cells_follow_the_anchor() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("A2", n(2.0));
    p.set("A3", n(3.0));
    let mut e = dyn_eng();
    e.set_formula(S, at("B1"), "A1:A3*10").unwrap();
    e.set_formula(S, at("D1"), "B3+1").unwrap();
    e.set_formula(S, at("E1"), "SUM(B1:B3)").unwrap();
    e.set_formula(S, at("F1"), "SUM(B1#)").unwrap();
    e.set_formula(S, at("G1"), "ROWS(_xlfn.ANCHORARRAY(B1))")
        .unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("D1")), Some(n(31.0)));
    assert_eq!(e.value(S, at("E1")), Some(n(60.0)));
    assert_eq!(e.value(S, at("F1")), Some(n(60.0)));
    assert_eq!(e.value(S, at("G1")), Some(n(3.0)));
    p.set("A3", n(5.0));
    e.mark_changed(S, at("A3"));
    // Lazy pull without a recalc pass sees the new spill.
    assert_eq!(e.ensure(&p, S, at("D1")), n(51.0));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(80.0)));
    assert_eq!(e.value(S, at("F1")), Some(n(80.0)));
    // Shrink the source: the spill shrinks and A1# follows.
    e.set_formula(S, at("B1"), "A1:A2*10").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("B1")), Some(rng("B1", "B2")));
    assert_eq!(e.value(S, at("B3")), None);
    assert_eq!(e.value(S, at("D1")), Some(n(1.0)), "B3 is empty again");
    assert_eq!(e.value(S, at("G1")), Some(n(2.0)));
}

#[test]
fn blocked_spill_and_unblocking() {
    let p = Prov::default();
    p.set("B3", Value::Text("x".into()));
    let mut e = dyn_eng();
    e.set_formula(S, at("B1"), "{1;2;3}").unwrap();
    e.set_formula(S, at("C1"), "B1").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B1")), Some(Value::Error(ErrorKind::Spill)));
    assert_eq!(e.value(S, at("C1")), Some(Value::Error(ErrorKind::Spill)));
    assert_eq!(e.spill_range(S, at("B1")), None);
    assert_eq!(e.value(S, at("B2")), None);
    // Remove the blocker: the anchor spills.
    p.set("B3", Value::Empty);
    e.mark_changed(S, at("B3"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B1")), Some(n(1.0)));
    assert_eq!(e.value(S, at("B3")), Some(n(3.0)));
    assert_eq!(e.value(S, at("C1")), Some(n(1.0)));
    // Type into the spill range: blocked again.
    p.set("B2", n(9.0));
    e.mark_changed(S, at("B2"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B1")), Some(Value::Error(ErrorKind::Spill)));
}

#[test]
fn formulas_and_spills_block_each_other() {
    let p = Prov::default();
    let mut e = dyn_eng();
    e.set_formula(S, at("A1"), "{1;2;3}").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A3")), Some(n(3.0)));
    // A formula entered inside the spill blocks it.
    e.set_formula(S, at("A2"), "7").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(Value::Error(ErrorKind::Spill)));
    assert_eq!(e.value(S, at("A2")), Some(n(7.0)));
    // Clearing it unblocks.
    e.clear(S, CellRange::new(at("A2"), at("A2")));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A2")), Some(n(2.0)));
    // A second spill overlapping the first is blocked; it spills once the first shrinks.
    e.set_formula(S, at("B1"), "{1,2}").unwrap();
    e.set_formula(S, at("A3"), "{8}").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B1")), Some(n(1.0)));
    assert_eq!(e.value(S, at("A1")), Some(Value::Error(ErrorKind::Spill)));
    e.clear(S, CellRange::new(at("A3"), at("A3")));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(1.0)));
    assert_eq!(e.value(S, at("A3")), Some(n(3.0)));
}

#[test]
fn spill_off_the_grid_and_self_reference() {
    let p = Prov::default();
    let mut e = dyn_eng();
    let last = CellRef {
        row: 0,
        col: 16_383,
    };
    e.set_formula(S, last, "{1,2}").unwrap();
    // A formula reading its own spill area is circular.
    e.set_formula(S, at("A1"), "{1;2}+A2").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, last), Some(Value::Error(ErrorKind::Spill)));
    assert!(e.circular_cells().contains(&(S, at("A1"))));
}

#[test]
fn removing_the_anchor_clears_the_spill() {
    let p = Prov::default();
    let mut e = dyn_eng();
    e.set_formula(S, at("A1"), "{1;2;3}").unwrap();
    e.set_formula(S, at("C1"), "A3*2").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("C1")), Some(n(6.0)));
    e.clear(S, CellRange::new(at("A1"), at("A1")));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A3")), None);
    assert_eq!(e.value(S, at("C1")), Some(n(0.0)));
}

#[test]
fn single_values_and_anchorarray_without_spill() {
    let p = Prov::default();
    let mut e = dyn_eng();
    e.set_formula(S, at("A1"), "5").unwrap();
    e.set_formula(S, at("B1"), "A1#").unwrap();
    e.set_formula(S, at("C1"), "SUM(A1:A3)").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(5.0)));
    assert_eq!(e.spill_range(S, at("A1")), None);
    assert_eq!(e.value(S, at("B1")), Some(Value::Error(ErrorKind::Ref)));
    assert_eq!(e.value(S, at("C1")), Some(n(5.0)));
}

#[test]
fn dynamic_functions_spill_and_chain() {
    let p = Prov::default();
    for (i, v) in [3.0, 1.0, 2.0, 1.0].iter().enumerate() {
        p.set(&format!("A{}", i + 1), n(*v));
    }
    let mut e = dyn_eng();
    e.set_formula(S, at("C1"), "SORT(UNIQUE(A1:A4))").unwrap();
    e.set_formula(S, at("D1"), "SEQUENCE(ROWS(C1#),1,10,10)")
        .unwrap();
    e.set_formula(S, at("E1"), "LET(x,C1#,SUM(x*D1#))").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("C1")), Some(rng("C1", "C3")));
    assert_eq!(e.value(S, at("C3")), Some(n(3.0)));
    assert_eq!(e.value(S, at("D3")), Some(n(30.0)));
    assert_eq!(e.value(S, at("E1")), Some(n(140.0)));
    p.set("A4", n(4.0));
    e.mark_changed(S, at("A4"));
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("D1")), Some(rng("D1", "D4")));
    assert_eq!(e.value(S, at("E1")), Some(n(300.0)));
}
