//! Local date and time for Ctrl+; and Ctrl+Shift+; in Excel's en-US entry format.
//!
//! std has no time-zone support and no date crate is pinned, so the UTC offset comes from the
//! TZif database on Unix (`$TZ` naming a zoneinfo file or holding a POSIX TZ rule, else
//! `/etc/localtime`) and falls back to UTC elsewhere (documented gap on Windows).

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

const DAY: i64 = 86_400;

/// Current local time.
pub fn now() -> LocalTime {
    let secs = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX / 2),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX / 2),
    };
    civil(secs, local_offset(secs))
}

/// The local UTC offset at `unix_secs`; 0 (UTC) when it cannot be determined.
#[cfg(unix)]
fn local_offset(unix_secs: i64) -> i64 {
    let tz = std::env::var("TZ").ok();
    offset_for_tz_env(tz.as_deref(), unix_secs, |p| std::fs::read(p).ok()).unwrap_or(0)
}

/// The local UTC offset at `unix_secs`: always UTC off Unix (no time-zone source without a
/// date crate).
#[cfg(not(unix))]
fn local_offset(_unix_secs: i64) -> i64 {
    0
}

/// Resolves the offset the way libc does for a `$TZ` value (`None` = unset), reading zoneinfo
/// files through `read`.
#[cfg_attr(not(unix), allow(dead_code))]
fn offset_for_tz_env(
    tz: Option<&str>,
    unix_secs: i64,
    read: impl Fn(&std::path::Path) -> Option<Vec<u8>>,
) -> Option<i64> {
    use std::path::Path;
    const ZONEINFO: &str = "/usr/share/zoneinfo";
    let from_file = |p: &Path| read(p).and_then(|data| tzif_offset(&data, unix_secs));
    let Some(tz) = tz else {
        return from_file(Path::new("/etc/localtime"));
    };
    let (name, explicit_file) = match tz.strip_prefix(':') {
        Some(rest) => (rest, true),
        None => (tz, false),
    };
    if name.is_empty() {
        return Some(0);
    }
    if !name.split('/').any(|part| part == "..") {
        let path = if name.starts_with('/') {
            Path::new(name).to_path_buf()
        } else {
            Path::new(ZONEINFO).join(name)
        };
        if let Some(off) = from_file(&path) {
            return Some(off);
        }
    }
    if explicit_file {
        return None;
    }
    PosixTz::parse(name).map(|rule| rule.offset_at(unix_secs))
}

/// Civil time for `unix_secs` shifted by `offset_secs`.
pub fn civil(unix_secs: i64, offset_secs: i64) -> LocalTime {
    let t = unix_secs.saturating_add(offset_secs);
    let days = t.div_euclid(DAY);
    let secs = t.rem_euclid(DAY);
    let (year, month, day) = civil_from_days(days);
    LocalTime {
        year: year.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        month,
        day,
        hour: (secs / 3600) as u8,
        minute: (secs / 60 % 60) as u8,
        second: (secs % 60) as u8,
    }
}

