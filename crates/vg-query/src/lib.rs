//! Background data jobs over a TableSource: external sort, predicate filter, search, column stats.
//! Owned by WP5. Parameter/result types live in vg-core. Every job: cancellable (JobCtl::check
//! every ~64K rows), reports progress, never holds more than ~150 MB regardless of table size.
#![allow(unused_variables)]
use std::sync::{Arc, Mutex};
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, JobHandle, Notifier, Pred, RangeSummary, RowMap,
    SearchQuery, SortKey, TableSource,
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
    todo!()
}

/// Evaluates `pred` with column scans (parallel over `src.partition`) into a roaring bitmap
/// exposed as RowMap::Mapped (select/rank give view<->source mapping), restricted to `base`.
pub fn filter(
    src: Arc<dyn TableSource>,
    base: RowMap,
    pred: Pred,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RowMap> {
    todo!()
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
}

pub struct SearchJob {
    pub job: JobHandle<()>,
    pub hits: SearchHits,
}

/// Uses `TableSource::byte_search` when available (memmem/aho-corasick on the mmap), else scans cells.
pub fn search(src: Arc<dyn TableSource>, q: SearchQuery, notify: Arc<dyn Notifier>) -> SearchJob {
    todo!()
}

/// One parallel pass with mergeable accumulators (Welford/Chan, HyperLogLog, t-digest-style
/// quantiles, Misra-Gries top-k, histogram). Partial results are not streamed in v1.
pub fn column_stats(
    src: Arc<dyn TableSource>,
    view: RowMap,
    col: Col,
    notify: Arc<dyn Notifier>,
) -> JobHandle<ColumnStats> {
    todo!()
}

/// Status-bar Sum/Avg/Count over a selection `range` expressed in VIEW coordinates.
pub fn range_summary(
    src: Arc<dyn TableSource>,
    view: RowMap,
    range: CellRange,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RangeSummary> {
    todo!()
}
