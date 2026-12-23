//! Row/column insert and delete over the real backends (vg-csv, vg-xlsx, vg-formula, vg-fn).
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellFlags, CellWindow, Col, GridModel, MemTable, NoopNotifier, Notifier, SheetId, StyleSheet,
    TableSource, Value,
};
use vg_doc::testkit::FormulaTable;
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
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
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_indexed(g: &Arc<dyn GridModel>) {
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until cell (r, c) shows `want` (formulas settle in the background).
fn expect(g: &Arc<dyn GridModel>, r: u64, c: Col, want: &str) {
    let start = Instant::now();
    loop {
        let mut w = CellWindow::new(r..r + 1, c..c + 1);
        g.fetch(r..r + 1, c..c + 1, &mut w);
        let (t, cell) = w.get(r, c).expect("fetched");
        if t == want && !cell.flags.contains(CellFlags::PENDING) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "({r},{c}) shows {t:?}, want {want:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn csv() -> SaveFormat {
    SaveFormat::Csv {
        delimiter: b',',
        bom: false,
    }
}

#[test]
fn csv_insert_delete_rows_with_formulas_save_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    std::fs::write(&path, "a,b\n1,10\n2,20\n3,30\n4,40\n5,50\n").unwrap();
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    for r in 0..5u64 {
        doc.set_cell(S0, r, 3, &format!("{}", r + 1)).unwrap();
    }
    doc.set_cell(S0, 0, 2, "=SUM(D1:D5)").unwrap();
    doc.set_cell(S0, 1, 2, "=$B$4*2").unwrap();
    doc.set_cell(S0, 2, 2, "=A5+0").unwrap();
    expect(&g, 0, 2, "15");
    expect(&g, 1, 2, "80");
    expect(&g, 2, 2, "5");

    doc.insert_rows(S0, 1, 2).unwrap();
    assert_eq!(g.shape().rows, 7);
    assert_eq!(g.edit_text(0, 2), "=SUM(D1:D7)");
    assert_eq!(g.edit_text(3, 2), "=$B$6*2");
    assert_eq!(g.edit_text(4, 2), "=A7+0");
    expect(&g, 1, 0, "");
    expect(&g, 3, 0, "2");
    expect(&g, 0, 2, "15");
    expect(&g, 3, 2, "80");
    expect(&g, 4, 2, "5");
    doc.set_cell(S0, 1, 3, "100").unwrap();
    expect(&g, 0, 2, "115");

    // Delete the rows holding A6 and A7 (old rows 4 and 5): their references die.
    doc.delete_rows(S0, 5, 2).unwrap();
    assert_eq!(g.edit_text(0, 2), "=SUM(D1:D5)");
    assert_eq!(g.edit_text(3, 2), "=#REF!*2");
    assert_eq!(g.edit_text(4, 2), "=#REF!+0");
    expect(&g, 0, 2, "106");
    expect(&g, 4, 2, "#REF!");

    let out = dir.path().join("out.csv");
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "a,b,C,D\r\n1,10,106,1\r\n,,,100\r\n,,,\r\n2,20,#REF!,2\r\n3,30,#REF!,3\r\n"
    );
    // The saved file is the new source: plain rows, identity coordinates.
    let g = doc.grid(S0);
    wait_indexed(&g);
    assert!(!doc.is_dirty());
    assert_eq!(g.shape().rows, 5);
    expect(&g, 3, 0, "2");
    doc.delete_rows(S0, 1, 2).unwrap();
    expect(&g, 1, 0, "2");
    doc.undo();
    expect(&g, 1, 3, "100");
}

#[test]
fn csv_column_edits_move_headers_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cols.csv");
    std::fs::write(&path, "x,y,z\n1,2,3\n4,5,6\n").unwrap();
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    doc.set_cell(S0, 0, 3, "=A1+C1").unwrap();
    expect(&g, 0, 3, "4");
    doc.insert_cols(S0, 1, 1).unwrap();
    assert_eq!(g.col_header(0), "x");
    assert_eq!(g.col_header(2), "y");
    assert_eq!(g.edit_text(0, 4), "=A1+D1");
    expect(&g, 0, 4, "4");
    doc.set_cell(S0, 1, 1, "new").unwrap();
    doc.delete_cols(S0, 3, 1).unwrap(); // z
    assert_eq!(g.edit_text(0, 3), "=A1+#REF!");
    let out = dir.path().join("cols_out.csv");
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "x,B,y,D\r\n1,,2,#REF!\r\n4,new,5,\r\n"
    );
}

