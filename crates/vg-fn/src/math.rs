//! Math and trigonometry worksheet functions: SUM SUMIF SUMIFS SUMPRODUCT SUMSQ PRODUCT ABS SIGN
//! INT TRUNC ROUND ROUNDUP ROUNDDOWN MROUND CEILING CEILING.MATH FLOOR FLOOR.MATH EVEN ODD MOD
//! QUOTIENT POWER SQRT SQRTPI EXP LN LOG LOG10 PI RAND RANDBETWEEN FACT FACTDOUBLE COMBIN PERMUT
//! GCD LCM SIN COS TAN ASIN ACOS ATAN ATAN2 SINH COSH TANH ASINH ACOSH ATANH DEGREES RADIANS
//! SUBTOTAL AGGREGATE, matrix functions MMULT MDETERM MINVERSE MUNIT, SUMX2MY2 SUMX2PY2 SUMXMY2
//! SERIESSUM MULTINOMIAL COMBINA PERMUTATIONA, ROMAN ARABIC BASE DECIMAL, reciprocal trigonometry
//! COT COTH CSC CSCH SEC SECH ACOT ACOTH and CEILING.PRECISE FLOOR.PRECISE ISO.CEILING.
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
use crate::util::{
    fold_numbers, lift, lift_arrays, num, num_r, opt_num, scalar, spec, text, to_int, to_num,
    to_text, Area, R,
};
use std::sync::Arc;
use vg_core::{Arg, ArrayVal, CallCtx, ErrorKind, FnFlags, FnSpec, Registry, Value};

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
    r.register(x(spec("PERCENTOF", 2, 2, f_percentof), "_xlfn.PERCENTOF"));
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
    let arr = |s: FnSpec| FnSpec {
        flags: FnFlags::ARRAY_NATIVE,
        ..s
    };
    r.register(arr(spec("MMULT", 2, 2, f_mmult)));
    r.register(arr(spec("MDETERM", 1, 1, f_mdeterm)));
    r.register(arr(spec("MINVERSE", 1, 1, f_minverse)));
    r.register(arr(x(spec("MUNIT", 1, 1, f_munit), "_xlfn.MUNIT")));
    r.register(spec("SUMX2MY2", 2, 2, f_sumx2my2));
    r.register(spec("SUMX2PY2", 2, 2, f_sumx2py2));
    r.register(spec("SUMXMY2", 2, 2, f_sumxmy2));
    r.register(spec("SERIESSUM", 4, 4, f_seriessum));
    r.register(spec("MULTINOMIAL", 1, 255, f_multinomial));
    r.register(x(spec("COMBINA", 2, 2, f_combina), "_xlfn.COMBINA"));
    r.register(x(
        spec("PERMUTATIONA", 2, 2, f_permutationa),
        "_xlfn.PERMUTATIONA",
    ));
    r.register(spec("ROMAN", 1, 2, f_roman));
    r.register(x(spec("ARABIC", 1, 1, f_arabic), "_xlfn.ARABIC"));
    r.register(x(spec("BASE", 2, 3, f_base), "_xlfn.BASE"));
    r.register(x(spec("DECIMAL", 2, 2, f_decimal), "_xlfn.DECIMAL"));
    r.register(x(spec("COT", 1, 1, f_cot), "_xlfn.COT"));
    r.register(x(spec("COTH", 1, 1, f_coth), "_xlfn.COTH"));
    r.register(x(spec("CSC", 1, 1, f_csc), "_xlfn.CSC"));
    r.register(x(spec("CSCH", 1, 1, f_csch), "_xlfn.CSCH"));
    r.register(x(spec("SEC", 1, 1, f_sec), "_xlfn.SEC"));
    r.register(x(spec("SECH", 1, 1, f_sech), "_xlfn.SECH"));
    r.register(x(spec("ACOT", 1, 1, f_acot), "_xlfn.ACOT"));
    r.register(x(spec("ACOTH", 1, 1, f_acoth), "_xlfn.ACOTH"));
    r.register(x(
        spec("CEILING.PRECISE", 1, 2, f_ceiling_precise),
        "_xlfn.CEILING.PRECISE",
    ));
    r.register(x(
        spec("FLOOR.PRECISE", 1, 2, f_floor_precise),
        "_xlfn.FLOOR.PRECISE",
    ));
    r.register(x(
        spec("ISO.CEILING", 1, 2, f_ceiling_precise),
        "_xlfn.ISO.CEILING",
    ));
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

