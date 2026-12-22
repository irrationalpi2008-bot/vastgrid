//! Dev-only: synthetic data generation, end-to-end benchmark scenarios, golden-corpus runners.
//! Owned by WP1. Nothing here is generated into git; CI generates files on the runner.
//!
//! * [`generate`] / [`xlsxgen::generate_xlsx`]: seeded, constant-memory CSV and XLSX generators.
//! * [`run_csv`]: the nightly `vg-bench run` metrics (github-action-benchmark JSON).
//! * [`suite`]: the end-to-end suite (`vg-bench suite`), one child process per scenario so each
//!   scenario reports its own peak RSS; [`scenario`] holds the scenario bodies.
//! * [`report`]: markdown tables (and before/after deltas) from suite result files.
pub mod json;
pub mod mem;
pub mod plan;
pub mod report;
pub mod scenario;
pub mod suite;
pub mod xlsxgen;

use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{Cancel, NoopNotifier, SearchQuery, TableSource};
use vg_csv::{CsvOptions, CsvTable};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Mixed ints/floats/short text/dates.
    Numeric,
    /// Wide text columns (column 0 is an integer id).
    Wide,
    /// Quoted fields with embedded delimiters, quotes and newlines.
    Quoted,
    /// Ragged rows (missing/extra fields).
    Ragged,
}

impl Profile {
    /// Parses `numeric|wide|quoted|ragged`.
    pub fn parse(s: &str) -> Option<Profile> {
        match s {
            "numeric" => Some(Profile::Numeric),
            "wide" => Some(Profile::Wide),
            "quoted" => Some(Profile::Quoted),
            "ragged" => Some(Profile::Ragged),
            _ => None,
        }
    }
    /// The name accepted by [`Profile::parse`].
    pub fn name(self) -> &'static str {
        match self {
            Profile::Numeric => "numeric",
            Profile::Wide => "wide",
            Profile::Quoted => "quoted",
            Profile::Ragged => "ragged",
        }
    }
}

/// Seeded xorshift64* generator: deterministic across platforms, no dependencies.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    /// A generator for `seed` (any value, 0 included).
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }
    /// Next 64 random bits.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform-ish value in `0..n` (`n > 0`).
    #[inline]
    pub fn below(&mut self, n: u64) -> u64 {
        ((self.next_u64() >> 32) * n) >> 32
    }
}

const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";

#[inline]
fn push_int(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
}

fn push_word(out: &mut Vec<u8>, rng: &mut Rng, min: u64, max: u64) {
    let n = min + rng.below(max - min + 1);
    for _ in 0..n {
        out.push(LETTERS[rng.below(26) as usize]);
    }
}

/// One numeric-profile cell for column `c` of row `r`.
fn numeric_cell(out: &mut Vec<u8>, rng: &mut Rng, r: u64, c: u32) {
    match c % 6 {
        0 => push_int(out, r as i64),
        1 => push_int(out, rng.below(100_000) as i64),
        2 => {
            let v = rng.below(10_000_000);
            push_int(out, (v / 100) as i64);
            out.push(b'.');
            out.push(b'0' + (v / 10 % 10) as u8);
            out.push(b'0' + (v % 10) as u8);
        }
        3 => push_word(out, rng, 3, 8),
        4 => {
            let m = 1 + rng.below(12);
            let d = 1 + rng.below(28);
            out.extend_from_slice(b"2024-");
            out.push(b'0' + (m / 10) as u8);
            out.push(b'0' + (m % 10) as u8);
            out.push(b'-');
            out.push(b'0' + (d / 10) as u8);
            out.push(b'0' + (d % 10) as u8);
        }
        _ => {
            let v = rng.below(1_000_000);
            out.push(b'-');
            push_int(out, (v / 1000) as i64);
            out.push(b'.');
            let f = v % 1000;
            out.push(b'0' + (f / 100) as u8);
            out.push(b'0' + (f / 10 % 10) as u8);
            out.push(b'0' + (f % 10) as u8);
        }
    }
}

