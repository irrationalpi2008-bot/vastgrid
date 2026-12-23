//! Excel 365 dynamic-array functions: FILTER, SORT, SORTBY, UNIQUE, SEQUENCE, RANDARRAY,
//! VSTACK, HSTACK, TAKE, DROP, CHOOSECOLS, CHOOSEROWS, TOCOL, TOROW, WRAPROWS, WRAPCOLS, EXPAND.
//!
//! Every function returns a `Value::Array` (also for a 1x1 result; the evaluator collapses it)
//! or an error. An empty result is `#CALC!`.
//!
//! Argument conventions:
//! - An array argument may be a reference, an inline/computed array or a scalar (a 1x1 array).
//!   References are materialised with their full declared shape (`A1:A10` is 10 rows even when
//!   only 3 cells hold data; empty cells stay `Value::Empty` and spill as 0), except whole-column
//!   or whole-row style references taller than 65,536 rows or wider than 1,024 columns, which
//!   are clamped to the sheet's used range (the same rule as `util::lift`).
//! - Count/index arguments are scalars truncated toward zero; errors in them propagate.
//! - A result larger than 1,048,576 rows x 16,384 columns is `#NUM!` (unverified: Excel reports
//!   a resource error), and so is any array of more than [`MAX_CELLS`] cells, a memory guard of
//!   this implementation.
//!
//! Ordering used by SORT and SORTBY (ascending): numbers < text (case-insensitive) < logicals
//! (FALSE < TRUE) < errors (all errors equal); blank cells sort last in both directions. The
//! sorts are stable. The position of errors and blanks follows Excel's Data > Sort rules and is
//! unverified for the SORT function itself.
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use vg_core::{
    Arg, ArrayVal, CallCtx, ErrorKind, FnFlags, FnImpl, FnSpec, Registry, Value, MAX_COLS_XLSX,
    MAX_ROWS_XLSX,
};

use crate::util::{arg_num, cmp_text_ci, num, scalar, to_bool, Area, R};

/// Largest number of cells this module materialises (memory guard; larger => `#NUM!`).
pub const MAX_CELLS: u64 = 1 << 23;

const ARR: FnFlags = FnFlags::ARRAY_NATIVE;
const VOL_ARR: FnFlags = FnFlags(FnFlags::VOLATILE.0 | FnFlags::ARRAY_NATIVE.0);

fn reg(
    r: &mut Registry,
    name: &'static str,
    min_args: u8,
    max_args: u8,
    flags: FnFlags,
    file_name: &'static str,
    imp: FnImpl,
) {
    r.register(FnSpec {
        name,
        min_args,
        max_args,
        flags,
        file_name: Some(file_name),
        imp,
    });
}

/// Registers this family.
pub fn register(r: &mut Registry) {
    reg(r, "FILTER", 2, 3, ARR, "_xlfn._xlws.FILTER", filter);
    reg(r, "SORT", 1, 4, ARR, "_xlfn._xlws.SORT", sort);
    reg(r, "SORTBY", 2, 255, ARR, "_xlfn.SORTBY", sortby);
    reg(r, "UNIQUE", 1, 3, ARR, "_xlfn.UNIQUE", unique);
    reg(r, "SEQUENCE", 1, 4, ARR, "_xlfn.SEQUENCE", sequence);
    reg(r, "RANDARRAY", 0, 5, VOL_ARR, "_xlfn.RANDARRAY", randarray);
    reg(r, "VSTACK", 1, 255, ARR, "_xlfn.VSTACK", vstack);
    reg(r, "HSTACK", 1, 255, ARR, "_xlfn.HSTACK", hstack);
    reg(r, "TAKE", 2, 3, ARR, "_xlfn.TAKE", take);
    reg(r, "TRIMRANGE", 1, 3, ARR, "_xlfn.TRIMRANGE", trimrange);
    reg(r, "DROP", 2, 3, ARR, "_xlfn.DROP", drop_fn);
    reg(r, "CHOOSECOLS", 2, 255, ARR, "_xlfn.CHOOSECOLS", choosecols);
    reg(r, "CHOOSEROWS", 2, 255, ARR, "_xlfn.CHOOSEROWS", chooserows);
    reg(r, "TOCOL", 1, 3, ARR, "_xlfn.TOCOL", tocol);
    reg(r, "TOROW", 1, 3, ARR, "_xlfn.TOROW", torow);
    reg(r, "WRAPROWS", 2, 3, ARR, "_xlfn.WRAPROWS", wraprows);
    reg(r, "WRAPCOLS", 2, 3, ARR, "_xlfn.WRAPCOLS", wrapcols);
    reg(r, "EXPAND", 2, 4, ARR, "_xlfn.EXPAND", expand);
}

// ---------------------------------------------------------------------------------------------
// Grid: a materialised 2-D argument
// ---------------------------------------------------------------------------------------------

/// Row-major 2-D block of values.
#[derive(Clone, Debug, PartialEq)]
struct Grid {
    rows: usize,
    cols: usize,
    data: Vec<Value>,
}

impl Grid {
    fn scalar(v: Value) -> Grid {
        Grid {
            rows: 1,
            cols: 1,
            data: vec![v],
        }
    }

    fn at(&self, r: usize, c: usize) -> &Value {
        &self.data[r * self.cols + c]
    }

    fn row(&self, r: usize) -> &[Value] {
        &self.data[r * self.cols..(r + 1) * self.cols]
    }

    fn transpose(&self) -> Grid {
        let mut data = Vec::with_capacity(self.data.len());
        for c in 0..self.cols {
            for r in 0..self.rows {
                data.push(self.at(r, c).clone());
            }
        }
        Grid {
            rows: self.cols,
            cols: self.rows,
            data,
        }
    }

    /// The rows listed in `idx` (in that order).
    fn pick_rows(&self, idx: &[usize]) -> Grid {
        let mut data = Vec::with_capacity(idx.len() * self.cols);
        for &r in idx {
            data.extend_from_slice(self.row(r));
        }
        Grid {
            rows: idx.len(),
            cols: self.cols,
            data,
        }
    }

