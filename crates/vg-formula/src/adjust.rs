//! Reference rewriting for structural edits (insert/delete rows/columns) and cut-paste moves,
//! following Excel's rules. Parses with [`parse`], rewrites the [`Expr`] tree and prints it back
//! with [`print`]; formulas whose references are not affected are reported as unchanged so callers
//! keep the original spelling and spacing.
use crate::{parse, print, Axis, Expr, ParseCtx, ParseError, RefExpr, RefKind};
use vg_core::{CellRange, CellRef, Col, ErrorKind, Row, SheetId};

/// A structural change on one sheet (the "target" sheet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefEdit {
    /// `n` rows inserted before row `at`.
    InsertRows { at: Row, n: u64 },
    /// Rows `at..at + n` deleted.
    DeleteRows { at: Row, n: u64 },
    /// `n` columns inserted before column `at`.
    InsertCols { at: Col, n: u32 },
    /// Columns `at..at + n` deleted.
    DeleteCols { at: Col, n: u32 },
    /// Cut-paste of `from` so that its top-left lands on `to` (same sheet).
    Move { from: CellRange, to: CellRef },
}

/// Rewrites `src` (formula text WITHOUT the leading '=') for `edit`, a structural change on the
/// sheet `target`. The formula lives on `ctx.sheet`. Returns `Ok(None)` when no reference changes
/// (callers keep the original text), `Ok(Some(text))` otherwise. References that Excel
/// invalidates become `#REF!`.
pub fn adjust_refs(
    src: &str,
    ctx: &ParseCtx,
    target: SheetId,
    edit: &RefEdit,
) -> Result<Option<String>, ParseError> {
    adjust(src, ctx, target, edit, false)
}

/// [`adjust_refs`] for the definition of a defined name. Its relative references are offsets
/// from the cell using the name (stored relative to A1, wrapping around the grid), not
/// positions: as in Excel, only absolute (`$`) axes follow the edit, relative axes keep their
/// meaning unchanged (and so never become `#REF!`). In a mixed reference only the `$` axis
/// moves.
pub fn adjust_name_refs(
    src: &str,
    ctx: &ParseCtx,
    target: SheetId,
    edit: &RefEdit,
) -> Result<Option<String>, ParseError> {
    adjust(src, ctx, target, edit, true)
}

fn adjust(
    src: &str,
    ctx: &ParseCtx,
    target: SheetId,
    edit: &RefEdit,
    abs_only: bool,
) -> Result<Option<String>, ParseError> {
    let e = parse(src, ctx)?;
    let t = Target { ctx, target };
    let mut changed = false;
    let mut f = |r: &RefExpr| match t.targets(r) {
        true => adjust_kind(&r.kind, edit, abs_only),
        false => Adjusted::Same,
    };
    let out = walk(&e, &mut f, &mut changed);
    Ok(changed.then(|| print(&out)))
}

/// Rewrites `src` (without the leading '=') for a grid whose last row is `max_row` (0-based),
/// smaller than the one formulas may use here: a range reaching past it ends there, a cell or a
/// range past it becomes `#REF!`. `Ok(None)` when every reference fits.
pub fn clamp_rows(src: &str, ctx: &ParseCtx, max_row: Row) -> Result<Option<String>, ParseError> {
    let e = parse(src, ctx)?;
    let clamp = |lo, hi| match (lo > max_row, hi > max_row) {
        (true, _) => Span::Gone,
        (_, true) => Span::To(lo, max_row),
        _ => Span::Same,
    };
    let mut f = |r: &RefExpr| {
        let kind = match r.kind {
            RefKind::Cell { row, .. } if row.idx > max_row => return Adjusted::Invalid,
            RefKind::Range { r0, c0, r1, c1 } => axis_pair(r0, r1, clamp)
                .map(|o| o.map(|(r0, r1)| RefKind::Range { r0, c0, r1, c1 })),
            RefKind::Rows { r0, r1 } => {
                axis_pair(r0, r1, clamp).map(|o| o.map(|(r0, r1)| RefKind::Rows { r0, r1 }))
            }
            _ => return Adjusted::Same,
        };
        match kind {
            None => Adjusted::Invalid,
            Some(None) => Adjusted::Same,
            Some(Some(k)) => Adjusted::To(k),
        }
    };
    let mut changed = false;
    let out = walk(&e, &mut f, &mut changed);
    Ok(changed.then(|| print(&out)))
}

