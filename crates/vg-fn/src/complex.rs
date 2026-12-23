//! Complex-number (Analysis ToolPak) functions: COMPLEX, IMREAL, IMAGINARY, IMABS, IMARGUMENT,
//! IMCONJUGATE, IMSUM, IMSUB, IMPRODUCT, IMDIV, IMPOWER, IMSQRT, IMEXP, IMLN, IMLOG10, IMLOG2,
//! IMSIN, IMCOS, IMTAN, IMSEC, IMCSC, IMCOT, IMSINH, IMCOSH, IMSECH, IMCSCH.
//!
//! A complex number is text `a+bi` / `a-bj` / `bi` / `a` (suffix lowercase `i` or `j`, no spaces);
//! a plain number is a complex number with a zero imaginary part. Results are text again, each
//! part written with 15 significant digits, in the suffix of the inputs (mixing `i` and `j` among
//! the arguments gives #VALUE!). Malformed text gives #NUM!; logical values give #VALUE!.
//!
//! Unverified against Excel: an empty text argument `""` is read as 0 (LibreOffice does the
//! same); empty cells inside IMSUM/IMPRODUCT ranges are skipped.
use crate::util::{general_text, lift, spec, text, to_num, visit, Item, R};
use vg_core::{Arg, CallCtx, ErrorKind, FnSpec, Registry, Value};

use ErrorKind::{Div0, Num, Value as VErr};

/// Registers this family.
pub fn register(r: &mut Registry) {
    let x = |s: FnSpec, f: &'static str| FnSpec {
        file_name: Some(f),
        ..s
    };
    r.register(spec("COMPLEX", 2, 3, f_complex));
    r.register(spec("IMREAL", 1, 1, f_imreal));
    r.register(spec("IMAGINARY", 1, 1, f_imaginary));
    r.register(spec("IMABS", 1, 1, f_imabs));
    r.register(spec("IMARGUMENT", 1, 1, f_imargument));
    r.register(spec("IMCONJUGATE", 1, 1, |c, a| {
        unary(c, a, |z| Ok(Cx { im: -z.im, ..z }))
    }));
    r.register(spec("IMSUM", 1, 255, f_imsum));
    r.register(spec("IMPRODUCT", 1, 255, f_improduct));
    r.register(spec("IMSUB", 2, 2, |c, a| {
        binary(c, a, |p, q| Ok(Cx::new(p.re - q.re, p.im - q.im)))
    }));
    r.register(spec("IMDIV", 2, 2, |c, a| binary(c, a, div)));
    r.register(spec("IMPOWER", 2, 2, f_impower));
    r.register(spec("IMSQRT", 1, 1, |c, a| unary(c, a, |z| Ok(sqrt(z)))));
    r.register(spec("IMEXP", 1, 1, |c, a| unary(c, a, |z| Ok(exp(z)))));
    r.register(spec("IMLN", 1, 1, |c, a| unary(c, a, ln)));
    r.register(spec("IMLOG10", 1, 1, |c, a| {
        unary(c, a, |z| scale(ln(z)?, std::f64::consts::LN_10))
    }));
    r.register(spec("IMLOG2", 1, 1, |c, a| {
        unary(c, a, |z| scale(ln(z)?, std::f64::consts::LN_2))
    }));
    r.register(spec("IMSIN", 1, 1, |c, a| unary(c, a, |z| Ok(sin(z)))));
    r.register(spec("IMCOS", 1, 1, |c, a| unary(c, a, |z| Ok(cos(z)))));
    r.register(x(
        spec("IMTAN", 1, 1, |c, a| unary(c, a, |z| div(sin(z), cos(z)))),
        "_xlfn.IMTAN",
    ));
    r.register(x(
        spec("IMSEC", 1, 1, |c, a| unary(c, a, |z| div(ONE, cos(z)))),
        "_xlfn.IMSEC",
    ));
    r.register(x(
        spec("IMCSC", 1, 1, |c, a| unary(c, a, |z| div(ONE, sin(z)))),
        "_xlfn.IMCSC",
    ));
    r.register(x(
        spec("IMCOT", 1, 1, |c, a| unary(c, a, |z| div(cos(z), sin(z)))),
        "_xlfn.IMCOT",
    ));
    r.register(x(
        spec("IMSINH", 1, 1, |c, a| unary(c, a, |z| Ok(sinh(z)))),
        "_xlfn.IMSINH",
    ));
    r.register(x(
        spec("IMCOSH", 1, 1, |c, a| unary(c, a, |z| Ok(cosh(z)))),
        "_xlfn.IMCOSH",
    ));
    r.register(x(
        spec("IMSECH", 1, 1, |c, a| unary(c, a, |z| div(ONE, cosh(z)))),
        "_xlfn.IMSECH",
    ));
    r.register(x(
        spec("IMCSCH", 1, 1, |c, a| unary(c, a, |z| div(ONE, sinh(z)))),
        "_xlfn.IMCSCH",
    ));
}

