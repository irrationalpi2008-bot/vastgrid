//! Information functions: ISBLANK ISNUMBER ISTEXT ISNONTEXT ISLOGICAL ISERROR ISERR ISNA ISREF
//! ISEVEN ISODD ERROR.TYPE TYPE NA N T SHEET SHEETS CELL INFO.
//!
//! Limits of the frozen `EvalCtx` (it knows cell values, the current cell and sheet ids, but no
//! sheet names, sheet count, formulas or formats):
//! - ISFORMULA and FORMULATEXT are not implemented (cell formulas are not visible).
//! - SHEET(reference) is the reference's `SheetId` + 1 and SHEET() the current sheet's; a sheet
//!   name given as text cannot be resolved and yields #N/A. SHEETS(reference) is 1 (there are no
//!   3-D references) and SHEETS() also returns 1 because the sheet count is unknown (unverified).
//! - CELL supports "address", "col", "row", "contents", "type", "filename" ("" like an unsaved
//!   workbook) and "protect" (1: cells are locked by default). "width", "format", "color",
//!   "parentheses" and "prefix" need formats/column widths and return #N/A. Without a reference
//!   Excel uses the most recently changed cell; here "address"/"col"/"row" use the formula's own
//!   cell and "contents"/"type" return #N/A (reading the formula's own cell would be circular).
//!   The address of a cell on another sheet omits the `[Book]Sheet!` prefix (no sheet names).
//! - INFO answers like Excel 365 on Windows: "system" => "pcdos", "osversion" =>
//!   "Windows (64-bit) NT 10.00", "release" => "16.0", "recalc" => "Automatic", "numfile" => 1,
//!   "origin" => "$A:$A$1", "directory" => "" (unverified); the removed memory types => #N/A.
//!
//! The IS* predicates never propagate errors (ISEVEN/ISODD do, as in Excel). Predicates over a
//! multi-cell reference or an array broadcast element-wise via `util::lift`.
//!
//! Notes on choices that are not documented by Microsoft:
//! - `ISBLANK` is TRUE for an empty cell and for a computed empty value; an omitted argument
//!   (`Arg::Missing`) is treated as FALSE because Excel passes it as a missing value, not a blank
//!   cell reference.
//! - `N` and `T` do not broadcast: an array or reference argument yields its top-left element.
use crate::util::{lift, scalar, spec, text, to_int, to_num, to_text, R};
use vg_core::{col_name, Arg, CallCtx, CellRef, ErrorKind, FnFlags, FnSpec, Registry, Value};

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
    r.register(FnSpec {
        file_name: Some("_xlfn.ISFORMULA"),
        flags: FnFlags::ARRAY_NATIVE,
        ..spec("ISFORMULA", 1, 1, isformula)
    });
    r.register(FnSpec {
        file_name: Some("_xlfn.FORMULATEXT"),
        ..spec("FORMULATEXT", 1, 1, formulatext)
    });
    r.register(spec("ISEVEN", 1, 1, iseven));
    r.register(spec("ISODD", 1, 1, isodd));
    r.register(spec("ERROR.TYPE", 1, 1, error_type));
    r.register(spec("TYPE", 1, 1, type_fn));
    r.register(spec("NA", 0, 0, na));
    r.register(spec("N", 1, 1, n_fn));
    r.register(spec("T", 1, 1, t_fn));
    r.register(FnSpec {
        file_name: Some("_xlfn.SHEET"),
        ..spec("SHEET", 0, 1, sheet)
    });
    r.register(FnSpec {
        file_name: Some("_xlfn.SHEETS"),
        ..spec("SHEETS", 0, 1, sheets)
    });
    r.register(spec("CELL", 1, 2, cell_fn));
    r.register(spec("INFO", 1, 1, info));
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
    pred(c, a, |v| matches!(v, Value::Error(vg_core::ErrorKind::NA)))
}

fn isref(_c: &CallCtx<'_>, a: &[Arg]) -> Value {
    Value::Bool(matches!(a[0], Arg::Ref(_)))
}

/// Most cells ISFORMULA reports on at once (a whole column is 1,048,576).
const MAX_FORMULA_CELLS: u64 = 2_000_000;

/// ISFORMULA(reference): TRUE when the cell holds a formula. A multi-cell reference gives an
/// array of the same shape. Anything that is not a reference => #VALUE!.
fn isformula(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let Arg::Ref(sr) = &a[0] else {
        return Value::Error(vg_core::ErrorKind::Value);
    };
    let g = sr.range;
    let at = |row: u64, col: u32| c.ctx.formula_text(sr.sheet, CellRef { row, col }).is_some();
    if g.r0 == g.r1 && g.c0 == g.c1 {
        return Value::Bool(at(g.r0, g.c0));
    }
    let (rows, cols) = (g.r1 - g.r0 + 1, (g.c1 - g.c0 + 1) as u64);
    if rows * cols > MAX_FORMULA_CELLS {
        return Value::Error(vg_core::ErrorKind::Value);
    }
    let mut data = Vec::with_capacity((rows * cols) as usize);
    for row in g.r0..=g.r1 {
        for col in g.c0..=g.c1 {
            data.push(Value::Bool(at(row, col)));
        }
    }
    Value::Array(std::sync::Arc::new(vg_core::ArrayVal {
        rows: rows as u32,
        cols: cols as u32,
        data,
    }))
}

