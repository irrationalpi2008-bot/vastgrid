//! Excel formula language: lexer, Pratt parser, printer, reference shifting, evaluator with Excel
//! coercion rules, special forms, dependency graph and incremental recalculation. Owned by WP4.
//! Worksheet functions are NOT here (vg-fn); this crate only evaluates operators and special forms.
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, DefinedName, ErrorKind, ListObject, Registry,
    SheetId, Value,
};

mod adjust;
mod array_eval;
mod engine;
mod eval;
mod external;
mod groupby;
mod lambda;
mod lexer;
mod names;
mod parse;
mod scalar_params;
mod shift;
mod spill_index;
mod tables;

pub use adjust::{
    adjust_name_refs, adjust_refs, adjust_table_columns, clamp_rows, column_edits,
    rename_sheet_text, ColumnEdit, RefEdit,
};
pub use array_eval::{implicit_intersection, legacy_form, needs_array_eval};
pub use external::{
    display_external, external_refs, renumber_external_links, resolve_external_books, ExternalLinks,
};
pub use parse::{MAX_ARGS, MAX_COL, MAX_FORMULA_LEN, MAX_NESTING, MAX_ROW, MAX_TREE_DEPTH};
pub use tables::{TableArea, TableRef};

/// Whether `e` has a structured reference (`Sales[Qty]`, `[@Qty]`).
pub fn has_table_refs(e: &Expr) -> bool {
    !tables::table_refs(e).is_empty()
}

/// Whether `e` reads an Excel table: it has a structured reference, or uses a name for
/// which `reads_table` is true (a table name, or a defined name defined through one; checked
/// case-insensitively by the caller). A name bound by LET or LAMBDA counts too: the answer
/// errs on the side of yes.
pub fn reads_tables(e: &Expr, reads_table: &dyn Fn(&str) -> bool) -> bool {
    if has_table_refs(e) {
        return true;
    }
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Name(n) if reads_table(n) => return true,
            Expr::Call { name, args } => {
                if reads_table(name) {
                    return true;
                }
                st.extend(args.iter());
            }
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Array(rows) => st.extend(rows.iter().flatten()),
            Expr::Invoke(f, args) => {
                st.push(f);
                st.extend(args.iter());
            }
            _ => {}
        }
    }
    false
}

/// The first and last sheet the reference `r` of a formula on sheet `own` covers, as written:
/// one sheet for an ordinary reference, the endpoints of a 3D one (either way round; the
/// sheets between them are [`CellProvider::sheets_between`]). None when a named sheet does not
/// exist.
pub(crate) fn sheet_span(
    p: &dyn CellProvider,
    own: SheetId,
    r: &RefExpr,
) -> Option<(SheetId, SheetId)> {
    sheet_span_of(p, own, &r.sheet, &r.sheet_end)
}

/// [`sheet_span`] of a reference given by its sheet names.
pub(crate) fn sheet_span_of(
    p: &dyn CellProvider,
    own: SheetId,
    sheet: &Option<String>,
    sheet_end: &Option<String>,
) -> Option<(SheetId, SheetId)> {
    match (sheet, sheet_end) {
        (None, _) => Some((own, own)),
        (Some(a), None) => p.sheet_id(a).map(|s| (s, s)),
        (Some(a), Some(b)) => Some((p.sheet_id(a)?, p.sheet_id(b)?)),
    }
}

/// Intersection of two ranges.
pub(crate) fn util_intersect(a: CellRange, b: CellRange) -> Option<CellRange> {
    let r0 = a.r0.max(b.r0);
    let r1 = a.r1.min(b.r1);
    let c0 = a.c0.max(b.c0);
    let c1 = a.c1.min(b.c1);
    (r0 <= r1 && c0 <= c1).then_some(CellRange { r0, c0, r1, c1 })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub msg: String,
    /// Byte offset into the source.
    pub pos: usize,
}
impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "formula error at {}: {}", self.pos, self.msg)
    }
}
impl std::error::Error for ParseError {}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UnOp {
    Plus,
    Neg,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// ':' range operator between two reference expressions.
    Range,
    /// ' ' intersection.
    Intersect,
    /// ',' union (only inside parentheses).
    Union,
}

