//! Low-level, quote-aware byte scanning: the canonical record grammar, field splitting and the
//! two-pass parallel indexer.
//!
//! # Canonical grammar (lenient, Excel-like)
//!
//! * A record ends at `\n`, `\r\n` or a bare `\r` that is outside a quoted field (mixed allowed).
//! * A field is *quoted* only if its first byte is the quote character. Inside a quoted field a
//!   doubled quote is a literal quote; any other quote closes the field. Bytes after the closing
//!   quote up to the next delimiter/terminator are appended literally (`"ab"c` reads `abc`).
//! * A quote anywhere else (e.g. `5" pipe`) is a literal byte.
//! * An unterminated quoted field runs to end of file.
//!
//! The parallel indexer uses the cheaper *parity model* (every quote toggles the in-quotes state)
//! and verifies, quote by quote, that the parity model agrees with the canonical grammar. Where it
//! cannot prove agreement (a stray quote) it re-scans that stretch with the canonical scanner, so
//! the record boundaries it produces are always exactly the canonical ones.
use memchr::{memchr, memchr2_iter, memchr3, memchr_iter};

/// Delimiter + quote byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dialect {
    pub delim: u8,
    pub quote: u8,
}

/// Start of the record that follows the one containing `field_start`, where `field_start` is the
/// first byte of a field (the record start, or the byte after a structural delimiter).
/// Returns `buf.len()` at end of input.
#[inline]
pub(crate) fn skip_record_from(buf: &[u8], field_start: usize, d: Dialect) -> usize {
    let n = buf.len();
    let q = d.quote;
    let mut pos = field_start;
    let mut inside = false;
    while pos < n {
        if inside {
            match memchr(q, &buf[pos..]) {
                None => return n,
                Some(i) => {
                    let p = pos + i;
                    if buf.get(p + 1) == Some(&q) {
                        pos = p + 2;
                    } else {
                        inside = false;
                        pos = p + 1;
                    }
                }
            }
        } else {
            match memchr3(q, b'\n', b'\r', &buf[pos..]) {
                None => return n,
                Some(i) => {
                    let p = pos + i;
                    match buf[p] {
                        b'\n' => return p + 1,
                        b'\r' => {
                            return if buf.get(p + 1) == Some(&b'\n') {
                                p + 2
                            } else {
                                p + 1
                            }
                        }
                        _ => {
                            // A quote opens a quoted field only at a field start.
                            if p == field_start || buf[p - 1] == d.delim {
                                inside = true;
                            }
                            pos = p + 1;
                        }
                    }
                }
            }
        }
    }
    n
}

/// How the field that was just visited ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldEnd {
    /// Followed by a delimiter; the next field starts at the given offset.
    Delim(usize),
    /// Last field of the record; the next record starts at the given offset (or `len`).
    Record(usize),
}

/// Finds the end of the field starting at `fs`. Returns (raw field end exclusive, how it ended).
#[inline]
fn field_end(buf: &[u8], fs: usize, d: Dialect) -> (usize, FieldEnd) {
    let n = buf.len();
    let mut pos = fs;
    if fs < n && buf[fs] == d.quote {
        pos = fs + 1;
        loop {
            match memchr(d.quote, &buf[pos..]) {
                None => return (n, FieldEnd::Record(n)),
                Some(i) => {
                    let p = pos + i;
                    if buf.get(p + 1) == Some(&d.quote) {
                        pos = p + 2;
                    } else {
                        pos = p + 1;
                        break;
                    }
                }
            }
        }
    }
    match memchr3(d.delim, b'\n', b'\r', &buf[pos.min(n)..]) {
        None => (n, FieldEnd::Record(n)),
        Some(i) => {
            let p = pos + i;
            match buf[p] {
                b'\n' => (p, FieldEnd::Record(p + 1)),
                b'\r' => {
                    let next = if buf.get(p + 1) == Some(&b'\n') {
                        p + 2
                    } else {
                        p + 1
                    };
                    (p, FieldEnd::Record(next))
                }
                _ => (p, FieldEnd::Delim(p + 1)),
            }
        }
    }
}

