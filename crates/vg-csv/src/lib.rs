//! Memory-mapped, progressively indexed CSV/TSV reader + atomic streaming writer. Owned by WP1.
//! Opening never mangles data (no date/number conversion): cells are Raw::Text, typed lazily.
#![allow(unused_variables)]
use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use vg_core::{Cancel, Col, Eol, Notifier, Raw, Result, Row, SheetFeed, TableInfo, TableSource};

#[derive(Clone, Debug)]
pub struct CsvOptions {
    /// None = sniff among comma, semicolon, tab, pipe.
    pub delimiter: Option<u8>,
    pub quote: u8,
    /// None = heuristic.
    pub has_header: Option<bool>,
    /// "utf-8", "utf-16le", "utf-16be", "windows-1252", ... None = BOM/UTF-8 validate/Latin-1 fallback.
    pub encoding: Option<String>,
    /// 0 = rayon default (cores - 1).
    pub threads: usize,
}

impl Default for CsvOptions {
    fn default() -> Self {
        CsvOptions {
            delimiter: None,
            quote: b'"',
            has_header: None,
            encoding: None,
            threads: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Sniffed {
    pub delimiter: u8,
    pub has_header: bool,
    pub encoding: String,
    pub bom: bool,
    pub eol: Eol,
}

/// Heuristic sniff over the first ~64 KB.
pub fn sniff(head: &[u8]) -> Sniffed {
    todo!()
}

/// Record start offsets for a whole buffer, quote-aware (fuzz / bench / differential-test hook;
/// the real indexer is chunked + parallel).
pub fn index_records(buf: &[u8], quote: u8) -> Vec<u64> {
    todo!()
}

pub struct CsvTable {
    _private: (),
}

impl CsvTable {
    /// Returns after the header and first ~1 MB are parsed (milliseconds); the rest of the file is
    /// indexed on background threads, calling `notify.wake()` as `info().rows` grows.
    pub fn open(path: &Path, opts: CsvOptions, notify: Arc<dyn Notifier>) -> Result<Arc<CsvTable>> {
        todo!()
    }
    pub fn path(&self) -> &Path {
        todo!()
    }
    pub fn sniffed(&self) -> &Sniffed {
        todo!()
    }
    /// Blocks until indexing finished (tests/benchmarks).
    pub fn wait_indexed(&self) {
        todo!()
    }
}

impl TableSource for CsvTable {
    fn info(&self) -> TableInfo {
        todo!()
    }
    fn header(&self, col: Col) -> Cow<'_, str> {
        todo!()
    }
    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        todo!()
    }
    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        todo!()
    }
}

#[derive(Clone, Debug)]
pub struct CsvWriteOptions {
    pub delimiter: u8,
    /// UTF-8 BOM (Excel needs it to detect UTF-8).
    pub bom: bool,
    pub eol: Eol,
    /// Reserved: "as displayed" text is produced by the SheetFeed provider (vg-doc); the writer only serialises Raw cells.
    pub as_displayed: bool,
}

/// Streams `feed` to `<out>.tmp` then atomically renames over `out`. Quotes a field iff it contains
/// the delimiter, a quote, CR/LF, or leading/trailing space (Excel rules). Cells whose text starts
/// with = + - @ are written verbatim (CSV is data, not formulas).
pub fn write_csv(
    feed: &dyn SheetFeed,
    out: &Path,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<()> {
    todo!()
}
