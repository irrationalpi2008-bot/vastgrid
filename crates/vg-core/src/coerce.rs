//! Excel coercion and comparison rules shared by vg-formula, vg-fn, vg-query and vg-doc.
//! Owned by WP3 (numfmt). Date/time text is converted by vg-numfmt, not here.
use crate::eval::Locale;
use crate::value::{ErrorKind, Value};
use std::cmp::Ordering;

/// Excel arithmetic coercion: Empty=0, TRUE=1, numeric text parsed, other text -> #VALUE!.
pub fn to_number(v: &Value, loc: &Locale) -> std::result::Result<f64, ErrorKind> {
    match v {
        Value::Empty => Ok(0.0),
        Value::Number(n) => Ok(*n),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Text(s) => parse_number_text(s, loc).ok_or(ErrorKind::Value),
        Value::Error(e) => Err(*e),
        Value::Array(_) => Err(ErrorKind::Value),
    }
}

/// Numbers are TRUE unless 0; text "TRUE"/"FALSE" (case-insensitive) converts; other text -> #VALUE!.
pub fn to_bool(v: &Value) -> std::result::Result<bool, ErrorKind> {
    match v {
        Value::Empty => Ok(false),
        Value::Number(n) => Ok(*n != 0.0),
        Value::Bool(b) => Ok(*b),
        Value::Text(s) if s.eq_ignore_ascii_case("true") => Ok(true),
        Value::Text(s) if s.eq_ignore_ascii_case("false") => Ok(false),
        Value::Text(_) | Value::Array(_) => Err(ErrorKind::Value),
        Value::Error(e) => Err(*e),
    }
}

/// Scans `[digits with valid grouping][.digits][e[+-]digits]` covering all of `t`.
/// Returns the value (exact decimal-to-binary conversion).
fn parse_plain(t: &str, loc: &Locale) -> Option<f64> {
    let b = t.as_bytes();
    let mut i = 0;
    let mut n_digits = 0usize;
    let mut groups = 0usize;
    let mut group_len = 0usize;
    // Stack buffer for the cleaned literal handed to the std parser.
    let mut buf = [0u8; 400];
    let mut len = 0usize;
    let mut push = |c: u8| -> Option<()> {
        *buf.get_mut(len)? = c;
        len += 1;
        Some(())
    };
    let th = loc.thousands;
    let dp = loc.decimal;
    // Excel keeps 15 significant digits of a numeral and zeroes the rest (truncation).
    let mut sig = 0usize;
    let mut digit = |c: u8| -> u8 {
        if sig > 0 || c != b'0' {
            sig += 1;
        }
        if sig > 15 {
            b'0'
        } else {
            c
        }
    };
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_digit() {
            push(digit(c))?;
            n_digits += 1;
            group_len += 1;
        } else if th.is_ascii() && c == th as u8 {
            let ok = if groups == 0 {
                (1..=3).contains(&group_len)
            } else {
                group_len == 3
            };
            if !ok {
                return None;
            }
            groups += 1;
            group_len = 0;
        } else {
            break;
        }
        i += 1;
    }
    if groups > 0 && group_len != 3 {
        return None;
    }
    if i < b.len() && dp.is_ascii() && b[i] == dp as u8 {
        push(b'.')?;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            push(digit(b[i]))?;
            n_digits += 1;
            i += 1;
        }
    }
    if n_digits == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        push(b'e')?;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            push(b[i])?;
            i += 1;
        }
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            push(b[i])?;
            i += 1;
        }
        if i == st {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    let s = std::str::from_utf8(&buf[..len]).ok()?;
    s.parse::<f64>().ok()
}

/// " 1,234.5 ", "$1,000", "10%", "1e3" -> number. Dates/times are handled by vg-numfmt.
///
/// Accepted (Excel VALUE()/arithmetic rules, en-US separators from `loc`): surrounding spaces,
/// one leading `+`/`-` before or after the currency symbol, `(5)` = -5, thousands separators
/// only in valid groups of three, a decimal part, an exponent, a trailing `%` (divides by 100).
/// Rejected: `inf`, `nan`, hex, underscores, internal spaces, date or time text, and results
/// that overflow f64.
pub fn parse_number_text(s: &str, loc: &Locale) -> Option<f64> {
    let mut t = s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\u{a0}');
    if t.is_empty() {
        return None;
    }
    let mut pct = false;
    if let Some(r) = t.strip_suffix('%') {
        pct = true;
        t = r.trim_end_matches(' ');
    }
    let mut paren = false;
    if t.len() >= 2 && t.starts_with('(') && t.ends_with(')') {
        paren = true;
        t = &t[1..t.len() - 1];
    }
    let mut neg = false;
    let mut signed = false;
    let mut cur = false;
    loop {
        if !signed && (t.starts_with('-') || t.starts_with('+')) {
            neg = t.starts_with('-');
            signed = true;
            t = &t[1..];
        } else if !cur && !loc.currency.is_empty() && t.starts_with(loc.currency) {
            cur = true;
            t = &t[loc.currency.len()..];
        } else {
            break;
        }
    }
    if paren && signed {
        return None;
    }
    let mut n = parse_plain(t, loc)?;
    if pct {
        n /= 100.0;
    }
    if (neg || paren) && n != 0.0 {
        n = -n;
    }
    n.is_finite().then_some(n)
}