/// A construct of a formula the engine cannot calculate ([`Engine::unsupported`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Unsupported {
    /// The text does not parse.
    Syntax,
    /// A name that is neither a LET/LAMBDA name nor a workbook defined name of the engine
    /// ([`Engine::set_names`]), or a defined name that refers to itself.
    DefinedName,
    /// A function that is neither built in nor a special form (add-in, cube, web, pivot and
    /// other unimplemented functions).
    Function,
    /// A range between references on different sheets (`Sheet1!A1:Sheet2!B2`), a reference
    /// (3D endpoints included) to a sheet the workbook does not have, or an external
    /// reference to a link it does not have.
    Reference,
    /// A structured reference to a table the engine does not know ([`Engine::set_tables`]).
    Table,
}

impl Unsupported {
    /// Short description for messages ("defined names", ...).
    pub fn describe(self) -> &'static str {
        match self {
            Unsupported::Syntax => "formulas the engine cannot read",
            Unsupported::DefinedName => "undefined or circular names",
            Unsupported::Function => "unsupported functions",
            Unsupported::Reference => "external or unresolvable sheet references",
            Unsupported::Table => "references to unknown tables",
        }
    }
}

/// One coordinate of a reference with its `$` marker. `idx` is 0-based.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Axis {
    pub idx: u64,
    pub abs: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RefKind {
    Cell {
        row: Axis,
        col: Axis,
    },
    Range {
        r0: Axis,
        c0: Axis,
        r1: Axis,
        c1: Axis,
    },
    /// A:C
    Cols {
        c0: Axis,
        c1: Axis,
    },
    /// 1:3
    Rows {
        r0: Axis,
        r1: Axis,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefExpr {
    /// None = current sheet; Some("My Sheet") unquoted name. For a 3D reference the first
    /// sheet as written.
    pub sheet: Option<String>,
    /// Last sheet of a 3D reference as written (`Sheet1:Sheet3!A1`, `'Jan:Mar'!B2`); the
    /// reference covers every sheet between `sheet` and this one in workbook tab order (either
    /// way round). None for an ordinary reference. Only set together with `sheet`.
    pub sheet_end: Option<String>,
    pub kind: RefKind,
}

/// Which workbook an external reference points into.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExtBook {
    /// `[1]`: the 1-based position of the link (`xl/externalLinks/externalLink1.xml`), the
    /// way files store it.
    Index(u32),
    /// `[Book2.xlsx]` or `'C:\path\[Book2.xlsx]Sheet1'!A1`: the way Excel shows it, as
    /// typed. [`resolve_external_books`] turns it into an [`ExtBook::Index`].
    File { dir: String, name: String },
}

/// What an external reference names inside the other workbook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtTarget {
    /// A cell or range (`Sheet1!A1:B2`).
    Ref(RefKind),
    /// A defined name of the other workbook (`[1]!Rate`, `[1]Sheet1!LocalName`).
    Name(String),
}

/// An external workbook reference: `[1]Sheet1!A1`, `[1]Sheet1!A1:B2`, `[1]!Name`,
/// `'[1]My Sheet'!A1`, and 3D references `[1]Jan:Mar!A1` (the same range on each sheet of the
/// other workbook between the two, in its tab order; only the functions that take 3D
/// references of this workbook accept them). It reads the values the file cached for that workbook
/// ([`Engine::set_externals`]); it never depends on a cell of this workbook, and structural
/// edits leave it alone (it points into another workbook).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtRef {
    pub book: ExtBook,
    /// Sheet of the other workbook; None only for a workbook-scoped name.
    pub sheet: Option<String>,
    /// Last sheet of a 3D reference into the other workbook (`[1]Jan:Mar!A1`: `sheet` is
    /// `Jan`, this `Mar`; either way round). None for an ordinary external reference. Only
    /// set together with `sheet` and an [`ExtTarget::Ref`].
    pub sheet_end: Option<String>,
    pub target: ExtTarget,
}

