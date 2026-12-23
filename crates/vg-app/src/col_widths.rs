//! Custom column widths follow column inserts and deletes, and undo/redo of them.
//!
//! Widths live in the grid (`GridMetrics::col_w`), not in the document, so the app mirrors
//! every column insert/delete in a [`ColWidthLog`] and replays it when the host undoes or
//! redoes a step that changed the column count by the same amount. Row heights are uniform
//! (`GridMetrics::row_h`), so there is nothing to move for rows.
use vg_grid::GridMetrics;

/// One column insert or delete and the widths it removed.
#[derive(Clone, Debug, PartialEq)]
pub struct WidthEdit {
    /// First column touched.
    pub at: u32,
    /// Number of columns inserted or deleted.
    pub count: u32,
    /// True for a delete.
    pub delete: bool,
    /// Widths of the deleted columns (empty for an insert).
    pub removed: Vec<f32>,
}

impl WidthEdit {
    /// Signed change of the column count this edit causes when applied forwards.
    fn delta(&self) -> i64 {
        let n = i64::from(self.count);
        if self.delete {
            -n
        } else {
            n
        }
    }
}

/// Inserts `count` default-width columns at `at`; widths right of it move right.
pub fn insert_widths(m: &mut GridMetrics, at: u32, count: u32) {
    let at = at as usize;
    if at < m.col_w.len() {
        let w = m.default_col_w;
        m.col_w
            .splice(at..at, std::iter::repeat_n(w, count as usize));
    }
}

/// Removes columns `at..at + count`, returning their widths (the default for columns that never
/// had one); widths right of them move left.
pub fn delete_widths(m: &mut GridMetrics, at: u32, count: u32) -> Vec<f32> {
    let removed: Vec<f32> = (at..at.saturating_add(count))
        .map(|c| m.col_width(c))
        .collect();
    let len = m.col_w.len();
    let start = (at as usize).min(len);
    let end = (at as usize).saturating_add(count as usize).min(len);
    m.col_w.drain(start..end);
    removed
}

/// Puts `widths` back at `at` (undo of a delete), shifting the columns right of it.
pub fn restore_widths(m: &mut GridMetrics, at: u32, widths: &[f32]) {
    let at = at as usize;
    if at >= m.col_w.len() && widths.iter().all(|&w| w == m.default_col_w) {
        return; // nothing custom to remember
    }
    if at > m.col_w.len() {
        let d = m.default_col_w;
        m.col_w.resize(at, d);
    }
    m.col_w.splice(at..at, widths.iter().copied());
}

/// Undo/redo stacks of column width edits, in step with the host's own history.
#[derive(Default, Debug)]
pub struct ColWidthLog {
    undo: Vec<WidthEdit>,
    redo: Vec<WidthEdit>,
}

impl ColWidthLog {
    /// Applies a column insert to the widths and records it (a new edit drops the redo stack).
    pub fn insert(&mut self, m: &mut GridMetrics, at: u32, count: u32) {
        insert_widths(m, at, count);
        self.redo.clear();
        self.undo.push(WidthEdit {
            at,
            count,
            delete: false,
            removed: Vec::new(),
        });
    }

    /// Applies a column delete to the widths and records the removed widths.
    pub fn delete(&mut self, m: &mut GridMetrics, at: u32, count: u32) {
        let removed = delete_widths(m, at, count);
        self.redo.clear();
        self.undo.push(WidthEdit {
            at,
            count,
            delete: true,
            removed,
        });
    }

    /// Forgets all history (sheet switched, document replaced).
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// The host undid a step and the column count went from `cols_before` to `cols_after`:
    /// when that is exactly the inverse of the latest recorded edit, reverts its width change.
    pub fn undone(&mut self, m: &mut GridMetrics, cols_before: u32, cols_after: u32) {
        let moved = i64::from(cols_after) - i64::from(cols_before);
        let Some(e) = self.undo.last() else {
            return;
        };
        if moved != -e.delta() {
            return; // not a column edit of ours
        }
        let Some(e) = self.undo.pop() else {
            return;
        };
        if e.delete {
            restore_widths(m, e.at, &e.removed);
        } else {
            delete_widths(m, e.at, e.count);
        }
        self.redo.push(e);
    }

