//! External workbook links: `xl/externalLinks` parts are read into `ExternalBook`s, carried over
//! byte for byte on save (with relationships and content types), and bounded.
mod common;
use common::*;
use std::io::Read;
use vg_core::{Cancel, ErrorKind, Value, WorkbookSource};
use vg_xlsx::{write_workbook, WriteBook, WriteOptions, XlsxBook};

const CT_LINK: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml";

const LINK1: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:mc="x"><externalBook r:id="rId1"><sheetNames><sheetName val="Sheet1"/><sheetName val="My Sheet"/></sheetNames><definedNames><definedName name="Rate" refersTo="=Sheet1!$A$2"/></definedNames><sheetDataSet><sheetData sheetId="0"><row r="1"><cell r="A1"><v>10</v></cell><cell r="B1" t="str"><v>hi</v></cell></row><row r="2"><cell r="A2"><v>0.25</v></cell></row></sheetData><sheetData sheetId="1"><row r="1"><cell r="A1" t="e"><v>#DIV/0!</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;
const RELS1: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath" Target="file:///C:\data\Book2.xlsx" TargetMode="External"/></Relationships>"#;
const LINK2: &str = r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><externalBook r:id="rId1"><sheetNames><sheetName val="Data"/></sheetNames><sheetDataSet><sheetData sheetId="0"><row r="3"><cell r="C3"><v>5</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;
const RELS2: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath" Target="Other.xlsx" TargetMode="External"/></Relationships>"#;

/// A workbook whose Sheet1 holds formulas reading two links.
fn linked() -> Vec<u8> {
    let mut b = Book::new().sheet(
        "Sheet1",
        sheet_xml(
            r#"<row r="1"><c r="A1"><f>[1]Sheet1!A1*2</f><v>20</v></c><c r="B1"><f>'[1]My Sheet'!A1</f><v>#DIV/0!</v></c><c r="C1"><f>[2]Data!C3+[1]!Rate</f><v>5.25</v></c></row>"#,
            "",
        ),
    );
    b.defined_names = r#"<externalReferences><externalReference r:id="rIdE1"/><externalReference r:id="rIdE2"/></externalReferences>"#.into();
    b.extra_wb_rels = format!(
        r#"<Relationship Id="rIdE1" Type="{NS_R}/externalLink" Target="externalLinks/externalLink1.xml"/><Relationship Id="rIdE2" Type="{NS_R}/externalLink" Target="externalLinks/externalLink2.xml"/>"#
    );
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/externalLinks/externalLink1.xml" ContentType="{CT_LINK}"/><Override PartName="/xl/externalLinks/externalLink2.xml" ContentType="{CT_LINK}"/>"#
    );
    b.extra_parts = vec![
        (
            "xl/externalLinks/externalLink1.xml".into(),
            LINK1.as_bytes().to_vec(),
        ),
        (
            "xl/externalLinks/_rels/externalLink1.xml.rels".into(),
            RELS1.as_bytes().to_vec(),
        ),
        (
            "xl/externalLinks/externalLink2.xml".into(),
            LINK2.as_bytes().to_vec(),
        ),
        (
            "xl/externalLinks/_rels/externalLink2.xml.rels".into(),
            RELS2.as_bytes().to_vec(),
        ),
    ];
    b.build()
}

fn raw(bytes: &[u8], name: &str) -> Option<Vec<u8>> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    let mut f = z.by_name(name).ok()?;
    let mut v = Vec::new();
    f.read_to_end(&mut v).ok()?;
    Some(v)
}

fn part_or_none(bytes: &[u8], name: &str) -> Option<String> {
    raw(bytes, name).map(|b| String::from_utf8_lossy(&b).into_owned())
}

#[test]
fn a_link_without_relationships_gets_a_placeholder_target() {
    let mut b = Book::new().sheet(
        "S",
        sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, ""),
    );
    b.defined_names =
        r#"<externalReferences><externalReference r:id="rIdE1"/></externalReferences>"#.into();
    b.extra_wb_rels = format!(
        r#"<Relationship Id="rIdE1" Type="{NS_R}/externalLink" Target="externalLinks/externalLink1.xml"/>"#
    );
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/externalLinks/externalLink1.xml" ContentType="{CT_LINK}"/>"#
    );
    b.extra_parts = vec![(
        "xl/externalLinks/externalLink1.xml".into(),
        LINK2.as_bytes().to_vec(),
    )];
    let book = open_all(b.build());
    assert!(
        book.warnings().iter().any(|w| w.contains("no target")),
        "{:?}",
        book.warnings()
    );
    let out = rewrite(&book);
    let rels =
        part_or_none(&out, "xl/externalLinks/_rels/externalLink1.xml.rels").expect("rels part");
    assert!(
        rels.contains("Id=\"rId1\"") && rels.contains("TargetMode=\"External\""),
        "{rels}"
    );
}

