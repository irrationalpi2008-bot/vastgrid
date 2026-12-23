//! Crate-level tests: reference-parser differential tests (proptest, tiny chunk sizes),
//! fixtures, a 100k-row file through every code path, cancellation, writer round trip and
//! search equivalence.
use crate::*;
use proptest::prelude::*;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use vg_core::{
    Cancel, Col, ColType, CoreError, NoopNotifier, Notifier, OutCell, Raw, Row, RowAnchor,
    SearchQuery, SheetFeed, TableSource,
};

/// Independent reference parser for the canonical grammar (see `scan`).
fn reference(data: &[u8], delim: u8, quote: u8) -> Vec<Vec<Vec<u8>>> {
    #[derive(PartialEq)]
    enum S {
        Start,
        Unquoted,
        Quoted,
        After,
    }
    let (mut recs, mut rec, mut field) = (Vec::new(), Vec::new(), Vec::new());
    let (mut s, mut pending, mut i) = (S::Start, false, 0);
    while i < data.len() {
        let b = data[i];
        pending = true;
        if s == S::Quoted {
            if b == quote {
                if data.get(i + 1) == Some(&quote) {
                    field.push(quote);
                    i += 1;
                } else {
                    s = S::After;
                }
            } else {
                field.push(b);
            }
        } else if b == delim {
            rec.push(std::mem::take(&mut field));
            s = S::Start;
        } else if b == b'\n' || b == b'\r' {
            rec.push(std::mem::take(&mut field));
            recs.push(std::mem::take(&mut rec));
            if b == b'\r' && data.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            s = S::Start;
            pending = false;
        } else if b == quote && s == S::Start {
            s = S::Quoted;
        } else {
            field.push(b);
            if s == S::Start {
                s = S::Unquoted;
            }
        }
        i += 1;
    }
    if pending {
        rec.push(field);
        recs.push(rec);
    }
    recs
}

fn tmp_file(data: &[u8], ext: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(format!("t.{ext}"));
    std::fs::write(&p, data).unwrap();
    (dir, p)
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/csv")
        .join(name)
}

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn open_plain(p: &Path, chunk: usize, header: bool) -> Arc<CsvTable> {
    let opts = CsvOptions {
        delimiter: Some(b','),
        has_header: Some(header),
        threads: 2,
        ..Default::default()
    };
    let t = CsvTable::open_with_chunk(p, opts, noop(), chunk).unwrap();
    t.wait_indexed();
    t
}

fn cell_bytes(c: &Raw<'_>) -> Vec<u8> {
    match c {
        Raw::Empty => Vec::new(),
        Raw::Text(s) => s.as_bytes().to_vec(),
        other => panic!("unexpected cell {other:?}"),
    }
}

fn all_rows(t: &CsvTable, cols: Col) -> Vec<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    t.read(0..u64::MAX, 0..cols, &mut |r, cells| {
        assert_eq!(r as usize, out.len());
        assert_eq!(cells.len(), cols as usize);
        out.push(cells.iter().map(cell_bytes).collect());
    })
    .unwrap();
    out
}

fn padded(rec: &[Vec<u8>], cols: usize) -> Vec<Vec<u8>> {
    (0..cols)
        .map(|c| rec.get(c).cloned().unwrap_or_default())
        .collect()
}

/// Full differential check of a table against the reference parse of `data`.
fn check_against_reference(data: &[u8], chunk: usize) {
    let refr = reference(data, b',', b'"');
    // Index-level comparison.
    assert_eq!(
        index_records_with(data, b',', b'"', chunk),
        index_records_reference(data, b',', b'"'),
        "index chunk {chunk}"
    );
    assert_eq!(index_records_reference(data, b',', b'"').len(), refr.len());
    let (_d, p) = tmp_file(data, "csv");
    let t = open_plain(&p, chunk, false);
    let info = t.info();
    assert!(info.rows_exact && info.done);
    assert_eq!(info.rows as usize, refr.len(), "rows, chunk {chunk}");
    let width = refr.iter().map(Vec::len).max().unwrap_or(0);
    let cols = width as Col + 1;
    let got = all_rows(&t, cols);
    for (r, rec) in refr.iter().enumerate() {
        assert_eq!(got[r], padded(rec, cols as usize), "row {r} chunk {chunk}");
    }
    // Width is discovered lazily and never exceeds the widest record.
    assert_eq!(t.info().cols as usize, width);
    // Single-row reads (checkpoint seek + skips) and per-column scans.
    for (r, rec) in refr.iter().enumerate() {
        let mut seen = 0;
        t.read(r as u64..r as u64 + 1, 0..cols, &mut |rr, cells| {
            assert_eq!(rr as usize, r);
            let v: Vec<_> = cells.iter().map(cell_bytes).collect();
            assert_eq!(v, padded(rec, cols as usize));
            seen += 1;
        })
        .unwrap();
        assert_eq!(seen, 1);
    }
    for c in 0..cols {
        let mut col = Vec::new();
        t.scan_col(c, 0..u64::MAX, &Cancel::new(), &mut |_, v| {
            col.push(cell_bytes(v))
        })
        .unwrap();
        let want: Vec<_> = refr
            .iter()
            .map(|r| r.get(c as usize).cloned().unwrap_or_default())
            .collect();
        assert_eq!(col, want, "scan_col {c}");
    }
}

