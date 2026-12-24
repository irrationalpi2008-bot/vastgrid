//! Pivot tables: read from the worksheets' relationships, written back unchanged, moved, and
//! new ones written so that the file reads back.
mod common;
use common::*;
use std::path::PathBuf;
use std::sync::Arc;
use vg_core::{
    Cancel, CellRange, ChartRef, Pivot, PivotAgg, PivotFieldOptions, PivotFilter, PivotForm,
    PivotItems, PivotLayout, PivotLine, PivotLineKind, PivotSource, PivotSpec, PivotValue, Value,
    WorkbookSource,
};
use vg_xlsx::{write_workbook, KeptParts, SheetPivot, WriteBook, WriteOptions, XlsxBook};

fn fixture() -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/pivots.xlsx");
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

fn part(zip: &[u8], name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
    let mut f = z.by_name(name).unwrap_or_else(|_| panic!("no part {name}"));
    let mut v = String::new();
    std::io::Read::read_to_string(&mut f, &mut v).unwrap();
    v
}

fn parts(zip: &[u8]) -> Vec<String> {
    let z = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
    let mut v: Vec<String> = z.file_names().map(str::to_string).collect();
    v.sort();
    v
}

fn range(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn models(b: &XlsxBook, i: usize) -> Vec<Pivot> {
    b.sheet_pivots(i).into_iter().map(|p| p.model).collect()
}

fn data_source(r1: u64) -> PivotSource {
    PivotSource::Range(ChartRef {
        sheet: "Data".into(),
        range: range(0, 0, r1, 2),
    })
}

#[test]
fn pivots_are_read_with_their_layout() {
    let b = open_all(fixture());
    assert!(models(&b, 0).is_empty());
    let p = models(&b, 1);
    assert_eq!(p.len(), 2);
    assert_eq!(p[0].name, "PivotTable1");
    assert_eq!(p[0].location, range(2, 0, 6, 1));
    assert_eq!(p[0].page_rows, 2);
    assert_eq!(p[0].extent(), range(0, 0, 6, 1));
    assert_eq!(p[0].source, data_source(5));
    assert_eq!(p[0].fields, vec!["Region", "Product", "Sales"]);
    assert_eq!(
        p[0].spec,
        Some(PivotSpec {
            rows: vec![0],
            cols: vec![],
            values: vec![PivotValue::new(2, PivotAgg::Sum)],
            filters: vec![PivotFilter {
                field: 1,
                hidden: vec![]
            }],
            form: PivotForm::Compact,
            options: vec![PivotFieldOptions {
                field: 0,
                subtotal: true,
                ..Default::default()
            }],
            ..Default::default()
        })
    );
    assert_eq!(p[1].location, range(2, 3, 5, 4));
    assert_eq!(p[1].page_rows, 0);
    let s = p[1].spec.as_ref().unwrap();
    assert_eq!(s.rows, vec![1]);
    assert_eq!(s.values[0].agg, PivotAgg::Count);
    // Kept, so not reported as lost.
    let d = b.dropped_on_save();
    assert!(!d.iter().any(|f| f.contains("pivot")), "{d:?}");
}

#[test]
fn unchanged_pivots_are_written_back() {
    let src = fixture();
    let b = open_all(src.clone());
    let out = rewrite(&b, &b.kept_parts());
    let names = parts(&out);
    for want in [
        "xl/pivotTables/pivotTable1.xml",
        "xl/pivotTables/pivotTable2.xml",
        "xl/pivotTables/_rels/pivotTable1.xml.rels",
        "xl/pivotCache/pivotCacheDefinition1.xml",
        "xl/pivotCache/pivotCacheRecords1.xml",
        "xl/pivotCache/_rels/pivotCacheDefinition1.xml.rels",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} missing: {names:?}");
    }
    // One cache for both tables.
    assert!(!names
        .iter()
        .any(|n| n.ends_with("pivotCacheDefinition2.xml")));
    // The cache definition and records are kept byte for byte; the tables only get the new
    // cache number.
    assert_eq!(
        part(&out, "xl/pivotCache/pivotCacheDefinition1.xml"),
        part(&src, "xl/pivotCache/pivotCacheDefinition1.xml")
    );
    assert_eq!(
        part(&out, "xl/pivotCache/pivotCacheRecords1.xml"),
        part(&src, "xl/pivotCache/pivotCacheRecords1.xml")
    );
    assert_eq!(
        part(&out, "xl/pivotTables/pivotTable2.xml"),
        part(&src, "xl/pivotTables/pivotTable2.xml").replace("cacheId=\"7\"", "cacheId=\"1\"")
    );
    let wb = part(&out, "xl/workbook.xml");
    assert!(
        wb.contains("<pivotCaches><pivotCache cacheId=\"1\" r:id=\"rId"),
        "{wb}"
    );
    assert!(wb.ends_with("</pivotCaches></workbook>"));
    let ct = part(&out, "[Content_Types].xml");
    assert!(ct.contains("/xl/pivotTables/pivotTable2.xml"));
    assert!(ct.contains("spreadsheetml.pivotCacheRecords+xml"));
    assert!(part(&out, "xl/worksheets/_rels/sheet2.xml.rels").contains("pivotTable"));
    // It reads back the same.
    let b2 = open_all(out.clone());
    assert_eq!(models(&b2, 1), models(&b, 1));
    // A second round trip is stable.
    let out2 = rewrite(&b2, &b2.kept_parts());
    assert_eq!(
        part(&out2, "xl/pivotTables/pivotTable1.xml"),
        part(&out, "xl/pivotTables/pivotTable1.xml")
    );
}