fn rewrite(book: &XlsxBook) -> Vec<u8> {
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
    let kept = book.kept_parts();
    write_workbook(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &book.styles(),
            names: &[],
            tables: &[],
            keep: Some(&kept),
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::read(&p).unwrap()
}

#[test]
fn links_are_read_with_target_cache_and_names() {
    let b = open_all(linked());
    let books = b.external_books();
    assert_eq!(books.len(), 2);
    assert_eq!(books[0].target, "file:///C:\\data\\Book2.xlsx");
    assert_eq!(
        (books[0].file_name(), books[0].dir()),
        ("Book2.xlsx", "C:\\data\\")
    );
    assert_eq!((books[1].file_name(), books[1].dir()), ("Other.xlsx", ""));
    assert_eq!(books[0].sheets[0].name, "Sheet1");
    assert!(books[0].sheets[0]
        .cells
        .contains(&(0, 0, Value::Number(10.0))));
    assert!(books[0].sheets[0]
        .cells
        .contains(&(0, 1, Value::Text("hi".into()))));
    assert!(books[0].sheets[1]
        .cells
        .contains(&(0, 0, Value::Error(ErrorKind::Div0))));
    assert_eq!(books[0].names[0].name, "Rate");
    assert_eq!(books[0].names[0].refers_to, "Sheet1!$A$2");
    assert_eq!(books[1].sheets[0].cells, vec![(2, 2, Value::Number(5.0))]);
    // Formulas keep the `[n]` form as stored.
    let t = sheet0(&b);
    assert_eq!(t.formula(0, 0).as_deref(), Some("[1]Sheet1!A1*2"));
    assert_eq!(t.formula(0, 1).as_deref(), Some("'[1]My Sheet'!A1"));
    assert_eq!(t.formula(0, 2).as_deref(), Some("[2]Data!C3+[1]!Rate"));
    // Carried over, so not reported as lost.
    assert!(
        !b.dropped_on_save().iter().any(|d| d.contains("external")),
        "{:?}",
        b.dropped_on_save()
    );
}

#[test]
fn save_keeps_parts_rels_and_content_types_byte_identical() {
    let b = open_all(linked());
    let out = rewrite(&b);
    for (i, (xml, rels)) in [(LINK1, RELS1), (LINK2, RELS2)].iter().enumerate() {
        let n = i + 1;
        assert_eq!(
            raw(&out, &format!("xl/externalLinks/externalLink{n}.xml")).as_deref(),
            Some(xml.as_bytes()),
            "link {n}"
        );
        assert_eq!(
            raw(
                &out,
                &format!("xl/externalLinks/_rels/externalLink{n}.xml.rels")
            )
            .as_deref(),
            Some(rels.as_bytes()),
            "rels {n}"
        );
    }
    let wb = part(&out, "xl/workbook.xml");
    let sheets_end = wb.find("</sheets>").unwrap();
    let refs = wb.find("<externalReferences>").expect("externalReferences");
    assert!(refs > sheets_end, "after <sheets>: {wb}");
    assert_eq!(wb.matches("<externalReference ").count(), 2);
    let ct = part(&out, "[Content_Types].xml");
    for n in [1, 2] {
        assert!(
            ct.contains(&format!(
                r#"<Override PartName="/xl/externalLinks/externalLink{n}.xml" ContentType="{CT_LINK}"/>"#
            )),
            "{ct}"
        );
    }
    let rels = part(&out, "xl/_rels/workbook.xml.rels");
    assert_eq!(rels.matches("/externalLink\"").count(), 2, "{rels}");
    // Formulas are written back in the `[n]` form.
    let s1 = part(&out, "xl/worksheets/sheet1.xml");
    assert!(s1.contains("<f>[1]Sheet1!A1*2</f>"), "{s1}");
    assert!(
        s1.contains("<f>&apos;[1]My Sheet&apos;!A1</f>") || s1.contains("<f>'[1]My Sheet'!A1</f>"),
        "{s1}"
    );
    assert!(s1.contains("[2]Data!C3+[1]!Rate"), "{s1}");

    // And the saved file reads back the same, a second save changing nothing.
    let again = open_all(out.clone());
    assert_eq!(again.external_books(), b.external_books());
    let out2 = rewrite(&again);
    for n in [1, 2] {
        let name = format!("xl/externalLinks/externalLink{n}.xml");
        assert_eq!(raw(&out, &name), raw(&out2, &name));
    }
}

#[test]
fn without_kept_parts_nothing_is_written() {
    let b = open_all(linked());
    let metas = b.sheets();
    let t = b.sheet(0);
    let f = vg_xlsx::TableFeed::new(&*t, metas[0].name.clone());
    let refs: Vec<&dyn vg_core::SheetFeed> = vec![&f];
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("o.xlsx");
    write_workbook(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &b.styles(),
            names: &[],
            tables: &[],
            keep: None,
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let out = std::fs::read(&p).unwrap();
    assert!(raw(&out, "xl/externalLinks/externalLink1.xml").is_none());
    assert!(!part(&out, "xl/workbook.xml").contains("externalReferences"));
}

#[test]
fn hostile_links_are_bounded_and_never_fail_the_open() {
    // Garbage parts, a missing part, a relationship pointing at a traversal path and an
    // absurd number of cells: the book still opens, the target is only text.
    let mut b = Book::new().sheet(
        "S",
        sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, ""),
    );
    b.defined_names = r#"<externalReferences><externalReference r:id="rIdE1"/><externalReference r:id="rIdE2"/><externalReference r:id="rIdMissing"/></externalReferences>"#.into();
    b.extra_wb_rels = format!(
        r#"<Relationship Id="rIdE1" Type="{NS_R}/externalLink" Target="externalLinks/externalLink1.xml"/><Relationship Id="rIdE2" Type="{NS_R}/externalLink" Target="externalLinks/nothere.xml"/>"#
    );
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/externalLinks/externalLink1.xml" ContentType="{CT_LINK}"/>"#
    );
    let mut big = String::from(
        r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="x"><externalBook r:id="rId1"><sheetNames><sheetName val="S"/></sheetNames><sheetDataSet><sheetData sheetId="0">"#,
    );
    for r in 1..=2000 {
        big.push_str(&format!(
            r#"<row r="{r}"><cell r="A{r}"><v>{r}</v></cell></row>"#
        ));
    }
    big.push_str("</sheetData></sheetDataSet></externalBook></externalLink>");
    b.extra_parts = vec![
        ("xl/externalLinks/externalLink1.xml".into(), big.into_bytes()),
        (
            "xl/externalLinks/_rels/externalLink1.xml.rels".into(),
            br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="x" Target="../../../../etc/passwd" TargetMode="External"/></Relationships>"#.to_vec(),
        ),
    ];
    let book = open_all(b.build());
    let books = book.external_books();
    assert_eq!(books.len(), 3, "positions are kept so `[n]` stays right");
    assert_eq!(books[0].sheets[0].cells.len(), 2000);
    assert_eq!(books[0].file_name(), "passwd");
    assert!(books[1].sheets.is_empty() && books[2].sheets.is_empty());
    assert!(
        book.warnings()
            .iter()
            .any(|w| w.contains("external link 2")),
        "{:?}",
        book.warnings()
    );
    // Saving still works and keeps the numbering (stand-in parts for the unreadable links).
    let out = rewrite(&book);
    assert_eq!(
        part(&out, "xl/workbook.xml")
            .matches("<externalReference ")
            .count(),
        3
    );
}

