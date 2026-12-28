//! Formulas stored in an opened XLSX: shown with their cached values (nothing evaluated at
//! open) and recalculated, as in Excel, when the cells they depend on are edited.
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    ArrayFormula, Cancel, CellWindow, Col, DateSystem, NoopNotifier, OutCell, Raw, Row, SheetFeed,
    SheetId, StyleSheet,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);
const S1: SheetId = SheetId(1);

fn open(path: &Path) -> Document {
    Document::open(path, Arc::new(NoopNotifier)).unwrap()
}

fn text(doc: &Document, sheet: SheetId, row: u64, col: Col) -> String {
    let g = doc.grid(sheet);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

/// Polls the document until `cond` holds (panics after 30 s with `what`).
fn wait(doc: &mut Document, what: &str, mut cond: impl FnMut(&Document) -> bool) {
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() && cond(doc) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until `sheet!(row, col)` shows `want`.
fn expect(doc: &mut Document, sheet: SheetId, row: u64, col: Col, want: &str) {
    let mut last = String::new();
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() {
            last = text(doc, sheet, row, col);
            if last == want {
                return;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "cell {sheet:?} ({row},{col}): want {want:?}, still {last:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until the first sheet has finished loading, without polling the document (so no
/// formula registration starts).
fn wait_loaded(doc: &Document) {
    let g = doc.grid(S0);
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30), "load timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Opens and waits until the stored formulas are registered (and anything that kicked off
/// has finished recalculating).
fn open_ready(path: &Path) -> Document {
    let mut doc = open(path);
    wait(&mut doc, "source formulas registered", |d| {
        d.source_formulas_ready()
    });
    // Let a recalculation that registration may have asked for start and finish.
    for _ in 0..5 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait(&mut doc, "settled", |_| true);
    doc
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    return result;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn save_xlsx(doc: &mut Document, path: &Path) {
    let id = doc.save(path, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

fn set(doc: &mut Document, sheet: SheetId, row: u64, col: Col, input: &str) {
    doc.set_cell(sheet, row, col, input).unwrap();
}

/// Builds a workbook through the document (formulas computed by the engine, saved with their
/// values as cached values) and returns its path.
fn book(dir: &Path, name: &str, cells: &[(u64, Col, &str)]) -> std::path::PathBuf {
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    for &(r, c, input) in cells {
        set(&mut doc, S0, r, c, input);
    }
    wait(&mut doc, "built", |_| true);
    let path = dir.join(name);
    save_xlsx(&mut doc, &path);
    path
}

// ------------------------------------------------------------------ hand-written workbooks

/// One cell of a hand-written sheet.
#[derive(Clone)]
enum C {
    Num(f64),
    /// Formula text (without '=') with its cached value (None: no cached value).
    F(&'static str, Option<f64>),
    /// Array formula anchor: text, cached anchor value, last (row, col) of its range, dynamic.
    A(&'static str, f64, (Row, Col), bool),
}

struct Feed {
    name: String,
    rows: Vec<Vec<Option<C>>>,
}

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.rows.iter().map(|r| r.len()).max().unwrap_or(0) as Col
    }
    fn rows(&self) -> u64 {
        self.rows.len() as u64
    }
    fn for_each_row(
        &self,
        _cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        for (r, row) in self.rows.iter().enumerate() {
            let cells: Vec<OutCell<'_>> = row
                .iter()
                .enumerate()
                .map(|(c, cell)| match cell {
                    None => OutCell::new(Raw::Empty, None, 0),
                    Some(C::Num(x)) => OutCell::new(Raw::Number(*x), None, 0),
                    Some(C::F(t, v)) => OutCell::new(
                        v.map_or(Raw::Empty, Raw::Number),
                        Some(Cow::Borrowed(*t)),
                        0,
                    ),
                    Some(C::A(t, v, last, dynamic)) => OutCell {
                        value: Raw::Number(*v),
                        formula: Some(Cow::Borrowed(*t)),
                        style: 0,
                        array: Some(ArrayFormula {
                            first_row: r as Row,
                            first_col: c as Col,
                            last_row: last.0,
                            last_col: last.1,
                            dynamic: *dynamic,
                        }),
                    },
                })
                .collect();
            f(r as Row, &cells);
        }
        Ok(())
    }
}

fn write(path: &Path, sheets: Vec<(&str, Vec<Vec<Option<C>>>)>) {
    write_named(path, sheets, &[]);
}

/// [`write`] with workbook defined names.
fn write_named(
    path: &Path,
    sheets: Vec<(&str, Vec<Vec<Option<C>>>)>,
    names: &[vg_core::DefinedName],
) {
    write_book(path, sheets, names, &[]);
}

/// [`write_named`] with Excel tables.
fn write_book(
    path: &Path,
    sheets: Vec<(&str, Vec<Vec<Option<C>>>)>,
    names: &[vg_core::DefinedName],
    tables: &[vg_core::ListObject],
) {
    let feeds: Vec<Feed> = sheets
        .into_iter()
        .map(|(n, rows)| Feed {
            name: n.to_string(),
            rows,
        })
        .collect();
    let refs: Vec<&dyn SheetFeed> = feeds.iter().map(|f| f as &dyn SheetFeed).collect();
    let styles = StyleSheet::default();
    vg_xlsx::write_workbook(
        path,
        &vg_xlsx::WriteBook {
            sheets: &refs,
            styles: &styles,
            names,
            tables,
            keep: None,
        },
        &vg_xlsx::WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
}

/// Array-formula info of cell (row, col) of the first sheet of a workbook, as read back.
fn array_in(path: &Path, row: Row, col: Col) -> Option<ArrayFormula> {
    let book = vg_xlsx::open_workbook(
        path,
        &vg_xlsx::ReadOptions::default(),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
    .unwrap();
    let sheet = vg_core::WorkbookSource::sheet(&book, 0);
    let start = Instant::now();
    while !sheet.info().done {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
    sheet.array_formula(row, col)
}

// ------------------------------------------------------------------ tests

#[test]
fn edited_input_recalculates_a_stored_formula() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(dir.path(), "b.xlsx", &[(0, 1, "3"), (0, 0, "=B1*2")]);
    // The repro: open, edit, poll (no waiting for registration first).
    let mut doc = open(&path);
    expect(&mut doc, S0, 0, 0, "6");
    set(&mut doc, S0, 0, 1, "5");
    expect(&mut doc, S0, 0, 0, "10");
    assert_eq!(doc.grid(S0).edit_text(0, 0), "=B1*2");
    // And after registration has completed.
    set(&mut doc, S0, 0, 1, "7");
    expect(&mut doc, S0, 0, 0, "14");
}

#[test]
fn chains_of_stored_formulas_recalculate() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "chain.xlsx",
        &[
            (0, 1, "3"),
            (0, 0, "=B1*2"),
            (0, 2, "=A1+1"),
            (1, 2, "=SUM(A1:C1)"),
        ],
    );
    let mut doc = open_ready(&path);
    assert_eq!(text(&doc, S0, 0, 2), "7");
    set(&mut doc, S0, 0, 1, "10");
    expect(&mut doc, S0, 0, 2, "21");
    expect(&mut doc, S0, 1, 2, "51");
    assert_eq!(text(&doc, S0, 0, 0), "20");
}

#[test]
fn cross_sheet_references_recalculate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.xlsx");
    write(
        &path,
        vec![
            ("Data", vec![vec![Some(C::Num(3.0))]]),
            (
                "Calc",
                vec![vec![
                    Some(C::F("Data!A1*10", Some(30.0))),
                    Some(C::F("A1+1", Some(31.0))),
                ]],
            ),
        ],
    );
    let mut doc = open_ready(&path);
    assert_eq!(text(&doc, S1, 0, 1), "31");
    set(&mut doc, S0, 0, 0, "4");
    expect(&mut doc, S1, 0, 0, "40");
    expect(&mut doc, S1, 0, 1, "41");
}

#[test]
fn cached_values_are_shown_without_evaluation_until_an_input_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale.xlsx");
    // A1 = B1*2 cached as 99 (not what the formula gives), C1 has no cached value.
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::F("B1*2", Some(99.0))),
                    Some(C::Num(3.0)),
                    Some(C::F("B1+1", None)),
                ],
                vec![Some(C::Num(1.0))],
            ],
        )],
    );
    let doc = open(&path);
    wait_loaded(&doc);
    assert_eq!(text(&doc, S0, 0, 0), "99", "shown as cached at open");
    let mut doc2 = open_ready(&path);
    assert_eq!(
        text(&doc2, S0, 0, 0),
        "99",
        "registration evaluates nothing"
    );
    // A formula without a cached value is computed.
    expect(&mut doc2, S0, 0, 2, "4");
    // An edit that does not feed it leaves it alone (as Excel's recalc does).
    set(&mut doc2, S0, 1, 0, "2");
    wait(&mut doc2, "settled", |_| true);
    assert_eq!(text(&doc2, S0, 0, 0), "99");
    // Its input changes: recalculated.
    set(&mut doc2, S0, 0, 1, "4");
    expect(&mut doc2, S0, 0, 0, "8");
    expect(&mut doc2, S0, 0, 2, "5");
    drop(doc);
}

#[test]
fn undo_of_the_input_edit_restores_the_previous_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(dir.path(), "u.xlsx", &[(0, 1, "3"), (0, 0, "=B1*2")]);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 1, "5");
    expect(&mut doc, S0, 0, 0, "10");
    assert!(doc.undo());
    expect(&mut doc, S0, 0, 0, "6");
    assert!(doc.redo());
    expect(&mut doc, S0, 0, 0, "10");
}

#[test]
fn typing_over_a_stored_formula_and_undoing_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "o.xlsx",
        &[(0, 1, "3"), (0, 0, "=B1*2"), (0, 2, "=A1+1")],
    );
    let mut doc = open_ready(&path);
    // A value typed over the stored formula is what its readers see; the input no longer
    // drives it.
    set(&mut doc, S0, 0, 0, "100");
    expect(&mut doc, S0, 0, 2, "101");
    set(&mut doc, S0, 0, 1, "4");
    wait(&mut doc, "settled", |_| true);
    assert_eq!(text(&doc, S0, 0, 0), "100");
    assert_eq!(text(&doc, S0, 0, 2), "101");
    // Undo the B1 edit, then the override: the stored formula is back and live.
    assert!(doc.undo());
    assert!(doc.undo());
    expect(&mut doc, S0, 0, 0, "6");
    expect(&mut doc, S0, 0, 2, "7");
    set(&mut doc, S0, 0, 1, "8");
    expect(&mut doc, S0, 0, 0, "16");
    expect(&mut doc, S0, 0, 2, "17");
}

#[test]
fn insert_a_row_above_then_edit_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "ins.xlsx",
        &[
            (1, 1, "3"),
            (1, 0, "=B2*2"),
            (2, 0, "=A2+B2"),
            (3, 0, "=ROW()"),
        ],
    );
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 0, 1).unwrap();
    expect(&mut doc, S0, 2, 0, "6");
    expect(&mut doc, S0, 3, 0, "9");
    // Position-dependent formulas that moved are computed again.
    expect(&mut doc, S0, 4, 0, "5");
    assert_eq!(doc.grid(S0).edit_text(2, 0), "=B3*2");
    set(&mut doc, S0, 2, 1, "7");
    expect(&mut doc, S0, 2, 0, "14");
    expect(&mut doc, S0, 3, 0, "21");
    // Undo the edit and the insert: back where we were, still live.
    assert!(doc.undo());
    expect(&mut doc, S0, 2, 0, "6");
    assert!(doc.undo());
    expect(&mut doc, S0, 1, 0, "6");
    expect(&mut doc, S0, 3, 0, "4");
    set(&mut doc, S0, 1, 1, "10");
    expect(&mut doc, S0, 1, 0, "20");
    expect(&mut doc, S0, 2, 0, "30");
}

#[test]
fn delete_a_row_then_edit_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "del.xlsx",
        &[(0, 3, "x"), (2, 1, "3"), (2, 0, "=B3*2"), (3, 0, "=A3+1")],
    );
    let mut doc = open_ready(&path);
    doc.delete_rows(S0, 0, 1).unwrap();
    expect(&mut doc, S0, 1, 0, "6");
    set(&mut doc, S0, 1, 1, "4");
    expect(&mut doc, S0, 1, 0, "8");
    expect(&mut doc, S0, 2, 0, "9");
}

#[test]
fn stored_dynamic_array_respills_grows_and_shrinks() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "seq.xlsx",
        &[(0, 1, "3"), (0, 0, "=SEQUENCE(B1)"), (0, 2, "=SUM(A1:A10)")],
    );
    let mut doc = open_ready(&path);
    let col_a = |d: &Document| -> Vec<String> { (0..5).map(|r| text(d, S0, r, 0)).collect() };
    assert_eq!(col_a(&doc), ["1", "2", "3", "", ""]);
    assert_eq!(doc.grid(S0).edit_text(1, 0), "=SEQUENCE(B1)");
    // Grow from 3 to 4: no #SPILL! from its own cached cells.
    set(&mut doc, S0, 0, 1, "4");
    expect(&mut doc, S0, 3, 0, "4");
    assert_eq!(col_a(&doc), ["1", "2", "3", "4", ""]);
    expect(&mut doc, S0, 0, 2, "10");
    // Shrink from 4 to 2: the freed cells (including cells cached in the file) are empty.
    set(&mut doc, S0, 0, 1, "2");
    expect(&mut doc, S0, 2, 0, "");
    assert_eq!(col_a(&doc), ["1", "2", "", "", ""]);
    expect(&mut doc, S0, 0, 2, "3");
    // A freed cell is not data any more: a formula reading it sees it empty.
    set(&mut doc, S0, 5, 2, "=COUNTA(A1:A5)");
    expect(&mut doc, S0, 5, 2, "2");
    // Undo the shrink: grows back.
    assert!(doc.undo());
    assert!(doc.undo());
    expect(&mut doc, S0, 3, 0, "4");
    assert_eq!(col_a(&doc), ["1", "2", "3", "4", ""]);
    // Typing into the spill blocks it; clearing that unblocks it.
    set(&mut doc, S0, 1, 0, "x");
    expect(&mut doc, S0, 0, 0, "#SPILL!");
    assert!(doc.undo());
    expect(&mut doc, S0, 0, 0, "1");
    assert_eq!(col_a(&doc), ["1", "2", "3", "4", ""]);
}

#[test]
fn stored_dynamic_array_saves_its_current_spill() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "s1.xlsx",
        &[(0, 1, "4"), (0, 0, "=SEQUENCE(B1)")],
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 1, "2");
    expect(&mut doc, S0, 2, 0, "");
    let out = dir.path().join("s2.xlsx");
    save_xlsx(&mut doc, &out);
    // Re-opened: the shrunk spill, still a live dynamic array.
    let a = array_in(&out, 0, 0).expect("still an array formula");
    assert!(a.dynamic && (a.last_row, a.last_col) == (1, 0), "{a:?}");
    let mut doc2 = open_ready(&out);
    let col_a = |d: &Document| -> Vec<String> { (0..5).map(|r| text(d, S0, r, 0)).collect() };
    assert_eq!(col_a(&doc2), ["1", "2", "", "", ""]);
    set(&mut doc2, S0, 0, 1, "3");
    expect(&mut doc2, S0, 2, 0, "3");
    // The saved document (re-targeted at the new file) is live too.
    set(&mut doc, S0, 0, 1, "5");
    expect(&mut doc, S0, 4, 0, "5");
}

#[test]
fn legacy_array_formula_recalculates_over_its_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cse.xlsx");
    // {=A1:A3*10} entered over B1:B3, and a single-cell {=SUM(A1:A3*A1:A3)} in C1.
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::Num(1.0)),
                    Some(C::A("A1:A3*10", 10.0, (2, 1), false)),
                    Some(C::A("SUM(A1:A3*A1:A3)", 14.0, (0, 2), false)),
                ],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
            ],
        )],
    );
    let mut doc = open_ready(&path);
    assert_eq!(text(&doc, S0, 2, 1), "30");
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 1, 1, "50");
    assert_eq!(text(&doc, S0, 0, 1), "10");
    assert_eq!(text(&doc, S0, 2, 1), "30");
    expect(&mut doc, S0, 0, 2, "35");
    // Saved back as a legacy array formula.
    let out = dir.path().join("cse2.xlsx");
    save_xlsx(&mut doc, &out);
    let a = array_in(&out, 0, 1).expect("still an array formula");
    assert!(!a.dynamic && (a.last_row, a.last_col) == (2, 1), "{a:?}");
    // The single-cell {=SUM(A1:A3*A1:A3)} stays an array formula too: written as a plain
    // formula it would be evaluated with implicit intersection by Excel (found by the
    // LibreOffice interop harness, scripts/interop).
    let single = array_in(&out, 0, 2).expect("single-cell array formula kept");
    assert!(
        !single.dynamic && (single.last_row, single.last_col) == (0, 2),
        "{single:?}"
    );
    let mut doc2 = open_ready(&out);
    assert_eq!(text(&doc2, S0, 1, 1), "50");
    set(&mut doc2, S0, 2, 0, "4");
    expect(&mut doc2, S0, 2, 1, "40");
}

