//! Date-format detection and ISO 8601 (`t="d"`) conversion, on top of vg-numfmt and
//! vg-datetime.
use vg_core::DateSystem;
use vg_datetime::Civil;
use vg_numfmt::Format;

/// Built-in number format ids whose meaning is a date or time in some locale. Used only for ids
/// that have no en-US code in vg-numfmt (27..=36 and 50..=58 are locale-specific dates).
fn builtin_is_date(id: u32) -> bool {
    matches!(id, 14..=22 | 27..=36 | 45..=47 | 50..=58)
}

/// True when the format code formats numbers as a date and/or time (vg-numfmt's parser decides).
/// A code vg-numfmt rejects is treated as not a date, so the cell keeps its numeric value.
pub(crate) fn is_date_format(code: &str) -> bool {
    Format::parse(code).is_ok_and(|f| f.is_date_time())
}

/// Date-ness of a style's number format: custom codes are parsed, built-ins use vg-numfmt's
/// en-US built-in table and fall back to the locale-specific id ranges.
pub(crate) fn numfmt_is_date(id: u32, custom: Option<&str>) -> bool {
    match custom {
        Some(code) => is_date_format(code),
        None => match Format::builtin(id) {
            Some(code) => is_date_format(code),
            None => builtin_is_date(id),
        },
    }
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Converts an ISO 8601 date/time (`2020-01-15`, `2020-01-15T10:30:00.5`, `T10:30:00`,
/// `10:30`) to an Excel serial in `sys`. Time zone suffixes (`Z`, `+01:00`) are ignored, as Excel
/// stores local wall-clock values. Returns None for unparsable text and for dates outside
/// Excel's range (before the system's epoch or after 9999-12-31).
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
        let y = i32::try_from(num(it.next()?)?).ok()?;
        let m = u8::try_from(num(it.next()?)?).ok()?;
        let d = u8::try_from(num(it.next()?)?).ok()?;
        if it.next().is_some() || d == 0 {
            return None;
        }
        serial = vg_datetime::civil_to_serial(Civil { y, m, d }, sys)?;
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
        assert!(numfmt_is_date(14, None) && numfmt_is_date(46, None));
        assert!(numfmt_is_date(31, None) && numfmt_is_date(57, None));
        assert!(!numfmt_is_date(2, None) && !numfmt_is_date(49, None));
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
        assert_eq!(s("1899-12-31"), None);
        assert_eq!(s("2020-02-30"), None);
    }
}