#[test]
fn three_d_references_into_a_link_round_trip() {
    let mut b = Book::new().sheet(
        "Sheet1",
        sheet_xml(
            r#"<row r="1"><c r="A1"><f>SUM('[1]Sheet1:My Sheet'!A1:B1)</f><v>10</v></c><c r="B1"><f>SUM([1]Sheet1:Sheet1!A1)</f><v>10</v></c></row>"#,
            "",
        ),
    );
    b.defined_names =
        r#"<externalReferences><externalReference r:id="rIdE1"/></externalReferences>"#.into();
    b.extra_wb_rels = format!(
        r#"<Relationship Id="rIdE1" Type="{NS_R}/externalLink" Target="externalLinks/externalLink1.xml"/>"#
    );
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/externalLinks/externalLink1.xml" ContentType="{CT_LINK}"/>"#
    );
    b.extra_parts = vec![
        (
            "xl/externalLinks/externalLink1.xml".into(),
            LINK1.as_bytes().to_vec(),
        ),
        (
            "xl/externalLinks/_rels/externalLink1.xml.rels".into(),
            RELS1.as_bytes().to_vec(),
        ),
    ];
    let book = open_all(b.build());
    let t = sheet0(&book);
    // The formula text is kept as the file stores it.
    assert_eq!(
        t.formula(0, 0).as_deref(),
        Some("SUM('[1]Sheet1:My Sheet'!A1:B1)")
    );
    assert_eq!(t.formula(0, 1).as_deref(), Some("SUM([1]Sheet1:Sheet1!A1)"));
    let out = rewrite(&book);
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains("SUM('[1]Sheet1:My Sheet'!A1:B1)"), "{sheet}");
    assert!(sheet.contains("SUM([1]Sheet1:Sheet1!A1)"), "{sheet}");
    assert_eq!(
        raw(&out, "xl/externalLinks/externalLink1.xml").as_deref(),
        Some(LINK1.as_bytes())
    );
}
