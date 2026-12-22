//! Dynamic-array (spill) support through the real backend: display, edit text, blocking,
//! undo/redo, sort/search over spilled values and CSV save.
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellFlags, CellRange, CellWindow, Col, GridModel, NoopNotifier, SearchQuery, SheetId, SortKey,
    SortKind,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn new_doc() -> Document {
    Document::new_empty(Arc::new(NoopNotifier))
}

fn settle(doc: &Document) {
    let start = Instant::now();
    while doc.is_recalculating() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "recalc timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Edits then waits for the recalculation those edits kicked off.
fn set(doc: &mut Document, row: u64, col: Col, input: &str) {
    doc.set_cell(S0, row, col, input).unwrap();
    settle(doc);
}

fn cell(g: &Arc<dyn GridModel>, row: u64, col: Col) -> (String, CellFlags) {
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col)
        .map(|c| (c.0.to_string(), c.1.flags))
        .unwrap_or_default()
}

fn text(g: &Arc<dyn GridModel>, row: u64, col: Col) -> String {
    cell(g, row, col).0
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
        assert!(start.elapsed() < Duration::from_secs(30), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn spill_shows_values_without_formula_or_edited_flags() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3,2)");
    let g = doc.grid(S0);
    let expect = [["1", "2"], ["3", "4"], ["5", "6"]];
    for (r, row) in expect.iter().enumerate() {
        for (c, want) in row.iter().enumerate() {
            let (t, f) = cell(&g, r as u64, c as Col);
            assert_eq!(&t, want, "cell {r},{c}");
            let is_anchor = r == 0 && c == 0;
            assert_eq!(f.contains(CellFlags::FORMULA), is_anchor, "formula {r},{c}");
            assert_eq!(f.contains(CellFlags::EDITED), is_anchor, "edited {r},{c}");
        }
    }
    // Below / right of the spill stays blank.
    assert_eq!(text(&g, 3, 0), "");
    assert_eq!(text(&g, 0, 2), "");
    // The sheet grew to hold the spill.
    assert!(g.shape().rows >= 3);
}

#[test]
fn edit_text_of_spilled_cell_is_the_anchor_formula() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    assert_eq!(g.edit_text(0, 0), "=SEQUENCE(3)");
    assert_eq!(g.edit_text(2, 0), "=SEQUENCE(3)");
    assert_eq!(g.edit_text(3, 0), "");
}

#[test]
fn spill_resizes_and_shrinks() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(4)");
    let g = doc.grid(S0);
    assert_eq!(text(&g, 3, 0), "4");
    set(&mut doc, 0, 0, "=SEQUENCE(2)");
    assert_eq!(text(&g, 1, 0), "2");
    assert_eq!(text(&g, 2, 0), "");
    assert_eq!(text(&g, 3, 0), "");
    set(&mut doc, 0, 0, "7");
    assert_eq!(text(&g, 1, 0), "");
}

#[test]
fn blocked_spill_shows_spill_error_and_unblocks() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    assert_eq!(text(&g, 2, 0), "3");
    // Typing into the spill range blocks it.
    set(&mut doc, 1, 0, "x");
    assert_eq!(text(&g, 0, 0), "#SPILL!");
    assert_eq!(text(&g, 1, 0), "x");
    assert_eq!(text(&g, 2, 0), "", "no stale spill cells while blocked");
    // Clearing it restores the spill.
    doc.clear_range(
        S0,
        CellRange {
            r0: 1,
            c0: 0,
            r1: 1,
            c1: 0,
        },
    )
    .unwrap();
    settle(&doc);
    assert_eq!(text(&g, 0, 0), "1");
    assert_eq!(text(&g, 1, 0), "2");
    assert_eq!(text(&g, 2, 0), "3");
}

#[test]
fn undo_redo_never_records_spill_cells() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    assert_eq!(text(&g, 2, 0), "3");
    // One undo step removes the formula and its whole spill.
    assert!(doc.undo());
    settle(&doc);
    for r in 0..3 {
        assert_eq!(text(&g, r, 0), "", "row {r} after undo");
    }
    assert!(doc.redo());
    settle(&doc);
    for (r, want) in ["1", "2", "3"].iter().enumerate() {
        assert_eq!(&text(&g, r as u64, 0), want, "row {r} after redo");
    }
    // Blocking edit and its undo.
    set(&mut doc, 1, 0, "x");
    assert_eq!(text(&g, 0, 0), "#SPILL!");
    assert!(doc.undo());
    settle(&doc);
    assert_eq!(text(&g, 0, 0), "1");
    assert_eq!(text(&g, 1, 0), "2");
    // Only the two user edits are undoable: nothing else is left below them.
    assert!(doc.undo());
    assert!(!doc.undo());
}

#[test]
fn formulas_read_spilled_cells_and_do_not_block_themselves() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    set(&mut doc, 0, 2, "=SUM(A1:A3)");
    let g = doc.grid(S0);
    assert_eq!(text(&g, 0, 2), "6");
    // Recalculating again (provider must not see the spill as data) keeps the spill.
    set(&mut doc, 5, 5, "1");
    assert_eq!(text(&g, 0, 0), "1");
    assert_eq!(text(&g, 2, 0), "3");
}

#[test]
fn sort_and_search_see_spilled_values() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(5)");
    let g = doc.grid(S0);
    let id = doc.sort(
        S0,
        vec![SortKey {
            col: 0,
            descending: true,
            kind: SortKind::Number,
        }],
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::ViewChanged));
    // Descending: the spilled 5 is first, wherever the anchor ends up.
    assert_eq!(text(&g, 0, 0), "5");
    assert_eq!(text(&g, 3, 0), "2");
    doc.clear_view(S0);
    let id = doc.search(
        S0,
        SearchQuery {
            needle: "4".into(),
            case_sensitive: false,
            whole_cell: true,
            col: None,
        },
    );
    let mut hits = Vec::new();
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            match e {
                DocEvent::SearchHits { hits: h, .. } => hits.extend(h),
                DocEvent::JobDone { id: i, .. } if i == id => {
                    assert_eq!(hits.len(), 1);
                    assert_eq!((hits[0].row, hits[0].col), (3, 0));
                    return;
                }
                _ => {}
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "search timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn csv_save_writes_spilled_values() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3,2)");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("spill.csv");
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    let saved = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = saved.lines().collect();
    assert!(lines.len() >= 3, "{saved:?}");
    let body: Vec<&str> = lines.iter().rev().take(3).rev().copied().collect();
    assert_eq!(body, ["1,2", "3,4", "5,6"], "{saved:?}");
}
