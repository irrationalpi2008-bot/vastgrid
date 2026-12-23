//! Comments and conditional formatting survive an XLSX -> XLSX round trip, and what cannot be
//! carried over is still reported as dropped.
mod common;
use common::*;
use std::sync::Arc;
use vg_core::{Cancel, StyleSheet, Value, WorkbookSource};
use vg_xlsx::{write_workbook, KeptParts, WriteBook, WriteOptions, XlsxBook};

const CT_COMMENTS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml";
const CT_VML: &str = "application/vnd.openxmlformats-officedocument.vmlDrawing";

const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><dxfs count="2"><dxf><font><b/><color rgb="FF9C0006"/></font><fill><patternFill><bgColor rgb="FFFFC7CE"/></patternFill></fill></dxf><dxf><numFmt numFmtId="164" formatCode="0.0&quot;x&quot;"/></dxf></dxfs></styleSheet>"#;

const CF: &str = r#"<conditionalFormatting sqref="A1:A9"><cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>5</formula></cfRule></conditionalFormatting><conditionalFormatting sqref="B1:B9"><cfRule type="expression" dxfId="1" priority="2"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting>"#;

const COMMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>Ann</author></authors><commentList><comment ref="A1" authorId="0"><text><r><t>Check &amp; confirm</t></r></text></comment></commentList></comments>"#;

const VML: &str = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="_x0000_s1025" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;

fn sheet_with(after: &str) -> String {
    sheet_xml(
        r#"<row r="1"><c r="A1"><v>7</v></c><c r="B1"><v>1</v></c></row><row r="2"><c r="A2"><v>3</v></c></row>"#,
        after,
    )
}

