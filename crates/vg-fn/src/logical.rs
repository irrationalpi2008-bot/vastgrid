//! Logical functions: AND OR NOT XOR TRUE FALSE.
//!
//! IF, IFS, IFERROR, IFNA, CHOOSE and SWITCH are special forms evaluated lazily by vg-formula and
//! are deliberately not registered here.
//!
//! AND/OR/XOR: values inside references and arrays contribute only booleans and numbers (text
//! and empty cells are ignored); directly typed text "TRUE"/"FALSE" coerces, other direct text is
//! #VALUE!; an omitted argument counts as FALSE; any error propagates (first error, left to
//! right); no logical value at all => #VALUE!.
use crate::util::{lift, spec, to_bool, visit, Item, R};
use vg_core::{Arg, CallCtx, ErrorKind, Registry, Value};

/// Registers the logical functions.
pub fn register(r: &mut Registry) {
    r.register(spec("AND", 1, 255, and));
    r.register(spec("OR", 1, 255, or));
    r.register(vg_core::FnSpec {
        file_name: Some("_xlfn.XOR"),
        ..spec("XOR", 1, 255, xor)
    });
    r.register(spec("NOT", 1, 1, not));
    r.register(spec("TRUE", 0, 0, true_fn));
    r.register(spec("FALSE", 0, 0, false_fn));
}

/// Collects (count of logical values, count of TRUE values).
fn logicals(c: &CallCtx<'_>, a: &[Arg]) -> R<(usize, usize)> {
    let (mut n, mut t) = (0usize, 0usize);
    let mut res = Ok(());
    visit(c, a, &mut |it| {
        let b = match it {
            Item::Direct(Value::Text(s)) => match to_bool(&Value::Text(s.clone())) {
                Ok(b) => Some(b),
                Err(e) => {
                    res = Err(e);
                    return false;
                }
            },
            Item::Direct(Value::Empty) => Some(false),
            Item::Direct(v) | Item::InRange(v) => match v {
                Value::Bool(b) => Some(*b),
                Value::Number(x) => Some(*x != 0.0),
                Value::Error(e) => {
                    res = Err(*e);
                    return false;
                }
                _ => None,
            },
        };
        if let Some(b) = b {
            n += 1;
            t += usize::from(b);
        }
        true
    });
    res?;
    if n == 0 {
        Err(ErrorKind::Value)
    } else {
        Ok((n, t))
    }
}

fn fold(c: &CallCtx<'_>, a: &[Arg], f: fn(usize, usize) -> bool) -> Value {
    match logicals(c, a) {
        Ok((n, t)) => Value::Bool(f(n, t)),
        Err(e) => Value::Error(e),
    }
}

fn and(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    fold(c, a, |n, t| n == t)
}

fn or(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    fold(c, a, |_, t| t > 0)
}

fn xor(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    fold(c, a, |_, t| t % 2 == 1)
}

fn not(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| match to_bool(&v[0]) {
        Ok(b) => Value::Bool(!b),
        Err(e) => Value::Error(e),
    })
}

fn true_fn(_c: &CallCtx<'_>, _a: &[Arg]) -> Value {
    Value::Bool(true)
}

fn false_fn(_c: &CallCtx<'_>, _a: &[Arg]) -> Value {
    Value::Bool(false)
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::*;
    use vg_core::{Arg, Value};

    const TR: Value = Value::Bool(true);
    const FA: Value = Value::Bool(false);

    #[test]
    fn and_or_xor() {
        let mut m = Mock::new();
        m.col("A1", vec![Value::Bool(true), vt("x"), vn(0.0)]);
        assert_eq!(m.call("AND", &[b(true), b(true)]), TR);
        assert_eq!(m.call("AND", &[b(true), b(false)]), FA);
        assert_eq!(m.call("AND", &[n(2.0), n(-1.0)]), TR);
        assert_eq!(m.call("AND", &[t("TRUE"), t("true")]), TR);
        assert_eq!(m.call("AND", &[t("x")]), ve(Value));
        assert_eq!(m.call("AND", &[r("A1:A2")]), TR);
        assert_eq!(m.call("AND", &[r("A1:A3")]), FA);
        assert_eq!(m.call("AND", &[r("A2")]), ve(Value));
        assert_eq!(m.call("AND", &[r("B1:B3")]), ve(Value));
        assert_eq!(m.call("AND", &[b(false), e(NA)]), ve(NA));
        assert_eq!(m.call("AND", &[b(true), Arg::Missing]), FA);
        assert_eq!(m.call("OR", &[b(false), n(1.0)]), TR);
        assert_eq!(m.call("OR", &[b(true), e(Div0)]), ve(Div0));
        assert_eq!(m.call("OR", &[arr(vec![vec![vt("TRUE"), vn(0.0)]])]), FA);
        assert_eq!(m.call("XOR", &[b(true), b(true), b(true)]), TR);
        assert_eq!(m.call("XOR", &[n(3.0), n(-1.0)]), FA);
        assert_eq!(m.call("XOR", &[n(3.0), n(0.0)]), TR);
    }

    #[test]
    fn not_true_false() {
        let m = Mock::new();
        assert_eq!(m.call("NOT", &[b(false)]), TR);
        assert_eq!(m.call("NOT", &[n(5.0)]), FA);
        assert_eq!(m.call("NOT", &[r("A1")]), TR);
        assert_eq!(m.call("NOT", &[t("false")]), TR);
        assert_eq!(m.call("NOT", &[t("abc")]), ve(Value));
        assert_eq!(m.call("NOT", &[e(NA)]), ve(NA));
        assert_eq!(m.call("TRUE", &[]), TR);
        assert_eq!(m.call("FALSE", &[]), FA);
        assert_eq!(
            m.call("NOT", &[arr(vec![vec![vn(0.0), vn(1.0)]])]),
            arrv(vec![vec![TR, FA]])
        );
    }

    #[test]
    fn golden_logical() {
        crate::text::golden::run("logical.toml");
    }
}
