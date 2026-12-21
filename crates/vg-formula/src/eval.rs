//! Evaluator: Excel operator semantics, special forms (IF, IFS, IFERROR, IFNA, CHOOSE, SWITCH),
//! reference-returning OFFSET/INDIRECT/INDEX, and the `EvalCtx` handed to vg-fn functions.
use crate::parse::MAX_COL;
use crate::{BinOp, Expr, ParseCtx, RefExpr, RefKind, UnOp};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::sync::Arc;
use vg_core::coerce::{num_eq15, to_number};
use vg_core::{
    Arg, ArrayVal, CallCtx, Cancel, CellProvider, CellRange, CellRef, DateSystem, ErrorKind,
    EvalCtx, FnFlags, Locale, Registry, SheetId, SheetRange, Value, MAX_CELL_CHARS, MAX_ROWS_XLSX,
};

/// Cell storage seen by an evaluation: the engine (formula cells + provider) or the provider
/// alone (standalone evaluation).
pub(crate) trait Host {
    /// Value of a cell; may flag `ev` as aborted when the cell is an uncomputed formula.
    fn cell(&self, ev: &Ev<'_>, s: SheetId, at: CellRef) -> Value;
    /// Non-empty cells of `sr` (already clamped to the used range), row-major.
    fn scan(&self, ev: &Ev<'_>, sr: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool);
    /// Bounding box of data incl. formula cells.
    fn used_range(&self, s: SheetId) -> CellRange;
    /// Memoised result of a range aggregate in the current data version.
    fn memo_get(&self, _key: &str) -> Option<Value> {
        None
    }
    /// Stores a memoised range aggregate.
    fn memo_put(&self, _key: String, _v: Value) {}
}

/// Host over a bare `CellProvider`.
pub(crate) struct ProviderHost<'a>(pub &'a dyn CellProvider);

impl Host for ProviderHost<'_> {
    fn cell(&self, _ev: &Ev<'_>, s: SheetId, at: CellRef) -> Value {
        self.0.value(s, at)
    }
    fn scan(&self, ev: &Ev<'_>, sr: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let cancel = ev.cancel.cloned().unwrap_or_default();
        let _ = self.0.scan(sr.sheet, sr.range, &cancel, f);
    }
    fn used_range(&self, s: SheetId) -> CellRange {
        self.0.used_range(s)
    }
}

/// Random source: a fixed value (tests) or a xorshift generator.
pub(crate) enum Rand {
    Fixed(f64),
    Xor(Cell<u64>),
}

/// One evaluation of one formula at one cell.
pub(crate) struct Ev<'a> {
    pub p: &'a dyn CellProvider,
    pub host: &'a dyn Host,
    pub reg: &'a Registry,
    pub sheet: SheetId,
    pub at: CellRef,
    pub now: f64,
    pub rand: Rand,
    pub cancel: Option<&'a Cancel>,
    /// Set when a needed formula cell was not computed yet (the engine retries later).
    pub aborted: Cell<bool>,
    /// References resolved during evaluation (dynamic dependency discovery).
    pub deps: RefCell<Vec<SheetRange>>,
    /// A volatile function was called.
    pub volatile: Cell<bool>,
    /// Offset applied to relative references (formula blocks evaluate one template).
    pub shift: (i64, i64),
}

/// Internal evaluation result: a value or reference(s).
#[derive(Clone, Debug)]
pub(crate) enum R {
    V(Value),
    Ref(SheetRange),
    Union(Vec<SheetRange>),
}

fn verr(e: ErrorKind) -> Value {
    Value::Error(e)
}

/// NaN/Inf => #NUM!, -0 and denormals => 0.
pub(crate) fn norm_num(x: f64) -> Value {
    if !x.is_finite() {
        verr(ErrorKind::Num)
    } else if x == 0.0 || x.is_subnormal() {
        Value::Number(0.0)
    } else {
        Value::Number(x)
    }
}

/// Excel "General" text for numbers in concatenation (15 significant digits). Mirrors
/// `vg_fn::util::general_text`; to be replaced by `vg_numfmt::format_general` when WP3 lands.
pub(crate) fn general_text(x: f64) -> String {
    if x == 0.0 || !x.is_finite() {
        return "0".into();
    }
    let s = format!("{:.14e}", x);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let sign = if neg { "-" } else { "" };
    if !(-5..15).contains(&exp) {
        let (first, rest) = digits.split_at(1);
        let m = if rest.is_empty() {
            first.to_string()
        } else {
            format!("{first}.{rest}")
        };
        let esign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{m}E{esign}{:02}", exp.abs());
    }
    if exp >= 0 {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            format!("{sign}{digits}{}", "0".repeat(int_len - digits.len()))
        } else {
            format!("{sign}{}.{}", &digits[..int_len], &digits[int_len..])
        }
    } else {
        format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
    }
}

fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

fn to_text(v: &Value) -> Result<Arc<str>, ErrorKind> {
    match v {
        Value::Empty => Ok(Arc::from("")),
        Value::Number(n) => Ok(Arc::from(general_text(*n))),
        Value::Bool(b) => Ok(Arc::from(if *b { "TRUE" } else { "FALSE" })),
        Value::Text(s) => Ok(s.clone()),
        Value::Error(e) => Err(*e),
        Value::Array(_) => Err(ErrorKind::Value),
    }
}

fn num_of(v: &Value) -> Result<f64, ErrorKind> {
    to_number(v, Locale::en_us())
}

fn bool_of(v: &Value) -> Result<bool, ErrorKind> {
    vg_core::coerce::to_bool(v)
}

