#![no_main]
use libfuzzer_sys::fuzz_target;
use vg_core::{DateSystem, Locale, Value};
use vg_numfmt::*;

fuzz_target!(|data: &[u8]| {
    if data.len() < 9 {
        return;
    }
    let x = f64::from_le_bytes(data[..8].try_into().unwrap_or([0; 8]));
    let width = u32::from(data[8] % 32);
    let Ok(code) = std::str::from_utf8(&data[9..]) else {
        return;
    };
    let loc = Locale::en_us();
    if let Ok(f) = Format::parse(code) {
        for sys in [DateSystem::Y1900, DateSystem::Y1904] {
            let r = format_number(&f, x, sys, loc, Some(width));
            assert!(!r.overflow_hashes || r.text.chars().count() == width as usize);
            let _ = format_number(&f, x, sys, loc, None);
        }
        let _ = format_text(&f, code, loc);
    }
    let _ = text_fn(&Value::Number(x), code, DateSystem::Y1900, loc);
    let _ = format_general(x, width as usize);
});
