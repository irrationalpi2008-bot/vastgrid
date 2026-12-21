//! Recalculation engine: sparse formula store, dynamic dependency graph, dirty propagation and
//! lazy evaluation with an explicit work stack (no recursion between cells).
//!
//! Evaluation strategy: a cell is evaluated; whenever it reads a formula cell that is not
//! computed yet, the evaluation is aborted, the missing cells are pushed on the work stack and
//! the cell is retried once they are done ("visiting" state). Reading a visiting cell means a
//! circular reference. Dependencies are the references actually resolved during evaluation, so
//! IF branches, OFFSET and INDIRECT are tracked exactly (dynamic dependency discovery).
use crate::eval::{now_serial_utc, seed, Ev, Host, Rand};
use crate::{CalcOptions, Expr, ParseCtx, ParseError, RecalcStatus};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, Col, Registry, Row, SheetId, SheetRange, Value,
};

type Key = (SheetId, CellRef);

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
    /// Same-sheet single-cell precedents known statically (prefetched before evaluation).
    statics: SmallVec<[CellRef; 2]>,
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

/// Cap on cached values per block (keeps blocks O(1)-ish in memory).
const BLOCK_CACHE_CAP: usize = 1 << 20;

#[derive(Default)]
struct RangeIndex {
    items: Vec<(CellRange, Node, u32)>,
    by_col: FxHashMap<Col, Vec<u32>>,
    wide: Vec<u32>,
    stale: usize,
}

const WIDE_COLS: u32 = 16;

impl RangeIndex {
    fn insert(&mut self, r: CellRange, n: Node, gen: u32) {
        let id = self.items.len() as u32;
        self.items.push((r, n, gen));
        if r.c1 - r.c0 < WIDE_COLS {
            for c in r.c0..=r.c1 {
                self.by_col.entry(c).or_default().push(id);
            }
        } else {
            self.wide.push(id);
        }
    }
    fn query_point(&self, at: CellRef, out: &mut Vec<(Node, u32)>) {
        let mut visit = |id: &u32| {
            let (r, n, g) = self.items[*id as usize];
            if r.contains(at) {
                out.push((n, g));
            }
        };
        if let Some(v) = self.by_col.get(&at.col) {
            v.iter().for_each(&mut visit);
        }
        self.wide.iter().for_each(visit);
    }
    fn query_rect(&self, q: CellRange, out: &mut Vec<(Node, u32)>) {
        for (r, n, g) in &self.items {
            if r.r0 <= q.r1 && q.r0 <= r.r1 && r.c0 <= q.c1 && q.c0 <= r.c1 {
                out.push((*n, *g));
            }
        }
    }
}

