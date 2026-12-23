//! Comments (legacy notes with VML, threaded comments) and conditional formats follow rows and
//! columns that are inserted or deleted, through save and reopen; an unedited save is still a
//! byte-for-byte copy and a plain cell edit round-trips the threaded comments unchanged.
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const REL_THREADED: &str =
    "http://schemas.microsoft.com/office/2017/10/relationships/threadedComment";
const REL_PERSON: &str = "http://schemas.microsoft.com/office/2017/10/relationships/person";

const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><dxfs count="1"><dxf><font><b/></font></dxf></dxfs></styleSheet>"#;

/// A1 is a plain note, B2 and A3 carry threads (fallback notes with the `tc=` author).
const COMMENTS: &str = r#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>Ann</author><author>tc={11111111-0000-0000-0000-000000000001}</author></authors><commentList><comment ref="A1" authorId="0"><text><t>plain</t></text></comment><comment ref="B2" authorId="1"><text><t>[Threaded comment] b2</t></text></comment><comment ref="A3" authorId="1"><text><t>[Threaded comment] a3</t></text></comment></commentList></comments>"#;
const THREADED: &str = r#"<ThreadedComments xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><threadedComment ref="B2" dT="2024-01-01T10:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000001}"><text>first on b2</text></threadedComment><threadedComment ref="B2" dT="2024-01-01T11:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000002}" parentId="{11111111-0000-0000-0000-000000000001}"><text>reply</text></threadedComment><threadedComment ref="A3" dT="2024-01-02T10:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000003}"><text>on a3</text></threadedComment></ThreadedComments>"#;
const PERSONS: &str = r#"<personList xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><person displayName="Ann" id="{AAAAAAAA-0000-0000-0000-000000000001}" userId="ann" providerId="None"/></personList>"#;

fn shape(id: u32, row: u32, col: u32) -> String {
    format!(
        r##"<v:shape id="_x0000_s{id}" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Anchor>{}, 15, {row}, 2, {}, 15, {}, 16</x:Anchor><x:Row>{row}</x:Row><x:Column>{col}</x:Column></x:ClientData></v:shape>"##,
        col + 1,
        col + 3,
        row + 4
    )
}

fn vml() -> String {
    format!(
        r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel">{}{}{}</xml>"##,
        shape(1025, 0, 0),
        shape(1026, 1, 1),
        shape(1027, 2, 0)
    )
}

/// Sheet "A" (values 1..=4 in A1:A4, B and C empty) with the comments above and `cf`; sheet "B"
/// has the conditional format `cross` (which may mention sheet "A").
const PLAIN: &str = r#"<conditionalFormatting sqref="A1:A4"><cfRule type="expression" dxfId="0" priority="1"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting>"#;
const CROSS: &str = r#"<conditionalFormatting sqref="A1:A4"><cfRule type="expression" dxfId="0" priority="1"><formula>A!$A$1&gt;0</formula></cfRule><cfRule type="expression" dxfId="0" priority="2"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting>"#;

