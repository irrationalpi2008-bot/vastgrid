//! Extended (x14) conditional formats and validations of a worksheet's `<extLst>`: what other
//! writers and damaged files hold never makes a saved file invalid, and what is lost is reported.
mod common;
use common::*;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use quick_xml::events::Event;
use quick_xml::name::{Namespace, ResolveResult};
use vg_core::{Cancel, WorkbookSource};
use vg_xlsx::{
    write_workbook, AxisRemap, FormulaEdit, KeptParts, WriteBook, WriteOptions, XlsxBook,
};

const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
const XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";
const ID: &str = "{11111111-2222-3333-4444-555555555555}";
const CF_LOST: &str = "conditional formatting (extended rules) on Data";
const DV_LOST: &str = "data validation (extended rules) on Data";
const ROWS: &str =
    r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row>"#;

fn base(id: &str) -> String {
    format!(
        r#"<conditionalFormatting sqref="A1:A2"><cfRule type="dataBar" priority="1"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar><extLst><ext xmlns:x14="{X14}" uri="{{B025F937-C7B1-47D3-B67F-A62EFF666E3E}}"><x14:id>{id}</x14:id></ext></extLst></cfRule></conditionalFormatting>"#
    )
}

fn bar(id: &str) -> String {
    format!(
        r#"<x14:conditionalFormatting xmlns:xm="{XM}"><x14:cfRule type="dataBar" id="{id}"><x14:dataBar gradient="0"><x14:cfvo type="autoMin"/><x14:cfvo type="num"><xm:f>5</xm:f></x14:cfvo></x14:dataBar></x14:cfRule><xm:sqref>A1:A2</xm:sqref></x14:conditionalFormatting>"#
    )
}

fn cf_ext(inner: &str) -> String {
    format!(
        r#"<ext uri="{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}" xmlns:x14="{X14}"><x14:conditionalFormattings>{inner}</x14:conditionalFormattings></ext>"#
    )
}

fn dv_ext() -> String {
    format!(
        r#"<ext uri="{{CCE6A557-97BC-4b89-ADB6-D9C93CAAB3DF}}" xmlns:x14="{X14}"><x14:dataValidations count="1" xmlns:xm="{XM}"><x14:dataValidation type="list" allowBlank="1"><x14:formula1><xm:f>Other!$A$1:$A$2</xm:f></x14:formula1><xm:sqref>C1:C2</xm:sqref></x14:dataValidation></x14:dataValidations></ext>"#
    )
}

fn open(after: &str) -> XlsxBook {
    open_all(
        Book::new()
            .sheet("Data", sheet_xml(ROWS, after))
            .sheet("Other", sheet_xml(ROWS, ""))
            .build(),
    )
}

/// The first sheet as the writer writes it back.
fn rewrite(book: &XlsxBook, keep: &KeptParts) -> String {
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
    let mut z = zip::ZipArchive::new(std::fs::File::open(&p).unwrap()).unwrap();
    let mut part = z.by_name("xl/worksheets/sheet1.xml").unwrap();
    std::io::read_to_string(&mut part).unwrap()
}

/// No character XML 1.0 forbids.
fn legal(s: &str) {
    assert!(
        !s.contains(|c: char| c < ' ' && !matches!(c, '\t' | '\n' | '\r')),
        "{s:?}"
    );
}

fn name(n: &[u8]) {
    let n = std::str::from_utf8(n).unwrap();
    assert!(
        n.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c)),
        "{n:?} is no name"
    );
}

