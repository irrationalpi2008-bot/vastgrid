//! The seam between the document logic and the other work packages (CSV/XLSX I/O, number
//! formats, formula engine). `RealBackend` forwards to vg-csv, vg-xlsx, vg-numfmt, vg-formula
//! and vg-fn; unit tests swap in a small mock so the document layer is testable on its own.
use crate::DocError;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, DateSystem, DefinedName, Eol, ListObject, Locale,
    Notifier, Result, SheetFeed, SheetId, SheetMeta, StyleSheet, TableSource, Value, WorkbookProps,
    WorkbookSource,
};
use vg_numfmt::{Entry, Format, Formatted};

/// What the document was loaded from (decides the save fast path and CSV dialect).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    New,
    Csv { delimiter: u8, bom: bool, eol: Eol },
    Xlsx,
}

/// A freshly opened file.
pub struct Opened {
    pub sheets: Vec<(SheetMeta, Arc<dyn TableSource>)>,
    pub styles: Arc<StyleSheet>,
    pub props: WorkbookProps,
    pub names: Vec<DefinedName>,
    /// Excel tables (structured references resolve against them).
    pub tables: Vec<ListObject>,
    /// Features known at open to be dropped on save. For a workbook reader in `keep`,
    /// `Document::dropped_on_save` also asks the reader itself (lazily).
    pub dropped: Vec<String>,
    pub kind: SourceKind,
    /// Keeps a workbook reader alive while its sheets are in use.
    pub keep: Option<Arc<dyn WorkbookSource>>,
    /// The same reader, typed, when the file is an XLSX: its comments and conditional formats
    /// are carried over by XLSX saves.
    pub xlsx: Option<Arc<vg_xlsx::XlsxBook>>,
}

impl Opened {
    /// The sheet the file opens on: a visible one, unless none is.
    pub fn active(&self) -> SheetId {
        let shown = |i: &usize| self.sheets.get(*i).is_some_and(|(m, _)| !m.hidden);
        let i = self
            .xlsx
            .as_ref()
            .map(|b| b.active_sheet())
            .filter(shown)
            .or_else(|| (0..self.sheets.len()).find(shown))
            .unwrap_or(0);
        SheetId(i as u32)
    }
}