fn arb_field() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => proptest::collection::vec(prop::sample::select(b"ab x1".to_vec()), 0..5),
        3 => proptest::collection::vec(prop::sample::select(b"a,\"\n\r ".to_vec()), 0..6).prop_map(|v| {
            let mut out = vec![b'"'];
            for b in v {
                if b == b'"' {
                    out.push(b'"');
                }
                out.push(b);
            }
            out.push(b'"');
            out
        }),
        1 => proptest::collection::vec(prop::sample::select(b"a\"x".to_vec()), 1..4),
    ]
}

fn arb_csv() -> impl Strategy<Value = Vec<u8>> {
    let rec = (
        proptest::collection::vec(arb_field(), 1..5),
        prop::sample::select(vec![&b"\n"[..], b"\r\n", b"\r"]),
    );
    (proptest::collection::vec(rec, 0..12), any::<bool>()).prop_map(|(recs, trailing)| {
        let mut out = Vec::new();
        let n = recs.len();
        for (i, (fields, eol)) in recs.into_iter().enumerate() {
            for (j, f) in fields.iter().enumerate() {
                if j > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(f);
            }
            if i + 1 < n || trailing {
                out.extend_from_slice(eol);
            }
        }
        out
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn structured_csv_matches_reference(data in arb_csv()) {
        for chunk in [1usize, 7, 16] {
            check_against_reference(&data, chunk);
        }
    }

    #[test]
    fn arbitrary_bytes_match_reference(
        data in proptest::collection::vec(prop::sample::select(b"a,\"\n\r ".to_vec()), 0..48)
    ) {
        for chunk in [1usize, 7, 16] {
            check_against_reference(&data, chunk);
        }
    }

    #[test]
    fn search_matches_naive(data in arb_csv(), needle in "[abx1]{1,2}", ci in any::<bool>(), whole in any::<bool>()) {
        let (_d, p) = tmp_file(&data, "csv");
        let t = open_plain(&p, 7, false);
        let refr = reference(&data, b',', b'"');
        let q = SearchQuery { needle: if ci { needle.to_uppercase() } else { needle.clone() }, case_sensitive: !ci, whole_cell: whole, col: None };
        let mut got = Vec::new();
        match t.byte_search(&q, &Cancel::new(), &mut |r, c| got.push((r, c))) {
            Some(r) => r.unwrap(),
            // Only declined when stray quotes were found (lenient texts).
            None => {
                prop_assert!(!t.warnings().is_empty());
                return Ok(());
            }
        }
        let mut want = Vec::new();
        for (r, rec) in refr.iter().enumerate() {
            for (c, f) in rec.iter().enumerate() {
                let text = if ci { f.to_ascii_lowercase() } else { f.clone() };
                let nd = needle.as_bytes();
                let hit = if whole { text == nd } else { text.windows(nd.len()).any(|w| w == nd) };
                if hit {
                    want.push((r as Row, c as Col));
                }
            }
        }
        prop_assert_eq!(got, want);
    }
}

#[test]
fn fixed_edge_cases_match_reference() {
    let cases: &[&[u8]] = &[
        b"",
        b"\n",
        b"\r\n\r\n",
        b",",
        b"\"",
        b"\"\"",
        b"a,\"b\nc\",d\r\ne,f",
        b"\"a\"b,c\n\"d\nx",
        b"5\" pipe,x\n\"y\",z\n",
        b"a\r\r\nb\n\rc",
    ];
    for &c in cases {
        for chunk in [1, 2, 3, 7, 16, 1 << 20] {
            check_against_reference(c, chunk);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fixtures: encodings, delimiters, headers, eol
// ---------------------------------------------------------------------------------------------

fn open_fixture(name: &str) -> Arc<CsvTable> {
    let t = CsvTable::open(&fixture(name), CsvOptions::default(), noop()).unwrap();
    t.wait_indexed();
    t
}

fn texts(t: &CsvTable) -> Vec<Vec<String>> {
    let cols = t.info().cols;
    let mut out = Vec::new();
    t.read(0..u64::MAX, 0..cols, &mut |_, cells| {
        out.push(
            cells
                .iter()
                .map(|c| String::from_utf8(cell_bytes(c)).unwrap())
                .collect(),
        )
    })
    .unwrap();
    out
}

#[test]
fn utf8_bom_fixture() {
    let t = open_fixture("bom_utf8.csv");
    let s = t.sniffed();
    assert!(s.bom);
    assert_eq!(s.encoding, "utf-8");
    assert_eq!(s.eol, Eol::CrLf);
    assert!(s.has_header);
    assert_eq!(t.header(0), "name");
    assert_eq!(
        texts(&t),
        vec![vec!["café", "1"], vec!["naïve, \"quoted\"", "2"]]
    );
}

#[test]
fn utf16_fixtures_are_transcoded() {
    for (name, enc, bom) in [
        ("utf16le_bom.csv", "utf-16le", true),
        ("utf16be_bom.csv", "utf-16be", true),
        ("utf16le_nobom.csv", "utf-16le", false),
    ] {
        let t = open_fixture(name);
        let s = t.sniffed();
        assert_eq!(s.encoding, enc, "{name}");
        assert_eq!(s.bom, bom, "{name}");
        assert_eq!(s.delimiter, b';', "{name}");
        assert!(s.has_header, "{name}");
        assert_eq!(t.header(1), "qty");
        assert_eq!(
            texts(&t),
            vec![vec!["café", "1"], vec!["naïve; x", "2"]],
            "{name}"
        );
        // Original path is reported, not the temp copy.
        assert_eq!(t.path(), fixture(name).as_path());
    }
}

/// UTF-16LE text of `rows` records (BOM included), and the same data as UTF-8.
fn utf16_big(rows: usize) -> (Vec<u8>, String) {
    let mut t = String::from("id;name;note\n");
    for i in 0..rows {
        t.push_str(&format!("{i};café {i};\"a;\"\"é\"\"\nb\"\n"));
    }
    let mut b = vec![0xFF, 0xFE];
    for u in t.encode_utf16() {
        b.extend_from_slice(&u.to_le_bytes());
    }
    (b, t)
}

/// Review finding: large non-UTF-8 files are transcoded in the background; open returns
/// after the head, rows grow, the data matches, and the temp copy is deleted on drop.
#[test]
fn large_utf16_transcodes_in_background() {
    let (bytes, text) = utf16_big(60_000);
    let (_d, p) = tmp_file(&bytes, "csv");
    let (_d8, p8) = tmp_file(text.as_bytes(), "csv");
    for chunk in [4096usize, 1 << 20] {
        let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), chunk).unwrap();
        let first = t.info();
        assert_eq!(t.sniffed().encoding, "utf-16le");
        assert_eq!(t.sniffed().delimiter, b';');
        assert!(first.has_header);
        // Whatever is visible now must already be correct.
        let mut got_head = Vec::new();
        t.read(0..first.rows, 0..3, &mut |_, c| {
            got_head.push(c.iter().map(cell_bytes).collect::<Vec<_>>())
        })
        .unwrap();
        t.wait_indexed();
        let tmp = t.transcoded_path().expect("temp copy exists");
        assert!(tmp.exists());
        let o = CsvOptions {
            delimiter: Some(b';'),
            has_header: Some(true),
            ..Default::default()
        };
        let r = CsvTable::open(&p8, o, noop()).unwrap();
        r.wait_indexed();
        let want = all_rows(&r, 3);
        assert_eq!(t.info().rows as usize, want.len());
        assert_eq!(all_rows(&t, 3), want);
        assert_eq!(got_head[..], want[..got_head.len()]);
        assert_eq!(t.info().progress.fraction(), 1.0);
        assert!(t.warnings().is_empty(), "{:?}", t.warnings());
        drop(t);
        assert!(!tmp.exists(), "temp copy deleted on drop");
    }
}

#[test]
fn drop_during_background_transcode() {
    let (bytes, _) = utf16_big(200_000);
    let (_d, p) = tmp_file(&bytes, "csv");
    let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), 4096).unwrap();
    drop(t);
}

/// Review finding: a file that is ASCII for its first 64 KB but windows-1252 later.
#[test]
fn legacy_bytes_after_the_sniffed_head() {
    let mut data = Vec::new();
    while data.len() < 70 << 10 {
        data.extend_from_slice(b"abc,123\n");
    }
    data.extend_from_slice(b"caf\xE9,1\n");
    let (_d, p) = tmp_file(&data, "csv");
    let t = CsvTable::open(&p, CsvOptions::default(), noop()).unwrap();
    t.wait_indexed();
    // The tail sample catches it at open: decoded as windows-1252.
    assert_eq!(t.sniffed().encoding, "windows-1252");
    let rows = t.info().rows;
    t.read(rows - 1..rows, 0..1, &mut |_, c| {
        assert_eq!(cell_bytes(&c[0]), "café".as_bytes())
    })
    .unwrap();
    // In the middle of a large file (not sampled), the indexer flags it instead.
    let mut data = Vec::new();
    while data.len() < 400 << 10 {
        data.extend_from_slice(b"abc,123\n");
    }
    let bad_at = data.len() + 3;
    data.extend_from_slice(b"caf\xE9,1\n");
    while data.len() < 1200 << 10 {
        data.extend_from_slice(b"abc,123\n");
    }
    let (_d2, p2) = tmp_file(&data, "csv");
    for chunk in [7usize, 4096, 1 << 20] {
        let t = CsvTable::open_with_chunk(&p2, CsvOptions::default(), noop(), chunk).unwrap();
        t.wait_indexed();
        assert_eq!(t.sniffed().encoding, "utf-8");
        assert_eq!(t.invalid_utf8_at(), Some(bad_at as u64), "chunk {chunk}");
        assert!(t.warnings().iter().any(|w| w.contains("invalid UTF-8")));
    }
    // Clean UTF-8 with multi-byte characters across chunk borders is not flagged.
    let text = "é€😀,x\n".repeat(5000);
    let (_d3, p3) = tmp_file(text.as_bytes(), "csv");
    for chunk in [1usize, 7, 4096] {
        let t = CsvTable::open_with_chunk(&p3, CsvOptions::default(), noop(), chunk).unwrap();
        t.wait_indexed();
        assert_eq!(t.invalid_utf8_at(), None, "chunk {chunk}");
    }
}

/// Review finding: search while indexing must cover the whole file, not the indexed prefix.
#[test]
fn search_while_indexing_covers_whole_file() {
    let mut data = b"id,v\n".to_vec();
    for i in 0..300_000 {
        data.extend_from_slice(format!("{i},x{i}\n").as_bytes());
    }
    data.extend_from_slice(b"300000,needle-at-end");
    let (_d, p) = tmp_file(&data, "csv");
    let t = CsvTable::open_with_chunk(
        &p,
        CsvOptions {
            threads: 1,
            ..Default::default()
        },
        noop(),
        4096,
    )
    .unwrap();
    let q = SearchQuery {
        needle: "NEEDLE-AT".into(),
        case_sensitive: false,
        whole_cell: false,
        col: None,
    };
    let mut hits = Vec::new();
    t.byte_search(&q, &Cancel::new(), &mut |r, c| hits.push((r, c)))
        .unwrap()
        .unwrap();
    assert_eq!(hits, vec![(300_000, 1)]);
}

/// Review finding: a stray quote found mid-search switches to a decoded scan, so lenient
/// cells (`"ab"cd` reads `abcd`) are still found.
#[test]
fn search_with_late_stray_quote_finds_lenient_cells() {
    let mut data = b"id,v\n".to_vec();
    for i in 0..100_000 {
        data.extend_from_slice(format!("{i},x{i}\n").as_bytes());
    }
    data.extend_from_slice(b"100000,\"ab\"cd\n");
    let (_d, p) = tmp_file(&data, "csv");
    let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), 4096).unwrap();
    let q = SearchQuery {
        needle: "bc".into(),
        case_sensitive: true,
        whole_cell: false,
        col: None,
    };
    let mut hits = Vec::new();
    // None is allowed only once the stray quote is already known (callers fall back).
    match t.byte_search(&q, &Cancel::new(), &mut |r, c| hits.push((r, c))) {
        Some(r) => {
            r.unwrap();
            assert_eq!(hits, vec![(100_000, 1)]);
        }
        None => {
            t.wait_indexed();
            assert!(t.warnings().iter().any(|w| w.contains("quote")));
        }
    }
}

