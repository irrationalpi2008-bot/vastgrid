//! Suite sizing: turns a byte target ("100M", "1G", "5G") into a concrete generated file per
//! format, or into an honest "skipped" reason.
//!
//! Sizes are defined by the **CSV-equivalent payload**: a size of N bytes means a table whose
//! CSV text is about N bytes. CSV files are 12 numeric-profile columns and as many rows as fit.
//! XLSX files hold the same kind of data, but a sheet stops at 1,048,576 rows, so above that the
//! table gets wider instead of longer (1,048,575 data rows x more columns). The XLSX package on
//! disk is much smaller than N (deflate), and its sheet XML much larger; both are reported.
use crate::{xlsxgen::MAX_DATA_ROWS, Profile, RowGen};

/// Profile used by every suite file.
pub const SUITE_PROFILE: Profile = Profile::Numeric;
/// Columns of suite CSV files (and of XLSX files below the row limit).
pub const SUITE_COLS: u32 = 12;
/// Planning estimate of vg-xlsx's in-memory reader store per populated cell (its docs say ~8-16
/// bytes; strings are pooled). Used only to decide whether an XLSX size is feasible.
pub const XLSX_STORE_BYTES_PER_CELL: f64 = 16.0;
/// Fraction of available RAM a single XLSX scenario may plan to use.
pub const MEM_BUDGET_FRACTION: f64 = 0.6;

/// File format under test.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Format {
    /// Comma-separated text, memory-mapped by vg-csv.
    Csv,
    /// One-sheet workbook loaded by vg-xlsx.
    Xlsx,
}

impl Format {
    /// `csv` / `xlsx`.
    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Xlsx => "xlsx",
        }
    }
    /// Inverse of [`Format::name`].
    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "csv" => Some(Format::Csv),
            "xlsx" => Some(Format::Xlsx),
            _ => None,
        }
    }
}

/// A byte target with the label the user typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Size {
    /// As given, e.g. `100M` (shown in reports).
    pub label: String,
    /// Decimal bytes (K = 1e3, M = 1e6, G = 1e9).
    pub bytes: u64,
}

/// Parses `300K`, `100M`, `1G`, `5G` or a plain byte count (decimal units, optional `B`).
pub fn parse_size(s: &str) -> Result<Size, String> {
    let t = s.trim();
    let u = t.to_ascii_uppercase();
    let u = u.strip_suffix('B').unwrap_or(&u);
    let (num, mult) = match u.chars().last() {
        Some('K') => (&u[..u.len() - 1], 1e3),
        Some('M') => (&u[..u.len() - 1], 1e6),
        Some('G') => (&u[..u.len() - 1], 1e9),
        Some('T') => (&u[..u.len() - 1], 1e12),
        _ => (u, 1.0),
    };
    let v: f64 = num
        .parse()
        .map_err(|_| format!("bad size {s:?} (expected e.g. 100M, 1G, 5G)"))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(format!("bad size {s:?}"));
    }
    Ok(Size {
        label: t.to_string(),
        bytes: (v * mult) as u64,
    })
}

/// Parses a comma-separated list of sizes.
pub fn parse_sizes(s: &str) -> Result<Vec<Size>, String> {
    s.split(',')
        .filter(|p| !p.trim().is_empty())
        .map(parse_size)
        .collect()
}

/// The file a (format, size) pair maps to.
#[derive(Clone, Debug, PartialEq)]
pub struct FilePlan {
    /// Format of the file.
    pub format: Format,
    /// Requested size.
    pub size: Size,
    /// Data rows (header excluded).
    pub rows: u64,
    /// Columns.
    pub cols: u32,
    /// Generator seed.
    pub seed: u64,
    /// Estimated CSV text bytes of the table (header included).
    pub csv_equiv_bytes: u64,
    /// File name inside the suite directory (encodes everything that determines its content).
    pub file_name: String,
}

impl FilePlan {
    /// Populated cells (header excluded).
    pub fn cells(&self) -> u64 {
        self.rows * self.cols as u64
    }
}