/// Excel comparison of two scalars (Empty adapts to the other side's type).
pub(crate) fn compare(a: &Value, b: &Value) -> Result<Ordering, ErrorKind> {
    if let Value::Error(e) = a {
        return Err(*e);
    }
    if let Value::Error(e) = b {
        return Err(*e);
    }
    let empty_as = |other: &Value| match other {
        Value::Number(_) => Value::Number(0.0),
        Value::Text(_) => Value::Text(Arc::from("")),
        Value::Bool(_) => Value::Bool(false),
        _ => Value::Empty,
    };
    let (a2, b2);
    let (a, b) = match (a, b) {
        (Value::Empty, Value::Empty) => return Ok(Ordering::Equal),
        (Value::Empty, o) => {
            a2 = empty_as(o);
            (&a2, o)
        }
        (o, Value::Empty) => {
            b2 = empty_as(o);
            (o, &b2)
        }
        _ => (a, b),
    };
    let rank = |v: &Value| match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        _ => 3,
    };
    Ok(match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if num_eq15(*x, *y) {
                Ordering::Equal
            } else {
                x.total_cmp(y)
            }
        }
        (Value::Text(x), Value::Text(y)) => {
            if x.is_ascii() && y.is_ascii() {
                x.bytes()
                    .map(|c| c.to_ascii_lowercase())
                    .cmp(y.bytes().map(|c| c.to_ascii_lowercase()))
            } else {
                x.to_lowercase().cmp(&y.to_lowercase())
            }
        }
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    })
}

fn arith(op: BinOp, a: &Value, b: &Value, snap: bool) -> Value {
    let x = match num_of(a) {
        Ok(x) => x,
        Err(e) => return verr(e),
    };
    let y = match num_of(b) {
        Ok(y) => y,
        Err(e) => return verr(e),
    };
    let r = match op {
        BinOp::Add | BinOp::Sub => {
            let r = if op == BinOp::Add { x + y } else { x - y };
            // Excel snaps a final +/- result that is within ~1e-15 relative of zero.
            if snap && r != 0.0 && r.abs() <= x.abs().max(y.abs()) * 1e-15 {
                0.0
            } else {
                r
            }
        }
        BinOp::Mul => x * y,
        BinOp::Div => {
            if y == 0.0 {
                return verr(ErrorKind::Div0);
            }
            x / y
        }
        BinOp::Pow => return pow(x, y),
        _ => return verr(ErrorKind::Value),
    };
    norm_num(r)
}

/// Excel's ^ operator.
pub(crate) fn pow(x: f64, y: f64) -> Value {
    if x == 0.0 {
        if y == 0.0 {
            return verr(ErrorKind::Num);
        }
        if y < 0.0 {
            return verr(ErrorKind::Div0);
        }
        return Value::Number(0.0);
    }
    if x < 0.0 && y.fract() != 0.0 {
        return verr(ErrorKind::Num);
    }
    norm_num(libm::pow(x, y))
}

fn scalar_binop(op: BinOp, a: &Value, b: &Value, snap: bool) -> Value {
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Pow => arith(op, a, b, snap),
        BinOp::Concat => {
            let x = match to_text(a) {
                Ok(x) => x,
                Err(e) => return verr(e),
            };
            let y = match to_text(b) {
                Ok(y) => y,
                Err(e) => return verr(e),
            };
            if utf16_len(&x) + utf16_len(&y) > MAX_CELL_CHARS {
                return verr(ErrorKind::Value);
            }
            let mut s = String::with_capacity(x.len() + y.len());
            s.push_str(&x);
            s.push_str(&y);
            Value::Text(Arc::from(s))
        }
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            match compare(a, b) {
                Err(e) => verr(e),
                Ok(o) => Value::Bool(match op {
                    BinOp::Eq => o == Ordering::Equal,
                    BinOp::Ne => o != Ordering::Equal,
                    BinOp::Lt => o == Ordering::Less,
                    BinOp::Le => o != Ordering::Greater,
                    BinOp::Gt => o == Ordering::Greater,
                    _ => o != Ordering::Less,
                }),
            }
        }
        _ => verr(ErrorKind::Value),
    }
}

/// Element (r, c) with Excel broadcasting (1-wide axes repeat, else #N/A out of bounds).
fn elem(a: &ArrayVal, r: u32, c: u32) -> Value {
    let rr = if a.rows == 1 { 0 } else { r };
    let cc = if a.cols == 1 { 0 } else { c };
    if rr < a.rows && cc < a.cols {
        a.data[(rr as usize) * a.cols as usize + cc as usize].clone()
    } else {
        verr(ErrorKind::NA)
    }
}

/// Applies `f` elementwise when either side is an array.
pub(crate) fn broadcast2(a: &Value, b: &Value, f: &dyn Fn(&Value, &Value) -> Value) -> Value {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            let rows = x.rows.max(y.rows);
            let cols = x.cols.max(y.cols);
            let mut data = Vec::with_capacity(rows as usize * cols as usize);
            for r in 0..rows {
                for c in 0..cols {
                    data.push(f(&elem(x, r, c), &elem(y, r, c)));
                }
            }
            Value::Array(Arc::new(ArrayVal { rows, cols, data }))
        }
        (Value::Array(x), s) => map_arr(x, &|v| f(v, s)),
        (s, Value::Array(y)) => map_arr(y, &|v| f(s, v)),
        _ => f(a, b),
    }
}

