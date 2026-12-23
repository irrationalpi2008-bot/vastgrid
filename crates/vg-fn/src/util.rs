//! Shared argument handling for worksheet functions: coercion, implicit intersection, range
//! iteration, aggregation visitors, Excel criteria (`">=5"`, `"a*"`) and wildcard matching.
//!
//! Conventions used by every family:
//! - A function returns `Value`; internal helpers return `R<T> = Result<T, ErrorKind>` and the
//!   `try_v!` macro turns an `Err(e)` into `Value::Error(e)`.
//! - Numeric results go through [`num`], so no NaN/Inf/-0 ever escapes.
//! - Text results go through [`text`], which enforces the 32,767 UTF-16 unit limit.
use std::cmp::Ordering;
use std::sync::Arc;
use vg_core::coerce;
use vg_core::{
    Arg, ArrayVal, CallCtx, CellRange, CellRef, ErrorKind, Locale, SheetRange, Value,
    MAX_CELL_CHARS,
};

/// Result type of internal helpers; `Err` is the Excel error the function returns.
pub type R<T> = Result<T, ErrorKind>;

/// Unwraps an `R<T>`, returning `Value::Error(e)` from the enclosing function on failure.
#[macro_export]
macro_rules! try_v {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return vg_core::Value::Error(e),
        }
    };
}

/// en-US locale (the only one in v1).
pub fn loc() -> &'static Locale {
    Locale::en_us()
}

/// Normalises a numeric result: NaN/Inf => #NUM!, -0 => 0, denormals => 0.
pub fn num(x: f64) -> Value {
    match num_r(x) {
        Ok(v) => Value::Number(v),
        Err(e) => Value::Error(e),
    }
}

/// Like [`num`] but as a `Result`.
pub fn num_r(x: f64) -> R<f64> {
    if !x.is_finite() {
        Err(ErrorKind::Num)
    } else if x == 0.0 || x.is_subnormal() {
        Ok(0.0)
    } else {
        Ok(x)
    }
}

/// Text result; longer than 32,767 UTF-16 code units => #VALUE!.
pub fn text(s: impl AsRef<str>) -> Value {
    let s = s.as_ref();
    if utf16_len(s) > MAX_CELL_CHARS {
        Value::Error(ErrorKind::Value)
    } else {
        Value::Text(Arc::from(s))
    }
}

/// Length in UTF-16 code units (what Excel's LEN counts).
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// Value::Error(e) helper.
pub fn err(e: ErrorKind) -> Value {
    Value::Error(e)
}

/// Excel's number-to-text conversion as used by concatenation and text functions
/// (`vg_numfmt::number_to_text`, en-US): 15 significant digits, scientific notation for
/// magnitudes >= 1E15 or < 1E-5.
pub fn general_text(x: f64) -> String {
    vg_numfmt::number_to_text(x, loc())
}

