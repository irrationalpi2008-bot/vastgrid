//! Thin adapters between WP3's `vg-numfmt` text parsing and Excel worksheet-function semantics.
//!
//! `vg_numfmt::parse_date_text` places year-less dates ("1/2", "5-Jul") in the current year of
//! the system clock. Worksheet functions must use the workbook clock instead
//! ([`vg_core::EvalCtx::now_serial`]), and plain text-to-number coercion (which has no context)
//! rejects year-less text so results stay deterministic. All parsing goes through
//! [`vg_numfmt::parse_entry_at`], which takes the current year as an argument.
use crate::util::loc;
use vg_core::{coerce, CallCtx, DateSystem};
use vg_numfmt::{parse_entry_at, Entry, Format};

/// Typed-entry interpretation of `s` as a number in `sys`, with year-less dates in `year`.
/// With `dates_only`, only date/time interpretations are kept (not "5", "50%" or "1 1/2").
fn entry_number(s: &str, sys: DateSystem, year: i32, dates_only: bool) -> Option<f64> {
    match parse_entry_at(s, loc(), sys, year) {
        Entry::Number(v, Some(f))
            if !dates_only || Format::parse(&f).is_ok_and(|f| f.is_date_time()) =>
        {
            Some(v)
        }
        Entry::Number(v, None) if !dates_only => Some(v),
        _ => None,
    }
}

/// Like [`entry_number`] with `year` given, or (without one) only when the result does not
/// depend on the current year (two different years, one of them leap, give the same serial).
fn entry_number_opt(s: &str, sys: DateSystem, year: Option<i32>, dates_only: bool) -> Option<f64> {
    match year {
        Some(y) => entry_number(s, sys, y, dates_only),
        None => {
            let a = entry_number(s, sys, 2000, dates_only)?;
            (entry_number(s, sys, 2001, dates_only) == Some(a)).then_some(a)
        }
    }
}

/// Parses en-US date/time text ("1/2/2020", "2020-01-02", "12:30", "1/2/2020 13:45",
/// "2-Jan-2020", "January 2, 2020", "1:30 PM") to a 1900-system serial. None when the text is
/// not a date or time. Year-less forms ("2-Jan", "1/2") return None because there is no
/// workbook clock here; functions with a [`CallCtx`] use [`parse_datetime_in_ctx`].
pub fn parse_datetime_text(s: &str) -> Option<f64> {
    entry_number_opt(s, DateSystem::Y1900, None, true)
}

/// Calendar year of the workbook's current time, if it is a valid date.
fn ctx_year(c: &CallCtx<'_>) -> Option<i32> {
    vg_datetime::serial_to_civil(c.ctx.now_serial(), c.ctx.date_system()).map(|(d, _)| d.y)
}

/// DATEVALUE/TIMEVALUE parsing: like [`parse_datetime_text`] (1900-system serial), but
/// year-less dates are placed in the workbook clock's current year, as Excel does.
pub(crate) fn parse_datetime_in_ctx(c: &CallCtx<'_>, s: &str) -> Option<f64> {
    entry_number_opt(s, DateSystem::Y1900, ctx_year(c), true)
}

/// VALUE()/TEXT() text-to-number conversion: numeric text ("$1,000", "10%", "(5)"), date/time
/// text (a serial in the workbook's date system, year-less dates in the workbook clock's year)
/// and fraction text ("1 1/2"). None when the text is not a number.
pub(crate) fn text_to_number(c: &CallCtx<'_>, s: &str) -> Option<f64> {
    coerce::parse_number_text(s, loc())
        .or_else(|| entry_number_opt(s, c.ctx.date_system(), ctx_year(c), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ser(y: i32, m: u8, d: u8) -> f64 {
        vg_datetime::civil_to_day(vg_datetime::Civil { y, m, d }) as f64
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
        // Year-less forms need the workbook clock.
        assert_eq!(p("2-Jan"), None);
        assert_eq!(p("Jan 2"), None);
        assert_eq!(p("1/2"), None);
        assert_eq!(p("2/29"), None);
        assert_eq!(p("1/2 13:45"), None);
        // Rejections.
        for bad in [
            "",
            "5",
            "1.5",
            "-3",
            "1e5",
            "abc",
            "1 1/2",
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
            "=1/2/2020",
            "'1/2/2020",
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
        // "m:ss.0" entry: 12 minutes 30.5 seconds.
        assert!(close(p("12:30.5"), 750.5 / 86400.0));
        assert_eq!(parse_datetime_text("1/2/2020 25"), None);
    }

    #[test]
    fn year_and_date_system() {
        let in_year = |s: &str, y| entry_number(s, DateSystem::Y1900, y, true);
        assert_eq!(in_year("2-Jan", 2024), Some(ser(2024, 1, 2)));
        assert_eq!(in_year("1/2", 2024), Some(ser(2024, 1, 2)));
        assert_eq!(in_year("2/29", 2024), Some(ser(2024, 2, 29)));
        assert_eq!(in_year("5", 2024), None);
        assert_eq!(entry_number("5", DateSystem::Y1900, 2024, false), Some(5.0));
        assert_eq!(
            entry_number("1 1/2", DateSystem::Y1900, 2024, false),
            Some(1.5)
        );
        assert_eq!(
            entry_number("1/2/2020", DateSystem::Y1904, 2024, true),
            Some(ser(2020, 1, 2) - 1462.0)
        );
        assert_eq!(
            entry_number("1/2/1903", DateSystem::Y1904, 2024, true),
            None
        );
        // Times are day fractions in both systems.
        assert_eq!(
            entry_number("6:00", DateSystem::Y1904, 2024, true),
            Some(0.25)
        );
    }

    #[test]
    fn ctx_parsing() {
        let m = crate::testutil::Mock::new();
        let c = CallCtx { ctx: &m };
        assert_eq!(ctx_year(&c), Some(2024));
        assert_eq!(parse_datetime_in_ctx(&c, "5-Jul"), Some(ser(2024, 7, 5)));
        assert_eq!(parse_datetime_in_ctx(&c, "5"), None);
        assert_eq!(text_to_number(&c, "$1,000"), Some(1000.0));
        assert_eq!(text_to_number(&c, "1 1/2"), Some(1.5));
        assert_eq!(text_to_number(&c, "1/2"), Some(ser(2024, 1, 2)));
        assert_eq!(text_to_number(&c, "abc"), None);
    }

    /// Deterministic fuzz: no input may panic.
    #[test]
    fn no_panics() {
        let alphabet: Vec<char> = "0123456789/-:., APMapmJanFebSept'=%$€\u{a0}"
            .chars()
            .collect();
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (next() % 14) as usize;
            let s: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let _ = parse_datetime_text(&s);
            let _ = entry_number(&s, DateSystem::Y1904, 2024, false);
        }
    }
}