fn map_arr(x: &ArrayVal, f: &dyn Fn(&Value) -> Value) -> Value {
    Value::Array(Arc::new(ArrayVal {
        rows: x.rows,
        cols: x.cols,
        data: x.data.iter().map(f).collect(),
    }))
}

fn map1(v: &Value, f: &dyn Fn(&Value) -> Value) -> Value {
    match v {
        Value::Array(x) => map_arr(x, f),
        _ => f(v),
    }
}

fn first_of(v: Value) -> Value {
    match v {
        Value::Array(a) => a.data.first().cloned().unwrap_or(verr(ErrorKind::Value)),
        v => v,
    }
}

/// Rows covered by a whole-column reference on `sheet`.
fn whole_col_last_row(used: CellRange) -> u64 {
    (MAX_ROWS_XLSX - 1).max(used.r1)
}

impl<'a> Ev<'a> {
    pub(crate) fn new(
        p: &'a dyn CellProvider,
        host: &'a dyn Host,
        reg: &'a Registry,
        sheet: SheetId,
        at: CellRef,
        now: f64,
        rand: Rand,
    ) -> Self {
        Ev {
            p,
            host,
            reg,
            sheet,
            at,
            now,
            rand,
            cancel: None,
            aborted: Cell::new(false),
            deps: RefCell::new(Vec::new()),
            volatile: Cell::new(false),
            shift: (0, 0),
        }
    }

    fn dep(&self, sr: SheetRange) {
        let mut d = self.deps.borrow_mut();
        if d.len() < 4096 && !d.contains(&sr) {
            d.push(sr);
        }
    }

    /// Evaluates a whole formula and collapses the result to a cell value.
    pub(crate) fn eval_formula(&self, e: &Expr) -> Value {
        let r = self.eval(e, true, true);
        let v = match r {
            R::V(v) => first_of(v),
            R::Ref(sr) => {
                let r = sr.range;
                let hit = (r.c0 == r.c1 && (r.r0..=r.r1).contains(&self.at.row))
                    || (r.r0 == r.r1 && (r.c0..=r.c1).contains(&self.at.col));
                if hit {
                    self.intersect_value(&sr)
                } else {
                    // No intersection: Excel 365 would spill; show the top-left cell.
                    self.cell_value(
                        sr.sheet,
                        CellRef {
                            row: r.r0,
                            col: r.c0,
                        },
                    )
                }
            }
            R::Union(_) => verr(ErrorKind::Value),
        };
        match v {
            Value::Empty => Value::Number(0.0),
            Value::Number(n) => norm_num(n),
            v => v,
        }
    }

    pub(crate) fn resolve(&self, r: &RefExpr) -> Result<SheetRange, ErrorKind> {
        let shifted;
        let r = if self.shift != (0, 0) {
            match crate::shift::shift_ref_kind(&r.kind, self.shift.0, self.shift.1) {
                Some(kind) => {
                    shifted = RefExpr {
                        sheet: r.sheet.clone(),
                        kind,
                    };
                    &shifted
                }
                None => return Err(ErrorKind::Ref),
            }
        } else {
            r
        };
        let sheet = match &r.sheet {
            None => self.sheet,
            Some(name) => self.p.sheet_id(name).ok_or(ErrorKind::Ref)?,
        };
        let range = match &r.kind {
            RefKind::Cell { row, col } => CellRange {
                r0: row.idx,
                c0: col.idx as u32,
                r1: row.idx,
                c1: col.idx as u32,
            },
            RefKind::Range { r0, c0, r1, c1 } => CellRange::new(
                CellRef {
                    row: r0.idx,
                    col: c0.idx as u32,
                },
                CellRef {
                    row: r1.idx,
                    col: c1.idx as u32,
                },
            ),
            RefKind::Cols { c0, c1 } => {
                let (a, b) = (c0.idx.min(c1.idx), c0.idx.max(c1.idx));
                // Dependency covers every row, even beyond the current used range.
                self.dep(SheetRange {
                    sheet,
                    range: CellRange {
                        r0: 0,
                        c0: a as u32,
                        r1: u64::MAX,
                        c1: b as u32,
                    },
                });
                CellRange {
                    r0: 0,
                    c0: a as u32,
                    r1: whole_col_last_row(self.host.used_range(sheet)),
                    c1: b as u32,
                }
            }
            RefKind::Rows { r0, r1 } => CellRange {
                r0: r0.idx.min(r1.idx),
                c0: 0,
                r1: r0.idx.max(r1.idx),
                c1: MAX_COL as u32,
            },
        };
        let sr = SheetRange { sheet, range };
        self.dep(sr);
        Ok(sr)
    }

    /// Implicit intersection of a multi-cell reference with the formula's cell.
    fn intersect_value(&self, sr: &SheetRange) -> Value {
        let r = sr.range;
        if r.r0 == r.r1 && r.c0 == r.c1 {
            return self.cell_value(
                sr.sheet,
                CellRef {
                    row: r.r0,
                    col: r.c0,
                },
            );
        }
        if r.c0 == r.c1 && (r.r0..=r.r1).contains(&self.at.row) {
            return self.cell_value(
                sr.sheet,
                CellRef {
                    row: self.at.row,
                    col: r.c0,
                },
            );
        }
        if r.r0 == r.r1 && (r.c0..=r.c1).contains(&self.at.col) {
            return self.cell_value(
                sr.sheet,
                CellRef {
                    row: r.r0,
                    col: self.at.col,
                },
            );
        }
        verr(ErrorKind::Value)
    }

    fn cell_value(&self, s: SheetId, at: CellRef) -> Value {
        self.host.cell(self, s, at)
    }