/// Visits the fields of the record starting at `start`: `f(index, raw_bytes)` where `raw_bytes`
/// still carries quoting (see [`decode_field`]). `f` returns `false` to stop early; the rest of
/// the record is then skipped cheaply. Returns (next record start, fields visited).
#[inline]
pub(crate) fn for_each_field<'b>(
    buf: &'b [u8],
    start: usize,
    d: Dialect,
    mut f: impl FnMut(u32, &'b [u8]) -> bool,
) -> (usize, u32) {
    let mut fs = start;
    let mut idx: u32 = 0;
    loop {
        let (fe, end) = field_end(buf, fs, d);
        let more = f(idx, &buf[fs..fe]);
        idx = idx.saturating_add(1);
        match end {
            FieldEnd::Record(next) => return (next, idx),
            FieldEnd::Delim(next) => {
                if !more {
                    return (skip_record_from(buf, next, d), idx);
                }
                fs = next;
            }
        }
    }
}

/// Unquotes one raw field: strips the surrounding quotes, collapses doubled quotes and appends
/// any bytes after the closing quote literally. Borrowed whenever no rewriting is needed.
#[inline]
pub(crate) fn decode_field(raw: &[u8], quote: u8) -> std::borrow::Cow<'_, [u8]> {
    use std::borrow::Cow;
    if raw.first() != Some(&quote) {
        return Cow::Borrowed(raw);
    }
    let body = &raw[1..];
    // Fast path: `"...."` with no inner quote.
    if let Some(i) = memchr(quote, body) {
        if i + 1 == body.len() {
            return Cow::Borrowed(&body[..i]);
        }
    } else {
        // Unterminated quoted field (runs to EOF).
        return Cow::Borrowed(body);
    }
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        let b = body[i];
        if b == quote {
            if body.get(i + 1) == Some(&quote) {
                out.push(quote);
                i += 2;
                continue;
            }
            // Closing quote: the tail is literal.
            out.extend_from_slice(&body[i + 1..]);
            return Cow::Owned(out);
        }
        out.push(b);
        i += 1;
    }
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------------------------
// Parallel indexer
// ---------------------------------------------------------------------------------------------

