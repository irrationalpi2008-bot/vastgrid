//! Formulas stored in the source (XLSX) and the formula engine.
//!
//! Opening a workbook evaluates nothing: every cell shows the value cached in the file
//! (ARCHITECTURE: "XLSX load trusts cached values"). For edits to recalculate the formulas
//! that depend on them, as in Excel, the stored formulas are registered with the engine once
//! their sheet has finished loading, by the background formula scan (`crate::structure`,
//! [`register`]), which enumerates them with `TableSource::for_each_formula`
//! (O(formulas)). Registration never evaluates: each formula is stored CLEAN with its cached
//! value (`vg_formula::Engine::set_formula_cached`), its precedents taken from its text. It
//! runs in slices of [`SLICE_FORMULAS`] formulas, each under the engine lock only briefly, so
//! the UI and the viewport keep working.
//!
//! - A formula whose cached value is missing (no `<v>`), or a dynamic array cached as
//!   `#SPILL!` (its blocker is unknown), is registered dirty and computed by the next
//!   recalculation instead.
//! - Cells with a user edit (typed over) or inside a formula block are skipped: the user's
//!   content wins.
//! - Edits made before a sheet was registered (the user can type while the file loads) are
//!   replayed once its formulas are in the engine, so formulas registered with now-stale
//!   cached values are recalculated.
//!
//! Array formulas keep the file's semantics: a dynamic array (`ArrayFormula::dynamic`) is
//! registered as a dynamic-array formula whose spill is seeded with the cached values of its
//! range, a legacy Ctrl+Shift+Enter array as a fixed-range array formula
//! (`vg_formula::ArrayMode::Fixed`). The other cells of their ranges hold plain cached values
//! in the file; they are formula output, so the overlay masks them
//! (`SpillCells::masked`): readers see the engine's current spill there (published in the
//! overlay's spill map) or nothing, and the anchor is never blocked by its own cached cells.
//! A re-spill that shrinks leaves the cells it no longer covers empty, as in Excel.
//!
//! Formulas that use workbook defined names or structured references to Excel tables are
//! registered like any other (the document hands the names and tables to the engine:
//! `Formulas::set_names`, `Formulas::set_tables`). Formulas the engine cannot calculate
//! (names that are not defined or are defined through themselves, references to unknown
//! tables, functions it does not implement, external references to a link the file does not
//! list:
//! `vg_formula::Engine::unsupported_on`) are
//! not registered: they keep the value the file cached instead of turning into `#NAME?` on
//! the first edit of a precedent, and are counted per sheet ([`Skipped`],
//! `Document::formulas_not_recalculated`).
//!
//! Registration belongs to one engine: a scan records `DocShared::calc_epoch` when it starts
//! and every slice checks it under the engine lock, so a document re-targeted at another
//! file (which replaces the engine) never receives formulas of the previous file.
//!
//! Recalculated values are published by the write-back (`DocShared::write_back`) in
//! `SpillCells::calc`, which every reader (grid, jobs, provider, save feed) sees.
use crate::calc::Calc;
use crate::overlay::{LogicalTable, SpillCells, SrcArray};
use crate::shared::{Block, DocShared, Sheet};
use rustc_hash::FxHashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use vg_core::{
    ArrayFormula, ArrayVal, CellRange, CellRef, Col, ErrorKind, Row, SheetId, TableSource, Value,
};
use vg_formula::{ArrayMode, Unsupported};

/// Formulas registered per engine-lock acquisition.
pub const SLICE_FORMULAS: usize = 2048;

/// One formula stored in the source (SOURCE coordinates, text without '=').
pub struct SrcFormula {
    pub row: Row,
    pub col: Col,
    pub text: Box<str>,
}

/// Source formulas of a sheet left unregistered because the engine cannot calculate them
/// (`vg_formula::Engine::unsupported`): they keep showing the value the file cached, so an
/// edit never turns a correct value into `#NAME?`. Counted per reason.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Skipped {
    counts: Vec<(Unsupported, u64)>,
}

