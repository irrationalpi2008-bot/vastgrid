//! Property tests: civil <-> serial round trips over the whole supported range.
use proptest::prelude::*;
use vg_datetime::*;

fn cfg() -> ProptestConfig {
    ProptestConfig {
        cases: if cfg!(miri) { 8 } else { 2048 },
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(cfg())]

    #[test]
    fn serial_civil_round_trip(day in 0i64..=MAX_DAY) {
        let (c, t) = serial_to_civil(day as f64, DateSystem::Y1900).unwrap();
        prop_assert_eq!(t, Hms { h: 0, mi: 0, s: 0, ms: 0 });
        prop_assert_eq!(civil_to_serial(c, DateSystem::Y1900), Some(day as f64));
        prop_assert!(c.d <= days_in_month(c.y, c.m));
    }

    #[test]
    fn civil_serial_round_trip(y in 1900i32..=9999, m in 1u8..=12, d in 1u8..=31) {
        let r = civil_to_serial(Civil { y, m, d }, DateSystem::Y1900);
        if d <= days_in_month(y, m) {
            let s = r.unwrap();
            prop_assert_eq!(serial_to_civil(s, DateSystem::Y1900).unwrap().0, Civil { y, m, d });
        } else {
            prop_assert_eq!(r, None);
        }
    }

    #[test]
    fn system_1904_is_offset(day in 1462i64..=MAX_DAY) {
        let a = serial_to_civil(day as f64, DateSystem::Y1900);
        let b = serial_to_civil(day as f64 - 1462.0, DateSystem::Y1904);
        prop_assert_eq!(a, b);
    }

    #[test]
    fn consecutive_days_are_consecutive(day in 61i64..MAX_DAY) {
        let a = serial_to_civil(day as f64, DateSystem::Y1900).unwrap().0;
        let b = serial_to_civil(day as f64 + 1.0, DateSystem::Y1900).unwrap().0;
        let next = if a.d < days_in_month(a.y, a.m) {
            Civil { d: a.d + 1, ..a }
        } else if a.m < 12 {
            Civil { y: a.y, m: a.m + 1, d: 1 }
        } else {
            Civil { y: a.y + 1, m: 1, d: 1 }
        };
        prop_assert_eq!(b, next);
        prop_assert_eq!(weekday(day as f64 + 1.0, DateSystem::Y1900) % 7, (weekday(day as f64, DateSystem::Y1900) + 1) % 7);
    }

    #[test]
    fn time_is_millisecond_exact(day in 0i64..MAX_DAY, ms in 0u32..86_400_000) {
        let x = day as f64 + f64::from(ms) / 86_400_000.0;
        let (_, t) = serial_to_civil(x, DateSystem::Y1900).unwrap();
        let back = u32::from(t.h) * 3_600_000 + u32::from(t.mi) * 60_000 + u32::from(t.s) * 1000 + u32::from(t.ms);
        prop_assert_eq!(back, ms);
    }

    #[test]
    fn edate_clamps(day in 1i64..=MAX_DAY, n in -1200i32..=1200) {
        if let Some(r) = add_months(day as f64, n, DateSystem::Y1900) {
            let a = serial_to_civil(day as f64, DateSystem::Y1900).unwrap().0;
            let b = serial_to_civil(r, DateSystem::Y1900).unwrap().0;
            let months = (b.y - a.y) * 12 + i32::from(b.m) - i32::from(a.m);
            prop_assert_eq!(months, n);
            prop_assert_eq!(b.d, a.d.min(days_in_month(b.y, b.m)));
        }
    }

    #[test]
    fn no_panics(x in any::<f64>(), y in any::<f64>(), t in any::<u8>(), n in any::<i32>()) {
        vg_datetime_fuzz_like(x, y, t, n);
    }
}

/// Same body as the cargo-fuzz target; also exercised under Miri via the proptest above.
fn vg_datetime_fuzz_like(x: f64, y: f64, t: u8, n: i32) {
    for sys in [DateSystem::Y1900, DateSystem::Y1904] {
        if let Some((c, _)) = serial_to_civil(x, sys) {
            if c.d > 0 {
                assert!(civil_to_serial(c, sys).is_some());
            }
        }
        let w = weekday(x, sys);
        assert!((1..=7).contains(&w));
        let _ = add_months(x, n, sys);
        let _ = week_num(x, t, sys);
        let _ = iso_week(x, sys);
    }
    let _ = round_time_ms(x);
    let _ = days360(x, y, t & 1 == 0);
    if let Some(f) = yearfrac(x, y, t % 6) {
        assert!(f.is_finite() && f >= 0.0);
    }
    let _ = days_in_month(n, t);
    let _ = is_leap_excel(n);
}
