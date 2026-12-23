//! Formatting commands over the mock backend: model, undo/redo, whole-column cost, merges
//! and structural edits.
use super::*;
use crate::testkit::mock_from_table;
use std::sync::Arc;
use std::time::Instant;
use vg_core::{CellFlags, CellWindow, GridModel, MemTable, NoopNotifier, Value};

const S0: SheetId = SheetId(0);

fn doc(rows: u64, cols: Col) -> Document {
    mock_from_table(
        Arc::new(MemTable::synthetic(rows, cols)),
        Arc::new(NoopNotifier),
    )
}

fn rng(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn bold() -> StylePatch {
    StylePatch {
        bold: Some(true),
        ..StylePatch::default()
    }
}

fn layer(d: &Document) -> Arc<StyleLayer> {
    d.shared.sheet(S0).unwrap().data().overlay.style.clone()
}

fn win(d: &Document, rows: std::ops::Range<u64>, cols: std::ops::Range<Col>) -> CellWindow {
    let mut w = CellWindow::new(rows.clone(), cols.clone());
    d.grid(S0).fetch(rows, cols, &mut w);
    w
}

#[test]
fn every_attribute_is_set_read_and_undone() {
    let mut d = doc(10, 4);
    let p = StylePatch {
        bold: Some(true),
        italic: Some(true),
        underline: Some(Underline::Double),
        strike: Some(true),
        font_size: Some(28),
        font_name: Some(Some("Arial".into())),
        font_color: Some(Some([1, 2, 3])),
        fill: Some(Some([4, 5, 6])),
        halign: Some(HAlign::Center),
        valign: Some(VAlign::Top),
        wrap: Some(true),
        indent: Some(2),
        ..StylePatch::default()
    };
    d.set_style(S0, rng(1, 1, 2, 2), &p).unwrap();
    for (r, c) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
        let xf = d.cell_xf(S0, r, c);
        assert!(xf.bold && xf.italic && xf.strike && xf.wrap, "{r},{c}");
        assert_eq!(xf.underline, Underline::Double);
        assert_eq!(xf.font_size, 28);
        assert_eq!(xf.font_name.as_deref(), Some("Arial"));
        assert_eq!(xf.font_color, Some([1, 2, 3]));
        assert_eq!(xf.fill, Some([4, 5, 6]));
        assert_eq!(
            (xf.halign, xf.valign, xf.indent),
            (HAlign::Center, VAlign::Top, 2)
        );
    }
    assert_eq!(d.cell_xf(S0, 0, 0), CellXf::default());
    assert_eq!(d.cell_xf(S0, 3, 1), CellXf::default());
    assert!(d.undo());
    assert_eq!(d.cell_xf(S0, 1, 1), CellXf::default());
    assert!(d.redo());
    assert!(d.cell_xf(S0, 2, 2).strike);
}

