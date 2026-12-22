//! Dynamic-array (spill) support through the real backend: display, edit text, blocking,
//! undo/redo, sort/search over spilled values and CSV save.
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellFlags, CellRange, CellWindow, Col, GridModel, NoopNotifier, SearchQuery, SheetId, SortKey,
    SortKind,
};
use vg_doc::{
    DocEvent, Document, FindQuery, FindScope, JobId, JobResult, LookIn, PasteMode, SaveFormat,
    SaveScope,
};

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

fn rect(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn col_texts(g: &Arc<dyn GridModel>, col: Col, rows: u64) -> Vec<String> {
    (0..rows).map(|r| text(g, r, col)).collect()
}

#[test]
fn copy_paste_of_a_spill_with_its_anchor_respills() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    let clip = doc.copy(S0, rect(0, 0, 2, 0)).unwrap();
    doc.paste(S0, rect(0, 2, 0, 2), &clip, PasteMode::All)
        .unwrap();
    settle(&doc);
    assert_eq!(col_texts(&g, 2, 3), ["1", "2", "3"]);
    assert_eq!(g.edit_text(0, 2), "=SEQUENCE(3)");
    // One undo step removes the whole pasted spill again.
    assert!(doc.undo());
    settle(&doc);
    assert_eq!(col_texts(&g, 2, 3), ["", "", ""]);
    assert_eq!(col_texts(&g, 0, 3), ["1", "2", "3"]);
}

#[test]
fn copy_of_a_spill_without_its_anchor_pastes_values() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    let clip = doc.copy(S0, rect(1, 0, 2, 0)).unwrap();
    doc.paste(S0, rect(1, 2, 1, 2), &clip, PasteMode::All)
        .unwrap();
    settle(&doc);
    assert_eq!(col_texts(&g, 2, 3), ["", "2", "3"]);
    assert_eq!(g.edit_text(1, 2), "2");
    // Cutting part of a spill is refused.
    assert!(doc.cut(S0, rect(1, 0, 2, 0)).is_err());
}

#[test]
fn cut_paste_of_a_whole_spill_moves_it() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    let clip = doc.cut(S0, rect(0, 0, 2, 0)).unwrap();
    doc.paste(S0, rect(0, 2, 0, 2), &clip, PasteMode::All)
        .unwrap();
    settle(&doc);
    assert_eq!(col_texts(&g, 2, 3), ["1", "2", "3"]);
    assert_eq!(col_texts(&g, 0, 3), ["", "", ""]);
}

#[test]
fn find_in_formulas_skips_spilled_cells_and_replace_leaves_the_spill_alone() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(4)");
    let g = doc.grid(S0);
    let mut q = FindQuery::new("3", FindScope::Sheet(S0));
    q.look_in = LookIn::Values;
    let id = doc.find_all(q.clone());
    wait_job(&mut doc, id);
    assert_eq!(
        doc.find_hits(id, 0).len(),
        1,
        "values mode finds the spilled 3"
    );
    q.look_in = LookIn::Formulas;
    let id = doc.find_all(q.clone());
    wait_job(&mut doc, id);
    assert!(doc.find_hits(id, 0).is_empty());
    let id = doc.replace_all(q, "x");
    wait_job(&mut doc, id);
    settle(&doc);
    assert_eq!(col_texts(&g, 0, 4), ["1", "2", "3", "4"]);
}

#[test]
fn row_insert_and_delete_rebuild_the_spill() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3)");
    let g = doc.grid(S0);
    assert_eq!(col_texts(&g, 0, 3), ["1", "2", "3"]);
    // Inserting rows above the anchor moves it; no spill cell may stay behind.
    doc.insert_rows(S0, 0, 2).unwrap();
    settle(&doc);
    assert_eq!(col_texts(&g, 0, 6), ["", "", "1", "2", "3", ""]);
    assert!(doc.undo());
    settle(&doc);
    assert_eq!(col_texts(&g, 0, 5), ["1", "2", "3", "", ""]);
    assert!(doc.redo());
    settle(&doc);
    doc.delete_rows(S0, 0, 2).unwrap();
    settle(&doc);
    assert_eq!(col_texts(&g, 0, 4), ["1", "2", "3", ""]);
}

#[test]
fn unrelated_edits_keep_the_spill_and_a_far_edit_does_not_disturb_it() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "=SEQUENCE(3,2)");
    set(&mut doc, 10, 10, "5");
    set(&mut doc, 11, 10, "=K11*2");
    let g = doc.grid(S0);
    assert_eq!(col_texts(&g, 1, 3), ["2", "4", "6"]);
    assert_eq!(text(&g, 11, 10), "10");
}

#[test]
fn spilled_values_follow_their_precedents() {
    let mut doc = new_doc();
    set(&mut doc, 0, 0, "1");
    set(&mut doc, 1, 0, "2");
    set(&mut doc, 2, 0, "3");
    // Spill whose values (not size) depend on A1:A3.
    set(&mut doc, 0, 2, "=A1:A3*10");
    // Spill whose size depends on A1.
    set(&mut doc, 0, 4, "=SEQUENCE(A1)");
    settle(&doc);
    let g = doc.grid(SheetId(0));
    assert_eq!(col_texts(&g, 2, 3), vec!["10", "20", "30"]);
    set(&mut doc, 1, 0, "7");
    settle(&doc);
    assert_eq!(col_texts(&g, 2, 3), vec!["10", "70", "30"]);
    set(&mut doc, 0, 0, "3");
    settle(&doc);
    assert_eq!(col_texts(&g, 4, 3), vec!["1", "2", "3"]);
    assert_eq!(col_texts(&g, 2, 3), vec!["30", "70", "30"]);
    assert!(doc.undo());
    settle(&doc);
    assert_eq!(col_texts(&g, 4, 3), vec!["1", "", ""]);
    assert_eq!(col_texts(&g, 2, 3), vec!["10", "70", "30"]);
}
