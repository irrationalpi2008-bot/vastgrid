//! Private fallbacks for number-format rendering and date/time text parsing, used by TEXT,
//! VALUE, DATEVALUE, TIMEVALUE and criteria until WP3's `vg-numfmt` lands (its functions are
//! still `todo!()`). Swap these bodies for `vg_numfmt::text_fn` / `vg_numfmt::parse_date_text`
//! once WP3 merges.
//!
//! [`format_number`] understands: up to four `;` sections (pos;neg;zero;text) and `[>=n]`
//! conditions, `General`, digit placeholders `0 # ?`, decimal point, thousands separator and
//! scaling commas, `%`, scientific `E+00`/`E-00`, simple fractions (`# ?/?`, `# ??/??`, `?/4`),
//! quoted literals, `\x` / `!x` escapes, `_x` (a space), `*x` (ignored), colour tags, `[$-409]`
//! locale tags, `[$€-407]` currency tags, and the date/time tokens `yy yyyy m mm mmm mmmm mmmmm
//! d dd ddd dddd h hh m mm s ss .0 .00 .000 AM/PM A/P [h] [m] [s]`. Numbers are rounded half away
//! from zero on their 15-significant-digit decimal representation.
use crate::datetime::cal;
use vg_core::ErrorKind;

// =============================================================================================
// Date/time text parsing

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Parses en-US date/time text ("1/2/2020", "2020-01-02", "12:30", "1/2/2020 13:45",
/// "2-Jan-2020", "January 2, 2020", "1:30 PM") to a 1900-system serial. None when not a date.
/// Year-less forms ("2-Jan", "1/2") return None; see [`parse_datetime_text_in_year`].
pub fn parse_datetime_text(s: &str) -> Option<f64> {
    parse_datetime_text_in_year(s, None)
}

/// Like [`parse_datetime_text`], but year-less dates ("2-Jan", "Jan 2", "1/2") are placed in
/// `year` when it is given (DATEVALUE uses the current year, as Excel does).
pub fn parse_datetime_text_in_year(s: &str, year: Option<i32>) -> Option<f64> {
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    for k in 0..=words.len() {
        let (dw, tw) = words.split_at(k);
        let date = if dw.is_empty() {
            Some(0)
        } else {
            parse_date(&dw.join(" "), year)
        };
        let Some(date) = date else { continue };
        if tw.is_empty() {
            if dw.is_empty() {
                return None;
            }
            return Some(date as f64);
        }
        if let Some(t) = parse_time(&tw.join(" ")) {
            return Some(date as f64 + t);
        }
    }
    None
}

/// Time text -> fraction of a day (may exceed 1 for "25:00").
fn parse_time(s: &str) -> Option<f64> {
    let lower = s.to_ascii_lowercase();
    let (body, pm) = if let Some(b) = lower.strip_suffix("am") {
        (b.trim_end(), Some(false))
    } else if let Some(b) = lower.strip_suffix("pm") {
        (b.trim_end(), Some(true))
    } else {
        (lower.as_str(), None)
    };
    let (hms, frac) = match body.split_once('.') {
        Some((a, f)) => (a, Some(f)),
        None => (body, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() > 3 || (parts.len() == 1 && pm.is_none()) || (frac.is_some() && parts.len() != 3)
    {
        return None;
    }
    let digits = |p: &str, max_len: usize| -> Option<u32> {
        if p.is_empty() || p.len() > max_len || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse().ok()
    };
    let mut h = digits(parts[0], 4)?;
    let mi = match parts.get(1) {
        Some(p) => digits(p, 2)?,
        None => 0,
    };
    let sec = match parts.get(2) {
        Some(p) => digits(p, 2)?,
        None => 0,
    };
    if mi > 59 || sec > 59 {
        return None;
    }
    let frac_s = match frac {
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            format!("0.{f}").parse::<f64>().ok()?
        }
        None => 0.0,
    };
    match pm {
        Some(pm) => {
            if h > 12 {
                return None;
            }
            h %= 12;
            if pm {
                h += 12;
            }
        }
        None if h >= 10_000 => return None,
        None => {}
    }
    let secs = (h * 3600 + mi * 60 + sec) as f64 + frac_s;
    Some(secs / 86_400.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DTok<'a> {
    Num(&'a str),
    Mon(u32),
}

fn month_name(w: &str) -> Option<u32> {
    let l = w.to_ascii_lowercase();
    if l.len() < 3 {
        return None;
    }
    if l == "sept" {
        return Some(9);
    }
    MONTHS
        .iter()
        .position(|m| *m == l || (l.len() == 3 && m.starts_with(l.as_str())))
        .map(|i| i as u32 + 1)
}

fn year_of(t: &str) -> Option<i64> {
    let y: i64 = t.parse().ok()?;
    match t.len() {
        4 => Some(y),
        1 | 2 => Some(if y < 30 { 2000 + y } else { 1900 + y }),
        _ => None,
    }
}

fn valid_date(y: i64, m: u32, d: i64) -> Option<i64> {
    if !(1900..=9999).contains(&y) || !(1..=12).contains(&m) || d < 1 || d > cal::dim(y, m) as i64 {
        return None;
    }
    Some(cal::serial(y, m, d))
}

/// Date text -> 1900 serial day.
fn parse_date(s: &str, year: Option<i32>) -> Option<i64> {
    let mut toks = Vec::new();
    let mut seps = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphanumeric() {
            let st = i;
            let alpha = c.is_ascii_alphabetic();
            while i < b.len()
                && (if alpha {
                    b[i].is_ascii_alphabetic()
                } else {
                    b[i].is_ascii_digit()
                })
            {
                i += 1;
            }
            let w = &s[st..i];
            toks.push(if alpha {
                DTok::Mon(month_name(w)?)
            } else {
                DTok::Num(w)
            });
            // Accept "Jan." style abbreviations? No: keep strict.
        } else if matches!(c, b'/' | b'-' | b' ' | b',') {
            let st = i;
            while i < b.len() && matches!(b[i], b'/' | b'-' | b' ' | b',') {
                i += 1;
            }
            let sep: String = s[st..i].chars().filter(|c| *c != ' ').collect();
            if toks.is_empty() || sep.len() > 1 && sep != "," {
                return None;
            }
            seps.push(sep);
        } else {
            return None;
        }
    }
    if seps.len() + 1 != toks.len() {
        return None;
    }
    let num = |t: &str, max: usize| -> Option<i64> {
        (t.len() <= max).then_some(())?;
        t.parse().ok()
    };
    let n_mon = toks.iter().filter(|t| matches!(t, DTok::Mon(_))).count();
    match (n_mon, toks.as_slice()) {
        (0, _) => {
            // Purely numeric: separators must be all '/' or all '-'.
            let first = seps.first()?;
            if !(first == "/" || first == "-") || seps.iter().any(|x| x != first) {
                return None;
            }
            let nums: Vec<&str> = toks
                .iter()
                .map(|t| match t {
                    DTok::Num(n) => *n,
                    DTok::Mon(_) => "",
                })
                .collect();
            match nums.as_slice() {
                [a, m, d] if a.len() == 4 => valid_date(num(a, 4)?, num(m, 2)? as u32, num(d, 2)?),
                [m, d, y] => valid_date(year_of(y)?, num(m, 2)? as u32, num(d, 2)?),
                [m, y] if y.len() == 4 => valid_date(num(y, 4)?, num(m, 2)? as u32, 1),
                [m, d] => {
                    let (m, dn) = (num(m, 2)? as u32, num(d, 2)?);
                    if let Some(y) = year {
                        if let Some(v) = valid_date(y as i64, m, dn) {
                            return Some(v);
                        }
                    }
                    // "1/50" is January 1950.
                    if (1..=12).contains(&m) && dn > 31 {
                        return valid_date(year_of(d)?, m, 1);
                    }
                    None
                }
                _ => None,
            }
        }
        (1, [DTok::Num(d), DTok::Mon(m), DTok::Num(y)])
        | (1, [DTok::Mon(m), DTok::Num(d), DTok::Num(y)]) => {
            if seps.iter().filter(|s| *s == ",").count() > 1 {
                return None;
            }
            valid_date(year_of(y)?, *m, num(d, 2)?)
        }
        (1, [DTok::Num(d), DTok::Mon(m)]) | (1, [DTok::Mon(m), DTok::Num(d)]) => {
            if d.len() == 4 {
                return valid_date(num(d, 4)?, *m, 1);
            }
            let dn = num(d, 2)?;
            if dn <= cal::dim(2000, *m) as i64 && dn >= 1 {
                return valid_date(year? as i64, *m, dn);
            }
            // "Jan-50": month and two-digit year.
            valid_date(year_of(d)?, *m, 1)
        }
        _ => None,
    }
}

// =============================================================================================
// Number formatting

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Lit(String),
    /// Digit placeholder: b'0', b'#' or b'?'.
    Dig(u8),
    Point,
    Comma,
    Percent,
    /// Scientific marker; true for `E+`.
    Exp(bool),
    Slash,
    General,
    At,
    Year(usize),
    Month(usize),
    /// `m`/`mm`, resolved to Month or Minute after tokenizing.
    MonMin(usize),
    Minute(usize),
    Day(usize),
    Hour(usize),
    Second(usize),
    /// Fractional seconds digits after `ss.`.
    SubSec(usize),
    /// AM/PM marker with the strings to print.
    AmPm(String, String),
    /// Elapsed time: (b'h' | b'm' | b's', width).
    Elapsed(u8, usize),
}

impl Tok {
    fn is_date(&self) -> bool {
        matches!(
            self,
            Tok::Year(_)
                | Tok::Month(_)
                | Tok::MonMin(_)
                | Tok::Minute(_)
                | Tok::Day(_)
                | Tok::Hour(_)
                | Tok::Second(_)
                | Tok::SubSec(_)
                | Tok::AmPm(..)
                | Tok::Elapsed(..)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Clone, Debug)]
struct Section {
    toks: Vec<Tok>,
    cond: Option<(Cmp, f64)>,
}

impl Section {
    fn matches(&self, x: f64) -> Option<bool> {
        let (op, v) = self.cond?;
        Some(match op {
            Cmp::Lt => x < v,
            Cmp::Le => x <= v,
            Cmp::Gt => x > v,
            Cmp::Ge => x >= v,
            Cmp::Eq => x == v,
            Cmp::Ne => x != v,
        })
    }
}

/// Splits a format code at top-level `;`.
fn split_sections(code: &str) -> Result<Vec<String>, ErrorKind> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut it = code.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                cur.push(c);
                loop {
                    let n = it.next().ok_or(ErrorKind::Value)?;
                    cur.push(n);
                    if n == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                cur.push(c);
                if let Some(n) = it.next() {
                    cur.push(n);
                }
            }
            '[' => {
                cur.push(c);
                loop {
                    let n = it.next().ok_or(ErrorKind::Value)?;
                    cur.push(n);
                    if n == ']' {
                        break;
                    }
                }
            }
            ';' => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    if out.len() > 4 {
        return Err(ErrorKind::Value);
    }
    Ok(out)
}

fn starts_ci(ch: &[char], i: usize, pat: &str) -> bool {
    let n = pat.chars().count();
    i + n <= ch.len()
        && ch[i..i + n]
            .iter()
            .zip(pat.chars())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b))
}

