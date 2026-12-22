//! Pure fill-handle series detection (Excel AutoFill rules), independent of `Document`.
//!
//! A line of seed cells (one column of a vertical fill, one row of a horizontal fill) is split
//! into runs of consecutive cells of the same kind (numbers of one date/time class, texts
//! with a number sharing prefix and suffix, items of one built-in list, everything else on its
//! own). Seed position `i` (0-based in sheet order) extends past the seed by repeating the seed
//! block: target position `i` maps to seed position `o = i mod k` and cycle `c = i div k`, and
//! the run owning `o` is evaluated at `x = c * run_len + (o - run_start)`, where the run's own
//! seeds sit at `x = 0..run_len`. Positions before the seed (fill up/left) are negative, so
//! every rule runs backwards naturally.
use vg_core::{DateSystem, ErrorKind, Value};
use vg_datetime::{add_months, serial_to_civil};

/// How a fill-handle drag fills the target (Excel's Auto Fill Options).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FillMode {
    /// Excel's default drag: numbers need two seeds to form a series (one number is copied);
    /// dates, times, text with a number and built-in list items step on their own.
    #[default]
    Auto,
    /// "Copy Cells": repeat the seed pattern; formulas are shifted, nothing increments.
    Copy,
    /// "Fill Series" (or Ctrl-drag of a single number): like `Auto`, but a single number
    /// also steps by 1.
    Series,
}

/// Date/time class of a number, from its effective number format.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum NumKind {
    /// Not a date or time format.
    #[default]
    Plain,
    /// Date without a time part (steps by days, months or years).
    Date,
    /// Time of day without a date part (a single seed steps by one hour).
    Time,
    /// Date and time (a single seed steps by one day).
    DateTime,
}

/// One seed cell of a fill line, as seen by the series detector.
#[derive(Clone, Debug, PartialEq)]
pub struct FillSeed {
    /// The cell's value (for a formula, its last computed value).
    pub value: Value,
    /// Date/time class of a numeric value (ignored for other values).
    pub num: NumKind,
    /// The cell holds a formula: it is always copied (shifted), never extended as a series.
    pub formula: bool,
}

impl FillSeed {
    /// A constant seed of class `num`.
    pub fn new(value: Value, num: NumKind) -> FillSeed {
        FillSeed {
            value,
            num,
            formula: false,
        }
    }
}

/// Classifies a number-format code: `"m/d/yyyy"` is a date, `"h:mm"` a time,
/// `"m/d/yyyy h:mm"` both; anything that is not a date/time format (or does not parse) is
/// `Plain`. `m`/`mm` is a minute next to `h` or `s` and a month otherwise.
pub fn num_kind_of_format(code: &str) -> NumKind {
    match vg_numfmt::Format::parse(code) {
        Ok(f) if f.is_date_time() => {}
        _ => return NumKind::Plain,
    }
    let mut toks = String::new();
    let mut elapsed = false;
    let mut chars = code.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                }
            }
            '\\' | '_' | '*' => {
                chars.next();
            }
            '[' => {
                let mut inner = String::new();
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                    inner.push(c.to_ascii_lowercase());
                }
                if !inner.is_empty() && inner.chars().all(|c| matches!(c, 'h' | 'm' | 's')) {
                    elapsed = true;
                    toks.push_str(&inner);
                }
            }
            c => toks.push(c.to_ascii_lowercase()),
        }
    }
    let ampm = toks.contains("am/pm") || toks.contains("a/p");
    let toks = toks.replace("am/pm", " ").replace("a/p", " ");
    let h_or_s = toks.contains('h') || toks.contains('s');
    let date = toks.contains('y')
        || toks.contains('d')
        || toks.contains("mmm")
        || (toks.contains('m') && !h_or_s);
    let time = h_or_s || ampm || elapsed;
    match (date, time) {
        (true, true) => NumKind::DateTime,
        (true, false) => NumKind::Date,
        (false, true) => NumKind::Time,
        (false, false) => NumKind::Plain,
    }
}

