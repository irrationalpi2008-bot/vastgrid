//! Excel date/time serial arithmetic. Zero dependencies, pure, fuzzable. Owned by WP3.
//!
//! Rules (all golden-tested): 1900 system treats 1900 as a leap year (serial 60 = "1900-02-29",
//! serials 1..=59 are offset by one vs the proleptic calendar, serial 0 = "1900-01-00"); from
//! serial 61 the date is 1899-12-30 + n. 1904 system = 1900 serial - 1462. Time is the fractional
//! part, rounded to the nearest millisecond. Valid range 1900-01-01 ..= 9999-12-31.
#![forbid(unsafe_code)]

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateSystem {
    #[default]
    Y1900,
    Y1904,
}

/// 9999-12-31 23:59:59.999 in the 1900 system.
pub const MAX_SERIAL: f64 = 2_958_465.999_999_99;

/// Last whole day serial (9999-12-31) in the 1900 system.
pub const MAX_DAY: i64 = 2_958_465;

/// Offset between the 1900 and 1904 systems: `serial_1900 = serial_1904 + OFFSET_1904`.
pub const OFFSET_1904: f64 = 1462.0;

const MS_PER_DAY: f64 = 86_400_000.0;
/// days_from_civil(1899-12-30): Excel serial n (n >= 61) is this epoch + n.
const EPOCH_1899_12_30: i64 = -25_569;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Civil {
    pub y: i32,
    pub m: u8,
    pub d: u8,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Hms {
    pub h: u8,
    pub mi: u8,
    pub s: u8,
    pub ms: u16,
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
pub fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Proleptic Gregorian date of a day count since 1970-01-01 (Hinnant's `civil_from_days`).
pub fn civil_from_days(z: i64) -> Civil {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = yoe + era * 400 + i64::from(m <= 2);
    Civil { y: y as i32, m, d }
}

/// Converts a serial of `sys` to the equivalent 1900-system serial.
#[inline]
pub fn to_1900(serial: f64, sys: DateSystem) -> f64 {
    match sys {
        DateSystem::Y1900 => serial,
        DateSystem::Y1904 => serial + OFFSET_1904,
    }
}

/// Converts a 1900-system serial to `sys`.
#[inline]
pub fn from_1900(serial: f64, sys: DateSystem) -> f64 {
    match sys {
        DateSystem::Y1900 => serial,
        DateSystem::Y1904 => serial - OFFSET_1904,
    }
}

/// Date of a whole 1900-system day number, Excel style (0 = 1900-01-00, 60 = 1900-02-29).
/// None outside 0..=MAX_DAY.
pub fn day_to_civil(day: i64) -> Option<Civil> {
    match day {
        0 => Some(Civil {
            y: 1900,
            m: 1,
            d: 0,
        }),
        1..=59 => Some(civil_from_days(EPOCH_1899_12_30 + day + 1)),
        60 => Some(Civil {
            y: 1900,
            m: 2,
            d: 29,
        }),
        61..=MAX_DAY => Some(civil_from_days(EPOCH_1899_12_30 + day)),
        _ => None,
    }
}

/// Whole 1900-system day number of a date (inverse of [`day_to_civil`]), without range checks
/// on the year. Day 0 of a month means the last day of the previous month, except that
/// 1900-01-00 is day 0. Invalid month/day combinations are not checked.
pub fn civil_to_day(c: Civil) -> i64 {
    if c.y == 1900 && c.m == 1 && c.d == 0 {
        return 0;
    }
    if c.y == 1900 && c.m == 2 && c.d == 29 {
        return 60;
    }
    let days = days_from_civil(c.y, c.m, 1) + i64::from(c.d) - 1;
    let day = days - EPOCH_1899_12_30;
    if day <= 60 {
        day - 1
    } else {
        day
    }
}

/// Splits a 1900-system serial into (whole day, millisecond of day) after rounding to the
/// nearest millisecond. None for non-finite or negative serials.
fn split_ms(serial: f64) -> Option<(i64, u32)> {
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    let total = (serial * MS_PER_DAY).round();
    if total > 1e17 {
        return None;
    }
    let total = total as i64;
    Some((total / 86_400_000, (total % 86_400_000) as u32))
}

fn ms_to_hms(ms: u32) -> Hms {
    Hms {
        h: (ms / 3_600_000) as u8,
        mi: (ms / 60_000 % 60) as u8,
        s: (ms / 1000 % 60) as u8,
        ms: (ms % 1000) as u16,
    }
}

/// None when out of range. Serial 60 yields 1900-02-29, serial 0 yields y=1900,m=1,d=0.
///
/// The time part is rounded to the nearest millisecond; a fraction that rounds up to a whole
/// day rolls over to the next day's 00:00:00.000. [`MAX_SERIAL`] itself yields
/// 9999-12-31 23:59:59.999.
pub fn serial_to_civil(serial: f64, sys: DateSystem) -> Option<(Civil, Hms)> {
    if serial.is_nan() || serial < 0.0 {
        return None;
    }
    let s = to_1900(serial, sys);
    if !(0.0..=MAX_SERIAL).contains(&s) {
        return None;
    }
    let (mut day, mut ms) = split_ms(s)?;
    if day > MAX_DAY {
        day = MAX_DAY;
        ms = 86_399_999;
    }
    Some((day_to_civil(day)?, ms_to_hms(ms)))
}

/// (1900,2,29) is accepted and maps to 60. Month/day overflow is NOT handled here (DATE() in vg-fn does that).
///
/// (1900,1,0) maps to 0 so that [`serial_to_civil`] round-trips. Dates before the start of
/// the system's range (1900-01-01, or 1904-01-01 in the 1904 system) or after 9999-12-31 give None.
pub fn civil_to_serial(c: Civil, sys: DateSystem) -> Option<f64> {
    if !(1900..=9999).contains(&c.y) || !(1..=12).contains(&c.m) {
        return None;
    }
    let zero_day = c.y == 1900 && c.m == 1 && c.d == 0;
    if !zero_day && (c.d == 0 || c.d > days_in_month(c.y, c.m)) {
        return None;
    }
    let s = from_1900(civil_to_day(c) as f64, sys);
    (s >= 0.0).then_some(s)
}

/// 1=Sunday..7=Saturday, replicating Excel's shifted weekdays for serials below 61.
///
/// Excel's rule is `(day - 1) mod 7 + 1` on the 1900-system day number, so serial 1
/// (1900-01-01) is a Sunday and serial 0 a Saturday. The time part is ignored (after rounding
/// to the millisecond). Negative serials are extrapolated with the same rule.
pub fn weekday(serial: f64, sys: DateSystem) -> u8 {
    let s = round_time_ms(to_1900(serial, sys));
    let day = if s.is_finite() {
        s.floor().clamp(-1e15, 1e15) as i64
    } else {
        0
    };
    ((day - 1).rem_euclid(7) + 1) as u8
}

/// Excel rounds to the nearest millisecond before extracting H/M/S and when displaying.
pub fn round_time_ms(serial: f64) -> f64 {
    if !serial.is_finite() || serial.abs() > 1e11 {
        return serial;
    }
    (serial * MS_PER_DAY).round() / MS_PER_DAY
}

/// 1900 counts as a leap year.
pub fn is_leap_excel(y: i32) -> bool {
    y == 1900 || is_leap_gregorian(y)
}

/// Proleptic Gregorian leap-year rule (1900 is not a leap year here).
pub fn is_leap_gregorian(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Days in month `m` (1..=12) of year `y` with Excel's 1900 leap year; 0 for an invalid month.
pub fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_excel(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Whole 1900-system day of a serial of `sys`, truncated like Excel's date functions.
/// None when negative, non-finite or past 9999-12-31.
fn whole_day(serial: f64, sys: DateSystem) -> Option<i64> {
    if serial.is_nan() || serial < 0.0 {
        return None;
    }
    let s = to_1900(serial, sys);
    if !s.is_finite() || s < 0.0 || s >= (MAX_DAY + 1) as f64 {
        return None;
    }
    Some(s.trunc() as i64)
}

/// Excel date of a whole day for calendar arithmetic. Day 0 is Excel's "January 0, 1900"
/// (YEAR/MONTH/DAY report 1900/1/0), so month arithmetic treats it as day 0 of a month:
/// EDATE(0,1) is day 0 of February, i.e. January 31.
fn arith_civil(day: i64) -> Option<Civil> {
    day_to_civil(day)
}

/// EDATE semantics: day is clamped to the target month length.
///
/// The time part is dropped (Excel truncates the start date). Uses Excel's month lengths, so
/// 1900-01-31 plus one month is 1900-02-29 (serial 60). None when the input or result is out
/// of range.
pub fn add_months(serial: f64, n: i32, sys: DateSystem) -> Option<f64> {
    let day = whole_day(serial, sys)?;
    let c = arith_civil(day)?;
    let total = i64::from(c.y) * 12 + i64::from(c.m) - 1 + i64::from(n);
    let y = total.div_euclid(12);
    let m = (total.rem_euclid(12) + 1) as u8;
    if !(1900..=9999).contains(&y) {
        return None;
    }
    let y = y as i32;
    let d = c.d.min(days_in_month(y, m));
    // Day 0 (only from serial 0) is the day before the 1st, which in March 1900 is Excel's
    // fictitious February 29.
    let day = if d == 0 {
        civil_to_day(Civil { y, m, d: 1 }) - 1
    } else {
        civil_to_day(Civil { y, m, d })
    };
    let out = from_1900(day as f64, sys);
    (out >= 0.0).then_some(out)
}

/// WEEKNUM return types 1, 2, 11..=17, 21.
///
/// Week 1 is the week containing January 1 (system 1); type 21 is the ISO week. Weekdays use
/// Excel's (shifted) 1900 weekdays. Excel quirk kept: serial 0 (1900-01-00) is week 0.
/// None for an invalid return type or an out-of-range date.
pub fn week_num(serial: f64, return_type: u8, sys: DateSystem) -> Option<u32> {
    // First day of the week as an Excel weekday (1 = Sunday .. 7 = Saturday).
    let start: i64 = match return_type {
        1 | 17 => 1,
        2 | 11 => 2,
        12 => 3,
        13 => 4,
        14 => 5,
        15 => 6,
        16 => 7,
        21 => return iso_week(serial, sys),
        _ => return None,
    };
    let day = whole_day(serial, sys)?;
    let year = if day == 0 { 1900 } else { day_to_civil(day)?.y };
    let jan1 = civil_to_day(Civil {
        y: year,
        m: 1,
        d: 1,
    });
    let wd_jan1 = (jan1 - 1).rem_euclid(7) + 1;
    let offset = (wd_jan1 - start).rem_euclid(7);
    let w = (day - jan1 + offset).div_euclid(7) + 1;
    u32::try_from(w).ok()
}

/// ISO 8601 week number (weeks start Monday; week 1 contains the year's first Thursday).
/// Weekdays follow Excel's 1900 weekdays. None for out-of-range dates.
pub fn iso_week(serial: f64, sys: DateSystem) -> Option<u32> {
    let day = whole_day(serial, sys)?;
    // ISO weekday 1 = Monday .. 7 = Sunday.
    let iso_wd = (day - 2).rem_euclid(7) + 1;
    let thursday = day - iso_wd + 4;
    let year = if thursday <= 0 {
        1899
    } else if thursday > MAX_DAY {
        10_000
    } else {
        day_to_civil(thursday)?.y
    };
    let jan1 = if year == 1899 {
        civil_to_day(Civil {
            y: 1900,
            m: 1,
            d: 1,
        }) - 365
    } else {
        civil_to_day(Civil {
            y: year,
            m: 1,
            d: 1,
        })
    };
    u32::try_from((thursday - jan1).div_euclid(7) + 1).ok()
}

fn is_last_of_feb(c: Civil) -> bool {
    c.m == 2 && c.d == days_in_month(c.y, 2)
}

/// DAYS360; `us` = NASD method when true, European when false.
///
/// Arguments are 1900-system serials (callers on the 1904 system add 1462 first); the time
/// part is ignored. Excel's US variant: a start date on the 31st or the last day of February
/// becomes the 30th; an end date on the 31st becomes the 30th only when the start day is
/// (now) the 30th. Returns NaN when either date is out of range (callers map this to #NUM!).
pub fn days360(a: f64, b: f64, us: bool) -> f64 {
    let (Some(da), Some(db)) = (
        whole_day(a, DateSystem::Y1900),
        whole_day(b, DateSystem::Y1900),
    ) else {
        return f64::NAN;
    };
    let (Some(ca), Some(cb)) = (arith_civil(da), arith_civil(db)) else {
        return f64::NAN;
    };
    let (mut d1, mut d2) = (i64::from(ca.d), i64::from(cb.d));
    if us {
        if d1 == 31 || is_last_of_feb(ca) {
            d1 = 30;
        }
        if d2 == 31 && d1 == 30 {
            d2 = 30;
        }
    } else {
        d1 = d1.min(30);
        d2 = d2.min(30);
    }
    let v = (i64::from(cb.y) - i64::from(ca.y)) * 360
        + (i64::from(cb.m) - i64::from(ca.m)) * 30
        + (d2 - d1);
    v as f64
}

/// YEARFRAC bases 0..=4.
///
/// Arguments are 1900-system serials, truncated to whole days and swapped so the result is
/// non-negative. Basis 0 = US 30/360 (Excel's variant, which differs from DAYS360), 1 =
/// actual/actual (Excel's algorithm: within one year divide by 365 or 366 depending on
/// whether a Feb 29 is covered, otherwise by the average length of the years spanned),
/// 2 = actual/360, 3 = actual/365, 4 = European 30/360. None for an invalid basis or an
/// out-of-range date.
pub fn yearfrac(a: f64, b: f64, basis: u8) -> Option<f64> {
    let mut da = whole_day(a, DateSystem::Y1900)?;
    let mut db = whole_day(b, DateSystem::Y1900)?;
    if da > db {
        std::mem::swap(&mut da, &mut db);
    }
    let ca = arith_civil(da)?;
    let cb = arith_civil(db)?;
    let (y1, m1, y2, m2) = (
        i64::from(ca.y),
        i64::from(ca.m),
        i64::from(cb.y),
        i64::from(cb.m),
    );
    let (mut d1, mut d2) = (i64::from(ca.d), i64::from(cb.d));
    let diff = (db - da) as f64;
    match basis {
        0 => {
            if d1 == 31 && d2 == 31 {
                d1 = 30;
                d2 = 30;
            } else if d1 == 31 {
                d1 = 30;
            } else if d1 == 30 && d2 == 31 {
                d2 = 30;
            } else if is_last_of_feb(ca) && is_last_of_feb(cb) {
                d1 = 30;
                d2 = 30;
            } else if is_last_of_feb(ca) {
                d1 = 30;
            }
            let v = (y2 * 360 + m2 * 30 + d2) - (y1 * 360 + m1 * 30 + d1);
            Some(v as f64 / 360.0)
        }
        1 => {
            let appears_le_year = y1 == y2 || (y1 + 1 == y2 && (m1 > m2 || (m1 == m2 && d1 >= d2)));
            if appears_le_year {
                let year_len = if (y1 == y2 && is_leap_excel(ca.y))
                    || feb29_between(da, db, ca.y, cb.y)
                    || (m2 == 2 && d2 == 29)
                {
                    366.0
                } else {
                    365.0
                };
                Some(diff / year_len)
            } else {
                let years = (y2 - y1 + 1) as f64;
                let start = year_start_day(ca.y);
                let end = year_start_day(cb.y + 1);
                let avg = (end - start) as f64 / years;
                Some(diff / avg)
            }
        }
        2 => Some(diff / 360.0),
        3 => Some(diff / 365.0),
        4 => {
            let v = (y2 * 360 + m2 * 30 + d2.min(30)) - (y1 * 360 + m1 * 30 + d1.min(30));
            Some(v as f64 / 360.0)
        }
        _ => None,
    }
}

/// Day number of January 1 of `y` (1899 and 10000 extrapolated for YEARFRAC averages).
fn year_start_day(y: i32) -> i64 {
    match y {
        ..=1899 => 1 - 365,
        _ => civil_to_day(Civil { y, m: 1, d: 1 }),
    }
}

/// True when a February 29 lies in [da, db] (day numbers) in year y1 or y2.
fn feb29_between(da: i64, db: i64, y1: i32, y2: i32) -> bool {
    let mar1 = |y: i32| civil_to_day(Civil { y, m: 3, d: 1 });
    (is_leap_excel(y1) && da < mar1(y1) && db >= mar1(y1))
        || (is_leap_excel(y2) && db >= mar1(y2) && da < mar1(y2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(y: i32, m: u8, d: u8) -> Civil {
        Civil { y, m, d }
    }
    fn date(s: f64) -> Civil {
        serial_to_civil(s, DateSystem::Y1900).unwrap().0
    }

    #[test]
    fn known_serials() {
        let table: &[(f64, (i32, u8, u8))] = &[
            (0.0, (1900, 1, 0)),
            (1.0, (1900, 1, 1)),
            (31.0, (1900, 1, 31)),
            (59.0, (1900, 2, 28)),
            (60.0, (1900, 2, 29)),
            (61.0, (1900, 3, 1)),
            (366.0, (1900, 12, 31)),
            (367.0, (1901, 1, 1)),
            (1462.0, (1904, 1, 1)),
            (25569.0, (1970, 1, 1)),
            (36526.0, (2000, 1, 1)),
            (43831.0, (2020, 1, 1)),
            (44927.0, (2023, 1, 1)),
            (2958465.0, (9999, 12, 31)),
        ];
        for &(s, (y, m, d)) in table {
            assert_eq!(date(s), c(y, m, d), "serial {s}");
            assert_eq!(civil_to_serial(c(y, m, d), DateSystem::Y1900), Some(s));
        }
    }

    #[test]
    fn range() {
        assert!(serial_to_civil(-1.0, DateSystem::Y1900).is_none());
        assert!(serial_to_civil(-0.0001, DateSystem::Y1900).is_none());
        assert!(serial_to_civil(2958466.0, DateSystem::Y1900).is_none());
        assert!(serial_to_civil(f64::NAN, DateSystem::Y1900).is_none());
        assert!(serial_to_civil(f64::INFINITY, DateSystem::Y1900).is_none());
        let (d, t) = serial_to_civil(MAX_SERIAL, DateSystem::Y1900).unwrap();
        assert_eq!(d, c(9999, 12, 31));
        assert_eq!((t.h, t.mi, t.s, t.ms), (23, 59, 59, 999));
        assert_eq!(civil_to_serial(c(1899, 12, 31), DateSystem::Y1900), None);
        assert_eq!(civil_to_serial(c(10000, 1, 1), DateSystem::Y1900), None);
        assert_eq!(civil_to_serial(c(1901, 2, 29), DateSystem::Y1900), None);
        assert_eq!(civil_to_serial(c(2020, 13, 1), DateSystem::Y1900), None);
        assert_eq!(civil_to_serial(c(2020, 4, 31), DateSystem::Y1900), None);
        assert_eq!(civil_to_serial(c(2020, 4, 0), DateSystem::Y1900), None);
    }

    #[test]
    fn system_1904() {
        let s = DateSystem::Y1904;
        assert_eq!(serial_to_civil(0.0, s).unwrap().0, c(1904, 1, 1));
        assert_eq!(serial_to_civil(1.0, s).unwrap().0, c(1904, 1, 2));
        assert_eq!(civil_to_serial(c(1904, 1, 1), s), Some(0.0));
        assert_eq!(civil_to_serial(c(2000, 1, 1), s), Some(36526.0 - 1462.0));
        assert_eq!(civil_to_serial(c(1903, 12, 31), s), None);
        assert!(serial_to_civil(-1.0, s).is_none());
        assert_eq!(
            serial_to_civil(2958465.0 - 1462.0, s).unwrap().0,
            c(9999, 12, 31)
        );
        assert!(serial_to_civil(2958466.0 - 1462.0, s).is_none());
        assert_eq!(weekday(0.0, s), 6); // 1904-01-01 was a Friday
    }

    #[test]
    fn times() {
        let t = |x: f64| serial_to_civil(x, DateSystem::Y1900).unwrap();
        assert_eq!(
            t(0.5).1,
            Hms {
                h: 12,
                mi: 0,
                s: 0,
                ms: 0
            }
        );
        assert_eq!(
            t(0.75).1,
            Hms {
                h: 18,
                mi: 0,
                s: 0,
                ms: 0
            }
        );
        // 12:30:45.678
        let x = (12.0 * 3600.0 + 30.0 * 60.0 + 45.678) / 86400.0;
        assert_eq!(
            t(x).1,
            Hms {
                h: 12,
                mi: 30,
                s: 45,
                ms: 678
            }
        );
        // Rounds up to the next day.
        let (d, h) = t(1.999_999_999_9);
        assert_eq!(d, c(1900, 1, 2));
        assert_eq!(
            h,
            Hms {
                h: 0,
                mi: 0,
                s: 0,
                ms: 0
            }
        );
        // 0.99999999 day is 23:59:59.999 to the millisecond.
        assert_eq!(
            t(0.999_999_99).1,
            Hms {
                h: 23,
                mi: 59,
                s: 59,
                ms: 999
            }
        );
        assert_eq!(round_time_ms(0.999_999_999_9), 1.0);
        assert!(round_time_ms(f64::NAN).is_nan());
    }

    #[test]
    fn weekdays() {
        let w = |x: f64| weekday(x, DateSystem::Y1900);
        assert_eq!(w(0.0), 7);
        assert_eq!(w(1.0), 1);
        assert_eq!(w(2.0), 2);
        assert_eq!(w(59.0), 3);
        assert_eq!(w(60.0), 4);
        assert_eq!(w(61.0), 5); // 1900-03-01 was a Thursday
        assert_eq!(w(36526.0), 7); // 2000-01-01 Saturday
        assert_eq!(w(44927.0), 1); // 2023-01-01 Sunday
        assert_eq!(w(44927.99), 1);
        assert_eq!(w(2958465.0), 6); // 9999-12-31 Friday
    }

    #[test]
    fn leap_and_month_lengths() {
        assert!(is_leap_excel(1900));
        assert!(!is_leap_gregorian(1900));
        assert!(is_leap_excel(2000));
        assert!(!is_leap_excel(2100));
        assert!(is_leap_excel(2024));
        assert_eq!(days_in_month(1900, 2), 29);
        assert_eq!(days_in_month(2023, 2), 28);
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2024, 4), 30);
        assert_eq!(days_in_month(2024, 12), 31);
        assert_eq!(days_in_month(2024, 0), 0);
        assert_eq!(days_in_month(2024, 13), 0);
    }

    fn s(y: i32, m: u8, d: u8) -> f64 {
        civil_to_serial(c(y, m, d), DateSystem::Y1900).unwrap()
    }

    #[test]
    fn edate() {
        let e = |x: f64, n: i32| add_months(x, n, DateSystem::Y1900);
        assert_eq!(e(s(2011, 1, 31), 1), Some(s(2011, 2, 28)));
        assert_eq!(e(s(2012, 1, 31), 1), Some(s(2012, 2, 29)));
        assert_eq!(e(s(2011, 3, 31), -1), Some(s(2011, 2, 28)));
        assert_eq!(e(s(2011, 1, 15), 12), Some(s(2012, 1, 15)));
        assert_eq!(e(s(2011, 1, 15), -13), Some(s(2009, 12, 15)));
        assert_eq!(e(s(2011, 1, 15) + 0.75, 0), Some(s(2011, 1, 15)));
        assert_eq!(e(s(1900, 1, 31), 1), Some(60.0));
        assert_eq!(e(s(9999, 12, 1), 1), None);
        assert_eq!(e(s(1900, 1, 1), -1), None);
        assert_eq!(e(-1.0, 1), None);
        assert_eq!(
            add_months(0.0, 1, DateSystem::Y1904),
            Some(s(1904, 2, 1) - 1462.0)
        );
        assert_eq!(add_months(0.0, -1, DateSystem::Y1904), None);
    }

    #[test]
    fn weeknum() {
        let wn = |x: f64, t: u8| week_num(x, t, DateSystem::Y1900);
        // 2023-01-01 is a Sunday.
        assert_eq!(wn(s(2023, 1, 1), 1), Some(1));
        assert_eq!(wn(s(2023, 1, 1), 2), Some(1));
        assert_eq!(wn(s(2023, 1, 2), 1), Some(1));
        assert_eq!(wn(s(2023, 1, 2), 2), Some(2));
        assert_eq!(wn(s(2023, 1, 7), 1), Some(1));
        assert_eq!(wn(s(2023, 1, 8), 1), Some(2));
        assert_eq!(wn(s(2023, 12, 31), 1), Some(53));
        assert_eq!(wn(s(2023, 12, 31), 2), Some(53));
        assert_eq!(wn(s(2023, 12, 31), 21), Some(52));
        // Microsoft's example: WEEKNUM(3/9/2012) = 10, WEEKNUM(3/9/2012, 2) = 11.
        assert_eq!(wn(s(2012, 3, 9), 1), Some(10));
        assert_eq!(wn(s(2012, 3, 9), 2), Some(11));
        assert_eq!(wn(s(2012, 3, 9), 11), Some(11));
        assert_eq!(wn(s(2012, 3, 9), 17), Some(10));
        assert_eq!(wn(s(2012, 3, 9), 3), None);
        assert_eq!(wn(0.0, 1), Some(0));
        assert_eq!(wn(-1.0, 1), None);
    }

    #[test]
    fn isoweek() {
        let iw = |x: f64| iso_week(x, DateSystem::Y1900);
        assert_eq!(iw(s(2012, 3, 9)), Some(10));
        assert_eq!(iw(s(2021, 1, 1)), Some(53));
        assert_eq!(iw(s(2021, 1, 4)), Some(1));
        assert_eq!(iw(s(2020, 12, 31)), Some(53));
        assert_eq!(iw(s(2019, 12, 30)), Some(1));
        assert_eq!(iw(s(2026, 12, 21)), Some(52));
        assert_eq!(iw(s(9999, 12, 31)), Some(52));
        assert_eq!(iw(1.0), Some(52)); // Excel's Sunday 1900-01-01 belongs to 1899's last week
        assert_eq!(iw(2.0), Some(1));
    }

    #[test]
    fn days360_cases() {
        // Microsoft's examples: DAYS360(1/30/2011, 2/1/2011) = 1, (1/1/2011, 12/31/2011) = 360.
        assert_eq!(days360(s(2011, 1, 30), s(2011, 2, 1), true), 1.0);
        assert_eq!(days360(s(2011, 1, 30), s(2011, 12, 31), true), 330.0);
        assert_eq!(days360(s(2011, 1, 1), s(2011, 12, 31), true), 360.0);
        assert_eq!(days360(s(2011, 1, 1), s(2011, 12, 31), false), 359.0);
        assert_eq!(days360(s(2011, 1, 31), s(2011, 2, 28), true), 28.0);
        assert_eq!(days360(s(2011, 2, 28), s(2011, 3, 31), true), 30.0);
        assert_eq!(days360(s(2011, 2, 28), s(2011, 3, 31), false), 32.0);
        assert_eq!(days360(s(2011, 12, 31), s(2011, 1, 30), true), -330.0);
        assert!(days360(-1.0, 1.0, true).is_nan());
    }

    #[test]
    fn yearfrac_cases() {
        let close = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 1e-12;
        // Microsoft's example: YEARFRAC(1/1/2012, 7/30/2012, 0..4).
        let (a, b) = (s(2012, 1, 1), s(2012, 7, 30));
        assert!(close(yearfrac(a, b, 0), 209.0 / 360.0));
        assert!(close(yearfrac(a, b, 1), 211.0 / 366.0));
        assert!(close(yearfrac(a, b, 2), 211.0 / 360.0));
        assert!(close(yearfrac(a, b, 3), 211.0 / 365.0));
        assert!(close(yearfrac(a, b, 4), 209.0 / 360.0));
        assert!(close(yearfrac(b, a, 1), 211.0 / 366.0));
        assert_eq!(yearfrac(a, b, 5), None);
        // Multi-year actual/actual uses the average year length of 2011..=2013.
        let (a, b) = (s(2011, 6, 1), s(2013, 6, 1));
        assert!(close(yearfrac(a, b, 1), 731.0 / (1096.0 / 3.0)));
        // Within a year, covering no Feb 29.
        assert!(close(
            yearfrac(s(2011, 3, 1), s(2012, 2, 1), 1),
            337.0 / 365.0
        ));
        // Ending on Feb 29.
        assert!(close(
            yearfrac(s(2011, 3, 1), s(2012, 2, 29), 1),
            365.0 / 366.0
        ));
        // Basis 0 last-of-February rules.
        assert!(close(yearfrac(s(2011, 2, 28), s(2012, 2, 29), 0), 1.0));
        assert!(close(
            yearfrac(s(2011, 2, 28), s(2011, 3, 31), 0),
            31.0 / 360.0
        ));
        assert_eq!(yearfrac(-1.0, 3.0, 1), None);
    }
}