#[test]
fn typed_formulas_that_need_array_evaluation_save_as_single_cell_dynamic_arrays() {
    // Excel 365 stores `=SUM(A1:A3*B1:B3)` as a dynamic array (`cm="1"`); as a plain formula
    // Excel and LibreOffice would apply implicit intersection (A1*B1). Found by the interop
    // harness (scripts/interop).
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "dyn1.xlsx",
        &[
            (0, 0, "1"),
            (1, 0, "2"),
            (2, 0, "3"),
            (0, 1, "10"),
            (1, 1, "20"),
            (2, 1, "30"),
            (0, 2, "=SUM(A1:A3*B1:B3)"),
            (1, 2, "=SUM(A1:A3)"),
            (2, 2, "=A1*B1"),
            (3, 2, "=SUMPRODUCT(A1:A3,B1:B3)"),
            (4, 2, "=MAX(IF(A1:A3>1,B1:B3))"),
        ],
    );
    let mut doc = open_ready(&path);
    expect(&mut doc, S0, 0, 2, "140");
    expect(&mut doc, S0, 4, 2, "30");
    let a = array_in(&path, 0, 2).expect("range arithmetic is stored as an array formula");
    assert!(a.dynamic && (a.last_row, a.last_col) == (0, 2), "{a:?}");
    assert!(
        array_in(&path, 4, 2).is_some(),
        "array evaluation inside IF"
    );
    for row in [1, 2, 3] {
        assert!(
            array_in(&path, row, 2).is_none(),
            "row {row} is a plain formula"
        );
    }
    // Round trip: still an array after loading and saving again, still 140 after an edit.
    set(&mut doc, S0, 0, 0, "4");
    expect(&mut doc, S0, 0, 2, "170");
    let out = dir.path().join("dyn2.xlsx");
    save_xlsx(&mut doc, &out);
    assert!(array_in(&out, 0, 2).is_some_and(|a| a.dynamic));
    assert!(array_in(&out, 1, 2).is_none());
}

#[test]
fn range_returning_functions_in_scalar_position_save_as_arrays() {
    // Implicit intersection would turn each of these into #VALUE! (or A1*2) elsewhere.
    let dir = tempfile::tempdir().unwrap();
    let formulas = [
        "=SUM(OFFSET(A1,0,0,3,1)*2)",
        "=SUM(INDIRECT(\"A1:A3\")*2)",
        "=SUM(INDEX(A1:B3,0,1)*2)",
        "=SUM(IF(A1>0,A1:A3)*2)",
        "=SUM(CHOOSE(1,A1:A3)*2)",
        "=SUM(IFERROR(A1:A3,0)*2)",
    ];
    let mut cells = vec![(0, 0, "1"), (1, 0, "2"), (2, 0, "3")];
    for (i, f) in formulas.iter().enumerate() {
        cells.push((i as u64, 3, f));
    }
    cells.push((7, 3, "=SUM(IF(A1>0,1,2)*2)"));
    let path = book(dir.path(), "ranges.xlsx", &cells);
    for (i, f) in formulas.iter().enumerate() {
        assert!(
            array_in(&path, i as u64, 3).is_some_and(|a| a.dynamic),
            "{f} must be stored as an array formula"
        );
    }
    assert!(array_in(&path, 7, 3).is_none(), "scalar IF stays plain");
}

/// {=A1:A3*10} over B1:B3, single-cell legacy {=SUM(A1:A3*A1:A3)} in C1 and a single-cell
/// dynamic array SUM(A1:A3) in D1 (with the legacy-array kinds the file carries).
fn array_kinds_source(path: &Path) {
    write(
        path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::Num(1.0)),
                    Some(C::A("A1:A3*10", 10.0, (2, 1), false)),
                    Some(C::A("SUM(A1:A3*A1:A3)", 14.0, (0, 2), false)),
                    Some(C::A("SUM(A1:A3)", 6.0, (0, 3), true)),
                ],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
            ],
        )],
    );
}

/// Array info of the three arrays of [`array_kinds_source`] at their (row, col) shifted by
/// (dr, dc): (multi-cell legacy, single legacy, single dynamic).
fn assert_array_kinds(path: &Path, dr: u64, dc: Col) {
    let a = array_in(path, dr, 1 + dc).expect("multi-cell legacy array kept");
    assert!(
        !a.dynamic && (a.last_row, a.last_col) == (2 + dr, 1 + dc),
        "{a:?}"
    );
    let b = array_in(path, dr, 2 + dc).expect("single-cell legacy array kept");
    assert!(
        !b.dynamic && (b.last_row, b.last_col) == (dr, 2 + dc),
        "{b:?}"
    );
    let c = array_in(path, dr, 3 + dc).expect("single-cell dynamic array kept");
    assert!(
        c.dynamic && (c.last_row, c.last_col) == (dr, 3 + dc),
        "{c:?}"
    );
}

#[test]
fn array_kinds_survive_row_and_column_inserts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kinds.xlsx");
    array_kinds_source(&path);
    let plain = dir.path().join("kinds0.xlsx");
    let mut doc = open_ready(&path);
    save_xlsx(&mut doc, &plain);
    assert_array_kinds(&plain, 0, 0);
    // Rows inserted above: everything moves down.
    doc.insert_rows(S0, 0, 2).unwrap();
    wait(&mut doc, "recalculated", |_| true);
    let out = dir.path().join("kinds-rows.xlsx");
    save_xlsx(&mut doc, &out);
    assert_array_kinds(&out, 2, 0);
    // Columns inserted to the left: everything moves right.
    doc.insert_cols(S0, 0, 1).unwrap();
    wait(&mut doc, "recalculated", |_| true);
    let out = dir.path().join("kinds-cols.xlsx");
    save_xlsx(&mut doc, &out);
    assert_array_kinds(&out, 2, 1);
    // Undo restores the file's own arrays.
    let mut fresh = open_ready(&path);
    fresh.insert_rows(S0, 0, 2).unwrap();
    wait(&mut fresh, "recalculated", |_| true);
    assert!(fresh.undo());
    wait(&mut fresh, "recalculated", |_| true);
    let out = dir.path().join("kinds-undo.xlsx");
    save_xlsx(&mut fresh, &out);
    assert_array_kinds(&out, 0, 0);
}

#[test]
fn part_of_a_multi_cell_legacy_array_cannot_be_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    let one = |r, c| vg_core::CellRange {
        r0: r,
        c0: c,
        r1: r,
        c1: c,
    };
    // Typing into, clearing or pasting over a member is refused with Excel's message.
    let err = doc.set_cell(S0, 1, 1, "5").unwrap_err();
    assert!(matches!(err, vg_doc::DocError::PartOfArray), "{err:?}");
    assert_eq!(err.to_string(), "You can't change part of an array.");
    assert!(
        doc.set_cell(S0, 0, 1, "5").is_err(),
        "the anchor is part of it too"
    );
    assert!(doc.clear_range(S0, one(2, 1)).is_err());
    assert!(doc.paste_tsv(S0, (1, 1), "7\n8").is_err());
    assert!(
        doc.paste_tsv(S0, (0, 0), "1\t2\n3\t4").is_err(),
        "a paste that covers only part of the array"
    );
    assert_eq!(text(&doc, S0, 1, 1), "20", "nothing was changed");
    assert!(!doc.is_dirty());
    // Single-cell arrays (legacy or dynamic) can be typed over.
    doc.set_cell(S0, 0, 2, "9").unwrap();
    doc.set_cell(S0, 0, 3, "8").unwrap();
    // The whole array can be cleared or overwritten.
    doc.clear_range(
        S0,
        vg_core::CellRange {
            r0: 0,
            c0: 1,
            r1: 2,
            c1: 1,
        },
    )
    .unwrap();
    assert_eq!(text(&doc, S0, 1, 1), "");
    let mut doc2 = open_ready(&path);
    doc2.paste_tsv(S0, (0, 1), "1\n2\n3").unwrap();
    assert_eq!(text(&doc2, S0, 1, 1), "2");
}

fn range(r0: u64, c0: Col, r1: u64, c1: Col) -> vg_core::CellRange {
    vg_core::CellRange { r0, c0, r1, c1 }
}

fn is_part_of_array<T: std::fmt::Debug>(r: Result<T, vg_doc::DocError>) -> bool {
    matches!(r, Err(vg_doc::DocError::PartOfArray))
}

#[test]
fn filling_into_part_of_a_legacy_array_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fill.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    // Ctrl+D / Ctrl+R / the fill handle write into B2 (and C-column cells) of {=A1:A3*10}.
    assert!(is_part_of_array(doc.fill_down(S0, range(0, 1, 1, 1))));
    assert!(is_part_of_array(doc.fill_copy(
        S0,
        range(1, 1, 1, 1),
        vg_doc::FillDir::Down
    )));
    assert!(is_part_of_array(doc.fill_right(S0, range(0, 0, 0, 1))));
    assert!(is_part_of_array(doc.fill_series(
        S0,
        range(1, 0, 1, 0),
        range(1, 0, 1, 2),
        vg_doc::FillMode::Copy
    )));
    assert!(!doc.is_dirty(), "nothing was written");
    // Filling over the whole array (column B of rows 1..3) is allowed.
    doc.fill_right(S0, range(0, 0, 2, 1)).unwrap();
}

#[test]
fn cutting_or_pasting_over_part_of_a_legacy_array_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    assert!(is_part_of_array(doc.cut(S0, range(1, 1, 1, 1))), "a member");
    assert!(
        is_part_of_array(doc.cut(S0, range(0, 0, 1, 1))),
        "half of it"
    );
    // Pasting a copy over a member.
    let clip = doc.copy(S0, range(0, 0, 0, 0)).unwrap();
    assert!(is_part_of_array(doc.paste(
        S0,
        range(1, 1, 1, 1),
        &clip,
        vg_doc::PasteMode::All
    )));
    // Moving cells over a member.
    let cut = doc.cut(S0, range(1, 0, 1, 0)).unwrap();
    assert!(is_part_of_array(doc.paste(
        S0,
        range(2, 1, 2, 1),
        &cut,
        vg_doc::PasteMode::All
    )));
    // The whole array can be cut.
    doc.cut(S0, range(0, 1, 2, 1)).unwrap();
}

#[test]
fn inserting_or_deleting_through_a_legacy_array_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.xlsx");
    // {=A1:B2*10} over C1:D2 (rows 0..1, columns 2..3) and a cell below it.
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::Num(1.0)),
                    Some(C::Num(2.0)),
                    Some(C::A("A1:B2*10", 10.0, (1, 3), false)),
                    Some(C::Num(20.0)),
                ],
                vec![
                    Some(C::Num(3.0)),
                    Some(C::Num(4.0)),
                    Some(C::Num(30.0)),
                    Some(C::Num(40.0)),
                ],
                vec![Some(C::Num(5.0))],
            ],
        )],
    );
    let mut doc = open_ready(&path);
    // Inside the array: one row / column in the middle.
    assert!(is_part_of_array(doc.insert_rows(S0, 1, 1)));
    assert!(is_part_of_array(doc.insert_cols(S0, 3, 1)));
    // Through part of it.
    assert!(is_part_of_array(doc.delete_rows(S0, 1, 1)));
    assert!(is_part_of_array(doc.delete_rows(S0, 1, 2)));
    assert!(is_part_of_array(doc.delete_cols(S0, 3, 1)));
    assert!(is_part_of_array(doc.delete_cols(S0, 0, 3)));
    assert!(!doc.is_dirty(), "nothing changed");
    // Beside it, and around it, everything is allowed.
    doc.insert_rows(S0, 0, 1).unwrap(); // above
    doc.insert_rows(S0, 3, 1).unwrap(); // between the array's last row and the next
    doc.insert_cols(S0, 2, 1).unwrap(); // left of it
    doc.delete_rows(S0, 4, 1).unwrap(); // a row below it
                                        // Deleting all of it (its rows) is allowed.
    doc.delete_rows(S0, 1, 2).unwrap();
}

#[test]
fn edits_before_the_formulas_are_registered_are_guarded_too() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("early-array.xlsx");
    array_kinds_source(&path);
    let mut doc = open(&path);
    // Loaded, but not polled: the file's arrays have not been registered or published.
    wait_loaded(&doc);
    assert!(!doc.source_formulas_ready());
    assert!(is_part_of_array(doc.set_cell(S0, 1, 1, "5")));
    assert!(is_part_of_array(doc.insert_rows(S0, 1, 1)));
    assert!(is_part_of_array(doc.clear_range(S0, range(2, 1, 2, 1))));
    assert!(is_part_of_array(doc.paste_tsv(S0, (1, 1), "7")));
    assert!(!doc.is_dirty());
    // And a cell outside the array is not blocked.
    doc.set_cell(S0, 5, 5, "1").unwrap();
}

#[test]
fn replace_keeps_single_cell_legacy_arrays_and_guards_multi_cell_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replace.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    let q = |text: &str| vg_doc::FindQuery::new(text, vg_doc::FindScope::Sheet(S0));
    // The anchor of {=A1:A3*10} (B1:B3) is part of a multi-cell array.
    assert!(is_part_of_array(doc.replace_one(
        &q("A1:A3"),
        "A1:A2",
        (S0, 0, 1)
    )));
    // replace_all skips it (and counts it) while changing the single-cell array in C1.
    let id = doc.replace_all(q("A1:A3"), "A1:A2");
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    expect(&mut doc, S0, 0, 2, "5");
    assert_eq!(formula_text(&doc, 0, 1), "=A1:A3*10", "B1 untouched");
    // One-by-one on the single-cell legacy array in C1.
    assert!(doc
        .replace_one(&q("A1:A2*A1:A2"), "A1:A3*2", (S0, 0, 2))
        .unwrap());
    expect(&mut doc, S0, 0, 2, "12");
    let out = dir.path().join("replace-out.xlsx");
    save_xlsx(&mut doc, &out);
    let c = array_in(&out, 0, 2).expect("still an array formula");
    assert!(!c.dynamic, "stays a legacy array: {c:?}");
    let b = array_in(&out, 0, 1).expect("the multi-cell array is intact");
    assert!(!b.dynamic && (b.last_row, b.last_col) == (2, 1), "{b:?}");
}

#[test]
fn copy_and_cut_paste_of_a_whole_legacy_array_keep_its_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("move.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    // Copy {=A1:A3*10} (B1:B3) and paste it at F1 (column index 5).
    let clip = doc.copy(S0, range(0, 1, 2, 1)).unwrap();
    doc.paste(S0, range(0, 5, 0, 5), &clip, vg_doc::PasteMode::All)
        .unwrap();
    // A copy shifts relative references: the array now reads E1:E3 (empty).
    wait(&mut doc, "pasted", |_| true);
    assert_eq!(
        formula_text(&doc, 2, 5),
        "=E1:E3*10",
        "all of F1:F3 is the array"
    );
    expect(&mut doc, S0, 2, 5, "0");
    let out = dir.path().join("copied.xlsx");
    save_xlsx(&mut doc, &out);
    assert!(
        array_in(&out, 0, 1).is_some_and(|a| !a.dynamic),
        "original kept"
    );
    let a = array_in(&out, 0, 5).expect("the copy is an array formula");
    assert!(!a.dynamic && (a.last_row, a.last_col) == (2, 5), "{a:?}");
    // Cut it from B1:B3 and move it to H1 (column index 7).
    let cut = doc.cut(S0, range(0, 1, 2, 1)).unwrap();
    doc.paste(S0, range(0, 7, 0, 7), &cut, vg_doc::PasteMode::All)
        .unwrap();
    expect(&mut doc, S0, 1, 7, "20");
    let out = dir.path().join("moved.xlsx");
    save_xlsx(&mut doc, &out);
    assert!(array_in(&out, 0, 1).is_none(), "the source is gone");
    let a = array_in(&out, 0, 7).expect("the moved array is an array formula");
    assert!(!a.dynamic && (a.last_row, a.last_col) == (2, 7), "{a:?}");
    let again = open_ready(&out);
    assert_eq!(text(&again, S0, 2, 7), "30");
}

#[test]
fn the_array_guard_holds_right_after_a_structural_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guard-after-insert.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 0, 2).unwrap();
    // No poll yet: the published spill anchors are stale. B2 of the array is now B4.
    assert!(is_part_of_array(doc.set_cell(S0, 3, 1, "5")));
    assert!(is_part_of_array(doc.clear_range(S0, range(4, 1, 4, 1))));
    doc.insert_cols(S0, 0, 1).unwrap();
    assert!(
        is_part_of_array(doc.set_cell(S0, 3, 2, "5")),
        "after a column insert too"
    );
    assert!(is_part_of_array(doc.delete_rows(S0, 3, 1)));
    // Outside the array nothing is blocked.
    doc.set_cell(S0, 0, 0, "1").unwrap();
}

