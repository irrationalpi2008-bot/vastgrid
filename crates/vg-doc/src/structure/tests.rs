//! Structural edits over the mock backend (MemTable / mock XLSX sources).
use super::*;
use crate::testkit::{
    mock_from_formula_free, mock_from_table, mock_open, FormulaTable, MockFormulas,
};
use crate::{grid::plain_text, DocEvent, JobId, JobResult, SaveFormat, SaveScope};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellFlags, CellProvider, CellWindow, CmpOp, DateSystem, MemTable, NoopNotifier,
    Notifier, Pred, TableSource,
};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

/// 6 x 4 numbers: cell (r, c) = r * 10 + c.
fn grid_rows() -> Vec<Vec<Value>> {
    (0..6)
        .map(|r| (0..4).map(|c| Value::Number((r * 10 + c) as f64)).collect())
        .collect()
}

fn doc_over(formulas: &[((u64, u32), &str)]) -> Document {
    let header = Some((0..4).map(|c| format!("H{c}")).collect());
    let src = FormulaTable {
        table: MemTable::from_rows(header, grid_rows()),
        formulas: formulas.iter().map(|(k, f)| (*k, f.to_string())).collect(),
    };
    mock_from_table(Arc::new(src), noop())
}

/// Displayed text once the formula engine has settled (no PENDING flag).
fn shown(doc: &Document, sheet: SheetId, r: u64, c: Col) -> String {
    let g = doc.grid(sheet);
    let start = Instant::now();
    loop {
        let mut w = CellWindow::new(r..r + 1, c..c + 1);
        g.fetch(r..r + 1, c..c + 1, &mut w);
        let (t, cell) = w.get(r, c).expect("fetched");
        if !cell.flags.contains(CellFlags::PENDING) || start.elapsed() > Duration::from_secs(2) {
            return t.to_string();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn edit(doc: &Document, r: u64, c: Col) -> String {
    doc.grid(S0).edit_text(r, c)
}

fn col(doc: &Document, c: Col, rows: u64) -> Vec<String> {
    (0..rows).map(|r| shown(doc, S0, r, c)).collect()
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
        assert!(start.elapsed() < Duration::from_secs(20), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn axis_map_insert_delete_and_inverse() {
    let mut m = AxisMap::identity(10);
    m.insert(3, 2);
    assert_eq!(m.len(), 12);
    assert_eq!(m.get(2), Some(2));
    assert_eq!(m.get(3), None);
    assert_eq!(m.get(4), None);
    assert_eq!(m.get(5), Some(3));
    assert_eq!(m.get(11), Some(9));
    assert_eq!(m.get(12), None);
    m.delete(4, 3); // one inserted row and source rows 3, 4
    assert_eq!(m.len(), 9);
    assert_eq!(m.get(3), None);
    assert_eq!(m.get(4), Some(5));
    let inv = m.inverse();
    assert_eq!(inv.get(3), None);
    assert_eq!(inv.get(5), Some(4));
    assert_eq!(inv.get(9), Some(8));
    m.delete(3, 1);
    m.insert(3, 2);
    m.delete(3, 2);
    assert_eq!(m.len(), 8);
    let segs: Vec<_> = m.segments(0..8).collect();
    assert_eq!(segs.len(), 2);
    // Back to identity after undoing the same edit.
    let mut m = AxisMap::identity(5);
    m.insert(2, 3);
    m.delete(2, 3);
    assert!(m.is_identity(5));
}

#[test]
fn insert_rows_moves_data_edits_and_formulas() {
    let mut doc = doc_over(&[]);
    doc.set_cell(S0, 4, 0, "x").unwrap();
    doc.set_cell(S0, 0, 3, "=A5*2").unwrap(); // A5 = 40 originally, edited to x
    doc.set_cell(S0, 1, 3, "=SUM(B1:B6)").unwrap();
    doc.set_cell(S0, 2, 3, "=$B$3+1").unwrap();
    doc.set_cell(S0, 4, 0, "40").unwrap();
    assert_eq!(shown(&doc, S0, 0, 3), "80");
    let epoch = doc.grid(S0).epoch();
    doc.insert_rows(S0, 2, 2).unwrap();
    assert!(doc.grid(S0).epoch() > epoch);
    assert_eq!(doc.grid(S0).shape().rows, 8);
    assert_eq!(col(&doc, 0, 8), ["0", "10", "", "", "20", "30", "40", "50"]);
    assert_eq!(edit(&doc, 0, 3), "=A7*2");
    assert_eq!(edit(&doc, 1, 3), "=SUM(B1:B8)");
    assert_eq!(edit(&doc, 4, 3), "=$B$5+1");
    assert_eq!(shown(&doc, S0, 0, 3), "80");
    assert_eq!(shown(&doc, S0, 1, 3), "156");
    assert_eq!(shown(&doc, S0, 4, 3), "22");
    // Inserted rows read blank everywhere and take edits.
    assert_eq!(shown(&doc, S0, 2, 1), "");
    doc.set_cell(S0, 2, 1, "4").unwrap();
    assert_eq!(shown(&doc, S0, 1, 3), "160");
    // Undo restores everything, redo re-applies.
    doc.undo();
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 6);
    assert_eq!(edit(&doc, 0, 3), "=A5*2");
    assert_eq!(shown(&doc, S0, 1, 3), "156");
    assert_eq!(shown(&doc, S0, 2, 3), "22");
    doc.redo();
    assert_eq!(edit(&doc, 1, 3), "=SUM(B1:B8)");
    assert_eq!(col(&doc, 0, 3), ["0", "10", ""]);
}

#[test]
fn delete_rows_gives_ref_errors_and_shrinks_ranges() {
    let mut doc = doc_over(&[]);
    doc.set_cell(S0, 0, 3, "=A3*2").unwrap();
    doc.set_cell(S0, 1, 3, "=SUM(A1:A6)").unwrap();
    doc.set_cell(S0, 5, 3, "=A6+1").unwrap();
    doc.delete_rows(S0, 2, 2).unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 4);
    assert_eq!(col(&doc, 0, 4), ["0", "10", "40", "50"]);
    assert_eq!(edit(&doc, 0, 3), "=#REF!*2");
    assert_eq!(shown(&doc, S0, 0, 3), "#REF!");
    assert_eq!(edit(&doc, 1, 3), "=SUM(A1:A4)");
    assert_eq!(shown(&doc, S0, 1, 3), "100");
    assert_eq!(edit(&doc, 3, 3), "=A4+1");
    assert_eq!(shown(&doc, S0, 3, 3), "51");
    // Deleting everything is allowed.
    doc.delete_rows(S0, 0, 100).unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 0);
    doc.undo();
    doc.undo();
    assert_eq!(col(&doc, 0, 6), ["0", "10", "20", "30", "40", "50"]);
    assert_eq!(edit(&doc, 0, 3), "=A3*2");
    assert_eq!(shown(&doc, S0, 0, 3), "40");
}

#[test]
fn appended_rows_shift_and_shrink() {
    let mut doc = doc_over(&[]);
    doc.set_cell(S0, 8, 0, "tail").unwrap(); // appended rows 6..=8
    assert_eq!(doc.grid(S0).shape().rows, 9);
    doc.insert_rows(S0, 7, 2).unwrap(); // inside the appended rows: no row map needed
    assert_eq!(doc.grid(S0).shape().rows, 11);
    assert_eq!(shown(&doc, S0, 10, 0), "tail");
    doc.delete_rows(S0, 4, 4).unwrap(); // two source rows and two appended rows
    assert_eq!(doc.grid(S0).shape().rows, 7);
    assert_eq!(col(&doc, 0, 7), ["0", "10", "20", "30", "", "", "tail"]);
    doc.set_cell(S0, 9, 1, "more").unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 10);
    doc.undo();
    doc.undo();
    doc.undo();
    assert_eq!(doc.grid(S0).shape().rows, 9);
    assert_eq!(shown(&doc, S0, 8, 0), "tail");
}

#[test]
fn column_edits_move_headers_formats_and_formulas() {
    let mut doc = doc_over(&[]);
    doc.set_numfmt(
        S0,
        CellRange {
            r0: 0,
            c0: 2,
            r1: 5,
            c1: 2,
        },
        "0.00",
    )
    .unwrap();
    doc.set_cell(S0, 0, 3, "=C1+B1").unwrap();
    doc.insert_cols(S0, 1, 1).unwrap();
    let g = doc.grid(S0);
    assert_eq!(g.shape().cols, 5);
    let headers: Vec<String> = (0..5).map(|c| g.col_header(c)).collect();
    assert_eq!(headers, ["H0", "B", "H1", "H2", "H3"]);
    assert_eq!(shown(&doc, S0, 1, 0), "10");
    assert_eq!(shown(&doc, S0, 1, 1), "");
    assert_eq!(shown(&doc, S0, 1, 2), "11");
    assert_eq!(shown(&doc, S0, 1, 3), "12.00");
    assert_eq!(edit(&doc, 0, 4), "=D1+C1");
    assert_eq!(shown(&doc, S0, 0, 4), "3");
    doc.delete_cols(S0, 2, 1).unwrap(); // H1 (old column B)
    assert_eq!(edit(&doc, 0, 3), "=C1+#REF!");
    assert_eq!(shown(&doc, S0, 1, 2), "12.00");
    let headers: Vec<String> = (0..4).map(|c| g.col_header(c)).collect();
    assert_eq!(headers, ["H0", "B", "H2", "H3"]);
    // Sort/filter/stats read the mapped table.
    let id = doc.filter(S0, Pred::Cmp(2, CmpOp::Gt, Value::Number(35.0)));
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    assert_eq!(g.shape().rows, 2);
    assert_eq!(shown(&doc, S0, 0, 0), "40");
    doc.clear_view(S0);
    doc.undo();
    doc.undo();
    assert_eq!(edit(&doc, 0, 3), "=C1+B1");
    assert_eq!(shown(&doc, S0, 1, 2), "12.00");
    assert_eq!(g.col_header(1), "H1");
}

#[test]
fn source_formulas_are_rewritten_and_materialised() {
    // D1 = A5*2 and D2 = SUM(A1:A2) are stored in the source with cached values.
    let mut doc = doc_over(&[((0, 3), "A5*2"), ((1, 3), "SUM(A1:A2)")]);
    assert_eq!(shown(&doc, S0, 0, 3), "3"); // cached source value, not recalculated
    assert_eq!(edit(&doc, 0, 3), "=A5*2");
    doc.insert_rows(S0, 2, 1).unwrap();
    // D1 changed text: now an overlay formula, recalculated (A6 = 40).
    assert_eq!(edit(&doc, 0, 3), "=A6*2");
    assert_eq!(shown(&doc, S0, 0, 3), "80");
    // D2 is unaffected: still the source formula with its cached value.
    assert_eq!(edit(&doc, 1, 3), "=SUM(A1:A2)");
    assert_eq!(shown(&doc, S0, 1, 3), "13");
    {
        let sh = doc.shared.sheet(S0).unwrap();
        let st = sh.state.read().unwrap();
        assert!(st.data.overlay.cells.contains_key(&(0, 3)));
        assert!(!st.data.overlay.cells.contains_key(&(1, 3)));
    }
    // A second edit uses the source text where it is still in force.
    doc.insert_rows(S0, 1, 1).unwrap();
    assert_eq!(edit(&doc, 0, 3), "=A7*2");
    assert_eq!(edit(&doc, 2, 3), "=SUM(A1:A3)");
    doc.undo();
    doc.undo();
    assert_eq!(edit(&doc, 0, 3), "=A5*2");
    assert_eq!(shown(&doc, S0, 0, 3), "3");
}

#[test]
fn formula_blocks_split_move_and_shrink() {
    let n = 20_000u64;
    let src: Arc<dyn TableSource> = Arc::new(MemTable::synthetic(n, 1));
    let mut doc = mock_from_table(src, noop());
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(
        S0,
        CellRange {
            r0: 0,
            c0: 1,
            r1: n - 1,
            c1: 1,
        },
    )
    .unwrap();
    let blocks = |doc: &Document| {
        let sh = doc.shared.sheet(S0).unwrap();
        let st = sh.state.read().unwrap();
        (
            st.blocks.iter().map(|b| b.range).collect::<Vec<_>>(),
            st.data.overlay.cells.len(),
        )
    };
    assert_eq!(blocks(&doc).0.len(), 1);
    let before_500 = shown(&doc, S0, 500, 1);
    doc.insert_rows(S0, 100, 5).unwrap();
    let (b, cells) = blocks(&doc);
    assert_eq!(b.len(), 2, "{b:?}");
    assert_eq!(cells, 1);
    assert_eq!(edit(&doc, 99, 1), "=A100*2");
    assert_eq!(edit(&doc, 102, 1), "");
    assert_eq!(edit(&doc, 505, 1), "=A506*2");
    assert_eq!(shown(&doc, S0, 505, 1), before_500);
    assert_eq!(shown(&doc, S0, 102, 1), "");
    doc.delete_rows(S0, 50, 100).unwrap();
    let (b, _) = blocks(&doc);
    assert_eq!(b.len(), 2, "{b:?}");
    assert_eq!(edit(&doc, 49, 1), "=A50*2");
    assert_eq!(edit(&doc, 405, 1), "=A406*2");
    assert_eq!(shown(&doc, S0, 405, 1), before_500);
    // Deleting the formula column removes the blocks.
    doc.delete_cols(S0, 1, 1).unwrap();
    assert!(blocks(&doc).0.is_empty());
    doc.undo();
    doc.undo();
    doc.undo();
    assert_eq!(blocks(&doc).0.len(), 1);
    assert_eq!(edit(&doc, 500, 1), "=A501*2");
    assert_eq!(shown(&doc, S0, 500, 1), before_500);
}

#[test]
fn non_uniform_block_parts_are_materialised() {
    // Running total: B(r) = SUM($A$1:A(r)). Deleting rows 3..4 gives the cells below a
    // shrunk range that is still a template, but the block must be cut around the deletion.
    let mut doc = mock_from_table(
        Arc::new(MemTable::from_rows(
            None,
            (0..12).map(|r| vec![Value::Number(r as f64)]).collect(),
        )),
        noop(),
    );
    doc.set_cell(S0, 0, 1, "=SUM($A$1:A1)").unwrap();
    // Force a block on a small range by going through the block command directly.
    let block = Block {
        range: CellRange {
            r0: 1,
            c0: 1,
            r1: 11,
            c1: 1,
        },
        anchor: "SUM($A$1:A2)".into(),
    };
    let cmd = Command::Block {
        sheet: S0,
        block,
        removed: Vec::new(),
        add: true,
    };
    doc.apply(&cmd, true);
    doc.record(cmd);
    assert_eq!(shown(&doc, S0, 11, 1), "66");
    // Row 6 of A referenced by B6.. moves; cells whose range end is deleted are deleted too.
    doc.delete_rows(S0, 2, 2).unwrap();
    assert_eq!(edit(&doc, 1, 1), "=SUM($A$1:A2)");
    assert_eq!(edit(&doc, 2, 1), "=SUM($A$1:A3)");
    assert_eq!(edit(&doc, 9, 1), "=SUM($A$1:A10)");
    assert_eq!(shown(&doc, S0, 9, 1), "61");
    // A template whose relative reference points at the deleted rows from every cell: the
    // part below keeps a constant clamp, which is not a template any more -> materialised.
    let mut doc = mock_from_table(
        Arc::new(MemTable::from_rows(
            None,
            (0..12).map(|r| vec![Value::Number(r as f64)]).collect(),
        )),
        noop(),
    );
    let cmd = Command::Block {
        sheet: S0,
        block: Block {
            range: CellRange {
                r0: 6,
                c0: 1,
                r1: 9,
                c1: 1,
            },
            anchor: "SUM(A1:A7)".into(),
        },
        removed: Vec::new(),
        add: true,
    };
    doc.apply(&cmd, true);
    doc.record(cmd);
    doc.delete_rows(S0, 1, 3).unwrap();
    // Old B7 = SUM(A1:A7) -> SUM(A1:A4); B8 = SUM(A2:A8) -> SUM(A2:A5); B9 = SUM(A3:A9)
    // -> SUM(A2:A6) (start clamped); B10 = SUM(A4:A10) -> SUM(A2:A7).
    assert_eq!(edit(&doc, 3, 1), "=SUM(A1:A4)");
    assert_eq!(edit(&doc, 4, 1), "=SUM(A2:A5)");
    assert_eq!(edit(&doc, 5, 1), "=SUM(A2:A6)");
    assert_eq!(edit(&doc, 6, 1), "=SUM(A2:A7)");
    assert_eq!(shown(&doc, S0, 6, 1), "39");
    {
        let sh = doc.shared.sheet(S0).unwrap();
        let st = sh.state.read().unwrap();
        // Old B7 keeps its range start (a one-cell block); old B8:B10 all clamp their start
        // to the deletion point, which is no template: materialised.
        assert_eq!(
            st.data.overlay.cells.len(),
            3,
            "{:?}",
            st.data.overlay.cells
        );
        assert_eq!(st.blocks.len(), 1, "{:?}", st.blocks);
    }
    doc.undo();
    assert_eq!(edit(&doc, 8, 1), "=SUM(A3:A9)");
    assert_eq!(shown(&doc, S0, 8, 1), "35");
}

#[test]
fn refusals_and_validation() {
    let mut doc = doc_over(&[]);
    assert!(matches!(
        doc.insert_rows(S0, 0, 0),
        Err(DocError::Unsupported(_))
    ));
    assert!(doc.insert_cols(S0, 16_384, 1).is_err());
    assert!(doc.delete_cols(S0, 16_000, 1_000).is_err());
    assert!(doc.insert_rows(SheetId(7), 0, 1).is_err());
    // Pushing data off the last column is refused; inserting past the data is fine.
    doc.set_cell(S0, 0, 16_383, "edge").unwrap();
    assert!(doc.insert_cols(S0, 3, 1).is_err());
    doc.undo();
    doc.insert_cols(S0, 100, 5).unwrap();
    // Sorted/filtered views refuse.
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Gt, Value::Number(5.0)));
    wait_job(&mut doc, id);
    assert!(matches!(
        doc.delete_rows(S0, 0, 1),
        Err(DocError::Unsupported(m)) if m.contains("sorted or filtered")
    ));
    doc.clear_view(S0);
    doc.delete_rows(S0, 0, 1).unwrap();
}