#[test]
fn windows_1252_fallback() {
    let t = open_fixture("cp1252.csv");
    assert_eq!(t.sniffed().encoding, "windows-1252");
    assert_eq!(
        texts(&t),
        vec![
            vec!["name", "price"],
            vec!["café", "€5"],
            vec!["Smörgåsbord", "\u{201c}x\u{201d}"]
        ]
    );
}

#[test]
fn explicit_encoding_option() {
    let opts = CsvOptions {
        encoding: Some("windows-1252".into()),
        ..Default::default()
    };
    let t = CsvTable::open(&fixture("cp1252.csv"), opts, noop()).unwrap();
    t.wait_indexed();
    assert_eq!(texts(&t)[1][0], "café");
    let bad = CsvOptions {
        encoding: Some("no-such-encoding".into()),
        ..Default::default()
    };
    assert!(matches!(
        CsvTable::open(&fixture("cp1252.csv"), bad, noop()),
        Err(CoreError::Unsupported(_))
    ));
}

#[test]
fn delimiter_fixtures() {
    for (name, d) in [
        ("semicolon.csv", b';'),
        ("tab.tsv", b'\t'),
        ("pipe.csv", b'|'),
    ] {
        let t = open_fixture(name);
        assert_eq!(t.sniffed().delimiter, d, "{name}");
    }
    let t = open_fixture("semicolon.csv");
    assert_eq!(texts(&t)[0], vec!["1", "1,5", "a"]);
    assert_eq!(texts(&t)[2], vec!["3", "10", "c;d"]);
    let t = open_fixture("tab.tsv");
    let rows = t.info().rows;
    let mut got = Vec::new();
    t.read(0..rows, 0..3, &mut |_, c| {
        got.push(c.to_vec().iter().map(cell_bytes).collect::<Vec<_>>())
    })
    .unwrap();
    assert_eq!(got[1][1], b"");
}