    /// The final result: an array, or `#CALC!` when it has no cells.
    fn into_value(self) -> Value {
        if self.rows == 0 || self.cols == 0 {
            return Value::Error(ErrorKind::Calc);
        }
        Value::Array(Arc::new(ArrayVal {
            rows: self.rows as u32,
            cols: self.cols as u32,
            data: self.data,
        }))
    }
}

/// Checks that a `rows` x `cols` result fits the sheet and the memory guard.
fn check_size(rows: u64, cols: u64) -> R<()> {
    if rows > MAX_ROWS_XLSX || cols > MAX_COLS_XLSX as u64 || rows.saturating_mul(cols) > MAX_CELLS
    {
        return Err(ErrorKind::Num);
    }
    Ok(())
}

/// Materialises an array argument (see the module docs for the reference shape rule).
fn grid(c: &CallCtx<'_>, a: &Arg) -> R<Grid> {
    match a {
        Arg::Missing => Ok(Grid::scalar(Value::Empty)),
        Arg::Val(Value::Array(arr)) => Ok(Grid {
            rows: arr.rows as usize,
            cols: arr.cols as usize,
            data: arr.data.clone(),
        }),
        Arg::Val(v) => Ok(Grid::scalar(v.clone())),
        Arg::Ref(_) => {
            let area = Area::of(c, a);
            let rows = if area.rows() <= 65_536 {
                area.rows()
            } else {
                area.rows().min(area.eff_rows().max(1))
            };
            let cols = if area.cols() <= 1024 {
                area.cols()
            } else {
                area.cols().min(area.eff_cols().max(1))
            };
            check_size(rows, cols)?;
            let mut data = Vec::with_capacity((rows * cols) as usize);
            for r in 0..rows {
                for col in 0..cols {
                    data.push(area.get(r, col));
                }
            }
            Ok(Grid {
                rows: rows as usize,
                cols: cols as usize,
                data,
            })
        }
    }
}

/// Wraps an `R<Value>` implementation as a worksheet function result.
fn done(r: R<Value>) -> Value {
    r.unwrap_or_else(Value::Error)
}

/// Optional integer argument `i` (truncated); `None` when absent or omitted.
fn opt_int(c: &CallCtx<'_>, args: &[Arg], i: usize) -> R<Option<f64>> {
    match args.get(i) {
        None | Some(Arg::Missing) => Ok(None),
        Some(a) => {
            let x = arg_num(c, a)?.trunc();
            Ok(Some(x))
        }
    }
}

/// Optional boolean argument `i`; absent or omitted => FALSE.
fn opt_flag(c: &CallCtx<'_>, args: &[Arg], i: usize) -> R<bool> {
    match args.get(i) {
        None | Some(Arg::Missing) => Ok(false),
        Some(a) => to_bool(&scalar(c, a)),
    }
}

/// Optional pad value `i`; absent or omitted => `#N/A`.
fn opt_pad(c: &CallCtx<'_>, args: &[Arg], i: usize) -> Value {
    match args.get(i) {
        None | Some(Arg::Missing) => Value::Error(ErrorKind::NA),
        Some(a) => scalar(c, a),
    }
}

/// Truthiness of a FILTER include element: errors propagate, text is `#VALUE!` (unverified),
/// blanks are FALSE.
fn include_bool(v: &Value) -> R<bool> {
    match v {
        Value::Error(e) => Err(*e),
        Value::Empty => Ok(false),
        Value::Number(n) => Ok(*n != 0.0),
        Value::Bool(b) => Ok(*b),
        Value::Text(_) | Value::Array(_) => Err(ErrorKind::Value),
    }
}

// ---------------------------------------------------------------------------------------------
// FILTER
// ---------------------------------------------------------------------------------------------

fn filter(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(filter_r(c, args))
}

/// FILTER(array, include, [if_empty]).
fn filter_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let inc = grid(c, &args[1])?;
    let by_rows = if inc.cols == 1 && inc.rows == arr.rows {
        true
    } else if inc.rows == 1 && inc.cols == arr.cols {
        false
    } else {
        return Err(ErrorKind::Value);
    };
    let mut keep = Vec::new();
    for (i, v) in inc.data.iter().enumerate() {
        if include_bool(v)? {
            keep.push(i);
        }
    }
    if keep.is_empty() {
        return match args.get(2) {
            None | Some(Arg::Missing) => Err(ErrorKind::Calc),
            Some(a @ Arg::Ref(_)) => Ok(grid(c, a)?.into_value()),
            Some(Arg::Val(v)) => Ok(v.clone()),
        };
    }
    Ok(if by_rows {
        arr.pick_rows(&keep).into_value()
    } else {
        arr.transpose().pick_rows(&keep).transpose().into_value()
    })
}

// ---------------------------------------------------------------------------------------------
// SORT / SORTBY
// ---------------------------------------------------------------------------------------------

/// Type rank in ascending sort order; blanks are handled separately (always last).
fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        Value::Error(_) | Value::Array(_) => 3,
        Value::Empty => 4,
    }
}

/// Compares two sort keys; `desc` reverses everything except that blanks stay last.
fn cmp_key(a: &Value, b: &Value, desc: bool) -> Ordering {
    match (a, b) {
        (Value::Empty, Value::Empty) => return Ordering::Equal,
        (Value::Empty, _) => return Ordering::Greater,
        (_, Value::Empty) => return Ordering::Less,
        _ => {}
    }
    let o = type_rank(a).cmp(&type_rank(b)).then_with(|| match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.total_cmp(y),
        (Value::Text(x), Value::Text(y)) => cmp_text_ci(x, y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => Ordering::Equal,
    });
    if desc {
        o.reverse()
    } else {
        o
    }
}

/// A sort order argument value: 1 => ascending, -1 => descending, else `#VALUE!`.
fn order_of(v: &Value) -> R<bool> {
    let x = match v {
        Value::Error(e) => return Err(*e),
        v => crate::util::to_num(v)?.trunc(),
    };
    if x == 1.0 {
        Ok(false)
    } else if x == -1.0 {
        Ok(true)
    } else {
        Err(ErrorKind::Value)
    }
}

