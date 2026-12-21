//! Opening and reading arbitrary bytes must never panic, through every TableSource path.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, RowAnchor, SearchQuery, TableSource};

fuzz_target!(|data: &[u8]| {
    let Some((&ctl, buf)) = data.split_first() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("vg-csv-fuzz-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("input.csv");
    if std::fs::write(&path, buf).is_err() {
        return;
    }
    let chunk = 1 + (ctl & 0x3f) as usize;
    let Ok(t) = vg_csv::CsvTable::open_with_chunk(
        &path,
        vg_csv::CsvOptions::default(),
        Arc::new(NoopNotifier),
        chunk,
    ) else {
        return;
    };
    let _ = t.info();
    let _ = t.row_to_anchor(1);
    let _ = t.anchor_to_row(RowAnchor::Byte(buf.len() as u64 / 2));
    t.wait_indexed();
    let info = t.info();
    let cols = info.cols + 2;
    t.read(0..info.rows + 2, 0..cols, &mut |_, cells| {
        assert_eq!(cells.len(), cols as usize)
    })
    .unwrap();
    for c in 0..cols.min(4) {
        let _ = t.header(c);
        let _ = t.col_hint(c);
        t.scan_col(c, 0..u64::MAX, &Cancel::new(), &mut |_, _| {})
            .unwrap();
    }
    for p in t.partition(3) {
        t.read(p, 0..1, &mut |_, _| {}).unwrap();
    }
    let _ = t.anchor_to_row(RowAnchor::Byte(buf.len() as u64 / 2));
    let q = SearchQuery {
        needle: "a".into(),
        case_sensitive: ctl & 0x40 != 0,
        whole_cell: ctl & 0x80 != 0,
        col: None,
    };
    let _ = t.byte_search(&q, &Cancel::new(), &mut |r, _| assert!(r < info.rows));
});