// ---------------------------------------------------------------------------------------------
// Representation, parsing, formatting.

/// A complex number plus the suffix it was written with (`None`: a plain real).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cx {
    re: f64,
    im: f64,
    suf: Option<char>,
}

const ONE: Cx = Cx {
    re: 1.0,
    im: 0.0,
    suf: None,
};

impl Cx {
    fn new(re: f64, im: f64) -> Cx {
        Cx { re, im, suf: None }
    }
}

/// Parses a real number written with digits, `.`, `e`/`E` and signs only (no `inf`/`nan`).
fn parse_real(s: &str) -> R<f64> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
    {
        return Err(Num);
    }
    s.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
        .map(|x| x + 0.0) // -0 => +0
        .ok_or(Num)
}

/// Coefficient of the imaginary unit: `""`, `"+"` and `"-"` are ±1.
fn parse_coef(s: &str) -> R<f64> {
    match s {
        "" | "+" => Ok(1.0),
        "-" => Ok(-1.0),
        _ => parse_real(s),
    }
}

/// Parses complex text (`3+4i`, `-j`, `2.5`, `1E-3-2e2j`).
fn parse_text(s: &str) -> R<Cx> {
    if s.is_empty() {
        return Ok(Cx::new(0.0, 0.0));
    }
    let suf = match s.as_bytes()[s.len() - 1] {
        b'i' => Some('i'),
        b'j' => Some('j'),
        _ => None,
    };
    let Some(suf) = suf else {
        return Ok(Cx::new(parse_real(s)?, 0.0));
    };
    let body = &s[..s.len() - 1];
    let b = body.as_bytes();
    // The imaginary part starts at the last sign that is not the sign of an exponent.
    let split = (1..b.len())
        .rev()
        .find(|&p| (b[p] == b'+' || b[p] == b'-') && !matches!(b[p - 1], b'e' | b'E'));
    let (re, im) = match split {
        Some(p) => (parse_real(&body[..p])?, parse_coef(&body[p..])?),
        None => (0.0, parse_coef(body)?),
    };
    Ok(Cx {
        re,
        im,
        suf: Some(suf),
    })
}

/// Complex number of a scalar argument.
fn parse_val(v: &Value) -> R<Cx> {
    match v {
        Value::Number(x) => Ok(Cx::new(*x, 0.0)),
        Value::Text(s) => parse_text(s),
        Value::Empty => Ok(Cx::new(0.0, 0.0)),
        Value::Bool(_) => Err(VErr),
        Value::Error(e) => Err(*e),
        _ => Err(VErr),
    }
}

/// The suffix two operands agree on (`i` when neither has one).
fn join_suffix(a: Option<char>, b: Option<char>) -> R<Option<char>> {
    match (a, b) {
        (Some(x), Some(y)) if x != y => Err(VErr),
        (Some(x), _) | (_, Some(x)) => Ok(Some(x)),
        _ => Ok(None),
    }
}

/// Complex text with each part at 15 significant digits: `3+4i`, `i`, `-2.5j`, `7`.
fn format(re: f64, im: f64, suf: Option<char>) -> R<Value> {
    if !re.is_finite() || !im.is_finite() {
        return Err(Num);
    }
    let (re, im) = (re + 0.0, im + 0.0);
    let suf = suf.unwrap_or('i');
    let imag = |sign: bool| {
        let mut s = String::new();
        if sign && im > 0.0 {
            s.push('+');
        }
        if im == -1.0 {
            s.push('-');
        } else if im != 1.0 {
            s.push_str(&general_text(im));
        }
        s.push(suf);
        s
    };
    let out = if im == 0.0 {
        general_text(re)
    } else if re == 0.0 {
        imag(false)
    } else {
        format!("{}{}", general_text(re), imag(true))
    };
    Ok(text(out))
}

