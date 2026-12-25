//! Column statistics with fixed-memory mergeable accumulators, and the status-bar range summary.
use crate::index::{self, Base, RowSet};
use crate::{cell, CellRules};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use std::cmp::Ordering;
use std::hash::Hasher;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtOrd};
use std::sync::{Arc, Mutex};
use vg_core::{
    CellRange, Col, ColType, ColumnStats, ErrorKind, HistBin, JobCtl, RangeSummary, Raw, Result,
    Row, RowMap, TableSource, Value,
};

const CHUNK: u64 = 1 << 16;
/// Distinct values are counted exactly up to this many, then estimated with HyperLogLog.
pub const DISTINCT_EXACT_MAX: usize = 1 << 20;
/// Quantiles/histogram are exact while a column has at most this many numbers.
pub const QUANTILE_EXACT_MAX: usize = 100_000;
const TOP_K: usize = 256;
const HLL_P: u32 = 14;
const HIST_BINS: usize = 20;
/// Range summaries scan at most this many cells exactly; beyond that rows are sampled.
pub const SUMMARY_CELL_CAP: u64 = 50_000_000;

/// Exact distinct-value set shared by all accumulators of one stats job: hash-sharded, so the
/// exact limit applies to the whole column (not per thread) and memory stays at one set of at
/// most `DISTINCT_EXACT_MAX` hashes, however many threads run.
pub struct ExactDistinct {
    shards: Vec<Mutex<FxHashSet<u64>>>,
    total: AtomicUsize,
    over: AtomicBool,
    cap: usize,
}

const SHARD_BITS: u32 = 6;
const DISTINCT_BATCH: usize = 4096;

impl ExactDistinct {
    /// A set that gives up (and frees itself) once more than `cap` distinct hashes arrive.
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(ExactDistinct {
            shards: (0..1 << SHARD_BITS)
                .map(|_| Mutex::new(FxHashSet::default()))
                .collect(),
            total: AtomicUsize::new(0),
            over: AtomicBool::new(false),
            cap,
        })
    }

    fn insert_batch(&self, batch: &mut Vec<u64>) {
        if self.over.load(AtOrd::Relaxed) {
            batch.clear();
            return;
        }
        batch.sort_unstable_by_key(|h| h >> (64 - SHARD_BITS));
        let mut i = 0;
        while i < batch.len() {
            let shard = (batch[i] >> (64 - SHARD_BITS)) as usize;
            let mut j = i;
            while j < batch.len() && (batch[j] >> (64 - SHARD_BITS)) as usize == shard {
                j += 1;
            }
            let added = match self.shards[shard].lock() {
                Ok(mut set) => batch[i..j].iter().filter(|&&h| set.insert(h)).count(),
                Err(_) => {
                    self.over.store(true, AtOrd::Relaxed);
                    0
                }
            };
            if self.total.fetch_add(added, AtOrd::Relaxed) + added > self.cap {
                self.give_up();
                break;
            }
            i = j;
        }
        batch.clear();
    }

    fn give_up(&self) {
        self.over.store(true, AtOrd::Relaxed);
        for s in &self.shards {
            if let Ok(mut set) = s.lock() {
                *set = FxHashSet::default();
            }
        }
    }

    /// The exact count, or `None` once the limit was exceeded.
    pub fn count(&self) -> Option<u64> {
        (!self.over.load(AtOrd::Relaxed)).then(|| self.total.load(AtOrd::Relaxed) as u64)
    }
}

fn mix(mut h: u64) -> u64 {
    // splitmix64 finaliser: FxHash has weak low bits, HyperLogLog needs uniform ones.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58476d1ce4e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d049bb133111eb);
    h ^ (h >> 31)
}

/// HyperLogLog with 2^14 registers (~0.8% standard error).
#[derive(Clone)]
pub struct Hll {
    reg: Vec<u8>,
}

impl Default for Hll {
    fn default() -> Self {
        Hll {
            reg: vec![0; 1 << HLL_P],
        }
    }
}

