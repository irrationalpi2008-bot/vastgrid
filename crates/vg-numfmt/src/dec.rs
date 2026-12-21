//! Decimal view of an f64 limited to Excel's 15 significant digits, with half-away-from-zero
//! rounding on that decimal representation. Stack only, no allocation.
use std::fmt::Write;

/// Fixed-capacity `fmt::Write` sink on the stack.
pub(crate) struct StackBuf<const N: usize> {
    pub buf: [u8; N],
    pub len: usize,
}

impl<const N: usize> StackBuf<N> {
    pub fn new() -> Self {
        StackBuf {
            buf: [0; N],
            len: 0,
        }
    }
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let b = s.as_bytes();
        if self.len + b.len() > N {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }
}

/// `|x| = 0.d[0] d[1] .. d[n-1] * 10^exp`; `n == 0` means zero. No trailing zero digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dec {
    pub d: [u8; 17],
    pub n: usize,
    pub exp: i32,
}

pub(crate) const ZERO: Dec = Dec {
    d: [0; 17],
    n: 0,
    exp: 0,
};

impl Dec {
    /// |x| rounded to 15 significant digits (x must be finite).
    pub fn from_f64(x: f64) -> Dec {
        let a = x.abs();
        if a == 0.0 || !a.is_finite() {
            return ZERO;
        }
        // Fast path: integers below 1e15 are exact.
        if a < 1e15 && a.fract() == 0.0 {
            let mut v = a as u64;
            let mut tmp = [0u8; 17];
            let mut k = 0;
            while v > 0 {
                tmp[k] = (v % 10) as u8;
                v /= 10;
                k += 1;
            }
            let mut r = ZERO;
            for i in 0..k {
                r.d[i] = tmp[k - 1 - i];
            }
            r.n = k;
            r.exp = k as i32;
            r.trim();
            return r;
        }
        let mut b = StackBuf::<40>::new();
        let _ = write!(b, "{a:.14e}");
        let s = b.as_str();
        let (mant, e) = s.split_once('e').unwrap_or((s, "0"));
        let e: i32 = e.parse().unwrap_or(0);
        let mut r = ZERO;
        for c in mant.bytes().filter(u8::is_ascii_digit) {
            if r.n < 17 {
                r.d[r.n] = c - b'0';
                r.n += 1;
            }
        }
        r.exp = e + 1;
        r.trim();
        r
    }

    pub fn is_zero(&self) -> bool {
        self.n == 0
    }

    fn trim(&mut self) {
        while self.n > 0 && self.d[self.n - 1] == 0 {
            self.n -= 1;
        }
        if self.n == 0 {
            self.exp = 0;
        }
    }

    /// Keeps the first `keep` digits, rounding half away from zero on the next digit.
    fn round_at(&mut self, keep: i64) {
        if keep < 0 {
            *self = ZERO;
            return;
        }
        let keep = keep as usize;
        if keep >= self.n {
            return;
        }
        let up = self.d[keep] >= 5;
        self.n = keep;
        if up {
            let mut i = keep;
            loop {
                if i == 0 {
                    // Carry out of the first digit: 999 -> 1000.
                    self.d[0] = 1;
                    self.n = 1;
                    self.exp += 1;
                    break;
                }
                i -= 1;
                if self.d[i] == 9 {
                    self.d[i] = 0;
                } else {
                    self.d[i] += 1;
                    break;
                }
            }
        }
        self.trim();
    }

    /// Rounds to `k` digits after the decimal point.
    pub fn round_frac(&mut self, k: i32) {
        let keep = i64::from(self.exp) + i64::from(k);
        self.round_at(keep);
    }

    /// Rounds to `s` significant digits.
    pub fn round_sig(&mut self, s: usize) {
        self.round_at(s as i64);
    }

    /// Number of integer digits (0 for |x| < 1).
    pub fn int_len(&self) -> usize {
        self.exp.max(0) as usize
    }

    /// Integer digit `i` (0 = most significant of `int_len`).
    pub fn int_digit(&self, i: usize) -> u8 {
        if i < self.n {
            self.d[i]
        } else {
            0
        }
    }

    /// Fraction digit `j` (0 = tenths).
    pub fn frac_digit(&self, j: usize) -> u8 {
        let idx = i64::from(self.exp) + j as i64;
        if idx >= 0 && (idx as usize) < self.n {
            self.d[idx as usize]
        } else {
            0
        }
    }

    /// Number of significant fraction digits (position of the last non-zero digit + 1).
    pub fn frac_len(&self) -> usize {
        (self.n as i64 - i64::from(self.exp)).max(0) as usize
    }

    /// Value as f64 (used for fractions).
    pub fn to_f64(self) -> f64 {
        let mut b = StackBuf::<40>::new();
        let _ = b.write_str("0.");
        for &c in &self.d[..self.n] {
            let _ = b.write_char((b'0' + c) as char);
        }
        if self.n == 0 {
            let _ = b.write_char('0');
        }
        let _ = write!(b, "e{}", self.exp);
        b.as_str().parse().unwrap_or(0.0)
    }
}

/// Rounds `x` half away from zero to 15 significant digits.
pub(crate) fn round15(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let v = Dec::from_f64(x).to_f64();
    if x < 0.0 {
        -v
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digits(d: &Dec) -> String {
        d.d[..d.n].iter().map(|c| (b'0' + c) as char).collect()
    }

    #[test]
    fn conversion() {
        let d = Dec::from_f64(2.675);
        assert_eq!((digits(&d).as_str(), d.exp), ("2675", 1));
        let d = Dec::from_f64(0.1 + 0.2);
        assert_eq!((digits(&d).as_str(), d.exp), ("3", 0));
        let d = Dec::from_f64(1234.0);
        assert_eq!((digits(&d).as_str(), d.exp), ("1234", 4));
        let d = Dec::from_f64(1000.0);
        assert_eq!((digits(&d).as_str(), d.exp), ("1", 4));
        let d = Dec::from_f64(0.000123);
        assert_eq!((digits(&d).as_str(), d.exp), ("123", -3));
        assert!(Dec::from_f64(0.0).is_zero());
        assert!(Dec::from_f64(-0.0).is_zero());
        let d = Dec::from_f64(12345678901234567.0);
        assert_eq!((digits(&d).as_str(), d.exp), ("123456789012346", 17));
    }

    #[test]
    fn rounding() {
        let mut d = Dec::from_f64(2.675);
        d.round_frac(2);
        assert_eq!((digits(&d).as_str(), d.exp), ("268", 1));
        let mut d = Dec::from_f64(0.5);
        d.round_frac(0);
        assert_eq!((digits(&d).as_str(), d.exp), ("1", 1));
        let mut d = Dec::from_f64(0.4);
        d.round_frac(0);
        assert!(d.is_zero());
        let mut d = Dec::from_f64(999.96);
        d.round_frac(1);
        assert_eq!((digits(&d).as_str(), d.exp), ("1", 4));
        let mut d = Dec::from_f64(0.004);
        d.round_frac(2);
        assert!(d.is_zero());
        let mut d = Dec::from_f64(0.005);
        d.round_frac(2);
        assert_eq!((digits(&d).as_str(), d.exp), ("1", -1));
        let mut d = Dec::from_f64(123456.0);
        d.round_sig(3);
        assert_eq!((digits(&d).as_str(), d.exp), ("123", 6));
        assert_eq!(d.to_f64(), 123000.0);
        assert_eq!(round15(0.1 + 0.2), 0.3);
        assert_eq!(round15(-1.0000000000000002), -1.0);
    }
}
