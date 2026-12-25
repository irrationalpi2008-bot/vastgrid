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
    /// True when the cell holds a formula whose outermost call is SUBTOTAL or AGGREGATE.
    /// SUBTOTAL (and AGGREGATE with options 0-3) skip such cells in their references so that
    /// nested subtotals are not counted twice. Hosts that do not track formulas return false.
    fn is_subtotal_cell(&self, _s: SheetId, _at: CellRef) -> bool {
        false
    }
    /// Current spill range of the dynamic-array formula anchored at `at` (`A1#`); None when the
    /// cell does not spill. May flag `ev` as aborted when the anchor is not computed yet.
    fn spill_range(&self, _ev: &Ev<'_>, _s: SheetId, _at: CellRef) -> Option<CellRange> {
        None
    }
    /// Formula text of the cell (no leading `=`); None when it holds no formula or the host does
    /// not track formulas. May flag `ev` as aborted when the answer is not available yet.
    fn formula_text(&self, _ev: &Ev<'_>, _s: SheetId, _at: CellRef) -> Option<String> {
        None
    }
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

impl Rand {
    /// An independent source for a nested evaluation (a defined name); advances this one.
    pub(crate) fn fork(&self) -> Rand {
        match self {
            Rand::Fixed(x) => Rand::Fixed(*x),
            Rand::Xor(s) => {
                let mut x = s.get();
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.set(x);
                Rand::Xor(Cell::new((x ^ 0xD1B5_4A32_D192_ED03) | 1))
            }
        }
    }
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
    /// References resolved during evaluation (dynamic dependency discovery), at most
    /// [`MAX_DEPS`]; see [`Ev::dep`].
    pub deps: RefCell<Vec<SheetRange>>,
    /// The members of `deps` (O(1) deduplication).
    pub(crate) dep_seen: RefCell<rustc_hash::FxHashSet<SheetRange>>,
    /// References resolved past [`MAX_DEPS`], merged into one bounding range per sheet (a
    /// superset: the formula still recalculates when any of them changes).
    pub coarse_deps: RefCell<rustc_hash::FxHashMap<SheetId, CellRange>>,
    /// The ranges of `deps` read through a 3D reference (one per covered sheet). A structural
    /// edit does not rewrite a 3D reference, so the engine indexes even their single cells as
    /// ranges, to find their readers when the cells move.
    /// A set: deduplicated in O(1) and never capped, so no 3D cell falls back to the point
    /// index.
    pub cube_deps: RefCell<rustc_hash::FxHashSet<SheetRange>>,
    /// A volatile function was called.
    pub volatile: Cell<bool>,
    /// Offset applied to relative references (formula blocks evaluate one template).
    pub shift: (i64, i64),
    /// Dynamic-array (Excel 365) semantics: the formula's root is evaluated in array context and
    /// a multi-cell result is returned whole (to be spilled) instead of implicitly intersected.
    pub dynamic: bool,
    /// Arguments are lifted in array context as in a dynamic-array formula
    /// (`SUMPRODUCT(COUNTIF(A1:A3,D1:D3))`) although the result is not spilled. Set for every
    /// formula the engine evaluates: a legacy cell formula has its implicit intersection
    /// explicit (`SINGLE`, see [`crate::implicit_intersection`]) and a formula block's
    /// template was typed with dynamic-array semantics. Off for [`crate::eval_with`].
    pub array_args: bool,
    /// LET / LAMBDA parameter bindings in scope (innermost last); see `lambda.rs`.
    pub(crate) scope: RefCell<Vec<crate::lambda::Binding>>,
    /// Workbook defined names visible to the formula (None: no names, `#NAME?`).
    pub(crate) names: Option<&'a crate::names::NameTable>,
    /// Excel tables structured references resolve against (None: none, `#REF!`).
    pub(crate) tables: Option<&'a crate::tables::TableReg>,
    /// Cached cells of the workbooks external references point into (None: `#REF!`).
    pub(crate) externals: Option<&'a crate::external::ExternalReg>,
    /// `shift` resolves the relative references of a defined name: offsets from A1 that wrap
    /// around the grid (see `names.rs`) rather than a move that fails off the grid.
    pub(crate) wrap: bool,
    /// Defined names being evaluated (outermost first): a name met again is circular.
    pub(crate) name_chain: smallvec::SmallVec<[u32; 4]>,
}

/// Internal evaluation result: a value or reference(s).
#[derive(Clone, Debug)]
pub(crate) enum R {
    V(Value),
    Ref(SheetRange),
    Union(Vec<SheetRange>),
    /// A 3D reference: the same range on each sheet of a span, in tab order. Only the
    /// functions in [`CUBE_FUNCTIONS`] take it (one reference argument per sheet); anywhere
    /// else it is `#VALUE!`.
    ///
    /// Unverified: whether Excel shows `#VALUE!` or `#REF!` for a 3D reference outside those
    /// functions (`=Sheet1:Sheet3!A1`, `=Sheet1:Sheet3!A1+1`, `=INDEX(Sheet1:Sheet3!A1:B2,1)`)
    /// has not been checked against Excel; one recollection says `#REF!`. The golden cases
    /// in `testdata/formula/ref3d.toml` are marked `unverified` accordingly.
    Cube(Vec<SheetRange>),
    /// A 3D reference into another workbook: the cached values of its range on each sheet,
    /// in the other workbook's tab order. Taken by the same functions as [`R::Cube`].
    ExtCube(Vec<Value>),
}

/// Functions that accept 3D references (Excel's documented list plus the legacy names of the
/// same statistics, and Excel 365's VSTACK/HSTACK, which stack the sheets in tab order): each
/// sheet's range is passed as its own argument, which for these functions means the same as
/// one argument over every sheet.
pub(crate) const CUBE_FUNCTIONS: [&str; 24] = [
    "AVERAGE", "AVERAGEA", "COUNT", "COUNTA", "HSTACK", "MAX", "MAXA", "MIN", "MINA", "PRODUCT",
    "STDEV", "STDEV.P", "STDEV.S", "STDEVA", "STDEVP", "STDEVPA", "SUM", "VAR", "VAR.P", "VAR.S",
    "VARA", "VARP", "VARPA", "VSTACK",
];