impl Hll {
    pub fn add(&mut self, h: u64) {
        let idx = (h >> (64 - HLL_P)) as usize;
        let rest = (h << HLL_P) | (1 << (HLL_P - 1));
        let rank = rest.leading_zeros() as u8 + 1;
        if self.reg[idx] < rank {
            self.reg[idx] = rank;
        }
    }
    pub fn merge(&mut self, o: &Hll) {
        for (a, b) in self.reg.iter_mut().zip(&o.reg) {
            *a = (*a).max(*b);
        }
    }
    pub fn estimate(&self) -> u64 {
        let m = self.reg.len() as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let sum: f64 = self.reg.iter().map(|&r| 2f64.powi(-(r as i32))).sum();
        let raw = alpha * m * m / sum;
        let zeros = self.reg.iter().filter(|&&r| r == 0).count();
        let est = if raw <= 2.5 * m && zeros > 0 {
            m * (m / zeros as f64).ln()
        } else {
            raw
        };
        est.round() as u64
    }
}

/// Merging t-digest (Dunning) with the k1-style size bound 4·n·q(1-q)/δ.
#[derive(Clone, Default)]
pub struct TDigest {
    cents: Vec<(f64, f64)>,
    buf: Vec<f64>,
    total: f64,
}

const TD_COMPRESSION: f64 = 200.0;

impl TDigest {
    pub fn add(&mut self, x: f64) {
        self.buf.push(x);
        if self.buf.len() >= 4096 {
            self.compress();
        }
    }
    pub fn merge(&mut self, o: &TDigest) {
        self.cents.extend_from_slice(&o.cents);
        self.buf.extend_from_slice(&o.buf);
        self.total += o.total;
        self.compress();
    }
    pub fn compress(&mut self) {
        let mut all: Vec<(f64, f64)> = std::mem::take(&mut self.cents);
        self.total += self.buf.len() as f64;
        all.extend(self.buf.drain(..).map(|x| (x, 1.0)));
        if all.is_empty() {
            return;
        }
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total = self.total;
        let mut out = Vec::with_capacity(TD_COMPRESSION as usize * 2);
        let mut cur = all[0];
        let mut so_far = 0.0;
        for &(m, w) in &all[1..] {
            let q = (so_far + (cur.1 + w) / 2.0) / total;
            let limit = (4.0 * total * q * (1.0 - q) / TD_COMPRESSION).max(1.0);
            if cur.1 + w <= limit {
                let nw = cur.1 + w;
                cur = (cur.0 + (m - cur.0) * w / nw, nw);
            } else {
                so_far += cur.1;
                out.push(cur);
                cur = (m, w);
            }
        }
        out.push(cur);
        self.cents = out;
    }
    pub fn count(&self) -> f64 {
        self.total + self.buf.len() as f64
    }
    /// Quantile `p` in 0..=1, clamped to [lo, hi].
    pub fn quantile(&mut self, p: f64, lo: f64, hi: f64) -> f64 {
        self.compress();
        let c = &self.cents;
        if c.is_empty() {
            return f64::NAN;
        }
        let target = p * self.total;
        let mut cum = 0.0;
        let mut prev: Option<(f64, f64)> = None; // (center position, mean)
        for &(m, w) in c {
            let center = cum + w / 2.0;
            if target <= center {
                let v = match prev {
                    None => lo + (m - lo) * (target / center.max(f64::MIN_POSITIVE)).min(1.0),
                    Some((pc, pm)) => pm + (m - pm) * (target - pc) / (center - pc),
                };
                return v.clamp(lo, hi);
            }
            prev = Some((center, m));
            cum += w;
        }
        let (pc, pm) = prev.unwrap_or((0.0, hi));
        let rem = self.total - pc;
        (pm + (hi - pm) * ((target - pc) / rem.max(f64::MIN_POSITIVE)).min(1.0)).clamp(lo, hi)
    }
    /// Approximate fraction of values <= x.
    pub fn cdf(&mut self, x: f64, lo: f64, hi: f64) -> f64 {
        self.compress();
        if x < lo {
            return 0.0;
        }
        if x >= hi {
            return 1.0;
        }
        let mut cum = 0.0;
        let mut prev = (0.0, lo);
        for &(m, w) in &self.cents {
            let center = cum + w / 2.0;
            if x < m {
                let span = m - prev.1;
                let f = if span > 0.0 { (x - prev.1) / span } else { 1.0 };
                return ((prev.0 + (center - prev.0) * f) / self.total).clamp(0.0, 1.0);
            }
            prev = (center, m);
            cum += w;
        }
        let span = hi - prev.1;
        let f = if span > 0.0 { (x - prev.1) / span } else { 1.0 };
        ((prev.0 + (self.total - prev.0) * f) / self.total).clamp(0.0, 1.0)
    }
}

