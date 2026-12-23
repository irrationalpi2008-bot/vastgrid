//! Financial functions (time value of money, depreciation, cash-flow analysis, securities).
//!
//! Time value of money: PMT IPMT PPMT PV FV NPER RATE CUMIPMT CUMPRINC ISPMT RRI PDURATION
//! FVSCHEDULE EFFECT NOMINAL. Cash flows: NPV XNPV IRR XIRR MIRR. Depreciation: SLN SYD DB DDB
//! VDB. Dollar fractions: DOLLARDE DOLLARFR. Treasury bills: TBILLEQ TBILLPRICE TBILLYIELD.
//! Securities: ACCRINT PRICE YIELD DURATION MDURATION COUPDAYBS COUPDAYS COUPDAYSNC COUPNCD
//! COUPNUM COUPPCD DISC INTRATE RECEIVED PRICEDISC PRICEMAT YIELDDISC YIELDMAT.
//!
//! All annuity functions use the closed forms of the equation
//! `pv*(1+r)^n + pmt*(1+r*type)*((1+r)^n-1)/r + fv = 0` (with the `r = 0` limits), as Excel
//! documents them. `type` is "payment at the beginning of the period" for any non-zero value.
//! The iterative solvers (RATE, IRR, XIRR, YIELD) use Newton's method from the guess (default
//! 0.1) and return #NUM! when they do not converge. Dates are 1900-system day numbers
//! internally (1904-system serials are shifted on the way in and out).
use crate::try_v;
use crate::util::{lift, num, numbers, to_bool, to_num, visit_one, Area, Item, R};
use vg_core::{Arg, CallCtx, DateSystem, ErrorKind, FnFlags, FnSpec, Registry, Value};
use vg_datetime::{civil_to_day, day_to_civil, days_in_month, Civil, MAX_DAY};

use ErrorKind::{Div0, Num};

/// Newton iterations allowed for RATE and IRR. Excel documents 20, but in practice it solves
/// e.g. `RATE(360,-1000,100000)` from the default guess, which needs more steps.
const MAX_ITER: usize = 100;
/// Convergence threshold on the change of the rate (Excel: 0.0000001).
const EPS: f64 = 1e-7;
/// Most periods CUMIPMT/CUMPRINC sum and VDB walks; beyond it they return #NUM! instead of
/// looping for a very long time.
const MAX_PERIODS: f64 = 1e6;

// ---------------------------------------------------------------------------------------------
// Helpers

fn ok(x: R<f64>) -> Value {
    match x {
        Ok(v) => num(v),
        Err(e) => Value::Error(e),
    }
}

fn pow(a: f64, b: f64) -> f64 {
    libm::pow(a, b)
}

fn guard(cond: bool, e: ErrorKind) -> R<()> {
    if cond {
        Ok(())
    } else {
        Err(e)
    }
}

/// True when argument `i` was given and is not an omitted (`,,`) argument.
fn present(args: &[Arg], i: usize) -> bool {
    args.get(i).is_some_and(|a| !matches!(a, Arg::Missing))
}

/// Numeric value of lifted argument `i` (absent => 0).
fn nv(v: &[Value], i: usize) -> R<f64> {
    v.get(i).map_or(Ok(0.0), to_num)
}

/// Numeric value of lifted argument `i`, or `default` when it was omitted.
fn opt(v: &[Value], i: usize, given: bool, default: f64) -> R<f64> {
    if given {
        nv(v, i)
    } else {
        Ok(default)
    }
}

/// Payment timing: any non-zero `type` means "beginning of period".
fn pay_type(x: f64) -> f64 {
    if x != 0.0 {
        1.0
    } else {
        0.0
    }
}

/// Lifts every argument and evaluates `f` on the scalar values.
fn lift_all(c: &CallCtx<'_>, args: &[Arg], f: &dyn Fn(&[Value]) -> R<f64>) -> Value {
    lift(c, args, u64::MAX, &|v| ok(f(v)))
}

/// `(1+r)^n - 1` computed without cancellation for small rates.
fn growth_m1(r: f64, n: f64) -> f64 {
    if r > -1.0 {
        libm::expm1(n * libm::log1p(r))
    } else {
        pow(1.0 + r, n) - 1.0
    }
}

// ---------------------------------------------------------------------------------------------
// Time value of money

/// PMT closed form.
pub(crate) fn pmt(r: f64, n: f64, pv: f64, fv: f64, t: f64) -> R<f64> {
    guard(n != 0.0, Num)?;
    if r == 0.0 {
        return Ok(-(pv + fv) / n);
    }
    let g = growth_m1(r, n);
    let p = g + 1.0;
    Ok(-(r * (pv * p + fv)) / ((1.0 + r * t) * g))
}

/// FV closed form.
fn fv(r: f64, n: f64, pmt: f64, pv: f64, t: f64) -> f64 {
    if r == 0.0 {
        return -(pv + pmt * n);
    }
    let g = growth_m1(r, n);
    -(pv * (g + 1.0) + pmt * (1.0 + r * t) * g / r)
}

/// PV closed form.
fn pv(r: f64, n: f64, pmt: f64, fv: f64, t: f64) -> f64 {
    if r == 0.0 {
        return -(fv + pmt * n);
    }
    let g = growth_m1(r, n);
    -(fv + pmt * (1.0 + r * t) * g / r) / (g + 1.0)
}

/// NPER closed form.
fn nper(r: f64, pmt: f64, pv: f64, fv: f64, t: f64) -> R<f64> {
    if r == 0.0 {
        guard(pmt != 0.0, Num)?;
        return Ok(-(pv + fv) / pmt);
    }
    guard(r > -1.0, Num)?;
    let a = pmt * (1.0 + r * t);
    let num_ = a - fv * r;
    let den = pv * r + a;
    guard(den != 0.0, Num)?;
    let q = num_ / den;
    guard(q > 0.0, Num)?;
    Ok(libm::log(q) / libm::log1p(r))
}

/// Interest part of payment `per` (Excel's IPMT algorithm).
fn ipmt(r: f64, per: f64, n: f64, pv: f64, fv_: f64, t: f64) -> R<f64> {
    guard(per >= 1.0 && per <= n, Num)?;
    let p = pmt(r, n, pv, fv_, t)?;
    let ip = if per == 1.0 {
        if t == 1.0 {
            0.0
        } else {
            -pv
        }
    } else if t == 1.0 {
        fv(r, per - 2.0, p, pv, 1.0) - p
    } else {
        fv(r, per - 1.0, p, pv, 0.0)
    };
    Ok(ip * r)
}

/// Value and derivative of the annuity equation in the rate.
fn annuity_f(r: f64, n: f64, pmt: f64, pv: f64, fv: f64, t: f64) -> (f64, f64) {
    if r == 0.0 {
        let f = pv + pmt * n + fv;
        let df = pv * n + pmt * (t * n + n * (n - 1.0) / 2.0);
        return (f, df);
    }
    let g = growth_m1(r, n);
    let p = g + 1.0;
    let dp = n * pow(1.0 + r, n - 1.0);
    let f = pv * p + pmt * (1.0 + r * t) * g / r + fv;
    let df = pv * dp + pmt * (t * g / r + (1.0 + r * t) * (dp * r - g) / (r * r));
    (f, df)
}

/// RATE by Newton iteration from `guess`.
fn rate(n: f64, pmt: f64, pv: f64, fv: f64, t: f64, guess: f64) -> R<f64> {
    guard(n > 0.0, Num)?;
    let mut r = guess;
    for _ in 0..MAX_ITER {
        let (f, df) = annuity_f(r, n, pmt, pv, fv, t);
        if !f.is_finite() || !df.is_finite() || df == 0.0 {
            return Err(Num);
        }
        let nr = r - f / df;
        if !nr.is_finite() {
            return Err(Num);
        }
        if (nr - r).abs() < EPS {
            return Ok(nr);
        }
        r = nr;
    }
    Err(Num)
}

fn f_pmt(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        pmt(
            nv(v, 0)?,
            nv(v, 1)?,
            nv(v, 2)?,
            nv(v, 3)?,
            pay_type(nv(v, 4)?),
        )
    })
}

fn f_fv(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        Ok(fv(
            nv(v, 0)?,
            nv(v, 1)?,
            nv(v, 2)?,
            nv(v, 3)?,
            pay_type(nv(v, 4)?),
        ))
    })
}

fn f_pv(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        Ok(pv(
            nv(v, 0)?,
            nv(v, 1)?,
            nv(v, 2)?,
            nv(v, 3)?,
            pay_type(nv(v, 4)?),
        ))
    })
}

fn f_nper(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        nper(
            nv(v, 0)?,
            nv(v, 1)?,
            nv(v, 2)?,
            nv(v, 3)?,
            pay_type(nv(v, 4)?),
        )
    })
}

fn f_ipmt(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let t = pay_type(nv(v, 5)?);
        ipmt(nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?, nv(v, 4)?, t)
    })
}

fn f_ppmt(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (r, per, n, pv_, fv_) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?, nv(v, 4)?);
        let t = pay_type(nv(v, 5)?);
        let i = ipmt(r, per, n, pv_, fv_, t)?;
        Ok(pmt(r, n, pv_, fv_, t)? - i)
    })
}

fn f_rate(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_guess = present(args, 5);
    lift_all(c, args, &|v| {
        let t = pay_type(nv(v, 4)?);
        let guess = opt(v, 5, has_guess, 0.1)?;
        rate(nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?, t, guess)
    })
}

