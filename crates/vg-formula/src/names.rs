//! Workbook defined names (`<definedName>`): the name table of an engine and their evaluation.
//!
//! Semantics (as in Excel):
//! - Names are case-insensitive. A sheet-scoped name shadows a workbook-scoped name of the same
//!   name for formulas on its sheet; LET names and LAMBDA parameters shadow both.
//! - A name refers to a reference (`Sheet1!$A$1:$A$9`), a constant (`0.07`, `{1,2}`) or a
//!   formula (`Sheet1!$A$1*2`, `OFFSET(...)`, `LAMBDA(x, x*2)`). Its definition is evaluated
//!   where it is used, in a scope of its own (the caller's LET names are not visible), so a
//!   reference stays a reference (`SUM(Sales)`, `ROWS(Sales)`) and a LAMBDA can be called
//!   (`Double(3)`).
//! - References without a sheet in the definition of a sheet-scoped name are on that sheet;
//!   in a workbook-scoped name, on the sheet of the formula using it.
//! - Names used inside a definition are looked up from the sheet the definition is evaluated
//!   on: for a sheet-scoped name its own sheet, for a workbook-scoped name the sheet of the
//!   formula using it. So with a workbook `K=1`, a Sheet2-scoped `K=2` and a workbook
//!   `W=K*10`, `=W` is 10 on Sheet1 and 20 on Sheet2. (Whether Excel resolves the inner `K`
//!   the same way is not established; this is the documented behaviour here.)
//! - A LAMBDA obtained from a name keeps the context it was made in (its sheet and the cell
//!   its relative references are offsets from), wherever it is called.
//! - Relative references in a definition are relative to the cell using the name, stored (as
//!   files do) relative to A1, wrapping around the edges of Excel's grid: `Sheet1!A1` used in
//!   C5 is C5, `Sheet1!XFD1` used in B1 is A1.
//! - A name used before it is defined, or whose definition does not parse, is `#NAME?`; a name
//!   defined through itself (`A` via `B` via `A`) is `#NAME?` too.
//! - Qualified uses of a sheet-scoped name from another sheet (`Sheet2!Local`) do not parse
//!   and stay unsupported.
//!
//! Dependency tracking needs nothing special: the references a name resolves to are recorded
//! by the evaluation of the formula that uses it. Formulas registered with a cached value
//! take the references of the names they use (transitively) as static precedents, and
//! replacing the name table dirties every formula that mentions a name.
use crate::eval::Ev;
use crate::lambda::{Bound, DepthGuard};
use crate::tables::{TableRef, TableReg};
use crate::{Axis, Expr, ParseCtx, RefKind, Unsupported};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{CellRef, DefinedName, ErrorKind, Registry, SheetId, Value, MAX_ROWS_XLSX};

/// One defined name.
pub(crate) struct NameDef {
    /// Sheet of a sheet-scoped name.
    pub scope: Option<SheetId>,
    /// The parsed definition; None when it does not parse.
    pub expr: Option<Arc<Expr>>,
    /// The definition holds a relative reference (resolved against the cell using the name).
    pub relative: bool,
    /// The definition itself calls a volatile function.
    pub volatile: bool,
}

/// The defined names of a workbook, looked up by (scope, upper-case name).
#[derive(Default)]
pub(crate) struct NameTable {
    defs: Vec<NameDef>,
    map: FxHashMap<(Option<SheetId>, String), u32>,
    /// The names the table was built from (to detect a change).
    src: Vec<DefinedName>,
}

/// Lookup key of a name: upper-case (names are case-insensitive).
pub(crate) fn name_key(name: &str) -> String {
    if name.is_ascii() {
        name.to_ascii_uppercase()
    } else {
        name.to_uppercase()
    }
}

/// Whether formulas can use the defined name `n`. Built-in names (`_xlnm.Print_Area`,
/// `_xlnm._FilterDatabase`, ...) are not referenced by that name, and `_xlfn.X` names are the
/// hidden placeholders Excel writes for future functions a workbook calls (`#NAME?`): taking
/// them as names would make calls of functions the engine lacks look supported.
fn formula_visible(n: &DefinedName) -> bool {
    let lower = |p: &str| {
        n.name.len() >= p.len()
            && n.name.is_char_boundary(p.len())
            && n.name[..p.len()].eq_ignore_ascii_case(p)
    };
    !n.name.is_empty() && !lower("_xlnm.") && !lower("_xlfn.")
}