    /// Materialises a reference as an array (clamped to the used range).
    fn ref_array(&self, sr: &SheetRange) -> Value {
        let r = sr.range;
        if r.r0 == r.r1 && r.c0 == r.c1 {
            return self.cell_value(
                sr.sheet,
                CellRef {
                    row: r.r0,
                    col: r.c0,
                },
            );
        }
        let used = self.host.used_range(sr.sheet);
        let r1 = r.r1.min(used.r1.max(r.r0));
        let c1 = r.c1.min(used.c1.max(r.c0));
        let rows = (r1 - r.r0 + 1).min(u32::MAX as u64) as u32;
        let cols = c1 - r.c0 + 1;
        let total = rows as u64 * cols as u64;
        if total > 50_000_000 {
            return verr(ErrorKind::Num);
        }
        let mut data = vec![Value::Empty; total as usize];
        let clamped = SheetRange {
            sheet: sr.sheet,
            range: CellRange {
                r0: r.r0,
                c0: r.c0,
                r1,
                c1,
            },
        };
        self.host.scan(self, &clamped, &mut |at, v| {
            let i = (at.row - r.r0) as usize * cols as usize + (at.col - r.c0) as usize;
            if let Some(slot) = data.get_mut(i) {
                *slot = v.clone();
            }
            true
        });
        Value::Array(Arc::new(ArrayVal { rows, cols, data }))
    }

    /// Converts an evaluation result to an operand value (scalar or array).
    fn operand(&self, r: R, sc: bool) -> Value {
        match r {
            R::V(v) => v,
            R::Ref(sr) => {
                if sc {
                    self.intersect_value(&sr)
                } else {
                    self.ref_array(&sr)
                }
            }
            R::Union(_) => verr(ErrorKind::Value),
        }
    }

    fn scalar(&self, e: &Expr, sc: bool) -> Value {
        let r = self.eval(e, sc, false);
        match r {
            R::Ref(sr) => self.intersect_value(&sr),
            r => first_of(self.operand(r, sc)),
        }
    }

    /// `sc` = scalar context (top level: refs implicitly intersect), `top` = node is the
    /// formula's root (enables +/- snapping).
    pub(crate) fn eval(&self, e: &Expr, sc: bool, top: bool) -> R {
        match e {
            Expr::Num(n) => R::V(norm_num(*n)),
            Expr::Str(s) => R::V(Value::Text(s.clone())),
            Expr::Bool(b) => R::V(Value::Bool(*b)),
            Expr::Err(k) => R::V(verr(*k)),
            Expr::Missing => R::V(Value::Empty),
            Expr::Name(_) => R::V(verr(ErrorKind::Name)),
            Expr::Ref(r) => match self.resolve(r) {
                Ok(sr) => R::Ref(sr),
                Err(k) => R::V(verr(k)),
            },
            Expr::Unary(..) | Expr::Percent(..) => {
                // Iterate over chains of prefix/postfix operators.
                let mut ops = Vec::new();
                let mut cur = e;
                loop {
                    match cur {
                        Expr::Unary(op, x) => {
                            ops.push(Some(*op));
                            cur = x;
                        }
                        Expr::Percent(x) => {
                            ops.push(None);
                            cur = x;
                        }
                        _ => break,
                    }
                }
                let mut v = self.operand(self.eval(cur, sc, false), sc);
                for op in ops.into_iter().rev() {
                    v = match op {
                        Some(UnOp::Plus) => v,
                        Some(UnOp::Neg) => map1(&v, &|x| match num_of(x) {
                            Ok(n) => norm_num(-n),
                            Err(k) => verr(k),
                        }),
                        None => map1(&v, &|x| match num_of(x) {
                            Ok(n) => norm_num(n / 100.0),
                            Err(k) => verr(k),
                        }),
                    };
                }
                R::V(v)
            }
            Expr::Binary(op, a, b) => self.binary(*op, a, b, sc, top),
            Expr::Call { name, args } => self.call(name, args, sc),
            Expr::Array(rows) => {
                let r = rows.len() as u32;
                let c = rows.first().map_or(0, Vec::len) as u32;
                let data = rows
                    .iter()
                    .flatten()
                    .map(|x| first_of(self.operand(self.eval(x, true, false), true)))
                    .collect();
                R::V(Value::Array(Arc::new(ArrayVal {
                    rows: r,
                    cols: c,
                    data,
                })))
            }
        }
    }

    fn as_areas(&self, r: R) -> Result<Vec<SheetRange>, ErrorKind> {
        match r {
            R::Ref(sr) => Ok(vec![sr]),
            R::Union(v) => Ok(v),
            R::V(Value::Error(e)) => Err(e),
            R::V(_) => Err(ErrorKind::Value),
        }
    }

