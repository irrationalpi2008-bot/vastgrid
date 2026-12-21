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
    let mut best = (0u32, 0u32, 0usize);
    let mut choice = b',';
    for (rank, &c) in CANDIDATES.iter().enumerate() {
        let counts = field_counts(head, Dialect { delim: c, quote }, complete);
        let (m, share) = mode(&counts);
        if m <= 1 {
            continue;
        }
        let key = ((share * 100.0).round() as u32, m, CANDIDATES.len() - rank);
        if key > best {
            best = key;
            choice = c;
        }
    }
    choice
}

/// Header heuristic: the first record is all text and either some column is mostly
/// numeric/date/bool below it, or its values are distinct, non-empty and never repeat in their
/// column below it (`unverified`: Excel itself never guesses a header).
pub(crate) fn guess_header(records: &[Vec<String>]) -> bool {
    if records.len() < 2 {
        return false;
    }
    let first = &records[0];
    if first
        .iter()
        .any(|s| !matches!(classify(s), ColType::Text | ColType::Empty))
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
                    ColType::Text => nonempty += 1,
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
    if first.iter().any(|s| s.trim().is_empty()) {
        return false;
    }
    let mut seen: Vec<&str> = first.iter().map(String::as_str).collect();
    seen.sort_unstable();
    seen.dedup();
    if seen.len() != first.len() {
        return false;
    }
    first
        .iter()
        .enumerate()
        .all(|(c, h)| rest.iter().all(|r| r.get(c) != Some(h)))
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
        assert!(guess_header(&r(&[
            &["name", "city"],
            &["Alice", "Paris"],
            &["Bob", "Rome"]
        ])));
        assert!(!guess_header(&r(&[&["x", "x"], &["a", "b"]])));
        assert!(!guess_header(&r(&[&["a", "b"], &["a", "c"]])));
        assert!(!guess_header(&r(&[&["a", ""], &["b", "c"]])));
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
