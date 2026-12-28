//! Adding, duplicating, renaming, moving, hiding and deleting sheets.
//!
//! # Model
//!
//! A [`SheetId`] is a slot that a sheet keeps while the document is open: the overlays, the
//! formula engine, charts, tables and the undo log all use it. The tab order is a list of its
//! own ([`Document::tab_order`]), so moving a sheet moves no data and re-registers no formula
//! (what covers a span of sheets asks for the sheets between two others, see
//! `vg_core::CellProvider::sheets_between`).
//!
//! A deleted sheet leaves the tab order and gets a name no sheet can have (so nothing finds it),
//! but its slot stays as it is: source, edits, formulas. Undoing the deletion costs nothing and
//! needs no copy however big the sheet is. Until the document is saved (or the undo step is
//! gone with it) its formulas are kept up to date like any other's, so it comes back right.
//! Its charts, pivots, tables and the defined names of its own are taken off the document's
//! lists and are held by the undo step.
//!
//! A save writes the sheets in tab order and leaves the deleted ones out. The document then
//! re-opens on the saved file with new ids, which are the tab positions
//! ([`Document::take_sheet_map`] says which sheet became which).
//!
//! A duplicate is a slot of its own that shares the source and the edits of the sheet it was made
//! from until either is edited, so it costs no memory for the cells however big the sheet is
//! ([`Document::duplicate_sheet`]).
//!
//! # References
//!
//! Formulas (typed, filled, stored in the file), defined names, the formulas of tables, charts
//! and pivot sources are rewritten like for a row or column edit ([`crate::structure`]), with
//! Excel's rules (`vg_formula::RefEdit`): a renamed sheet is followed, references to a deleted
//! one become `#REF!`, 3D references shrink to the sheets left. Conditional formats,
//! validations and hyperlinks of the opened file are rewritten when it is saved
//! ([`crate::keep_remap`]). A pivot whose source sheet was deleted stays with the values it has,
//! as in Excel, and cannot be refreshed. Text that only looks like a reference
//! (`INDIRECT("Sheet1!A1")`) stays, as in Excel.
use crate::charts::ChartSet;
use crate::pivots::PivotSet;
use crate::refs::RefEdit;
use crate::shared::{DocShared, Sheet};
use crate::structure::StructureChange;
use crate::undo::Command;
use crate::{poisoned, DocError, Document, JobResult, Kind, Work};
use std::sync::Arc;
use vg_core::{CellRef, DefinedName, RowMap, SheetId, SheetMeta};

/// The most characters (UTF-16 code units) a sheet name has.
pub const MAX_SHEET_NAME: usize = 31;

/// The most characters the name of an Excel table has.
const MAX_TABLE_NAME: usize = 255;

/// A sheet added, renamed, moved, hidden, shown or deleted: the state of its slot before and
/// after. What refers to the sheet is a [`Command::Structure`] next to it in the undo step.
#[derive(Clone)]
pub struct SheetsChange {
    pub(crate) id: SheetId,
    /// The slot itself is new (undoing takes it away again).
    pub(crate) added: Option<Arc<Sheet>>,
    pub(crate) meta: (SheetMeta, SheetMeta),
    /// The active sheet before a sheet was added.
    pub(crate) from: SheetId,
    /// The tab order.
    pub(crate) order: (Vec<SheetId>, Vec<SheetId>),
    /// The new slot is a copy of a sheet.
    pub(crate) copy: Option<CopiedSheet>,
}

/// What a duplicate starts with besides its cells.
#[derive(Clone)]
pub(crate) struct CopiedSheet {
    of: SheetId,
    /// The sort and filter, and the rows they show.
    spec: crate::ViewSpec,
    view: Option<RowMap>,
    shown: Option<RowMap>,
    /// They were still being computed.
    unfinished: bool,
}

impl std::fmt::Debug for SheetsChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SheetsChange({:?} {:?})", self.id, self.meta)
    }
}

impl PartialEq for SheetsChange {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
            && self.added.is_some() == o.added.is_some()
            && self.meta == o.meta
            && self.order == o.order
    }
}

/// The name of the slot of a deleted sheet: `*` is not allowed in a sheet name, so no sheet and
/// no formula a user writes has it.
fn deleted_meta(id: SheetId) -> SheetMeta {
    SheetMeta {
        name: format!("*deleted {}*", id.0),
        hidden: true,
        very_hidden: true,
    }
}