#[test]
fn moved_pivots_rewrite_location_and_source() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    for p in &mut keep.sheets[1].pivots {
        p.model.location.r0 += 2;
        p.model.location.r1 += 2;
        p.model.source = data_source(9);
    }
    let out = rewrite(&b, &keep);
    let t = part(&out, "xl/pivotTables/pivotTable1.xml");
    assert!(t.contains("<location ref=\"A5:B9\""), "{t}");
    let c = part(&out, "xl/pivotCache/pivotCacheDefinition1.xml");
    assert!(c.contains("ref=\"A1:C10\""), "{c}");
    assert!(c.contains("refreshOnLoad=\"1\""), "{c}");
    let b2 = open_all(out);
    let m = models(&b2, 1);
    assert_eq!(m[0].location, range(4, 0, 8, 1));
    assert_eq!(m[1].location, range(4, 3, 7, 4));
    assert_eq!(m[0].source, data_source(9));
    assert_eq!(m[0].spec, models(&b, 1)[0].spec);
}

#[test]
fn removed_pivots_are_not_written() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    keep.sheets[1].pivots.remove(0);
    let out = rewrite(&b, &keep);
    assert!(!parts(&out).iter().any(|n| n.ends_with("pivotTable2.xml")));
    assert_eq!(models(&open_all(out.clone()), 1).len(), 1);
    keep.sheets[1].pivots.clear();
    let out = rewrite(&b, &keep);
    assert!(!parts(&out).iter().any(|n| n.contains("pivot")));
    assert!(!part(&out, "xl/workbook.xml").contains("pivotCaches"));
}

fn t(s: &str) -> Value {
    Value::Text(Arc::from(s))
}

/// Lines with these items, and the grand total.
fn lines(items: &[&[u32]]) -> Vec<PivotLine> {
    let mut v: Vec<PivotLine> = items
        .iter()
        .map(|i| PivotLine {
            kind: PivotLineKind::Items,
            items: i.to_vec(),
        })
        .collect();
    v.push(PivotLine {
        kind: PivotLineKind::Grand,
        items: vec![],
    });
    v
}

