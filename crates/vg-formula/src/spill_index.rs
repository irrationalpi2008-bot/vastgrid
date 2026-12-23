//! Index of the active spill ranges of a sheet: point lookup ("which spill covers this cell")
//! and rectangle intersection without scanning every spill.
//!
//! Rows are cut into buckets of [`BUCKET_ROWS`]; a range is listed in each bucket it overlaps.
//! A range overlapping more than [`MAX_BUCKETS`] buckets (a column-tall spill) goes to a short
//! `tall` list instead, so one huge spill is never inserted into millions of buckets. Spills
//! normally cannot overlap (the later one is blocked), but the index does not rely on it:
//! a point lookup returns the earliest-inserted covering range, like a linear scan of
//! insertion order would.
use rustc_hash::FxHashMap;
use vg_core::{CellRange, CellRef};

const BUCKET_SHIFT: u32 = 10;
/// Ranges spanning more buckets than this are kept in the `tall` list.
const MAX_BUCKETS: u64 = 64;

#[derive(Copy, Clone)]
struct Entry {
    seq: u64,
    range: CellRange,
    anchor: CellRef,
}

#[derive(Default)]
pub(crate) struct SpillIndex {
    by_anchor: FxHashMap<CellRef, Entry>,
    buckets: FxHashMap<u64, Vec<Entry>>,
    tall: Vec<Entry>,
    next_seq: u64,
}

fn span(r: CellRange) -> (u64, u64) {
    (r.r0 >> BUCKET_SHIFT, r.r1 >> BUCKET_SHIFT)
}

