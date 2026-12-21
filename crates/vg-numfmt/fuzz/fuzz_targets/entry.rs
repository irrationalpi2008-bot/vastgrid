#![no_main]
use libfuzzer_sys::fuzz_target;
use vg_core::{DateSystem, Locale};
use vg_numfmt::*;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let loc = Locale::en_us();
    if let Entry::Number(v, _) = parse_entry_at(s, loc, DateSystem::Y1900, 2026) {
        assert!(v.is_finite());
    }
    let _ = parse_date_text(s, DateSystem::Y1904);
    let _ = vg_core::coerce::parse_number_text(s, loc);
});
