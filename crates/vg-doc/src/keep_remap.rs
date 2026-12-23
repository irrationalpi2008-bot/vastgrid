//! Moves the comments (legacy and threaded), conditional formats, data validations and hyperlinks
//! an opened XLSX carries over (`vg_xlsx::KeptParts`) to follow rows and columns that were
//! inserted or deleted.
//!
//! Their addresses are file coordinates; the overlay's axis maps say where each file row and
//! column is now ([`crate::overlay::AxisMap::inverse`]). A range grows when rows are inserted
//! inside it, shrinks when some of its rows are deleted and goes when all of them are, like in
//! Excel. Rows use `Overlay::file_rows`, an open-ended map that records every row edit, also those
//! past the file's last row, so a validation over `A2:A1000` of a 20-row sheet follows an insert at
//! row 5 or at row 500.
use crate::overlay::{AxisMap, Inverse};
use vg_core::ErrorKind;
use vg_formula::{Axis, Expr, ParseCtx, RefKind};
use vg_xlsx::{AxisRemap, FormulaEdit, KeptParts};

/// Where the rows and columns of one sheet's file went (both axes open-ended, so edits past the
/// file's last row count too).
pub(crate) struct SheetRemap {
    rows: Option<Inverse>,
    cols: Option<Inverse>,
    /// Parses the sheet's conditional-format formulas; without it they cannot be rewritten.
    ctx: Option<ParseCtx>,
}

impl SheetRemap {
    pub(crate) fn new(rows: Option<&AxisMap>, cols: Option<&AxisMap>) -> SheetRemap {
        SheetRemap {
            rows: rows.map(|m| m.inverse()),
            cols: cols.map(|m| m.inverse()),
            ctx: None,
        }
    }

    /// Lets the remap rewrite formulas of the sheet `ctx.sheet`.
    pub(crate) fn with_formulas(mut self, ctx: ParseCtx) -> SheetRemap {
        self.ctx = Some(ctx);
        self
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

    /// The kind after the move: `Ok(None)` unchanged, `Err` when it points at deleted cells.
    fn kind(&self, k: &RefKind) -> Result<Option<RefKind>, ()> {
        let (mr, mc) = (vg_core::MAX_ROWS_XLSX as u32, vg_core::MAX_COLS_XLSX);
        let rows = |a, b| Self::axis(a, b, mr, |l, h| self.rows(l, h)).ok_or(());
        let cols = |a, b| Self::axis(a, b, mc, |l, h| self.cols(l, h)).ok_or(());
        let new = match k {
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
        };
        Ok((&new != k).then_some(new))
    }

    /// Moves the references of `e`; `false` when it has one that cannot be followed (it names
    /// a sheet: that sheet may have moved, and nothing here knows how).
    fn walk(&self, e: &Expr, changed: &mut bool) -> Option<Expr> {
        let all = |xs: &[Expr], changed: &mut bool| -> Option<Vec<Expr>> {
            xs.iter().map(|x| self.walk(x, changed)).collect()
        };
        Some(match e {
            Expr::Ref(r) => {
                if r.sheet.is_some() {
                    return None;
                }
                match self.kind(&r.kind) {
                    Ok(None) => e.clone(),
                    Ok(Some(k)) => {
                        *changed = true;
                        Expr::Ref(r.with_kind(k))
                    }
                    Err(()) => {
                        *changed = true;
                        Expr::Err(ErrorKind::Ref)
                    }
                }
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

impl AxisRemap for SheetRemap {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match &self.rows {
            None => Some((lo, hi)),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi))),
        }
    }

    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match &self.cols {
            None => Some((lo, hi)),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi))),
        }
    }

    /// Like `vg_formula::adjust_refs` for this remap: references follow their cells, those of
    /// deleted cells become `#REF!`, unchanged formulas keep their text.
    fn formula(&self, text: &str) -> FormulaEdit {
        let Some(ctx) = &self.ctx else {
            return FormulaEdit::Unsupported;
        };
        let Ok(e) = vg_formula::parse(text, ctx) else {
            return FormulaEdit::Unsupported;
        };
        let mut changed = false;
        match self.walk(&e, &mut changed) {
            None => FormulaEdit::Unsupported,
            Some(_) if !changed => FormulaEdit::Same,
            Some(n) => FormulaEdit::Changed(vg_formula::print(&n)),
        }
    }
}