/// Excel QUARTILE.INC / PERCENTILE.INC on sorted values.
pub fn percentile_inc(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let pos = p * (n - 1) as f64;
    let i = pos.floor() as usize;
    if i + 1 >= n {
        return sorted[n - 1];
    }
    sorted[i] + (sorted[i + 1] - sorted[i]) * (pos - i as f64)
}

/// Welford running moments, merged with Chan's formula.
#[derive(Clone, Copy, Default, Debug)]
pub struct Moments {
    pub n: u64,
    pub mean: f64,
    pub m2: f64,
}

impl Moments {
    pub fn add(&mut self, x: f64) {
        self.n += 1;
        let d = x - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (x - self.mean);
    }
    pub fn merge(&mut self, o: &Moments) {
        if o.n == 0 {
            return;
        }
        if self.n == 0 {
            *self = *o;
            return;
        }
        let n = (self.n + o.n) as f64;
        let d = o.mean - self.mean;
        self.mean += d * o.n as f64 / n;
        self.m2 += o.m2 + d * d * self.n as f64 * o.n as f64 / n;
        self.n += o.n;
    }
    /// Sample standard deviation (STDEV.S); None below two values.
    pub fn stddev(&self) -> Option<f64> {
        (self.n >= 2).then(|| (self.m2 / (self.n - 1) as f64).max(0.0).sqrt())
    }
}

/// Misra-Gries heavy hitters with `TOP_K` counters (exact while distinct <= TOP_K).
#[derive(Clone)]
pub struct TopK<K: std::hash::Hash + Eq + Clone = Box<str>> {
    map: FxHashMap<K, u64>,
}

impl<K: std::hash::Hash + Eq + Clone> Default for TopK<K> {
    fn default() -> Self {
        TopK {
            map: FxHashMap::default(),
        }
    }
}

impl<K: std::hash::Hash + Eq + Clone> TopK<K> {
    /// Counts `key` (`make` builds the owned key only when it is new).
    pub fn add_with<Q>(&mut self, key: &Q, c: u64, make: impl FnOnce(&Q) -> K)
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        if let Some(v) = self.map.get_mut(key) {
            *v += c;
            return;
        }
        self.map.insert(make(key), c);
        if self.map.len() > TOP_K {
            self.shrink();
        }
    }
    fn shrink(&mut self) {
        let mut counts: Vec<u64> = self.map.values().copied().collect();
        let cut_at = counts.len() - TOP_K - 1;
        let (_, cut, _) = counts.select_nth_unstable(cut_at);
        let cut = *cut;
        self.map.retain(|_, v| {
            *v = v.saturating_sub(cut);
            *v > 0
        });
    }
    pub fn merge(&mut self, o: &TopK<K>) {
        for (k, &c) in &o.map {
            *self.map.entry(k.clone()).or_insert(0) += c;
        }
        if self.map.len() > TOP_K {
            self.shrink();
        }
    }
    /// Counters, highest first.
    pub fn entries(&self) -> Vec<(K, u64)> {
        let mut v: Vec<(K, u64)> = self.map.iter().map(|(k, &c)| (k.clone(), c)).collect();
        v.sort_by_key(|b| std::cmp::Reverse(b.1));
        v
    }
}

impl TopK<Box<str>> {
    pub fn add(&mut self, key: &str, c: u64) {
        self.add_with(key, c, |k: &str| k.into());
    }
    pub fn top(&self, n: usize) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = self.map.iter().map(|(k, &c)| (k.to_string(), c)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(n);
        v
    }
}