impl Skipped {
    /// Counts one formula skipped for `why`.
    pub fn add(&mut self, why: Unsupported) {
        match self.counts.iter_mut().find(|(u, _)| *u == why) {
            Some((_, n)) => *n += 1,
            None => self.counts.push((why, 1)),
        }
    }

    /// Total number of skipped formulas.
    pub fn total(&self) -> u64 {
        self.counts.iter().map(|(_, n)| n).sum()
    }

    /// Number skipped per reason.
    pub fn counts(&self) -> &[(Unsupported, u64)] {
        &self.counts
    }
}

/// Array semantics of the source formula whose array info is `af`, anchored at logical `at`.
pub fn mode_of(af: Option<ArrayFormula>, at: CellRef) -> ArrayMode {
    match af {
        Some(a) if a.dynamic => ArrayMode::Dynamic,
        Some(a) => ArrayMode::Fixed(CellRange {
            r0: at.row,
            c0: at.col,
            r1: at.row + a.last_row.saturating_sub(a.first_row),
            c1: at.col + a.last_col.saturating_sub(a.first_col),
        }),
        None => ArrayMode::Scalar,
    }
}

/// Which workbook defined names can stand for more than one cell (a range, or a formula
/// that may return one), for showing and saving `@` as Excel does: `=Rate*2` for a name of
/// a constant, `=@Rng*2` for a name of a range. Names it does not know (LET names, undefined
/// ones) count as ranges, which is always safe for evaluation.
#[derive(Debug, Default)]
pub struct RangeNames {
    /// (scope, upper-case name) -> stands for more than one cell.
    map: rustc_hash::FxHashMap<(Option<SheetId>, String), bool>,
}

impl RangeNames {
    pub fn new(names: &[vg_core::DefinedName]) -> RangeNames {
        let mut map = rustc_hash::FxHashMap::default();
        for n in names {
            let text = n.refers_to.trim();
            let text = text.strip_prefix('=').unwrap_or(text);
            let ctx = vg_formula::ParseCtx {
                sheet: n.scope.unwrap_or(SheetId(0)),
                sheet_names: Vec::new(),
            };
            let multi =
                vg_formula::parse(text, &ctx).map_or(true, |e| vg_formula::needs_array_eval(&e));
            map.entry((n.scope, n.name.to_uppercase())).or_insert(multi);
        }
        RangeNames { map }
    }

    /// Whether `name`, used in a formula on `sheet`, can stand for more than one cell.
    pub fn is_range(&self, sheet: SheetId, name: &str) -> bool {
        if self.map.is_empty() {
            return true;
        }
        let up = name.to_uppercase();
        let mut k = (Some(sheet), up);
        if let Some(&m) = self.map.get(&k) {
            return m;
        }
        k.0 = None;
        self.map.get(&k).copied().unwrap_or(true)
    }
}

/// The text of an ordinary (legacy) source formula `text` of sheet `sheet` with its implicit
/// intersection made explicit (`vg_formula::implicit_intersection`, printed with `@`), or
/// None when it has none (and no explicit `SINGLE` call) or does not parse. Formula text read
/// from a file is in the file dialect, which does not depend on the sheet it is on.
pub fn legacy_shown(text: &str, sheet: SheetId, names: &RangeNames) -> Option<String> {
    let ctx = vg_formula::ParseCtx {
        sheet,
        sheet_names: Vec::new(),
    };
    let e = vg_formula::parse(text, &ctx).ok()?;
    let x = vg_formula::implicit_intersection(&e, &|n| names.is_range(sheet, n));
    // An explicit `_xlfn.SINGLE(x)` of the file shows as `@x` too.
    let explicit = text.to_ascii_uppercase().contains("SINGLE(");
    match x {
        Some(x) => Some(vg_formula::print_with_at(&x)),
        None if explicit => Some(vg_formula::print_with_at(&e)),
        None => None,
    }
}

