//! Raw-byte search over the map: parallel memmem, hits mapped to (row, col) and verified
//! against the decoded cell text, streamed in file order.
use crate::scan::{decode_field, for_each_field};
use crate::table::Inner;
use memchr::memmem;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use vg_core::{Cancel, Col, CoreError, Result, Row, SearchQuery};

/// Bytes per parallel search task.
const SEARCH_CHUNK: usize = 4 << 20;
/// Size of the first search task (first-hit latency).
const FIRST_CHUNK: usize = 64 << 10;
/// Bytes lower-cased at a time for case-insensitive search.
const FOLD_BLOCK: usize = 64 << 10;
/// Beyond this gap between hits, re-seek through the checkpoints instead of skipping records.
const RESEEK_GAP: usize = 256 << 10;

/// Does `text` match the query (`needle` already folded when case-insensitive)?
fn cell_matches(text: &[u8], needle: &[u8], q: &SearchQuery) -> bool {
    if q.case_sensitive {
        if q.whole_cell {
            text == needle
        } else {
            memmem::find(text, needle).is_some()
        }
    } else if q.whole_cell {
        text.eq_ignore_ascii_case(needle)
    } else {
        let folded = text.to_ascii_lowercase();
        memmem::find(&folded, needle).is_some()
    }
}

/// Maps sorted hit offsets to cells, walking records forward.
struct Cursor<'a> {
    inner: &'a Inner,
    rec: u64,
    start: usize,
    next: usize,
}

impl<'a> Cursor<'a> {
    fn new(inner: &'a Inner) -> Self {
        Cursor {
            inner,
            rec: 0,
            start: 0,
            next: 0,
        }
    }

    /// Positions the cursor on the record containing `off`; false if unknown.
    fn locate(&mut self, off: usize) -> bool {
        let inner = self.inner;
        let buf = inner.buf();
        let recs = inner.records();
        if self.next == 0 || off < self.start || off >= self.next + RESEEK_GAP {
            match inner.record_containing(off as u64) {
                Some((rec, p)) => {
                    self.rec = rec;
                    self.start = p;
                    self.next = crate::scan::skip_record_from(buf, p, inner.d);
                }
                None => return false,
            }
        }
        while off >= self.next && self.rec + 1 < recs {
            self.rec += 1;
            self.start = self.next;
            self.next = crate::scan::skip_record_from(buf, self.start, inner.d);
        }
        off < self.next
    }
}

fn search_chunk(
    inner: &Inner,
    a: usize,
    b: usize,
    end: usize,
    needle: &[u8],
    q: &SearchQuery,
    stop: &AtomicBool,
) -> Vec<(Row, Col)> {
    let buf = inner.buf();
    let nl = needle.len();
    let mut hits: Vec<usize> = Vec::new();
    let finder = memmem::Finder::new(needle);
    if q.case_sensitive {
        let hay = &buf[a..(b + nl - 1).min(end)];
        hits.extend(finder.find_iter(hay).map(|i| a + i).filter(|&p| p < b));
    } else {
        let mut scratch = Vec::with_capacity(FOLD_BLOCK + nl);
        let mut s = a;
        while s < b {
            if stop.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let e = (s + FOLD_BLOCK).min(b);
            let hay = &buf[s..(e + nl - 1).min(end)];
            scratch.clear();
            scratch.extend(hay.iter().map(u8::to_ascii_lowercase));
            hits.extend(finder.find_iter(&scratch).map(|i| s + i).filter(|&p| p < e));
            s = e;
        }
    }
    let mut out: Vec<(Row, Col)> = Vec::new();
    let mut cur = Cursor::new(inner);
    let d = inner.d;
    let mut last_rec = u64::MAX;
    let mut last_end = 0usize;
    for (k, &h) in hits.iter().enumerate() {
        if k % 1024 == 0 && stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        // Several hits inside a cell already reported.
        if cur.rec == last_rec && h < last_end {
            continue;
        }
        if !cur.locate(h) || cur.rec < inner.h {
            continue;
        }
        let row = cur.rec - inner.h;
        let rs = cur.start;
        let mut found: Option<(Col, usize)> = None;
        for_each_field(buf, rs, d, |i, raw| {
            let fs = raw.as_ptr() as usize - buf.as_ptr() as usize;
            let fe = fs + raw.len();
            if h < fs {
                return false;
            }
            if h < fe || (h == fe && raw.is_empty()) {
                if q.col.is_none_or(|c| c == i)
                    && cell_matches(&decode_field(raw, d.quote), needle, q)
                {
                    found = Some((i, fe));
                }
                return false;
            }
            true
        });
        last_rec = cur.rec;
        if let Some((c, fe)) = found {
            last_end = fe;
            if out.last() != Some(&(row, c)) {
                out.push((row, c));
            }
        } else {
            last_end = 0;
        }
    }
    out
}