impl RefExpr {
    /// A reference on one sheet (`sheet` None: the formula's own).
    pub fn new(sheet: Option<String>, kind: RefKind) -> RefExpr {
        RefExpr {
            sheet,
            sheet_end: None,
            kind,
        }
    }

    /// Whether this is a 3D reference (it spans sheets `sheet` to `sheet_end`).
    pub fn is_3d(&self) -> bool {
        self.sheet_end.is_some()
    }

    /// The same reference (same sheets) with another `kind`.
    pub fn with_kind(&self, kind: RefKind) -> RefExpr {
        RefExpr {
            sheet: self.sheet.clone(),
            sheet_end: self.sheet_end.clone(),
            kind,
        }
    }
}

/// Canonical syntax tree. Precedence (high to low): invocation `f(1)(2)`; ':' ' ' ','; unary
/// minus (binds tighter than ^, so -2^2 = 4); postfix %; ^ (LEFT associative, 2^3^2 = 64); * /;
/// + -; &; comparisons.
///
/// LET names and LAMBDA parameters are [`Expr::Name`]s (kept as written, including the
/// `_xlpm.` prefix files use); a call of a bound name is an ordinary [`Expr::Call`].
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Num(f64),
    Str(Arc<str>),
    Bool(bool),
    Err(ErrorKind),
    Ref(RefExpr),
    /// A reference into another workbook (see [`ExtRef`]).
    External(Box<ExtRef>),
    /// A structured reference to an Excel table (`Sales[Amount]`, `[@Qty]`), resolved
    /// against the engine's tables when evaluated; printed exactly as written.
    Table(Box<TableRef>),
    /// A name as written: a LET/LAMBDA name, or `[name]` (brackets included) for an optional
    /// LAMBDA parameter.
    Name(String),
    Unary(UnOp, Box<Expr>),
    Percent(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// `name` is upper-cased; unknown names evaluate to #NAME? but print back unchanged.
    Call {
        name: String,
        args: Vec<Expr>,
    },
    /// {1,2;3,4}
    Array(Vec<Vec<Expr>>),
    /// Call of the value of an expression (a lambda) with arguments: `LAMBDA(x,x+1)(5)`,
    /// `f(1)(2)`. The callee parses as a function call, another invocation or a parenthesised
    /// expression immediately followed by `(`; any other callee prints in parentheses.
    Invoke(Box<Expr>, Vec<Expr>),
    /// Omitted argument.
    Missing,
}

#[derive(Clone, Debug)]
pub struct ParseCtx {
    pub sheet: SheetId,
    pub sheet_names: Vec<String>,
}

/// `src` is the formula WITHOUT the leading '=' (the XLSX file dialect: comma separators, en-US names).
pub fn parse(src: &str, ctx: &ParseCtx) -> Result<Expr, ParseError> {
    parse::parse(src, ctx)
}
/// Canonical text without leading '='.
pub fn print(e: &Expr) -> String {
    let mut s = String::new();
    parse::print_into(&mut s, e, parse::Style::File);
    s
}

/// Like [`print`] (the file dialect, numbers written exactly) but with the `@` operator for
/// the stored `SINGLE(x)` calls: the text of a formula with explicit implicit intersection
/// ([`implicit_intersection`]) for the user to see and edit. [`parse`] reads it back.
pub fn print_with_at(e: &Expr) -> String {
    let mut s = String::new();
    parse::print_into(&mut s, e, parse::Style::At);
    s
}

