//! Writer round trip: cells built from the input are written with `write_csv` (any delimiter,
//! EOL, BOM, optional header) and re-read with `CsvTable`; text must come back unchanged and
//! numbers must re-parse to the same value.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::borrow::Cow;
use std::sync::Arc;
use vg_core::{
    Cancel, Col, Eol, ErrorKind, NoopNotifier, OutCell, Raw, Result, Row, SheetFeed, TableSource,
};

#[path = "common/mod.rs"]
mod common;
use common::{raw_text, Ctl};

#[derive(Clone, Debug)]
enum Cell {
    Empty,
    Text(String),
    Num(f64),
    Bool(bool),
    Err(ErrorKind),
}

struct Feed {
    header: Option<Vec<String>>,
    rows: Vec<Vec<Cell>>,
}

impl SheetFeed for Feed {
    fn name(&self) -> &str {
        "fuzz"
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
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        for (r, row) in self.rows.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(vg_core::CoreError::Cancelled);
            }
            let cells: Vec<OutCell<'_>> = row
                .iter()
                .map(|c| OutCell {
                    value: match c {
                        Cell::Empty => Raw::Empty,
                        Cell::Text(s) => Raw::Text(Cow::Borrowed(s)),
                        Cell::Num(v) => Raw::Number(*v),
                        Cell::Bool(b) => Raw::Bool(*b),
                        Cell::Err(e) => Raw::Error(*e),
                    },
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

const ERRORS: [ErrorKind; 4] = [
    ErrorKind::Div0,
    ErrorKind::Value,
    ErrorKind::Ref,
    ErrorKind::NA,
];

/// Splits the body into rows (0xFF) and cells (0xFE); a cell's first byte picks its kind.
fn build(body: &[u8]) -> Vec<Vec<Cell>> {
    body.split(|&b| b == 0xFF)
        .map(|row| {
            row.split(|&b| b == 0xFE)
                .map(|cell| match cell.split_first() {
                    None => Cell::Empty,
                    Some((&0xFD, rest)) if rest.len() >= 8 => {
                        Cell::Num(f64::from_le_bytes(rest[..8].try_into().unwrap()))
                    }
                    Some((&0xFC, rest)) => Cell::Bool(rest.first().is_some_and(|b| b & 1 == 1)),
                    Some((&0xFB, rest)) => {
                        Cell::Err(ERRORS[rest.first().map_or(0, |&b| b as usize & 3)])
                    }
                    _ => Cell::Text(String::from_utf8_lossy(cell).into_owned()),
                })
                .collect()
        })
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let mut c = Ctl { data };
    let opt = c.u8();
    let dsel = c.u8();
    let body = c.rest();
    let delim = if dsel & 0x80 == 0 {
        [b',', b';', b'\t', b'|'][(dsel & 3) as usize]
    } else {
        dsel.wrapping_mul(3)
    };
    if matches!(delim, b'"' | b'\n' | b'\r') {
        return;
    }
    let mut rows = build(body);
    let header = if opt & 1 != 0 && !rows.is_empty() {
        let h = rows.remove(0);
        Some(
            h.into_iter()
                .map(|c| match c {
                    Cell::Text(s) => s,
                    _ => String::new(),
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let feed = Feed { header, rows };
    let wopts = vg_csv::CsvWriteOptions {
        delimiter: delim,
        bom: opt & 2 != 0,
        eol: if opt & 4 != 0 { Eol::CrLf } else { Eol::Lf },
        as_displayed: false,
    };
    let out = common::scratch_file("roundtrip.csv");
    vg_csv::write_csv(&feed, &out, &wopts, &Cancel::new(), &|_| {}).expect("write");
    let chunk = 1 + (opt >> 3) as usize;
    let ropts = vg_csv::CsvOptions {
        delimiter: Some(delim),
        has_header: Some(feed.header.is_some()),
        encoding: Some("utf-8".into()),
        ..Default::default()
    };
    let t = vg_csv::CsvTable::open_with_chunk(&out, ropts, Arc::new(NoopNotifier), chunk)
        .expect("open written file");
    t.wait_indexed();
    assert!(
        t.warnings().is_empty(),
        "writer output parses cleanly: {:?}",
        t.warnings()
    );
    let info = t.info();
    if let Some(h) = &feed.header {
        for (i, s) in h.iter().enumerate() {
            assert_eq!(t.header(i as Col), *s, "header {i}");
        }
    }
    // A written file with no rows and no header reads back as zero rows; a lone row with no
    // cells is written as an empty line and reads back as one row of one empty cell.
    assert_eq!(info.rows, feed.rows.len() as u64, "row count");
    let cols = feed.cols().max(1) + 1;
    let mut r = 0usize;
    t.read(0..u64::MAX, 0..cols, &mut |rr, cells| {
        assert_eq!(rr as usize, r);
        let row = &feed.rows[r];
        for (ci, got) in cells.iter().enumerate() {
            let got = raw_text(got);
            match row.get(ci).unwrap_or(&Cell::Empty) {
                Cell::Empty => assert_eq!(got, None, "r{r} c{ci}"),
                Cell::Text(s) if s.is_empty() => assert_eq!(got, None, "r{r} c{ci}"),
                Cell::Text(s) => assert_eq!(got.as_deref(), Some(s.as_str()), "r{r} c{ci}"),
                Cell::Bool(b) => {
                    assert_eq!(got.as_deref(), Some(if *b { "TRUE" } else { "FALSE" }))
                }
                Cell::Err(e) => assert_eq!(got.as_deref(), Some(e.as_str())),
                Cell::Num(v) if !v.is_finite() => assert_eq!(got.as_deref(), Some("#NUM!")),
                Cell::Num(v) => {
                    let s = got.expect("number text");
                    let back: f64 = s.parse().unwrap_or_else(|_| panic!("unparsable {s:?}"));
                    assert_eq!(back, *v, "number {v:e} written as {s}");
                    // Shortest round-trip text has up to 17 significant digits; the strict
                    // classifier calls more than 15 Text (testdata/csv/UNVERIFIED.md).
                    let sig = s
                        .split(['E', 'e'])
                        .next()
                        .unwrap_or("")
                        .bytes()
                        .filter(u8::is_ascii_digit)
                        .skip_while(|&b| b == b'0')
                        .count();
                    assert!(
                        sig > 15 || vg_csv::is_number(&s),
                        "{s:?} must classify as a number"
                    );
                }
            }
        }
        r += 1;
    })
    .unwrap();
    assert_eq!(r, feed.rows.len());
});