/// FORMULATEXT(reference): the formula of the (top-left) cell with its leading `=`; #N/A when the
/// cell holds no formula, #VALUE! when the argument is not a reference.
fn formulatext(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let Arg::Ref(sr) = &a[0] else {
        return Value::Error(vg_core::ErrorKind::Value);
    };
    let at = CellRef {
        row: sr.range.r0,
        col: sr.range.c0,
    };
    match c.ctx.formula_text(sr.sheet, at) {
        Some(f) => text(format!("={f}")),
        None => Value::Error(vg_core::ErrorKind::NA),
    }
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
            None => Value::Error(vg_core::ErrorKind::NA),
        },
        _ => Value::Error(vg_core::ErrorKind::NA),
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
    Value::Error(vg_core::ErrorKind::NA)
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

fn sheet(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    match a.first() {
        None | Some(Arg::Missing) => Value::Number(f64::from(c.ctx.current().0 .0) + 1.0),
        Some(Arg::Ref(sr)) => Value::Number(f64::from(sr.sheet.0) + 1.0),
        Some(Arg::Val(v)) => match first_val(v) {
            Value::Error(e) => Value::Error(e),
            // Sheet names are not visible through EvalCtx.
            Value::Text(_) => Value::Error(vg_core::ErrorKind::NA),
            _ => Value::Error(vg_core::ErrorKind::Value),
        },
    }
}

fn sheets(_c: &CallCtx<'_>, a: &[Arg]) -> Value {
    match a.first() {
        None | Some(Arg::Missing) | Some(Arg::Ref(_)) => Value::Number(1.0),
        Some(Arg::Val(v)) => match first_val(v) {
            Value::Error(e) => Value::Error(e),
            _ => Value::Error(vg_core::ErrorKind::Ref),
        },
    }
}

fn first_val(v: &Value) -> Value {
    match v {
        Value::Array(a) => a.data.first().cloned().unwrap_or(Value::Empty),
        o => o.clone(),
    }
}

fn cell_fn(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    let kind = match to_text(&scalar(c, &a[0])) {
        Ok(s) => s.to_ascii_lowercase(),
        Err(e) => return Value::Error(e),
    };
    // Top-left cell of the reference, or None when it was omitted.
    let target = match a.get(1) {
        None | Some(Arg::Missing) => None,
        Some(Arg::Ref(sr)) => Some((
            sr.sheet,
            CellRef {
                row: sr.range.r0,
                col: sr.range.c0,
            },
        )),
        Some(Arg::Val(Value::Error(e))) => return Value::Error(*e),
        Some(Arg::Val(_)) => return Value::Error(vg_core::ErrorKind::Value),
    };
    let at = target.map_or(c.ctx.current().1, |t| t.1);
    match kind.as_str() {
        "address" => text(format!("${}${}", col_name(at.col), at.row + 1)),
        "col" => Value::Number(f64::from(at.col) + 1.0),
        "row" => Value::Number(at.row as f64 + 1.0),
        "contents" => match target {
            Some((s, at)) => match c.ctx.value(s, at) {
                Value::Empty => Value::Number(0.0),
                v => v,
            },
            None => Value::Error(vg_core::ErrorKind::NA),
        },
        "type" => match target {
            Some((s, at)) => text(match c.ctx.value(s, at) {
                Value::Empty => "b",
                Value::Text(_) => "l",
                _ => "v",
            }),
            None => Value::Error(vg_core::ErrorKind::NA),
        },
        "filename" => text(""),
        "protect" => Value::Number(1.0),
        "width" | "format" | "color" | "parentheses" | "prefix" => {
            Value::Error(vg_core::ErrorKind::NA)
        }
        _ => Value::Error(vg_core::ErrorKind::Value),
    }
}

