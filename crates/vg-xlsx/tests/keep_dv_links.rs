//! Data validation and hyperlinks survive an XLSX -> XLSX round trip (external hyperlink targets
//! as relationships), and their ranges can follow inserted/deleted rows and columns.
mod common;
use common::*;
use vg_core::{Cancel, WorkbookSource};
use vg_xlsx::{write_workbook, AxisRemap, KeptParts, Rect, WriteBook, WriteOptions, XlsxBook};

const CT_COMMENTS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml";
const CT_VML: &str = "application/vnd.openxmlformats-officedocument.vmlDrawing";

const CF: &str = r#"<conditionalFormatting sqref="A1:A9"><cfRule type="expression" priority="1"><formula>A1&gt;5</formula></cfRule></conditionalFormatting>"#;

const DV: &str = concat!(
    r#"<dataValidations count="3">"#,
    r#"<dataValidation type="list" allowBlank="1" showInputMessage="1" showErrorMessage="1" errorTitle="Bad &amp; wrong" error="Pick &quot;one&quot;" promptTitle="P" prompt="a &lt; b" sqref="B2:B5 D2"><formula1>"a,b,c"</formula1></dataValidation>"#,
    r#"<dataValidation type="whole" operator="between" sqref="C1:C3"><formula1>1</formula1><formula2>10</formula2></dataValidation>"#,
    r#"<dataValidation type="list" sqref="E1:E4"><formula1>$A$1:$A$5</formula1></dataValidation>"#,
    r#"</dataValidations>"#,
);

const LINKS: &str = concat!(
    r#"<hyperlinks>"#,
    r#"<hyperlink ref="A1" r:id="rId1" tooltip="Go &amp; see" display="Example"/>"#,
    r#"<hyperlink ref="A2" location="Other!B2" display="to B2"/>"#,
    r#"<hyperlink ref="A3:B3" r:id="rId2"/>"#,
    r#"</hyperlinks>"#,
);

const LINK_RELS: &str = concat!(
    r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/a?x=1&amp;y=2" TargetMode="External"/>"#,
    r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="mailto:a@example.com" TargetMode="External"/>"#,
);

fn rows() -> &'static str {
    r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row>"#
}