/// PERCENTOF(data_subset, data_all): SUM(data_subset) / SUM(data_all); #DIV/0! when the
/// second sum is 0. Arguments are read like SUM's.
fn f_percentof(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let (mut part, mut all) = (0.0, 0.0);
    try_v!(fold_numbers(c, &a[..1], &mut |x| part += x));
    try_v!(fold_numbers(c, &a[1..], &mut |x| all += x));
    if all == 0.0 {
        return Value::Error(ErrorKind::Div0);
    }
    num(part / all)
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
    lift_arrays(c, a, stat::IF_CRIT, &|c, a| num(try_v!(stat::sumif(c, a))))
}

fn f_sumifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, stat::IFS_CRIT, &|c, a| {
        num(try_v!(stat::sumifs(c, a)))
    })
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

// ---------------------------------------------------------------------------------------------
// Matrix functions.

/// Largest matrix (in cells) the matrix functions accept; bigger inputs => #VALUE!.
const MAX_MATRIX_CELLS: u64 = 1 << 22;

/// Most multiply-adds a matrix function may perform (keeps MMULT/MDETERM/MINVERSE of huge
/// inputs from stalling a recalc); beyond it => #NUM!.
const MAX_MATRIX_WORK: u64 = 1 << 31;

/// True when `a * b * c` exceeds [`MAX_MATRIX_WORK`].
fn too_much_work(a: usize, b: usize, c: usize) -> bool {
    (a as u64).saturating_mul(b as u64).saturating_mul(c as u64) > MAX_MATRIX_WORK
}

/// A dense row-major matrix of numbers.
struct Matrix {
    rows: usize,
    cols: usize,
    data: Vec<f64>,
}

impl Matrix {
    fn at(&self, r: usize, c: usize) -> f64 {
        self.data[r * self.cols + c]
    }
}

/// Reads an argument as a numeric matrix: every element must be a number (empty cells, text and
/// logical values => #VALUE!, error values propagate).
fn matrix(c: &CallCtx<'_>, a: &Arg) -> R<Matrix> {
    let ar = Area::of(c, a);
    let (rows, cols) = (ar.rows(), ar.cols());
    if rows == 0 || cols == 0 || rows.saturating_mul(cols) > MAX_MATRIX_CELLS {
        return Err(ErrorKind::Value);
    }
    let mut data = Vec::with_capacity((rows * cols) as usize);
    for r in 0..rows {
        for col in 0..cols {
            match ar.get(r, col) {
                Value::Number(x) => data.push(x),
                Value::Error(e) => return Err(e),
                _ => return Err(ErrorKind::Value),
            }
        }
    }
    Ok(Matrix {
        rows: rows as usize,
        cols: cols as usize,
        data,
    })
}

/// Builds an array result, normalising every element (NaN/Inf => #NUM!).
fn matrix_value(rows: usize, cols: usize, data: Vec<f64>) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: rows as u32,
        cols: cols as u32,
        data: data.into_iter().map(num).collect(),
    }))
}

/// MMULT(array1, array2): matrix product; columns of array1 must equal rows of array2.
fn f_mmult(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let x = try_v!(matrix(c, &a[0]));
    let y = try_v!(matrix(c, &a[1]));
    if x.cols != y.rows {
        return Value::Error(ErrorKind::Value);
    }
    if too_much_work(x.rows, x.cols, y.cols) {
        return Value::Error(ErrorKind::Num);
    }
    let mut out = vec![0.0; x.rows * y.cols];
    for i in 0..x.rows {
        for j in 0..y.cols {
            let mut s = 0.0;
            for k in 0..x.cols {
                s += x.at(i, k) * y.at(k, j);
            }
            out[i * y.cols + j] = s;
        }
    }
    matrix_value(x.rows, y.cols, out)
}

/// LU decomposition with partial pivoting of a square matrix: returns the determinant.
fn determinant(m: &Matrix) -> f64 {
    let n = m.rows;
    let mut a = m.data.clone();
    let mut det = 1.0;
    for k in 0..n {
        let p = (k..n)
            .max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs()))
            .unwrap_or(k);
        if a[p * n + k] == 0.0 {
            return 0.0;
        }
        if p != k {
            for j in 0..n {
                a.swap(k * n + j, p * n + j);
            }
            det = -det;
        }
        let piv = a[k * n + k];
        det *= piv;
        for i in k + 1..n {
            let f = a[i * n + k] / piv;
            if f != 0.0 {
                for j in k..n {
                    a[i * n + j] -= f * a[k * n + j];
                }
            }
        }
    }
    det
}

/// MDETERM(array): determinant of a square matrix (non-square => #VALUE!).
fn f_mdeterm(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let m = try_v!(matrix(c, &a[0]));
    if m.rows != m.cols {
        return Value::Error(ErrorKind::Value);
    }
    if too_much_work(m.rows, m.rows, m.rows) {
        return Value::Error(ErrorKind::Num);
    }
    num(determinant(&m))
}