    fn binary(&self, op: BinOp, a: &Expr, b: &Expr, sc: bool, top: bool) -> R {
        match op {
            BinOp::Range | BinOp::Intersect | BinOp::Union => {
                let x = match self.as_areas(self.eval(a, false, false)) {
                    Ok(x) => x,
                    Err(e) => return R::V(verr(e)),
                };
                let y = match self.as_areas(self.eval(b, false, false)) {
                    Ok(y) => y,
                    Err(e) => return R::V(verr(e)),
                };
                match op {
                    BinOp::Union => {
                        let mut v = x;
                        v.extend(y);
                        R::Union(v)
                    }
                    BinOp::Range => {
                        let sheet = x[0].sheet;
                        if x.iter().chain(&y).any(|s| s.sheet != sheet) {
                            return R::V(verr(ErrorKind::Value));
                        }
                        let mut bb = x[0].range;
                        for s in x.iter().chain(&y) {
                            bb.r0 = bb.r0.min(s.range.r0);
                            bb.c0 = bb.c0.min(s.range.c0);
                            bb.r1 = bb.r1.max(s.range.r1);
                            bb.c1 = bb.c1.max(s.range.c1);
                        }
                        let sr = SheetRange { sheet, range: bb };
                        self.dep(sr);
                        R::Ref(sr)
                    }
                    _ => {
                        if x.len() != 1 || y.len() != 1 || x[0].sheet != y[0].sheet {
                            return R::V(verr(ErrorKind::Value));
                        }
                        let (p, q) = (x[0].range, y[0].range);
                        let r0 = p.r0.max(q.r0);
                        let r1 = p.r1.min(q.r1);
                        let c0 = p.c0.max(q.c0);
                        let c1 = p.c1.min(q.c1);
                        if r0 > r1 || c0 > c1 {
                            R::V(verr(ErrorKind::Null))
                        } else {
                            R::Ref(SheetRange {
                                sheet: x[0].sheet,
                                range: CellRange { r0, c0, r1, c1 },
                            })
                        }
                    }
                }
            }
            _ => {
                // Iterate down the left spine of same-family operators (left-associative
                // chains such as A1+A2+...+A500 must not recurse).
                let mut spine: Vec<(BinOp, &Expr)> = vec![(op, b)];
                let mut left = a;
                while let Expr::Binary(op2, l2, r2) = left {
                    if matches!(op2, BinOp::Range | BinOp::Intersect | BinOp::Union) {
                        break;
                    }
                    spine.push((*op2, r2));
                    left = l2;
                }
                let mut acc = self.operand(self.eval(left, sc, false), sc);
                let n = spine.len();
                for (k, (op, rhs)) in spine.into_iter().rev().enumerate() {
                    let rv = self.operand(self.eval(rhs, sc, false), sc);
                    let snap = top && k + 1 == n;
                    acc = broadcast2(&acc, &rv, &|x, y| scalar_binop(op, x, y, snap));
                }
                R::V(acc)
            }
        }
    }

    fn arg_of(&self, e: &Expr) -> Vec<Arg> {
        if let Expr::Missing = e {
            return vec![Arg::Missing];
        }
        match self.eval(e, false, false) {
            R::V(v) => vec![Arg::Val(v)],
            R::Ref(sr) => vec![Arg::Ref(sr)],
            R::Union(v) => v.into_iter().map(Arg::Ref).collect(),
        }
    }

    fn call(&self, name: &str, args: &[Expr], sc: bool) -> R {
        match name {
            "IF" => return self.f_if(args, sc),
            "IFS" => return self.f_ifs(args, sc),
            "IFERROR" | "IFNA" => return self.f_iferror(args, sc, name == "IFNA"),
            "CHOOSE" => return self.f_choose(args, sc),
            "SWITCH" => return self.f_switch(args, sc),
            "SINGLE" => {
                if args.len() != 1 {
                    return R::V(verr(ErrorKind::Value));
                }
                return R::V(self.scalar(&args[0], true));
            }
            "OFFSET" => {
                self.volatile.set(true);
                return self.f_offset(args);
            }
            "INDIRECT" => {
                self.volatile.set(true);
                return self.f_indirect(args);
            }
            _ => {}
        }
        let Some(spec) = self.reg.get(name) else {
            return R::V(verr(ErrorKind::Name));
        };
        if args.len() < spec.min_args as usize
            || (spec.max_args != 255 && args.len() > spec.max_args as usize)
        {
            return R::V(verr(ErrorKind::Value));
        }
        if spec.flags.contains(FnFlags::VOLATILE) {
            self.volatile.set(true);
        }
        let mut av: Vec<Arg> = Vec::with_capacity(args.len());
        for a in args {
            av.extend(self.arg_of(a));
        }
        if name == "INDEX" {
            if let Some(r) = self.index_ref(&av) {
                return r;
            }
        }
        if self.aborted.get() {
            return R::V(verr(ErrorKind::Calc));
        }
        let key = memo_key(name, &av);
        if let Some(k) = &key {
            if let Some(v) = self.host.memo_get(k) {
                return R::V(v);
            }
        }
        let v = (spec.imp)(&CallCtx { ctx: self }, &av);
        let v = match v {
            Value::Number(n) => norm_num(n),
            v => v,
        };
        if let Some(k) = key {
            if !self.aborted.get() {
                self.host.memo_put(k, v.clone());
            }
        }
        R::V(v)
    }

    fn cond(&self, e: &Expr, sc: bool) -> Result<Value, ErrorKind> {
        let v = self.operand(self.eval(e, sc, false), sc);
        match v {
            Value::Array(_) => Ok(v),
            v => bool_of(&v).map(Value::Bool),
        }
    }