fn parse_cond(s: &str) -> Option<(Cmp, f64)> {
    let (op, rest) = if let Some(r) = s.strip_prefix("<=") {
        (Cmp::Le, r)
    } else if let Some(r) = s.strip_prefix(">=") {
        (Cmp::Ge, r)
    } else if let Some(r) = s.strip_prefix("<>") {
        (Cmp::Ne, r)
    } else if let Some(r) = s.strip_prefix('<') {
        (Cmp::Lt, r)
    } else if let Some(r) = s.strip_prefix('>') {
        (Cmp::Gt, r)
    } else {
        (Cmp::Eq, s.strip_prefix('=')?)
    };
    let v: f64 = rest.trim().parse().ok()?;
    v.is_finite().then_some((op, v))
}

fn parse_section(s: &str) -> Result<Section, ErrorKind> {
    let ch: Vec<char> = s.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut cond = None;
    let mut i = 0;
    let run = |i: usize, c: char| {
        ch[i..]
            .iter()
            .take_while(|x| x.eq_ignore_ascii_case(&c))
            .count()
    };
    while i < ch.len() {
        let c = ch[i];
        match c {
            '"' => {
                let end = ch[i + 1..]
                    .iter()
                    .position(|&x| x == '"')
                    .ok_or(ErrorKind::Value)?;
                toks.push(Tok::Lit(ch[i + 1..i + 1 + end].iter().collect()));
                i += end + 2;
            }
            '\\' | '!' => {
                if let Some(n) = ch.get(i + 1) {
                    toks.push(Tok::Lit(n.to_string()));
                }
                i += 2;
            }
            '_' => {
                toks.push(Tok::Lit(" ".into()));
                i += 2;
            }
            '*' => i += 2,
            '[' => {
                let end = ch[i + 1..]
                    .iter()
                    .position(|&x| x == ']')
                    .ok_or(ErrorKind::Value)?;
                let inner: String = ch[i + 1..i + 1 + end].iter().collect();
                i += end + 2;
                let lower = inner.to_ascii_lowercase();
                const COLORS: [&str; 8] = [
                    "black", "blue", "cyan", "green", "magenta", "red", "white", "yellow",
                ];
                if COLORS.contains(&lower.as_str())
                    || lower
                        .strip_prefix("color")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                {
                    continue;
                }
                if let Some(cur) = inner.strip_prefix('$') {
                    let sym = cur.split('-').next().unwrap_or("");
                    if !sym.is_empty() {
                        toks.push(Tok::Lit(sym.to_string()));
                    }
                    continue;
                }
                let first = lower.chars().next().unwrap_or(' ');
                if matches!(first, 'h' | 'm' | 's') && lower.chars().all(|x| x == first) {
                    toks.push(Tok::Elapsed(first as u8, lower.len()));
                    continue;
                }
                if let Some(cnd) = parse_cond(&inner) {
                    cond = Some(cnd);
                    continue;
                }
                return Err(ErrorKind::Value);
            }
            '0' | '#' | '?' => {
                toks.push(Tok::Dig(c as u8));
                i += 1;
            }
            '.' => {
                let after_secs = toks
                    .iter()
                    .rev()
                    .find(|t| t.is_date())
                    .is_some_and(|t| matches!(t, Tok::Second(_) | Tok::Elapsed(b's', _)));
                let zeros = ch[i + 1..].iter().take_while(|&&x| x == '0').count();
                if after_secs && zeros > 0 {
                    toks.push(Tok::SubSec(zeros));
                    i += 1 + zeros;
                } else {
                    toks.push(Tok::Point);
                    i += 1;
                }
            }
            ',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            '%' => {
                toks.push(Tok::Percent);
                i += 1;
            }
            '/' => {
                toks.push(Tok::Slash);
                i += 1;
            }
            '@' => {
                toks.push(Tok::At);
                i += 1;
            }
            'E' | 'e' if matches!(ch.get(i + 1), Some('+') | Some('-')) => {
                toks.push(Tok::Exp(ch[i + 1] == '+'));
                i += 2;
            }
            'G' | 'g' if starts_ci(&ch, i, "general") => {
                toks.push(Tok::General);
                i += 7;
            }
            'A' | 'a' if starts_ci(&ch, i, "am/pm") => {
                let am: String = ch[i..i + 2].iter().collect();
                let pm: String = [ch[i + 3], ch[i + 4]].iter().collect();
                toks.push(Tok::AmPm(am, pm));
                i += 5;
            }
            'A' | 'a' if starts_ci(&ch, i, "a/p") => {
                toks.push(Tok::AmPm(ch[i].to_string(), ch[i + 2].to_string()));
                i += 3;
            }
            'y' | 'Y' | 'm' | 'M' | 'd' | 'D' | 'h' | 'H' | 's' | 'S' => {
                let n = run(i, c);
                i += n;
                toks.push(match c.to_ascii_lowercase() {
                    'y' => Tok::Year(n),
                    'm' if n >= 3 => Tok::Month(n),
                    'm' => Tok::MonMin(n),
                    'd' => Tok::Day(n),
                    'h' => Tok::Hour(n),
                    _ => Tok::Second(n),
                });
            }
            _ => {
                toks.push(Tok::Lit(c.to_string()));
                i += 1;
            }
        }
    }
    // Resolve m/mm: minutes right after an hour token or right before a seconds token.
    for k in 0..toks.len() {
        if let Tok::MonMin(n) = toks[k] {
            let prev = toks[..k].iter().rev().find(|t| t.is_date());
            let next = toks[k + 1..].iter().find(|t| t.is_date());
            let minute = matches!(prev, Some(Tok::Hour(_)) | Some(Tok::Elapsed(b'h', _)))
                || matches!(next, Some(Tok::Second(_)) | Some(Tok::Elapsed(b's', _)));
            toks[k] = if minute {
                Tok::Minute(n)
            } else {
                Tok::Month(n)
            };
        }
    }
    Ok(Section { toks, cond })
}