fn source(after: &str, rels: &str) -> Vec<u8> {
    let mut b = Book::new()
        .sheet("Data", sheet_xml(rows(), after))
        .sheet("Other", sheet_xml(rows(), ""));
    if !rels.is_empty() {
        b.sheet_rels.push((0, rels.to_string()));
    }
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

fn rect(a1: &str) -> Rect {
    let (a, b) = a1.split_once(':').unwrap_or((a1, a1));
    let cell = |s: &str| {
        let col = s
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .fold(0u32, |n, c| {
                n * 26 + (c.to_ascii_uppercase() - b'A' + 1) as u32
            });
        let row: u32 = s
            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
            .parse()
            .unwrap();
        (row - 1, col - 1)
    };
    let ((r0, c0), (r1, c1)) = (cell(a), cell(b));
    Rect { r0, c0, r1, c1 }
}

#[test]
fn round_trip_keeps_validations_and_hyperlinks_in_schema_order() {
    let b = open_all(source(&format!("{CF}{DV}{LINKS}"), LINK_RELS));
    let d = b.dropped_on_save();
    assert!(
        !d.iter()
            .any(|f| f.starts_with("data validation") || f.starts_with("hyperlinks")),
        "carried over, so not reported: {d:?}"
    );
    let kept = b.kept_parts();
    let s = &kept.sheets[0];
    assert_eq!(s.validations.len(), 3);
    assert_eq!(s.validations[0].ranges, vec![rect("B2:B5"), rect("D2")]);
    assert!(s.validations[0]
        .attrs
        .contains(&("error".to_string(), "Pick \"one\"".to_string())));
    assert_eq!(s.hyperlinks.len(), 3);
    assert_eq!(
        s.hyperlinks[0].target.as_deref(),
        Some("https://example.com/a?x=1&y=2")
    );
    assert_eq!(s.hyperlinks[0].tooltip.as_deref(), Some("Go & see"));
    assert_eq!(s.hyperlinks[1].target, None);
    assert_eq!(s.hyperlinks[1].location.as_deref(), Some("Other!B2"));
    assert_eq!(s.hyperlinks[2].range, rect("A3:B3"));
    assert!(kept.sheets[1].validations.is_empty() && kept.sheets[1].hyperlinks.is_empty());

    let out = rewrite(&b, Some(&kept));
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    // CT_Worksheet order: sheetData, conditionalFormatting, dataValidations, hyperlinks,
    // pageMargins.
    let at = |t: &str| sheet.find(t).unwrap_or_else(|| panic!("{t} in {sheet}"));
    assert!(at("</sheetData>") < at("<conditionalFormatting"));
    assert!(at("<conditionalFormatting") < at("<dataValidations count=\"3\""));
    assert!(at("<dataValidations") < at("<hyperlinks>"));
    assert!(at("<hyperlinks>") < at("<pageMargins"));
    let rels = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    assert!(rels.contains("TargetMode=\"External\""), "{rels}");
    assert!(
        rels.contains("Target=\"https://example.com/a?x=1&amp;y=2\""),
        "{rels}"
    );
    assert!(rels.contains("Target=\"mailto:a@example.com\""), "{rels}");
    // The internal link has no relationship.
    assert_eq!(rels.matches("<Relationship ").count(), 2, "{rels}");
    assert_eq!(sheet.matches(" r:id=").count(), 2, "{sheet}");
    // Without `keep` both are gone.
    let bare = rewrite(&b, None);
    let sheet = part(&bare, "xl/worksheets/sheet1.xml");
    assert!(!sheet.contains("dataValidation") && !sheet.contains("hyperlink"));

    // Reading the output gives the same model.
    let again = open_all(out.clone());
    let k2 = again.kept_parts();
    assert_eq!(k2.sheets[0].validations, s.validations);
    assert_eq!(k2.sheets[0].hyperlinks, s.hyperlinks);
    // And writing that again changes nothing: the model is stable.
    assert_same_parts(&rewrite(&again, Some(&k2)), &out);
}

#[test]
fn hyperlink_relationships_do_not_clash_with_comments() {
    let mut b = Book::new().sheet(
        "Data",
        sheet_xml(rows(), &format!(r#"{LINKS}<legacyDrawing r:id="rId1"/>"#)),
    );
    b.extra_overrides = format!(
        r#"<Override PartName="/xl/comments1.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/vmlDrawing1.vml" ContentType="{CT_VML}"/>"#
    );
    b.extra_parts.push((
        "xl/comments1.xml".into(),
        br#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>x</t></text></comment></commentList></comments>"#.to_vec(),
    ));
    b.extra_parts.push((
        "xl/drawings/vmlDrawing1.vml".into(),
        br##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s" type="#_x0000_t202"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##.to_vec(),
    ));
    b.sheet_rels.push((
        0,
        format!(
            r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../comments1.xml"/><Relationship Id="rId7" Type="{NS_R}/hyperlink" Target="http://a.example/" TargetMode="External"/><Relationship Id="rId8" Type="{NS_R}/hyperlink" Target="http://b.example/" TargetMode="External"/>"#
        ),
    ));
    let src = b.build();
    // The links refer to rId1/rId2 which here are the comments' relationships: they are not
    // hyperlinks, so those two links are dropped (and reported), never mis-targeted.
    let book = open_all(src);
    let kept = book.kept_parts();
    assert!(kept.has_comments(0));
    assert_eq!(kept.sheets[0].hyperlinks.len(), 1, "only the internal link");
    assert!(book
        .dropped_on_save()
        .iter()
        .any(|f| f == "hyperlinks on Data"));
    let out = rewrite(&book, Some(&kept));
    let rels = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    let mut ids: Vec<&str> = rels
        .split("Id=\"")
        .skip(1)
        .map(|s| &s[..s.find('"').unwrap()])
        .collect();
    let n = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), n, "unique relationship ids: {rels}");
}

#[test]
fn unreadable_pieces_are_dropped_and_reported() {
    // A link whose relationship is missing, one with a bad ref, and an extended (x14) validation.
    let after = concat!(
        r#"<hyperlinks><hyperlink ref="A1" r:id="rId9"/><hyperlink ref="ZZZZ99999" location="X!A1"/><hyperlink ref="A2" location="Other!A1"/></hyperlinks>"#,
        r#"<extLst><ext uri="{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}"><x14:dataValidations xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" count="1"><x14:dataValidation type="list" sqref="C1"><x14:formula1><xm:f>Other!$A$1:$A$2</xm:f></x14:formula1></x14:dataValidation></x14:dataValidations></ext></extLst>"#,
    );
    let b = open_all(source(after, ""));
    let kept = b.kept_parts();
    assert_eq!(kept.sheets[0].hyperlinks.len(), 1);
    assert!(kept.sheets[0].validations.is_empty());
    let d = b.dropped_on_save();
    assert!(d.iter().any(|f| f == "hyperlinks on Data"), "{d:?}");
    assert!(
        d.iter()
            .any(|f| f == "data validation (extended rules) on Data"),
        "{d:?}"
    );
}

struct Rows {
    at: u32,
    n: u32,
    insert: bool,
}

impl AxisRemap for Rows {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        let end = self.at + self.n;
        if self.insert {
            let f = |i: u32| if i >= self.at { i + self.n } else { i };
            return Some((f(lo), f(hi)));
        }
        let first = (lo..=hi).find(|i| *i < self.at || *i >= end)?;
        let last = (lo..=hi).rev().find(|i| *i < self.at || *i >= end)?;
        let g = |i: u32| if i >= end { i - self.n } else { i };
        Some((g(first), g(last)))
    }
    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        Some((lo, hi))
    }
}

