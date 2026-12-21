//! Math and trigonometry worksheet functions: SUM SUMIF SUMIFS SUMPRODUCT SUMSQ PRODUCT ABS SIGN
//! INT TRUNC ROUND ROUNDUP ROUNDDOWN MROUND CEILING CEILING.MATH FLOOR FLOOR.MATH EVEN ODD MOD
//! QUOTIENT POWER SQRT SQRTPI EXP LN LOG LOG10 PI RAND RANDBETWEEN FACT FACTDOUBLE COMBIN PERMUT
//! GCD LCM SIN COS TAN ASIN ACOS ATAN ATAN2 SINH COSH TANH ASINH ACOSH ATANH DEGREES RADIANS
//! SUBTOTAL AGGREGATE.
//!
//! Rounding (ROUND, ROUNDUP, ROUNDDOWN, TRUNC, MROUND, and the quotient step of CEILING/FLOOR)
//! works on the 15-significant-digit decimal representation of the input, like Excel, so
//! `ROUND(2.675,2) = 2.68` even though the binary double is slightly below 2.675.
//!
//! SUBTOTAL/AGGREGATE: cells holding nested SUBTOTAL/AGGREGATE formulas are skipped by the
//! evaluator (vg-formula), which hands these functions an `EvalCtx` that hides such cells
//! (always for SUBTOTAL, for AGGREGATE options 0-3). Hidden rows cannot be detected through
//! `EvalCtx`, so function numbers 101-111 behave like 1-11 and the "ignore hidden rows" option
//! bits of AGGREGATE have no effect. The "ignore error values" bit (options 2, 3, 6, 7) is
//! honoured.
use crate::stat;
use crate::try_v;
use crate::util::{fold_numbers, lift, num, num_r, opt_num, spec, to_int, to_num, Area, R};
use vg_core::{Arg, CallCtx, ErrorKind, FnFlags, FnSpec, Registry, Value};

/// Registers the math and trigonometry functions.
pub fn register(r: &mut Registry) {
    let x = |s: FnSpec, f: &'static str| FnSpec {
        file_name: Some(f),
        ..s
    };
    let vol = |s: FnSpec| FnSpec {
        flags: FnFlags::VOLATILE,
        ..s
    };
    r.register(spec("SUM", 1, 255, f_sum));
    r.register(spec("SUMIF", 2, 3, f_sumif));
    r.register(spec("SUMIFS", 3, 255, f_sumifs));
    r.register(spec("SUMPRODUCT", 1, 255, f_sumproduct));
    r.register(spec("SUMSQ", 1, 255, f_sumsq));
    r.register(spec("PRODUCT", 1, 255, f_product));
    r.register(spec("ABS", 1, 1, f_abs));
    r.register(spec("SIGN", 1, 1, f_sign));
    r.register(spec("INT", 1, 1, f_int));
    r.register(spec("TRUNC", 1, 2, f_trunc));
    r.register(spec("ROUND", 2, 2, f_round));
    r.register(spec("ROUNDUP", 2, 2, f_roundup));
    r.register(spec("ROUNDDOWN", 2, 2, f_rounddown));
    r.register(spec("MROUND", 2, 2, f_mround));
    r.register(spec("CEILING", 2, 2, f_ceiling));
    r.register(x(
        spec("CEILING.MATH", 1, 3, f_ceiling_math),
        "_xlfn.CEILING.MATH",
    ));
    r.register(spec("FLOOR", 2, 2, f_floor));
    r.register(x(
        spec("FLOOR.MATH", 1, 3, f_floor_math),
        "_xlfn.FLOOR.MATH",
    ));
    r.register(spec("EVEN", 1, 1, f_even));
    r.register(spec("ODD", 1, 1, f_odd));
    r.register(spec("MOD", 2, 2, f_mod));
    r.register(spec("QUOTIENT", 2, 2, f_quotient));
    r.register(spec("POWER", 2, 2, f_power));
    r.register(spec("SQRT", 1, 1, f_sqrt));
    r.register(spec("SQRTPI", 1, 1, f_sqrtpi));
    r.register(spec("EXP", 1, 1, f_exp));
    r.register(spec("LN", 1, 1, f_ln));
    r.register(spec("LOG", 1, 2, f_log));
    r.register(spec("LOG10", 1, 1, f_log10));
    r.register(spec("PI", 0, 0, f_pi));
    r.register(vol(spec("RAND", 0, 0, f_rand)));
    r.register(vol(spec("RANDBETWEEN", 2, 2, f_randbetween)));
    r.register(spec("FACT", 1, 1, f_fact));
    r.register(spec("FACTDOUBLE", 1, 1, f_factdouble));
    r.register(spec("COMBIN", 2, 2, f_combin));
    r.register(spec("PERMUT", 2, 2, f_permut));
    r.register(spec("GCD", 1, 255, f_gcd));
    r.register(spec("LCM", 1, 255, f_lcm));
    r.register(spec("SIN", 1, 1, f_sin));
    r.register(spec("COS", 1, 1, f_cos));
    r.register(spec("TAN", 1, 1, f_tan));
    r.register(spec("ASIN", 1, 1, f_asin));
    r.register(spec("ACOS", 1, 1, f_acos));
    r.register(spec("ATAN", 1, 1, f_atan));
    r.register(spec("ATAN2", 2, 2, f_atan2));
    r.register(spec("SINH", 1, 1, f_sinh));
    r.register(spec("COSH", 1, 1, f_cosh));
    r.register(spec("TANH", 1, 1, f_tanh));
    r.register(spec("ASINH", 1, 1, f_asinh));
    r.register(spec("ACOSH", 1, 1, f_acosh));
    r.register(spec("ATANH", 1, 1, f_atanh));
    r.register(spec("DEGREES", 1, 1, f_degrees));
    r.register(spec("RADIANS", 1, 1, f_radians));
    r.register(spec("SUBTOTAL", 2, 255, f_subtotal));
    r.register(x(spec("AGGREGATE", 3, 255, f_aggregate), "_xlfn.AGGREGATE"));
}

