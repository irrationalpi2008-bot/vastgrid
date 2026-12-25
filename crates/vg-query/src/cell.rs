//! Allocation-free cell helpers shared by the jobs: numeric-text parsing, text rendering of
//! non-text cells and ASCII-fast case-insensitive comparison.
use std::cmp::Ordering;
use std::fmt::Write;
use vg_core::{coerce, Locale, Raw};

/// Parses a cell's text as a number the way Excel's CSV import / criteria matching does.
/// Plain decimal text takes an allocation-free fast path; "$1,000", "10%" fall back to coerce.
pub fn parse_num(s: &str) -> Option<f64> {
    let t = s.trim_matches(|c: char| c == ' ' || c == '\t');
    let b = t.as_bytes();
    let first = *b.first()?;
    if !(first.is_ascii_digit() || matches!(first, b'-' | b'+' | b'.' | b'$' | b'(')) {
        return None;
    }
    if b.iter()
        .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E'))
    {
        return fast_float2::parse::<f64, _>(b)
            .ok()
            .filter(|x| x.is_finite())
            .map(|x| if x == 0.0 { 0.0 } else { x });
    }
    if b.iter()
        .any(|c| c.is_ascii_alphabetic() && !matches!(c, b'e' | b'E'))
    {
        return None;
    }
    if let Some(inner) = t.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        return coerce::parse_number_text(inner, Locale::en_us()).map(|x| -x);
    }
    coerce::parse_number_text(t, Locale::en_us())
}

/// Numeric value of a raw cell: numbers, and text that parses as a number.
pub fn raw_num(r: &Raw<'_>) -> Option<f64> {
    match r {
        Raw::Number(n) => Some(*n),
        Raw::Text(s) => parse_num(s),
        _ => None,
    }
}

pub fn is_blank(r: &Raw<'_>) -> bool {
    match r {
        Raw::Empty => true,
        Raw::Text(s) => s.is_empty(),
        _ => false,
    }
}

/// Writes a number the way it is matched as text (integers without ".0", else shortest repr).
pub fn write_num(buf: &mut String, n: f64) {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        let _ = write!(buf, "{}", n as i64);
    } else {
        let _ = write!(buf, "{n}");
    }
}

/// Text of a cell for text-oriented predicates/search. Borrowed for text cells, rendered into
/// `buf` otherwise (no allocation once `buf` has grown).
pub fn raw_text<'a>(r: &'a Raw<'_>, buf: &'a mut String) -> &'a str {
    match r {
        Raw::Text(s) => s,
        Raw::Empty => "",
        Raw::Number(n) => {
            buf.clear();
            write_num(buf, *n);
            buf
        }
        Raw::Bool(true) => "TRUE",
        Raw::Bool(false) => "FALSE",
        Raw::Error(e) => e.as_str(),
    }
}

/// Case-insensitive comparison with `coerce::cmp_values` semantics (lowercase, then bytes).
pub fn cmp_ci(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        let (x, y) = (a.as_bytes(), b.as_bytes());
        for (p, q) in x.iter().zip(y) {
            let o = p.to_ascii_lowercase().cmp(&q.to_ascii_lowercase());
            if o != Ordering::Equal {
                return o;
            }
        }
        return x.len().cmp(&y.len());
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

pub fn eq_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    cmp_ci(a, b) == Ordering::Equal
}

/// Excel's ascending order of ASCII punctuation (digits first, then these, then letters);
/// mirrors `vg_core::coerce::cmp_values`.
const PUNCT: &[u8] = b" !\"#$%&()*,./:;?@[\\]^_`{|}~+<=>";

