//! Charts: read from the drawings of an XLSX, written back unchanged, moved, and new ones
//! written so that the file reads back.
mod common;
use common::*;
use std::path::PathBuf;
use std::sync::Arc;
use vg_core::{
    Cancel, CellRange, Chart, ChartAnchor, ChartKind, ChartMove, ChartRef, SpanMap, WorkbookSource,
};
use vg_xlsx::{write_workbook, KeptParts, SheetChart, WriteBook, WriteOptions, XlsxBook};

fn fixture() -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts.xlsx");
    std::fs::read(p).unwrap()
}

fn rewrite(book: &XlsxBook, keep: &KeptParts) -> Vec<u8> {
    let metas = book.sheets();
    let tables: Vec<_> = (0..metas.len()).map(|i| book.sheet(i)).collect();
    let feeds: Vec<vg_xlsx::TableFeed<'_>> = tables
        .iter()
        .zip(&metas)
        .map(|(t, m)| vg_xlsx::TableFeed::new(&**t, m.name.clone()))
        .collect();
    let refs: Vec<&dyn vg_core::SheetFeed> =
        feeds.iter().map(|f| f as &dyn vg_core::SheetFeed).collect();
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    write_workbook(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &book.styles(),
            names: &[],
            tables: &[],
            keep: Some(keep),
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::read(&p).unwrap()
}

fn raw_part(zip: &[u8], name: &str) -> Vec<u8> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
    let mut f = z.by_name(name).unwrap_or_else(|_| panic!("no part {name}"));
    let mut v = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut v).unwrap();
    v
}

fn has_part(zip: &[u8], name: &str) -> bool {
    zip::ZipArchive::new(std::io::Cursor::new(zip))
        .unwrap()
        .by_name(name)
        .is_ok()
}

fn models(b: &XlsxBook, i: usize) -> Vec<Chart> {
    b.sheet_charts(i).into_iter().map(|c| c.model).collect()
}

#[test]
fn charts_are_read_from_the_drawings() {
    let b = open_all(fixture());
    let data = models(&b, 0);
    assert_eq!(data.len(), 2);
    assert_eq!(data[0].kind, ChartKind::Column);
    assert_eq!(data[0].series.len(), 2);
    assert_eq!(
        data[0].series[1].val.as_ref().unwrap().range,
        ChartRef::parse("Data!$C$2:$C$11")
    );
    assert_eq!(data[0].anchor.from.col, 4);
    assert_eq!(data[0].anchor.to.unwrap().row, 15);
    assert_eq!(data[1].kind, ChartKind::Line);
    assert!(data[1].title.is_none());
    let summary = models(&b, 1);
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].kind, ChartKind::Pie);
    assert_eq!(summary[0].anchor.mode, vg_core::AnchorMode::OneCell);
    assert_eq!(
        summary[0].title.as_ref().unwrap().cache[0],
        vg_core::Value::Text(Arc::from("Costs by month"))
    );
    let d = b.dropped_on_save();
    assert!(
        !d.iter()
            .any(|f| f.contains("chart") || f.contains("drawing")),
        "{d:?}"
    );
}

#[test]
fn unedited_charts_are_written_back_unchanged() {
    let src = fixture();
    let b = open_all(src.clone());
    let out = rewrite(&b, &b.kept_parts());
    // Chart parts and their style and colours keep every byte; the drawings keep their
    // anchors (and so do the relationship ids the anchors name).
    for (from, to) in [
        ("xl/charts/chart1.xml", "xl/charts/chart1.xml"),
        ("xl/charts/chart2.xml", "xl/charts/chart2.xml"),
        ("xl/charts/chart3.xml", "xl/charts/chart3.xml"),
        ("xl/charts/style1.xml", "xl/charts/style1.xml"),
        ("xl/charts/colors1.xml", "xl/charts/colors1.xml"),
        ("xl/drawings/drawing1.xml", "xl/drawings/drawing1.xml"),
        ("xl/drawings/drawing2.xml", "xl/drawings/drawing2.xml"),
    ] {
        assert_eq!(raw_part(&src, from), raw_part(&out, to), "{from}");
    }
    let rels = part(&out, "xl/charts/_rels/chart1.xml.rels");
    assert!(
        rels.contains(r#"Id="rId1""#) && rels.contains("chartStyle"),
        "{rels}"
    );
    let ct = part(&out, "[Content_Types].xml");
    for want in [
        "/xl/drawings/drawing1.xml",
        "/xl/charts/chart3.xml",
        "application/vnd.ms-office.chartstyle+xml",
        "application/vnd.ms-office.chartcolorstyle+xml",
    ] {
        assert!(ct.contains(want), "{want} in {ct}");
    }
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains("<drawing r:id="), "{sheet}");
    // It reads back the same, and saving again changes nothing.
    let again = open_all(out.clone());
    assert_eq!(models(&again, 0), models(&b, 0));
    assert_eq!(models(&again, 1), models(&b, 1));
    assert!(
        again.dropped_on_save().is_empty(),
        "{:?}",
        again.dropped_on_save()
    );
    assert_same_parts(&out, &rewrite(&again, &again.kept_parts()));
}

