//! Excel data-entry interpretation (typed cell input) and en-US date/time text parsing.
use crate::Entry;
use vg_core::{DateSystem, ErrorKind, Locale};
use vg_datetime::{civil_to_serial, days_in_month, Civil};

/// Current calendar year from the system clock (UTC).
pub(crate) fn current_year() -> i32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    vg_datetime::civil_from_days((secs / 86_400) as i64).y
}

/// [`crate::parse_entry`] with an explicit current year for dates typed without one
/// ("1/2" is January 2 of `today_year`). Deterministic; used by tests and by callers that
/// keep their own clock.
pub fn parse_entry_at(input: &str, loc: &Locale, sys: DateSystem, today_year: i32) -> Entry {
    if let Some(r) = input.strip_prefix('\'') {
        return Entry::Text(r.to_string());
    }
    if let Some(r) = input.strip_prefix('=') {
        if !r.is_empty() {
            return Entry::Formula(r.to_string());
        }
    }
    let s = input.trim();
    if s.is_empty() {
        return Entry::Text(input.to_string());
    }
    if s.eq_ignore_ascii_case("true") {
        return Entry::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return Entry::Bool(false);
    }
    if let Some(e) = ErrorKind::parse(s) {
        return Entry::Error(e);
    }
    if let Some((v, f)) = parse_number_entry(s, loc) {
        return Entry::Number(v, f.map(str::to_string));
    }
    if let Some((v, den)) = fraction(s, loc) {
        let f = if den < 10 { "# ?/?" } else { "# ??/??" };
        return Entry::Number(v, Some(f.to_string()));
    }
    if let Some((v, f)) = parse_datetime(s, loc, today_year) {
        if let Some(v) = crate::to_sys_unless_time(v, f, sys) {
            return Entry::Number(v, Some(f.to_string()));
        }
    }
    Entry::Text(input.to_string())
}

/// Parses digits/grouping/decimals/exponent; value truncated to 15 significant digits.
/// Returns (value, had_thousands, decimals, had_exponent).
fn mantissa(t: &str, loc: &Locale) -> Option<(f64, bool, usize, bool)> {
    let b = t.as_bytes();
    let mut i = 0;
    let mut digits = String::with_capacity(t.len());
    let mut int_len = 0usize;
    let mut groups = 0usize;
    let mut group_len = 0usize;
    let mut first_group = 0usize;
    let th = loc.thousands;
    let dp = loc.decimal;
    while i < b.len() {
        let c = b[i] as char;
        if c.is_ascii_digit() {
            digits.push(c);
            int_len += 1;
            group_len += 1;
        } else if c == th {
            if groups == 0 {
                if group_len == 0 || group_len > 3 {
                    return None;
                }
                first_group = group_len;
            } else if group_len != 3 {
                return None;
            }
            groups += 1;
            group_len = 0;
        } else {
            break;
        }
        i += 1;
    }
    let _ = first_group;
    if groups > 0 && group_len != 3 {
        return None;
    }
    let mut frac_len = 0usize;
    if i < b.len() && b[i] as char == dp {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            digits.push(b[i] as char);
            frac_len += 1;
            i += 1;
        }
    }
    if digits.is_empty() {
        return None;
    }
    let mut exp: i64 = 0;
    let mut had_exp = false;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        let mut eneg = false;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            eneg = b[i] == b'-';
            i += 1;
        }
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            exp = (exp * 10 + i64::from(b[i] - b'0')).min(1_000_000);
            i += 1;
        }
        if i == st {
            return None;
        }
        if eneg {
            exp = -exp;
        }
        had_exp = true;
    }
    if i != b.len() {
        return None;
    }
    // Truncate (not round) to 15 significant digits, like Excel's entry.
    let mut sig = 0;
    let truncated: String = digits
        .chars()
        .map(|c| {
            if sig > 0 || c != '0' {
                sig += 1;
            }
            if sig > 15 {
                '0'
            } else {
                c
            }
        })
        .collect();
    let lit = format!("{truncated}e{}", exp - frac_len as i64);
    let v: f64 = lit.parse().ok()?;
    let _ = int_len;
    v.is_finite().then_some((v, groups > 0, frac_len, had_exp))
}

