//! The loader's in-buffer fast path for plain cells, its chunked input, and the writer's
//! parallel compression must not change what is read or written.
//!
//! The fast path only recognises `<c r=".." s=".." t=".."><v>..</v></c>` written with exactly one
//! space between attributes. Inserting a second space after `<c` makes the same cell go through
//! quick-xml instead, so every test here can compare the two paths on identical content.
mod common;

use common::*;
use proptest::prelude::*;
use vg_core::{Cancel, SheetFeed, StyleSheet, Value, WorkbookSource};
use vg_xlsx::{write_workbook, WriteBook, WriteOptions};

/// One generated cell, rendered as XML.
#[derive(Debug, Clone)]
struct Gen {
    col: u32,
    /// Raw `<c ...>..</c>` markup with the reference `r="{REF}"` to be filled in.
    body: String,
}

fn number_text() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => any::<f64>().prop_filter("finite", |x| x.is_finite()).prop_map(|x| format!("{x:?}")),
        2 => any::<f64>().prop_filter("finite", |x| x.is_finite()).prop_map(|x| format!("{x:e}")),
        2 => (any::<i32>(), 0u32..400).prop_map(|(m, e)| format!("{m}E-{e}")),
        2 => (any::<i64>(), 0u32..330).prop_map(|(m, e)| format!("{m}e+{e}")),
        1 => "[0-9]{1,40}\\.[0-9]{1,40}",
        1 => "-?[0-9]{1,25}",
        1 => Just("-0".to_string()),
        1 => Just("5e-324".to_string()),
        1 => Just("2.2250738585072014E-308".to_string()),
        1 => Just("1.7976931348623157E308".to_string()),
        1 => Just("0.1".to_string()),
        1 => Just(" 12 ".to_string()),
        // Not numbers: kept as text by the reader.
        1 => "[a-z#]{1,6}",
        1 => Just("1e999".to_string()),
    ]
}

