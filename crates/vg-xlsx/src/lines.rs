//! The rows and columns of a sheet that have a height of their own, are hidden or are grouped,
//! carried from the opened file to the saved one with the rest of its layout
//! ([`crate::KeptLayout`]).
use std::sync::Arc;

/// The deepest group Excel has.
pub(crate) const MAX_LEVEL: u8 = 7;

/// What a row or column has besides its cells, style and (a column) width.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LineFormat {
    /// The height, in points.
    pub ht: Option<f32>,
    pub hidden: bool,
    /// How many groups it is in.
    pub level: u8,
    /// The group it sums up is folded.
    pub collapsed: bool,
    /// Rows are hidden on this sheet unless the file has them (`zeroHeight`): it has this one,
    /// so it must be written even without cells.
    pub listed: bool,
}

impl LineFormat {
    pub fn is_default(&self) -> bool {
        *self == LineFormat::default()
    }

    /// What lines inserted among such ones get. Never hidden: what is typed in them would be
    /// gone from sight.
    fn inserted(self, listed: bool) -> LineFormat {
        LineFormat {
            hidden: false,
            collapsed: false,
            listed,
            ..self
        }
    }
}

/// The lines `lo..=hi`, which have one format.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Run {
    pub lo: u32,
    pub hi: u32,
    pub fmt: LineFormat,
}

/// Adds lines to `runs`, which end before them.
pub(crate) fn push(runs: &mut Vec<Run>, lo: u32, hi: u32, fmt: LineFormat) {
    if fmt.is_default() || lo > hi {
        return;
    }
    match runs.last_mut() {
        Some(l) if lo == l.hi + 1 && fmt == l.fmt => l.hi = hi,
        _ => runs.push(Run { lo, hi, fmt }),
    }
}

/// Calls the function with where the lines of a span are now, piece by piece.
pub(crate) type Pieces<'a> = &'a dyn Fn(u32, u32, &mut dyn FnMut(u32, u32));

/// The runs after lines were inserted and deleted, on a sheet of `max` lines. `listed`: lines the
/// file does not have are hidden.
pub(crate) fn remap(runs: &[Run], max: u32, listed: bool, pieces: Pieces<'_>) -> Vec<Run> {
    let mut out = Vec::new();
    // The line after the last one placed, before and after the move.
    let (mut old_end, mut end) = (0, 0);
    for r in runs {
        // Inserted between this run and the one before it.
        let mut gap = LineFormat {
            listed,
            ..LineFormat::default()
        };
        let mut joined = r.lo == old_end;
        pieces(r.lo, r.hi, &mut |lo, hi| {
            if lo >= max {
                return;
            }
            if joined && lo > end {
                push(&mut out, end, lo - 1, gap);
            }
            push(&mut out, lo, hi.min(max - 1), r.fmt);
            (joined, end, gap) = (true, hi.saturating_add(1), r.fmt.inserted(listed));
        });
        old_end = r.hi + 1;
    }
    out
}

/// The runs with the lines `lo..=hi` not hidden.
pub(crate) fn show(runs: &[Run], lo: u32, hi: u32, listed: bool) -> Vec<Run> {
    let mut out = Vec::new();
    for r in runs {
        if !r.fmt.hidden || r.hi < lo || r.lo > hi {
            push(&mut out, r.lo, r.hi, r.fmt);
            continue;
        }
        let shown = LineFormat {
            hidden: false,
            listed,
            ..r.fmt
        };
        if r.lo < lo {
            push(&mut out, r.lo, lo - 1, r.fmt);
        }
        push(&mut out, r.lo.max(lo), r.hi.min(hi), shown);
        if r.hi > hi {
            push(&mut out, hi + 1, r.hi, r.fmt);
        }
    }
    out
}

pub(crate) fn max_level(runs: &[Run]) -> u8 {
    runs.iter().map(|r| r.fmt.level).max().unwrap_or(0)
}

/// Goes through runs line by line.
#[derive(Default)]
pub(crate) struct Lines {
    runs: Arc<[Run]>,
    pos: usize,
    /// The first line that was not taken yet.
    line: u32,
}

impl Lines {
    pub fn new(runs: Arc<[Run]>) -> Lines {
        Lines {
            runs,
            ..Lines::default()
        }
    }

    /// The next line that has a format.
    pub fn next(&self) -> Option<u64> {
        let r = self.runs.get(self.pos)?;
        Some(u64::from(r.lo.max(self.line)))
    }

