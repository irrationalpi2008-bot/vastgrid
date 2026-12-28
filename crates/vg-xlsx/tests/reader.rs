//! Reader tests on packages built in-test with the zip crate.
mod common;

use common::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use vg_core::{
    ArrayFormula, Cancel, ColType, CoreError, DateSystem, ErrorKind, Notifier, SheetId,
    TableSource, Value, WorkbookSource,
};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<numFmts count="2"><numFmt numFmtId="164" formatCode="[$-409]d\-mmm\-yy;@"/><numFmt numFmtId="165" formatCode="&quot;Total &quot;0.00"/></numFmts>
<fonts count="2"><font><sz val="11"/></font><font><b/><sz val="11"/></font></fonts>
<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
<borders count="1"><border/></borders>
<cellStyleXfs count="1"><xf/></cellStyleXfs>
<cellXfs count="5"><xf numFmtId="0"/><xf numFmtId="164" applyNumberFormat="1"/><xf numFmtId="165"/><xf numFmtId="14" fontId="1"/><xf numFmtId="0" fontId="1"/></cellXfs>
</styleSheet>"#;

#[test]
fn all_cell_types() {
    let data = r#"<row r="1">
<c r="A1"><v>1.5</v></c><c r="B1" t="s"><v>0</v></c><c r="C1" t="str"><v>formula text</v></c>
<c r="D1" t="b"><v>1</v></c><c r="E1" t="b"><v>0</v></c><c r="F1" t="e"><v>#DIV/0!</v></c>
<c r="G1" t="inlineStr"><is><t>inline</t></is></c><c r="H1" t="d"><v>2020-01-15T12:00:00</v></c>
<c r="I1" t="e"><v>#n/a</v></c><c r="J1"><v>1E-3</v></c><c r="K1"><v> 42 </v></c>
<c r="L1" t="inlineStr"><is><r><t>rich</t></r><r><t xml:space="preserve"> inline</t></r></is></c>
<c r="M1" t="e"><v>#GETTING_DATA</v></c><c r="N1" t="s"><v>99</v></c><c r="O1"/>
</row>"#;
    let b = open_all(
        Book::new()
            .sheet("S", sheet_xml(data, ""))
            .sst(&["<si><t>shared</t></si>"])
            .build(),
    );
    let t = sheet0(&b);
    let g = grid(&*t);
    assert_eq!(
        g,
        vec![vec![
            n(1.5),
            text("shared"),
            text("formula text"),
            Value::Bool(true),
            Value::Bool(false),
            Value::Error(ErrorKind::Div0),
            text("inline"),
            n(43845.5),
            Value::Error(ErrorKind::NA),
            n(0.001),
            n(42.0),
            text("rich inline"),
            Value::Error(ErrorKind::GettingData),
        ]]
    );
    let info = t.info();
    assert_eq!(
        (info.rows, info.cols),
        (1, 13),
        "N1 (bad sst index) and styleless empty O1 do not count"
    );
    assert!(info.rows_exact && !info.has_header);
    assert_eq!(t.header(27), "AB");
    assert!(b
        .warnings()
        .iter()
        .any(|w| w.contains("missing shared strings")));
}

#[test]
fn shared_strings_rich_phonetic_and_escapes() {
    let b = open_all(
        Book::new()
            .sheet(
                "S",
                sheet_xml(
                    r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="A2" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2" t="s"><v>2</v></c><c r="C2" t="s"><v>3</v></c></row>"#,
                    "",
                ),
            )
            .sst(&[
                r#"<si><r><rPr><b/></rPr><t>Bold</t></r><r><t xml:space="preserve"> and plain</t></r><rPh sb="0" eb="1"><t>ボールド</t></rPh></si>"#,
                "<si><t>line1_x000D__x000A_line2</t></si>",
                "<si><t>a &amp; b &lt;c&gt;</t></si>",
                "<si><t>_x005F_x0041_ literal</t></si>",
            ])
            .build(),
    );
    let t = sheet0(&b);
    assert_eq!(cell(&*t, 0, 0), text("Bold and plain"));
    assert_eq!(cell(&*t, 1, 0), text("line1\r\nline2"));
    assert_eq!(cell(&*t, 1, 1), text("a & b <c>"));
    assert_eq!(cell(&*t, 1, 2), text("_x0041_ literal"));
    // A1's row element said r=1, but the second cell's own reference (A2) wins.
    assert_eq!(t.info().rows, 2);
    // The runs are kept for the save, so nothing is reported as lost.
    assert!(
        !b.dropped_on_save().iter().any(|f| f.contains("rich text")),
        "{:?}",
        b.dropped_on_save()
    );
    let runs = t.rich_text(0, 0).expect("rich runs kept");
    assert!(
        runs.contains("<b/>") && runs.contains("xml:space=\"preserve\""),
        "{runs}"
    );
    assert!(
        !runs.contains("ボールド"),
        "phonetic runs are not carried: {runs}"
    );
    assert_eq!(t.rich_text(1, 0), None, "plain strings have none");
}

