//! Moves the data validations and hyperlinks an opened XLSX carries over (`vg_xlsx::KeptParts`)
//! to follow rows and columns that were inserted or deleted.
//!
//! Their addresses are file coordinates; the overlay's axis maps say where each file row and
//! column is now ([`crate::overlay::AxisMap::inverse`]). A range grows when rows are inserted
//! inside it, shrinks when some of its rows are deleted and goes when all of them are, like in
//! Excel. Rows use `Overlay::file_rows`, an open-ended map that records every row edit, also those
//! past the file's last row, so a validation over `A2:A1000` of a 20-row sheet follows an insert at
//! row 5 or at row 500.
use crate::overlay::{AxisMap, Inverse};
use vg_xlsx::{AxisRemap, KeptParts};

/// Where the rows and columns of one sheet's file went (both axes open-ended, so edits past the
/// file's last row count too).
pub(crate) struct SheetRemap {
    rows: Option<Inverse>,
    cols: Option<Inverse>,
}

impl SheetRemap {
    pub(crate) fn new(rows: Option<&AxisMap>, cols: Option<&AxisMap>) -> SheetRemap {
        SheetRemap {
            rows: rows.map(|m| m.inverse()),
            cols: cols.map(|m| m.inverse()),
        }
    }
}

fn narrow(span: Option<(u64, u64)>) -> Option<(u32, u32)> {
    let (a, b) = span?;
    Some((u32::try_from(a).ok()?, u32::try_from(b).unwrap_or(u32::MAX)))
}

impl AxisRemap for SheetRemap {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match &self.rows {
            None => Some((lo, hi)),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi))),
        }
    }

    fn cols(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match &self.cols {
            None => Some((lo, hi)),
            Some(inv) => narrow(inv.span(u64::from(lo), u64::from(hi))),
        }
    }
}

/// `kept` (already limited by `filter_kept` for comments and conditional formats) with the
/// validations and hyperlinks of every edited sheet moved. Validations whose formulas refer to
/// cells are dropped when rows or columns moved: those formulas are not rewritten.
pub(crate) fn adjust_kept(
    kept: KeptParts,
    edited: &[bool],
    remaps: &[Option<SheetRemap>],
) -> KeptParts {
    let mut k = kept;
    for (i, r) in remaps.iter().enumerate() {
        if let (Some(r), true) = (r, edited.get(i).copied().unwrap_or(false)) {
            k = k.remap_sheet(i, r, vg_core::MAX_ROWS_XLSX as u32, vg_core::MAX_COLS_XLSX);
        }
    }
    k.without_reference_validations(edited.iter().any(|e| *e), edited)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_of(m: &AxisMap) -> SheetRemap {
        SheetRemap::new(Some(m), None)
    }

    #[test]
    fn rows_shift_grow_shrink_and_vanish() {
        let mut m = AxisMap::open_identity();
        m.insert(3, 2); // file rows 0 1 2, two new rows, then 3..
        m.delete(7, 2); // deletes logical 7..=8 = file rows 5..=6
        let r = rows_of(&m);
        assert_eq!(r.rows(0, 1), Some((0, 1)));
        assert_eq!(r.rows(1, 4), Some((1, 6)));
        assert_eq!(r.rows(3, 3), Some((5, 5)));
        assert_eq!(r.rows(5, 6), None);
        assert_eq!(r.rows(4, 8), Some((6, 8)));
        assert_eq!(r.rows(5, 8), Some((7, 8)));
        assert_eq!(r.rows(50, 60), Some((50, 60)));
    }

    #[test]
    fn edits_past_the_end_of_the_file() {
        // Delete rows 1..=9 (index): rows below shift up by 9, rows inside go.
        let mut m = AxisMap::open_identity();
        m.delete(1, 9);
        let r = rows_of(&m);
        assert_eq!(r.rows(1, 9), None);
        assert_eq!(r.rows(1, 999), Some((1, 990)));
        assert_eq!(r.rows(99, 99), Some((90, 90)));
        assert_eq!(r.rows(4, 8), None);
        // Insert far below the data.
        let mut m = AxisMap::open_identity();
        m.insert(49, 1);
        let r = rows_of(&m);
        assert_eq!(r.rows(99, 99), Some((100, 100)));
        assert_eq!(r.rows(1, 999), Some((1, 1000)));
    }

    #[test]
    fn open_ended_columns() {
        let mut m = AxisMap::open_identity();
        m.delete(1, 2);
        let r = SheetRemap::new(None, Some(&m));
        assert_eq!(r.cols(0, 0), Some((0, 0)));
        assert_eq!(r.cols(1, 2), None);
        assert_eq!(r.cols(0, 5), Some((0, 3)));
        assert_eq!(r.cols(10, 12), Some((8, 10)));
        assert_eq!(r.rows(3, 9), Some((3, 9)));
    }
}
