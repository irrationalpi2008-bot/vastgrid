//! Recalculation engine: sparse formula store, dynamic dependency graph, dirty propagation and
//! lazy evaluation with an explicit work stack (no recursion between cells).
//!
//! Evaluation strategy: a cell is evaluated; whenever it reads a formula cell that is not
//! computed yet, the evaluation is aborted, the missing cells are pushed on the work stack and
//! the cell is retried once they are done ("visiting" state). Reading a visiting cell means a
//! circular reference. Dependencies are the references actually resolved during evaluation, so
//! IF branches, OFFSET and INDIRECT are tracked exactly (dynamic dependency discovery).
use crate::eval::{now_serial_utc, seed, Ev, Host, Rand};
use crate::spill_index::SpillIndex;
use crate::{CalcOptions, Expr, ParseCtx, ParseError, RecalcStatus};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    ArrayVal, Cancel, CellProvider, CellRange, CellRef, Col, ErrorKind, Registry, Row, SheetId,
    SheetRange, Value,
};

type Key = (SheetId, CellRef);
/// What a formula reads of the tables, see `EngineImpl::table_users`.
type TableKey = (String, Option<String>);

/// Dependent node in the graph: a stored formula cell or a formula block.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum Node {
    Cell(Key),
    Block(u32),
}

struct FCell {
    expr: Arc<Expr>,
    src: Box<str>,
    value: Option<Value>,
    dirty: bool,
    volatile: bool,
    gen: u32,
    /// Same-sheet single-cell precedents whose VALUE is always read (prefetched before
    /// evaluation; references only inspected for their address are left out).
    statics: SmallVec<[CellRef; 2]>,
    /// Dynamic-array formula: evaluated in array context, a multi-cell result spills.
    dynamic: bool,
    /// Legacy (Ctrl+Shift+Enter) array formula over this fixed range (anchor = top-left):
    /// evaluated in array context, its result is fitted to the range (see [`fit_fixed`]) and
    /// shown through the same machinery as a spill.
    /// Boxed: rare, and kept out of every ordinary formula cell's footprint.
    fixed: Option<Box<CellRange>>,
    /// Active spill (range includes the anchor itself; `value` holds the top-left element).
    spill: Option<Spill>,
    /// Range a multi-cell result could not spill into (the cell shows #SPILL!).
    blocked: Option<CellRange>,
}

/// The cells a dynamic-array formula spills into.
struct Spill {
    range: CellRange,
    data: Arc<ArrayVal>,
}

struct Block {
    sheet: SheetId,
    range: CellRange,
    /// Cell the template was written for (relative references are relative to it).
    origin: CellRef,
    expr: Arc<Expr>,
    src: Box<str>,
    gen: u32,
    volatile: bool,
    /// Footprint dependencies registered (needs a provider for sheet names).
    deps_known: bool,
    /// Bounded cache of evaluated cells (cleared on invalidation).
    cache: RefCell<FxHashMap<CellRef, Value>>,
    stale: Cell<bool>,
}

/// Cap on cached values per block (keeps blocks O(1)-ish in memory). Values computed beyond the
/// cap during one `compute` live in the engine's per-compute scratch map so progress never
/// depends on the cache.
const BLOCK_CACHE_CAP: usize = 1 << 20;

/// Minimum block-region size (cells) a scan evaluates in parallel chunks.
const PAR_MIN_CELLS: u64 = 1 << 16;
/// Cells per parallel chunk buffer (bounded memory while scanning huge blocks).
const PAR_CHUNK_CELLS: u64 = 1 << 18;
/// Cells per rayon task inside a chunk.
const PAR_TASK_CELLS: u64 = 1 << 13;

/// Ranges with at least this many columns are indexed by row interval only.
const WIDE_COLS: u32 = 16;
/// Column key under which wide ranges (and whole rows) are bucketed.
const WIDE_KEY: u32 = u32::MAX;
const LEVELS: usize = 64;

/// Row-interval buckets of one column: level `l` splits rows into bands of `2^l` rows; a range
/// lives at the smallest level where it touches at most two bands (and is stored in both).
/// A point query looks up one band per non-empty level, so it touches O(levels + k) entries.
struct Levels {
    mask: u64,
    maps: Vec<BTreeMap<u64, Vec<u32>>>,
}

impl Levels {
    fn new() -> Self {
        Levels {
            mask: 0,
            maps: (0..LEVELS).map(|_| BTreeMap::new()).collect(),
        }
    }
}

fn level_of(r0: u64, r1: u64) -> usize {
    (0..LEVELS - 1)
        .find(|&l| (r1 >> l) - (r0 >> l) <= 1)
        .unwrap_or(LEVELS - 1)
}

/// Range-precedent index of one sheet: rectangles bucketed by column (narrow ranges) or in a
/// shared row-interval structure (wide ranges, whole rows), each by row band.
#[derive(Default)]
struct RangeIndex {
    /// (range, dependent, registration epoch). Entries whose epoch is no longer the node's
    /// current one are tombstones, dropped by compaction.
    items: Vec<(CellRange, Node, u64)>,
    cols: BTreeMap<u32, Levels>,
    stale: usize,
}

impl RangeIndex {
    fn insert(&mut self, r: CellRange, n: Node, epoch: u64) {
        let id = self.items.len() as u32;
        self.items.push((r, n, epoch));
        let l = level_of(r.r0, r.r1);
        let (b0, b1) = (r.r0 >> l, r.r1 >> l);
        let mut put = |key: u32| {
            let lv = self.cols.entry(key).or_insert_with(Levels::new);
            lv.mask |= 1 << l;
            lv.maps[l].entry(b0).or_default().push(id);
            if b1 != b0 {
                lv.maps[l].entry(b1).or_default().push(id);
            }
        };
        if r.c1 - r.c0 < WIDE_COLS {
            for c in r.c0..=r.c1 {
                put(c);
            }
        } else {
            put(WIDE_KEY);
        }
    }

    fn query_point(&self, at: CellRef, out: &mut Vec<(Node, u64)>) {
        for key in [at.col, WIDE_KEY] {
            let Some(lv) = self.cols.get(&key) else {
                continue;
            };
            let mut m = lv.mask;
            while m != 0 {
                let l = m.trailing_zeros() as usize;
                m &= m - 1;
                if let Some(ids) = lv.maps[l].get(&(at.row >> l)) {
                    for &id in ids {
                        let (r, n, e) = self.items[id as usize];
                        if r.contains(at) {
                            out.push((n, e));
                        }
                    }
                }
            }
        }
    }

    fn query_rect(&self, q: CellRange, out: &mut Vec<(Node, u64)>) {
        if q.r0 > q.r1 || q.c0 > q.c1 {
            return;
        }
        let mut ids: Vec<u32> = Vec::new();
        let narrow = self.cols.range(q.c0..=q.c1.min(WIDE_KEY - 1));
        for (_, lv) in narrow.chain(self.cols.get_key_value(&WIDE_KEY)) {
            let mut m = lv.mask;
            while m != 0 {
                let l = m.trailing_zeros() as usize;
                m &= m - 1;
                for (_, v) in lv.maps[l].range((q.r0 >> l)..=(q.r1 >> l)) {
                    ids.extend_from_slice(v);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let (r, n, e) = self.items[id as usize];
            if r.r0 <= q.r1 && q.r0 <= r.r1 && r.c0 <= q.c1 && q.c0 <= r.c1 {
                out.push((n, e));
            }
        }
    }
}

/// Nodes that read one cell, each with the generation it had when it registered (a node
/// whose generation moved on no longer depends on the cell). Small lists stay inline; a cell
/// many formulas read (a shared constant like `$C$1`) switches to a map, so registering and
/// re-registering a reader is O(1) rather than a scan of every other reader.
enum Dependents {
    Few(SmallVec<[(Node, u32); 2]>),
    Many(FxHashMap<Node, u32>),
}

/// Readers above this count are kept in a map.
const FEW_DEPENDENTS: usize = 16;

impl Default for Dependents {
    fn default() -> Self {
        Dependents::Few(SmallVec::new())
    }
}

impl Dependents {
    /// Records (or refreshes) `n` at generation `gen`.
    fn set(&mut self, n: Node, gen: u32) {
        match self {
            Dependents::Few(v) => {
                if let Some(e) = v.iter_mut().find(|(m, _)| *m == n) {
                    e.1 = gen;
                    return;
                }
                if v.len() < FEW_DEPENDENTS {
                    v.push((n, gen));
                    return;
                }
                let mut m: FxHashMap<Node, u32> = v.iter().copied().collect();
                m.insert(n, gen);
                *self = Dependents::Many(m);
            }
            Dependents::Many(m) => {
                m.insert(n, gen);
            }
        }
    }

    /// Appends every (node, generation) to `out`.
    fn extend_into(&self, out: &mut Vec<(Node, u32)>) {
        match self {
            Dependents::Few(v) => out.extend(v.iter().copied()),
            Dependents::Many(m) => out.extend(m.iter().map(|(n, g)| (*n, *g))),
        }
    }
}

/// Range dependencies currently registered for a node.
/// The references a node reads: every range, and among them those read through a 3D
/// reference (indexed as ranges even when single cells, see [`EngineImpl::register_deps`]).
#[derive(Default)]
struct Deps {
    list: Vec<SheetRange>,
    cube: FxHashSet<SheetRange>,
    /// Bounding ranges of what an evaluation read past `eval::MAX_DEPS` (one per sheet), always
    /// indexed as ranges. Not part of `list`: they are supersets, so they are not used to
    /// decide whether a spill covers cells the formula reads.
    coarse: Vec<SheetRange>,
}

impl Deps {
    fn iter(&self) -> std::slice::Iter<'_, SheetRange> {
        self.list.iter()
    }
}

struct NodeDeps {
    epoch: u64,
    ranges: Vec<SheetRange>,
}

/// Sparse formula store + dependency graph + incremental evaluator.
pub struct EngineImpl {
    reg: Arc<Registry>,
    opts: CalcOptions,
    cells: FxHashMap<Key, FCell>,
    /// Row-major index of stored formula cells per sheet.
    idx: FxHashMap<SheetId, BTreeSet<(Row, Col)>>,
    blocks: Vec<Option<Block>>,
    point_deps: FxHashMap<Key, Dependents>,
    range_deps: FxHashMap<SheetId, RangeIndex>,
    /// Range dependencies currently registered per node (epoch-tagged in `range_deps`).
    node_deps: FxHashMap<Node, NodeDeps>,
    epoch: u64,
    volatile: FxHashSet<Key>,
    dirty: FxHashSet<Key>,
    circular: FxHashSet<Key>,
    changed: Vec<(SheetId, CellRange)>,
    extent: FxHashMap<SheetId, CellRange>,
    pending: Vec<Key>,
    pass_active: bool,
    now: f64,
    rng: u64,
    gen: u32,
    version: u64,
    memo: RefCell<FxHashMap<String, Value>>,
    memo_version: Cell<u64>,
    /// Block cells computed during the current `compute` (guarantees progress past the block
    /// cache cap); empty outside `compute`.
    scratch: RefCell<FxHashMap<Key, Value>>,
    block_cache_cap: usize,
    /// Whether `set_formula` stores dynamic-array (spilling) formulas.
    dynamic_default: bool,
    /// Active spill ranges per sheet: (range, anchor).
    spills: FxHashMap<SheetId, SpillIndex>,
    /// Ranges blocked anchors tried to spill into (re-evaluated when a cell there changes).
    spill_blocked: FxHashMap<SheetId, SpillIndex>,
    /// Workbook defined names.
    names: crate::names::NameTable,
    /// Nodes whose formula mentions a name (recalculated when the names change). May hold
    /// nodes that no longer exist.
    name_users: FxHashSet<Node>,
    /// What each defined name amounts to (supported, volatile, references), by (sheet the
    /// definition is evaluated on, name id): computed on first use, cleared when the names
    /// change.
    name_facts: RefCell<FxHashMap<crate::names::FactsKey, Arc<crate::names::NameFacts>>>,
    /// Excel tables (structured references).
    tables: crate::tables::TableReg,
    /// Cached cells of the linked workbooks ([`Self::set_externals`]).
    externals: crate::external::ExternalReg,
    /// Nodes whose formula reads a table (a structured reference, a bare table name or a
    /// defined name whose definition does), by what they read: (upper-case table name,
    /// upper-case column name or None for the table as a whole); unqualified references
    /// (`[Col]`) under the table name "". Recalculated when that resolves differently
    /// ([`Self::set_tables`]). May hold nodes that no longer exist.
    table_users: FxHashMap<TableKey, FxHashSet<Node>>,
    /// The keys of `table_users` each node is filed under.
    table_keys: FxHashMap<Node, Vec<TableKey>>,
    /// Fixed clock / random value (tests and golden runs).
    pub(crate) fixed_now: Option<f64>,
    pub(crate) fixed_rand: Option<f64>,
}

fn grow(ext: &mut FxHashMap<SheetId, CellRange>, s: SheetId, r: CellRange) {
    ext.entry(s)
        .and_modify(|e| {
            e.r0 = e.r0.min(r.r0);
            e.c0 = e.c0.min(r.c0);
            e.r1 = e.r1.max(r.r1);
            e.c1 = e.c1.max(r.c1);
        })
        .or_insert(r);
}

fn cell_range(at: CellRef) -> CellRange {
    CellRange {
        r0: at.row,
        c0: at.col,
        r1: at.row,
        c1: at.col,
    }
}

/// The range of a legacy array formula anchored at `at` with the extent of `r` (re-anchored
/// at `at`); None when it runs off the grid.
fn fixed_range(at: CellRef, r: CellRange) -> Option<CellRange> {
    let r1 = at.row.checked_add(r.rows().checked_sub(1)?)?;
    let c1 = (at.col as u64).checked_add(r.cols() as u64 - 1)?;
    let range = CellRange {
        r0: at.row,
        c0: at.col,
        r1,
        c1: c1 as Col,
    };
    (r1 <= crate::parse::MAX_ROW && c1 <= crate::parse::MAX_COL).then_some(range)
}

fn is_multi(r: CellRange) -> bool {
    r.r1 > r.r0 || r.c1 > r.c0
}

/// Fits the result of a legacy array formula to its `rows x cols` range, as Excel fills a
/// Ctrl+Shift+Enter range: a scalar fills every cell, a single row (column) repeats down
/// (across), and cells beyond the result's extent are `#N/A`.
fn fit_fixed(v: Value, rows: u64, cols: u64) -> ArrayVal {
    let (rows, cols) = (rows.min(u32::MAX as u64), cols.min(u32::MAX as u64));
    let mut data = Vec::with_capacity((rows * cols) as usize);
    match v {
        Value::Array(a) if a.rows >= 1 && a.cols >= 1 && !a.data.is_empty() => {
            let (ar, ac) = (a.rows as u64, a.cols as u64);
            for r in 0..rows {
                for c in 0..cols {
                    let sr = if ar == 1 { 0 } else { r };
                    let sc = if ac == 1 { 0 } else { c };
                    data.push(if sr < ar && sc < ac {
                        a.data
                            .get((sr * ac + sc) as usize)
                            .cloned()
                            .unwrap_or(Value::Error(ErrorKind::NA))
                    } else {
                        Value::Error(ErrorKind::NA)
                    });
                }
            }
        }
        Value::Array(_) => data.resize((rows * cols) as usize, Value::Error(ErrorKind::Calc)),
        v => data.resize((rows * cols) as usize, v),
    }
    ArrayVal {
        rows: rows as u32,
        cols: cols as u32,
        data,
    }
}

/// The cell value and spill of an array formula registered with a known (cached) result.
/// A dynamic formula's array result spills from `at` over its own extent; a legacy array
/// formula's result is fitted to its fixed range. Anything else keeps a scalar.
fn seed_array(
    at: CellRef,
    v: Value,
    dynamic: bool,
    fixed: Option<CellRange>,
) -> (Value, Option<Spill>) {
    if let Some(range) = fixed {
        let a = fit_fixed(v, range.rows(), range.cols() as u64);
        let first = a.data.first().cloned().unwrap_or_default();
        if !is_multi(range) {
            return (first, None);
        }
        return (
            first,
            Some(Spill {
                range,
                data: Arc::new(a),
            }),
        );
    }
    let Value::Array(a) = v else { return (v, None) };
    let first = a.data.first().cloned().unwrap_or_default();
    if !dynamic || a.rows == 0 || a.cols == 0 || a.data.len() != a.rows as usize * a.cols as usize {
        return (first, None);
    }
    let r1 = at.row.checked_add(a.rows as u64 - 1);
    let c1 = (at.col as u64).checked_add(a.cols as u64 - 1);
    match (r1, c1) {
        (Some(r1), Some(c1))
            if r1 <= crate::parse::MAX_ROW
                && c1 <= crate::parse::MAX_COL
                && (a.rows > 1 || a.cols > 1) =>
        {
            let range = CellRange {
                r0: at.row,
                c0: at.col,
                r1,
                c1: c1 as Col,
            };
            (first, Some(Spill { range, data: a }))
        }
        _ => (first, None),
    }
}

/// Outcome of evaluating one node.
enum Step {
    Done(Value),
    /// Needs these nodes first.
    Missing(Vec<Key>),
    /// Read a cell that is being evaluated: circular reference via that cell.
    Cycle(Key),
}

/// Host handed to the evaluator: formula cells from the engine, the rest from the provider.
struct EHost<'e> {
    e: &'e EngineImpl,
    p: &'e dyn CellProvider,
    visiting: &'e FxHashSet<Key>,
    missing: RefCell<Vec<Key>>,
    cycle: Cell<Option<Key>>,
    depth: Cell<u32>,
}

