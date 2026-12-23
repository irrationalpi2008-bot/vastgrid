//! Virtualization math: scroll position as `(u64 row, f32 sub-row offset)`, column layout with
//! frozen columns, hit testing and scrollbar geometry. Everything is pure and headless.
//!
//! Coordinates: all `x`/`y` values are widget-local pixels, where `(0, 0)` is the top-left of the
//! whole grid widget (the corner above the row-number gutter). The column header occupies
//! `0..header_h` vertically, the gutter `0..gutter_w` horizontally; data cells start at
//! `(gutter_w, header_h)`. `Viewport::size_px` is the size of the whole widget (excluding any
//! scrollbars, which the caller lays out outside of it).
use std::ops::Range;
use std::sync::Arc;
use vg_core::{Col, Shape};

/// Scroll position without f32 precision loss: 100M rows x 20 px = 2e9 px does not fit an f32.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Viewport {
    pub first_row: u64,
    /// Pixels the first row is scrolled up, 0 <= y_off < row_h.
    pub y_off: f32,
    /// First scrollable column (always >= `GridMetrics::frozen_cols`).
    pub first_col: Col,
    /// Pixels `first_col` is scrolled left, 0 <= x_off < its width.
    pub x_off: f32,
    /// Size of the whole grid widget (header and gutter included, scrollbars excluded).
    pub size_px: (f32, f32),
}

/// Rows taller than `GridMetrics::row_h` (auto-fit to a larger font or wrapped text): sparse,
/// sorted by row, with prefix sums so any row's top is found in O(log k) for k tall rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowExtras {
    rows: Vec<u64>,
    extra: Vec<f32>,
    /// `prefix[i]` = sum of `extra[..i]`.
    prefix: Vec<f64>,
}

impl RowExtras {
    /// From `(row, extra px)` pairs in any order (non-positive extras are dropped; a row given
    /// twice keeps the last).
    pub fn new(mut pairs: Vec<(u64, f32)>) -> RowExtras {
        pairs.retain(|p| p.1 > 0.0 && p.1.is_finite());
        pairs.sort_by_key(|p| p.0);
        pairs.dedup_by(|b, a| {
            let same = a.0 == b.0;
            if same {
                a.1 = b.1;
            }
            same
        });
        let mut prefix = Vec::with_capacity(pairs.len() + 1);
        let mut acc = 0.0f64;
        prefix.push(0.0);
        for p in &pairs {
            acc += p.1 as f64;
            prefix.push(acc);
        }
        RowExtras {
            rows: pairs.iter().map(|p| p.0).collect(),
            extra: pairs.iter().map(|p| p.1).collect(),
            prefix,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Extra height of `row` in px.
    pub fn of(&self, row: u64) -> f32 {
        match self.rows.binary_search(&row) {
            Ok(i) => self.extra[i],
            Err(_) => 0.0,
        }
    }

    /// Total extra height of the rows before `row`.
    pub fn before(&self, row: u64) -> f64 {
        if self.rows.is_empty() {
            return 0.0;
        }
        self.prefix[self.rows.partition_point(|&r| r < row)]
    }

    /// The `(row, extra)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (u64, f32)> + '_ {
        self.rows.iter().copied().zip(self.extra.iter().copied())
    }
}

#[derive(Clone, Debug)]
pub struct GridMetrics {
    /// Height of a default row; rows may be taller (see `extras`).
    pub row_h: f32,
    /// Taller rows (auto-fit).
    pub extras: Arc<RowExtras>,
    pub header_h: f32,
    pub gutter_w: f32,
    /// Width in px per column (grows lazily; missing = default).
    pub col_w: Vec<f32>,
    pub default_col_w: f32,
    pub frozen_cols: Col,
}

/// Narrowest width a user can resize a column to.
pub const MIN_COL_W: f32 = 8.0;
/// Widest width auto-fit or resizing produces.
pub const MAX_COL_W: f32 = 2000.0;

impl Default for GridMetrics {
    fn default() -> Self {
        GridMetrics {
            row_h: 22.0,
            extras: Arc::default(),
            header_h: 24.0,
            gutter_w: 64.0,
            col_w: Vec::new(),
            default_col_w: 100.0,
            frozen_cols: 0,
        }
    }
}

impl GridMetrics {
    /// Height of row `r` in px.
    pub fn row_height(&self, r: u64) -> f32 {
        self.row_h + self.extras.of(r)
    }

    /// Distance from the top of row 0 to the top of `row`, in px.
    pub fn top_of(&self, row: u64) -> f64 {
        row as f64 * self.row_h as f64 + self.extras.before(row)
    }

    /// Height of all `rows` rows, in px.
    pub fn total_height(&self, rows: u64) -> f64 {
        self.top_of(rows)
    }

