//! The chunked two-pass indexer must agree with the sequential canonical scanner and with an
//! independent byte-at-a-time reference parser for every input, dialect and chunk size.
//! Control bytes: chunk size, delimiter, quote.
#![no_main]
use libfuzzer_sys::fuzz_target;

#[path = "common/mod.rs"]
mod common;
use common::{reference, Ctl};

fuzz_target!(|data: &[u8]| {
    let mut c = Ctl { data };
    let chunk = 1 + (c.u8() & 0x3f) as usize;
    let dsel = c.u8();
    let qsel = c.u8();
    let buf = c.rest();
    let delim = if dsel & 0x80 == 0 {
        [b',', b';', b'\t', b'|'][(dsel & 3) as usize]
    } else {
        // Any other byte: spaces, letters, NUL, UTF-8 lead/continuation bytes.
        dsel.wrapping_mul(3)
    };
    let quote = if qsel & 1 == 0 { b'"' } else { b'\'' };
    if delim == quote || delim == b'\n' || delim == b'\r' {
        return;
    }
    let want: Vec<u64> = reference(buf, delim, quote)
        .iter()
        .map(|r| r.start as u64)
        .collect();
    assert_eq!(
        vg_csv::index_records_reference(buf, delim, quote),
        want,
        "canonical scanner vs reference"
    );
    assert_eq!(
        vg_csv::index_records_with(buf, delim, quote, chunk),
        want,
        "chunked indexer (chunk {chunk}) vs reference"
    );
    let all = vg_csv::index_records(buf, b'"');
    assert!(all.windows(2).all(|w| w[0] < w[1]));
    assert!(all.iter().all(|&s| (s as usize) < buf.len()));
    assert_eq!(all.first().is_some(), !buf.is_empty());
});