/// Stable permutation of `0..n` ordered by the keys `key(i, k)` for each `(k, desc)` level.
fn sort_perm(
    n: usize,
    levels: &[(usize, bool)],
    key: &dyn Fn(usize, usize) -> Value,
) -> Vec<usize> {
    // Pre-extract the keys so the comparator does not clone repeatedly.
    let keys: Vec<Vec<Value>> = levels
        .iter()
        .map(|&(k, _)| (0..n).map(|i| key(i, k)).collect())
        .collect();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| {
        for (l, &(_, desc)) in levels.iter().enumerate() {
            let o = cmp_key(&keys[l][a], &keys[l][b], desc);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    idx
}

fn sort(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(sort_r(c, args))
}

/// SORT(array, [sort_index], [sort_order], [by_col]). `sort_index` and `sort_order` may be
/// arrays for multi-level sorts; a single `sort_order` applies to every level, otherwise the
/// counts must match (`#VALUE!`, unverified).
fn sort_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let by_col = opt_flag(c, args, 3)?;
    let arr = if by_col { arr.transpose() } else { arr };
    let indices: Vec<Value> = match args.get(1) {
        None | Some(Arg::Missing) => vec![Value::Number(1.0)],
        Some(a) => grid(c, a)?.data,
    };
    let orders: Vec<Value> = match args.get(2) {
        None | Some(Arg::Missing) => vec![Value::Number(1.0)],
        Some(a) => grid(c, a)?.data,
    };
    if orders.len() != 1 && orders.len() != indices.len() {
        return Err(ErrorKind::Value);
    }
    let mut levels = Vec::with_capacity(indices.len());
    for (i, v) in indices.iter().enumerate() {
        let k = match v {
            Value::Error(e) => return Err(*e),
            v => crate::util::to_num(v)?.trunc(),
        };
        if k < 1.0 || k > arr.cols as f64 {
            return Err(ErrorKind::Value);
        }
        let desc = order_of(&orders[if orders.len() == 1 { 0 } else { i }])?;
        levels.push((k as usize - 1, desc));
    }
    let perm = sort_perm(arr.rows, &levels, &|i, k| arr.at(i, k).clone());
    let out = arr.pick_rows(&perm);
    Ok(if by_col { out.transpose() } else { out }.into_value())
}

fn sortby(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(sortby_r(c, args))
}

/// SORTBY(array, by_array1, [sort_order1], [by_array2, sort_order2], ...). Every by_array must
/// be a single column as tall as `array` (sorts rows) or a single row as wide as `array` (sorts
/// columns), all in the same direction; otherwise `#VALUE!`.
fn sortby_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let mut by_rows: Option<bool> = None;
    let mut keys: Vec<Vec<Value>> = Vec::new();
    let mut levels = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let by = grid(c, &args[i])?;
        let rows_ok = by.cols == 1 && by.rows == arr.rows;
        let cols_ok = by.rows == 1 && by.cols == arr.cols;
        let dir = match by_rows {
            Some(true) if rows_ok => true,
            Some(false) if cols_ok => false,
            Some(_) => return Err(ErrorKind::Value),
            None if rows_ok => true,
            None if cols_ok => false,
            None => return Err(ErrorKind::Value),
        };
        by_rows = Some(dir);
        let desc = match args.get(i + 1) {
            None | Some(Arg::Missing) => false,
            Some(a) => order_of(&scalar(c, a))?,
        };
        levels.push((keys.len(), desc));
        keys.push(by.data);
        i += 2;
    }
    let by_rows = by_rows.unwrap_or(true);
    let arr = if by_rows { arr } else { arr.transpose() };
    let perm = sort_perm(arr.rows, &levels, &|i, k| keys[k][i].clone());
    let out = arr.pick_rows(&perm);
    Ok(if by_rows { out } else { out.transpose() }.into_value())
}

// ---------------------------------------------------------------------------------------------
// UNIQUE
// ---------------------------------------------------------------------------------------------

/// Hashable identity of a value for UNIQUE: text compares case-insensitively, numbers by value
/// (exact), blanks are distinct from 0 and "" (unverified), types never mix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum KeyAtom {
    Empty,
    Num(u64),
    Text(String),
    Bool(bool),
    Err(u8),
}

fn key_atom(v: &Value) -> KeyAtom {
    match v {
        Value::Empty => KeyAtom::Empty,
        Value::Number(n) => KeyAtom::Num(if *n == 0.0 { 0 } else { n.to_bits() }),
        Value::Text(s) => KeyAtom::Text(s.to_lowercase()),
        Value::Bool(b) => KeyAtom::Bool(*b),
        Value::Error(e) => KeyAtom::Err(*e as u8),
        Value::Array(_) => KeyAtom::Err(ErrorKind::Value as u8),
    }
}

fn unique(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(unique_r(c, args))
}

/// UNIQUE(array, [by_col], [exactly_once]).
fn unique_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let by_col = opt_flag(c, args, 1)?;
    let once = opt_flag(c, args, 2)?;
    let arr = if by_col { arr.transpose() } else { arr };
    // key -> (first row, count), plus first-occurrence order.
    let mut seen: HashMap<Vec<KeyAtom>, (usize, usize)> = HashMap::new();
    let mut order = Vec::new();
    for r in 0..arr.rows {
        let key: Vec<KeyAtom> = arr.row(r).iter().map(key_atom).collect();
        match seen.get_mut(&key) {
            Some(e) => e.1 += 1,
            None => {
                seen.insert(key.clone(), (r, 1));
                order.push(key);
            }
        }
    }
    let rows: Vec<usize> = order
        .iter()
        .filter_map(|k| seen.get(k))
        .filter(|(_, n)| !once || *n == 1)
        .map(|(r, _)| *r)
        .collect();
    let out = arr.pick_rows(&rows);
    Ok(if by_col { out.transpose() } else { out }.into_value())
}

// ---------------------------------------------------------------------------------------------
// SEQUENCE / RANDARRAY
// ---------------------------------------------------------------------------------------------

