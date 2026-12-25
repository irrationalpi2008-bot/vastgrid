//! Pivot tables of the document: those of the opened XLSX and those inserted since.
//!
//! A pivot's output is ordinary cells of its sheet: inserting or refreshing one writes its
//! computed cells (`vg_query::compute_pivot`) as one undo step together with the pivot list
//! ([`Command::Pivots`]), and a pivot inserted on a new sheet adds that sheet in the same step
//! ([`Command::AddSheet`]). The value cells get the number formats of their value fields.
//! The aggregation runs on a background thread over a snapshot of the
//! sheets ([`Document::start_pivot`]), so a multi-gigabyte source never blocks the window; the
//! caller hands the finished [`PivotOutput`] to [`Document::insert_pivot`] or
//! [`Document::update_pivot`].
//!
//! Row and column edits move pivots with their cells and their range sources with their rows
//! (`crate::structure`, through [`PivotSet::after_edit`]); a pivot an edit cuts through, or
//! whose source heading or columns change, is removed and, when it came from the opened file,
//! listed by `Document::dropped_on_save` with the reason. Saving as XLSX hands the list to the
//! writer (`vg_xlsx::SheetPivot`): file pivots keep their parts, new ones are generated.
//!
//! Source coordinates: on a sheet whose source has a header row of its own (a CSV opened with
//! headers), a pivot source counts that header as row 0 and the sheet's rows from 1, the way
//! the sheet is saved as XLSX; everywhere else they are the sheet's coordinates.
use crate::charts::{ChartReader, EditSpans};
use crate::shared::Sheet;
use crate::structure::AxisEdit;
use crate::undo::Command;
use crate::{DocError, Document};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::sync::Arc;
use vg_core::{
    next_pivot_name, Cancel, CellRange, CellRef, ChartRef, Col, CoreError, DateSystem, HAlign,
    JobHandle, Pivot, PivotForm, PivotLayout, PivotLoss, PivotMove, PivotOutput, PivotRows,
    PivotSource, PivotSpec, Raw, SheetId, SheetMeta, TableSource, Value,
};

/// One pivot table of the document.
#[derive(Clone, Debug)]
pub struct DocPivot {
    pub sheet: SheetId,
    /// Where it is now, what it reads and how (document coordinates for its cells).
    pub pivot: Pivot,
    /// The pivot's parts in the opened file, carried over on save.
    pub(crate) file: Option<Arc<vg_xlsx::FilePivot>>,
    /// The layout of the cells last written, for a pivot inserted or refreshed here.
    pub(crate) layout: Option<Arc<PivotLayout>>,
    /// The pivot of the file that this one replaced when it was changed or refreshed, and what
    /// it keeps of its definition.
    pub(crate) replaced: Option<(Arc<vg_xlsx::FilePivot>, Arc<vg_xlsx::PivotCarry>)>,
}

impl DocPivot {
    /// Whether it came from the opened file and has not been refreshed since.
    pub fn from_file(&self) -> bool {
        self.file.is_some()
    }

    /// Whether it can be refreshed (its layout is understood).
    pub fn refreshable(&self) -> bool {
        self.pivot.spec.is_some()
    }
}

impl PartialEq for DocPivot {
    fn eq(&self, o: &Self) -> bool {
        self.sheet == o.sheet
            && self.pivot == o.pivot
            && match (&self.file, &o.file) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
            && self.layout == o.layout
    }
}

/// The document's pivots, and the pivots of the opened file that edits removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PivotSet {
    pub list: Vec<DocPivot>,
    /// File pivots removed by row or column edits: (sheet, name, why).
    pub lost: Vec<(SheetId, String, PivotLoss)>,
}

/// Where a new pivot goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotTarget {
    /// A new sheet added after the last one (the table starts at A3, its filters above).
    NewSheet,
    /// The top-left cell of the pivot (its filters included) on an existing sheet.
    Cell(SheetId, CellRef),
}

/// A sheet added by an undo step: the sheet and its name.
pub struct AddedSheet {
    pub(crate) sheet: Arc<Sheet>,
    pub(crate) meta: SheetMeta,
}

impl std::fmt::Debug for AddedSheet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AddedSheet({})", self.meta.name)
    }
}

impl PartialEq for AddedSheet {
    fn eq(&self, o: &Self) -> bool {
        Arc::ptr_eq(&self.sheet, &o.sheet) && self.meta.name == o.meta.name
    }
}