/// Distinct references an evaluation records exactly (see [`Ev::dep`]).
pub(crate) const MAX_DEPS: usize = 4096;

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

/// Excel's number-to-text conversion used by `&` (15 significant digits, General-like).
pub(crate) fn general_text(x: f64) -> String {
    vg_numfmt::number_to_text(x, Locale::en_us())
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

/// Final value of a dynamic-array formula: Empty => 0 (unless `keep_blanks`), numbers normalised, nested arrays =>
/// #VALUE!, a 1x1 array collapses to its element and an empty array is #CALC!.
/// With `keep_blanks`, Empty elements of an array result stay Empty.
pub(crate) fn finish_dynamic(v: Value, keep_blanks: bool) -> Value {
    let fix = |v: Value| match v {
        Value::Empty if keep_blanks => Value::Empty,
        Value::Empty => Value::Number(0.0),
        Value::Number(n) => norm_num(n),
        Value::Array(_) => verr(ErrorKind::Value),
        v => v,
    };
    match v {
        Value::Array(a) => {
            if a.rows == 0 || a.cols == 0 || a.data.is_empty() {
                return verr(ErrorKind::Calc);
            }
            if a.rows == 1 && a.cols == 1 {
                return fix(a.data[0].clone());
            }
            let a = Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone());
            Value::Array(Arc::new(ArrayVal {
                rows: a.rows,
                cols: a.cols,
                data: a.data.into_iter().map(fix).collect(),
            }))
        }
        v => fix(v),
    }
}