/// Sparse formula store + dependency graph + incremental evaluator.
pub struct EngineImpl {
    reg: Arc<Registry>,
    opts: CalcOptions,
    cells: FxHashMap<Key, FCell>,
    /// Row-major index of stored formula cells per sheet.
    idx: FxHashMap<SheetId, BTreeSet<(Row, Col)>>,
    blocks: Vec<Option<Block>>,
    point_deps: FxHashMap<Key, SmallVec<[(Node, u32); 2]>>,
    range_deps: FxHashMap<SheetId, RangeIndex>,
    /// Previously registered dependencies per node (for stale accounting).
    dep_count: FxHashMap<Node, u32>,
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

impl EHost<'_> {
    fn block_at(&self, s: SheetId, at: CellRef) -> Option<(u32, &Block)> {
        self.e.block_at(s, at)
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
    fn inline_block(&self, ev: &Ev<'_>, bi: u32, b: &Block, at: CellRef) -> Value {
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
        let _ = bi;
        let mut c = b.cache.borrow_mut();
        if c.len() < BLOCK_CACHE_CAP {
            c.insert(at, v.clone());
        }
        b.stale.set(false);
        v
    }
}

impl Host for EHost<'_> {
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
        if let Some((bi, b)) = self.block_at(s, at) {
            if let Some(v) = b.cache.borrow().get(&at) {
                return v.clone();
            }
            return self.inline_block(ev, bi, b, at);
        }
        self.p.value(s, at)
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
        let blocks: Vec<CellRange> = self
            .e
            .blocks
            .iter()
            .flatten()
            .filter(|b| b.sheet == sr.sheet)
            .filter_map(|b| crate::util_intersect(b.range, r))
            .collect();
        let cancel = ev.cancel.cloned().unwrap_or_default();
        if stored.is_empty() && blocks.is_empty() {
            let _ = self.p.scan(sr.sheet, r, &cancel, f);
            return;
        }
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
                let v = self.cell(ev, sr.sheet, pos);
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
        let u = self.p.used_range(s);
        match self.e.extent.get(&s) {
            Some(x) => CellRange {
                r0: u.r0.min(x.r0),
                c0: u.c0.min(x.c0),
                r1: u.r1.max(x.r1),
                c1: u.c1.max(x.c1),
            },
            None => u,
        }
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

fn parse_at(src: &str, s: SheetId) -> Result<Expr, ParseError> {
    crate::parse::parse(
        src,
        &ParseCtx {
            sheet: s,
            sheet_names: Vec::new(),
        },
    )
}

fn static_cells(e: &Expr) -> SmallVec<[CellRef; 2]> {
    let mut out = SmallVec::new();
    // Only references that are always evaluated: skip the lazy arguments of special forms.
    let mut eager = Vec::new();
    let mut st = vec![e];
    while let Some(e) = st.pop() {
        match e {
            Expr::Ref(r) => eager.push(r.clone()),
            Expr::Unary(_, x) | Expr::Percent(x) => st.push(x),
            Expr::Binary(_, a, b) => {
                st.push(a);
                st.push(b);
            }
            Expr::Call { name, args } => match name.as_str() {
                "IF" | "IFS" | "CHOOSE" | "SWITCH" | "IFERROR" | "IFNA" => {
                    st.extend(args.first());
                }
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
            dep_count: FxHashMap::default(),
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
        Ev::new(p, host, &self.reg, s, at, self.now, rand)
    }

    pub(crate) fn set_formula(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
    ) -> Result<(), ParseError> {
        let expr = parse_at(src, s)?;
        self.version += 1;
        let gen = self.next_gen();
        let statics = static_cells(&expr);
        let k = (s, at);
        let old = self.cells.insert(
            k,
            FCell {
                expr: Arc::new(expr),
                src: src.into(),
                value: None,
                dirty: true,
                volatile: false,
                gen,
                statics,
            },
        );
        if old.is_some() {
            self.forget_deps(Node::Cell(k));
        }
        self.volatile.remove(&k);
        self.circular.remove(&k);
        self.dirty.insert(k);
        self.idx.entry(s).or_default().insert((at.row, at.col));
        grow(&mut self.extent, s, cell_range(at));
        self.changed.push((s, cell_range(at)));
        self.propagate(s, cell_range(at));
        Ok(())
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
        let volatile = crate::shift::is_volatile(&expr, &self.reg);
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
            self.cells.remove(&k);
            self.forget_deps(Node::Cell(k));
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
        for slot in self.blocks.iter_mut() {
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
            for p in parts {
                add.push((p, b.origin, b.expr.clone(), b.src.clone(), b.volatile));
            }
            *slot = None;
        }
        for (range, origin, expr, src, volatile) in add {
            let gen = self.next_gen();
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
        self.propagate(s, range);
    }

    pub(crate) fn mark_changed(&mut self, s: SheetId, at: CellRef) {
        self.version += 1;
        self.propagate(s, cell_range(at));
    }

    fn node_gen(&self, n: Node) -> Option<u32> {
        match n {
            Node::Cell(k) => self.cells.get(&k).map(|c| c.gen),
            Node::Block(i) => self.blocks.get(i as usize)?.as_ref().map(|b| b.gen),
        }
    }

    fn forget_deps(&mut self, n: Node) {
        if let Some(c) = self.dep_count.remove(&n) {
            for idx in self.range_deps.values_mut() {
                idx.stale += c as usize;
            }
        }
    }

    /// Marks everything that depends on `rect` dirty, transitively (explicit stack).
    fn propagate(&mut self, s: SheetId, rect: CellRange) {
        let mut work: Vec<(SheetId, CellRange)> = vec![(s, rect)];
        let mut found: Vec<(Node, u32)> = Vec::new();
        while let Some((s, rect)) = work.pop() {
            found.clear();
            if rect.r0 == rect.r1 && rect.c0 == rect.c1 {
                if let Some(v) = self.point_deps.get(&(
                    s,
                    CellRef {
                        row: rect.r0,
                        col: rect.c0,
                    },
                )) {
                    found.extend(v.iter().copied());
                }
                if let Some(ri) = self.range_deps.get(&s) {
                    ri.query_point(
                        CellRef {
                            row: rect.r0,
                            col: rect.c0,
                        },
                        &mut found,
                    );
                }
            } else {
                let area = rect.rows().saturating_mul(rect.cols() as u64);
                if area <= self.point_deps.len() as u64 {
                    for r in rect.r0..=rect.r1 {
                        for c in rect.c0..=rect.c1 {
                            if let Some(v) = self.point_deps.get(&(s, CellRef { row: r, col: c })) {
                                found.extend(v.iter().copied());
                            }
                        }
                    }
                } else {
                    for ((ps, at), v) in &self.point_deps {
                        if *ps == s && rect.contains(*at) {
                            found.extend(v.iter().copied());
                        }
                    }
                }
                if let Some(ri) = self.range_deps.get(&s) {
                    ri.query_rect(rect, &mut found);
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

    fn register_deps(&mut self, n: Node, deps: &[SheetRange]) {
        let Some(gen) = self.node_gen(n) else { return };
        self.forget_deps(n);
        let mut count = 0u32;
        for d in deps {
            let r = d.range;
            if r.r0 == r.r1 && r.c0 == r.c1 {
                let k = (
                    d.sheet,
                    CellRef {
                        row: r.r0,
                        col: r.c0,
                    },
                );
                let v = self.point_deps.entry(k).or_default();
                v.retain(|(m, g)| !(*m == n) && self_gen_ok(*g));
                v.push((n, gen));
            } else {
                self.range_deps
                    .entry(d.sheet)
                    .or_default()
                    .insert(r, n, gen);
                count += 1;
            }
        }
        if count > 0 {
            self.dep_count.insert(n, count);
        }
        self.maybe_compact();
    }

    fn maybe_compact(&mut self) {
        let needs = self
            .range_deps
            .values()
            .any(|ri| ri.stale > 4096 && ri.stale > ri.items.len() / 2);
        if !needs {
            return;
        }
        let old = std::mem::take(&mut self.range_deps);
        for (s, ri) in old {
            let mut fresh = RangeIndex::default();
            for (r, n, g) in ri.items {
                if self.node_gen(n) == Some(g) {
                    fresh.insert(r, n, g);
                }
            }
            self.range_deps.insert(s, fresh);
        }
        self.point_deps.retain(|_, v| !v.is_empty());
    }

    /// Evaluates one node once.
    fn step(
        &self,
        p: &dyn CellProvider,
        k: Key,
        visiting: &FxHashSet<Key>,
        cancel: &Cancel,
    ) -> (Step, Vec<SheetRange>, bool) {
        let host = EHost {
            e: self,
            p,
            visiting,
            missing: RefCell::new(Vec::new()),
            cycle: Cell::new(None),
            depth: Cell::new(0),
        };
        let (expr, shift) = if let Some(fc) = self.cells.get(&k) {
            (fc.expr.clone(), (0, 0))
        } else if let Some((_, b)) = self.block_at(k.0, k.1) {
            (
                b.expr.clone(),
                (
                    k.1.row as i64 - b.origin.row as i64,
                    k.1.col as i64 - b.origin.col as i64,
                ),
            )
        } else {
            return (Step::Done(p.value(k.0, k.1)), Vec::new(), false);
        };
        let mut ev = self.make_ev(p, &host, k.0, k.1);
        ev.shift = shift;
        ev.cancel = Some(cancel);
        let v = ev.eval_formula(&expr);
        let deps = ev.deps.take();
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
            Some((_, b)) => !b.cache.borrow().contains_key(&k.1),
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
            if c.len() < BLOCK_CACHE_CAP {
                c.insert(k.1, v.clone());
            }
            b.stale.set(false);
        }
        v
    }

    /// Footprint of a block: union of its template references over all block cells.
    fn block_footprint(&self, p: &dyn CellProvider, b: &Block) -> Vec<SheetRange> {
        let mut out = Vec::new();
        let rows = b.range.r1 - b.range.r0;
        let cols = (b.range.c1 - b.range.c0) as u64;
        let dr0 = b.range.r0 as i64 - b.origin.row as i64;
        let dc0 = b.range.c0 as i64 - b.origin.col as i64;
        for r in crate::shift::precedents(&b.expr) {
            let sheet = match &r.sheet {
                None => b.sheet,
                Some(n) => match p.sheet_id(n) {
                    Some(s) => s,
                    None => continue,
                },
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
            out.push(SheetRange { sheet, range });
        }
        out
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

    /// Runs the work stack until `root` is computed. Returns false on deadline/cancel.
    fn compute(
        &mut self,
        p: &dyn CellProvider,
        root: Key,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Option<Value> {
        self.ensure_block_deps(p);
        let mut stack: Vec<Key> = vec![root];
        let mut visiting: FxHashSet<Key> = FxHashSet::default();
        let mut root_val = None;
        let mut iter_set: Vec<Key> = Vec::new();
        let mut steps = 0u64;
        while let Some(&k) = stack.last() {
            steps += 1;
            if steps % 64 == 0 {
                let late = deadline.is_some_and(|d| Instant::now() >= d);
                if late || cancel.is_cancelled() {
                    return None;
                }
            }
            if !self.is_pending(&k) {
                stack.pop();
                visiting.remove(&k);
                continue;
            }
            // Prefetch statically known single-cell precedents.
            if !visiting.contains(&k) {
                if let Some(fc) = self.cells.get(&k) {
                    let pre: Vec<Key> = fc
                        .statics
                        .iter()
                        .map(|c| (k.0, *c))
                        .filter(|d| *d != k && self.is_pending(d) && !visiting.contains(d))
                        .collect();
                    if !pre.is_empty() {
                        visiting.insert(k);
                        stack.extend(pre);
                        continue;
                    }
                }
            }
            let (step, deps, vol) = self.step(p, k, &visiting, cancel);
            if self.cells.contains_key(&k) {
                self.register_deps(Node::Cell(k), &deps);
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
                    let v = self.store(k, v, false);
                    if k == root {
                        root_val = Some(v);
                    }
                    stack.pop();
                    visiting.remove(&k);
                }
                Step::Missing(m) => {
                    visiting.insert(k);
                    let before = stack.len();
                    for d in m {
                        if d != k && !visiting.contains(&d) {
                            stack.push(d);
                        }
                    }
                    if stack.len() == before {
                        // Nothing new to compute: treat as circular to guarantee progress.
                        let v = self.store(k, Value::Number(0.0), true);
                        if k == root {
                            root_val = Some(v);
                        }
                        stack.pop();
                        visiting.remove(&k);
                    }
                }
                Step::Cycle(c) => {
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
                        let v = self.store(*m, seed, true);
                        if *m == root {
                            root_val = Some(v);
                        }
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
        if !iter_set.is_empty() {
            self.iterate(p, &iter_set, cancel);
            if let Some(fc) = self.cells.get(&root) {
                root_val = fc.value.clone();
            }
        }
        if root_val.is_none() {
            root_val = self.cached(root.0, root.1);
        }
        root_val.or(Some(Value::Empty))
    }

    /// Gauss-Seidel iteration over circular cells (CalcOptions::iterate).
    fn iterate(&mut self, p: &dyn CellProvider, set: &[Key], cancel: &Cancel) {
        let empty = FxHashSet::default();
        for _ in 1..self.opts.max_iter.max(1) {
            let mut delta: f64 = 0.0;
            self.version += 1;
            for &k in set {
                let (step, _, _) = self.step(p, k, &empty, cancel);
                if let Step::Done(v) = step {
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
    }

    fn cached(&self, s: SheetId, at: CellRef) -> Option<Value> {
        if let Some(fc) = self.cells.get(&(s, at)) {
            return fc.value.clone();
        }
        let (_, b) = self.block_at(s, at)?;
        let v = b.cache.borrow().get(&at).cloned();
        v
    }

    pub(crate) fn value(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.cached(s, at)
    }

    pub(crate) fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value {
        let k = (s, at);
        let is_formula = self.cells.contains_key(&k) || self.block_at(s, at).is_some();
        if !is_formula {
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

fn self_gen_ok(_g: u32) -> bool {
    true
}