#[test]
fn sparse_and_out_of_order_cells() {
    let data = r#"<row r="10"><c r="C10"><v>3</v></c><c r="A10"><v>1</v></c></row>
<row r="2"><c><v>20</v></c><c><v>21</v></c><c r="E2"><v>24</v></c><c><v>25</v></c></row>
<row><c><v>30</v></c></row>
<row r="5000" spans="1:2"><c r="B5000"><v>5</v></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    let info = t.info();
    assert_eq!((info.rows, info.cols), (5000, 6));
    assert_eq!(cell(&*t, 9, 0), n(1.0));
    assert_eq!(cell(&*t, 9, 1), Value::Empty);
    assert_eq!(cell(&*t, 9, 2), n(3.0));
    assert_eq!(cell(&*t, 1, 0), n(20.0));
    assert_eq!(cell(&*t, 1, 1), n(21.0));
    assert_eq!(cell(&*t, 1, 4), n(24.0));
    assert_eq!(cell(&*t, 1, 5), n(25.0));
    assert_eq!(
        cell(&*t, 2, 0),
        n(30.0),
        "row without r follows the previous row"
    );
    assert_eq!(cell(&*t, 4999, 1), n(5.0));
    // read clamps rows and pads columns with Empty.
    let mut seen = Vec::new();
    t.read(4998..9999, 0..8, &mut |r, cells| {
        assert_eq!(cells.len(), 8);
        seen.push(r);
    })
    .unwrap();
    assert_eq!(seen, vec![4998, 4999]);
    let mut col = Vec::new();
    t.scan_col(0, 0..20, &Cancel::new(), &mut |r, v| {
        if !matches!(v, vg_core::Raw::Empty) {
            col.push(r)
        }
    })
    .unwrap();
    assert_eq!(col, vec![1, 2, 9]);
    let parts = t.partition(3);
    assert_eq!(parts.first().unwrap().start, 0);
    assert_eq!(parts.last().unwrap().end, 5000);
    assert!(parts.iter().all(|p| p.start % 4096 == 0));
}

#[test]
fn max_row_index_and_limits() {
    let data = r#"<row r="1048576"><c r="XFD1048576"><v>7</v></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    assert_eq!((t.info().rows, t.info().cols), (1_048_576, 16_384));
    assert_eq!(cell(&*t, 1_048_575, 16_383), n(7.0));
    // Malformed or out-of-grid cells are skipped (and reported), not fatal for the sheet.
    for bad in [
        r#"<row r="1048577"><c><v>1</v></c></row><row r="2"><c><v>2</v></c></row>"#,
        r#"<row r="0"><c><v>1</v></c></row><row r="2"><c><v>2</v></c></row>"#,
        r#"<row r="2"><c r="XFE1"><v>1</v></c><c r="A2"><v>2</v></c></row>"#,
        r#"<row r="2"><c r="A0"><v>1</v></c><c r="ZZZZ3"><v>1</v></c><c r="A2"><v>2</v></c></row>"#,
    ] {
        let b = open_all(Book::new().sheet("S", sheet_xml(bad, "")).build());
        let t = sheet0(&b);
        assert!(t.info().rows_exact && t.info().done, "{bad}");
        assert_eq!(grid(&*t), vec![vec![Value::Empty], vec![n(2.0)]], "{bad}");
        assert!(
            b.warnings().iter().any(|w| w.contains("were skipped")),
            "{bad}"
        );
        assert!(b
            .dropped_on_save()
            .contains(&"unreadable cells (skipped while loading) on S".to_string()));
    }
}

#[test]
fn formulas_shared_array_and_xlfn() {
    let data = r#"<row r="1"><c r="A1"><v>1</v></c><c r="B1"><f>_xlfn.XLOOKUP(A1,A:A,A:A)</f><v>1</v></c></row>
<row r="2"><c r="A2"><v>2</v></c><c r="B2"><f t="shared" ref="B2:C4" si="0">A2*2+$A$1</f><v>5</v></c><c r="C2"><f t="shared" si="0"/><v>11</v></c></row>
<row r="3"><c r="B3"><f t="shared" si="0"/><v>1</v></c><c r="C3"><f t="shared" si="0"/><v>3</v></c></row>
<row r="4"><c r="D4"><f t="array" ref="D4:D5">_xlfn._xlws.SORT(A1:A2)</f><v>1</v></c><c r="E4" t="str"><f>"a"&amp;"&lt;"</f><v>a&lt;</v></c><c r="F4"><f>A1+1</f></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    assert_eq!(t.formula(0, 1).as_deref(), Some("XLOOKUP(A1,A:A,A:A)"));
    assert_eq!(t.formula(1, 1).as_deref(), Some("A2*2+$A$1"));
    assert_eq!(t.formula(1, 2).as_deref(), Some("B2*2+$A$1"));
    assert_eq!(t.formula(2, 1).as_deref(), Some("A3*2+$A$1"));
    assert_eq!(t.formula(2, 2).as_deref(), Some("B3*2+$A$1"));
    assert_eq!(t.formula(3, 3).as_deref(), Some("SORT(A1:A2)"));
    assert_eq!(
        t.formula(4, 3),
        None,
        "only the array master stores the text"
    );
    assert_eq!(t.formula(3, 4).as_deref(), Some("\"a\"&\"<\""));
    assert_eq!(t.formula(0, 0), None);
    assert_eq!(cell(&*t, 1, 1), n(5.0), "cached value is the cell value");
    assert_eq!(cell(&*t, 3, 4), text("a<"));
    assert_eq!(t.formula(3, 5).as_deref(), Some("A1+1"));
    assert_eq!(
        cell(&*t, 3, 5),
        Value::Empty,
        "formula without cached value"
    );
}

