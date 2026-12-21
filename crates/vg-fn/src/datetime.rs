//! Date and time functions: DATE TIME YEAR MONTH DAY HOUR MINUTE SECOND WEEKDAY WEEKNUM
//! ISOWEEKNUM TODAY NOW DATEVALUE TIMEVALUE EDATE EOMONTH DATEDIF DAYS DAYS360 NETWORKDAYS
//! NETWORKDAYS.INTL WORKDAY WORKDAY.INTL YEARFRAC.
//!
//! Serial arithmetic is done privately in [`cal`] (WP3's `vg-datetime` is still `todo!()`); it
//! follows the same rules so it can be swapped for `vg_datetime` later. Internally every date is
//! handled as a 1900-system day number (1904-system serials are shifted by 1462 on the way in and
//! out), so the fake 1900-02-29 (serial 60) and Excel's shifted weekdays below serial 61 behave
//! exactly as in Excel.
use crate::fmt::parse_datetime_text_in_year;
use crate::try_v;
use crate::util::{lift, scalar, spec, to_num, to_text, visit_one, Item, R};
use vg_core::{Arg, CallCtx, DateSystem, ErrorKind, FnFlags, FnSpec, Registry, Value};

/// Civil-calendar <-> 1900-system serial conversion (proleptic Gregorian plus Excel's fake
/// 1900-02-29). Pure integer arithmetic.
pub(crate) mod cal {
    /// Days since 1970-01-01 of a proleptic Gregorian date; `d` may be out of the month's range
    /// (the result is linear in `d`).
    pub const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Proleptic Gregorian date of a day count since 1970-01-01.
    pub const fn civil_from_days(z: i64) -> (i64, u32, u32) {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
    }

    /// Day count of 1899-12-30, the base of serials >= 61.
    pub const EPOCH: i64 = days_from_civil(1899, 12, 30);
    /// Largest valid 1900-system serial (9999-12-31).
    pub const MAX_SERIAL: i64 = 2_958_465;
    /// 1900 serial - 1904 serial.
    pub const OFFSET_1904: i64 = 1462;

