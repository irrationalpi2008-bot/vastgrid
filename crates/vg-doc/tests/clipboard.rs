//! Clipboard end-to-end tests over the real backends (vg-csv, vg-numfmt, vg-formula, vg-fn).
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellFlags, CellRange, CellWindow, CmpOp, Col, GridModel, NoopNotifier, Notifier, Pred, SheetId,
    Value,
};
use vg_doc::{Clipboard, DocEvent, Document, JobResult, PasteMode};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

/// Displayed text, waiting until formula cells are evaluated.
fn shown(g: &Arc<dyn GridModel>, row: u64, col: Col) -> String {
    let start = Instant::now();
    loop {
        let mut w = CellWindow::new(row..row + 1, col..col + 1);
        g.fetch(row..row + 1, col..col + 1, &mut w);
        let (t, c) = w
            .get(row, col)
            .map(|(t, c)| (t.to_string(), c.flags))
            .unwrap_or_default();
        if !c.contains(CellFlags::PENDING) || start.elapsed() > Duration::from_secs(10) {
            return t;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_indexed(g: &Arc<dyn GridModel>) {
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn csv(dir: &Path, body: &str) -> std::path::PathBuf {
    let p = dir.join("data.csv");
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn formulas_adjust_and_recalculate() {
    let mut doc = Document::new_empty(noop());
    let g = doc.grid(S0);
    for (r, v) in ["1", "2", "3"].iter().enumerate() {
        doc.set_cell(S0, r as u64, 0, v).unwrap();
    }
    doc.set_cell(S0, 0, 1, "10").unwrap();
    doc.set_cell(S0, 0, 2, "=SUM(A1:A3)*$B$1").unwrap();
    assert_eq!(shown(&g, 0, 2), "60");
    let clip = doc.copy(S0, rng(0, 2, 0, 2)).unwrap();
    assert_eq!(clip.cell(0, 0).unwrap().display(), "60");
    for r in 1..4 {
        doc.set_cell(S0, r, 1, "1").unwrap();
    }
    let r = doc
        .paste(S0, rng(1, 3, 1, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(1, 3, 1, 3));
    assert_eq!(g.edit_text(1, 3), "=SUM(B2:B4)*$B$1");
    assert_eq!(shown(&g, 1, 3), "30");
    // Values: the computed number, no formula.
    doc.paste(S0, rng(5, 0, 5, 0), &clip, PasteMode::Values)
        .unwrap();
    assert_eq!(g.edit_text(5, 0), "60");
    // Off-grid reference: #REF!.
    doc.paste(S0, rng(0, 0, 0, 0), &clip, PasteMode::Formulas)
        .unwrap();
    assert_eq!(g.edit_text(0, 0), "=SUM(#REF!)*$B$1");
    assert!(doc.undo());
    assert_eq!(g.edit_text(0, 0), "1");
}

#[test]
fn csv_constants_keep_their_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv(dir.path(), "code,expr,n\n001,=A1,0.1\n002,=1+1,2.5\n");
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    let clip = doc.copy(S0, rng(0, 0, 1, 2)).unwrap();
    assert_eq!(clip.to_tsv(), "001\t=A1\t0.1\r\n002\t=1+1\t2.5\r\n");
    doc.paste(S0, rng(0, 4, 0, 4), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(shown(&g, 0, 4), "001");
    assert_eq!(shown(&g, 0, 5), "=A1");
    assert_eq!(shown(&g, 1, 5), "=1+1");
    assert!(!g.edit_text(0, 5).is_empty());
    // Pasting past the last row appends rows.
    doc.paste(S0, rng(2, 0, 2, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.shape().rows, 4);
    assert_eq!(shown(&g, 3, 1), "=1+1");
    // Round trip through HTML keeps text as text.
    let back = Clipboard::from_html(&clip.to_html()).unwrap();
    assert_eq!(back.cell(0, 0).unwrap().value(), &Value::Text("001".into()));
    assert_eq!(back.cell(0, 1).unwrap().value(), &Value::Text("=A1".into()));
}

#[test]
fn filtered_view_copies_visible_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut body = String::from("n\n");
    for i in 1..=10 {
        body.push_str(&format!("{i}\n"));
    }
    let path = csv(dir.path(), &body);
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Gt, Value::Number(7.0)));
    let start = Instant::now();
    'wait: loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::ViewChanged));
                    break 'wait;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
    let clip = doc.copy(S0, rng(0, 0, 2, 0)).unwrap();
    assert_eq!(clip.to_tsv(), "8\r\n9\r\n10\r\n");
    assert!(doc.cut(S0, rng(0, 0, 0, 0)).is_err());
}

#[test]
fn cut_moves_and_retargets_with_real_formulas() {
    let mut doc = Document::new_empty(noop());
    let g = doc.grid(S0);
    doc.set_cell(S0, 0, 0, "5").unwrap();
    doc.set_cell(S0, 0, 1, "=A1*2").unwrap();
    doc.set_cell(S0, 4, 2, "=B1+1").unwrap();
    doc.set_cell(S0, 9, 3, "7").unwrap();
    doc.set_cell(S0, 5, 2, "=SUM(D10)").unwrap();
    assert_eq!(shown(&g, 4, 2), "11");
    let clip = doc.cut(S0, rng(0, 0, 0, 1)).unwrap();
    // Paste over D10 (overwritten => references to it become #REF!).
    doc.paste(S0, rng(9, 2, 9, 2), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.edit_text(9, 2), "5");
    assert_eq!(g.edit_text(9, 3), "=C10*2");
    assert_eq!(g.edit_text(4, 2), "=D10+1");
    assert_eq!(g.edit_text(5, 2), "=SUM(#REF!)");
    assert_eq!(g.edit_text(0, 0), "");
    assert_eq!(g.edit_text(0, 1), "");
    assert_eq!(shown(&g, 4, 2), "11");
    assert_eq!(shown(&g, 5, 2), "#REF!");
    assert!(doc
        .paste(S0, rng(20, 0, 20, 0), &clip, PasteMode::All)
        .is_err());
    assert!(doc.undo());
    assert_eq!(g.edit_text(0, 1), "=A1*2");
    assert_eq!(g.edit_text(4, 2), "=B1+1");
    assert_eq!(g.edit_text(5, 2), "=SUM(D10)");
    assert_eq!(g.edit_text(9, 3), "7");
    assert_eq!(shown(&g, 4, 2), "11");
}

#[test]
fn external_html_and_tsv_use_excel_entry_rules_and_formats() {
    let mut doc = Document::new_empty(noop());
    let g = doc.grid(S0);
    let html = "<table><tr><td style='mso-number-format:Percent' x:num=\"0.125\">12.50%</td>\
                <td style='mso-number-format:\"0\\.000\"'>2.5</td><td>1/2/2020</td>\
                <td data-sheets-value='{\"1\":3,\"3\":4}' data-sheets-formula='=R[0]C[-2]+1.5'>4</td></tr></table>";
    let r = doc
        .paste_external(S0, rng(0, 0, 0, 0), Some("x"), Some(html), PasteMode::All)
        .unwrap();
    assert_eq!(r, rng(0, 0, 0, 3));
    assert_eq!(shown(&g, 0, 0), "12.50%");
    assert_eq!(shown(&g, 0, 1), "2.500");
    assert_eq!(shown(&g, 0, 2), "1/2/2020");
    assert_eq!(g.edit_text(0, 3), "=B1+1.5");
    assert_eq!(shown(&g, 0, 3), "4");
    doc.paste_external(
        S0,
        rng(2, 0, 2, 0),
        Some("50%\t=A1*2\r\n"),
        None,
        PasteMode::All,
    )
    .unwrap();
    assert_eq!(shown(&g, 2, 0), "50%");
    assert_eq!(shown(&g, 2, 1), "0.25");
}

#[test]
fn copy_to_html_carries_formats_and_r1c1() {
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "1234.5").unwrap();
    doc.set_numfmt(S0, rng(0, 0, 0, 0), "#,##0.00").unwrap();
    doc.set_cell(S0, 1, 0, "=A1/2").unwrap();
    let clip = doc.copy(S0, rng(0, 0, 1, 0)).unwrap();
    assert_eq!(clip.to_tsv(), "1,234.50\r\n617.25\r\n");
    let html = clip.to_html();
    assert!(html.contains("x:num=\"1234.5\""), "{html}");
    assert!(
        html.contains("data-sheets-formula=\"=R[-1]C[0]/2\""),
        "{html}"
    );
    let back = Clipboard::from_html(&html).unwrap();
    assert_eq!(back.cell(0, 0).unwrap().numfmt(), Some("#,##0.00"));
    assert_eq!(back.cell(1, 0).unwrap().formula(), Some("A1/2"));
    doc.paste(S0, rng(0, 2, 0, 2), &back, PasteMode::All)
        .unwrap();
    let g = doc.grid(S0);
    assert_eq!(shown(&g, 0, 2), "1,234.50");
    assert_eq!(g.edit_text(1, 2), "=C1/2");
}

/// Source cells of an untyped CSV: number, text, date-like, boolean-like and a typed-in `'007`.
fn untyped_doc(dir: &Path) -> (Document, Arc<dyn GridModel>) {
    let path = csv(
        dir,
        "1,abc,2024-01-05,TRUE,x\n2.50,hello,1/2/2024,false,y\n",
    );
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    doc.set_cell(S0, 0, 4, "'007").unwrap();
    (doc, g)
}

fn assert_moved_same(g: &Arc<dyn GridModel>, dc: Col) {
    for r in 0..2u64 {
        for c in [0, 1, 4] {
            if (r, c) == (1, 0) {
                continue; // source is the raw "2.50"; the moved number is 2.5 (checked by caller)
            }
            assert_eq!(
                g.edit_text(r, c + dc),
                g.edit_text(r, c),
                "edit_text at ({r},{c})"
            );
        }
    }
}

#[test]
fn copy_paste_untyped_csv_cells_keep_value_and_type() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, g) = untyped_doc(dir.path());
    let before: Vec<String> = (0..5).map(|c| g.edit_text(0, c)).collect();
    assert_eq!(before[0], "1");
    assert_eq!(before[4], "'007");
    let clip = doc.copy(S0, rng(0, 0, 1, 4)).unwrap();
    doc.paste(S0, rng(0, 7, 0, 7), &clip, PasteMode::All)
        .unwrap();
    assert_moved_same(&g, 7);
    for c in [0, 1, 4] {
        assert_eq!(shown(&g, 0, c + 7), shown(&g, 0, c));
    }
    assert_eq!(shown(&g, 0, 11), "007");
    assert_date_bool_coerced(&g);
}

/// Date-like and boolean-like CSV text become a date serial (with a date format) and booleans.
fn assert_date_bool_coerced(g: &Arc<dyn GridModel>) {
    assert_eq!(g.edit_text(0, 9), "45296");
    assert_ne!(shown(g, 0, 9), "45296");
    assert_eq!(g.edit_text(0, 10), "TRUE");
    assert_eq!(g.edit_text(1, 10), "FALSE");
    assert_eq!(g.edit_text(1, 7), "2.5");
}

#[test]
fn cut_paste_untyped_csv_cells_keep_value_and_type() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, g) = untyped_doc(dir.path());
    let edits: Vec<Vec<String>> = (0..2)
        .map(|r| (0..5).map(|c| g.edit_text(r, c)).collect())
        .collect();
    let shows: Vec<Vec<String>> = (0..2)
        .map(|r| (0..5).map(|c| shown(&g, r, c)).collect())
        .collect();
    let clip = doc.cut(S0, rng(0, 0, 1, 4)).unwrap();
    doc.paste(S0, rng(0, 7, 0, 7), &clip, PasteMode::All)
        .unwrap();
    for r in 0..2usize {
        for c in [0usize, 1, 4] {
            if (r, c) == (1, 0) {
                continue; // source is the raw "2.50"; the moved number is 2.5
            }
            let (rr, cc) = (r as u64, c as u64 as Col + 7);
            assert_eq!(g.edit_text(rr, cc), edits[r][c], "edit_text ({r},{c})");
            assert_eq!(shown(&g, rr, cc), shows[r][c], "display ({r},{c})");
        }
    }
    assert_eq!(g.edit_text(0, 7), "1");
    assert_eq!(shown(&g, 0, 11), "007");
    assert_date_bool_coerced(&g);
}