/// Howard Hinnant's `civil_from_days`: proleptic Gregorian date of a day count since
/// 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Howard Hinnant's `days_from_civil`: day count since 1970-01-01 of a Gregorian date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn month_len(y: i64, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// UTC offset in seconds at `unix_secs` from a TZif (v1/v2/v3) file's bytes; `None` if the data
/// is not TZif.
///
/// Uses the 64-bit block of v2+ files. Before the first transition the first standard-time
/// type applies; after the last one the footer's POSIX TZ rule (with DST switches) when
/// present, else the last transition's type.
pub fn tzif_offset(data: &[u8], unix_secs: i64) -> Option<i64> {
    let v1 = TzifHeader::parse(data)?;
    let (block, header, time_size) = if v1.version >= b'2' {
        let rest = data.get(44 + v1.block_len(4)?..)?;
        let v2 = TzifHeader::parse(rest)?;
        (rest.get(44..)?, v2, 8)
    } else {
        (data.get(44..)?, v1, 4)
    };
    let h = header;
    let times_len = h.timecnt.checked_mul(time_size)?;
    let idx_start = times_len;
    let types_start = idx_start.checked_add(h.timecnt)?;
    let types_len = h.typecnt.checked_mul(6)?;
    let block_len = h.block_len(time_size)?;
    if block.len() < block_len || h.typecnt == 0 {
        return None;
    }
    let time_at = |i: usize| -> i64 {
        let b = &block[i * time_size..(i + 1) * time_size];
        if time_size == 8 {
            i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        } else {
            i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        }
    };
    let ttinfo = |ty: usize| -> Option<(i64, bool)> {
        if ty >= h.typecnt {
            return None;
        }
        let b = &block[types_start + ty * 6..types_start + ty * 6 + 6];
        Some((
            i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])),
            b[4] != 0,
        ))
    };
    debug_assert!(types_start + types_len <= block_len);
    let footer = if time_size == 8 {
        parse_footer(&block[block_len..])
    } else {
        None
    };
    // Number of transitions at or before `unix_secs`.
    let n = (0..h.timecnt)
        .rev()
        .find(|&i| time_at(i) <= unix_secs)
        .map_or(0, |i| i + 1);
    if n == 0 {
        if h.timecnt == 0 {
            if let Some(rule) = &footer {
                return Some(rule.offset_at(unix_secs));
            }
        }
        let first_std = (0..h.typecnt).find(|&ty| matches!(ttinfo(ty), Some((_, false))));
        return ttinfo(first_std.unwrap_or(0)).map(|(off, _)| off);
    }
    if n == h.timecnt {
        if let Some(rule) = &footer {
            return Some(rule.offset_at(unix_secs));
        }
    }
    let ty = usize::from(block[idx_start + n - 1]);
    ttinfo(ty).map(|(off, _)| off)
}

/// The counts of a TZif header.
#[derive(Copy, Clone, Debug)]
struct TzifHeader {
    version: u8,
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

impl TzifHeader {
    fn parse(data: &[u8]) -> Option<Self> {
        if data.get(..4)? != b"TZif" {
            return None;
        }
        let count = |i: usize| -> Option<usize> {
            let b = data.get(20 + 4 * i..24 + 4 * i)?;
            usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok()
        };
        Some(TzifHeader {
            version: *data.get(4)?,
            isutcnt: count(0)?,
            isstdcnt: count(1)?,
            leapcnt: count(2)?,
            timecnt: count(3)?,
            typecnt: count(4)?,
            charcnt: count(5)?,
        })
    }

    /// Byte length of the data block after this header, for `time_size`-byte times.
    fn block_len(&self, time_size: usize) -> Option<usize> {
        let mut n = self.timecnt.checked_mul(time_size + 1)?;
        n = n.checked_add(self.typecnt.checked_mul(6)?)?;
        n = n.checked_add(self.charcnt)?;
        n = n.checked_add(self.leapcnt.checked_mul(time_size + 4)?)?;
        n = n.checked_add(self.isstdcnt)?;
        n.checked_add(self.isutcnt)
    }
}

/// The POSIX TZ rule in a TZif footer (`\n<rule>\n`), if any.
fn parse_footer(bytes: &[u8]) -> Option<PosixTz> {
    let rest = bytes.strip_prefix(b"\n")?;
    let end = rest.iter().position(|&b| b == b'\n')?;
    PosixTz::parse(std::str::from_utf8(&rest[..end]).ok()?)
}

/// A POSIX TZ rule (`STDoff[DST[off][,start[/time],end[/time]]]`), offsets as seconds east of
/// UTC.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PosixTz {
    std_off: i64,
    dst: Option<DstRule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DstRule {
    off: i64,
    start: (RuleDate, i64),
    end: (RuleDate, i64),
}

/// The date part of a POSIX DST switch rule.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum RuleDate {
    /// `Jn`: day 1..=365, February 29 never counted.
    Julian1(u32),
    /// `n`: day 0..=365, counting February 29.
    Julian0(u32),
    /// `Mm.w.d`: weekday `d` (0 = Sunday) of week `w` (5 = last) of month `m`.
    Month { m: u32, w: u32, d: u32 },
}

