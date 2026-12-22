//! Save correctness matrix: open -> read -> `write_csv` -> reopen round trips over the fixtures
//! (every encoding the reader understands), `write_csv` of programmatic feeds (exact bytes for
//! the Excel quoting rules, numbers, booleans, errors), and a proptest of random tricky grids
//! for every delimiter and line ending.
//!
//! The writer always emits UTF-8 (optionally with a BOM): `CsvWriteOptions` has no encoding
//! choice, so UTF-16 and windows-1252 inputs are saved as UTF-8.
use proptest::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    Cancel, Col, ColType, CoreError, Eol, ErrorKind, NoopNotifier, OutCell, Raw, Row, SheetFeed,
    TableSource,
};
use vg_csv::{write_csv, CsvOptions, CsvTable, CsvWriteOptions};

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/csv")
        .join(name)
}

fn open(p: &Path, opts: CsvOptions) -> Arc<CsvTable> {
    let t = CsvTable::open(p, opts, Arc::new(NoopNotifier)).unwrap();
    t.wait_indexed();
    t
}

fn explicit(delim: u8, header: bool) -> CsvOptions {
    CsvOptions {
        delimiter: Some(delim),
        has_header: Some(header),
        ..Default::default()
    }
}

fn wopts(delimiter: u8, eol: Eol, bom: bool) -> CsvWriteOptions {
    CsvWriteOptions {
        delimiter,
        bom,
        eol,
        as_displayed: false,
    }
}

fn text(c: &Raw<'_>) -> String {
    match c {
        Raw::Empty => String::new(),
        Raw::Text(s) => s.to_string(),
        other => panic!("CSV cells must be text, got {other:?}"),
    }
}

/// All data rows as strings, `cols` wide.
fn grid(t: &CsvTable) -> Vec<Vec<String>> {
    let info = t.info();
    let mut out = Vec::new();
    t.read(0..info.rows, 0..info.cols, &mut |r, cells| {
        assert_eq!(r as usize, out.len());
        out.push(cells.iter().map(text).collect());
    })
    .unwrap();
    out
}

fn headers(t: &CsvTable) -> Option<Vec<String>> {
    let info = t.info();
    info.has_header
        .then(|| (0..info.cols).map(|c| t.header(c).into_owned()).collect())
}

/// Programmatic feed of owned cells (rows may be ragged).
struct VecFeed {
    header: Option<Vec<String>>,
    rows: Vec<Vec<Raw<'static>>>,
}

impl VecFeed {
    fn text(rows: &[Vec<String>]) -> Self {
        VecFeed {
            header: None,
            rows: rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|s| {
                            if s.is_empty() {
                                Raw::Empty
                            } else {
                                Raw::Text(s.clone().into())
                            }
                        })
                        .collect()
                })
                .collect(),
        }
    }
}

impl SheetFeed for VecFeed {
    fn name(&self) -> &str {
        "Sheet1"
    }
    fn cols(&self) -> Col {
        self.rows.iter().map(Vec::len).max().unwrap_or(0) as Col
    }
    fn rows(&self) -> u64 {
        self.rows.len() as u64
    }
    fn header(&self) -> Option<Vec<String>> {
        self.header.clone()
    }
    fn for_each_row(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        for (i, r) in self.rows.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let cells: Vec<OutCell<'_>> = r
                .iter()
                .map(|v| OutCell {
                    value: v.clone(),
                    formula: None,
                    style: 0,
                    array: None,
                })
                .collect();
            f(i as Row, &cells);
        }
        Ok(())
    }
}

/// Saves an opened table unchanged (what vg-doc's save feed does with no edits).
struct TableFeed<'a>(&'a CsvTable);