    /// True for Gregorian leap years.
    pub const fn is_leap(y: i64) -> bool {
        (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
    }

    /// Month length as Excel's 1900 system sees it (February 1900 has 29 days).
    pub const fn dim(y: i64, m: u32) -> u32 {
        match m {
            2 if y == 1900 || is_leap(y) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    /// 1900-system serial of a date (day may be 0 or past the month end; it rolls linearly).
    /// 1900-02-29 maps to 60; dates before 1900-03-01 are one less than the true day count.
    pub const fn serial(y: i64, m: u32, d: i64) -> i64 {
        if y == 1900 && m == 2 && d == 29 {
            return 60;
        }
        let n = days_from_civil(y, m as i64, d) - EPOCH;
        if n < 61 {
            n - 1
        } else {
            n
        }
    }

    /// Date of a 1900-system serial day (`n >= 0`). Serial 0 is 1900-01-00, 60 is 1900-02-29.
    pub const fn ymd(n: i64) -> (i64, u32, u32) {
        if n == 0 {
            (1900, 1, 0)
        } else if n == 60 {
            (1900, 2, 29)
        } else if n < 60 {
            civil_from_days(EPOCH + n + 1)
        } else {
            civil_from_days(EPOCH + n)
        }
    }

    /// Excel weekday of a 1900-system serial day: 1 = Sunday .. 7 = Saturday. Serial 1 is a
    /// Sunday (Excel's shifted weekdays below serial 61).
    pub const fn weekday(n: i64) -> i64 {
        (n + 6).rem_euclid(7) + 1
    }
}

use cal::{dim, ymd, MAX_SERIAL, OFFSET_1904};

fn offset(c: &CallCtx<'_>) -> i64 {
    if c.ctx.date_system() == DateSystem::Y1904 {
        OFFSET_1904
    } else {
        0
    }
}

/// Workbook serial -> 1900-system day number (integer part). Out of range => #NUM!.
fn day_of(c: &CallCtx<'_>, x: f64) -> R<i64> {
    let off = offset(c);
    let max = (MAX_SERIAL - off) as f64;
    if !(x >= 0.0 && x < max + 1.0) {
        return Err(ErrorKind::Num);
    }
    Ok(x.floor() as i64 + off)
}

/// 1900-system day number -> workbook serial. Out of range => #NUM!.
fn serial_out(c: &CallCtx<'_>, n: i64) -> R<f64> {
    let off = offset(c);
    let s = n - off;
    if s < 0 || s > MAX_SERIAL - off {
        return Err(ErrorKind::Num);
    }
    Ok(s as f64)
}

/// A date argument value: coerced (text dates accepted) and range-checked.
fn date_val(c: &CallCtx<'_>, v: &Value) -> R<i64> {
    day_of(c, to_num(v)?)
}

/// Truncated integer argument with a sanity bound (else #NUM!).
fn int_val(v: &Value, bound: f64) -> R<i64> {
    let x = to_num(v)?.trunc();
    if x.abs() > bound {
        return Err(ErrorKind::Num);
    }
    Ok(x as i64)
}

fn ok(x: R<f64>) -> Value {
    match x {
        Ok(v) => crate::util::num(v),
        Err(e) => Value::Error(e),
    }
}

/// Seconds since midnight (0..86400) of a serial, rounded to the nearest second.
fn secs_of_day(x: f64) -> R<i64> {
    if !(x >= 0.0 && x < (MAX_SERIAL + 1) as f64) {
        return Err(ErrorKind::Num);
    }
    let frac = x - x.floor();
    let ms = (frac * 86_400_000.0).round() as i64;
    Ok(((ms + 500) / 1000) % 86_400)
}

// ---------------------------------------------------------------------------------------------
// Constructors and components

fn f_date(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 0b111, &|v| ok(date_parts(c, &v[0], &v[1], &v[2])))
}

fn date_parts(c: &CallCtx<'_>, y: &Value, m: &Value, d: &Value) -> R<f64> {
    let y = to_num(y)?.trunc();
    let m = to_num(m)?.trunc();
    let d = to_num(d)?.trunc();
    if !(0.0..10000.0).contains(&y) || m.abs() > 1e8 || d.abs() > 1e9 {
        return Err(ErrorKind::Num);
    }
    let mut y = y as i64;
    if y < 1900 {
        y += 1900;
    }
    let tm = y * 12 + m as i64 - 1;
    let (yy, mm) = (tm.div_euclid(12), (tm.rem_euclid(12) + 1) as u32);
    let d = d as i64;
    if offset(c) != 0 {
        let s = cal::days_from_civil(yy, mm as i64, 1) - cal::days_from_civil(1904, 1, 1) + d - 1;
        if !(0..=MAX_SERIAL - OFFSET_1904).contains(&s) {
            return Err(ErrorKind::Num);
        }
        return Ok(s as f64);
    }
    let s = cal::serial(yy, mm, 1) + d - 1;
    if !(0..=MAX_SERIAL).contains(&s) {
        return Err(ErrorKind::Num);
    }
    Ok(s as f64)
}

fn f_time(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 0b111, &|v| {
        let h = try_v!(int_val(&v[0], 32767.0));
        let m = try_v!(int_val(&v[1], 32767.0));
        let s = try_v!(int_val(&v[2], 32767.0));
        let total = h * 3600 + m * 60 + s;
        if total < 0 {
            return Value::Error(ErrorKind::Num);
        }
        crate::util::num(total.rem_euclid(86_400) as f64 / 86_400.0)
    })
}

fn component(c: &CallCtx<'_>, args: &[Arg], which: u8) -> Value {
    lift(c, args, 1, &|v| {
        let n = try_v!(date_val(c, &v[0]));
        let (y, m, d) = ymd(n);
        Value::Number(match which {
            0 => y as f64,
            1 => m as f64,
            _ => d as f64,
        })
    })
}

fn f_year(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    component(c, args, 0)
}
fn f_month(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    component(c, args, 1)
}
fn f_day(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    component(c, args, 2)
}

fn time_component(c: &CallCtx<'_>, args: &[Arg], which: u8) -> Value {
    lift(c, args, 1, &|v| {
        let x = try_v!(to_num(&v[0]));
        let mut max = (MAX_SERIAL + 1) as f64;
        if offset(c) != 0 {
            max -= OFFSET_1904 as f64;
        }
        if x >= max {
            return Value::Error(ErrorKind::Num);
        }
        let s = try_v!(secs_of_day(x));
        Value::Number(match which {
            0 => (s / 3600) as f64,
            1 => (s / 60 % 60) as f64,
            _ => (s % 60) as f64,
        })
    })
}

fn f_hour(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    time_component(c, args, 0)
}
fn f_minute(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    time_component(c, args, 1)
}
fn f_second(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    time_component(c, args, 2)
}

fn f_now(c: &CallCtx<'_>, _args: &[Arg]) -> Value {
    crate::util::num(c.ctx.now_serial())
}

fn f_today(c: &CallCtx<'_>, _args: &[Arg]) -> Value {
    crate::util::num(c.ctx.now_serial().floor())
}

// ---------------------------------------------------------------------------------------------
// Weekdays and week numbers

/// WEEKDAY of a 1900 day number for a return type, or #NUM!.
fn weekday_typed(n: i64, ty: i64) -> R<i64> {
    let sun1 = cal::weekday(n);
    match ty {
        1 => Ok(sun1),
        2 => Ok((sun1 + 5) % 7 + 1),
        3 => Ok((sun1 + 5) % 7),
        11..=17 => {
            // 11 = Monday first .. 16 = Saturday first, 17 = Sunday first.
            let start = if ty == 17 { 1 } else { ty - 9 };
            Ok((sun1 - start).rem_euclid(7) + 1)
        }
        _ => Err(ErrorKind::Num),
    }
}

fn f_weekday(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_ty = args.len() > 1;
    lift(c, args, 0b11, &|v| {
        let n = try_v!(date_val(c, &v[0]));
        let ty = if has_ty {
            try_v!(int_val(&v[1], 1e9))
        } else {
            1
        };
        match weekday_typed(n, ty) {
            Ok(w) => Value::Number(w as f64),
            Err(e) => Value::Error(e),
        }
    })
}

/// ISO 8601 week number of a 1900 day number.
fn iso_week(n: i64) -> i64 {
    let wd = (cal::weekday(n) + 5) % 7 + 1; // Monday = 1 .. Sunday = 7
    let thu = n - wd + 4;
    if thu < 1 {
        // Thursday falls in 1899 (only for the first days of 1900): 1899 has 52 ISO weeks.
        return 52;
    }
    let (y, _, _) = ymd(thu);
    (thu - cal::serial(y, 1, 1)).div_euclid(7) + 1
}

fn f_weeknum(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_ty = args.len() > 1;
    lift(c, args, 0b11, &|v| {
        let n = try_v!(date_val(c, &v[0]));
        let ty = if has_ty {
            try_v!(int_val(&v[1], 1e9))
        } else {
            1
        };
        let start = match ty {
            1 | 17 => 1,
            2 | 11 => 2,
            12..=16 => ty - 9,
            21 => return Value::Number(iso_week(n) as f64),
            _ => return Value::Error(ErrorKind::Num),
        };
        let (y, _, _) = ymd(n);
        let jan1 = cal::serial(y, 1, 1);
        let off = (cal::weekday(jan1) - start).rem_euclid(7);
        Value::Number(((n - jan1 + off).div_euclid(7) + 1) as f64)
    })
}

fn f_isoweeknum(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 1, &|v| {
        let n = try_v!(date_val(c, &v[0]));
        Value::Number(iso_week(n) as f64)
    })
}

// ---------------------------------------------------------------------------------------------
// Text parsing

fn parse_text_arg(c: &CallCtx<'_>, v: &Value) -> R<f64> {
    let Value::Text(s) = v else {
        return match v {
            Value::Error(e) => Err(*e),
            _ => Err(ErrorKind::Value),
        };
    };
    let now = c.ctx.now_serial();
    let year = day_of(c, now).ok().map(|n| ymd(n).0 as i32);
    parse_datetime_text_in_year(s, year).ok_or(ErrorKind::Value)
}

fn f_datevalue(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 1, &|v| {
        let s = try_v!(parse_text_arg(c, &v[0]));
        let n = s.floor() as i64;
        match serial_out(c, n) {
            Ok(x) => Value::Number(x),
            Err(_) => Value::Error(ErrorKind::Value),
        }
    })
}

fn f_timevalue(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 1, &|v| {
        let s = try_v!(parse_text_arg(c, &v[0]));
        // Re-derive the fraction from whole milliseconds so the date part adds no rounding noise.
        let ms = ((s - s.floor()) * 86_400_000.0).round();
        crate::util::num((ms / 86_400_000.0).fract())
    })
}

// ---------------------------------------------------------------------------------------------
// Month arithmetic and differences

fn add_months(n: i64, months: i64, end_of_month: bool) -> R<i64> {
    let (y, m, d) = ymd(n);
    let tm = y * 12 + m as i64 - 1 + months;
    let (yy, mm) = (tm.div_euclid(12), (tm.rem_euclid(12) + 1) as u32);
    if !(1900..=9999).contains(&yy) {
        return Err(ErrorKind::Num);
    }
    let last = dim(yy, mm);
    let dd = if end_of_month { last } else { d.min(last) };
    Ok(cal::serial(yy, mm, dd as i64))
}