/// Which references point at the edited sheet.
struct Target<'a> {
    ctx: &'a ParseCtx,
    target: SheetId,
}

impl Target<'_> {
    /// Whether the edit moves the cells `r` refers to. A 3D reference names the same cells on
    /// every sheet of its span, so an edit of one of them leaves it unchanged (Excel keeps
    /// `SUM(Sheet1:Sheet3!A5)` when rows are inserted on Sheet2 alone; the readers are
    /// recalculated instead), unless its span is that one sheet.
    fn targets(&self, r: &RefExpr) -> bool {
        let is_target = |name: &str| {
            self.ctx
                .sheet_names
                .get(self.target.0 as usize)
                .is_some_and(|t| t.eq_ignore_ascii_case(name))
        };
        match (&r.sheet, &r.sheet_end) {
            (None, _) => self.ctx.sheet == self.target,
            (Some(name), None) => is_target(name),
            (Some(a), Some(b)) => is_target(a) && is_target(b),
        }
    }
}

fn walk(e: &Expr, f: &mut dyn FnMut(&RefExpr) -> Adjusted, changed: &mut bool) -> Expr {
    match e {
        Expr::Ref(r) => match f(r) {
            Adjusted::Same => e.clone(),
            Adjusted::To(kind) => {
                *changed = true;
                Expr::Ref(r.with_kind(kind))
            }
            Adjusted::Invalid => {
                *changed = true;
                Expr::Err(ErrorKind::Ref)
            }
        },
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(walk(x, f, changed))),
        Expr::Percent(x) => Expr::Percent(Box::new(walk(x, f, changed))),
        Expr::Binary(op, a, b) => Expr::Binary(
            *op,
            Box::new(walk(a, f, changed)),
            Box::new(walk(b, f, changed)),
        ),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(|a| walk(a, f, changed)).collect(),
        },
        Expr::Array(rows) => Expr::Array(
            rows.iter()
                .map(|r| r.iter().map(|x| walk(x, f, changed)).collect())
                .collect(),
        ),
        Expr::Invoke(g, args) => Expr::Invoke(
            Box::new(walk(g, f, changed)),
            args.iter().map(|a| walk(a, f, changed)).collect(),
        ),
        other => other.clone(),
    }
}

enum Adjusted {
    Same,
    To(RefKind),
    Invalid,
}

/// Result of moving one span `lo..=hi` along an axis.
enum Span {
    Same,
    To(u64, u64),
    Gone,
}

fn insert_span(lo: u64, hi: u64, at: u64, n: u64, max: u64) -> Span {
    let f = |x: u64| if x >= at { x.checked_add(n) } else { Some(x) };
    match (f(lo), f(hi)) {
        (Some(a), Some(b)) if (a, b) == (lo, hi) => Span::Same,
        (Some(a), Some(b)) if b <= max => Span::To(a, b),
        // Pushed off the grid.
        _ => Span::Gone,
    }
}

fn delete_span(lo: u64, hi: u64, at: u64, n: u64) -> Span {
    let end = at + n - 1; // last deleted index
    if lo >= at && hi <= end {
        return Span::Gone;
    }
    let a = if lo < at {
        lo
    } else if lo <= end {
        at
    } else {
        lo - n
    };
    let b = if hi < at {
        hi
    } else if hi <= end {
        at - 1
    } else {
        hi - n
    };
    if (a, b) == (lo, hi) {
        Span::Same
    } else {
        Span::To(a, b)
    }
}

