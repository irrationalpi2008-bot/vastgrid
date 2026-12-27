//! Background data jobs over a TableSource: external sort, predicate filter, search, column stats.
//! Owned by WP5. Parameter/result types live in vg-core. Every job: cancellable (JobCtl::check
//! every ~64K rows), reports progress, never holds more than ~150 MB regardless of table size.
//!
//! The `RowMap::Mapped` values returned here are backed by [`index::RowSet`] (ascending source
//! rows: filters) or [`index::Perm`] (ordered rows: sorts, or filters over a sorted base). Passing
//! a previous result as `base` chains operations (filter then sort).
use std::sync::{Arc, Mutex};
use vg_core::{
    CellRange, CellRef, Col, ColumnStats, JobHandle, Notifier, Pred, RangeSummary, Raw, Row,
    RowMap, SearchQuery, SortKey, TableSource,
};

mod cell;
mod filter;
mod findpat;
pub mod index;
pub mod pivot;
mod pivot_items;
mod pivot_layout;
mod search;
mod shown;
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

/// How a document reads its cells, for the jobs that need more than the raw values.
pub trait CellRules: Send + Sync {
    /// The number statistics count for the cell, if it is one.
    fn number(&self, row: Row, col: Col, raw: &Raw<'_>) -> Option<f64>;
    /// Writes the text the cell shows into `out` (cleared first) when that is not its raw text:
    /// a number format can show 1000 as `1,000`. False when it is, and for a number with a format
    /// of the first kind of [`ShownFormats`] unless `decimal`.
    fn shown(&self, row: Row, col: Col, raw: &Raw<'_>, decimal: bool, out: &mut String) -> bool;
    /// What the formats of all cells can show, to leave out cells that cannot match.
    fn formats(&self) -> ShownFormats;
}

/// See [`CellRules::formats`]: two kinds of number formats and what they can show.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShownFormats {
    /// The characters of the formats that show the digits of a number in their order, rounded
    /// somewhere and with zeros around them (`#,##0.00`, `0%`), and no other digits.
    pub decimal: CharSet,
    /// The characters of all others (dates, exponents, fractions).
    pub other: CharSet,
    /// The most digits those show in a row.
    pub other_run: usize,
}

/// A set of characters, letters in either case taken as the same: ASCII ones by their code,
/// all others as one.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CharSet(u128);

impl CharSet {
    /// Every character.
    pub const ALL: CharSet = CharSet(u128::MAX);
    pub fn of(s: &str) -> CharSet {
        CharSet(s.chars().fold(0, |m, c| {
            m | 1
                << if c.is_ascii() {
                    c.to_ascii_lowercase() as u32
                } else {
                    127
                }
        }))
    }
    pub fn union(self, o: CharSet) -> CharSet {
        CharSet(self.0 | o.0)
    }
    /// Whether every character of `self` is in `o`.
    pub fn within(self, o: CharSet) -> bool {
        self.0 & !o.0 == 0
    }
}

/// Raw values: text that reads as a number is one, and numbers show their plain digits.
struct RawCells;

impl CellRules for RawCells {
    fn number(&self, _: Row, _: Col, raw: &Raw<'_>) -> Option<f64> {
        cell::raw_num(raw)
    }
    fn shown(&self, _: Row, _: Col, _: &Raw<'_>, _: bool, _: &mut String) -> bool {
        false
    }
    fn formats(&self) -> ShownFormats {
        ShownFormats::default()
    }
}

/// Evaluates `pred` with column scans (parallel over `src.partition`) into a roaring bitmap
/// exposed as RowMap::Mapped (select/rank give view<->source mapping), restricted to `base`.
pub fn filter(
    src: Arc<dyn TableSource>,
    base: RowMap,
    pred: Pred,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RowMap> {
    filter_with(src, base, pred, Arc::new(RawCells), notify)
}

/// [`filter`] whose text conditions hold when the raw value or what the cell shows (`rules`)
/// meets them; a list only goes by what the cell shows.
pub fn filter_with(
    src: Arc<dyn TableSource>,
    base: RowMap,
    pred: Pred,
    rules: Arc<dyn CellRules>,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RowMap> {
    JobHandle::spawn("vg-filter", notify, move |ctl| {
        filter::filter_blocking(src, base, pred, &*rules, ctl)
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
    search_with(src, q, Arc::new(RawCells), notify)
}

/// [`search`] matching the raw values and what the cells show (`rules`). A source's own `byte_search` still wins:
/// it only answers for cells shown as they are stored.
pub fn search_with(
    src: Arc<dyn TableSource>,
    q: SearchQuery,
    rules: Arc<dyn CellRules>,
    notify: Arc<dyn Notifier>,
) -> SearchJob {
    let hits = SearchHits::default();
    let h = hits.clone();
    let n = notify.clone();
    let job = JobHandle::spawn("vg-search", notify, move |ctl| {
        let push = |x: &[CellRef]| h.extend(x);
        let mut sink = search::Sink::new(&push, &*n);
        search::search_blocking(src, q, &*rules, &mut sink, ctl)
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
    column_stats_with(src, view, col, Arc::new(RawCells), notify)
}

/// [`column_stats`] with the numbers `rules` says.
pub fn column_stats_with(
    src: Arc<dyn TableSource>,
    view: RowMap,
    col: Col,
    rules: Arc<dyn CellRules>,
    notify: Arc<dyn Notifier>,
) -> JobHandle<ColumnStats> {
    JobHandle::spawn("vg-stats", notify, move |ctl| {
        stats::column_stats_blocking(src, view, col, &*rules, ctl)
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
    range_summary_with(src, view, range, Arc::new(RawCells), notify)
}

/// [`range_summary`] with the numbers `rules` says.
pub fn range_summary_with(
    src: Arc<dyn TableSource>,
    view: RowMap,
    range: CellRange,
    rules: Arc<dyn CellRules>,
    notify: Arc<dyn Notifier>,
) -> JobHandle<RangeSummary> {
    JobHandle::spawn("vg-summary", notify, move |ctl| {
        stats::range_summary_blocking(src, view, range, &*rules, ctl)
    })
}
