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
use crate::{Axis, Expr, ParseCtx, RefKind};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{CellRef, DefinedName, ErrorKind, Registry, SheetId, Value, MAX_ROWS_XLSX};

/// One defined name.
pub(crate) struct NameDef {
    /// Sheet of a sheet-scoped name.
    pub scope: Option<SheetId>,
    /// The parsed definition; None when it does not parse (external or structured references).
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
    /// Builds the table of `names`. Names without a name are ignored; of names defined twice
    /// in the same scope (case-insensitively) the first wins.
    pub(crate) fn new(names: &[DefinedName], reg: &Registry) -> NameTable {
        let mut t = NameTable {
            src: names.to_vec(),
            ..NameTable::default()
        };
        for n in names {
            if n.name.is_empty() {
                continue;
            }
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

    /// True when the table was built from exactly `names`.
    pub(crate) fn same_source(&self, names: &[DefinedName]) -> bool {
        self.src == names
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

impl Ev<'_> {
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
        let mut sub = Ev::new(
            self.p,
            self.host,
            self.reg,
            def.scope.unwrap_or(self.sheet),
            self.at,
            self.now,
            self.rand.fork(),
        );
        sub.cancel = self.cancel;
        sub.dynamic = self.dynamic;
        sub.names = self.names;
        if def.relative {
            sub.shift = (self.at.row as i64, self.at.col as i64);
            sub.wrap = true;
        }
        sub.name_chain = self.name_chain.clone();
        sub.name_chain.push(id);
        let b = sub.eval_any(&expr, sc);
        if sub.aborted.get() {
            self.aborted.set(true);
        }
        if sub.volatile.get() {
            self.volatile.set(true);
        }
        for d in sub.deps.take() {
            self.dep(d);
        }
        Some(b)
    }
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
        assert!(t
            .def(t.lookup(SheetId(0), "ext").unwrap())
            .unwrap()
            .expr
            .is_none());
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