#[test]
fn defined_names_follow_and_undo() {
    let mut doc = doc_over(&[]);
    doc.names = vec![DefinedName {
        name: "Data".into(),
        refers_to: "Sheet1!$A$2:$B$5".into(),
        scope: None,
        hidden: false,
    }];
    doc.insert_rows(S0, 0, 1).unwrap();
    assert_eq!(doc.names[0].refers_to, "Sheet1!$A$3:$B$6");
    doc.undo();
    assert_eq!(doc.names[0].refers_to, "Sheet1!$A$2:$B$5");
    doc.redo();
    assert_eq!(doc.names[0].refers_to, "Sheet1!$A$3:$B$6");
}

#[test]
fn save_csv_after_structural_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.csv");
    std::fs::write(&path, "a,b,c\n1,2,3\n4,5,6\n7,8,9\n").unwrap();
    let mut doc = mock_open(&path, noop()).unwrap();
    doc.insert_rows(S0, 1, 1).unwrap();
    doc.set_cell(S0, 1, 0, "new").unwrap();
    doc.delete_cols(S0, 1, 1).unwrap();
    doc.insert_cols(S0, 0, 1).unwrap();
    doc.set_cell(S0, 0, 0, "=C1*10").unwrap();
    let out = dir.path().join("out.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "A,a,c\n30,1,3\n,new,\n,4,6\n,7,9\n"
    );
    // Re-opened as the new source: identity maps, clean.
    assert!(!doc.is_dirty());
    {
        let sh = doc.shared.sheet(S0).unwrap();
        assert!(!sh.data().overlay.is_mapped());
    }
    assert_eq!(shown(&doc, S0, 1, 1), "new");
}

