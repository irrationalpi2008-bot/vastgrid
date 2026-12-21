//! The chunked two-pass indexer must agree with the sequential canonical scanner for every
//! input and chunk size (the first byte picks the chunk size and delimiter).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&ctl, buf)) = data.split_first() else {
        return;
    };
    let chunk = 1 + (ctl & 0x1f) as usize;
    let delim = [b',', b';', b'\t', b'|'][(ctl >> 5) as usize & 3];
    let reference = vg_csv::index_records_reference(buf, delim, b'"');
    assert_eq!(
        vg_csv::index_records_with(buf, delim, b'"', chunk),
        reference
    );
    let all = vg_csv::index_records(buf, b'"');
    assert!(all.windows(2).all(|w| w[0] < w[1]));
    assert!(all.iter().all(|&s| (s as usize) < buf.len()));
});
