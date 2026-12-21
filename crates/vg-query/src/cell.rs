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