// ---------------------------------------------------------------------------------------------
// Decimal rounding.

/// Direction used by [`round_digits`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RoundMode {
    /// Half away from zero (ROUND).
    HalfAway,
    /// Away from zero (ROUNDUP).
    Up,
    /// Toward zero (ROUNDDOWN, TRUNC).
    Down,
}

/// Rounds `x` to `digits` decimal places (negative = left of the point) on its
/// 15-significant-digit decimal representation, as Excel's ROUND family does.
pub fn round_digits(x: f64, digits: i64, mode: RoundMode) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let digits = digits.clamp(-400, 400) as i32;
    let s = format!("{:.14e}", x.abs());
    let Some((mant, exp)) = s.split_once('e') else {
        return x;
    };
    let exp: i32 = exp.parse().unwrap_or(0);
    let d: Vec<u64> = mant
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| u64::from(b - b'0'))
        .collect();
    let keep = exp + 1 + digits;
    if keep >= d.len() as i32 {
        return x;
    }
    let (m, bump) = if keep <= 0 {
        let bump = match mode {
            RoundMode::HalfAway => keep == 0 && d[0] >= 5,
            RoundMode::Up => true,
            RoundMode::Down => false,
        };
        (0u64, bump)
    } else {
        let k = keep as usize;
        let m = d[..k].iter().fold(0u64, |a, &v| a * 10 + v);
        let bump = match mode {
            RoundMode::HalfAway => d[k] >= 5,
            RoundMode::Up => d[k..].iter().any(|&v| v != 0),
            RoundMode::Down => false,
        };
        (m, bump)
    };
    let m = m + u64::from(bump);
    if m == 0 {
        return 0.0;
    }
    let v: f64 = format!("{m}e{}", -digits).parse().unwrap_or(0.0);
    if x < 0.0 {
        -v
    } else {
        v
    }
}

/// `x` re-read from its 15-significant-digit representation (cleans binary noise such as
/// 1.5/0.1 = 15.000000000000002).
fn snap15(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    format!("{:.14e}", x).parse().unwrap_or(x)
}

// ---------------------------------------------------------------------------------------------
// Scalar lifting helpers.

/// Numeric scalar function over `a` (broadcast over arrays/ranges). `defaults[i]` is the value of
/// optional argument i when omitted; the closure gets the coerced numbers.
fn nfn(
    c: &CallCtx<'_>,
    a: &[Arg],
    defaults: &[Option<f64>],
    f: &dyn Fn(&[f64]) -> R<f64>,
) -> Value {
    let present: Vec<bool> = (0..defaults.len())
        .map(|i| !matches!(a.get(i), None | Some(Arg::Missing)))
        .collect();
    let mask = (1u64 << a.len().min(63)) - 1;
    lift(c, a, mask, &|vals: &[Value]| {
        let mut xs = [0.0f64; 4];
        for (i, d) in defaults.iter().enumerate() {
            xs[i] = if present[i] {
                match to_num(&vals[i]) {
                    Ok(x) => x,
                    Err(e) => return Value::Error(e),
                }
            } else {
                d.unwrap_or(0.0)
            };
        }
        match f(&xs[..defaults.len()]) {
            Ok(x) => num(x),
            Err(e) => Value::Error(e),
        }
    })
}

