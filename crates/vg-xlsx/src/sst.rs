//! Shared strings, published incrementally.
//!
//! sharedStrings.xml of a big workbook is hundreds of MB; parsing it before the first row is
//! shown costs seconds. Instead a parser fills the workbook's string pool and publishes the
//! sst index -> pool id table in blocks of [`SST_BLOCK`] strings through an [`SstTable`]. A
//! sheet loader that meets an index which is not published yet waits for it (condvar) until the
//! parser reaches it, finishes (the index does not exist) or fails. Most writers emit strings in
//! first-use order, so the first screen needs only the first blocks.
//!
//! Parts up to `ReadOptions::sst_inline_limit` bytes are parsed on the opening thread, so small
//! workbooks keep their exact old behaviour (a corrupt part fails the open, the budget stop is
//! known before any sheet starts). Bigger parts are parsed on a `vg-xlsx-sst` thread.
//!
//! Locking: the table's mutex is never held while the pool lock is taken or while parsing, and
//! a waiter holds no other lock, so no lock order exists to invert. Every wait re-checks the
//! book's `Cancel` every [`WAIT_SLICE`]; the parser checks it once per block and always ends by
//! finishing the table (a drop guard covers a panic), so a waiter cannot hang.
use crate::book::{read_sst, SstCounters, SstSink};
use crate::budget::Budget;
use crate::opc::Package;
use crate::reader::BookShared;
use crate::sheet::LoadErr;
use crate::store::StringPool;
use parking_lot::{Condvar, Mutex, RwLock};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use vg_core::{Cancel, CoreError, Result};

/// Strings per published block (a power of two): the unit of publication and of the per-loader
/// lookup cache. Only the last block of a table can be shorter.
pub(crate) const SST_BLOCK: usize = 4096;
const BLOCK_SHIFT: u32 = SST_BLOCK.trailing_zeros();
/// Strings between two looks at the stop signals and the budget.
const CHECK_EVERY: usize = 256;
const BLOCK_MASK: usize = SST_BLOCK - 1;
/// How often a waiting loader looks at the cancel flag.
const WAIT_SLICE: Duration = Duration::from_millis(25);
/// Default of `ReadOptions::sst_inline_limit`: parts up to 4 MiB (uncompressed) are parsed
/// before open returns (about 20 ms).
pub(crate) const DEFAULT_INLINE_LIMIT: u64 = 4 << 20;

/// What the parser found once it has read the whole part.
#[derive(Clone, Debug, Default)]
pub(crate) struct SstSummary {
    pub count: usize,
    pub counters: SstCounters,
    /// The memory budget refused a string: the table holds only the strings before it.
    pub budget_stopped: bool,
}

enum Status {
    Running,
    Done(SstSummary),
    Failed(LoadErr),
}

struct Inner {
    blocks: Vec<Arc<[u32]>>,
    /// Strings in `blocks`.
    count: usize,
    status: Status,
}

/// Result of looking an sst index up.
pub(crate) enum Lookup {
    Id(u32),
    /// The part ended (or was cut by the budget) before this index.
    Missing,
    Failed(LoadErr),
}

/// The sst index -> pool id table of one workbook, growing while the parser runs.
pub(crate) struct SstTable {
    inner: Mutex<Inner>,
    cv: Condvar,
    /// The book's own stop signal for the parser (set when the open fails or nobody can read
    /// the book any more), separate from the caller's `Cancel`, which the caller may share.
    abort: Cancel,
    /// Formatted runs of the rich strings (see `crate::rich`).
    pub rich: crate::rich::RichTable,
}

impl SstTable {
    pub fn new() -> SstTable {
        SstTable {
            inner: Mutex::new(Inner {
                blocks: Vec::new(),
                count: 0,
                status: Status::Running,
            }),
            cv: Condvar::new(),
            abort: Cancel::new(),
            rich: crate::rich::RichTable::default(),
        }
    }

    /// Stops the parser at its next check and wakes every waiter (they see a cancel).
    pub fn abort(&self) {
        self.abort.cancel();
        let _g = self.inner.lock();
        self.cv.notify_all();
    }

