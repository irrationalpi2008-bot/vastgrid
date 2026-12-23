//! Comments (legacy and threaded) and conditional formats follow inserted/deleted rows and
//! columns when the caller remaps a sheet's kept parts, and threaded comments round-trip through
//! the writer with their persons part.
mod common;
use common::*;
use std::sync::Arc;
use vg_core::{Cancel, WorkbookSource};
use vg_xlsx::{
    write_workbook, AxisRemap, FormulaEdit, KeptParts, Rect, WriteBook, WriteOptions, XlsxBook,
};

const CT_COMMENTS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml";
const CT_VML: &str = "application/vnd.openxmlformats-officedocument.vmlDrawing";
const CT_THREADED: &str = "application/vnd.ms-excel.threadedcomments+xml";
const CT_PERSON: &str = "application/vnd.ms-excel.person+xml";
const REL_THREADED: &str =
    "http://schemas.microsoft.com/office/2017/10/relationships/threadedComment";
const REL_PERSON: &str = "http://schemas.microsoft.com/office/2017/10/relationships/person";

const STYLES: &str = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><dxfs count="1"><dxf><font><b/></font></dxf></dxfs></styleSheet>"#;

/// Notes on A1, A3 and B2; A3 and B2 are threaded (their fallback notes carry the `tc=` author).
const COMMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>Ann</author><author>tc={11111111-0000-0000-0000-000000000001}</author></authors><commentList><comment ref="A1" authorId="0"><text><t>plain</t></text></comment><comment ref="B2" authorId="1"><text><t>[Threaded comment] b2</t></text></comment><comment ref="A3" authorId="1"><text><t>[Threaded comment] a3</t></text></comment></commentList></comments>"#;

const THREADED: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><ThreadedComments xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><threadedComment ref="B2" dT="2024-01-01T10:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000001}"><text>first on b2</text></threadedComment><threadedComment ref="B2" dT="2024-01-01T11:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000002}" parentId="{11111111-0000-0000-0000-000000000001}"><text>reply</text></threadedComment><threadedComment ref="A3" dT="2024-01-02T10:00:00.00" personId="{AAAAAAAA-0000-0000-0000-000000000001}" id="{11111111-0000-0000-0000-000000000003}"><text>on a3</text></threadedComment></ThreadedComments>"#;

const PERSONS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><personList xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><person displayName="Ann" id="{AAAAAAAA-0000-0000-0000-000000000001}" userId="ann" providerId="None"/></personList>"#;

fn shape(id: u32, row: u32, col: u32) -> String {
    format!(
        r##"<v:shape id="_x0000_s{id}" type="#_x0000_t202" style="position:absolute;visibility:hidden"><x:ClientData ObjectType="Note"><x:MoveWithCells/><x:SizeWithCells/><x:Anchor>{}, 15, {}, 2, {}, 15, {}, 16</x:Anchor><x:AutoFill>False</x:AutoFill><x:Row>{row}</x:Row><x:Column>{col}</x:Column></x:ClientData></v:shape>"##,
        col + 1,
        row,
        col + 3,
        row + 4
    )
}

fn vml() -> String {
    format!(
        r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shapetype id="_x0000_t202" coordsize="21600,21600" o:spt="202"><v:path gradientshapeok="t" o:connecttype="rect"/></v:shapetype>{}{}{}</xml>"##,
        shape(1025, 0, 0),
        shape(1026, 1, 1),
        shape(1027, 2, 0)
    )
}

const GRID: &str = r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row><row r="3"><c r="A3"><v>3</v></c></row><row r="4"><c r="A4"><v>4</v></c></row>"#;