/// True when any axis of the reference is relative.
fn has_relative(k: &RefKind) -> bool {
    match k {
        RefKind::Cell { row, col } => !row.abs || !col.abs,
        RefKind::Range { r0, c0, r1, c1 } => !r0.abs || !c0.abs || !r1.abs || !c1.abs,
        RefKind::Cols { c0, c1 } => !c0.abs || !c1.abs,
        RefKind::Rows { r0, r1 } => !r0.abs || !r1.abs,
    }
}

/// Resolves a relative axis of a name's definition (stored relative to index 0) against the
/// index `at` of the cell using the name. Inside Excel's grid (`size` rows or columns) the
/// offset wraps around the edge as in Excel; beyond it (vastgrid sheets can be longer) an
/// index in the upper half of the grid reads as a negative offset.
fn wrap_axis(a: Axis, at: u64, size: u64, max: u64) -> Axis {
    if a.abs {
        return a;
    }
    let idx = if a.idx >= size {
        at.saturating_add(a.idx)
    } else if at < size {
        (a.idx + at) % size
    } else if a.idx >= size / 2 {
        at - (size - a.idx)
    } else {
        at + a.idx
    };
    Axis {
        idx: idx.min(max),
        abs: false,
    }
}

/// A reference of a name's definition resolved against the cell `at` using the name.
pub(crate) fn wrap_kind(k: &RefKind, at: CellRef) -> RefKind {
    let (mr, mc) = (crate::parse::MAX_ROW, crate::parse::MAX_COL);
    let row = |a: Axis| wrap_axis(a, at.row, MAX_ROWS_XLSX, mr);
    let col = |a: Axis| wrap_axis(a, at.col as u64, mc + 1, mc);
    match *k {
        RefKind::Cell { row: r, col: c } => RefKind::Cell {
            row: row(r),
            col: col(c),
        },
        RefKind::Range { r0, c0, r1, c1 } => RefKind::Range {
            r0: row(r0),
            c0: col(c0),
            r1: row(r1),
            c1: col(c1),
        },
        RefKind::Cols { c0, c1 } => RefKind::Cols {
            c0: col(c0),
            c1: col(c1),
        },
        RefKind::Rows { r0, r1 } => RefKind::Rows {
            r0: row(r0),
            r1: row(r1),
        },
    }
}

impl NameTable {
    /// Builds the table of `names`. Names formulas cannot use ([`formula_visible`]) and
    /// names without a name are ignored; of names defined twice in the same scope
    /// (case-insensitively) the first wins.
    pub(crate) fn new(names: &[DefinedName], reg: &Registry) -> NameTable {
        let mut t = NameTable {
            src: names
                .iter()
                .filter(|n| formula_visible(n))
                .cloned()
                .collect(),
            ..NameTable::default()
        };
        for n in names.iter().filter(|n| formula_visible(n)) {
            let key = (n.scope, name_key(&n.name));
            if t.map.contains_key(&key) {
                continue;
            }
            let text = n.refers_to.trim();
            let text = text.strip_prefix('=').unwrap_or(text);
            let expr = crate::parse::parse(
                text,
                &ParseCtx {
                    sheet: n.scope.unwrap_or(SheetId(0)),
                    sheet_names: Vec::new(),
                },
            )
            .ok();
            let (relative, volatile) = match &expr {
                Some(e) => (
                    crate::shift::precedents(e)
                        .iter()
                        .any(|r| has_relative(&r.kind)),
                    crate::shift::is_volatile(e, reg),
                ),
                None => (false, false),
            };
            t.map.insert(key, t.defs.len() as u32);
            t.defs.push(NameDef {
                scope: n.scope,
                expr: expr.map(Arc::new),
                relative,
                volatile,
            });
        }
        t
    }

