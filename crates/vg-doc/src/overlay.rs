//! The sparse edit overlay and `LogicalTable`: an immutable snapshot of (source + edits +
//! appended rows + structural edits) that implements `TableSource`, so sort/filter/search/stats,
//! the formula provider and the save feed all see the document as the user does.
//!
//! Coordinates. Everything above this module (overlay keys, formula blocks, the formula engine,
//! views) works in LOGICAL (document) coordinates. Logical and source coordinates are the same
//! until rows or columns are inserted or deleted in the middle (`crate::structure`); from then on
//! the overlay carries an [`AxisMap`] per axis that maps logical indices to source indices
//! (`None` = an inserted blank row/column). Maps are piecewise (a handful of segments per
//! structural edit), so reads translate segment by segment and never look anything up per cell;
//! with both maps absent (identity) every read takes the original zero-overhead path.
//!
//! Rows: logical rows `0..src_rows()` are backed by the source (through the row map when there
//! is one, in which case `src_rows()` is the map's length and includes inserted blank rows);
//! `overlay.appended` rows follow and exist only in the overlay. Columns: logical columns
//! `0..len` of the column map are backed by the source (or blank when inserted); columns past it
//! are blank, like columns past the source's width without a map.
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use vg_core::{
    col_name, Cancel, CellRange, Col, CoreError, Raw, Result, Row, RowAnchor, SearchQuery, StyleId,
    TableInfo, TableSource, Value,
};

/// One run of consecutive logical indices: `start..start + len` maps to `src..src + len`, or to
/// nothing (inserted blank rows/columns) when `src` is `None`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    pub start: u64,
    pub len: u64,
    pub src: Option<u64>,
}

/// Piecewise map from logical indices to source indices along one axis. Source indices
/// increase with logical ones (only inserts and deletes are expressible, never moves), which
/// keeps the inverse a binary search.
///
/// Past [`AxisMap::len`] the map either maps nothing (closed map: rows, whose count is final
/// once a row edit is allowed) or continues as an identity TAIL: logical `len + k` is source
/// `tail + k`, without bound. Column maps are open-ended because a CSV source widens lazily
/// while it is read (a later, longer record adds columns): those columns must stay visible and
/// be saved however late they appear.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AxisMap {
    segs: Vec<Seg>,
    /// Source index of logical index `len()` for an open-ended map.
    tail: Option<u64>,
}

impl AxisMap {
    /// `0..n` mapped onto itself, nothing past it (closed).
    pub fn identity(n: u64) -> AxisMap {
        let mut m = AxisMap::default();
        m.push(n, Some(0));
        m
    }

    /// Every index mapped onto itself, without bound (open-ended).
    pub fn open_identity() -> AxisMap {
        AxisMap {
            segs: Vec::new(),
            tail: Some(0),
        }
    }

    /// Logical length covered by the explicit segments (the tail starts here).
    pub fn len(&self) -> u64 {
        self.segs.last().map_or(0, |s| s.start + s.len)
    }

    /// Source index of logical index `len()` when the map is open-ended.
    pub fn tail(&self) -> Option<u64> {
        self.tail
    }

    /// Logical length backed by a source of `src_len` indices.
    pub fn backed(&self, src_len: u64) -> u64 {
        self.len() + self.tail.map_or(0, |t| src_len.saturating_sub(t))
    }

    /// True when the map changes nothing: `identity(n)` for a closed map, or the open
    /// identity.
    pub fn is_identity(&self, n: u64) -> bool {
        let straight = match self.segs.as_slice() {
            [] => true,
            [s] => s.start == 0 && s.src == Some(0),
            _ => false,
        };
        match self.tail {
            None => straight && self.len() == n,
            Some(t) => straight && t == self.len(),
        }
    }

    fn push(&mut self, len: u64, src: Option<u64>) {
        if len == 0 {
            return;
        }
        if let Some(last) = self.segs.last_mut() {
            let contiguous = match (last.src, src) {
                (None, None) => true,
                (Some(a), Some(b)) => a + last.len == b,
                _ => false,
            };
            if contiguous {
                last.len += len;
                return;
            }
        }
        let start = self.len();
        self.segs.push(Seg { start, len, src });
    }

    /// Source index of logical index `i`.
    pub fn get(&self, i: u64) -> Option<u64> {
        let len = self.len();
        if i >= len {
            return self.tail.map(|t| t + (i - len));
        }
        let k = self.segs.partition_point(|s| s.start + s.len <= i);
        let s = self.segs.get(k)?;
        s.src.map(|x| x + (i - s.start))
    }

    /// Segments clipped to `range` (including the tail, if the map has one).
    pub fn segments(&self, range: Range<u64>) -> impl Iterator<Item = Seg> + '_ {
        let k = self
            .segs
            .partition_point(|s| s.start + s.len <= range.start);
        let len = self.len();
        let tail = self.tail.and_then(|t| {
            let lo = range.start.max(len);
            (lo < range.end).then(|| Seg {
                start: lo,
                len: range.end - lo,
                src: Some(t + (lo - len)),
            })
        });
        self.segs[k..]
            .iter()
            .take_while(move |s| s.start < range.end)
            .map(move |s| {
                let lo = s.start.max(range.start);
                let hi = (s.start + s.len).min(range.end);
                Seg {
                    start: lo,
                    len: hi - lo,
                    src: s.src.map(|x| x + (lo - s.start)),
                }
            })
            .chain(tail)
    }

    /// Inverse lookup table (source index -> logical index) for many queries.
    pub fn inverse(&self) -> Inverse {
        let mut runs: Vec<(u64, u64, u64)> = self
            .segs
            .iter()
            .filter_map(|s| s.src.map(|x| (x, s.len, s.start)))
            .collect();
        if let Some(t) = self.tail {
            runs.push((t, u64::MAX - t, self.len()));
        }
        Inverse { runs }
    }

    /// Turns the first `upto - len()` indices of the tail into explicit segments.
    fn extend_to(&mut self, upto: u64) {
        let len = self.len();
        if let (Some(t), true) = (self.tail, upto > len) {
            self.push(upto - len, Some(t));
            self.tail = Some(t + (upto - len));
        }
    }

    /// Inserts `n` unmapped indices before `at` (no-op past the end of a closed map).
    pub fn insert(&mut self, at: u64, n: u64) {
        self.extend_to(at);
        let len = self.len();
        if n == 0 || at > len || (at == len && self.tail.is_none()) {
            return;
        }
        if at == len {
            self.push(n, None);
            return;
        }
        let old = std::mem::take(&mut self.segs);
        for s in old {
            if s.start <= at && at < s.start + s.len {
                let head = at - s.start;
                self.push(head, s.src);
                self.push(n, None);
                self.push(s.len - head, s.src.map(|x| x + head));
            } else {
                self.push(s.len, s.src);
            }
        }
    }

    /// Removes logical indices `at..at + n` (from the tail too, for an open map).
    pub fn delete(&mut self, at: u64, n: u64) {
        let end = at.saturating_add(n);
        self.extend_to(end);
        let old = std::mem::take(&mut self.segs);
        for s in old {
            let (lo, hi) = (s.start, s.start + s.len);
            if lo < at {
                let keep = hi.min(at) - lo;
                self.push(keep, s.src);
            }
            if hi > end {
                let from = lo.max(end);
                self.push(hi - from, s.src.map(|x| x + (from - lo)));
            }
        }
    }
}

/// Source index -> logical index (see [`AxisMap::inverse`]).
pub struct Inverse {
    /// (source start, len, logical start), ordered by source start.
    runs: Vec<(u64, u64, u64)>,
}