/// Rows of a sheet edit that move a source given with the sheet's header counted as row 0.
fn source_edit(ax: AxisEdit, head: u64) -> AxisEdit {
    if ax.rows {
        AxisEdit {
            at: ax.at + head,
            ..ax
        }
    } else {
        ax
    }
}

impl PivotSet {
    /// The pivots of the opened workbook.
    pub fn of_book(book: Option<&vg_xlsx::XlsxBook>, sheets: usize) -> PivotSet {
        let mut list = Vec::new();
        if let Some(b) = book {
            for i in 0..sheets {
                for p in b.sheet_pivots(i) {
                    list.push(DocPivot {
                        sheet: SheetId(i as u32),
                        pivot: p.model,
                        file: p.file,
                        layout: None,
                        replaced: None,
                    });
                }
            }
        }
        PivotSet {
            list,
            lost: Vec::new(),
        }
    }

    /// The set after `ax` on sheet `sheet` (named `name`, `head` header rows of its own before
    /// its first row: see the module notes); `None` when no pivot changed.
    pub fn after_edit(
        &self,
        sheet: SheetId,
        name: &str,
        ax: AxisEdit,
        head: u64,
    ) -> Option<PivotSet> {
        let mut out = self.clone();
        out.list.clear();
        let mut changed = false;
        for p in &self.list {
            let home = p.sheet == sheet;
            // The cells and the source may count rows differently: move them separately.
            let at_home = if home {
                p.pivot.moved(true, "\u{0}", &EditSpans(ax))
            } else {
                PivotMove::Same
            };
            let mut q = match at_home {
                PivotMove::Same => p.pivot.clone(),
                PivotMove::Moved(m) => *m,
                PivotMove::Gone(why) => {
                    changed = true;
                    if p.file.is_some() {
                        out.lost.push((p.sheet, p.pivot.name.clone(), why));
                    }
                    continue;
                }
            };
            match q.moved(false, name, &EditSpans(source_edit(ax, head))) {
                PivotMove::Same => {}
                PivotMove::Moved(m) => q = *m,
                PivotMove::Gone(why) => {
                    changed = true;
                    if p.file.is_some() {
                        out.lost.push((p.sheet, p.pivot.name.clone(), why));
                    }
                    continue;
                }
            }
            if q != p.pivot {
                changed = true;
            }
            out.list.push(DocPivot {
                pivot: q,
                ..p.clone()
            });
        }
        changed.then_some(out)
    }

    /// What the writer gets for sheet `i`.
    pub fn sheet_pivots(&self, i: usize) -> Vec<vg_xlsx::SheetPivot> {
        self.list
            .iter()
            .filter(|p| p.sheet.0 as usize == i)
            .map(|p| vg_xlsx::SheetPivot {
                model: p.pivot.clone(),
                file: p.file.clone(),
                layout: p.layout.clone(),
                carry: p.replaced.as_ref().map(|r| r.1.clone()),
            })
            .collect()
    }
}

/// Rows a range reads at most in one call into a sheet.
const CHUNK: u64 = 65_536;

