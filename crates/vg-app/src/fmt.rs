//! Small display helpers for the status bar and panels.

/// `1234567` -> `"1,234,567"`.
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Compact number for statistics: up to 6 significant digits, thousands grouped for integers.
pub fn short_number(x: f64) -> String {
    if !x.is_finite() {
        return x.to_string();
    }
    if x.fract() == 0.0 && x.abs() < 1e15 {
        let s = group_digits(x.abs() as u64);
        return if x < 0.0 { format!("-{s}") } else { s };
    }
    let a = x.abs();
    if !(1e-4..1e12).contains(&a) {
        return format!("{x:.4e}");
    }
    let digits = (5 - a.log10().floor() as i32).clamp(0, 8) as usize;
    let mut s = format!("{x:.digits$}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouping() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(100_000_000), "100,000,000");
        assert_eq!(short_number(1234.0), "1,234");
        assert_eq!(short_number(-5.0), "-5");
        assert_eq!(short_number(1.23456789), "1.23457");
        assert_eq!(short_number(0.5), "0.5");
        assert_eq!(short_number(1e20), "1.0000e20");
    }
}
