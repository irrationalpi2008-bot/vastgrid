//! Prints the PR's performance numbers: writer cells/s, reader time and sheet-XML MB/s for a
//! generated numeric sheet, and the store's bytes per cell.
//!
//! `cargo run --release -p vg-xlsx --example perf -- [rows] [cols]` (default 1048576 x 20).
//! Measure peak RSS externally, e.g. `/usr/bin/time -v target/release/examples/perf`.
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use vg_core::{
    Cancel, Col, NoopNotifier, OutCell, Raw, Result, Row, SheetFeed, StyleSheet, WorkbookSource,
};
use vg_xlsx::{open_workbook, write_workbook, ReadOptions, WriteBook, WriteOptions};

struct Gen(u64, Col);
impl SheetFeed for Gen {
    fn name(&self) -> &str {
        "Perf"
    }
    fn cols(&self) -> Col {
        self.1
    }
    fn rows(&self) -> u64 {
        self.0
    }
    fn for_each_row(&self, _: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let mut buf = Vec::with_capacity(self.1 as usize);
        for r in 0..self.0 {
            buf.clear();
            for c in 0..self.1 {
                let x = (r * self.1 as u64 + c as u64) as f64;
                buf.push(OutCell {
                    value: Raw::Number(if c % 2 == 0 { x } else { x / 8.0 }),
                    formula: None,
                    style: 0,
                    array: None,
                });
            }
            f(r, &buf);
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    let a: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    let rows = a.first().copied().unwrap_or(1_048_576);
    let cols = a.get(1).copied().unwrap_or(20) as Col;
    let cells = rows * cols as u64;
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("perf.xlsx");
    let st = StyleSheet::default();
    let feed = Gen(rows, cols);
    let feeds: [&dyn SheetFeed; 1] = [&feed];
    let t = Instant::now();
    write_workbook(
        &p,
        &WriteBook {
            sheets: &feeds,
            styles: &st,
            names: &[],
            tables: &[],
            keep: None,
        },
        &WriteOptions::default(),
        &Cancel::new(),
        &|_| {},
    )?;
    let w = t.elapsed().as_secs_f64();
    let zipped = std::fs::metadata(&p)?.len();
    let mut z = zip::ZipArchive::new(std::fs::File::open(&p)?)
        .map_err(|e| vg_core::CoreError::Parse(e.to_string()))?;
    let xml_bytes = z
        .by_name("xl/worksheets/sheet1.xml")
        .map_err(|e| vg_core::CoreError::Parse(e.to_string()))?
        .size();
    // Raw inflate speed, to separate decompression from parsing.
    let t = Instant::now();
    let mut sink = vec![0u8; 1 << 16];
    let mut f = z
        .by_name("xl/worksheets/sheet1.xml")
        .map_err(|e| vg_core::CoreError::Parse(e.to_string()))?;
    while f.read(&mut sink)? > 0 {}
    let inflate = t.elapsed().as_secs_f64();
    drop(f);
    let t = Instant::now();
    let book = open_workbook(
        &p,
        &ReadOptions::default(),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )?;
    let first = t.elapsed().as_secs_f64();
    book.wait_all()?;
    let r = t.elapsed().as_secs_f64();
    assert_eq!(book.sheet(0).info().rows, rows);
    let mem = book.memory_bytes();
    println!(
        "grid: {rows} x {cols} = {cells} cells; xlsx {:.1} MB, sheet XML {:.1} MB",
        zipped as f64 / 1e6,
        xml_bytes as f64 / 1e6
    );
    println!("write: {w:.2} s = {:.2} M cells/s", cells as f64 / w / 1e6);
    println!("read: first rows after {:.1} ms, all rows {r:.2} s = {:.0} MB/s of sheet XML ({:.0} MB/s inflate only)", first * 1e3, xml_bytes as f64 / r / 1e6, xml_bytes as f64 / inflate / 1e6);
    println!(
        "store: {:.1} MB = {:.1} bytes/cell",
        mem as f64 / 1e6,
        mem as f64 / cells as f64
    );
    Ok(())
}
