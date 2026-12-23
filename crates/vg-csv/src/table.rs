//! `CsvTable`: memory-mapped CSV with a progressively published sparse record index.
use crate::scan::{
    decode_field, first_invalid_utf8, for_each_field, skip_record_from, Dialect, IndexRun,
    RunState, Starts,
};
use crate::sniff::{detect_encoding, sample_records, sniff_utf8, EncodingGuess, SNIFF_BYTES};
use crate::types::{classify, TypeAcc};
use crate::{CsvOptions, Sniffed};
use memmap2::Mmap;
use parking_lot::{Condvar, Mutex, RwLock};
use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vg_core::{
    col_name, Cancel, Col, ColType, CoreError, DateSystem, Notifier, Progress, Raw, Result, Row,
    RowAnchor, SearchQuery, TableInfo, TableSource,
};

/// Records per checkpoint in the sparse index.
pub const CHECKPOINT_STRIDE: u64 = 128;
/// Default parallel chunk size of the indexer.
pub const DEFAULT_CHUNK: usize = 8 << 20;
/// Bytes indexed synchronously inside `open`.
const HEAD_BYTES: usize = 1 << 20;
/// Rows sampled for `col_hint`.
const HINT_ROWS: u64 = 10_000;
/// Minimum interval between `Notifier::wake` calls from the indexer (about 30 Hz).
const WAKE_INTERVAL: Duration = Duration::from_millis(33);
/// Rows between cancellation checks in scans.
const CANCEL_EVERY: u64 = 1 << 16;
const MAX_WARNINGS: usize = 16;

/// Owns the bytes the table reads from.
enum Backing {
    Map(Mmap),
    /// Small transcoded files are kept in memory.
    Owned(Vec<u8>),
    Empty,
}

impl Backing {
    #[inline]
    fn bytes(&self) -> &[u8] {
        match self {
            Backing::Map(m) => m,
            Backing::Owned(v) => v,
            Backing::Empty => &[],
        }
    }
}

/// Continuation of a transcode started inside `open` (finished on the indexer thread).
struct Transcode {
    src: Backing,
    /// Offset in `src` where the not yet decoded input starts.
    from: usize,
    dec: encoding_rs::Decoder,
}

/// Deletes a transcoded temp file when dropped (after the map that views it).
struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The progressively published sparse index.
struct Index {
    /// `cps[k]` = byte offset of record `k * CHECKPOINT_STRIDE` (header record included).
    cps: RwLock<Vec<u64>>,
    /// Record starts known so far (published after the checkpoints they need).
    records: AtomicU64,
    /// Offset of the last known record start.
    last_start: AtomicU64,
    /// Bytes scanned so far.
    bytes: AtomicU64,
    done: Mutex<bool>,
    done_cv: Condvar,
    done_flag: AtomicBool,
    /// Indexing ended before the end of the file (transcode failure, stop): `done` without
    /// `rows_exact`, so callers never mistake the rows indexed so far for the whole file.
    incomplete: AtomicBool,
    warnings: Mutex<Vec<String>>,
    /// Stray quotes seen so far: some cell texts are not verbatim byte ranges.
    stray: AtomicBool,
    /// First invalid UTF-8 byte seen while indexing a file guessed to be UTF-8 (`u64::MAX` = none).
    bad_utf8: AtomicU64,
    /// A field longer than a cell holds was cut when read (set once, with its warning).
    cut_field: AtomicBool,
}

/// Longest text a cell holds, in UTF-16 units (Excel truncates longer CSV fields on import).
const MAX_FIELD_UNITS: usize = vg_core::MAX_CELL_CHARS;

/// `s` cut to at most [`MAX_FIELD_UNITS`] UTF-16 units, at a character boundary; None when it
/// fits. Strings of at most that many bytes cannot exceed it, so the common case is O(1).
fn clip_units(s: &str) -> Option<&str> {
    if s.len() <= MAX_FIELD_UNITS {
        return None;
    }
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > MAX_FIELD_UNITS {
            return Some(&s[..i]);
        }
    }
    None
}

impl Index {
    fn new() -> Self {
        Index {
            cps: RwLock::new(Vec::new()),
            records: AtomicU64::new(0),
            last_start: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            done_flag: AtomicBool::new(false),
            incomplete: AtomicBool::new(false),
            warnings: Mutex::new(Vec::new()),
            stray: AtomicBool::new(false),
            bad_utf8: AtomicU64::new(u64::MAX),
            cut_field: AtomicBool::new(false),
        }
    }
    /// Notes the first cut field (a warning for the user, once).
    fn note_cut(&self) {
        if !self.cut_field.swap(true, Ordering::AcqRel) {
            self.warn(format!(
                "text longer than {MAX_FIELD_UNITS} characters was cut to that length, as Excel \
                 does when it imports a CSV file"
            ));
        }
    }
    /// Records run-state facts readers need while indexing continues.
    fn note(&self, st: &RunState) {
        if st.stray_quotes > 0 {
            self.stray.store(true, Ordering::Release);
        }
        if let Some(b) = st.first_bad_utf8 {
            self.bad_utf8.fetch_min(b as u64, Ordering::AcqRel);
        }
    }
    /// Final warnings + done flag.
    fn finish_run(&self, st: &RunState) {
        self.note(st);
        if !st.completed {
            self.incomplete.store(true, Ordering::Release);
        }
        if st.completed {
            if st.stray_quotes > 0 {
                self.warn(format!(
                    "stray quote characters ({} region(s), first at byte {}); those records were parsed leniently",
                    st.stray_quotes,
                    st.first_stray.unwrap_or(0)
                ));
            }
            if st.unterminated_quote {
                self.warn("unterminated quoted field: the last field runs to end of file".into());
            }
            if let Some(b) = st.first_bad_utf8 {
                self.warn(format!(
                    "invalid UTF-8 at byte {b}: the file is probably in a legacy encoding \
                     (e.g. windows-1252); invalid bytes read as U+FFFD, reopen with \
                     CsvOptions::encoding to decode them"
                ));
            }
        }
        self.finish();
    }
    fn is_done(&self) -> bool {
        self.done_flag.load(Ordering::Acquire)
    }
    /// Done and every record of the file indexed.
    fn is_exact(&self) -> bool {
        self.is_done() && !self.incomplete.load(Ordering::Acquire)
    }
    /// Ends indexing early: the file holds more rows than were indexed.
    fn finish_incomplete(&self) {
        self.incomplete.store(true, Ordering::Release);
        self.finish();
    }
    fn finish(&self) {
        let mut d = self.done.lock();
        *d = true;
        self.done_flag.store(true, Ordering::Release);
        self.done_cv.notify_all();
    }
    fn warn(&self, w: String) {
        let mut ws = self.warnings.lock();
        if ws.len() < MAX_WARNINGS {
            ws.push(w);
        }
    }
}