/// Values of the source cells `r0..=r1 x c0..=c1` (row-major).
fn read_block(src: &dyn TableSource, r0: Row, c0: Col, r1: Row, c1: Col) -> Vec<Value> {
    let cols = (c1 - c0 + 1) as usize;
    let rows = (r1 - r0 + 1) as usize;
    let mut out = vec![Value::Empty; rows * cols];
    let _ = src.read(r0..r1 + 1, c0..c1 + 1, &mut |r, cells| {
        let base = (r - r0) as usize * cols;
        for (i, c) in cells.iter().enumerate().take(cols) {
            out[base + i] = c.to_value();
        }
    });
    out
}

/// The cached result of the source formula at (sr, sc): its value, or for an array formula
/// the values of its whole range in the file as `Value::Array`.
fn cached_of(src: &dyn TableSource, sr: Row, sc: Col, af: Option<ArrayFormula>) -> Value {
    match af {
        Some(a) if (a.last_row, a.last_col) != (sr, sc) && a.last_row >= sr && a.last_col >= sc => {
            let data = read_block(src, sr, sc, a.last_row, a.last_col);
            Value::Array(Arc::new(ArrayVal {
                rows: (a.last_row - sr + 1) as u32,
                cols: a.last_col - sc + 1,
                data,
            }))
        }
        _ => read_block(src, sr, sc, sr, sc)
            .pop()
            .unwrap_or(Value::Empty),
    }
}

/// True when the cached result cannot be trusted and the formula must be computed: no
/// cached value at all, or a dynamic array that was blocked when saved.
fn needs_eval(cached: &Value, mode: ArrayMode) -> bool {
    let first = match cached {
        Value::Array(a) => a.data.first().cloned().unwrap_or_default(),
        v => v.clone(),
    };
    matches!(first, Value::Empty)
        || (mode == ArrayMode::Dynamic && first == Value::Error(ErrorKind::Spill))
}

/// Whether `sh` still shows `src` (not closed, saved over or replaced).
fn shows(sh: &Sheet, src: &Arc<dyn TableSource>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(&sh.data().src), Arc::as_ptr(src))
}