/// Formula layer as used by the document (wraps `vg_formula::Engine`).
pub trait Formulas: Send {
    fn set_formula(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
    ) -> std::result::Result<(), String>;
    fn set_block(
        &mut self,
        s: SheetId,
        range: CellRange,
        anchor: &str,
    ) -> std::result::Result<(), String>;
    fn clear(&mut self, s: SheetId, range: CellRange);
    fn mark_changed(&mut self, s: SheetId, at: CellRef);
    /// Returns true when everything is calculated.
    fn recalc(&mut self, p: &dyn CellProvider, budget: Duration, cancel: &Cancel) -> bool;
    fn value(&self, s: SheetId, at: CellRef) -> Option<Value>;
    fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value;
    fn formula_text(&self, s: SheetId, at: CellRef) -> Option<String>;
    fn drain_changed(&mut self) -> Vec<(SheetId, CellRange)>;
    /// The range the dynamic-array formula at `at` currently spills into (anchor included);
    /// `None` when it does not spill (or is blocked: it then shows `#SPILL!`).
    fn spill_range(&self, _s: SheetId, _at: CellRef) -> Option<CellRange> {
        None
    }
    /// The anchor of the spill covering `at` (`at` itself for an anchor), if any.
    fn spill_anchor(&self, _s: SheetId, _at: CellRef) -> Option<CellRef> {
        None
    }
    /// Whether this implementation registers the formulas stored in the source (XLSX) with
    /// their cached values (`set_formula_cached`), so they recalculate after edits. When
    /// false, source formulas only ever show their cached values.
    fn tracks_source(&self) -> bool {
        false
    }
    /// Stores a formula with explicit array semantics (dirty, like `set_formula`).
    fn set_formula_mode(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        _mode: vg_formula::ArrayMode,
    ) -> std::result::Result<(), String> {
        self.set_formula(s, at, src)
    }
    /// Registers a formula with a known result without evaluating it (see
    /// `vg_formula::Engine::set_formula_cached`).
    fn set_formula_cached(
        &mut self,
        _p: &dyn CellProvider,
        _s: SheetId,
        _at: CellRef,
        _src: &str,
        _mode: vg_formula::ArrayMode,
        _cached: Value,
    ) -> std::result::Result<(), String> {
        Err("cached formulas are not supported".into())
    }
    /// Registers a formula stored in the source: with its cached result (nothing evaluated)
    /// or dirty when `cached` is None, unless the engine cannot calculate it (see
    /// `vg_formula::Engine::set_formula_stored`); then nothing is stored and the reason is
    /// returned.
    fn set_formula_stored(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: vg_formula::ArrayMode,
        cached: Option<Value>,
    ) -> std::result::Result<(), vg_formula::Unsupported> {
        match cached {
            Some(v) => self.set_formula_cached(p, s, at, src, mode, v),
            None => self.set_formula_mode(s, at, src, mode),
        }
        .map_err(|_| vg_formula::Unsupported::Syntax)
    }
    /// What in `src` (a formula on sheet `s`) the engine cannot calculate, if anything (see
    /// `vg_formula::Engine::unsupported_on`).
    fn unsupported(
        &mut self,
        _p: &dyn CellProvider,
        _s: SheetId,
        _src: &str,
    ) -> Option<vg_formula::Unsupported> {
        None
    }
    /// Replaces the workbook defined names formulas can use (see
    /// `vg_formula::Engine::set_names`).
    fn set_names(&mut self, _names: &[DefinedName]) {}
    /// Replaces the Excel tables structured references use (see
    /// `vg_formula::Engine::set_tables`).
    fn set_tables(&mut self, _tables: &[ListObject]) {}
    /// Replaces the linked workbooks' cached cells external references read (see
    /// `vg_formula::Engine::set_externals`).
    fn set_externals(&mut self, _books: &[vg_core::ExternalBook]) {}
    /// Sheets were added, renamed, moved, deleted or brought back (see
    /// `vg_formula::Engine::sheets_changed`).
    fn sheets_changed(&mut self, _names: &[String]) {}
    /// Array semantics of the formula stored at `at` (None: no stored formula there).
    fn array_mode(&self, _s: SheetId, _at: CellRef) -> Option<vg_formula::ArrayMode> {
        None
    }
    /// The settled result of the formula at `at` in the form `set_formula_cached` takes
    /// (None when it is not final).
    fn cached_result(&self, _s: SheetId, _at: CellRef) -> Option<Value> {
        None
    }
    /// Cells of `range` that store a formula (formula blocks excluded).
    fn formulas_in(&self, _s: SheetId, _range: CellRange) -> Vec<CellRef> {
        Vec::new()
    }
    /// Input cells of `range` changed: dirty their dependents.
    fn mark_range_changed(&mut self, s: SheetId, range: CellRange) {
        for row in range.r0..=range.r1.min(range.r0.saturating_add(64)) {
            for col in range.c0..=range.c1.min(range.c0.saturating_add(64)) {
                self.mark_changed(s, CellRef { row, col });
            }
        }
    }
    /// The contents of `range` moved (an insert or delete): dirty the formulas that read a
    /// range intersecting it.
    fn mark_range_readers_changed(&mut self, s: SheetId, range: CellRange) {
        self.mark_range_changed(s, range);
    }
}

pub struct XlsxWrite<'a> {
    pub sheets: &'a [&'a dyn SheetFeed],
    pub styles: &'a StyleSheet,
    pub names: &'a [DefinedName],
    /// Excel tables (`ListObject::sheet` indexes `sheets`).
    pub tables: &'a [ListObject],
    pub date_system: DateSystem,
    pub split: bool,
    /// Rows per sheet, header row included (see `vg_xlsx::WriteOptions::max_rows`).
    pub max_rows: u64,
    /// The sheet the file opens on (index into `sheets`).
    pub active: Option<usize>,
    /// Comments and conditional formats of the opened file to carry over, already limited to
    /// the sheets whose cell addresses did not move.
    pub keep: Option<&'a vg_xlsx::KeptParts>,
}