#[test]
fn header_detection_fixtures() {
    assert!(!open_fixture("no_header.csv").sniffed().has_header);
    // All-text data: no header guessed (Excel never promotes a row).
    let t = open_fixture("text_header.csv");
    assert!(!t.sniffed().has_header);
    assert_eq!(t.header(1), "B");
    assert_eq!(t.info().rows, 3);
    let t = open_fixture("no_header.csv");
    assert_eq!(t.info().rows, 3);
    assert_eq!(t.header(0), "A");
    // Override wins.
    let t = CsvTable::open(
        &fixture("text_header.csv"),
        CsvOptions {
            has_header: Some(true),
            ..Default::default()
        },
        noop(),
    )
    .unwrap();
    assert_eq!(t.header(1), "country");
    assert_eq!(t.info().rows, 2);
    let t = open_fixture("semicolon_decimal_comma.csv");
    assert_eq!(t.sniffed().delimiter, b';');
    assert!(t.sniffed().has_header);
    assert_eq!(texts(&t)[0], vec!["0,5", "1,25"]);
}

#[test]
fn multiline_and_mixed_eol_fixtures() {
    let t = open_fixture("quoted_multiline.csv");
    let rows = texts(&t);
    assert_eq!(rows[0][1], "line one\nline two");
    assert_eq!(rows[1][1], "say \"hi\"");
    assert_eq!(rows[2][1], "a,b");
    let t = open_fixture("mixed_eol.csv");
    assert_eq!(t.sniffed().eol, Eol::CrLf);
    assert_eq!(
        texts(&t),
        vec![vec!["1", "a"], vec!["2", "b"], vec!["3", "c"]]
    );
}