#[test]
fn mock_xlsx_cross_sheet_formulas_survive_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.xlsx");
    std::fs::write(
        &path,
        "VGMOCKXLSX\n#sheet Data\nn:1\tn:10\nn:2\tn:20\nn:3\tn:30\n\
         #sheet Calc\nf:Data!A3*2|n:6\tf:SUM(Data!B1:B3)|n:60\n",
    )
    .unwrap();
    let mut doc = mock_open(&path, noop()).unwrap();
    let s1 = SheetId(1);
    assert_eq!(doc.grid(s1).edit_text(0, 0), "=Data!A3*2");
    doc.insert_rows(S0, 1, 2).unwrap();
    assert_eq!(doc.grid(s1).edit_text(0, 0), "=Data!A5*2");
    assert_eq!(doc.grid(s1).edit_text(0, 1), "=SUM(Data!B1:B5)");
    assert_eq!(shown(&doc, s1, 0, 0), "6");
    assert_eq!(shown(&doc, s1, 0, 1), "60");
    doc.delete_rows(S0, 4, 1).unwrap(); // the old row 3
    assert_eq!(doc.grid(s1).edit_text(0, 0), "=#REF!*2");
    assert_eq!(shown(&doc, s1, 0, 1), "30");
    let out = dir.path().join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(
        text.contains("#sheet Data\nn:1\tn:10\n\t\n\t\nn:2\tn:20\n#sheet Calc"),
        "{text}"
    );
    assert!(text.contains("f:#REF!*2|e:#REF!"), "{text}");
    assert!(text.contains("f:SUM(Data!B1:B4)|n:30"), "{text}");
    // After the re-open the formulas are source formulas again.
    assert_eq!(doc.grid(s1).edit_text(0, 1), "=SUM(Data!B1:B4)");
    doc.insert_cols(S0, 0, 1).unwrap();
    assert_eq!(doc.grid(s1).edit_text(0, 1), "=SUM(Data!C1:C4)");
}

