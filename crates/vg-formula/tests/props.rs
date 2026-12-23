//! Property tests: parse/print round trip, shift inverse, coercion tables, no-panic evaluation.
mod common;
use common::{Book, TVal};
use proptest::prelude::*;
use std::sync::Arc;
use vg_core::{CellRef, ErrorKind, SheetId, Value};
use vg_formula::*;

fn ctx() -> ParseCtx {
    ParseCtx {
        sheet: SheetId(0),
        sheet_names: Vec::new(),
    }
}

fn axis(max: u64) -> impl Strategy<Value = Axis> {
    (0..=max, any::<bool>()).prop_map(|(idx, abs)| Axis { idx, abs })
}

fn sheet() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        4 => Just(None),
        1 => Just(Some("Sheet2".to_string())),
        1 => Just(Some("My Sheet".to_string())),
        1 => Just(Some("it's".to_string())),
        1 => Just(Some("A1".to_string())),
        1 => Just(Some("2019".to_string())),
    ]
}

fn refexpr() -> impl Strategy<Value = Expr> {
    let kind = prop_oneof![
        (axis(2_000_000), axis(16_383)).prop_map(|(row, col)| RefKind::Cell { row, col }),
        (axis(5000), axis(200), axis(5000), axis(200))
            .prop_map(|(r0, c0, r1, c1)| RefKind::Range { r0, c0, r1, c1 }),
        (axis(16_383), axis(16_383)).prop_map(|(c0, c1)| RefKind::Cols { c0, c1 }),
        (axis(100_000), axis(100_000)).prop_map(|(r0, r1)| RefKind::Rows { r0, r1 }),
    ];
    // A 3D reference (`Sheet2:'My Sheet'!A1` as `'Sheet2:My Sheet'!A1`) when `end` is set.
    let end = prop_oneof![
        3 => Just(None),
        1 => Just(Some("Sheet3".to_string())),
        1 => Just(Some("Q 4".to_string())),
        1 => Just(Some("R1C1".to_string())),
    ];
    (sheet(), end, kind).prop_map(|(sheet, end, kind)| {
        let sheet_end = sheet.as_ref().and(end);
        Expr::Ref(RefExpr {
            sheet,
            sheet_end,
            kind,
        })
    })
}

fn num() -> impl Strategy<Value = f64> {
    prop_oneof![
        (0u32..100_000).prop_map(|n| n as f64),
        (0.0f64..1e6),
        (-300i32..300).prop_map(|e| 1.2345 * 10f64.powi(e)),
    ]
}

fn err() -> impl Strategy<Value = ErrorKind> {
    prop_oneof![
        Just(ErrorKind::Null),
        Just(ErrorKind::Div0),
        Just(ErrorKind::Value),
        Just(ErrorKind::Ref),
        Just(ErrorKind::Name),
        Just(ErrorKind::Num),
        Just(ErrorKind::NA),
        Just(ErrorKind::Spill),
        Just(ErrorKind::Calc),
    ]
}

fn leaf() -> impl Strategy<Value = Expr> {
    prop_oneof![
        num().prop_map(Expr::Num),
        "[a-zA-Z0-9 \"'!:;,(){}é😀]{0,8}".prop_map(|s| Expr::Str(Arc::from(s.as_str()))),
        any::<bool>().prop_map(Expr::Bool),
        err().prop_map(Expr::Err),
        refexpr(),
        prop_oneof![
            Just("nm"),
            Just("total_x"),
            Just("my.name"),
            Just("x"),
            Just("_xlpm.y")
        ]
        .prop_map(|s| Expr::Name(s.to_string())),
    ]
}

fn array() -> impl Strategy<Value = Expr> {
    let el = prop_oneof![
        (-1e6f64..1e6)
            .prop_filter("no -0", |x| *x != 0.0)
            .prop_map(Expr::Num),
        "[a-z\"]{0,4}".prop_map(|s| Expr::Str(Arc::from(s.as_str()))),
        any::<bool>().prop_map(Expr::Bool),
        err().prop_map(Expr::Err),
    ];
    (1usize..4, 1usize..4)
        .prop_flat_map(move |(r, c)| {
            proptest::collection::vec(proptest::collection::vec(el.clone(), c), r)
        })
        .prop_map(Expr::Array)
}