impl SheetFeed for TableFeed<'_> {
    fn name(&self) -> &str {
        "Sheet1"
    }
    fn cols(&self) -> Col {
        self.0.info().cols
    }
    fn rows(&self) -> u64 {
        self.0.info().rows
    }
    fn header(&self) -> Option<Vec<String>> {
        headers(self.0)
    }
    fn for_each_row(
        &self,
        _cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        let info = self.0.info();
        self.0.read(0..info.rows, 0..info.cols, &mut |r, raw| {
            let cells: Vec<OutCell<'_>> = raw
                .iter()
                .map(|v| OutCell {
                    value: v.clone(),
                    formula: None,
                    style: 0,
                    array: None,
                })
                .collect();
            f(r, &cells);
        })
    }
}

fn save(feed: &dyn SheetFeed, opts: &CsvWriteOptions) -> (tempfile::TempDir, PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.csv");
    write_csv(feed, &out, opts, &Cancel::new(), &|_| {}).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    (dir, out, bytes)
}

fn save_bytes(feed: &dyn SheetFeed, opts: &CsvWriteOptions) -> Vec<u8> {
    save(feed, opts).2
}

fn s(v: &[&[&str]]) -> Vec<Vec<String>> {
    v.iter()
        .map(|r| r.iter().map(|c| c.to_string()).collect())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Encodings: reading transcodes, saving is UTF-8 (+ optional BOM)
// ---------------------------------------------------------------------------------------------

/// (fixture, header, expected data rows) for every encoding the reader handles.
/// (fixture, header, data rows).
type EncodingCase = (&'static str, Vec<String>, Vec<Vec<String>>);

fn encoding_cases() -> Vec<EncodingCase> {
    let multi = s(&[&["Zoë", "multi\r\nline \u{1F600}"], &["€uro", "say \"hi\""]]);
    vec![
        (
            "enc_utf8_nobom.csv",
            vec!["name".into(), "city".into()],
            s(&[&["Zoë", "Zürich"], &["€uro", "a,b"], &["\u{1F600}", "日本"]]),
        ),
        (
            "bom_utf8.csv",
            vec!["name".into(), "qty".into()],
            s(&[&["café", "1"], &["naïve, \"quoted\"", "2"]]),
        ),
        (
            "enc_utf16le_bom_crlf.csv",
            vec!["name".into(), "note".into()],
            multi.clone(),
        ),
        (
            "enc_utf16be_bom_crlf.csv",
            vec!["name".into(), "note".into()],
            multi,
        ),
        (
            "enc_cp1252_smart.csv",
            vec!["id".into(), "text".into(), "price".into()],
            s(&[
                &["007", "\u{201C}smart\u{201D} café", "€ 1.50"],
                &["2", "a,b \"q\"\u{2026}", "\u{2013} 3"],
            ]),
        ),
        (
            "cp1252.csv",
            vec!["name".into(), "price".into()],
            s(&[&["café", "€5"], &["Smörgåsbord", "\u{201C}x\u{201D}"]]),
        ),
    ]
}

#[test]
fn encodings_read_transcoded() {
    for (name, header, rows) in encoding_cases() {
        let t = open(&fixture(name), explicit(b',', true));
        assert_eq!(headers(&t), Some(header.clone()), "{name}");
        assert_eq!(grid(&t), rows, "{name}");
        assert!(t.warnings().is_empty(), "{name}: {:?}", t.warnings());
    }
}

#[test]
fn encodings_sniffed() {
    let want = [
        ("enc_utf8_nobom.csv", "utf-8", false),
        ("bom_utf8.csv", "utf-8", true),
        ("enc_utf16le_bom_crlf.csv", "utf-16le", true),
        ("enc_utf16be_bom_crlf.csv", "utf-16be", true),
        ("enc_cp1252_smart.csv", "windows-1252", false),
    ];
    for (name, enc, bom) in want {
        let t = open(&fixture(name), CsvOptions::default());
        assert_eq!(t.sniffed().encoding, enc, "{name}");
        assert_eq!(t.sniffed().bom, bom, "{name}");
        assert_eq!(t.sniffed().delimiter, b',', "{name}");
    }
}

#[test]
fn encodings_save_as_utf8_and_round_trip() {
    for (name, header, rows) in encoding_cases() {
        let t = open(&fixture(name), explicit(b',', true));
        for bom in [false, true] {
            for eol in [Eol::Lf, Eol::CrLf] {
                let (_d, out, bytes) = save(&TableFeed(&t), &wopts(b',', eol, bom));
                let body = match bytes.strip_prefix(b"\xEF\xBB\xBF") {
                    Some(b) => {
                        assert!(bom, "{name}: unexpected BOM");
                        b
                    }
                    None => {
                        assert!(!bom, "{name}: missing BOM");
                        &bytes[..]
                    }
                };
                let txt = std::str::from_utf8(body).expect("saved CSV must be UTF-8");
                assert!(!txt.starts_with('\u{FEFF}'), "{name}: double BOM");
                let eol_s = if eol == Eol::Lf { "\n" } else { "\r\n" };
                assert!(txt.ends_with(eol_s), "{name}");
                let back = open(&out, CsvOptions::default());
                assert_eq!(back.sniffed().encoding, "utf-8", "{name}");
                assert_eq!(back.sniffed().bom, bom, "{name}");
                assert_eq!(back.sniffed().delimiter, b',', "{name}");
                assert!(back.info().has_header || header.iter().all(|h| !h.is_empty()));
                let back = open(&out, explicit(b',', true));
                assert_eq!(headers(&back), Some(header.clone()), "{name}");
                assert_eq!(grid(&back), rows, "{name} bom={bom} {eol:?}");
            }
        }
    }
}

/// windows-1252 bytes come out as their UTF-8 equivalents, byte for byte.
#[test]
fn cp1252_saves_exact_utf8() {
    let t = open(&fixture("enc_cp1252_smart.csv"), explicit(b',', true));
    let bytes = save_bytes(&TableFeed(&t), &wopts(b',', Eol::CrLf, false));
    let want = "id,text,price\r\n007,\u{201C}smart\u{201D} café,€ 1.50\r\n2,\"a,b \"\"q\"\"\u{2026}\",\u{2013} 3\r\n";
    assert_eq!(String::from_utf8(bytes).unwrap(), want);
}

/// Opening and saving every fixture (sniffed dialect) and reopening yields the same grid.
#[test]
fn every_fixture_round_trips() {
    let dir = fixture("");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "csv" | "tsv") {
            continue;
        }
        n += 1;
        let t = open(&p, CsvOptions::default());
        let sn = t.sniffed().clone();
        let want = grid(&t);
        let want_h = headers(&t);
        for delim in [sn.delimiter, b',', b'\t'] {
            for eol in [Eol::Lf, Eol::CrLf] {
                let (_d, out, _) = save(&TableFeed(&t), &wopts(delim, eol, sn.bom));
                let back = open(&out, explicit(delim, sn.has_header));
                assert_eq!(headers(&back), want_h, "{}", p.display());
                let got = grid(&back);
                // Re-saving pads ragged rows to the table width: compare padded.
                assert_eq!(got.len(), want.len(), "{}", p.display());
                assert_eq!(got, want, "{} delim={}", p.display(), delim as char);
            }
        }
    }
    assert!(n >= 20, "fixtures not found in {}", dir.display());
}