/// Renders `x` with an Excel number-format `code` (TEXT() semantics). Err(#VALUE!) when the
/// code cannot be rendered.
pub fn format_number(x: f64, code: &str) -> Result<String, ErrorKind> {
    if !x.is_finite() {
        return Err(ErrorKind::Value);
    }
    let raw = split_sections(code)?;
    let secs: Vec<Section> = raw
        .iter()
        .map(|s| parse_section(s))
        .collect::<Result<_, _>>()?;
    // Only number sections (the 4th is for text) take part.
    let nsec = secs.len().min(3);
    let has_cond = secs[0].cond.is_some() || secs.get(1).is_some_and(|s| s.cond.is_some());
    let (sec, signed) = if has_cond {
        if secs[0].matches(x).unwrap_or(x >= 0.0) {
            (&secs[0], true)
        } else if nsec >= 2 {
            match secs[1].matches(x) {
                Some(true) => (&secs[1], true),
                Some(false) if nsec >= 3 => (&secs[2], true),
                Some(false) => return Err(ErrorKind::Value),
                None => (&secs[1], true),
            }
        } else {
            return Err(ErrorKind::Value);
        }
    } else if x < 0.0 && nsec >= 2 {
        (&secs[1], false)
    } else if x == 0.0 && nsec >= 3 {
        (&secs[2], false)
    } else {
        (&secs[0], true)
    };
    let neg = signed && x < 0.0;
    if sec.toks.iter().any(Tok::is_date) {
        if x < 0.0 {
            return Err(ErrorKind::Value);
        }
        return render_date(&sec.toks, x);
    }
    let body = render_number(&sec.toks, x.abs())?;
    Ok(if neg { format!("-{body}") } else { body })
}

/// Decimal digits of |x| at 15 significant digits: value = d0.d1d2... x 10^exp (no trailing
/// zeros; empty for 0).
fn dec15(x: f64) -> (Vec<u8>, i32) {
    if x == 0.0 {
        return (Vec::new(), 0);
    }
    let s = format!("{:.14e}", x.abs());
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = e.parse().unwrap_or(0);
    let mut d: Vec<u8> = m
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    while d.last() == Some(&0) {
        d.pop();
    }
    (d, exp)
}

