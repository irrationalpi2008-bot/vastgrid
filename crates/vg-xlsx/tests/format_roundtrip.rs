//! Cell formatting end to end: every `CellXf` attribute, merged ranges, whole-column and
//! whole-row styles go through the writer and back through the reader unchanged.
mod common;

use common::*;
use std::sync::Arc;
use vg_core::{
    Border, BorderStyle, Borders, Cancel, CellRange, CellXf, Col, HAlign, OutCell, Raw, Result,
    Row, SheetFeed, StyleId, StyleSheet, Underline, VAlign, WorkbookSource,
};
use vg_xlsx::{write_workbook, write_workbook_report, WriteBook, WriteOptions, XlsxBook};

/// A feed with `rows x cols` numeric cells, per-cell styles and the layout hooks under test.
#[derive(Default)]
struct FmtFeed {
    name: String,
    rows: u64,
    cols: Col,
    header: bool,
    /// Style of the cell `(row, col)`; every other cell has style 0.
    styles: Vec<(Row, Col, StyleId)>,
    widths: Vec<Option<f32>>,
    merges: Vec<CellRange>,
    col_styles: Vec<(Col, Col, StyleId)>,
    row_styles: Vec<(Row, StyleId)>,
}

impl FmtFeed {
    fn new(name: &str, rows: u64, cols: Col) -> FmtFeed {
        FmtFeed {
            name: name.into(),
            rows,
            cols,
            ..Default::default()
        }
    }
}

impl SheetFeed for FmtFeed {
    fn name(&self) -> &str {
        &self.name
    }
    fn cols(&self) -> Col {
        self.cols
    }
    fn rows(&self) -> u64 {
        self.rows
    }
    fn header(&self) -> Option<Vec<String>> {
        self.header
            .then(|| (0..self.cols).map(|c| format!("H{c}")).collect())
    }
    fn col_width(&self, col: Col) -> Option<f32> {
        self.widths.get(col as usize).copied().flatten()
    }
    fn merges(&self) -> Vec<CellRange> {
        self.merges.clone()
    }
    fn col_styles(&self) -> Vec<(Col, Col, StyleId)> {
        self.col_styles.clone()
    }
    fn row_styles(&self) -> Vec<(Row, StyleId)> {
        self.row_styles.clone()
    }
    fn for_each_row(&self, _: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        for r in 0..self.rows {
            let cells: Vec<OutCell<'_>> = (0..self.cols)
                .map(|c| OutCell {
                    value: Raw::Number((r * 100 + c as u64) as f64),
                    formula: None,
                    style: self
                        .styles
                        .iter()
                        .find(|(sr, sc, _)| (*sr, *sc) == (r, c))
                        .map_or(0, |x| x.2),
                    array: None,
                })
                .collect();
            f(r, &cells);
        }
        Ok(())
    }
}

fn write(feeds: &[&dyn SheetFeed], st: &StyleSheet) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("fmt.xlsx");
    let book = WriteBook {
        sheets: feeds,
        styles: st,
        names: &[],
        tables: &[],
        keep: None,
    };
    write_workbook(&p, &book, &WriteOptions::default(), &Cancel::new(), &|_| {}).unwrap();
    (dir, p)
}

fn read(p: &std::path::Path) -> XlsxBook {
    open_all(std::fs::read(p).unwrap())
}

fn xf_at(b: &XlsxBook, sheet: usize, r: Row, c: Col) -> CellXf {
    let t = b.sheet(sheet);
    b.styles().xf(t.style(r, c))
}

fn rgb(c: [u8; 3]) -> Option<[u8; 3]> {
    Some(c)
}

fn edge(style: BorderStyle, color: Option<[u8; 3]>) -> Border {
    Border::new(style, color)
}

/// One style sheet holding `xfs` (xf 0 = default); xf `i + 1` is `xfs[i]`.
fn sheet_of(xfs: &[CellXf]) -> StyleSheet {
    let mut v = vec![CellXf::default()];
    v.extend_from_slice(xfs);
    StyleSheet {
        custom_numfmts: Vec::new(),
        xfs: v,
        default_font: None,
        ..Default::default()
    }
}

