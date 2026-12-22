//! Ctrl++ / Ctrl+- dialog: insert or delete entire rows or columns for the selection.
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
    _kind: InsDelKind,
    _range: CellRange,
    _full_rows: bool,
    _full_cols: bool,
) -> Option<InsDelOp> {
    todo!()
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
    pub fn new(kind: InsDelKind, range: CellRange) -> Self {
        InsDelDialog {
            kind,
            range,
            rows: true,
        }
    }

    /// The op for the current choice.
    pub fn op(&self) -> InsDelOp {
        todo!()
    }

    /// Draws the dialog body (the app wraps it in an `egui::Window`).
    pub fn ui(&mut self, _ui: &mut egui::Ui) -> InsDelOutcome {
        todo!()
    }
}
