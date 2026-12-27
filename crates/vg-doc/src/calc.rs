//! Formula plumbing: the lock-free `CellProvider` snapshot over every sheet's `LogicalTable`,
//! and the background recalculation worker (time-budgeted slices, epoch bumps, write-back of
//! computed values into the overlay so jobs and the save feed see them).
use crate::backend::Formulas;
use crate::overlay::{Key, LogicalTable, SpillCells};
use crate::shared::DocShared;
use crate::DocEvent;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, CoreError, DateSystem, Result, SheetId, Value,
};
use vg_formula::ArrayMode;

/// Recalculation slice length (keeps the engine lock short so the viewport stays responsive).
pub const SLICE: Duration = Duration::from_millis(8);

pub struct Calc {
    pub f: Box<dyn Formulas>,
    /// At least one formula was ever entered.
    pub any: bool,
    /// Ranges the engine reported changed (`Formulas::drain_changed`) that no write-back has
    /// published yet. Shared by every driver of the recalculation (worker, save, find), so
    /// whichever finishes it publishes the changes of the others' slices too.
    pub pending: Vec<(SheetId, CellRange)>,
}

impl Calc {
    /// A calculation state around `f` with no formula entered yet.
    pub fn new(f: Box<dyn Formulas>) -> Calc {
        Calc {
            f,
            any: false,
            pending: Vec::new(),
        }
    }

    /// Moves the engine's changed ranges into `pending`; returns the sheets they are on.
    pub fn drain(&mut self) -> Vec<SheetId> {
        let changed = self.f.drain_changed();
        let mut sheets: Vec<SheetId> = changed.iter().map(|c| c.0).collect();
        sheets.sort_unstable();
        sheets.dedup();
        self.pending.extend(changed);
        sheets
    }
}

/// Immutable view of all sheets for formula evaluation.
pub struct Provider {
    pub sheets: Vec<Arc<LogicalTable>>,
    pub names: Vec<String>,
    /// The sheets in tab order.
    pub order: Arc<Vec<SheetId>>,
    pub sys: DateSystem,
    /// Set when the sheets are a CSV's: its numbers are numbers to formulas (see `crate::numbers`), as
    /// they are once it is saved as XLSX.
    pub csv: Option<crate::numbers::CsvRule>,
}

impl Provider {
    /// The value formulas see for cell (`row`, `col`) of `t` holding `v`.
    fn typed(&self, t: &LogicalTable, row: u64, col: u32, v: Value) -> Value {
        match (&v, self.csv) {
            (Value::Text(s), Some(rule)) => {
                rule.cell(t, row, col, s).map_or(v, |n| Value::Number(n.0))
            }
            _ => v,
        }
    }
}

impl CellProvider for Provider {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.sheets.get(sheet.0 as usize).map_or(Value::Empty, |t| {
            self.typed(t, at.row, at.col, t.value(at.row, at.col))
        })
    }
    fn scan(
        &self,
        sheet: SheetId,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(CellRef, &Value) -> bool,
    ) -> Result<()> {
        let Some(t) = self.sheets.get(sheet.0 as usize) else {
            return Ok(());
        };
        let rows = t.rows();
        if rows == 0 || range.r0 >= rows {
            return Ok(());
        }
        let r1 = range.r1.min(rows - 1);
        let mut start = range.r0;
        let mut go = true;
        while go && start <= r1 {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let end = (start + 4096).min(r1 + 1);
            vg_core::TableSource::read(
                &**t,
                start..end,
                range.c0..range.c1 + 1,
                &mut |r, cells| {
                    if !go {
                        return;
                    }
                    for (i, c) in cells.iter().enumerate() {
                        if matches!(c, vg_core::Raw::Empty) {
                            continue;
                        }
                        let col = range.c0 + i as u32;
                        let number = match (c, self.csv) {
                            (vg_core::Raw::Text(s), Some(rule)) => rule.cell(t, r, col, s),
                            _ => None,
                        };
                        let v = number.map_or_else(|| c.to_value(), |n| Value::Number(n.0));
                        if !f(CellRef { row: r, col }, &v) {
                            go = false;
                            return;
                        }
                    }
                },
            )?;
            start = end;
        }
        Ok(())
    }
    fn used_range(&self, sheet: SheetId) -> CellRange {
        let (rows, cols) = self
            .sheets
            .get(sheet.0 as usize)
            .map_or((0, 0), |t| (t.rows(), t.cols()));
        CellRange {
            r0: 0,
            c0: 0,
            r1: rows.saturating_sub(1),
            c1: cols.saturating_sub(1),
        }
    }
    fn sheet_id(&self, name: &str) -> Option<SheetId> {
        self.names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(name))
            .map(|i| SheetId(i as u32))
    }
    fn sheets_between(&self, a: SheetId, b: SheetId) -> Vec<SheetId> {
        let at = |s: SheetId| self.order.iter().position(|x| *x == s);
        match (at(a), at(b)) {
            (Some(a), Some(b)) => self.order[a.min(b)..=a.max(b)].to_vec(),
            // Formulas of a deleted sheet, which nobody sees.
            _ => vec![a],
        }
    }
    fn date_system(&self) -> DateSystem {
        self.sys
    }
}