fn month_shift(c: &CallCtx<'_>, args: &[Arg], eom: bool) -> Value {
    lift(c, args, 0b11, &|v| {
        let n = try_v!(date_val(c, &v[0]));
        let months = try_v!(int_val(&v[1], 1e7));
        let r = add_months(n, months, eom).and_then(|s| serial_out(c, s));
        ok(r)
    })
}

fn f_edate(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    month_shift(c, args, false)
}
fn f_eomonth(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    month_shift(c, args, true)
}

/// DATEDIF on 1900 day numbers (start <= end checked by the caller).
fn datedif(s: i64, e: i64, unit: &str) -> R<i64> {
    let (y1, m1, d1) = ymd(s);
    let (y2, m2, d2) = ymd(e);
    let months = || (y2 - y1) * 12 + m2 as i64 - m1 as i64 - i64::from(d2 < d1);
    match unit.to_ascii_uppercase().as_str() {
        "D" => Ok(e - s),
        "M" => Ok(months()),
        "Y" => Ok(y2 - y1 - i64::from((m2, d2) < (m1, d1))),
        "YM" => Ok(months().rem_euclid(12)),
        "MD" => {
            if d2 >= d1 {
                Ok(d2 as i64 - d1 as i64)
            } else {
                // Days in the month before the end month, minus the start day, plus the end day.
                let (py, pm) = if m2 == 1 { (y2 - 1, 12) } else { (y2, m2 - 1) };
                Ok(dim(py, pm) as i64 - d1 as i64 + d2 as i64)
            }
        }
        "YD" => {
            let mut anchor = cal::serial(y2, m1, 1) + d1 as i64 - 1;
            if anchor > e {
                anchor = cal::serial(y2 - 1, m1, 1) + d1 as i64 - 1;
            }
            Ok(e - anchor)
        }
        _ => Err(ErrorKind::Num),
    }
}

fn f_datedif(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 0b111, &|v| {
        let s = try_v!(date_val(c, &v[0]));
        let e = try_v!(date_val(c, &v[1]));
        let unit = try_v!(to_text(&v[2]));
        if s > e {
            return Value::Error(ErrorKind::Num);
        }
        match datedif(s, e, &unit) {
            Ok(n) => Value::Number(n as f64),
            Err(err) => Value::Error(err),
        }
    })
}

fn f_days(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift(c, args, 0b11, &|v| {
        let e = try_v!(date_val(c, &v[0]));
        let s = try_v!(date_val(c, &v[1]));
        Value::Number((e - s) as f64)
    })
}

fn days360(s: i64, e: i64, european: bool) -> i64 {
    let (y1, m1, mut d1) = ymd(s);
    let (y2, m2, mut d2) = ymd(e);
    if european {
        d1 = d1.min(30);
        d2 = d2.min(30);
    } else {
        if d1 == 31 || (m1 == 2 && d1 == dim(y1, 2)) {
            d1 = 30;
        }
        if d2 == 31 && d1 == 30 {
            d2 = 30;
        }
    }
    (y2 - y1) * 360 + (m2 as i64 - m1 as i64) * 30 + d2 as i64 - d1 as i64
}

fn f_days360(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_m = args.len() > 2;
    lift(c, args, 0b111, &|v| {
        let s = try_v!(date_val(c, &v[0]));
        let e = try_v!(date_val(c, &v[1]));
        let eu = if has_m {
            try_v!(crate::util::to_bool(&v[2]))
        } else {
            false
        };
        Value::Number(days360(s, e, eu) as f64)
    })
}

fn yearfrac(s: i64, e: i64, basis: i64) -> R<f64> {
    let (s, e) = if s <= e { (s, e) } else { (e, s) };
    let (y1, m1, d1) = ymd(s);
    let (y2, m2, d2) = ymd(e);
    let diff = (e - s) as f64;
    let leap = |y: i64| y == 1900 || cal::is_leap(y);
    Ok(match basis {
        0 => {
            let (mut a, mut b) = (d1, d2);
            let last1 = m1 == 2 && d1 == dim(y1, 2);
            let last2 = m2 == 2 && d2 == dim(y2, 2);
            if a == 31 && b == 31 {
                a = 30;
                b = 30;
            } else if a == 31 {
                a = 30;
            } else if a == 30 && b == 31 {
                b = 30;
            } else if last1 && last2 {
                a = 30;
                b = 30;
            } else if last1 {
                a = 30;
            }
            let d = (y2 - y1) * 360 + (m2 as i64 - m1 as i64) * 30 + b as i64 - a as i64;
            d as f64 / 360.0
        }
        1 => {
            let within_year = y1 == y2 || (y2 == y1 + 1 && (m1 > m2 || (m1 == m2 && d1 >= d2)));
            if within_year {
                let feb29_between = (leap(y1) && s < cal::serial(y1, 3, 1))
                    || (leap(y2) && e >= cal::serial(y2, 3, 1));
                let len = if (y1 == y2 && leap(y1)) || feb29_between || (m2 == 2 && d2 == 29) {
                    366.0
                } else {
                    365.0
                };
                diff / len
            } else {
                let years = (y2 - y1 + 1) as f64;
                let days = (cal::serial(y2 + 1, 1, 1) - cal::serial(y1, 1, 1)) as f64;
                diff / (days / years)
            }
        }
        2 => diff / 360.0,
        3 => diff / 365.0,
        4 => {
            let a = d1.min(30) as i64;
            let b = d2.min(30) as i64;
            let d = (y2 - y1) * 360 + (m2 as i64 - m1 as i64) * 30 + b - a;
            d as f64 / 360.0
        }
        _ => return Err(ErrorKind::Num),
    })
}

fn f_yearfrac(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_b = args.len() > 2;
    lift(c, args, 0b111, &|v| {
        let s = try_v!(date_val(c, &v[0]));
        let e = try_v!(date_val(c, &v[1]));
        let basis = if has_b {
            try_v!(int_val(&v[2], 1e9))
        } else {
            0
        };
        ok(yearfrac(s, e, basis))
    })
}

// ---------------------------------------------------------------------------------------------
// Working days

/// Weekend mask indexed by Excel weekday - 1 (0 = Sunday .. 6 = Saturday).
type Weekend = [bool; 7];

