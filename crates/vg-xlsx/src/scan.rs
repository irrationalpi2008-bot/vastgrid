//! Input plumbing for the worksheet loader: a threaded inflater and a markup-unit scanner.
//!
//! Profiling a 445 MB sheet part showed that, apart from inflating, the time goes into the
//! pull parser producing ~5 events per cell and into the work done per event. This module
//! provides two pieces that let the loader avoid most of that without giving up quick-xml:
//!
//! * [`Pipe`] runs the (single-threaded) inflate on its own thread and hands out chunks through
//!   a small bounded channel, so decompression overlaps with parsing.
//! * [`Scanner`] cuts the byte stream into *units* (one markup construct or one run of text) and
//!   exposes a lookahead window, so the loader can recognise the overwhelmingly common
//!   `<c ...><v>..</v></c>` cell directly in the buffer and hand every other unit, unchanged, to
//!   quick-xml (one `Reader` over exactly that unit's bytes), which keeps its exact semantics.
use memchr::{memchr, memchr3, memmem};
use std::io::{self, Read};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

/// Size of the chunks the inflate thread produces.
const PIPE_CHUNK: usize = 256 * 1024;
/// Chunks in flight between the inflate thread and the parser (bounds the extra memory).
const PIPE_DEPTH: usize = 4;
/// Initial size of the scanner's buffer.
const SCAN_BUF: usize = 1 << 20;
/// The scanner keeps at least this many bytes of lookahead (unless the input ends), so a cell
/// element can be matched in place without worrying about refills.
pub(crate) const LOOKAHEAD: usize = 1024;
/// A markup unit (tag, comment, CDATA section ...) longer than this is reported as an error.
/// Long *text* never hits the limit: it is delivered in pieces (the caller concatenates them).
const MAX_MARKUP: usize = 64 << 20;
/// Longest run of text delivered as one unit.
const MAX_TEXT_PIECE: usize = 1 << 20;

/// Chunk reader fed by an inflate thread; see [`Pipe::spawn`].
pub(crate) struct Pipe {
    rx: Receiver<io::Result<Vec<u8>>>,
    /// Empty buffers returned to the producer for reuse.
    recycle: SyncSender<Vec<u8>>,
    cur: Vec<u8>,
    off: usize,
    done: bool,
}

impl Pipe {
    /// Spawns a scoped thread that reads `src` to its end (or error) in chunks. Dropping the
    /// returned reader stops the thread at its next send.
    pub(crate) fn spawn<'s, 'e, R: Read + Send + 's>(
        scope: &'s std::thread::Scope<'s, 'e>,
        mut src: R,
    ) -> Pipe {
        let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(PIPE_DEPTH);
        let (rtx, rrx) = sync_channel::<Vec<u8>>(PIPE_DEPTH + 2);
        scope.spawn(move || loop {
            let mut buf = rrx.try_recv().unwrap_or_default();
            buf.clear();
            buf.resize(PIPE_CHUNK, 0);
            // Fill the chunk completely (a ZIP entry reader may return short reads).
            let mut n = 0;
            let mut err = None;
            while n < buf.len() {
                match src.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
            buf.truncate(n);
            let eof = n < PIPE_CHUNK && err.is_none();
            // Deliver what was read before an error, then the error itself.
            if (n > 0 || eof) && tx.send(Ok(buf)).is_err() {
                return;
            }
            if let Some(e) = err {
                let _ = tx.send(Err(e));
                return;
            }
            if eof {
                return;
            }
        });
        Pipe {
            rx,
            recycle: rtx,
            cur: Vec::new(),
            off: 0,
            done: false,
        }
    }
}

impl Read for Pipe {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.off == self.cur.len() {
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Ok(chunk)) => {
                    let old = std::mem::replace(&mut self.cur, chunk);
                    let _ = self.recycle.try_send(old);
                    self.off = 0;
                    if self.cur.is_empty() {
                        self.done = true;
                    }
                }
                Ok(Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Err(_) => {
                    self.done = true;
                    return Ok(0);
                }
            }
        }
        let n = out.len().min(self.cur.len() - self.off);
        out[..n].copy_from_slice(&self.cur[self.off..self.off + n]);
        self.off += n;
        Ok(n)
    }
}

/// Splits a byte stream into markup units and text runs.
pub(crate) struct Scanner<R> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
}

/// Extent of one unit, relative to the buffer; resolve it with [`Scanner::slice`].
#[derive(Copy, Clone)]
pub(crate) struct Unit {
    start: usize,
    end: usize,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

impl<R: Read> Scanner<R> {
    pub(crate) fn new(r: R) -> Scanner<R> {
        Scanner {
            r,
            buf: vec![0; SCAN_BUF],
            pos: 0,
            end: 0,
            eof: false,
        }
    }