    /// The format of `line`, when that of all lines before it was taken.
    pub fn take(&mut self, line: u64) -> LineFormat {
        if self.next() != Some(line) {
            return LineFormat::default();
        }
        let r = self.runs[self.pos];
        self.line = line as u32 + 1;
        if r.hi < self.line {
            self.pos += 1;
        }
        r.fmt
    }
}

/// The attributes of a `<row>` or `<col>` for `f`.
pub(crate) fn push_attrs(b: &mut Vec<u8>, f: &LineFormat) {
    if let Some(ht) = f.ht {
        b.extend_from_slice(format!(" ht=\"{ht}\" customHeight=\"1\"").as_bytes());
    }
    if f.hidden {
        b.extend_from_slice(b" hidden=\"1\"");
    }
    if f.level > 0 {
        b.extend_from_slice(format!(" outlineLevel=\"{}\"", f.level).as_bytes());
    }
    if f.collapsed {
        b.extend_from_slice(b" collapsed=\"1\"");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIDDEN: LineFormat = LineFormat {
        ht: None,
        hidden: true,
        level: 2,
        collapsed: false,
        listed: false,
    };

    fn run(lo: u32, hi: u32, fmt: LineFormat) -> Run {
        Run { lo, hi, fmt }
    }

    /// Lines `at..at + n` were deleted and `m` were inserted there.
    fn moved(runs: &[Run], at: u32, n: u32, m: u32, listed: bool) -> Vec<Run> {
        remap(runs, 100, listed, &|lo, hi, f| {
            for i in lo..=hi {
                if i < at {
                    f(i, i);
                } else if i >= at + n {
                    f(i - n + m, i - n + m);
                }
            }
        })
    }

    #[test]
    fn inserted_lines_are_not_hidden() {
        let shown = LineFormat {
            hidden: false,
            ..HIDDEN
        };
        let r = [run(2, 5, HIDDEN)];
        assert_eq!(
            moved(&r, 4, 0, 2, false),
            [run(2, 3, HIDDEN), run(4, 5, shown), run(6, 7, HIDDEN)]
        );
        // As many as were deleted there: the run looks as if nothing happened.
        assert_eq!(
            moved(&r, 3, 1, 1, false),
            [run(2, 2, HIDDEN), run(3, 3, shown), run(4, 5, HIDDEN)]
        );
        assert_eq!(moved(&r, 2, 0, 3, false), [run(5, 8, HIDDEN)]);
        assert_eq!(moved(&r, 2, 4, 1, false), []);
        assert_eq!(moved(&r, 0, 0, 96, false), [run(98, 99, HIDDEN)]);
    }

    #[test]
    fn lines_between_listed_ones_are_listed() {
        let listed = LineFormat {
            listed: true,
            ..LineFormat::default()
        };
        let r = [run(0, 1, listed), run(2, 3, HIDDEN), run(8, 8, listed)];
        assert_eq!(
            moved(&r, 2, 0, 2, true),
            [run(0, 3, listed), run(4, 5, HIDDEN), run(10, 10, listed)]
        );
        // Above all of them.
        assert_eq!(moved(&r[..1], 0, 0, 2, true), [run(0, 3, listed)]);
        // Among those the sheet hides: hidden like them until they have cells.
        assert_eq!(
            moved(&r, 6, 0, 2, true),
            [run(0, 1, listed), run(2, 3, HIDDEN), run(10, 10, listed)]
        );
    }

    #[test]
    fn a_part_of_a_run_is_shown() {
        let shown = LineFormat {
            hidden: false,
            ..HIDDEN
        };
        let r = [run(2, 9, HIDDEN)];
        assert_eq!(
            show(&r, 4, 5, false),
            [run(2, 3, HIDDEN), run(4, 5, shown), run(6, 9, HIDDEN)]
        );
        assert_eq!(show(&r, 0, 50, false), [run(2, 9, shown)]);
        assert_eq!(show(&r, 10, 50, false), r);
    }

    #[test]
    fn lines_are_taken_in_order() {
        let mut l = Lines::new(Arc::from([run(2, 3, HIDDEN), run(5, 5, HIDDEN)]));
        assert_eq!(l.next(), Some(2));
        assert_eq!(l.take(0), LineFormat::default());
        assert_eq!([l.take(2), l.take(3)], [HIDDEN; 2]);
        assert_eq!(l.take(4), LineFormat::default());
        assert_eq!(l.next(), Some(5));
        assert_eq!(l.take(5), HIDDEN);
        assert_eq!(l.next(), None);
    }
}
