//! Which cells a text can be found in as shown (with their number format) although their raw
//! text does not hold it. Formatting a cell costs far more than reading it, so cells that
//! cannot match are told apart by their raw digits first.
use crate::{cell, CellRules, CharSet, ShownFormats};
use vg_core::{Col, Raw, Row};

/// A text to find in what cells show.
pub(crate) struct Needle {
    /// A format of the first kind of [`ShownFormats`] may show it.
    decimal: bool,
    /// One of the second may.
    other: bool,
    /// Its digits between the first and the last that is not a zero.
    digits: Vec<u8>,
}

impl Needle {
    /// `text` is one piece of the text to find, `chars` all of its characters.
    pub fn new(text: &str, chars: CharSet, formats: ShownFormats) -> Needle {
        let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_digit).collect();
        let first = digits.iter().position(|d| *d != b'0');
        let last = digits.iter().rposition(|d| *d != b'0');
        let runs = text.split(|c: char| !c.is_ascii_digit()).map(str::len);
        Needle {
            decimal: chars.within(formats.decimal),
            other: chars.within(formats.other) && runs.max() <= Some(formats.other_run),
            digits: match (first, last) {
                (Some(a), Some(b)) => digits[a..=b].to_vec(),
                _ => Vec::new(),
            },
        }
    }

    /// Whether the cell may show the text; then what it shows is in `out`. `number` is the raw
    /// text of a numeric cell.
    pub fn shown(
        &self,
        rules: &dyn CellRules,
        (row, col): (Row, Col),
        raw: &Raw<'_>,
        number: &str,
        out: &mut String,
    ) -> bool {
        let decimal = self.decimal
            && (!matches!(raw, Raw::Number(_)) || digits_possible(&self.digits, number));
        (decimal || self.other) && rules.shown(row, col, raw, decimal, out)
    }
}

/// Whether some rounding of `number` has the digits `want` (no zero at either end) in a row.
/// Rounding cuts the digits off and adds one to the last left that is not a 9 (the 9s after it
/// turn to zeros), so all of `want` is in the number but its last digit, which may be one more.
fn digits_possible(want: &[u8], number: &str) -> bool {
    let Some((&last, head)) = want.split_last() else {
        return true;
    };
    // The digits so far, after a zero for the carry of 9.9; f64 texts have at most 325 + 17.
    let mut seen = [b'0'; 352];
    let up = last - 1;
    if head.is_empty() && last == b'1' {
        return true;
    }
    for (n, c) in (1..).zip(number.bytes().filter(u8::is_ascii_digit)) {
        if (c == last || c == up) && n >= head.len() && seen[n - head.len()..n] == *head {
            return true;
        }
        if n == seen.len() {
            return true;
        }
        seen[n] = c;
    }
    // A carry into the zero in front (99.5 as 100) is a lone 1: handled above.
    false
}

/// The raw text of a number, in `buf`.
pub(crate) fn number_text(raw: &Raw<'_>, buf: &mut String) {
    if let Raw::Number(n) = raw {
        buf.clear();
        cell::write_num(buf, *n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn digits_of_roundings() {
        for (want, number, possible) in [
            ("1234", "1234.5", true),
            ("1235", "1234.5", true),
            ("1236", "1234.5", false),
            ("1", "0.996", true),
            ("7", "1234.5", false),
            ("2", "1.9996", true),
            ("", "5", true),
            ("77777777", "0.07", false),
        ] {
            assert_eq!(digits_possible(want.as_bytes(), number), possible, "{want}");
        }
    }

    proptest! {
        /// Every piece of every rounding of a number is found possible.
        #[test]
        fn never_misses(x in prop_oneof![0f64..2.0, 0f64..1e6, 0f64..1e15, Just(9.9995), Just(0.0995)],
                        d in 0usize..8, a in 0usize..20, len in 1usize..12) {
            // Formats show at most 15 digits of a number, as Excel does; `{:.d}` shows more.
            let d = if x >= 1e8 { 0 } else { d };
            let shown: String = format!("{x:.d$}").replace('.', "");
            let a = a.min(shown.len() - 1);
            let piece = &shown[a..(a + len).min(shown.len())];
            let core = piece.trim_matches('0');
            let mut raw = String::new();
            number_text(&Raw::Number(x), &mut raw);
            prop_assert!(digits_possible(core.as_bytes(), &raw), "{core} in {shown} of {raw}");
        }
    }
}