/// Applies an axis edit to the (lo, hi) axes of a reference, keeping `$` markers and order.
/// [`axis_pair`] moving only absolute axes: two relative axes stay, and of a mixed pair only
/// the absolute one moves (as a single position; deleted => `#REF!`).
fn abs_axis_pair(a: Axis, b: Axis, f: impl Fn(u64, u64) -> Span) -> Option<Option<(Axis, Axis)>> {
    match (a.abs, b.abs) {
        (true, true) => axis_pair(a, b, f),
        (false, false) => Some(None),
        (true, false) => Some(axis_pair(a, a, f)?.map(|(x, _)| (x, b))),
        (false, true) => Some(axis_pair(b, b, f)?.map(|(x, _)| (a, x))),
    }
}

fn axis_pair(a: Axis, b: Axis, f: impl Fn(u64, u64) -> Span) -> Option<Option<(Axis, Axis)>> {
    let (lo, hi) = (a.idx.min(b.idx), a.idx.max(b.idx));
    match f(lo, hi) {
        Span::Same => Some(None),
        Span::Gone => None,
        Span::To(nlo, nhi) => {
            let (na, nb) = if a.idx <= b.idx {
                (nlo, nhi)
            } else {
                (nhi, nlo)
            };
            Some(Some((
                Axis {
                    idx: na,
                    abs: a.abs,
                },
                Axis {
                    idx: nb,
                    abs: b.abs,
                },
            )))
        }
    }
}

const MAX_ROW: u64 = crate::MAX_ROW;
const MAX_COL: u64 = crate::MAX_COL;

/// Row or column edit expressed on one axis.
#[derive(Copy, Clone)]
enum AxisEdit {
    Insert(u64, u64),
    Delete(u64, u64),
}

impl AxisEdit {
    fn apply(self, lo: u64, hi: u64, max: u64) -> Span {
        match self {
            AxisEdit::Insert(at, n) => insert_span(lo, hi, at, n, max),
            AxisEdit::Delete(at, n) => delete_span(lo, hi, at, n),
        }
    }
}

fn adjust_kind(k: &RefKind, edit: &RefEdit, abs_only: bool) -> Adjusted {
    let (rows, ax) = match *edit {
        RefEdit::InsertRows { at, n } => (true, AxisEdit::Insert(at, n)),
        RefEdit::DeleteRows { at, n } => (true, AxisEdit::Delete(at, n)),
        RefEdit::InsertCols { at, n } => (false, AxisEdit::Insert(at as u64, n as u64)),
        RefEdit::DeleteCols { at, n } => (false, AxisEdit::Delete(at as u64, n as u64)),
        RefEdit::Move { from, to } => return adjust_move(k, from, to),
    };
    if matches!(ax, AxisEdit::Insert(_, 0) | AxisEdit::Delete(_, 0)) {
        return Adjusted::Same;
    }
    let max = if rows { MAX_ROW } else { MAX_COL };
    let pair = |a: Axis, b: Axis| {
        let f = |lo, hi| ax.apply(lo, hi, max);
        if abs_only {
            abs_axis_pair(a, b, f)
        } else {
            axis_pair(a, b, f)
        }
    };
    let res = match k {
        RefKind::Cell { row, col } => {
            let (a, b) = if rows { (*row, *row) } else { (*col, *col) };
            pair(a, b).map(|o| {
                o.map(|(x, _)| {
                    if rows {
                        RefKind::Cell { row: x, col: *col }
                    } else {
                        RefKind::Cell { row: *row, col: x }
                    }
                })
            })
        }
        RefKind::Range { r0, c0, r1, c1 } => {
            if rows {
                pair(*r0, *r1).map(|o| {
                    o.map(|(a, b)| RefKind::Range {
                        r0: a,
                        c0: *c0,
                        r1: b,
                        c1: *c1,
                    })
                })
            } else {
                pair(*c0, *c1).map(|o| {
                    o.map(|(a, b)| RefKind::Range {
                        r0: *r0,
                        c0: a,
                        r1: *r1,
                        c1: b,
                    })
                })
            }
        }
        RefKind::Rows { r0, r1 } if rows => {
            pair(*r0, *r1).map(|o| o.map(|(a, b)| RefKind::Rows { r0: a, r1: b }))
        }
        RefKind::Cols { c0, c1 } if !rows => {
            pair(*c0, *c1).map(|o| o.map(|(a, b)| RefKind::Cols { c0: a, c1: b }))
        }
        // Whole columns are not affected by row edits (and vice versa).
        RefKind::Rows { .. } | RefKind::Cols { .. } => Some(None),
    };
    match res {
        None => Adjusted::Invalid,
        Some(None) => Adjusted::Same,
        Some(Some(k)) => Adjusted::To(k),
    }
}