/// Lifts `f` over array arguments (every argument is scalar-valued).
fn lifted(c: &CallCtx<'_>, a: &[Arg], f: &dyn Fn(&[Value]) -> R<Value>) -> Value {
    let mask = (1u64 << a.len().min(63)) - 1;
    lift(c, a, mask, &|v| f(v).unwrap_or_else(Value::Error))
}

fn unary(c: &CallCtx<'_>, a: &[Arg], f: fn(Cx) -> R<Cx>) -> Value {
    lifted(c, a, &|v| {
        let z = parse_val(&v[0])?;
        let r = f(z)?;
        format(r.re, r.im, z.suf)
    })
}

fn binary(c: &CallCtx<'_>, a: &[Arg], f: fn(Cx, Cx) -> R<Cx>) -> Value {
    lifted(c, a, &|v| {
        let (p, q) = (parse_val(&v[0])?, parse_val(&v[1])?);
        let suf = join_suffix(p.suf, q.suf)?;
        let r = f(p, q)?;
        format(r.re, r.im, suf)
    })
}

// ---------------------------------------------------------------------------------------------
// Complex arithmetic and elementary functions.

fn div(p: Cx, q: Cx) -> R<Cx> {
    let d = q.re * q.re + q.im * q.im;
    if d == 0.0 {
        return Err(Num);
    }
    Ok(Cx::new(
        (p.re * q.re + p.im * q.im) / d,
        (p.im * q.re - p.re * q.im) / d,
    ))
}

fn abs(z: Cx) -> f64 {
    libm::hypot(z.re, z.im)
}

fn exp(z: Cx) -> Cx {
    let m = libm::exp(z.re);
    Cx::new(m * libm::cos(z.im), m * libm::sin(z.im))
}

fn ln(z: Cx) -> R<Cx> {
    if z.re == 0.0 && z.im == 0.0 {
        return Err(Num);
    }
    Ok(Cx::new(libm::log(abs(z)), libm::atan2(z.im, z.re)))
}

fn scale(z: Cx, by: f64) -> R<Cx> {
    Ok(Cx::new(z.re / by, z.im / by))
}

fn sqrt(z: Cx) -> Cx {
    let m = abs(z);
    let re = libm::sqrt((m + z.re) / 2.0);
    let im = libm::sqrt((m - z.re) / 2.0);
    Cx::new(re, if z.im < 0.0 { -im } else { im })
}

fn sin(z: Cx) -> Cx {
    Cx::new(
        libm::sin(z.re) * libm::cosh(z.im),
        libm::cos(z.re) * libm::sinh(z.im),
    )
}

fn cos(z: Cx) -> Cx {
    Cx::new(
        libm::cos(z.re) * libm::cosh(z.im),
        -libm::sin(z.re) * libm::sinh(z.im),
    )
}

fn sinh(z: Cx) -> Cx {
    Cx::new(
        libm::sinh(z.re) * libm::cos(z.im),
        libm::cosh(z.re) * libm::sin(z.im),
    )
}

fn cosh(z: Cx) -> Cx {
    Cx::new(
        libm::cosh(z.re) * libm::cos(z.im),
        libm::sinh(z.re) * libm::sin(z.im),
    )
}

// ---------------------------------------------------------------------------------------------
// Functions.

fn f_complex(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        if matches!(v[0], Value::Bool(_)) || matches!(v[1], Value::Bool(_)) {
            return Err(VErr);
        }
        let re = to_num(&v[0])?;
        let im = to_num(&v[1])?;
        let suf = match v.get(2) {
            None | Some(Value::Empty) => None,
            Some(Value::Text(s)) if s.is_empty() => None,
            Some(Value::Text(s)) if &**s == "i" || &**s == "j" => s.chars().next(),
            Some(Value::Error(e)) => return Err(*e),
            Some(_) => return Err(VErr),
        };
        format(re, im, suf)
    })
}

fn f_imreal(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| Ok(Value::Number(parse_val(&v[0])?.re + 0.0)))
}

fn f_imaginary(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| Ok(Value::Number(parse_val(&v[0])?.im + 0.0)))
}