/// Registers the formulas `list` stored in `src` (the source of `sh`) with the engine of
/// epoch `epoch` (`DocShared::calc_epoch`), then replays earlier edits (see the module docs).
/// Returns false when the sheet stopped showing `src`, or the engine was replaced, midway
/// (nothing more to do), and the formulas left unregistered because the engine cannot
/// calculate them.
pub fn register(
    doc: &DocShared,
    sh: &Sheet,
    src: &Arc<dyn TableSource>,
    list: &[SrcFormula],
    epoch: u64,
) -> (bool, Skipped) {
    let sheet = sh.id;
    let mut skipped = Skipped::default();
    // Checked under the engine lock: the engine is still the one this scan started for.
    let current = || doc.calc_epoch.load(Ordering::Acquire) == epoch;
    if list.is_empty() || !doc.calc.lock().is_ok_and(|c| c.f.tracks_source()) {
        return (true, skipped);
    }
    // Array formulas the engine cannot calculate stay plain cells with their cached values
    // (and are counted below, when the engine refuses them).
    let names = doc.names_provider();
    let array_anchors: Vec<&SrcFormula> = list
        .iter()
        .filter(|f| src.array_formula(f.row, f.col).is_some())
        .collect();
    let unsupported: FxHashSet<(Row, Col)> = if array_anchors.is_empty() {
        FxHashSet::default()
    } else {
        let Ok(mut calc) = doc.calc.lock() else {
            return (false, skipped);
        };
        array_anchors
            .iter()
            .filter(|f| calc.f.unsupported(&names, sheet, &f.text).is_some())
            .map(|f| (f.row, f.col))
            .collect()
    };
    // The arrays first: from now on their cached cells are formula output (masked) and
    // published as spill cells, so nothing can be blocked by them.
    let arrays: Vec<(SrcArray, ArrayFormula)> = list
        .iter()
        .filter(|f| !unsupported.contains(&(f.row, f.col)))
        .filter_map(|f| {
            let a = src.array_formula(f.row, f.col)?;
            Some((
                SrcArray {
                    anchor: (f.row, f.col),
                    last: (a.last_row.max(f.row), a.last_col.max(f.col)),
                    dynamic: a.dynamic,
                },
                a,
            ))
        })
        .collect();
    if !arrays.is_empty() {
        let Ok(_calc) = doc.calc.lock() else {
            return (false, skipped);
        };
        if !current() {
            return (false, skipped);
        }
        let Ok(mut st) = sh.state.write() else {
            return (false, skipped);
        };
        if !std::ptr::addr_eq(Arc::as_ptr(&st.data.src), Arc::as_ptr(src)) {
            return (false, skipped);
        }
        st.update_overlay(|o| {
            o.src_arrays = Arc::new(arrays.iter().map(|(a, _)| a.clone()).collect());
            let cur = o.spill.clone();
            let mut map = cur.map.clone();
            let mut anchors = cur.anchors.clone();
            let mut fixed = cur.fixed.clone();
            let inv = o.src_inverse();
            for (a, _) in &arrays {
                let (Some(ka), Some(kl)) = (
                    o.logical_of(&inv, a.anchor.0, a.anchor.1),
                    o.logical_of(&inv, a.last.0, a.last.1),
                ) else {
                    continue;
                };
                // A single-cell array (legacy or dynamic) is still an array formula when
                // saved: without `t="array"` Excel would evaluate it with implicit
                // intersection.
                anchors.insert(ka, kl);
                if !a.dynamic {
                    fixed.insert(ka);
                }
                let vals = read_block(&**src, a.anchor.0, a.anchor.1, a.last.0, a.last.1);
                let cols = (a.last.1 - a.anchor.1 + 1) as usize;
                for (i, v) in vals.into_iter().enumerate() {
                    let sr = a.anchor.0 + (i / cols) as Row;
                    let sc = a.anchor.1 + (i % cols) as Col;
                    if (sr, sc) == a.anchor || matches!(v, Value::Empty) {
                        continue;
                    }
                    if let Some(k) = o.logical_of(&inv, sr, sc) {
                        map.insert(k, v);
                    }
                }
            }
            let mut masked = (*cur.masked).clone();
            masked.extend(o.masked_keys());
            let masked = Arc::new(masked);
            let mut fresh = SpillCells::new(map).with_anchors(anchors).with_source(
                fixed,
                cur.calc.clone(),
                masked,
            );
            fresh.stale = cur.stale;
            o.spill = Arc::new(fresh);
        });
        drop(st);
        doc.invalidate(sheet);
    }
    let mut dirty = false;
    for chunk in list.chunks(SLICE_FORMULAS) {
        let Ok(mut calc) = doc.calc.lock() else {
            return (false, skipped);
        };
        if !current() || !shows(sh, src) {
            return (false, skipped);
        }
        let (data, blocks) = match sh.state.read() {
            Ok(st) => (st.data.clone(), st.blocks.clone()),
            Err(_) => return (false, skipped),
        };
        let p = doc.provider();
        let inv = data.overlay.src_inverse();
        let masked = &data.overlay.spill.masked;
        let mut any = false;
        for f in chunk {
            let Some(key) = data.overlay.logical_of(&inv, f.row, f.col) else {
                continue;
            };
            let at = CellRef {
                row: key.0,
                col: key.1,
            };
            if data.edit(key.0, key.1).is_some()
                || masked.contains(&key)
                || blocks.iter().any(|b| b.range.contains(at))
                || calc.f.array_mode(sheet, at).is_some()
            {
                continue;
            }
            let af = src.array_formula(f.row, f.col);
            let mode = mode_of(af, at);
            let cached = cached_of(&**src, f.row, f.col, af);
            let eval = needs_eval(&cached, mode);
            match calc
                .f
                .set_formula_stored(&p, sheet, at, &f.text, mode, (!eval).then_some(cached))
            {
                Ok(()) => {
                    dirty |= eval;
                    any = true;
                }
                Err(why) => skipped.add(why),
            }
        }
        if any {
            calc.any = true;
        }
        drop(calc);
        std::thread::yield_now();
    }
    // Replay the edits made before these formulas were in the engine.
    let Ok(mut calc) = doc.calc.lock() else {
        return (false, skipped);
    };
    if !current() {
        return (false, skipped);
    }
    let replayed = replay_edits(doc, &mut calc);
    drop(calc);
    if dirty || replayed {
        doc.recalc_wanted.store(true, Ordering::Release);
        doc.notify.wake();
    }
    (true, skipped)
}