/// Like [`print`] for showing to the user (FORMULATEXT): `A1#` and `@A1:A3` instead of the
/// stored `ANCHORARRAY(A1)` / `SINGLE(A1:A3)` calls, and numbers as Excel's General format
/// writes them (15 significant digits, `1E+20`). Not for the XLSX writer.
pub fn print_display(e: &Expr) -> String {
    let mut s = String::new();
    parse::print_into(&mut s, e, parse::Style::Display);
    s
}
/// Copy/fill/shared-formula translation: relative parts move, `$` parts stay, off-grid => #REF!.
///
/// Only reference tokens are rewritten; spacing, parentheses and strings are preserved.
pub fn shift_formula(src: &str, d_row: i64, d_col: i64) -> Result<String, ParseError> {
    shift::shift_formula(src, d_row, d_col)
}
/// Shifts the relative parts of every reference in `e`; references leaving the grid become
/// `#REF!`.
pub fn shift_expr(e: &Expr, d_row: i64, d_col: i64) -> Expr {
    shift::shift_expr(e, d_row, d_col)
}
/// All references the formula reads (for the dependency graph).
pub fn precedents(e: &Expr) -> Vec<RefExpr> {
    shift::precedents(e)
}
/// True when the formula calls a volatile function (NOW, TODAY, RAND, RANDBETWEEN, OFFSET,
/// INDIRECT, or any function registered with `FnFlags::VOLATILE`).
pub fn is_volatile(e: &Expr, reg: &Registry) -> bool {
    shift::is_volatile(e, reg)
}

/// How a formula takes part in an array formula.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ArrayMode {
    /// An ordinary formula with legacy implicit intersection.
    Scalar,
    /// An Excel 365 dynamic-array formula: a multi-cell result spills.
    Dynamic,
    /// A legacy Ctrl+Shift+Enter array formula over this range (its top-left cell is the
    /// anchor; see [`Engine::set_formula_array`]).
    Fixed(CellRange),
}