// ---------------------------------------------------------------------------------------------
// Delimiters, quoting, line breaks
// ---------------------------------------------------------------------------------------------

#[test]
fn semicolon_decimal_comma_stays_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("eu.csv");
    std::fs::write(&p, b"1,5;2,75\n3,0;-4,125\n").unwrap();
    let t = open(&p, CsvOptions::default());
    assert_eq!(t.sniffed().delimiter, b';');
    assert!(!t.info().has_header);
    let want = s(&[&["1,5", "2,75"], &["3,0", "-4,125"]]);
    assert_eq!(grid(&t), want);
    // Saving with ';' reproduces the input exactly: decimal commas are not quoted.
    let bytes = save_bytes(&TableFeed(&t), &wopts(b';', Eol::Lf, false));
    assert_eq!(bytes, b"1,5;2,75\n3,0;-4,125\n");
    // Saving with ',' must quote them.
    let bytes = save_bytes(&TableFeed(&t), &wopts(b',', Eol::Lf, false));
    assert_eq!(bytes, b"\"1,5\",\"2,75\"\n\"3,0\",\"-4,125\"\n");
    // The European fixture with a header.
    let t = open(
        &fixture("semicolon_decimal_comma.csv"),
        CsvOptions::default(),
    );
    assert_eq!(t.sniffed().delimiter, b';');
    let (_d, out, _) = save(&TableFeed(&t), &wopts(b';', Eol::Lf, false));
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(fixture("semicolon_decimal_comma.csv")).unwrap()
    );
    let back = open(&out, CsvOptions::default());
    assert_eq!(back.sniffed().delimiter, b';');
    assert_eq!(grid(&back), grid(&t));
}

