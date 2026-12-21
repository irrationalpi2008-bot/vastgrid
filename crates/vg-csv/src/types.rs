//! Strict, Excel-like cell type guessing used for column hints and header detection.
//! Nothing here converts data: it only classifies text.
use vg_core::ColType;

/// Classifies one cell's text: Empty, Number, Date (dates and times), Bool or Text.
pub fn classify(s: &str) -> ColType {
    let t = s.trim_matches(' ');
    if t.is_empty() {
        return if s.is_empty() {
            ColType::Empty
        } else {
            ColType::Text
        };
    }
    if is_number(t) {
        ColType::Number
    } else if t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false") {
        ColType::Bool
    } else if is_date(t) {
        ColType::Date
    } else {
        ColType::Text
    }
}

/// Excel-like numeric literal: `[+-]` digits with optional `,` thousands groups, optional
/// fraction, optional exponent, optional trailing `%`. Leading-zero integers (`007`) and more
/// than 15 significant digits are text (Excel would lose them).
pub fn is_number(t: &str) -> bool {
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    let mut int_digits = 0usize;
    let mut grouped = false;
    let mut group_len = 0usize;
    while i < b.len() {
        match b[i] {
            b'0'..=b'9' => {
                int_digits += 1;
                group_len += 1;
            }
            b',' => {
                // First group 1-3 digits, later groups exactly 3.
                if int_digits == 0 || (grouped && group_len != 3) || (!grouped && group_len > 3) {
                    return false;
                }
                grouped = true;
                group_len = 0;
            }
            _ => break,
        }
        i += 1;
    }
    if grouped && group_len != 3 {
        return false;
    }
    let int_part = &b[int_start..i];
    let mut frac_digits = 0usize;
    let mut frac_sig_start = None;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            if b[i] != b'0' && frac_sig_start.is_none() {
                frac_sig_start = Some(frac_digits);
            }
            frac_digits += 1;
            i += 1;
        }
    }
    if int_digits + frac_digits == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let es = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == es || i - es > 3 {
            return false;
        }
    }
    if i < b.len() && b[i] == b'%' {
        i += 1;
    }
    if i != b.len() {
        return false;
    }
    // Leading zero on a multi-digit integer part: an identifier such as a ZIP code.
    if int_digits > 1 && int_part.first() == Some(&b'0') {
        return false;
    }
    let int_sig = int_part
        .iter()
        .filter(|c| c.is_ascii_digit())
        .skip_while(|&&c| c == b'0')
        .count();
    let sig = if int_sig > 0 {
        int_sig + frac_digits
    } else {
        frac_sig_start.map_or(0, |s| frac_digits - s)
    };
    sig <= 15
}

fn digits(b: &[u8], i: &mut usize, min: usize, max: usize) -> Option<u32> {
    let s = *i;
    let mut v: u32 = 0;
    while *i < b.len() && *i - s < max && b[*i].is_ascii_digit() {
        v = v * 10 + (b[*i] - b'0') as u32;
        *i += 1;
    }
    (*i - s >= min).then_some(v)
}

fn valid_ymd(y: u32, m: u32, d: u32) -> bool {
    if !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    d <= dim[(m - 1) as usize]
}

/// `H:MM[:SS[.fff]][ AM|PM]` starting at `i`; must consume the rest of the input.
fn time_rest(b: &[u8], mut i: usize) -> bool {
    let Some(h) = digits(b, &mut i, 1, 2) else {
        return false;
    };
    if i >= b.len() || b[i] != b':' {
        return false;
    }
    i += 1;
    let Some(m) = digits(b, &mut i, 2, 2) else {
        return false;
    };
    if m > 59 {
        return false;
    }
    if i < b.len() && b[i] == b':' {
        i += 1;
        match digits(b, &mut i, 2, 2) {
            Some(s) if s <= 59 => {}
            _ => return false,
        }
        if i < b.len() && b[i] == b'.' {
            i += 1;
            if digits(b, &mut i, 1, 9).is_none() {
                return false;
            }
        }
    }
    let rest = &b[i..];
    let ampm = rest.trim_ascii_start();
    if ampm.is_empty() {
        return h <= 23;
    }
    (ampm.eq_ignore_ascii_case(b"am") || ampm.eq_ignore_ascii_case(b"pm")) && (1..=12).contains(&h)
}

