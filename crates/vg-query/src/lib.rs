//! Background data jobs over a TableSource: external sort, predicate filter, search, column stats.
//! Owned by WP5. Parameter/result types live in vg-core. Every job: cancellable (JobCtl::check
//! every ~64K rows), reports progress, never holds more than ~150 MB regardless of table size.
//!
//! The `RowMap::Mapped` values returned here are backed by [`index::RowSet`] (ascending source
//! rows: filters) or [`index::Perm`] (ordered rows: sorts, or filters over a sorted base). Passing
//! a previous result as `base` chains operations (filter then sort).
use std::sync::{Arc, Mutex};
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, JobHandle, Notifier, Pred, RangeSummary, RowMap,
    SearchQuery, SortKey, TableSource,
};

mod cell;
mod filter;
mod findpat;
pub mod index;
pub mod pivot;
mod pivot_items;
mod pivot_layout;
mod search;
mod sort;
mod stats;

pub use cell::{parse_num, Wildcard};
pub use findpat::FindPattern;
pub use pivot::{
    compute_pivot, pivot, PIVOT_MAX_CELLS, PIVOT_MAX_COLS, PIVOT_MAX_GROUPS, PIVOT_MAX_ROWS,
};
pub use search::Matcher;
#[doc(hidden)]
pub use sort::SortBudget;
pub use stats::{
    Hll, Moments, TDigest, TopK, DISTINCT_EXACT_MAX, QUANTILE_EXACT_MAX, SUMMARY_CELL_CAP,
};

/// Stable multi-key sort. Excel order: numbers < text < bool < errors, blanks ALWAYS last (both
/// directions), text case-insensitive. Returns a RowMap over `base` (so filter-then-sort chains).
/// Above the memory budget: sorted runs spill to temp files, k-way merged into an mmapped
/// u32 (u64 if rows >= 2^32) permutation file behind `RowIndex`.
pub fn sort(
    src: Arc<dyn TableSource>,
    base: RowMap,
    keys: Vec<SortKey>,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RowMap> {
    sort_with_budget(src, base, keys, notify, SortBudget::default())
}

/// `sort` with explicit memory knobs (tests force tiny runs to exercise spill + merge).
#[doc(hidden)]
pub fn sort_with_budget(
    src: Arc<dyn TableSource>,
    base: RowMap,
    keys: Vec<SortKey>,
    notify: Arc<dyn Notifier>,
    budget: SortBudget,
) -> JobHandle<RowMap> {
    JobHandle::spawn("vg-sort", notify, move |ctl| {
        sort::sort_blocking(src, base, keys, budget, ctl)
    })
}

/// Evaluates `pred` with column scans (parallel over `src.partition`) into a roaring bitmap
/// exposed as RowMap::Mapped (select/rank give view<->source mapping), restricted to `base`.
pub fn filter(
    src: Arc<dyn TableSource>,
    base: RowMap,
    pred: Pred,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RowMap> {
    JobHandle::spawn("vg-filter", notify, move |ctl| {
        filter::filter_blocking(src, base, pred, ctl)
    })
}

/// Hits stream in as they are found (first hit in milliseconds). Cheap to clone.
#[derive(Clone, Default)]
pub struct SearchHits {
    inner: Arc<Mutex<Vec<CellRef>>>,
}

impl SearchHits {
    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |v| v.len())
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Hits from index `from` onwards, in discovery order (source rows, not view rows).
    pub fn snapshot(&self, from: usize) -> Vec<CellRef> {
        self.inner
            .lock()
            .map_or_else(|_| Vec::new(), |v| v.iter().skip(from).copied().collect())
    }
    fn extend(&self, hits: &[CellRef]) {
        if let Ok(mut v) = self.inner.lock() {
            v.extend_from_slice(hits);
        }
    }
}

pub struct SearchJob {
    pub job: JobHandle<()>,
    pub hits: SearchHits,
}

/// Uses `TableSource::byte_search` when available (memmem/aho-corasick on the mmap), else scans cells.
pub fn search(src: Arc<dyn TableSource>, q: SearchQuery, notify: Arc<dyn Notifier>) -> SearchJob {
    let hits = SearchHits::default();
    let h = hits.clone();
    let n = notify.clone();
    let job = JobHandle::spawn("vg-search", notify, move |ctl| {
        let push = |x: &[CellRef]| h.extend(x);
        let mut sink = search::Sink::new(&push, &*n);
        search::search_blocking(src, q, &mut sink, ctl)
    });
    SearchJob { job, hits }
}

/// One parallel pass with mergeable accumulators (Welford/Chan, HyperLogLog, t-digest-style
/// quantiles, Misra-Gries top-k, histogram). Partial results are not streamed in v1.
pub fn column_stats(
    src: Arc<dyn TableSource>,
    view: RowMap,
    col: Col,
    notify: Arc<dyn Notifier>,
) -> JobHandle<ColumnStats> {
    JobHandle::spawn("vg-stats", notify, move |ctl| {
        stats::column_stats_blocking(src, view, col, ctl)
    })
}

/// Status-bar Sum/Avg/Count over a selection `range` expressed in VIEW coordinates.
/// Selections above `SUMMARY_CELL_CAP` cells are row-sampled and extrapolated (`approximate`).
pub fn range_summary(
    src: Arc<dyn TableSource>,
    view: RowMap,
    range: CellRange,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RangeSummary> {
    JobHandle::spawn("vg-summary", notify, move |ctl| {
        stats::range_summary_blocking(src, view, range, ctl)
    })
}
