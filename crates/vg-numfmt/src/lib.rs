//! Excel number-format engine (ECMA-376 18.8.31) + data-entry parsing. Owned by WP3.
//! Also the home of TEXT()'s formatting. en-US only in v1.
#![allow(unused_variables)]
use std::fmt;
use vg_core::{DateSystem, ErrorKind, Locale, Value};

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
    code: String,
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

impl Format {
    pub fn parse(code: &str) -> Result<Format, FmtError> {
        todo!()
    }
    /// Built-in ids 0..=49 (en-US): 0 "General", 1 "0", 2 "0.00", 3 "#,##0", 4 "#,##0.00",
    /// 9 "0%", 10 "0.00%", 11 "0.00E+00", 12 "# ?/?", 13 "# ??/??", 14 "m/d/yyyy", ...
    pub fn builtin(id: u32) -> Option<&'static str> {
        todo!()
    }
    pub fn code(&self) -> &str {
        &self.code
    }
    /// True when the code contains date/time tokens (decides date detection for XLSX styles).
    pub fn is_date_time(&self) -> bool {
        todo!()
    }
}

pub fn format_number(
    f: &Format,
    x: f64,
    sys: DateSystem,
    loc: &Locale,
    col_width_chars: Option<u32>,
) -> Formatted {
    todo!()
}
/// The '@' / 4th section.
pub fn format_text(f: &Format, s: &str, loc: &Locale) -> Formatted {
    todo!()
}
pub fn format_value(f: &Format, v: &Value, sys: DateSystem, loc: &Locale) -> Formatted {
    todo!()
}
/// Excel "General": 15 significant digits, switches to scientific per the 11-character rule.
pub fn format_general(x: f64, max_chars: usize) -> String {
    todo!()
}
/// TEXT(value, code) semantics, errors become Value::Error(#VALUE!).
pub fn text_fn(v: &Value, code: &str, sys: DateSystem, loc: &Locale) -> Value {
    todo!()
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
pub fn parse_entry(input: &str, loc: &Locale, sys: DateSystem) -> Entry {
    todo!()
}
/// DATEVALUE/TIMEVALUE helper: en-US date/time text to serial.
pub fn parse_date_text(s: &str, sys: DateSystem) -> Option<f64> {
    todo!()
}