/// Accumulates record starts on the indexing thread and publishes them in batches.
struct Builder<'a> {
    idx: &'a Index,
    count: u64,
    last: u64,
    pending: Vec<u64>,
}

impl<'a> Builder<'a> {
    fn new(idx: &'a Index) -> Self {
        Builder {
            idx,
            count: idx.records.load(Ordering::Relaxed),
            last: idx.last_start.load(Ordering::Relaxed),
            pending: Vec::new(),
        }
    }
    #[inline]
    fn push(&mut self, start: u64) {
        if self.count % CHECKPOINT_STRIDE == 0 {
            self.pending.push(start);
        }
        self.count += 1;
        self.last = start;
    }
    fn push_starts(&mut self, s: Starts<'_>) {
        match s {
            Starts::Abs(a) => a.iter().for_each(|&x| self.push(x)),
            Starts::Rel(base, rel) => {
                // Only every STRIDE-th start becomes a checkpoint: jump straight to them.
                let len = rel.len() as u64;
                let first =
                    (CHECKPOINT_STRIDE - self.count % CHECKPOINT_STRIDE) % CHECKPOINT_STRIDE;
                let mut i = first;
                while i < len {
                    self.pending.push(base + rel[i as usize] as u64);
                    i += CHECKPOINT_STRIDE;
                }
                if let Some(&l) = rel.last() {
                    self.last = base + l as u64;
                }
                self.count += len;
            }
        }
    }
    fn publish(&mut self, bytes: u64) {
        if !self.pending.is_empty() {
            self.idx.cps.write().extend_from_slice(&self.pending);
            self.pending.clear();
        }
        self.idx.last_start.store(self.last, Ordering::Release);
        self.idx.records.store(self.count, Ordering::Release);
        self.idx.bytes.store(bytes, Ordering::Release);
    }
}

pub(crate) struct Inner {
    // Field order matters: the map must drop before the temp file guard deletes its file.
    /// All the UTF-8 data. Set at open, or by the indexer thread once a background transcode
    /// finished; never replaced, so slices borrowed from it stay valid.
    full: OnceLock<Backing>,
    temp: OnceLock<TempGuard>,
    /// Transcoded head of a non-UTF-8 file, read until `full` is set (a prefix of it).
    head: Vec<u8>,
    /// Records readable from `head` alone (the last head record may be cut).
    head_visible: u64,
    /// Input bytes (after any BOM) and the share already transcoded, for progress/estimates.
    src_len: u64,
    head_in: u64,
    transcoded_in: AtomicU64,
    /// UTF-8 was guessed from samples: validate while indexing.
    validate_utf8: bool,
    path: PathBuf,
    name: String,
    sniffed: Sniffed,
    pub(crate) d: Dialect,
    pub(crate) data_start: usize,
    pub(crate) h: u64,
    /// Header texts; unset only while a header cut by the transcoded head waits for the full
    /// data.
    header: OnceLock<Vec<String>>,
    cols: AtomicU32,
    /// Most common field count in the head sample (resync heuristic).
    schema_cols: u32,
    idx: Index,
    stop: AtomicBool,
    hints: Mutex<Option<Vec<ColType>>>,
}

/// A memory-mapped CSV/TSV file implementing [`TableSource`]. See the crate docs for the safety
/// notes on memory mapping.
pub struct CsvTable {
    pub(crate) inner: Arc<Inner>,
    bg: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for CsvTable {
    fn drop(&mut self) {
        // Stop the indexer and wait for it so the map (and any temp file) is released when the
        // table is dropped, which vg-doc relies on before replacing the file.
        self.inner.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.bg.lock().take() {
            let _ = h.join();
        }
    }
}

/// Directory for transcoded copies: `VASTGRID_TMPDIR`, else (Linux) the disk-backed
/// `$XDG_CACHE_HOME/vastgrid` or `~/.cache/vastgrid` because `/tmp` is often a RAM-backed
/// tmpfs, else the system temp directory.
pub(crate) fn transcode_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("VASTGRID_TMPDIR") {
        return d.into();
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
        if let Some(b) = base {
            let d = b.join("vastgrid");
            if std::fs::create_dir_all(&d).is_ok() {
                return d;
            }
        }
    }
    std::env::temp_dir()
}