/// Shared argument checks and loop of CUMIPMT / CUMPRINC; `principal` selects PPMT.
fn cumulative(v: &[Value], principal: bool) -> R<f64> {
    let (r, n, pv_) = (nv(v, 0)?, nv(v, 1)?.trunc(), nv(v, 2)?);
    let (s, e, t) = (nv(v, 3)?.trunc(), nv(v, 4)?.trunc(), nv(v, 5)?.trunc());
    guard(r > 0.0 && n > 0.0 && pv_ > 0.0, Num)?;
    guard(s >= 1.0 && e >= s && e <= n, Num)?;
    guard(t == 0.0 || t == 1.0, Num)?;
    guard(e - s < MAX_PERIODS, Num)?;
    let p = pmt(r, n, pv_, 0.0, t)?;
    let mut sum = 0.0;
    let mut per = s;
    while per <= e {
        let i = ipmt(r, per, n, pv_, 0.0, t)?;
        sum += if principal { p - i } else { i };
        per += 1.0;
    }
    Ok(sum)
}

fn f_cumipmt(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| cumulative(v, false))
}

fn f_cumprinc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| cumulative(v, true))
}

fn f_ispmt(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (r, per, n, pv_) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?);
        guard(n != 0.0, Div0)?;
        Ok(pv_ * r * (per / n - 1.0))
    })
}

fn f_effect(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (nom, p) = (nv(v, 0)?, nv(v, 1)?.trunc());
        guard(nom > 0.0 && p >= 1.0, Num)?;
        Ok(pow(1.0 + nom / p, p) - 1.0)
    })
}

fn f_nominal(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (eff, p) = (nv(v, 0)?, nv(v, 1)?.trunc());
        guard(eff > 0.0 && p >= 1.0, Num)?;
        Ok((pow(1.0 + eff, 1.0 / p) - 1.0) * p)
    })
}

fn f_rri(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (n, pv_, fv_) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?);
        guard(n > 0.0 && pv_ != 0.0, Num)?;
        Ok(pow(fv_ / pv_, 1.0 / n) - 1.0)
    })
}

fn f_pduration(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (r, pv_, fv_) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?);
        guard(r > 0.0 && pv_ > 0.0 && fv_ > 0.0, Num)?;
        Ok((libm::log(fv_) - libm::log(pv_)) / libm::log1p(r))
    })
}

fn f_fvschedule(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let rates = try_v!(schedule(c, &args[1]));
    lift(c, &args[..1], 1, &|v| {
        let mut x = try_v!(nv(v, 0));
        for r in &rates {
            x *= 1.0 + r;
        }
        num(x)
    })
}

/// Rates of FVSCHEDULE: numbers (blank cells skipped); errors propagate; other values #VALUE!.
fn schedule(c: &CallCtx<'_>, a: &Arg) -> R<Vec<f64>> {
    let mut out = Vec::new();
    let mut res = Ok(());
    visit_one(c, a, &mut |it| {
        let r = match it {
            Item::Direct(v) => to_num(v).map(Some),
            Item::InRange(Value::Number(x)) => Ok(Some(*x)),
            Item::InRange(Value::Empty) => Ok(None),
            Item::InRange(Value::Error(e)) => Err(*e),
            Item::InRange(_) => Err(ErrorKind::Value),
        };
        match r {
            Ok(Some(x)) => out.push(x),
            Ok(None) => {}
            Err(e) => {
                res = Err(e);
                return false;
            }
        }
        true
    });
    res.map(|_| out)
}

// ---------------------------------------------------------------------------------------------
// Cash flows

/// Net present value of `vals` at the end of periods 1, 2, ...
fn npv(r: f64, vals: &[f64]) -> R<f64> {
    guard(r != -1.0, Div0)?;
    let mut s = 0.0;
    let mut d = 1.0;
    for x in vals {
        d *= 1.0 + r;
        s += x / d;
    }
    Ok(s)
}

fn f_npv(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let vals = numbers(c, &args[1..]);
    lift(c, &args[..1], 1, &|v| {
        let r = try_v!(nv(v, 0));
        let vals = try_v!(vals.clone());
        ok(npv(r, &vals))
    })
}

/// IRR by Newton iteration on sum(v_i / (1+r)^i), i from 0.
fn irr(vals: &[f64], guess: f64) -> R<f64> {
    guard(
        vals.iter().any(|&x| x > 0.0) && vals.iter().any(|&x| x < 0.0),
        Num,
    )?;
    let mut r = guess;
    for _ in 0..MAX_ITER {
        guard(r > -1.0, Num)?;
        let (mut f, mut df) = (0.0, 0.0);
        let mut d = 1.0;
        for (i, x) in vals.iter().enumerate() {
            f += x / d;
            d *= 1.0 + r;
            df -= i as f64 * x / d;
        }
        if !f.is_finite() || !df.is_finite() || df == 0.0 {
            return Err(Num);
        }
        let nr = r - f / df;
        if !nr.is_finite() {
            return Err(Num);
        }
        if (nr - r).abs() < EPS {
            return Ok(nr);
        }
        r = nr;
    }
    Err(Num)
}

fn f_irr(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let vals = numbers(c, &args[..1]);
    let has_guess = present(args, 1);
    lift(c, args, 0b10, &|v| {
        let vals = try_v!(vals.clone());
        let guess = try_v!(opt(v, 1, has_guess, 0.1));
        ok(irr(&vals, guess))
    })
}

fn f_mirr(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let vals = numbers(c, &args[..1]);
    lift(c, args, 0b110, &|v| {
        let vals = try_v!(vals.clone());
        let (fr, rr) = (try_v!(nv(v, 1)), try_v!(nv(v, 2)));
        ok(mirr(&vals, fr, rr))
    })
}

fn mirr(vals: &[f64], fr: f64, rr: f64) -> R<f64> {
    let n = vals.len() as f64;
    let pos: Vec<f64> = vals.iter().map(|&x| x.max(0.0)).collect();
    let neg: Vec<f64> = vals.iter().map(|&x| x.min(0.0)).collect();
    guard(
        pos.iter().any(|&x| x > 0.0) && neg.iter().any(|&x| x < 0.0),
        Div0,
    )?;
    let fv_pos = -npv(rr, &pos)? * pow(1.0 + rr, n);
    let pv_neg = npv(fr, &neg)? * (1.0 + fr);
    guard(pv_neg != 0.0, Div0)?;
    Ok(pow(fv_pos / pv_neg, 1.0 / (n - 1.0)) - 1.0)
}

/// Values and dates of XNPV / XIRR: same count, numbers only (dates truncated, none before
/// the first one).
fn dated_flows(c: &CallCtx<'_>, vals: &Arg, dates: &Arg) -> R<(Vec<f64>, Vec<f64>)> {
    let cells = |a: &Arg| -> R<Vec<f64>> {
        let ar = Area::of(c, a).to_array();
        let mut out = Vec::with_capacity(ar.data.len());
        for v in &ar.data {
            match v {
                Value::Number(x) => out.push(*x),
                Value::Error(e) => return Err(*e),
                _ => return Err(ErrorKind::Value),
            }
        }
        Ok(out)
    };
    let v = cells(vals)?;
    let d = cells(dates)?;
    guard(!v.is_empty() && v.len() == d.len(), Num)?;
    let d0 = d[0].trunc();
    let mut t = Vec::with_capacity(d.len());
    for x in d {
        guard((0.0..=MAX_DAY as f64 + 1.0).contains(&x), Num)?;
        let e = x.trunc() - d0;
        guard(e >= 0.0, Num)?;
        t.push(e / 365.0);
    }
    Ok((v, t))
}

fn xnpv(r: f64, v: &[f64], t: &[f64]) -> R<f64> {
    guard(r > -1.0, Num)?;
    Ok(v.iter().zip(t).map(|(x, e)| x / pow(1.0 + r, *e)).sum())
}

fn f_xnpv(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let flows = dated_flows(c, &args[1], &args[2]);
    lift(c, args, 0b1, &|v| {
        let r = try_v!(nv(v, 0));
        let (vals, t) = try_v!(flows.clone());
        ok(xnpv(r, &vals, &t))
    })
}

/// XIRR by Newton iteration (Excel: 100 iterations, 0.000001 percent).
fn xirr(v: &[f64], t: &[f64], guess: f64) -> R<f64> {
    guard(
        v.iter().any(|&x| x > 0.0) && v.iter().any(|&x| x < 0.0),
        Num,
    )?;
    let mut r = guess;
    guard(r > -1.0, Num)?;
    for _ in 0..MAX_ITER {
        let (mut f, mut df) = (0.0, 0.0);
        for (x, e) in v.iter().zip(t) {
            let d = pow(1.0 + r, *e);
            f += x / d;
            df -= e * x / (d * (1.0 + r));
        }
        if !f.is_finite() || !df.is_finite() || df == 0.0 {
            return Err(Num);
        }
        let mut nr = r - f / df;
        if !nr.is_finite() {
            return Err(Num);
        }
        if nr <= -1.0 {
            nr = (r - 1.0) / 2.0;
        }
        if (nr - r).abs() < 1e-10 {
            return Ok(nr);
        }
        r = nr;
    }
    Err(Num)
}

fn f_xirr(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let flows = dated_flows(c, &args[0], &args[1]);
    let has_guess = present(args, 2);
    lift(c, args, 0b100, &|v| {
        let (vals, t) = try_v!(flows.clone());
        let guess = try_v!(opt(v, 2, has_guess, 0.1));
        ok(xirr(&vals, &t, guess))
    })
}

// ---------------------------------------------------------------------------------------------
// Depreciation

fn f_sln(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (cost, salvage, life) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?);
        guard(life != 0.0, Div0)?;
        Ok((cost - salvage) / life)
    })
}

fn f_syd(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (cost, salvage, life, per) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?);
        guard(life > 0.0 && per > 0.0 && per <= life, Num)?;
        Ok((cost - salvage) * (life - per + 1.0) * 2.0 / (life * (life + 1.0)))
    })
}

fn f_db(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_month = present(args, 4);
    lift_all(c, args, &|v| {
        let (cost, salvage, life, period) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?);
        let month = opt(v, 4, has_month, 12.0)?.trunc();
        db(cost, salvage, life, period, month)
    })
}