#[test]
fn ragged_rows() {
    let t = open_fixture("ragged.csv");
    assert!(t.sniffed().has_header);
    // Head sample sees the widest record.
    assert_eq!(t.info().cols, 5);
    let rows = texts(&t);
    assert_eq!(rows[0], vec!["1", "", "", "", ""]);
    assert_eq!(rows[2], vec!["4", "5", "6", "7", "8"]);
    assert_eq!(rows[3], vec!["", "", "", "", ""]);
    assert_eq!(rows[4], vec!["9", "10", "11", "", ""]);
    // Columns beyond the table are Empty.
    t.read(0..1, 4..8, &mut |_, c| {
        assert_eq!(c.len(), 4);
        assert!(c.iter().all(|x| matches!(x, Raw::Empty)));
    })
    .unwrap();
}

#[test]
fn stray_and_unterminated_quotes_warn() {
    let t = open_plain(&fixture("stray_quote.csv"), 4, true);
    assert_eq!(
        texts(&t),
        vec![
            vec!["1", "5\" pipe"],
            vec!["2", "ok"],
            vec!["3", "xy"],
            vec!["4", "end"]
        ]
    );
    assert!(!t.warnings().is_empty(), "stray quote warning");
    let t = open_plain(&fixture("unterminated.csv"), 4, true);
    assert_eq!(t.info().rows, 1);
    assert_eq!(texts(&t)[0][1], "never closed\n2,x\n");
    assert!(t.warnings().iter().any(|w| w.contains("unterminated")));
    let t = open_fixture("quoted_multiline.csv");
    assert!(t.warnings().is_empty());
}

#[test]
fn degenerate_shapes() {
    let t = open_fixture("empty.csv");
    let i = t.info();
    assert_eq!((i.rows, i.cols, i.rows_exact), (0, 0, true));
    assert!(t.read(0..10, 0..3, &mut |_, _| panic!("no rows")).is_ok());
    assert_eq!(t.partition(4), vec![0..0]);
    let t = open_plain(&fixture("header_only.csv"), 1 << 20, true);
    assert_eq!(t.info().rows, 0);
    assert_eq!(t.header(2), "c");
    let t = open_fixture("no_trailing_newline.csv");
    assert_eq!(texts(&t), vec![vec!["1", "2"]]);
}

#[test]
fn col_hints() {
    let t = open_fixture("leading_zero_ids.csv");
    assert_eq!(t.col_hint(0), ColType::Text);
    assert_eq!(t.col_hint(1), ColType::Number);
    assert_eq!(t.col_hint(9), ColType::Empty);
    let (_d, p) = tmp_file(b"d,b,m,e\n2024-01-02,TRUE,1,\n2024-01-03,false,x,\n", "csv");
    let t = open_plain(&p, 1 << 20, true);
    assert_eq!(t.col_hint(0), ColType::Date);
    assert_eq!(t.col_hint(1), ColType::Bool);
    assert_eq!(t.col_hint(2), ColType::Mixed);
    assert_eq!(t.col_hint(3), ColType::Empty);
}

#[test]
fn public_sniff_and_index_records() {
    let s = sniff(b"a;b\n1;2\n");
    assert_eq!(s.delimiter, b';');
    assert!(s.has_header);
    let s = sniff(&std::fs::read(fixture("utf16le_bom.csv")).unwrap());
    assert_eq!(s.encoding, "utf-16le");
    assert_eq!(s.delimiter, b';');
    assert_eq!(index_records(b"a,\"x\ny\"\nb\n", b'"'), vec![0, 8]);
    assert_eq!(index_records(b"", b'"'), Vec::<u64>::new());
}

#[test]
fn invalid_options_rejected() {
    let p = fixture("no_header.csv");
    for opts in [
        CsvOptions {
            quote: b'\n',
            ..Default::default()
        },
        CsvOptions {
            delimiter: Some(b'"'),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            CsvTable::open(&p, opts, noop()),
            Err(CoreError::Unsupported(_))
        ));
    }
    assert!(CsvTable::open(
        Path::new("/definitely/not/here.csv"),
        CsvOptions::default(),
        noop()
    )
    .is_err());
}

// ---------------------------------------------------------------------------------------------
// 100k-row file through every code path
// ---------------------------------------------------------------------------------------------

fn big_csv(rows: usize) -> Vec<u8> {
    let mut out = b"id,name,amount,note\n".to_vec();
    for i in 0..rows {
        let note: Cow<'_, str> = match i % 5 {
            0 => "\"multi\nline\"".into(),
            1 => "\"has, comma\"".into(),
            2 => "\"say \"\"hi\"\"\"".into(),
            3 => "".into(),
            _ => format!("n{i}").into(),
        };
        out.extend_from_slice(format!("{i},name{},{}.5,{note}\n", i % 97, i).as_bytes());
    }
    out
}

fn expected_note(i: usize) -> String {
    match i % 5 {
        0 => "multi\nline".into(),
        1 => "has, comma".into(),
        2 => "say \"hi\"".into(),
        3 => "".into(),
        _ => format!("n{i}"),
    }
}

