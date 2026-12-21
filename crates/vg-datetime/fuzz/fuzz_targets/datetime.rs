#![no_main]
use libfuzzer_sys::fuzz_target;
use vg_datetime::*;

fuzz_target!(|data: &[u8]| {
    if data.len() < 21 {
        return;
    }
    let f = |i: usize| f64::from_le_bytes(data[i..i + 8].try_into().unwrap_or([0; 8]));
    let (x, y) = (f(0), f(8));
    let t = data[16];
    let n = i32::from_le_bytes([data[17], data[18], data[19], data[20]]);
    for sys in [DateSystem::Y1900, DateSystem::Y1904] {
        if let Some((c, _)) = serial_to_civil(x, sys) {
            if c.d > 0 {
                assert!(civil_to_serial(c, sys).is_some());
            }
        }
        assert!((1..=7).contains(&weekday(x, sys)));
        let _ = add_months(x, n, sys);
        let _ = week_num(x, t, sys);
        let _ = iso_week(x, sys);
    }
    let _ = round_time_ms(x);
    let _ = days360(x, y, t & 1 == 0);
    if let Some(v) = yearfrac(x, y, t % 6) {
        assert!(v.is_finite() && v >= 0.0);
    }
    let _ = days_in_month(n, t);
});