/// Fixed-declining balance (Excel's DB: the rate is rounded to three decimals).
fn db(cost: f64, salvage: f64, life: f64, period: f64, month: f64) -> R<f64> {
    guard((1.0..=12.0).contains(&month), Num)?;
    guard(cost > 0.0 && salvage >= 0.0 && salvage <= cost, Num)?;
    guard(life > 0.0 && life <= 1200.0, Num)?;
    guard(period > 0.0 && period <= life + 1.0, Num)?;
    let rate = 1.0 - pow(salvage / cost, 1.0 / life);
    let rate = (rate * 1000.0 + 0.5).floor() / 1000.0;
    let first = cost * rate * month / 12.0;
    if period.floor() == 1.0 {
        return Ok(first);
    }
    let mut total = first;
    let mut dep = 0.0;
    let last = life.min(period).floor() as i64;
    for _ in 2..=last {
        dep = (cost - total) * rate;
        total += dep;
    }
    if period > life {
        dep = (cost - total) * rate * (12.0 - month) / 12.0;
    }
    Ok(dep)
}

/// Double-declining balance depreciation of one period (no argument checks).
fn ddb_raw(cost: f64, salvage: f64, life: f64, period: f64, factor: f64) -> f64 {
    let mut rate = factor / life;
    let old = if rate >= 1.0 {
        rate = 1.0;
        if period == 1.0 {
            cost
        } else {
            0.0
        }
    } else {
        cost * pow(1.0 - rate, period - 1.0)
    };
    let new = cost * pow(1.0 - rate, period);
    let d = if new < salvage {
        old - salvage
    } else {
        old - new
    };
    d.max(0.0)
}

fn f_ddb(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_factor = present(args, 4);
    lift_all(c, args, &|v| {
        let (cost, salvage, life, period) = (nv(v, 0)?, nv(v, 1)?, nv(v, 2)?, nv(v, 3)?);
        let factor = opt(v, 4, has_factor, 2.0)?;
        guard(cost >= 0.0 && salvage >= 0.0 && salvage <= cost, Num)?;
        guard(
            factor > 0.0 && life > 0.0 && period >= 1.0 && period <= life,
            Num,
        )?;
        Ok(ddb_raw(cost, salvage, life, period, factor))
    })
}

/// Declining balance switching to straight line over `period` periods; `life1` is the
/// remaining life used for the straight-line part.
fn inter_vdb(cost: f64, salvage: f64, life: f64, life1: f64, period: f64, factor: f64) -> f64 {
    let int_end = period.ceil();
    let loop_end = int_end.max(0.0) as u64;
    let mut vdb = 0.0;
    let mut remaining = cost - salvage;
    let mut now_sln = false;
    let mut sln = 0.0;
    for i in 1..=loop_end {
        let mut term = if now_sln {
            sln
        } else {
            let ddb = ddb_raw(cost, salvage, life, i as f64, factor);
            sln = remaining / (life1 - (i - 1) as f64);
            if sln > ddb {
                now_sln = true;
                sln
            } else {
                remaining -= ddb;
                ddb
            }
        };
        if i == loop_end {
            term *= period + 1.0 - int_end;
        }
        vdb += term;
    }
    vdb
}

fn vdb(
    cost: f64,
    salvage: f64,
    life: f64,
    start: f64,
    end: f64,
    factor: f64,
    no_switch: bool,
) -> R<f64> {
    guard(
        start >= 0.0 && end >= start && end <= life && life > 0.0,
        Num,
    )?;
    guard(
        cost >= 0.0 && salvage >= 0.0 && salvage <= cost && factor > 0.0,
        Num,
    )?;
    let int_start = start.floor();
    let int_end = end.ceil();
    guard(int_end <= MAX_PERIODS, Num)?;
    if no_switch {
        let (ls, le) = (int_start as u64, int_end as u64);
        let mut sum = 0.0;
        for i in ls + 1..=le {
            let mut term = ddb_raw(cost, salvage, life, i as f64, factor);
            if i == ls + 1 {
                term *= end.min(int_start + 1.0) - start;
            } else if i == le {
                term *= end + 1.0 - int_end;
            }
            sum += term;
        }
        return Ok(sum);
    }
    let mut part = 0.0;
    if start != int_start {
        let tv = cost - inter_vdb(cost, salvage, life, life, int_start, factor);
        part += (start - int_start) * inter_vdb(tv, salvage, life, life - int_start, 1.0, factor);
    }
    if end != int_end {
        let ts = int_end - 1.0;
        let tv = cost - inter_vdb(cost, salvage, life, life, ts, factor);
        part += (int_end - end) * inter_vdb(tv, salvage, life, life - ts, 1.0, factor);
    }
    let cost2 = cost - inter_vdb(cost, salvage, life, life, int_start, factor);
    let whole = inter_vdb(
        cost2,
        salvage,
        life,
        life - int_start,
        int_end - int_start,
        factor,
    );
    Ok(whole - part)
}

fn f_vdb(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_factor = present(args, 5);
    lift_all(c, args, &|v| {
        let factor = opt(v, 5, has_factor, 2.0)?;
        let no_switch = match v.get(6) {
            Some(x) => to_bool(x)?,
            None => false,
        };
        vdb(
            nv(v, 0)?,
            nv(v, 1)?,
            nv(v, 2)?,
            nv(v, 3)?,
            nv(v, 4)?,
            factor,
            no_switch,
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Dollar fractions

/// Splits DOLLARDE/DOLLARFR arguments; returns (integer part, fractional part, fraction,
/// 10^ceil(log10(fraction))).
fn dollar_args(v: &[Value]) -> R<(f64, f64, f64, f64)> {
    let x = nv(v, 0)?;
    let f = nv(v, 1)?.trunc();
    guard(f >= 0.0, Num)?;
    guard(f >= 1.0, Div0)?;
    let p = pow(10.0, libm::log10(f).ceil());
    let ip = x.trunc();
    Ok((ip, x - ip, f, p))
}

fn f_dollarde(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (ip, fp, f, p) = dollar_args(v)?;
        Ok(ip + fp * p / f)
    })
}

fn f_dollarfr(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (ip, fp, f, p) = dollar_args(v)?;
        Ok(ip + fp * f / p)
    })
}

// ---------------------------------------------------------------------------------------------
// Dates

fn offset(c: &CallCtx<'_>) -> i64 {
    if c.ctx.date_system() == DateSystem::Y1904 {
        vg_datetime::OFFSET_1904 as i64
    } else {
        0
    }
}

/// Date argument -> 1900-system day number (truncated). Out of range => #NUM!.
fn date(c: &CallCtx<'_>, v: &Value) -> R<i64> {
    let x = to_num(v)?;
    let off = offset(c);
    guard(x >= 0.0 && x < (MAX_DAY - off + 1) as f64, Num)?;
    Ok(x.floor() as i64 + off)
}

/// 1900-system day number -> workbook serial (#NUM! when out of range).
fn serial_out(c: &CallCtx<'_>, d: i64) -> R<f64> {
    let s = d - offset(c);
    guard(s >= 0 && s <= MAX_DAY - offset(c), Num)?;
    Ok(s as f64)
}

/// Day `d` (clamped to the month length, or the last day when `eom`) of the month `months`
/// months after the month of `base`.
fn shift_months(base: Civil, months: i64, eom: bool) -> i64 {
    let total = i64::from(base.y) * 12 + i64::from(base.m) - 1 + months;
    let y = total.div_euclid(12) as i32;
    let m = (total.rem_euclid(12) + 1) as u8;
    let dim = days_in_month(y, m);
    let d = if eom { dim } else { base.d.min(dim) };
    civil_to_day(Civil { y, m, d })
}

/// One year after day `d` (EDATE(d, 12)).
fn one_year_after(d: i64) -> R<i64> {
    let cd = day_to_civil(d).ok_or(Num)?;
    Ok(shift_months(cd, 12, false))
}

/// Excel day count between day numbers `a <= b` under `basis`.
fn days_between(a: i64, b: i64, basis: i64) -> R<f64> {
    match basis {
        0 | 4 => {
            let (lo, hi) = (a.min(b), a.max(b));
            let y = vg_datetime::yearfrac(lo as f64, hi as f64, basis as u8).ok_or(Num)?;
            let d = (y * 360.0).round();
            Ok(if a <= b { d } else { -d })
        }
        _ => Ok((b - a) as f64),
    }
}

/// Year fraction under `basis` (validated by the caller).
fn year_frac(a: i64, b: i64, basis: i64) -> R<f64> {
    vg_datetime::yearfrac(a as f64, b as f64, basis as u8).ok_or(Num)
}

/// Truncated day-count basis 0..=4 (else #NUM!).
fn basis_check(basis: f64) -> R<i64> {
    let b = basis.trunc();
    guard((0.0..=4.0).contains(&b), Num)?;
    Ok(b as i64)
}

fn freq_check(f: f64) -> R<i64> {
    let f = f.trunc();
    guard(f == 1.0 || f == 2.0 || f == 4.0, Num)?;
    Ok(f as i64)
}

/// Coupon schedule anchored on a date (maturity, or the first interest date for ACCRINT).
struct Schedule {
    anchor: Civil,
    eom: bool,
    step: i64,
}

impl Schedule {
    fn new(anchor: i64, freq: i64) -> R<Schedule> {
        let a = day_to_civil(anchor).ok_or(Num)?;
        Ok(Schedule {
            anchor: a,
            eom: a.d == days_in_month(a.y, a.m),
            step: 12 / freq,
        })
    }
    /// Coupon date `k` periods before the anchor (negative `k`: after it).
    fn date(&self, k: i64) -> i64 {
        shift_months(self.anchor, -k * self.step, self.eom)
    }
    /// The `k` with `date(k) <= d < date(k - 1)`.
    fn index_of(&self, d: i64) -> i64 {
        let anchor = civil_to_day(self.anchor);
        let per_year = 12 / self.step;
        let mut k = ((anchor - d) as f64 / 366.0 * per_year as f64).floor() as i64;
        while self.date(k) > d {
            k += 1;
        }
        while self.date(k - 1) <= d {
            k -= 1;
        }
        k
    }
}

