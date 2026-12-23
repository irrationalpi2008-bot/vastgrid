//! Workbook-wide memory budget shared by every sheet loader of one [`crate::XlsxBook`].
//!
//! Accounting is per step, never per cell:
//! * Row batches: a loader adds [`ESTIMATE_PER_CELL`] per staged cell (plus formula texts) to a
//!   plain counter and reserves it against the budget with one compare-and-swap every
//!   [`RESERVE_STEP`] bytes and at commit; after applying the batch it replaces the reservation
//!   by the store's exact growth (tracked incrementally by `SheetData`).
//! * Strings: interning a new string that would bring the pool's not-yet-charged growth to
//!   [`RESERVE_STEP`] first charges that growth and reserves an upper bound of the new string's
//!   cost (text plus any index reallocation), then settles it exactly. Shared strings read at open
//!   go through the same path.
//!
//! Admission happens before memory is used, so concurrent loaders cannot jointly overshoot the
//! cap except by the documented slack (see [`crate::ReadOptions::memory_budget`]).
use crate::store::StringPool;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Admission estimate per staged cell: a sparse store entry is 16 bytes and its Vec may hold up
/// to twice its length in capacity.
pub(crate) const ESTIMATE_PER_CELL: usize = 32;
/// Admission estimate per formula beyond its text (map entry, text box, shared group).
pub(crate) const ESTIMATE_PER_FORMULA: usize = 64;
/// Unreserved bytes a loader (or the string pool) may accumulate before it must reserve them.
pub(crate) const RESERVE_STEP: usize = 256 << 10;

/// Where and why the memory budget stopped a sheet's load (see
/// [`crate::ReadOptions::memory_budget`]). Returned by [`crate::XlsxSheet::truncated`] and
/// [`crate::XlsxBook::budget_exceeded`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetStop {
    /// Name of the truncated sheet.
    pub sheet: String,
    /// Rows the sheet holds (`info().rows`); every row of the file before this one that was
    /// read is readable, nothing after it is. 0 when the budget was already used up before the
    /// sheet started loading.
    pub rows_loaded: u64,
    /// Estimated number of rows the sheet has in the file: the `<dimension>` element when the
    /// file has one, otherwise extrapolated from the share of the sheet XML read. `None` when
    /// unknown (the sheet was not read at all).
    pub rows_estimate: Option<u64>,
    /// The workbook's budget in bytes.
    pub budget: usize,
}

impl BudgetStop {
    /// User-facing explanation (also recorded in `XlsxBook::warnings`), e.g. "Sheet1: stopped
    /// loading after row 812,345 of ~1,048,576 because the workbook memory budget (2.0 GiB) was
    /// reached; the rest of the sheet is not shown and will be lost on save".
    pub fn message(&self) -> String {
        let budget = fmt_bytes(self.budget);
        if self.rows_loaded == 0 {
            return format!(
                "{}: not loaded because the workbook memory budget ({budget}) was reached; \
                 the sheet is shown empty and its contents will be lost on save",
                self.sheet
            );
        }
        let of = match self.rows_estimate {
            Some(n) if n > self.rows_loaded => format!(" of ~{}", fmt_count(n)),
            _ => String::new(),
        };
        format!(
            "{}: stopped loading after row {}{of} because the workbook memory budget ({budget}) \
             was reached; the rest of the sheet is not shown and will be lost on save",
            self.sheet,
            fmt_count(self.rows_loaded)
        )
    }

    /// The `dropped_on_save` entry for this stop.
    pub(crate) fn dropped(&self) -> String {
        let why = format!(
            "not loaded: the workbook memory budget of {} was reached",
            fmt_bytes(self.budget)
        );
        if self.rows_loaded == 0 {
            format!("all rows of {} ({why})", self.sheet)
        } else {
            format!(
                "rows after row {} on {} ({why})",
                fmt_count(self.rows_loaded),
                self.sheet
            )
        }
    }
}

