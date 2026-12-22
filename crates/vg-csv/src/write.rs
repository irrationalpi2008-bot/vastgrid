//! Streaming, atomic CSV writer with Excel quoting rules.
//!
//! Output is always UTF-8 (optionally with a BOM, which Excel needs to detect UTF-8); there is no
//! legacy code-page output. Rows are serialised straight into one large output buffer that is
//! flushed to the file in ~1 MB writes, so no per-row or per-cell allocation happens.
use crate::CsvWriteOptions;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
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
        // Branch-free OR over the bytes: LLVM vectorises this for long fields, and short
        // fields stay a tight scalar loop (cheaper than a memchr call per byte class).
        _ => s.iter().fold(false, |acc, &b| {
            acc | (b == delim) | (b == b'"') | (b == b'\n') | (b == b'\r')
        }),
    }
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
    let n = (m + 0.5) as u64;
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

fn write_body(
    feed: &dyn SheetFeed,
    mut file: File,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<File> {
    let ser = Ser::new(opts.delimiter);
    let delim = opts.delimiter;
    let eol: &[u8] = match opts.eol {
        Eol::Lf => b"\n",
        Eol::CrLf => b"\r\n",
    };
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
    let mut io_err: Option<std::io::Error> = None;
    let mut n: u64 = 0;
    let r = feed.for_each_row(&inner_cancel, &mut |_, cells| {
        if io_err.is_some() {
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
            if let Err(e) = file.write_all(&buf) {
                io_err = Some(e);
                inner_cancel.cancel();
                return;
            }
            buf.clear();
        }
        n += 1;
        if n % CHECK_EVERY == 0 {
            if cancel.is_cancelled() {
                inner_cancel.cancel();
            }
            progress((n as f32 / total).min(0.999));
        }
    });
    if let Some(e) = io_err {
        return Err(e.into());
    }
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    r?;
    file.write_all(&buf)?;
    Ok(file)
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
