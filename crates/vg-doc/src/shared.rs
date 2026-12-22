//! State shared between the `Document` (UI thread), the grid models (viewport thread), the
//! recalculation worker and background jobs.
//!
//! Lock order (blocking acquisitions): `DocShared::calc` before any `Sheet::state`. Code that
//! holds a sheet lock only ever `try_lock`s the calc mutex.
use crate::backend::Backend;
use crate::calc::{Calc, Provider};
use crate::overlay::{LogicalTable, Overlay};
use crate::DocEvent;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use vg_core::{CellRange, DateSystem, Notifier, Row, RowMap, SheetId, StyleSheet, TableSource};

/// A virtual calculated column created by `fill_down` (LOGICAL coordinates).
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub range: CellRange,
    /// Formula text (without '=') as written in the block's first cell.
    pub anchor: String,
}

pub struct SheetState {
    pub data: Arc<LogicalTable>,
    /// None = identity over the live row count.
    pub view: Option<RowMap>,
    pub blocks: Vec<Block>,
}

impl SheetState {
    /// Applies `f` to a copy-on-write overlay and publishes a new snapshot.
    pub fn update_overlay(&mut self, f: impl FnOnce(&mut Overlay)) {
        let mut o: Overlay = (*self.data.overlay).clone();
        f(&mut o);
        let base = if o.appended > 0 {
            Some(
                self.data
                    .append_base
                    .unwrap_or_else(|| self.data.src.info().rows),
            )
        } else {
            None
        };
        self.data = Arc::new(LogicalTable::new(self.data.src.clone(), Arc::new(o), base));
    }

    pub fn view_len(&self) -> u64 {
        match &self.view {
            None => self.data.rows(),
            Some(m) => m.len(),
        }
    }

    /// View row -> logical row. Rows past the view continue after the last logical row.
    pub fn logical_row(&self, view_row: u64) -> Row {
        match &self.view {
            None => view_row,
            Some(m) if view_row < m.len() => m.get(view_row),
            Some(m) => self.data.rows() + (view_row - m.len()),
        }
    }

    pub fn block_at(&self, r: Row, c: u32) -> Option<&Block> {
        self.blocks
            .iter()
            .rev()
            .find(|b| b.range.contains(vg_core::CellRef { row: r, col: c }))
    }
}

pub struct Sheet {
    pub id: SheetId,
    pub state: RwLock<SheetState>,
    pub epoch: AtomicU64,
    pub doc: Weak<DocShared>,
    /// Minimum (rows, cols) reported by `shape` (a new empty workbook shows a blank grid).
    pub pad: (u64, vg_core::Col),
    /// Background scan of the formulas stored in the source (`crate::structure`).
    pub src_formulas: Mutex<Option<crate::structure::FormulaScan>>,
}

impl Sheet {
    pub fn new(
        id: SheetId,
        src: Arc<dyn TableSource>,
        doc: Weak<DocShared>,
        pad: (u64, vg_core::Col),
    ) -> Sheet {
        Sheet {
            id,
            state: RwLock::new(SheetState {
                data: Arc::new(LogicalTable::new(src, Arc::new(Overlay::default()), None)),
                view: None,
                blocks: Vec::new(),
            }),
            epoch: AtomicU64::new(1),
            doc,
            pad,
            src_formulas: Mutex::new(None),
        }
    }
    pub fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }
    pub fn data(&self) -> Arc<LogicalTable> {
        self.state
            .read()
            .map(|s| s.data.clone())
            .unwrap_or_else(|e| e.into_inner().data.clone())
    }
}

pub struct DocShared {
    pub sheets: RwLock<Vec<Arc<Sheet>>>,
    pub names: RwLock<Vec<String>>,
    pub calc: Mutex<Calc>,
    pub backend: Arc<dyn Backend>,
    pub styles: RwLock<Arc<StyleSheet>>,
    pub sys: RwLock<DateSystem>,
    pub events: Mutex<Vec<DocEvent>>,
    pub notify: Arc<dyn Notifier>,
    /// Set by background work (source formula registration) that needs a recalculation;
    /// `Document::poll` starts it.
    pub recalc_wanted: std::sync::atomic::AtomicBool,
    /// Bumped (under the `calc` lock) whenever the engine is replaced (the document is
    /// re-targeted at another file): background registration started for the previous
    /// engine checks it under the lock and stops, so it never feeds the new engine formulas
    /// of the old file.
    pub calc_epoch: std::sync::atomic::AtomicU64,
}

impl DocShared {
    pub fn sheet_list(&self) -> Vec<Arc<Sheet>> {
        self.sheets.read().map(|s| s.clone()).unwrap_or_default()
    }
    pub fn sheet(&self, id: SheetId) -> Option<Arc<Sheet>> {
        self.sheets
            .read()
            .ok()
            .and_then(|s| s.get(id.0 as usize).cloned())
    }
    pub fn date_system(&self) -> DateSystem {
        self.sys.read().map(|s| *s).unwrap_or_default()
    }
    pub fn style_sheet(&self) -> Arc<StyleSheet> {
        self.styles.read().map(|s| s.clone()).unwrap_or_default()
    }
    pub fn provider(&self) -> Provider {
        Provider {
            sheets: self
                .sheet_list()
                .iter()
                .map(|s| s.data().hiding_spill())
                .collect(),
            names: self.names.read().map(|n| n.clone()).unwrap_or_default(),
            sys: self.date_system(),
        }
    }
    /// A provider that only resolves sheet names (no cell data): enough to check and to
    /// register a formula dirty, and safe to build while a sheet's state is locked.
    pub fn names_provider(&self) -> Provider {
        Provider {
            sheets: Vec::new(),
            names: self.names.read().map(|n| n.clone()).unwrap_or_default(),
            sys: self.date_system(),
        }
    }
    /// Bumps the sheet's epoch and queues an `Invalidated` event.
    pub fn invalidate(&self, s: SheetId) {
        if let Some(sh) = self.sheet(s) {
            sh.bump();
        }
        self.push_event(Some(DocEvent::Invalidated(s)));
    }
}