pub trait Backend: Send + Sync {
    fn parse_entry(&self, input: &str, sys: DateSystem) -> Entry;
    fn check_format(&self, code: &str) -> std::result::Result<(), String>;
    fn format(&self, v: &Value, code: &str, sys: DateSystem) -> Formatted;
    fn builtin_code(&self, id: u32) -> Option<&'static str>;
    fn shift_formula(&self, f: &str, d_row: i64, d_col: i64)
        -> std::result::Result<String, String>;
    fn new_formulas(&self, props: &WorkbookProps) -> Box<dyn Formulas>;
    fn open(&self, path: &Path, notify: Arc<dyn Notifier>)
        -> std::result::Result<Opened, DocError>;
    /// [`Backend::open`] for a file that is only read (a linked workbook): an XLSX stops
    /// loading when it holds `memory_budget` bytes. Backends without a budget just open.
    fn open_limited(
        &self,
        path: &Path,
        notify: Arc<dyn Notifier>,
        _memory_budget: usize,
        _cancel: &Cancel,
    ) -> std::result::Result<Opened, DocError> {
        self.open(path, notify)
    }
    #[allow(clippy::too_many_arguments)]
    fn write_csv(
        &self,
        feed: &dyn SheetFeed,
        out: &Path,
        delimiter: u8,
        bom: bool,
        eol: Eol,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()>;
    fn write_xlsx(
        &self,
        out: &Path,
        book: &XlsxWrite<'_>,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()>;
    /// What the last XLSX write changed or could not write (see `Document::take_save_warnings`).
    fn take_write_warnings(&self) -> Vec<String> {
        Vec::new()
    }
    /// Moves a staged save over its destination.
    fn replace_file(&self, staged: &Path, target: &Path) -> std::io::Result<()> {
        std::fs::rename(staged, target)
    }
    /// Whether the open source must be released (unmapped) before its file can be replaced.
    /// Windows refuses to replace a mapped file; elsewhere the old mapping stays valid.
    fn release_before_replace(&self) -> bool {
        cfg!(windows)
    }
}

/// Production backend.
#[derive(Default)]
pub struct RealBackend {
    formats: RwLock<FxHashMap<String, Option<Arc<Format>>>>,
    write_warnings: std::sync::Mutex<Vec<String>>,
}

impl RealBackend {
    fn open_impl(
        &self,
        path: &Path,
        notify: Arc<dyn Notifier>,
        memory_budget: Option<usize>,
        cancel: &Cancel,
    ) -> std::result::Result<Opened, DocError> {
        let ext = ext_of(path);
        if !path.exists() {
            return Err(DocError::Core(vg_core::CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} not found", path.display()),
            ))));
        }
        if is_zip(path) || matches!(ext.as_str(), "xlsx" | "xlsm") {
            if !matches!(ext.as_str(), "xlsx" | "xlsm" | "") {
                return Err(DocError::Unsupported(format!(
                    "{}: zip archives other than .xlsx are not supported",
                    path.display()
                )));
            }
            let book = vg_xlsx::open_workbook(
                path,
                &vg_xlsx::ReadOptions {
                    memory_budget: memory_budget.or(vg_xlsx::ReadOptions::default().memory_budget),
                    ..vg_xlsx::ReadOptions::default()
                },
                cancel,
                notify,
            )?;
            let xlsx = Arc::new(book);
            let book: Arc<dyn WorkbookSource> = xlsx.clone();
            let metas = book.sheets();
            let sheets = metas
                .iter()
                .enumerate()
                .map(|(i, m)| (m.clone(), book.sheet(i)))
                .collect();
            return Ok(Opened {
                sheets,
                styles: book.styles(),
                props: book.props(),
                names: book.defined_names(),
                tables: book.tables(),
                // Asked lazily (`Document::dropped_on_save`): the reader's answer waits for
                // every sheet to finish loading, which must not delay the first paint.
                dropped: Vec::new(),
                kind: SourceKind::Xlsx,
                keep: Some(book),
                xlsx: Some(xlsx),
            });
        }
        if !matches!(ext.as_str(), "csv" | "tsv" | "txt" | "tab") {
            return Err(DocError::Unsupported(format!(
                "{}: unknown file type (expected .csv, .tsv, .txt or .xlsx)",
                path.display()
            )));
        }
        let opts = vg_csv::CsvOptions {
            delimiter: matches!(ext.as_str(), "tsv" | "tab").then_some(b'\t'),
            ..vg_csv::CsvOptions::default()
        };
        let table = vg_csv::CsvTable::open(path, opts, notify)?;
        let sn = table.sniffed().clone();
        let info = table.info();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&info.name)
            .to_string();
        Ok(Opened {
            sheets: vec![(
                SheetMeta {
                    name,
                    hidden: false,
                    very_hidden: false,
                },
                table as Arc<dyn TableSource>,
            )],
            styles: Arc::new(StyleSheet::default()),
            props: WorkbookProps::default(),
            names: Vec::new(),
            tables: Vec::new(),
            dropped: Vec::new(),
            kind: SourceKind::Csv {
                delimiter: sn.delimiter,
                bom: sn.bom,
                eol: sn.eol,
            },
            keep: None,
            xlsx: None,
        })
    }
    fn parsed(&self, code: &str) -> Option<Arc<Format>> {
        if let Some(f) = self.formats.read().ok().and_then(|m| m.get(code).cloned()) {
            return f;
        }
        let f = Format::parse(code).ok().map(Arc::new);
        if let Ok(mut m) = self.formats.write() {
            if m.len() > 4096 {
                m.clear();
            }
            m.insert(code.to_string(), f.clone());
        }
        f
    }
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_zip(path: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok()
        && b == *b"PK\x03\x04"
}