#[test]
fn styles_and_date_detection() {
    let data = r#"<row r="1"><c r="A1" s="1"><v>43845</v></c><c r="B1" s="2"><v>3</v></c><c r="C1" s="3"><v>1</v></c><c r="D1" s="4"><v>1</v></c><c r="E1" t="s"><v>0</v></c></row>
<row r="2"><c r="A2" s="1"><v>43846</v></c><c r="B2" s="2"><v>4</v></c><c r="C2" s="3"><v>2</v></c><c r="D2" s="4"/><c r="E2" t="b"><v>1</v></c></row>"#;
    let b = open_all(
        Book::new()
            .sheet("S", sheet_xml(data, ""))
            .styles(STYLES)
            .sst(&["<si><t>x</t></si>"])
            .build(),
    );
    let t = sheet0(&b);
    let st = b.styles();
    assert_eq!(st.xf(t.style(0, 0)).numfmt_id, 164);
    assert_eq!(st.custom_code(164), Some("[$-409]d\\-mmm\\-yy;@"));
    assert_eq!(st.xf(t.style(0, 1)).numfmt_id, 165);
    assert!(st.xf(t.style(0, 2)).bold);
    assert_eq!(
        t.style(1, 3),
        t.style(0, 3),
        "styled empty cell keeps its style"
    );
    assert_eq!(t.style(5, 3), 0);
    assert_eq!(t.col_hint(0), ColType::Date, "custom date code");
    assert_eq!(
        t.col_hint(1),
        ColType::Number,
        "quoted 'Total' text is not a date"
    );
    assert_eq!(t.col_hint(2), ColType::Date, "built-in id 14");
    assert_eq!(t.col_hint(4), ColType::Mixed);
    assert_eq!(t.col_hint(9), ColType::Empty);
    assert_eq!(t.info().rows, 2);
}

#[test]
fn workbook_props_names_and_hidden_sheets() {
    let mut book = Book::new()
        .sheet(
            "Visible",
            sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, ""),
        )
        .hidden_sheet("Hid", sheet_xml("", ""), "hidden")
        .hidden_sheet("VeryHid", sheet_xml("", ""), "veryHidden");
    book.workbook_pr = r#"<workbookPr date1904="true"/>"#.into();
    book.calc_pr =
        r#"<calcPr calcId="191029" calcMode="manual" iterate="1" fullCalcOnLoad="1"/>"#.into();
    book.defined_names = r#"<definedNames><definedName name="_xlnm.Print_Area" localSheetId="0">Visible!$A$1:$B$2</definedName><definedName name="Rate">0.05</definedName><definedName name="Fn">_xlfn.CONCAT(Visible!A1,"x")</definedName></definedNames>"#.into();
    let b = open_all(book.build());
    let sheets = b.sheets();
    let meta: Vec<(&str, bool)> = sheets.iter().map(|s| (s.name.as_str(), s.hidden)).collect();
    assert_eq!(
        meta,
        vec![("Visible", false), ("Hid", true), ("VeryHid", true)]
    );
    let p = b.props();
    assert_eq!(p.date_system, DateSystem::Y1904);
    assert!(p.manual_calc && p.iterate && p.full_calc_on_load);
    assert_eq!(b.sheet(0).info().date_system, DateSystem::Y1904);
    let names = b.defined_names();
    assert_eq!(names.len(), 3);
    assert_eq!(names[0].name, "_xlnm.Print_Area");
    assert_eq!(names[0].scope, Some(SheetId(0)));
    assert_eq!(names[0].refers_to, "Visible!$A$1:$B$2");
    assert_eq!(names[1].scope, None);
    assert_eq!(names[2].refers_to, "CONCAT(Visible!A1,\"x\")");
    assert_eq!(b.sheet(1).info().rows, 0);
    // Out-of-range sheet index yields an empty table rather than panicking.
    assert_eq!(b.sheet(42).info().rows, 0);
}