/// Coerces a scalar to text the way Excel does for text arguments.
pub fn to_text(v: &Value) -> R<String> {
    match v {
        Value::Empty => Ok(String::new()),
        Value::Number(n) => Ok(general_text(*n)),
        Value::Bool(b) => Ok(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Text(s) => Ok(s.to_string()),
        Value::Error(e) => Err(*e),
        Value::Array(a) => match a.data.first() {
            Some(v) => to_text(v),
            None => Err(ErrorKind::Value),
        },
    }
}

/// Excel arithmetic coercion of a scalar (Empty=0, TRUE=1, numeric text parsed, else #VALUE!).
/// Date/time text ("1/2/2020", "12:30") is also accepted.
pub fn to_num(v: &Value) -> R<f64> {
    match v {
        Value::Array(a) => match a.data.first() {
            Some(v) => to_num(v),
            None => Err(ErrorKind::Value),
        },
        Value::Text(s) => match coerce::to_number(v, loc()) {
            Ok(n) => Ok(n),
            Err(e) => crate::fmt::parse_datetime_text(s).ok_or(e),
        },
        _ => coerce::to_number(v, loc()),
    }
}

/// Boolean coercion (numbers non-zero, "TRUE"/"FALSE" text, Empty=FALSE).
pub fn to_bool(v: &Value) -> R<bool> {
    match v {
        Value::Array(a) => match a.data.first() {
            Some(v) => to_bool(v),
            None => Err(ErrorKind::Value),
        },
        _ => coerce::to_bool(v),
    }
}

/// Reads one cell.
pub fn cell(c: &CallCtx<'_>, sr: &SheetRange, row: u64, col: u32) -> Value {
    c.ctx.value(
        sr.sheet,
        CellRef {
            row: sr.range.r0 + row,
            col: sr.range.c0 + col,
        },
    )
}

/// Collapses an argument to a scalar: single-cell refs read the cell, multi-cell refs use
/// implicit intersection with the current cell (else #VALUE!), arrays yield their first element,
/// Missing yields Empty.
pub fn scalar(c: &CallCtx<'_>, a: &Arg) -> Value {
    match a {
        Arg::Missing => Value::Empty,
        Arg::Val(Value::Array(arr)) => arr.data.first().cloned().unwrap_or(Value::Empty),
        Arg::Val(v) => v.clone(),
        Arg::Ref(sr) => {
            let r = sr.range;
            if r.r0 == r.r1 && r.c0 == r.c1 {
                return c.ctx.value(
                    sr.sheet,
                    CellRef {
                        row: r.r0,
                        col: r.c0,
                    },
                );
            }
            let (sheet, cur) = c.ctx.current();
            if sheet == sr.sheet {
                if r.c0 == r.c1 && (r.r0..=r.r1).contains(&cur.row) {
                    return c.ctx.value(
                        sr.sheet,
                        CellRef {
                            row: cur.row,
                            col: r.c0,
                        },
                    );
                }
                if r.r0 == r.r1 && (r.c0..=r.c1).contains(&cur.col) {
                    return c.ctx.value(
                        sr.sheet,
                        CellRef {
                            row: r.r0,
                            col: cur.col,
                        },
                    );
                }
            }
            Value::Error(ErrorKind::Value)
        }
    }
}

/// Scalar argument coerced to a number. Errors propagate.
pub fn arg_num(c: &CallCtx<'_>, a: &Arg) -> R<f64> {
    to_num(&scalar(c, a))
}

/// Optional numeric argument `i`: absent or Missing => `default`.
pub fn opt_num(c: &CallCtx<'_>, args: &[Arg], i: usize, default: f64) -> R<f64> {
    match args.get(i) {
        None | Some(Arg::Missing) => Ok(default),
        Some(a) => arg_num(c, a),
    }
}

/// Scalar argument coerced to a boolean.
pub fn arg_bool(c: &CallCtx<'_>, a: &Arg) -> R<bool> {
    to_bool(&scalar(c, a))
}

/// Optional boolean argument `i`: absent or Missing => `default`.
pub fn opt_bool(c: &CallCtx<'_>, args: &[Arg], i: usize, default: bool) -> R<bool> {
    match args.get(i) {
        None | Some(Arg::Missing) => Ok(default),
        Some(a) => arg_bool(c, a),
    }
}

/// Scalar argument coerced to text.
pub fn arg_text(c: &CallCtx<'_>, a: &Arg) -> R<String> {
    to_text(&scalar(c, a))
}

/// Optional text argument `i`: absent or Missing => `default`.
pub fn opt_text(c: &CallCtx<'_>, args: &[Arg], i: usize, default: &str) -> R<String> {
    match args.get(i) {
        None | Some(Arg::Missing) => Ok(default.to_string()),
        Some(a) => arg_text(c, a),
    }
}

/// A 2-D view of an argument (reference, array or scalar) with lazy cell reads.
pub enum Area<'a> {
    /// A reference; `used` is the part of `sr` that intersects the sheet's used range.
    Ref {
        c: &'a CallCtx<'a>,
        sr: SheetRange,
        used: Option<CellRange>,
    },
    Arr(Arc<ArrayVal>),
    Scalar(Value),
}

/// Intersection of two ranges.
pub fn intersect(a: CellRange, b: CellRange) -> Option<CellRange> {
    let r0 = a.r0.max(b.r0);
    let r1 = a.r1.min(b.r1);
    let c0 = a.c0.max(b.c0);
    let c1 = a.c1.min(b.c1);
    (r0 <= r1 && c0 <= c1).then_some(CellRange { r0, c0, r1, c1 })
}