/// Writes one cell per xf in column 0 and checks every one reads back equal.
fn assert_roundtrip(xfs: &[CellXf]) {
    let st = sheet_of(xfs);
    let mut f = FmtFeed::new("S", xfs.len() as u64, 1);
    f.styles = (0..xfs.len())
        .map(|i| (i as Row, 0, i as StyleId + 1))
        .collect();
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let b = read(&p);
    for (i, want) in xfs.iter().enumerate() {
        assert_eq!(&xf_at(&b, 0, i as Row, 0), want, "xf #{i}: {want:?}");
    }
    assert!(b.dropped_on_save().is_empty(), "{:?}", b.dropped_on_save());
}

#[test]
fn each_font_attribute_roundtrips_alone() {
    let d = CellXf::default;
    assert_roundtrip(&[
        CellXf { bold: true, ..d() },
        CellXf {
            italic: true,
            ..d()
        },
        CellXf {
            underline: Underline::Single,
            ..d()
        },
        CellXf {
            underline: Underline::Double,
            ..d()
        },
        CellXf {
            strike: true,
            ..d()
        },
        CellXf {
            font_size: 24,
            ..d()
        },
        CellXf {
            font_size: 21,
            ..d()
        },
        CellXf {
            font_size: 8,
            ..d()
        },
        CellXf {
            font_name: Some(Arc::from("Arial")),
            ..d()
        },
        CellXf {
            font_name: Some(Arc::from("Times New Roman & <Co>")),
            ..d()
        },
        CellXf {
            font_color: rgb([1, 2, 3]),
            ..d()
        },
        CellXf {
            fill: rgb([250, 128, 0]),
            ..d()
        },
    ]);
}

#[test]
fn each_alignment_attribute_roundtrips_alone() {
    let d = CellXf::default;
    assert_roundtrip(&[
        CellXf {
            halign: HAlign::Left,
            ..d()
        },
        CellXf {
            halign: HAlign::Center,
            ..d()
        },
        CellXf {
            halign: HAlign::Right,
            ..d()
        },
        CellXf {
            valign: VAlign::Top,
            ..d()
        },
        CellXf {
            valign: VAlign::Center,
            ..d()
        },
        CellXf { wrap: true, ..d() },
        CellXf { indent: 3, ..d() },
        CellXf {
            halign: HAlign::Left,
            indent: 255,
            ..d()
        },
        CellXf {
            numfmt_id: 14,
            ..d()
        },
        CellXf {
            numfmt_id: 10,
            ..d()
        },
    ]);
}

#[test]
fn each_border_edge_and_style_roundtrips_with_and_without_colour() {
    let styles = [
        BorderStyle::Thin,
        BorderStyle::Medium,
        BorderStyle::Thick,
        BorderStyle::Dashed,
        BorderStyle::Dotted,
        BorderStyle::Double,
        BorderStyle::Hair,
    ];
    let mut xfs = Vec::new();
    for (k, &s) in styles.iter().enumerate() {
        for color in [None, Some([200 - k as u8 * 20, 10, k as u8])] {
            for side in 0..4 {
                let mut b = Borders::default();
                let e = edge(s, color);
                match side {
                    0 => b.left = e,
                    1 => b.right = e,
                    2 => b.top = e,
                    _ => b.bottom = e,
                }
                xfs.push(CellXf {
                    borders: b,
                    ..Default::default()
                });
            }
        }
    }
    // Mixed: every edge different.
    xfs.push(CellXf {
        borders: Borders {
            left: edge(BorderStyle::Thin, rgb([255, 0, 0])),
            right: edge(BorderStyle::Thick, None),
            top: edge(BorderStyle::Dotted, rgb([0, 255, 0])),
            bottom: edge(BorderStyle::Double, rgb([0, 0, 255])),
        },
        ..Default::default()
    });
    assert_roundtrip(&xfs);
}