/// Where the rows and columns of the sheet `id` (state `st`) went, `None` when its rows and
/// columns did not move. `names` are the sheet names (conditional-format formulas are parsed
/// against them).
pub(crate) fn remap_of(
    st: &crate::shared::SheetState,
    id: vg_core::SheetId,
    names: &[String],
) -> Option<SheetRemap> {
    st.data.overlay.structurally_edited().then(|| {
        SheetRemap::new(
            st.data.overlay.file_rows.as_deref(),
            st.data.overlay.cols_map.as_deref(),
        )
        .with_formulas(ParseCtx {
            sheet: id,
            sheet_names: names.to_vec(),
        })
    })
}

/// A remap that moves nothing, for a sheet whose rows and columns stayed: it only tells which
/// formulas of the sheet cannot be kept (those naming another sheet).
pub(crate) fn unmoved(id: vg_core::SheetId, names: &[String]) -> SheetRemap {
    SheetRemap::new(None, None).with_formulas(ParseCtx {
        sheet: id,
        sheet_names: names.to_vec(),
    })
}

/// `kept` with the comments, conditional formats, validations and hyperlinks of every edited
/// sheet moved (`names`: the sheets' names). Validations whose formulas refer to cells are
/// dropped when rows or columns moved: those formulas are not rewritten.
pub(crate) fn adjust_kept(
    kept: KeptParts,
    edited: &[bool],
    remaps: &[Option<SheetRemap>],
    names: &[String],
) -> KeptParts {
    let is_edited = |i: usize| edited.get(i).copied().unwrap_or(false);
    // An edited sheet without a remap cannot say where its cells went: its comments and
    // conditional formats go.
    let mut k = kept.retain_sheets(|i| !is_edited(i) || remaps.get(i).is_some_and(|r| r.is_some()));
    for (i, r) in remaps.iter().enumerate() {
        if let (Some(r), true) = (r, is_edited(i)) {
            k = k.remap_sheet(i, r, vg_core::MAX_ROWS_XLSX as u32, vg_core::MAX_COLS_XLSX);
        }
    }
    // A rule that mentions another sheet (`=A!$B$5>0`) goes stale once any sheet moved: the
    // sheets that stayed lose those rules (on edited sheets they are already gone).
    let any = edited.iter().any(|e| *e);
    if any {
        for i in 0..k.sheets.len() {
            let mentions = k.sheets[i]
                .cond_formats
                .as_ref()
                .is_some_and(|c| c.contains(&b'!'));
            if mentions && !is_edited(i) {
                let r = unmoved(vg_core::SheetId(i as u32), names);
                k = k.remap_cond_formats(
                    i,
                    &r,
                    vg_core::MAX_ROWS_XLSX as u32,
                    vg_core::MAX_COLS_XLSX,
                );
            }
        }
    }
    k.without_reference_validations(any, edited)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_of(m: &AxisMap) -> SheetRemap {
        SheetRemap::new(Some(m), None)
    }

    #[test]
    fn rows_shift_grow_shrink_and_vanish() {
        let mut m = AxisMap::open_identity();
        m.insert(3, 2); // file rows 0 1 2, two new rows, then 3..
        m.delete(7, 2); // deletes logical 7..=8 = file rows 5..=6
        let r = rows_of(&m);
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
        let mut m = AxisMap::open_identity();
        m.delete(1, 9);
        let r = rows_of(&m);
        assert_eq!(r.rows(1, 9), None);
        assert_eq!(r.rows(1, 999), Some((1, 990)));
        assert_eq!(r.rows(99, 99), Some((90, 90)));
        assert_eq!(r.rows(4, 8), None);
        // Insert far below the data.
        let mut m = AxisMap::open_identity();
        m.insert(49, 1);
        let r = rows_of(&m);
        assert_eq!(r.rows(99, 99), Some((100, 100)));
        assert_eq!(r.rows(1, 999), Some((1, 1000)));
    }

    #[test]
    fn open_ended_columns() {
        let mut m = AxisMap::open_identity();
        m.delete(1, 2);
        let r = SheetRemap::new(None, Some(&m));
        assert_eq!(r.cols(0, 0), Some((0, 0)));
        assert_eq!(r.cols(1, 2), None);
        assert_eq!(r.cols(0, 5), Some((0, 3)));
        assert_eq!(r.cols(10, 12), Some((8, 10)));
        assert_eq!(r.rows(3, 9), Some((3, 9)));
    }

    fn formulas(m: &AxisMap, rows: bool) -> SheetRemap {
        let ctx = ParseCtx {
            sheet: vg_core::SheetId(0),
            sheet_names: vec!["A".into(), "B".into()],
        };
        let r = if rows {
            SheetRemap::new(Some(m), None)
        } else {
            SheetRemap::new(None, Some(m))
        };
        r.with_formulas(ctx)
    }

    fn changed(r: &SheetRemap, f: &str) -> String {
        match r.formula(f) {
            FormulaEdit::Changed(t) => t,
            other => panic!("{f}: {other:?}"),
        }
    }

    #[test]
    fn formulas_follow_their_cells() {
        let mut m = AxisMap::open_identity();
        m.insert(2, 3); // three rows before row 3
        let r = formulas(&m, true);
        assert_eq!(changed(&r, "A3>$B$4"), "A6>$B$7");
        assert_eq!(changed(&r, "SUM(A1:A5)>0"), "SUM(A1:A8)>0");

        // Before the insert: unchanged text is reported as such.
        assert_eq!(r.formula("A1+B2"), FormulaEdit::Same);
        assert_eq!(r.formula("MOD(ROW(),2)=0"), FormulaEdit::Same);
        // Whole columns do not move with rows, whole rows do.
        assert_eq!(r.formula("A:A"), FormulaEdit::Same);
        assert_eq!(changed(&r, "3:4"), "6:7");
    }

    #[test]
    fn deleted_cells_become_ref_errors() {
        let mut m = AxisMap::open_identity();
        m.delete(1, 2); // rows 2 and 3
        let r = formulas(&m, true);
        assert_eq!(changed(&r, "A2>B5"), "#REF!>B3");
        assert_eq!(changed(&r, "SUM(A1:A5)"), "SUM(A1:A3)");
        assert_eq!(changed(&r, "SUM(A2:A3)"), "SUM(#REF!)");
        let mut c = AxisMap::open_identity();
        c.delete(0, 1);
        let r = formulas(&c, false);
        assert_eq!(changed(&r, "A1>B1"), "#REF!>A1");
        assert_eq!(changed(&r, "SUM(A:C)"), "SUM(A:B)");
    }

    #[test]
    fn formulas_naming_a_sheet_or_not_parsing_are_not_followed() {
        let mut m = AxisMap::open_identity();
        m.insert(0, 1);
        let r = formulas(&m, true);
        assert_eq!(r.formula("B!A1>0"), FormulaEdit::Unsupported);
        assert_eq!(r.formula("A!A1>0"), FormulaEdit::Unsupported);
        assert_eq!(r.formula("1+"), FormulaEdit::Unsupported);
        // Without a parse context nothing can be rewritten.
        assert_eq!(rows_of(&m).formula("A1"), FormulaEdit::Unsupported);
    }
}