const ONE: &[Option<f64>] = &[None];
const TWO: &[Option<f64>] = &[None, None];

macro_rules! unary {
    ($name:ident, $body:expr) => {
        fn $name(c: &CallCtx<'_>, a: &[Arg]) -> Value {
            nfn(c, a, ONE, &|x| $body(x[0]))
        }
    };
}

macro_rules! binary {
    ($name:ident, $body:expr) => {
        fn $name(c: &CallCtx<'_>, a: &[Arg]) -> Value {
            nfn(c, a, TWO, &|x| $body(x[0], x[1]))
        }
    };
}

fn ok(x: f64) -> R<f64> {
    num_r(x)
}

fn guard(cond: bool, e: ErrorKind) -> R<()> {
    if cond {
        Err(e)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Sums and products.

fn f_sum(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut s = 0.0;
    try_v!(fold_numbers(c, a, &mut |x| s += x));
    num(s)
}

fn f_sumsq(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut s = 0.0;
    try_v!(fold_numbers(c, a, &mut |x| s += x * x));
    num(s)
}

fn product(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().product()
    }
}

fn f_product(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(stat::nums(c, a, false));
    num(product(&v))
}

fn f_sumif(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(stat::sumif(c, a)))
}

fn f_sumifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(stat::sumifs(c, a)))
}

/// SUMPRODUCT: equal dimensions required (#VALUE!), non-numbers count as 0, errors propagate.
fn f_sumproduct(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let areas: Vec<Area<'_>> = a.iter().map(|x| Area::of(c, x)).collect();
    let (rows, cols) = (areas[0].rows(), areas[0].cols());
    if areas.iter().any(|x| x.rows() != rows || x.cols() != cols) {
        return Value::Error(ErrorKind::Value);
    }
    let br = areas
        .iter()
        .map(Area::eff_rows)
        .max()
        .unwrap_or(0)
        .min(rows);
    let bc = areas
        .iter()
        .map(Area::eff_cols)
        .max()
        .unwrap_or(0)
        .min(cols);
    let mut s = 0.0;
    for r in 0..br {
        for col in 0..bc {
            let mut p = 1.0;
            for ar in &areas {
                match ar.get(r, col) {
                    Value::Number(x) => p *= x,
                    Value::Error(e) => return Value::Error(e),
                    _ => p = 0.0,
                }
            }
            s += p;
        }
    }
    num(s)
}

// ---------------------------------------------------------------------------------------------
// Rounding family.

unary!(f_abs, |x: f64| ok(x.abs()));
unary!(f_sign, |x: f64| ok(if x > 0.0 {
    1.0
} else if x < 0.0 {
    -1.0
} else {
    0.0
}));
unary!(f_int, |x: f64| ok(libm::floor(x)));

fn f_trunc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(0.0)], &|x| {
        ok(round_digits(x[0], to_int(x[1])?, RoundMode::Down))
    })
}

binary!(f_round, |x: f64, d: f64| ok(round_digits(
    x,
    to_int(d)?,
    RoundMode::HalfAway
)));
binary!(f_roundup, |x: f64, d: f64| ok(round_digits(
    x,
    to_int(d)?,
    RoundMode::Up
)));
binary!(f_rounddown, |x: f64, d: f64| ok(round_digits(
    x,
    to_int(d)?,
    RoundMode::Down
)));

/// MROUND: multiple of `m` nearest to `x` (half away from zero); signs differ => #NUM!.
fn mround(x: f64, m: f64) -> R<f64> {
    if m == 0.0 || x == 0.0 {
        return Ok(0.0);
    }
    guard((x > 0.0) != (m > 0.0), ErrorKind::Num)?;
    let q = round_digits(x / m, 0, RoundMode::HalfAway);
    ok(snap15(q * m))
}
binary!(f_mround, mround);

/// `n` rounded to a multiple of `|sig|`: `up` rounds toward +inf on |n|'s magnitude.
fn to_multiple(n: f64, sig: f64, away: bool) -> R<f64> {
    let s = sig.abs();
    let q = snap15(n.abs() / s);
    let q = if away { libm::ceil(q) } else { libm::floor(q) };
    let v = snap15(q * s);
    ok(if n < 0.0 { -v } else { v })
}

/// CEILING (Excel 2010 semantics): sig < 0 with n > 0 => #NUM!; n < 0 with sig > 0 rounds
/// toward zero, with sig < 0 away from zero.
fn ceiling(n: f64, sig: f64) -> R<f64> {
    if n == 0.0 || sig == 0.0 {
        return Ok(0.0);
    }
    guard(n > 0.0 && sig < 0.0, ErrorKind::Num)?;
    if n > 0.0 {
        to_multiple(n, sig, true)
    } else {
        to_multiple(n, sig, sig < 0.0)
    }
}
binary!(f_ceiling, ceiling);