/// Record starts handed to the index consumer, always in increasing order.
pub(crate) enum Starts<'a> {
    /// Offsets relative to the base.
    Rel(u64, &'a [u32]),
    Abs(&'a [u64]),
}

/// Result of pass B over one chunk.
struct ChunkOut {
    /// Record starts relative to the chunk start (only those `< len`).
    starts: Vec<u32>,
    exit_inside: bool,
    /// Byte offset of a quote where the parity model may disagree with the canonical grammar.
    violation: Option<usize>,
}

/// Pass A: quote count parity of a chunk (SIMD count in memchr).
#[inline]
fn quote_count(c: &[u8], q: u8) -> usize {
    memchr_iter(q, c).count()
}

/// Offset (relative to `c`) of the first invalid UTF-8 sequence in a chunk cut at arbitrary
/// byte positions: leading continuation bytes and a sequence cut by the chunk end are fine.
pub(crate) fn first_invalid_utf8(c: &[u8]) -> Option<usize> {
    let skip = c.iter().take(3).take_while(|&&b| b & 0xC0 == 0x80).count();
    match simdutf8::compat::from_utf8(&c[skip..]) {
        Ok(_) => None,
        Err(e) => {
            let at = skip + e.valid_up_to();
            match e.error_len() {
                // Truncated sequence at the very end of the chunk.
                None if c.len() - at < 4 => None,
                _ => Some(at),
            }
        }
    }
}

/// Pass B: record starts within `[cs, ce)` given the in-quotes state at `cs`, verifying every
/// quote against the canonical grammar.
fn pass_b(
    buf: &[u8],
    cs: usize,
    ce: usize,
    mut inside: bool,
    quotes: usize,
    data_start: usize,
    d: Dialect,
) -> ChunkOut {
    let n = buf.len();
    let mut starts = Vec::new();
    let q = d.quote;
    if quotes == 0 {
        if inside {
            return ChunkOut {
                starts,
                exit_inside: true,
                violation: None,
            };
        }
        let c = &buf[cs..ce];
        if memchr(b'\r', c).is_none() {
            starts.reserve(c.len() / 64);
            starts.extend(memchr_iter(b'\n', c).map(|i| (i + 1) as u32));
        } else {
            for i in memchr2_iter(b'\n', b'\r', c) {
                let p = cs + i;
                if buf[p] == b'\r' && buf.get(p + 1) == Some(&b'\n') {
                    continue;
                }
                starts.push((i + 1) as u32);
            }
        }
        if cs + starts.last().map_or(0, |&s| s as usize) >= n {
            starts.pop();
        }
        return ChunkOut {
            starts,
            exit_inside: false,
            violation: None,
        };
    }
    let mut pos = cs;
    while pos < ce {
        if inside {
            match memchr(q, &buf[pos..ce]) {
                None => break,
                Some(i) => {
                    let p = pos + i;
                    match buf.get(p + 1) {
                        None => {}
                        Some(&b) if b == q || b == d.delim || b == b'\n' || b == b'\r' => {}
                        Some(_) => {
                            return ChunkOut {
                                starts,
                                exit_inside: false,
                                violation: Some(p),
                            }
                        }
                    }
                    inside = false;
                    pos = p + 1;
                }
            }
        } else {
            match memchr3(q, b'\n', b'\r', &buf[pos..ce]) {
                None => break,
                Some(i) => {
                    let p = pos + i;
                    let b = buf[p];
                    if b == q {
                        let ok = p == data_start || {
                            let prev = buf[p - 1];
                            prev == d.delim || prev == b'\n' || prev == b'\r' || prev == q
                        };
                        if !ok {
                            return ChunkOut {
                                starts,
                                exit_inside: false,
                                violation: Some(p),
                            };
                        }
                        inside = true;
                    } else if (b == b'\n' || buf.get(p + 1) != Some(&b'\n')) && p + 1 < n {
                        starts.push((p + 1 - cs) as u32);
                    }
                    pos = p + 1;
                }
            }
        }
    }
    ChunkOut {
        starts,
        exit_inside: inside,
        violation: None,
    }
}

/// Knobs of one indexing run.
pub(crate) struct IndexRun<'a> {
    pub buf: &'a [u8],
    /// First byte of data (after a BOM); a quote here is at a field start.
    pub data_start: usize,
    pub d: Dialect,
    pub chunk: usize,
    /// Chunks per batch (one parallel pass A + pass B per batch).
    pub batch: usize,
    pub pool: Option<&'a rayon::ThreadPool>,
    /// Scan only up to here (`buf.len()` normally; less while only a transcoded head exists).
    pub stop: usize,
    /// `buf.len()` is the real end of the data (false while only a transcoded head exists).
    pub eof: bool,
    /// Validate UTF-8 per chunk (encoding was guessed from samples, not known).
    pub validate_utf8: bool,
}

/// Resumable state of an indexing run.
#[derive(Debug, Clone)]
pub(crate) struct RunState {
    /// Next byte to scan.
    pub pos: usize,
    /// In-quotes state (parity model) at `pos`.
    pub inside: bool,
    /// Last record start emitted (a clean point for canonical re-scans).
    pub last_start: usize,
    pub completed: bool,
    /// Regions re-scanned because of stray quotes, and the first offending byte.
    pub stray_quotes: u64,
    pub first_stray: Option<usize>,
    /// The file ends inside a quoted field.
    pub unterminated_quote: bool,
    /// First invalid UTF-8 byte seen (only with `validate_utf8`).
    pub first_bad_utf8: Option<usize>,
}

impl RunState {
    /// Fresh state at a record start.
    pub fn at(start: usize) -> Self {
        RunState {
            pos: start,
            inside: false,
            last_start: start,
            completed: false,
            stray_quotes: 0,
            first_stray: None,
            unterminated_quote: false,
            first_bad_utf8: None,
        }
    }
}