/// Three rows inserted before row `at` (0-based).
struct Insert3(u64);

impl SpanMap for Insert3 {
    fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
        let f = |x: u64| if x >= self.0 { x + 3 } else { x };
        Some((f(lo), f(hi)))
    }
    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        Some((lo, hi))
    }
}

#[test]
fn moved_charts_rewrite_only_their_anchor_and_formulas() {
    let src = fixture();
    let b = open_all(src.clone());
    let mut keep = (*b.kept_parts()).clone();
    // Rows inserted at row 5 of Data: the first chart's data grows, both charts move down
    // (they start below row 1), the pie on the other sheet reads the moved cells.
    for (i, s) in keep.sheets.iter_mut().enumerate() {
        for c in &mut s.charts {
            if let ChartMove::Moved(m) = c.model.moved(i == 0, "Data", &Insert3(4)) {
                c.model = *m;
            }
        }
    }
    let out = rewrite(&b, &keep);
    let c1 = part(&out, "xl/charts/chart1.xml");
    assert!(c1.contains("<c:f>Data!$B$2:$B$14</c:f>"), "{c1}");
    assert!(c1.contains("<c:f>Data!$B$1</c:f>"));
    let orig = String::from_utf8(raw_part(&src, "xl/charts/chart1.xml")).unwrap();
    // Only the formulas changed: same length (one digit each), same caches.
    assert_eq!(c1.len(), orig.len());
    let d1 = part(&out, "xl/drawings/drawing1.xml");
    assert!(d1.contains("<xdr:row>18</xdr:row>"), "{d1}");
    let c3 = part(&out, "xl/charts/chart3.xml");
    assert!(c3.contains("<c:f>Data!$C$2:$C$14</c:f>"), "{c3}");
    // The pie's sheet did not move: its anchor is untouched.
    assert_eq!(
        raw_part(&src, "xl/drawings/drawing2.xml"),
        raw_part(&out, "xl/drawings/drawing2.xml")
    );
    let again = open_all(out);
    assert_eq!(
        again.sheet_charts(0)[0].model,
        keep.sheets[0].charts[0].model
    );
}

#[test]
fn new_charts_are_written_and_read_back() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    let range = CellRange {
        r0: 0,
        c0: 0,
        r1: 10,
        c1: 2,
    };
    for (k, kind) in [
        ChartKind::Column,
        ChartKind::Line,
        ChartKind::Pie,
        ChartKind::Scatter,
    ]
    .into_iter()
    .enumerate()
    {
        let c = Chart::from_range(
            kind,
            "Data",
            range,
            true,
            true,
            ChartAnchor::cells(40 + 20 * k as u32, 1, 15, 7),
        );
        keep.sheets[0].charts.push(SheetChart::new(c));
    }
    // A sheet without a drawing gets one: drop the pie's file chart and add a new one there.
    keep.sheets[1].charts = vec![SheetChart::new(Chart::from_range(
        ChartKind::Bar,
        "Data",
        range,
        true,
        true,
        ChartAnchor::cells(2, 3, 10, 5),
    ))];
    let out = rewrite(&b, &keep);
    let again = open_all(out.clone());
    let back = models(&again, 0);
    assert_eq!(back.len(), 6);
    for (a, b) in back.iter().zip(&keep.sheets[0].charts) {
        assert_eq!(a.kind, b.model.kind);
        assert_eq!(a.anchor, b.model.anchor);
        let fa: Vec<_> = a.sources().map(|s| s.formula.clone()).collect();
        let fb: Vec<_> = b.model.sources().map(|s| s.formula.clone()).collect();
        assert_eq!(fa, fb);
    }
    assert_eq!(models(&again, 1)[0].kind, ChartKind::Bar);
    assert!(has_part(&out, "xl/charts/chart7.xml"));
    assert!(!has_part(&out, "xl/charts/chart8.xml"));
    // The file's charts kept their numbers' style parts; relationship ids do not collide.
    let rels = part(&out, "xl/drawings/_rels/drawing1.xml.rels");
    for id in ["rId1", "rId2", "rId3", "rId4", "rId5", "rId6"] {
        assert_eq!(rels.matches(&format!("Id=\"{id}\"")).count(), 1, "{rels}");
    }
    let d = part(&out, "xl/drawings/drawing1.xml");
    let ids: Vec<&str> = d
        .split("cNvPr id=\"")
        .skip(1)
        .map(|x| &x[..x.find('"').unwrap()])
        .collect();
    let mut uniq = ids.clone();
    uniq.sort_unstable();
    uniq.dedup();
    assert_eq!(ids.len(), uniq.len(), "{ids:?}");
}

