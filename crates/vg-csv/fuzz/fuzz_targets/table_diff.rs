//! Differential check of a fully indexed `CsvTable` (opened with tiny injectable chunks) against
//! an independent reference parser: row count, every cell, single-row seeks, column scans,
//! header, width, partition, anchors and `byte_search` vs a naive decoded-cell search.
//! The input may carry any BOM and is decoded the way the table reports it was (UTF-8,
//! UTF-16, windows-1252), so transcoding is covered as well.
#![no_main]
use libfuzzer_sys::fuzz_target;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, RowAnchor, SearchQuery, TableSource};

#[path = "common/mod.rs"]
mod common;
use common::{cell_text, raw_text, reference, Ctl};

const BOMS: [&[u8]; 4] = [b"", b"\xEF\xBB\xBF", b"\xFF\xFE", b"\xFE\xFF"];

fuzz_target!(|data: &[u8]| {
    let mut c = Ctl { data };
    let chunk = 1 + (c.u8() & 0x3f) as usize;
    let opt = c.u8();
    let dsel = c.u8();
    let qsel = c.u8();
    let nlen = (c.u8() & 3) as usize + 1;
    let needle_raw: Vec<u8> = (0..nlen).map(|_| c.u8()).collect();
    let body = c.rest();
    let delim = if dsel & 0x80 == 0 {
        [b',', b';', b'\t', b'|'][(dsel & 3) as usize]
    } else {
        dsel.wrapping_mul(3)
    };
    let quote = if qsel & 1 == 0 { b'"' } else { b'\'' };
    if delim == quote || delim == b'\n' || delim == b'\r' {
        return;
    }
    let has_header = opt & 1 != 0;
    let mut file = BOMS[(opt >> 1) as usize & 3].to_vec();
    file.extend_from_slice(body);
    let forced = match (opt >> 3) & 3 {
        0 | 1 => None,
        2 => Some("utf-8".to_string()),
        _ => Some("windows-1252".to_string()),
    };
    let path = common::scratch_file("diff.csv");
    if std::fs::write(&path, &file).is_err() {
        return;
    }
    let opts = vg_csv::CsvOptions {
        delimiter: Some(delim),
        quote,
        has_header: Some(has_header),
        encoding: forced,
        threads: 1 + (opt >> 7) as usize,
    };
    let t = vg_csv::CsvTable::open_with_chunk(&path, opts, Arc::new(NoopNotifier), chunk)
        .expect("valid options must open");
    t.wait_indexed();

    // What the table should have decoded the file to.
    let sn = t.sniffed().clone();
    let enc = encoding_rs::Encoding::for_label(sn.encoding.as_bytes()).expect("known encoding");
    let bom_len = if sn.bom {
        encoding_rs::Encoding::for_bom(&file)
            .map(|(_, l)| l)
            .expect("reported BOM present")
    } else {
        0
    };
    let (utf8, data_start): (Vec<u8>, usize) = if enc == encoding_rs::UTF_8 {
        (file.clone(), bom_len)
    } else {
        let (s, _) = enc.decode_without_bom_handling(&file[bom_len..]);
        (s.into_owned().into_bytes(), 0)
    };
    assert_eq!(t.byte_len(), utf8.len() as u64, "decoded length");
    let recs = reference(&utf8[data_start..], delim, quote);
    let h = usize::from(has_header);
    let data = recs.get(h..).unwrap_or(&[]);

    let info = t.info();
    assert!(info.rows_exact);
    assert_eq!(info.has_header, has_header);
    assert_eq!(info.rows as usize, data.len(), "row count");
    let width = recs.iter().map(|r| r.fields.len()).max().unwrap_or(0);
    let cols = width as u32 + 1;
    let expect_row = |r: usize| -> Vec<Option<String>> {
        (0..cols as usize)
            .map(|c| data[r].fields.get(c).and_then(|f| cell_text(f)))
            .collect()
    };

    // Whole-table read.
    let mut n = 0usize;
    t.read(0..u64::MAX, 0..cols, &mut |r, cells| {
        assert_eq!(r as usize, n);
        let got: Vec<_> = cells.iter().map(raw_text).collect();
        assert_eq!(got, expect_row(n), "row {n}");
        n += 1;
    })
    .unwrap();
    assert_eq!(n, data.len());
    assert_eq!(t.info().cols as usize, width, "width after a full read");

    // Header.
    if has_header {
        for c in 0..cols {
            let want = recs
                .first()
                .and_then(|r| r.fields.get(c as usize))
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .unwrap_or_else(|| vg_core::col_name(c));
            assert_eq!(t.header(c), want, "header {c}");
        }
    }

    // Single-row seeks and narrow windows (checkpoint seek + record skips).
    let step = (data.len() / 7).max(1);
    for r in (0..data.len())
        .step_by(step)
        .chain(data.len().checked_sub(1))
    {
        let c0 = (r as u32) % cols;
        let mut seen = 0;
        t.read(r as u64..r as u64 + 1, c0..cols, &mut |rr, cells| {
            assert_eq!(rr as usize, r);
            let got: Vec<_> = cells.iter().map(raw_text).collect();
            assert_eq!(
                got,
                expect_row(r)[c0 as usize..],
                "seek row {r} from col {c0}"
            );
            seen += 1;
        })
        .unwrap();
        assert_eq!(seen, 1);
    }

    // Column scans from an offset.
    for col in 0..cols.min(3) {
        let from = (data.len() / 3) as u64;
        let mut k = from as usize;
        t.scan_col(col, from..u64::MAX, &Cancel::new(), &mut |r, v| {
            assert_eq!(r as usize, k);
            assert_eq!(
                raw_text(v),
                expect_row(k)[col as usize],
                "scan {col} row {k}"
            );
            k += 1;
        })
        .unwrap();
        assert_eq!(k, data.len().max(from as usize));
    }

    // Partition: contiguous cover of 0..rows on checkpoint-aligned record boundaries.
    let parts = t.partition(1 + (qsel as usize >> 4));
    let mut at = 0;
    for p in &parts {
        assert_eq!(p.start, at);
        assert!(p.end >= p.start);
        if p.end < info.rows {
            assert_eq!((p.end + h as u64) % vg_csv::CHECKPOINT_STRIDE, 0);
        }
        at = p.end;
    }
    assert_eq!(at, info.rows);

    // Anchors: once indexing finished, byte anchors resolve to exact rows.
    assert_eq!(t.row_to_anchor(3), RowAnchor::Row(3));
    assert_eq!(t.anchor_to_row(RowAnchor::Row(7)), 7);
    let probes = [
        0,
        data_start as u64,
        utf8.len() as u64 / 2,
        utf8.len() as u64,
        u64::MAX,
    ];
    let starts: Vec<u64> = recs.iter().map(|r| (r.start + data_start) as u64).collect();
    for b in probes.into_iter().chain(starts.iter().copied()) {
        // Index of the first record starting at or after b, as a data row.
        let rec = starts.partition_point(|&s| s < b);
        let want = (rec.saturating_sub(h) as u64).min(info.rows);
        assert_eq!(t.anchor_to_row(RowAnchor::Byte(b)), want, "byte anchor {b}");
    }

    // byte_search vs naive decoded-cell search.
    let Ok(needle) = String::from_utf8(needle_raw) else {
        return;
    };
    let q = SearchQuery {
        needle: needle.clone(),
        case_sensitive: qsel & 2 != 0,
        whole_cell: qsel & 4 != 0,
        col: if qsel & 8 != 0 {
            Some(u32::from(qsel >> 4) % cols)
        } else {
            None
        },
    };
    let mut got = Vec::new();
    let Some(res) = t.byte_search(&q, &Cancel::new(), &mut |r, c| got.push((r, c))) else {
        return;
    };
    res.unwrap();
    let nb = needle.as_bytes();
    let fold = |s: &[u8]| s.to_ascii_lowercase();
    let mut want = Vec::new();
    for (r, rec) in data.iter().enumerate() {
        for (c, f) in rec.fields.iter().enumerate() {
            if q.col.is_some_and(|qc| qc as usize != c) {
                continue;
            }
            let hit = match (q.case_sensitive, q.whole_cell) {
                (true, true) => f.as_slice() == nb,
                (true, false) => memchr::memmem::find(f, nb).is_some(),
                (false, true) => f.eq_ignore_ascii_case(nb),
                (false, false) => memchr::memmem::find(&fold(f), &fold(nb)).is_some(),
            };
            if hit {
                want.push((r as u64, c as u32));
            }
        }
    }
    assert_eq!(got, want, "byte_search {q:?}");
});
