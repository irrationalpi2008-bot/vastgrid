//! Formatting commands over the mock backend: model, undo/redo, whole-column cost, merges
//! and structural edits.
use super::*;
use crate::overlay::MergeSet;
use crate::testkit::mock_from_table;
use std::sync::Arc;
use std::time::Instant;
use vg_core::{CellFlags, CellWindow, MemTable, NoopNotifier, Value};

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
    d.set_style(S0, rng(4, 0, 4, MAX_SHEET_COL), &bold())
        .unwrap();
    let l = layer(&d);
    assert_eq!(l.rows.len(), 1);
    assert!(l.cells.is_empty());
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
    d.set_style(S0, rng(7, 0, 7, MAX_SHEET_COL), &fill([2, 2, 2]))
        .unwrap();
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

fn styled_doc() -> Document {
    let mut d = doc(8, 4);
    d.set_style(
        S0,
        rng(0, 0, 0, 0),
        &StylePatch {
            bold: Some(true),
            fill: Some(Some([9, 8, 7])),
            font_size: Some(30),
            ..StylePatch::default()
        },
    )
    .unwrap();
    d
}

#[test]
fn paste_carries_formats_and_values_only_does_not() {
    use crate::PasteMode;
    let mut d = styled_doc();
    let clip = d.copy(S0, rng(0, 0, 0, 0)).unwrap();
    d.paste(S0, rng(3, 1, 3, 1), &clip, PasteMode::All).unwrap();
    let x = d.cell_xf(S0, 3, 1);
    assert!(
        x.bold && x.fill == Some([9, 8, 7]) && x.font_size == 30,
        "{x:?}"
    );
    d.paste(S0, rng(4, 1, 4, 1), &clip, PasteMode::Values)
        .unwrap();
    assert_eq!(d.cell_xf(S0, 4, 1), CellXf::default());
    d.paste(S0, rng(5, 1, 5, 1), &clip, PasteMode::Formats)
        .unwrap();
    assert!(d.cell_xf(S0, 5, 1).bold);
    // Formats paste over existing ones, a default format clears them, one undo step.
    let plain = d.copy(S0, rng(1, 1, 1, 1)).unwrap();
    d.paste(S0, rng(3, 1, 3, 1), &plain, PasteMode::All)
        .unwrap();
    assert_eq!(d.cell_xf(S0, 3, 1), CellXf::default());
    assert!(d.undo());
    assert!(d.cell_xf(S0, 3, 1).bold);
    // Tiling.
    let mut d = styled_doc();
    let clip = d.copy(S0, rng(0, 0, 0, 0)).unwrap();
    d.paste(S0, rng(2, 0, 4, 1), &clip, PasteMode::All).unwrap();
    assert!(d.cell_xf(S0, 4, 1).bold && d.cell_xf(S0, 2, 0).bold);
    assert!(!d.cell_xf(S0, 5, 0).bold);
}

#[test]
fn cut_moves_formats() {
    let mut d = styled_doc();
    let clip = d.cut(S0, rng(0, 0, 0, 0)).unwrap();
    d.paste(S0, rng(5, 2, 5, 2), &clip, crate::PasteMode::All)
        .unwrap();
    assert!(d.cell_xf(S0, 5, 2).bold);
    assert_eq!(
        d.cell_xf(S0, 0, 0),
        CellXf::default(),
        "the source loses its format"
    );
    assert!(d.undo());
    assert!(d.cell_xf(S0, 0, 0).bold);
    assert_eq!(d.cell_xf(S0, 5, 2), CellXf::default());
}

#[test]
fn fill_copies_formats() {
    let mut d = styled_doc();
    d.fill_series(S0, rng(0, 0, 0, 0), rng(0, 0, 3, 0), crate::FillMode::Auto)
        .unwrap();
    for r in 1..=3 {
        let x = d.cell_xf(S0, r, 0);
        assert!(x.bold && x.fill == Some([9, 8, 7]), "row {r}");
    }
    assert!(!d.cell_xf(S0, 4, 0).bold);
    assert!(d.undo());
    assert!(!d.cell_xf(S0, 2, 0).bold && d.cell_xf(S0, 0, 0).bold);
    // Ctrl+D (fill down) copies them too.
    d.fill_down(S0, rng(0, 0, 2, 0)).unwrap();
    assert!(d.cell_xf(S0, 2, 0).bold);
}