/// What is wrong with `name` as a sheet name, whatever the other sheets are called (Excel's
/// rules).
fn name_problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("A sheet name cannot be blank.");
    }
    if name.chars().map(char::len_utf16).sum::<usize>() > MAX_SHEET_NAME {
        return Some("A sheet name can have at most 31 characters.");
    }
    if name.contains(['[', ']', ':', '*', '?', '/', '\\']) || name.chars().any(char::is_control) {
        return Some("A sheet name cannot contain any of these characters: : \\ / ? * [ ]");
    }
    if name.starts_with('\'') || name.ends_with('\'') {
        return Some("A sheet name cannot begin or end with an apostrophe.");
    }
    if name.eq_ignore_ascii_case("history") {
        return Some("\"History\" is a name Excel reserves; choose another one.");
    }
    None
}

/// The shared part of `ch` (the document's own is [`Document::after_sheets`]).
pub(crate) fn apply(doc: &DocShared, ch: &SheetsChange, forward: bool) {
    let (meta, order) = if forward {
        (&ch.meta.1, &ch.order.1)
    } else {
        (&ch.meta.0, &ch.order.0)
    };
    let at = ch.id.0 as usize;
    if let (Ok(mut sheets), Ok(mut names)) = (doc.sheets.write(), doc.names.write()) {
        match &ch.added {
            Some(s) if forward => {
                sheets.push(s.clone());
                names.push(meta.name.clone());
            }
            // Later steps are undone first: the slot is the last one.
            Some(_) => {
                sheets.truncate(at);
                names.truncate(at);
            }
            None => {
                if let Some(n) = names.get_mut(at) {
                    *n = meta.name.clone();
                }
            }
        }
    }
    if let Ok(mut o) = doc.order.write() {
        *o = Arc::new(order.clone());
    }
    if ch.added.is_some() && !forward {
        // Not above: the engine's lock comes before those of the sheets.
        if let Ok(mut calc) = doc.calc.lock() {
            calc.f.clear(ch.id, crate::undo::WHOLE_SHEET);
        }
    }
    if ch.order.0 != ch.order.1 || ch.meta.0.name != ch.meta.1.name {
        if let Ok(mut calc) = doc.calc.lock() {
            calc.f
                .sheets_changed(&[ch.meta.0.name.clone(), ch.meta.1.name.clone()]);
        }
    }
}

/// Registers the formulas of the duplicate `ch.id` with the engine; those of the file keep the
/// results they have on the sheet it was made from.
fn register_copy(doc: &DocShared, ch: &SheetsChange, of: SheetId) {
    let (Some(from), Some(to)) = (doc.sheet(of), doc.sheet(ch.id)) else {
        return;
    };
    let Ok(mut calc) = doc.calc.lock() else {
        return;
    };
    // Results of formulas of the file are shown from the overlay: the copy starts with those the
    // engine has now, as it does not publish what stays the same.
    let changed = doc.write_back(&mut calc, false);
    let (data, blocks) = {
        let spill = from.data().overlay.spill.clone();
        let Ok(mut st) = to.state.write() else { return };
        if !Arc::ptr_eq(&st.data.overlay.spill, &spill) {
            st.update_overlay(|o| o.spill = spill);
        }
        (st.data.clone(), st.blocks.clone())
    };
    let cells = crate::source::scanned(&to);
    let mut prior = crate::undo::source_results(
        &calc,
        of,
        Some(&from.data()),
        cells.as_deref().map(Vec::as_slice),
    );
    // What says which sheet it is on is not the same there.
    let mut own: Vec<CellRef> = Vec::new();
    for (at, key, value) in prior.iter_mut().filter(|p| p.2.is_some()) {
        let text = data.src.formula(at.0, at.1).unwrap_or_default();
        let text = text.to_ascii_uppercase();
        if ["SHEET(", "CELL("].iter().any(|f| text.contains(f)) {
            *value = None;
            own.extend(key.map(|(row, col)| CellRef { row, col }));
        }
    }
    crate::undo::register_all(&mut calc, doc, ch.id, &data, &blocks, &prior);
    // Nor is what reads it.
    for at in own {
        calc.f.mark_changed(ch.id, at);
    }
    drop(calc);
    for s in changed {
        doc.invalidate(s);
    }
}