fn expr() -> impl Strategy<Value = Expr> {
    let base = prop_oneof![4 => leaf(), 1 => array()];
    base.prop_recursive(5, 48, 4, |inner| {
        let binop = prop_oneof![
            Just(BinOp::Add),
            Just(BinOp::Sub),
            Just(BinOp::Mul),
            Just(BinOp::Div),
            Just(BinOp::Pow),
            Just(BinOp::Concat),
            Just(BinOp::Eq),
            Just(BinOp::Ne),
            Just(BinOp::Lt),
            Just(BinOp::Le),
            Just(BinOp::Gt),
            Just(BinOp::Ge),
        ];
        let refish = prop_oneof![refexpr(), Just(Expr::Name("nm".into()))];
        prop_oneof![
            (
                prop_oneof![Just(UnOp::Neg), Just(UnOp::Plus)],
                inner.clone()
            )
                .prop_map(|(o, e)| Expr::Unary(o, Box::new(e))),
            inner.clone().prop_map(|e| Expr::Percent(Box::new(e))),
            (binop, inner.clone(), inner.clone()).prop_map(|(o, a, b)| Expr::Binary(
                o,
                Box::new(a),
                Box::new(b)
            )),
            (refish.clone(), refish.clone()).prop_map(|(a, b)| Expr::Binary(
                BinOp::Intersect,
                Box::new(a),
                Box::new(b)
            )),
            (refish.clone(), refish).prop_map(|(a, b)| Expr::Binary(
                BinOp::Union,
                Box::new(a),
                Box::new(b)
            )),
            (
                prop_oneof![
                    Just("SUM"),
                    Just("IF"),
                    Just("FOO"),
                    Just("STDEV.S"),
                    Just("INDEX"),
                    Just("OFFSET")
                ],
                proptest::collection::vec(
                    prop_oneof![5 => inner.clone(), 1 => Just(Expr::Missing)],
                    0..4
                )
            )
                .prop_filter("single missing arg prints as no args", |(_, a)| {
                    !(a.len() == 1 && a[0] == Expr::Missing)
                })
                .prop_map(|(n, args)| Expr::Call {
                    name: n.to_string(),
                    args
                }),
            // Invocation of an arbitrary callee (parenthesised unless it is a call).
            (
                inner.clone(),
                proptest::collection::vec(
                    prop_oneof![5 => inner.clone(), 1 => Just(Expr::Missing)],
                    0..3
                )
            )
                .prop_filter("single missing arg prints as no args", |(_, a)| {
                    !(a.len() == 1 && a[0] == Expr::Missing)
                })
                .prop_map(|(f, args)| Expr::Invoke(Box::new(f), args)),
            lambda_form(inner),
        ]
    })
}

fn name(s: &str) -> Expr {
    Expr::Name(s.to_string())
}

fn call(n: &str, args: Vec<Expr>) -> Expr {
    Expr::Call {
        name: n.to_string(),
        args,
    }
}

/// LET / LAMBDA / lambda helper calls over `inner` (bodies may use the names x and _xlpm.y).
/// Helper arrays are small array constants so evaluation stays fast.
fn lambda_form(inner: BoxedStrategy<Expr>) -> impl Strategy<Value = Expr> {
    let small = prop_oneof![
        (0u32..4).prop_map(|n| Expr::Num(n as f64)),
        array(),
        inner.clone()
    ];
    let lam1 = inner
        .clone()
        .prop_map(|b| call("LAMBDA", vec![name("x"), b]));
    let lam2 = (inner.clone(), any::<bool>()).prop_map(|(b, opt)| {
        let y = if opt { "[_xlpm.y]" } else { "_xlpm.y" };
        call("LAMBDA", vec![name("x"), name(y), b])
    });
    prop_oneof![
        (inner.clone(), inner.clone()).prop_map(|(v, b)| call("LET", vec![name("x"), v, b])),
        (inner.clone(), inner.clone(), inner.clone())
            .prop_map(|(v, w, b)| call("LET", vec![name("x"), v, name("_xlpm.y"), w, b])),
        (lam2.clone(), inner.clone(), inner.clone())
            .prop_map(|(f, a, b)| call("LET", vec![name("x"), f, call("X", vec![a, b])])),
        (lam1.clone(), proptest::collection::vec(inner.clone(), 0..3))
            .prop_map(|(f, args)| Expr::Invoke(Box::new(f), args)),
        lam2.clone()
            .prop_map(|f| Expr::Invoke(Box::new(f), vec![Expr::Num(1.0), Expr::Missing])),
        lam2.clone()
            .prop_map(|f| Expr::Invoke(Box::new(f), vec![Expr::Num(1.0)])),
        (inner.clone(), lam1.clone(), lam2.clone()).prop_map(|(c, f, g)| Expr::Invoke(
            Box::new(call("IF", vec![c, f, g])),
            vec![Expr::Num(2.0)]
        )),
        inner
            .clone()
            .prop_map(|b| call("LAMBDA", vec![name("x"), call("ISOMITTED", vec![b])])),
        (small.clone(), lam1.clone()).prop_map(|(a, f)| call("MAP", vec![a, f])),
        (small.clone(), small.clone(), lam2.clone())
            .prop_map(|(a, b, f)| call("MAP", vec![a, b, f])),
        (small.clone(), small.clone(), lam2.clone())
            .prop_map(|(i, a, f)| call("REDUCE", vec![i, a, f])),
        (small.clone(), small.clone(), lam2.clone())
            .prop_map(|(i, a, f)| call("SCAN", vec![i, a, f])),
        (small.clone(), lam1.clone()).prop_map(|(a, f)| call("BYROW", vec![a, f])),
        (small.clone(), lam1).prop_map(|(a, f)| call("BYCOL", vec![a, f])),
        (0u32..4, 0u32..4, lam2).prop_map(|(r, c, f)| call(
            "MAKEARRAY",
            vec![Expr::Num(r as f64), Expr::Num(c as f64), f]
        )),
    ]
}