    /// Reads more input after the data at `pos..end`, compacting or growing the buffer first.
    /// Returns false at the end of the input.
    fn refill(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.end -= self.pos;
            self.pos = 0;
        }
        if self.end == self.buf.len() {
            let n = (self.buf.len() * 2).max(SCAN_BUF);
            self.buf.resize(n, 0);
        }
        loop {
            match self.r.read(&mut self.buf[self.end..]) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(false);
                }
                Ok(n) => {
                    self.end += n;
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The unread bytes, with at least [`LOOKAHEAD`] of them unless the input ends sooner.
    pub(crate) fn window(&mut self) -> io::Result<&[u8]> {
        while self.end - self.pos < LOOKAHEAD && self.refill()? {}
        Ok(&self.buf[self.pos..self.end])
    }

    /// Marks `n` bytes of the current window as consumed.
    pub(crate) fn consume(&mut self, n: usize) {
        debug_assert!(self.pos + n <= self.end);
        self.pos += n;
    }

    /// Bytes of a unit returned by [`next_unit`](Self::next_unit); valid until the next call
    /// that reads (`window` or `next_unit`).
    pub(crate) fn slice(&self, u: Unit) -> &[u8] {
        &self.buf[u.start..u.end]
    }

    /// Number of buffered bytes after `pos` (offsets below are relative to `pos`).
    fn avail(&self) -> usize {
        self.end - self.pos
    }

    /// Finds `b` at a relative offset >= `from`, reading more input as needed.
    fn find_byte(&mut self, mut from: usize, b: u8) -> io::Result<Option<usize>> {
        loop {
            if let Some(i) = memchr(b, &self.buf[self.pos + from.min(self.avail())..self.end]) {
                return Ok(Some(from.min(self.avail()) + i));
            }
            from = self.avail();
            if self.avail() > MAX_MARKUP {
                return Err(bad("xml: markup unit too long"));
            }
            if !self.refill()? {
                return Ok(None);
            }
        }
    }

    /// Finds `needle` at a relative offset >= `from`; returns the offset just past it.
    fn find_seq(&mut self, mut from: usize, needle: &[u8]) -> io::Result<Option<usize>> {
        loop {
            let start = from.min(self.avail());
            if let Some(i) = memmem::find(&self.buf[self.pos + start..self.end], needle) {
                return Ok(Some(start + i + needle.len()));
            }
            // A match may straddle the refill boundary.
            from = self.avail().saturating_sub(needle.len() - 1);
            if self.avail() > MAX_MARKUP {
                return Err(bad("xml: markup unit too long"));
            }
            if !self.refill()? {
                return Ok(None);
            }
        }
    }

    /// Relative end of a start/end/empty tag at `pos`: just past its `>`, skipping over quoted
    /// attribute values (which may contain `>`). `None` when the input ends first.
    fn find_tag_end(&mut self) -> io::Result<Option<usize>> {
        let mut from = 1;
        loop {
            let start = from.min(self.avail());
            let hay = &self.buf[self.pos + start..self.end];
            match memchr3(b'>', b'"', b'\'', hay) {
                None => {
                    from = self.avail();
                    if self.avail() > MAX_MARKUP {
                        return Err(bad("xml: markup unit too long"));
                    }
                    if !self.refill()? {
                        return Ok(None);
                    }
                }
                Some(i) => {
                    let at = start + i;
                    let c = self.buf[self.pos + at];
                    if c == b'>' {
                        return Ok(Some(at + 1));
                    }
                    // Skip to the matching quote (an unterminated one ends the unit at EOF).
                    match self.find_byte(at + 1, c)? {
                        Some(q) => from = q + 1,
                        None => return Ok(None),
                    }
                }
            }
        }
    }

    /// Returns the next unit and advances past it; `None` at the end of the input. The unit is
    /// either a run of text (up to the next `<`) or one markup construct. Input that ends in the
    /// middle of a construct yields the rest as one unit (the parser then reports the error).
    pub(crate) fn next_unit(&mut self) -> io::Result<Option<Unit>> {
        while self.avail() < 9 && self.refill()? {}
        if self.avail() == 0 {
            return Ok(None);
        }
        let len = if self.buf[self.pos] != b'<' {
            // Text. Delivered in pieces when absurdly long.
            let mut from = 0;
            loop {
                let hay = &self.buf[self.pos + from..self.end];
                if let Some(i) = memchr(b'<', hay) {
                    break from + i;
                }
                from = self.avail();
                if from >= MAX_TEXT_PIECE {
                    break from;
                }
                if !self.refill()? {
                    break self.avail();
                }
            }
        } else {
            let head = &self.buf[self.pos..self.end];
            let end = if head.starts_with(b"<!--") {
                self.find_seq(4, b"-->")?
            } else if head.starts_with(b"<![CDATA[") {
                self.find_seq(9, b"]]>")?
            } else if head.starts_with(b"<!") {
                self.find_byte(2, b'>')?.map(|i| i + 1)
            } else if head.starts_with(b"<?") {
                self.find_seq(2, b"?>")?
            } else {
                self.find_tag_end()?
            };
            end.unwrap_or(self.avail())
        };
        let u = Unit {
            start: self.pos,
            end: self.pos + len,
        };
        self.pos += len;
        Ok(Some(u))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reader that returns at most `n` bytes per call.
    struct Trickle<'a>(&'a [u8], usize);
    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(self.0.len()).min(out.len());
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    fn units(data: &[u8], step: usize) -> Vec<Vec<u8>> {
        let mut s = Scanner::new(Trickle(data, step));
        let mut out = Vec::new();
        while let Some(u) = s.next_unit().unwrap() {
            out.push(s.slice(u).to_vec());
        }
        out
    }

    #[test]
    fn splits_markup_and_text() {
        let xml = br#"<?xml version="1.0"?><a x="1>2" y='<'> hi &amp; <!-- c > --><![CDATA[a]]b>]]><b/></a>"#;
        let want: Vec<&[u8]> = vec![
            b"<?xml version=\"1.0\"?>",
            b"<a x=\"1>2\" y='<'>",
            b" hi &amp; ",
            b"<!-- c > -->",
            b"<![CDATA[a]]b>]]>",
            b"<b/>",
            b"</a>",
        ];
        for step in [1, 2, 3, 7, 1000] {
            let got = units(xml, step);
            assert_eq!(got.len(), want.len(), "step {step}");
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g.as_slice(), *w, "step {step}");
            }
        }
    }