/// Coupon facts of a security at settlement.
struct Coupon {
    pcd: i64,
    ncd: i64,
    num: i64,
    /// Days from the previous coupon date to settlement.
    a: f64,
    /// Days in the coupon period.
    e: f64,
    /// Days from settlement to the next coupon date.
    dsc: f64,
}

fn coupon(settle: i64, mat: i64, freq: i64, basis: i64) -> R<Coupon> {
    guard(settle < mat, Num)?;
    let s = Schedule::new(mat, freq)?;
    let k = s.index_of(settle).max(1);
    let (pcd, ncd) = (s.date(k), s.date(k - 1));
    let e = match basis {
        1 => (ncd - pcd) as f64,
        3 => 365.0 / freq as f64,
        _ => 360.0 / freq as f64,
    };
    let a = days_between(pcd, settle, basis)?;
    let dsc = match basis {
        0 | 4 => e - a,
        _ => (ncd - settle) as f64,
    };
    Ok(Coupon {
        pcd,
        ncd,
        num: k,
        a,
        e,
        dsc,
    })
}

/// Parses (settlement, maturity, frequency, basis) at argument positions `s, m, f, b`.
fn bond_dates(
    c: &CallCtx<'_>,
    v: &[Value],
    (s, m, f, b): (usize, usize, usize, usize),
) -> R<(i64, i64, i64, i64)> {
    let settle = date(c, &v[s])?;
    let mat = date(c, &v[m])?;
    let freq = freq_check(nv(v, f)?)?;
    let basis = basis_check(nv(v, b)?)?;
    guard(settle < mat, Num)?;
    Ok((settle, mat, freq, basis))
}

fn coup_fn(c: &CallCtx<'_>, args: &[Arg], which: u8) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, f, b) = bond_dates(c, v, (0, 1, 2, 3))?;
        let cp = coupon(s, m, f, b)?;
        match which {
            0 => Ok(cp.a),
            1 => Ok(cp.e),
            2 => Ok(cp.dsc),
            3 => serial_out(c, cp.ncd),
            4 => Ok(cp.num as f64),
            _ => serial_out(c, cp.pcd),
        }
    })
}

fn f_coupdaybs(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 0)
}
fn f_coupdays(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 1)
}
fn f_coupdaysnc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 2)
}
fn f_coupncd(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 3)
}
fn f_coupnum(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 4)
}
fn f_couppcd(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    coup_fn(c, args, 5)
}

/// Clean price per 100 face value of a coupon bond.
fn bond_price(cp: &Coupon, rate: f64, yld: f64, red: f64, freq: i64) -> f64 {
    let f = freq as f64;
    let cf = 100.0 * rate / f;
    let y = yld / f;
    let dsc_e = cp.dsc / cp.e;
    let accrued = cf * cp.a / cp.e;
    if cp.num == 1 {
        return (red + cf) / (1.0 + dsc_e * y) - accrued;
    }
    let n = cp.num as f64;
    let mut p = red / pow(1.0 + y, n - 1.0 + dsc_e);
    for k in 1..=cp.num {
        p += cf / pow(1.0 + y, k as f64 - 1.0 + dsc_e);
    }
    p - accrued
}

fn f_price(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, f, b) = bond_dates(c, v, (0, 1, 5, 6))?;
        let (rate, yld, red) = (nv(v, 2)?, nv(v, 3)?, nv(v, 4)?);
        guard(rate >= 0.0 && yld >= 0.0 && red > 0.0, Num)?;
        let cp = coupon(s, m, f, b)?;
        Ok(bond_price(&cp, rate, yld, red, f))
    })
}

fn f_yield(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, f, b) = bond_dates(c, v, (0, 1, 5, 6))?;
        let (rate, pr, red) = (nv(v, 2)?, nv(v, 3)?, nv(v, 4)?);
        guard(rate >= 0.0 && pr > 0.0 && red > 0.0, Num)?;
        let cp = coupon(s, m, f, b)?;
        let fq = f as f64;
        if cp.num == 1 {
            let k = pr / 100.0 + cp.a / cp.e * rate / fq;
            return Ok((red / 100.0 + rate / fq - k) / k * fq * cp.e / cp.dsc);
        }
        // The price falls strictly with the yield: bracket the root, then bisect.
        let price = |y: f64| bond_price(&cp, rate, y, red, f) - pr;
        let (mut lo, mut hi) = (0.0, 1.0);
        let mut i = 0;
        while price(lo) < 0.0 && i < 200 {
            hi = lo;
            lo = (lo - fq) / 2.0;
            i += 1;
        }
        while price(hi) > 0.0 && i < 400 {
            lo = hi;
            hi *= 2.0;
            i += 1;
        }
        guard(price(lo) >= 0.0 && price(hi) <= 0.0, Num)?;
        for _ in 0..200 {
            let mid = (lo + hi) / 2.0;
            if mid == lo || mid == hi {
                break;
            }
            if price(mid) > 0.0 {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok((lo + hi) / 2.0)
    })
}

/// Macaulay duration in years.
fn duration(v: &[Value], c: &CallCtx<'_>) -> R<(f64, f64, i64)> {
    let (s, m, f, b) = bond_dates(c, v, (0, 1, 4, 5))?;
    let (cpn, yld) = (nv(v, 2)?, nv(v, 3)?);
    guard(cpn >= 0.0 && yld >= 0.0, Num)?;
    let cp = coupon(s, m, f, b)?;
    let fq = f as f64;
    let (cf, y, dsc_e) = (100.0 * cpn / fq, yld / fq, cp.dsc / cp.e);
    let (mut dur, mut p) = (0.0, 0.0);
    for k in 1..=cp.num {
        let t = k as f64 - 1.0 + dsc_e;
        let amount = if k == cp.num { cf + 100.0 } else { cf };
        let pvk = amount / pow(1.0 + y, t);
        dur += t * pvk;
        p += pvk;
    }
    guard(p != 0.0, Num)?;
    Ok((dur / p / fq, yld, f))
}

fn f_duration(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| Ok(duration(v, c)?.0))
}

fn f_mduration(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (d, yld, f) = duration(v, c)?;
        Ok(d / (1.0 + yld / f as f64))
    })
}

/// ACCRINT: interest accrued over the quasi-coupon periods anchored on `first_interest`, from
/// `issue` (calc_method TRUE or omitted, or settlement not after `first_interest`) or else from
/// the last coupon date before settlement. Unverified: Excel's exact calc_method FALSE
/// behaviour when settlement falls after the first interest date, and its day counts for
/// partial 30/360 periods around month ends.
fn f_accrint(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_par = present(args, 4);
    let has_method = present(args, 7);
    lift_all(c, args, &|v| {
        let issue = date(c, &v[0])?;
        let first = date(c, &v[1])?;
        let settle = date(c, &v[2])?;
        let rate = nv(v, 3)?;
        let par = opt(v, 4, has_par, 1000.0)?;
        let freq = freq_check(nv(v, 5)?)?;
        let basis = basis_check(nv(v, 6)?)?;
        let from_issue = if has_method { to_bool(&v[7])? } else { true };
        guard(rate > 0.0 && par > 0.0 && issue < settle, Num)?;
        let sch = Schedule::new(first, freq)?;
        let start = if !from_issue && settle > first {
            sch.date(sch.index_of(settle))
        } else {
            issue
        };
        let mut k = sch.index_of(start);
        let mut sum = 0.0;
        loop {
            let (pcd, ncd) = (sch.date(k), sch.date(k - 1));
            let from = start.max(pcd);
            let to = settle.min(ncd);
            if from < to {
                let e = match basis {
                    1 => (ncd - pcd) as f64,
                    3 => 365.0 / freq as f64,
                    _ => 360.0 / freq as f64,
                };
                sum += days_between(from, to, basis)? / e;
            }
            if ncd >= settle {
                break;
            }
            k -= 1;
        }
        Ok(par * rate / freq as f64 * sum)
    })
}

/// ACCRINTM(issue, settlement, rate, [par = 1000], [basis = 0]): `par * rate * yearfrac`.
fn f_accrintm(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let (has_par, has_basis) = (present(args, 3), present(args, 4));
    lift_all(c, args, &|v| {
        let issue = date(c, &v[0])?;
        let settle = date(c, &v[1])?;
        let rate = nv(v, 2)?;
        let par = opt(v, 3, has_par, 1000.0)?;
        let basis = basis_check(opt(v, 4, has_basis, 0.0)?)?;
        guard(rate > 0.0 && par > 0.0 && issue < settle, Num)?;
        Ok(par * rate * year_frac(issue, settle, basis)?)
    })
}

/// AMORLINC(cost, date_purchased, first_period, salvage, period, rate, [basis = 0]): French
/// linear depreciation. Period 0 is the (pro-rated) first period; `period` is truncated.
fn f_amorlinc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_basis = present(args, 6);
    lift_all(c, args, &|v| {
        let cost = nv(v, 0)?;
        let purchased = date(c, &v[1])?;
        let first = date(c, &v[2])?;
        let salvage = nv(v, 3)?;
        let period = nv(v, 4)?.trunc();
        let rate = nv(v, 5)?;
        let basis = basis_check(opt(v, 6, has_basis, 0.0)?)?;
        guard(
            cost > 0.0 && salvage >= 0.0 && salvage <= cost && period >= 0.0 && rate > 0.0,
            Num,
        )?;
        guard(purchased <= first, Num)?;
        let one = cost * rate;
        let first_amount = year_frac(purchased, first, basis)? * one;
        let full = ((cost - salvage - first_amount) / one).floor().max(0.0);
        Ok(if period == 0.0 {
            first_amount.min(cost - salvage)
        } else if period <= full {
            one
        } else if period == full + 1.0 {
            (cost - salvage - one * full - first_amount).max(0.0)
        } else {
            0.0
        })
    })
}