/// The file is still being read (the array is at its top, many rows follow): what the guard and
/// a cut know of the array must not wait for the end of it.
#[test]
fn arrays_are_known_while_the_file_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loading.xlsx");
    let mut rows = vec![
        vec![
            Some(C::Num(1.0)),
            Some(C::A("A1:A3*10", 10.0, (2, 1), false)),
        ],
        vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
        vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
    ];
    rows.extend((0..150_000).map(|i| vec![Some(C::Num(f64::from(i)))]));
    write(&path, vec![("S", rows)]);
    let mut doc = Document::open(&path, Arc::new(NoopNotifier)).unwrap();
    let t0 = std::time::Instant::now();
    while formula_text(&doc, 0, 1) != "=A1:A3*10" {
        assert!(t0.elapsed().as_secs() < 60, "the formula never showed");
        std::thread::yield_now();
    }
    assert!(is_part_of_array(doc.set_cell(S0, 1, 1, "5")));
    let cut = doc.cut(S0, range(0, 1, 2, 1)).unwrap();
    doc.paste(S0, range(0, 7, 0, 7), &cut, vg_doc::PasteMode::All)
        .unwrap();
    expect(&mut doc, S0, 1, 7, "20");
    let out = dir.path().join("moved.xlsx");
    save_xlsx(&mut doc, &out);
    let a = array_in(&out, 0, 7).expect("the moved array is an array formula");
    assert!(!a.dynamic && (a.last_row, a.last_col) == (2, 7), "{a:?}");
}

#[test]
fn paste_values_of_a_copied_array_keeps_every_cell() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("values.xlsx");
    array_kinds_source(&path);
    let mut doc = open_ready(&path);
    // {=A1:A3*10} (B1:B3), pasted as values at F1: three constants, no formula.
    let clip = doc.copy(S0, range(0, 1, 2, 1)).unwrap();
    doc.paste(S0, range(0, 5, 0, 5), &clip, vg_doc::PasteMode::Values)
        .unwrap();
    wait(&mut doc, "pasted", |_| true);
    for (r, want) in [(0, "10"), (1, "20"), (2, "30")] {
        assert_eq!(text(&doc, S0, r, 5), want);
        assert_eq!(formula_text(&doc, r, 5), want, "a constant, not a formula");
    }
    // Values of a dynamic spill: the same.
    set(&mut doc, S0, 0, 8, "=SEQUENCE(3)");
    wait(&mut doc, "spilled", |_| true);
    let clip = doc.copy(S0, range(0, 8, 2, 8)).unwrap();
    doc.paste(S0, range(0, 10, 0, 10), &clip, vg_doc::PasteMode::Values)
        .unwrap();
    wait(&mut doc, "pasted", |_| true);
    for (r, want) in [(0, "1"), (1, "2"), (2, "3")] {
        assert_eq!(text(&doc, S0, r, 10), want);
    }
}

#[test]
fn single_cell_dynamic_array_from_a_file_stays_an_array_on_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dyn-in.xlsx");
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::Num(1.0)),
                    Some(C::A("SUM(A1:A3*2)", 12.0, (0, 1), true)),
                ],
                vec![Some(C::Num(2.0))],
                vec![Some(C::Num(3.0))],
            ],
        )],
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 0, 1, "18");
    let out = dir.path().join("dyn-out.xlsx");
    save_xlsx(&mut doc, &out);
    let a = array_in(&out, 0, 1).expect("still an array formula");
    assert!(a.dynamic && (a.last_row, a.last_col) == (0, 1), "{a:?}");
}

#[test]
fn edits_made_while_loading_reach_formulas_registered_later() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(dir.path(), "early.xlsx", &[(0, 1, "3"), (0, 0, "=B1*2")]);
    let mut doc = open(&path);
    // Wait for the sheet to load WITHOUT polling: registration (started by `poll`) has not
    // begun, so the formula is registered after the edit, with a stale cached value.
    wait_loaded(&doc);
    assert!(!doc.source_formulas_ready());
    set(&mut doc, S0, 0, 1, "21");
    expect(&mut doc, S0, 0, 0, "42");
    assert!(doc.source_formulas_ready());
    set(&mut doc, S0, 0, 1, "1");
    expect(&mut doc, S0, 0, 0, "2");
}

#[test]
fn volatile_stored_formulas_recalc_on_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vol.xlsx");
    write(
        &path,
        vec![(
            "S",
            vec![vec![
                Some(C::F("INDIRECT(\"B1\")*2", Some(-1.0))),
                Some(C::Num(3.0)),
            ]],
        )],
    );
    let mut doc = open_ready(&path);
    // Cached until something triggers a recalculation.
    assert_eq!(text(&doc, S0, 0, 0), "-1");
    set(&mut doc, S0, 5, 5, "1");
    expect(&mut doc, S0, 0, 0, "6");
    set(&mut doc, S0, 0, 1, "4");
    expect(&mut doc, S0, 0, 0, "8");
}

#[test]
fn sort_and_save_see_recalculated_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(dir.path(), "v.xlsx", &[(0, 1, "3"), (0, 0, "=B1*2")]);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 1, "50");
    expect(&mut doc, S0, 0, 0, "100");
    let out = dir.path().join("v.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let csv = std::fs::read_to_string(&out).unwrap();
    assert!(csv.starts_with("100,50"), "{csv:?}");
}

#[test]
fn stored_dynamic_array_after_inserting_rows_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(
        dir.path(),
        "ins_seq.xlsx",
        &[(0, 1, "3"), (0, 0, "=SEQUENCE(B1)")],
    );
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 0, 1).unwrap();
    doc.insert_cols(S0, 0, 1).unwrap();
    let col_b = |d: &Document| -> Vec<String> { (0..6).map(|r| text(d, S0, r, 1)).collect() };
    expect(&mut doc, S0, 3, 1, "3");
    assert_eq!(col_b(&doc), ["", "1", "2", "3", "", ""]);
    assert_eq!(doc.grid(S0).edit_text(1, 1), "=SEQUENCE(C2)");
    set(&mut doc, S0, 1, 2, "4");
    expect(&mut doc, S0, 4, 1, "4");
    assert_eq!(col_b(&doc), ["", "1", "2", "3", "4", ""]);
    set(&mut doc, S0, 1, 2, "1");
    expect(&mut doc, S0, 2, 1, "");
    assert_eq!(col_b(&doc), ["", "1", "", "", "", ""]);
    // Nothing of the old spill shows anywhere.
    for r in 0..6 {
        assert_eq!(text(&doc, S0, r, 0), "", "row {r}");
    }
}

#[test]
fn save_right_after_an_edit_writes_every_recalculated_value() {
    // A long chain A2 = A1+1, ...: the save starts while the edit's recalculation runs, and
    // must publish the changes of every slice (the worker's included) before writing.
    const N: usize = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chain.xlsx");
    let rows: Vec<Vec<Option<C>>> = (0..N)
        .map(|r| {
            vec![Some(if r == 0 {
                C::Num(1.0)
            } else {
                let t: &'static str = Box::leak(format!("A{r}+1").into_boxed_str());
                C::F(t, Some(r as f64 + 1.0))
            })]
        })
        .collect();
    write(&path, vec![("S", rows)]);
    let mut doc = open_ready(&path);
    assert_eq!(text(&doc, S0, N as u64 - 1, 0), N.to_string());
    set(&mut doc, S0, 0, 0, "1001");
    let out = dir.path().join("chain.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let csv = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), N);
    for (i, l) in lines.iter().enumerate() {
        assert_eq!(*l, (1001 + i).to_string(), "row {i}");
    }
    expect(&mut doc, S0, N as u64 - 1, 0, &(1000 + N).to_string());
}

// ------------------------------------------------------------------ structural edits and
// formulas whose text does not change but whose ranges' contents move

#[test]
fn whole_column_readers_recalculate_after_deleting_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wc.xlsx");
    write(
        &path,
        vec![
            (
                "S",
                vec![
                    vec![Some(C::Num(1.0)), Some(C::F("SUM(A:A)", Some(7.0)))],
                    vec![Some(C::Num(2.0)), Some(C::F("INDEX(A:A,2)", Some(2.0)))],
                    vec![Some(C::Num(4.0))],
                ],
            ),
            ("T", vec![vec![Some(C::F("SUM(S!A:A)", Some(7.0)))]]),
        ],
    );
    let mut doc = open_ready(&path);
    doc.delete_rows(S0, 1, 1).unwrap();
    expect(&mut doc, S0, 0, 1, "5");
    expect(&mut doc, S1, 0, 0, "5");
    // Undo brings the row (and the old sums) back; redo deletes it again.
    assert!(doc.undo());
    expect(&mut doc, S0, 0, 1, "7");
    expect(&mut doc, S1, 0, 0, "7");
    expect(&mut doc, S0, 1, 1, "2");
    assert!(doc.redo());
    expect(&mut doc, S0, 0, 1, "5");
    expect(&mut doc, S1, 0, 0, "5");
    // B2 (INDEX) was deleted with its row; a fresh reader of the moved column.
    set(&mut doc, S0, 3, 1, "=INDEX(A:A,2)");
    expect(&mut doc, S0, 3, 1, "4");
    // The saved file carries the recalculated values, not the old cached ones.
    let out = dir.path().join("wc2.xlsx");
    save_xlsx(&mut doc, &out);
    let d2 = open(&out);
    wait_loaded(&d2);
    // Cached values only (the reopened document is never polled, so nothing is evaluated);
    // a stale 7 would never turn into 5.
    let start = Instant::now();
    while text(&d2, S0, 0, 1) != "5" || text(&d2, S1, 0, 0) != "5" {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "saved values: {:?} {:?}",
            text(&d2, S0, 0, 1),
            text(&d2, S1, 0, 0)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn index_over_a_whole_column_after_inserting_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ix.xlsx");
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![Some(C::Num(1.0)), Some(C::F("INDEX(A:A,2)", Some(2.0)))],
                vec![Some(C::Num(2.0))],
                vec![Some(C::Num(4.0))],
            ],
        )],
    );
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 1, 1).unwrap();
    // A2 is the new empty row.
    expect(&mut doc, S0, 0, 1, "0");
    set(&mut doc, S0, 1, 0, "10");
    expect(&mut doc, S0, 0, 1, "10");
}

#[test]
fn whole_row_readers_recalculate_after_deleting_a_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wr.xlsx");
    write(
        &path,
        vec![(
            "S",
            vec![
                vec![Some(C::Num(1.0)), Some(C::Num(2.0)), Some(C::Num(4.0))],
                vec![Some(C::F("SUM(1:1)", Some(7.0)))],
            ],
        )],
    );
    let mut doc = open_ready(&path);
    doc.delete_cols(S0, 1, 1).unwrap();
    expect(&mut doc, S0, 1, 0, "5");
}

// ------------------------------------------------------------------ formulas the engine
// cannot calculate keep their cached values

/// Waits for a recalculation the last edit may have started, then for it to finish.
fn settle(doc: &mut Document) {
    for _ in 0..10 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait(doc, "settled", |_| true);
}

#[test]
fn unsupported_stored_formulas_keep_their_cached_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsupported.xlsx");
    let names = [vg_core::DefinedName {
        name: "Rate".into(),
        refers_to: "S!$C$1".into(),
        scope: None,
        hidden: false,
    }];
    write_named(
        &path,
        vec![
            (
                "S",
                vec![
                    vec![
                        Some(C::F("B1*NoSuchName", Some(30.0))),
                        Some(C::Num(3.0)),
                        Some(C::Num(10.0)),
                    ],
                    vec![Some(C::F(
                        "LEN(WEBSERVICE(\"http://x/\"&B1))+B1",
                        Some(5.0),
                    ))],
                    vec![Some(C::F("SUM([1]T!C1)+B1", Some(16.0)))],
                    vec![Some(C::F("GETPIVOTDATA(\"x\",B1)", Some(7.0)))],
                    // Supported: LET names are not defined names.
                    vec![Some(C::F("_xlfn.LET(_xlpm.x,B1,_xlpm.x*2)", Some(6.0)))],
                    // No cached value and unsupported: stays empty, not #NAME?.
                    vec![Some(C::F("B1*NoSuchName", None))],
                    // A dynamic array with an undefined name keeps its cached spill.
                    vec![Some(C::A("B1*{1;2}*NoSuchName", 30.0, (7, 0), true))],
                    vec![Some(C::Num(60.0))],
                ],
            ),
            ("T", vec![vec![None, None, Some(C::Num(3.0))]]),
        ],
        &names,
    );
    let mut doc = open_ready(&path);
    let col_a = |d: &Document| -> Vec<String> { (0..8).map(|r| text(d, S0, r, 0)).collect() };
    let before = ["30", "5", "16", "7", "6", "", "30", "60"];
    assert_eq!(col_a(&doc), before);
    set(&mut doc, S0, 0, 1, "4");
    expect(&mut doc, S0, 4, 0, "8");
    settle(&mut doc);
    let mut after = before;
    after[4] = "8";
    assert_eq!(col_a(&doc), after);
    let msgs = doc.formulas_not_recalculated();
    let joined = msgs.join("\n");
    assert!(
        joined.contains("S: 3 formulas use undefined or circular names"),
        "{joined}"
    );
    assert!(
        joined.contains("S: 2 formulas use unsupported functions"),
        "{joined}"
    );
    assert!(joined.contains("S: 1 formula uses external"), "{joined}");
    // Editing a cell they read does not change them either (no #NAME?).
    set(&mut doc, S0, 0, 2, "20");
    settle(&mut doc);
    assert_eq!(col_a(&doc), after);
}

#[test]
fn unsupported_stored_formulas_survive_structural_edits_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsupported2.xlsx");
    let names = [vg_core::DefinedName {
        name: "Rate".into(),
        refers_to: "S!$C$1".into(),
        scope: None,
        hidden: false,
    }];
    write_named(
        &path,
        vec![(
            "S",
            vec![
                vec![None, Some(C::Num(3.0)), Some(C::Num(10.0))],
                vec![Some(C::F("$B$1*NoSuchName", Some(30.0)))],
            ],
        )],
        &names,
    );
    let mut doc = open_ready(&path);
    // A column inserted far right: the formula's text does not change.
    doc.insert_cols(S0, 10, 1).unwrap();
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 1, 0), "30");
    // Typed over and undone: the stored formula shows its cached value again.
    set(&mut doc, S0, 1, 0, "1");
    expect(&mut doc, S0, 1, 0, "1");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 1, 0), "30");
    set(&mut doc, S0, 0, 1, "4");
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 1, 0), "30");
}

#[test]
fn registration_never_feeds_the_engine_of_a_retargeted_document() {
    // Save-as CSV while the stored formulas are still being registered: the document now
    // shows the CSV (no formulas). The registration of the XLSX must stop rather than put
    // its formulas into the new engine (they would recalculate CSV cells on edits).
    const N: usize = 60_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.xlsx");
    let rows: Vec<Vec<Option<C>>> = (0..N)
        .map(|r| {
            let t: &'static str = Box::leak(format!("A{}*2", r + 1).into_boxed_str());
            vec![Some(C::Num(r as f64)), Some(C::F(t, Some(2.0 * r as f64)))]
        })
        .collect();
    write(&path, vec![("S", rows)]);
    let mut doc = open(&path);
    wait_loaded(&doc);
    doc.poll(); // starts the registration
    let out = dir.path().join("big.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let g = doc.grid(S0);
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
    // Give a stale registration every chance to run.
    for _ in 0..100 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(10));
    }
    for r in [0u64, 1, 2047, 2048, 30_000, (N - 1) as u64] {
        set(&mut doc, S0, r, 0, "1000");
    }
    settle(&mut doc);
    for r in [0u64, 1, 2047, 2048, 30_000, (N - 1) as u64] {
        assert_eq!(text(&doc, S0, r, 1), (2 * r).to_string(), "B{}", r + 1);
        assert_eq!(doc.grid(S0).edit_text(r, 1), (2 * r).to_string());
    }
}

// ------------------------------------------------------------------ workbook defined names

#[test]
fn stored_formulas_using_defined_names_recalculate_and_names_survive_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("names.xlsx");
    let names = [
        vg_core::DefinedName {
            name: "Rate".into(),
            refers_to: "S!$C$1".into(),
            scope: None,
            hidden: false,
        },
        vg_core::DefinedName {
            name: "Sales".into(),
            refers_to: "S!$B$1:$B$3".into(),
            scope: None,
            hidden: true,
        },
        // Sheet-scoped on T: shadows the workbook-scoped Rate there.
        vg_core::DefinedName {
            name: "rate".into(),
            refers_to: "T!$A$1".into(),
            scope: Some(S1),
            hidden: false,
        },
    ];
    write_named(
        &path,
        vec![
            (
                "S",
                vec![
                    vec![
                        Some(C::F("B1*Rate", Some(30.0))),
                        Some(C::Num(3.0)),
                        Some(C::Num(10.0)),
                    ],
                    vec![Some(C::F("SUM(Sales)", Some(6.0))), Some(C::Num(2.0))],
                    vec![Some(C::F("A1+1", Some(31.0))), Some(C::Num(1.0))],
                ],
            ),
            (
                "T",
                vec![vec![Some(C::Num(5.0)), Some(C::F("Rate*2", Some(10.0)))]],
            ),
        ],
        &names,
    );
    let mut doc = open_ready(&path);
    assert!(
        doc.formulas_not_recalculated().is_empty(),
        "{:?}",
        doc.formulas_not_recalculated()
    );
    assert_eq!(text(&doc, S0, 0, 0), "30");
    // The cell Rate points to.
    set(&mut doc, S0, 0, 2, "100");
    expect(&mut doc, S0, 0, 0, "300");
    expect(&mut doc, S0, 2, 0, "301");
    // A cell inside Sales.
    set(&mut doc, S0, 2, 1, "11");
    expect(&mut doc, S0, 1, 0, "16");
    // T's own Rate.
    set(&mut doc, S1, 0, 0, "7");
    expect(&mut doc, S1, 0, 1, "14");
    // A typed formula using a name.
    set(&mut doc, S0, 4, 0, "=Rate/4+SUM(Sales)");
    expect(&mut doc, S0, 4, 0, "41");
    // An unknown name typed by the user is #NAME?.
    set(&mut doc, S0, 5, 0, "=Nope*2");
    expect(&mut doc, S0, 5, 0, "#NAME?");
    // LET names shadow defined names.
    set(&mut doc, S0, 6, 0, "=LET(Rate,2,Rate*3)");
    expect(&mut doc, S0, 6, 0, "6");

    let out = dir.path().join("names-saved.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    assert_eq!(again.defined_names(), &names[..]);
    // Only the formula using an unknown name keeps its cached value.
    let msgs = again.formulas_not_recalculated();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(
        msgs[0].contains("S: 1 formula uses undefined or circular names"),
        "{msgs:?}"
    );
    assert_eq!(text(&again, S0, 5, 0), "#NAME?");
    assert_eq!(text(&again, S0, 0, 0), "300");
    assert_eq!(text(&again, S0, 4, 0), "41");
    set(&mut again, S0, 0, 2, "1");
    expect(&mut again, S0, 0, 0, "3");
    expect(&mut again, S0, 4, 0, "16.25");
}

