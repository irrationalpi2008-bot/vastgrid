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
//! constant with more than one element, a call of an array-returning function, an operator or
//! lifted function applied to a multi-valued operand, and any call of a function that is not
//! *known* to return a scalar from scalar arguments (an allow-list: [`SCALAR_RESULT`] and the
//! lifted functions of `scalar_params`). Reference-returning and pass-through functions
//! (`OFFSET`, `INDIRECT`, `INDEX`, `IF`, `CHOOSE`, `XLOOKUP`, ...) are multi-valued when they can
//! return a range or one of their value arguments is multi-valued; unknown functions and
//! LAMBDA calls always are.
use crate::scalar_params::scalar_params;
use crate::{BinOp, Expr, ExtTarget, RefKind, TableArea};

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

/// Functions that return one value whatever their arguments, apart from the per-element
/// parameters listed in [`CRITERIA`]: aggregates, statistics and lookups.
const SCALAR_RESULT: &[&str] = &[
    "AND",
    "AVEDEV",
    "AVERAGE",
    "AVERAGEA",
    "AVERAGEIF",
    "AVERAGEIFS",
    "CONCAT",
    "CORREL",
    "COUNT",
    "COUNTA",
    "COUNTBLANK",
    "COUNTIF",
    "COUNTIFS",
    "COVAR",
    "COVARIANCE.P",
    "COVARIANCE.S",
    "DAVERAGE",
    "DCOUNT",
    "DCOUNTA",
    "DEVSQ",
    "DGET",
    "DMAX",
    "DMIN",
    "DPRODUCT",
    "DSTDEV",
    "DSTDEVP",
    "DSUM",
    "DVAR",
    "DVARP",
    "FORECAST",
    "FORECAST.LINEAR",
    "GEOMEAN",
    "HARMEAN",
    "HLOOKUP",
    "INTERCEPT",
    "KURT",
    "LARGE",
    "MATCH",
    "MAX",
    "MAXA",
    "MAXIFS",
    "MEDIAN",
    "MIN",
    "MINA",
    "MINIFS",
    "MODE",
    "MODE.SNGL",
    "OR",
    "PEARSON",
    "PERCENTILE",
    "PERCENTILE.EXC",
    "PERCENTILE.INC",
    "PERCENTRANK",
    "PRODUCT",
    "QUARTILE",
    "QUARTILE.EXC",
    "QUARTILE.INC",
    "RANK",
    "RANK.AVG",
    "RANK.EQ",
    "RSQ",
    "SKEW",
    "SLOPE",
    "SMALL",
    "STDEV",
    "STDEV.P",
    "STDEV.S",
    "STDEVA",
    "STDEVP",
    "STEYX",
    "SUBTOTAL",
    "SUM",
    "SUMIF",
    "SUMIFS",
    "SUMPRODUCT",
    "SUMSQ",
    "SUMX2MY2",
    "SUMX2PY2",
    "SUMXMY2",
    "TEXTJOIN",
    "TRIMMEAN",
    "VAR",
    "VAR.P",
    "VAR.S",
    "VARA",
    "VARP",
    "VLOOKUP",
    "XMATCH",
    "ROWS",
    "COLUMNS",
    "AGGREGATE",
    "ISREF",
    "XOR",
];

/// Parameters of [`SCALAR_RESULT`] functions that are evaluated per element: a multi-valued
/// argument there makes the result an array (`VLOOKUP(A1:A3,...)`, `COUNTIF(r,B1:B3)`).
const CRITERIA: &[(&str, &[usize])] = &[
    ("VLOOKUP", &[0, 2]),
    ("HLOOKUP", &[0, 2]),
    ("MATCH", &[0]),
    ("XMATCH", &[0]),
    ("COUNTIF", &[1]),
    ("SUMIF", &[1]),
    ("AVERAGEIF", &[1]),
    ("LARGE", &[1]),
    ("SMALL", &[1]),
    ("PERCENTILE", &[1]),
    ("PERCENTILE.INC", &[1]),
    ("PERCENTILE.EXC", &[1]),
    ("PERCENTRANK", &[1]),
    ("PERCENTRANK.INC", &[1]),
    ("PERCENTRANK.EXC", &[1]),
    ("QUARTILE", &[1]),
    ("QUARTILE.INC", &[1]),
    ("QUARTILE.EXC", &[1]),
    ("RANK", &[0]),
    ("RANK.EQ", &[0]),
    ("RANK.AVG", &[0]),
];

