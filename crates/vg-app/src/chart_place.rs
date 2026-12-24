//! Where a chart's anchor is on screen, and the anchor of a chart dragged elsewhere.
//!
//! Charts are anchored to the sheet's rows. While the sheet is filtered those are not the rows
//! of the grid ([`ShownRows`] maps between them): as in Excel, a chart that moves and sizes with
//! its cells shrinks by the rows hidden under it, one that only moves keeps its size, and one
//! that does neither stays where it is.
use egui::{pos2, vec2, Rect, Vec2};
use vg_core::{
    AnchorMode, AnchorPoint, ChartAnchor, Col, ShownRows, EMU_PER_PX, MAX_COLS_XLSX, MAX_ROWS_XLSX,
};
use vg_grid::{GridMetrics, Viewport};

/// Smallest side of a chart resized with the mouse, in pixels.
pub const MIN_SIDE: f32 = 24.0;

fn px(emu: i64) -> f32 {
    emu as f32 / EMU_PER_PX as f32
}

fn emu(px: f32) -> i64 {
    (f64::from(px) * EMU_PER_PX as f64).round() as i64
}

/// The rows of a chart on the grid, worked out once per change of its anchor or the filter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    anchor: ChartAnchor,
    /// Grid row of the top edge and the offset into it (EMUs).
    top: (u64, i64),
    bottom: Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Bottom {
    /// Grid row of the bottom edge and the offset into it.
    At(u64, i64),
    /// This many rows and EMUs below the top edge.
    Below(u64, i64),
}

/// The edges a drag moves (all of them: the chart itself is moved).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grip {
    pub left: bool,
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
}

impl Grip {
    pub const MOVE: Grip = Grip {
        left: true,
        top: true,
        right: true,
        bottom: true,
    };

    /// The eight handles, with their places on `r`.
    pub fn handles(r: Rect) -> [(Grip, egui::Pos2); 8] {
        let g = |x: f32, y: f32| {
            (
                Grip {
                    left: x == 0.0,
                    right: x == 1.0,
                    top: y == 0.0,
                    bottom: y == 1.0,
                },
                pos2(r.left() + r.width() * x, r.top() + r.height() * y),
            )
        };
        [
            g(0.0, 0.0),
            g(0.5, 0.0),
            g(1.0, 0.0),
            g(0.0, 0.5),
            g(1.0, 0.5),
            g(0.0, 1.0),
            g(0.5, 1.0),
            g(1.0, 1.0),
        ]
    }

    pub fn cursor(&self) -> egui::CursorIcon {
        use egui::CursorIcon as C;
        match (self.left, self.top, self.right, self.bottom) {
            (true, true, true, true) => C::Move,
            (true, true, ..) | (_, _, true, true) => C::ResizeNwSe,
            (true, _, _, true) | (_, true, true, _) => C::ResizeNeSw,
            (true, ..) | (_, _, true, _) => C::ResizeHorizontal,
            _ => C::ResizeVertical,
        }
    }

    pub fn is_move(&self) -> bool {
        *self == Grip::MOVE
    }
}

impl Place {
    pub fn of(anchor: &ChartAnchor, rows: &ShownRows) -> Place {
        let on_grid = |p: &AnchorPoint| {
            let row = u64::from(p.row);
            // A hidden row has no height for the offset to be in.
            let off = if rows.is_shown(row) { p.row_off } else { 0 };
            (rows.above(row), off)
        };
        let from = &anchor.from;
        let top = match anchor.mode {
            AnchorMode::Absolute => (u64::from(from.row), from.row_off),
            _ => on_grid(from),
        };
        let bottom = match &anchor.to {
            None => Bottom::Below(0, anchor.ext.1),
            Some(t) if anchor.mode == AnchorMode::TwoCell || rows.all() => {
                let (r, off) = on_grid(t);
                Bottom::At(r, off)
            }
            Some(t) => Bottom::Below(
                u64::from(t.row.saturating_sub(from.row)),
                t.row_off - from.row_off,
            ),
        };
        Place {
            anchor: *anchor,
            top,
            bottom,
        }
    }

