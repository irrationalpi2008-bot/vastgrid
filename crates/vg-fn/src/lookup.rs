//! Lookup and reference functions: VLOOKUP HLOOKUP LOOKUP XLOOKUP XMATCH MATCH INDEX ROW ROWS
//! COLUMN COLUMNS OFFSET INDIRECT ADDRESS TRANSPOSE AREAS.
//!
//! All functions here return values, never references: the evaluator resolves the
//! reference-returning uses of OFFSET, INDIRECT and INDEX (`SUM(OFFSET(..))`, `A1:INDEX(..)`)
//! itself; the versions registered here are used when the result is consumed as a value. A
//! multi-cell result is returned as a `Value::Array`.
//!
//! Matching rules shared by the lookup functions:
//! - Exact match is a linear search, case-insensitive for text, numbers equal at 15 significant
//!   digits, no cross-type matches (number 1 never matches text "1"); wildcards `?` `*` `~`
//!   apply to text lookup values in MATCH 0, VLOOKUP/HLOOKUP FALSE and XLOOKUP/XMATCH mode 2.
//! - Approximate match is Excel's binary search (see [`bsearch_last`]), so unsorted data gives
//!   Excel's (quirky) answers rather than a linear "best" answer.
//! - An empty lookup value is treated as the number 0 (unverified).
//!
//! Whole-column references report their full logical size (ROWS(A:A) = 1048576) but searches
//! only read cells inside the sheet's used range, and a multi-cell result taller than 65,536 rows
//! taken from a reference is truncated to the used range instead of being materialised.
use std::cmp::Ordering;
use std::sync::Arc;

use vg_core::coerce::num_eq15;
use vg_core::{
    col_name, Arg, ArrayVal, CallCtx, CellRange, CellRef, ErrorKind, FnFlags, FnImpl, FnSpec,
    Registry, SheetRange, Value, MAX_COLS_XLSX, MAX_ROWS_XLSX,
};

use crate::try_v;
use crate::util::{
    arg_bool, arg_num, arg_text, cmp_text_ci, eq_text_ci, err, has_wildcards, opt_num, opt_text,
    scalar, text, wildcard_match, Area, R,
};

/// Results taken from a reference with more rows than this are truncated to the used range.
const BIG_ROWS: u64 = 65_536;

const ARR: FnFlags = FnFlags::ARRAY_NATIVE;
const VOL_ARR: FnFlags = FnFlags(FnFlags::VOLATILE.0 | FnFlags::ARRAY_NATIVE.0);

fn reg(
    r: &mut Registry,
    name: &'static str,
    min_args: u8,
    max_args: u8,
    flags: FnFlags,
    file_name: Option<&'static str>,
    imp: FnImpl,
) {
    r.register(FnSpec {
        name,
        min_args,
        max_args,
        flags,
        file_name,
        imp,
    });
}

/// Registers the lookup & reference family.
pub fn register(r: &mut Registry) {
    reg(r, "VLOOKUP", 3, 4, ARR, None, vlookup);
    reg(r, "HLOOKUP", 3, 4, ARR, None, hlookup);
    reg(r, "LOOKUP", 2, 3, ARR, None, lookup);
    reg(r, "XLOOKUP", 3, 6, ARR, Some("_xlfn.XLOOKUP"), xlookup);
    reg(r, "XMATCH", 2, 4, ARR, Some("_xlfn.XMATCH"), xmatch);
    reg(r, "MATCH", 2, 3, ARR, None, match_fn);
    reg(r, "INDEX", 2, 4, ARR, None, index);
    reg(r, "ROW", 0, 1, ARR, None, row);
    reg(r, "ROWS", 1, 1, ARR, None, rows);
    reg(r, "COLUMN", 0, 1, ARR, None, column);
    reg(r, "COLUMNS", 1, 1, ARR, None, columns);
    reg(r, "OFFSET", 3, 5, VOL_ARR, None, offset);
    reg(r, "INDIRECT", 1, 2, VOL_ARR, None, indirect);
    reg(r, "ADDRESS", 2, 5, FnFlags::NONE, None, address);
    reg(r, "TRANSPOSE", 1, 1, ARR, None, transpose);
    reg(r, "AREAS", 1, 1, ARR, None, areas);
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Calls `f` with the lookup value (argument 0). An inline/computed array lookup value is lifted:
/// `f` runs once per element and the results form an array of the same shape; an element whose
/// result is itself an array (XLOOKUP with a 2-D return_array) keeps its top-left value, as
/// Excel does for nested arrays (unverified). A multi-cell *reference* lookup value is
/// implicitly intersected (legacy semantics): this function cannot tell a spilling formula from
/// a legacy one, so lifting `XLOOKUP(D1:D2,..)` in a spilling formula needs the evaluator to pass
/// such references as arrays.
fn lift_first(
    c: &CallCtx<'_>,
    args: &[Arg],
    f: fn(&CallCtx<'_>, &Value, &[Arg]) -> Value,
) -> Value {
    match args.first() {
        Some(Arg::Val(Value::Array(a))) => {
            let data = a
                .data
                .iter()
                .map(|v| match f(c, v, args) {
                    Value::Array(r) => r.data.first().cloned().unwrap_or(Value::Empty),
                    other => other,
                })
                .collect();
            Value::Array(Arc::new(ArrayVal {
                rows: a.rows,
                cols: a.cols,
                data,
            }))
        }
        Some(a) => f(c, &scalar(c, a), args),
        None => err(ErrorKind::Value),
    }
}

/// Normalises a lookup value: errors propagate, Empty becomes 0.
fn norm_lv(v: &Value) -> R<Value> {
    match v {
        Value::Error(e) => Err(*e),
        Value::Empty => Ok(Value::Number(0.0)),
        Value::Array(a) => norm_lv(a.data.first().unwrap_or(&Value::Empty)),
        other => Ok(other.clone()),
    }
}

/// Integer argument (truncated toward zero).
fn arg_int(c: &CallCtx<'_>, a: &Arg) -> R<f64> {
    Ok(arg_num(c, a)?.trunc())
}

/// An error value passed where a range is expected.
fn area_error(a: &Area<'_>) -> Option<ErrorKind> {
    match a {
        Area::Scalar(Value::Error(e)) => Some(*e),
        _ => None,
    }
}

/// Excel's "is this boolean argument TRUE" where an omitted argument (`f(a,b,c,)`) is FALSE.
fn bool_arg_missing_false(c: &CallCtx<'_>, args: &[Arg], i: usize, default: bool) -> R<bool> {
    match args.get(i) {
        None => Ok(default),
        Some(Arg::Missing) => Ok(false),
        Some(a) => arg_bool(c, a),
    }
}

/// Order of `elem` relative to `lv` when both have the same type (number, text, bool);
/// `None` for different types, empties and errors.
fn cmp_same(elem: &Value, lv: &Value) -> Option<Ordering> {
    match (elem, lv) {
        (Value::Number(a), Value::Number(b)) => Some(if num_eq15(*a, *b) {
            Ordering::Equal
        } else {
            a.total_cmp(b)
        }),
        (Value::Text(a), Value::Text(b)) => Some(cmp_text_ci(a, b)),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

/// Exact-match predicate; `wild` enables `?`/`*`/`~` for a text lookup value.
fn exact_pred(lv: &Value, wild: bool) -> Box<dyn Fn(&Value) -> bool + '_> {
    match lv {
        Value::Number(a) => Box::new(move |v| matches!(v, Value::Number(b) if num_eq15(*a, *b))),
        Value::Bool(a) => Box::new(move |v| matches!(v, Value::Bool(b) if a == b)),
        Value::Text(a) if wild && has_wildcards(a) => {
            Box::new(move |v| matches!(v, Value::Text(b) if wildcard_match(a, b)))
        }
        Value::Text(a) => Box::new(move |v| matches!(v, Value::Text(b) if eq_text_ci(a, b))),
        _ => Box::new(|_| false),
    }
}

/// A one-dimensional view (a row or a column) of an [`Area`].
struct Line<'x, 'a> {
    area: &'x Area<'a>,
    /// True when the line runs left to right (index = column).
    horiz: bool,
    /// The fixed row (horizontal) or column (vertical) inside the area.
    fixed: u64,
    /// Logical length.
    n: u64,
}

impl Line<'_, '_> {
    fn get(&self, i: u64) -> Value {
        if self.horiz {
            self.area.get(self.fixed, i)
        } else {
            self.area.get(i, self.fixed)
        }
    }
    /// Number of leading elements that can hold data (later ones are known Empty).
    fn eff(&self) -> u64 {
        let e = if self.horiz {
            self.area.eff_cols()
        } else {
            self.area.eff_rows()
        };
        e.min(self.n)
    }
}

fn vline<'x, 'a>(area: &'x Area<'a>, col: u64) -> Line<'x, 'a> {
    Line {
        area,
        horiz: false,
        fixed: col,
        n: area.rows(),
    }
}

fn hline<'x, 'a>(area: &'x Area<'a>, row: u64) -> Line<'x, 'a> {
    Line {
        area,
        horiz: true,
        fixed: row,
        n: area.cols(),
    }
}

/// The line of a one-dimensional area (single row => horizontal), `None` for 2-D areas.
fn line_1d<'x, 'a>(area: &'x Area<'a>) -> Option<Line<'x, 'a>> {
    if area.rows() == 1 {
        Some(hline(area, 0))
    } else if area.cols() == 1 {
        Some(vline(area, 0))
    } else {
        None
    }
}

/// First index whose element satisfies `pred` (linear). References are read with `scan`, so
/// only non-empty cells are visited (empties never match a normalised lookup value).
fn find_first(c: &CallCtx<'_>, line: &Line<'_, '_>, pred: &dyn Fn(&Value) -> bool) -> Option<u64> {
    if let Area::Ref { sr, used, .. } = line.area {
        let u = (*used)?;
        let range = if line.horiz {
            let r = sr.range.r0 + line.fixed;
            CellRange {
                r0: r,
                r1: r,
                c0: u.c0,
                c1: u.c1,
            }
        } else {
            let col = sr.range.c0 + line.fixed as u32;
            CellRange {
                r0: u.r0,
                r1: u.r1,
                c0: col,
                c1: col,
            }
        };
        let mut found = None;
        c.ctx.scan(
            &SheetRange {
                sheet: sr.sheet,
                range,
            },
            &mut |at, v| {
                if pred(v) {
                    found = Some(if line.horiz {
                        (at.col - sr.range.c0) as u64
                    } else {
                        at.row - sr.range.r0
                    });
                    false
                } else {
                    true
                }
            },
        );
        return found;
    }
    (0..line.eff()).find(|&i| pred(&line.get(i)))
}

/// Last index whose element satisfies `pred` (linear, searching last-to-first).
fn find_last(line: &Line<'_, '_>, pred: &dyn Fn(&Value) -> bool) -> Option<u64> {
    (0..line.eff()).rev().find(|&i| pred(&line.get(i)))
}

/// Nearest index `m` in `lo..=mid` (searching down from `mid`) whose element has the lookup
/// value's type, with its ordering relative to the lookup value.
fn comparable_at(line: &Line<'_, '_>, lv: &Value, lo: i64, mid: i64) -> Option<(i64, Ordering)> {
    let mut m = mid;
    while m >= lo {
        if let Some(o) = cmp_same(&line.get(m as u64), lv) {
            return Some((m, o));
        }
        m -= 1;
    }
    None
}

/// Excel's approximate-match binary search, returning the LAST index whose element `keep`s.
///
/// The algorithm (identical for MATCH 1/-1, VLOOKUP/HLOOKUP TRUE, LOOKUP and XLOOKUP binary
/// modes; `keep` is "element <= value" for ascending data, "element >= value" for MATCH -1):
///
/// ```text
/// lo = 0; hi = n - 1; candidate = none
/// while lo <= hi:
///     mid = (lo + hi) / 2
///     m = nearest index in lo..=mid, scanning down from mid, whose element has the lookup
///         value's type (empty cells, errors and other types are skipped)
///     if no such m:            lo = mid + 1          (nothing comparable in the lower half)
///     else if keep(elem[m]):   candidate = m; lo = mid + 1
///     else:                    hi = m - 1
/// return candidate
/// ```
///
/// Equal elements move `lo` right, so duplicates resolve to the last one, and unsorted data
/// gives the same "wrong" answers Excel gives. `n` is bounded by the used range.
fn bsearch_last(line: &Line<'_, '_>, lv: &Value, keep: fn(Ordering) -> bool) -> Option<u64> {
    let (mut lo, mut hi) = (0i64, line.eff() as i64 - 1);
    let mut cand = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        match comparable_at(line, lv, lo, mid) {
            None => lo = mid + 1,
            Some((m, o)) if keep(o) => {
                cand = Some(m as u64);
                lo = mid + 1;
            }
            Some((m, _)) => hi = m - 1,
        }
    }
    cand
}

/// Mirror of [`bsearch_last`]: the FIRST index whose element satisfies `take` (data where `take`
/// is false then true), used by XLOOKUP's binary modes. Non-comparable elements are skipped the
/// same way.
fn bsearch_first(line: &Line<'_, '_>, lv: &Value, take: fn(Ordering) -> bool) -> Option<u64> {
    let (mut lo, mut hi) = (0i64, line.eff() as i64 - 1);
    let mut cand = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        match comparable_at(line, lv, lo, mid) {
            None => lo = mid + 1,
            Some((m, o)) if take(o) => {
                cand = Some(m as u64);
                hi = m - 1;
            }
            Some(_) => lo = mid + 1,
        }
    }
    cand
}

fn le(o: Ordering) -> bool {
    o != Ordering::Greater
}
fn ge(o: Ordering) -> bool {
    o != Ordering::Less
}

/// Materialises a block of an area. A 1x1 block is returned as a scalar. Blocks taller than
/// [`BIG_ROWS`] taken from a reference are truncated to the used range.
fn block(area: &Area<'_>, r0: u64, nr: u64, c0: u64, nc: u64) -> Value {
    let nr = if area.is_ref() && nr > BIG_ROWS {
        nr.min(area.eff_rows().saturating_sub(r0).max(1))
    } else {
        nr
    };
    if nr == 1 && nc == 1 {
        return area.get(r0, c0);
    }
    let mut data = Vec::with_capacity((nr * nc) as usize);
    for r in 0..nr {
        for col in 0..nc {
            data.push(area.get(r0 + r, c0 + col));
        }
    }
    Value::Array(Arc::new(ArrayVal {
        rows: nr as u32,
        cols: nc as u32,
        data,
    }))
}

/// Value of a reference: the cell for a single cell, else the (possibly truncated) block.
fn range_value(c: &CallCtx<'_>, sr: SheetRange) -> Value {
    let arg = Arg::Ref(sr);
    let a = Area::of(c, &arg);
    block(&a, 0, a.rows(), 0, a.cols())
}

/// Value of an argument as a whole (references read, arrays kept).
fn arg_value(c: &CallCtx<'_>, a: &Arg) -> Value {
    match a {
        Arg::Ref(sr) => range_value(c, *sr),
        Arg::Val(v) => v.clone(),
        Arg::Missing => Value::Empty,
    }
}

// ---------------------------------------------------------------------------------------------
// VLOOKUP / HLOOKUP / MATCH / LOOKUP
// ---------------------------------------------------------------------------------------------

fn vlookup(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, |c, lv, args| vh_lookup(c, lv, args, false))
}

