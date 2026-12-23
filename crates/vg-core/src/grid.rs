//! UI-facing model. The grid never sees files, overlays or formulas, only display strings.
use crate::addr::Col;
use std::ops::Range;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Shape {
    /// Rows in the current view (after filter); an estimate while `rows_exact` is false.
    pub rows: u64,
    pub cols: Col,
    pub rows_exact: bool,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CellFlags(pub u16);
impl CellFlags {
    pub const NUMBER: CellFlags = CellFlags(1);
    pub const ERROR: CellFlags = CellFlags(1 << 1);
    pub const BOLD: CellFlags = CellFlags(1 << 2);
    pub const ITALIC: CellFlags = CellFlags(1 << 3);
    pub const LEFT: CellFlags = CellFlags(1 << 4);
    pub const CENTER: CellFlags = CellFlags(1 << 5);
    pub const RIGHT: CellFlags = CellFlags(1 << 6);
    pub const EDITED: CellFlags = CellFlags(1 << 7);
    pub const FORMULA: CellFlags = CellFlags(1 << 8);
    /// Value not computed yet (formula still calculating).
    pub const PENDING: CellFlags = CellFlags(1 << 9);
    pub fn contains(self, o: CellFlags) -> bool {
        self.0 & o.0 == o.0
    }
    pub fn insert(&mut self, o: CellFlags) {
        self.0 |= o.0;
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct DisplayCell {
    pub text_start: u32,
    pub text_len: u32,
    pub flags: CellFlags,
    pub color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    /// Index into [`CellWindow::xfs`] of the cell's full format; 0 = the default format (the
    /// common case: nothing beyond `flags`, `color` and `fill` to draw).
    pub xf: u32,
}

/// A merged range of the window and what its top-left cell shows (the merged cell draws that
/// text over the whole range). Coordinates are VIEW coordinates, like the window's.
#[derive(Clone, Debug)]
pub struct MergedDisplay {
    pub range: crate::addr::CellRange,
    pub text: String,
    pub cell: DisplayCell,
}

/// Row-major block of preformatted cells; all strings live in one arena (no per-cell allocs).
#[derive(Clone, Debug, Default)]
pub struct CellWindow {
    pub rows: Range<u64>,
    pub cols: Range<Col>,
    pub text: String,
    pub cells: Vec<DisplayCell>,
    /// Formats cells refer to by `DisplayCell::xf`; entry 0 is always the default format.
    pub xfs: Vec<crate::styles::CellXf>,
    /// Merged ranges that intersect the window (empty for a sorted or filtered view).
    pub merges: Vec<MergedDisplay>,
    /// The model epoch this window was fetched at (set by the viewport service).
    pub epoch: u64,
}

impl CellWindow {
    pub fn new(rows: Range<u64>, cols: Range<Col>) -> Self {
        CellWindow {
            rows,
            cols,
            text: String::new(),
            cells: Vec::new(),
            xfs: vec![crate::styles::CellXf::default()],
            merges: Vec::new(),
            epoch: 0,
        }
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.cells.clear();
        self.xfs.truncate(1);
        if self.xfs.is_empty() {
            self.xfs.push(crate::styles::CellXf::default());
        }
        self.merges.clear();
    }
    /// The full format of a cell of this window; `None` for the default format.
    pub fn xf(&self, cell: &DisplayCell) -> Option<&crate::styles::CellXf> {
        if cell.xf == 0 {
            return None;
        }
        self.xfs.get(cell.xf as usize)
    }
    /// The merged range containing the view cell, if any.
    pub fn merge_at(&self, row: u64, col: Col) -> Option<&MergedDisplay> {
        self.merges.iter().find(|m| {
            m.range.r0 <= row && row <= m.range.r1 && m.range.c0 <= col && col <= m.range.c1
        })
    }
    /// Append the next cell in row-major order.
    pub fn push(&mut self, text: &str, flags: CellFlags) {
        let text_start = self.text.len() as u32;
        self.text.push_str(text);
        self.cells.push(DisplayCell {
            text_start,
            text_len: text.len() as u32,
            flags,
            ..DisplayCell::default()
        });
    }
    pub fn get(&self, row: u64, col: Col) -> Option<(&str, &DisplayCell)> {
        if !self.rows.contains(&row) || !self.cols.contains(&col) {
            return None;
        }
        let ncols = (self.cols.end - self.cols.start) as u64;
        let idx = (row - self.rows.start) * ncols + (col - self.cols.start) as u64;
        let c = self.cells.get(idx as usize)?;
        let s = self
            .text
            .get(c.text_start as usize..(c.text_start + c.text_len) as usize)?;
        Some((s, c))
    }
}

/// Implemented by vg-doc (and by test doubles in vg-grid). `fetch` may block on disk IO
/// (mmap page faults), so only vg-grid's ViewportService thread calls it, never the UI thread.
pub trait GridModel: Send + Sync {
    fn shape(&self) -> Shape;
    fn col_header(&self, col: Col) -> String;
    /// Bumped on any change that invalidates cached windows (edit, sort, filter, row growth).
    fn epoch(&self) -> u64;
    /// Fill `out` (already constructed with the requested ranges) with display cells.
    fn fetch(&self, rows: Range<u64>, cols: Range<Col>, out: &mut CellWindow);
    /// Text for the cell editor / formula bar ("=SUM(A:A)" or the raw text).
    fn edit_text(&self, row: u64, col: Col) -> String;
    /// Suggested column width in characters, from sampled content.
    fn col_width_chars(&self, _col: Col) -> f32 {
        12.0
    }
    /// Scrollbar thumb fraction -> view row. Default is proportional; vg-doc overrides while a CSV
    /// is still indexing (byte-anchored estimate).
    fn row_at_fraction(&self, frac: f64) -> u64 {
        let rows = self.shape().rows;
        ((frac.clamp(0.0, 1.0) * rows as f64) as u64).min(rows.saturating_sub(1))
    }
}