/// The values a fill-handle drag would write past the seed, for UI previews and tests.
///
/// `backward` = filling up or left: the result holds the cells before the seed, nearest
/// first. Otherwise it holds the cells after the seed in order. Formula seeds (and every
/// seed in `Copy` mode) repeat their `value` here; a document fill shifts their references.
pub fn series_preview(
    seeds: &[FillSeed],
    n: usize,
    mode: FillMode,
    backward: bool,
    sys: DateSystem,
) -> Vec<Value> {
    if seeds.is_empty() {
        return vec![Value::Empty; n];
    }
    let plan = Plan::new(seeds, mode, sys);
    let k = seeds.len() as i64;
    (0..n as i64)
        .map(|t| {
            let i = if backward { -1 - t } else { k + t };
            match plan.at(i) {
                Gen::Value(v) => v,
                Gen::Copy(o) => seeds[o].value.clone(),
            }
        })
        .collect()
}

/// One generated cell: a new value, or a copy of seed position `o` (formulas shifted).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Gen {
    Value(Value),
    Copy(usize),
}

const LISTS: [&[&str]; 4] = [
    &["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
    &[
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ],
    &[
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ],
    &[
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
    ],
];

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Case {
    Upper,
    Lower,
    Proper,
}

fn case_of(s: &str) -> Case {
    let letters: Vec<char> = s.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() > 1 && letters.iter().all(|c| c.is_uppercase()) {
        Case::Upper
    } else if !letters.is_empty() && letters.iter().all(|c| c.is_lowercase()) {
        Case::Lower
    } else {
        Case::Proper
    }
}

fn apply_case(s: &str, case: Case) -> String {
    match case {
        Case::Upper => s.to_uppercase(),
        Case::Lower => s.to_lowercase(),
        Case::Proper => s.to_string(),
    }
}

/// Bit mask of the built-in lists that contain `s` (case-insensitive).
fn list_mask(s: &str) -> u8 {
    let mut m = 0;
    for (l, items) in LISTS.iter().enumerate() {
        if items.iter().any(|it| it.eq_ignore_ascii_case(s)) {
            m |= 1 << l;
        }
    }
    m
}

fn list_index(l: usize, s: &str) -> i64 {
    LISTS[l]
        .iter()
        .position(|it| it.eq_ignore_ascii_case(s))
        .unwrap_or(0) as i64
}

/// Text with an incrementable number: `prefix` + digits (trailing number), or digits +
/// optional ordinal suffix + `suffix` (leading number).
#[derive(Clone, Debug, PartialEq, Eq)]
struct TextPat {
    prefix: String,
    suffix: String,
    leading: bool,
    /// Ordinal suffix after a leading number ("1st"); true = written in upper case.
    ordinal: Option<bool>,
    /// Zero-padded width ("007" = 3), 1 when not padded.
    width: usize,
    /// "Q1", "Qtr1", "Quarter 1": cycles 1..=4.
    quarter: bool,
}

impl TextPat {
    fn same_series(&self, o: &TextPat) -> bool {
        self.prefix == o.prefix
            && self.suffix == o.suffix
            && self.leading == o.leading
            && self.ordinal.is_some() == o.ordinal.is_some()
            && self.quarter == o.quarter
    }

    fn render(&self, n: i64) -> String {
        let n = if self.quarter {
            (n - 1).rem_euclid(4) + 1
        } else {
            n.abs()
        };
        let digits = format!("{n:0width$}", width = self.width);
        if self.leading {
            let ord = match self.ordinal {
                Some(upper) => {
                    let o = ordinal_suffix(n);
                    if upper {
                        o.to_uppercase()
                    } else {
                        o.to_string()
                    }
                }
                None => String::new(),
            };
            format!("{digits}{ord}{}", self.suffix)
        } else {
            format!("{}{digits}", self.prefix)
        }
    }
}

fn ordinal_suffix(n: i64) -> &'static str {
    if (11..=13).contains(&(n % 100)) {
        return "th";
    }
    match n % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    }
}

/// Numbers longer than this are not incremented (they would not round-trip through f64).
const MAX_DIGITS: usize = 15;

