//! Regression tests for inputs found by the cargo-fuzz targets in `crates/vg-csv/fuzz`.
//! Each test carries the minimised input inline and names the target that found it.
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{Cancel, Col, Eol, NoopNotifier, OutCell, Raw, Result, Row, SheetFeed, TableSource};
use vg_csv::{CsvOptions, CsvTable, CsvWriteOptions};

fn tmp_file(data: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.csv");
    std::fs::write(&p, data).unwrap();
    (dir, p)
}

fn open(p: &Path, opts: CsvOptions, chunk: usize) -> Arc<CsvTable> {
    let t = CsvTable::open_with_chunk(p, opts, Arc::new(NoopNotifier), chunk).unwrap();
    t.wait_indexed();
    t
}

fn texts(t: &CsvTable, cols: Col) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    t.read(0..u64::MAX, 0..cols, &mut |_, cells| {
        out.push(
            cells
                .iter()
                .map(|c| match c {
                    Raw::Text(s) => s.to_string(),
                    _ => String::new(),
                })
                .collect(),
        )
    })
    .unwrap();
    out
}

/// table_diff: a BOM-less UTF-16 file whose first transcoded head is empty (head smaller than
/// one code unit) lost its first record: record 0 was only pushed when the head had bytes.
#[test]
fn transcoded_file_with_empty_head_keeps_first_record() {
    // UTF-16BE without BOM (NUL-pattern heuristic): "b\n".
    let (_d, p) = tmp_file(b"\0b\0\n");
    for chunk in [1, 2, 3, 64] {
        let opts = CsvOptions {
            delimiter: Some(b','),
            has_header: Some(false),
            ..Default::default()
        };
        let t = open(&p, opts, chunk);
        assert_eq!(t.sniffed().encoding, "utf-16be");
        assert_eq!(t.info().rows, 1, "chunk {chunk}");
        assert_eq!(texts(&t, 1), vec![vec!["b".to_string()]], "chunk {chunk}");
    }
}

/// table_diff: the header of a non-UTF-8 file was taken from the transcoded head only, so a
/// header record longer than the head came out truncated.
#[test]
fn header_longer_than_transcoded_head_is_complete() {
    // windows-1252 "\u{fe}\u{ff}" (forced), header row only, head of one input byte.
    let (_d, p) = tmp_file(b"\xfe\xff");
    let opts = CsvOptions {
        delimiter: Some(b','),
        has_header: Some(true),
        encoding: Some("windows-1252".into()),
        ..Default::default()
    };
    let t = open(&p, opts, 1);
    assert_eq!(t.header(0), "\u{fe}\u{ff}");
    assert_eq!(t.info().rows, 0);

    // Same with a real UTF-16LE file and a multi-field header split across the head.
    let mut f = vec![0xFF, 0xFE];
    for u in "name,value\n1,2\n".encode_utf16() {
        f.extend_from_slice(&u.to_le_bytes());
    }
    let (_d2, p2) = tmp_file(&f);
    for chunk in [1, 3, 7, 16] {
        let opts = CsvOptions {
            delimiter: Some(b','),
            has_header: Some(true),
            ..Default::default()
        };
        let t = open(&p2, opts, chunk);
        assert_eq!((t.header(0), t.header(1)), ("name".into(), "value".into()));
        assert_eq!(texts(&t, 2), vec![vec!["1".to_string(), "2".to_string()]]);
    }
}

struct Feed(Vec<Vec<String>>, Option<Vec<String>>);

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        "t"
    }
    fn cols(&self) -> Col {
        self.0.iter().map(Vec::len).max().unwrap_or(0) as Col
    }
    fn rows(&self) -> u64 {
        self.0.len() as u64
    }
    fn header(&self) -> Option<Vec<String>> {
        self.1.clone()
    }
    fn for_each_row(&self, _: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        for (r, row) in self.0.iter().enumerate() {
            let cells: Vec<OutCell<'_>> = row
                .iter()
                .map(|s| OutCell {
                    value: Raw::Text(Cow::Borrowed(s)),
                    formula: None,
                    style: 0,
                    array: None,
                })
                .collect();
            f(r as Row, &cells);
        }
        Ok(())
    }
}

