//! Cell search: delegates to `TableSource::byte_search` when the source offers it, else scans
//! cells in parallel chunks. Hits are appended in row-major discovery order.
use crate::shown::Needle;
use crate::{cell, CellRules, CharSet};
use aho_corasick::AhoCorasick;
use memchr::memmem;
use rayon::prelude::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellRef, Col, JobCtl, Notifier, Raw, Result, SearchQuery, TableSource};

const CHUNK: u64 = 1 << 16;
const WAKE_EVERY: Duration = Duration::from_millis(33);

/// Compiled search needle.
pub struct Matcher {
    q: SearchQuery,
    finder: memmem::Finder<'static>,
    ac: Option<AhoCorasick>,
    lower: String,
}

impl Matcher {
    pub fn new(q: &SearchQuery) -> Matcher {
        let ac = (!q.case_sensitive && q.needle.is_ascii())
            .then(|| {
                AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .build([q.needle.as_str()])
                    .ok()
            })
            .flatten();
        let mut lower = String::new();
        cell::lower_into(&q.needle, &mut lower);
        Matcher {
            q: q.clone(),
            finder: memmem::Finder::new(q.needle.as_bytes()).into_owned(),
            ac,
            lower,
        }
    }

    pub fn matches_text(&self, text: &str, lbuf: &mut String) -> bool {
        if self.q.needle.is_empty() {
            return false;
        }
        if self.q.whole_cell {
            return if self.q.case_sensitive {
                text == self.q.needle
            } else {
                cell::eq_ci(text, &self.q.needle)
            };
        }
        if self.q.case_sensitive {
            self.finder.find(text.as_bytes()).is_some()
        } else if let Some(ac) = &self.ac {
            ac.is_match(text)
        } else {
            cell::lower_into(text, lbuf).contains(self.lower.as_str())
        }
    }

    pub fn matches(&self, raw: &Raw<'_>, buf: &mut String, lbuf: &mut String) -> bool {
        if cell::is_blank(raw) {
            return false;
        }
        let text = cell::raw_text(raw, buf);
        self.matches_text(text, lbuf)
    }
}

/// Appends hits and wakes the UI at most ~30 times per second.
pub(crate) struct Sink<'a> {
    pub push: &'a dyn Fn(&[CellRef]),
    pub notify: &'a dyn Notifier,
    last: Instant,
}

impl<'a> Sink<'a> {
    pub fn new(push: &'a dyn Fn(&[CellRef]), notify: &'a dyn Notifier) -> Self {
        Sink {
            push,
            notify,
            last: Instant::now() - WAKE_EVERY,
        }
    }
    pub fn emit(&mut self, hits: &[CellRef]) {
        if hits.is_empty() {
            return;
        }
        (self.push)(hits);
        if self.last.elapsed() >= WAKE_EVERY {
            self.last = Instant::now();
            self.notify.wake();
        }
    }
}

pub(crate) fn search_blocking(
    src: Arc<dyn TableSource>,
    q: SearchQuery,
    rules: &dyn CellRules,
    sink: &mut Sink<'_>,
    ctl: &JobCtl,
) -> Result<()> {
    if q.needle.is_empty() {
        return Ok(());
    }
    let mut pending: Vec<CellRef> = Vec::new();
    let mut last_flush = Instant::now();
    let fast = src.byte_search(&q, ctl.cancel_token(), &mut |row, col| {
        pending.push(CellRef { row, col });
        if pending.len() >= 4096 || last_flush.elapsed() >= WAKE_EVERY {
            sink.emit(&pending);
            pending.clear();
            last_flush = Instant::now();
        }
    });
    if let Some(r) = fast {
        sink.emit(&pending);
        return r;
    }

    let info = src.info();
    let cols: std::ops::Range<Col> = match q.col {
        Some(c) => c..c + 1,
        None => 0..info.cols,
    };
    let m = Matcher::new(&q);
    let needle = Needle::new(&q.needle, CharSet::of(&q.needle), rules.formats());
    let rows = info.rows;
    ctl.set_total(rows);
    let chunks: Vec<std::ops::Range<u64>> = (0..rows.div_ceil(CHUNK))
        .map(|i| i * CHUNK..((i + 1) * CHUNK).min(rows))
        .collect();
    let wave = rayon::current_num_threads().max(1) * 2;
    for w in chunks.chunks(wave) {
        let found: Vec<Result<Vec<CellRef>>> = w
            .par_iter()
            .map(|range| {
                ctl.check()?;
                let (mut buf, mut lbuf, mut text) = (String::new(), String::new(), String::new());
                let mut hits = Vec::new();
                src.read(range.clone(), cols.clone(), &mut |row, cells| {
                    for (i, raw) in cells.iter().enumerate() {
                        let col = cols.start + i as Col;
                        let hit = m.matches(raw, &mut buf, &mut lbuf)
                            // The raw text of a number is in `buf` now.
                            || (needle.shown(rules, (row, col), raw, &buf, &mut text)
                                && m.matches_text(&text, &mut lbuf));
                        if hit {
                            hits.push(CellRef { row, col });
                        }
                    }
                })?;
                ctl.add(range.end - range.start);
                Ok(hits)
            })
            .collect();
        for f in found {
            sink.emit(&f?);
        }
        ctl.check()?;
    }
    Ok(())
}
