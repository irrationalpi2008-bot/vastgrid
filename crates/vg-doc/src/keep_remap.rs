//! Moves the comments (legacy and threaded), conditional formats, data validations (the extended,
//! x14, ones too) and hyperlinks an opened XLSX carries over (`vg_xlsx::KeptParts`) to follow rows
//! and columns that were inserted or deleted, and comments to follow the rows of a sorted or
//! filtered view that is exported.
//!
//! Their addresses are file coordinates; the overlay's axis maps say where each file row and
//! column is now ([`crate::overlay::AxisMap::inverse`]). A range grows when rows are inserted
//! inside it, shrinks when some of its rows are deleted and goes when all of them are, like in
//! Excel. Rows use `Overlay::file_rows`, an open-ended map that records every row edit, also those
//! past the file's last row, so a validation over `A2:A1000` of a 20-row sheet follows an insert at
//! row 5 or at row 500.
//!
//! Formulas may name other sheets, so a [`SheetRemap`] works against the maps of the whole
//! workbook ([`BookRemap`]): each reference moves with the sheet it points at, and is printed with
//! the name that sheet has in the saved file.
use crate::overlay::Inverse;
use crate::shared::Sheet;
use crate::SaveScope;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{RowMap, SheetId, MAX_COLS_XLSX, MAX_ROWS_XLSX};
use vg_formula::{Axis, Expr, ParseCtx, RefExpr, RefKind};
use vg_xlsx::{AxisRemap, FormulaEdit, KeptParts};

/// Where the rows and columns of one sheet's file went (both axes open-ended, so edits past the
/// file's last row count too).
#[derive(Default)]
pub(crate) struct SheetMoves {
    rows: Option<Inverse>,
    cols: Option<Inverse>,
    /// The sheet is written in the order of this view, taken over that many rows.
    view: Option<(RowMap, u64)>,
    /// The sheet of the file it was duplicated from.
    origin: Option<usize>,
}

/// What the opened file `book` has besides cells, by `SheetId`: sheets duplicated since have a
/// copy of what the file has on the sheet they were made from.
pub(crate) fn kept_of(book: &vg_xlsx::XlsxBook, sheets: &[Arc<Sheet>]) -> Arc<KeptParts> {
    let kept = book.kept_parts();
    let copies: Vec<(usize, usize)> = sheets
        .iter()
        .filter_map(|s| {
            let from = s.state.read().ok()?.origin?;
            Some((from.0 as usize, s.id.0 as usize))
        })
        .collect();
    if copies.is_empty() {
        return kept;
    }
    Arc::new(kept.with_copies(copies))
}

impl SheetMoves {
    /// The moves of a sheet in state `st`, saved with `scope`.
    pub(crate) fn of(st: &crate::shared::SheetState, scope: SaveScope) -> SheetMoves {
        let o = &st.data.overlay;
        let edited = o.structurally_edited();
        SheetMoves {
            rows: o.file_rows.as_ref().filter(|_| edited).map(|m| m.inverse()),
            cols: o.cols_map.as_ref().filter(|_| edited).map(|m| m.inverse()),
            view: match (scope, &st.view) {
                (SaveScope::CurrentView, Some(v)) => Some((v.clone(), st.data.rows())),
                _ => None,
            },
            origin: st.origin.map(|s| s.0 as usize),
        }
    }

    fn moved(&self) -> bool {
        self.rows.is_some() || self.cols.is_some() || self.view.is_some()
    }
}

/// Where the cells of every sheet of the workbook went.
pub(crate) struct BookRemap {
    /// Indexed by `SheetId`, like `names`.
    sheets: Vec<SheetMoves>,
    /// The names formulas of the file use, and where each (in lower case) is.
    names: Vec<String>,
    index: FxHashMap<String, usize>,
    /// Parses the formulas of every sheet (a parsed reference keeps its sheet's name as written).
    ctx: ParseCtx,
    /// The sheets' names in the saved file, `None` for one that is not in it.
    written: Vec<Option<String>>,
}

impl BookRemap {
    /// `names`: what the sheets are called in the opened file; `written`: what the sheets
    /// `sheets` (those added since included) are called in the file saved, `None` for a deleted
    /// one.
    pub(crate) fn new(
        sheets: Vec<SheetMoves>,
        names: &[String],
        written: Vec<Option<String>>,
    ) -> BookRemap {
        BookRemap {
            sheets,
            index: names
                .iter()
                .enumerate()
                .rev()
                .map(|(i, n)| (n.to_lowercase(), i))
                .collect(),
            names: names.to_vec(),
            ctx: ParseCtx {
                sheet: SheetId(0),
                sheet_names: names.to_vec(),
            },
            written,
        }
    }