/// A source that, like a CSV, discovers more columns as it is read (`widen`).
struct Widening {
    table: MemTable,
    cols: std::sync::atomic::AtomicU32,
}

impl TableSource for Widening {
    fn info(&self) -> vg_core::TableInfo {
        let mut i = self.table.info();
        i.cols = self.cols.load(std::sync::atomic::Ordering::Relaxed);
        i
    }
    fn header(&self, col: Col) -> std::borrow::Cow<'_, str> {
        self.table.header(col)
    }
    fn read(
        &self,
        rows: std::ops::Range<u64>,
        cols: std::ops::Range<Col>,
        f: &mut dyn FnMut(u64, &[vg_core::Raw<'_>]),
    ) -> vg_core::Result<()> {
        self.table.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: std::ops::Range<u64>,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
    ) -> vg_core::Result<()> {
        self.table.scan_col(col, rows, cancel, f)
    }
}

#[test]
fn columns_a_source_reveals_after_a_column_edit_stay_visible_and_saved() {
    let src = Arc::new(Widening {
        table: MemTable::from_rows(
            Some(vec!["a".into(), "b".into(), "c".into(), "d".into()]),
            vec![
                vec![Value::Number(1.0), Value::Number(2.0)],
                vec![
                    Value::Number(3.0),
                    Value::Number(4.0),
                    Value::Number(5.0),
                    Value::Number(6.0),
                ],
            ],
        ),
        cols: std::sync::atomic::AtomicU32::new(2),
    });
    let mut doc = mock_from_formula_free(src.clone(), noop());
    doc.insert_cols(S0, 1, 1).unwrap();
    assert_eq!(doc.grid(S0).shape().cols, 3);
    // The source widens later (a longer record was read).
    src.cols.store(4, std::sync::atomic::Ordering::Relaxed);
    let g = doc.grid(S0);
    assert_eq!(g.shape().cols, 5);
    assert_eq!(g.col_header(3), "c");
    assert_eq!(shown(&doc, S0, 1, 3), "5");
    assert_eq!(shown(&doc, S0, 1, 4), "6");
    doc.delete_cols(S0, 3, 1).unwrap(); // c
    assert_eq!(shown(&doc, S0, 1, 3), "6");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("wide.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "a,B,b,d\n1,,2,\n3,,4,6\n"
    );
}

#[test]
fn open_axis_maps_extend_into_the_tail() {
    let mut m = AxisMap::open_identity();
    m.insert(5, 2);
    assert_eq!(m.get(4), Some(4));
    assert_eq!(m.get(5), None);
    assert_eq!(m.get(7), Some(5));
    assert_eq!(m.get(1000), Some(998));
    m.delete(3, 3); // 3, 4 and one inserted
    assert_eq!(m.get(3), None);
    assert_eq!(m.get(4), Some(5));
    assert_eq!(m.inverse().get(998), Some(997));
    assert_eq!(m.inverse().get(4), None);
    assert_eq!(m.backed(10), 9);
    let mut m = AxisMap::open_identity();
    m.insert(2, 1);
    m.delete(2, 1);
    assert!(m.is_identity(0));
}

#[test]
fn unreadable_affected_formulas_refuse_the_edit() {
    let mut doc = doc_over(&[]);
    // The mock engine accepts this; vg_formula (the reference rewriter) does not.
    doc.set_cell(S0, 0, 3, "=A1**2").unwrap();
    let err = doc.insert_rows(S0, 0, 1).unwrap_err();
    assert!(
        matches!(&err, DocError::Unsupported(m) if m.contains("Sheet1!D1") && m.contains("cannot be read")),
        "{err}"
    );
    assert_eq!(edit(&doc, 0, 3), "=A1**2");
    assert!(!doc.redo());
    doc.set_cell(S0, 0, 3, "").unwrap();
    doc.insert_rows(S0, 0, 1).unwrap();
}

fn two_sheet_book(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("book.xlsx");
    std::fs::write(
        &path,
        "VGMOCKXLSX\n#sheet Data\nn:1\tn:10\nn:2\tn:20\nn:3\tn:30\n\
         #sheet Calc\nf:A1**2|n:0\tf:SUM(Data!B1:B3)|n:60\nn:5\tn:7\nn:9\tn:8\n",
    )
    .unwrap();
    path
}

#[test]
fn only_formulas_that_can_be_affected_are_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = mock_open(&two_sheet_book(dir.path()), noop()).unwrap();
    // Calc!A1 cannot be parsed but does not mention Data: an edit on Data goes ahead.
    doc.insert_rows(S0, 0, 1).unwrap();
    assert_eq!(doc.grid(SheetId(1)).edit_text(0, 1), "=SUM(Data!B2:B4)");
    // An edit on Calc itself must refuse.
    assert!(doc.insert_rows(SheetId(1), 0, 1).is_err());
}

#[test]
fn undo_clears_the_edited_sheets_view_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = mock_open(&two_sheet_book(dir.path()), noop()).unwrap();
    let calc = SheetId(1);
    doc.insert_cols(S0, 0, 1).unwrap(); // rewrites Calc!B1 too
    let id = doc.filter(S0, Pred::Cmp(1, CmpOp::Gt, Value::Number(1.0)));
    wait_job(&mut doc, id);
    let id = doc.filter(calc, Pred::Cmp(0, CmpOp::Gt, Value::Number(6.0)));
    wait_job(&mut doc, id);
    assert_eq!(doc.grid(S0).shape().rows, 2);
    assert_eq!(doc.grid(calc).shape().rows, 1);
    doc.undo();
    for _ in 0..3 {
        doc.poll();
    }
    // Data: its column indices changed, so its filter is gone.
    assert_eq!(doc.grid(S0).shape().rows, 3);
    assert!(doc.views[0].is_empty());
    // Calc: only formulas were rewritten; its filter stays.
    assert!(!doc.views[1].is_empty());
    assert_eq!(doc.grid(calc).shape().rows, 1);
}

