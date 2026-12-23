//! Adversarial review regressions for carried-over comments / conditional formats.
mod common;
use common::*;
use std::sync::mpsc;
use std::time::Duration;
use vg_core::{Cancel, WorkbookSource};
use vg_xlsx::{write_workbook, KeptParts, WriteBook, WriteOptions, XlsxBook};

const CT_COMMENTS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml";
const CT_VML: &str = "application/vnd.openxmlformats-officedocument.vmlDrawing";

fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs)).ok()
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

/// A sheet part that ends (EOF) inside an unclosed `<conditionalFormatting>` must not spin
/// the loader forever. Before the change the parser reached `Event::Eof` and stopped.
#[test]
fn sheet_ending_inside_conditional_formatting_does_not_hang() {
    let xml = format!(
        r#"<?xml version="1.0"?><worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData><conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1"#
    );
    let bytes = Book::new().sheet("Data", xml).build();
    let r = within(10, move || {
        let b = open(bytes).expect("open");
        b.wait_all().map(|_| ())
    });
    assert!(
        r.is_some(),
        "loader hung on EOF inside <conditionalFormatting>"
    );
}

/// styles.xml ending inside an unclosed `<dxf>` must not hang `open`.
#[test]
fn styles_ending_inside_dxf_does_not_hang() {
    let styles = format!(
        r#"<styleSheet xmlns="{NS}"><cellXfs count="1"><xf numFmtId="0"/></cellXfs><dxfs count="1"><dxf><font><b/>"#
    );
    let bytes = Book::new()
        .sheet("Data", sheet_xml("", ""))
        .styles(&styles)
        .build();
    let r = within(10, move || open(bytes).map(|_| ()));
    assert!(r.is_some(), "open hung on EOF inside <dxf>");
}

/// The reader runs with `check_end_names = false`, so a mismatched end tag inside a
/// conditional format is accepted on open; the capture then re-emits it verbatim and the
/// written sheet XML is not well-formed.
#[test]
fn mismatched_end_tag_in_conditional_formatting_is_not_reemitted() {
    let cf = r#"<conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1</fomula></cfRule></conditionalFormatting>"#;
    let b = open_all(
        Book::new()
            .sheet(
                "Data",
                sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#, cf),
            )
            .build(),
    );
    let kept = b.kept_parts();
    let out = rewrite(&b, Some(&kept));
    let s1 = part(&out, "xl/worksheets/sheet1.xml");
    // A strict XML parser must accept what we wrote.
    let mut r = quick_xml::Reader::from_str(&s1);
    r.config_mut().check_end_names = true;
    loop {
        match r.read_event() {
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(e) => panic!("written sheet is not well-formed ({e}): {s1}"),
        }
    }
}

