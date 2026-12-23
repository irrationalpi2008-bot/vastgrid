//! Cell / range / row / column / multi-range selection and keyboard navigation.
use vg_core::{CellRange, CellRef, Col, Shape};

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

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Cursor {
    pub row: u64,
    pub col: Col,
}

impl Cursor {
    /// Shorthand constructor.
    pub fn new(row: u64, col: Col) -> Self {
        Cursor { row, col }
    }
}

/// Cell / range / row / column / multi-range selection with an active cell.
///
/// The primary range spans `anchor` (where the selection started) and `active` (the corner that
/// Shift+Arrow, Shift+click and dragging move and the view follows). `extra` holds additional
/// ranges added with Ctrl+click, as `(anchor, active)` pairs.
///
/// The *active cell* (highlighted, opened by F2 and typing, shown in the formula bar, moved from
/// by plain arrows) is [`Self::active_cell`]: `cursor` when set, else the `anchor`. As in Excel
/// the active cell stays where the selection started while it is extended (Shift+Arrow,
/// Shift+click, a drag, Ctrl+Shift+Arrow, a header drag). `cursor` lets the active cell sit
/// elsewhere inside the primary range, so a range stays whole while Enter/Tab walk through it
/// and Shift+Space / Ctrl+Space / Ctrl+A keep the active cell where it was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub active: Cursor,
    pub anchor: Cursor,
    pub extra: Vec<(Cursor, Cursor)>,
    /// The active cell when it is not the `anchor`. Always inside the primary range
    /// `anchor..=active` and never equal to `anchor` (every method restores this; `None` means
    /// the active cell is `anchor`).
    pub cursor: Option<Cursor>,
}

fn normalise(a: Cursor, b: Cursor) -> (Cursor, Cursor) {
    (
        Cursor::new(a.row.min(b.row), a.col.min(b.col)),
        Cursor::new(a.row.max(b.row), a.col.max(b.col)),
    )
}

fn clamp_to(c: Cursor, shape: Shape) -> Cursor {
    Cursor::new(
        c.row.min(shape.rows.saturating_sub(1)),
        c.col.min(shape.cols.saturating_sub(1)),
    )
}

fn inside(c: Cursor, (a, b): (Cursor, Cursor)) -> bool {
    (a.row..=b.row).contains(&c.row) && (a.col..=b.col).contains(&c.col)
}

impl Selection {
    /// A single selected cell.
    pub fn cell(row: u64, col: Col) -> Self {
        let c = Cursor::new(row, col);
        Selection {
            active: c,
            anchor: c,
            extra: Vec::new(),
            cursor: None,
        }
    }

    /// The active cell: `cursor` when set, else the `anchor` of the primary range.
    pub fn active_cell(&self) -> Cursor {
        self.cursor.unwrap_or(self.anchor)
    }

    /// One cell is selected.
    pub fn is_single(&self) -> bool {
        self.extra.is_empty() && self.anchor == self.active && self.cursor.is_none()
    }

