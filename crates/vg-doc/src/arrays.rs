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
use crate::overlay::{EditArray, Key, LogicalTable};
use crate::structure::AxisEdit;
use crate::DocError;
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex};
use vg_core::{Cancel, Col, Row, TableSource};

type SrcRange = ((Row, Col), (Row, Col));

/// The scans of the source arrays made so far, by source (the entry keeps the source alive, so
/// its address stays unique).
type Scanned = (Arc<dyn TableSource>, Arc<Vec<SrcRange>>);
#[derive(Default)]
pub struct ScanCache(FxHashMap<usize, Scanned>);

impl ScanCache {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
}

/// Whether to look for the source's own arrays because they are not published yet, and where
/// the scan is cached (a scan of a big sheet costs tens of milliseconds per edit otherwise).
#[derive(Copy, Clone)]
pub(crate) struct Scan<'a>(pub Option<&'a Mutex<ScanCache>>);

fn scan_source(cache: &Mutex<ScanCache>, src: &Arc<dyn TableSource>) -> Arc<Vec<SrcRange>> {
    let key = Arc::as_ptr(src) as *const () as usize;
    if let Ok(c) = cache.lock() {
        if let Some((_, found)) = c.0.get(&key) {
            return found.clone();
        }
    }
    let mut found: Vec<SrcRange> = Vec::new();
    let done = src
        .for_each_formula(&Cancel::new(), &mut |r, c, _| {
            if let Some(a) = src.array_formula(r, c) {
                if !a.dynamic {
                    found.push(((r, c), (a.last_row.max(r), a.last_col.max(c))));
                }
            }
        })
        .is_some_and(|r| r.is_ok());
    let found = Arc::new(found);
    // Only a finished scan of a finished load is final.
    if done && src.info().done {
        if let Ok(mut c) = cache.lock() {
            c.0.insert(key, (src.clone(), found.clone()));
        }
    }
    found
}

/// The multi-cell legacy arrays of a sheet as (anchor, last cell), logical coordinates.
/// `scan`: the source's arrays are not published yet, so find them in the source.
pub(crate) fn legacy_arrays(data: &LogicalTable, scan: Scan<'_>) -> Vec<(Key, Key)> {
    arrays_of(data, scan, false)
}

/// [`legacy_arrays`], with the single-cell arrays too when `single`.
pub(crate) fn arrays_of(data: &LogicalTable, scan: Scan<'_>, single: bool) -> Vec<(Key, Key)> {
    let ov = &data.overlay;
    let mut out: Vec<(Key, Key)> = Vec::new();
    for (&a, &l) in &ov.spill.anchors {
        if (single || a != l) && ov.spill.fixed.contains(&a) {
            out.push((a, l));
        }
    }
    // Arrays of the file whose text a structural edit or a replace rewrote now live in the
    // edits (with their kind and extent); the published anchors are stale until the next
    // recalculation republishes them, so they must not be needed.
    for (&k, e) in &ov.cells {
        if let Some(a) = e
            .array
            .filter(|a| !a.dynamic && (single || a.rows + a.cols > 0))
        {
            let last = (k.0 + u64::from(a.rows), k.1 + a.cols);
            if !out.iter().any(|(x, _)| *x == k) {
                out.push((k, last));
            }
        }
    }
    let inv = ov.src_inverse();
    let mut add = |anchor: (Row, Col), last: (Row, Col)| {
        if anchor == last && !single {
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
    if let Some(cache) = scan.0 {
        for &(a, l) in scan_source(cache, &data.src).iter() {
            add(a, l);
        }
    }
    out
}

/// Refuses an edit of `rows` (logical) x `cols` that touches part of a multi-cell legacy array
/// without covering all of it.
pub(crate) fn guard(
    data: &LogicalTable,
    scan: Scan<'_>,
    rows: &[Row],
    cols: std::ops::RangeInclusive<Col>,
) -> Result<(), DocError> {
    guard_except(data, scan, rows, cols, None)
}

/// [`guard`], ignoring the arrays that lie entirely inside `moving` (the cells a cut moves
/// as a whole: they may overlap their own destination).
pub(crate) fn guard_except(
    data: &LogicalTable,
    scan: Scan<'_>,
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
    scan: Scan<'_>,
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

/// The legacy array formula anchored at logical `key`, if any: the kind and extent a rewritten
/// copy of it (replace, copy / cut and paste) must keep. A typed edit carries it itself.
pub(crate) fn array_at(data: &LogicalTable, scan: Scan<'_>, key: Key) -> Option<EditArray> {
    if let Some(e) = data.edit(key.0, key.1) {
        return e.array.filter(|a| !a.dynamic);
    }
    arrays_of(data, scan, true)
        .into_iter()
        .find(|(a, _)| *a == key)
        .map(|(a, l)| EditArray {
            rows: (l.0 - a.0) as u32,
            cols: l.1 - a.1,
            dynamic: false,
        })
}