#[test]
fn a_selection_covering_all_the_data_is_not_a_whole_row() {
    // Filling A1:C1 of a 3 x 3 sheet must not format row 1 out to the last column.
    let mut d = doc(3, 3);
    d.set_style(S0, rng(0, 0, 0, 2), &bold()).unwrap();
    let l = layer(&d);
    assert!(l.rows.is_empty() && l.cols.is_empty(), "no line entries");
    assert_eq!(l.cells.len(), 3);
    assert!(!d.cell_xf(S0, 0, 3).bold, "column D is untouched");
    // Likewise a column of all the rows.
    d.set_style(S0, rng(0, 1, 2, 1), &bold()).unwrap();
    assert!(layer(&d).cols.is_empty());
    assert!(!d.cell_xf(S0, 3, 1).bold, "below the data is untouched");
    // Genuine whole-axis ranges are lines.
    d.set_style(S0, rng(0, 2, MAX_SHEET_ROW, 2), &bold())
        .unwrap();
    assert_eq!(layer(&d).cols.len(), 1);
    assert!(d.cell_xf(S0, 500, 2).bold);
}

/// A source whose first column carries format `style` (like a styled XLSX column).
struct StyledSrc {
    inner: MemTable,
    style: vg_core::StyleId,
}

impl vg_core::TableSource for StyledSrc {
    fn info(&self) -> vg_core::TableInfo {
        self.inner.info()
    }
    fn header(&self, c: Col) -> std::borrow::Cow<'_, str> {
        self.inner.header(c)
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
        cancel: &vg_core::Cancel,
        f: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
    ) -> vg_core::Result<()> {
        self.inner.scan_col(col, rows, cancel, f)
    }
    fn style(&self, _r: u64, c: Col) -> vg_core::StyleId {
        if c == 0 {
            self.style
        } else {
            0
        }
    }
}

#[test]
fn a_column_format_changes_only_the_attribute_set_on_styled_source_cells() {
    // Column A of a big sheet holds yellow dates in the file; italicise the whole column.
    let rows = 150_000;
    let src = StyledSrc {
        inner: MemTable::synthetic(rows, 2),
        style: 0,
    };
    let d = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    let yellow_date = d.shared.intern_xf(CellXf {
        numfmt_id: 14,
        fill: Some([255, 255, 0]),
        ..CellXf::default()
    });
    // Rebuild the document over a source that uses that id.
    let src = StyledSrc {
        inner: MemTable::synthetic(rows, 2),
        style: yellow_date,
    };
    let shared_styles = d.shared.style_sheet();
    let mut d2 = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    assert_eq!(
        d2.shared.intern_xf(shared_styles.xf(yellow_date)),
        yellow_date
    );
    let it = StylePatch {
        italic: Some(true),
        ..StylePatch::default()
    };
    let t = Instant::now();
    d2.set_style(S0, rng(0, 0, MAX_SHEET_ROW, 0), &it).unwrap();
    assert!(
        t.elapsed().as_millis() < 500,
        "independent of the sheet size"
    );
    let l = layer(&d2);
    assert!(l.cells.is_empty() && l.cols.len() == 1);
    for r in [0u64, 5, 149_999] {
        let x = d2.cell_xf(S0, r, 0);
        assert!(x.italic, "row {r}");
        assert_eq!(x.fill, Some([255, 255, 0]), "the fill stays at row {r}");
        assert_eq!(x.numfmt_id, 14, "the date format stays at row {r}");
    }
    // Empty cells below the data get the attribute only.
    let x = d2.cell_xf(S0, 200_000, 0);
    assert!(x.italic && x.fill.is_none());
    // A second operation composes with the first.
    d2.set_style(S0, rng(0, 0, MAX_SHEET_ROW, 0), &bold())
        .unwrap();
    let x = d2.cell_xf(S0, 7, 0);
    assert!(x.italic && x.bold && x.fill == Some([255, 255, 0]));
    assert!(d2.undo() && d2.undo());
    let x = d2.cell_xf(S0, 7, 0);
    assert!(!x.italic && x.fill == Some([255, 255, 0]));
}