fn weekend_of(c: &CallCtx<'_>, a: Option<&Arg>) -> R<Weekend> {
    let v = match a {
        None | Some(Arg::Missing) => return Ok(weekend_code(1).unwrap_or_default()),
        Some(a) => scalar(c, a),
    };
    match v {
        Value::Text(s) => {
            let b = s.as_bytes();
            if b.len() != 7 || !b.iter().all(|&x| x == b'0' || x == b'1') {
                return Err(ErrorKind::Value);
            }
            if b.iter().all(|&x| x == b'1') {
                return Err(ErrorKind::Value);
            }
            // String is Monday..Sunday.
            let mut w = [false; 7];
            for (i, &x) in b.iter().enumerate() {
                w[(i + 1) % 7] = x == b'1';
            }
            Ok(w)
        }
        Value::Empty => Ok(weekend_code(1).unwrap_or_default()),
        other => {
            let n = to_num(&other)?.trunc();
            weekend_code(n as i64).ok_or(ErrorKind::Num)
        }
    }
}

fn weekend_code(code: i64) -> Option<Weekend> {
    let mut w = [false; 7];
    match code {
        1..=7 => {
            // 1 = Sat+Sun, 2 = Sun+Mon, ..., 7 = Fri+Sat.
            let first = (code + 5) % 7; // index of the first weekend day (Saturday for code 1)
            w[first as usize] = true;
            w[((first + 1) % 7) as usize] = true;
        }
        // 11 = Sunday only .. 17 = Saturday only.
        11..=17 => w[(code - 11) as usize] = true,
        _ => return None,
    }
    Some(w)
}