#[test]
fn new_workbook_formulas_survive_xlsx_save_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..5u64 {
        doc.set_cell(S0, r, 0, &format!("{}", (r + 1) * 10))
            .unwrap();
    }
    doc.set_cell(S0, 0, 1, "=SUM(A1:A5)").unwrap();
    doc.set_cell(S0, 1, 1, "=$A$3*2").unwrap();
    doc.insert_cols(S0, 0, 1).unwrap();
    doc.delete_rows(S0, 1, 1).unwrap(); // the row holding A2 = 20
    let g = doc.grid(S0);
    assert_eq!(g.edit_text(0, 2), "=SUM(B1:B4)");
    expect(&g, 0, 2, "130");
    expect(&g, 1, 1, "30");
    // The formula that sat in the deleted row is gone; =$A$3*2 was in it.
    assert_eq!(g.edit_text(1, 2), "");
    doc.undo();
    assert_eq!(g.edit_text(1, 2), "=$B$3*2");
    expect(&g, 1, 2, "60");
    doc.insert_rows(S0, 0, 1).unwrap();
    assert_eq!(g.edit_text(2, 2), "=$B$4*2");
    let out = dir.path().join("book.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let doc2 = Document::open(&out, noop()).unwrap();
    let g2 = doc2.grid(S0);
    wait_indexed(&g2);
    assert_eq!(g2.edit_text(1, 2), "=SUM(B2:B6)");
    assert_eq!(g2.edit_text(2, 2), "=$B$4*2");
    expect(&g2, 1, 2, "150");
    expect(&g2, 2, 2, "60");
    expect(&g2, 0, 1, "");
}

/// A two-sheet XLSX whose formulas live in the file (source formulas) and refer across sheets.
fn write_book(path: &std::path::Path) {
    let data = MemTable::from_rows(
        None,
        (0..5)
            .map(|r| vec![Value::Number((r + 1) as f64), Value::Number(100.0)])
            .collect(),
    );
    let calc = FormulaTable {
        table: MemTable::from_rows(
            None,
            vec![vec![
                Value::Number(6.0),
                Value::Number(15.0),
                Value::Number(3.0),
            ]],
        ),
        formulas: [
            ((0, 0), "Data!A3*2".to_string()),
            ((0, 1), "SUM(Data!A1:A5)".to_string()),
            ((0, 2), "Data!$A$3".to_string()),
        ]
        .into_iter()
        .collect(),
    };
    let feeds = [
        vg_xlsx::TableFeed::new(&data as &dyn TableSource, "Data"),
        vg_xlsx::TableFeed::new(&calc as &dyn TableSource, "Calc"),
    ];
    let refs: Vec<&dyn vg_core::SheetFeed> =
        feeds.iter().map(|f| f as &dyn vg_core::SheetFeed).collect();
    vg_xlsx::write_workbook(
        path,
        &vg_xlsx::WriteBook {
            sheets: &refs,
            styles: &StyleSheet::default(),
            names: &[],
            tables: &[],
            keep: None,
        },
        &vg_xlsx::WriteOptions::default(),
        &vg_core::Cancel::new(),
        &|_| {},
    )
    .unwrap();
}

