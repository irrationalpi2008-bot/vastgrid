//! Database functions: DSUM DAVERAGE DCOUNT DCOUNTA DGET DMAX DMIN DPRODUCT DSTDEV DSTDEVP DVAR
//! DVARP, each `Dxxx(database, field, criteria)`.
//!
//! - `database` is a range whose first row holds the column labels; every following row is a
//!   record. `field` is a label (case-insensitive) or a 1-based column number; it may be omitted
//!   only for DCOUNT and DCOUNTA, which then count the matching records.
//! - `criteria` is a range whose first row holds labels and whose following rows are OR'ed;
//!   within a row the non-blank cells are AND'ed. A criteria cell uses the COUNTIF grammar
//!   (`">10"`, `"<>x"`, `"=Apple"`, wildcards) except that plain text without an operator matches
//!   values that *begin* with it, as in Excel's Advanced Filter (`"Ap"` matches "Apple"). Blank
//!   (or empty-text) criteria cells match everything, so a criteria range with an all-blank row,
//!   or with only the label row, matches every record (the latter is unverified).
//! - Computed criteria (a label that is not a database column and a formula evaluated per
//!   record) cannot be supported because criteria cells arrive as values: such a column only
//!   tests the cell's own value, TRUE matching every record and anything else none (unverified).
//! - Records are limited to the rows of the database that can hold data (whole-column ranges
//!   stop at the sheet's used range).
//! - Errors in the selected field propagate for the numeric aggregates (DSUM, DAVERAGE, DMAX, DMIN,
//!   DPRODUCT, DSTDEV*, DVAR*); DCOUNT ignores them and DCOUNTA counts them (unverified).
use crate::try_v;
use crate::util::{eq_text_ci, num, scalar, spec, to_text, Area, CritOp, CritVal, Criteria, R};
use vg_core::{Arg, CallCtx, ErrorKind, FnFlags, FnSpec, Registry, Value};

/// Registers this family.
pub fn register(r: &mut Registry) {
    let d = |name: &'static str, imp| FnSpec {
        flags: FnFlags::ARRAY_NATIVE,
        ..spec(name, 3, 3, imp)
    };
    r.register(d("DSUM", dsum));
    r.register(d("DAVERAGE", daverage));
    r.register(d("DCOUNT", dcount));
    r.register(d("DCOUNTA", dcounta));
    r.register(d("DGET", dget));
    r.register(d("DMAX", dmax));
    r.register(d("DMIN", dmin));
    r.register(d("DPRODUCT", dproduct));
    r.register(d("DSTDEV", dstdev));
    r.register(d("DSTDEVP", dstdevp));
    r.register(d("DVAR", dvar));
    r.register(d("DVARP", dvarp));
}

/// One criteria cell: the database column it tests (None for a label that is not a column) and
/// the condition.
enum Cond {
    Col(u64, Criteria),
    /// Computed criterion: only its constant value is visible.
    Const(bool),
}

/// Parses a criteria cell; None for a blank cell (matches everything).
fn parse_cond(v: &Value) -> Option<Criteria> {
    match v {
        Value::Empty => None,
        Value::Text(s) if s.is_empty() => None,
        Value::Text(s) => {
            let c = Criteria::parse(v);
            let has_op = s.starts_with(['=', '<', '>']);
            match &c.val {
                // Plain text matches values that begin with it.
                CritVal::Text { .. } if !has_op && c.op == CritOp::Eq => {
                    Some(Criteria::parse(&Value::Text(format!("{s}*").into())))
                }
                _ => Some(c),
            }
        }
        other => Some(Criteria::parse(other)),
    }
}

/// Index of the database column labelled `label` (case-insensitive).
fn find_col(db: &Area<'_>, label: &str) -> Option<u64> {
    (0..db.cols()).find(|&c| to_text(&db.get(0, c)).is_ok_and(|h| eq_text_ci(&h, label)))
}

/// Field argument to a 0-based column; None when omitted.
fn field_col(c: &CallCtx<'_>, db: &Area<'_>, a: &Arg) -> R<Option<u64>> {
    if matches!(a, Arg::Missing) {
        return Ok(None);
    }
    match scalar(c, a) {
        Value::Error(e) => Err(e),
        Value::Number(x) => {
            let i = x.trunc();
            if i >= 1.0 && i <= db.cols() as f64 {
                Ok(Some(i as u64 - 1))
            } else {
                Err(ErrorKind::Value)
            }
        }
        Value::Text(s) => find_col(db, &s).map(Some).ok_or(ErrorKind::Value),
        _ => Err(ErrorKind::Value),
    }
}

