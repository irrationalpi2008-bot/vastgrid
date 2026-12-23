//! Statistical worksheet functions: COUNT COUNTA COUNTBLANK COUNTIF COUNTIFS AVERAGE AVERAGEA
//! AVERAGEIF AVERAGEIFS MIN MAX MINA MAXA MINIFS MAXIFS MEDIAN MODE MODE.SNGL STDEV STDEV.S
//! STDEV.P STDEVP VAR VAR.S VAR.P VARP LARGE SMALL RANK RANK.EQ RANK.AVG PERCENTILE
//! PERCENTILE.INC PERCENTILE.EXC QUARTILE QUARTILE.INC QUARTILE.EXC CORREL PEARSON SLOPE
//! INTERCEPT RSQ GEOMEAN HARMEAN AVEDEV DEVSQ.
//!
//! The slice-level statistics (`mean`, `var`, `median`, `mode_sngl`, `kth`, `percentile_inc`,
//! ...) and the collectors (`nums`, `count_nums`, `count_nonempty`) are `pub(crate)` so that
//! SUBTOTAL and AGGREGATE in `math.rs` share exactly the same semantics.
//!
//! The *IF(S) functions share one matcher (`CritSet`): when some criterion cannot match an empty
//! cell and its range is a reference, only the non-empty cells of that range are visited (via
//! `EvalCtx::scan`), so `COUNTIFS(A:A,">5",B:B,"x")` costs O(non-empty cells); otherwise the
//! used-range box is walked and the empty remainder of the logical range is counted in bulk.
use crate::try_v;
use crate::util::{
    fold_numbers, intersect, lift_arrays, num, num_r, scalar, spec, to_num, visit, Area, Criteria,
    Item, R,
};
use std::sync::Arc;
use vg_core::{Arg, ArrayVal, CallCtx, ErrorKind, FnSpec, Registry, SheetRange, Value};

/// Registers the statistical functions.
pub fn register(r: &mut Registry) {
    let x = |s: FnSpec, f: &'static str| FnSpec {
        file_name: Some(f),
        ..s
    };
    r.register(spec("COUNT", 1, 255, f_count));
    r.register(spec("COUNTA", 1, 255, f_counta));
    r.register(spec("COUNTBLANK", 1, 1, f_countblank));
    r.register(spec("COUNTIF", 2, 2, f_countif));
    r.register(spec("COUNTIFS", 2, 254, f_countifs));
    r.register(spec("AVERAGE", 1, 255, f_average));
    r.register(spec("AVERAGEA", 1, 255, f_averagea));
    r.register(spec("AVERAGEIF", 2, 3, f_averageif));
    r.register(spec("AVERAGEIFS", 3, 255, f_averageifs));
    r.register(spec("MIN", 1, 255, f_min));
    r.register(spec("MAX", 1, 255, f_max));
    r.register(spec("MINA", 1, 255, f_mina));
    r.register(spec("MAXA", 1, 255, f_maxa));
    r.register(x(spec("MINIFS", 3, 255, f_minifs), "_xlfn.MINIFS"));
    r.register(x(spec("MAXIFS", 3, 255, f_maxifs), "_xlfn.MAXIFS"));
    r.register(spec("MEDIAN", 1, 255, f_median));
    r.register(spec("MODE", 1, 255, f_mode));
    r.register(x(spec("MODE.SNGL", 1, 255, f_mode), "_xlfn.MODE.SNGL"));
    r.register(spec("STDEV", 1, 255, f_stdev_s));
    r.register(x(spec("STDEV.S", 1, 255, f_stdev_s), "_xlfn.STDEV.S"));
    r.register(x(spec("STDEV.P", 1, 255, f_stdev_p), "_xlfn.STDEV.P"));
    r.register(spec("STDEVP", 1, 255, f_stdev_p));
    r.register(spec("VAR", 1, 255, f_var_s));
    r.register(x(spec("VAR.S", 1, 255, f_var_s), "_xlfn.VAR.S"));
    r.register(x(spec("VAR.P", 1, 255, f_var_p), "_xlfn.VAR.P"));
    r.register(spec("VARP", 1, 255, f_var_p));
    r.register(spec("STDEVA", 1, 255, f_stdeva));
    r.register(spec("STDEVPA", 1, 255, f_stdevpa));
    r.register(spec("VARA", 1, 255, f_vara));
    r.register(spec("VARPA", 1, 255, f_varpa));
    r.register(spec("LARGE", 2, 2, f_large));
    r.register(spec("SMALL", 2, 2, f_small));
    r.register(spec("RANK", 2, 3, f_rank_eq));
    r.register(x(spec("RANK.EQ", 2, 3, f_rank_eq), "_xlfn.RANK.EQ"));
    r.register(x(spec("RANK.AVG", 2, 3, f_rank_avg), "_xlfn.RANK.AVG"));
    r.register(spec("PERCENTILE", 2, 2, f_percentile_inc));
    r.register(x(
        spec("PERCENTILE.INC", 2, 2, f_percentile_inc),
        "_xlfn.PERCENTILE.INC",
    ));
    r.register(x(
        spec("PERCENTILE.EXC", 2, 2, f_percentile_exc),
        "_xlfn.PERCENTILE.EXC",
    ));
    r.register(spec("QUARTILE", 2, 2, f_quartile_inc));
    r.register(x(
        spec("QUARTILE.INC", 2, 2, f_quartile_inc),
        "_xlfn.QUARTILE.INC",
    ));
    r.register(x(
        spec("QUARTILE.EXC", 2, 2, f_quartile_exc),
        "_xlfn.QUARTILE.EXC",
    ));
    r.register(spec("CORREL", 2, 2, f_correl));
    r.register(spec("PEARSON", 2, 2, f_correl));
    r.register(spec("SLOPE", 2, 2, f_slope));
    r.register(spec("INTERCEPT", 2, 2, f_intercept));
    r.register(spec("RSQ", 2, 2, f_rsq));
    r.register(spec("GEOMEAN", 1, 255, f_geomean));
    r.register(spec("HARMEAN", 1, 255, f_harmean));
    r.register(spec("AVEDEV", 1, 255, f_avedev));
    r.register(spec("DEVSQ", 1, 255, f_devsq));
}

// ---------------------------------------------------------------------------------------------
// Collectors shared with SUBTOTAL / AGGREGATE.

/// Numbers of `args` with SUM semantics (direct scalars coerced, text/bools inside references
/// and arrays ignored). With `skip_err`, error values are ignored instead of propagated
/// (AGGREGATE options 2, 3, 6, 7).
pub(crate) fn nums(c: &CallCtx<'_>, args: &[Arg], skip_err: bool) -> R<Vec<f64>> {
    if !skip_err {
        let mut v = Vec::new();
        fold_numbers(c, args, &mut |n| v.push(n))?;
        return Ok(v);
    }
    let mut v = Vec::new();
    let mut out = Ok(());
    visit(c, args, &mut |it| {
        match it {
            Item::Direct(Value::Error(_)) | Item::InRange(Value::Error(_)) => {}
            Item::Direct(x) => match to_num(x) {
                Ok(n) => v.push(n),
                Err(e) => {
                    out = Err(e);
                    return false;
                }
            },
            Item::InRange(Value::Number(n)) => v.push(*n),
            Item::InRange(_) => {}
        }
        true
    });
    out.map(|_| v)
}

/// COUNT: numbers inside references/arrays, plus directly typed scalars that coerce to a number
/// (numbers, numeric text, booleans, omitted arguments). Never fails.
pub(crate) fn count_nums(c: &CallCtx<'_>, args: &[Arg]) -> f64 {
    let mut n = 0u64;
    visit(c, args, &mut |it| {
        match it {
            Item::Direct(v) => {
                if !matches!(v, Value::Error(_)) && to_num(v).is_ok() {
                    n += 1;
                }
            }
            Item::InRange(Value::Number(_)) => n += 1,
            Item::InRange(_) => {}
        }
        true
    });
    n as f64
}