/// Validates a rows/columns count: < 1 => `#CALC!` (unverified for negative counts), too big
/// => `#NUM!`.
fn dim(x: f64) -> R<u64> {
    if x < 1.0 {
        return Err(ErrorKind::Calc);
    }
    if x > MAX_ROWS_XLSX as f64 {
        return Err(ErrorKind::Num);
    }
    Ok(x as u64)
}

fn sequence(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(sequence_r(c, args))
}

/// SEQUENCE(rows, [columns], [start], [step]).
fn sequence_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let rows = opt_int(c, args, 0)?.unwrap_or(1.0);
    let cols = opt_int(c, args, 1)?.unwrap_or(1.0);
    let start = match args.get(2) {
        None | Some(Arg::Missing) => 1.0,
        Some(a) => arg_num(c, a)?,
    };
    let step = match args.get(3) {
        None | Some(Arg::Missing) => 1.0,
        Some(a) => arg_num(c, a)?,
    };
    let (rows, cols) = (dim(rows)?, dim(cols)?);
    check_size(rows, cols)?;
    let n = rows * cols;
    let data = (0..n).map(|i| num(start + step * i as f64)).collect();
    Ok(Grid {
        rows: rows as usize,
        cols: cols as usize,
        data,
    }
    .into_value())
}

fn randarray(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(randarray_r(c, args))
}

/// RANDARRAY([rows], [columns], [min], [max], [whole_number]). min > max => `#VALUE!`; whole
/// numbers with a non-integer bound => `#VALUE!`.
fn randarray_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let rows = opt_int(c, args, 0)?.unwrap_or(1.0);
    let cols = opt_int(c, args, 1)?.unwrap_or(1.0);
    let opt = |i: usize, d: f64| -> R<f64> {
        match args.get(i) {
            None | Some(Arg::Missing) => Ok(d),
            Some(a) => arg_num(c, a),
        }
    };
    let lo = opt(2, 0.0)?;
    let hi = opt(3, 1.0)?;
    let whole = opt_flag(c, args, 4)?;
    let (rows, cols) = (dim(rows)?, dim(cols)?);
    if lo > hi || (whole && (lo.fract() != 0.0 || hi.fract() != 0.0)) {
        return Err(ErrorKind::Value);
    }
    check_size(rows, cols)?;
    let n = rows * cols;
    let mut data = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let r = c.ctx.rand();
        let v = if whole {
            (lo + (r * (hi - lo + 1.0)).floor()).min(hi)
        } else {
            lo + r * (hi - lo)
        };
        data.push(num(v));
    }
    Ok(Grid {
        rows: rows as usize,
        cols: cols as usize,
        data,
    }
    .into_value())
}

// ---------------------------------------------------------------------------------------------
// VSTACK / HSTACK
// ---------------------------------------------------------------------------------------------

fn vstack(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(vstack_r(c, args, false))
}

fn hstack(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(vstack_r(c, args, true))
}

/// VSTACK (`horiz` false) / HSTACK: appends the arrays, padding narrower (shorter) ones with
/// `#N/A`.
fn vstack_r(c: &CallCtx<'_>, args: &[Arg], horiz: bool) -> R<Value> {
    let mut parts = Vec::with_capacity(args.len());
    for a in args {
        let g = grid(c, a)?;
        parts.push(if horiz { g.transpose() } else { g });
    }
    let cols = parts.iter().map(|g| g.cols).max().unwrap_or(0);
    let rows: usize = parts.iter().map(|g| g.rows).sum();
    check_size(
        if horiz { cols } else { rows } as u64,
        if horiz { rows } else { cols } as u64,
    )?;
    let mut data = Vec::with_capacity(rows * cols);
    for g in &parts {
        for r in 0..g.rows {
            data.extend_from_slice(g.row(r));
            data.extend(std::iter::repeat_n(
                Value::Error(ErrorKind::NA),
                cols - g.cols,
            ));
        }
    }
    let out = Grid { rows, cols, data };
    Ok(if horiz { out.transpose() } else { out }.into_value())
}

// ---------------------------------------------------------------------------------------------
// TAKE / DROP / CHOOSECOLS / CHOOSEROWS
// ---------------------------------------------------------------------------------------------

/// Range of `n` lines kept by TAKE (`take`) or DROP for a count argument (`None` = all lines
/// for TAKE, none dropped for DROP).
fn span(n: usize, count: Option<f64>, take: bool) -> std::ops::Range<usize> {
    let Some(k) = count else {
        return 0..n;
    };
    let m = (k.abs().min(n as f64)) as usize;
    match (take, k >= 0.0) {
        (true, true) => 0..m,
        (true, false) => n - m..n,
        (false, true) => m..n,
        (false, false) => 0..n - m,
    }
}

fn take(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(take_drop(c, args, true))
}

/// TRIMRANGE(range, [trim_rows = 3], [trim_cols = 3]): removes blank (empty-cell) rows / columns
/// from the edges: 0 none, 1 leading, 2 trailing, 3 both. Returns the trimmed values as an array
/// (the `.:.` reference operators are not supported); an all-blank range gives #REF!. Blank rows
/// below a whole-column reference's used range are not materialised even with trailing trimming
/// off. Unverified: the all-blank result.
fn trimrange(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(trim_range(c, args))
}