/// The first of `base 2`, `base 3`, ... (joined by `join`) that is `free`, with `base` cut so that
/// it has at most `max` UTF-16 code units. `free` must hold for some of them: there is no other
/// end to the search.
fn numbered(
    base: &str,
    max: usize,
    join: impl Fn(&str, u32) -> String,
    free: impl Fn(&str) -> bool,
) -> String {
    (2..)
        .map(|n| {
            let mut base = base.to_string();
            while !base.is_empty() && join(&base, n).encode_utf16().count() > max {
                base.pop();
            }
            join(&base, n)
        })
        .find(|n| free(n))
        .unwrap_or_default()
}

impl Document {
    /// The sheets of the workbook in tab order, hidden ones included. ([`Self::sheets`] is
    /// indexed by [`SheetId`] and still has an entry, hidden, for a deleted sheet.)
    pub fn tab_order(&self) -> Vec<SheetId> {
        self.shared.order().to_vec()
    }

    /// Whether `sheet` is a sheet of the workbook (one that was deleted is not).
    pub fn has_sheet(&self, sheet: SheetId) -> bool {
        self.shared.order().contains(&sheet)
    }

    /// The sheet a CSV save writes and an XLSX opens on; see [`Self::set_active_sheet`].
    pub fn active_sheet(&self) -> SheetId {
        self.active
    }

    /// After a save re-opened the document with other sheet ids: the earlier id of every sheet
    /// (indexed by its id now). `None` when the ids are the same; asked once.
    pub fn take_sheet_map(&mut self) -> Option<Vec<SheetId>> {
        self.sheet_map.take()
    }

    /// Whether `name` can be the name of `sheet` (`None`: of a new sheet): Excel's rules, and no
    /// other sheet has it (case ignored). The error is a message for the user.
    pub fn check_sheet_name(&self, sheet: Option<SheetId>, name: &str) -> Result<(), String> {
        if let Some(why) = name_problem(name) {
            return Err(why.into());
        }
        let lower = name.to_lowercase();
        let taken = self
            .shared
            .order()
            .iter()
            .filter(|s| Some(**s) != sheet)
            .any(|s| self.sheet_name(*s).to_lowercase() == lower);
        if taken {
            return Err(format!("There is already a sheet called \"{name}\"."));
        }
        Ok(())
    }

    pub(crate) fn sheet_name(&self, s: SheetId) -> &str {
        self.meta.get(s.0 as usize).map_or("", |m| m.name.as_str())
    }

    /// What an XLSX save calls every sheet, by id; `None` for a deleted one.
    pub(crate) fn written_names(&self) -> Vec<Option<String>> {
        let order = self.shared.order();
        let names: Vec<String> = order
            .iter()
            .map(|s| self.sheet_name(*s).to_string())
            .collect();
        let mut out = vec![None; self.meta.len()];
        for (s, w) in order.iter().zip(vg_xlsx::written_sheet_names(&names)) {
            if let Some(o) = out.get_mut(s.0 as usize) {
                *o = Some(w);
            }
        }
        out
    }

    /// Whether deleting `sheet` loses anything: cells with content, a chart, a pivot, a table
    /// or a comment. (Excel asks before deleting such a sheet.)
    pub fn sheet_has_data(&self, sheet: SheetId) -> bool {
        let Some(sh) = self.shared.sheet(sheet) else {
            return false;
        };
        let filled = sh.state.read().map_or(true, |st| {
            st.data.src.info().rows > 0
                || !st.blocks.is_empty()
                || st
                    .data
                    .overlay
                    .cells
                    .values()
                    .any(|e| e.formula || e.value != vg_core::Value::Empty)
        });
        filled
            || self.charts.list.iter().any(|c| c.sheet == sheet)
            || self.pivots.list.iter().any(|p| p.sheet == sheet)
            || self.tables.iter().any(|t| t.sheet == sheet)
            || self.xlsx.as_ref().is_some_and(|b| {
                let origin = sh.state.read().ok().and_then(|st| st.origin);
                let (kept, i) = (b.kept_parts(), origin.unwrap_or(sheet).0 as usize);
                kept.has_comments(i) || kept.object_count(i) > 0
            })
    }

    /// The sheets a CSV save leaves out (a CSV file holds one sheet, here
    /// `sheet`), for a warning. `None` when it leaves out none.
    pub fn dropped_on_csv_save(&self, sheet: SheetId) -> Option<String> {
        let names: Vec<String> = self
            .shared
            .order()
            .iter()
            .filter(|s| **s != sheet)
            .map(|s| format!("\"{}\"", self.sheet_name(*s)))
            .collect();
        let shown = names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let more = match names.len() {
            0 => return None,
            n if n > 5 => format!(" and {} more", n - 5),
            _ => String::new(),
        };
        Some(format!(
            "a CSV file holds one sheet: only \"{}\" is saved, not {shown}{more}",
            self.sheet_name(sheet)
        ))
    }