/// Rounds the decimal (d, e) to `nf` fraction digits, half away from zero. Returns the integer
/// digits (no leading zeros, "" for zero) and exactly `nf` fraction digits.
fn round_digits(d: &[u8], e: i32, nf: usize) -> (String, String) {
    let nf_i = nf as i32;
    let top = e.max(0);
    let len = (top + nf_i + 1) as usize;
    let mut v = vec![0u8; len];
    let digit_at = |p: i32| -> u8 {
        let k = e - p;
        if k >= 0 && (k as usize) < d.len() {
            d[k as usize]
        } else {
            0
        }
    };
    for (idx, slot) in v.iter_mut().enumerate() {
        *slot = digit_at(top - idx as i32);
    }
    let mut carry = digit_at(-nf_i - 1) >= 5;
    for slot in v.iter_mut().rev() {
        if !carry {
            break;
        }
        if *slot == 9 {
            *slot = 0;
        } else {
            *slot += 1;
            carry = false;
        }
    }
    let int_len = top as usize + 1;
    let mut int: String = v[..int_len].iter().map(|b| (b'0' + b) as char).collect();
    if carry {
        int.insert(0, '1');
    }
    let int = int.trim_start_matches('0').to_string();
    let frac = v[int_len..].iter().map(|b| (b'0' + b) as char).collect();
    (int, frac)
}

