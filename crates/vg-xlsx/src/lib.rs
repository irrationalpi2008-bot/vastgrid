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
mod datefmt;
mod opc;
mod reader;
mod sheet;
mod shift;
mod store;
mod util;
mod writer;

pub use reader::{list_sheets, open_workbook, open_workbook_bytes, XlsxBook};
pub use sheet::XlsxSheet;
pub use writer::{sanitize_sheet_name, write_workbook_report, TableFeed, WriteReport};

#[derive(Clone, Debug, Default)]
pub struct ReadOptions {
    /// Refuse (CoreError::Unsupported) workbooks with more populated cells than this.
    pub max_cells: Option<u64>,
    /// Where to spill cold column chunks; None = std::env::temp_dir().
    /// Reserved: spilling is not implemented yet (the store is in memory, ~8-16 B per cell).
    pub spill_dir: Option<PathBuf>,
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