// ------------------------------------------------------------------ 3D references

#[test]
fn stored_3d_references_recalculate_follow_edits_and_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("3d.xlsx");
    let names = [vg_core::DefinedName {
        name: "Quarter1".into(),
        refers_to: "Jan:Mar!$B$2".into(),
        scope: None,
        hidden: false,
    }];
    let month = |v: f64| {
        vec![
            vec![None, Some(C::Num(v * 10.0))],
            vec![None, Some(C::Num(v))],
        ]
    };
    write_named(
        &path,
        vec![
            ("Jan", month(1.0)),
            ("Feb", month(2.0)),
            ("Mar", month(4.0)),
            (
                "Sum",
                vec![
                    vec![Some(C::F("SUM(Jan:Mar!B2)", Some(7.0)))],
                    vec![Some(C::F("SUM('Jan:Mar'!B1:B2)", Some(77.0)))],
                    vec![Some(C::F("SUM(Quarter1)*2", Some(14.0)))],
                    vec![Some(C::F("AVERAGE(Feb:Mar!B2)", Some(3.0)))],
                    // Excel's results are kept until an input changes.
                    vec![Some(C::F("MAX(Jan:Mar!B2)", Some(-1.0)))],
                ],
            ),
        ],
        &names,
    );
    let sum = SheetId(3);
    let feb = SheetId(1);
    let mut doc = open_ready(&path);
    assert!(
        doc.formulas_not_recalculated().is_empty(),
        "{:?}",
        doc.formulas_not_recalculated()
    );
    assert_eq!(text(&doc, sum, 4, 0), "-1");
    // An input on the middle sheet.
    set(&mut doc, feb, 1, 1, "20");
    expect(&mut doc, sum, 0, 0, "25");
    expect(&mut doc, sum, 1, 0, "95");
    expect(&mut doc, sum, 2, 0, "50");
    expect(&mut doc, sum, 3, 0, "12");
    expect(&mut doc, sum, 4, 0, "20");
    // On the first and last sheets.
    set(&mut doc, SheetId(0), 0, 1, "0");
    expect(&mut doc, sum, 1, 0, "85");
    set(&mut doc, SheetId(2), 1, 1, "40");
    expect(&mut doc, sum, 0, 0, "61");
    // A typed 3D formula.
    set(&mut doc, sum, 5, 0, "=COUNT(Jan:Mar!A1:B2)+Jan:Mar!B2");
    expect(&mut doc, sum, 5, 0, "#VALUE!");
    set(&mut doc, sum, 5, 0, "=COUNT(Jan:Mar!A1:B2)");
    expect(&mut doc, sum, 5, 0, "6");
    // A row inserted on Feb above row 2: the references stay (as in Excel), Feb's 20 moves
    // to B3 and the readers are recalculated.
    doc.insert_rows(feb, 1, 1).unwrap();
    expect(&mut doc, sum, 0, 0, "41");
    expect(&mut doc, sum, 2, 0, "82");
    assert_eq!(doc.grid(sum).edit_text(0, 0), "=SUM(Jan:Mar!B2)");
    assert_eq!(doc.grid(sum).edit_text(1, 0), "=SUM('Jan:Mar'!B1:B2)");
    assert!(doc.undo());
    expect(&mut doc, sum, 0, 0, "61");

    let out = dir.path().join("3d-saved.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    assert!(again.formulas_not_recalculated().is_empty());
    assert_eq!(again.defined_names(), &names[..]);
    for (r, f, v) in [
        (0, "=SUM(Jan:Mar!B2)", "61"),
        (1, "=SUM('Jan:Mar'!B1:B2)", "121"),
        (2, "=SUM(Quarter1)*2", "122"),
        (5, "=COUNT(Jan:Mar!A1:B2)", "6"),
    ] {
        assert_eq!(again.grid(sum).edit_text(r, 0), f);
        assert_eq!(text(&again, sum, r, 0), v, "row {r}");
    }
    set(&mut again, feb, 1, 1, "0");
    expect(&mut again, sum, 0, 0, "41");
}

#[test]
fn undo_and_redo_of_structural_edits_under_3d_readers_recalculate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("3d-undo.xlsx");
    let month = |b2: f64, b3: f64| {
        vec![
            vec![None],
            vec![None, Some(C::Num(b2))],
            vec![None, Some(C::Num(b3))],
        ]
    };
    write(
        &path,
        vec![
            ("Jan", month(1.0, 0.0)),
            ("Feb", month(2.0, 8.0)),
            ("Mar", month(4.0, 0.0)),
            (
                "Sum",
                vec![
                    vec![Some(C::F("SUM(Jan:Mar!B2)", Some(7.0)))],
                    vec![Some(C::F("MAX(Jan:Mar!$B$2)*10", Some(40.0)))],
                ],
            ),
        ],
    );
    let (feb, sum) = (SheetId(1), SheetId(3));
    let mut doc = open_ready(&path);
    // A typed reader too (evaluated, not cached).
    set(&mut doc, sum, 2, 0, "=PRODUCT(Jan:Mar!B2)");
    expect(&mut doc, sum, 2, 0, "8");
    let check = |doc: &mut Document, a1: &str, a2: &str, a3: &str| {
        expect(doc, sum, 0, 0, a1);
        expect(doc, sum, 1, 0, a2);
        expect(doc, sum, 2, 0, a3);
        assert_eq!(doc.grid(sum).edit_text(0, 0), "=SUM(Jan:Mar!B2)");
        assert_eq!(doc.grid(sum).edit_text(1, 0), "=MAX(Jan:Mar!$B$2)*10");
        assert_eq!(doc.grid(sum).edit_text(2, 0), "=PRODUCT(Jan:Mar!B2)");
    };
    // A row inserted above B2 on Feb: Feb!B2 is empty now (PRODUCT skips it).
    doc.insert_rows(feb, 1, 1).unwrap();
    check(&mut doc, "5", "40", "4");
    assert!(doc.undo());
    check(&mut doc, "7", "40", "8");
    assert!(doc.redo());
    check(&mut doc, "5", "40", "4");
    assert!(doc.undo());
    check(&mut doc, "7", "40", "8");
    // Feb's row 2 deleted: its 8 moves up into B2.
    doc.delete_rows(feb, 1, 1).unwrap();
    check(&mut doc, "13", "80", "32");
    assert!(doc.undo());
    check(&mut doc, "7", "40", "8");
    assert!(doc.redo());
    check(&mut doc, "13", "80", "32");
    // An edit below the cell the readers use changes nothing.
    doc.insert_rows(feb, 5, 3).unwrap();
    check(&mut doc, "13", "80", "32");
    assert!(doc.undo());
    assert!(doc.undo());
    check(&mut doc, "7", "40", "8");
}

#[test]
fn defined_names_follow_inserted_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("names-rows.xlsx");
    let names = [vg_core::DefinedName {
        name: "Rate".into(),
        refers_to: "S!$C$2".into(),
        scope: None,
        hidden: false,
    }];
    write_named(
        &path,
        vec![(
            "S",
            vec![
                vec![Some(C::F("B1*Rate", Some(30.0))), Some(C::Num(3.0))],
                vec![None, None, Some(C::Num(10.0))],
            ],
        )],
        &names,
    );
    let mut doc = open_ready(&path);
    // A row inserted above the name's cell: the name moves to C3 with it.
    doc.insert_rows(S0, 1, 1).unwrap();
    settle(&mut doc);
    assert_eq!(doc.defined_names()[0].refers_to, "S!$C$3");
    assert_eq!(text(&doc, S0, 0, 0), "30");
    set(&mut doc, S0, 2, 2, "2");
    expect(&mut doc, S0, 0, 0, "6");
    // Undo the edit and the insert: the name points at C2 again, which still holds 10.
    assert!(doc.undo());
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.defined_names()[0].refers_to, "S!$C$2");
    expect(&mut doc, S0, 0, 0, "30");
    set(&mut doc, S0, 1, 2, "4");
    expect(&mut doc, S0, 0, 0, "12");
}

#[test]
fn relative_name_survives_inserting_a_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rel.xlsx");
    // Left: "the cell to the left of the cell using the name" (stored relative to A1).
    let names = [vg_core::DefinedName {
        name: "Left".into(),
        refers_to: "S!XFD1".into(),
        scope: None,
        hidden: false,
    }];
    write_named(
        &path,
        vec![(
            "S",
            vec![vec![Some(C::Num(3.0)), Some(C::F("Left*2", Some(6.0)))]],
        )],
        &names,
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "4");
    expect(&mut doc, S0, 0, 1, "8");
    // Insert a column far to the right: nothing the formula reads moves.
    doc.insert_cols(S0, 10, 1).unwrap();
    settle(&mut doc);
    assert_eq!(doc.defined_names()[0].refers_to, "S!XFD1");
    set(&mut doc, S0, 0, 0, "5");
    expect(&mut doc, S0, 0, 1, "10");
}

#[test]
fn xlfn_placeholder_name_keeps_unimplemented_function_cached() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("xlfn.xlsx");
    // Excel writes such a hidden name for every future function the workbook uses.
    let names = [vg_core::DefinedName {
        name: "_xlfn.FORECAST.ETS.STAT".into(),
        refers_to: "#NAME?".into(),
        scope: None,
        hidden: true,
    }];
    write_named(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    Some(C::F("_xlfn.FORECAST.ETS.STAT(B1:B2,B1:B2,1)", Some(0.25))),
                    Some(C::Num(1.0)),
                ],
                vec![None, Some(C::Num(3.0))],
            ],
        )],
        &names,
    );
    let mut doc = open_ready(&path);
    let msgs = doc.formulas_not_recalculated();
    assert!(
        msgs.iter().any(|m| m.contains("unsupported functions")),
        "{msgs:?}"
    );
    set(&mut doc, S0, 0, 1, "2");
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 0, 0), "0.25");
}

#[test]
fn groupby_with_an_eta_reduced_function_loads_and_recalculates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("groupby.xlsx");
    // As Excel writes it: the function passed by name carries `_xleta.`.
    let rows = vec![
        vec![
            Some(C::Num(1.0)),
            Some(C::Num(10.0)),
            Some(C::A(
                "_xlfn.GROUPBY(A1:A4,B1:B4,_xleta.SUM,0,0)",
                1.0,
                (1, 3),
                true,
            )),
        ],
        vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
        vec![Some(C::Num(1.0)), Some(C::Num(30.0))],
        vec![Some(C::Num(2.0)), Some(C::Num(40.0))],
    ];
    write(&path, vec![("S", rows)]);
    let mut doc = open_ready(&path);
    assert_eq!(formula_text(&doc, 0, 2), "=GROUPBY(A1:A4,B1:B4,SUM,0,0)");
    assert!(doc.formulas_not_recalculated().is_empty());
    set(&mut doc, S0, 0, 1, "15");
    expect(&mut doc, S0, 0, 3, "45");
    expect(&mut doc, S0, 1, 2, "2");
    expect(&mut doc, S0, 1, 3, "60");
}

#[test]
fn groupby_blanks_are_blank_cells_and_are_not_saved_as_text() {
    let dir = tempfile::tempdir().unwrap();
    // Two key levels (the same column twice): subtotal rows leave the second key blank.
    let path = book(
        dir.path(),
        "gb.xlsx",
        &[
            (0, 0, "x"),
            (1, 0, "x"),
            (2, 0, "y"),
            (0, 1, "1"),
            (1, 1, "2"),
            (2, 1, "3"),
            (0, 2, "=GROUPBY(HSTACK(A1:A3,A1:A3),B1:B3,SUM,0,2)"),
            (0, 6, "=ISBLANK(D2)"),
            (1, 6, "=COUNTA(D1:D5)"),
        ],
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 2, 1, "4");
    // Rows: x x 3 / x _ 3 / y y 4 / y _ 4 / Total _ 7.
    expect(&mut doc, S0, 4, 4, "7");
    assert_eq!(text(&doc, S0, 1, 3), "");
    expect(&mut doc, S0, 0, 6, "TRUE");
    expect(&mut doc, S0, 1, 6, "2");
    let out = dir.path().join("gb2.xlsx");
    save_xlsx(&mut doc, &out);
    let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let mut xml = String::new();
    std::io::Read::read_to_string(
        &mut z.by_name("xl/worksheets/sheet1.xml").unwrap(),
        &mut xml,
    )
    .unwrap();
    for blank in ["D2", "D4", "D5"] {
        let at = format!("r=\"{blank}\"");
        if let Some(i) = xml.find(&at) {
            let cell = &xml[i..xml[i..].find("</c>").map_or(xml.len(), |j| i + j)];
            let cell = &cell[..cell.find("<c ").unwrap_or(cell.len())];
            assert!(
                !cell.contains("t=\"str\"") && !cell.contains("<v>"),
                "{blank}: {cell}"
            );
        }
    }
}

// ------------------------------------------------------------------ Excel tables

/// Edit text (`=` + formula) of a cell.
fn formula_text(doc: &Document, row: u64, col: Col) -> String {
    vg_core::GridModel::edit_text(&*doc.grid(S0), row, col)
}

#[test]
fn structured_references_recalculate_follow_inserted_rows_and_survive_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tables.xlsx");
    // Sales at A1:B4 of S: header row 1 (Qty, Price), data rows 2..4.
    let sales = vg_core::ListObject {
        name: "Sales".into(),
        sheet: S0,
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 3,
            c1: 1,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: ["Qty", "Price"]
            .iter()
            .map(|n| vg_core::ListColumn {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    write_book(
        &path,
        vec![(
            "S",
            vec![
                // Header cells left empty: the writer fills in the column names.
                vec![None, None, None, Some(C::F("SUM(Sales[Qty])", Some(6.0)))],
                vec![
                    Some(C::Num(1.0)),
                    Some(C::Num(10.0)),
                    None,
                    Some(C::F(
                        "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]",
                        Some(10.0),
                    )),
                ],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![
                    Some(C::Num(3.0)),
                    Some(C::Num(30.0)),
                    None,
                    Some(C::F("ROWS(Sales)+COUNT(Sales[#All])", Some(9.0))),
                ],
            ],
        )],
        &[],
        std::slice::from_ref(&sales),
    );
    let mut doc = open_ready(&path);
    assert!(
        doc.formulas_not_recalculated().is_empty(),
        "{:?}",
        doc.formulas_not_recalculated()
    );
    assert_eq!(doc.tables(), std::slice::from_ref(&sales));
    assert_eq!(text(&doc, S0, 0, 0), "Qty");
    assert_eq!(text(&doc, S0, 0, 3), "6");
    // Editing a cell of the table recalculates the stored structured formulas.
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 0, 3, "10");
    expect(&mut doc, S0, 1, 3, "50");
    // Typed formulas: Excel's `@` shorthand and an unknown column.
    set(&mut doc, S0, 2, 3, "=Sales[@Price]+SUM(Sales[Price])");
    expect(&mut doc, S0, 2, 3, "80");
    set(&mut doc, S0, 4, 3, "=SUM(Sales[Nope])");
    expect(&mut doc, S0, 4, 3, "#REF!");

    // A row inserted inside the table grows it; undo and redo swap the range back and forth.
    doc.insert_rows(S0, 2, 1).unwrap();
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 4);
    set(&mut doc, S0, 2, 0, "100");
    expect(&mut doc, S0, 0, 3, "110");
    // 4 data rows; 7 numbers (the inserted row holds one).
    expect(&mut doc, S0, 4, 3, "11");
    assert!(doc.undo());
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 3);
    expect(&mut doc, S0, 0, 3, "10");
    expect(&mut doc, S0, 3, 3, "9");
    assert!(doc.redo());
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 4);
    expect(&mut doc, S0, 0, 3, "110");
    // Deleting the header row alone is refused.
    assert!(doc.delete_rows(S0, 0, 1).is_err());

    let out = dir.path().join("tables-saved.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    let t = &again.tables()[0];
    assert_eq!((t.name.as_str(), t.range.r1), ("Sales", 4));
    // The formulas keep their structured text (`@` saved in the file's spelling).
    assert_eq!(formula_text(&again, 0, 3), "=SUM(Sales[Qty])");
    assert_eq!(
        formula_text(&again, 3, 3),
        "=Sales[[#This Row],[Price]]+SUM(Sales[Price])"
    );
    assert_eq!(text(&again, S0, 0, 3), "110");
    set(&mut again, S0, 4, 0, "1000");
    expect(&mut again, S0, 0, 3, "1107");
}

