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
//! All sheets of a workbook share one memory budget ([`ReadOptions::memory_budget`], default
//! [`DEFAULT_MEMORY_BUDGET`] = 2 GiB) covering the string pool and every sheet store. Loaders
//! account per row batch (one compare-and-swap per batch, never an atomic per cell). When a batch
//! does not fit, its sheet stops at the previous row boundary and keeps the rows loaded so far;
//! the budget is then exhausted for the whole workbook (other loaders stop at their next batch,
//! sheets opened later load nothing). This is a truncation, not an error: `wait_loaded` is `Ok`,
//! but `info().rows_exact` stays false and progress stays below 1.0, a [`BudgetStop`] is
//! available from [`XlsxSheet::truncated`] / [`XlsxBook::budget_exceeded`], and the loss is
//! spelled out in [`XlsxBook::warnings`] and `dropped_on_save()`. `max_cells`, by contrast, is a
//! hard limit that fails with `CoreError::Unsupported`.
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
use vg_core::{Cancel, DateSystem, DefinedName, Result, SheetFeed, StyleSheet};

mod book;
mod budget;
mod datefmt;
mod opc;
mod reader;
mod sheet;
mod shift;
mod store;
mod util;
mod writer;

pub use budget::BudgetStop;
pub use reader::{list_sheets, open_workbook, open_workbook_bytes, XlsxBook};
pub use sheet::XlsxSheet;
pub use writer::{sanitize_sheet_name, write_workbook_report, TableFeed, WriteReport};

/// Default [`ReadOptions::memory_budget`]: 2 GiB.
///
/// A fixed value rather than a share of physical RAM: it behaves the same on every machine and
/// in CI, needs no platform-specific (unsafe/FFI) RAM query, and is far above what real
/// workbooks need (the perf budget's 1,048,576 x 20 numeric sheet takes ~170 MB, so 2 GiB holds
/// roughly 100-250 M populated cells) while leaving room on an 8 GB machine for the rest of the
/// app (edit overlays, sort files, formula engine). Callers that know better (a "load anyway"
/// action, a server with lots of RAM) set their own value or `None`.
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
    /// sheets: the shared string pool plus every sheet's cell store (cells, style runs, formula
    /// side tables). `None` = unlimited. Default [`DEFAULT_MEMORY_BUDGET`] (2 GiB).
    ///
    /// Unlike `max_cells` this is not an error: when the next row batch of a sheet does not fit,
    /// that sheet stops loading cleanly at a row boundary and keeps every row loaded so far.
    /// From then on the budget is exhausted for the whole workbook: other sheets that are still
    /// loading stop at their next batch, and sheets first opened later load no rows at all
    /// (a partial "first rows" window would exceed the cap the caller asked for). A truncated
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
    /// Accounting is per row batch (at most 2,048 rows / 65,536 cells), never per cell. A batch
    /// is admitted against an estimate of 32 bytes per cell plus its formula texts, then
    /// charged exactly. The cap can therefore be exceeded only by how much batches being applied
    /// at that moment outgrow their estimates (one batch per concurrently loading sheet; in
    /// practice well under 1 MiB, at worst one container capacity doubling such as the formula
    /// map's). The admission is conservative, so up to one batch's estimate (~2 MiB) of the
    /// budget may stay unused. The budget is per workbook and is released when it is dropped.
    pub memory_budget: Option<usize>,
}

impl Default for ReadOptions {
    fn default() -> Self {
        ReadOptions {
            max_cells: None,
            spill_dir: None,
            memory_budget: Some(DEFAULT_MEMORY_BUDGET),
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
}

pub struct WriteBook<'a> {
    pub sheets: &'a [&'a dyn SheetFeed],
    pub styles: &'a StyleSheet,
    pub names: &'a [DefinedName],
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