enum Quant {
    Exact(Vec<f64>),
    Digest(TDigest),
}

/// Per-thread mergeable column accumulator.
pub struct StatsAcc {
    blanks: u64,
    numeric: u64,
    text: u64,
    bools: u64,
    errors: u64,
    sum: f64,
    moments: Moments,
    nmin: f64,
    nmax: f64,
    tmin: Option<String>,
    tmax: Option<String>,
    bmin: Option<bool>,
    bmax: Option<bool>,
    emin: Option<ErrorKind>,
    emax: Option<ErrorKind>,
    exact: Arc<ExactDistinct>,
    pending: Vec<u64>,
    hll: Hll,
    quant: Quant,
    top: TopK,
    ntop: TopK<u64>,
    min_len: u32,
    max_len: u32,
    lbuf: String,
}

impl StatsAcc {
    pub fn new(exact: Arc<ExactDistinct>) -> Self {
        StatsAcc {
            blanks: 0,
            numeric: 0,
            text: 0,
            bools: 0,
            errors: 0,
            sum: 0.0,
            moments: Moments::default(),
            nmin: f64::INFINITY,
            nmax: f64::NEG_INFINITY,
            tmin: None,
            tmax: None,
            bmin: None,
            bmax: None,
            emin: None,
            emax: None,
            exact,
            pending: Vec::new(),
            hll: Hll::default(),
            quant: Quant::Exact(Vec::new()),
            top: TopK::default(),
            ntop: TopK::default(),
            min_len: u32::MAX,
            max_len: 0,
            lbuf: String::new(),
        }
    }

    fn distinct(&mut self, h: u64) {
        let h = mix(h);
        self.hll.add(h);
        self.pending.push(h);
        if self.pending.len() >= DISTINCT_BATCH {
            self.flush_distinct();
        }
    }

    /// Hands buffered hashes to the shared exact set.
    pub fn flush_distinct(&mut self) {
        if !self.pending.is_empty() {
            self.exact.insert_batch(&mut self.pending);
        }
    }

    /// Counts a cell, as the number `number` when it is one.
    pub fn add(&mut self, raw: &Raw<'_>, number: Option<f64>) {
        if cell::is_blank(raw) {
            self.blanks += 1;
            return;
        }
        let mut h = FxHasher::default();
        if let Some(x) = number {
            self.numeric += 1;
            self.sum += x;
            self.moments.add(x);
            self.nmin = self.nmin.min(x);
            self.nmax = self.nmax.max(x);
            match &mut self.quant {
                Quant::Exact(v) => {
                    v.push(x);
                    if v.len() > QUANTILE_EXACT_MAX {
                        let mut d = TDigest::default();
                        for &y in v.iter() {
                            d.add(y);
                        }
                        self.quant = Quant::Digest(d);
                    }
                }
                Quant::Digest(d) => d.add(x),
            }
            h.write_u8(0);
            h.write_u64(if x == 0.0 { 0 } else { x.to_bits() });
            self.distinct(h.finish());
            self.ntop
                .add_with(&if x == 0.0 { 0 } else { x.to_bits() }, 1, |b| *b);
            return;
        }
        match raw {
            Raw::Text(s) => {
                self.text += 1;
                let len = s.chars().count() as u32;
                self.min_len = self.min_len.min(len);
                self.max_len = self.max_len.max(len);
                if self
                    .tmin
                    .as_deref()
                    .is_none_or(|m| cell::cmp_text(s, m) == Ordering::Less)
                {
                    self.tmin = Some(s.to_string());
                }
                if self
                    .tmax
                    .as_deref()
                    .is_none_or(|m| cell::cmp_text(s, m) != Ordering::Less)
                {
                    self.tmax = Some(s.to_string());
                }
                h.write_u8(1);
                h.write(cell::lower_into(s, &mut self.lbuf).as_bytes());
                self.distinct(h.finish());
                self.top.add(s, 1);
            }
            Raw::Bool(b) => {
                self.bools += 1;
                self.bmin = Some(self.bmin.map_or(*b, |m| m & *b));
                self.bmax = Some(self.bmax.map_or(*b, |m| m | *b));
                h.write_u8(2);
                h.write_u8(*b as u8);
                self.distinct(h.finish());
                self.top.add(if *b { "TRUE" } else { "FALSE" }, 1);
            }
            Raw::Error(e) => {
                self.errors += 1;
                // All errors rank equal (Excel): min is the first one seen, max the last.
                self.emin.get_or_insert(*e);
                self.emax = Some(*e);
                h.write_u8(3);
                h.write(e.as_str().as_bytes());
                self.distinct(h.finish());
                self.top.add(e.as_str(), 1);
            }
            _ => {}
        }
    }