impl IndexRun<'_> {
    /// Indexes from `st` to the end of the buffer. `emit` receives every record start after
    /// `st.last_start` and below `len`, in order; `batch_done(state)` is called after each batch
    /// and returns `false` to stop early (the state can be resumed later).
    pub fn run(
        &self,
        st: &mut RunState,
        emit: &mut dyn FnMut(Starts<'_>),
        batch_done: &mut dyn FnMut(&RunState) -> bool,
    ) {
        use rayon::prelude::*;
        let buf = self.buf;
        let n = buf.len();
        let stop = self.stop.min(n);
        let d = self.d;
        let chunk = self.chunk.clamp(1, 1 << 30);
        let batch = self.batch.max(1);
        let mut bounds: Vec<(usize, usize)> = Vec::with_capacity(batch);
        let mut fallback: Vec<u64> = Vec::new();
        'outer: while st.pos < stop {
            bounds.clear();
            let mut s = st.pos;
            while s < stop && bounds.len() < batch {
                let e = s.saturating_add(chunk).min(stop);
                bounds.push((s, e));
                s = e;
            }
            // Pass A: per-chunk quote counts (parallel), then prefix-XOR of parities.
            let q = d.quote;
            let validate = self.validate_utf8 && st.first_bad_utf8.is_none();
            let pass_a = |&(a, b): &(usize, usize)| {
                let bad = if validate {
                    first_invalid_utf8(&buf[a..b]).map(|i| a + i)
                } else {
                    None
                };
                (quote_count(&buf[a..b], q), bad)
            };
            let counted: Vec<(usize, Option<usize>)> = match self.pool {
                Some(p) if bounds.len() > 1 => {
                    p.install(|| bounds.par_iter().map(pass_a).collect())
                }
                _ => bounds.iter().map(pass_a).collect(),
            };
            if st.first_bad_utf8.is_none() {
                st.first_bad_utf8 = counted.iter().find_map(|c| c.1);
            }
            let counts: Vec<usize> = counted.iter().map(|c| c.0).collect();
            let mut entry = Vec::with_capacity(bounds.len());
            let mut parity = st.inside;
            for &c in &counts {
                entry.push(parity);
                parity ^= c & 1 == 1;
            }
            // Pass B: record starts with the known entry state (parallel).
            let ds = self.data_start;
            let work = |k: usize| {
                let (a, b) = bounds[k];
                pass_b(buf, a, b, entry[k], counts[k], ds, d)
            };
            let outs: Vec<ChunkOut> = match self.pool {
                Some(p) if bounds.len() > 1 => {
                    p.install(|| (0..bounds.len()).into_par_iter().map(work).collect())
                }
                _ => (0..bounds.len()).map(work).collect(),
            };
            for (k, out) in outs.into_iter().enumerate() {
                let (cs, ce) = bounds[k];
                if let Some(v) = out.violation {
                    st.stray_quotes += 1;
                    st.first_stray.get_or_insert(v);
                    // Canonical re-scan from the last clean record start through this chunk.
                    fallback.clear();
                    let mut r = st.last_start;
                    loop {
                        let nx = skip_record_from(buf, r, d);
                        if nx >= n {
                            if !self.eof {
                                // Only a head is available: resume later from a clean start.
                                if !fallback.is_empty() {
                                    emit(Starts::Abs(&fallback));
                                    st.last_start = r;
                                }
                                st.pos = st.last_start;
                                st.inside = false;
                                return;
                            }
                            r = n;
                            break;
                        }
                        fallback.push(nx as u64);
                        r = nx;
                        if nx >= ce {
                            break;
                        }
                    }
                    if !fallback.is_empty() {
                        emit(Starts::Abs(&fallback));
                    }
                    if r < n {
                        st.last_start = r;
                    }
                    st.pos = r;
                    st.inside = false;
                    if !batch_done(st) {
                        return;
                    }
                    continue 'outer;
                }
                if let Some(&l) = out.starts.last() {
                    st.last_start = cs + l as usize;
                    emit(Starts::Rel(cs as u64, &out.starts));
                }
                st.inside = out.exit_inside;
                st.pos = ce;
            }
            if !batch_done(st) {
                return;
            }
        }
        if self.eof && stop == n {
            st.unterminated_quote = st.inside;
            st.completed = true;
        }
    }
}