    fn f_if(&self, args: &[Expr], sc: bool) -> R {
        if args.is_empty() || args.len() > 3 {
            return R::V(verr(ErrorKind::Value));
        }
        let branch = |i: usize| -> R {
            match args.get(i) {
                None => R::V(Value::Bool(false)),
                Some(Expr::Missing) => R::V(Value::Number(0.0)),
                Some(e) => self.eval(e, sc, false),
            }
        };
        match self.cond(&args[0], sc) {
            Err(e) => R::V(verr(e)),
            Ok(Value::Bool(true)) => branch(1),
            Ok(Value::Bool(false)) => branch(2),
            Ok(c) => {
                // Array condition: evaluate both branches and select elementwise.
                let t = self.operand(branch(1), sc);
                let f = self.operand(branch(2), sc);
                let pick = |c: &Value, t: &Value, f: &Value| match bool_of(c) {
                    Ok(true) => t.clone(),
                    Ok(false) => f.clone(),
                    Err(e) => verr(e),
                };
                let ct = broadcast2(&c, &t, &|c, t| {
                    Value::Array(Arc::new(ArrayVal {
                        rows: 1,
                        cols: 2,
                        data: vec![c.clone(), t.clone()],
                    }))
                });
                R::V(broadcast2(&ct, &f, &|ct, f| match ct {
                    Value::Array(p) if p.data.len() == 2 => pick(&p.data[0], &p.data[1], f),
                    _ => verr(ErrorKind::Value),
                }))
            }
        }
    }

    fn f_ifs(&self, args: &[Expr], sc: bool) -> R {
        if args.len() < 2 || args.len() % 2 != 0 {
            return R::V(verr(ErrorKind::Value));
        }
        for pair in args.chunks(2) {
            match self.cond(&pair[0], sc).map(first_of) {
                Err(e) => return R::V(verr(e)),
                Ok(c) => match bool_of(&c) {
                    Err(e) => return R::V(verr(e)),
                    Ok(true) => return self.eval(&pair[1], sc, false),
                    Ok(false) => {}
                },
            }
        }
        R::V(verr(ErrorKind::NA))
    }

    fn f_iferror(&self, args: &[Expr], sc: bool, na_only: bool) -> R {
        if args.len() != 2 {
            return R::V(verr(ErrorKind::Value));
        }
        let v = self.operand(self.eval(&args[0], sc, false), sc);
        let hit = |v: &Value| match v {
            Value::Error(ErrorKind::NA) => true,
            Value::Error(_) => !na_only,
            _ => false,
        };
        let any = match &v {
            Value::Array(a) => a.data.iter().any(hit),
            v => hit(v),
        };
        if !any {
            return R::V(match v {
                Value::Empty => Value::Number(0.0),
                v => v,
            });
        }
        let alt = match &args[1] {
            Expr::Missing => Value::Number(0.0),
            e => self.operand(self.eval(e, sc, false), sc),
        };
        match v {
            Value::Array(_) => R::V(broadcast2(&v, &alt, &|x, y| {
                if hit(x) {
                    y.clone()
                } else {
                    x.clone()
                }
            })),
            _ => R::V(alt),
        }
    }

    fn f_choose(&self, args: &[Expr], sc: bool) -> R {
        if args.len() < 2 {
            return R::V(verr(ErrorKind::Value));
        }
        let i = match num_of(&self.scalar(&args[0], sc)) {
            Ok(i) => i.trunc(),
            Err(e) => return R::V(verr(e)),
        };
        if i < 1.0 || i >= args.len() as f64 {
            return R::V(verr(ErrorKind::Value));
        }
        match &args[i as usize] {
            Expr::Missing => R::V(Value::Number(0.0)),
            e => self.eval(e, sc, false),
        }
    }

    fn f_switch(&self, args: &[Expr], sc: bool) -> R {
        if args.len() < 3 {
            return R::V(verr(ErrorKind::Value));
        }
        let x = self.scalar(&args[0], sc);
        if let Value::Error(e) = x {
            return R::V(verr(e));
        }
        let rest = &args[1..];
        let pairs = rest.len() / 2;
        for k in 0..pairs {
            let v = self.scalar(&rest[2 * k], sc);
            if let Value::Error(e) = v {
                return R::V(verr(e));
            }
            if compare(&x, &v) == Ok(Ordering::Equal) && !matches!(v, Value::Empty) {
                return self.eval(&rest[2 * k + 1], sc, false);
            }
        }
        if rest.len() % 2 == 1 {
            return self.eval(&rest[rest.len() - 1], sc, false);
        }
        R::V(verr(ErrorKind::NA))
    }

    fn num_arg(&self, e: Option<&Expr>) -> Result<Option<f64>, ErrorKind> {
        match e {
            None | Some(Expr::Missing) => Ok(None),
            Some(e) => num_of(&self.scalar(e, false)).map(|n| Some(n.trunc())),
        }
    }

    fn f_offset(&self, args: &[Expr]) -> R {
        if args.len() < 3 || args.len() > 5 {
            return R::V(verr(ErrorKind::Value));
        }
        let base = match self.eval(&args[0], false, false) {
            R::Ref(sr) => sr,
            R::V(Value::Error(e)) => return R::V(verr(e)),
            _ => return R::V(verr(ErrorKind::Value)),
        };
        let p = || -> Result<(f64, f64, f64, f64), ErrorKind> {
            let dr = self.num_arg(args.get(1))?.unwrap_or(0.0);
            let dc = self.num_arg(args.get(2))?.unwrap_or(0.0);
            let h = self.num_arg(args.get(3))?;
            let w = self.num_arg(args.get(4))?;
            Ok((
                dr,
                dc,
                h.unwrap_or(base.range.rows() as f64),
                w.unwrap_or(base.range.cols() as f64),
            ))
        };
        let (dr, dc, h, w) = match p() {
            Ok(x) => x,
            Err(e) => return R::V(verr(e)),
        };
        if h == 0.0 || w == 0.0 {
            return R::V(verr(ErrorKind::Ref));
        }
        let r0 = base.range.r0 as f64 + dr;
        let c0 = base.range.c0 as f64 + dc;
        let (ra, rb) = if h > 0.0 {
            (r0, r0 + h - 1.0)
        } else {
            (r0 + h + 1.0, r0)
        };
        let (ca, cb) = if w > 0.0 {
            (c0, c0 + w - 1.0)
        } else {
            (c0 + w + 1.0, c0)
        };
        if ra < 0.0 || ca < 0.0 || rb > crate::parse::MAX_ROW as f64 || cb > MAX_COL as f64 {
            return R::V(verr(ErrorKind::Ref));
        }
        let sr = SheetRange {
            sheet: base.sheet,
            range: CellRange {
                r0: ra as u64,
                c0: ca as u32,
                r1: rb as u64,
                c1: cb as u32,
            },
        };
        self.dep(sr);
        R::Ref(sr)
    }