/// Marks every cell the user changed (edits, formula blocks, spills of entered formulas) as
/// changed, so formulas registered with cached values computed from the file's inputs
/// recalculate. Returns true when there was anything to replay.
fn replay_edits(doc: &DocShared, calc: &mut Calc) -> bool {
    let mut any = false;
    for sh in doc.sheet_list() {
        let (data, blocks) = match sh.state.read() {
            Ok(st) => (st.data.clone(), st.blocks.clone()),
            Err(_) => continue,
        };
        for (&(r, c), e) in &data.overlay.cells {
            let at = CellRef { row: r, col: c };
            let range = match e.formula.then(|| calc.f.spill_range(sh.id, at)).flatten() {
                Some(sp) => sp,
                None => CellRange::new(at, at),
            };
            calc.f.mark_range_changed(sh.id, range);
            any = true;
        }
        for b in &blocks {
            calc.f.mark_range_changed(sh.id, b.range);
            any = true;
        }
    }
    any
}

/// The source formula at logical `key` shows again (an edit over it was undone, a block over
/// it removed): registers it with the engine, dirty (its inputs may have changed meanwhile).
pub fn restore(
    doc: &DocShared,
    calc: &mut Calc,
    sheet: SheetId,
    data: &LogicalTable,
    blocks: &[Block],
    key: (Row, Col),
) {
    if !calc.f.tracks_source() || data.edit(key.0, key.1).is_some() {
        return;
    }
    let at = CellRef {
        row: key.0,
        col: key.1,
    };
    if blocks.iter().any(|b| b.range.contains(at)) {
        return;
    }
    let Some((sr, sc)) = data.src_cell(key.0, key.1) else {
        return;
    };
    let Some(text) = data.src.formula(sr, sc) else {
        return;
    };
    let mode = mode_of(data.src.array_formula(sr, sc), at);
    let names = doc.names_provider();
    if calc
        .f
        .set_formula_stored(&names, sheet, at, &text, mode, None)
        .is_ok()
    {
        calc.any = true;
    }
}

/// Source formula cells (SOURCE coordinates) of `sh` once its formulas were scanned.
pub fn scanned(sh: &Sheet) -> Option<Arc<Vec<(Row, Col)>>> {
    let state = sh.src_formulas.lock().ok()?;
    match state.as_ref()? {
        crate::structure::FormulaScan::Done { cells, .. } => Some(cells.clone()),
        crate::structure::FormulaScan::TooLarge {
            registered: Some(cells),
            ..
        } => Some(cells.clone()),
        _ => None,
    }
}

