//! Excel tables and structured references (`Engine::set_tables`): every specifier, "this
//! row" inside and outside the table, unqualified references in a calculated column,
//! dependency tracking, table changes, unknown tables/columns and what `unsupported` reports.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind, ListColumn,
    ListObject, SheetId, Value,
};
use vg_formula::{ArrayMode, CalcOptions, Engine, RecalcStatus, Unsupported as U};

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
fn err(k: ErrorKind) -> Value {
    Value::Error(k)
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

fn text(s: &str) -> Value {
    Value::Text(s.into())
}
/// Enters `src` at `a1` on `s`, recalculates, returns its value.
fn eval_in(e: &mut Engine, p: &Prov, s: SheetId, a1: &str, src: &str) -> Value {
    e.set_formula(s, at(a1), src).unwrap();
    recalc(e, p);
    e.value(s, at(a1)).unwrap()
}
fn eval(e: &mut Engine, p: &Prov, a1: &str, src: &str) -> Value {
    eval_in(e, p, S, a1, src)
}
fn table(name: &str, sheet: SheetId, range: &str, cols: &[&str], totals: bool) -> ListObject {
    let (a, b) = range.split_once(':').unwrap();
    ListObject {
        name: name.into(),
        sheet,
        range: CellRange::new(at(a), at(b)),
        header_rows: 1,
        totals_rows: totals as u32,
        columns: cols
            .iter()
            .map(|c| ListColumn {
                name: c.to_string(),
                ..ListColumn::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    }
}

/// Sheet1!B2:F6 is the table `Sales` (header row 2, data rows 3-5, totals row 6) whose last
/// column `Total` is a calculated column `[@Qty]*[@[Unit Price]]`; Sheet2!A1:B3 is `Other`
/// (header, no totals row).
fn sales() -> (Engine, Prov, Vec<ListObject>) {
    let p = Prov::default();
    for (c, h) in ["B2", "C2", "D2", "E2", "F2"].iter().zip([
        "Item",
        "Qty",
        "Unit Price",
        "Price [USD]",
        "Total",
    ]) {
        p.set(c, text(h));
    }
    for (i, (item, q)) in ["a", "b", "c"].iter().zip([1.0, 2.0, 3.0]).enumerate() {
        let r = i + 3;
        p.set(&format!("B{r}"), text(item));
        p.set(&format!("C{r}"), n(q));
        p.set(&format!("D{r}"), n(q * 10.0));
        p.set(&format!("E{r}"), n(q * 100.0));
    }
    p.set("B6", text("Total"));
    p.set("C6", n(6.0));
    p.set_in(S2, "A1", text("K"));
    p.set_in(S2, "B1", text("V"));
    p.set_in(S2, "A2", n(5.0));
    p.set_in(S2, "B2", n(50.0));
    p.set_in(S2, "A3", n(6.0));
    p.set_in(S2, "B3", n(60.0));
    let tables = vec![
        table(
            "Sales",
            S,
            "B2:F6",
            &["Item", "Qty", "Unit Price", "Price [USD]", "Total"],
            true,
        ),
        table("Other", S2, "A1:B3", &["K", "V"], false),
    ];
    let mut e = eng();
    e.set_tables(&tables);
    for r in 3..=5 {
        e.set_formula(S, at(&format!("F{r}")), "[@Qty]*[@[Unit Price]]")
            .unwrap();
    }
    recalc(&mut e, &p);
    (e, p, tables)
}

#[test]
fn every_specifier_resolves() {
    let (mut e, p, _) = sales();
    assert_eq!(eval(&mut e, &p, "H1", "SUM(Sales[Qty])"), n(6.0));
    assert_eq!(eval(&mut e, &p, "H2", "SUM(sales[QTY])"), n(6.0));
    assert_eq!(eval(&mut e, &p, "H3", "ROWS(Sales[#All])"), n(5.0));
    assert_eq!(eval(&mut e, &p, "H4", "COLUMNS(Sales[#All])"), n(5.0));
    assert_eq!(
        eval(&mut e, &p, "H5", "Sales[[#Headers],[Qty]]"),
        text("Qty")
    );
    assert_eq!(
        eval(&mut e, &p, "H6", "SUM(Sales[[#Data],[Qty]:[Unit Price]])"),
        n(66.0)
    );
    assert_eq!(eval(&mut e, &p, "H7", "INDEX(Sales[#Totals],1,2)"), n(6.0));
    assert_eq!(
        eval(&mut e, &p, "H8", "ROWS(Sales[[#Headers],[#Data]])"),
        n(4.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H9", "SUM(Sales[[#Data],[#Totals],[Qty]])"),
        n(12.0)
    );
    assert_eq!(eval(&mut e, &p, "H10", "ROWS(Sales[])"), n(3.0));
    assert_eq!(
        eval(&mut e, &p, "H11", "ROWS(Sales)+SUM(Sales[Total])"),
        n(143.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H12", "SUM(Sales[Price '[USD']])"),
        n(600.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H13", "SUM(Sales[[#Data],[Price '[USD']]])"),
        n(600.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H14", "SUM(INDIRECT(\"Sales[Qty]\"))"),
        n(6.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H15", "SUM(INDIRECT(\"Other\"))"),
        n(121.0)
    );
    assert_eq!(
        eval(&mut e, &p, "H16", "Sales[[#Headers],[Item]:[Qty]]"),
        text("Item")
    );
    assert_eq!(e.value(S, at("I16")), Some(text("Qty")), "spills");
    // A range between two structured references.
    assert_eq!(
        eval(&mut e, &p, "H17", "SUM(Sales[Qty]:Sales[Unit Price])"),
        n(66.0)
    );
    assert_eq!(
        eval_in(&mut e, &p, S2, "D1", "SUM(Other[V])+SUM(Sales[#Totals])"),
        n(116.0)
    );
    // A column name with a space in the simple form.
    assert_eq!(eval(&mut e, &p, "H18", "SUM(Sales[Unit Price])"), n(60.0));
}

#[test]
fn this_row_inside_and_outside_the_table() {
    let (mut e, p, _) = sales();
    // The calculated column (unqualified references to its own table).
    assert_eq!(e.value(S, at("F3")), Some(n(10.0)));
    assert_eq!(e.value(S, at("F5")), Some(n(90.0)));
    assert_eq!(eval(&mut e, &p, "H4", "Sales[@Qty]*2"), n(4.0));
    assert_eq!(
        eval(&mut e, &p, "H5", "Sales[[#This Row],[Unit Price]]"),
        n(30.0)
    );
    assert_eq!(eval(&mut e, &p, "H3", "COUNTA(Sales[@])"), n(5.0));
    assert_eq!(
        eval(&mut e, &p, "I3", "SUM(Sales[@[Qty]:[Unit Price]])"),
        n(11.0)
    );
    // Same row number on another sheet.
    assert_eq!(eval_in(&mut e, &p, S2, "D4", "Sales[@Qty]"), n(2.0));
    // Rows outside the data rows: implicit intersection fails.
    for a1 in ["H1", "H2", "H6", "H7"] {
        assert_eq!(
            eval(&mut e, &p, a1, "Sales[@Qty]"),
            err(ErrorKind::Value),
            "{a1}"
        );
    }
    // An unqualified reference outside every table.
    assert_eq!(eval(&mut e, &p, "H8", "[@Qty]"), err(ErrorKind::Ref));
    assert_eq!(eval(&mut e, &p, "H9", "SUM([Qty])"), err(ErrorKind::Ref));
    // Inside the table: its own columns (the totals row reads the whole data column).
    assert_eq!(
        eval(&mut e, &p, "D6", "SUBTOTAL(109,[Unit Price])"),
        n(60.0)
    );
    // A legacy (non-spilling) formula intersects a column with its row.
    e.set_formula_dynamic(S, at("J4"), "Sales[Unit Price]", false)
        .unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("J4")), Some(n(20.0)));
}

#[test]
fn unknown_tables_and_columns_are_ref_errors() {
    let (mut e, p, _) = sales();
    assert_eq!(
        eval(&mut e, &p, "H1", "SUM(Nope[Qty])"),
        err(ErrorKind::Ref)
    );
    assert_eq!(
        eval(&mut e, &p, "H2", "SUM(Sales[Nope])"),
        err(ErrorKind::Ref)
    );
    assert_eq!(
        eval(&mut e, &p, "H3", "Sales[[#Headers],[Nope]]"),
        err(ErrorKind::Ref)
    );
    assert_eq!(
        eval(&mut e, &p, "H4", "SUM(Other[#Totals])"),
        err(ErrorKind::Ref)
    );
    assert_eq!(
        eval(&mut e, &p, "H5", "SUM(Sales[[Qty]:[Nope]])"),
        err(ErrorKind::Ref)
    );
    assert_eq!(eval(&mut e, &p, "H6", "Nope"), err(ErrorKind::Name));
}

#[test]
fn editing_a_table_cell_recalculates_its_users() {
    let (mut e, p, _) = sales();
    assert_eq!(eval(&mut e, &p, "H1", "SUM(Sales[Qty])"), n(6.0));
    assert_eq!(eval(&mut e, &p, "H2", "SUM(Sales[Total])"), n(140.0));
    assert_eq!(eval(&mut e, &p, "H4", "Sales[@Qty]"), n(2.0));
    p.set("C4", n(5.0));
    e.mark_changed(S, at("C4"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("F4")), Some(n(100.0)));
    assert_eq!(e.value(S, at("H1")), Some(n(9.0)));
    assert_eq!(e.value(S, at("H2")), Some(n(200.0)));
    assert_eq!(e.value(S, at("H4")), Some(n(5.0)));
    // Formulas registered with cached values depend on what they reference too.
    e.set_formula_cached(
        &p,
        S,
        at("H5"),
        "SUM(Sales[Qty])",
        ArrayMode::Scalar,
        n(-1.0),
    )
    .unwrap();
    e.set_formula_cached(&p, S, at("H3"), "Sales[@Qty]", ArrayMode::Scalar, n(-1.0))
        .unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H5")), Some(n(-1.0)), "cached, not evaluated");
    p.set("C5", n(4.0));
    e.mark_changed(S, at("C5"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H5")), Some(n(10.0)));
    assert_eq!(
        e.value(S, at("H3")),
        Some(n(-1.0)),
        "another row: not a precedent"
    );
    p.set("C3", n(2.0));
    e.mark_changed(S, at("C3"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H3")), Some(n(2.0)));
}

#[test]
fn changing_the_tables_recalculates_their_users() {
    let (mut e, p, mut tables) = sales();
    assert_eq!(eval(&mut e, &p, "H1", "SUM(Sales[Qty])"), n(6.0));
    assert_eq!(eval(&mut e, &p, "H2", "ROWS(Sales)"), n(3.0));
    e.set_formula_cached(
        &p,
        S,
        at("H3"),
        "SUM(Sales[Qty])",
        ArrayMode::Scalar,
        n(6.0),
    )
    .unwrap();
    // The table grows by a row (its totals row moves down): row 6 is data now.
    p.set("C6", n(4.0));
    p.set("C7", n(10.0));
    tables[0].range.r1 += 1;
    e.set_tables(&tables);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H1")), Some(n(10.0)));
    assert_eq!(e.value(S, at("H2")), Some(n(4.0)));
    assert_eq!(e.value(S, at("H3")), Some(n(10.0)));
    // The calculated column formulas in rows 3-5 keep working; a column rename breaks users.
    tables[0].columns[1].name = "Quantity".into();
    e.set_tables(&tables);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H1")), Some(err(ErrorKind::Ref)));
    assert_eq!(e.value(S, at("F3")), Some(err(ErrorKind::Ref)));
    // Without tables every structured reference is #REF! and a bare table name #NAME?.
    e.set_tables(&[]);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H2")), Some(err(ErrorKind::Name)));
}

#[test]
fn unsupported_reports_unknown_tables() {
    let (e, p, _) = sales();
    assert_eq!(e.unsupported(&p, "SUM(Sales[Qty])"), None);
    assert_eq!(e.unsupported(&p, "SUM(Sales)+ROWS(Other)"), None);
    assert_eq!(e.unsupported(&p, "Sales[[#This Row],[Qty]]*2"), None);
    assert_eq!(e.unsupported(&p, "SUM(Nope[Qty])"), Some(U::Table));
    assert_eq!(e.unsupported(&p, "SUM(Nope)"), Some(U::DefinedName));
    // So is a column the table does not have: Excel would not have saved it.
    assert_eq!(e.unsupported(&p, "SUM(Sales[Nope])"), Some(U::Table));
    // A stored formula with a known table is registered and recalculates.
    let mut e = e;
    e.set_formula_stored(
        &p,
        S,
        at("H1"),
        "SUM(Sales[[#Data],[Qty]])",
        ArrayMode::Scalar,
        Some(n(6.0)),
    )
    .unwrap();
    assert_eq!(
        e.set_formula_stored(
            &p,
            S,
            at("H2"),
            "Nope[Qty]",
            ArrayMode::Scalar,
            Some(n(1.0))
        ),
        Err(U::Table)
    );
    assert_eq!(
        e.formula_text(S, at("H1")).as_deref(),
        Some("SUM(Sales[[#Data],[Qty]])")
    );
}

// ---------------------------------------------------------------- regression tests

/// A cached formula reading a table through a defined name (`Q` = `Sales[Qty]`) must be
/// recalculated when a cell of that column changes (static precedents).
#[test]
fn cached_formula_through_a_name_to_a_table_tracks_the_table() {
    let (mut e, p, _) = sales();
    e.set_names(&[vg_core::DefinedName {
        name: "Q".into(),
        refers_to: "Sales[Qty]".into(),
        scope: None,
        hidden: false,
    }]);
    assert_eq!(eval(&mut e, &p, "H1", "SUM(Q)"), n(6.0));
    e.set_formula_cached(&p, S, at("H5"), "SUM(Q)", ArrayMode::Scalar, n(6.0))
        .unwrap();
    recalc(&mut e, &p);
    p.set("C5", n(4.0));
    e.mark_changed(S, at("C5"));
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H1")), Some(n(7.0)), "evaluated formula");
    assert_eq!(
        e.value(S, at("H5")),
        Some(n(7.0)),
        "cached formula through a name"
    );
    // The table grows by a row (holding 10): the cached formula sees it.
    let (_, _, mut tables) = sales();
    tables[0].range.r1 += 1;
    p.set("C7", n(10.0));
    e.set_tables(&tables);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H5")), Some(n(13.0)), "after the table grew");
}

/// A stored `[Col]` outside every table is not calculable (the cached value stays).
#[test]
fn stored_unqualified_reference_outside_a_table_keeps_its_cached_value() {
    let (mut e, p, _) = sales();
    let r = e.set_formula_stored(
        &p,
        S,
        at("H9"),
        "SUM([Qty])",
        ArrayMode::Scalar,
        Some(n(1.0)),
    );
    assert_eq!(r, Err(U::Table));
    // Inside the table it is fine.
    let r = e.set_formula_stored(&p, S, at("F3"), "[@Qty]*2", ArrayMode::Scalar, Some(n(2.0)));
    assert_eq!(r, Ok(()));
}

/// A name defined through a bare table name is as calculable as one through `Sales[...]`.
#[test]
fn name_through_bare_table_name_is_supported() {
    let (mut e, p, _) = sales();
    e.set_names(&[
        vg_core::DefinedName {
            name: "QtyCol".into(),
            refers_to: "Sales[Qty]".into(),
            scope: None,
            hidden: false,
        },
        vg_core::DefinedName {
            name: "Body".into(),
            refers_to: "Sales".into(),
            scope: None,
            hidden: false,
        },
    ]);
    assert_eq!(e.unsupported(&p, "SUM(QtyCol)"), None);
    assert_eq!(e.unsupported(&p, "ROWS(Body)"), None);
    assert_eq!(eval(&mut e, &p, "H1", "ROWS(Body)"), n(3.0));
    assert_eq!(eval(&mut e, &p, "H2", "SUM(QtyCol)"), n(6.0));
    // A name through an unknown table cannot be calculated: kept cached, not #REF!.
    e.set_names(&[vg_core::DefinedName {
        name: "Gone".into(),
        refers_to: "Nope[x]".into(),
        scope: None,
        hidden: false,
    }]);
    assert_eq!(
        e.unsupported(&p, "SUM(Gone)"),
        Some(vg_formula::Unsupported::Table)
    );
}

/// Odd specifier spellings Excel accepts.
#[test]
fn specifier_edge_cases() {
    let (mut e, p, _) = sales();
    // Reversed column range.
    assert_eq!(
        eval(&mut e, &p, "H1", "SUM(Sales[[Unit Price]:[Qty]])"),
        n(66.0)
    );
    // Case-insensitive specifier / column / table.
    assert_eq!(eval(&mut e, &p, "H2", "SUM(SALES[[#DATA],[qty]])"), n(6.0));
    assert_eq!(eval(&mut e, &p, "H3", "ROWS(Sales[[#all]])"), n(5.0));
    assert_eq!(eval(&mut e, &p, "H4", "Sales[[#Totals],[Qty]]"), n(6.0));
    assert_eq!(
        eval(&mut e, &p, "H5", "Other[[#Totals],[V]]"),
        err(ErrorKind::Ref)
    );
}

/// A bare table name in a binding position (LET value, name definition) is its data body.
#[test]
fn bare_table_name_in_binding_positions() {
    let (mut e, p, _) = sales();
    assert_eq!(eval(&mut e, &p, "H1", "ROWS(Sales)"), n(3.0));
    assert_eq!(eval(&mut e, &p, "H2", "LET(x,Sales,ROWS(x))"), n(3.0));
    assert_eq!(eval(&mut e, &p, "H3", "SUM(LET(x,Sales[Qty],x))"), n(6.0));
}

#[test]
fn column_edits_follow_aliases_and_deleted_columns() {
    let mut t = table("Sales", S, "A1:B4", &["Q", "Gone"], false);
    t.columns[0].aliases = vec!["Qty".into(), "Quantity".into()];
    t.removed_columns = vec!["Price".into(), "gone".into()];
    let edits = vg_formula::column_edits(std::slice::from_ref(&t));
    let ctx = vg_formula::ParseCtx {
        sheet: S,
        sheet_names: vec!["Sheet1".into()],
    };
    let adj = |s: &str| vg_formula::adjust_table_columns(s, &ctx, None, &edits).unwrap();
    assert_eq!(adj("SUM(Sales[Qty])").as_deref(), Some("SUM(Sales[Q])"));
    assert_eq!(
        adj("SUM(Sales[quantity])").as_deref(),
        Some("SUM(Sales[Q])")
    );
    assert_eq!(adj("SUM(Sales[Price])").as_deref(), Some("SUM(#REF!)"));
    // A deleted name a column has again is that column.
    assert_eq!(adj("SUM(Sales[Gone])"), None);
    assert_eq!(adj("SUM(Sales[Q])"), None);
}

/// A renamed column keeps its old name as an alias: formulas written with it still mean the
/// column, and renaming recalculates nothing that reads the column by its old name (a
/// stored formula with a stale cached value shows it). A name that now means the column is
/// recalculated.
#[test]
fn renamed_column_resolves_through_its_alias_without_recalculating() {
    let (mut e, p, mut tables) = sales();
    let r = e.set_formula_stored(
        &p,
        S,
        at("H1"),
        "SUM(Sales[Qty])",
        ArrayMode::Scalar,
        Some(n(99.0)),
    );
    assert_eq!(r, Ok(()));
    e.set_formula(S, at("H2"), "SUM(Sales[Quantity])").unwrap();
    e.set_formula(S, at("H3"), "SUM([Quantity])").unwrap();
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H2")), Some(Value::Error(ErrorKind::Ref)));
    tables[0].columns[1].name = "Quantity".into();
    tables[0].columns[1].aliases = vec!["Qty".into()];
    e.set_tables(&tables);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H1")), Some(n(99.0)));
    assert_eq!(e.value(S, at("H2")), Some(n(6.0)));
    assert_eq!(eval(&mut e, &p, "H4", "SUM(Sales[qty])"), n(6.0));
    assert_eq!(
        eval(&mut e, &p, "F3", "[@Qty]*[@Quantity]"),
        n(1.0),
        "unqualified references follow the alias too"
    );
    // The table moving recalculates everything that reads it.
    tables[0].range.r1 += 1;
    tables[0].totals_rows = 0;
    e.set_tables(&tables);
    recalc(&mut e, &p);
    assert_eq!(e.value(S, at("H1")), Some(n(12.0)));
}

/// A deleted column is `#REF!` (also in stored formulas, which Excel would have rewritten);
/// a column a table never had keeps a stored formula's cached value.
#[test]
fn deleted_and_unknown_columns() {
    let (mut e, p, mut tables) = sales();
    let mut t = tables[0].clone();
    t.range.c1 -= 1;
    t.columns.remove(3);
    t.removed_columns.push("Price [USD]".into());
    tables[0] = t;
    e.set_tables(&tables);
    recalc(&mut e, &p);
    let stored = |e: &mut Engine, a1: &str, src: &str| {
        e.set_formula_stored(&p, S, at(a1), src, ArrayMode::Scalar, Some(n(1.0)))
    };
    assert_eq!(stored(&mut e, "H1", "SUM(Sales[Price '[USD']])"), Ok(()));
    assert_eq!(stored(&mut e, "H2", "SUM(Sales[Nope])"), Err(U::Table));
    assert_eq!(stored(&mut e, "C3", "[@Nope]"), Err(U::Table));
    assert_eq!(stored(&mut e, "C4", "[@[Price '[USD']]]"), Ok(()));
    assert_eq!(e.unsupported(&p, "SUM(Sales[Nope])"), Some(U::Table));
    assert_eq!(
        e.unsupported(&p, "SUM(Sales[[Qty]:[Nope]])"),
        Some(U::Table)
    );
    assert_eq!(e.unsupported(&p, "SUM(Sales[Qty])"), None);
    e.set_names(&[vg_core::DefinedName {
        name: "Bad".into(),
        refers_to: "Sales[Nope]".into(),
        scope: None,
        hidden: false,
    }]);
    assert_eq!(e.unsupported(&p, "SUM(Bad)"), Some(U::Table));
    e.mark_changed(S, at("H1"));
    recalc(&mut e, &p);
    assert_eq!(
        eval(&mut e, &p, "H5", "SUM(Sales[[Price '[USD']]])"),
        Value::Error(ErrorKind::Ref)
    );
}
