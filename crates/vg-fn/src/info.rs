//! Information functions: ISBLANK ISNUMBER ISTEXT ISNONTEXT ISLOGICAL ISERROR ISERR ISNA ISREF
//! ISEVEN ISODD ERROR.TYPE TYPE NA N T.
//!
//! The IS* predicates never propagate errors (ISEVEN/ISODD do, as in Excel). Predicates over a
//! multi-cell reference or an array broadcast element-wise via `util::lift`.
//!
//! Notes on choices that are not documented by Microsoft:
//! - `ISBLANK` is TRUE for an empty cell and for a computed empty value; an omitted argument
//!   (`Arg::Missing`) is treated as FALSE because Excel passes it as a missing value, not a blank
//!   cell reference.
//! - `N` and `T` do not broadcast: an array or reference argument yields its top-left element.
use crate::util::{lift, spec, to_int, to_num, R};
use vg_core::{Arg, CallCtx, CellRef, ErrorKind, Registry, Value};

/// Registers the information functions.
pub fn register(r: &mut Registry) {
    r.register(spec("ISBLANK", 1, 1, isblank));
    r.register(spec("ISNUMBER", 1, 1, isnumber));
    r.register(spec("ISTEXT", 1, 1, istext));
    r.register(spec("ISNONTEXT", 1, 1, isnontext));
    r.register(spec("ISLOGICAL", 1, 1, islogical));
    r.register(spec("ISERROR", 1, 1, iserror));
    r.register(spec("ISERR", 1, 1, iserr));
    r.register(spec("ISNA", 1, 1, isna));
    r.register(spec("ISREF", 1, 1, isref));
    r.register(spec("ISEVEN", 1, 1, iseven));
    r.register(spec("ISODD", 1, 1, isodd));
    r.register(spec("ERROR.TYPE", 1, 1, error_type));
    r.register(spec("TYPE", 1, 1, type_fn));
    r.register(spec("NA", 0, 0, na));
    r.register(spec("N", 1, 1, n_fn));
    r.register(spec("T", 1, 1, t_fn));
}

fn pred(c: &CallCtx<'_>, a: &[Arg], f: fn(&Value) -> bool) -> Value {
    lift(c, a, 1, &|v| Value::Bool(f(&v[0])))
}

fn isblank(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    if matches!(a[0], Arg::Missing) {
        return Value::Bool(false);
    }
    pred(c, a, |v| matches!(v, Value::Empty))
}

fn isnumber(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| matches!(v, Value::Number(_)))
}

fn istext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| matches!(v, Value::Text(_)))
}

fn isnontext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| !matches!(v, Value::Text(_)))
}

fn islogical(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| matches!(v, Value::Bool(_)))
}

fn iserror(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| matches!(v, Value::Error(_)))
}

fn iserr(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(
        c,
        a,
        |v| matches!(v, Value::Error(e) if *e != ErrorKind::NA),
    )
}

fn isna(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    pred(c, a, |v| matches!(v, Value::Error(ErrorKind::NA)))
}

fn isref(_c: &CallCtx<'_>, a: &[Arg]) -> Value {
    Value::Bool(matches!(a[0], Arg::Ref(_)))
}

/// Parity argument: numbers truncate, numeric text is parsed, bools and other text => #VALUE!.
fn parity(v: &Value) -> R<bool> {
    let x = match v {
        Value::Bool(_) => return Err(ErrorKind::Value),
        _ => to_num(v)?,
    };
    Ok(to_int(x)? % 2 == 0)
}

fn iseven(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| match parity(&v[0]) {
        Ok(even) => Value::Bool(even),
        Err(e) => Value::Error(e),
    })
}

fn isodd(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| match parity(&v[0]) {
        Ok(even) => Value::Bool(!even),
        Err(e) => Value::Error(e),
    })
}

fn error_type(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| match &v[0] {
        Value::Error(e) => match e.error_type_code() {
            Some(code) => Value::Number(code as f64),
            None => Value::Error(ErrorKind::NA),
        },
        _ => Value::Error(ErrorKind::NA),
    })
}

fn type_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = match &a[0] {
        Arg::Val(Value::Array(_)) => return Value::Number(64.0),
        Arg::Ref(sr) if sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1 => {
            return Value::Number(64.0)
        }
        other => crate::util::scalar(c, other),
    };
    Value::Number(match v {
        Value::Empty | Value::Number(_) => 1.0,
        Value::Text(_) => 2.0,
        Value::Bool(_) => 4.0,
        Value::Error(_) => 16.0,
        Value::Array(_) => 64.0,
    })
}

fn na(_c: &CallCtx<'_>, _a: &[Arg]) -> Value {
    Value::Error(ErrorKind::NA)
}

/// Top-left element of an argument without implicit intersection or broadcasting.
fn first(c: &CallCtx<'_>, a: &Arg) -> Value {
    match a {
        Arg::Missing => Value::Empty,
        Arg::Val(Value::Array(arr)) => arr.data.first().cloned().unwrap_or(Value::Empty),
        Arg::Val(v) => v.clone(),
        Arg::Ref(sr) => c.ctx.value(
            sr.sheet,
            CellRef {
                row: sr.range.r0,
                col: sr.range.c0,
            },
        ),
    }
}

fn n_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    match first(c, &a[0]) {
        Value::Number(x) => Value::Number(x),
        Value::Bool(b) => Value::Number(if b { 1.0 } else { 0.0 }),
        Value::Error(e) => Value::Error(e),
        _ => Value::Number(0.0),
    }
}