    /// True when the table was built from the same names as `names` (ignoring the names
    /// formulas cannot use).
    pub(crate) fn same_source(&self, names: &[DefinedName]) -> bool {
        let mut it = names.iter().filter(|n| formula_visible(n));
        self.src.iter().all(|a| it.next() == Some(a)) && it.next().is_none()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// The name `name` as seen from a formula on `sheet`: its sheet-scoped definition there,
    /// else the workbook-scoped one.
    pub(crate) fn lookup(&self, sheet: SheetId, name: &str) -> Option<u32> {
        if self.defs.is_empty() {
            return None;
        }
        let key = name_key(name);
        // Probe without cloning the key twice.
        let mut k = (Some(sheet), key);
        if let Some(&id) = self.map.get(&k) {
            return Some(id);
        }
        k.0 = None;
        self.map.get(&k).copied()
    }

    pub(crate) fn def(&self, id: u32) -> Option<&NameDef> {
        self.defs.get(id as usize)
    }

    /// The sheet a definition is evaluated on when used from `sheet`.
    pub(crate) fn eval_sheet(&self, id: u32, sheet: SheetId) -> SheetId {
        self.def(id).and_then(|d| d.scope).unwrap_or(sheet)
    }
}

/// Where an expression is evaluated: the sheet of its unqualified references and how its
/// relative references resolve. A LAMBDA remembers it, so a lambda a defined name evaluates
/// to keeps reading the name's sheet and the cell using the name when the caller invokes it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Home {
    pub sheet: SheetId,
    pub shift: (i64, i64),
    pub wrap: bool,
}

impl<'a> Ev<'a> {
    /// Where this evaluation resolves references.
    pub(crate) fn home(&self) -> Home {
        Home {
            sheet: self.sheet,
            shift: self.shift,
            wrap: self.wrap,
        }
    }

    /// An evaluation of another expression for the same formula cell at `home`, with an empty
    /// LET/LAMBDA scope; merge it back with [`Ev::absorb`].
    pub(crate) fn nested(&self, home: Home) -> Ev<'a> {
        let mut sub = Ev::new(
            self.p,
            self.host,
            self.reg,
            home.sheet,
            self.at,
            self.now,
            self.rand.fork(),
        );
        sub.cancel = self.cancel;
        sub.dynamic = self.dynamic;
        sub.explicit_ii = self.explicit_ii;
        sub.names = self.names;
        sub.tables = self.tables;
        sub.externals = self.externals;
        sub.shift = home.shift;
        sub.wrap = home.wrap;
        sub.name_chain = self.name_chain.clone();
        sub
    }

    /// Takes over what a [`Ev::nested`] evaluation learned: missing cells, volatility and the
    /// references it read (dependencies of this formula).
    pub(crate) fn absorb(&self, sub: &Ev<'_>) {
        if sub.aborted.get() {
            self.aborted.set(true);
        }
        if sub.volatile.get() {
            self.volatile.set(true);
        }
        for d in sub.deps.take() {
            self.dep(d);
        }
        for d in sub.take_coarse_deps() {
            self.coarse_dep(d);
        }
        self.cube_deps.borrow_mut().extend(sub.cube_deps.take());
    }

    /// What the defined name `name` evaluates to for this formula, None when no such name is
    /// visible from it. Evaluated in a scope of its own (see the module docs); the references
    /// it reads become dependencies of this formula.
    pub(crate) fn defined_name(&self, name: &str, sc: bool) -> Option<Bound> {
        let names = self.names?;
        let id = names.lookup(self.sheet, name)?;
        let def = names.def(id)?;
        let err = |k: ErrorKind| Some(Bound::Val(crate::eval::R::V(Value::Error(k))));
        if self.name_chain.contains(&id) {
            // Defined through itself.
            return err(ErrorKind::Name);
        }
        let Some(expr) = def.expr.clone() else {
            return err(ErrorKind::Name);
        };
        let Some(_guard) = DepthGuard::enter() else {
            return err(ErrorKind::Num);
        };
        let mut sub = self.nested(Home {
            sheet: def.scope.unwrap_or(self.sheet),
            shift: if def.relative {
                (self.at.row as i64, self.at.col as i64)
            } else {
                (0, 0)
            },
            wrap: def.relative,
        });
        sub.name_chain.push(id);
        let b = sub.eval_any(&expr, sc);
        self.absorb(&sub);
        Some(b)
    }
}

/// A reference in the definition of a defined name, or of a name it uses (transitively).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NameRef {
    /// Sheet the definition is evaluated on (references without a sheet are there).
    pub sheet: SheetId,
    pub sheet_name: Option<String>,
    /// Last sheet of a 3D reference (see [`crate::RefExpr::sheet_end`]).
    pub sheet_end: Option<String>,
    pub kind: RefKind,
    /// Has a relative axis: an offset from the cell using the name ([`wrap_kind`]).
    pub relative: bool,
}

