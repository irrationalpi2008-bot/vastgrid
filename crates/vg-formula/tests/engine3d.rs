//! 3D references in the recalculation engine: values, sheet order, dependency tracking on
//! every covered sheet, defined names, stored (cached) formulas, formula blocks and
//! structural edits.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    parse_a1, Cancel, CellProvider, CellRange, CellRef, DateSystem, DefinedName, ErrorKind,
    SheetId, Value,
};
use vg_formula::{ArrayMode, CalcOptions, Engine, RecalcStatus};

/// Tab order: Sheet1, Sheet2, Sheet3, Summary.
const NAMES: [&str; 4] = ["Sheet1", "Sheet2", "Sheet3", "Summary"];
const SUMMARY: SheetId = SheetId(3);

#[derive(Default)]
struct Book {
    cells: RwLock<BTreeMap<(u32, u64, u32), Value>>,
    /// Cell reads and scans served (how much evaluation happened).
    reads: AtomicUsize,
}

impl Book {
    fn set(&self, s: u32, a1: &str, v: f64) {
        let p = parse_a1(a1).unwrap();
        self.cells
            .write()
            .unwrap()
            .insert((s, p.row, p.col), Value::Number(v));
    }
    fn take(&self, s: u32, a1: &str) -> Option<Value> {
        let p = parse_a1(a1).unwrap();
        self.cells.write().unwrap().remove(&(s, p.row, p.col))
    }
}

impl CellProvider for Book {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.reads.fetch_add(1, Ordering::Relaxed);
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
        self.reads.fetch_add(1, Ordering::Relaxed);
        let cells = self.cells.read().unwrap();
        for (&(s, row, col), v) in cells.range((sheet.0, range.r0, 0)..) {
            if s != sheet.0 || row > range.r1 {
                break;
            }
            if col >= range.c0 && col <= range.c1 && !f(CellRef { row, col }, v) {
                break;
            }
        }
        Ok(())
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let cells = self.cells.read().unwrap();
        let mine = cells.keys().filter(|k| k.0 == sheet.0);
        let (r1, c1) = mine.fold((0, 0), |(r, c), k| (r.max(k.1), c.max(k.2)));
        CellRange {
            r0: 0,
            c0: 0,
            r1,
            c1,
        }
    }
    fn sheet_id(&self, name: &str) -> Option<SheetId> {
        NAMES
            .iter()
            .position(|n| n.eq_ignore_ascii_case(name))
            .map(|i| SheetId(i as u32))
    }
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }
}

fn at(a1: &str) -> CellRef {
    parse_a1(a1).unwrap()
}
fn eng() -> Engine {
    Engine::new(Arc::new(vg_fn::default_registry()), CalcOptions::default())
}
fn n(x: f64) -> Value {
    Value::Number(x)
}
fn recalc(e: &mut Engine, b: &Book) {
    assert_eq!(
        e.recalc(b, Duration::from_secs(10), &Cancel::new()),
        RecalcStatus::Done
    );
}
/// B2 = 1, 2, 4 on Sheet1..Sheet3 and 100 on Summary (outside every span below).
fn book() -> Book {
    let b = Book::default();
    for (s, v) in [(0, 1.0), (1, 2.0), (2, 4.0), (3, 100.0)] {
        b.set(s, "B2", v);
    }
    b
}

#[test]
fn values_follow_tab_order_and_endpoints() {
    let b = book();
    let mut e = eng();
    for (cell, src, want) in [
        ("A1", "SUM(Sheet1:Sheet3!B2)", n(7.0)),
        ("A2", "SUM(Sheet3:Sheet1!B2)", n(7.0)),
        ("A3", "SUM(Sheet2:Sheet3!B2)", n(6.0)),
        ("A4", "SUM(Sheet2:Summary!B2)", n(106.0)),
        ("A5", "SUM(Sheet1:Sheet3!B1:B3)", n(7.0)),
        ("A6", "AVERAGE(Sheet1:Sheet3!B2)", n(7.0 / 3.0)),
        ("A7", "COUNT(Sheet1:Sheet3!B1:B9,Sheet1!B2)", n(4.0)),
        (
            "A8",
            "MAX(Sheet1:Sheet3!B2)*MIN('Sheet1:Sheet3'!B2)",
            n(4.0),
        ),
        ("A9", "SUM(Sheet1:Nowhere!B2)", Value::Error(ErrorKind::Ref)),
        ("A10", "Sheet1:Sheet3!B2+1", Value::Error(ErrorKind::Value)),
        ("A11", "Sheet1:Sheet3!B2", Value::Error(ErrorKind::Value)),
        (
            "A12",
            "SUMIF(Sheet1:Sheet3!B2,\">0\")",
            Value::Error(ErrorKind::Value),
        ),
    ] {
        e.set_formula(SUMMARY, at(cell), src).unwrap();
        assert_eq!(e.ensure(&b, SUMMARY, at(cell)), want, "{src}");
    }
}