fn t_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    match first(c, &a[0]) {
        Value::Text(s) => Value::Text(s),
        Value::Error(e) => Value::Error(e),
        _ => Value::Text("".into()),
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::*;
    use vg_core::{Arg, Value};

    const TR: Value = Value::Bool(true);
    const FA: Value = Value::Bool(false);

    #[test]
    fn is_predicates() {
        let mut m = Mock::new();
        m.set("A1", vt("")).set("A2", vn(1.0)).set("A3", ve(NA));
        assert_eq!(m.call("ISBLANK", &[r("B1")]), TR);
        assert_eq!(m.call("ISBLANK", &[r("A1")]), FA);
        assert_eq!(m.call("ISBLANK", &[t("")]), FA);
        assert_eq!(m.call("ISBLANK", &[Arg::Missing]), FA);
        assert_eq!(m.call("ISBLANK", &[Arg::Val(Value::Empty)]), TR);
        assert_eq!(m.call("ISNUMBER", &[n(1.0)]), TR);
        assert_eq!(m.call("ISNUMBER", &[t("1")]), FA);
        assert_eq!(m.call("ISTEXT", &[t("")]), TR);
        assert_eq!(m.call("ISTEXT", &[r("B1")]), FA);
        assert_eq!(m.call("ISNONTEXT", &[r("B1")]), TR);
        assert_eq!(m.call("ISNONTEXT", &[e(NA)]), TR);
        assert_eq!(m.call("ISLOGICAL", &[b(false)]), TR);
        assert_eq!(m.call("ISLOGICAL", &[t("TRUE")]), FA);
        assert_eq!(m.call("ISERROR", &[r("A3")]), TR);
        assert_eq!(m.call("ISERR", &[r("A3")]), FA);
        assert_eq!(m.call("ISERR", &[e(Div0)]), TR);
        assert_eq!(m.call("ISNA", &[e(NA)]), TR);
        assert_eq!(m.call("ISNA", &[e(Value)]), FA);
        assert_eq!(m.call("ISREF", &[r("A1:B2")]), TR);
        assert_eq!(m.call("ISREF", &[n(1.0)]), FA);
        let v = m.call("ISNUMBER", &[r("A1:A3")]);
        assert_eq!(v, arrv(vec![vec![FA], vec![TR], vec![FA]]));
    }

    #[test]
    fn even_odd() {
        let m = Mock::new();
        assert_eq!(m.call("ISEVEN", &[n(-1.0)]), FA);
        assert_eq!(m.call("ISEVEN", &[n(2.5)]), TR);
        assert_eq!(m.call("ISEVEN", &[n(5.0)]), FA);
        assert_eq!(m.call("ISEVEN", &[n(0.0)]), TR);
        assert_eq!(m.call("ISEVEN", &[r("A1")]), TR);
        assert_eq!(m.call("ISODD", &[n(-1.0)]), TR);
        assert_eq!(m.call("ISODD", &[n(2.0)]), FA);
        assert_eq!(m.call("ISODD", &[t("3")]), TR);
        assert_eq!(m.call("ISODD", &[t("x")]), ve(Value));
        assert_eq!(m.call("ISODD", &[b(true)]), ve(Value));
        assert_eq!(m.call("ISEVEN", &[e(NA)]), ve(NA));
    }

    #[test]
    fn type_errortype() {
        let mut m = Mock::new();
        m.set("A1", vt("Smith"));
        assert_eq!(m.call("TYPE", &[r("A1")]), vn(2.0));
        assert_eq!(m.call("TYPE", &[r("B1")]), vn(1.0));
        assert_eq!(m.call("TYPE", &[r("A1:A2")]), vn(64.0));
        assert_eq!(
            m.call("TYPE", &[arr(vec![vec![vn(1.0), vn(2.0)]])]),
            vn(64.0)
        );
        assert_eq!(m.call("TYPE", &[b(true)]), vn(4.0));
        assert_eq!(m.call("TYPE", &[e(Div0)]), vn(16.0));
        assert_eq!(m.call("TYPE", &[n(2.0)]), vn(1.0));
        assert_eq!(m.call("ERROR.TYPE", &[e(Null)]), vn(1.0));
        assert_eq!(m.call("ERROR.TYPE", &[e(Div0)]), vn(2.0));
        assert_eq!(m.call("ERROR.TYPE", &[e(NA)]), vn(7.0));
        assert_eq!(m.call("ERROR.TYPE", &[e(Calc)]), vn(14.0));
        assert_eq!(m.call("ERROR.TYPE", &[n(1.0)]), ve(NA));
        assert_eq!(m.call("NA", &[]), ve(NA));
    }

    #[test]
    fn n_and_t() {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![vn(7.0), vt("Even"), Value::Bool(true), vn(45366.0)],
        );
        assert_eq!(m.call("N", &[r("A1")]), vn(7.0));
        assert_eq!(m.call("N", &[r("A2")]), vn(0.0));
        assert_eq!(m.call("N", &[r("A3")]), vn(1.0));
        assert_eq!(m.call("N", &[r("A4")]), vn(45366.0));
        assert_eq!(m.call("N", &[t("7")]), vn(0.0));
        assert_eq!(m.call("N", &[e(NA)]), ve(NA));
        assert_eq!(m.call("N", &[arr(vec![vec![vn(3.0), vn(4.0)]])]), vn(3.0));
        assert_eq!(m.call("T", &[r("A2")]), vt("Even"));
        assert_eq!(m.call("T", &[r("A1")]), vt(""));
        assert_eq!(m.call("T", &[b(true)]), vt(""));
        assert_eq!(m.call("T", &[e(Ref)]), ve(Ref));
    }

    #[test]
    fn golden_info() {
        crate::text::golden::run("info.toml");
    }
}