fn temp_path() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    transcode_dir().join(format!(
        "vastgrid-{}-{}-{}.utf8.csv",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Decodes `src` with `dec` (state carries across calls) in 1 MB steps, handing UTF-8 output
/// to `sink`. `step(consumed)` returns false to stop early. Returns false if stopped.
fn decode_stream(
    dec: &mut encoding_rs::Decoder,
    src: &[u8],
    last: bool,
    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    step: &mut dyn FnMut(usize) -> bool,
) -> std::io::Result<bool> {
    let mut out = vec![0u8; 4 << 20];
    let mut pos = 0;
    loop {
        let end = (pos + (1 << 20)).min(src.len());
        let fin = last && end == src.len();
        let mut chunk = &src[pos..end];
        loop {
            let (res, read, written, _) = dec.decode_to_utf8(chunk, &mut out, fin);
            sink(&out[..written])?;
            chunk = &chunk[read..];
            if res == encoding_rs::CoderResult::InputEmpty {
                break;
            }
        }
        pos = end;
        if pos == src.len() {
            return Ok(true);
        }
        if !step(pos) {
            return Ok(false);
        }
    }
}

/// Finishes a transcode on the indexer thread: head + rest into a temp file, then maps it.
/// `Ok(None)` = stopped because the table was dropped.
fn transcode_rest(
    inner: &Inner,
    mut t: Transcode,
) -> std::io::Result<Option<(Backing, TempGuard)>> {
    let path = temp_path();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let guard = TempGuard(path);
    let mut w = std::io::BufWriter::with_capacity(1 << 20, &file);
    w.write_all(&inner.head)?;
    let src = &t.src.bytes()[t.from..];
    let base = inner.head_in;
    let complete = decode_stream(
        &mut t.dec,
        src,
        true,
        &mut |b| w.write_all(b),
        &mut |done| {
            inner
                .transcoded_in
                .store(base + done as u64, Ordering::Release);
            !inner.stop.load(Ordering::Relaxed)
        },
    )?;
    if !complete {
        return Ok(None);
    }
    w.flush()?;
    drop(w);
    inner.transcoded_in.store(inner.src_len, Ordering::Release);
    Ok(Some((map_file(&file)?, guard)))
}

/// UTF-8 check of samples from the middle and the end of the file (the head is checked by
/// the sniffer), so a legacy-encoded file with an ASCII head is still recognised.
fn utf8_samples_ok(raw: &[u8]) -> bool {
    let n = raw.len();
    if n <= SNIFF_BYTES {
        return true;
    }
    [n / 2, n.saturating_sub(SNIFF_BYTES)].iter().all(|&a| {
        let b = (a + SNIFF_BYTES).min(n);
        first_invalid_utf8(&raw[a..b]).is_none()
    })
}

fn map_file(file: &File) -> std::io::Result<Backing> {
    if file.metadata()?.len() == 0 {
        return Ok(Backing::Empty);
    }
    // SAFETY: the map is read-only. Another process truncating or rewriting the file while it
    // is mapped can fault (SIGBUS) or change bytes under us; this is documented on `CsvTable`.
    let m = unsafe { Mmap::map(file)? };
    Ok(Backing::Map(m))
}

fn valid_byte(b: u8) -> bool {
    b != b'\n' && b != b'\r'
}

/// Converts raw field bytes into a cell: empty = Raw::Empty, else UTF-8 text (lossy repair).
#[inline]
fn to_raw<'b>(raw: &'b [u8], quote: u8, idx: &Index) -> Raw<'b> {
    match to_raw_uncut(raw, quote) {
        Raw::Text(Cow::Borrowed(s)) => match clip_units(s) {
            Some(cut) => {
                idx.note_cut();
                Raw::Text(Cow::Borrowed(cut))
            }
            None => Raw::Text(Cow::Borrowed(s)),
        },
        Raw::Text(Cow::Owned(mut s)) => {
            if let Some(n) = clip_units(&s).map(str::len) {
                idx.note_cut();
                s.truncate(n);
            }
            Raw::Text(Cow::Owned(s))
        }
        other => other,
    }
}

fn to_raw_uncut(raw: &[u8], quote: u8) -> Raw<'_> {
    if raw.is_empty() {
        return Raw::Empty;
    }
    match decode_field(raw, quote) {
        Cow::Borrowed(b) => {
            if b.is_empty() {
                Raw::Empty
            } else {
                match simdutf8::basic::from_utf8(b) {
                    Ok(s) => Raw::Text(Cow::Borrowed(s)),
                    Err(_) => Raw::Text(Cow::Owned(String::from_utf8_lossy(b).into_owned())),
                }
            }
        }
        Cow::Owned(v) => {
            if v.is_empty() {
                Raw::Empty
            } else {
                match String::from_utf8(v) {
                    Ok(s) => Raw::Text(Cow::Owned(s)),
                    Err(e) => Raw::Text(Cow::Owned(
                        String::from_utf8_lossy(e.as_bytes()).into_owned(),
                    )),
                }
            }
        }
    }
}