    /// One past the last grid row and column it reaches.
    pub fn extent(&self) -> (u64, Col) {
        let r = match self.bottom {
            Bottom::At(r, _) => r,
            Bottom::Below(n, _) => self.top.0 + n,
        };
        let c = self.anchor.to.map_or(self.anchor.from.col, |t| t.col);
        (r + 1, c.saturating_add(1))
    }

    /// Its rectangle on a grid drawn at `grid`. Not high at all when every row under it is
    /// hidden.
    pub fn rect(&self, vp: &Viewport, m: &GridMetrics, grid: Rect) -> Rect {
        let a = &self.anchor;
        let x0 = vp.col_left(m, a.from.col) + px(a.from.col_off);
        let y0 = vp.row_top(m, self.top.0) + px(self.top.1);
        let x1 = match a.to {
            Some(t) => vp.col_left(m, t.col) + px(t.col_off),
            None => x0 + px(a.ext.0),
        };
        let y1 = match self.bottom {
            Bottom::At(r, off) => vp.row_top(m, r) + px(off),
            Bottom::Below(n, off) => y0 + n as f32 * m.row_h + px(off),
        };
        Rect::from_min_max(
            grid.min + vec2(x0, y0),
            grid.min + vec2(x1.max(x0 + 1.0), y1.max(y0)),
        )
    }

    /// The anchor after its `grip` edges were dragged by `by` pixels. Edges that did not move
    /// keep their cells and offsets; the chart stays on the sheet and at least [`MIN_SIDE`]
    /// wide and high.
    pub fn dragged(&self, grip: Grip, by: Vec2, m: &GridMetrics, rows: &ShownRows) -> ChartAnchor {
        let mut a = self.anchor;
        self.drag_cols(&mut a, grip, by.x, m);
        self.drag_rows(&mut a, grip, by.y, m, rows);
        a
    }

    fn drag_cols(&self, a: &mut ChartAnchor, grip: Grip, dx: f32, m: &GridMetrics) {
        let old = self.anchor;
        let left = f64::from(px(old.from.col_off)) + left_of(m, old.from.col);
        let right = match old.to {
            Some(t) => f64::from(px(t.col_off)) + left_of(m, t.col),
            None => left + f64::from(px(old.ext.0)),
        };
        let end = left_of(m, MAX_COLS_XLSX);
        let (l, r) = drag(left, right, end, grip.left, grip.right, dx);
        if l != left {
            (a.from.col, a.from.col_off) = col_at(m, l);
        }
        match &mut a.to {
            Some(t) if r != right => (t.col, t.col_off) = col_at(m, r),
            Some(_) => {}
            None => a.ext.0 = emu((r - l) as f32),
        }
    }

    fn drag_rows(
        &self,
        a: &mut ChartAnchor,
        grip: Grip,
        dy: f32,
        m: &GridMetrics,
        rows: &ShownRows,
    ) {
        let at = |(r, off): (u64, i64)| m.top_of(r) + f64::from(px(off));
        let top = at(self.top);
        let bottom = match self.bottom {
            Bottom::At(r, off) => at((r, off)),
            Bottom::Below(n, off) => top + n as f64 * f64::from(m.row_h) + f64::from(px(off)),
        };
        // The last row is a sheet row: hidden ones come off the grid.
        let last = match self.anchor.mode {
            AnchorMode::Absolute => MAX_ROWS_XLSX,
            _ => rows.above(MAX_ROWS_XLSX),
        };
        let end = m.top_of(last);
        let (t, b) = drag(top, bottom, end, grip.top, grip.bottom, dy);
        let sheet = |p: f64, grid_rows: bool| {
            let (r, off) = m.row_at(p);
            let row = if grid_rows { rows.nth(r) } else { r };
            (row.min(MAX_ROWS_XLSX) as u32, emu(off))
        };
        if t != top {
            (a.from.row, a.from.row_off) = sheet(t, self.anchor.mode != AnchorMode::Absolute);
        }
        match (&mut a.to, self.bottom) {
            (None, _) => a.ext.1 = emu((b - t) as f32),
            (Some(to), Bottom::At(..)) => {
                if b != bottom {
                    (to.row, to.row_off) = sheet(b, true);
                }
            }
            // Its size in rows of the sheet, hidden or not.
            (Some(to), Bottom::Below(..)) => {
                if t != top || b != bottom {
                    let from =
                        f64::from(a.from.row) * f64::from(m.row_h) + f64::from(px(a.from.row_off));
                    let p = from + (b - t);
                    let row = (p / f64::from(m.row_h)).floor();
                    to.row = (row as u64).min(MAX_ROWS_XLSX) as u32;
                    to.row_off = emu((p - row * f64::from(m.row_h)) as f32);
                }
            }
        }
    }
}