/// Gauss-Jordan inverse with partial pivoting; a zero pivot (singular matrix) => #NUM!.
fn inverse(m: &Matrix) -> R<Vec<f64>> {
    let n = m.rows;
    let mut a = m.data.clone();
    let mut inv = vec![0.0; n * n];
    for i in 0..n {
        inv[i * n + i] = 1.0;
    }
    for k in 0..n {
        let p = (k..n)
            .max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs()))
            .unwrap_or(k);
        if a[p * n + k] == 0.0 {
            return Err(ErrorKind::Num);
        }
        if p != k {
            for j in 0..n {
                a.swap(k * n + j, p * n + j);
                inv.swap(k * n + j, p * n + j);
            }
        }
        let piv = a[k * n + k];
        for j in 0..n {
            a[k * n + j] /= piv;
            inv[k * n + j] /= piv;
        }
        for i in 0..n {
            if i == k {
                continue;
            }
            let f = a[i * n + k];
            if f != 0.0 {
                for j in 0..n {
                    a[i * n + j] -= f * a[k * n + j];
                    inv[i * n + j] -= f * inv[k * n + j];
                }
            }
        }
    }
    if inv.iter().any(|x| !x.is_finite()) {
        return Err(ErrorKind::Num);
    }
    Ok(inv)
}

/// MINVERSE(array): inverse of a square matrix (non-square => #VALUE!, singular => #NUM!).
fn f_minverse(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let m = try_v!(matrix(c, &a[0]));
    if m.rows != m.cols {
        return Value::Error(ErrorKind::Value);
    }
    if too_much_work(m.rows, m.rows, m.rows) {
        return Value::Error(ErrorKind::Num);
    }
    let inv = try_v!(inverse(&m));
    matrix_value(m.rows, m.cols, inv)
}

/// MUNIT(dimension): identity matrix; dimension < 1 => #VALUE!.
fn f_munit(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let d = try_v!(to_num(&scalar(c, &a[0])).and_then(to_int));
    if d < 1 {
        return Value::Error(ErrorKind::Value);
    }
    if (d as u64).saturating_mul(d as u64) > MAX_MATRIX_CELLS {
        return Value::Error(ErrorKind::Num);
    }
    let n = d as usize;
    let mut data = vec![0.0; n * n];
    for i in 0..n {
        data[i * n + i] = 1.0;
    }
    matrix_value(n, n, data)
}

// ---------------------------------------------------------------------------------------------
// Pairwise sums and series.

/// Index (row-major) past the last element of `ar` that can hold data.
fn data_len(ar: &Area<'_>) -> u64 {
    if ar.is_ref() {
        ar.eff_rows().min(ar.rows()) * ar.cols()
    } else {
        ar.len()
    }
}

/// Sums `f(x, y)` over element pairs of two equally-sized arrays. The element counts must match
/// (#N/A); pairs where either value is not a number are skipped; error values propagate.
fn pair_sum(c: &CallCtx<'_>, a: &[Arg], f: fn(f64, f64) -> f64) -> Value {
    let x = Area::of(c, &a[0]);
    let y = Area::of(c, &a[1]);
    if x.len() != y.len() {
        return Value::Error(ErrorKind::NA);
    }
    let end = data_len(&x).max(data_len(&y)).min(x.len());
    let mut s = 0.0;
    for i in 0..end {
        match (x.get_linear(i), y.get_linear(i)) {
            (Value::Error(e), _) | (_, Value::Error(e)) => return Value::Error(e),
            (Value::Number(p), Value::Number(q)) => s += f(p, q),
            _ => {}
        }
    }
    num(s)
}

fn f_sumx2my2(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pair_sum(c, a, |x, y| x * x - y * y)
}

fn f_sumx2py2(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pair_sum(c, a, |x, y| x * x + y * y)
}

fn f_sumxmy2(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pair_sum(c, a, |x, y| (x - y) * (x - y))
}

/// SERIESSUM(x, n, m, coefficients): sum of a_i * x^(n + i*m). Non-numeric coefficients
/// => #VALUE!; empty cells contribute nothing.
fn f_seriessum(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let x = try_v!(to_num(&scalar(c, &a[0])));
    let n = try_v!(to_num(&scalar(c, &a[1])));
    let m = try_v!(to_num(&scalar(c, &a[2])));
    let coef = Area::of(c, &a[3]);
    let end = data_len(&coef);
    let mut s = 0.0;
    for i in 0..end {
        let k = match coef.get_linear(i) {
            Value::Number(k) => k,
            Value::Error(e) => return Value::Error(e),
            Value::Empty if coef.is_ref() => continue,
            Value::Text(_) | Value::Bool(_) | Value::Empty | Value::Array(_) => {
                return Value::Error(ErrorKind::Value)
            }
        };
        let p = try_v!(power(x, n + i as f64 * m));
        s += k * p;
    }
    num(s)
}