fn trim_range(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let mode = |i: usize| -> R<u8> {
        match opt_int(c, args, i)? {
            None => Ok(3),
            Some(x) if (0.0..=3.0).contains(&x) => Ok(x as u8),
            Some(_) => Err(ErrorKind::Value),
        }
    };
    let (tr, tc) = (mode(1)?, mode(2)?);
    let g = grid(c, &args[0])?;
    let blank = |v: &Value| matches!(v, Value::Empty);
    let row_blank = |r: usize| g.row(r).iter().all(blank);
    let col_blank = |col: usize| (0..g.rows).all(|r| blank(&g.row(r)[col]));
    let first_row = (0..g.rows).find(|&r| !row_blank(r)).ok_or(ErrorKind::Ref)?;
    let last_row = (0..g.rows)
        .rev()
        .find(|&r| !row_blank(r))
        .ok_or(ErrorKind::Ref)?;
    let first_col = (0..g.cols).find(|&k| !col_blank(k)).ok_or(ErrorKind::Ref)?;
    let last_col = (0..g.cols)
        .rev()
        .find(|&k| !col_blank(k))
        .ok_or(ErrorKind::Ref)?;
    let r0 = if tr & 1 != 0 { first_row } else { 0 };
    let r1 = if tr & 2 != 0 { last_row } else { g.rows - 1 };
    let c0 = if tc & 1 != 0 { first_col } else { 0 };
    let c1 = if tc & 2 != 0 { last_col } else { g.cols - 1 };
    let mut data = Vec::with_capacity((r1 - r0 + 1) * (c1 - c0 + 1));
    for r in r0..=r1 {
        data.extend_from_slice(&g.row(r)[c0..=c1]);
    }
    Ok(Grid {
        rows: r1 - r0 + 1,
        cols: c1 - c0 + 1,
        data,
    }
    .into_value())
}

fn drop_fn(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(take_drop(c, args, false))
}

/// TAKE / DROP(array, rows, [columns]): negative counts work from the end; an empty result is
/// `#CALC!`.
fn take_drop(c: &CallCtx<'_>, args: &[Arg], take: bool) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let rc = opt_int(c, args, 1)?;
    let cc = opt_int(c, args, 2)?;
    let rs = span(arr.rows, rc, take);
    let cs = span(arr.cols, cc, take);
    let mut data = Vec::with_capacity(rs.len() * cs.len());
    for r in rs.clone() {
        data.extend_from_slice(&arr.row(r)[cs.clone()]);
    }
    Ok(Grid {
        rows: rs.len(),
        cols: cs.len(),
        data,
    }
    .into_value())
}

fn choosecols(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(choose_lines(c, args, true))
}

fn chooserows(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(choose_lines(c, args, false))
}

/// CHOOSECOLS / CHOOSEROWS(array, n1, ...): each index argument may itself be an array of
/// indices; negative indices count from the end; 0 or out of range => `#VALUE!`.
fn choose_lines(c: &CallCtx<'_>, args: &[Arg], cols: bool) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let arr = if cols { arr.transpose() } else { arr };
    let n = arr.rows as f64;
    let mut idx = Vec::new();
    for a in &args[1..] {
        let vals = match a {
            Arg::Missing => return Err(ErrorKind::Value),
            a => grid(c, a)?.data,
        };
        for v in &vals {
            let k = match v {
                Value::Error(e) => return Err(*e),
                v => crate::util::to_num(v)?.trunc(),
            };
            if k == 0.0 || k.abs() > n {
                return Err(ErrorKind::Value);
            }
            idx.push(if k > 0.0 {
                k as usize - 1
            } else {
                (n + k) as usize
            });
        }
    }
    check_size(idx.len() as u64, arr.cols as u64)?;
    let out = arr.pick_rows(&idx);
    Ok(if cols { out.transpose() } else { out }.into_value())
}

// ---------------------------------------------------------------------------------------------
// TOCOL / TOROW / WRAPROWS / WRAPCOLS / EXPAND
// ---------------------------------------------------------------------------------------------

fn tocol(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(to_line(c, args, false))
}

fn torow(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(to_line(c, args, true))
}

/// TOCOL / TOROW(array, [ignore], [scan_by_column]): ignore 0 = keep all, 1 = skip blanks,
/// 2 = skip errors, 3 = skip both; other values => `#VALUE!`.
fn to_line(c: &CallCtx<'_>, args: &[Arg], row: bool) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let ignore = opt_int(c, args, 1)?.unwrap_or(0.0);
    if !(0.0..=3.0).contains(&ignore) {
        return Err(ErrorKind::Value);
    }
    let ignore = ignore as u8;
    let by_col = opt_flag(c, args, 2)?;
    let arr = if by_col { arr.transpose() } else { arr };
    let data: Vec<Value> = arr
        .data
        .into_iter()
        .filter(|v| match v {
            Value::Empty => ignore & 1 == 0,
            Value::Error(_) => ignore & 2 == 0,
            _ => true,
        })
        .collect();
    let n = data.len();
    let g = if row {
        Grid {
            rows: 1,
            cols: n,
            data,
        }
    } else {
        Grid {
            rows: n,
            cols: 1,
            data,
        }
    };
    if row && n > MAX_COLS_XLSX as usize {
        return Err(ErrorKind::Num);
    }
    Ok(g.into_value())
}

fn wraprows(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(wrap(c, args, true))
}

fn wrapcols(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(wrap(c, args, false))
}

/// WRAPROWS / WRAPCOLS(vector, wrap_count, [pad_with]): `vector` must be a single row or
/// column (`#VALUE!`); wrap_count < 1 => `#NUM!`; the last line is padded with `pad_with`
/// (default `#N/A`).
fn wrap(c: &CallCtx<'_>, args: &[Arg], rows: bool) -> R<Value> {
    let v = grid(c, &args[0])?;
    if v.rows != 1 && v.cols != 1 {
        return Err(ErrorKind::Value);
    }
    let w = arg_num(c, &args[1])?.trunc();
    if w < 1.0 {
        return Err(ErrorKind::Num);
    }
    let pad = opt_pad(c, args, 2);
    let n = v.data.len();
    let w = (w.min(MAX_ROWS_XLSX as f64)) as usize;
    let lines = n.div_ceil(w).max(1);
    let (out_rows, out_cols) = if rows { (lines, w) } else { (w, lines) };
    check_size(out_rows as u64, out_cols as u64)?;
    let mut data = v.data;
    data.resize(lines * w, pad);
    let g = Grid {
        rows: lines,
        cols: w,
        data,
    };
    Ok(if rows { g } else { g.transpose() }.into_value())
}

fn expand(c: &CallCtx<'_>, args: &[Arg]) -> Value {
    done(expand_r(c, args))
}