#[test]
fn csv_prompt_only_for_formatting_in_use() {
    let mut d = doc(5, 3);
    assert!(!d.has_formatting());
    d.set_style(S0, rng(0, 0, 0, 0), &bold()).unwrap();
    assert!(d.has_formatting());
    assert!(d.undo());
    assert!(!d.has_formatting(), "an undone format is not formatting");
    // A structural edit of an unformatted sheet creates no merge list.
    d.insert_rows(S0, 1, 1).unwrap();
    assert!(layer(&d).merges.is_none());
    assert!(!d.has_formatting());
}

#[test]
fn merge_is_refused_inside_an_excel_table() {
    let mut d = doc(6, 4);
    d.tables.push(vg_core::ListObject {
        name: "T".into(),
        sheet: S0,
        range: rng(1, 1, 4, 2),
        header_rows: 1,
        totals_rows: 0,
        columns: Vec::new(),
        auto_filter: false,
        filter: Default::default(),
        style: None,
        removed_columns: Vec::new(),
        dxfs: Default::default(),
    });
    let e = d.merge(S0, rng(2, 1, 3, 1), MergeKind::Merge).unwrap_err();
    assert!(e.to_string().contains("table"), "{e}");
    assert!(d.merge(S0, rng(0, 3, 1, 3), MergeKind::Merge).is_ok());
}

#[test]
fn many_merges_are_found_without_scanning_them_all() {
    let n = 300_000u64;
    let list: Vec<CellRange> = (0..n).map(|i| rng(i * 2, 0, i * 2 + 1, 1)).collect();
    let set = MergeSet::new(list);
    let t = Instant::now();
    let mut hits = 0;
    for k in 0..10_000u64 {
        hits += set.query(k * 50..k * 50 + 40, 0..4).count();
    }
    assert!(hits > 0);
    assert!(
        t.elapsed().as_millis() < 200,
        "10k queries took {:?}",
        t.elapsed()
    );
    assert_eq!(set.at(11, 1), Some(rng(10, 0, 11, 1)));
    assert_eq!(set.at(11, 2), None);
    // Fetching a window of a sheet with many merges only looks at the visible ones.
    let d = doc(20, 4);
    d.shared
        .sheet(S0)
        .unwrap()
        .state
        .write()
        .unwrap()
        .update_overlay(|o| {
            Arc::make_mut(&mut o.style).merges = Some(Arc::new(set.clone()));
        });
    let t = Instant::now();
    for _ in 0..200 {
        let w = win(&d, 0..20, 0..4);
        assert_eq!(w.merges.len(), 10);
    }
    assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
    assert!(d.is_merged(S0, rng(3, 0, 3, 0)));
    assert!(!d.is_merged(S0, rng(3, 3, 3, 3)));
}

/// A source with a column default format (XLSX `<cols style>`): cells that hold something
/// have no format of their own, so the default does not apply to them.
struct ColDefault {
    inner: MemTable,
    style: vg_core::StyleId,
}

impl vg_core::TableSource for ColDefault {
    fn info(&self) -> vg_core::TableInfo {
        self.inner.info()
    }
    fn header(&self, c: Col) -> std::borrow::Cow<'_, str> {
        self.inner.header(c)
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
        cancel: &vg_core::Cancel,
        f: &mut dyn FnMut(u64, &vg_core::Raw<'_>),
    ) -> vg_core::Result<()> {
        self.inner.scan_col(col, rows, cancel, f)
    }
    fn col_styles(&self) -> Vec<(Col, Col, vg_core::StyleId)> {
        vec![(1, 1, self.style)]
    }
}