impl Inverse {
    /// Logical index of source index `src`, if it is still mapped.
    pub fn get(&self, src: u64) -> Option<u64> {
        let k = self.runs.partition_point(|r| r.0 + r.1 <= src);
        let &(x, len, start) = self.runs.get(k)?;
        (x <= src && src - x < len).then(|| start + (src - x))
    }

    /// The logical span taken by the source indices `lo..=hi` that are still mapped: from the
    /// logical index of the first surviving one to that of the last (inserted indices between
    /// them are inside the span). `None` when every one of them was deleted.
    pub fn span(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
        if lo > hi {
            return None;
        }
        // First run that ends after `lo`, last run that starts at or before `hi`.
        let first = self
            .runs
            .get(self.runs.partition_point(|r| r.0.saturating_add(r.1) <= lo))?;
        let j = self.runs.partition_point(|r| r.0 <= hi);
        let last = self.runs.get(j.checked_sub(1)?)?;
        let a = lo.max(first.0);
        let b = hi.min(last.0.saturating_add(last.1) - 1);
        (a <= b).then(|| (first.2 + (a - first.0), last.2 + (b - last.0)))
    }
}

/// One edited cell. `input` is what the user typed ("=SUM(A:A)" for formulas).
#[derive(Clone, Debug, PartialEq)]
pub struct CellEdit {
    pub input: Arc<str>,
    /// Typed value, or the last computed result of a formula.
    pub value: Value,
    pub formula: bool,
    /// The formula is stored as an array formula (a legacy Ctrl+Shift+Enter array or a dynamic
    /// array) in a file and keeps that kind when a structural edit rewrites its text.
    pub array: Option<EditArray>,
}

/// Kind and extent of the array formula an edited cell holds (see [`CellEdit::array`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EditArray {
    /// Rows and columns the array covers beyond its anchor cell.
    pub rows: u32,
    pub cols: u32,
    /// Dynamic array (`cm`) rather than a legacy Ctrl+Shift+Enter array.
    pub dynamic: bool,
}

impl EditArray {
    /// The engine's array mode for an anchor at `at`.
    pub fn mode(self, at: vg_core::CellRef) -> vg_formula::ArrayMode {
        if self.dynamic {
            vg_formula::ArrayMode::Dynamic
        } else {
            vg_formula::ArrayMode::Fixed(vg_core::CellRange {
                r0: at.row,
                c0: at.col,
                r1: at.row + self.rows as u64,
                c1: at.col + self.cols,
            })
        }
    }
}

impl CellEdit {
    pub fn cleared() -> CellEdit {
        CellEdit {
            input: "".into(),
            value: Value::Empty,
            formula: false,
            array: None,
        }
    }
}

pub type Key = (Row, Col);

/// Edits, number-format overrides and structural edits of one sheet (all keyed by LOGICAL
/// coordinates).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Overlay {
    pub cells: FxHashMap<Key, CellEdit>,
    /// Per-cell number-format overrides (from set_numfmt or auto formats like "0%").
    pub fmt: FxHashMap<Key, Arc<str>>,
    /// Whole-column number formats.
    pub col_fmt: FxHashMap<Col, Arc<str>>,
    /// Rows appended below the source-backed rows.
    pub appended: u64,
    /// Logical row -> source row after row inserts/deletes (None = identity).
    pub rows_map: Option<Arc<AxisMap>>,
    /// Logical column -> source column after column inserts/deletes (None = identity).
    pub cols_map: Option<Arc<AxisMap>>,
    /// Row/column inserts and deletes applied (and not undone): addresses of the file moved,
    /// even when no map records it (edits below the source's last row).
    pub structural: u32,
    /// Where the rows of the opened FILE are now, open-ended: unlike `rows_map` it also records
    /// edits past the source's last row, so file addresses (validations, hyperlinks) can follow
    /// them. None = no row edit in effect.
    pub file_rows: Option<Arc<AxisMap>>,
    /// Values of dynamic-array spill cells (everything a spill covers except its anchor).
    /// DERIVED state: refreshed by the recalculation write-back from the formula engine, never
    /// part of an undo command, never an edit (no input text, no EDITED flag). A user edit at
    /// the same key takes precedence. Invisible to the formula provider (`hide_spill`), which
    /// must see only real data or the spill would block itself.
    /// Shared (copy-on-write) between overlay snapshots: user edits never copy or re-index it.
    pub spill: Arc<SpillCells>,
    /// Array formulas stored in the source (XLSX), in SOURCE coordinates: set once the
    /// sheet's source formulas are registered with the formula engine (`crate::source`).
    /// The other cells of their ranges hold cached values in the file; they are formula
    /// output, never data (see [`SpillCells::masked`]).
    pub src_arrays: Arc<Vec<SrcArray>>,
    /// Cell formats and merged ranges the user changed (see [`StyleLayer`]). Copy-on-write:
    /// edits of values never copy it, structural edits keep the layer before and after.
    pub style: Arc<StyleLayer>,
}

/// Merges at least this many rows tall are kept apart from the short ones, so that one tall
/// merge does not widen every lookup.
const TALL_MERGE: u64 = 256;

/// The merged ranges of a sheet (disjoint, two cells at least), sorted by top-left cell. Short
/// merges are found by binary search (no merge is more than `TALL_MERGE` rows tall, so the
/// candidates start within that many rows of the query); the few tall ones are scanned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeSet {
    all: Vec<CellRange>,
    short: Vec<CellRange>,
    tall: Vec<CellRange>,
}

impl MergeSet {
    pub fn new(mut list: Vec<CellRange>) -> MergeSet {
        list.sort_by_key(|m| (m.r0, m.c0));
        let (tall, short): (Vec<_>, Vec<_>) = list
            .iter()
            .copied()
            .partition(|m| m.r1 - m.r0 + 1 >= TALL_MERGE);
        MergeSet {
            all: list,
            short,
            tall,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    /// Every merged range, sorted by top-left cell.
    pub fn as_slice(&self) -> &[CellRange] {
        &self.all
    }

    pub fn to_vec(&self) -> Vec<CellRange> {
        self.all.clone()
    }

    /// The merges that intersect the cell block `rows` x `cols`.
    pub fn query(&self, rows: Range<u64>, cols: Range<Col>) -> impl Iterator<Item = &CellRange> {
        let lo = rows.start.saturating_sub(TALL_MERGE - 1);
        let a = self.short.partition_point(|m| m.r0 < lo);
        let b = self.short.partition_point(|m| m.r0 < rows.end);
        let (rs, re, cs, ce) = (rows.start, rows.end, cols.start, cols.end);
        let hit = move |m: &&CellRange| m.r1 >= rs && m.r0 < re && m.c0 < ce && m.c1 >= cs;
        self.short[a..b.max(a)]
            .iter()
            .filter(hit)
            .chain(self.tall.iter().filter(hit))
    }

    /// The merge containing the cell, if any.
    pub fn at(&self, row: Row, col: Col) -> Option<CellRange> {
        self.query(row..row + 1, col..col + 1).next().copied()
    }
}

/// What a whole-column or whole-row operation does to a format.
#[derive(Clone, Debug, PartialEq)]
pub enum LineKind {
    /// Changes the attributes the patch sets.
    Patch(crate::format::StylePatch),
    /// Gives the cells the format.
    Replace(vg_core::CellXf),
}

impl LineKind {
    pub fn apply(&self, xf: &vg_core::CellXf) -> vg_core::CellXf {
        match self {
            LineKind::Patch(p) => p.apply(xf),
            LineKind::Replace(x) => x.clone(),
        }
    }
}

static LINE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One whole-column / whole-row operation, shared by every column or row it covered. It maps a
/// cell's format to the changed one lazily: a format is interned in the document's style sheet
/// the first time a cell with it is looked up (`memo`), so an operation costs the formats the
/// sheet actually shows, not every format of the file.
pub struct LineOp {
    /// Order of application (rows and columns that meet apply their operations in this order).
    pub seq: u64,
    kind: LineKind,
    shared: std::sync::Weak<crate::shared::DocShared>,
    memo: std::sync::Mutex<FxHashMap<StyleId, StyleId>>,
}

impl LineOp {
    pub fn new(kind: LineKind, shared: &Arc<crate::shared::DocShared>) -> Arc<LineOp> {
        Arc::new(LineOp {
            seq: LINE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            kind,
            shared: Arc::downgrade(shared),
            memo: Default::default(),
        })
    }

    /// The format that cells formatted `id` have after this operation.
    pub fn resolve(&self, id: StyleId) -> StyleId {
        if let Ok(m) = self.memo.lock() {
            if let Some(&n) = m.get(&id) {
                return n;
            }
        }
        let Some(shared) = self.shared.upgrade() else {
            return id;
        };
        let n = shared.intern_xf(self.kind.apply(&shared.xf(id)));
        if let Ok(mut m) = self.memo.lock() {
            m.insert(id, n);
        }
        n
    }
}

impl std::fmt::Debug for LineOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LineOp#{} {:?}", self.seq, self.kind)
    }
}