/// What a defined name amounts to, through the names its definition uses: computed once per
/// name table (see [`name_facts`]).
pub(crate) struct NameFacts {
    /// Whether the engine can calculate it (references to missing sheets aside: they depend
    /// on the workbook and are checked by the caller against `refs`).
    pub ok: Result<(), Unsupported>,
    /// Calls a volatile function.
    pub volatile: bool,
    /// Every reference it may read, at most [`MAX_NAME_REFS`] (beyond that they are merged into
    /// one bounding range per sheet, relative axes widened to the whole grid: a superset).
    pub refs: Arc<Vec<NameRef>>,
    /// The structured references it may read, bare table names as `Table[]` (resolved by the
    /// caller for the cell using the name, against the engine's tables).
    pub tables: Arc<Vec<TableRef>>,
    /// The external links (1-based; 0 for one given by file name) it may read: the caller
    /// checks that the workbook has them.
    pub books: Arc<Vec<u32>>,
}

/// (sheet the definition is evaluated on, name id).
pub(crate) type FactsKey = (SheetId, u32);

/// Cap on the references kept per name (see [`NameFacts::refs`]).
pub(crate) const MAX_NAME_REFS: usize = 256;

/// The cells a reference of a name may read, relative axes (offsets from the using cell)
/// widened to the whole grid: (r0, c0, r1, c1).
pub(crate) fn widened(kind: &RefKind) -> (u64, u64, u64, u64) {
    let (mr, mc) = (crate::parse::MAX_ROW, crate::parse::MAX_COL);
    let span = |a: Axis, b: Axis, max: u64| {
        if a.abs && b.abs {
            (a.idx.min(b.idx), a.idx.max(b.idx))
        } else {
            (0, max)
        }
    };
    match *kind {
        RefKind::Cell { row, col } => {
            let (r0, r1) = span(row, row, mr);
            let (c0, c1) = span(col, col, mc);
            (r0, c0, r1, c1)
        }
        RefKind::Range { r0, c0, r1, c1 } => {
            let (a0, a1) = span(r0, r1, mr);
            let (b0, b1) = span(c0, c1, mc);
            (a0, b0, a1, b1)
        }
        RefKind::Cols { c0, c1 } => {
            let (b0, b1) = span(c0, c1, mc);
            (0, b0, mr, b1)
        }
        RefKind::Rows { r0, r1 } => {
            let (a0, a1) = span(r0, r1, mr);
            (a0, 0, a1, mc)
        }
    }
}

/// Merges references into one absolute bounding range per sheet (a superset).
fn collapse(refs: impl Iterator<Item = NameRef>) -> Vec<NameRef> {
    type Box4 = (u64, u64, u64, u64);
    type Key = (SheetId, Option<String>, Option<String>);
    let mut boxes: Vec<(Key, Box4)> = Vec::new();
    for r in refs {
        let w = widened(&r.kind);
        let key = (r.sheet, r.sheet_name, r.sheet_end);
        match boxes.iter_mut().find(|(k, _)| *k == key) {
            Some((_, b)) => {
                *b = (b.0.min(w.0), b.1.min(w.1), b.2.max(w.2), b.3.max(w.3));
            }
            None => boxes.push((key, w)),
        }
    }
    let abs = |idx: u64| Axis { idx, abs: true };
    boxes
        .into_iter()
        .map(
            |((sheet, sheet_name, sheet_end), (r0, c0, r1, c1))| NameRef {
                sheet,
                sheet_name,
                sheet_end,
                kind: RefKind::Range {
                    r0: abs(r0),
                    c0: abs(c0),
                    r1: abs(r1),
                    c1: abs(c1),
                },
                relative: false,
            },
        )
        .collect()
}

/// One name being explored by [`name_facts`].
struct Frame {
    key: FactsKey,
    ok: Result<(), Unsupported>,
    volatile: bool,
    refs: Vec<NameRef>,
    tables: Vec<TableRef>,
    books: Vec<u32>,
    children: Vec<FactsKey>,
    next: usize,
    /// Met a name still being explored: defined through itself.
    cycle: bool,
}