    /// The row containing the pixel offset `p` from the top of row 0 and `p`'s distance below
    /// that row's top (`p` below 0 is row 0, offset 0).
    pub fn row_at(&self, p: f64) -> (u64, f32) {
        let rh = self.row_h as f64;
        if p <= 0.0 || rh <= 0.0 {
            return (0, 0.0);
        }
        // Every row is at least `row_h` tall, so the row is at or before this guess.
        let guess = (p / rh).floor() as u64;
        if self.extras.is_empty() {
            return (guess, (p - guess as f64 * rh) as f32);
        }
        let (mut lo, mut hi) = (0u64, guess);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if self.top_of(mid) <= p {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        (lo, (p - self.top_of(lo)) as f32)
    }

    /// Width of column `c` in px (the default when it was never resized).
    pub fn col_width(&self, c: Col) -> f32 {
        self.col_w
            .get(c as usize)
            .copied()
            .unwrap_or(self.default_col_w)
    }

    /// Sets the width of column `c`, clamped to `MIN_COL_W..=MAX_COL_W`; grows `col_w` lazily.
    pub fn set_col_width(&mut self, c: Col, w: f32) {
        let i = c as usize;
        if self.col_w.len() <= i {
            self.col_w.resize(i + 1, self.default_col_w);
        }
        self.col_w[i] = if w.is_finite() {
            w.clamp(MIN_COL_W, MAX_COL_W)
        } else {
            self.default_col_w
        };
    }

    /// Total width of the frozen columns.
    pub fn frozen_width(&self) -> f32 {
        (0..self.frozen_cols).map(|c| self.col_width(c)).sum()
    }

    /// Row-number gutter width that fits `rows` (digits plus an optional `~`), at `digit_px`
    /// per digit, never narrower than 40 px.
    pub fn gutter_for_rows(rows: u64, digit_px: f32) -> f32 {
        let digits = rows.max(1).ilog10() + 1;
        ((digits + 1) as f32 * digit_px + 16.0).max(40.0)
    }
}

/// What lies under a widget-local point (see [`Viewport::hit_zone`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    /// A data cell.
    Cell(u64, Col),
    /// A column header.
    ColHeader(Col),
    /// A row number in the gutter.
    RowHeader(u64),
    /// The top-left corner (select all).
    Corner,
    /// Outside the table (past the last row or column).
    Outside,
}

/// Scrollbar thumb placement along a track (see [`Viewport::v_scrollbar`]).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ScrollbarGeom {
    /// Offset of the thumb from the start of the track in px.
    pub thumb_start: f32,
    /// Thumb length in px (at least the requested minimum, at most the track).
    pub thumb_len: f32,
}

impl Viewport {
    fn data_h(&self, m: &GridMetrics) -> f32 {
        (self.size_px.1 - m.header_h).max(0.0)
    }

    fn data_w(&self, m: &GridMetrics) -> f32 {
        (self.size_px.0 - m.gutter_w).max(0.0)
    }

