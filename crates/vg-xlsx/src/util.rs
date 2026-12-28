//! Small shared helpers: XML escaping, the OOXML `_xHHHH_` escape, A1 cell references and number
//! text. Everything here is allocation-light because it sits on the per-cell hot path.
use std::borrow::Cow;
use vg_core::{Col, Row, MAX_COLS_XLSX, MAX_ROWS_XLSX};

/// Appends `s` XML-escaped for element content (`&`, `<`, `>`).
pub(crate) fn push_xml_text(out: &mut Vec<u8>, s: &str) {
    push_escaped(out, s, false);
}

/// `s` without the characters XML 1.0 cannot hold (a pasted title may have them).
pub(crate) fn xml_chars(s: &str) -> String {
    let ok =
        |c: &char| *c >= ' ' && !matches!(c, '\u{FFFE}' | '\u{FFFF}') || matches!(c, '\t' | '\n');
    s.chars().filter(ok).collect()
}

/// Appends `s` XML-escaped for a double-quoted attribute value.
pub(crate) fn push_xml_attr(out: &mut Vec<u8>, s: &str) {
    push_escaped(out, s, true);
}

fn push_escaped(out: &mut Vec<u8>, s: &str, attr: bool) {
    let b = s.as_bytes();
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        let rep: &[u8] = match c {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' if attr => b"&quot;",
            b'\n' if attr => b"&#10;",
            b'\t' if attr => b"&#9;",
            _ => continue,
        };
        out.extend_from_slice(&b[start..i]);
        out.extend_from_slice(rep);
        start = i + 1;
    }
    out.extend_from_slice(&b[start..]);
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

