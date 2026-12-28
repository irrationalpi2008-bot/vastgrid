//! XLSX (OOXML SpreadsheetML) reader and writer. Owned by WP2. Reader implements WorkbookSource.
//!
//! # Reader
//! [`open_workbook`] resolves parts through `[Content_Types].xml` and relationships, parses
//! `styles.xml` and `sharedStrings.xml`, then streams each worksheet's XML once (quick-xml pull
//! parser) into a per-sheet columnar store (8-byte NaN-boxed cells in 4096-row chunks, one
//! deduplicated string pool per workbook, run-length styles, sparse formula side table with shared
//! formula groups). Sheet 0 starts loading immediately and `open_workbook` returns as soon as its
//! first rows are readable; other sheets load on their first `sheet(i)` call.
//!
//! ## Memory budget
//! All sheets of a workbook can share one memory budget ([`ReadOptions::memory_budget`],
//! default [`DEFAULT_MEMORY_BUDGET`] = 2 GiB; `None` = unlimited) covering the string pool and every
//! sheet store. Loaders account in steps (one compare-and-swap per 256 KiB or row batch, never an
//! atomic per cell). When a sheet's next rows do not fit, it stops at the previous row boundary
//! and keeps the rows loaded so far; the budget is then exhausted for the whole workbook (other
//! loaders stop at their next batch, sheets opened later are not read). This is a truncation,
//! not an error: `wait_loaded` is `Ok`, but `info().rows_exact` stays false and progress stays
//! below 1.0, a [`BudgetStop`] is available from [`XlsxSheet::truncated`] /
//! [`XlsxBook::budget_exceeded`], and the loss is spelled out in [`XlsxBook::warnings`] and
//! `dropped_on_save()`. Enable it only if the caller treats a loaded-but-truncated sheet as
//! finished (until `TableInfo` gains a completion flag, consumers waiting for `rows_exact` would
//! wait forever). `max_cells`, by contrast, is a hard limit that fails with
//! `CoreError::Unsupported`.
//!
//! # Carried-over parts
//! Cell comments (legacy comments part + VML drawing), conditional formatting (+ the `dxf`
//! styles it uses), data validation and hyperlinks (external targets as relationships) are
//! collected by [`XlsxBook::kept_parts`] and re-emitted by the writer when given through
//! [`WriteBook::keep`]; they are tied to cell addresses. For sheets whose rows or columns moved
//! the caller moves them with [`KeptParts::remap_sheet`] (or drops comments and conditional
//! formats with [`KeptParts::retain_sheets`]). Threaded comments (with the workbook's persons
//! part) travel with the legacy comments they shadow.
//! Charts of the worksheets' drawings are read when the file opens ([`XlsxBook::sheet_charts`])
//! and written back through [`KeptSheet::charts`]: the file's parts are kept byte for byte and only
//! what was moved or edited is rewritten in them; new charts are generated from
//! their model.
//! [`XlsxBook::dropped_on_save`] assumes they are carried over and lists only what is lost anyway
//! (sparklines, rules it cannot read, ...). Extended (x14) conditional formats and validations are
//! carried over with the plain ones.
//!
//! # Writer
//! [`write_workbook`] streams `SheetFeed`s into `<out>.tmp` and renames it over `out`. Memory is
//! constant apart from the shared-string dedupe map (bounded), see [`WriteReport`].
//!
//! # Conformance tooling
//! * `cargo run -p vg-xlsx --example roundtrip -- in.xlsx out.xlsx` reads a workbook with the
//!   reader and writes it back with the writer (values, formulas, styles, names, date system).
//! * `python3 crates/vg-xlsx/tests/conformance/check_xlsx.py file.xlsx` (needs `openpyxl`) loads a
//!   file the way a third-party consumer does and dumps every sheet's cells (value + formula +
//!   number format) as JSON on stdout, so outputs can be diffed against the input or against a
//!   LibreOffice re-save (`soffice --headless --convert-to xlsx`).
//! * `crates/vg-xlsx/tests/conformance/validate_xsd.sh file.xlsx <schema-dir>` unzips a package and
//!   validates each part with `xmllint --schema` against the ECMA-376 transitional XSDs
//!   (`sml.xsd`, `opc-contentTypes.xsd`, `opc-relationships.xsd`, ...), which the maintainer's
//!   conformance workflow downloads; it exits non-zero on the first invalid part.
use std::path::{Path, PathBuf};
use vg_core::{Cancel, DateSystem, DefinedName, ListObject, Result, SheetFeed, StyleSheet};