fn cell_markup() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => number_text().prop_map(|t| format!(r#"<c r="{{REF}}"><v>{t}</v></c>"#)),
        3 => (number_text(), 0u32..5).prop_map(|(t, s)| format!(r#"<c r="{{REF}}" s="{s}"><v>{t}</v></c>"#)),
        2 => (number_text(), 0u32..5).prop_map(|(t, s)| format!(r#"<c s="{s}" r="{{REF}}"><v>{t}</v></c>"#)),
        2 => (0u32..4).prop_map(|i| format!(r#"<c r="{{REF}}" t="s"><v>{i}</v></c>"#)),
        1 => (0u32..9).prop_map(|i| format!(r#"<c r="{{REF}}" t="s"><v>{i}</v></c>"#)),
        2 => "[ a-z0-9]{0,8}(&amp;|&lt;|&#65;)?".prop_map(|t| format!(r#"<c r="{{REF}}" t="str"><v>{t}</v></c>"#)),
        2 => prop_oneof![Just("1"), Just("0"), Just("true"), Just("x")]
            .prop_map(|t| format!(r#"<c r="{{REF}}" t="b"><v>{t}</v></c>"#)),
        1 => prop_oneof![Just("#N/A"), Just("#DIV/0!"), Just("#bogus")]
            .prop_map(|t| format!(r#"<c r="{{REF}}" t="e"><v>{t}</v></c>"#)),
        2 => (0u32..5).prop_map(|s| format!(r#"<c r="{{REF}}" s="{s}"/>"#)),
        1 => Just(r#"<c r="{REF}"/>"#.to_string()),
        1 => Just(r#"<c r="{REF}"><v></v></c>"#.to_string()),
        // Shapes that never take the fast path.
        2 => number_text().prop_map(|t| format!(r#"<c r="{{REF}}"><f>1+1</f><v>{t}</v></c>"#)),
        1 => Just(r#"<c r="{REF}" t="inlineStr"><is><t>in &amp; line</t></is></c>"#.to_string()),
        1 => number_text().prop_map(|t| format!("<c r=\"{{REF}}\" s='1'><v>{t}</v></c>")),
        1 => number_text().prop_map(|t| format!(r#"<c r="{{REF}}"><v>{t}</v> </c>"#)),
        1 => number_text().prop_map(|t| format!(r#"<c r="{{REF}}" cm="1"><v>{t}</v></c>"#)),
        // Malformed or out-of-grid references are skipped.
        1 => Just(r#"<c r="A0"><v>1</v></c>"#.to_string()),
        1 => Just(r#"<c r="ZZZZ9"><v>1</v></c>"#.to_string()),
        1 => Just(r#"<c r="XFE5"><v>1</v></c>"#.to_string()),
    ]
}

fn cells() -> impl Strategy<Value = Vec<Vec<Gen>>> {
    prop::collection::vec(
        prop::collection::vec((0u32..8, cell_markup()), 0..9).prop_map(|v| {
            v.into_iter()
                .map(|(col, body)| Gen { col, body })
                .collect::<Vec<_>>()
        }),
        1..14,
    )
}

fn render(rows: &[Vec<Gen>], defeat_fast_path: bool) -> String {
    let mut d = String::new();
    for (r, row) in rows.iter().enumerate() {
        d.push_str(&format!(r#"<row r="{}">"#, r + 1));
        let mut prev = None;
        for g in row {
            // Strictly increasing columns, as in real files; a cell without `r` would follow
            // its predecessor, which `Gen` bodies never rely on.
            if prev.is_some_and(|p| g.col <= p) {
                continue;
            }
            prev = Some(g.col);
            let name = format!("{}{}", (b'A' + g.col as u8) as char, r + 1);
            let m = g.body.replace("{REF}", &name);
            d.push_str(&if defeat_fast_path {
                m.replacen("<c ", "<c  ", 1).replacen("<c/>", "<c />", 1)
            } else {
                m
            });
        }
        d.push_str("</row>");
    }
    sheet_xml(&d, "")
}

fn load(xml: String) -> (Vec<Vec<Value>>, Vec<Vec<u32>>) {
    let b = Book::new()
        .sheet("S", xml)
        .sst(&["zero", "one", "two & three", "four"])
        .build();
    let b = open_all(b);
    let t = b.sheet(0);
    let g = grid(&*t);
    let info = t.info();
    let styles = (0..info.rows)
        .map(|r| (0..info.cols).map(|c| t.style(r, c)).collect())
        .collect();
    (g, styles)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

    /// Values and styles are the same whether or not a cell takes the fast path.
    #[test]
    fn fast_and_generic_paths_agree(rows in cells()) {
        let fast = load(render(&rows, false));
        let slow = load(render(&rows, true));
        prop_assert_eq!(fast, slow);
    }
}

/// Numbers parse to exactly what `str::parse` gives (same bits, including -0 and subnormals).
#[test]
fn numbers_are_bit_exact() {
    let mut texts: Vec<String> = Vec::new();
    let mut s = 0x1234_5678_9abc_def1u64;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for _ in 0..4000 {
        let x = f64::from_bits(next());
        if x.is_finite() {
            texts.push(format!("{x:?}"));
            texts.push(format!("{x:e}"));
            // 17 significant digits and more, as other producers write them.
            texts.push(format!("{x:.20e}"));
        }
        texts.push(format!("{}.{}", next() % 1_000_000_007, next()));
        texts.push(format!(
            "{}e{}",
            next() % 100_000,
            (next() % 700) as i32 - 350
        ));
    }
    texts.extend(
        [
            "0",
            "-0",
            "0.0",
            "-0.0",
            "1",
            "0.1",
            "0.30000000000000004",
            "5e-324",
            "4.9e-324",
            "2.4703282292062327e-324",
            "2.4703282292062328e-324",
            "2.2250738585072014e-308",
            "2.225073858507201e-308",
            "1.7976931348623157e308",
            "9007199254740993",
            "9007199254740992.5",
            "123456789012345678901234567890",
            "1e22",
            "1e23",
            "8.41e21",
            "1.0000000000000002",
            ".5",
            "5.",
            "+7",
            "1E5",
            "1e-5",
            "00012",
        ]
        .map(String::from),
    );
    let mut d = String::new();
    let mut want = Vec::new();
    for (r, t) in texts.iter().enumerate() {
        let x: f64 = match t.trim().parse() {
            Ok(x) => x,
            Err(_) => continue,
        };
        if !x.is_finite() {
            continue;
        }
        // The store keeps no negative zero (as before).
        want.push(if x == 0.0 { 0.0 } else { x });
        d.push_str(&format!(
            r#"<row r="{0}"><c r="A{0}"><v>{1}</v></c></row>"#,
            want.len(),
            t
        ));
        let _ = r;
    }
    let b = open_all(Book::new().sheet("S", sheet_xml(&d, "")).build());
    let t = b.sheet(0);
    let got = grid(&*t);
    assert_eq!(got.len(), want.len());
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        match g[0] {
            Value::Number(x) => assert_eq!(x.to_bits(), w.to_bits(), "text {i}: {x:?} vs {w:?}"),
            ref other => panic!("row {i}: {other:?}, wanted {w:?}"),
        }
    }
}

/// A sheet much larger than the loader's buffers, with plain cells, formulas, CDATA, comments
/// and entities interleaved, reads back as generated (units straddling every refill).
#[test]
fn large_mixed_sheet_streams_correctly() {
    let rows = 40_000u32;
    let mut d = String::new();
    for r in 1..=rows {
        d.push_str(&format!(r#"<row r="{r}" spans="1:6">"#));
        d.push_str(&format!(r#"<c r="A{r}"><v>{}</v></c>"#, r));
        d.push_str(&format!(r#"<c r="B{r}" s="1"><v>{}.5</v></c>"#, r));
        match r % 5 {
            0 => d.push_str(&format!(r#"<c r="C{r}"><f>A{r}*2</f><v>{}</v></c>"#, r * 2)),
            1 => d.push_str(&format!(
                r#"<c r="C{r}" t="inlineStr"><is><t>a&amp;b {r}</t></is></c>"#
            )),
            2 => d.push_str(&format!(
                r#"<c r="C{r}" t="str"><v><![CDATA[x<{r}>]]></v></c>"#
            )),
            3 => d.push_str("<!-- a > comment --> \n"),
            _ => {}
        }
        d.push_str(&format!(r#"<c r="D{r}" t="b"><v>{}</v></c>"#, r % 2));
        d.push_str("</row>");
    }
    let (g, _) = load(sheet_xml(&d, ""));
    assert_eq!(g.len(), rows as usize);
    for (i, row) in g.iter().enumerate() {
        let r = i as u32 + 1;
        assert_eq!(row[0], n(r as f64));
        assert_eq!(row[1], n(r as f64 + 0.5));
        match r % 5 {
            0 => assert_eq!(row[2], n(r as f64 * 2.0)),
            1 => assert_eq!(row[2], text(&format!("a&b {r}"))),
            2 => assert_eq!(row[2], text(&format!("x<{r}>"))),
            _ => assert_eq!(row[2], Value::Empty),
        }
        assert_eq!(row[3], Value::Bool(r % 2 == 1));
    }
}

fn save(rows: Vec<Vec<Value>>) -> Vec<u8> {
    let feed = MemFeed::values("P", rows);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("p.xlsx");
    let st = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    write_workbook(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &[],
            keep: None,
            tables: &[],
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    std::fs::read(&p).unwrap()
}

/// A sheet big enough for the parallel compressor (many blocks) round-trips, is a valid ZIP,
/// and is byte-identical across runs.
#[test]
fn big_sheet_saves_deterministically_and_reads_back() {
    let rows: Vec<Vec<Value>> = (0..30_000u64)
        .map(|r| {
            (0..8u64)
                .map(|c| match c % 4 {
                    0 => n((r * 8 + c) as f64),
                    1 => n((r as f64 * 0.37 + c as f64).sin() * 1e3),
                    2 => text(&format!("item {}", r % 97)),
                    _ => Value::Bool(r % 3 == 0),
                })
                .collect()
        })
        .collect();
    let a = save(rows.clone());
    let b = save(rows.clone());
    // (docProps/core.xml carries the save time, so compare the compressed sheet part itself.)
    let raw = |bytes: &[u8]| {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let e = z.by_name("xl/worksheets/sheet1.xml").unwrap();
        let (start, len) = (e.data_start() as usize, e.compressed_size() as usize);
        bytes[start..start + len].to_vec()
    };
    assert!(
        raw(&a) == raw(&b),
        "parallel compression must be deterministic"
    );
    let book = open_all(a.clone());
    let got = grid(&*book.sheet(0));
    assert_eq!(got, rows);
    // The sheet part is a multi-block stream.
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(a)).unwrap();
    let e = z.by_name("xl/worksheets/sheet1.xml").unwrap();
    assert!(e.size() > 3 << 20, "sheet part of {} bytes", e.size());
}