impl CsvTable {
    fn open_impl(
        path: &Path,
        opts: CsvOptions,
        notify: Arc<dyn Notifier>,
        chunk: usize,
        head_bytes: usize,
    ) -> Result<Arc<CsvTable>> {
        let q = opts.quote;
        if !valid_byte(q) {
            return Err(CoreError::Unsupported("quote must not be CR or LF".into()));
        }
        if let Some(dl) = opts.delimiter {
            if !valid_byte(dl) || dl == q {
                return Err(CoreError::Unsupported(
                    "delimiter must differ from the quote and from CR/LF".into(),
                ));
            }
        }
        let file = File::open(path)?;
        let src = map_file(&file)?;
        let raw = src.bytes();
        let mut enc = detect_encoding(&raw[..raw.len().min(SNIFF_BYTES)], opts.encoding.as_deref())
            .map_err(CoreError::Unsupported)?;
        // Guessed (not BOM, not forced) UTF-8 is also checked further into the file.
        let guessed = opts.encoding.is_none() && enc.bom_len == 0;
        if guessed && enc.is_utf8() && !utf8_samples_ok(raw) {
            enc = EncodingGuess {
                enc: encoding_rs::WINDOWS_1252,
                bom_len: 0,
            };
        }
        let bom = enc.bom_len > 0;
        let body_len = raw.len() - enc.bom_len;
        let head_in = head_bytes.max(1);
        let mut head = Vec::new();
        let mut transcode = None;
        let (full, data_start, head_mode) = if enc.is_utf8() {
            (Some(src), enc.bom_len, false)
        } else if body_len <= head_in {
            // Small file: transcode it all, in memory.
            let mut out = Vec::with_capacity(body_len * 3 / 2);
            let mut dec = enc.enc.new_decoder_without_bom_handling();
            decode_stream(
                &mut dec,
                &raw[enc.bom_len..],
                true,
                &mut |b| {
                    out.extend_from_slice(b);
                    Ok(())
                },
                &mut |_| true,
            )?;
            let b = if out.is_empty() {
                Backing::Empty
            } else {
                Backing::Owned(out)
            };
            (Some(b), 0, false)
        } else {
            // Large file: transcode ~head_bytes of input now, the rest on the indexer thread.
            let mut dec = enc.enc.new_decoder_without_bom_handling();
            let from = enc.bom_len + head_in;
            decode_stream(
                &mut dec,
                &raw[enc.bom_len..from],
                false,
                &mut |b| {
                    head.extend_from_slice(b);
                    Ok(())
                },
                &mut |_| true,
            )?;
            transcode = Some(Transcode { src, from, dec });
            (None, 0, true)
        };
        let full_cell = OnceLock::new();
        if let Some(f) = full {
            let _ = full_cell.set(f);
        }
        let buf: &[u8] = full_cell.get().map_or(&head[..], Backing::bytes);
        let head_end = buf.len().min(data_start + SNIFF_BYTES);
        let complete = head_end == buf.len() && !head_mode;
        let dg = sniff_utf8(
            &buf[data_start..head_end],
            q,
            opts.delimiter,
            opts.has_header,
            complete,
        );
        let d = Dialect {
            delim: dg.delim,
            quote: q,
        };
        let sniffed = Sniffed {
            delimiter: dg.delim,
            has_header: dg.has_header,
            encoding: enc.name(),
            bom,
            eol: dg.eol,
        };
        let h = dg.has_header as u64;

        // Synchronous head scan: the same two-pass indexer, one chunk of ~head_bytes.
        let idx = Index::new();
        let n = buf.len();
        let mut st = RunState::at(data_start);
        {
            let mut b = Builder::new(&idx);
            // In head mode the full data is never empty (non-empty input always decodes to
            // some UTF-8), even when the transcoded head still is.
            if data_start < n || head_mode {
                b.push(data_start as u64);
            }
            let run = IndexRun {
                buf,
                data_start,
                d,
                chunk: if head_mode {
                    n.max(1)
                } else {
                    head_bytes.max(1)
                },
                batch: 1,
                pool: None,
                // In head mode keep one byte of look-ahead for the quote checks.
                stop: if head_mode { n.saturating_sub(1) } else { n },
                eof: !head_mode,
                validate_utf8: guessed && enc.is_utf8(),
            };
            run.run(&mut st, &mut |s| b.push_starts(s), &mut |_| false);
            idx.note(&st);
            b.publish(if st.completed { n } else { st.pos } as u64);
        }
        let head_visible = if head_mode {
            idx.records.load(Ordering::Relaxed).saturating_sub(1)
        } else {
            u64::MAX
        };

        // Header text, and column width from field counts of a head sample (no allocation).
        // In head mode a header record that reaches the end of the transcoded head may be cut:
        // it is then read once the whole file is available (see `Inner::complete_header`).
        let header = OnceLock::new();
        if !dg.has_header {
            let _ = header.set(Vec::new());
        } else if !head_mode || record_terminated(buf, data_start, d) {
            let _ = header.set(header_record(buf, data_start, d));
        }
        let sample_end = n.min(data_start + HEAD_BYTES);
        let mut counts: Vec<u32> = Vec::new();
        let mut p = data_start;
        while p < sample_end && counts.len() < HINT_ROWS as usize {
            let (next, nf) = for_each_field(buf, p, d, |_, _| true);
            counts.push(nf);
            p = next;
        }
        let width = counts.iter().copied().max().unwrap_or(0);
        counts.sort_unstable();
        let schema_cols = counts.get(counts.len() / 2).copied().unwrap_or(width);

        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Sheet1".into());
        let finished = st.completed;
        let inner = Arc::new(Inner {
            full: full_cell,
            temp: OnceLock::new(),
            head,
            head_visible,
            src_len: body_len as u64,
            head_in: if head_mode {
                head_in as u64
            } else {
                body_len as u64
            },
            transcoded_in: AtomicU64::new(if head_mode {
                head_in as u64
            } else {
                body_len as u64
            }),
            validate_utf8: guessed && enc.is_utf8(),
            path: path.to_path_buf(),
            name,
            sniffed,
            d,
            data_start,
            h,
            header,
            cols: AtomicU32::new(width),
            schema_cols,
            idx,
            stop: AtomicBool::new(false),
            hints: Mutex::new(None),
        });
        if finished {
            inner.idx.finish_run(&st);
            return Ok(Arc::new(CsvTable {
                inner,
                bg: Mutex::new(None),
            }));
        }
        let bg_inner = inner.clone();
        let threads = if opts.threads == 0 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .saturating_sub(1)
                .max(1)
        } else {
            opts.threads
        };
        let handle = std::thread::Builder::new()
            .name("vg-csv-index".into())
            .spawn(move || background_index(bg_inner, st, chunk, threads, notify, transcode))?;
        Ok(Arc::new(CsvTable {
            inner,
            bg: Mutex::new(Some(handle)),
        }))
    }

    /// Returns after the header and first ~1 MB are parsed (milliseconds); the rest of the file is
    /// indexed on background threads, calling `notify.wake()` as `info().rows` grows.
    ///
    /// Non-UTF-8 input is first transcoded to a temporary UTF-8 file, which takes time
    /// proportional to the file size. Only the head is transcoded inside `open`: if the header
    /// record does not fit in it, `header()` returns column letters until the rest is
    /// transcoded and then, once, the real names (announced by a `notify.wake()`). `info().cols`
    /// never shrinks; it may grow at that point and as wider rows are read.
    pub fn open(path: &Path, opts: CsvOptions, notify: Arc<dyn Notifier>) -> Result<Arc<CsvTable>> {
        Self::open_impl(path, opts, notify, DEFAULT_CHUNK, HEAD_BYTES)
    }

    /// [`CsvTable::open`] with an explicit indexer chunk size; the synchronous head scan is
    /// limited to `chunk` bytes as well, so tiny chunks exercise every boundary case.
    #[doc(hidden)]
    pub fn open_with_chunk(
        path: &Path,
        opts: CsvOptions,
        notify: Arc<dyn Notifier>,
        chunk: usize,
    ) -> Result<Arc<CsvTable>> {
        Self::open_impl(path, opts, notify, chunk, chunk.min(HEAD_BYTES))
    }

    /// Path of the opened file (the original, not a transcoded temp copy).
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn sniffed(&self) -> &Sniffed {
        &self.inner.sniffed
    }

    /// Blocks until indexing finished (tests/benchmarks).
    pub fn wait_indexed(&self) {
        let idx = &self.inner.idx;
        let mut d = idx.done.lock();
        while !*d {
            idx.done_cv.wait(&mut d);
        }
    }

    /// Non-fatal parse warnings (stray quotes parsed leniently, unterminated quote at EOF).
    /// Complete once indexing finished.
    pub fn warnings(&self) -> Vec<String> {
        self.inner.idx.warnings.lock().clone()
    }

    /// First byte (in the UTF-8 data) that is not valid UTF-8, found while indexing a file whose
    /// encoding was guessed as UTF-8 from samples. Such bytes read as U+FFFD; the app can offer
    /// to reopen the file with [`CsvOptions::encoding`]. A warning is recorded as well.
    pub fn invalid_utf8_at(&self) -> Option<u64> {
        match self.inner.idx.bad_utf8.load(Ordering::Acquire) {
            u64::MAX => None,
            b => Some(b),
        }
    }

    /// Path of the transcoded UTF-8 copy of a large non-UTF-8 file, once it exists (test hook).
    #[doc(hidden)]
    pub fn transcoded_path(&self) -> Option<PathBuf> {
        self.inner.temp.get().map(|g| g.0.clone())
    }

    /// Estimated total data rows while indexing (from the average record length of the indexed
    /// prefix); equals `info().rows` once indexing finished.
    pub fn estimated_rows(&self) -> u64 {
        self.inner.estimated_rows()
    }

    /// Length in bytes of the UTF-8 data being read (the transcoded copy for non-UTF-8 input),
    /// BOM included.
    pub fn byte_len(&self) -> u64 {
        self.inner.total_bytes()
    }
}

