//! Fill-handle geometry and drag math (Excel's small square at the bottom-right of the
//! selection). Pure functions over plain numbers: the app paints the handle and feeds pointer
//! positions in; no egui types here.
use vg_core::{CellRange, Col, Shape};

/// Side of the drawn handle square, in points.
pub const HANDLE_SIZE: f32 = 6.0;
/// Extra points around the handle that still count as hitting it (the square is tiny).
pub const HANDLE_SLOP: f32 = 2.0;

/// Direction a fill drag extends its source in.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FillDir {
    Down,
    Up,
    Right,
    Left,
}

impl FillDir {
    /// Filling up or left (the new cells come before the source).
    pub fn backward(self) -> bool {
        matches!(self, FillDir::Up | FillDir::Left)
    }

    /// Filling down or up.
    pub fn vertical(self) -> bool {
        matches!(self, FillDir::Down | FillDir::Up)
    }
}

/// Bounds `[min_x, min_y, max_x, max_y]` of the drawn handle for a selection whose bottom-right
/// corner is at `corner`: a square that sits mostly inside the selection and pokes out by two
/// points, like Excel's.
pub fn handle_bounds(corner: (f32, f32)) -> [f32; 4] {
    let (x, y) = (corner.0 + 2.0, corner.1 + 2.0);
    [x - HANDLE_SIZE, y - HANDLE_SIZE, x, y]
}

/// Whether `pos` hits the handle drawn at `corner` (the drawn square plus [`HANDLE_SLOP`]).
pub fn handle_hit(corner: (f32, f32), pos: (f32, f32)) -> bool {
    let [x0, y0, x1, y1] = handle_bounds(corner);
    pos.0 >= x0 - HANDLE_SLOP
        && pos.0 <= x1 + HANDLE_SLOP
        && pos.1 >= y0 - HANDLE_SLOP
        && pos.1 <= y1 + HANDLE_SLOP
}

/// The range a fill drag covers when the pointer is over the cell `hover`: `source` extended in
/// one direction (the axis the pointer is farther outside the source on; vertical on a tie) up
/// to and including the hovered row or column. `source` itself while the pointer is inside it.
/// `hover` is clamped to `shape`.
pub fn fill_target(source: CellRange, hover: (u64, Col), shape: Shape) -> CellRange {
    let s = CellRange {
        r0: source.r0.min(source.r1),
        c0: source.c0.min(source.c1),
        r1: source.r0.max(source.r1),
        c1: source.c0.max(source.c1),
    };
    let row = hover.0.min(shape.rows.saturating_sub(1));
    let col = hover.1.min(shape.cols.saturating_sub(1));
    let down = row.saturating_sub(s.r1);
    let up = s.r0.saturating_sub(row);
    let right = u64::from(col.saturating_sub(s.c1));
    let left = u64::from(s.c0.saturating_sub(col));
    let (v, h) = (down.max(up), right.max(left));
    if v == 0 && h == 0 {
        return s;
    }
    if v >= h {
        if down > 0 {
            CellRange { r1: row, ..s }
        } else {
            CellRange { r0: row, ..s }
        }
    } else if right > 0 {
        CellRange { c1: col, ..s }
    } else {
        CellRange { c0: col, ..s }
    }
}

/// The direction `target` extends `source` in; `None` when they are equal or `target` is not a
/// one-direction extension of `source`.
pub fn fill_dir(source: CellRange, target: CellRange) -> Option<FillDir> {
    let same_cols = source.c0 == target.c0 && source.c1 == target.c1;
    let same_rows = source.r0 == target.r0 && source.r1 == target.r1;
    match (same_rows, same_cols) {
        (false, true) if target.r0 == source.r0 && target.r1 > source.r1 => Some(FillDir::Down),
        (false, true) if target.r1 == source.r1 && target.r0 < source.r0 => Some(FillDir::Up),
        (true, false) if target.c0 == source.c0 && target.c1 > source.c1 => Some(FillDir::Right),
        (true, false) if target.c1 == source.c1 && target.c0 < source.c0 => Some(FillDir::Left),
        _ => None,
    }
}