/// A block region met by a scan; `block` is set while it may be evaluated in parallel chunks.
struct ParRegion {
    range: CellRange,
    block: Option<u32>,
}

/// Values of one parallel-evaluated chunk of a block region (row-major).
struct ParBuf {
    r0: u64,
    r1: u64,
    c0: Col,
    cols: u64,
    vals: Vec<Value>,
}

/// Element of a spill at absolute position `at` (inside its range).
fn spill_elem(sp: &Spill, at: CellRef) -> Option<Value> {
    let r = at.row.checked_sub(sp.range.r0)?;
    let c = at.col.checked_sub(sp.range.c0)? as u64;
    if r >= sp.data.rows as u64 || c >= sp.data.cols as u64 {
        return None;
    }
    sp.data
        .data
        .get((r * sp.data.cols as u64 + c) as usize)
        .cloned()
}

/// Bounding box of provider data and formula cells.
fn merged_used(
    p: &dyn CellProvider,
    extent: &FxHashMap<SheetId, CellRange>,
    s: SheetId,
) -> CellRange {
    let u = p.used_range(s);
    match extent.get(&s) {
        Some(x) => CellRange {
            r0: u.r0.min(x.r0),
            c0: u.c0.min(x.c0),
            r1: u.r1.max(x.r1),
            c1: u.c1.max(x.c1),
        },
        None => u,
    }
}

/// True when `e` is a call to SUBTOTAL or AGGREGATE at top level.
fn is_subtotal_expr(e: &Expr) -> bool {
    matches!(e, Expr::Call { name, .. } if name == "SUBTOTAL" || name == "AGGREGATE")
}

/// Thread-safe read-only host for evaluating block cells in parallel. It serves provider cells
/// and computed (clean) stored formula cells; anything else (block cells, dirty formulas,
/// scans over formula cells) aborts the whole parallel chunk so the caller falls back to the
/// sequential path, which handles dependencies and cycles.
struct ParHost<'e> {
    cells: &'e FxHashMap<Key, FCell>,
    idx: &'e FxHashMap<SheetId, BTreeSet<(Row, Col)>>,
    blocks: &'e [(SheetId, CellRange)],
    extent: &'e FxHashMap<SheetId, CellRange>,
    p: &'e dyn CellProvider,
    abort: AtomicBool,
}

impl ParHost<'_> {
    fn fail(&self, ev: &Ev<'_>) -> Value {
        ev.aborted.set(true);
        self.abort.store(true, Ordering::Relaxed);
        Value::Error(vg_core::ErrorKind::Calc)
    }
}

impl Host for ParHost<'_> {
    fn formula_text(&self, ev: &Ev<'_>, s: SheetId, at: CellRef) -> Option<String> {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return Some(crate::print_display(&fc.expr));
        }
        if self.blocks.iter().any(|(bs, r)| *bs == s && r.contains(at)) {
            // Block text needs the sequential engine: abort so it retries there.
            self.fail(ev);
        }
        None
    }

    fn cell(&self, ev: &Ev<'_>, s: SheetId, at: CellRef) -> Value {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return match (&fc.value, fc.dirty) {
                (Some(v), false) => v.clone(),
                _ => self.fail(ev),
            };
        }
        if self.blocks.iter().any(|(bs, r)| *bs == s && r.contains(at)) {
            return self.fail(ev);
        }
        self.p.value(s, at)
    }

    fn scan(&self, ev: &Ev<'_>, sr: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let r = sr.range;
        let stored = self.idx.get(&sr.sheet).is_some_and(|set| {
            set.range((r.r0, r.c0)..=(r.r1, r.c1))
                .any(|(_, c)| *c >= r.c0 && *c <= r.c1)
        });
        let blocks = self
            .blocks
            .iter()
            .any(|(bs, br)| *bs == sr.sheet && crate::util_intersect(*br, r).is_some());
        if stored || blocks {
            self.fail(ev);
            return;
        }
        let cancel = ev.cancel.cloned().unwrap_or_default();
        let _ = self.p.scan(sr.sheet, r, &cancel, f);
    }

    fn used_range(&self, s: SheetId) -> CellRange {
        merged_used(self.p, self.extent, s)
    }
}

impl EHost<'_> {
    fn block_at(&self, s: SheetId, at: CellRef) -> Option<(u32, &Block)> {
        self.e.block_at(s, at)
    }

    /// True when the stored formula at the cell (a block template included) is a call to
    /// SUBTOTAL or AGGREGATE at top level (those functions skip such cells in their ranges).
    pub(crate) fn is_subtotal_cell_impl(&self, sheet: SheetId, row: Row, col: Col) -> bool {
        self.e.is_subtotal_at(sheet, CellRef { row, col })
    }

    fn miss(&self, ev: &Ev<'_>, k: Key) -> Value {
        ev.aborted.set(true);
        if self.visiting.contains(&k) {
            if self.cycle.get().is_none() {
                self.cycle.set(Some(k));
            }
        } else {
            let mut m = self.missing.borrow_mut();
            if m.len() < 1_000_000 {
                m.push(k);
            }
        }
        Value::Error(vg_core::ErrorKind::Calc)
    }

    /// Evaluates a block cell inline (one level deep).
    fn inline_block(&self, ev: &Ev<'_>, b: &Block, at: CellRef) -> Value {
        let k = (b.sheet, at);
        if self.visiting.contains(&k) || self.depth.get() > 0 {
            return self.miss(ev, k);
        }
        self.depth.set(self.depth.get() + 1);
        let sub = self.e.make_ev(self.p, self, b.sheet, at);
        let sub = Ev {
            shift: (
                at.row as i64 - b.origin.row as i64,
                at.col as i64 - b.origin.col as i64,
            ),
            ..sub
        };
        let v = sub.eval_formula(&b.expr);
        self.depth.set(self.depth.get() - 1);
        if sub.aborted.get() {
            // Our own missing list already holds what the block cell needs.
            ev.aborted.set(true);
            return Value::Error(vg_core::ErrorKind::Calc);
        }
        let mut c = b.cache.borrow_mut();
        if c.len() < self.e.block_cache_cap {
            c.insert(at, v.clone());
        }
        b.stale.set(false);
        v
    }

    /// Whether a scan may evaluate block `b` in parallel chunks: not volatile, and its template
    /// reads no block cells (neither its own, as a running total does, nor another block's).
    fn par_eligible(&self, b: &Block) -> bool {
        if b.volatile || rayon::current_num_threads() < 2 {
            return false;
        }
        let foot = self.e.block_footprint(self.p, b);
        !foot.iter().any(|f| {
            self.e
                .blocks
                .iter()
                .flatten()
                .any(|o| o.sheet == f.sheet && crate::util_intersect(o.range, f.range).is_some())
        })
    }

    /// Evaluates the cells of `chunk` (inside block `b`) in parallel, row-major. None when a
    /// cell needs something only the sequential path can provide.
    fn par_eval(&self, ev: &Ev<'_>, b: &Block, chunk: CellRange) -> Option<Vec<Value>> {
        // Block cells and spilled cells need the sequential path.
        let mut ranges: Vec<(SheetId, CellRange)> = self
            .e
            .blocks
            .iter()
            .flatten()
            .map(|o| (o.sheet, o.range))
            .collect();
        for (sheet, v) in &self.e.spills {
            ranges.extend(v.ranges().map(|r| (*sheet, r)));
        }
        let host = ParHost {
            cells: &self.e.cells,
            idx: &self.e.idx,
            blocks: &ranges,
            extent: &self.e.extent,
            p: self.p,
            abort: AtomicBool::new(false),
        };
        let cols = chunk.cols() as u64;
        let task_rows = (PAR_TASK_CELLS / cols).max(1);
        let mut tasks = Vec::new();
        let mut r = chunk.r0;
        loop {
            let z = r.saturating_add(task_rows - 1).min(chunk.r1);
            tasks.push((r, z));
            if z >= chunk.r1 {
                break;
            }
            r = z + 1;
        }
        let reg: &Registry = &self.e.reg;
        let names = &self.e.names;
        let tables = &self.e.tables;
        let externals = &self.e.externals;
        let now = self.e.now;
        let expr: &Expr = &b.expr;
        let (sheet, origin) = (b.sheet, b.origin);
        let cancel = ev.cancel;
        let host = &host;
        let parts: Vec<Option<Vec<Value>>> = tasks
            .par_iter()
            .map(|&(a, z)| {
                let mut out = Vec::with_capacity(((z - a + 1) * cols) as usize);
                for row in a..=z {
                    if host.abort.load(Ordering::Relaxed) {
                        return None;
                    }
                    for col in chunk.c0..=chunk.c1 {
                        let at = CellRef { row, col };
                        let mut sub = Ev::new(host.p, host, reg, sheet, at, now, Rand::Fixed(0.0));
                        sub.names = Some(names);
                        sub.tables = Some(tables);
                        sub.externals = Some(externals);
                        sub.shift = (
                            row as i64 - origin.row as i64,
                            col as i64 - origin.col as i64,
                        );
                        sub.cancel = cancel;
                        let v = sub.eval_formula(expr);
                        if sub.aborted.get() {
                            host.abort.store(true, Ordering::Relaxed);
                            return None;
                        }
                        out.push(v);
                    }
                }
                Some(out)
            })
            .collect();
        if host.abort.load(Ordering::Relaxed) {
            return None;
        }
        let mut vals = Vec::with_capacity((chunk.rows() * cols) as usize);
        for p in parts {
            vals.extend(p?);
        }
        Some(vals)
    }

    /// Value of a block cell from (or into) the parallel chunk buffer of a scan.
    fn par_value(
        &self,
        ev: &Ev<'_>,
        pos: CellRef,
        regions: &RefCell<Vec<ParRegion>>,
        buf: &RefCell<Option<ParBuf>>,
    ) -> Option<Value> {
        let lookup = |pb: &ParBuf| -> Option<Value> {
            if pos.row < pb.r0 || pos.row > pb.r1 || pos.col < pb.c0 {
                return None;
            }
            let dc = (pos.col - pb.c0) as u64;
            if dc >= pb.cols {
                return None;
            }
            pb.vals
                .get(((pos.row - pb.r0) * pb.cols + dc) as usize)
                .cloned()
        };
        if let Some(v) = buf.borrow().as_ref().and_then(lookup) {
            return Some(v);
        }
        let mut regs = regions.borrow_mut();
        let reg = regs.iter_mut().find(|r| r.range.contains(pos))?;
        let b = self.e.blocks.get(reg.block? as usize)?.as_ref()?;
        let cols = reg.range.cols() as u64;
        let rows = (PAR_CHUNK_CELLS / cols).max(1);
        let chunk = CellRange {
            r0: pos.row,
            c0: reg.range.c0,
            r1: pos.row.saturating_add(rows - 1).min(reg.range.r1),
            c1: reg.range.c1,
        };
        match self.par_eval(ev, b, chunk) {
            Some(vals) => {
                // Values were handed out: the next invalidation must propagate again.
                b.stale.set(false);
                let pb = ParBuf {
                    r0: chunk.r0,
                    r1: chunk.r1,
                    c0: chunk.c0,
                    cols,
                    vals,
                };
                let v = lookup(&pb);
                *buf.borrow_mut() = Some(pb);
                v
            }
            None => {
                reg.block = None;
                None
            }
        }
    }
}