fn f_imabs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let m = abs(parse_val(&v[0])?);
        if m.is_finite() {
            Ok(Value::Number(m))
        } else {
            Err(Num)
        }
    })
}

fn f_imargument(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let z = parse_val(&v[0])?;
        if z.re == 0.0 && z.im == 0.0 {
            return Err(Div0);
        }
        Ok(Value::Number(libm::atan2(z.im, z.re)))
    })
}

/// Folds IMSUM / IMPRODUCT over every argument; ranges contribute their non-empty cells.
fn fold(c: &CallCtx<'_>, a: &[Arg], init: Cx, f: fn(Cx, Cx) -> Cx) -> Value {
    let mut acc = init;
    let mut suf = None;
    let mut err = None;
    visit(c, a, &mut |it| {
        let v = match it {
            Item::InRange(Value::Empty) => return true,
            Item::Direct(v) | Item::InRange(v) => v,
        };
        let step = parse_val(v).and_then(|z| Ok((z, join_suffix(suf, z.suf)?)));
        match step {
            Ok((z, s)) => {
                suf = s;
                acc = f(acc, z);
                true
            }
            Err(e) => {
                err = Some(e);
                false
            }
        }
    });
    match err {
        Some(e) => Value::Error(e),
        None => format(acc.re, acc.im, suf).unwrap_or_else(Value::Error),
    }
}

fn f_imsum(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    fold(c, a, Cx::new(0.0, 0.0), |p, q| {
        Cx::new(p.re + q.re, p.im + q.im)
    })
}

fn f_improduct(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    fold(c, a, ONE, |p, q| {
        Cx::new(p.re * q.re - p.im * q.im, p.re * q.im + p.im * q.re)
    })
}