    fn stopped(&self, cancel: &Cancel) -> bool {
        cancel.is_cancelled() || self.abort.is_cancelled()
    }

    /// Appends a block (all but the last block hold exactly [`SST_BLOCK`] ids).
    fn publish(&self, block: Vec<u32>) {
        let mut g = self.inner.lock();
        g.count += block.len();
        g.blocks.push(block.into());
        drop(g);
        self.cv.notify_all();
    }

    /// Ends the table (first call wins).
    fn finish(&self, r: std::result::Result<SstSummary, LoadErr>) {
        let mut g = self.inner.lock();
        if matches!(g.status, Status::Running) {
            g.status = match r {
                Ok(s) => Status::Done(s),
                Err(e) => Status::Failed(e),
            };
        }
        drop(g);
        self.cv.notify_all();
    }

    /// Ends a table that has no strings (no sharedStrings part).
    pub fn finish_empty(&self) {
        self.finish(Ok(SstSummary::default()));
    }

    /// Strings published so far.
    pub fn len(&self) -> usize {
        self.inner.lock().count
    }

    /// Bytes of the id table (what the memory budget is charged for it).
    pub fn bytes(&self) -> usize {
        self.len() * 4
    }

    /// The summary once the part was read completely (or up to the budget stop).
    pub fn summary(&self) -> Option<SstSummary> {
        match &self.inner.lock().status {
            Status::Done(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn failure(&self) -> Option<LoadErr> {
        match &self.inner.lock().status {
            Status::Failed(e) => Some(e.clone()),
            _ => None,
        }
    }

    /// True while the table is known to be cut short by the memory budget.
    pub fn budget_stopped(&self) -> bool {
        matches!(&self.inner.lock().status, Status::Done(s) if s.budget_stopped)
    }

    /// Blocks until the parser has ended or `stop` says to give up. A loader's `stop` must also
    /// see that nobody can read its sheet any more: the loader holds the book, so waiting on
    /// would keep the parser running for no one.
    pub fn wait_finished(&self, stop: impl Fn() -> bool) {
        let mut g = self.inner.lock();
        while matches!(g.status, Status::Running) {
            if stop() || self.abort.is_cancelled() {
                return;
            }
            self.cv.wait_for(&mut g, WAIT_SLICE);
        }
    }

    /// Pool id of sst string `i`. `cache` is the caller's private copy of the published blocks
    /// (keep one per loader): a hit costs no lock. A miss waits until the parser has published
    /// the block, ended, or `stop` says to give up (see [`SstTable::wait_finished`]).
    pub fn get(&self, i: usize, cache: &mut Vec<Arc<[u32]>>, stop: impl Fn() -> bool) -> Lookup {
        let b = i >> BLOCK_SHIFT;
        loop {
            if let Some(blk) = cache.get(b) {
                return match blk.get(i & BLOCK_MASK) {
                    Some(&id) => Lookup::Id(id),
                    None => Lookup::Missing,
                };
            }
            let mut g = self.inner.lock();
            loop {
                if g.blocks.len() > b {
                    cache.extend(g.blocks[cache.len()..].iter().cloned());
                    break;
                }
                match &g.status {
                    Status::Done(_) => return Lookup::Missing,
                    Status::Failed(e) => return Lookup::Failed(e.clone()),
                    Status::Running => {
                        if stop() || self.abort.is_cancelled() {
                            return Lookup::Failed(LoadErr::Cancelled);
                        }
                        self.cv.wait_for(&mut g, WAIT_SLICE);
                    }
                }
            }
        }
    }
}

/// Interns the strings the XML reader finds, one block at a time, and publishes their ids.
pub(crate) struct BlockSink<'a> {
    pool: &'a RwLock<StringPool>,
    budget: &'a Budget,
    table: &'a SstTable,
    cancel: &'a Cancel,
    /// True when nobody can read the book any more (see [`spawn_parse`]).
    abandoned: &'a dyn Fn() -> bool,
    /// Strings pushed since the last stop check.
    since_check: usize,
    /// Text of the strings of the current block, back to back, and where each one ends.
    text: String,
    ends: Vec<usize>,
    /// Set once the budget refused a string.
    pub budget_stopped: bool,
}

impl<'a> BlockSink<'a> {
    pub fn new(
        pool: &'a RwLock<StringPool>,
        budget: &'a Budget,
        table: &'a SstTable,
        cancel: &'a Cancel,
        abandoned: &'a dyn Fn() -> bool,
    ) -> Self {
        BlockSink {
            pool,
            budget,
            table,
            cancel,
            abandoned,
            since_check: 0,
            text: String::new(),
            ends: Vec::with_capacity(SST_BLOCK),
            budget_stopped: false,
        }
    }

    /// Interns the pending strings (within the budget) and publishes their ids. `false` when
    /// the budget refused one: the strings before it are published.
    fn flush(&mut self) -> Result<bool> {
        self.check_stop()?;
        let mut ids = Vec::with_capacity(self.ends.len());
        let mut ok = true;
        {
            let mut pool = self.pool.write();
            let mut start = 0;
            for &end in &self.ends {
                match self.budget.intern(&mut pool, &self.text[start..end]) {
                    Some(id) => ids.push(id),
                    None => {
                        ok = false;
                        break;
                    }
                }
                start = end;
            }
        }
        self.text.clear();
        self.ends.clear();
        if !ids.is_empty() {
            // The id table: 4 bytes per string.
            self.budget.charge(ids.len() as isize * 4);
            self.table.publish(ids);
        }
        self.budget_stopped |= !ok;
        Ok(ok)
    }

    fn check_stop(&self) -> Result<()> {
        if self.table.stopped(self.cancel) || (self.abandoned)() {
            return Err(CoreError::Cancelled);
        }
        Ok(())
    }

    /// Publishes the last, partial block.
    pub fn finish(&mut self) -> Result<()> {
        if self.ends.is_empty() {
            return Ok(());
        }
        self.flush().map(|_| ())
    }
}

impl SstSink for BlockSink<'_> {
    fn rich(&mut self, runs: Option<&str>) {
        let idx = self.table.len() + self.ends.len();
        match runs.and_then(|r| self.table.rich.add(r)) {
            Some(id) => self.table.rich.set_sst(idx as u32, id),
            None => self.table.rich.set_sst_not_kept(idx as u32),
        }
    }

    fn push(&mut self, s: &str) -> Result<bool> {
        self.text.push_str(s);
        self.ends.push(self.text.len());
        if self.ends.len() == SST_BLOCK {
            self.since_check = 0;
            return self.flush();
        }
        // Long runs of repeated strings add nothing to the pool, so the budget and the stop
        // signals are also looked at every [`CHECK_EVERY`] strings.
        self.since_check += 1;
        if self.since_check >= CHECK_EVERY {
            self.since_check = 0;
            self.check_stop()?;
            if self.budget.is_exhausted() {
                self.flush()?;
                self.budget_stopped = true;
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Finishes the table with a failure if the parser thread dies without doing so (panic).
struct FinishGuard(Arc<SstTable>);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.finish(Err(LoadErr::Parse(
            "the shared strings reader stopped unexpectedly".into(),
        )));
    }
}

/// Parses one sharedStrings.xml stream into the book's pool and table and ends the table either
/// way. Returns the error that ended it (the table keeps a copy).
pub(crate) fn parse_into<R: Read>(
    book: &BookShared,
    abandoned: &dyn Fn() -> bool,
    r: R,
) -> Result<()> {
    let mut sink = BlockSink::new(&book.pool, &book.budget, &book.sst, &book.cancel, abandoned);
    let res = read_sst(r, &mut sink).and_then(|c| sink.finish().map(|()| c));
    // Strings of the last block are not charged yet.
    book.budget.charge_pool(&mut book.pool.write());
    match res {
        Ok(counters) => {
            let count = book.sst.len();
            book.sst.finish(Ok(SstSummary {
                count,
                counters,
                budget_stopped: sink.budget_stopped,
            }));
            Ok(())
        }
        Err(e) => {
            book.sst.finish(Err(LoadErr::from_core(&e)));
            Err(e)
        }
    }
}

/// Starts [`parse_into`] on its own thread, reading `part` from a package of its own. The thread
/// stops (and closes the file) when the table is aborted, the caller cancels, or it holds the
/// only reference to the book (the book and every sheet were dropped).
pub(crate) fn spawn_parse(book: Arc<BookShared>, part: String) -> Result<()> {
    std::thread::Builder::new()
        .name("vg-xlsx-sst".into())
        .spawn(move || {
            let _guard = FinishGuard(book.sst.clone());
            let res = (|| {
                let mut pkg = Package::open(&book.src)?;
                let alone = || Arc::strong_count(&book) <= 1;
                let res = match pkg.open_part(&part, None)? {
                    Some((r, _)) => parse_into(&book, &alone, r),
                    None => {
                        book.sst.finish_empty();
                        Ok(())
                    }
                };
                res
            })();
            if let Err(e) = res {
                book.sst.finish(Err(LoadErr::from_core(&e)));
            }
        })
        .map(|_| ())
        .map_err(CoreError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn block(from: u32, n: usize) -> Vec<u32> {
        (from..from + n as u32).collect()
    }

    #[test]
    fn reader_waits_for_an_index_the_parser_has_not_reached() {
        let t = Arc::new(SstTable::new());
        let cancel = Cancel::new();
        t.publish(block(0, SST_BLOCK));
        let (tx, rx) = mpsc::channel();
        let t2 = t.clone();
        let c2 = cancel.clone();
        let reader = std::thread::spawn(move || {
            let mut cache = Vec::new();
            // Block 0 is there; block 1 is not published yet.
            let a = t2.get(5, &mut cache, || c2.is_cancelled());
            tx.send(()).unwrap();
            let b = t2.get(SST_BLOCK + 7, &mut cache, || c2.is_cancelled());
            (a, b)
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!reader.is_finished(), "must block on the missing block");
        t.publish(block(10_000, 10));
        t.finish(Ok(SstSummary::default()));
        let (a, b) = reader.join().unwrap();
        assert!(matches!(a, Lookup::Id(5)));
        assert!(matches!(b, Lookup::Id(10_007)));
    }

    #[test]
    fn index_past_the_end_is_missing_and_failure_is_reported() {
        let t = SstTable::new();
        let cancel = Cancel::new();
        t.publish(block(0, 3));
        t.finish(Ok(SstSummary::default()));
        let mut cache = Vec::new();
        assert!(matches!(
            t.get(2, &mut cache, || cancel.is_cancelled()),
            Lookup::Id(2)
        ));
        assert!(matches!(
            t.get(3, &mut cache, || cancel.is_cancelled()),
            Lookup::Missing
        ));
        assert!(matches!(
            t.get(SST_BLOCK * 3, &mut Vec::new(), || cancel.is_cancelled()),
            Lookup::Missing
        ));
        let t = SstTable::new();
        t.publish(block(0, SST_BLOCK));
        t.finish(Err(LoadErr::Parse("boom".into())));
        let mut cache = Vec::new();
        assert!(matches!(
            t.get(1, &mut cache, || cancel.is_cancelled()),
            Lookup::Id(1)
        ));
        assert!(matches!(
            t.get(SST_BLOCK, &mut cache, || cancel.is_cancelled()),
            Lookup::Failed(LoadErr::Parse(_))
        ));
    }

    #[test]
    fn waiting_reader_notices_cancel() {
        let t = Arc::new(SstTable::new());
        let cancel = Cancel::new();
        let (t2, c2) = (t.clone(), cancel.clone());
        let h = std::thread::spawn(move || t2.get(0, &mut Vec::new(), || c2.is_cancelled()));
        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        assert!(matches!(
            h.join().unwrap(),
            Lookup::Failed(LoadErr::Cancelled)
        ));
    }

    #[test]
    fn a_dying_parser_cannot_leave_waiters_hanging() {
        let t = Arc::new(SstTable::new());
        drop(FinishGuard(t.clone()));
        assert!(matches!(
            t.get(0, &mut Vec::new(), || false),
            Lookup::Failed(LoadErr::Parse(_))
        ));
    }
}