fn hlookup(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, |c, lv, args| vh_lookup(c, lv, args, true))
}

/// VLOOKUP (`horiz` false) and HLOOKUP (`horiz` true).
fn vh_lookup(c: &CallCtx<'_>, lv: &Value, args: &[Arg], horiz: bool) -> Value {
    let lv = try_v!(norm_lv(lv));
    let table = Area::of(c, &args[1]);
    if let Some(e) = area_error(&table) {
        return err(e);
    }
    let k = try_v!(arg_int(c, &args[2]));
    let approx = try_v!(bool_arg_missing_false(c, args, 3, true));
    let dim = if horiz { table.rows() } else { table.cols() };
    if k < 1.0 {
        return err(ErrorKind::Value);
    }
    if k > dim as f64 {
        return err(ErrorKind::Ref);
    }
    let k = k as u64 - 1;
    let line = if horiz {
        hline(&table, 0)
    } else {
        vline(&table, 0)
    };
    let found = if approx {
        bsearch_last(&line, &lv, le)
    } else {
        find_first(c, &line, &*exact_pred(&lv, true))
    };
    match found {
        Some(i) if horiz => table.get(k, i),
        Some(i) => table.get(i, k),
        None => err(ErrorKind::NA),
    }
}

fn match_fn(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, match_one)
}

fn match_one(c: &CallCtx<'_>, lv: &Value, args: &[Arg]) -> Value {
    let lv = try_v!(norm_lv(lv));
    let mt = match args.get(2) {
        None => 1.0,
        Some(Arg::Missing) => 0.0,
        Some(a) => try_v!(arg_num(c, a)),
    };
    let area = Area::of(c, &args[1]);
    if let Some(e) = area_error(&area) {
        return err(e);
    }
    let Some(line) = line_1d(&area) else {
        return err(ErrorKind::NA);
    };
    let found = if mt == 0.0 {
        find_first(c, &line, &*exact_pred(&lv, true))
    } else if mt > 0.0 {
        bsearch_last(&line, &lv, le)
    } else {
        bsearch_last(&line, &lv, ge)
    };
    match found {
        Some(i) => Value::Number((i + 1) as f64),
        None => err(ErrorKind::NA),
    }
}

fn lookup(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, lookup_one)
}