/// `x` rounded to 15 significant digits, as (mantissa digits, decimal exponent).
fn sig15(x: f64) -> (u64, i32) {
    let a = x.abs();
    let e = a.log10().floor() as i32;
    // Scale into [1e14, 1e15) and round; correct the estimate of e when it is off by one.
    let mut m = scale(a, 14 - e).round();
    let mut e = e;
    if m >= 1e15 {
        e += 1;
        m = scale(a, 14 - e).round();
    } else if m < 1e14 {
        e -= 1;
        m = scale(a, 14 - e).round();
    }
    (m as u64, e)
}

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

/// Equality at ~15 significant digits (so 0.1+0.2 == 0.3).
///
/// Both values are rounded to 15 significant digits and compared, so 1E15 equals 1E15+1 and
/// 0.1+0.2 equals 0.3, while values near zero are compared by their own digits (1E-20 is not
/// equal to 0 or to 2E-20).
pub fn num_eq15(a: f64, b: f64) -> bool {
    if a == b {
        return true;
    }
    if !(a.is_finite() && b.is_finite()) || a == 0.0 || b == 0.0 {
        return false;
    }
    if (a < 0.0) != (b < 0.0) {
        return false;
    }
    let (fa, fb) = (a.abs(), b.abs());
    // Fast rejection: more than ~1e-13 apart relatively can never match at 15 digits.
    if (fa - fb).abs() > fa.max(fb) * 1e-13 {
        return false;
    }
    sig15(fa) == sig15(fb)
}

fn rank(v: &Value) -> u8 {
    match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        Value::Error(_) => 3,
        Value::Array(_) => 4,
        Value::Empty => 5,
    }
}

/// Excel's ascending text sort order for ASCII punctuation (from Microsoft's "sort orders"
/// documentation): digits first, then these symbols in this order, then letters.
const PUNCT: &[u8] = b" !\"#$%&()*,./:;?@[\\]^_`{|}~+<=>";

/// Sort key of one (already lowercased) character: (class, value).
/// Classes: 0 = controls, 1 = digits, 2 = punctuation, 3 = letters and everything else.
#[inline]
fn char_key(c: char) -> (u8, u32) {
    if c.is_ascii_digit() {
        return (1, c as u32);
    }
    if c.is_ascii() {
        if let Some(p) = PUNCT.iter().position(|&x| x as char == c) {
            return (2, p as u32);
        }
        if c.is_ascii_control() {
            return (0, c as u32);
        }
    }
    (3, c as u32)
}

/// Base letter(s) of a lowercase Latin letter with a diacritic or a ligature, so accented
/// letters sort next to their base letter (é between e and f) as in Excel's collation.
/// Returns (first, optional second) base characters; other characters map to themselves.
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

/// Excel text comparison: case-insensitive (Unicode lowercase), digits before punctuation
/// before letters, accented Latin letters next to their base letter, apostrophes and hyphens
/// ignored. Ties are broken by the accents (unaccented first), then by the number of ignored
/// hyphens/apostrophes (fewer first).
///
/// The digit/punctuation order follows Microsoft's documented sort order and has not been
/// checked against Excel itself (unverified).
pub(crate) fn cmp_text(a: &str, b: &str) -> Ordering {
    fn ignored(c: &char) -> bool {
        *c == '\'' || *c == '-'
    }
    fn lower(s: &str) -> impl Iterator<Item = char> + '_ {
        s.chars()
            .filter(|c| !ignored(c))
            .flat_map(char::to_lowercase)
    }
    fn primary(s: &str) -> impl Iterator<Item = (u8, u32)> + '_ {
        lower(s)
            .flat_map(|c| {
                let (x, y) = fold(c);
                std::iter::once(x).chain(y)
            })
            .map(char_key)
    }
    primary(a)
        .cmp(primary(b))
        .then_with(|| lower(a).cmp(lower(b)))
        .then_with(|| {
            let n = |s: &str| s.chars().filter(ignored).count();
            n(a).cmp(&n(b))
        })
}