fn frame(t: &NameTable, reg: &Registry, tables: &TableReg, key: FactsKey) -> Frame {
    let (eff, id) = key;
    let mut f = Frame {
        key,
        ok: Ok(()),
        volatile: false,
        refs: Vec::new(),
        tables: Vec::new(),
        books: Vec::new(),
        children: Vec::new(),
        next: 0,
        cycle: false,
    };
    let Some(def) = t.def(id) else {
        f.ok = Err(Unsupported::DefinedName);
        return f;
    };
    let Some(e) = def.expr.as_deref() else {
        f.ok = Err(Unsupported::Syntax);
        return f;
    };
    // The names it uses are explored as children; a bare table name reads the table.
    let defined = |n: &str| {
        t.lookup(eff, n)
            .map(|_| Ok(()))
            .or_else(|| tables.lookup(n).map(|_| Ok(())))
    };
    if let Some(u) = crate::lambda::unsupported_in(e, reg, &defined) {
        f.ok = Err(u);
    }
    for tr in crate::tables::table_refs(e) {
        if tr.table.is_some() && tables.unknown(tr, eff, None) && f.ok.is_ok() {
            f.ok = Err(Unsupported::Table);
        }
        if !f.tables.contains(tr) {
            f.tables.push(tr.clone());
        }
    }
    for x in crate::external::external_refs(e) {
        let n = match x.book {
            crate::ExtBook::Index(n) => n,
            crate::ExtBook::File { .. } => 0,
        };
        if !f.books.contains(&n) {
            f.books.push(n);
        }
    }
    f.volatile = def.volatile;
    f.refs = crate::shift::precedents(e)
        .into_iter()
        .map(|r| NameRef {
            sheet: eff,
            relative: has_relative(&r.kind),
            sheet_name: r.sheet,
            sheet_end: r.sheet_end,
            kind: r.kind,
        })
        .collect();
    let mut used = Vec::new();
    crate::lambda::names_in(e, reg, &mut used);
    for n in used {
        if let Some(cid) = t.lookup(eff, n) {
            let c = (t.eval_sheet(cid, eff), cid);
            if !f.children.contains(&c) {
                f.children.push(c);
            }
        } else if tables.lookup(n).is_some() {
            let tr = TableRef::bare(n);
            if !f.tables.contains(&tr) {
                f.tables.push(tr);
            }
        }
    }
    f
}