#[test]
fn iso_dates_in_1904_workbook() {
    let mut book = Book::new().sheet(
        "S",
        sheet_xml(r#"<row r="1"><c r="A1" t="d"><v>1904-01-02</v></c><c r="B1" t="d"><v>not a date</v></c></row>"#, ""),
    );
    book.workbook_pr = r#"<workbookPr date1904="1"/>"#.into();
    let b = open_all(book.build());
    assert_eq!(cell(&*b.sheet(0), 0, 0), n(1.0));
    assert_eq!(cell(&*b.sheet(0), 0, 1), text("not a date"));
}

#[test]
fn dropped_features_are_reported() {
    let after = r#"<sheetProtection sheet="1"/><mergeCells count="1"><mergeCell ref="A1:B1"/></mergeCells><conditionalFormatting sqref="A1"><cfRule type="cellIs" priority="1" operator="greaterThan"><formula>1</formula></cfRule></conditionalFormatting><dataValidations count="1"><dataValidation type="list" sqref="A2"><formula1>"a,b"</formula1></dataValidation></dataValidations><drawing r:id="rId1"/>"#;
    let mut book = Book::new()
        .sheet(
            "Data",
            sheet_xml(
                r#"<row r="1" hidden="1"><c r="A1"><v>1</v></c></row>"#,
                after,
            ),
        )
        .sheet(
            "Clean",
            sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, ""),
        );
    let ct = |p: &str, t: &str| format!(r#"<Override PartName="/{p}" ContentType="{t}"/>"#);
    book.extra_overrides = [
        ct(
            "xl/charts/chart1.xml",
            "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
        ),
        ct(
            "xl/charts/chart2.xml",
            "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
        ),
        ct(
            "xl/drawings/drawing1.xml",
            "application/vnd.openxmlformats-officedocument.drawing+xml",
        ),
        ct(
            "xl/pivotTables/pivotTable1.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml",
        ),
        ct(
            "xl/pivotCache/pivotCacheDefinition1.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml",
        ),
        ct(
            "xl/comments1.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml",
        ),
        ct(
            "xl/externalLinks/externalLink1.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml",
        ),
        ct(
            "xl/tables/table1.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml",
        ),
    ]
    .concat();
    for p in [
        "xl/charts/chart1.xml",
        "xl/charts/chart2.xml",
        "xl/drawings/drawing1.xml",
        "xl/pivotTables/pivotTable1.xml",
        "xl/pivotCache/pivotCacheDefinition1.xml",
        "xl/comments1.xml",
        "xl/externalLinks/externalLink1.xml",
        "xl/media/image1.png",
    ] {
        book.extra_parts.push((p.to_string(), b"<x/>".to_vec()));
    }
    // Excel tables are kept, except those fed by a data connection.
    book.extra_parts.push((
        "xl/tables/table1.xml".to_string(),
        br#"<table id="1" name="Q" displayName="Q" ref="A1:B3" tableType="queryTable"><tableColumns count="2"><tableColumn id="1" name="a"/><tableColumn id="2" name="b"/></tableColumns></table>"#.to_vec(),
    ));
    book.sheet_rels.push((
        0,
        format!(r#"<Relationship Id="rId1" Type="{NS_R}/drawing" Target="../drawings/drawing1.xml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/><Relationship Id="rId3" Type="{NS_R}/table" Target="../tables/table1.xml"/>"#),
    ));
    let b = open(book.build()).unwrap();
    let d = b.dropped_on_save();
    for want in [
        "2 charts",
        "1 image",
        "1 pivot table",
        "1 external link",
        "query table 'Q' on Data",
        "comments on Data",
        "sheet protection on Data",
    ] {
        assert!(d.iter().any(|f| f == want), "missing {want:?} in {d:?}");
    }
    assert!(!d.iter().any(|f| f.ends_with("on Clean")), "{d:?}");
    // Hidden rows are carried over by the writer.
    assert!(!d.iter().any(|f| f.starts_with("hidden")), "{d:?}");
    // Merged cells and conditional formatting are carried over by the writer.
    assert!(!d.iter().any(|f| f.starts_with("merged cells")), "{d:?}");
    // Conditional formatting is carried over by the writer, so it is not reported as lost.
    assert!(
        !d.iter().any(|f| f.starts_with("conditional formatting")),
        "{d:?}"
    );
    assert!(b.kept_parts().has_cond_formats(0));
    assert!(!b.kept_parts().has_cond_formats(1));
    // So are data validations.
    assert!(!d.iter().any(|f| f.starts_with("data validation")), "{d:?}");
    assert!(b.kept_parts().has_validations(0));
    assert!(!b.kept_parts().has_validations(1));
    assert!(
        !d.iter().any(|f| f.contains("drawing")),
        "drawing counted via charts: {d:?}"
    );

    // A plain workbook is lossless.
    let b = open_all(Book::new().sheet("S", sheet_xml("", "")).build());
    assert!(b.dropped_on_save().is_empty());
}

#[test]
fn macro_enabled_and_garbage_are_rejected() {
    let mut book = Book::new().sheet("S", sheet_xml("", ""));
    book.main_content_type = Some("application/vnd.ms-excel.sheet.macroEnabled.main+xml".into());
    assert!(matches!(open(book.build()), Err(CoreError::Unsupported(_))));

    let mut ole = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    ole.extend(vec![0u8; 512]);
    assert!(matches!(open(ole), Err(CoreError::Unsupported(_))));
    assert!(matches!(
        open(b"not a zip".to_vec()),
        Err(CoreError::Parse(_))
    ));
    assert!(matches!(open(Vec::new()), Err(CoreError::Parse(_))));
    // A zip without a workbook part.
    let z = zip_parts(&[("hello.txt", b"hi")]);
    assert!(matches!(open(z), Err(CoreError::Parse(_))));
    // Truncated / malformed sheet XML.
    let bad = Book::new()
        .sheet(
            "S",
            r#"<worksheet><sheetData><row r="1"><c r="A1"><v>1</v></c></ro"#.into(),
        )
        .build();
    match open(bad) {
        Err(CoreError::Parse(_)) => {}
        Ok(b) => assert!(b.sheet_table(0).wait_loaded().is_err() || b.sheet(0).info().rows == 1),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn missing_optional_parts_are_tolerated() {
    // No styles, no sharedStrings, no [Content_Types] overrides for the sheet, sheet with r:id
    // that points nowhere.
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/><sheet name="Ghost" sheetId="2" r:id="rId9"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="/xl/worksheets/sheet1.xml"/></Relationships>"#
    );
    let z = zip_parts(&[
        ("xl/workbook.xml", wb.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        (
            "xl/worksheets/sheet1.xml",
            sheet_xml(r#"<row r="1"><c r="A1"><v>9</v></c></row>"#, "").as_bytes(),
        ),
    ]);
    let b = open_all(z);
    assert_eq!(cell(&*b.sheet(0), 0, 0), n(9.0));
    assert_eq!(b.sheet(1).info().rows, 0);
    assert_eq!(b.styles().xfs.len(), 1);
}

#[test]
fn namespace_prefixed_elements() {
    let xml = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData><x:row r="1"><x:c r="A1" t="inlineStr"><x:is><x:t>pfx</x:t></x:is></x:c><x:c r="B1"><x:v>2</x:v></x:c></x:row></x:sheetData></x:worksheet>"#;
    let b = open_all(Book::new().sheet("S", xml.into()).build());
    assert_eq!(grid(&*b.sheet(0)), vec![vec![text("pfx"), n(2.0)]]);
}

#[test]
fn max_cells_is_enforced() {
    let mut data = String::new();
    for r in 1..=10 {
        data.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c><c r="B{r}"><v>{r}</v></c></row>"#
        ));
    }
    let bytes = Book::new().sheet("S", sheet_xml(&data, "")).build();
    let opts = ReadOptions {
        max_cells: Some(19),
        ..Default::default()
    };
    let r = open_workbook_bytes(
        bytes.clone(),
        &opts,
        &Cancel::new(),
        Arc::new(vg_core::NoopNotifier),
    );
    assert!(matches!(r, Err(CoreError::Unsupported(_))));
    let opts = ReadOptions {
        max_cells: Some(20),
        ..Default::default()
    };
    let b = open_workbook_bytes(
        bytes,
        &opts,
        &Cancel::new(),
        Arc::new(vg_core::NoopNotifier),
    )
    .unwrap();
    b.wait_all().unwrap();
    assert_eq!(b.sheet(0).info().rows, 10);
}

#[test]
fn cancel_before_open_and_during_load() {
    let bytes = Book::new().sheet("S", sheet_xml("", "")).build();
    let c = Cancel::new();
    c.cancel();
    let r = open_workbook_bytes(
        bytes,
        &ReadOptions::default(),
        &c,
        Arc::new(vg_core::NoopNotifier),
    );
    assert!(matches!(r, Err(CoreError::Cancelled)));

    // A big second sheet: cancel after open, then its lazy load reports Cancelled.
    let mut data = String::new();
    for r in 1..=20_000 {
        data.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    let bytes = Book::new()
        .sheet("small", sheet_xml("", ""))
        .sheet("big", sheet_xml(&data, ""))
        .build();
    let c = Cancel::new();
    let b = open_workbook_bytes(
        bytes,
        &ReadOptions::default(),
        &c,
        Arc::new(vg_core::NoopNotifier),
    )
    .unwrap();
    c.cancel();
    let t = b.sheet_table(1);
    assert!(matches!(t.wait_loaded(), Err(CoreError::Cancelled)));
    assert!(!t.info().rows_exact, "a cancelled load is incomplete");
    assert!(t.info().done, "a cancelled load has ended");
    assert!(t.load_error().is_some());
    // scan_col honours its own cancel token.
    let c2 = Cancel::new();
    c2.cancel();
    assert!(matches!(
        b.sheet(0).scan_col(0, 0..10, &c2, &mut |_, _| {}),
        Ok(()) | Err(CoreError::Cancelled)
    ));
}

#[test]
fn dropping_the_book_stops_background_loading() {
    let mut data = String::new();
    for r in 1..=200_000u32 {
        data.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    let b = open(Book::new().sheet("S", sheet_xml(&data, "")).build()).unwrap();
    let weak = Arc::downgrade(&b.sheet_table(0));
    drop(b);
    let t0 = std::time::Instant::now();
    while weak.upgrade().is_some() {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(60),
            "loader still running"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

struct CountWakes(AtomicUsize);
impl Notifier for CountWakes {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn progressive_load_grows_rows_and_wakes() {
    let mut data = String::new();
    for r in 1..=50_000u32 {
        data.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c><c r="B{r}" t="inlineStr"><is><t>row {r}</t></is></c></row>"#));
    }
    let bytes = Book::new().sheet("S", sheet_xml(&data, "")).build();
    let wakes = Arc::new(CountWakes(AtomicUsize::new(0)));
    let b = open_workbook_bytes(
        bytes,
        &ReadOptions::default(),
        &Cancel::new(),
        wakes.clone(),
    )
    .unwrap();
    let t = b.sheet_table(0);
    let first = t.info();
    assert!(
        first.rows >= 256,
        "first rows readable at return: {}",
        first.rows
    );
    t.wait_loaded().unwrap();
    let info = t.info();
    assert!(info.rows_exact);
    assert_eq!(info.rows, 50_000);
    assert!(info.progress.fraction() >= 1.0);
    assert!(wakes.0.load(Ordering::Relaxed) >= 1);
    assert_eq!(cell(&*t, 49_999, 1), text("row 50000"));
    assert!(b.memory_bytes() > 0);
    let per_cell = t.memory_bytes() as f64 / 100_000.0;
    assert!(per_cell < 16.0, "{per_cell} bytes per cell");
}

#[test]
fn list_sheets_reads_structure_only() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("b.xlsx");
    std::fs::write(
        &p,
        Book::new()
            .sheet("One", "<<not even xml".into())
            .hidden_sheet("Two", sheet_xml("", ""), "hidden")
            .build(),
    )
    .unwrap();
    let s = vg_xlsx::list_sheets(&p).unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!((s[0].name.as_str(), s[0].hidden), ("One", false));
    assert_eq!((s[1].name.as_str(), s[1].hidden), ("Two", true));
    assert!(vg_xlsx::list_sheets(&dir.path().join("missing.xlsx")).is_err());
}

#[test]
fn zip_bomb_part_is_rejected() {
    // 200 MB of zeros inside one cell value compress to ~200 KB: beyond the ratio guard.
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let base = Book::new().sheet("S", sheet_xml("", "")).build();
    let mut src = zip::ZipArchive::new(std::io::Cursor::new(base)).unwrap();
    for i in 0..src.len() {
        let f = src.by_index(i).unwrap();
        if f.name() == "xl/worksheets/data1.xml" {
            continue;
        }
        z.raw_copy_file(f).unwrap();
    }
    use std::io::Write;
    z.start_file(
        "xl/worksheets/data1.xml",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    z.write_all(br#"<worksheet><sheetData><row r="1"><c r="A1" t="str"><v>"#)
        .unwrap();
    let zeros = vec![b'0'; 1 << 20];
    for _ in 0..200 {
        z.write_all(&zeros).unwrap();
    }
    z.write_all(b"</v></c></row></sheetData></worksheet>")
        .unwrap();
    let bytes = z.finish().unwrap().into_inner();
    assert!(bytes.len() < 2 << 20);
    match open(bytes) {
        Err(CoreError::Io(_)) | Err(CoreError::Parse(_)) => {}
        Ok(b) => assert!(b.sheet_table(0).wait_loaded().is_err()),
        Err(e) => panic!("unexpected {e}"),
    }
}

fn rows_xml(from: u32, to: u32) -> String {
    let mut d = String::new();
    for r in from..=to {
        d.push_str(&format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#));
    }
    d
}

#[test]
fn failed_load_is_incomplete_and_keeps_parsed_rows() {
    // Rows 1..=3000 parse (row 2 has a data table); then the XML breaks (unterminated comment).
    let data = rows_xml(1, 3000).replacen(
        r#"<row r="2">"#,
        r#"<row r="2"><c r="B2"><f t="dataTable" ref="B2:B3" r1="A1"/><v>1</v></c>"#,
        1,
    ) + "<!-- unterminated";
    let b = open(Book::new().sheet("S", sheet_xml(&data, "")).build()).unwrap();
    let t = b.sheet_table(0);
    let r = t.wait_loaded();
    assert!(matches!(r, Err(CoreError::Parse(_))), "{r:?}");
    let info = t.info();
    assert!(!info.rows_exact, "a failed load must not look complete");
    assert!(info.done, "a failed load has ended");
    assert_eq!(
        info.rows, 3000,
        "staged rows are committed before the error"
    );
    assert_eq!(cell(&*t, 2999, 0), n(3000.0));
    let dropped = b.dropped_on_save();
    assert!(
        dropped.iter().any(
            |d| d.starts_with("rows after row 3000 (the sheet failed to load")
                && d.ends_with(" on S")
        ),
        "{dropped:?}"
    );
    // Features seen before the failure are still reported.
    assert!(
        dropped.contains(&"data tables (what-if analysis) on S".to_string()),
        "{dropped:?}"
    );
}

#[test]
fn max_cells_is_reported_as_unsupported() {
    let bytes = Book::new()
        .sheet("S", sheet_xml(&rows_xml(1, 3000), ""))
        .build();
    let opts = |m| ReadOptions {
        max_cells: Some(m),
        ..ReadOptions::default()
    };
    let notify = || Arc::new(vg_core::NoopNotifier);
    // Exceeded while reading the first rows: open itself fails.
    let e = open_workbook_bytes(bytes.clone(), &opts(100), &Cancel::new(), notify()).err();
    assert!(matches!(e, Some(CoreError::Unsupported(_))), "{e:?}");
    // Exceeded later: the sheet ends with Unsupported and never claims to be complete.
    let b = open_workbook_bytes(bytes, &opts(1000), &Cancel::new(), notify()).unwrap();
    let t = b.sheet_table(0);
    assert!(matches!(t.wait_loaded(), Err(CoreError::Unsupported(_))));
    assert!(!t.info().rows_exact);
    assert!(t.info().rows <= 1000);
}

#[test]
fn broken_first_sheet_does_not_hide_other_sheets() {
    let broken = r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><!-- unterminated"#;
    let b = open(
        Book::new()
            .sheet("Bad", sheet_xml(broken, ""))
            .sheet("Good", sheet_xml(&rows_xml(1, 3), ""))
            .build(),
    )
    .unwrap();
    assert!(b.sheet_table(0).wait_loaded().is_err());
    assert!(!b.sheet_table(0).info().rows_exact);
    let good = b.sheet_table(1);
    good.wait_loaded().unwrap();
    assert_eq!(grid(&*good), vec![vec![n(1.0)], vec![n(2.0)], vec![n(3.0)]]);
}

#[test]
fn shared_dependent_before_master_is_resolved() {
    let data = r#"<row r="1"><c r="A1"><v>1</v></c><c r="B1"><f t="shared" si="0"/><v>2</v></c></row>
<row r="2"><c r="A2"><v>2</v></c><c r="B2"><f t="shared" si="0" ref="B1:B2">A2*2</f><v>4</v></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    assert_eq!(t.formula(1, 1).as_deref(), Some("A2*2"));
    assert_eq!(t.formula(0, 1).as_deref(), Some("A1*2"));
    // A dependent whose master never appears is kept as a value, with a warning.
    let data = r#"<row r="1"><c r="B1"><f t="shared" si="7"/><v>2</v></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    assert_eq!(sheet0(&b).formula(0, 1), None);
    assert_eq!(cell(&*sheet0(&b), 0, 1), n(2.0));
    assert!(b
        .warnings()
        .iter()
        .any(|w| w.contains("missing master formula")));
}

#[test]
fn array_formulas_keep_their_range_and_are_not_dropped() {
    let data = r#"<row r="1"><c r="D1"><f t="array" ref="D1:D3">A1:A3*2</f><v>2</v></c></row>"#;
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    assert_eq!(t.formula(0, 3).as_deref(), Some("A1:A3*2"));
    assert_eq!(
        t.array_formula(0, 3),
        Some(ArrayFormula {
            first_row: 0,
            first_col: 3,
            last_row: 2,
            last_col: 3,
            dynamic: false,
        })
    );
    assert_eq!(t.array_formula(1, 3), None);
    assert_eq!(t.array_formula(0, 0), None);
    assert!(b.dropped_on_save().is_empty(), "{:?}", b.dropped_on_save());
}

const METADATA: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xda="http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray"><metadataTypes count="1"><metadataType name="XLDAPR" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1" cellMeta="1"/></metadataTypes><futureMetadata name="XLDAPR" count="2"><bk><extLst><ext uri="{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}"><xda:dynamicArrayProperties fDynamic="0" fCollapsed="0"/></ext></extLst></bk><bk><extLst><ext uri="{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}"><xda:dynamicArrayProperties fDynamic="1" fCollapsed="0"/></ext></extLst></bk></futureMetadata><cellMetadata count="2"><bk><rc t="1" v="0"/></bk><bk><rc t="1" v="1"/></bk></cellMetadata></metadata>"#;

#[test]
fn cm_attribute_marks_dynamic_array_anchors() {
    let data = concat!(
        r#"<row r="1"><c r="A1" cm="2"><f t="array" ref="A1:A3">_xlfn.SEQUENCE(3)</f><v>1</v></c>"#,
        r#"<c r="B1" cm="1"><f t="array" ref="B1:B2">A1:A2</f><v>1</v></c>"#,
        r#"<c r="C1"><f t="array" ref="C1">A1</f><v>1</v></c></row>"#,
        r#"<row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row>"#,
    );
    let mut book = Book::new().sheet("S", sheet_xml(data, ""));
    book.extra_parts
        .push(("xl/metadata.xml".into(), METADATA.as_bytes().to_vec()));
    book.extra_overrides.push_str(r#"<Override PartName="/xl/metadata.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml"/>"#);
    let mut bytes = book.build();
    // Hand-add the workbook relationship by rebuilding the rels part.
    bytes = add_metadata_rel(bytes);
    let b = open_all(bytes);
    let t = sheet0(&b);
    assert_eq!(t.formula(0, 0).as_deref(), Some("SEQUENCE(3)"));
    let a = t.array_formula(0, 0).unwrap();
    assert!(a.dynamic);
    assert_eq!((a.last_row, a.last_col), (2, 0));
    assert!(!t.array_formula(0, 1).unwrap().dynamic, "fDynamic=0");
    assert!(!t.array_formula(0, 2).unwrap().dynamic, "no cm");
    assert!(b.dropped_on_save().is_empty(), "{:?}", b.dropped_on_save());
}

#[test]
fn for_each_formula_expands_shared_formulas_row_major() {
    let data = concat!(
        r#"<row r="1"><c r="B1"><f t="shared" ref="B1:B3" si="0">A1*2</f><v>2</v></c><c r="A1"><v>1</v></c></row>"#,
        r#"<row r="2"><c r="C2"><f>SUM(A1:A2)</f><v>1</v></c><c r="B2"><f t="shared" si="0"/><v>4</v></c></row>"#,
        r#"<row r="3"><c r="B3"><f t="shared" si="0"/><v>6</v></c></row>"#,
    );
    let b = open_all(Book::new().sheet("S", sheet_xml(data, "")).build());
    let t = sheet0(&b);
    let mut got = Vec::new();
    let r = t.for_each_formula(&Cancel::new(), &mut |r, c, f| {
        got.push((r, c, f.to_string()))
    });
    assert!(matches!(r, Some(Ok(()))));
    assert_eq!(
        got,
        vec![
            (0, 1, "A1*2".to_string()),
            (1, 1, "A2*2".to_string()),
            (1, 2, "SUM(A1:A2)".to_string()),
            (2, 1, "A3*2".to_string()),
        ]
    );
    let c = Cancel::new();
    c.cancel();
    let r = t.for_each_formula(&c, &mut |_, _, _| {});
    assert!(matches!(r, Some(Err(CoreError::Cancelled))));
}

#[test]
fn for_each_formula_is_none_while_loading() {
    // A sheet that is still loading reports `None` (callers fall back to probing `formula`).
    let mut data = String::new();
    for r in 1..=200_000u32 {
        data.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}"><f>B{r}</f></c></row>"#
        ));
    }
    let bytes = Book::new()
        .sheet(
            "S",
            sheet_xml("<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>", ""),
        )
        .sheet("T", sheet_xml(&data, ""))
        .build();
    let b = open(bytes).unwrap();
    let t = b.sheet(1);
    if !t.info().done {
        assert!(t
            .for_each_formula(&Cancel::new(), &mut |_, _, _| {})
            .is_none());
    }
    b.wait_all().unwrap();
    let mut n = 0;
    let r = t.for_each_formula(&Cancel::new(), &mut |_, _, _| n += 1);
    assert!(matches!(r, Some(Ok(()))));
    assert_eq!(n, 200_000);
}

#[test]
fn rich_text_runs_are_kept_per_cell_and_bounded() {
    let rich = r#"<si><r><rPr><i/></rPr><t>It</t></r><r><t> is</t></r></si>"#;
    let data = r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="inlineStr"><is><r><rPr><b/></rPr><t>In</t></r><r><t>line</t></r></is></c><c r="D1" t="inlineStr"><is><r><t>no format</t></r></is></c></row>"#;
    let b = open_all(
        Book::new()
            .sheet("S", sheet_xml(data, ""))
            .sst(&[rich, "<si><t>It is</t></si>"])
            .build(),
    );
    let t = sheet0(&b);
    assert_eq!(cell(&*t, 0, 0), text("It is"));
    assert_eq!(cell(&*t, 0, 1), text("It is"));
    // Same text, but only the formatted one has runs.
    assert!(t.has_rich_text());
    assert!(t.rich_text(0, 0).unwrap().contains("<i/>"));
    assert_eq!(t.rich_text(0, 1), None);
    let inline = t.rich_text(0, 2).unwrap();
    assert!(
        inline.contains("<b/>") && inline.contains("<t>In</t>"),
        "{inline}"
    );
    assert_eq!(cell(&*t, 0, 2), text("Inline"));
    // Runs without any formatting are plain text.
    assert_eq!(t.rich_text(0, 3), None);
    assert!(b.dropped_on_save().iter().all(|f| !f.contains("rich")));
}

#[test]
fn oversized_or_too_many_rich_strings_fall_back_to_plain_text_and_are_reported() {
    // One run bigger than the per-run cap.
    let big = "x".repeat(20_000);
    let huge = format!("<si><r><rPr><b/></rPr><t>{big}</t></r></si>");
    let b = open_all(
        Book::new()
            .sheet(
                "S",
                sheet_xml(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#, ""),
            )
            .sst(&[&huge])
            .build(),
    );
    let t = sheet0(&b);
    assert_eq!(cell(&*t, 0, 0), text(&big), "the text itself is kept");
    assert_eq!(t.rich_text(0, 0), None);
    assert!(
        b.dropped_on_save()
            .iter()
            .any(|f| f.starts_with("rich text formatting in 1 cell")),
        "{:?}",
        b.dropped_on_save()
    );
}

#[test]
fn odd_runs_never_break_the_load() {
    let deep = format!(
        "<si><r><rPr><b/></rPr>{}<t>a</t>{}</r></si>",
        "<x>".repeat(200),
        "</x>".repeat(200)
    );
    let many = format!(
        "<si>{}</si>",
        "<r><rPr><b/></rPr><t>a</t></r>".repeat(5_000)
    );
    for item in [
        // Well-formed but not what a run looks like: nested run, run holding a string, depth.
        "<si><r><r><rPr><b/></rPr><t>a</t></r></r></si>",
        "<si><r><rPr><b/></rPr><si><t>a</t></si></r></si>",
        deep.as_str(),
        many.as_str(),
    ] {
        let b = open_all(
            Book::new()
                .sheet(
                    "S",
                    sheet_xml(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#, ""),
                )
                .sst(&[item, "<si><t>after</t></si>"])
                .build(),
        );
        let t = sheet0(&b);
        let _ = t.info();
        if let Some(r) = t.rich_text(0, 0) {
            // Whatever is kept is well formed.
            assert!(r.starts_with("<r>") && r.ends_with("</r>"), "{item}: {r}");
        }
    }
}