/// How many cells (rows for a vertical fill, columns for a horizontal one) `target` adds to
/// `source`; 0 when it is not an extension.
pub fn fill_added(source: CellRange, target: CellRange) -> u64 {
    match fill_dir(source, target) {
        Some(FillDir::Down | FillDir::Up) => target.rows() - source.rows(),
        Some(FillDir::Right | FillDir::Left) => target.cols() as u64 - source.cols() as u64,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
        CellRange { r0, c0, r1, c1 }
    }

    const SHAPE: Shape = Shape {
        rows: 1000,
        cols: 20,
        rows_exact: true,
    };

    #[test]
    fn handle_hit_covers_the_square_and_a_little_slop() {
        let corner = (100.0, 50.0);
        let [x0, y0, x1, y1] = handle_bounds(corner);
        assert_eq!(x1 - x0, HANDLE_SIZE);
        assert_eq!(y1 - y0, HANDLE_SIZE);
        assert!(handle_hit(corner, ((x0 + x1) / 2.0, (y0 + y1) / 2.0)));
        assert!(handle_hit(corner, (x1 + HANDLE_SLOP, y1 + HANDLE_SLOP)));
        assert!(handle_hit(corner, (x0 - HANDLE_SLOP, y0 - HANDLE_SLOP)));
        assert!(!handle_hit(corner, (x1 + HANDLE_SLOP + 0.5, y1)));
        assert!(!handle_hit(corner, (x0, y0 - HANDLE_SLOP - 0.5)));
        // The middle of the selection's last cell is far away.
        assert!(!handle_hit(corner, (70.0, 40.0)));
    }

    #[test]
    fn drag_inside_the_source_is_no_fill() {
        let s = r(2, 1, 4, 2);
        assert_eq!(fill_target(s, (3, 2), SHAPE), s);
        assert_eq!(fill_target(s, (4, 2), SHAPE), s);
        assert_eq!(fill_target(s, (2, 1), SHAPE), s);
        assert_eq!(fill_dir(s, s), None);
        assert_eq!(fill_added(s, s), 0);
    }

    #[test]
    fn drag_extends_in_one_direction() {
        let s = r(2, 1, 4, 2);
        assert_eq!(fill_target(s, (9, 2), SHAPE), r(2, 1, 9, 2));
        assert_eq!(fill_target(s, (0, 1), SHAPE), r(0, 1, 4, 2));
        assert_eq!(fill_target(s, (3, 7), SHAPE), r(2, 1, 4, 7));
        assert_eq!(fill_target(s, (3, 0), SHAPE), r(2, 0, 4, 2));
        // Diagonal: the farther axis wins, vertical on a tie.
        assert_eq!(fill_target(s, (6, 6), SHAPE), r(2, 1, 4, 6));
        assert_eq!(fill_target(s, (8, 4), SHAPE), r(2, 1, 8, 2));
        assert_eq!(fill_target(s, (6, 4), SHAPE), r(2, 1, 6, 2));
    }

    #[test]
    fn drag_is_clamped_to_the_table() {
        let s = r(2, 1, 4, 2);
        assert_eq!(fill_target(s, (5000, 2), SHAPE), r(2, 1, 999, 2));
        assert_eq!(fill_target(s, (3, 500), SHAPE), r(2, 1, 4, 19));
    }

    #[test]
    fn single_cell_source() {
        let s = r(5, 5, 5, 5);
        assert_eq!(fill_target(s, (5, 5), SHAPE), s);
        assert_eq!(fill_target(s, (6, 5), SHAPE), r(5, 5, 6, 5));
        assert_eq!(fill_target(s, (5, 4), SHAPE), r(5, 4, 5, 5));
    }

    #[test]
    fn direction_and_count() {
        let s = r(2, 1, 4, 2);
        assert_eq!(fill_dir(s, r(2, 1, 9, 2)), Some(FillDir::Down));
        assert_eq!(fill_dir(s, r(0, 1, 4, 2)), Some(FillDir::Up));
        assert_eq!(fill_dir(s, r(2, 1, 4, 7)), Some(FillDir::Right));
        assert_eq!(fill_dir(s, r(2, 0, 4, 2)), Some(FillDir::Left));
        assert_eq!(fill_dir(s, r(2, 1, 9, 7)), None);
        assert_eq!(fill_added(s, r(2, 1, 9, 2)), 5);
        assert_eq!(fill_added(s, r(0, 1, 4, 2)), 2);
        assert_eq!(fill_added(s, r(2, 1, 4, 7)), 5);
        assert_eq!(fill_added(s, r(2, 0, 4, 2)), 1);
        assert!(FillDir::Up.backward() && FillDir::Left.backward());
        assert!(!FillDir::Down.backward() && FillDir::Down.vertical());
        assert!(!FillDir::Right.vertical());
    }
}