impl Backend for RealBackend {
    fn parse_entry(&self, input: &str, sys: DateSystem) -> Entry {
        vg_numfmt::parse_entry(input, Locale::en_us(), sys)
    }
    fn check_format(&self, code: &str) -> std::result::Result<(), String> {
        Format::parse(code).map(|_| ()).map_err(|e| e.to_string())
    }
    fn format(&self, v: &Value, code: &str, sys: DateSystem) -> Formatted {
        match self.parsed(code) {
            Some(f) => vg_numfmt::format_value(&f, v, sys, Locale::en_us()),
            None => match v {
                Value::Number(n) => Formatted {
                    text: vg_numfmt::format_general(*n, 11),
                    right_align: true,
                    ..Formatted::default()
                },
                other => Formatted {
                    text: crate::grid::plain_text(other),
                    ..Formatted::default()
                },
            },
        }
    }
    fn builtin_code(&self, id: u32) -> Option<&'static str> {
        Format::builtin(id)
    }
    fn shift_formula(
        &self,
        f: &str,
        d_row: i64,
        d_col: i64,
    ) -> std::result::Result<String, String> {
        vg_formula::shift_formula(f, d_row, d_col).map_err(|e| e.to_string())
    }
    fn new_formulas(&self, props: &WorkbookProps) -> Box<dyn Formulas> {
        Box::new(EngineFormulas {
            engine: None,
            names: Vec::new(),
            tables: Vec::new(),
            externals: Vec::new(),
            opts: vg_formula::CalcOptions {
                manual: props.manual_calc,
                iterate: props.iterate,
                ..vg_formula::CalcOptions::default()
            },
        })
    }
    fn open(
        &self,
        path: &Path,
        notify: Arc<dyn Notifier>,
    ) -> std::result::Result<Opened, DocError> {
        self.open_impl(path, notify, None, &Cancel::new())
    }
    fn open_limited(
        &self,
        path: &Path,
        notify: Arc<dyn Notifier>,
        memory_budget: usize,
        cancel: &Cancel,
    ) -> std::result::Result<Opened, DocError> {
        self.open_impl(path, notify, Some(memory_budget), cancel)
    }
    fn write_csv(
        &self,
        feed: &dyn SheetFeed,
        out: &Path,
        delimiter: u8,
        bom: bool,
        eol: Eol,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()> {
        let opts = vg_csv::CsvWriteOptions {
            delimiter,
            bom,
            eol,
            as_displayed: false,
        };
        vg_csv::write_csv(feed, out, &opts, cancel, progress)
    }
    fn write_xlsx(
        &self,
        out: &Path,
        book: &XlsxWrite<'_>,
        cancel: &Cancel,
        progress: &dyn Fn(f32),
    ) -> Result<()> {
        let wb = vg_xlsx::WriteBook {
            sheets: book.sheets,
            styles: book.styles,
            names: book.names,
            tables: book.tables,
            keep: book.keep,
        };
        let opts = vg_xlsx::WriteOptions {
            full_calc_on_load: true,
            date_system: book.date_system,
            split_over_limit: book.split,
            max_rows: book.max_rows,
            active: book.active,
        };
        let report = vg_xlsx::write_workbook_report(out, &wb, &opts, cancel, progress)?;
        if let Ok(mut w) = self.write_warnings.lock() {
            *w = report.warnings;
        }
        Ok(())
    }
    fn take_write_warnings(&self) -> Vec<String> {
        self.write_warnings
            .lock()
            .map(|mut w| std::mem::take(&mut *w))
            .unwrap_or_default()
    }
}

