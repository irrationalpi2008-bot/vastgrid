//! Regressions found in review of the load fast path (all behave as before the speed-up).
mod common;
use common::*;
use vg_core::WorkbookSource;

/// fb467a5 loads A1=1. HEAD: the scanner's DOCTYPE end search (quotes + `[`/`]`) disagrees
/// with quick-xml's (`<`/`>` balance); the apostrophe swallows the rest of the part into one
/// markup unit, quick-xml reads only the DOCTYPE event from it, and the sheet loads EMPTY with
/// no error.
#[test]
fn doctype_apostrophe_in_subset_comment_keeps_data() {
    let xml = sheet_xml("<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>", "").replacen(
        "?>",
        "?><!DOCTYPE worksheet [<!-- it's -->]>",
        1,
    );
    let b = open(Book::new().sheet("S", xml).build()).unwrap();
    assert!(b.wait_all().is_ok());
    assert_eq!(grid(&*b.sheet(0)), vec![vec![n(1.0)]]);
}

/// fb467a5 ignores CDATA outside cells. HEAD: when a >1 MiB CDATA section is streamed in
/// pieces, the fast path runs between pieces and parses `<c ...>` inside the CDATA as a cell.
#[test]
fn cdata_content_is_never_parsed_as_cells() {
    let filler = "x".repeat((1 << 20) - 2);
    let d = format!(
        "<row r=\"1\"><c r=\"A1\"><v>1</v></c><![CDATA[{filler}{}]]></row>",
        "<c r=\"B1\"><v>9</v></c>".repeat(50)
    );
    let b = open_all(Book::new().sheet("S", sheet_xml(&d, "")).build());
    assert_eq!(grid(&*b.sheet(0)), vec![vec![n(1.0)]]);
}

/// DOCTYPE extents follow quick-xml (only `<` / `>` balance).
#[test]
fn doctype_variants_match_quick_xml() {
    let ok = [
        "<!DOCTYPE worksheet [<?p don't ?>]>",
        "<!DOCTYPE worksheet [<!-- [ -->]>",
        "<!doctype worksheet>",
    ];
    for dt in ok {
        let xml = sheet_xml("<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>", "").replacen(
            "?>",
            &format!("?>{dt}"),
            1,
        );
        let b = open(Book::new().sheet("S", xml).build()).unwrap();
        assert!(b.wait_all().is_ok(), "{dt}");
        assert_eq!(grid(&*b.sheet(0)), vec![vec![n(1.0)]], "{dt}");
    }
    // Brackets mean nothing to quick-xml: this DOCTYPE ends at its first `>`.
    let xml = sheet_xml("<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>", "").replacen(
        "?>",
        "?><!DOCTYPE x [ >",
        1,
    );
    let b = open(Book::new().sheet("S", xml).build()).unwrap();
    assert!(b.wait_all().is_ok());
    assert_eq!(grid(&*b.sheet(0)), vec![vec![n(1.0)]]);
}