/// Sorted, de-duplicated holiday day numbers (1900 system).
fn holidays(c: &CallCtx<'_>, a: Option<&Arg>) -> R<Vec<i64>> {
    let mut out = Vec::new();
    let Some(a) = a else {
        return Ok(out);
    };
    let mut res = Ok(());
    visit_one(c, a, &mut |it| {
        let r = match it {
            Item::Direct(Value::Empty) | Item::InRange(Value::Empty) => Ok(None),
            Item::Direct(v) => to_num(v).map(Some),
            Item::InRange(Value::Number(n)) => Ok(Some(*n)),
            Item::InRange(Value::Error(e)) => Err(*e),
            Item::InRange(Value::Text(s)) => crate::fmt::parse_datetime_text(s)
                .map(Some)
                .ok_or(ErrorKind::Value),
            Item::InRange(_) => Err(ErrorKind::Value),
        };
        match r.and_then(|x| x.map(|x| day_of(c, x)).transpose()) {
            Ok(Some(n)) => out.push(n),
            Ok(None) => {}
            Err(e) => {
                res = Err(e);
                return false;
            }
        }
        true
    });
    res?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn is_workday(n: i64, w: &Weekend) -> bool {
    !w[(cal::weekday(n) - 1) as usize]
}

/// Working days in [a, b] (a <= b).
fn count_workdays(a: i64, b: i64, w: &Weekend, hol: &[i64]) -> i64 {
    let days = b - a + 1;
    let per_week = w.iter().filter(|x| !**x).count() as i64;
    let mut count = days / 7 * per_week;
    let mut d = a + days / 7 * 7;
    while d <= b {
        if is_workday(d, w) {
            count += 1;
        }
        d += 1;
    }
    let lo = hol.partition_point(|&h| h < a);
    let hi = hol.partition_point(|&h| h <= b);
    count - hol[lo..hi].iter().filter(|&&h| is_workday(h, w)).count() as i64
}

fn networkdays(c: &CallCtx<'_>, args: &[Arg], intl: bool) -> Value {
    let (w_arg, h_arg) = if intl {
        (args.get(2), args.get(3))
    } else {
        (None, args.get(2))
    };
    let first2 = &args[..2.min(args.len())];
    lift(c, first2, 0b11, &|v| {
        let s = try_v!(date_val(c, &v[0]));
        let e = try_v!(date_val(c, &v[1]));
        let w = try_v!(weekend_of(c, w_arg));
        let hol = try_v!(holidays(c, h_arg));
        let n = if s <= e {
            count_workdays(s, e, &w, &hol)
        } else {
            -count_workdays(e, s, &w, &hol)
        };
        Value::Number(n as f64)
    })
}

fn f_networkdays(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    networkdays(c, args, false)
}
fn f_networkdays_intl(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    networkdays(c, args, true)
}

fn workday(s: i64, days: i64, w: &Weekend, hol: &[i64]) -> R<i64> {
    let step = days.signum();
    let mut left = days.abs();
    let mut d = s;
    while left > 0 {
        d += step;
        if !(0..=MAX_SERIAL).contains(&d) {
            return Err(ErrorKind::Num);
        }
        if is_workday(d, w) && hol.binary_search(&d).is_err() {
            left -= 1;
        }
    }
    Ok(d)
}

fn workday_fn(c: &CallCtx<'_>, args: &[Arg], intl: bool) -> Value {
    let (w_arg, h_arg) = if intl {
        (args.get(2), args.get(3))
    } else {
        (None, args.get(2))
    };
    let first2 = &args[..2.min(args.len())];
    lift(c, first2, 0b11, &|v| {
        let s = try_v!(date_val(c, &v[0]));
        let days = try_v!(int_val(&v[1], 1e7));
        let w = try_v!(weekend_of(c, w_arg));
        let hol = try_v!(holidays(c, h_arg));
        ok(workday(s, days, &w, &hol).and_then(|n| serial_out(c, n)))
    })
}

fn f_workday(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    workday_fn(c, args, false)
}
fn f_workday_intl(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    workday_fn(c, args, true)
}

// ---------------------------------------------------------------------------------------------

const fn xl(
    name: &'static str,
    file: &'static str,
    min: u8,
    max: u8,
    imp: vg_core::FnImpl,
) -> FnSpec {
    FnSpec {
        name,
        min_args: min,
        max_args: max,
        flags: FnFlags::NONE,
        file_name: Some(file),
        imp,
    }
}

const fn volatile(name: &'static str, imp: vg_core::FnImpl) -> FnSpec {
    FnSpec {
        name,
        min_args: 0,
        max_args: 0,
        flags: FnFlags::VOLATILE,
        file_name: None,
        imp,
    }
}

/// Registers the date/time functions.
pub fn register(r: &mut Registry) {
    r.register(spec("DATE", 3, 3, f_date));
    r.register(spec("TIME", 3, 3, f_time));
    r.register(spec("YEAR", 1, 1, f_year));
    r.register(spec("MONTH", 1, 1, f_month));
    r.register(spec("DAY", 1, 1, f_day));
    r.register(spec("HOUR", 1, 1, f_hour));
    r.register(spec("MINUTE", 1, 1, f_minute));
    r.register(spec("SECOND", 1, 1, f_second));
    r.register(spec("WEEKDAY", 1, 2, f_weekday));
    r.register(spec("WEEKNUM", 1, 2, f_weeknum));
    r.register(xl("ISOWEEKNUM", "_xlfn.ISOWEEKNUM", 1, 1, f_isoweeknum));
    r.register(volatile("TODAY", f_today));
    r.register(volatile("NOW", f_now));
    r.register(spec("DATEVALUE", 1, 1, f_datevalue));
    r.register(spec("TIMEVALUE", 1, 1, f_timevalue));
    r.register(spec("EDATE", 2, 2, f_edate));
    r.register(spec("EOMONTH", 2, 2, f_eomonth));
    r.register(spec("DATEDIF", 3, 3, f_datedif));
    r.register(xl("DAYS", "_xlfn.DAYS", 2, 2, f_days));
    r.register(spec("DAYS360", 2, 3, f_days360));
    r.register(spec("NETWORKDAYS", 2, 3, f_networkdays));
    r.register(xl(
        "NETWORKDAYS.INTL",
        "_xlfn.NETWORKDAYS.INTL",
        2,
        4,
        f_networkdays_intl,
    ));
    r.register(spec("WORKDAY", 2, 3, f_workday));
    r.register(xl(
        "WORKDAY.INTL",
        "_xlfn.WORKDAY.INTL",
        2,
        4,
        f_workday_intl,
    ));
    r.register(spec("YEARFRAC", 2, 3, f_yearfrac));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn d(y: i64, m: u32, dd: i64) -> f64 {
        cal::serial(y, m, dd) as f64
    }

    #[test]
    fn cal_roundtrip() {
        assert_eq!(cal::serial(1900, 1, 1), 1);
        assert_eq!(cal::serial(1900, 2, 28), 59);
        assert_eq!(cal::serial(1900, 2, 29), 60);
        assert_eq!(cal::serial(1900, 3, 1), 61);
        assert_eq!(cal::serial(2024, 3, 15), 45366);
        assert_eq!(cal::serial(9999, 12, 31), 2_958_465);
        for n in 0..70_000 {
            let (y, m, dd) = cal::ymd(n);
            if n != 0 {
                assert_eq!(cal::serial(y, m, dd as i64), n, "serial {n}");
            }
        }
        assert_eq!(cal::ymd(0), (1900, 1, 0));
        assert_eq!(cal::ymd(60), (1900, 2, 29));
        assert_eq!(cal::ymd(2_958_465), (9999, 12, 31));
        assert_eq!(cal::weekday(1), 1);
        assert_eq!(cal::weekday(61), 5);
        assert_eq!(cal::weekday(45366), 6);
    }

    #[test]
    fn date_and_time() {
        let m = Mock::new();
        assert_num(m.call("DATE", &[n(2008.0), n(14.0), n(2.0)]), d(2009, 2, 2));
        assert_num(
            m.call("DATE", &[n(2008.0), n(1.0), n(-15.0)]),
            d(2007, 12, 16),
        );
        assert_num(m.call("DATE", &[n(108.0), n(1.0), n(2.0)]), d(2008, 1, 2));
        assert_eq!(
            m.call("DATE", &[n(10000.0), n(1.0), n(1.0)]),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call("DATE", &[n(1900.0), n(1.0), n(-1.0)]),
            ve(ErrorKind::Num)
        );
        assert_num(m.call("DATE", &[n(1900.0), n(1.0), n(0.0)]), 0.0);
        assert_num(m.call("TIME", &[n(27.0), n(0.0), n(0.0)]), 0.125);
        assert_eq!(
            m.call("TIME", &[n(0.0), n(0.0), n(-1.0)]),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call("DATE", &[n(2020.0), e(ErrorKind::NA), t("x")]),
            ve(ErrorKind::NA)
        );
        // Array lifting.
        let v = m.call(
            "YEAR",
            &[arr(vec![vec![vn(45366.0), vt("1/1/2001"), vn(-1.0)]])],
        );
        match v {
            Value::Array(a) => {
                assert_eq!(a.data[0], vn(2024.0));
                assert_eq!(a.data[1], vn(2001.0));
                assert_eq!(a.data[2], ve(ErrorKind::Num));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn components() {
        let m = Mock::new();
        assert_num(m.call("YEAR", &[n(0.0)]), 1900.0);
        assert_num(m.call("DAY", &[n(0.0)]), 0.0);
        assert_num(m.call("DAY", &[n(60.0)]), 29.0);
        assert_num(m.call("MONTH", &[t("15-Apr-11")]), 4.0);
        assert_eq!(m.call("YEAR", &[n(-1.0)]), ve(ErrorKind::Num));
        assert_eq!(m.call("YEAR", &[t("nope")]), ve(ErrorKind::Value));
        assert_num(m.call("HOUR", &[n(0.75)]), 18.0);
        assert_num(m.call("MINUTE", &[t("12:45:00 PM")]), 45.0);
        assert_num(m.call("SECOND", &[t("4:48:18 PM")]), 18.0);
        assert_num(m.call("SECOND", &[n(0.4 / 86400.0)]), 0.0);
        assert_num(m.call("HOUR", &[n(0.999_999_9)]), 0.0);
        assert_eq!(m.call("HOUR", &[n(-0.1)]), ve(ErrorKind::Num));
        assert_num(m.call("NOW", &[]), 45366.5);
        assert_num(m.call("TODAY", &[]), 45366.0);
    }

    #[test]
    fn weekdays() {
        let m = Mock::new();
        let x = t("2/14/2008");
        assert_num(m.call("WEEKDAY", std::slice::from_ref(&x)), 5.0);
        assert_num(m.call("WEEKDAY", &[x.clone(), n(2.0)]), 4.0);
        assert_num(m.call("WEEKDAY", &[x.clone(), n(3.0)]), 3.0);
        assert_num(m.call("WEEKDAY", &[x.clone(), n(11.0)]), 4.0);
        assert_num(m.call("WEEKDAY", &[x.clone(), n(17.0)]), 5.0);
        assert_eq!(m.call("WEEKDAY", &[x, n(9.0)]), ve(ErrorKind::Num));
        let y = t("3/9/2012");
        assert_num(m.call("WEEKNUM", std::slice::from_ref(&y)), 10.0);
        assert_num(m.call("WEEKNUM", &[y.clone(), n(2.0)]), 11.0);
        assert_num(m.call("ISOWEEKNUM", std::slice::from_ref(&y)), 10.0);
        assert_num(m.call("WEEKNUM", &[y, n(21.0)]), 10.0);
        assert_num(m.call("ISOWEEKNUM", &[n(d(2021, 1, 1))]), 53.0);
        assert_num(m.call("ISOWEEKNUM", &[n(d(2024, 12, 30))]), 1.0);
        assert_num(m.call("ISOWEEKNUM", &[n(1.0)]), 52.0);
    }

    #[test]
    fn text_parsing_functions() {
        let m = Mock::new();
        assert_num(m.call("DATEVALUE", &[t("8/22/2011")]), 40777.0);
        assert_num(m.call("DATEVALUE", &[t("5-JUL")]), d(2024, 7, 5));
        assert_eq!(m.call("DATEVALUE", &[n(5.0)]), ve(ErrorKind::Value));
        assert_eq!(m.call("DATEVALUE", &[e(ErrorKind::NA)]), ve(ErrorKind::NA));
        assert_num(m.call("TIMEVALUE", &[t("2:24 AM")]), 0.1);
        assert_num(
            m.call("TIMEVALUE", &[t("22-Aug-2011 6:35 AM")]),
            (6.0 * 3600.0 + 35.0 * 60.0) / 86400.0,
        );
    }

    #[test]
    fn month_math() {
        let m = Mock::new();
        assert_num(
            m.call("EDATE", &[n(d(2011, 1, 31)), n(1.0)]),
            d(2011, 2, 28),
        );
        assert_num(
            m.call("EOMONTH", &[n(d(2011, 1, 1)), n(-3.0)]),
            d(2010, 10, 31),
        );
        assert_eq!(
            m.call("EDATE", &[n(d(1900, 1, 15)), n(-1.0)]),
            ve(ErrorKind::Num)
        );
        let dd = |a: &str, b: &str, u: &str| m.call("DATEDIF", &[t(a), t(b), t(u)]);
        assert_num(dd("1/1/2001", "1/1/2003", "Y"), 2.0);
        assert_num(dd("6/1/2001", "8/15/2002", "D"), 440.0);
        assert_num(dd("6/1/2001", "8/15/2002", "YD"), 75.0);
        assert_num(dd("6/1/2001", "8/15/2002", "MD"), 14.0);
        assert_num(dd("1/31/2015", "3/1/2015", "MD"), -2.0);
        assert_num(dd("5/20/2020", "3/10/2024", "ym"), 9.0);
        assert_eq!(dd("2/1/2024", "1/1/2024", "D"), ve(ErrorKind::Num));
        assert_eq!(dd("1/1/2024", "2/1/2024", "Q"), ve(ErrorKind::Num));
        assert_num(m.call("DAYS", &[t("15-MAR-2021"), t("1-FEB-2021")]), 42.0);
        let d360 = |a: f64, b: f64, eu: bool| m.call("DAYS360", &[n(a), n(b), b_(eu)]);
        assert_num(d360(d(2011, 1, 30), d(2011, 2, 1), false), 1.0);
        assert_num(d360(d(2011, 1, 1), d(2011, 12, 31), false), 360.0);
        assert_num(d360(d(2011, 1, 1), d(2011, 12, 31), true), 359.0);
    }

    fn b_(x: bool) -> Arg {
        b(x)
    }

    #[test]
    fn working_days() {
        let mut m = Mock::new();
        m.col(
            "A2",
            vec![
                vt("10/1/2012"),
                vt("3/1/2013"),
                vt("11/22/2012"),
                vt("12/4/2012"),
                vt("1/21/2013"),
            ],
        );
        assert_num(m.call("NETWORKDAYS", &[r("A2"), r("A3")]), 110.0);
        assert_num(m.call("NETWORKDAYS", &[r("A2"), r("A3"), r("A4")]), 109.0);
        assert_num(
            m.call("NETWORKDAYS", &[r("A2"), r("A3"), r("A4:A6")]),
            107.0,
        );
        assert_num(
            m.call(
                "NETWORKDAYS.INTL",
                &[
                    n(d(2006, 1, 1)),
                    n(d(2006, 2, 1)),
                    t("0010001"),
                    arr(vec![vec![vt("2006/1/2"), vt("2006/1/16")]]),
                ],
            ),
            20.0,
        );
        assert_eq!(
            m.call(
                "NETWORKDAYS.INTL",
                &[n(d(2006, 1, 1)), n(d(2006, 2, 1)), n(8.0)]
            ),
            ve(ErrorKind::Num)
        );
        assert_num(
            m.call("WORKDAY.INTL", &[n(d(2012, 1, 1)), n(90.0), n(11.0)]),
            41013.0,
        );
        assert_eq!(
            m.call("WORKDAY.INTL", &[n(d(2012, 1, 1)), n(30.0), n(0.0)]),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call("WORKDAY.INTL", &[n(d(2012, 1, 1)), n(3.0), t("1111111")]),
            ve(ErrorKind::Value)
        );
        assert_num(
            m.call("WORKDAY", &[n(d(2024, 3, 16)), n(0.0)]),
            d(2024, 3, 16),
        );
    }

    #[test]
    fn yearfrac_cases() {
        let m = Mock::new();
        let yf = |b: f64| m.call("YEARFRAC", &[n(d(2012, 1, 1)), n(d(2012, 7, 30)), n(b)]);
        assert_num(yf(0.0), 0.580_555_555_555_555_6);
        assert_num(yf(1.0), 211.0 / 366.0);
        assert_num(yf(2.0), 211.0 / 360.0);
        assert_num(yf(3.0), 211.0 / 365.0);
        assert_num(yf(4.0), 209.0 / 360.0);
        assert_eq!(yf(5.0), ve(ErrorKind::Num));
    }

    #[test]
    fn registration() {
        let reg = crate::default_registry();
        for name in [
            "DATE",
            "TIME",
            "YEAR",
            "MONTH",
            "DAY",
            "HOUR",
            "MINUTE",
            "SECOND",
            "WEEKDAY",
            "WEEKNUM",
            "ISOWEEKNUM",
            "TODAY",
            "NOW",
            "DATEVALUE",
            "TIMEVALUE",
            "EDATE",
            "EOMONTH",
            "DATEDIF",
            "DAYS",
            "DAYS360",
            "NETWORKDAYS",
            "NETWORKDAYS.INTL",
            "WORKDAY",
            "WORKDAY.INTL",
            "YEARFRAC",
        ] {
            assert!(reg.get(name).is_some(), "{name}");
        }
        assert!(reg
            .get("NOW")
            .is_some_and(|s| s.flags.contains(FnFlags::VOLATILE)));
        assert!(reg
            .get("TODAY")
            .is_some_and(|s| s.flags.contains(FnFlags::VOLATILE)));
        assert_eq!(
            reg.get("DAYS").and_then(|s| s.file_name),
            Some("_xlfn.DAYS")
        );
    }

    // -----------------------------------------------------------------------------------------
    // Golden corpus: a tiny evaluator for the formulas in testdata/formula/datetime.toml
    // (function calls, literals, references, arrays and + - * /). TEXT() is routed to
    // fmt::format_number since text.rs is owned by another family.

    use std::sync::Arc;
    use vg_core::{parse_a1, ArrayVal, CellRange, SheetId, SheetRange};

    struct P<'a> {
        s: &'a [u8],
        i: usize,
        m: &'a Mock,
    }

    impl<'a> P<'a> {
        fn ws(&mut self) {
            while self.i < self.s.len() && self.s[self.i] == b' ' {
                self.i += 1;
            }
        }
        fn peek(&mut self) -> u8 {
            self.ws();
            self.s.get(self.i).copied().unwrap_or(0)
        }
        fn expr(&mut self) -> Arg {
            let mut a = self.term();
            loop {
                let op = self.peek();
                if op != b'+' && op != b'-' {
                    return a;
                }
                self.i += 1;
                let b = self.term();
                a = self.bin(op, a, b);
            }
        }
        fn term(&mut self) -> Arg {
            let mut a = self.unary();
            loop {
                let op = self.peek();
                if op != b'*' && op != b'/' {
                    return a;
                }
                self.i += 1;
                let b = self.unary();
                a = self.bin(op, a, b);
            }
        }
        fn bin(&self, op: u8, a: Arg, b: Arg) -> Arg {
            let c = CallCtx { ctx: self.m };
            let x = to_num(&scalar(&c, &a));
            let y = to_num(&scalar(&c, &b));
            let v = match (x, y) {
                (Err(e), _) | (_, Err(e)) => Value::Error(e),
                (Ok(x), Ok(y)) => match op {
                    b'+' => Value::Number(x + y),
                    b'-' => Value::Number(x - y),
                    b'*' => Value::Number(x * y),
                    _ if y == 0.0 => Value::Error(ErrorKind::Div0),
                    _ => Value::Number(x / y),
                },
            };
            Arg::Val(v)
        }
        fn unary(&mut self) -> Arg {
            if self.peek() == b'-' {
                self.i += 1;
                let a = self.unary();
                return self.bin(b'-', Arg::Val(Value::Number(0.0)), a);
            }
            self.primary()
        }
        fn string(&mut self) -> String {
            let mut out = Vec::new();
            self.i += 1;
            loop {
                let c = self.s[self.i];
                self.i += 1;
                if c == b'"' {
                    if self.s.get(self.i) == Some(&b'"') {
                        out.push(b'"');
                        self.i += 1;
                        continue;
                    }
                    break;
                }
                out.push(c);
            }
            String::from_utf8(out).unwrap()
        }
        fn literal(&mut self) -> Value {
            let c = self.peek();
            if c == b'"' {
                return Value::Text(Arc::from(self.string().as_str()));
            }
            let st = self.i;
            if c == b'-' {
                self.i += 1;
            }
            let err = c == b'#';
            while self.i < self.s.len()
                && (self.s[self.i].is_ascii_alphanumeric()
                    || b".+-#".contains(&self.s[self.i])
                    || (err && b"/!?".contains(&self.s[self.i])))
            {
                let ch = self.s[self.i];
                if (ch == b'+' || ch == b'-') && !matches!(self.s[self.i - 1], b'E' | b'e') {
                    break;
                }
                self.i += 1;
            }
            let w = std::str::from_utf8(&self.s[st..self.i]).unwrap();
            value_of(w)
        }
        fn primary(&mut self) -> Arg {
            let c = self.peek();
            match c {
                b'(' => {
                    self.i += 1;
                    let a = self.expr();
                    assert_eq!(self.peek(), b')');
                    self.i += 1;
                    a
                }
                b'"' => Arg::Val(self.literal()),
                b'{' => {
                    self.i += 1;
                    let mut rows = vec![vec![]];
                    loop {
                        let v = self.literal();
                        rows.last_mut().unwrap().push(v);
                        match self.peek() {
                            b',' => self.i += 1,
                            b';' => {
                                self.i += 1;
                                rows.push(vec![]);
                            }
                            _ => break,
                        }
                    }
                    assert_eq!(self.peek(), b'}');
                    self.i += 1;
                    arr(rows)
                }
                b'0'..=b'9' | b'.' | b'#' => Arg::Val(self.literal()),
                _ => {
                    let st = self.i;
                    while self.i < self.s.len()
                        && (self.s[self.i].is_ascii_alphanumeric()
                            || b".$:".contains(&self.s[self.i]))
                    {
                        self.i += 1;
                    }
                    let w = std::str::from_utf8(&self.s[st..self.i])
                        .unwrap()
                        .to_string();
                    if self.peek() == b'(' {
                        self.i += 1;
                        let mut args = Vec::new();
                        if self.peek() == b')' {
                            self.i += 1;
                        } else {
                            loop {
                                let a = match self.peek() {
                                    b',' | b')' => Arg::Missing,
                                    _ => self.expr(),
                                };
                                args.push(a);
                                match self.peek() {
                                    b',' => self.i += 1,
                                    b')' => {
                                        self.i += 1;
                                        break;
                                    }
                                    other => panic!("unexpected {}", other as char),
                                }
                            }
                        }
                        return Arg::Val(self.call(&w, &args));
                    }
                    match w.to_ascii_uppercase().as_str() {
                        "TRUE" => return b(true),
                        "FALSE" => return b(false),
                        _ => {}
                    }
                    let (a, z) = w.split_once(':').unwrap_or((&w, &w));
                    Arg::Ref(SheetRange {
                        sheet: SheetId(0),
                        range: CellRange::new(parse_a1(a).unwrap(), parse_a1(z).unwrap()),
                    })
                }
            }
        }
        fn call(&self, name: &str, args: &[Arg]) -> Value {
            let c = CallCtx { ctx: self.m };
            match name.to_ascii_uppercase().as_str() {
                "TEXT" => {
                    let v = scalar(&c, &args[0]);
                    let f = match to_text(&scalar(&c, &args[1])) {
                        Ok(f) => f,
                        Err(e) => return Value::Error(e),
                    };
                    match v {
                        Value::Error(e) => Value::Error(e),
                        Value::Number(x) => match crate::fmt::format_number(x, &f) {
                            Ok(s) => Value::Text(Arc::from(s.as_str())),
                            Err(e) => Value::Error(e),
                        },
                        other => panic!("TEXT of {other:?}"),
                    }
                }
                up => self.m.call(up, args),
            }
        }
    }

    fn value_of(w: &str) -> Value {
        if w.starts_with('#') {
            let k = match w {
                "#N/A" => ErrorKind::NA,
                "#NUM!" => ErrorKind::Num,
                "#VALUE!" => ErrorKind::Value,
                "#DIV/0!" => ErrorKind::Div0,
                "#REF!" => ErrorKind::Ref,
                "#NAME?" => ErrorKind::Name,
                "#NULL!" => ErrorKind::Null,
                _ => panic!("error literal {w}"),
            };
            return Value::Error(k);
        }
        match w.to_ascii_uppercase().as_str() {
            "TRUE" => Value::Bool(true),
            "FALSE" => Value::Bool(false),
            _ => Value::Number(w.parse().unwrap_or_else(|_| panic!("number {w}"))),
        }
    }

    /// TOML subset: basic strings, numbers, booleans, one-line inline tables.
    fn toml_value(s: &str) -> (Value, &str) {
        let s = s.trim_start();
        if let Some(rest) = s.strip_prefix('"') {
            let mut out = String::new();
            let mut it = rest.char_indices();
            while let Some((i, ch)) = it.next() {
                match ch {
                    '\\' => {
                        let (_, n) = it.next().unwrap();
                        out.push(match n {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        });
                    }
                    '"' => return (Value::Text(Arc::from(out.as_str())), &rest[i + 1..]),
                    _ => out.push(ch),
                }
            }
            panic!("unterminated string");
        }
        let end = s.find([',', '}']).unwrap_or(s.len());
        let w = s[..end].trim();
        (value_of(w), &s[end..])
    }

    fn cell_value(v: Value) -> Value {
        match v {
            Value::Text(s) if s.starts_with('#') => value_of(&s),
            other => other,
        }
    }

    #[test]
    fn golden_corpus() {
        let src = include_str!("../../../testdata/formula/datetime.toml");
        let mut cases: Vec<std::collections::HashMap<String, String>> = Vec::new();
        for line in src.lines() {
            let line = line.trim();
            if line == "[[case]]" {
                cases.push(Default::default());
            } else if let Some((k, v)) = line.split_once(" = ") {
                cases
                    .last_mut()
                    .unwrap()
                    .insert(k.to_string(), v.to_string());
            }
        }
        assert!(cases.len() >= 220, "only {} cases", cases.len());
        let mut failures = Vec::new();
        for case in &cases {
            let Value::Text(formula) = toml_value(&case["formula"]).0 else {
                panic!("formula")
            };
            let mut m = Mock::new();
            if let Some(inp) = case.get("inputs") {
                let mut rest = inp.trim().trim_start_matches('{').trim_end_matches('}');
                while !rest.trim().is_empty() {
                    let (k, v) = rest.split_once('=').unwrap();
                    let (val, r) = toml_value(v);
                    m.set(k.trim(), cell_value(val));
                    rest = r.trim_start().trim_start_matches(',');
                }
            }
            let mut p = P {
                s: formula.as_bytes(),
                i: 0,
                m: &m,
            };
            let got = p.expr();
            assert_eq!(p.peek(), 0, "trailing input in {formula}");
            let got = match got {
                Arg::Val(Value::Array(a)) => a.data[0].clone(),
                other => scalar(&CallCtx { ctx: &m }, &other),
            };
            let want = cell_value(toml_value(&case["expected"]).0);
            let tol = case.get("tol").map(|t| t.parse::<f64>().unwrap());
            let okay = match (&got, &want) {
                (Value::Number(g), Value::Number(w)) => {
                    let tol = tol.unwrap_or(1e-12 * w.abs().max(1.0));
                    (g - w).abs() <= tol
                }
                _ => got == want,
            };
            if !okay {
                failures.push(format!("{formula}: got {got:?}, want {want:?}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} failures:\n{}",
            failures.len(),
            failures.join("\n")
        );
        let _ = ArrayVal {
            rows: 0,
            cols: 0,
            data: vec![],
        };
    }
}

#[cfg(test)]
mod tests_1904 {
    use crate::testutil::*;
    use vg_core::{
        Arg, CallCtx, CellRange, CellRef, DateSystem, ErrorKind, EvalCtx, Locale, SheetId,
        SheetRange, Value,
    };

    /// Mock wrapper reporting the 1904 date system.
    struct M1904(Mock);

    impl EvalCtx for M1904 {
        fn now_serial(&self) -> f64 {
            self.0.now_serial() - 1462.0
        }
        fn date_system(&self) -> DateSystem {
            DateSystem::Y1904
        }
        fn locale(&self) -> &Locale {
            self.0.locale()
        }
        fn current(&self) -> (SheetId, CellRef) {
            self.0.current()
        }
        fn value(&self, sheet: SheetId, at: CellRef) -> Value {
            self.0.value(sheet, at)
        }
        fn scan(&self, range: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
            self.0.scan(range, f)
        }
        fn used_range(&self, sheet: SheetId) -> CellRange {
            self.0.used_range(sheet)
        }
        fn rand(&self) -> f64 {
            0.5
        }
        fn cancelled(&self) -> bool {
            false
        }
    }

    fn call(name: &str, args: &[Arg]) -> Value {
        let m = M1904(Mock::new());
        let reg = crate::default_registry();
        let spec = reg.get(name).expect("registered");
        (spec.imp)(&CallCtx { ctx: &m }, args)
    }

    #[test]
    fn date_system_1904() {
        assert_num(call("DATE", &[n(1904.0), n(1.0), n(1.0)]), 0.0);
        assert_num(
            call("DATE", &[n(2024.0), n(3.0), n(15.0)]),
            45366.0 - 1462.0,
        );
        assert_eq!(
            call("DATE", &[n(1903.0), n(12.0), n(31.0)]),
            ve(ErrorKind::Num)
        );
        assert_num(call("YEAR", &[n(0.0)]), 1904.0);
        assert_num(call("DAY", &[n(0.0)]), 1.0);
        // 1904-01-01 was a Friday.
        assert_num(call("WEEKDAY", &[n(0.0)]), 6.0);
        assert_num(call("EDATE", &[n(0.0), n(1.0)]), 31.0);
        assert_num(call("DATEVALUE", &[t("1/2/1904")]), 1.0);
        assert_eq!(call("DATEVALUE", &[t("1/2/1903")]), ve(ErrorKind::Value));
        assert_num(call("TODAY", &[]), 45366.0 - 1462.0);
        assert_num(call("DATEVALUE", &[t("5-Jul")]), 45478.0 - 1462.0);
        assert_eq!(call("YEAR", &[n(2_958_465.0 - 1461.0)]), ve(ErrorKind::Num));
        assert_num(
            call("WORKDAY", &[n(0.0), n(1.0)]),
            3.0, // Friday 1904-01-01 + 1 workday = Monday 1904-01-04
        );
    }
}