/// Collation weight of each ASCII byte (already lower-cased): 0 = ignored (`'` and `-`),
/// 1..=33 controls, 34..=43 digits, 44.. punctuation, then letters. Non-ASCII characters
/// encode as `0xF0` followed by their code point in three bytes, so byte order of the weight
/// string equals Excel's character order and the encoding is prefix-free.
const ASCII_W: [u8; 128] = {
    let mut w = [0u8; 128];
    let mut c = 0usize;
    while c < 128 {
        let lc = if c >= b'A' as usize && c <= b'Z' as usize {
            c + 32
        } else {
            c
        };
        w[c] = if lc == b'\'' as usize || lc == b'-' as usize {
            0
        } else if lc < 32 {
            1 + lc as u8
        } else if lc == 127 {
            33
        } else if lc >= b'0' as usize && lc <= b'9' as usize {
            34 + (lc - b'0' as usize) as u8
        } else if lc >= b'a' as usize && lc <= b'z' as usize {
            44 + PUNCT.len() as u8 + (lc - b'a' as usize) as u8
        } else {
            let mut p = 0;
            while p < PUNCT.len() && PUNCT[p] as usize != lc {
                p += 1;
            }
            44 + p as u8
        };
        c += 1;
    }
    w
};

/// Lead byte of a non-ASCII character's weight.
const WIDE: u8 = 0xF0;

/// Base letter(s) of a lowercase Latin letter with a diacritic or a ligature, so accented
/// letters sort next to their base letter (é between e and f). Mirrors the private `fold` in
/// `vg_core::coerce`; `text_order_matches_coerce` keeps the two in step.
#[inline]
fn fold(c: char) -> (char, Option<char>) {
    let base = match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
        'æ' => return ('a', Some('e')),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' | 'ð' => 'd',
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'œ' => return ('o', Some('e')),
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ß' => return ('s', Some('s')),
        'ţ' | 'ť' | 'ŧ' => 't',
        'þ' => return ('t', Some('h')),
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        _ => c,
    };
    (base, None)
}

/// Separator between the primary and secondary halves of a weight string. Every primary
/// weight is >= 1, so a string whose primary half is a prefix of another's sorts first.
const SEP: u8 = 0;

/// Streams the collation weight bytes of a string: the primary weights of its lower-cased,
/// accent-folded characters (see [`ASCII_W`]), then [`SEP`], then the secondary weights of
/// its lower-cased (unfolded) characters, which break ties by accent. Byte order of the
/// whole string equals `vg_core::coerce::cmp_values` on texts, apart from the final
/// tie-break on ignored apostrophes and hyphens, which it counts in `ignored`.
///
/// Secondary weights: an ASCII character is its code point + 1, anything else is [`WIDE`]
/// followed by its code point in three bytes (prefix-free, ordered by code point).
pub(crate) struct Weights<'a> {
    src: &'a str,
    chars: std::str::Chars<'a>,
    lower: Option<std::char::ToLowercase>,
    secondary: bool,
    done: bool,
    pend: [u8; 8],
    pn: usize,
    pi: usize,
    pub(crate) ignored: u32,
}

impl<'a> Weights<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Weights {
            src: s,
            chars: s.chars(),
            lower: None,
            secondary: false,
            done: false,
            pend: [0; 8],
            pn: 0,
            pi: 0,
            ignored: 0,
        }
    }

    fn push(&mut self, b: u8) {
        self.pend[self.pn] = b;
        self.pn += 1;
    }

    fn push_wide(&mut self, cp: u32) {
        self.push(WIDE);
        self.push((cp >> 16) as u8);
        self.push((cp >> 8) as u8);
        self.push(cp as u8);
    }

    /// Queues the weight bytes of one lower-cased character.
    fn emit(&mut self, c: char) {
        if self.secondary {
            if c.is_ascii() {
                self.push(c as u8 + 1);
            } else {
                self.push_wide(c as u32);
            }
            return;
        }
        let (x, y) = fold(c);
        for c in std::iter::once(x).chain(y) {
            if c.is_ascii() {
                self.push(ASCII_W[c as usize]);
            } else {
                self.push_wide(c as u32);
            }
        }
    }

    /// Next lower-cased, non-ignored character of the current pass.
    fn next_char(&mut self) -> Option<char> {
        loop {
            if let Some(l) = &mut self.lower {
                if let Some(c) = l.next() {
                    return Some(c);
                }
                self.lower = None;
            }
            let c = self.chars.next()?;
            if c == '\'' || c == '-' {
                if !self.secondary {
                    self.ignored += 1;
                }
                continue;
            }
            if c.is_ascii() {
                return Some(c.to_ascii_lowercase());
            }
            self.lower = Some(c.to_lowercase());
        }
    }
}

