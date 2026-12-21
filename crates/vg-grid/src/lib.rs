//! Headless grid logic (no egui): virtualization math with u64 rows, selection, column widths,
//! the background ViewportService, clipboard TSV. Owned by WP6. Testable and benchmarkable in CI.
#![allow(unused_variables)]
use std::ops::Range;
use std::sync::Arc;
use vg_core::{CellWindow, Col, GridModel, Notifier, Shape};

/// Scroll position without f32 precision loss: 100M rows x 20 px = 2e9 px does not fit an f32.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Viewport {
    pub first_row: u64,
    /// Pixels the first row is scrolled up, 0 <= y_off < row_h.
    pub y_off: f32,
    pub first_col: Col,
    pub x_off: f32,
    pub size_px: (f32, f32),
}

#[derive(Clone, Debug)]
pub struct GridMetrics {
    pub row_h: f32,
    pub header_h: f32,
    pub gutter_w: f32,
    /// Width in px per column (grows lazily; missing = default).
    pub col_w: Vec<f32>,
    pub default_col_w: f32,
    pub frozen_cols: Col,
}

impl Viewport {
    /// Rows (including the partly visible last one) to draw.
    pub fn visible_rows(&self, m: &GridMetrics, shape: Shape) -> Range<u64> {
        todo!()
    }
    pub fn visible_cols(&self, m: &GridMetrics, shape: Shape) -> Range<Col> {
        todo!()
    }
    /// Wheel/trackpad scroll by pixels; clamps to the table.
    pub fn scroll_by(&mut self, dx: f32, dy: f32, m: &GridMetrics, shape: Shape) {
        todo!()
    }
    /// Jump so `row` is first visible (scrollbar drag, Ctrl+Arrow, Go To).
    pub fn scroll_to_row(&mut self, row: u64, shape: Shape) {
        todo!()
    }
    /// Thumb position in 0..=1.
    pub fn thumb_fraction(&self, shape: Shape) -> f64 {
        todo!()
    }
    pub fn hit_test(&self, m: &GridMetrics, x: f32, y: f32) -> Option<(u64, Col)> {
        todo!()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlUp,
    CtrlDown,
    CtrlLeft,
    CtrlRight,
    CtrlHome,
    CtrlEnd,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub row: u64,
    pub col: Col,
}

/// Cell / range / row / column / multi-range selection with an active cell.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub active: Cursor,
    pub anchor: Cursor,
    pub extra: Vec<(Cursor, Cursor)>,
}

impl Selection {
    /// `shift` extends the range. Ctrl+Arrow jump-to-data-edge asks `edge(from, key)` (vg-doc
    /// provides a cheap scan); page size comes from the viewport.
    pub fn handle_key(
        &mut self,
        key: NavKey,
        shift: bool,
        shape: Shape,
        page_rows: u64,
        edge: &dyn Fn(Cursor, NavKey) -> Cursor,
    ) {
        todo!()
    }
    pub fn bounds(&self) -> (Cursor, Cursor) {
        todo!()
    }
}

/// Grows column widths from sampled cell text (auto-fit); also user resize.
pub fn autofit_width(model: &dyn GridModel, col: Col, sample_rows: u64, char_px: f32) -> f32 {
    todo!()
}

/// Clipboard payload for the selected range (TSV with Excel quoting rules).
pub fn selection_to_tsv(model: &dyn GridModel, sel: &Selection) -> String {
    todo!()
}

/// Dedicated thread that calls `GridModel::fetch` so the UI thread never touches mmap or disk.
/// Requests are generation-tagged; stale blocks keep being drawn until a fresh one arrives.
pub struct ViewportService {
    _private: (),
}

impl ViewportService {
    pub fn new(model: Arc<dyn GridModel>, notify: Arc<dyn Notifier>) -> Self {
        todo!()
    }
    /// Non-blocking. Fetches visible +/- 2 pages (prefetch). Returns the generation number.
    pub fn request(&self, rows: Range<u64>, cols: Range<Col>) -> u64 {
        todo!()
    }
    /// Latest completed window (may be stale or empty; never blocks).
    pub fn latest(&self) -> Arc<CellWindow> {
        todo!()
    }
    /// Model epoch changed (edit/sort/filter): drop caches and refetch.
    pub fn invalidate(&self) {
        todo!()
    }
}

/// GridModel over `vg_core::MemTable` for UI development, tests and benches (no vg-doc needed).
pub struct DemoModel {
    _private: (),
}

impl DemoModel {
    pub fn new(rows: u64, cols: Col) -> Self {
        todo!()
    }
}

impl GridModel for DemoModel {
    fn shape(&self) -> Shape {
        todo!()
    }
    fn col_header(&self, col: Col) -> String {
        todo!()
    }
    fn epoch(&self) -> u64 {
        todo!()
    }
    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow) {
        todo!()
    }
    fn edit_text(&self, row: u64, col: Col) -> String {
        todo!()
    }
}