impl<'a> Area<'a> {
    /// Builds the view of `a`.
    pub fn of(c: &'a CallCtx<'a>, a: &Arg) -> Area<'a> {
        match a {
            Arg::Ref(sr) => {
                let used = intersect(sr.range, c.ctx.used_range(sr.sheet));
                Area::Ref { c, sr: *sr, used }
            }
            Arg::Val(Value::Array(arr)) => Area::Arr(arr.clone()),
            Arg::Val(v) => Area::Scalar(v.clone()),
            Arg::Missing => Area::Scalar(Value::Empty),
        }
    }
    /// Logical number of rows (a whole column reports its full height).
    pub fn rows(&self) -> u64 {
        match self {
            Area::Ref { sr, .. } => sr.range.rows(),
            Area::Arr(a) => a.rows as u64,
            Area::Scalar(_) => 1,
        }
    }
    /// Logical number of columns.
    pub fn cols(&self) -> u64 {
        match self {
            Area::Ref { sr, .. } => sr.range.cols() as u64,
            Area::Arr(a) => a.cols as u64,
            Area::Scalar(_) => 1,
        }
    }
    /// Rows that can hold data (relative to the area's top): cells beyond are known Empty.
    pub fn eff_rows(&self) -> u64 {
        match self {
            Area::Ref { sr, used, .. } => used.map_or(0, |u| u.r1 - sr.range.r0 + 1),
            _ => self.rows(),
        }
    }
    /// Columns that can hold data (relative to the area's left edge).
    pub fn eff_cols(&self) -> u64 {
        match self {
            Area::Ref { sr, used, .. } => used.map_or(0, |u| (u.c1 - sr.range.c0) as u64 + 1),
            _ => self.cols(),
        }
    }
    /// Cell at (row, col) relative to the top-left; out of bounds => Empty.
    pub fn get(&self, r: u64, col: u64) -> Value {
        match self {
            Area::Ref { c, sr, used } => {
                let row = sr.range.r0 + r;
                let colx = sr.range.c0 as u64 + col;
                match used {
                    Some(u)
                        if row >= u.r0
                            && row <= u.r1
                            && colx >= u.c0 as u64
                            && colx <= u.c1 as u64 =>
                    {
                        c.ctx.value(
                            sr.sheet,
                            CellRef {
                                row,
                                col: colx as u32,
                            },
                        )
                    }
                    _ => Value::Empty,
                }
            }
            Area::Arr(a) => {
                if r < a.rows as u64 && col < a.cols as u64 {
                    a.data[(r * a.cols as u64 + col) as usize].clone()
                } else {
                    Value::Empty
                }
            }
            Area::Scalar(v) => {
                if r == 0 && col == 0 {
                    v.clone()
                } else {
                    Value::Empty
                }
            }
        }
    }
    /// Element `i` of a one-dimensional area (a single row or column), row-major otherwise.
    pub fn get_linear(&self, i: u64) -> Value {
        let cols = self.cols().max(1);
        self.get(i / cols, i % cols)
    }
    /// Total number of cells.
    pub fn len(&self) -> u64 {
        self.rows().saturating_mul(self.cols())
    }
    /// True when the area has no cells.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// True for a reference argument.
    pub fn is_ref(&self) -> bool {
        matches!(self, Area::Ref { .. })
    }
    /// Materialises the cells that can hold data as a dense array (row-major).
    pub fn to_array(&self) -> ArrayVal {
        let rows = self.eff_rows().min(self.rows());
        let cols = self.eff_cols().min(self.cols());
        let mut data = Vec::with_capacity((rows * cols) as usize);
        for r in 0..rows {
            for col in 0..cols {
                data.push(self.get(r, col));
            }
        }
        ArrayVal {
            rows: rows as u32,
            cols: cols as u32,
            data,
        }
    }
}

/// One value seen while visiting the arguments of an aggregate.
#[derive(Debug)]
pub enum Item<'v> {
    /// A scalar typed directly as an argument (or computed by a scalar expression).
    Direct(&'v Value),
    /// A non-empty cell of a reference or an element of an array.
    InRange(&'v Value),
}

/// Visits aggregate arguments: direct scalars as `Item::Direct` (Missing as Direct(Empty)),
/// non-empty cells of references (row-major, via `scan`) and array elements as `Item::InRange`.
/// Return false from `f` to stop.
pub fn visit(c: &CallCtx<'_>, args: &[Arg], f: &mut dyn FnMut(Item<'_>) -> bool) {
    for a in args {
        if !visit_one(c, a, f) {
            return;
        }
    }
}

/// [`visit`] for a single argument; returns false if `f` stopped the visit.
pub fn visit_one(c: &CallCtx<'_>, a: &Arg, f: &mut dyn FnMut(Item<'_>) -> bool) -> bool {
    match a {
        Arg::Missing => f(Item::Direct(&Value::Empty)),
        Arg::Val(Value::Array(arr)) => {
            for v in &arr.data {
                if !f(Item::InRange(v)) {
                    return false;
                }
            }
            true
        }
        Arg::Val(v) => f(Item::Direct(v)),
        Arg::Ref(sr) => {
            let Some(r) = intersect(sr.range, c.ctx.used_range(sr.sheet)) else {
                return true;
            };
            let mut go = true;
            c.ctx.scan(
                &SheetRange {
                    sheet: sr.sheet,
                    range: r,
                },
                &mut |_, v| {
                    if matches!(v, Value::Empty) {
                        return true;
                    }
                    go = f(Item::InRange(v));
                    go
                },
            );
            go
        }
    }
}

