//! Multi-cell legacy (Ctrl+Shift+Enter) array formulas cannot be changed in part: Excel answers
//! "You can't change part of an array." to typing into a member, clearing, pasting, filling,
//! cutting or moving part of one, and to inserting or deleting rows or columns that would split
//! one. These guards refuse the same edits with [`DocError::PartOfArray`]; changing or clearing
//! the whole array stays allowed, and single-cell arrays and dynamic arrays (spills) are not
//! affected.
//!
//! The arrays come from the published spill anchors and the registered source arrays. Both are
//! published asynchronously after a file opened (`Document::source_formulas_ready`), so until
//! then the source is scanned for its array formulas instead (an edit in that window must not
//! slip through).
use crate::overlay::{Key, LogicalTable};
use crate::structure::AxisEdit;
use crate::DocError;
use vg_core::{Cancel, Col, Row};

/// The multi-cell legacy arrays of a sheet as (anchor, last cell), logical coordinates.
/// `scan`: the source's arrays are not published yet, so find them in the source.
pub(crate) fn legacy_arrays(data: &LogicalTable, scan: bool) -> Vec<(Key, Key)> {
    let ov = &data.overlay;
    let mut out: Vec<(Key, Key)> = Vec::new();
    for (&a, &l) in &ov.spill.anchors {
        if a != l && ov.spill.fixed.contains(&a) {
            out.push((a, l));
        }
    }
    let inv = ov.src_inverse();
    let mut add = |anchor: (Row, Col), last: (Row, Col)| {
        if anchor == last {
            return;
        }
        let (Some(a), Some(l)) = (
            ov.logical_of(&inv, anchor.0, anchor.1),
            ov.logical_of(&inv, last.0, last.1),
        ) else {
            return;
        };
        // Typed over: no longer an array.
        if !ov.cells.contains_key(&a) && !out.iter().any(|(x, _)| *x == a) {
            out.push((a, l));
        }
    };
    for s in ov.src_arrays.iter().filter(|s| !s.dynamic) {
        add(s.anchor, s.last);
    }
    if scan {
        let src = &data.src;
        let mut found: Vec<((Row, Col), (Row, Col))> = Vec::new();
        let _ = src.for_each_formula(&Cancel::new(), &mut |r, c, _| {
            if let Some(a) = src.array_formula(r, c) {
                if !a.dynamic {
                    found.push(((r, c), (a.last_row.max(r), a.last_col.max(c))));
                }
            }
        });
        for (a, l) in found {
            add(a, l);
        }
    }
    out
}

/// Refuses an edit of `rows` (logical) x `cols` that touches part of a multi-cell legacy array
/// without covering all of it.
pub(crate) fn guard(
    data: &LogicalTable,
    scan: bool,
    rows: &[Row],
    cols: std::ops::RangeInclusive<Col>,
) -> Result<(), DocError> {
    guard_except(data, scan, rows, cols, None)
}

/// [`guard`], ignoring the arrays that lie entirely inside `moving` (the cells a cut moves
/// as a whole: they may overlap their own destination).
pub(crate) fn guard_except(
    data: &LogicalTable,
    scan: bool,
    rows: &[Row],
    cols: std::ops::RangeInclusive<Col>,
    moving: Option<vg_core::CellRange>,
) -> Result<(), DocError> {
    let mut arrays = legacy_arrays(data, scan);
    if let Some(m) = moving {
        arrays.retain(|((r0, c0), (r1, c1))| {
            !(m.r0 <= *r0 && *r1 <= m.r1 && m.c0 <= *c0 && *c1 <= m.c1)
        });
    }
    if arrays.is_empty() {
        return Ok(());
    }
    let mut sorted = rows.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for ((r0, c0), (r1, c1)) in arrays {
        let col_hit = *cols.start() <= c1 && c0 <= *cols.end();
        // How many of the array's rows the edit touches.
        let hit = sorted.partition_point(|&r| r <= r1) - sorted.partition_point(|&r| r < r0);
        if !col_hit || hit == 0 {
            continue;
        }
        let covers = *cols.start() <= c0 && c1 <= *cols.end() && hit as u64 == r1 - r0 + 1;
        if !covers {
            return Err(DocError::PartOfArray);
        }
    }
    Ok(())
}

/// Refuses inserting inside, or deleting part of, a multi-cell legacy array.
pub(crate) fn guard_structural(
    data: &LogicalTable,
    scan: bool,
    ax: AxisEdit,
) -> Result<(), DocError> {
    for ((r0, c0), (r1, c1)) in legacy_arrays(data, scan) {
        let (lo, hi) = if ax.rows {
            (r0, r1)
        } else {
            (u64::from(c0), u64::from(c1))
        };
        let split = if ax.insert {
            // Inserting before `at` splits the array when `at` is one of its rows after the
            // first (inserting above its first row, or below its last, moves it whole).
            lo < ax.at && ax.at <= hi
        } else {
            let end = ax.at.saturating_add(ax.n); // exclusive
            let touches = ax.at <= hi && lo < end;
            let covers = ax.at <= lo && hi < end;
            touches && !covers
        };
        if split {
            return Err(DocError::PartOfArray);
        }
    }
    Ok(())
}