/// EXPAND(array, rows, [columns], [pad_with]): omitted sizes keep the array's size; a size
/// smaller than the array => `#VALUE!`; new cells hold `pad_with` (default `#N/A`).
fn expand_r(c: &CallCtx<'_>, args: &[Arg]) -> R<Value> {
    let arr = grid(c, &args[0])?;
    let rows = opt_int(c, args, 1)?.unwrap_or(arr.rows as f64);
    let cols = opt_int(c, args, 2)?.unwrap_or(arr.cols as f64);
    let pad = opt_pad(c, args, 3);
    if rows < arr.rows as f64 || cols < arr.cols as f64 {
        return Err(ErrorKind::Value);
    }
    if rows > MAX_ROWS_XLSX as f64 || cols > MAX_COLS_XLSX as f64 {
        return Err(ErrorKind::Num);
    }
    let (rows, cols) = (rows as usize, cols as usize);
    check_size(rows as u64, cols as u64)?;
    let mut data = Vec::with_capacity(rows * cols);
    for r in 0..rows {
        for col in 0..cols {
            data.push(if r < arr.rows && col < arr.cols {
                arr.at(r, col).clone()
            } else {
                pad.clone()
            });
        }
    }
    Ok(Grid { rows, cols, data }.into_value())
}

#[cfg(test)]
mod tests {
    use crate::testutil::*;
    use vg_core::{Arg, ErrorKind, FnFlags, Value};

    fn grid(v: &Value) -> (u32, u32, Vec<Value>) {
        match v {
            Value::Array(a) => (a.rows, a.cols, a.data.clone()),
            other => panic!("not an array: {other:?}"),
        }
    }

    fn nums(rows: &[&[f64]]) -> Value {
        arrv(
            rows.iter()
                .map(|r| r.iter().map(|x| vn(*x)).collect())
                .collect(),
        )
    }

    fn na() -> Value {
        ve(ErrorKind::NA)
    }

    #[test]
    fn registration() {
        let reg = crate::default_registry();
        for (name, file) in [
            ("FILTER", "_xlfn._xlws.FILTER"),
            ("SORT", "_xlfn._xlws.SORT"),
            ("SORTBY", "_xlfn.SORTBY"),
            ("UNIQUE", "_xlfn.UNIQUE"),
            ("SEQUENCE", "_xlfn.SEQUENCE"),
            ("RANDARRAY", "_xlfn.RANDARRAY"),
            ("VSTACK", "_xlfn.VSTACK"),
            ("HSTACK", "_xlfn.HSTACK"),
            ("TAKE", "_xlfn.TAKE"),
            ("DROP", "_xlfn.DROP"),
            ("CHOOSECOLS", "_xlfn.CHOOSECOLS"),
            ("CHOOSEROWS", "_xlfn.CHOOSEROWS"),
            ("TOCOL", "_xlfn.TOCOL"),
            ("TOROW", "_xlfn.TOROW"),
            ("WRAPROWS", "_xlfn.WRAPROWS"),
            ("WRAPCOLS", "_xlfn.WRAPCOLS"),
            ("EXPAND", "_xlfn.EXPAND"),
        ] {
            let s = reg.get(name).expect(name);
            assert_eq!(s.file_name, Some(file));
            assert!(s.flags.contains(FnFlags::ARRAY_NATIVE), "{name}");
            assert_eq!(
                s.flags.contains(FnFlags::VOLATILE),
                name == "RANDARRAY",
                "{name}"
            );
        }
    }

    #[test]
    fn reference_keeps_declared_shape() {
        let mut m = Mock::new();
        m.col("A1", vec![vn(1.0), vn(2.0)]);
        let v = m.call("TAKE", &[r("A1:A4"), n(10.0)]);
        assert_eq!(
            grid(&v),
            (4, 1, vec![vn(1.0), vn(2.0), Value::Empty, Value::Empty])
        );
        // Whole columns clamp to the used range.
        let v = m.call("TOCOL", &[r("A:A")]);
        assert_eq!(grid(&v), (2, 1, vec![vn(1.0), vn(2.0)]));
    }

    #[test]
    fn filter_rows_cols_and_errors() {
        let m = Mock::new();
        let a = nums(&[&[1.0, 2.0], &[3.0, 4.0], &[5.0, 6.0]]);
        let inc = arrv(vec![vec![b_(true)], vec![b_(false)], vec![vn(2.0)]]);
        let v = m.call("FILTER", &[Arg::Val(a.clone()), Arg::Val(inc)]);
        assert_eq!(v, nums(&[&[1.0, 2.0], &[5.0, 6.0]]));
        let v = m.call(
            "FILTER",
            &[Arg::Val(a.clone()), arr(vec![vec![b_(false), b_(true)]])],
        );
        assert_eq!(v, nums(&[&[2.0], &[4.0], &[6.0]]));
        let none = arr(vec![vec![b_(false)], vec![b_(false)], vec![b_(false)]]);
        assert_eq!(
            m.call("FILTER", &[Arg::Val(a.clone()), none.clone()]),
            ve(ErrorKind::Calc)
        );
        assert_eq!(
            m.call("FILTER", &[Arg::Val(a.clone()), none, t("none")]),
            vt("none")
        );
        let bad = arr(vec![vec![b_(true)], vec![b_(true)]]);
        assert_eq!(
            m.call("FILTER", &[Arg::Val(a.clone()), bad]),
            ve(ErrorKind::Value)
        );
        let errs = arr(vec![
            vec![b_(true)],
            vec![ve(ErrorKind::Div0)],
            vec![b_(true)],
        ]);
        assert_eq!(m.call("FILTER", &[Arg::Val(a), errs]), ve(ErrorKind::Div0));
    }

    fn b_(x: bool) -> Value {
        Value::Bool(x)
    }

