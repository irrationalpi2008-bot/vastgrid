//! Re-review probes (uncommitted).
mod common;
use common::*;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, WorkbookSource};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

const CT_COMMENTS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml";
const CT_VML: &str = "application/vnd.openxmlformats-officedocument.vmlDrawing";

/// An unclosed CF followed by the worksheet's extLst (sparklines): the capture swallows the
/// extLst in skip mode (stop elements are not checked while skipping), so sparklines are not
/// reported as dropped.
#[test]
fn unclosed_cf_swallows_worksheet_extlst_features() {
    let cf = r#"<conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1</formula>"#;
    let ext = r#"<extLst><ext uri="{05C60535-1F16-4fd2-B633-F4F36F0B64E0}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:sparklineGroups><x14:sparklineGroup><x14:sparklines><x14:sparkline><xm:f xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main">Data!A1:A2</xm:f><xm:sqref xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main">B1</xm:sqref></x14:sparkline></x14:sparklines></x14:sparklineGroup></x14:sparklineGroups></ext></extLst>"#;
    let control = open_all(
        Book::new()
            .sheet(
                "Data",
                sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, ext),
            )
            .build(),
    );
    let dc = control.dropped_on_save();
    eprintln!("control: {dc:?}");
    let b = open_all(
        Book::new()
            .sheet(
                "Data",
                sheet_xml(
                    r#"<row r="1"><c r="A1"><v>1</v></c></row>"#,
                    &format!("{cf}{ext}"),
                ),
            )
            .build(),
    );
    let d = b.dropped_on_save();
    eprintln!("probe: {d:?}");
    assert!(
        d.iter().any(|f| f.contains("sparklines")),
        "sparklines silently dropped: {d:?}"
    );
}

/// Rows after an aborted capture placed BEFORE sheetData (out of order) are still read.
#[test]
fn abort_before_sheetdata_keeps_rows() {
    let xml = format!(
        r#"<worksheet xmlns="{NS}"><conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1</formula><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row></sheetData></worksheet>"#
    );
    let b = open_all(Book::new().sheet("Data", xml).build());
    let t = b.sheet(0);
    assert_eq!(t.info().rows, 2);
}

/// Unclosed dxf followed by another dxf: indices stay right (one entry per `<dxf>` start).
#[test]
fn unclosed_dxf_keeps_following_indices() {
    let styles = format!(
        r#"<styleSheet xmlns="{NS}"><cellXfs count="1"><xf numFmtId="0"/></cellXfs><dxfs count="2"><dxf><font><b/></dxf><dxf><fill><patternFill><bgColor rgb="FFFF0000"/></patternFill></fill></dxf></dxfs></styleSheet>"#
    );
    let cf = r#"<conditionalFormatting sqref="A1"><cfRule type="expression" dxfId="1" priority="1"><formula>1</formula></cfRule></conditionalFormatting>"#;
    let b = open_all(
        Book::new()
            .sheet(
                "Data",
                sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, cf),
            )
            .styles(&styles)
            .build(),
    );
    let k = b.kept_parts();
    let d: Vec<String> = k
        .dxfs
        .iter()
        .map(|x| String::from_utf8_lossy(x).into_owned())
        .collect();
    eprintln!("{d:?}");
    assert_eq!(d.len(), 2);
    assert!(d[1].contains("FFFF0000"));
}

/// Kept comment parts are charged to the memory budget as soon as their sheet has loaded,
/// before later sheets load: with a tight budget a later sheet is truncated because of
/// comments (before the branch collection only ran after every sheet had loaded).
#[test]
fn kept_parts_charged_before_later_sheets_can_truncate_them() {
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
    let big = format!(
        r#"<comments xmlns="{NS}"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>{}</t></text></comment></commentList></comments>"#,
        "x".repeat(12 << 20)
    );
    let mut rows = String::new();
    for r in 1..=200_000 {
        rows.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    let build = || {
        let mut book = Book::new()
            .sheet("C", sheet_xml("", r#"<legacyDrawing r:id="rId1"/>"#))
            .sheet("D", sheet_xml(&rows, ""));
        book.sheet_rels.push((
            0,
            format!(
                r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/v.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../c.xml"/>"#
            ),
        ));
        book.extra_overrides = format!(
            r#"<Override PartName="/xl/c.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/v.vml" ContentType="{CT_VML}"/>"#
        );
        book.extra_parts
            .push(("xl/c.xml".into(), big.clone().into_bytes()));
        book.extra_parts
            .push(("xl/drawings/v.vml".into(), vml.as_bytes().to_vec()));
        book.build()
    };
    let bytes = build();
    // Measure what the data needs without kept parts.
    let b = open_all(bytes.clone());
    let need = b.budget_used();
    drop(b);
    let budget = need + (4 << 20);
    let opts = ReadOptions {
        memory_budget: Some(budget),
        ..ReadOptions::default()
    };
    // Without the early collection: everything fits.
    let b =
        open_workbook_bytes(bytes.clone(), &opts, &Cancel::new(), Arc::new(NoopNotifier)).unwrap();
    b.wait_all().unwrap();
    assert!(b.sheet_table(1).truncated().is_none(), "fits alone");
    drop(b);
    // As vg-doc's warm thread does right after open.
    let b = open_workbook_bytes(bytes, &opts, &Cancel::new(), Arc::new(NoopNotifier)).unwrap();
    let k = b.kept_parts();
    eprintln!(
        "need {need} budget {budget} comments kept {} truncated {:?}",
        k.has_comments(0),
        b.sheet_table(1).truncated().is_some()
    );
    assert!(
        b.sheet_table(1).truncated().is_none(),
        "a comments part that does not fit exhausts the budget (try_reserve) and truncates the \
         data sheet, even though the comments are then not kept"
    );
}