impl PosixTz {
    fn parse(s: &str) -> Option<Self> {
        let mut p = Cursor {
            s: s.as_bytes(),
            i: 0,
        };
        p.name()?;
        let std_off = -p.hms(true)?;
        if p.done() {
            return Some(PosixTz { std_off, dst: None });
        }
        p.name()?;
        let off = if p.peek().is_some_and(|c| c != b',') {
            -p.hms(true)?
        } else {
            std_off + 3600
        };
        let (start, end) = if p.done() {
            // POSIX leaves the default rule to the implementation; glibc uses the US rule.
            (
                (RuleDate::Month { m: 3, w: 2, d: 0 }, 7200),
                (RuleDate::Month { m: 11, w: 1, d: 0 }, 7200),
            )
        } else {
            p.expect(b',')?;
            let start = p.rule()?;
            p.expect(b',')?;
            let end = p.rule()?;
            (start, end)
        };
        if !p.done() {
            return None;
        }
        Some(PosixTz {
            std_off,
            dst: Some(DstRule { off, start, end }),
        })
    }

    /// UTC offset at `unix_secs`.
    fn offset_at(&self, unix_secs: i64) -> i64 {
        let Some(dst) = &self.dst else {
            return self.std_off;
        };
        let year = civil_from_days((unix_secs + self.std_off).div_euclid(DAY)).0;
        // The start switch is given in standard local time, the end in daylight local time.
        let start = rule_instant(year, dst.start) - self.std_off;
        let end = rule_instant(year, dst.end) - dst.off;
        let in_dst = if start < end {
            start <= unix_secs && unix_secs < end
        } else {
            // Southern hemisphere: DST spans the new year.
            !(end <= unix_secs && unix_secs < start)
        };
        if in_dst {
            dst.off
        } else {
            self.std_off
        }
    }
}

/// Local seconds since the epoch at which a switch rule fires in `year`.
fn rule_instant(year: i64, (date, time): (RuleDate, i64)) -> i64 {
    let jan1 = days_from_civil(year, 1, 1);
    let day = match date {
        RuleDate::Julian1(n) => {
            let n = i64::from(n);
            jan1 + n - 1 + i64::from(is_leap(year) && n >= 60)
        }
        RuleDate::Julian0(n) => jan1 + i64::from(n),
        RuleDate::Month { m, w, d } => {
            let first = days_from_civil(year, m, 1);
            // 1970-01-01 was a Thursday (4).
            let wd = (first + 4).rem_euclid(7);
            let mut dom = 1 + (i64::from(d) - wd).rem_euclid(7) + 7 * (i64::from(w) - 1);
            while dom > i64::from(month_len(year, m)) {
                dom -= 7;
            }
            first + dom - 1
        }
    };
    day * DAY + time
}