impl Iterator for Weights<'_> {
    type Item = u8;
    fn next(&mut self) -> Option<u8> {
        loop {
            if self.pi < self.pn {
                self.pi += 1;
                return Some(self.pend[self.pi - 1]);
            }
            if self.done {
                return None;
            }
            self.pn = 0;
            self.pi = 0;
            match self.next_char() {
                Some(c) => self.emit(c),
                None if !self.secondary => {
                    self.secondary = true;
                    self.chars = self.src.chars();
                    self.push(SEP);
                }
                None => self.done = true,
            }
        }
    }
}

/// Excel text order (same as `coerce::cmp_values` on two texts): case-insensitive, digits
/// before punctuation before letters, accented letters next to their base letter (accents
/// break ties, unaccented first), `'` and `-` ignored except as a final tie-break (fewer
/// first). Allocation-free.
pub fn cmp_text(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (Weights::new(a), Weights::new(b));
    loop {
        match (x.next(), y.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p != q => return p.cmp(&q),
            _ => {}
        }
    }
    x.ignored.cmp(&y.ignored)
}

/// Writes weight bytes `off..off + out.len()` of `s`'s collation string into `out` (zero
/// padded). Returns whether the weight string continues past the window and, when it does
/// not, how many characters were ignored (`'`/`-`, the final tie-break).
pub fn collate_window(s: &str, off: usize, out: &mut [u8]) -> (bool, u32) {
    out.fill(0);
    let end = off + out.len();
    let mut pos = 0usize;
    let mut put = |w: u8, pos: &mut usize| -> bool {
        if *pos >= end {
            return false;
        }
        if *pos >= off {
            out[*pos - off] = w;
        }
        *pos += 1;
        true
    };
    if s.is_ascii() {
        // Fast path: no folding, so the secondary half is the primary characters again.
        let mut ignored = 0u32;
        for &b in s.as_bytes() {
            let w = ASCII_W[b as usize];
            if w == 0 {
                ignored += 1;
                continue;
            }
            if !put(w, &mut pos) {
                return (true, ignored);
            }
        }
        if !put(SEP, &mut pos) {
            return (true, ignored);
        }
        for &b in s.as_bytes() {
            if ASCII_W[b as usize] == 0 {
                continue;
            }
            if !put(b.to_ascii_lowercase() + 1, &mut pos) {
                return (true, ignored);
            }
        }
        return (false, ignored);
    }
    let mut it = Weights::new(s);
    while let Some(w) = it.next() {
        if !put(w, &mut pos) {
            return (true, it.ignored);
        }
    }
    (false, it.ignored)
}

/// `|x|` rounded to 15 significant digits as (decimal exponent, mantissa in [1e14, 1e15)).
/// Same arithmetic as `coerce::num_eq15`, so equal keys mean "equal at 15 digits".
fn sig15(a: f64) -> (i32, u64) {
    fn scale(a: f64, p: i32) -> f64 {
        if p >= 0 {
            if p > 300 {
                a * 1e300 * 10f64.powi(p - 300)
            } else {
                a * 10f64.powi(p)
            }
        } else if p < -300 {
            a / 1e300 / 10f64.powi(-p - 300)
        } else {
            a / 10f64.powi(-p)
        }
    }
    let mut e = a.log10().floor() as i32;
    let mut m = scale(a, 14 - e).round();
    if m >= 1e15 {
        e += 1;
        m = scale(a, 14 - e).round();
    } else if m < 1e14 {
        e -= 1;
        m = scale(a, 14 - e).round();
    }
    (e, m as u64)
}

/// Order-preserving key of a number at Excel's 15-digit precision: two numbers get the same
/// key exactly when `coerce::cmp_values` calls them equal.
pub fn num15_key(x: f64) -> u64 {
    const TOP: u64 = 1 << 63;
    if x.is_nan() || x == f64::INFINITY {
        return u64::MAX;
    }
    if x == f64::NEG_INFINITY {
        return 0;
    }
    if x == 0.0 {
        return TOP;
    }
    let (e, m) = sig15(x.abs());
    // e is within -330..=310, m < 2^50.
    let mag = (((e + 400) as u64) << 50) | m;
    if x > 0.0 {
        TOP | mag
    } else {
        (TOP - 1) - mag
    }
}

