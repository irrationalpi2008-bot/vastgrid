//! Rich-text runs kept from the opened file.
//!
//! A shared string or inline string with formatted runs (`<si><r><rPr>…</rPr><t>…</t></r>…`)
//! reads as its plain text. The runs themselves are kept here, as the inner XML of the item, so
//! a save can write them back for the cells the user did not edit. Everything is bounded for
//! untrusted input: runs are captured with size and depth limits (`RawCapture`), the table
//! holds at most [`MAX_ENTRIES`] distinct items and [`MAX_BYTES`] of XML, and at most
//! [`MAX_CELLS`] cells point into it. Whatever does not fit is saved as plain text and counted
//! in [`RichTable::dropped`] (the dropped-features warning).
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Entry id of a shared string whose runs were not kept.
pub(crate) const NOT_KEPT: u32 = u32::MAX;

/// XML bytes of one captured run.
pub(crate) const MAX_RUN_BYTES: usize = 8 << 10;
/// XML bytes of the runs of one string.
pub(crate) const MAX_ITEM_BYTES: usize = 64 << 10;
/// Distinct rich items kept per workbook.
pub(crate) const MAX_ENTRIES: usize = 50_000;
/// XML bytes kept per workbook.
pub(crate) const MAX_BYTES: usize = 16 << 20;
/// Cells that point into the table, per workbook.
pub(crate) const MAX_CELLS: usize = 500_000;

/// Elements that end a capture: an `<r>` holds no other run, string or cell.
pub(crate) const RUN_STOP: &[&[u8]] = &[b"r", b"si", b"is", b"c", b"row", b"sheetData"];

#[derive(Default)]
struct Inner {
    xml: Vec<Arc<str>>,
    by_xml: FxHashMap<Arc<str>, u32>,
    /// Shared-string index -> entry.
    by_sst: FxHashMap<u32, u32>,
    bytes: usize,
    cells: usize,
    dropped: usize,
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct RichTable {
    any: AtomicBool,
    inner: Mutex<Inner>,
}

impl RichTable {
    /// Whether any entry was kept (a lock-free check for the per-cell hot path).
    #[inline]
    pub fn any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Stores the runs `xml` (equal items share one entry); None when a cap is reached, which
    /// counts the string as dropped.
    pub fn add(&self, xml: &str) -> Option<u32> {
        let mut g = self.inner.lock();
        if let Some(&id) = g.by_xml.get(xml) {
            return Some(id);
        }
        if g.xml.len() >= MAX_ENTRIES || g.bytes + xml.len() > MAX_BYTES {
            return None;
        }
        let id = g.xml.len() as u32;
        let a: Arc<str> = xml.into();
        g.bytes += xml.len();
        g.xml.push(a.clone());
        g.by_xml.insert(a, id);
        drop(g);
        self.any.store(true, Ordering::Release);
        Some(id)
    }

    /// Counts a string whose formatting could not be kept.
    pub fn note_dropped(&self) {
        self.inner.lock().dropped += 1;
    }

    /// Strings whose formatting could not be kept (caps reached, malformed or oversized runs).
    pub fn dropped(&self) -> usize {
        self.inner.lock().dropped
    }

    /// Shared string `idx` is entry `id`.
    pub fn set_sst(&self, idx: u32, id: u32) {
        self.inner.lock().by_sst.insert(idx, id);
        self.any.store(true, Ordering::Release);
    }

    /// Shared string `idx` is rich but its runs were not kept: each cell using it is counted
    /// as dropped ([`NOT_KEPT`]).
    pub fn set_sst_not_kept(&self, idx: u32) {
        self.set_sst(idx, NOT_KEPT);
    }

    /// The entry of shared string `idx`, if it is rich.
    pub fn for_sst(&self, idx: u32) -> Option<u32> {
        if !self.any() {
            return None;
        }
        self.inner.lock().by_sst.get(&idx).copied()
    }