/// Plain/grouped/currency/percent/scientific/parenthesised numbers with Excel's auto format.
pub(crate) fn parse_number_entry(s: &str, loc: &Locale) -> Option<(f64, Option<&'static str>)> {
    let mut t = s;
    let mut pct = false;
    if let Some(r) = t.strip_suffix('%') {
        pct = true;
        t = r.trim_end();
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
    if (paren && signed) || (pct && cur) {
        return None;
    }
    let (v, thousands, decimals, exp) = mantissa(t, loc)?;
    if exp && (cur || thousands) {
        return None;
    }
    let mut v = if pct { v / 100.0 } else { v };
    if (neg || paren) && v != 0.0 {
        v = -v;
    }
    let f = if cur {
        Some(if decimals > 0 { "$#,##0.00" } else { "$#,##0" })
    } else if pct {
        Some(if decimals > 0 { "0.00%" } else { "0%" })
    } else if exp {
        Some("0.00E+00")
    } else if thousands {
        Some(if decimals > 0 { "#,##0.00" } else { "#,##0" })
    } else {
        None
    };
    Some((v, f))
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// "1 1/2", "-2 3/4": whole number, space(s), proper fraction. Returns (value, denominator).
fn fraction(s: &str, _loc: &Locale) -> Option<(f64, u64)> {
    let (neg, t) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (w, f) = t.split_once(' ')?;
    let f = f.trim_start();
    let (n, d) = f.split_once('/')?;
    if !(all_digits(w) && all_digits(n) && all_digits(d)) || w.len() > 15 || d.len() > 9 {
        return None;
    }
    let (w, n, d): (u64, u64, u64) = (w.parse().ok()?, n.parse().ok()?, d.parse().ok()?);
    if d == 0 || n >= d {
        return None;
    }
    let v = w as f64 + n as f64 / d as f64;
    Some((if neg { -v } else { v }, d))
}

/// Value of fraction text such as "1 1/2" (used by TEXT()'s coercion).
pub(crate) fn parse_fraction_text(s: &str, loc: &Locale) -> Option<f64> {
    fraction(s, loc).map(|(v, _)| v)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DTok {
    Num(u32, u8),
    Mon(u8),
}

fn month_of(word: &str, loc: &Locale) -> Option<u8> {
    let w = word.to_ascii_lowercase();
    for (i, m) in loc.months.iter().enumerate() {
        let ml = m.to_ascii_lowercase();
        if w == ml || (w.len() >= 3 && ml.starts_with(&w)) || (w == "sept" && i == 8) {
            return Some(i as u8 + 1);
        }
    }
    None
}

fn is_weekday(word: &str, loc: &Locale) -> bool {
    let w = word.to_ascii_lowercase();
    loc.days.iter().any(|d| {
        let dl = d.to_ascii_lowercase();
        w == dl || (w.len() >= 3 && dl.starts_with(&w))
    })
}

fn expand_year(v: u32, nd: u8) -> Option<i32> {
    match nd {
        1 | 2 => Some(if v < 30 {
            2000 + v as i32
        } else {
            1900 + v as i32
        }),
        4 if (1900..=9999).contains(&v) => Some(v as i32),
        _ => None,
    }
}

fn ymd(y: i32, m: u32, d: u32) -> Option<f64> {
    if !(1..=12).contains(&m) || d == 0 || d > u32::from(days_in_month(y, m as u8)) {
        return None;
    }
    civil_to_serial(
        Civil {
            y,
            m: m as u8,
            d: d as u8,
        },
        DateSystem::Y1900,
    )
}

/// en-US date text to (1900 serial, auto format).
fn parse_date(s: &str, loc: &Locale, year: i32) -> Option<(f64, &'static str)> {
    let mut toks: Vec<DTok> = Vec::with_capacity(4);
    let mut gaps: Vec<String> = Vec::with_capacity(4);
    let mut gap = String::new();
    let mut words = 0;
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_digit() {
            let st = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i - st > 4 {
                return None;
            }
            let v: u32 = b[st..i].iter().collect::<String>().parse().ok()?;
            if !toks.is_empty() {
                gaps.push(std::mem::take(&mut gap));
            } else if !gap.is_empty() {
                return None;
            }
            toks.push(DTok::Num(v, (i - st) as u8));
        } else if c.is_alphabetic() {
            let st = i;
            while i < b.len() && b[i].is_alphabetic() {
                i += 1;
            }
            let w: String = b[st..i].iter().collect();
            words += 1;
            if toks.is_empty() && words == 1 && is_weekday(&w, loc) && month_of(&w, loc).is_none() {
                gap.clear();
                // "Monday, January 2, 2020": the weekday is ignored.
                while i < b.len() && matches!(b[i], ',' | ' ') {
                    i += 1;
                }
                continue;
            }
            let m = month_of(&w, loc)?;
            if !toks.is_empty() {
                gaps.push(std::mem::take(&mut gap));
            }
            toks.push(DTok::Mon(m));
            if i < b.len() && b[i] == '.' {
                i += 1;
            }
        } else if matches!(c, '/' | '-' | ',' | ' ') {
            gap.push(c);
            i += 1;
        } else {
            return None;
        }
    }
    if !gap.trim().is_empty() || toks.is_empty() {
        return None;
    }
    let numeric_sep = |g: &str| g == "/" || g == "-";
    let word_sep = |g: &str| {
        !g.is_empty()
            && g.chars().all(|c| matches!(c, ' ' | ',' | '-' | '/'))
            && g.matches(',').count() <= 1
    };
    use DTok::*;
    match toks.as_slice() {
        [Num(a, an), Num(b, _), Num(c, cn)] => {
            if !(numeric_sep(&gaps[0]) && gaps[0] == gaps[1]) {
                return None;
            }
            if *an == 4 {
                let y = expand_year(*a, 4)?;
                Some((ymd(y, *b, *c)?, "m/d/yyyy"))
            } else {
                let y = expand_year(*c, *cn)?;
                Some((ymd(y, *a, *b)?, "m/d/yyyy"))
            }
        }
        [Num(a, _), Num(b, bn)] => {
            if !numeric_sep(&gaps[0]) {
                return None;
            }
            if let Some(v) = ymd(year, *a, *b) {
                return Some((v, "d-mmm"));
            }
            let y = expand_year(*b, *bn)?;
            Some((ymd(y, *a, 1)?, "mmm-yy"))
        }
        [Mon(m), Num(a, an)] | [Num(a, an), Mon(m)] => {
            if !word_sep(&gaps[0]) {
                return None;
            }
            if *an <= 2 {
                if let Some(v) = ymd(year, u32::from(*m), *a) {
                    return Some((v, "d-mmm"));
                }
            }
            let y = expand_year(*a, *an)?;
            Some((ymd(y, u32::from(*m), 1)?, "mmm-yy"))
        }
        [Num(d, dn), Mon(m), Num(y, yn)] | [Mon(m), Num(d, dn), Num(y, yn)] => {
            if !(word_sep(&gaps[0]) && word_sep(&gaps[1])) || *dn > 2 {
                return None;
            }
            let y = expand_year(*y, *yn)?;
            Some((ymd(y, u32::from(*m), *d)?, "d-mmm-yy"))
        }
        _ => None,
    }
}

/// Time text to (day fraction, auto format). Hours may exceed 24 without AM/PM.
fn parse_time(s: &str) -> Option<(f64, &'static str)> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    let (core, ampm) = if let Some(r) = lower.strip_suffix("am").or(lower.strip_suffix('a')) {
        (r.trim_end(), Some(false))
    } else if let Some(r) = lower.strip_suffix("pm").or(lower.strip_suffix('p')) {
        (r.trim_end(), Some(true))
    } else {
        (lower.as_str(), None)
    };
    let parts: Vec<&str> = core.split(':').collect();
    let num = |p: &str| -> Option<u32> {
        if all_digits(p) && p.len() <= 4 {
            p.parse().ok()
        } else {
            None
        }
    };
    let sec = |p: &str| -> Option<f64> {
        let (w, f) = p.split_once('.').unwrap_or((p, ""));
        if !all_digits(w) || w.len() > 2 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let v: f64 = format!("{w}.{f}0").parse().ok()?;
        (v < 60.0).then_some(v)
    };
    let (mut h, m, s, fmt): (u32, u32, f64, &'static str) = match (parts.as_slice(), ampm) {
        ([h], Some(_)) => (num(h)?, 0, 0.0, "h:mm AM/PM"),
        ([a, b], None) if b.contains('.') => (0, num(a)?, sec(b)?, "mm:ss.0"),
        ([h, m], Some(_)) => (num(h)?, num(m)?, 0.0, "h:mm AM/PM"),
        ([h, m], None) => (num(h)?, num(m)?, 0.0, "h:mm"),
        ([h, m, s], Some(_)) => (num(h)?, num(m)?, sec(s)?, "h:mm:ss AM/PM"),
        ([h, m, s], None) => (num(h)?, num(m)?, sec(s)?, "h:mm:ss"),
        _ => return None,
    };
    if parts.len() >= 2 && (parts[1].is_empty() || parts[1].split('.').next()?.len() > 2) {
        return None;
    }
    if m >= 60 {
        return None;
    }
    let mut fmt = fmt;
    match ampm {
        Some(pm) => {
            if h > 12 {
                return None;
            }
            if h == 12 {
                h = 0;
            }
            if pm {
                h += 12;
            }
        }
        None => {
            if h >= 10_000 {
                return None;
            }
            if h >= 24 && fmt != "mm:ss.0" {
                fmt = "[h]:mm:ss";
            }
        }
    }
    let v = (f64::from(h) * 3600.0 + f64::from(m) * 60.0 + s) / 86_400.0;
    Some((v, fmt))
}

/// Date, time or "date time" text to (1900 serial, auto format).
pub(crate) fn parse_datetime(s: &str, loc: &Locale, year: i32) -> Option<(f64, &'static str)> {
    if s.is_empty() {
        return None;
    }
    // The time starts at the first word containing ':' or ending in AM/PM after a number.
    let mut start = None;
    let mut pos = 0;
    let words: Vec<(usize, &str)> = s
        .split(' ')
        .map(|w| {
            let p = pos;
            pos += w.len() + 1;
            (p, w)
        })
        .filter(|(_, w)| !w.is_empty())
        .collect();
    for (k, (p, w)) in words.iter().enumerate() {
        let lw = w.to_ascii_lowercase();
        let ampm_word = matches!(lw.as_str(), "am" | "pm" | "a" | "p");
        let digits_ampm = lw.trim_end_matches(['a', 'm', 'p']).len() < lw.len()
            && all_digits(lw.trim_end_matches(['a', 'm', 'p']));
        if w.contains(':')
            || digits_ampm
            || (all_digits(w)
                && words.get(k + 1).is_some_and(|(_, n)| {
                    matches!(n.to_ascii_lowercase().as_str(), "am" | "pm" | "a" | "p")
                }))
        {
            start = Some(*p);
            break;
        }
        let _ = ampm_word;
    }
    match start {
        Some(0) => parse_time(s),
        Some(p) => {
            let (d, df) = parse_date(s[..p].trim_end(), loc, year)?;
            let (t, _) = parse_time(&s[p..])?;
            if t >= 1.0 {
                return None;
            }
            let _ = df;
            Some((d + t, "m/d/yyyy h:mm"))
        }
        None => parse_date(s, loc, year),
    }
}