/// [`restore`] for every source formula inside `range` (logical).
pub fn restore_range(
    doc: &DocShared,
    calc: &mut Calc,
    sh: &Sheet,
    data: &LogicalTable,
    blocks: &[Block],
    range: CellRange,
) {
    if !calc.f.tracks_source() {
        return;
    }
    let Some(cells) = scanned(sh) else { return };
    let inv = data.overlay.src_inverse();
    for &(sr, sc) in cells.iter() {
        if let Some(k) = data.overlay.logical_of(&inv, sr, sc) {
            if range.contains(CellRef { row: k.0, col: k.1 }) {
                restore(doc, calc, sh.id, data, blocks, k);
            }
        }
    }
}

/// A source formula before its sheet's engine state was rebuilt: its SOURCE cell, its
/// logical cell then (None: not addressable) and the engine's settled result there (None:
/// none, or not this formula's).
pub type Prior = ((Row, Col), Option<(Row, Col)>, Option<Value>);

/// Re-registers the source formulas of a sheet whose engine state was dropped and rebuilt
/// in new coordinates (`crate::undo::resync`): each keeps the result the engine had for it
/// before (`prior`, keyed by SOURCE cell), unless that is not final or the formula moved and
/// depends on its own position (ROW(), COLUMN(), CELL()); those are computed again.
pub fn reregister(
    calc: &mut Calc,
    p: &dyn vg_core::CellProvider,
    sheet: SheetId,
    data: &LogicalTable,
    blocks: &[Block],
    prior: &[Prior],
) {
    let inv = data.overlay.src_inverse();
    let edited: FxHashSet<(Row, Col)> = data.overlay.cells.keys().copied().collect();
    for ((sr, sc), old_key, value) in prior {
        let Some(key) = data.overlay.logical_of(&inv, *sr, *sc) else {
            continue;
        };
        let at = CellRef {
            row: key.0,
            col: key.1,
        };
        if edited.contains(&key) || blocks.iter().any(|b| b.range.contains(at)) {
            continue;
        }
        let Some(text) = data.src.formula(*sr, *sc) else {
            continue;
        };
        let mode = mode_of(data.src.array_formula(*sr, *sc), at);
        let moved = *old_key != Some(key);
        let cached = match value {
            Some(v) if !(moved && position_dependent(&text)) => Some(v.clone()),
            _ => None,
        };
        // Formulas the engine cannot calculate stay unregistered (cached values).
        if calc
            .f
            .set_formula_stored(p, sheet, at, &text, mode, cached)
            .is_ok()
        {
            calc.any = true;
        }
    }
}