/// roundtrip: a first cell starting with U+FEFF, written without a BOM, produced a file that
/// starts with the UTF-8 BOM bytes, which the reader (like Excel) strips as a byte-order mark.
#[test]
fn leading_zero_width_no_break_space_survives_round_trip() {
    for (bom, header) in [
        (false, None),
        (true, None),
        (false, Some(vec!["\u{feff}h".into()])),
    ] {
        let rows = vec![vec!["\u{feff}h1".to_string(), "x".into()]];
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("o.csv");
        let wopts = CsvWriteOptions {
            delimiter: b',',
            bom,
            eol: Eol::Lf,
            as_displayed: false,
        };
        let has_header = header.is_some();
        let feed = Feed(rows.clone(), header.clone());
        vg_csv::write_csv(&feed, &out, &wopts, &Cancel::new(), &|_| {}).unwrap();
        for encoding in [None, Some("utf-8".to_string())] {
            let opts = CsvOptions {
                delimiter: Some(b','),
                has_header: Some(has_header),
                encoding,
                ..Default::default()
            };
            let t = open(&out, opts, 64);
            assert!(t.warnings().is_empty(), "{:?}", t.warnings());
            if let Some(h) = &header {
                assert_eq!(t.header(0), h[0]);
            }
            assert_eq!(texts(&t, 2), rows, "bom {bom}");
        }
    }
}

/// table_diff: with the header cut by the transcoded head and no data rows, `info().cols`
/// stayed at the width of the (empty) head sample instead of the header's field count.
#[test]
fn width_counts_a_header_read_after_the_head() {
    // UTF-16LE BOM, then "\0" and "a,b,c" as header only; heads of 1..=3 input bytes.
    let mut f = vec![0xFF, 0xFE, 0, 0];
    let (_d, p) = tmp_file(&f);
    let opts = CsvOptions {
        delimiter: Some(b','),
        has_header: Some(true),
        threads: 1,
        ..Default::default()
    };
    let t = open(&p, opts.clone(), 1);
    assert_eq!((t.info().rows, t.info().cols), (0, 1));
    f.truncate(2);
    for u in "a,b,c".encode_utf16() {
        f.extend_from_slice(&u.to_le_bytes());
    }
    let (_d2, p2) = tmp_file(&f);
    for chunk in [1, 2, 3] {
        let t = open(&p2, opts.clone(), chunk);
        assert_eq!((t.info().rows, t.info().cols), (0, 3), "chunk {chunk}");
        assert_eq!(t.header(2), "c");
    }
}

/// Review follow-up: a complete header record whose line break is the last byte of the
/// transcoded head is read inside `open`, not deferred to the background transcode.
#[test]
fn header_ending_at_the_head_boundary_is_available_at_open() {
    let mut f = vec![0xFF, 0xFE];
    let mut text = String::from("name,value\n");
    for i in 0..200_000 {
        text.push_str(&format!("{i},x\n"));
    }
    for u in text.encode_utf16() {
        f.extend_from_slice(&u.to_le_bytes());
    }
    let (_d, p) = tmp_file(&f);
    let opts = CsvOptions {
        delimiter: Some(b','),
        has_header: Some(true),
        ..Default::default()
    };
    // 22 input bytes = the 11 UTF-16 code units of "name,value\n", ending at the line break.
    let t = CsvTable::open_with_chunk(&p, opts, Arc::new(NoopNotifier), 22).unwrap();
    assert_eq!((t.header(0), t.header(1)), ("name".into(), "value".into()));
    t.wait_indexed();
    assert_eq!(t.info().rows, 200_000);
    assert_eq!(t.header(1), "value");
}
