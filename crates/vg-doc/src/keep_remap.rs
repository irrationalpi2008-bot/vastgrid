//! Moves the data validations and hyperlinks an opened XLSX carries over (`vg_xlsx::KeptParts`)
//! to follow rows and columns that were inserted or deleted.
//!
//! Their addresses are file coordinates; the overlay's axis maps say where each file row and
//! column is now ([`crate::overlay::AxisMap::inverse`]). A range grows when rows are inserted
//! inside it, shrinks when some of its rows are deleted and goes when all of them are, like in
//! Excel. Rows past the file's last row move by the net number of rows inserted or deleted
//! above them, so a validation over `A2:A1000` of a sheet with 20 rows follows an insert at row 5.
//! An edit that is entirely past the last row of the file (no axis map records it) is not seen.
use crate::overlay::{AxisMap, Inverse};
use vg_xlsx::{AxisRemap, KeptParts};

/// Where the rows and columns of one sheet's file went.
pub(crate) struct SheetRemap {
    /// Inverse row map, the logical length it covers and the file's row count.
    rows: Option<(Inverse, u64, u64)>,
    cols: Option<Inverse>,
}

impl SheetRemap {
    /// `file_rows`: the number of rows the file's sheet has (the closed row map covers them).
    pub(crate) fn new(
        rows: Option<&AxisMap>,
        cols: Option<&AxisMap>,
        file_rows: u64,
    ) -> SheetRemap {
        SheetRemap {
            rows: rows.map(|m| (m.inverse(), m.len(), file_rows)),
            cols: cols.map(|m| m.inverse()),
        }
    }
}

fn narrow(span: Option<(u64, u64)>) -> Option<(u32, u32)> {
    let (a, b) = span?;
    Some((
        u32::try_from(a).ok()?,
        u32::try_from(b).ok().unwrap_or(u32::MAX),
    ))
}

impl AxisRemap for SheetRemap {
    fn rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        let Some((inv, len, n)) = &self.rows else {
            return Some((lo, hi));
        };
        let (lo, hi, n) = (u64::from(lo), u64::from(hi), *n);
        // Rows the file has go through the map; the ones past them shift by the net change.
        let inner = if lo < n {
            inv.span(lo, hi.min(n - 1))
        } else {
            None
        };
        let first = match inner {
            Some((a, _)) => a,
            None if hi >= n => lo.max(n) - n + len,
            None => return None,
        };
        let last = if hi >= n {
            hi - n + len
        } else {
            inner.map(|x| x.1)?
        };
        narrow(Some((first, last)))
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

    /// 10 file rows with 2 inserted above file row 3 and file rows 6..=7 deleted.
    fn remap() -> SheetRemap {
        let mut m = AxisMap::identity(10);
        m.insert(3, 2); // logical: 0 1 2 _ _ 3 4 5 6 7 8 9 (file rows)
        m.delete(7, 2); // deletes logical 7..=8 = file rows 5..=6
        SheetRemap::new(Some(&m), None, 10)
    }

    #[test]
    fn rows_shift_grow_shrink_and_vanish() {
        let r = remap();
        assert_eq!(r.rows(0, 1), Some((0, 1)));
        // Inserted rows inside the range extend it.
        assert_eq!(r.rows(1, 4), Some((1, 6)));
        // Below the insert: shifted.
        assert_eq!(r.rows(3, 3), Some((5, 5)));
        // File rows 5..=6 are gone: a range over them only goes, one around them shrinks.
        assert_eq!(r.rows(5, 6), None);
        assert_eq!(r.rows(4, 8), Some((6, 8)));
        assert_eq!(r.rows(5, 8), Some((7, 8)));
        // Past the file's last row: net +2 -2 = 0 here; check with an insert only.
        let mut m = AxisMap::identity(10);
        m.insert(0, 3);
        let r = SheetRemap::new(Some(&m), None, 10);
        assert_eq!(r.rows(1, 999), Some((4, 1002)));
        assert_eq!(r.rows(50, 60), Some((53, 63)));
    }

    #[test]
    fn open_ended_columns() {
        let mut m = AxisMap::open_identity();
        m.delete(1, 2);
        let r = SheetRemap::new(None, Some(&m), 0);
        assert_eq!(r.cols(0, 0), Some((0, 0)));
        assert_eq!(r.cols(1, 2), None);
        assert_eq!(r.cols(0, 5), Some((0, 3)));
        assert_eq!(r.cols(10, 12), Some((8, 10)));
        assert_eq!(r.rows(3, 9), Some((3, 9)));
    }
}