impl SpillIndex {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_anchor.is_empty()
    }

    /// Registers `range` for `anchor` (replacing the anchor's previous range).
    pub(crate) fn insert(&mut self, range: CellRange, anchor: CellRef) {
        self.remove(anchor);
        let e = Entry {
            seq: self.next_seq,
            range,
            anchor,
        };
        self.next_seq += 1;
        self.by_anchor.insert(anchor, e);
        let (b0, b1) = span(range);
        if b1 - b0 >= MAX_BUCKETS {
            self.tall.push(e);
        } else {
            for b in b0..=b1 {
                self.buckets.entry(b).or_default().push(e);
            }
        }
    }

    /// Forgets the range of `anchor`; returns it.
    pub(crate) fn remove(&mut self, anchor: CellRef) -> Option<CellRange> {
        let e = self.by_anchor.remove(&anchor)?;
        let (b0, b1) = span(e.range);
        if b1 - b0 >= MAX_BUCKETS {
            self.tall.retain(|t| t.anchor != anchor);
        } else {
            for b in b0..=b1 {
                if let Some(v) = self.buckets.get_mut(&b) {
                    v.retain(|t| t.anchor != anchor);
                    if v.is_empty() {
                        self.buckets.remove(&b);
                    }
                }
            }
        }
        Some(e.range)
    }

    /// The anchor of the (earliest-inserted) spill covering `at`.
    pub(crate) fn at(&self, at: CellRef) -> Option<CellRef> {
        let mut best: Option<&Entry> = None;
        let b = self.buckets.get(&(at.row >> BUCKET_SHIFT));
        for e in b.into_iter().flatten().chain(self.tall.iter()) {
            if e.range.contains(at) && best.is_none_or(|x| e.seq < x.seq) {
                best = Some(e);
            }
        }
        best.map(|e| e.anchor)
    }

    /// Calls `f` for every range intersecting `rect`, in insertion order.
    pub(crate) fn for_each_intersecting(
        &self,
        rect: CellRange,
        f: &mut dyn FnMut(CellRange, CellRef),
    ) {
        if self.by_anchor.is_empty() {
            return;
        }
        let hit = |e: &Entry| crate::util_intersect(e.range, rect).is_some();
        let mut found: Vec<Entry> = self.tall.iter().filter(|e| hit(e)).copied().collect();
        let (b0, b1) = span(rect);
        if b1 - b0 < self.buckets.len() as u64 {
            for b in b0..=b1 {
                if let Some(v) = self.buckets.get(&b) {
                    found.extend(v.iter().filter(|e| hit(e)));
                }
            }
        } else {
            for (b, v) in &self.buckets {
                if *b >= b0 && *b <= b1 {
                    found.extend(v.iter().filter(|e| hit(e)));
                }
            }
        }
        // A range in several buckets was found once per bucket.
        found.sort_unstable_by_key(|e| e.seq);
        found.dedup_by_key(|e| e.seq);
        for e in found {
            f(e.range, e.anchor);
        }
    }

    /// True when a range other than `anchor`'s intersects `rect`.
    pub(crate) fn any_other_intersecting(&self, rect: CellRange, anchor: CellRef) -> bool {
        let mut any = false;
        self.for_each_intersecting(rect, &mut |_, a| any |= a != anchor);
        any
    }

    /// Every registered range (unordered).
    pub(crate) fn ranges(&self) -> impl Iterator<Item = CellRange> + '_ {
        self.by_anchor.values().map(|e| e.range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The linear-scan implementation the index replaces.
    #[derive(Default)]
    struct Linear(Vec<(CellRange, CellRef)>);

    impl Linear {
        fn insert(&mut self, r: CellRange, a: CellRef) {
            self.0.retain(|(_, x)| *x != a);
            self.0.push((r, a));
        }
        fn remove(&mut self, a: CellRef) {
            self.0.retain(|(_, x)| *x != a);
        }
        fn at(&self, p: CellRef) -> Option<CellRef> {
            self.0.iter().find(|(r, _)| r.contains(p)).map(|(_, a)| *a)
        }
        fn hits(&self, rect: CellRange) -> Vec<(CellRange, CellRef)> {
            self.0
                .iter()
                .filter(|(r, _)| crate::util_intersect(*r, rect).is_some())
                .copied()
                .collect()
        }
    }

    fn rng(max_row: u64) -> impl Strategy<Value = CellRange> {
        (0..max_row, 0..6u32, 0..max_row, 0..4u32).prop_map(|(r, c, h, w)| CellRange {
            r0: r,
            c0: c,
            r1: r + h,
            c1: c + w,
        })
    }

    #[derive(Debug, Clone)]
    enum Op {
        Set(u8, CellRange),
        Clear(u8),
    }

    fn ops(max_row: u64) -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                (0..12u8, rng(max_row)).prop_map(|(a, r)| Op::Set(a, r)),
                (0..12u8).prop_map(Op::Clear),
            ],
            1..60,
        )
    }

    fn check(ops: Vec<Op>, probes: Vec<CellRange>) {
        let (mut ix, mut lin) = (SpillIndex::default(), Linear::default());
        for op in ops {
            match op {
                Op::Set(a, r) => {
                    let anchor = CellRef {
                        row: a as u64,
                        col: 9,
                    };
                    ix.insert(r, anchor);
                    lin.insert(r, anchor);
                }
                Op::Clear(a) => {
                    let anchor = CellRef {
                        row: a as u64,
                        col: 9,
                    };
                    ix.remove(anchor);
                    lin.remove(anchor);
                }
            }
            for p in &probes {
                for pt in [
                    CellRef {
                        row: p.r0,
                        col: p.c0,
                    },
                    CellRef {
                        row: p.r1,
                        col: p.c1,
                    },
                ] {
                    assert_eq!(ix.at(pt), lin.at(pt), "at {pt:?}");
                }
                let mut got = Vec::new();
                ix.for_each_intersecting(*p, &mut |r, a| got.push((r, a)));
                assert_eq!(got, lin.hits(*p), "rect {p:?}");
            }
            assert_eq!(ix.is_empty(), lin.0.is_empty());
            assert_eq!(ix.ranges().count(), lin.0.len());
        }
    }

    proptest! {
        #[test]
        fn matches_linear_small(o in ops(3000), probes in prop::collection::vec(rng(5000), 1..8)) {
            check(o, probes);
        }

        // Tall spills (many buckets) and the whole-column extreme.
        #[test]
        fn matches_linear_tall(o in ops(1 << 20), probes in prop::collection::vec(rng(1 << 20), 1..8)) {
            check(o, probes);
        }
    }

    #[test]
    fn column_tall_spill_is_not_bucketed() {
        let mut ix = SpillIndex::default();
        let a = CellRef { row: 0, col: 0 };
        ix.insert(
            CellRange {
                r0: 0,
                c0: 0,
                r1: 1_048_575,
                c1: 0,
            },
            a,
        );
        assert!(ix.buckets.is_empty());
        assert_eq!(
            ix.at(CellRef {
                row: 900_000,
                col: 0
            }),
            Some(a)
        );
        assert_eq!(ix.remove(a).map(|r| r.r1), Some(1_048_575));
        assert!(ix.is_empty());
    }
}