/// FLOOR: sig < 0 with n > 0 => #NUM!; sig = 0 => #DIV/0!; n < 0 with sig > 0 rounds away from
/// zero, with sig < 0 toward zero.
fn floor(n: f64, sig: f64) -> R<f64> {
    if n == 0.0 {
        return Ok(0.0);
    }
    guard(sig == 0.0, ErrorKind::Div0)?;
    guard(n > 0.0 && sig < 0.0, ErrorKind::Num)?;
    if n > 0.0 {
        to_multiple(n, sig, false)
    } else {
        to_multiple(n, sig, sig > 0.0)
    }
}
binary!(f_floor, floor);

fn f_ceiling_math(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(1.0), Some(0.0)], &|x| {
        let (n, sig, mode) = (x[0], x[1], x[2]);
        if n == 0.0 || sig == 0.0 {
            return Ok(0.0);
        }
        // Positive: up. Negative: toward zero unless mode != 0 (away from zero).
        to_multiple(n, sig, n > 0.0 || mode != 0.0)
    })
}

fn f_floor_math(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(1.0), Some(0.0)], &|x| {
        let (n, sig, mode) = (x[0], x[1], x[2]);
        if n == 0.0 || sig == 0.0 {
            return Ok(0.0);
        }
        // Positive: down. Negative: away from zero unless mode != 0 (toward zero).
        to_multiple(n, sig, n < 0.0 && mode == 0.0)
    })
}

unary!(f_even, |x: f64| {
    let v = libm::ceil(snap15(x.abs()) / 2.0) * 2.0;
    ok(if x < 0.0 { -v } else { v })
});
unary!(f_odd, |x: f64| {
    let a = libm::ceil(snap15(x.abs()));
    let v = if a % 2.0 == 0.0 { a + 1.0 } else { a };
    ok(if x < 0.0 { -v } else { v })
});

/// MOD: n - d*INT(n/d); result has the divisor's sign; d = 0 => #DIV/0!.
fn modf(n: f64, d: f64) -> R<f64> {
    guard(d == 0.0, ErrorKind::Div0)?;
    let q = libm::floor(n / d);
    guard(!q.is_finite(), ErrorKind::Num)?;
    let r = n - d * q;
    // Guard against binary noise producing a result with the wrong sign or equal to d.
    let r = if r != 0.0 && (r < 0.0) != (d < 0.0) {
        r + d
    } else {
        r
    };
    ok(if r.abs() >= d.abs() { 0.0 } else { r })
}
binary!(f_mod, modf);

binary!(f_quotient, |n: f64, d: f64| {
    guard(d == 0.0, ErrorKind::Div0)?;
    ok((n / d).trunc())
});

/// POWER / `^`: 0^0 => #NUM!, 0^negative => #DIV/0!, negative base with fractional exponent and
/// overflow => #NUM!.
pub fn power(b: f64, e: f64) -> R<f64> {
    if b == 0.0 {
        guard(e == 0.0, ErrorKind::Num)?;
        guard(e < 0.0, ErrorKind::Div0)?;
        return Ok(0.0);
    }
    guard(b < 0.0 && e.fract() != 0.0, ErrorKind::Num)?;
    ok(libm::pow(b, e))
}
binary!(f_power, power);

unary!(f_sqrt, |x: f64| {
    guard(x < 0.0, ErrorKind::Num)?;
    ok(libm::sqrt(x))
});
unary!(f_sqrtpi, |x: f64| {
    guard(x < 0.0, ErrorKind::Num)?;
    ok(libm::sqrt(x * std::f64::consts::PI))
});
unary!(f_exp, |x: f64| ok(libm::exp(x)));
unary!(f_ln, |x: f64| {
    guard(x <= 0.0, ErrorKind::Num)?;
    ok(libm::log(x))
});
unary!(f_log10, |x: f64| {
    guard(x <= 0.0, ErrorKind::Num)?;
    ok(libm::log10(x))
});

fn f_log(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(10.0)], &|x| {
        let (v, base) = (x[0], x[1]);
        guard(v <= 0.0 || base <= 0.0, ErrorKind::Num)?;
        guard(base == 1.0, ErrorKind::Div0)?;
        if base == 10.0 {
            ok(libm::log10(v))
        } else if base == 2.0 {
            ok(libm::log2(v))
        } else {
            ok(libm::log(v) / libm::log(base))
        }
    })
}

fn f_pi(_: &CallCtx<'_>, _: &[Arg]) -> Value {
    Value::Number(std::f64::consts::PI)
}