/// Byte cursor for the POSIX TZ grammar.
struct Cursor<'a> {
    s: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn done(&self) -> bool {
        self.i >= self.s.len()
    }

    fn expect(&mut self, c: u8) -> Option<()> {
        (self.peek()? == c).then(|| self.i += 1)
    }

    /// A zone abbreviation: 3+ letters, or `<...>` quoted (may hold digits and signs).
    fn name(&mut self) -> Option<()> {
        if self.peek()? == b'<' {
            let close = self.s[self.i..].iter().position(|&c| c == b'>')?;
            self.i += close + 1;
            return (close >= 4).then_some(());
        }
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        (self.i - start >= 3).then_some(())
    }

    fn number(&mut self) -> Option<i64> {
        let start = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) && self.i - start < 6 {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i])
            .ok()?
            .parse()
            .ok()
    }

    /// `[+-]h[h][:mm[:ss]]` in seconds (hours up to 167 as TZif v3 allows).
    fn hms(&mut self, signed: bool) -> Option<i64> {
        let mut sign = 1;
        if signed || self.peek().is_some_and(|c| c == b'-' || c == b'+') {
            match self.peek() {
                Some(b'-') => {
                    sign = -1;
                    self.i += 1;
                }
                Some(b'+') => self.i += 1,
                _ => {}
            }
        }
        let h = self.number()?;
        let mut secs = h * 3600;
        if self.peek() == Some(b':') {
            self.i += 1;
            secs += self.number()? * 60;
            if self.peek() == Some(b':') {
                self.i += 1;
                secs += self.number()?;
            }
        }
        (h <= 167).then_some(sign * secs)
    }

    /// `date[/time]` of a DST switch; the time defaults to 02:00.
    fn rule(&mut self) -> Option<(RuleDate, i64)> {
        let date = match self.peek()? {
            b'M' => {
                self.i += 1;
                let m = u32::try_from(self.number()?).ok()?;
                self.expect(b'.')?;
                let w = u32::try_from(self.number()?).ok()?;
                self.expect(b'.')?;
                let d = u32::try_from(self.number()?).ok()?;
                if !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
                    return None;
                }
                RuleDate::Month { m, w, d }
            }
            b'J' => {
                self.i += 1;
                let n = u32::try_from(self.number()?).ok()?;
                if !(1..=365).contains(&n) {
                    return None;
                }
                RuleDate::Julian1(n)
            }
            _ => {
                let n = u32::try_from(self.number()?).ok()?;
                if n > 365 {
                    return None;
                }
                RuleDate::Julian0(n)
            }
        };
        let time = if self.peek() == Some(b'/') {
            self.i += 1;
            self.hms(false)?
        } else {
            7200
        };
        Some((date, time))
    }
}

/// Excel's Ctrl+; text, `m/d/yyyy` ("12/22/2026").
pub fn date_text(t: LocalTime) -> String {
    format!("{}/{}/{}", t.month, t.day, t.year)
}

