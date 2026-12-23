//! Formulas registered with a known (cached) result (`Engine::set_formula_cached`): nothing is
//! evaluated at registration, edits to their inputs recalculate them like entered formulas,
//! and cached array formulas (dynamic spills and legacy fixed ranges) re-spill correctly.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, ArrayVal, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, SheetId,
    Value,
};
use vg_formula::{ArrayMode, CalcOptions, Engine, RecalcStatus};

/// Mutable sparse two-sheet provider.
#[derive(Default)]
struct Prov {
    cells: RwLock<BTreeMap<(u32, u64, u32), Value>>,
}

impl Prov {
    fn set_in(&self, s: SheetId, a1: &str, v: Value) {
        let p = parse_a1(a1).unwrap();
        self.cells.write().unwrap().insert((s.0, p.row, p.col), v);
    }
    fn set(&self, a1: &str, v: Value) {
        self.set_in(S, a1, v)
    }
}

impl CellProvider for Prov {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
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
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let cells = self.cells.read().unwrap();
        let keys = cells.keys().filter(|k| k.0 == sheet.0);
        let (r1, c1) = keys.fold((0, 0), |(r, c), k| (r.max(k.1), c.max(k.2)));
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
const S2: SheetId = SheetId(1);

fn at(a1: &str) -> CellRef {
    parse_a1(a1).unwrap()
}
fn n(x: f64) -> Value {
    Value::Number(x)
}
fn col(xs: &[f64]) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: xs.len() as u32,
        cols: 1,
        data: xs.iter().map(|x| n(*x)).collect(),
    }))
}
fn eng() -> Engine {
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
fn cached(e: &mut Engine, p: &Prov, a1: &str, src: &str, v: Value) {
    e.set_formula_cached(p, S, at(a1), src, ArrayMode::Scalar, v)
        .unwrap();
}

#[test]
fn cached_formula_is_clean_until_an_input_changes() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    // Deliberately "wrong" cached value: registration must not evaluate.
    cached(&mut e, &p, "A1", "B1*2", n(99.0));
    assert!(e.drain_changed().is_empty(), "registration changes nothing");
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(99.0)));
    assert_eq!(e.ensure(&p, S, at("A1")), n(99.0));
    assert_eq!(e.cached_result(S, at("A1")), Some(n(99.0)));
    // An unrelated edit leaves it alone.
    p.set("C7", n(1.0));
    e.mark_changed(S, at("C7"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(99.0)));
    // Its input changes: it recalculates.
    p.set("B1", n(5.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(10.0)));
    assert!(e.drain_changed().iter().any(|(_, r)| r.contains(at("A1"))));
}

#[test]
fn chains_ranges_and_other_sheets_propagate_through_cached_cells() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    p.set_in(S2, "A1", n(1.0));
    let mut e = eng();
    cached(&mut e, &p, "A1", "B1*2", n(6.0));
    cached(&mut e, &p, "C1", "A1+1", n(7.0));
    cached(&mut e, &p, "D1", "SUM(A1:C1)", n(16.0));
    cached(&mut e, &p, "E1", "IF(B1>100,Sheet2!A1,0)", n(0.0));
    cached(&mut e, &p, "F1", "SUM(Sheet2!A:A)", n(1.0));
    p.set("B1", n(500.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(1000.0)));
    assert_eq!(e.value(S, at("C1")), Some(n(1001.0)));
    assert_eq!(e.value(S, at("D1")), Some(n(2501.0)));
    // The IF branch that was not taken at save time is a precedent too.
    assert_eq!(e.value(S, at("E1")), Some(n(1.0)));
    p.set_in(S2, "A1", n(4.0));
    e.mark_changed(S2, at("A1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("E1")), Some(n(4.0)));
    p.set_in(S2, "A900", n(10.0));
    e.mark_changed(S2, at("A900"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("F1")), Some(n(14.0)));
}

#[test]
fn entered_formulas_reading_cached_ones_see_the_cached_value() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    cached(&mut e, &p, "A1", "B1*2", n(6.0));
    e.set_formula(S, at("A2"), "A1+100").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A2")), Some(n(106.0)));
    // A formula entered over a cached input dirties its readers.
    e.set_formula(S, at("B1"), "10").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(20.0)));
    assert_eq!(e.value(S, at("A2")), Some(n(120.0)));
}

