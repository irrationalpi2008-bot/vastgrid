//! Encoding, delimiter, header and line-ending detection over the head of a file.
use crate::scan::{decode_field, for_each_field, Dialect};
use crate::types::classify;
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use vg_core::{ColType, Eol};

/// Bytes examined by the sniffer.
pub(crate) const SNIFF_BYTES: usize = 64 * 1024;
/// Records examined for delimiter consistency.
const SNIFF_RECORDS: usize = 200;
/// Records examined by the header heuristic.
const HEADER_RECORDS: usize = 50;
/// Delimiter candidates in tie-break priority order.
pub(crate) const CANDIDATES: [u8; 4] = *b",\t;|";

/// Detected text encoding of the raw bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EncodingGuess {
    pub enc: &'static Encoding,
    /// Length of the byte-order mark to skip (0 if none).
    pub bom_len: usize,
}

impl EncodingGuess {
    pub fn is_utf8(&self) -> bool {
        self.enc == UTF_8
    }
    pub fn name(&self) -> String {
        self.enc.name().to_ascii_lowercase()
    }
}

/// BOM, then forced label, then UTF-16 NUL-pattern heuristic, then UTF-8 validation of the head,
/// falling back to windows-1252. Unknown forced labels are an error.
pub(crate) fn detect_encoding(head: &[u8], forced: Option<&str>) -> Result<EncodingGuess, String> {
    let bom = Encoding::for_bom(head);
    if let Some(label) = forced {
        let enc = Encoding::for_label(label.trim().as_bytes())
            .ok_or_else(|| format!("unknown encoding label {label:?}"))?;
        let bom_len = match bom {
            Some((b, len)) if b == enc => len,
            _ => 0,
        };
        return Ok(EncodingGuess { enc, bom_len });
    }
    if let Some((enc, bom_len)) = bom {
        return Ok(EncodingGuess { enc, bom_len });
    }
    // UTF-16 without BOM: ASCII-heavy text has NULs in every other byte.
    let probe = &head[..head.len().min(4096) & !1];
    if probe.len() >= 4 {
        let pairs = probe.len() / 2;
        let even_nul = probe.iter().step_by(2).filter(|&&b| b == 0).count();
        let odd_nul = probe.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        if odd_nul * 10 >= pairs * 7 && even_nul * 10 <= pairs {
            return Ok(EncodingGuess {
                enc: UTF_16LE,
                bom_len: 0,
            });
        }
        if even_nul * 10 >= pairs * 7 && odd_nul * 10 <= pairs {
            return Ok(EncodingGuess {
                enc: UTF_16BE,
                bom_len: 0,
            });
        }
    }
    let utf8 = match simdutf8::compat::from_utf8(head) {
        Ok(_) => true,
        // A multi-byte sequence cut by the end of the sample is fine.
        Err(e) => e.error_len().is_none() && head.len() - e.valid_up_to() < 4,
    };
    Ok(EncodingGuess {
        enc: if utf8 { UTF_8 } else { WINDOWS_1252 },
        bom_len: 0,
    })
}

/// Dialect facts sniffed from UTF-8 data.
#[derive(Clone, Debug)]
pub(crate) struct DialectGuess {
    pub delim: u8,
    pub has_header: bool,
    pub eol: Eol,
}

/// Splits up to `max` records of `head` into decoded strings. Drops a trailing record that may
/// be cut by the sample boundary when `complete` is false.
pub(crate) fn sample_records(
    head: &[u8],
    d: Dialect,
    max: usize,
    complete: bool,
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < head.len() && out.len() < max {
        let mut fields = Vec::new();
        let (next, _) = for_each_field(head, p, d, |_, raw| {
            fields.push(String::from_utf8_lossy(&decode_field(raw, d.quote)).into_owned());
            true
        });
        if next >= head.len() && !complete && !out.is_empty() {
            break;
        }
        out.push(fields);
        p = next;
    }
    out
}

fn field_counts(head: &[u8], d: Dialect, complete: bool) -> Vec<u32> {
    let mut counts = Vec::new();
    let mut p = 0;
    while p < head.len() && counts.len() < SNIFF_RECORDS {
        let (next, nf) = for_each_field(head, p, d, |_, _| true);
        let blank =
            next - p <= 2 && nf == 1 && head[p..next].iter().all(|&b| b == b'\n' || b == b'\r');
        if next >= head.len() && !complete && !counts.is_empty() {
            break;
        }
        if !blank {
            counts.push(nf);
        }
        p = next;
    }
    counts
}

/// Most frequent value (ties: larger value) and its share.
fn mode(counts: &[u32]) -> (u32, f64) {
    let mut sorted = counts.to_vec();
    sorted.sort_unstable();
    let (mut best, mut best_n) = (0u32, 0usize);
    let mut i = 0;
    while i < sorted.len() {
        let mut j = i;
        while j < sorted.len() && sorted[j] == sorted[i] {
            j += 1;
        }
        if j - i >= best_n {
            best = sorted[i];
            best_n = j - i;
        }
        i = j;
    }
    let share = if counts.is_empty() {
        0.0
    } else {
        best_n as f64 / counts.len() as f64
    };
    (best, share)
}