/// SUM-style numeric visit: direct scalars are coerced (text parsed, bools 1/0, Missing 0, bad
/// text => #VALUE!), numbers inside references/arrays are used and their text/bools ignored.
/// Errors propagate (first error wins).
pub fn fold_numbers(c: &CallCtx<'_>, args: &[Arg], f: &mut dyn FnMut(f64)) -> R<()> {
    let mut out = Ok(());
    visit(c, args, &mut |it| {
        match it {
            Item::Direct(v) => match to_num(v) {
                Ok(n) => f(n),
                Err(e) => {
                    out = Err(e);
                    return false;
                }
            },
            Item::InRange(Value::Number(n)) => f(*n),
            Item::InRange(Value::Error(e)) => {
                out = Err(*e);
                return false;
            }
            Item::InRange(_) => {}
        }
        true
    });
    out
}

/// Collects numbers with [`fold_numbers`] semantics.
pub fn numbers(c: &CallCtx<'_>, args: &[Arg]) -> R<Vec<f64>> {
    let mut v = Vec::new();
    fold_numbers(c, args, &mut |n| v.push(n))?;
    Ok(v)
}

/// Broadcasts a scalar function over array / multi-cell reference arguments (Excel array
/// lifting). When no argument is an array or multi-cell ref, calls `f` once with scalars.
/// `lift_mask` bit i set means argument i may be lifted (others are passed as scalars).
pub fn lift(c: &CallCtx<'_>, args: &[Arg], lift_mask: u64, f: &dyn Fn(&[Value]) -> Value) -> Value {
    let is_multi = |a: &Arg| match a {
        Arg::Val(Value::Array(_)) => true,
        Arg::Ref(sr) => sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1,
        _ => false,
    };
    let any = args
        .iter()
        .enumerate()
        .any(|(i, a)| i < 64 && lift_mask & (1 << i) != 0 && is_multi(a));
    if !any {
        let vals: Vec<Value> = args.iter().map(|a| scalar(c, a)).collect();
        return f(&vals);
    }
    // Shape = max rows/cols of lifted args (Excel pads mismatches with #N/A).
    let mut arrays: Vec<Option<ArrayVal>> = Vec::with_capacity(args.len());
    let (mut rows, mut cols) = (1u32, 1u32);
    for (i, a) in args.iter().enumerate() {
        if i < 64 && lift_mask & (1 << i) != 0 && is_multi(a) {
            let arr = match a {
                Arg::Val(Value::Array(arr)) => (**arr).clone(),
                Arg::Ref(sr) => {
                    // Materialise the full logical shape, capped to the used range.
                    let ar = Area::of(c, a);
                    // Keep the reference's real shape unless it is huge (whole columns/rows),
                    // in which case only the part that can hold data is materialised.
                    let r = if ar.rows() <= 65_536 {
                        ar.rows()
                    } else {
                        ar.rows().min(ar.eff_rows().max(1))
                    };
                    let cl = if ar.cols() <= 1024 {
                        ar.cols()
                    } else {
                        ar.cols().min(ar.eff_cols().max(1))
                    };
                    let mut data = Vec::with_capacity((r * cl) as usize);
                    for rr in 0..r {
                        for cc in 0..cl {
                            data.push(cell(c, sr, rr, cc as u32));
                        }
                    }
                    ArrayVal {
                        rows: r as u32,
                        cols: cl as u32,
                        data,
                    }
                }
                _ => unreachable!("is_multi checked"),
            };
            rows = rows.max(arr.rows);
            cols = cols.max(arr.cols);
            arrays.push(Some(arr));
        } else {
            arrays.push(None);
        }
    }
    let scalars: Vec<Value> = args
        .iter()
        .zip(&arrays)
        .map(|(a, arr)| {
            if arr.is_none() {
                scalar(c, a)
            } else {
                Value::Empty
            }
        })
        .collect();
    let mut data = Vec::with_capacity(rows as usize * cols as usize);
    let mut buf = scalars.clone();
    for r in 0..rows {
        for col in 0..cols {
            for (i, arr) in arrays.iter().enumerate() {
                if let Some(arr) = arr {
                    buf[i] = array_elem(arr, r, col);
                }
            }
            data.push(f(&buf));
        }
    }
    Value::Array(Arc::new(ArrayVal { rows, cols, data }))
}

/// Whether argument `i` is selected by a per-argument bit mask (bit i = argument i). Past the
/// 64 bits the pattern of the top two bits repeats, so a mask of alternating arguments (the
/// criteria of COUNTIFS / SUMIFS & co., up to 255 arguments) covers every argument; masks with
/// bits 62 and 63 clear select no argument past 63.
pub fn mask_bit(mask: u64, i: usize) -> bool {
    let bit = if i < 64 { i } else { 62 + i % 2 };
    mask & (1 << bit) != 0
}

