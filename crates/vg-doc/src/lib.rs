//! Integration layer (owned by WP5, second half: start with overlay/undo/feed, finish after wave 1 merges): the only crate vg-app talks to.
//! Owns the source, the sparse edit overlay (edits survive sort/filter because they are keyed by
//! SOURCE row), the view stack (RowMap), the formula Engine + CellProvider adapter, undo/redo as a
//! command log, background jobs, open dispatch and the save pipeline (SheetFeed over
//! source+overlay+view, temp file + atomic rename; on Windows drop the mmap before replacing).
#![allow(unused_variables)]
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, GridModel, Notifier, Pred, RangeSummary, SearchQuery,
    SheetId, SheetMeta, SortKey,
};

#[derive(Debug)]
pub enum DocError {
    Core(vg_core::CoreError),
    Parse(String),
    Unsupported(String),
}
impl fmt::Display for DocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocError::Core(e) => write!(f, "{e}"),
            DocError::Parse(s) => write!(f, "{s}"),
            DocError::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}
impl std::error::Error for DocError {}
impl From<vg_core::CoreError> for DocError {
    fn from(e: vg_core::CoreError) -> Self {
        DocError::Core(e)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

#[derive(Clone, Debug)]
pub enum SaveFormat {
    Csv { delimiter: u8, bom: bool },
    Xlsx,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SaveScope {
    /// All rows, source order, edits applied.
    WholeSheet,
    /// Only rows in the current filter, in current sort order.
    CurrentView,
}

#[derive(Debug, Clone)]
pub enum JobResult {
    ViewChanged,
    Stats(Box<ColumnStats>),
    Summary(RangeSummary),
    Saved(PathBuf),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub enum DocEvent {
    IndexProgress {
        sheet: SheetId,
        fraction: f32,
    },
    RowsGrown(SheetId),
    JobProgress {
        id: JobId,
        fraction: f32,
    },
    JobDone {
        id: JobId,
        result: JobResult,
    },
    /// New search hits in VIEW coordinates (appended; discovery order).
    SearchHits {
        id: JobId,
        hits: Vec<CellRef>,
    },
    Invalidated(SheetId),
}

pub struct Document {
    _private: (),
}

impl Document {
    /// By extension + magic. CSV/TSV return immediately (index continues in background).
    pub fn open(path: &Path, notify: Arc<dyn Notifier>) -> Result<Document, DocError> {
        todo!()
    }
    pub fn new_empty(notify: Arc<dyn Notifier>) -> Document {
        todo!()
    }
    pub fn path(&self) -> Option<&Path> {
        todo!()
    }
    pub fn sheets(&self) -> Vec<SheetMeta> {
        todo!()
    }
    pub fn grid(&self, sheet: SheetId) -> Arc<dyn GridModel> {
        todo!()
    }
    /// Features the file has that this version will drop when saving as XLSX (show before save).
    pub fn dropped_on_save(&self) -> Vec<String> {
        todo!()
    }
    /// `input` follows Excel entry rules (vg_numfmt::parse_entry): '=' starts a formula.
    pub fn set_cell(
        &mut self,
        sheet: SheetId,
        view_row: u64,
        col: Col,
        input: &str,
    ) -> Result<(), DocError> {
        todo!()
    }
    pub fn paste_tsv(&mut self, sheet: SheetId, at: (u64, Col), tsv: &str) -> Result<(), DocError> {
        todo!()
    }
    pub fn clear_range(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        todo!()
    }
    pub fn fill_down(&mut self, sheet: SheetId, range: CellRange) -> Result<(), DocError> {
        todo!()
    }
    pub fn set_numfmt(
        &mut self,
        sheet: SheetId,
        range: CellRange,
        code: &str,
    ) -> Result<(), DocError> {
        todo!()
    }
    pub fn undo(&mut self) -> bool {
        todo!()
    }
    pub fn redo(&mut self) -> bool {
        todo!()
    }
    pub fn is_dirty(&self) -> bool {
        todo!()
    }
    pub fn sort(&mut self, sheet: SheetId, keys: Vec<SortKey>) -> JobId {
        todo!()
    }
    pub fn filter(&mut self, sheet: SheetId, pred: Pred) -> JobId {
        todo!()
    }
    pub fn clear_view(&mut self, sheet: SheetId) {
        todo!()
    }
    pub fn search(&mut self, sheet: SheetId, q: SearchQuery) -> JobId {
        todo!()
    }
    pub fn column_stats(&mut self, sheet: SheetId, col: Col) -> JobId {
        todo!()
    }
    pub fn selection_summary(&mut self, sheet: SheetId, range: CellRange) -> JobId {
        todo!()
    }
    pub fn save(&mut self, path: &Path, format: SaveFormat, scope: SaveScope) -> JobId {
        todo!()
    }
    pub fn cancel(&self, job: JobId) {
        todo!()
    }
    /// Drained by the UI every frame in which it was woken.
    pub fn poll(&mut self) -> Vec<DocEvent> {
        todo!()
    }
}