    pub fn merge(mut self, o: StatsAcc) -> StatsAcc {
        self.blanks += o.blanks;
        self.numeric += o.numeric;
        self.text += o.text;
        self.bools += o.bools;
        self.errors += o.errors;
        self.sum += o.sum;
        self.moments.merge(&o.moments);
        self.nmin = self.nmin.min(o.nmin);
        self.nmax = self.nmax.max(o.nmax);
        // `o` covers rows after `self`: ties keep the earlier min and the later max.
        if let Some(t) = o.tmin {
            if self
                .tmin
                .as_deref()
                .is_none_or(|m| cell::cmp_text(&t, m) == Ordering::Less)
            {
                self.tmin = Some(t);
            }
        }
        if let Some(t) = o.tmax {
            if self
                .tmax
                .as_deref()
                .is_none_or(|m| cell::cmp_text(&t, m) != Ordering::Less)
            {
                self.tmax = Some(t);
            }
        }
        for b in [o.bmin, o.bmax].into_iter().flatten() {
            self.bmin = Some(self.bmin.map_or(b, |m| m & b));
            self.bmax = Some(self.bmax.map_or(b, |m| m | b));
        }
        self.emin = self.emin.or(o.emin);
        self.emax = o.emax.or(self.emax);
        self.pending.extend(o.pending);
        self.flush_distinct();
        self.hll.merge(&o.hll);
        self.quant = match (
            std::mem::replace(&mut self.quant, Quant::Exact(vec![])),
            o.quant,
        ) {
            (Quant::Exact(mut a), Quant::Exact(b)) if a.len() + b.len() <= QUANTILE_EXACT_MAX => {
                a.extend(b);
                Quant::Exact(a)
            }
            (a, b) => {
                let to_d = |q: Quant| match q {
                    Quant::Digest(d) => d,
                    Quant::Exact(v) => {
                        let mut d = TDigest::default();
                        for x in v {
                            d.add(x);
                        }
                        d
                    }
                };
                let mut d = to_d(a);
                d.merge(&to_d(b));
                Quant::Digest(d)
            }
        };
        self.top.merge(&o.top);
        self.ntop.merge(&o.ntop);
        self.min_len = self.min_len.min(o.min_len);
        self.max_len = self.max_len.max(o.max_len);
        self
    }