const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const CT_DRAWING: &str = "application/vnd.openxmlformats-officedocument.drawing+xml";
const CT_CHART: &str = "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";

fn chart_anchor(rid: &str, row: u32) -> String {
    format!(
        r#"<xdr:twoCellAnchor><xdr:from><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{row}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>8</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:graphicFrame macro=""><xdr:nvGraphicFramePr><xdr:cNvPr id="{}" name="C"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:r="{NS_R}" r:id="{rid}"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor>"#,
        row + 10,
        row + 2
    )
}

const SHAPE: &str = r#"<xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp macro="" textlink=""><xdr:nvSpPr><xdr:cNvPr id="9" name="Box"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp><xdr:clientData/></xdr:twoCellAnchor>"#;

const SIMPLE_CHART: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:plotArea><c:areaChart><c:grouping val="percentStacked"/><c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>S!$A$1:$A$3</c:f></c:numRef></c:val></c:ser></c:areaChart></c:plotArea></c:chart></c:chartSpace>"#;

#[test]
fn what_cannot_be_kept_is_dropped_and_reported() {
    let mut book = Book::new().sheet(
        "S",
        sheet_xml(
            r#"<row r="1"><c r="A1"><v>1</v></c></row>"#,
            r#"<drawing r:id="rId1"/>"#,
        ),
    );
    book.sheet_rels.push((
        0,
        format!(
            r#"<Relationship Id="rId1" Type="{NS_R}/drawing" Target="../drawings/drawing1.xml"/>"#
        ),
    ));
    let wsdr = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#;
    let drawing = format!(
        "{wsdr}{}{SHAPE}{}{}{}</xdr:wsDr>",
        chart_anchor("rId1", 2),
        // Text that is a cell's is not kept.
        SHAPE
            .replace("textlink=\"\"", "textlink=\"S!$A$1\"")
            .replace("Box", "Linked"),
        chart_anchor("rId2", 20),
        chart_anchor("rId3", 40)
    );
    book.extra_parts
        .push(("xl/drawings/drawing1.xml".into(), drawing.into_bytes()));
    book.extra_parts.push((
        "xl/drawings/_rels/drawing1.xml.rels".into(),
        format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/chart" Target="../charts/chart1.xml"/><Relationship Id="rId2" Type="{NS_R}/chart" Target="../charts/chart2.xml"/><Relationship Id="rId3" Type="{NS_R}/chart" Target="../charts/chart3.xml"/></Relationships>"#).into_bytes(),
    ));
    // chart1 is fine, chart2 has user shapes (not carried), chart3 is not well-formed.
    for (i, x) in [
        SIMPLE_CHART,
        SIMPLE_CHART,
        r#"<c:chartSpace xmlns:c="x"><c:chart>"#,
    ]
    .iter()
    .enumerate()
    {
        book.extra_parts.push((
            format!("xl/charts/chart{}.xml", i + 1),
            x.as_bytes().to_vec(),
        ));
        book.extra_overrides.push_str(&format!(
            r#"<Override PartName="/xl/charts/chart{}.xml" ContentType="{CT_CHART}"/>"#,
            i + 1
        ));
    }
    book.extra_parts.push((
        "xl/charts/_rels/chart2.xml.rels".into(),
        format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/chartUserShapes" Target="../drawings/drawing9.xml"/></Relationships>"#).into_bytes(),
    ));
    book.extra_overrides.push_str(&format!(
        r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="{CT_DRAWING}"/>"#
    ));
    let b = open_all(book.build());
    let charts = models(&b, 0);
    assert_eq!(charts.len(), 1);
    assert_eq!(charts[0].kind, ChartKind::Area);
    assert_eq!(charts[0].grouping, vg_core::ChartGrouping::PercentStacked);
    let d = b.dropped_on_save();
    assert!(d.iter().any(|f| f == "2 charts"), "{d:?}");
    assert!(d.iter().any(|f| f == "1 drawing shape on S"), "{d:?}");
    assert!(!d.iter().any(|f| f.contains("drawings (shapes)")), "{d:?}");
    // The kept chart and the shape on top of it are written; the others are not.
    let out = rewrite(&b, &b.kept_parts());
    assert!(has_part(&out, "xl/charts/chart1.xml"));
    assert!(!has_part(&out, "xl/charts/chart2.xml"));
    let dr = part(&out, "xl/drawings/drawing1.xml");
    assert_eq!(dr.matches("</xdr:twoCellAnchor>").count(), 2, "{dr}");
    assert!(dr.contains(&format!("</xdr:twoCellAnchor>{SHAPE}</xdr:wsDr>")));
}