// ---------------------------------------------------------------- regression tests

fn sales_book(path: &Path) -> vg_core::ListObject {
    // Sales at A1:B4: header row 1 (Qty, Price), data rows 2..4; D1 = SUM(Sales[Qty]).
    let sales = vg_core::ListObject {
        name: "Sales".into(),
        sheet: S0,
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 3,
            c1: 1,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: ["Qty", "Price"]
            .iter()
            .map(|n| vg_core::ListColumn {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    write_book(
        path,
        vec![(
            "S",
            vec![
                vec![None, None, None, Some(C::F("SUM(Sales[Qty])", Some(6.0)))],
                vec![
                    Some(C::Num(1.0)),
                    Some(C::Num(10.0)),
                    None,
                    Some(C::F("SUM(Sales[Price])", Some(60.0))),
                ],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
            ],
        )],
        &[],
        std::slice::from_ref(&sales),
    );
    sales
}

/// Typing a new name over a table header cell renames the column and, as in Excel, the
/// references to it; undo puts both back. The saved file has the new name in both places.
#[test]
fn header_rename_renames_references_and_survives_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Quantity");
    assert_eq!(doc.tables()[0].columns[0].name, "Quantity");
    assert_eq!(formula_text(&doc, 0, 3), "=SUM(Sales[Quantity])");
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 0, 3, "10");
    // The old name still means the column (it is shown and saved with the new one).
    set(&mut doc, S0, 5, 3, "=SUM(Sales[Qty])");
    expect(&mut doc, S0, 5, 3, "10");
    assert_eq!(formula_text(&doc, 5, 3), "=SUM(Sales[Quantity])");
    set(&mut doc, S0, 5, 3, "=SUM(Sales[quantity])");
    expect(&mut doc, S0, 5, 3, "10");
    // Undo the three edits after the rename, then the rename itself.
    for _ in 0..3 {
        assert!(doc.undo());
    }
    settle(&mut doc);
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns[0].name, "Qty");
    assert_eq!(formula_text(&doc, 0, 3), "=SUM(Sales[Qty])");
    expect(&mut doc, S0, 0, 3, "6");
    assert!(doc.redo());
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(formula_text(&doc, 0, 3), "=SUM(Sales[Quantity])");
    expect(&mut doc, S0, 0, 3, "10");
    let out = dir.path().join("t2.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    assert_eq!(again.tables()[0].columns[0].name, "Quantity");
    assert_eq!(formula_text(&again, 0, 3), "=SUM(Sales[Quantity])");
    assert!(again.formulas_not_recalculated().is_empty());
    set(&mut again, S0, 2, 0, "7");
    expect(&mut again, S0, 0, 3, "15");
}

/// Deleting a table column turns the references to it into `#REF!` (as Excel does), so the
/// saved file is consistent.
#[test]
fn deleting_a_referenced_table_column_rewrites_references_to_ref_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    doc.delete_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    // D1/D2 moved to C1/C2.
    expect(&mut doc, S0, 1, 2, "#REF!");
    assert_eq!(formula_text(&doc, 1, 2), "=SUM(#REF!)");
    // Undo brings the column and the reference back; redo deletes them again.
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns.len(), 2);
    assert_eq!(formula_text(&doc, 1, 3), "=SUM(Sales[Price])");
    expect(&mut doc, S0, 1, 3, "60");
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(formula_text(&doc, 1, 2), "=SUM(#REF!)");
    let out = dir.path().join("t2.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    let cols: Vec<_> = again.tables()[0]
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(cols, vec!["Qty".to_string()]);
    assert_eq!(formula_text(&again, 1, 2), "=SUM(#REF!)");
    assert_eq!(formula_text(&again, 0, 2), "=SUM(Sales[Qty])");
}

/// Growing/shrinking a table by a structural edit recalculates its users even when no cell
/// value changes (ROWS of the table changes).
#[test]
fn table_growth_recalculates_rows_without_other_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 6, 3, "=ROWS(Sales)");
    expect(&mut doc, S0, 6, 3, "3");
    // A typed formula and a stored formula (row 1: SUM(Sales[Price]) moves with the insert).
    doc.insert_rows(S0, 2, 1).unwrap();
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 4);
    expect(&mut doc, S0, 7, 3, "4");
    doc.delete_rows(S0, 2, 2).unwrap();
    settle(&mut doc);
    expect(&mut doc, S0, 5, 3, "2");
}

/// Same with a stored (file) formula that reads the table size.
#[test]
fn table_growth_recalculates_stored_rows_formula() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let sales = vg_core::ListObject {
        name: "Sales".into(),
        sheet: S0,
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 3,
            c1: 1,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: ["Qty", "Price"]
            .iter()
            .map(|n| vg_core::ListColumn {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    None,
                    None,
                    None,
                    Some(C::F("ROWS(Sales)", Some(3.0))),
                    Some(C::F("COUNTBLANK(Sales[Qty])", Some(0.0))),
                ],
                vec![Some(C::Num(1.0)), Some(C::Num(10.0))],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
            ],
        )],
        &[],
        std::slice::from_ref(&sales),
    );
    let mut doc = open_ready(&path);
    expect(&mut doc, S0, 0, 3, "3");
    doc.insert_rows(S0, 2, 1).unwrap();
    settle(&mut doc);
    expect(&mut doc, S0, 0, 3, "4");
    expect(&mut doc, S0, 0, 4, "1");
}

/// Same as the rename test, in the document that saved (it reopens the saved file).
#[test]
fn header_rename_then_save_same_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Quantity");
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 0, 3, "10");
    save_xlsx(&mut doc, &path);
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns[0].name, "Quantity");
    set(&mut doc, S0, 2, 0, "7");
    expect(&mut doc, S0, 0, 3, "15");
}

/// Exporting the current view writes no tables, so formulas reading them are written as their
/// values (their references would dangle in that file).
#[test]
fn view_export_writes_structured_formulas_as_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 1, 0, "5");
    set(&mut doc, S0, 5, 0, "=A2*2");
    expect(&mut doc, S0, 0, 3, "10");
    let out = dir.path().join("view.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let again = open_ready(&out);
    assert!(again.tables().is_empty());
    assert_eq!(formula_text(&again, 0, 3), "10");
    // Formulas without structured references stay formulas.
    assert_eq!(formula_text(&again, 5, 0), "=A2*2");
}

// ---------------------------------------------------------------- REVIEW PROBES (uncommitted)

fn edit_text(doc: &Document, sheet: SheetId, row: u64, col: Col) -> String {
    vg_core::GridModel::edit_text(&*doc.grid(sheet), row, col)
}

/// A table with a header row and the named columns over (r0, c0)..(r1, c1).
fn list_object(
    name: &str,
    sheet: SheetId,
    (r0, c0, r1, c1): (u64, Col, u64, Col),
    cols: &[&str],
) -> vg_core::ListObject {
    vg_core::ListObject {
        name: name.into(),
        sheet,
        range: vg_core::CellRange { r0, c0, r1, c1 },
        header_rows: 1,
        totals_rows: 0,
        columns: cols
            .iter()
            .map(|n| vg_core::ListColumn {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    }
}

fn column_names(doc: &Document) -> Vec<String> {
    doc.tables()[0]
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect()
}

/// Sheet S: `Sales` at A1:B4 (Qty 1..3, Price 10..30) and `Other` at F1:F3 (Qty 100, 200);
/// D1 = SUM(Sales[Qty]), E1 = SUM(Other[Qty]), D2 = LEN("Sales[Qty]"), D3 = TotQ (a name
/// for SUM(Sales[Qty])), E2 = `e2`. Sheet T: A1 = SUM(Sales[Qty])*2.
fn two_tables_book(path: &Path, e2: Option<C>) {
    let sales = list_object("Sales", S0, (0, 0, 3, 1), &["Qty", "Price"]);
    let other = list_object("Other", S0, (0, 5, 2, 5), &["Qty"]);
    let names = [vg_core::DefinedName {
        name: "TotQ".into(),
        refers_to: "SUM(Sales[Qty])".into(),
        scope: None,
        hidden: false,
    }];
    let n = |x: f64| Some(C::Num(x));
    write_book(
        path,
        vec![
            (
                "S",
                vec![
                    vec![
                        None,
                        None,
                        None,
                        Some(C::F("SUM(Sales[Qty])", Some(6.0))),
                        Some(C::F("SUM(Other[Qty])", Some(300.0))),
                        None,
                    ],
                    vec![
                        n(1.0),
                        n(10.0),
                        None,
                        Some(C::F("LEN(\"Sales[Qty]\")", Some(10.0))),
                        e2,
                        n(100.0),
                    ],
                    vec![
                        n(2.0),
                        n(20.0),
                        None,
                        Some(C::F("TotQ", Some(6.0))),
                        None,
                        n(200.0),
                    ],
                    vec![n(3.0), n(30.0)],
                ],
            ),
            ("T", vec![vec![Some(C::F("SUM(Sales[Qty])*2", Some(12.0)))]]),
        ],
        &names,
        &[sales, other],
    );
}

/// A header rename reaches every structured reference to the column (on any sheet, in
/// defined names), and only those: shown with the new name, saved with it.
#[test]
fn header_rename_reaches_every_reference_to_the_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    two_tables_book(&path, None);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Amount");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Amount", "Price"]);
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[Amount])");
    assert_eq!(edit_text(&doc, S0, 0, 4), "=SUM(Other[Qty])");
    assert_eq!(edit_text(&doc, S0, 1, 3), "=LEN(\"Sales[Qty]\")");
    assert_eq!(edit_text(&doc, S1, 0, 0), "=SUM(Sales[Amount])*2");
    assert_eq!(doc.defined_names()[0].refers_to, "SUM(Sales[Amount])");
    set(&mut doc, S0, 1, 0, "5");
    expect(&mut doc, S0, 0, 3, "10");
    expect(&mut doc, S0, 2, 3, "10");
    expect(&mut doc, S1, 0, 0, "20");
    expect(&mut doc, S0, 0, 4, "300");
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    assert_eq!(column_names(&again), ["Amount", "Price"]);
    assert_eq!(edit_text(&again, S0, 0, 3), "=SUM(Sales[Amount])");
    assert_eq!(edit_text(&again, S1, 0, 0), "=SUM(Sales[Amount])*2");
    assert_eq!(again.defined_names()[0].refers_to, "SUM(Sales[Amount])");
    assert!(again.formulas_not_recalculated().is_empty());
    set(&mut again, S0, 2, 0, "7");
    expect(&mut again, S0, 2, 3, "15");
}

/// A formula the engine cannot calculate (an external reference to a link the file lacks)
/// keeps its text and does not stop the rename of the others.
#[test]
fn unreadable_formula_does_not_stop_a_header_rename() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    two_tables_book(&path, Some(C::F("[1]Sheet1!A1+1", Some(5.0))));
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Amount");
    settle(&mut doc);
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[Amount])");
    assert_eq!(edit_text(&doc, S1, 0, 0), "=SUM(Sales[Amount])*2");
    assert_eq!(edit_text(&doc, S0, 1, 4), "=[1]Sheet1!A1+1");
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(edit_text(&again, S0, 0, 3), "=SUM(Sales[Amount])");
    assert_eq!(edit_text(&again, S1, 0, 0), "=SUM(Sales[Amount])*2");
    assert_eq!(edit_text(&again, S0, 1, 4), "=[1]Sheet1!A1+1");
    assert_eq!(text(&again, S0, 1, 4), "5");
}

/// Deleting a table column does not parse formulas elsewhere: an unreadable formula on
/// another sheet does not refuse it (an edit of that sheet's rows still is).
#[test]
fn deleting_a_table_column_ignores_unreadable_formulas_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let sales = list_object("Sales", S0, (0, 0, 3, 1), &["Qty", "Price"]);
    let n = |x: f64| Some(C::Num(x));
    write_book(
        &path,
        vec![
            (
                "S",
                vec![
                    vec![
                        None,
                        None,
                        None,
                        Some(C::F("SUM(Sales[Price])", Some(60.0))),
                    ],
                    vec![n(1.0), n(10.0)],
                    vec![n(2.0), n(20.0)],
                    vec![n(3.0), n(30.0)],
                ],
            ),
            ("T", vec![vec![Some(C::F("[1]Sheet1!+1", Some(5.0)))]]),
        ],
        &[],
        &[sales],
    );
    let mut doc = open_ready(&path);
    doc.delete_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    expect(&mut doc, S0, 0, 2, "#REF!");
    assert_eq!(edit_text(&doc, S0, 0, 2), "=SUM(#REF!)");
    assert_eq!(doc.tables()[0].removed_columns, ["Price"]);
    assert!(doc.insert_rows(S1, 3, 1).is_err());
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(edit_text(&again, S0, 0, 2), "=SUM(#REF!)");
    assert!(again.tables()[0].removed_columns.is_empty());
}

/// As in Excel: a typed name another column has gets a number, an emptied header cell
/// names its column `ColumnN`; the cell shows the name. Undo/redo restore the names.
#[test]
fn duplicate_and_cleared_header_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    two_tables_book(&path, None);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 1, 1, "=[@Qty]*2");
    expect(&mut doc, S0, 1, 1, "2");
    set(&mut doc, S0, 5, 0, "=SUM(Sales[Price])");
    expect(&mut doc, S0, 5, 0, "52");
    set(&mut doc, S0, 0, 0, "Price");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Price2", "Price"]);
    assert_eq!(text(&doc, S0, 0, 0), "Price2");
    assert_eq!(edit_text(&doc, S0, 1, 1), "=[@Price2]*2");
    assert_eq!(edit_text(&doc, S0, 5, 0), "=SUM(Sales[Price])");
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[Price2])");
    expect(&mut doc, S0, 5, 0, "52");
    expect(&mut doc, S0, 0, 3, "6");
    let a1 = vg_core::CellRange {
        r0: 0,
        c0: 0,
        r1: 0,
        c1: 0,
    };
    doc.clear_range(S0, a1).unwrap();
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Column1", "Price"]);
    assert_eq!(text(&doc, S0, 0, 0), "Column1");
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[Column1])");
    expect(&mut doc, S0, 0, 3, "6");
    assert!(doc.undo());
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Price"]);
    assert_eq!(text(&doc, S0, 0, 0), "Qty");
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[Qty])");
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Price2", "Price"]);
    assert_eq!(text(&doc, S0, 0, 0), "Price2");
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(column_names(&again), ["Price2", "Price"]);
    assert_eq!(text(&again, S0, 0, 0), "Price2");
    assert_eq!(edit_text(&again, S0, 0, 3), "=SUM(Sales[Price2])");
    // Saved in the file dialect (`Sales[[#This Row],[Price2]]`).
    assert!(edit_text(&again, S0, 1, 1).contains("[Price2]"));
}

/// Sales at A1:A4 (Qty 1..3) with C1 = SUM(Sales[Qty]) stored with `cached`.
fn one_column_book(path: &Path, cached: f64) {
    let sales = list_object("Sales", S0, (0, 0, 3, 0), &["Qty"]);
    let n = |x: f64| Some(C::Num(x));
    write_book(
        path,
        vec![(
            "S",
            vec![
                vec![None, None, Some(C::F("SUM(Sales[Qty])", Some(cached)))],
                vec![n(1.0)],
                vec![n(2.0)],
                vec![n(3.0)],
            ],
        )],
        &[],
        &[sales],
    );
}

/// Renaming before the background scan has found (and registered) the stored formulas:
/// they still mean the column, are not reported, recalculate and are saved renamed.
#[test]
fn header_rename_before_the_formula_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    one_column_book(&path, 6.0);
    let mut doc = open(&path);
    // The scan starts at the first poll: rename before it.
    let start = Instant::now();
    while doc.set_cell(S0, 0, 0, "Amount").is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "header row never loaded"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!doc.source_formulas_ready());
    assert_eq!(column_names(&doc), ["Amount"]);
    wait(&mut doc, "ready", |d| d.source_formulas_ready());
    settle(&mut doc);
    assert_eq!(edit_text(&doc, S0, 0, 2), "=SUM(Sales[Amount])");
    assert!(doc.formulas_not_recalculated().is_empty());
    set(&mut doc, S0, 1, 0, "11");
    expect(&mut doc, S0, 0, 2, "16");
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    assert_eq!(edit_text(&again, S0, 0, 2), "=SUM(Sales[Amount])");
    assert!(again.formulas_not_recalculated().is_empty());
    set(&mut again, S0, 2, 0, "4");
    expect(&mut again, S0, 0, 2, "18");
}

/// A header rename (and its undo) recalculates nothing: a stored formula with a stale cached
/// value keeps showing it until something it reads changes. Jobs in document coordinates
/// keep running.
#[test]
fn header_rename_recalculates_nothing_and_keeps_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    one_column_book(&path, 99.0);
    let mut doc = open_ready(&path);
    expect(&mut doc, S0, 0, 2, "99");
    let id = doc.column_stats(S0, 0);
    std::thread::sleep(Duration::from_millis(50)); // finished, not yet polled
    set(&mut doc, S0, 0, 0, "Amount");
    assert!(!matches!(wait_job(&mut doc, id), JobResult::Cancelled));
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 0, 2), "99");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 0, 2), "99");
    assert!(doc.redo());
    set(&mut doc, S0, 1, 0, "4");
    expect(&mut doc, S0, 0, 2, "9");
}