/// Plans the file for `format` at `size`. `mem_budget_mb` (None = unknown) bounds the
/// estimated XLSX reader memory; an infeasible size returns `Err(reason)` ("skipped").
pub fn plan_file(
    format: Format,
    size: &Size,
    seed: u64,
    mem_budget_mb: Option<f64>,
) -> Result<FilePlan, String> {
    let csv = SizeModel::new(SUITE_COLS, seed, 4096);
    let csv_rows = csv.rows_for(size.bytes);
    let (rows, model) = match format {
        Format::Csv => (csv_rows, csv),
        Format::Xlsx if csv_rows <= MAX_DATA_ROWS => (csv_rows, csv),
        Format::Xlsx => {
            // Too many rows for one sheet: keep the row count at the limit and widen.
            let rows = MAX_DATA_ROWS;
            let max = vg_core::MAX_COLS_XLSX;
            if SizeModel::new(max, seed, 16).bytes(rows) < size.bytes as f64 {
                return Err(format!(
                    "{} as XLSX would need more than {max} columns x {rows} rows; a sheet \
                     holds at most {max} columns and 1,048,576 rows",
                    size.label,
                ));
            }
            // Smallest width whose table reaches the target.
            let (mut lo, mut hi) = (SUITE_COLS, max);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if SizeModel::new(mid, seed, 64).bytes(rows) < size.bytes as f64 {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            (rows, SizeModel::new(lo, seed, 256))
        }
    };
    let cols = model.cols;
    let plan = FilePlan {
        format,
        size: size.clone(),
        rows,
        cols,
        seed,
        csv_equiv_bytes: model.bytes(rows).round() as u64,
        file_name: format!(
            "vgb-{}-{rows}x{cols}-s{seed}.{}",
            SUITE_PROFILE.name(),
            format.name()
        ),
    };
    if format == Format::Xlsx {
        let est_mb = plan.cells() as f64 * XLSX_STORE_BYTES_PER_CELL / 1e6;
        if let Some(budget) = mem_budget_mb {
            if est_mb > budget {
                return Err(format!(
                    "{} as XLSX = {} rows x {} cols = {:.0}M cells (the row limit forces width); \
                     the reader keeps every cell in RAM (~{} B/cell => ~{:.1} GB) which exceeds \
                     the memory budget of {:.1} GB",
                    size.label,
                    plan.rows,
                    plan.cols,
                    plan.cells() as f64 / 1e6,
                    XLSX_STORE_BYTES_PER_CELL,
                    est_mb / 1e3,
                    budget / 1e3
                ));
            }
        }
    }
    Ok(plan)
}

/// Decimal digits of `n`.
fn digits(n: u64) -> u64 {
    let mut d = 1;
    let mut x = n;
    while x >= 10 {
        x /= 10;
        d += 1;
    }
    d
}

/// Sum of the decimal digit counts of `0..n`.
fn digits_total(n: u64) -> u64 {
    let (mut total, mut lo, mut hi, mut d) = (0u64, 0u64, 10u64, 1u64);
    while lo < n {
        total += (hi.min(n) - lo) * d;
        lo = hi;
        hi = hi.saturating_mul(10);
        d += 1;
    }
    total
}

/// CSV size model of a suite table of `cols` columns: everything but the row-id columns is
/// sampled (it does not depend on the row number); the row ids (every 6th column holds the row
/// number) are counted exactly, so large row counts are sized accurately.
#[derive(Clone, Debug)]
struct SizeModel {
    cols: u32,
    header: f64,
    /// Bytes per row without the id columns' digits (separators and newline included).
    rest: f64,
    /// Number of id columns.
    ids: u64,
}

impl SizeModel {
    fn new(cols: u32, seed: u64, sample: u64) -> SizeModel {
        let ids = (cols as u64).div_ceil(6);
        let mut g = RowGen::new(SUITE_PROFILE, cols, seed);
        let sample = sample.max(1);
        let mut total = 0u64;
        for r in 0..sample {
            total += g.next_row().0.len() as u64 + 1 - ids * digits(r);
        }
        SizeModel {
            cols,
            header: crate::header_names(cols).join(",").len() as f64 + 1.0,
            rest: total as f64 / sample as f64,
            ids,
        }
    }
    /// Estimated CSV bytes of `rows` data rows plus the header.
    fn bytes(&self, rows: u64) -> f64 {
        self.header + rows as f64 * self.rest + (self.ids * digits_total(rows)) as f64
    }
    /// Row count whose CSV size is closest to `target` (at least 1).
    fn rows_for(&self, target: u64) -> u64 {
        let t = target as f64;
        let (mut lo, mut hi) = (1u64, (t / self.rest).ceil() as u64 + 1);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.bytes(mid) < t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 1 && (self.bytes(lo) - t).abs() > (t - self.bytes(lo - 1)).abs() {
            lo - 1
        } else {
            lo
        }
    }
}

/// Default memory budget: [`MEM_BUDGET_FRACTION`] of currently available RAM (None if unknown).
pub fn default_mem_budget_mb() -> Option<f64> {
    crate::mem::available_mb().map(|a| a * MEM_BUDGET_FRACTION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("100M").unwrap().bytes, 100_000_000);
        assert_eq!(parse_size("1G").unwrap().bytes, 1_000_000_000);
        assert_eq!(parse_size("5gb").unwrap().bytes, 5_000_000_000);
        assert_eq!(parse_size("300K").unwrap().bytes, 300_000);
        assert_eq!(parse_size("1.5M").unwrap().bytes, 1_500_000);
        assert_eq!(parse_size("1234").unwrap().bytes, 1234);
        assert_eq!(parse_size(" 1G ").unwrap().label, "1G");
        for bad in ["", "M", "abc", "-1G", "0"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        let v = parse_sizes("100M,1G,,5G").unwrap();
        assert_eq!(v.len(), 3);
        assert!(parse_sizes("100M,x").is_err());
    }

    #[test]
    fn digit_counts() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(u64::MAX), 20);
        for n in [0u64, 1, 9, 10, 11, 99, 100, 1234] {
            let naive: u64 = (0..n).map(digits).sum();
            assert_eq!(digits_total(n), naive, "{n}");
        }
    }

    #[test]
    fn size_model_matches_generated_bytes() {
        let dir = tempfile::tempdir().unwrap();
        for (rows, cols) in [(5_000u64, 6u32), (25_000, 12), (3000, 20)] {
            let f = dir.path().join("m.csv");
            crate::generate(SUITE_PROFILE, rows, cols, 1, &f).unwrap();
            let len = std::fs::metadata(&f).unwrap().len() as f64;
            let est = SizeModel::new(cols, 1, 4096).bytes(rows);
            assert!(
                (est / len - 1.0).abs() < 0.01,
                "{rows}x{cols}: {est} vs {len}"
            );
        }
    }

    #[test]
    fn formats() {
        for f in [Format::Csv, Format::Xlsx] {
            assert_eq!(Format::parse(f.name()), Some(f));
        }
        assert_eq!(Format::parse("ods"), None);
    }

    #[test]
    fn csv_plan_hits_the_target() {
        let s = parse_size("2M").unwrap();
        let p = plan_file(Format::Csv, &s, 1, None).unwrap();
        assert_eq!(p.cols, SUITE_COLS);
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join(&p.file_name);
        crate::generate(SUITE_PROFILE, p.rows, p.cols, 1, &f).unwrap();
        let len = std::fs::metadata(&f).unwrap().len() as f64;
        assert!((len / 2e6 - 1.0).abs() < 0.005, "{len}");
        assert!((p.csv_equiv_bytes as f64 / len - 1.0).abs() < 0.005);
        assert!(p.file_name.ends_with(".csv"));
    }

    #[test]
    fn xlsx_plans_widen_at_the_row_limit() {
        let small = plan_file(Format::Xlsx, &parse_size("1M").unwrap(), 1, None).unwrap();
        assert_eq!(small.cols, SUITE_COLS);
        let csv = plan_file(Format::Csv, &parse_size("1M").unwrap(), 1, None).unwrap();
        assert_eq!(small.rows, csv.rows);
        let big = plan_file(Format::Xlsx, &parse_size("1G").unwrap(), 1, None).unwrap();
        assert_eq!(big.rows, MAX_DATA_ROWS);
        assert!(big.cols > 100 && big.cols < 300, "{}", big.cols);
        assert!((big.csv_equiv_bytes as f64 / 1e9 - 1.0).abs() < 0.05);
        // 5 GB needs ~1 billion cells: over any budget below ~13 GB.
        let r = plan_file(Format::Xlsx, &parse_size("5G").unwrap(), 1, Some(8_000.0));
        let reason = r.unwrap_err();
        assert!(reason.contains("exceeds the memory budget"), "{reason}");
        let r = plan_file(Format::Xlsx, &parse_size("500G").unwrap(), 1, None);
        assert!(r.unwrap_err().contains("columns"));
    }
}