mod anchored;
mod book;
mod budget;
mod chart;
mod chart_model;
mod chart_patch;
mod color;
mod datefmt;
mod external;
mod keep;
mod layout;
mod lines;
mod opc;
mod pivot;
mod pivot_carry;
mod pivot_spec;
mod pivot_write;
mod reader;
mod rich;
mod scan;
mod shapes;
mod sheet;
mod shift;
mod sst;
mod store;
mod tables;
mod util;
mod writer;
mod x14;
mod xlpm;
mod xmltree;
mod zipout;

pub use budget::BudgetStop;
pub use chart::{FileChart, SheetChart};
pub use external::{write_link, KeptExternalLink};
pub use keep::{
    AxisRemap, FormulaEdit, KeptComments, KeptHyperlink, KeptParts, KeptSheet, KeptValidation, Rect,
};
pub use layout::KeptLayout;
pub use pivot::{FilePivot, FilePivotCache, SheetPivot};
pub use pivot_carry::PivotCarry;
pub use reader::{list_sheets, open_workbook, open_workbook_bytes, XlsxBook};
pub use shapes::KeptDrawing;
pub use sheet::XlsxSheet;
pub use writer::{
    sanitize_sheet_name, write_workbook_report, written_sheet_names, TableFeed, WriteReport,
};
pub use x14::KeptExtFormat;

/// A formula as files store it: functions newer than Excel 2007 and LET/LAMBDA parameters get the
/// prefixes (`_xlfn.`, `_xlfn._xlws.`, `_xlpm.`) that parsing and printing a formula takes off.
/// Prefixes that are there already stay.
pub fn file_formula(text: &str) -> String {
    shift::restore_xlfn(text)
}

/// Whether two ranges share a cell.
pub(crate) fn tables_overlap(a: vg_core::CellRange, b: vg_core::CellRange) -> bool {
    a.r0 <= b.r1 && b.r0 <= a.r1 && a.c0 <= b.c1 && b.c0 <= a.c1
}

/// Default value of [`ReadOptions::memory_budget`]: 2 GiB.
///
/// A fixed value rather than a share of physical RAM: it behaves the same on every machine and
/// in CI, needs no platform-specific (unsafe/FFI) RAM query, and is far above what real
/// workbooks need (the perf budget's 1,048,576 x 20 numeric sheet takes ~170 MB, so 2 GiB holds
/// roughly 100-250 M populated cells) while leaving room on an 8 GB machine for the rest of the
/// app (edit overlays, sort files, formula engine).
pub const DEFAULT_MEMORY_BUDGET: usize = 2 << 30;