fn f_rand(c: &CallCtx<'_>, _: &[Arg]) -> Value {
    num(c.ctx.rand())
}

fn f_randbetween(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let r = c.ctx.rand();
    nfn(c, a, TWO, &|x| {
        let lo = libm::ceil(x[0]);
        let hi = libm::floor(x[1]);
        guard(lo > hi, ErrorKind::Num)?;
        ok(lo + libm::floor(r * (hi - lo + 1.0)))
    })
}

/// n! for truncated n; negative => #NUM!; overflow (n > 170) => #NUM!.
fn fact(x: f64) -> R<f64> {
    let n = x.trunc();
    guard(!(0.0..=170.0).contains(&n), ErrorKind::Num)?;
    let mut p = 1.0;
    let mut i = 2.0;
    while i <= n {
        p *= i;
        i += 1.0;
    }
    ok(p)
}
unary!(f_fact, fact);

unary!(f_factdouble, |x: f64| {
    let n = x.trunc();
    guard(!(0.0..=300.0).contains(&n), ErrorKind::Num)?;
    let mut p = 1.0;
    let mut i = n;
    while i > 1.0 {
        p *= i;
        i -= 2.0;
    }
    ok(p)
});

binary!(f_combin, |n: f64, k: f64| {
    let (n, k) = (n.trunc(), k.trunc());
    guard(n < 0.0 || k < 0.0 || n < k, ErrorKind::Num)?;
    let k = k.min(n - k);
    let mut r = 1.0;
    let mut i = 1.0;
    while i <= k {
        r = r * (n - k + i) / i;
        guard(!r.is_finite(), ErrorKind::Num)?;
        i += 1.0;
    }
    ok(libm::round(r))
});

binary!(f_permut, |n: f64, k: f64| {
    let (n, k) = (n.trunc(), k.trunc());
    guard(n < 0.0 || k < 0.0 || n < k, ErrorKind::Num)?;
    let mut r = 1.0;
    let mut i = n - k + 1.0;
    while i <= n {
        r *= i;
        guard(!r.is_finite(), ErrorKind::Num)?;
        i += 1.0;
    }
    ok(r)
});

/// Truncated non-negative integers for GCD/LCM (negative or >= 2^53 => #NUM!).
fn int_args(c: &CallCtx<'_>, a: &[Arg]) -> R<Vec<u64>> {
    let v = stat::nums(c, a, false)?;
    v.into_iter()
        .map(|x| {
            let t = x.trunc();
            if !(0.0..9_007_199_254_740_992.0).contains(&t) {
                Err(ErrorKind::Num)
            } else {
                Ok(t as u64)
            }
        })
        .collect()
}