impl PartialEq for LineOp {
    fn eq(&self, o: &LineOp) -> bool {
        self.seq == o.seq
    }
}

/// The operations applied to a whole column or row, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LineStyle {
    pub ops: Arc<Vec<Arc<LineOp>>>,
}

impl LineStyle {
    /// This line's operations after `self` ones: `self` then `op`.
    pub fn then(&self, op: Arc<LineOp>) -> LineStyle {
        let mut v = (*self.ops).clone();
        v.push(op);
        LineStyle { ops: Arc::new(v) }
    }

    /// A cell's format `s` after this line's operations.
    pub fn apply(&self, s: StyleId) -> StyleId {
        self.ops.iter().fold(s, |s, op| op.resolve(s))
    }
}

/// A cell's format `s` after the operations of its row, its column and the whole sheet
/// (Select All), in the order they were applied (Excel gives such a cell all of them).
pub fn apply_lines(
    row: Option<&LineStyle>,
    col: Option<&LineStyle>,
    all: Option<&LineStyle>,
    mut s: StyleId,
) -> StyleId {
    let lists: [&[Arc<LineOp>]; 3] = [
        row.map_or(&[], |l| &l.ops),
        col.map_or(&[], |l| &l.ops),
        all.map_or(&[], |l| &l.ops),
    ];
    if lists.iter().filter(|l| !l.is_empty()).count() <= 1 {
        for l in lists {
            for op in l {
                s = op.resolve(s);
            }
        }
        return s;
    }
    let mut pos = [0usize; 3];
    loop {
        // The oldest operation not applied yet.
        let next = (0..3)
            .filter(|&i| pos[i] < lists[i].len())
            .min_by_key(|&i| lists[i][pos[i]].seq);
        let Some(i) = next else { break };
        s = lists[i][pos[i]].resolve(s);
        pos[i] += 1;
    }
    s
}

/// What the user changed about formatting, keyed by LOGICAL coordinates. Style ids index the
/// document's shared style sheet (`DocShared::intern_xf`), so the grid, the clipboard and the
/// XLSX writer read them exactly like source styles.
///
/// Whole-column and whole-row formats are single entries, never one per cell, so formatting a
/// column of a million-row sheet costs the same as formatting a cell, and they change only the
/// attribute that was set on the cells that have a format of their own (`LineStyle::chain`).
/// A cell's own entry beats the row and column entries; a cell in both a formatted row and a
/// formatted column gets both, the operations applied in the order they were made.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct StyleLayer {
    /// Cells with a format of their own (full format, id 0 = explicitly default).
    pub cells: FxHashMap<Key, StyleId>,
    /// Whole-column formats.
    pub cols: FxHashMap<Col, LineStyle>,
    /// Whole-row formats.
    pub rows: FxHashMap<Row, LineStyle>,
    /// Operations on the whole sheet (Select All): one entry however many were made.
    pub all: Option<LineStyle>,
    /// Merged ranges. `None` = the source's own, unchanged (no structural edit and no merge
    /// command yet, so source and logical coordinates agree).
    pub merges: Option<Arc<MergeSet>>,
    /// The source's merges, indexed once its load is complete.
    pub src_merges: std::sync::OnceLock<Arc<MergeSet>>,
}

impl StyleLayer {
    /// Nothing is formatted or merged by the user.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.cols.is_empty()
            && self.rows.is_empty()
            && self.all.is_none()
            && self.merges.is_none()
    }
}

/// Source default formats of whole columns and rows (XLSX `<cols style>`, `<row s>`), in
/// SOURCE coordinates, for the cells whose own source format is the default one.
#[derive(Clone, Debug, Default)]
pub struct SrcDefaults {
    cols: Vec<(Col, Col, StyleId)>,
    rows: Vec<(Row, StyleId)>,
}

impl SrcDefaults {
    pub fn new(src: &dyn TableSource) -> SrcDefaults {
        let mut cols = src.col_styles();
        cols.sort_by_key(|c| c.0);
        let mut rows = src.row_styles();
        rows.sort_by_key(|r| r.0);
        SrcDefaults { cols, rows }
    }

    pub fn is_empty(&self) -> bool {
        self.cols.is_empty() && self.rows.is_empty()
    }

    /// Default format of whole column `col`.
    pub fn col(&self, col: Col) -> StyleId {
        let k = self.cols.partition_point(|c| c.1 < col);
        match self.cols.get(k) {
            Some(&(lo, _, s)) if lo <= col => s,
            _ => 0,
        }
    }

    /// Default format of whole row `row`.
    pub fn row(&self, row: Row) -> StyleId {
        self.rows
            .binary_search_by_key(&row, |r| r.0)
            .map_or(0, |i| self.rows[i].1)
    }

    /// Default format of source cell (`row`, `col`): its row's, else its column's, else 0.
    pub fn get(&self, row: Row, col: Col) -> StyleId {
        if let Ok(i) = self.rows.binary_search_by_key(&row, |r| r.0) {
            return self.rows[i].1;
        }
        let k = self.cols.partition_point(|c| c.1 < col);
        match self.cols.get(k) {
            Some(&(lo, _, s)) if lo <= col => s,
            _ => 0,
        }
    }
}

/// An array formula stored in the source (SOURCE coordinates).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SrcArray {
    /// Anchor (the cell holding the formula text).
    pub anchor: Key,
    /// The array range in the file (anchor included): a dynamic array's spill extent at
    /// save time, or a legacy array's fixed range.
    pub last: Key,
    /// Dynamic (spilling) rather than legacy Ctrl+Shift+Enter.
    pub dynamic: bool,
}