pub(crate) fn byte_search(
    inner: &Inner,
    q: &SearchQuery,
    cancel: &Cancel,
    sink: &mut dyn FnMut(Row, Col),
) -> Option<Result<()>> {
    let raw_needle = q.needle.as_bytes();
    if raw_needle.is_empty() {
        return Some(Ok(()));
    }
    // Quotes are escaped in the raw bytes and non-ASCII case folding needs Unicode rules:
    // let the caller fall back to a decoded scan.
    // Stray quotes make lenient cell texts (`"ab"cd` reads `abcd`) that memmem cannot see.
    if raw_needle.contains(&inner.d.quote)
        || (!q.case_sensitive && !raw_needle.is_ascii())
        || inner.has_stray_quotes()
    {
        return None;
    }
    let needle: Vec<u8> = if q.case_sensitive {
        raw_needle.to_vec()
    } else {
        raw_needle.to_ascii_lowercase()
    };
    if inner.data_rows() == 0 {
        return Some(Ok(()));
    }
    let buf = inner.buf();
    let start = inner.seek(inner.h);
    let end = inner.indexed_bytes().min(buf.len());
    if start >= end {
        return Some(Ok(()));
    }
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .saturating_sub(1)
        .max(1);
    // A small first task so the first hit is reported within milliseconds, then big tasks.
    let chunk = SEARCH_CHUNK
        .min((end - start).div_ceil(threads))
        .max(FIRST_CHUNK);
    let mut bounds = vec![start];
    let mut b = start.saturating_add(FIRST_CHUNK).min(end);
    while b < end {
        bounds.push(b);
        b = b.saturating_add(chunk).min(end);
    }
    bounds.push(end);
    let nchunks = bounds.len() - 1;
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<(usize, Vec<(Row, Col)>)>();
    let mut cancelled = false;
    std::thread::scope(|s| {
        for _ in 0..threads.min(nchunks) {
            let tx = tx.clone();
            let (next, stop, needle, bounds) = (&next, &stop, &needle, &bounds);
            s.spawn(move || loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                if k >= nchunks || stop.load(Ordering::Relaxed) {
                    break;
                }
                let (a, b) = (bounds[k], bounds[k + 1]);
                let hits = search_chunk(inner, a, b, end, needle, q, stop);
                if tx.send((k, hits)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        // Deliver in file order, de-duplicating cells split across chunk borders.
        let mut pending: BTreeMap<usize, Vec<(Row, Col)>> = BTreeMap::new();
        let mut want = 0usize;
        let mut last: Option<(Row, Col)> = None;
        loop {
            if cancel.is_cancelled() {
                cancelled = true;
                stop.store(true, Ordering::Relaxed);
                break;
            }
            match rx.recv_timeout(std::time::Duration::from_millis(20)) {
                Ok((k, hits)) => {
                    pending.insert(k, hits);
                    while let Some(hits) = pending.remove(&want) {
                        for h in hits {
                            if last != Some(h) {
                                sink(h.0, h.1);
                                last = Some(h);
                            }
                        }
                        want += 1;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    if cancelled {
        Some(Err(CoreError::Cancelled))
    } else {
        Some(Ok(()))
    }
}