fn info(c: &CallCtx<'_>, a: &[Arg]) -> Value {
    lift(c, a, 1, &|v| {
        let kind = match to_text(&v[0]) {
            Ok(s) => s.to_ascii_lowercase(),
            Err(e) => return Value::Error(e),
        };
        match kind.as_str() {
            "directory" => text(""),
            "numfile" => Value::Number(1.0),
            "origin" => text("$A:$A$1"),
            "osversion" => text("Windows (64-bit) NT 10.00"),
            "recalc" => text("Automatic"),
            "release" => text("16.0"),
            "system" => text("pcdos"),
            "memavail" | "memused" | "totmem" => Value::Error(vg_core::ErrorKind::NA),
            _ => Value::Error(vg_core::ErrorKind::Value),
        }
    })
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
    fn isformula_formulatext() {
        let mut m = Mock::new();
        m.set("A1", vn(3.0))
            .set("A2", vn(4.0))
            .formula("A2", "A1+1");
        m.formula("B1", "SUM(A1:A2)");
        // Excel docs: ISFORMULA(reference) is TRUE for a cell holding a formula.
        assert_eq!(m.call("ISFORMULA", &[r("A2")]), TR);
        assert_eq!(m.call("ISFORMULA", &[r("A1")]), FA);
        assert_eq!(
            m.call("ISFORMULA", &[n(1.0)]),
            Value::Error(vg_core::ErrorKind::Value)
        );
        let v = m.call("ISFORMULA", &[r("A1:B2")]);
        let Value::Array(a) = v else { panic!("{v:?}") };
        assert_eq!((a.rows, a.cols), (2, 2));
        assert_eq!(a.data, vec![FA, TR, TR, FA]);
        // Excel docs: FORMULATEXT shows the formula with its leading "=".
        assert_eq!(m.call("FORMULATEXT", &[r("B1")]), vt("=SUM(A1:A2)"));
        assert_eq!(
            m.call("FORMULATEXT", &[r("A1")]),
            Value::Error(vg_core::ErrorKind::NA)
        );
        assert_eq!(m.call("FORMULATEXT", &[r("B1:B3")]), vt("=SUM(A1:A2)"));
        assert_eq!(
            m.call("FORMULATEXT", &[t("x")]),
            Value::Error(vg_core::ErrorKind::Value)
        );
        let Value::Array(col) = m.call("ISFORMULA", &[r("A:A")]) else {
            panic!("whole column")
        };
        assert_eq!((col.rows, col.cols), (1_048_576, 1));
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
    fn sheet_cell_info() {
        use vg_core::{CellRange, SheetId, SheetRange};
        let mut m = Mock::new();
        let on2 = Arg::Ref(SheetRange {
            sheet: SheetId(1),
            range: CellRange {
                r0: 2,
                c0: 1,
                r1: 4,
                c1: 3,
            },
        });
        assert_eq!(m.call("SHEET", &[]), vn(1.0));
        assert_eq!(m.call("SHEET", std::slice::from_ref(&on2)), vn(2.0));
        assert_eq!(m.call("SHEET", &[t("Sheet9")]), ve(NA));
        assert_eq!(m.call("SHEET", &[n(1.0)]), ve(Value));
        assert_eq!(m.call("SHEET", &[e(Ref)]), ve(Ref));
        assert_eq!(m.call("SHEETS", &[]), vn(1.0));
        assert_eq!(m.call("SHEETS", std::slice::from_ref(&on2)), vn(1.0));
        assert_eq!(m.call("SHEETS", &[n(1.0)]), ve(Ref));
        m.set("B3", vt("x")).set("C3", vn(4.0));
        assert_eq!(m.call("CELL", &[t("address"), r("B3:C4")]), vt("$B$3"));
        assert_eq!(m.call("CELL", &[t("Row"), r("B3")]), vn(3.0));
        assert_eq!(m.call("CELL", &[t("col"), on2.clone()]), vn(2.0));
        assert_eq!(m.call("CELL", &[t("contents"), r("B3")]), vt("x"));
        assert_eq!(m.call("CELL", &[t("contents"), r("D9")]), vn(0.0));
        assert_eq!(m.call("CELL", &[t("contents")]), ve(NA));
        assert_eq!(m.call("CELL", &[t("type"), r("B3")]), vt("l"));
        assert_eq!(m.call("CELL", &[t("type"), r("C3")]), vt("v"));
        assert_eq!(m.call("CELL", &[t("type"), r("D3")]), vt("b"));
        assert_eq!(m.call("CELL", &[t("filename"), r("D3")]), vt(""));
        assert_eq!(m.call("CELL", &[t("width"), r("D3")]), ve(NA));
        assert_eq!(m.call("CELL", &[t("nope"), r("D3")]), ve(Value));
        assert_eq!(m.call("CELL", &[t("row"), n(1.0)]), ve(Value));
        // No reference: the formula's own cell (J100 in the mock).
        assert_eq!(m.call("CELL", &[t("address")]), vt("$J$100"));
        assert_eq!(m.call("INFO", &[t("System")]), vt("pcdos"));
        assert_eq!(m.call("INFO", &[t("release")]), vt("16.0"));
        assert_eq!(m.call("INFO", &[t("totmem")]), ve(NA));
        assert_eq!(m.call("INFO", &[t("x")]), ve(Value));
        assert_eq!(m.call("INFO", &[e(Div0)]), ve(Div0));
    }

    #[test]
    fn golden_info() {
        crate::text::golden::run("info.toml");
    }
}