#[test]
fn file_column_defaults_apply_to_empty_cells_only() {
    let mut rows = vec![vec![Value::Number(1.0), Value::Number(2.0)]; 3];
    rows[1][1] = Value::Empty;
    let src = ColDefault {
        inner: MemTable::from_rows(None, rows),
        style: 0,
    };
    let d = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    let id = d.shared.intern_xf(CellXf {
        fill: Some([1, 2, 3]),
        ..CellXf::default()
    });
    let src = ColDefault {
        inner: MemTable::from_rows(
            None,
            vec![
                vec![Value::Number(1.0), Value::Number(2.0)],
                vec![Value::Number(1.0), Value::Empty],
                vec![Value::Number(1.0), Value::Number(2.0)],
            ],
        ),
        style: id,
    };
    let d2 = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    assert_eq!(d2.shared.intern_xf(d.shared.xf(id)), id);
    assert_eq!(
        d2.cell_xf(S0, 1, 1).fill,
        Some([1, 2, 3]),
        "empty cell: the default"
    );
    assert_eq!(
        d2.cell_xf(S0, 0, 1).fill,
        None,
        "a cell with a value is not styled by it"
    );
    assert_eq!(
        d2.cell_xf(S0, 50, 1).fill,
        Some([1, 2, 3]),
        "below the data"
    );
}

#[test]
fn row_and_column_formats_stack_where_they_meet() {
    let fill = |c| StylePatch {
        fill: Some(Some(c)),
        ..StylePatch::default()
    };
    let italic = StylePatch {
        italic: Some(true),
        ..StylePatch::default()
    };
    // Bold column B, then italic row 8: B8 is both; and the other way round.
    for col_first in [true, false] {
        let mut d = doc(300_000, 3);
        let col = rng(0, 1, MAX_SHEET_ROW, 1);
        let row = rng(7, 0, 7, MAX_SHEET_COL);
        if col_first {
            d.set_style(S0, col, &bold()).unwrap();
            d.set_style(S0, row, &italic).unwrap();
        } else {
            d.set_style(S0, row, &italic).unwrap();
            d.set_style(S0, col, &bold()).unwrap();
        }
        let x = d.cell_xf(S0, 7, 1);
        assert!(x.bold && x.italic, "col first: {col_first}");
        assert!(d.cell_xf(S0, 7, 0).italic && !d.cell_xf(S0, 7, 0).bold);
        assert!(d.cell_xf(S0, 8, 1).bold && !d.cell_xf(S0, 8, 1).italic);
        // Past the data too.
        let x = d.cell_xf(S0, 7, 9);
        assert!(x.italic && !x.bold);
        // Both undo, one at a time.
        assert!(d.undo());
        let x = d.cell_xf(S0, 7, 1);
        assert_eq!(x.bold, col_first);
        assert_eq!(x.italic, !col_first);
    }
    // The same attribute: the operation made last wins.
    let mut d = doc(30, 3);
    d.set_style(S0, rng(7, 0, 7, MAX_SHEET_COL), &fill([2, 2, 2]))
        .unwrap();
    d.set_style(S0, rng(0, 1, MAX_SHEET_ROW, 1), &fill([1, 1, 1]))
        .unwrap();
    assert_eq!(d.cell_xf(S0, 7, 1).fill, Some([1, 1, 1]));
    assert_eq!(d.cell_xf(S0, 7, 2).fill, Some([2, 2, 2]));
}