/// Total order used by sort and lookups: Number < Text < Bool < Error, text case-insensitive,
/// Empty last. (Formula comparison operators special-case Empty themselves.)
///
/// Numbers equal at 15 significant digits compare Equal; FALSE < TRUE; all errors are equal
/// (Excel keeps their original order in a stable sort).
pub fn cmp_values(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if num_eq15(*x, *y) {
                Ordering::Equal
            } else {
                x.total_cmp(y)
            }
        }
        (Value::Text(x), Value::Text(y)) => cmp_text(x, y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Error(_), Value::Error(_)) => Ordering::Equal,
        _ => rank(a).cmp(&rank(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<f64> {
        parse_number_text(s, Locale::en_us())
    }

    #[test]
    fn number_text_accepts() {
        let ok: &[(&str, f64)] = &[
            ("5", 5.0),
            (" 1,234.5 ", 1234.5),
            ("1,234,567", 1234567.0),
            ("123", 123.0),
            ("+5", 5.0),
            ("-5", -5.0),
            ("$5", 5.0),
            ("$1,000", 1000.0),
            ("-$5", -5.0),
            ("$-5", -5.0),
            ("($5)", -5.0),
            ("(5)", -5.0),
            ("(1,234.5)", -1234.5),
            ("10%", 0.1),
            ("10 %", 0.1),
            ("-50%", -0.5),
            ("1e3", 1000.0),
            ("1E+3", 1000.0),
            ("1.5e-3", 0.0015),
            (".5", 0.5),
            ("5.", 5.0),
            ("0", 0.0),
            ("-0", 0.0),
            ("007", 7.0),
            ("\t42\t", 42.0),
            ("1,234e2", 123400.0),
            ("0.1", 0.1),
            ("12345678901234567890", 12345678901234500000.0),
            ("12345678901234567", 12345678901234500.0),
            ("0.12345678901234567", 0.123456789012345),
            ("1,234,567,890,123,456", 1234567890123450.0),
            ("-1234567890123456.7e2", -123456789012345000.0),
        ];
        for (s, v) in ok {
            assert_eq!(p(s), Some(*v), "{s:?}");
        }
        assert!(p("-0").unwrap().is_sign_positive());
    }

    #[test]
    fn number_text_rejects() {
        for s in [
            "", " ", "abc", "inf", "-inf", "nan", "NaN", "infinity", "0x10", "1_000", "1 000",
            "12,34", "1,2345", ",123", "1,,234", "1,234,56", "1.234,5", "1e", "e3", "1e+", "--5",
            "+-5", "-(5)", "(-5)", "5-", "$", "%", "1/2/2020", "12:30", "1/2", "1 1/2", "TRUE",
            "1e400", "$$5", "5$", ".", "-", "1.2.3", "(5", "5)", "1..2",
        ] {
            assert_eq!(p(s), None, "{s:?}");
        }
    }

    #[test]
    fn conversions() {
        let l = Locale::en_us();
        assert_eq!(to_number(&Value::Empty, l), Ok(0.0));
        assert_eq!(to_number(&Value::Bool(true), l), Ok(1.0));
        assert_eq!(to_number(&Value::Text("3".into()), l), Ok(3.0));
        assert_eq!(
            to_number(&Value::Text("abc".into()), l),
            Err(ErrorKind::Value)
        );
        assert_eq!(
            to_number(&Value::Error(ErrorKind::NA), l),
            Err(ErrorKind::NA)
        );
        assert_eq!(to_bool(&Value::Number(0.0)), Ok(false));
        assert_eq!(to_bool(&Value::Number(-2.0)), Ok(true));
        assert_eq!(to_bool(&Value::Text("tRuE".into())), Ok(true));
        assert_eq!(to_bool(&Value::Text("False".into())), Ok(false));
        assert_eq!(to_bool(&Value::Text("yes".into())), Err(ErrorKind::Value));
        assert_eq!(to_bool(&Value::Empty), Ok(false));
        assert_eq!(
            to_bool(&Value::Error(ErrorKind::Div0)),
            Err(ErrorKind::Div0)
        );
    }

    #[test]
    fn eq15() {
        assert!(num_eq15(0.1 + 0.2, 0.3));
        assert!(num_eq15(1e15, 1e15 + 1.0));
        assert!(num_eq15(1.0, 1.0 + 1e-15));
        assert!(!num_eq15(1.0, 1.0 + 1e-14));
        assert!(num_eq15(-0.3, -(0.1 + 0.2)));
        assert!(!num_eq15(0.3, -0.3));
        assert!(!num_eq15(1e-20, 0.0));
        assert!(!num_eq15(1e-20, 2e-20));
        assert!(num_eq15(1e-300, 1e-300 * (1.0 + 1e-16)));
        assert!(num_eq15(0.0, -0.0));
        assert!(!num_eq15(f64::NAN, f64::NAN));
        assert!(num_eq15(123456789012345.0, 123456789012345.4));
        assert!(!num_eq15(123456789012345.0, 123456789012346.0));
        assert!(num_eq15(1.7976931348623157e308, 1.7976931348623155e308));
        assert!(num_eq15(5e-324, 5e-324));
        assert!(num_eq15(9.999999999999999, 10.0));
    }

    #[test]
    fn sig15_digits() {
        assert_eq!(sig15(1.0), (100_000_000_000_000, 0));
        assert_eq!(sig15(0.3), (300_000_000_000_000, -1));
        assert_eq!(sig15(0.1 + 0.2), (300_000_000_000_000, -1));
        assert_eq!(sig15(9.9999999999999995), (100_000_000_000_000, 1));
        assert_eq!(sig15(1e-310).1, -310);
    }

    fn t(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn ordering() {
        use Ordering::*;
        let n = Value::Number;
        assert_eq!(cmp_values(&n(9.0), &t("a")), Less);
        assert_eq!(cmp_values(&t("a"), &Value::Bool(false)), Less);
        assert_eq!(cmp_values(&Value::Bool(false), &Value::Bool(true)), Less);
        assert_eq!(
            cmp_values(&Value::Bool(true), &Value::Error(ErrorKind::NA)),
            Less
        );
        assert_eq!(
            cmp_values(&Value::Error(ErrorKind::NA), &Value::Error(ErrorKind::Div0)),
            Equal
        );
        assert_eq!(
            cmp_values(&Value::Error(ErrorKind::NA), &Value::Empty),
            Less
        );
        assert_eq!(cmp_values(&n(1e9), &Value::Empty), Less);
        assert_eq!(cmp_values(&n(0.1 + 0.2), &n(0.3)), Equal);
        assert_eq!(cmp_values(&n(-1.0), &n(1.0)), Less);
        assert_eq!(cmp_values(&t("abc"), &t("ABC")), Equal);
        assert_eq!(cmp_values(&t("a"), &t("B")), Less);
        assert_eq!(cmp_values(&t("Z"), &t("a")), Greater);
        assert_eq!(cmp_values(&t("10"), &t("9")), Less);
        assert_eq!(
            cmp_values(&t("9"), &t("!")),
            Less,
            "digits before punctuation"
        );
        assert_eq!(cmp_values(&t("!"), &t("a")), Less);
        assert_eq!(cmp_values(&t(" "), &t("!")), Less);
        assert_eq!(cmp_values(&t("~"), &t("+")), Less);
        assert_eq!(cmp_values(&t(">"), &t("a")), Less);
        assert_eq!(cmp_values(&t("co-op"), &t("coop")), Greater);
        assert_eq!(cmp_values(&t("coop"), &t("co-op")), Less);
        assert_eq!(cmp_values(&t("co-op"), &t("cop")), Less);
        assert_eq!(cmp_values(&t("it's"), &t("its")), Greater);
        assert_eq!(cmp_values(&t(""), &t("a")), Less);
        assert_eq!(cmp_values(&t("ÄBC"), &t("äbc")), Equal);
        assert_eq!(
            cmp_values(&t("é"), &t("z")),
            Less,
            "accents fold to the base letter"
        );
        assert_eq!(cmp_values(&t("éclair"), &t("zebra")), Less);
        assert_eq!(
            cmp_values(&t("e"), &t("é")),
            Less,
            "unaccented first on a tie"
        );
        assert_eq!(cmp_values(&t("é"), &t("f")), Less);
        assert_eq!(cmp_values(&t("Ångström"), &t("Zulu")), Less);
        assert_eq!(cmp_values(&t("Ölz"), &t("oma")), Less);
        assert_eq!(cmp_values(&t("straße"), &t("strasse")), Greater);
        assert_eq!(cmp_values(&t("straße"), &t("strasst")), Less);
        assert_eq!(cmp_values(&t("Æon"), &t("aeon")), Greater);
        assert_eq!(cmp_values(&t("Æon"), &t("af")), Less);
        assert_eq!(cmp_values(&t("ab"), &t("abc")), Less);
    }
}