fn background_index(
    inner: Arc<Inner>,
    mut st: RunState,
    chunk: usize,
    threads: usize,
    notify: Arc<dyn Notifier>,
    transcode: Option<Transcode>,
) {
    if let Some(t) = transcode {
        match transcode_rest(&inner, t) {
            Ok(Some((backing, guard))) => {
                let _ = inner.temp.set(guard);
                let _ = inner.full.set(backing);
                inner.complete_header();
                notify.wake();
            }
            Ok(None) => {
                // Stopped because the table is being dropped: the only case in which a header
                // deferred by `open` (cut by the transcoded head) is never filled in.
                inner.idx.finish();
                return;
            }
            Err(e) => {
                inner.idx.warn(format!(
                    "could not transcode to UTF-8 in {}: {e}; only the first rows are available",
                    transcode_dir().display()
                ));
                inner.complete_header();
                inner.idx.finish_incomplete();
                notify.wake();
                return;
            }
        }
    }
    // Workers are spawned with joinable handles: dropping a rayon pool only signals its threads,
    // so they are joined below to be fully gone (TLS torn down) before indexing reports done.
    let workers = Mutex::new(Vec::new());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("vg-csv-{i}"))
        .spawn_handler(|t| {
            let mut b = std::thread::Builder::new();
            if let Some(name) = t.name() {
                b = b.name(name.to_owned());
            }
            if let Some(size) = t.stack_size() {
                b = b.stack_size(size);
            }
            workers.lock().push(b.spawn(|| t.run())?);
            Ok(())
        })
        .build()
        .ok();
    let buf = inner.buf();
    let run = IndexRun {
        buf,
        data_start: inner.data_start,
        d: inner.d,
        chunk,
        batch: (threads * 2).max(2),
        pool: pool.as_ref(),
        stop: buf.len(),
        eof: true,
        validate_utf8: inner.validate_utf8,
    };
    let b = std::cell::RefCell::new(Builder::new(&inner.idx));
    let mut last_wake = Instant::now();
    run.run(&mut st, &mut |s| b.borrow_mut().push_starts(s), &mut |st| {
        // Facts first, then the bytes they cover (searchers read in the opposite order).
        inner.idx.note(st);
        b.borrow_mut().publish(st.pos as u64);
        if last_wake.elapsed() >= WAKE_INTERVAL {
            last_wake = Instant::now();
            notify.wake();
        }
        !inner.stop.load(Ordering::Relaxed)
    });
    drop(pool);
    for w in workers.into_inner() {
        let _ = w.join();
    }
    if st.completed {
        b.borrow_mut().publish(buf.len() as u64);
    }
    inner.idx.finish_run(&st);
    notify.wake();
}

