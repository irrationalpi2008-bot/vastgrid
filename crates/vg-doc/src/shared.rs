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
use vg_core::{
    CellRange, CellXf, DateSystem, Notifier, Row, RowMap, SheetId, StyleId, StyleSheet, TableSource,
};

/// Rewrites the structured references of formula text for the table columns renamed or
/// deleted since the file was opened. Such an edit changes only the tables (renamed columns
/// keep their old names as aliases, deleted ones are remembered, see
/// `vg_core::ListColumn::aliases`): the formulas themselves keep their text, which the
/// engine resolves through the aliases, and are rewritten only when shown or saved. A formula
/// that cannot be parsed keeps its text.
#[derive(Default)]
pub struct TableText {
    edits: Vec<vg_formula::ColumnEdit>,
    /// Sheet, range and name of every table (for unqualified references).
    homes: Vec<(SheetId, CellRange, String)>,
}

impl TableText {
    pub fn new(tables: &[vg_core::ListObject]) -> TableText {
        let edits = vg_formula::column_edits(tables);
        if edits.is_empty() {
            return TableText::default();
        }
        TableText {
            edits,
            homes: tables
                .iter()
                .map(|t| (t.sheet, t.range, t.name.clone()))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// `text` as [`Self::rewrite`] gives it, or as it is.
    pub fn show<'t>(
        &self,
        text: &'t str,
        ctx: &vg_formula::ParseCtx,
        at: vg_core::CellRef,
    ) -> std::borrow::Cow<'t, str> {
        match self.rewrite(text, ctx, at) {
            Some(t) => std::borrow::Cow::Owned(t),
            None => std::borrow::Cow::Borrowed(text),
        }
    }

    /// `text` (formula without '=', of cell `at` of sheet `ctx.sheet`) with references to
    /// renamed columns by their current names and to deleted ones as `#REF!`; None when it
    /// stays as it is.
    pub fn rewrite(
        &self,
        text: &str,
        ctx: &vg_formula::ParseCtx,
        at: vg_core::CellRef,
    ) -> Option<String> {
        if self.edits.is_empty() || !text.contains('[') {
            return None;
        }
        let home = self
            .homes
            .iter()
            .find(|(s, r, _)| *s == ctx.sheet && r.contains(at))
            .map(|h| h.2.as_str());
        vg_formula::adjust_table_columns(text, ctx, home, &self.edits)
            .ok()
            .flatten()
    }
}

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
    /// The rows the view's filter left, in sheet order (`None`: it only sorts). Meaningful
    /// while there is a `view`.
    pub shown: Option<RowMap>,
    pub blocks: Vec<Block>,
    /// The sheet of the opened file this one was duplicated from: it has a copy of what the
    /// file has there besides cells (comments, rules, links; see `crate::keep_remap`).
    pub origin: Option<SheetId>,
}