/// MULTINOMIAL(n1, ...): (n1 + n2 + ...)! / (n1! n2! ...) for truncated arguments; a negative
/// argument => #NUM!.
fn f_multinomial(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut v = Vec::new();
    try_v!(fold_numbers(c, a, &mut |x| v.push(x.trunc())));
    if v.iter().any(|&x| x < 0.0) {
        return Value::Error(ErrorKind::Num);
    }
    // Product of binomials C(s_i, n_i) with s_i the running sum.
    let mut total = 0.0;
    let mut r = 1.0;
    for k in v {
        total += k;
        let kk = k.min(total - k);
        let mut i = 1.0;
        while i <= kk {
            r = r * (total - kk + i) / i;
            if !r.is_finite() {
                return Value::Error(ErrorKind::Num);
            }
            i += 1.0;
        }
        r = libm::round(r);
    }
    num(r)
}

/// COMBINA(n, k): combinations with repetition, COMBIN(n + k - 1, k).
fn combina(n: f64, k: f64) -> R<f64> {
    let (n, k) = (n.trunc(), k.trunc());
    guard(n < 0.0 || k < 0.0, ErrorKind::Num)?;
    if k == 0.0 {
        return Ok(1.0);
    }
    if n == 0.0 {
        return Ok(0.0);
    }
    let top = n + k - 1.0;
    let kk = k.min(top - k);
    let mut r = 1.0;
    let mut i = 1.0;
    while i <= kk {
        r = r * (top - kk + i) / i;
        guard(!r.is_finite(), ErrorKind::Num)?;
        i += 1.0;
    }
    ok(libm::round(r))
}
binary!(f_combina, combina);

/// PERMUTATIONA(n, k): permutations with repetition, n^k for truncated arguments.
fn permutationa(n: f64, k: f64) -> R<f64> {
    let (n, k) = (n.trunc(), k.trunc());
    guard(n < 0.0 || k < 0.0, ErrorKind::Num)?;
    if k == 0.0 {
        return Ok(1.0);
    }
    ok(libm::pow(n, k))
}
binary!(f_permutationa, permutationa);

// ---------------------------------------------------------------------------------------------
// ROMAN / ARABIC / BASE / DECIMAL.

/// Roman numeral of `n` (0..=3999) in Excel's `form` 0 (classic) to 4 (most simplified).
pub fn roman(n: u32, form: u32) -> String {
    const CH: [char; 7] = ['M', 'D', 'C', 'L', 'X', 'V', 'I'];
    const VAL: [u32; 7] = [1000, 500, 100, 50, 10, 5, 1];
    const MAX: usize = 6;
    let mut out = String::new();
    let mut v = n;
    for i in 0..=MAX / 2 {
        let mut idx = 2 * i;
        let digit = v / VAL[idx];
        if digit % 5 == 4 {
            // Subtractive pair: the smaller symbol may move further right the simpler the form.
            let idx2 = if digit == 4 { idx - 1 } else { idx - 2 };
            let mut steps = 0;
            while steps < form && idx < MAX {
                steps += 1;
                if VAL[idx2] - VAL[idx + 1] <= v {
                    idx += 1;
                } else {
                    steps = form;
                }
            }
            out.push(CH[idx]);
            out.push(CH[idx2]);
            v = v + VAL[idx] - VAL[idx2];
        } else {
            if digit > 4 {
                out.push(CH[idx - 1]);
            }
            for _ in 0..digit % 5 {
                out.push(CH[idx]);
            }
            v %= VAL[idx];
        }
    }
    out
}

fn roman_value(v: &[Value]) -> R<Value> {
    let n = to_num(&v[0])?.trunc();
    if !(0.0..=3999.0).contains(&n) {
        return Err(ErrorKind::Value);
    }
    let form = match v.get(1) {
        None | Some(Value::Empty) | Some(Value::Bool(true)) => 0.0,
        Some(Value::Bool(false)) => 4.0,
        Some(x) => to_num(x)?.trunc(),
    };
    if !(0.0..=4.0).contains(&form) {
        return Err(ErrorKind::Value);
    }
    Ok(text(roman(n as u32, form as u32)))
}

/// ROMAN(number, [form]): number 0..3999 (else #VALUE!); form 0-4, TRUE = 0, FALSE = 4.
fn f_roman(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| roman_value(v).unwrap_or_else(Value::Error))
}

