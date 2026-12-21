//! `CsvTable`: memory-mapped CSV with a progressively published sparse record index.
use crate::scan::{
    decode_field, for_each_field, skip_record_from, Dialect, IndexRun, RunState, Starts,
};
use crate::sniff::{detect_encoding, sample_records, sniff_utf8, SNIFF_BYTES};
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
use std::sync::Arc;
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
    Empty,
}

impl Backing {
    #[inline]
    fn bytes(&self) -> &[u8] {
        match self {
            Backing::Map(m) => m,
            Backing::Empty => &[],
        }
    }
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
    warnings: Mutex<Vec<String>>,
    /// Stray quotes seen so far: some cell texts are not verbatim byte ranges.
    stray: AtomicBool,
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
            warnings: Mutex::new(Vec::new()),
            stray: AtomicBool::new(false),
        }
    }
    /// Records run-state facts readers need while indexing continues.
    fn note(&self, st: &RunState) {
        if st.stray_quotes > 0 {
            self.stray.store(true, Ordering::Release);
        }
    }
    /// Final warnings + done flag.
    fn finish_run(&self, st: &RunState) {
        self.note(st);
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
        }
        self.finish();
    }
    fn is_done(&self) -> bool {
        self.done_flag.load(Ordering::Acquire)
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
    data: Backing,
    _temp: Option<TempGuard>,
    path: PathBuf,
    name: String,
    sniffed: Sniffed,
    pub(crate) d: Dialect,
    pub(crate) data_start: usize,
    pub(crate) h: u64,
    header: Vec<String>,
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

fn temp_path() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    std::env::temp_dir().join(format!(
        "vastgrid-{}-{}-{}.utf8.csv",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Transcodes `src` (BOM already stripped) to UTF-8 in a new temp file.
fn transcode(
    src: &[u8],
    enc: &'static encoding_rs::Encoding,
) -> std::io::Result<(TempGuard, File)> {
    let path = temp_path();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let guard = TempGuard(path);
    let mut w = std::io::BufWriter::with_capacity(1 << 20, &file);
    let mut dec = enc.new_decoder_without_bom_handling();
    let mut out = vec![0u8; 4 << 20];
    let step = 1 << 20;
    let mut pos = 0;
    loop {
        let end = (pos + step).min(src.len());
        let last = end == src.len();
        let mut chunk = &src[pos..end];
        loop {
            let (res, read, written, _) = dec.decode_to_utf8(chunk, &mut out, last);
            w.write_all(&out[..written])?;
            chunk = &chunk[read..];
            if res == encoding_rs::CoderResult::InputEmpty {
                break;
            }
        }
        pos = end;
        if last {
            break;
        }
    }
    w.flush()?;
    drop(w);
    Ok((guard, file))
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
pub(crate) fn to_raw(raw: &[u8], quote: u8) -> Raw<'_> {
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
        let mut data = map_file(&file)?;
        let raw = data.bytes();
        let enc = detect_encoding(&raw[..raw.len().min(SNIFF_BYTES)], opts.encoding.as_deref())
            .map_err(CoreError::Unsupported)?;
        let bom = enc.bom_len > 0;
        let mut temp = None;
        let mut data_start = enc.bom_len;
        if !enc.is_utf8() {
            let (guard, tf) = transcode(&raw[enc.bom_len..], enc.enc)?;
            data = map_file(&tf)?;
            temp = Some(guard);
            data_start = 0;
        }
        let buf = data.bytes();
        let head_end = buf.len().min(data_start + SNIFF_BYTES);
        let complete = head_end == buf.len();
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
            if data_start < n {
                b.push(data_start as u64);
            }
            let run = IndexRun {
                buf,
                data_start,
                d,
                chunk: head_bytes.max(1),
                batch: 1,
                pool: None,
            };
            run.run(&mut st, &mut |s| b.push_starts(s), &mut |_| false);
            b.publish(if st.completed { n } else { st.pos } as u64);
            idx.note(&st);
        }

        // Header text, and column width from field counts of a head sample (no allocation).
        let header: Vec<String> = if dg.has_header {
            sample_records(&buf[data_start..n], d, 1, true)
                .pop()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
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
            data,
            _temp: temp,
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
            .spawn(move || background_index(bg_inner, st, chunk, threads, notify))?;
        Ok(Arc::new(CsvTable {
            inner,
            bg: Mutex::new(Some(handle)),
        }))
    }

    /// Returns after the header and first ~1 MB are parsed (milliseconds); the rest of the file is
    /// indexed on background threads, calling `notify.wake()` as `info().rows` grows.
    ///
    /// Non-UTF-8 input is first transcoded to a temporary UTF-8 file, which takes time
    /// proportional to the file size.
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

    /// Estimated total data rows while indexing (from the average record length of the indexed
    /// prefix); equals `info().rows` once indexing finished.
    pub fn estimated_rows(&self) -> u64 {
        self.inner.estimated_rows()
    }

    /// Length in bytes of the UTF-8 data being read (the transcoded copy for non-UTF-8 input),
    /// BOM included.
    pub fn byte_len(&self) -> u64 {
        self.inner.buf().len() as u64
    }
}

fn background_index(
    inner: Arc<Inner>,
    mut st: RunState,
    chunk: usize,
    threads: usize,
    notify: Arc<dyn Notifier>,
) {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("vg-csv-{i}"))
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
    };
    let b = std::cell::RefCell::new(Builder::new(&inner.idx));
    let mut last_wake = Instant::now();
    run.run(&mut st, &mut |s| b.borrow_mut().push_starts(s), &mut |st| {
        b.borrow_mut().publish(st.pos as u64);
        inner.idx.note(st);
        if last_wake.elapsed() >= WAKE_INTERVAL {
            last_wake = Instant::now();
            notify.wake();
        }
        !inner.stop.load(Ordering::Relaxed)
    });
    if st.completed {
        b.borrow_mut().publish(buf.len() as u64);
    }
    inner.idx.finish_run(&st);
    notify.wake();
}

impl Inner {
    #[inline]
    pub(crate) fn buf(&self) -> &[u8] {
        self.data.bytes()
    }

    /// Records known so far (header record included).
    #[inline]
    pub(crate) fn records(&self) -> u64 {
        self.idx.records.load(Ordering::Acquire)
    }

    /// Bytes whose record starts are all published.
    pub(crate) fn indexed_bytes(&self) -> usize {
        if self.idx.is_done() {
            self.buf().len()
        } else {
            self.idx.bytes.load(Ordering::Acquire) as usize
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
        let total = (self.buf().len() - self.data_start) as f64 / avg;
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
    fn info(&self) -> TableInfo {
        let i = &self.inner;
        let done = i.idx.is_done();
        let total = (i.buf().len() as u64).max(1);
        TableInfo {
            name: i.name.clone(),
            rows: i.data_rows(),
            rows_exact: done,
            cols: i.cols.load(Ordering::Relaxed),
            has_header: i.h == 1,
            date_system: DateSystem::Y1900,
            progress: Progress {
                done: if done {
                    total
                } else {
                    i.idx.bytes.load(Ordering::Acquire).min(total)
                },
                total,
            },
        }
    }

    fn header(&self, col: Col) -> Cow<'_, str> {
        match self.inner.header.get(col as usize) {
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
                    cells[(i - cols.start) as usize] = to_raw(raw, d.quote);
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
                    cell = to_raw(raw, d.quote);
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
        RowAnchor::Byte((last + extra as u64).min(inner.buf().len() as u64))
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