/// The computed spill cells of one sheet with what readers need about them, computed once when
/// the set is built: the last row and column they occupy (rows past the source and the appended
/// rows exist while a spill covers them) and a lazily built lookup index.
#[derive(Default, Debug)]
pub struct SpillCells {
    pub map: FxHashMap<Key, Value>,
    /// Anchor of every spilling formula -> the last cell of its spill (inclusive), in
    /// logical coordinates. The anchor itself is not in `map`.
    pub anchors: FxHashMap<Key, Key>,
    /// One past the last row any spill cell occupies (0 = none).
    pub end: Row,
    /// Highest column any spill cell occupies.
    pub max_col: Option<Col>,
    /// Left behind by a structural edit (the keys are out of date): the next write-back
    /// rebuilds it whether or not the engine reports changes.
    pub stale: bool,
    /// Anchors (in `anchors`) of legacy Ctrl+Shift+Enter array formulas (saved as such).
    pub fixed: FxHashSet<Key>,
    /// Recalculated results of formulas stored in the source whose value now differs from
    /// the cached value in the file. Unlike `map`, visible to the formula provider (it is
    /// what the cell holds). A user edit at the same key takes precedence.
    /// Shared between snapshots (rebuilt only when it changes).
    pub calc: Arc<FxHashMap<Key, Value>>,
    /// Source cells inside the range of an array formula stored in the source (other than
    /// its anchor): they hold cached values in the file but are formula output, so they read
    /// as empty unless `map` (the current spill) or a user edit gives them a value. Applies
    /// to the formula provider too: an array must never be blocked by its own cached cells.
    /// Shared between snapshots (rebuilt only when the axis maps change).
    pub masked: Arc<FxHashSet<Key>>,
    index: OnceLock<EditIndex>,
}

impl PartialEq for SpillCells {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
            && self.anchors == other.anchors
            && self.fixed == other.fixed
            && self.calc == other.calc
            && self.masked == other.masked
    }
}

impl SpillCells {
    pub fn new(map: FxHashMap<Key, Value>) -> SpillCells {
        SpillCells {
            end: map.keys().map(|k| k.0 + 1).max().unwrap_or(0),
            max_col: map.keys().map(|k| k.1).max(),
            map,
            anchors: FxHashMap::default(),
            stale: false,
            fixed: FxHashSet::default(),
            calc: Arc::default(),
            masked: Arc::default(),
            index: OnceLock::new(),
        }
    }

    /// Sets the legacy-array anchors, the recalculated source formula values and the masked
    /// source array cells (see the fields).
    pub fn with_source(
        mut self,
        fixed: FxHashSet<Key>,
        calc: Arc<FxHashMap<Key, Value>>,
        masked: Arc<FxHashSet<Key>>,
    ) -> SpillCells {
        self.fixed = fixed;
        self.calc = calc;
        self.masked = masked;
        self
    }

    /// True when the set holds anything a reader of the provider view must see (the
    /// recalculated source formula values or masked cells).
    pub fn has_source(&self) -> bool {
        !self.calc.is_empty() || !self.masked.is_empty()
    }

    /// Records the spill extent of each anchor (see [`SpillCells::anchors`]).
    pub fn with_anchors(mut self, anchors: FxHashMap<Key, Key>) -> SpillCells {
        self.anchors = anchors;
        self
    }

    /// An empty set that asks the next write-back for a rebuild.
    pub fn stale() -> SpillCells {
        SpillCells {
            stale: true,
            ..SpillCells::default()
        }
    }

    fn index(&self) -> &EditIndex {
        self.index.get_or_init(|| {
            EditIndex::build(
                self.map
                    .keys()
                    .chain(self.calc.keys())
                    .chain(self.masked.iter()),
            )
        })
    }
}

impl Overlay {
    /// True when the overlay changes nothing (reads may go straight to the source).
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
            && self.spill.map.is_empty()
            && !self.spill.has_source()
            && self.appended == 0
            && !self.is_mapped()
    }
    /// Replaces the spill values (`values`: computed spill cells with non-empty values).
    #[cfg(test)]
    pub fn set_spill(&mut self, values: FxHashMap<Key, Value>) {
        self.spill = Arc::new(SpillCells::new(values));
    }
    /// Logical cell of source cell (sr, sc) under this overlay's axis maps (None when its row
    /// or column was deleted). `inv` caches the inverse maps for many lookups.
    pub fn logical_of(&self, inv: &SrcInverse, sr: Row, sc: Col) -> Option<Key> {
        let r = match &inv.rows {
            Some(i) => i.get(sr)?,
            None => sr,
        };
        let c = match &inv.cols {
            Some(i) => i.get(sc as u64)? as Col,
            None => sc,
        };
        Some((r, c))
    }

    /// Inverse axis maps for [`Overlay::logical_of`].
    pub fn src_inverse(&self) -> SrcInverse {
        SrcInverse {
            rows: self.rows_map.as_ref().map(|m| m.inverse()),
            cols: self.cols_map.as_ref().map(|m| m.inverse()),
        }
    }

    /// Drops the recalculated source values ([`SpillCells::calc`]) of `keys`: their content
    /// changed (an edit, its undo or redo, a clear), so a value computed for what they held
    /// before must not show; the next recalculation publishes what they hold now.
    pub fn forget_calc(&mut self, keys: impl IntoIterator<Item = Key>) {
        let cur = self.spill.clone();
        if cur.calc.is_empty() {
            return;
        }
        let mut calc = cur.calc.clone();
        let mut any = false;
        for k in keys {
            if calc.contains_key(&k) {
                Arc::make_mut(&mut calc).remove(&k);
                any = true;
            }
        }
        if !any {
            return;
        }
        let mut fresh = SpillCells::new(cur.map.clone())
            .with_anchors(cur.anchors.clone())
            .with_source(cur.fixed.clone(), calc, cur.masked.clone());
        fresh.stale = cur.stale;
        self.spill = Arc::new(fresh);
    }

    /// [`Overlay::forget_calc`] of every cell of `range` (walks the map, not the range).
    pub fn forget_calc_in(&mut self, range: vg_core::CellRange) {
        let keys: Vec<Key> = self
            .spill
            .calc
            .keys()
            .filter(|k| range.contains(vg_core::CellRef { row: k.0, col: k.1 }))
            .copied()
            .collect();
        self.forget_calc(keys);
    }

    /// Logical cells of the source array ranges other than their anchors (see
    /// [`SpillCells::masked`]), under the current axis maps.
    pub fn masked_keys(&self) -> FxHashSet<Key> {
        let mut out = FxHashSet::default();
        if self.src_arrays.is_empty() {
            return out;
        }
        let inv = self.src_inverse();
        for a in self.src_arrays.iter() {
            for sr in a.anchor.0..=a.last.0 {
                for sc in a.anchor.1..=a.last.1 {
                    if (sr, sc) == a.anchor {
                        continue;
                    }
                    if let Some(k) = self.logical_of(&inv, sr, sc) {
                        out.insert(k);
                    }
                }
            }
        }
        out
    }

    /// True when rows or columns were inserted/deleted (logical != source coordinates).
    pub fn is_mapped(&self) -> bool {
        self.rows_map.is_some() || self.cols_map.is_some()
    }
    /// True when any row/column insert or delete is in effect on this sheet.
    pub fn structurally_edited(&self) -> bool {
        self.structural > 0 || self.is_mapped()
    }
    pub fn max_col(&self) -> Option<Col> {
        self.cells.keys().map(|k| k.1).max()
    }
    /// Like `max_col`, counting spill cells too (cached for the spill).
    pub fn max_col_with_spill(&self) -> Option<Col> {
        self.max_col().max(self.spill.max_col)
    }
}

/// Inverse axis maps (source -> logical) of an overlay; see [`Overlay::logical_of`].
pub struct SrcInverse {
    rows: Option<Inverse>,
    cols: Option<Inverse>,
}

