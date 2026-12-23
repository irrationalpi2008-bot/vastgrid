//! Reads an XLSX with the vg-xlsx reader and writes it back with the writer.
//!
//! Usage: `cargo run -p vg-xlsx --example roundtrip -- in.xlsx out.xlsx`
//!
//! Prints the features that were dropped, the writer's warnings and timings. Used by the
//! conformance workflow (see the crate docs and `tests/conformance/`).
use std::sync::Arc;
use std::time::Instant;
use vg_core::{Cancel, NoopNotifier, SheetFeed, WorkbookSource};
use vg_xlsx::{
    open_workbook, write_workbook_report, ReadOptions, TableFeed, WriteBook, WriteOptions,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: roundtrip <in.xlsx> <out.xlsx>");
        std::process::exit(2);
    }
    if let Err(e) = run(&args[1], &args[2]) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(input: &str, output: &str) -> vg_core::Result<()> {
    let cancel = Cancel::new();
    let t0 = Instant::now();
    let book = open_workbook(
        input.as_ref(),
        &ReadOptions::default(),
        &cancel,
        Arc::new(NoopNotifier),
    )?;
    let t_open = t0.elapsed();
    book.wait_all()?;
    let t_load = t0.elapsed();
    let metas = book.sheets();
    let tables: Vec<_> = (0..metas.len()).map(|i| book.sheet(i)).collect();
    let cells: u64 = tables
        .iter()
        .map(|t| t.info().rows * t.info().cols as u64)
        .sum();
    let feeds: Vec<TableFeed<'_>> = tables
        .iter()
        .zip(&metas)
        .map(|(t, m)| TableFeed::new(&**t, m.name.clone()))
        .collect();
    let refs: Vec<&dyn SheetFeed> = feeds.iter().map(|f| f as &dyn SheetFeed).collect();
    let styles = book.styles();
    let names = book.defined_names();
    let list_objects = book.tables();
    let props = book.props();
    let opts = WriteOptions {
        date_system: props.date_system,
        ..WriteOptions::default()
    };
    let kept = book.kept_parts();
    let t1 = Instant::now();
    let report = write_workbook_report(
        output.as_ref(),
        &WriteBook {
            sheets: &refs,
            styles: &styles,
            names: &names,
            tables: &list_objects,
            keep: Some(&kept),
        },
        &opts,
        &cancel,
        &|_| {},
    )?;
    let t_write = t1.elapsed();
    println!(
        "read: first rows {:.3}s, all sheets {:.3}s ({} sheets, {} grid cells, ~{} MB store)",
        t_open.as_secs_f64(),
        t_load.as_secs_f64(),
        metas.len(),
        cells,
        book.memory_bytes() >> 20
    );
    println!(
        "write: {:.3}s, {} rows, {} cells, sheets {:?}",
        t_write.as_secs_f64(),
        report.rows,
        report.cells,
        report.sheets
    );
    for d in book.dropped_on_save() {
        println!("dropped: {d}");
    }
    for w in book.warnings().iter().chain(&report.warnings) {
        println!("warning: {w}");
    }
    Ok(())
}