    fn f_indirect(&self, args: &[Expr]) -> R {
        if args.is_empty() || args.len() > 2 {
            return R::V(verr(ErrorKind::Value));
        }
        let text = match to_text(&self.scalar(&args[0], false)) {
            Ok(t) => t,
            Err(e) => return R::V(verr(e)),
        };
        let a1 = match args.get(1) {
            None | Some(Expr::Missing) => true,
            Some(e) => match bool_of(&self.scalar(e, false)) {
                Ok(b) => b,
                Err(e) => return R::V(verr(e)),
            },
        };
        let parsed = if a1 {
            crate::parse::parse(
                text.trim(),
                &ParseCtx {
                    sheet: self.sheet,
                    sheet_names: Vec::new(),
                },
            )
            .ok()
        } else {
            parse_r1c1(text.trim(), self.at)
        };
        let ok = matches!(
            &parsed,
            Some(Expr::Ref(_)) | Some(Expr::Binary(BinOp::Range, _, _))
        );
        match parsed {
            Some(e) if ok => match self.eval(&e, false, false) {
                R::Ref(sr) => R::Ref(sr),
                _ => R::V(verr(ErrorKind::Ref)),
            },
            _ => R::V(verr(ErrorKind::Ref)),
        }
    }

    /// INDEX(reference, row, [col], [area]) returning a reference.
    fn index_ref(&self, av: &[Arg]) -> Option<R> {
        let Arg::Ref(sr) = av.first()? else {
            return None;
        };
        // Union arguments were spliced into several refs; the trailing args are numbers.
        let nref = av.iter().take_while(|a| matches!(a, Arg::Ref(_))).count();
        let rest = &av[nref..];
        let num = |a: Option<&Arg>| -> Result<Option<f64>, ErrorKind> {
            match a {
                None | Some(Arg::Missing) => Ok(None),
                Some(Arg::Val(v)) => num_of(&first_of(v.clone())).map(|n| Some(n.trunc())),
                Some(Arg::Ref(r)) => {
                    let v = self.intersect_value(r);
                    num_of(&v).map(|n| Some(n.trunc()))
                }
            }
        };
        let res = (|| -> Result<R, ErrorKind> {
            let row = num(rest.first())?;
            let col = num(rest.get(1))?;
            let area = num(rest.get(2))?.unwrap_or(1.0);
            if area < 1.0 || area as usize > nref {
                return Err(ErrorKind::Ref);
            }
            let sr = match &av[area as usize - 1] {
                Arg::Ref(s) => *s,
                _ => *sr,
            };
            let g = sr.range;
            let (mut row, mut col) = (row.unwrap_or(0.0), col.unwrap_or(0.0));
            if row < 0.0 || col < 0.0 {
                return Err(ErrorKind::Value);
            }
            // A single row/column accepts one index for either orientation.
            if rest.get(1).is_none() && g.rows() == 1 && g.cols() > 1 {
                col = row;
                row = 0.0;
                if col == 0.0 {
                    row = 1.0;
                }
            }
            if row > g.rows() as f64 || col > g.cols() as f64 {
                return Err(ErrorKind::Ref);
            }
            let (r0, r1) = if row == 0.0 {
                (g.r0, g.r1)
            } else {
                let r = g.r0 + row as u64 - 1;
                (r, r)
            };
            let (c0, c1) = if col == 0.0 {
                (g.c0, g.c1)
            } else {
                let c = g.c0 + col as u32 - 1;
                (c, c)
            };
            Ok(R::Ref(SheetRange {
                sheet: sr.sheet,
                range: CellRange { r0, c0, r1, c1 },
            }))
        })();
        Some(match res {
            Ok(r) => r,
            Err(e) => R::V(verr(e)),
        })
    }
}

/// Key for memoising a range aggregate: only for functions whose result depends on the
/// argument ranges/values alone (no implicit intersection, no current cell), and only when a
/// range argument is large enough to be worth it.
fn memo_key(name: &str, av: &[Arg]) -> Option<String> {
    const PURE: [&str; 18] = [
        "SUM",
        "COUNT",
        "COUNTA",
        "COUNTBLANK",
        "AVERAGE",
        "MIN",
        "MAX",
        "PRODUCT",
        "SUMSQ",
        "MEDIAN",
        "STDEV",
        "STDEV.S",
        "STDEV.P",
        "VAR",
        "VAR.S",
        "VAR.P",
        "AVERAGEA",
        "SUMPRODUCT",
    ];
    // *IF(S): criteria positions must not be multi-cell refs (they would intersect).
    let crit: &[usize] = match name {
        "COUNTIF" | "SUMIF" | "AVERAGEIF" => &[1],
        "COUNTIFS" => &[1, 3, 5, 7, 9, 11, 13, 15],
        "SUMIFS" | "AVERAGEIFS" | "MINIFS" | "MAXIFS" => &[2, 4, 6, 8, 10, 12, 14, 16],
        n if PURE.contains(&n) => &[],
        _ => return None,
    };
    let mut big = false;
    let mut key = String::from(name);
    for (i, a) in av.iter().enumerate() {
        match a {
            Arg::Ref(sr) => {
                let r = sr.range;
                let multi = r.r0 != r.r1 || r.c0 != r.c1;
                if multi && crit.contains(&i) {
                    return None;
                }
                if r.rows().saturating_mul(r.cols() as u64) >= 1024 {
                    big = true;
                }
                key.push_str(&format!(
                    "|{}:{}:{}:{}:{}",
                    sr.sheet.0, r.r0, r.c0, r.r1, r.c1
                ));
            }
            Arg::Missing => key.push_str("|-"),
            Arg::Val(Value::Array(_)) => return None,
            Arg::Val(v) => key.push_str(&format!("|{v:?}")),
        }
    }
    big.then_some(key)
}