/// Lifts a function over the inline / computed arrays (`Arg::Val(Value::Array)`) passed in the
/// argument positions of `lift_mask` (see [`mask_bit`]): `f` runs once per element with that
/// argument replaced by the element, and the results form an array (shape = max of the lifted
/// arrays, mismatches padded with #N/A as in [`lift`]). A result that is itself an array keeps
/// its top-left value, as Excel does for nested arrays (unverified). Multi-cell *references* are
/// passed through untouched: the function sees them as ranges or intersects them, so the
/// evaluator converts such references to arrays where Excel lifts them (spilling formulas).
///
/// When no masked argument is an array, `f` is called once with `args` as they are (no
/// allocation).
pub fn lift_arrays(
    c: &CallCtx<'_>,
    args: &[Arg],
    lift_mask: u64,
    f: &dyn Fn(&CallCtx<'_>, &[Arg]) -> Value,
) -> Value {
    let lifted =
        |i: usize, a: &Arg| mask_bit(lift_mask, i) && matches!(a, Arg::Val(Value::Array(_)));
    if !args.iter().enumerate().any(|(i, a)| lifted(i, a)) {
        return f(c, args);
    }
    let (mut rows, mut cols) = (1u32, 1u32);
    let mut arrays: Vec<Option<Arc<ArrayVal>>> = Vec::with_capacity(args.len());
    for (i, a) in args.iter().enumerate() {
        match a {
            Arg::Val(Value::Array(arr)) if lifted(i, a) => {
                rows = rows.max(arr.rows);
                cols = cols.max(arr.cols);
                arrays.push(Some(Arc::clone(arr)));
            }
            _ => arrays.push(None),
        }
    }
    let mut buf = args.to_vec();
    let mut data = Vec::with_capacity(rows as usize * cols as usize);
    for r in 0..rows {
        for col in 0..cols {
            for (i, arr) in arrays.iter().enumerate() {
                if let Some(arr) = arr {
                    buf[i] = Arg::Val(array_elem(arr, r, col));
                }
            }
            data.push(match f(c, &buf) {
                Value::Array(a) => a.data.first().cloned().unwrap_or(Value::Empty),
                v => v,
            });
        }
    }
    Value::Array(Arc::new(ArrayVal { rows, cols, data }))
}

/// Element of an array with Excel broadcasting: a 1-row/1-col array repeats along that axis,
/// out-of-bounds elsewhere is #N/A.
pub fn array_elem(a: &ArrayVal, r: u32, c: u32) -> Value {
    let rr = if a.rows == 1 { 0 } else { r };
    let cc = if a.cols == 1 { 0 } else { c };
    if rr < a.rows && cc < a.cols {
        a.data[(rr * a.cols + cc) as usize].clone()
    } else {
        Value::Error(ErrorKind::NA)
    }
}

/// Case-insensitive text comparison as Excel orders text (lowercase fold).
pub fn cmp_text_ci(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        let ab = a.bytes().map(|c| c.to_ascii_lowercase());
        let bb = b.bytes().map(|c| c.to_ascii_lowercase());
        ab.cmp(bb)
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Case-insensitive equality.
pub fn eq_text_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// True if `pat` contains an unescaped wildcard (`*` or `?`) or `~` escape.
pub fn has_wildcards(pat: &str) -> bool {
    pat.contains(['*', '?', '~'])
}

/// Excel wildcard match: `?` = one char, `*` = any run, `~x` = literal x; case-insensitive;
/// whole-string match.
pub fn wildcard_match(pat: &str, text: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum T {
        Lit(char),
        One,
        Any,
    }
    let mut toks = Vec::new();
    let mut it = pat.chars().flat_map(char::to_lowercase).peekable();
    while let Some(ch) = it.next() {
        match ch {
            '~' => match it.peek() {
                Some(&n) if n == '*' || n == '?' || n == '~' => {
                    toks.push(T::Lit(n));
                    it.next();
                }
                _ => toks.push(T::Lit('~')),
            },
            '*' => {
                if toks.last() != Some(&T::Any) {
                    toks.push(T::Any)
                }
            }
            '?' => toks.push(T::One),
            c => toks.push(T::Lit(c)),
        }
    }
    let s: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    // Iterative glob matching with backtracking to the last '*'.
    let (mut p, mut i) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while i < s.len() {
        if p < toks.len() {
            match toks[p] {
                T::Any => {
                    star = Some((p, i));
                    p += 1;
                    continue;
                }
                T::One => {
                    p += 1;
                    i += 1;
                    continue;
                }
                T::Lit(ch) if ch == s[i] => {
                    p += 1;
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, si)) => {
                p = sp + 1;
                i = si + 1;
                star = Some((sp, si + 1));
            }
            None => return false,
        }
    }
    toks[p..].iter().all(|t| *t == T::Any)
}

/// Comparison operator of a criterion.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CritOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Right-hand side of a criterion.
#[derive(Clone, Debug, PartialEq)]
pub enum CritVal {
    Num(f64),
    Bool(bool),
    Err(ErrorKind),
    /// Text (lower-cased); `wild` when it contains wildcards (only for = and <>).
    Text {
        s: String,
        wild: bool,
    },
    /// "=" or "<>" with nothing after it.
    Blank,
}

/// A parsed *IF(S) criterion such as `">=5"`, `"<>x"`, `"a*"`, `5`, `TRUE`.
#[derive(Clone, Debug, PartialEq)]
pub struct Criteria {
    pub op: CritOp,
    pub val: CritVal,
}

impl Criteria {
    /// Parses a criterion value (already collapsed to a scalar).
    pub fn parse(v: &Value) -> Criteria {
        let eq = |val| Criteria {
            op: CritOp::Eq,
            val,
        };
        match v {
            Value::Number(n) => eq(CritVal::Num(*n)),
            Value::Bool(b) => eq(CritVal::Bool(*b)),
            Value::Error(e) => eq(CritVal::Err(*e)),
            // An empty criteria cell behaves like 0 (unverified) — Excel matches nothing blank.
            Value::Empty => eq(CritVal::Num(0.0)),
            Value::Array(a) => Criteria::parse(a.data.first().unwrap_or(&Value::Empty)),
            Value::Text(s) => {
                let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
                    (CritOp::Ge, r)
                } else if let Some(r) = s.strip_prefix("<=") {
                    (CritOp::Le, r)
                } else if let Some(r) = s.strip_prefix("<>") {
                    (CritOp::Ne, r)
                } else if let Some(r) = s.strip_prefix('=') {
                    (CritOp::Eq, r)
                } else if let Some(r) = s.strip_prefix('>') {
                    (CritOp::Gt, r)
                } else if let Some(r) = s.strip_prefix('<') {
                    (CritOp::Lt, r)
                } else {
                    (CritOp::Eq, &s[..])
                };
                let had_op = rest.len() != s.len();
                let val = if rest.is_empty() {
                    if had_op {
                        CritVal::Blank
                    } else {
                        // "" criterion: matches empty cells and empty text.
                        CritVal::Blank
                    }
                } else if let Some(n) = coerce::parse_number_text(rest, loc())
                    .or_else(|| crate::fmt::parse_datetime_text(rest))
                {
                    CritVal::Num(n)
                } else if rest.eq_ignore_ascii_case("TRUE") {
                    CritVal::Bool(true)
                } else if rest.eq_ignore_ascii_case("FALSE") {
                    CritVal::Bool(false)
                } else if let Some(e) = ErrorKind::parse(rest) {
                    CritVal::Err(e)
                } else {
                    let wild = matches!(op, CritOp::Eq | CritOp::Ne) && has_wildcards(rest);
                    CritVal::Text {
                        s: rest.to_lowercase(),
                        wild,
                    }
                };
                Criteria { op, val }
            }
        }
    }

    /// Does a cell value satisfy the criterion?
    pub fn matches(&self, v: &Value) -> bool {
        let ord_ok = |o: Ordering| match self.op {
            CritOp::Eq => o == Ordering::Equal,
            CritOp::Ne => o != Ordering::Equal,
            CritOp::Lt => o == Ordering::Less,
            CritOp::Le => o != Ordering::Greater,
            CritOp::Gt => o == Ordering::Greater,
            CritOp::Ge => o != Ordering::Less,
        };
        // Type mismatch: only <> matches.
        let mismatch = self.op == CritOp::Ne;
        match &self.val {
            CritVal::Blank => {
                let blank = match v {
                    Value::Empty => true,
                    Value::Text(s) => s.is_empty(),
                    _ => false,
                };
                match self.op {
                    CritOp::Eq => blank,
                    // "<>" counts non-empty cells (cells holding "" count as non-empty).
                    CritOp::Ne => !matches!(v, Value::Empty),
                    _ => false,
                }
            }
            CritVal::Num(x) => {
                let n = match v {
                    Value::Number(n) => Some(*n),
                    // Numeric text matches numeric criteria for equality only.
                    Value::Text(s) if self.op == CritOp::Eq || self.op == CritOp::Ne => {
                        coerce::parse_number_text(s, loc())
                    }
                    _ => None,
                };
                match n {
                    Some(n) => {
                        let o = if coerce::num_eq15(n, *x) {
                            Ordering::Equal
                        } else {
                            n.total_cmp(x)
                        };
                        ord_ok(o)
                    }
                    None => mismatch,
                }
            }
            CritVal::Bool(b) => match v {
                Value::Bool(x) => ord_ok(x.cmp(b)),
                _ => mismatch,
            },
            CritVal::Err(e) => match v {
                Value::Error(x) => match self.op {
                    CritOp::Eq => x == e,
                    CritOp::Ne => x != e,
                    _ => false,
                },
                _ => mismatch,
            },
            CritVal::Text { s, wild } => {
                let t: &str = match v {
                    Value::Text(t) => t,
                    Value::Empty => "",
                    _ => return mismatch,
                };
                if *wild {
                    let m = wildcard_match(s, t);
                    if self.op == CritOp::Eq {
                        m
                    } else {
                        !m
                    }
                } else if matches!(v, Value::Empty) && self.op != CritOp::Ne {
                    false
                } else {
                    ord_ok(cmp_text_ci(t, s))
                }
            }
        }
    }
}

/// Truncates toward zero and checks the result fits `i64` (else #NUM!).
pub fn to_int(x: f64) -> R<i64> {
    let t = x.trunc();
    if t.abs() < 9.0e18 {
        Ok(t as i64)
    } else {
        Err(ErrorKind::Num)
    }
}

/// Shorthand for building an argument-list `FnSpec`.
pub const fn spec(
    name: &'static str,
    min_args: u8,
    max_args: u8,
    imp: vg_core::FnImpl,
) -> vg_core::FnSpec {
    vg_core::FnSpec {
        name,
        min_args,
        max_args,
        flags: vg_core::FnFlags::NONE,
        file_name: None,
        imp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_text_cases() {
        assert_eq!(general_text(1.0), "1");
        assert_eq!(general_text(-2.5), "-2.5");
        assert_eq!(general_text(0.1 + 0.2), "0.3");
        assert_eq!(general_text(1.0 / 3.0), "0.333333333333333");
        assert_eq!(general_text(123456789012345.0), "123456789012345");
        assert_eq!(general_text(1e15), "1E+15");
        assert_eq!(general_text(1234567890123456.0), "1.23456789012346E+15");
        assert_eq!(general_text(0.00001), "0.00001");
        assert_eq!(general_text(0.000001), "1E-06");
        assert_eq!(general_text(100.0), "100");
        assert_eq!(general_text(-0.0), "0");
    }

    #[test]
    fn wildcard_cases() {
        assert!(wildcard_match("a*", "Apple"));
        assert!(wildcard_match("*e", "apple"));
        assert!(wildcard_match("a?ple", "APPLE"));
        assert!(!wildcard_match("a?ple", "aple"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("~*", "*"));
        assert!(!wildcard_match("~*", "a"));
        assert!(wildcard_match("a~?b", "a?b"));
        assert!(wildcard_match("*a*b*", "xxaYYbzz"));
        assert!(!wildcard_match("*a*b", "xxaYYbzz"));
        assert!(wildcard_match("~~", "~"));
    }

    #[test]
    fn criteria_cases() {
        let t = |s: &str| Value::Text(Arc::from(s));
        let c = Criteria::parse(&t(">=5"));
        assert!(c.matches(&Value::Number(5.0)));
        assert!(!c.matches(&Value::Number(4.0)));
        assert!(!c.matches(&t("6")));
        let c = Criteria::parse(&Value::Number(5.0));
        assert!(c.matches(&t("5")));
        let c = Criteria::parse(&t("<>x"));
        assert!(c.matches(&t("y")));
        assert!(!c.matches(&t("X")));
        assert!(c.matches(&Value::Number(1.0)));
        assert!(c.matches(&Value::Empty));
        let c = Criteria::parse(&t("a*"));
        assert!(c.matches(&t("apple")));
        assert!(!c.matches(&Value::Number(1.0)));
        let c = Criteria::parse(&t("="));
        assert!(c.matches(&Value::Empty));
        assert!(!c.matches(&Value::Number(0.0)));
        let c = Criteria::parse(&t("<>"));
        assert!(!c.matches(&Value::Empty));
        assert!(c.matches(&t("")));
        let c = Criteria::parse(&t(">b"));
        assert!(c.matches(&t("C")));
        assert!(!c.matches(&t("a")));
        assert!(!c.matches(&Value::Number(5.0)));
        let c = Criteria::parse(&Value::Bool(true));
        assert!(c.matches(&Value::Bool(true)));
        assert!(!c.matches(&Value::Number(1.0)));
    }

    #[test]
    fn num_normalises() {
        assert_eq!(num(-0.0), Value::Number(0.0));
        assert_eq!(num(f64::NAN), Value::Error(ErrorKind::Num));
        assert_eq!(num(f64::INFINITY), Value::Error(ErrorKind::Num));
        assert_eq!(num(f64::MIN_POSITIVE / 2.0), Value::Number(0.0));
    }

    #[test]
    fn text_limit() {
        assert!(matches!(text("a".repeat(32767)), Value::Text(_)));
        assert_eq!(text("a".repeat(32768)), Value::Error(ErrorKind::Value));
        assert_eq!(utf16_len("a😀"), 3);
    }

    #[test]
    fn mask_bit_cases() {
        assert!(mask_bit(0b10, 1) && !mask_bit(0b10, 0) && !mask_bit(0b10, 64));
        assert!(mask_bit(u64::MAX, 200));
        let odd = 0xAAAA_AAAA_AAAA_AAAA;
        let even_from_2 = 0x5555_5555_5555_5554;
        for i in [1usize, 63, 65, 253] {
            assert!(mask_bit(odd, i) && !mask_bit(odd, i - 1), "odd {i}");
            assert!(
                mask_bit(even_from_2, i + 1) && !mask_bit(even_from_2, i),
                "even {i}"
            );
        }
    }

    #[test]
    fn lift_arrays_past_64_arguments() {
        use crate::testutil::{arr, n, vn, Mock};
        let m = Mock::new();
        let c = CallCtx { ctx: &m };
        let mut args = vec![n(0.0); 66];
        args[65] = arr(vec![vec![vn(1.0)], vec![vn(2.0)]]);
        // Number(1) when called with an element, Number(0) when called with the whole array.
        let last = |_: &CallCtx<'_>, a: &[Arg]| match &a[65] {
            Arg::Val(Value::Array(_)) => Value::Number(0.0),
            _ => Value::Number(1.0),
        };
        let lifted = lift_arrays(&c, &args, 0xAAAA_AAAA_AAAA_AAAA, &last);
        assert!(
            matches!(&lifted, Value::Array(a) if a.rows == 2),
            "{lifted:?}"
        );
        assert_eq!(lift_arrays(&c, &args, 0b10, &last), Value::Number(0.0));
    }

    #[test]
    fn lift_arrays_cases() {
        use crate::testutil::{arr, arrv, n, r, vn, Mock};
        let mut m = Mock::new();
        m.col("A1", vec![vn(1.0), vn(2.0), vn(3.0)]);
        let c = CallCtx { ctx: &m };
        // Sum of the scalar arguments; a multi-cell reference counts as -1.
        let f = |c: &CallCtx<'_>, a: &[Arg]| {
            let mut s = 0.0;
            for x in a {
                s += match x {
                    Arg::Ref(sr) if sr.range.r0 != sr.range.r1 => -1.0,
                    x => to_num(&scalar(c, x)).unwrap_or(0.0),
                };
            }
            Value::Number(s)
        };
        // No array: one call with the arguments as they are.
        assert_eq!(lift_arrays(&c, &[n(1.0), n(2.0)], 0b11, &f), vn(3.0));
        // References are passed through untouched, even in lifted positions.
        assert_eq!(lift_arrays(&c, &[r("A1:A3"), n(2.0)], 0b11, &f), vn(1.0));
        // Arrays outside the mask are not lifted.
        let row = arr(vec![vec![vn(1.0), vn(2.0)]]);
        assert_eq!(lift_arrays(&c, &[row.clone(), n(5.0)], 0b10, &f), vn(6.0));
        // Lifted: broadcast a row against a column, pad mismatches with #N/A.
        let col = arr(vec![vec![vn(10.0)], vec![vn(20.0)]]);
        assert_eq!(
            lift_arrays(&c, &[row.clone(), col], 0b11, &f),
            arrv(vec![vec![vn(11.0), vn(12.0)], vec![vn(21.0), vn(22.0)]])
        );
        let three = arr(vec![vec![vn(1.0), vn(1.0), vn(1.0)]]);
        let g = |_: &CallCtx<'_>, a: &[Arg]| match &a[0] {
            Arg::Val(v) => v.clone(),
            _ => Value::Empty,
        };
        assert_eq!(
            lift_arrays(&c, &[row, three], 0b11, &g),
            arrv(vec![vec![vn(1.0), vn(2.0), Value::Error(ErrorKind::NA)]])
        );
        // A nested array result keeps its top-left value.
        let h = |_: &CallCtx<'_>, a: &[Arg]| match &a[0] {
            Arg::Val(v) => arrv(vec![vec![v.clone(), vn(0.0)]]),
            _ => Value::Empty,
        };
        let col = arr(vec![vec![vn(7.0)], vec![vn(8.0)]]);
        assert_eq!(
            lift_arrays(&c, &[col], 0b1, &h),
            arrv(vec![vec![vn(7.0)], vec![vn(8.0)]])
        );
    }
}
