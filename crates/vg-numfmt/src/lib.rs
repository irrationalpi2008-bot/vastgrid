//! Excel number-format engine (ECMA-376 18.8.31) + data-entry parsing. Owned by WP3.
//! Also the home of TEXT()'s formatting. en-US only in v1.
//!
//! [`Format`] is an immutable compiled code behind an `Arc`, so clones are cheap and one
//! instance can be shared by every cell using a style. Formatting allocates nothing but the
//! output `String`; [`format_number_into`] reuses a caller-provided buffer instead.
#![forbid(unsafe_code)]
use std::fmt;
use std::sync::Arc;
use vg_core::{DateSystem, ErrorKind, Locale, Value};

mod dec;
mod entry;
mod parse;
mod render;

pub use entry::parse_entry_at;
use parse::{Kind, Section};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmtError(pub String);
impl fmt::Display for FmtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid number format: {}", self.0)
    }
}
impl std::error::Error for FmtError {}

/// A parsed, immutable format code (sections pos;neg;zero;text, conditions, colors, ...).
#[derive(Debug, Clone)]
pub struct Format {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    code: String,
    sections: Vec<Section>,
    /// Indices of the sections that format numbers (at most 3).
    numeric: Vec<usize>,
    /// Index of the section that formats text, if any.
    text: Option<usize>,
    conditional: bool,
    is_date: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Formatted {
    pub text: String,
    /// [Red], [Blue], [Color n] resolved to RGB.
    pub color: Option<[u8; 3]>,
    /// Number did not fit `col_width_chars`; UI should show "####".
    pub overflow_hashes: bool,
    /// Numbers right-align by default, text left; formats may force otherwise.
    pub right_align: bool,
}

/// Built-in number formats 0..=49 for en-US (None for ids Excel leaves locale-defined).
const BUILTIN: [Option<&str>; 50] = [
    Some("General"),
    Some("0"),
    Some("0.00"),
    Some("#,##0"),
    Some("#,##0.00"),
    Some("$#,##0_);($#,##0)"),
    Some("$#,##0_);[Red]($#,##0)"),
    Some("$#,##0.00_);($#,##0.00)"),
    Some("$#,##0.00_);[Red]($#,##0.00)"),
    Some("0%"),
    Some("0.00%"),
    Some("0.00E+00"),
    Some("# ?/?"),
    Some("# ??/??"),
    Some("m/d/yyyy"),
    Some("d-mmm-yy"),
    Some("d-mmm"),
    Some("mmm-yy"),
    Some("h:mm AM/PM"),
    Some("h:mm:ss AM/PM"),
    Some("h:mm"),
    Some("h:mm:ss"),
    Some("m/d/yyyy h:mm"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("#,##0 ;(#,##0)"),
    Some("#,##0 ;[Red](#,##0)"),
    Some("#,##0.00;(#,##0.00)"),
    Some("#,##0.00;[Red](#,##0.00)"),
    Some(r#"_(* #,##0_);_(* \(#,##0\);_(* "-"_);_(@_)"#),
    Some(r#"_("$"* #,##0_);_("$"* \(#,##0\);_("$"* "-"_);_(@_)"#),
    Some(r#"_(* #,##0.00_);_(* \(#,##0.00\);_(* "-"??_);_(@_)"#),
    Some(r#"_("$"* #,##0.00_);_("$"* \(#,##0.00\);_("$"* "-"??_);_(@_)"#),
    Some("mm:ss"),
    Some("[h]:mm:ss"),
    Some("mm:ss.0"),
    Some("##0.0E+0"),
    Some("@"),
];

impl Format {
    pub fn parse(code: &str) -> Result<Format, FmtError> {
        let parts = parse::split_sections(code)?;
        let mut sections = Vec::with_capacity(parts.len());
        for p in &parts {
            sections.push(parse::compile(parse::lex(p)?)?);
        }
        let (numeric, text) = if sections.len() == 4 {
            (vec![0, 1, 2], Some(3))
        } else if let Some(t) = sections.iter().rposition(|s| s.kind == Kind::Text) {
            ((0..sections.len()).filter(|&i| i != t).collect(), Some(t))
        } else {
            ((0..sections.len()).collect(), None)
        };
        let conditional = numeric.iter().take(2).any(|&i| sections[i].cond.is_some());
        let is_date = sections.iter().any(|s| s.kind == Kind::Date);
        Ok(Format {
            inner: Arc::new(Inner {
                code: code.to_string(),
                sections,
                numeric,
                text,
                conditional,
                is_date,
            }),
        })
    }
    /// Built-in ids 0..=49 (en-US): 0 "General", 1 "0", 2 "0.00", 3 "#,##0", 4 "#,##0.00",
    /// 9 "0%", 10 "0.00%", 11 "0.00E+00", 12 "# ?/?", 13 "# ??/??", 14 "m/d/yyyy", ...
    ///
    /// Ids 23..=36 are locale-specific in ECMA-376 and have no en-US code (None), as has
    /// every id above 49.
    pub fn builtin(id: u32) -> Option<&'static str> {
        BUILTIN.get(id as usize).copied().flatten()
    }
    pub fn code(&self) -> &str {
        &self.inner.code
    }
    /// True when the code contains date/time tokens (decides date detection for XLSX styles).
    pub fn is_date_time(&self) -> bool {
        self.inner.is_date
    }
    /// The `General` format.
    pub fn general() -> Format {
        static G: std::sync::OnceLock<Format> = std::sync::OnceLock::new();
        G.get_or_init(|| Format::parse("General").unwrap_or_else(|_| unreachable!()))
            .clone()
    }
}

/// Which section formats `x`, and how its sign is shown.
struct Pick {
    idx: Option<usize>,
    minus: bool,
}

impl Inner {
    fn pick(&self, x: f64) -> Pick {
        let num = &self.numeric;
        if num.is_empty() {
            return Pick {
                idx: None,
                minus: x < 0.0,
            };
        }
        if self.conditional {
            let c0 = self.sections[num[0]].cond;
            let c1 = num.get(1).and_then(|&i| self.sections[i].cond);
            let idx = if c0.is_some_and(|c| c.test(x)) {
                Some(num[0])
            } else if c1.is_some_and(|c| c.test(x)) {
                Some(num[1])
            } else if c0.is_none() {
                Some(num[0])
            } else if c1.is_some() {
                num.get(2).copied()
            } else {
                num.get(1).copied()
            };
            let neg_section = idx
                .and_then(|i| self.sections[i].cond)
                .is_some_and(|c| c.is_negative_test());
            return Pick {
                idx: Some(idx.unwrap_or(usize::MAX)),
                minus: x < 0.0 && !neg_section,
            };
        }
        match num.len() {
            1 => Pick {
                idx: Some(num[0]),
                minus: x < 0.0,
            },
            2 if x < 0.0 => Pick {
                idx: Some(num[1]),
                minus: false,
            },
            2 => Pick {
                idx: Some(num[0]),
                minus: false,
            },
            _ => Pick {
                idx: Some(if x > 0.0 {
                    num[0]
                } else if x < 0.0 {
                    num[1]
                } else {
                    num[2]
                }),
                minus: false,
            },
        }
    }
}

const GENERAL_CHARS: usize = 11;

fn hashes(out: &mut Formatted, width: Option<u32>) {
    out.text.clear();
    let n = width.map_or(8, |w| w as usize);
    out.text.extend(std::iter::repeat_n('#', n));
    out.overflow_hashes = true;
}

/// Renders the number with the chosen section. None when it cannot be shown (####);
/// otherwise the number of characters written by General slots (sign excluded).
fn render_into(
    inner: &Inner,
    x: f64,
    sys: DateSystem,
    loc: &Locale,
    gen_chars: usize,
    out: &mut Formatted,
) -> Option<usize> {
    let p = inner.pick(x);
    let xa = x.abs();
    let sec = match p.idx {
        None => {
            let before = out.text.len();
            render::write_general(&mut out.text, x, gen_chars);
            return Some(out.text.len() - before - usize::from(x < 0.0));
        }
        Some(i) => inner.sections.get(i)?,
    };
    out.color = sec.color;
    if sec.kind == Kind::Date {
        if x < 0.0 {
            return None;
        }
        return render::render_date(sec, x, sys, loc, &mut out.text).then_some(0);
    }
    if p.minus {
        out.text.push('-');
    }
    let g = match sec.kind {
        Kind::Number => {
            render::render_number(sec, xa, &mut out.text);
            0
        }
        Kind::Fraction => {
            render::render_fraction(sec, xa, &mut out.text);
            0
        }
        Kind::General | Kind::Text => render::render_general(sec, xa, gen_chars, &mut out.text),
        Kind::Literal => {
            render::render_literal(sec, &mut out.text);
            0
        }
        Kind::Date => 0,
    };
    Some(g)
}

/// Like [`format_number`] but writes into `out`, reusing its `text` buffer (no allocation once
/// the buffer is large enough). Meant for the grid, which formats ~1,500 cells per frame.
pub fn format_number_into(
    f: &Format,
    x: f64,
    sys: DateSystem,
    loc: &Locale,
    col_width_chars: Option<u32>,
    out: &mut Formatted,
) {
    out.text.clear();
    out.color = None;
    out.overflow_hashes = false;
    out.right_align = true;
    if !x.is_finite() {
        out.text.push_str(ErrorKind::Num.as_str());
        return;
    }
    let x = if x == 0.0 { 0.0 } else { x };
    let inner = &*f.inner;
    let Some(general_len) = render_into(inner, x, sys, loc, GENERAL_CHARS, out) else {
        hashes(out, col_width_chars);
        return;
    };
    let Some(w) = col_width_chars else {
        return;
    };
    let w = w as usize;
    let len = out.text.chars().count();
    if len <= w {
        return;
    }
    if general_len > 0 {
        // General shrinks its digits to the column before giving up: the budget follows from
        // the other characters once, without re-rendering per step.
        let slots = match inner.pick(x).idx {
            None => 1,
            Some(i) => inner
                .sections
                .get(i)
                .map_or(1, render::general_slots)
                .max(1),
        };
        let other = len - general_len;
        let budget = (w.saturating_sub(other) / slots).min(GENERAL_CHARS);
        if budget > 0 {
            out.text.clear();
            render_into(inner, x, sys, loc, budget, out);
            if out.text.chars().count() <= w {
                return;
            }
        }
    }
    hashes(out, Some(w as u32));
}

pub fn format_number(
    f: &Format,
    x: f64,
    sys: DateSystem,
    loc: &Locale,
    col_width_chars: Option<u32>,
) -> Formatted {
    let mut out = Formatted::default();
    format_number_into(f, x, sys, loc, col_width_chars, &mut out);
    out
}

/// The '@' / 4th section.
pub fn format_text(f: &Format, s: &str, loc: &Locale) -> Formatted {
    let _ = loc;
    let inner = &*f.inner;
    let mut out = Formatted::default();
    match inner.text.and_then(|i| inner.sections.get(i)) {
        Some(sec) => {
            out.color = sec.color;
            match sec.kind {
                Kind::Text => render::render_text(sec, s, &mut out.text),
                Kind::Literal => render::render_literal(sec, &mut out.text),
                // A 4th section without '@' that formats numbers shows the text unchanged.
                _ => out.text.push_str(s),
            }
        }
        None => out.text.push_str(s),
    }
    out
}

pub fn format_value(f: &Format, v: &Value, sys: DateSystem, loc: &Locale) -> Formatted {
    match v {
        Value::Number(x) => format_number(f, *x, sys, loc, None),
        Value::Text(s) => format_text(f, s, loc),
        Value::Empty => Formatted::default(),
        Value::Bool(b) => Formatted {
            text: if *b { "TRUE" } else { "FALSE" }.to_string(),
            ..Formatted::default()
        },
        Value::Error(e) => Formatted {
            text: e.as_str().to_string(),
            ..Formatted::default()
        },
        Value::Array(_) => Formatted {
            text: ErrorKind::Value.as_str().to_string(),
            ..Formatted::default()
        },
    }
}

/// Excel's number-to-text conversion, as used by `&`, text functions and other places that
/// coerce a number to text (not the General *display*, which [`format_general`] implements).
///
/// Up to 15 significant digits, rounded half away from zero, trailing zeros trimmed, and the
/// locale's decimal separator. Scientific `d.dddE+XX` (at least two exponent digits) is used
/// from 1E+15 upwards and below 1E-5. Those two thresholds are unverified: `=1/3&""` gives
/// `0.333333333333333` and `=1234567890123456&""` gives `1.23456789012346E+15` in Excel, but
/// the small-magnitude switch has not been confirmed. Zero, NaN and infinities give `0`.
pub fn number_to_text(x: f64, loc: &Locale) -> String {
    let mut out = String::new();
    number_to_text_into(x, loc, &mut out);
    out
}

/// [`number_to_text`] writing into `out` (cleared first), so callers can reuse a buffer.
pub fn number_to_text_into(x: f64, loc: &Locale, out: &mut String) {
    out.clear();
    let d = dec::Dec::from_f64(x);
    if d.is_zero() || !x.is_finite() {
        out.push('0');
        return;
    }
    if x < 0.0 {
        out.push('-');
    }
    let digits = &d.d[..d.n];
    let push = |out: &mut String, ds: &[u8]| out.extend(ds.iter().map(|&v| char::from(b'0' + v)));
    // Decimal exponent of the leading digit.
    let e = d.exp - 1;
    if !(-5..15).contains(&e) {
        push(out, &digits[..1]);
        if digits.len() > 1 {
            out.push(loc.decimal);
            push(out, &digits[1..]);
        }
        out.push('E');
        out.push(if e < 0 { '-' } else { '+' });
        let a = e.unsigned_abs();
        if a >= 100 {
            out.push(char::from(b'0' + (a / 100) as u8));
        }
        out.push(char::from(b'0' + (a / 10 % 10) as u8));
        out.push(char::from(b'0' + (a % 10) as u8));
    } else if e >= 0 {
        let int_len = d.exp as usize;
        if digits.len() <= int_len {
            push(out, digits);
            out.extend(std::iter::repeat_n('0', int_len - digits.len()));
        } else {
            push(out, &digits[..int_len]);
            out.push(loc.decimal);
            push(out, &digits[int_len..]);
        }
    } else {
        out.push('0');
        out.push(loc.decimal);
        out.extend(std::iter::repeat_n('0', (-d.exp) as usize));
        push(out, digits);
    }
}

/// Excel "General": 15 significant digits, switches to scientific per the 11-character rule.
///
/// `max_chars` excludes the minus sign; Excel's cells use 11 (narrower columns pass less).
/// Fixed notation is used for magnitudes from 1E-4 up to what fits; otherwise d.ddddE+XX with
/// as many mantissa digits as fit, trailing zeros trimmed.
pub fn format_general(x: f64, max_chars: usize) -> String {
    let mut s = String::new();
    render::write_general(&mut s, if x == 0.0 { 0.0 } else { x }, max_chars);
    s
}

/// TEXT(value, code) semantics, errors become Value::Error(#VALUE!).
///
/// Numeric or date text is converted to a number first (TEXT("1/2/2020","yyyy") = "2020"),
/// blanks are 0, booleans stay "TRUE"/"FALSE", error inputs propagate, and a value that cannot
/// be shown (e.g. a negative date) gives #VALUE!.
pub fn text_fn(v: &Value, code: &str, sys: DateSystem, loc: &Locale) -> Value {
    let Ok(f) = Format::parse(code) else {
        return Value::Error(ErrorKind::Value);
    };
    let num = match v {
        Value::Error(e) => return Value::Error(*e),
        Value::Array(_) => return Value::Error(ErrorKind::Value),
        Value::Bool(b) => return Value::Text(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Empty => Some(0.0),
        Value::Number(x) => Some(*x),
        Value::Text(s) => vg_core::coerce::parse_number_text(s, loc)
            .or_else(|| parse_date_text(s, sys))
            .or_else(|| entry::parse_fraction_text(s.trim(), loc)),
    };
    match num {
        Some(x) => {
            let r = format_number(&f, x, sys, loc, None);
            if r.overflow_hashes {
                Value::Error(ErrorKind::Value)
            } else {
                Value::Text(r.text.into())
            }
        }
        None => match v {
            Value::Text(s) => Value::Text(format_text(&f, s, loc).text.into()),
            _ => Value::Error(ErrorKind::Value),
        },
    }
}

/// Result of interpreting typed cell input the way Excel does.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// Number plus the number format Excel would auto-apply ("0%", "m/d/yyyy", "h:mm", "$#,##0.00", "# ?/?").
    Number(f64, Option<String>),
    Bool(bool),
    Error(ErrorKind),
    Text(String),
    /// Leading '=' stripped.
    Formula(String),
}

/// "=..." formula, leading ' forces text, "50%", "1/2/2020", "12:30", "1 1/2", "$5", "(5)" -> -5,
/// "1E3", "TRUE"; numerals longer than 15 significant digits are truncated like Excel.
///
/// Dates without a year ("1/2", "Jan 2") use the current year from the system clock; see
/// [`parse_entry_at`] to supply it.
pub fn parse_entry(input: &str, loc: &Locale, sys: DateSystem) -> Entry {
    parse_entry_at(input, loc, sys, entry::current_year())
}

/// DATEVALUE/TIMEVALUE helper: en-US date/time text to serial.
///
/// Accepts the date forms of [`parse_entry`] ("1/2/2020", "2020-01-02", "2-Jan-2020",
/// "Jan 2, 2020", "1/2" in the current year), time forms ("12:30", "1:30:45 PM") and a date
/// followed by a time. Returns the serial in `sys`, or None.
pub fn parse_date_text(s: &str, sys: DateSystem) -> Option<f64> {
    entry::parse_datetime(s.trim(), Locale::en_us(), entry::current_year())
        .and_then(|(v, f)| to_sys_unless_time(v, f, sys))
}

/// Shifts a parsed 1900 serial into `sys`; pure times (formats without a date part) are
/// day fractions and stay as they are.
fn to_sys_unless_time(serial_1900: f64, fmt: &str, sys: DateSystem) -> Option<f64> {
    if fmt.starts_with(['h', '[']) || fmt.starts_with("mm:ss") {
        return Some(serial_1900);
    }
    let v = vg_datetime::from_1900(serial_1900, sys);
    (v >= 0.0).then_some(v)
}

#[cfg(test)]
mod tests;