/// Picks the candidate whose field counts are most consistent (then widest, then by priority).
pub(crate) fn sniff_delimiter(head: &[u8], quote: u8, complete: bool) -> u8 {
    // (candidate, exact consistency share, modal field count)
    let mut scored: Vec<(u8, f64, u32)> = Vec::new();
    for &c in &CANDIDATES {
        let counts = field_counts(head, Dialect { delim: c, quote }, complete);
        let (m, share) = mode(&counts);
        if m > 1 {
            scored.push((c, share, m));
        }
    }
    let Some(top) = scored.iter().map(|s| s.1).reduce(f64::max) else {
        return b',';
    };
    // Most consistent first (exact share, no rounding), then widest, then priority order.
    let tied: Vec<(u8, f64, u32)> = scored.into_iter().filter(|s| s.1 >= top - 1e-9).collect();
    let has = |c: u8| tied.iter().any(|s| s.0 == c);
    // European CSV: ';' separator with decimal commas. The comma split is also consistent
    // (and wider), but it cuts every number in two.
    if has(b';') && has(b',') && semicolon_with_decimal_commas(head, quote, complete) {
        return b';';
    }
    tied.iter()
        .max_by_key(|s| {
            (
                s.2,
                CANDIDATES.len() - CANDIDATES.iter().position(|&c| c == s.0).unwrap_or(0),
            )
        })
        .map_or(b',', |s| s.0)
}

/// `[+-]digits,digits` (optionally with `.` thousands groups and a trailing `%`).
pub(crate) fn is_decimal_comma(s: &str) -> bool {
    let t = s.trim();
    let t = t.strip_suffix('%').unwrap_or(t);
    let t = t.strip_prefix(['-', '+']).unwrap_or(t);
    let Some((int, frac)) = t.split_once(',') else {
        return false;
    };
    let int_ok = !int.is_empty()
        && int.split('.').enumerate().all(|(i, g)| {
            !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()) && (i == 0 || g.len() == 3)
        });
    int_ok && !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit())
}

/// Every ';'-separated field that contains a comma is a decimal-comma number (and there is
/// at least one).
fn semicolon_with_decimal_commas(head: &[u8], quote: u8, complete: bool) -> bool {
    let recs = sample_records(
        head,
        Dialect { delim: b';', quote },
        SNIFF_RECORDS,
        complete,
    );
    let mut any = false;
    for f in recs.iter().flatten() {
        if f.contains(',') {
            if !is_decimal_comma(f) {
                return false;
            }
            any = true;
        }
    }
    any
}

/// Header heuristic: the first record is all text and some column is mostly numeric, date or
/// bool (decimal-comma numbers count) below a non-empty first-row cell. All-text files are
/// left headerless, as Excel never promotes a row.
pub(crate) fn guess_header(records: &[Vec<String>]) -> bool {
    if records.len() < 2 {
        return false;
    }
    let first = &records[0];
    // A decimal-comma number (`1,5`) classifies as text but is data, not a column name.
    if first
        .iter()
        .any(|s| is_decimal_comma(s) || !matches!(classify(s), ColType::Text | ColType::Empty))
    {
        return false;
    }
    let rest = &records[1..];
    for (c, h) in first.iter().enumerate() {
        let (mut typed, mut nonempty) = (0usize, 0usize);
        for r in rest {
            if let Some(s) = r.get(c) {
                match classify(s) {
                    ColType::Empty => {}
                    ColType::Text if !is_decimal_comma(s) => nonempty += 1,
                    _ => {
                        typed += 1;
                        nonempty += 1;
                    }
                }
            }
        }
        if typed > 0 && !h.trim().is_empty() && typed * 2 >= nonempty {
            return true;
        }
    }
    false
}

/// First record terminator outside quotes decides the reported line ending.
pub(crate) fn sniff_eol(head: &[u8], d: Dialect) -> Eol {
    let mut p = 0;
    while p < head.len() {
        let next = crate::scan::skip_record_from(head, p, d);
        if next > 0
            && next <= head.len()
            && head[next - 1] == b'\n'
            && next >= 2
            && head[next - 2] == b'\r'
        {
            return Eol::CrLf;
        }
        if next > p && next <= head.len() && matches!(head[next - 1], b'\n' | b'\r') {
            return Eol::Lf;
        }
        p = next;
    }
    Eol::Lf
}

