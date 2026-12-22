//! Streaming, atomic CSV writer with Excel quoting rules.
//!
//! Output is always UTF-8 (optionally with a BOM, which Excel needs to detect UTF-8); there is no
//! legacy code-page output. Rows are serialised straight into one large output buffer that is
//! flushed to the file in ~1 MB writes, so no per-row or per-cell allocation happens.
use crate::CsvWriteOptions;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use vg_core::{Cancel, CoreError, Eol, OutCell, Raw, Result, SheetFeed};

/// Rows between progress / cancellation checks.
const CHECK_EVERY: u64 = 1 << 16;
/// Output buffer flush threshold.
const FLUSH_AT: usize = 1 << 20;
/// UTF-8 encoding of U+FEFF.
const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Excel rule: quote iff the field contains the delimiter, a quote, CR or LF, or has a leading or
/// trailing space.
#[inline]
pub(crate) fn needs_quotes(s: &[u8], delim: u8) -> bool {
    match (s.first(), s.last()) {
        (None, _) => false,
        (Some(b' '), _) | (_, Some(b' ')) => true,
        _ => has_special(s, delim),
    }
}

const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;

/// Non-zero iff some byte of `x` equals the byte splatted in `pat` (exact for "any byte").
#[inline(always)]
fn has_byte(x: u64, pat: u64) -> u64 {
    let v = x ^ pat;
    v.wrapping_sub(LO) & !v & HI
}

/// Whether `s` contains the delimiter, `"`, LF or CR: SWAR over 8-byte words (fields are mostly
/// short, where a memchr call per byte class costs more than the scan).
#[inline]
fn has_special(s: &[u8], delim: u8) -> bool {
    let d = LO * delim as u64;
    let hit = |x: u64| {
        has_byte(x, d)
            | has_byte(x, LO * b'"' as u64)
            | has_byte(x, LO * b'\n' as u64)
            | has_byte(x, LO * b'\r' as u64)
            != 0
    };
    let mut chunks = s.chunks_exact(8);
    for c in &mut chunks {
        let mut w = [0u8; 8];
        w.copy_from_slice(c);
        if hit(u64::from_le_bytes(w)) {
            return true;
        }
    }
    let r = chunks.remainder();
    if r.is_empty() {
        return false;
    }
    // Pad with a byte that is none of the four.
    let pad = if delim == b'a' { b'b' } else { b'a' };
    let mut w = [pad; 8];
    w[..r.len()].copy_from_slice(r);
    hit(u64::from_le_bytes(w))
}