/// Shared inputs of ODDLPRICE / ODDLYIELD, as in Excel's documentation: the odd last period is
/// cut into quasi-coupon periods counted forward from `last_interest` (the last one is cut short
/// at maturity). Each is measured against its normal length `NLi` (the actual length for basis 1,
/// else `360/freq`, or `365/freq` for basis 3). Returns `(Σ DCi/NLi, Σ DSCi/NLi, Σ Ai/NLi, freq)`
/// with `DCi` the days of period `i` up to maturity, `DSCi` the days of it after settlement and
/// `Ai` the days of it before settlement.
fn oddl_terms(c: &CallCtx<'_>, v: &[Value]) -> R<(f64, f64, f64, f64)> {
    let settle = date(c, &v[0])?;
    let mat = date(c, &v[1])?;
    let last = date(c, &v[2])?;
    let fq = freq_check(nv(v, 6)?)?;
    let basis = basis_check(if v.len() > 7 { nv(v, 7)? } else { 0.0 })?;
    guard(last < settle && settle < mat, Num)?;
    let anchor = day_to_civil(last).ok_or(Num)?;
    let eom = anchor.d == days_in_month(anchor.y, anchor.m);
    let step = 12 / fq;
    let (mut dc, mut dsc, mut a) = (0.0, 0.0, 0.0);
    let mut lo = last;
    let mut i = 0;
    while lo < mat {
        i += 1;
        guard(i <= 100_000, Num)?;
        let hi = shift_months(anchor, i * step, eom);
        let nl = match basis {
            1 => (hi - lo) as f64,
            3 => 365.0 / fq as f64,
            _ => 360.0 / fq as f64,
        };
        let end = hi.min(mat);
        dc += days_between(lo, end, basis)? / nl;
        if settle > lo {
            a += days_between(lo, settle.min(end), basis)? / nl;
        }
        if settle < end {
            dsc += days_between(settle.max(lo), end, basis)? / nl;
        }
        lo = hi;
    }
    Ok((dc, dsc, a, fq as f64))
}

/// Cash-flow facts of a security with an odd first coupon period (ODDFPRICE / ODDFYIELD).
struct OddF {
    freq: f64,
    /// Σ DCi/NLi: the odd first period in quasi-coupon periods.
    dc: f64,
    /// Σ Ai/NLi: accrued part of it at settlement.
    a: f64,
    /// Whole quasi-coupon periods between the settlement's one and the first coupon, plus the
    /// remaining fraction of the settlement's own period (DSC/E).
    t0: f64,
    /// Regular coupon periods from the first coupon to maturity.
    m: f64,
}

/// Quasi-coupon periods are counted back from `first_coupon` in steps of `12/freq` months;
/// `NLi` is the normal length of period `i` (actual days for basis 1, else 360/freq, or 365/freq
/// for basis 3), as in Excel's documentation of ODDFPRICE.
fn oddf_terms(c: &CallCtx<'_>, v: &[Value]) -> R<OddF> {
    let settle = date(c, &v[0])?;
    let mat = date(c, &v[1])?;
    let issue = date(c, &v[2])?;
    let first = date(c, &v[3])?;
    let fq = freq_check(nv(v, 7)?)?;
    let basis = basis_check(if v.len() > 8 { nv(v, 8)? } else { 0.0 })?;
    guard(issue < settle && settle < first && first < mat, Num)?;
    let anchor = day_to_civil(first).ok_or(Num)?;
    let eom = anchor.d == days_in_month(anchor.y, anchor.m);
    let step = 12 / fq;
    let nl = |lo: i64, hi: i64| match basis {
        1 => (hi - lo) as f64,
        3 => 365.0 / fq as f64,
        _ => 360.0 / fq as f64,
    };
    // Quasi-coupon boundaries going back from the first coupon until one reaches the issue date.
    let mut bounds = vec![first];
    while *bounds.last().unwrap_or(&first) > issue {
        let k = bounds.len() as i64;
        guard(k <= 100_000, Num)?;
        bounds.push(shift_months(anchor, -k * step, eom));
    }
    bounds.reverse(); // ascending: bounds[0] <= issue, last = first
    let (mut dc, mut a) = (0.0, 0.0);
    let (mut nq, mut frac) = (0.0, 0.0);
    for w in bounds.windows(2) {
        let (s0, e0) = (w[0], w[1]);
        let n = nl(s0, e0);
        let lo = issue.max(s0);
        dc += days_between(lo, e0, basis)? / n;
        if settle > lo {
            a += days_between(lo, settle.min(e0), basis)? / n;
        }
        if s0 <= settle && settle < e0 {
            frac = days_between(settle, e0, basis)? / n;
        } else if s0 >= settle {
            nq += 1.0;
        }
    }
    let first_civil = anchor;
    let mut m = 0.0;
    loop {
        let d = shift_months(first_civil, m as i64 * step, eom);
        if d >= mat {
            break;
        }
        m += 1.0;
        guard(m <= 100_000.0, Num)?;
    }
    Ok(OddF {
        freq: fq as f64,
        dc,
        a,
        t0: nq + frac,
        m,
    })
}

fn oddf_price(t: &OddF, rate: f64, yld: f64, red: f64) -> f64 {
    let c = 100.0 * rate / t.freq;
    let g = 1.0 + yld / t.freq;
    let mut p = red / pow(g, t.m + t.t0) + c * t.dc / pow(g, t.t0);
    let mut k = 1.0;
    while k <= t.m {
        p += c / pow(g, k + t.t0);
        k += 1.0;
    }
    p - c * t.a
}

/// ODDFPRICE(settlement, maturity, issue, first_coupon, rate, yld, redemption, frequency,
/// [basis]).
fn f_oddfprice(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let t = oddf_terms(c, v)?;
        let (rate, yld, red) = (nv(v, 4)?, nv(v, 5)?, nv(v, 6)?);
        guard(rate >= 0.0 && yld >= 0.0 && red > 0.0, Num)?;
        Ok(oddf_price(&t, rate, yld, red))
    })
}

/// ODDFYIELD(settlement, maturity, issue, first_coupon, rate, pr, redemption, frequency,
/// [basis]): the yield at which ODDFPRICE equals `pr` (the price falls strictly with the yield).
fn f_oddfyield(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let t = oddf_terms(c, v)?;
        let (rate, pr, red) = (nv(v, 4)?, nv(v, 5)?, nv(v, 6)?);
        guard(rate >= 0.0 && pr > 0.0 && red > 0.0, Num)?;
        let f = |y: f64| oddf_price(&t, rate, y, red) - pr;
        let (mut lo, mut hi) = (0.0, 1.0);
        let mut i = 0;
        while f(lo) < 0.0 && i < 200 {
            hi = lo;
            lo = (lo - t.freq) / 2.0;
            i += 1;
        }
        while f(hi) > 0.0 && i < 400 {
            lo = hi;
            hi *= 2.0;
            i += 1;
        }
        guard(f(lo) >= 0.0 && f(hi) <= 0.0, Num)?;
        for _ in 0..200 {
            let mid = (lo + hi) / 2.0;
            if mid == lo || mid == hi {
                break;
            }
            if f(mid) > 0.0 {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok((lo + hi) / 2.0)
    })
}

/// ODDLPRICE(settlement, maturity, last_interest, rate, yld, redemption, frequency, [basis]).
fn f_oddlprice(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_basis = present(args, 7);
    lift_all(c, args, &|v| {
        let (dc, dsc, a, f) = oddl_terms(c, &v[..if has_basis { 8 } else { 7 }])?;
        let (rate, yld, red) = (nv(v, 3)?, nv(v, 4)?, nv(v, 5)?);
        guard(rate >= 0.0 && yld >= 0.0 && red > 0.0, Num)?;
        let p = (red + dc * 100.0 * rate / f) / (1.0 + dsc * yld / f);
        Ok(p - a * 100.0 * rate / f)
    })
}

/// ODDLYIELD(settlement, maturity, last_interest, rate, pr, redemption, frequency, [basis]).
fn f_oddlyield(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let has_basis = present(args, 7);
    lift_all(c, args, &|v| {
        let (dc, dsc, a, f) = oddl_terms(c, &v[..if has_basis { 8 } else { 7 }])?;
        let (rate, pr, red) = (nv(v, 3)?, nv(v, 4)?, nv(v, 5)?);
        guard(rate >= 0.0 && pr > 0.0 && red > 0.0, Num)?;
        let k = pr + a * 100.0 * rate / f;
        Ok(((red + dc * 100.0 * rate / f) / k - 1.0) * f / dsc)
    })
}

/// (settlement, maturity, basis) of the discount-security functions at positions 0, 1, `b`.
fn disc_dates(c: &CallCtx<'_>, v: &[Value], b: usize) -> R<(i64, i64, i64)> {
    let s = date(c, &v[0])?;
    let m = date(c, &v[1])?;
    let basis = basis_check(nv(v, b)?)?;
    guard(s < m, Num)?;
    Ok((s, m, basis))
}

fn f_disc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, b) = disc_dates(c, v, 4)?;
        let (pr, red) = (nv(v, 2)?, nv(v, 3)?);
        guard(pr > 0.0 && red > 0.0, Num)?;
        Ok((red - pr) / red / year_frac(s, m, b)?)
    })
}

fn f_intrate(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, b) = disc_dates(c, v, 4)?;
        let (inv, red) = (nv(v, 2)?, nv(v, 3)?);
        guard(inv > 0.0 && red > 0.0, Num)?;
        Ok((red - inv) / inv / year_frac(s, m, b)?)
    })
}

fn f_received(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, b) = disc_dates(c, v, 4)?;
        let (inv, disc) = (nv(v, 2)?, nv(v, 3)?);
        guard(inv > 0.0 && disc > 0.0, Num)?;
        let d = 1.0 - disc * year_frac(s, m, b)?;
        guard(d > 0.0, Num)?;
        Ok(inv / d)
    })
}