#[test]
fn editing_any_covered_sheet_recalculates_the_readers() {
    let b = book();
    let mut e = eng();
    e.set_formula(SUMMARY, at("A1"), "SUM(Sheet1:Sheet3!B2)")
        .unwrap();
    e.set_formula(SUMMARY, at("A2"), "A1*10").unwrap();
    // On a covered sheet itself.
    e.set_formula(SheetId(1), at("C1"), "PRODUCT(Sheet1:Sheet3!B2)")
        .unwrap();
    e.set_formula(SUMMARY, at("A3"), "SUM(Sheet1:Sheet3!A:B)")
        .unwrap();
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A2")), Some(n(70.0)));
    assert_eq!(e.value(SheetId(1), at("C1")), Some(n(8.0)));
    for (s, v, a2, c1) in [
        (1, 20.0, 250.0, 80.0),
        (0, 3.0, 270.0, 240.0),
        (2, 0.0, 230.0, 0.0),
    ] {
        b.set(s, "B2", v);
        e.mark_changed(SheetId(s), at("B2"));
        recalc(&mut e, &b);
        assert_eq!(e.value(SUMMARY, at("A2")), Some(n(a2)), "sheet {s}");
        assert_eq!(e.value(SheetId(1), at("C1")), Some(n(c1)), "sheet {s}");
    }
    // A whole-column 3D range sees a new cell far down on the middle sheet.
    b.set(1, "A5000", 1000.0);
    e.mark_changed(SheetId(1), at("A5000"));
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A3")), Some(n(1023.0)));
    // A cell outside the span (Summary!B2) or outside the range does not dirty them.
    e.drain_changed();
    b.set(3, "B2", 5.0);
    e.mark_changed(SUMMARY, at("B2"));
    b.set(1, "C2", 5.0);
    e.mark_changed(SheetId(1), at("D2"));
    recalc(&mut e, &b);
    assert!(e.drain_changed().is_empty());
}

#[test]
fn defined_names_can_be_3d_references() {
    let b = book();
    let mut e = eng();
    e.set_names(&[
        DefinedName {
            name: "Totals".into(),
            refers_to: "Sheet1:Sheet3!$B$2".into(),
            ..DefinedName::default()
        },
        DefinedName {
            name: "Quarter".into(),
            refers_to: "'Sheet2:Sheet3'!$B$1:$B$3".into(),
            ..DefinedName::default()
        },
    ]);
    e.set_formula(SUMMARY, at("A1"), "SUM(Totals)+MAX(Quarter)")
        .unwrap();
    e.set_formula(SUMMARY, at("A2"), "Totals").unwrap();
    assert_eq!(e.ensure(&b, SUMMARY, at("A1")), n(11.0));
    assert_eq!(
        e.ensure(&b, SUMMARY, at("A2")),
        Value::Error(ErrorKind::Value)
    );
    b.set(1, "B2", 10.0);
    e.mark_changed(SheetId(1), at("B2"));
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(25.0)));
    // A stored formula using the name registers with its cached value and is supported.
    assert_eq!(e.unsupported_on(&b, SUMMARY, "SUM(Totals)"), None);
    e.set_formula_stored(
        &b,
        SUMMARY,
        at("A3"),
        "SUM(Totals)",
        ArrayMode::Scalar,
        Some(n(15.0)),
    )
    .unwrap();
    b.set(2, "B2", 5.0);
    e.mark_changed(SheetId(2), at("B2"));
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A3")), Some(n(16.0)));
}

#[test]
fn stored_formulas_keep_their_cached_value_until_a_covered_cell_changes() {
    let b = book();
    let mut e = eng();
    for (cell, src) in [
        ("A1", "SUM(Sheet1:Sheet3!B2)"),
        ("A2", "SUM('Sheet1:Sheet3'!B1:B5)*2"),
    ] {
        assert_eq!(e.unsupported_on(&b, SUMMARY, src), None, "{src}");
        e.set_formula_stored(&b, SUMMARY, at(cell), src, ArrayMode::Scalar, Some(n(-1.0)))
            .unwrap();
    }
    // A missing endpoint is not calculated: the cached value stays.
    assert_eq!(
        e.set_formula_stored(
            &b,
            SUMMARY,
            at("A3"),
            "SUM(Sheet1:Gone!B2)",
            ArrayMode::Scalar,
            Some(n(9.0)),
        ),
        Err(vg_formula::Unsupported::Reference)
    );
    recalc(&mut e, &b);
    assert_eq!(
        e.value(SUMMARY, at("A1")),
        Some(n(-1.0)),
        "clean until edited"
    );
    // Statically registered precedents: a change on the middle sheet dirties both.
    b.set(1, "B3", 10.0);
    e.mark_changed(SheetId(1), at("B3"));
    b.set(1, "B2", 3.0);
    e.mark_changed(SheetId(1), at("B2"));
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(8.0)));
    assert_eq!(e.value(SUMMARY, at("A2")), Some(n(36.0)));
    assert_eq!(
        e.formula_text(SUMMARY, at("A2")).as_deref(),
        Some("SUM('Sheet1:Sheet3'!B1:B5)*2")
    );
}

