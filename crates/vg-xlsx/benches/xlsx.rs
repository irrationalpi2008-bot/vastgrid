//! Criterion benches (not run by `cargo test`): read a generated 1,048,576 x 20 numeric sheet
//! from an in-memory zip, and write the same sheet with the streaming writer.
//!
//! `cargo bench -p vg-xlsx` (optionally `-- read` / `-- write`).
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::sync::Arc;
use vg_core::{
    Cancel, Col, NoopNotifier, OutCell, Raw, Result, Row, SheetFeed, StyleSheet, WorkbookSource,
};
use vg_xlsx::{open_workbook_bytes, write_workbook, ReadOptions, WriteBook, WriteOptions};

const ROWS: u64 = 1_048_576;
const COLS: Col = 20;

struct Gen;
impl SheetFeed for Gen {
    fn name(&self) -> &str {
        "Bench"
    }
    fn cols(&self) -> Col {
        COLS
    }
    fn rows(&self) -> u64 {
        ROWS
    }
    fn for_each_row(&self, cancel: &Cancel, f: &mut dyn FnMut(Row, &[OutCell<'_>])) -> Result<()> {
        let mut buf = Vec::with_capacity(COLS as usize);
        for r in 0..ROWS {
            if r % 65_536 == 0 && cancel.is_cancelled() {
                return Err(vg_core::CoreError::Cancelled);
            }
            buf.clear();
            for c in 0..COLS {
                let x = (r * COLS as u64 + c as u64) as f64;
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

fn write_to(p: &std::path::Path) {
    let st = StyleSheet::default();
    let feeds: [&dyn SheetFeed; 1] = [&Gen];
    write_workbook(
        p,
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
    )
    .expect("write");
}

fn benches(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join("bench.xlsx");
    write_to(&p);
    let bytes: Arc<[u8]> = std::fs::read(&p).expect("read").into();

    let mut g = c.benchmark_group("xlsx_1m_x_20");
    g.sample_size(10);
    g.throughput(Throughput::Elements(ROWS * COLS as u64));
    g.bench_function("read", |b| {
        b.iter(|| {
            let book = open_workbook_bytes(
                bytes.clone(),
                &ReadOptions::default(),
                &Cancel::new(),
                Arc::new(NoopNotifier),
            )
            .expect("open");
            book.wait_all().expect("load");
            assert_eq!(book.sheet(0).info().rows, ROWS);
        })
    });
    g.bench_function("write", |b| b.iter(|| write_to(&p)));
    g.finish();
}

criterion_group!(xlsx, benches);
criterion_main!(xlsx);