/// Appends `s` quoted, with every `"` doubled.
#[inline]
fn push_quoted(out: &mut Vec<u8>, s: &[u8]) {
    out.reserve(s.len() + 2);
    out.push(b'"');
    let mut rest = s;
    while let Some(i) = memchr::memchr(b'"', rest) {
        out.extend_from_slice(&rest[..=i]);
        out.push(b'"');
        rest = &rest[i + 1..];
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

/// Appends one field, quoted and with `"` doubled when needed.
#[inline]
pub(crate) fn push_field(out: &mut Vec<u8>, s: &[u8], delim: u8) {
    if needs_quotes(s, delim) {
        push_quoted(out, s);
    } else {
        out.extend_from_slice(s);
    }
}

/// Shortest round-trip text of a number: integers below 1e15 in plain digits, otherwise the
/// shortest digits that parse back to the same `f64` (as `ryu` finds them), in scientific
/// notation (`E+NN` / `E-NN`) when the magnitude is at least 1e15 or below 1e-5. `-0` is written
/// as `0`. Non-finite values (which never reach a cell in Excel) are written as `#NUM!`.
///
/// Magnitudes of 1e15 and above always use the exponent form, so a saved number never turns
/// into a digit string longer than 15 digits, which reopening would keep as text (Excel loses
/// digits past 15).
pub fn format_number(v: f64, out: &mut Vec<u8>) {
    if !v.is_finite() {
        out.extend_from_slice(b"#NUM!");
        return;
    }
    if v == 0.0 {
        out.push(b'0');
        return;
    }
    let a = v.abs();
    if a < 1e15 {
        let i = v as i64;
        if i as f64 == v {
            let mut b = itoa::Buffer::new();
            out.extend_from_slice(b.format(i).as_bytes());
            return;
        }
        if a >= 1e-5 && push_short_decimal(v, out) {
            return;
        }
    }
    let mut b = ryu::Buffer::new();
    let s = b.format_finite(v).as_bytes();
    let (mant, exp) = match memchr::memchr(b'e', s) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mant = mant.strip_suffix(b".0").unwrap_or(mant);
    match exp {
        Some(e) => {
            out.extend_from_slice(mant);
            push_exponent(out, e);
        }
        None if v.abs() >= 1e15 => {
            // ryu prints [1e15, 1e16) in plain digits: switch to d.dddE+15.
            let (sign, digits) = match mant.split_first() {
                Some((b'-', d)) => (true, d),
                _ => (false, mant),
            };
            let int_len = memchr::memchr(b'.', digits).unwrap_or(digits.len());
            if sign {
                out.push(b'-');
            }
            let mut all: Vec<u8> = digits.iter().copied().filter(|&c| c != b'.').collect();
            while all.len() > 1 && all.last() == Some(&b'0') {
                all.pop();
            }
            out.push(all[0]);
            if all.len() > 1 {
                out.push(b'.');
                out.extend_from_slice(&all[1..]);
            }
            let mut e = itoa::Buffer::new();
            push_exponent(out, e.format(int_len - 1).as_bytes());
        }
        None => out.extend_from_slice(mant),
    }
}

/// Powers of ten that are exact in `f64`.
const POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Fast path for the common "few decimals" number (`2.75`, `1234.5`, `0.001`): scales `|v|` by
/// the largest `10^K` that keeps it below 2^51, rounds to an integer `n`, checks that
/// `n / 10^K == |v|`, and writes `n` with `K` decimals minus its trailing zeros. Returns false
/// (writing nothing) when the check fails; the caller then falls back to `ryu`.
///
/// Exactness: for an integer `n < 2^53` and `K <= 22`, `n as f64 / 10^K` is the correctly
/// rounded value of the decimal `n / 10^K` (both operands are exact), so the check proves that
/// the written text parses back to `v`. Below 2^51, any decimal with at most `K` fraction
/// digits that parses to `v`, scaled by `10^K`, lies within 2^-52 relative of `|v| * 10^K`, so
/// rounding recovers exactly it: the check succeeds iff such a decimal exists, stripping
/// trailing zeros yields the one with the fewest digits, and it is unique at that length, so
/// the digits equal `ryu`'s shortest round-trip output. The caller restricts this to
/// `1e-5 <= |v| < 1e15`, where `ryu` uses plain (not scientific) notation too.
#[inline]
fn push_short_decimal(v: f64, out: &mut Vec<u8>) -> bool {
    const LIMIT: f64 = (1u64 << 51) as f64;
    let a = v.abs();
    // |v| < 2^(e2+1): 10^K <= 2^(50-e2) keeps |v| * 10^K below 2^51. floor(x * log10(2)) is
    // (x * 78913) >> 18 for small non-negative x.
    let e2 = ((a.to_bits() >> 52) & 0x7ff) as i64 - 1023;
    if !(-60..=50).contains(&e2) {
        return false;
    }
    let mut k = (((50 - e2) * 78913) >> 18).min(22) as usize;
    if k < 22 && a * POW10[k + 1] < LIMIT {
        k += 1;
    }
    let p = POW10[k];
    let m = a * p;
    if m >= LIMIT {
        return false;
    }
    // Round half up; exact below 2^51 (truncating conversion of a non-negative value).
    let n = (m + 0.5) as i64;
    if n as f64 / p != a {
        return false;
    }
    let mut b = itoa::Buffer::new();
    let mut digits = b.format(n).as_bytes();
    while k > 0 && digits.last() == Some(&b'0') {
        digits = &digits[..digits.len() - 1];
        k -= 1;
    }
    if v < 0.0 {
        out.push(b'-');
    }
    if digits.len() > k {
        let (int, frac) = digits.split_at(digits.len() - k);
        out.extend_from_slice(int);
        if k > 0 {
            out.push(b'.');
            out.extend_from_slice(frac);
        }
    } else {
        out.extend_from_slice(b"0.");
        out.resize(out.len() + k - digits.len(), b'0');
        out.extend_from_slice(digits);
    }
    true
}

/// Appends `E+NN` / `E-NN` for ryu's exponent text (`15`, `-7`).
fn push_exponent(out: &mut Vec<u8>, e: &[u8]) {
    let (sign, digits) = match e.split_first() {
        Some((b'-', d)) => (b'-', d),
        _ => (b'+', e),
    };
    out.push(b'E');
    out.push(sign);
    if digits.len() < 2 {
        out.push(b'0');
    }
    out.extend_from_slice(digits);
}

/// Per-file serialisation state.
struct Ser {
    delim: u8,
    /// The delimiter can occur in number / boolean text (a digit, letter, `.`, `+` or `-`):
    /// typed values must then be checked for quoting too.
    typed_check: bool,
}

impl Ser {
    fn new(delim: u8) -> Self {
        Ser {
            delim,
            typed_check: delim.is_ascii_alphanumeric() || matches!(delim, b'.' | b'+' | b'-'),
        }
    }

    /// Quotes the field written from `start` on if it needs it (typed values with an exotic
    /// delimiter only).
    #[cold]
    fn requote_tail(&self, out: &mut Vec<u8>, start: usize) {
        if needs_quotes(&out[start..], self.delim) {
            let tail = out.split_off(start);
            push_quoted(out, &tail);
        }
    }

    /// Appends one cell's CSV text.
    #[inline]
    fn push_cell(&self, out: &mut Vec<u8>, c: &OutCell<'_>) {
        let start = out.len();
        match &c.value {
            Raw::Empty => return,
            Raw::Text(s) => return push_field(out, s.as_bytes(), self.delim),
            Raw::Number(n) => format_number(*n, out),
            Raw::Bool(b) => out.extend_from_slice(if *b { b"TRUE" } else { b"FALSE" }),
            Raw::Error(e) => out.extend_from_slice(e.as_str().as_bytes()),
        }
        if self.typed_check || matches!(c.value, Raw::Error(_)) {
            self.requote_tail(out, start);
        }
    }
}

fn tmp_path(out: &Path) -> PathBuf {
    let mut name = out
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    out.with_file_name(name)
}

/// Replaces `out` by `tmp`; retries briefly when another process (indexer, antivirus) holds
/// the destination open on Windows.
fn replace(tmp: &Path, out: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(tmp, out) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 5 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(20 << attempt));
            }
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn write_csv(
    feed: &dyn SheetFeed,
    out: &Path,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<()> {
    let delim = opts.delimiter;
    if delim == b'"' || delim == b'\n' || delim == b'\r' {
        return Err(CoreError::Unsupported(
            "delimiter must not be a quote or line break".into(),
        ));
    }
    let tmp = tmp_path(out);
    let file = File::create(&tmp)?;
    let r = write_body(feed, file, opts, cancel, progress);
    match r {
        Ok(file) => {
            if let Err(e) = file.sync_all().and_then(|_| {
                drop(file);
                replace(&tmp, out)
            }) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
            progress(1.0);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Writes full buffers on a dedicated thread so file IO overlaps serialisation. Emptied buffers
/// are sent back for reuse, so at most a handful of `FLUSH_AT`-sized buffers ever exist.
struct Sink<'s> {
    full: Option<SyncSender<Vec<u8>>>,
    empty: Receiver<Vec<u8>>,
    handle: std::thread::ScopedJoinHandle<'s, std::io::Result<File>>,
}

impl<'s> Sink<'s> {
    fn spawn<'e>(scope: &'s std::thread::Scope<'s, 'e>, mut file: File) -> Self {
        let (full_tx, full_rx) = sync_channel::<Vec<u8>>(2);
        let (empty_tx, empty_rx) = sync_channel::<Vec<u8>>(4);
        let handle = scope.spawn(move || {
            for mut b in full_rx {
                file.write_all(&b)?;
                b.clear();
                let _ = empty_tx.try_send(b);
            }
            Ok(file)
        });
        Sink {
            full: Some(full_tx),
            empty: empty_rx,
            handle,
        }
    }

    /// Hands `buf` to the IO thread and replaces it with an empty buffer. False when the IO
    /// thread stopped (write error; reported by [`Sink::finish`]).
    fn flush(&mut self, buf: &mut Vec<u8>) -> bool {
        let next = self
            .empty
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(FLUSH_AT + (64 << 10)));
        let full = std::mem::replace(buf, next);
        match &self.full {
            Some(tx) => tx.send(full).is_ok(),
            None => false,
        }
    }

    /// Sends the last buffer, waits for the IO thread and returns the file or the first error.
    fn finish(mut self, last: Option<Vec<u8>>) -> std::io::Result<File> {
        if let (Some(tx), Some(b)) = (&self.full, last) {
            let _ = tx.send(b);
        }
        self.full = None;
        match self.handle.join() {
            Ok(r) => r,
            Err(_) => Err(std::io::Error::other("CSV writer IO thread panicked")),
        }
    }
}

fn write_body(
    feed: &dyn SheetFeed,
    file: File,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<File> {
    std::thread::scope(|scope| {
        let mut sink = Sink::spawn(scope, file);
        match serialise(feed, &mut sink, opts, cancel, progress) {
            Ok(Some(last)) => Ok(sink.finish(Some(last))?),
            // The IO thread stopped early: it holds the error.
            Ok(None) => match sink.finish(None) {
                Err(e) => Err(e.into()),
                Ok(_) => Err(std::io::Error::other("CSV writer IO thread stopped").into()),
            },
            Err(e) => {
                let _ = sink.finish(None);
                Err(e)
            }
        }
    })
}

/// Streams header and rows into buffers handed to `sink`; returns the last partial buffer, or
/// `None` when the IO thread stopped on a write error.
fn serialise(
    feed: &dyn SheetFeed,
    sink: &mut Sink<'_>,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<Option<Vec<u8>>> {
    let ser = Ser::new(opts.delimiter);
    let delim = opts.delimiter;
    let eol: &[u8] = match opts.eol {
        Eol::Lf => b"\n",
        Eol::CrLf => b"\r\n",
    };
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let mut buf: Vec<u8> = Vec::with_capacity(FLUSH_AT + (64 << 10));
    if opts.bom {
        buf.extend_from_slice(BOM);
    }
    // Until the first line is out, a leading U+FEFF in the first field must be quoted.
    let mut at_start = true;
    if let Some(h) = feed.header() {
        for (i, s) in h.iter().enumerate() {
            if i > 0 {
                buf.push(delim);
                push_field(&mut buf, s.as_bytes(), delim);
            } else if s.starts_with('\u{FEFF}') {
                push_quoted(&mut buf, s.as_bytes());
            } else {
                push_field(&mut buf, s.as_bytes(), delim);
            }
        }
        buf.extend_from_slice(eol);
        at_start = false;
    }
    let total = feed.rows().max(1) as f32;
    // The feed only stops through its cancel token: forward user cancellation and IO errors.
    let inner_cancel = Cancel::new();
    let mut io_failed = false;
    let mut n: u64 = 0;
    let r = feed.for_each_row(&inner_cancel, &mut |_, cells| {
        if io_failed {
            return;
        }
        if let Some((first, tail)) = cells.split_first() {
            match &first.value {
                Raw::Text(s) if at_start && s.starts_with('\u{FEFF}') => {
                    push_quoted(&mut buf, s.as_bytes())
                }
                _ => ser.push_cell(&mut buf, first),
            }
            for c in tail {
                buf.push(delim);
                ser.push_cell(&mut buf, c);
            }
        }
        at_start = false;
        buf.extend_from_slice(eol);
        if buf.len() >= FLUSH_AT {
            if !sink.flush(&mut buf) {
                io_failed = true;
                inner_cancel.cancel();
                return;
            }
            // Wide rows reach a flush long before CHECK_EVERY rows: poll cancel here too.
            if cancel.is_cancelled() {
                inner_cancel.cancel();
            }
        }
        n += 1;
        if n % CHECK_EVERY == 0 {
            if cancel.is_cancelled() {
                inner_cancel.cancel();
            }
            progress((n as f32 / total).min(0.999));
        }
    });
    if io_failed {
        return Ok(None);
    }
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    r?;
    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(v: f64) -> String {
        let mut o = Vec::new();
        format_number(v, &mut o);
        String::from_utf8(o).unwrap()
    }

    #[test]
    fn numbers() {
        assert_eq!(num(0.0), "0");
        assert_eq!(num(-0.0), "0");
        assert_eq!(num(1.0), "1");
        assert_eq!(num(-42.0), "-42");
        assert_eq!(num(1.5), "1.5");
        assert_eq!(num(0.1), "0.1");
        assert_eq!(num(1e20), "1E+20");
        assert_eq!(num(1.5e-7), "1.5E-07");
        assert_eq!(num(123456789012345.0), "123456789012345");
        assert_eq!(num(f64::NAN), "#NUM!");
        for v in [0.1 + 0.2, 1e300, -2.5e-300, 1234567.125, 1e23] {
            assert_eq!(num(v).parse::<f64>().unwrap(), v);
        }
    }

    /// Reference: the pre-fast-path formatting, ryu for everything but integers.
    fn via_ryu(v: f64) -> String {
        let mut o = Vec::new();
        if v.fract() == 0.0 && v.abs() < 1e15 {
            return num(v);
        }
        let mut b = ryu::Buffer::new();
        let s = b.format_finite(v).to_string();
        let (mant, exp) = match s.find('e') {
            Some(i) => (&s[..i], Some(&s[i + 1..])),
            None => (&s[..], None),
        };
        o.extend_from_slice(mant.strip_suffix(".0").unwrap_or(mant).as_bytes());
        if let Some(e) = exp {
            push_exponent(&mut o, e.as_bytes());
        }
        String::from_utf8(o).unwrap()
    }

    #[test]
    fn short_decimal_fast_path_matches_ryu() {
        let fixed = [
            1.5,
            -2.75,
            0.1,
            0.2,
            0.3,
            1.1,
            2.675,
            1234.5678,
            0.001,
            0.00001,
            0.000012,
            -0.5,
            999999999999999.9,
            123456789.123,
            3.25159,
            1e14 + 0.5,
            0.1 + 0.7,
            4.35,
            8.2,
        ];
        for v in fixed {
            assert_eq!(num(v), via_ryu(v), "{v}");
            assert_eq!(num(v).parse::<f64>().unwrap(), v);
        }
        // Pseudo-random values of many shapes (decimal fractions, binary fractions, raw bits).
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        for i in 0..300_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = match i % 5 {
                0 => (x % 10_000_000) as f64 / POW10[(x >> 40) as usize % 9],
                4 => (x % 1_000_000_000_000_000) as f64 / POW10[(x >> 50) as usize % 23],
                1 => (x % 1_000_000) as f64 / 64.0,
                2 => f64::from_bits(x >> 2) * if x & 1 == 1 { -1.0 } else { 1.0 },
                _ => (x % 100_000) as f64 * 0.01,
            };
            if !v.is_finite() || v.abs() >= 1e15 {
                continue;
            }
            assert_eq!(num(v), via_ryu(v), "{v:e} bits {:#x}", v.to_bits());
        }
    }

    /// `rows` rows of two cells.
    struct Many(u64);

    impl SheetFeed for Many {
        fn name(&self) -> &str {
            "many"
        }
        fn cols(&self) -> vg_core::Col {
            2
        }
        fn rows(&self) -> u64 {
            self.0
        }
        fn for_each_row(
            &self,
            cancel: &Cancel,
            f: &mut dyn FnMut(vg_core::Row, &[OutCell<'_>]),
        ) -> Result<()> {
            for r in 0..self.0 {
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                let cell = |value| OutCell {
                    value,
                    formula: None,
                    style: 0,
                    array: None,
                };
                f(
                    r,
                    &[cell(Raw::Number(r as f64)), cell(Raw::Text("text".into()))],
                );
            }
            Ok(())
        }
    }

    fn opts() -> CsvWriteOptions {
        CsvWriteOptions {
            delimiter: b',',
            bom: false,
            eol: Eol::Lf,
            as_displayed: false,
        }
    }

    /// 1,000 rows of `cols` text cells; cancels `trip` (the caller's token) after row 20.
    struct Wide {
        cols: u32,
        trip: Cancel,
        emitted: std::sync::atomic::AtomicU64,
    }

    impl SheetFeed for Wide {
        fn name(&self) -> &str {
            "wide"
        }
        fn cols(&self) -> vg_core::Col {
            self.cols
        }
        fn rows(&self) -> u64 {
            1_000
        }
        fn for_each_row(
            &self,
            cancel: &Cancel,
            f: &mut dyn FnMut(vg_core::Row, &[OutCell<'_>]),
        ) -> Result<()> {
            let cells: Vec<OutCell<'_>> = (0..self.cols)
                .map(|_| OutCell {
                    value: Raw::Text("some cell text".into()),
                    formula: None,
                    style: 0,
                    array: None,
                })
                .collect();
            for r in 0..self.rows() {
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if r == 20 {
                    self.trip.cancel();
                }
                self.emitted
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                f(r, &cells);
            }
            Ok(())
        }
    }

    /// Cancel is seen at the next flush even when far fewer than `CHECK_EVERY` rows were written
    /// (wide sheets), and a pre-cancelled token writes nothing. The target is left untouched.
    #[test]
    fn cancel_is_seen_per_flush_and_before_the_first_row() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("w.csv");
        std::fs::write(&p, b"keep").unwrap();

        let pre = Cancel::new();
        pre.cancel();
        let feed = Wide {
            cols: 4,
            trip: Cancel::new(),
            emitted: Default::default(),
        };
        let r = write_csv(&feed, &p, &opts(), &pre, &|_| {});
        assert!(matches!(r, Err(CoreError::Cancelled)), "{r:?}");
        assert_eq!(feed.emitted.into_inner(), 0);

        // 10,000 columns x 15 bytes = ~150 KB per row: flushes start after ~7 rows, long before
        // CHECK_EVERY rows, and the feed cancels after row 20.
        let cancel = Cancel::new();
        let feed = Wide {
            cols: 10_000,
            trip: cancel.clone(),
            emitted: Default::default(),
        };
        let r = write_csv(&feed, &p, &opts(), &cancel, &|_| {});
        assert!(matches!(r, Err(CoreError::Cancelled)), "{r:?}");
        let emitted = feed.emitted.into_inner();
        assert!(emitted < 40, "cancel seen only after {emitted} rows");
        assert_eq!(std::fs::read(&p).unwrap(), b"keep");
        assert!(!tmp_path(&p).exists());
    }

    /// Several flushes through the IO thread produce exactly the serialised rows, in order.
    #[test]
    fn io_thread_writes_every_buffer_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("o.csv");
        let rows = 300_000;
        let file = File::create(&p).unwrap();
        write_body(&Many(rows), file, &opts(), &Cancel::new(), &|_| {}).unwrap();
        let got = std::fs::read(&p).unwrap();
        assert!(got.len() > 3 * FLUSH_AT);
        let want: String = (0..rows).map(|r| format!("{r},text\n")).collect();
        assert!(got == want.as_bytes());
    }

    /// A write error on the IO thread stops the feed and is reported.
    #[cfg(target_os = "linux")]
    #[test]
    fn io_error_is_reported() {
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full");
        let Ok(file) = full else { return };
        let r = write_body(&Many(1_000_000), file, &opts(), &Cancel::new(), &|_| {});
        assert!(matches!(r, Err(CoreError::Io(_))), "{r:?}");
    }

    #[test]
    fn special_byte_scan_matches_naive() {
        let alphabet = b"a,;\t|\"\n\r b\x80\xff\x00\x01\x7f";
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 21) as usize;
            let s: Vec<u8> = (0..len)
                .map(|i| alphabet[((x >> (i * 3)) as usize + i) % alphabet.len()])
                .collect();
            for &d in b",;\t|ab\x80\x00" {
                let naive = s
                    .iter()
                    .any(|&b| b == d || b == b'"' || b == b'\n' || b == b'\r');
                assert_eq!(has_special(&s, d), naive, "{s:?} {d}");
            }
        }
    }

    #[test]
    fn quoting_table() {
        let cases: &[(&str, &str)] = &[
            ("plain", "plain"),
            ("", ""),
            ("a,b", "\"a,b\""),
            ("say \"hi\"", "\"say \"\"hi\"\"\""),
            ("line\nbreak", "\"line\nbreak\""),
            ("cr\rx", "\"cr\rx\""),
            (" lead", "\" lead\""),
            ("trail ", "\"trail \""),
            ("mid space", "mid space"),
            ("=1+2", "=1+2"),
            ("a;b", "a;b"),
        ];
        for (input, want) in cases {
            let mut o = Vec::new();
            push_field(&mut o, input.as_bytes(), b',');
            assert_eq!(String::from_utf8(o).unwrap(), *want, "{input:?}");
        }
        let mut o = Vec::new();
        push_field(&mut o, b"a;b", b';');
        assert_eq!(o, b"\"a;b\"");
    }
}
