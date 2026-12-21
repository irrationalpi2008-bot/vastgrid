//! XLSX (OOXML SpreadsheetML) reader and writer. Owned by WP2. Reader implements WorkbookSource.
#![allow(unused_variables)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vg_core::{
    Cancel, DateSystem, DefinedName, Notifier, Result, SheetFeed, SheetMeta, StyleSheet,
    TableSource, WorkbookProps, WorkbookSource,
};

#[derive(Clone, Debug, Default)]
pub struct ReadOptions {
    /// Refuse (CoreError::Unsupported) workbooks with more populated cells than this.
    pub max_cells: Option<u64>,
    /// Where to spill cold column chunks; None = std::env::temp_dir().
    pub spill_dir: Option<PathBuf>,
}

/// A loaded workbook: one columnar in-memory (optionally spilled) store per sheet.
pub struct XlsxBook {
    _private: (),
}

/// Cheap: reads [Content_Types].xml, workbook.xml and rels only (no sheet data).
pub fn list_sheets(path: &Path) -> Result<Vec<SheetMeta>> {
    todo!()
}

/// Streams the sheet XML once. Returns when the workbook structure and the first rows of sheet 0
/// are readable; the remaining rows keep loading in the background (`info().rows_exact` flips to
/// true, `notify.wake()` fires as rows grow).
pub fn open_workbook(
    path: &Path,
    opts: &ReadOptions,
    cancel: &Cancel,
    notify: Arc<dyn Notifier>,
) -> Result<XlsxBook> {
    todo!()
}

impl WorkbookSource for XlsxBook {
    fn sheets(&self) -> Vec<SheetMeta> {
        todo!()
    }
    fn sheet(&self, index: usize) -> Arc<dyn TableSource> {
        todo!()
    }
    fn styles(&self) -> Arc<StyleSheet> {
        todo!()
    }
    fn props(&self) -> WorkbookProps {
        todo!()
    }
    fn defined_names(&self) -> Vec<DefinedName> {
        todo!()
    }
    fn dropped_on_save(&self) -> Vec<String> {
        todo!()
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
    todo!()
}