/// COUNTA: every non-empty cell (including "" text and errors) and every direct argument.
/// With `skip_err` errors are not counted (AGGREGATE).
pub(crate) fn count_nonempty(c: &CallCtx<'_>, args: &[Arg], skip_err: bool) -> f64 {
    let mut n = 0u64;
    visit(c, args, &mut |it| {
        match it {
            Item::Direct(Value::Error(_)) | Item::InRange(Value::Error(_)) if skip_err => {}
            Item::Direct(_) => n += 1,
            Item::InRange(Value::Empty) => {}
            Item::InRange(_) => n += 1,
        }
        true
    });
    n as f64
}

/// AVERAGEA/MINA/MAXA collector: in ranges numbers count, TRUE=1, FALSE=0, text (incl. "")=0;
/// direct scalars coerce like arithmetic. Errors propagate.
fn nums_a(c: &CallCtx<'_>, args: &[Arg]) -> R<Vec<f64>> {
    let mut v = Vec::new();
    let mut out = Ok(());
    visit(c, args, &mut |it| {
        let r = match it {
            Item::Direct(x) => to_num(x).map(Some),
            Item::InRange(Value::Number(n)) => Ok(Some(*n)),
            Item::InRange(Value::Bool(b)) => Ok(Some(if *b { 1.0 } else { 0.0 })),
            Item::InRange(Value::Text(_)) => Ok(Some(0.0)),
            Item::InRange(Value::Error(e)) => Err(*e),
            Item::InRange(_) => Ok(None),
        };
        match r {
            Ok(Some(n)) => v.push(n),
            Ok(None) => {}
            Err(e) => {
                out = Err(e);
                return false;
            }
        }
        true
    });
    out.map(|_| v)
}

// ---------------------------------------------------------------------------------------------
// Slice statistics shared with SUBTOTAL / AGGREGATE.

/// Plain sequential sum (no compensation), as Excel's SUM.
pub(crate) fn sum(xs: &[f64]) -> f64 {
    xs.iter().fold(0.0, |a, x| a + x)
}

/// Arithmetic mean; empty => #DIV/0!.
pub(crate) fn mean(xs: &[f64]) -> R<f64> {
    if xs.is_empty() {
        return Err(ErrorKind::Div0);
    }
    num_r(sum(xs) / xs.len() as f64)
}

/// Sum of squared deviations from the mean (two-pass).
fn devsq(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let m = sum(xs) / xs.len() as f64;
    xs.iter().fold(0.0, |a, x| a + (x - m) * (x - m))
}

/// Variance: `sample` divides by n-1 (needs n >= 2), else by n (needs n >= 1); else #DIV/0!.
pub(crate) fn var(xs: &[f64], sample: bool) -> R<f64> {
    let n = xs.len();
    let d = if sample { n.saturating_sub(1) } else { n };
    if d == 0 {
        return Err(ErrorKind::Div0);
    }
    num_r(devsq(xs) / d as f64)
}

/// Standard deviation (square root of [`var`]).
pub(crate) fn stdev(xs: &[f64], sample: bool) -> R<f64> {
    num_r(libm::sqrt(var(xs, sample)?))
}

/// Minimum; no numbers => 0.
pub(crate) fn min(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().copied().fold(f64::INFINITY, f64::min)
    }
}

/// Maximum; no numbers => 0.
pub(crate) fn max(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
    }
}

fn sorted(xs: &[f64]) -> Vec<f64> {
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    v
}

/// Median; no numbers => #NUM!.
pub(crate) fn median(xs: &[f64]) -> R<f64> {
    if xs.is_empty() {
        return Err(ErrorKind::Num);
    }
    let v = sorted(xs);
    let n = v.len();
    if n % 2 == 1 {
        Ok(v[n / 2])
    } else {
        num_r((v[n / 2 - 1] + v[n / 2]) / 2.0)
    }
}

/// MODE.SNGL: the most frequent value, ties resolved by first occurrence; no value occurring
/// more than once (or no numbers) => #N/A.
pub(crate) fn mode_sngl(xs: &[f64]) -> R<f64> {
    let mut counts: std::collections::HashMap<u64, (usize, usize)> = Default::default();
    for (i, x) in xs.iter().enumerate() {
        let key = if *x == 0.0 { 0 } else { x.to_bits() };
        counts.entry(key).or_insert((0, i)).0 += 1;
    }
    let best = counts
        .values()
        .filter(|(n, _)| *n > 1)
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    match best {
        Some(&(_, i)) => Ok(xs[i]),
        None => Err(ErrorKind::NA),
    }
}

/// k-th largest (`largest`) or smallest value; k is rounded up to an integer (unverified);
/// k < 1 or k > n => #NUM!.
pub(crate) fn kth(xs: &[f64], k: f64, largest: bool) -> R<f64> {
    let k = libm::ceil(k);
    if xs.is_empty() || k < 1.0 || k > xs.len() as f64 {
        return Err(ErrorKind::Num);
    }
    let v = sorted(xs);
    let k = k as usize;
    Ok(if largest { v[v.len() - k] } else { v[k - 1] })
}

/// PERCENTILE.INC: k in [0,1], linear interpolation at (n-1)k.
pub(crate) fn percentile_inc(xs: &[f64], k: f64) -> R<f64> {
    if xs.is_empty() || !(0.0..=1.0).contains(&k) {
        return Err(ErrorKind::Num);
    }
    let v = sorted(xs);
    let h = (v.len() - 1) as f64 * k;
    interp(&v, h)
}

/// PERCENTILE.EXC: rank k(n+1) must lie in [1, n] (else #NUM!); interpolates.
pub(crate) fn percentile_exc(xs: &[f64], k: f64) -> R<f64> {
    let n = xs.len() as f64;
    if xs.is_empty() || k <= 0.0 || k >= 1.0 {
        return Err(ErrorKind::Num);
    }
    let rank = k * (n + 1.0);
    if rank < 1.0 || rank > n {
        return Err(ErrorKind::Num);
    }
    let v = sorted(xs);
    interp(&v, rank - 1.0)
}

fn interp(v: &[f64], h: f64) -> R<f64> {
    let lo = libm::floor(h);
    let i = lo as usize;
    let frac = h - lo;
    if i + 1 >= v.len() || frac == 0.0 {
        return Ok(v[i.min(v.len() - 1)]);
    }
    num_r(v[i] + frac * (v[i + 1] - v[i]))
}

/// QUARTILE.INC: quart truncated, 0..=4 else #NUM!.
pub(crate) fn quartile_inc(xs: &[f64], q: f64) -> R<f64> {
    let q = q.trunc();
    if !(0.0..=4.0).contains(&q) {
        return Err(ErrorKind::Num);
    }
    percentile_inc(xs, q / 4.0)
}

/// QUARTILE.EXC: quart truncated, 1..=3 else #NUM!.
pub(crate) fn quartile_exc(xs: &[f64], q: f64) -> R<f64> {
    let q = q.trunc();
    if q <= 0.0 || q >= 4.0 {
        return Err(ErrorKind::Num);
    }
    percentile_exc(xs, q / 4.0)
}

// ---------------------------------------------------------------------------------------------
// Simple aggregates.

fn r2v(r: R<f64>) -> Value {
    match r {
        Ok(x) => num(x),
        Err(e) => Value::Error(e),
    }
}

fn f_count(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    Value::Number(count_nums(c, a))
}

fn f_counta(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    Value::Number(count_nonempty(c, a, false))
}

/// COUNTBLANK: empty cells plus cells holding "" text. For references this is the logical size
/// minus the non-empty, non-"" cells found by scanning the used part (fast for A:A).
fn f_countblank(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let is_blank = |v: &Value| match v {
        Value::Empty => true,
        Value::Text(s) => s.is_empty(),
        _ => false,
    };
    match &a[0] {
        Arg::Ref(sr) => {
            let total = sr.range.rows().saturating_mul(sr.range.cols() as u64);
            let mut filled = 0u64;
            if let Some(u) = intersect(sr.range, c.ctx.used_range(sr.sheet)) {
                c.ctx.scan(
                    &SheetRange {
                        sheet: sr.sheet,
                        range: u,
                    },
                    &mut |_, v| {
                        if !is_blank(v) {
                            filled += 1;
                        }
                        true
                    },
                );
            }
            Value::Number(total.saturating_sub(filled) as f64)
        }
        Arg::Val(Value::Array(arr)) => {
            Value::Number(arr.data.iter().filter(|v| is_blank(v)).count() as f64)
        }
        Arg::Val(v) => Value::Number(if is_blank(v) { 1.0 } else { 0.0 }),
        Arg::Missing => Value::Number(1.0),
    }
}