impl PivotRows for ChartReader {
    fn read_rows(
        &self,
        sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> vg_core::Result<()> {
        let Some((id, (_, data, blocks))) = self.sheet(sheet) else {
            return Err(CoreError::Unsupported(format!("no sheet named '{sheet}'")));
        };
        let head = u64::from(data.src.info().has_header);
        let rows = blocks
            .iter()
            .map(|b| b.range.r1 + 1)
            .fold(data.rows(), u64::max)
            + head;
        let cols = range.c0..range.c1 + 1;
        let mut start = range.r0;
        if head == 1 && start == 0 {
            let names: Vec<Raw<'_>> = cols
                .clone()
                .map(|c| Raw::Text(Cow::Owned(data.src.header(c).into_owned())))
                .collect();
            f(0, &names);
            start = 1;
        }
        let last = range.r1.min(rows.saturating_sub(1));
        let coerce = self.coerce_text;
        while start <= last {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let end = (start + CHUNK - 1).min(last);
            data.read(
                start - head..end - head + 1,
                cols.clone(),
                &mut |row, cells| {
                    if blocks.is_empty() && !coerce {
                        f(row + head, cells);
                        return;
                    }
                    let mut v: Vec<Raw<'_>> = Vec::with_capacity(cells.len());
                    for (k, raw) in cells.iter().enumerate() {
                        let col = range.c0 + k as Col;
                        let at = CellRef { row, col };
                        let edited = data.edit(row, col).is_some();
                        let cell = if !edited && blocks.iter().any(|b| b.range.contains(at)) {
                            owned_raw(&Raw::from(&self.calculated(id, at)))
                        } else {
                            match raw {
                                // A CSV's numbers are text in the file (Excel's import reads them).
                                Raw::Text(t) if coerce && !edited => {
                                    match crate::numbers::number(t) {
                                        Some((x, _)) => Raw::Number(x),
                                        None => raw.clone(),
                                    }
                                }
                                r => r.clone(),
                            }
                        };
                        v.push(cell);
                    }
                    f(row + head, &v);
                },
            )?;
            start = end + 1;
        }
        Ok(())
    }
}

/// What the aggregation reads: the sheets' rows, and how their dates are written.
struct PivotReader {
    rows: ChartReader,
    date: DateSystem,
}

impl PivotRows for PivotReader {
    fn read_rows(
        &self,
        sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> vg_core::Result<()> {
        self.rows.read_rows(sheet, range, cancel, f)
    }

    fn date_system(&self) -> DateSystem {
        self.date
    }

    fn text_date(&self, text: &str) -> Option<f64> {
        // A CSV's dates are text in the file, like its numbers.
        self.rows
            .coerce_text
            .then(|| vg_numfmt::parse_date_text(text, self.date))
            .flatten()
    }
}

/// A cell that does not borrow from its source.
fn owned_raw(r: &Raw<'_>) -> Raw<'static> {
    match r {
        Raw::Empty => Raw::Empty,
        Raw::Text(t) => Raw::Text(Cow::Owned(t.to_string())),
        Raw::Number(x) => Raw::Number(*x),
        Raw::Bool(b) => Raw::Bool(*b),
        Raw::Error(e) => Raw::Error(*e),
    }
}

/// Whether a field appears on more than one of the rows, columns and filters.
fn axis_clash(spec: &PivotSpec) -> bool {
    let mut seen: Vec<u32> = Vec::new();
    for f in spec.axis_fields() {
        if seen.contains(&f) {
            return true;
        }
        seen.push(f);
    }
    false
}

/// What a pivot written over an older one has to know to take back the formats of that one.
#[derive(Default)]
struct OldFormats {
    /// Number formats its value fields gave their cells.
    codes: Vec<String>,
    /// Its labels were indented (compact form).
    indented: bool,
}

impl OldFormats {
    fn of(spec: Option<&PivotSpec>) -> OldFormats {
        spec.map_or_else(OldFormats::default, |s| OldFormats {
            codes: s
                .values
                .iter()
                .filter_map(|v| v.format().map(String::from))
                .collect(),
            indented: s.form == PivotForm::Compact,
        })
    }
}

impl Document {
    /// The document's pivots, per sheet in file order then insertion order.
    pub fn pivots(&self) -> &[DocPivot] {
        &self.pivots.list
    }

    /// Changes whenever the pivot list changes.
    pub fn pivots_generation(&self) -> u64 {
        self.pivots_gen
    }

    /// The pivot whose cells (filters included) hold `at` on `sheet`.
    pub fn pivot_at(&self, sheet: SheetId, at: CellRef) -> Option<usize> {
        self.pivots.list.iter().position(|p| {
            p.sheet == sheet
                && p.pivot.overlaps(&CellRange {
                    r0: at.row,
                    c0: at.col,
                    r1: at.row,
                    c1: at.col,
                })
        })
    }

    /// Header rows a sheet's source has of its own (0 or 1; see the module notes).
    pub(crate) fn header_rows_of_sheet(&self, sheet: SheetId) -> u64 {
        self.header_rows_of(sheet)
    }

    fn header_rows_of(&self, sheet: SheetId) -> u64 {
        self.shared
            .sheet(sheet)
            .and_then(|s| s.state.read().ok().map(|st| st.data.src.info().has_header))
            .map_or(0, u64::from)
    }

    /// The source a pivot inserted from the selection `range` of `sheet` reads: the Excel table
    /// the selection is in (a single cell of it, or all of it), otherwise the selected range
    /// (a single cell: the sheet's used range). Its first row holds the field names.
    pub fn pivot_source_for(
        &self,
        sheet: SheetId,
        range: CellRange,
    ) -> Result<PivotSource, DocError> {
        let name = self
            .meta
            .get(sheet.0 as usize)
            .map(|m| m.name.clone())
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        let single = range.r0 == range.r1 && range.c0 == range.c1;
        for t in &self.tables {
            let inside = t.sheet == sheet
                && t.range.r0 <= range.r0
                && range.r1 <= t.range.r1
                && t.range.c0 <= range.c0
                && range.c1 <= t.range.c1;
            if inside && t.header_rows == 1 && (single || range == t.range) {
                return Ok(PivotSource::Named(t.name.clone()));
            }
        }
        let head = self.header_rows_of(sheet);
        let sh = self
            .shared
            .sheet(sheet)
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        let (rows, cols) = {
            let st = sh.state.read().map_err(|_| crate::poisoned())?;
            (st.data.rows(), st.data.cols())
        };
        let mut r = if single {
            if rows == 0 || cols == 0 {
                return Err(DocError::Unsupported(
                    "the sheet has no data to summarise".into(),
                ));
            }
            CellRange {
                r0: 0,
                c0: 0,
                r1: rows - 1,
                c1: cols - 1,
            }
        } else {
            range
        };
        if head == 1 {
            // The sheet's own header row heads the source.
            r = CellRange {
                r0: 0,
                r1: r.r1.saturating_add(1),
                ..r
            };
        } else if r.r0 == r.r1 {
            return Err(DocError::Unsupported(
                "select the data with its heading row and at least one row below it".into(),
            ));
        }
        Ok(PivotSource::Range(ChartRef {
            sheet: name,
            range: r,
        }))
    }

    /// The sheet and range a source reads (a table's header and data rows).
    pub fn resolve_pivot_source(&self, src: &PivotSource) -> Result<(String, CellRange), DocError> {
        match src {
            PivotSource::Range(r) => Ok((r.sheet.clone(), r.range)),
            PivotSource::Named(n) => {
                let t = self
                    .tables
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(n))
                    .ok_or_else(|| DocError::Unsupported(format!("no table named '{n}'")))?;
                let sheet = self
                    .meta
                    .get(t.sheet.0 as usize)
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                let r1 = t.range.r1.saturating_sub(u64::from(t.totals_rows));
                Ok((sheet, CellRange { r1, ..t.range }))
            }
        }
    }

    /// The field names of a source (the text of its first row).
    pub fn pivot_fields(&self, src: &PivotSource) -> Result<Vec<String>, DocError> {
        let (sheet, range) = self.resolve_pivot_source(src)?;
        let reader = self.chart_reader();
        let mut names = vec![String::new(); range.cols() as usize];
        reader
            .read_rows(
                &sheet,
                CellRange {
                    r1: range.r0,
                    ..range
                },
                &Cancel::new(),
                &mut |_, cells| {
                    for (n, c) in names.iter_mut().zip(cells) {
                        *n = match c {
                            Raw::Empty => String::new(),
                            v => vg_core::item_text(&v.to_value()),
                        };
                    }
                },
            )
            .map_err(DocError::Core)?;
        Ok(names)
    }

    /// Starts computing `spec` over `src` on a background thread (over a snapshot of the
    /// sheets' current values). Errors at once for a source that does not exist, a field placed
    /// on two of rows, columns and filters, or a number format that is not valid.
    pub fn start_pivot(
        &self,
        src: &PivotSource,
        spec: &PivotSpec,
    ) -> Result<JobHandle<PivotOutput>, DocError> {
        if axis_clash(spec) {
            return Err(DocError::Unsupported(
                "a field can be on only one of rows, columns and filters".into(),
            ));
        }
        for code in spec.values.iter().filter_map(|v| v.num_fmt.as_deref()) {
            self.check_numfmt(code)
                .map_err(|e| DocError::Unsupported(format!("number format '{code}': {e}")))?;
        }
        let (sheet, range) = self.resolve_pivot_source(src)?;
        Ok(vg_query::pivot(
            Arc::new(PivotReader {
                rows: self.chart_reader(),
                date: self.shared.date_system(),
            }),
            sheet,
            range,
            spec.clone(),
            self.shared.notify.clone(),
        ))
    }

    /// Adds a pivot of `src` laid out as `spec`, with the cells `out` computed for it
    /// ([`Self::start_pivot`]), at `target`. One undo step (with the new sheet, if any);
    /// returns its index in [`Self::pivots`].
    pub fn insert_pivot(
        &mut self,
        src: PivotSource,
        spec: PivotSpec,
        out: &PivotOutput,
        target: PivotTarget,
    ) -> Result<usize, DocError> {
        self.check_output(&spec, out)?;
        let mut cmds = Vec::new();
        let (sheet, at) = match target {
            PivotTarget::Cell(s, at) => {
                self.shared
                    .sheet(s)
                    .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", s.0)))?;
                (s, at)
            }
            PivotTarget::NewSheet => {
                let cmd = self.new_sheet_command();
                self.apply(&cmd, true);
                self.after_apply(&cmd, true);
                let id = SheetId(self.meta.len() as u32 - 1);
                cmds.push(cmd);
                let row = 2u64.saturating_sub(u64::from(out.page_rows));
                (id, CellRef { row, col: 0 })
            }
        };
        let placed = self.place(sheet, at, out, &spec, None);
        let cells = match placed {
            Ok(c) => c,
            Err(e) => {
                for c in cmds.iter().rev() {
                    self.apply(c, false);
                    self.after_apply(c, false);
                }
                return Err(e);
            }
        };
        let (extent, cells) = cells;
        let name = next_pivot_name(
            self.pivots
                .list
                .iter()
                .filter(|p| p.sheet == sheet)
                .map(|p| p.pivot.name.as_str()),
        );
        let pivot = Pivot {
            name,
            source: src,
            location: CellRange {
                r0: extent.r0 + u64::from(out.page_rows),
                ..extent
            },
            page_rows: out.page_rows,
            spec: Some(spec),
            fields: out.fields.clone(),
        };
        self.apply(&cells, true);
        cmds.push(cells);
        let before = self.pivots.clone();
        let mut after = before.clone();
        after.list.push(DocPivot {
            sheet,
            pivot,
            file: None,
            layout: Some(Arc::new(out.layout.clone())),
            replaced: None,
        });
        let index = after.list.len() - 1;
        let pc = Command::Pivots(Arc::new((before, after)));
        self.after_apply(&pc, true);
        cmds.push(pc);
        self.record(Command::Group(cmds));
        Ok(index)
    }

    /// Replaces pivot `index`'s layout with `spec` and its cells with `out` (computed for
    /// `spec` over its source): Refresh when `spec` is its current one. Its top-left cell
    /// stays; cells it no longer covers are cleared. A pivot of the file becomes a new one
    /// (its parts are generated on save) that keeps the options, style and formats of the
    /// file's; those that cannot stay are listed by `Document::dropped_on_save`. One undo step.
    pub fn update_pivot(
        &mut self,
        index: usize,
        spec: PivotSpec,
        out: &PivotOutput,
    ) -> Result<(), DocError> {
        self.check_output(&spec, out)?;
        let p = self
            .pivots
            .list
            .get(index)
            .cloned()
            .ok_or_else(|| DocError::Unsupported(format!("no pivot table {index}")))?;
        let old = p.pivot.extent();
        let at = CellRef {
            row: old.r0,
            col: old.c0,
        };
        let (extent, cells) = self.place(p.sheet, at, out, &spec, Some(index))?;
        self.apply(&cells, true);
        // The options, style and formats of the file's definition stay as far as they can.
        let origin = p.file.or(p.replaced.map(|r| r.0));
        let replaced = origin.map(|f| {
            let date = self.shared.date_system();
            let c = f.carry(&spec, &out.layout, &out.fields, date);
            (f, Arc::new(c))
        });
        let before = self.pivots.clone();
        let mut after = before.clone();
        after.list[index] = DocPivot {
            sheet: p.sheet,
            pivot: Pivot {
                location: CellRange {
                    r0: extent.r0 + u64::from(out.page_rows),
                    ..extent
                },
                page_rows: out.page_rows,
                spec: Some(spec),
                fields: out.fields.clone(),
                ..p.pivot
            },
            file: None,
            layout: Some(Arc::new(out.layout.clone())),
            replaced,
        };
        let pc = Command::Pivots(Arc::new((before, after)));
        self.after_apply(&pc, true);
        self.record(Command::Group(vec![cells, pc]));
        Ok(())
    }

    /// Removes pivot `index` and clears its cells. One undo step.
    pub fn delete_pivot(&mut self, index: usize) -> Result<(), DocError> {
        let p = self
            .pivots
            .list
            .get(index)
            .cloned()
            .ok_or_else(|| DocError::Unsupported(format!("no pivot table {index}")))?;
        let e = p.pivot.extent();
        let empty = PivotOutput::default();
        let (_, cells) = self.place(
            p.sheet,
            CellRef {
                row: e.r0,
                col: e.c0,
            },
            &empty,
            &PivotSpec::default(),
            Some(index),
        )?;
        self.apply(&cells, true);
        let before = self.pivots.clone();
        let mut after = before.clone();
        after.list.remove(index);
        let pc = Command::Pivots(Arc::new((before, after)));
        self.after_apply(&pc, true);
        self.record(Command::Group(vec![cells, pc]));
        Ok(())
    }

    fn check_output(&self, spec: &PivotSpec, out: &PivotOutput) -> Result<(), DocError> {
        if axis_clash(spec) {
            return Err(DocError::Unsupported(
                "a field can be on only one of rows, columns and filters".into(),
            ));
        }
        if out.cells.is_empty() || !spec.fits(out.fields.len() as u32) {
            return Err(DocError::Unsupported(
                "the PivotTable was computed for other fields".into(),
            ));
        }
        Ok(())
    }

    /// The command writing `out` (computed for `spec`) with its top-left cell at `at` on
    /// `sheet`, with the number formats of the value fields and the indents of compact form,
    /// and the cells it covers. It takes the place of pivot `replaces`: that one's other
    /// cells are cleared and its formats taken back. Refused when it would overlap another
    /// pivot, leave the grid, or the sheet is sorted or filtered.
    fn place(
        &mut self,
        sheet: SheetId,
        at: CellRef,
        out: &PivotOutput,
        spec: &PivotSpec,
        replaces: Option<usize>,
    ) -> Result<(CellRange, Command), DocError> {
        let before = replaces.and_then(|i| self.pivots.list.get(i));
        let clear = before.map(|p| p.pivot.extent());
        let was = OldFormats::of(before.and_then(|p| p.pivot.spec.as_ref()));
        let h = out.cells.len() as u64;
        let w = out.width.max(1);
        let extent = CellRange {
            r0: at.row,
            c0: at.col,
            r1: at.row + h.max(1) - 1,
            c1: at.col + w - 1,
        };
        if extent.r1 >= vg_core::MAX_ROWS_XLSX || extent.c1 >= vg_core::MAX_COLS_XLSX {
            return Err(DocError::Unsupported(
                "the PivotTable does not fit on the sheet from there".into(),
            ));
        }
        if h > 0
            && self
                .pivots
                .list
                .iter()
                .enumerate()
                .any(|(i, p)| Some(i) != replaces && p.sheet == sheet && p.pivot.overlaps(&extent))
        {
            return Err(DocError::Unsupported(
                "a PivotTable report cannot overlap another PivotTable report".into(),
            ));
        }
        let cells = h * u64::from(w) + clear.map_or(0, |c| c.rows() * u64::from(c.cols()));
        if cells > crate::MAX_CELL_OP {
            return Err(DocError::Unsupported(format!(
                "the PivotTable has {cells} cells (limit {})",
                crate::MAX_CELL_OP
            )));
        }
        let sh = self
            .shared
            .sheet(sheet)
            .ok_or_else(|| DocError::Unsupported(format!("no sheet {}", sheet.0)))?;
        let data = {
            let st = sh.state.read().map_err(|_| crate::poisoned())?;
            if st.view.is_some() {
                return Err(DocError::Unsupported(
                    "clear the sort or filter of the sheet first".into(),
                ));
            }
            st.data.clone()
        };
        let mut keys: Vec<((u64, Col), Value)> = Vec::new();
        if let Some(c) = clear {
            for r in c.r0..=c.r1 {
                for col in c.c0..=c.c1 {
                    let inside =
                        r >= extent.r0 && r < extent.r0 + h && col >= extent.c0 && col <= extent.c1;
                    if !inside {
                        keys.push(((r, col), Value::Empty));
                    }
                }
            }
        }
        for (i, row) in out.cells.iter().enumerate() {
            for col in 0..w {
                let v = row.get(col as usize).cloned().unwrap_or_default();
                keys.push(((at.row + i as u64, at.col + col), v));
            }
        }
        let rows: Vec<u64> = {
            let mut v: Vec<u64> = keys.iter().map(|k| k.0 .0).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let c_lo = keys.iter().map(|k| k.0 .1).min().unwrap_or(at.col);
        let c_hi = keys.iter().map(|k| k.0 .1).max().unwrap_or(at.col);
        crate::arrays::guard(&data, self.array_scan(), &rows, c_lo..=c_hi)?;
        let mut appended = data.overlay.appended;
        if let Some(&last) = rows.last() {
            if keys.iter().any(|(_, v)| *v != Value::Empty) {
                appended = appended.max(self.appended_for(&data, last)?);
            }
        }
        let mut changes = Vec::with_capacity(keys.len());
        let date = self.shared.date_system();
        let first_value = out.page_rows as usize + out.layout.header_rows as usize;
        let label_cols = out.layout.label_cols as usize;
        // The number format a value cell gets from its field.
        let code_at = |r: u64, c: Col| -> Option<Arc<str>> {
            let i = r.checked_sub(at.row)? as usize;
            let j = (c.checked_sub(at.col)? as usize).checked_sub(label_cols)?;
            if i < first_value || i >= out.cells.len() || j as u32 + label_cols as u32 >= w {
                return None;
            }
            let v = spec.values.get(j % spec.values.len().max(1))?;
            v.format().map(Arc::from)
        };
        let sheet_styles = self.shared.style_sheet();
        let defaults = crate::overlay::SrcDefaults::new(&*data.src);
        let src_rows = data.src_rows();
        let style_at = |r: u64, c: Col| data.style_with(src_rows, r, c, Some(&defaults));
        let mut indents: FxHashMap<(u64, Col), vg_core::StyleId> = FxHashMap::default();
        for ((r, c), v) in keys {
            // Compact form indents the inner items below their outer one.
            let line = (r.checked_sub(at.row))
                .and_then(|i| (i as usize).checked_sub(first_value))
                .and_then(|i| out.layout.row_lines.get(i));
            let indent = match line {
                Some(l) if spec.form == PivotForm::Compact => l.items.len().saturating_sub(1),
                _ => 0,
            };
            if c == at.col && (indent > 0 || was.indented) {
                let mut xf = sheet_styles.xf(style_at(r, c));
                let indent = indent.min(15) as u8;
                if xf.indent != indent {
                    xf.halign = if indent > 0 {
                        HAlign::Left
                    } else {
                        HAlign::General
                    };
                    xf.indent = indent;
                    indents.insert((r, c), self.shared.intern_xf(xf));
                }
            }
            let old_fmt = data.overlay.fmt.get(&(r, c)).cloned();
            let given = |f: &str| was.codes.iter().any(|x| x == f);
            let new_fmt = match code_at(r, c) {
                Some(f) => Some(f),
                None if was.codes.is_empty() => old_fmt.clone(),
                None => {
                    let below = old_fmt.clone().filter(|f| !given(f));
                    let own = below.is_none().then(|| {
                        crate::grid::style_code(
                            &sheet_styles,
                            &*self.shared.backend,
                            style_at(r, c),
                        )
                    });
                    match own.flatten() {
                        Some(f) if given(&f) => Some(Arc::from("General")),
                        _ => below,
                    }
                }
            };
            let new = match &v {
                Value::Empty => {
                    let src_empty = r >= data.src_rows() || data.src_value(r, c) == Value::Empty;
                    (!src_empty).then(crate::overlay::CellEdit::cleared)
                }
                v => Some(crate::overlay::CellEdit {
                    input: self.value_input(v, date).into(),
                    value: v.clone(),
                    formula: false,
                    array: None,
                }),
            };
            let old = data.edit(r, c).cloned();
            if old.is_none() && new.is_none() && old_fmt == new_fmt {
                continue;
            }
            changes.push(crate::undo::Change {
                key: (r, c),
                old,
                new,
                old_fmt,
                new_fmt,
            });
        }
        let change = self.style_assign(&data, &indents);
        let mut cmd = Command::Cells {
            sheet,
            changes,
            appended: (data.overlay.appended, appended),
        };
        if !change.is_empty() {
            cmd = Command::Group(vec![cmd, Command::Style { sheet, change }]);
        }
        Ok((
            CellRange {
                r1: if h == 0 { extent.r0 } else { extent.r1 },
                ..extent
            },
            cmd,
        ))
    }

    /// The text the formula bar shows for a value written by a pivot (text that would read
    /// as something else when typed gets a leading `'`).
    fn value_input(&self, v: &Value, date: vg_core::DateSystem) -> String {
        match v {
            Value::Text(t) => {
                let typed = self.shared.backend.parse_entry(t, date);
                if matches!(typed, vg_numfmt::Entry::Text(_)) && !t.starts_with('\'') {
                    t.to_string()
                } else {
                    format!("'{t}")
                }
            }
            v => vg_core::item_text(v),
        }
    }

    /// The command adding an empty sheet after the last one, named `SheetN`.
    fn new_sheet_command(&self) -> Command {
        let taken: Vec<String> = self.meta.iter().map(|m| m.name.to_lowercase()).collect();
        let name = (self.meta.len() + 1..)
            .map(|i| format!("Sheet{i}"))
            .find(|n| !taken.contains(&n.to_lowercase()))
            .unwrap_or_else(|| "Pivot".into());
        let id = SheetId(self.meta.len() as u32);
        let sheet = Arc::new(Sheet::new(
            id,
            crate::empty_source(),
            Arc::downgrade(&self.shared),
            (100, 26),
        ));
        Command::AddSheet(Arc::new(AddedSheet {
            sheet,
            meta: SheetMeta::visible(name),
        }))
    }

    /// The document-level part of an added sheet (undo, redo).
    pub(crate) fn sheet_added(&mut self, a: &AddedSheet, forward: bool) {
        if forward {
            self.meta.push(a.meta.clone());
            self.views.push(Default::default());
            self.seen_rows.push((u64::MAX, false, -1.0));
        } else if self.meta.len() as u32 == a.sheet.id.0 + 1 {
            self.meta.pop();
            self.views.pop();
            self.seen_rows.pop();
            if self.active.0 as usize >= self.meta.len() {
                self.active = SheetId(0);
            }
        }
    }

    /// Sets the pivot list (an undo step was applied); bumps the generation when it changed.
    pub(crate) fn set_pivots(&mut self, set: &PivotSet) {
        if *set != self.pivots {
            self.pivots = set.clone();
            self.pivots_gen += 1;
        }
    }

    /// `dropped_on_save` lines for the file pivots that edits removed, and for what the others
    /// cannot keep.
    pub(crate) fn lost_pivots(&self) -> Vec<String> {
        let place = |s: SheetId, name: &str| {
            let sheet = self.meta.get(s.0 as usize).map_or("", |m| m.name.as_str());
            format!("pivot table '{name}' on {sheet}")
        };
        let mut v: Vec<String> = self
            .pivots
            .lost
            .iter()
            .map(|(s, name, why)| format!("{} ({})", place(*s, name), why.reason()))
            .collect();
        for p in &self.pivots.list {
            let at = || place(p.sheet, &p.pivot.name);
            let origin = p.file.as_ref().or(p.replaced.as_ref().map(|r| &r.0));
            if let Some(style) = origin.and_then(|f| f.custom_style.as_ref()) {
                v.push(format!("the definition of style '{style}' of {}", at()));
            }
            for what in p.replaced.iter().flat_map(|r| &r.1.lost) {
                v.push(format!("{what} of {} (it was changed or refreshed)", at()));
            }
        }
        v
    }
}

/// The pivots as an XLSX save writes them: a sheet saved with a header row (a CSV opened with
/// headers) has its cells one row lower, so pivots on it move down one row (their sources
/// already count that header); sources name the sheets as the writer names them.
pub(crate) fn pivots_for_save(set: &PivotSet, names: &[String], headers: &[bool]) -> PivotSet {
    let mut out = set.clone();
    for p in &mut out.list {
        if headers.get(p.sheet.0 as usize).copied().unwrap_or(false) {
            let down = EditSpans(AxisEdit {
                rows: true,
                insert: true,
                at: 0,
                n: 1,
            });
            if let PivotMove::Moved(m) = p.pivot.moved(true, "\u{0}", &down) {
                p.pivot = *m;
            }
        }
        for name in names {
            let written = vg_xlsx::sanitize_sheet_name(name);
            if written != *name {
                p.pivot.rename_sheet(name, &written);
            }
        }
    }
    out
}
