//! Cancelling must end the background shared-strings thread. This file holds a single test so
//! that no other test of the process owns a `vg-xlsx-sst` thread.
#![cfg(target_os = "linux")]
mod common;
use common::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

fn sst_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .filter(|c| c.trim() == "vg-xlsx-sst")
        .count()
}

#[test]
fn cancel_ends_the_parser_thread() {
    let items: Vec<String> = (0..1_500_000)
        .map(|i| format!("<si><t>shared string number {i}</t></si>"))
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let d = r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#;
    let bytes = Book::new().sst(&refs).sheet("S", sheet_xml(d, "")).build();
    let cancel = Cancel::new();
    let book = open_workbook_bytes(
        bytes,
        &ReadOptions {
            sst_inline_limit: 0,
            ..Default::default()
        },
        &cancel,
        Arc::new(NoopNotifier),
    )
    .unwrap();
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
    let t0 = Instant::now();
    while sst_threads() > 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "the parser thread outlived the cancel"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