    fn sheet(&self, i: usize) -> SheetRemap<'_> {
        SheetRemap { book: self, i }
    }

    /// The sheet a formula calls `name` (sheet names ignore case).
    fn find(&self, name: &str) -> Option<usize> {
        self.index.get(&name.to_lowercase()).copied()
    }

    /// [`Self::find`] for what is on sheet `on`: the sheet a copy was made from means the copy.
    fn find_from(&self, on: usize, name: &str) -> Option<usize> {
        let i = self.find(name)?;
        let copied = self.sheets.get(on).is_some_and(|s| s.origin == Some(i));
        Some(if copied { on } else { i })
    }

    /// `kept` with everything where the saved file has it. What cannot follow is left out:
    /// [`BookRemap::losses`] lists it.
    pub(crate) fn adjust(&self, kept: &KeptParts) -> KeptParts {
        let mut k = kept.clone();
        let renamed = self
            .names
            .iter()
            .zip(&self.written)
            .any(|(n, w)| w.as_ref() != Some(n))
            || self.sheets.iter().any(|s| s.origin.is_some());
        // Nothing moved: what the file has is right as it is, also what is not understood.
        if !renamed && !self.sheets.iter().any(SheetMoves::moved) {
            return k;
        }
        let (rows, cols) = (MAX_ROWS_XLSX as u32, MAX_COLS_XLSX);
        // In place: a copy of all the parts per sheet would make this quadratic.
        for (i, (s, k)) in self.sheets.iter().zip(&mut k.sheets).enumerate() {
            if s.view.is_some() {
                k.keep_only_comments();
            }
            if renamed {
                self.follow_links(i, k);
            }
            if s.moved() {
                k.remap(&self.sheet(i), rows, cols);
            } else if k.mentions_sheets() {
                k.remap_rules(&self.sheet(i), rows, cols);
            }
        }
        k
    }

    /// Points the hyperlinks of a sheet at the sheets renamed since (`Sheet2!A1`), and those at
    /// deleted ones at `#REF!`. The cells they name stay, as in Excel. `on`: the sheet.
    fn follow_links(&self, on: usize, k: &mut vg_xlsx::KeptSheet) {
        for h in k.hyperlinks.iter_mut().filter(|h| h.target.is_none()) {
            let Some(loc) = &h.location else { continue };
            let Some((sheet, cells)) = loc.rsplit_once('!') else {
                continue;
            };
            let name = match sheet.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                Some(q) => q.replace("''", "'"),
                None => sheet.to_string(),
            };
            let Some(i) = self.find_from(on, &name) else {
                continue;
            };
            match self.written.get(i) {
                Some(Some(w)) if *w == name => {}
                Some(Some(w)) => {
                    h.location = Some(format!("'{}'!{cells}", w.replace('\'', "''")));
                }
                _ => h.location = Some("#REF!".into()),
            }
        }
    }

    /// What of `kept` is not in `left` ([`BookRemap::adjust`] of it), as lines for the user.
    pub(crate) fn losses(&self, kept: &KeptParts, left: &KeptParts) -> Vec<String> {
        let mut v = Vec::new();
        for (i, name) in self.written.iter().enumerate().take(kept.sheets.len()) {
            // What was on a deleted sheet went with it.
            let Some(name) = name else { continue };
            let Some(s) = self.sheets.get(i) else {
                continue;
            };
            // `what` for all of a kind lost, `K of N what` for some.
            let mut lost = |all: usize, now: usize, all_of: &str, some_of: &str, why: &str| {
                if now < all {
                    v.push(if now == 0 {
                        format!("{all_of} on {name} ({why})")
                    } else {
                        format!("{} of {all} {some_of} on {name} ({why})", all - now)
                    });
                }
            };
            let view = s.view.is_some();
            let why = if view {
                "they are not part of a sorted or filtered view"
            } else {
                "the rows or columns they were on were deleted"
            };
            lost(
                kept.object_count(i),
                left.object_count(i),
                "pictures and shapes",
                "pictures and shapes",
                why,
            );
            let (all, now) = (kept.comment_count(i), left.comment_count(i));
            let why = if view {
                "their rows are not in the exported view, or were deleted"
            } else {
                "their cells were deleted, or rows or columns moved where they could not be \
                 followed"
            };
            lost(all, now, "comments", "comments", why);
            let threaded = |k: &KeptParts| {
                k.sheets[i]
                    .comments
                    .as_ref()
                    .is_some_and(|c| c.threaded.is_some())
            };
            if now > 0 && threaded(kept) && !threaded(left) {
                let why = if view {
                    "none of its threads is in the exported view"
                } else {
                    "all of its threads were deleted"
                };
                lost(1, 0, "threaded comments", "", why);
            }
            let why = if view {
                "it cannot follow the rows of a sorted or filtered view"
            } else if s.moved() {
                "the cells it applies to or refers to were deleted, or a formula could not be \
                 followed"
            } else {
                "it refers to a sheet or cells that were deleted, or could not be followed"
            };
            lost(
                kept.validation_count(i),
                left.validation_count(i),
                "data validation",
                "data validations",
                why,
            );
            lost(
                kept.cond_format_rule_count(i),
                left.cond_format_rule_count(i),
                "conditional formatting",
                "conditional formatting rules",
                why,
            );
            let of = |k: &KeptParts| k.sheets[i].layout.filtered_columns();
            match (of(kept), of(left)) {
                (Some(_), None) if view => lost(1, 0, "the autofilter", "", why),
                (Some(_), None) => {
                    let why = "the row of its buttons or its columns were deleted";
                    lost(1, 0, "the autofilter", "", why)
                }
                (Some(a), Some(b)) if b < a => {
                    let why = "a column it filters by was deleted; all of its rows are shown";
                    lost(1, 0, "what the autofilter is set to", "", why)
                }
                (Some(_), Some(_)) => {
                    let sorts = |k: &KeptParts| k.sheets[i].layout.filter_sorts();
                    let gone = usize::from(sorts(kept) && !sorts(left));
                    let why = "a column it was sorted by was deleted";
                    lost(gone, 0, "the sort settings of the autofilter", "", why)
                }
                _ => {}
            }
            if view {
                let links = kept.sheets[i].hyperlinks.len();
                lost(links, 0, "hyperlinks", "", why);
                let rows = kept.sheets[i].layout.has_row_settings();
                let what = "row heights, hidden and grouped rows and page breaks between rows";
                lost(usize::from(rows), 0, what, "", why);
            }
        }
        v
    }
}