fn wide_cell(out: &mut Vec<u8>, rng: &mut Rng) {
    let words = 2 + rng.below(6);
    for w in 0..words {
        if w > 0 {
            out.push(b' ');
        }
        push_word(out, rng, 2, 9);
    }
}

fn quoted_cell(out: &mut Vec<u8>, rng: &mut Rng, r: u64, c: u32) {
    if c == 0 {
        // A typed id column keeps header detection deterministic.
        return push_int(out, r as i64);
    }
    match rng.below(6) {
        0 => numeric_cell(out, rng, r, c),
        1 => push_word(out, rng, 1, 10),
        _ => {
            out.push(b'"');
            let parts = 1 + rng.below(4);
            for p in 0..parts {
                if p > 0 {
                    match rng.below(10) {
                        0..=4 => out.extend_from_slice(b", "),
                        5..=7 => out.extend_from_slice(b" \"\"q\"\" "),
                        8 => out.push(b'\n'),
                        _ => out.extend_from_slice(b"\r\n"),
                    }
                }
                push_word(out, rng, 1, 8);
            }
            out.push(b'"');
        }
    }
}

/// Appends one generated record (no line terminator) to `line`. `spans` receives the byte range
/// of every cell in `line` (separators excluded), so other writers (XLSX) can reuse the data.
fn write_row(
    profile: Profile,
    rng: &mut Rng,
    r: u64,
    cols: u32,
    line: &mut Vec<u8>,
    spans: &mut Vec<(usize, usize)>,
) {
    let n = match profile {
        Profile::Ragged => {
            let lo = (cols / 2).max(1) as u64;
            (lo + rng.below(cols as u64 - lo + 3)) as u32
        }
        _ => cols,
    };
    for c in 0..n {
        if c > 0 {
            line.push(b',');
        }
        let start = line.len();
        match profile {
            Profile::Numeric => numeric_cell(line, rng, r, c),
            Profile::Wide if c == 0 => push_int(line, r as i64),
            Profile::Wide => wide_cell(line, rng),
            Profile::Quoted => quoted_cell(line, rng, r, c),
            Profile::Ragged => {
                // Occasional empty fields as well as missing/extra ones.
                if rng.below(8) != 0 {
                    numeric_cell(line, rng, r, c);
                }
            }
        }
        spans.push((start, line.len()));
    }
}

/// Deterministic row source shared by the CSV and XLSX generators: the same `(profile, cols,
/// seed)` always yields the same cells, row after row, in constant memory.
pub struct RowGen {
    profile: Profile,
    cols: u32,
    rng: Rng,
    next: u64,
    line: Vec<u8>,
    spans: Vec<(usize, usize)>,
}

impl RowGen {
    /// A generator positioned before data row 0.
    pub fn new(profile: Profile, cols: u32, seed: u64) -> Self {
        RowGen {
            profile,
            cols: cols.max(1),
            rng: Rng::new(seed),
            next: 0,
            line: Vec::with_capacity(1024),
            spans: Vec::with_capacity(cols.max(1) as usize + 4),
        }
    }

    /// Generates the next data row and returns it as CSV bytes (no line terminator) plus the
    /// byte range of each cell inside those bytes.
    pub fn next_row(&mut self) -> (&[u8], &[(usize, usize)]) {
        self.line.clear();
        self.spans.clear();
        write_row(
            self.profile,
            &mut self.rng,
            self.next,
            self.cols,
            &mut self.line,
            &mut self.spans,
        );
        self.next += 1;
        (&self.line, &self.spans)
    }
}

/// Header cell names `c1..cN` used by every generator.
pub fn header_names(cols: u32) -> Vec<String> {
    (1..=cols.max(1)).map(|c| format!("c{c}")).collect()
}

/// Average CSV bytes per data row (newline included) for `profile` x `cols`, measured on
/// `sample` generated rows. Used to size files to a byte target without writing them.
pub fn csv_row_bytes(profile: Profile, cols: u32, seed: u64, sample: u64) -> f64 {
    let mut g = RowGen::new(profile, cols, seed);
    let sample = sample.max(1);
    let mut total = 0u64;
    for _ in 0..sample {
        total += g.next_row().0.len() as u64 + 1;
    }
    total as f64 / sample as f64
}