/// Whether a formula's result can depend on the cell it is in (a cheap textual test).
fn position_dependent(text: &str) -> bool {
    let t = text.to_ascii_uppercase();
    ["ROW(", "COLUMN(", "CELL("].iter().any(|f| t.contains(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DocEvent, Document, JobResult, SaveFormat, SaveScope};
    use std::time::{Duration, Instant};
    use vg_core::{Cancel, NoopNotifier};

    const S0: SheetId = SheetId(0);

    /// A workbook whose A1:A3 hold `=B{n}*2` (saved with cached values), opened and loaded
    /// but never polled (so no registration has started).
    fn opened(dir: &std::path::Path) -> Document {
        let mut doc = Document::new_empty(Arc::new(NoopNotifier));
        for r in 0..3u64 {
            doc.set_cell(S0, r, 1, &(r + 1).to_string()).unwrap();
            doc.set_cell(S0, r, 0, &format!("=B{}*2", r + 1)).unwrap();
        }
        let path = dir.join("f.xlsx");
        let id = doc.save(&path, SaveFormat::Xlsx, SaveScope::WholeSheet);
        let start = Instant::now();
        'wait: loop {
            for e in doc.poll() {
                if let DocEvent::JobDone { id: i, result } = e {
                    assert!(i == id && matches!(result, JobResult::Saved(_)));
                    break 'wait;
                }
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(2));
        }
        let doc = Document::open(&path, Arc::new(NoopNotifier)).unwrap();
        let sh = doc.shared.sheet(S0).unwrap();
        let start = Instant::now();
        while !sh.data().src.info().done {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(2));
        }
        doc
    }

    fn formulas(src: &dyn TableSource) -> Vec<SrcFormula> {
        let mut out = Vec::new();
        src.for_each_formula(&Cancel::new(), &mut |row, col, text| {
            out.push(SrcFormula {
                row,
                col,
                text: text.into(),
            });
        })
        .unwrap()
        .unwrap();
        out
    }

    fn registered(doc: &Document) -> usize {
        let calc = doc.shared.calc.lock().unwrap();
        (0..3u64)
            .filter(|&row| calc.f.array_mode(S0, CellRef { row, col: 0 }).is_some())
            .count()
    }

    #[test]
    fn registration_for_a_replaced_engine_stops() {
        let dir = tempfile::tempdir().unwrap();
        let doc = opened(dir.path());
        let sh = doc.shared.sheet(S0).unwrap();
        let src = sh.data().src.clone();
        let list = formulas(&*src);
        assert_eq!(list.len(), 3);
        // The scan started for epoch 0; the engine was replaced since (save-as re-target),
        // while the sheet still shows the old source (the window before its data is swapped).
        let stale = doc.shared.calc_epoch.load(Ordering::Acquire);
        doc.shared.calc_epoch.fetch_add(1, Ordering::AcqRel);
        let (done, _) = register(&doc.shared, &sh, &src, &list, stale);
        assert!(!done);
        assert_eq!(
            registered(&doc),
            0,
            "nothing registered into the new engine"
        );
        // The current epoch registers them.
        let now = doc.shared.calc_epoch.load(Ordering::Acquire);
        let (done, skipped) = register(&doc.shared, &sh, &src, &list, now);
        assert!(done);
        assert_eq!(skipped.total(), 0);
        assert_eq!(registered(&doc), 3);
    }

    #[test]
    fn a_formula_typed_over_a_stored_one_is_never_published_as_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = opened(dir.path());
        let sh = doc.shared.sheet(S0).unwrap();
        let src = sh.data().src.clone();
        let list = formulas(&*src);
        let epoch = doc.shared.calc_epoch.load(Ordering::Acquire);
        assert!(register(&doc.shared, &sh, &src, &list, epoch).0);
        let a1 = CellRef { row: 0, col: 0 };
        let shown = |d: &Document| vg_core::GridModel::edit_text(&*d.grid(S0), 0, 0);
        let value = |d: &Document| d.shared.sheet(S0).unwrap().data().value(0, 0);
        assert_eq!(value(&doc), Value::Number(2.0));
        // `set_cell` registers the typed formula before its command stores the edit; a
        // recalculation and write-back in between must not publish its value as the stored
        // formula's.
        {
            let mut calc = doc.shared.calc.lock().unwrap();
            calc.f.set_formula(S0, a1, "B1*100").unwrap();
            let p = doc.shared.provider();
            while !calc.f.recalc(&p, Duration::from_secs(5), &Cancel::new()) {}
            doc.shared.write_back(&mut calc, false);
        }
        assert_eq!(
            value(&doc),
            Value::Number(2.0),
            "nothing published in the gap"
        );
        doc.set_cell(S0, 0, 0, "=B1*100").unwrap();
        assert_eq!(shown(&doc), "=B1*100");
        // Undone: the stored formula shows again with its value, never the typed one's.
        assert!(doc.undo());
        assert_eq!(shown(&doc), "=B1*2");
        assert_eq!(value(&doc), Value::Number(2.0));
    }

    #[test]
    fn skipped_counts_per_reason() {
        let mut s = Skipped::default();
        s.add(Unsupported::DefinedName);
        s.add(Unsupported::Function);
        s.add(Unsupported::DefinedName);
        assert_eq!(s.total(), 3);
        assert_eq!(
            s.counts(),
            &[(Unsupported::DefinedName, 2), (Unsupported::Function, 1)]
        );
    }
}