/// One sheet "Data" with the three comments (two threaded when `threaded`), plus `cf`.
fn book(threaded: bool, cf: &str) -> Vec<u8> {
    let mut b = Book::new()
        .sheet(
            "Data",
            sheet_xml(GRID, &format!(r#"{cf}<legacyDrawing r:id="rId1"/>"#)),
        )
        .styles(STYLES);
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/comments1.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/vmlDrawing1.vml" ContentType="{CT_VML}"/>"#
    );
    b.extra_parts
        .push(("xl/comments1.xml".into(), COMMENTS.as_bytes().to_vec()));
    b.extra_parts
        .push(("xl/drawings/vmlDrawing1.vml".into(), vml().into_bytes()));
    let mut rels = format!(
        r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/>"#
    );
    if threaded {
        b.extra_overrides.push_str(&format!(
            r#"<Override PartName="/xl/threadedComments/threadedComment1.xml" ContentType="{CT_THREADED}"/><Override PartName="/xl/persons/person.xml" ContentType="{CT_PERSON}"/>"#
        ));
        b.extra_parts.push((
            "xl/threadedComments/threadedComment1.xml".into(),
            THREADED.as_bytes().to_vec(),
        ));
        b.extra_parts
            .push(("xl/persons/person.xml".into(), PERSONS.as_bytes().to_vec()));
        rels.push_str(&format!(
            r#"<Relationship Id="rId3" Type="{REL_THREADED}" Target="../threadedComments/threadedComment1.xml"/>"#
        ));
        b.extra_wb_rels =
            format!(r#"<Relationship Id="rIdP" Type="{REL_PERSON}" Target="persons/person.xml"/>"#);
    }
    b.sheet_rels.push((0, rels));
    b.build()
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

fn has_part(bytes: &[u8], name: &str) -> bool {
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .unwrap()
        .by_name(name)
        .is_ok()
}

/// One structural edit of rows or columns, as the document would report it.
struct Edit {
    rows: bool,
    insert: bool,
    at: u32,
    n: u32,
    /// What `formula` answers, if anything.
    formula: Option<(&'static str, FormulaEdit)>,
}

impl Edit {
    fn new(rows: bool, insert: bool, at: u32, n: u32) -> Edit {
        Edit {
            rows,
            insert,
            at,
            n,
            formula: None,
        }
    }
    fn span(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        let (at, n) = (self.at, self.n);
        if self.insert {
            let f = |x: u32| if x >= at { x + n } else { x };
            return Some((f(lo), f(hi)));
        }
        let end = at + n - 1;
        if lo >= at && hi <= end {
            return None;
        }
        let a = if lo < at {
            lo
        } else if lo <= end {
            at
        } else {
            lo - n
        };
        let b = if hi < at {
            hi
        } else if hi <= end {
            at - 1
        } else {
            hi - n
        };
        Some((a, b))
    }
}

impl AxisRemap for Edit {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        if self.rows {
            self.span(lo, hi)
        } else {
            Some((lo, hi))
        }
    }
    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        if self.rows {
            Some((lo, hi))
        } else {
            self.span(lo, hi)
        }
    }
    fn formula(&self, text: &str, _d_row: i64, _d_col: i64) -> FormulaEdit {
        match &self.formula {
            Some((t, e)) if *t == text => e.clone(),
            _ => FormulaEdit::Unsupported,
        }
    }
}

fn moved(bytes: Vec<u8>, e: &Edit) -> (XlsxBook, Vec<u8>, Arc<KeptParts>) {
    let b = open_all(bytes);
    let k = b.kept_parts();
    let moved = k.remap_sheet(0, e, 1_048_576, 16_384);
    let out = rewrite(&b, &moved);
    (b, out, k)
}

fn refs_of(xml: &str, tag: &str) -> Vec<String> {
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

#[test]
fn threaded_comments_round_trip_unchanged_with_their_parts() {
    let b = open_all(book(true, ""));
    let k = b.kept_parts();
    assert!(k.has_comments(0));
    assert!(k.sheets[0].comments.as_ref().unwrap().threaded.is_some());
    assert!(k.persons.is_some());
    // They are carried over, so not reported.
    let d = b.dropped_on_save();
    assert!(
        !d.iter().any(|f| f.contains("comments")),
        "nothing is lost: {d:?}"
    );
    let out = rewrite(&b, &k);
    assert_eq!(
        part(&out, "xl/threadedComments/threadedComment1.xml"),
        THREADED
    );
    assert_eq!(part(&out, "xl/persons/person.xml"), PERSONS);
    assert_eq!(part(&out, "xl/comments1.xml"), COMMENTS);
    let ct = part(&out, "[Content_Types].xml");
    assert!(ct.contains(CT_THREADED) && ct.contains(CT_PERSON), "{ct}");
    let wr = part(&out, "xl/_rels/workbook.xml.rels");
    assert!(
        wr.contains(REL_PERSON) && wr.contains("persons/person.xml"),
        "{wr}"
    );
    let sr = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    assert!(sr.contains(REL_THREADED) && sr.contains("rId3"), "{sr}");
    // A second read finds everything again, and a second write is the same.
    let again = open_all(out.clone());
    let k2 = again.kept_parts();
    assert!(k2.sheets[0].comments.as_ref().unwrap().threaded.is_some() && k2.persons.is_some());
    assert_same_parts(&rewrite(&again, &k2), &out);
}

#[test]
fn threaded_comments_without_persons_are_not_kept_and_are_reported() {
    let mut bytes = book(true, "");
    // Drop the workbook relationship to the persons part.
    let b = {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..z.len() {
            use std::io::Read;
            let mut f = z.by_index(i).unwrap();
            let mut d = Vec::new();
            f.read_to_end(&mut d).unwrap();
            if f.name() == "xl/_rels/workbook.xml.rels" {
                let s = String::from_utf8(d).unwrap();
                let i = s.find("<Relationship Id=\"rIdP\"").unwrap();
                let j = i + s[i..].find("/>").unwrap() + 2;
                d = format!("{}{}", &s[..i], &s[j..]).into_bytes();
            }
            parts.push((f.name().to_string(), d));
        }
        let refs: Vec<(&str, &[u8])> = parts
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        bytes = zip_parts(&refs);
        open_all(bytes)
    };
    assert!(!b.kept_parts().has_comments(0));
    assert!(b
        .dropped_on_save()
        .iter()
        .any(|f| f == "threaded comments on Data"));
}

#[test]
fn inserted_rows_move_comments_threads_and_note_shapes() {
    // Two rows before row 2: A1 stays, B2 -> B4, A3 -> A5.
    let (_, out, _) = moved(book(true, ""), &Edit::new(true, true, 1, 2));
    let c = part(&out, "xl/comments1.xml");
    assert_eq!(refs_of(&c, "comment"), ["A1", "B4", "A5"], "{c}");
    let t = part(&out, "xl/threadedComments/threadedComment1.xml");
    assert_eq!(refs_of(&t, "threadedComment"), ["B4", "B4", "A5"], "{t}");
    // Everything else of the parts is untouched.
    assert_eq!(
        c.replace("\"B4\"", "\"B2\"").replace("\"A5\"", "\"A3\""),
        COMMENTS
    );
    let v = part(&out, "xl/drawings/vmlDrawing1.vml");
    assert!(v.contains("<x:Row>0</x:Row><x:Column>0</x:Column>"), "{v}");
    assert!(v.contains("<x:Row>3</x:Row><x:Column>1</x:Column>"), "{v}");
    assert!(v.contains("<x:Row>4</x:Row><x:Column>0</x:Column>"), "{v}");
    // The anchor box keeps its place relative to the cell (B2's was 2, 15, 1, 2, 4, 15, 5, 16).
    assert!(
        v.contains("<x:Anchor>2, 15, 3, 2, 4, 15, 7, 16</x:Anchor>"),
        "{v}"
    );
    assert!(
        v.contains("<x:Anchor>1, 15, 0, 2, 3, 15, 4, 16</x:Anchor>"),
        "{v}"
    );
    // The persons part came along, and the file reads back with the new refs.
    assert!(has_part(&out, "xl/persons/person.xml"));
    let k = open_all(out).kept_parts();
    assert_eq!(k.comment_count(0), 3);
    assert!(k.sheets[0].comments.as_ref().unwrap().threaded.is_some());
}

#[test]
fn deleted_cells_lose_their_comments_everywhere() {
    // Delete row 3 (index 2): A3's note, thread and note shape go; the rest stays.
    let (_, out, before) = moved(book(true, ""), &Edit::new(true, false, 2, 1));
    assert_eq!(before.comment_count(0), 3);
    let c = part(&out, "xl/comments1.xml");
    assert_eq!(refs_of(&c, "comment"), ["A1", "B2"], "{c}");
    assert!(!c.contains("a3"), "{c}");
    let t = part(&out, "xl/threadedComments/threadedComment1.xml");
    assert_eq!(refs_of(&t, "threadedComment"), ["B2", "B2"], "{t}");
    assert!(!t.contains("on a3"));
    let v = part(&out, "xl/drawings/vmlDrawing1.vml");
    assert_eq!(v.matches("ObjectType=\"Note\"").count(), 2, "{v}");
    assert!(!v.contains("<x:Row>2</x:Row>"), "{v}");
    assert!(
        v.contains("_x0000_t202\" coordsize"),
        "the shape type stays: {v}"
    );

    // Delete column A: A1 and A3 go, B2 becomes A2.
    let (_, out, _) = moved(book(true, ""), &Edit::new(false, false, 0, 1));
    let c = part(&out, "xl/comments1.xml");
    assert_eq!(refs_of(&c, "comment"), ["A2"], "{c}");
    let v = part(&out, "xl/drawings/vmlDrawing1.vml");
    assert!(v.contains("<x:Row>1</x:Row><x:Column>0</x:Column>"), "{v}");
    assert!(
        v.contains("<x:Anchor>1, 15, 1, 2, 3, 15, 5, 16</x:Anchor>"),
        "{v}"
    );
}

#[test]
fn every_comment_deleted_removes_the_comment_parts() {
    // Delete all four rows.
    let (_, out, _) = moved(book(true, ""), &Edit::new(true, false, 0, 4));
    for p in [
        "xl/comments1.xml",
        "xl/drawings/vmlDrawing1.vml",
        "xl/threadedComments/threadedComment1.xml",
        "xl/persons/person.xml",
    ] {
        assert!(!has_part(&out, p), "{p}");
    }
    assert!(!part(&out, "xl/worksheets/sheet1.xml").contains("legacyDrawing"));
    assert!(!part(&out, "[Content_Types].xml").contains("threadedcomments"));
    let k = open_all(out).kept_parts();
    assert!(!k.has_comments(0) && k.persons.is_none());
}

#[test]
fn legacy_only_comments_move_too() {
    let (_, out, _) = moved(book(false, ""), &Edit::new(true, true, 0, 1));
    let c = part(&out, "xl/comments1.xml");
    assert_eq!(refs_of(&c, "comment"), ["A2", "B3", "A4"], "{c}");
    assert!(!has_part(&out, "xl/threadedComments/threadedComment1.xml"));
    assert!(!has_part(&out, "xl/persons/person.xml"));
}

fn cf_rules(out: &[u8]) -> String {
    let s = part(out, "xl/worksheets/sheet1.xml");
    let a = s.find("</sheetData>").unwrap() + "</sheetData>".len();
    let b = s.find("<pageMargins").unwrap();
    s[a..b].to_string()
}

const CF: &str = r#"<conditionalFormatting sqref="A2:A4 C1"><cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>5</formula></cfRule></conditionalFormatting><conditionalFormatting sqref="B2:B4"><cfRule type="expression" dxfId="0" priority="2"><formula>A2&gt;B2</formula></cfRule><cfRule type="expression" dxfId="0" priority="3"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting><conditionalFormatting sqref="D1:D4"><cfRule type="dataBar" priority="4"><dataBar><cfvo type="num" val="0"/><cfvo type="formula" val="$A$1"/></dataBar></cfRule></conditionalFormatting>"#;

#[test]
fn conditional_format_areas_follow_and_reference_free_rules_stay() {
    // Insert a row before row 3 (index 2): A2:A4 grows to A2:A5. Rules with references cannot
    // be rewritten by this remap (no formula support): they are dropped, the others kept.
    let (_, out, k) = moved(book(false, CF), &Edit::new(true, true, 2, 1));
    assert_eq!(k.cond_format_rule_count(0), 4);
    let cf = cf_rules(&out);
    assert_eq!(
        cf,
        r#"<conditionalFormatting sqref="A2:A5 C1"><cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>5</formula></cfRule></conditionalFormatting><conditionalFormatting sqref="B2:B5"><cfRule type="expression" dxfId="0" priority="3"><formula>MOD(ROW(),2)=0</formula></cfRule></conditionalFormatting>"#
    );
    let k2 = open_all(out).kept_parts();
    assert_eq!(k2.cond_format_rule_count(0), 2);
    assert_eq!(k2.dxfs.len(), 1);
}

#[test]
fn conditional_format_formulas_are_rewritten_by_the_remap() {
    let mut e = Edit::new(true, true, 0, 2); // two rows before row 1
    e.formula = Some(("A2>B2", FormulaEdit::Changed("A4>B4".into())));
    let (_, out, _) = moved(book(false, CF), &e);
    let cf = cf_rules(&out);
    assert!(
        cf.contains(r#"sqref="B4:B6"><cfRule type="expression" dxfId="0" priority="2"><formula>A4&gt;B4</formula>"#),
        "{cf}"
    );
    // The reference-free ones stay; the data bar's `$A$1` bound cannot be followed: it goes.
    assert!(cf.contains("MOD(ROW(),2)=0"), "{cf}");
    assert!(!cf.contains("dataBar"), "{cf}");
    // An unchanged formula keeps its text.
    let mut e = Edit::new(true, true, 10, 2);
    e.formula = Some(("A2>B2", FormulaEdit::Same));
    let (_, out, _) = moved(book(false, CF), &e);
    assert!(cf_rules(&out).contains("<formula>A2&gt;B2</formula>"));
}

#[test]
fn cfvo_formulas_go_through_the_remap_too() {
    let mut e = Edit::new(true, true, 5, 1);
    e.formula = Some(("$A$1", FormulaEdit::Changed("$A$9".into())));
    let (_, out, _) = moved(book(false, CF), &e);
    assert!(
        cf_rules(&out).contains(r#"<cfvo type="formula" val="$A$9"/>"#),
        "{}",
        cf_rules(&out)
    );
}

#[test]
fn conditional_format_areas_shrink_and_vanish_with_deleted_cells() {
    // Delete rows 2..=3 (index 1..=2): A2:A4 -> A2, B2:B4 -> B2 (its formula's anchor B2 is gone,
    // so the rule with references goes), C1 stays; D1:D4 -> D1:D2.
    let mut e = Edit::new(true, false, 1, 2);
    e.formula = Some(("$A$1", FormulaEdit::Same));
    let (_, out, _) = moved(book(false, CF), &e);
    let cf = cf_rules(&out);
    assert!(cf.contains(r#"sqref="A2 C1""#), "{cf}");
    // B2:B4 -> B2: the rule with references goes, the one without stays.
    assert!(
        cf.contains(r#"sqref="B2"><cfRule type="expression" dxfId="0" priority="3">"#),
        "{cf}"
    );
    assert!(!cf.contains("A2&gt;B2"), "{cf}");
    assert!(cf.contains(r#"sqref="D1:D2""#), "{cf}");
    // Delete columns B..=B: the B block has no area left and goes with both its rules.
    let mut e = Edit::new(false, false, 1, 1);
    e.formula = Some(("$A$1", FormulaEdit::Same));
    let (_, out, _) = moved(book(false, CF), &e);
    let cf = cf_rules(&out);
    assert!(!cf.contains("MOD("), "{cf}");
    assert!(cf.contains(r#"sqref="A2:A4 B1""#), "{cf}");
    assert!(cf.contains(r#"sqref="C1:C4""#), "{cf}");
}

#[test]
fn a_part_that_is_not_understood_drops_the_sheets_comments() {
    // A note shape without a row: the VML cannot be followed, so every comment of the sheet goes
    // rather than keep notes at the wrong cells.
    let bytes = book(false, "");
    let b = open_all(bytes);
    let mut k = (*b.kept_parts()).clone();
    let c = k.sheets[0].comments.as_mut().unwrap();
    let broken = String::from_utf8_lossy(&c.vml).replace("<x:Row>1</x:Row>", "");
    c.vml = Arc::from(broken.into_bytes());
    let m = k.remap_sheet(0, &Edit::new(true, true, 0, 1), 1_048_576, 16_384);
    assert!(!m.has_comments(0));
    // Unmoved comments are not rewritten, so the same VML is carried over untouched.
    let same = k.remap_sheet(0, &Edit::new(true, true, 100, 1), 1_048_576, 16_384);
    assert!(
        !same.has_comments(0),
        "a part that cannot be read is dropped"
    );
}

#[test]
fn rect_remap_is_what_comments_use() {
    let e = Edit::new(true, true, 0, 3);
    let r = Rect {
        r0: 0,
        c0: 2,
        r1: 0,
        c1: 2,
    };
    assert_eq!(
        r.remap(&e),
        Some(Rect {
            r0: 3,
            c0: 2,
            r1: 3,
            c1: 2
        })
    );
}