/// `1234567` -> `"1,234,567"`.
pub(crate) fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Binary units with one decimal: `"2.0 GiB"`, `"512.0 KiB"`, `"100 bytes"`.
pub(crate) fn fmt_bytes(n: usize) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} bytes");
    }
    let mut v = n as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// The shared budget. `used` is what the string pool and every sheet store hold (plus the
/// estimates of batches being applied right now).
pub(crate) struct Budget {
    limit: Option<usize>,
    used: AtomicUsize,
    /// Set once a reservation was refused (or a charge went over the limit): every loader stops
    /// at its next batch and sheets started later load no rows.
    exhausted: AtomicBool,
    first_stop: OnceLock<BudgetStop>,
}

impl Budget {
    pub fn new(limit: Option<usize>) -> Budget {
        Budget {
            limit,
            used: AtomicUsize::new(0),
            exhausted: AtomicBool::new(false),
            first_stop: OnceLock::new(),
        }
    }

    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    pub fn is_exhausted(&self) -> bool {
        self.exhausted.load(Ordering::Acquire)
    }

    fn check_over(&self, used: usize) {
        if self.limit.is_some_and(|l| used > l) {
            self.exhausted.store(true, Ordering::Release);
        }
    }

    /// Charges bytes that already exist (strings, exact store growth).
    pub fn charge(&self, delta: isize) {
        let used = if delta >= 0 {
            self.used.fetch_add(delta as usize, Ordering::AcqRel) + delta as usize
        } else {
            let d = delta.unsigned_abs();
            self.used.fetch_sub(d, Ordering::AcqRel).saturating_sub(d)
        };
        self.check_over(used);
    }

    /// Charges the strings interned since the last call (whoever interned them).
    pub fn charge_pool(&self, pool: &mut StringPool) {
        let d = pool.take_uncharged();
        if d > 0 {
            self.charge(d as isize);
        }
    }

    /// Interns `s` within the budget: `None` (nothing added) when the budget refuses it. Small
    /// growth accumulates uncharged up to [`RESERVE_STEP`]; beyond that the pending growth is
    /// charged and an upper bound of the new string's cost is reserved, then settled.
    pub fn intern(&self, pool: &mut StringPool, s: &str) -> Option<u32> {
        let mut reserved = 0;
        let id = pool.intern_checked(s, |p, need| {
            if self.limit.is_some() && self.is_exhausted() {
                return false;
            }
            if p.uncharged() + need < RESERVE_STEP {
                return true;
            }
            self.charge_pool(p);
            if self.try_reserve(need) {
                reserved = need;
                true
            } else {
                false
            }
        })?;
        if reserved > 0 {
            let actual = pool.take_uncharged();
            self.settle(reserved, actual as isize);
        }
        Some(id)
    }