fn parse_textnum(s: &str) -> Option<(TextPat, i64)> {
    let b = s.as_bytes();
    let tail = b.iter().rev().take_while(|c| c.is_ascii_digit()).count();
    let width = |d: &str| {
        if d.len() > 1 && d.starts_with('0') {
            d.len()
        } else {
            1
        }
    };
    if tail > 0 {
        let start = b.len() - tail;
        let digits = &s[start..];
        if digits.len() > MAX_DIGITS {
            return None;
        }
        let v: i64 = digits.parse().ok()?;
        let prefix = &s[..start];
        let p = prefix.trim_end().to_ascii_lowercase();
        let quarter = matches!(p.as_str(), "q" | "qtr" | "quarter") && (1..=4).contains(&v);
        return Some((
            TextPat {
                prefix: prefix.to_string(),
                suffix: String::new(),
                leading: false,
                ordinal: None,
                width: width(digits),
                quarter,
            },
            v,
        ));
    }
    let head = b.iter().take_while(|c| c.is_ascii_digit()).count();
    if head == 0 || head > MAX_DIGITS {
        return None;
    }
    let digits = &s[..head];
    let v: i64 = digits.parse().ok()?;
    let rest = &s[head..];
    let mut ordinal = None;
    let mut suffix = rest;
    if rest.len() >= 2 && rest.is_char_boundary(2) {
        let (o, after) = rest.split_at(2);
        let lower = o.to_ascii_lowercase();
        let next_alpha = after.chars().next().is_some_and(|c| c.is_alphabetic());
        if matches!(lower.as_str(), "st" | "nd" | "rd" | "th") && !next_alpha {
            ordinal = Some(o.chars().all(|c| c.is_ascii_uppercase()));
            suffix = after;
        }
    }
    Some((
        TextPat {
            prefix: String::new(),
            suffix: suffix.to_string(),
            leading: true,
            ordinal,
            width: width(digits),
            quarter: false,
        },
        v,
    ))
}

/// What one seed cell is, for run grouping.
#[derive(Clone, Debug)]
enum Class {
    Copy,
    Num(NumKind, f64),
    Text(TextPat, i64),
    List(u8, String),
}

fn classify(s: &FillSeed) -> Class {
    if s.formula {
        return Class::Copy;
    }
    match &s.value {
        Value::Number(n) if n.is_finite() => Class::Num(s.num, *n),
        Value::Text(t) => {
            let m = list_mask(t);
            if m != 0 {
                return Class::List(m, t.to_string());
            }
            match parse_textnum(t) {
                Some((p, v)) => Class::Text(p, v),
                None => Class::Copy,
            }
        }
        _ => Class::Copy,
    }
}

#[derive(Clone, Debug)]
enum Rule {
    Copy,
    /// `y0 + step * x` (exact arithmetic sequence).
    Linear {
        y0: f64,
        step: f64,
        /// Plain numbers are kept at 15 significant digits (dates/times stay exact).
        round: bool,
    },
    /// Least-squares line through the seeds: `ym + slope * (x - xm)`.
    Trend {
        xm: f64,
        ym: f64,
        slope: f64,
        round: bool,
    },
    /// Dates stepping by whole months from `base` (EDATE clamping), time part kept.
    Months {
        base: f64,
        months: i64,
        frac: f64,
        sys: DateSystem,
    },
    /// Text with a number: `round(a + b * x)` rendered with the pattern.
    Text {
        pat: TextPat,
        a: f64,
        b: f64,
    },
    /// Built-in list item `(i0 + step * x) mod len`.
    List {
        list: usize,
        i0: i64,
        step: i64,
        case: Case,
    },
}

#[derive(Clone, Debug)]
struct Run {
    start: usize,
    len: usize,
    rule: Rule,
}

/// Series plan of one fill line.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    k: usize,
    runs: Vec<Run>,
    /// Run index of every seed position.
    owner: Vec<usize>,
}

/// `(a, b)` such that `a + b * x` is the least-squares line through `(i, ys[i])`, or the exact
/// arithmetic sequence when the seeds are equally spaced (avoids rounding noise).
fn line_fit(ys: &[f64]) -> (f64, f64, bool) {
    let n = ys.len();
    if n == 1 {
        return (ys[0], 0.0, true);
    }
    let d = ys[1] - ys[0];
    let scale = ys.iter().fold(1.0f64, |m, y| m.max(y.abs()));
    let exact = ys
        .iter()
        .enumerate()
        .all(|(i, y)| (ys[0] + d * i as f64 - y).abs() <= 1e-12 * scale);
    if exact {
        return (ys[0], d, true);
    }
    let (xm, ym) = trend_means(ys);
    let slope = trend_slope(ys, xm, ym);
    (ym - slope * xm, slope, false)
}