fn f_average(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums(c, a, false));
    r2v(mean(&v))
}

fn f_averagea(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums_a(c, a));
    r2v(mean(&v))
}

fn f_min(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(min(&try_v!(nums(c, a, false))))
}

fn f_max(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(max(&try_v!(nums(c, a, false))))
}

fn f_mina(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(min(&try_v!(nums_a(c, a))))
}

fn f_maxa(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(max(&try_v!(nums_a(c, a))))
}

fn f_median(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(median(&try_v!(nums(c, a, false))))
}

fn f_mode(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(mode_sngl(&try_v!(nums(c, a, false))))
}

fn f_stdev_s(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(stdev(&try_v!(nums(c, a, false)), true))
}

fn f_stdev_p(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(stdev(&try_v!(nums(c, a, false)), false))
}

/// STDEVA / STDEVPA / VARA / VARPA: like STDEV/STDEVP/VAR/VARP but text in ranges counts as 0
/// and TRUE/FALSE as 1/0 (as AVERAGEA).
fn f_stdeva(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(stdev(&try_v!(nums_a(c, a)), true))
}

fn f_stdevpa(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(stdev(&try_v!(nums_a(c, a)), false))
}

fn f_vara(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(var(&try_v!(nums_a(c, a)), true))
}

fn f_varpa(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(var(&try_v!(nums_a(c, a)), false))
}

fn f_var_s(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(var(&try_v!(nums(c, a, false)), true))
}

fn f_var_p(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(var(&try_v!(nums(c, a, false)), false))
}

/// Applies `f(data, k)` where `k` (argument 1) may be an inline array: the result is then an
/// array of the same shape.
fn with_k(c: &CallCtx<'_>, a: &[Arg], f: fn(&[f64], f64) -> R<f64>) -> Value {
    let data = try_v!(nums(c, &a[..1], false));
    let one = |v: &Value| match to_num(v).and_then(|k| f(&data, k)) {
        Ok(x) => num(x),
        Err(e) => Value::Error(e),
    };
    match &a[1] {
        Arg::Val(Value::Array(arr)) => Value::Array(Arc::new(ArrayVal {
            rows: arr.rows,
            cols: arr.cols,
            data: arr.data.iter().map(one).collect(),
        })),
        k => one(&scalar(c, k)),
    }
}

fn f_large(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, |d, k| kth(d, k, true))
}

fn f_small(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, |d, k| kth(d, k, false))
}

fn f_percentile_inc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, percentile_inc)
}

fn f_percentile_exc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, percentile_exc)
}

fn f_quartile_inc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, quartile_inc)
}

fn f_quartile_exc(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    with_k(c, a, quartile_exc)
}

/// Rank of `x` among `xs`: (number of better values, number of equal values).
fn rank_counts(c: &CallCtx<'_>, a: &[Arg]) -> R<(f64, f64)> {
    let x = to_num(&scalar(c, &a[0]))?;
    let xs = nums(c, &a[1..2], false)?;
    let order = match a.get(2) {
        None | Some(Arg::Missing) => 0.0,
        Some(o) => to_num(&scalar(c, o))?,
    };
    let (mut better, mut equal) = (0u64, 0u64);
    for &v in &xs {
        if v == x {
            equal += 1;
        } else if (order == 0.0 && v > x) || (order != 0.0 && v < x) {
            better += 1;
        }
    }
    if equal == 0 {
        return Err(ErrorKind::NA);
    }
    Ok((better as f64, equal as f64))
}

/// RANK / RANK.EQ / RANK.AVG lift their number and order arguments over arrays.
const RANK_LIFT: u64 = 0b101;

fn f_rank_eq(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, RANK_LIFT, &|c, a| {
        let (b, _) = try_v!(rank_counts(c, a));
        num(b + 1.0)
    })
}

fn f_rank_avg(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, RANK_LIFT, &|c, a| {
        let (b, e) = try_v!(rank_counts(c, a));
        num(b + (e + 1.0) / 2.0)
    })
}

// ---------------------------------------------------------------------------------------------
// Paired statistics.

/// (x, y) pairs where both entries are numbers. Different element counts => #N/A; errors in
/// either array propagate.
fn pairs(c: &CallCtx<'_>, ya: &Arg, xa: &Arg) -> R<Vec<(f64, f64)>> {
    let y = Area::of(c, ya);
    let x = Area::of(c, xa);
    if y.len() != x.len() {
        return Err(ErrorKind::NA);
    }
    let mut out = Vec::new();
    let mut push = |yv: Value, xv: Value| -> R<()> {
        if let Value::Error(e) = yv {
            return Err(e);
        }
        if let Value::Error(e) = xv {
            return Err(e);
        }
        if let (Value::Number(yn), Value::Number(xn)) = (yv, xv) {
            out.push((xn, yn));
        }
        Ok(())
    };
    if y.rows() == x.rows() && y.cols() == x.cols() {
        let rows = y.eff_rows().max(x.eff_rows()).min(y.rows());
        let cols = y.eff_cols().max(x.eff_cols()).min(y.cols());
        for r in 0..rows {
            for col in 0..cols {
                push(y.get(r, col), x.get(r, col))?;
            }
        }
    } else {
        for i in 0..y.len() {
            push(y.get_linear(i), x.get_linear(i))?;
        }
    }
    Ok(out)
}

/// (n, sxx, syy, sxy, mean x, mean y)
fn moments(p: &[(f64, f64)]) -> (f64, f64, f64, f64, f64, f64) {
    let n = p.len() as f64;
    let mx = p.iter().fold(0.0, |a, q| a + q.0) / n;
    let my = p.iter().fold(0.0, |a, q| a + q.1) / n;
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for &(x, y) in p {
        sxx += (x - mx) * (x - mx);
        syy += (y - my) * (y - my);
        sxy += (x - mx) * (y - my);
    }
    (n, sxx, syy, sxy, mx, my)
}

fn correl(c: &CallCtx<'_>, a: &[Arg]) -> R<f64> {
    let p = pairs(c, &a[0], &a[1])?;
    if p.is_empty() {
        return Err(ErrorKind::Div0);
    }
    let (_, sxx, syy, sxy, _, _) = moments(&p);
    if sxx == 0.0 || syy == 0.0 {
        return Err(ErrorKind::Div0);
    }
    num_r(sxy / libm::sqrt(sxx * syy))
}

fn f_correl(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(correl(c, a))
}

fn f_rsq(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(correl(c, a).map(|r| r * r))
}

/// (slope, intercept) of the least-squares line of known_y (arg 0) on known_x (arg 1).
fn line(c: &CallCtx<'_>, a: &[Arg]) -> R<(f64, f64)> {
    let p = pairs(c, &a[0], &a[1])?;
    if p.is_empty() {
        return Err(ErrorKind::Div0);
    }
    let (_, sxx, _, sxy, mx, my) = moments(&p);
    if sxx == 0.0 {
        return Err(ErrorKind::Div0);
    }
    let b = sxy / sxx;
    Ok((b, my - b * mx))
}

fn f_slope(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(line(c, a).map(|l| l.0))
}

fn f_intercept(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    r2v(line(c, a).map(|l| l.1))
}

fn f_geomean(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums(c, a, false));
    if v.is_empty() || v.iter().any(|x| *x <= 0.0) {
        return Value::Error(ErrorKind::Num);
    }
    let s = v.iter().fold(0.0, |acc, x| acc + libm::log(*x));
    num(libm::exp(s / v.len() as f64))
}

