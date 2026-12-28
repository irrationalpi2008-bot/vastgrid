//! Pictures and shapes of an XLSX survive a save and follow their rows and columns.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{NoopNotifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const S0: SheetId = SheetId(0);
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n not really \x00\xff\xfe";
const JPG: &[u8] = b"\xff\xd8\xff\xe0 nor this";

const ROOT: &str = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#;

fn point(tag: &str, col: u32, row: u32) -> String {
    format!("<xdr:{tag}><xdr:col>{col}</xdr:col><xdr:colOff>10</xdr:colOff><xdr:row>{row}</xdr:row><xdr:rowOff>20</xdr:rowOff></xdr:{tag}>")
}

/// A picture over rows `r0..=r1` (0-based) of columns B:C. `extra`: more of its `cNvPr`.
fn pic(id: u32, rid: &str, r0: u32, r1: u32, extra: &str) -> String {
    format!(
        r#"<xdr:twoCellAnchor editAs="twoCell">{}{}<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="{id}" name="P{id}">{extra}</xdr:cNvPr><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip xmlns:r="{NS_R}" r:embed="{rid}"/></xdr:blipFill><xdr:spPr/></xdr:pic><xdr:clientData/></xdr:twoCellAnchor>"#,
        point("from", 1, r0),
        point("to", 2, r1)
    )
}

const FIXED: &str = r#"<xdr:absoluteAnchor><xdr:pos x="5" y="6"/><xdr:ext cx="100" cy="200"/><xdr:sp macro="" textlink=""><xdr:nvSpPr><xdr:cNvPr id="40" name="Fixed"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp><xdr:clientData/></xdr:absoluteAnchor>"#;