/// Exact bytes for the Excel quoting table, per delimiter.
#[test]
fn quoting_matrix() {
    // (cell, with ',' , with ';', with '\t', with '|')
    let cases: &[(&str, [&str; 4])] = &[
        ("plain", ["plain", "plain", "plain", "plain"]),
        ("1,5", ["\"1,5\"", "1,5", "1,5", "1,5"]),
        ("a;b", ["a;b", "\"a;b\"", "a;b", "a;b"]),
        ("a\tb", ["a\tb", "a\tb", "\"a\tb\"", "a\tb"]),
        ("a|b", ["a|b", "a|b", "a|b", "\"a|b\""]),
        ("say \"hi\"", ["\"say \"\"hi\"\"\""; 4]),
        ("\"", ["\"\"\"\""; 4]),
        ("lf\nx", ["\"lf\nx\""; 4]),
        ("crlf\r\nx", ["\"crlf\r\nx\""; 4]),
        ("cr\rx", ["\"cr\rx\""; 4]),
        (" lead", ["\" lead\""; 4]),
        ("trail ", ["\"trail \""; 4]),
        ("mid space", ["mid space"; 4]),
        ("007", ["007"; 4]),
        ("00123", ["00123"; 4]),
        ("12345678901234567890", ["12345678901234567890"; 4]),
        // Excel writes formula-like text verbatim: no quotes, no apostrophe.
        ("=1+2", ["=1+2"; 4]),
        ("+49 30", ["+49 30"; 4]),
        ("-x", ["-x"; 4]),
        ("@SUM(A1)", ["@SUM(A1)"; 4]),
        ("=HYPERLINK(\"x\")", ["\"=HYPERLINK(\"\"x\"\")\""; 4]),
        ("é€😀", ["é€😀"; 4]),
        ("'quoted", ["'quoted"; 4]),
    ];
    for (i, delim) in b",;\t|".iter().copied().enumerate() {
        for (cell, want) in cases {
            let feed = VecFeed::text(&s(&[&["x", cell, "y"]]));
            let bytes = save_bytes(&feed, &wopts(delim, Eol::Lf, false));
            let d = delim as char;
            let want = format!("x{d}{}{d}y\n", want[i]);
            assert_eq!(
                String::from_utf8(bytes).unwrap(),
                want,
                "{cell:?} delim {d:?}"
            );
        }
    }
}

/// Cells that look like formulas, numbers with leading zeros, long digit strings stay text on
/// open and are written back verbatim.
#[test]
fn lossless_text_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("in.csv");
    let src = "id,v,w\n007,=1+2,+1\n00123,-5-,@x\n12345678901234567890,1e5,0x1F\n \t,TRUE,#N/A\n";
    std::fs::write(&p, src).unwrap();
    let t = open(&p, explicit(b',', true));
    let want = s(&[
        &["007", "=1+2", "+1"],
        &["00123", "-5-", "@x"],
        &["12345678901234567890", "1e5", "0x1F"],
        &[" \t", "TRUE", "#N/A"],
    ]);
    assert_eq!(grid(&t), want);
    // Leading zeros and >15-digit strings are not numbers; formula-like text is text.
    assert_eq!(t.col_hint(0), ColType::Text);
    assert!(!vg_csv::is_number("007") && !vg_csv::is_number("12345678901234567890"));
    assert_ne!(vg_csv::classify("=1+2"), ColType::Number);
    let bytes = save_bytes(&TableFeed(&t), &wopts(b',', Eol::Lf, false));
    // Only the leading-space cell gains quotes.
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        src.replace(" \t,", "\" \t\",")
    );
}