#[test]
fn formula_blocks_with_3d_references() {
    let b = book();
    b.set(1, "B3", 30.0);
    let mut e = eng();
    // C1:C3 = SUM(Sheet1:Sheet3!B1), SUM(...!B2), SUM(...!B3).
    e.set_formula_block(
        SUMMARY,
        CellRange {
            r0: 0,
            c0: 2,
            r1: 2,
            c1: 2,
        },
        "SUM(Sheet1:Sheet3!B1)",
    )
    .unwrap();
    assert_eq!(e.ensure(&b, SUMMARY, at("C2")), n(7.0));
    assert_eq!(e.ensure(&b, SUMMARY, at("C3")), n(30.0));
    b.set(2, "B3", 3.0);
    e.mark_changed(SheetId(2), at("B3"));
    recalc(&mut e, &b);
    assert_eq!(e.ensure(&b, SUMMARY, at("C3")), n(33.0));
}

#[test]
fn rows_inserted_on_one_covered_sheet_recalculate_3d_readers() {
    let b = book();
    let mut e = eng();
    e.set_formula(SUMMARY, at("A1"), "SUM(Sheet1:Sheet3!B2)")
        .unwrap();
    e.set_names(&[DefinedName {
        name: "Totals".into(),
        refers_to: "Sheet1:Sheet3!$B$2".into(),
        ..DefinedName::default()
    }]);
    e.set_formula(SUMMARY, at("A2"), "SUM(Totals)").unwrap();
    e.set_formula(SUMMARY, at("A3"), "Sheet2!B2").unwrap();
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(7.0)));
    // One row inserted above row 2 on Sheet2: its B2 moves to B3. The 3D references do not
    // follow (adjust_refs leaves them; the document moves the cells), so the engine is told
    // the contents of rows 2.. moved there.
    let v = b.take(1, "B2").unwrap();
    b.cells.write().unwrap().insert((1, 2, 1), v);
    e.mark_range_readers_changed(
        SheetId(1),
        CellRange {
            r0: 1,
            c0: 0,
            r1: u64::MAX,
            c1: vg_formula::MAX_COL as u32,
        },
    );
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(5.0)));
    assert_eq!(e.value(SUMMARY, at("A2")), Some(n(5.0)));
}

/// Rows (columns) from `r0` on moved on a sheet, as after an insert or delete there.
fn band(r0: u64) -> CellRange {
    CellRange {
        r0,
        c0: 0,
        r1: u64::MAX,
        c1: vg_formula::MAX_COL as u32,
    }
}

#[test]
fn structural_edits_only_dirty_3d_readers_of_the_moved_band() {
    const N: u64 = 20_000;
    let b = book();
    let mut e = eng();
    for r in 0..N {
        e.set_formula(SUMMARY, CellRef { row: r, col: 0 }, "SUM(Sheet1:Sheet2!B2)")
            .unwrap();
    }
    // Stored (statically registered) and block readers too.
    e.set_formula_stored(
        &b,
        SUMMARY,
        at("B1"),
        "SUM(Sheet1:Sheet2!B2)",
        ArrayMode::Scalar,
        Some(n(3.0)),
    )
    .unwrap();
    e.set_formula_block(
        SUMMARY,
        CellRange {
            r0: 0,
            c0: 2,
            r1: N - 1,
            c1: 2,
        },
        "SUM(Sheet1:Sheet2!$B$2)",
    )
    .unwrap();
    recalc(&mut e, &b);
    assert_eq!(e.ensure(&b, SUMMARY, at("C7")), n(3.0));
    let reads = |b: &Book| b.reads.swap(0, Ordering::Relaxed);
    reads(&b);
    e.drain_changed();
    // Rows inserted on the formulas' own sheet, on a sheet the span does not cover, and on
    // a covered sheet below the cell read: nothing is recalculated.
    for _ in 0..50 {
        e.mark_range_readers_changed(SUMMARY, band(0));
    }
    e.mark_range_readers_changed(SheetId(2), band(0));
    e.mark_range_readers_changed(SheetId(1), band(2));
    recalc(&mut e, &b);
    assert_eq!(e.ensure(&b, SUMMARY, at("C7")), n(3.0));
    assert!(e.drain_changed().iter().all(|(s, _)| *s != SUMMARY));
    assert_eq!(reads(&b), 0, "nothing was dirtied");
    // A row inserted above B2 on a covered sheet: every reader is recalculated.
    let v = b.take(1, "B2").unwrap();
    b.cells.write().unwrap().insert((1, 2, 1), v);
    e.mark_range_readers_changed(SheetId(1), band(1));
    recalc(&mut e, &b);
    assert!(reads(&b) >= N as usize);
    for a in ["A1", "A20000", "B1", "C1", "C20000"] {
        assert_eq!(e.ensure(&b, SUMMARY, at(a)), n(1.0), "{a}");
    }
}