struct CountWakes(AtomicUsize);
impl Notifier for CountWakes {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn hundred_k_rows_all_paths() {
    const N: usize = 100_000;
    let data = big_csv(N);
    let (_d, p) = tmp_file(&data, "csv");
    let wakes = Arc::new(CountWakes(AtomicUsize::new(0)));
    let started = Instant::now();
    let t = CsvTable::open_with_chunk(
        &p,
        CsvOptions {
            threads: 4,
            ..Default::default()
        },
        wakes.clone(),
        64 << 10,
    )
    .unwrap();
    // Progressive: rows grow monotonically and anchors work while indexing.
    let mut last = 0;
    loop {
        let i = t.info();
        assert!(i.rows >= last);
        last = i.rows;
        let _ = t.anchor_to_row(t.row_to_anchor(i.rows / 2));
        assert!(t.estimated_rows() >= i.rows);
        assert!(i.done || !i.rows_exact, "rows_exact implies done");
        if i.rows_exact {
            assert!(i.done);
            break;
        }
        std::thread::yield_now();
    }
    t.wait_indexed();
    // No wake-count assertion here: the indexer publishes `done` first and makes its final
    // `wake()` just after, so the count is only settled once the indexer thread is joined
    // (checked at the end of the test).
    let info = t.info();
    assert_eq!(info.rows, N as u64);
    assert!(info.done && info.rows_exact);
    assert_eq!(info.cols, 4);
    assert!(info.has_header);
    assert_eq!(info.progress.fraction(), 1.0);
    assert_eq!(t.estimated_rows(), N as u64);
    assert_eq!(t.byte_len(), data.len() as u64);
    assert!(t.warnings().is_empty());
    assert_eq!(t.header(3), "note");

    // Random windows.
    let mut x: u64 = 12345;
    for _ in 0..200 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let start = x % N as u64;
        t.read(start..start + 50, 1..4, &mut |r, cells| {
            let i = r as usize;
            assert_eq!(cell_bytes(&cells[0]), format!("name{}", i % 97).as_bytes());
            assert_eq!(cell_bytes(&cells[1]), format!("{i}.5").as_bytes());
            assert_eq!(cell_bytes(&cells[2]), expected_note(i).as_bytes());
        })
        .unwrap();
    }
    // scan_col over a partition.
    let parts = t.partition(7);
    assert!(parts.len() >= 2);
    assert_eq!(parts.first().unwrap().start, 0);
    assert_eq!(parts.last().unwrap().end, N as u64);
    for w in parts.windows(2) {
        assert_eq!(w[0].end, w[1].start);
        assert_eq!(
            (w[0].end + 1) % CHECKPOINT_STRIDE,
            0,
            "aligned to checkpoints"
        );
    }
    let mut count = 0u64;
    for part in &parts {
        t.scan_col(0, part.clone(), &Cancel::new(), &mut |r, v| {
            assert_eq!(cell_bytes(v), r.to_string().as_bytes());
            count += 1;
        })
        .unwrap();
    }
    assert_eq!(count, N as u64);
    // Anchors resolve exactly once indexed.
    for r in [0u64, 1, 127, 128, 5000, N as u64 - 1] {
        assert_eq!(t.row_to_anchor(r), RowAnchor::Row(r));
    }
    let off = data.windows(8).position(|w| w == b"\n5000,na").unwrap() as u64 + 1;
    assert_eq!(t.anchor_to_row(RowAnchor::Byte(off)), 5000);
    assert_eq!(t.anchor_to_row(RowAnchor::Byte(off + 3)), 5001);
    assert_eq!(t.anchor_to_row(RowAnchor::Byte(u64::MAX)), N as u64);
    // Hints.
    assert_eq!(t.col_hint(0), ColType::Number);
    assert_eq!(t.col_hint(1), ColType::Text);
    assert_eq!(t.col_hint(2), ColType::Number);
    // Search: column-scoped, whole cell, case-insensitive.
    let q = SearchQuery {
        needle: "NAME96".into(),
        case_sensitive: false,
        whole_cell: true,
        col: Some(1),
    };
    let mut hits = Vec::new();
    t.byte_search(&q, &Cancel::new(), &mut |r, c| hits.push((r, c)))
        .unwrap()
        .unwrap();
    let want: Vec<_> = (0..N as u64)
        .filter(|i| i % 97 == 96)
        .map(|i| (i, 1))
        .collect();
    assert_eq!(hits, want);
    let q = SearchQuery {
        needle: "multi\nline".into(),
        case_sensitive: true,
        whole_cell: false,
        col: None,
    };
    let mut n = 0;
    t.byte_search(&q, &Cancel::new(), &mut |r, c| {
        assert_eq!((r % 5, c), (0, 3));
        n += 1;
    })
    .unwrap()
    .unwrap();
    assert_eq!(n, N / 5);
    // Quote in the needle: unsupported, caller scans.
    let q = SearchQuery {
        needle: "\"hi".into(),
        case_sensitive: true,
        whole_cell: false,
        col: None,
    };
    assert!(t.byte_search(&q, &Cancel::new(), &mut |_, _| {}).is_none());

    // Dropping the table joins the indexer, so every wake it will ever make has happened.
    drop(t);
    let elapsed = started.elapsed();
    let n = wakes.0.load(Ordering::Relaxed);
    assert!(n >= 1, "the final wake must not be lost");
    // Periodic wakes are rate limited to one per WAKE_INTERVAL; plus the final one and slack.
    let bound = elapsed.as_millis() as usize / 33 + 3;
    assert!(n <= bound, "{n} wakes in {elapsed:?} exceeds bound {bound}");
}