pub(crate) fn first_of(v: Value) -> Value {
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
            dep_seen: RefCell::new(rustc_hash::FxHashSet::default()),
            coarse_deps: RefCell::new(rustc_hash::FxHashMap::default()),
            cube_deps: RefCell::new(rustc_hash::FxHashSet::default()),
            volatile: Cell::new(false),
            shift: (0, 0),
            dynamic: false,
            array_args: false,
            scope: RefCell::new(Vec::new()),
            names: None,
            tables: None,
            externals: None,
            wrap: false,
            name_chain: smallvec::SmallVec::new(),
        }
    }

    /// Records a reference the formula read. The first [`MAX_DEPS`] distinct ones are kept
    /// exactly; later ones are merged into a bounding range per sheet ([`Ev::coarse_dep`]),
    /// never dropped: a formula must recalculate when anything it read changes.
    pub(crate) fn dep(&self, sr: SheetRange) {
        if self.dep_seen.borrow().contains(&sr) {
            return;
        }
        let mut d = self.deps.borrow_mut();
        if d.len() < MAX_DEPS {
            d.push(sr);
            self.dep_seen.borrow_mut().insert(sr);
        } else {
            drop(d);
            self.coarse_dep(sr);
        }
    }

    /// Widens the bounding range of the references past [`MAX_DEPS`] on `sr.sheet` to cover
    /// `sr`.
    pub(crate) fn coarse_dep(&self, sr: SheetRange) {
        self.coarse_deps
            .borrow_mut()
            .entry(sr.sheet)
            .and_modify(|b| {
                b.r0 = b.r0.min(sr.range.r0);
                b.c0 = b.c0.min(sr.range.c0);
                b.r1 = b.r1.max(sr.range.r1);
                b.c1 = b.c1.max(sr.range.c1);
            })
            .or_insert(sr.range);
    }

    /// The bounding ranges of the references past [`MAX_DEPS`] (see [`Ev::dep`]), taken, in
    /// sheet order (stable, so an unchanged set is not re-registered).
    pub(crate) fn take_coarse_deps(&self) -> Vec<SheetRange> {
        let mut v: Vec<SheetRange> = self
            .coarse_deps
            .take()
            .into_iter()
            .map(|(sheet, range)| SheetRange { sheet, range })
            .collect();
        v.sort_unstable_by_key(|sr| sr.sheet);
        v
    }

    /// Evaluates a whole formula and collapses the result to a cell value.
    pub(crate) fn eval_formula(&self, e: &Expr) -> Value {
        if self.dynamic {
            return self.eval_formula_dynamic(e);
        }
        let r = self.eval(e, true, true);
        let v = match r {
            R::V(v) => first_of(v),
            // A multi-cell result is implicitly intersected with the formula's cell (#VALUE!
            // when they share no row/column), as in Excel's file (non-spilling) semantics.
            R::Ref(sr) => self.intersect_value(&sr),
            R::Union(_) | R::Cube(_) | R::ExtCube(_) => verr(ErrorKind::Value),
        };
        match v {
            Value::Empty => Value::Number(0.0),
            Value::Number(n) => norm_num(n),
            v => v,
        }
    }

    /// Dynamic-array evaluation of a whole formula: references and arrays are returned whole
    /// (a 1x1 result collapses to a scalar); Empty elements read as 0 as in a spilled range.
    fn eval_formula_dynamic(&self, e: &Expr) -> Value {
        let v = match self.eval(e, false, true) {
            R::V(v) => v,
            R::Ref(sr) => self.ref_array_full(&sr),
            R::Union(_) | R::Cube(_) | R::ExtCube(_) => verr(ErrorKind::Value),
        };
        // GROUPBY and PIVOTBY spill genuinely blank cells (subtotal keys, empty
        // intersections): Excel shows them blank and ISBLANK reads them as blank.
        let keeps_blanks = matches!(
            e,
            Expr::Call { name, .. }
                if matches!(strip_fn_prefix(name), "GROUPBY" | "PIVOTBY")
        );
        finish_dynamic(v, keeps_blanks)
    }

    /// Materialises a reference with its full declared shape (whole columns/rows are clamped to
    /// the used range), for spilling `=A1:B10`.
    pub(crate) fn ref_array_full(&self, sr: &SheetRange) -> Value {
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
        // Huge references (whole columns/rows) only materialise the part that can hold data,
        // as `vg_fn::util::lift` does.
        let used = self.host.used_range(sr.sheet);
        let r1 = if r.rows() > 65_536 {
            r.r1.min(used.r1.max(r.r0))
        } else {
            r.r1
        };
        let c1 = if r.cols() > 1024 {
            r.c1.min(used.c1.max(r.c0))
        } else {
            r.c1
        };
        let rows = r1 - r.r0 + 1;
        let cols = (c1 - r.c0 + 1) as u64;
        let total = rows.saturating_mul(cols);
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
        Value::Array(Arc::new(ArrayVal {
            rows: rows as u32,
            cols: cols as u32,
            data,
        }))
    }

    /// `r` moved by the evaluator's shift (a defined name's relative references); None when
    /// it leaves the grid.
    fn shifted<'r>(&self, r: &'r RefExpr) -> Option<std::borrow::Cow<'r, RefExpr>> {
        use std::borrow::Cow;
        if self.wrap {
            Some(Cow::Owned(r.with_kind(crate::names::wrap_kind(
                &r.kind,
                CellRef {
                    row: self.shift.0 as u64,
                    col: self.shift.1 as u32,
                },
            ))))
        } else if self.shift != (0, 0) {
            crate::shift::shift_ref_kind(&r.kind, self.shift.0, self.shift.1)
                .map(|kind| Cow::Owned(r.with_kind(kind)))
        } else {
            Some(Cow::Borrowed(r))
        }
    }

    /// The first and last sheet a reference covers, as written (the same for an ordinary
    /// reference); `#REF!` when a named sheet does not exist.
    pub(crate) fn ref_sheets(&self, r: &RefExpr) -> Result<(SheetId, SheetId), ErrorKind> {
        crate::sheet_span(self.p, self.sheet, r).ok_or(ErrorKind::Ref)
    }

    pub(crate) fn resolve(&self, r: &RefExpr) -> Result<SheetRange, ErrorKind> {
        let r = self.shifted(r).ok_or(ErrorKind::Ref)?;
        let (sheet, _) = self.ref_sheets(&r)?;
        Ok(self.resolve_on(&r, sheet))
    }

    /// A 3D reference resolved on every sheet it covers.
    fn resolve_3d(&self, r: &RefExpr) -> Result<Vec<SheetRange>, ErrorKind> {
        let r = self.shifted(r).ok_or(ErrorKind::Ref)?;
        let (lo, hi) = self.ref_sheets(&r)?;
        let v: Vec<SheetRange> = self
            .p
            .sheets_between(lo, hi)
            .into_iter()
            .map(|s| self.resolve_on(&r, s))
            .collect();
        self.cube_deps.borrow_mut().extend(v.iter().copied());
        Ok(v)
    }

    /// The range of `r` on `sheet` (registered as a dependency).
    fn resolve_on(&self, r: &RefExpr, sheet: SheetId) -> SheetRange {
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
        sr
    }

    /// The cell a reference implicitly intersects to: itself when single-cell, else the cell
    /// of a one-column (one-row) range on the formula's row (column); None when there is none.
    fn intersect_cell(&self, sr: &SheetRange) -> Option<CellRef> {
        let r = sr.range;
        if r.r0 == r.r1 && r.c0 == r.c1 {
            Some(CellRef {
                row: r.r0,
                col: r.c0,
            })
        } else if r.c0 == r.c1 && (r.r0..=r.r1).contains(&self.at.row) {
            Some(CellRef {
                row: self.at.row,
                col: r.c0,
            })
        } else if r.r0 == r.r1 && (r.c0..=r.c1).contains(&self.at.col) {
            Some(CellRef {
                row: r.r0,
                col: self.at.col,
            })
        } else {
            None
        }
    }

    /// Implicit intersection of a multi-cell reference with the formula's cell.
    fn intersect_value(&self, sr: &SheetRange) -> Value {
        match self.intersect_cell(sr) {
            Some(at) => self.cell_value(sr.sheet, at),
            None => verr(ErrorKind::Value),
        }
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
            R::Union(_) | R::Cube(_) | R::ExtCube(_) => verr(ErrorKind::Value),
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
            Expr::Name(n) => self.name_value(n, sc),
            Expr::Ref(r) if r.is_3d() => match self.resolve_3d(r) {
                Ok(v) => R::Cube(v),
                Err(k) => R::V(verr(k)),
            },
            Expr::Ref(r) => match self.resolve(r) {
                Ok(sr) => R::Ref(sr),
                Err(k) => R::V(verr(k)),
            },
            Expr::External(x) if x.sheet_end.is_some() => match self.externals {
                Some(reg) => match reg.resolve_3d(x) {
                    Ok(v) => R::ExtCube(v),
                    Err(k) => R::V(verr(k)),
                },
                None => R::V(verr(ErrorKind::Ref)),
            },
            Expr::External(x) => R::V(match self.externals {
                Some(reg) => reg.resolve(x),
                None => verr(ErrorKind::Ref),
            }),
            Expr::Table(t) => self.table_ref(t),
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
            Expr::Invoke(f, args) => self.invoke(f, args, sc),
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
            R::Cube(_) | R::ExtCube(_) => Err(ErrorKind::Value),
            R::V(Value::Error(e)) => Err(e),
            R::V(_) => Err(ErrorKind::Value),
        }
    }

    /// Applies one reference operator to two lists of areas (a single area unless a union).
    fn ref_op(
        &self,
        op: BinOp,
        x: Vec<SheetRange>,
        y: Vec<SheetRange>,
    ) -> Result<Vec<SheetRange>, ErrorKind> {
        match op {
            BinOp::Union => {
                let mut v = x;
                v.extend(y);
                Ok(v)
            }
            BinOp::Range => {
                let first = x.first().or(y.first()).ok_or(ErrorKind::Value)?;
                let sheet = first.sheet;
                if x.iter().chain(&y).any(|s| s.sheet != sheet) {
                    return Err(ErrorKind::Value);
                }
                let mut bb = first.range;
                for s in x.iter().chain(&y) {
                    bb.r0 = bb.r0.min(s.range.r0);
                    bb.c0 = bb.c0.min(s.range.c0);
                    bb.r1 = bb.r1.max(s.range.r1);
                    bb.c1 = bb.c1.max(s.range.c1);
                }
                let sr = SheetRange { sheet, range: bb };
                self.dep(sr);
                Ok(vec![sr])
            }
            _ => {
                let (p, q) = match (x.as_slice(), y.as_slice()) {
                    ([p], [q]) if p.sheet == q.sheet => (p, q),
                    _ => return Err(ErrorKind::Value),
                };
                let range = crate::util_intersect(p.range, q.range).ok_or(ErrorKind::Null)?;
                Ok(vec![SheetRange {
                    sheet: p.sheet,
                    range,
                }])
            }
        }
    }

    fn binary(&self, op: BinOp, a: &Expr, b: &Expr, sc: bool, top: bool) -> R {
        match op {
            BinOp::Range | BinOp::Intersect | BinOp::Union => {
                // Iterate down the left spine of reference operators so long chains such as
                // `A1 A1 A1 ...` or `A1:A2:A3:...` do not recurse.
                let mut spine: Vec<(BinOp, &Expr)> = vec![(op, b)];
                let mut left = a;
                while let Expr::Binary(op2, l2, r2) = left {
                    if !matches!(op2, BinOp::Range | BinOp::Intersect | BinOp::Union) {
                        break;
                    }
                    spine.push((*op2, r2));
                    left = l2;
                }
                let mut acc = match self.as_areas(self.eval(left, false, false)) {
                    Ok(x) => x,
                    Err(e) => return R::V(verr(e)),
                };
                for (op, rhs) in spine.into_iter().rev() {
                    let y = match self.as_areas(self.eval(rhs, false, false)) {
                        Ok(y) => y,
                        Err(e) => return R::V(verr(e)),
                    };
                    acc = match self.ref_op(op, acc, y) {
                        Ok(v) => v,
                        Err(e) => return R::V(verr(e)),
                    };
                }
                match <[SheetRange; 1]>::try_from(acc) {
                    Ok([sr]) => R::Ref(sr),
                    Err(v) => R::Union(v),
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

    /// Values of the non-empty cells of a union, row-major per area, as a 1-row array (a
    /// lone Empty when every cell is blank). Used to pass a union as ONE positional argument.
    fn union_array(&self, areas: &[SheetRange]) -> Value {
        let mut data = Vec::new();
        let mut too_big = false;
        for sr in areas {
            let used = self.host.used_range(sr.sheet);
            let Some(range) = crate::util_intersect(sr.range, used) else {
                continue;
            };
            let clamped = SheetRange {
                sheet: sr.sheet,
                range,
            };
            self.host.scan(self, &clamped, &mut |_, v| {
                if data.len() >= 50_000_000 {
                    too_big = true;
                    return false;
                }
                data.push(v.clone());
                true
            });
            if too_big {
                return verr(ErrorKind::Num);
            }
        }
        if data.is_empty() {
            data.push(Value::Empty);
        }
        Value::Array(Arc::new(ArrayVal {
            rows: 1,
            cols: data.len() as u32,
            data,
        }))
    }

    /// Evaluates the arguments of a registered function. A union keeps its areas as separate
    /// reference arguments only when it is the last argument of a variadic function (so no
    /// positional argument moves); anywhere else it is passed as one combined array argument.
    /// A 3D reference becomes one reference argument per sheet when `cube` (the function
    /// takes 3D references, see [`CUBE_FUNCTIONS`]); otherwise the call is `#VALUE!` (Err).
    fn eval_args(&self, args: &[Expr], variadic: bool, cube: bool) -> Result<Vec<Arg>, ErrorKind> {
        let mut av: Vec<Arg> = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            if let Expr::Missing = a {
                av.push(Arg::Missing);
                continue;
            }
            match self.eval(a, false, false) {
                R::V(v) => av.push(Arg::Val(v)),
                R::Ref(sr) => av.push(Arg::Ref(sr)),
                R::Union(v) if variadic && i + 1 == args.len() => {
                    av.extend(v.into_iter().map(Arg::Ref));
                }
                R::Union(v) => av.push(Arg::Val(self.union_array(&v))),
                R::Cube(v) if cube => av.extend(v.into_iter().map(Arg::Ref)),
                R::ExtCube(v) if cube => av.extend(v.into_iter().map(Arg::Val)),
                R::Cube(_) | R::ExtCube(_) => return Err(ErrorKind::Value),
            }
        }
        Ok(av)
    }

    fn external_query(&self, name: &str, x: &crate::ExtRef) -> Value {
        let Some(reg) = self.externals else {
            return if name == "ISREF" {
                Value::Bool(false)
            } else {
                verr(ErrorKind::Ref)
            };
        };
        let dims = reg.dims(x);
        match (name, dims) {
            ("ISREF", d) => Value::Bool(
                d.is_some()
                    || (matches!(x.target, crate::ExtTarget::Name(_))
                        && !matches!(reg.resolve(x), Value::Error(_))),
            ),
            ("ROWS", Some((r, _))) => Value::Number(r as f64),
            ("COLUMNS", Some((_, c))) => Value::Number(c as f64),
            _ => match reg.resolve(x) {
                Value::Error(k) => verr(k),
                Value::Array(a) => {
                    Value::Number(if name == "ROWS" { a.rows } else { a.cols } as f64)
                }
                _ => Value::Number(1.0),
            },
        }
    }

    fn call(&self, name: &str, args: &[Expr], sc: bool) -> R {
        let name = strip_fn_prefix(name);
        if let Some(r) = self.call_bound(name, args, sc) {
            return r;
        }
        // Reference queries about an external reference answer from its address, not from
        // the cells the cache holds.
        if let ([Expr::External(x)], "ROWS" | "COLUMNS" | "ISREF") = (args, name) {
            return R::V(self.external_query(name, x));
        }
        match name {
            "IF" => return self.f_if(args, sc),
            "IFS" => return self.f_ifs(args, sc),
            "IFERROR" | "IFNA" => return self.f_iferror(args, sc, name == "IFNA"),
            "CHOOSE" => return self.f_choose(args, sc),
            "SWITCH" => return self.f_switch(args, sc),
            "LET" | "LAMBDA" | "MAP" | "REDUCE" | "SCAN" | "BYROW" | "BYCOL" | "MAKEARRAY"
            | "ISOMITTED" | "GROUPBY" | "PIVOTBY" => return self.lambda_form(name, args, sc),
            "ANCHORARRAY" => return self.f_anchorarray(args),
            "SINGLE" => {
                if args.len() != 1 {
                    return R::V(verr(ErrorKind::Value));
                }
                // The `@` operator: a reference intersects the formula's row or column (or
                // #VALUE!); anything else is computed as an array and gives its top-left value.
                return R::V(self.scalar(&args[0], false));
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
            return self.call_defined(name, args, sc);
        };
        if args.len() < spec.min_args as usize
            || (spec.max_args != 255 && args.len() > spec.max_args as usize)
        {
            return R::V(verr(ErrorKind::Value));
        }
        if spec.flags.contains(FnFlags::VOLATILE) {
            self.volatile.set(true);
        }
        let mut first = None;
        match (name, args.first()) {
            ("INDEX", Some(a0)) if !matches!(a0, Expr::Missing) => {
                // Reference form: the areas come from the first argument only.
                match self.eval(a0, false, false) {
                    R::Ref(sr) => return self.index_ref(&[sr], &args[1..]),
                    R::Union(v) => return self.index_ref(&v, &args[1..]),
                    R::Cube(_) | R::ExtCube(_) => return R::V(verr(ErrorKind::Value)),
                    R::V(v) => first = Some(Arg::Val(v)),
                }
            }
            ("AREAS", Some(a0)) if args.len() == 1 => {
                return R::V(match self.eval(a0, false, false) {
                    R::Ref(_) => Value::Number(1.0),
                    R::Union(v) => Value::Number(v.len() as f64),
                    R::Cube(_) | R::ExtCube(_) => verr(ErrorKind::Value),
                    R::V(Value::Error(e)) => verr(e),
                    R::V(_) => verr(ErrorKind::Value),
                });
            }
            _ => {}
        }
        let variadic = spec.max_args == 255;
        let cube = CUBE_FUNCTIONS.contains(&name);
        let rest = match first {
            Some(_) => &args[1..],
            None => args,
        };
        let mut av = match self.eval_args(rest, variadic, cube) {
            Ok(v) => first.into_iter().chain(v).collect::<Vec<Arg>>(),
            Err(k) => return R::V(verr(k)),
        };
        if self.aborted.get() {
            return R::V(verr(ErrorKind::Calc));
        }
        if (self.dynamic || self.array_args) && !sc {
            // Array context of a spilling formula: a multi-cell reference in a parameter that
            // lifts arrays (lookup value, *IF(S) criteria, RANK number, LARGE k, ...) is lifted
            // (one result per cell) instead of read as a range or intersected, so pass it as an
            // array.
            if crate::scalar_params::array_params(name) != 0 {
                for (i, a) in av.iter_mut().enumerate() {
                    if !crate::scalar_params::array_param(name, i) {
                        continue;
                    }
                    if let Arg::Ref(sr) = a {
                        if sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1 {
                            let sr = *sr;
                            *a = Arg::Val(self.ref_array_full(&sr));
                        }
                    }
                }
            }
        }
        if sc && !spec.flags.contains(FnFlags::ARRAY_NATIVE) {
            // Scalar context: multi-cell references passed to scalar parameters are implicitly
            // intersected with the formula's cell instead of being lifted to an array.
            let mask = scalar_params(name);
            for (i, a) in av.iter_mut().enumerate() {
                if i >= 64 || mask & (1 << i) == 0 {
                    continue;
                }
                if let Arg::Ref(sr) = a {
                    if sr.range.r0 != sr.range.r1 || sr.range.c0 != sr.range.c1 {
                        *a = match self.intersect_cell(sr) {
                            Some(at) => Arg::Ref(SheetRange {
                                sheet: sr.sheet,
                                range: CellRange::new(at, at),
                            }),
                            None => Arg::Val(verr(ErrorKind::Value)),
                        };
                    }
                }
            }
        }
        let key = memo_key(name, &av);
        if let Some(k) = &key {
            if let Some(v) = self.host.memo_get(k) {
                return R::V(v);
            }
        }
        let v = match self.subtotal_areas(name, &av) {
            Some(areas) if !areas.is_empty() => {
                let ctx = SkipSubtotals { ev: self, areas };
                (spec.imp)(&CallCtx { ctx: &ctx }, &av)
            }
            _ => (spec.imp)(&CallCtx { ctx: self }, &av),
        };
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

    /// Scalar value of an evaluated argument (implicit intersection for references).
    fn arg_scalar(&self, a: Option<&Arg>) -> Value {
        match a {
            None | Some(Arg::Missing) => Value::Empty,
            Some(Arg::Val(v)) => first_of(v.clone()),
            Some(Arg::Ref(sr)) => self.intersect_value(sr),
        }
    }

    /// For SUBTOTAL, and AGGREGATE with options 0-3, the reference arguments whose cells holding
    /// SUBTOTAL/AGGREGATE formulas must be skipped; None for every other call.
    fn subtotal_areas(&self, name: &str, av: &[Arg]) -> Option<Vec<SheetRange>> {
        let refs: &[Arg] = match name {
            "SUBTOTAL" => av.get(1..)?,
            "AGGREGATE" => {
                let code = num_of(&self.arg_scalar(av.first())).ok()?.trunc();
                let opt = match av.get(1) {
                    None | Some(Arg::Missing) => 0.0,
                    a => num_of(&self.arg_scalar(a)).ok()?.trunc(),
                };
                if !(0.0..=3.0).contains(&opt) {
                    return None;
                }
                if code <= 13.0 {
                    av.get(2..)?
                } else {
                    av.get(2..3)?
                }
            }
            _ => return None,
        };
        Some(
            refs.iter()
                .filter_map(|a| match a {
                    Arg::Ref(sr) => Some(*sr),
                    _ => None,
                })
                .collect(),
        )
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

    /// `A1#` (stored in files as `_xlfn.ANCHORARRAY(A1)`): the spill range of the dynamic-array
    /// formula anchored at A1, as a reference; #REF! when A1 does not spill.
    fn f_anchorarray(&self, args: &[Expr]) -> R {
        if args.len() != 1 {
            return R::V(verr(ErrorKind::Value));
        }
        let sr = match self.eval(&args[0], false, false) {
            R::Ref(sr) => sr,
            R::V(Value::Error(e)) => return R::V(verr(e)),
            _ => return R::V(verr(ErrorKind::Value)),
        };
        let at = CellRef {
            row: sr.range.r0,
            col: sr.range.c0,
        };
        let range = self.host.spill_range(self, sr.sheet, at);
        if self.aborted.get() {
            return R::V(verr(ErrorKind::Calc));
        }
        match range {
            Some(range) => {
                let out = SheetRange {
                    sheet: sr.sheet,
                    range,
                };
                self.dep(out);
                R::Ref(out)
            }
            None => R::V(verr(ErrorKind::Ref)),
        }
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
        if let Some(Expr::Name(n)) = &parsed {
            // A defined name that refers to a range, else a table name.
            return match self.defined_name(n, false) {
                Some(crate::lambda::Bound::Val(R::Ref(sr))) => R::Ref(sr),
                Some(_) => R::V(verr(ErrorKind::Ref)),
                None => match self.table_name(n) {
                    Some(R::Ref(sr)) => R::Ref(sr),
                    _ => R::V(verr(ErrorKind::Ref)),
                },
            };
        }
        let ok = matches!(
            &parsed,
            Some(Expr::Ref(_)) | Some(Expr::Table(_)) | Some(Expr::Binary(BinOp::Range, _, _))
        );
        match parsed {
            Some(e) if ok => match self.eval(&e, false, false) {
                R::Ref(sr) => R::Ref(sr),
                _ => R::V(verr(ErrorKind::Ref)),
            },
            _ => R::V(verr(ErrorKind::Ref)),
        }
    }

    /// INDEX(reference, row, [col], [area]) returning a reference. `areas` are the areas of
    /// the first argument (several for a union); `rest` are the row/col/area expressions,
    /// which are scalars (references are implicitly intersected).
    fn index_ref(&self, areas: &[SheetRange], rest: &[Expr]) -> R {
        let res = (|| -> Result<R, ErrorKind> {
            let row = self.num_arg(rest.first())?;
            let col = self.num_arg(rest.get(1))?;
            let area = self.num_arg(rest.get(2))?.unwrap_or(1.0);
            if area < 1.0 || area as usize > areas.len() {
                return Err(ErrorKind::Ref);
            }
            let sr = areas[area as usize - 1];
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
        if self.aborted.get() {
            return R::V(verr(ErrorKind::Calc));
        }
        match res {
            Ok(r) => r,
            Err(e) => R::V(verr(e)),
        }
    }
}

/// `EvalCtx` for SUBTOTAL/AGGREGATE: cells inside `areas` that the host reports as holding
/// SUBTOTAL/AGGREGATE formulas read as empty and are skipped by scans.
struct SkipSubtotals<'e, 'a> {
    ev: &'e Ev<'a>,
    areas: Vec<SheetRange>,
}

impl SkipSubtotals<'_, '_> {
    fn skip(&self, sheet: SheetId, at: CellRef) -> bool {
        self.areas.iter().any(|a| {
            a.sheet == sheet
                && (a.range.r0..=a.range.r1).contains(&at.row)
                && (a.range.c0..=a.range.c1).contains(&at.col)
        }) && self.ev.host.is_subtotal_cell(sheet, at)
    }
}

impl EvalCtx for SkipSubtotals<'_, '_> {
    fn now_serial(&self) -> f64 {
        self.ev.now_serial()
    }
    fn date_system(&self) -> DateSystem {
        self.ev.date_system()
    }
    fn locale(&self) -> &Locale {
        self.ev.locale()
    }
    fn current(&self) -> (SheetId, CellRef) {
        self.ev.current()
    }
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        if self.skip(sheet, at) {
            Value::Empty
        } else {
            self.ev.value(sheet, at)
        }
    }
    fn scan(&self, range: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let sheet = range.sheet;
        self.ev
            .scan(range, &mut |at, v| self.skip(sheet, at) || f(at, v));
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        self.ev.used_range(sheet)
    }
    fn formula_text(&self, sheet: SheetId, at: CellRef) -> Option<String> {
        self.ev.formula_text(sheet, at)
    }
    fn rand(&self) -> f64 {
        self.ev.rand()
    }
    fn cancelled(&self) -> bool {
        self.ev.cancelled()
    }
}

/// Strips the `_xlfn.` / `_xlws.` file prefixes kept on names the parser does not know, so a
/// function registered later still evaluates.
fn strip_fn_prefix(name: &str) -> &str {
    let mut n = name;
    for p in ["_xlfn.", "_xlws."] {
        if n.len() > p.len() && n.is_char_boundary(p.len()) && n[..p.len()].eq_ignore_ascii_case(p)
        {
            n = &n[p.len()..];
        }
    }
    n
}

/// Bit mask of the parameters of a vg-fn function that take a single value and are lifted
/// over arrays (bit i = argument i; mirrors the masks the functions pass to
/// `vg_fn::util::lift`). In a scalar context a multi-cell reference passed there is implicitly
/// intersected with the formula's cell. 0 = the function has no such parameter (aggregates,
/// lookups, reference functions such as ISREF). Checked against vg-fn by a unit test.
fn scalar_params(name: &str) -> u64 {
    crate::scalar_params::scalar_params(name)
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
    Some(Expr::Ref(RefExpr::new(sheet, kind)))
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
    fn formula_text(&self, sheet: SheetId, at: CellRef) -> Option<String> {
        self.host.formula_text(self, sheet, at)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// Sheet 0 only, cells keyed by (row, col).
    #[derive(Default)]
    struct Cells(BTreeMap<(u64, u32), Value>);

    impl Cells {
        fn set(&mut self, a1: &str, v: Value) {
            let at = vg_core::parse_a1(a1).expect("A1");
            self.0.insert((at.row, at.col), v);
        }
    }

    impl CellProvider for Cells {
        fn value(&self, _s: SheetId, at: CellRef) -> Value {
            self.0
                .get(&(at.row, at.col))
                .cloned()
                .unwrap_or(Value::Empty)
        }
        fn scan(
            &self,
            _s: SheetId,
            r: CellRange,
            _c: &Cancel,
            f: &mut dyn FnMut(CellRef, &Value) -> bool,
        ) -> vg_core::Result<()> {
            for (&(row, col), v) in &self.0 {
                if (r.r0..=r.r1).contains(&row)
                    && (r.c0..=r.c1).contains(&col)
                    && !f(CellRef { row, col }, v)
                {
                    break;
                }
            }
            Ok(())
        }
        fn used_range(&self, _s: SheetId) -> CellRange {
            let r1 = self.0.keys().map(|k| k.0).max().unwrap_or(0);
            let c1 = self.0.keys().map(|k| k.1).max().unwrap_or(0);
            CellRange {
                r0: 0,
                c0: 0,
                r1,
                c1,
            }
        }
        fn sheet_id(&self, name: &str) -> Option<SheetId> {
            name.eq_ignore_ascii_case("Sheet1").then_some(SheetId(0))
        }
        fn date_system(&self) -> DateSystem {
            DateSystem::Y1900
        }
    }

    /// Host that reports some cells as holding SUBTOTAL/AGGREGATE formulas.
    struct SubtotalHost<'a> {
        p: &'a Cells,
        subtotals: BTreeSet<(u64, u32)>,
    }

    impl Host for SubtotalHost<'_> {
        fn cell(&self, _ev: &Ev<'_>, s: SheetId, at: CellRef) -> Value {
            self.p.value(s, at)
        }
        fn scan(&self, _ev: &Ev<'_>, sr: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
            let _ = self.p.scan(sr.sheet, sr.range, &Cancel::default(), f);
        }
        fn used_range(&self, s: SheetId) -> CellRange {
            self.p.used_range(s)
        }
        fn is_subtotal_cell(&self, _s: SheetId, at: CellRef) -> bool {
            self.subtotals.contains(&(at.row, at.col))
        }
    }

    fn eval_at(host: &dyn Host, p: &Cells, reg: &Registry, src: &str, at: &str) -> Value {
        let e = crate::parse::parse(
            src,
            &ParseCtx {
                sheet: SheetId(0),
                sheet_names: Vec::new(),
            },
        )
        .expect("parse");
        let at = vg_core::parse_a1(at).expect("A1");
        Ev::new(p, host, reg, SheetId(0), at, 45000.0, Rand::Fixed(0.5)).eval_formula(&e)
    }

    #[test]
    fn subtotal_skips_nested_subtotal_cells() {
        let reg = vg_fn::default_registry();
        let mut p = Cells::default();
        // A2 = SUBTOTAL(9,A1) (its cached value 10), A4 = SUBTOTAL(9,A1:A3).
        p.set("A1", Value::Number(10.0));
        p.set("A2", Value::Number(10.0));
        p.set("A3", Value::Number(5.0));
        let host = SubtotalHost {
            p: &p,
            subtotals: [(1, 0)].into_iter().collect(),
        };
        let n = |x: f64| Value::Number(x);
        assert_eq!(eval_at(&host, &p, &reg, "SUBTOTAL(9,A1:A3)", "A4"), n(15.0));
        assert_eq!(
            eval_at(&host, &p, &reg, "SUBTOTAL(109,A1:A3)", "A4"),
            n(15.0)
        );
        assert_eq!(eval_at(&host, &p, &reg, "SUBTOTAL(2,A1:A3)", "A4"), n(2.0));
        assert_eq!(eval_at(&host, &p, &reg, "SUBTOTAL(9,A2)", "A4"), n(0.0));
        assert_eq!(
            eval_at(&host, &p, &reg, "SUBTOTAL(9,(A1,A2))", "A4"),
            n(10.0)
        );
        assert_eq!(
            eval_at(&host, &p, &reg, "AGGREGATE(9,0,A1:A3)", "A4"),
            n(15.0)
        );
        assert_eq!(
            eval_at(&host, &p, &reg, "AGGREGATE(9,3,A1:A3)", "A4"),
            n(15.0)
        );
        assert_eq!(
            eval_at(&host, &p, &reg, "AGGREGATE(9,4,A1:A3)", "A4"),
            n(25.0)
        );
        assert_eq!(
            eval_at(&host, &p, &reg, "AGGREGATE(14,2,A1:A3,1)", "A4"),
            n(10.0)
        );
        assert_eq!(
            eval_at(&host, &p, &reg, "AGGREGATE(14,6,A1:A3,1)", "A4"),
            n(10.0)
        );
        assert_eq!(eval_at(&host, &p, &reg, "SUM(A1:A3)", "A4"), n(25.0));
        // The default host knows no formulas: nothing is skipped.
        let plain = ProviderHost(&p);
        assert_eq!(
            eval_at(&plain, &p, &reg, "SUBTOTAL(9,A1:A3)", "A4"),
            n(25.0)
        );
    }

    #[test]
    fn intersection_chain_is_iterative() {
        let src = vec!["A1"; 1000].join(" ");
        let range_chain = vec!["A1"; 1000].join(":");
        let h = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let reg = vg_fn::default_registry();
                let mut p = Cells::default();
                p.set("A1", Value::Number(4.0));
                (
                    crate::eval_standalone(&src, &p, &reg),
                    crate::eval_standalone(&range_chain, &p, &reg),
                )
            })
            .expect("spawn");
        let (a, b) = h.join().expect("no stack overflow");
        assert_eq!(a, Value::Number(4.0));
        assert_eq!(b, Value::Number(4.0));
    }

    #[test]
    fn fn_prefix_stripping() {
        assert_eq!(strip_fn_prefix("_xlfn._xlws.FILTER"), "FILTER");
        assert_eq!(strip_fn_prefix("_XLFN.XLOOKUP"), "XLOOKUP");
        assert_eq!(strip_fn_prefix("SUM"), "SUM");
        assert_eq!(strip_fn_prefix("_xlfn."), "_xlfn.");
    }

    /// Every cell reads 1; used for probing which parameters vg-fn functions lift.
    struct Ones;

    impl EvalCtx for Ones {
        fn now_serial(&self) -> f64 {
            45000.0
        }
        fn date_system(&self) -> DateSystem {
            DateSystem::Y1900
        }
        fn locale(&self) -> &Locale {
            Locale::en_us()
        }
        fn current(&self) -> (SheetId, CellRef) {
            (SheetId(0), CellRef { row: 99, col: 9 })
        }
        fn value(&self, _s: SheetId, _at: CellRef) -> Value {
            Value::Number(1.0)
        }
        fn scan(&self, r: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
            for row in r.range.r0..=r.range.r1 {
                for col in r.range.c0..=r.range.c1 {
                    if !f(CellRef { row, col }, &Value::Number(1.0)) {
                        return;
                    }
                }
            }
        }
        fn used_range(&self, _s: SheetId) -> CellRange {
            CellRange {
                r0: 0,
                c0: 0,
                r1: 9,
                c1: 9,
            }
        }
        fn rand(&self) -> f64 {
            0.5
        }
        fn cancelled(&self) -> bool {
            false
        }
    }

    /// `scalar_params` must match the parameters vg-fn actually lifts over arrays: a
    /// non-array-native function given one multi-cell reference returns an array exactly when
    /// that parameter is lifted.
    #[test]
    fn scalar_params_match_vg_fn() {
        let reg = vg_fn::default_registry();
        let multi = Arg::Ref(SheetRange {
            sheet: SheetId(0),
            range: CellRange {
                r0: 0,
                c0: 0,
                r1: 1,
                c1: 0,
            },
        });
        let mut bad = Vec::new();
        for s in reg.iter() {
            if s.flags.contains(FnFlags::ARRAY_NATIVE) {
                continue;
            }
            let max = s.max_args.min(8);
            for n in s.min_args.max(1)..=max.max(s.min_args) {
                for i in 0..n as usize {
                    let mut a = vec![Arg::Val(Value::Number(1.0)); n as usize];
                    a[i] = multi.clone();
                    let lifted = matches!((s.imp)(&CallCtx { ctx: &Ones }, &a), Value::Array(_));
                    let listed = scalar_params(s.name) & (1 << i) != 0;
                    if lifted != listed {
                        bad.push(format!("{} arg {i} of {n}: lifted={lifted}", s.name));
                    }
                }
            }
        }
        assert!(
            bad.is_empty(),
            "scalar_params out of date:\n{}",
            bad.join("\n")
        );
    }

    /// `array_param` must select the same arguments as the mask rule vg-fn's `lift_arrays`
    /// uses, including past argument 64.
    #[test]
    fn array_param_matches_vg_fn_mask_bit() {
        for s in vg_fn::default_registry().iter() {
            let mask = crate::scalar_params::array_params(s.name);
            for i in 0..255 {
                assert_eq!(
                    crate::scalar_params::array_param(s.name, i),
                    vg_fn::util::mask_bit(mask, i),
                    "{} arg {i}",
                    s.name
                );
            }
        }
    }

    /// Every parameter listed by `array_params` must lift an inline array in vg-fn (the
    /// evaluator only converts references there to arrays; vg-fn does the lifting).
    #[test]
    fn array_params_match_vg_fn() {
        let reg = vg_fn::default_registry();
        let arr = Arg::Val(Value::Array(std::sync::Arc::new(vg_core::ArrayVal {
            rows: 2,
            cols: 1,
            data: vec![Value::Number(1.0), Value::Number(1.0)],
        })));
        let mut bad = Vec::new();
        let (mut seen, mut past_64) = (0, 0);
        for s in reg.iter() {
            let mask = crate::scalar_params::array_params(s.name);
            if mask == 0 {
                continue;
            }
            seen += 1;
            let small = s.max_args.min(8).max(s.min_args) as usize;
            // Variadic functions (the *IFS) also at argument 64 and later, with an even and an
            // odd argument count.
            let counts: &[usize] = if s.max_args == 255 {
                &[small, 68, 69]
            } else {
                &[small]
            };
            for &n in counts {
                let from = if n > 64 { 62 } else { 0 };
                for i in from..n {
                    if !crate::scalar_params::array_param(s.name, i) {
                        continue;
                    }
                    if i >= 64 {
                        past_64 += 1;
                    }
                    let mut a = vec![Arg::Val(Value::Number(1.0)); n];
                    a[i] = arr.clone();
                    if !matches!((s.imp)(&CallCtx { ctx: &Ones }, &a), Value::Array(_)) {
                        bad.push(format!("{} arg {i} of {n}", s.name));
                    }
                }
            }
        }
        assert_eq!(
            seen, 25,
            "every array_params entry names a registered function"
        );
        assert!(
            past_64 >= 10,
            "the *IFS criteria past argument 64 are checked"
        );
        assert!(bad.is_empty(), "not lifted by vg-fn:\n{}", bad.join("\n"));
    }
}