/// Does the record starting at `start` end with a line break inside `buf` (even as its last
/// byte)? A record that runs to the end of `buf` unterminated may continue beyond it.
fn record_terminated(buf: &[u8], start: usize, d: Dialect) -> bool {
    let base = buf.as_ptr() as usize;
    let mut last_end = buf.len();
    let (next, _) = for_each_field(buf, start, d, |_, raw| {
        last_end = raw.as_ptr() as usize - base + raw.len();
        true
    });
    // The last field stops before its terminator; unterminated it runs to the end.
    next < buf.len() || last_end < buf.len()
}

/// Decoded fields of the header record starting at `start`.
fn header_record(buf: &[u8], start: usize, d: Dialect) -> Vec<String> {
    sample_records(&buf[start..], d, 1, true)
        .pop()
        .unwrap_or_default()
}

impl Inner {
    /// Reads a header that was cut by the transcoded head, once the full data is available
    /// (or, if transcoding failed, the part of it in the head).
    fn complete_header(&self) {
        if self.header.get().is_none() {
            let h = header_record(self.buf(), self.data_start, self.d);
            // The head sample that set the initial width saw only part of this record.
            self.widen(h.len() as u32);
            let _ = self.header.set(h);
        }
    }

    /// The readable UTF-8 bytes: the whole file, or only the transcoded head while a
    /// background transcode runs. Call [`Inner::records`] (or `data_rows`) *before* this: a
    /// record count taken while only the head existed is always valid for either buffer.
    #[inline]
    pub(crate) fn buf(&self) -> &[u8] {
        self.full.get().map_or(&self.head[..], Backing::bytes)
    }

    /// Records readable so far (header record included).
    #[inline]
    pub(crate) fn records(&self) -> u64 {
        if self.full.get().is_some() {
            self.idx.records.load(Ordering::Acquire)
        } else {
            self.idx
                .records
                .load(Ordering::Acquire)
                .min(self.head_visible)
        }
    }

    /// Estimated length of the UTF-8 data (exact once it is all available).
    fn total_bytes(&self) -> u64 {
        match self.full.get() {
            Some(b) => b.bytes().len() as u64,
            None => {
                (self.head.len() as f64 * self.src_len as f64 / self.head_in.max(1) as f64) as u64
            }
        }
    }

    /// Search bound: (indexing finished, end offset of the records that are safe to search).
    /// Records starting before the bound are complete and published.
    pub(crate) fn search_bound(&self) -> (bool, usize) {
        let done = self.idx.is_done();
        let last = self.idx.last_start.load(Ordering::Acquire) as usize;
        match self.full.get() {
            Some(b) if done => (true, b.bytes().len()),
            _ if done => (true, last.min(self.head.len())),
            Some(_) => (false, last),
            None => (false, last.min(self.head.len())),
        }
    }

    /// Background progress: transcoding (if any) then indexing, as a fraction in millionths.
    fn progress(&self, done: bool) -> Progress {
        const SCALE: u64 = 1_000_000;
        if done {
            return Progress {
                done: SCALE,
                total: SCALE,
            };
        }
        let total = self.total_bytes().max(1) as f64;
        let indexed = if self.full.get().is_some() {
            (self.idx.bytes.load(Ordering::Acquire) as f64 / total).min(1.0)
        } else {
            0.0
        };
        let f = if self.head_in < self.src_len {
            let t = self.transcoded_in.load(Ordering::Acquire) as f64 / self.src_len as f64;
            0.5 * t.min(1.0) + 0.5 * indexed
        } else {
            indexed
        };
        Progress {
            done: (f * SCALE as f64) as u64,
            total: SCALE,
        }
    }

    #[inline]
    pub(crate) fn data_rows(&self) -> u64 {
        self.records().saturating_sub(self.h)
    }

    fn estimated_rows(&self) -> u64 {
        let known = self.data_rows();
        if self.idx.is_done() {
            return known;
        }
        let recs = self.records();
        let bytes = self.idx.bytes.load(Ordering::Acquire) as f64 - self.data_start as f64;
        if recs == 0 || bytes <= 0.0 {
            return known;
        }
        let avg = bytes / recs as f64;
        let total = self.total_bytes().saturating_sub(self.data_start as u64) as f64 / avg;
        (total as u64).saturating_sub(self.h).max(known)
    }