fn write_source(path: &std::path::Path, cf: &str, cross: &str) {
    let rows: String = (1..=4)
        .map(|r| format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#))
        .collect();
    let sheet_a = format!(
        r#"<worksheet xmlns="{NS}" xmlns:r="{NS_R}"><sheetData>{rows}</sheetData>{cf}<legacyDrawing r:id="rId1"/></worksheet>"#
    );
    let sheet_b = format!(
        r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1"><v>9</v></c></row></sheetData>{cross}</worksheet>"#
    );
    let rels_a = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/><Relationship Id="rId3" Type="{REL_THREADED}" Target="../threadedComments/threadedComment1.xml"/></Relationships>"#
    );
    let wb = format!(
        r#"<workbook xmlns="{NS}" xmlns:r="{NS_R}"><sheets><sheet name="A" sheetId="1" r:id="rId1"/><sheet name="B" sheetId="2" r:id="rId2"/></sheets></workbook>"#
    );
    let wb_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{NS_R}/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="{NS_R}/styles" Target="styles.xml"/><Relationship Id="rId4" Type="{REL_PERSON}" Target="persons/person.xml"/></Relationships>"#
    );
    let ct = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/><Override PartName="/xl/threadedComments/threadedComment1.xml" ContentType="application/vnd.ms-excel.threadedcomments+xml"/><Override PartName="/xl/persons/person.xml" ContentType="application/vnd.ms-excel.person+xml"/></Types>"#;
    let root = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{NS_R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", ct.to_string()),
        ("_rels/.rels", root),
        ("xl/workbook.xml", wb),
        ("xl/_rels/workbook.xml.rels", wb_rels),
        ("xl/styles.xml", STYLES.to_string()),
        ("xl/worksheets/sheet1.xml", sheet_a),
        ("xl/worksheets/sheet2.xml", sheet_b),
        ("xl/worksheets/_rels/sheet1.xml.rels", rels_a),
        ("xl/comments1.xml", COMMENTS.to_string()),
        (
            "xl/threadedComments/threadedComment1.xml",
            THREADED.to_string(),
        ),
        ("xl/persons/person.xml", PERSONS.to_string()),
        ("xl/drawings/vmlDrawing1.vml", vml()),
    ] {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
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
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn open_loaded(path: &std::path::Path) -> Document {
    let doc = Document::open(path, noop()).unwrap();
    for s in 0..2 {
        let g = doc.grid(SheetId(s));
        let start = Instant::now();
        while !g.shape().rows_exact {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    doc
}

fn save(doc: &mut Document, out: &std::path::Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    assert!(matches!(wait_job(doc, id), JobResult::Saved(_)));
}

fn part(path: &std::path::Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut s = String::new();
    z.by_name(name)
        .unwrap_or_else(|_| panic!("no part {name}"))
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn has_part(path: &std::path::Path, name: &str) -> bool {
    zip::ZipArchive::new(std::fs::File::open(path).unwrap())
        .unwrap()
        .by_name(name)
        .is_ok()
}

fn refs(xml: &str, tag: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut rest = xml;
    let pat = format!("<{tag} ");
    while let Some(i) = rest.find(&pat) {
        rest = &rest[i..];
        let j = rest.find("ref=\"").unwrap() + 5;
        v.push(rest[j..j + rest[j..].find('"').unwrap()].to_string());
        rest = &rest[1..];
    }
    v
}

/// The `<conditionalFormatting>` blocks of sheet `n` of the file.
fn cf_of(path: &std::path::Path, n: u32) -> String {
    let s = part(path, &format!("xl/worksheets/sheet{n}.xml"));
    let a = s.find("<conditionalFormatting").unwrap_or(0);
    let b = s.rfind("</conditionalFormatting>").map_or(a, |i| i + 24);
    s[a..b].to_string()
}

fn comments_a(p: &std::path::Path) -> Vec<String> {
    refs(&part(p, "xl/comments1.xml"), "comment")
}

fn threads_a(p: &std::path::Path) -> Vec<String> {
    refs(
        &part(p, "xl/threadedComments/threadedComment1.xml"),
        "threadedComment",
    )
}

/// Row and column of every note shape.
fn shapes_a(p: &std::path::Path) -> Vec<(u32, u32)> {
    let v = part(p, "xl/drawings/vmlDrawing1.vml");
    let num = |s: &str, tag: &str| -> u32 {
        let i = s.find(&format!("<x:{tag}>")).unwrap() + tag.len() + 4;
        s[i..i + s[i..].find('<').unwrap()].parse().unwrap()
    };
    v.split("<v:shape ")
        .skip(1)
        .map(|s| (num(s, "Row"), num(s, "Column")))
        .collect()
}

const CF_REL: &str = r#"<conditionalFormatting sqref="B2:B4"><cfRule type="expression" dxfId="0" priority="1"><formula>A2&gt;B2</formula></cfRule></conditionalFormatting>"#;

fn setup(cf: &str) -> (tempfile::TempDir, std::path::PathBuf, Document) {
    setup_with(cf, PLAIN)
}

fn setup_with(cf: &str, cross: &str) -> (tempfile::TempDir, std::path::PathBuf, Document) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.xlsx");
    write_source(&src, cf, cross);
    let doc = open_loaded(&src);
    (dir, src, doc)
}

#[test]
fn unedited_save_with_threaded_comments_is_byte_identical() {
    let (dir, src, mut doc) = setup(CF_REL);
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(std::fs::read(&src).unwrap(), std::fs::read(&out).unwrap());
}

#[test]
fn a_cell_edit_round_trips_threaded_comments_unchanged() {
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.set_cell(SheetId(0), 3, 0, "99").unwrap();
    assert!(doc.dropped_on_save().is_empty());
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(
        part(&out, "xl/threadedComments/threadedComment1.xml"),
        THREADED
    );
    assert_eq!(part(&out, "xl/persons/person.xml"), PERSONS);
    assert_eq!(part(&out, "xl/comments1.xml"), COMMENTS);
    assert!(part(&out, "xl/worksheets/_rels/sheet1.xml.rels").contains(REL_THREADED));
    assert!(part(&out, "xl/_rels/workbook.xml.rels").contains(REL_PERSON));
    // The saved file opens again with the same notes and saves the same way.
    let mut again = open_loaded(&out);
    assert!(again.dropped_on_save().is_empty());
    let out2 = dir.path().join("out2.xlsx");
    save(&mut again, &out2);
    assert_eq!(
        part(&out2, "xl/threadedComments/threadedComment1.xml"),
        THREADED
    );
}

#[test]
fn inserted_rows_move_notes_threads_shapes_and_formats() {
    let (dir, _src, mut doc) = setup(CF_REL);
    // Two rows above row 2 (index 1): A1 stays, B2 -> B4, A3 -> A5.
    doc.insert_rows(SheetId(0), 1, 2).unwrap();
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(comments_a(&out), ["A1", "B4", "A5"]);
    assert_eq!(threads_a(&out), ["B4", "B4", "A5"]);
    assert_eq!(shapes_a(&out), [(0, 0), (3, 1), (4, 0)]);
    // B2:B4 -> B4:B6 and its relative formula (anchored at B2) now reads from row 4.
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B4:B6""#), "{cf}");
    assert!(cf.contains("<formula>A4&gt;B4</formula>"), "{cf}");
    // Reopened: the same, and nothing more is reported.
    let again = open_loaded(&out);
    assert!(again.dropped_on_save().is_empty());
}

#[test]
fn inserting_inside_a_format_grows_it_and_keeps_the_formula() {
    let (dir, _src, mut doc) = setup(CF_REL);
    // A row between rows 3 and 4 (index 3): B2:B4 grows... no: it is after row 4 (index 3),
    // i.e. below the range; insert at index 2 (before row 3), inside it.
    doc.insert_rows(SheetId(0), 2, 1).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B2:B5""#), "{cf}");
    assert!(cf.contains("<formula>A2&gt;B2</formula>"), "{cf}");
    assert_eq!(comments_a(&out), ["A1", "B2", "A4"]);
}

#[test]
fn deleted_rows_remove_their_comments_and_report_them() {
    let (dir, _src, mut doc) = setup(CF_REL);
    // Delete row 3 (index 2): the A3 note and its thread go.
    doc.delete_rows(SheetId(0), 2, 1).unwrap();
    assert_eq!(
        doc.dropped_on_save(),
        ["1 of 3 comments on A (their cells were deleted, or rows or columns moved where they could not be followed)"]
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(comments_a(&out), ["A1", "B2"]);
    assert_eq!(threads_a(&out), ["B2", "B2"]);
    assert_eq!(shapes_a(&out), [(0, 0), (1, 1)]);
    assert!(!part(&out, "xl/comments1.xml").contains("a3"));
    assert!(!part(&out, "xl/threadedComments/threadedComment1.xml").contains("on a3"));
    // B2:B4 shrinks to B2:B3 and keeps its formula.
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B2:B3""#), "{cf}");
    assert!(cf.contains("<formula>A2&gt;B2</formula>"), "{cf}");
}

#[test]
fn inserted_and_deleted_columns_move_comments_and_formats() {
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.insert_cols(SheetId(0), 0, 1).unwrap(); // everything one column to the right
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(comments_a(&out), ["B1", "C2", "B3"]);
    assert_eq!(shapes_a(&out), [(0, 1), (1, 2), (2, 1)]);
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="C2:C4""#), "{cf}");
    assert!(cf.contains("<formula>B2&gt;C2</formula>"), "{cf}");

    // Delete column A of the source: A1 and A3 go, B2 -> A2; the formula's A2 is deleted.
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.delete_cols(SheetId(0), 0, 1).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(comments_a(&out), ["A2"]);
    assert_eq!(threads_a(&out), ["A2", "A2"]);
    assert_eq!(shapes_a(&out), [(1, 0)]);
    let cf = cf_of(&out, 1);
    // The formula read the deleted column A: the rule goes rather than turn into `#REF!`.
    assert!(!cf.contains("#REF!") && !cf.contains("A2&gt;"), "{cf}");
}

#[test]
fn a_rule_is_re_anchored_when_the_top_left_cell_of_its_area_is_deleted() {
    // B2:B1000 with a rule written for B2; row 2 is deleted: B2:B999, same text (it now
    // describes the cell that used to be B3, which is B2 now).
    let cf = r#"<conditionalFormatting sqref="B2:B1000"><cfRule type="expression" dxfId="0" priority="1"><formula>B2&gt;$A$1</formula></cfRule></conditionalFormatting>"#;
    let (dir, _src, mut doc) = setup(cf);
    doc.delete_rows(SheetId(0), 1, 1).unwrap();
    let out = dir.path().join("out.xlsx");
    let d = doc.dropped_on_save();
    assert!(!d.iter().any(|f| f.contains("conditional")), "{d:?}");
    save(&mut doc, &out);
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B2:B999""#), "{cf}");
    assert!(cf.contains("<formula>B2&gt;$A$1</formula>"), "{cf}");

    // Columns: `A2:A5 C2:C5` with a rule for A2, column A deleted: B2:B5 and `B2>0`.
    let cf = r#"<conditionalFormatting sqref="A2:A5 C2:C5"><cfRule type="expression" dxfId="0" priority="1"><formula>A2&gt;0</formula></cfRule></conditionalFormatting>"#;
    let (dir, _src, mut doc) = setup(cf);
    doc.delete_cols(SheetId(0), 0, 1).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B2:B5""#), "{cf}");
    assert!(cf.contains("<formula>B2&gt;0</formula>"), "{cf}");

    // B2:B4 with `A2>B2`, row 2 deleted: B2:B3 and the same text.
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.delete_rows(SheetId(0), 1, 1).unwrap();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let cf = cf_of(&out, 1);
    assert!(cf.contains(r#"sqref="B2:B3""#), "{cf}");
    assert!(cf.contains("<formula>A2&gt;B2</formula>"), "{cf}");
}

#[test]
fn a_rule_that_reads_a_deleted_cell_is_dropped_and_reported() {
    // B5:B10 with `B4<B5`; row 4 (index 3) is deleted: the rule read it.
    let cf = r#"<conditionalFormatting sqref="B5:B10"><cfRule type="expression" dxfId="0" priority="1"><formula>B4&lt;B5</formula></cfRule><cfRule type="expression" dxfId="0" priority="2"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting>"#;
    let (dir, _src, mut doc) = setup(cf);
    doc.delete_rows(SheetId(0), 3, 1).unwrap();
    let d = doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|f| f.starts_with("1 of 2 conditional formatting rules on A (")),
        "{d:?}"
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let cf = cf_of(&out, 1);
    assert!(!cf.contains("#REF!") && !cf.contains("B4&lt;"), "{cf}");
    assert!(
        cf.contains("MOD(ROW(),2)=0") && cf.contains(r#"sqref="B4:B9""#),
        "{cf}"
    );
}

#[test]
fn rules_that_mention_another_sheet_are_dropped_the_others_kept() {
    let cf = r#"<conditionalFormatting sqref="B2:B4"><cfRule type="expression" dxfId="0" priority="1"><formula>B!$A$1&gt;B2</formula></cfRule><cfRule type="expression" dxfId="0" priority="2"><formula>$A2=1</formula></cfRule></conditionalFormatting>"#;
    let (dir, _src, mut doc) = setup_with(cf, CROSS);
    doc.insert_rows(SheetId(0), 0, 1).unwrap();
    let d = doc.dropped_on_save();
    assert!(
        d.iter().any(|f| f
            .starts_with("1 of 2 conditional formatting rules on B (it refers to another sheet")),
        "{d:?}"
    );
    assert!(
        d.iter()
            .any(|f| f.starts_with("1 of 2 conditional formatting rules on A (")),
        "{d:?}"
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let a = cf_of(&out, 1);
    assert!(a.contains("<formula>$A3=1</formula>"), "{a}");
    assert!(!a.contains("B!"), "{a}");
    // Sheet B did not move, but its first rule mentions A, which did: only that rule goes.
    let b = cf_of(&out, 2);
    assert!(b.contains("MOD(ROW(),2)=0") && !b.contains("A!"), "{b}");
}

#[test]
fn deleting_every_commented_row_drops_the_comment_parts() {
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.delete_rows(SheetId(0), 0, 4).unwrap();
    let d = doc.dropped_on_save();
    assert!(d.iter().any(|f| f.starts_with("comments on A (")), "{d:?}");
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    for p in [
        "xl/comments1.xml",
        "xl/threadedComments/threadedComment1.xml",
        "xl/persons/person.xml",
        "xl/drawings/vmlDrawing1.vml",
    ] {
        assert!(!has_part(&out, p), "{p}");
    }
    assert!(open_loaded(&out).dropped_on_save().is_empty());
}

#[test]
fn undo_brings_the_comments_back_where_they_were() {
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.insert_rows(SheetId(0), 0, 3).unwrap();
    doc.undo();
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert_eq!(comments_a(&out), ["A1", "B2", "A3"]);
    assert_eq!(threads_a(&out), ["B2", "B2", "A3"]);
    assert!(cf_of(&out, 1).contains(r#"sqref="B2:B4""#));
}

#[test]
fn a_view_export_carries_none_of_it() {
    let (dir, _src, mut doc) = setup(CF_REL);
    doc.set_cell(SheetId(0), 3, 0, "5").unwrap();
    let out = dir.path().join("view.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::CurrentView);
    assert!(matches!(wait_job(&mut doc, id), JobResult::Saved(_)));
    assert!(!has_part(&out, "xl/comments1.xml"));
    assert!(!has_part(&out, "xl/threadedComments/threadedComment1.xml"));
    assert!(!has_part(&out, "xl/persons/person.xml"));
    let _ = Cancel::new();
}
