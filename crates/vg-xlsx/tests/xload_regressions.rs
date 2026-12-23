//! Regressions for the load fast path and the per-unit XML handling (behaviour of fb467a5).
//! Each test states what the loader did before the speed-up.
mod common;
use common::*;
use vg_core::WorkbookSource;

fn load1(d: &str) -> (Result<(), String>, Vec<Vec<vg_core::Value>>) {
    let b = open(Book::new().sheet("S", sheet_xml(d, "")).build()).unwrap();
    let r = b.wait_all().map_err(|e| e.to_string());
    let g = grid(&*b.sheet(0));
    (r, g)
}

/// A text node starting with U+FEFF lost that character: every text unit is parsed by a fresh
/// quick-xml Reader, which strips a leading UTF-8 BOM. Before: kept.
#[test]
fn leading_bom_in_inline_string_is_kept() {
    let (r, g) =
        load1("<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>\u{FEFF}x</t></is></c></row>");
    assert!(r.is_ok());
    assert_eq!(g[0][0], text("\u{FEFF}x"));
}

#[test]
fn leading_bom_in_formula_string_result_is_kept() {
    let (_, g) = load1("<row r=\"1\"><c r=\"A1\" t=\"str\"><f>\"a\"</f><v>\u{FEFF}a</v></c></row>");
    assert_eq!(g[0][0], text("\u{FEFF}a"));
}

/// The same cell gives different values on the fast path and the generic path.
#[test]
fn fast_and_generic_agree_on_leading_bom() {
    let (_, fast) = load1("<row r=\"1\"><c r=\"A1\" t=\"str\"><v>\u{FEFF}a</v></c></row>");
    let (_, slow) = load1("<row r=\"1\"><c  r=\"A1\" t=\"str\"><v>\u{FEFF}a</v></c></row>");
    assert_eq!(fast, slow);
}

/// An internal DTD subset made the whole sheet fail ("DOCTYPE not closed"): the scanner ends a
/// `<!` unit at the first `>`. Before: loaded.
#[test]
fn doctype_with_internal_subset_loads() {
    let xml = sheet_xml("<row r=\"1\"><c r=\"A1\"><v>1</v></c></row>", "");
    let xml = xml.replacen("?>", "?><!DOCTYPE worksheet [<!ENTITY e \"x\">]>", 1);
    let b = open(Book::new().sheet("S", xml).build()).unwrap();
    assert!(b.wait_all().is_ok(), "{:?}", b.wait_all());
}

/// A stray end tag was a parse error before (`allow_unmatched_ends` is now on for every unit).
#[test]
fn unmatched_end_tag_is_still_an_error() {
    let (r, _) = load1("<row r=\"1\"><c r=\"A1\"><v>1</v></c></c></row>");
    assert!(r.is_err());
}

/// A CDATA section over 64 MiB now fails the sheet ("markup unit too long"); before it loaded
/// (text cut at MAX_TEXT_BYTES). Slow-ish (65 MiB of incompressible text).
#[test]
#[ignore]
fn huge_cdata_cell_loads() {
    let mut st = 1u64;
    let big: String = (0..(65usize << 20))
        .map(|_| {
            st = st
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (b'a' + ((st >> 59) as u8 % 26)) as char
        })
        .collect();
    let d = format!("<row r=\"1\"><c r=\"A1\" t=\"str\"><v><![CDATA[{big}]]></v></c><c r=\"B1\"><v>2</v></c></row>");
    let (r, g) = load1(&d);
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(g[0][1], n(2.0));
}