/// The sheet is well-formed, every element is in a known namespace, extended elements are ones the
/// writer knows, and the ids of data bars and their extensions agree.
fn check(xml: &str) {
    let mut r = quick_xml::NsReader::from_str(xml);
    let (mut link, mut rule) = (Vec::new(), Vec::new());
    let mut in_id = false;
    loop {
        let (ns, ev) = r
            .read_resolved_event()
            .unwrap_or_else(|e| panic!("{e}: {xml}"));
        match &ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                let ResolveResult::Bound(Namespace(ns)) = ns else {
                    panic!("no namespace for {e:?} in {xml}");
                };
                let ns = std::str::from_utf8(ns).unwrap();
                assert!([NS, X14, XM].contains(&ns), "{ns}: {xml}");
                name(e.local_name().as_ref());
                in_id = ns == X14 && e.local_name().as_ref() == b"id";
                for a in e.attributes() {
                    let a = a.unwrap_or_else(|e| panic!("{e}: {xml}"));
                    name(a.key.local_name().as_ref());
                    assert!(!a.value.contains(&b'<'), "{a:?}");
                    legal(&a.unescape_value().unwrap());
                }
                let get = |k: &str| {
                    e.try_get_attribute(k)
                        .unwrap()
                        .map(|a| a.unescape_value().unwrap().into_owned())
                };
                if ns == X14 && e.local_name().as_ref() == b"cfRule" && get("priority").is_none() {
                    rule.push(get("id").unwrap());
                }
            }
            Event::Text(t) => {
                assert!(!t.windows(3).any(|w| w == b"]]>"), "{xml}");
                let t = t.unescape().unwrap();
                legal(&t);
                if in_id {
                    link.push(t.into_owned());
                }
            }
            _ => in_id = false,
        }
    }
    link.sort();
    link.dedup();
    rule.sort();
    rule.dedup();
    assert_eq!(link, rule, "{xml}");
}

fn round_trip(after: &str) -> (Vec<String>, String) {
    let b = open(after);
    assert_eq!(b.sheet(0).info().rows, 2, "the rows are read all the same");
    let xml = rewrite(&b, &b.kept_parts());
    check(&xml);
    (b.dropped_on_save(), xml)
}

fn ext_lst(inner: &str) -> String {
    format!("<extLst>{inner}</extLst>")
}

#[test]
fn both_halves_and_validations_round_trip() {
    let (lost, xml) = round_trip(&(base(ID) + &ext_lst(&(cf_ext(&bar(ID)) + &dv_ext()))));
    assert_eq!(lost, Vec::<String>::new());
    assert_eq!(xml.matches(ID).count(), 2);
    assert!(xml.contains("<xm:f>Other!$A$1:$A$2</xm:f>"), "{xml}");
    // Written again from its own output, nothing changes.
    let at = xml.find("</sheetData>").unwrap() + 12;
    let end = xml.find("</worksheet>").unwrap();
    let (lost, again) = round_trip(&xml[at..end]);
    assert_eq!((lost, again), (Vec::new(), xml));
}