#[test]
fn combined_attributes_roundtrip() {
    let all = CellXf {
        numfmt_id: 14,
        bold: true,
        italic: true,
        halign: HAlign::Right,
        wrap: true,
        font_color: rgb([10, 20, 30]),
        fill: rgb([200, 210, 220]),
        underline: Underline::Double,
        strike: true,
        font_size: 36,
        font_name: Some(Arc::from("Courier New")),
        borders: Borders {
            left: edge(BorderStyle::Hair, rgb([1, 1, 1])),
            right: edge(BorderStyle::Medium, None),
            top: edge(BorderStyle::Dashed, rgb([2, 2, 2])),
            bottom: edge(BorderStyle::Thick, rgb([3, 3, 3])),
        },
        valign: VAlign::Center,
        indent: 2,
        kept: None,
    };
    let other = CellXf {
        bold: true,
        underline: Underline::Single,
        font_size: 28,
        ..all.clone()
    };
    assert_roundtrip(&[all.clone(), other, CellXf::default()]);
}

#[test]
fn custom_number_formats_survive_with_other_attributes() {
    let st = StyleSheet {
        custom_numfmts: vec![(170, "0.00\" kg\"".into()), (171, "yyyy-mm-dd".into())],
        xfs: vec![
            CellXf::default(),
            CellXf {
                numfmt_id: 170,
                bold: true,
                borders: Borders {
                    top: edge(BorderStyle::Thin, None),
                    ..Default::default()
                },
                ..Default::default()
            },
            CellXf {
                numfmt_id: 171,
                underline: Underline::Single,
                ..Default::default()
            },
        ],
        default_font: None,
        ..Default::default()
    };
    let mut f = FmtFeed::new("S", 2, 1);
    f.styles = vec![(0, 0, 1), (1, 0, 2)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let b = read(&p);
    let rs = b.styles();
    let a = xf_at(&b, 0, 0, 0);
    assert_eq!(rs.custom_code(a.numfmt_id), Some("0.00\" kg\""));
    assert!(a.bold && a.borders.top.style == BorderStyle::Thin);
    let c = xf_at(&b, 0, 1, 0);
    assert_eq!(rs.custom_code(c.numfmt_id), Some("yyyy-mm-dd"));
    assert_eq!(c.underline, Underline::Single);
}

fn cr(r0: Row, c0: Col, r1: Row, c1: Col) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

#[test]
fn merged_ranges_roundtrip() {
    let mut f = FmtFeed::new("M", 12, 6);
    f.merges = vec![
        cr(0, 0, 0, 1),  // across
        cr(2, 1, 5, 1),  // down several rows
        cr(7, 2, 10, 5), // block
    ];
    f.merges.push(cr(3, 3, 3, 3)); // single cell: dropped
    f.merges.push(cr(4, 0, 6, 2)); // overlaps (2,1)-(5,1): dropped
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let st = sheet_of(&[]);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.xlsx");
    let rep = write_workbook_report(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &[],
            tables: &[],
            keep: None,
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    assert!(
        rep.warnings.iter().any(|w| w.contains("merged")),
        "{:?}",
        rep.warnings
    );
    let b = read(&p);
    assert_eq!(
        b.sheet(0).merges(),
        vec![cr(0, 0, 0, 1), cr(2, 1, 5, 1), cr(7, 2, 10, 5)]
    );
    assert!(b.dropped_on_save().is_empty(), "{:?}", b.dropped_on_save());
    // The raw XML places mergeCells straight after sheetData, before pageMargins.
    let xml = part(&std::fs::read(&p).unwrap(), "xl/worksheets/sheet1.xml");
    let (sd, mc, pm) = (
        xml.find("</sheetData>").unwrap(),
        xml.find("<mergeCells count=\"3\">").unwrap(),
        xml.find("<pageMargins").unwrap(),
    );
    assert!(sd < mc && mc < pm, "{xml}");
    assert!(xml.contains("<mergeCell ref=\"B3:B6\"/>"), "{xml}");
}

#[test]
fn no_merges_means_no_merge_element() {
    let f = FmtFeed::new("M", 3, 3);
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &sheet_of(&[]));
    assert!(read(&p).sheet(0).merges().is_empty());
    let xml = part(&std::fs::read(&p).unwrap(), "xl/worksheets/sheet1.xml");
    assert!(
        !xml.contains("mergeCells") && !xml.contains("<cols>"),
        "{xml}"
    );
}

#[test]
fn merges_follow_the_header_row_offset() {
    let mut f = FmtFeed::new("H", 4, 3);
    f.header = true;
    f.merges = vec![cr(0, 0, 1, 0)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &sheet_of(&[]));
    // Feed row 0 is sheet row 2 (row 1 is the header).
    assert_eq!(read(&p).sheet(0).merges(), vec![cr(1, 0, 2, 0)]);
}

fn bold() -> CellXf {
    CellXf {
        bold: true,
        ..Default::default()
    }
}
fn red_fill() -> CellXf {
    CellXf {
        fill: rgb([255, 0, 0]),
        ..Default::default()
    }
}

fn resolved_cols(b: &XlsxBook, sheet: usize) -> Vec<(Col, Col, CellXf)> {
    let rs = b.styles();
    b.sheet(sheet)
        .col_styles()
        .into_iter()
        .map(|(a, z, s)| (a, z, rs.xf(s)))
        .collect()
}

#[test]
fn column_styles_roundtrip_with_widths_and_split_runs() {
    let st = sheet_of(&[bold(), red_fill()]);
    let mut f = FmtFeed::new("C", 3, 12);
    // Bold over A:C with a custom width inside the run, red over D:F, a gap, bold on I.
    f.col_styles = vec![(0, 2, 1), (3, 5, 2), (8, 8, 1)];
    f.widths = vec![None, Some(12.5), None, None, Some(20.0), None, Some(7.0)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let b = read(&p);
    assert_eq!(
        resolved_cols(&b, 0),
        vec![(0, 2, bold()), (3, 5, red_fill()), (8, 8, bold())]
    );
    let xml = part(&std::fs::read(&p).unwrap(), "xl/worksheets/sheet1.xml");
    // The width of B stays on its own column element next to the style.
    assert!(
        xml.contains("<col min=\"2\" max=\"2\" width=\"12.5\" style=\"1\" customWidth=\"1\"/>"),
        "{xml}"
    );
    // G has a width but no style; H has neither.
    assert!(
        xml.contains("<col min=\"7\" max=\"7\" width=\"7\" customWidth=\"1\"/>"),
        "{xml}"
    );
    assert!(!xml.contains("min=\"8\""), "{xml}");
    // Cells keep their own style (none here) next to the column default.
    assert_eq!(xf_at(&b, 0, 0, 0), CellXf::default());
}

#[test]
fn column_styles_overlap_and_range_are_sanitised() {
    let st = sheet_of(&[bold(), red_fill()]);
    let mut f = FmtFeed::new("C", 2, 3);
    // Overlapping runs (the first wins), a style-0 run, an inverted run and one to XFD.
    f.col_styles = vec![
        (0, 3, 1),
        (2, 5, 2),
        (7, 7, 0),
        (9, 8, 1),
        (16_000, 16_383, 2),
    ];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    assert_eq!(
        resolved_cols(&read(&p), 0),
        vec![
            (0, 3, bold()),
            (4, 5, red_fill()),
            (16_000, 16_383, red_fill())
        ]
    );
}

#[test]
fn row_styles_roundtrip_including_rows_without_cells() {
    let st = sheet_of(&[bold(), red_fill()]);
    let mut f = FmtFeed::new("R", 5, 2);
    // Rows 1 and 3 have cells; row 20 is far past the data and has none.
    f.row_styles = vec![(1, 1), (3, 2), (20, 1)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let b = read(&p);
    let rs = b.styles();
    let got: Vec<(Row, CellXf)> = b
        .sheet(0)
        .row_styles()
        .into_iter()
        .map(|(r, s)| (r, rs.xf(s)))
        .collect();
    assert_eq!(got, vec![(1, bold()), (3, red_fill()), (20, bold())]);
    let xml = part(&std::fs::read(&p).unwrap(), "xl/worksheets/sheet1.xml");
    assert!(
        xml.contains("<row r=\"21\" s=\"1\" customFormat=\"1\"/>"),
        "{xml}"
    );
    assert!(
        xml.contains("<row r=\"2\" s=\"1\" customFormat=\"1\">"),
        "{xml}"
    );
    // The cells are still there.
    assert_eq!(cell(&*b.sheet(0), 1, 1), n(101.0));
}

#[test]
fn row_style_on_a_cell_free_row_between_data_rows() {
    // Rows with no cells at all (zero columns) but a row style: the row must still be written.
    let st = sheet_of(&[bold()]);
    let mut f = FmtFeed::new("R", 3, 0);
    f.row_styles = vec![(0, 1), (2, 1)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let rows: Vec<Row> = read(&p).sheet(0).row_styles().iter().map(|r| r.0).collect();
    assert_eq!(rows, vec![0, 2]);
}

#[test]
fn multi_sheet_workbook_keeps_each_sheets_layout() {
    let st = sheet_of(&[bold(), red_fill()]);
    let mut a = FmtFeed::new("A", 4, 4);
    a.merges = vec![cr(0, 0, 1, 1)];
    a.col_styles = vec![(0, 0, 1)];
    a.styles = vec![(3, 3, 2)];
    let mut b = FmtFeed::new("B", 6, 3);
    b.merges = vec![cr(1, 0, 4, 0), cr(5, 1, 5, 2)];
    b.row_styles = vec![(2, 2)];
    let c = FmtFeed::new("C", 2, 2);
    let feeds: [&dyn SheetFeed; 3] = [&a, &b, &c];
    let (_d, p) = write(&feeds, &st);
    let bk = read(&p);
    assert_eq!(bk.sheet(0).merges(), vec![cr(0, 0, 1, 1)]);
    assert_eq!(resolved_cols(&bk, 0), vec![(0, 0, bold())]);
    assert_eq!(xf_at(&bk, 0, 3, 3), red_fill());
    assert_eq!(bk.sheet(1).merges(), vec![cr(1, 0, 4, 0), cr(5, 1, 5, 2)]);
    let rs = bk.styles();
    let rows: Vec<_> = bk
        .sheet(1)
        .row_styles()
        .into_iter()
        .map(|(r, s)| (r, rs.xf(s)))
        .collect();
    assert_eq!(rows, vec![(2, red_fill())]);
    assert!(bk.sheet(2).merges().is_empty());
    assert!(bk.sheet(2).col_styles().is_empty() && bk.sheet(2).row_styles().is_empty());
}

#[test]
fn styles_xml_is_schema_ordered() {
    let xf = CellXf {
        bold: true,
        italic: true,
        strike: true,
        underline: Underline::Double,
        font_size: 25,
        font_color: rgb([1, 2, 3]),
        font_name: Some(Arc::from("Arial")),
        borders: Borders {
            left: edge(BorderStyle::Thin, rgb([4, 5, 6])),
            bottom: edge(BorderStyle::Hair, None),
            ..Default::default()
        },
        valign: VAlign::Top,
        halign: HAlign::Center,
        wrap: true,
        indent: 1,
        ..Default::default()
    };
    let st = sheet_of(&[xf]);
    let mut f = FmtFeed::new("S", 1, 1);
    f.styles = vec![(0, 0, 1)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let xml = part(&std::fs::read(&p).unwrap(), "xl/styles.xml");
    assert!(
        xml.contains(
            "<font><b/><i/><strike/><u val=\"double\"/><sz val=\"12.5\"/><color rgb=\"FF010203\"/><name val=\"Arial\"/><family val=\"2\"/></font>"
        ),
        "{xml}"
    );
    assert!(
        xml.contains(
            "<border><left style=\"thin\"><color rgb=\"FF040506\"/></left><right/><top/><bottom style=\"hair\"><color auto=\"1\"/></bottom><diagonal/></border>"
        ),
        "{xml}"
    );
    assert!(xml.contains("<borders count=\"2\">"), "{xml}");
    assert!(xml.contains(" applyBorder=\"1\""), "{xml}");
    assert!(
        xml.contains(
            "<alignment horizontal=\"center\" vertical=\"top\" wrapText=\"1\" indent=\"1\"/>"
        ),
        "{xml}"
    );
}

#[test]
fn identical_formats_share_one_entry() {
    let a = CellXf {
        bold: true,
        borders: Borders {
            top: edge(BorderStyle::Thin, None),
            ..Default::default()
        },
        ..Default::default()
    };
    let b = CellXf {
        fill: rgb([9, 9, 9]),
        ..a.clone()
    };
    let st = sheet_of(&[a.clone(), a, b]);
    let mut f = FmtFeed::new("S", 3, 1);
    f.styles = vec![(0, 0, 1), (1, 0, 2), (2, 0, 3)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let xml = part(&std::fs::read(&p).unwrap(), "xl/styles.xml");
    assert!(xml.contains("<borders count=\"2\">"), "{xml}");
    assert!(xml.contains("<fonts count=\"2\">"), "{xml}");
    assert!(xml.contains("<cellXfs count=\"4\">"), "{xml}");
}

// ---- Hand-written files -------------------------------------------------------------------

const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<fonts>
<font><sz val="10"/><name val="Verdana"/></font>
<font><b val="0"/><u/><strike/><sz val="10"/><name val="Verdana"/></font>
<font><u val="singleAccounting"/><sz val="13.5"/><name val="Georgia"/><color rgb="80ABCDEF"/></font>
<font><u val="none"/><b/><sz val="10"/><name val="verdana"/><vertAlign val="superscript"/></font>
</fonts>
<fills><fill><patternFill patternType="none"/></fill></fills>
<borders>
<border><left/><right/><top/><bottom/><diagonal/></border>
<border><left style="mediumDashed"><color rgb="FF112233"/></left><right style="slantDashDot"/><top style="dashDot"><color theme="1"/></top><bottom style="dotted"><color indexed="10"/></bottom></border>
<border><diagonal style="thin"><color rgb="FF000000"/></diagonal></border>
</borders>
<cellStyleXfs count="1"><xf numFmtId="0"/></cellStyleXfs>
<cellXfs>
<xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
<xf numFmtId="0" fontId="1" fillId="0" borderId="1"><alignment vertical="justify" indent="2"/></xf>
<xf numFmtId="0" fontId="2" fillId="0" borderId="0"><alignment vertical="center" horizontal="right"/></xf>
<xf numFmtId="0" fontId="3" fillId="0" borderId="2"><alignment vertical="distributed"/></xf>
</cellXfs>
</styleSheet>"#;

fn hand_book(after_sheet_data: &str, rows: &str) -> XlsxBook {
    let xml = sheet_xml(rows, after_sheet_data);
    open_all(Book::new().sheet("S", xml).styles(STYLES).build())
}

#[test]
fn styles_xml_maps_fonts_borders_and_alignment() {
    let b = hand_book(
        "",
        r#"<row r="1"><c r="A1" s="1"><v>1</v></c><c r="B1" s="2"><v>2</v></c><c r="C1" s="3"><v>3</v></c><c r="D1" s="0"><v>4</v></c></row>"#,
    );
    // Font 0 (Verdana 10) is the default font: no explicit size or name.
    assert_eq!(xf_at(&b, 0, 0, 3), CellXf::default());
    let x1 = xf_at(&b, 0, 0, 0);
    assert!(!x1.bold, "<b val=\"0\"/>");
    assert!(x1.strike);
    assert_eq!(x1.underline, Underline::Single);
    assert_eq!((x1.font_size, x1.font_name.clone()), (0, None));
    assert_eq!(x1.valign, VAlign::Top);
    assert_eq!(x1.indent, 2);
    assert_eq!(
        x1.borders,
        Borders {
            left: edge(BorderStyle::Dashed, rgb([0x11, 0x22, 0x33])),
            right: edge(BorderStyle::Dashed, None),
            top: edge(BorderStyle::Dashed, None),
            bottom: edge(BorderStyle::Dotted, rgb([255, 0, 0])),
        }
    );
    let x2 = xf_at(&b, 0, 0, 1);
    assert_eq!(x2.underline, Underline::Single);
    assert_eq!(x2.font_size, 27);
    assert_eq!(x2.font_name.as_deref(), Some("Georgia"));
    assert_eq!(x2.font_color, rgb([0xAB, 0xCD, 0xEF]), "alpha ignored");
    assert_eq!((x2.valign, x2.halign), (VAlign::Center, HAlign::Right));
    let x3 = xf_at(&b, 0, 0, 2);
    assert_eq!(x3.underline, Underline::None);
    assert!(x3.bold);
    assert_eq!(x3.valign, VAlign::Top);
    // Same name in another case is a different name; same size as the default is 0.
    assert_eq!(x3.font_name.as_deref(), Some("verdana"));
    assert_eq!(x3.font_size, 0);
    // What they are not shown as goes with them.
    let k = x3.kept.clone().unwrap();
    assert_eq!(k.font_effects.vert_align, Some("superscript"));
    assert_eq!(k.diagonal.as_ref().unwrap().style, "thin");
    let styles = x1.kept.unwrap().edges.clone().map(|e| e.map(|e| e.style));
    let named = [Some("mediumDashed"), Some("slantDashDot"), Some("dashDot")];
    assert_eq!(styles[..3], named);
    let d = b.dropped_on_save();
    assert!(!d
        .iter()
        .any(|f| f.contains("merged") || f.contains("cell borders")));
}

#[test]
fn malformed_merge_ranges_are_dropped_without_panicking() {
    let merges = r#"<mergeCells count="12">
<mergeCell ref="A1:B2"/>
<mergeCell ref="not a range"/>
<mergeCell ref=""/>
<mergeCell/>
<mergeCell ref="C3"/>
<mergeCell ref="B2:C3"/>
<mergeCell ref="A1:A1"/>
<mergeCell ref="XFE1:XFF2"/>
<mergeCell ref="A1048577:B1048578"/>
<mergeCell ref="E5:D4"/>
<mergeCell ref="$G$1:$H$1"/>
<mergeCell ref="A:A"/>
<mergeCell ref="éé1:B2"/>
</mergeCells>"#;
    let b = hand_book(merges, r#"<row r="1"><c r="A1"><v>1</v></c></row>"#);
    let t = b.sheet(0);
    // Valid: A1:B2, E5:D4 (normalised to D4:E5) and G1:H1 (absolute refs); B2:C3 overlaps A1:B2.
    let mut got = t.merges();
    got.sort_by_key(|m| (m.r0, m.c0));
    assert_eq!(got, vec![cr(0, 0, 1, 1), cr(0, 6, 0, 7), cr(3, 3, 4, 4)]);
    assert!(b.warnings().iter().any(|w| w.contains("merged")));
}

#[test]
fn merge_cells_in_x14_extensions_are_ignored_and_empty_sheet_is_fine() {
    let b = hand_book(
        r#"<extLst><ext><mergeCell ref="A1:B2"/></ext></extLst>"#,
        "",
    );
    assert!(b.sheet(0).merges().is_empty());
}

#[test]
fn cols_and_row_styles_from_a_hand_written_sheet() {
    let xml = format!(
        r#"<?xml version="1.0"?><worksheet xmlns="{NS}"><cols>
<col min="1" max="2" width="10" style="1" customWidth="1"/>
<col min="3" max="3" width="10" style="0"/>
<col min="4" max="20000" style="2"/>
<col min="0" max="1" style="1"/>
<col min="x" max="1" style="1"/>
<col min="5" max="4" style="1"/>
</cols><sheetData>
<row r="1" s="1" customFormat="1"><c r="A1"><v>1</v></c></row>
<row r="2" s="2"><c r="A2"><v>1</v></c></row>
<row r="3" s="0" customFormat="1"/>
<row r="4" s="3" customFormat="true"/>
<row r="5" s="99" customFormat="1"/>
</sheetData></worksheet>"#
    );
    let b = open_all(Book::new().sheet("S", xml).styles(STYLES).build());
    let rs = b.styles();
    let t = b.sheet(0);
    let cols: Vec<_> = t
        .col_styles()
        .into_iter()
        .map(|(a, z, s)| (a, z, rs.xf(s)))
        .collect();
    assert_eq!(cols.len(), 2, "{cols:?}");
    assert_eq!((cols[0].0, cols[0].1), (0, 1));
    assert_eq!((cols[1].0, cols[1].1), (3, 16_383), "clipped to XFD");
    assert_eq!(cols[0].2.underline, Underline::Single);
    // Only rows with customFormat and a non-default style (that exists) count.
    let rows: Vec<Row> = t.row_styles().into_iter().map(|r| r.0).collect();
    assert_eq!(rows, vec![0, 3]);
}

#[test]
fn reading_a_file_without_styles_xml_still_gives_layout() {
    let xml = sheet_xml(
        r#"<row r="1" s="1" customFormat="1"><c r="A1"><v>1</v></c></row>"#,
        r#"<mergeCells count="1"><mergeCell ref="A1:C1"/></mergeCells>"#,
    );
    let b = open_all(Book::new().sheet("S", xml).build());
    assert_eq!(b.sheet(0).merges(), vec![cr(0, 0, 0, 2)]);
    // No styles part: style 1 maps to the default, so no row style is recorded.
    assert!(b.sheet(0).row_styles().is_empty());
}

#[test]
fn reader_to_writer_roundtrip_through_table_feed() {
    // Read a hand-written file, write it back with TableFeed, read again.
    let merges = r#"<mergeCells count="1"><mergeCell ref="A1:B2"/></mergeCells>"#;
    let b = hand_book(
        merges,
        r#"<row r="1" s="1" customFormat="1"><c r="A1" s="2"><v>1</v></c></row><row r="2"><c r="A2" s="1"><v>2</v></c></row>"#,
    );
    let t = b.sheet_table(0);
    let feed = vg_xlsx::TableFeed::new(&*t, "S");
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    let st = (*b.styles()).clone();
    let (_d, p) = write(&feeds, &st);
    let b2 = read(&p);
    assert_eq!(b2.sheet(0).merges(), vec![cr(0, 0, 1, 1)]);
    assert_eq!(xf_at(&b2, 0, 0, 0), xf_at(&b, 0, 0, 0));
    assert_eq!(xf_at(&b2, 0, 1, 0), xf_at(&b, 0, 1, 0));
    let rs2 = b2.styles();
    let rows: Vec<_> = b2
        .sheet(0)
        .row_styles()
        .into_iter()
        .map(|(r, s)| (r, rs2.xf(s)))
        .collect();
    let rs1 = b.styles();
    let want: Vec<_> = b
        .sheet(0)
        .row_styles()
        .into_iter()
        .map(|(r, s)| (r, rs1.xf(s)))
        .collect();
    assert_eq!(want.len(), 1);
    assert_eq!(rows, want);
    assert!(!b2.dropped_on_save().iter().any(|d| d.contains("merged")));
}

/// The file's own default font survives a save, and font names are clamped to Excel's limit
/// of 31 characters.
#[test]
fn default_font_is_kept_and_long_names_are_clamped() {
    let long = "A very long font family name that Excel would refuse";
    let st = StyleSheet {
        custom_numfmts: Vec::new(),
        xfs: vec![
            CellXf::default(),
            CellXf {
                font_name: Some(long.into()),
                bold: true,
                ..CellXf::default()
            },
        ],
        default_font: Some(("Arial".into(), 20)),
        ..Default::default()
    };
    let mut f = FmtFeed::new("S", 1, 1);
    f.styles = vec![(0, 0, 1)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let xml = part(&std::fs::read(&p).unwrap(), "xl/styles.xml");
    assert!(xml.contains("<name val=\"Arial\"/>"), "{xml}");
    assert!(xml.contains("<sz val=\"10\"/>"), "{xml}");
    assert!(!xml.contains(long), "{xml}");
    assert!(
        xml.contains(&format!("<name val=\"{}\"/>", &long[..31])),
        "{xml}"
    );
}

/// Only the formats the sheets use are written: a style sheet of thousands of formats that a
/// document never shows does not grow the file past Excel's limit.
#[test]
fn only_referenced_formats_are_written() {
    let xfs: Vec<CellXf> = (0..6000u32)
        .map(|i| CellXf {
            font_size: 10 + (i % 300) as u16,
            font_color: Some([(i % 256) as u8, (i / 256) as u8, 1]),
            ..CellXf::default()
        })
        .collect();
    let st = sheet_of(&xfs);
    let mut f = FmtFeed::new("S", 1, 3);
    f.styles = vec![(0, 0, 17), (0, 1, 4000), (0, 2, 17)];
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let (_d, p) = write(&feeds, &st);
    let xml = part(&std::fs::read(&p).unwrap(), "xl/styles.xml");
    let n: usize = xml
        .split("<cellXfs count=\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .and_then(|n| n.parse().ok())
        .expect("cellXfs count");
    assert!(n <= 4, "cellXfs count {n}");
    let b = read(&p);
    assert_eq!(xf_at(&b, 0, 0, 0), xfs[16]);
    assert_eq!(xf_at(&b, 0, 0, 1), xfs[3999]);
}