/// Value of a Roman numeral: case-insensitive, surrounding spaces ignored, optional leading
/// minus, "" = 0; a symbol smaller than the largest one to its right is subtracted.
pub fn arabic(s: &str) -> R<f64> {
    let s = s.trim_matches(' ');
    if s.chars().count() > 255 {
        return Err(ErrorKind::Value);
    }
    let (neg, body) = match s.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, s),
    };
    let mut total = 0i64;
    let mut max = 0i64;
    for ch in body.chars().rev() {
        let v = match ch.to_ascii_uppercase() {
            'I' => 1,
            'V' => 5,
            'X' => 10,
            'L' => 50,
            'C' => 100,
            'D' => 500,
            'M' => 1000,
            _ => return Err(ErrorKind::Value),
        };
        if v < max {
            total -= v;
        } else {
            total += v;
            max = v;
        }
    }
    Ok(if neg { -total as f64 } else { total as f64 })
}

/// ARABIC(text): Roman numeral to number (invalid text => #VALUE!).
fn f_arabic(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        let r = match &v[0] {
            Value::Number(_) | Value::Bool(_) => Err(ErrorKind::Value),
            x => to_text(x).and_then(|s| arabic(&s)),
        };
        match r {
            Ok(x) => num(x),
            Err(e) => Value::Error(e),
        }
    })
}

const TWO_53: f64 = 9_007_199_254_740_992.0;
const DIGITS36: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn base_value(v: &[Value]) -> R<Value> {
    let n = to_num(&v[0])?.trunc();
    let radix = to_num(&v[1])?.trunc();
    let min_len = match v.get(2) {
        None | Some(Value::Empty) => 0.0,
        Some(x) => to_num(x)?.trunc(),
    };
    if !(0.0..TWO_53).contains(&n) || !(2.0..=36.0).contains(&radix) {
        return Err(ErrorKind::Num);
    }
    if !(0.0..=255.0).contains(&min_len) {
        return Err(ErrorKind::Num);
    }
    let (mut x, radix) = (n as u64, radix as u64);
    let mut digits = Vec::new();
    loop {
        digits.push(DIGITS36[(x % radix) as usize]);
        x /= radix;
        if x == 0 {
            break;
        }
    }
    while digits.len() < min_len as usize {
        digits.push(b'0');
    }
    digits.reverse();
    Ok(text(String::from_utf8_lossy(&digits)))
}

/// BASE(number, radix, [min_length]): number 0..2^53, radix 2..36, min_length 0..255
/// (else #NUM!).
fn f_base(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b111, &|v| base_value(v).unwrap_or_else(Value::Error))
}

/// Parses `s` in `radix` (2..=36, case-insensitive digits). Invalid digit or result >= 2^53
/// => #NUM!; longer than 255 characters => #VALUE!.
pub fn decimal(s: &str, radix: u32) -> R<f64> {
    if s.chars().count() > 255 {
        return Err(ErrorKind::Value);
    }
    let mut v = 0.0f64;
    for ch in s.chars() {
        let d = ch
            .to_digit(36)
            .filter(|&d| d < radix)
            .ok_or(ErrorKind::Num)?;
        v = v * radix as f64 + d as f64;
        guard(v >= TWO_53, ErrorKind::Num)?;
    }
    Ok(v)
}