    #[test]
    fn truncated_input_yields_rest() {
        assert_eq!(
            units(b"<a><b attr=\"x", 3),
            vec![b"<a>".to_vec(), b"<b attr=\"x".to_vec()]
        );
        assert_eq!(units(b"text only", 2), vec![b"text only".to_vec()]);
        assert!(units(b"", 2).is_empty());
    }

    #[test]
    fn long_text_is_split_and_concatenates() {
        let mut xml = b"<a>".to_vec();
        xml.extend(std::iter::repeat_n(b'x', 3 * MAX_TEXT_PIECE + 5));
        xml.extend_from_slice(b"</a>");
        let got = units(&xml, 100_000);
        assert_eq!(got.first().unwrap(), b"<a>");
        assert_eq!(got.last().unwrap(), b"</a>");
        let mid: usize = got[1..got.len() - 1].iter().map(Vec::len).sum();
        assert_eq!(mid, 3 * MAX_TEXT_PIECE + 5);
    }

    #[test]
    fn pipe_delivers_everything_in_order() {
        let data: Vec<u8> = (0..1_500_000u32).map(|i| (i % 251) as u8).collect();
        let got = std::thread::scope(|s| {
            let mut p = Pipe::spawn(s, Trickle(&data, 70_000));
            let mut v = Vec::new();
            p.read_to_end(&mut v).unwrap();
            v
        });
        assert_eq!(got, data);
    }

    #[test]
    fn pipe_forwards_errors() {
        struct Fail(bool);
        impl Read for Fail {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "boom"));
                }
                self.0 = true;
                out[..3].copy_from_slice(b"abc");
                Ok(3)
            }
        }
        std::thread::scope(|s| {
            let mut p = Pipe::spawn(s, Fail(false));
            let mut v = Vec::new();
            let e = p.read_to_end(&mut v).unwrap_err();
            assert_eq!(v, b"abc");
            assert_eq!(e.to_string(), "boom");
        });
    }

    #[test]
    fn pipe_drop_stops_producer() {
        // An endless source: the scope only ends if the producer notices the dropped reader.
        struct Endless;
        impl Read for Endless {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                out.fill(b'x');
                Ok(out.len())
            }
        }
        std::thread::scope(|s| {
            let mut p = Pipe::spawn(s, Endless);
            let mut b = [0u8; 10];
            p.read_exact(&mut b).unwrap();
            drop(p);
        });
    }
}