/// True when `b[i..]` starts with an `_xHHHH_` escape.
pub(crate) fn escape_at(b: &[u8], i: usize) -> Option<u16> {
    if i + 7 <= b.len()
        && b[i] == b'_'
        && b[i + 1] == b'x'
        && b[i + 6] == b'_'
        && b[i + 2..i + 6].iter().all(|&c| is_hex(c))
    {
        let s = std::str::from_utf8(&b[i + 2..i + 6]).ok()?;
        u16::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

/// Decodes OOXML `_xHHHH_` escapes (ECMA-376 22.9.2.19 ST_Xstring). Surrogate pairs written as two
/// escapes are combined; a lone surrogate is kept literally.
pub(crate) fn decode_x_escapes(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    if !s.contains("_x") {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut lit = 0;
    while i < b.len() {
        if let Some(u) = escape_at(b, i) {
            let (ch, used) = if (0xD800..0xDC00).contains(&u) {
                match escape_at(b, i + 7) {
                    Some(lo) if (0xDC00..0xE000).contains(&lo) => {
                        let c = 0x10000 + (((u as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00);
                        (char::from_u32(c), 14)
                    }
                    _ => (None, 7),
                }
            } else {
                (char::from_u32(u as u32), 7)
            };
            if let Some(ch) = ch {
                out.push_str(&s[lit..i]);
                out.push(ch);
                i += used;
                lit = i;
                continue;
            }
            i += used;
            continue;
        }
        i += 1;
    }
    out.push_str(&s[lit..]);
    Cow::Owned(out)
}

/// Characters that cannot appear literally in SpreadsheetML text and are written as `_xHHHH_`.
fn needs_x_escape(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{B}' | '\u{C}' | '\u{D}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')
}

/// Encodes `s` for a `<t>`/`<v>` element: `_xHHHH_` for control characters, `_x005F_` for an
/// underscore that would otherwise start an escape, then XML-escapes the result into `out`.
pub(crate) fn push_ooxml_text(out: &mut Vec<u8>, s: &str) {
    push_xml_text(out, &ooxml_escape(s));
}

/// `s` with control characters (which XML 1.0 cannot hold, not even as character references)
/// as `_xHHHH_` and an underscore that would start an escape as `_x005F_`; borrowed when
/// nothing needs it. XML escaping is still to be applied.
pub(crate) fn ooxml_escape(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    let plain = !s.chars().any(needs_x_escape) && !(0..b.len()).any(|i| escape_at(b, i).is_some());
    if plain {
        return Cow::Borrowed(s);
    }
    let mut tmp = String::with_capacity(s.len() + 16);
    for (i, c) in s.char_indices() {
        if needs_x_escape(c) {
            tmp.push_str(&format!("_x{:04X}_", c as u32));
        } else if c == '_' && escape_at(b, i).is_some() {
            tmp.push_str("_x005F_");
        } else {
            tmp.push(c);
        }
    }
    Cow::Owned(tmp)
}

/// Unescapes XML text (entities) and then `_xHHHH_` escapes. Invalid UTF-8 is replaced lossily and
/// unknown entities are kept verbatim (never an error: user data must load).
pub(crate) fn decode_text(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    // An XML reader sees every line break as `\n`; a carriage return proper is written `&#13;`.
    let s: Cow<'_, str> = if s.contains('\r') {
        Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        s
    };
    let s: Cow<'_, str> = if s.contains('&') {
        Cow::Owned(unescape_entities(&s))
    } else {
        s
    };
    match decode_x_escapes(&s) {
        Cow::Borrowed(_) => s.into_owned(),
        Cow::Owned(o) => o,
    }
}

/// Resolves the five predefined XML entities and numeric character references; anything else
/// (unknown or malformed entities) is kept verbatim.
fn unescape_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|&e| e <= 12);
        let rep = end.and_then(|e| {
            let name = &rest[1..e];
            match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let code = if let Some(h) =
                        name.strip_prefix("#x").or_else(|| name.strip_prefix("#X"))
                    {
                        u32::from_str_radix(h, 16).ok()
                    } else {
                        name.strip_prefix('#').and_then(|d| d.parse::<u32>().ok())
                    };
                    code.and_then(char::from_u32)
                }
            }
            .map(|c| (c, e))
        });
        match rep {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Parses an A1 cell reference (`B12`, `$B$12`) into 0-based (row, col).
pub(crate) fn parse_cell_ref(b: &[u8]) -> Option<(Row, Col)> {
    let mut i = 0;
    if b.first() == Some(&b'$') {
        i += 1;
    }
    let mut col: u64 = 0;
    let c0 = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        col = col * 26 + (b[i].to_ascii_uppercase() - b'A' + 1) as u64;
        i += 1;
        if i - c0 > 3 {
            return None;
        }
    }
    if i == c0 {
        return None;
    }
    if b.get(i) == Some(&b'$') {
        i += 1;
    }
    let r0 = i;
    let mut row: u64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        row = row * 10 + (b[i] - b'0') as u64;
        i += 1;
        if i - r0 > 9 {
            return None;
        }
    }
    if i == r0 || i != b.len() || row == 0 {
        return None;
    }
    Some((row - 1, (col - 1) as Col))
}

/// A space-separated list of `A1` / `A1:B3` references (an `sqref`) as rectangles; entries that
/// do not parse or lie off the grid are skipped.
pub(crate) fn parse_sqref(v: &[u8]) -> Vec<crate::keep::Rect> {
    v.split(|b| b.is_ascii_whitespace())
        .filter(|t| !t.is_empty())
        .filter_map(parse_rect)
        .collect()
}

/// `A1` or `A1:B3` as a rectangle (corners put in order), `None` off the grid.
pub(crate) fn parse_rect(v: &[u8]) -> Option<crate::keep::Rect> {
    let (a, b) = match v.iter().position(|&c| c == b':') {
        Some(i) => (&v[..i], &v[i + 1..]),
        None => (v, v),
    };
    let (r1, c1) = parse_cell_ref(a)?;
    let (r2, c2) = parse_cell_ref(b)?;
    if r1.max(r2) >= MAX_ROWS_XLSX || c1.max(c2) >= MAX_COLS_XLSX {
        return None;
    }
    Some(crate::keep::Rect {
        r0: r1.min(r2) as u32,
        c0: c1.min(c2),
        r1: r1.max(r2) as u32,
        c1: c1.max(c2),
    })
}

/// Column letters for a 0-based column.
pub(crate) fn push_col_name(out: &mut Vec<u8>, c: Col) {
    let mut tmp = [0u8; 4];
    let mut n = c as u64 + 1;
    let mut i = tmp.len();
    while n > 0 && i > 0 {
        n -= 1;
        i -= 1;
        tmp[i] = b'A' + (n % 26) as u8;
        n /= 26;
    }
    out.extend_from_slice(&tmp[i..]);
}