/// Every sheet has rows 1 to 8 and the drawing of the same place in `drawings`; all share the
/// relationships `rels`.
fn write_book(path: &Path, drawings: &[String], rels: &str) {
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let (mut types, mut sheets, mut book_rels) = (String::new(), String::new(), String::new());
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    for (i, d) in drawings.iter().enumerate() {
        let n = i + 1;
        types += &format!(
            r#"<Override PartName="/xl/worksheets/sheet{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/drawings/drawing{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/>"#
        );
        sheets += &format!(r#"<sheet name="S{n}" sheetId="{n}" r:id="rId{n}"/>"#);
        book_rels += &format!(
            r#"<Relationship Id="rId{n}" Type="{NS_R}/worksheet" Target="worksheets/sheet{n}.xml"/>"#
        );
        let rows: String = (1..=8)
            .map(|r| format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#))
            .collect();
        parts.push((format!("xl/worksheets/sheet{n}.xml"), format!(r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{rows}</sheetData><drawing r:id="rId1"/></worksheet>"#).into()));
        parts.push((format!("xl/worksheets/_rels/sheet{n}.xml.rels"), format!(r#"<Relationships xmlns="{REL}"><Relationship Id="rId1" Type="{NS_R}/drawing" Target="../drawings/drawing{n}.xml"/></Relationships>"#).into()));
        parts.push((
            format!("xl/drawings/drawing{n}.xml"),
            format!("{ROOT}{d}</xdr:wsDr>").into(),
        ));
        parts.push((
            format!("xl/drawings/_rels/drawing{n}.xml.rels"),
            format!(r#"<Relationships xmlns="{REL}">{rels}</Relationships>"#).into(),
        ));
    }
    parts.push(("[Content_Types].xml".into(), format!(r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Default Extension="jpeg" ContentType="image/jpeg"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>{types}</Types>"#).into()));
    parts.push(("_rels/.rels".into(), format!(r#"<Relationships xmlns="{REL}"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#).into()));
    parts.push((
        "xl/workbook.xml".into(),
        format!(r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets>{sheets}</sheets></workbook>"#)
            .into(),
    ));
    parts.push((
        "xl/_rels/workbook.xml.rels".into(),
        format!(r#"<Relationships xmlns="{REL}">{book_rels}</Relationships>"#).into(),
    ));
    parts.push(("xl/media/image1.png".into(), PNG.into()));
    parts.push(("xl/media/image2.jpeg".into(), JPG.into()));
    for (n, d) in parts {
        z.start_file(n, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(&d).unwrap();
    }
    z.finish().unwrap();
}

fn rels() -> String {
    format!(
        r##"<Relationship Id="rId1" Type="{NS_R}/image" Target="../media/image1.png"/><Relationship Id="rId2" Type="{NS_R}/image" Target="../media/image2.jpeg"/><Relationship Id="rId3" Type="{NS_R}/hyperlink" Target="https://example.com/?a=1&amp;b=2" TargetMode="External"/><Relationship Id="rId4" Type="{NS_R}/hyperlink" Target="#S1!A1"/>"##
    )
}

fn link(rid: &str) -> String {
    format!(r#"<a:hlinkClick xmlns:r="{NS_R}" r:id="{rid}"/>"#)
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    return result;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn open(p: &Path) -> Document {
    let mut doc = Document::open(p, Arc::new(NoopNotifier)).unwrap();
    let start = Instant::now();
    while !(doc.grid(S0).shape().rows_exact && doc.source_formulas_ready()) {
        doc.poll();
        assert!(start.elapsed() < Duration::from_secs(60), "not loaded");
        std::thread::sleep(Duration::from_millis(2));
    }
    doc
}

fn save(doc: &mut Document, out: &Path, scope: SaveScope) {
    let id = doc.save(out, SaveFormat::Xlsx, scope);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

fn part(p: &Path, name: &str) -> Option<Vec<u8>> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut v = Vec::new();
    z.by_name(name).ok()?.read_to_end(&mut v).unwrap();
    Some(v)
}

fn text(p: &Path, name: &str) -> String {
    String::from_utf8(part(p, name).unwrap_or_else(|| panic!("no {name}"))).unwrap()
}

/// The anchors of drawing `n`, without the root element.
fn drawing(p: &Path, n: usize) -> String {
    let x = text(p, &format!("xl/drawings/drawing{n}.xml"));
    let (_, x) = x.split_once(ROOT).expect("the root as in the file");
    x.strip_suffix("</xdr:wsDr>").unwrap().to_string()
}

#[test]
fn a_save_keeps_pictures_and_shapes_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    // The same image twice, and on both sheets; one with a web link; a shape on no cells.
    let one = [
        pic(2, "rId1", 0, 1, ""),
        FIXED.to_string(),
        pic(3, "rId1", 2, 3, &link("rId3")),
    ]
    .concat();
    let two = [pic(2, "rId2", 0, 1, ""), pic(3, "rId1", 2, 3, "")].concat();
    write_book(&a, &[one.clone(), two.clone()], &rels());
    let mut doc = open(&a);
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());
    doc.set_cell(S0, 0, 0, "7").unwrap();
    save(&mut doc, &b, SaveScope::WholeSheet);
    // The next save starts from the file written.
    let c = dir.path().join("c.xlsx");
    let mut doc = open(&b);
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());
    doc.set_cell(S0, 0, 0, "8").unwrap();
    save(&mut doc, &c, SaveScope::WholeSheet);
    for f in [&b, &c] {
        assert_eq!(drawing(f, 1), one);
        assert_eq!(drawing(f, 2), two);
        assert!(text(f, "xl/worksheets/sheet1.xml").contains("<drawing r:id=\"rId1\"/>"));
        assert_eq!(part(f, "xl/media/image1.png").unwrap(), PNG);
        assert_eq!(part(f, "xl/media/image2.jpeg").unwrap(), JPG);
        assert!(part(f, "xl/media/image3.png").is_none(), "written once");
        let r = text(f, "xl/drawings/_rels/drawing1.xml.rels");
        assert!(r.contains("Target=\"../media/image1.png\""), "{r}");
        assert!(
            r.contains("Target=\"https://example.com/?a=1&amp;b=2\" TargetMode=\"External\""),
            "{r}"
        );
        assert!(!r.contains("rId2") && !r.contains("rId4"), "unused: {r}");
        let t = text(f, "[Content_Types].xml");
        assert!(t.contains(r#"<Default Extension="png" ContentType="image/png"/>"#));
        assert!(t.contains(r#"<Default Extension="jpeg" ContentType="image/jpeg"/>"#));
    }
}

#[test]
fn pictures_follow_rows_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let d = [
        pic(2, "rId1", 0, 0, ""),
        pic(3, "rId1", 2, 3, ""),
        pic(4, "rId2", 5, 6, ""),
        FIXED.to_string(),
    ]
    .concat();
    write_book(&a, &[d], &rels());
    let mut doc = open(&a);
    // Rows 3 and 4 go with the picture on them; one inside the last one makes it taller.
    doc.delete_rows(S0, 2, 2).unwrap();
    doc.insert_rows(S0, 4, 1).unwrap();
    doc.insert_cols(S0, 0, 1).unwrap();
    assert_eq!(
        doc.dropped_on_save(),
        ["1 of 4 pictures and shapes on S1 (the rows or columns they were on were deleted)"]
    );
    save(&mut doc, &b, SaveScope::WholeSheet);
    let shift = |s: String| {
        s.replace("<xdr:col>2<", "<xdr:col>3<")
            .replace("<xdr:col>1<", "<xdr:col>2<")
    };
    let want = [
        shift(pic(2, "rId1", 0, 0, "")),
        shift(pic(4, "rId2", 3, 5, "")),
        FIXED.to_string(),
    ]
    .concat();
    assert_eq!(drawing(&b, 1), want);
}

#[test]
fn a_sheet_without_objects_left_has_no_drawing() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a, &[pic(2, "rId1", 2, 3, "")], &rels());
    let mut doc = open(&a);
    // Undone, it is back.
    doc.delete_rows(S0, 2, 2).unwrap();
    assert!(doc.undo());
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());
    doc.delete_rows(S0, 2, 2).unwrap();
    assert_eq!(
        doc.dropped_on_save(),
        ["pictures and shapes on S1 (the rows or columns they were on were deleted)"]
    );
    save(&mut doc, &b, SaveScope::WholeSheet);
    assert!(part(&b, "xl/drawings/drawing1.xml").is_none());
    assert!(part(&b, "xl/media/image1.png").is_none());
    assert!(!text(&b, "xl/worksheets/sheet1.xml").contains("<drawing"));
}

#[test]
fn a_duplicate_has_the_pictures_too() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let d = pic(2, "rId1", 2, 3, "");
    write_book(&a, std::slice::from_ref(&d), &rels());
    let mut doc = open(&a);
    doc.duplicate_sheet(S0).unwrap();
    doc.insert_rows(S0, 0, 1).unwrap();
    save(&mut doc, &b, SaveScope::WholeSheet);
    let mut got = [drawing(&b, 1), drawing(&b, 2)];
    got.sort();
    assert_eq!(got, [d, pic(2, "rId1", 3, 4, "")]);
    assert!(part(&b, "xl/media/image2.png").is_none(), "shared");
}

#[test]
fn what_needs_more_than_images_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    let sp = |attrs: &str| {
        format!(
            r#"<xdr:twoCellAnchor>{}{}<xdr:sp {attrs}><xdr:nvSpPr><xdr:cNvPr id="9" name="B"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp><xdr:clientData/></xdr:twoCellAnchor>"#,
            point("from", 0, 0),
            point("to", 1, 1)
        )
    };
    let kept = sp(r#"macro="[0]!Go" textlink="""#);
    let d = [
        // A relationship that is not there, and a link into the workbook.
        pic(2, "rId77", 0, 1, ""),
        pic(3, "rId1", 0, 1, &link("rId4")),
        sp(r#"macro="" textlink="S1!$A$1""#),
        sp(r#"macro="[1]!Go" textlink="""#),
        kept.clone(),
    ]
    .concat();
    write_book(&a, &[d], &rels());
    let mut doc = open(&a);
    assert_eq!(
        doc.dropped_on_save(),
        ["2 pictures on S1", "2 drawing shapes on S1"]
    );
    doc.set_cell(S0, 0, 0, "7").unwrap();
    save(&mut doc, &b, SaveScope::WholeSheet);
    assert_eq!(drawing(&b, 1), kept);
    assert!(part(&b, "xl/drawings/_rels/drawing1.xml.rels").is_some());
    assert!(part(&b, "xl/media/image1.png").is_none());
}

#[test]
fn a_view_and_a_split_leave_them_out_and_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.xlsx"), dir.path().join("b.xlsx"));
    write_book(&a, &[pic(2, "rId1", 2, 3, "")], &rels());
    let mut doc = open(&a);
    let key = vg_core::SortKey {
        col: 0,
        descending: true,
        kind: vg_core::SortKind::Auto,
    };
    let id = doc.sort(S0, vec![key]);
    wait_job(&mut doc, id);
    assert_eq!(doc.dropped_on_save(), Vec::<String>::new());
    assert_eq!(
        doc.dropped_on_save_as(SaveScope::CurrentView),
        ["pictures and shapes on S1 (they are not part of a sorted or filtered view)"]
    );
    save(&mut doc, &b, SaveScope::CurrentView);
    assert!(part(&b, "xl/drawings/drawing1.xml").is_none());

    let mut doc = open(&a);
    doc.set_cell(S0, 0, 0, "7").unwrap();
    doc.set_xlsx_row_limit(5);
    let said = doc.split_on_save();
    assert!(
        said.iter()
            .any(|l| l.starts_with("S1: pictures and shapes are not saved")),
        "{said:?}"
    );
    save(&mut doc, &b, SaveScope::WholeSheet);
    assert!(part(&b, "xl/drawings/drawing1.xml").is_none());
}