/// Per-snapshot lookup structures for fast column scans.
#[derive(Default, Debug)]
struct EditIndex {
    /// Column -> rows with edits (ascending).
    by_col: FxHashMap<Col, Vec<Row>>,
    rows: FxHashSet<Row>,
}

impl EditIndex {
    fn build<'k>(keys: impl Iterator<Item = &'k Key>) -> EditIndex {
        let mut ix = EditIndex::default();
        for &(r, c) in keys {
            ix.by_col.entry(c).or_default().push(r);
            ix.rows.insert(r);
        }
        for v in ix.by_col.values_mut() {
            v.sort_unstable();
        }
        ix
    }
}

/// Walks the ascending edit rows of one column (user edits and spill cells) alongside a scan.
struct ColCursor<'a> {
    a: &'a [Row],
    b: &'a [Row],
    i: usize,
    j: usize,
}

impl<'a> ColCursor<'a> {
    fn new(a: &'a [Row], b: &'a [Row], start: Row) -> Self {
        ColCursor {
            a,
            b,
            i: a.partition_point(|&r| r < start),
            j: b.partition_point(|&r| r < start),
        }
    }
    /// Whether row `r` (ascending across calls) has an overlay cell.
    fn hit(&mut self, r: Row) -> bool {
        while self.i < self.a.len() && self.a[self.i] < r {
            self.i += 1;
        }
        while self.j < self.b.len() && self.b[self.j] < r {
            self.j += 1;
        }
        (self.i < self.a.len() && self.a[self.i] == r)
            || (self.j < self.b.len() && self.b[self.j] == r)
    }
}

/// How a window of logical columns is read from the source.
enum ColPlan {
    /// Logical columns are source columns.
    Identity,
    /// Read `src` from the source (if any column is source-backed) and pick `idx[k]` (an index
    /// into that read) for logical column `k` of the window, or blank.
    Mapped {
        src: Option<Range<Col>>,
        idx: Vec<Option<usize>>,
        /// The source read is exactly the window (cells can be passed on as they are).
        contiguous: bool,
    },
}

/// Empties a row buffer so its allocation can be reused for rows of another lifetime (the
/// in-place `collect` keeps the allocation; nothing is converted because it is empty).
fn recycle<'b>(mut v: Vec<Raw<'_>>) -> Vec<Raw<'b>> {
    v.clear();
    v.into_iter().map(|_| Raw::Empty).collect()
}

/// Immutable (source + overlay) snapshot. Cheap to clone via Arc.
pub struct LogicalTable {
    pub src: Arc<dyn TableSource>,
    pub overlay: Arc<Overlay>,
    /// Source rows at the time appended rows were first created (None = no appended rows).
    /// Ignored while a row map exists (the map's length is the source-backed row count).
    pub append_base: Option<Row>,
    /// Formula-provider view: spill cells (derived values) are not visible.
    hide_spill: bool,
    index: Arc<OnceLock<EditIndex>>,
}

impl LogicalTable {
    pub fn new(src: Arc<dyn TableSource>, overlay: Arc<Overlay>, append_base: Option<Row>) -> Self {
        LogicalTable {
            src,
            overlay,
            append_base,
            hide_spill: false,
            index: Arc::default(),
        }
    }

    /// The same snapshot without its spill cells: what formulas must see as data (a spill that
    /// saw its own values would block itself). Shares the edit index; O(1).
    pub fn hiding_spill(self: &Arc<Self>) -> Arc<LogicalTable> {
        if self.overlay.spill.map.is_empty() {
            return self.clone();
        }
        Arc::new(LogicalTable {
            src: self.src.clone(),
            overlay: self.overlay.clone(),
            append_base: self.append_base,
            hide_spill: true,
            index: self.index.clone(),
        })
    }

    fn spills(&self) -> bool {
        !self.hide_spill && !self.overlay.spill.map.is_empty()
    }

    /// Whether any derived cell is visible in this view (spill cells, recalculated or masked
    /// source cells).
    fn derived(&self) -> bool {
        self.spills() || self.overlay.spill.has_source()
    }

    /// True when any cell of the overlay can differ from the source (edits or derived cells).
    pub fn has_cell_edits(&self) -> bool {
        !self.overlay.cells.is_empty() || self.derived()
    }

    /// Index of the user's edits.
    fn index(&self) -> &EditIndex {
        self.index
            .get_or_init(|| EditIndex::build(self.overlay.cells.keys()))
    }

    /// Whether logical row `r` holds an edit or a visible spill cell.
    fn row_has_cells(&self, r: Row) -> bool {
        (!self.overlay.cells.is_empty() && self.index().rows.contains(&r))
            || (self.derived() && self.overlay.spill.index().rows.contains(&r))
    }

    /// Ascending rows of column `col` with edits, and with visible spill cells.
    fn col_edit_rows(&self, col: Col) -> (&[Row], &[Row]) {
        let a = if self.overlay.cells.is_empty() {
            &[][..]
        } else {
            self.index().by_col.get(&col).map_or(&[][..], |v| v)
        };
        let b = if self.derived() {
            self.overlay
                .spill
                .index()
                .by_col
                .get(&col)
                .map_or(&[][..], |v| v)
        } else {
            &[]
        };
        (a, b)
    }

    /// Logical rows backed by the source (grows while a CSV indexes; includes inserted blank
    /// rows once rows were inserted in the middle).
    pub fn src_rows(&self) -> u64 {
        if let Some(m) = &self.overlay.rows_map {
            return m.len();
        }
        self.append_base.unwrap_or_else(|| self.src.info().rows)
    }

    pub fn rows(&self) -> u64 {
        let src = self.src_rows();
        let spill = if self.spills() {
            self.overlay.spill.end.saturating_sub(src)
        } else {
            0
        };
        src + self.overlay.appended.max(spill)
    }

    /// Logical columns backed by the source (or blank inserted columns).
    pub fn src_cols(&self) -> Col {
        match &self.overlay.cols_map {
            Some(m) => m.backed(self.src.info().cols as u64) as Col,
            None => self.src.info().cols,
        }
    }

    pub fn cols(&self) -> Col {
        let src = self.src_cols();
        let m = if self.spills() {
            self.overlay.max_col_with_spill()
        } else {
            self.overlay.max_col()
        };
        m.map_or(src, |m| src.max(m + 1))
    }

    /// The user's edit of a cell (spill cells are not edits).
    pub fn edit(&self, r: Row, c: Col) -> Option<&CellEdit> {
        if self.overlay.cells.is_empty() {
            return None;
        }
        self.overlay.cells.get(&(r, c))
    }