fn f_harmean(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums(c, a, false));
    if v.is_empty() || v.iter().any(|x| *x <= 0.0) {
        return Value::Error(ErrorKind::Num);
    }
    let s = v.iter().fold(0.0, |acc, x| acc + 1.0 / x);
    num(v.len() as f64 / s)
}

fn f_avedev(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums(c, a, false));
    if v.is_empty() {
        return Value::Error(ErrorKind::Num);
    }
    let m = sum(&v) / v.len() as f64;
    num(v.iter().fold(0.0, |acc, x| acc + (x - m).abs()) / v.len() as f64)
}

fn f_devsq(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(nums(c, a, false));
    if v.is_empty() {
        return Value::Error(ErrorKind::Num);
    }
    num(devsq(&v))
}

// ---------------------------------------------------------------------------------------------
// *IF(S) machinery.

/// A set of (range, criterion) pairs that all have the same shape.
pub(crate) struct CritSet<'a> {
    pairs: Vec<(Area<'a>, Criteria)>,
    rows: u64,
    cols: u64,
}

impl<'a> CritSet<'a> {
    /// Builds the set from `(range, criteria)` argument pairs; ranges of different shapes (or an
    /// odd argument count) => #VALUE!.
    pub(crate) fn new(c: &'a CallCtx<'a>, args: &[Arg]) -> R<CritSet<'a>> {
        if args.is_empty() || args.len() % 2 != 0 {
            return Err(ErrorKind::Value);
        }
        let mut pairs = Vec::with_capacity(args.len() / 2);
        for p in args.chunks(2) {
            let crit = Criteria::parse(&scalar(c, &p[1]));
            pairs.push((Area::of(c, &p[0]), crit));
        }
        let (rows, cols) = (pairs[0].0.rows(), pairs[0].0.cols());
        if pairs
            .iter()
            .any(|(a, _)| a.rows() != rows || a.cols() != cols)
        {
            return Err(ErrorKind::Value);
        }
        Ok(CritSet { pairs, rows, cols })
    }

    fn all_match(&self, r: u64, col: u64, skip: usize) -> bool {
        self.pairs
            .iter()
            .enumerate()
            .all(|(i, (a, k))| i == skip || k.matches(&a.get(r, col)))
    }

    /// Calls `f(row, col)` (relative positions) for every matching position that may hold data
    /// in the criteria ranges or in `extra` (the value range), in row-major order. Returns the
    /// number of further matching positions, all of which are empty everywhere.
    pub(crate) fn for_each(
        &self,
        extra: Option<&Area<'_>>,
        f: &mut dyn FnMut(u64, u64) -> R<()>,
    ) -> R<u64> {
        let driver = self
            .pairs
            .iter()
            .position(|(a, k)| matches!(a, Area::Ref { .. }) && !k.matches(&Value::Empty));
        if let Some(d) = driver {
            let mut cand = Vec::new();
            if let Area::Ref {
                c,
                sr,
                used: Some(u),
            } = &self.pairs[d].0
            {
                let k = &self.pairs[d].1;
                let (r0, c0) = (sr.range.r0, sr.range.c0);
                c.ctx.scan(
                    &SheetRange {
                        sheet: sr.sheet,
                        range: *u,
                    },
                    &mut |p, v| {
                        if k.matches(v) {
                            cand.push((p.row - r0, (p.col - c0) as u64));
                        }
                        true
                    },
                );
            }
            for (r, col) in cand {
                if self.all_match(r, col, d) {
                    f(r, col)?;
                }
            }
            return Ok(0);
        }
        let mut br = 0;
        let mut bc = 0;
        for (a, _) in &self.pairs {
            br = br.max(a.eff_rows());
            bc = bc.max(a.eff_cols());
        }
        if let Some(e) = extra {
            br = br.max(e.eff_rows());
            bc = bc.max(e.eff_cols());
        }
        let br = br.min(self.rows);
        let bc = bc.min(self.cols);
        for r in 0..br {
            for col in 0..bc {
                if self.all_match(r, col, usize::MAX) {
                    f(r, col)?;
                }
            }
        }
        let rest = self.rows.saturating_mul(self.cols).saturating_sub(br * bc);
        let empty_ok = self.pairs.iter().all(|(_, k)| k.matches(&Value::Empty));
        Ok(if empty_ok { rest } else { 0 })
    }

    /// Logical shape (rows, cols) of the criteria ranges.
    pub(crate) fn shape(&self) -> (u64, u64) {
        (self.rows, self.cols)
    }
}

/// The value range of SUMIF/AVERAGEIF: resized to the criteria range's shape, anchored at its
/// own top-left cell. Arrays are used as they are.
pub(crate) fn resized<'a>(c: &'a CallCtx<'a>, a: &Arg, rows: u64, cols: u64) -> Area<'a> {
    match a {
        Arg::Ref(sr) => {
            let mut r = *sr;
            r.range.r1 = r.range.r0.saturating_add(rows.saturating_sub(1));
            r.range.c1 = r
                .range
                .c0
                .saturating_add(u32::try_from(cols.saturating_sub(1)).unwrap_or(u32::MAX));
            Area::of(c, &Arg::Ref(r))
        }
        other => Area::of(c, other),
    }
}

/// Folds the numbers of `vals` at matching positions. Errors at matching positions propagate.
pub(crate) fn fold_matching(set: &CritSet<'_>, vals: &Area<'_>, f: &mut dyn FnMut(f64)) -> R<()> {
    set.for_each(Some(vals), &mut |r, col| match vals.get(r, col) {
        Value::Number(n) => {
            f(n);
            Ok(())
        }
        Value::Error(e) => Err(e),
        _ => Ok(()),
    })
    .map(|_| ())
}

/// Criteria argument of COUNTIF / SUMIF / AVERAGEIF (lifted over arrays).
pub(crate) const IF_CRIT: u64 = 0b10;
/// Criteria arguments of COUNTIFS: (range1, crit1, range2, crit2, ...) => odd positions.
pub(crate) const COUNTIFS_CRIT: u64 = 0xAAAA_AAAA_AAAA_AAAA;
/// Criteria arguments of SUMIFS / AVERAGEIFS / MINIFS / MAXIFS: (values, range1, crit1, ...)
/// => even positions from 2.
pub(crate) const IFS_CRIT: u64 = 0x5555_5555_5555_5554;

fn f_countif(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, IF_CRIT, &countifs)
}

fn f_countifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, COUNTIFS_CRIT, &countifs)
}

fn countifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let set = try_v!(CritSet::new(c, a));
    let mut n = 0u64;
    let rest = try_v!(set.for_each(None, &mut |_, _| {
        n += 1;
        Ok(())
    }));
    Value::Number((n + rest) as f64)
}

/// AVERAGEIF(range, criteria, [average_range]).
fn f_averageif(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift_arrays(c, a, IF_CRIT, &|c, a| {
        let set = try_v!(CritSet::new(c, &a[..2]));
        let (rows, cols) = set.shape();
        let vals = match a.get(2) {
            Some(Arg::Missing) | None => Area::of(c, &a[0]),
            Some(v) => resized(c, v, rows, cols),
        };
        let mut v = Vec::new();
        try_v!(fold_matching(&set, &vals, &mut |x| v.push(x)));
        r2v(mean(&v))
    })
}

/// Splits `(value_range, range1, crit1, ...)` and checks the value range's shape.
fn ifs_setup<'a>(c: &'a CallCtx<'a>, a: &[Arg]) -> R<(CritSet<'a>, Area<'a>)> {
    let set = CritSet::new(c, &a[1..])?;
    let vals = Area::of(c, &a[0]);
    let (rows, cols) = set.shape();
    if vals.rows() != rows || vals.cols() != cols {
        return Err(ErrorKind::Value);
    }
    Ok((set, vals))
}

/// Shared body of AVERAGEIFS / MINIFS / MAXIFS: `agg` of the matching numbers.
fn ifs_agg(c: &CallCtx<'_>, a: &[Arg], agg: fn(&[f64]) -> Value) -> Value {
    lift_arrays(c, a, IFS_CRIT, &|c, a| {
        let (set, vals) = try_v!(ifs_setup(c, a));
        let mut v = Vec::new();
        try_v!(fold_matching(&set, &vals, &mut |x| v.push(x)));
        agg(&v)
    })
}