#[test]
fn cached_volatile_formulas_recalc_on_every_pass() {
    let p = Prov::default();
    p.set("B1", n(2.0));
    let mut e = eng();
    cached(&mut e, &p, "A1", "INDIRECT(\"B1\")*10", n(-1.0));
    // Not evaluated at registration.
    assert_eq!(e.value(S, at("A1")), Some(n(-1.0)));
    p.set("B1", n(4.0));
    e.mark_changed(S, at("Z99"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(40.0)));
    p.set("B1", n(5.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(50.0)));
}

#[test]
fn cached_dynamic_array_respills_and_releases_its_cells() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    e.set_formula_cached(
        &p,
        S,
        at("A1"),
        "_xlfn.SEQUENCE(B1)",
        ArrayMode::Dynamic,
        col(&[1.0, 2.0, 3.0]),
    )
    .unwrap();
    e.set_formula(S, at("C1"), "SUM(A1:A10)").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("A1")), Some(rng("A1", "A3")));
    assert_eq!(e.value(S, at("A3")), Some(n(3.0)));
    assert_eq!(e.value(S, at("C1")), Some(n(6.0)));
    // Grow.
    p.set("B1", n(4.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("A1")), Some(rng("A1", "A4")));
    assert_eq!(e.value(S, at("A4")), Some(n(4.0)));
    assert_eq!(e.value(S, at("C1")), Some(n(10.0)));
    // Shrink: the freed cells are not formula output any more.
    p.set("B1", n(2.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("A1")), Some(rng("A1", "A2")));
    assert_eq!(e.value(S, at("A3")), None);
    assert_eq!(e.spill_anchor(S, at("A3")), None);
    assert_eq!(e.value(S, at("C1")), Some(n(3.0)));
    assert_eq!(
        e.cached_result(S, at("A1")),
        Some(col(&[1.0, 2.0])),
        "the settled result is re-registrable"
    );
}