#[test]
fn embedded_line_breaks_every_eol() {
    let rows = s(&[
        &["a\nb", "c\r\nd", "e\rf"],
        &["\n", "\r\n", "\r"],
        &["", "x\n\ny", "trailing\n"],
    ]);
    for eol in [Eol::Lf, Eol::CrLf] {
        for delim in *b",;\t|" {
            let (_d, out, bytes) = save(&VecFeed::text(&rows), &wopts(delim, eol, false));
            let eol_s: &[u8] = if eol == Eol::Lf { b"\n" } else { b"\r\n" };
            assert!(bytes.ends_with(eol_s));
            let back = open(&out, explicit(delim, false));
            assert_eq!(grid(&back), rows, "{eol:?} {}", delim as char);
            assert!(back.warnings().is_empty());
        }
    }
}

#[test]
fn ragged_empty_and_trailing_columns() {
    let feed = VecFeed {
        header: Some(vec!["a".into(), "b".into(), "c".into()]),
        rows: vec![
            vec![Raw::Text("1".into())],
            vec![],
            vec![Raw::Empty, Raw::Empty, Raw::Empty],
            vec![Raw::Text("x".into()), Raw::Empty, Raw::Empty, Raw::Empty],
            vec![Raw::Empty, Raw::Text("".into()), Raw::Text("z".into())],
        ],
    };
    let (_d, out, bytes) = save(&feed, &wopts(b',', Eol::Lf, false));
    // Ragged rows are written as given (the feed decides the width), empty text is empty.
    assert_eq!(bytes, b"a,b,c\n1\n\n,,\nx,,,\n,,z\n");
    let back = open(&out, explicit(b',', true));
    assert_eq!(back.info().cols, 4);
    assert_eq!(back.info().rows, 5);
    assert_eq!(
        grid(&back),
        s(&[
            &["1", "", "", ""],
            &["", "", "", ""],
            &["", "", "", ""],
            &["x", "", "", ""],
            &["", "", "z", ""],
        ])
    );
}

#[test]
fn input_without_trailing_newline() {
    let dir = tempfile::tempdir().unwrap();
    for (src, rows) in [
        ("a,b\n1,2", s(&[&["a", "b"], &["1", "2"]])),
        ("a,\"b\nc\"", s(&[&["a", "b\nc"]])),
        ("a,b\r\n1,", s(&[&["a", "b"], &["1", ""]])),
        ("x", s(&[&["x"]])),
    ] {
        let p = dir.path().join("in.csv");
        std::fs::write(&p, src).unwrap();
        let t = open(&p, explicit(b',', false));
        assert_eq!(grid(&t), rows, "{src:?}");
        let (_d2, out, bytes) = save(&TableFeed(&t), &wopts(b',', Eol::Lf, false));
        assert!(bytes.ends_with(b"\n"));
        assert_eq!(grid(&open(&out, explicit(b',', false))), rows, "{src:?}");
    }
}

