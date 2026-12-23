//! Clipboard unit tests over the mock backend.
use super::*;
use crate::testkit::{mock_document, mock_from_table};
use crate::{DocEvent, JobId, JobResult};
use proptest::prelude::*;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, CmpOp, MemTable, NoopNotifier, Notifier, Pred, TableSource};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn table(rows: Vec<Vec<Value>>) -> Arc<dyn TableSource> {
    let w = rows.first().map_or(0, Vec::len);
    Arc::new(MemTable::from_rows(
        Some((0..w).map(|c| format!("H{c}")).collect()),
        rows,
    ))
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn shown(doc: &Document, row: u64, col: Col) -> String {
    let g = doc.grid(S0);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

fn edit(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

fn value(doc: &Document, row: u64, col: Col) -> Value {
    doc.shared
        .sheet(S0)
        .map(|s| s.data().value(row, col))
        .unwrap_or_default()
}

/// Inputs + formats + appended rows of every sheet (formula values are left out: the
/// recalculation worker writes them back asynchronously).
type Snap = Vec<(Vec<(Key, String, bool)>, Vec<(Key, String)>, u64, usize)>;

fn snap(doc: &Document) -> Snap {
    doc.shared
        .sheet_list()
        .iter()
        .map(|s| {
            let st = s.state.read().unwrap();
            let o = &st.data.overlay;
            let mut cells: Vec<_> = o
                .cells
                .iter()
                .map(|(k, e)| (*k, e.input.to_string(), e.formula))
                .collect();
            cells.sort_by_key(|a| a.0);
            let mut fmt: Vec<_> = o.fmt.iter().map(|(k, f)| (*k, f.to_string())).collect();
            fmt.sort();
            (cells, fmt, o.appended, st.blocks.len())
        })
        .collect()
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
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn numbers_doc() -> Document {
    // A: 1..5, B: "001" text, C: "=A1" text (CSV-like source data).
    let rows = (1..=5)
        .map(|i| vec![Value::Number(i as f64), t("001"), t("=A1")])
        .collect();
    mock_from_table(table(rows), noop())
}

#[test]
fn copy_paste_shifts_relative_refs_and_keeps_absolute() {
    let mut doc = numbers_doc();
    doc.set_cell(S0, 0, 3, "=A1*$A$2").unwrap();
    let clip = doc.copy(S0, rng(0, 3, 0, 3)).unwrap();
    assert_eq!(clip.cell(0, 0).unwrap().formula(), Some("A1*$A$2"));
    assert_eq!(clip.cell(0, 0).unwrap().display(), "2");
    let r = doc
        .paste(S0, rng(2, 4, 2, 4), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(2, 4, 2, 4));
    assert_eq!(edit(&doc, 2, 4), "=B3*$A$2");
    // Off the grid: #REF! (mock shift).
    doc.set_cell(S0, 3, 3, "=A1").unwrap();
    let clip = doc.copy(S0, rng(3, 3, 3, 3)).unwrap();
    doc.paste(S0, rng(0, 3, 0, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(edit(&doc, 0, 3), "=#REF!");
}

#[test]
fn constants_keep_type_and_precision() {
    let mut doc = numbers_doc();
    doc.set_cell(S0, 0, 4, "0.30000000000000004").unwrap();
    let clip = doc.copy(S0, rng(0, 1, 0, 4)).unwrap();
    assert!(
        clip.to_tsv().starts_with("001\t=A1\t\t0.3"),
        "{}",
        clip.to_tsv()
    );
    doc.paste(S0, rng(3, 1, 3, 1), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(value(&doc, 3, 1), t("001"));
    assert_eq!(value(&doc, 3, 2), t("=A1"));
    assert_eq!(edit(&doc, 3, 2), "'=A1");
    assert_eq!(edit(&doc, 3, 1), "'001");
    assert!(
        !doc.shared
            .sheet(S0)
            .unwrap()
            .data()
            .edit(3, 2)
            .unwrap()
            .formula
    );
    assert_eq!(value(&doc, 3, 4), Value::Number(0.30000000000000004));
}

#[test]
fn tiling_and_clip_size() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "1").unwrap();
    doc.set_cell(S0, 0, 1, "=A1+1").unwrap();
    let clip = doc.copy(S0, rng(0, 0, 0, 1)).unwrap();
    // 3x4 is a multiple of 1x2: tiled.
    let r = doc
        .paste(S0, rng(2, 0, 4, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(2, 0, 4, 3));
    assert_eq!(edit(&doc, 4, 2), "1");
    assert_eq!(edit(&doc, 4, 3), "=C5+1");
    // 2x3 is not: the clipboard's own size at the top-left.
    let r = doc
        .paste(S0, rng(6, 0, 7, 2), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(6, 0, 6, 1));
    assert_eq!(edit(&doc, 7, 0), "");
    assert!(doc.undo());
    assert_eq!(edit(&doc, 6, 1), "");
}

#[test]
fn paste_special_modes() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "2").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.set_numfmt(S0, rng(0, 1, 0, 1), "0.00").unwrap();
    let clip = doc.copy(S0, rng(0, 0, 0, 1)).unwrap();
    assert_eq!(clip.cell(0, 1).unwrap().display(), "4.00");
    assert_eq!(clip.cell(0, 1).unwrap().numfmt(), Some("0.00"));

    doc.set_numfmt(S0, rng(2, 1, 2, 1), "0%").unwrap();
    doc.paste(S0, rng(2, 0, 2, 0), &clip, PasteMode::Values)
        .unwrap();
    assert_eq!(edit(&doc, 2, 1), "4");
    assert_eq!(value(&doc, 2, 1), Value::Number(4.0));
    assert_eq!(shown(&doc, 2, 1), "400%", "Values leaves formats alone");

    doc.paste(S0, rng(3, 0, 3, 0), &clip, PasteMode::Formulas)
        .unwrap();
    assert_eq!(edit(&doc, 3, 1), "=A4*2");
    let d = doc.shared.sheet(S0).unwrap().data();
    assert!(!d.overlay.fmt.contains_key(&(3, 1)));

    doc.set_cell(S0, 4, 1, "7").unwrap();
    doc.paste(S0, rng(4, 0, 4, 0), &clip, PasteMode::Formats)
        .unwrap();
    assert_eq!(edit(&doc, 4, 1), "7");
    assert_eq!(shown(&doc, 4, 1), "7.00");
    assert_eq!(edit(&doc, 4, 0), "");

    doc.paste(S0, rng(5, 0, 5, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(edit(&doc, 5, 1), "=A6*2");
    assert_eq!(
        doc.shared
            .sheet(S0)
            .unwrap()
            .data()
            .overlay
            .fmt
            .get(&(5, 1))
            .map(|s| s.to_string()),
        Some("0.00".into())
    );
}

#[test]
fn all_mode_overrides_column_format_with_general() {
    let mut doc = numbers_doc();
    doc.set_numfmt(S0, rng(0, 3, 4, 3), "0.00").unwrap(); // whole column D
    let clip = doc.copy(S0, rng(0, 0, 0, 0)).unwrap();
    doc.paste(S0, rng(0, 3, 0, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(shown(&doc, 0, 3), "1");
}

#[test]
fn paste_past_the_end_appends_rows_and_undo_restores() {
    let mut doc = numbers_doc();
    let before = snap(&doc);
    let clip = doc.copy(S0, rng(0, 0, 2, 2)).unwrap();
    doc.paste(S0, rng(4, 0, 4, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(doc.grid(S0).shape().rows, 7);
    assert_eq!(value(&doc, 6, 1), t("001"));
    assert!(doc.undo());
    assert_eq!(snap(&doc), before);
    assert_eq!(doc.grid(S0).shape().rows, 5);
}

#[test]
fn filtered_copy_takes_visible_rows_only() {
    let mut doc = numbers_doc();
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Gt, Value::Number(3.0)));
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    let clip = doc.copy(S0, rng(0, 0, 1, 0)).unwrap();
    assert_eq!(clip.to_tsv(), "4\r\n5\r\n");
    assert!(doc.cut(S0, rng(0, 0, 0, 0)).is_err());
}

#[test]
fn limits_and_empty() {
    let mut doc = mock_document(noop());
    assert!(doc.copy(S0, rng(0, 0, 4_000_000, 1)).is_err());
    let clip = doc.copy(S0, rng(0, 0, 0, 0)).unwrap();
    let err = doc
        .paste(S0, rng(0, 0, 4_000_000, 1), &clip, PasteMode::All)
        .unwrap_err();
    assert!(err.to_string().contains("limit"), "{err}");
    assert!(doc
        .paste(
            S0,
            rng(0, 0, 0, 0),
            &Clipboard::from_tsv(""),
            PasteMode::All
        )
        .is_err());
    // Reversed ranges are normalised.
    let clip = doc.copy(S0, rng(1, 1, 0, 0)).unwrap();
    assert_eq!((clip.rows(), clip.cols()), (2, 2));
}

#[test]
fn blocks_copy_per_cell_and_partial_paste_is_refused() {
    let rows = (0..crate::BLOCK_MIN_ROWS + 10)
        .map(|i| vec![Value::Number(i as f64)])
        .collect();
    let mut doc = mock_from_table(table(rows), noop());
    let n = crate::BLOCK_MIN_ROWS + 9;
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.fill_down(S0, rng(0, 1, n, 1)).unwrap();
    assert_eq!(
        doc.shared
            .sheet(S0)
            .unwrap()
            .state
            .read()
            .unwrap()
            .blocks
            .len(),
        1
    );
    let clip = doc.copy(S0, rng(5, 1, 6, 1)).unwrap();
    assert_eq!(clip.cell(0, 0).unwrap().formula(), Some("A6*2"));
    assert_eq!(clip.cell(1, 0).unwrap().value(), &Value::Number(12.0));
    doc.paste(S0, rng(0, 3, 0, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(edit(&doc, 0, 3), "=C1*2");
    let err = doc
        .paste(S0, rng(5, 1, 5, 1), &clip, PasteMode::All)
        .unwrap_err();
    assert!(err.to_string().contains("filled formula column"), "{err}");
    // Formats are fine over a block.
    doc.paste(S0, rng(5, 1, 5, 1), &clip, PasteMode::Formats)
        .unwrap();
    assert!(doc.cut(S0, rng(0, 0, 3, 1)).is_err());
}

#[test]
fn paste_covering_a_whole_block_replaces_it() {
    let rows = (0..crate::BLOCK_MIN_ROWS + 3)
        .map(|i| vec![Value::Number(i as f64)])
        .collect();
    let mut doc = mock_from_table(table(rows), noop());
    let n = crate::BLOCK_MIN_ROWS + 2;
    doc.set_cell(S0, 0, 1, "=A1").unwrap();
    doc.fill_down(S0, rng(0, 1, n, 1)).unwrap();
    let before = snap(&doc);
    let clip = Clipboard::from_tsv("x\r\n");
    doc.paste(S0, rng(0, 1, n, 1), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(snap(&doc)[0].3, 0);
    assert_eq!(edit(&doc, 7, 1), "x");
    assert!(doc.undo());
    assert_eq!(snap(&doc), before);
}

#[test]
fn cut_moves_clears_and_retargets_in_one_undo_step() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "1").unwrap();
    doc.set_cell(S0, 1, 0, "2").unwrap();
    doc.set_cell(S0, 0, 1, "=A1+A2").unwrap(); // moved with the cut, refs follow
    doc.set_cell(S0, 5, 0, "=A1*2").unwrap(); // elsewhere: retargeted
    doc.set_cell(S0, 6, 0, "=D2").unwrap(); // overwritten target: #REF!
    doc.set_cell(S0, 1, 3, "9").unwrap();
    doc.set_numfmt(S0, rng(0, 0, 0, 0), "0.00").unwrap();
    let before = snap(&doc);
    let clip = doc.cut(S0, rng(0, 0, 1, 1)).unwrap();
    assert!(clip.is_cut());
    assert_eq!(snap(&doc), before, "cut changes nothing");
    let r = doc
        .paste(S0, rng(0, 3, 0, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(0, 3, 1, 4));
    assert_eq!(edit(&doc, 0, 3), "1");
    assert_eq!(edit(&doc, 0, 4), "=D1+D2");
    assert_eq!(edit(&doc, 0, 0), "");
    assert_eq!(edit(&doc, 1, 0), "");
    assert_eq!(edit(&doc, 0, 1), "");
    assert_eq!(edit(&doc, 5, 0), "=D1*2");
    assert_eq!(edit(&doc, 6, 0), "=#REF!");
    assert_eq!(shown(&doc, 0, 3), "1.00", "format moved");
    let d = doc.shared.sheet(S0).unwrap().data();
    assert!(
        !d.overlay.fmt.contains_key(&(0, 0)),
        "source format cleared"
    );
    // Once only.
    let err = doc
        .paste(S0, rng(9, 0, 9, 0), &clip, PasteMode::All)
        .unwrap_err();
    assert!(err.to_string().contains("already pasted"), "{err}");
    assert!(clip.cut_consumed());
    assert!(doc.undo());
    assert_eq!(snap(&doc), before);
}

#[test]
fn cut_rules() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "1").unwrap();
    let clip = doc.cut(S0, rng(0, 0, 0, 0)).unwrap();
    assert!(doc
        .paste(S0, rng(1, 0, 1, 0), &clip, PasteMode::Values)
        .is_err());
    doc.set_cell(S0, 3, 3, "x").unwrap();
    let err = doc
        .paste(S0, rng(1, 0, 1, 0), &clip, PasteMode::All)
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    // Overlapping move.
    doc.set_cell(S0, 1, 0, "2").unwrap();
    let clip = doc.cut(S0, rng(0, 0, 1, 0)).unwrap();
    doc.paste(S0, rng(1, 0, 1, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(
        (edit(&doc, 0, 0), edit(&doc, 1, 0), edit(&doc, 2, 0)),
        ("".into(), "1".into(), "2".into())
    );
    // Another document.
    let mut other = mock_document(noop());
    let clip = doc.cut(S0, rng(1, 0, 1, 0)).unwrap();
    assert!(other
        .paste(S0, rng(0, 0, 0, 0), &clip, PasteMode::All)
        .is_err());
    // A copy works across documents.
    let clip = doc.copy(S0, rng(1, 0, 1, 0)).unwrap();
    other
        .paste(S0, rng(0, 0, 0, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(edit(&other, 0, 0), "1");
}

#[test]
fn external_tsv_and_html() {
    let mut doc = mock_document(noop());
    doc.paste_external(
        S0,
        rng(0, 0, 0, 0),
        Some("1\t50%\r\n=A1+1\tx\r\n"),
        None,
        PasteMode::All,
    )
    .unwrap();
    assert_eq!(edit(&doc, 1, 0), "=A1+1");
    assert_eq!(shown(&doc, 0, 1), "50%");
    // HTML wins when it has a table.
    let html = "<table><tr><td x:num=\"0.1\">0.10</td><td data-sheets-value='{\"1\":2,\"2\":\"007\"}'>007</td>\
                <td data-sheets-value='{\"1\":3,\"3\":0.2}' data-sheets-formula=\"=R[0]C[-2]*2\">0.2</td></tr></table>";
    doc.paste_external(
        S0,
        rng(4, 0, 4, 0),
        Some("ignored"),
        Some(html),
        PasteMode::All,
    )
    .unwrap();
    assert_eq!(value(&doc, 4, 0), Value::Number(0.1));
    assert_eq!(value(&doc, 4, 1), t("007"));
    assert_eq!(edit(&doc, 4, 2), "=A5*2");
    // Not a table: text is used.
    doc.paste_external(
        S0,
        rng(6, 0, 6, 0),
        Some("z"),
        Some("<b>z</b>"),
        PasteMode::All,
    )
    .unwrap();
    assert_eq!(edit(&doc, 6, 0), "z");
    assert!(doc
        .paste_external(S0, rng(6, 0, 6, 0), None, Some("<p/>"), PasteMode::All)
        .is_err());
}

#[test]
fn html_round_trip_of_a_copy() {
    let mut doc = mock_document(noop());
    doc.set_cell(S0, 0, 0, "1.5").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.set_cell(S0, 1, 0, "'007").unwrap();
    doc.set_cell(S0, 1, 1, "TRUE").unwrap();
    doc.set_numfmt(S0, rng(0, 0, 0, 0), "0.00").unwrap();
    let clip = doc.copy(S0, rng(0, 0, 1, 1)).unwrap();
    let html = clip.to_html();
    assert!(
        html.contains("data-sheets-formula=\"=R[0]C[-1]*2\""),
        "{html}"
    );
    assert!(
        html.contains("mso-number-format:&quot;0\\.00&quot;"),
        "{html}"
    );
    let back = Clipboard::from_html(&html).unwrap();
    assert_eq!((back.rows(), back.cols()), (2, 2));
    for i in 0..2 {
        for j in 0..2 {
            let (a, b) = (clip.cell(i, j).unwrap(), back.cell(i, j).unwrap());
            assert_eq!(a.value(), b.value());
            assert_eq!(a.numfmt(), b.numfmt());
            assert_eq!(a.display(), b.display());
            assert_eq!(a.formula(), b.formula());
        }
    }
    // Pasting the HTML elsewhere adjusts the R1C1 formula at the destination.
    doc.paste(S0, rng(5, 2, 5, 2), &back, PasteMode::All)
        .unwrap();
    assert_eq!(edit(&doc, 5, 3), "=C6*2");
    assert_eq!(value(&doc, 6, 2), t("007"));
    assert_eq!(value(&doc, 6, 3), Value::Bool(true));
}

fn fixture(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/query")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[test]
fn excel_fixture() {
    let c = Clipboard::from_html(&fixture("clipboard_excel.html")).unwrap();
    assert_eq!((c.rows(), c.cols()), (3, 4));
    let cell = |r, k| c.cell(r, k).unwrap();
    assert_eq!(cell(0, 0).display(), "Name");
    assert_eq!(cell(1, 1).value(), &Value::Number(1234.5));
    assert_eq!(cell(1, 1).numfmt(), Some("#,##0.00"));
    assert_eq!(cell(1, 2).numfmt(), Some("0.00%"));
    assert_eq!(cell(1, 2).value(), &Value::Number(0.125));
    assert_eq!(cell(1, 3).numfmt(), Some("m/d/yyyy"));
    assert_eq!(cell(2, 0).display(), "two\nlines & more");
    assert_eq!(cell(2, 1).value(), &Value::Text("007".into()));
    assert_eq!(cell(2, 1).numfmt(), Some("@"));
    assert_eq!(cell(2, 2).value(), &Value::Bool(true));
    assert_eq!(cell(2, 3).value(), &Value::Error(vg_core::ErrorKind::Div0));
    assert_eq!(cell(1, 0).display(), "a  b");
    assert_eq!(cell(0, 3).numfmt(), Some("\"$\"#,##0.00"));
}

#[test]
fn google_sheets_fixture() {
    let c = Clipboard::from_html(&fixture("clipboard_gsheets.html")).unwrap();
    assert_eq!((c.rows(), c.cols()), (2, 3));
    let cell = |r, k| c.cell(r, k).unwrap();
    assert_eq!(cell(0, 0).value(), &Value::Number(1.0));
    assert_eq!(cell(0, 1).value(), &Value::Text("hello".into()));
    assert_eq!(cell(0, 2).value(), &Value::Bool(false));
    assert_eq!(cell(1, 0).formula(), Some("A1*2"));
    assert_eq!(cell(1, 0).value(), &Value::Number(2.0));
    assert_eq!(cell(1, 1).numfmt(), Some("0.00"));
    assert_eq!(cell(1, 2).formula(), Some("SUM(A1:A2)"));
}

#[test]
fn libreoffice_fixture() {
    let c = Clipboard::from_html(&fixture("clipboard_libreoffice.html")).unwrap();
    assert_eq!((c.rows(), c.cols()), (2, 2));
    let cell = |r, k| c.cell(r, k).unwrap();
    assert_eq!(cell(0, 0).display(), "Item");
    assert!(!cell(0, 0).is_typed());
    assert_eq!(cell(1, 0).value(), &Value::Number(2.5));
    assert_eq!(cell(1, 0).numfmt(), Some("0.00"));
    assert_eq!(cell(1, 1).value(), &Value::Number(0.5));
    assert_eq!(cell(1, 1).numfmt(), Some("0%"));
    assert_eq!(cell(0, 1).numfmt(), None);
}

#[test]
fn plain_table_with_spans_fixture() {
    let c = Clipboard::from_html(&fixture("clipboard_plain.html")).unwrap();
    assert_eq!((c.rows(), c.cols()), (3, 3));
    assert_eq!(c.cell(0, 0).unwrap().display(), "Wide");
    assert_eq!(c.cell(0, 1).unwrap().value(), &Value::Empty);
    assert_eq!(c.cell(1, 2).unwrap().value(), &Value::Empty);
    assert_eq!(c.to_tsv(), "Wide\t\tTall\r\n1\t2\t\r\n3\t4\t5\r\n");
    let mut doc = mock_document(noop());
    doc.paste(S0, rng(0, 0, 0, 0), &c, PasteMode::All).unwrap();
    assert_eq!(value(&doc, 1, 0), Value::Number(1.0));
}

#[test]
fn oversized_tsv_is_bounded() {
    let mut text = "\t".repeat(20_000);
    text.push_str(&"\n".repeat(200_000));
    let start = Instant::now();
    let err = Clipboard::try_from_tsv(&text).unwrap_err();
    assert!(err.to_string().contains("columns"), "{err}");
    let c = Clipboard::from_tsv(&text);
    assert_eq!(c.cols() as u64, LAST_COL + 1);
    assert!(c.rows() * c.cols() as u64 <= MAX_CELL_OP);
    let tall = "x\n".repeat(4_000_001);
    assert!(Clipboard::try_from_tsv(&tall).is_err());
    assert_eq!(Clipboard::from_tsv(&tall).rows(), MAX_CELL_OP);
    let mut doc = mock_document(noop());
    assert!(doc
        .paste_external(S0, rng(0, 0, 0, 0), Some(&text), None, PasteMode::All)
        .is_err());
    assert!(start.elapsed() < Duration::from_secs(20));
}

/// Text that entry rules would turn into a number/formula/bool keeps a `'` prefix, so the
/// formula bar round trip and fill keep it text.
#[test]
fn pasted_text_stays_text_through_edit_and_fill() {
    let mut doc = numbers_doc(); // B = "001", C = "=A1" (source text)
    let html = "<style>.t{mso-number-format:\"\\@\"}</style><table><tr>\
                <td data-sheets-value='{\"1\":2,\"2\":\"007\"}'>007</td>\
                <td x:str>=B1</td><td class=t>TRUE</td><td x:str=\"'x\">'x</td></tr></table>";
    let ext = Clipboard::from_html(html).unwrap();
    assert_eq!(ext.cell(0, 0).unwrap().input(), "'007");
    let copied = doc.copy(S0, rng(0, 1, 0, 2)).unwrap();
    assert_eq!(copied.cell(0, 0).unwrap().input(), "'001");
    for mode in [PasteMode::All, PasteMode::Values, PasteMode::Formulas] {
        doc.paste(S0, rng(0, 4, 0, 4), &ext, mode).unwrap();
        doc.paste(S0, rng(0, 8, 0, 8), &copied, mode).unwrap();
        let want = [
            t("007"),
            t("=B1"),
            t("TRUE"),
            t("'x"),
            Value::Empty,
            Value::Empty,
        ];
        for (k, w) in want.iter().take(4).enumerate() {
            assert_eq!(&value(&doc, 0, 4 + k as Col), w, "{mode:?} col {k}");
        }
        assert_eq!(value(&doc, 0, 8), t("001"));
        assert_eq!(value(&doc, 0, 9), t("=A1"));
        // Formula bar round trip (F2 + Enter).
        for c in [4, 5, 6, 7, 8, 9] {
            let text = edit(&doc, 0, c);
            let before = value(&doc, 0, c);
            doc.set_cell(S0, 0, c, &text).unwrap();
            assert_eq!(value(&doc, 0, c), before, "{mode:?} re-entry of {text}");
        }
        // Ctrl+D.
        doc.fill_down(S0, rng(0, 4, 2, 9)).unwrap();
        for c in [4, 5, 6, 7, 8, 9] {
            assert_eq!(
                value(&doc, 2, c),
                value(&doc, 0, c),
                "{mode:?} fill col {c}"
            );
            assert!(
                !doc.shared
                    .sheet(S0)
                    .unwrap()
                    .data()
                    .edit(2, c)
                    .unwrap()
                    .formula
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Copy + paste anywhere, then undo, restores the document exactly.
    #[test]
    fn copy_paste_undo_restores(
        r0 in 0u64..6, c0 in 0u32..3, h in 1u64..4, w in 1u32..3,
        tr in 0u64..9, tc in 0u32..4, th in 1u64..5, tw in 1u32..4,
        mode in prop_oneof![Just(PasteMode::All), Just(PasteMode::Values), Just(PasteMode::Formulas), Just(PasteMode::Formats)],
    ) {
        let mut doc = numbers_doc();
        doc.set_cell(S0, 1, 3, "=A1+B2").unwrap();
        doc.set_cell(S0, 2, 0, "x").unwrap();
        doc.set_numfmt(S0, rng(0, 0, 1, 0), "0.00").unwrap();
        let before = snap(&doc);
        let clip = doc.copy(S0, rng(r0, c0, r0 + h - 1, c0 + w - 1)).unwrap();
        doc.paste(S0, rng(tr, tc, tr + th - 1, tc + tw - 1), &clip, mode).unwrap();
        prop_assert!(doc.undo());
        prop_assert_eq!(snap(&doc), before);
    }

    /// Cut + paste, then undo, restores the document exactly (and the paste moved the values).
    #[test]
    fn cut_paste_undo_restores(
        r0 in 0u64..5, c0 in 0u32..3, h in 1u64..3, w in 1u32..3,
        tr in 0u64..8, tc in 0u32..5,
    ) {
        let mut doc = mock_document(noop());
        for r in 0..6u64 {
            for c in 0..4u32 {
                doc.set_cell(S0, r, c, &format!("{}", r * 10 + c as u64)).unwrap();
            }
        }
        doc.set_cell(S0, 7, 0, "=A1+B2+C3").unwrap();
        let before = snap(&doc);
        let clip = doc.cut(S0, rng(r0, c0, r0 + h - 1, c0 + w - 1)).unwrap();
        doc.paste(S0, rng(tr, tc, tr, tc), &clip, PasteMode::All).unwrap();
        for i in 0..h {
            for j in 0..w {
                let want = clip.cell(i, j).unwrap().value().clone();
                prop_assert_eq!(value(&doc, tr + i, tc + j), want);
            }
        }
        // Pasting a cut onto itself is a no-op (nothing to undo).
        if (tr, tc) != (r0, c0) {
            prop_assert!(doc.undo());
        }
        prop_assert_eq!(snap(&doc), before);
    }

    /// HTML write -> parse keeps values, formats and formulas.
    #[test]
    fn html_round_trip(
        vals in proptest::collection::vec(prop_oneof![
            any::<f64>().prop_filter("finite", |x| x.is_finite()).prop_map(Value::Number),
            "\\PC*".prop_map(|s| Value::Text(s.as_str().into())),
            any::<bool>().prop_map(Value::Bool),
        ], 1..6),
        fmt in prop_oneof![Just(None), Just(Some("0.00")), Just(Some("\"$\"#,##0;[Red]-0")), Just(Some("@")), Just(Some("0\" kg\""))],
        dr in -3i64..3, dc in -2i64..2,
    ) {
        let n = vals.len();
        let cells: Vec<ClipCell> = vals.iter().enumerate().map(|(k, v)| {
            let formula = (k % 2 == 1).then(|| {
                let row = (5 + dr) as u64 + 1;
                let col = vg_core::col_name((3 + dc) as u32);
                format!("{col}{row}*$A$1")
            });
            ClipCell {
                input: "x".into(),
                value: v.clone(),
                display: plain_text(v),
                numfmt: fmt.map(Arc::from),
                xf: None,
                formula,
                r1c1: None,
                src: Some(CellRef { row: 5, col: 3 + k as u32 }),
                typed: true,
                spill: super::SpillPart::No,
                array: None,
            }
        }).collect();
        let clip = Clipboard { rows: 1, cols: n as Col, cells, origin: None, src_range: None, cut: None };
        let back = Clipboard::from_html(&clip.to_html()).unwrap();
        prop_assert_eq!(back.cols() as usize, n);
        for k in 0..n {
            let (a, b) = (clip.cell(0, k as Col).unwrap(), back.cell(0, k as Col).unwrap());
            prop_assert_eq!(a.value(), b.value());
            prop_assert_eq!(a.numfmt(), b.numfmt());
            prop_assert_eq!(a.r1c1(), b.r1c1.clone());
        }
    }

    /// from_html never panics.
    #[test]
    fn from_html_never_panics(s in "(<td|<tr|<table|</td>|</table>|<style>|\\.x\\{mso-number-format:|data-sheets-formula=\"=R\\[|x:num=|colspan=9|rowspan=|&#|&nbsp;|\\PC){0,80}") {
        let _ = Clipboard::from_html(&s);
    }
}