/// Functions that pass one of their arguments through (or pick between them): multi-valued
/// when any argument is.
const PASS_THROUGH: &[&str] = &[
    "IF", "IFS", "CHOOSE", "SWITCH", "IFERROR", "IFNA", "LET", "ROW", "COLUMN", "N", "T",
];

fn lifted(name: &str, i: usize) -> bool {
    if (i < 64 && scalar_params(name) & (1 << i) != 0)
        || CRITERIA
            .iter()
            .any(|(n, idx)| *n == name && idx.contains(&i))
    {
        return true;
    }
    // `*IFS(range, criterion, ...)`: the criteria. COUNTIFS has no sum range, so they are the
    // odd arguments; SUMIFS & co. have one first, so they are the even ones from the third.
    match name {
        "COUNTIFS" => i % 2 == 1,
        "SUMIFS" | "AVERAGEIFS" | "MAXIFS" | "MINIFS" => i >= 2 && i % 2 == 0,
        _ => false,
    }
}

/// A multi-valued argument that is computed rather than a plain range (for the `*IFS`
/// criteria, whose ranges are ranges by design).
fn computed_multi(e: &Expr) -> bool {
    multi(e)
        && !matches!(
            e,
            Expr::Ref(_) | Expr::Table(_) | Expr::Name(_) | Expr::External(_) | Expr::Array(_)
        )
}

fn two_dimensional(e: &Expr) -> bool {
    match e {
        Expr::Ref(r) => match &r.kind {
            RefKind::Range { r0, c0, r1, c1 } => r0 != r1 && c0 != c1,
            RefKind::Cols { .. } | RefKind::Rows { .. } => true,
            RefKind::Cell { .. } => false,
        },
        other => multi(other),
    }
}

/// Whether a call of `name` can return more than one value.
fn call_multi(name: &str, args: &[Expr]) -> bool {
    // The `@` operator: one value.
    if name == "SINGLE" {
        return false;
    }
    if ARRAY_FUNCS.contains(&name) || matches!(name, "OFFSET" | "INDIRECT") {
        return true;
    }
    let any = || args.iter().any(multi);
    match name {
        // A row or column of the range, unless the indices pick one cell: both given and
        // non-zero numbers, or one non-zero number into a one-dimensional range.
        "INDEX" => {
            let nonzero = |a: Option<&Expr>| matches!(a, Some(Expr::Num(n)) if *n != 0.0);
            let one_cell = match args.len() {
                0..=1 => false,
                2 => nonzero(args.get(1)) && !args.first().is_some_and(two_dimensional),
                _ => nonzero(args.get(1)) && nonzero(args.get(2)),
            };
            args.first().is_some_and(multi) && !one_cell
        }
        "XLOOKUP" => {
            args.first().is_some_and(multi)
                || args
                    .get(2)
                    .is_some_and(|a| two_dimensional(a) || computed_multi(a))
                || args.iter().skip(3).any(multi)
        }
        "LOOKUP" => args.first().is_some_and(multi) || args.get(2).is_some_and(computed_multi),
        n if PASS_THROUGH.contains(&n) => any(),
        n if SCALAR_RESULT.contains(&n) || scalar_params(n) != 0 => {
            let per_element = args
                .iter()
                .enumerate()
                .any(|(i, a)| lifted(n, i) && multi(a));
            let ifs = n.ends_with("IFS") && args.iter().skip(1).any(computed_multi);
            per_element || ifs
        }
        // No arguments (NOW, PI, ...): a scalar.
        _ if args.is_empty() => false,
        // Unknown function, LAMBDA call, ...: may return anything.
        _ => true,
    }
}