/// LOOKUP: vector form (3 args) and array form (2 args), always approximate (binary search).
fn lookup_one(c: &CallCtx<'_>, lv: &Value, args: &[Arg]) -> Value {
    let lv = try_v!(norm_lv(lv));
    let la = Area::of(c, &args[1]);
    if let Some(e) = area_error(&la) {
        return err(e);
    }
    // Wider than tall: search the first row; otherwise the first column.
    let horiz = la.cols() > la.rows();
    let line = if horiz { hline(&la, 0) } else { vline(&la, 0) };
    let Some(i) = bsearch_last(&line, &lv, le) else {
        return err(ErrorKind::NA);
    };
    match args.get(2) {
        None | Some(Arg::Missing) => {
            // Array form: result from the last row / column.
            if horiz {
                la.get(la.rows() - 1, i)
            } else {
                la.get(i, la.cols() - 1)
            }
        }
        Some(Arg::Ref(sr)) => {
            // A reference result vector is extended past its end in its own direction (or the
            // lookup vector's direction when it is a single cell), like Excel (unverified).
            let rr = sr.range;
            let res_horiz = if rr.rows() == 1 && rr.cols() > 1 {
                true
            } else if rr.cols() == 1 && rr.rows() > 1 {
                false
            } else {
                horiz
            };
            let (row, col) = if res_horiz {
                (rr.r0, rr.c0 as u64 + i)
            } else {
                (rr.r0 + i, rr.c0 as u64)
            };
            if row >= MAX_ROWS_XLSX || col >= MAX_COLS_XLSX as u64 {
                return err(ErrorKind::Ref);
            }
            c.ctx.value(
                sr.sheet,
                CellRef {
                    row,
                    col: col as u32,
                },
            )
        }
        Some(a) => {
            let ra = Area::of(c, a);
            if let Some(e) = area_error(&ra) {
                return err(e);
            }
            let res_horiz = if ra.rows() == 1 && ra.cols() > 1 {
                true
            } else if ra.cols() == 1 && ra.rows() > 1 {
                false
            } else {
                horiz
            };
            let (len, v) = if res_horiz {
                (ra.cols(), ra.get(0, i))
            } else {
                (ra.rows(), ra.get(i, 0))
            };
            if i < len {
                v
            } else {
                err(ErrorKind::NA)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// XLOOKUP / XMATCH
// ---------------------------------------------------------------------------------------------

/// Validated match_mode (0, -1, 1, 2) and search_mode (1, -1, 2, -2) arguments.
fn x_modes(c: &CallCtx<'_>, args: &[Arg], mi: usize, si: usize) -> R<(i8, i8)> {
    let mm = opt_num(c, args, mi, 0.0)?.trunc();
    let sm = opt_num(c, args, si, 1.0)?.trunc();
    let small = |x: f64| (-2.0..=2.0).contains(&x).then_some(x as i8);
    let mm = match small(mm) {
        Some(m @ (-1..=2)) => m,
        _ => return Err(ErrorKind::Value),
    };
    let sm = match small(sm) {
        Some(m @ (-2 | -1 | 1 | 2)) => m,
        _ => return Err(ErrorKind::Value),
    };
    Ok((mm, sm))
}

/// Linear "exact or next smaller/larger" search in the given direction: an exact match wins
/// immediately; otherwise the best (largest smaller / smallest larger) element, the first one
/// met in search order on ties.
fn linear_approx(line: &Line<'_, '_>, lv: &Value, mm: i8, rev: bool) -> Option<u64> {
    let n = line.eff();
    let mut best: Option<(u64, Value)> = None;
    for k in 0..n {
        let i = if rev { n - 1 - k } else { k };
        let v = line.get(i);
        let Some(o) = cmp_same(&v, lv) else {
            continue;
        };
        if o == Ordering::Equal {
            return Some(i);
        }
        let wanted = if mm < 0 {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        if o != wanted {
            continue;
        }
        let better = match &best {
            None => true,
            Some((_, b)) => {
                cmp_same(&v, b)
                    == Some(if mm < 0 {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    })
            }
        };
        if better {
            best = Some((i, v));
        }
    }
    best.map(|(i, _)| i)
}

/// XLOOKUP/XMATCH search with all match_mode / search_mode combinations.
fn x_search(c: &CallCtx<'_>, line: &Line<'_, '_>, lv: &Value, mm: i8, sm: i8) -> R<Option<u64>> {
    let is_eq = |i: Option<u64>| i.filter(|&i| cmp_same(&line.get(i), lv) == Some(Ordering::Equal));
    Ok(match (sm, mm) {
        (1, 0) => find_first(c, line, &*exact_pred(lv, false)),
        (1, 2) => find_first(c, line, &*exact_pred(lv, true)),
        (-1, 0) => find_last(line, &*exact_pred(lv, false)),
        (-1, 2) => find_last(line, &*exact_pred(lv, true)),
        (1, _) => linear_approx(line, lv, mm, false),
        (-1, _) => linear_approx(line, lv, mm, true),
        // Wildcards cannot be combined with a binary search (unverified error).
        (_, 2) => return Err(ErrorKind::Value),
        // Ascending binary search.
        (2, 0) => is_eq(bsearch_first(line, lv, ge)),
        (2, 1) => bsearch_first(line, lv, ge),
        (2, _) => bsearch_last(line, lv, le),
        // Descending binary search.
        (_, 0) => is_eq(bsearch_first(line, lv, le)),
        (_, -1) => bsearch_first(line, lv, le),
        (_, _) => bsearch_last(line, lv, ge),
    })
}

fn xlookup(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, xlookup_one)
}

fn xlookup_one(c: &CallCtx<'_>, lv: &Value, args: &[Arg]) -> Value {
    let lv = try_v!(norm_lv(lv));
    let la = Area::of(c, &args[1]);
    if let Some(e) = area_error(&la) {
        return err(e);
    }
    let ra = Area::of(c, &args[2]);
    if let Some(e) = area_error(&ra) {
        return err(e);
    }
    let (mm, sm) = try_v!(x_modes(c, args, 4, 5));
    let horiz = if la.cols() == 1 && ra.rows() == la.rows() {
        false
    } else if la.rows() == 1 && ra.cols() == la.cols() {
        true
    } else {
        return err(ErrorKind::Value);
    };
    let line = if horiz { hline(&la, 0) } else { vline(&la, 0) };
    match try_v!(x_search(c, &line, &lv, mm, sm)) {
        Some(i) if horiz => block(&ra, 0, ra.rows(), i, 1),
        Some(i) => block(&ra, i, 1, 0, ra.cols()),
        None => match args.get(3) {
            None | Some(Arg::Missing) => err(ErrorKind::NA),
            Some(a) => arg_value(c, a),
        },
    }
}

fn xmatch(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    lift_first(c, args, xmatch_one)
}

fn xmatch_one(c: &CallCtx<'_>, lv: &Value, args: &[Arg]) -> Value {
    let lv = try_v!(norm_lv(lv));
    let la = Area::of(c, &args[1]);
    if let Some(e) = area_error(&la) {
        return err(e);
    }
    let (mm, sm) = try_v!(x_modes(c, args, 2, 3));
    let Some(line) = line_1d(&la) else {
        return err(ErrorKind::Value);
    };
    match try_v!(x_search(c, &line, &lv, mm, sm)) {
        Some(i) => Value::Number((i + 1) as f64),
        None => err(ErrorKind::NA),
    }
}

// ---------------------------------------------------------------------------------------------
// INDEX / ROW / COLUMN / ROWS / COLUMNS / AREAS / TRANSPOSE
// ---------------------------------------------------------------------------------------------

fn index(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let area = Area::of(c, &args[0]);
    if let Some(e) = area_error(&area) {
        return err(e);
    }
    let rn = try_v!(arg_int(c, &args[1]));
    let has_col = matches!(args.get(2), Some(a) if !matches!(a, Arg::Missing));
    let cn = try_v!(opt_num(c, args, 2, 0.0)).trunc();
    if let Some(a) = args.get(3) {
        if !matches!(a, Arg::Missing) {
            let an = try_v!(arg_int(c, a));
            if an < 1.0 {
                return err(ErrorKind::Value);
            }
            if an != 1.0 {
                return err(ErrorKind::Ref);
            }
        }
    }
    if rn < 0.0 || cn < 0.0 {
        return err(ErrorKind::Value);
    }
    let (rows, cols) = (area.rows(), area.cols());
    // A single row or column accepts one index for either orientation.
    let (r, k) = if has_col {
        (rn, cn)
    } else if rows == 1 && cols > 1 {
        (if rn == 0.0 { 0.0 } else { 1.0 }, rn)
    } else if cols == 1 {
        (rn, 1.0)
    } else {
        (rn, 0.0)
    };
    if r > rows as f64 || k > cols as f64 {
        return err(ErrorKind::Ref);
    }
    let (r, k) = (r as u64, k as u64);
    match (r, k) {
        (0, 0) => block(&area, 0, rows, 0, cols),
        (0, k) => block(&area, 0, rows, k - 1, 1),
        (r, 0) => block(&area, r - 1, 1, 0, cols),
        (r, k) => area.get(r - 1, k - 1),
    }
}

/// Rows (`rows` true) or columns of a reference as a 1-based array (vertical for rows).
fn row_col(c: &CallCtx<'_>, args: &[Arg], rows: bool) -> Value {
    match args.first() {
        None | Some(Arg::Missing) => {
            let (_, cur) = c.ctx.current();
            Value::Number(if rows {
                cur.row as f64 + 1.0
            } else {
                cur.col as f64 + 1.0
            })
        }
        Some(Arg::Ref(sr)) => {
            let r = sr.range;
            let (start, mut n) = if rows {
                (r.r0, r.rows())
            } else {
                (r.c0 as u64, r.cols() as u64)
            };
            if n > BIG_ROWS {
                let used = c.ctx.used_range(sr.sheet);
                n = n.min((used.r1 + 1).saturating_sub(start).max(1));
            }
            if n == 1 {
                return Value::Number(start as f64 + 1.0);
            }
            let data = (0..n).map(|i| Value::Number((start + i) as f64 + 1.0));
            let (rr, cc) = if rows { (n as u32, 1) } else { (1, n as u32) };
            Value::Array(Arc::new(ArrayVal {
                rows: rr,
                cols: cc,
                data: data.collect(),
            }))
        }
        Some(Arg::Val(Value::Error(e))) => err(*e),
        Some(Arg::Val(_)) => err(ErrorKind::Value),
    }
}

fn row(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    row_col(c, args, true)
}

fn column(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    row_col(c, args, false)
}

fn dims(c: &CallCtx<'_>, a: &Arg) -> R<(u64, u64)> {
    match a {
        Arg::Val(Value::Error(e)) => Err(*e),
        Arg::Missing => Err(ErrorKind::Value),
        _ => {
            let ar = Area::of(c, a);
            Ok((ar.rows(), ar.cols()))
        }
    }
}

fn rows(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    Value::Number(try_v!(dims(c, &args[0])).0 as f64)
}

fn columns(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    Value::Number(try_v!(dims(c, &args[0])).1 as f64)
}

fn areas(_c: &CallCtx<'_>, args: &[Arg]) -> Value {
    match &args[0] {
        Arg::Ref(_) => Value::Number(1.0),
        Arg::Val(Value::Error(e)) => err(*e),
        _ => err(ErrorKind::Value),
    }
}

fn transpose(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let v = match &args[0] {
        Arg::Missing => return err(ErrorKind::Value),
        a => arg_value(c, a),
    };
    match v {
        Value::Array(a) => {
            let (rows, cols) = (a.rows as usize, a.cols as usize);
            let mut data = Vec::with_capacity(rows * cols);
            for j in 0..cols {
                for i in 0..rows {
                    data.push(a.data.get(i * cols + j).cloned().unwrap_or(Value::Empty));
                }
            }
            Value::Array(Arc::new(ArrayVal {
                rows: a.cols,
                cols: a.rows,
                data,
            }))
        }
        other => other,
    }
}

// ---------------------------------------------------------------------------------------------
// OFFSET / INDIRECT / ADDRESS
// ---------------------------------------------------------------------------------------------

/// Builds an in-grid range from signed coordinates, `None` when any edge is off the grid.
fn grid_range(r0: i64, c0: i64, r1: i64, c1: i64) -> Option<CellRange> {
    let max_r = MAX_ROWS_XLSX as i64 - 1;
    let max_c = MAX_COLS_XLSX as i64 - 1;
    let ok = |x: i64, m: i64| (0..=m).contains(&x);
    (ok(r0, max_r) && ok(r1, max_r) && ok(c0, max_c) && ok(c1, max_c)).then(|| CellRange {
        r0: r0.min(r1) as u64,
        r1: r0.max(r1) as u64,
        c0: c0.min(c1) as u32,
        c1: c0.max(c1) as u32,
    })
}

/// OFFSET(reference, rows, cols, [height], [width]): the value of the shifted block.
/// Negative heights/widths extend up/left from the shifted corner.
fn offset(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let sr = match &args[0] {
        Arg::Ref(sr) => *sr,
        Arg::Val(Value::Error(e)) => return err(*e),
        _ => return err(ErrorKind::Value),
    };
    let dr = try_v!(arg_int(c, &args[1]));
    let dc = try_v!(arg_int(c, &args[2]));
    let h = try_v!(opt_num(c, args, 3, sr.range.rows() as f64)).trunc();
    let w = try_v!(opt_num(c, args, 4, sr.range.cols() as f64)).trunc();
    if h == 0.0 || w == 0.0 || dr.abs() > 1e7 || dc.abs() > 1e7 || h.abs() > 1e7 || w.abs() > 1e7 {
        return err(ErrorKind::Ref);
    }
    let (dr, dc, h, w) = (dr as i64, dc as i64, h as i64, w as i64);
    let r0 = sr.range.r0 as i64 + dr;
    let c0 = sr.range.c0 as i64 + dc;
    let r1 = if h > 0 { r0 + h - 1 } else { r0 + h + 1 };
    let c1 = if w > 0 { c0 + w - 1 } else { c0 + w + 1 };
    match grid_range(r0, c0, r1, c1) {
        Some(range) => range_value(
            c,
            SheetRange {
                sheet: sr.sheet,
                range,
            },
        ),
        None => err(ErrorKind::Ref),
    }
}

/// One side of a parsed reference text.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Cell(i64, i64),
    Row(i64),
    Col(i64),
}

/// Strict A1 part: `[$]letters[$]digits`, `[$]letters` or `[$]digits` (0-based result).
fn parse_a1_part(s: &str) -> Option<Part> {
    let b = s.as_bytes();
    let mut i = 0;
    if b.get(i) == Some(&b'$') {
        i += 1;
    }
    let ls = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let letters = &s[ls..i];
    if letters.len() > 3 {
        return None;
    }
    if !letters.is_empty() && b.get(i) == Some(&b'$') {
        i += 1;
    }
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let digits = &s[ds..i];
    if i != b.len() || digits.len() > 7 {
        return None;
    }
    let col = if letters.is_empty() {
        None
    } else {
        Some(vg_core::parse_col_name(letters)? as i64)
    };
    let row = if digits.is_empty() {
        None
    } else {
        let r: i64 = digits.parse().ok()?;
        if r < 1 {
            return None;
        }
        Some(r - 1)
    };
    match (row, col) {
        (Some(r), Some(c)) => Some(Part::Cell(r, c)),
        (Some(r), None) if !s.ends_with('$') => Some(Part::Row(r)),
        (None, Some(c)) => Some(Part::Col(c)),
        _ => None,
    }
}

/// R1C1 coordinate after `R` or `C`: absolute `n` (1-based), relative `[±n]`, or nothing
/// (the current row/column). Returns the 0-based coordinate and the rest of the text.
fn parse_r1c1_coord(s: &str, cur: i64) -> Option<(i64, &str)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let n: i64 = rest[..end].parse().ok()?;
        return Some((cur + n, &rest[end + 1..]));
    }
    let end = s.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(s.len());
    if end == 0 {
        return Some((cur, s));
    }
    if end > 7 {
        return None;
    }
    let n: i64 = s[..end].parse().ok()?;
    if n < 1 {
        return None;
    }
    Some((n - 1, &s[end..]))
}

/// R1C1 part: `RnCm`, `R[n]C[m]`, `RC`, `Rn` (whole row), `Cm` (whole column).
fn parse_r1c1_part(s: &str, cur: CellRef) -> Option<Part> {
    let up = s.to_ascii_uppercase();
    let (cr, cc) = (cur.row as i64, cur.col as i64);
    if let Some(rest) = up.strip_prefix('R') {
        let (r, rest) = parse_r1c1_coord(rest, cr)?;
        if rest.is_empty() {
            return Some(Part::Row(r));
        }
        let rest = rest.strip_prefix('C')?;
        let (c, rest) = parse_r1c1_coord(rest, cc)?;
        return rest.is_empty().then_some(Part::Cell(r, c));
    }
    let rest = up.strip_prefix('C')?;
    let (c, rest) = parse_r1c1_coord(rest, cc)?;
    rest.is_empty().then_some(Part::Col(c))
}

/// Parses INDIRECT's reference text into an in-grid range of the current sheet.
fn parse_ref_text(s: &str, a1: bool, cur: CellRef) -> Option<CellRange> {
    let s = s.trim();
    if s.is_empty() || s.contains('!') {
        return None;
    }
    let mut it = s.splitn(2, ':');
    let first = it.next()?;
    let second = it.next();
    let part = |p: &str| {
        if a1 {
            parse_a1_part(p)
        } else {
            parse_r1c1_part(p, cur)
        }
    };
    let p0 = part(first)?;
    let p1 = match second {
        Some(t) => part(t)?,
        None => {
            // A lone row/column is only valid in R1C1 ("R2", "C3").
            if a1 && !matches!(p0, Part::Cell(..)) {
                return None;
            }
            p0
        }
    };
    let max_r = MAX_ROWS_XLSX as i64 - 1;
    let max_c = MAX_COLS_XLSX as i64 - 1;
    match (p0, p1) {
        (Part::Cell(r0, c0), Part::Cell(r1, c1)) => grid_range(r0, c0, r1, c1),
        (Part::Row(r0), Part::Row(r1)) => grid_range(r0, 0, r1, max_c),
        (Part::Col(c0), Part::Col(c1)) => grid_range(0, c0, max_r, c1),
        _ => None,
    }
}

/// INDIRECT(ref_text, [a1]): resolves A1 or R1C1 text on the current sheet. Sheet-qualified
/// text ("Sheet2!A1") cannot be resolved through `EvalCtx` and gives #REF!, as does any invalid
/// text; the evaluator handles INDIRECT used as a reference itself.
fn indirect(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let s = try_v!(arg_text(c, &args[0]));
    let a1 = try_v!(bool_arg_missing_false(c, args, 1, true));
    let (sheet, cur) = c.ctx.current();
    match parse_ref_text(&s, a1, cur) {
        Some(range) => range_value(c, SheetRange { sheet, range }),
        None => err(ErrorKind::Ref),
    }
}

/// True when a sheet name must be quoted in a reference ('My Sheet'!A1).
fn needs_quotes(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with(|ch: char| ch.is_ascii_digit())
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.')
    {
        return true;
    }
    // Names that read as a cell reference (A1 or R1C1 style) are quoted too.
    if matches!(parse_a1_part(name), Some(Part::Cell(r, c)) if r < MAX_ROWS_XLSX as i64 && c < MAX_COLS_XLSX as i64)
    {
        return true;
    }
    parse_r1c1_part(name, CellRef { row: 0, col: 0 }).is_some()
}

/// ADDRESS(row, column, [abs_num], [a1], [sheet_text]).
fn address(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    let r = try_v!(arg_int(c, &args[0]));
    let col = try_v!(arg_int(c, &args[1]));
    let abs = try_v!(opt_num(c, args, 2, 1.0)).trunc();
    let a1 = try_v!(bool_arg_missing_false(c, args, 3, true));
    let sheet = match args.get(4) {
        None | Some(Arg::Missing) => None,
        Some(_) => Some(try_v!(opt_text(c, args, 4, ""))),
    };
    if !(1.0..=MAX_ROWS_XLSX as f64).contains(&r)
        || !(1.0..=MAX_COLS_XLSX as f64).contains(&col)
        || !(1.0..=4.0).contains(&abs)
    {
        return err(ErrorKind::Value);
    }
    let (r, col, abs) = (r as u64, col as u32, abs as u8);
    let row_abs = abs == 1 || abs == 2;
    let col_abs = abs == 1 || abs == 3;
    let addr = if a1 {
        format!(
            "{}{}{}{}",
            if col_abs { "$" } else { "" },
            col_name(col - 1),
            if row_abs { "$" } else { "" },
            r
        )
    } else {
        let rs = if row_abs {
            format!("R{r}")
        } else {
            format!("R[{r}]")
        };
        let cs = if col_abs {
            format!("C{col}")
        } else {
            format!("C[{col}]")
        };
        format!("{rs}{cs}")
    };
    match sheet {
        None => text(addr),
        Some(s) if needs_quotes(&s) => text(format!("'{}'!{addr}", s.replace('\'', "''"))),
        Some(s) => text(format!("{s}!{addr}")),
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::{Arg, ErrorKind, SheetId, Value};

    fn top_left(v: Value) -> Value {
        match v {
            Value::Array(a) => a.data[0].clone(),
            v => v,
        }
    }

    fn shape(v: &Value) -> (u32, u32) {
        match v {
            Value::Array(a) => (a.rows, a.cols),
            _ => (1, 1),
        }
    }

    fn nums(v: &Value) -> Vec<f64> {
        match v {
            Value::Array(a) => a
                .data
                .iter()
                .map(|x| match x {
                    Value::Number(n) => *n,
                    _ => f64::NAN,
                })
                .collect(),
            Value::Number(n) => vec![*n],
            _ => vec![],
        }
    }

    /// Microsoft's VLOOKUP example (density / viscosity / temperature) in A2:C10.
    fn density() -> Mock {
        let mut m = Mock::new();
        m.col(
            "A2",
            [0.457, 0.525, 0.606, 0.675, 0.746, 0.835, 0.946, 1.09, 1.29]
                .iter()
                .map(|x| vn(*x))
                .collect(),
        );
        m.col(
            "B2",
            [3.55, 3.25, 2.93, 2.75, 2.57, 2.38, 2.17, 1.95, 1.71]
                .iter()
                .map(|x| vn(*x))
                .collect(),
        );
        m.col(
            "C2",
            [500., 400., 300., 250., 200., 150., 100., 50., 0.]
                .iter()
                .map(|x| vn(*x))
                .collect(),
        );
        m
    }

    #[test]
    fn registered_names() {
        let reg = crate::default_registry();
        for n in [
            "VLOOKUP",
            "HLOOKUP",
            "LOOKUP",
            "XLOOKUP",
            "XMATCH",
            "MATCH",
            "INDEX",
            "ROW",
            "ROWS",
            "COLUMN",
            "COLUMNS",
            "OFFSET",
            "INDIRECT",
            "ADDRESS",
            "TRANSPOSE",
            "AREAS",
        ] {
            assert!(reg.get(n).is_some(), "{n}");
        }
        assert!(reg
            .get("OFFSET")
            .unwrap()
            .flags
            .contains(vg_core::FnFlags::VOLATILE));
        assert!(reg
            .get("INDIRECT")
            .unwrap()
            .flags
            .contains(vg_core::FnFlags::VOLATILE));
        assert_eq!(reg.get("XLOOKUP").unwrap().file_name, Some("_xlfn.XLOOKUP"));
        assert_eq!(reg.get("XMATCH").unwrap().file_name, Some("_xlfn.XMATCH"));
    }

    #[test]
    fn vlookup_doc_examples() {
        let m = density();
        assert_num(m.call("VLOOKUP", &[n(1.0), r("A2:C10"), n(2.0)]), 2.17);
        assert_num(
            m.call("VLOOKUP", &[n(1.0), r("A2:C10"), n(3.0), b(true)]),
            100.0,
        );
        assert_eq!(
            m.call("VLOOKUP", &[n(0.7), r("A2:C10"), n(3.0), b(false)]),
            ve(ErrorKind::NA)
        );
        assert_eq!(
            m.call("VLOOKUP", &[n(0.1), r("A2:C10"), n(2.0), b(true)]),
            ve(ErrorKind::NA)
        );
        assert_num(
            m.call("VLOOKUP", &[n(2.0), r("A2:C10"), n(2.0), b(true)]),
            1.71,
        );
        assert_num(
            m.call("VLOOKUP", &[n(0.746), r("A2:C10"), n(3.0), b(false)]),
            200.0,
        );
        // Whole-column table.
        assert_num(m.call("VLOOKUP", &[n(1.0), r("A:C"), n(2.0)]), 2.17);
        assert_num(
            m.call("VLOOKUP", &[n(0.835), r("A:C"), n(3.0), b(false)]),
            150.0,
        );
    }

    #[test]
    fn vlookup_errors_and_quirks() {
        let mut m = Mock::new();
        m.col("A1", vec![vt("apple"), vt("Banana"), vn(1.0), vt("1")]);
        m.col("B1", vec![vn(10.0), vn(20.0), vn(30.0), vn(40.0)]);
        let call = |args: &[Arg]| m.call("VLOOKUP", args);
        assert_eq!(
            call(&[t("x"), r("A1:B4"), n(0.0), b(false)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            call(&[t("x"), r("A1:B4"), n(3.0), b(false)]),
            ve(ErrorKind::Ref)
        );
        assert_num(call(&[t("BANANA"), r("A1:B4"), n(2.0), b(false)]), 20.0);
        assert_num(call(&[t("b*"), r("A1:B4"), n(2.0), b(false)]), 20.0);
        assert_num(call(&[t("?pple"), r("A1:B4"), n(2.0), b(false)]), 10.0);
        // No cross-type matches.
        assert_num(call(&[n(1.0), r("A1:B4"), n(2.0), b(false)]), 30.0);
        assert_num(call(&[t("1"), r("A1:B4"), n(2.0), b(false)]), 40.0);
        // Omitted range_lookup (trailing comma) means FALSE.
        assert_num(call(&[t("banana"), r("A1:B4"), n(2.0), Arg::Missing]), 20.0);
        // Error lookup value propagates.
        assert_eq!(
            call(&[e(ErrorKind::Div0), r("A1:B4"), n(2.0)]),
            ve(ErrorKind::Div0)
        );
        // Column index truncated.
        assert_num(call(&[t("apple"), r("A1:B4"), n(2.9), b(false)]), 10.0);
        // range_lookup text "x" => #VALUE!
        assert_eq!(
            call(&[t("apple"), r("A1:B4"), n(2.0), t("x")]),
            ve(ErrorKind::Value)
        );
        // Inline array table.
        assert_eq!(
            m.call(
                "VLOOKUP",
                &[
                    t("b"),
                    arr(vec![vec![vt("a"), vn(1.0)], vec![vt("b"), vn(2.0)]]),
                    n(2.0),
                    b(false)
                ]
            ),
            vn(2.0)
        );
    }

    #[test]
    fn hlookup_doc_examples() {
        let mut m = Mock::new();
        m.row("A1", vec![vt("Axles"), vt("Bearings"), vt("Bolts")]);
        m.row("A2", vec![vn(4.0), vn(4.0), vn(9.0)]);
        m.row("A3", vec![vn(5.0), vn(7.0), vn(10.0)]);
        m.row("A4", vec![vn(6.0), vn(8.0), vn(11.0)]);
        assert_num(
            m.call("HLOOKUP", &[t("Axles"), r("A1:C4"), n(2.0), b(true)]),
            4.0,
        );
        assert_num(
            m.call("HLOOKUP", &[t("Bearings"), r("A1:C4"), n(3.0), b(false)]),
            7.0,
        );
        assert_num(
            m.call("HLOOKUP", &[t("B"), r("A1:C4"), n(3.0), b(true)]),
            5.0,
        );
        assert_num(m.call("HLOOKUP", &[t("Bolts"), r("A1:C4"), n(4.0)]), 11.0);
        let a = arr(vec![
            vec![vn(1.0), vn(2.0), vn(3.0)],
            vec![vt("a"), vt("b"), vt("c")],
            vec![vt("d"), vt("e"), vt("f")],
        ]);
        assert_eq!(m.call("HLOOKUP", &[n(3.0), a, n(2.0), b(true)]), vt("c"));
        assert_eq!(
            m.call("HLOOKUP", &[t("x"), r("A1:C4"), n(5.0), b(false)]),
            ve(ErrorKind::Ref)
        );
    }

    #[test]
    fn match_doc_examples() {
        let mut m = Mock::new();
        m.col("B2", vec![vn(25.0), vn(38.0), vn(40.0), vn(41.0)]);
        assert_num(m.call("MATCH", &[n(39.0), r("B2:B5"), n(1.0)]), 2.0);
        assert_num(m.call("MATCH", &[n(41.0), r("B2:B5"), n(0.0)]), 4.0);
        assert_eq!(
            m.call("MATCH", &[n(40.0), r("B2:B5"), n(-1.0)]),
            ve(ErrorKind::NA)
        );
        assert_num(m.call("MATCH", &[n(39.0), r("B2:B5")]), 2.0);
        assert_num(m.call("MATCH", &[n(100.0), r("B2:B5")]), 4.0);
        assert_eq!(m.call("MATCH", &[n(1.0), r("B2:B5")]), ve(ErrorKind::NA));
        assert_num(m.call("MATCH", &[n(40.0), r("B:B"), n(0.0)]), 4.0);
        let abc = arr(vec![vec![vt("a"), vt("b"), vt("c")]]);
        assert_num(m.call("MATCH", &[t("b"), abc.clone(), n(0.0)]), 2.0);
        assert_num(m.call("MATCH", &[t("B"), abc.clone(), n(0.0)]), 2.0);
        assert_num(m.call("MATCH", &[t("bb"), abc.clone(), n(1.0)]), 2.0);
        assert_eq!(
            m.call(
                "MATCH",
                &[
                    n(1.0),
                    arr(vec![vec![vn(1.0), vn(2.0)], vec![vn(3.0), vn(4.0)]]),
                    n(0.0)
                ]
            ),
            ve(ErrorKind::NA)
        );
        // Descending.
        let desc = arr(vec![vec![vn(50.0), vn(40.0), vn(30.0), vn(20.0)]]);
        assert_num(m.call("MATCH", &[n(35.0), desc.clone(), n(-1.0)]), 2.0);
        assert_num(m.call("MATCH", &[n(40.0), desc.clone(), n(-1.0)]), 2.0);
        assert_eq!(
            m.call("MATCH", &[n(60.0), desc, n(-1.0)]),
            ve(ErrorKind::NA)
        );
        // Missing match_type => exact.
        assert_eq!(
            m.call("MATCH", &[n(39.0), r("B2:B5"), Arg::Missing]),
            ve(ErrorKind::NA)
        );
        // Lifted lookup value.
        let v = m.call(
            "MATCH",
            &[arr(vec![vec![vn(38.0), vn(41.0)]]), r("B2:B5"), n(0.0)],
        );
        assert_eq!(nums(&v), vec![2.0, 4.0]);
    }

    #[test]
    fn binary_search_quirks() {
        let m = Mock::new();
        // Unsorted: binary search finds 3 at index 2 via mid=2 (value 5 > 3 => hi=1) ...
        let un = arr(vec![vec![vn(1.0), vn(7.0), vn(5.0), vn(3.0), vn(9.0)]]);
        // lo0 hi4 mid2:5>3 hi1; mid0:1<=3 cand0 lo1; mid1:7>3 hi0 => 1
        assert_num(m.call("MATCH", &[n(3.0), un.clone(), n(1.0)]), 1.0);
        // lo0 hi4 mid2:5<=6 cand2 lo3; mid3:3<=6 cand3 lo4; mid4: 9>6 => 4
        assert_num(m.call("MATCH", &[n(6.0), un.clone(), n(1.0)]), 4.0);
        // Duplicates return the last one.
        let dup = arr(vec![vec![vn(1.0), vn(2.0), vn(2.0), vn(2.0), vn(3.0)]]);
        assert_num(m.call("MATCH", &[n(2.0), dup, n(1.0)]), 4.0);
        // Mixed types: text skipped.
        let mixed = arr(vec![vec![vn(1.0), vt("x"), vt("y"), vn(4.0), vn(5.0)]]);
        // lo0 hi4 mid2 -> nearest number down: idx0 (1<=4) cand0 lo3; mid3 4<=4 cand3 lo4; mid4 5>4 hi3
        assert_num(m.call("MATCH", &[n(4.0), mixed.clone(), n(1.0)]), 4.0);
        assert_num(m.call("MATCH", &[t("z"), mixed, n(1.0)]), 3.0);
        // Bool vs numbers: no comparable elements.
        let nums_only = arr(vec![vec![vn(1.0), vn(2.0)]]);
        assert_eq!(
            m.call("MATCH", &[b(true), nums_only, n(1.0)]),
            ve(ErrorKind::NA)
        );
    }

    #[test]
    fn lookup_doc_examples() {
        let mut m = Mock::new();
        m.col("A2", vec![vn(4.14), vn(4.19), vn(5.17), vn(5.77), vn(6.39)]);
        m.col(
            "B2",
            vec![
                vt("red"),
                vt("orange"),
                vt("yellow"),
                vt("green"),
                vt("blue"),
            ],
        );
        assert_eq!(
            m.call("LOOKUP", &[n(4.19), r("A2:A6"), r("B2:B6")]),
            vt("orange")
        );
        assert_eq!(
            m.call("LOOKUP", &[n(5.75), r("A2:A6"), r("B2:B6")]),
            vt("yellow")
        );
        assert_eq!(
            m.call("LOOKUP", &[n(7.66), r("A2:A6"), r("B2:B6")]),
            vt("blue")
        );
        assert_eq!(
            m.call("LOOKUP", &[n(0.0), r("A2:A6"), r("B2:B6")]),
            ve(ErrorKind::NA)
        );
        assert_eq!(
            m.call(
                "LOOKUP",
                &[
                    t("C"),
                    arr(vec![
                        vec![vt("a"), vt("b"), vt("c"), vt("d")],
                        vec![vn(1.0), vn(2.0), vn(3.0), vn(4.0)]
                    ])
                ]
            ),
            vn(3.0)
        );
        assert_eq!(
            m.call(
                "LOOKUP",
                &[
                    t("bump"),
                    arr(vec![
                        vec![vt("a"), vn(1.0)],
                        vec![vt("b"), vn(2.0)],
                        vec![vt("c"), vn(3.0)]
                    ])
                ]
            ),
            vn(2.0)
        );
        // Array form on a range: first column, last column.
        assert_eq!(m.call("LOOKUP", &[n(5.0), r("A2:B6")]), vt("orange"));
        // Result vector of another shape (horizontal).
        let horiz = arr(vec![vec![vt("p"), vt("q"), vt("r"), vt("s"), vt("t")]]);
        assert_eq!(m.call("LOOKUP", &[n(5.2), r("A2:A6"), horiz]), vt("r"));
        // Shorter reference result vector is extended.
        m.set("D5", vt("ext"));
        assert_eq!(
            m.call("LOOKUP", &[n(6.0), r("A2:A6"), r("D2:D3")]),
            vt("ext")
        );
        // Shorter array result vector => #N/A.
        let short = arr(vec![vec![vt("p"), vt("q")]]);
        assert_eq!(
            m.call("LOOKUP", &[n(6.0), r("A2:A6"), short]),
            ve(ErrorKind::NA)
        );
    }

    fn xdata() -> Mock {
        let mut m = Mock::new();
        m.col(
            "A1",
            vec![
                vt("apple"),
                vt("banana"),
                vt("cherry"),
                vt("date"),
                vt("banana"),
            ],
        );
        m.col("B1", vec![vn(10.0), vn(20.0), vn(30.0), vn(40.0), vn(50.0)]);
        m.col("C1", vec![vn(1.0), vn(2.0), vn(3.0), vn(4.0), vn(5.0)]);
        m.col("E1", vec![vn(10.0), vn(20.0), vn(30.0), vn(40.0), vn(50.0)]);
        m
    }

    #[test]
    fn xlookup_modes() {
        let m = xdata();
        let x = |args: &[Arg]| m.call("XLOOKUP", args);
        assert_num(x(&[t("cherry"), r("A1:A5"), r("B1:B5")]), 30.0);
        assert_num(x(&[t("BANANA"), r("A1:A5"), r("B1:B5")]), 20.0);
        assert_num(
            x(&[
                t("banana"),
                r("A1:A5"),
                r("B1:B5"),
                Arg::Missing,
                n(0.0),
                n(-1.0),
            ]),
            50.0,
        );
        assert_eq!(x(&[t("fig"), r("A1:A5"), r("B1:B5")]), ve(ErrorKind::NA));
        assert_eq!(
            x(&[t("fig"), r("A1:A5"), r("B1:B5"), t("none")]),
            vt("none")
        );
        assert_eq!(x(&[t("fig"), r("A1:A5"), r("B1:B5"), t("")]), vt(""));
        // Wildcards only in mode 2.
        assert_eq!(x(&[t("ch*"), r("A1:A5"), r("B1:B5")]), ve(ErrorKind::NA));
        assert_num(
            x(&[t("ch*"), r("A1:A5"), r("B1:B5"), Arg::Missing, n(2.0)]),
            30.0,
        );
        assert_num(
            x(&[
                t("b*"),
                r("A1:A5"),
                r("B1:B5"),
                Arg::Missing,
                n(2.0),
                n(-1.0),
            ]),
            50.0,
        );
        // Next smaller / larger.
        assert_num(
            x(&[n(25.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(-1.0)]),
            2.0,
        );
        assert_num(
            x(&[n(25.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(1.0)]),
            3.0,
        );
        assert_num(
            x(&[n(30.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(1.0)]),
            3.0,
        );
        assert_eq!(
            x(&[n(5.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(-1.0)]),
            ve(ErrorKind::NA)
        );
        assert_eq!(
            x(&[n(55.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(1.0)]),
            ve(ErrorKind::NA)
        );
        // Binary modes.
        for (lv, mm, want) in [(30.0, 0.0, 3.0), (25.0, -1.0, 2.0), (25.0, 1.0, 3.0)] {
            assert_num(
                x(&[n(lv), r("E1:E5"), r("C1:C5"), Arg::Missing, n(mm), n(2.0)]),
                want,
            );
        }
        assert_eq!(
            x(&[
                n(25.0),
                r("E1:E5"),
                r("C1:C5"),
                Arg::Missing,
                n(0.0),
                n(2.0)
            ]),
            ve(ErrorKind::NA)
        );
        let desc = arr(vec![
            vec![vn(50.0)],
            vec![vn(40.0)],
            vec![vn(30.0)],
            vec![vn(20.0)],
        ]);
        let res = arr(vec![
            vec![vt("a")],
            vec![vt("b")],
            vec![vt("c")],
            vec![vt("d")],
        ]);
        for (lv, mm, want) in [(40.0, 0.0, "b"), (35.0, -1.0, "c"), (35.0, 1.0, "b")] {
            assert_eq!(
                m.call(
                    "XLOOKUP",
                    &[
                        n(lv),
                        desc.clone(),
                        res.clone(),
                        Arg::Missing,
                        n(mm),
                        n(-2.0)
                    ]
                ),
                vt(want)
            );
        }
        // Bad modes.
        assert_eq!(
            x(&[n(1.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(3.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            x(&[n(1.0), r("E1:E5"), r("C1:C5"), Arg::Missing, n(0.0), n(0.0)]),
            ve(ErrorKind::Value)
        );
        // Shape mismatch.
        assert_eq!(x(&[n(1.0), r("E1:E5"), r("C1:C4")]), ve(ErrorKind::Value));
        assert_eq!(x(&[n(1.0), r("B1:C5"), r("C1:C5")]), ve(ErrorKind::Value));
        // Whole row returned for a 2-D return array.
        let v = x(&[t("cherry"), r("A1:A5"), r("B1:C5")]);
        assert_eq!(shape(&v), (1, 2));
        assert_eq!(nums(&v), vec![30.0, 3.0]);
        // Horizontal.
        let h = arr(vec![vec![vt("x"), vt("y"), vt("z")]]);
        let hr = arr(vec![
            vec![vn(1.0), vn(2.0), vn(3.0)],
            vec![vn(4.0), vn(5.0), vn(6.0)],
        ]);
        let v = m.call("XLOOKUP", &[t("y"), h, hr]);
        assert_eq!(shape(&v), (2, 1));
        assert_eq!(nums(&v), vec![2.0, 5.0]);
        // Whole columns.
        assert_num(x(&[t("date"), r("A:A"), r("B:B")]), 40.0);
        assert_num(
            x(&[
                t("banana"),
                r("A:A"),
                r("B:B"),
                Arg::Missing,
                n(0.0),
                n(-1.0),
            ]),
            50.0,
        );
    }

    #[test]
    fn xmatch_doc_examples() {
        let m = Mock::new();
        let a = arr(vec![vec![vn(5.0), vn(4.0), vn(3.0), vn(2.0), vn(1.0)]]);
        assert_num(m.call("XMATCH", &[n(4.0), a.clone()]), 2.0);
        assert_num(m.call("XMATCH", &[n(4.5), a.clone(), n(1.0)]), 1.0);
        assert_num(m.call("XMATCH", &[n(4.5), a.clone(), n(-1.0)]), 2.0);
        assert_num(m.call("XMATCH", &[n(3.0), a.clone(), n(0.0), n(-2.0)]), 3.0);
        assert_eq!(m.call("XMATCH", &[n(9.0), a]), ve(ErrorKind::NA));
        let f = arr(vec![vec![
            vt("Apple"),
            vt("Grape"),
            vt("Pear"),
            vt("Banana"),
        ]]);
        assert_num(m.call("XMATCH", &[t("Grap?"), f.clone(), n(2.0)]), 2.0);
        assert_num(
            m.call("XMATCH", &[t("*a*"), f.clone(), n(2.0), n(-1.0)]),
            4.0,
        );
        assert_eq!(m.call("XMATCH", &[t("Grap?"), f]), ve(ErrorKind::NA));
    }

    #[test]
    fn index_cases() {
        let mut m = Mock::new();
        m.row("A2", vec![vt("Apples"), vt("Lemons")]);
        m.row("A3", vec![vt("Bananas"), vt("Pears")]);
        assert_eq!(m.call("INDEX", &[r("A2:B3"), n(2.0), n(2.0)]), vt("Pears"));
        assert_eq!(
            m.call("INDEX", &[r("A2:B3"), n(2.0), n(1.0)]),
            vt("Bananas")
        );
        let a = arr(vec![vec![vn(1.0), vn(2.0)], vec![vn(3.0), vn(4.0)]]);
        let col = m.call("INDEX", &[a.clone(), n(0.0), n(2.0)]);
        assert_eq!(shape(&col), (2, 1));
        assert_eq!(nums(&col), vec![2.0, 4.0]);
        let rw = m.call("INDEX", &[a.clone(), n(2.0)]);
        assert_eq!(nums(&rw), vec![3.0, 4.0]);
        assert_eq!(
            nums(&m.call("INDEX", &[a.clone(), n(0.0), n(0.0)])).len(),
            4
        );
        assert_eq!(
            m.call("INDEX", &[a.clone(), n(3.0), n(1.0)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(
            m.call("INDEX", &[a.clone(), n(1.0), n(3.0)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(
            m.call("INDEX", &[a.clone(), n(-1.0), n(1.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            m.call("INDEX", &[a.clone(), n(1.0), n(1.0), n(2.0)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(m.call("INDEX", &[a, n(1.0), n(1.0), n(1.0)]), vn(1.0));
        let row1 = arr(vec![vec![vn(7.0), vn(8.0), vn(9.0)]]);
        assert_eq!(m.call("INDEX", &[row1.clone(), n(3.0)]), vn(9.0));
        assert_eq!(m.call("INDEX", &[row1.clone(), n(1.0), n(2.0)]), vn(8.0));
        assert_eq!(m.call("INDEX", &[row1, n(4.0)]), ve(ErrorKind::Ref));
        m.col("D1", vec![vn(5.0), vn(6.0), vn(7.0)]);
        assert_eq!(m.call("INDEX", &[r("D1:D3"), n(2.0)]), vn(6.0));
        assert_eq!(m.call("INDEX", &[r("D:D"), n(3.0)]), vn(7.0));
        assert_eq!(m.call("INDEX", &[r("D:D"), n(1_000_000.0)]), Value::Empty);
        assert_eq!(m.call("INDEX", &[n(5.0), n(1.0)]), vn(5.0));
        assert_eq!(m.call("INDEX", &[r("D1:D3"), t("x")]), ve(ErrorKind::Value));
        // Whole-column slice is truncated to the used range.
        let v = m.call("INDEX", &[r("D:D"), n(0.0), n(1.0)]);
        assert_eq!(nums(&v), vec![5.0, 6.0, 7.0]);
    }

    #[test]
    fn row_column_rows_columns() {
        let mut m = Mock::new();
        assert_num(m.call("ROW", &[]), 100.0);
        assert_num(m.call("COLUMN", &[]), 10.0);
        assert_num(m.call("ROW", &[r("C10")]), 10.0);
        assert_num(m.call("COLUMN", &[r("D10")]), 4.0);
        let v = m.call("ROW", &[r("A2:B4")]);
        assert_eq!(shape(&v), (3, 1));
        assert_eq!(nums(&v), vec![2.0, 3.0, 4.0]);
        let v = m.call("COLUMN", &[r("B1:D1")]);
        assert_eq!(shape(&v), (1, 3));
        assert_eq!(nums(&v), vec![2.0, 3.0, 4.0]);
        assert_eq!(m.call("ROW", &[n(1.0)]), ve(ErrorKind::Value));
        assert_eq!(m.call("COLUMN", &[e(ErrorKind::NA)]), ve(ErrorKind::NA));
        assert_num(m.call("ROWS", &[r("C1:E4")]), 4.0);
        assert_num(m.call("COLUMNS", &[r("C1:E4")]), 3.0);
        assert_num(m.call("ROWS", &[r("A:A")]), 1_048_576.0);
        assert_num(m.call("COLUMNS", &[r("A:C")]), 3.0);
        let a = arr(vec![
            vec![vn(1.0), vn(2.0), vn(3.0)],
            vec![vn(4.0), vn(5.0), vn(6.0)],
        ]);
        assert_num(m.call("ROWS", std::slice::from_ref(&a)), 2.0);
        assert_num(m.call("COLUMNS", &[a]), 3.0);
        assert_num(m.call("ROWS", &[n(7.0)]), 1.0);
        assert_eq!(m.call("ROWS", &[e(ErrorKind::Ref)]), ve(ErrorKind::Ref));
        m.cur = (SheetId(0), vg_core::CellRef { row: 4, col: 2 });
        assert_num(m.call("ROW", &[]), 5.0);
        assert_num(m.call("COLUMN", &[Arg::Missing]), 3.0);
        // ROW of a whole column is truncated to the used range.
        m.set("A3", vn(1.0));
        assert_eq!(nums(&m.call("ROW", &[r("A:A")])), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn areas_transpose() {
        let m = Mock::new();
        assert_num(m.call("AREAS", &[r("A1:C3")]), 1.0);
        assert_eq!(m.call("AREAS", &[n(1.0)]), ve(ErrorKind::Value));
        let a = arr(vec![
            vec![vn(1.0), vn(2.0), vn(3.0)],
            vec![vn(4.0), vn(5.0), vn(6.0)],
        ]);
        let tr = m.call("TRANSPOSE", &[a]);
        assert_eq!(shape(&tr), (3, 2));
        assert_eq!(nums(&tr), vec![1.0, 4.0, 2.0, 5.0, 3.0, 6.0]);
        assert_eq!(m.call("TRANSPOSE", &[n(5.0)]), vn(5.0));
        let mut m = Mock::new();
        m.row("A1", vec![vn(1.0), vn(2.0)]);
        let tr = m.call("TRANSPOSE", &[r("A1:C1")]);
        assert_eq!(shape(&tr), (3, 1));
        assert_eq!(top_left(tr), vn(1.0));
    }

    #[test]
    fn offset_cases() {
        let mut m = Mock::new();
        m.set("B6", vn(4.0));
        m.set("C3", vn(9.0));
        m.col("A1", vec![vn(1.0), vn(2.0), vn(3.0)]);
        assert_num(
            m.call("OFFSET", &[r("D3"), n(3.0), n(-2.0), n(1.0), n(1.0)]),
            4.0,
        );
        assert_num(m.call("OFFSET", &[r("D3"), n(3.0), n(-2.0)]), 4.0);
        assert_eq!(
            m.call("OFFSET", &[r("D3"), n(-3.0), n(-3.0)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(
            m.call("OFFSET", &[r("A1"), n(0.0), n(16384.0)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(
            m.call("OFFSET", &[r("A1"), n(0.0), n(0.0), n(0.0)]),
            ve(ErrorKind::Ref)
        );
        let v = m.call("OFFSET", &[r("A1"), n(0.0), n(0.0), n(3.0)]);
        assert_eq!(shape(&v), (3, 1));
        assert_eq!(nums(&v), vec![1.0, 2.0, 3.0]);
        let v = m.call("OFFSET", &[r("A3"), n(0.0), n(0.0), n(-2.0)]);
        assert_eq!(nums(&v), vec![2.0, 3.0]);
        assert_eq!(
            m.call("OFFSET", &[n(1.0), n(0.0), n(0.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            m.call("OFFSET", &[r("A1"), t("x"), n(0.0)]),
            ve(ErrorKind::Value)
        );
        assert_num(
            m.call("OFFSET", &[r("A1:A2"), n(2.0), n(2.0), n(1.0), n(1.0)]),
            9.0,
        );
        assert_eq!(
            m.call("OFFSET", &[r("A1"), n(1_048_575.0), n(0.0)]),
            Value::Empty
        );
        assert_eq!(
            m.call("OFFSET", &[r("A1"), n(1_048_576.0), n(0.0)]),
            ve(ErrorKind::Ref)
        );
    }

    #[test]
    fn indirect_cases() {
        let mut m = Mock::new();
        m.set("B2", vn(1.333));
        m.set("B3", vn(45.0));
        m.set("B5", vn(62.0));
        m.set("I101", vn(7.0));
        assert_num(m.call("INDIRECT", &[t("B2")]), 1.333);
        assert_num(m.call("INDIRECT", &[t("$B$3")]), 45.0);
        assert_num(m.call("INDIRECT", &[t("b5")]), 62.0);
        assert_num(m.call("INDIRECT", &[t("R2C2"), b(false)]), 1.333);
        assert_num(m.call("INDIRECT", &[t("R[1]C[-1]"), b(false)]), 7.0);
        assert_num(m.call("INDIRECT", &[t("r3c2"), b(false)]), 45.0);
        let v = m.call("INDIRECT", &[t("B2:B3")]);
        assert_eq!(nums(&v), vec![1.333, 45.0]);
        let v = m.call("INDIRECT", &[t("B:B")]);
        assert_eq!(shape(&v), (101, 1));
        let v = m.call("INDIRECT", &[t("2:2")]);
        assert_eq!(shape(&v), (1, 16384));
        for bad in [
            "",
            "B",
            "2",
            "B0",
            "XFE1",
            "A1048577",
            "Sheet2!A1",
            "R1C1",
            "A1:",
            "1A",
        ] {
            assert_eq!(m.call("INDIRECT", &[t(bad)]), ve(ErrorKind::Ref), "{bad}");
        }
        assert_eq!(m.call("INDIRECT", &[t("A1"), b(false)]), ve(ErrorKind::Ref));
        assert_eq!(
            m.call("INDIRECT", &[t("R0C1"), b(false)]),
            ve(ErrorKind::Ref)
        );
        assert_eq!(
            m.call("INDIRECT", &[t("R[-200]C1"), b(false)]),
            ve(ErrorKind::Ref)
        );
        let v = m.call("INDIRECT", &[t("C2"), b(false)]);
        assert_eq!(shape(&v), (101, 1));
        let v = m.call("INDIRECT", &[t("R2:R3"), b(false)]);
        assert_eq!(shape(&v), (2, 16384));
        assert_eq!(m.call("INDIRECT", &[e(ErrorKind::NA)]), ve(ErrorKind::NA));
    }

    #[test]
    fn address_cases() {
        let m = Mock::new();
        let a = |args: &[Arg]| m.call("ADDRESS", args);
        assert_eq!(a(&[n(2.0), n(3.0)]), vt("$C$2"));
        assert_eq!(a(&[n(2.0), n(3.0), n(2.0)]), vt("C$2"));
        assert_eq!(a(&[n(2.0), n(3.0), n(3.0)]), vt("$C2"));
        assert_eq!(a(&[n(2.0), n(3.0), n(4.0)]), vt("C2"));
        assert_eq!(a(&[n(2.0), n(3.0), n(2.0), b(false)]), vt("R2C[3]"));
        assert_eq!(a(&[n(2.0), n(3.0), n(1.0), b(false)]), vt("R2C3"));
        assert_eq!(a(&[n(2.0), n(3.0), n(3.0), b(false)]), vt("R[2]C3"));
        assert_eq!(a(&[n(2.0), n(3.0), n(4.0), b(false)]), vt("R[2]C[3]"));
        assert_eq!(
            a(&[n(2.0), n(3.0), n(1.0), b(false), t("[Book1]Sheet1")]),
            vt("'[Book1]Sheet1'!R2C3")
        );
        assert_eq!(
            a(&[n(2.0), n(3.0), n(1.0), b(false), t("EXCEL SHEET")]),
            vt("'EXCEL SHEET'!R2C3")
        );
        assert_eq!(
            a(&[n(1.0), n(1.0), n(1.0), b(true), t("Sheet2")]),
            vt("Sheet2!$A$1")
        );
        assert_eq!(
            a(&[n(1.0), n(1.0), n(1.0), b(true), t("O'Brien")]),
            vt("'O''Brien'!$A$1")
        );
        assert_eq!(
            a(&[n(1.0), n(1.0), n(1.0), b(true), t("A1")]),
            vt("'A1'!$A$1")
        );
        assert_eq!(
            a(&[n(1.0), n(1.0), n(1.0), b(true), t("2020")]),
            vt("'2020'!$A$1")
        );
        assert_eq!(a(&[n(1.0), n(16384.0)]), vt("$XFD$1"));
        assert_eq!(a(&[n(1_048_576.0), n(28.0), n(4.0)]), vt("AB1048576"));
        assert_eq!(a(&[n(0.0), n(1.0)]), ve(ErrorKind::Value));
        assert_eq!(a(&[n(1.0), n(16385.0)]), ve(ErrorKind::Value));
        assert_eq!(a(&[n(1.0), n(1.0), n(5.0)]), ve(ErrorKind::Value));
        assert_eq!(a(&[n(2.9), n(3.9)]), vt("$C$2"));
    }

    #[test]
    fn golden_mirrors() {
        let m = Mock::new();
        let row = |v: Vec<Value>| arr(vec![v]);
        // LOOKUP idioms for "last number" / "last text".
        assert_num(
            m.call(
                "LOOKUP",
                &[n(9.99e307), row(vec![vn(1.0), vn(5.0), vn(3.0), vt("x")])],
            ),
            3.0,
        );
        assert_eq!(
            m.call(
                "LOOKUP",
                &[t("zzzz"), row(vec![vt("a"), vn(1.0), vt("b"), vn(2.0)])],
            ),
            vt("b")
        );
        // Square array: first column, last column.
        let sq = arr(vec![
            vec![vn(1.0), vn(10.0), vn(100.0)],
            vec![vn(2.0), vn(20.0), vn(200.0)],
            vec![vn(3.0), vn(30.0), vn(300.0)],
        ]);
        assert_num(m.call("LOOKUP", &[n(2.0), sq]), 200.0);
        // Fractional match types use their sign.
        let asc = row(vec![vn(25.0), vn(38.0), vn(40.0), vn(41.0)]);
        assert_num(m.call("MATCH", &[n(41.0), asc.clone(), n(0.5)]), 4.0);
        assert_eq!(m.call("MATCH", &[n(41.0), asc, n(-0.5)]), ve(ErrorKind::NA));
        // Linear next smaller / larger on unsorted data.
        let un = row(vec![vn(30.0), vn(10.0), vn(20.0), vn(40.0)]);
        let res = row(vec![vt("a"), vt("b"), vt("c"), vt("d")]);
        assert_eq!(
            m.call(
                "XLOOKUP",
                &[n(25.0), un.clone(), res.clone(), Arg::Missing, n(-1.0)]
            ),
            vt("c")
        );
        assert_eq!(
            m.call("XLOOKUP", &[n(25.0), un, res, Arg::Missing, n(1.0)]),
            vt("a")
        );
        // Wildcards: ~ escapes, * matches empty text but never numbers.
        assert_num(
            m.call("MATCH", &[t("a~*"), row(vec![vt("ab"), vt("a*")]), n(0.0)]),
            2.0,
        );
        assert_num(
            m.call(
                "MATCH",
                &[t("*"), row(vec![vn(1.0), vt(""), vt("x")]), n(0.0)],
            ),
            2.0,
        );
        // 15-digit equality.
        assert_num(
            m.call(
                "MATCH",
                &[n(0.3), row(vec![vn(0.1), vn(0.1 + 0.2)]), n(0.0)],
            ),
            2.0,
        );
        // Boolean lookup value does not match 1.
        let tb = arr(vec![
            vec![Value::Bool(true), vn(1.0)],
            vec![vn(1.0), vn(2.0)],
        ]);
        assert_num(m.call("VLOOKUP", &[n(1.0), tb, n(2.0), b(false)]), 2.0);
        // XLOOKUP if_not_found may be an error value.
        assert_eq!(
            m.call(
                "XLOOKUP",
                &[
                    t("x"),
                    row(vec![vt("a"), vt("b")]),
                    row(vec![vn(1.0), vn(2.0)]),
                    e(ErrorKind::NA)
                ]
            ),
            ve(ErrorKind::NA)
        );
        // Empty lookup value is treated as 0.
        assert_num(
            m.call(
                "MATCH",
                &[Arg::Missing, row(vec![vn(1.0), vn(0.0)]), n(0.0)],
            ),
            2.0,
        );
    }
}