fn gcd2(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn f_gcd(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(int_args(c, a));
    num(v.into_iter().fold(0, gcd2) as f64)
}

fn f_lcm(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(int_args(c, a));
    if v.contains(&0) {
        return Value::Number(0.0);
    }
    let mut l: f64 = 1.0;
    for x in v {
        let g = gcd2(l as u64, x) as f64;
        l = l / g * x as f64;
        if l >= 9_007_199_254_740_992.0 {
            return Value::Error(ErrorKind::Num);
        }
    }
    num(l)
}

// ---------------------------------------------------------------------------------------------
// Trigonometry (libm for cross-OS determinism).

/// Excel refuses SIN/COS/TAN arguments with |x| >= 2^27 (#NUM!; unverified threshold).
fn trig_arg(x: f64) -> R<f64> {
    guard(x.abs() >= 134_217_728.0, ErrorKind::Num)?;
    Ok(x)
}

unary!(f_sin, |x: f64| ok(libm::sin(trig_arg(x)?)));
unary!(f_cos, |x: f64| ok(libm::cos(trig_arg(x)?)));
unary!(f_tan, |x: f64| ok(libm::tan(trig_arg(x)?)));
unary!(f_asin, |x: f64| {
    guard(x.abs() > 1.0, ErrorKind::Num)?;
    ok(libm::asin(x))
});
unary!(f_acos, |x: f64| {
    guard(x.abs() > 1.0, ErrorKind::Num)?;
    ok(libm::acos(x))
});
unary!(f_atan, |x: f64| ok(libm::atan(x)));
binary!(f_atan2, |x: f64, y: f64| {
    guard(x == 0.0 && y == 0.0, ErrorKind::Div0)?;
    ok(libm::atan2(y, x))
});
unary!(f_sinh, |x: f64| ok(libm::sinh(x)));
unary!(f_cosh, |x: f64| ok(libm::cosh(x)));
unary!(f_tanh, |x: f64| ok(libm::tanh(x)));
unary!(f_asinh, |x: f64| ok(libm::asinh(x)));
unary!(f_acosh, |x: f64| {
    guard(x < 1.0, ErrorKind::Num)?;
    ok(libm::acosh(x))
});
unary!(f_atanh, |x: f64| {
    guard(x.abs() >= 1.0, ErrorKind::Num)?;
    ok(libm::atanh(x))
});
unary!(f_degrees, |x: f64| ok(x * (180.0 / std::f64::consts::PI)));
unary!(f_radians, |x: f64| ok(x * (std::f64::consts::PI / 180.0)));

// ---------------------------------------------------------------------------------------------
// SUBTOTAL / AGGREGATE.

/// Applies aggregate function `code` (1-13 as in AGGREGATE) to `refs`.
fn agg_apply(code: u32, c: &CallCtx<'_>, refs: &[Arg], skip_err: bool) -> R<f64> {
    let v = || stat::nums(c, refs, skip_err);
    match code {
        1 => stat::mean(&v()?),
        2 => Ok(stat::count_nums(c, refs)),
        3 => Ok(stat::count_nonempty(c, refs, skip_err)),
        4 => Ok(stat::max(&v()?)),
        5 => Ok(stat::min(&v()?)),
        6 => ok(product(&v()?)),
        7 => stat::stdev(&v()?, true),
        8 => stat::stdev(&v()?, false),
        9 => ok(stat::sum(&v()?)),
        10 => stat::var(&v()?, true),
        11 => stat::var(&v()?, false),
        12 => stat::median(&v()?),
        13 => stat::mode_sngl(&v()?),
        _ => Err(ErrorKind::Value),
    }
}

/// SUBTOTAL(function_num, ref1, ...): 1-11 and 101-111 (the latter treated like 1-11, see the
/// module docs).
fn f_subtotal(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let code = try_v!(to_num(&crate::util::scalar(c, &a[0])).and_then(to_int));
    let code = match code {
        1..=11 => code as u32,
        101..=111 => (code - 100) as u32,
        _ => return Value::Error(ErrorKind::Value),
    };
    match agg_apply(code, c, &a[1..], false) {
        Ok(x) => num(x),
        Err(e) => Value::Error(e),
    }
}

/// AGGREGATE(function_num, options, ref1, ...) / AGGREGATE(function_num, options, array, k).
fn f_aggregate(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let code = try_v!(to_num(&crate::util::scalar(c, &a[0])).and_then(to_int));
    let opt = try_v!(opt_num(c, a, 1, 0.0).and_then(to_int));
    if !(0..=7).contains(&opt) || !(1..=19).contains(&code) {
        return Value::Error(ErrorKind::Value);
    }
    let skip = matches!(opt, 2 | 3 | 6 | 7);
    let r = if code <= 13 {
        agg_apply(code as u32, c, &a[2..], skip)
    } else {
        if a.len() != 4 {
            return Value::Error(ErrorKind::Value);
        }
        let k = try_v!(to_num(&crate::util::scalar(c, &a[3])));
        let v = try_v!(stat::nums(c, &a[2..3], skip));
        match code {
            14 => stat::kth(&v, k, true),
            15 => stat::kth(&v, k, false),
            16 => stat::percentile_inc(&v, k),
            17 => stat::quartile_inc(&v, k),
            18 => stat::percentile_exc(&v, k),
            _ => stat::quartile_exc(&v, k),
        }
    };
    match r {
        Ok(x) => num(x),
        Err(e) => Value::Error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::{round_digits, RoundMode};
    use crate::testutil::*;
    use vg_core::ErrorKind::*;
    use vg_core::Value;

    fn call1(name: &str, x: f64) -> Value {
        Mock::new().call(name, &[n(x)])
    }
    fn call2(name: &str, x: f64, y: f64) -> Value {
        Mock::new().call(name, &[n(x), n(y)])
    }

    #[test]
    fn rounding() {
        use RoundMode::*;
        assert_eq!(round_digits(2.675, 2, HalfAway), 2.68);
        assert_eq!(round_digits(-2.5, 0, HalfAway), -3.0);
        assert_eq!(round_digits(1234.5678, -2, HalfAway), 1200.0);
        assert_eq!(round_digits(3.2, 0, Up), 4.0);
        assert_eq!(round_digits(-3.9, 0, Down), -3.0);
        assert_eq!(round_digits(0.004, 2, Up), 0.01);
        assert_eq!(round_digits(0.4, 0, HalfAway), 0.0);
        assert_eq!(round_digits(0.5, 0, HalfAway), 1.0);
        assert_eq!(round_digits(5.0, -1, HalfAway), 10.0);
        assert_eq!(round_digits(4.0, -1, HalfAway), 0.0);
        assert_eq!(round_digits(626.3, -3, HalfAway), 1000.0);
        assert_eq!(round_digits(1.98, -1, HalfAway), 0.0);
        assert_eq!(round_digits(5.0, -3, Up), 1000.0);
        assert_eq!(round_digits(1.0 / 3.0, 20, HalfAway), 1.0 / 3.0);
        assert_eq!(round_digits(1e300, -400, Down), 0.0);
        assert_eq!(round_digits(0.285, 2, HalfAway), 0.29);
        assert_eq!(round_digits(1.005, 2, HalfAway), 1.01);
    }

    #[test]
    fn sums() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vn(-5.0), vn(15.0), vn(30.0), vt("5"), Value::Bool(true)],
        );
        assert_num(m.call("SUM", &[r("A1:A3")]), 40.0);
        assert_num(m.call("SUM", &[r("A4"), r("A5"), n(2.0)]), 2.0);
        assert_num(m.call("SUM", &[t("3"), b(true)]), 4.0);
        assert_eq!(m.call("SUM", &[t("x")]), ve(Value));
        assert_num(m.call("SUM", &[r("A:A")]), 40.0);
        assert_num(m.call("SUMSQ", &[n(3.0), n(4.0)]), 25.0);
        assert_num(m.call("PRODUCT", &[r("A1:A3"), n(2.0)]), -4500.0);
        assert_num(m.call("PRODUCT", &[r("C1:C3")]), 0.0);
        m.set("B2", ve(NA));
        assert_eq!(m.call("SUM", &[r("A1:B3")]), ve(NA));
        // Sequential accumulation (no compensation).
        let s = m.call("SUM", &[n(0.1), n(0.2), n(-0.3)]);
        assert_eq!(s, vn(0.1 + 0.2 - 0.3));
    }

    #[test]
    fn sumif_family() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vn(100000.), vn(200000.), vn(300000.), vn(400000.)],
        );
        m.col("B1", vec![vn(7000.), vn(14000.), vn(21000.), vn(28000.)]);
        assert_num(
            m.call("SUMIF", &[r("A1:A4"), t(">160000"), r("B1:B4")]),
            63000.0,
        );
        assert_num(m.call("SUMIF", &[r("A1:A4"), t(">160000")]), 900000.0);
        assert_num(
            m.call("SUMIF", &[r("A1:A4"), n(300000.0), r("B1")]),
            21000.0,
        );
        assert_num(
            m.call("SUMIF", &[r("A:A"), t(">160000"), r("B:B")]),
            63000.0,
        );
        assert_num(
            m.call(
                "SUMIFS",
                &[
                    r("B1:B4"),
                    r("A1:A4"),
                    t(">100000"),
                    r("A1:A4"),
                    t("<400000"),
                ],
            ),
            35000.0,
        );
        assert_eq!(
            m.call("SUMIFS", &[r("B1:B3"), r("A1:A4"), t(">1")]),
            ve(Value)
        );
        m.set("B3", ve(Ref));
        assert_eq!(
            m.call("SUMIF", &[r("A1:A4"), t(">160000"), r("B1:B4")]),
            ve(Ref)
        );
        assert_num(
            m.call("SUMIF", &[r("A1:A4"), t("<160000"), r("B1:B4")]),
            7000.0,
        );
    }

    #[test]
    fn sumproduct() {
        let m = Mock::new();
        let a = arr(vec![
            vec![vn(3.), vn(4.)],
            vec![vn(8.), vn(6.)],
            vec![vn(1.), vn(9.)],
        ]);
        let b2 = arr(vec![
            vec![vn(2.), vn(7.)],
            vec![vn(6.), vn(7.)],
            vec![vn(5.), vn(3.)],
        ]);
        assert_num(m.call("SUMPRODUCT", &[a.clone(), b2]), 156.0);
        assert_num(m.call("SUMPRODUCT", std::slice::from_ref(&a)), 31.0);
        assert_eq!(
            m.call("SUMPRODUCT", &[a, arr(vec![vec![vn(1.), vn(2.)]])]),
            ve(Value)
        );
        assert_num(
            m.call(
                "SUMPRODUCT",
                &[arr(vec![vec![vn(1.), vt("x"), Value::Bool(true)]])],
            ),
            1.0,
        );
        assert_eq!(
            m.call("SUMPRODUCT", &[arr(vec![vec![vn(1.), ve(NA)]])]),
            ve(NA)
        );
        assert_num(m.call("SUMPRODUCT", &[n(3.0), n(4.0)]), 12.0);
    }

    #[test]
    fn scalar_math() {
        assert_num(call1("INT", -8.9), -9.0);
        assert_num(call2("MOD", -3.0, 2.0), 1.0);
        assert_num(call2("MOD", 3.0, -2.0), -1.0);
        assert_eq!(call2("MOD", 3.0, 0.0), ve(Div0));
        assert_eq!(call2("POWER", 0.0, 0.0), ve(Num));
        assert_eq!(call2("POWER", -8.0, 1.0 / 3.0), ve(Num));
        assert_eq!(call2("POWER", 10.0, 400.0), ve(Num));
        assert_num(call2("POWER", -2.0, 3.0), -8.0);
        assert_eq!(call1("SQRT", -1.0), ve(Num));
        assert_eq!(call1("LN", 0.0), ve(Num));
        assert_eq!(call1("FACT", -1.0), ve(Num));
        assert_num(call1("FACT", 170.0), 7.257415615307994e306);
        assert_eq!(call1("FACT", 171.0), ve(Num));
        assert_num(call1("FACT", 5.9), 120.0);
        assert_num(call2("COMBIN", 8.0, 2.0), 28.0);
        assert_eq!(call2("COMBIN", 2.0, 3.0), ve(Num));
        assert_num(call2("PERMUT", 100.0, 3.0), 970200.0);
        assert_num(call2("GCD", 24.0, 36.0), 12.0);
        assert_eq!(call2("GCD", -1.0, 2.0), ve(Num));
        assert_num(call2("LCM", 24.0, 36.0), 72.0);
        assert_num(call2("LOG", 8.0, 2.0), 3.0);
        assert_eq!(call2("LOG", 8.0, 1.0), ve(Div0));
        assert_num(call2("CEILING", -2.5, 2.0), -2.0);
        assert_num(call2("FLOOR", 1.58, 0.1), 1.5);
        assert_eq!(call2("FLOOR", 2.5, -2.0), ve(Num));
        assert_num(call2("MROUND", 1.3, 0.2), 1.4);
        assert_eq!(call2("MROUND", 5.0, -2.0), ve(Num));
        assert_num(call1("EVEN", -1.0), -2.0);
        assert_num(call1("ODD", 2.0), 3.0);
        assert_num(call1("ODD", 0.0), 1.0);
        assert_eq!(call2("ATAN2", 0.0, 0.0), ve(Div0));
        assert_eq!(call1("ACOSH", 0.5), ve(Num));
        assert_num(Mock::new().call("RANDBETWEEN", &[n(1.0), n(100.0)]), 51.0);
        assert_num(Mock::new().call("RAND", &[]), 0.5);
        assert_eq!(Mock::new().call("ABS", &[t("x")]), ve(Value));
        assert_num(Mock::new().call("ABS", &[b(true)]), 1.0);
    }

    #[test]
    fn lifting() {
        let m = Mock::new();
        let v = m.call("ABS", &[arr(vec![vec![vn(-1.0), vn(-2.0)]])]);
        match v {
            Value::Array(a) => assert_eq!(a.data, vec![vn(1.0), vn(2.0)]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn subtotal_aggregate() {
        let mut m = Mock::new();
        m.col("A1", vec![vn(120.), vn(10.), vn(150.), vn(23.)]);
        assert_num(m.call("SUBTOTAL", &[n(9.0), r("A1:A4")]), 303.0);
        assert_num(m.call("SUBTOTAL", &[n(101.0), r("A1:A4")]), 75.75);
        assert_eq!(m.call("SUBTOTAL", &[n(12.0), r("A1:A4")]), ve(Value));
        m.set("A5", ve(Div0));
        assert_eq!(m.call("AGGREGATE", &[n(4.0), n(0.0), r("A1:A5")]), ve(Div0));
        assert_num(m.call("AGGREGATE", &[n(4.0), n(6.0), r("A1:A5")]), 150.0);
        assert_num(
            m.call("AGGREGATE", &[n(14.0), n(6.0), r("A1:A5"), n(2.0)]),
            120.0,
        );
        assert_eq!(
            m.call("AGGREGATE", &[n(14.0), n(6.0), r("A1:A5")]),
            ve(Value)
        );
        assert_eq!(
            m.call("AGGREGATE", &[n(20.0), n(6.0), r("A1:A5")]),
            ve(Value)
        );
        assert_eq!(
            m.call("AGGREGATE", &[n(1.0), n(8.0), r("A1:A5")]),
            ve(Value)
        );
        assert_num(m.call("AGGREGATE", &[n(3.0), n(6.0), r("A1:A5")]), 4.0);
        assert_num(m.call("AGGREGATE", &[n(3.0), n(4.0), r("A1:A5")]), 5.0);
    }

    #[test]
    fn golden_math() {
        crate::stat::golden::run_file("math.toml");
        assert!(crate::stat::golden::count("math.toml") >= 220);
    }
}