/// Records whether any wake found the table already reporting itself done.
struct ObserveWakes {
    table: std::sync::OnceLock<std::sync::Weak<CsvTable>>,
    saw_done: AtomicBool,
    count: AtomicUsize,
}
impl Notifier for ObserveWakes {
    fn wake(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = self.table.get().and_then(|w| w.upgrade()) {
            if t.info().done {
                self.saw_done.store(true, Ordering::SeqCst);
            }
        }
    }
}

#[test]
fn final_wake_observes_done_state() {
    let data = big_csv(30_000);
    let (_d, p) = tmp_file(&data, "csv");
    let obs = Arc::new(ObserveWakes {
        table: Default::default(),
        saw_done: AtomicBool::new(false),
        count: AtomicUsize::new(0),
    });
    let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), obs.clone(), 64 << 10).unwrap();
    let _ = obs.table.set(Arc::downgrade(&t));
    t.wait_indexed();
    // The final wake follows the state change it announces, so it arrives just after `done` is
    // visible. Wait (condition-based, generous deadline) for a wake that saw `done`: a lost final
    // wake would leave a UI that sleeps until woken stuck on stale progress forever.
    let deadline = Instant::now() + std::time::Duration::from_secs(60);
    while !obs.saw_done.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "no wake ever observed done");
        std::thread::yield_now();
    }
    assert!(obs.count.load(Ordering::SeqCst) >= 1);
}

#[test]
fn anchors_while_indexing_are_estimates() {
    let data = big_csv(20_000);
    let (_d, p) = tmp_file(&data, "csv");
    let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), 1 << 20).unwrap();
    // Whatever the state, mapping is monotone and bounded by the estimate.
    let a = t.anchor_to_row(RowAnchor::Byte(data.len() as u64 / 2));
    let b = t.anchor_to_row(RowAnchor::Byte(data.len() as u64 - 10));
    assert!(a <= b);
    t.wait_indexed();
    let a = t.anchor_to_row(RowAnchor::Byte(data.len() as u64 / 2));
    assert!(a > 0 && a < 20_000);
}

#[test]
fn cancel_behaviour() {
    let data = big_csv(70_000);
    let (_d, p) = tmp_file(&data, "csv");
    let t = open_plain(&p, 1 << 20, true);
    let c = Cancel::new();
    c.cancel();
    assert!(matches!(
        t.scan_col(0, 0..u64::MAX, &c, &mut |_, _| {}),
        Err(CoreError::Cancelled)
    ));
    let q = SearchQuery {
        needle: "name".into(),
        case_sensitive: true,
        whole_cell: false,
        col: None,
    };
    assert!(matches!(
        t.byte_search(&q, &c, &mut |_, _| {}),
        Some(Err(CoreError::Cancelled))
    ));
    // Cancelling mid-scan stops at the next check.
    let c = Cancel::new();
    let mut seen = 0u64;
    let r = t.scan_col(0, 0..u64::MAX, &c, &mut |_, _| {
        seen += 1;
        if seen == 10 {
            c.cancel();
        }
    });
    assert!(matches!(r, Err(CoreError::Cancelled)));
    assert_eq!(seen, 1 << 16);
}

#[test]
fn drop_while_indexing_stops_thread() {
    let data = big_csv(50_000);
    let (_d, p) = tmp_file(&data, "csv");
    for _ in 0..5 {
        let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), 4096).unwrap();
        drop(t);
    }
}

// ---------------------------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------------------------

struct Feed {
    header: Option<Vec<String>>,
    rows: Vec<Vec<Raw<'static>>>,
}

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        "Sheet1"
    }
    fn cols(&self) -> Col {
        self.rows.first().map_or(0, |r| r.len() as Col)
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
                    formula: Some("SUM(A1)".into()),
                    style: 0,
                    array: None,
                })
                .collect();
            f(i as Row, &cells);
        }
        Ok(())
    }
}

fn wopts(eol: Eol, bom: bool) -> CsvWriteOptions {
    CsvWriteOptions {
        delimiter: b',',
        bom,
        eol,
        as_displayed: false,
    }
}