/// `vg_formula::Engine`, created on first use so documents without formulas cost nothing.
struct EngineFormulas {
    engine: Option<vg_formula::Engine>,
    /// Defined names, handed to the engine when it is created.
    names: Vec<DefinedName>,
    /// Excel tables, handed to the engine when it is created.
    tables: Vec<ListObject>,
    /// Linked workbooks (external references), handed to the engine when it is created.
    externals: Vec<vg_core::ExternalBook>,
    opts: vg_formula::CalcOptions,
}

impl EngineFormulas {
    fn engine(&mut self) -> &mut vg_formula::Engine {
        let opts = self.opts.clone();
        self.engine.get_or_insert_with(|| {
            // Formulas the user enters get Excel 365 dynamic-array (spill) semantics. Formulas
            // stored in an opened XLSX are registered with their cached values and the file's
            // own array semantics (`crate::source`): nothing is evaluated at open, and they
            // recalculate when their inputs change.
            let mut e = vg_formula::Engine::new(Arc::new(vg_fn::default_registry()), opts);
            e.set_dynamic_arrays(true);
            e.set_names(&self.names);
            e.set_tables(&self.tables);
            e.set_externals(&self.externals);
            e
        })
    }
}

impl Formulas for EngineFormulas {
    fn set_formula(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
    ) -> std::result::Result<(), String> {
        self.engine()
            .set_formula(s, at, src)
            .map_err(|e| e.to_string())
    }
    fn set_block(
        &mut self,
        s: SheetId,
        range: CellRange,
        anchor: &str,
    ) -> std::result::Result<(), String> {
        self.engine()
            .set_formula_block(s, range, anchor)
            .map_err(|e| e.to_string())
    }
    fn clear(&mut self, s: SheetId, range: CellRange) {
        if let Some(e) = &mut self.engine {
            e.clear(s, range);
        }
    }
    fn mark_changed(&mut self, s: SheetId, at: CellRef) {
        if let Some(e) = &mut self.engine {
            e.mark_changed(s, at);
        }
    }
    fn recalc(&mut self, p: &dyn CellProvider, budget: Duration, cancel: &Cancel) -> bool {
        match &mut self.engine {
            Some(e) => !matches!(
                e.recalc(p, budget, cancel),
                vg_formula::RecalcStatus::Partial { .. }
            ),
            None => true,
        }
    }
    fn value(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.engine.as_ref().and_then(|e| e.value(s, at))
    }
    fn ensure(&mut self, p: &dyn CellProvider, s: SheetId, at: CellRef) -> Value {
        match &mut self.engine {
            Some(e) => e.ensure(p, s, at),
            None => Value::Empty,
        }
    }
    fn formula_text(&self, s: SheetId, at: CellRef) -> Option<String> {
        self.engine.as_ref().and_then(|e| e.formula_text(s, at))
    }
    fn drain_changed(&mut self) -> Vec<(SheetId, CellRange)> {
        match &mut self.engine {
            Some(e) => e.drain_changed(),
            None => Vec::new(),
        }
    }
    fn spill_range(&self, s: SheetId, at: CellRef) -> Option<CellRange> {
        self.engine.as_ref().and_then(|e| e.spill_range(s, at))
    }
    fn spill_anchor(&self, s: SheetId, at: CellRef) -> Option<CellRef> {
        self.engine.as_ref().and_then(|e| e.spill_anchor(s, at))
    }
    fn tracks_source(&self) -> bool {
        true
    }
    fn set_formula_mode(
        &mut self,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: vg_formula::ArrayMode,
    ) -> std::result::Result<(), String> {
        self.engine()
            .set_formula_array(s, at, src, mode)
            .map_err(|e| e.to_string())
    }
    fn set_formula_cached(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: vg_formula::ArrayMode,
        cached: Value,
    ) -> std::result::Result<(), String> {
        self.engine()
            .set_formula_cached(p, s, at, src, mode, cached)
            .map_err(|e| e.to_string())
    }
    fn set_formula_stored(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        at: CellRef,
        src: &str,
        mode: vg_formula::ArrayMode,
        cached: Option<Value>,
    ) -> std::result::Result<(), vg_formula::Unsupported> {
        self.engine()
            .set_formula_stored(p, s, at, src, mode, cached)
    }
    fn unsupported(
        &mut self,
        p: &dyn CellProvider,
        s: SheetId,
        src: &str,
    ) -> Option<vg_formula::Unsupported> {
        self.engine().unsupported_on(p, s, src)
    }
    fn set_names(&mut self, names: &[DefinedName]) {
        self.names = names.to_vec();
        if let Some(e) = &mut self.engine {
            e.set_names(names);
        }
    }
    fn set_tables(&mut self, tables: &[ListObject]) {
        self.tables = tables.to_vec();
        if let Some(e) = &mut self.engine {
            e.set_tables(tables);
        }
    }
    fn set_externals(&mut self, books: &[vg_core::ExternalBook]) {
        self.externals = books.to_vec();
        if let Some(e) = &mut self.engine {
            e.set_externals(books);
        }
    }
    fn sheets_changed(&mut self, names: &[String]) {
        if let Some(e) = &mut self.engine {
            e.sheets_changed(names);
        }
    }
    fn array_mode(&self, s: SheetId, at: CellRef) -> Option<vg_formula::ArrayMode> {
        self.engine.as_ref().and_then(|e| e.array_mode(s, at))
    }
    fn cached_result(&self, s: SheetId, at: CellRef) -> Option<Value> {
        self.engine.as_ref().and_then(|e| e.cached_result(s, at))
    }
    fn formulas_in(&self, s: SheetId, range: CellRange) -> Vec<CellRef> {
        match &self.engine {
            Some(e) => e.formulas_in(s, range),
            None => Vec::new(),
        }
    }
    fn mark_range_changed(&mut self, s: SheetId, range: CellRange) {
        if let Some(e) = &mut self.engine {
            e.mark_range_changed(s, range);
        }
    }
    fn mark_range_readers_changed(&mut self, s: SheetId, range: CellRange) {
        if let Some(e) = &mut self.engine {
            e.mark_range_readers_changed(s, range);
        }
    }
}