    /// Adds an empty sheet named `SheetN` after sheet `after` in the tab order (`None`: last)
    /// and makes it the active one. One undo step; returns its id.
    pub fn add_sheet(&mut self, after: Option<SheetId>) -> Result<SheetId, DocError> {
        self.not_saving()?;
        let cmd = self.new_sheet_command(after);
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        self.record(cmd);
        Ok(self.active)
    }

    /// The command adding an empty sheet after `after` (`None`: the last one).
    pub(crate) fn new_sheet_command(&self, after: Option<SheetId>) -> Command {
        let order = self.shared.order();
        let name = (order.len() + 1..)
            .map(|i| format!("Sheet{i}"))
            .find(|n| self.check_sheet_name(None, n).is_ok())
            .unwrap_or_default();
        let id = SheetId(self.meta.len() as u32);
        let mut new = order.to_vec();
        let at = after
            .and_then(|a| order.iter().position(|s| *s == a))
            .map_or(order.len(), |i| i + 1);
        new.insert(at, id);
        let meta = SheetMeta::visible(name);
        Command::Sheets(Arc::new(SheetsChange {
            id,
            added: Some(Arc::new(Sheet::new(
                id,
                crate::empty_source(),
                Arc::downgrade(&self.shared),
                (100, 26),
            ))),
            meta: (meta.clone(), meta),
            from: self.active,
            order: (order.to_vec(), new),
            copy: None,
        }))
    }

    /// Adds a copy of `sheet` after it in the tab order, named `Name (2)` as in Excel, and makes
    /// it the active one. One undo step; returns its id.
    ///
    /// The copy has the cells, formats, formulas, sort and filter, charts, pivots, tables and, in
    /// an XLSX, the comments, conditional formats, validations and hyperlinks. References on it to
    /// the sheet itself mean the copy; those to other sheets, and to spans of sheets, stay. Its
    /// tables get names of their own, which its formulas follow. Defined names of the sheet are
    /// copied, and so are, as names of the copy, those of the workbook that refer to the sheet
    /// (as Excel does). Pivots keep reading what they read.
    pub fn duplicate_sheet(&mut self, sheet: SheetId) -> Result<SheetId, DocError> {
        let meta = self.live_meta(sheet)?;
        self.not_saving()?;
        let sh = self
            .shared
            .sheet(sheet)
            .ok_or_else(|| DocError::Unsupported("that sheet does not exist".into()))?;
        if !sh.data().src.info().done {
            return Err(DocError::Unsupported(
                "a sheet can be duplicated once the file has finished loading".into(),
            ));
        }
        let id = SheetId(self.meta.len() as u32);
        // A copy of `Name (2)` is `Name (3)`.
        let base = meta
            .name
            .strip_suffix(')')
            .and_then(|s| s.rsplit_once(" ("))
            .filter(|(b, n)| {
                !b.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
            })
            .map_or(meta.name.as_str(), |(b, _)| b);
        // The name of a CSV sheet is that of its file, which need not be valid (`data[1]`): the
        // copy starts from the name an XLSX save would give it.
        let valid = name_problem(base)
            .and_then(|_| vg_xlsx::written_sheet_names(&[base.to_string()]).pop());
        let name = numbered(
            valid.as_deref().unwrap_or(base),
            MAX_SHEET_NAME,
            |b, n| format!("{b} ({n})"),
            |n| self.check_sheet_name(None, n).is_ok(),
        );

        let mut renamed: Vec<(String, String)> = Vec::new();
        for t in self.tables.iter().filter(|t| t.sheet == sheet) {
            // A copy of the copy `Sales_2` is `Sales_3`. (Not `Sales2`: `T` would become a cell.)
            let base = t
                .name
                .rsplit_once('_')
                .filter(|(b, n)| {
                    n.parse::<u32>().is_ok()
                        && self.tables.iter().any(|t| t.name.eq_ignore_ascii_case(b))
                })
                .map_or(t.name.as_str(), |(b, _)| b);
            let to = numbered(
                base,
                MAX_TABLE_NAME,
                |b, n| format!("{b}_{n}"),
                |n| {
                    let is = |o: &str| o.eq_ignore_ascii_case(n);
                    !self.tables.iter().any(|t| is(&t.name))
                        && !self.names.iter().any(|d| is(&d.name))
                        && !renamed.iter().any(|r| is(&r.1))
                },
            );
            renamed.push((t.name.clone(), to));
        }
        let edit = RefEdit::CopySheet {
            to: name.clone(),
            tables: renamed,
        };
        let refs = self.copied_refs(sheet, id, &edit)?;
        let sheet_names: Vec<String> = self.shared.names.read().map_err(|_| poisoned())?.clone();
        let (data, blocks) = self.copied_cells(&sh, &sheet_names, &edit)?;

        let new = Sheet::new(id, data.src.clone(), Arc::downgrade(&self.shared), sh.pad);
        // An undone duplicate had the same id: what is cached of its cells is not this one's.
        new.epoch.store(
            (self.sheets_gen + 1) << 32,
            std::sync::atomic::Ordering::Relaxed,
        );
        let copy = {
            let from = sh.state.read().map_err(|_| poisoned())?;
            let mut st = new.state.write().map_err(|_| poisoned())?;
            st.data = data;
            st.blocks = blocks;
            st.origin = from
                .origin
                .or_else(|| ((sheet.0 as usize) < self.file_names.len()).then_some(sheet));
            CopiedSheet {
                of: sheet,
                spec: self
                    .views
                    .get(sheet.0 as usize)
                    .cloned()
                    .unwrap_or_default(),
                view: from.view.clone(),
                shown: from.shown.clone(),
                unfinished: self
                    .jobs
                    .iter()
                    .any(|j| j.kind == Kind::View(sheet) && !matches!(j.work, Work::Ready(_))),
            }
        };
        // The same formulas in the same source: no need to look for them again.
        if let (Ok(from), Ok(mut to)) = (sh.src_formulas.lock(), new.src_formulas.lock()) {
            *to = from.clone();
        }

        let before = self.tab_order();
        let mut after = before.clone();
        let at = before.iter().position(|s| *s == sheet);
        after.insert(at.map_or(before.len(), |i| i + 1), id);
        let meta = SheetMeta::visible(name);
        let sheets = Command::Sheets(Arc::new(SheetsChange {
            id,
            added: Some(Arc::new(new)),
            meta: (meta.clone(), meta),
            from: self.active,
            order: (before, after),
            copy: Some(copy),
        }));
        // Names and tables first: the formulas of the copy use them.
        let cmd = match refs {
            Some(r) => Command::Group(vec![Command::Structure(Arc::new(r)), sheets]),
            None => sheets,
        };
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        self.record(cmd);
        Ok(id)
    }