impl Host for EHost<'_> {
    fn formula_text(&self, _ev: &Ev<'_>, s: SheetId, at: CellRef) -> Option<String> {
        self.e.formula_display(s, at)
    }

    fn is_subtotal_cell(&self, s: SheetId, at: CellRef) -> bool {
        self.is_subtotal_cell_impl(s, at.row, at.col)
    }

    fn cell(&self, ev: &Ev<'_>, s: SheetId, at: CellRef) -> Value {
        let k = (s, at);
        if let Some(fc) = self.e.cells.get(&k) {
            if self.visiting.contains(&k) {
                return self.miss(ev, k);
            }
            return match (&fc.value, fc.dirty) {
                (Some(v), false) => v.clone(),
                _ => self.miss(ev, k),
            };
        }
        if let Some((_, b)) = self.block_at(s, at) {
            if let Some(v) = self.e.scratch.borrow().get(&k) {
                return v.clone();
            }
            if let Some(v) = b.cache.borrow().get(&at) {
                return v.clone();
            }
            return self.inline_block(ev, b, at);
        }
        if let Some(a) = self.e.spill_at(s, at) {
            let ak = (s, a);
            if let Some(fc) = self.e.cells.get(&ak) {
                if self.visiting.contains(&ak) || fc.dirty || fc.value.is_none() {
                    return self.miss(ev, ak);
                }
                if let Some(v) = fc.spill.as_ref().and_then(|sp| spill_elem(sp, at)) {
                    return v;
                }
            }
        }
        self.p.value(s, at)
    }

    fn spill_range(&self, ev: &Ev<'_>, s: SheetId, at: CellRef) -> Option<CellRange> {
        let k = (s, at);
        let fc = self.e.cells.get(&k)?;
        if self.visiting.contains(&k) || fc.dirty || fc.value.is_none() {
            self.miss(ev, k);
            return None;
        }
        fc.spill.as_ref().map(|sp| sp.range)
    }

    fn scan(&self, ev: &Ev<'_>, sr: &SheetRange, f: &mut dyn FnMut(CellRef, &Value) -> bool) {
        let r = sr.range;
        let stored: Vec<CellRef> = match self.e.idx.get(&sr.sheet) {
            Some(set) => set
                .range((r.r0, r.c0)..=(r.r1, r.c1))
                .filter(|(_, c)| *c >= r.c0 && *c <= r.c1)
                .map(|&(row, col)| CellRef { row, col })
                .collect(),
            None => Vec::new(),
        };
        let mut regions: Vec<ParRegion> = Vec::new();
        for (i, b) in self.e.blocks.iter().enumerate() {
            let Some(b) = b else { continue };
            if b.sheet != sr.sheet {
                continue;
            }
            let Some(x) = crate::util_intersect(b.range, r) else {
                continue;
            };
            let big = x.rows().saturating_mul(x.cols() as u64) >= PAR_MIN_CELLS;
            let block = (big && self.par_eligible(b)).then_some(i as u32);
            regions.push(ParRegion { range: x, block });
        }
        let mut blocks: Vec<CellRange> = regions.iter().map(|x| x.range).collect();
        // Spilled cells are formula output too: enumerate them like block cells.
        if let Some(v) = self.e.spills.get(&sr.sheet) {
            v.for_each_intersecting(r, &mut |sp, _| {
                if let Some(x) = crate::util_intersect(sp, r) {
                    blocks.push(x);
                }
            });
        }
        let regions = RefCell::new(regions);
        let buf: RefCell<Option<ParBuf>> = RefCell::new(None);
        let cancel = ev.cancel.cloned().unwrap_or_default();
        if stored.is_empty() && blocks.is_empty() {
            let _ = self.p.scan(sr.sheet, r, &cancel, f);
            return;
        }
        let value_at = |pos: CellRef| -> Value {
            if !self.e.cells.contains_key(&(sr.sheet, pos)) {
                if let Some(v) = self.par_value(ev, pos, &regions, &buf) {
                    return v;
                }
            }
            self.cell(ev, sr.sheet, pos)
        };
        // Merge provider cells with formula positions in row-major order.
        let mut cursor: Option<CellRef> = None;
        let mut si = 0usize;
        let next_formula = |cursor: Option<CellRef>, si: &mut usize| -> Option<CellRef> {
            while *si < stored.len() && cursor.is_some_and(|c| stored[*si] <= c) {
                *si += 1;
            }
            let mut best = stored.get(*si).copied();
            for b in &blocks {
                let cand = match cursor {
                    None => Some(CellRef {
                        row: b.r0,
                        col: b.c0,
                    }),
                    Some(c) => {
                        if c.row < b.r0 {
                            Some(CellRef {
                                row: b.r0,
                                col: b.c0,
                            })
                        } else if c.row <= b.r1 && c.col < b.c1 {
                            Some(CellRef {
                                row: c.row,
                                col: (c.col + 1).max(b.c0),
                            })
                        } else if c.row < b.r1 {
                            Some(CellRef {
                                row: c.row + 1,
                                col: b.c0,
                            })
                        } else {
                            None
                        }
                    }
                };
                if let Some(cand) = cand {
                    if best.is_none_or(|x| cand < x) {
                        best = Some(cand);
                    }
                }
            }
            best
        };
        let mut stop = false;
        let emit_until = |limit: Option<CellRef>,
                          cursor: &mut Option<CellRef>,
                          si: &mut usize,
                          f: &mut dyn FnMut(CellRef, &Value) -> bool|
         -> (bool, bool) {
            // Returns (stopped, limit_is_formula).
            loop {
                let Some(pos) = next_formula(*cursor, si) else {
                    return (false, false);
                };
                if limit.is_some_and(|l| pos > l) {
                    return (false, false);
                }
                let v = value_at(pos);
                *cursor = Some(pos);
                let hit = limit == Some(pos);
                if !matches!(v, Value::Empty) && !f(pos, &v) {
                    return (true, hit);
                }
                if hit {
                    return (false, true);
                }
            }
        };
        let _ = self.p.scan(sr.sheet, r, &cancel, &mut |at, v| {
            let (stopped, was_formula) = emit_until(Some(at), &mut cursor, &mut si, f);
            if stopped {
                stop = true;
                return false;
            }
            if was_formula {
                return true;
            }
            if !f(at, v) {
                stop = true;
                return false;
            }
            true
        });
        if !stop {
            emit_until(None, &mut cursor, &mut si, f);
        }
    }

    fn used_range(&self, s: SheetId) -> CellRange {
        merged_used(self.p, &self.e.extent, s)
    }

    fn memo_get(&self, key: &str) -> Option<Value> {
        if self.e.memo_version.get() != self.e.version {
            return None;
        }
        self.e.memo.borrow().get(key).cloned()
    }

    fn memo_put(&self, key: String, v: Value) {
        if self.e.memo_version.get() != self.e.version {
            self.e.memo.borrow_mut().clear();
            self.e.memo_version.set(self.e.version);
        }
        let mut m = self.e.memo.borrow_mut();
        if m.len() < 100_000 {
            m.insert(key, v);
        }
    }
}

/// The ranges a reference of a formula on sheet `s` covers, one per sheet (several for a 3D
/// reference `sheet:sheet_end!...`; whole columns/rows extend over the whole grid); empty when
/// a named sheet does not exist.
fn ref_ranges(
    p: &dyn CellProvider,
    s: SheetId,
    sheet: &Option<String>,
    sheet_end: &Option<String>,
    kind: &crate::RefKind,
) -> Vec<SheetRange> {
    let Some((lo, hi)) = crate::sheet_span_of(p, s, sheet, sheet_end) else {
        return Vec::new();
    };
    let Some(first) = ref_range(p, lo, &None, kind) else {
        return Vec::new();
    };
    if lo == hi {
        return vec![first];
    }
    p.sheets_between(lo, hi)
        .into_iter()
        .map(|sheet| SheetRange {
            sheet,
            range: first.range,
        })
        .collect()
}

/// The range an ordinary (one-sheet) reference of a formula on sheet `s` covers (whole
/// columns/rows extend over the whole grid); None when its sheet does not exist.
fn ref_range(
    p: &dyn CellProvider,
    s: SheetId,
    sheet: &Option<String>,
    kind: &crate::RefKind,
) -> Option<SheetRange> {
    let mr = crate::parse::MAX_ROW;
    let mc = crate::parse::MAX_COL as Col;
    let sheet = match sheet {
        None => s,
        Some(n) => p.sheet_id(n)?,
    };
    let range = match *kind {
        crate::RefKind::Cell { row, col } => cell_range(CellRef {
            row: row.idx,
            col: col.idx as Col,
        }),
        crate::RefKind::Range { r0, c0, r1, c1 } => CellRange::new(
            CellRef {
                row: r0.idx,
                col: c0.idx as Col,
            },
            CellRef {
                row: r1.idx,
                col: c1.idx as Col,
            },
        ),
        crate::RefKind::Cols { c0, c1 } => CellRange {
            r0: 0,
            c0: c0.idx.min(c1.idx) as Col,
            r1: mr,
            c1: c0.idx.max(c1.idx) as Col,
        },
        crate::RefKind::Rows { r0, r1 } => CellRange {
            r0: r0.idx.min(r1.idx),
            c0: 0,
            r1: r0.idx.max(r1.idx),
            c1: mc,
        },
    };
    Some(SheetRange { sheet, range })
}

fn parse_at(src: &str, s: SheetId) -> Result<Expr, ParseError> {
    crate::parse::parse(
        src,
        &ParseCtx {
            sheet: s,
            sheet_names: Vec::new(),
        },
    )
}

/// Single-cell, same-sheet references whose VALUE every evaluation reads: the lazy arguments
/// of special forms are skipped, and so are references only inspected for their address
/// (ROW, COLUMN, ROWS, COLUMNS, ISREF, AREAS, CELL, FORMULATEXT, ISFORMULA, the OFFSET base).
/// Prefetching is purely an optimisation: it never decides a circular reference.
fn static_cells(e: &Expr) -> SmallVec<[CellRef; 2]> {
    let mut out = SmallVec::new();
    let mut eager = Vec::new();
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Ref(r) => eager.push(r.clone()),
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(op, a, b) => {
                // Range/intersection/union operands are addresses, not values.
                if !matches!(
                    op,
                    crate::BinOp::Range | crate::BinOp::Intersect | crate::BinOp::Union
                ) {
                    st.push(a);
                    st.push(b);
                }
            }
            Expr::Call { name, args } => match name.as_str() {
                "IF" | "IFS" | "CHOOSE" | "SWITCH" | "IFERROR" | "IFNA" => {
                    st.extend(args.first());
                }
                "ROW" | "COLUMN" | "ROWS" | "COLUMNS" | "ISREF" | "AREAS" | "CELL"
                | "FORMULATEXT" | "ISFORMULA" => {}
                "OFFSET" => st.extend(args.iter().skip(1)),
                _ => st.extend(args.iter()),
            },
            _ => {}
        }
    }
    for r in eager {
        if r.sheet.is_none() {
            if let crate::RefKind::Cell { row, col } = r.kind {
                out.push(CellRef {
                    row: row.idx,
                    col: col.idx as u32,
                });
            }
        }
    }
    out
}

impl EngineImpl {
    pub(crate) fn new(reg: Arc<Registry>, opts: CalcOptions) -> Self {
        EngineImpl {
            reg,
            opts,
            cells: FxHashMap::default(),
            idx: FxHashMap::default(),
            blocks: Vec::new(),
            point_deps: FxHashMap::default(),
            range_deps: FxHashMap::default(),
            node_deps: FxHashMap::default(),
            epoch: 0,
            volatile: FxHashSet::default(),
            dirty: FxHashSet::default(),
            circular: FxHashSet::default(),
            changed: Vec::new(),
            extent: FxHashMap::default(),
            pending: Vec::new(),
            pass_active: false,
            now: now_serial_utc(),
            rng: seed(),
            gen: 0,
            version: 1,
            memo: RefCell::new(FxHashMap::default()),
            memo_version: Cell::new(0),
            scratch: RefCell::new(FxHashMap::default()),
            block_cache_cap: BLOCK_CACHE_CAP,
            dynamic_default: false,
            spills: FxHashMap::default(),
            spill_blocked: FxHashMap::default(),
            names: crate::names::NameTable::default(),
            name_users: FxHashSet::default(),
            name_facts: RefCell::new(FxHashMap::default()),
            tables: crate::tables::TableReg::default(),
            externals: crate::external::ExternalReg::default(),
            table_users: FxHashMap::default(),
            table_keys: FxHashMap::default(),
            fixed_now: None,
            fixed_rand: None,
        }
    }

    fn next_gen(&mut self) -> u32 {
        self.gen = self.gen.wrapping_add(1);
        self.gen
    }