    pub fn finish(mut self) -> ColumnStats {
        self.flush_distinct();
        let count = self.numeric + self.text + self.bools + self.errors;
        let kinds = [self.numeric, self.text, self.bools]
            .iter()
            .filter(|&&n| n > 0)
            .count();
        let inferred = if count == 0 {
            ColType::Empty
        } else if kinds > 1 {
            ColType::Mixed
        } else if self.numeric > 0 {
            ColType::Number
        } else if self.text > 0 {
            ColType::Text
        } else if self.bools > 0 {
            ColType::Bool
        } else {
            ColType::Mixed
        };
        let min = if self.numeric > 0 {
            Some(Value::Number(self.nmin))
        } else if let Some(t) = &self.tmin {
            Some(Value::Text(t.as_str().into()))
        } else if let Some(b) = self.bmin {
            Some(Value::Bool(b))
        } else {
            self.emin.map(Value::Error)
        };
        let max = if let Some(e) = self.emax {
            Some(Value::Error(e))
        } else if let Some(b) = self.bmax {
            Some(Value::Bool(b))
        } else if let Some(t) = &self.tmax {
            Some(Value::Text(t.as_str().into()))
        } else {
            (self.numeric > 0).then_some(Value::Number(self.nmax))
        };
        let (distinct, distinct_exact) = match self.exact.count() {
            Some(n) => (n, true),
            None => (self.hll.estimate().min(count), false),
        };
        let (lo, hi) = (self.nmin, self.nmax);
        let mut quantiles = None;
        let mut hist = Vec::new();
        if self.numeric > 0 {
            let width = (hi - lo) / HIST_BINS as f64;
            let bin = |i: usize| {
                let a = lo + width * i as f64;
                let b = if i + 1 == HIST_BINS {
                    hi
                } else {
                    lo + width * (i + 1) as f64
                };
                (a, b)
            };
            match self.quant {
                Quant::Exact(mut v) => {
                    v.sort_by(f64::total_cmp);
                    let q = [0.0, 0.25, 0.5, 0.75, 1.0].map(|p| percentile_inc(&v, p));
                    quantiles = Some(q);
                    let mut counts = [0u64; HIST_BINS];
                    for &x in &v {
                        let i = if width > 0.0 {
                            (((x - lo) / width) as usize).min(HIST_BINS - 1)
                        } else {
                            0
                        };
                        counts[i] += 1;
                    }
                    hist = (0..HIST_BINS)
                        .map(|i| {
                            let (a, b) = bin(i);
                            HistBin {
                                lo: a,
                                hi: b,
                                count: counts[i],
                            }
                        })
                        .collect();
                }
                Quant::Digest(mut d) => {
                    let mut q = [0.0, 0.25, 0.5, 0.75, 1.0].map(|p| d.quantile(p, lo, hi));
                    q[0] = lo;
                    q[4] = hi;
                    quantiles = Some(q);
                    let n = self.numeric;
                    let mut assigned = 0u64;
                    let mut prev_cdf = 0.0;
                    for i in 0..HIST_BINS {
                        let (a, b) = bin(i);
                        let c = if i + 1 == HIST_BINS {
                            n - assigned
                        } else {
                            let cdf = if width > 0.0 { d.cdf(b, lo, hi) } else { 1.0 };
                            let c = (((cdf - prev_cdf) * n as f64).round().max(0.0) as u64)
                                .min(n - assigned);
                            prev_cdf = cdf;
                            c
                        };
                        assigned += c;
                        hist.push(HistBin {
                            lo: a,
                            hi: b,
                            count: c,
                        });
                    }
                }
            }
        }
        let mut top = self.top.top(10);
        for (bits, c) in self.ntop.entries().into_iter().take(10) {
            let mut s = String::new();
            cell::write_num(&mut s, f64::from_bits(bits));
            top.push((s, c));
        }
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(10);
        ColumnStats {
            inferred,
            count,
            blanks: self.blanks,
            numeric: self.numeric,
            text: self.text,
            bools: self.bools,
            errors: self.errors,
            min,
            max,
            sum: self.sum,
            mean: (self.numeric > 0).then_some(self.moments.mean),
            stddev: self.moments.stddev(),
            distinct,
            distinct_exact,
            quantiles,
            top,
            hist,
            min_len: if self.min_len == u32::MAX {
                0
            } else {
                self.min_len
            },
            max_len: self.max_len,
            partial: false,
        }
    }
}

/// Rows of a view, as ascending source-row chunks plus optional membership.
struct ViewRows {
    universe: u64,
    members: Option<RowSet>,
    base: Base,
}