    /// The defined names, tables, charts and pivots of sheet `from` with copies of them for the
    /// sheet `id`; `None` when it has none.
    fn copied_refs(
        &mut self,
        from: SheetId,
        id: SheetId,
        edit: &RefEdit,
    ) -> Result<Option<StructureChange>, DocError> {
        let RefEdit::CopySheet {
            tables: renamed, ..
        } = edit
        else {
            return Ok(None);
        };
        let sheet_names: Vec<String> = self.shared.names.read().map_err(|_| poisoned())?.clone();

        let own: Vec<_> = self
            .names
            .iter()
            .filter(|d| d.scope == Some(from))
            .cloned()
            .collect();
        let mut names = self.names.clone();
        for d in &self.names {
            let new =
                crate::structure::rewrite_names(std::slice::from_ref(d), &sheet_names, from, edit)
                    .and_then(|mut v| v.pop());
            let hidden_by_own = || own.iter().any(|o| o.name.eq_ignore_ascii_case(&d.name));
            let copied = match d.scope {
                Some(s) if s == from => Some(new.unwrap_or_else(|| d.clone())),
                None if !hidden_by_own() => new,
                _ => None,
            };
            names.extend(copied.map(|d| DefinedName {
                scope: Some(id),
                ..d
            }));
        }

        let mut copies: Vec<_> = self
            .tables
            .iter()
            .filter(|t| t.sheet == from)
            .cloned()
            .collect();
        crate::structure::adjust_table_refs(&mut copies, &[], &sheet_names, from, edit);
        for (t, (_, name)) in copies.iter_mut().zip(renamed) {
            t.sheet = id;
            t.name = name.clone();
        }
        let mut tables = self.tables.clone();
        tables.extend(copies);

        let own_name = self.sheet_name(from).to_string();
        let mut charts = self.charts_after(from, &own_name, &sheet_names, edit);
        charts.list.retain(|c| c.sheet == from);
        for c in &mut charts.list {
            c.sheet = id;
            c.id = self.next_chart_id;
            self.next_chart_id += 1;
        }
        let mut all_charts = self.charts.clone();
        all_charts.list.extend(charts.list);

        let mut pivots = self.pivots.clone();
        let mut copied: Vec<_> = pivots
            .list
            .iter()
            .filter(|p| p.sheet == from)
            .cloned()
            .collect();
        for p in &mut copied {
            p.sheet = id;
        }
        pivots.list.extend(copied);

        let ch = StructureChange {
            sheets: Vec::new(),
            names: (names != self.names).then(|| (self.names.clone(), names)),
            tables: (tables != self.tables).then(|| (self.tables.clone(), tables)),
            charts: (all_charts != self.charts).then(|| (self.charts.clone(), all_charts)),
            pivots: (pivots != self.pivots).then(|| (self.pivots.clone(), pivots)),
        };
        let any =
            ch.names.is_some() || ch.tables.is_some() || ch.charts.is_some() || ch.pivots.is_some();
        Ok(any.then_some(ch))
    }

