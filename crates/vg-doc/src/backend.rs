//! The seam between the document logic and the other work packages (CSV/XLSX I/O, number
//! formats, formula engine). `RealBackend` forwards to vg-csv, vg-xlsx, vg-numfmt, vg-formula
//! and vg-fn; unit tests swap in a small mock so the document layer is testable on its own.
use crate::DocError;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use vg_core::{
    Cancel, CellProvider, CellRange, CellRef, DateSystem, DefinedName, Eol, Locale, Notifier,
    Result, SheetFeed, SheetId, SheetMeta, StyleSheet, TableSource, Value, WorkbookProps,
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
    /// Features known at open to be dropped on save. For a workbook reader in `keep`,
    /// `Document::dropped_on_save` also asks the reader itself (lazily).
    pub dropped: Vec<String>,
    pub kind: SourceKind,
    /// Keeps a workbook reader alive while its sheets are in use.
    pub keep: Option<Arc<dyn WorkbookSource>>,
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
}

pub struct XlsxWrite<'a> {
    pub sheets: &'a [&'a dyn SheetFeed],
    pub styles: &'a StyleSheet,
    pub names: &'a [DefinedName],
    pub date_system: DateSystem,
    pub split: bool,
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
}

impl RealBackend {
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
                &vg_xlsx::ReadOptions::default(),
                &Cancel::new(),
                notify,
            )?;
            let book: Arc<dyn WorkbookSource> = Arc::new(book);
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
                // Asked lazily (`Document::dropped_on_save`): the reader's answer waits for
                // every sheet to finish loading, which must not delay the first paint.
                dropped: Vec::new(),
                kind: SourceKind::Xlsx,
                keep: Some(book),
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
                },
                table as Arc<dyn TableSource>,
            )],
            styles: Arc::new(StyleSheet::default()),
            props: WorkbookProps::default(),
            names: Vec::new(),
            dropped: Vec::new(),
            kind: SourceKind::Csv {
                delimiter: sn.delimiter,
                bom: sn.bom,
                eol: sn.eol,
            },
            keep: None,
        })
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
        };
        let opts = vg_xlsx::WriteOptions {
            full_calc_on_load: true,
            date_system: book.date_system,
            split_over_limit: book.split,
        };
        vg_xlsx::write_workbook(out, &wb, &opts, cancel, progress)
    }
}

/// `vg_formula::Engine`, created on first use so documents without formulas cost nothing.
struct EngineFormulas {
    engine: Option<vg_formula::Engine>,
    opts: vg_formula::CalcOptions,
}

impl EngineFormulas {
    fn engine(&mut self) -> &mut vg_formula::Engine {
        let opts = self.opts.clone();
        self.engine.get_or_insert_with(|| {
            // Formulas the user enters get Excel 365 dynamic-array (spill) semantics. Formulas
            // of an opened XLSX are never registered here (their cached values are used), so
            // the file's legacy/dynamic flag has no bearing on the engine.
            let mut e = vg_formula::Engine::new(Arc::new(vg_fn::default_registry()), opts);
            e.set_dynamic_arrays(true);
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
}