/// Parses R1C1 reference text relative to `at` ("R2C3", "R[-1]C", "RC[2]", "R1C1:R2C2",
/// "R1", "C2", optionally with a sheet prefix) into a reference expression.
pub(crate) fn parse_r1c1(s: &str, at: CellRef) -> Option<Expr> {
    let (sheet, body) = match s.rfind('!') {
        Some(i) => {
            let name = &s[..i];
            let name = name
                .strip_prefix('\'')
                .and_then(|n| n.strip_suffix('\''))
                .map(|n| n.replace("''", "'"))
                .unwrap_or_else(|| name.to_string());
            (Some(name), &s[i + 1..])
        }
        None => (None, s),
    };
    let one = |p: &str| -> Option<(Option<crate::Axis>, Option<crate::Axis>)> {
        let u = p.to_ascii_uppercase();
        let b = u.as_bytes();
        let mut i = 0;
        let mut part = |letter: u8, base: u64, max: u64| -> Option<Option<crate::Axis>> {
            if b.get(i) != Some(&letter) {
                return Some(None);
            }
            i += 1;
            if b.get(i) == Some(&b'[') {
                let end = u[i..].find(']')? + i;
                let d: i64 = u[i + 1..end].parse().ok()?;
                i = end + 1;
                let v = base as i64 + d;
                if v < 0 || v as u64 > max {
                    return None;
                }
                return Some(Some(crate::Axis {
                    idx: v as u64,
                    abs: false,
                }));
            }
            let st = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if st == i {
                return Some(Some(crate::Axis {
                    idx: base,
                    abs: false,
                }));
            }
            let n: u64 = u[st..i].parse().ok()?;
            if n == 0 || n - 1 > max {
                return None;
            }
            Some(Some(crate::Axis {
                idx: n - 1,
                abs: true,
            }))
        };
        let r = part(b'R', at.row, crate::parse::MAX_ROW)?;
        let c = part(b'C', at.col as u64, MAX_COL)?;
        if i != b.len() || (r.is_none() && c.is_none()) {
            return None;
        }
        Some((r, c))
    };
    let (a, b) = match body.split_once(':') {
        Some((x, y)) => (one(x)?, Some(one(y)?)),
        None => (one(body)?, None),
    };
    let kind = match (a, b) {
        ((Some(row), Some(col)), None) => RefKind::Cell { row, col },
        ((Some(r0), Some(c0)), Some((Some(r1), Some(c1)))) => RefKind::Range { r0, c0, r1, c1 },
        ((Some(r0), None), None) => RefKind::Rows { r0, r1: r0 },
        ((Some(r0), None), Some((Some(r1), None))) => RefKind::Rows { r0, r1 },
        ((None, Some(c0)), None) => RefKind::Cols { c0, c1: c0 },
        ((None, Some(c0)), Some((None, Some(c1)))) => RefKind::Cols { c0, c1 },
        _ => return None,
    };
    Some(Expr::Ref(RefExpr { sheet, kind }))
}

impl EvalCtx for Ev<'_> {
    fn now_serial(&self) -> f64 {
        self.now
    }
    fn date_system(&self) -> DateSystem {
        self.p.date_system()
    }
    fn locale(&self) -> &Locale {
        Locale::en_us()
    }
    fn current(&self) -> (SheetId, CellRef) {
        (self.sheet, self.at)
    }
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.cell_value(sheet, at)
    }
    fn scan(&self, range: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let used = self.host.used_range(range.sheet);
        let r = range.range;
        let r0 = r.r0.max(used.r0);
        let r1 = r.r1.min(used.r1);
        let c0 = r.c0.max(used.c0);
        let c1 = r.c1.min(used.c1);
        if r0 > r1 || c0 > c1 {
            return;
        }
        let sr = SheetRange {
            sheet: range.sheet,
            range: CellRange { r0, c0, r1, c1 },
        };
        self.host.scan(self, &sr, f);
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        self.host.used_range(sheet)
    }
    fn rand(&self) -> f64 {
        match &self.rand {
            Rand::Fixed(x) => *x,
            Rand::Xor(s) => {
                let mut x = s.get();
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.set(x);
                (x >> 11) as f64 / (1u64 << 53) as f64
            }
        }
    }
    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(Cancel::is_cancelled)
    }
}

/// Current wall-clock time as a 1900-system serial (UTC).
pub(crate) fn now_serial_utc() -> f64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    25569.0 + secs / 86400.0
}

/// Seed for the RNG from the clock.
pub(crate) fn seed() -> u64 {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    n | 1
}
