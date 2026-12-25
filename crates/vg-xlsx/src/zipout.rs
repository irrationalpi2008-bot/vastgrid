//! Streaming ZIP output with parallel DEFLATE.
//!
//! Saving a big workbook spends most of its time compressing the sheet XML, and a single DEFLATE
//! stream is inherently sequential. This writer cuts large entries into blocks that are
//! compressed on worker threads, each ending in a *sync flush* (byte-aligned, not final) and
//! primed with the last 32 KiB of the previous block as a dictionary, so the concatenation is
//! one ordinary DEFLATE stream (the technique pigz uses) that every ZIP reader accepts; the
//! compression ratio is within a fraction of a percent of the sequential stream. Small entries
//! are compressed inline.
//!
//! Layout: local header (sizes patched after the data, so the output must be seekable), data,
//! central directory; ZIP64 structures are written where a size or offset needs them.
use crc32fast::Hasher;
use flate2::{Compress, Compression, FlushCompress, Status};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use zip::result::ZipError;

/// DEFLATE level used for every entry (as before the parallel writer).
const LEVEL: u32 = 3;
/// Uncompressed bytes per parallel block. Larger blocks compress slightly better, smaller ones
/// balance the workers better; 512 KiB keeps in-flight memory small.
const BLOCK: usize = 512 * 1024;
/// Dictionary carried from one block to the next (the DEFLATE window).
const DICT: usize = 32 * 1024;
/// Entries with an estimated size below this are compressed inline.
const PARALLEL_FROM: u64 = 1 << 20;
/// Entries estimated at least this large get ZIP64 fields in their local header.
const LARGE_FROM: u64 = 1 << 30;
const MAX_WORKERS: usize = 8;

