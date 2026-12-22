//! Ctrl++ / Ctrl+- dialog: insert or delete entire rows or columns for the selection.
use egui::Key;
use vg_core::CellRange;

/// Insert or delete.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InsDelKind {
    Insert,
    Delete,
}

/// The structural edit chosen.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InsDelOp {
    InsertRows { at: u64, count: u64 },
    DeleteRows { at: u64, count: u64 },
    InsertCols { at: u32, count: u32 },
    DeleteCols { at: u32, count: u32 },
}

/// What the dialog asked for this frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InsDelOutcome {
    None,
    Apply(InsDelOp),
    Cancel,
}

/// The op for a whole-row or whole-column selection (no dialog needed, like Excel), else `None`.
pub fn direct_op(
    kind: InsDelKind,
    range: CellRange,
    full_rows: bool,
    full_cols: bool,
) -> Option<InsDelOp> {
    if full_rows {
        Some(rows_op(kind, range))
    } else if full_cols {
        Some(cols_op(kind, range))
    } else {
        None
    }
}

fn rows_op(kind: InsDelKind, r: CellRange) -> InsDelOp {
    let (at, count) = (r.r0, r.rows());
    match kind {
        InsDelKind::Insert => InsDelOp::InsertRows { at, count },
        InsDelKind::Delete => InsDelOp::DeleteRows { at, count },
    }
}

fn cols_op(kind: InsDelKind, r: CellRange) -> InsDelOp {
    let (at, count) = (r.c0, r.cols());
    match kind {
        InsDelKind::Insert => InsDelOp::InsertCols { at, count },
        InsDelKind::Delete => InsDelOp::DeleteCols { at, count },
    }
}

/// Dialog state: entire row(s) or entire column(s) for `range`.
#[derive(Clone, Debug)]
pub struct InsDelDialog {
    pub kind: InsDelKind,
    pub range: CellRange,
    /// true = entire rows, false = entire columns.
    pub rows: bool,
}

impl InsDelDialog {
    /// A dialog for `range`, starting on "Entire row".
    pub fn new(kind: InsDelKind, range: CellRange) -> Self {
        InsDelDialog {
            kind,
            range,
            rows: true,
        }
    }

    /// The op for the current choice.
    pub fn op(&self) -> InsDelOp {
        if self.rows {
            rows_op(self.kind, self.range)
        } else {
            cols_op(self.kind, self.range)
        }
    }

    /// Draws the dialog body (the app wraps it in an `egui::Window`). Enter = OK, Esc = Cancel.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> InsDelOutcome {
        let verb = match self.kind {
            InsDelKind::Insert => "Insert",
            InsDelKind::Delete => "Delete",
        };
        ui.label(verb);
        ui.radio_value(&mut self.rows, true, "Entire row");
        ui.radio_value(&mut self.rows, false, "Entire column");
        ui.add_space(6.0);
        let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        let mut out = InsDelOutcome::None;
        ui.horizontal(|ui| {
            if ui.button("OK").clicked() || enter {
                out = InsDelOutcome::Apply(self.op());
            }
            if ui.button("Cancel").clicked() || esc {
                out = InsDelOutcome::Cancel;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::CellRef;

    fn range(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
        CellRange::new(CellRef { row: r0, col: c0 }, CellRef { row: r1, col: c1 })
    }

    #[test]
    fn direct_ops() {
        let r = range(4, 2, 6, 3);
        use InsDelKind::*;
        assert_eq!(
            direct_op(Insert, r, true, false),
            Some(InsDelOp::InsertRows { at: 4, count: 3 })
        );
        assert_eq!(
            direct_op(Delete, r, true, true),
            Some(InsDelOp::DeleteRows { at: 4, count: 3 })
        );
        assert_eq!(
            direct_op(Insert, r, false, true),
            Some(InsDelOp::InsertCols { at: 2, count: 2 })
        );
        assert_eq!(
            direct_op(Delete, r, false, true),
            Some(InsDelOp::DeleteCols { at: 2, count: 2 })
        );
        assert_eq!(direct_op(Delete, r, false, false), None);
    }

    #[test]
    fn dialog_op_follows_choice() {
        let mut d = InsDelDialog::new(InsDelKind::Delete, range(9, 0, 9, 0));
        assert_eq!(d.op(), InsDelOp::DeleteRows { at: 9, count: 1 });
        d.rows = false;
        assert_eq!(d.op(), InsDelOp::DeleteCols { at: 0, count: 1 });
        d.kind = InsDelKind::Insert;
        assert_eq!(d.op(), InsDelOp::InsertCols { at: 0, count: 1 });
    }
}
