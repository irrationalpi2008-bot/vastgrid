//! Property tests for the format engine, General and data entry.
use proptest::prelude::*;
use vg_core::{DateSystem, Locale};
use vg_numfmt::*;

fn cfg() -> ProptestConfig {
    ProptestConfig {
        cases: if cfg!(miri) { 4 } else { 1024 },
        ..ProptestConfig::default()
    }
}

fn fmt(code: &str, x: f64) -> Formatted {
    format_number(
        &Format::parse(code).unwrap(),
        x,
        DateSystem::Y1900,
        Locale::en_us(),
        None,
    )
}

/// Characters that make up format codes, so random codes hit the interesting paths.
fn code_strategy() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        prop_oneof![
            Just("0"),
            Just("#"),
            Just("?"),
            Just("."),
            Just(","),
            Just("%"),
            Just("E+"),
            Just("e-"),
            Just("/"),
            Just("@"),
            Just(";"),
            Just("\"x\""),
            Just("\\a"),
            Just("_)"),
            Just("*-"),
            Just("[Red]"),
            Just("[>5]"),
            Just("[<=-1]"),
            Just("[$€-407]"),
            Just("[h]"),
            Just("[mm]"),
            Just("y"),
            Just("m"),
            Just("d"),
            Just("h"),
            Just("s"),
            Just("AM/PM"),
            Just("General"),
            Just(" "),
            Just(":"),
            Just("1"),
            Just("6"),
        ],
        0..12,
    )
    .prop_map(|v| v.concat())
}

proptest! {
    #![proptest_config(cfg())]

    #[test]
    fn never_panics(code in code_strategy(), x in any::<f64>(), w in proptest::option::of(0u32..30)) {
        if let Ok(f) = Format::parse(&code) {
            let r = format_number(&f, x, DateSystem::Y1900, Locale::en_us(), w);
            if let Some(w) = w {
                prop_assert!(r.text.chars().count() <= w as usize || !r.overflow_hashes);
            }
            let _ = format_number(&f, x, DateSystem::Y1904, Locale::en_us(), w);
            let _ = format_text(&f, &code, Locale::en_us());
            let _ = f.is_date_time();
        }
        let _ = text_fn(&vg_core::Value::Number(x), &code, DateSystem::Y1900, Locale::en_us());
    }

    #[test]
    fn arbitrary_strings_never_panic(s in "\\PC{0,24}") {
        let _ = Format::parse(&s);
        let _ = parse_entry_at(&s, Locale::en_us(), DateSystem::Y1900, 2026);
        let _ = parse_date_text(&s, DateSystem::Y1900);
    }

    #[test]
    fn fixed_decimals_round_trip(x in -1e12f64..1e12) {
        let t = fmt("0.00", x).text;
        let back: f64 = t.parse().unwrap();
        prop_assert!((back - x).abs() <= 0.005 + x.abs() * 1e-14, "{x} -> {t}");
        let t2 = fmt("#,##0.00", x).text.replace(',', "");
        prop_assert_eq!(t2, t);
    }

    #[test]
    fn number_to_text_is_15_digits(x in prop_oneof![any::<f64>(), -1e6f64..1e6, -1e-3f64..1e-3]) {
        prop_assume!(x.is_finite());
        let t = number_to_text(x, Locale::en_us());
        let back: f64 = t.parse().unwrap();
        // Same value as x printed with 15 significant digits (ties aside, which are rare).
        let want: f64 = format!("{x:.14e}").parse().unwrap();
        prop_assert!(back == want || (back - want).abs() <= 1e-14 * want.abs(), "{x} -> {t}");
        let mant = t.trim_start_matches('-').split('E').next().unwrap_or("");
        prop_assert!(mant.chars().filter(char::is_ascii_digit).count() <= 15 + 5, "{x} -> {t}");
        prop_assert!(!mant.contains('.') || !mant.ends_with('0'), "{x} -> {t}");
    }

    #[test]
    fn general_fits_and_round_trips(x in prop_oneof![any::<f64>(), -1e6f64..1e6, -1.0f64..1.0]) {
        prop_assume!(x.is_finite());
        let g = format_general(x, 11);
        let digits = g.trim_start_matches('-');
        prop_assert!(digits.len() <= 11 || digits.contains("E+") && digits.len() <= 12, "{x} -> {g}");
        let back: f64 = g.parse().unwrap();
        let tol = if g.contains('E') { 5e-5 } else { 1e-9 };
        prop_assert!(
            (back - x).abs() <= tol * x.abs().max(1e-300) || (back - x).abs() < 5e-10,
            "{x} -> {g}"
        );
    }

    #[test]
    fn entry_reads_back_general(x in -1e9f64..1e9) {
        let g = format_general(x, 11);
        match parse_entry_at(&g, Locale::en_us(), DateSystem::Y1900, 2026) {
            Entry::Number(v, None) => prop_assert_eq!(v.to_string().parse::<f64>().unwrap(), g.parse::<f64>().unwrap()),
            other => prop_assert!(false, "{g} -> {other:?}"),
        }
    }

    #[test]
    fn datetime_text_round_trip(day in 61i64..2_958_465, secs in 0u32..86_400) {
        let x = day as f64 + f64::from(secs) / 86_400.0;
        let t = fmt("m/d/yyyy h:mm:ss", x).text;
        let back = parse_date_text(&t, DateSystem::Y1900).unwrap();
        prop_assert!((back - x).abs() < 1e-9, "{x} -> {t} -> {back}");
        match parse_entry_at(&t, Locale::en_us(), DateSystem::Y1900, 2026) {
            Entry::Number(v, Some(_)) => prop_assert!((v - x).abs() < 1e-9),
            other => prop_assert!(false, "{t} -> {other:?}"),
        }
    }

    #[test]
    fn percent_matches_scaled(x in -1e6f64..1e6) {
        let p = fmt("0.00%", x).text;
        let n = fmt("0.00", x * 100.0).text;
        // x*100 in binary can differ from the decimal shift in the 16th digit only.
        let a: f64 = p.trim_end_matches('%').parse().unwrap();
        let b: f64 = n.parse().unwrap();
        prop_assert!((a - b).abs() <= 0.0100001, "{p} vs {n}");
    }

    #[test]
    fn integer_thousands(x in 0u64..1_000_000_000_000) {
        let t = fmt("#,##0", x as f64).text;
        prop_assert_eq!(t.replace(',', ""), x.to_string());
        for (i, g) in t.split(',').enumerate() {
            let ok = if i == 0 { (1..=3).contains(&g.len()) } else { g.len() == 3 };
            prop_assert!(ok, "{}", t);
        }
    }
}
