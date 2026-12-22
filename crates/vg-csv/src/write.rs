//! Streaming, atomic CSV writer with Excel quoting rules.
use crate::CsvWriteOptions;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use vg_core::{Cancel, CoreError, Eol, OutCell, Raw, Result, SheetFeed};

/// Rows between progress / cancellation checks.
const CHECK_EVERY: u64 = 1 << 16;

/// Excel rule: quote iff the field contains the delimiter, a quote, CR or LF, or has a leading or
/// trailing space.
#[inline]
pub(crate) fn needs_quotes(s: &[u8], delim: u8) -> bool {
    if s.first() == Some(&b' ') || s.last() == Some(&b' ') {
        return true;
    }
    s.iter()
        .any(|&b| b == delim || b == b'"' || b == b'\n' || b == b'\r')
}

/// Appends one field, quoted and with `"` doubled when needed.
#[inline]
pub(crate) fn push_field(out: &mut Vec<u8>, s: &[u8], delim: u8) {
    if needs_quotes(s, delim) {
        out.push(b'"');
        for &b in s {
            if b == b'"' {
                out.push(b'"');
            }
            out.push(b);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(s);
    }
}

/// Quotes the first field of a file written without a BOM when it starts with U+FEFF: readers
/// (Excel included) would otherwise take its UTF-8 bytes for a byte-order mark and drop them.
/// `line` is the complete first line; its first field is unquoted iff the line starts with the
/// BOM bytes, and then contains no delimiter, quote or line break.
fn quote_leading_bom(line: &mut Vec<u8>, delim: u8, eol_len: usize) {
    if !line.starts_with(b"\xEF\xBB\xBF") {
        return;
    }
    let end = memchr::memchr(delim, line).unwrap_or(line.len() - eol_len);
    line.insert(end, b'"');
    line.insert(0, b'"');
}

/// Shortest round-trip text of a number: integers without `.0`, exponents as `E+NN` / `E-NN`.
/// Non-finite values (which never reach a cell in Excel) are written as `#NUM!`.
pub fn format_number(v: f64, out: &mut Vec<u8>) {
    if !v.is_finite() {
        out.extend_from_slice(b"#NUM!");
        return;
    }
    if v == 0.0 {
        out.push(b'0');
        return;
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        let mut b = itoa::Buffer::new();
        out.extend_from_slice(b.format(v as i64).as_bytes());
        return;
    }
    let mut b = ryu::Buffer::new();
    let s = b.format_finite(v);
    let (mant, exp) = match s.find('e') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mant = mant.strip_suffix(".0").unwrap_or(mant);
    out.extend_from_slice(mant.as_bytes());
    if let Some(e) = exp {
        let (sign, digits) = match e.strip_prefix('-') {
            Some(d) => (b'-', d),
            None => (b'+', e),
        };
        out.push(b'E');
        out.push(sign);
        if digits.len() < 2 {
            out.push(b'0');
        }
        out.extend_from_slice(digits.as_bytes());
    }
}

/// Appends one cell's CSV text.
pub(crate) fn push_cell(out: &mut Vec<u8>, c: &OutCell<'_>, delim: u8) {
    match &c.value {
        Raw::Empty => {}
        Raw::Text(s) => push_field(out, s.as_bytes(), delim),
        Raw::Number(n) => format_number(*n, out),
        Raw::Bool(b) => out.extend_from_slice(if *b { b"TRUE" } else { b"FALSE" }),
        Raw::Error(e) => push_field(out, e.as_str().as_bytes(), delim),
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
    file: File,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<File> {
    let delim = opts.delimiter;
    let eol: &[u8] = match opts.eol {
        Eol::Lf => b"\n",
        Eol::CrLf => b"\r\n",
    };
    let mut w = BufWriter::with_capacity(1 << 20, file);
    let mut line: Vec<u8> = Vec::with_capacity(4096);
    if opts.bom {
        w.write_all(b"\xEF\xBB\xBF")?;
    }
    let header = feed.header();
    if let Some(h) = &header {
        for (i, s) in h.iter().enumerate() {
            if i > 0 {
                line.push(delim);
            }
            push_field(&mut line, s.as_bytes(), delim);
        }
        line.extend_from_slice(eol);
        if !opts.bom {
            quote_leading_bom(&mut line, delim, eol.len());
        }
        w.write_all(&line)?;
    }
    let mut first_line = header.is_none() && !opts.bom;
    let total = feed.rows().max(1) as f32;
    // The feed only stops through its cancel token: forward user cancellation and IO errors.
    let inner_cancel = Cancel::new();
    let mut io_err: Option<std::io::Error> = None;
    let mut n: u64 = 0;
    let r = feed.for_each_row(&inner_cancel, &mut |_, cells| {
        if io_err.is_some() {
            return;
        }
        line.clear();
        for (i, c) in cells.iter().enumerate() {
            if i > 0 {
                line.push(delim);
            }
            push_cell(&mut line, c, delim);
        }
        line.extend_from_slice(eol);
        if first_line {
            quote_leading_bom(&mut line, delim, eol.len());
            first_line = false;
        }
        if let Err(e) = w.write_all(&line) {
            io_err = Some(e);
            inner_cancel.cancel();
            return;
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
    w.into_inner().map_err(|e| CoreError::Io(e.into_error()))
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