fn bounds(k: &RefKind) -> Option<CellRange> {
    match k {
        RefKind::Cell { row, col } => Some(CellRange {
            r0: row.idx,
            c0: col.idx as Col,
            r1: row.idx,
            c1: col.idx as Col,
        }),
        RefKind::Range { r0, c0, r1, c1 } => Some(CellRange {
            r0: r0.idx.min(r1.idx),
            c0: c0.idx.min(c1.idx) as Col,
            r1: r0.idx.max(r1.idx),
            c1: c0.idx.max(c1.idx) as Col,
        }),
        RefKind::Rows { .. } | RefKind::Cols { .. } => None,
    }
}

fn inside(inner: &CellRange, outer: &CellRange) -> bool {
    inner.r0 >= outer.r0 && inner.r1 <= outer.r1 && inner.c0 >= outer.c0 && inner.c1 <= outer.c1
}

fn overlaps(a: &CellRange, b: &CellRange) -> bool {
    a.r0 <= b.r1 && b.r0 <= a.r1 && a.c0 <= b.c1 && b.c0 <= a.c1
}

/// Excel cut-paste: references entirely inside the cut range follow it; references to cells
/// that the paste overwrote (and that were not part of the cut) become #REF!.
fn adjust_move(k: &RefKind, from: CellRange, to: CellRef) -> Adjusted {
    let Some(b) = bounds(k) else {
        return Adjusted::Same;
    };
    let dr = to.row as i128 - from.r0 as i128;
    let dc = to.col as i128 - from.c0 as i128;
    if dr == 0 && dc == 0 {
        return Adjusted::Same;
    }
    let dest = CellRange {
        r0: to.row,
        c0: to.col,
        r1: (to.row as i128 + from.rows() as i128 - 1) as u64,
        c1: (to.col as i128 + from.cols() as i128 - 1) as Col,
    };
    if inside(&b, &from) {
        let mv = |a: Axis, d: i128, max: u64| -> Option<Axis> {
            let v = a.idx as i128 + d;
            (v >= 0 && v <= max as i128).then_some(Axis {
                idx: v as u64,
                abs: a.abs,
            })
        };
        let k2 = match k {
            RefKind::Cell { row, col } => match (mv(*row, dr, MAX_ROW), mv(*col, dc, MAX_COL)) {
                (Some(row), Some(col)) => RefKind::Cell { row, col },
                _ => return Adjusted::Invalid,
            },
            RefKind::Range { r0, c0, r1, c1 } => match (
                mv(*r0, dr, MAX_ROW),
                mv(*c0, dc, MAX_COL),
                mv(*r1, dr, MAX_ROW),
                mv(*c1, dc, MAX_COL),
            ) {
                (Some(r0), Some(c0), Some(r1), Some(c1)) => RefKind::Range { r0, c0, r1, c1 },
                _ => return Adjusted::Invalid,
            },
            _ => return Adjusted::Same,
        };
        return Adjusted::To(k2);
    }
    // A single cell overwritten by the paste is lost; so is a range lying wholly in the
    // overwritten area. Ranges that only partly overlap keep their address (as in Excel).
    if inside(&b, &dest) && !overlaps(&b, &from) {
        return Adjusted::Invalid;
    }
    Adjusted::Same
}