/// The facts of the name `root`, memoised in `memo` (which must be cleared when the table
/// changes). An explicit-stack depth-first search, so any depth of names defined through
/// names is fine; the result of a name does not depend on the order names are asked for: a
/// name that reaches a name defined through itself is [`Unsupported::DefinedName`].
pub(crate) fn name_facts(
    t: &NameTable,
    reg: &Registry,
    tables: &TableReg,
    memo: &mut FxHashMap<FactsKey, Arc<NameFacts>>,
    root: FactsKey,
) -> Arc<NameFacts> {
    if let Some(f) = memo.get(&root) {
        return f.clone();
    }
    let mut active: rustc_hash::FxHashSet<FactsKey> = rustc_hash::FxHashSet::default();
    active.insert(root);
    let mut stack = vec![frame(t, reg, tables, root)];
    while let Some(top) = stack.last_mut() {
        if let Some(&c) = top.children.get(top.next) {
            top.next += 1;
            if memo.contains_key(&c) {
                continue;
            }
            if active.contains(&c) {
                top.cycle = true;
                continue;
            }
            active.insert(c);
            stack.push(frame(t, reg, tables, c));
            continue;
        }
        let Some(f) = stack.pop() else { break };
        active.remove(&f.key);
        let mut ok = f.ok;
        let mut volatile = f.volatile;
        let mut cycle = f.cycle;
        let mut kids: Vec<Arc<Vec<NameRef>>> = Vec::new();
        let mut trefs = f.tables;
        let mut books = f.books;
        for c in &f.children {
            match memo.get(c) {
                Some(cf) => {
                    for b in cf.books.iter() {
                        if !books.contains(b) {
                            books.push(*b);
                        }
                    }
                    for tr in cf.tables.iter() {
                        if !trefs.contains(tr) {
                            trefs.push(tr.clone());
                        }
                    }
                    if ok.is_ok() {
                        ok = cf.ok;
                    }
                    volatile |= cf.volatile;
                    if !cf.refs.is_empty() && !kids.iter().any(|k| Arc::ptr_eq(k, &cf.refs)) {
                        kids.push(cf.refs.clone());
                    }
                }
                // Still being explored: a cycle through it.
                None => cycle = true,
            }
        }
        if cycle && ok.is_ok() {
            ok = Err(Unsupported::DefinedName);
        }
        let refs = if f.refs.is_empty() && kids.len() <= 1 {
            // Chains of names share their references.
            kids.pop().unwrap_or_default()
        } else {
            let mut set: rustc_hash::FxHashSet<NameRef> = f.refs.into_iter().collect();
            for k in &kids {
                set.extend(k.iter().cloned());
            }
            let v: Vec<NameRef> = if set.len() > MAX_NAME_REFS {
                collapse(set.into_iter())
            } else {
                set.into_iter().collect()
            };
            Arc::new(v)
        };
        memo.insert(
            f.key,
            Arc::new(NameFacts {
                ok,
                volatile,
                refs,
                tables: Arc::new(trefs),
                books: Arc::new(books),
            }),
        );
    }
    memo.get(&root).cloned().unwrap_or_else(|| {
        Arc::new(NameFacts {
            ok: Err(Unsupported::DefinedName),
            volatile: false,
            refs: Arc::default(),
            tables: Arc::default(),
            books: Arc::default(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ax(idx: u64, abs: bool) -> Axis {
        Axis { idx, abs }
    }

    #[test]
    fn relative_axes_wrap_like_excel() {
        let n = MAX_ROWS_XLSX;
        let m = crate::parse::MAX_ROW;
        // A1 used in row 5 is row 5; the last row of the grid used in row 5 is row 4.
        assert_eq!(wrap_axis(ax(0, false), 4, n, m).idx, 4);
        assert_eq!(wrap_axis(ax(n - 1, false), 4, n, m).idx, 3);
        assert_eq!(wrap_axis(ax(n - 1, false), 0, n, m).idx, n - 1);
        // Absolute axes never move.
        assert_eq!(wrap_axis(ax(7, true), 100, n, m), ax(7, true));
        // Beyond Excel's grid: the upper half reads as a negative offset.
        assert_eq!(wrap_axis(ax(n - 1, false), 2 * n, n, m).idx, 2 * n - 1);
        assert_eq!(wrap_axis(ax(2, false), 2 * n, n, m).idx, 2 * n + 2);
        // Columns: XFD1 used in B1 is A1.
        let k = wrap_kind(
            &RefKind::Cell {
                row: ax(0, false),
                col: ax(16_383, false),
            },
            CellRef { row: 0, col: 1 },
        );
        assert_eq!(
            k,
            RefKind::Cell {
                row: ax(0, false),
                col: ax(0, false)
            }
        );
    }

    #[test]
    fn table_lookup_is_scoped_and_case_insensitive() {
        let reg = Registry::default();
        let dn = |name: &str, refers_to: &str, scope: Option<u32>| DefinedName {
            name: name.into(),
            refers_to: refers_to.into(),
            scope: scope.map(SheetId),
            hidden: false,
        };
        let t = NameTable::new(
            &[
                dn("Rate", "=0.5", None),
                dn("rate", "0.25", Some(1)),
                dn("RATE", "9", None),
                dn("", "1", None),
                dn("Ext", "[1]Sheet1!$A$1", None),
                dn("Rel", "Sheet1!A1", None),
            ],
            &reg,
        );
        let g = t.lookup(SheetId(0), "rAtE").unwrap();
        let l = t.lookup(SheetId(1), "Rate").unwrap();
        assert_ne!(g, l);
        assert_eq!(t.def(g).unwrap().expr.as_deref(), Some(&Expr::Num(0.5)));
        assert_eq!(t.def(l).unwrap().scope, Some(SheetId(1)));
        assert_eq!(t.eval_sheet(l, SheetId(0)), SheetId(1));
        assert_eq!(t.eval_sheet(g, SheetId(3)), SheetId(3));
        // A name defined as an external reference parses (it reads the link's cache).
        assert!(t
            .def(t.lookup(SheetId(0), "ext").unwrap())
            .unwrap()
            .expr
            .is_some());
        assert!(
            t.def(t.lookup(SheetId(0), "rel").unwrap())
                .unwrap()
                .relative
        );
        assert!(!t.def(g).unwrap().relative);
        assert_eq!(t.lookup(SheetId(0), "nope"), None);
        assert!(t.same_source(&t.src.clone()));
    }
}