/// Excel's "General" rendering for a cell-width of 11 characters (TEXT(x,"General")).
fn general11(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let (d, e) = dec15(x);
    if (-5..11).contains(&e) {
        let nf = (9 - e.max(0)).max(0) as usize;
        let (i, f) = round_digits(&d, e, nf);
        let f = f.trim_end_matches('0');
        let i = if i.is_empty() { "0".to_string() } else { i };
        if i.len() <= 11 && !(i == "0" && f.is_empty()) {
            return if f.is_empty() { i } else { format!("{i}.{f}") };
        }
    }
    // Scientific with up to 6 significant digits.
    let (mut i, f) = round_digits(&d, 0, 5);
    let mut e = e;
    let mut f = f;
    if i.len() > 1 {
        // 9.999995 rounded up to 10.00000
        e += 1;
        f = format!("{}{}", &i[1..], f);
        f.truncate(5);
        i.truncate(1);
    }
    let f = f.trim_end_matches('0');
    let m = if f.is_empty() { i } else { format!("{i}.{f}") };
    format!("{m}E{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
}

/// Number placeholders between `from` and `to`.
fn count_digs(t: &[Tok]) -> usize {
    t.iter().filter(|t| matches!(t, Tok::Dig(_))).count()
}

/// Emits the integer part: digits right-aligned into the placeholders, leftover high digits
/// at the first placeholder, optional thousands grouping.
fn emit_int(out: &mut String, toks: &[Tok], ids: &str, group: bool, general: &str) {
    let n = count_digs(toks);
    let digits: Vec<char> = ids.chars().collect();
    let len = digits.len();
    let push = |out: &mut String, ch: char, pos: usize| {
        out.push(ch);
        if group && pos > 0 && pos % 3 == 0 {
            out.push(',');
        }
    };
    let mut idx = 0;
    for t in toks {
        match t {
            Tok::Dig(k) => {
                let j = n - 1 - idx;
                if idx == 0 && len > n {
                    for (q, &ch) in digits[..len - n].iter().enumerate() {
                        push(out, ch, len - 1 - q);
                    }
                }
                if j < len {
                    push(out, digits[len - 1 - j], j);
                } else {
                    match k {
                        b'0' => push(out, '0', j),
                        b'?' => out.push(' '),
                        _ => {}
                    }
                }
                idx += 1;
            }
            other => emit_lit(out, other, general),
        }
    }
}

fn emit_frac(out: &mut String, toks: &[Tok], fs: &str, general: &str) {
    let fd: Vec<char> = fs.chars().collect();
    let sig = fs.trim_end_matches('0').len();
    let mut k = 0;
    for t in toks {
        match t {
            Tok::Dig(kind) => {
                if k < sig {
                    out.push(fd[k]);
                } else {
                    match kind {
                        b'0' => out.push('0'),
                        b'?' => out.push(' '),
                        _ => {}
                    }
                }
                k += 1;
            }
            other => emit_lit(out, other, general),
        }
    }
}

/// Literal rendering of a non-placeholder token in a number section.
fn emit_lit(out: &mut String, t: &Tok, general: &str) {
    match t {
        Tok::Lit(s) => out.push_str(s),
        Tok::Percent => out.push('%'),
        Tok::Point => out.push('.'),
        Tok::Comma => out.push(','),
        Tok::Slash => out.push('/'),
        Tok::General | Tok::At => out.push_str(general),
        Tok::Exp(p) => out.push_str(if *p { "E+" } else { "E-" }),
        Tok::Dig(k) => out.push(*k as char),
        _ => {}
    }
}

fn render_number(toks: &[Tok], v: f64) -> Result<String, ErrorKind> {
    // Classify commas: grouping (between two placeholders), scaling (after the last
    // placeholder of a run), otherwise literal.
    let mut group = false;
    let mut scale = 0i32;
    let mut t: Vec<Tok> = Vec::with_capacity(toks.len());
    let exp_at = toks.iter().position(|t| matches!(t, Tok::Exp(_)));
    let point_at = toks.iter().position(|t| *t == Tok::Point);
    for (i, tok) in toks.iter().enumerate() {
        if *tok != Tok::Comma {
            t.push(tok.clone());
            continue;
        }
        let prev = toks[..i].iter().rev().find(|x| **x != Tok::Comma);
        let next = toks[i + 1..].iter().find(|x| **x != Tok::Comma);
        let in_int = point_at.is_none_or(|p| i < p) && exp_at.is_none_or(|p| i < p);
        match (prev, next) {
            (Some(Tok::Dig(_)), Some(Tok::Dig(_))) if in_int => group = true,
            (Some(Tok::Dig(_)), Some(Tok::Dig(_))) => {}
            (Some(Tok::Dig(_)), _) => scale += 1,
            _ => t.push(Tok::Lit(",".into())),
        }
    }
    let percent = t.iter().filter(|x| **x == Tok::Percent).count() as i32;
    let shift = 2 * percent - 3 * scale;
    let general = general11(v * 10f64.powi(2 * percent));
    let general = if t.iter().any(|x| matches!(x, Tok::General | Tok::At)) {
        general
    } else {
        String::new()
    };

    // Fractions.
    if let Some(s) = t.iter().position(|x| *x == Tok::Slash) {
        let num_ok = s > 0 && matches!(t[s - 1], Tok::Dig(_));
        let den_ok = match t.get(s + 1) {
            Some(Tok::Dig(_)) => true,
            Some(Tok::Lit(l)) => l.chars().all(|c| c.is_ascii_digit()) && l != "0",
            _ => false,
        };
        if num_ok && den_ok && exp_at.is_none() {
            return render_fraction(&t, s, v, group, &general);
        }
    }

    let (d, e) = dec15(v);
    let e = e + shift;
    let exp_at = t.iter().position(|x| matches!(x, Tok::Exp(_)));
    let end_num = exp_at.unwrap_or(t.len());
    let point_at = t[..end_num].iter().position(|x| *x == Tok::Point);
    let int_end = point_at.unwrap_or(end_num);
    let int_t = &t[..int_end];
    let frac_t = match point_at {
        Some(p) => &t[p + 1..end_num],
        None => &[][..],
    };
    let nf = count_digs(frac_t);
    let n_int = count_digs(int_t);
    let mut out = String::new();

    if let Some(xi) = exp_at {
        let k = n_int.max(1) as i32;
        let has_hash = int_t.contains(&Tok::Dig(b'#'));
        let mut ex = if d.is_empty() {
            0
        } else if has_hash && k > 1 {
            e.div_euclid(k) * k
        } else {
            e - (k - 1)
        };
        let (mut ids, mut fs) = round_digits(&d, e - ex, nf);
        let limit = if has_hash && k > 1 { k } else { k.max(1) };
        if ids.len() as i32 > limit && !d.is_empty() {
            ex += if has_hash && k > 1 { k } else { 1 };
            let r = round_digits(&d, e - ex, nf);
            ids = r.0;
            fs = r.1;
        }
        emit_int(&mut out, int_t, &ids, group, &general);
        if n_int == 0 {
            out.push_str(&ids);
        }
        if point_at.is_some() {
            out.push('.');
            emit_frac(&mut out, frac_t, &fs, &general);
        }
        let plus = matches!(t[xi], Tok::Exp(true));
        out.push('E');
        if ex < 0 {
            out.push('-');
        } else if plus {
            out.push('+');
        }
        let exp_t = &t[xi + 1..];
        let width = exp_t.iter().filter(|x| **x == Tok::Dig(b'0')).count();
        let es = format!("{:0width$}", ex.abs(), width = width.max(1));
        let mut done = false;
        for tok in exp_t {
            match tok {
                Tok::Dig(_) => {
                    if !done {
                        out.push_str(&es);
                        done = true;
                    }
                }
                other => emit_lit(&mut out, other, &general),
            }
        }
        if !done {
            out.push_str(&es);
        }
        return Ok(out);
    }

    let (ids, fs) = round_digits(&d, e, nf);
    let has_number = n_int + nf > 0 || point_at.is_some();
    emit_int(&mut out, int_t, &ids, group, &general);
    if n_int == 0 && has_number {
        let mut g = String::new();
        let len = ids.len();
        for (q, ch) in ids.chars().enumerate() {
            g.push(ch);
            let pos = len - 1 - q;
            if group && pos > 0 && pos % 3 == 0 {
                g.push(',');
            }
        }
        out.push_str(&g);
    }
    if point_at.is_some() {
        out.push('.');
        emit_frac(&mut out, frac_t, &fs, &general);
    }
    Ok(out)
}

fn render_fraction(
    t: &[Tok],
    s: usize,
    v: f64,
    group: bool,
    general: &str,
) -> Result<String, ErrorKind> {
    // Numerator placeholders: the run of digits right before the slash.
    let mut ns = s;
    while ns > 0 && matches!(t[ns - 1], Tok::Dig(_)) {
        ns -= 1;
    }
    let num_t = &t[ns..s];
    let int_t = &t[..ns];
    let has_int = count_digs(int_t) > 0;
    // Denominator: fixed digits or placeholders.
    let mut de = s + 1;
    let mut fixed = String::new();
    if let Some(Tok::Lit(_)) = t.get(de) {
        while let Some(tok) = t.get(de) {
            match tok {
                Tok::Lit(l) if l.chars().all(|c| c.is_ascii_digit()) => fixed.push_str(l),
                Tok::Dig(b'0') if !fixed.is_empty() => fixed.push('0'),
                _ => break,
            }
            de += 1;
        }
    } else {
        while matches!(t.get(de), Some(Tok::Dig(_))) {
            de += 1;
        }
    }
    let den_t = &t[s + 1..de];
    let rest = &t[de..];

    let (mut whole, f) = if has_int {
        (v.trunc(), v - v.trunc())
    } else {
        (0.0, v)
    };
    let (mut num, den): (u64, u64) = if !fixed.is_empty() {
        let dn: u64 = fixed.parse().map_err(|_| ErrorKind::Value)?;
        ((f * dn as f64).round() as u64, dn)
    } else {
        let digs = count_digs(den_t).min(5) as u32;
        let maxd = 10u64.pow(digs) - 1;
        let mut best = (0u64, 1u64);
        let mut best_err = f64::INFINITY;
        for dn in 1..=maxd.max(1) {
            let nm = (f * dn as f64).round();
            let err = (f - nm / dn as f64).abs();
            if err < best_err - 1e-15 {
                best_err = err;
                best = (nm as u64, dn);
            }
        }
        best
    };
    if has_int && num >= den && den > 0 {
        whole += (num / den) as f64;
        num %= den;
    }
    let mut out = String::new();
    let ids = if whole == 0.0 {
        String::new()
    } else {
        round_digits(&dec15(whole).0, dec15(whole).1, 0).0
    };
    let ids = if has_int && ids.is_empty() && num == 0 {
        "0".to_string()
    } else {
        ids
    };
    emit_int(&mut out, int_t, &ids, group, general);
    let width = num_t.len() + 1 + den_t.len();
    if has_int && num == 0 {
        out.push_str(&" ".repeat(width));
    } else {
        let ns = num.to_string();
        // Numerator right-aligned in its placeholders.
        let pad = num_t.len().saturating_sub(ns.len());
        for tok in &num_t[..pad] {
            match tok {
                Tok::Dig(b'0') => out.push('0'),
                Tok::Dig(b'?') => out.push(' '),
                _ => {}
            }
        }
        out.push_str(&ns);
        out.push('/');
        let ds = den.to_string();
        if fixed.is_empty() {
            out.push_str(&ds);
            for tok in den_t.iter().skip(ds.len()) {
                if *tok == Tok::Dig(b'?') {
                    out.push(' ');
                }
            }
        } else {
            out.push_str(&fixed);
        }
    }
    for tok in rest {
        emit_lit(&mut out, tok, general);
    }
    Ok(out)
}

const MON_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

fn render_date(toks: &[Tok], x: f64) -> Result<String, ErrorKind> {
    if x >= (cal::MAX_SERIAL + 1) as f64 {
        return Err(ErrorKind::Value);
    }
    let k = toks
        .iter()
        .filter_map(|t| match t {
            Tok::SubSec(n) => Some((*n).min(3)),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let scale = 10i64.pow(k as u32);
    let per_day = 86_400 * scale;
    let units = (x * per_day as f64).round() as i64;
    let day = units.div_euclid(per_day);
    if day > cal::MAX_SERIAL {
        return Err(ErrorKind::Value);
    }
    let rem = units - day * per_day;
    let (y, m, d) = cal::ymd(day);
    let wd = (cal::weekday(day) - 1) as usize;
    let h = rem / (3600 * scale);
    let mi = rem / (60 * scale) % 60;
    let s = rem / scale % 60;
    let sub = rem % scale;
    let ampm = toks.iter().any(|t| matches!(t, Tok::AmPm(..)));
    let mut out = String::new();
    for t in toks {
        match t {
            Tok::Year(n) => {
                if *n <= 2 {
                    out.push_str(&format!("{:02}", y % 100));
                } else {
                    out.push_str(&format!("{y:04}"));
                }
            }
            Tok::Month(n) => {
                let name = MON_NAMES[(m - 1) as usize];
                match n {
                    1 => out.push_str(&m.to_string()),
                    2 => out.push_str(&format!("{m:02}")),
                    3 => out.push_str(&name[..3]),
                    4 => out.push_str(name),
                    _ => out.push_str(&name[..1]),
                }
            }
            Tok::Day(n) => match n {
                1 => out.push_str(&d.to_string()),
                2 => out.push_str(&format!("{d:02}")),
                3 => out.push_str(&DAY_NAMES[wd][..3]),
                _ => out.push_str(DAY_NAMES[wd]),
            },
            Tok::Hour(n) => {
                let hh = if ampm {
                    if h % 12 == 0 {
                        12
                    } else {
                        h % 12
                    }
                } else {
                    h
                };
                if *n >= 2 {
                    out.push_str(&format!("{hh:02}"));
                } else {
                    out.push_str(&hh.to_string());
                }
            }
            Tok::Minute(n) | Tok::MonMin(n) => {
                if *n >= 2 {
                    out.push_str(&format!("{mi:02}"));
                } else {
                    out.push_str(&mi.to_string());
                }
            }
            Tok::Second(n) => {
                if *n >= 2 {
                    out.push_str(&format!("{s:02}"));
                } else {
                    out.push_str(&s.to_string());
                }
            }
            Tok::SubSec(n) => {
                let n = (*n).min(3);
                let digits = format!("{:0k$}", sub, k = k);
                out.push('.');
                out.push_str(&digits[..n.min(digits.len())]);
            }
            Tok::AmPm(am, pm) => out.push_str(if h < 12 { am } else { pm }),
            Tok::Elapsed(kind, n) => {
                let v = match kind {
                    b'h' => units / (3600 * scale),
                    b'm' => units / (60 * scale),
                    _ => units / scale,
                };
                out.push_str(&format!("{v:0n$}", n = *n));
            }
            other => emit_lit(&mut out, other, ""),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn f(x: f64, code: &str) -> String {
        format_number(x, code).unwrap_or_else(|e| panic!("{code}: {e:?}"))
    }

    fn ser(y: i64, m: u32, d: i64) -> f64 {
        cal::serial(y, m, d) as f64
    }

    #[test]
    fn parse_dates() {
        let p = parse_datetime_text;
        assert_eq!(p("1/2/2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("1/2/20"), Some(ser(2020, 1, 2)));
        assert_eq!(p("1/2/29"), Some(ser(2029, 1, 2)));
        assert_eq!(p("1/2/30"), Some(ser(1930, 1, 2)));
        assert_eq!(p("2020-01-02"), Some(ser(2020, 1, 2)));
        assert_eq!(p("2020/1/2"), Some(ser(2020, 1, 2)));
        assert_eq!(p("1-2-2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("2-Jan-2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("2 Jan 2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("2-JAN-20"), Some(ser(2020, 1, 2)));
        assert_eq!(p("Jan 2, 2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("January 2, 2020"), Some(ser(2020, 1, 2)));
        assert_eq!(p("  january   2 2020 "), Some(ser(2020, 1, 2)));
        assert_eq!(p("Sept 2, 2020"), Some(ser(2020, 9, 2)));
        assert_eq!(p("Jan-2020"), Some(ser(2020, 1, 1)));
        assert_eq!(p("Jan-50"), Some(ser(1950, 1, 1)));
        assert_eq!(p("1/2020"), Some(ser(2020, 1, 1)));
        assert_eq!(p("2/29/1900"), Some(60.0));
        assert_eq!(p("12/31/9999"), Some(2_958_465.0));
        // Year-less forms need a default year.
        assert_eq!(p("2-Jan"), None);
        assert_eq!(p("Jan 2"), None);
        assert_eq!(p("1/2"), None);
        assert_eq!(
            parse_datetime_text_in_year("2-Jan", Some(2024)),
            Some(ser(2024, 1, 2))
        );
        assert_eq!(
            parse_datetime_text_in_year("1/2", Some(2024)),
            Some(ser(2024, 1, 2))
        );
        // Rejections.
        for bad in [
            "",
            "5",
            "1.5",
            "-3",
            "1e5",
            "abc",
            "13/1/2020",
            "2/30/2020",
            "2/29/2021",
            "1/1/1899",
            "1/1/10000",
            "1/2/2020/3",
            "1 2 2020",
            "1/2-2020",
            "Jan",
            "Foo 2, 2020",
            "1//2/2020",
            "/1/2/2020",
            "1/2/2020/",
            "2020-01-02T10:00",
            "1/2/123",
            "TRUE",
            "12:",
            ":30",
            "12:60",
            "12:30:60",
            "13:00 PM",
            "1:30 XM",
            "10%",
            "$5",
        ] {
            assert_eq!(p(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn parse_times() {
        let p = |s| parse_datetime_text(s).unwrap_or(f64::NAN);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
        assert!(close(p("12:30"), 0.520_833_333_333_333_3));
        assert!(close(p("12:30:45"), 45045.0 / 86400.0));
        assert!(close(p("12:30:45.5"), 45045.5 / 86400.0));
        assert!(close(p("1:30 PM"), 48600.0 / 86400.0));
        assert!(close(p("1:30PM"), 48600.0 / 86400.0));
        assert!(close(p("1 PM"), 13.0 / 24.0));
        assert!(close(p("12 AM"), 0.0));
        assert!(close(p("12:15 am"), 900.0 / 86400.0));
        assert!(close(p("25:00"), 25.0 / 24.0));
        assert!(close(
            p("1/2/2020 13:45"),
            ser(2020, 1, 2) + 49500.0 / 86400.0
        ));
        assert!(close(
            p("2020-01-02 1:45 PM"),
            ser(2020, 1, 2) + 49500.0 / 86400.0
        ));
        assert!(close(p("Jan 2, 2020 6:00"), ser(2020, 1, 2) + 0.25));
        assert_eq!(parse_datetime_text("1:2:3:4"), None);
        assert_eq!(parse_datetime_text("12:30.5"), None);
        assert_eq!(parse_datetime_text("1/2/2020 25"), None);
    }

    #[test]
    fn numbers_basic() {
        assert_eq!(f(1234.567, "$#,##0.00"), "$1,234.57");
        assert_eq!(f(-1234.567, "$#,##0.00"), "-$1,234.57");
        assert_eq!(f(2.675, "0.00"), "2.68");
        assert_eq!(f(1.005, "0.00"), "1.01");
        assert_eq!(f(0.5, "0"), "1");
        assert_eq!(f(1.5, "0"), "2");
        assert_eq!(f(2.5, "0"), "3");
        assert_eq!(f(-2.5, "0"), "-3");
        assert_eq!(f(-0.4, "0"), "-0");
        assert_eq!(f(0.0, "0.00"), "0.00");
        assert_eq!(f(1234.0, "0000000"), "0001234");
        assert_eq!(f(0.5, "#.##"), ".5");
        assert_eq!(f(5.0, "#.##"), "5.");
        assert_eq!(f(0.0, "#"), "");
        assert_eq!(f(0.0, "#,##0"), "0");
        assert_eq!(f(12.5, ".00"), "12.50");
        assert_eq!(f(1234567.0, ".0"), "1234567.0");
        assert_eq!(f(1e15, "0"), "1000000000000000");
        assert_eq!(f(123456789012345680000.0, "0"), "123456789012346000000");
        assert_eq!(f(0.1, "0.0?"), "0.1 ");
        assert_eq!(f(5.0, "??0"), "  5");
        assert_eq!(f(0.25, "0.#0"), "0.25");
        assert_eq!(f(9.999, "0.00"), "10.00");
        assert_eq!(f(0.0005, "0.000"), "0.001");
        assert_eq!(f(0.00049, "0.000"), "0.000");
        assert!(f(1e300, "0").starts_with("1000000000000000"));
        assert_eq!(f(1e300, "0").len(), 301);
    }

    #[test]
    fn grouping_and_scaling() {
        assert_eq!(f(1234567.891, "#,##0.00"), "1,234,567.89");
        assert_eq!(f(1000000.0, "#,###"), "1,000,000");
        assert_eq!(f(999.5, "#,##0"), "1,000");
        assert_eq!(f(100.0, "#,##0"), "100");
        assert_eq!(f(1234567.0, "#,##0,"), "1,235");
        assert_eq!(f(1234567.0, "0.0,,"), "1.2");
        assert_eq!(f(1234567.0, "#,##0,,\"M\""), "1M");
        assert_eq!(f(12345.0, "0,000"), "12,345");
        assert_eq!(f(123456789.0, "000-00-0000"), "123-45-6789");
        assert_eq!(f(5551234.0, "###-####"), "555-1234");
        assert_eq!(f(123456.0, "##0° 00' 00''"), "12° 34' 56''");
        assert_eq!(f(1.0, "\",\"0"), ",1");
    }

    #[test]
    fn percent_sections_literals() {
        assert_eq!(f(0.285, "0.0%"), "28.5%");
        assert_eq!(f(0.07, "0%"), "7%");
        assert_eq!(f(1.5, "0.00%"), "150.00%");
        assert_eq!(f(0.0001, "0.00%"), "0.01%");
        assert_eq!(f(-5.0, "0;(0)"), "(5)");
        assert_eq!(f(-5.0, "0.00;[Red]-0.00"), "-5.00");
        assert_eq!(f(0.0, "0;-0;\"zero\""), "zero");
        assert_eq!(f(0.0, "0;-0;;@"), "");
        assert_eq!(f(-5.0, "0;;"), "");
        assert_eq!(f(5.0, "0;;"), "5");
        assert_eq!(f(-1234.5, "#,##0.00;(#,##0.00)"), "(1,234.50)");
        assert_eq!(f(5.0, "0 \"units\""), "5 units");
        assert_eq!(f(5.0, "0\\%"), "5%");
        assert_eq!(f(5.0, "0!%"), "5%");
        assert_eq!(f(5.0, "[Red]0.00"), "5.00");
        assert_eq!(f(5.0, "[color10]0"), "5");
        assert_eq!(f(1234.5, "[$€-407]#,##0.00"), "€1,234.50");
        assert_eq!(f(1234.5, "[$-409]#,##0.0"), "1,234.5");
        assert_eq!(f(1234.5, "[$USD] 0"), "USD 1235");
        assert_eq!(f(5.0, "_(0_)"), " 5 ");
        assert_eq!(f(5.0, "*-0"), "5");
        assert_eq!(f(5.0, ""), "");
        assert_eq!(f(5.0, "\"abc\""), "abc");
        assert_eq!(f(-5.0, "\"abc\""), "-abc");
        assert_eq!(f(5.0, "@"), "5");
        assert_eq!(
            f(1_234_567_898.0, "[<=9999999]###-####;(###) ###-####"),
            "(123) 456-7898"
        );
        assert_eq!(
            f(5_551_234.0, "[<=9999999]###-####;(###) ###-####"),
            "555-1234"
        );
        assert_eq!(f(150.0, "[>100]\"big\";\"small\""), "big");
        assert_eq!(f(50.0, "[>100]\"big\";\"small\""), "small");
        assert_eq!(f(50.0, "[>100]0;[<10]0;\"mid\""), "mid");
    }

    #[test]
    fn general_and_scientific() {
        assert_eq!(f(1234.0, "General"), "1234");
        assert_eq!(f(-2.5, "General"), "-2.5");
        assert_eq!(f(0.0, "General"), "0");
        assert_eq!(f(1.0 / 3.0, "General"), "0.333333333");
        assert_eq!(f(1234567.891, "General"), "1234567.891");
        assert_eq!(f(12345678901.0, "General"), "12345678901");
        assert_eq!(f(123456789012.0, "General"), "1.23457E+11");
        assert_eq!(f(0.00001, "General"), "0.00001");
        assert_eq!(f(0.0000012, "General"), "1.2E-06");
        assert_eq!(f(5.0, "General \"kg\""), "5 kg");
        assert_eq!(f(0.5, "0%;General"), "50%");
        assert_eq!(f(12200000.0, "0.00E+00"), "1.22E+07");
        assert_eq!(f(123.456, "0.0E+00"), "1.2E+02");
        assert_eq!(f(0.000123, "0.00E+00"), "1.23E-04");
        assert_eq!(f(0.000123, "0.00E-00"), "1.23E-04");
        assert_eq!(f(12300.0, "0.00E-00"), "1.23E04");
        assert_eq!(f(9.999, "0.00E+00"), "1.00E+01");
        assert_eq!(f(0.0, "0.00E+00"), "0.00E+00");
        assert_eq!(f(12345.0, "##0.0E+0"), "12.3E+3");
        assert_eq!(f(1234.0, "##0.0E+0"), "1.2E+3");
        assert_eq!(f(12345.0, "00.00E+00"), "12.35E+03");
        assert_eq!(f(-12345.0, "0.0E+0"), "-1.2E+4");
        assert_eq!(f(1e-300, "0.0E+000"), "1.0E-300");
    }

    #[test]
    fn fractions() {
        assert_eq!(f(4.34, "# ?/?"), "4 1/3");
        assert_eq!(f(0.34, "# ?/?").trim(), "1/3");
        assert_eq!(f(1.5, "# ??/??"), "1  1/2 ");
        assert_eq!(f(0.75, "?/?"), "3/4");
        assert_eq!(f(1.75, "?/?"), "7/4");
        assert_eq!(f(2.5, "# ?/4"), "2 2/4");
        assert_eq!(f(2.4, "# ?/10"), "2 4/10");
        assert_eq!(f(3.125, "# ???/???"), "3   1/8  ");
        assert_eq!(f(5.0, "# ?/?"), "5    ");
        assert_eq!(f(0.999, "# ?/?"), "1    ");
        assert_eq!(f(-4.5, "# ?/?"), "-4 1/2");
        assert_eq!(f(0.0, "# ?/?"), "0    ");
        assert_eq!(f(0.5, "0 ?/?"), "0 1/2");
    }

    #[test]
    fn dates_and_times() {
        let d = ser(2024, 3, 15);
        assert_eq!(f(d, "yyyy-mm-dd"), "2024-03-15");
        assert_eq!(f(d, "MM/DD/YY"), "03/15/24");
        assert_eq!(f(d, "DDDD"), "Friday");
        assert_eq!(f(d, "ddd, mmm d, yyyy"), "Fri, Mar 15, 2024");
        assert_eq!(f(d, "mmmm"), "March");
        assert_eq!(f(d, "mmmmm"), "M");
        assert_eq!(f(d, "d-mmm-yy"), "15-Mar-24");
        assert_eq!(f(d, "yyy"), "2024");
        assert_eq!(f(d, "y"), "24");
        assert_eq!(f(ser(2024, 3, 5), "m/d/yyyy"), "3/5/2024");
        assert_eq!(f(ser(2024, 3, 5), "mm"), "03");
        assert_eq!(f(0.75, "h:mm:ss"), "18:00:00");
        assert_eq!(f(0.75, "h:mm AM/PM"), "6:00 PM");
        assert_eq!(f(0.75, "h:mm am/pm"), "6:00 pm");
        assert_eq!(f(0.25, "hh:mm A/P"), "06:00 A");
        assert_eq!(f(0.0, "h AM/PM"), "12 AM");
        assert_eq!(f(0.5, "h AM/PM"), "12 PM");
        assert_eq!(f(d + 0.5, "H:MM AM/PM"), "12:00 PM");
        assert_eq!(f(1.5, "[h]:mm"), "36:00");
        assert_eq!(f(0.5, "[mm]:ss"), "720:00");
        assert_eq!(f(61.0 / 86400.0, "[ss]"), "61");
        assert_eq!(f(2.5 + 61.0 / 86400.0, "[h]:mm:ss"), "60:01:01");
        assert_eq!(f(9.0 / 24.0 + 5.0 / 1440.0, "h:m"), "9:5");
        assert_eq!(f((9.0 * 3600.0 + 307.0) / 86400.0, "m:ss"), "5:07");
        assert_eq!(f(0.5 + 0.25 / 86400.0, "h:mm:ss.00"), "12:00:00.25");
        assert_eq!(f(0.5 + 0.125 / 86400.0, "ss.000"), "00.125");
        assert_eq!(f(0.5 + 0.126 / 86400.0, "ss.0"), "00.1");
        assert_eq!(
            f(d + (13.0 * 3600.0 + 309.0) / 86400.0, "yyyy-mm-dd hh:mm:ss"),
            "2024-03-15 13:05:09"
        );
        assert_eq!(f(0.999_999_9, "hh:mm:ss"), "00:00:00");
        assert_eq!(f(0.999_999_9, "d hh:mm:ss"), "1 00:00:00");
        assert_eq!(f(60.0, "yyyy-mm-dd"), "1900-02-29");
        assert_eq!(f(0.0, "m/d/yyyy"), "1/0/1900");
        assert_eq!(
            f(ser(2024, 12, 25), "dddd, mmmm dd, yyyy"),
            "Wednesday, December 25, 2024"
        );
        assert_eq!(f(d, "\"Date: \"yyyy"), "Date: 2024");
        assert_eq!(f(d, "yyyy\\-mm"), "2024-03");
        assert_eq!(format_number(-1.0, "yyyy"), Err(ErrorKind::Value));
        assert_eq!(format_number(3e6, "yyyy"), Err(ErrorKind::Value));
    }

    #[test]
    fn bad_codes() {
        for code in ["[Bogus]0", "\"abc", "0;0;0;0;0", "[Red", "[$€-407"] {
            assert_eq!(format_number(5.0, code), Err(ErrorKind::Value), "{code}");
        }
        assert_eq!(format_number(f64::NAN, "0"), Err(ErrorKind::Value));
        assert_eq!(format_number(5.0, "[>10]0"), Err(ErrorKind::Value));
    }

    /// Deterministic fuzz: no input may panic.
    #[test]
    fn no_panics() {
        let alphabet: Vec<char> = "0#?.,%E+-/;\"\\_*[]$hmsdyAMP/ General@:!e 1234€>=<"
            .chars()
            .collect();
        let nums = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            1234.5678,
            -98765.4321,
            1e-300,
            1e300,
            2958465.9999,
            45366.5,
            1e15,
            0.999_999_999,
            7.0 / 3.0,
        ];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (next() % 14) as usize;
            let code: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            for &x in &nums {
                let _ = format_number(x, &code);
            }
            let _ = parse_datetime_text(&code);
            let _ = parse_datetime_text_in_year(&code, Some(2024));
        }
    }
}