#[test]
fn writer_output_and_round_trip() {
    use vg_core::ErrorKind;
    let feed = Feed {
        header: Some(vec!["name".into(), "value, unit".into(), "flag".into()]),
        rows: vec![
            vec![Raw::Text("plain".into()), Raw::Number(1.0), Raw::Bool(true)],
            vec![
                Raw::Text("say \"hi\"".into()),
                Raw::Number(0.1),
                Raw::Bool(false),
            ],
            vec![
                Raw::Text(" padded ".into()),
                Raw::Number(-1e20),
                Raw::Error(ErrorKind::Div0),
            ],
            vec![
                Raw::Text("multi\nline".into()),
                Raw::Empty,
                Raw::Text("=1+2".into()),
            ],
        ],
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.csv");
    std::fs::write(&out, b"old contents").unwrap();
    let last = std::sync::Mutex::new(0.0f32);
    write_csv(&feed, &out, &wopts(Eol::CrLf, true), &Cancel::new(), &|p| {
        *last.lock().unwrap() = p
    })
    .unwrap();
    assert_eq!(*last.lock().unwrap(), 1.0);
    assert!(!dir.path().join("out.csv.tmp").exists());
    let bytes = std::fs::read(&out).unwrap();
    let want = "\u{feff}name,\"value, unit\",flag\r\nplain,1,TRUE\r\n\"say \"\"hi\"\"\",0.1,FALSE\r\n\" padded \",-1E+20,#DIV/0!\r\n\"multi\nline\",,=1+2\r\n";
    assert_eq!(String::from_utf8(bytes).unwrap(), want);
    // Read back.
    let t = CsvTable::open(&out, CsvOptions::default(), noop()).unwrap();
    t.wait_indexed();
    assert!(t.sniffed().bom);
    assert!(t.sniffed().has_header);
    assert_eq!(t.header(1), "value, unit");
    assert_eq!(
        texts(&t),
        vec![
            vec!["plain", "1", "TRUE"],
            vec!["say \"hi\"", "0.1", "FALSE"],
            vec![" padded ", "-1E+20", "#DIV/0!"],
            vec!["multi\nline", "", "=1+2"],
        ]
    );
}

#[test]
fn writer_cancel_leaves_target_untouched() {
    let feed = Feed {
        header: None,
        rows: (0..200_000)
            .map(|i| vec![Raw::Number(i as f64), Raw::Text("x".into())])
            .collect(),
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("keep.csv");
    std::fs::write(&out, b"original").unwrap();
    let c = Cancel::new();
    let cc = c.clone();
    let r = write_csv(&feed, &out, &wopts(Eol::Lf, false), &c, &move |_| {
        cc.cancel()
    });
    assert!(matches!(r, Err(CoreError::Cancelled)));
    assert_eq!(std::fs::read(&out).unwrap(), b"original");
    assert!(!dir.path().join("keep.csv.tmp").exists());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn writer_round_trip(rows in proptest::collection::vec(
        proptest::collection::vec("[a-z ,\"\n\r;]{0,6}", 3), 1..10)) {
        let feed = Feed {
            header: None,
            rows: rows
                .iter()
                .map(|r| r.iter().map(|s| if s.is_empty() { Raw::Empty } else { Raw::Text(s.clone().into()) }).collect())
                .collect(),
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rt.csv");
        write_csv(&feed, &out, &wopts(Eol::Lf, false), &Cancel::new(), &|_| {}).unwrap();
        let t = CsvTable::open(&out, CsvOptions { delimiter: Some(b','), has_header: Some(false), ..Default::default() }, noop()).unwrap();
        t.wait_indexed();
        let got = all_rows(&t, 3);
        let want: Vec<Vec<Vec<u8>>> = rows.iter().map(|r| r.iter().map(|s| s.as_bytes().to_vec()).collect()).collect();
        prop_assert_eq!(got, want);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    /// Same contract as the `csv_read` fuzz target: arbitrary bytes (any encoding guess, any
    /// sniffed dialect) never panic through any TableSource path.
    #[test]
    fn arbitrary_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..200), chunk in 1usize..40) {
        let (_d, p) = tmp_file(&data, "csv");
        let t = CsvTable::open_with_chunk(&p, CsvOptions::default(), noop(), chunk).unwrap();
        let _ = t.anchor_to_row(RowAnchor::Byte(data.len() as u64 / 2));
        t.wait_indexed();
        let info = t.info();
        let cols = info.cols + 1;
        t.read(0..info.rows + 1, 0..cols, &mut |_, c| assert_eq!(c.len(), cols as usize)).unwrap();
        for c in 0..cols.min(3) {
            let _ = t.col_hint(c);
            t.scan_col(c, 0..u64::MAX, &Cancel::new(), &mut |_, _| {}).unwrap();
        }
        let q = SearchQuery { needle: "a".into(), case_sensitive: false, whole_cell: false, col: None };
        if let Some(r) = t.byte_search(&q, &Cancel::new(), &mut |r, _| assert!(r < info.rows)) {
            r.unwrap();
        }
        let parts = t.partition(3);
        prop_assert_eq!(parts.iter().map(|r| r.end - r.start).sum::<u64>(), info.rows);
    }
}

#[test]
fn fields_over_a_cells_capacity_are_cut_in_utf16_units_with_a_note() {
    use vg_core::MAX_CELL_CHARS;
    let ascii = "a".repeat(MAX_CELL_CHARS + 5);
    // 32,766 ASCII + a 4-byte char (2 units) fits exactly; the next one would not.
    let edge = format!(
        "{}{}{}",
        "b".repeat(MAX_CELL_CHARS - 2),
        "\u{1F600}",
        "\u{1F600}"
    );
    let data = format!("h1,h2\n{ascii},ok\n\"{edge}\",ok\nshort,ok\n");
    let (_d, p) = tmp_file(data.as_bytes(), "csv");
    let t = open_plain(&p, 1 << 20, true);
    t.wait_indexed();
    assert!(
        t.read_notes().is_empty(),
        "nothing is cut before it is read"
    );
    let mut rows: Vec<Vec<String>> = Vec::new();
    t.read(0..3, 0..2, &mut |_, cells| {
        rows.push(
            cells
                .iter()
                .map(|c| match c {
                    Raw::Text(s) => s.to_string(),
                    v => panic!("{v:?}"),
                })
                .collect(),
        )
    })
    .unwrap();
    let text = |r: usize, c: usize| rows[r][c].clone();
    assert_eq!(text(0, 0).len(), MAX_CELL_CHARS);
    assert_eq!(text(0, 1), "ok");
    let e = text(1, 0);
    assert_eq!(e.encode_utf16().count(), MAX_CELL_CHARS);
    assert!(e.ends_with('\u{1F600}'), "the char that fits stays whole");
    assert_eq!(text(2, 0), "short");
    let notes = t.read_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("32767"));
    assert_eq!(t.warnings().len(), 1);
}