/// Canonical sequential scan: every record start in `[from, len)` (with `from` itself first if
/// `from < len`). Reference used by tests and the head scan.
pub(crate) fn canonical_starts(buf: &[u8], from: usize, d: Dialect) -> Vec<u64> {
    let mut v = Vec::new();
    let mut p = from;
    while p < buf.len() {
        v.push(p as u64);
        p = skip_record_from(buf, p, d);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: Dialect = Dialect {
        delim: b',',
        quote: b'"',
    };

    fn parallel(buf: &[u8], chunk: usize) -> (Vec<u64>, RunState) {
        let mut v = Vec::new();
        if !buf.is_empty() {
            v.push(0);
        }
        let run = IndexRun {
            buf,
            data_start: 0,
            d: D,
            chunk,
            batch: 3,
            pool: None,
            stop: buf.len(),
            eof: true,
            validate_utf8: false,
        };
        let mut st = RunState::at(0);
        run.run(
            &mut st,
            &mut |s| match s {
                Starts::Rel(b, r) => v.extend(r.iter().map(|&x| b + x as u64)),
                Starts::Abs(a) => v.extend_from_slice(a),
            },
            &mut |_| true,
        );
        assert!(st.completed);
        (v, st)
    }

    #[test]
    fn skip_basic() {
        let b = b"a,b\n\"x\ny\",z\r\nq\rlast";
        assert_eq!(canonical_starts(b, 0, D), vec![0, 4, 13, 15]);
    }

    #[test]
    fn stray_quote_literal() {
        let b = b"5\" pipe,x\nnext,1\n";
        assert_eq!(canonical_starts(b, 0, D), vec![0, 10]);
        for chunk in [1, 2, 3, 5, 64] {
            let (v, end) = parallel(b, chunk);
            assert_eq!(v, vec![0, 10], "chunk {chunk}");
            assert!(end.stray_quotes >= 1);
        }
    }

    #[test]
    fn parallel_matches_canonical_on_tricky_inputs() {
        let cases: &[&[u8]] = &[
            b"",
            b"\n",
            b"a",
            b"\"",
            b"\"\"",
            b"\"\"\"",
            b"a,\"b\"\"c\",d\n\"e\nf\"\r\ng\r\n\r\n",
            b"\"ab\"cd,e\n1,2",
            b"x,\"unterminated\nstill\n",
            b"\r\r\n\n\r",
            b"a\"b\"c\n\"d\"\"\"\n",
            b",,,\n,\"\",\n",
            b"\"a\" \"b\"\nc\n",
        ];
        for &c in cases {
            let reference = canonical_starts(c, 0, D);
            for chunk in [1, 2, 3, 4, 7, 16, 1000] {
                let (v, _) = parallel(c, chunk);
                assert_eq!(
                    v,
                    reference,
                    "input {:?} chunk {chunk}",
                    String::from_utf8_lossy(c)
                );
            }
        }
    }

    #[test]
    fn fields_and_decode() {
        let b = b"a,\"b,\"\"c\",\"d\"e,,\"\"\nnext";
        let mut got = Vec::new();
        let (next, nf) = for_each_field(b, 0, D, |i, raw| {
            got.push((
                i,
                String::from_utf8(decode_field(raw, b'"').into_owned()).unwrap(),
            ));
            true
        });
        assert_eq!(nf, 5);
        assert_eq!(&b[next..], b"next");
        let texts: Vec<_> = got.into_iter().map(|(_, s)| s).collect();
        assert_eq!(texts, vec!["a", "b,\"c", "de", "", ""]);
    }

    #[test]
    fn early_stop_skips_rest() {
        let b = b"a,\"x\ny\",c\nz";
        let (next, nf) = for_each_field(b, 0, D, |_, _| false);
        assert_eq!(nf, 1);
        assert_eq!(next, 10);
    }
}