    /// Average record length of the indexed prefix.
    fn avg_len(&self) -> f64 {
        let recs = self.records().max(1);
        let bytes = self.idx.bytes.load(Ordering::Acquire) as f64 - self.data_start as f64;
        (bytes / recs as f64).max(1.0)
    }

    /// True once a stray quote was seen in the indexed part (cell text may then differ from
    /// any byte range of the file).
    pub(crate) fn has_stray_quotes(&self) -> bool {
        self.idx.stray.load(Ordering::Acquire)
    }

    /// Byte offset of record `rec` (must be `< records()`).
    #[inline]
    pub(crate) fn seek(&self, rec: u64) -> usize {
        let cp = {
            let cps = self.idx.cps.read();
            cps[(rec / CHECKPOINT_STRIDE) as usize] as usize
        };
        let buf = self.buf();
        let mut p = cp;
        for _ in 0..rec % CHECKPOINT_STRIDE {
            p = skip_record_from(buf, p, self.d);
        }
        p
    }

    /// (record index, start offset) of the first record starting at or after `b`, using only
    /// the published index. `None` if `b` lies beyond the last known record start.
    pub(crate) fn record_at_or_after(&self, b: u64) -> Option<(u64, usize)> {
        let recs = self.records();
        if recs == 0 {
            return None;
        }
        let last = self.idx.last_start.load(Ordering::Acquire);
        if b > last {
            return None;
        }
        let (k, cp) = {
            let cps = self.idx.cps.read();
            let k = cps.partition_point(|&c| c <= b).saturating_sub(1);
            (k as u64, cps[k] as usize)
        };
        let buf = self.buf();
        let mut rec = k * CHECKPOINT_STRIDE;
        let mut p = cp;
        while (p as u64) < b && rec + 1 < recs {
            p = skip_record_from(buf, p, self.d);
            rec += 1;
        }
        Some((rec, p))
    }

    /// (record index, start offset) of the record containing byte `b` (`b` within the known
    /// prefix).
    pub(crate) fn record_containing(&self, b: u64) -> Option<(u64, usize)> {
        let recs = self.records();
        if recs == 0 {
            return None;
        }
        let (k, cp) = {
            let cps = self.idx.cps.read();
            let k = cps.partition_point(|&c| c <= b).checked_sub(1)?;
            (k as u64, cps[k] as usize)
        };
        let buf = self.buf();
        let mut rec = k * CHECKPOINT_STRIDE;
        let mut p = cp;
        while rec + 1 < recs {
            let nx = skip_record_from(buf, p, self.d);
            if nx as u64 > b {
                break;
            }
            p = nx;
            rec += 1;
        }
        Some((rec, p))
    }

    #[inline]
    pub(crate) fn widen(&self, nfields: u32) {
        self.cols.fetch_max(nfields, Ordering::Relaxed);
    }

    /// Resync heuristic: first line start at or after `b` whose record and the next one both
    /// have the schema's field count; falls back to the first line start.
    fn resync(&self, b: usize) -> usize {
        let buf = self.buf();
        let n = buf.len();
        let mut p = b.max(self.data_start);
        let mut first = None;
        for _ in 0..64 {
            // Next line start.
            let Some(i) = memchr::memchr2(b'\n', b'\r', &buf[p.min(n)..]) else {
                break;
            };
            let mut s = p + i + 1;
            if buf[p + i] == b'\r' && buf.get(s) == Some(&b'\n') {
                s += 1;
            }
            if s >= n {
                break;
            }
            first.get_or_insert(s);
            let (nx, c1) = for_each_field(buf, s, self.d, |_, _| true);
            let c2 = if nx < n {
                for_each_field(buf, nx, self.d, |_, _| true).1
            } else {
                c1
            };
            if c1 == self.schema_cols && c2 == self.schema_cols {
                return s;
            }
            p = s;
        }
        first.unwrap_or(n)
    }
}

impl TableSource for CsvTable {
    fn read_notes(&self) -> Vec<String> {
        self.inner
            .idx
            .cut_field
            .load(Ordering::Acquire)
            .then(|| {
                format!(
                    "text longer than {MAX_FIELD_UNITS} characters (cut to that length, as \
                     Excel does when it imports a CSV file)"
                )
            })
            .into_iter()
            .collect()
    }
    fn info(&self) -> TableInfo {
        let i = &self.inner;
        let done = i.idx.is_done();
        TableInfo {
            name: i.name.clone(),
            rows: i.data_rows(),
            rows_exact: done && i.idx.is_exact(),
            done,
            cols: i.cols.load(Ordering::Relaxed),
            has_header: i.h == 1,
            date_system: DateSystem::Y1900,
            progress: i.progress(done),
        }
    }