#[derive(Clone, Debug)]
pub struct CalcOptions {
    pub manual: bool,
    /// Iterative calculation for circular references (default off: cycle => 0 + flagged).
    pub iterate: bool,
    pub max_iter: u32,
    pub max_delta: f64,
}
impl Default for CalcOptions {
    fn default() -> Self {
        CalcOptions {
            manual: false,
            iterate: false,
            max_iter: 100,
            max_delta: 0.001,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RecalcStatus {
    Done,
    Partial { remaining: u64 },
    Cancelled,
}

/// Sparse formula store + dependency graph + incremental evaluator. Only formula cells are stored
/// (a CSV of 100M plain cells costs nothing). Range precedents are kept as rectangles in an
/// interval index so an edit inside SUM(A:A) dirties its dependents in O(log n).
pub struct Engine {
    inner: engine::EngineImpl,
}

impl Engine {
    pub fn new(reg: Arc<Registry>, opts: CalcOptions) -> Self {
        Engine {
            inner: engine::EngineImpl::new(reg, opts),
        }
    }
    pub fn set_formula(&mut self, s: SheetId, at: CellRef, src: &str) -> Result<(), ParseError> {
        self.inner.set_formula(s, at, src)
    }
    /// "Calculated column": one relative-reference template over `range`, evaluated lazily per
    /// requested cell and never materialised (O(1) memory for 100M rows).
    pub fn set_formula_block(
        &mut self,
        s: SheetId,
        range: CellRange,
        anchor_src: &str,
    ) -> Result<(), ParseError> {
        self.inner.set_formula_block(s, range, anchor_src)
    }
    pub fn clear(&mut self, s: SheetId, range: CellRange) {
        self.inner.clear(s, range)
    }
    /// A plain input cell changed: dirty its dependents.
    pub fn mark_changed(&mut self, s: SheetId, at: CellRef) {
        self.inner.mark_changed(s, at)
    }
    /// Time-budgeted incremental recalculation (explicit work stack, no recursion).
    pub fn recalc(
        &mut self,
        p: &dyn CellProvider,
        budget: Duration,
        cancel: &Cancel,
    ) -> RecalcStatus {
        self.inner.recalc(p, budget, cancel)
    }
    /// Cached value only (no evaluation). Cells inside a spill range report the spilled value.
    pub fn value(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.inner.value(s, at)
    }
    /// Evaluates a dirty/virtual cell on demand (viewport pull); a cell inside a spill range
    /// brings its anchor up to date and returns the spilled value.
    pub fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value {
        self.inner.ensure(p, s, at)
    }
    pub fn formula_text(&self, s: SheetId, at: CellRef) -> Option<String> {
        self.inner.formula_text(s, at)
    }
    /// Ranges whose values changed since the last call (UI invalidation).
    pub fn drain_changed(&mut self) -> Vec<(SheetId, CellRange)> {
        self.inner.drain_changed()
    }
    pub fn circular_cells(&self) -> Vec<(SheetId, CellRef)> {
        self.inner.circular_cells()
    }
    /// Whether formulas stored by [`Engine::set_formula`] from now on use Excel 365
    /// dynamic-array semantics (default false: legacy implicit intersection, as formulas
    /// stored without the dynamic-array flag in XLSX files).
    pub fn set_dynamic_arrays(&mut self, on: bool) {
        self.inner.set_dynamic_arrays(on)
    }
    /// Stores a formula with explicit semantics. With `dynamic` a multi-cell result spills from
    /// `at` into the cells to its right and below; when any of them holds data, another
    /// formula, a formula block or another spill, or the result runs off the grid, the cell
    /// shows `#SPILL!` (and is re-evaluated once that cell changes). Spilled values are served
    /// by [`Engine::value`] / [`Engine::ensure`] for every cell of the spill range, are seen by
    /// other formulas, and `A1#` (`_xlfn.ANCHORARRAY(A1)`) refers to the range.
    pub fn set_formula_dynamic(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        dynamic: bool,
    ) -> Result<(), ParseError> {
        self.inner.set_formula_mode(s, at, src, dynamic)
    }
    /// Stores a formula with explicit array semantics (dirty, like
    /// [`Engine::set_formula_dynamic`]). [`ArrayMode::Fixed`] is a legacy Ctrl+Shift+Enter
    /// array formula over a fixed range anchored at `at`: it is evaluated in array context and
    /// its result is fitted to the range (a scalar fills it, a single row/column repeats,
    /// cells past the result are `#N/A`); the other cells of the range read the fitted
    /// values like spilled cells. Like a spill, data or another formula inside the range
    /// makes the anchor show `#SPILL!`.
    pub fn set_formula_array(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: ArrayMode,
    ) -> Result<(), ParseError> {
        self.inner.set_formula_array(s, at, src, mode)
    }
    /// Registers a formula whose result is already known (the cached value of a formula
    /// stored in a file) WITHOUT evaluating anything: the cell is clean and shows `cached`
    /// until one of its precedents changes. Precedents are taken from the formula text
    /// (every reference, sheet names resolved through `p`; OFFSET/INDIRECT targets are
    /// covered because those functions are volatile), so a later
    /// [`Engine::mark_changed`] / [`Engine::set_formula`] / [`Engine::clear`] of any input
    /// dirties it and its dependents exactly like a formula that was evaluated. Volatile
    /// formulas are re-evaluated by every following [`Engine::recalc`] pass, as entered ones.
    ///
    /// For an array formula (`mode` not [`ArrayMode::Scalar`]) `cached` is the whole result
    /// as `Value::Array` (row-major over the spill / fixed range, anchor first); a dynamic
    /// array's spill is seeded with it, so readers of its cells see the cached values and
    /// a later re-evaluation that shrinks it releases the cells it no longer covers.
    /// Replacing an existing formula dirties that cell's readers.
    pub fn set_formula_cached(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: ArrayMode,
        cached: Value,
    ) -> Result<(), ParseError> {
        self.inner.set_formula_cached(p, s, at, src, mode, cached)
    }
    /// Array semantics of the formula stored at `at` (None when no formula is stored there;
    /// formula blocks report None).
    pub fn array_mode(&self, s: SheetId, at: CellRef) -> Option<ArrayMode> {
        self.inner.array_mode(s, at)
    }
    /// The settled result of the formula stored at `at`, in the form
    /// [`Engine::set_formula_cached`] takes: `Value::Array` of the whole spill/fixed range for
    /// a spilling array formula, else the cell value. None when there is no formula there or
    /// its result is not final (dirty, never evaluated, a blocked spill or circular).
    pub fn cached_result(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.inner.cached_result(s, at)
    }
    /// Cells of `range` that store a formula (row-major; formula blocks are not included).
    pub fn formulas_in(&self, s: SheetId, range: CellRange) -> Vec<CellRef> {
        self.inner.formulas_in(s, range)
    }
    /// Registers a formula stored in a file at `at`: with its `cached` result like
    /// [`Engine::set_formula_cached`] (nothing evaluated), or dirty when `cached` is None
    /// (computed by the next recalculation). A formula the engine cannot calculate
    /// ([`Engine::unsupported`]) is not stored: the reason comes back and the cell is left
    /// to show its cached value.
    pub fn set_formula_stored(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: ArrayMode,
        cached: Option<Value>,
    ) -> Result<(), Unsupported> {
        self.inner.set_formula_stored(p, s, at, src, mode, cached)
    }
    /// What in the formula `src` (file dialect, without '=') this engine cannot calculate, if
    /// anything: it would show `#NAME?`/`#REF!` where Excel computes a value. Formulas stored
    /// in a file with such a construct are best left showing the value the file cached.
    /// Defined names are looked up as for a formula on the first sheet; see
    /// [`Engine::unsupported_on`].
    pub fn unsupported(&self, p: &dyn CellProvider, src: &str) -> Option<Unsupported> {
        self.inner.unsupported_on(p, SheetId(0), src)
    }
    /// [`Engine::unsupported`] for a formula on sheet `s` (sheet-scoped defined names of `s`
    /// are visible to it). A defined name is supported when its definition is, transitively;
    /// a name defined through itself is [`Unsupported::DefinedName`].
    pub fn unsupported_on(
        &self,
        p: &dyn CellProvider,
        s: SheetId,
        src: &str,
    ) -> Option<Unsupported> {
        self.inner.unsupported_on(p, s, src)
    }
    /// Replaces the workbook defined names formulas can use (`Rate`, `SUM(Sales)`,
    /// `Double(3)`). Names are case-insensitive; a sheet-scoped name shadows a
    /// workbook-scoped one for formulas on its sheet, and LET/LAMBDA names shadow both. A
    /// definition is evaluated where the name is used: references without a sheet are on the
    /// name's sheet (sheet-scoped) or the formula's sheet (workbook-scoped), relative
    /// references are offsets from A1 resolved against the formula's cell (wrapping around
    /// the grid, as Excel stores them). An unknown name, a definition that does not parse and a
    /// name defined through itself evaluate to `#NAME?`.
    ///
    /// When the names change, every formula that mentions a name is recalculated.
    pub fn set_names(&mut self, names: &[DefinedName]) {
        self.inner.set_names(names)
    }
    /// Replaces the linked workbooks' cached cells that external references (`[1]Sheet1!A1`)
    /// read: book `n` is the n-th entry. Formulas with an external reference are recalculated;
    /// one pointing at a book that is not listed is [`Unsupported::Reference`] when stored and
    /// `#REF!` when evaluated.
    pub fn set_externals(&mut self, books: &[vg_core::ExternalBook]) {
        self.inner.set_externals(books)
    }
    /// Sheets were added, renamed, moved, deleted or brought back: recalculates the formulas
    /// that cover a span of sheets (3D references, also through a defined name) and those that
    /// name one of `names`, which may exist now or no longer.
    pub fn sheets_changed(&mut self, names: &[String]) {
        self.inner.sheets_changed(names)
    }
    /// Replaces the Excel tables structured references (`Sales[Amount]`, `[@Qty]`,
    /// `Sales[#Totals]`) and bare table names (`SUM(Sales)`) refer to. Table and column names
    /// are case-insensitive; see the `tables` module for the semantics of each specifier.
    /// When the tables change, every formula with a structured reference or a name is
    /// recalculated.
    pub fn set_tables(&mut self, tables: &[ListObject]) {
        self.inner.set_tables(tables)
    }
    /// Input cells of `range` changed: dirty their dependents (like [`Engine::mark_changed`]
    /// for every cell of the range, in one step).
    pub fn mark_range_changed(&mut self, s: SheetId, range: CellRange) {
        self.inner.mark_range_changed(s, range)
    }
    /// The contents of `range` moved (rows or columns were inserted or deleted there): dirty
    /// the formulas that read a RANGE intersecting it (whole columns and rows included),
    /// transitively, and the formulas that read a cell there through a 3D reference (a
    /// structural edit of one sheet does not rewrite those). Readers of other single cells
    /// there are not touched: their references follow the cells they read.
    pub fn mark_range_readers_changed(&mut self, s: SheetId, range: CellRange) {
        self.inner.mark_range_readers_changed(s, range)
    }
    /// The range a dynamic-array formula at `at` currently spills into (anchor included); None
    /// when it holds no formula, does not spill, or is blocked (`#SPILL!`).
    pub fn spill_range(&self, s: SheetId, at: CellRef) -> Option<CellRange> {
        self.inner.spill_range(s, at)
    }
    /// The anchor of the spill covering `at` (`at` itself for an anchor), if any.
    pub fn spill_anchor(&self, s: SheetId, at: CellRef) -> Option<CellRef> {
        self.inner.spill_anchor(s, at)
    }
}

/// Parse + evaluate one formula with no dependency tracking (golden tests, formula-bar preview).
/// Evaluates at Sheet id 0, cell A1, with the current clock.
pub fn eval_standalone(src: &str, p: &dyn CellProvider, reg: &Registry) -> Value {
    eval_with(
        src,
        p,
        reg,
        &EvalEnv {
            sheet: SheetId(0),
            at: CellRef { row: 0, col: 0 },
            now: None,
            rand: None,
        },
    )
}

/// Position and environment for [`eval_with`].
#[derive(Clone, Debug)]
pub struct EvalEnv {
    /// Sheet the formula lives on.
    pub sheet: SheetId,
    /// Cell the formula lives in (ROW(), COLUMN(), implicit intersection).
    pub at: CellRef,
    /// Fixed NOW() serial; None = wall clock (UTC).
    pub now: Option<f64>,
    /// Fixed RAND() value; None = pseudo-random.
    pub rand: Option<f64>,
}

/// Parse + evaluate one formula at a given position with no dependency tracking. Parse errors
/// evaluate to `#NAME?` (Excel would refuse the entry). Legacy (non-spilling) semantics: a
/// multi-cell result is implicitly intersected with the formula's cell.
pub fn eval_with(src: &str, p: &dyn CellProvider, reg: &Registry, env: &EvalEnv) -> Value {
    eval_mode(src, p, reg, env, false)
}

/// Like [`eval_with`] with Excel 365 dynamic-array semantics: the formula is evaluated in array
/// context and a multi-cell result is returned whole as `Value::Array` (what would spill from
/// `env.at`). A 1x1 result is returned as a scalar, empty elements read as 0 and an empty
/// result is `#CALC!`. Spill blocking is the engine's business and is not checked here.
pub fn eval_dynamic(src: &str, p: &dyn CellProvider, reg: &Registry, env: &EvalEnv) -> Value {
    eval_mode(src, p, reg, env, true)
}

fn eval_mode(
    src: &str,
    p: &dyn CellProvider,
    reg: &Registry,
    env: &EvalEnv,
    dynamic: bool,
) -> Value {
    let e = match parse(
        src,
        &ParseCtx {
            sheet: env.sheet,
            sheet_names: Vec::new(),
        },
    ) {
        Ok(e) => e,
        Err(_) => return Value::Error(ErrorKind::Name),
    };
    let host = eval::ProviderHost(p);
    let rand = match env.rand {
        Some(x) => eval::Rand::Fixed(x),
        None => eval::Rand::Xor(std::cell::Cell::new(eval::seed())),
    };
    let mut ev = eval::Ev::new(
        p,
        &host,
        reg,
        env.sheet,
        env.at,
        env.now.unwrap_or_else(eval::now_serial_utc),
        rand,
    );
    ev.dynamic = dynamic;
    ev.eval_formula(&e)
}