/// Options for [`open_workbook`] / [`open_workbook_bytes`]. Construct with
/// `ReadOptions { field: .., ..Default::default() }`; new fields are added with defaults.
#[derive(Clone, Debug)]
pub struct ReadOptions {
    /// Refuse (CoreError::Unsupported) workbooks with more populated cells than this.
    pub max_cells: Option<u64>,
    /// Where to spill cold column chunks; None = std::env::temp_dir().
    /// Reserved: spilling is not implemented yet (the store is in memory, ~8-16 B per cell).
    pub spill_dir: Option<PathBuf>,
    /// Cap, in bytes, on what one workbook's loaded data may hold in memory across ALL its
    /// sheets: the shared string pool and shared-string table plus every sheet's cell store
    /// (cells, style runs, formula side tables). Default `Some(`[`DEFAULT_MEMORY_BUDGET`]`)`
    /// (2 GiB); `None` = unlimited.
    ///
    /// A truncated sheet keeps `info().rows_exact == false` for good, but reports
    /// `info().done == true` once its load has ended, so consumers that wait for `done` (rather
    /// than for `rows_exact`) never wait forever; [`XlsxSheet::truncated`] says why it stopped.
    ///
    /// Unlike `max_cells` this is not an error: when a sheet's next rows do not fit, that sheet
    /// stops loading cleanly at a row boundary and keeps every row loaded so far. From then on
    /// the budget is exhausted for the whole workbook: other sheets that are still loading stop
    /// at their next batch, and sheets first opened later are not read (except parts under
    /// 2 KB, which are parsed so that an empty sheet is not reported as lost). A truncated
    /// sheet:
    /// * finishes normally: `wait_loaded()` is `Ok`, `load_error()` is `None`, `is_loaded()`
    ///   is true; [`XlsxSheet::truncated`] / [`XlsxBook::budget_exceeded`] return a
    ///   [`BudgetStop`];
    /// * keeps `info().rows_exact == false` for good (the file has more rows than the table
    ///   serves; `rows` is the number of rows actually loaded and no longer grows) and its
    ///   `info().progress` stays below 1.0 (the share of the sheet XML read);
    /// * is described in `XlsxBook::warnings()` ([`BudgetStop::message`]) and in
    ///   `dropped_on_save()`, so saving it never silently loses the unloaded rows.
    ///
    /// If a load fails with an error and the budget refuses the rows parsed before the error,
    /// the sheet reports both the error and a [`BudgetStop`]. If the budget stops reading
    /// sharedStrings.xml at open, a warning says so and no sheet rows are loaded.
    ///
    /// Accounting never costs an atomic per cell. Loaders add an estimate (32 bytes per cell
    /// plus formula texts) to a local counter and reserve it with one compare-and-swap every
    /// 256 KiB and when a batch (at most 2,048 rows / 65,536 cells) is committed; the store's
    /// exact growth then replaces the estimate. New strings are reserved before they are added
    /// whenever the pool's uncharged growth reaches 256 KiB. With several sheets loading at once,
    /// a reservation is judged against the others' unsettled (over-)estimates too, so the exact
    /// stop row can differ between runs by up to one batch. Slack: the cap can be exceeded by
    /// at most
    /// * per concurrently loading sheet, how much its batch being applied outgrows its estimate
    ///   (normally negative: dense cells cost 8 bytes; at worst one container capacity doubling
    ///   such as the formula map's), plus
    /// * under 256 KiB of not-yet-charged string-pool growth for the whole workbook, plus
    /// * memory that is not accounted at all: per loader, the parse buffers of the current cell
    ///   (its text, at most 16 MiB in a pathological file, normally bytes) and the XML/zip read
    ///   buffers (tens of KiB).
    ///
    /// The tests assert peak usage <= budget + 1 MiB with two loaders in parallel. Admission is
    /// conservative, so up to ~2 MiB of the budget may stay unused. The budget is per workbook
    /// and is released when it is dropped.
    pub memory_budget: Option<usize>,
    /// sharedStrings.xml parts up to this many (uncompressed) bytes are parsed before the open
    /// returns, so a corrupt one fails it and the memory budget's verdict is known to every
    /// sheet. Bigger parts are parsed on a background thread while the first rows load (a sheet
    /// waits for the strings it uses); then a corrupt part surfaces as a warning and as the load
    /// error of the sheets that need the missing strings. Default 4 MiB; tuning knob for tests.
    #[doc(hidden)]
    pub sst_inline_limit: u64,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            max_cells: None,
            spill_dir: None,
            memory_budget: Some(DEFAULT_MEMORY_BUDGET),
            sst_inline_limit: sst::DEFAULT_INLINE_LIMIT,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WriteOptions {
    /// Default true: Excel re-verifies all values on open.
    pub full_calc_on_load: bool,
    pub date_system: DateSystem,
    /// >1,048,576 rows: true = continue in "Name (2)", "Name (3)" sheets, false = Err(Unsupported).
    pub split_over_limit: bool,
    /// Rows per sheet, header row included ([`vg_core::MAX_ROWS_XLSX`], Excel's limit, for a
    /// real save). Smaller only in tests, so a split needs no million-row fixture.
    pub max_rows: u64,
    /// The sheet the file opens on (index into [`WriteBook::sheets`]); the first visible one
    /// when it is `None` or hidden.
    pub active: Option<usize>,
}

pub struct WriteBook<'a> {
    pub sheets: &'a [&'a dyn SheetFeed],
    pub styles: &'a StyleSheet,
    pub names: &'a [DefinedName],
    /// Excel tables to write; `ListObject::sheet` indexes `sheets`, rows count from the first
    /// row written for that feed (its `header()` row, if any). A table header cell is written
    /// as text (empty ones take the column's name) and the column names follow those texts,
    /// as Excel requires. Tables that do not fit the first part of their sheet, overlap an
    /// earlier one or repeat a name are left out with a warning.
    pub tables: &'a [ListObject],
    /// Comments and conditional formats of the opened file to carry over
    /// ([`XlsxBook::kept_parts`], filtered by the caller for sheets it changed structurally);
    /// indexed like `sheets`. `None` writes none. A sheet whose feed has a header row, and the
    /// continuation sheets of a split sheet, never get any, except charts
    /// ([`KeptSheet::charts`]): those are written on the first worksheet of every sheet, at
    /// the cells their models name (a caller writing a header row places them accordingly).
    pub keep: Option<&'a KeptParts>,
}

/// Streaming writer (constant memory). Writes `<out>.tmp` then renames. Output must open in Excel
/// without a repair prompt: schema-correct element order, sharedStrings, minimal deduplicated
/// styles.xml, `_xlfn.` prefixes restored, no calcChain.
pub fn write_workbook(
    out: &Path,
    book: &WriteBook<'_>,
    opts: &WriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<()> {
    write_workbook_report(out, book, opts, cancel, progress).map(|_| ())
}