impl ViewRows {
    fn new(view: &RowMap, src_rows: u64, ctl: &JobCtl) -> Result<ViewRows> {
        let base = index::classify(view);
        let mut universe = base.universe(src_rows);
        let members = match &base {
            Base::Ordered(m) => {
                let mut max = 0;
                for i in 0..m.len() {
                    if i % (1 << 16) == 0 {
                        ctl.check()?;
                    }
                    max = max.max(m.get(i));
                }
                universe = universe.max(if m.is_empty() { 0 } else { max + 1 });
                Some(index::membership(&**m, universe))
            }
            _ => None,
        };
        Ok(ViewRows {
            universe,
            members,
            base,
        })
    }
    fn set(&self) -> Option<&RowSet> {
        self.members.as_ref().or_else(|| self.base.set())
    }
    fn chunks(&self) -> Vec<Range<Row>> {
        let mut out = Vec::new();
        let mut s = 0;
        while s < self.universe {
            let e = (s + CHUNK).min(self.universe);
            if self.set().is_none_or(|m| m.rank(e) > m.rank(s)) {
                out.push(s..e);
            }
            s = e;
        }
        out
    }
}

pub(crate) fn column_stats_blocking(
    src: Arc<dyn TableSource>,
    view: RowMap,
    col: Col,
    rules: &dyn CellRules,
    ctl: &JobCtl,
) -> Result<ColumnStats> {
    let vr = ViewRows::new(&view, src.info().rows, ctl)?;
    let chunks = vr.chunks();
    ctl.set_total(chunks.iter().map(|r| r.end - r.start).sum());
    let exact = ExactDistinct::new(DISTINCT_EXACT_MAX);
    let acc = chunks
        .par_iter()
        .try_fold(
            || StatsAcc::new(exact.clone()),
            |mut acc, range| -> Result<StatsAcc> {
                ctl.check()?;
                let set = vr.set();
                src.scan_col(col, range.clone(), ctl.cancel_token(), &mut |r, raw| {
                    if set.is_none_or(|m| m.contains(r)) {
                        acc.add(raw, rules.number(r, col, raw));
                    }
                })?;
                acc.flush_distinct();
                ctl.add(range.end - range.start);
                Ok(acc)
            },
        )
        .try_reduce(|| StatsAcc::new(exact.clone()), |a, b| Ok(a.merge(b)))?;
    let mut stats = acc.finish();
    // Rows of the view the source does not have (e.g. still loading) count as blanks.
    let seen = stats.count + stats.blanks;
    let want = match &vr.base {
        Base::All(n) => *n,
        b => b.len(),
    };
    stats.blanks += want.saturating_sub(seen);
    Ok(stats)
}

#[derive(Default)]
struct SumAcc {
    count: u64,
    numeric: u64,
    sum: f64,
    min: Option<f64>,
    max: Option<f64>,
}