/// Excel's Ctrl+Shift+; text, `h:mm AM/PM` ("3:07 PM").
pub fn time_text(t: LocalTime) -> String {
    let h = match t.hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if t.hour < 12 { "AM" } else { "PM" };
    format!("{h}:{:02} {ampm}", t.minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lt(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> LocalTime {
        LocalTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    /// Unix seconds of a UTC civil time.
    fn utc(y: i64, mo: u32, d: u32, h: i64, mi: i64) -> i64 {
        days_from_civil(y, mo, d) * DAY + h * 3600 + mi * 60
    }

    #[test]
    fn civil_known_instants() {
        assert_eq!(civil(0, 0), lt(1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(-1, 0), lt(1969, 12, 31, 23, 59, 59));
        assert_eq!(civil(951_782_400, 0), lt(2000, 2, 29, 0, 0, 0));
        assert_eq!(civil(1_798_761_600 - 1, 0), lt(2026, 12, 31, 23, 59, 59));
        assert_eq!(civil(253_402_300_799, 0), lt(9999, 12, 31, 23, 59, 59));
        assert_eq!(civil(4_102_444_800, 0), lt(2100, 1, 1, 0, 0, 0));
        assert_eq!(civil(-2_208_988_800, 0), lt(1900, 1, 1, 0, 0, 0));
        // Offsets cross day boundaries in both directions.
        assert_eq!(civil(0, -3600), lt(1969, 12, 31, 23, 0, 0));
        assert_eq!(civil(86_399, 19_800), lt(1970, 1, 2, 5, 29, 59));
        // Extreme inputs do not panic.
        let _ = civil(i64::MAX, i64::MAX);
        let _ = civil(i64::MIN, -1);
    }

    #[test]
    fn days_round_trip() {
        for days in (-800_000..800_000).step_by(997) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, u32::from(m), u32::from(d)), days);
        }
    }

    #[test]
    fn text_formats() {
        assert_eq!(date_text(lt(2026, 12, 22, 15, 7, 0)), "12/22/2026");
        assert_eq!(date_text(lt(2027, 1, 5, 0, 0, 0)), "1/5/2027");
        assert_eq!(time_text(lt(2026, 12, 22, 15, 7, 0)), "3:07 PM");
        assert_eq!(time_text(lt(2026, 12, 22, 0, 0, 0)), "12:00 AM");
        assert_eq!(time_text(lt(2026, 12, 22, 12, 30, 0)), "12:30 PM");
        assert_eq!(time_text(lt(2026, 12, 22, 9, 5, 59)), "9:05 AM");
        assert_eq!(time_text(lt(2026, 12, 22, 23, 59, 0)), "11:59 PM");
    }

    #[test]
    fn posix_us_eastern() {
        let tz = PosixTz::parse("EST5EDT,M3.2.0,M11.1.0").expect("parse");
        // 2026: DST from Sunday March 8, 2:00 EST (07:00 UTC) to Sunday Nov 1, 2:00 EDT
        // (06:00 UTC).
        assert_eq!(tz.offset_at(utc(2026, 3, 8, 6, 59)), -5 * 3600);
        assert_eq!(tz.offset_at(utc(2026, 3, 8, 7, 0)), -4 * 3600);
        assert_eq!(tz.offset_at(utc(2026, 7, 1, 12, 0)), -4 * 3600);
        assert_eq!(tz.offset_at(utc(2026, 11, 1, 5, 59)), -4 * 3600);
        assert_eq!(tz.offset_at(utc(2026, 11, 1, 6, 0)), -5 * 3600);
        assert_eq!(tz.offset_at(utc(2026, 12, 22, 12, 0)), -5 * 3600);
        // No explicit rule: US default.
        assert_eq!(PosixTz::parse("EST5EDT"), Some(tz.clone()));
        // Explicit times and DST offset.
        let explicit = PosixTz::parse("EST+5EDT4,M3.2.0/2:00:00,M11.1.0/2").expect("parse");
        assert_eq!(explicit, tz);
    }

    #[test]
    fn posix_central_europe() {
        let tz = PosixTz::parse("CET-1CEST,M3.5.0,M10.5.0/3").expect("parse");
        // 2026: last Sunday of March is the 29th (01:00 UTC), of October the 25th (01:00 UTC).
        assert_eq!(tz.offset_at(utc(2026, 3, 29, 0, 59)), 3600);
        assert_eq!(tz.offset_at(utc(2026, 3, 29, 1, 0)), 7200);
        assert_eq!(tz.offset_at(utc(2026, 10, 25, 0, 59)), 7200);
        assert_eq!(tz.offset_at(utc(2026, 10, 25, 1, 0)), 3600);
        assert_eq!(tz.offset_at(utc(2026, 1, 1, 0, 0)), 3600);
    }

    #[test]
    fn posix_fixed_and_southern() {
        let ist = PosixTz::parse("<+0530>-5:30").expect("parse");
        assert_eq!(ist.offset_at(0), 19_800);
        assert_eq!(ist.offset_at(utc(2026, 6, 1, 0, 0)), 19_800);
        assert_eq!(PosixTz::parse("UTC0").map(|t| t.offset_at(0)), Some(0));
        assert_eq!(
            PosixTz::parse("<-03>3").map(|t| t.offset_at(0)),
            Some(-3 * 3600)
        );
        // Sydney: DST from first Sunday of October to first Sunday of April.
        let syd = PosixTz::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").expect("parse");
        assert_eq!(syd.offset_at(utc(2026, 1, 15, 0, 0)), 11 * 3600);
        assert_eq!(syd.offset_at(utc(2026, 6, 15, 0, 0)), 10 * 3600);
        // 2026-04-05 03:00 AEDT = 04-04 16:00 UTC.
        assert_eq!(syd.offset_at(utc(2026, 4, 4, 15, 59)), 11 * 3600);
        assert_eq!(syd.offset_at(utc(2026, 4, 4, 16, 0)), 10 * 3600);
        // 2026-10-04 02:00 AEST = 10-03 16:00 UTC.
        assert_eq!(syd.offset_at(utc(2026, 10, 3, 15, 59)), 10 * 3600);
        assert_eq!(syd.offset_at(utc(2026, 10, 3, 16, 0)), 11 * 3600);
        // Julian forms: J60 is March 1 in any year; 59 is Feb 29 in a leap year.
        let j = PosixTz::parse("AAA0BBB,J60/0,300/0").expect("parse");
        assert_eq!(j.offset_at(utc(2028, 2, 29, 23, 59)), 0);
        assert_eq!(j.offset_at(utc(2028, 3, 1, 0, 0)), 3600);
        assert_eq!(
            rule_instant(2028, (RuleDate::Julian0(59), 0)),
            utc(2028, 2, 29, 0, 0)
        );
        // Malformed rules.
        for bad in [
            "",
            "EST",
            "E5",
            "EST5EDT,M13.1.0,M11.1.0",
            "EST5EDT,M3.2.0",
            "EST5x",
        ] {
            assert_eq!(PosixTz::parse(bad), None, "{bad}");
        }
    }

    /// A TZif header with the given transition and type counts (4 bytes of abbreviations).
    fn tzif_header(out: &mut Vec<u8>, version: u8, timecnt: usize, typecnt: usize) {
        out.extend_from_slice(b"TZif");
        out.push(version);
        out.extend_from_slice(&[0; 15]);
        for n in [0, 0, 0, timecnt, typecnt, 4] {
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }

    /// A TZif data block with 32-bit (`wide` false) or 64-bit transition times.
    fn tzif_block(out: &mut Vec<u8>, transitions: &[(i64, u8)], types: &[(i32, bool)], wide: bool) {
        for &(t, _) in transitions {
            if wide {
                out.extend_from_slice(&t.to_be_bytes());
            } else {
                out.extend_from_slice(&(t as i32).to_be_bytes());
            }
        }
        for &(_, ty) in transitions {
            out.push(ty);
        }
        for &(off, dst) in types {
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&[u8::from(dst), 0]);
        }
        out.extend_from_slice(b"XXX\0");
    }

    /// A TZif v2 file: a v1 block whose offsets are poisoned (a reader that uses it fails the
    /// tests), the real 64-bit block, and `footer`.
    fn tzif_v2(transitions: &[(i64, u8)], types: &[(i32, bool)], footer: &str) -> Vec<u8> {
        let poisoned: Vec<(i32, bool)> = types.iter().map(|&(_, d)| (12_345, d)).collect();
        let mut out = Vec::new();
        tzif_header(&mut out, b'2', transitions.len(), types.len());
        tzif_block(&mut out, transitions, &poisoned, false);
        tzif_header(&mut out, b'2', transitions.len(), types.len());
        tzif_block(&mut out, transitions, types, true);
        out.push(b'\n');
        out.extend_from_slice(footer.as_bytes());
        out.push(b'\n');
        out
    }

    #[test]
    fn tzif_v2_transitions_and_footer() {
        // Types: 0 = LMT (odd offset, standard), 1 = EDT, 2 = EST.
        let t1 = utc(2025, 3, 9, 7, 0);
        let t2 = utc(2025, 11, 2, 6, 0);
        let data = tzif_v2(
            &[(t1, 1), (t2, 2)],
            &[(-17_762, false), (-4 * 3600, true), (-5 * 3600, false)],
            "EST5EDT,M3.2.0,M11.1.0",
        );
        // Before the first transition: first standard type.
        assert_eq!(tzif_offset(&data, t1 - 1), Some(-17_762));
        assert_eq!(tzif_offset(&data, t1), Some(-4 * 3600));
        assert_eq!(tzif_offset(&data, t2 - 1), Some(-4 * 3600));
        // At/after the last transition: the footer rule, including future DST.
        assert_eq!(tzif_offset(&data, t2), Some(-5 * 3600));
        assert_eq!(tzif_offset(&data, utc(2026, 7, 1, 0, 0)), Some(-4 * 3600));
        assert_eq!(tzif_offset(&data, utc(2026, 12, 22, 0, 0)), Some(-5 * 3600));
        // Without a footer the last transition's type holds.
        let bare = tzif_v2(
            &[(t1, 1), (t2, 2)],
            &[(-17_762, false), (-4 * 3600, true), (-5 * 3600, false)],
            "",
        );
        assert_eq!(tzif_offset(&bare, utc(2026, 7, 1, 0, 0)), Some(-5 * 3600));
        // No transitions: footer, else type 0.
        let fixed = tzif_v2(&[], &[(19_800, false)], "<+0530>-5:30");
        assert_eq!(tzif_offset(&fixed, 0), Some(19_800));
        let first_dst = tzif_v2(&[], &[(3600, true), (0, false)], "");
        assert_eq!(tzif_offset(&first_dst, 0), Some(0));
    }

    #[test]
    fn tzif_v1_and_garbage() {
        let mut v1 = Vec::new();
        tzif_header(&mut v1, 0, 1, 2);
        tzif_block(
            &mut v1,
            &[(1_000, 1)],
            &[(3600, false), (7200, true)],
            false,
        );
        assert_eq!(tzif_offset(&v1, 999), Some(3600));
        assert_eq!(tzif_offset(&v1, 1_000), Some(7200));
        assert_eq!(tzif_offset(&v1, i64::MAX), Some(7200));
        // Truncated or foreign data.
        for cut in 0..v1.len() {
            assert_eq!(tzif_offset(&v1[..cut], 0), None, "cut {cut}");
        }
        assert_eq!(
            tzif_offset(b"not a tzif file at all, really not at all......", 0),
            None
        );
        // Out-of-range type index.
        let mut bad = v1.clone();
        bad[44 + 4] = 9;
        assert_eq!(tzif_offset(&bad, 2_000), None);
    }

    #[test]
    fn tz_env_resolution() {
        let ny = tzif_v2(&[], &[(-5 * 3600, false)], "EST5EDT,M3.2.0,M11.1.0");
        let read = |p: &std::path::Path| -> Option<Vec<u8>> {
            let s = p.to_string_lossy().replace('\\', "/");
            (s == "/usr/share/zoneinfo/America/New_York"
                || s == "/etc/localtime"
                || s == "/custom/zone")
                .then(|| ny.clone())
        };
        let summer = utc(2026, 7, 1, 12, 0);
        assert_eq!(offset_for_tz_env(None, summer, read), Some(-4 * 3600));
        assert_eq!(
            offset_for_tz_env(Some("America/New_York"), summer, read),
            Some(-4 * 3600)
        );
        assert_eq!(
            offset_for_tz_env(Some(":America/New_York"), summer, read),
            Some(-4 * 3600)
        );
        assert_eq!(
            offset_for_tz_env(Some(":/custom/zone"), 0, read),
            Some(-5 * 3600)
        );
        assert_eq!(offset_for_tz_env(Some(""), 0, read), Some(0));
        assert_eq!(
            offset_for_tz_env(Some("CET-1CEST,M3.5.0,M10.5.0/3"), summer, read),
            Some(7200)
        );
        assert_eq!(offset_for_tz_env(Some(":Nowhere/Zone"), 0, read), None);
        assert_eq!(offset_for_tz_env(Some("../etc/passwd"), 0, read), None);
        assert_eq!(offset_for_tz_env(None, 0, |_| None), None);
    }

    /// Cross-checks against the machine's zoneinfo when it has one (skipped elsewhere).
    #[test]
    fn system_new_york_if_present() {
        let Ok(data) = std::fs::read("/usr/share/zoneinfo/America/New_York") else {
            return;
        };
        assert_eq!(tzif_offset(&data, utc(2026, 7, 4, 16, 0)), Some(-4 * 3600));
        assert_eq!(
            tzif_offset(&data, utc(2026, 12, 22, 16, 0)),
            Some(-5 * 3600)
        );
        assert_eq!(tzif_offset(&data, utc(2040, 7, 4, 16, 0)), Some(-4 * 3600));
        assert_eq!(tzif_offset(&data, utc(1999, 1, 1, 0, 0)), Some(-5 * 3600));
        assert_eq!(tzif_offset(&data, utc(2026, 3, 8, 6, 59)), Some(-5 * 3600));
        assert_eq!(tzif_offset(&data, utc(2026, 3, 8, 7, 0)), Some(-4 * 3600));
    }

    #[test]
    fn now_is_sane() {
        let t = now();
        assert!(t.year >= 2024);
        assert!((1..=12).contains(&t.month) && (1..=31).contains(&t.day));
        assert!(t.hour < 24 && t.minute < 60 && t.second < 60);
    }
}