fn trend_means(ys: &[f64]) -> (f64, f64) {
    let n = ys.len() as f64;
    ((n - 1.0) / 2.0, ys.iter().sum::<f64>() / n)
}

fn trend_slope(ys: &[f64], xm: f64, ym: f64) -> f64 {
    let mut sxy = 0.0;
    let mut sxx = 0.0;
    for (i, y) in ys.iter().enumerate() {
        let dx = i as f64 - xm;
        sxy += dx * (y - ym);
        sxx += dx * dx;
    }
    if sxx == 0.0 {
        0.0
    } else {
        sxy / sxx
    }
}

/// Month step when every seed is on the same day of month and consecutive seeds are the same
/// non-zero number of months apart.
fn month_step(ys: &[f64], sys: DateSystem) -> Option<i64> {
    let civ: Vec<_> = ys
        .iter()
        .map(|&y| serial_to_civil(y, sys).map(|(c, _)| c))
        .collect::<Option<Vec<_>>>()?;
    let day = civ[0].d;
    if civ.iter().any(|c| c.d != day || c.d == 0) {
        return None;
    }
    let idx: Vec<i64> = civ
        .iter()
        .map(|c| i64::from(c.y) * 12 + i64::from(c.m))
        .collect();
    let m = idx[1] - idx[0];
    if m == 0 || idx.windows(2).any(|w| w[1] - w[0] != m) {
        return None;
    }
    Some(m)
}

fn num_rule(kind: NumKind, ys: &[f64], mode: FillMode, sys: DateSystem) -> Rule {
    if ys.len() == 1 {
        return match (kind, mode) {
            (NumKind::Plain, FillMode::Auto) => Rule::Copy,
            (NumKind::Time, _) => Rule::Linear {
                y0: ys[0],
                step: 1.0 / 24.0,
                round: false,
            },
            _ => Rule::Linear {
                y0: ys[0],
                step: 1.0,
                round: kind == NumKind::Plain,
            },
        };
    }
    if matches!(kind, NumKind::Date | NumKind::DateTime) {
        if let Some(months) = month_step(ys, sys) {
            return Rule::Months {
                base: ys[0],
                months,
                frac: ys[0] - ys[0].trunc(),
                sys,
            };
        }
    }
    let (a, b, exact) = line_fit(ys);
    if exact {
        Rule::Linear {
            y0: a,
            step: b,
            round: kind == NumKind::Plain,
        }
    } else {
        let (xm, ym) = trend_means(ys);
        Rule::Trend {
            xm,
            ym,
            slope: trend_slope(ys, xm, ym),
            round: kind == NumKind::Plain,
        }
    }
}

fn number(v: f64, round: bool) -> Value {
    if !v.is_finite() {
        Value::Error(ErrorKind::Num)
    } else if v == 0.0 {
        Value::Number(0.0)
    } else {
        Value::Number(if round { round15(v) } else { v })
    }
}

/// Rounds to 15 significant digits, the precision Excel keeps for entered and generated
/// numbers (so 0.1, 0.2 continue with 0.3, not 0.30000000000000004).
fn round15(v: f64) -> f64 {
    format!("{v:.14e}").parse::<f64>().unwrap_or(v)
}

impl Plan {
    /// Groups the seeds into runs and picks each run's rule.
    pub(crate) fn new(seeds: &[FillSeed], mode: FillMode, sys: DateSystem) -> Plan {
        let k = seeds.len();
        let classes: Vec<Class> = if mode == FillMode::Copy {
            vec![Class::Copy; k]
        } else {
            seeds.iter().map(classify).collect()
        };
        let mut runs = Vec::new();
        let mut owner = vec![0; k];
        let mut i = 0;
        while i < k {
            let mut j = i + 1;
            let mut mask = match &classes[i] {
                Class::List(m, _) => *m,
                _ => 0,
            };
            while j < k {
                let joins = match (&classes[i], &classes[j]) {
                    (Class::Num(a, _), Class::Num(b, _)) => a == b,
                    (Class::Text(a, _), Class::Text(b, _)) => a.same_series(b),
                    (Class::List(..), Class::List(m, _)) if mask & m != 0 => {
                        mask &= m;
                        true
                    }
                    _ => false,
                };
                if !joins {
                    break;
                }
                j += 1;
            }
            let rule = Self::rule(&classes[i..j], mask, mode, sys);
            for o in owner.iter_mut().take(j).skip(i) {
                *o = runs.len();
            }
            runs.push(Run {
                start: i,
                len: j - i,
                rule,
            });
            i = j;
        }
        Plan { k, runs, owner }
    }