    /// Header text, or the column letters when there is no header. For a transcoded file whose
    /// header record is longer than the transcoded head, letters are returned until the
    /// background transcode finished; the real names then replace them once (see
    /// [`CsvTable::open`]).
    fn header(&self, col: Col) -> Cow<'_, str> {
        match self.inner.header.get().and_then(|h| h.get(col as usize)) {
            Some(s) => Cow::Borrowed(s.as_str()),
            None => Cow::Owned(col_name(col)),
        }
    }

    fn col_hint(&self, col: Col) -> ColType {
        let inner = &self.inner;
        if let Some(h) = inner.hints.lock().as_ref() {
            return h.get(col as usize).copied().unwrap_or(ColType::Empty);
        }
        let rows = inner.data_rows();
        let n = rows.min(HINT_ROWS);
        let cols = inner.cols.load(Ordering::Relaxed);
        let mut acc = vec![TypeAcc::default(); cols as usize];
        let _ = self.read(0..n, 0..cols, &mut |_, cells| {
            for (a, c) in acc.iter_mut().zip(cells) {
                if let Raw::Text(s) = c {
                    a.add(classify(s));
                }
            }
        });
        let hints: Vec<ColType> = acc.into_iter().map(TypeAcc::get).collect();
        let t = hints.get(col as usize).copied().unwrap_or(ColType::Empty);
        if n == HINT_ROWS || inner.idx.is_done() {
            *inner.hints.lock() = Some(hints);
        }
        t
    }

    fn read(
        &self,
        rows: Range<Row>,
        cols: Range<Col>,
        f: &mut dyn FnMut(Row, &[Raw<'_>]),
    ) -> Result<()> {
        let inner = &self.inner;
        let end = rows.end.min(inner.data_rows());
        if rows.start >= end {
            return Ok(());
        }
        let buf = inner.buf();
        let d = inner.d;
        let width = cols.end.saturating_sub(cols.start) as usize;
        let mut cells: Vec<Raw<'_>> = Vec::with_capacity(width);
        let mut pos = inner.seek(rows.start + inner.h);
        let mut widest = 0;
        for r in rows.start..end {
            cells.clear();
            cells.resize(width, Raw::Empty);
            let (next, nf) = for_each_field(buf, pos, d, |i, raw| {
                if i >= cols.start && i < cols.end {
                    cells[(i - cols.start) as usize] = to_raw(raw, d.quote, &inner.idx);
                }
                true
            });
            widest = widest.max(nf);
            f(r, &cells);
            pos = next;
        }
        inner.widen(widest);
        Ok(())
    }

    fn scan_col(
        &self,
        col: Col,
        rows: Range<Row>,
        cancel: &Cancel,
        f: &mut dyn FnMut(Row, &Raw<'_>),
    ) -> Result<()> {
        let inner = &self.inner;
        let end = rows.end.min(inner.data_rows());
        if rows.start >= end {
            return Ok(());
        }
        let buf = inner.buf();
        let d = inner.d;
        let mut pos = inner.seek(rows.start + inner.h);
        for r in rows.start..end {
            if (r - rows.start) % CANCEL_EVERY == 0 && cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let mut cell = Raw::Empty;
            let (next, _) = for_each_field(buf, pos, d, |i, raw| {
                if i == col {
                    cell = to_raw(raw, d.quote, &inner.idx);
                    false
                } else {
                    true
                }
            });
            f(r, &cell);
            pos = next;
        }
        Ok(())
    }

    fn partition(&self, n: usize) -> Vec<Range<Row>> {
        let inner = &self.inner;
        let rows = inner.data_rows();
        let n = (n.max(1) as u64).min(rows.max(1));
        let h = inner.h;
        // Boundaries at record indices that are multiples of the checkpoint stride.
        let step = rows.div_ceil(n).div_ceil(CHECKPOINT_STRIDE).max(1) * CHECKPOINT_STRIDE;
        let mut out = Vec::new();
        let mut start = 0u64;
        let mut rec = step;
        while start < rows {
            let b = rec.saturating_sub(h).min(rows);
            if b > start {
                out.push(start..b);
                start = b;
            }
            rec += step;
        }
        if out.is_empty() {
            out.push(0..0);
        }
        out
    }

    fn anchor_to_row(&self, a: RowAnchor) -> Row {
        let inner = &self.inner;
        match a {
            RowAnchor::Row(r) => r,
            RowAnchor::Byte(b) => {
                let rows = inner.data_rows();
                match inner.record_at_or_after(b) {
                    Some((rec, p)) => {
                        let rec = if (p as u64) < b { rec + 1 } else { rec };
                        rec.saturating_sub(inner.h).min(rows)
                    }
                    None if inner.idx.is_done() => rows,
                    None => {
                        let last = inner.idx.last_start.load(Ordering::Acquire);
                        let s = inner.resync(b as usize) as u64;
                        let extra = (s.saturating_sub(last) as f64 / inner.avg_len()) as u64;
                        rows.saturating_sub(1) + extra.max(1)
                    }
                }
            }
        }
    }

    fn row_to_anchor(&self, r: Row) -> RowAnchor {
        let inner = &self.inner;
        if inner.idx.is_done() {
            return RowAnchor::Row(r);
        }
        let rows = inner.data_rows();
        if r < rows {
            return RowAnchor::Byte(inner.seek(r + inner.h) as u64);
        }
        let last = inner.idx.last_start.load(Ordering::Acquire);
        let extra = (r + 1 - rows) as f64 * inner.avg_len();
        RowAnchor::Byte((last + extra as u64).min(inner.total_bytes()))
    }

    fn byte_search(
        &self,
        q: &SearchQuery,
        cancel: &Cancel,
        sink: &mut dyn FnMut(Row, Col),
    ) -> Option<Result<()>> {
        crate::search::byte_search(&self.inner, q, cancel, sink)
    }
}

#[cfg(test)]
mod index_state_tests {
    use super::Index;

    #[test]
    fn early_end_is_done_but_not_exact() {
        let i = Index::new();
        assert!(!i.is_done() && !i.is_exact());
        i.finish_incomplete();
        assert!(i.is_done());
        assert!(
            !i.is_exact(),
            "a transcode failure must not claim the whole file"
        );
    }

    #[test]
    fn normal_finish_is_exact() {
        let i = Index::new();
        i.finish();
        assert!(i.is_done() && i.is_exact());
    }
}