fn f_impower(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lifted(c, a, &|v| {
        let z = parse_val(&v[0])?;
        let n = match &v[1] {
            Value::Bool(_) => return Err(VErr),
            x => to_num(x)?,
        };
        let r = if z.re == 0.0 && z.im == 0.0 {
            if n > 0.0 {
                Cx::new(0.0, 0.0)
            } else {
                return Err(Num);
            }
        } else {
            // Polar form for every exponent, integers included: this reproduces Excel's rounding
            // noise (`IMPOWER("2+3i",3)` = `-46+9.00000000000001i`).
            let m = libm::pow(abs(z), n);
            let t = libm::atan2(z.im, z.re) * n;
            Cx::new(m * libm::cos(t), m * libm::sin(t))
        };
        format(r.re, r.im, z.suf)
    })
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::*;

    fn s(m: &Mock, f: &str, a: &[vg_core::Arg]) -> String {
        match m.call(f, a) {
            vg_core::Value::Text(t) => t.to_string(),
            o => panic!("{f}: {o:?}"),
        }
    }

    /// Compares complex text part by part to 9 significant digits.
    #[track_caller]
    fn close(got: &str, want: &str) {
        let parts = |x: &str| -> (f64, f64) {
            let z = super::parse_text(x).unwrap();
            (z.re, z.im)
        };
        let (g, w) = (parts(got), parts(want));
        let ok = |a: f64, b: f64| (a - b).abs() <= 1e-9 * b.abs().max(1e-300) + 1e-14;
        assert!(ok(g.0, w.0) && ok(g.1, w.1), "got {got}, want {want}");
    }

    #[test]
    fn complex_docs() {
        let m = Mock::new();
        // Excel docs, COMPLEX: COMPLEX(3,4) = 3+4i; COMPLEX(3,4,"j") = 3+4j; COMPLEX(0,1) = i;
        // COMPLEX(1,0) = 1.
        assert_eq!(s(&m, "COMPLEX", &[n(3.0), n(4.0)]), "3+4i");
        assert_eq!(s(&m, "COMPLEX", &[n(3.0), n(4.0), t("j")]), "3+4j");
        assert_eq!(s(&m, "COMPLEX", &[n(0.0), n(1.0)]), "i");
        assert_eq!(s(&m, "COMPLEX", &[n(1.0), n(0.0)]), "1");
        assert_eq!(s(&m, "COMPLEX", &[n(0.0), n(0.0)]), "0");
        assert_eq!(s(&m, "COMPLEX", &[n(2.0), n(-1.0)]), "2-i");
        assert_eq!(s(&m, "COMPLEX", &[n(0.0), n(-2.5)]), "-2.5i");
        assert_eq!(m.call("COMPLEX", &[n(1.0), n(1.0), t("k")]), ve(Value));
        assert_eq!(m.call("COMPLEX", &[n(1.0), n(1.0), t("I")]), ve(Value));
        assert_eq!(m.call("COMPLEX", &[t("x"), n(1.0)]), ve(Value));
        assert_eq!(m.call("COMPLEX", &[b(true), n(1.0)]), ve(Value));
        assert_eq!(m.call("COMPLEX", &[n(1.0), b(false)]), ve(Value));
    }

    #[test]
    fn parts_docs() {
        let m = Mock::new();
        // IMREAL("6-9i") = 6; IMAGINARY("3+4i") = 4; IMAGINARY("0-j") = -1; IMAGINARY(4) = 0.
        assert_num(m.call("IMREAL", &[t("6-9i")]), 6.0);
        assert_num(m.call("IMAGINARY", &[t("3+4i")]), 4.0);
        assert_num(m.call("IMAGINARY", &[t("0-j")]), -1.0);
        assert_num(m.call("IMAGINARY", &[n(4.0)]), 0.0);
        // IMABS("5+12i") = 13; IMARGUMENT("3+4i") = 0.927295218001612.
        assert_num(m.call("IMABS", &[t("5+12i")]), 13.0);
        assert_num(m.call("IMARGUMENT", &[t("3+4i")]), 0.927295218001612);
        assert_eq!(m.call("IMARGUMENT", &[n(0.0)]), ve(Div0));
        assert_eq!(s(&m, "IMCONJUGATE", &[t("3+4i")]), "3-4i");
        assert_eq!(s(&m, "IMCONJUGATE", &[t("-j")]), "j");
        // A negative zero part is a plain zero: the argument of -1-0i is +pi.
        assert_num(m.call("IMARGUMENT", &[t("-1-0i")]), std::f64::consts::PI);
    }

    #[test]
    fn parsing_edge_cases() {
        let m = Mock::new();
        assert_num(m.call("IMREAL", &[t("1E+2+3i")]), 100.0);
        assert_num(m.call("IMAGINARY", &[t("1e-3-2e2j")]), -200.0);
        assert_num(m.call("IMAGINARY", &[t("-i")]), -1.0);
        assert_num(m.call("IMREAL", &[t("")]), 0.0);
        for bad in [
            "abc", "3+4", "3+4I", "3 + 4i", "i3", "1+2k", "inf", "3++4i", "--i", "3+4ii",
        ] {
            assert_eq!(m.call("IMREAL", &[t(bad)]), ve(Num), "{bad}");
        }
        assert_eq!(m.call("IMREAL", &[b(true)]), ve(Value));
        assert_eq!(m.call("IMREAL", &[e(NA)]), ve(NA));
    }

    #[test]
    fn arithmetic_docs() {
        let m = Mock::new();
        // IMSUM("3+4i","5-3i") = 8+i; IMSUB("13+4i","5+3i") = 8+i;
        // IMPRODUCT("3+4i","5-3i") = 27+11i; IMPRODUCT("1+2i",30) = 30+60i;
        // IMDIV("-238+240i","10+24i") = 5+12i; IMPOWER("2+3i",3) = -46+9i.
        assert_eq!(s(&m, "IMSUM", &[t("3+4i"), t("5-3i")]), "8+i");
        assert_eq!(s(&m, "IMSUB", &[t("13+4i"), t("5+3i")]), "8+i");
        assert_eq!(s(&m, "IMPRODUCT", &[t("3+4i"), t("5-3i")]), "27+11i");
        assert_eq!(s(&m, "IMPRODUCT", &[t("1+2i"), n(30.0)]), "30+60i");
        assert_eq!(s(&m, "IMDIV", &[t("-238+240i"), t("10+24i")]), "5+12i");
        // The Excel documentation shows the polar-form rounding noise: -46+9.00000000000001i.
        assert_eq!(
            s(&m, "IMPOWER", &[t("2+3i"), n(3.0)]),
            "-46+9.00000000000001i"
        );
        assert_eq!(
            s(&m, "IMPOWER", &[t("i"), n(2.0)]),
            "-1+1.22464679914735E-16i"
        );
        assert_eq!(m.call("IMDIV", &[t("1+i"), n(0.0)]), ve(Num));
        assert_eq!(m.call("IMPOWER", &[n(0.0), n(0.0)]), ve(Num));
        assert_eq!(s(&m, "IMPOWER", &[n(0.0), n(2.0)]), "0");
    }

    #[test]
    fn suffix_mixing_is_value_error() {
        let m = Mock::new();
        assert_eq!(m.call("IMSUM", &[t("1+i"), t("1+j")]), ve(Value));
        assert_eq!(m.call("IMDIV", &[t("1+i"), t("1+j")]), ve(Value));
        assert_eq!(s(&m, "IMSUM", &[t("1+j"), n(2.0)]), "3+j");
    }

    #[test]
    fn sum_over_range() {
        let mut m = Mock::new();
        m.col("A1", vec![vt("1+2i"), vt("3-i"), vn(4.0)]);
        assert_eq!(s(&m, "IMSUM", &[r("A1:A5")]), "8+i");
        assert_eq!(s(&m, "IMPRODUCT", &[r("A1:A2")]), "5+5i");
        m.set("A4", vt("zzz"));
        assert_eq!(m.call("IMSUM", &[r("A1:A5")]), ve(Num));
    }

    #[test]
    fn transcendental_docs() {
        let m = Mock::new();
        // Values from the Excel documentation of each function.
        close(
            &s(&m, "IMEXP", &[t("1+i")]),
            "1.46869393991589+2.28735528717884i",
        );
        close(
            &s(&m, "IMLN", &[t("3+4i")]),
            "1.6094379124341+0.927295218001612i",
        );
        close(
            &s(&m, "IMLOG10", &[t("3+4i")]),
            "0.698970004336019+0.402719196273373i",
        );
        close(
            &s(&m, "IMLOG2", &[t("3+4i")]),
            "2.32192809488736+1.33780421245098i",
        );
        close(
            &s(&m, "IMSQRT", &[t("1+i")]),
            "1.09868411346781+0.455089860562227i",
        );
        close(
            &s(&m, "IMSIN", &[t("3+4i")]),
            "3.85373803791938-27.0168132580039i",
        );
        close(
            &s(&m, "IMCOS", &[t("1+i")]),
            "0.833730025131149-0.988897705762865i",
        );
        close(
            &s(&m, "IMTAN", &[t("4+3i")]),
            "0.00490825806749606+1.00070953606723i",
        );
        close(
            &s(&m, "IMCOT", &[t("4+3i")]),
            "0.00490118239430447-0.999266927805902i",
        );
        close(
            &s(&m, "IMSEC", &[t("4+3i")]),
            "-0.0652940278579471-0.0752249603027732i",
        );
        close(
            &s(&m, "IMCSC", &[t("4+3i")]),
            "-0.0754898329158637+0.0648774713706355i",
        );
        close(
            &s(&m, "IMCOSH", &[t("4+3i")]),
            "-27.0349456030742+3.85115333481178i",
        );
        close(
            &s(&m, "IMSINH", &[t("3+4i")]),
            "-6.5481200409-7.6192317203i",
        );
        close(
            &s(&m, "IMCSCH", &[t("1+i")]),
            "0.303931001628426-0.621518017170428i",
        );
        assert_eq!(m.call("IMLN", &[n(0.0)]), ve(Num));
        assert_eq!(m.call("IMLOG10", &[n(0.0)]), ve(Num));
        assert_eq!(m.call("IMCOT", &[n(0.0)]), ve(Num));
        assert_eq!(m.call("IMCSC", &[n(0.0)]), ve(Num));
        // A real argument stays real where the result is real.
        assert_eq!(s(&m, "IMSQRT", &[n(4.0)]), "2");
        assert_eq!(s(&m, "IMSQRT", &[n(-4.0)]), "2i");
        assert_eq!(s(&m, "IMEXP", &[n(0.0)]), "1");
    }

    #[test]
    fn arrays_lift() {
        let m = Mock::new();
        let v = m.call("IMABS", &[arr(vec![vec![vt("3+4i"), vt("5+12i")]])]);
        assert_eq!(v, arrv(vec![vec![vn(5.0), vn(13.0)]]));
    }
}
