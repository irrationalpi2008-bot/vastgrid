//! Property tests of F4 reference toggling.
use proptest::prelude::*;
use vg_grid::toggle_reference;

fn col_letters(mut n: u32) -> String {
    let mut out = Vec::new();
    while n > 0 {
        let r = (n - 1) % 26;
        out.push((b'A' + r as u8) as char);
        n = (n - 1) / 26;
    }
    out.iter().rev().collect()
}

fn dollar(b: bool) -> &'static str {
    if b {
        "$"
    } else {
        ""
    }
}

/// A reference whose ends share one anchoring mode (the only state 4 toggles restore).
fn reference() -> impl Strategy<Value = String> {
    let sheet = prop_oneof![
        Just(String::new()),
        Just("Sheet1!".to_string()),
        Just("'My sheet'!".to_string()),
    ];
    let col = 1u32..=16_384;
    let row = 1u64..=1_000_000_000_000;
    let body = (
        0u8..4,
        col.clone(),
        row.clone(),
        col,
        row,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(kind, c1, r1, c2, r2, ca, ra, lower)| {
            let l = |c: u32| {
                let s = col_letters(c);
                if lower {
                    s.to_lowercase()
                } else {
                    s
                }
            };
            let (dc, dr) = (dollar(ca), dollar(ra));
            match kind {
                0 => format!("{dc}{}{dr}{r1}", l(c1)),
                1 => format!("{dc}{}{dr}{r1}:{dc}{}{dr}{r2}", l(c1), l(c2)),
                2 => format!("{dc}{}:{dc}{}", l(c1), l(c2)),
                _ => format!("{dr}{r1}:{dr}{r2}"),
            }
        });
    (sheet, body).prop_map(|(s, b)| format!("{s}{b}"))
}

proptest! {
    #[test]
    fn four_toggles_restore(
        prefix in prop_oneof![Just("="), Just("=SUM("), Just("=1+"), Just("=\"A1\"&")],
        suffix in prop_oneof![Just(""), Just(")"), Just("*2"), Just(", B7)")],
        r in reference(),
        pick in 0usize..1000,
    ) {
        let text = format!("{prefix}{r}{suffix}");
        let start = prefix.chars().count();
        let len = r.chars().count();
        let mut cursor = start + pick % (len + 1);
        let mut cur = text.clone();
        for i in 0..4 {
            let (next, c) = toggle_reference(&cur, cursor)
                .ok_or_else(|| TestCaseError::fail(format!("no ref in {cur:?} at {cursor}")))?;
            if i == 0 {
                prop_assert_ne!(&next, &text);
            }
            prop_assert!(next.ends_with(suffix));
            cur = next;
            cursor = c;
        }
        prop_assert_eq!(cur, text);
        prop_assert_eq!(cursor, start + len);
    }

    #[test]
    fn never_panics(text in "=[A-Za-z0-9$:!'\"(),. +]{0,24}", cursor in 0usize..30) {
        if let Some((out, c)) = toggle_reference(&text, cursor) {
            prop_assert!(c <= out.chars().count());
        }
    }
}