#[test]
fn untyped_csv_leading_zero_text_stays_text_on_cut_and_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv(dir.path(), "007,5\n");
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    let clip = doc.copy(S0, rng(0, 0, 0, 1)).unwrap();
    doc.paste(S0, rng(2, 0, 2, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.edit_text(2, 0), "'007");
    assert_eq!(g.edit_text(2, 1), "5");
    let clip = doc.cut(S0, rng(0, 0, 0, 1)).unwrap();
    doc.paste(S0, rng(4, 0, 4, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.edit_text(4, 0), "'007");
    assert_eq!(g.edit_text(4, 1), "5");
}

#[test]
fn untyped_csv_long_digit_ids_stay_text_on_copy() {
    let dir = tempfile::tempdir().unwrap();
    // 19 significant digits: vg-csv keeps it as text; a double would round it.
    let path = csv(dir.path(), "1234567890123456789,123456789012345\n");
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    let clip = doc.copy(S0, rng(0, 0, 0, 1)).unwrap();
    doc.paste(S0, rng(2, 0, 2, 0), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.edit_text(2, 0), "'1234567890123456789");
    // 15 significant digits still fit a double exactly: a number.
    assert_eq!(g.edit_text(2, 1), "123456789012345");
}

#[test]
fn copied_numbers_keep_full_precision() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv(dir.path(), "x\n");
    let mut doc = Document::open(&path, noop()).unwrap();
    let g = doc.grid(S0);
    wait_indexed(&g);
    doc.set_cell(S0, 0, 3, "3.14159265358979").unwrap();
    let clip = doc.copy(S0, rng(0, 3, 0, 3)).unwrap();
    doc.paste(S0, rng(1, 3, 1, 3), &clip, PasteMode::All)
        .unwrap();
    assert_eq!(g.edit_text(1, 3), "3.14159265358979");
}
