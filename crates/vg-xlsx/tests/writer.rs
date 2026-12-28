//! Writer tests: writer -> reader round trips and raw-XML assertions on the output.
mod common;

use common::*;
use std::cell::Cell;
use vg_core::{
    Cancel, CellXf, CoreError, DateSystem, DefinedName, ErrorKind, HAlign, SheetFeed, SheetId,
    StyleSheet, Value, WorkbookSource,
};
use vg_xlsx::{write_workbook, write_workbook_report, WriteBook, WriteOptions};

fn write(
    feeds: &[&dyn SheetFeed],
    styles: &StyleSheet,
    names: &[DefinedName],
    opts: &WriteOptions,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    let book = WriteBook {
        sheets: feeds,
        styles,
        names,
        tables: &[],
        keep: None,
    };
    write_workbook(&p, &book, opts, &Cancel::new(), &|_| {}).unwrap();
    (dir, p)
}

fn styles() -> StyleSheet {
    StyleSheet {
        custom_numfmts: vec![(170, "yyyy-mm-dd".into()), (171, "0.000".into())],
        xfs: vec![
            CellXf::default(),
            CellXf {
                numfmt_id: 170,
                ..Default::default()
            },
            CellXf {
                numfmt_id: 171,
                bold: true,
                italic: true,
                font_color: Some([255, 0, 0]),
                ..Default::default()
            },
            CellXf {
                fill: Some([0, 128, 255]),
                halign: HAlign::Center,
                wrap: true,
                ..Default::default()
            },
            CellXf {
                numfmt_id: 14,
                ..Default::default()
            },
        ],
        default_font: None,
        ..Default::default()
    }
}