/// Sniffs UTF-8 data (BOM already removed).
pub(crate) fn sniff_utf8(
    head: &[u8],
    quote: u8,
    delimiter: Option<u8>,
    has_header: Option<bool>,
    complete: bool,
) -> DialectGuess {
    let delim = delimiter.unwrap_or_else(|| sniff_delimiter(head, quote, complete));
    let d = Dialect { delim, quote };
    let has_header = has_header
        .unwrap_or_else(|| guess_header(&sample_records(head, d, HEADER_RECORDS, complete)));
    DialectGuess {
        delim,
        has_header,
        eol: sniff_eol(head, d),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimiters() {
        assert_eq!(sniff_delimiter(b"a,b,c\n1,2,3\n4,5,6\n", b'"', true), b',');
        assert_eq!(
            sniff_delimiter(b"a;b;c\n1,5;2;3\n4;5,5;6\n", b'"', true),
            b';'
        );
        assert_eq!(sniff_delimiter(b"a\tb\n1\t2\n", b'"', true), b'\t');
        assert_eq!(sniff_delimiter(b"a|b|c\n1|2|3\n", b'"', true), b'|');
        assert_eq!(sniff_delimiter(b"\"x,y\";b\n\"1,2\";3\n", b'"', true), b';');
        assert_eq!(sniff_delimiter(b"single\ncolumn\n", b'"', true), b',');
    }

    /// Review finding: ';' + decimal commas must not sniff as ','.
    #[test]
    fn european_semicolon_with_decimal_commas() {
        let mut f = b"Preis;Menge\n".to_vec();
        for i in 0..300 {
            f.extend_from_slice(format!("{},5;1,{}\n", i % 9, 10 + i % 80).as_bytes());
        }
        assert_eq!(sniff_delimiter(&f, b'"', true), b';');
        let g = sniff_utf8(&f, b'"', None, None, true);
        assert!(g.has_header);
        // Headerless, every value a decimal comma: both splits are fully consistent.
        assert_eq!(
            sniff_delimiter(b"1,5;2,5\n3,25;4,0\n-1.234,5;7,7\n", b'"', true),
            b';'
        );
        // A plain comma file with a ';' inside text stays comma.
        assert_eq!(sniff_delimiter(b"a,b\nx;y,1\nz,2\n", b'"', true), b',');
        assert!(is_decimal_comma("1.234,56"));
        assert!(is_decimal_comma("-0,5%"));
        assert!(!is_decimal_comma("1,234.5"));
        assert!(!is_decimal_comma("a,b"));
    }

    #[test]
    fn headers() {
        let r = |rows: &[&[&str]]| -> Vec<Vec<String>> {
            rows.iter()
                .map(|r| r.iter().map(|s| s.to_string()).collect())
                .collect()
        };
        assert!(guess_header(&r(&[
            &["id", "name"],
            &["1", "a"],
            &["2", "b"]
        ])));
        assert!(!guess_header(&r(&[&["1", "2"], &["3", "4"]])));
        assert!(!guess_header(&r(&[&["only"]])));
        assert!(!guess_header(&r(&[
            &["name", "city"],
            &["Alice", "Paris"],
            &["Bob", "Rome"]
        ])));
        assert!(!guess_header(&r(&[&["x", "x"], &["a", "b"]])));
        assert!(!guess_header(&r(&[&["a", "b"], &["a", "c"]])));
        assert!(!guess_header(&r(&[&["a", ""], &["b", "c"]])));
        // Headerless European data: the first row is decimal-comma numbers, not names.
        assert!(!guess_header(&r(&[&["1,5", "2,75"], &["3,0", "-4,125"]])));
        assert!(guess_header(&r(&[&["Preis", "Menge"], &["1,5", "2,75"]])));
    }

    #[test]
    fn encodings() {
        let g = detect_encoding(b"\xEF\xBB\xBFa,b", None).unwrap();
        assert!(g.is_utf8());
        assert_eq!(g.bom_len, 3);
        let g = detect_encoding(b"\xFF\xFEa\0,\0b\0", None).unwrap();
        assert_eq!(g.name(), "utf-16le");
        assert_eq!(g.bom_len, 2);
        let g = detect_encoding(b"\xFE\xFF\0a\0,", None).unwrap();
        assert_eq!(g.name(), "utf-16be");
        let g = detect_encoding(b"a\0,\0b\0\n\0", None).unwrap();
        assert_eq!(g.name(), "utf-16le");
        let g = detect_encoding(b"caf\xE9,1\n", None).unwrap();
        assert_eq!(g.name(), "windows-1252");
        let g = detect_encoding("café,1\n".as_bytes(), None).unwrap();
        assert!(g.is_utf8());
        // Cut multi-byte sequence at the end of the sample.
        let g = detect_encoding(b"ab\xC3", None).unwrap();
        assert!(g.is_utf8());
        let g = detect_encoding(b"abc", Some("latin1")).unwrap();
        assert_eq!(g.name(), "windows-1252");
        assert!(detect_encoding(b"abc", Some("klingon")).is_err());
    }

    #[test]
    fn eols() {
        let d = Dialect {
            delim: b',',
            quote: b'"',
        };
        assert_eq!(sniff_eol(b"a\r\nb", d), Eol::CrLf);
        assert_eq!(sniff_eol(b"\"x\r\ny\"\nb", d), Eol::Lf);
        assert_eq!(sniff_eol(b"a\rb", d), Eol::Lf);
        assert_eq!(sniff_eol(b"abc", d), Eol::Lf);
    }

    #[test]
    fn truncated_sample() {
        let d = Dialect {
            delim: b',',
            quote: b'"',
        };
        let recs = sample_records(b"a,b\n1,2\n3,", d, 10, false);
        assert_eq!(recs.len(), 2);
        let recs = sample_records(b"a,b\n1,2\n3,", d, 10, true);
        assert_eq!(recs.len(), 3);
    }
}
