//! Date-format detection and ISO 8601 (`t="d"`) conversion.
//!
//! vg-numfmt's `Format::is_date_time` is still `todo!()` until WP3 merges, so the reader uses a
//! conservative local token detector.
// TODO(wp3): once vg-numfmt lands, make `is_date_format` call
// `vg_numfmt::Format::parse(code).map(|f| f.is_date_time())` and keep this detector only as a
// fallback for codes the parser rejects.
use vg_core::DateSystem;

/// Built-in number format ids whose (locale-independent) meaning is a date or time.
pub(crate) fn builtin_is_date(id: u32) -> bool {
    matches!(id, 14..=22 | 27..=36 | 45..=47 | 50..=58)
}

/// True when the format code formats numbers as a date and/or time.
///
/// Quoted literals, `\x` escapes, `_x` / `*x` padding and `[...]` sections (colours, conditions,
/// locale tags) are ignored, except elapsed-time sections `[h]`, `[mm]`, `[ss]`. Any remaining
/// `y d h s m` token (case-insensitive, `AM/PM` included) marks a date/time format. `General`
/// and the scientific exponent `E` are not date tokens.
pub(crate) fn is_date_format(code: &str) -> bool {
    let b = code.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += 1;
                }
                i += 1;
            }
            b'\\' | b'_' | b'*' => i += 2,
            b'[' => {
                let end = b[i..].iter().position(|&x| x == b']').map(|p| i + p);
                let inner = match end {
                    Some(e) => &b[i + 1..e],
                    None => &b[i + 1..],
                };
                if !inner.is_empty()
                    && inner
                        .iter()
                        .all(|x| matches!(x.to_ascii_lowercase(), b'h' | b'm' | b's'))
                {
                    return true;
                }
                i = end.map_or(b.len(), |e| e + 1);
            }
            _ => {
                let lc = c.to_ascii_lowercase();
                if lc == b'g' && b[i..].len() >= 7 && b[i..i + 7].eq_ignore_ascii_case(b"general") {
                    i += 7;
                    continue;
                }
                if matches!(lc, b'y' | b'd' | b'h' | b's' | b'm') {
                    return true;
                }
                // A/P and AM/PM alone (without other tokens) are still time markers.
                if lc == b'a'
                    && (b[i..].len() >= 5 && b[i..i + 5].eq_ignore_ascii_case(b"am/pm")
                        || b[i..].len() >= 3 && b[i..i + 3].eq_ignore_ascii_case(b"a/p"))
                {
                    return true;
                }
                i += 1;
            }
        }
    }
    false
}

/// Date-ness of a style's number format: custom codes are parsed, built-ins use the id table.
pub(crate) fn numfmt_is_date(id: u32, custom: Option<&str>) -> bool {
    match custom {
        Some(code) => is_date_format(code),
        None => builtin_is_date(id),
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) from days since 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Converts an ISO 8601 date/time (`2020-01-15`, `2020-01-15T10:30:00.5`, `T10:30:00`,
/// `10:30`) to an Excel serial in `sys`. Time zone suffixes (`Z`, `+01:00`) are ignored, as Excel
/// stores local wall-clock values. Returns None for unparsable text.
pub(crate) fn iso8601_to_serial(s: &str, sys: DateSystem) -> Option<f64> {
    let s = s.trim();
    let (date, time) = match s.find('T') {
        Some(p) => (&s[..p], Some(&s[p + 1..])),
        None if s.contains(':') => ("", Some(s)),
        None => (s, None),
    };
    let mut serial = 0.0;
    if !date.is_empty() {
        let mut it = date.split('-');
        let y = num(it.next()?)?;
        let m = num(it.next()?)?;
        let d = num(it.next()?)?;
        if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let days = days_from_civil(y, m, d);
        serial = match sys {
            DateSystem::Y1904 => (days - days_from_civil(1904, 1, 1)) as f64,
            DateSystem::Y1900 => {
                let n = days - days_from_civil(1899, 12, 30);
                // Before 1900-03-01 Excel's serials are one lower (fake 1900-02-29 = 60).
                if n < 61 {
                    (n - 1) as f64
                } else {
                    n as f64
                }
            }
        };
        if serial < 0.0 {
            return None;
        }
    }
    if let Some(t) = time {
        let t = t
            .trim_end_matches('Z')
            .split(['+', '-'])
            .next()
            .unwrap_or_default();
        let mut it = t.split(':');
        let h = num(it.next()?)?;
        let mi = num(it.next().unwrap_or("0"))?;
        let sec: f64 = it.next().unwrap_or("0").parse().ok()?;
        if h > 24 || mi > 59 || !(0.0..61.0).contains(&sec) {
            return None;
        }
        serial += (h as f64 * 3600.0 + mi as f64 * 60.0 + sec) / 86_400.0;
    }
    Some(serial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_codes() {
        for c in [
            "yyyy-mm-dd",
            "d/m/yy",
            "[h]:mm:ss",
            "[mm]",
            "h:mm AM/PM",
            "mmm",
            "[$-409]dddd, mmmm d, yyyy",
            "[Red]yyyy",
            "AM/PM",
        ] {
            assert!(is_date_format(c), "{c}");
        }
        for c in [
            "General",
            "0.00",
            "#,##0",
            "0.00E+00",
            "\"days\" 0",
            "0\\d",
            "[Red]0.00;[Blue]-0.00",
            "@",
            "[>100]0;0",
            "0_m",
            "#,##0 *m",
            "[$€-407] #,##0.00",
        ] {
            assert!(!is_date_format(c), "{c}");
        }
    }

    #[test]
    fn builtin_ids() {
        assert!(builtin_is_date(14) && builtin_is_date(22) && builtin_is_date(47));
        assert!(!builtin_is_date(0) && !builtin_is_date(49) && !builtin_is_date(164));
        assert!(numfmt_is_date(164, Some("dd.mm.yyyy")));
        // A custom code overriding a built-in id is parsed, not trusted by id.
        assert!(!numfmt_is_date(14, Some("0.00")));
    }

    #[test]
    fn iso_dates() {
        let s = |x| iso8601_to_serial(x, DateSystem::Y1900);
        assert_eq!(s("1900-01-01"), Some(1.0));
        assert_eq!(s("1900-02-28"), Some(59.0));
        assert_eq!(s("1900-03-01"), Some(61.0));
        assert_eq!(s("2020-01-15"), Some(43845.0));
        assert_eq!(s("2020-01-15T12:00:00"), Some(43845.5));
        assert_eq!(s("2020-01-15T06:00:00Z"), Some(43845.25));
        assert_eq!(s("T18:00:00"), Some(0.75));
        assert_eq!(s("12:00"), Some(0.5));
        assert_eq!(s("garbage"), None);
        assert_eq!(s("2020-13-01"), None);
        assert_eq!(
            iso8601_to_serial("1904-01-02", DateSystem::Y1904),
            Some(1.0)
        );
        assert_eq!(
            iso8601_to_serial("2020-01-15", DateSystem::Y1904),
            Some(43845.0 - 1462.0)
        );
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
    }
}