impl SumAcc {
    fn add(&mut self, raw: &Raw<'_>, number: Option<f64>) {
        if cell::is_blank(raw) {
            return;
        }
        self.count += 1;
        if let Some(x) = number {
            self.numeric += 1;
            self.sum += x;
            self.min = Some(self.min.map_or(x, |m| m.min(x)));
            self.max = Some(self.max.map_or(x, |m| m.max(x)));
        }
    }
    fn merge(mut self, o: SumAcc) -> SumAcc {
        self.count += o.count;
        self.numeric += o.numeric;
        self.sum += o.sum;
        self.min = match (self.min, o.min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.max = match (self.max, o.max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self
    }
}

pub(crate) fn range_summary_blocking(
    src: Arc<dyn TableSource>,
    view: RowMap,
    range: CellRange,
    rules: &dyn CellRules,
    ctl: &JobCtl,
) -> Result<RangeSummary> {
    let vlen = view.len();
    if vlen == 0 || range.r0 >= vlen {
        return Ok(RangeSummary::default());
    }
    let r1 = range.r1.min(vlen - 1);
    let rows = r1 - range.r0 + 1;
    let ncols = range.cols() as u64;
    let cells = rows.saturating_mul(ncols);
    let step = cells.div_ceil(SUMMARY_CELL_CAP).max(1);
    let approximate = step > 1;
    let sampled: u64 = rows.div_ceil(step);
    ctl.set_total(sampled);
    let cols = range.c0..range.c1 + 1;
    let nchunks = sampled.div_ceil(CHUNK);
    let acc = (0..nchunks)
        .into_par_iter()
        .try_fold(SumAcc::default, |mut acc, ci| -> Result<SumAcc> {
            ctl.check()?;
            let k0 = ci * CHUNK;
            let k1 = ((ci + 1) * CHUNK).min(sampled);
            let mut src_rows: Vec<Row> = (k0..k1).map(|k| view.get(range.r0 + k * step)).collect();
            src_rows.sort_unstable();
            // Read maximal runs of consecutive source rows.
            let mut i = 0;
            while i < src_rows.len() {
                let mut j = i + 1;
                while j < src_rows.len() && src_rows[j] == src_rows[j - 1] + 1 {
                    j += 1;
                }
                src.read(
                    src_rows[i]..src_rows[j - 1] + 1,
                    cols.clone(),
                    &mut |r, cells| {
                        for (raw, c) in cells.iter().zip(cols.clone()) {
                            acc.add(raw, rules.number(r, c, raw));
                        }
                    },
                )?;
                i = j;
            }
            ctl.add(k1 - k0);
            Ok(acc)
        })
        .try_reduce(SumAcc::default, |a, b| Ok(a.merge(b)))?;
    let scale = |n: u64| {
        if approximate {
            n.saturating_mul(step)
        } else {
            n
        }
    };
    Ok(RangeSummary {
        count: scale(acc.count),
        numeric: scale(acc.numeric),
        sum: if approximate {
            acc.sum * step as f64
        } else {
            acc.sum
        },
        min: acc.min,
        max: acc.max,
        approximate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moments_merge_matches_sequential() {
        let xs: Vec<f64> = (0..1000).map(|i| (i as f64 * 0.37).sin() * 100.0).collect();
        let mut all = Moments::default();
        xs.iter().for_each(|&x| all.add(x));
        let (mut a, mut b) = (Moments::default(), Moments::default());
        xs[..333].iter().for_each(|&x| a.add(x));
        xs[333..].iter().for_each(|&x| b.add(x));
        a.merge(&b);
        assert_eq!(a.n, all.n);
        assert!((a.mean - all.mean).abs() < 1e-9);
        assert!((a.stddev().unwrap() - all.stddev().unwrap()).abs() < 1e-9);
    }

    #[test]
    fn hll_estimates_within_few_percent() {
        let mut h = Hll::default();
        for i in 0..200_000u64 {
            h.add(mix(i));
        }
        let e = h.estimate() as f64;
        assert!((e - 200_000.0).abs() / 200_000.0 < 0.03, "{e}");
        let mut small = Hll::default();
        for i in 0..100u64 {
            small.add(mix(i));
        }
        assert!((small.estimate() as i64 - 100).abs() <= 2);
    }

    #[test]
    fn tdigest_quantiles_are_close() {
        let mut d = TDigest::default();
        let n = 200_000;
        for i in 0..n {
            d.add(((i * 7919) % n) as f64);
        }
        for p in [0.01, 0.25, 0.5, 0.75, 0.99] {
            let q = d.quantile(p, 0.0, (n - 1) as f64);
            let want = p * (n - 1) as f64;
            assert!((q - want).abs() < n as f64 * 0.01, "p={p} q={q}");
        }
        let c = d.cdf(n as f64 / 2.0, 0.0, (n - 1) as f64);
        assert!((c - 0.5).abs() < 0.01);
    }

    #[test]
    fn topk_is_exact_for_few_values_and_keeps_heavy_hitters() {
        let mut t = TopK::default();
        for i in 0..10_000u64 {
            let k = if i % 3 == 0 {
                "heavy".to_string()
            } else {
                format!("v{i}")
            };
            t.add(&k, 1);
        }
        let top = t.top(1);
        assert_eq!(top[0].0, "heavy");
        let mut e = TopK::default();
        for i in 0..100 {
            e.add(&format!("{}", i % 10), 1);
        }
        assert!(e.top(10).iter().all(|(_, c)| *c == 10));
    }

    #[test]
    fn percentile_matches_excel_quartile_inc() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile_inc(&v, 0.25), 1.75);
        assert_eq!(percentile_inc(&v, 0.5), 2.5);
        assert_eq!(percentile_inc(&v, 1.0), 4.0);
    }
}