    fn block_at(&self, s: SheetId, at: CellRef) -> Option<(u32, &Block)> {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.as_ref().map(|b| (i as u32, b)))
            .find(|(_, b)| b.sheet == s && b.range.contains(at))
    }

    fn make_ev<'a>(
        &'a self,
        p: &'a dyn CellProvider,
        host: &'a dyn Host,
        s: SheetId,
        at: CellRef,
    ) -> Ev<'a> {
        let rand = match self.fixed_rand {
            Some(x) => Rand::Fixed(x),
            None => {
                let mix = self.rng
                    ^ (at.row.wrapping_mul(0x9E37_79B9_7F4A_7C15))
                    ^ ((at.col as u64) << 40)
                    ^ (s.0 as u64) << 56
                    ^ self.version.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                Rand::Xor(Cell::new(mix | 1))
            }
        };
        let mut ev = Ev::new(p, host, &self.reg, s, at, self.now, rand);
        ev.names = Some(&self.names);
        ev.tables = Some(&self.tables);
        ev.externals = Some(&self.externals);
        // Cell formulas are stored with their implicit intersection explicit (legacy ones
        // through `define_expr`) and formula blocks are typed with dynamic-array semantics:
        // either way arguments are lifted in array context.
        ev.array_args = true;
        ev
    }

    pub(crate) fn set_dynamic_arrays(&mut self, on: bool) {
        self.dynamic_default = on;
    }

    pub(crate) fn set_formula(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
    ) -> Result<(), ParseError> {
        self.set_formula_mode(s, at, src, self.dynamic_default)
    }

    pub(crate) fn set_formula_mode(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        dynamic: bool,
    ) -> Result<(), ParseError> {
        let mode = if dynamic {
            crate::ArrayMode::Dynamic
        } else {
            crate::ArrayMode::Scalar
        };
        self.define(s, at, src, mode, None)
    }

    pub(crate) fn set_formula_array(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: crate::ArrayMode,
    ) -> Result<(), ParseError> {
        self.define(s, at, src, mode, None)
    }

    pub(crate) fn set_formula_cached(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: crate::ArrayMode,
        cached: Value,
    ) -> Result<(), ParseError> {
        self.define(s, at, src, mode, Some((p, cached)))
    }

    /// Stores a formula. Without `cached` the cell is dirty (evaluated by the next recalc or
    /// pull). With `cached` nothing is evaluated: the cell is clean with that result (an array
    /// result seeds the spill of an array formula) and its precedents are registered
    /// statically from the formula text, so a later change to any of them dirties it.
    fn define(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: crate::ArrayMode,
        cached: Option<(&dyn CellProvider, Value)>,
    ) -> Result<(), ParseError> {
        let expr = parse_at(src, s)?;
        self.define_expr(s, at, src, expr, mode, cached);
        Ok(())
    }

    /// A formula stored in a file: registered like [`Self::set_formula_cached`] (with its
    /// cached result) or dirty (`cached` None), unless the engine cannot calculate it
    /// ([`Self::unsupported`]); then nothing is stored and the reason is returned.
    pub(crate) fn set_formula_stored(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: crate::ArrayMode,
        cached: Option<Value>,
    ) -> Result<(), crate::Unsupported> {
        let expr = parse_at(src, s).map_err(|_| crate::Unsupported::Syntax)?;
        if let Some(u) = self.unsupported_expr(p, s, &expr) {
            return Err(u);
        }
        // An unqualified `[Col]` outside every table, or a column the table does not have
        // (and did not have before an edit renamed or deleted it), is not something Excel
        // would have saved: keep the cached value.
        let stray = crate::tables::table_refs(&expr)
            .iter()
            .any(|t| self.tables.unknown(t, s, Some(at)));
        if stray {
            return Err(crate::Unsupported::Table);
        }
        self.define_expr(s, at, src, expr, mode, cached.map(|v| (p, v)));
        Ok(())
    }

    /// [`Self::define`] of a parsed formula.
    fn define_expr(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        expr: Expr,
        mode: crate::ArrayMode,
        cached: Option<(&dyn CellProvider, Value)>,
    ) {
        self.version += 1;
        let gen = self.next_gen();
        // A legacy formula: its implicit intersection made explicit (`SUM(@A1:A3*2)`), so
        // every operation inside it intersects as in pre-dynamic-array Excel.
        // Names count as ranges here (`@` of a single value is that value): the formula
        // need not be redone when the names change.
        let mut expr = expr;
        if mode == crate::ArrayMode::Scalar {
            crate::array_eval::implicit_intersection_mut(&mut expr, &|_| true);
        }
        let statics = static_cells(&expr);
        let k = (s, at);
        let (dynamic, fixed) = match mode {
            crate::ArrayMode::Scalar => (false, None),
            crate::ArrayMode::Dynamic => (true, None),
            crate::ArrayMode::Fixed(r) => (false, fixed_range(at, r)),
        };
        let clean = cached.is_some();
        let volatile = clean && self.is_volatile(s, &expr);
        if self.mentions_names(&expr) {
            self.name_users.insert(Node::Cell(k));
        } else {
            self.name_users.remove(&Node::Cell(k));
        }
        let keys = self.table_keys_of(s, &expr);
        self.file_table_user(Node::Cell(k), keys);
        let mut deps = Deps::default();
        let (value, spill) = match cached {
            Some((p, v)) => {
                deps = self.static_deps(p, s, at, &expr);
                let (v, sp) = seed_array(at, v, dynamic, fixed);
                (Some(v), sp)
            }
            None => (None, None),
        };
        let spill_range = spill.as_ref().map(|sp| sp.range);
        let old = self.cells.insert(
            k,
            FCell {
                expr: Arc::new(expr),
                src: src.into(),
                value,
                dirty: !clean,
                volatile,
                gen,
                statics,
                dynamic,
                fixed: fixed.map(Box::new),
                spill,
                blocked: None,
            },
        );
        let replaced = old.is_some();
        if let Some(old) = old {
            self.forget_deps(Node::Cell(k));
            self.release_spill(k, old.spill.map(|sp| sp.range), old.blocked);
        }
        self.circular.remove(&k);
        self.idx.entry(s).or_default().insert((at.row, at.col));
        grow(&mut self.extent, s, cell_range(at));
        if clean {
            if volatile {
                self.volatile.insert(k);
            } else {
                self.volatile.remove(&k);
            }
            self.dirty.remove(&k);
            if let Some(r) = spill_range {
                self.spills.entry(s).or_default().insert(r, at);
                grow(&mut self.extent, s, r);
            }
            self.register_deps(Node::Cell(k), &deps);
            // The result is what the cell already showed; only a replaced formula's readers
            // must look again.
            if replaced {
                self.changed.push((s, cell_range(at)));
                self.propagate_except(s, spill_range.unwrap_or(cell_range(at)), k);
            }
            return;
        }
        // A formula entered inside another formula's spill range blocks it.
        self.wake_spills(s, cell_range(at), Some(at));
        self.volatile.remove(&k);
        self.dirty.insert(k);
        self.changed.push((s, cell_range(at)));
        self.propagate(s, cell_range(at));
    }

    /// The first construct of the formula `src` on sheet `s` the evaluator cannot calculate
    /// (None: it can).
    pub(crate) fn unsupported_on(
        &self,
        p: &dyn CellProvider,
        s: SheetId,
        src: &str,
    ) -> Option<crate::Unsupported> {
        let Ok(expr) = parse_at(src, s) else {
            return Some(crate::Unsupported::Syntax);
        };
        self.unsupported_expr(p, s, &expr)
    }

    /// [`Self::unsupported_on`] of a parsed formula evaluated on sheet `s`.
    fn unsupported_expr(
        &self,
        p: &dyn CellProvider,
        s: SheetId,
        expr: &Expr,
    ) -> Option<crate::Unsupported> {
        let defined = |n: &str| {
            let Some(f) = self.name_facts_of(s, n) else {
                // A bare table name is a reference to its data body.
                return self.tables.lookup(n).map(|_| Ok(()));
            };
            Some(f.ok.and_then(|()| {
                let missing = f.refs.iter().any(|r| {
                    crate::sheet_span_of(p, r.sheet, &r.sheet_name, &r.sheet_end).is_none()
                }) || f.books.iter().any(|&b| !self.externals.has_book(b));
                if missing {
                    Err(crate::Unsupported::Reference)
                } else {
                    Ok(())
                }
            }))
        };
        if let Some(u) = crate::lambda::unsupported_in(expr, &self.reg, &defined) {
            return Some(u);
        }
        let unknown_table = crate::tables::table_refs(expr)
            .iter()
            .any(|t| t.table.is_some() && self.tables.unknown(t, s, None));
        if unknown_table {
            return Some(crate::Unsupported::Table);
        }
        let bad_link = crate::external::external_refs(expr)
            .iter()
            .any(|x| match &x.book {
                crate::ExtBook::Index(n) => !self.externals.has_book(*n),
                crate::ExtBook::File { .. } => true,
            });
        if bad_link {
            return Some(crate::Unsupported::Reference);
        }
        let missing_sheet = crate::shift::precedents(expr)
            .iter()
            .any(|r| crate::sheet_span(p, s, r).is_none());
        missing_sheet.then_some(crate::Unsupported::Reference)
    }

    /// The facts of the defined name `name` used from sheet `s` (None: no such name),
    /// memoised per name table.
    fn name_facts_of(&self, s: SheetId, name: &str) -> Option<Arc<crate::names::NameFacts>> {
        let id = self.names.lookup(s, name)?;
        let key = (self.names.eval_sheet(id, s), id);
        if let Some(f) = self.name_facts.borrow().get(&key) {
            return Some(f.clone());
        }
        let mut memo = self.name_facts.borrow_mut();
        Some(crate::names::name_facts(
            &self.names,
            &self.reg,
            &self.tables,
            &mut memo,
            key,
        ))
    }

    /// The facts of the defined names `expr` (on sheet `s`) mentions directly; each covers
    /// the names its definition uses, so this is all `expr` reaches through names.
    fn used_facts(&self, s: SheetId, expr: &Expr) -> Vec<Arc<crate::names::NameFacts>> {
        if self.names.is_empty() {
            return Vec::new();
        }
        let mut found = Vec::new();
        crate::lambda::names_in(expr, &self.reg, &mut found);
        found.sort_unstable();
        found.dedup();
        found
            .into_iter()
            .filter_map(|n| self.name_facts_of(s, n))
            .collect()
    }

    /// Whether `expr` mentions a name that may be a defined name.
    fn mentions_names(&self, expr: &Expr) -> bool {
        let mut st = vec![expr];
        while let Some(e) = st.pop() {
            match e {
                Expr::Name(_) => return true,
                Expr::Call { name, args } => {
                    if !crate::lambda::is_function_name(name, &self.reg) {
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
                Expr::Invoke(..) => return true,
                _ => {}
            }
        }
        false
    }

    /// What the result of `expr` on sheet `s` reads of the tables (the keys of
    /// `table_users`): its structured references, bare table names, and those of the
    /// definitions of the defined names it uses. Empty when it reads no table.
    fn table_keys_of(&self, s: SheetId, expr: &Expr) -> Vec<TableKey> {
        let mut out = Vec::new();
        let mut add = |t: &crate::TableRef| {
            let table = t
                .table
                .as_deref()
                .map(crate::names::name_key)
                .unwrap_or_default();
            match &t.cols {
                None => out.push((table, None)),
                Some((a, b)) => {
                    out.push((table.clone(), Some(crate::names::name_key(a))));
                    out.push((table, Some(crate::names::name_key(b))));
                }
            }
        };
        for t in crate::tables::table_refs(expr) {
            add(t);
        }
        let mut found = Vec::new();
        crate::lambda::names_in(expr, &self.reg, &mut found);
        for n in found {
            match self.name_facts_of(s, n) {
                Some(f) => f.tables.iter().for_each(&mut add),
                None if self.tables.lookup(n).is_some() => add(&crate::TableRef::bare(n)),
                None => {}
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Files node `n` under `keys` in `table_users` (and nowhere else).
    fn file_table_user(&mut self, n: Node, keys: Vec<TableKey>) {
        if let Some(old) = self.table_keys.remove(&n) {
            for k in old {
                if let Some(set) = self.table_users.get_mut(&k) {
                    set.remove(&n);
                    if set.is_empty() {
                        self.table_users.remove(&k);
                    }
                }
            }
        }
        if keys.is_empty() {
            return;
        }
        for k in &keys {
            self.table_users.entry(k.clone()).or_default().insert(n);
        }
        self.table_keys.insert(n, keys);
    }

    /// The table keys of the formula of node `n` (None: the node is gone).
    fn node_table_keys(&self, n: Node) -> Option<Vec<TableKey>> {
        match n {
            Node::Cell(k) => {
                let fc = self.cells.get(&k)?;
                Some(self.table_keys_of(k.0, &fc.expr))
            }
            Node::Block(i) => {
                let b = self.blocks.get(i as usize)?.as_ref()?;
                Some(self.table_keys_of(b.sheet, &b.expr))
            }
        }
    }

    /// True when `expr` on sheet `s` calls a volatile function, itself or through the
    /// definitions of the names it uses.
    fn is_volatile(&self, s: SheetId, expr: &Expr) -> bool {
        crate::shift::is_volatile(expr, &self.reg)
            || self.used_facts(s, expr).iter().any(|f| f.volatile)
    }

    /// Replaces the defined names; formulas mentioning a name are recalculated.
    pub(crate) fn set_names(&mut self, names: &[vg_core::DefinedName]) {
        if self.names.same_source(names) {
            return;
        }
        self.names = crate::names::NameTable::new(names, &self.reg);
        self.name_facts.borrow_mut().clear();
        self.version += 1;
        let users: Vec<Node> = self.name_users.iter().copied().collect();
        for n in users {
            match n {
                Node::Cell(k) => {
                    let Some(fc) = self.cells.get(&k) else {
                        self.name_users.remove(&n);
                        continue;
                    };
                    let volatile = self.is_volatile(k.0, &fc.expr);
                    let keys = self.table_keys_of(k.0, &fc.expr);
                    self.file_table_user(n, keys);
                    if let Some(fc) = self.cells.get_mut(&k) {
                        fc.volatile = volatile;
                    }
                    if volatile {
                        self.volatile.insert(k);
                    }
                    self.dirty_cell(k);
                }
                Node::Block(i) => {
                    let Some(Some(b)) = self.blocks.get(i as usize) else {
                        self.name_users.remove(&n);
                        continue;
                    };
                    let volatile = self.is_volatile(b.sheet, &b.expr);
                    let keys = self.table_keys_of(b.sheet, &b.expr);
                    self.file_table_user(n, keys);
                    let Some(Some(b)) = self.blocks.get_mut(i as usize) else {
                        continue;
                    };
                    b.volatile = volatile;
                    b.deps_known = false;
                    b.stale.set(true);
                    b.cache.borrow_mut().clear();
                    let (sheet, range) = (b.sheet, b.range);
                    self.changed.push((sheet, range));
                    self.propagate(sheet, range);
                }
            }
        }
    }

    /// See [`crate::Engine::sheets_changed`].
    pub(crate) fn sheets_changed(&mut self, names: &[String]) {
        self.version += 1;
        self.recalc_users(|e| {
            crate::shift::precedents(e).iter().any(|r| {
                r.is_3d()
                    || r.sheet
                        .as_ref()
                        .is_some_and(|s| names.iter().any(|n| n.eq_ignore_ascii_case(s)))
            })
        });
    }

    /// Replaces the cached cells of the linked workbooks external references read; formulas
    /// with an external reference are recalculated.
    pub(crate) fn set_externals(&mut self, books: &[vg_core::ExternalBook]) {
        self.externals = crate::external::ExternalReg::new(books);
        self.version += 1;
        self.recalc_users(|e| !crate::external::external_refs(e).is_empty());
    }

    /// Recalculates every formula for which `reads` is true, and those that use a defined name
    /// (they may reach the same through it).
    fn recalc_users(&mut self, reads: impl Fn(&Expr) -> bool) {
        let users: Vec<(SheetId, CellRef)> = self
            .cells
            .iter()
            .filter(|(k, fc)| reads(&fc.expr) || self.name_users.contains(&Node::Cell(**k)))
            .map(|(k, _)| *k)
            .collect();
        for k in users {
            self.dirty_cell(k);
        }
        for i in 0..self.blocks.len() {
            let Some(Some(b)) = self.blocks.get_mut(i) else {
                continue;
            };
            if !reads(&b.expr) && !self.name_users.contains(&Node::Block(i as u32)) {
                continue;
            }
            b.deps_known = false;
            b.stale.set(true);
            b.cache.borrow_mut().clear();
            let (sheet, range) = (b.sheet, b.range);
            self.changed.push((sheet, range));
            self.propagate(sheet, range);
        }
    }

    /// Replaces the tables; formulas reading what resolves differently now (a table that
    /// appeared, went away or moved, or a column name that means another column) are
    /// recalculated, directly or through a defined name. Renaming a column while keeping its
    /// old name as an alias recalculates nothing that used the old name. When a table name
    /// appears that was not there before, every formula mentioning a name is re-examined
    /// too (a name may now be that table).
    pub(crate) fn set_tables(&mut self, tables: &[vg_core::ListObject]) {
        if self.tables.same_source(tables) {
            return;
        }
        let old = std::mem::replace(&mut self.tables, crate::tables::TableReg::new(tables));
        let changes = old.changes(&self.tables);
        let new_name = tables
            .iter()
            .any(|t| !t.name.is_empty() && old.lookup(&t.name).is_none());
        self.name_facts.borrow_mut().clear();
        self.version += 1;
        if new_name {
            let users: Vec<Node> = self.name_users.iter().copied().collect();
            for n in users {
                if let Some(keys) = self.node_table_keys(n) {
                    self.file_table_user(n, keys);
                }
            }
        }
        let mut users: FxHashSet<Node> = FxHashSet::default();
        if !changes.tables.is_empty() {
            // Unqualified references follow whichever table holds their cell.
            for (key, set) in &self.table_users {
                if key.0.is_empty() || changes.tables.contains(&key.0) {
                    users.extend(set.iter().copied());
                }
            }
        }
        for (table, col) in changes.cols {
            let col = Some(col);
            for key in [(table, col.clone()), (String::new(), col)] {
                if let Some(set) = self.table_users.get(&key) {
                    users.extend(set.iter().copied());
                }
            }
        }
        for n in users {
            match n {
                Node::Cell(k) => {
                    if self.cells.contains_key(&k) {
                        self.dirty_cell(k);
                    } else {
                        self.file_table_user(n, Vec::new());
                    }
                }
                Node::Block(i) => {
                    let Some(Some(b)) = self.blocks.get_mut(i as usize) else {
                        self.file_table_user(n, Vec::new());
                        continue;
                    };
                    b.deps_known = false;
                    b.stale.set(true);
                    b.cache.borrow_mut().clear();
                    let (sheet, range) = (b.sheet, b.range);
                    self.changed.push((sheet, range));
                    self.propagate(sheet, range);
                }
            }
        }
    }

    /// Precedents of `expr` (written at sheet `s`, cell `at`) as ranges, resolved without
    /// evaluating: every reference in the text and in the definitions of the names it uses,
    /// whichever branch would read it (a superset of what an evaluation discovers;
    /// OFFSET/INDIRECT targets are covered by volatility instead).
    fn static_deps(&self, p: &dyn CellProvider, s: SheetId, at: CellRef, expr: &Expr) -> Deps {
        let mut out = Vec::new();
        let mut cube = FxHashSet::default();
        for r in crate::shift::precedents(expr) {
            let rs = ref_ranges(p, s, &r.sheet, &r.sheet_end, &r.kind);
            if r.is_3d() {
                cube.extend(rs.iter().copied());
            }
            out.extend(rs);
        }
        for f in self.used_facts(s, expr) {
            for r in f.refs.iter() {
                let kind = if r.relative {
                    crate::names::wrap_kind(&r.kind, at)
                } else {
                    r.kind.clone()
                };
                let rs = ref_ranges(p, r.sheet, &r.sheet_name, &r.sheet_end, &kind);
                if r.sheet_end.is_some() {
                    cube.extend(rs.iter().copied());
                }
                out.extend(rs);
            }
            for t in f.tables.iter() {
                out.extend(self.tables.resolve(t, s, at, false));
            }
        }
        out.extend(self.table_deps(s, expr, |t| {
            self.tables.resolve(t, s, at, false).into_iter().collect()
        }));
        Deps {
            list: out,
            cube,
            coarse: Vec::new(),
        }
    }

    /// The ranges the structured references of `expr` (on sheet `s`) read, each resolved by
    /// `each`, and the data bodies of the bare table names it uses (that are not defined
    /// names).
    fn table_deps(
        &self,
        s: SheetId,
        expr: &Expr,
        each: impl Fn(&crate::TableRef) -> Vec<SheetRange>,
    ) -> Vec<SheetRange> {
        let mut out = Vec::new();
        if self.tables.is_empty() {
            return out;
        }
        for t in crate::tables::table_refs(expr) {
            out.extend(each(t));
        }
        let mut found = Vec::new();
        crate::lambda::names_in(expr, &self.reg, &mut found);
        for n in found {
            if self.names.lookup(s, n).is_none() {
                if let Some(Ok(sr)) = self.tables.data_of(n) {
                    out.push(sr);
                }
            }
        }
        out
    }

    pub(crate) fn set_formula_block(
        &mut self,
        s: SheetId,
        range: CellRange,
        src: &str,
    ) -> Result<(), ParseError> {
        let expr = parse_at(src, s)?;
        self.version += 1;
        // A new block replaces formulas underneath it.
        self.remove_stored(s, range);
        self.cut_blocks(s, range);
        let gen = self.next_gen();
        let volatile = self.is_volatile(s, &expr);
        if self.mentions_names(&expr) {
            self.name_users
                .insert(Node::Block(self.blocks.len() as u32));
        }
        let keys = self.table_keys_of(s, &expr);
        self.file_table_user(Node::Block(self.blocks.len() as u32), keys);
        self.blocks.push(Some(Block {
            sheet: s,
            range,
            origin: CellRef {
                row: range.r0,
                col: range.c0,
            },
            expr: Arc::new(expr),
            src: src.into(),
            gen,
            volatile,
            deps_known: false,
            cache: RefCell::new(FxHashMap::default()),
            stale: Cell::new(true),
        }));
        grow(&mut self.extent, s, range);
        self.changed.push((s, range));
        self.wake_spills(s, range, None);
        self.propagate(s, range);
        Ok(())
    }

    fn remove_stored(&mut self, s: SheetId, range: CellRange) {
        let keys: Vec<(Row, Col)> = match self.idx.get(&s) {
            Some(set) => set
                .range((range.r0, range.c0)..=(range.r1, range.c1))
                .filter(|(_, c)| *c >= range.c0 && *c <= range.c1)
                .copied()
                .collect(),
            None => return,
        };
        for (row, col) in keys {
            let k = (s, CellRef { row, col });
            if let Some(old) = self.cells.remove(&k) {
                self.release_spill(k, old.spill.map(|sp| sp.range), old.blocked);
            }
            self.forget_deps(Node::Cell(k));
            self.name_users.remove(&Node::Cell(k));
            self.dirty.remove(&k);
            self.volatile.remove(&k);
            self.circular.remove(&k);
            if let Some(set) = self.idx.get_mut(&s) {
                set.remove(&(row, col));
            }
        }
    }

    /// Removes the part of every block on `s` that intersects `range` (splitting blocks).
    fn cut_blocks(&mut self, s: SheetId, range: CellRange) {
        let mut add = Vec::new();
        let mut removed = Vec::new();
        for (i, slot) in self.blocks.iter_mut().enumerate() {
            let Some(b) = slot else { continue };
            if b.sheet != s {
                continue;
            }
            let Some(x) = crate::util_intersect(b.range, range) else {
                continue;
            };
            let br = b.range;
            let mut parts = Vec::new();
            if x.r0 > br.r0 {
                parts.push(CellRange {
                    r0: br.r0,
                    c0: br.c0,
                    r1: x.r0 - 1,
                    c1: br.c1,
                });
            }
            if x.r1 < br.r1 {
                parts.push(CellRange {
                    r0: x.r1 + 1,
                    c0: br.c0,
                    r1: br.r1,
                    c1: br.c1,
                });
            }
            if x.c0 > br.c0 {
                parts.push(CellRange {
                    r0: x.r0,
                    c0: br.c0,
                    r1: x.r1,
                    c1: x.c0 - 1,
                });
            }
            if x.c1 < br.c1 {
                parts.push(CellRange {
                    r0: x.r0,
                    c0: x.c1 + 1,
                    r1: x.r1,
                    c1: br.c1,
                });
            }
            let named = self.name_users.contains(&Node::Block(i as u32));
            for p in parts {
                add.push((
                    p,
                    b.origin,
                    b.expr.clone(),
                    b.src.clone(),
                    b.volatile,
                    named,
                ));
            }
            *slot = None;
            removed.push(Node::Block(i as u32));
        }
        for n in removed {
            self.forget_deps(n);
            self.name_users.remove(&n);
        }
        for (range, origin, expr, src, volatile, named) in add {
            let gen = self.next_gen();
            if named {
                self.name_users
                    .insert(Node::Block(self.blocks.len() as u32));
            }
            self.blocks.push(Some(Block {
                sheet: s,
                range,
                origin,
                expr,
                src,
                gen,
                volatile,
                deps_known: false,
                cache: RefCell::new(FxHashMap::default()),
                stale: Cell::new(true),
            }));
        }
    }

    pub(crate) fn clear(&mut self, s: SheetId, range: CellRange) {
        self.version += 1;
        self.remove_stored(s, range);
        self.cut_blocks(s, range);
        self.changed.push((s, range));
        self.wake_spills(s, range, None);
        self.propagate(s, range);
    }

    pub(crate) fn mark_changed(&mut self, s: SheetId, at: CellRef) {
        self.version += 1;
        self.wake_spills(s, cell_range(at), None);
        self.propagate(s, cell_range(at));
    }

    /// Marks a stored formula cell dirty (and everything depending on it).
    fn dirty_cell(&mut self, k: Key) {
        if let Some(fc) = self.cells.get_mut(&k) {
            if !fc.dirty {
                fc.dirty = true;
                self.dirty.insert(k);
                self.propagate(k.0, cell_range(k.1));
            }
        }
    }

    /// Something changed inside `rect` (an input, a new formula, a cleared range): anchors that
    /// spill over it (now blocked) or were blocked by it (maybe free now) are re-evaluated.
    /// `except` is the cell that was itself just (re)defined.
    fn wake_spills(&mut self, s: SheetId, rect: CellRange, except: Option<CellRef>) {
        let mut hit: Vec<Key> = Vec::new();
        for map in [&self.spills, &self.spill_blocked] {
            if let Some(v) = map.get(&s) {
                v.for_each_intersecting(rect, &mut |_, a| {
                    if Some(a) != except {
                        hit.push((s, a));
                    }
                });
            }
        }
        for k in hit {
            self.dirty_cell(k);
        }
    }

    /// Forgets the spill state of anchor `k` (its formula was replaced or removed): dependents
    /// of the spilled cells are dirtied and anchors it blocked are re-evaluated.
    fn release_spill(&mut self, k: Key, spill: Option<CellRange>, blocked: Option<CellRange>) {
        let (s, at) = k;
        if let Some(v) = self.spill_blocked.get_mut(&s) {
            v.remove(at);
        }
        let _ = blocked;
        if let Some(r) = spill {
            if let Some(v) = self.spills.get_mut(&s) {
                v.remove(at);
            }
            self.changed.push((s, r));
            self.propagate(s, r);
            self.wake_blocked(s, r, at);
        }
    }

    /// Re-evaluates anchors whose blocked spill range intersects `freed`.
    fn wake_blocked(&mut self, s: SheetId, freed: CellRange, except: CellRef) {
        let mut hit: Vec<Key> = Vec::new();
        if let Some(v) = self.spill_blocked.get(&s) {
            v.for_each_intersecting(freed, &mut |_, a| {
                if a != except {
                    hit.push((s, a));
                }
            });
        }
        for k in hit {
            self.dirty_cell(k);
        }
    }

    /// The active spill whose range covers `at` (the anchor's own cell included).
    fn spill_at(&self, s: SheetId, at: CellRef) -> Option<CellRef> {
        self.spills.get(&s)?.at(at)
    }

    /// True when spilling from anchor `k` into `range` is blocked by data, another formula, a
    /// formula block or another spill.
    fn spill_is_blocked(&self, p: &dyn CellProvider, k: Key, range: CellRange) -> bool {
        let (s, anchor) = k;
        if let Some(set) = self.idx.get(&s) {
            let other = set
                .range((range.r0, range.c0)..=(range.r1, range.c1))
                .any(|&(r, c)| {
                    c >= range.c0 && c <= range.c1 && (r, c) != (anchor.row, anchor.col)
                });
            if other {
                return true;
            }
        }
        if self
            .blocks
            .iter()
            .flatten()
            .any(|b| b.sheet == s && crate::util_intersect(b.range, range).is_some())
        {
            return true;
        }
        if let Some(v) = self.spills.get(&s) {
            if v.any_other_intersecting(range, anchor) {
                return true;
            }
        }
        let mut data = false;
        let cancel = Cancel::new();
        let _ = p.scan(s, range, &cancel, &mut |at, v| {
            if at != anchor && !matches!(v, Value::Empty) {
                data = true;
                return false;
            }
            true
        });
        data
    }

    /// Range a dynamic-array result would spill into (None for scalars and legacy cells).
    fn spill_target(&self, k: Key, v: &Value) -> Option<CellRange> {
        let fc = self.cells.get(&k)?;
        if let Some(r) = fc.fixed.as_deref() {
            return is_multi(*r).then_some(*r);
        }
        let Value::Array(a) = v else { return None };
        if !fc.dynamic || a.rows == 0 || a.cols == 0 {
            return None;
        }
        let r1 = k.1.row.checked_add(a.rows as u64 - 1)?;
        let c1 = (k.1.col as u64).checked_add(a.cols as u64 - 1)?;
        (r1 <= crate::parse::MAX_ROW && c1 <= crate::parse::MAX_COL).then_some(CellRange {
            r0: k.1.row,
            c0: k.1.col,
            r1,
            c1: c1 as u32,
        })
    }

    /// Turns the result of a dynamic-array formula into the anchor's cell value, updating its
    /// spill (or blocked) range; non-dynamic cells pass through.
    fn settle(&mut self, p: &dyn CellProvider, k: Key, v: Value) -> Value {
        let Some(fc) = self.cells.get(&k) else {
            return v;
        };
        if !fc.dynamic && fc.fixed.is_none() {
            return v;
        }
        let (s, at) = k;
        let fixed = fc.fixed.as_deref().copied();
        let old_range = fc.spill.as_ref().map(|sp| sp.range);
        let old_data = fc.spill.as_ref().map(|sp| sp.data.clone());
        let (cell_value, new_spill, blocked) = if let Some(range) = fixed {
            let a = fit_fixed(v, range.rows(), range.cols() as u64);
            if !is_multi(range) {
                (a.data.first().cloned().unwrap_or_default(), None, None)
            } else if self.spill_is_blocked(p, k, range) {
                (Value::Error(ErrorKind::Spill), None, Some(range))
            } else {
                let first = a.data.first().cloned().unwrap_or_default();
                (
                    first,
                    Some(Spill {
                        range,
                        data: Arc::new(a),
                    }),
                    None,
                )
            }
        } else {
            match v {
                Value::Array(a) if a.rows >= 1 && a.cols >= 1 && !a.data.is_empty() => {
                    let r1 = at.row.checked_add(a.rows as u64 - 1);
                    let c1 = (at.col as u64).checked_add(a.cols as u64 - 1);
                    match (r1, c1) {
                        (Some(r1), Some(c1))
                            if r1 <= crate::parse::MAX_ROW && c1 <= crate::parse::MAX_COL =>
                        {
                            let range = CellRange {
                                r0: at.row,
                                c0: at.col,
                                r1,
                                c1: c1 as u32,
                            };
                            if self.spill_is_blocked(p, k, range) {
                                (Value::Error(ErrorKind::Spill), None, Some(range))
                            } else {
                                (a.data[0].clone(), Some(Spill { range, data: a }), None)
                            }
                        }
                        // Off the grid: #SPILL! with nothing to wait for.
                        _ => (Value::Error(ErrorKind::Spill), None, None),
                    }
                }
                v => (v, None, None),
            }
        };
        let new_range = new_spill.as_ref().map(|sp| sp.range);
        let data_changed = match (&old_data, &new_spill) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, &b.data) && **a != *b.data,
            (None, None) => false,
            _ => true,
        };
        if let Some(fc) = self.cells.get_mut(&k) {
            fc.spill = new_spill;
            fc.blocked = blocked;
        }
        // Index bookkeeping.
        if let Some(list) = self.spill_blocked.get_mut(&s) {
            list.remove(at);
        }
        if let Some(r) = blocked {
            self.spill_blocked.entry(s).or_default().insert(r, at);
        }
        if old_range != new_range {
            if let Some(list) = self.spills.get_mut(&s) {
                list.remove(at);
            }
            if let Some(r) = new_range {
                self.spills.entry(s).or_default().insert(r, at);
                grow(&mut self.extent, s, r);
            }
        }
        if old_range != new_range || data_changed {
            for r in [old_range, new_range].into_iter().flatten() {
                self.changed.push((s, r));
                self.propagate_except(s, r, k);
            }
        }
        if let Some(old) = old_range {
            if new_range != Some(old) {
                self.wake_blocked(s, old, at);
            }
        }
        cell_value
    }

    /// `propagate` for a spill range: dirties dependents of the spilled cells but not the anchor
    /// that is being stored right now.
    fn propagate_except(&mut self, s: SheetId, rect: CellRange, anchor: Key) {
        let was_dirty = self.cells.get(&anchor).map(|f| f.dirty);
        self.propagate(s, rect);
        if was_dirty == Some(false) {
            if let Some(fc) = self.cells.get_mut(&anchor) {
                fc.dirty = false;
                self.dirty.remove(&anchor);
            }
        }
    }

    fn node_gen(&self, n: Node) -> Option<u32> {
        match n {
            Node::Cell(k) => self.cells.get(&k).map(|c| c.gen),
            Node::Block(i) => self.blocks.get(i as usize)?.as_ref().map(|b| b.gen),
        }
    }

    /// Drops the range dependencies registered for `n` (their index entries become tombstones).
    fn forget_deps(&mut self, n: Node) {
        if let Some(d) = self.node_deps.remove(&n) {
            for r in &d.ranges {
                if let Some(ri) = self.range_deps.get_mut(&r.sheet) {
                    ri.stale += 1;
                }
            }
        }
    }

    /// True when a range-index entry is the live registration of a live node.
    fn range_entry_live(&self, n: Node, epoch: u64) -> bool {
        self.node_deps.get(&n).is_some_and(|d| d.epoch == epoch)
    }

    /// Marks everything that depends on `rect` dirty, transitively (explicit stack).
    fn propagate(&mut self, s: SheetId, rect: CellRange) {
        let mut work: Vec<(SheetId, CellRange)> = vec![(s, rect)];
        let mut found: Vec<(Node, u32)> = Vec::new();
        let mut ranged: Vec<(Node, u64)> = Vec::new();
        while let Some((s, rect)) = work.pop() {
            found.clear();
            ranged.clear();
            if rect.r0 == rect.r1 && rect.c0 == rect.c1 {
                if let Some(v) = self.point_deps.get(&(
                    s,
                    CellRef {
                        row: rect.r0,
                        col: rect.c0,
                    },
                )) {
                    v.extend_into(&mut found);
                }
                if let Some(ri) = self.range_deps.get(&s) {
                    ri.query_point(
                        CellRef {
                            row: rect.r0,
                            col: rect.c0,
                        },
                        &mut ranged,
                    );
                }
            } else {
                let area = rect.rows().saturating_mul(rect.cols() as u64);
                if area <= self.point_deps.len() as u64 {
                    for r in rect.r0..=rect.r1 {
                        for c in rect.c0..=rect.c1 {
                            if let Some(v) = self.point_deps.get(&(s, CellRef { row: r, col: c })) {
                                v.extend_into(&mut found);
                            }
                        }
                    }
                } else {
                    for ((ps, at), v) in &self.point_deps {
                        if *ps == s && rect.contains(*at) {
                            v.extend_into(&mut found);
                        }
                    }
                }
                if let Some(ri) = self.range_deps.get(&s) {
                    ri.query_rect(rect, &mut ranged);
                }
            }
            for &(n, e) in ranged.iter() {
                if self.range_entry_live(n, e) {
                    if let Some(g) = self.node_gen(n) {
                        found.push((n, g));
                    }
                }
            }
            for &(n, g) in found.iter() {
                if self.node_gen(n) != Some(g) {
                    continue;
                }
                match n {
                    Node::Cell(k) => {
                        if let Some(fc) = self.cells.get_mut(&k) {
                            if !fc.dirty {
                                fc.dirty = true;
                                self.dirty.insert(k);
                                work.push((k.0, cell_range(k.1)));
                                // Readers of the spilled cells depend on this anchor too.
                                if let Some(sp) = &fc.spill {
                                    work.push((k.0, sp.range));
                                }
                            }
                        }
                    }
                    Node::Block(i) => {
                        if let Some(Some(b)) = self.blocks.get_mut(i as usize) {
                            if !b.stale.get() {
                                b.stale.set(true);
                                b.cache.borrow_mut().clear();
                                self.changed.push((b.sheet, b.range));
                                work.push((b.sheet, b.range));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Records the references `n` resolved. Single cells go to the point index; ranges go to
    /// the range index, re-registered only when the set changed (old entries become
    /// tombstones), so re-evaluating a formula never grows the index. Cells read through a 3D
    /// reference go to the range index too: a structural edit on one sheet does not rewrite
    /// a 3D reference, so [`Self::mark_range_readers_changed`] must find their readers there
    /// (only those whose cell on the edited sheet lies in the moved band).
    fn register_deps(&mut self, n: Node, deps: &Deps) {
        let Some(gen) = self.node_gen(n) else { return };
        let mut ranges: Vec<SheetRange> = Vec::new();
        for d in &deps.list {
            let r = d.range;
            if r.r0 == r.r1 && r.c0 == r.c1 && !deps.cube.contains(d) {
                let k = (
                    d.sheet,
                    CellRef {
                        row: r.r0,
                        col: r.c0,
                    },
                );
                self.point_deps.entry(k).or_default().set(n, gen);
            } else {
                ranges.push(*d);
            }
        }
        ranges.extend(deps.coarse.iter().copied());
        if self
            .node_deps
            .get(&n)
            .is_some_and(|old| old.ranges == ranges)
        {
            return;
        }
        self.forget_deps(n);
        if ranges.is_empty() {
            self.maybe_compact();
            return;
        }
        self.epoch += 1;
        let epoch = self.epoch;
        for d in &ranges {
            self.range_deps
                .entry(d.sheet)
                .or_default()
                .insert(d.range, n, epoch);
        }
        self.node_deps.insert(n, NodeDeps { epoch, ranges });
        self.maybe_compact();
    }

    fn maybe_compact(&mut self) {
        let sheets: Vec<SheetId> = self
            .range_deps
            .iter()
            .filter(|(_, ri)| ri.stale > 1024 && ri.stale > ri.items.len() / 2)
            .map(|(s, _)| *s)
            .collect();
        for s in sheets {
            let Some(old) = self.range_deps.remove(&s) else {
                continue;
            };
            let mut fresh = RangeIndex::default();
            for (r, n, e) in old.items {
                if self.range_entry_live(n, e) {
                    fresh.insert(r, n, e);
                }
            }
            self.range_deps.insert(s, fresh);
        }
    }

    /// Evaluates one node once.
    fn step(
        &self,
        p: &dyn CellProvider,
        k: Key,
        visiting: &FxHashSet<Key>,
        cancel: &Cancel,
    ) -> (Step, Deps, bool) {
        let host = EHost {
            e: self,
            p,
            visiting,
            missing: RefCell::new(Vec::new()),
            cycle: Cell::new(None),
            depth: Cell::new(0),
        };
        let (expr, shift, dynamic) = if let Some(fc) = self.cells.get(&k) {
            (fc.expr.clone(), (0, 0), fc.dynamic || fc.fixed.is_some())
        } else if let Some((_, b)) = self.block_at(k.0, k.1) {
            (
                b.expr.clone(),
                (
                    k.1.row as i64 - b.origin.row as i64,
                    k.1.col as i64 - b.origin.col as i64,
                ),
                false,
            )
        } else {
            return (Step::Done(p.value(k.0, k.1)), Deps::default(), false);
        };
        let mut ev = self.make_ev(p, &host, k.0, k.1);
        ev.shift = shift;
        ev.dynamic = dynamic;
        ev.cancel = Some(cancel);
        let v = ev.eval_formula(&expr);
        let deps = Deps {
            list: ev.deps.take(),
            coarse: ev.take_coarse_deps(),
            cube: ev.cube_deps.take(),
        };
        let vol = ev.volatile.get();
        drop(ev);
        let step = if let Some(c) = host.cycle.get() {
            Step::Cycle(c)
        } else {
            let m = host.missing.take();
            if m.is_empty() {
                Step::Done(v)
            } else {
                Step::Missing(m)
            }
        };
        (step, deps, vol)
    }

    fn is_pending(&self, k: &Key) -> bool {
        if let Some(fc) = self.cells.get(k) {
            return fc.dirty || fc.value.is_none();
        }
        match self.block_at(k.0, k.1) {
            Some((_, b)) => {
                !b.cache.borrow().contains_key(&k.1) && !self.scratch.borrow().contains_key(k)
            }
            None => false,
        }
    }

    fn store(&mut self, k: Key, v: Value, circ: bool) -> Value {
        if let Some(fc) = self.cells.get_mut(&k) {
            let changed = fc.value.as_ref() != Some(&v);
            fc.value = Some(v.clone());
            fc.dirty = false;
            self.dirty.remove(&k);
            if changed {
                self.changed.push((k.0, cell_range(k.1)));
            }
            if circ {
                self.circular.insert(k);
            } else {
                self.circular.remove(&k);
            }
        } else if let Some((_, b)) = self.block_at(k.0, k.1) {
            let mut c = b.cache.borrow_mut();
            if c.len() < self.block_cache_cap {
                c.insert(k.1, v.clone());
            } else {
                // Beyond the cap: keep it for the rest of this compute so the work loop
                // always progresses.
                self.scratch.borrow_mut().insert(k, v.clone());
            }
            b.stale.set(false);
        }
        v
    }

    /// Footprint of a block: union of its template references over all block cells.
    fn block_footprint(&self, p: &dyn CellProvider, b: &Block) -> Deps {
        let mut out = Vec::new();
        let mut cube = FxHashSet::default();
        let rows = b.range.r1 - b.range.r0;
        let cols = (b.range.c1 - b.range.c0) as u64;
        let dr0 = b.range.r0 as i64 - b.origin.row as i64;
        let dc0 = b.range.c0 as i64 - b.origin.col as i64;
        for r in crate::shift::precedents(&b.expr) {
            let Some((lo, hi)) = crate::sheet_span(p, b.sheet, &r) else {
                continue;
            };
            let span = |a: crate::Axis, d0: i64, len: u64, max: u64| -> (u64, u64) {
                if a.abs {
                    (a.idx, a.idx)
                } else {
                    let lo = (a.idx as i64 + d0).max(0) as u64;
                    ((lo).min(max), (lo + len).min(max))
                }
            };
            let mr = crate::parse::MAX_ROW;
            let mc = crate::parse::MAX_COL;
            let range = match r.kind {
                crate::RefKind::Cell { row, col } => {
                    let (r0, r1) = span(row, dr0, rows, mr);
                    let (c0, c1) = span(col, dc0, cols, mc);
                    CellRange {
                        r0,
                        c0: c0 as u32,
                        r1,
                        c1: c1 as u32,
                    }
                }
                crate::RefKind::Range { r0, c0, r1, c1 } => {
                    let (a0, _) = span(r0, dr0, rows, mr);
                    let (_, a1) = span(r1, dr0, rows, mr);
                    let (b0, _) = span(c0, dc0, cols, mc);
                    let (_, b1) = span(c1, dc0, cols, mc);
                    CellRange::new(
                        CellRef {
                            row: a0,
                            col: b0 as u32,
                        },
                        CellRef {
                            row: a1.max(a0),
                            col: b1.max(b0) as u32,
                        },
                    )
                }
                crate::RefKind::Cols { c0, c1 } => {
                    let (b0, _) = span(c0, dc0, cols, mc);
                    let (_, b1) = span(c1, dc0, cols, mc);
                    CellRange {
                        r0: 0,
                        c0: b0.min(b1) as u32,
                        r1: u64::MAX,
                        c1: b0.max(b1) as u32,
                    }
                }
                crate::RefKind::Rows { r0, r1 } => {
                    let (a0, _) = span(r0, dr0, rows, mr);
                    let (_, a1) = span(r1, dr0, rows, mr);
                    CellRange {
                        r0: a0.min(a1),
                        c0: 0,
                        r1: a0.max(a1),
                        c1: mc as u32,
                    }
                }
            };
            let rs = p
                .sheets_between(lo, hi)
                .into_iter()
                .map(|sheet| SheetRange { sheet, range });
            if r.is_3d() {
                cube.extend(rs.clone());
            }
            out.extend(rs);
        }
        // Names the template uses: their references, with relative axes (offsets from the
        // cell using the name) widened to the whole grid.
        for f in self.used_facts(b.sheet, &b.expr) {
            for r in f.refs.iter() {
                for mut sr in ref_ranges(p, r.sheet, &r.sheet_name, &r.sheet_end, &r.kind) {
                    let (rows_rel, cols_rel) = match r.kind {
                        crate::RefKind::Cell { row, col } => (!row.abs, !col.abs),
                        crate::RefKind::Range { r0, c0, r1, c1 } => {
                            (!r0.abs || !r1.abs, !c0.abs || !c1.abs)
                        }
                        crate::RefKind::Cols { c0, c1 } => (false, !c0.abs || !c1.abs),
                        crate::RefKind::Rows { r0, r1 } => (!r0.abs || !r1.abs, false),
                    };
                    if rows_rel {
                        sr.range.r0 = 0;
                        sr.range.r1 = crate::parse::MAX_ROW;
                    }
                    if cols_rel {
                        sr.range.c0 = 0;
                        sr.range.c1 = crate::parse::MAX_COL as Col;
                    }
                    if r.sheet_end.is_some() {
                        cube.insert(sr);
                    }
                    out.push(sr);
                }
            }
            for t in f.tables.iter() {
                out.extend(self.tables.footprint(t, b.sheet, b.range));
            }
        }
        out.extend(self.table_deps(b.sheet, &b.expr, |t| {
            self.tables.footprint(t, b.sheet, b.range)
        }));
        Deps {
            list: out,
            cube,
            coarse: Vec::new(),
        }
    }

    fn ensure_block_deps(&mut self, p: &dyn CellProvider) {
        let mut todo = Vec::new();
        for (i, b) in self.blocks.iter().enumerate() {
            if let Some(b) = b {
                if !b.deps_known {
                    todo.push((i as u32, self.block_footprint(p, b)));
                }
            }
        }
        for (i, deps) in todo {
            self.register_deps(Node::Block(i), &deps);
            if let Some(Some(b)) = self.blocks.get_mut(i as usize) {
                b.deps_known = true;
            }
        }
    }

    /// Computes `root` (and whatever it needs). Returns None on deadline/cancel.
    fn compute(
        &mut self,
        p: &dyn CellProvider,
        root: Key,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Option<Value> {
        self.ensure_block_deps(p);
        self.scratch.borrow_mut().clear();
        // With iterative calculation, dependents of a cycle evaluated against the seed values
        // are re-dirtied after the cycle converges; further rounds recompute them.
        let max_rounds = if self.opts.iterate {
            self.opts.max_iter.max(1) as usize + 1
        } else {
            1
        };
        let mut done = true;
        for _ in 0..max_rounds {
            let (finished, iter_set) = self.work(p, root, deadline, cancel);
            if !iter_set.is_empty() {
                // Also when the deadline hit after the cycle was found: the members must not
                // keep their seed values as if they were final.
                self.iterate(p, &iter_set, cancel);
            }
            if !finished {
                done = false;
                break;
            }
            if !self.is_pending(&root) {
                break;
            }
        }
        let v = if done {
            Some(
                self.cached(root.0, root.1)
                    .or_else(|| self.scratch.borrow().get(&root).cloned())
                    .unwrap_or(Value::Empty),
            )
        } else {
            None
        };
        self.scratch.borrow_mut().clear();
        v
    }

    /// Runs the work stack until `root` is computed. Returns (finished, cells of cycles to
    /// iterate); finished is false on deadline/cancel.
    fn work(
        &mut self,
        p: &dyn CellProvider,
        root: Key,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> (bool, Vec<Key>) {
        let mut stack: Vec<Key> = vec![root];
        // Cells whose evaluation read a not-yet-computed cell: reading one of them again is
        // a circular reference.
        let mut visiting: FxHashSet<Key> = FxHashSet::default();
        // Cells whose static precedents were already queued (prefetch is speculative and
        // never marks a cell visiting).
        let mut prefetched: FxHashSet<Key> = FxHashSet::default();
        let mut iter_set: Vec<Key> = Vec::new();
        let mut steps = 0u64;
        while let Some(&k) = stack.last() {
            steps += 1;
            if steps % 64 == 0 {
                let late = deadline.is_some_and(|d| Instant::now() >= d);
                if late || cancel.is_cancelled() {
                    return (false, iter_set);
                }
            }
            if !self.is_pending(&k) {
                stack.pop();
                visiting.remove(&k);
                continue;
            }
            // Prefetch statically known single-cell precedents (once per cell).
            if !visiting.contains(&k) && !prefetched.contains(&k) {
                if let Some(fc) = self.cells.get(&k) {
                    let pre: Vec<Key> = fc
                        .statics
                        .iter()
                        .map(|c| (k.0, *c))
                        .filter(|d| {
                            *d != k
                                && self.is_pending(d)
                                && !visiting.contains(d)
                                && !prefetched.contains(d)
                        })
                        .collect();
                    prefetched.insert(k);
                    if !pre.is_empty() {
                        stack.extend(pre);
                        continue;
                    }
                }
            }
            let (step, deps, vol) = self.step(p, k, &visiting, cancel);
            let is_cell = self.cells.contains_key(&k);
            if is_cell {
                if let Some(fc) = self.cells.get_mut(&k) {
                    fc.volatile = vol;
                }
                if vol {
                    self.volatile.insert(k);
                } else {
                    self.volatile.remove(&k);
                }
            }
            match step {
                Step::Done(v) => {
                    if is_cell {
                        self.register_deps(Node::Cell(k), &deps);
                    }
                    // A spill over cells the formula itself reads is a circular reference.
                    let (v, circ) = match self.spill_target(k, &v) {
                        Some(r)
                            if deps.iter().any(|d| {
                                d.sheet == k.0
                                    && crate::util_intersect(d.range, r)
                                        .is_some_and(|x| x != cell_range(k.1))
                            }) =>
                        {
                            (Value::Number(0.0), true)
                        }
                        _ => (v, false),
                    };
                    let v = self.settle(p, k, v);
                    self.store(k, v, circ);
                    stack.pop();
                    visiting.remove(&k);
                }
                Step::Missing(m) => {
                    // Partial dependencies are not registered: the cell is retried.
                    visiting.insert(k);
                    let before = stack.len();
                    for d in m {
                        if d != k && !visiting.contains(&d) {
                            stack.push(d);
                        }
                    }
                    if stack.len() == before {
                        // Nothing new to compute: treat as circular to guarantee progress.
                        if is_cell {
                            self.register_deps(Node::Cell(k), &deps);
                        }
                        let v = self.settle(p, k, Value::Number(0.0));
                        self.store(k, v, true);
                        stack.pop();
                        visiting.remove(&k);
                    }
                }
                Step::Cycle(c) => {
                    if is_cell {
                        self.register_deps(Node::Cell(k), &deps);
                    }
                    // Every visiting cell from `c` up to `k` is part of the cycle.
                    let start = stack.iter().rposition(|x| *x == c).unwrap_or(0);
                    let mut members: Vec<Key> = stack[start..]
                        .iter()
                        .copied()
                        .filter(|x| visiting.contains(x) || *x == k)
                        .collect();
                    members.dedup();
                    for m in &members {
                        let seed = if self.opts.iterate {
                            self.cells
                                .get(m)
                                .and_then(|f| f.value.clone())
                                .filter(|v| matches!(v, Value::Number(_)))
                                .unwrap_or(Value::Number(0.0))
                        } else {
                            Value::Number(0.0)
                        };
                        let seed = self.settle(p, *m, seed);
                        self.store(*m, seed, true);
                        visiting.remove(m);
                    }
                    if self.opts.iterate {
                        iter_set.extend(members.iter().copied());
                    } else {
                        // Record each member's dependencies so a later edit that breaks the
                        // cycle dirties it again.
                        let none = FxHashSet::default();
                        for m in &members {
                            if *m == k || !self.cells.contains_key(m) {
                                continue;
                            }
                            let (_, deps, _) = self.step(p, *m, &none, cancel);
                            self.register_deps(Node::Cell(*m), &deps);
                        }
                    }
                    stack.truncate(start);
                    if stack.is_empty() && !members.contains(&root) {
                        stack.push(root);
                    }
                }
            }
        }
        (true, iter_set)
    }

    /// Gauss-Seidel iteration over circular cells (CalcOptions::iterate). Afterwards the
    /// dependents of members whose value moved are dirtied (they were evaluated against the
    /// seed values), while the members themselves keep the converged values.
    fn iterate(&mut self, p: &dyn CellProvider, set: &[Key], cancel: &Cancel) {
        let empty = FxHashSet::default();
        let seeds: Vec<Option<Value>> = set
            .iter()
            .map(|k| self.cells.get(k).and_then(|f| f.value.clone()))
            .collect();
        for _ in 1..self.opts.max_iter.max(1) {
            let mut delta: f64 = 0.0;
            self.version += 1;
            for &k in set {
                let (step, deps, _) = self.step(p, k, &empty, cancel);
                if let Step::Done(v) = step {
                    if self.cells.contains_key(&k) {
                        self.register_deps(Node::Cell(k), &deps);
                    }
                    let v = self.settle(p, k, v);
                    let old = self.cells.get(&k).and_then(|f| f.value.clone());
                    if let (Some(Value::Number(a)), Value::Number(b)) = (&old, &v) {
                        delta = delta.max((a - b).abs());
                    } else if old.as_ref() != Some(&v) {
                        delta = f64::INFINITY;
                    }
                    self.store(k, v, true);
                }
            }
            if delta < self.opts.max_delta {
                break;
            }
        }
        for (k, seed) in set.iter().zip(seeds) {
            let now = self.cells.get(k).and_then(|f| f.value.clone());
            if now != seed {
                self.propagate(k.0, cell_range(k.1));
            }
        }
        for k in set {
            if let Some(fc) = self.cells.get_mut(k) {
                fc.dirty = false;
                self.dirty.remove(k);
            }
        }
    }

    fn cached(&self, s: SheetId, at: CellRef) -> Option<Value> {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return fc.value.clone();
        }
        if let Some((_, b)) = self.block_at(s, at) {
            let v = b.cache.borrow().get(&at).cloned();
            return v;
        }
        self.spilled(s, at)
    }

    /// Value a spill puts into the non-anchor cell `at` (None when no spill covers it).
    fn spilled(&self, s: SheetId, at: CellRef) -> Option<Value> {
        let a = self.spill_at(s, at)?;
        let sp = self.cells.get(&(s, a))?.spill.as_ref()?;
        spill_elem(sp, at)
    }

    pub(crate) fn spill_range(&self, s: SheetId, at: CellRef) -> Option<CellRange> {
        Some(self.cells.get(&(s, at))?.spill.as_ref()?.range)
    }

    pub(crate) fn spill_anchor(&self, s: SheetId, at: CellRef) -> Option<CellRef> {
        self.spill_at(s, at)
    }

    pub(crate) fn value(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.cached(s, at)
    }

    pub(crate) fn array_mode(&self, s: SheetId, at: CellRef) -> Option<crate::ArrayMode> {
        let fc = self.cells.get(&(s, at))?;
        Some(match (fc.fixed.as_deref(), fc.dynamic) {
            (Some(r), _) => crate::ArrayMode::Fixed(*r),
            (None, true) => crate::ArrayMode::Dynamic,
            (None, false) => crate::ArrayMode::Scalar,
        })
    }

    pub(crate) fn cached_result(&self, s: SheetId, at: CellRef) -> Option<Value> {
        let fc = self.cells.get(&(s, at))?;
        if fc.dirty || fc.blocked.is_some() || self.circular.contains(&(s, at)) {
            return None;
        }
        match &fc.spill {
            Some(sp) => Some(Value::Array(sp.data.clone())),
            None => fc.value.clone(),
        }
    }

    pub(crate) fn formulas_in(&self, s: SheetId, range: CellRange) -> Vec<CellRef> {
        match self.idx.get(&s) {
            Some(set) => set
                .range((range.r0, range.c0)..=(range.r1, range.c1))
                .filter(|(_, c)| *c >= range.c0 && *c <= range.c1)
                .map(|&(row, col)| CellRef { row, col })
                .collect(),
            None => Vec::new(),
        }
    }

    pub(crate) fn mark_range_changed(&mut self, s: SheetId, range: CellRange) {
        self.version += 1;
        self.wake_spills(s, range, None);
        self.propagate(s, range);
    }

    /// Dirties (transitively) the nodes with a RANGE dependency intersecting `range`, cells
    /// read through a 3D reference included; readers of other single cells there are left
    /// alone.
    pub(crate) fn mark_range_readers_changed(&mut self, s: SheetId, range: CellRange) {
        let mut ranged: Vec<(Node, u64)> = Vec::new();
        if let Some(ri) = self.range_deps.get(&s) {
            ri.query_rect(range, &mut ranged);
        }
        if ranged.is_empty() {
            return;
        }
        self.version += 1;
        for (n, e) in ranged {
            if !self.range_entry_live(n, e) {
                continue;
            }
            match n {
                Node::Cell(k) => {
                    let Some(fc) = self.cells.get_mut(&k) else {
                        continue;
                    };
                    if fc.dirty {
                        continue;
                    }
                    fc.dirty = true;
                    let spill = fc.spill.as_ref().map(|sp| sp.range);
                    self.dirty.insert(k);
                    self.propagate(k.0, cell_range(k.1));
                    if let Some(r) = spill {
                        self.propagate(k.0, r);
                    }
                }
                Node::Block(i) => {
                    let Some(Some(b)) = self.blocks.get(i as usize) else {
                        continue;
                    };
                    if b.stale.get() {
                        continue;
                    }
                    b.stale.set(true);
                    b.cache.borrow_mut().clear();
                    let (bs, br) = (b.sheet, b.range);
                    self.changed.push((bs, br));
                    self.propagate(bs, br);
                }
            }
        }
    }

    pub(crate) fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value {
        let k = (s, at);
        let is_formula = self.cells.contains_key(&k) || self.block_at(s, at).is_some();
        if !is_formula {
            // A cell inside a spill: bring the anchor up to date first.
            if let Some(a) = self.spill_at(s, at) {
                if !self.opts.manual && self.is_pending(&(s, a)) {
                    let cancel = Cancel::new();
                    self.compute(p, (s, a), None, &cancel);
                }
                if let Some(v) = self.spilled(s, at) {
                    return v;
                }
            }
            return p.value(s, at);
        }
        if self.opts.manual {
            if let Some(v) = self.cached(s, at) {
                return v;
            }
        }
        if !self.is_pending(&k) {
            return self.cached(s, at).unwrap_or(Value::Empty);
        }
        let cancel = Cancel::new();
        self.compute(p, k, None, &cancel).unwrap_or(Value::Empty)
    }

    fn start_pass(&mut self) {
        self.now = self.fixed_now.unwrap_or_else(now_serial_utc);
        self.version += 1;
        self.rng = self
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let vol: Vec<Key> = self.volatile.iter().copied().collect();
        for k in vol {
            if let Some(fc) = self.cells.get_mut(&k) {
                if !fc.dirty {
                    fc.dirty = true;
                    self.dirty.insert(k);
                    self.propagate(k.0, cell_range(k.1));
                }
            }
        }
        let mut vb = Vec::new();
        for b in self.blocks.iter_mut().flatten() {
            if b.volatile {
                b.cache.borrow_mut().clear();
                b.stale.set(true);
                vb.push((b.sheet, b.range));
            }
        }
        for (s, r) in vb {
            self.changed.push((s, r));
            self.propagate(s, r);
        }
        self.pending = self.dirty.iter().copied().collect();
        self.pending.sort_unstable_by(|a, b| b.cmp(a));
        self.pass_active = true;
    }

    pub(crate) fn recalc(
        &mut self,
        p: &dyn CellProvider,
        budget: Duration,
        cancel: &Cancel,
    ) -> RecalcStatus {
        let deadline = Instant::now() + budget;
        if !self.pass_active {
            self.start_pass();
        }
        loop {
            while let Some(k) = self.pending.pop() {
                if cancel.is_cancelled() {
                    self.pending.push(k);
                    return RecalcStatus::Cancelled;
                }
                if !self.is_pending(&k) {
                    continue;
                }
                if self.compute(p, k, Some(deadline), cancel).is_none() {
                    self.pending.push(k);
                    if cancel.is_cancelled() {
                        return RecalcStatus::Cancelled;
                    }
                    return RecalcStatus::Partial {
                        remaining: self.pending.len() as u64,
                    };
                }
                if Instant::now() >= deadline && !self.pending.is_empty() {
                    return RecalcStatus::Partial {
                        remaining: self.pending.len() as u64,
                    };
                }
            }
            if self.dirty.is_empty() {
                break;
            }
            self.pending = self.dirty.iter().copied().collect();
        }
        self.pass_active = false;
        RecalcStatus::Done
    }

    /// True when the formula stored at `at` (a block template included) is a top-level call
    /// to SUBTOTAL or AGGREGATE.
    fn is_subtotal_at(&self, s: SheetId, at: CellRef) -> bool {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return is_subtotal_expr(&fc.expr);
        }
        self.block_at(s, at)
            .is_some_and(|(_, b)| is_subtotal_expr(&b.expr))
    }

    /// Formula as FORMULATEXT shows it (without `=`): printed from the parsed formula in display
    /// form (upper-case names, `A1#`, `@x`, General number format); block cells are shifted
    /// from their template.
    pub(crate) fn formula_display(&self, s: SheetId, at: CellRef) -> Option<String> {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return Some(crate::print_display(&fc.expr));
        }
        let (_, b) = self.block_at(s, at)?;
        let dr = at.row as i64 - b.origin.row as i64;
        let dc = at.col as i64 - b.origin.col as i64;
        Some(crate::print_display(&crate::shift::shift_expr(
            &b.expr, dr, dc,
        )))
    }

    pub(crate) fn formula_text(&self, s: SheetId, at: CellRef) -> Option<String> {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return Some(fc.src.to_string());
        }
        let (_, b) = self.block_at(s, at)?;
        let dr = at.row as i64 - b.origin.row as i64;
        let dc = at.col as i64 - b.origin.col as i64;
        crate::shift::shift_formula(&b.src, dr, dc).ok()
    }

    pub(crate) fn drain_changed(&mut self) -> Vec<(SheetId, CellRange)> {
        let mut v = std::mem::take(&mut self.changed);
        v.sort_unstable_by_key(|(s, r)| (s.0, r.r0, r.c0, r.r1, r.c1));
        v.dedup();
        v
    }

    pub(crate) fn circular_cells(&self) -> Vec<(SheetId, CellRef)> {
        let mut v: Vec<_> = self.circular.iter().copied().collect();
        v.sort();
        v
    }
}

/// Introspection and tuning hooks for tests and benchmarks (not part of the stable API).
impl crate::Engine {
    /// Number of entries (live and tombstoned) in the range-precedent index of sheet `s`.
    #[doc(hidden)]
    pub fn range_index_entries(&self, s: SheetId) -> usize {
        self.inner.range_deps.get(&s).map_or(0, |ri| ri.items.len())
    }

    /// Overrides the per-block value cache cap (default 2^20 cells).
    #[doc(hidden)]
    pub fn set_block_cache_cap(&mut self, cap: usize) {
        self.inner.block_cache_cap = cap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::DateSystem;

    struct Empty;
    impl CellProvider for Empty {
        fn value(&self, _s: SheetId, _at: CellRef) -> Value {
            Value::Empty
        }
        fn scan(
            &self,
            _s: SheetId,
            _r: CellRange,
            _c: &Cancel,
            _f: &mut dyn FnMut(CellRef, &Value) -> bool,
        ) -> vg_core::Result<()> {
            Ok(())
        }
        fn used_range(&self, _s: SheetId) -> CellRange {
            cell_range(CellRef { row: 0, col: 0 })
        }
        fn sheet_id(&self, _n: &str) -> Option<SheetId> {
            None
        }
        fn date_system(&self) -> DateSystem {
            DateSystem::Y1900
        }
    }

    #[test]
    fn is_subtotal_cell_sees_top_level_subtotal_and_aggregate() {
        let s = SheetId(0);
        let mut e = EngineImpl::new(Arc::new(Registry::default()), CalcOptions::default());
        let at = |row: u64, col: u32| CellRef { row, col };
        e.set_formula(s, at(0, 0), "SUBTOTAL(9,B1:B3)").unwrap();
        e.set_formula(s, at(1, 0), "aggregate(9,4,B1:B3)").unwrap();
        e.set_formula(s, at(2, 0), "1+SUBTOTAL(9,B1:B3)").unwrap();
        e.set_formula(s, at(3, 0), "SUM(B1:B3)").unwrap();
        e.set_formula_block(
            s,
            CellRange {
                r0: 0,
                c0: 3,
                r1: 99,
                c1: 3,
            },
            "SUBTOTAL(1,B1:B3)",
        )
        .unwrap();
        let p = Empty;
        let visiting = FxHashSet::default();
        let host = EHost {
            e: &e,
            p: &p,
            visiting: &visiting,
            missing: RefCell::new(Vec::new()),
            cycle: Cell::new(None),
            depth: Cell::new(0),
        };
        assert!(host.is_subtotal_cell_impl(s, 0, 0));
        assert!(host.is_subtotal_cell_impl(s, 1, 0), "names are upper-cased");
        assert!(!host.is_subtotal_cell_impl(s, 2, 0), "not at top level");
        assert!(!host.is_subtotal_cell_impl(s, 3, 0));
        assert!(!host.is_subtotal_cell_impl(s, 4, 0), "no formula");
        assert!(host.is_subtotal_cell_impl(s, 50, 3), "block template");
        assert!(!host.is_subtotal_cell_impl(s, 100, 3), "outside the block");
        assert!(!host.is_subtotal_cell_impl(SheetId(1), 0, 0), "other sheet");
    }

    #[test]
    fn range_index_point_and_rect_queries() {
        let mut ri = RangeIndex::default();
        let r = |r0, c0, r1, c1| CellRange { r0, c0, r1, c1 };
        let n = |i: u64| Node::Cell((SheetId(0), CellRef { row: i, col: 99 }));
        ri.insert(r(0, 0, 9, 0), n(0), 1);
        ri.insert(r(0, 0, u64::MAX, 0), n(1), 1);
        ri.insert(r(5, 0, 5, 40), n(2), 1);
        ri.insert(r(1023, 1, 1024, 1), n(3), 1);
        ri.insert(r(0, 0, u64::MAX, crate::MAX_COL as u32), n(4), 1);
        let pt = |row, col| {
            let mut out = Vec::new();
            ri.query_point(CellRef { row, col }, &mut out);
            let mut v: Vec<u64> = out
                .iter()
                .map(|(x, _)| match x {
                    Node::Cell((_, c)) => c.row,
                    Node::Block(_) => u64::MAX,
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(pt(3, 0), vec![0, 1, 4]);
        assert_eq!(pt(5, 0), vec![0, 1, 2, 4]);
        assert_eq!(pt(5, 30), vec![2, 4]);
        assert_eq!(pt(1_000_000, 0), vec![1, 4]);
        assert_eq!(pt(1024, 1), vec![3, 4]);
        assert_eq!(pt(1023, 1), vec![3, 4]);
        assert_eq!(pt(1025, 1), vec![4]);
        let mut out = Vec::new();
        ri.query_rect(r(1000, 1, 2000, 2), &mut out);
        assert_eq!(out.len(), 2, "{out:?}");
        out.clear();
        ri.query_rect(r(0, 0, 3, 0), &mut out);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn speculative_prefetch_never_reports_a_cycle() {
        // Force a prefetch of a reference whose value is never read.
        let s = SheetId(0);
        let p = Empty;
        let reg = Arc::new(Registry::default());
        let mut e = EngineImpl::new(reg, CalcOptions::default());
        let a1 = CellRef { row: 0, col: 0 };
        let b1 = CellRef { row: 0, col: 1 };
        e.set_formula(s, a1, "IF(TRUE,5,B1)").unwrap();
        e.set_formula(s, b1, "A1+1").unwrap();
        if let Some(fc) = e.cells.get_mut(&(s, a1)) {
            fc.statics.push(b1);
        }
        assert_eq!(e.ensure(&p, s, a1), Value::Number(5.0));
        assert_eq!(e.ensure(&p, s, b1), Value::Number(6.0));
        assert!(e.circular_cells().is_empty());
    }
}