/// The part of a [`BookRemap`] that concerns what is on one sheet.
pub(crate) struct SheetRemap<'a> {
    book: &'a BookRemap,
    i: usize,
}

impl SheetRemap<'_> {
    fn moves(&self) -> Option<&SheetMoves> {
        self.book.sheets.get(self.i)
    }

    /// Where a reference to `kind` points now and what its sheet is called; `None` when it cannot
    /// be followed.
    fn reference(&self, r: &RefExpr) -> Option<RefExpr> {
        let b = self.book;
        // A span of sheets stays on a copy of one of them.
        let alone = r
            .sheet_end
            .as_ref()
            .is_none_or(|e| r.sheet.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(e)));
        let named = |n: &String| {
            let i = if alone {
                b.find_from(self.i, n)?
            } else {
                b.find(n)?
            };
            Some((i, b.written.get(i)?.clone()?))
        };
        let first = r.sheet.as_ref().map(named);
        let last = r.sheet_end.as_ref().map(named);
        // Named, but not a sheet of the saved workbook.
        if matches!(first, Some(None)) || matches!(last, Some(None)) {
            return None;
        }
        let (first, last) = (first.flatten(), last.flatten());
        let at = first.as_ref().map_or(self.i, |f| f.0);
        let end = last.as_ref().map_or(at, |l| l.0);
        let span = at.min(end)..=at.max(end);
        // The rows of an exported view are in another order: no reference to them stays right.
        if b.sheets.get(span)?.iter().any(|s| s.view.is_some()) {
            return None;
        }
        // A 3D reference names the same cells on every sheet of its span: like in Excel, an edit
        // of one of them leaves it unchanged (see `vg_formula::adjust_refs`).
        let kind = if at == end {
            b.sheet(at).kind(&r.kind)?
        } else {
            r.kind.clone()
        };
        Some(RefExpr {
            sheet: first.map(|f| f.1),
            sheet_end: last.map(|l| l.1),
            kind,
        })
    }

    /// One reference axis pair (`a`..`b`, either order) moved; `None` when all of it is gone.
    fn axis(
        a: Axis,
        b: Axis,
        max: u32,
        f: impl Fn(u32, u32) -> Option<(u32, u32)>,
    ) -> Option<(Axis, Axis)> {
        let (lo, hi) = (a.idx.min(b.idx), a.idx.max(b.idx));
        let (lo, hi) = (u32::try_from(lo).ok()?, u32::try_from(hi).ok()?);
        let (nlo, nhi) = f(lo, hi)?;
        if nlo >= max {
            return None;
        }
        let nhi = nhi.min(max - 1);
        let (na, nb) = if a.idx <= b.idx {
            (nlo, nhi)
        } else {
            (nhi, nlo)
        };
        Some((
            Axis {
                idx: u64::from(na),
                abs: a.abs,
            },
            Axis {
                idx: u64::from(nb),
                abs: b.abs,
            },
        ))
    }

    /// The kind after the move; `None` when it points at deleted cells.
    fn kind(&self, k: &RefKind) -> Option<RefKind> {
        let (mr, mc) = (MAX_ROWS_XLSX as u32, MAX_COLS_XLSX);
        let rows = |a, b| Self::axis(a, b, mr, |l, h| self.rows(l, h));
        let cols = |a, b| Self::axis(a, b, mc, |l, h| self.cols(l, h));
        Some(match k {
            RefKind::Cell { row, col } => RefKind::Cell {
                row: rows(*row, *row)?.0,
                col: cols(*col, *col)?.0,
            },
            RefKind::Range { r0, c0, r1, c1 } => {
                let (r0, r1) = rows(*r0, *r1)?;
                let (c0, c1) = cols(*c0, *c1)?;
                RefKind::Range { r0, c0, r1, c1 }
            }
            RefKind::Rows { r0, r1 } => {
                let (r0, r1) = rows(*r0, *r1)?;
                RefKind::Rows { r0, r1 }
            }
            RefKind::Cols { c0, c1 } => {
                let (c0, c1) = cols(*c0, *c1)?;
                RefKind::Cols { c0, c1 }
            }
        })
    }

    /// Moves the references of `e`; `None` when it has one that cannot be followed.
    fn walk(&self, e: &Expr, changed: &mut bool) -> Option<Expr> {
        let all = |xs: &[Expr], changed: &mut bool| -> Option<Vec<Expr>> {
            xs.iter().map(|x| self.walk(x, changed)).collect()
        };
        Some(match e {
            Expr::Ref(r) => {
                let n = self.reference(r)?;
                *changed |= n != *r;
                Expr::Ref(n)
            }
            Expr::Unary(op, x) => Expr::Unary(*op, Box::new(self.walk(x, changed)?)),
            Expr::Percent(x) => Expr::Percent(Box::new(self.walk(x, changed)?)),
            Expr::Binary(op, a, b) => Expr::Binary(
                *op,
                Box::new(self.walk(a, changed)?),
                Box::new(self.walk(b, changed)?),
            ),
            Expr::Call { name, args } => Expr::Call {
                name: name.clone(),
                args: all(args, changed)?,
            },
            Expr::Array(rows) => Expr::Array(
                rows.iter()
                    .map(|r| all(r, changed))
                    .collect::<Option<_>>()?,
            ),
            Expr::Invoke(f, args) => {
                Expr::Invoke(Box::new(self.walk(f, changed)?), all(args, changed)?)
            }
            other => other.clone(),
        })
    }
}

