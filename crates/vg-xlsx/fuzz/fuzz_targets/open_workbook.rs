//! `open_workbook` on arbitrary bytes must not panic or allocate unboundedly.
//!
//! Run (nightly): `cd crates/vg-xlsx && cargo +nightly fuzz run open_workbook
//! fuzz/corpus/open_workbook ../../testdata/xlsx` so mutations start from the valid hand-made
//! fixtures (the corpus directory itself is git-ignored). Memory is bounded by the per-part
//! decompression ratio guard, the per-cell text cap and `max_cells` below.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, WorkbookSource};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

fuzz_target!(|data: &[u8]| {
    let opts = ReadOptions {
        max_cells: Some(1 << 20),
        ..Default::default()
    };
    let Ok(book) =
        open_workbook_bytes(data.to_vec(), &opts, &Cancel::new(), Arc::new(NoopNotifier))
    else {
        return;
    };
    let _ = book.wait_all();
    let _ = book.dropped_on_save();
    let _ = (
        book.props(),
        book.defined_names(),
        book.styles(),
        book.warnings(),
    );
    for i in 0..book.sheets().len().min(16) {
        let t = book.sheet(i);
        let info = t.info();
        let _ = t.read(0..info.rows.min(64), 0..info.cols.min(64), &mut |_, _| {});
        for r in 0..info.rows.min(16) {
            for c in 0..info.cols.min(16) {
                let _ = (t.formula(r, c), t.style(r, c));
            }
        }
        for c in 0..info.cols.min(8) {
            let _ = t.col_hint(c);
        }
    }
});
