//! Local date and time for Ctrl+; and Ctrl+Shift+; in Excel's en-US entry format.
//!
//! std has no time-zone support and no date crate is pinned, so the UTC offset comes from the
//! TZif database on Unix (`$TZ` naming a zoneinfo file, else `/etc/localtime`) and falls back
//! to UTC elsewhere (documented gap on Windows).

/// Broken-down local wall-clock time.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Current local time.
pub fn now() -> LocalTime {
    todo!()
}

/// Civil time for `unix_secs` shifted by `offset_secs`.
pub fn civil(_unix_secs: i64, _offset_secs: i64) -> LocalTime {
    todo!()
}

/// UTC offset in seconds at `unix_secs` from a TZif (v1/v2/v3) file's bytes; `None` if the data
/// is not TZif. Uses the footer TZ string's standard offset past the last transition only when
/// it is a fixed offset; otherwise the last transition's type.
pub fn tzif_offset(_data: &[u8], _unix_secs: i64) -> Option<i64> {
    todo!()
}

/// Excel's Ctrl+; text, `m/d/yyyy` ("12/22/2026").
pub fn date_text(_t: LocalTime) -> String {
    todo!()
}

/// Excel's Ctrl+Shift+; text, `h:mm AM/PM` ("3:07 PM").
pub fn time_text(_t: LocalTime) -> String {
    todo!()
}