/// Per-entry options.
#[derive(Copy, Clone)]
pub(crate) struct EntryOpts {
    /// Estimated uncompressed size (0 = unknown/small).
    pub est_bytes: u64,
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Compresses `input` (plus pending output) with `flush`, appending to `out`.
fn deflate(
    c: &mut Compress,
    mut input: &[u8],
    out: &mut Vec<u8>,
    flush: FlushCompress,
) -> io::Result<()> {
    loop {
        // `compress_vec` only fills spare capacity.
        if out.capacity() - out.len() < 4096 {
            out.reserve((input.len() / 2).max(64 * 1024));
        }
        let before = c.total_in();
        let st = c.compress_vec(input, out, flush).map_err(io_err)?;
        input = &input[(c.total_in() - before) as usize..];
        let spare = out.capacity() > out.len();
        match flush {
            FlushCompress::Finish => {
                if st == Status::StreamEnd {
                    return Ok(());
                }
            }
            // Everything consumed and the output buffer was not the limit: flushed.
            _ => {
                if input.is_empty() && spare {
                    return Ok(());
                }
            }
        }
    }
}

struct Job {
    seq: u64,
    data: Vec<u8>,
    /// Tail of the previous block (the preset dictionary).
    dict: Vec<u8>,
    last: bool,
}

struct Done {
    seq: u64,
    out: Vec<u8>,
    /// The job's buffers, returned for reuse.
    data: Vec<u8>,
    dict: Vec<u8>,
    err: Option<String>,
}

/// Worker pool compressing blocks.
struct Pool {
    jobs: Option<Sender<Job>>,
    results: Receiver<Done>,
    workers: Vec<std::thread::JoinHandle<()>>,
    n: usize,
}

impl Pool {
    fn new(n: usize) -> io::Result<Pool> {
        let (jtx, jrx) = channel::<Job>();
        let (rtx, rrx) = channel::<Done>();
        let jrx = Arc::new(Mutex::new(jrx));
        let mut workers = Vec::new();
        for i in 0..n {
            let jrx = jrx.clone();
            let rtx = rtx.clone();
            let h = std::thread::Builder::new()
                .name(format!("vg-xlsx-deflate-{i}"))
                .spawn(move || {
                    loop {
                        let job = match jrx.lock().map(|r| r.recv()) {
                            Ok(Ok(j)) => j,
                            _ => return,
                        };
                        let mut out = Vec::with_capacity(job.data.len() / 2 + 1024);
                        // A panic must not leave the writer waiting for this block forever.
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            // A new one each time: `reset` leaves traces of earlier blocks, and
                            // which worker had those is chance.
                            let mut c = Compress::new(Compression::new(LEVEL), false);
                            if !job.dict.is_empty() {
                                c.set_dictionary(&job.dict).map_err(|e| e.to_string())?;
                            }
                            let f = if job.last {
                                FlushCompress::Finish
                            } else {
                                FlushCompress::Sync
                            };
                            deflate(&mut c, &job.data, &mut out, f).map_err(|e| e.to_string())
                        }));
                        let err = match r {
                            Ok(Ok(())) => None,
                            Ok(Err(e)) => Some(e),
                            Err(_) => Some("deflate worker panicked".to_string()),
                        };
                        let done = Done {
                            seq: job.seq,
                            out,
                            data: job.data,
                            dict: job.dict,
                            err,
                        };
                        if rtx.send(done).is_err() {
                            return;
                        }
                    }
                })?;
            workers.push(h);
        }
        Ok(Pool {
            jobs: Some(jtx),
            results: rrx,
            workers,
            n,
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Closing the job channel ends the workers.
        self.jobs = None;
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

/// How the current entry is compressed.
enum Enc {
    Inline {
        c: Box<Compress>,
        out: Vec<u8>,
    },
    Parallel {
        /// Uncompressed bytes of the block being filled.
        block: Vec<u8>,
        /// Tail of the last submitted block.
        prev_tail: Vec<u8>,
        next_seq: u64,
        /// Next sequence number to write.
        write_seq: u64,
        ready: HashMap<u64, Vec<u8>>,
        free: Vec<(Vec<u8>, Vec<u8>)>,
    },
}

struct Cur {
    name: String,
    header_off: u64,
    large: bool,
    crc: Hasher,
    usize: u64,
    csize: u64,
    enc: Enc,
}

struct Entry {
    name: String,
    crc: u32,
    csize: u64,
    usize: u64,
    offset: u64,
    large: bool,
}

pub(crate) struct ZipOut {
    w: BufWriter<File>,
    /// Bytes written so far (the offset of the next byte).
    pos: u64,
    entries: Vec<Entry>,
    cur: Option<Cur>,
    pool: Option<Pool>,
    workers: usize,
}

fn le16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn le32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn le64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// 1980-01-01 00:00:00 in MS-DOS format (a fixed stamp keeps the output reproducible).
const DOS_DATE: u16 = 0x0021;

impl ZipOut {
    pub(crate) fn new(w: BufWriter<File>) -> ZipOut {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        ZipOut {
            w,
            pos: 0,
            entries: Vec::new(),
            cur: None,
            pool: None,
            // The producer thread keeps one core busy part of the time.
            workers: if cpus >= 2 {
                cpus.saturating_sub(1).clamp(1, MAX_WORKERS)
            } else {
                0
            },
        }
    }

    /// Overrides the worker count (0 = always inline); for tests.
    #[cfg(test)]
    pub(crate) fn with_workers(mut self, n: usize) -> ZipOut {
        self.workers = n;
        self
    }

    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.w.write_all(b)?;
        self.pos += b.len() as u64;
        Ok(())
    }

    /// Starts a new entry (finishing the previous one).
    pub(crate) fn start_file(
        &mut self,
        name: impl ToString,
        opts: EntryOpts,
    ) -> Result<(), ZipError> {
        self.finish_entry()?;
        let name = name.to_string();
        let large = opts.est_bytes >= LARGE_FROM;
        let mut h = Vec::with_capacity(64 + name.len());
        le32(&mut h, 0x0403_4b50);
        le16(&mut h, if large { 45 } else { 20 });
        le16(&mut h, if name.is_ascii() { 0 } else { 0x0800 });
        le16(&mut h, 8); // deflate
        le16(&mut h, 0); // time
        le16(&mut h, DOS_DATE);
        le32(&mut h, 0); // crc (patched)
        le32(&mut h, if large { u32::MAX } else { 0 }); // sizes (patched)
        le32(&mut h, if large { u32::MAX } else { 0 });
        le16(&mut h, name.len() as u16);
        le16(&mut h, if large { 20 } else { 0 });
        h.extend_from_slice(name.as_bytes());
        if large {
            le16(&mut h, 1);
            le16(&mut h, 16);
            le64(&mut h, 0);
            le64(&mut h, 0);
        }
        let header_off = self.pos;
        self.put(&h)?;
        let parallel = self.workers > 0 && opts.est_bytes >= PARALLEL_FROM;
        let enc = if parallel {
            if self.pool.is_none() {
                self.pool = Some(Pool::new(self.workers)?);
            }
            Enc::Parallel {
                block: Vec::new(),
                prev_tail: Vec::new(),
                next_seq: 0,
                write_seq: 0,
                ready: HashMap::new(),
                free: Vec::new(),
            }
        } else {
            Enc::Inline {
                c: Box::new(Compress::new(Compression::new(LEVEL), false)),
                out: Vec::with_capacity(1 << 16),
            }
        };
        self.cur = Some(Cur {
            name,
            header_off,
            large,
            crc: Hasher::new(),
            usize: 0,
            csize: 0,
            enc,
        });
        Ok(())
    }

    /// Writes finished blocks in order, waiting until at most `keep` blocks are outstanding
    /// (submitted but not yet written).
    fn drain(&mut self, keep: usize) -> io::Result<()> {
        let Some(cur) = self.cur.as_mut() else {
            return Ok(());
        };
        let Enc::Parallel {
            next_seq,
            write_seq,
            ready,
            free,
            ..
        } = &mut cur.enc
        else {
            return Ok(());
        };
        let pool = self
            .pool
            .as_ref()
            .expect("pool exists for parallel entries");
        loop {
            // Collect finished blocks; block only while over the outstanding limit.
            loop {
                let outstanding = (*next_seq - *write_seq) as usize;
                let d = if outstanding > keep && !ready.contains_key(write_seq) {
                    match pool.results.recv() {
                        Ok(d) => d,
                        Err(_) => return Err(io_err("deflate workers stopped")),
                    }
                } else {
                    match pool.results.try_recv() {
                        Ok(d) => d,
                        Err(_) => break,
                    }
                };
                if let Some(e) = d.err {
                    return Err(io_err(e));
                }
                free.push((d.data, d.dict));
                ready.insert(d.seq, d.out);
            }
            // Write the blocks that are next in line.
            while let Some(out) = ready.remove(write_seq) {
                self.w.write_all(&out)?;
                self.pos += out.len() as u64;
                cur.csize += out.len() as u64;
                *write_seq += 1;
            }
            if (*next_seq - *write_seq) as usize <= keep {
                return Ok(());
            }
        }
    }

    fn submit(&mut self, last: bool) -> io::Result<()> {
        let workers = self.pool.as_ref().map_or(1, |p| p.n);
        let cur = self.cur.as_mut().expect("entry open");
        let Enc::Parallel {
            block,
            prev_tail,
            next_seq,
            free,
            ..
        } = &mut cur.enc
        else {
            unreachable!("submit on an inline entry")
        };
        let (mut fresh, mut dict) = free.pop().unwrap_or_default();
        std::mem::swap(&mut fresh, block);
        dict.clear();
        dict.extend_from_slice(prev_tail);
        // The next block's dictionary is the tail of this one.
        let from = fresh.len().saturating_sub(DICT);
        prev_tail.clear();
        prev_tail.extend_from_slice(&fresh[from..]);
        block.clear();
        block.reserve(BLOCK);
        let job = Job {
            seq: *next_seq,
            data: fresh,
            dict,
            last,
        };
        *next_seq += 1;
        self.pool
            .as_ref()
            .and_then(|p| p.jobs.as_ref())
            .expect("pool open")
            .send(job)
            .map_err(|_| io_err("deflate workers stopped"))?;
        // Bound the memory in flight, and write what is ready.
        self.drain(2 * workers)
    }

    /// Finishes the current entry: flushes the compressor and patches the local header.
    fn finish_entry(&mut self) -> io::Result<()> {
        let Some(cur) = self.cur.as_mut() else {
            return Ok(());
        };
        if let Enc::Inline { c, out } = &mut cur.enc {
            deflate(c, &[], out, FlushCompress::Finish)?;
            let out = std::mem::take(out);
            self.w.write_all(&out)?;
            self.pos += out.len() as u64;
            cur.csize += out.len() as u64;
        } else {
            self.submit(true)?;
            self.drain(0)?;
        }
        let cur = self.cur.take().expect("entry open");
        let crc = cur.crc.finalize();
        if !cur.large && (cur.usize >= u32::MAX as u64 || cur.csize >= u32::MAX as u64) {
            return Err(io_err(format!(
                "zip entry '{}' is larger than 4 GiB but was not sized as a large file",
                cur.name
            )));
        }
        // Patch the local header (crc and sizes), then return to the end of the data.
        let end = self.pos;
        self.w.seek(SeekFrom::Start(cur.header_off + 14))?;
        let mut p = Vec::with_capacity(12);
        le32(&mut p, crc);
        if cur.large {
            le32(&mut p, u32::MAX);
            le32(&mut p, u32::MAX);
        } else {
            le32(&mut p, cur.csize as u32);
            le32(&mut p, cur.usize as u32);
        }
        self.w.write_all(&p)?;
        if cur.large {
            self.w.seek(SeekFrom::Start(
                cur.header_off + 30 + cur.name.len() as u64 + 4,
            ))?;
            let mut p = Vec::with_capacity(16);
            le64(&mut p, cur.usize);
            le64(&mut p, cur.csize);
            self.w.write_all(&p)?;
        }
        self.w.seek(SeekFrom::Start(end))?;
        self.entries.push(Entry {
            name: cur.name,
            crc,
            csize: cur.csize,
            usize: cur.usize,
            offset: cur.header_off,
            large: cur.large,
        });
        Ok(())
    }

    /// Writes the central directory and returns the underlying writer.
    pub(crate) fn finish(mut self) -> Result<BufWriter<File>, ZipError> {
        self.finish_entry()?;
        self.pool = None;
        let cd_off = self.pos;
        let mut cd = Vec::new();
        for e in &self.entries {
            // An entry with a ZIP64 local extra gets one here too (sizes as 8 bytes).
            let z_us = e.large || e.usize >= u32::MAX as u64;
            let z_cs = e.large || e.csize >= u32::MAX as u64;
            let z_off = e.offset >= u32::MAX as u64;
            let mut extra = Vec::new();
            if z_us || z_cs || z_off {
                let mut data = Vec::new();
                if z_us {
                    le64(&mut data, e.usize);
                }
                if z_cs {
                    le64(&mut data, e.csize);
                }
                if z_off {
                    le64(&mut data, e.offset);
                }
                le16(&mut extra, 1);
                le16(&mut extra, data.len() as u16);
                extra.extend_from_slice(&data);
            }
            let zip64 = !extra.is_empty();
            le32(&mut cd, 0x0201_4b50);
            le16(&mut cd, (3 << 8) | 45); // made by: Unix, 4.5
            le16(&mut cd, if zip64 { 45 } else { 20 });
            le16(&mut cd, if e.name.is_ascii() { 0 } else { 0x0800 });
            le16(&mut cd, 8);
            le16(&mut cd, 0);
            le16(&mut cd, DOS_DATE);
            le32(&mut cd, e.crc);
            le32(&mut cd, if z_cs { u32::MAX } else { e.csize as u32 });
            le32(&mut cd, if z_us { u32::MAX } else { e.usize as u32 });
            le16(&mut cd, e.name.len() as u16);
            le16(&mut cd, extra.len() as u16);
            le16(&mut cd, 0); // comment
            le16(&mut cd, 0); // disk
            le16(&mut cd, 0); // internal attributes
            le32(&mut cd, 0o100644 << 16);
            le32(&mut cd, if z_off { u32::MAX } else { e.offset as u32 });
            cd.extend_from_slice(e.name.as_bytes());
            cd.extend_from_slice(&extra);
        }
        let n = self.entries.len();
        self.put(&cd)?;
        let mut t = Vec::new();
        let big = cd_off >= u32::MAX as u64 || n >= u16::MAX as usize;
        if big {
            let eocd64 = self.pos;
            le32(&mut t, 0x0606_4b50);
            le64(&mut t, 44);
            le16(&mut t, 45);
            le16(&mut t, 45);
            le32(&mut t, 0);
            le32(&mut t, 0);
            le64(&mut t, n as u64);
            le64(&mut t, n as u64);
            le64(&mut t, cd.len() as u64);
            le64(&mut t, cd_off);
            le32(&mut t, 0x0706_4b50);
            le32(&mut t, 0);
            le64(&mut t, eocd64);
            le32(&mut t, 1);
        }
        le32(&mut t, 0x0605_4b50);
        le16(&mut t, 0);
        le16(&mut t, 0);
        le16(&mut t, n.min(u16::MAX as usize) as u16);
        le16(&mut t, n.min(u16::MAX as usize) as u16);
        le32(&mut t, cd.len() as u32);
        le32(&mut t, if big { u32::MAX } else { cd_off as u32 });
        le16(&mut t, 0);
        self.put(&t)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

impl Write for ZipOut {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let Some(cur) = self.cur.as_mut() else {
            return Err(io_err("no zip entry is open"));
        };
        cur.crc.update(data);
        cur.usize += data.len() as u64;
        match &mut cur.enc {
            Enc::Inline { c, out } => {
                deflate(c, data, out, FlushCompress::None)?;
                if out.len() >= 1 << 16 {
                    let o = std::mem::take(out);
                    self.w.write_all(&o)?;
                    self.pos += o.len() as u64;
                    cur.csize += o.len() as u64;
                    *out = o;
                    out.clear();
                }
            }
            Enc::Parallel { block, .. } => {
                block.extend_from_slice(data);
                if block.len() >= BLOCK {
                    self.submit(false)?;
                }
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Pseudo-random but compressible text.
    fn corpus(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        let mut v = Vec::with_capacity(n + 64);
        while v.len() < n {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let x = (s >> 33) as u32;
            v.extend_from_slice(format!("<c r=\"A{}\"><v>{}</v></c>", x % 1000, x % 97).as_bytes());
        }
        v.truncate(n);
        v
    }

    fn roundtrip(workers: usize, sizes: &[(u64, usize)]) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.zip");
        let f = File::create(&p).unwrap();
        let mut z = ZipOut::new(BufWriter::new(f)).with_workers(workers);
        let mut want = Vec::new();
        for (i, &(est, n)) in sizes.iter().enumerate() {
            let data = corpus(n, i as u64 + 1);
            z.start_file(format!("d/e{i}.xml"), EntryOpts { est_bytes: est })
                .unwrap();
            // Odd write sizes exercise block boundaries.
            for ch in data.chunks(65_537) {
                z.write_all(ch).unwrap();
            }
            want.push(data);
        }
        z.finish().unwrap();
        let mut ar = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        assert_eq!(ar.len(), sizes.len());
        for (i, data) in want.iter().enumerate() {
            let mut e = ar.by_name(&format!("d/e{i}.xml")).unwrap();
            assert_eq!(e.size(), data.len() as u64);
            let mut got = Vec::new();
            e.read_to_end(&mut got).unwrap(); // also verifies the CRC
            assert!(&got == data, "entry {i} differs");
        }
    }

    #[test]
    fn inline_entries_roundtrip() {
        roundtrip(0, &[(0, 0), (0, 1), (0, 100_000), (0, 3_000_000)]);
    }

    #[test]
    fn parallel_entries_roundtrip() {
        // Empty, tiny, exactly one block, block boundary +-1, many blocks, and large-flagged.
        roundtrip(
            3,
            &[
                (PARALLEL_FROM, 0),
                (PARALLEL_FROM, 1),
                (PARALLEL_FROM, BLOCK),
                (PARALLEL_FROM, BLOCK - 1),
                (PARALLEL_FROM, BLOCK + 1),
                (PARALLEL_FROM, 20 * BLOCK + 12_345),
                (LARGE_FROM, 3 * BLOCK + 7),
            ],
        );
    }

    #[test]
    fn single_worker_and_mixed_entries() {
        roundtrip(1, &[(5, 10), (PARALLEL_FROM, 5 * BLOCK), (0, 99)]);
    }

    #[test]
    fn parallel_ratio_is_close_to_sequential() {
        let data = corpus(8 << 20, 9);
        let size = |workers| {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("t.zip");
            let mut z =
                ZipOut::new(BufWriter::new(File::create(&p).unwrap())).with_workers(workers);
            z.start_file(
                "a",
                EntryOpts {
                    est_bytes: PARALLEL_FROM,
                },
            )
            .unwrap();
            z.write_all(&data).unwrap();
            z.finish().unwrap();
            std::fs::metadata(&p).unwrap().len()
        };
        let (seq, par) = (size(0), size(3));
        assert!(par as f64 <= seq as f64 * 1.02, "seq {seq} par {par}");
    }

    #[test]
    fn writing_without_an_entry_fails() {
        let dir = tempfile::tempdir().unwrap();
        let f = File::create(dir.path().join("t.zip")).unwrap();
        let mut z = ZipOut::new(BufWriter::new(f));
        assert!(z.write_all(b"x").is_err());
    }
}

#[cfg(test)]
mod spec_tests {
    //! Spec-level checks of the writer's output (the heavy ones are `#[ignore]`d).
    use super::*;
    use std::io::Read;

    /// Output path inside a fresh temporary directory (kept alive by the returned guard).
    fn out_path(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(name);
        (d, p)
    }

    /// Entries starting past 4 GiB: simulated with a sparse file and a pre-set position.
    /// Writes a 5 GiB sparse file: run explicitly (`--ignored`) on a filesystem with holes.
    #[test]
    #[ignore]
    fn offsets_past_4gib() {
        let (_dir, p) = out_path("off4g.zip");
        let mut f = File::create(&p).unwrap();
        let base = 5u64 << 30;
        f.seek(SeekFrom::Start(base)).unwrap();
        let mut z = ZipOut::new(BufWriter::new(f)).with_workers(2);
        z.pos = base;
        z.start_file("a.xml", EntryOpts { est_bytes: 0 }).unwrap();
        z.write_all(b"hello").unwrap();
        z.start_file(
            "b.xml",
            EntryOpts {
                est_bytes: PARALLEL_FROM,
            },
        )
        .unwrap();
        z.write_all(&vec![b'x'; 3 * BLOCK + 5]).unwrap();
        z.start_file(
            "c.xml",
            EntryOpts {
                est_bytes: LARGE_FROM,
            },
        )
        .unwrap();
        z.write_all(b"large flagged").unwrap();
        z.finish().unwrap();
        let mut ar = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        assert_eq!(ar.len(), 3);
        for i in 0..3 {
            let mut e = ar.by_index(i).unwrap();
            let mut v = Vec::new();
            e.read_to_end(&mut v).unwrap();
        }
    }

    /// Exactly 65535 and 70000 entries.
    #[test]
    fn many_entries() {
        for n in [65_534usize, 65_535, 70_000] {
            let (_dir, p) = out_path(&format!("many{n}.zip"));
            let mut z = ZipOut::new(BufWriter::new(File::create(&p).unwrap())).with_workers(0);
            for i in 0..n {
                z.start_file(format!("e{i}"), EntryOpts { est_bytes: 0 })
                    .unwrap();
                z.write_all(b"x").unwrap();
            }
            z.finish().unwrap();
            let ar = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
            assert_eq!(ar.len(), n);
        }
    }

    /// A single entry over 4 GiB uncompressed.
    #[test]
    #[ignore]
    fn entry_over_4gib() {
        let (_dir, p) = out_path("big.zip");
        let mut z = ZipOut::new(BufWriter::new(File::create(&p).unwrap())).with_workers(3);
        z.start_file(
            "big.xml",
            EntryOpts {
                est_bytes: LARGE_FROM,
            },
        )
        .unwrap();
        let chunk = corpus_like(8 << 20);
        let total = (4u64 << 30) + 12345;
        let mut done = 0u64;
        while done < total {
            let k = ((total - done) as usize).min(chunk.len());
            z.write_all(&chunk[..k]).unwrap();
            done += k as u64;
        }
        z.start_file("after.xml", EntryOpts { est_bytes: 0 })
            .unwrap();
        z.write_all(b"after").unwrap();
        z.finish().unwrap();
        let mut ar = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        let e = ar.by_name("big.xml").unwrap();
        assert_eq!(e.size(), total);
        drop(e);
        let mut e = ar.by_name("after.xml").unwrap();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        assert_eq!(v, b"after");
    }

    fn corpus_like(n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        let mut i = 0u64;
        while v.len() < n {
            v.extend_from_slice(format!("<c r=\"A{i}\"><v>{}</v></c>", i % 1013).as_bytes());
            i += 1;
        }
        v.truncate(n);
        v
    }

    /// Many entry shapes (block edges, non-ASCII name, ZIP64-flagged, empty) read back intact.
    #[test]
    fn many_shapes_read_back() {
        let (_dir, p) = out_path("sample.zip");
        let mut z = ZipOut::new(BufWriter::new(File::create(&p).unwrap())).with_workers(3);
        let sizes = [
            0usize,
            1,
            BLOCK - 1,
            BLOCK,
            BLOCK + 1,
            2 * BLOCK,
            7 * BLOCK + 3,
        ];
        for (i, &n) in sizes.iter().enumerate() {
            z.start_file(
                format!("p/e{i}.xml"),
                EntryOpts {
                    est_bytes: PARALLEL_FROM,
                },
            )
            .unwrap();
            z.write_all(&corpus_like(n)).unwrap();
        }
        z.start_file("ünï.xml", EntryOpts { est_bytes: 0 }).unwrap();
        z.write_all(b"u").unwrap();
        z.start_file(
            "l.xml",
            EntryOpts {
                est_bytes: LARGE_FROM,
            },
        )
        .unwrap();
        z.write_all(&corpus_like(3 * BLOCK)).unwrap();
        z.start_file("empty_inline", EntryOpts { est_bytes: 0 })
            .unwrap();
        z.finish().unwrap();
        let mut ar = zip::ZipArchive::new(File::open(&p).unwrap()).unwrap();
        assert_eq!(ar.len(), sizes.len() + 3);
        for i in 0..ar.len() {
            let mut v = Vec::new();
            ar.by_index(i).unwrap().read_to_end(&mut v).unwrap(); // verifies the CRC
        }
        let mut v = Vec::new();
        ar.by_name("l.xml").unwrap().read_to_end(&mut v).unwrap();
        assert_eq!(v, corpus_like(3 * BLOCK));
    }

    /// A block compresses to the same bytes whatever its worker compressed before, so a file
    /// does not depend on how the threads were scheduled.
    #[test]
    fn blocks_do_not_depend_on_earlier_ones() {
        let sheet = |from: u64, n: usize| {
            let mut v = Vec::with_capacity(n + 128);
            let mut r = from;
            while v.len() < n {
                r += 1;
                let x = (r as f64 * 0.37).sin() * 1e3;
                v.extend_from_slice(
                    format!(
                        "<c r=\"A{r}\"><v>{}</v></c><c r=\"B{r}\" t=\"s\"><v>{}</v></c><c r=\"C{r}\"><v>{x}</v></c>",
                        r * 8,
                        r % 97
                    )
                    .as_bytes(),
                );
            }
            v
        };
        let job = |i: u64, len, last| Job {
            seq: i,
            data: sheet(i * 5000, len),
            dict: sheet(i * 777, DICT),
            last,
        };
        let run = |p: &Pool, j: Job| {
            p.jobs.as_ref().unwrap().send(j).unwrap();
            p.results.recv().unwrap().out
        };
        // One worker that goes on, against a new one for every block.
        let used = Pool::new(1).unwrap();
        for i in 0..40 {
            for (len, last) in [(BLOCK + 37, false), (BLOCK / 3, true), (900, true)] {
                let new = Pool::new(1).unwrap();
                assert!(
                    run(&used, job(i, len, last)) == run(&new, job(i, len, last)),
                    "block {i} of {len} bytes"
                );
            }
        }
    }
}