/// A text cell that starts with U+FEFF at the very start of a BOM-less file would be eaten as
/// a byte-order mark on reopen; the writer quotes it.
#[test]
fn leading_bom_char_in_first_cell_survives() {
    for bom in [false, true] {
        for header in [false, true] {
            let mut feed = VecFeed::text(&s(&[&["\u{FEFF}x", "\u{FEFF}"], &["\u{FEFF}", "b"]]));
            if header {
                feed.header = Some(vec!["\u{FEFF}h".into(), "k".into()]);
            }
            let (_d, out, _) = save(&feed, &wopts(b',', Eol::Lf, bom));
            let back = open(&out, explicit(b',', header));
            if header {
                assert_eq!(headers(&back).unwrap()[0], "\u{FEFF}h", "bom={bom}");
            }
            assert_eq!(
                grid(&back),
                s(&[&["\u{FEFF}x", "\u{FEFF}"], &["\u{FEFF}", "b"]]),
                "bom={bom} header={header}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Typed values
// ---------------------------------------------------------------------------------------------

#[test]
fn numbers_bools_errors() {
    let cases: &[(Raw<'static>, &str)] = &[
        (Raw::Number(0.0), "0"),
        (Raw::Number(-0.0), "0"),
        (Raw::Number(1.0), "1"),
        (Raw::Number(-42.0), "-42"),
        (Raw::Number(123456789012345.0), "123456789012345"),
        (Raw::Number(1e15), "1E+15"),
        (Raw::Number(-1e15), "-1E+15"),
        (Raw::Number(1.5e15), "1.5E+15"),
        (Raw::Number(999999999999999.0), "999999999999999"),
        (Raw::Number(1234567890123456.0), "1.234567890123456E+15"),
        (Raw::Number(9007199254740993.0), "9.007199254740992E+15"),
        (Raw::Number(1e16), "1E+16"),
        (Raw::Number(1234.5e15), "1.2345E+18"),
        (Raw::Number(1e21), "1E+21"),
        (Raw::Number(-1e21), "-1E+21"),
        (Raw::Number(1e-7), "1E-07"),
        (Raw::Number(1.5e-7), "1.5E-07"),
        (Raw::Number(0.1 + 0.2), "0.30000000000000004"),
        (Raw::Number(0.1), "0.1"),
        (Raw::Number(2.5), "2.5"),
        (Raw::Number(1e100), "1E+100"),
        (Raw::Number(5e-324), "5E-324"),
        (Raw::Number(f64::MAX), "1.7976931348623157E+308"),
        (Raw::Number(f64::NAN), "#NUM!"),
        (Raw::Number(f64::INFINITY), "#NUM!"),
        (Raw::Bool(true), "TRUE"),
        (Raw::Bool(false), "FALSE"),
        (Raw::Error(ErrorKind::Div0), "#DIV/0!"),
        (Raw::Error(ErrorKind::NA), "#N/A"),
        (Raw::Error(ErrorKind::Name), "#NAME?"),
        (Raw::Error(ErrorKind::Null), "#NULL!"),
    ];
    for &delim in b",;\t|" {
        let feed = VecFeed {
            header: None,
            rows: cases.iter().map(|(v, _)| vec![v.clone()]).collect(),
        };
        let bytes = save_bytes(&feed, &wopts(delim, Eol::Lf, false));
        let want: String = cases.iter().map(|(_, w)| format!("{w}\n")).collect();
        assert_eq!(String::from_utf8(bytes).unwrap(), want);
    }
    // Every finite number written reparses to the same f64 (shortest round trip), and those
    // with at most 15 significant digits reopen as numbers (never as a long digit string,
    // which the reader keeps as text).
    for (v, w) in cases {
        if let Raw::Number(n) = v {
            if n.is_finite() {
                assert_eq!(w.parse::<f64>().unwrap(), *n + 0.0, "{w}");
                let sig = w
                    .split('E')
                    .next()
                    .unwrap_or("")
                    .bytes()
                    .filter(u8::is_ascii_digit)
                    .skip_while(|&b| b == b'0')
                    .count();
                assert_eq!(vg_csv::is_number(w), sig <= 15, "{w}");
            }
        }
    }
}

/// With an unusual delimiter, typed values that contain it are quoted too.
#[test]
fn typed_values_quoted_when_they_contain_the_delimiter() {
    let feed = VecFeed {
        header: None,
        rows: vec![vec![
            Raw::Number(-1.5),
            Raw::Number(1e-7),
            Raw::Bool(true),
            Raw::Error(ErrorKind::Div0),
            Raw::Text("ab".into()),
        ]],
    };
    let cases: &[(u8, &str)] = &[
        (b'-', "\"-1.5\"-\"1E-07\"-TRUE-#DIV/0!-ab\n"),
        (b'.', "\"-1.5\".1E-07.TRUE.#DIV/0!.ab\n"),
        (b'E', "-1.5E\"1E-07\"E\"TRUE\"E#DIV/0!Eab\n"),
        (b'/', "-1.5/1E-07/TRUE/\"#DIV/0!\"/ab\n"),
        (b'1', "\"-1.5\"1\"1E-07\"1TRUE1#DIV/0!1ab\n"),
    ];
    for &(delim, want) in cases {
        let (_d, out, bytes) = save(&feed, &wopts(delim, Eol::Lf, false));
        assert_eq!(String::from_utf8(bytes).unwrap(), want, "{}", delim as char);
        let back = open(&out, explicit(delim, false));
        assert_eq!(
            grid(&back),
            s(&[&["-1.5", "1E-07", "TRUE", "#DIV/0!", "ab"]]),
            "{}",
            delim as char
        );
    }
}

#[test]
fn bad_delimiters_rejected() {
    let feed = VecFeed::text(&s(&[&["a"]]));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("x.csv");
    for d in *b"\"\n\r" {
        let r = write_csv(
            &feed,
            &out,
            &wopts(d, Eol::Lf, false),
            &Cancel::new(),
            &|_| {},
        );
        assert!(matches!(r, Err(CoreError::Unsupported(_))), "{d}");
        assert!(!out.exists());
    }
}

// ---------------------------------------------------------------------------------------------
// Proptest: random tricky grids -> write_csv -> CsvTable::open -> read == input
// ---------------------------------------------------------------------------------------------

const ATOMS: &[&str] = &[
    "a",
    "Z",
    "0",
    "007",
    "1,5",
    "2.75",
    " ",
    "  ",
    "\"",
    "\"\"",
    "\n",
    "\r",
    "\r\n",
    ",",
    ";",
    "\t",
    "|",
    "=",
    "+",
    "-",
    "@",
    "=SUM(A1)",
    "é",
    "€",
    "\u{1F600}",
    "日本",
    "#N/A",
    "TRUE",
    "\u{FEFF}",
    "'",
    "x y",
];

fn cell() -> impl Strategy<Value = String> {
    proptest::collection::vec(proptest::sample::select(ATOMS), 0..5).prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn random_grids_round_trip(
        rows in proptest::collection::vec(proptest::collection::vec(cell(), 0..5), 1..8),
        header in proptest::option::of(proptest::collection::vec(cell(), 1..4)),
        delim in proptest::sample::select(vec![b',', b';', b'\t', b'|']),
        crlf in any::<bool>(),
        bom in any::<bool>(),
    ) {
        let eol = if crlf { Eol::CrLf } else { Eol::Lf };
        let mut feed = VecFeed::text(&rows);
        feed.header = header.clone();
        let (_d, out, bytes) = save(&feed, &wopts(delim, eol, bom));
        prop_assert!(std::str::from_utf8(&bytes).is_ok());
        let back = open(&out, explicit(delim, header.is_some()));
        prop_assert!(back.warnings().is_empty(), "{:?}", back.warnings());
        let info = back.info();
        prop_assert_eq!(info.rows, rows.len() as u64);
        let width = info.cols as usize;
        let widest = rows.iter().map(Vec::len).max().unwrap_or(0);
        let hw = header.as_ref().map_or(0, Vec::len);
        prop_assert_eq!(width, widest.max(hw).max(1));
        let pad = |r: &Vec<String>| -> Vec<String> {
            (0..width).map(|c| r.get(c).cloned().unwrap_or_default()).collect()
        };
        if let Some(h) = &header {
            let got = headers(&back).unwrap_or_default();
            for (c, want) in h.iter().enumerate() {
                prop_assert_eq!(&got[c], want);
            }
        }
        let want: Vec<Vec<String>> = rows.iter().map(pad).collect();
        prop_assert_eq!(grid(&back), want);
    }
}
