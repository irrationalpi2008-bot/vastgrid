//! Memory-mapped, progressively indexed CSV/TSV reader + atomic streaming writer. Owned by WP1.
//! Opening never mangles data (no date/number conversion): cells are Raw::Text, typed lazily.
//!
//! # Design
//!
//! * The file is memory-mapped read-only (`memmap2`) and shared between the indexer, readers
//!   and search. UTF-8 is read zero-copy (a BOM is skipped); UTF-16 and legacy code pages are
//!   transcoded once with `encoding_rs` into a temporary UTF-8 file that is mapped instead and
//!   deleted when the table is dropped.
//! * The index is sparse: one `u64` byte offset per [`CHECKPOINT_STRIDE`] records. A random row
//!   costs one checkpoint lookup plus at most 127 quote-aware record skips.
//! * Indexing is quote-correct and parallel without speculation: pass A counts quote bytes per
//!   chunk and prefix-XORs their parity into each chunk's entry state; pass B scans each chunk
//!   with that state (pure `memchr` when the chunk has no quote) and verifies every quote
//!   against the lenient canonical grammar (see `scan`). Disagreements (stray quotes) are
//!   re-scanned sequentially and reported through [`CsvTable::warnings`].
//! * [`CsvTable::open`] returns after the header and about the first 1 MB are indexed; the rest
//!   is indexed in the background while `info().rows` grows.
//!
//! # Safety of memory mapping
//!
//! The table maps the file. If another process truncates or rewrites the file while it is
//! open, reads can fault (SIGBUS on Unix, an access violation on Windows) or observe changed
//! bytes. This is inherent to mmap; callers that replace the file (vg-doc save) must drop every
//! `CsvTable` for that path first, which joins the indexer thread and unmaps the file
//! ([`CsvTable::path`] identifies it). On Windows the file is opened with the standard library's
//! sharing flags (read/write/delete sharing), but a mapped file still cannot be replaced.
use std::borrow::Cow;
use std::path::Path;
use vg_core::{Cancel, Eol, Result, SheetFeed};

mod scan;
mod search;
mod sniff;
mod table;
mod types;
mod write;

pub use table::{CsvTable, CHECKPOINT_STRIDE, DEFAULT_CHUNK};
pub use types::{classify, is_date, is_number};
pub use write::format_number;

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
    let head = &head[..head.len().min(sniff::SNIFF_BYTES)];
    let enc = match sniff::detect_encoding(head, None) {
        Ok(e) => e,
        Err(_) => {
            return Sniffed {
                delimiter: b',',
                has_header: false,
                encoding: "utf-8".into(),
                bom: false,
                eol: Eol::Lf,
            }
        }
    };
    let body = &head[enc.bom_len..];
    let decoded: Cow<'_, [u8]> = if enc.is_utf8() {
        Cow::Borrowed(body)
    } else {
        let (s, _) = enc.enc.decode_without_bom_handling(body);
        Cow::Owned(s.into_owned().into_bytes())
    };
    // A full-size sample is probably cut mid-record.
    let complete = head.len() < sniff::SNIFF_BYTES;
    let g = sniff::sniff_utf8(&decoded, b'"', None, None, complete);
    Sniffed {
        delimiter: g.delim,
        has_header: g.has_header,
        encoding: enc.name(),
        bom: enc.bom_len > 0,
        eol: g.eol,
    }
}

/// Record start offsets for a whole buffer, quote-aware (fuzz / bench / differential-test hook;
/// the real indexer is chunked + parallel).
///
/// The delimiter (needed to tell structural quotes from stray ones) is sniffed from the buffer.
/// Returns every record start, beginning with 0 for a non-empty buffer.
pub fn index_records(buf: &[u8], quote: u8) -> Vec<u64> {
    let delim = sniff::sniff_delimiter(&buf[..buf.len().min(sniff::SNIFF_BYTES)], quote, true);
    index_records_with(buf, delim, quote, DEFAULT_CHUNK)
}

/// [`index_records`] with an explicit delimiter and chunk size, run through the chunked
/// two-pass indexer on the calling thread (test hook).
#[doc(hidden)]
pub fn index_records_with(buf: &[u8], delim: u8, quote: u8, chunk: usize) -> Vec<u64> {
    let mut v = Vec::new();
    if buf.is_empty() || delim == quote || matches!(quote, b'\n' | b'\r') {
        if !buf.is_empty() {
            v.push(0);
        }
        return v;
    }
    v.push(0);
    let run = scan::IndexRun {
        buf,
        data_start: 0,
        d: scan::Dialect { delim, quote },
        chunk,
        batch: 4,
        pool: None,
        stop: buf.len(),
        eof: true,
        validate_utf8: false,
    };
    run.run(
        &mut scan::RunState::at(0),
        &mut |s| match s {
            scan::Starts::Rel(b, r) => v.extend(r.iter().map(|&x| b + x as u64)),
            scan::Starts::Abs(a) => v.extend_from_slice(a),
        },
        &mut |_| true,
    );
    v
}

/// Sequential reference for [`index_records_with`]: the canonical scanner alone (test hook).
#[doc(hidden)]
pub fn index_records_reference(buf: &[u8], delim: u8, quote: u8) -> Vec<u64> {
    scan::canonical_starts(buf, 0, scan::Dialect { delim, quote })
}

#[derive(Clone, Debug)]
pub struct CsvWriteOptions {
    /// Field separator; must not be `"`, CR or LF.
    pub delimiter: u8,
    /// UTF-8 BOM (Excel needs it to detect UTF-8). The writer only emits UTF-8.
    pub bom: bool,
    pub eol: Eol,
    /// Reserved: "as displayed" text is produced by the SheetFeed provider (vg-doc); the writer only serialises Raw cells.
    pub as_displayed: bool,
}

/// Streams `feed` to `<out>.tmp` then atomically renames over `out`. Quotes a field iff it contains
/// the delimiter, a quote, CR/LF, or leading/trailing space (Excel rules). Cells whose text starts
/// with = + - @ are written verbatim, without quotes or an apostrophe, as Excel does (CSV is
/// data, not formulas; formula-injection mitigation is not the writer's job).
///
/// Numbers use the shortest round-trip text ([`format_number`]), booleans `TRUE`/`FALSE`,
/// errors their `#...` text; formulas are ignored (the cached value is written). Rows are
/// written as wide as the feed yields them (ragged rows stay ragged).
///
/// The output is always UTF-8, with a BOM when [`CsvWriteOptions::bom`] is set: UTF-16 and
/// legacy code-page inputs are saved as UTF-8. Two cases are quoted beyond the Excel rule so
/// that [`CsvTable::open`] reads the file back exactly: a first field of the file that starts
/// with U+FEFF (it would be taken for a BOM), and a number / boolean / error whose text
/// contains an unusual delimiter (such as `-`, `.`, a digit or a letter).
///
/// Serialisation goes into ~1 MB buffers written by a helper thread, then the file is synced.
/// The caller must drop any [`CsvTable`] mapping `out` first (Windows cannot replace a mapped
/// file). On error or cancellation the temporary file is removed and `out` is untouched.
pub fn write_csv(
    feed: &dyn SheetFeed,
    out: &Path,
    opts: &CsvWriteOptions,
    cancel: &Cancel,
    progress: &dyn Fn(f32),
) -> Result<()> {
    write::write_csv(feed, out, opts, cancel, progress)
}

#[cfg(test)]
mod tests;