/// A stored formula naming a column its table does not have is not something Excel saves:
/// it keeps its cached value and is reported.
#[test]
fn stored_formula_with_an_unknown_column_keeps_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let sales = list_object("Sales", S0, (0, 0, 3, 0), &["Qty"]);
    let n = |x: f64| Some(C::Num(x));
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None, None, Some(C::F("SUM(Sales[Nope])", Some(42.0)))],
                vec![n(1.0)],
                vec![n(2.0)],
                vec![n(3.0)],
            ],
        )],
        &[],
        &[sales],
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 1, 0, "9");
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 0, 2), "42");
    let report = doc.formulas_not_recalculated();
    assert_eq!(report.len(), 1, "{report:?}");
    assert!(report[0].contains("tables"), "{report:?}");
}

/// An exported view has no tables: every formula reading one (through a structured
/// reference, a bare table name or a defined name) is written as its value, and the
/// defined names reading tables are left out.
#[test]
fn view_export_writes_every_table_reader_as_a_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    two_tables_book(&path, None);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 6, 0, "=ROWS(Sales)");
    set(&mut doc, S0, 7, 0, "=TotQ+1");
    set(&mut doc, S0, 8, 0, "=A2+1");
    expect(&mut doc, S0, 7, 0, "7");
    let out = dir.path().join("view.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let again = open_ready(&out);
    assert!(again.tables().is_empty());
    assert!(again.defined_names().is_empty());
    for (r, c, want) in [(6, 0, "3"), (7, 0, "7"), (2, 3, "6"), (0, 4, "300")] {
        assert_eq!(edit_text(&again, S0, r, c), want, "({r}, {c})");
        assert_eq!(text(&again, S0, r, c), want, "({r}, {c})");
    }
    assert_eq!(edit_text(&again, S0, 8, 0), "=A2+1");
}

/// While a column's earlier name still means it (until the file is saved and reopened), a
/// header edit giving another column that name gets a number instead: `Sales[Qty]` written
/// before keeps its meaning. Once saved over the open file, the name is free again.
#[test]
fn earlier_column_names_stay_reserved_until_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    two_tables_book(&path, None);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "X");
    set(&mut doc, S0, 0, 1, "qty");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["X", "qty2"]);
    assert_eq!(text(&doc, S0, 0, 1), "qty2");
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[X])");
    expect(&mut doc, S0, 0, 3, "6");
    // The same for a deleted column's name.
    doc.delete_cols(S0, 1, 1).unwrap();
    set(&mut doc, S0, 0, 0, "Price");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Price2"]);
    assert_eq!(text(&doc, S0, 0, 0), "Price2");
    for _ in 0..3 {
        assert!(doc.undo());
    }
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["X", "Price"]);
    assert_eq!(doc.tables()[0].columns[0].aliases, ["Qty"]);
    // Saved over the open file: the text names X, the alias is gone, Qty is free.
    save_xlsx(&mut doc, &path);
    wait(&mut doc, "reopened", |d| {
        d.tables()[0].columns[0].aliases.is_empty() && d.source_formulas_ready()
    });
    settle(&mut doc);
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[X])");
    set(&mut doc, S0, 0, 1, "Qty");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["X", "Qty"]);
    assert_eq!(text(&doc, S0, 0, 1), "Qty");
    expect(&mut doc, S0, 0, 3, "6");
    assert_eq!(edit_text(&doc, S0, 0, 3), "=SUM(Sales[X])");
    expect(&mut doc, S0, 0, 4, "300");
}

fn find_in_formulas(doc: &mut Document, text: &str) -> Vec<(u64, Col)> {
    let mut q = vg_doc::FindQuery::new(text, vg_doc::FindScope::Sheet(S0));
    q.look_in = vg_doc::LookIn::Formulas;
    let id = doc.find_all(q);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::ViewChanged), "{r:?}");
    doc.find_hits(id, 0)
        .iter()
        .map(|h| (h.row, h.col))
        .collect()
}

/// Copying a formula after a rename copies what the formula bar shows: pasted after the
/// file was saved and reopened (no aliases any more), it still means the column.
#[test]
fn copied_formulas_carry_current_column_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Quantity");
    settle(&mut doc);
    let clip = doc.copy(S0, range(0, 3, 0, 3)).unwrap();
    assert!(!clip.to_html().contains("Sales[Qty]"));
    assert!(clip.to_html().contains("Sales[Quantity]"));
    save_xlsx(&mut doc, &path);
    wait(&mut doc, "reopened", |d| {
        d.tables()[0].columns[0].aliases.is_empty() && d.source_formulas_ready()
    });
    settle(&mut doc);
    doc.paste(S0, range(6, 3, 6, 3), &clip, vg_doc::PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(formula_text(&doc, 6, 3), "=SUM(Sales[Quantity])");
    expect(&mut doc, S0, 6, 3, "6");
}

/// Find and replace in formulas see what the formula bar shows.
#[test]
fn find_and_replace_in_formulas_see_current_column_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 0, "Quantity");
    settle(&mut doc);
    assert_eq!(find_in_formulas(&mut doc, "Sales[Quantity]"), [(0, 3)]);
    assert!(find_in_formulas(&mut doc, "Sales[Qty]").is_empty());
    let q = vg_doc::FindQuery::new("SUM(Sales[Quantity])", vg_doc::FindScope::Sheet(S0));
    assert!(doc
        .replace_one(&q, "MAX(Sales[Quantity])", (S0, 0, 3))
        .unwrap());
    settle(&mut doc);
    assert_eq!(formula_text(&doc, 0, 3), "=MAX(Sales[Quantity])");
    expect(&mut doc, S0, 0, 3, "3");
}

/// A formula typed into a header cell becomes its result, as static text (as in Excel);
/// a formula with an empty result keeps its text. Undo brings the old name back.
#[test]
fn formula_typed_into_a_header_becomes_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 1, "=\"Co\"&\"st\"");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Cost"]);
    assert_eq!(text(&doc, S0, 0, 1), "Cost");
    assert_eq!(edit_text(&doc, S0, 0, 1), "Cost");
    set(&mut doc, S0, 0, 1, "=\"\"");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "\"\""]);
    assert_eq!(text(&doc, S0, 0, 1), "\"\"");
    // The same name typed as a formula: no rename, but the cell holds the text.
    set(&mut doc, S0, 0, 0, "=\"Qty\"");
    settle(&mut doc);
    assert_eq!(column_names(&doc)[0], "Qty");
    assert_eq!(edit_text(&doc, S0, 0, 0), "Qty");
    for _ in 0..3 {
        assert!(doc.undo());
    }
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Price"]);
    assert_eq!(text(&doc, S0, 0, 1), "Price");
}

/// Only a change of what a header cell holds renames its column: a number format does
/// not (an empty header cell keeps its column's name).
#[test]
fn formatting_a_header_cell_renames_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let sales = list_object("Sales", S0, (0, 0, 3, 0), &["Qty"]);
    let n = |x: f64| Some(C::Num(x));
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None, None, Some(C::F("SUM(Sales[Qty])", Some(6.0)))],
                vec![n(1.0)],
                vec![n(2.0)],
                vec![n(3.0)],
            ],
        )],
        &[],
        &[sales],
    );
    let mut doc = open_ready(&path);
    doc.set_numfmt(S0, range(0, 0, 0, 0), "0.00").unwrap();
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty"]);
    expect(&mut doc, S0, 0, 2, "6");
}

/// Undo and redo across rename, delete and insert of table columns.
#[test]
fn undo_redo_across_column_rename_delete_and_insert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 1, "Cost");
    settle(&mut doc);
    expect(&mut doc, S0, 1, 3, "60");
    doc.delete_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    expect(&mut doc, S0, 1, 2, "#REF!");
    assert_eq!(edit_text(&doc, S0, 1, 2), "=SUM(#REF!)");
    doc.insert_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    // Typed right of the one-column table: the table grows (as in Excel). "Price" is still
    // held by the references that became #REF!, so the new column gets a number.
    set(&mut doc, S0, 0, 1, "Price");
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Price2"]);
    expect(&mut doc, S0, 1, 3, "#REF!");
    for _ in 0..4 {
        assert!(doc.undo());
        settle(&mut doc);
    }
    assert_eq!(column_names(&doc), ["Qty", "Price"]);
    expect(&mut doc, S0, 1, 3, "60");
    for _ in 0..4 {
        assert!(doc.redo());
        settle(&mut doc);
    }
    expect(&mut doc, S0, 1, 3, "#REF!");
    let out = dir.path().join("o.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(formula_text(&again, 1, 3), "=SUM(#REF!)");
    assert_eq!(column_names(&again), ["Qty", "Price2"]);
}

/// One paste over two header cells cannot move a name from one column to the other within
/// the session (references written with it would silently change meaning): the column
/// taking it gets a number.
#[test]
fn pasting_header_names_cannot_move_a_name_to_another_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    sales_book(&path);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 7, "X");
    set(&mut doc, S0, 0, 8, "Qty");
    let clip = doc.copy(S0, range(0, 7, 0, 8)).unwrap();
    doc.paste(S0, range(0, 0, 0, 1), &clip, vg_doc::PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["X", "Qty2"]);
    assert_eq!(text(&doc, S0, 0, 1), "Qty2");
    assert_eq!(formula_text(&doc, 0, 3), "=SUM(Sales[X])");
    expect(&mut doc, S0, 0, 3, "6");
    expect(&mut doc, S0, 1, 3, "60");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Price"]);
    // A swap: each column keeps its references.
    let swap = vg_doc::Clipboard::from_tsv("Price\tQty");
    doc.paste(S0, range(0, 0, 0, 1), &swap, vg_doc::PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Price2", "Qty2"]);
    assert_eq!(formula_text(&doc, 0, 3), "=SUM(Sales[Price2])");
    assert_eq!(formula_text(&doc, 1, 3), "=SUM(Sales[Qty2])");
    expect(&mut doc, S0, 0, 3, "6");
    expect(&mut doc, S0, 1, 3, "60");
}

// ---------------------------------------------------------------- table auto-expansion

fn lt(
    range: (u64, Col, u64, Col),
    cols: &[(&str, Option<&str>)],
    totals: u32,
) -> vg_core::ListObject {
    vg_core::ListObject {
        name: "Sales".into(),
        sheet: S0,
        range: vg_core::CellRange {
            r0: range.0,
            c0: range.1,
            r1: range.2,
            c1: range.3,
        },
        header_rows: 1,
        totals_rows: totals,
        columns: cols
            .iter()
            .map(|(n, f)| vg_core::ListColumn {
                name: n.to_string(),
                formula: f.map(str::to_string),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    }
}

/// Typing below a table grows it by a row (same undo step as the edit), a calculated column
/// fills the new row, and formulas over the table recalculate; undo/redo and a save agree.
#[test]
fn typing_below_a_table_grows_it_and_fills_calculated_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let calc = "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]";
    let t = lt(
        (0, 0, 3, 2),
        &[("Qty", None), ("Price", None), ("Total", Some(calc))],
        0,
    );
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    None,
                    None,
                    None,
                    Some(C::F("SUM(Sales[Total])", Some(80.0))),
                ],
                vec![
                    Some(C::Num(1.0)),
                    Some(C::Num(10.0)),
                    Some(C::F(calc, Some(10.0))),
                ],
                vec![
                    Some(C::Num(2.0)),
                    Some(C::Num(20.0)),
                    Some(C::F(calc, Some(40.0))),
                ],
                vec![
                    Some(C::Num(3.0)),
                    Some(C::Num(10.0)),
                    Some(C::F(calc, Some(30.0))),
                ],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    expect(&mut doc, S0, 0, 3, "80");
    set(&mut doc, S0, 4, 1, "5");
    assert_eq!(doc.tables()[0].range.r1, 4);
    expect(&mut doc, S0, 4, 2, "0"); // Qty still empty
    set(&mut doc, S0, 4, 0, "4"); // inside the table now: no further growth
    assert_eq!(doc.tables()[0].range.r1, 4);
    expect(&mut doc, S0, 4, 2, "20");
    expect(&mut doc, S0, 0, 3, "100");
    // Not directly below (two rows down), or right of the table: nothing grows.
    set(&mut doc, S0, 6, 0, "x");
    assert_eq!(doc.tables()[0].range.r1, 4);
    // One undo step per typed edit: the first (value + growth + fill) goes back as one.
    assert!(doc.undo());
    assert!(doc.undo());
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(text(&doc, S0, 4, 1), "");
    assert_eq!(text(&doc, S0, 4, 2), "");
    expect(&mut doc, S0, 0, 3, "80");
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 4);
    expect(&mut doc, S0, 4, 2, "0");
    assert!(doc.redo());
    settle(&mut doc);
    expect(&mut doc, S0, 0, 3, "100");
    assert!(doc.redo());
    let out = dir.path().join("t2.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(again.tables()[0].range.r1, 4);
    assert_eq!(again.tables()[0].columns.len(), 3);
}

/// A calculated column written with plain references (`A2*B2`, for the first data row) is
/// shifted to the new row; one with structured references is used as it is.
#[test]
fn calculated_column_fill_shifts_plain_references() {
    let sref = "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]";
    for (calc, rows, want, text_want) in [
        ("A2*B2", ["A2*B2", "A3*B3", "A4*B4"], "=A5*B5", "20"),
        (sref, [sref; 3], &format!("={sref}")[..], "20"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.xlsx");
        let t = lt(
            (0, 0, 3, 2),
            &[("Qty", None), ("Price", None), ("Total", Some(calc))],
            0,
        );
        write_book(
            &path,
            vec![(
                "S",
                vec![
                    vec![None],
                    vec![
                        Some(C::Num(1.0)),
                        Some(C::Num(10.0)),
                        Some(C::F(rows[0], Some(10.0))),
                    ],
                    vec![
                        Some(C::Num(2.0)),
                        Some(C::Num(20.0)),
                        Some(C::F(rows[1], Some(40.0))),
                    ],
                    vec![
                        Some(C::Num(3.0)),
                        Some(C::Num(10.0)),
                        Some(C::F(rows[2], Some(30.0))),
                    ],
                ],
            )],
            &[],
            std::slice::from_ref(&t),
        );
        let mut doc = open_ready(&path);
        set(&mut doc, S0, 4, 0, "4");
        set(&mut doc, S0, 4, 1, "5");
        expect(&mut doc, S0, 4, 2, text_want);
        assert_eq!(formula_text(&doc, 4, 2), want, "{calc}");
    }
}

/// After the table moved (rows inserted above, a column left of it), the calculated column
/// still fills new rows correctly, and the saved `calculatedColumnFormula` follows the move.
#[test]
fn calculated_column_follows_a_moved_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let t = lt(
        (0, 0, 3, 2),
        &[("Qty", None), ("Price", None), ("Total", Some("A2*B2"))],
        0,
    );
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                vec![
                    Some(C::Num(1.0)),
                    Some(C::Num(10.0)),
                    Some(C::F("A2*B2", Some(10.0))),
                ],
                vec![
                    Some(C::Num(2.0)),
                    Some(C::Num(20.0)),
                    Some(C::F("A3*B3", Some(40.0))),
                ],
                vec![
                    Some(C::Num(3.0)),
                    Some(C::Num(10.0)),
                    Some(C::F("A4*B4", Some(30.0))),
                ],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    doc.insert_rows(S0, 0, 2).unwrap();
    settle(&mut doc);
    doc.insert_cols(S0, 0, 1).unwrap();
    settle(&mut doc);
    assert_eq!(
        doc.tables()[0].range,
        vg_core::CellRange {
            r0: 2,
            c0: 1,
            r1: 5,
            c1: 3
        }
    );
    assert_eq!(doc.tables()[0].columns[2].formula.as_deref(), Some("B4*C4"));
    // Type into the row below (row 7): the fill is built from the last data row.
    set(&mut doc, S0, 6, 1, "4");
    set(&mut doc, S0, 6, 2, "5");
    expect(&mut doc, S0, 6, 3, "20");
    assert_eq!(formula_text(&doc, 6, 3), "=B7*C7");
    let out = dir.path().join("t2.xlsx");
    save_xlsx(&mut doc, &out);
    let again = open_ready(&out);
    assert_eq!(again.tables()[0].range.r1, 6);
    assert_eq!(
        again.tables()[0].columns[2].formula.as_deref(),
        Some("B4*C4")
    );
}

