//! Excel date/time serial arithmetic. Zero dependencies, pure, fuzzable. Owned by WP3.
//!
//! Rules (all golden-tested): 1900 system treats 1900 as a leap year (serial 60 = "1900-02-29",
//! serials 1..=59 are offset by one vs the proleptic calendar, serial 0 = "1900-01-00"); from
//! serial 61 the date is 1899-12-30 + n. 1904 system = 1900 serial - 1462. Time is the fractional
//! part, rounded to the nearest millisecond. Valid range 1900-01-01 ..= 9999-12-31.
#![allow(unused_variables)]

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateSystem {
    #[default]
    Y1900,
    Y1904,
}

/// 9999-12-31 23:59:59.999 in the 1900 system.
pub const MAX_SERIAL: f64 = 2_958_465.999_999_99;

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

/// None when out of range. Serial 60 yields 1900-02-29, serial 0 yields y=1900,m=1,d=0.
pub fn serial_to_civil(serial: f64, sys: DateSystem) -> Option<(Civil, Hms)> {
    todo!()
}
/// (1900,2,29) is accepted and maps to 60. Month/day overflow is NOT handled here (DATE() in vg-fn does that).
pub fn civil_to_serial(c: Civil, sys: DateSystem) -> Option<f64> {
    todo!()
}
/// 1=Sunday..7=Saturday, replicating Excel's shifted weekdays for serials below 61.
pub fn weekday(serial: f64, sys: DateSystem) -> u8 {
    todo!()
}
/// Excel rounds to the nearest millisecond before extracting H/M/S and when displaying.
pub fn round_time_ms(serial: f64) -> f64 {
    todo!()
}
/// 1900 counts as a leap year.
pub fn is_leap_excel(y: i32) -> bool {
    todo!()
}
pub fn days_in_month(y: i32, m: u8) -> u8 {
    todo!()
}
/// EDATE semantics: day is clamped to the target month length.
pub fn add_months(serial: f64, n: i32, sys: DateSystem) -> Option<f64> {
    todo!()
}
/// WEEKNUM return types 1, 2, 11..=17, 21.
pub fn week_num(serial: f64, return_type: u8, sys: DateSystem) -> Option<u32> {
    todo!()
}
pub fn iso_week(serial: f64, sys: DateSystem) -> Option<u32> {
    todo!()
}
/// DAYS360; `us` = NASD method when true, European when false.
pub fn days360(a: f64, b: f64, us: bool) -> f64 {
    todo!()
}
/// YEARFRAC bases 0..=4.
pub fn yearfrac(a: f64, b: f64, basis: u8) -> Option<f64> {
    todo!()
}