/// Criteria rows (OR'ed), each a list of AND'ed conditions.
fn criteria_rows(db: &Area<'_>, cr: &Area<'_>) -> Vec<Vec<Cond>> {
    let cols = cr.eff_cols().min(cr.cols());
    let targets: Vec<Option<u64>> = (0..cols)
        .map(|j| match cr.get(0, j) {
            Value::Empty => None,
            v => to_text(&v).ok().and_then(|l| find_col(db, &l)),
        })
        .collect();
    let rows = cr.eff_rows().min(cr.rows());
    (1..rows)
        .map(|i| {
            let mut conds = Vec::new();
            for (j, t) in targets.iter().enumerate() {
                let v = cr.get(i, j as u64);
                let Some(crit) = parse_cond(&v) else {
                    continue;
                };
                conds.push(match t {
                    Some(col) => Cond::Col(*col, crit),
                    None => Cond::Const(matches!(v, Value::Bool(true))),
                });
            }
            conds
        })
        .collect()
}

/// Calls `f(record_row)` for every record matching the criteria. Errors in the database or
/// criteria arguments themselves propagate.
fn for_matches(c: &CallCtx<'_>, a: &[Arg], f: &mut dyn FnMut(&Area<'_>, u64) -> R<()>) -> R<()> {
    for x in [&a[0], &a[2]] {
        match x {
            Arg::Val(Value::Error(e)) => return Err(*e),
            Arg::Val(Value::Array(_)) | Arg::Ref(_) => {}
            _ => return Err(ErrorKind::Value),
        }
    }
    let db = Area::of(c, &a[0]);
    let cr = Area::of(c, &a[2]);
    let rows = criteria_rows(&db, &cr);
    let records = db.eff_rows().min(db.rows());
    for r in 1..records {
        let hit = rows.is_empty()
            || rows.iter().any(|conds| {
                conds.iter().all(|cond| match cond {
                    Cond::Col(col, crit) => crit.matches(&db.get(r, *col)),
                    Cond::Const(b) => *b,
                })
            });
        if hit {
            f(&db, r)?;
        }
    }
    Ok(())
}

/// Field values of the matching records.
fn field_values(c: &CallCtx<'_>, a: &[Arg]) -> R<Vec<Value>> {
    let db = Area::of(c, &a[0]);
    let col = field_col(c, &db, &a[1])?.ok_or(ErrorKind::Value)?;
    let mut out = Vec::new();
    for_matches(c, a, &mut |db, r| {
        out.push(db.get(r, col));
        Ok(())
    })?;
    Ok(out)
}

/// Numbers among the field values of matching records; errors propagate.
fn field_numbers(c: &CallCtx<'_>, a: &[Arg]) -> R<Vec<f64>> {
    let mut out = Vec::new();
    for v in field_values(c, a)? {
        match v {
            Value::Number(x) => out.push(x),
            Value::Error(e) => return Err(e),
            _ => {}
        }
    }
    Ok(out)
}

fn dsum(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(field_numbers(c, a)).iter().sum())
}

fn daverage(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(field_numbers(c, a));
    if v.is_empty() {
        return Value::Error(ErrorKind::Div0);
    }
    num(v.iter().sum::<f64>() / v.len() as f64)
}

/// DCOUNT/DCOUNTA: counts matching records when the field is omitted, else the field cells that
/// satisfy `keep`.
fn count_with(c: &CallCtx<'_>, a: &[Arg], keep: fn(&Value) -> bool) -> Value {
    let db = Area::of(c, &a[0]);
    let col = try_v!(field_col(c, &db, &a[1]));
    let mut n = 0u64;
    try_v!(for_matches(c, a, &mut |db, r| {
        if col.is_none_or(|col| keep(&db.get(r, col))) {
            n += 1;
        }
        Ok(())
    }));
    Value::Number(n as f64)
}

fn dcount(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    count_with(c, a, |v| matches!(v, Value::Number(_)))
}

fn dcounta(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    count_with(c, a, |v| !matches!(v, Value::Empty))
}

fn dget(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let mut v = try_v!(field_values(c, a));
    match v.len() {
        0 => Value::Error(ErrorKind::Value),
        1 => v.pop().unwrap_or(Value::Empty),
        _ => Value::Error(ErrorKind::Num),
    }
}

fn dmax(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(field_numbers(c, a));
    num(v.iter().copied().reduce(f64::max).unwrap_or(0.0))
}

fn dmin(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(field_numbers(c, a));
    num(v.iter().copied().reduce(f64::min).unwrap_or(0.0))
}

fn dproduct(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let v = try_v!(field_numbers(c, a));
    if v.is_empty() {
        return Value::Number(0.0);
    }
    num(v.iter().product())
}