/// The stored calculated-column text stays right when the first data row is deleted or
/// inserted at, or rows are inserted above or deleted inside the table.
#[test]
fn calculated_column_text_survives_edits_at_the_first_data_row() {
    // (action, expected saved calculatedColumnFormula)
    type Edit = fn(&mut Document);
    let cases: [(&str, Edit, &str); 4] = [
        (
            "insert 2 rows above",
            |d| d.insert_rows(S0, 0, 2).unwrap(),
            "A4*B4",
        ),
        (
            "delete 2nd data row",
            |d| d.delete_rows(S0, 2, 1).unwrap(),
            "A2*B2",
        ),
        (
            "insert at first data row",
            |d| d.insert_rows(S0, 1, 1).unwrap(),
            "A2*B2",
        ),
        (
            "delete first data row",
            |d| d.delete_rows(S0, 1, 1).unwrap(),
            "A2*B2",
        ),
    ];
    for (what, edit, want) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.xlsx");
        let t = lt(
            (0, 0, 3, 2),
            &[("Qty", None), ("Price", None), ("Total", Some("A2*B2"))],
            0,
        );
        write_book(
            &path,
            vec![(
                "S",
                vec![
                    vec![None],
                    vec![
                        Some(C::Num(1.0)),
                        Some(C::Num(10.0)),
                        Some(C::F("A2*B2", Some(10.0))),
                    ],
                    vec![
                        Some(C::Num(2.0)),
                        Some(C::Num(20.0)),
                        Some(C::F("A3*B3", Some(40.0))),
                    ],
                    vec![
                        Some(C::Num(3.0)),
                        Some(C::Num(10.0)),
                        Some(C::F("A4*B4", Some(30.0))),
                    ],
                ],
            )],
            &[],
            std::slice::from_ref(&t),
        );
        let mut doc = open_ready(&path);
        edit(&mut doc);
        settle(&mut doc);
        assert_eq!(
            doc.tables()[0].columns[2].formula.as_deref(),
            Some(want),
            "{what}"
        );
        let out = dir.path().join("o.xlsx");
        save_xlsx(&mut doc, &out);
        let again = open_ready(&out);
        assert_eq!(
            again.tables()[0].columns[2].formula.as_deref(),
            Some(want),
            "{what}: saved"
        );
    }
}

/// Typing right of a table adds a column: named after the header text, or `ColumnN` when
/// typed in a data row (the header cell then shows the name).
#[test]
fn typing_right_of_a_table_adds_a_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let t = lt((0, 0, 3, 1), &[("Qty", None), ("Price", None)], 0);
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(C::F("COLUMNS(Sales)", Some(2.0))),
                ],
                vec![Some(C::Num(1.0)), Some(C::Num(10.0))],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 0, 2, "Tax");
    assert_eq!(doc.tables()[0].range.c1, 2);
    assert_eq!(doc.tables()[0].columns[2].name, "Tax");
    assert_eq!(text(&doc, S0, 0, 2), "Tax");
    expect(&mut doc, S0, 0, 5, "3");
    // Further right again, from a data row: the header cell gets the generated name.
    set(&mut doc, S0, 2, 3, "7");
    assert_eq!(doc.tables()[0].range.c1, 3);
    assert_eq!(doc.tables()[0].columns[3].name, "Column1");
    assert_eq!(text(&doc, S0, 0, 3), "Column1");
    expect(&mut doc, S0, 0, 5, "4");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.c1, 2);
    assert_eq!(text(&doc, S0, 0, 3), "");
    assert_eq!(text(&doc, S0, 2, 3), "");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.c1, 1);
    assert_eq!(text(&doc, S0, 0, 2), "");
    assert!(doc.redo());
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns.len(), 4);
}

/// Typing below a table that has a totals row does not grow it (as in Excel); a column typed
/// right of it still does.
#[test]
fn typing_below_a_totals_row_does_not_grow_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let mut t = lt((0, 0, 3, 0), &[("Qty", None)], 1);
    t.columns[0].totals_function = Some("sum".into());
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                vec![Some(C::Num(1.0))],
                vec![Some(C::Num(2.0))],
                vec![Some(C::F("SUBTOTAL(109,Sales[Qty])", Some(3.0)))],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 4, 0, "5");
    assert_eq!(doc.tables()[0].range.r1, 3);
    expect(&mut doc, S0, 3, 0, "3");
    assert_eq!(text(&doc, S0, 4, 0), "5");
    set(&mut doc, S0, 1, 1, "7");
    assert_eq!(doc.tables()[0].range.c1, 1);
    assert_eq!(doc.tables()[0].range.r1, 3);
}

/// What does not grow a table: clearing, an occupied target, paste, a typed edit away from
/// the table's edge.
#[test]
fn only_plain_typing_at_the_edge_grows_a_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let t = lt((0, 0, 2, 1), &[("Qty", None), ("Price", None)], 0);
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                vec![Some(C::Num(1.0)), Some(C::Num(10.0))],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
                vec![None, Some(C::Num(99.0))],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    // The row below is not empty (B4): no growth.
    set(&mut doc, S0, 3, 0, "x");
    assert_eq!(doc.tables()[0].range.r1, 2);
    // Empty input does not grow.
    set(&mut doc, S0, 3, 0, "");
    assert_eq!(doc.tables()[0].range.r1, 2);
    // A paste that does not span the table's width does not grow it (one that does: see
    // `pasting_below_a_table_grows_it`).
    doc.paste_tsv(S0, (3, 0), "a").unwrap();
    assert_eq!(doc.tables()[0].range.r1, 2);
    // Diagonal (below and right of the corner): no growth.
    set(&mut doc, S0, 3, 2, "x");
    assert_eq!(
        doc.tables()[0].range,
        vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 2,
            c1: 1
        }
    );
}

/// Table style and filter/sort settings are saved back; a column delete that invalidates a
/// filter is reported by `dropped_on_save` (and the report goes away with the undo).
#[test]
fn table_style_and_filter_survive_a_save_and_deletes_are_reported() {
    use vg_core::{FilterColumn, ListStyle, SortCondition, SortState};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let mut t = lt((0, 0, 2, 2), &[("A", None), ("B", None), ("C", None)], 0);
    t.style = Some(ListStyle {
        name: Some("TableStyleMedium9".into()),
        first_column: true,
        last_column: false,
        row_stripes: true,
        column_stripes: true,
    });
    t.filter.columns = vec![
        FilterColumn {
            col: 1,
            attrs: Vec::new(),
            xml: "<filters><filter val=\"10\"/></filters>".into(),
        },
        FilterColumn {
            col: 2,
            attrs: Vec::new(),
            xml: "<top10 val=\"2\"/>".into(),
        },
    ];
    t.filter.sort = Some(SortState {
        attrs: Vec::new(),
        conditions: vec![SortCondition {
            col: 2,
            attrs: vec![("descending".into(), "1".into())],
        }],
    });
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                vec![Some(C::Num(1.0)), Some(C::Num(10.0)), Some(C::Num(5.0))],
                vec![Some(C::Num(2.0)), Some(C::Num(20.0)), Some(C::Num(6.0))],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    assert_eq!(doc.tables()[0].filter, t.filter);
    assert_eq!(doc.tables()[0].style, t.style);
    assert!(
        !doc.dropped_on_save().iter().any(|d| d.contains("filter")),
        "{:?}",
        doc.dropped_on_save()
    );
    // Untouched: saved and read back the same.
    let out = dir.path().join("same.xlsx");
    save_xlsx(&mut doc, &out);
    let back = open_ready(&out);
    assert_eq!(back.tables()[0].filter, t.filter);
    assert_eq!(back.tables()[0].style, t.style);
    // Deleting B: its filter goes (reported), C's filter and sort follow their column.
    doc.delete_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    let f = &doc.tables()[0].filter;
    assert_eq!(f.columns.len(), 1);
    assert_eq!(f.columns[0].col, 1);
    assert_eq!(f.sort.as_ref().unwrap().conditions[0].col, 1);
    let dropped = doc.dropped_on_save();
    assert!(
        dropped
            .iter()
            .any(|d| d.contains("filter on deleted column 'B'") && d.contains("'Sales'")),
        "{dropped:?}"
    );
    // Deleting the sorted column too drops the sort.
    doc.delete_cols(S0, 1, 1).unwrap();
    settle(&mut doc);
    assert!(doc.tables()[0].filter.is_empty());
    assert_eq!(
        doc.dropped_on_save()
            .iter()
            .filter(|d| d.contains("deleted column"))
            .count(),
        3
    );
    // Undo restores the settings and clears the report.
    assert!(doc.undo());
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].filter, t.filter);
    assert!(!doc
        .dropped_on_save()
        .iter()
        .any(|d| d.contains("deleted column")));
}

// ------------------------------------------- formula typed right of a table: calculated column

/// Qty/Price table at A1:B4 (data rows 2-4); `extra` is another cell of the book.
fn qty_price_book(dir: &Path, extra: Option<(usize, usize, f64)>) -> std::path::PathBuf {
    let path = dir.join("calc.xlsx");
    let t = lt((0, 0, 3, 1), &[("Qty", None), ("Price", None)], 0);
    let mut rows: Vec<Vec<Option<C>>> = vec![
        vec![None],
        vec![Some(C::Num(1.0)), Some(C::Num(10.0))],
        vec![Some(C::Num(2.0)), Some(C::Num(20.0))],
        vec![Some(C::Num(3.0)), Some(C::Num(30.0))],
    ];
    if let Some((r, c, v)) = extra {
        rows[r].resize_with(c + 1, || None);
        rows[r][c] = Some(C::Num(v));
    }
    write_book(&path, vec![("S", rows)], &[], std::slice::from_ref(&t));
    path
}

/// A formula typed right of the table, in a data row of an empty column, makes it a
/// calculated column filled down every data row; one undo step takes it all back; a save and
/// reopen keep the column formula and the cells; a row added later gets the formula too.
#[test]
fn formula_right_of_a_table_makes_a_calculated_column() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), None));
    set(&mut doc, S0, 2, 2, "=A3*B3"); // C3, the second data row
    let t = doc.tables()[0].clone();
    assert_eq!((t.range.c1, t.columns.len()), (2, 3));
    assert_eq!(t.columns[2].name, "Column1");
    // Stored for the first data row; every data row holds its own shifted copy.
    assert_eq!(t.columns[2].formula.as_deref(), Some("A2*B2"));
    for (row, want, v) in [
        (1, "=A2*B2", "10"),
        (2, "=A3*B3", "40"),
        (3, "=A4*B4", "90"),
    ] {
        assert_eq!(formula_text(&doc, row, 2), want);
        expect(&mut doc, S0, row, 2, v);
    }
    assert_eq!(text(&doc, S0, 0, 2), "Column1");

    // The whole action is one undo step; redo brings it all back.
    assert!(doc.undo());
    settle(&mut doc);
    let t = doc.tables()[0].clone();
    assert_eq!((t.range.c1, t.columns.len()), (1, 2));
    for row in 0..4 {
        assert_eq!(text(&doc, S0, row, 2), "", "row {row}");
    }
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns[2].formula.as_deref(), Some("A2*B2"));
    expect(&mut doc, S0, 3, 2, "90");

    // Save, reopen: the column formula and the filled cells are there.
    let out = dir.path().join("out.xlsx");
    save_xlsx(&mut doc, &out);
    let mut again = open_ready(&out);
    let t = again.tables()[0].clone();
    assert_eq!(t.range.c1, 2);
    assert_eq!(t.columns[2].formula.as_deref(), Some("A2*B2"));
    for (row, want, v) in [
        (1, "=A2*B2", "10"),
        (2, "=A3*B3", "40"),
        (3, "=A4*B4", "90"),
    ] {
        assert_eq!(formula_text(&again, row, 2), want);
        expect(&mut again, S0, row, 2, v);
    }

    // A row typed below the table later gets the calculated column's formula.
    set(&mut again, S0, 4, 0, "4");
    set(&mut again, S0, 4, 1, "5");
    assert_eq!(again.tables()[0].range.r1, 4);
    assert_eq!(formula_text(&again, 4, 2), "=A5*B5");
    expect(&mut again, S0, 4, 2, "20");
}

/// Absolute references stay put while relative ones shift per row.
#[test]
fn calculated_column_fill_keeps_absolute_references() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), None));
    set(&mut doc, S0, 3, 2, "=A4*$B$2+1");
    assert_eq!(
        doc.tables()[0].columns[2].formula.as_deref(),
        Some("A2*$B$2+1")
    );
    assert_eq!(formula_text(&doc, 1, 2), "=A2*$B$2+1");
    assert_eq!(formula_text(&doc, 2, 2), "=A3*$B$2+1");
    assert_eq!(formula_text(&doc, 3, 2), "=A4*$B$2+1");
}

/// A constant just expands the table; a formula does not convert a column that already holds
/// values in the table's rows (it is then an ordinary edit, as growth needs an empty column).
#[test]
fn only_an_empty_column_is_converted() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), None));
    set(&mut doc, S0, 2, 2, "7");
    let t = doc.tables()[0].clone();
    assert_eq!((t.range.c1, t.columns.len()), (2, 3));
    assert_eq!(t.columns[2].formula, None);
    assert_eq!(text(&doc, S0, 1, 2), "");
    assert_eq!(text(&doc, S0, 3, 2), "");

    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), Some((3, 2, 5.0))));
    set(&mut doc, S0, 2, 2, "=A3*B3");
    let t = doc.tables()[0].clone();
    assert_eq!(t.columns.len(), 2);
    assert!(t.columns.iter().all(|c| c.formula.is_none()));
    assert_eq!(text(&doc, S0, 1, 2), "");
    assert_eq!(text(&doc, S0, 3, 2), "5");

    // A formula typed in the header row is a header name, not a calculated column.
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), None));
    set(&mut doc, S0, 0, 2, "=1+1");
    assert!(doc.tables()[0].columns.iter().all(|c| c.formula.is_none()));
    assert_eq!(text(&doc, S0, 1, 2), "");
}

/// Formulas are recognised as the entry rules do (a leading `=`; `+A3*B3` and a leading
/// space are not formulas in this app, so they only grow the table), and the typed cell is
/// rewritten with the same canonical text as the filled rows.
#[test]
fn calculated_column_uses_entry_rules_and_canonical_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_ready(&qty_price_book(dir.path(), None));
    set(&mut doc, S0, 2, 2, "=a3*b3");
    let t = doc.tables()[0].clone();
    assert_eq!(t.columns[2].formula.as_deref(), Some("A2*B2"));
    for (i, want) in ["=A2*B2", "=A3*B3", "=A4*B4"].iter().enumerate() {
        assert_eq!(formula_text(&doc, 1 + i as u64, 2), *want);
    }
    // Still one undo step, typed cell included.
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns.len(), 2);
    for row in 0..4 {
        assert_eq!(text(&doc, S0, row, 2), "", "row {row}");
    }
    for typed in ["+A3*B3", " =A3*B3"] {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = open_ready(&qty_price_book(dir.path(), None));
        set(&mut doc, S0, 2, 2, typed);
        let t = doc.tables()[0].clone();
        assert_eq!(t.columns.len(), 3, "{typed}");
        assert_eq!(t.columns[2].formula, None, "{typed}");
        assert_eq!(text(&doc, S0, 1, 2), "", "{typed}");
    }
}

/// A long table is filled as calculated blocks, not one edit per row; the values are right,
/// the typed cell keeps its own edit, and one undo takes it all back.
#[test]
fn long_calculated_column_is_filled_in_bulk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.xlsx");
    let n = 10_050u64;
    let t = lt((0, 0, n, 1), &[("Qty", None), ("Price", None)], 0);
    let mut rows: Vec<Vec<Option<C>>> = vec![vec![None]];
    rows.extend((1..=n).map(|i| vec![Some(C::Num(i as f64)), Some(C::Num(2.0))]));
    write_book(&path, vec![("S", rows)], &[], std::slice::from_ref(&t));
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 5, 2, "=A6*B6");
    assert_eq!(doc.tables()[0].columns[2].formula.as_deref(), Some("A2*B2"));
    for row in [1, 5, 6, n] {
        expect(&mut doc, S0, row, 2, &(2 * (row as u32)).to_string());
    }
    assert_eq!(formula_text(&doc, 1, 2), "=A2*B2");
    assert_eq!(formula_text(&doc, n, 2), format!("=A{}*B{}", n + 1, n + 1));
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].columns.len(), 2);
    for row in [1, 5, 6, n] {
        assert_eq!(text(&doc, S0, row, 2), "");
    }
}

/// Rows inserted inside a table get the calculated column's formula (also at the first data
/// row), as one undo step with the insert; outside the data rows nothing is filled.
#[test]
fn inserted_table_rows_get_the_calculated_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let t = lt(
        (0, 0, 3, 2),
        &[("Qty", None), ("Price", None), ("Total", Some("A2*B2"))],
        0,
    );
    let row = |q: f64, p: f64, f: &'static str, v: f64| {
        vec![Some(C::Num(q)), Some(C::Num(p)), Some(C::F(f, Some(v)))]
    };
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                row(1.0, 10.0, "A2*B2", 10.0),
                row(2.0, 20.0, "A3*B3", 40.0),
                row(3.0, 30.0, "A4*B4", 90.0),
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    // In the middle.
    doc.insert_rows(S0, 2, 1).unwrap();
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 4);
    assert_eq!(formula_text(&doc, 2, 2), "=A3*B3");
    assert_eq!(formula_text(&doc, 3, 2), "=A4*B4"); // the old row 3, moved down
    set(&mut doc, S0, 2, 0, "4");
    set(&mut doc, S0, 2, 1, "5");
    expect(&mut doc, S0, 2, 2, "20");
    assert!(doc.undo());
    assert!(doc.undo());
    assert!(doc.undo()); // the insert, as one step with the fill
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(text(&doc, S0, 2, 2), "40");
    // At the first data row.
    doc.insert_rows(S0, 1, 2).unwrap();
    settle(&mut doc);
    for r in [1, 2] {
        assert_eq!(formula_text(&doc, r, 2), format!("=A{}*B{}", r + 1, r + 1));
    }
    assert_eq!(doc.tables()[0].columns[2].formula.as_deref(), Some("A2*B2"));
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(formula_text(&doc, 1, 2), "=A2*B2");
    // Below the table: not a table row, nothing is filled.
    doc.insert_rows(S0, 4, 1).unwrap();
    settle(&mut doc);
    assert_eq!(text(&doc, S0, 4, 2), "");
}

