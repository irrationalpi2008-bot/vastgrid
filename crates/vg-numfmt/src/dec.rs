//! Decimal view of an f64 limited to Excel's 15 significant digits, with half-away-from-zero
//! rounding on that decimal representation. Stack only, no allocation.
use std::cmp::Ordering;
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
    pub d: [u8; 26],
    pub n: usize,
    pub exp: i32,
}

pub(crate) const ZERO: Dec = Dec {
    d: [0; 26],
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
        // Shortest round-trip digits: when there are at most 15 of them they are exactly the
        // value rounded to 15 significant digits (the value is far from any 15-digit tie).
        let mut rb = ryu::Buffer::new();
        let mut r = parse_sci(rb.format_finite(a));
        if r.n <= 15 {
            return r;
        }
        // The shortest digits lie closer to the exact value than any other number with as few
        // digits, so a 15-digit rounding boundary (a 16-digit number ending in 5) can only sit
        // between them and the exact value when the shortest digits *are* that boundary.
        // Every other case rounds the same way from the shortest digits.
        if !(r.n == 16 && r.d[15] == 5) {
            r.round_sig(15);
            return r;
        }
        // Exact tie in the shortest form: decide which side of it the binary value lies on.
        match tie_side(a, &r) {
            Some(Ordering::Less) => r.truncate_sig(15),
            Some(_) => r.round_sig(15),
            None => {
                // Exponent too extreme for the integer comparison: take 25 correctly rounded
                // digits of the binary value and round half away from zero at 15.
                let mut b = StackBuf::<48>::new();
                let _ = write!(b, "{a:.24e}");
                r = parse_sci(b.as_str());
                r.round_sig(15);
            }
        }
        r
    }

    /// Drops every digit after the first `s` significant ones.
    fn truncate_sig(&mut self, s: usize) {
        self.n = self.n.min(s);
        self.trim();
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

/// Parses "123.45", "1.5e-7", "1e16" (as written by ryu or `{:e}`) into a Dec, keeping up to
/// 26 digits.
fn parse_sci(s: &str) -> Dec {
    let (mant, e) = s.split_once(['e', 'E']).unwrap_or((s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    let mut r = ZERO;
    let mut point = 0i32;
    let mut seen_point = false;
    let mut leading = true;
    for c in mant.bytes() {
        match c {
            b'.' => seen_point = true,
            b'0'..=b'9' => {
                if leading && c == b'0' {
                    if seen_point {
                        point -= 1;
                    }
                    continue;
                }
                leading = false;
                if !seen_point {
                    point += 1;
                }
                if r.n < r.d.len() {
                    r.d[r.n] = c - b'0';
                    r.n += 1;
                }
            }
            _ => {}
        }
    }
    r.exp = point + e;
    r.trim();
    r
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

/// Compares the positive finite `a` with the 16-digit decimal `t` exactly, using integer
/// arithmetic. `None` when the exponents are out of the range the comparison covers.
fn tie_side(a: f64, t: &Dec) -> Option<Ordering> {
    let bits = a.to_bits();
    let be = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    // a = m * 2^q
    let (m, q) = if be == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), be - 1075)
    };
    // t = big * 10^k
    let big = t.d[..t.n]
        .iter()
        .fold(0u128, |v, &d| v * 10 + u128::from(d));
    let k = t.exp - t.n as i32;
    // Compare m * 2^q with big * 5^k * 2^k, i.e. l * 2^(q - k) with r.
    let (l, r) = if k >= 0 {
        (u128::from(m), big.checked_mul(pow5(k)?)?)
    } else {
        (u128::from(m).checked_mul(pow5(-k)?)?, big)
    };
    Some(cmp_shifted(l, r, q - k))
}

/// 5^k when it fits comfortably in a u128 product with a 54-bit factor.
fn pow5(k: i32) -> Option<u128> {
    if k > 32 {
        return None;
    }
    Some(5u128.pow(k as u32))
}

/// Compares `l * 2^p` with `r` without overflow.
fn cmp_shifted(l: u128, r: u128, p: i32) -> Ordering {
    let bits = |v: u128| 128 - v.leading_zeros() as i32;
    if p >= 0 {
        if bits(l) + p > 128 {
            return Ordering::Greater;
        }
        (l << p).cmp(&r)
    } else {
        let p = -p;
        if bits(r) + p > 128 {
            return Ordering::Less;
        }
        l.cmp(&(r << p))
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

    /// The exact tie path must agree with 25 correctly rounded digits for random 16-digit
    /// ties and their neighbours across the magnitudes Excel uses.
    #[test]
    fn tie_path_matches_slow_path() {
        let mut s: u64 = 0x2545_F491_4F6C_DD1D;
        let mut ties = 0;
        for i in 0..20_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let mant = (100_000_000_000_000 + s % 900_000_000_000_000) * 10 + 5;
            let e = i % 60 - 30;
            let x: f64 = format!("{mant}e{e}").parse().unwrap();
            for y in [
                x,
                f64::from_bits(x.to_bits() + 1),
                f64::from_bits(x.to_bits() - 1),
            ] {
                let mut b = StackBuf::<48>::new();
                let _ = write!(b, "{y:.24e}");
                let mut slow = parse_sci(b.as_str());
                slow.round_sig(15);
                let fast = Dec::from_f64(y);
                let mut rb = ryu::Buffer::new();
                let t = parse_sci(rb.format_finite(y));
                if t.n == 16 && t.d[15] == 5 {
                    ties += 1;
                }
                assert_eq!(
                    (&fast.d[..fast.n], fast.exp),
                    (&slow.d[..slow.n], slow.exp),
                    "{y:e}"
                );
            }
        }
        assert!(ties > 10_000, "only {ties} ties exercised");
        // Exact ties round away from zero.
        let d = Dec::from_f64(100000000000000.5);
        assert_eq!(
            (&d.d[..d.n], d.exp),
            (&[1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1][..], 15)
        );
    }
}
