//! Criterion benches for `write_csv` (not run by `cargo test`).
//!
//! * `write/gen_feed`: a procedural 12-column feed (integers, fractions, booleans, plain text,
//!   text that needs quoting, empties) without per-row allocation, so the writer itself is
//!   measured.
//! * `write/csv_table_feed`: save of an opened `CsvTable` (read in 4096-row blocks, one
//!   `Vec<OutCell>` per row like vg-doc's save feed): the realistic "open -> save" path.
//!
//! `VG_WRITE_ROWS` sets the row count (default 1,000,000; the PR numbers use 10,000,000).
//! Throughput is reported in output bytes; rows/s is printed on stderr.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, Col, CoreError, Eol, NoopNotifier, OutCell, Raw, Row, SheetFeed, TableSource,
};
use vg_csv::{write_csv, CsvOptions, CsvTable, CsvWriteOptions};

const COLS: usize = 12;
const WORDS: [&str; 8] = [
    "alpha",
    "Zürich",
    "beta, gamma",
    "say \"hi\"",
    "lorem ipsum dolor",
    "x",
    "multi\nline",
    "0071",
];

struct GenFeed {
    rows: u64,
}

impl GenFeed {
    fn cell(r: u64, c: usize) -> Raw<'static> {
        let h = r.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ c as u64;
        match c % 6 {
            0 => Raw::Number(r as f64),
            1 => Raw::Number((h % 1_000_000) as f64 / 64.0),
            2 => Raw::Text(Cow::Borrowed(WORDS[(h % 8) as usize])),
            3 if h % 16 == 0 => Raw::Empty,
            3 => Raw::Number((h % 100_000) as f64 / 100.0),
            4 => Raw::Bool(h % 2 == 0),
            _ => Raw::Text(Cow::Borrowed(WORDS[((h >> 7) % 6) as usize])),
        }
    }
}

impl SheetFeed for GenFeed {
    fn name(&self) -> &str {
        "gen"
    }
    fn cols(&self) -> Col {
        COLS as Col
    }
    fn rows(&self) -> u64 {
        self.rows
    }
    fn header(&self) -> Option<Vec<String>> {
        Some((0..COLS).map(|c| format!("col{c}")).collect())
    }
    fn for_each_row(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        let mut cells: Vec<OutCell<'static>> = Vec::with_capacity(COLS);
        for r in 0..self.rows {
            if r % 65_536 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            cells.clear();
            cells.extend((0..COLS).map(|c| OutCell {
                value: Self::cell(r, c),
                formula: None,
                style: 0,
                array: None,
            }));
            f(r, &cells);
        }
        Ok(())
    }
}

struct TableFeed(Arc<CsvTable>);

impl SheetFeed for TableFeed {
    fn name(&self) -> &str {
        "table"
    }
    fn cols(&self) -> Col {
        self.0.info().cols
    }
    fn rows(&self) -> u64 {
        self.0.info().rows
    }
    fn header(&self) -> Option<Vec<String>> {
        let info = self.0.info();
        info.has_header.then(|| {
            (0..info.cols)
                .map(|c| self.0.header(c).into_owned())
                .collect()
        })
    }
    fn for_each_row(
        &self,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &[OutCell<'_>]),
    ) -> vg_core::Result<()> {
        let info = self.0.info();
        let mut start = 0;
        while start < info.rows {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let end = (start + 4096).min(info.rows);
            self.0.read(start..end, 0..info.cols, &mut |r, raw| {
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
            })?;
            start = end;
        }
        Ok(())
    }
}

fn opts() -> CsvWriteOptions {
    CsvWriteOptions {
        delimiter: b',',
        bom: false,
        eol: Eol::Lf,
        as_displayed: false,
    }
}

fn write_once(feed: &dyn SheetFeed, out: &Path) -> (Duration, u64) {
    let t = Instant::now();
    write_csv(feed, out, &opts(), &Cancel::new(), &|_| {}).expect("write_csv");
    let el = t.elapsed();
    let len = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    (el, len)
}

fn report(what: &str, rows: u64, el: Duration, bytes: u64) {
    let s = el.as_secs_f64();
    eprintln!(
        "{what}: {rows} rows, {:.1} MB in {s:.3} s = {:.0} MB/s, {:.2} M rows/s",
        bytes as f64 / 1e6,
        bytes as f64 / 1e6 / s,
        rows as f64 / 1e6 / s
    );
}

fn benches(c: &mut Criterion) {
    let rows: u64 = std::env::var("VG_WRITE_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("out.csv");

    let gen = GenFeed { rows };
    let (el, bytes) = write_once(&gen, &out);
    report("gen_feed warm-up", rows, el, bytes);

    // The generated file doubles as the input of the CsvTable feed.
    let input = dir.path().join("in.csv");
    std::fs::rename(&out, &input).expect("rename");
    let t = CsvTable::open(&input, CsvOptions::default(), Arc::new(NoopNotifier)).expect("open");
    t.wait_indexed();
    let table = TableFeed(t);
    let (el, tbytes) = write_once(&table, &out);
    report("csv_table_feed warm-up", rows, el, tbytes);

    let mut g = c.benchmark_group("write");
    g.sample_size(10);
    g.measurement_time(Duration::from_secs(10));
    g.throughput(Throughput::Bytes(bytes));
    g.bench_function("gen_feed", |b| {
        b.iter(|| {
            let (el, n) = write_once(&gen, &out);
            report("gen_feed", rows, el, n);
        })
    });
    g.throughput(Throughput::Bytes(tbytes));
    g.bench_function("csv_table_feed", |b| {
        b.iter(|| {
            let (el, n) = write_once(&table, &out);
            report("csv_table_feed", rows, el, n);
        })
    });
    g.finish();
}

criterion_group!(write, benches);
criterion_main!(write);