/// Many sheets can point at the same comments / VML parts: each sheet gets its own in-memory
/// copy with no total cap, so a tiny file can make `kept_parts` hold N x 32 MiB.
#[test]
fn shared_comment_parts_are_copied_per_sheet_without_a_total_cap() {
    let big = format!(
        r#"<comments xmlns="{NS}"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>{}</t></text></comment></commentList></comments>"#,
        "x".repeat(4 << 20)
    );
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
    let n = 24;
    let mut book = Book::new();
    for i in 0..n {
        book = book.sheet(
            &format!("S{i}"),
            sheet_xml("", r#"<legacyDrawing r:id="rId1"/>"#),
        );
        book.sheet_rels.push((
            i,
            format!(
                r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/v.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../c.xml"/>"#
            ),
        ));
    }
    book.extra_overrides = format!(
        r#"<Override PartName="/xl/c.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/v.vml" ContentType="{CT_VML}"/>"#
    );
    book.extra_parts.push(("xl/c.xml".into(), big.into_bytes()));
    book.extra_parts
        .push(("xl/drawings/v.vml".into(), vml.as_bytes().to_vec()));
    let bytes = book.build();
    let file_len = bytes.len();
    let b = open_all(bytes);
    let kept = b.kept_parts();
    // Parts shared by several sheets are held once.
    let mut seen = std::collections::HashSet::new();
    let mut held = 0usize;
    for c in kept.sheets.iter().filter_map(|s| s.comments.as_ref()) {
        for p in [&c.comments, &c.vml] {
            if seen.insert(p.as_ptr() as usize) {
                held += p.len();
            }
        }
    }
    assert!(
        kept.sheets.iter().all(|s| s.comments.is_some()),
        "shared parts are still kept for every sheet"
    );
    eprintln!("file {file_len} bytes -> kept {held} bytes");
    assert!(
        held < 64 * file_len.max(1 << 20),
        "kept parts amplify a {file_len}-byte file to {held} bytes in memory"
    );
}

/// Distinct comment parts beyond the workbook-wide cap are dropped (and reported), not all
/// held in memory.
#[test]
fn distinct_comment_parts_are_capped_workbook_wide() {
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
    let n = 6;
    let mut book = Book::new();
    let mut ov = String::new();
    for i in 0..n {
        book = book.sheet(
            &format!("S{i}"),
            sheet_xml("", r#"<legacyDrawing r:id="rId1"/>"#),
        );
        book.sheet_rels.push((
            i,
            format!(
                r#"<Relationship Id="rId1" Type="{NS_R}/vmlDrawing" Target="../drawings/v{i}.vml"/><Relationship Id="rId2" Type="{NS_R}/comments" Target="../c{i}.xml"/>"#
            ),
        ));
        let big = format!(
            r#"<comments xmlns="{NS}"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>{}</t></text></comment></commentList></comments>"#,
            "x".repeat(14 << 20)
        );
        book.extra_parts
            .push((format!("xl/c{i}.xml"), big.into_bytes()));
        book.extra_parts
            .push((format!("xl/drawings/v{i}.vml"), vml.as_bytes().to_vec()));
        ov.push_str(&format!(
            r#"<Override PartName="/xl/c{i}.xml" ContentType="{CT_COMMENTS}"/><Override PartName="/xl/drawings/v{i}.vml" ContentType="{CT_VML}"/>"#
        ));
    }
    book.extra_overrides = ov;
    let b = open_all(book.build());
    let kept = b.kept_parts();
    let held: usize = kept
        .sheets
        .iter()
        .filter_map(|s| s.comments.as_ref())
        .map(|c| c.comments.len() + c.vml.len())
        .sum();
    assert!(held <= 64 << 20, "held {held}");
    let kept_n = kept.sheets.iter().filter(|s| s.comments.is_some()).count();
    assert!(kept_n > 0 && kept_n < n, "{kept_n} of {n} kept");
    let d = b.dropped_on_save();
    assert!(
        d.iter().any(|f| f.starts_with("comments on S")),
        "dropped comments are reported: {d:?}"
    );
    assert!(b.budget_used() >= held);
}

/// An unclosed rule must not swallow the rest of the sheet: later elements are still seen and
/// the broken format is dropped and reported.
#[test]
fn unclosed_cf_rule_does_not_hide_the_rest_of_the_sheet() {
    let cf = r#"<conditionalFormatting sqref="A1"><cfRule type="expression" priority="1"><formula>1</formula>"#;
    let b = open_all(
        Book::new()
            .sheet(
                "Data",
                sheet_xml(
                    r#"<row r="1"><c r="A1"><v>1</v></c></row>"#,
                    &format!(r#"{cf}<hyperlinks><hyperlink ref="A1" r:id="rId9"/></hyperlinks>"#),
                ),
            )
            .build(),
    );
    assert!(!b.kept_parts().has_cond_formats(0));
    let d = b.dropped_on_save();
    assert!(d.iter().any(|f| f.contains("hyperlinks")), "{d:?}");
    assert!(
        d.iter().any(|f| f.contains("conditional formatting")),
        "{d:?}"
    );
}

/// Comments in the Strict namespace are not copied.
#[test]
fn strict_namespace_comments_are_dropped_and_reported() {
    let strict = r#"<comments xmlns="http://purl.oclc.org/ooxml/spreadsheetml/main"><authors><author>A</author></authors><commentList><comment ref="A1" authorId="0"><text><t>hi</t></text></comment></commentList></comments>"#;
    let vml = r##"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:x="urn:schemas-microsoft-com:office:excel"><v:shape id="s1"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape></xml>"##;
    let mut book = Book::new().sheet("Data", sheet_xml("", r#"<legacyDrawing r:id="rId1"/>"#));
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
        .push(("xl/c.xml".into(), strict.as_bytes().to_vec()));
    book.extra_parts
        .push(("xl/drawings/v.vml".into(), vml.as_bytes().to_vec()));
    let b = open_all(book.build());
    assert!(!b.kept_parts().has_comments(0));
    assert!(b
        .dropped_on_save()
        .iter()
        .any(|f| f.starts_with("comments on Data")));
}