    /// The overlay's cell as a reader sees it: the user's edit, else a spilled value.
    fn cell_raw(&self, r: Row, c: Col) -> Option<Raw<'_>> {
        if let Some(e) = self.overlay.cells.get(&(r, c)) {
            return Some(edited(e));
        }
        let sp = &self.overlay.spill;
        if self.spills() {
            if let Some(v) = sp.map.get(&(r, c)) {
                return Some(Raw::from(v));
            }
        }
        if sp.has_source() {
            if let Some(v) = sp.calc.get(&(r, c)) {
                return Some(Raw::from(v));
            }
            if sp.masked.contains(&(r, c)) {
                return Some(Raw::Empty);
            }
        }
        None
    }

    /// Whether a cell holds a spilled (derived) value rather than data of its own.
    pub fn is_spilled(&self, r: Row, c: Col) -> bool {
        self.spills()
            && !self.overlay.cells.contains_key(&(r, c))
            && self.overlay.spill.map.contains_key(&(r, c))
    }

    /// Source row of logical row `r` (None for inserted and appended rows).
    pub fn src_row(&self, r: Row) -> Option<Row> {
        match &self.overlay.rows_map {
            Some(m) => m.get(r),
            None => (r < self.src_rows()).then_some(r),
        }
    }

    /// Source column of logical column `c` (None for inserted columns and columns past the
    /// mapped width).
    pub fn src_col(&self, c: Col) -> Option<Col> {
        match &self.overlay.cols_map {
            Some(m) => m.get(c as u64).map(|x| x as Col),
            None => Some(c),
        }
    }

    /// Source cell of logical cell (r, c), if it is backed by the source.
    pub fn src_cell(&self, r: Row, c: Col) -> Option<(Row, Col)> {
        Some((self.src_row(r)?, self.src_col(c)?))
    }

    /// [`Self::src_cell`] for a caller that already knows `src_rows()` (`TableSource::info` is
    /// not free, so per-cell loops read the row count once).
    pub fn src_cell_in(&self, src_rows: u64, r: Row, c: Col) -> Option<(Row, Col)> {
        let sr = match &self.overlay.rows_map {
            Some(m) => m.get(r)?,
            None => (r < src_rows).then_some(r)?,
        };
        Some((sr, self.src_col(c)?))
    }

    /// [`TableSource::style`] given `src_rows()` (see [`Self::src_cell_in`]): what the user
    /// formatted first, then the source cell's own format. The source's whole-column and
    /// whole-row defaults are not consulted (see [`Self::style_with`]).
    /// Whether logical cell (`r`, `c`) shows something else than its source cell: an edit or a
    /// derived value.
    pub fn is_overlaid(&self, r: Row, c: Col) -> bool {
        self.has_cell_edits() && self.cell_raw(r, c).is_some()
    }

    pub fn style_in(&self, src_rows: u64, row: Row, col: Col) -> StyleId {
        self.style_with(src_rows, row, col, None)
    }

    /// [`Self::style_in`] that also falls back to the source's whole-column and whole-row
    /// default formats `defaults` for cells the source does not have (an empty cell without a
    /// format of its own).
    pub fn style_with(
        &self,
        src_rows: u64,
        row: Row,
        col: Col,
        defaults: Option<&SrcDefaults>,
    ) -> StyleId {
        let layer = &self.overlay.style;
        if let Some(&s) = layer.cells.get(&(row, col)) {
            return s;
        }
        let (rl, cl) = (layer.rows.get(&row), layer.cols.get(&col));
        // The source's format of the cell. The file's row and column defaults count for
        // cells the file does not have, not for one that holds something.
        let src = if row >= src_rows {
            let past = self.overlay.rows_map.is_none();
            match (defaults, self.src_col(col)) {
                (Some(d), Some(sc)) if past => d.get(row, sc),
                _ => 0,
            }
        } else {
            match self.src_cell_in(src_rows, row, col) {
                Some((sr, sc)) => match self.src.style(sr, sc) {
                    0 => match defaults {
                        Some(d)
                            if self.edit(row, col).is_none()
                                && self.src_value(row, col) == Value::Empty =>
                        {
                            d.get(sr, sc)
                        }
                        _ => 0,
                    },
                    s => s,
                },
                None => 0,
            }
        };
        apply_lines(rl, cl, layer.all.as_ref(), src)
    }

    /// The merged ranges, in logical coordinates: the user's, or the source's while no merge
    /// or structural edit has happened.
    pub fn merges(&self) -> Arc<MergeSet> {
        let layer = &self.overlay.style;
        match &layer.merges {
            Some(m) => m.clone(),
            None if self.src.info().done => layer
                .src_merges
                .get_or_init(|| Arc::new(MergeSet::new(self.src.merges())))
                .clone(),
            None => Arc::new(MergeSet::new(self.src.merges())),
        }
    }

    /// The formula of cell (row, col) as the user sees and edits it (formula bar, copy,
    /// fill): like [`TableSource::formula`], except that an ordinary formula of the source
    /// (stored without an array flag, so written for legacy implicit intersection) shows that
    /// intersection with the `@` operator, as Excel 365 does (`SUM(@H1:H3*2)`; see
    /// [`crate::source::legacy_shown`]). The save writes the source text unchanged.
    pub fn formula_shown(
        &self,
        row: Row,
        col: Col,
        sheet: vg_core::SheetId,
        names: &crate::source::RangeNames,
    ) -> Option<Cow<'_, str>> {
        let src_rows = self.src_rows();
        if self.edit(row, col).is_some() || row >= src_rows {
            return self.formula_in(src_rows, row, col);
        }
        let (sr, sc) = self.src_cell_in(src_rows, row, col)?;
        let text = self.src.formula(sr, sc)?;
        if self.src.array_formula(sr, sc).is_none() {
            if let Some(t) = crate::source::legacy_shown(&text, sheet, names) {
                return Some(Cow::Owned(t));
            }
        }
        Some(text)
    }

    /// [`TableSource::formula`] given `src_rows()` (see [`Self::src_cell_in`]).
    pub fn formula_in(&self, src_rows: u64, row: Row, col: Col) -> Option<Cow<'_, str>> {
        match self.edit(row, col) {
            Some(e) if e.formula => {
                Some(Cow::Borrowed(e.input.strip_prefix('=').unwrap_or(&e.input)))
            }
            Some(_) => None,
            None if row < src_rows => {
                let (sr, sc) = self.src_cell_in(src_rows, row, col)?;
                self.src.formula(sr, sc)
            }
            None => None,
        }
    }

    /// Value as seen by formulas and the feed (edits first, then the source).
    pub fn value(&self, r: Row, c: Col) -> Value {
        match self.cell_raw(r, c) {
            Some(raw) => raw.to_value(),
            None => self.src_value(r, c),
        }
    }

    /// Rich-text runs of the source cell shown at logical (`r`, `c`), when the user has not
    /// edited it (an edit is plain text).
    pub fn src_rich(&self, r: Row, c: Col) -> Option<Arc<str>> {
        if r >= self.src_rows() || self.edit(r, c).is_some() {
            return None;
        }
        let (sr, sc) = self.src_cell(r, c)?;
        self.src.rich_text(sr, sc)
    }

    pub fn src_value(&self, r: Row, c: Col) -> Value {
        if r >= self.src_rows() {
            return Value::Empty;
        }
        let Some((sr, sc)) = self.src_cell(r, c) else {
            return Value::Empty;
        };
        let mut v = Value::Empty;
        let _ = self.src.read(sr..sr + 1, sc..sc + 1, &mut |_, cells| {
            v = cells[0].to_value()
        });
        v
    }

    /// Number-format code that applies to a cell, if any override exists.
    pub fn fmt_override(&self, r: Row, c: Col) -> Option<&Arc<str>> {
        if self.overlay.fmt.is_empty() && self.overlay.col_fmt.is_empty() {
            return None;
        }
        self.overlay
            .fmt
            .get(&(r, c))
            .or_else(|| self.overlay.col_fmt.get(&c))
    }

    /// Source-backed row segments of logical rows `rows` (clipped to `src_rows()`).
    fn row_segs(&self, rows: Range<Row>) -> Vec<Seg> {
        let end = rows.end.min(self.src_rows());
        if rows.start >= end {
            return Vec::new();
        }
        match &self.overlay.rows_map {
            Some(m) => m.segments(rows.start..end).collect(),
            None => vec![Seg {
                start: rows.start,
                len: end - rows.start,
                src: Some(rows.start),
            }],
        }
    }

    fn col_plan(&self, cols: &Range<Col>) -> ColPlan {
        let Some(m) = &self.overlay.cols_map else {
            return ColPlan::Identity;
        };
        let srcs: Vec<Option<Col>> = cols
            .clone()
            .map(|c| m.get(c as u64).map(|x| x as Col))
            .collect();
        let lo = srcs.iter().flatten().min().copied();
        let hi = srcs.iter().flatten().max().copied();
        match (lo, hi) {
            (Some(lo), Some(hi)) => {
                let idx: Vec<Option<usize>> =
                    srcs.iter().map(|s| s.map(|x| (x - lo) as usize)).collect();
                let contiguous = idx.iter().enumerate().all(|(k, i)| *i == Some(k));
                ColPlan::Mapped {
                    src: Some(lo..hi + 1),
                    idx,
                    contiguous,
                }
            }
            _ => ColPlan::Mapped {
                src: None,
                idx: vec![None; cols.len()],
                contiguous: false,
            },
        }
    }

    /// One logical row made only of overlay edits (inserted or appended rows).
    fn overlay_row<'a>(&'a self, r: Row, cols: &Range<Col>, row: &mut Vec<Raw<'a>>) {
        row.clear();
        row.extend(
            cols.clone()
                .map(|c| self.cell_raw(r, c).unwrap_or(Raw::Empty)),
        );
    }

    /// `read` once rows or columns were inserted/deleted (segment by segment).
    fn read_mapped(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        let plan = self.col_plan(&cols);
        let ix = self.has_cell_edits();
        let mut blank: Vec<Raw<'_>> = Vec::with_capacity(cols.len());
        let mut spare: Vec<Raw<'static>> = Vec::with_capacity(cols.len());
        for seg in self.row_segs(rows.start..end) {
            let src_range = match &plan {
                ColPlan::Identity => Some(cols.clone()),
                ColPlan::Mapped { src, .. } => src.clone(),
            };
            match (seg.src, src_range) {
                (Some(s0), Some(sc)) => {
                    self.src.read(s0..s0 + seg.len, sc, &mut |sr, cells| {
                        let r = seg.start + (sr - s0);
                        let edited_row = ix && self.row_has_cells(r);
                        let mut row = recycle(std::mem::take(&mut spare));
                        match &plan {
                            ColPlan::Identity if !edited_row => return f(r, cells),
                            ColPlan::Mapped {
                                contiguous: true, ..
                            } if !edited_row => return f(r, cells),
                            ColPlan::Identity => {
                                row.extend(cells.iter().zip(cols.clone()).map(|(raw, c)| {
                                    self.cell_raw(r, c).unwrap_or_else(|| raw.clone())
                                }));
                            }
                            ColPlan::Mapped { idx, .. } => {
                                row.extend(idx.iter().zip(cols.clone()).map(|(i, c)| {
                                    let edit = if edited_row {
                                        self.cell_raw(r, c)
                                    } else {
                                        None
                                    };
                                    edit.unwrap_or_else(|| {
                                        i.and_then(|i| cells.get(i)).map_or(Raw::Empty, Raw::clone)
                                    })
                                }));
                            }
                        }
                        f(r, &row);
                        spare = recycle(row);
                    })?;
                }
                _ => {
                    for r in seg.start..seg.start + seg.len {
                        self.overlay_row(r, &cols, &mut blank);
                        f(r, &blank);
                    }
                }
            }
        }
        for r in rows.start.max(src_rows)..end {
            self.overlay_row(r, &cols, &mut blank);
            f(r, &blank);
        }
        Ok(())
    }

    /// `scan_col` once rows or columns were inserted/deleted (segment by segment).
    fn scan_col_mapped(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        let (ea, eb) = self.col_edit_rows(col);
        let sc = self.src_col(col);
        let mut i = ColCursor::new(ea, eb, rows.start);
        let mut emit = |r: Row, raw: &Raw<'_>, i: &mut ColCursor<'_>| {
            if i.hit(r) {
                if let Some(e) = self.cell_raw(r, col) {
                    return f(r, &e);
                }
            }
            f(r, raw)
        };
        for seg in self.row_segs(rows.start..end) {
            match (seg.src, sc) {
                (Some(s0), Some(sc)) => {
                    self.src
                        .scan_col(sc, s0..s0 + seg.len, cancel, &mut |sr, raw| {
                            emit(seg.start + (sr - s0), raw, &mut i)
                        })?
                }
                _ => {
                    for r in seg.start..seg.start + seg.len {
                        if (r - seg.start) % 4096 == 0 && cancel.is_cancelled() {
                            return Err(CoreError::Cancelled);
                        }
                        emit(r, &Raw::Empty, &mut i);
                    }
                }
            }
        }
        for r in rows.start.max(src_rows)..end {
            if (r - src_rows) % 4096 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            emit(r, &Raw::Empty, &mut i);
        }
        Ok(())
    }
}