fn kind_multi(k: &RefKind) -> bool {
    match k {
        RefKind::Cell { .. } => false,
        RefKind::Range { r0, c0, r1, c1 } => r0 != r1 || c0 != c1,
        RefKind::Cols { .. } | RefKind::Rows { .. } => true,
    }
}

/// Whether `e` can evaluate to more than one value.
fn multi(e: &Expr) -> bool {
    match e {
        Expr::Ref(r) => kind_multi(&r.kind),
        // The cached values of another workbook: a range is multi-valued; its names are not
        // treated as ranges (they are read as cached values).
        Expr::External(x) => match &x.target {
            ExtTarget::Ref(k) => kind_multi(k),
            ExtTarget::Name(_) => false,
        },
        Expr::Table(t) => t.area != TableArea::ThisRow,
        Expr::Name(_) => true,
        Expr::Array(rows) => rows.len() > 1 || rows.first().is_some_and(|r| r.len() > 1),
        Expr::Unary(_, x) | Expr::Percent(x) => multi(x),
        Expr::Binary(_, a, b) => multi(a) || multi(b),
        Expr::Call { name, args } => call_multi(name, args),
        // A lambda called in place: may return anything.
        Expr::Invoke(..) => true,
        Expr::Num(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Err(_) | Expr::Missing => false,
    }
}

/// Whether some operation inside `e` applies implicit intersection to a multi-valued operand.
fn inner(e: &Expr) -> bool {
    match e {
        Expr::Unary(_, x) | Expr::Percent(x) => multi(x) || inner(x),
        Expr::Binary(_, a, b) => multi(a) || multi(b) || inner(a) || inner(b),
        // `@` of a range-returning call intersects the range it returns.
        Expr::Call { name, args } if name == "SINGLE" && args.len() == 1 => match &args[0] {
            a @ Expr::Call { name: f, .. } if LEGACY_REF_FUNCS.contains(&f.as_str()) => inner(a),
            a => computed_multi(a) || inner(a),
        },
        Expr::Call { name, args } => args.iter().enumerate().any(|(i, a)| {
            // A per-element parameter, an `IF` condition or a `CHOOSE` index given an array is
            // evaluated element-wise (implicit intersection otherwise).
            let elementwise = lifted(name, i)
                || (i == 0 && matches!(name.as_str(), "IF" | "CHOOSE" | "SWITCH"))
                || name == "IFS" && i % 2 == 0;
            // A computed array (ROW(r), TRANSPOSE(r), MMULT(..), FREQUENCY(..)) given to
            // anything but SUMPRODUCT is evaluated by implicit intersection otherwise.
            (elementwise && multi(a)) || (computed_multi(a) && name != "SUMPRODUCT") || inner(a)
        }),
        Expr::Array(rows) => rows.iter().flatten().any(inner),
        Expr::Invoke(f, args) => inner(f) || args.iter().any(|a| multi(a) || inner(a)),
        _ => false,
    }
}

/// True when formula `e` must be stored as a dynamic-array formula (see the module docs).
pub fn needs_array_eval(e: &Expr) -> bool {
    multi(e) || inner(e)
}

/// Parameters that legacy (pre-dynamic-array) Excel evaluates as arrays even in an ordinary
/// formula: nothing inside them is implicitly intersected (`SUMPRODUCT(A1:A3*B1:B3)`,
/// `INDEX((A1:A3=1)*1,0)` and `LOOKUP(2,1/(A1:A3>0),B1:B3)` work without Ctrl+Shift+Enter).
/// `None` stands for every parameter. Unverified against Excel: `AGGREGATE`, the regression
/// functions and `SUMX2MY2` & co. (taken from their array parameter type).
const LEGACY_ARRAY_PARAMS: &[(&str, Option<&[usize]>)] = &[
    ("SUMPRODUCT", None),
    ("INDEX", Some(&[0])),
    ("LOOKUP", Some(&[1, 2])),
    ("AGGREGATE", Some(&[2, 3])),
    ("MMULT", None),
    ("MDETERM", None),
    ("MINVERSE", None),
    ("TRANSPOSE", None),
    ("FREQUENCY", None),
    ("LINEST", Some(&[0, 1])),
    ("LOGEST", Some(&[0, 1])),
    ("TREND", Some(&[0, 1, 2])),
    ("GROWTH", Some(&[0, 1, 2])),
    ("SUMX2MY2", None),
    ("SUMX2PY2", None),
    ("SUMXMY2", None),
];

/// Reference-returning functions: a call that can return a multi-cell range is implicitly
/// intersected where a single value is expected (`@INDEX(A1:B3,0,1)`).
const LEGACY_REF_FUNCS: &[&str] = &["OFFSET", "INDIRECT", "INDEX", "XLOOKUP"];

fn legacy_array_param(name: &str, i: usize) -> bool {
    LEGACY_ARRAY_PARAMS
        .iter()
        .any(|(n, idx)| *n == name && idx.is_none_or(|idx| idx.contains(&i)))
}

fn single(e: Expr) -> Expr {
    Expr::Call {
        name: "SINGLE".into(),
        args: vec![e],
    }
}

/// Whether the range-returning call `e` (`OFFSET`, `INDEX`, ...) can return more than one
/// cell. Unlike [`multi`] (conservative towards yes), `INDEX` with computed indices into a
/// one-dimensional range (`INDEX(A:A,MATCH(..))`) is taken to return one cell: only a
/// literal 0 or omitted index, or a single index into a 2-D range, selects a row or column.
fn may_return_range(e: &Expr) -> bool {
    match e {
        Expr::Call { name, args } if name == "INDEX" => {
            let whole = |a: Option<&Expr>| matches!(a, Some(Expr::Missing) | Some(Expr::Num(0.0)));
            args.first().is_some_and(multi)
                && match args.len() {
                    0 | 1 => true,
                    2 => args.first().is_some_and(two_dimensional) || whole(args.get(1)),
                    _ => whole(args.get(1)) || whole(args.get(2)),
                }
        }
        e => multi(e),
    }
}

/// `e` with the implicit intersection legacy Excel applies made explicit: `SINGLE(x)` (shown
/// as `@x`) wherever a multi-cell reference, a name or a range-returning call reaches a place
/// that takes one value (an operator operand, a scalar parameter, the formula's result).
/// `want` is true in such a place.
fn intersect_into(e: &Expr, want: bool) -> Expr {
    match e {
        Expr::Ref(_) | Expr::Table(_) | Expr::Name(_) | Expr::External(_) => {
            if want && multi(e) {
                single(e.clone())
            } else {
                e.clone()
            }
        }
        // Reference operators build a reference: intersected as a whole.
        Expr::Binary(BinOp::Range | BinOp::Intersect | BinOp::Union, ..) => {
            if want && multi(e) {
                single(e.clone())
            } else {
                e.clone()
            }
        }
        Expr::Binary(op, a, b) => Expr::Binary(
            *op,
            Box::new(intersect_into(a, true)),
            Box::new(intersect_into(b, true)),
        ),
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(intersect_into(x, true))),
        Expr::Percent(x) => Expr::Percent(Box::new(intersect_into(x, true))),
        // Already explicit.
        Expr::Call { name, .. } if name == "SINGLE" => e.clone(),
        Expr::Call { name, args } => {
            let n = name.as_str();
            let args = args
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    if legacy_array_param(n, i) {
                        a.clone()
                    } else if matches!(n, "IF" | "IFS" | "CHOOSE" | "SWITCH" | "IFERROR" | "IFNA") {
                        // Conditions / selectors take one value; the other arguments are
                        // passed through to the caller, which decides.
                        let selector = match n {
                            "IF" | "CHOOSE" | "SWITCH" => i == 0,
                            "IFS" => i % 2 == 0,
                            _ => false,
                        };
                        intersect_into(a, want || selector)
                    } else {
                        intersect_into(a, lifted(n, i))
                    }
                })
                .collect();
            let call = Expr::Call {
                name: name.clone(),
                args,
            };
            if want && LEGACY_REF_FUNCS.contains(&n) && may_return_range(&call) {
                single(call)
            } else {
                call
            }
        }
        // Array constants are arrays in legacy formulas too; lambdas do not occur in them.
        Expr::Array(_) | Expr::Invoke(..) => e.clone(),
        Expr::Num(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Err(_) | Expr::Missing => e.clone(),
    }
}

