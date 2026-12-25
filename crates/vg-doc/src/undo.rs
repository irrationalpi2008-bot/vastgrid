//! Undo/redo command log. Every user operation is one `Command` (multi-cell operations are a
//! single grouped command), applied forwards for do/redo and backwards for undo.
//!
//! Structural edits (row/column insert/delete, `crate::structure`) are recorded as
//! [`Command::Structure`]: per touched sheet the axis edit plus exactly what it removed and
//! rewrote (see `crate::structure::SheetDelta`), so the log holds memory proportional to what
//! the edit changed, never a copy of the overlay.
use crate::calc::Calc;
use crate::overlay::{CellEdit, Key, LogicalTable};
use crate::shared::{Block, DocShared};
pub use crate::structure::StructureChange;
use crate::DocEvent;
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, Row, SheetId};

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub key: Key,
    pub old: Option<CellEdit>,
    pub new: Option<CellEdit>,
    pub old_fmt: Option<Arc<str>>,
    pub new_fmt: Option<Arc<str>>,
}

/// (column, format before, format after).
pub type ColFmtChange = (Col, Option<Arc<str>>, Option<Arc<str>>);

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// SetCell / Paste / Clear / per-cell Fill / per-cell SetNumFmt.
    Cells {
        sheet: SheetId,
        changes: Vec<Change>,
        /// Appended-row count (before, after).
        appended: (u64, u64),
    },
    /// Formula fill materialised as a virtual calculated column (`add`) or removed (`!add`).
    Block {
        sheet: SheetId,
        block: Block,
        /// Edits inside the block range that the block replaced (restored on removal).
        removed: Vec<Change>,
        add: bool,
    },
    /// Whole-column number formats: (col, before, after).
    ColFmt {
        sheet: SheetId,
        cols: Vec<ColFmtChange>,
    },
    /// Cell/column/row formats and merged ranges (see `crate::format`).
    Style {
        sheet: SheetId,
        change: crate::format::StyleChange,
    },
    Group(Vec<Command>),
    /// Row/column insert/delete: an invertible delta per touched sheet
    /// (see `crate::structure::StructureChange`).
    Structure(Arc<StructureChange>),
    /// The chart list (before, after): a chart inserted or deleted (see `crate::charts`).
    Charts(Arc<(crate::charts::ChartSet, crate::charts::ChartSet)>),
    /// The pivot list (before, after) (see `crate::pivots`).
    Pivots(Arc<(crate::pivots::PivotSet, crate::pivots::PivotSet)>),
    /// A sheet added after the last one (a pivot inserted on a new sheet).
    AddSheet(Arc<crate::pivots::AddedSheet>),
}

/// The whole sheet, as far as the formula engine can address it.
pub const WHOLE_SHEET: CellRange = CellRange {
    r0: 0,
    c0: 0,
    r1: vg_formula::MAX_ROW,
    c1: vg_formula::MAX_COL as Col,
};

/// Drops every formula the engine holds for `sheet` and registers the sheet's formulas again
/// (after its coordinates changed): the formulas stored in the source that nothing hides
/// (`src_cells`, SOURCE coordinates, when they were registered; each keeps the result the
/// engine had for it at its position in `old`, see `crate::source::reregister`), then the
/// blocks and the overlay formulas, which are evaluated again. Source formulas go first so
/// that re-registering the others dirties those that read them; blocks go before overlay
/// formulas: a block replaces formulas underneath it, while overlay formulas inside a block
/// take precedence over it.
pub fn resync(
    calc: &mut Calc,
    doc: &DocShared,
    sheet: SheetId,
    old: Option<&LogicalTable>,
    data: &LogicalTable,
    blocks: &[Block],
    src_cells: Option<&[(Row, Col)]>,
) {
    let prior: Vec<_> = match (src_cells, calc.f.tracks_source()) {
        (Some(cells), true) => {
            let inv = old.map(|o| o.overlay.src_inverse());
            cells
                .iter()
                .map(|&(sr, sc)| {
                    let key = match (old, &inv) {
                        (Some(o), Some(inv)) => o.overlay.logical_of(inv, sr, sc),
                        _ => None,
                    };
                    // The engine's result there was this source formula's only if nothing
                    // hid it.
                    let value = key.and_then(|k| {
                        let o = old?;
                        if o.edit(k.0, k.1).is_some() {
                            return None;
                        }
                        calc.f.cached_result(sheet, CellRef { row: k.0, col: k.1 })
                    });
                    ((sr, sc), key, value)
                })
                .collect()
        }
        _ => Vec::new(),
    };
    calc.f.clear(sheet, WHOLE_SHEET);
    if !prior.is_empty() {
        let p = doc.provider();
        crate::source::reregister(calc, &p, sheet, data, blocks, &prior);
    }
    for b in blocks {
        if calc.f.set_block(sheet, b.range, &b.anchor).is_ok() {
            calc.any = true;
        }
    }
    for (k, e) in &data.overlay.cells {
        if e.formula && register_edit(calc, sheet, cell(*k), e) {
            calc.any = true;
        }
    }
}

