//! Formatting end to end over the real backends: format in a document, save as XLSX, reopen,
//! and the CSV path ignores formats.
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Border, BorderStyle, CellRange, HAlign, NoopNotifier, Notifier, SheetId, Underline, VAlign,
};
use vg_doc::{
    BorderOp, DocEvent, Document, JobResult, MergeKind, SaveFormat, SaveScope, StylePatch,
};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn save(doc: &mut Document, path: &std::path::Path, f: SaveFormat) {
    let id = doc.save(path, f, SaveScope::WholeSheet);
    let t = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                    return;
                }
            }
        }
        assert!(t.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reopen(path: &std::path::Path) -> Document {
    let d = Document::open(path, noop()).unwrap();
    let g = d.grid(S0);
    let t = Instant::now();
    while !g.shape().rows_exact {
        assert!(t.elapsed().as_secs() < 30);
        std::thread::sleep(Duration::from_millis(5));
    }
    d
}

#[test]
fn formats_and_merges_survive_an_xlsx_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..6 {
        for c in 0..4 {
            doc.set_cell(S0, r, c, &format!("{}", r * 10 + c as u64))
                .unwrap();
        }
    }
    let all = StylePatch {
        bold: Some(true),
        italic: Some(true),
        underline: Some(Underline::Single),
        strike: Some(true),
        font_size: Some(28),
        font_color: Some(Some([200, 10, 10])),
        fill: Some(Some([250, 250, 0])),
        halign: Some(HAlign::Right),
        valign: Some(VAlign::Center),
        wrap: Some(true),
        ..StylePatch::default()
    };
    doc.set_style(S0, rng(0, 0, 0, 1), &all).unwrap();
    doc.set_borders(
        S0,
        rng(2, 0, 3, 1),
        BorderOp::Outline,
        Border::new(BorderStyle::Thick, Some([0, 0, 255])),
    )
    .unwrap();
    doc.merge(S0, rng(4, 0, 5, 1), MergeKind::MergeCenter)
        .unwrap();
    // Whole column: written as a column style, read back for empty cells too.
    doc.set_style(
        S0,
        rng(0, 3, u64::MAX / 2, 3),
        &StylePatch {
            fill: Some(Some([1, 2, 3])),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let out = dir.path().join("f.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);

    let d2 = reopen(&out);
    let x = d2.cell_xf(S0, 0, 1);
    assert!(x.bold && x.italic && x.strike && x.wrap);
    assert_eq!(x.underline, Underline::Single);
    assert_eq!(x.font_size, 28);
    assert_eq!(x.font_color, Some([200, 10, 10]));
    assert_eq!(x.fill, Some([250, 250, 0]));
    assert_eq!((x.halign, x.valign), (HAlign::Right, VAlign::Center));
    let b = d2.cell_xf(S0, 2, 0).borders;
    assert_eq!(b.left, Border::new(BorderStyle::Thick, Some([0, 0, 255])));
    assert_eq!(b.top.style, BorderStyle::Thick);
    assert!(b.right.is_none());
    assert_eq!(d2.cell_xf(S0, 3, 1).borders.right.style, BorderStyle::Thick);
    assert_eq!(d2.merges(S0), vec![rng(4, 0, 5, 1)]);
    assert_eq!(d2.cell_xf(S0, 4, 0).halign, HAlign::Center);
    assert_eq!(d2.cell_xf(S0, 3, 3).fill, Some([1, 2, 3]));
    // Past the data: the column style applies to empty cells.
    assert_eq!(d2.cell_xf(S0, 40, 3).fill, Some([1, 2, 3]));
    assert_eq!(d2.cell_xf(S0, 40, 2).fill, None);
}

#[test]
fn csv_save_ignores_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "1").unwrap();
    doc.set_cell(S0, 0, 1, "2").unwrap();
    doc.set_style(
        S0,
        rng(0, 0, 0, 1),
        &StylePatch {
            bold: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    doc.merge(S0, rng(0, 0, 0, 1), MergeKind::Merge).unwrap();
    let out = dir.path().join("f.csv");
    save(
        &mut doc,
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
    );
    let s = std::fs::read_to_string(&out).unwrap();
    assert!(s.contains('1'), "{s:?}");
    assert!(!s.contains("<"), "{s:?}");
}

#[test]
fn a_formatted_empty_cell_below_the_data_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..3 {
        doc.set_cell(S0, r, 0, &format!("{r}")).unwrap();
    }
    doc.set_style(
        S0,
        rng(6, 1, 6, 1),
        &StylePatch {
            fill: Some(Some([10, 20, 30])),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let out = dir.path().join("below.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    assert_eq!(d2.cell_xf(S0, 6, 1).fill, Some([10, 20, 30]));
    assert_eq!(d2.cell_xf(S0, 5, 1).fill, None);
}

#[test]
fn formatting_the_data_extent_writes_cells_not_whole_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for c in 0..3 {
        doc.set_cell(S0, 0, c, "x").unwrap();
    }
    // A1:C1 is all the data of a one-row sheet, still just three cells.
    doc.set_style(
        S0,
        rng(0, 0, 0, 2),
        &StylePatch {
            fill: Some(Some([255, 0, 0])),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let out = dir.path().join("row.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    assert_eq!(d2.cell_xf(S0, 0, 2).fill, Some([255, 0, 0]));
    assert_eq!(
        d2.cell_xf(S0, 0, 5).fill,
        None,
        "not out to column F, let alone XFD"
    );
}

#[test]
fn a_whole_column_italic_keeps_the_formats_of_styled_cells_through_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..5 {
        doc.set_cell(S0, r, 0, "45000").unwrap();
    }
    doc.set_style(
        S0,
        rng(0, 0, 4, 0),
        &StylePatch {
            fill: Some(Some([255, 255, 0])),
            ..StylePatch::default()
        },
    )
    .unwrap();
    doc.set_numfmt(S0, rng(0, 0, 4, 0), "yyyy-mm-dd").unwrap();
    let first = dir.path().join("a.xlsx");
    save(&mut doc, &first, SaveFormat::Xlsx);
    let mut d2 = reopen(&first);
    d2.set_style(
        S0,
        rng(0, 0, vg_doc::MAX_SHEET_ROW, 0),
        &StylePatch {
            italic: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let second = dir.path().join("b.xlsx");
    save(&mut d2, &second, SaveFormat::Xlsx);
    let d3 = reopen(&second);
    let x = d3.cell_xf(S0, 2, 0);
    assert!(x.italic);
    assert_eq!(x.fill, Some([255, 255, 0]), "the fill stays");
    assert_eq!(
        d3.cell_numfmt(S0, 2, 0).as_deref(),
        Some("yyyy-mm-dd"),
        "the date format stays"
    );
    assert!(
        d3.cell_xf(S0, 100, 0).italic,
        "empty cells follow the column"
    );
}

#[test]
fn stacked_row_and_column_formats_survive_a_save() {
    use vg_doc::{MAX_SHEET_COL, MAX_SHEET_ROW};
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..2 {
        for c in 0..2 {
            doc.set_cell(S0, r, c, "1").unwrap();
        }
    }
    let p = |bold: bool, italic: bool| StylePatch {
        bold: bold.then_some(true),
        italic: italic.then_some(true),
        ..StylePatch::default()
    };
    doc.set_style(S0, rng(0, 1, MAX_SHEET_ROW, 1), &p(true, false))
        .unwrap();
    doc.set_style(S0, rng(0, 8, MAX_SHEET_ROW, 8), &p(true, false))
        .unwrap();
    doc.set_style(S0, rng(1, 0, 1, MAX_SHEET_COL), &p(false, true))
        .unwrap();
    doc.set_style(S0, rng(4, 0, 4, MAX_SHEET_COL), &p(false, true))
        .unwrap();
    let out = dir.path().join("stack.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    // A data cell where they meet, and empty cells past the data where they meet.
    for (r, c) in [(1, 1), (4, 8)] {
        let x = d2.cell_xf(S0, r, c);
        assert!(x.bold && x.italic, "({r},{c}) {x:?}");
    }
    let x = d2.cell_xf(S0, 1, 0);
    assert!(x.italic && !x.bold);
    let x = d2.cell_xf(S0, 30, 8);
    assert!(x.bold && !x.italic);
    let x = d2.cell_xf(S0, 4, 3);
    assert!(x.italic && !x.bold);
}

#[test]
fn select_all_font_size_with_a_bold_header_row_saves_small_and_fast() {
    use vg_doc::{MAX_SHEET_COL, MAX_SHEET_ROW};
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    let tsv: String = (0..1000).map(|r| format!("{r}\t{}\tx\n", r * 2)).collect();
    doc.paste_tsv(S0, (0, 0), &tsv).unwrap();
    // Select All (every column, every row) sets a font size; then the header row goes bold.
    doc.set_style(
        S0,
        rng(0, 0, MAX_SHEET_ROW, MAX_SHEET_COL),
        &StylePatch {
            font_size: Some(24),
            ..StylePatch::default()
        },
    )
    .unwrap();
    doc.set_style(
        S0,
        rng(0, 0, 0, MAX_SHEET_COL),
        &StylePatch {
            bold: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let out = dir.path().join("all.xlsx");
    let t = Instant::now();
    save(&mut doc, &out, SaveFormat::Xlsx);
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size < 200_000, "the file is {size} bytes");
    let d2 = reopen(&out);
    let h = d2.cell_xf(S0, 0, 1);
    assert!(h.bold && h.font_size == 24, "{h:?}");
    let x = d2.cell_xf(S0, 500, 1);
    assert!(!x.bold && x.font_size == 24, "{x:?}");
    // Empty cells past the data keep the sheet-wide size (and the header row's bold).
    assert_eq!(d2.cell_xf(S0, 3000, 2).font_size, 24);
    assert!(d2.cell_xf(S0, 0, 40).bold);
}

#[test]
fn xlsx_save_reports_what_the_writer_changed() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    // Text over Excel's limit is refused when typed, so the writer never has to cut it.
    assert!(doc.set_cell(S0, 0, 0, &"x".repeat(40_000)).is_err());
    doc.set_cell(S0, 0, 0, &"x".repeat(32_767)).unwrap();
    let out = dir.path().join("long.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    assert!(
        doc.take_save_warnings().is_empty(),
        "nothing was cut: text at the limit is written whole"
    );
    assert!(doc.take_save_warnings().is_empty(), "read once");
}

#[test]
fn a_row_format_does_not_pick_up_a_single_formatted_columns_format() {
    use vg_doc::{MAX_SHEET_COL, MAX_SHEET_ROW};
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    let tsv: String = (0..5).map(|r| format!("{r}\t{r}\n")).collect();
    doc.paste_tsv(S0, (0, 0), &tsv).unwrap();
    let p = |bold: bool, italic: bool| StylePatch {
        bold: bold.then_some(true),
        italic: italic.then_some(true),
        ..StylePatch::default()
    };
    doc.set_style(S0, rng(0, 0, MAX_SHEET_ROW, 0), &p(true, false))
        .unwrap();
    doc.set_style(S0, rng(199, 0, 199, MAX_SHEET_COL), &p(false, true))
        .unwrap();
    doc.set_style(S0, rng(1, 0, 1, MAX_SHEET_COL), &p(false, true))
        .unwrap();
    let out = dir.path().join("one_col.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    // Column A bold, rows 2 and 200 italic: where they meet, both; elsewhere in the row, italic.
    for (r, c) in [(199u64, 0u32), (1, 0)] {
        let x = d2.cell_xf(S0, r, c);
        assert!(x.bold && x.italic, "({r},{c}) {x:?}");
    }
    for (r, c) in [(199u64, 1u32), (199, 50), (1, 5), (1, 40)] {
        let x = d2.cell_xf(S0, r, c);
        assert!(x.italic && !x.bold, "({r},{c}) {x:?}");
    }
    let x = d2.cell_xf(S0, 300, 0);
    assert!(x.bold && !x.italic);
}

#[test]
fn rows_the_file_styled_take_later_column_and_select_all_formats() {
    use vg_doc::{MAX_SHEET_COL, MAX_SHEET_ROW};
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str| {
        let mut doc = Document::new_empty(noop());
        let tsv: String = (0..8).map(|r| format!("{r}\t{r}\n")).collect();
        doc.paste_tsv(S0, (0, 0), &tsv).unwrap();
        // Row 5 yellow, written as a row format (the file will carry `<row s customFormat>`).
        doc.set_style(
            S0,
            rng(4, 0, 4, MAX_SHEET_COL),
            &StylePatch {
                fill: Some(Some([255, 255, 0])),
                ..StylePatch::default()
            },
        )
        .unwrap();
        let p = dir.path().join(name);
        save(&mut doc, &p, SaveFormat::Xlsx);
        p
    };
    let bold = StylePatch {
        bold: Some(true),
        ..StylePatch::default()
    };
    // Select All bold over the file's yellow row.
    let first = make("a.xlsx");
    let mut d = reopen(&first);
    d.set_style(S0, rng(0, 0, MAX_SHEET_ROW, MAX_SHEET_COL), &bold)
        .unwrap();
    let out = dir.path().join("a2.xlsx");
    save(&mut d, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    for c in [4u32, 50, MAX_SHEET_COL] {
        let x = d2.cell_xf(S0, 4, c);
        assert!(
            x.bold && x.fill == Some([255, 255, 0]),
            "E5-ish col {c}: {x:?}"
        );
    }
    // Bold column K over the file's yellow row: K5 keeps the fill and gains bold.
    let second = make("b.xlsx");
    let mut d = reopen(&second);
    d.set_style(S0, rng(0, 10, MAX_SHEET_ROW, 10), &bold)
        .unwrap();
    let out = dir.path().join("b2.xlsx");
    save(&mut d, &out, SaveFormat::Xlsx);
    let d2 = reopen(&out);
    let x = d2.cell_xf(S0, 4, 10);
    assert!(x.bold && x.fill == Some([255, 255, 0]), "K5: {x:?}");
    let x = d2.cell_xf(S0, 4, 11);
    assert!(!x.bold && x.fill == Some([255, 255, 0]), "L5: {x:?}");
    assert!(d2.cell_xf(S0, 9, 10).bold);
}

#[test]
fn column_widths_of_the_file_survive_an_edit_and_save() {
    use vg_core::{Cancel, CoreError, OutCell, Raw, Row, SheetFeed, WorkbookSource};
    struct W;
    impl SheetFeed for W {
        fn name(&self) -> &str {
            "S"
        }
        fn cols(&self) -> u32 {
            3
        }
        fn rows(&self) -> u64 {
            2
        }
        fn col_width(&self, c: u32) -> Option<f32> {
            (c == 1).then_some(13.0)
        }
        fn for_each_row(
            &self,
            _: &Cancel,
            f: &mut dyn FnMut(Row, &[OutCell<'_>]),
        ) -> Result<(), CoreError> {
            for r in 0..2 {
                let cells: Vec<OutCell<'_>> = (0..3)
                    .map(|c| OutCell::new(Raw::Number((r * 3 + c) as f64), None, 0))
                    .collect();
                f(r, &cells);
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("w.xlsx");
    let st = vg_core::StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&W];
    let book = vg_xlsx::WriteBook {
        sheets: &feeds,
        styles: &st,
        names: &[],
        tables: &[],
        keep: None,
    };
    vg_xlsx::write_workbook(
        &first,
        &book,
        &vg_xlsx::WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let widths = |p: &std::path::Path| {
        let b = vg_xlsx::open_workbook_bytes(
            std::fs::read(p).unwrap(),
            &vg_xlsx::ReadOptions::default(),
            &Cancel::new(),
            noop(),
        )
        .unwrap();
        b.wait_all().unwrap();
        b.sheet(0).col_widths()
    };
    assert_eq!(widths(&first), vec![(1, 1, 13.0)]);
    let mut doc = reopen(&first);
    doc.set_cell(S0, 0, 0, "edited").unwrap();
    let out = dir.path().join("w2.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    assert_eq!(
        widths(&out),
        vec![(1, 1, 13.0)],
        "the width survives an edit"
    );
    // ... and follows its column when columns are inserted before it.
    doc.insert_cols(S0, 0, 1).unwrap();
    let out2 = dir.path().join("w3.xlsx");
    save(&mut doc, &out2, SaveFormat::Xlsx);
    assert_eq!(widths(&out2), vec![(2, 2, 13.0)]);
}

/// A one-sheet feed with data in A:C, widths and column formats the test chooses.
struct Wide {
    widths: Vec<(u32, f32)>,
    col_styles: Vec<(u32, u32, u32)>,
}

impl vg_core::SheetFeed for Wide {
    fn name(&self) -> &str {
        "S"
    }
    fn cols(&self) -> u32 {
        3
    }
    fn rows(&self) -> u64 {
        2
    }
    fn col_width(&self, c: u32) -> Option<f32> {
        self.widths.iter().find(|w| w.0 == c).map(|w| w.1)
    }
    fn col_widths(&self) -> Vec<(u32, u32, f32)> {
        self.widths.iter().map(|w| (w.0, w.0, w.1)).collect()
    }
    fn col_styles(&self) -> Vec<(u32, u32, u32)> {
        self.col_styles.clone()
    }
    fn for_each_row(
        &self,
        _: &vg_core::Cancel,
        f: &mut dyn FnMut(u64, &[vg_core::OutCell<'_>]),
    ) -> Result<(), vg_core::CoreError> {
        for r in 0..2u64 {
            let cells: Vec<vg_core::OutCell<'_>> = (0..3)
                .map(|c| vg_core::OutCell::new(vg_core::Raw::Number((r * 3 + c) as f64), None, 0))
                .collect();
            f(r, &cells);
        }
        Ok(())
    }
}

fn write_wide(path: &std::path::Path, feed: &Wide, styles: &vg_core::StyleSheet) {
    let feeds: [&dyn vg_core::SheetFeed; 1] = [feed];
    let book = vg_xlsx::WriteBook {
        sheets: &feeds,
        styles,
        names: &[],
        tables: &[],
        keep: None,
    };
    vg_xlsx::write_workbook(
        path,
        &book,
        &vg_xlsx::WriteOptions::default(),
        &vg_core::Cancel::new(),
        &|_| {},
    )
    .unwrap();
}

fn widths_of(p: &std::path::Path) -> Vec<(u32, u32, f32)> {
    use vg_core::WorkbookSource;
    let b = vg_xlsx::open_workbook_bytes(
        std::fs::read(p).unwrap(),
        &vg_xlsx::ReadOptions::default(),
        &vg_core::Cancel::new(),
        noop(),
    )
    .unwrap();
    b.wait_all().unwrap();
    b.sheet(0).col_widths()
}

#[test]
fn widths_of_columns_past_the_data_survive_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("f.xlsx");
    let feed = Wide {
        widths: vec![(1, 13.0), (5, 13.0)],
        col_styles: vec![],
    };
    write_wide(&first, &feed, &vg_core::StyleSheet::default());
    assert_eq!(widths_of(&first), vec![(1, 1, 13.0), (5, 5, 13.0)]);
    let mut doc = reopen(&first);
    doc.set_cell(S0, 0, 0, "edited").unwrap();
    let out = dir.path().join("f2.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    assert_eq!(widths_of(&out), vec![(1, 1, 13.0), (5, 5, 13.0)]);
}

#[test]
fn column_formats_and_widths_follow_their_column_through_an_insert() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("g.xlsx");
    let st = vg_core::StyleSheet {
        xfs: vec![
            vg_core::CellXf::default(),
            vg_core::CellXf {
                font_color: Some([0, 0, 255]),
                ..vg_core::CellXf::default()
            },
        ],
        ..vg_core::StyleSheet::default()
    };
    // Column F: blue font and width 13.
    let feed = Wide {
        widths: vec![(5, 13.0)],
        col_styles: vec![(5, 5, 1)],
    };
    write_wide(&first, &feed, &st);
    let mut doc = reopen(&first);
    assert_eq!(doc.cell_xf(S0, 40, 5).font_color, Some([0, 0, 255]));
    doc.insert_cols(S0, 2, 2).unwrap();
    let out = dir.path().join("g2.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);
    assert_eq!(widths_of(&out), vec![(7, 7, 13.0)], "F is now H");
    let d2 = reopen(&out);
    assert_eq!(d2.cell_xf(S0, 40, 7).font_color, Some([0, 0, 255]));
    assert_eq!(d2.cell_xf(S0, 40, 5).font_color, None, "the old F is plain");
}