fn f_averageifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    ifs_agg(c, a, |v| r2v(mean(v)))
}

fn f_minifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    ifs_agg(c, a, |v| num(min(v)))
}

fn f_maxifs(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    ifs_agg(c, a, |v| num(max(v)))
}

/// SUMIF(range, criteria, [sum_range]) for math.rs.
pub(crate) fn sumif(c: &CallCtx<'_>, a: &[Arg]) -> R<f64> {
    let set = CritSet::new(c, &a[..2])?;
    let (rows, cols) = set.shape();
    let vals = match a.get(2) {
        Some(Arg::Missing) | None => Area::of(c, &a[0]),
        Some(v) => resized(c, v, rows, cols),
    };
    let mut s = 0.0;
    fold_matching(&set, &vals, &mut |x| s += x)?;
    Ok(s)
}

/// SUMIFS(sum_range, range1, crit1, ...) for math.rs.
pub(crate) fn sumifs(c: &CallCtx<'_>, a: &[Arg]) -> R<f64> {
    let (set, vals) = ifs_setup(c, a)?;
    let mut s = 0.0;
    fold_matching(&set, &vals, &mut |x| s += x)?;
    Ok(s)
}

/// Test-only checker for the golden corpus files owned by this family (`math.toml`,
/// `stat.toml`): a tiny TOML-subset reader plus a mini formula evaluator (function calls,
/// references, literals, array constants, arithmetic, `&` and comparisons) that runs every case
/// against the Mock, so the expected values in the corpus are machine-checked against this
/// implementation before vg-formula's real golden runner exists.
#[cfg(test)]
pub(crate) mod golden {
    use crate::testutil::Mock;
    use crate::util::{array_elem, num, scalar, to_num, to_text};
    use std::sync::Arc;
    use vg_core::{
        parse_a1, Arg, ArrayVal, CallCtx, CellRange, ErrorKind, SheetId, SheetRange, Value,
    };

    /// One `[[case]]` table.
    #[derive(Debug, Default)]
    pub struct Case {
        pub formula: String,
        pub inputs: Vec<(String, Value)>,
        pub expected: Option<Value>,
        pub tol: Option<f64>,
        pub status: String,
        pub cell: Option<String>,
    }

    fn parse_str(s: &[char], i: &mut usize) -> String {
        // s[*i] == '"'
        *i += 1;
        let mut out = String::new();
        while *i < s.len() && s[*i] != '"' {
            if s[*i] == '\\' && *i + 1 < s.len() {
                *i += 1;
                out.push(match s[*i] {
                    'n' => '\n',
                    't' => '\t',
                    c => c,
                });
            } else {
                out.push(s[*i]);
            }
            *i += 1;
        }
        *i += 1;
        out
    }