/// Background recalculation: woken after edits, runs slices until the engine reports done.
pub struct RecalcWorker {
    tx: mpsc::Sender<()>,
    progress: Arc<RecalcProgress>,
}

/// Request/completion counters shared with the worker thread.
#[derive(Default)]
struct RecalcProgress {
    /// Bumped by every `kick`.
    requested: AtomicU64,
    /// Value of `requested` covered by the last completed run.
    covered: AtomicU64,
    /// Completed runs that covered every request made before they started.
    generation: AtomicU64,
}

impl RecalcWorker {
    pub fn start(shared: Weak<DocShared>) -> RecalcWorker {
        let (tx, rx) = mpsc::channel::<()>();
        let progress = Arc::new(RecalcProgress::default());
        let p = progress.clone();
        let _ = std::thread::Builder::new()
            .name("vg-recalc".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    while rx.try_recv().is_ok() {}
                    let Some(doc) = shared.upgrade() else { return };
                    // Every request made up to here is covered by this run.
                    let upto = p.requested.load(Ordering::Acquire);
                    run_to_completion(&doc);
                    p.covered.store(upto, Ordering::Release);
                    if upto == p.requested.load(Ordering::Acquire) {
                        p.generation.fetch_add(1, Ordering::AcqRel);
                        // Lets the UI observe `is_recalculating() == false` promptly.
                        doc.notify.wake();
                    }
                }
            });
        RecalcWorker { tx, progress }
    }
    pub fn kick(&self) {
        self.progress.requested.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(()).is_err() {
            // No worker thread: nothing will ever run, so nothing is pending.
            let r = self.progress.requested.load(Ordering::Acquire);
            self.progress.covered.store(r, Ordering::Release);
        }
    }
    /// True while an edit's recalculation has not finished yet.
    pub fn busy(&self) -> bool {
        self.progress.covered.load(Ordering::Acquire)
            < self.progress.requested.load(Ordering::Acquire)
    }
    /// Number of completed recalculation runs that left nothing pending.
    pub fn generation(&self) -> u64 {
        self.progress.generation.load(Ordering::Acquire)
    }
}

/// Recalculates in slices; after every slice the changed sheets are invalidated.
pub fn run_to_completion(doc: &DocShared) {
    let cancel = Cancel::new();
    loop {
        let (done, changed) = {
            let Ok(mut calc) = doc.calc.lock() else {
                return;
            };
            if !calc.any {
                return;
            }
            let p = doc.provider();
            let done = calc.f.recalc(&p, SLICE, &cancel);
            // Every slice's changes stay pending: the write-back needs them all.
            let mut sheets = calc.drain();
            if done {
                sheets.extend(doc.write_back(&mut calc, false));
            }
            (done, sheets)
        };
        let mut sheets = changed;
        sheets.sort_unstable();
        sheets.dedup();
        for s in sheets {
            doc.invalidate(s);
        }
        if done {
            doc.push_event(None);
            return;
        }
        std::thread::yield_now();
    }
}

/// Ranges with at most this many cells are checked cell by cell against the recalculated
/// source values (larger ones walk the map).
const CELLWISE: u64 = 4096;