fn book() -> Book {
    let mut inputs = Vec::new();
    for (i, v) in [
        TVal::Num(1.0),
        TVal::Num(-2.5),
        TVal::Str("abc".into()),
        TVal::Str("12".into()),
        TVal::Bool(true),
        TVal::Str("#N/A".into()),
    ]
    .into_iter()
    .enumerate()
    {
        inputs.push((format!("A{}", i + 1), v.clone()));
        inputs.push((format!("B{}", i + 3), v));
    }
    Book::new(&inputs)
}

fn env() -> EvalEnv {
    EvalEnv {
        sheet: SheetId(0),
        at: CellRef { row: 4, col: 2 },
        now: Some(45000.25),
        rand: Some(0.3),
    }
}

/// Runs `f` under a 512-case proptest runner on a thread with a large stack: generating values
/// from the deeply combined recursive `expr()` strategy needs more than the 2 MiB default
/// test-thread stack in debug builds (the overflow is in proptest's generation, not in eval).
fn run_expr_prop(f: fn(Expr) -> Result<(), TestCaseError>) {
    run_big_stack(expr, f);
}

/// [`run_expr_prop`] for any strategy built by `strat`.
fn run_big_stack<S: Strategy + 'static>(
    strat: fn() -> S,
    f: fn(S::Value) -> Result<(), TestCaseError>,
) where
    S::Value: Send,
{
    let h = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let mut runner =
                proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(512));
            runner.run(&strat(), f)
        })
        .expect("spawn test thread");
    match h.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("{e}"),
        Err(p) => std::panic::resume_unwind(p),
    }
}

#[test]
fn parse_print_round_trip() {
    run_expr_prop(|e| {
        let s = print(&e);
        let back = parse(&s, &ctx());
        prop_assert!(back.is_ok(), "{s}: {:?}", back);
        let back = back.unwrap();
        prop_assert_eq!(&back, &e, "text {}", s);
        prop_assert_eq!(print(&back), s);
        Ok(())
    });
}

#[test]
fn eval_never_panics_or_leaks_nan() {
    run_expr_prop(|e| {
        let reg = vg_fn::default_registry();
        let b = book();
        let v = eval_with(&print(&e), &b, &reg, &env());
        if let Value::Number(n) = v {
            prop_assert!(n.is_finite());
            prop_assert!(!(n == 0.0 && n.is_sign_negative()));
        }
        prop_assert!(!matches!(v, Value::Array(_)));
        Ok(())
    });
}