/// Streams a seeded, deterministic CSV of `rows` x `cols` to `out` in constant memory.
/// A header row `c1,...,cN` precedes the `rows` data records.
pub fn generate(
    profile: Profile,
    rows: u64,
    cols: u32,
    seed: u64,
    out: &Path,
) -> std::io::Result<()> {
    let cols = cols.max(1);
    let file = std::fs::File::create(out)?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    w.write_all(header_names(cols).join(",").as_bytes())?;
    w.write_all(b"\n")?;
    let mut g = RowGen::new(profile, cols, seed);
    for _ in 0..rows {
        let (line, _) = g.next_row();
        w.write_all(line)?;
        w.write_all(b"\n")?;
    }
    w.flush()
}

/// Longest accepted scenario timeout (7 days).
pub const MAX_TIMEOUT_S: f64 = 7.0 * 24.0 * 3600.0;

/// Parses a `--timeout` value in seconds: finite and > 0; values above [`MAX_TIMEOUT_S`] are
/// clamped to it (so deadline arithmetic can never overflow).
pub fn parse_timeout(s: &str) -> Result<Duration, String> {
    let v: f64 = s
        .trim()
        .parse()
        .map_err(|_| format!("--timeout: not a number: {s}"))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(format!(
            "--timeout: must be a finite number of seconds > 0, got {s}"
        ));
    }
    Ok(Duration::from_secs_f64(v.min(MAX_TIMEOUT_S)))
}

/// One benchmark measurement in github-action-benchmark `customSmallerIsBetter` form.
#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    /// Stable metric id (the nightly workflow tracks history by name).
    pub name: String,
    /// Unit label (`ms`, `us`, `s`, `MB`).
    pub unit: String,
    /// Measured value; smaller is better.
    pub value: f64,
    /// Free text shown by the benchmark action (throughputs).
    pub extra: Option<String>,
}