impl DocShared {
    /// Copies computed formula results into the overlays (new snapshots): the value of every
    /// overlay formula cell, the spill cells of every array formula (the overlay's derived
    /// `spill` map, so a spill that shrank or got blocked loses its cells) and the
    /// recalculated values of formulas stored in the source (`SpillCells::calc`).
    ///
    /// The changes the engine reported since the last write-back (`Calc::pending`, plus what
    /// the engine holds now) limit the source formulas looked at to those inside them and,
    /// unless `full` (save, find: every spill is rebuilt), the spill rebuild to the sheets and
    /// anchors they touch. Returns the sheets whose spill cells changed (to invalidate their
    /// views).
    ///
    /// While a sheet's source is still loading, spill cells past the loaded rows are not
    /// shown (they could hide data that has not arrived yet); `Document::poll` re-registers the
    /// formulas once the source is complete so blocking is checked against the full data.
    pub fn write_back(&self, calc: &mut Calc, full: bool) -> Vec<SheetId> {
        calc.drain();
        let mut all = std::mem::take(&mut calc.pending);
        all.sort_unstable_by_key(|(s, r)| (s.0, r.r0, r.c0, r.r1, r.c1));
        all.dedup();
        let f = &mut *calc.f;
        let mut spill_changed = Vec::new();
        let tracks = f.tracks_source();
        for sheet in self.sheet_list() {
            let data = sheet.data();
            let ov = &data.overlay;
            let mut updates = Vec::new();
            let old = &ov.spill;
            let ranges: Vec<CellRange> = all
                .iter()
                .filter(|x| x.0 == sheet.id)
                .map(|x| x.1)
                .collect();
            let rebuild = full || !ranges.is_empty() || old.stale;
            let loaded = data.src.info().done;
            let src_rows = data.src_rows();
            let mut spill: FxHashMap<(u64, u32), Value> = FxHashMap::default();
            let mut anchors: FxHashMap<(u64, u32), (u64, u32)> = FxHashMap::default();
            let mut fixed: FxHashSet<(u64, u32)> = FxHashSet::default();
            // Copies the spill of the anchor at `key` (range from the engine) into `spill`.
            let fill = |f: &dyn Formulas,
                        key: (u64, u32),
                        range: CellRange,
                        spill: &mut FxHashMap<(u64, u32), Value>,
                        anchors: &mut FxHashMap<(u64, u32), (u64, u32)>| {
                let (r, c) = key;
                let last = (range.r1, range.c1);
                // Single-cell legacy arrays keep their anchor too, so they save as arrays.
                let legacy = matches!(
                    f.array_mode(sheet.id, CellRef { row: r, col: c }),
                    Some(ArrayMode::Fixed(_))
                );
                if (range.r0, range.c0) != last || legacy {
                    anchors.insert((r, c), last);
                }
                // An anchor no change touched keeps its (already computed) cells.
                let untouched = !old.stale
                    && !full
                    && old.map.contains_key(&last)
                    && !ranges.iter().any(|x| {
                        x.r0 <= range.r1 && range.r0 <= x.r1 && x.c0 <= range.c1 && range.c0 <= x.c1
                    });
                for row in range.r0..=range.r1 {
                    if !loaded && row >= src_rows {
                        break;
                    }
                    for col in range.c0..=range.c1 {
                        if (row, col) == (r, c) {
                            continue;
                        }
                        let v = if untouched {
                            old.map.get(&(row, col)).cloned()
                        } else {
                            f.value(sheet.id, CellRef { row, col })
                        };
                        match v {
                            Some(Value::Empty) | None => {}
                            Some(v) => {
                                spill.insert((row, col), v);
                            }
                        }
                    }
                }
            };
            for (&(r, c), e) in &ov.cells {
                if !e.formula {
                    continue;
                }
                let at = CellRef { row: r, col: c };
                if let Some(v) = f.value(sheet.id, at) {
                    if v != e.value {
                        updates.push(((r, c), v));
                    }
                }
                if !rebuild {
                    continue;
                }
                if let Some(range) = f.spill_range(sheet.id, at) {
                    fill(&*f, (r, c), range, &mut spill, &mut anchors);
                    if matches!(f.array_mode(sheet.id, at), Some(ArrayMode::Fixed(_))) {
                        fixed.insert((r, c));
                    }
                } else if let Some(ArrayMode::Fixed(range)) = f.array_mode(sheet.id, at) {
                    // A legacy array without a computed spill (a single cell, or not
                    // calculated yet): it still saves as an array formula over its range.
                    anchors.insert((r, c), (range.r1.max(r), range.c1.max(c)));
                    fixed.insert((r, c));
                }
            }
            // Array formulas stored in the source (and not typed over).
            if tracks && rebuild && !ov.src_arrays.is_empty() {
                let inv = ov.src_inverse();
                for a in ov.src_arrays.iter() {
                    let Some(key) = ov.logical_of(&inv, a.anchor.0, a.anchor.1) else {
                        continue;
                    };
                    if ov.cells.contains_key(&key) {
                        continue;
                    }
                    let at = CellRef {
                        row: key.0,
                        col: key.1,
                    };
                    if let Some(range) = f.spill_range(sheet.id, at) {
                        fill(&*f, key, range, &mut spill, &mut anchors);
                        if matches!(f.array_mode(sheet.id, at), Some(ArrayMode::Fixed(_))) {
                            fixed.insert(key);
                        }
                    } else if let Some(mode @ (ArrayMode::Fixed(_) | ArrayMode::Dynamic)) =
                        f.array_mode(sheet.id, at)
                    {
                        // An array of the file without a computed spill (a single cell, or not
                        // calculated yet): still saved as an array over its range.
                        match mode {
                            ArrayMode::Fixed(range) => {
                                anchors.insert(key, (range.r1.max(key.0), range.c1.max(key.1)));
                                fixed.insert(key);
                            }
                            _ => {
                                anchors.insert(key, key);
                            }
                        }
                    } else if f.formula_text(sheet.id, at).is_none() && !old.stale {
                        // Not registered yet (registration runs in slices): keep the cached
                        // cells published with it.
                        if let Some(&last) = old.anchors.get(&key) {
                            anchors.insert(key, last);
                            if old.fixed.contains(&key) {
                                fixed.insert(key);
                            }
                            for row in key.0..=last.0 {
                                for col in key.1..=last.1 {
                                    if let Some(v) = old.map.get(&(row, col)) {
                                        spill.insert((row, col), v.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let calc_updates = if tracks {
                source_values(f, sheet.id, &data, &ranges)
            } else {
                Vec::new()
            };
            let calc_changed = calc_updates
                .iter()
                .any(|(k, v)| old.calc.get(k) != v.as_ref());
            let same_spill = !rebuild
                || (!old.stale && old.map == spill && old.anchors == anchors && old.fixed == fixed);
            if updates.is_empty() && same_spill && !calc_changed && !old.stale {
                continue;
            }
            let Ok(mut st) = sheet.state.write() else {
                continue;
            };
            if !same_spill || calc_changed || old.stale {
                spill_changed.push(sheet.id);
            }
            st.update_overlay(|o| {
                for (k, v) in updates {
                    if let Some(e) = o.cells.get_mut(&k) {
                        e.value = v;
                    }
                }
                if !same_spill || calc_changed || old.stale {
                    let cur = o.spill.clone();
                    let mut calc = cur.calc.clone();
                    if calc_changed {
                        let m = Arc::make_mut(&mut calc);
                        for (k, v) in calc_updates {
                            match v {
                                Some(v) => m.insert(k, v),
                                None => m.remove(&k),
                            };
                        }
                    }
                    let masked = if cur.stale {
                        Arc::new(o.masked_keys())
                    } else {
                        cur.masked.clone()
                    };
                    let (map, anchors, fixed) = if same_spill && !cur.stale {
                        (cur.map.clone(), cur.anchors.clone(), cur.fixed.clone())
                    } else {
                        (spill, anchors, fixed)
                    };
                    o.spill = Arc::new(
                        SpillCells::new(map)
                            .with_anchors(anchors)
                            .with_source(fixed, calc, masked),
                    );
                }
            });
        }
        spill_changed
    }

    pub fn push_event(&self, e: Option<DocEvent>) {
        if let Some(e) = e {
            if let Ok(mut q) = self.events.lock() {
                q.push(e);
            }
        }
        self.notify.wake();
    }
}

/// Recalculated values of the source formulas of `sheet` to store in `SpillCells::calc`:
/// `(key, Some(value))` where the engine's value differs from the file's cached value,
/// `(key, None)` where the entry must go (same value again, or no longer a source formula).
/// `ranges` (the engine's changes on `sheet`) limits the cells looked at.
fn source_values(
    f: &dyn Formulas,
    sheet: SheetId,
    data: &LogicalTable,
    ranges: &[CellRange],
) -> Vec<(Key, Option<Value>)> {
    let old = &data.overlay.spill.calc;
    let mut out = Vec::new();
    let mut seen: FxHashSet<Key> = FxHashSet::default();
    let mut check = |key: Key, out: &mut Vec<(Key, Option<Value>)>| {
        if !seen.insert(key) {
            return;
        }
        let at = CellRef {
            row: key.0,
            col: key.1,
        };
        // Only cells that still store a formula of the source (not typed over, not covered
        // by a formula block or someone's spill) and whose formula the engine holds. The
        // engine can hold a formula the overlay does not have yet (edits register theirs
        // before the command that stores them runs): only the source's own text counts.
        let stored = data
            .src_cell(key.0, key.1)
            .and_then(|(sr, sc)| data.src.formula(sr, sc))
            .is_some_and(|t| f.formula_text(sheet, at).as_deref() == Some(&*t));
        let v = if !stored || data.edit(key.0, key.1).is_some() || f.array_mode(sheet, at).is_none()
        {
            None
        } else {
            f.value(sheet, at)
                .filter(|v| *v != data.src_value(key.0, key.1))
        };
        if v.is_some() || old.contains_key(&key) {
            out.push((key, v));
        }
    };
    for r in ranges {
        for at in f.formulas_in(sheet, *r) {
            check((at.row, at.col), &mut out);
        }
        if old.is_empty() {
            continue;
        }
        // Entries of cells that are no longer formulas (cleared, typed over).
        let area = r.rows().saturating_mul(r.cols() as u64);
        if area <= CELLWISE {
            for row in r.r0..=r.r1 {
                for col in r.c0..=r.c1 {
                    if old.contains_key(&(row, col)) {
                        check((row, col), &mut out);
                    }
                }
            }
        } else {
            let keys: Vec<Key> = old
                .keys()
                .filter(|k| r.contains(CellRef { row: k.0, col: k.1 }))
                .copied()
                .collect();
            for k in keys {
                check(k, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::Document;
    use std::sync::Arc;
    use std::time::Duration;
    use vg_core::{Cancel, CellRef, NoopNotifier, SheetId};

    const S0: SheetId = SheetId(0);

    /// Recalculates and writes back the way the worker does, while the engine holds a
    /// formula at D2 that the overlay does not have yet: the window between an edit
    /// registering a formula (`Document::set_cell` checks it parses) and the command that
    /// stores it in the overlay.
    fn write_back_in_the_gap(doc: &Document) {
        let mut calc = doc.shared.calc.lock().unwrap();
        calc.f
            .set_formula(S0, CellRef { row: 1, col: 3 }, "C2*2")
            .unwrap();
        calc.any = true;
        let p = doc.shared.provider();
        while !calc.f.recalc(&p, Duration::from_secs(5), &Cancel::new()) {}
        doc.shared.write_back(&mut calc, false);
    }

    #[test]
    fn values_of_formulas_not_yet_in_the_overlay_are_never_published() {
        let mut doc = Document::new_empty(Arc::new(NoopNotifier));
        doc.set_cell(S0, 1, 2, "16").unwrap();
        write_back_in_the_gap(&doc);
        doc.set_cell(S0, 1, 3, "=C2*2").unwrap();
        assert_eq!(doc.grid(S0).edit_text(1, 3), "=C2*2");
        assert!(doc.undo());
        assert_eq!(doc.grid(S0).edit_text(1, 3), "");
        assert!(doc.redo());
        assert_eq!(doc.grid(S0).edit_text(1, 3), "=C2*2");
    }

    #[test]
    fn an_edit_and_its_undo_drop_the_cells_recalculated_source_value() {
        // A stale entry in the derived map (whatever put it there) never outlives a change
        // of the cell's content.
        let mut doc = Document::new_empty(Arc::new(NoopNotifier));
        let sh = doc.shared.sheet(S0).unwrap();
        {
            let _calc = doc.shared.calc.lock().unwrap();
            let mut st = sh.state.write().unwrap();
            st.update_overlay(|o| {
                let cur = o.spill.clone();
                let mut calc = (*cur.calc).clone();
                calc.insert((1, 3), vg_core::Value::Number(32.0));
                o.spill = Arc::new(
                    crate::overlay::SpillCells::new(cur.map.clone())
                        .with_anchors(cur.anchors.clone())
                        .with_source(cur.fixed.clone(), Arc::new(calc), cur.masked.clone()),
                );
            });
        }
        assert_eq!(doc.grid(S0).edit_text(1, 3), "32");
        doc.set_cell(S0, 1, 3, "5").unwrap();
        assert!(doc.undo());
        assert_eq!(doc.grid(S0).edit_text(1, 3), "");
    }
}