/// A one-sheet book with comments: sheet rels `rId1` (VML) and `rId2` (comments).
fn commented(vml: &str, extra_rels: &str) -> Vec<u8> {
    let mut b = Book::new().sheet("Data", sheet_with(r#"<legacyDrawing r:id="rId1"/>"#));
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/comments1.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/vmlDrawing1.vml" ContentType="{CT_VML}"/>"#
    );
    b.extra_parts
        .push(("xl/comments1.xml".into(), COMMENTS.as_bytes().to_vec()));
    b.extra_parts.push((
        "xl/drawings/vmlDrawing1.vml".into(),
        vml.as_bytes().to_vec(),
    ));
    b.sheet_rels.push((
        0,
        format!(
            r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/>{extra_rels}"#
        ),
    ));
    b.build()
}

fn rewrite(book: &XlsxBook, keep: Option<&KeptParts>) -> Vec<u8> {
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
            keep,
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::read(&p).unwrap()
}

fn has_part(bytes: &[u8], name: &str) -> bool {
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .unwrap()
        .by_name(name)
        .is_ok()
}

#[test]
fn conditional_formats_round_trip_with_their_dxf_styles() {
    let src = Book::new()
        .sheet("Data", sheet_with(CF))
        .sheet("Plain", sheet_with(""))
        .styles(STYLES)
        .build();
    let b = open_all(src);
    let d = b.dropped_on_save();
    assert!(
        !d.iter().any(|f| f.contains("conditional")),
        "carried over, so not reported: {d:?}"
    );
    let kept = b.kept_parts();
    assert!(kept.has_cond_formats(0) && !kept.has_cond_formats(1));
    assert_eq!(kept.dxfs.len(), 2);

    let out = rewrite(&b, Some(&kept));
    let s1 = part(&out, "xl/worksheets/sheet1.xml");
    // CT_Worksheet order: sheetData, conditionalFormatting*, pageMargins.
    let want = format!("</sheetData>{CF}<pageMargins");
    assert!(s1.contains(&want), "{s1}");
    assert!(!part(&out, "xl/worksheets/sheet2.xml").contains("conditionalFormatting"));
    let st = part(&out, "xl/styles.xml");
    assert!(
        st.contains(r#"<dxfs count="2"><dxf><font><b/><color rgb="FF9C0006"/></font>"#),
        "{st}"
    );
    assert!(st.contains(r#"formatCode="0.0&quot;x&quot;""#), "{st}");
    // dxfs sit between cellStyles and tableStyles.
    let (cs, dx, ts) = (
        st.find("<cellStyles").unwrap(),
        st.find("<dxfs").unwrap(),
        st.find("<tableStyles").unwrap(),
    );
    assert!(cs < dx && dx < ts);

    // The written file reads back with the same formats, and a second round trip is stable.
    let b2 = open_all(out.clone());
    let k2 = b2.kept_parts();
    assert_eq!(k2.sheets[0].cond_formats, kept.sheets[0].cond_formats);
    assert_eq!(k2.dxfs, kept.dxfs);
    assert!(!b2
        .dropped_on_save()
        .iter()
        .any(|f| f.contains("conditional")));
    assert_eq!(rewrite(&b2, Some(&k2)).len(), out.len());
    // Cell data is untouched.
    assert_eq!(cell(&*b2.sheet(0), 0, 0), n(7.0));
}

#[test]
fn without_keep_nothing_is_written() {
    let b = open_all(
        Book::new()
            .sheet("Data", sheet_with(CF))
            .styles(STYLES)
            .build(),
    );
    let out = rewrite(&b, None);
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("conditionalFormatting"));
    assert!(part(&out, "xl/styles.xml").contains(r#"<dxfs count="0"/>"#));
}

#[test]
fn prefixed_and_extended_conditional_formats() {
    // Prefixed main-namespace elements are re-emitted without prefixes; the x14 extension block
    // and the extLst of a rule are not carried over and the loss is reported.
    let after = concat!(
        r#"<x:conditionalFormatting xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" sqref="A1"><x:cfRule type="dataBar" priority="1"><x:dataBar><x:cfvo type="min"/><x:cfvo type="max"/><x:color rgb="FF638EC6"/></x:dataBar><x:extLst><x:ext uri="{B025F937-C7B1-47D3-B67F-A62EFF666E3E}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:id>{11111111-1111-1111-1111-111111111111}</x14:id></x:ext></x:extLst></x:cfRule></x:conditionalFormatting>"#,
        r#"<extLst><ext uri="{78C0D931-6437-407d-A8EE-F0AAD7539E65}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:conditionalFormattings><x14:conditionalFormatting><x14:cfRule type="dataBar" id="{11111111-1111-1111-1111-111111111111}"/></x14:conditionalFormatting></x14:conditionalFormattings></ext></extLst>"#
    );
    let b = open_all(Book::new().sheet("Data", sheet_with(after)).build());
    let kept = b.kept_parts();
    assert_eq!(
        String::from_utf8(kept.sheets[0].cond_formats.as_ref().unwrap().to_vec()).unwrap(),
        r#"<conditionalFormatting sqref="A1"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar></cfRule></conditionalFormatting>"#
    );
    let d = b.dropped_on_save();
    assert!(
        d.iter()
            .any(|f| f == "conditional formatting (extended rules) on Data"),
        "{d:?}"
    );
    assert!(
        !d.iter().any(|f| f == "conditional formatting on Data"),
        "{d:?}"
    );
}

#[test]
fn comments_round_trip_with_their_vml_drawing() {
    let b = open_all(commented(VML, ""));
    let d = b.dropped_on_save();
    assert!(!d.iter().any(|f| f.contains("comments")), "{d:?}");
    let kept = b.kept_parts();
    assert!(kept.has_comments(0));

    let out = rewrite(&b, Some(&kept));
    assert_eq!(part(&out, "xl/comments1.xml"), COMMENTS);
    assert_eq!(part(&out, "xl/drawings/vmlDrawing1.vml"), VML);
    let s1 = part(&out, "xl/worksheets/sheet1.xml");
    assert!(
        s1.ends_with(r#"/><legacyDrawing r:id="rId1"/></worksheet>"#)
            && s1.contains("<pageMargins"),
        "legacyDrawing follows pageMargins: {s1}"
    );
    let rels = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    assert!(rels.contains(r#"Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/vmlDrawing" Target="../drawings/vmlDrawing1.vml""#), "{rels}");
    assert!(rels.contains(r#"Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="../comments1.xml""#), "{rels}");
    let ct = part(&out, "[Content_Types].xml");
    assert!(ct.contains(&format!(
        r#"<Default Extension="vml" ContentType="{CT_VML}"/>"#
    )));
    assert!(ct.contains(&format!(
        r#"<Override PartName="/xl/comments1.xml" ContentType="{CT_COMMENTS}"/>"#
    )));

    // Reads back, and re-saves, as the same comments.
    let b2 = open_all(out);
    assert!(b2.kept_parts().has_comments(0));
    assert!(!b2.dropped_on_save().iter().any(|f| f.contains("comments")));
    assert_eq!(cell(&*b2.sheet(0), 1, 0), n(3.0));
}

#[test]
fn comments_are_numbered_by_output_sheet() {
    // Only the second sheet has comments: they land on sheet2 / comments2.
    let mut book = Book::new()
        .sheet("A", sheet_with(""))
        .sheet("B", sheet_with(r#"<legacyDrawing r:id="rId1"/>"#));
    book.extra_overrides = format!(
        r#"<Override PartName="/xl/comments9.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/vmlDrawing9.vml" ContentType="{CT_VML}"/>"#
    );
    book.extra_parts
        .push(("xl/comments9.xml".into(), COMMENTS.as_bytes().to_vec()));
    book.extra_parts.push((
        "xl/drawings/vmlDrawing9.vml".into(),
        VML.as_bytes().to_vec(),
    ));
    book.sheet_rels.push((
        1,
        format!(
            r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing9.vml"/><Relationship Id="rId7" Type="{NS_R}/comments" Target="../comments9.xml"/>"#
        ),
    ));
    let b = open_all(book.build());
    let kept = b.kept_parts();
    assert!(!kept.has_comments(0) && kept.has_comments(1));
    let out = rewrite(&b, Some(&kept));
    assert!(has_part(&out, "xl/comments2.xml") && !has_part(&out, "xl/comments1.xml"));
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("legacyDrawing"));
    assert!(part(&out, "xl/worksheets/sheet2.xml").contains("legacyDrawing"));
}

#[test]
fn comments_that_cannot_be_carried_over_stay_reported() {
    // A form control shape in the VML: not just notes.
    let button = VML.replace(
        "</xml>",
        r#"<v:shape id="_x0000_s1026"><x:ClientData ObjectType="Button"/></v:shape></xml>"#,
    );
    let b = open_all(commented(&button, ""));
    assert!(!b.kept_parts().has_comments(0));
    assert!(b.dropped_on_save().iter().any(|f| f == "comments on Data"));

    // Threaded comments without the workbook's persons part cannot be carried over.
    let threaded = r#"<Relationship Id="rId3" Type="http://schemas.microsoft.com/office/2017/10/relationships/threadedComment" Target="../threadedComments/threadedComment1.xml"/>"#;
    let b = open_all(commented(VML, threaded));
    assert!(!b.kept_parts().has_comments(0));
    assert!(b.dropped_on_save().iter().any(|f| f == "comments on Data"));

    // Comments part without a drawing that shows them.
    let mut book = Book::new().sheet("Data", sheet_with(""));
    book.extra_overrides =
        format!(r#"<Override PartName="/xl/comments1.xml" ContentType="{CT_COMMENTS}"/>"#);
    book.extra_parts
        .push(("xl/comments1.xml".into(), COMMENTS.as_bytes().to_vec()));
    book.sheet_rels.push((
        0,
        format!(r#"<Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/>"#),
    ));
    let b = open_all(book.build());
    assert!(!b.kept_parts().has_comments(0));
    assert!(b.dropped_on_save().iter().any(|f| f == "comments on Data"));
}

#[test]
fn caller_can_drop_sheets_and_headers_block_carrying_over() {
    let b = open_all(
        Book::new()
            .sheet("Data", sheet_with(CF))
            .sheet("Other", sheet_with(CF))
            .styles(STYLES)
            .build(),
    );
    let kept = b.kept_parts();
    // Sheet 0 changed structurally: only sheet 1 keeps its formats.
    let only1 = kept.retain_sheets(|i| i == 1);
    let out = rewrite(&b, Some(&only1));
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("conditionalFormatting"));
    assert!(part(&out, "xl/worksheets/sheet2.xml").contains("conditionalFormatting"));
    let none = kept.without_cond_formats();
    let out = rewrite(&b, Some(&none));
    assert!(part(&out, "xl/styles.xml").contains(r#"<dxfs count="0"/>"#));

    // A feed with a header row shifts every row: nothing is carried over onto it.
    let mut feed = MemFeed::values("Data", vec![vec![Value::Number(1.0)]]);
    feed.header = Some(vec!["h".into()]);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("h.xlsx");
    let feeds: Vec<&dyn vg_core::SheetFeed> = vec![&feed];
    write_workbook(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &StyleSheet::default(),
            names: &[],
            tables: &[],
            keep: Some(&kept),
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let out = std::fs::read(&p).unwrap();
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("conditionalFormatting"));
}

#[test]
fn oversized_conditional_formatting_is_dropped_and_reported() {
    let rule = r#"<conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1</formula></cfRule></conditionalFormatting>"#;
    let after = rule.repeat(80_000); // ~ 10 MB
    let b = open_all(Book::new().sheet("Data", sheet_with(&after)).build());
    assert!(!b.kept_parts().has_cond_formats(0));
    assert!(b
        .dropped_on_save()
        .iter()
        .any(|f| f == "conditional formatting on Data"));
    let _: Arc<KeptParts> = b.kept_parts();
}

#[test]
fn embedded_objects_are_reported() {
    let mut book = Book::new().sheet("Data", sheet_with(""));
    book.extra_parts
        .push(("xl/embeddings/oleObject1.bin".into(), b"x".to_vec()));
    let b = open_all(book.build());
    assert!(b.dropped_on_save().iter().any(|f| f == "1 embedded object"));
}

#[test]
fn comments_and_an_excel_table_share_the_sheet_relationships() {
    let b = open_all(commented(VML, ""));
    let kept = b.kept_parts();
    assert!(kept.has_comments(0));
    let metas = b.sheets();
    let src = b.sheet(0);
    let feed = vg_xlsx::TableFeed::new(&*src, metas[0].name.clone());
    let refs: Vec<&dyn vg_core::SheetFeed> = vec![&feed];
    let table = vg_core::ListObject {
        name: "T".into(),
        sheet: vg_core::SheetId(0),
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 1,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: ["7", "1"]
            .iter()
            .map(|n| vg_core::ListColumn {
                name: n.to_string(),
                ..Default::default()
            })
            .collect(),
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    write_workbook(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &b.styles(),
            names: &[],
            tables: std::slice::from_ref(&table),
            keep: Some(&kept),
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let out = std::fs::read(&p).unwrap();
    let s1 = part(&out, "xl/worksheets/sheet1.xml");
    // CT_Worksheet order: legacyDrawing before tableParts, each with its own relationship.
    let (ld, tp) = (
        s1.find(r#"<legacyDrawing r:id="rId1"/>"#).unwrap(),
        s1.find(r#"<tablePart r:id="rId3"/>"#).unwrap(),
    );
    assert!(ld < tp, "{s1}");
    let rels = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    for want in [
        r#"Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/vmlDrawing""#,
        r#"Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments""#,
        r#"Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table""#,
    ] {
        assert!(rels.contains(want), "{rels}");
    }
    let ct = part(&out, "[Content_Types].xml");
    assert_eq!(ct.matches("/xl/tables/table1.xml").count(), 1, "{ct}");
    assert_eq!(ct.matches("/xl/comments1.xml").count(), 1, "{ct}");
    // Both read back.
    let b2 = open_all(out);
    assert!(b2.kept_parts().has_comments(0));
    let t = b2.tables();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0], table);
    assert!(
        !b2.dropped_on_save().iter().any(|f| f.contains("table")),
        "{:?}",
        b2.dropped_on_save()
    );
}

/// A one-sheet book whose table `T` (A1:B2) has column and table formatting: the `<dxf>`s of
/// `STYLES` are `dataDxfId`/`headerRowDxfId` of its columns and table.
fn table_with_dxfs() -> Vec<u8> {
    let mut b = Book::new()
        .sheet(
            "Data",
            sheet_with(r#"<tableParts count="1"><tablePart r:id="rId1"/></tableParts>"#),
        )
        .styles(STYLES);
    b.sheet_rels.push((
        0,
        format!(r#"<Relationship Id="rId1" Type="{NS_R}/table" Target="../tables/table1.xml"/>"#),
    ));
    b.extra_overrides = r#"<Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/>"#.into();
    b.extra_parts.push((
        "xl/tables/table1.xml".into(),
        format!(
            r#"<table xmlns="{NS}" id="1" name="T" displayName="T" ref="A1:B2" headerRowDxfId="0" dataDxfId="1" tableBorderDxfId="0"><tableColumns count="2"><tableColumn id="1" name="7" dataDxfId="1" headerRowDxfId="0"/><tableColumn id="2" name="1" dataDxfId="0"/></tableColumns><tableStyleInfo name="TableStyleMedium2" showFirstColumn="0" showLastColumn="0" showRowStripes="1" showColumnStripes="0"/></table>"#
        )
        .into_bytes(),
    ));
    b.build()
}

fn write_with_tables(book: &XlsxBook, keep: Option<&KeptParts>) -> Vec<u8> {
    let metas = book.sheets();
    let src = book.sheet(0);
    let feed = vg_xlsx::TableFeed::new(&*src, metas[0].name.clone());
    let refs: Vec<&dyn vg_core::SheetFeed> = vec![&feed];
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    write_workbook(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &book.styles(),
            names: &[],
            tables: &book.tables(),
            keep,
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::read(&p).unwrap()
}

#[test]
fn table_dxf_ids_survive_a_save_and_resolve_to_the_same_formats() {
    let b = open_all(table_with_dxfs());
    let t = &b.tables()[0];
    assert_eq!(
        (t.dxfs.header_row, t.dxfs.data, t.dxfs.table_border),
        (Some(0), Some(1), Some(0))
    );
    assert_eq!(
        (t.columns[0].data_dxf, t.columns[0].header_dxf),
        (Some(1), Some(0))
    );
    assert_eq!(
        (t.columns[1].data_dxf, t.columns[1].header_dxf),
        (Some(0), None)
    );
    let d = b.dropped_on_save();
    assert!(
        !d.iter().any(|f| f.contains("table") || f.contains("dxf")),
        "kept, so not reported: {d:?}"
    );

    // No sheet has a conditional format: the styles are kept for the table alone.
    let kept = b.kept_parts();
    assert!(!kept.has_cond_formats(0));
    assert_eq!(kept.dxfs.len(), 2);
    let out = write_with_tables(&b, Some(&kept));
    let xml = part(&out, "xl/tables/table1.xml");
    for want in [
        r#"headerRowDxfId="0""#,
        r#"dataDxfId="1""#,
        r#"tableBorderDxfId="0""#,
        r#"<tableColumn id="1" name="7" dataDxfId="1" headerRowDxfId="0"/>"#,
        r#"<tableColumn id="2" name="1" dataDxfId="0"/>"#,
    ] {
        assert!(xml.contains(want), "{want} in {xml}");
    }

    // Reopened: the same ids, and the same `<dxf>` behind each of them.
    let b2 = open_all(out.clone());
    assert_eq!(b2.tables(), b.tables());
    let k2 = b2.kept_parts();
    assert_eq!(k2.dxfs, kept.dxfs);
    let font_bold =
        |k: &KeptParts, id: u32| String::from_utf8_lossy(&k.dxfs[id as usize]).contains("<b/>");
    let t2 = &b2.tables()[0];
    assert!(
        font_bold(&k2, t2.dxfs.header_row.unwrap()),
        "dxf 0 is the bold red font"
    );
    assert!(
        !font_bold(&k2, t2.columns[0].data_dxf.unwrap()),
        "dxf 1 is the number format"
    );
    assert!(part(&out, "xl/styles.xml").contains(r#"<dxfs count="2"><dxf><font><b/>"#));
    assert!(!b2.dropped_on_save().iter().any(|f| f.contains("table")));
    // A second round trip does not change the table part.
    assert_eq!(
        part(&write_with_tables(&b2, Some(&k2)), "xl/tables/table1.xml"),
        xml
    );
}

#[test]
fn table_dxf_ids_without_styles_to_point_at_are_dropped() {
    let b = open_all(table_with_dxfs());
    // Saved without the kept `<dxf>` styles (a workbook not made from this file): an id would
    // name some other format, or none, so it is not written.
    let out = write_with_tables(&b, None);
    let xml = part(&out, "xl/tables/table1.xml");
    assert!(!xml.contains("DxfId"), "{xml}");
    assert!(part(&out, "xl/styles.xml").contains(r#"<dxfs count="0"/>"#));
}