/// Where the edges `lo..hi` go when dragged by `d`, kept in `0..end` and [`MIN_SIDE`] apart.
fn drag(lo: f64, hi: f64, end: f64, move_lo: bool, move_hi: bool, d: f32) -> (f64, f64) {
    let d = f64::from(d);
    let min = f64::from(MIN_SIDE);
    match (move_lo, move_hi) {
        (true, true) => {
            let d = d.min(end - hi).max(-lo);
            (lo + d, hi + d)
        }
        (true, false) if d != 0.0 => ((lo + d).min(hi - min).max(0.0), hi),
        (false, true) if d != 0.0 => (lo, (hi + d).max(lo + min).min(end)),
        _ => (lo, hi),
    }
}

/// Distance from the left of column A to the left of column `c`.
fn left_of(m: &GridMetrics, c: Col) -> f64 {
    let own = (c as usize).min(m.col_w.len());
    let widths: f64 = m.col_w[..own].iter().map(|w| f64::from(*w)).sum();
    widths + (c as usize - own) as f64 * f64::from(m.default_col_w)
}

/// The column at `x` from the left of column A, and the offset into it in EMUs.
fn col_at(m: &GridMetrics, x: f64) -> (Col, i64) {
    let mut left = 0.0;
    for (c, w) in m.col_w.iter().enumerate() {
        let w = f64::from(*w);
        if x < left + w {
            return (c as Col, emu((x - left) as f32));
        }
        left += w;
    }
    let w = f64::from(m.default_col_w.max(1.0));
    let n = ((x - left) / w).floor().max(0.0);
    let c = (m.col_w.len() as u64 + n as u64).min(u64::from(MAX_COLS_XLSX)) as Col;
    (c, emu((x - left - n * w) as f32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use vg_core::{RowIndex, RowMap};

    struct Rows(Vec<u64>);

    impl RowIndex for Rows {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn get(&self, k: u64) -> u64 {
            self.0[k as usize]
        }
        fn position(&self, _: u64) -> Option<u64> {
            None
        }
    }

    fn metrics() -> GridMetrics {
        GridMetrics {
            row_h: 20.0,
            header_h: 26.0,
            gutter_w: 50.0,
            default_col_w: 100.0,
            col_w: vec![40.0, 160.0],
            ..GridMetrics::default()
        }
    }

    fn all() -> ShownRows {
        ShownRows::new(None, 100)
    }

    /// Rows 0, 5, 10 ... of 100 are shown.
    fn fifth() -> ShownRows {
        let m = RowMap::Mapped(Arc::new(Rows((0..20).map(|r| r * 5).collect())));
        ShownRows::new(Some(m), 100)
    }

    fn rect(a: &ChartAnchor, rows: &ShownRows) -> Rect {
        let grid = Rect::from_min_size(pos2(0.0, 0.0), vec2(2000.0, 2000.0));
        let r = Place::of(a, rows).rect(&Viewport::default(), &metrics(), grid);
        r.translate(-vec2(50.0, 26.0))
    }

    fn close(a: Rect, b: Rect) {
        assert!(
            (a.min - b.min).length() < 0.01 && (a.max - b.max).length() < 0.01,
            "{a:?} {b:?}"
        );
    }

    #[test]
    fn dragging_moves_the_rectangle_by_as_much() {
        let two = ChartAnchor::cells(10, 1, 5, 3);
        let one = ChartAnchor {
            to: None,
            ext: (300 * EMU_PER_PX, 100 * EMU_PER_PX),
            mode: AnchorMode::OneCell,
            ..two
        };
        let modes =
            [AnchorMode::OneCell, AnchorMode::Absolute].map(|mode| ChartAnchor { mode, ..two });
        for a in [two, one, modes[0], modes[1]] {
            for rows in [all(), fifth()] {
                let place = Place::of(&a, &rows);
                let r = rect(&a, &rows);
                let by = vec2(33.5, 47.25);
                let moved = place.dragged(Grip::MOVE, by, &metrics(), &rows);
                close(rect(&moved, &rows), r.translate(by));
                assert_eq!(moved.mode, a.mode);
                // And back to where it was.
                let back = Place::of(&moved, &rows).dragged(Grip::MOVE, -by, &metrics(), &rows);
                close(rect(&back, &rows), r);
                for (g, _) in Grip::handles(r) {
                    let d = place.dragged(g, vec2(30.0, 30.0), &metrics(), &rows);
                    let mut want = r;
                    if g.left {
                        want.min.x += 30.0;
                    }
                    if g.right {
                        want.max.x += 30.0;
                    }
                    if g.top {
                        want.min.y = (want.min.y + 30.0).min(want.max.y - MIN_SIDE).max(0.0);
                    }
                    if g.bottom {
                        want.max.y = (want.max.y + 30.0).max(want.min.y + MIN_SIDE);
                    }
                    close(rect(&d, &rows), want);
                    if !g.left {
                        assert_eq!((d.from.col, d.from.col_off), (a.from.col, a.from.col_off));
                    }
                }
            }
        }
    }

    #[test]
    fn charts_stay_on_the_sheet() {
        let a = ChartAnchor::cells(2, 1, 5, 3);
        let p = Place::of(&a, &all());
        let far = p.dragged(Grip::MOVE, vec2(-1e6, -1e6), &metrics(), &all());
        assert_eq!((far.from.row, far.from.col), (0, 0));
        assert_eq!(rect(&far, &all()).size(), rect(&a, &all()).size());
        let far = p.dragged(Grip::MOVE, vec2(1e9, 1e9), &metrics(), &all());
        let to = far.to.unwrap();
        assert!(u64::from(to.row) <= MAX_ROWS_XLSX && to.col <= MAX_COLS_XLSX);
        assert!(far.from.col < MAX_COLS_XLSX && u64::from(far.from.row) < MAX_ROWS_XLSX);
        let g = Grip {
            top: false,
            left: false,
            ..Grip::MOVE
        };
        let small = p.dragged(g, vec2(-1e6, -1e6), &metrics(), &all());
        assert_eq!(rect(&small, &all()).size(), vec2(MIN_SIDE, MIN_SIDE));
        assert_eq!(p.dragged(Grip::MOVE, Vec2::ZERO, &metrics(), &all()), a);
    }

    #[test]
    fn a_filter_takes_rows_from_under_a_chart() {
        let a = ChartAnchor::cells(10, 2, 15, 3);
        assert_eq!(rect(&a, &all()).height(), 300.0);
        // Rows 10, 15 and 20 are left of rows 10 to 24, on grid rows 2 to 4.
        let r = rect(&a, &fifth());
        assert_eq!((r.top(), r.height()), (40.0, 60.0));
        let keep = ChartAnchor {
            mode: AnchorMode::OneCell,
            ..a
        };
        let r = rect(&keep, &fifth());
        assert_eq!((r.top(), r.height()), (40.0, 300.0));
        let fixed = ChartAnchor {
            mode: AnchorMode::Absolute,
            ..a
        };
        assert_eq!(rect(&fixed, &fifth()), rect(&fixed, &all()));
        // Nothing left under it.
        let gone = ChartAnchor::cells(11, 2, 3, 3);
        assert_eq!(rect(&gone, &fifth()).height(), 0.0);
    }
}
