//! Undo/redo command log. Every user operation is one `Command` (multi-cell operations are a
//! single grouped command), applied forwards for do/redo and backwards for undo.
//!
//! Structural edits (row/column insert/delete, `crate::structure`) are recorded as
//! [`Command::Structure`]: before/after snapshots of every sheet they touched (the Arc'd overlay
//! with its axis maps, and the formula blocks). Applying one installs a snapshot and re-syncs the
//! formula engine for those sheets. Snapshots share their overlays with the document, so the
//! memory they hold is proportional to the edits, never to the source.
use crate::calc::Calc;
use crate::overlay::{CellEdit, Key, LogicalTable, Overlay};
use crate::shared::{Block, DocShared};
use crate::DocEvent;
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, DefinedName, Row, SheetId};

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
    Group(Vec<Command>),
    /// Row/column insert/delete: whole-sheet snapshots before and after.
    Structure(Arc<StructureChange>),
}

/// The state of one sheet that a structural edit replaces.
#[derive(Clone, Debug)]
pub struct SheetSnap {
    pub sheet: SheetId,
    pub overlay: Arc<Overlay>,
    pub append_base: Option<Row>,
    pub blocks: Vec<Block>,
}

/// Before/after snapshots of a structural edit (only sheets it changed).
#[derive(Debug)]
pub struct StructureChange {
    pub before: Vec<SheetSnap>,
    pub after: Vec<SheetSnap>,
    /// Workbook defined names (before, after) when any of them was rewritten.
    pub names: Option<(Vec<DefinedName>, Vec<DefinedName>)>,
}

impl PartialEq for StructureChange {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

/// The whole sheet, as far as the formula engine can address it.
pub const WHOLE_SHEET: CellRange = CellRange {
    r0: 0,
    c0: 0,
    r1: vg_formula::MAX_ROW,
    c1: vg_formula::MAX_COL as Col,
};

/// Drops every formula the engine holds for `sheet` and registers the sheet's blocks and
/// overlay formulas again (after its coordinates changed). Blocks go first: a block replaces
/// formulas underneath it, while overlay formulas inside a block take precedence over it.
pub fn resync(calc: &mut Calc, sheet: SheetId, data: &LogicalTable, blocks: &[Block]) {
    calc.f.clear(sheet, WHOLE_SHEET);
    for b in blocks {
        if calc.f.set_block(sheet, b.range, &b.anchor).is_ok() {
            calc.any = true;
        }
    }
    for (k, e) in &data.overlay.cells {
        if e.formula && calc.f.set_formula(sheet, cell(*k), &e.input[1..]).is_ok() {
            calc.any = true;
        }
    }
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
                    });
                    for c in removed {
                        if let Some(e) = c.old.as_ref().filter(|e| e.formula) {
                            let _ = calc.f.set_formula(*sheet, cell(c.key), &e.input[1..]);
                        }
                    }
                }
            }
            doc.invalidate(*sheet);
        }
        Command::Structure(change) => {
            let snaps = if forward {
                &change.after
            } else {
                &change.before
            };
            {
                // Lock order: calc before sheet state.
                let Ok(mut calc) = doc.calc.lock() else {
                    return;
                };
                for snap in snaps {
                    let Some(sh) = doc.sheet(snap.sheet) else {
                        continue;
                    };
                    let Ok(mut st) = sh.state.write() else {
                        continue;
                    };
                    st.data = Arc::new(LogicalTable::new(
                        st.data.src.clone(),
                        snap.overlay.clone(),
                        snap.append_base,
                    ));
                    st.blocks = snap.blocks.clone();
                    // A view over the other coordinates is meaningless; the document re-runs
                    // the sheet's view pipeline (`Document::after_apply`).
                    st.view = None;
                    resync(&mut calc, snap.sheet, &st.data, &st.blocks);
                }
            }
            for snap in snaps {
                doc.invalidate(snap.sheet);
            }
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
        let prev: Vec<bool> = targets
            .iter()
            .map(|(k, _, _)| st.data.edit(k.0, k.1).is_some_and(|e| e.formula))
            .collect();
        st.update_overlay(|o| {
            for (k, e, f) in &targets {
                match e {
                    Some(e) => o.cells.insert(*k, e.clone()),
                    None => o.cells.remove(k),
                };
                match f {
                    Some(f) => o.fmt.insert(*k, f.clone()),
                    None => o.fmt.remove(k),
                };
            }
            if let Some(a) = appended {
                o.appended = a;
            }
        });
        for ((k, e, _), was_formula) in targets.iter().zip(prev) {
            match e {
                Some(e) if e.formula => {
                    let _ = calc.f.set_formula(sheet, cell(*k), &e.input[1..]);
                    calc.any = true;
                }
                _ => {
                    if was_formula {
                        calc.f.clear(sheet, single(*k));
                    }
                    calc.f.mark_changed(sheet, cell(*k));
                }
            }
        }
    }
    sh.bump();
    doc.push_event(Some(DocEvent::Invalidated(sheet)));
}