    /// Renames `sheet`; everything that refers to it follows. One undo step (none when it
    /// already has that name).
    pub fn rename_sheet(&mut self, sheet: SheetId, name: &str) -> Result<(), DocError> {
        let meta = self.live_meta(sheet)?;
        if meta.name == name {
            return Ok(());
        }
        self.check_sheet_name(Some(sheet), name)
            .map_err(DocError::Unsupported)?;
        let refs = self.follow_sheet(
            sheet,
            &RefEdit::RenameSheet {
                to: name.to_string(),
            },
        )?;
        let after = SheetMeta {
            name: name.to_string(),
            ..meta
        };
        self.change_sheet(sheet, after, None, refs);
        Ok(())
    }

    /// Moves `sheet` to position `to` of the tab order (hidden sheets count). One undo step.
    pub fn move_sheet(&mut self, sheet: SheetId, to: usize) -> Result<(), DocError> {
        let meta = self.live_meta(sheet)?;
        let before = self.tab_order();
        let mut after = before.clone();
        after.retain(|s| *s != sheet);
        after.insert(to.min(after.len()), sheet);
        if after == before {
            return Ok(());
        }
        let refs = self.follow_sheet(
            sheet,
            &RefEdit::MoveSheet {
                before,
                after: after.clone(),
            },
        )?;
        self.change_sheet(sheet, meta, Some(after), refs);
        Ok(())
    }

    /// Hides `sheet`, or shows a hidden one. The last visible sheet cannot be hidden. One undo
    /// step.
    pub fn set_sheet_hidden(&mut self, sheet: SheetId, hidden: bool) -> Result<(), DocError> {
        let meta = self.live_meta(sheet)?;
        if meta.hidden == hidden {
            return Ok(());
        }
        if hidden {
            self.not_last_visible(sheet, "hidden")?;
        }
        self.not_saving()?;
        let after = SheetMeta {
            hidden,
            very_hidden: false,
            ..meta
        };
        self.change_sheet(sheet, after, None, None);
        Ok(())
    }

    /// Deletes `sheet` with everything on it; references to it become `#REF!`. The last visible
    /// sheet cannot be deleted. One undo step, which brings all of it back.
    pub fn delete_sheet(&mut self, sheet: SheetId) -> Result<(), DocError> {
        self.live_meta(sheet)?;
        self.not_last_visible(sheet, "deleted")?;
        let order = self.tab_order();
        let after = order.iter().copied().filter(|s| *s != sheet).collect();
        let tables = self
            .tables
            .iter()
            .filter(|t| t.sheet == sheet)
            .map(|t| t.name.clone())
            .collect();
        let refs = self.follow_sheet(sheet, &RefEdit::DeleteSheet { order, tables })?;
        // Searches and the like may still deliver results on it.
        self.cancel_coord_jobs();
        self.change_sheet(sheet, deleted_meta(sheet), Some(after), refs);
        Ok(())
    }

    fn live_meta(&self, sheet: SheetId) -> Result<SheetMeta, DocError> {
        self.meta
            .get(sheet.0 as usize)
            .filter(|_| self.has_sheet(sheet))
            .cloned()
            .ok_or_else(|| DocError::Unsupported("that sheet does not exist".into()))
    }

