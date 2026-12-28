//! The background shared-strings thread must end when the open fails, the book is dropped or
//! the load is cancelled. Threads are counted through `/proc`, so these tests (which share one
//! process) run one at a time.
#![cfg(target_os = "linux")]
mod common;
use common::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vg_core::{Cancel, CoreError, NoopNotifier};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn sst_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .filter(|c| c.trim() == "vg-xlsx-sst")
        .count()
}

fn wait_no_parser(what: &str) {
    let t0 = Instant::now();
    while sst_threads() > 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "the parser thread outlived {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn items(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("<si><t>shared string number {i}</t></si>"))
        .collect()
}

fn opts(max_cells: Option<u64>) -> ReadOptions {
    ReadOptions {
        sst_inline_limit: 0,
        max_cells,
        ..Default::default()
    }
}

#[test]
fn cancel_ends_the_parser_thread() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let items = items(1_500_000);
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let d = r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#;
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(d, "")).build();
    let cancel = Cancel::new();
    let book = open_workbook_bytes(bytes, &opts(None), &cancel, Arc::new(NoopNotifier)).unwrap();
    assert_eq!(
        cell(&*book.sheet_table(0), 0, 0),
        text("shared string number 0")
    );
    assert_eq!(
        sst_threads(),
        1,
        "the first rows do not wait for the parser"
    );
    cancel.cancel();
    wait_no_parser("the cancel");
}

#[test]
fn a_failed_open_stops_the_parser() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let items = items(1_500_000);
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let d =
        r#"<row r="1"><c r="A1"><v>1</v></c><c r="B1"><v>2</v></c><c r="C1"><v>3</v></c></row>"#;
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(d, "")).build();
    // max_cells fails the open after the parser thread was started.
    let r = open_workbook_bytes(
        bytes,
        &opts(Some(1)),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    );
    assert!(matches!(r, Err(CoreError::Unsupported(_))));
    drop(r);
    wait_no_parser("a failed open");
}

/// Opens a book of 1.5 million strings whose sheet is `rows`, drops it and checks that the parser
/// ends long before it could have read them all. The caller's Cancel is never fired.
fn dropped_book_stops_the_parser(rows: &str) {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let items = items(1_500_000);
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let bytes = Book::new()
        .sst(&refs)
        .sheet("S", sheet_xml(rows, ""))
        .build();
    let open = || {
        open_workbook_bytes(
            bytes.clone(),
            &opts(None),
            &Cancel::new(),
            Arc::new(NoopNotifier),
        )
        .unwrap()
    };
    let t0 = Instant::now();
    let book = open();
    book.sheet_table(0).wait_loaded().unwrap();
    drop(book);
    wait_no_parser("a finished load");
    let whole = t0.elapsed();

    let t0 = Instant::now();
    let book = open();
    // The loader has read what it can by now and waits for the parser.
    std::thread::sleep(whole / 10);
    assert!(!book.sheet_table(0).is_loaded());
    drop(book);
    wait_no_parser("the dropped book");
    let stopped = t0.elapsed();
    assert!(
        stopped < whole / 2,
        "the parser read on after the drop: {stopped:?} of {whole:?}"
    );
}

#[test]
fn dropping_the_book_stops_the_parser() {
    // The sheet is read at once; its loader waits for the end of the strings.
    dropped_book_stops_the_parser(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#);
}

#[test]
fn dropping_the_book_while_a_loader_needs_a_string_stops_the_parser() {
    // The first rows use string 0; the loader blocks on the last row's string.
    let mut d = String::new();
    for r in 1..=1000u32 {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#
        ));
    }
    d.push_str(r#"<row r="1001"><c r="A1001" t="s"><v>1499999</v></c></row>"#);
    dropped_book_stops_the_parser(&d);
}

#[test]
fn cancel_while_a_loader_waits_ends_the_load() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let items = items(1_500_000);
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    // The first rows use string 0; the last row needs one near the end of the part, so the
    // loader blocks there until the parser gets that far.
    let mut d = String::new();
    for r in 1..=1000u32 {
        d.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#
        ));
    }
    d.push_str(r#"<row r="1001"><c r="A1001" t="s"><v>1400000</v></c></row>"#);
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(&d, "")).build();
    let cancel = Cancel::new();
    let book = open_workbook_bytes(bytes, &opts(None), &cancel, Arc::new(NoopNotifier)).unwrap();
    let t = book.sheet_table(0);
    assert!(!t.is_loaded(), "the loader must be waiting for its string");
    let t0 = Instant::now();
    cancel.cancel();
    let r = t.wait_loaded();
    assert!(matches!(r, Err(CoreError::Cancelled)), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    wait_no_parser("the cancel");
}