/// Registers the formula of edit `e` at `at` with the engine, with the array semantics it
/// carries (a typed formula: the document default). Whether it was accepted.
pub fn register_edit(calc: &mut Calc, sheet: SheetId, at: CellRef, e: &CellEdit) -> bool {
    match e.array {
        Some(a) => calc
            .f
            .set_formula_mode(sheet, at, &e.input[1..], a.mode(at)),
        None => calc.f.set_formula(sheet, at, &e.input[1..]),
    }
    .is_ok()
}

fn cell(key: Key) -> CellRef {
    CellRef {
        row: key.0,
        col: key.1,
    }
}

fn single(key: Key) -> CellRange {
    CellRange {
        r0: key.0,
        c0: key.1,
        r1: key.0,
        c1: key.1,
    }
}

/// Applies `cmd` forwards (do/redo) or backwards (undo).
pub fn apply(doc: &DocShared, cmd: &Command, forward: bool) {
    match cmd {
        Command::Group(v) => {
            if forward {
                v.iter().for_each(|c| apply(doc, c, true));
            } else {
                v.iter().rev().for_each(|c| apply(doc, c, false));
            }
        }
        Command::Cells {
            sheet,
            changes,
            appended,
        } => {
            let targets = changes.iter().map(|c| {
                if forward {
                    (c.key, c.new.clone(), c.new_fmt.clone())
                } else {
                    (c.key, c.old.clone(), c.old_fmt.clone())
                }
            });
            let app = if forward { appended.1 } else { appended.0 };
            set_cells(doc, *sheet, targets.collect(), Some(app));
        }
        Command::Block {
            sheet,
            block,
            removed,
            add,
        } => {
            let adding = *add == forward;
            let Some(sh) = doc.sheet(*sheet) else { return };
            {
                let Ok(mut calc) = doc.calc.lock() else {
                    return;
                };
                let Ok(mut st) = sh.state.write() else { return };
                if adding {
                    st.update_overlay(|o| {
                        for c in removed {
                            o.cells.remove(&c.key);
                        }
                        o.forget_calc_in(block.range);
                    });
                    st.blocks.push(block.clone());
                    let _ = calc.f.set_block(*sheet, block.range, &block.anchor);
                    calc.any = true;
                } else {
                    if let Some(i) = st.blocks.iter().rposition(|b| b == block) {
                        st.blocks.remove(i);
                    }
                    calc.f.clear(*sheet, block.range);
                    st.update_overlay(|o| {
                        for c in removed {
                            if let Some(e) = &c.old {
                                o.cells.insert(c.key, e.clone());
                            }
                        }
                        o.forget_calc_in(block.range);
                    });
                    // Source formulas the block covered show again.
                    let (data, blocks) = (st.data.clone(), st.blocks.clone());
                    crate::source::restore_range(doc, &mut calc, &sh, &data, &blocks, block.range);
                    for c in removed {
                        if let Some(e) = c.old.as_ref().filter(|e| e.formula) {
                            register_edit(&mut calc, *sheet, cell(c.key), e);
                        }
                    }
                }
            }
            doc.invalidate(*sheet);
        }
        Command::Structure(change) => crate::structure::apply_change(doc, change, forward),
        // Document-level state: swapped by `Document::after_apply`.
        Command::Charts(_) | Command::Pivots(_) => {}
        Command::AddSheet(a) => {
            if forward {
                if let Ok(mut s) = doc.sheets.write() {
                    s.push(a.sheet.clone());
                }
                if let Ok(mut n) = doc.names.write() {
                    n.push(a.meta.name.clone());
                }
            } else {
                let last = doc
                    .sheets
                    .read()
                    .ok()
                    .and_then(|s| s.last().map(|l| Arc::ptr_eq(l, &a.sheet)));
                if last == Some(true) {
                    if let Ok(mut s) = doc.sheets.write() {
                        s.pop();
                    }
                    if let Ok(mut n) = doc.names.write() {
                        n.pop();
                    }
                }
            }
        }
        Command::Style { sheet, change } => {
            let Some(sh) = doc.sheet(*sheet) else { return };
            if let Ok(mut st) = sh.state.write() {
                st.update_overlay(|o| {
                    crate::format::apply_style_change(Arc::make_mut(&mut o.style), change, forward)
                });
            }
            doc.invalidate(*sheet);
        }
        Command::ColFmt { sheet, cols } => {
            let Some(sh) = doc.sheet(*sheet) else { return };
            if let Ok(mut st) = sh.state.write() {
                st.update_overlay(|o| {
                    for (c, before, after) in cols {
                        let t = if forward { after } else { before };
                        match t {
                            Some(code) => o.col_fmt.insert(*c, code.clone()),
                            None => o.col_fmt.remove(c),
                        };
                    }
                });
            }
            // The Text format makes the numbers of a CSV text, for formulas too.
            if doc.is_csv() {
                let text = |f: &Option<Arc<str>>| crate::numbers::is_text_format(f.as_ref());
                let Ok(mut calc) = doc.calc.lock() else {
                    return;
                };
                for (c, before, after) in cols {
                    if text(before) != text(after) {
                        let range = vg_core::CellRange {
                            r0: 0,
                            r1: vg_formula::MAX_ROW,
                            c0: *c,
                            c1: *c,
                        };
                        calc.f.mark_range_changed(*sheet, range);
                    }
                }
            }
            doc.invalidate(*sheet);
        }
    }
}