/// A chart whose anchor names impossible cells is dropped and reported; the drawing's other
/// charts are kept.
#[test]
fn a_bad_anchor_drops_only_its_chart() {
    for bad in ["-5", "99999999999", "x"] {
        let mut book = Book::new().sheet(
            "S",
            sheet_xml(
                r#"<row r="1"><c r="A1"><v>1</v></c></row>"#,
                r#"<drawing r:id="rId1"/>"#,
            ),
        );
        book.sheet_rels.push((
            0,
            format!(r#"<Relationship Id="rId1" Type="{NS_R}/drawing" Target="../drawings/drawing1.xml"/>"#),
        ));
        let wsdr = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#;
        let broken = chart_anchor("rId1", 2).replacen(
            "<xdr:row>2</xdr:row>",
            &format!("<xdr:row>{bad}</xdr:row>"),
            1,
        );
        let drawing = format!("{wsdr}{broken}{}</xdr:wsDr>", chart_anchor("rId2", 20));
        book.extra_parts
            .push(("xl/drawings/drawing1.xml".into(), drawing.into_bytes()));
        book.extra_parts.push((
            "xl/drawings/_rels/drawing1.xml.rels".into(),
            format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/chart" Target="../charts/chart1.xml"/><Relationship Id="rId2" Type="{NS_R}/chart" Target="../charts/chart2.xml"/></Relationships>"#).into_bytes(),
        ));
        for i in 1..=2 {
            book.extra_parts.push((
                format!("xl/charts/chart{i}.xml"),
                SIMPLE_CHART.as_bytes().to_vec(),
            ));
            book.extra_overrides.push_str(&format!(
                r#"<Override PartName="/xl/charts/chart{i}.xml" ContentType="{CT_CHART}"/>"#
            ));
        }
        book.extra_overrides.push_str(&format!(
            r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="{CT_DRAWING}"/>"#
        ));
        let b = open_all(book.build());
        let charts = models(&b, 0);
        assert_eq!(charts.len(), 1, "row {bad}");
        assert_eq!(charts[0].anchor.from.row, 20);
        let d = b.dropped_on_save();
        assert!(d.iter().any(|f| f == "1 chart"), "row {bad}: {d:?}");
    }
}

#[test]
fn a_header_or_split_sheet_writes_no_charts() {
    let b = open_all(fixture());
    let keep = b.kept_parts().without_sheets(|i| i == 0);
    let out = rewrite(&b, &keep);
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("<drawing"));
    assert!(part(&out, "xl/worksheets/sheet2.xml").contains("<drawing"));
    assert!(has_part(&out, "xl/drawings/drawing1.xml"));
    assert!(!has_part(&out, "xl/drawings/drawing2.xml"));
    let again = open_all(out);
    assert!(again.sheet_charts(0).is_empty());
    assert_eq!(again.sheet_charts(1).len(), 1);
}