#[test]
fn roundtrip_values_formulas_styles_and_props() {
    let mut f = MemFeed::values("Data", vec![]);
    f.rows = vec![
        vec![
            (n(1.0), None, 0),
            (n(-0.5), None, 2),
            (text("  padded "), None, 3),
            (Value::Bool(true), None, 0),
            (Value::Error(ErrorKind::NA), None, 0),
            (n(43845.0), None, 1),
        ],
        vec![
            (n(3.0), Some("A1*3".into()), 0),
            (text("x"), Some("=XLOOKUP(A1,A:A,C:C)".into()), 0),
            (Value::Bool(false), Some("ISBLANK(Z9)".into()), 0),
            (Value::Error(ErrorKind::Div0), Some("1/0".into()), 0),
            (Value::Empty, Some("NOW()".into()), 4),
            (Value::Empty, None, 3),
        ],
        vec![
            (text("ctrl\u{1}\r\nchars _x000D_ & <tags>"), None, 0),
            (n(0.1 + 0.2), None, 0),
            (n(1e300), None, 0),
            (n(123456789012345.0), None, 0),
            (n(-1.5e-310), None, 0),
            (text("x"), None, 0),
        ],
    ];
    let st = styles();
    let names = vec![
        DefinedName {
            name: "Rate".into(),
            refers_to: "=Data!$A$1".into(),
            scope: None,
            hidden: false,
        },
        DefinedName {
            name: "Local".into(),
            refers_to: "Data!$B$1:$B$2".into(),
            scope: Some(SheetId(0)),
            hidden: false,
        },
        DefinedName {
            name: "Bad".into(),
            refers_to: "1".into(),
            scope: Some(SheetId(7)),
            hidden: false,
        },
    ];
    let opts = WriteOptions {
        date_system: DateSystem::Y1904,
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("rt.xlsx");
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let report = write_workbook_report(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &names,
            tables: &[],
            keep: None,
        },
        &opts,
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    assert_eq!(report.sheets, vec!["Data"]);
    assert_eq!(report.rows, 3);
    assert!(
        report.warnings.iter().any(|w| w.contains("Bad")),
        "{:?}",
        report.warnings
    );

    let b = open_all(std::fs::read(&p).unwrap());
    let t = b.sheet(0);
    let g = grid(&*t);
    for (r, row) in f.rows.iter().enumerate() {
        for (c, (v, _, _)) in row.iter().enumerate() {
            assert_eq!(g[r][c], *v, "cell r{r} c{c}");
        }
    }
    assert_eq!(t.formula(1, 0).as_deref(), Some("A1*3"));
    assert_eq!(t.formula(1, 1).as_deref(), Some("XLOOKUP(A1,A:A,C:C)"));
    assert_eq!(t.formula(1, 4).as_deref(), Some("NOW()"));
    assert_eq!(t.formula(0, 0), None);
    let rs = b.styles();
    let x = |r, c| rs.xf(t.style(r, c));
    let code = |id: u32| rs.custom_code(id).map(str::to_string);
    assert_eq!(code(x(0, 5).numfmt_id).as_deref(), Some("yyyy-mm-dd"));
    let bold = x(0, 1);
    assert!(bold.bold && bold.italic && bold.font_color == Some([255, 0, 0]));
    assert_eq!(code(bold.numfmt_id).as_deref(), Some("0.000"));
    let filled = x(0, 2);
    assert_eq!(
        (filled.fill, filled.halign, filled.wrap),
        (Some([0, 128, 255]), HAlign::Center, true)
    );
    assert_eq!(x(1, 5), filled, "styled empty cell kept");
    assert_eq!(x(1, 4).numfmt_id, 14);
    assert_eq!(t.col_hint(5), vg_core::ColType::Mixed);
    let p2 = b.props();
    assert_eq!(p2.date_system, DateSystem::Y1904);
    assert!(p2.full_calc_on_load);
    let dn = b.defined_names();
    assert_eq!(dn.len(), 2);
    assert_eq!(
        (dn[0].name.as_str(), dn[0].refers_to.as_str(), dn[0].scope),
        ("Rate", "Data!$A$1", None)
    );
    assert_eq!(dn[1].scope, Some(SheetId(0)));
    assert!(b.dropped_on_save().is_empty());
}

#[test]
fn raw_xml_order_and_encoding() {
    let mut f = MemFeed::values("Sheet", vec![]);
    f.header = Some(vec!["Name".into(), " Space".into()]);
    f.widths = vec![Some(20.0), None];
    f.rows = vec![vec![
        (
            n(1.0),
            Some("CONCAT(\"a\",TEXTJOIN(\",\",TRUE,A1:A2))".into()),
            0,
        ),
        (n(2.5), None, 0),
    ]];
    let st = StyleSheet::default();
    let (_d, p) = write(&[&f], &st, &[], &WriteOptions::default());
    let bytes = std::fs::read(&p).unwrap();
    let ws = part(&bytes, "xl/worksheets/sheet1.xml");
    let order = [
        "<dimension",
        "<sheetViews",
        "<sheetFormatPr",
        "<cols",
        "<sheetData",
        "<pageMargins",
    ];
    let pos: Vec<usize> = order
        .iter()
        .map(|t| ws.find(t).unwrap_or_else(|| panic!("{t} in {ws}")))
        .collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "{ws}");
    assert!(ws.contains(r#"<dimension ref="A1:B2"/>"#), "{ws}");
    assert!(ws.contains(r#"state="frozen""#) && ws.contains(r#"ySplit="1""#));
    assert!(ws.contains(r#"<col min="1" max="1" width="20" customWidth="1"/>"#));
    assert!(
        ws.contains("<f>_xlfn.CONCAT(\"a\",_xlfn.TEXTJOIN(\",\",TRUE,A1:A2))</f><v>1</v>"),
        "{ws}"
    );
    assert!(ws.contains(r#"<c r="B2"><v>2.5</v></c>"#));
    assert!(!ws.contains("calcChain"));
    let wb = part(&bytes, "xl/workbook.xml");
    let order = ["<workbookPr", "<bookViews", "<sheets", "<calcPr"];
    let pos: Vec<usize> = order.iter().map(|t| wb.find(t).unwrap()).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "{wb}");
    assert!(wb.contains(r#"fullCalcOnLoad="1""#));
    let sst = part(&bytes, "xl/sharedStrings.xml");
    assert!(sst.contains(r#"count="2" uniqueCount="2""#), "{sst}");
    assert!(sst.contains(r#"<t xml:space="preserve"> Space</t>"#));
    let ct = part(&bytes, "[Content_Types].xml");
    assert!(!ct.contains("calcChain"));
    for p in [
        "xl/styles.xml",
        "_rels/.rels",
        "xl/_rels/workbook.xml.rels",
        "docProps/core.xml",
        "docProps/app.xml",
    ] {
        assert!(!part(&bytes, p).is_empty());
    }
    // Header row is bold and readable as data row 0.
    let b = open_all(bytes);
    let t = b.sheet(0);
    assert_eq!(cell(&*t, 0, 1), text(" Space"));
    assert!(b.styles().xf(t.style(0, 0)).bold);
    assert!(!b.styles().xf(t.style(1, 0)).bold);
}

#[test]
fn shared_strings_are_deduplicated() {
    let rows = (0..100)
        .map(|i| vec![text(if i % 2 == 0 { "even" } else { "odd" })])
        .collect();
    let f = MemFeed::values("S", rows);
    let (_d, p) = write(&[&f], &StyleSheet::default(), &[], &WriteOptions::default());
    let sst = part(&std::fs::read(&p).unwrap(), "xl/sharedStrings.xml");
    assert!(sst.contains(r#"count="100" uniqueCount="2""#), "{sst}");
}

#[test]
fn long_strings_truncated_with_warning() {
    let long = "é".repeat(40_000);
    let f = MemFeed::values("S", vec![vec![text(&long)], vec![n(f64::NAN)]]);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.xlsx");
    let st = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&f];
    let r = write_workbook_report(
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
        r.warnings
            .iter()
            .any(|w| w.contains("S!A1") && w.contains("truncated")),
        "{:?}",
        r.warnings
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("S!A2") && w.contains("#NUM!")),
        "{:?}",
        r.warnings
    );
    let b = open_all(std::fs::read(&p).unwrap());
    match cell(&*b.sheet(0), 0, 0) {
        Value::Text(s) => assert_eq!(s.chars().count(), 32_767),
        v => panic!("{v:?}"),
    }
    assert_eq!(cell(&*b.sheet(0), 1, 0), Value::Error(ErrorKind::Num));
}

#[test]
fn sheet_names_sanitised_and_unique() {
    let a = MemFeed::values("Q1/Q2: [draft]?", vec![vec![n(1.0)]]);
    let b = MemFeed::values("q1_q2_ _draft__", vec![vec![n(2.0)]]);
    let c = MemFeed::values("", vec![vec![n(3.0)]]);
    let d = MemFeed::values(&"L".repeat(40), vec![vec![n(4.0)]]);
    let (_d, p) = write(
        &[&a, &b, &c, &d],
        &StyleSheet::default(),
        &[],
        &WriteOptions::default(),
    );
    let names: Vec<String> = vg_xlsx::list_sheets(&p)
        .unwrap()
        .into_iter()
        .map(|m| m.name)
        .collect();
    assert_eq!(names[0], "Q1_Q2_ _draft__");
    assert_eq!(names[1], "q1_q2_ _draft__ (2)");
    assert_eq!(names[2], "Sheet");
    assert_eq!(names[3], "L".repeat(31));
}

#[test]
fn over_limit_rows_split_or_error() {
    let big = GenFeed {
        name: "Big".into(),
        rows: 1_048_576,
        cols: 1,
        header: true,
    };
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("big.xlsx");
    let st = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&big];
    let wbk = WriteBook {
        sheets: &feeds,
        styles: &st,
        names: &[],
        tables: &[],
        keep: None,
    };
    // Header + 1,048,576 data rows do not fit one sheet.
    let e = write_workbook(&p, &wbk, &WriteOptions::default(), &Cancel::new(), &|_| {});
    assert!(matches!(e, Err(CoreError::Unsupported(_))));
    assert!(!p.exists());

    let opts = WriteOptions {
        split_over_limit: true,
        ..Default::default()
    };
    let last = Cell::new(0.0f32);
    let r = write_workbook_report(&p, &wbk, &opts, &Cancel::new(), &|x| last.set(x)).unwrap();
    assert_eq!(last.get(), 1.0);
    assert_eq!(r.sheets, vec!["Big", "Big (2)"]);
    assert_eq!(r.rows, 1_048_576);
    let b = open_all(std::fs::read(&p).unwrap());
    let s2 = b.sheet(1);
    // The continuation sheet repeats the header, then holds the one remaining row.
    assert_eq!(s2.info().rows, 2);
    assert_eq!(cell(&*s2, 0, 0), text("H0"));
    assert_eq!(cell(&*s2, 1, 0), n(1_048_575.0));
    let s1 = b.sheet(0);
    assert_eq!(s1.info().rows, 1_048_576);
    assert_eq!(cell(&*s1, 1_048_575, 0), n(1_048_574.0));
}

#[test]
fn cancel_leaves_no_files() {
    let big = GenFeed {
        name: "S".into(),
        rows: 200_000,
        cols: 2,
        header: false,
    };
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("c.xlsx");
    std::fs::write(&p, b"previous").unwrap();
    let st = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&big];
    let c = Cancel::new();
    let c2 = c.clone();
    let r = write_workbook(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &[],
            tables: &[],
            keep: None,
        },
        &WriteOptions::default(),
        &c,
        &move |x| {
            if x > 0.0 {
                c2.cancel()
            }
        },
    );
    assert!(matches!(r, Err(CoreError::Cancelled)), "{r:?}");
    assert_eq!(std::fs::read(&p).unwrap(), b"previous", "target untouched");
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    let c = Cancel::new();
    c.cancel();
    let r = write_workbook(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &[],
            tables: &[],
            keep: None,
        },
        &WriteOptions::default(),
        &c,
        &|_| {},
    );
    assert!(matches!(r, Err(CoreError::Cancelled)));
}

#[test]
fn empty_book_and_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("e.xlsx");
    std::fs::write(&p, b"old").unwrap();
    let st = StyleSheet::default();
    write_workbook(
        &p,
        &WriteBook {
            sheets: &[],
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
    let b = open_all(std::fs::read(&p).unwrap());
    assert_eq!(b.sheets().len(), 1);
    assert_eq!(b.sheet(0).info().rows, 0);
    assert!(!dir.path().join("e.xlsx.tmp").exists());
}

fn array_feed(
    rows: Vec<Vec<(Value, Option<String>, u32)>>,
    arrays: Vec<(u64, u32, vg_core::ArrayFormula)>,
) -> MemFeed {
    let mut f = MemFeed::values("S", vec![]);
    f.cols = rows.iter().map(Vec::len).max().unwrap_or(0) as u32;
    f.rows = rows;
    f.arrays = arrays;
    f
}

fn write_one(f: &MemFeed) -> (tempfile::TempDir, std::path::PathBuf) {
    let feeds: [&dyn SheetFeed; 1] = [f];
    write(
        &feeds,
        &StyleSheet::default(),
        &[],
        &WriteOptions::default(),
    )
}

#[test]
fn dynamic_array_roundtrips_and_writes_metadata() {
    let ext = vg_core::ArrayFormula {
        first_row: 0,
        first_col: 0,
        last_row: 2,
        last_col: 0,
        dynamic: true,
    };
    let f = array_feed(
        vec![
            vec![(n(1.0), Some("=SEQUENCE(3)".into()), 0)],
            vec![(n(2.0), None, 0)],
            vec![(n(3.0), None, 0)],
        ],
        vec![(0, 0, ext)],
    );
    let (_d, p) = write_one(&f);
    let bytes = std::fs::read(&p).unwrap();
    let sheet = part(&bytes, "xl/worksheets/sheet1.xml");
    assert!(
        sheet.contains(
            r#"<c r="A1" cm="1"><f t="array" ref="A1:A3">_xlfn.SEQUENCE(3)</f><v>1</v></c>"#
        ),
        "{sheet}"
    );
    assert!(sheet.contains(r#"<c r="A2"><v>2</v></c>"#), "{sheet}");
    let md = part(&bytes, "xl/metadata.xml");
    assert!(md.contains(r#"<metadataType name="XLDAPR""#));
    assert!(md.contains(r#"<futureMetadata name="XLDAPR" count="1"><bk><extLst><ext uri="{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}""#));
    assert!(md.contains(
        r#"<xda:dynamicArrayProperties fDynamic="1" fCollapsed="0"/></ext></extLst></bk>"#
    ));
    assert!(md.contains(r#"<cellMetadata count="1"><bk><rc t="1" v="0"/></bk></cellMetadata>"#));
    let ct = part(&bytes, "[Content_Types].xml");
    assert!(ct.contains(r#"PartName="/xl/metadata.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml""#));
    let rels = part(&bytes, "xl/_rels/workbook.xml.rels");
    assert!(rels.contains("relationships/sheetMetadata\" Target=\"metadata.xml\""));

    let b = open_all(bytes);
    let t = sheet0(&b);
    assert_eq!(t.formula(0, 0).as_deref(), Some("SEQUENCE(3)"));
    assert_eq!(t.array_formula(0, 0), Some(ext));
    assert_eq!(t.array_formula(1, 0), None);
    assert_eq!(t.formula(1, 0), None);
    assert_eq!(cell(&*t, 2, 0), n(3.0));
    assert!(b.dropped_on_save().is_empty());
}

#[test]
fn cse_array_roundtrips_without_metadata() {
    let ext = vg_core::ArrayFormula {
        first_row: 0,
        first_col: 1,
        last_row: 1,
        last_col: 2,
        dynamic: false,
    };
    let f = array_feed(
        vec![
            vec![
                (n(1.0), None, 0),
                (n(2.0), Some("A1:A2*2".into()), 0),
                (n(2.0), None, 0),
            ],
            vec![(n(2.0), None, 0), (n(4.0), None, 0), (n(4.0), None, 0)],
        ],
        vec![(0, 1, ext)],
    );
    let (_d, p) = write_one(&f);
    let bytes = std::fs::read(&p).unwrap();
    let sheet = part(&bytes, "xl/worksheets/sheet1.xml");
    assert!(
        sheet.contains(r#"<c r="B1"><f t="array" ref="B1:C2">A1:A2*2</f><v>2</v></c>"#),
        "{sheet}"
    );
    let z = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    assert!(!z.file_names().any(|n| n == "xl/metadata.xml"));
    assert!(!part(&bytes, "[Content_Types].xml").contains("metadata"));
    let b = open_all(bytes);
    let t = sheet0(&b);
    assert_eq!(t.array_formula(0, 1), Some(ext));
    assert_eq!(t.formula(0, 1).as_deref(), Some("A1:A2*2"));
    assert!(b.dropped_on_save().is_empty());
}

#[test]
fn table_feed_roundtrips_arrays_read_from_a_file() {
    let data = r#"<row r="1"><c r="A1" cm="1"><f t="array" ref="A1:A2">_xlfn.SEQUENCE(2)</f><v>1</v></c><c r="B1"><f t="array" ref="B1:B2">A1:A2</f><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c><c r="B2"><v>2</v></c></row>"#;
    let mut book = Book::new().sheet("S", sheet_xml(data, ""));
    book.extra_parts.push((
        "xl/metadata.xml".into(),
        br#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xda="x"><metadataTypes count="1"><metadataType name="XLDAPR"/></metadataTypes><futureMetadata name="XLDAPR" count="1"><bk><extLst><ext uri="{bdbb8cdc-fa1e-496e-a857-3c3f30c029c3}"><xda:dynamicArrayProperties fDynamic="1"/></ext></extLst></bk></futureMetadata><cellMetadata count="1"><bk><rc t="1" v="0"/></bk></cellMetadata></metadata>"#.to_vec(),
    ));
    book.extra_overrides.push_str(r#"<Override PartName="/xl/metadata.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml"/>"#);
    book.sheet_rels.clear();
    let mut bytes = book.build();
    bytes = add_metadata_rel(bytes);
    let b = open_all(bytes);
    let t = b.sheet(0);
    let tf = vg_xlsx::TableFeed::new(&*t, "S");
    let feeds: [&dyn SheetFeed; 1] = [&tf];
    let (_d, p) = write(
        &feeds,
        &StyleSheet::default(),
        &[],
        &WriteOptions::default(),
    );
    let b2 = open_all(std::fs::read(&p).unwrap());
    let t2 = sheet0(&b2);
    assert!(t2.array_formula(0, 0).unwrap().dynamic);
    assert!(!t2.array_formula(0, 1).unwrap().dynamic);
    assert_eq!(t2.array_formula(0, 1).unwrap().last_row, 1);
    assert_eq!(t2.formula(0, 0).as_deref(), Some("SEQUENCE(2)"));
}

#[test]
fn defined_names_round_trip_with_scope_formula_and_hidden_flag() {
    // A file with workbook- and sheet-scoped names of every kind.
    let mut book = Book::new()
        .sheet(
            "Data",
            sheet_xml(
                r#"<row r="1"><c r="A1"><v>2</v></c><c r="B1"><f>A1*Rate</f><v>0.14</v></c></row>"#,
                "",
            ),
        )
        .sheet("Other Sheet", sheet_xml("", ""));
    book.defined_names = r#"<definedNames><definedName name="_xlnm.Print_Area" localSheetId="0">Data!$A$1:$B$2</definedName><definedName name="Rate">0.07</definedName><definedName name="Sales">Data!$A$1:$A$100</definedName><definedName name="Twice" hidden="1">Data!$A$1*2</definedName><definedName name="Rate" localSheetId="1">'Other Sheet'!$C$1</definedName><definedName name="Pick">_xlfn.XLOOKUP(Data!$A$1,Data!$A:$A,Data!$B:$B)</definedName><definedName name="Esc">"a&lt;b"&amp;Data!$A$1</definedName></definedNames>"#.into();
    let b = open_all(book.build());
    let want = |name: &str, refers_to: &str, scope: Option<u32>, hidden: bool| DefinedName {
        name: name.into(),
        refers_to: refers_to.into(),
        scope: scope.map(SheetId),
        hidden,
    };
    let expected = vec![
        want("_xlnm.Print_Area", "Data!$A$1:$B$2", Some(0), false),
        want("Rate", "0.07", None, false),
        want("Sales", "Data!$A$1:$A$100", None, false),
        want("Twice", "Data!$A$1*2", None, true),
        want("Rate", "'Other Sheet'!$C$1", Some(1), false),
        want(
            "Pick",
            "XLOOKUP(Data!$A$1,Data!$A:$A,Data!$B:$B)",
            None,
            false,
        ),
        want("Esc", "\"a<b\"&Data!$A$1", None, false),
    ];
    assert_eq!(b.defined_names(), expected);
    assert_eq!(b.sheet(0).formula(0, 1).as_deref(), Some("A1*Rate"));

    // Written back unchanged: the same names come back, `_xlfn.` restored in the file.
    let d = MemFeed::values("Data", vec![vec![n(2.0)]]);
    let o = MemFeed::values("Other Sheet", vec![]);
    let feeds: [&dyn SheetFeed; 2] = [&d, &o];
    let (_dir, p) = write(
        &feeds,
        &StyleSheet::default(),
        &b.defined_names(),
        &WriteOptions::default(),
    );
    let bytes = std::fs::read(&p).unwrap();
    let wb = part(&bytes, "xl/workbook.xml");
    assert!(wb.contains("_xlfn.XLOOKUP("), "{wb}");
    assert!(
        wb.contains(r#"<definedName name="Twice" hidden="1">Data!$A$1*2</definedName>"#),
        "{wb}"
    );
    assert!(
        wb.contains(
            r#"<definedName name="Rate" localSheetId="1">'Other Sheet'!$C$1</definedName>"#
        ),
        "{wb}"
    );
    let again = open_all(bytes);
    assert_eq!(again.defined_names(), expected);
}

/// A workbook with the Excel table `Sales` (Data!A1:C4: header, two data rows, totals row;
/// `Total` is a calculated column) and formulas using structured references.
fn table_book() -> Vec<u8> {
    let is = |r: &str, s: &str| format!(r#"<c r="{r}" t="inlineStr"><is><t>{s}</t></is></c>"#);
    let rows = format!(
        r#"<row r="1">{}{}{}<c r="E1"><f>SUM(Sales[Qty])</f><v>3</v></c></row>
<row r="2">{}<c r="B2"><v>1</v></c><c r="C2"><f>Sales[[#This Row],[Qty]]*2</f><v>2</v></c></row>
<row r="3">{}<c r="B3"><v>2</v></c><c r="C3"><f>Sales[[#This Row],[Qty]]*2</f><v>4</v></c></row>
<row r="4">{}<c r="B4"><f>SUBTOTAL(109,Sales[Qty])</f><v>3</v></c></row>"#,
        is("A1", "Item"),
        is("B1", "Qty"),
        is("C1", "Total"),
        is("A2", "a"),
        is("A3", "b"),
        is("A4", "Total"),
    );
    let mut book = Book::new().sheet(
        "Data",
        sheet_xml(
            &rows,
            r#"<tableParts count="1"><tablePart r:id="rId1"/></tableParts>"#,
        ),
    );
    book.sheet_rels.push((
        0,
        format!(r#"<Relationship Id="rId1" Type="{NS_R}/table" Target="../tables/table1.xml"/>"#),
    ));
    book.extra_overrides = r#"<Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/>"#.into();
    book.extra_parts.push((
        "xl/tables/table1.xml".into(),
        format!(
            r#"<table xmlns="{NS}" id="1" name="Table1" displayName="Sales" ref="A1:C4" totalsRowCount="1"><autoFilter ref="A1:C3"/><tableColumns count="3"><tableColumn id="1" name="Item" totalsRowLabel="Total"/><tableColumn id="2" name="Qty" totalsRowFunction="sum"/><tableColumn id="3" name="Total"><calculatedColumnFormula>Sales[[#This Row],[Qty]]*2</calculatedColumnFormula></tableColumn></tableColumns><tableStyleInfo name="TableStyleMedium2" showFirstColumn="0" showLastColumn="0" showRowStripes="1" showColumnStripes="0"/></table>"#
        )
        .into_bytes(),
    ));
    book.build()
}

#[test]
fn excel_tables_round_trip() {
    let b = open_all(table_book());
    let tables = b.tables();
    assert_eq!(tables.len(), 1);
    let t = &tables[0];
    assert_eq!(t.name, "Sales");
    assert_eq!(t.sheet, SheetId(0));
    assert_eq!(
        (t.range.r0, t.range.c0, t.range.r1, t.range.c1),
        (0, 0, 3, 2)
    );
    assert_eq!((t.header_rows, t.totals_rows), (1, 1));
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Item", "Qty", "Total"]);
    assert_eq!(
        t.columns[2].formula.as_deref(),
        Some("Sales[[#This Row],[Qty]]*2")
    );
    assert!(b.dropped_on_save().is_empty(), "{:?}", b.dropped_on_save());
    let s0 = b.sheet(0);
    assert_eq!(
        s0.formula(1, 2).as_deref(),
        Some("Sales[[#This Row],[Qty]]*2")
    );

    // Written back through a feed, with the tables.
    let feed = vg_xlsx::TableFeed::new(&*s0, "Data");
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    let book = WriteBook {
        sheets: &feeds,
        styles: &StyleSheet::default(),
        names: &[],
        tables: &tables,
        keep: None,
    };
    let report =
        write_workbook_report(&p, &book, &WriteOptions::default(), &Cancel::new(), &|_| {})
            .unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let bytes = std::fs::read(&p).unwrap();
    let sheet = part(&bytes, "xl/worksheets/sheet1.xml");
    // `tableParts` is the last element (after pageMargins), referencing the sheet's rels.
    assert!(
        sheet.ends_with(
            "/><tableParts count=\"1\"><tablePart r:id=\"rId1\"/></tableParts></worksheet>"
        ),
        "{sheet}"
    );
    assert!(
        sheet.contains("<f>Sales[[#This Row],[Qty]]*2</f>"),
        "{sheet}"
    );
    let rels = part(&bytes, "xl/worksheets/_rels/sheet1.xml.rels");
    assert!(
        rels.contains("/table\" Target=\"../tables/table1.xml\""),
        "{rels}"
    );
    let ct = part(&bytes, "[Content_Types].xml");
    assert!(
        ct.contains("<Override PartName=\"/xl/tables/table1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml\"/>"),
        "{ct}"
    );
    let back = open_all(bytes);
    assert_eq!(back.tables(), tables);
    assert!(back.dropped_on_save().is_empty());
    let s = back.sheet(0);
    assert_eq!(s.formula(0, 4).as_deref(), Some("SUM(Sales[Qty])"));
    assert_eq!(s.formula(3, 1).as_deref(), Some("SUBTOTAL(109,Sales[Qty])"));
    assert_eq!(cell(&*s, 0, 1), text("Qty"));
}

#[test]
fn table_headers_and_typed_references_are_written_as_excel_needs() {
    // Header cells: one edited (renames the column), one emptied (takes the column name),
    // one number (written as text); duplicates get a suffix.
    let mut feed = MemFeed::values(
        "S",
        vec![
            vec![text("Renamed"), Value::Empty, n(7.0), text("renamed")],
            vec![n(1.0), n(2.0), n(3.0), n(4.0)],
            vec![n(5.0), n(6.0), n(7.0), n(8.0)],
        ],
    );
    // Typed formulas use the shorthand and unqualified forms.
    feed.rows[1][3].1 = Some("[@Renamed]*2".into());
    feed.rows[2][3].1 = Some("Tbl[@[Renamed]]+SUM([Renamed])".into());
    feed.rows[2].push((Value::Empty, Some("Tbl[@]".into()), 0));
    feed.cols = 5;
    let col = |n: &str| vg_core::ListColumn {
        name: n.into(),
        ..Default::default()
    };
    let t = vg_core::ListObject {
        name: "Tbl".into(),
        sheet: SheetId(0),
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 2,
            c1: 3,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: vec![col("A"), col("B"), col("C"), col("D")],
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    // A second table with the same name, and one that does not fit, are dropped.
    let mut dup = t.clone();
    dup.range.c0 = 10;
    dup.range.c1 = 13;
    let mut off = t.clone();
    off.name = "Off".into();
    off.range.r0 = 50;
    off.range.r1 = 52;
    let tables = [t, dup, off];
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    let book = WriteBook {
        sheets: &feeds,
        styles: &StyleSheet::default(),
        names: &[],
        tables: &tables,
        keep: None,
    };
    let report =
        write_workbook_report(&p, &book, &WriteOptions::default(), &Cancel::new(), &|_| {})
            .unwrap();
    // The number and boolean header cells (C1, D1) are written as text: reported.
    assert_eq!(report.warnings.len(), 4, "{:?}", report.warnings);
    assert!(report.warnings[2].contains("S!C1: a table header cell"));
    assert!(report.warnings[3].contains("S!D1: a table header cell"));
    assert!(
        report.warnings[0].contains("'Tbl' dropped"),
        "{:?}",
        report.warnings
    );
    assert!(
        report.warnings[1].contains("'Off' dropped"),
        "{:?}",
        report.warnings
    );
    let bytes = std::fs::read(&p).unwrap();
    let sheet = part(&bytes, "xl/worksheets/sheet1.xml");
    assert!(
        sheet.contains("<f>Tbl[[#This Row],[Renamed]]*2</f>"),
        "{sheet}"
    );
    assert!(
        sheet.contains("<f>Tbl[[#This Row],[Renamed]]+SUM(Tbl[Renamed])</f>"),
        "{sheet}"
    );
    // E3 is outside the table: `Tbl[@]` is only rewritten to the file form.
    assert!(sheet.contains("<f>Tbl[#This Row]</f>"), "{sheet}");
    let back = open_all(bytes);
    let got = back.tables();
    assert_eq!(got.len(), 1);
    let names: Vec<&str> = got[0].columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Renamed", "B", "7", "renamed2"]);
    let s = back.sheet(0);
    assert_eq!(cell(&*s, 0, 1), text("B"));
    assert_eq!(cell(&*s, 0, 2), text("7"));
    assert_eq!(cell(&*s, 0, 3), text("renamed2"));
}

#[test]
fn a_table_named_like_a_defined_name_is_dropped() {
    let feed = MemFeed::values("S", vec![vec![text("A")], vec![n(1.0)]]);
    let t = vg_core::ListObject {
        name: "Rate".into(),
        sheet: SheetId(0),
        range: vg_core::CellRange {
            r0: 0,
            c0: 0,
            r1: 1,
            c1: 0,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: vec![vg_core::ListColumn {
            name: "A".into(),
            ..Default::default()
        }],
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    let names = [DefinedName {
        name: "RATE".into(),
        refers_to: "S!$A$2".into(),
        scope: None,
        hidden: false,
    }];
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.xlsx");
    let book = WriteBook {
        sheets: &feeds,
        styles: &StyleSheet::default(),
        names: &names,
        tables: std::slice::from_ref(&t),
        keep: None,
    };
    let report =
        write_workbook_report(&p, &book, &WriteOptions::default(), &Cancel::new(), &|_| {})
            .unwrap();
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("a defined name has the same name"));
    let bytes = std::fs::read(&p).unwrap();
    assert!(!part(&bytes, "xl/worksheets/sheet1.xml").contains("tableParts"));
}

/// Writes `feeds` with a split at `max_rows` rows per sheet; returns the sheet names written.
fn split_write(feeds: &[&dyn SheetFeed], max_rows: u64) -> (tempfile::TempDir, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("split.xlsx");
    let st = StyleSheet::default();
    let wbk = WriteBook {
        sheets: feeds,
        styles: &st,
        names: &[],
        tables: &[],
        keep: None,
    };
    let opts = WriteOptions {
        split_over_limit: true,
        max_rows,
        ..Default::default()
    };
    let r = write_workbook_report(&p, &wbk, &opts, &Cancel::new(), &|_| {}).unwrap();
    let listed: Vec<String> = vg_xlsx::list_sheets(&p)
        .unwrap()
        .into_iter()
        .map(|m| m.name)
        .collect();
    assert_eq!(listed, r.sheets, "report and workbook agree on the names");
    (dir, listed)
}

#[test]
fn small_limit_splits_and_repeats_the_header() {
    // Limit 5 = header + 4 data rows per sheet: 10 data rows make 4, 4 and 2.
    let f = GenFeed {
        name: "Data".into(),
        rows: 10,
        cols: 2,
        header: true,
    };
    let (dir, names) = split_write(&[&f], 5);
    assert_eq!(names, vec!["Data", "Data (2)", "Data (3)"]);
    let b = open_all(std::fs::read(dir.path().join("split.xlsx")).unwrap());
    for (i, (rows, first)) in [(5, 0.0), (5, 8.0), (3, 16.0)].into_iter().enumerate() {
        let s = b.sheet(i);
        assert_eq!(s.info().rows, rows, "part {i}");
        assert_eq!(cell(&*s, 0, 0), text("H0"), "header repeated on part {i}");
        assert_eq!(cell(&*s, 0, 1), text("H1"));
        assert_eq!(cell(&*s, 1, 0), n(first), "first data row of part {i}");
    }
}

#[test]
fn small_limit_without_header_fills_every_row() {
    let f = GenFeed {
        name: "Data".into(),
        rows: 9,
        cols: 1,
        header: false,
    };
    let (dir, names) = split_write(&[&f], 4);
    assert_eq!(names, vec!["Data", "Data (2)", "Data (3)"]);
    let b = open_all(std::fs::read(dir.path().join("split.xlsx")).unwrap());
    assert_eq!(b.sheet(0).info().rows, 4);
    assert_eq!(b.sheet(1).info().rows, 4);
    assert_eq!(b.sheet(2).info().rows, 1);
    assert_eq!(cell(&*b.sheet(1), 0, 0), n(4.0));
    assert_eq!(cell(&*b.sheet(2), 0, 0), n(8.0));
}

#[test]
fn exactly_one_full_sheet_is_not_split() {
    let f = GenFeed {
        name: "Data".into(),
        rows: 4,
        cols: 1,
        header: true,
    };
    let (_d, names) = split_write(&[&f], 5);
    assert_eq!(names, vec!["Data"]);
}

#[test]
fn split_names_skip_sheets_that_already_have_them() {
    // "Big" needs three parts; "Big (2)" is another sheet of the workbook (any case), so the
    // continuation takes the next free numbers, in sheet order or not.
    let big = GenFeed {
        name: "Big".into(),
        rows: 9,
        cols: 1,
        header: false,
    };
    let other = MemFeed::values("BIG (2)", vec![vec![n(1.0)]]);
    let (_d, names) = split_write(&[&big, &other], 4);
    assert_eq!(names, vec!["Big", "Big (3)", "Big (4)", "BIG (2)"]);
    let (_d, names) = split_write(&[&other, &big], 4);
    assert_eq!(names, vec!["BIG (2)", "Big", "Big (3)", "Big (4)"]);
}

#[test]
fn split_names_stay_within_31_characters() {
    let long = "L".repeat(40);
    let f = GenFeed {
        name: long,
        rows: 30,
        cols: 1,
        header: false,
    };
    // 12 parts: the suffixes " (2)" .. " (9)" and " (10)" .. " (12)" all fit.
    let (_d, names) = split_write(&[&f], 3);
    assert_eq!(names.len(), 10);
    assert_eq!(names[0], "L".repeat(31));
    assert_eq!(names[1], format!("{} (2)", "L".repeat(27)));
    assert_eq!(names[9], format!("{} (10)", "L".repeat(26)));
    assert!(names.iter().all(|n| n.chars().count() <= 31));
    let mut lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    lower.sort();
    lower.dedup();
    assert_eq!(lower.len(), names.len(), "unique");
}

#[test]
fn two_split_sheets_with_the_same_name_stay_unique() {
    let a = GenFeed {
        name: "Data".into(),
        rows: 6,
        cols: 1,
        header: false,
    };
    let b = GenFeed {
        name: "data".into(),
        rows: 6,
        cols: 1,
        header: false,
    };
    // The second is "data (2)" before any part is named, so its parts continue from (3).
    let (_d, names) = split_write(&[&a, &b], 3);
    assert_eq!(names, vec!["Data", "Data (3)", "data (2)", "data (2) (2)"]);
}