    /// Reserves `est` bytes. False (and the budget becomes exhausted for good) when it does not
    /// fit or the budget was already exhausted. Every successful reservation must be settled.
    ///
    /// The decision counts reservations of other loaders that are not settled yet (their
    /// estimates, usually above their real cost), so with several sheets loading at once the
    /// exact stop row can vary from run to run by up to one batch. Waiting for those to settle
    /// instead is not safe: loaders hold step reservations for a whole batch and could wait on
    /// each other.
    pub fn try_reserve(&self, est: usize) -> bool {
        if self.is_exhausted() {
            return false;
        }
        let Some(limit) = self.limit else {
            self.used.fetch_add(est, Ordering::AcqRel);
            return true;
        };
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(est) > limit {
                self.exhausted.store(true, Ordering::Release);
                return false;
            }
            match self.used.compare_exchange_weak(
                cur,
                cur + est,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    /// Charges `n` bytes for something optional (parts carried over for the writer): false,
    /// without exhausting the budget, when it does not fit. Nothing to settle.
    pub fn try_reserve_optional(&self, n: usize) -> bool {
        if self.is_exhausted() {
            return false;
        }
        let Some(limit) = self.limit else {
            self.used.fetch_add(n, Ordering::AcqRel);
            return true;
        };
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(n) > limit {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(cur, cur + n, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    /// Replaces a reservation of `est` bytes by the real growth `actual`.
    pub fn settle(&self, est: usize, actual: isize) {
        self.charge(actual - est as isize);
    }

    /// Records the first stop of the workbook (later stops are kept per sheet only).
    pub fn record_stop(&self, stop: &BudgetStop) {
        let _ = self.first_stop.set(stop.clone());
    }

    pub fn first_stop(&self) -> Option<BudgetStop> {
        self.first_stop.get().cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1,000");
        assert_eq!(fmt_count(1_048_576), "1,048,576");
        assert_eq!(fmt_bytes(100), "100 bytes");
        assert_eq!(fmt_bytes(2 << 30), "2.0 GiB");
        assert_eq!(fmt_bytes(1536), "1.5 KiB");
        let s = BudgetStop {
            sheet: "Sheet1".into(),
            rows_loaded: 812_345,
            rows_estimate: Some(1_048_576),
            budget: 2 << 30,
        };
        assert_eq!(
            s.message(),
            "Sheet1: stopped loading after row 812,345 of ~1,048,576 because the workbook \
             memory budget (2.0 GiB) was reached; the rest of the sheet is not shown and will \
             be lost on save"
        );
        assert_eq!(
            s.dropped(),
            "rows after row 812,345 on Sheet1 (not loaded: the workbook memory budget of \
             2.0 GiB was reached)"
        );
        let z = BudgetStop {
            rows_loaded: 0,
            rows_estimate: None,
            ..s
        };
        assert!(z.message().starts_with("Sheet1: not loaded because"));
        assert!(z.dropped().starts_with("all rows of Sheet1"));
    }

    #[test]
    fn reserve_settle_and_exhaust() {
        let b = Budget::new(Some(1000));
        assert!(b.try_reserve(600));
        b.settle(600, 400);
        assert_eq!(b.used(), 400);
        assert!(b.try_reserve(600));
        assert_eq!(b.used(), 1000);
        b.settle(600, 550);
        assert_eq!(b.used(), 950);
        assert!(!b.is_exhausted());
        assert!(!b.try_reserve(51));
        assert!(b.is_exhausted());
        // Exhausted: even a tiny batch is refused from now on.
        assert!(!b.try_reserve(1));
        assert_eq!(b.used(), 950);
        let u = Budget::new(None);
        assert!(u.try_reserve(usize::MAX / 2));
        u.settle(usize::MAX / 2, 10);
        assert_eq!(u.used(), 10);
        assert!(!u.is_exhausted());
    }

    #[test]
    fn concurrent_reservations_never_exceed_the_limit() {
        let b = std::sync::Arc::new(Budget::new(Some(100_000)));
        let hs: Vec<_> = (0..4)
            .map(|_| {
                let b = b.clone();
                std::thread::spawn(move || {
                    let mut n = 0;
                    while b.try_reserve(7) {
                        n += 7;
                    }
                    n
                })
            })
            .collect();
        let total: usize = hs.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, b.used());
        assert!(b.used() <= 100_000 && b.used() > 100_000 - 7);
    }

    #[test]
    fn interning_charges_in_steps_and_refuses_over_budget() {
        let b = Budget::new(Some(RESERVE_STEP * 4));
        let mut pool = StringPool::default();
        let big = "y".repeat(RESERVE_STEP / 2);
        let mut n = 0;
        while b.intern(&mut pool, &format!("{n}{big}")).is_some() {
            n += 1;
            assert!(n < 100);
        }
        assert!(b.is_exhausted());
        assert!((5..=8).contains(&n), "{n}");
        // Everything added is charged or below one step, and the cap holds.
        assert!(pool.bytes() <= b.used() + RESERVE_STEP);
        assert!(b.used() <= RESERVE_STEP * 4);
        // Known strings are still found (no growth).
        assert_eq!(b.intern(&mut pool, &format!("0{big}")), Some(0));
        b.charge_pool(&mut pool);
        assert_eq!(b.used(), pool.bytes());
    }
}