fn f_pricedisc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, b) = disc_dates(c, v, 4)?;
        let (disc, red) = (nv(v, 2)?, nv(v, 3)?);
        guard(disc > 0.0 && red > 0.0, Num)?;
        Ok(red - disc * red * year_frac(s, m, b)?)
    })
}

fn f_yielddisc(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (s, m, b) = disc_dates(c, v, 4)?;
        let (pr, red) = (nv(v, 2)?, nv(v, 3)?);
        guard(pr > 0.0 && red > 0.0, Num)?;
        Ok((red - pr) / pr / year_frac(s, m, b)?)
    })
}

/// Year fractions (issue->maturity, issue->settlement, settlement->maturity) of PRICEMAT and
/// YIELDMAT.
fn mat_fracs(c: &CallCtx<'_>, v: &[Value]) -> R<(f64, f64, f64)> {
    let (s, m, b) = disc_dates(c, v, 5)?;
    let issue = date(c, &v[2])?;
    guard(issue < s, Num)?;
    Ok((
        year_frac(issue, m, b)?,
        year_frac(issue, s, b)?,
        year_frac(s, m, b)?,
    ))
}

fn f_pricemat(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (dim, a, dsm) = mat_fracs(c, v)?;
        let (rate, yld) = (nv(v, 3)?, nv(v, 4)?);
        guard(rate >= 0.0 && yld >= 0.0, Num)?;
        Ok((100.0 + dim * rate * 100.0) / (1.0 + dsm * yld) - a * rate * 100.0)
    })
}

fn f_yieldmat(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let (dim, a, dsm) = mat_fracs(c, v)?;
        let (rate, pr) = (nv(v, 3)?, nv(v, 4)?);
        guard(rate >= 0.0 && pr > 0.0, Num)?;
        let k = pr / 100.0 + a * rate;
        Ok((1.0 + dim * rate - k) / k / dsm)
    })
}

/// (settlement, maturity) of a Treasury bill: maturity after settlement, within one year.
fn tbill_days(c: &CallCtx<'_>, v: &[Value]) -> R<f64> {
    let s = date(c, &v[0])?;
    let m = date(c, &v[1])?;
    guard(s < m && m <= one_year_after(s)?, Num)?;
    Ok((m - s) as f64)
}

fn f_tbilleq(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let dsm = tbill_days(c, v)?;
        let disc = nv(v, 2)?;
        guard(disc > 0.0, Num)?;
        if dsm <= 182.0 {
            let d = 360.0 - disc * dsm;
            guard(d > 0.0, Num)?;
            return Ok(365.0 * disc / d);
        }
        let price = 100.0 * (1.0 - disc * dsm / 360.0);
        guard(price > 0.0, Num)?;
        let a = dsm / 365.0;
        let k = 2.0 * a - 1.0;
        let disc_ = a * a - k * (1.0 - 100.0 / price);
        guard(disc_ >= 0.0, Num)?;
        Ok((-2.0 * a + 2.0 * disc_.sqrt()) / k)
    })
}

fn f_tbillprice(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let dsm = tbill_days(c, v)?;
        let disc = nv(v, 2)?;
        guard(disc > 0.0, Num)?;
        let p = 100.0 * (1.0 - disc * dsm / 360.0);
        guard(p > 0.0, Num)?;
        Ok(p)
    })
}

fn f_tbillyield(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_all(c, args, &|v| {
        let dsm = tbill_days(c, v)?;
        let pr = nv(v, 2)?;
        guard(pr > 0.0, Num)?;
        Ok((100.0 - pr) / pr * 360.0 / dsm)
    })
}

// ---------------------------------------------------------------------------------------------

const fn xl(
    name: &'static str,
    file: &'static str,
    min: u8,
    max: u8,
    imp: vg_core::FnImpl,
) -> FnSpec {
    FnSpec {
        name,
        min_args: min,
        max_args: max,
        flags: FnFlags::NONE,
        file_name: Some(file),
        imp,
    }
}