/// Sets cells to the given edits/formats and keeps the formula engine in step.
pub fn set_cells(
    doc: &DocShared,
    sheet: SheetId,
    targets: Vec<(Key, Option<CellEdit>, Option<Arc<str>>)>,
    appended: Option<u64>,
) {
    let Some(sh) = doc.sheet(sheet) else { return };
    {
        // Lock order: calc before sheet state.
        let Ok(mut calc) = doc.calc.lock() else {
            return;
        };
        let Ok(mut st) = sh.state.write() else { return };
        // Whether the engine holds a formula there that the new content replaces: an overlay
        // formula, or a source formula it registered.
        let tracks = calc.f.tracks_source();
        // Targets that only change the number format leave the content (and so the engine)
        // alone: table growth and format fills touch millions of such cells. A formula is
        // always entered again (a volatile one must recalculate when retyped as it was).
        let same: Vec<bool> = targets
            .iter()
            .map(|(k, e, _)| {
                st.data.edit(k.0, k.1) == e.as_ref() && !e.as_ref().is_some_and(|e| e.formula)
            })
            .collect();
        // The Text format makes a number of a CSV text, for formulas too.
        let retyped: Vec<bool> = targets
            .iter()
            .map(|(k, _, f)| {
                doc.is_csv()
                    && crate::numbers::is_text_format(st.data.fmt_override(k.0, k.1))
                        != crate::numbers::is_text_format(
                            f.as_ref().or_else(|| st.data.overlay.col_fmt.get(&k.1)),
                        )
            })
            .collect();
        let prev: Vec<bool> = targets
            .iter()
            .zip(&same)
            .map(|((k, _, _), same)| {
                !same
                    && (st.data.edit(k.0, k.1).is_some_and(|e| e.formula)
                        || (tracks && calc.f.array_mode(sheet, cell(*k)).is_some()))
            })
            .collect();
        st.update_overlay(|o| {
            for ((k, e, f), same) in targets.iter().zip(&same) {
                if !same {
                    match e {
                        Some(e) => o.cells.insert(*k, e.clone()),
                        None => o.cells.remove(k),
                    };
                }
                match f {
                    Some(f) => o.fmt.insert(*k, f.clone()),
                    None => o.fmt.remove(k),
                };
            }
            if let Some(a) = appended {
                o.appended = a;
            }
            o.forget_calc(
                targets
                    .iter()
                    .zip(&same)
                    .filter(|(_, same)| !**same)
                    .map(|(t, _)| t.0),
            );
        });
        for ((((k, e, _), was_formula), same), retyped) in
            targets.iter().zip(prev).zip(&same).zip(retyped)
        {
            if *same {
                if retyped {
                    calc.f.mark_changed(sheet, cell(*k));
                }
                continue;
            }
            match e {
                Some(e) if e.formula => {
                    register_edit(&mut calc, sheet, cell(*k), e);
                    calc.any = true;
                }
                _ => {
                    if was_formula {
                        calc.f.clear(sheet, single(*k));
                    }
                    calc.f.mark_changed(sheet, cell(*k));
                    if e.is_none() && tracks {
                        // Back to the source: a formula stored there shows (and counts) again.
                        crate::source::restore(doc, &mut calc, sheet, &st.data, &st.blocks, *k);
                    }
                }
            }
        }
    }
    sh.bump();
    doc.push_event(Some(DocEvent::Invalidated(sheet)));
}