/// Shortest round-trip text for a finite number; integers without `.0`, `-0` as `0`.
/// Returns false (and writes nothing) for NaN/Inf.
pub(crate) fn push_number(out: &mut Vec<u8>, x: f64) -> bool {
    if !x.is_finite() {
        return false;
    }
    if x == 0.0 {
        out.push(b'0');
    } else if x.fract() == 0.0 && x.abs() < 1e15 {
        let mut b = itoa::Buffer::new();
        out.extend_from_slice(b.format(x as i64).as_bytes());
    } else {
        let mut b = ryu::Buffer::new();
        out.extend_from_slice(b.format_finite(x).as_bytes());
    }
    true
}

/// Number of UTF-16 code units (Excel's notion of string length).
pub(crate) fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// Truncates to at most `max` UTF-16 code units on a char boundary.
pub(crate) fn truncate_utf16(s: &str, max: usize) -> &str {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        n += c.len_utf16();
        if n > max {
            return &s[..i];
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_breaks_of_the_xml_are_line_feeds() {
        assert_eq!(decode_text(b"a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(decode_text(b"a&#13;&#10;b_x000d_c"), "a\r\nb\rc");
    }

    #[test]
    fn x_escapes_roundtrip() {
        assert_eq!(decode_x_escapes("a_x000D_b"), "a\rb");
        assert_eq!(decode_x_escapes("_x005F_x000D_"), "_x000D_");
        assert_eq!(decode_x_escapes("_xD83D__xDE00_"), "\u{1F600}");
        assert_eq!(decode_x_escapes("_xD83D_"), "_xD83D_");
        assert_eq!(decode_x_escapes("_x12_"), "_x12_");
        for s in [
            "a\rb",
            "_x000D_",
            "tab\tnl\n",
            "\u{1}\u{1F}",
            "x_y_",
            "_x00zz_",
            "\u{FFFF}",
        ] {
            let mut out = Vec::new();
            push_ooxml_text(&mut out, s);
            let text = String::from_utf8(out).unwrap();
            assert_eq!(decode_text(text.as_bytes()), s, "{text}");
        }
    }

    #[test]
    fn xml_escaping() {
        let mut o = Vec::new();
        push_xml_attr(&mut o, "a<&>\"b");
        assert_eq!(o, b"a&lt;&amp;&gt;&quot;b");
        assert_eq!(
            decode_text(b"x &amp; &lt;y&gt; &#65; &bogus;"),
            "x & <y> A &bogus;"
        );
    }

    #[test]
    fn cell_refs() {
        assert_eq!(parse_cell_ref(b"A1"), Some((0, 0)));
        assert_eq!(parse_cell_ref(b"$AB$12"), Some((11, 27)));
        assert_eq!(parse_cell_ref(b"XFD1048576"), Some((1_048_575, 16_383)));
        assert_eq!(parse_cell_ref(b"A0"), None);
        assert_eq!(parse_cell_ref(b"1A"), None);
        assert_eq!(parse_cell_ref(b"ABCD1"), None);
        let mut o = Vec::new();
        push_col_name(&mut o, 16_383);
        assert_eq!(o, b"XFD");
    }

    #[test]
    fn numbers() {
        let f = |x: f64| {
            let mut o = Vec::new();
            push_number(&mut o, x).then(|| String::from_utf8(o).unwrap())
        };
        assert_eq!(f(1.0).as_deref(), Some("1"));
        assert_eq!(f(-0.0).as_deref(), Some("0"));
        assert_eq!(f(0.1).as_deref(), Some("0.1"));
        assert_eq!(f(-123456789012345.0).as_deref(), Some("-123456789012345"));
        assert_eq!(f(f64::NAN), None);
        assert_eq!(f(f64::INFINITY), None);
        let big = f(1e300).unwrap();
        assert_eq!(big.parse::<f64>().unwrap(), 1e300);
    }

    #[test]
    fn utf16() {
        assert_eq!(utf16_len("a\u{1F600}"), 3);
        assert_eq!(truncate_utf16("a\u{1F600}b", 2), "a");
        assert_eq!(truncate_utf16("abc", 5), "abc");
    }
}