/// A table column renamed (`to` = its new name) or deleted (`to` = None).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnEdit {
    pub table: String,
    pub column: String,
    pub to: Option<String>,
}

/// Rewrites the structured references of `src` (formula text without '=') for renamed and
/// deleted table columns, as Excel does: a reference to a renamed column names the new one, a
/// reference with a deleted column (either end of a column range) becomes `#REF!`.
/// Unqualified references (`[Col]`, `[@Col]`) are to `home`, the table holding the formula's
/// cell. `Ok(None)` when nothing changes (callers keep the original text).
pub fn adjust_table_columns(
    src: &str,
    ctx: &ParseCtx,
    home: Option<&str>,
    edits: &[ColumnEdit],
) -> Result<Option<String>, ParseError> {
    if edits.is_empty() || !src.contains('[') {
        return Ok(None);
    }
    let e = parse(src, ctx)?;
    let mut changed = false;
    let out = map_tables(&e, &mut |t| {
        let table = t.table.as_deref().or(home)?;
        let (a, b) = t.cols.as_ref()?;
        let find = |c: &str| {
            edits.iter().find(|x| {
                crate::names::name_key(&x.table) == crate::names::name_key(table)
                    && crate::names::name_key(&x.column) == crate::names::name_key(c)
            })
        };
        let (ea, eb) = (find(a), find(b));
        if ea.is_none() && eb.is_none() {
            return None;
        }
        changed = true;
        let new = |c: &str, e: Option<&ColumnEdit>| match e {
            None => Some(c.to_string()),
            Some(e) => e.to.clone(),
        };
        let (Some(na), Some(nb)) = (new(a, ea), new(b, eb)) else {
            return Some(Expr::Err(ErrorKind::Ref));
        };
        let mut t2 = t.clone();
        t2.cols = Some((na, nb));
        t2.text = t2.render();
        Some(Expr::Table(Box::new(t2)))
    });
    Ok(changed.then(|| print(&out)))
}

/// The edits that bring formula text up to date with `tables` (see
/// [`vg_core::ListColumn::aliases`] and [`vg_core::ListObject::removed_columns`]): every
/// earlier name of a column becomes its current name, and every deleted column that no column
/// is named like now becomes `#REF!`. For [`adjust_table_columns`].
pub fn column_edits(tables: &[vg_core::ListObject]) -> Vec<ColumnEdit> {
    let mut out = Vec::new();
    for t in tables {
        for c in &t.columns {
            for a in &c.aliases {
                out.push(ColumnEdit {
                    table: t.name.clone(),
                    column: a.clone(),
                    to: Some(c.name.clone()),
                });
            }
        }
        for r in &t.removed_columns {
            let key = crate::names::name_key(r);
            let current = t
                .columns
                .iter()
                .any(|c| crate::names::name_key(&c.name) == key);
            if !current {
                out.push(ColumnEdit {
                    table: t.name.clone(),
                    column: r.clone(),
                    to: None,
                });
            }
        }
    }
    out
}