    /// Reserves one cell pointing into the table; false (counted as dropped) past the cap.
    pub fn admit_cell(&self) -> bool {
        let mut g = self.inner.lock();
        if g.cells >= MAX_CELLS {
            g.dropped += 1;
            return false;
        }
        g.cells += 1;
        true
    }

    pub fn get(&self, id: u32) -> Option<Arc<str>> {
        self.inner.lock().xml.get(id as usize).cloned()
    }
}

/// Collects the `<r>` runs of one string while its events stream by.
#[derive(Default)]
pub(crate) struct RunCollector {
    cap: Option<crate::keep::RawCapture>,
    xml: Vec<u8>,
    /// A run had formatting (`<rPr>`): the string is rich, not just split into runs.
    pub formatted: bool,
    /// A run was malformed or a limit was hit: nothing is kept for this string.
    pub bad: bool,
}

impl RunCollector {
    pub fn reset(&mut self) {
        self.cap = None;
        self.xml.clear();
        self.formatted = false;
        self.bad = false;
    }

    /// Feeds one event of the item (outside `<rPh>`). Cheap for strings without runs.
    pub fn feed(&mut self, ev: &quick_xml::events::Event<'_>) {
        use crate::keep::Capture;
        use quick_xml::events::Event;
        // Formatting seen counts even when the run is then too big to keep, so the loss is
        // reported.
        if self.cap.is_some() {
            if let Event::Start(e) | Event::Empty(e) = ev {
                if e.local_name().as_ref() == b"rPr" {
                    self.formatted = true;
                }
            }
        }
        if self.bad {
            return;
        }
        if let Some(c) = self.cap.as_mut() {
            match c.feed(ev) {
                Capture::More => {
                    if c.overflow {
                        self.bad = true;
                        self.cap = None;
                    }
                }
                Capture::Done => {
                    let out = std::mem::take(&mut c.out);
                    let overflow = c.overflow;
                    self.cap = None;
                    if overflow || self.xml.len() + out.len() > MAX_ITEM_BYTES {
                        self.bad = true;
                    } else {
                        self.formatted |= contains(&out, b"<rPr");
                        self.xml.extend_from_slice(&out);
                    }
                }
                Capture::Abort => {
                    self.cap = None;
                    self.bad = true;
                }
            }
        } else if let Event::Start(e) = ev {
            if e.local_name().as_ref() == b"r" {
                let mut c = crate::keep::RawCapture::new(MAX_RUN_BYTES, RUN_STOP);
                c.feed(ev);
                self.cap = Some(c);
            }
        }
    }

    /// A run is being captured (its text events must be fed too).
    pub fn capturing(&self) -> bool {
        self.cap.is_some()
    }

    /// The collected runs when the string is formatted and complete.
    pub fn runs(&self) -> Option<&str> {
        if self.formatted && !self.bad && self.cap.is_none() {
            std::str::from_utf8(&self.xml).ok()
        } else {
            None
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_shared_and_capped() {
        let t = RichTable::default();
        assert!(!t.any());
        let a = t.add("<r><t>a</t></r>").unwrap();
        assert_eq!(t.add("<r><t>a</t></r>"), Some(a));
        assert!(t.any());
        assert_eq!(t.get(a).as_deref(), Some("<r><t>a</t></r>"));
        let big = "x".repeat(MAX_BYTES);
        assert_eq!(t.add(&big), None);
        assert_eq!(t.dropped(), 0, "callers count the cells");
        t.set_sst(7, a);
        assert_eq!(t.for_sst(7), Some(a));
        assert_eq!(t.for_sst(8), None);
    }

    #[test]
    fn cell_cap() {
        let t = RichTable::default();
        for _ in 0..MAX_CELLS {
            assert!(t.admit_cell());
        }
        assert!(!t.admit_cell());
        assert_eq!(t.dropped(), 1);
    }
}