    fn rule(run: &[Class], mask: u8, mode: FillMode, sys: DateSystem) -> Rule {
        match &run[0] {
            Class::Copy => Rule::Copy,
            Class::Num(kind, _) => {
                let ys: Vec<f64> = run
                    .iter()
                    .map(|c| match c {
                        Class::Num(_, y) => *y,
                        _ => 0.0,
                    })
                    .collect();
                num_rule(*kind, &ys, mode, sys)
            }
            Class::Text(pat, _) => {
                let vs: Vec<f64> = run
                    .iter()
                    .map(|c| match c {
                        Class::Text(_, v) => *v as f64,
                        _ => 0.0,
                    })
                    .collect();
                let (a, b) = if vs.len() == 1 {
                    (vs[0], 1.0)
                } else {
                    let (a, b, _) = line_fit(&vs);
                    (a, b)
                };
                Rule::Text {
                    pat: pat.clone(),
                    a,
                    b,
                }
            }
            Class::List(_, first) => {
                let list = mask.trailing_zeros() as usize;
                if list >= LISTS.len() {
                    return Rule::Copy;
                }
                let n = LISTS[list].len() as i64;
                let idx: Vec<i64> = run
                    .iter()
                    .map(|c| match c {
                        Class::List(_, s) => list_index(list, s),
                        _ => 0,
                    })
                    .collect();
                let step = if idx.len() == 1 {
                    1
                } else {
                    let s = (idx[1] - idx[0]).rem_euclid(n);
                    if idx.windows(2).any(|w| (w[1] - w[0]).rem_euclid(n) != s) {
                        return Rule::Copy;
                    }
                    s
                };
                Rule::List {
                    list,
                    i0: idx[0],
                    step,
                    case: case_of(first),
                }
            }
        }
    }

    /// True when every position just copies its seed (no series anywhere).
    pub(crate) fn all_copy(&self) -> bool {
        self.runs.iter().all(|r| matches!(r.rule, Rule::Copy))
    }