/// DECIMAL(text, radix): text in base `radix` (2..36, else #NUM!) to a number.
fn f_decimal(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 0b11, &|v| {
        let r = (|| {
            let s = to_text(&v[0])?;
            let radix = to_num(&v[1])?.trunc();
            guard(!(2.0..=36.0).contains(&radix), ErrorKind::Num)?;
            decimal(&s, radix as u32)
        })();
        match r {
            Ok(x) => num(x),
            Err(e) => Value::Error(e),
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Reciprocal trigonometry and precise rounding.

/// Reciprocal of `x`: 0 => #DIV/0!.
fn recip(x: f64) -> R<f64> {
    guard(x == 0.0, ErrorKind::Div0)?;
    ok(1.0 / x)
}

unary!(f_cot, |x: f64| {
    guard(x == 0.0, ErrorKind::Div0)?;
    recip(libm::tan(trig_arg(x)?))
});
unary!(f_coth, |x: f64| {
    guard(x == 0.0, ErrorKind::Div0)?;
    recip(libm::tanh(trig_arg(x)?))
});
unary!(f_csc, |x: f64| {
    guard(x == 0.0, ErrorKind::Div0)?;
    recip(libm::sin(trig_arg(x)?))
});
unary!(f_csch, |x: f64| {
    guard(x == 0.0, ErrorKind::Div0)?;
    recip(libm::sinh(trig_arg(x)?))
});
unary!(f_sec, |x: f64| recip(libm::cos(trig_arg(x)?)));
unary!(f_sech, |x: f64| {
    let ch = libm::cosh(trig_arg(x)?);
    // cosh overflows for |x| > ~710, where SECH underflows to 0.
    ok(if ch.is_finite() { 1.0 / ch } else { 0.0 })
});
unary!(f_acot, |x: f64| ok(
    std::f64::consts::FRAC_PI_2 - libm::atan(x)
));
unary!(f_acoth, |x: f64| {
    guard(x.abs() <= 1.0, ErrorKind::Num)?;
    ok(0.5 * libm::log((x + 1.0) / (x - 1.0)))
});

/// CEILING.PRECISE / ISO.CEILING: rounds up (toward +infinity) to a multiple of |significance|.
fn f_ceiling_precise(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(1.0)], &|x| {
        let (n, sig) = (x[0], x[1]);
        if n == 0.0 || sig == 0.0 {
            return Ok(0.0);
        }
        to_multiple(n, sig, n > 0.0)
    })
}

/// FLOOR.PRECISE: rounds down (toward -infinity) to a multiple of |significance|.
fn f_floor_precise(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    nfn(c, a, &[None, Some(1.0)], &|x| {
        let (n, sig) = (x[0], x[1]);
        if n == 0.0 || sig == 0.0 {
            return Ok(0.0);
        }
        to_multiple(n, sig, n < 0.0)
    })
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
    fn percentof() {
        let mut m = Mock::new();
        // A1:A5 = -5, 15, 30, "5", TRUE: text and logicals in a range are ignored, as by SUM.
        m.col(
            "A1",
            vec![vn(-5.0), vn(15.0), vn(30.0), vt("5"), Value::Bool(true)],
        );
        assert_num(m.call("PERCENTOF", &[r("A3"), r("A1:A5")]), 0.75);
        assert_num(m.call("PERCENTOF", &[r("A2:A3"), r("A1:A3")]), 1.125);
        assert_num(m.call("PERCENTOF", &[n(1.0), n(4.0)]), 0.25);
        assert_eq!(m.call("PERCENTOF", &[r("A1"), r("A4:A5")]), ve(Div0));
        assert_eq!(m.call("PERCENTOF", &[r("A1"), t("x")]), ve(Value));
        m.set("B1", ve(NA));
        assert_eq!(m.call("PERCENTOF", &[r("B1"), r("A1:A3")]), ve(NA));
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

    fn arr_data(v: Value) -> (u32, u32, Vec<Value>) {
        match v {
            Value::Array(a) => (a.rows, a.cols, a.data.clone()),
            other => panic!("not an array: {other:?}"),
        }
    }

    fn nums(rows: &[&[f64]]) -> vg_core::Arg {
        arr(rows
            .iter()
            .map(|r| r.iter().map(|&x| vn(x)).collect())
            .collect())
    }

    #[test]
    fn matrices() {
        let m = Mock::new();
        let (rr, cc, d) = arr_data(m.call(
            "MMULT",
            &[nums(&[&[1., 3.], &[7., 2.]]), nums(&[&[2., 0.], &[0., 2.]])],
        ));
        assert_eq!((rr, cc), (2, 2));
        assert_eq!(d, vec![vn(2.), vn(6.), vn(14.), vn(4.)]);
        assert_eq!(
            m.call("MMULT", &[nums(&[&[1., 2.]]), nums(&[&[1., 2.]])]),
            ve(Value)
        );
        assert_eq!(
            m.call(
                "MMULT",
                &[arr(vec![vec![vn(1.), vt("x")]]), nums(&[&[1.], &[2.]])]
            ),
            ve(Value)
        );
        let (_, _, d) = arr_data(m.call("MMULT", &[n(2.0), n(3.0)]));
        assert_eq!(d, vec![vn(6.)]);
        let mut mm = Mock::new();
        mm.col("A1", vec![vn(1.), vn(2.)]);
        // A2 present, B1:B2 empty => #VALUE!
        assert_eq!(mm.call("MMULT", &[r("A1:A2"), r("B1:C1")]), ve(Value));

        assert_num(
            m.call(
                "MDETERM",
                &[nums(&[
                    &[1., 3., 8., 5.],
                    &[1., 3., 6., 1.],
                    &[1., 1., 1., 0.],
                    &[7., 3., 10., 2.],
                ])],
            ),
            88.0,
        );
        assert_num(m.call("MDETERM", &[nums(&[&[3., 6.], &[1., 1.]])]), -3.0);
        assert_num(m.call("MDETERM", &[nums(&[&[1., 2.], &[2., 4.]])]), 0.0);
        assert_eq!(
            m.call("MDETERM", &[nums(&[&[1., 2., 3.], &[4., 5., 6.]])]),
            ve(Value)
        );

        let (_, _, d) = arr_data(m.call("MINVERSE", &[nums(&[&[4., -1.], &[2., 0.]])]));
        assert_eq!(d, vec![vn(0.), vn(0.5), vn(-1.), vn(2.)]);
        let (_, _, d) = arr_data(m.call(
            "MINVERSE",
            &[nums(&[&[1., 2., 1.], &[3., 4., -1.], &[0., 2., 0.]])],
        ));
        let want = [0.25, 0.25, -0.75, 0., 0., 0.5, 0.75, -0.25, -0.25];
        for (g, w) in d.into_iter().zip(want) {
            assert_num(g, w);
        }
        assert_eq!(
            m.call("MINVERSE", &[nums(&[&[1., 2.], &[2., 4.]])]),
            ve(Num)
        );
        assert_eq!(m.call("MINVERSE", &[nums(&[&[1., 2.]])]), ve(Value));

        let (rr, cc, d) = arr_data(m.call("MUNIT", &[n(3.0)]));
        assert_eq!((rr, cc), (3, 3));
        assert_eq!(d[0], vn(1.));
        assert_eq!(d[1], vn(0.));
        assert_eq!(d[4], vn(1.));
        assert_eq!(m.call("MUNIT", &[n(0.0)]), ve(Value));
        assert_eq!(m.call("MUNIT", &[t("a")]), ve(Value));
    }

    #[test]
    fn pair_sums_and_series() {
        let m = Mock::new();
        let a = nums(&[&[2., 3., 9., 1., 8., 7., 5.]]);
        let b2 = nums(&[&[6., 5., 11., 7., 5., 4., 4.]]);
        assert_num(m.call("SUMX2MY2", &[a.clone(), b2.clone()]), -55.0);
        assert_num(m.call("SUMX2PY2", &[a.clone(), b2.clone()]), 521.0);
        assert_num(m.call("SUMXMY2", &[a.clone(), b2]), 79.0);
        assert_eq!(m.call("SUMXMY2", &[a, nums(&[&[1., 2.]])]), ve(NA));
        let mut mm = Mock::new();
        mm.col("A1", vec![vn(1.), vt("x"), vn(3.)]);
        mm.col("B1", vec![vn(2.), vn(5.), Value::Empty]);
        assert_num(mm.call("SUMXMY2", &[r("A1:A3"), r("B1:B3")]), 1.0);
        mm.set("B3", ve(Div0));
        assert_eq!(mm.call("SUMXMY2", &[r("A1:A3"), r("B1:B3")]), ve(Div0));

        let pi4 = std::f64::consts::PI / 4.0;
        let co = nums(&[&[1.], &[-0.5], &[1. / 24.], &[-1. / 720.]]);
        let v = m.call("SERIESSUM", &[n(pi4), n(0.), n(2.), co]);
        match v {
            Value::Number(x) => assert!((x - 0.707103215).abs() < 1e-9, "{x}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            m.call(
                "SERIESSUM",
                &[n(1.), n(0.), n(1.), arr(vec![vec![vn(1.), vt("a")]])]
            ),
            ve(Value)
        );
        assert_num(m.call("MULTINOMIAL", &[n(2.), n(3.), n(4.)]), 1260.0);
        assert_num(m.call("MULTINOMIAL", &[n(0.)]), 1.0);
        assert_eq!(m.call("MULTINOMIAL", &[n(-1.), n(2.)]), ve(Num));
        assert_eq!(m.call("MULTINOMIAL", &[n(1000.), n(1000.)]), ve(Num));
        assert_num(call2("COMBINA", 4.0, 3.0), 20.0);
        assert_num(call2("COMBINA", 10.0, 3.0), 220.0);
        assert_num(call2("COMBINA", 0.0, 0.0), 1.0);
        assert_eq!(call2("COMBINA", -1.0, 2.0), ve(Num));
        assert_num(call2("PERMUTATIONA", 3.0, 2.0), 9.0);
        assert_num(call2("PERMUTATIONA", 2.0, 2.0), 4.0);
        assert_eq!(call2("PERMUTATIONA", 2.0, -1.0), ve(Num));
    }

    #[test]
    fn roman_arabic() {
        let want = ["CDXCIX", "LDVLIV", "XDIX", "VDIV", "ID"];
        for (f, w) in want.iter().enumerate() {
            assert_eq!(super::roman(499, f as u32), *w);
        }
        assert_eq!(super::roman(1999, 0), "MCMXCIX");
        assert_eq!(super::roman(1999, 4), "MIM");
        assert_eq!(super::roman(3999, 0), "MMMCMXCIX");
        assert_eq!(super::roman(0, 0), "");
        for n in 1..=3999 {
            for f in 0..=4 {
                let s = super::roman(n, f);
                assert_eq!(super::arabic(&s), Ok(n as f64), "{n} form {f}: {s}");
            }
        }
        let m = Mock::new();
        assert_eq!(m.call("ROMAN", &[n(499.0), b(false)]), vt("ID"));
        assert_eq!(m.call("ROMAN", &[n(499.0), b(true)]), vt("CDXCIX"));
        assert_eq!(m.call("ROMAN", &[n(4000.0)]), ve(Value));
        assert_eq!(m.call("ROMAN", &[n(-1.0)]), ve(Value));
        assert_eq!(m.call("ROMAN", &[n(5.0), n(5.0)]), ve(Value));
        assert_num(m.call("ARABIC", &[t("mcmxii")]), 1912.0);
        assert_num(m.call("ARABIC", &[t(" -LVII ")]), -57.0);
        assert_num(m.call("ARABIC", &[t("")]), 0.0);
        assert_eq!(m.call("ARABIC", &[t("ABC")]), ve(Value));
        assert_eq!(m.call("ARABIC", &[n(5.0)]), ve(Value));
    }

    #[test]
    fn base_decimal() {
        let m = Mock::new();
        assert_eq!(m.call("BASE", &[n(7.), n(2.)]), vt("111"));
        assert_eq!(m.call("BASE", &[n(100.), n(16.)]), vt("64"));
        assert_eq!(m.call("BASE", &[n(15.), n(2.), n(10.)]), vt("0000001111"));
        assert_eq!(m.call("BASE", &[n(0.), n(36.)]), vt("0"));
        assert_eq!(m.call("BASE", &[n(-1.), n(2.)]), ve(Num));
        assert_eq!(m.call("BASE", &[n(1.), n(37.)]), ve(Num));
        assert_eq!(m.call("BASE", &[n(1.), n(2.), n(256.)]), ve(Num));
        assert_num(m.call("DECIMAL", &[t("FF"), n(16.)]), 255.0);
        assert_num(m.call("DECIMAL", &[n(111.), n(2.)]), 7.0);
        assert_num(m.call("DECIMAL", &[t("zap"), n(36.)]), 45745.0);
        assert_eq!(m.call("DECIMAL", &[t("12"), n(2.)]), ve(Num));
        assert_eq!(m.call("DECIMAL", &[t("1"), n(1.)]), ve(Num));
    }

    #[test]
    fn reciprocal_trig_and_precise() {
        let close = |v: Value, w: f64| match v {
            Value::Number(x) => assert!((x - w).abs() <= 1e-8 * w.abs(), "{x} vs {w}"),
            other => panic!("{other:?}"),
        };
        close(call1("COT", 30.0), -0.156119952);
        close(call1("COTH", 2.0), 1.037314721);
        close(call1("CSC", 15.0), 1.537780562);
        close(call1("CSCH", 1.5), 0.469642441);
        close(call1("SEC", 45.0), 1.903594407);
        match call1("SECH", 45.0) {
            Value::Number(x) => assert!((x / 5.72504e-20 - 1.0).abs() < 1e-5),
            other => panic!("{other:?}"),
        }
        close(call1("ACOT", 2.0), 0.463647609);
        close(call1("ACOTH", 6.0), 0.168236118);
        assert_eq!(call1("COT", 0.0), ve(Div0));
        assert_eq!(call1("CSCH", 0.0), ve(Div0));
        assert_eq!(call1("ACOTH", 0.5), ve(Num));
        assert_eq!(call1("SEC", 2f64.powi(27)), ve(Num));
        assert_num(call1("CEILING.PRECISE", 4.3), 5.0);
        assert_num(call1("CEILING.PRECISE", -4.3), -4.0);
        assert_num(call2("CEILING.PRECISE", 4.3, -2.0), 6.0);
        assert_num(call2("CEILING.PRECISE", -4.3, -2.0), -4.0);
        assert_num(call2("ISO.CEILING", -4.3, 2.0), -4.0);
        assert_num(call2("FLOOR.PRECISE", -3.2, -1.0), -4.0);
        assert_num(call2("FLOOR.PRECISE", 3.2, -1.0), 3.0);
        assert_num(call1("FLOOR.PRECISE", 3.2), 3.0);
        assert_num(call2("FLOOR.PRECISE", 3.2, 0.0), 0.0);
    }

    #[test]
    fn sumproduct_array_expression() {
        // SUMPRODUCT((A1:A3>1)*(B1:B3)): the evaluator hands the computed array to SUMPRODUCT.
        let m = Mock::new();
        let cond = arr(vec![vec![vn(0.)], vec![vn(20.)], vec![vn(30.)]]);
        assert_num(m.call("SUMPRODUCT", &[cond]), 50.0);
    }

    #[test]
    fn golden_math() {
        crate::stat::golden::run_file("math.toml");
        assert!(crate::stat::golden::count("math.toml") >= 220);
    }
}
