//! Formula plumbing: the lock-free `CellProvider` snapshot over every sheet's `LogicalTable`,
//! and the background recalculation worker (time-budgeted slices, epoch bumps, write-back of
//! computed values into the overlay so jobs and the save feed see them).
use crate::backend::Formulas;
use crate::overlay::LogicalTable;
use crate::shared::DocShared;
use crate::DocEvent;
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, CoreError, DateSystem, Result, SheetId, Value,
};

/// Recalculation slice length (keeps the engine lock short so the viewport stays responsive).
pub const SLICE: Duration = Duration::from_millis(8);

pub struct Calc {
    pub f: Box<dyn Formulas>,
    /// At least one formula was ever entered.
    pub any: bool,
}

/// Immutable view of all sheets for formula evaluation.
pub struct Provider {
    pub sheets: Vec<Arc<LogicalTable>>,
    pub names: Vec<String>,
    pub sys: DateSystem,
}

impl CellProvider for Provider {
    fn value(&self, sheet: SheetId, at: CellRef) -> Value {
        self.sheets
            .get(sheet.0 as usize)
            .map_or(Value::Empty, |t| t.value(at.row, at.col))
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
                        let v = c.to_value();
                        if !f(
                            CellRef {
                                row: r,
                                col: range.c0 + i as u32,
                            },
                            &v,
                        ) {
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
            let changed = calc.f.drain_changed();
            let mut sheets: Vec<SheetId> = changed.iter().map(|c| c.0).collect();
            if done {
                sheets.extend(doc.write_back(&mut *calc.f, Some(&changed)));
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

impl DocShared {
    /// Copies computed formula results into the overlays (new snapshots): the value of every
    /// formula cell, and the spill cells of every dynamic-array formula (the overlay's derived
    /// `spill` map, so a spill that shrank or got blocked loses its cells).
    ///
    /// `changed` (the engine's `drain_changed` result) limits the spill rebuild to the sheets
    /// and anchors it touches; `None` rebuilds everything (save, find). Returns the sheets whose
    /// spill cells changed (to invalidate their views).
    ///
    /// While a sheet's source is still loading, spill cells past the loaded rows are not
    /// shown (they could hide data that has not arrived yet); `Document::poll` re-registers the
    /// formulas once the source is complete so blocking is checked against the full data.
    pub fn write_back(
        &self,
        f: &mut dyn Formulas,
        changed: Option<&[(SheetId, CellRange)]>,
    ) -> Vec<SheetId> {
        let mut spill_changed = Vec::new();
        for sheet in self.sheet_list() {
            let data = sheet.data();
            let mut updates = Vec::new();
            let old = &data.overlay.spill;
            let ranges: Vec<CellRange> = changed
                .map(|c| c.iter().filter(|x| x.0 == sheet.id).map(|x| x.1).collect())
                .unwrap_or_default();
            let rebuild = changed.is_none() || !ranges.is_empty() || old.stale;
            let loaded = data.src.info().done;
            let src_rows = data.src_rows();
            let mut spill: FxHashMap<(u64, u32), Value> = FxHashMap::default();
            let mut anchors: FxHashMap<(u64, u32), (u64, u32)> = FxHashMap::default();
            for (&(r, c), e) in &data.overlay.cells {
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
                let Some(range) = f.spill_range(sheet.id, at) else {
                    continue;
                };
                let last = (range.r1, range.c1);
                if (range.r0, range.c0) != last {
                    anchors.insert((r, c), last);
                }
                // An anchor no change touched keeps its (already computed) cells.
                let untouched = !old.stale
                    && changed.is_some()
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
            }
            let same_spill = !rebuild || (!old.stale && old.map == spill && old.anchors == anchors);
            if updates.is_empty() && same_spill {
                continue;
            }
            let Ok(mut st) = sheet.state.write() else {
                continue;
            };
            if !same_spill {
                spill_changed.push(sheet.id);
            }
            st.update_overlay(|o| {
                for (k, v) in updates {
                    if let Some(e) = o.cells.get_mut(&k) {
                        e.value = v;
                    }
                }
                if !same_spill {
                    o.set_spill_anchored(spill, anchors);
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