    /// Makes the selection respect merged cells: a single selected cell inside a merge moves
    /// to its top-left cell; a larger selection grows to cover every merge it touches.
    pub fn fit_merges(&mut self, merges: &[CellRange]) {
        if merges.is_empty() {
            return;
        }
        let hit = |m: &CellRange, c: Cursor| {
            (m.r0..=m.r1).contains(&c.row) && (m.c0..=m.c1).contains(&c.col)
        };
        let single = self.extra.is_empty() && self.anchor == self.active && self.cursor.is_none();
        if single {
            if let Some(m) = merges.iter().find(|m| hit(m, self.anchor)) {
                if (m.r0, m.c0) != (self.anchor.row, self.anchor.col) {
                    *self = Selection::cell(m.r0, m.c0);
                }
            }
            return;
        }
        let (mut a, mut b) = self.bounds();
        let before = (a, b);
        loop {
            let mut changed = false;
            for m in merges {
                let touches = m.r0 <= b.row && a.row <= m.r1 && m.c0 <= b.col && a.col <= m.c1;
                if touches {
                    let (na, nb) = (
                        Cursor::new(a.row.min(m.r0), a.col.min(m.c0)),
                        Cursor::new(b.row.max(m.r1), b.col.max(m.c1)),
                    );
                    if (na, nb) != (a, b) {
                        (a, b) = (na, nb);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        if (a, b) != before {
            let act = self.active_cell();
            self.anchor = a;
            self.active = b;
            self.cursor = (act != a).then_some(act);
            self.settle_cursor();
        }
    }

    /// Drops `cursor` when it left the primary range or coincides with `anchor`.
    fn settle_cursor(&mut self) {
        if let Some(c) = self.cursor {
            if c == self.anchor || !inside(c, self.bounds()) {
                self.cursor = None;
            }
        }
    }

    /// `shift` extends the range. Ctrl+Arrow jump-to-data-edge asks `edge(from, key)`; the app
    /// runs those jumps on a background `EdgeSeeker` and passes `|from, _| from` here. Page size
    /// comes from the viewport.
    ///
    /// Without `shift` the move starts from the active cell, the selection collapses to the new
    /// cell and any extra ranges are dropped. With `shift` the `active` corner moves and the
    /// anchor (and with it the active cell) stays; an active cell moved inside the range by
    /// Enter/Tab stays put while it is still inside.
    ///
    /// Home goes to the first column, End to the last column of the row, Ctrl+Home to A1 and
    /// Ctrl+End to the last row and column.
    pub fn handle_key(
        &mut self,
        key: NavKey,
        shift: bool,
        shape: Shape,
        page_rows: u64,
        edge: &dyn Fn(Cursor, NavKey) -> Cursor,
    ) {
        if shape.rows == 0 || shape.cols == 0 {
            *self = Selection::default();
            return;
        }
        let last_row = shape.rows - 1;
        let last_col = shape.cols - 1;
        let a = clamp_to(
            if shift {
                self.active
            } else {
                self.active_cell()
            },
            shape,
        );
        let page = page_rows.max(1);
        let next = match key {
            NavKey::Up => Cursor::new(a.row.saturating_sub(1), a.col),
            NavKey::Down => Cursor::new(a.row.saturating_add(1).min(last_row), a.col),
            NavKey::Left => Cursor::new(a.row, a.col.saturating_sub(1)),
            NavKey::Right => Cursor::new(a.row, a.col.saturating_add(1).min(last_col)),
            NavKey::PageUp => Cursor::new(a.row.saturating_sub(page), a.col),
            NavKey::PageDown => Cursor::new(a.row.saturating_add(page).min(last_row), a.col),
            NavKey::Home => Cursor::new(a.row, 0),
            NavKey::End => Cursor::new(a.row, last_col),
            NavKey::CtrlHome => Cursor::new(0, 0),
            NavKey::CtrlEnd => Cursor::new(last_row, last_col),
            NavKey::CtrlUp | NavKey::CtrlDown | NavKey::CtrlLeft | NavKey::CtrlRight => {
                clamp_to(edge(a, key), shape)
            }
        };
        if shift {
            self.active = next;
            self.anchor = clamp_to(self.anchor, shape);
            self.cursor = self.cursor.map(|c| clamp_to(c, shape));
            self.settle_cursor();
        } else {
            *self = Selection::cell(next.row, next.col);
        }
    }

    /// Normalised primary range as (top-left, bottom-right).
    pub fn bounds(&self) -> (Cursor, Cursor) {
        normalise(self.anchor, self.active)
    }

    /// Primary range as a `vg_core::CellRange`.
    pub fn range(&self) -> CellRange {
        let (a, b) = self.bounds();
        CellRange::new(
            CellRef {
                row: a.row,
                col: a.col,
            },
            CellRef {
                row: b.row,
                col: b.col,
            },
        )
    }

    /// Every selected range, normalised, extra ranges first and the primary range last.
    pub fn ranges(&self) -> impl Iterator<Item = (Cursor, Cursor)> + '_ {
        self.extra
            .iter()
            .map(|&(a, b)| normalise(a, b))
            .chain(std::iter::once(self.bounds()))
    }

    /// Whether `(row, col)` is in any selected range.
    pub fn contains(&self, row: u64, col: Col) -> bool {
        self.ranges().any(|r| inside(Cursor::new(row, col), r))
    }

    /// Mouse selection: `extend` (Shift+click, dragging) selects from the active cell to here,
    /// keeping the active cell (as in Excel, an active cell that Enter/Tab or Ctrl+A moved away
    /// from the anchor becomes the new anchor); `add` (Ctrl) keeps the current ranges and starts
    /// a new one; otherwise the selection becomes this single cell.
    pub fn click(&mut self, row: u64, col: Col, extend: bool, add: bool) {
        let c = Cursor::new(row, col);
        if extend {
            if let Some(cur) = self.cursor.take() {
                self.anchor = cur;
            }
            self.active = c;
        } else if add {
            self.extra.push((self.anchor, self.active));
            self.anchor = c;
            self.active = c;
            self.cursor = None;
        } else {
            *self = Selection::cell(row, col);
        }
    }

    /// Selects whole rows `r0..=r1` (row header click/drag); `r0` is the anchor end and the
    /// active cell is in its first column.
    pub fn select_rows(&mut self, r0: u64, r1: u64, shape: Shape) {
        let last_col = shape.cols.saturating_sub(1);
        self.extra.clear();
        self.anchor = Cursor::new(r0, 0);
        self.active = Cursor::new(r1, last_col);
        self.cursor = None;
    }

    /// Selects whole columns `c0..=c1` (column header click/drag); the active cell is the first
    /// row of `c0` (callers dragging leftwards set `anchor.col` / `active.col` afterwards).
    pub fn select_cols(&mut self, c0: Col, c1: Col, shape: Shape) {
        let last_row = shape.rows.saturating_sub(1);
        self.extra.clear();
        self.anchor = Cursor::new(0, c0);
        self.active = Cursor::new(last_row, c1);
        self.cursor = None;
    }

    /// Selects the whole table (corner click, Ctrl+A). The active cell stays where it was.
    pub fn select_all(&mut self, shape: Shape) {
        let cur = clamp_to(self.active_cell(), shape);
        self.extra.clear();
        self.anchor = Cursor::new(0, 0);
        self.active = Cursor::new(shape.rows.saturating_sub(1), shape.cols.saturating_sub(1));
        self.cursor = Some(cur);
        self.settle_cursor();
    }

    /// True when some range covers every column of `row` (row header highlight).
    pub fn is_full_row(&self, row: u64, shape: Shape) -> bool {
        shape.cols > 0
            && self.ranges().any(|(a, b)| {
                a.col == 0 && b.col + 1 >= shape.cols && (a.row..=b.row).contains(&row)
            })
    }

    /// True when some range covers every row of `col` (column header highlight).
    pub fn is_full_col(&self, col: Col, shape: Shape) -> bool {
        shape.rows > 0
            && self.ranges().any(|(a, b)| {
                a.row == 0 && b.row + 1 >= shape.rows && (a.col..=b.col).contains(&col)
            })
    }

    /// Whether `row` intersects any range (header tint).
    pub fn touches_row(&self, row: u64) -> bool {
        self.ranges().any(|(a, b)| (a.row..=b.row).contains(&row))
    }

    /// Whether `col` intersects any range (header tint).
    pub fn touches_col(&self, col: Col) -> bool {
        self.ranges().any(|(a, b)| (a.col..=b.col).contains(&col))
    }

    /// Number of cells in all ranges (saturating; overlaps counted twice).
    pub fn cell_count(&self) -> u64 {
        self.ranges()
            .map(|(a, b)| (b.row - a.row + 1).saturating_mul((b.col - a.col + 1) as u64))
            .fold(0u64, u64::saturating_add)
    }

    /// Shift+Space: every row spanned by the primary range (and by each extra range) becomes a
    /// full-width row selection. The active cell does not move.
    ///
    /// The `active` corner keeps its row and goes to the far end: column 0 when the range was
    /// dragged leftwards, else the last column (so a following Shift+Up/Down grows the rows and
    /// the full width is kept).
    pub fn select_entire_rows(&mut self, shape: Shape) {
        if shape.rows == 0 || shape.cols == 0 {
            *self = Selection::default();
            return;
        }
        self.clamp(shape);
        let cur = self.active_cell();
        let last_col = shape.cols - 1;
        let widen = |anchor: &mut Cursor, active: &mut Cursor| {
            let (a, b) = if active.col < anchor.col {
                (last_col, 0)
            } else {
                (0, last_col)
            };
            anchor.col = a;
            active.col = b;
        };
        widen(&mut self.anchor, &mut self.active);
        for (a, b) in &mut self.extra {
            widen(a, b);
        }
        self.cursor = Some(cur);
        self.settle_cursor();
    }

    /// Ctrl+Space: every column spanned by the primary range (and by each extra range) becomes
    /// a full-height column selection. The active cell does not move; the `active` corner keeps
    /// its column and goes to row 0 when the range was dragged upwards, else to the last row
    /// (see [`Self::select_entire_rows`]).
    pub fn select_entire_cols(&mut self, shape: Shape) {
        if shape.rows == 0 || shape.cols == 0 {
            *self = Selection::default();
            return;
        }
        self.clamp(shape);
        let cur = self.active_cell();
        let last_row = shape.rows - 1;
        let heighten = |anchor: &mut Cursor, active: &mut Cursor| {
            let (a, b) = if active.row < anchor.row {
                (last_row, 0)
            } else {
                (0, last_row)
            };
            anchor.row = a;
            active.row = b;
        };
        heighten(&mut self.anchor, &mut self.active);
        for (a, b) in &mut self.extra {
            heighten(a, b);
        }
        self.cursor = Some(cur);
        self.settle_cursor();
    }

    /// Applies a finished jump (an `EdgeMove` from the background seeker): without `extend` the
    /// selection collapses to `target` (clamped) and extra ranges are dropped; with `extend` the
    /// `active` corner moves to `target` and the anchor and active cell stay, as in
    /// [`Self::handle_key`].
    pub fn jump_to(&mut self, target: Cursor, extend: bool, shape: Shape) {
        if shape.rows == 0 || shape.cols == 0 {
            *self = Selection::default();
            return;
        }
        let next = clamp_to(target, shape);
        if extend {
            self.active = next;
            self.anchor = clamp_to(self.anchor, shape);
            self.cursor = self.cursor.map(|c| clamp_to(c, shape));
            self.settle_cursor();
        } else {
            *self = Selection::cell(next.row, next.col);
        }
    }

    /// Enter / Shift+Enter (`drow = +-1`) and Tab / Shift+Tab (`dcol = +-1`).
    ///
    /// With a single-cell selection the active cell just moves by `(drow, dcol)`, clamped to
    /// the table, and the selection collapses to it.
    ///
    /// Otherwise the active cell walks *within* the primary range and every range stays
    /// selected, as in Excel: Tab moves row-major and Enter column-major. Past the last cell of
    /// the primary range it continues in the next selected range (Ctrl+click ranges, in the
    /// order they were added), wrapping around; with a single range it wraps back to its
    /// top-left (backwards: to the previous range's last cell).
    pub fn advance(&mut self, drow: i64, dcol: i64, shape: Shape) {
        if shape.rows == 0 || shape.cols == 0 {
            *self = Selection::default();
            return;
        }
        self.clamp(shape);
        let (tl, br) = self.bounds();
        let cur = self.active_cell();
        if tl == br && self.extra.is_empty() {
            let r = (cur.row as i128 + drow as i128).clamp(0, shape.rows as i128 - 1);
            let c = (cur.col as i128 + dcol as i128).clamp(0, shape.cols as i128 - 1);
            *self = Selection::cell(r as u64, c as Col);
            return;
        }
        // One step in reading order: row-major for Tab, column-major for Enter.
        let (step, row_major) = if dcol != 0 {
            (dcol.signum() as i128, true)
        } else {
            (drow.signum() as i128, false)
        };
        let h = (br.row - tl.row) as i128 + 1;
        let w = (br.col - tl.col) as i128 + 1;
        let (r, c) = ((cur.row - tl.row) as i128, (cur.col - tl.col) as i128);
        let idx = if row_major { r * w + c } else { c * h + r } + step;
        let n = h * w;
        if (0..n).contains(&idx) || self.extra.is_empty() {
            let idx = idx.rem_euclid(n);
            let (r, c) = if row_major {
                (idx / w, idx % w)
            } else {
                (idx % h, idx / h)
            };
            self.cursor = Some(Cursor::new(tl.row + r as u64, tl.col + c as Col));
            self.settle_cursor();
            return;
        }
        // Continue in the next (or previous) range: ranges rotate so that one becomes primary.
        let old = (self.anchor, self.active);
        let next = if step > 0 {
            let next = self.extra.remove(0);
            self.extra.push(old);
            next
        } else {
            let next = self.extra.pop().unwrap_or(old);
            self.extra.insert(0, old);
            next
        };
        self.anchor = next.0;
        self.active = next.1;
        let (tl, br) = self.bounds();
        self.cursor = Some(if step > 0 { tl } else { br });
        self.settle_cursor();
    }

    /// Clamps every cursor to the table (after a filter shrinks it).
    pub fn clamp(&mut self, shape: Shape) {
        self.active = clamp_to(self.active, shape);
        self.anchor = clamp_to(self.anchor, shape);
        for (a, b) in &mut self.extra {
            *a = clamp_to(*a, shape);
            *b = clamp_to(*b, shape);
        }
        self.cursor = self.cursor.map(|c| clamp_to(c, shape));
        self.settle_cursor();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn selection_snaps_to_merged_cells() {
        let m = CellRange {
            r0: 2,
            c0: 1,
            r1: 4,
            c1: 2,
        };
        let mut s = Selection::cell(3, 2);
        s.fit_merges(&[m]);
        assert_eq!(
            s,
            Selection::cell(2, 1),
            "a click inside goes to the top-left cell"
        );
        let mut s = Selection::cell(0, 0);
        s.fit_merges(&[m]);
        assert_eq!(s, Selection::cell(0, 0));
        // A range touching a merge grows to cover it (repeatedly, for chained merges).
        let m2 = CellRange {
            r0: 4,
            c0: 2,
            r1: 6,
            c1: 4,
        };
        let mut s = Selection::cell(0, 0);
        s.active = Cursor::new(2, 1);
        s.fit_merges(&[m, m2]);
        assert_eq!(s.bounds(), (Cursor::new(0, 0), Cursor::new(6, 4)));
    }

    use super::*;

    fn shape() -> Shape {
        Shape {
            rows: 100,
            cols: 10,
            rows_exact: true,
        }
    }

    fn no_edge(c: Cursor, _k: NavKey) -> Cursor {
        c
    }

    /// Data edge mock: every column has data up to row 49.
    fn edge(c: Cursor, k: NavKey) -> Cursor {
        match k {
            NavKey::CtrlDown => Cursor::new(if c.row < 49 { 49 } else { 99 }, c.col),
            NavKey::CtrlUp => Cursor::new(0, c.col),
            NavKey::CtrlRight => Cursor::new(c.row, 1_000),
            NavKey::CtrlLeft => Cursor::new(c.row, 0),
            _ => c,
        }
    }

    #[test]
    fn navigation_table() {
        use NavKey::*;
        // (start, key, shift, expected active, expected anchor)
        type Pos = (u64, Col);
        let cases: &[(Pos, NavKey, bool, Pos, Pos)] = &[
            ((5, 5), Up, false, (4, 5), (4, 5)),
            ((0, 5), Up, false, (0, 5), (0, 5)),
            ((99, 5), Down, false, (99, 5), (99, 5)),
            ((5, 0), Left, false, (5, 0), (5, 0)),
            ((5, 9), Right, false, (5, 9), (5, 9)),
            ((5, 5), Right, true, (5, 6), (5, 5)),
            ((5, 5), PageDown, false, (25, 5), (25, 5)),
            ((90, 5), PageDown, false, (99, 5), (99, 5)),
            ((10, 5), PageUp, true, (0, 5), (10, 5)),
            ((5, 5), Home, false, (5, 0), (5, 0)),
            ((5, 5), End, true, (5, 9), (5, 5)),
            ((5, 5), CtrlHome, false, (0, 0), (0, 0)),
            ((5, 5), CtrlEnd, true, (99, 9), (5, 5)),
            ((5, 5), CtrlDown, false, (49, 5), (49, 5)),
            ((49, 5), CtrlDown, true, (99, 5), (49, 5)),
            ((5, 5), CtrlRight, false, (5, 9), (5, 9)),
            ((5, 5), CtrlLeft, false, (5, 0), (5, 0)),
            ((5, 5), CtrlUp, false, (0, 5), (0, 5)),
        ];
        for &(start, key, shift, act, anc) in cases {
            let mut s = Selection::cell(start.0, start.1);
            s.handle_key(key, shift, shape(), 20, &edge);
            assert_eq!(
                (s.active, s.anchor),
                (Cursor::new(act.0, act.1), Cursor::new(anc.0, anc.1)),
                "{key:?} shift={shift} from {start:?}"
            );
        }
    }

    #[test]
    fn shift_then_plain_collapses() {
        let mut s = Selection::cell(3, 3);
        s.handle_key(NavKey::Down, true, shape(), 10, &no_edge);
        s.handle_key(NavKey::Right, true, shape(), 10, &no_edge);
        assert_eq!(s.bounds(), (Cursor::new(3, 3), Cursor::new(4, 4)));
        assert_eq!(s.cell_count(), 4);
        assert_eq!(
            s.active_cell(),
            Cursor::new(3, 3),
            "Excel: the anchor stays active"
        );
        // A plain arrow moves from the active cell (the anchor), not from the corner.
        s.handle_key(NavKey::Down, false, shape(), 10, &no_edge);
        assert_eq!(s, Selection::cell(4, 3));
    }

    #[test]
    fn extending_keeps_the_active_cell_at_the_anchor() {
        let sh = shape();
        // Shift+Arrow grows and shrinks from the anchor; the corner moves.
        let mut s = Selection::cell(5, 5);
        s.handle_key(NavKey::Down, true, sh, 10, &no_edge);
        s.handle_key(NavKey::Down, true, sh, 10, &no_edge);
        s.handle_key(NavKey::Up, true, sh, 10, &no_edge);
        assert_eq!(s.bounds(), (Cursor::new(5, 5), Cursor::new(6, 5)));
        assert_eq!(s.active, Cursor::new(6, 5));
        assert_eq!(s.active_cell(), Cursor::new(5, 5));
        // Upwards past the anchor flips the range around it.
        s.handle_key(NavKey::Up, true, sh, 10, &no_edge);
        s.handle_key(NavKey::Up, true, sh, 10, &no_edge);
        assert_eq!(s.bounds(), (Cursor::new(4, 5), Cursor::new(5, 5)));
        assert_eq!(s.active_cell(), Cursor::new(5, 5));
        // Shift+click and drags.
        let mut s = Selection::cell(1, 1);
        s.click(2, 2, true, false);
        s.click(3, 3, true, false);
        assert_eq!(s.bounds(), (Cursor::new(1, 1), Cursor::new(3, 3)));
        assert_eq!(s.active_cell(), Cursor::new(1, 1));
        // Ctrl+Shift+Arrow (a finished jump) extends from the corner.
        s.jump_to(Cursor::new(49, 3), true, sh);
        assert_eq!(s.bounds(), (Cursor::new(1, 1), Cursor::new(49, 3)));
        assert_eq!(s.active_cell(), Cursor::new(1, 1));
        // Header clicks: the first row / column of the clicked one.
        s.select_cols(4, 6, sh);
        assert_eq!(s.active_cell(), Cursor::new(0, 4));
        s.select_rows(8, 3, sh);
        assert_eq!(s.active_cell(), Cursor::new(8, 0));
        assert_eq!(s.bounds(), (Cursor::new(3, 0), Cursor::new(8, 9)));
    }

    #[test]
    fn enter_after_a_drag_starts_at_the_anchor() {
        let sh = shape();
        // Drag B2 -> C3: Enter walks B2 -> B3 -> C2 -> C3 -> B2.
        let mut s = Selection::cell(1, 1);
        s.click(2, 2, true, false);
        let mut seen = vec![s.active_cell()];
        for _ in 0..4 {
            s.advance(1, 0, sh);
            seen.push(s.active_cell());
        }
        let c = Cursor::new;
        assert_eq!(seen, [c(1, 1), c(2, 1), c(1, 2), c(2, 2), c(1, 1)]);
        assert_eq!(s.bounds(), (c(1, 1), c(2, 2)));
        // Shift+click after Enter moved the active cell re-anchors there, like Excel.
        s.advance(1, 0, sh);
        assert_eq!(s.active_cell(), c(2, 1));
        s.click(5, 5, true, false);
        assert_eq!(s.bounds(), (c(2, 1), c(5, 5)));
        assert_eq!(s.active_cell(), c(2, 1));
    }

    #[test]
    fn advance_cycles_through_every_range() {
        let sh = shape();
        let c = Cursor::new;
        // A1:A2 (Ctrl+click) then the single cell C5 as primary.
        let mut s = Selection::cell(0, 0);
        s.click(1, 0, true, false);
        s.click(4, 2, false, true);
        assert_eq!(s.extra.len(), 1);
        let mut seen = Vec::new();
        for _ in 0..4 {
            s.advance(1, 0, sh);
            seen.push(s.active_cell());
            assert_eq!(s.cell_count(), 3, "no range is dropped");
        }
        assert_eq!(seen, [c(0, 0), c(1, 0), c(4, 2), c(0, 0)]);
        // Backwards from A1: the previous range's last cell.
        s.advance(-1, 0, sh);
        assert_eq!(s.active_cell(), c(4, 2));
        s.advance(0, -1, sh);
        assert_eq!(s.active_cell(), c(1, 0));
        assert_eq!(s.cell_count(), 3);
    }

    #[test]
    fn empty_table_resets() {
        let mut s = Selection::cell(3, 3);
        s.handle_key(NavKey::Down, false, Shape::default(), 10, &no_edge);
        assert_eq!(s, Selection::default());
    }

    #[test]
    fn multi_range_and_headers() {
        let sh = shape();
        let mut s = Selection::cell(1, 1);
        s.click(3, 2, true, false);
        s.click(10, 5, false, true);
        assert_eq!(s.extra.len(), 1);
        assert!(s.contains(2, 2));
        assert!(s.contains(10, 5));
        assert!(!s.contains(5, 5));
        assert_eq!(s.cell_count(), 7);
        assert!(s.touches_row(2) && s.touches_col(5) && !s.touches_col(7));
        s.select_rows(4, 6, sh);
        assert!(s.is_full_row(5, sh) && !s.is_full_row(7, sh));
        assert!(!s.is_full_col(0, sh));
        s.select_cols(2, 2, sh);
        assert!(s.is_full_col(2, sh) && !s.is_full_row(0, sh));
        s.select_all(sh);
        assert!(s.is_full_row(99, sh) && s.is_full_col(9, sh));
        assert_eq!(s.range().rows(), 100);
        s.click(7, 7, false, false);
        assert_eq!(s, Selection::cell(7, 7));
        let mut s = Selection::cell(99, 9);
        s.extra.push((Cursor::new(50, 1), Cursor::new(80, 1)));
        s.clamp(Shape {
            rows: 10,
            cols: 3,
            rows_exact: true,
        });
        assert_eq!(s.active, Cursor::new(9, 2));
        assert_eq!(s.extra[0].1, Cursor::new(9, 1));
    }

    #[test]
    fn entire_rows_and_cols() {
        let sh = shape();
        let mut s = Selection::cell(5, 3);
        s.select_entire_rows(sh);
        assert_eq!(s.active, Cursor::new(5, 9), "the corner is at the far end");
        assert_eq!(
            s.active_cell(),
            Cursor::new(5, 3),
            "the active cell stays put"
        );
        assert_eq!(s.bounds(), (Cursor::new(5, 0), Cursor::new(5, 9)));
        assert!(s.is_full_row(5, sh) && !s.is_full_row(6, sh));
        // Shift+Down then grows full rows; Shift+Right keeps the full width.
        let mut t = s.clone();
        t.handle_key(NavKey::Down, true, sh, 10, &no_edge);
        assert_eq!(t.bounds(), (Cursor::new(5, 0), Cursor::new(6, 9)));
        t.handle_key(NavKey::Right, true, sh, 10, &no_edge);
        assert!(t.is_full_row(5, sh) && t.is_full_row(6, sh));
        assert_eq!(t.active_cell(), Cursor::new(5, 3));
        let mut t = Selection::cell(5, 3);
        t.select_entire_cols(sh);
        t.handle_key(NavKey::Down, true, sh, 10, &no_edge);
        assert!(t.is_full_col(3, sh), "Shift+Down keeps the full height");

        // Range dragged down-right: the corner keeps its row and lands on the last column.
        let mut s = Selection::cell(2, 1);
        s.click(4, 6, true, false);
        s.extra.push((Cursor::new(20, 2), Cursor::new(21, 2)));
        s.select_entire_rows(sh);
        assert_eq!(s.active, Cursor::new(4, 9));
        assert_eq!(s.anchor, Cursor::new(2, 0));
        assert_eq!(s.active_cell(), Cursor::new(2, 1));
        assert!(s.is_full_row(3, sh) && s.is_full_row(21, sh) && !s.is_full_row(5, sh));

        let mut s = Selection::cell(7, 4);
        s.click(3, 4, true, false);
        s.select_entire_cols(sh);
        assert_eq!(
            s.active,
            Cursor::new(0, 4),
            "dragged upwards: the corner stays on top"
        );
        assert_eq!(s.active_cell(), Cursor::new(7, 4));
        assert_eq!(s.bounds(), (Cursor::new(0, 4), Cursor::new(99, 4)));
        assert!(s.is_full_col(4, sh) && !s.is_full_col(5, sh));
        // Shift+Space after Ctrl+Space: the whole table, active cell unchanged.
        s.select_entire_rows(sh);
        assert_eq!(s.bounds(), (Cursor::new(0, 0), Cursor::new(99, 9)));
        assert_eq!(s.active_cell(), Cursor::new(7, 4));
        // A plain arrow moves from the active cell, not from the corner.
        s.handle_key(NavKey::Down, false, sh, 10, &no_edge);
        assert_eq!(s, Selection::cell(8, 4));

        let mut s = Selection::cell(1, 1);
        s.select_entire_cols(Shape::default());
        assert_eq!(s, Selection::default());
    }

    #[test]
    fn select_all_keeps_active_cell() {
        let sh = shape();
        let mut s = Selection::cell(7, 3);
        s.select_all(sh);
        assert_eq!(s.bounds(), (Cursor::new(0, 0), Cursor::new(99, 9)));
        assert_eq!(s.active_cell(), Cursor::new(7, 3));
        // Shift+Arrow grows from the corner and keeps the active cell inside.
        s.handle_key(NavKey::Up, true, sh, 10, &no_edge);
        assert_eq!(s.bounds(), (Cursor::new(0, 0), Cursor::new(98, 9)));
        assert_eq!(s.active_cell(), Cursor::new(7, 3));
        // The cursor never equals the anchor and is dropped once it falls outside.
        let mut s = Selection::cell(0, 0);
        s.select_all(sh);
        assert_eq!(s.cursor, None);
        let mut s = Selection::cell(50, 5);
        s.select_all(sh);
        s.clamp(Shape {
            rows: 10,
            cols: 3,
            rows_exact: true,
        });
        assert_eq!(s.active_cell(), Cursor::new(9, 2));
        // Shift+click after Ctrl+A selects from the active cell, like Excel.
        let mut s = Selection::cell(5, 5);
        s.select_all(sh);
        s.click(2, 2, true, false);
        assert_eq!(s.bounds(), (Cursor::new(2, 2), Cursor::new(5, 5)));
        assert_eq!(s.active_cell(), Cursor::new(5, 5));
    }

    #[test]
    fn jump_to_moves_or_extends() {
        let sh = shape();
        let mut s = Selection::cell(5, 5);
        s.extra.push((Cursor::new(1, 1), Cursor::new(2, 2)));
        s.jump_to(Cursor::new(40, 5), true, sh);
        assert_eq!(
            (s.anchor, s.active),
            (Cursor::new(5, 5), Cursor::new(40, 5))
        );
        assert_eq!(s.extra.len(), 1);
        s.jump_to(Cursor::new(1_000, 50), false, sh);
        assert_eq!(s, Selection::cell(99, 9));
        // Extending keeps an inner active cell while it stays inside the range.
        let mut s = Selection::cell(5, 5);
        s.select_entire_rows(sh);
        s.jump_to(Cursor::new(30, 9), true, sh);
        assert_eq!(s.bounds(), (Cursor::new(5, 0), Cursor::new(30, 9)));
        assert_eq!(s.active_cell(), Cursor::new(5, 5));
        s.jump_to(Cursor::new(1_000, 50), false, sh);
        assert_eq!(s, Selection::cell(99, 9));
        s.jump_to(Cursor::new(1, 1), false, Shape::default());
        assert_eq!(s, Selection::default());
    }

    #[test]
    fn advance_single_cell_moves_and_clamps() {
        let sh = shape();
        let mut s = Selection::cell(5, 5);
        s.advance(1, 0, sh);
        assert_eq!(s, Selection::cell(6, 5));
        s.advance(0, -1, sh);
        assert_eq!(s, Selection::cell(6, 4));
        let mut s = Selection::cell(99, 9);
        s.advance(1, 1, sh);
        assert_eq!(s, Selection::cell(99, 9));
        let mut s = Selection::cell(0, 0);
        s.advance(-1, -1, sh);
        assert_eq!(s, Selection::cell(0, 0));
    }

    #[test]
    fn advance_walks_inside_range() {
        let sh = shape();
        // 2x2 range B2:C3 (rows 1..=2, cols 1..=2), active at the top-left.
        let range = |s: &Selection| s.ranges().next();
        let mut s = Selection::cell(1, 1);
        s.click(2, 2, true, false);
        assert_eq!(s.active_cell(), Cursor::new(1, 1));
        // Tab is row-major: (1,1) (1,2) (2,1) (2,2) (1,1).
        let mut tabs = Vec::new();
        for _ in 0..4 {
            s.advance(0, 1, sh);
            let a = s.active_cell();
            tabs.push((a.row, a.col));
            assert_eq!(range(&s), Some((Cursor::new(1, 1), Cursor::new(2, 2))));
            assert!(s.contains(1, 1) && s.contains(2, 2) && !s.contains(3, 3));
        }
        assert_eq!(tabs, [(1, 2), (2, 1), (2, 2), (1, 1)]);
        // Enter is column-major: (1,1) -> (2,1) -> (1,2) -> (2,2) -> (1,1).
        let mut enters = Vec::new();
        for _ in 0..4 {
            s.advance(1, 0, sh);
            let a = s.active_cell();
            enters.push((a.row, a.col));
        }
        assert_eq!(enters, [(2, 1), (1, 2), (2, 2), (1, 1)]);
        // Shift+Enter / Shift+Tab wrap backwards.
        s.advance(-1, 0, sh);
        assert_eq!(s.active_cell(), Cursor::new(2, 2));
        s.advance(0, -1, sh);
        assert_eq!(s.active_cell(), Cursor::new(2, 1));
        assert!(s.extra.is_empty());
        assert_eq!(s.bounds(), (Cursor::new(1, 1), Cursor::new(2, 2)));
        assert_eq!(s.cell_count(), 4);
        // A plain click ends the walk.
        s.click(50, 5, false, false);
        s.advance(1, 0, sh);
        assert_eq!(s, Selection::cell(51, 5));
    }
}