#[test]
fn stacked_line_formats_keep_source_cell_formats() {
    // A 120k-row source with yellow dates in column A: bold column A, italic row 6.
    let rows = 120_000;
    let src = StyledSrc {
        inner: MemTable::synthetic(rows, 2),
        style: 0,
    };
    let probe = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    let yellow = probe.shared.intern_xf(CellXf {
        numfmt_id: 14,
        fill: Some([255, 255, 0]),
        ..CellXf::default()
    });
    let src = StyledSrc {
        inner: MemTable::synthetic(rows, 2),
        style: yellow,
    };
    let mut d = mock_from_table(Arc::new(src), Arc::new(NoopNotifier));
    assert_eq!(d.shared.intern_xf(probe.shared.xf(yellow)), yellow);
    d.set_style(S0, rng(0, 0, MAX_SHEET_ROW, 0), &bold())
        .unwrap();
    d.set_style(
        S0,
        rng(5, 0, 5, MAX_SHEET_COL),
        &StylePatch {
            italic: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let x = d.cell_xf(S0, 5, 0);
    assert!(x.bold && x.italic && x.fill == Some([255, 255, 0]) && x.numfmt_id == 14);
    let x = d.cell_xf(S0, 6, 0);
    assert!(x.bold && !x.italic && x.fill == Some([255, 255, 0]));
}

#[test]
fn whole_axis_operations_add_only_the_formats_cells_use() {
    // Twelve column fills over a style sheet of thousands of formats add a few entries, not
    // twelve copies of the sheet.
    let mut d = doc(1000, 20);
    for i in 0..3000u32 {
        d.shared.intern_xf(CellXf {
            font_size: 10 + (i % 500) as u16,
            font_color: Some([(i % 256) as u8, (i / 256) as u8, 7]),
            ..CellXf::default()
        });
    }
    let before = d.shared.style_sheet().xfs.len();
    for c in 0..12 {
        d.set_style(
            S0,
            rng(0, c, MAX_SHEET_ROW, c),
            &StylePatch {
                fill: Some(Some([c as u8 + 1, 0, 0])),
                ..StylePatch::default()
            },
        )
        .unwrap();
    }
    let _ = d.cell_xf(S0, 3, 3);
    let after = d.shared.style_sheet().xfs.len();
    assert!(after - before <= 40, "{before} -> {after}");
}

#[test]
fn paste_over_part_of_a_merged_cell_is_refused() {
    use crate::PasteMode;
    let mut d = doc(8, 4);
    d.merge(S0, rng(2, 1, 3, 2), MergeKind::Merge).unwrap();
    let clip = d.copy(S0, rng(0, 0, 0, 0)).unwrap();
    // A paste that covers the whole merge is fine; one that cuts it is refused.
    assert!(d.paste(S0, rng(2, 1, 2, 1), &clip, PasteMode::All).is_err());
    assert!(d.paste(S0, rng(3, 2, 3, 2), &clip, PasteMode::All).is_err());
    assert!(d.paste(S0, rng(5, 1, 5, 1), &clip, PasteMode::All).is_ok());
    let big = d.copy(S0, rng(0, 0, 1, 1)).unwrap();
    assert!(d.paste(S0, rng(1, 1, 1, 1), &big, PasteMode::All).is_err());
    let around = d.copy(S0, rng(0, 0, 4, 3)).unwrap();
    assert!(d
        .paste(S0, rng(1, 0, 1, 0), &around, PasteMode::All)
        .is_ok());
    let whole = d.copy(S0, rng(2, 1, 3, 2)).unwrap();
    assert!(d.paste(S0, rng(5, 0, 5, 0), &whole, PasteMode::All).is_ok());
}

#[test]
fn one_tall_merge_does_not_slow_every_lookup() {
    let n = 300_000u64;
    let mut list: Vec<CellRange> = (0..n).map(|i| rng(i * 2 + 10, 0, i * 2 + 11, 1)).collect();
    list.push(rng(0, 3, 5_000_000, 3));
    let set = MergeSet::new(list);
    let t = Instant::now();
    let mut hits = 0;
    for k in 0..10_000u64 {
        hits += set.query(k * 50 + 100..k * 50 + 140, 0..5).count();
    }
    assert!(hits > 10_000);
    assert!(t.elapsed().as_millis() < 300, "{:?}", t.elapsed());
    assert_eq!(set.at(4_000_000, 3), Some(rng(0, 3, 5_000_000, 3)));
}

#[test]
fn select_all_and_a_bold_row_make_no_per_cell_entries_in_the_save_feed() {
    use vg_core::{OutCell, SheetFeed};
    let mut d = doc(1000, 3);
    d.set_style(
        S0,
        rng(0, 0, MAX_SHEET_ROW, MAX_SHEET_COL),
        &StylePatch {
            font_size: Some(24),
            ..StylePatch::default()
        },
    )
    .unwrap();
    d.set_style(S0, rng(0, 0, 0, MAX_SHEET_COL), &bold())
        .unwrap();
    let backend = crate::testkit::MockBackend::default();
    let feed = crate::feed::SaveFeed {
        name: "s".into(),
        state: Default::default(),
        sheet: S0,
        data: d.shared.sheet(S0).unwrap().data(),
        order: crate::feed::Order::All,
        blocks: Vec::new(),
        calc: None,
        provider: None,
        styles: None,
        backend: &backend,
        with_header: false,
        values_for_tables: None,
        table_text: Default::default(),
        range_names: Default::default(),
        link_prune: None,
        ctx: vg_formula::ParseCtx {
            sheet: S0,
            sheet_names: vec!["s".into()],
        },
        numbers: None,
        header_shift: None,
    };
    // The extent is the data, not the 16,384 columns the formats cover.
    assert_eq!((feed.rows(), feed.cols()), (1000, 3));
    let mut cells = 0u64;
    feed.for_each_row(&vg_core::Cancel::new(), &mut |_, row: &[OutCell<'_>]| {
        cells += row.len() as u64;
    })
    .unwrap();
    assert_eq!(cells, 3000);
    // The sheet-wide font size is one column style per column; the header row's `s` already
    // holds both operations.
    assert_eq!(feed.row_styles().len(), 1);
    let (row, id) = feed.row_styles()[0];
    let x = d.shared.xf(id);
    assert_eq!(row, 0);
    assert!(x.bold && x.font_size == 24, "{x:?}");
}

#[test]
fn many_select_all_operations_stay_one_entry_each() {
    let mut d = doc(50, 20);
    let t = Instant::now();
    for i in 0..100u16 {
        d.set_style(
            S0,
            rng(0, 0, MAX_SHEET_ROW, MAX_SHEET_COL),
            &StylePatch {
                font_size: Some(20 + i),
                bold: Some(i % 2 == 0),
                ..StylePatch::default()
            },
        )
        .unwrap();
    }
    assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
    let l = layer(&d);
    assert!(l.cols.is_empty() && l.rows.is_empty() && l.cells.is_empty());
    assert_eq!(l.all.as_ref().map(|a| a.ops.len()), Some(100));
    // Every undo step holds the sheet-wide entry, not one per column.
    let held: usize = d
        .undo
        .iter()
        .map(|c| match c {
            Command::Style { change, .. } => change.cols.len() + change.rows.len(),
            _ => usize::MAX / 4,
        })
        .sum();
    assert_eq!(held, 0);
    let x = d.cell_xf(S0, 3, 3);
    assert_eq!(x.font_size, 119);
    assert!(!x.bold);
    assert_eq!(d.cell_xf(S0, 900, 300).font_size, 119, "empty cells too");
    for _ in 0..100 {
        assert!(d.undo());
    }
    assert!(layer(&d).all.as_ref().is_none_or(|a| a.ops.is_empty()));
    assert_eq!(d.cell_xf(S0, 3, 3), CellXf::default());
    // Sheet-wide operations stack with a row's and a column's, in order.
    d.set_style(S0, rng(0, 0, MAX_SHEET_ROW, MAX_SHEET_COL), &bold())
        .unwrap();
    d.set_style(
        S0,
        rng(4, 0, 4, MAX_SHEET_COL),
        &StylePatch {
            italic: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let x = d.cell_xf(S0, 4, 9);
    assert!(x.bold && x.italic);
}