#[test]
fn shift_inverse() {
    fn strat() -> impl Strategy<Value = (Expr, i64, i64)> {
        (expr(), -5i64..=5, -5i64..=5)
    }
    run_big_stack(strat, |(e, dr, dc)| {
        // Shift only formulas whose relative refs stay on the grid both ways.
        let s = print(&e);
        let fwd = shift_formula(&s, dr, dc);
        prop_assert!(fwd.is_ok(), "{s}: {fwd:?}");
        let fwd = fwd.unwrap();
        prop_assume!(fwd.matches("#REF!").count() == s.matches("#REF!").count());
        let back = shift_formula(&fwd, -dr, -dc);
        prop_assert!(back.is_ok(), "{s} -> {fwd}: {back:?}");
        let back = back.unwrap();
        prop_assert_eq!(back, s);
        // Text and AST shifting agree.
        prop_assert_eq!(parse(&fwd, &ctx()).unwrap(), shift_expr(&e, dr, dc));
        Ok(())
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn parser_never_panics(s in "\\PC{0,64}") {
        let _ = parse(&s, &ctx());
        let _ = shift_formula(&s, 3, -2);
    }

    #[test]
    fn parser_never_panics_on_formula_alphabet(s in "[A-Z$0-9:!'\"(),;{}+*/^&=<>%#. -]{0,40}") {
        let _ = parse(&s, &ctx());
        let reg = vg_fn::default_registry();
        let _ = eval_with(&s, &book(), &reg, &env());
    }

    #[test]
    fn coercion_numeric_text(x in prop_oneof![-1e12f64..1e12, (-50i32..50).prop_map(|e| 3.7 * 10f64.powi(e))]) {
        // A number rendered as text coerces back to the same 15-digit value.
        let reg = vg_fn::default_registry();
        let b = Book::new(&[("A1".into(), TVal::Num(x))]);
        let t = eval_with("A1&\"\"", &b, &reg, &env());
        let Value::Text(t) = t else { panic!("not text") };
        let b2 = Book::new(&[("A1".into(), TVal::Str(t.to_string()))]);
        let v = eval_with("A1+0", &b2, &reg, &env());
        let Value::Number(n) = v else { panic!("{t} -> {v:?}") };
        prop_assert!(vg_core::coerce::num_eq15(n, x) || (n - x).abs() <= x.abs() * 1e-14, "{} {} {}", x, t, n);
    }

    #[test]
    fn comparison_trichotomy(a in scalar(), b in scalar()) {
        let reg = vg_fn::default_registry();
        let bk = Book::new(&[("A1".into(), a), ("B1".into(), b)]);
        let lt = eval_with("A1<B1", &bk, &reg, &env());
        let eq = eval_with("A1=B1", &bk, &reg, &env());
        let gt = eval_with("A1>B1", &bk, &reg, &env());
        let t = |v: &Value| *v == Value::Bool(true);
        prop_assert_eq!(t(&lt) as u8 + t(&eq) as u8 + t(&gt) as u8, 1);
        let le = eval_with("A1<=B1", &bk, &reg, &env());
        prop_assert_eq!(t(&le), t(&lt) || t(&eq));
        let ne = eval_with("A1<>B1", &bk, &reg, &env());
        prop_assert_eq!(t(&ne), !t(&eq));
    }

    #[test]
    fn bool_and_empty_arithmetic(b in any::<bool>(), x in -1e6f64..1e6) {
        let reg = vg_fn::default_registry();
        let bk = Book::new(&[("A1".into(), TVal::Bool(b)), ("B1".into(), TVal::Num(x))]);
        let v = eval_with("A1+B1+C1", &bk, &reg, &env());
        let want = x + if b { 1.0 } else { 0.0 };
        prop_assert!(matches!(v, Value::Number(n) if (n - want).abs() <= 1e-9 * want.abs().max(1.0)));
    }
}

fn scalar() -> impl Strategy<Value = TVal> {
    prop_oneof![
        (-100i32..100).prop_map(|n| TVal::Num(n as f64 / 4.0)),
        "[a-cA-C]{0,3}".prop_map(TVal::Str),
        any::<bool>().prop_map(TVal::Bool),
    ]
}

/// Regression (PR #16 CI): shifting a union off the grid turns its references into #REF!
/// permanently (as Excel does), so the shift is not invertible there; on-grid it is.
#[test]
fn shift_union_off_grid_is_not_invertible() {
    let src = "(A1:A1,A1)";
    let off = shift_formula(src, -1, 0).unwrap();
    assert_eq!(off, "(#REF!,#REF!)");
    assert_eq!(shift_formula(&off, 1, 0).unwrap(), "(#REF!,#REF!)");
    let on = shift_formula(src, 2, 3).unwrap();
    assert_eq!(on, "(D3:D3,D3)");
    assert_eq!(shift_formula(&on, -2, -3).unwrap(), src);
}