#[test]
fn readers_of_a_cached_spill_follow_its_respill() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    e.set_formula_cached(
        &p,
        S,
        at("A1"),
        "_xlfn.SEQUENCE(B1)*10",
        ArrayMode::Dynamic,
        col(&[10.0, 20.0, 30.0]),
    )
    .unwrap();
    cached(&mut e, &p, "D2", "A2+1", n(21.0));
    cached(&mut e, &p, "D3", "SUM(_xlfn.ANCHORARRAY(A1))", n(60.0));
    p.set("B1", n(2.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("D2")), Some(n(21.0)));
    assert_eq!(e.value(S, at("D3")), Some(n(30.0)));
    p.set("B1", n(1.0));
    e.mark_changed(S, at("B1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("D2")), Some(n(1.0)), "A2 is empty now");
}

#[test]
fn data_typed_into_a_cached_spill_blocks_it() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    e.set_formula_cached(
        &p,
        S,
        at("A1"),
        "_xlfn.SEQUENCE(B1)",
        ArrayMode::Dynamic,
        col(&[1.0, 2.0, 3.0]),
    )
    .unwrap();
    p.set("A2", n(7.0));
    e.mark_changed(S, at("A2"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(Value::Error(ErrorKind::Spill)));
    assert_eq!(e.cached_result(S, at("A1")), None);
    p.set("A2", Value::Empty);
    e.mark_changed(S, at("A2"));
    recalc(&mut e, &p);
    assert_eq!(e.spill_range(S, at("A1")), Some(rng("A1", "A3")));
}

#[test]
fn legacy_array_formulas_fill_their_fixed_range() {
    let p = Prov::default();
    p.set("A1", n(1.0));
    p.set("A2", n(2.0));
    p.set("A3", n(3.0));
    let mut e = eng();
    let range = rng("B1", "B4");
    e.set_formula_cached(
        &p,
        S,
        at("B1"),
        "A1:A3*2",
        ArrayMode::Fixed(range),
        col(&[2.0, 4.0, 6.0, 0.0]),
    )
    .unwrap();
    // Cached values are served for every cell of the range.
    assert_eq!(e.value(S, at("B4")), Some(n(0.0)));
    assert_eq!(e.array_mode(S, at("B1")), Some(ArrayMode::Fixed(range)));
    p.set("A2", n(5.0));
    e.mark_changed(S, at("A2"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("B1")), Some(n(2.0)));
    assert_eq!(e.value(S, at("B2")), Some(n(10.0)));
    assert_eq!(e.value(S, at("B3")), Some(n(6.0)));
    // Past the result: #N/A, as Excel fills a too-large array range.
    assert_eq!(e.value(S, at("B4")), Some(Value::Error(ErrorKind::NA)));
    assert_eq!(e.spill_range(S, at("B1")), Some(range));
    // The same formula entered (dirty) behaves the same.
    let mut e2 = eng();
    e2.set_formula_array(S, at("B1"), "A1:A3*2", ArrayMode::Fixed(range))
        .unwrap();
    recalc(&mut e2, &p);
    assert_eq!(e2.value(S, at("B2")), Some(n(10.0)));
    assert_eq!(e2.value(S, at("B4")), Some(Value::Error(ErrorKind::NA)));
    // A legacy SUM over an array product evaluates in array context.
    e2.set_formula_array(
        S,
        at("D1"),
        "SUM(A1:A3*A1:A3)",
        ArrayMode::Fixed(rng("D1", "D1")),
    )
    .unwrap();
    recalc(&mut e2, &p);
    assert_eq!(e2.value(S, at("D1")), Some(n(35.0)));
    // A single-cell legacy array formula too (no implicit intersection of IF's range).
    e2.set_formula_array(
        S,
        at("D2"),
        "MAX(IF(A1:A3<4,A1:A3))",
        ArrayMode::Fixed(rng("D2", "D2")),
    )
    .unwrap();
    recalc(&mut e2, &p);
    assert_eq!(e2.value(S, at("D2")), Some(n(3.0)));
    assert_eq!(e2.spill_range(S, at("D2")), None);
}

#[test]
fn replacing_a_cached_formula_dirties_its_readers() {
    let p = Prov::default();
    p.set("B1", n(3.0));
    let mut e = eng();
    cached(&mut e, &p, "A1", "B1*2", n(6.0));
    cached(&mut e, &p, "A2", "A1+1", n(7.0));
    // Re-registering A1 with another result (e.g. after a structural edit) wakes A2.
    cached(&mut e, &p, "A1", "B1*3", n(9.0));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A2")), Some(n(10.0)));
    assert_eq!(e.formulas_in(S, rng("A1", "A5")), vec![at("A1"), at("A2")]);
    // Clearing it dirties readers as for any formula.
    e.clear(S, rng("A1", "A1"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A2")), Some(n(1.0)));
}

#[test]
fn mark_range_changed_dirties_readers_of_any_cell_in_it() {
    let p = Prov::default();
    let mut e = eng();
    cached(&mut e, &p, "A1", "B5*2", n(0.0));
    cached(&mut e, &p, "A2", "SUM(C1:C3)", n(0.0));
    p.set("B5", n(1.0));
    p.set("C2", n(4.0));
    e.mark_range_changed(S, rng("B1", "C9"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(2.0)));
    assert_eq!(e.value(S, at("A2")), Some(n(4.0)));
}

#[test]
fn mark_range_readers_changed_dirties_range_readers_only() {
    let p = Prov::default();
    p.set("B1", n(1.0));
    p.set("B5", n(4.0));
    let mut e = eng();
    // Deliberately stale cached values.
    cached(&mut e, &p, "A1", "SUM(B:B)", n(99.0));
    cached(&mut e, &p, "A2", "B5*2", n(99.0));
    cached(&mut e, &p, "A3", "A1+1", n(99.0));
    cached(&mut e, &p, "A4", "SUM(B1:B2)", n(99.0));
    // Rows from 3 on moved.
    e.mark_range_readers_changed(S, rng("A3", "XFD1048576"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("A1")), Some(n(5.0)), "whole column reader");
    assert_eq!(e.value(S, at("A3")), Some(n(6.0)), "its dependents too");
    assert_eq!(
        e.value(S, at("A2")),
        Some(n(99.0)),
        "single-cell readers untouched"
    );
    assert_eq!(
        e.value(S, at("A4")),
        Some(n(99.0)),
        "ranges outside untouched"
    );
}

#[test]
fn unsupported_constructs_are_reported() {
    use vg_formula::Unsupported as U;
    let p = Prov::default();
    let e = eng();
    let cases: &[(&str, Option<U>)] = &[
        ("B1*2", None),
        ("SUM(Sheet2!A:A)", None),
        ("_xlfn.XLOOKUP(B1,B1:B3,C1:C3)", None),
        ("_xlfn.LET(_xlpm.x,B1,_xlpm.x*2)", None),
        ("LET(f,LAMBDA(v,v*2),f(3))", None),
        ("_xlfn.LAMBDA(_xlpm.x,_xlpm.x+1)(2)", None),
        ("MAP(B1:B2,LAMBDA(v,v*2))", None),
        ("IF(B1,INDIRECT(\"A1\"),0)", None),
        ("_xlfn.SINGLE(B1)*2", None),
        ("B1*Rate", Some(U::DefinedName)),
        ("LET(x,1,x+Rate)", Some(U::DefinedName)),
        // HYPERLINK is supported; the functions that need a pivot table, the network or a cube
        // stay unregistered so stored formulas keep their cached values.
        ("LEN(HYPERLINK(\"http://x/\",\"go\"))", None),
        ("LEN(WEBSERVICE(\"http://x/\"))", Some(U::Function)),
        ("IMAGE(\"http://x/a.png\")", Some(U::Function)),
        ("_xlfn.IMAGE(\"http://x/a.png\")", Some(U::Function)),
        ("CUBEMEMBER(\"c\",\"[m]\")", Some(U::Function)),
        ("CUBESETCOUNT(CUBESET(\"c\",\"s\"))", Some(U::Function)),
        ("GETPIVOTDATA(\"x\",A1)", Some(U::Function)),
        ("CUBEVALUE(\"x\")", Some(U::Function)),
        ("_xll.MYUDF(B1)", Some(U::Function)),
        // 3D references are calculated; one to a sheet the workbook lacks is not, nor a
        // reference operator applied to one.
        ("SUM(Sheet1:Sheet2!C1)+B1", None),
        ("SUM('Sheet1:Sheet2'!C1:D4)", None),
        ("SUM(Sheet1:Missing!C1)", Some(U::Reference)),
        ("SUM(Missing:Sheet2!C1)", Some(U::Reference)),
        ("SUM((Sheet1:Sheet2!C1,B1))", Some(U::Reference)),
        ("SUM(Sheet1:Sheet2!C1:B1)", None),
        ("SUM(Sheet1!A1:Sheet2!B2)", Some(U::Reference)),
        ("Missing!A1+1", Some(U::Reference)),
        // No table named Table1 (`Engine::set_tables`).
        ("Table1[Col]+B1", Some(U::Table)),
        // External references need the link (`Engine::set_externals`), 3D ones are not implemented.
        ("[1]Other!A1+B1", Some(U::Reference)),
        ("[Book2.xlsx]Other!A1+B1", Some(U::Reference)),
        ("Sheet1!A1+", Some(U::Syntax)),
    ];
    for (src, want) in cases {
        assert_eq!(e.unsupported(&p, src), *want, "{src}");
    }
    assert_eq!(U::DefinedName.describe(), "undefined or circular names");
}