/// A new pivot of Data: rows Region, columns Product, Sum and Count of Sales, nothing hidden.
fn new_pivot() -> SheetPivot {
    let layout = PivotLayout {
        items: vec![
            PivotItems {
                field: 0,
                items: vec![t("East"), t("North"), t("West")],
                hidden: vec![false; 3],
                ..Default::default()
            },
            PivotItems {
                field: 1,
                items: vec![t("A"), t("B")],
                hidden: vec![false; 2],
                ..Default::default()
            },
        ],
        row_lines: lines(&[&[0], &[1], &[2]]),
        col_lines: lines(&[&[0], &[1]]),
        header_rows: 3,
        label_cols: 1,
        records: 5,
    };
    SheetPivot {
        model: Pivot {
            name: "PivotTable3".into(),
            source: data_source(5),
            location: range(10, 0, 16, 6),
            page_rows: 0,
            spec: Some(PivotSpec {
                rows: vec![0],
                cols: vec![1],
                values: vec![
                    PivotValue::new(2, PivotAgg::Sum),
                    PivotValue::new(2, PivotAgg::Count),
                ],
                filters: vec![],
                ..Default::default()
            }),
            fields: vec!["Region".into(), "Product".into(), "Sales".into()],
        },
        file: None,
        layout: Some(Arc::new(layout)),
        carry: None,
    }
}

#[test]
fn new_pivots_are_generated() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    keep.sheets[1].pivots.push(new_pivot());
    let out = rewrite(&b, &keep);
    let names = parts(&out);
    assert!(names.iter().any(|n| n == "xl/pivotTables/pivotTable3.xml"));
    assert!(names
        .iter()
        .any(|n| n == "xl/pivotCache/pivotCacheDefinition2.xml"));
    assert!(names
        .iter()
        .any(|n| n == "xl/pivotCache/pivotCacheRecords2.xml"));
    let wb = part(&out, "xl/workbook.xml");
    assert!(wb.contains("cacheId=\"2\""), "{wb}");
    let c = part(&out, "xl/pivotCache/pivotCacheDefinition2.xml");
    assert!(c.contains("refreshOnLoad=\"1\""));
    assert!(
        c.contains("<worksheetSource ref=\"A1:C6\" sheet=\"Data\"/>"),
        "{c}"
    );
    assert!(
        c.contains("<sharedItems count=\"3\"><s v=\"East\"/>"),
        "{c}"
    );
    let tbl = part(&out, "xl/pivotTables/pivotTable3.xml");
    assert!(tbl.contains("<location ref=\"A11:G17\" firstHeaderRow=\"1\" firstDataRow=\"3\" firstDataCol=\"1\"/>"), "{tbl}");
    assert!(tbl.contains("<colFields count=\"2\"><field x=\"1\"/><field x=\"-2\"/></colFields>"));
    assert!(tbl.contains("<colItems count=\"6\"><i><x/><x/></i><i r=\"1\" i=\"1\"><x v=\"1\"/></i><i><x v=\"1\"/><x/></i><i r=\"1\" i=\"1\"><x v=\"1\"/></i><i t=\"grand\"><x/></i><i t=\"grand\" i=\"1\"><x v=\"1\"/></i></colItems>"), "{tbl}");
    assert!(tbl.contains("<dataField name=\"Count of Sales\" fld=\"2\" subtotal=\"count\""));
    // It reads back as the same pivot.
    let b2 = open_all(out);
    let m = models(&b2, 1);
    assert_eq!(m.len(), 3);
    assert_eq!(m[2].name, "PivotTable3");
    assert_eq!(m[2].location, range(10, 0, 16, 6));
    assert_eq!(m[2].spec, new_pivot().model.spec);
    assert_eq!(m[2].fields, new_pivot().model.fields);
}

