//! Legacy (ordinary, non-dynamic-array) formulas: implicit intersection made explicit by
//! `vg_formula::implicit_intersection` when the engine stores them in `ArrayMode::Scalar`.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, DefinedName, ErrorKind,
    ListColumn, ListObject, SheetId, Value,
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
fn recalc(e: &mut Engine, p: &Prov) {
    assert_eq!(
        e.recalc(p, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
}

fn legacy() -> Engine {
    Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default())
}

/// H1:H3 = 1, 2, 3; G1:G3 = 10, 20, 30.
fn prov() -> Prov {
    let p = Prov::default();
    for (i, v) in [1.0, 2.0, 3.0].into_iter().enumerate() {
        p.set(&format!("H{}", i + 1), n(v));
        p.set(&format!("G{}", i + 1), n(v * 10.0));
    }
    p
}

/// `src` as a legacy formula at `a1`, and as a dynamic one at the same place.
fn both(p: &Prov, a1: &str, src: &str) -> (Value, Value) {
    let mut e = legacy();
    e.set_formula(S, at(a1), src).unwrap();
    recalc(&mut e, p);
    let old = e.value(S, at(a1)).unwrap_or_default();
    let mut e = legacy();
    e.set_formula_dynamic(S, at(a1), src, true).unwrap();
    recalc(&mut e, p);
    (old, e.value(S, at(a1)).unwrap_or_default())
}

#[test]
fn repro_sum_of_range_arithmetic_outside_the_rows() {
    let p = prov();
    // Row 7 is outside H1:H3: implicit intersection fails, SUM(#VALUE!) is #VALUE!.
    let (old, new) = both(&p, "H7", "SUM(H1:H3*2)");
    assert_eq!(old, Value::Error(ErrorKind::Value));
    assert_eq!(new, n(12.0));
    // The stored text is unchanged (the file is written back as it was read).
    let mut e = legacy();
    e.set_formula(S, at("H7"), "SUM(H1:H3*2)").unwrap();
    assert_eq!(e.formula_text(S, at("H7")).as_deref(), Some("SUM(H1:H3*2)"));
}

#[test]
fn intersection_inside_the_rows_picks_the_cell() {
    let p = prov();
    // Row 2: H1:H3 intersects at H2.
    assert_eq!(both(&p, "J2", "SUM(H1:H3*2)").0, n(4.0));
    assert_eq!(both(&p, "J2", "H1:H3").0, n(2.0));
    assert_eq!(both(&p, "J3", "H1:H3*G1:G3").0, n(90.0));
    assert_eq!(both(&p, "J3", "-H1:H3").0, n(-3.0));
    assert_eq!(both(&p, "J1", "ABS(H1:H3)").0, n(1.0));
    // A row range intersects by column.
    p.set("A5", n(7.0));
    p.set("B5", n(8.0));
    assert_eq!(both(&p, "B9", "A5:C5*2").0, n(16.0));
    // Outside: #VALUE!.
    assert_eq!(both(&p, "J9", "H1:H3+1").0, Value::Error(ErrorKind::Value));
    assert_eq!(both(&p, "E9", "A5:C5+1").0, Value::Error(ErrorKind::Value));
}

#[test]
fn nested_formulas() {
    let p = prov();
    assert_eq!(both(&p, "J2", "ROUND(SUM(H1:H3*G1:G3)/3,0)").0, n(13.0));
    assert_eq!(both(&p, "J2", "IF(H1:H3>1,\"y\",\"n\")").0, text("y"));
    assert_eq!(both(&p, "J1", "IF(H1:H3>1,\"y\",\"n\")").0, text("n"));
    assert_eq!(both(&p, "J7", "SUM(IF(H1>0,H1:H3,0))").0, n(6.0));
    assert_eq!(
        both(&p, "J7", "SUM(IF(H1>0,H1:H3*2,0))").0,
        Value::Error(ErrorKind::Value)
    );
    assert_eq!(both(&p, "J7", "MAX(H1:H3)+MIN(G1:G3)").0, n(13.0));
}

#[test]
fn range_parameters_are_not_intersected() {
    let p = prov();
    for (src, want) in [
        ("SUM(H1:H3)", 6.0),
        ("SUMPRODUCT(H1:H3*G1:G3)", 140.0),
        ("SUMPRODUCT((H1:H3>1)*G1:G3)", 50.0),
        ("INDEX(H1:H3,2)", 2.0),
        ("INDEX(H1:H3*2,3)", 6.0),
        ("LOOKUP(2,1/(H1:H3>0),G1:G3)", 30.0),
        ("MATCH(2,H1:H3,0)", 2.0),
        ("COUNTIF(H1:H3,\">1\")", 2.0),
        ("SUM({1,2,3}*2)", 12.0),
        ("ROWS(H1:H3)", 3.0),
    ] {
        let (old, new) = both(&p, "J9", src);
        assert_eq!(old, n(want), "{src}");
        assert_eq!(old, new, "{src}");
    }
}

#[test]
fn whole_columns() {
    let p = prov();
    assert_eq!(both(&p, "J2", "H:H*2").0, n(4.0));
    assert_eq!(both(&p, "J9", "H:H*2").0, n(0.0));
    assert_eq!(both(&p, "J9", "SUM(H:H)").0, n(6.0));
    assert_eq!(both(&p, "J2", "SUM(H:H*2)").0, n(4.0));
}

#[test]
fn names_pointing_to_ranges() {
    let p = prov();
    let run = |a1: &str, src: &str| {
        let mut e = legacy();
        e.set_names(&[DefinedName {
            name: "Rng".into(),
            refers_to: "Sheet1!$H$1:$H$3".into(),
            ..DefinedName::default()
        }]);
        e.set_formula(S, at(a1), src).unwrap();
        recalc(&mut e, &p);
        e.value(S, at(a1)).unwrap_or_default()
    };
    assert_eq!(run("J3", "Rng*2"), n(6.0));
    assert_eq!(run("J7", "Rng*2"), Value::Error(ErrorKind::Value));
    assert_eq!(run("J7", "SUM(Rng*2)"), Value::Error(ErrorKind::Value));
    assert_eq!(run("J7", "SUM(Rng)"), n(6.0));
    assert_eq!(run("J7", "SUMPRODUCT(Rng*2)"), n(12.0));
}

#[test]
fn table_references() {
    // B1:C4 is the table T (header row 1, data rows 2-4): Qty = 1, 2, 3.
    let p = Prov::default();
    p.set("B1", text("Item"));
    p.set("C1", text("Qty"));
    for r in 2..=4 {
        p.set(&format!("B{r}"), text("x"));
        p.set(&format!("C{r}"), n((r - 1) as f64));
    }
    let t = ListObject {
        name: "T".into(),
        sheet: S,
        range: CellRange::new(at("B1"), at("C4")),
        header_rows: 1,
        totals_rows: 0,
        columns: ["Item", "Qty"]
            .iter()
            .map(|c| ListColumn {
                name: c.to_string(),
                ..ListColumn::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        style: None,
        dxfs: Default::default(),
    };
    let run = |a1: &str, src: &str| {
        let mut e = legacy();
        e.set_tables(std::slice::from_ref(&t));
        e.set_formula(S, at(a1), src).unwrap();
        recalc(&mut e, &p);
        e.value(S, at(a1)).unwrap_or_default()
    };
    assert_eq!(run("E3", "T[Qty]*10"), n(20.0));
    assert_eq!(run("E9", "T[Qty]*10"), Value::Error(ErrorKind::Value));
    assert_eq!(run("E9", "SUM(T[Qty])"), n(6.0));
    assert_eq!(run("E9", "SUM(T[Qty]*10)"), Value::Error(ErrorKind::Value));
    assert_eq!(run("E9", "SUMPRODUCT(T[Qty]*10)"), n(60.0));
}

#[test]
fn explicit_at_on_arrays_and_ranges() {
    let p = prov();
    // `@` on an array: its top-left element, in either mode.
    assert_eq!(both(&p, "J9", "@{4,5;6,7}"), (n(4.0), n(4.0)));
    assert_eq!(both(&p, "J9", "SUM(@(H1:H3*2))").1, n(2.0));
    // `@` on a range: the cell in the formula's row, or #VALUE!.
    assert_eq!(both(&p, "J2", "@H1:H3*2"), (n(4.0), n(4.0)));
    assert_eq!(
        both(&p, "J9", "@H1:H3*2"),
        (
            Value::Error(ErrorKind::Value),
            Value::Error(ErrorKind::Value)
        )
    );
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// Legacy Excel evaluates array-typed parameters (SUMPRODUCT's, INDEX's array, LOOKUP's
/// vectors) as arrays without Ctrl+Shift+Enter: no `@` is inserted inside them, and the
/// scalar parameters of the functions within are lifted over the arrays.
#[test]
fn array_parameters_evaluate_in_array_context() {
    // A1:C3 = (1,10,100),(2,20,200),(3,30,300); D1:D3 = 1, 2, 9.
    let p = Prov::default();
    for r in 1..=3 {
        let x = r as f64;
        p.set(&format!("A{r}"), n(x));
        p.set(&format!("B{r}"), n(x * 10.0));
        p.set(&format!("C{r}"), n(x * 100.0));
    }
    for (r, v) in [(1, 1.0), (2, 2.0), (3, 9.0)] {
        p.set(&format!("D{r}"), n(v));
    }
    for (src, want) in [
        ("SUMPRODUCT(1/COUNTIF(A1:A3,A1:A3))", 3.0),
        ("SUMPRODUCT(COUNTIF(A1:A3,D1:D3))", 2.0),
        ("SUMPRODUCT(VLOOKUP(D1:D2,A1:C3,2,0))", 30.0),
        ("INDEX(COUNTIF(A1:A3,D1:D3),2)", 1.0),
    ] {
        let e = vg_formula::parse(
            src,
            &vg_formula::ParseCtx {
                sheet: S,
                sheet_names: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(
            vg_formula::implicit_intersection(&e, &|_| true),
            None,
            "no @ inside array parameters: {src}"
        );
        let (old, new) = both(&p, "J100", src);
        assert_eq!(old, n(want), "{src} (legacy)");
        assert_eq!(new, n(want), "{src} (dynamic)");
    }
}