/// Lower-cases into `buf` (ASCII fast path) and returns it.
pub fn lower_into<'a>(s: &str, buf: &'a mut String) -> &'a str {
    buf.clear();
    if s.is_ascii() {
        buf.extend(s.bytes().map(|b| b.to_ascii_lowercase() as char));
    } else {
        for c in s.chars() {
            buf.extend(c.to_lowercase());
        }
    }
    buf
}

/// f64 -> u64 preserving total order (negative numbers below positive).
pub fn f64_key(x: f64) -> u64 {
    let x = if x == 0.0 { 0.0 } else { x };
    let b = x.to_bits();
    if b >> 63 == 1 {
        !b
    } else {
        b | (1 << 63)
    }
}

pub fn f64_from_key(k: u64) -> f64 {
    let b = if k >> 63 == 1 { k & !(1 << 63) } else { !k };
    f64::from_bits(b)
}

/// Excel `?`, `*`, `~` wildcard pattern, matched case-insensitively against a whole cell.
#[derive(Clone, Debug)]
pub struct Wildcard {
    toks: Vec<WTok>,
}

#[derive(Clone, Debug, PartialEq)]
enum WTok {
    Lit(char),
    One,
    Any,
}

impl Wildcard {
    pub fn new(pat: &str) -> Wildcard {
        let mut toks = Vec::new();
        let mut it = pat.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '~' => match it.peek() {
                    Some(&n) if matches!(n, '?' | '*' | '~') => {
                        toks.push(WTok::Lit(n));
                        it.next();
                    }
                    _ => toks.push(WTok::Lit('~')),
                },
                '?' => toks.push(WTok::One),
                '*' => {
                    if toks.last() != Some(&WTok::Any) {
                        toks.push(WTok::Any);
                    }
                }
                c => toks.extend(c.to_lowercase().map(WTok::Lit)),
            }
        }
        Wildcard { toks }
    }

    /// The longest piece without wildcards, and the characters of all of them: what a matching
    /// text has at least.
    pub(crate) fn literal(&self) -> (String, crate::CharSet) {
        let lit = |t: &WTok| match t {
            WTok::Lit(c) => Some(*c),
            _ => None,
        };
        let pieces = self.toks.split(|t| lit(t).is_none());
        let piece = pieces.max_by_key(|p| p.len()).unwrap_or_default();
        let all: String = self.toks.iter().filter_map(lit).collect();
        (
            piece.iter().filter_map(lit).collect(),
            crate::CharSet::of(&all),
        )
    }

    /// Iterative glob matching with single-star backtracking (linear for typical patterns).
    pub fn matches(&self, s: &str) -> bool {
        let mut chars: Vec<char> = Vec::new();
        for c in s.chars() {
            chars.extend(c.to_lowercase());
        }
        let (t, c) = (&self.toks, &chars);
        let (mut ti, mut ci) = (0usize, 0usize);
        let mut star: Option<(usize, usize)> = None;
        while ci < c.len() {
            match t.get(ti) {
                Some(WTok::Any) => {
                    star = Some((ti, ci));
                    ti += 1;
                }
                Some(WTok::One) => {
                    ti += 1;
                    ci += 1;
                }
                Some(WTok::Lit(l)) if *l == c[ci] => {
                    ti += 1;
                    ci += 1;
                }
                _ => match star {
                    Some((st, sc)) => {
                        ti = st + 1;
                        ci = sc + 1;
                        star = Some((st, sc + 1));
                    }
                    None => return false,
                },
            }
        }
        t[ti..].iter().all(|x| *x == WTok::Any)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_parse_like_excel() {
        assert_eq!(parse_num(" 12.5 "), Some(12.5));
        assert_eq!(parse_num("1e3"), Some(1000.0));
        assert_eq!(parse_num("$1,000"), Some(1000.0));
        assert_eq!(parse_num("10%"), Some(0.1));
        assert_eq!(parse_num("(5)"), Some(-5.0));
        assert_eq!(parse_num("-0"), Some(0.0));
        assert_eq!(parse_num("abc"), None);
        assert_eq!(parse_num("inf"), None);
        assert_eq!(parse_num("1.2.3"), None);
        assert_eq!(parse_num(""), None);
        assert_eq!(parse_num("12abc"), None);
    }

    #[test]
    fn text_order_matches_coerce() {
        use vg_core::Value;
        let xs = [
            "",
            "a",
            "A",
            "ab",
            "a-b",
            "a'b",
            "ab-",
            "b",
            "1",
            "10",
            "9",
            " ",
            "!",
            "~",
            "z",
            "é",
            "É",
            "ß",
            "z\u{1}",
            "\u{1}",
            "a b",
            "ab c",
            "abc",
            "Straße",
            "strasse",
            "x-",
            "-x",
            "-",
            "'",
            "日本",
            "aaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaa-a",
            "_",
            "{",
            "[",
        ];
        for a in xs {
            for b in xs {
                let want = coerce::cmp_values(&Value::Text(a.into()), &Value::Text(b.into()));
                assert_eq!(cmp_text(a, b), want, "{a:?} vs {b:?}");
                // Windowed keys agree with the order wherever they differ.
                let (mut ka, mut kb) = ([0u8; 6], [0u8; 6]);
                let mut off = 0;
                let key = loop {
                    let (ma, ia) = collate_window(a, off, &mut ka);
                    let (mb, ib) = collate_window(b, off, &mut kb);
                    let ta = if ma { 255 } else { ia.min(254) as u8 };
                    let tb = if mb { 255 } else { ib.min(254) as u8 };
                    let o = ka.cmp(&kb).then(ta.cmp(&tb));
                    if o != Ordering::Equal || !(ma && mb) {
                        break o;
                    }
                    off += ka.len();
                };
                assert_eq!(key, want, "key {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn num15_keys_match_coerce() {
        use vg_core::Value;
        let xs = [
            -1e300,
            -5.0,
            -0.5,
            -1e-20,
            0.0,
            -0.0,
            1e-20,
            2e-20,
            0.1 + 0.2,
            0.3,
            0.5,
            3.0,
            1e15,
            1e15 + 1.0,
            123456789012345.6,
            123456789012345.4,
            1e23 * (1.0 - f64::EPSILON),
            1e23,
            1e300,
            f64::MIN_POSITIVE,
            5e-324,
        ];
        for a in xs {
            for b in xs {
                let want = coerce::cmp_values(&Value::Number(a), &Value::Number(b));
                assert_eq!(num15_key(a).cmp(&num15_key(b)), want, "{a} vs {b}");
            }
        }
    }

    #[test]
    fn f64_keys_order() {
        let xs = [-1e300, -5.0, -0.5, 0.0, 1e-300, 0.5, 3.0, 1e300];
        for w in xs.windows(2) {
            assert!(f64_key(w[0]) < f64_key(w[1]));
        }
        for x in xs {
            assert_eq!(f64_from_key(f64_key(x)), x);
        }
        assert_eq!(f64_key(-0.0), f64_key(0.0));
    }

    #[test]
    fn wildcards() {
        let w = Wildcard::new("a*c");
        assert!(w.matches("ABC") && w.matches("ac") && w.matches("axxxc"));
        assert!(!w.matches("abd"));
        assert!(Wildcard::new("?b").matches("ab"));
        assert!(!Wildcard::new("?b").matches("b"));
        assert!(Wildcard::new("*~*").matches("x*"));
        assert!(!Wildcard::new("*~*").matches("x"));
        assert!(Wildcard::new("~?").matches("?"));
        assert!(Wildcard::new("*").matches(""));
        assert!(Wildcard::new("a*b*c").matches("aXbYbZc"));
    }

    #[test]
    fn case_insensitive_compare() {
        assert_eq!(cmp_ci("abc", "ABD"), Ordering::Less);
        assert_eq!(cmp_ci("Ä", "ä"), Ordering::Equal);
        assert!(eq_ci("Hello", "hELLO"));
    }
}