#[test]
fn new_pivot_with_a_filter_and_a_named_source() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    let mut p = new_pivot();
    p.model.source = PivotSource::Named("Sales".into());
    p.model.page_rows = 2;
    let spec = p.model.spec.as_mut().unwrap();
    spec.cols.clear();
    spec.values.truncate(1);
    spec.filters = vec![PivotFilter {
        field: 1,
        hidden: vec!["A".into()],
    }];
    let mut l = (**p.layout.as_ref().unwrap()).clone();
    l.col_lines = vec![PivotLine {
        kind: PivotLineKind::Items,
        items: vec![],
    }];
    l.header_rows = 1;
    l.items[1].hidden = vec![true, false];
    p.layout = Some(Arc::new(l));
    keep.sheets[1].pivots = vec![p];
    let out = rewrite(&b, &keep);
    let c = part(&out, "xl/pivotCache/pivotCacheDefinition1.xml");
    assert!(c.contains("<worksheetSource name=\"Sales\"/>"), "{c}");
    let tbl = part(&out, "xl/pivotTables/pivotTable1.xml");
    assert!(
        tbl.contains("rowPageCount=\"1\" colPageCount=\"1\""),
        "{tbl}"
    );
    assert!(
        tbl.contains("<pageField fld=\"1\" hier=\"-1\" item=\"1\"/>"),
        "{tbl}"
    );
    assert!(tbl.contains("<item h=\"1\" x=\"0\"/>"), "{tbl}");
    let m = models(&open_all(out), 1);
    assert_eq!(m[0].source, PivotSource::Named("Sales".into()));
    assert_eq!(
        m[0].spec.as_ref().unwrap().filters,
        vec![PivotFilter {
            field: 1,
            hidden: vec!["A".into()]
        }]
    );
}

#[test]
fn a_source_larger_than_a_worksheet_is_not_written() {
    let b = open_all(fixture());
    let mut keep = (*b.kept_parts()).clone();
    let mut p = new_pivot();
    p.model.source = data_source(vg_core::MAX_ROWS_XLSX + 5);
    keep.sheets[1].pivots.push(p);
    // A file pivot whose source grew past the grid is not written either.
    keep.sheets[1].pivots[0].model.source = data_source(vg_core::MAX_ROWS_XLSX);
    let out = rewrite(&b, &keep);
    let m = models(&open_all(out), 1);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].name, "PivotTable2");
}

/// `zip` with the text of part `name` changed.
fn patched(zip: &[u8], name: &str, f: impl Fn(String) -> String) -> Vec<u8> {
    use std::io::Write as _;
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for n in parts(zip) {
        out.start_file(n.as_str(), zip::write::SimpleFileOptions::default())
            .unwrap();
        let text = part(zip, &n);
        let text = if n == name { f(text) } else { text };
        out.write_all(text.as_bytes()).unwrap();
    }
    out.finish().unwrap().into_inner()
}

#[test]
fn absurd_filter_counts_do_not_overflow() {
    let src = patched(&fixture(), "xl/pivotTables/pivotTable1.xml", |t| {
        assert!(t.contains("rowPageCount=\"1\""));
        t.replace("rowPageCount=\"1\"", "rowPageCount=\"4294967295\"")
    });
    let p = models(&open_all(src), 1);
    // At most the rows there are above it.
    assert_eq!((p[0].page_rows, p[0].extent().r0), (2, 0));
}

/// Pivot formats refer to the differential formats, which stay even when nothing else uses
/// them.
#[test]
fn formats_keep_their_styles() {
    let src = patched(&fixture(), "xl/pivotTables/pivotTable1.xml", |t| {
        t.replace(
            "<pivotTableStyleInfo",
            "<formats count=\"1\"><format dxfId=\"0\"><pivotArea type=\"all\"/></format></formats><pivotTableStyleInfo",
        )
    });
    let src = patched(&src, "xl/styles.xml", |s| {
        let at = s
            .find("<dxfs")
            .unwrap_or_else(|| s.find("</styleSheet>").unwrap());
        let rest = s[at..].find("</styleSheet>").unwrap() + at;
        format!(
            "{}<dxfs count=\"1\"><dxf><font><b/></font></dxf></dxfs>{}",
            &s[..at],
            &s[rest..]
        )
    });
    let b = open_all(src);
    let out = rewrite(&b, &b.kept_parts());
    assert!(part(&out, "xl/styles.xml").contains("<dxfs count=\"1\"><dxf><font><b/>"));
}