    /// The host redid a step; mirror of [`ColWidthLog::undone`].
    pub fn redone(&mut self, m: &mut GridMetrics, cols_before: u32, cols_after: u32) {
        let moved = i64::from(cols_after) - i64::from(cols_before);
        let Some(e) = self.redo.last() else {
            return;
        };
        if moved != e.delta() {
            return;
        }
        let Some(e) = self.redo.pop() else {
            return;
        };
        if e.delete {
            delete_widths(m, e.at, e.count);
        } else {
            insert_widths(m, e.at, e.count);
        }
        self.undo.push(e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(widths: &[f32]) -> GridMetrics {
        GridMetrics {
            col_w: widths.to_vec(),
            ..GridMetrics::default()
        }
    }

    fn widths(m: &GridMetrics, n: u32) -> Vec<f32> {
        (0..n).map(|c| m.col_width(c)).collect()
    }

    #[test]
    fn insert_shifts_right() {
        let mut m = metrics(&[10.0, 20.0, 30.0]);
        let mut log = ColWidthLog::default();
        log.insert(&mut m, 1, 2);
        assert_eq!(widths(&m, 5), [10.0, 100.0, 100.0, 20.0, 30.0]);
    }

    #[test]
    fn delete_shifts_left_and_drops() {
        let mut m = metrics(&[10.0, 20.0, 30.0, 40.0]);
        let mut log = ColWidthLog::default();
        log.delete(&mut m, 1, 2);
        assert_eq!(widths(&m, 2), [10.0, 40.0]);
        assert_eq!(m.col_w.len(), 2);
    }

    #[test]
    fn undo_redo_restore_exactly() {
        let orig = [10.0, 20.0, 30.0, 40.0];
        let mut m = metrics(&orig);
        let mut log = ColWidthLog::default();
        log.delete(&mut m, 1, 2);
        let after_delete = widths(&m, 2);
        log.insert(&mut m, 0, 1);
        let after_insert = widths(&m, 3);
        // Undo the insert (cols 2 -> 1... counts are what the host reports).
        log.undone(&mut m, 3, 2);
        assert_eq!(widths(&m, 2), after_delete);
        log.undone(&mut m, 2, 4);
        assert_eq!(widths(&m, 4), orig);
        log.redone(&mut m, 4, 2);
        assert_eq!(widths(&m, 2), after_delete);
        log.redone(&mut m, 2, 3);
        assert_eq!(widths(&m, 3), after_insert);
    }

    #[test]
    fn delete_beyond_custom_widths_round_trips() {
        let mut m = metrics(&[10.0]);
        let mut log = ColWidthLog::default();
        log.delete(&mut m, 0, 3);
        assert_eq!(widths(&m, 2), [100.0, 100.0]);
        log.undone(&mut m, 5, 8);
        assert_eq!(widths(&m, 4), [10.0, 100.0, 100.0, 100.0]);
    }

    #[test]
    fn unrelated_shape_change_is_ignored_and_new_edit_clears_redo() {
        let mut m = metrics(&[10.0, 20.0]);
        let mut log = ColWidthLog::default();
        log.insert(&mut m, 0, 1);
        log.undone(&mut m, 3, 3); // a cell edit was undone
        assert_eq!(widths(&m, 3), [100.0, 10.0, 20.0]);
        log.undone(&mut m, 3, 2);
        assert_eq!(widths(&m, 2), [10.0, 20.0]);
        log.delete(&mut m, 0, 1);
        log.redone(&mut m, 1, 2); // redo stack was cleared
        assert_eq!(widths(&m, 1), [20.0]);
    }
}
