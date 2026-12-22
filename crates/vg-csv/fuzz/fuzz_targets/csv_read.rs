//! Opening and reading arbitrary bytes (any BOM / encoding guess / sniffed dialect, optionally
//! forced options) must never panic through any TableSource path, also while the background
//! indexer is still running, and must keep the basic invariants.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, RowAnchor, SearchQuery, TableSource};

#[path = "common/mod.rs"]
mod common;
use common::Ctl;

const BOMS: [&[u8]; 4] = [b"", b"\xEF\xBB\xBF", b"\xFF\xFE", b"\xFE\xFF"];
const ENCODINGS: [Option<&str>; 6] = [
    None,
    None,
    Some("utf-8"),
    Some("utf-16le"),
    Some("utf-16be"),
    Some("windows-1252"),
];

fuzz_target!(|data: &[u8]| {
    let mut c = Ctl { data };
    let ctl = c.u8();
    let opt = c.u8();
    let needle_sel = c.u8();
    let body = c.rest();
    let chunk = 1 + (ctl & 0x3f) as usize;
    let mut buf = BOMS[(opt & 3) as usize].to_vec();
    buf.extend_from_slice(body);
    let path = common::scratch_file("read.csv");
    if std::fs::write(&path, &buf).is_err() {
        return;
    }
    let opts = vg_csv::CsvOptions {
        delimiter: if opt & 0x04 != 0 {
            Some(b"\t,;| a\0"[(needle_sel % 7) as usize])
        } else {
            None
        },
        quote: if opt & 0x08 != 0 { b'\'' } else { b'"' },
        has_header: match (opt >> 4) & 3 {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        encoding: ENCODINGS
            [(opt >> 6) as usize % ENCODINGS.len() + if ctl & 0x40 != 0 { 2 } else { 0 }]
        .map(str::to_string),
        threads: 1 + (ctl >> 7) as usize,
    };
    let _ = vg_csv::sniff(&buf);
    let _ = vg_csv::index_records(&buf, b'"');
    let Ok(t) = vg_csv::CsvTable::open_with_chunk(&path, opts, Arc::new(NoopNotifier), chunk)
    else {
        return;
    };
    // While indexing: every path must answer without blocking or panicking.
    let early = t.info();
    let _ = t.row_to_anchor(1);
    let _ = t.row_to_anchor(early.rows + 5);
    let _ = t.anchor_to_row(RowAnchor::Byte(buf.len() as u64 / 2));
    let _ = t.anchor_to_row(RowAnchor::Byte(u64::MAX));
    let _ = t.estimated_rows();
    let early_cols = 0..early.cols + 1;
    let mut early_rows = Vec::new();
    t.read(0..early.rows + 2, early_cols.clone(), &mut |r, cells| {
        assert_eq!(r as usize, early_rows.len());
        assert_eq!(cells.len(), early.cols as usize + 1);
        early_rows.push(cells.iter().map(common::raw_text).collect::<Vec<_>>());
    })
    .unwrap();
    let early_header: Vec<_> = early_cols
        .clone()
        .map(|c| t.header(c).into_owned())
        .collect();
    t.wait_indexed();
    // Rows (and a complete header) handed out while indexing never change afterwards.
    let mut k = 0;
    t.read(
        0..early_rows.len() as u64,
        early_cols.clone(),
        &mut |r, cells| {
            let now: Vec<_> = cells.iter().map(common::raw_text).collect();
            assert_eq!(
                now, early_rows[r as usize],
                "row {r} changed after indexing"
            );
            k += 1;
        },
    )
    .unwrap();
    assert_eq!(k, early_rows.len());
    let late_header: Vec<_> = early_cols.map(|c| t.header(c).into_owned()).collect();
    // A header cut by the transcoded head reads as column letters until it is refined, once,
    // possibly between two of the calls above.
    for (c, (e, l)) in early_header.iter().zip(&late_header).enumerate() {
        assert!(
            e == l || *e == vg_core::col_name(c as u32),
            "header {c} changed after indexing: {e:?} -> {l:?}"
        );
    }
    let info = t.info();
    assert!(info.rows_exact);
    assert!(info.rows >= early.rows);
    assert_eq!(t.estimated_rows(), info.rows);
    let _ = t.warnings();
    let _ = t.invalid_utf8_at();
    let _ = t.byte_len();
    let cols = info.cols + 2;
    let mut n = 0;
    t.read(0..info.rows + 2, 0..cols, &mut |r, cells| {
        assert_eq!(r, n);
        n += 1;
        assert_eq!(cells.len(), cols as usize)
    })
    .unwrap();
    assert_eq!(n, info.rows);
    t.read(
        info.rows / 2..info.rows,
        1..u32::MAX.min(cols + 1),
        &mut |_, _| {},
    )
    .unwrap();
    for c in 0..cols.min(4) {
        let _ = t.header(c);
        let _ = t.col_hint(c);
        let mut k = 0;
        t.scan_col(c, 0..u64::MAX, &Cancel::new(), &mut |_, _| k += 1)
            .unwrap();
        assert_eq!(k, info.rows);
    }
    let parts = t.partition(1 + (ctl as usize & 7));
    assert_eq!(
        parts.iter().map(|p| p.end - p.start).sum::<u64>(),
        info.rows
    );
    for p in parts {
        t.read(p, 0..1, &mut |_, _| {}).unwrap();
    }
    for b in [0, buf.len() as u64 / 3, buf.len() as u64, u64::MAX] {
        assert!(t.anchor_to_row(RowAnchor::Byte(b)) <= info.rows);
    }
    let needle: String = ["a", "A", "1", ",", " ", "\u{e9}", "\u{fffd}", "ab"]
        [(needle_sel >> 3) as usize & 7]
        .into();
    let q = SearchQuery {
        needle,
        case_sensitive: ctl & 0x40 != 0,
        whole_cell: needle_sel & 1 != 0,
        col: if needle_sel & 2 != 0 { Some(1) } else { None },
    };
    let mut last = None;
    if let Some(r) = t.byte_search(&q, &Cancel::new(), &mut |r, c| {
        assert!(r < info.rows);
        assert!(Some((r, c)) > last, "hits in file order, once each");
        last = Some((r, c));
    }) {
        r.unwrap();
    }
});