/// ISO `YYYY-MM-DD[( |T)time]`, US `M/D/YYYY` / `M/D/YY` with optional time, or a bare time.
pub fn is_date(t: &str) -> bool {
    let b = t.as_bytes();
    let mut i = 0;
    let Some(first) = digits(b, &mut i, 1, 4) else {
        return false;
    };
    if i >= b.len() {
        return false;
    }
    let (ok, rest) = match b[i] {
        b'-' if i == 4 => {
            i += 1;
            let m = digits(b, &mut i, 1, 2);
            if i >= b.len() || b[i] != b'-' {
                return false;
            }
            i += 1;
            let d = digits(b, &mut i, 1, 2);
            match (m, d) {
                (Some(m), Some(d)) => (valid_ymd(first, m, d), i),
                _ => return false,
            }
        }
        b'/' if i <= 2 => {
            i += 1;
            let d = digits(b, &mut i, 1, 2);
            if i >= b.len() || b[i] != b'/' {
                return false;
            }
            i += 1;
            let ys = i;
            let y = digits(b, &mut i, 2, 4);
            if i - ys == 3 {
                return false;
            }
            match (d, y) {
                (Some(d), Some(y)) => {
                    let y = if y < 100 { 2000 + y } else { y };
                    (valid_ymd(y, first, d), i)
                }
                _ => return false,
            }
        }
        b':' if i <= 2 => return time_rest(b, 0),
        _ => return false,
    };
    if !ok {
        return false;
    }
    if rest == b.len() {
        return true;
    }
    if b[rest] == b' ' || b[rest] == b'T' {
        return time_rest(b, rest + 1);
    }
    false
}

/// Folds per-cell types of one column into a column type.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TypeAcc(Option<ColType>);

impl TypeAcc {
    pub fn add(&mut self, t: ColType) {
        if t == ColType::Empty {
            return;
        }
        self.0 = match self.0 {
            None => Some(t),
            Some(p) if p == t => Some(p),
            Some(_) => Some(ColType::Mixed),
        };
    }
    pub fn get(self) -> ColType {
        self.0.unwrap_or(ColType::Empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for s in [
            "0",
            "1",
            "-1",
            "+2",
            "1.5",
            ".5",
            "-0.25",
            "1e10",
            "1E-5",
            "2.5e+3",
            "1,234",
            "12,345,678.9",
            "50%",
            "123456789012345",
            "0.000001",
        ] {
            assert!(is_number(s), "{s}");
        }
        for s in [
            "",
            "-",
            ".",
            "007",
            "00",
            "1234567890123456",
            "1,23",
            "12,3456",
            ",1",
            "1e",
            "1e1234",
            "1.2.3",
            "abc",
            "1 2",
            "$5",
            "0x10",
            "1,234,56",
            "NaN",
            "inf",
        ] {
            assert!(!is_number(s), "{s}");
        }
    }

    #[test]
    fn dates() {
        for s in [
            "2024-01-31",
            "2024-2-29",
            "1/2/2020",
            "12/31/99",
            "2024-01-31 12:30",
            "2024-01-31T23:59:59",
            "12:30",
            "1:05:07 PM",
            "3/4/2021 8:00 am",
        ] {
            assert!(is_date(s), "{s}");
        }
        for s in [
            "2023-02-29",
            "13/1/2020",
            "2024-01",
            "25:00",
            "1/2/203",
            "12:3",
            "2024/01/01x",
        ] {
            assert!(!is_date(s), "{s}");
        }
    }

    #[test]
    fn classify_cells() {
        assert_eq!(classify(""), ColType::Empty);
        assert_eq!(classify(" 12 "), ColType::Number);
        assert_eq!(classify("TRUE"), ColType::Bool);
        assert_eq!(classify("false"), ColType::Bool);
        assert_eq!(classify("2020-01-01"), ColType::Date);
        assert_eq!(classify("00123"), ColType::Text);
        assert_eq!(classify("=1+2"), ColType::Text);
        assert_eq!(classify("   "), ColType::Text);
    }

    #[test]
    fn acc() {
        let mut a = TypeAcc::default();
        assert_eq!(a.get(), ColType::Empty);
        a.add(ColType::Number);
        a.add(ColType::Empty);
        assert_eq!(a.get(), ColType::Number);
        a.add(ColType::Text);
        assert_eq!(a.get(), ColType::Mixed);
    }
}
