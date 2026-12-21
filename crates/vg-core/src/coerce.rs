//! Excel coercion and comparison rules shared by vg-formula, vg-fn, vg-query and vg-doc.
//! The bodies here are a correct-but-basic baseline; WP3 (numfmt) owns this file and refines it
//! (grouping validation, "(5)" negatives, currency, percent, golden-corpus edge cases).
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

/// " 1,234.5 ", "$1,000", "10%", "1e3" -> number. Dates/times are handled by vg-numfmt.
pub fn parse_number_text(s: &str, loc: &Locale) -> Option<f64> {
    let mut t = s.trim();
    if t.is_empty() {
        return None;
    }
    let mut scale = 1.0;
    if let Some(r) = t.strip_suffix('%') {
        t = r.trim_end();
        scale = 0.01;
    }
    let t = t.strip_prefix(loc.currency).unwrap_or(t);
    let cleaned: String = t.chars().filter(|c| *c != loc.thousands).collect();
    let lower = cleaned.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") {
        return None;
    }
    let n: f64 = cleaned.parse().ok()?;
    n.is_finite().then_some(n * scale)
}

/// Equality at ~15 significant digits (so 0.1+0.2 == 0.3).
pub fn num_eq15(a: f64, b: f64) -> bool {
    if a == b {
        return true;
    }
    if !(a.is_finite() && b.is_finite()) {
        return false;
    }
    (a - b).abs() <= a.abs().max(b.abs()) * 1e-15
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

/// Total order used by sort and lookups: Number < Text < Bool < Error, text case-insensitive,
/// Empty last. (Formula comparison operators special-case Empty themselves.)
pub fn cmp_values(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if num_eq15(*x, *y) {
                Ordering::Equal
            } else {
                x.total_cmp(y)
            }
        }
        (Value::Text(x), Value::Text(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Error(x), Value::Error(y)) => x.error_type_code().cmp(&y.error_type_code()),
        _ => rank(a).cmp(&rank(b)),
    }
}