impl SheetState {
    /// Applies `f` to a copy-on-write overlay and publishes a new snapshot.
    pub fn update_overlay(&mut self, f: impl FnOnce(&mut Overlay)) {
        // Nobody else holds the snapshot: edit it in place (a copy of an overlay of millions
        // of cells is what a bulk edit followed by another one would pay for otherwise).
        if let Some(t) = Arc::get_mut(&mut self.data) {
            if let Some(o) = Arc::get_mut(&mut t.overlay) {
                f(o);
                let base =
                    (o.appended > 0).then(|| t.append_base.unwrap_or_else(|| t.src.info().rows));
                *t = LogicalTable::new(t.src.clone(), t.overlay.clone(), base);
                return;
            }
        }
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

    /// The rows a filter leaves on screen.
    pub fn shown_rows(&self) -> vg_core::ShownRows {
        let shown = self.view.as_ref().and(self.shown.clone());
        vg_core::ShownRows::new(shown, self.data.rows())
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
                shown: None,
                blocks: Vec::new(),
                origin: None,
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
    /// Scans of the sources' array formulas made while the file's arrays are not published
    /// yet (see `arrays`); dropped once they are.
    pub array_scans: Mutex<crate::arrays::ScanCache>,
    pub sheets: RwLock<Vec<Arc<Sheet>>>,
    pub names: RwLock<Vec<String>>,
    /// The sheets in tab order. A sheet of `sheets` that is not in it was deleted (see
    /// `crate::sheets`).
    pub order: RwLock<Arc<Vec<SheetId>>>,
    /// Which workbook defined names stand for ranges (`@` in the formula bar).
    pub range_names: RwLock<Arc<crate::source::RangeNames>>,
    pub calc: Mutex<Calc>,
    pub backend: Arc<dyn Backend>,
    pub styles: RwLock<Arc<StyleSheet>>,
    pub sys: RwLock<DateSystem>,
    /// Which texts are numbers when the sheets are a CSV's (see [`crate::numbers`]).
    pub csv: RwLock<Option<crate::numbers::CsvRule>>,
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
    /// How formula text written before table columns were renamed or deleted reads now
    /// (shown in the formula bar and saved that way).
    pub table_text: RwLock<Arc<TableText>>,
    /// Index of `styles` by format, for [`DocShared::intern_xf`].
    pub xf_index: Mutex<XfIndex>,
    /// How many formats the opened file's style sheet had (more than one: the file has
    /// formatting).
    pub src_xfs: std::sync::atomic::AtomicUsize,
    /// The workbooks external references (`[1]Sheet1!A1`) point into: cached cells and the
    /// file names formulas show for `[n]`.
    pub externals: RwLock<Arc<Vec<vg_core::ExternalBook>>>,
    /// Per link: its target or cached cells changed since the file was read, so a save writes
    /// it again (the others are written back byte for byte).
    pub link_dirty: RwLock<Vec<bool>>,
}

/// Format -> style id of the shared style sheet, built incrementally (the first `indexed`
/// entries of the sheet are in `ids`).
#[derive(Default)]
pub struct XfIndex {
    indexed: usize,
    ids: rustc_hash::FxHashMap<CellXf, StyleId>,
}

impl DocShared {
    /// Updates [`Self::range_names`] to the defined names `names`.
    pub fn set_range_names(&self, names: &[vg_core::DefinedName]) {
        if let Ok(mut r) = self.range_names.write() {
            *r = Arc::new(crate::source::RangeNames::new(names));
        }
    }

    /// The current [`Self::range_names`].
    pub fn range_names(&self) -> Arc<crate::source::RangeNames> {
        self.range_names
            .read()
            .map(|r| r.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// The id of format `xf` in the shared style sheet, appending it when the sheet has no such
    /// entry yet. Entries are never removed (undo only changes which ids cells use), so ids
    /// stay valid for the life of the document.
    pub fn intern_xf(&self, xf: CellXf) -> StyleId {
        let Ok(mut idx) = self.xf_index.lock() else {
            return 0;
        };
        let Ok(mut guard) = self.styles.write() else {
            return 0;
        };
        let sheet = Arc::make_mut(&mut *guard);
        if sheet.xfs.is_empty() {
            sheet.xfs.push(CellXf::default());
        }
        if idx.indexed > sheet.xfs.len() {
            idx.indexed = 0;
            idx.ids.clear();
        }
        let from = idx.indexed;
        for (i, xf) in sheet.xfs.iter().enumerate().skip(from) {
            idx.ids.entry(xf.clone()).or_insert(i as StyleId);
        }
        idx.indexed = sheet.xfs.len();
        if let Some(&id) = idx.ids.get(&xf) {
            return id;
        }
        sheet.xfs.push(xf.clone());
        let id = (sheet.xfs.len() - 1) as StyleId;
        idx.ids.insert(xf, id);
        idx.indexed = sheet.xfs.len();
        id
    }

    /// The format of style `id`.
    pub fn xf(&self, id: StyleId) -> CellXf {
        self.style_sheet().xf(id)
    }

    /// How formula text of `sheet` reads now (see [`TableText`]), with the context to parse
    /// it; None when it reads as written.
    pub fn table_text_of(&self, sheet: SheetId) -> Option<(Arc<TableText>, vg_formula::ParseCtx)> {
        let tt = self.table_text.read().ok()?.clone();
        if tt.is_empty() {
            return None;
        }
        let ctx = vg_formula::ParseCtx {
            sheet,
            sheet_names: self.names.read().map(|n| n.clone()).unwrap_or_default(),
        };
        Some((tt, ctx))
    }

    /// The linked workbooks (empty for a file without external links).
    pub fn externals(&self) -> Arc<Vec<vg_core::ExternalBook>> {
        self.externals.read().map(|e| e.clone()).unwrap_or_default()
    }

    /// Formula text (without '=') as the user reads it: `[1]Sheet1!A1` shows the linked file's
    /// name, `[Book2.xlsx]Sheet1!A1`.
    pub fn show_externals(&self, formula: &str) -> String {
        if !formula.contains('[') {
            return formula.to_string();
        }
        let books = self.externals();
        if books.is_empty() {
            return formula.to_string();
        }
        vg_formula::display_external(formula, &books)
    }

    pub fn sheet_list(&self) -> Vec<Arc<Sheet>> {
        self.sheets.read().map(|s| s.clone()).unwrap_or_default()
    }
    /// The sheets in tab order (see [`Self::order`]).
    pub fn order(&self) -> Arc<Vec<SheetId>> {
        self.order
            .read()
            .map(|o| o.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
    /// The sheets the workbook has, in tab order: without the deleted ones
    /// [`Self::sheet_list`], which is indexed by `SheetId`, still holds.
    pub fn live_sheets(&self) -> Vec<Arc<Sheet>> {
        let all = self.sheet_list();
        self.order()
            .iter()
            .filter_map(|s| all.get(s.0 as usize).cloned())
            .collect()
    }
    pub fn sheet(&self, id: SheetId) -> Option<Arc<Sheet>> {
        self.sheets
            .read()
            .ok()
            .and_then(|s| s.get(id.0 as usize).cloned())
    }
    pub fn csv_rule(&self) -> Option<crate::numbers::CsvRule> {
        self.csv.read().map(|r| *r).unwrap_or_default()
    }
    pub fn is_csv(&self) -> bool {
        self.csv_rule().is_some()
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
            order: self.order(),
            sys: self.date_system(),
            csv: self.csv_rule(),
        }
    }
    /// A provider that only resolves sheet names (no cell data): enough to check and to
    /// register a formula dirty, and safe to build while a sheet's state is locked.
    pub fn names_provider(&self) -> Provider {
        Provider {
            sheets: Vec::new(),
            names: self.names.read().map(|n| n.clone()).unwrap_or_default(),
            order: self.order(),
            sys: self.date_system(),
            csv: self.csv_rule(),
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

/// The document's style sheet as a [`vg_core::StyleLookup`] (see `StyleSheet::live`).
pub struct LiveStyles(pub Arc<DocShared>);

impl std::fmt::Debug for LiveStyles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveStyles")
    }
}

impl vg_core::StyleLookup for LiveStyles {
    fn xf(&self, id: StyleId) -> Option<CellXf> {
        self.0.style_sheet().xfs.get(id as usize).cloned()
    }
}