#[test]
fn patches_compose_and_noops_record_nothing() {
    let mut d = doc(5, 3);
    d.set_style(S0, rng(0, 0, 0, 0), &bold()).unwrap();
    d.set_style(
        S0,
        rng(0, 0, 0, 0),
        &StylePatch {
            italic: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let xf = d.cell_xf(S0, 0, 0);
    assert!(xf.bold && xf.italic);
    // Setting what is already set (and what is default on an unformatted cell) is no step.
    d.set_style(S0, rng(0, 0, 0, 0), &bold()).unwrap();
    d.set_style(S0, rng(3, 1, 3, 1), &StylePatch::default())
        .unwrap();
    assert!(d.undo());
    let xf = d.cell_xf(S0, 0, 0);
    assert!(xf.bold && !xf.italic, "one undo = one operation");
    assert!(d.undo());
    assert_eq!(d.cell_xf(S0, 0, 0), CellXf::default());
    assert!(!d.undo());
}

#[test]
fn whole_column_is_one_entry_on_a_huge_sheet() {
    let mut d = doc(300_000, 3);
    let t = Instant::now();
    d.set_style(S0, rng(0, 1, u64::MAX / 2, 1), &bold())
        .unwrap();
    assert!(t.elapsed().as_millis() < 500, "took {:?}", t.elapsed());
    let l = layer(&d);
    assert_eq!(l.cols.len(), 1);
    assert!(l.cells.is_empty(), "no per-cell entries");
    assert!(d.cell_xf(S0, 299_999, 1).bold);
    assert!(d.cell_xf(S0, 0, 1).bold);
    assert!(!d.cell_xf(S0, 5, 0).bold);
    // The grid sees it too.
    let w = win(&d, 10..12, 0..3);
    assert!(w.get(10, 1).unwrap().1.flags.contains(CellFlags::BOLD));
    assert!(!w.get(10, 0).unwrap().1.flags.contains(CellFlags::BOLD));
    assert!(d.undo());
    assert!(layer(&d).cols.is_empty());
    assert!(!d.cell_xf(S0, 10, 1).bold);
}

#[test]
fn whole_row_is_one_entry_and_a_cell_beats_its_row() {
    let mut d = doc(1000, 3);
    d.set_style(S0, rng(4, 0, 4, 2), &bold()).unwrap();
    let l = layer(&d);
    assert_eq!(l.rows.len(), 1);
    assert!(l.cells.len() <= 3, "small sheet: existing cells too");
    for c in 0..3 {
        assert!(d.cell_xf(S0, 4, c).bold);
    }
    d.set_style(
        S0,
        rng(4, 1, 4, 1),
        &StylePatch {
            bold: Some(false),
            ..StylePatch::default()
        },
    )
    .unwrap();
    assert!(!d.cell_xf(S0, 4, 1).bold);
    assert!(d.cell_xf(S0, 4, 0).bold);
}

#[test]
fn newest_of_row_and_column_wins() {
    let mut d = doc(300_000, 3);
    let fill = |c| StylePatch {
        fill: Some(Some(c)),
        ..StylePatch::default()
    };
    d.set_style(S0, rng(0, 1, u64::MAX / 2, 1), &fill([1, 1, 1]))
        .unwrap();
    d.set_style(S0, rng(7, 0, 7, 2), &fill([2, 2, 2])).unwrap();
    // Whole rows of a big sheet: (7, 1) is where they cross.
    assert_eq!(d.cell_xf(S0, 7, 1).fill, Some([2, 2, 2]));
    assert_eq!(d.cell_xf(S0, 8, 1).fill, Some([1, 1, 1]));
    assert_eq!(d.cell_xf(S0, 7, 2).fill, Some([2, 2, 2]));
}

#[test]
fn too_large_partial_ranges_are_refused() {
    let mut d = doc(600_000, 4);
    let e = d.set_style(S0, rng(1, 0, 599_998, 1), &bold()).unwrap_err();
    assert!(e.to_string().contains("whole columns"), "{e}");
    assert!(!d.undo());
}

#[test]
fn borders_outline_all_inner_none() {
    let mut d = doc(10, 5);
    let thin = Border::new(BorderStyle::Thin, Some([9, 9, 9]));
    d.set_borders(S0, rng(1, 1, 3, 3), BorderOp::Outline, thin)
        .unwrap();
    let b = |d: &Document, r, c| d.cell_xf(S0, r, c).borders;
    assert_eq!(b(&d, 1, 1).left, thin);
    assert_eq!(b(&d, 1, 1).top, thin);
    assert!(b(&d, 1, 1).right.is_none() && b(&d, 1, 1).bottom.is_none());
    assert_eq!(b(&d, 3, 3).right, thin);
    assert_eq!(b(&d, 3, 3).bottom, thin);
    assert!(b(&d, 2, 2).is_none(), "the middle cell has no border");
    assert_eq!(b(&d, 2, 3).right, thin);
    assert!(b(&d, 4, 4).is_none());
    assert!(d.undo());
    assert!(b(&d, 1, 1).is_none());
    assert!(d.redo());

    let thick = Border::new(BorderStyle::Thick, None);
    d.set_borders(S0, rng(1, 1, 3, 3), BorderOp::Inner, thick)
        .unwrap();
    assert_eq!(b(&d, 2, 2).right, thick);
    assert_eq!(b(&d, 1, 1).bottom, thick);
    assert_eq!(b(&d, 3, 3).right, thin, "outline kept");
    assert!(b(&d, 3, 3).bottom == thin);

    d.set_borders(S0, rng(1, 1, 3, 3), BorderOp::All, thin)
        .unwrap();
    assert_eq!(b(&d, 2, 2).left, thin);
    d.set_borders(S0, rng(0, 0, 9, 4), BorderOp::None, Border::default())
        .unwrap();
    assert!(b(&d, 2, 2).is_none());
    // Each border command is one undo step.
    assert!(d.undo());
    assert_eq!(b(&d, 2, 2).left, thin);
}

#[test]
fn outline_of_a_whole_column_is_cheap() {
    let mut d = doc(300_000, 3);
    let thin = Border::new(BorderStyle::Medium, None);
    d.set_borders(S0, rng(0, 1, u64::MAX / 2, 1), BorderOp::Outline, thin)
        .unwrap();
    let l = layer(&d);
    assert!(
        l.cells.len() < 10 && l.cols.len() == 1,
        "{} cells",
        l.cells.len()
    );
    assert_eq!(d.cell_xf(S0, 123_456, 1).borders.left, thin);
    assert_eq!(d.cell_xf(S0, 123_456, 1).borders.right, thin);
    assert!(d.cell_xf(S0, 123_456, 1).borders.top.is_none());
    assert_eq!(d.cell_xf(S0, 0, 1).borders.top, thin);
}

#[test]
fn merge_keeps_top_left_value_and_undoes() {
    let mut d = doc(6, 4);
    let tl = d.grid(S0).edit_text(1, 1);
    assert!(!tl.is_empty());
    d.merge(S0, rng(1, 1, 2, 2), MergeKind::Merge).unwrap();
    assert_eq!(d.merges(S0), vec![rng(1, 1, 2, 2)]);
    let g = d.grid(S0);
    assert_eq!(g.edit_text(1, 1), tl);
    assert_eq!(g.edit_text(1, 2), "");
    assert_eq!(g.edit_text(2, 1), "");
    assert_eq!(g.edit_text(2, 2), "");
    // The window carries the merged range and its top-left text, even when the top-left
    // cell is outside the window.
    let w = win(&d, 2..4, 0..4);
    assert_eq!(w.merges.len(), 1);
    assert_eq!(w.merges[0].range, rng(1, 1, 2, 2));
    assert_eq!(w.merges[0].text, g.edit_text(1, 1).replace('\n', " "));
    assert!(d.undo());
    assert!(d.merges(S0).is_empty());
    assert_eq!(
        d.grid(S0).edit_text(2, 2),
        win(&d, 2..3, 2..3).get(2, 2).unwrap().0
    );
    assert_ne!(d.grid(S0).edit_text(2, 2), "", "values come back");
    assert!(d.redo());
    assert_eq!(d.merges(S0).len(), 1);
}

#[test]
fn merge_across_unmerge_and_overlaps() {
    let mut d = doc(6, 4);
    d.merge(S0, rng(0, 0, 2, 1), MergeKind::Across).unwrap();
    assert_eq!(
        d.merges(S0),
        vec![rng(0, 0, 0, 1), rng(1, 0, 1, 1), rng(2, 0, 2, 1)]
    );
    // Merging a range that overlaps merges replaces them.
    d.merge(S0, rng(1, 0, 3, 3), MergeKind::Merge).unwrap();
    assert_eq!(d.merges(S0), vec![rng(0, 0, 0, 1), rng(1, 0, 3, 3),]);
    d.unmerge(S0, rng(2, 2, 2, 2)).unwrap();
    assert_eq!(d.merges(S0), vec![rng(0, 0, 0, 1)]);
    // Unmerging nothing records nothing.
    let before = d.undo.len();
    d.unmerge(S0, rng(5, 3, 5, 3)).unwrap();
    assert_eq!(d.undo.len(), before);
    // One cell cannot be merged.
    assert!(d.merge(S0, rng(4, 0, 4, 0), MergeKind::Merge).is_err());
    assert!(d.merge(S0, rng(4, 0, 5, 0), MergeKind::Across).is_err());
}

#[test]
fn merge_and_center_centres_and_keeps_outer_borders() {
    let mut d = doc(4, 4);
    let thin = Border::new(BorderStyle::Thin, None);
    d.set_borders(S0, rng(0, 0, 1, 2), BorderOp::Outline, thin)
        .unwrap();
    d.merge(S0, rng(0, 0, 1, 2), MergeKind::MergeCenter)
        .unwrap();
    let xf = d.cell_xf(S0, 0, 0);
    assert_eq!(xf.halign, HAlign::Center);
    assert_eq!(xf.borders.left, thin);
    assert_eq!(xf.borders.top, thin);
    assert_eq!(xf.borders.right, thin, "taken from the corner it covers");
    assert_eq!(xf.borders.bottom, thin);
}

#[test]
fn merges_are_off_in_a_sorted_view() {
    let mut d = doc(6, 3);
    d.merge(S0, rng(1, 0, 2, 1), MergeKind::Merge).unwrap();
    let _ = d.sort(
        S0,
        vec![vg_core::SortKey {
            col: 0,
            descending: true,
            kind: vg_core::SortKind::Number,
        }],
    );
    // Wait for the view.
    let t = Instant::now();
    while d.grid(S0).epoch() == 0 && t.elapsed().as_secs() < 2 {
        d.poll();
    }
    for _ in 0..200 {
        d.poll();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(d.merges(S0).is_empty());
    assert!(d.merge(S0, rng(0, 0, 1, 1), MergeKind::Merge).is_err());
}

#[test]
fn structural_edits_move_formats_and_merges() {
    let mut d = doc(10, 4);
    d.set_style(S0, rng(5, 1, 5, 1), &bold()).unwrap();
    d.merge(S0, rng(2, 0, 3, 1), MergeKind::Merge).unwrap();
    d.set_style(S0, rng(8, 0, 8, 3), &bold()).unwrap();
    // Insert above everything: all move down.
    d.insert_rows(S0, 0, 2).unwrap();
    assert!(d.cell_xf(S0, 7, 1).bold);
    assert!(!d.cell_xf(S0, 5, 1).bold);
    assert_eq!(d.merges(S0), vec![rng(4, 0, 5, 1)]);
    assert!(d.cell_xf(S0, 10, 3).bold, "row formats move too");
    // Insert inside the merge: it grows.
    d.insert_rows(S0, 5, 1).unwrap();
    assert_eq!(d.merges(S0), vec![rng(4, 0, 6, 1)]);
    // Delete rows covering part of it: it shrinks; all of it: it goes.
    d.delete_rows(S0, 6, 1).unwrap();
    assert_eq!(d.merges(S0), vec![rng(4, 0, 5, 1)]);
    d.delete_rows(S0, 3, 4).unwrap();
    assert!(d.merges(S0).is_empty());
    // Everything comes back with undo, in order.
    assert!(d.undo());
    assert_eq!(d.merges(S0), vec![rng(4, 0, 5, 1)]);
    assert!(d.undo());
    assert!(d.undo());
    assert!(d.undo());
    assert_eq!(d.merges(S0), vec![rng(2, 0, 3, 1)]);
    assert!(d.cell_xf(S0, 5, 1).bold);
    assert!(d.redo());
    assert!(d.cell_xf(S0, 7, 1).bold);
}

#[test]
fn column_edits_move_column_formats_and_merges() {
    let mut d = doc(300_000, 4);
    d.set_style(S0, rng(0, 2, u64::MAX / 2, 2), &bold())
        .unwrap();
    d.merge(S0, rng(1, 1, 1, 2), MergeKind::Merge).unwrap();
    d.insert_cols(S0, 0, 1).unwrap();
    assert!(d.cell_xf(S0, 77, 3).bold);
    assert!(!d.cell_xf(S0, 77, 2).bold);
    assert_eq!(d.merges(S0), vec![rng(1, 2, 1, 3)]);
    d.delete_cols(S0, 3, 1).unwrap();
    assert!(d.merges(S0).is_empty(), "a merge cut to one cell goes");
    assert!(d.undo());
    assert!(d.cell_xf(S0, 77, 3).bold);
}

#[test]
fn clearing_formats_with_set_xf() {
    let mut d = doc(4, 3);
    d.set_style(S0, rng(0, 0, 1, 1), &bold()).unwrap();
    d.set_xf(S0, rng(0, 0, 1, 1), &CellXf::default()).unwrap();
    assert_eq!(d.cell_xf(S0, 0, 0), CellXf::default());
    assert!(d.undo());
    assert!(d.cell_xf(S0, 0, 0).bold);
}

#[test]
fn underline_and_size_reach_the_grid_window() {
    let mut d = doc(4, 3);
    d.set_style(
        S0,
        rng(1, 1, 1, 1),
        &StylePatch {
            underline: Some(Underline::Single),
            font_size: Some(40),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let w = win(&d, 0..3, 0..3);
    let (_, c) = w.get(1, 1).unwrap();
    let xf = w.xf(c).expect("rich format in the window palette");
    assert_eq!((xf.underline, xf.font_size), (Underline::Single, 40));
    assert!(w.xf(w.get(0, 0).unwrap().1).is_none());
}

#[test]
fn style_ids_are_shared_between_equal_formats() {
    let mut d = doc(4, 3);
    d.set_style(S0, rng(0, 0, 3, 0), &bold()).unwrap();
    let n = d.shared.style_sheet().xfs.len();
    d.set_style(S0, rng(0, 1, 3, 1), &bold()).unwrap();
    assert_eq!(
        d.shared.style_sheet().xfs.len(),
        n,
        "same format, same entry"
    );
    let l = layer(&d);
    assert_eq!(l.cells.get(&(0, 0)), l.cells.get(&(0, 1)));
}

#[test]
fn value_edits_do_not_touch_formats() {
    let mut d = doc(4, 3);
    d.set_style(S0, rng(1, 1, 1, 1), &bold()).unwrap();
    d.set_cell(S0, 1, 1, "hello").unwrap();
    assert!(d.cell_xf(S0, 1, 1).bold);
    assert_eq!(win(&d, 1..2, 1..2).get(1, 1).unwrap().0, "hello");
    let _ = Value::Empty;
}