/// Makes the implicit intersection of an ordinary (legacy, pre-dynamic-array) formula
/// explicit, as Excel 365 does when it opens a file: an `<f>` stored without the
/// dynamic-array flag was written for legacy semantics, where a multi-cell reference given
/// to an operator, to a parameter that takes one value, or returned as the result is reduced
/// to the cell in the formula's row or column (`#VALUE!` when there is none). The result
/// wraps each such operand in `SINGLE` (printed `@` by [`crate::print_display`] and
/// [`crate::print_with_at`]), so evaluating it with dynamic-array semantics gives the
/// legacy result: `SUM(H1:H3*2)` becomes `SUM(@H1:H3*2)`.
///
/// References given to parameters that take ranges (`SUM(H1:H3)`, `COUNTIF(A:A,1)`) are left
/// alone, and so is everything inside parameters that legacy Excel evaluates as arrays
/// (`SUMPRODUCT`, the array of `INDEX`, `LOOKUP`'s vectors, `MMULT`, ...). Array constants
/// are not intersected (legacy formulas compute them element-wise). Names are treated as
/// ranges: `@` before a name of a single value changes nothing.
pub fn implicit_intersection(e: &Expr) -> Expr {
    intersect_into(e, true)
}

/// `e` without any `SINGLE` (`@`) call.
fn strip_single(e: &Expr) -> Expr {
    match e {
        Expr::Call { name, args } if name == "SINGLE" && args.len() == 1 => strip_single(&args[0]),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(strip_single).collect(),
        },
        Expr::Binary(op, a, b) => {
            Expr::Binary(*op, Box::new(strip_single(a)), Box::new(strip_single(b)))
        }
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(strip_single(x))),
        Expr::Percent(x) => Expr::Percent(Box::new(strip_single(x))),
        Expr::Array(rows) => Expr::Array(
            rows.iter()
                .map(|r| r.iter().map(strip_single).collect())
                .collect(),
        ),
        Expr::Invoke(f, args) => Expr::Invoke(
            Box::new(strip_single(f)),
            args.iter().map(strip_single).collect(),
        ),
        _ => e.clone(),
    }
}