#[test]
fn finished_but_undelivered_coordinate_jobs_are_cancelled() {
    let mut doc = doc_over(&[]);
    let id = doc.column_stats(S0, 0);
    std::thread::sleep(Duration::from_millis(50)); // finished, not yet polled
    doc.insert_rows(S0, 0, 1).unwrap();
    assert!(matches!(wait_job(&mut doc, id), JobResult::Cancelled));
}

#[test]
fn column_formats_pushed_off_the_sheet_are_dropped_and_restored() {
    let mut doc = doc_over(&[]);
    let whole = |c| CellRange {
        r0: 0,
        c0: c,
        r1: crate::MAX_SHEET_ROW,
        c1: c,
    };
    doc.set_numfmt(S0, whole(16_383), "0.00").unwrap();
    doc.set_numfmt(S0, whole(1), "0%").unwrap();
    let col_fmt = |doc: &Document| {
        let sh = doc.shared.sheet(S0).unwrap();
        let mut v: Vec<Col> = sh.data().overlay.col_fmt.keys().copied().collect();
        v.sort_unstable();
        v
    };
    doc.insert_cols(S0, 0, 2).unwrap();
    assert_eq!(col_fmt(&doc), [3]);
    doc.undo();
    assert_eq!(col_fmt(&doc), [1, 16_383]);
}

#[test]
fn undo_records_deltas_not_overlay_copies() {
    let mut doc = doc_over(&[]);
    for r in 0..200u64 {
        doc.set_cell(S0, r, 5, &r.to_string()).unwrap();
    }
    doc.set_cell(S0, 0, 6, "=F150*2").unwrap();
    doc.insert_rows(S0, 100, 3).unwrap();
    doc.delete_rows(S0, 10, 2).unwrap();
    let deltas: Vec<_> = doc
        .undo
        .iter()
        .filter_map(|c| match c {
            Command::Structure(ch) => Some(ch.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 2);
    let ins = &deltas[0].sheets[0];
    assert!(ins.removed_cells.is_empty());
    assert_eq!(ins.cells.len(), 1, "only the rewritten formula");
    let del = &deltas[1].sheets[0];
    assert_eq!(del.removed_cells.len(), 2);
    assert_eq!(del.cells.len(), 1);
    assert_eq!(edit(&doc, 0, 6), "=F151*2");
    doc.undo();
    doc.undo();
    assert_eq!(edit(&doc, 0, 6), "=F150*2");
    assert_eq!(edit(&doc, 120, 5), "120");
}

#[test]
fn source_formula_scan_runs_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = mock_open(&two_sheet_book(dir.path()), noop()).unwrap();
    doc.poll();
    let start = Instant::now();
    loop {
        let done = doc.shared.sheet_list().iter().all(|s| {
            matches!(
                s.src_formulas.lock().unwrap().as_ref(),
                Some(FormulaScan::Done { .. })
            )
        });
        if done {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    let sh = doc.shared.sheet(SheetId(1)).unwrap();
    let state = sh.src_formulas.lock().unwrap();
    match state.as_ref() {
        Some(FormulaScan::Done { cells, .. }) => assert_eq!(**cells, [(0, 0), (0, 1)]),
        _ => unreachable!(),
    }
}

// ------------------------------------------------------------------ model-based proptest

#[derive(Clone, Debug)]
enum M {
    /// Typed or source value (shown as `plain_text`, edited as `text`).
    Val(Value),
    /// Formula; `live` = registered with the engine (typed, or a source formula that was
    /// rewritten), otherwise it shows `cached`.
    F {
        text: String,
        live: bool,
        cached: Value,
    },
}

#[derive(Clone, Debug)]
enum Op {
    Set(u64, Col, String),
    Clear(u64, Col),
    InsRows(u64, u64),
    DelRows(u64, u64),
    InsCols(Col, Col),
    DelCols(Col, Col),
}

fn a1(r: u64, c: Col, abs: bool) -> String {
    let d = if abs { "$" } else { "" };
    format!("{d}{}{d}{}", vg_core::col_name(c), r + 1)
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let cell = || (0u64..9, 0u32..6);
    let refr = || (0u64..9, 0u32..6, any::<bool>());
    prop_oneof![
        (cell(), 0i32..100).prop_map(|((r, c), v)| Op::Set(r, c, v.to_string())),
        (cell(), refr()).prop_map(|((r, c), (fr, fc, abs))| Op::Set(
            r,
            c,
            format!("={}*2", a1(fr, fc, abs))
        )),
        (cell(), refr(), refr()).prop_map(|((r, c), (r0, c0, _), (r1, c1, abs))| {
            let (lo, hi) = ((r0.min(r1), c0.min(c1)), (r0.max(r1), c0.max(c1)));
            Op::Set(
                r,
                c,
                format!("=SUM({}:{})", a1(lo.0, lo.1, abs), a1(hi.0, hi.1, false)),
            )
        }),
        cell().prop_map(|(r, c)| Op::Clear(r, c)),
        (0u64..9, 1u64..4).prop_map(|(a, n)| Op::InsRows(a, n)),
        (0u64..9, 1u64..4).prop_map(|(a, n)| Op::DelRows(a, n)),
        (0u32..6, 1u32..3).prop_map(|(a, n)| Op::InsCols(a, n)),
        (0u32..6, 1u32..3).prop_map(|(a, n)| Op::DelCols(a, n)),
    ]
}

struct Model {
    cells: BTreeMap<(u64, Col), M>,
}

const SRC_FORMULAS: [((u64, u32), &str); 2] = [((0, 3), "A4*2"), ((5, 0), "SUM(B1:C2)")];

impl Model {
    fn new() -> Model {
        let mut cells = BTreeMap::new();
        for (r, row) in grid_rows().into_iter().enumerate() {
            for (c, v) in row.into_iter().enumerate() {
                cells.insert((r as u64, c as Col), M::Val(v));
            }
        }
        for ((r, c), f) in SRC_FORMULAS {
            let cached = match cells.get(&(r, c)) {
                Some(M::Val(v)) => v.clone(),
                _ => Value::Empty,
            };
            cells.insert(
                (r, c),
                M::F {
                    text: f.into(),
                    live: false,
                    cached,
                },
            );
        }
        Model { cells }
    }

    fn apply(&mut self, op: &Op) {
        let edit = match op {
            Op::Set(r, c, s) => {
                let m = match s.strip_prefix('=') {
                    Some(f) => M::F {
                        text: f.into(),
                        live: true,
                        cached: Value::Empty,
                    },
                    None => M::Val(Value::Number(s.parse().unwrap())),
                };
                self.cells.insert((*r, *c), m);
                return;
            }
            Op::Clear(r, c) => {
                self.cells.remove(&(*r, *c));
                return;
            }
            Op::InsRows(at, n) => RefEdit::InsertRows { at: *at, n: *n },
            Op::DelRows(at, n) => RefEdit::DeleteRows { at: *at, n: *n },
            Op::InsCols(at, n) => RefEdit::InsertCols { at: *at, n: *n },
            Op::DelCols(at, n) => RefEdit::DeleteCols { at: *at, n: *n },
        };
        let ax = AxisEdit::of(&edit).unwrap();
        let names = vec!["Sheet1".to_string()];
        let ctx = RefCtx {
            formula_sheet: S0,
            target_sheet: S0,
            sheet_names: &names,
        };
        self.cells = std::mem::take(&mut self.cells)
            .into_iter()
            .filter_map(|(k, m)| {
                let k = ax.key(k)?;
                let m = match m {
                    M::F { text, live, cached } => match adjust_formula(&text, &ctx, &edit) {
                        Ok(Some(t)) => M::F {
                            text: t,
                            live: true,
                            cached,
                        },
                        _ => M::F { text, live, cached },
                    },
                    v => v,
                };
                Some((k, m))
            })
            .collect();
    }

    fn extent(&self) -> (u64, Col) {
        let r = self.cells.keys().map(|k| k.0 + 1).max().unwrap_or(0);
        let c = self.cells.keys().map(|k| k.1 + 1).max().unwrap_or(0);
        (r, c)
    }

    /// True when the formula at `k` evaluates the same however the engine schedules it (its
    /// SUM ranges contain no live formulas, its references only stable cells).
    fn stable(&self, k: (u64, Col), depth: u32) -> bool {
        let Some(M::F { text, live, .. }) = self.cells.get(&k) else {
            return true;
        };
        if !live {
            return true;
        }
        if depth > 8 {
            return false;
        }
        let Ok(e) = vg_formula::parse(
            text,
            &ParseCtx {
                sheet: S0,
                sheet_names: vec!["Sheet1".into()],
            },
        ) else {
            return false;
        };
        let mut refs = Vec::new();
        collect_refs(&e, &mut refs);
        refs.iter().all(|r| match &r.kind {
            RefKind::Cell { row, col } => self.stable((row.idx, col.idx as Col), depth + 1),
            RefKind::Range { r0, c0, r1, c1 } => !self.cells.iter().any(|(k, m)| {
                matches!(m, M::F { live: true, .. })
                    && (r0.idx..=r1.idx).contains(&k.0)
                    && (c0.idx..=c1.idx).contains(&(k.1 as u64))
            }),
            _ => false,
        })
    }

    /// (edit text, shown text) per cell, or None where the shown value is scheduling
    /// dependent.
    fn expected(&self, rows: u64, cols: Col) -> Vec<(String, Option<String>)> {
        struct P<'a>(&'a Model);
        impl CellProvider for P<'_> {
            fn value(&self, _s: SheetId, at: CellRef) -> Value {
                match self.0.cells.get(&(at.row, at.col)) {
                    Some(M::Val(v)) => v.clone(),
                    Some(M::F {
                        live: false,
                        cached,
                        ..
                    }) => cached.clone(),
                    _ => Value::Empty,
                }
            }
            fn scan(
                &self,
                s: SheetId,
                range: CellRange,
                _cancel: &Cancel,
                f: &mut dyn FnMut(CellRef, &Value) -> bool,
            ) -> vg_core::Result<()> {
                for k in self.0.cells.keys() {
                    let at = CellRef { row: k.0, col: k.1 };
                    let v = self.value(s, at);
                    if range.contains(at) && v != Value::Empty && !f(at, &v) {
                        break;
                    }
                }
                Ok(())
            }
            fn used_range(&self, _s: SheetId) -> CellRange {
                CellRange {
                    r0: 0,
                    c0: 0,
                    r1: 100,
                    c1: 100,
                }
            }
            fn sheet_id(&self, name: &str) -> Option<SheetId> {
                name.eq_ignore_ascii_case("Sheet1").then_some(S0)
            }
            fn date_system(&self) -> DateSystem {
                DateSystem::Y1900
            }
        }
        let mut f = MockFormulas::default();
        for (k, m) in &self.cells {
            if let M::F {
                text, live: true, ..
            } = m
            {
                let _ = crate::backend::Formulas::set_formula(
                    &mut f,
                    S0,
                    CellRef { row: k.0, col: k.1 },
                    text,
                );
            }
        }
        let p = P(self);
        let mut out = Vec::new();
        for r in 0..rows {
            for c in 0..cols {
                out.push(match self.cells.get(&(r, c)) {
                    None => (String::new(), Some(String::new())),
                    Some(M::Val(v)) => (plain_text(v), Some(plain_text(v))),
                    Some(M::F {
                        text,
                        live: false,
                        cached,
                    }) => (format!("={text}"), Some(plain_text(cached))),
                    Some(M::F { text, .. }) => {
                        let shown = self.stable((r, c), 0).then(|| {
                            let v = crate::backend::Formulas::ensure(
                                &mut f,
                                &p,
                                S0,
                                CellRef { row: r, col: c },
                            );
                            plain_text(&v)
                        });
                        (format!("={text}"), shown)
                    }
                });
            }
        }
        out
    }
}

fn observed(doc: &Document, rows: u64, cols: Col) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for r in 0..rows {
        for c in 0..cols {
            out.push((edit(doc, r, c), shown(doc, S0, r, c)));
        }
    }
    out
}

