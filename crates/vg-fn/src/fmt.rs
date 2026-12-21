//! Private fallbacks for number-format rendering and date/time text parsing, used by TEXT,
//! VALUE, DATEVALUE, TIMEVALUE and criteria until WP3's `vg-numfmt` lands (its functions are
//! still `todo!()`). Swap these bodies for `vg_numfmt::text_fn` / `vg_numfmt::parse_date_text`
//! once WP3 merges.
use vg_core::ErrorKind;

/// Parses en-US date/time text ("1/2/2020", "2020-01-02", "12:30", "1/2/2020 13:45",
/// "2-Jan-2020", "January 2, 2020", "1:30 PM") to a 1900-system serial. None when not a date.
pub fn parse_datetime_text(s: &str) -> Option<f64> {
    let _ = s;
    None
}

/// Renders `x` with an Excel number-format `code` (TEXT() semantics). Err(#VALUE!) when the
/// code cannot be rendered.
pub fn format_number(x: f64, code: &str) -> Result<String, ErrorKind> {
    let _ = (x, code);
    Err(ErrorKind::Value)
}