    fn parse_val(s: &[char], i: &mut usize) -> Value {
        while s[*i] == ' ' {
            *i += 1;
        }
        if s[*i] == '"' {
            let t = parse_str(s, i);
            return match ErrorKind::parse(&t) {
                Some(e) if t.starts_with('#') => Value::Error(e),
                _ => Value::Text(Arc::from(t.as_str())),
            };
        }
        let st = *i;
        while *i < s.len() && !matches!(s[*i], ',' | '}' | ' ') {
            *i += 1;
        }
        let w: String = s[st..*i].iter().collect();
        match w.as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::Number(w.parse().unwrap_or_else(|_| panic!("bad value {w}"))),
        }
    }

    /// Parses the TOML subset used by testdata/formula/*.toml.
    pub fn parse_file(text: &str) -> Vec<Case> {
        let mut cases = Vec::new();
        let mut cur: Option<Case> = None;
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            if l == "[[case]]" {
                cases.extend(cur.take());
                cur = Some(Case::default());
                continue;
            }
            let (k, v) = l.split_once('=').unwrap_or_else(|| panic!("bad line {l}"));
            let k = k.trim();
            let v = v.trim();
            let c = cur.as_mut().expect("key outside [[case]]");
            let chars: Vec<char> = v.chars().collect();
            let mut i = 0;
            match k {
                "formula" => c.formula = parse_str(&chars, &mut i),
                "status" => c.status = parse_str(&chars, &mut i),
                "note" => {}
                "cell" => c.cell = Some(parse_str(&chars, &mut i)),
                "tol" => c.tol = Some(v.parse().expect("tol")),
                "expected" => c.expected = Some(parse_val(&chars, &mut i)),
                "inputs" => {
                    assert_eq!(chars[0], '{');
                    i = 1;
                    loop {
                        while i < chars.len() && matches!(chars[i], ' ' | ',') {
                            i += 1;
                        }
                        if i >= chars.len() || chars[i] == '}' {
                            break;
                        }
                        let key = if chars[i] == '"' {
                            parse_str(&chars, &mut i)
                        } else {
                            let st = i;
                            while chars[i] != ' ' && chars[i] != '=' {
                                i += 1;
                            }
                            chars[st..i].iter().collect()
                        };
                        while chars[i] == ' ' || chars[i] == '=' {
                            i += 1;
                        }
                        let val = parse_val(&chars, &mut i);
                        c.inputs.push((key, val));
                    }
                }
                other => panic!("unknown key {other}"),
            }
        }
        cases.extend(cur);
        cases
    }

    struct P<'a> {
        s: Vec<char>,
        i: usize,
        c: &'a CallCtx<'a>,
    }

    fn arr_of(c: &CallCtx<'_>, a: &Arg) -> Option<ArrayVal> {
        match a {
            Arg::Val(Value::Array(x)) => Some((**x).clone()),
            Arg::Ref(sr) if sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1 => {
                let mut data = Vec::new();
                for r in sr.range.r0..=sr.range.r1 {
                    for col in sr.range.c0..=sr.range.c1 {
                        data.push(c.ctx.value(sr.sheet, vg_core::CellRef { row: r, col }));
                    }
                }
                Some(ArrayVal {
                    rows: sr.range.rows() as u32,
                    cols: sr.range.cols(),
                    data,
                })
            }
            _ => None,
        }
    }

    fn cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
        let norm = |x: &Value, o: &Value| match (x, o) {
            (Value::Empty, Value::Text(_)) => Value::Text(Arc::from("")),
            (Value::Empty, Value::Bool(_)) => Value::Bool(false),
            (Value::Empty, _) => Value::Number(0.0),
            _ => x.clone(),
        };
        vg_core::coerce::cmp_values(&norm(a, b), &norm(b, a))
    }

    fn binop(op: &str, a: &Value, b: &Value) -> Value {
        if let Value::Error(e) = a {
            return Value::Error(*e);
        }
        if let Value::Error(e) = b {
            return Value::Error(*e);
        }
        use std::cmp::Ordering::*;
        let o = match op {
            "=" => Some(cmp(a, b) == Equal),
            "<>" => Some(cmp(a, b) != Equal),
            "<" => Some(cmp(a, b) == Less),
            ">" => Some(cmp(a, b) == Greater),
            "<=" => Some(cmp(a, b) != Greater),
            ">=" => Some(cmp(a, b) != Less),
            _ => None,
        };
        if let Some(o) = o {
            return Value::Bool(o);
        }
        if op == "&" {
            return match (to_text(a), to_text(b)) {
                (Ok(x), Ok(y)) => Value::Text(Arc::from(format!("{x}{y}").as_str())),
                (Err(e), _) | (_, Err(e)) => Value::Error(e),
            };
        }
        let (x, y) = match (to_num(a), to_num(b)) {
            (Ok(x), Ok(y)) => (x, y),
            (Err(e), _) | (_, Err(e)) => return Value::Error(e),
        };
        match op {
            "+" => num(x + y),
            "-" => num(x - y),
            "*" => num(x * y),
            "/" if y == 0.0 => Value::Error(ErrorKind::Div0),
            "/" => num(x / y),
            "^" if x == 0.0 && y == 0.0 => Value::Error(ErrorKind::Num),
            "^" if x == 0.0 && y < 0.0 => Value::Error(ErrorKind::Div0),
            "^" => num(libm::pow(x, y)),
            _ => unreachable!(),
        }
    }

    impl<'a> P<'a> {
        fn peek(&self) -> char {
            self.s.get(self.i).copied().unwrap_or('\0')
        }
        fn ws(&mut self) {
            while self.peek() == ' ' {
                self.i += 1;
            }
        }
        fn eat(&mut self, t: &str) -> bool {
            self.ws();
            let n = t.chars().count();
            if self.s[self.i..].iter().take(n).copied().eq(t.chars()) {
                self.i += n;
                true
            } else {
                false
            }
        }
        fn bin(&self, op: &str, a: Arg, b: Arg) -> Arg {
            let (aa, ba) = (arr_of(self.c, &a), arr_of(self.c, &b));
            if aa.is_none() && ba.is_none() {
                return Arg::Val(binop(op, &scalar(self.c, &a), &scalar(self.c, &b)));
            }
            let one = |x: Arg| ArrayVal {
                rows: 1,
                cols: 1,
                data: vec![scalar(self.c, &x)],
            };
            let aa = aa.unwrap_or_else(|| one(a));
            let ba = ba.unwrap_or_else(|| one(b));
            let rows = aa.rows.max(ba.rows);
            let cols = aa.cols.max(ba.cols);
            let mut data = Vec::new();
            for r in 0..rows {
                for col in 0..cols {
                    data.push(binop(
                        op,
                        &array_elem(&aa, r, col),
                        &array_elem(&ba, r, col),
                    ));
                }
            }
            Arg::Val(Value::Array(Arc::new(ArrayVal { rows, cols, data })))
        }
        fn cmp_expr(&mut self) -> Arg {
            let mut a = self.concat();
            loop {
                let op = ["<>", "<=", ">=", "=", "<", ">"]
                    .into_iter()
                    .find(|o| self.eat(o));
                match op {
                    Some(o) => {
                        let b = self.concat();
                        a = self.bin(o, a, b);
                    }
                    None => return a,
                }
            }
        }
        fn concat(&mut self) -> Arg {
            let mut a = self.add();
            while self.eat("&") {
                let b = self.add();
                a = self.bin("&", a, b);
            }
            a
        }
        fn add(&mut self) -> Arg {
            let mut a = self.mul();
            loop {
                if self.eat("+") {
                    let b = self.mul();
                    a = self.bin("+", a, b);
                } else if self.eat("-") {
                    let b = self.mul();
                    a = self.bin("-", a, b);
                } else {
                    return a;
                }
            }
        }
        fn mul(&mut self) -> Arg {
            let mut a = self.pow();
            loop {
                if self.eat("*") {
                    let b = self.pow();
                    a = self.bin("*", a, b);
                } else if self.eat("/") {
                    let b = self.pow();
                    a = self.bin("/", a, b);
                } else {
                    return a;
                }
            }
        }
        fn pow(&mut self) -> Arg {
            let mut a = self.unary();
            while self.eat("^") {
                let b = self.unary();
                a = self.bin("^", a, b);
            }
            a
        }
        fn unary(&mut self) -> Arg {
            if self.eat("-") {
                let a = self.unary();
                return self.bin("-", Arg::Val(Value::Number(0.0)), a);
            }
            if self.eat("+") {
                return self.unary();
            }
            let a = self.primary();
            if self.eat("%") {
                return self.bin("/", a, Arg::Val(Value::Number(100.0)));
            }
            a
        }
        fn word(&mut self) -> String {
            let st = self.i;
            while self.peek().is_ascii_alphanumeric() || matches!(self.peek(), '.' | '$' | '_') {
                self.i += 1;
            }
            self.s[st..self.i].iter().collect()
        }
        fn literal(&mut self) -> Value {
            self.ws();
            let ch = self.peek();
            if ch == '"' {
                self.i += 1;
                let mut out = String::new();
                loop {
                    let ch = self.peek();
                    self.i += 1;
                    if ch == '"' {
                        if self.peek() == '"' {
                            out.push('"');
                            self.i += 1;
                        } else {
                            break;
                        }
                    } else {
                        out.push(ch);
                    }
                }
                return Value::Text(Arc::from(out.as_str()));
            }
            if ch == '#' {
                for e in [
                    "#N/A", "#DIV/0!", "#VALUE!", "#NUM!", "#REF!", "#NAME?", "#NULL!",
                ] {
                    if self.eat(e) {
                        return Value::Error(ErrorKind::parse(e).expect("err"));
                    }
                }
                panic!("bad error literal");
            }
            if ch == '-' {
                self.i += 1;
                return match self.literal() {
                    Value::Number(x) => Value::Number(-x),
                    v => v,
                };
            }
            if ch.is_ascii_digit() || ch == '.' {
                let st = self.i;
                while self.peek().is_ascii_digit() || self.peek() == '.' {
                    self.i += 1;
                }
                if matches!(self.peek(), 'E' | 'e') {
                    self.i += 1;
                    if matches!(self.peek(), '+' | '-') {
                        self.i += 1;
                    }
                    while self.peek().is_ascii_digit() {
                        self.i += 1;
                    }
                }
                let w: String = self.s[st..self.i].iter().collect();
                return Value::Number(w.parse().expect("number"));
            }
            let w = self.word();
            match w.to_ascii_uppercase().as_str() {
                "TRUE" => Value::Bool(true),
                "FALSE" => Value::Bool(false),
                _ => panic!("bad literal {w}"),
            }
        }
        fn primary(&mut self) -> Arg {
            self.ws();
            let ch = self.peek();
            if ch == '(' {
                self.i += 1;
                let a = self.cmp_expr();
                assert!(self.eat(")"), "missing )");
                return a;
            }
            if ch == '{' {
                self.i += 1;
                let mut rows: Vec<Vec<Value>> = vec![vec![]];
                loop {
                    let v = self.literal();
                    rows.last_mut().expect("row").push(v);
                    if self.eat(",") {
                        continue;
                    }
                    if self.eat(";") {
                        rows.push(vec![]);
                        continue;
                    }
                    assert!(self.eat("}"), "bad array");
                    break;
                }
                let r = rows.len() as u32;
                let cols = rows[0].len() as u32;
                return Arg::Val(Value::Array(Arc::new(ArrayVal {
                    rows: r,
                    cols,
                    data: rows.into_iter().flatten().collect(),
                })));
            }
            if ch == '"' || ch == '#' || ch.is_ascii_digit() || ch == '.' {
                return Arg::Val(self.literal());
            }
            let w = self.word();
            let up = w.to_ascii_uppercase();
            if self.peek() == '(' {
                self.i += 1;
                let mut args = Vec::new();
                self.ws();
                if self.peek() == ')' {
                    self.i += 1;
                } else {
                    loop {
                        self.ws();
                        if matches!(self.peek(), ',' | ')') {
                            args.push(Arg::Missing);
                        } else {
                            args.push(self.cmp_expr());
                        }
                        if self.eat(",") {
                            continue;
                        }
                        assert!(self.eat(")"), "missing ) after args in {up}");
                        break;
                    }
                }
                let reg = crate::default_registry();
                let spec = reg
                    .get(&up)
                    .unwrap_or_else(|| panic!("{up} not registered"));
                assert!(
                    args.len() >= spec.min_args as usize
                        && (spec.max_args == 255 || args.len() <= spec.max_args as usize),
                    "{up}: bad arg count"
                );
                return Arg::Val((spec.imp)(self.c, &args));
            }
            if up == "TRUE" || up == "FALSE" {
                return Arg::Val(Value::Bool(up == "TRUE"));
            }
            // Reference.
            let a = w.replace('$', "");
            let b = if self.peek() == ':' {
                self.i += 1;
                self.word().replace('$', "")
            } else {
                a.clone()
            };
            let range = if a.chars().all(|c| c.is_ascii_alphabetic()) {
                CellRange {
                    r0: 0,
                    c0: vg_core::parse_col_name(&a).expect("col"),
                    r1: 1_048_575,
                    c1: vg_core::parse_col_name(&b).expect("col"),
                }
            } else {
                CellRange::new(
                    parse_a1(&a).unwrap_or_else(|| panic!("bad ref {a}")),
                    parse_a1(&b).unwrap_or_else(|| panic!("bad ref {b}")),
                )
            };
            Arg::Ref(SheetRange {
                sheet: SheetId(0),
                range,
            })
        }
    }

    /// Evaluates `formula` against `m`.
    pub fn eval(m: &Mock, formula: &str) -> Value {
        let c = CallCtx { ctx: m };
        let mut p = P {
            s: formula.chars().collect(),
            i: 0,
            c: &c,
        };
        let a = p.cmp_expr();
        p.ws();
        assert_eq!(p.i, p.s.len(), "trailing input in {formula}");
        match scalar(&c, &a) {
            Value::Array(x) => x.data.first().cloned().unwrap_or(Value::Empty),
            v => v,
        }
    }

    fn same(got: &Value, want: &Value, tol: Option<f64>) -> bool {
        match (got, want) {
            (Value::Number(g), Value::Number(w)) => match tol {
                Some(t) => (g - w).abs() <= t,
                None => g == w || (g - w).abs() <= 1e-12 * w.abs().max(g.abs()),
            },
            (Value::Text(g), Value::Text(w)) => g == w,
            _ => got == want,
        }
    }

    /// Runs every case of `testdata/formula/<name>`; panics listing all mismatches.
    pub fn run_file(name: &str) {
        let path = format!(
            "{}/../../testdata/formula/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let cases = parse_file(&text);
        assert!(!cases.is_empty());
        let mut bad = Vec::new();
        for case in &cases {
            assert!(
                case.status == "verified" || case.status == "unverified",
                "status of {}",
                case.formula
            );
            let mut m = Mock::new();
            for (k, v) in &case.inputs {
                m.set(k, v.clone());
            }
            if let Some(cell) = &case.cell {
                m.cur = (SheetId(0), parse_a1(cell).expect("cell"));
            }
            let got = eval(&m, &case.formula);
            let want = case.expected.clone().expect("expected");
            if !same(&got, &want, case.tol) {
                bad.push(format!("{} => {got:?}, want {want:?}", case.formula));
            }
        }
        assert!(
            bad.is_empty(),
            "{} mismatches:\n{}",
            bad.len(),
            bad.join("\n")
        );
    }

    /// Number of cases in a corpus file.
    pub fn count(name: &str) -> usize {
        let path = format!(
            "{}/../../testdata/formula/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        parse_file(&std::fs::read_to_string(path).expect("read")).len()
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::*;

    fn data(m: &mut Mock) {
        m.col("A1", vec![vn(10.0), vn(7.0), vn(9.0), vn(27.0), vn(2.0)]);
    }

    #[test]
    fn count_family() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![
                vt("Sales"),
                vn(39790.0),
                vt(""),
                vn(19.0),
                vn(22.24),
                vb(true),
                ve(Div0),
            ],
        );
        m.set("A10", vt(""));
        assert_num(m.call("COUNT", &[r("A1:A7")]), 3.0);
        assert_num(m.call("COUNT", &[r("A1:A7"), n(2.0)]), 4.0);
        assert_num(m.call("COUNT", &[t("3"), b(true), t("x"), e(NA)]), 2.0);
        assert_num(m.call("COUNTA", &[r("A1:A7")]), 7.0);
        assert_num(m.call("COUNTA", &[r("A1:A10")]), 8.0);
        assert_num(m.call("COUNTA", &[n(1.0), e(NA), t("")]), 3.0);
        assert_num(m.call("COUNTBLANK", &[r("A1:A10")]), 4.0);
        assert_num(m.call("COUNTBLANK", &[r("A:A")]), 1_048_576.0 - 6.0);
        assert_num(m.call("COUNTBLANK", &[r("B1:C3")]), 6.0);
    }

    fn vb(x: bool) -> vg_core::Value {
        vg_core::Value::Bool(x)
    }

    #[test]
    fn averages_and_extremes() {
        let mut m = Mock::new();
        data(&mut m);
        assert_num(m.call("AVERAGE", &[r("A1:A5")]), 11.0);
        assert_num(m.call("AVERAGE", &[r("A1:A5"), n(5.0)]), 10.0);
        assert_eq!(m.call("AVERAGE", &[r("B1:B5")]), ve(Div0));
        assert_num(m.call("MIN", &[r("A1:A5")]), 2.0);
        assert_num(m.call("MAX", &[r("A1:A5"), n(30.0)]), 30.0);
        assert_num(m.call("MAX", &[r("B1:B5")]), 0.0);
        assert_num(m.call("MIN", &[t("-3"), b(true)]), -3.0);
        assert_eq!(m.call("MIN", &[t("abc")]), ve(Value));
        m.col("C1", vec![vb(false), vn(0.2), vn(0.5), vn(0.4), vn(0.8)]);
        assert_num(m.call("MINA", &[r("C1:C5")]), 0.0);
        assert_num(m.call("MIN", &[r("C1:C5")]), 0.2);
        m.col("D1", vec![vn(10.0), vn(7.0), vn(9.0), vn(2.0), vt("n/a")]);
        assert_num(m.call("AVERAGEA", &[r("D1:D5")]), 5.6);
        assert_num(m.call("AVERAGE", &[r("D1:D5")]), 7.0);
        m.set("E1", vb(true));
        assert_num(m.call("MAXA", &[r("C2:C5"), r("E1")]), 1.0);
    }

    #[test]
    fn dispersion_a_variants() {
        // Excel docs, STDEVA/VARA sample: strength of 10 tools in column A; same data as STDEV.
        let mut m = Mock::new();
        let s = [
            1345.0, 1301.0, 1368.0, 1322.0, 1310.0, 1370.0, 1318.0, 1350.0, 1303.0, 1299.0,
        ];
        m.col("A1", s.iter().map(|x| vn(*x)).collect());
        assert_num(m.call("STDEVA", &[r("A1:A10")]), 27.463915719843);
        assert_num(m.call("STDEVPA", &[r("A1:A10")]), 26.054558142482);
        assert_num(m.call("VARA", &[r("A1:A10")]), 754.266666666667);
        assert_num(m.call("VARPA", &[r("A1:A10")]), 678.84);
        // Text and FALSE in a range count as 0, TRUE as 1; STDEV ignores them.
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vn(2.0), vt("x"), vn(4.0), b_val(true), b_val(false)],
        );
        // data 2,0,4,1,0: mean 1.4, devsq 9.2 + ... = 0.36+1.96+6.76+0.16+1.96 = 11.2
        assert_num(m.call("VARA", &[r("A1:A5")]), 2.8);
        assert_num(m.call("VARPA", &[r("A1:A5")]), 2.24);
        assert_num(m.call("VAR", &[r("A1:A5")]), 2.0);
        assert_eq!(m.call("VARA", &[n(1.0)]), ve(Div0));
        assert_num(m.call("STDEVPA", &[n(1.0)]), 0.0);
        assert_eq!(m.call("STDEVA", &[r("Z1:Z3")]), ve(Div0));
        m.set("B1", ve(NA));
        assert_eq!(m.call("VARA", &[r("B1:B2")]), ve(NA));
    }

    fn b_val(x: bool) -> vg_core::Value {
        vg_core::Value::Bool(x)
    }

    #[test]
    fn dispersion() {
        let mut m = Mock::new();
        let s = [
            1345.0, 1301.0, 1368.0, 1322.0, 1310.0, 1370.0, 1318.0, 1350.0, 1303.0, 1299.0,
        ];
        m.col("A1", s.iter().map(|x| vn(*x)).collect());
        assert_num(m.call("STDEV", &[r("A1:A10")]), 27.463915719843);
        assert_num(m.call("STDEV.P", &[r("A1:A10")]), 26.054558142482);
        assert_num(m.call("VAR.S", &[r("A1:A10")]), 754.266666666667);
        assert_num(m.call("VARP", &[r("A1:A10")]), 678.84);
        assert_eq!(m.call("STDEV.S", &[n(1.0)]), ve(Div0));
        assert_num(m.call("STDEV.P", &[n(1.0)]), 0.0);
        assert_eq!(m.call("VAR.P", &[r("Z1:Z3")]), ve(Div0));
        assert_num(
            m.call("DEVSQ", &[n(4.), n(5.), n(8.), n(7.), n(11.), n(4.), n(3.)]),
            48.0,
        );
        assert_num(
            m.call("AVEDEV", &[n(4.), n(5.), n(6.), n(7.), n(5.), n(4.), n(3.)]),
            1.0204081632653061,
        );
        let g = [n(4.), n(5.), n(8.), n(7.), n(11.), n(4.), n(3.)];
        assert_num(m.call("GEOMEAN", &g), 5.476986969656962);
        assert_num(m.call("HARMEAN", &g), 5.028375962061728);
        assert_eq!(m.call("GEOMEAN", &[n(1.0), n(0.0)]), ve(Num));
    }

    #[test]
    fn order_stats() {
        let mut m = Mock::new();
        m.col("A1", vec![vn(1.), vn(2.), vn(3.), vn(4.), vn(5.), vn(6.)]);
        assert_num(m.call("MEDIAN", &[r("A1:A5")]), 3.0);
        assert_num(m.call("MEDIAN", &[r("A1:A6")]), 3.5);
        assert_eq!(m.call("MEDIAN", &[r("B1:B2")]), ve(Num));
        let md = [n(5.6), n(4.), n(4.), n(3.), n(2.), n(4.)];
        assert_num(m.call("MODE", &md), 4.0);
        assert_eq!(m.call("MODE.SNGL", &[n(1.), n(2.)]), ve(NA));
        assert_num(m.call("MODE", &[n(1.), n(2.), n(2.), n(1.)]), 1.0);
        assert_num(m.call("LARGE", &[r("A1:A6"), n(2.0)]), 5.0);
        assert_num(m.call("SMALL", &[r("A1:A6"), n(2.0)]), 2.0);
        assert_eq!(m.call("SMALL", &[r("A1:A6"), n(7.0)]), ve(Num));
        assert_eq!(m.call("LARGE", &[r("A1:A6"), n(0.0)]), ve(Num));
        assert_eq!(
            m.call("LARGE", &[r("A1:A6"), arr(vec![vec![vn(1.0), vn(3.0)]])]),
            arrv(vec![vec![vn(6.0), vn(4.0)]])
        );
        assert_num(
            m.call(
                "PERCENTILE.INC",
                &[arr(vec![vec![vn(1.), vn(3.), vn(2.), vn(4.)]]), n(0.3)],
            ),
            1.9,
        );
        let q = arr(vec![vec![
            vn(1.),
            vn(2.),
            vn(4.),
            vn(7.),
            vn(8.),
            vn(9.),
            vn(10.),
            vn(12.),
        ]]);
        assert_num(m.call("QUARTILE", &[q.clone(), n(1.0)]), 3.5);
        assert_eq!(m.call("QUARTILE", &[q.clone(), n(5.0)]), ve(Num));
        let x = arr(vec![vec![
            vn(1.),
            vn(2.),
            vn(3.),
            vn(6.),
            vn(6.),
            vn(6.),
            vn(7.),
            vn(8.),
            vn(9.),
        ]]);
        assert_num(m.call("PERCENTILE.EXC", &[x.clone(), n(0.25)]), 2.5);
        assert_eq!(m.call("PERCENTILE.EXC", &[x.clone(), n(0.01)]), ve(Num));
        assert_eq!(m.call("PERCENTILE.EXC", &[x, n(0.0)]), ve(Num));
    }

    #[test]
    fn ranks() {
        let mut m = Mock::new();
        m.col("A1", vec![vn(7.), vn(3.5), vn(3.5), vn(1.), vn(2.)]);
        assert_num(m.call("RANK.EQ", &[r("A1"), r("A1:A5"), n(1.0)]), 5.0);
        assert_num(m.call("RANK.EQ", &[r("A5"), r("A1:A5")]), 4.0);
        assert_num(m.call("RANK", &[r("A2"), r("A1:A5"), n(1.0)]), 3.0);
        assert_num(m.call("RANK.AVG", &[n(3.5), r("A1:A5")]), 2.5);
        assert_eq!(m.call("RANK.EQ", &[n(4.0), r("A1:A5")]), ve(NA));
    }

    #[test]
    fn paired() {
        let mut m = Mock::new();
        m.col("A1", vec![vn(3.), vn(2.), vn(4.), vn(5.), vn(6.)]);
        m.col("B1", vec![vn(9.), vn(7.), vn(12.), vn(15.), vn(17.)]);
        assert_num(m.call("CORREL", &[r("A1:A5"), r("B1:B5")]), 0.997054485502);
        assert_eq!(m.call("CORREL", &[r("A1:A5"), r("B1:B4")]), ve(NA));
        assert_eq!(m.call("SLOPE", &[r("A1:A5"), r("C1:C5")]), ve(Div0));
        m.col("C1", vec![vn(1.), vn(1.), vn(1.), vn(1.), vn(1.)]);
        assert_eq!(m.call("CORREL", &[r("A1:A5"), r("C1:C5")]), ve(Div0));
        assert_num(m.call("SLOPE", &[r("B1:B5"), r("A1:A5")]), 2.6);
        assert_num(m.call("INTERCEPT", &[r("B1:B5"), r("A1:A5")]), 1.6);
        m.set("B2", vt("x"));
        assert_num(m.call("SLOPE", &[r("B1:B5"), r("A1:A5")]), 2.7);
        m.set("B2", ve(Ref));
        assert_eq!(m.call("SLOPE", &[r("B1:B5"), r("A1:A5")]), ve(Ref));
    }

    #[test]
    fn ifs() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vt("apples"), vt("oranges"), vt("peaches"), vt("apples")],
        );
        m.col("B1", vec![vn(32.), vn(54.), vn(75.), vn(86.)]);
        assert_num(m.call("COUNTIF", &[r("A1:A4"), t("apples")]), 2.0);
        assert_num(m.call("COUNTIF", &[r("A1:A4"), t("?????es")]), 2.0);
        assert_num(m.call("COUNTIF", &[r("B1:B4"), t(">55")]), 2.0);
        assert_num(m.call("COUNTIF", &[r("A:A"), t("")]), 1_048_572.0);
        assert_num(m.call("COUNTIF", &[r("A:A"), t("<>apples")]), 1_048_574.0);
        assert_num(
            m.call("COUNTIFS", &[r("A1:A4"), t("apples"), r("B1:B4"), t(">40")]),
            1.0,
        );
        assert_eq!(
            m.call("COUNTIFS", &[r("A1:A4"), t("apples"), r("B1:B3"), t(">40")]),
            ve(Value)
        );
        assert_num(
            m.call("AVERAGEIF", &[r("A1:A4"), t("apples"), r("B1")]),
            59.0,
        );
        assert_eq!(
            m.call("AVERAGEIF", &[r("A1:A4"), t("kiwi"), r("B1")]),
            ve(Div0)
        );
        assert_num(
            m.call("AVERAGEIFS", &[r("B1:B4"), r("A1:A4"), t("<>apples")]),
            64.5,
        );
        assert_num(
            m.call("MINIFS", &[r("B1:B4"), r("A1:A4"), t("apples")]),
            32.0,
        );
        assert_num(
            m.call("MAXIFS", &[r("B1:B4"), r("A1:A4"), t("apples")]),
            86.0,
        );
        assert_num(m.call("MAXIFS", &[r("B1:B4"), r("A1:A4"), t("kiwi")]), 0.0);
        assert_num(m.call("COUNTIF", &[r("B1:B4"), n(54.0)]), 1.0);
        m.set("B5", vt("54"));
        assert_num(m.call("COUNTIF", &[r("B1:B5"), n(54.0)]), 2.0);
        assert_num(m.call("COUNTIF", &[r("B1:B5"), t(">50")]), 3.0);
    }

    #[test]
    fn golden_stat() {
        super::golden::run_file("stat.toml");
        assert!(super::golden::count("stat.toml") >= 200);
    }
}