#[test]
fn xlsx_source_formulas_across_sheets_are_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.xlsx");
    write_book(&path);
    let mut doc = Document::open(&path, noop()).unwrap();
    let calc = doc.grid(SheetId(1));
    wait_indexed(&calc);
    wait_indexed(&doc.grid(S0));
    assert_eq!(calc.edit_text(0, 0), "=Data!A3*2");
    doc.insert_rows(S0, 0, 2).unwrap();
    assert_eq!(calc.edit_text(0, 0), "=Data!A5*2");
    assert_eq!(calc.edit_text(0, 1), "=SUM(Data!A3:A7)");
    assert_eq!(calc.edit_text(0, 2), "=Data!$A$5");
    expect(&calc, 0, 0, "6");
    expect(&calc, 0, 1, "15");
    doc.delete_rows(S0, 3, 1).unwrap(); // Data row holding 2
    expect(&calc, 0, 1, "13");
    assert_eq!(calc.edit_text(0, 1), "=SUM(Data!A3:A6)");
    let out = dir.path().join("two_out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let doc2 = Document::open(&out, noop()).unwrap();
    let c2 = doc2.grid(SheetId(1));
    wait_indexed(&c2);
    assert_eq!(c2.edit_text(0, 0), "=Data!A4*2");
    assert_eq!(c2.edit_text(0, 1), "=SUM(Data!A3:A6)");
    assert_eq!(c2.edit_text(0, 2), "=Data!$A$4");
    expect(&c2, 0, 1, "13");
    let d2 = doc2.grid(S0);
    expect(&d2, 0, 0, "");
    expect(&d2, 2, 0, "1");
    expect(&d2, 3, 0, "3");
    // The save re-opened the document from the new file: a fresh, clean history.
    assert!(!doc.is_dirty());
    assert!(!doc.undo());
}

/// A 3D reference spanning only the edited sheet is rewritten like an ordinary reference to
/// it, also in its quoted form (`'My S:My S'!A1`) on another sheet; one spanning several
/// sheets is left alone.
#[test]
fn quoted_single_sheet_3d_references_follow_inserted_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("3d.xlsx");
    let data = MemTable::from_rows(
        None,
        (0..3)
            .map(|r| vec![Value::Number((r + 1) as f64)])
            .collect(),
    );
    let calc = FormulaTable {
        table: MemTable::from_rows(None, vec![vec![Value::Number(1.0), Value::Number(2.0)]]),
        formulas: [
            ((0, 0), "SUM('My S:My S'!A1)".to_string()),
            ((0, 1), "SUM('My S:Calc'!A2)".to_string()),
        ]
        .into_iter()
        .collect(),
    };
    let feeds = [
        vg_xlsx::TableFeed::new(&data as &dyn TableSource, "My S"),
        vg_xlsx::TableFeed::new(&calc as &dyn TableSource, "Calc"),
    ];
    let refs: Vec<&dyn vg_core::SheetFeed> =
        feeds.iter().map(|f| f as &dyn vg_core::SheetFeed).collect();
    vg_xlsx::write_workbook(
        &path,
        &vg_xlsx::WriteBook {
            sheets: &refs,
            styles: &StyleSheet::default(),
            names: &[],
            tables: &[],
            keep: None,
        },
        &vg_xlsx::WriteOptions::default(),
        &vg_core::Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let mut doc = Document::open(&path, noop()).unwrap();
    let c = doc.grid(SheetId(1));
    wait_indexed(&c);
    wait_indexed(&doc.grid(S0));
    doc.insert_rows(S0, 0, 2).unwrap();
    assert_eq!(c.edit_text(0, 0), "=SUM('My S:My S'!A3)");
    expect(&c, 0, 0, "1");
    assert_eq!(c.edit_text(0, 1), "=SUM('My S:Calc'!A2)");
}

/// Review finding: a ragged CSV only learns about its wider records while reading them; a
/// column edit made before that must not hide or drop those columns.
#[test]
fn ragged_csv_columns_found_after_a_column_edit_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ragged.csv");
    let mut s = String::from("a,b\n");
    // Past the ~1 MB head that is parsed when the file opens.
    for i in 0..300_000 {
        s.push_str(&format!("{i},x\n"));
    }
    s.push_str("last,y,extra1,extra2\n");
    std::fs::write(&path, s).unwrap();
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    let before = g.shape().cols;
    assert_eq!(before, 2, "the wide record is not known yet");
    doc.insert_cols(S0, 0, 1).unwrap();
    // Reading the last record reveals its extra fields.
    expect(&g, 300_000, 1, "last");
    expect(&g, 300_000, 3, "extra1");
    expect(&g, 300_000, 4, "extra2");
    assert_eq!(g.shape().cols, 5);
    let out = dir.path().join("ragged_out.csv");
    let id = doc.save(&out, csv(), SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let text = std::fs::read_to_string(&out).unwrap();
    let last = text.lines().last().unwrap();
    assert_eq!(last, ",last,y,extra1,extra2");
}