impl Metric {
    fn new(name: &str, unit: &str, value: f64) -> Self {
        Metric {
            name: name.into(),
            unit: unit.into(),
            value,
            extra: None,
        }
    }
    fn with_extra(mut self, e: String) -> Self {
        self.extra = Some(e);
        self
    }
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Serialises metrics as a github-action-benchmark JSON array. Metrics whose value is not
/// finite are left out (a 0 would look like a perfect result to the regression alert).
pub fn to_json(metrics: &[Metric]) -> String {
    let items: Vec<String> = metrics
        .iter()
        .filter(|m| m.value.is_finite())
        .map(|m| {
            let v = m.value;
            let mut s = format!(
                "{{\"name\":{},\"unit\":{},\"value\":{}",
                json_str(&m.name),
                json_str(&m.unit),
                (v * 1000.0).round() / 1000.0
            );
            if let Some(e) = &m.extra {
                s.push_str(&format!(",\"extra\":{}", json_str(e)));
            }
            s.push('}');
            s
        })
        .collect();
    if items.is_empty() {
        return "[]\n".into();
    }
    format!("[\n  {}\n]\n", items.join(",\n  "))
}

/// Peak and anonymous resident memory in decimal MB (Linux `/proc/self/status`; None elsewhere).
pub fn memory_mb() -> Option<(f64, f64)> {
    Some((mem::peak_rss_mb()?, mem::rss_anon_mb()?))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn mbps(bytes: u64, d: Duration) -> String {
    format!("{:.0} MB/s", bytes as f64 / 1e6 / d.as_secs_f64().max(1e-9))
}

/// Runs the end-to-end CSV scenarios on `path` and returns the measurements.
pub fn run_csv(path: &Path) -> vg_core::Result<Vec<Metric>> {
    let notify = Arc::new(NoopNotifier);
    let len = std::fs::metadata(path)?.len();
    // Warm the page cache (and the code paths) with one full index.
    {
        let t = CsvTable::open(path, CsvOptions::default(), notify.clone())?;
        t.wait_indexed();
    }
    let mut out = Vec::new();

    let t0 = Instant::now();
    let t = CsvTable::open(path, CsvOptions::default(), notify)?;
    let mut first = false;
    t.read(0..1, 0..1, &mut |_, _| first = true)?;
    let first_row = t0.elapsed();
    t.wait_indexed();
    let index = t0.elapsed();
    out.push(Metric::new(
        "open_to_first_row_ms",
        "ms",
        first_row.as_secs_f64() * 1e3,
    ));
    out.push(Metric::new("index_full_s", "s", index.as_secs_f64()).with_extra(mbps(len, index)));
    let info = t.info();
    let rows = info.rows;
    let cols = info.cols;

    // Random 50 x 30 windows.
    let mut rng = Rng::new(7);
    let mut lat = Vec::with_capacity(2000);
    let wc = cols.min(30);
    let mut sink = 0usize;
    for _ in 0..2000 {
        let start = if rows > 50 { rng.below(rows - 50) } else { 0 };
        let c0 = if cols > wc {
            rng.below((cols - wc) as u64) as u32
        } else {
            0
        };
        let s = Instant::now();
        t.read(start..start + 50, c0..c0 + wc, &mut |_, cells| {
            sink += cells.len()
        })?;
        lat.push(s.elapsed().as_secs_f64() * 1e6);
    }
    lat.sort_by(f64::total_cmp);
    out.push(Metric::new(
        "window_50x30_p50_us",
        "us",
        percentile(&lat, 0.5),
    ));
    out.push(Metric::new(
        "window_50x30_p99_us",
        "us",
        percentile(&lat, 0.99),
    ));

    // Sequential single-column scan.
    let s = Instant::now();
    let mut nonempty = 0u64;
    t.scan_col(
        cols.saturating_sub(1).min(1),
        0..rows,
        &Cancel::new(),
        &mut |_, v| {
            if !matches!(v, vg_core::Raw::Empty) {
                nonempty += 1;
            }
        },
    )?;
    let scan = s.elapsed();
    out.push(Metric::new("scan_col_s", "s", scan.as_secs_f64()).with_extra(mbps(len, scan)));

    // Byte search for a word taken from an early row (first hit should come back at once).
    let mut needle = String::from("zzzz");
    let probe = rows.min(1000).saturating_sub(1);
    t.read(probe..probe + 1, 0..cols, &mut |_, cells| {
        let words = cells.iter().filter_map(|c| match c {
            vg_core::Raw::Text(s) => Some(s),
            _ => None,
        });
        let word = words
            .flat_map(|s| s.split(|ch: char| !ch.is_ascii_alphanumeric()))
            .rfind(|w| w.len() >= 4 && w.bytes().any(|b| b.is_ascii_alphabetic()));
        if let Some(w) = word {
            needle = w.to_string();
        }
    })?;
    let q = SearchQuery {
        needle,
        case_sensitive: false,
        whole_cell: false,
        col: None,
    };
    let s = Instant::now();
    let mut first_hit: Option<Duration> = None;
    let mut hits = 0u64;
    let r = t.byte_search(&q, &Cancel::new(), &mut |_, _| {
        hits += 1;
        first_hit.get_or_insert_with(|| s.elapsed());
    });
    let search = s.elapsed();
    if let Some(r) = r {
        r?;
        out.push(Metric::new(
            "search_first_hit_ms",
            "ms",
            first_hit.unwrap_or(search).as_secs_f64() * 1e3,
        ));
        out.push(
            Metric::new("search_full_s", "s", search.as_secs_f64()).with_extra(format!(
                "{} ({hits} hits for {:?})",
                mbps(len, search),
                q.needle
            )),
        );
    }
    if let Some((peak, anon)) = memory_mb() {
        out.push(
            Metric::new("peak_rss_mb", "MB", peak).with_extra("includes mapped file pages".into()),
        );
        out.push(
            Metric::new("rss_anon_mb", "MB", anon)
                .with_extra("heap + stacks after all scenarios".into()),
        );
    }
    std::hint::black_box((sink, nonempty, first));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rng_is_deterministic() {
        let mut a = Rng::new(1);
        let mut b = Rng::new(1);
        let mut c = Rng::new(2);
        let va: Vec<u64> = (0..8).map(|_| a.next_u64()).collect();
        let vb: Vec<u64> = (0..8).map(|_| b.next_u64()).collect();
        let vc: Vec<u64> = (0..8).map(|_| c.next_u64()).collect();
        assert_eq!(va, vb);
        assert_ne!(va, vc);
        let mut z = Rng::new(0);
        assert!((0..100).all(|_| z.below(10) < 10));
    }

    #[test]
    fn profiles_generate_readable_csv() {
        let dir = tempfile::tempdir().unwrap();
        for (p, name) in [
            (Profile::Numeric, "numeric"),
            (Profile::Wide, "wide"),
            (Profile::Quoted, "quoted"),
            (Profile::Ragged, "ragged"),
        ] {
            assert_eq!(Profile::parse(name), Some(p));
            let f1 = dir.path().join(format!("{name}1.csv"));
            let f2 = dir.path().join(format!("{name}2.csv"));
            generate(p, 2000, 7, 42, &f1).unwrap();
            generate(p, 2000, 7, 42, &f2).unwrap();
            assert_eq!(std::fs::read(&f1).unwrap(), std::fs::read(&f2).unwrap());
            let t = CsvTable::open(&f1, CsvOptions::default(), Arc::new(NoopNotifier)).unwrap();
            t.wait_indexed();
            let info = t.info();
            assert!(info.has_header, "{name}");
            assert_eq!(t.sniffed().delimiter, b',');
            assert_eq!(info.rows, 2000, "{name}");
            assert!(t.warnings().is_empty(), "{name}: {:?}", t.warnings());
            if p == Profile::Ragged {
                assert!(info.cols > 7);
            } else {
                assert_eq!(info.cols, 7, "{name}");
            }
        }
        assert_eq!(Profile::parse("nope"), None);
    }

    #[test]
    fn run_produces_all_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("b.csv");
        generate(Profile::Numeric, 5000, 12, 1, &f).unwrap();
        let m = run_csv(&f).unwrap();
        let names: Vec<&str> = m.iter().map(|m| m.name.as_str()).collect();
        for want in [
            "open_to_first_row_ms",
            "index_full_s",
            "window_50x30_p50_us",
            "window_50x30_p99_us",
            "scan_col_s",
            "search_first_hit_ms",
            "search_full_s",
        ] {
            assert!(names.contains(&want), "{want}");
        }
        let j = to_json(&m);
        assert!(j.starts_with("[\n  {\"name\":\"open_to_first_row_ms\",\"unit\":\"ms\",\"value\":"));
        assert!(j.contains("\"extra\":\""));
    }

    #[test]
    fn memory_probe() {
        if cfg!(target_os = "linux") {
            let (peak, anon) = memory_mb().unwrap();
            assert!(peak > 0.0 && anon > 0.0);
        }
    }

    #[test]
    fn timeouts() {
        assert_eq!(parse_timeout("1.5").unwrap(), Duration::from_millis(1500));
        assert_eq!(
            parse_timeout("1e300").unwrap(),
            Duration::from_secs_f64(MAX_TIMEOUT_S)
        );
        for bad in ["inf", "-inf", "NaN", "0", "-1", "", "x"] {
            assert!(parse_timeout(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn json_escaping() {
        let m = vec![
            Metric::new("a\"b\n", "x", 1.5),
            Metric::new("nan", "x", f64::NAN),
            Metric::new("inf", "x", f64::INFINITY),
        ];
        assert_eq!(
            to_json(&m),
            "[\n  {\"name\":\"a\\\"b\\n\",\"unit\":\"x\",\"value\":1.5}\n]\n"
        );
    }
}