/// Sum of squared deviations and count (two-pass for accuracy).
fn ssd(c: &CallCtx<'_>, a: &[Arg]) -> R<(f64, usize)> {
    let v = field_numbers(c, a)?;
    if v.is_empty() {
        return Ok((0.0, 0));
    }
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    Ok((v.iter().map(|x| (x - mean) * (x - mean)).sum(), v.len()))
}

/// Variance with `ddof` = 1 (sample) or 0 (population).
fn var(c: &CallCtx<'_>, a: &[Arg], ddof: usize) -> R<f64> {
    let (s, n) = ssd(c, a)?;
    if n <= ddof || n == 0 {
        return Err(ErrorKind::Div0);
    }
    Ok(s / (n - ddof) as f64)
}

fn dvar(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(var(c, a, 1)))
}

fn dvarp(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(var(c, a, 0)))
}

fn dstdev(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(var(c, a, 1)).sqrt())
}

fn dstdevp(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    num(try_v!(var(c, a, 0)).sqrt())
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::ErrorKind::{Div0, Num, Value as EV, NA};
    use vg_core::Value;

    /// Microsoft's database-function example: A1:E7 database, A9:F11 criteria.
    fn orchard() -> Mock {
        let mut m = Mock::new();
        m.row(
            "A1",
            vec![
                vt("Tree"),
                vt("Height"),
                vt("Age"),
                vt("Yield"),
                vt("Profit"),
            ],
        );
        m.row(
            "A2",
            vec![vt("Apple"), vn(18.0), vn(20.0), vn(14.0), vn(105.0)],
        );
        m.row(
            "A3",
            vec![vt("Pear"), vn(12.0), vn(12.0), vn(10.0), vn(96.0)],
        );
        m.row(
            "A4",
            vec![vt("Cherry"), vn(13.0), vn(14.0), vn(9.0), vn(105.0)],
        );
        m.row(
            "A5",
            vec![vt("Apple"), vn(14.0), vn(15.0), vn(10.0), vn(75.0)],
        );
        m.row("A6", vec![vt("Pear"), vn(9.0), vn(8.0), vn(8.0), vn(76.8)]);
        m.row("A7", vec![vt("Apple"), vn(8.0), vn(9.0), vn(6.0), vn(45.0)]);
        m.row(
            "A9",
            vec![
                vt("Tree"),
                vt("Height"),
                vt("Age"),
                vt("Yield"),
                vt("Profit"),
                vt("Height"),
            ],
        );
        m.row(
            "A10",
            vec![
                vt("=Apple"),
                vt(">10"),
                Value::Empty,
                Value::Empty,
                Value::Empty,
                vt("<16"),
            ],
        );
        m.row("A11", vec![vt("=Pear")]);
        m
    }

    #[test]
    fn microsoft_example() {
        let m = orchard();
        let db = || r("A1:E7");
        let cr = || r("A9:F11");
        assert_eq!(m.call("DCOUNT", &[db(), t("Age"), r("A9:F10")]), vn(1.0));
        assert_eq!(
            m.call("DCOUNTA", &[db(), t("Profit"), r("A9:F10")]),
            vn(1.0)
        );
        assert_eq!(m.call("DMAX", &[db(), t("Profit"), cr()]), vn(96.0));
        assert_eq!(m.call("DMIN", &[db(), t("Profit"), r("A9:B10")]), vn(75.0));
        assert_eq!(m.call("DSUM", &[db(), t("Profit"), r("A9:A10")]), vn(225.0));
        assert_eq!(m.call("DSUM", &[db(), t("Profit"), cr()]), vn(247.8));
        assert_eq!(m.call("DPRODUCT", &[db(), t("Yield"), cr()]), vn(800.0));
        assert_num(m.call("DAVERAGE", &[db(), t("Yield"), r("A9:B10")]), 12.0);
        assert_num(m.call("DAVERAGE", &[db(), n(3.0), db()]), 13.0);
        assert_num(m.call("DSTDEV", &[db(), t("Yield"), r("A9:A10")]), 4.0);
        assert_num(
            m.call("DSTDEVP", &[db(), t("Yield"), r("A9:A10")]),
            (32.0f64 / 3.0).sqrt(),
        );
        assert_num(m.call("DVAR", &[db(), t("Yield"), r("A9:A10")]), 16.0);
        assert_num(
            m.call("DVARP", &[db(), t("Yield"), r("A9:A10")]),
            32.0 / 3.0,
        );
        assert_eq!(m.call("DGET", &[db(), t("Yield"), r("A9:A10")]), ve(Num));
        assert_eq!(m.call("DGET", &[db(), t("Yield"), cr()]), ve(Num));
    }

    #[test]
    fn fields_and_errors() {
        let mut m = orchard();
        m.row("H1", vec![vt("tree"), vt("Profit")]);
        m.row("H2", vec![vt("Cher"), Value::Empty]);
        m.row("H3", vec![vt("=Plum")]);
        let db = || r("A1:E7");
        // Plain text criteria match by prefix; the label match is case-insensitive.
        assert_eq!(m.call("DGET", &[db(), t("profit"), r("H1:I2")]), vn(105.0));
        assert_eq!(m.call("DGET", &[db(), n(1.0), r("H1:I2")]), vt("Cherry"));
        assert_eq!(m.call("DGET", &[db(), n(1.0), r("H1:H3")]), vt("Cherry"));
        assert_eq!(m.call("DGET", &[db(), t("Tree"), r("H1:H1")]), ve(Num));
        // No match.
        m.set("H2", vt("=Plum"));
        assert_eq!(m.call("DGET", &[db(), n(1.0), r("H1:H2")]), ve(EV));
        assert_eq!(m.call("DAVERAGE", &[db(), n(2.0), r("H1:H2")]), ve(Div0));
        assert_eq!(m.call("DSUM", &[db(), n(2.0), r("H1:H2")]), vn(0.0));
        assert_eq!(m.call("DMAX", &[db(), n(2.0), r("H1:H2")]), vn(0.0));
        assert_eq!(m.call("DVARP", &[db(), n(2.0), r("H1:H2")]), ve(Div0));
        // Bad fields.
        assert_eq!(m.call("DSUM", &[db(), t("Weight"), r("H1:H2")]), ve(EV));
        assert_eq!(m.call("DSUM", &[db(), n(0.0), r("H1:H2")]), ve(EV));
        assert_eq!(m.call("DSUM", &[db(), n(6.0), r("H1:H2")]), ve(EV));
        assert_eq!(m.call("DSUM", &[db(), e(NA), r("H1:H2")]), ve(NA));
        assert_eq!(
            m.call("DSUM", &[db(), vg_core::Arg::Missing, r("H1:H2")]),
            ve(EV)
        );
        assert_eq!(m.call("DSUM", &[n(1.0), n(1.0), r("H1:H2")]), ve(EV));
        assert_eq!(m.call("DSUM", &[e(NA), n(1.0), r("H1:H2")]), ve(NA));
        // Omitted field counts records.
        assert_eq!(
            m.call("DCOUNT", &[db(), vg_core::Arg::Missing, r("A9:A10")]),
            vn(3.0)
        );
        assert_eq!(
            m.call("DCOUNTA", &[db(), vg_core::Arg::Missing, r("A9:A11")]),
            vn(5.0)
        );
        assert_eq!(m.call("DCOUNTA", &[db(), n(1.0), r("A9:A11")]), vn(5.0));
        assert_eq!(m.call("DCOUNT", &[db(), n(1.0), r("A9:A11")]), vn(0.0));
    }

    #[test]
    fn blank_and_computed_criteria() {
        let mut m = orchard();
        // Label row only, and an all-blank criteria row: every record matches.
        assert_eq!(
            m.call("DCOUNT", &[r("A1:E7"), t("Age"), r("A9:A9")]),
            vn(6.0)
        );
        assert_eq!(
            m.call("DCOUNT", &[r("A1:E7"), t("Age"), r("C9:C10")]),
            vn(6.0)
        );
        // A label that is not a column: computed criterion, only TRUE matches.
        m.row("K1", vec![vt("Big")]);
        m.row("K2", vec![Value::Bool(true)]);
        assert_eq!(
            m.call("DCOUNT", &[r("A1:E7"), t("Age"), r("K1:K2")]),
            vn(6.0)
        );
        m.set("K2", Value::Bool(false));
        assert_eq!(
            m.call("DCOUNT", &[r("A1:E7"), t("Age"), r("K1:K2")]),
            vn(0.0)
        );
        // Errors in the field propagate for sums but not for counts.
        m.set("C3", ve(Div0));
        assert_eq!(
            m.call("DSUM", &[r("A1:E7"), t("Age"), r("A9:A9")]),
            ve(Div0)
        );
        assert_eq!(
            m.call("DCOUNT", &[r("A1:E7"), t("Age"), r("A9:A9")]),
            vn(5.0)
        );
        assert_eq!(
            m.call("DCOUNTA", &[r("A1:E7"), t("Age"), r("A9:A9")]),
            vn(6.0)
        );
        // Whole-column database.
        assert_eq!(
            m.call("DSUM", &[r("A:E"), t("Yield"), r("A9:A10")]),
            vn(30.0)
        );
    }

    #[test]
    fn golden_database() {
        crate::text::golden::run("database.toml");
    }
}