    fn not_last_visible(&self, sheet: SheetId, what: &str) -> Result<(), DocError> {
        let other = self
            .shared
            .order()
            .iter()
            .any(|s| *s != sheet && self.meta.get(s.0 as usize).is_some_and(|m| !m.hidden));
        if other {
            return Ok(());
        }
        Err(DocError::Unsupported(format!(
            "a workbook needs at least one visible sheet, so this one cannot be {what}"
        )))
    }

    fn not_saving(&self) -> Result<(), DocError> {
        let saving = self
            .jobs
            .iter()
            .any(|j| j.kind == Kind::Save && !matches!(j.work, Work::Ready(_)));
        if saving {
            return Err(DocError::Unsupported(
                "sheets cannot be changed while the file is being saved".into(),
            ));
        }
        Ok(())
    }

    fn cancel_coord_jobs(&mut self) {
        for k in crate::structure::COORD_JOBS {
            self.supersede(k);
        }
        for j in &mut self.jobs {
            if crate::structure::COORD_JOBS.contains(&j.kind) {
                j.work = Work::Ready(JobResult::Cancelled);
            }
        }
    }

    /// Applies and records one undo step: `refs`, then the sheet's new name and state (and the
    /// tab order `order`).
    fn change_sheet(
        &mut self,
        id: SheetId,
        meta: SheetMeta,
        order: Option<Vec<SheetId>>,
        refs: Option<StructureChange>,
    ) {
        let before = self.tab_order();
        let was = self.meta.get(id.0 as usize).cloned();
        let sheets = Command::Sheets(Arc::new(SheetsChange {
            id,
            added: None,
            meta: (was.unwrap_or_else(|| meta.clone()), meta),
            from: self.active,
            order: (before.clone(), order.unwrap_or(before)),
            copy: None,
        }));
        let cmd = match refs {
            Some(r) => Command::Group(vec![Command::Structure(Arc::new(r)), sheets]),
            None => sheets,
        };
        self.apply(&cmd, true);
        self.after_apply(&cmd, true);
        self.record(cmd);
    }

    /// What refers to `target` rewritten for `edit` (rename, move or delete); `None` when
    /// nothing does.
    fn follow_sheet(
        &self,
        target: SheetId,
        edit: &RefEdit,
    ) -> Result<Option<StructureChange>, DocError> {
        self.not_saving()?;
        let deleted = matches!(edit, RefEdit::DeleteSheet { .. });
        let names: Vec<String> = self.shared.names.read().map_err(|_| poisoned())?.clone();
        // The formulas of a deleted sheet that name the sheet itself get the name its slot has.
        let own_edit = RefEdit::RenameSheet {
            to: deleted_meta(target).name,
        };
        let deltas = self.sheet_op_deltas(target, &names, |s| {
            if deleted && s == target {
                &own_edit
            } else {
                edit
            }
        })?;

        let kept_names: Vec<_> = self
            .names
            .iter()
            .filter(|d| !(deleted && d.scope == Some(target)))
            .cloned()
            .collect();
        let new_names = crate::structure::rewrite_names(&kept_names, &names, target, edit)
            .unwrap_or(kept_names);

        let mut tables = self.tables.clone();
        tables.retain(|t| !(deleted && t.sheet == target));
        crate::structure::adjust_table_refs(&mut tables, &self.tables, &names, target, edit);

        let own = names.get(target.0 as usize).cloned().unwrap_or_default();
        let charts = self.charts_after(target, &own, &names, edit);
        let pivots = self.pivots_after(target, &own, edit);
        let ch = StructureChange {
            sheets: deltas,
            names: (new_names != self.names).then(|| (self.names.clone(), new_names)),
            tables: (tables != self.tables).then(|| (self.tables.clone(), tables)),
            charts: (charts != self.charts).then(|| (self.charts.clone(), charts)),
            pivots: (pivots != self.pivots).then(|| (self.pivots.clone(), pivots)),
        };
        let any = !ch.sheets.is_empty()
            || ch.names.is_some()
            || ch.tables.is_some()
            || ch.charts.is_some()
            || ch.pivots.is_some();
        Ok(any.then_some(ch))
    }