fn narrow(span: Option<(u64, u64)>) -> Option<(u32, u32)> {
    let (a, b) = span?;
    Some((u32::try_from(a).ok()?, u32::try_from(b).unwrap_or(u32::MAX)))
}

impl AxisRemap for SheetRemap<'_> {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        let Some(s) = self.moves() else {
            return Some((lo, hi));
        };
        let (lo, hi) = match &s.rows {
            None => (lo, hi),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi)))?,
        };
        let Some((view, all)) = &s.view else {
            return Some((lo, hi));
        };
        // Rows of a span end up anywhere: only a single row has a place in a view. Rows below the
        // data are in no view; they stay below it.
        if lo != hi {
            return None;
        }
        let row = u64::from(lo);
        let at = match row.checked_sub(*all) {
            Some(below) => view.len() + below,
            None => view.position(row)?,
        };
        let at = u32::try_from(at).ok()?;
        Some((at, at))
    }

    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match self.moves().and_then(|s| s.cols.as_ref()) {
            None => Some((lo, hi)),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi))),
        }
    }

    /// Like `vg_formula::adjust_refs` for this remap: references follow their cells, unchanged
    /// formulas keep their text; one that refers to a deleted cell is not kept (Excel would
    /// write `#REF!`, which no rule is worth). The formula is first shifted to the cell
    /// `(d_row, d_col)` away from the one it is written for.
    fn formula(&self, text: &str, d_row: i64, d_col: i64) -> FormulaEdit {
        // The sheet stayed and the formula names no other: right as written, even when it is one
        // this version cannot read.
        let still = !self.moves().is_some_and(SheetMoves::moved);
        if still && (d_row, d_col) == (0, 0) && !text.contains('!') {
            return FormulaEdit::Same;
        }
        let Ok(e) = vg_formula::parse(text, &self.book.ctx) else {
            return FormulaEdit::Unsupported;
        };
        let mut changed = false;
        let e = if (d_row, d_col) == (0, 0) {
            e
        } else {
            let shifted = vg_formula::shift_expr(&e, d_row, d_col);
            // Shifted off the grid.
            if vg_formula::print(&shifted).contains("#REF!") && !text.contains("#REF!") {
                return FormulaEdit::Unsupported;
            }
            changed = shifted != e;
            shifted
        };
        match self.walk(&e, &mut changed) {
            None => FormulaEdit::Unsupported,
            Some(_) if !changed => FormulaEdit::Same,
            // Printing leaves out the prefixes files put on newer functions.
            Some(n) => FormulaEdit::Changed(vg_xlsx::file_formula(&vg_formula::print(&n))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::AxisMap;

    fn moves(rows: Option<&AxisMap>, cols: Option<&AxisMap>) -> SheetMoves {
        SheetMoves {
            rows: rows.map(AxisMap::inverse),
            cols: cols.map(AxisMap::inverse),
            view: None,
            origin: None,
        }
    }

    /// Sheets "A" and "My B" with the given moves, and "C", which stays.
    fn book(a: SheetMoves, b: SheetMoves) -> BookRemap {
        let names = ["A", "My B", "C"].map(String::from);
        let written = names.iter().cloned().map(Some).collect();
        BookRemap::new(vec![a, b, SheetMoves::default()], &names, written)
    }

    fn rows_book(m: &AxisMap) -> BookRemap {
        book(moves(Some(m), None), SheetMoves::default())
    }

    fn cols_book(m: &AxisMap) -> BookRemap {
        book(moves(None, Some(m)), SheetMoves::default())
    }

    fn map(f: impl FnOnce(&mut AxisMap)) -> AxisMap {
        let mut m = AxisMap::open_identity();
        f(&mut m);
        m
    }

    #[test]
    fn rows_shift_grow_shrink_and_vanish() {
        // File rows 0 1 2, two new rows, then 3..; then logical 7..=8 (file rows 5..=6) deleted.
        let b = rows_book(&map(|m| {
            m.insert(3, 2);
            m.delete(7, 2);
        }));
        let r = b.sheet(0);
        assert_eq!(r.rows(0, 1), Some((0, 1)));
        assert_eq!(r.rows(1, 4), Some((1, 6)));
        assert_eq!(r.rows(3, 3), Some((5, 5)));
        assert_eq!(r.rows(5, 6), None);
        assert_eq!(r.rows(4, 8), Some((6, 8)));
        assert_eq!(r.rows(5, 8), Some((7, 8)));
        assert_eq!(r.rows(50, 60), Some((50, 60)));
    }

    #[test]
    fn edits_past_the_end_of_the_file() {
        // Delete rows 1..=9 (index): rows below shift up by 9, rows inside go.
        let b = rows_book(&map(|m| m.delete(1, 9)));
        let r = b.sheet(0);
        assert_eq!(r.rows(1, 9), None);
        assert_eq!(r.rows(1, 999), Some((1, 990)));
        assert_eq!(r.rows(99, 99), Some((90, 90)));
        assert_eq!(r.rows(4, 8), None);
        // Insert far below the data.
        let b = rows_book(&map(|m| m.insert(49, 1)));
        let r = b.sheet(0);
        assert_eq!(r.rows(99, 99), Some((100, 100)));
        assert_eq!(r.rows(1, 999), Some((1, 1000)));
    }

    #[test]
    fn open_ended_columns() {
        let b = cols_book(&map(|m| m.delete(1, 2)));
        let r = b.sheet(0);
        assert_eq!(r.cols(0, 0), Some((0, 0)));
        assert_eq!(r.cols(1, 2), None);
        assert_eq!(r.cols(0, 5), Some((0, 3)));
        assert_eq!(r.cols(10, 12), Some((8, 10)));
        assert_eq!(r.rows(3, 9), Some((3, 9)));
    }

    fn changed(b: &BookRemap, sheet: usize, f: &str) -> String {
        match b.sheet(sheet).formula(f, 0, 0) {
            FormulaEdit::Changed(t) => t,
            other => panic!("{f}: {other:?}"),
        }
    }

    fn edit(b: &BookRemap, sheet: usize, f: &str) -> FormulaEdit {
        b.sheet(sheet).formula(f, 0, 0)
    }

    #[test]
    fn formulas_follow_their_cells() {
        let b = rows_book(&map(|m| m.insert(2, 3))); // three rows before row 3
        assert_eq!(changed(&b, 0, "A3>$B$4"), "A6>$B$7");
        assert_eq!(changed(&b, 0, "SUM(A1:A5)>0"), "SUM(A1:A8)>0");
        // Before the insert: unchanged text is reported as such.
        assert_eq!(edit(&b, 0, "A1+B2"), FormulaEdit::Same);
        assert_eq!(edit(&b, 0, "MOD(ROW(),2)=0"), FormulaEdit::Same);
        // Whole columns do not move with rows, whole rows do.
        assert_eq!(edit(&b, 0, "A:A"), FormulaEdit::Same);
        assert_eq!(changed(&b, 0, "3:4"), "6:7");
    }

    #[test]
    fn formulas_that_refer_to_deleted_cells_are_not_kept() {
        let b = rows_book(&map(|m| m.delete(1, 2))); // rows 2 and 3
        for (sheet, own) in [(0, ""), (2, "A!")] {
            for f in ["A2>1", "SUM(A2:A3)"] {
                let f = f.replace("A2", &format!("{own}A2"));
                assert_eq!(edit(&b, sheet, &f), FormulaEdit::Unsupported, "{f}");
            }
            let sum = format!("SUM({own}A1:A5)");
            assert_eq!(changed(&b, sheet, &sum), format!("SUM({own}A1:A3)"));
        }
        assert_eq!(changed(&b, 0, "A5>B5"), "A3>B3");
        let b = cols_book(&map(|m| m.delete(0, 1)));
        assert_eq!(edit(&b, 0, "A1>B1"), FormulaEdit::Unsupported);
        assert_eq!(changed(&b, 0, "SUM(A:C)"), "SUM(A:B)");
    }

    #[test]
    fn formulas_are_rebased_to_the_new_anchor_first() {
        // Row 2 deleted from an area anchored at B2: the area now starts at what was B3.
        let b = rows_book(&map(|m| m.delete(1, 1)));
        let r = b.sheet(0);
        assert_eq!(r.formula("B2>$A$1", 0, 0), FormulaEdit::Unsupported);
        // Written for B3 (one row down), then moved up with the delete: the same text again.
        assert_eq!(
            r.formula("B2>$A$1", 1, 0),
            FormulaEdit::Changed("B2>$A$1".into())
        );
        // A relative reference to a sheet that stayed keeps the shift.
        assert_eq!(
            r.formula("B2>'My B'!B2", 1, 0),
            FormulaEdit::Changed("B2>'My B'!B3".into())
        );
        // Columns: A deleted, anchor A2 re-anchored two columns right (to C2), then C -> B.
        let b = cols_book(&map(|m| m.delete(0, 1)));
        let r = b.sheet(0);
        assert_eq!(r.formula("A2>0", 2, 0), FormulaEdit::Unsupported);
        assert_eq!(r.formula("A2>0", 0, 2), FormulaEdit::Changed("B2>0".into()));
    }

    #[test]
    fn each_reference_moves_with_the_sheet_it_names() {
        let (a, b) = (map(|m| m.insert(0, 1)), map(|m| m.insert(0, 10)));
        let b = book(moves(Some(&a), None), moves(Some(&b), None));
        assert_eq!(
            changed(&b, 0, "A1+A!A1+'My B'!A1+C!A1"),
            "A2+A!A2+'My B'!A11+'C'!A1"
        );
        // From a sheet that stayed; names ignore case and are written as the sheet spells them.
        assert_eq!(changed(&b, 2, "A1>'my b'!$A$1"), "A1>'My B'!$A$11");
        assert_eq!(edit(&b, 2, "A1>C!$A$1"), FormulaEdit::Same);
        // References into another workbook, and text, do not move.
        assert_eq!(edit(&b, 2, "[1]A!$A$1>0"), FormulaEdit::Same);
        assert_eq!(edit(&b, 2, "\"A!A1\"=A1"), FormulaEdit::Same);
        // 3D references stay, as Excel's do.
        assert_eq!(edit(&b, 2, "SUM('A:C'!A5)"), FormulaEdit::Same);
    }

    #[test]
    fn rewritten_formulas_keep_the_prefixes_files_use() {
        let b = rows_book(&map(|m| m.insert(0, 1)));
        for (f, want) in [
            ("_xlfn.IFS(A!$A$5>1,TRUE)", "_xlfn.IFS(A!$A$6>1,TRUE)"),
            (
                "SUM(_xlfn._xlws.FILTER(A!A1:A3,A!A1:A3>1))",
                "SUM(_xlfn._xlws.FILTER(A!A2:A4,A!A2:A4>1))",
            ),
            (
                "_xlfn.LET(_xlpm.x,A!A1,_xlpm.x>1)",
                "_xlfn.LET(_xlpm.x,A!A2,_xlpm.x>1)",
            ),
            // A function this version does not know.
            ("_xlfn.NEWER(A!A1)", "_xlfn.NEWER(A!A2)"),
            ("\"IFS(\"&A!A1", "\"IFS(\"&A!A2"),
        ] {
            assert_eq!(changed(&b, 2, f), want);
        }
        assert_eq!(changed(&b, 0, "_xlfn.XOR(A1,B1)"), "_xlfn.XOR(A2,B2)");
    }

    #[test]
    fn what_cannot_be_followed_is_unsupported() {
        let b = rows_book(&map(|m| m.insert(0, 1)));
        assert_eq!(edit(&b, 0, "Gone!A1>0"), FormulaEdit::Unsupported);
        assert_eq!(edit(&b, 2, "SUM('A:Gone'!A1)"), FormulaEdit::Unsupported);
        assert_eq!(edit(&b, 0, "A1+"), FormulaEdit::Unsupported);
        assert_eq!(edit(&b, 2, "A!A1+"), FormulaEdit::Unsupported);
        // Its own sheet stayed and it names no other: not even read.
        assert_eq!(edit(&b, 2, "A1+"), FormulaEdit::Same);
    }

    #[test]
    fn renamed_and_deleted_sheets() {
        let mut b = book(SheetMoves::default(), SheetMoves::default());
        b.written = vec![None, Some("It's new".into()), Some("C".into())];
        assert_eq!(changed(&b, 2, "'My B'!A1>0"), "'It''s new'!A1>0");
        assert_eq!(
            changed(&b, 1, "SUM('My B:C'!A1)"),
            changed(&b, 2, "SUM('My B:C'!A1)")
        );
        assert_eq!(edit(&b, 2, "C!A1>0"), FormulaEdit::Same);
        assert_eq!(edit(&b, 2, "A!A1>0"), FormulaEdit::Unsupported);
        assert_eq!(edit(&b, 2, "SUM('A:C'!A1)"), FormulaEdit::Unsupported);
    }

    #[test]
    fn a_view_places_single_rows() {
        let mut a = moves(Some(&map(|m| m.insert(0, 1))), None);
        // Of 5 rows, a view of the first 3.
        a.view = Some((RowMap::Identity(3), 5));
        let b = book(a, SheetMoves::default());
        let r = b.sheet(0);
        assert_eq!(r.rows(0, 0), Some((1, 1)));
        assert_eq!(r.rows(2, 2), None, "not in the view");
        assert_eq!(r.rows(0, 1), None, "a span has no place");
        // The first row below the data stays right below it.
        assert_eq!(r.rows(4, 4), Some((3, 3)));
        assert_eq!(edit(&b, 2, "A!A1>0"), FormulaEdit::Unsupported);
        assert_eq!(edit(&b, 2, "SUM('A:C'!A1)"), FormulaEdit::Unsupported);
    }
}