fn has_single(e: &Expr) -> bool {
    match e {
        Expr::Call { name, args } => name == "SINGLE" || args.iter().any(has_single),
        Expr::Binary(_, a, b) => has_single(a) || has_single(b),
        Expr::Unary(_, x) | Expr::Percent(x) => has_single(x),
        Expr::Array(rows) => rows.iter().flatten().any(has_single),
        Expr::Invoke(f, args) => has_single(f) || args.iter().any(has_single),
        _ => false,
    }
}

/// The ordinary (legacy) formula that `e` is the explicit form of, as Excel writes it to a
/// file: when `e` has `@` operators and is exactly [`implicit_intersection`] of itself
/// without them, that formula without them; else None (no `@`, or one that legacy
/// semantics would not apply and must be kept). Writing the result as a plain `<f>` keeps
/// the meaning of `e` and round-trips a legacy formula read with [`implicit_intersection`].
pub fn legacy_form(e: &Expr) -> Option<Expr> {
    if !has_single(e) {
        return None;
    }
    let plain = strip_single(e);
    (implicit_intersection(&plain) == *e).then_some(plain)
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
    fn range_returning_functions_need_arrays() {
        assert!(needs("SUM(OFFSET(A1,0,0,3,1)*2)"));
        assert!(needs("SUM(INDIRECT(\"A1:A3\")*2)"));
        assert!(needs("SUM(INDEX(A1:B3,0,1)*2)"));
        assert!(needs("SUM(IF(A1>0,A1:A3)*2)"));
        assert!(needs("SUM(CHOOSE(1,A1:A3)*2)"));
        assert!(needs("SUM(IFERROR(A1:A3,0)*2)"));
        assert!(needs("SUM(IFNA(A1:A3,0)*2)"));
        assert!(needs("SUM(IFS(A1>0,A1:A3)*2)"));
        assert!(needs("SUM(SWITCH(1,1,A1:A3)*2)"));
        assert!(needs("SUM(XLOOKUP(1,A1:A3,B1:C3)*2)"));
        assert!(needs("SUM(LOOKUP(1,A1:A3,B1:B3)*A1:A3)"));
        assert!(needs("SUM(FILTER(A1:A3,A1:A3>1)*2)"));
        assert!(needs("SUM(MYLAMBDA(A1)*2)"));
        assert!(needs("OFFSET(A1,0,0,3,1)"));
        assert!(needs("VLOOKUP(A1:A3,B1:C3,2,FALSE)"));
        assert!(needs("COUNTIF(A1:A3,B1:B3)"));
        assert!(needs("IF(A1:A3>1,1,0)"));
    }

    #[test]
    fn review_false_negatives_need_arrays() {
        // INDEX with one index into a 2-D range returns a row.
        assert!(needs("SUM(INDEX(A1:C3,2)*2)"));
        assert!(needs("SUM(INDEX(A1:C3,2,0)*2)"));
        assert!(!needs("SUM(INDEX(A1:C1,2)*2)"));
        assert!(!needs("INDEX(A1:C3,2,2)*2"));
        // Plain multi-cell criteria ranges of the *IFS functions.
        assert!(needs("SUM(COUNTIFS(A1:A3,D1:D3))"));
        assert!(needs("SUMIFS(B1:B3,A1:A3,D1:D3)"));
        assert!(needs("MAXIFS(B1:B3,A1:A3,D1:D3)"));
        assert!(!needs("SUMIFS(B1:B3,A1:A3,D1)"));
        // Computed arrays given to anything but SUMPRODUCT.
        assert!(needs("SUM(ROW(A1:A3))"));
        assert!(needs("SUM(TRANSPOSE(A1:A3))"));
        assert!(needs("SUM(MMULT(A1:B2,C1:D2))"));
        assert!(needs("SUM(FREQUENCY(A1:A3,B1:B2))"));
        assert!(!needs("SUMPRODUCT(ROW(A1:A3),A1:A3)"));
        // Per-element parameters of the ranking / percentile functions.
        assert!(needs("RANK.EQ(A1:A3,B1:B3)"));
        assert!(needs("RANK.AVG(A1:A3,B1:B3)"));
        assert!(needs("PERCENTILE.INC(B1:B3,A1:A3)"));
        assert!(needs("PERCENTILE.EXC(B1:B3,A1:A3)"));
        assert!(needs("QUARTILE.INC(B1:B3,A1:A3)"));
        assert!(needs("QUARTILE.EXC(B1:B3,A1:A3)"));
        assert!(needs("PERCENTRANK(B1:B3,A1:A3)"));
        assert!(needs("PERCENTRANK.INC(B1:B3,A1:A3)"));
        assert!(needs("PERCENTRANK.EXC(B1:B3,A1:A3)"));
        // A column / row index array.
        assert!(needs("SUM(VLOOKUP(1,A1:C3,{2,3},0))"));
        assert!(needs("SUM(HLOOKUP(1,A1:C3,{2,3},0))"));
        assert!(!needs("VLOOKUP(1,A1:C3,2,0)"));
    }

    #[test]
    fn scalar_formulas_do_not() {
        assert!(!needs("[1]Sheet1!A1*2"));
        assert!(!needs("SUM([1]Sheet1!A1:B2)+A1"));
        assert!(needs("SUM([1]Sheet1!A1:B2*2)"));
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
        assert!(!needs("SUM(IF(A1>0,1,2)*2)"));
        assert!(!needs("INDEX(A1:B3,2,2)*2"));
        assert!(!needs("XLOOKUP(2,A1:A3,B1:B3)"));
        assert!(!needs("NOW()+1"));
        assert!(!needs("SUMIFS(A1:A3,B1:B3,\">1\")"));
        assert!(!needs("S!A1*2"));
        assert!(!needs(
            "Sales[[#This Row],[Qty]]*Sales[[#This Row],[Price]]"
        ));
        assert!(!needs("SUM({1,2,3})"));
    }

    /// The legacy formula `src` with its implicit intersection made explicit, as shown.
    fn at(src: &str) -> String {
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: vec!["S".into()],
        };
        crate::print_with_at(&implicit_intersection(&parse(src, &ctx).unwrap()))
    }

    #[test]
    fn implicit_intersection_marks_scalar_places() {
        // The repro: an operator inside SUM.
        assert_eq!(at("SUM(H1:H3*2)"), "SUM(@H1:H3*2)");
        assert_eq!(at("A1:A3"), "@A1:A3");
        assert_eq!(at("A1:A3*B1:B3"), "@A1:A3*@B1:B3");
        assert_eq!(at("-A1:A3"), "-@A1:A3");
        assert_eq!(at("A1:A3%"), "@A1:A3%");
        assert_eq!(at("ABS(A1:A3)"), "ABS(@A1:A3)");
        assert_eq!(at("SUM(ABS(A1:A3))"), "SUM(ABS(@A1:A3))");
        // Whole columns and rows, names, tables, other sheets.
        assert_eq!(at("A:A*2"), "@A:A*2");
        assert_eq!(at("SUM(A:A)+1:1"), "SUM(A:A)+@1:1");
        assert_eq!(at("Rng*2"), "@Rng*2");
        assert_eq!(at("Sales[Qty]*2"), "@Sales[Qty]*2");
        assert_eq!(
            at("Sales[[#This Row],[Qty]]*2"),
            "Sales[[#This Row],[Qty]]*2"
        );
        assert_eq!(at("S!A1:A3&\"x\""), "@S!A1:A3&\"x\"");
        assert_eq!(at("(A1:A3 A2:B2)*2"), "@A1:A3 A2:B2*2");
        // Nested: conditions and selected values of IF / CHOOSE.
        assert_eq!(at("IF(A1:A3>1,B1:B3,0)"), "IF(@A1:A3>1,@B1:B3,0)");
        assert_eq!(at("SUM(IF(A1>1,B1:B3,0))"), "SUM(IF(A1>1,B1:B3,0))");
        assert_eq!(at("SUM(IF(A1>1,B1:B3*2,0))"), "SUM(IF(A1>1,@B1:B3*2,0))");
        assert_eq!(at("CHOOSE(A1:A3,1,2)"), "CHOOSE(@A1:A3,1,2)");
        assert_eq!(
            at("ROUND(AVERAGE(A1:A3*B1:B3),2)"),
            "ROUND(AVERAGE(@A1:A3*@B1:B3),2)"
        );
        // Range-returning functions where a value is expected.
        assert_eq!(at("INDEX(A1:B3,0,1)"), "@INDEX(A1:B3,0,1)");
        assert_eq!(at("OFFSET(A1,0,0,3,1)*2"), "@OFFSET(A1,0,0,3,1)*2");
        assert_eq!(at("SUM(OFFSET(A1,0,0,3,1))"), "SUM(OFFSET(A1,0,0,3,1))");
        assert_eq!(
            at("INDEX(A1:A3,MATCH(1,B1:B3,0))"),
            "INDEX(A1:A3,MATCH(1,B1:B3,0))"
        );
        assert_eq!(at("INDEX(A1:B3,,2)*2"), "@INDEX(A1:B3,,2)*2");
        assert_eq!(at("INDEX(A1:B3,2)"), "@INDEX(A1:B3,2)");
        // Lookup values and criteria take one value.
        assert_eq!(
            at("VLOOKUP(A1:A3,B1:C3,2,FALSE)"),
            "VLOOKUP(@A1:A3,B1:C3,2,FALSE)"
        );
        assert_eq!(at("COUNTIF(A1:A3,B1:B3)"), "COUNTIF(A1:A3,@B1:B3)");
    }

    #[test]
    fn implicit_intersection_leaves_range_and_array_parameters() {
        for f in [
            "SUM(H1:H3)",
            "SUM(A:A)",
            "SUM(A1:A3,B1:B3)*2",
            "SUM(Rng)",
            "SUM(Sales[Qty])",
            "SUMPRODUCT(A1:A3*B1:B3)",
            "SUMPRODUCT((A1:A3>1)*B1:B3)",
            "INDEX(A1:A3,2)",
            "INDEX(A1:B3,2,2)*2",
            "LOOKUP(2,1/(A1:A3>0),B1:B3)",
            "MATCH(1,A1:A3,0)",
            "VLOOKUP(1,A1:B3,2,FALSE)",
            "COUNTIF(A1:A3,\">1\")",
            "SUMIFS(A1:A3,B1:B3,\">1\")",
            "SUM(MMULT(A1:B2,C1:D2))",
            "ROWS(A1:A3)+COLUMNS(A1:C1)",
            "SUM({1,2,3}*2)",
            "A1+B1",
            "@A1:A3*2",
            "SUM(@A1:A3*2)",
        ] {
            assert_eq!(at(f), f, "{f}");
        }
    }

    fn legacy(src: &str) -> Option<String> {
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: vec!["S".into()],
        };
        legacy_form(&parse(src, &ctx).unwrap()).map(|e| crate::print(&e))
    }

    #[test]
    fn legacy_form_undoes_implicit_intersection() {
        assert_eq!(legacy("SUM(@H1:H3*2)").as_deref(), Some("SUM(H1:H3*2)"));
        assert_eq!(legacy("@A1:A3").as_deref(), Some("A1:A3"));
        assert_eq!(legacy("@Rng*2").as_deref(), Some("Rng*2"));
        // No `@`: nothing to undo.
        assert_eq!(legacy("SUM(H1:H3*2)"), None);
        assert_eq!(legacy("SUM(A1:A3)"), None);
        // An `@` legacy Excel would not apply, or one missing where it would: kept.
        assert_eq!(legacy("SUM(@A1:A3)"), None);
        assert_eq!(legacy("@A1:A3*B1:B3"), None);
        assert_eq!(legacy("SUMPRODUCT(@A1:A3*B1:B3)"), None);
        assert_eq!(legacy("@INDEX(A1:A3,2)"), None);
        // Every legacy formula round-trips.
        for f in [
            "SUM(H1:H3*2)",
            "IF(A1:A3>1,B1:B3,0)",
            "A:A*2",
            "Sales[Qty]*2",
            "@INDEX(A1:B3,0,1)",
        ] {
            let ctx = ParseCtx {
                sheet: SheetId(0),
                sheet_names: vec![],
            };
            let e = parse(f, &ctx).unwrap();
            let shown = implicit_intersection(&e);
            let back = legacy_form(&shown).unwrap_or(shown.clone());
            assert_eq!(implicit_intersection(&back), shown, "{f}");
        }
    }

    #[test]
    fn single_is_one_value() {
        assert!(!needs("SUM(@A1:A3*2)"));
        assert!(!needs("@A1:A3"));
        assert!(!needs("@INDEX(A1:B3,0,1)*2"));
        // `@` of a computed array takes its top-left value; the inside still needs arrays.
        assert!(needs("@(A1:A3*2)"));
    }
}