fn edited<'a>(e: &'a CellEdit) -> Raw<'a> {
    Raw::from(&e.value)
}

impl TableSource for LogicalTable {
    fn info(&self) -> TableInfo {
        let mut i = self.src.info();
        i.rows = self.rows();
        i.cols = self.cols();
        i
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        let src_cols = self.src.info().cols;
        match self.src_col(col) {
            Some(sc) if sc < src_cols && col < self.src_cols() => self.src.header(sc),
            _ => Cow::Owned(col_name(col)),
        }
    }
    fn col_hint(&self, col: Col) -> vg_core::ColType {
        match self.src_col(col) {
            Some(sc) => self.src.col_hint(sc),
            None => vg_core::ColType::Mixed,
        }
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        if self.overlay.is_mapped() {
            return self.read_mapped(rows, cols, f);
        }
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        if rows.start < src_rows {
            let ix = self.has_cell_edits();
            self.src.read(
                rows.start..end.min(src_rows),
                cols.clone(),
                &mut |r, cells| match ix && self.row_has_cells(r) {
                    true => {
                        let row: Vec<Raw<'_>> = cells
                            .iter()
                            .zip(cols.clone())
                            .map(|(raw, c)| self.cell_raw(r, c).unwrap_or_else(|| raw.clone()))
                            .collect();
                        f(r, &row);
                    }
                    false => f(r, cells),
                },
            )?;
        }
        let mut row: Vec<Raw<'_>> = Vec::with_capacity(cols.len());
        for r in rows.start.max(src_rows)..end {
            self.overlay_row(r, &cols, &mut row);
            f(r, &row);
        }
        Ok(())
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        if self.overlay.is_mapped() {
            return self.scan_col_mapped(col, rows, cancel, f);
        }
        let src_rows = self.src_rows();
        let end = rows.end.min(self.rows());
        let (ea, eb) = self.col_edit_rows(col);
        if rows.start < src_rows {
            let mut i = ColCursor::new(ea, eb, rows.start);
            self.src
                .scan_col(col, rows.start..end.min(src_rows), cancel, &mut |r, raw| {
                    if i.hit(r) {
                        if let Some(e) = self.cell_raw(r, col) {
                            return f(r, &e);
                        }
                    }
                    f(r, raw)
                })?;
        }
        for r in rows.start.max(src_rows)..end {
            if (r - src_rows) % 4096 == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let raw = self.cell_raw(r, col).unwrap_or(Raw::Empty);
            f(r, &raw);
        }
        Ok(())
    }
    fn partition(&self, n: usize) -> Vec<Range<Row>> {
        let rows = self.rows();
        if self.overlay.rows_map.is_some() {
            // Source seek points no longer line up with logical rows: split evenly.
            let n = (n.max(1) as u64).min(rows.max(1));
            let step = rows.div_ceil(n).max(1);
            return (0..n)
                .map(|i| (i * step).min(rows)..((i + 1) * step).min(rows))
                .collect();
        }
        let mut p = self.src.partition(n);
        match p.last_mut() {
            Some(last) => last.end = last.end.max(rows),
            None => p.push(0..rows),
        }
        p
    }
    fn anchor_to_row(&self, a: RowAnchor) -> Row {
        match (&self.overlay.rows_map, a) {
            (None, _) => self.src.anchor_to_row(a),
            (Some(_), RowAnchor::Row(r)) => r,
            // Byte anchors only exist while a file indexes, which rules out row edits; map the
            // source row back as well as possible anyway.
            (Some(m), a) => {
                let sr = self.src.anchor_to_row(a);
                m.inverse().get(sr).unwrap_or(sr).min(self.rows())
            }
        }
    }
    fn row_to_anchor(&self, r: Row) -> RowAnchor {
        match &self.overlay.rows_map {
            None => self.src.row_to_anchor(r),
            Some(_) => RowAnchor::Row(r),
        }
    }
    fn formula(&self, row: Row, col: Col) -> Option<Cow<'_, str>> {
        self.formula_in(self.src_rows(), row, col)
    }
    fn style(&self, row: Row, col: Col) -> StyleId {
        self.style_in(self.src_rows(), row, col)
    }
    fn merges(&self) -> Vec<CellRange> {
        LogicalTable::merges(self).to_vec()
    }
    fn byte_search(
        &self,
        q: &SearchQuery,
        cancel: &Cancel,
        sink: &mut dyn FnMut(Row, Col),
    ) -> Option<Result<()>> {
        if self.overlay.is_empty() {
            self.src.byte_search(q, cancel, sink)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::MemTable;

    fn lt(overlay: Overlay) -> LogicalTable {
        let src: Arc<dyn TableSource> = Arc::new(MemTable::from_rows(
            None,
            (0..5)
                .map(|r| vec![Value::Number(r as f64), Value::Text(format!("t{r}").into())])
                .collect(),
        ));
        let base = (overlay.appended > 0).then_some(5);
        LogicalTable::new(src, Arc::new(overlay), base)
    }

    #[test]
    fn edits_and_appended_rows_are_visible_to_reads_and_scans() {
        let mut o = Overlay::default();
        o.cells.insert(
            (1, 0),
            CellEdit {
                input: "x".into(),
                value: Value::Text("x".into()),
                formula: false,
                array: None,
            },
        );
        o.cells.insert(
            (6, 3),
            CellEdit {
                input: "7".into(),
                value: Value::Number(7.0),
                formula: false,
                array: None,
            },
        );
        o.appended = 2;
        let t = lt(o);
        assert_eq!(t.rows(), 7);
        assert_eq!(t.cols(), 4);
        let mut col0 = vec![];
        t.scan_col(0, 0..10, &Cancel::new(), &mut |r, raw| {
            col0.push((r, raw.to_value()))
        })
        .unwrap();
        assert_eq!(col0.len(), 7);
        assert_eq!(col0[1].1, Value::Text("x".into()));
        assert_eq!(col0[2].1, Value::Number(2.0));
        assert_eq!(col0[6].1, Value::Empty);
        let mut rows = vec![];
        t.read(0..7, 0..4, &mut |r, cells| {
            rows.push((r, cells.iter().map(|c| c.to_value()).collect::<Vec<_>>()))
        })
        .unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[1].1[0], Value::Text("x".into()));
        assert_eq!(rows[6].1[3], Value::Number(7.0));
        assert_eq!(t.value(6, 3), Value::Number(7.0));
        assert_eq!(t.value(3, 1), Value::Text("t3".into()));
        let p = t.partition(3);
        assert_eq!(p.last().unwrap().end, 7);
    }

    #[test]
    fn spill_cells_are_values_for_readers_but_hidden_from_the_provider_view() {
        let mut o = Overlay::default();
        o.set_spill(
            [
                ((1, 0), Value::Number(2.0)),
                ((7, 2), Value::Text("z".into())),
            ]
            .into_iter()
            .collect(),
        );
        let t = Arc::new(lt(o));
        // Rows and columns grow to hold the spill; reads and scans see the values.
        assert_eq!(t.rows(), 8);
        assert_eq!(t.cols(), 3);
        assert_eq!(t.value(1, 0), Value::Number(2.0));
        assert!(t.edit(1, 0).is_none(), "a spill cell is not an edit");
        assert!(t.is_spilled(7, 2));
        let mut col2 = vec![];
        t.scan_col(2, 0..8, &Cancel::new(), &mut |r, raw| {
            col2.push((r, raw.to_value()))
        })
        .unwrap();
        assert_eq!(col2.last(), Some(&(7, Value::Text("z".into()))));
        // The formula engine's view has none of it.
        let h = t.hiding_spill();
        assert_eq!(h.rows(), 5);
        assert_eq!(h.cols(), 2);
        assert_eq!(h.value(1, 0), Value::Number(1.0));
        assert!(!h.is_spilled(7, 2));
    }

    #[test]
    fn recalculated_and_masked_source_cells_are_seen_by_every_reader() {
        let mut o = Overlay::default();
        // (1,0): a source array's cell still covered by its spill; (2,0): one it no longer
        // covers; (3,1): a recalculated source formula.
        let spill: FxHashMap<Key, Value> = [((1, 0), Value::Number(10.0))].into_iter().collect();
        let calc: FxHashMap<Key, Value> =
            [((3, 1), Value::Text("new".into()))].into_iter().collect();
        let masked: FxHashSet<Key> = [(1, 0), (2, 0)].into_iter().collect();
        o.spill = Arc::new(SpillCells::new(spill).with_source(
            FxHashSet::default(),
            Arc::new(calc),
            Arc::new(masked),
        ));
        o.cells.insert(
            (2, 0),
            CellEdit {
                input: "x".into(),
                value: Value::Text("x".into()),
                formula: false,
                array: None,
            },
        );
        let t = Arc::new(lt(o.clone()));
        assert_eq!(t.value(1, 0), Value::Number(10.0));
        assert_eq!(t.value(2, 0), Value::Text("x".into()), "an edit wins");
        assert_eq!(t.value(3, 1), Value::Text("new".into()));
        let h = t.hiding_spill();
        // The provider sees no spill value, never the source's cached values in masked
        // cells, and the recalculated source value.
        assert_eq!(h.value(1, 0), Value::Empty);
        assert_eq!(h.value(3, 1), Value::Text("new".into()));
        o.cells.clear();
        let t = Arc::new(lt(o));
        assert_eq!(t.value(2, 0), Value::Empty, "masked, not the cached 2");
        for view in [t.clone(), t.hiding_spill()] {
            let mut col0 = vec![];
            view.scan_col(0, 0..5, &Cancel::new(), &mut |r, raw| {
                col0.push((r, raw.to_value()))
            })
            .unwrap();
            assert_eq!(col0[2], (2, Value::Empty));
            let mut rows = vec![];
            view.read(0..5, 0..2, &mut |r, cells| {
                rows.push((r, cells.iter().map(|c| c.to_value()).collect::<Vec<_>>()))
            })
            .unwrap();
            assert_eq!(rows[2].1[0], Value::Empty);
            assert_eq!(rows[3].1[1], Value::Text("new".into()));
            assert_eq!(rows[4].1[0], Value::Number(4.0));
        }
    }
}