/// Registers this family.
pub fn register(r: &mut Registry) {
    use crate::util::spec;
    r.register(spec("PMT", 3, 5, f_pmt));
    r.register(spec("IPMT", 4, 6, f_ipmt));
    r.register(spec("PPMT", 4, 6, f_ppmt));
    r.register(spec("PV", 3, 5, f_pv));
    r.register(spec("FV", 3, 5, f_fv));
    r.register(spec("NPER", 3, 5, f_nper));
    r.register(spec("RATE", 3, 6, f_rate));
    r.register(spec("CUMIPMT", 6, 6, f_cumipmt));
    r.register(spec("CUMPRINC", 6, 6, f_cumprinc));
    r.register(spec("ISPMT", 4, 4, f_ispmt));
    r.register(spec("EFFECT", 2, 2, f_effect));
    r.register(spec("NOMINAL", 2, 2, f_nominal));
    r.register(xl("RRI", "_xlfn.RRI", 3, 3, f_rri));
    r.register(xl("PDURATION", "_xlfn.PDURATION", 3, 3, f_pduration));
    r.register(spec("FVSCHEDULE", 2, 2, f_fvschedule));
    r.register(spec("NPV", 2, 255, f_npv));
    r.register(spec("XNPV", 3, 3, f_xnpv));
    r.register(spec("IRR", 1, 2, f_irr));
    r.register(spec("XIRR", 2, 3, f_xirr));
    r.register(spec("MIRR", 3, 3, f_mirr));
    r.register(spec("SLN", 3, 3, f_sln));
    r.register(spec("SYD", 4, 4, f_syd));
    r.register(spec("DB", 4, 5, f_db));
    r.register(spec("DDB", 4, 5, f_ddb));
    r.register(spec("VDB", 5, 7, f_vdb));
    r.register(spec("DOLLARDE", 2, 2, f_dollarde));
    r.register(spec("DOLLARFR", 2, 2, f_dollarfr));
    r.register(spec("TBILLEQ", 3, 3, f_tbilleq));
    r.register(spec("TBILLPRICE", 3, 3, f_tbillprice));
    r.register(spec("TBILLYIELD", 3, 3, f_tbillyield));
    r.register(spec("ACCRINT", 6, 8, f_accrint));
    r.register(spec("ACCRINTM", 3, 5, f_accrintm));
    r.register(spec("AMORLINC", 6, 7, f_amorlinc));
    r.register(spec("ODDFPRICE", 8, 9, f_oddfprice));
    r.register(spec("ODDFYIELD", 8, 9, f_oddfyield));
    r.register(spec("ODDLPRICE", 7, 8, f_oddlprice));
    r.register(spec("ODDLYIELD", 7, 8, f_oddlyield));
    r.register(spec("PRICE", 6, 7, f_price));
    r.register(spec("YIELD", 6, 7, f_yield));
    r.register(spec("DURATION", 5, 6, f_duration));
    r.register(spec("MDURATION", 5, 6, f_mduration));
    r.register(spec("COUPDAYBS", 3, 4, f_coupdaybs));
    r.register(spec("COUPDAYS", 3, 4, f_coupdays));
    r.register(spec("COUPDAYSNC", 3, 4, f_coupdaysnc));
    r.register(spec("COUPNCD", 3, 4, f_coupncd));
    r.register(spec("COUPNUM", 3, 4, f_coupnum));
    r.register(spec("COUPPCD", 3, 4, f_couppcd));
    r.register(spec("DISC", 4, 5, f_disc));
    r.register(spec("INTRATE", 4, 5, f_intrate));
    r.register(spec("RECEIVED", 4, 5, f_received));
    r.register(spec("PRICEDISC", 4, 5, f_pricedisc));
    r.register(spec("PRICEMAT", 5, 6, f_pricemat));
    r.register(spec("YIELDDISC", 4, 5, f_yielddisc));
    r.register(spec("YIELDMAT", 5, 6, f_yieldmat));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn close(v: Value, want: f64, tol: f64) {
        match v {
            Value::Number(x) => assert!((x - want).abs() <= tol, "got {x}, want {want}"),
            other => panic!("got {other:?}, want {want}"),
        }
    }

    #[test]
    fn annuity_closed_forms() {
        let m = Mock::new();
        close(
            m.call("PMT", &[n(0.08 / 12.0), n(10.0), n(10000.0)]),
            -1037.03,
            0.005,
        );
        close(m.call("PMT", &[n(0.0), n(10.0), n(1000.0)]), -100.0, 1e-12);
        assert_eq!(m.call("PMT", &[n(0.1), n(0.0), n(1.0)]), ve(ErrorKind::Num));
        close(
            m.call("FV", &[n(0.12 / 12.0), n(12.0), n(-1000.0)]),
            12682.50,
            0.005,
        );
        close(
            m.call(
                "PV",
                &[n(0.08 / 12.0), n(240.0), n(500.0), Arg::Missing, n(0.0)],
            ),
            -59777.15,
            0.005,
        );
        close(
            m.call(
                "NPER",
                &[n(0.01), n(-100.0), n(-1000.0), n(10000.0), n(1.0)],
            ),
            59.6738657,
            1e-7,
        );
        // Round trips between the closed forms.
        let p = pmt(0.05, 30.0, 1000.0, 50.0, 1.0).unwrap();
        assert!((pv(0.05, 30.0, p, 50.0, 1.0) - 1000.0).abs() < 1e-9);
        assert!((fv(0.05, 30.0, p, 1000.0, 1.0) - 50.0).abs() < 1e-9);
        assert!((nper(0.05, p, 1000.0, 50.0, 1.0).unwrap() - 30.0).abs() < 1e-9);
        assert!((rate(30.0, p, 1000.0, 50.0, 1.0, 0.1).unwrap() - 0.05).abs() < 1e-9);
        // Tiny rates do not lose precision.
        let a = pmt(1e-12, 10.0, 1000.0, 0.0, 0.0).unwrap();
        assert!((a + 100.0).abs() < 1e-6);
    }

    #[test]
    fn type_and_optional_args() {
        let m = Mock::new();
        let a = m.call("PMT", &[n(0.01), n(10.0), n(1000.0), n(0.0), n(1.0)]);
        let b = m.call("PMT", &[n(0.01), n(10.0), n(1000.0), n(0.0), n(-3.0)]);
        assert_eq!(a, b);
        // RATE guess omitted with `,,` uses 0.1.
        let g = m.call(
            "RATE",
            &[n(48.0), n(-200.0), n(8000.0), n(0.0), n(0.0), Arg::Missing],
        );
        close(g, 0.00770147, 1e-8);
        assert_eq!(
            m.call("PMT", &[t("x"), n(1.0), n(1.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            m.call("PMT", &[e(ErrorKind::NA), n(1.0), n(1.0)]),
            ve(ErrorKind::NA)
        );
    }

    #[test]
    fn interest_and_principal() {
        let m = Mock::new();
        close(
            m.call("IPMT", &[n(0.1), n(3.0), n(3.0), n(8000.0)]),
            -292.45,
            0.005,
        );
        close(
            m.call("PPMT", &[n(0.08), n(10.0), n(10.0), n(200000.0)]),
            -27598.05,
            0.005,
        );
        assert_eq!(
            m.call("IPMT", &[n(0.1), n(4.0), n(3.0), n(8000.0)]),
            ve(ErrorKind::Num)
        );
        let args = |s: f64, e: f64| vec![n(0.0075), n(360.0), n(125000.0), n(s), n(e), n(0.0)];
        close(m.call("CUMIPMT", &args(13.0, 24.0)), -11135.23213, 1e-5);
        close(m.call("CUMPRINC", &args(13.0, 24.0)), -934.1071234, 1e-6);
        // Type 1: interest and principal still add up to the payments.
        let t1 = |f: &str| m.call(f, &[n(0.01), n(12.0), n(1000.0), n(1.0), n(12.0), n(1.0)]);
        let total = 12.0 * pmt(0.01, 12.0, 1000.0, 0.0, 1.0).unwrap();
        match (t1("CUMIPMT"), t1("CUMPRINC")) {
            (Value::Number(i), Value::Number(p)) => assert!((i + p - total).abs() < 1e-9),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn cash_flow_functions() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![
                vn(-70000.0),
                vn(12000.0),
                vn(15000.0),
                vn(18000.0),
                vn(21000.0),
                vn(26000.0),
            ],
        );
        close(m.call("IRR", &[r("A1:A6")]), 0.086630948, 1e-8);
        close(m.call("IRR", &[r("A1:A3"), n(-0.1)]), -0.443506941, 1e-8);
        close(
            m.call(
                "NPV",
                &[n(0.1), n(-10000.0), n(3000.0), n(4200.0), n(6800.0)],
            ),
            1188.44,
            0.005,
        );
        // NPV over a reference ignores text; MIRR / IRR need both signs.
        m.set("A7", vt("note"));
        close(m.call("IRR", &[r("A1:A7")]), 0.086630948, 1e-8);
        let pos = arr(vec![vec![vn(1.0), vn(2.0)]]);
        assert_eq!(
            m.call("IRR", std::slice::from_ref(&pos)),
            ve(ErrorKind::Num)
        );
        assert_eq!(m.call("MIRR", &[pos, n(0.1), n(0.1)]), ve(ErrorKind::Div0));
        let vals = arr(vec![vec![
            vn(-10000.0),
            vn(2750.0),
            vn(4250.0),
            vn(3250.0),
            vn(2750.0),
        ]]);
        let dates = arr(vec![vec![
            vn(39448.0),
            vn(39508.0),
            vn(39751.0),
            vn(39859.0),
            vn(39904.0),
        ]]);
        close(
            m.call("XNPV", &[n(0.09), vals.clone(), dates.clone()]),
            2086.6476,
            1e-4,
        );
        close(m.call("XIRR", &[vals, dates]), 0.373362535, 1e-8);
    }

    #[test]
    fn lifting() {
        let m = Mock::new();
        let rates = arr(vec![vec![vn(0.0), vn(0.1)]]);
        match m.call("NPV", &[rates.clone(), n(100.0), n(100.0)]) {
            Value::Array(a) => {
                assert_eq!((a.rows, a.cols), (1, 2));
                assert_eq!(a.data[0], vn(200.0));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            m.call("PMT", &[rates, n(2.0), n(100.0)]),
            Value::Array(_)
        ));
        // A values array is not lifted.
        let flows = arr(vec![vec![vn(-100.0), vn(110.0)]]);
        close(m.call("IRR", &[flows]), 0.1, 1e-9);
    }

    #[test]
    fn depreciation() {
        let m = Mock::new();
        let db = |p: f64| m.call("DB", &[n(1e6), n(1e5), n(6.0), n(p), n(7.0)]);
        close(db(1.0), 186083.33, 0.005);
        close(db(7.0), 15845.10, 0.005);
        assert_eq!(db(8.0), ve(ErrorKind::Num));
        close(
            m.call("DDB", &[n(2400.0), n(300.0), n(10.0), n(10.0)]),
            22.12,
            0.005,
        );
        close(
            m.call("VDB", &[n(2400.0), n(300.0), n(120.0), n(6.0), n(18.0)]),
            396.31,
            0.005,
        );
        close(
            m.call(
                "VDB",
                &[n(2400.0), n(300.0), n(10.0), n(0.0), n(0.875), n(1.5)],
            ),
            315.0,
            1e-9,
        );
        // Whole-life VDB depreciates exactly down to salvage.
        close(
            m.call("VDB", &[n(5000.0), n(500.0), n(7.0), n(0.0), n(7.0)]),
            4500.0,
            1e-9,
        );
        close(
            m.call("SYD", &[n(30000.0), n(7500.0), n(10.0), n(1.0)]),
            4090.91,
            0.005,
        );
        assert_eq!(
            m.call("SLN", &[n(1.0), n(0.0), n(0.0)]),
            ve(ErrorKind::Div0)
        );
    }

    #[test]
    fn huge_period_counts_are_capped() {
        let m = Mock::new();
        let start = std::time::Instant::now();
        let big = [n(0.01), n(1e12), n(1.0), n(1.0), n(1e12), n(0.0)];
        assert_eq!(m.call("CUMIPMT", &big), ve(ErrorKind::Num));
        assert_eq!(m.call("CUMPRINC", &big), ve(ErrorKind::Num));
        assert_eq!(
            m.call("VDB", &[n(1.0), n(0.0), n(1e12), n(0.0), n(1e12)]),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call("VDB", &[n(1.0), n(0.0), n(1e12), n(1e12 - 1.0), n(1e12)]),
            ve(ErrorKind::Num)
        );
        close(
            m.call("VDB", &[n(1.0), n(0.0), n(1e12), n(0.0), n(1.0)]),
            2e-12,
            1e-16,
        );
        assert!(start.elapsed().as_secs() < 5);
    }

    #[test]
    fn dollar_fractions() {
        let m = Mock::new();
        close(m.call("DOLLARDE", &[n(1.02), n(16.0)]), 1.125, 1e-12);
        close(m.call("DOLLARFR", &[n(1.125), n(16.0)]), 1.02, 1e-12);
        assert_eq!(m.call("DOLLARDE", &[n(1.02), n(0.0)]), ve(ErrorKind::Div0));
        assert_eq!(m.call("DOLLARFR", &[n(1.0), n(-1.0)]), ve(ErrorKind::Num));
    }

    #[test]
    fn coupon_schedule() {
        // Maturity 2011-11-15, settlement 2011-01-25, semi-annual.
        let s = civil_to_day(Civil {
            y: 2011,
            m: 1,
            d: 25,
        });
        let mat = civil_to_day(Civil {
            y: 2011,
            m: 11,
            d: 15,
        });
        let cp = coupon(s, mat, 2, 1).unwrap();
        assert_eq!(cp.num, 2);
        assert_eq!(cp.a, 71.0);
        assert_eq!(cp.e, 181.0);
        assert_eq!(cp.dsc, 110.0);
        assert_eq!(cp.pcd, 40497);
        assert_eq!(cp.ncd, 40678);
        // End-of-month anchors keep month ends.
        let sch = Schedule::new(
            civil_to_day(Civil {
                y: 2011,
                m: 8,
                d: 31,
            }),
            4,
        )
        .unwrap();
        assert_eq!(
            sch.date(1),
            civil_to_day(Civil {
                y: 2011,
                m: 5,
                d: 31
            })
        );
        assert_eq!(
            sch.date(2),
            civil_to_day(Civil {
                y: 2011,
                m: 2,
                d: 28
            })
        );
        assert_eq!(
            sch.date(-1),
            civil_to_day(Civil {
                y: 2011,
                m: 11,
                d: 30
            })
        );
        let d = civil_to_day(Civil {
            y: 2011,
            m: 3,
            d: 1,
        });
        let k = sch.index_of(d);
        assert!(sch.date(k) <= d && d < sch.date(k - 1));
    }

    #[test]
    fn securities() {
        let m = Mock::new();
        let d = |y: i32, mo: u8, dd: u8| n(civil_to_day(Civil { y, m: mo, d: dd }) as f64);
        close(
            m.call(
                "PRICE",
                &[
                    d(2008, 2, 15),
                    d(2017, 11, 15),
                    n(0.0575),
                    n(0.065),
                    n(100.0),
                    n(2.0),
                    n(0.0),
                ],
            ),
            94.63436,
            1e-5,
        );
        close(
            m.call(
                "YIELD",
                &[
                    d(2008, 2, 15),
                    d(2016, 11, 15),
                    n(0.0575),
                    n(95.04287),
                    n(100.0),
                    n(2.0),
                    n(0.0),
                ],
            ),
            0.065,
            1e-6,
        );
        close(
            m.call(
                "DURATION",
                &[
                    d(2018, 7, 1),
                    d(2048, 1, 1),
                    n(0.08),
                    n(0.09),
                    n(2.0),
                    n(1.0),
                ],
            ),
            10.9191453,
            1e-6,
        );
        close(
            m.call(
                "ACCRINT",
                &[
                    d(2008, 3, 1),
                    d(2008, 8, 31),
                    d(2008, 5, 1),
                    n(0.1),
                    n(1000.0),
                    n(2.0),
                ],
            ),
            16.666667,
            1e-6,
        );
        close(
            m.call("TBILLPRICE", &[d(2008, 3, 31), d(2008, 6, 1), n(0.09)]),
            98.45,
            1e-9,
        );
        assert_eq!(
            m.call("TBILLPRICE", &[d(2008, 3, 31), d(2009, 4, 1), n(0.09)]),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call("COUPNUM", &[n(-1.0), d(2009, 4, 1), n(2.0)]),
            ve(ErrorKind::Num)
        );
    }

    #[test]
    fn accrintm_amorlinc_oddl() {
        let m = Mock::new();
        let d = |y: i32, mo: u8, dd: u8| n(civil_to_day(Civil { y, m: mo, d: dd }) as f64);
        // Excel docs, ACCRINTM: issue 4/1/2008, settlement 6/15/2008, rate 10%, par 1000, basis 3
        // => 20.54794521.
        close(
            m.call(
                "ACCRINTM",
                &[d(2008, 4, 1), d(2008, 6, 15), n(0.1), n(1000.0), n(3.0)],
            ),
            20.54794521,
            1e-8,
        );
        // par defaults to 1000, basis to 0 (30/360: 74 days).
        close(
            m.call("ACCRINTM", &[d(2008, 4, 1), d(2008, 6, 15), n(0.1)]),
            1000.0 * 0.1 * 74.0 / 360.0,
            1e-9,
        );
        for bad in [
            [d(2008, 6, 15), d(2008, 4, 1), n(0.1)],
            [d(2008, 4, 1), d(2008, 6, 15), n(0.0)],
        ] {
            assert_eq!(m.call("ACCRINTM", &bad), ve(ErrorKind::Num));
        }
        // Excel docs, AMORLINC: cost 2400, purchased 8/19/2008, first period ends 12/31/2008,
        // salvage 300, period 1, rate 15%, basis 1 => 360.
        let am = |per: f64| {
            m.call(
                "AMORLINC",
                &[
                    n(2400.0),
                    d(2008, 8, 19),
                    d(2008, 12, 31),
                    n(300.0),
                    n(per),
                    n(0.15),
                    n(1.0),
                ],
            )
        };
        close(am(1.0), 360.0, 1e-9);
        close(am(0.0), 134.0 / 366.0 * 360.0, 1e-9);
        close(am(5.0), 360.0, 1e-9);
        // Remainder in period 6, nothing after it; the periods add up to cost - salvage.
        let total: f64 = (0..=8)
            .map(|p| match am(p as f64) {
                Value::Number(x) => x,
                o => panic!("{o:?}"),
            })
            .sum();
        close(Value::Number(total), 2100.0, 1e-9);
        close(am(9.0), 0.0, 0.0);
        // Excel docs, ODDLPRICE: settlement 2/7/2008, maturity 6/15/2008, last interest
        // 10/15/2007, rate 3.75%, yield 4.05%, redemption 100, semi-annual, basis 0 => 99.87829.
        let oddl = |f: &str, x: f64| {
            m.call(
                f,
                &[
                    d(2008, 2, 7),
                    d(2008, 6, 15),
                    d(2007, 10, 15),
                    n(0.0375),
                    n(x),
                    n(100.0),
                    n(2.0),
                    n(0.0),
                ],
            )
        };
        close(oddl("ODDLPRICE", 0.0405), 99.87829, 1e-5);
        // Excel docs, ODDLYIELD: settlement 4/20/2008, maturity 6/15/2008, last interest
        // 12/24/2007, rate 3.75%, price 99.875, redemption 100, semi-annual, basis 0 => 0.045192.
        close(
            m.call(
                "ODDLYIELD",
                &[
                    d(2008, 4, 20),
                    d(2008, 6, 15),
                    d(2007, 12, 24),
                    n(0.0375),
                    n(99.875),
                    n(100.0),
                    n(2.0),
                    n(0.0),
                ],
            ),
            0.045192,
            1e-6,
        );
        let y = oddl("ODDLYIELD", 99.875);
        assert!(matches!(y, Value::Number(_)));
        // Basis 1 with an odd last period longer than one coupon period (quasi-coupon sum):
        // DC = 1.33333, A = 0.62842, DSC = 0.70492 => 99.87917.
        let oddl_b = |f: &str, x: f64, basis: f64| {
            m.call(
                f,
                &[
                    d(2008, 2, 7),
                    d(2008, 6, 15),
                    d(2007, 10, 15),
                    n(0.0375),
                    n(x),
                    n(100.0),
                    n(2.0),
                    n(basis),
                ],
            )
        };
        close(oddl_b("ODDLPRICE", 0.0405, 1.0), 99.87917, 1e-5);
        // Every basis: ODDLYIELD inverts ODDLPRICE, and the price falls as the yield rises.
        for basis in 0..=4 {
            let basis = basis as f64;
            let Value::Number(p) = oddl_b("ODDLPRICE", 0.0405, basis) else {
                panic!("basis {basis}")
            };
            assert!((99.8..100.0).contains(&p), "basis {basis}: {p}");
            close(oddl_b("ODDLYIELD", p, basis), 0.0405, 1e-9);
            let Value::Number(hi) = oddl_b("ODDLPRICE", 0.06, basis) else {
                panic!()
            };
            assert!(hi < p);
        }
        assert_eq!(oddl_b("ODDLPRICE", 0.0405, 5.0), ve(ErrorKind::Num));
        // Excel docs, ODDFPRICE: settlement 11/11/2008, maturity 3/1/2021, issue 10/15/2008,
        // first coupon 3/1/2009, rate 7.85%, yield 6.25%, redemption 100, semi-annual, basis 1
        // => 113.597717.
        let oddf = |f: &str, rate: f64, x: f64, basis: f64| {
            m.call(
                f,
                &[
                    d(2008, 11, 11),
                    d(2021, 3, 1),
                    d(2008, 10, 15),
                    d(2009, 3, 1),
                    n(rate),
                    n(x),
                    n(100.0),
                    n(2.0),
                    n(basis),
                ],
            )
        };
        close(oddf("ODDFPRICE", 0.0785, 0.0625, 1.0), 113.597717, 1e-6);
        // Excel docs, ODDFYIELD: same dates, rate 5.75%, price 84.5, basis 0 => 0.0772.
        close(oddf("ODDFYIELD", 0.0575, 84.5, 0.0), 0.0772, 5e-5);
        for basis in 0..=4 {
            let basis = f64::from(basis);
            let Value::Number(p) = oddf("ODDFPRICE", 0.0575, 0.07, basis) else {
                panic!("basis {basis}")
            };
            close(oddf("ODDFYIELD", 0.0575, p, basis), 0.07, 1e-9);
        }
        // A long first coupon (issue more than one coupon period before the first coupon).
        let long = |f: &str, x: f64| {
            m.call(
                f,
                &[
                    d(2008, 12, 11),
                    d(2021, 3, 1),
                    d(2008, 4, 15),
                    d(2009, 3, 1),
                    n(0.0575),
                    n(x),
                    n(100.0),
                    n(2.0),
                    n(1.0),
                ],
            )
        };
        let Value::Number(p) = long("ODDFPRICE", 0.07) else {
            panic!()
        };
        assert!(p > 80.0 && p < 100.0, "{p}");
        close(long("ODDFYIELD", p), 0.07, 1e-9);
        // Dates out of order.
        assert_eq!(
            m.call(
                "ODDFPRICE",
                &[
                    d(2008, 11, 11),
                    d(2021, 3, 1),
                    d(2008, 12, 15),
                    d(2009, 3, 1),
                    n(0.05),
                    n(0.06),
                    n(100.0),
                    n(2.0)
                ]
            ),
            ve(ErrorKind::Num)
        );
        assert_eq!(
            m.call(
                "ODDLPRICE",
                &[
                    d(2008, 2, 7),
                    d(2008, 6, 15),
                    d(2008, 3, 1),
                    n(0.0375),
                    n(0.0405),
                    n(100.0),
                    n(2.0)
                ]
            ),
            ve(ErrorKind::Num)
        );
    }

    #[test]
    fn registration() {
        let reg = crate::default_registry();
        for name in ["PMT", "NPV", "XIRR", "VDB", "YIELDMAT", "COUPPCD"] {
            let s = reg.get(name).expect(name);
            assert!(s.file_name.is_none(), "{name}");
        }
        assert_eq!(reg.get("RRI").unwrap().file_name, Some("_xlfn.RRI"));
        assert_eq!(
            reg.get("PDURATION").unwrap().file_name,
            Some("_xlfn.PDURATION")
        );
    }

    proptest::proptest! {
        /// No NaN/Inf ever escapes and nothing panics, whatever the inputs.
        #[test]
        fn never_non_finite(a in -1e3f64..1e3, b in -1e3f64..1e3, c in -1e6f64..1e6, d in -2.0f64..2.0) {
            let m = Mock::new();
            for f in ["PMT", "PV", "FV", "NPER", "RATE"] {
                let v = m.call(f, &[n(d), n(a), n(c), n(b)]);
                if let Value::Number(x) = v {
                    proptest::prop_assert!(x.is_finite());
                }
            }
            let v = m.call("VDB", &[n(c.abs()), n(b.abs()), n(a.abs()), n(0.0), n(a.abs() / 2.0)]);
            if let Value::Number(x) = v {
                proptest::prop_assert!(x.is_finite());
            }
        }
    }
}