    fn charts_after(
        &self,
        target: SheetId,
        own: &str,
        names: &[String],
        edit: &RefEdit,
    ) -> ChartSet {
        let mut set = self.charts.clone();
        let deleted = matches!(edit, RefEdit::DeleteSheet { .. });
        if deleted {
            set.list.retain(|c| c.sheet != target);
            set.lost.retain(|l| l.0 != target);
        }
        for c in &mut set.list {
            let ctx = crate::refs::RefCtx {
                formula_sheet: c.sheet,
                target_sheet: target,
                sheet_names: names,
            };
            for s in c.chart.sources_mut() {
                match (&mut s.range, edit) {
                    (Some(r), RefEdit::RenameSheet { to } | RefEdit::CopySheet { to, .. })
                        if r.is_on(own) =>
                    {
                        r.sheet = to.clone();
                        s.formula = Some(r.to_formula());
                    }
                    // It shows the values it last had, as in Excel.
                    (Some(r), RefEdit::DeleteSheet { .. }) if r.is_on(own) => {
                        s.range = None;
                        s.formula = Some("#REF!".into());
                    }
                    (Some(_), _) => {}
                    (None, _) => {
                        if let Some(f) = &s.formula {
                            if let Ok(Some(t)) = crate::refs::adjust_formula(f, &ctx, edit) {
                                s.formula = Some(t);
                            }
                        }
                    }
                }
            }
        }
        set
    }

    fn pivots_after(&self, target: SheetId, own: &str, edit: &RefEdit) -> PivotSet {
        let mut set = self.pivots.clone();
        match edit {
            RefEdit::RenameSheet { to } => {
                for p in &mut set.list {
                    p.pivot.rename_sheet(own, to);
                }
            }
            RefEdit::DeleteSheet { .. } => {
                set.list.retain(|p| p.sheet != target);
                set.lost.retain(|l| l.0 != target);
            }
            _ => {}
        }
        set
    }

    /// The document's own part of applying `ch` (do, undo or redo): the sheet's entry, and the
    /// active sheet, which is always a visible one.
    pub(crate) fn after_sheets(&mut self, ch: &SheetsChange, forward: bool) {
        let at = ch.id.0 as usize;
        let (from, to) = if forward {
            (&ch.meta.0, &ch.meta.1)
        } else {
            (&ch.meta.1, &ch.meta.0)
        };
        let gone = ch.added.is_some() && !forward;
        if gone {
            self.meta.truncate(at);
            self.views.truncate(at);
            self.seen_rows.truncate(at);
            // The next sheet added has the same id: nothing found out about this one is for it.
            // (A replace may be about any sheet.)
            self.supersede(Kind::View(ch.id));
            self.supersede(Kind::Replace);
            if self.active == ch.id && self.meta.get(ch.from.0 as usize).is_some_and(|m| !m.hidden)
            {
                self.active = ch.from;
            }
        } else if ch.added.is_some() {
            self.meta.push(to.clone());
            self.views.push(Default::default());
            self.seen_rows.push((u64::MAX, false, -1.0));
            self.active = ch.id;
            if let Some(c) = &ch.copy {
                self.start_copy(ch, c);
            }
        } else if let Some(m) = self.meta.get_mut(at) {
            *m = to.clone();
            // Brought back, or shown: Excel goes there.
            if from.hidden && !to.hidden {
                self.active = ch.id;
            }
        }
        if (gone || to.hidden) && self.active == ch.id {
            // The next tab, else the one before.
            let order = if forward { &ch.order.0 } else { &ch.order.1 };
            let i = order.iter().position(|s| *s == ch.id).unwrap_or(0);
            let shown = |s: &&SheetId| self.meta.get(s.0 as usize).is_some_and(|m| !m.hidden);
            let (left, right) = order.split_at(i);
            if let Some(s) = right
                .iter()
                .find(shown)
                .or_else(|| left.iter().rev().find(shown))
            {
                self.active = *s;
            }
        }
        self.sheets_gen += 1;
    }

    /// Puts the duplicate `ch.id`, just added, in step with the engine and with the sort and
    /// filter of the sheet it was made from.
    fn start_copy(&mut self, ch: &SheetsChange, c: &CopiedSheet) {
        register_copy(&self.shared, ch, c.of);
        if let Some(v) = self.views.get_mut(ch.id.0 as usize) {
            *v = c.spec.clone();
        }
        if let Some(mut st) = ch.added.as_ref().and_then(|s| s.state.write().ok()) {
            st.view = c.view.clone();
            st.shown = c.shown.clone();
        }
        if c.unfinished {
            self.relaunch_view(ch.id);
        }
        self.shared.invalidate(ch.id);
        self.recalc.kick();
    }

    /// Changes whenever a sheet is added, renamed, moved, hidden, shown, deleted or brought
    /// back, also by undo and redo.
    pub fn sheets_generation(&self) -> u64 {
        self.sheets_gen
    }
}