    /// Rows (including the partly visible last one) to draw.
    pub fn visible_rows(&self, m: &GridMetrics, shape: Shape) -> Range<u64> {
        if shape.rows == 0 || m.row_h <= 0.0 {
            return 0..0;
        }
        let first = self.first_row.min(shape.rows);
        let h = self.y_off as f64 + self.data_h(m) as f64;
        let mut n = (h / m.row_h as f64).ceil() as u64;
        if !m.extras.is_empty() {
            // Taller rows: fewer rows fill the same height (binary search on the row count).
            let base = m.top_of(first);
            let (mut lo, mut hi) = (0u64, n);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if m.top_of(first.saturating_add(mid)) - base >= h {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            n = lo;
        }
        first..first.saturating_add(n).min(shape.rows)
    }

    /// Scrollable columns (from `first_col`) to draw. Frozen columns `0..frozen_cols` are always
    /// drawn in addition and are not part of this range.
    pub fn visible_cols(&self, m: &GridMetrics, shape: Shape) -> Range<Col> {
        let first = self.first_col.max(m.frozen_cols);
        if first >= shape.cols {
            return first.min(shape.cols)..first.min(shape.cols);
        }
        let avail = self.data_w(m) - m.frozen_width();
        let mut acc = -self.x_off;
        let mut c = first;
        while c < shape.cols && acc < avail {
            acc += m.col_width(c);
            c += 1;
        }
        first..c
    }

    /// Rows that fit completely in the data area (the PageUp/PageDown step), at least 1.
    pub fn page_rows(&self, m: &GridMetrics) -> u64 {
        if m.row_h <= 0.0 {
            return 1;
        }
        ((self.data_h(m) / m.row_h).floor() as u64).max(1)
    }

    /// The largest vertical scroll position `(first_row, y_off)`: the last row's bottom edge
    /// touches the bottom of the data area.
    pub fn max_row_pos(&self, m: &GridMetrics, shape: Shape) -> (u64, f32) {
        let data_h = self.data_h(m) as f64;
        let row_h = m.row_h as f64;
        if row_h <= 0.0 || m.total_height(shape.rows) <= data_h {
            return (0, 0.0);
        }
        if !m.extras.is_empty() {
            return m.row_at(m.total_height(shape.rows) - data_h);
        }
        let full = (data_h / row_h).floor();
        let rem = data_h - full * row_h;
        let full = full as u64;
        if rem <= 0.0 {
            (shape.rows - full, 0.0)
        } else {
            (shape.rows - full - 1, (row_h - rem) as f32)
        }
    }

    /// The largest horizontal scroll position `(first_col, x_off)`.
    pub fn max_col_pos(&self, m: &GridMetrics, shape: Shape) -> (Col, f32) {
        let avail = self.data_w(m) - m.frozen_width();
        let mut acc = 0.0f32;
        let mut c = shape.cols;
        while c > m.frozen_cols {
            let w = m.col_width(c - 1);
            if acc + w >= avail {
                return (c - 1, acc + w - avail);
            }
            acc += w;
            c -= 1;
        }
        (m.frozen_cols, 0.0)
    }

    /// Clamps the scroll position to the table (also normalises `first_col >= frozen_cols`).
    pub fn clamp(&mut self, m: &GridMetrics, shape: Shape) {
        if !self.y_off.is_finite() || self.y_off < 0.0 {
            self.y_off = 0.0;
        }
        if m.row_h > 0.0 && self.y_off >= m.row_height(self.first_row) {
            self.y_off = 0.0;
        }
        let (mr, mo) = self.max_row_pos(m, shape);
        if (self.first_row, self.y_off) > (mr, mo) {
            self.first_row = mr;
            self.y_off = mo;
        }
        if !self.x_off.is_finite() || self.x_off < 0.0 {
            self.x_off = 0.0;
        }
        if self.first_col < m.frozen_cols {
            self.first_col = m.frozen_cols;
            self.x_off = 0.0;
        }
        if self.x_off >= m.col_width(self.first_col) {
            self.x_off = 0.0;
        }
        let (mc, mx) = self.max_col_pos(m, shape);
        if (self.first_col, self.x_off) > (mc, mx) {
            self.first_col = mc;
            self.x_off = mx;
        }
    }

    /// Wheel/trackpad scroll by pixels; clamps to the table.
    ///
    /// Positive `dy` scrolls down (content moves up). The arithmetic is done relative to the
    /// current row in f64, so scrolling by 1 px moves exactly 1 px at any row index.
    pub fn scroll_by(&mut self, dx: f32, dy: f32, m: &GridMetrics, shape: Shape) {
        if dy != 0.0 && dy.is_finite() && m.row_h > 0.0 && !m.extras.is_empty() {
            let p = m.top_of(self.first_row) + self.y_off as f64 + dy as f64;
            let (row, off) = m.row_at(p);
            self.first_row = row;
            self.y_off = off.min(m.row_height(row));
        } else if dy != 0.0 && dy.is_finite() && m.row_h > 0.0 {
            let row_h = m.row_h as f64;
            let t = self.y_off as f64 + dy as f64;
            let d = (t / row_h).floor();
            let mut off = t - d * row_h;
            let mut row = self.first_row as i128 + d as i128;
            if off >= row_h {
                off -= row_h;
                row += 1;
            }
            if row < 0 {
                self.first_row = 0;
                self.y_off = 0.0;
            } else {
                self.first_row = row.min(u64::MAX as i128) as u64;
                self.y_off = (off as f32).clamp(0.0, (row_h as f32).max(0.0));
                if self.y_off >= m.row_h {
                    self.y_off = 0.0;
                    self.first_row = self.first_row.saturating_add(1);
                }
            }
        }
        if dx != 0.0 && dx.is_finite() {
            let mut c = self.first_col.max(m.frozen_cols);
            let mut t = self.x_off as f64 + dx as f64;
            if t >= 0.0 {
                while c + 1 < shape.cols && t >= m.col_width(c) as f64 {
                    t -= m.col_width(c) as f64;
                    c += 1;
                }
            } else {
                while t < 0.0 && c > m.frozen_cols {
                    c -= 1;
                    t += m.col_width(c) as f64;
                }
            }
            self.first_col = c;
            self.x_off = t.max(0.0) as f32;
        }
        self.clamp(m, shape);
    }

    /// Jump so `row` is first visible (scrollbar drag, Ctrl+Arrow, Go To). Callers with metrics
    /// should follow up with [`Viewport::clamp`] so the table end stays at the bottom.
    pub fn scroll_to_row(&mut self, row: u64, shape: Shape) {
        self.first_row = row.min(shape.rows.saturating_sub(1));
        self.y_off = 0.0;
    }

    /// Like [`Viewport::scroll_to_row`] followed by [`Viewport::clamp`], except that a target at
    /// or past the last scroll row lands on the true table end ([`Viewport::max_row_pos`],
    /// including its pixel offset), so a thumb dragged to the bottom shows the last row whole.
    pub fn jump_to_row(&mut self, m: &GridMetrics, shape: Shape, row: u64) {
        let (mr, mo) = self.max_row_pos(m, shape);
        if row >= mr {
            self.first_row = mr;
            self.y_off = mo;
        } else {
            self.scroll_to_row(row, shape);
        }
        self.clamp(m, shape);
    }

    /// Scrolls the minimum amount so that cell `(row, col)` is fully visible.
    pub fn ensure_visible(&mut self, m: &GridMetrics, shape: Shape, row: u64, col: Col) {
        let row = row.min(shape.rows.saturating_sub(1));
        if row < self.first_row || (row == self.first_row && self.y_off > 0.0) {
            self.first_row = row;
            self.y_off = 0.0;
        } else if m.row_h > 0.0 && !m.extras.is_empty() {
            let data_h = self.data_h(m) as f64;
            let bottom = m.top_of(row + 1) - m.top_of(self.first_row) - self.y_off as f64;
            if bottom > data_h {
                let (r, off) = m.row_at((m.top_of(row + 1) - data_h).max(0.0));
                self.first_row = r;
                self.y_off = off;
            }
        } else if m.row_h > 0.0 {
            let data_h = self.data_h(m) as f64;
            let row_h = m.row_h as f64;
            // Bottom edge of `row` relative to the top of the data area.
            let bottom = (row - self.first_row + 1) as f64 * row_h - self.y_off as f64;
            if bottom > data_h {
                let full = (data_h / row_h).floor();
                let rem = data_h - full * row_h;
                let full = full as u64;
                if row < full {
                    self.first_row = 0;
                    self.y_off = 0.0;
                } else if rem <= 0.0 {
                    self.first_row = row + 1 - full;
                    self.y_off = 0.0;
                } else {
                    self.first_row = row - full;
                    self.y_off = (row_h - rem) as f32;
                }
            }
        }
        let col = col.min(shape.cols.saturating_sub(1));
        if col >= m.frozen_cols {
            if col < self.first_col || (col == self.first_col && self.x_off > 0.0) {
                self.first_col = col;
                self.x_off = 0.0;
            } else {
                let avail = self.data_w(m) - m.frozen_width();
                let mut right = -self.x_off;
                for c in self.first_col..=col {
                    right += m.col_width(c);
                }
                if right > avail {
                    // Walk back from `col` until the columns no longer fit.
                    let mut acc = 0.0;
                    let mut c = col + 1;
                    while c > m.frozen_cols {
                        let w = m.col_width(c - 1);
                        if acc + w >= avail {
                            self.first_col = c - 1;
                            self.x_off = if c - 1 == col { 0.0 } else { acc + w - avail };
                            break;
                        }
                        acc += w;
                        c -= 1;
                    }
                }
            }
        }
        self.clamp(m, shape);
    }

    /// Thumb position in 0..=1: the middle of `first_row` as a fraction of all rows, so that
    /// `GridModel::row_at_fraction(thumb_fraction())` round-trips exactly to `first_row`.
    pub fn thumb_fraction(&self, shape: Shape) -> f64 {
        if shape.rows == 0 {
            return 0.0;
        }
        ((self.first_row.min(shape.rows - 1) as f64 + 0.5) / shape.rows as f64).clamp(0.0, 1.0)
    }

    /// Scroll position in rows (fractional), from 0 to the maximum position.
    fn row_pos(&self, m: &GridMetrics) -> f64 {
        let frac = if m.row_h > 0.0 {
            (self.y_off / m.row_height(self.first_row)) as f64
        } else {
            0.0
        };
        self.first_row as f64 + frac
    }

    /// Vertical scrollbar thumb geometry for a track of `track_len` px.
    pub fn v_scrollbar(
        &self,
        m: &GridMetrics,
        shape: Shape,
        track_len: f32,
        min_thumb: f32,
    ) -> ScrollbarGeom {
        let total = m.total_height(shape.rows);
        let data_h = self.data_h(m) as f64;
        let track = track_len.max(0.0) as f64;
        let len = if total <= data_h || total <= 0.0 {
            track
        } else {
            (track * data_h / total).clamp((min_thumb as f64).min(track), track)
        };
        let (mr, mo) = self.max_row_pos(m, shape);
        let max = mr as f64
            + if m.row_h > 0.0 {
                (mo / m.row_height(mr)) as f64
            } else {
                0.0
            };
        let p = if max > 0.0 {
            (self.row_pos(m) / max).clamp(0.0, 1.0)
        } else {
            0.0
        };
        ScrollbarGeom {
            thumb_start: (p * (track - len)) as f32,
            thumb_len: len as f32,
        }
    }

    /// Inverse of [`Viewport::v_scrollbar`]: for a thumb dragged to `thumb_start`, the fraction to
    /// pass to `GridModel::row_at_fraction` (the middle of the target row, see
    /// [`Viewport::thumb_fraction`]).
    pub fn drag_fraction(
        &self,
        m: &GridMetrics,
        shape: Shape,
        geom: ScrollbarGeom,
        track_len: f32,
    ) -> f64 {
        if shape.rows == 0 {
            return 0.0;
        }
        let free = (track_len - geom.thumb_len) as f64;
        let p = if free > 0.0 {
            (geom.thumb_start as f64 / free).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (mr, _) = self.max_row_pos(m, shape);
        let target = (p * mr as f64).round();
        ((target + 0.5) / shape.rows as f64).clamp(0.0, 1.0)
    }

    /// Horizontal scrollbar thumb geometry: `(thumb_start, thumb_len)` over the scrollable
    /// columns, measured in column units (cheap for huge column counts).
    pub fn h_scrollbar(
        &self,
        m: &GridMetrics,
        shape: Shape,
        track_len: f32,
        min_thumb: f32,
    ) -> ScrollbarGeom {
        let track = track_len.max(0.0);
        let scrollable = shape.cols.saturating_sub(m.frozen_cols) as f32;
        let (mc, mx) = self.max_col_pos(m, shape);
        let max = (mc - m.frozen_cols.min(mc)) as f32 + mx / m.col_width(mc).max(1.0);
        if scrollable <= 0.0 || max <= 0.0 {
            return ScrollbarGeom {
                thumb_start: 0.0,
                thumb_len: track,
            };
        }
        let visible = (scrollable - max).max(0.0);
        let len = (track * visible / scrollable).clamp(min_thumb.min(track), track);
        let pos = (self.first_col.saturating_sub(m.frozen_cols)) as f32
            + self.x_off / m.col_width(self.first_col).max(1.0);
        ScrollbarGeom {
            thumb_start: (pos / max).clamp(0.0, 1.0) * (track - len),
            thumb_len: len,
        }
    }

    /// Inverse of [`Viewport::h_scrollbar`]: scrolls horizontally so the thumb sits at
    /// `thumb_start`.
    pub fn set_h_from_thumb(
        &mut self,
        m: &GridMetrics,
        shape: Shape,
        thumb_start: f32,
        thumb_len: f32,
        track_len: f32,
    ) {
        let free = track_len - thumb_len;
        let p = if free > 0.0 {
            (thumb_start / free).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (mc, mx) = self.max_col_pos(m, shape);
        let max = (mc - m.frozen_cols.min(mc)) as f32 + mx / m.col_width(mc).max(1.0);
        let pos = p * max;
        let whole = pos.floor();
        self.first_col = m.frozen_cols + whole as Col;
        self.x_off = (pos - whole) * m.col_width(self.first_col);
        self.clamp(m, shape);
    }

    /// Top y of `row` in widget coordinates (meaningful for visible rows).
    pub fn row_top(&self, m: &GridMetrics, row: u64) -> f32 {
        if m.extras.is_empty() {
            let d = row as i128 - self.first_row as i128;
            return m.header_h + (d as f64 * m.row_h as f64 - self.y_off as f64) as f32;
        }
        let d = m.top_of(row) - m.top_of(self.first_row);
        m.header_h + (d - self.y_off as f64) as f32
    }

    /// Left x of `col` in widget coordinates: frozen columns are fixed, scrollable columns move
    /// with `first_col`/`x_off` (columns left of `first_col` get negative offsets).
    pub fn col_left(&self, m: &GridMetrics, col: Col) -> f32 {
        if col < m.frozen_cols {
            return m.gutter_w + (0..col).map(|c| m.col_width(c)).sum::<f32>();
        }
        let base = m.gutter_w + m.frozen_width() - self.x_off;
        let first = self.first_col.max(m.frozen_cols);
        if col >= first {
            base + (first..col).map(|c| m.col_width(c)).sum::<f32>()
        } else {
            base - (col..first).map(|c| m.col_width(c)).sum::<f32>()
        }
    }

    /// Data cell under widget-local `(x, y)`, or None over the header/gutter. Does not clamp to
    /// the table (use [`Viewport::hit_zone`] for that).
    pub fn hit_test(&self, m: &GridMetrics, x: f32, y: f32) -> Option<(u64, Col)> {
        if x < m.gutter_w || y < m.header_h || m.row_h <= 0.0 {
            return None;
        }
        let dy = (y - m.header_h) as f64 + self.y_off as f64;
        let row = if m.extras.is_empty() {
            self.first_row
                .checked_add((dy / m.row_h as f64).floor() as u64)?
        } else {
            m.row_at(m.top_of(self.first_row) + dy).0
        };
        Some((row, self.col_at_x(m, x)?))
    }

    fn col_at_x(&self, m: &GridMetrics, x: f32) -> Option<Col> {
        let mut left = m.gutter_w;
        for c in 0..m.frozen_cols {
            let w = m.col_width(c);
            if x < left + w {
                return Some(c);
            }
            left += w;
        }
        let mut c = self.first_col.max(m.frozen_cols);
        let mut left = left - self.x_off;
        // Bounded: each step advances by at least MIN_COL_W (or the default width).
        loop {
            let w = m.col_width(c).max(1.0);
            if x < left + w {
                return Some(c);
            }
            left += w;
            c = c.checked_add(1)?;
        }
    }

    /// Classifies a widget-local point, clamped to the table's shape.
    pub fn hit_zone(&self, m: &GridMetrics, shape: Shape, x: f32, y: f32) -> Hit {
        let in_header = y < m.header_h;
        let in_gutter = x < m.gutter_w;
        if in_header && in_gutter {
            return Hit::Corner;
        }
        let row = if in_header || m.row_h <= 0.0 {
            None
        } else {
            let dy = (y - m.header_h) as f64 + self.y_off as f64;
            Some(if m.extras.is_empty() {
                self.first_row
                    .saturating_add((dy / m.row_h as f64).floor() as u64)
            } else {
                m.row_at(m.top_of(self.first_row) + dy).0
            })
        };
        let col = if in_gutter { None } else { self.col_at_x(m, x) };
        match (row, col) {
            (None, Some(c)) if c < shape.cols => Hit::ColHeader(c),
            (Some(r), None) if r < shape.rows => Hit::RowHeader(r),
            (Some(r), Some(c)) if r < shape.rows && c < shape.cols => Hit::Cell(r, c),
            _ => Hit::Outside,
        }
    }

    /// Column whose right edge is within `tol` px of `x` (for resize handles), considering frozen
    /// and visible scrollable columns.
    pub fn col_edge_at(&self, m: &GridMetrics, shape: Shape, x: f32, tol: f32) -> Option<Col> {
        let mut right = m.gutter_w;
        for c in 0..m.frozen_cols.min(shape.cols) {
            right += m.col_width(c);
            if (x - right).abs() <= tol {
                return Some(c);
            }
        }
        let clip = m.gutter_w + m.frozen_width();
        for c in self.visible_cols(m, shape) {
            let r = self.col_left(m, c) + m.col_width(c);
            if r > clip && (x - r).abs() <= tol {
                return Some(c);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(rows: u64, cols: Col) -> Shape {
        Shape {
            rows,
            cols,
            rows_exact: true,
        }
    }

    fn metrics() -> GridMetrics {
        GridMetrics {
            row_h: 20.0,
            extras: Default::default(),
            header_h: 20.0,
            gutter_w: 50.0,
            col_w: Vec::new(),
            default_col_w: 100.0,
            frozen_cols: 0,
        }
    }

    /// Rows 2 and 5 are 20 and 40 px taller than the 20 px default.
    fn tall() -> GridMetrics {
        GridMetrics {
            extras: Arc::new(RowExtras::new(vec![(5, 40.0), (2, 20.0)])),
            ..metrics()
        }
    }

    #[test]
    fn row_extras_prefix_sums() {
        let e = RowExtras::new(vec![(5, 40.0), (2, 20.0), (9, 0.0), (2, 25.0)]);
        assert_eq!(
            e.len(),
            2,
            "zero extras are dropped, a repeated row keeps the last"
        );
        assert_eq!((e.of(2), e.of(5), e.of(3)), (25.0, 40.0, 0.0));
        assert_eq!((e.before(0), e.before(3), e.before(6)), (0.0, 25.0, 65.0));
    }

    #[test]
    fn tall_rows_positions_and_lookup() {
        let m = tall();
        assert_eq!(m.row_height(2), 40.0);
        assert_eq!(m.top_of(3), 3.0 * 20.0 + 20.0);
        assert_eq!(m.top_of(6), 6.0 * 20.0 + 60.0);
        // Row at pixel offset: the boundaries and the inside of a tall row.
        assert_eq!(m.row_at(0.0), (0, 0.0));
        assert_eq!(m.row_at(39.0), (1, 19.0));
        assert_eq!(m.row_at(40.0), (2, 0.0));
        assert_eq!(m.row_at(79.0), (2, 39.0));
        assert_eq!(m.row_at(80.0), (3, 0.0));
        assert_eq!(m.row_at(m.top_of(6) + 3.0), (6, 3.0));
        for r in 0..30u64 {
            let (row, off) = m.row_at(m.top_of(r) + 0.5);
            assert_eq!((row, off), (r, 0.5), "row {r}");
        }
        let mut v = vp();
        assert_eq!(v.row_top(&m, 3), m.header_h + 80.0);
        assert_eq!(v.hit_test(&m, 60.0, m.header_h + 70.0), Some((2, 0)));
        assert_eq!(v.hit_test(&m, 60.0, m.header_h + 81.0), Some((3, 0)));
        v.first_row = 2;
        v.y_off = 10.0;
        assert_eq!(v.row_top(&m, 3), m.header_h + 30.0);
        assert_eq!(
            v.hit_zone(&m, shape(100, 3), 10.0, m.header_h + 31.0),
            Hit::RowHeader(3)
        );
    }

    #[test]
    fn tall_rows_scroll_and_fit() {
        let m = tall();
        let mut v = vp();
        // Rows 0..=? fill 400 px of data: 20+20+40+20+20+60+... : fewer rows than uniform.
        let vis = v.visible_rows(&m, shape(100, 3));
        let uniform = v.visible_rows(&metrics(), shape(100, 3));
        assert!(vis.end < uniform.end, "{vis:?} vs {uniform:?}");
        let covered = m.top_of(vis.end) - m.top_of(vis.start);
        assert!(covered >= 400.0 && m.top_of(vis.end - 1) < 400.0);
        // Scrolling by pixels moves exactly that many pixels, through the tall rows.
        v.scroll_by(0.0, 50.0, &m, shape(100, 3));
        assert_eq!((v.first_row, v.y_off), (2, 10.0));
        v.scroll_by(0.0, -10.0, &m, shape(100, 3));
        assert_eq!((v.first_row, v.y_off), (2, 0.0));
        v.scroll_by(0.0, -1.0, &m, shape(100, 3));
        assert_eq!((v.first_row, v.y_off), (1, 19.0));
        // The last row's bottom edge touches the bottom at the maximum position.
        let sh = shape(100, 3);
        let (mr, mo) = v.max_row_pos(&m, sh);
        let mut end = Viewport {
            first_row: mr,
            y_off: mo,
            ..vp()
        };
        end.clamp(&m, sh);
        assert_eq!((end.first_row, end.y_off), (mr, mo));
        let visible = m.top_of(100) - m.top_of(mr) - mo as f64;
        assert!((visible - 400.0).abs() < 0.01, "{visible}");
        // ensure_visible brings a row below the window into view, bottom edge aligned.
        let mut v = vp();
        v.ensure_visible(&m, sh, 20, 0);
        let bottom = m.top_of(21) - m.top_of(v.first_row) - v.y_off as f64;
        assert!((bottom - 400.0).abs() < 0.01, "{bottom}");
        // The scrollbar covers the taller content.
        let a = Viewport::default();
        let g1 = vp().v_scrollbar(&metrics(), sh, 400.0, 10.0);
        let g2 = vp().v_scrollbar(&m, sh, 400.0, 10.0);
        assert!(g2.thumb_len < g1.thumb_len);
        let _ = a;
    }

    fn vp() -> Viewport {
        Viewport {
            size_px: (550.0, 420.0),
            ..Viewport::default()
        }
    }

    #[test]
    fn visible_ranges() {
        let m = metrics();
        let mut v = vp();
        let s = shape(1000, 50);
        assert_eq!(v.visible_rows(&m, s), 0..20);
        assert_eq!(v.visible_cols(&m, s), 0..5);
        v.y_off = 5.0;
        assert_eq!(v.visible_rows(&m, s), 0..21);
        v.x_off = 1.0;
        assert_eq!(v.visible_cols(&m, s), 0..6);
        assert_eq!(v.visible_rows(&m, shape(3, 2)), 0..3);
        assert_eq!(v.visible_cols(&m, shape(3, 2)), 0..2);
        assert_eq!(v.visible_rows(&m, shape(0, 0)), 0..0);
        assert_eq!(v.page_rows(&m), 20);
    }

    #[test]
    fn scroll_and_clamp_ends() {
        let m = metrics();
        let s = shape(100, 3);
        let mut v = vp();
        v.scroll_by(0.0, -50.0, &m, s);
        assert_eq!((v.first_row, v.y_off), (0, 0.0));
        v.scroll_by(0.0, 1.0e9, &m, s);
        assert_eq!((v.first_row, v.y_off), (80, 0.0));
        assert_eq!(v.visible_rows(&m, s), 80..100);
        // Data height not a multiple of the row height.
        v.size_px.1 = 430.0;
        v.scroll_by(0.0, 1.0e9, &m, s);
        assert_eq!((v.first_row, v.y_off), (79, 10.0));
        assert_eq!(v.visible_rows(&m, s), 79..100);
        // Whole table fits.
        let mut v = vp();
        v.scroll_by(0.0, 100.0, &m, shape(5, 3));
        assert_eq!((v.first_row, v.y_off), (0, 0.0));
    }

    #[test]
    fn one_pixel_at_100m_rows() {
        let m = metrics();
        let s = shape(100_000_000, 30);
        let mut v = vp();
        v.first_row = 77_777_777;
        v.scroll_by(0.0, 1.0, &m, s);
        assert_eq!((v.first_row, v.y_off), (77_777_777, 1.0));
        for _ in 0..19 {
            v.scroll_by(0.0, 1.0, &m, s);
        }
        assert_eq!((v.first_row, v.y_off), (77_777_778, 0.0));
        v.scroll_by(0.0, -1.0, &m, s);
        assert_eq!((v.first_row, v.y_off), (77_777_777, 19.0));
    }

    #[test]
    fn horizontal_scroll_with_frozen() {
        let mut m = metrics();
        m.frozen_cols = 1;
        m.set_col_width(2, 50.0);
        let s = shape(10, 10);
        let mut v = vp();
        v.clamp(&m, s);
        assert_eq!(v.first_col, 1);
        v.scroll_by(120.0, 0.0, &m, s);
        assert_eq!((v.first_col, v.x_off), (2, 20.0));
        v.scroll_by(-30.0, 0.0, &m, s);
        assert_eq!((v.first_col, v.x_off), (1, 90.0));
        v.scroll_by(1.0e6, 0.0, &m, s);
        // avail = 500 - 100 = 400; cols 6..10 are 400 px wide.
        assert_eq!((v.first_col, v.x_off), (6, 0.0));
        assert_eq!(v.visible_cols(&m, s), 6..10);
        assert_eq!(v.col_left(&m, 0), 50.0);
        assert_eq!(v.col_left(&m, 6), 150.0);
        assert_eq!(v.col_left(&m, 5), 50.0);
    }

    #[test]
    fn hit_testing() {
        let mut m = metrics();
        m.frozen_cols = 1;
        let s = shape(1000, 10);
        let mut v = vp();
        v.first_row = 500;
        v.y_off = 10.0;
        v.first_col = 3;
        v.x_off = 40.0;
        assert_eq!(v.hit_test(&m, 10.0, 30.0), None);
        assert_eq!(v.hit_test(&m, 60.0, 10.0), None);
        assert_eq!(v.hit_test(&m, 60.0, 25.0), Some((500, 0)));
        assert_eq!(v.hit_test(&m, 60.0, 30.0), Some((501, 0)));
        assert_eq!(v.hit_test(&m, 150.0, 30.0), Some((501, 3)));
        assert_eq!(v.hit_test(&m, 210.0, 30.0), Some((501, 4)));
        assert_eq!(v.hit_zone(&m, s, 1.0, 1.0), Hit::Corner);
        assert_eq!(v.hit_zone(&m, s, 210.0, 1.0), Hit::ColHeader(4));
        assert_eq!(v.hit_zone(&m, s, 1.0, 30.0), Hit::RowHeader(501));
        assert_eq!(v.hit_zone(&m, s, 210.0, 30.0), Hit::Cell(501, 4));
        assert_eq!(v.hit_zone(&m, s, 5000.0, 30.0), Hit::Outside);
        assert_eq!(v.col_edge_at(&m, s, 150.0, 3.0), Some(0));
        assert_eq!(v.col_edge_at(&m, s, 212.0, 3.0), Some(3));
        assert_eq!(v.col_edge_at(&m, s, 180.0, 3.0), None);
        assert_eq!(v.row_top(&m, 501), 30.0);
    }

    #[test]
    fn ensure_visible_scrolls_minimally() {
        let m = metrics();
        let s = shape(1000, 20);
        let mut v = vp();
        v.ensure_visible(&m, s, 10, 2);
        assert_eq!((v.first_row, v.first_col), (0, 0));
        v.ensure_visible(&m, s, 25, 2);
        assert_eq!((v.first_row, v.y_off), (6, 0.0));
        v.ensure_visible(&m, s, 3, 2);
        assert_eq!((v.first_row, v.y_off), (3, 0.0));
        v.ensure_visible(&m, s, 3, 9);
        assert_eq!((v.first_col, v.x_off), (5, 0.0));
        v.ensure_visible(&m, s, 3, 1);
        assert_eq!((v.first_col, v.x_off), (1, 0.0));
        v.ensure_visible(&m, s, 999, 19);
        assert_eq!(v.visible_rows(&m, s).end, 1000);
    }

    #[test]
    fn scrollbar_geometry() {
        let m = metrics();
        let s = shape(100_000_000, 30);
        let mut v = vp();
        let g = v.v_scrollbar(&m, s, 400.0, 24.0);
        assert_eq!(
            g,
            ScrollbarGeom {
                thumb_start: 0.0,
                thumb_len: 24.0
            }
        );
        let (mr, mo) = v.max_row_pos(&m, s);
        v.first_row = mr;
        v.y_off = mo;
        let g = v.v_scrollbar(&m, s, 400.0, 24.0);
        assert!((g.thumb_start - 376.0).abs() < 1e-3);
        let mid = ScrollbarGeom {
            thumb_start: 188.0,
            thumb_len: 24.0,
        };
        let f = v.drag_fraction(&m, s, mid, 400.0);
        let row = (f * s.rows as f64) as u64;
        assert_eq!(row, (mr as f64 * 0.5).round() as u64);
        // Dragging to the very bottom reaches the true end, including the pixel remainder.
        let mut end = vp();
        let free = 400.0 - 24.0;
        let bottom = ScrollbarGeom {
            thumb_start: free,
            thumb_len: 24.0,
        };
        let f = end.drag_fraction(&m, s, bottom, 400.0);
        end.jump_to_row(&m, s, (f * s.rows as f64) as u64);
        assert_eq!((end.first_row, end.y_off), end.max_row_pos(&m, s));
        let small = shape(10, 3);
        let v = vp();
        assert_eq!(v.v_scrollbar(&m, small, 400.0, 24.0).thumb_len, 400.0);
    }

    #[test]
    fn horizontal_scrollbar_roundtrip() {
        let m = metrics();
        let s = shape(10, 100);
        let mut v = vp();
        let g = v.h_scrollbar(&m, s, 500.0, 20.0);
        assert_eq!(g.thumb_start, 0.0);
        assert!((g.thumb_len - 25.0).abs() < 1e-3);
        v.set_h_from_thumb(&m, s, 475.0, g.thumb_len, 500.0);
        assert_eq!(v.visible_cols(&m, s).end, 100);
        v.set_h_from_thumb(&m, s, 0.0, g.thumb_len, 500.0);
        assert_eq!((v.first_col, v.x_off), (0, 0.0));
    }

    #[test]
    fn metrics_helpers() {
        let mut m = metrics();
        m.set_col_width(3, 1.0);
        assert_eq!(m.col_width(3), MIN_COL_W);
        assert_eq!(m.col_width(2), 100.0);
        m.set_col_width(4, f32::NAN);
        assert_eq!(m.col_width(4), 100.0);
        assert!(GridMetrics::gutter_for_rows(100_000_000, 8.0) >= 80.0);
        assert_eq!(GridMetrics::gutter_for_rows(0, 8.0), 40.0);
    }

    #[test]
    fn thumb_fraction_ends() {
        let v = Viewport::default();
        assert_eq!(v.thumb_fraction(shape(0, 0)), 0.0);
        assert!(v.thumb_fraction(shape(10, 1)) < 0.1);
    }
}