/// `e` with every structured reference `f` returns a replacement for replaced.
fn map_tables(e: &Expr, f: &mut dyn FnMut(&crate::TableRef) -> Option<Expr>) -> Expr {
    match e {
        Expr::Table(t) => f(t).unwrap_or_else(|| e.clone()),
        Expr::Unary(op, x) => Expr::Unary(*op, Box::new(map_tables(x, f))),
        Expr::Percent(x) => Expr::Percent(Box::new(map_tables(x, f))),
        Expr::Binary(op, a, b) => {
            Expr::Binary(*op, Box::new(map_tables(a, f)), Box::new(map_tables(b, f)))
        }
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(|a| map_tables(a, f)).collect(),
        },
        Expr::Array(rows) => Expr::Array(
            rows.iter()
                .map(|r| r.iter().map(|x| map_tables(x, f)).collect())
                .collect(),
        ),
        Expr::Invoke(g, args) => Expr::Invoke(
            Box::new(map_tables(g, f)),
            args.iter().map(|a| map_tables(a, f)).collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_clamped_to_a_smaller_grid() {
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: vec!["S".into()],
        };
        for (src, want) in [
            ("SUM(B1:B1048576)", None),
            ("SUM(B2:B1048577)", Some("SUM(B2:B1048576)")),
            ("SUM(S!$B$1048577:B2)", Some("SUM(S!$B$1048576:B2)")),
            ("SUM(5:1048577)", Some("SUM(5:1048576)")),
            ("B1048577+A1048576", Some("#REF!+A1048576")),
            ("SUM(B1048577:B1048580)", Some("SUM(#REF!)")),
            ("SUM(B:B)", None),
        ] {
            assert_eq!(
                clamp_rows(src, &ctx, 1_048_575).unwrap().as_deref(),
                want,
                "{src}"
            );
        }
    }
    use proptest::prelude::*;

    fn names() -> Vec<String> {
        vec!["Sheet1".into(), "Other Sheet".into()]
    }

    fn adj(src: &str, edit: RefEdit) -> String {
        adj_on(src, 0, 0, edit)
    }

    fn adj_on(src: &str, formula_sheet: u32, target: u32, edit: RefEdit) -> String {
        let ctx = ParseCtx {
            sheet: SheetId(formula_sheet),
            sheet_names: names(),
        };
        adjust_refs(src, &ctx, SheetId(target), &edit)
            .unwrap()
            .unwrap_or_else(|| src.to_string())
    }

    const INS_R3: RefEdit = RefEdit::InsertRows { at: 2, n: 2 }; // before row 3
    const DEL_R3_4: RefEdit = RefEdit::DeleteRows { at: 2, n: 2 }; // rows 3:4

    #[test]
    fn insert_rows_moves_refs_at_or_below() {
        assert_eq!(adj("A1+A2", INS_R3), "A1+A2");
        assert_eq!(adj("A3", INS_R3), "A5");
        assert_eq!(adj("$A$3*2", INS_R3), "$A$5*2");
        assert_eq!(adj("SUM(A1:A10)", INS_R3), "SUM(A1:A12)");
        assert_eq!(adj("SUM(A3:B4)", INS_R3), "SUM(A5:B6)");
        assert_eq!(adj("SUM(A:A)", INS_R3), "SUM(A:A)");
        assert_eq!(adj("SUM(2:5)", INS_R3), "SUM(2:7)");
    }

    #[test]
    fn unchanged_formulas_keep_their_spelling() {
        let ctx = ParseCtx {
            sheet: SheetId(0),
            sheet_names: names(),
        };
        assert_eq!(
            adjust_refs("sum( A1 , 2 )", &ctx, SheetId(0), &INS_R3).unwrap(),
            None
        );
    }

    #[test]
    fn delete_rows_gives_ref_errors_like_excel() {
        assert_eq!(adj("A3", DEL_R3_4), "#REF!");
        assert_eq!(adj("A4+1", DEL_R3_4), "#REF!+1");
        assert_eq!(adj("A5", DEL_R3_4), "A3");
        assert_eq!(adj("A2", DEL_R3_4), "A2");
        assert_eq!(adj("SUM(A1:A10)", DEL_R3_4), "SUM(A1:A8)");
        assert_eq!(adj("SUM(A3:A4)", DEL_R3_4), "SUM(#REF!)");
        assert_eq!(adj("SUM(A4:A6)", DEL_R3_4), "SUM(A3:A4)");
        assert_eq!(adj("SUM(A1:A3)", DEL_R3_4), "SUM(A1:A2)");
        assert_eq!(adj("SUM(3:4)", DEL_R3_4), "SUM(#REF!)");
        assert_eq!(adj("SUM(B:B)", DEL_R3_4), "SUM(B:B)");
    }

    #[test]
    fn references_inside_invoked_lambdas_move() {
        assert_eq!(adj("LAMBDA(x,x+A3)(A4)", INS_R3), "LAMBDA(x,x+A5)(A6)");
    }

    #[test]
    fn column_edits() {
        let ins = RefEdit::InsertCols { at: 1, n: 1 }; // before B
        assert_eq!(adj("A1+B1+C1", ins.clone()), "A1+C1+D1");
        assert_eq!(adj("SUM(A1:C1)", ins.clone()), "SUM(A1:D1)");
        assert_eq!(adj("SUM(B:C)", ins.clone()), "SUM(C:D)");
        assert_eq!(adj("SUM(1:1)", ins), "SUM(1:1)");
        let del = RefEdit::DeleteCols { at: 1, n: 1 }; // B
        assert_eq!(adj("A1+B1+C1", del.clone()), "A1+#REF!+B1");
        assert_eq!(adj("SUM(A1:C1)", del.clone()), "SUM(A1:B1)");
        assert_eq!(adj("SUM(B:B)", del), "SUM(#REF!)");
    }

    #[test]
    fn insert_off_the_grid_is_ref() {
        let e = RefEdit::InsertCols { at: 0, n: 1 };
        assert_eq!(adj("XFD1", e), "#REF!");
    }

    #[test]
    fn other_sheets_are_respected() {
        // Formula on Sheet1 pointing at 'Other Sheet', edit on 'Other Sheet'.
        assert_eq!(
            adj_on("'Other Sheet'!A3+A3", 0, 1, INS_R3),
            "'Other Sheet'!A5+A3"
        );
        // Formula on 'Other Sheet' itself, edit on Sheet1.
        assert_eq!(adj_on("A3+Sheet1!A3", 1, 0, INS_R3), "A3+Sheet1!A5");
    }

    #[test]
    fn move_follows_cut_cells_and_kills_overwritten_ones() {
        let mv = RefEdit::Move {
            from: CellRange {
                r0: 0,
                c0: 0,
                r1: 1,
                c1: 0,
            }, // A1:A2
            to: CellRef { row: 0, col: 2 }, // C1
        };
        assert_eq!(adj("A1+A2", mv.clone()), "C1+C2");
        assert_eq!(adj("SUM(A1:A2)", mv.clone()), "SUM(C1:C2)");
        assert_eq!(adj("SUM(A1:A3)", mv.clone()), "SUM(A1:A3)");
        assert_eq!(adj("C2", mv.clone()), "#REF!");
        assert_eq!(adj("D2", mv), "D2");
    }

    proptest! {
        /// Inserting then deleting the same rows restores every reference that was not
        /// invalidated.
        #[test]
        fn insert_then_delete_round_trips(r in 0u64..50, c in 0u64..20, at in 0u64..60, n in 1u64..5) {
            let f = format!("{}{}", vg_core::col_name(c as Col), r + 1);
            let ins = adj(&f, RefEdit::InsertRows { at, n });
            let back = adj(&ins, RefEdit::DeleteRows { at, n });
            prop_assert_eq!(back, f);
        }

        /// A cell reference to a deleted row is #REF!; otherwise it moves by the right amount.
        #[test]
        fn delete_matches_naive_model(r in 0u64..50, at in 0u64..60, n in 1u64..5) {
            let f = format!("A{}", r + 1);
            let got = adj(&f, RefEdit::DeleteRows { at, n });
            let want = if r >= at && r < at + n {
                "#REF!".to_string()
            } else if r >= at + n {
                format!("A{}", r - n + 1)
            } else {
                f.clone()
            };
            prop_assert_eq!(got, want);
        }
    }
}