#[test]
fn remap_shifts_grows_shrinks_and_drops() {
    let b = open_all(source(&format!("{DV}{LINKS}"), LINK_RELS));
    let kept = b.kept_parts();
    // Insert 2 rows above row 3 (index 2): B2:B5 grows to B2:B7, C1:C3 to C1:C5, D2 stays,
    // A3:B3 moves to A5:B5, A1/A2 stay.
    let k = kept.remap_sheet(
        0,
        &Rows {
            at: 2,
            n: 2,
            insert: true,
        },
        1_048_576,
        16_384,
    );
    let v = &k.sheets[0].validations;
    assert_eq!(v[0].ranges, vec![rect("B2:B7"), rect("D2")]);
    assert_eq!(v[1].ranges, vec![rect("C1:C5")]);
    let h = &k.sheets[0].hyperlinks;
    assert_eq!(h[0].range, rect("A1"));
    assert_eq!(h[2].range, rect("A5:B5"));
    // The other sheet and the model's other parts are untouched.
    assert_eq!(k.sheets[1].validations.len(), 0);
    // Delete rows 2..=3 (index 1..=2): B2:B5 shrinks to B2:B3, C1:C3 to C1, D2 (row 2) is gone
    // so the validation keeps only B2:B3; A2 (row 2) goes, A3:B3 goes, A1 stays.
    let k = kept.remap_sheet(
        0,
        &Rows {
            at: 1,
            n: 2,
            insert: false,
        },
        1_048_576,
        16_384,
    );
    let v = &k.sheets[0].validations;
    assert_eq!(v[0].ranges, vec![rect("B2:B3")]);
    assert_eq!(v[1].ranges, vec![rect("C1")]);
    let h = &k.sheets[0].hyperlinks;
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].range, rect("A1"));
    // Deleting every row of a validation drops it.
    let k = kept.remap_sheet(
        0,
        &Rows {
            at: 0,
            n: 3,
            insert: false,
        },
        1_048_576,
        16_384,
    );
    assert!(k.sheets[0]
        .validations
        .iter()
        .all(|v| v.ranges != vec![rect("C1:C3")]));
    // Pushed off the sheet edge: cut there.
    let k = kept.remap_sheet(
        0,
        &Rows {
            at: 0,
            n: 1,
            insert: true,
        },
        4,
        16_384,
    );
    assert!(k.sheets[0]
        .validations
        .iter()
        .all(|v| v.ranges.iter().all(|r| r.r1 < 4)));
}

#[test]
fn validation_formulas_go_through_the_remap() {
    use vg_xlsx::FormulaEdit;
    /// Two rows inserted on top; formulas become `to` (or cannot be followed).
    struct F(Option<&'static str>);
    impl AxisRemap for F {
        fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
            Some((lo + 2, hi + 2))
        }
        fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
            Some((lo, hi))
        }
        fn formula(&self, text: &str, _: i64, _: i64) -> FormulaEdit {
            assert_eq!(text, "$A$1:$A$5", "constants are not asked about");
            self.0
                .map_or(FormulaEdit::Unsupported, |t| FormulaEdit::Changed(t.into()))
        }
    }
    let kept = open_all(source(DV, "")).kept_parts();
    let k = kept.remap_sheet(0, &F(Some("X<Y&Z")), 1_048_576, 16_384);
    let v = &k.sheets[0].validations;
    assert_eq!(v.len(), 3);
    assert_eq!(&*v[0].body, br#"<formula1>"a,b,c"</formula1>"#);
    assert_eq!(&*v[2].body, b"<formula1>X&lt;Y&amp;Z</formula1>");
    assert_eq!(v[2].ranges, vec![rect("E3:E6")]);
    let k = kept.remap_rules(0, &F(None), 1_048_576, 16_384);
    assert_eq!(k.validation_count(0), 2);
}

#[test]
fn rect_a1_text() {
    assert_eq!(rect("A1").to_a1(), "A1");
    assert_eq!(rect("B2:XFD1048576").to_a1(), "B2:XFD1048576");
}