    /// The cell at seed-relative position `i` (seeds are `0..k`; negative = before the seed).
    pub(crate) fn at(&self, i: i64) -> Gen {
        let k = self.k as i64;
        let c = i.div_euclid(k);
        let o = i.rem_euclid(k) as usize;
        let run = &self.runs[self.owner[o]];
        let x = c.saturating_mul(run.len as i64) + (o - run.start) as i64;
        let xf = x as f64;
        match &run.rule {
            Rule::Copy => Gen::Copy(o),
            Rule::Linear { y0, step, round } => Gen::Value(number(y0 + step * xf, *round)),
            Rule::Trend {
                xm,
                ym,
                slope,
                round,
            } => Gen::Value(number(ym + slope * (xf - xm), *round)),
            Rule::Months {
                base,
                months,
                frac,
                sys,
            } => {
                let m = months.saturating_mul(x);
                let v = i32::try_from(m)
                    .ok()
                    .and_then(|m| add_months(*base, m, *sys))
                    .map_or(Value::Error(ErrorKind::Num), |d| number(d + frac, false));
                Gen::Value(v)
            }
            Rule::Text { pat, a, b } => {
                let v = (a + b * xf).round();
                if !v.is_finite() || v.abs() >= 1e15 {
                    return Gen::Copy(o);
                }
                Gen::Value(Value::Text(pat.render(v as i64).into()))
            }
            Rule::List {
                list,
                i0,
                step,
                case,
            } => {
                let items = LISTS[*list];
                let n = items.len() as i64;
                let idx = (i0 + (step % n) * (x % n)).rem_euclid(n) as usize;
                Gen::Value(Value::Text(apply_case(items[idx], *case).into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SYS: DateSystem = DateSystem::Y1900;

    fn n(x: f64) -> FillSeed {
        FillSeed::new(Value::Number(x), NumKind::Plain)
    }
    fn t(s: &str) -> FillSeed {
        FillSeed::new(Value::Text(s.into()), NumKind::Plain)
    }
    fn d(serial: f64) -> FillSeed {
        FillSeed::new(Value::Number(serial), NumKind::Date)
    }
    fn texts(v: &[Value]) -> Vec<String> {
        v.iter().map(crate::grid::plain_text).collect()
    }
    fn fwd(seeds: &[FillSeed], k: usize) -> Vec<String> {
        texts(&series_preview(seeds, k, FillMode::Auto, false, SYS))
    }
    fn serial(y: i32, m: u8, day: u8) -> f64 {
        vg_datetime::civil_to_serial(vg_datetime::Civil { y, m, d: day }, SYS).unwrap()
    }

    #[test]
    fn format_classification() {
        assert_eq!(num_kind_of_format("General"), NumKind::Plain);
        assert_eq!(num_kind_of_format("0.00"), NumKind::Plain);
        assert_eq!(num_kind_of_format("m/d/yyyy"), NumKind::Date);
        assert_eq!(num_kind_of_format("mmm-yy"), NumKind::Date);
        assert_eq!(num_kind_of_format("d-mmm"), NumKind::Date);
        assert_eq!(num_kind_of_format("h:mm AM/PM"), NumKind::Time);
        assert_eq!(num_kind_of_format("mm:ss"), NumKind::Time);
        assert_eq!(num_kind_of_format("[h]:mm:ss"), NumKind::Time);
        assert_eq!(num_kind_of_format("m/d/yyyy h:mm"), NumKind::DateTime);
        assert_eq!(num_kind_of_format("[Red]yyyy-mm-dd"), NumKind::Date);
        assert_eq!(num_kind_of_format("\"day\" 0"), NumKind::Plain);
    }

    #[test]
    fn numbers() {
        assert_eq!(fwd(&[n(5.0)], 2), ["5", "5"]);
        assert_eq!(
            texts(&series_preview(&[n(5.0)], 2, FillMode::Series, false, SYS)),
            ["6", "7"]
        );
        assert_eq!(
            texts(&series_preview(&[n(5.0)], 2, FillMode::Series, true, SYS)),
            ["4", "3"]
        );
        assert_eq!(fwd(&[n(1.0), n(3.0)], 2), ["5", "7"]);
        assert_eq!(
            texts(&series_preview(
                &[n(1.0), n(3.0)],
                2,
                FillMode::Auto,
                true,
                SYS
            )),
            ["-1", "-3"]
        );
        let v = series_preview(&[n(1.0), n(2.0), n(4.0)], 2, FillMode::Auto, false, SYS);
        match (&v[0], &v[1]) {
            (Value::Number(a), Value::Number(b)) => {
                assert!((a - 16.0 / 3.0).abs() < 1e-12);
                assert!((b - 6.833_333_333_333_333).abs() < 1e-12);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            texts(&series_preview(
                &[n(1.0), n(3.0)],
                2,
                FillMode::Copy,
                false,
                SYS
            )),
            ["1", "3"]
        );
    }

    #[test]
    fn dates_and_times() {
        let jan31 = serial(2024, 1, 31);
        assert_eq!(fwd(&[d(jan31)], 1), [format!("{}", jan31 + 1.0)]);
        // Month steps with end-of-month clamping, computed from the first seed.
        let mar31 = serial(2024, 3, 31);
        let got = series_preview(&[d(jan31), d(mar31)], 3, FillMode::Auto, false, SYS);
        let want = [
            serial(2024, 5, 31),
            serial(2024, 7, 31),
            serial(2024, 9, 30),
        ];
        assert_eq!(got, want.map(Value::Number).to_vec());
        // Years.
        let got = series_preview(
            &[d(serial(2020, 2, 29)), d(serial(2024, 2, 29))],
            1,
            FillMode::Auto,
            false,
            SYS,
        );
        assert_eq!(got, vec![Value::Number(serial(2028, 2, 29))]);
        // Different day of month: day step.
        let got = series_preview(
            &[d(serial(2024, 1, 1)), d(serial(2024, 2, 2))],
            1,
            FillMode::Auto,
            false,
            SYS,
        );
        assert_eq!(got, vec![Value::Number(serial(2024, 3, 5))]);
        // Times: +1 hour, or the seeds' step.
        let nine = FillSeed::new(Value::Number(9.0 / 24.0), NumKind::Time);
        let got = series_preview(std::slice::from_ref(&nine), 1, FillMode::Auto, false, SYS);
        assert_eq!(got, vec![Value::Number(9.0 / 24.0 + 1.0 / 24.0)]);
        // Date-times on different days of month: day step, time part kept.
        let a = FillSeed::new(Value::Number(jan31 + 0.5), NumKind::DateTime);
        let b = FillSeed::new(Value::Number(serial(2024, 2, 29) + 0.5), NumKind::DateTime);
        let got = series_preview(&[a, b], 1, FillMode::Auto, false, SYS);
        assert_eq!(got, vec![Value::Number(serial(2024, 3, 29) + 0.5)]);
    }

    #[test]
    fn text_series() {
        assert_eq!(fwd(&[t("Item 1")], 2), ["Item 2", "Item 3"]);
        assert_eq!(fwd(&[t("Product-007")], 1), ["Product-008"]);
        assert_eq!(fwd(&[t("a1"), t("a3")], 2), ["a5", "a7"]);
        assert_eq!(fwd(&[t("Qtr3")], 3), ["Qtr4", "Qtr1", "Qtr2"]);
        assert_eq!(fwd(&[t("Q4")], 1), ["Q1"]);
        assert_eq!(
            fwd(&[t("1st Period")], 3),
            ["2nd Period", "3rd Period", "4th Period"]
        );
        assert_eq!(fwd(&[t("10TH")], 2), ["11TH", "12TH"]);
        assert_eq!(fwd(&[t("001")], 1), ["002"]);
        assert_eq!(fwd(&[t("a1b")], 1), ["a1b"]);
        assert_eq!(
            texts(&series_preview(
                &[t("Item 1")],
                2,
                FillMode::Auto,
                true,
                SYS
            )),
            ["Item 0", "Item 1"]
        );
        assert_eq!(
            fwd(&[t("text1"), t("textA")], 4),
            ["text2", "textA", "text3", "textA"]
        );
    }

    #[test]
    fn lists() {
        assert_eq!(fwd(&[t("Mon")], 3), ["Tue", "Wed", "Thu"]);
        assert_eq!(fwd(&[t("sat")], 2), ["sun", "mon"]);
        assert_eq!(fwd(&[t("DECEMBER")], 1), ["JANUARY"]);
        assert_eq!(fwd(&[t("Jan"), t("Apr")], 3), ["Jul", "Oct", "Jan"]);
        assert_eq!(fwd(&[t("May"), t("June")], 1), ["July"]);
        assert_eq!(
            texts(&series_preview(&[t("Mon")], 2, FillMode::Auto, true, SYS)),
            ["Sun", "Sat"]
        );
        assert_eq!(
            texts(&series_preview(&[t("Mon")], 1, FillMode::Copy, false, SYS)),
            ["Mon"]
        );
    }

    #[test]
    fn mixed_and_copies() {
        let seeds = [
            FillSeed::new(Value::Bool(true), NumKind::Plain),
            FillSeed::new(Value::Error(ErrorKind::NA), NumKind::Plain),
            t("x"),
            FillSeed::new(Value::Empty, NumKind::Plain),
        ];
        assert_eq!(
            series_preview(&seeds, 4, FillMode::Auto, false, SYS),
            seeds.iter().map(|s| s.value.clone()).collect::<Vec<_>>()
        );
        assert_eq!(
            fwd(&[n(1.0), n(2.0), t("a"), t("b")], 6),
            ["3", "4", "a", "b", "5", "6"]
        );
        let f = FillSeed {
            value: Value::Number(4.0),
            num: NumKind::Plain,
            formula: true,
        };
        let plan = Plan::new(&[f.clone(), f], FillMode::Auto, SYS);
        assert!(plan.all_copy());
        assert_eq!(plan.at(3), Gen::Copy(1));
        assert!(series_preview(&[], 2, FillMode::Auto, false, SYS)
            .iter()
            .all(|v| *v == Value::Empty));
    }

    /// Naive least-squares oracle: solve the 2x2 normal equations directly.
    fn oracle_ls(ys: &[f64], x: f64) -> f64 {
        let n = ys.len() as f64;
        let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
        for (i, y) in ys.iter().enumerate() {
            let xi = i as f64;
            sx += xi;
            sy += y;
            sxx += xi * xi;
            sxy += xi * y;
        }
        let b = (n * sxy - sx * sy) / (n * sxx - sx * sx);
        let a = (sy - b * sx) / n;
        a + b * x
    }

    fn close(a: f64, b: f64, scale: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(scale).max(1.0)
    }

    proptest! {
        #[test]
        fn arithmetic_series(start in -1000i64..1000, step in -50i64..50, len in 2usize..6,
                             k in 1usize..20, up in any::<bool>()) {
            let seeds: Vec<FillSeed> =
                (0..len).map(|i| n((start + step * i as i64) as f64)).collect();
            let got = series_preview(&seeds, k, FillMode::Auto, up, SYS);
            for (t, v) in got.iter().enumerate() {
                let x = if up { -1 - t as i64 } else { (len + t) as i64 };
                prop_assert_eq!(v, &Value::Number((start + step * x) as f64));
            }
        }

        #[test]
        fn linear_trend_matches_least_squares(ys in prop::collection::vec(-1e6f64..1e6, 2..8),
                                              k in 1usize..10, up in any::<bool>()) {
            let seeds: Vec<FillSeed> = ys.iter().map(|&y| n(y)).collect();
            let got = series_preview(&seeds, k, FillMode::Auto, up, SYS);
            for (t, v) in got.iter().enumerate() {
                let x = if up { -1.0 - t as f64 } else { (ys.len() + t) as f64 };
                let Value::Number(g) = v else { panic!("{v:?}") };
                let scale = ys.iter().fold(0.0f64, |m, y| m.max(y.abs()));
                let want = oracle_ls(&ys, x);
                prop_assert!(close(*g, want, scale), "{} vs {}", g, want);
            }
        }

        #[test]
        fn month_steps_match_calendar(y in 1901i32..2100, m in 1u8..=12, day in 1u8..=31,
                                      step in -24i64..24, k in 1usize..30, up in any::<bool>()) {
            prop_assume!(step != 0);
            let day = day.min(vg_datetime::days_in_month(y, m));
            let s0 = serial(y, m, day);
            let idx1 = i64::from(y) * 12 + i64::from(m) - 1 + step;
            let (y1, m1) = (idx1.div_euclid(12) as i32, (idx1.rem_euclid(12) + 1) as u8);
            prop_assume!((1900..=9999).contains(&y1));
            // Second seed must keep the day of month (else it is a day series).
            prop_assume!(day <= vg_datetime::days_in_month(y1, m1));
            let s1 = serial(y1, m1, day);
            let got = series_preview(&[d(s0), d(s1)], k, FillMode::Auto, up, SYS);
            for (t, v) in got.iter().enumerate() {
                let x = if up { -1 - t as i64 } else { 2 + t as i64 };
                let idx = i64::from(y) * 12 + i64::from(m) - 1 + step * x;
                let (yy, mm) = (idx.div_euclid(12) as i32, (idx.rem_euclid(12) + 1) as u8);
                let want = if (1900..=9999).contains(&yy) {
                    let dd = day.min(vg_datetime::days_in_month(yy, mm));
                    Value::Number(serial(yy, mm, dd))
                } else {
                    Value::Error(ErrorKind::Num)
                };
                prop_assert_eq!(v, &want);
            }
        }

        #[test]
        fn text_number_series(prefix in "[A-Za-z ]{0,6}", start in 0i64..500, step in 1i64..9,
                              k in 1usize..10) {
            prop_assume!(!prefix.trim().eq_ignore_ascii_case("q")
                && !prefix.trim().eq_ignore_ascii_case("qtr")
                && !prefix.trim().eq_ignore_ascii_case("quarter")
                && list_mask(&format!("{prefix}{start}")) == 0);
            let seeds = [t(&format!("{prefix}{start}")), t(&format!("{prefix}{}", start + step))];
            let got = fwd(&seeds, k);
            for (i, g) in got.iter().enumerate() {
                prop_assert_eq!(g, &format!("{prefix}{}", start + step * (2 + i as i64)));
            }
        }
    }
}
