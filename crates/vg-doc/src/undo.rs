//! Undo/redo command log. Every user operation is one `Command` (multi-cell operations are a
//! single grouped command), applied forwards for do/redo and backwards for undo.
use crate::overlay::{CellEdit, Key};
use crate::shared::{Block, DocShared};
use crate::DocEvent;
use std::sync::Arc;
use vg_core::{CellRange, CellRef, Col, SheetId};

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