    #[test]
    fn sort_mixed_and_stable() {
        let m = Mock::new();
        let col = arrv(vec![
            vec![vt("b")],
            vec![Value::Empty],
            vec![b_(true)],
            vec![vn(2.0)],
            vec![ve(ErrorKind::NA)],
            vec![vt("A")],
            vec![vn(-1.0)],
        ]);
        let v = m.call("SORT", &[Arg::Val(col.clone())]);
        assert_eq!(
            grid(&v).2,
            vec![
                vn(-1.0),
                vn(2.0),
                vt("A"),
                vt("b"),
                b_(true),
                na(),
                Value::Empty
            ]
        );
        let v = m.call("SORT", &[Arg::Val(col), n(1.0), n(-1.0)]);
        assert_eq!(
            grid(&v).2,
            vec![
                na(),
                b_(true),
                vt("b"),
                vt("A"),
                vn(2.0),
                vn(-1.0),
                Value::Empty
            ]
        );
        // Stability: equal keys keep their order.
        let a = nums(&[&[1.0, 1.0], &[0.0, 2.0], &[1.0, 3.0], &[0.0, 4.0]]);
        let v = m.call("SORT", &[Arg::Val(a.clone())]);
        assert_eq!(
            v,
            nums(&[&[0.0, 2.0], &[0.0, 4.0], &[1.0, 1.0], &[1.0, 3.0]])
        );
        let v = m.call("SORT", &[Arg::Val(a.clone()), n(1.0), n(-1.0)]);
        assert_eq!(
            v,
            nums(&[&[1.0, 1.0], &[1.0, 3.0], &[0.0, 2.0], &[0.0, 4.0]])
        );
        // Multi-level.
        let v = m.call(
            "SORT",
            &[
                Arg::Val(a.clone()),
                arr(vec![vec![vn(1.0), vn(2.0)]]),
                arr(vec![vec![vn(1.0), vn(-1.0)]]),
            ],
        );
        assert_eq!(
            v,
            nums(&[&[0.0, 4.0], &[0.0, 2.0], &[1.0, 3.0], &[1.0, 1.0]])
        );
        assert_eq!(
            m.call("SORT", &[Arg::Val(a.clone()), n(3.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            m.call("SORT", &[Arg::Val(a.clone()), n(1.0), n(0.0)]),
            ve(ErrorKind::Value)
        );
        let v = m.call(
            "SORT",
            &[
                Arg::Val(nums(&[&[3.0, 1.0, 2.0]])),
                Arg::Missing,
                Arg::Missing,
                b(true),
            ],
        );
        assert_eq!(v, nums(&[&[1.0, 2.0, 3.0]]));
    }

    #[test]
    fn sortby_levels() {
        let m = Mock::new();
        let names = arr(vec![vec![vt("a")], vec![vt("b")], vec![vt("c")]]);
        let k1 = arr(vec![vec![vn(2.0)], vec![vn(1.0)], vec![vn(2.0)]]);
        let k2 = arr(vec![vec![vn(1.0)], vec![vn(0.0)], vec![vn(5.0)]]);
        let v = m.call("SORTBY", &[names.clone(), k1.clone(), n(1.0), k2, n(-1.0)]);
        assert_eq!(grid(&v).2, vec![vt("b"), vt("c"), vt("a")]);
        let v = m.call("SORTBY", &[names.clone(), k1, n(-1.0)]);
        assert_eq!(grid(&v).2, vec![vt("a"), vt("c"), vt("b")]);
        let bad = arr(vec![vec![vn(1.0)], vec![vn(2.0)]]);
        assert_eq!(m.call("SORTBY", &[names, bad]), ve(ErrorKind::Value));
    }

    #[test]
    fn unique_variants() {
        let m = Mock::new();
        let a = arr(vec![
            vec![vt("a")],
            vec![vt("B")],
            vec![vt("A")],
            vec![vn(1.0)],
            vec![vt("c")],
        ]);
        let v = m.call("UNIQUE", std::slice::from_ref(&a));
        assert_eq!(grid(&v).2, vec![vt("a"), vt("B"), vn(1.0), vt("c")]);
        let v = m.call("UNIQUE", &[a.clone(), b(false), b(true)]);
        assert_eq!(grid(&v).2, vec![vt("B"), vn(1.0), vt("c")]);
        let v = m.call(
            "UNIQUE",
            &[arr(vec![vec![vn(1.0), vn(2.0), vn(1.0)]]), b(true)],
        );
        assert_eq!(v, nums(&[&[1.0, 2.0]]));
        let v = m.call(
            "UNIQUE",
            &[arr(vec![vec![vn(1.0)], vec![vn(1.0)]]), b(false), b(true)],
        );
        assert_eq!(v, ve(ErrorKind::Calc));
    }

    #[test]
    fn sequence_and_randarray() {
        let m = Mock::new();
        assert_eq!(
            m.call("SEQUENCE", &[n(2.0), n(3.0)]),
            nums(&[&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]])
        );
        assert_eq!(
            m.call("SEQUENCE", &[n(3.0), Arg::Missing, n(10.0), n(-2.5)]),
            nums(&[&[10.0], &[7.5], &[5.0]])
        );
        assert_eq!(m.call("SEQUENCE", &[n(0.0)]), ve(ErrorKind::Calc));
        assert_eq!(m.call("SEQUENCE", &[n(1_048_577.0)]), ve(ErrorKind::Num));
        assert_eq!(
            m.call("SEQUENCE", &[n(1_048_576.0), n(16_384.0)]),
            ve(ErrorKind::Num)
        );
        // Mock rand() = 0.5.
        assert_eq!(m.call("RANDARRAY", &[n(1.0), n(2.0)]), nums(&[&[0.5, 0.5]]));
        assert_eq!(
            m.call("RANDARRAY", &[n(1.0), n(1.0), n(1.0), n(10.0), b(true)]),
            nums(&[&[6.0]])
        );
        assert_eq!(
            m.call("RANDARRAY", &[n(1.0), n(1.0), n(5.0), n(1.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            m.call("RANDARRAY", &[n(1.0), n(1.0), n(0.5), n(1.0), b(true)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(m.call("RANDARRAY", &[]), nums(&[&[0.5]]));
    }

    #[test]
    fn stacks_pad() {
        let m = Mock::new();
        let v = m.call("VSTACK", &[Arg::Val(nums(&[&[1.0, 2.0]])), n(3.0)]);
        assert_eq!(grid(&v), (2, 2, vec![vn(1.0), vn(2.0), vn(3.0), na()]));
        let v = m.call("HSTACK", &[Arg::Val(nums(&[&[1.0], &[2.0]])), n(3.0)]);
        assert_eq!(grid(&v), (2, 2, vec![vn(1.0), vn(3.0), vn(2.0), na()]));
    }

    #[test]
    fn trimrange_edges() {
        // A2:C5 holds data in B3:B4 and C4 only.
        let mut m = Mock::new();
        m.set("B3", vn(1.0)).set("B4", vn(2.0)).set("C4", vn(3.0));
        let a = r("A1:D6");
        let v = m.call("TRIMRANGE", std::slice::from_ref(&a));
        assert_eq!(
            v,
            arrv(vec![vec![vn(1.0), Value::Empty], vec![vn(2.0), vn(3.0)]])
        );
        // Trim only leading rows / only trailing columns.
        let v = m.call("TRIMRANGE", &[a.clone(), n(1.0), n(0.0)]);
        let (rows, cols, _) = grid(&v);
        assert_eq!((rows, cols), (4, 4));
        let v = m.call("TRIMRANGE", &[a.clone(), n(0.0), n(2.0)]);
        let (rows, cols, _) = grid(&v);
        assert_eq!((rows, cols), (6, 3));
        // Omitted mode arguments default to trimming both ends.
        let v = m.call("TRIMRANGE", &[a.clone(), Arg::Missing, n(2.0)]);
        let (rows, cols, _) = grid(&v);
        assert_eq!((rows, cols), (2, 3));
        assert_eq!(
            m.call("TRIMRANGE", &[a.clone(), n(4.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(m.call("TRIMRANGE", &[r("F1:G3")]), ve(ErrorKind::Ref));
        // Whole-column reference with trailing blanks beyond the used range.
        let v = m.call("TRIMRANGE", &[r("A:C")]);
        assert_eq!(grid(&v).0, 2);
        // Text "" is not blank.
        m.set("E1", vt(""));
        let v = m.call("TRIMRANGE", &[r("E1:F2")]);
        assert_eq!(grid(&v).0, 1);
    }

    #[test]
    fn take_drop_choose() {
        let m = Mock::new();
        let a = Arg::Val(nums(&[
            &[1.0, 2.0, 3.0],
            &[4.0, 5.0, 6.0],
            &[7.0, 8.0, 9.0],
        ]));
        assert_eq!(
            m.call("TAKE", &[a.clone(), n(-1.0), n(2.0)]),
            nums(&[&[7.0, 8.0]])
        );
        assert_eq!(
            m.call("TAKE", &[a.clone(), Arg::Missing, n(-1.0)]),
            nums(&[&[3.0], &[6.0], &[9.0]])
        );
        assert_eq!(m.call("TAKE", &[a.clone(), n(0.0)]), ve(ErrorKind::Calc));
        assert_eq!(
            m.call("DROP", &[a.clone(), n(2.0), n(-2.0)]),
            nums(&[&[7.0]])
        );
        assert_eq!(m.call("DROP", &[a.clone(), n(3.0)]), ve(ErrorKind::Calc));
        assert_eq!(
            m.call("CHOOSECOLS", &[a.clone(), n(-1.0), n(1.0)]),
            nums(&[&[3.0, 1.0], &[6.0, 4.0], &[9.0, 7.0]])
        );
        assert_eq!(
            m.call(
                "CHOOSEROWS",
                &[a.clone(), arr(vec![vec![vn(3.0), vn(3.0)]])]
            ),
            nums(&[&[7.0, 8.0, 9.0], &[7.0, 8.0, 9.0]])
        );
        assert_eq!(
            m.call("CHOOSEROWS", &[a.clone(), n(0.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(m.call("CHOOSECOLS", &[a, n(4.0)]), ve(ErrorKind::Value));
    }

    #[test]
    fn tocol_wrap_expand() {
        let m = Mock::new();
        let a = arr(vec![
            vec![vn(1.0), Value::Empty],
            vec![ve(ErrorKind::Div0), vn(4.0)],
        ]);
        assert_eq!(
            grid(&m.call("TOCOL", std::slice::from_ref(&a))).2,
            vec![vn(1.0), Value::Empty, ve(ErrorKind::Div0), vn(4.0)]
        );
        assert_eq!(
            m.call("TOROW", &[a.clone(), n(3.0), b(true)]),
            nums(&[&[1.0, 4.0]])
        );
        assert_eq!(m.call("TOCOL", &[a.clone(), n(4.0)]), ve(ErrorKind::Value));
        let v = arr(vec![vec![vn(1.0), vn(2.0), vn(3.0), vn(4.0), vn(5.0)]]);
        assert_eq!(
            grid(&m.call("WRAPROWS", &[v.clone(), n(2.0)])),
            (
                3,
                2,
                vec![vn(1.0), vn(2.0), vn(3.0), vn(4.0), vn(5.0), na()]
            )
        );
        assert_eq!(
            grid(&m.call("WRAPCOLS", &[v.clone(), n(2.0), n(0.0)])),
            (
                2,
                3,
                vec![vn(1.0), vn(3.0), vn(5.0), vn(2.0), vn(4.0), vn(0.0)]
            )
        );
        assert_eq!(m.call("WRAPROWS", &[v.clone(), n(0.0)]), ve(ErrorKind::Num));
        assert_eq!(
            m.call("WRAPROWS", &[a.clone(), n(2.0)]),
            ve(ErrorKind::Value)
        );
        assert_eq!(
            grid(&m.call("EXPAND", &[n(1.0), n(2.0), n(2.0)])),
            (2, 2, vec![vn(1.0), na(), na(), na()])
        );
        assert_eq!(m.call("EXPAND", &[a.clone(), n(1.0)]), ve(ErrorKind::Value));
        assert_eq!(
            grid(&m.call("EXPAND", &[a, Arg::Missing, n(3.0), t("-")])).0,
            2
        );
    }
}