fn check(doc: &Document, model: &Model, rows: u64, cols: Col) -> std::result::Result<(), String> {
    let got = observed(doc, rows, cols);
    let want = model.expected(rows, cols);
    for (i, ((ge, gs), (we, ws))) in got.iter().zip(&want).enumerate() {
        let (r, c) = (i as u64 / cols as u64, i as u64 % cols as u64);
        if ge != we || ws.as_ref().is_some_and(|w| w != gs) {
            return Err(format!(
                "cell {}: got ({ge:?}, {gs:?}), want ({we:?}, {ws:?})",
                a1(r, c as Col, false)
            ));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn structural_edits_match_a_dense_model(ops in prop::collection::vec(op_strategy(), 1..14)) {
        let mut doc = doc_over(&SRC_FORMULAS);
        let mut model = Model::new();
        let (r0, c0) = model.extent();
        let original = observed(&doc, r0 + 2, c0 + 2);
        for (applied, op) in ops.iter().enumerate() {
            let res = match op {
                Op::Set(r, c, s) => doc.set_cell(S0, *r, *c, s),
                Op::Clear(r, c) => doc.set_cell(S0, *r, *c, ""),
                Op::InsRows(a, n) => doc.insert_rows(S0, *a, *n),
                Op::DelRows(a, n) => doc.delete_rows(S0, *a, *n),
                Op::InsCols(a, n) => doc.insert_cols(S0, *a, *n),
                Op::DelCols(a, n) => doc.delete_cols(S0, *a, *n),
            };
            prop_assert!(res.is_ok(), "{op:?}: {res:?}");
            model.apply(op);
            let (r, c) = model.extent();
            if let Err(e) = check(&doc, &model, r + 2, c + 2) {
                prop_assert!(false, "after {:?}: {}", &ops[..=applied], e);
            }
        }
        let (r, c) = model.extent();
        let (r, c) = (r.max(r0) + 2, c.max(c0) + 2);
        while doc.undo() {}
        prop_assert_eq!(observed(&doc, r0 + 2, c0 + 2), original);
        prop_assert!(!doc.is_dirty());
        while doc.redo() {}
        // Compared with the model (circular formulas have scheduling-dependent values).
        if let Err(e) = check(&doc, &model, r, c) {
            prop_assert!(false, "after redo-all: {}", e);
        }
    }
}

/// A formula-storing source that counts `formula()` probes and, when `enumerate` is set,
/// lists its formulas through `for_each_formula` (else returns None: "probe instead").
struct Counting {
    inner: FormulaTable,
    enumerate: bool,
    probes: std::sync::atomic::AtomicUsize,
    enumerations: std::sync::atomic::AtomicUsize,
}

impl Counting {
    fn new(formulas: &[((u64, u32), &str)], enumerate: bool) -> Arc<Counting> {
        let header = Some((0..4).map(|c| format!("H{c}")).collect());
        Arc::new(Counting {
            inner: FormulaTable {
                table: MemTable::from_rows(header, grid_rows()),
                formulas: formulas.iter().map(|(k, f)| (*k, f.to_string())).collect(),
            },
            enumerate,
            probes: 0.into(),
            enumerations: 0.into(),
        })
    }
}

impl TableSource for Counting {
    fn info(&self) -> vg_core::TableInfo {
        self.inner.info()
    }
    fn header(&self, col: Col) -> std::borrow::Cow<'_, str> {
        self.inner.header(col)
    }
    fn read(
        &self,
        rows: std::ops::Range<u64>,
        cols: std::ops::Range<Col>,
        f: &mut dyn FnMut(u64, &[vg_core::Raw<'_>]),
    ) -> vg_core::Result<()> {
        self.inner.read(rows, cols, f)
    }
    fn scan_col(
        &self,
        col: Col,
        rows: std::ops::Range<u64>,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
    ) -> vg_core::Result<()> {
        self.inner.scan_col(col, rows, cancel, f)
    }
    fn formula(&self, row: u64, col: Col) -> Option<std::borrow::Cow<'_, str>> {
        self.probes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.formula(row, col)
    }
    fn for_each_formula(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, Col, &str),
    ) -> Option<vg_core::Result<()>> {
        if !self.enumerate {
            return None;
        }
        self.enumerations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut all: Vec<_> = self.inner.formulas.iter().collect();
        all.sort();
        for (&(r, c), text) in all {
            if cancel.is_cancelled() {
                return Some(Err(vg_core::CoreError::Cancelled));
            }
            f(r, c, text);
        }
        Some(Ok(()))
    }
}

fn rewrite_with(enumerate: bool) -> (usize, usize) {
    let src = Counting::new(&[((0, 3), "A5*2"), ((1, 3), "SUM(A1:A2)")], enumerate);
    let mut doc = mock_from_table(src.clone(), noop());
    doc.insert_rows(S0, 2, 1).unwrap();
    assert_eq!(edit(&doc, 0, 3), "=A6*2");
    assert_eq!(shown(&doc, S0, 0, 3), "80");
    assert_eq!(edit(&doc, 1, 3), "=SUM(A1:A2)");
    assert_eq!(shown(&doc, S0, 1, 3), "13");
    // Columns as well.
    doc.insert_cols(S0, 0, 1).unwrap();
    assert_eq!(edit(&doc, 0, 4), "=B6*2");
    (
        src.probes.load(std::sync::atomic::Ordering::SeqCst),
        src.enumerations.load(std::sync::atomic::Ordering::SeqCst),
    )
}

#[test]
fn structural_edit_enumerates_formulas_without_probing() {
    let (probes, enumerations) = rewrite_with(true);
    assert!(enumerations >= 1);
    // The 6 x 4 cells are not probed one by one (only edited formulas are read).
    assert!(probes < 24, "{probes} formula() calls");
}

#[test]
fn structural_edit_probes_when_the_source_cannot_enumerate() {
    let (probes, enumerations) = rewrite_with(false);
    assert_eq!(enumerations, 0);
    assert!(probes >= 24, "{probes} formula() calls");
}

/// Relative references in a defined name are offsets from the cell using it (stored relative
/// to A1), not positions: structural edits move only the absolute (`$`) axes, as in Excel.
#[test]
fn relative_names_survive_structural_edits() {
    let mut doc = doc_over(&[]);
    let dn = |name: &str, r: &str| DefinedName {
        name: name.into(),
        refers_to: r.into(),
        scope: None,
        hidden: false,
    };
    doc.names = vec![
        dn("Left", "Sheet1!XFD1"),
        dn("Above", "Sheet1!A1048576"),
        dn("Here", "Sheet1!A1"),
        dn("Abs", "Sheet1!$B$2"),
        dn("Mixed", "Sheet1!$B2"),
        dn("Col", "Sheet1!$A$1:$A$10"),
    ];
    let refs =
        |doc: &Document| -> Vec<String> { doc.names.iter().map(|n| n.refers_to.clone()).collect() };
    doc.insert_cols(S0, 1, 1).unwrap();
    assert_eq!(
        refs(&doc),
        [
            "Sheet1!XFD1",
            "Sheet1!A1048576",
            "Sheet1!A1",
            "Sheet1!$C$2",
            "Sheet1!$C2",
            "Sheet1!$A$1:$A$10"
        ]
    );
    doc.insert_rows(S0, 3, 1).unwrap();
    assert_eq!(
        refs(&doc),
        [
            "Sheet1!XFD1",
            "Sheet1!A1048576",
            "Sheet1!A1",
            "Sheet1!$C$2",
            "Sheet1!$C2",
            "Sheet1!$A$1:$A$11"
        ]
    );
    doc.delete_rows(S0, 0, 1).unwrap();
    assert_eq!(
        refs(&doc),
        [
            "Sheet1!XFD1",
            "Sheet1!A1048576",
            "Sheet1!A1",
            "Sheet1!$C$1",
            "Sheet1!$C2",
            "Sheet1!$A$1:$A$10"
        ]
    );
    // Deleting the cell an absolute name points to: #REF!, as in Excel.
    doc.delete_rows(S0, 0, 1).unwrap();
    assert!(refs(&doc)[3].contains("#REF!"), "{:?}", refs(&doc));
    assert_eq!(refs(&doc)[0], "Sheet1!XFD1");
}

/// Table `T` at B2:D6 of sheet 0: header row 2, data rows 3..=5, totals row 6.
fn table() -> ListObject {
    ListObject {
        name: "T".into(),
        sheet: S0,
        range: CellRange {
            r0: 1,
            c0: 1,
            r1: 5,
            c1: 3,
        },
        header_rows: 1,
        totals_rows: 1,
        columns: ["A", "B", "C"]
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

fn ax(rows: bool, insert: bool, at: u64, n: u64) -> AxisEdit {
    AxisEdit {
        rows,
        insert,
        at,
        n,
    }
}

fn adjusted(rows: bool, insert: bool, at: u64, n: u64) -> Result<Option<ListObject>, String> {
    adjust_tables(&[table()], S0, ax(rows, insert, at, n))
        .map(|o| o.map(|v| v.into_iter().next().expect("one table")))
        .map_err(|e| e.to_string())
}

fn span(t: &ListObject) -> (u64, Col, u64, Col) {
    (t.range.r0, t.range.c0, t.range.r1, t.range.c1)
}

#[test]
fn tables_follow_row_edits() {
    // Above the table: it moves. At the header row: moves too (Excel inserts above it).
    let t = adjusted(true, true, 0, 2).unwrap().unwrap();
    assert_eq!(span(&t), (3, 1, 7, 3));
    let t = adjusted(true, true, 1, 1).unwrap().unwrap();
    assert_eq!(span(&t), (2, 1, 6, 3));
    // Inside the body (after the header, up to the totals row): it grows.
    for at in [2, 4, 5] {
        let t = adjusted(true, true, at, 2).unwrap().unwrap();
        assert_eq!(span(&t), (1, 1, 7, 3), "insert at {at}");
    }
    // Below: unchanged.
    assert_eq!(adjusted(true, true, 6, 3).unwrap(), None);
    // Deleting data rows shrinks it; rows above move it up.
    let t = adjusted(true, false, 2, 2).unwrap().unwrap();
    assert_eq!(span(&t), (1, 1, 3, 3));
    let t = adjusted(true, false, 0, 1).unwrap().unwrap();
    assert_eq!(span(&t), (0, 1, 4, 3));
    assert_eq!(adjusted(true, false, 6, 10).unwrap(), None);
    // Deleting every row of it removes it.
    assert_eq!(
        adjust_tables(&[table()], S0, ax(true, false, 0, 10)).unwrap(),
        Some(Vec::new())
    );
    // Header, totals or every data row alone: refused.
    for (at, n, what) in [(0, 2, "header"), (5, 1, "totals"), (2, 3, "every data row")] {
        let e = adjusted(true, false, at, n).unwrap_err();
        assert!(e.contains(what), "{e}");
    }
    // Another sheet's edit leaves it alone.
    assert_eq!(
        adjust_tables(&[table()], SheetId(1), ax(true, true, 0, 1)).unwrap(),
        None
    );
}

#[test]
fn tables_follow_column_edits() {
    // Inserting inside adds blank, uniquely named columns where the insert is.
    let t = adjusted(false, true, 2, 2).unwrap().unwrap();
    assert_eq!(span(&t), (1, 1, 5, 5));
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["A", "Column1", "Column2", "B", "C"]);
    // At the first column: the table moves.
    let t = adjusted(false, true, 1, 1).unwrap().unwrap();
    assert_eq!(span(&t), (1, 2, 5, 4));
    assert_eq!(t.columns.len(), 3);
    // Deleting columns drops them.
    let t = adjusted(false, false, 0, 2).unwrap().unwrap();
    assert_eq!(span(&t), (1, 0, 5, 1));
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["B", "C"]);
    // Deleting columns left of it moves it, dropping none.
    let left = adjusted(false, false, 0, 1).unwrap().unwrap();
    assert_eq!(span(&left), (1, 0, 5, 2));
    assert_eq!(left.columns.len(), 3);
    assert!(left.removed_columns.is_empty());
    // A deleted column is remembered (references to it are #REF!), with its earlier names.
    assert_eq!(t.removed_columns, ["A"]);
    let mut renamed = table();
    renamed.columns[1].aliases = vec!["Old".into()];
    let t = adjust_tables(&[renamed], S0, ax(false, false, 2, 1))
        .unwrap()
        .unwrap();
    assert_eq!(t[0].removed_columns, ["B", "Old"]);
    // New columns are not named like deleted or earlier names.
    let mut t = t[0].clone();
    t.removed_columns.push("Column1".into());
    t.columns[0].aliases.push("Column2".into());
    let t = adjust_tables(&[t], S0, ax(false, true, 2, 1))
        .unwrap()
        .unwrap();
    assert_eq!(t[0].columns[1].name, "Column3");
    let t = adjusted(false, false, 2, 1).unwrap().unwrap();
    assert_eq!(span(&t), (1, 1, 5, 2));
    assert_eq!(t.columns[1].name, "C");
    assert_eq!(
        adjust_tables(&[table()], S0, ax(false, false, 1, 3)).unwrap(),
        Some(Vec::new())
    );
}

#[test]
fn filter_settings_follow_column_edits_and_report_deleted_ones() {
    use vg_core::{FilterColumn, SortCondition, SortState};
    let fc = |col| FilterColumn {
        col,
        attrs: Vec::new(),
        xml: "<filters/>".into(),
    };
    let mut t = table();
    t.filter.columns = vec![fc(0), fc(2)];
    t.filter.sort = Some(SortState {
        attrs: Vec::new(),
        conditions: vec![SortCondition {
            col: 2,
            attrs: Vec::new(),
        }],
    });
    // A column inserted inside moves the settings of the columns after it.
    let n = adjust_tables(&[t.clone()], S0, ax(false, true, 2, 1))
        .unwrap()
        .unwrap();
    let cols: Vec<u32> = n[0].filter.columns.iter().map(|f| f.col).collect();
    assert_eq!(cols, [0, 3]);
    assert_eq!(n[0].filter.sort.as_ref().unwrap().conditions[0].col, 3);
    assert!(n[0].filter.lost.is_empty());
    // Deleting a column before them moves them too; the deleted column's filter is dropped
    // and reported, and a sort by it goes.
    let n = adjust_tables(&[t.clone()], S0, ax(false, false, 2, 1))
        .unwrap()
        .unwrap();
    let cols: Vec<u32> = n[0].filter.columns.iter().map(|f| f.col).collect();
    assert_eq!(cols, [0, 1]);
    assert_eq!(n[0].filter.sort.as_ref().unwrap().conditions[0].col, 1);
    let n = adjust_tables(&[t], S0, ax(false, false, 2, 1))
        .unwrap()
        .unwrap();
    let n = adjust_tables(&n, S0, ax(false, false, 2, 1))
        .unwrap()
        .unwrap();
    assert_eq!(n[0].filter.columns.len(), 1);
    assert!(n[0].filter.sort.is_none());
    assert_eq!(n[0].filter.lost.len(), 2, "{:?}", n[0].filter.lost);
    assert!(n[0].filter.lost[0].contains("'C'"));
}

#[test]
fn mentions_sheet_sees_3d_prefixes() {
    for (text, name, want) in [
        ("Data!A1", "data", true),
        ("'My S'!A1", "My S", true),
        ("SUM(S1:Data!A1)", "Data", true),
        ("SUM('My S:My S'!A1)", "My S", true),
        ("SUM('Jan:My S'!A1)", "my s", true),
        ("SUM('it''s:it''s'!A1)", "it's", true),
        ("SUM(A1)", "Data", false),
        ("Other!A1", "Data", false),
    ] {
        assert_eq!(mentions_sheet(text, name), want, "{text} / {name}");
    }
}
