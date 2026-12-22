//! Data > Sort... dialog: multi-level sort keys (column, order, kind) -> `Vec<SortKey>`.
use vg_core::{Col, SortKey};

/// What the dialog asked for this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum SortOutcome {
    None,
    Apply(Vec<SortKey>),
    Cancel,
}

/// Sort dialog state (one row per level).
#[derive(Clone, Debug)]
pub struct SortDialog {
    _private: (),
}

impl SortDialog {
    /// A dialog with one level on `col`; `headers` names the columns in the pickers.
    pub fn new(_col: Col, _headers: Vec<String>) -> Self {
        todo!()
    }

    /// The keys the dialog currently describes.
    pub fn keys(&self) -> Vec<SortKey> {
        todo!()
    }

    /// Draws the dialog body into `ui` (the app wraps it in an `egui::Window`).
    pub fn ui(&mut self, _ui: &mut egui::Ui) -> SortOutcome {
        todo!()
    }
}