/// `count` names `Part0..`, each the sum of `per` terms `term(i)` (i counting across names):
/// `a+b+...`, or `SUM(a,b,...)` with `sum` (operators do not take 3D references).
fn parts(
    count: usize,
    per: usize,
    sum: bool,
    term: impl Fn(usize) -> String,
) -> (Vec<DefinedName>, String) {
    let names = (0..count)
        .map(|k| DefinedName {
            name: format!("Part{k}"),
            refers_to: (k * per..(k + 1) * per)
                .map(&term)
                .collect::<Vec<_>>()
                .join(if sum { "," } else { "+" }),
            ..DefinedName::default()
        })
        .collect();
    let formula = (0..count)
        .map(|k| format!("Part{k}"))
        .collect::<Vec<_>>()
        .join("+");
    (names, formula)
}

/// More than 4096 distinct cells read (here through names): those past the cap are kept as a
/// bounding range, so an edit of any of them still recalculates the formula, before and after
/// its first evaluation, entered or stored with a cached value.
#[test]
fn formulas_reading_more_cells_than_the_exact_cap_still_recalculate() {
    let b = Book::default();
    for r in 1..=5000 {
        b.set(0, &format!("A{r}"), 1.0);
    }
    let mut e = eng();
    let (names, formula) = parts(10, 500, false, |i| format!("Sheet1!$A${}", i + 1));
    e.set_names(&names);
    e.set_formula(SUMMARY, at("A1"), &formula).unwrap();
    e.set_formula_stored(
        &b,
        SUMMARY,
        at("A2"),
        &formula,
        ArrayMode::Scalar,
        Some(n(5000.0)),
    )
    .unwrap();
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(5000.0)));
    let mut cur = vec![1.0f64; 5001];
    // A2 is evaluated (its deps replaced by the evaluated set) after the first edit.
    for (row, v) in [(4097, 3.0), (5000, 5.0), (1, 2.0), (4097, 1.0), (4500, 0.0)] {
        cur[row] = v;
        let want: f64 = cur[1..].iter().sum();
        b.set(0, &format!("A{row}"), v);
        e.mark_changed(SheetId(0), at(&format!("A{row}")));
        recalc(&mut e, &b);
        assert_eq!(e.value(SUMMARY, at("A1")), Some(n(want)), "A{row}");
        assert_eq!(e.value(SUMMARY, at("A2")), Some(n(want)), "A{row} (stored)");
    }
}

/// The same past the cap with 3D references (three cells per term): edits and structural
/// edits on a covered sheet reach the formula.
#[test]
fn many_3d_references_past_the_exact_cap_still_recalculate() {
    let b = Book::default();
    for s in 0..3 {
        for r in 1..=1500 {
            b.set(s, &format!("A{r}"), 1.0);
        }
    }
    let mut e = eng();
    let (mut names, formula) = parts(6, 250, true, |i| format!("Sheet1:Sheet3!$A${}", i + 1));
    for d in &mut names {
        d.refers_to = format!("SUM({})", d.refers_to);
    }
    e.set_names(&names);
    e.set_formula(SUMMARY, at("A1"), &format!("SUM({formula})"))
        .unwrap();
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(4500.0)));
    b.set(2, "A1500", 11.0);
    e.mark_changed(SheetId(2), at("A1500"));
    recalc(&mut e, &b);
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(4510.0)));
    // A row inserted above A1499 on Sheet3: A1499 and A1500 move down; the 3D references
    // stay, so the readers must be found through the bounding range too.
    let moved: Vec<(u64, Value)> = (1498..1500u64)
        .rev()
        .filter_map(|r| {
            let v = b.take(2, &format!("A{}", r + 1))?;
            Some((r, v))
        })
        .collect();
    for (r, v) in moved {
        b.cells.write().unwrap().insert((2, r + 1, 0), v);
    }
    e.mark_range_readers_changed(SheetId(2), band(1498));
    recalc(&mut e, &b);
    // Sheet3's A1:A1500 now holds 1498 ones, a blank, then the old A1499 (1): 4510 would mean
    // the reader was missed.
    assert_eq!(e.value(SUMMARY, at("A1")), Some(n(4499.0)));
}
