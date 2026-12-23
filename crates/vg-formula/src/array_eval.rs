//! Whether a formula needs array evaluation to give the same result in every engine.
//!
//! Excel 365 evaluates every formula with array semantics; files store a formula that *needs*
//! them as a dynamic-array formula (`<f t="array" ref="X1">` with `cm="1"`), because a reader
//! that stores it as a plain formula applies implicit intersection to multi-cell references and
//! changes the result (`=SUM(A1:A3*B1:B3)` becomes `A1*B1`).
//!
//! The criterion is conservative towards "needs": a false positive only writes an ordinary
//! single-cell dynamic array (shown identically by Excel), a false negative changes results.
//! A formula needs array evaluation when
//! * an operator (`+ - * / ^ & = < ...`, unary minus, `%`) has a multi-valued operand,
//! * a parameter that the function lifts over arrays ([`crate::scalar_params`]) is given a
//!   multi-valued argument,
//! * its result itself is multi-valued (`=A1:A3`, `=SORT(...)`, `=ABS(A1:A3)`),
//! * an array constant contains such a construct, or a lambda is invoked with one.
//!
//! Multi-valued: a reference to more than one cell (or whole rows / columns), a table
//! reference other than `[#This Row]`, a defined or LET name (which may be a range), an array
//! constant with more than one element, a call of an array-returning function, and an
//! operator or lifted function applied to a multi-valued operand.
use crate::scalar_params::scalar_params;
use crate::{Expr, RefKind, TableArea};

/// Functions whose result is an array whatever their arguments.
const ARRAY_FUNCS: &[&str] = &[
    "CHOOSECOLS",
    "CHOOSEROWS",
    "DROP",
    "EXPAND",
    "FILTER",
    "FREQUENCY",
    "GROWTH",
    "HSTACK",
    "LINEST",
    "LOGEST",
    "MINVERSE",
    "MMULT",
    "MUNIT",
    "RANDARRAY",
    "SEQUENCE",
    "SORT",
    "SORTBY",
    "TAKE",
    "TEXTSPLIT",
    "TOCOL",
    "TOROW",
    "TRANSPOSE",
    "TREND",
    "UNIQUE",
    "VSTACK",
    "WRAPCOLS",
    "WRAPROWS",
];

fn lifted(name: &str, i: usize) -> bool {
    i < 64 && scalar_params(name) & (1 << i) != 0
}

/// Whether `e` can evaluate to more than one value.
fn multi(e: &Expr) -> bool {
    match e {
        Expr::Ref(r) => match &r.kind {
            RefKind::Cell { .. } => false,
            RefKind::Range { r0, c0, r1, c1 } => r0 != r1 || c0 != c1,
            RefKind::Cols { .. } | RefKind::Rows { .. } => true,
        },
        Expr::Table(t) => t.area != TableArea::ThisRow,
        Expr::Name(_) => true,
        Expr::Array(rows) => rows.len() > 1 || rows.first().is_some_and(|r| r.len() > 1),
        Expr::Unary(_, x) | Expr::Percent(x) => multi(x),
        Expr::Binary(_, a, b) => multi(a) || multi(b),
        Expr::Call { name, args } => {
            ARRAY_FUNCS.contains(&name.as_str())
                || args
                    .iter()
                    .enumerate()
                    .any(|(i, a)| lifted(name, i) && multi(a))
        }
        Expr::Invoke(f, args) => multi(f) || args.iter().any(multi),
        Expr::Num(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Err(_) | Expr::Missing => false,
    }
}

/// Whether some operation inside `e` applies implicit intersection to a multi-valued operand.
fn inner(e: &Expr) -> bool {
    match e {
        Expr::Unary(_, x) | Expr::Percent(x) => multi(x) || inner(x),
        Expr::Binary(_, a, b) => multi(a) || multi(b) || inner(a) || inner(b),
        Expr::Call { name, args } => args
            .iter()
            .enumerate()
            .any(|(i, a)| (lifted(name, i) && multi(a)) || inner(a)),
        Expr::Array(rows) => rows.iter().flatten().any(inner),
        Expr::Invoke(f, args) => inner(f) || args.iter().any(|a| multi(a) || inner(a)),
        _ => false,
    }
}

/// True when formula `e` must be stored as a dynamic-array formula (see the module docs).
pub fn needs_array_eval(e: &Expr) -> bool {
    multi(e) || inner(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, ParseCtx};
    use vg_core::SheetId;

    fn needs(src: &str) -> bool {
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: vec!["S".into()],
        };
        needs_array_eval(&parse(src, &ctx).unwrap())
    }

    #[test]
    fn range_arithmetic_needs_arrays() {
        assert!(needs("SUM(A1:A3*B1:B3)"));
        assert!(needs("SUM(A1:A3*2)"));
        assert!(needs("SUMPRODUCT(A1:A3*B1:B3)"));
        assert!(needs("-A1:A3"));
        assert!(needs("SUM(--(A1:A3>1))"));
        assert!(needs("A1:A3&\"x\""));
        assert!(needs("MAX(IF(A1:A3>1,A1:A3))"));
        assert!(needs("SUM(A:A*2)"));
    }

    #[test]
    fn array_results_and_lifted_parameters_need_arrays() {
        assert!(needs("A1:A3"));
        assert!(needs("SORT(A1:A3)"));
        assert!(needs("SEQUENCE(3)"));
        assert!(needs("ABS(A1:A3)"));
        assert!(needs("SUM(ABS(A1:A3))"));
        assert!(needs("SUM({1,2,3}*2)"));
        assert!(needs("ROUND(A1:A3,0)"));
        assert!(needs("LET(x,A1:A3,SUM(x*2))"));
    }

    #[test]
    fn scalar_formulas_do_not() {
        assert!(!needs("A1+B1"));
        assert!(!needs("SUM(A1:A3)"));
        assert!(!needs("SUM(A1:A3,B1:B3)*2"));
        assert!(!needs("AVERAGE(A1:A3)/COUNT(A1:A3)"));
        assert!(!needs("VLOOKUP(1,A1:B3,2,FALSE)"));
        assert!(!needs("INDEX(A1:A3,2)"));
        assert!(!needs("COUNTIF(A1:A3,\">1\")"));
        assert!(!needs("SUMIF(A1:A3,\">1\",B1:B3)"));
        assert!(!needs("IF(A1>1,\"a\",\"b\")"));
        assert!(!needs("1+1"));
        assert!(!needs("S!A1*2"));
        assert!(!needs(
            "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]"
        ));
        assert!(!needs("SUM({1,2,3})"));
    }
}