// ---------------------------------------------------------------- paste and fill grow tables

const CALC: &str = "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]";

/// `Sales` at A1:C4 (Qty, Price, Total = Qty*Price as a calculated column; rows 1*10, 2*20,
/// 3*10), `=SUM(Sales[Total])` in E1, and optionally more tables.
fn growing_book(dir: &Path, more: &[vg_core::ListObject]) -> Document {
    let path = dir.join("g.xlsx");
    let t = lt(
        (0, 0, 3, 2),
        &[("Qty", None), ("Price", None), ("Total", Some(CALC))],
        0,
    );
    let row =
        |q: f64, p: f64, t: f64| vec![Some(C::Num(q)), Some(C::Num(p)), Some(C::F(CALC, Some(t)))];
    let first = vec![
        None,
        None,
        None,
        None,
        Some(C::F("SUM(Sales[Total])", Some(80.0))),
    ];
    let mut tables = vec![t];
    tables.extend_from_slice(more);
    let mut rows = vec![
        first,
        row(1.0, 10.0, 10.0),
        row(2.0, 20.0, 40.0),
        row(3.0, 10.0, 30.0),
    ];
    // Rows under the extra tables exist (as empty ones) so that those are kept.
    let last = more.iter().map(|m| m.range.r1 as usize).max().unwrap_or(0);
    while rows.len() <= last {
        rows.push(vec![None]);
    }
    write_book(&path, vec![("S", rows)], &[], &tables);
    open_ready(&path)
}

fn sales_range(doc: &Document) -> (u64, Col, u64, Col) {
    let r = doc.tables()[0].range;
    (r.r0, r.c0, r.r1, r.c1)
}

fn cr(r0: u64, c0: Col, r1: u64, c1: Col) -> vg_core::CellRange {
    vg_core::CellRange { r0, c0, r1, c1 }
}

/// Pasting a block that spans the table's width onto the row below it grows the table over
/// the pasted rows, calculated columns fill into them, formulas over the table recalculate,
/// and one undo step reverts the paste and the growth together.
#[test]
fn pasting_below_a_table_grows_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = growing_book(dir.path(), &[]);
    expect(&mut doc, S0, 0, 4, "80");
    // Qty and Price only (the Total column is pasted empty: its calculated-column formula
    // fills it).
    doc.paste_tsv(S0, (4, 0), "4\t5\t\n6\t7\t").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    assert_eq!(formula_text(&doc, 4, 2), format!("={CALC}"));
    assert_eq!(formula_text(&doc, 5, 2), format!("={CALC}"));
    expect(&mut doc, S0, 4, 2, "20");
    expect(&mut doc, S0, 5, 2, "42");
    expect(&mut doc, S0, 0, 4, "142");
    // One undo step.
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    for (r, c) in [(4, 0), (4, 1), (4, 2), (5, 0), (5, 2)] {
        assert_eq!(text(&doc, S0, r, c), "", "({r},{c})");
    }
    expect(&mut doc, S0, 0, 4, "80");
    assert!(doc.redo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    expect(&mut doc, S0, 0, 4, "142");
    // Pasting values the calculated column does not own overrides it.
    assert!(doc.undo());
    settle(&mut doc);
    doc.paste_tsv(S0, (4, 0), "1\t1\t99").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert_eq!(text(&doc, S0, 4, 2), "99");
}

/// The clipboard paths grow a table the same way: a copied range (all modes but Formats) and
/// external text/HTML.
#[test]
fn clipboard_paste_and_external_paste_grow_a_table() {
    use vg_doc::PasteMode;
    let dir = tempfile::tempdir().unwrap();
    let mut doc = growing_book(dir.path(), &[]);
    // Copy the three data rows' Qty and Price and paste them below: three new rows.
    let clip = doc.copy(S0, cr(1, 0, 3, 2)).unwrap();
    doc.paste(S0, cr(4, 0, 4, 0), &clip, PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 6, 2));
    expect(&mut doc, S0, 6, 2, "30");
    expect(&mut doc, S0, 0, 4, "160");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert_eq!(text(&doc, S0, 6, 0), "");
    // Paste special Formats writes nothing new: no growth.
    doc.paste(S0, cr(4, 0, 4, 0), &clip, PasteMode::Formats)
        .unwrap();
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    // External text.
    doc.paste_external(S0, cr(4, 0, 4, 0), Some("7\t8\t"), None, PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    expect(&mut doc, S0, 4, 2, "56");
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
}

/// A paste that touches the column right of the table across its full height adds columns,
/// named after the pasted header cells; undo reverts it as one step.
#[test]
fn pasting_right_of_a_table_adds_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = growing_book(dir.path(), &[]);
    // Column D is free (E1 holds a formula, so paste at D: header "Note" plus three rows).
    doc.paste_tsv(S0, (0, 3), "Note\na\nb\nc").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 3));
    assert_eq!(column_names(&doc), ["Qty", "Price", "Total", "Note"]);
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert_eq!(column_names(&doc), ["Qty", "Price", "Total"]);
    assert_eq!(text(&doc, S0, 0, 3), "");
    // A duplicate header text is renamed, and the header cell shows the new name.
    doc.paste_tsv(S0, (0, 3), "qty\n1\n2\n3").unwrap();
    settle(&mut doc);
    assert_eq!(column_names(&doc), ["Qty", "Price", "Total", "Column1"]);
    assert_eq!(text(&doc, S0, 0, 3), "Column1");
    // Not the full height: nothing grows.
    assert!(doc.undo());
    doc.paste_tsv(S0, (1, 3), "1\n2").unwrap();
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
}

/// Fill Down and Fill Right (and a fill-handle drag) past the table's edge grow it; the
/// calculated column fills the new rows; each is one undo step.
#[test]
fn fill_next_to_a_table_grows_it() {
    use vg_doc::FillMode;
    let dir = tempfile::tempdir().unwrap();
    let mut doc = growing_book(dir.path(), &[]);
    // Fill Down from the last data row over two rows below.
    doc.fill_down(S0, cr(3, 0, 5, 2)).unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    assert_eq!(text(&doc, S0, 5, 0), "3");
    expect(&mut doc, S0, 5, 2, "30");
    expect(&mut doc, S0, 0, 4, "140");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert_eq!(text(&doc, S0, 5, 0), "");
    expect(&mut doc, S0, 0, 4, "80");
    assert!(doc.redo());
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    assert!(doc.undo());

    // Fill-handle drag of the last data row (A4:C4) down by one row: the formula is copied.
    doc.fill_series(S0, cr(3, 0, 3, 2), cr(3, 0, 4, 2), FillMode::Copy)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    expect(&mut doc, S0, 4, 2, "30");
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));

    // Ctrl+D on the row below (copies the row above into it) is a fill too.
    doc.fill_copy(S0, cr(4, 0, 4, 2), vg_doc::FillDir::Down)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert!(doc.undo());

    // Fill Right over the full height: column D takes the Total column's cells.
    doc.fill_right(S0, cr(0, 2, 3, 3)).unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 3));
    assert_eq!(column_names(&doc), ["Qty", "Price", "Total", "Column1"]);
    assert_eq!(text(&doc, S0, 0, 3), "Column1");
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert_eq!(column_names(&doc), ["Qty", "Price", "Total"]);
    assert_eq!(text(&doc, S0, 0, 3), "");
}

/// A paste or fill that would run into another table, cross a merged cell, or does not span the
/// table (or sits below a totals row) leaves the table alone; the paste/fill itself still works.
#[test]
fn bulk_edits_do_not_grow_a_table_into_another_table_or_a_merge() {
    use vg_doc::{FillMode, MergeKind};
    let dir = tempfile::tempdir().unwrap();
    // `Other` starts two rows below `Sales` (A6:B7), with a free row between.
    let other = list_object("Other", S0, (5, 0, 6, 1), &["X", "Y"]);
    let mut doc = growing_book(dir.path(), std::slice::from_ref(&other));
    // Rows 4..5 (A5:B6) would take over Other's header row.
    doc.paste_tsv(S0, (4, 0), "1\t2\t3\n4\t5\t6").unwrap();
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(doc.tables()[1].range, other.range);
    assert_eq!(text(&doc, S0, 4, 0), "1");
    assert!(doc.undo());
    // Same for a fill down over Other.
    doc.fill_down(S0, cr(3, 0, 5, 2)).unwrap();
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert!(doc.undo());
    // One row only fits (A5:B5, the free row): growth is fine there.
    doc.paste_tsv(S0, (4, 0), "1\t2\t3").unwrap();
    assert_eq!(doc.tables()[0].range.r1, 4);
    assert!(doc.undo());
    assert_eq!(doc.tables()[0].range.r1, 3);

    // A merged cell straddling the edge of the new area (C5:D5 reaches past the table's last
    // column): neither a paste nor a fill that writes C5 grows the table.
    doc.merge(S0, cr(4, 2, 4, 3), MergeKind::Merge).unwrap();
    assert!(doc.paste_tsv(S0, (4, 0), "1\t2\t3").is_ok());
    assert_eq!(
        doc.tables()[0].range.r1,
        3,
        "the merge crosses the new row's edge"
    );
    assert!(doc.undo());
    doc.fill_series(S0, cr(3, 0, 3, 2), cr(3, 0, 4, 2), FillMode::Copy)
        .unwrap();
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(text(&doc, S0, 4, 0), "3", "the fill itself still happened");
    assert!(doc.undo());
}

/// A table with a totals row does not grow downwards from a paste either; one column wider is
/// fine.
#[test]
fn pasting_below_a_totals_row_does_not_grow_a_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.xlsx");
    let mut t = lt((0, 0, 3, 0), &[("Qty", None)], 1);
    t.columns[0].totals_function = Some("sum".into());
    write_book(
        &path,
        vec![(
            "S",
            vec![
                vec![None],
                vec![Some(C::Num(1.0))],
                vec![Some(C::Num(2.0))],
                vec![Some(C::F("SUBTOTAL(109,Sales[Qty])", Some(3.0)))],
            ],
        )],
        &[],
        std::slice::from_ref(&t),
    );
    let mut doc = open_ready(&path);
    doc.paste_tsv(S0, (4, 0), "5\n6").unwrap();
    assert_eq!(doc.tables()[0].range.r1, 3);
    assert_eq!(text(&doc, S0, 5, 0), "6");
    doc.paste_tsv(S0, (0, 1), "N\n1\n2\n3").unwrap();
    assert_eq!(doc.tables()[0].range.c1, 1);
}

// ------------------------------------------------------- table growth inherits formats

/// Italic on B2:B4 and "0.00" on C2:C4 of `growing_book`.
fn formatted_growing_book(dir: &Path) -> Document {
    let mut doc = growing_book(dir, &[]);
    doc.set_style(
        S0,
        cr(1, 1, 3, 1),
        &vg_doc::StylePatch {
            italic: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    doc.set_numfmt(S0, cr(1, 2, 3, 2), "0.00").unwrap();
    doc
}

fn assert_inherited(doc: &Document, row: u64) {
    assert!(doc.cell_xf(S0, row, 1).italic, "B{} italic", row + 1);
    assert!(!doc.cell_xf(S0, row, 0).italic, "A{} not italic", row + 1);
    assert_eq!(
        doc.cell_numfmt(S0, row, 2).as_deref(),
        Some("0.00"),
        "C{}",
        row + 1
    );
}

/// A full-width paste below the table keeps the table's formats on the new row; one undo.
#[test]
fn pasted_table_row_inherits_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = formatted_growing_book(dir.path());
    doc.paste_external(
        S0,
        cr(4, 0, 4, 0),
        Some("7\t8\t"),
        None,
        vg_doc::PasteMode::All,
    )
    .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert_eq!(text(&doc, S0, 4, 1), "8");
    assert_inherited(&doc, 4);
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert!(!doc.cell_xf(S0, 4, 1).italic);
    assert_eq!(
        doc.cell_numfmt(S0, 4, 2).as_deref().unwrap_or("General"),
        "General"
    );
    assert_eq!(text(&doc, S0, 4, 0), "");
}

/// Same for TSV paste, several rows, and a paste of cells that carry their own formats.
#[test]
fn paste_tsv_and_paste_all_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = formatted_growing_book(dir.path());
    doc.paste_tsv(S0, (4, 0), "1\t2\t\n3\t4\t\n").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    assert_inherited(&doc, 4);
    assert_inherited(&doc, 5);
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));

    // Paste All of cells from the document brings its own formats: they win.
    doc.set_style(
        S0,
        cr(0, 5, 0, 7),
        &vg_doc::StylePatch {
            bold: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    doc.set_cell(S0, 0, 5, "1").unwrap();
    doc.set_cell(S0, 0, 6, "2").unwrap();
    doc.set_cell(S0, 0, 7, "3").unwrap();
    let clip = doc.copy(S0, cr(0, 5, 0, 7)).unwrap();
    doc.paste(S0, cr(4, 0, 4, 0), &clip, vg_doc::PasteMode::All)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert!(doc.cell_xf(S0, 4, 1).bold && !doc.cell_xf(S0, 4, 1).italic);
    assert!(doc.undo());
    // Paste Values from the document does not bring formats: the table's apply.
    doc.paste(S0, cr(4, 0, 4, 0), &clip, vg_doc::PasteMode::Values)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert_inherited(&doc, 4);
    assert!(!doc.cell_xf(S0, 4, 1).bold);
}

/// Fill Down and a fill-handle drag past the table's edge.
#[test]
fn filled_table_rows_inherit_formats() {
    use vg_doc::FillMode;
    let dir = tempfile::tempdir().unwrap();
    let mut doc = formatted_growing_book(dir.path());
    doc.fill_down(S0, cr(3, 0, 5, 2)).unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 5, 2));
    assert_inherited(&doc, 4);
    assert_inherited(&doc, 5);
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert!(!doc.cell_xf(S0, 4, 1).italic);
    doc.fill_series(S0, cr(3, 0, 3, 2), cr(3, 0, 4, 2), FillMode::Copy)
        .unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert_inherited(&doc, 4);
}

/// Typing below the table, and in the column to its right; each one undo step.
#[test]
fn typed_table_growth_inherits_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = formatted_growing_book(dir.path());
    doc.set_cell(S0, 4, 0, "5").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 4, 2));
    assert_inherited(&doc, 4);
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert!(!doc.cell_xf(S0, 4, 1).italic);
    assert_eq!(text(&doc, S0, 4, 0), "");

    // A new column takes the formats of the column to its left.
    doc.set_cell(S0, 0, 3, "Extra").unwrap();
    settle(&mut doc);
    assert_eq!(sales_range(&doc), (0, 0, 3, 3));
    assert_eq!(doc.cell_numfmt(S0, 2, 3).as_deref(), Some("0.00"));
    assert!(doc.undo());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert_eq!(
        doc.cell_numfmt(S0, 2, 3).as_deref().unwrap_or("General"),
        "General"
    );
}

/// Dragging the fill handle of the last data row to the last sheet row grows the table over
/// the whole sheet height (formats and calculated column included) within the budget.
/// Timed; run in release: `cargo test --release -p vg-doc --test xlsx_recalc -- --ignored fill_series_to_last_row`.
#[test]
#[ignore = "timing run, release builds only"]
fn fill_series_to_last_row_grows_table_fast() {
    use vg_doc::FillMode;
    let dir = tempfile::tempdir().unwrap();
    let mut doc = formatted_growing_book(dir.path());
    let last = 1_048_575;
    let t0 = Instant::now();
    doc.fill_series(S0, cr(3, 0, 3, 2), cr(3, 0, last, 2), FillMode::Copy)
        .unwrap();
    let fill = t0.elapsed();
    assert_eq!(sales_range(&doc), (0, 0, last, 2));
    assert_inherited(&doc, last);
    eprintln!("fill_series to row 1,048,576: {fill:?}");
    let t1 = Instant::now();
    assert!(doc.undo());
    eprintln!("undo: {:?}", t1.elapsed());
    assert_eq!(sales_range(&doc), (0, 0, 3, 2));
    assert!(
        fill < Duration::from_secs(5),
        "fill took {fill:?} (budget 5 s)"
    );
}

/// Typing a formula again over itself recalculates it: a volatile one gets a new value.
#[test]
fn retyping_a_volatile_formula_recalculates_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = book(dir.path(), "r.xlsx", &[(0, 1, "1")]);
    let mut doc = open_ready(&path);
    set(&mut doc, S0, 10, 8, "=RAND()");
    settle(&mut doc);
    let first = text(&doc, S0, 10, 8);
    assert!(!first.is_empty());
    let mut changed = false;
    for _ in 0..5 {
        set(&mut doc, S0, 10, 8, "=RAND()");
        settle(&mut doc);
        changed |= text(&doc, S0, 10, 8) != first;
    }
    assert!(changed, "=RAND() typed over itself kept {first}");
}