#[test]
fn prefixes_declared_on_the_worksheet_work() {
    let ext = cf_ext(&bar(ID))
        .replace(&format!(r#" xmlns:x14="{X14}""#), "")
        .replace(&format!(r#" xmlns:xm="{XM}""#), "")
        .replace("x14:", "q:")
        .replace("xm:", "z:");
    let sheet = sheet_xml(ROWS, &(base(ID) + &ext_lst(&ext))).replacen(
        "<worksheet ",
        &format!(r#"<worksheet xmlns:q="{X14}" xmlns:z='{XM}' "#),
        1,
    );
    let b = open_all(Book::new().sheet("Data", sheet).build());
    assert_eq!(b.dropped_on_save(), Vec::<String>::new());
    let xml = rewrite(&b, &b.kept_parts());
    check(&xml);
    assert!(xml.contains("<x14:dataBar gradient=\"0\">"), "{xml}");
}

#[test]
fn unknown_extensions_are_left_out_and_reported() {
    let odd = r#"<ext uri="{0}" xmlns:n="urn:new"><n:thing a="1"><n:f>A1</n:f></n:thing></ext>"#;
    let (lost, xml) = round_trip(&ext_lst(&(odd.to_string() + &dv_ext())));
    assert_eq!(
        lost,
        ["worksheet extensions this version does not know on Data"]
    );
    assert!(
        !xml.contains("thing") && xml.contains("x14:dataValidation "),
        "{xml}"
    );
    // The known names in a namespace of their own are not the known extensions.
    let (lost, xml) = round_trip(&ext_lst(
        &(cf_ext(&bar(ID)) + &dv_ext()).replace(X14, "urn:new"),
    ));
    assert_eq!(lost, [CF_LOST, DV_LOST]);
    assert!(!xml.contains("extLst"), "{xml}");
}

#[test]
fn a_half_without_the_other_is_not_left_dangling() {
    // The extended half alone.
    let (lost, xml) = round_trip(&ext_lst(&cf_ext(&bar(ID))));
    assert_eq!(lost, [CF_LOST]);
    assert!(!xml.contains(ID), "{xml}");
    // The plain half alone is an ordinary data bar.
    let (lost, xml) = round_trip(&base(ID));
    assert_eq!(lost, Vec::<String>::new());
    assert!(!xml.contains(ID) && xml.contains("<dataBar>"), "{xml}");
    // An extended half this version cannot read.
    let odd = bar(ID).replace("<x14:cfvo type=\"autoMin\"/>", "<x14:new/>");
    let (lost, xml) = round_trip(&(base(ID) + &ext_lst(&cf_ext(&odd))));
    assert_eq!(lost, [CF_LOST]);
    assert!(!xml.contains(ID) && xml.contains("<dataBar>"), "{xml}");
}

#[test]
fn damaged_extensions_are_reported_and_the_sheet_is_read() {
    let good = cf_ext(&bar(ID));
    for (bad, what) in [
        (good.replace("</x14:dataBar>", ""), "an unclosed element"),
        (good.replace("</xm:f>", "</xm:g>"), "a mismatched end tag"),
        (
            good.replace("<xm:sqref>A1:A2", "<xm:sqref>A1:Q"),
            "a bad range",
        ),
        (
            good.replace("<xm:f>5", "<xm:f>&#0;"),
            "a forbidden character",
        ),
        (good.replace(ID, "7"), "an id that is none"),
    ] {
        let (lost, xml) = round_trip(&(base(ID) + &ext_lst(&(bad + &dv_ext()))));
        assert!(lost.contains(&CF_LOST.to_string()), "{what}: {lost:?}");
        assert!(!xml.contains("x14:cfRule"), "{what}: {xml}");
        assert!(xml.contains("<dataBar>"), "{what}: {xml}");
    }
    // A part that ends inside the extension.
    let sheet = sheet_xml(ROWS, &ext_lst(&good));
    let cut = sheet[..sheet.find("</x14:cfRule>").unwrap()].to_string();
    let b = open_all(Book::new().sheet("Data", cut).build());
    assert!(
        b.dropped_on_save().contains(&CF_LOST.to_string()),
        "{:?}",
        b.dropped_on_save()
    );
    check(&rewrite(&b, &b.kept_parts()));
}

#[test]
fn names_xml_does_not_allow_are_not_copied() {
    let plain = |b: &str| base(ID).replace("<dataBar>", &format!("{b}<dataBar>"));
    for b in [r#"<b 1a="1"/>"#, r#"<b a<b="1"/>"#, r#"<1b/>"#] {
        let (lost, xml) = round_trip(&plain(b));
        assert_eq!(lost, ["conditional formatting on Data"], "{b}");
        assert!(!xml.contains("conditionalFormatting"), "{xml}");
    }
    // Characters that may not stand for themselves are escaped.
    let (lost, xml) = round_trip(&plain("<b a='<'>]]></b>"));
    assert_eq!(lost, Vec::<String>::new());
    assert!(xml.contains(r#"<b a="&lt;">]]&gt;</b>"#), "{xml}");
}

#[test]
fn settings_left_out_of_a_kept_rule_are_reported() {
    let cut = ["some settings of extended rules (this version does not know them) on Data"];
    let bar = cf_ext(&bar(ID));
    for (ext, gone) in [
        (bar.replace("gradient=", "newer=\"1\" gradient="), "newer"),
        (
            bar.replace(
                "</x14:cfRule>",
                "<x14:extLst><x14:ext><x14:n/></x14:ext></x14:extLst></x14:cfRule>",
            ),
            "x14:n/",
        ),
        (
            dv_ext().replace("allowBlank=", "newer=\"1\" allowBlank="),
            "newer",
        ),
    ] {
        let own = if ext.contains(ID) {
            base(ID)
        } else {
            String::new()
        };
        let (lost, xml) = round_trip(&(own + &ext_lst(&ext)));
        assert_eq!(lost, cut, "{ext}");
        assert!(xml.contains("<ext ") && !xml.contains(gone), "{xml}");
    }
}

#[test]
fn elements_with_absurdly_many_attributes_are_given_up() {
    // Searching the attributes seen so far for each of these would take minutes.
    let many: String = (0..200_000).map(|i| format!(" a{i}=\"\"")).collect();
    let spaces: String = (0..100_000).map(|i| format!(" xmlns:a{i}=\"u\"")).collect();
    let (lost, xml) = round_trip(&base(ID).replace("<cfRule", &format!("<cfRule{many}")));
    assert_eq!(lost, ["conditional formatting on Data"]);
    assert!(!xml.contains("cfRule"));
    for a in [&many, &spaces] {
        let ext = cf_ext(&bar(ID)).replace("<x14:cfRule", &format!("<x14:cfRule{a}"));
        let (lost, xml) = round_trip(&ext_lst(&(ext + &dv_ext())));
        assert_eq!(lost, [CF_LOST]);
        assert!(xml.contains("x14:dataValidation ") && !xml.contains("x14:cfRule"));
    }
    // On the elements around the rules.
    let ext = ext_lst(&dv_ext()).replace("<ext ", &format!("<ext{spaces} "));
    round_trip(&ext);
}

#[test]
fn oversized_extensions_are_dropped_and_reported() {
    let many = bar(ID).repeat((8 << 20) / bar(ID).len() + 1);
    let (lost, xml) = round_trip(&(base(ID) + &ext_lst(&(cf_ext(&many) + &dv_ext()))));
    assert_eq!(lost, [CF_LOST]);
    assert!(xml.contains("x14:dataValidation ") && !xml.contains(ID));
}

/// Row 1 deleted; formulas that name another sheet cannot be followed.
struct Down;
impl AxisRemap for Down {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        (hi > 0).then(|| (lo.saturating_sub(1), hi - 1))
    }
    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        Some((lo, hi))
    }
    fn formula(&self, text: &str, _: i64, _: i64) -> FormulaEdit {
        if text.contains('!') {
            FormulaEdit::Unsupported
        } else {
            FormulaEdit::Changed(format!("{text}&\"<\""))
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        // Always the same cases, so a failure repeats; PROPTEST_RNG_SEED and PROPTEST_CASES try
        // others.
        rng_seed: match std::env::var("PROPTEST_RNG_SEED") {
            Ok(_) => ProptestConfig::default().rng_seed,
            Err(_) => RngSeed::Fixed(14),
        },
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Pieces cut out of, doubled in or put into the sheet's rules: whatever is still read is
    /// written back as a valid file.
    #[test]
    fn mutated_extensions_never_make_an_invalid_file(
        edits in prop::collection::vec((any::<prop::sample::Index>(), 0usize..40, 0usize..17), 1..4)
    ) {
        let own = r#"<x14:conditionalFormatting xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:cfRule type="expression" priority="2" id="{22222222-2222-3333-4444-555555555555}"><xm:f>Other!A1&gt;1</xm:f><x14:dxf><font><b/><color rgb="FF9C0006"/></font></x14:dxf></x14:cfRule><xm:sqref>B1:B2 D4</xm:sqref></x14:conditionalFormatting>"#;
        let mut x = base(ID) + &ext_lst(&(cf_ext(&(bar(ID) + own)) + &dv_ext()));
        for (at, len, kind) in edits {
            let i = at.index(x.len());
            let j = (i + len).min(x.len());
            match kind {
                0..=4 => x.replace_range(i..j, ""),
                5 | 6 => {
                    let t = x[i..j].to_string();
                    x.insert_str(i, &t);
                }
                k => x.insert_str(i, [
                    "<a>", "</ext>", "&#1;", "\"", "<x14:f/>", "<b 1a=\"1\"/>",
                    " a<b=\"1\"", " c='<\"'", "]]>", "<1/>",
                ][k - 7]),
            }
        }
        let bytes = Book::new()
            .sheet("Data", sheet_xml(ROWS, &x))
            .sheet("Other", sheet_xml(ROWS, ""))
            .build();
        // A sheet that cannot be read to its end is reported as such; the rest is checked.
        if let Ok(b) = vg_xlsx::open_workbook_bytes(
            bytes,
            &vg_xlsx::ReadOptions::default(),
            &Cancel::new(),
            std::sync::Arc::new(vg_core::NoopNotifier),
        ) {
            let _ = b.wait_all();
            let kept = b.kept_parts();
            check(&rewrite(&b, &kept));
            check(&rewrite(&b, &kept.remap_sheet(0, &Down, 1_048_576, 16_384)));
        }
    }
}
