//! Pivot tables: what a pivot reads (its source), where its output is on its sheet, and how it
//! summarises the source (its [`PivotSpec`]).
//!
//! The aggregation itself runs in `vg-query`; reading and writing the XLSX parts in `vg-xlsx`;
//! the document keeps the list and writes the output into cells (`vg-doc`).
//!
//! Like charts, a pivot follows inserted and deleted rows and columns ([`Pivot::moved`]): its
//! output moves when cells before it are inserted or deleted, and its source range grows and
//! shrinks with the source's rows. An edit that cuts through the output, deletes the source's
//! heading row or changes the source's columns cannot be followed: the pivot is dropped with a
//! [`PivotLoss`] that says why (Excel refuses such edits instead).
use crate::addr::CellRange;
use crate::chart::{ChartRef, SpanMap};
use crate::error::Result;
use crate::job::Cancel;
use crate::value::{Raw, Value};

/// How the values of a value field are summarised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PivotAgg {
    /// Sum of the numbers (text and blanks are ignored).
    Sum,
    /// Number of non-blank cells (Excel's "Count", like `COUNTA`).
    Count,
    /// Mean of the numbers.
    Average,
    /// Smallest number.
    Min,
    /// Largest number.
    Max,
}

impl PivotAgg {
    /// Every function, in menu order.
    pub const ALL: [PivotAgg; 5] = [
        PivotAgg::Sum,
        PivotAgg::Count,
        PivotAgg::Average,
        PivotAgg::Min,
        PivotAgg::Max,
    ];

    /// The name Excel shows (`Sum`, `Count`, ...).
    pub fn label(self) -> &'static str {
        match self {
            PivotAgg::Sum => "Sum",
            PivotAgg::Count => "Count",
            PivotAgg::Average => "Average",
            PivotAgg::Min => "Min",
            PivotAgg::Max => "Max",
        }
    }

    /// The `subtotal` attribute of a `<dataField>` (ST_DataConsolidateFunction).
    pub fn xlsx(self) -> &'static str {
        match self {
            PivotAgg::Sum => "sum",
            PivotAgg::Count => "count",
            PivotAgg::Average => "average",
            PivotAgg::Min => "min",
            PivotAgg::Max => "max",
        }
    }

    /// Reads a `subtotal` attribute; `None` for the functions not supported (product, stdDev,
    /// var, countNums, ...).
    pub fn from_xlsx(s: &str) -> Option<PivotAgg> {
        Some(match s {
            "sum" => PivotAgg::Sum,
            "count" => PivotAgg::Count,
            "average" => PivotAgg::Average,
            "min" => PivotAgg::Min,
            "max" => PivotAgg::Max,
            _ => return None,
        })
    }

    /// The caption of a value field over the source field `field`: `Sum of Sales`.
    pub fn caption(self, field: &str) -> String {
        format!("{} of {}", self.label(), field)
    }
}

/// One value field: a source column and how it is summarised.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PivotValue {
    /// Source column, 0-based within the source range.
    pub field: u32,
    pub agg: PivotAgg,
}

/// A report filter: rows whose item in `field` is one of `hidden` are left out.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PivotFilter {
    /// Source column, 0-based within the source range.
    pub field: u32,
    /// Items left out, as displayed (`(blank)` for blank cells); compared without regard to
    /// case, like Excel's items. Items that appear later are shown.
    pub hidden: Vec<String>,
}

/// How a pivot summarises its source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PivotSpec {
    /// Row fields, outermost first (source columns).
    pub rows: Vec<u32>,
    /// Column fields, outermost first.
    pub cols: Vec<u32>,
    pub values: Vec<PivotValue>,
    pub filters: Vec<PivotFilter>,
}

impl PivotSpec {
    /// Whether it shows anything (a row, column or value field).
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cols.is_empty() && self.values.is_empty()
    }

    /// Every source column it uses.
    pub fn fields(&self) -> impl Iterator<Item = u32> + '_ {
        self.rows
            .iter()
            .chain(&self.cols)
            .copied()
            .chain(self.values.iter().map(|v| v.field))
            .chain(self.filters.iter().map(|f| f.field))
    }

    /// Whether every field is a column of a source `width` columns wide.
    pub fn fits(&self, width: u32) -> bool {
        self.fields().all(|f| f < width)
    }
}

/// What a pivot reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PivotSource {
    /// A range of a sheet; its first row holds the field names.
    Range(ChartRef),
    /// An Excel table (or a defined name), by name: it follows the table.
    Named(String),
}

impl PivotSource {
    /// The range, for a range source.
    pub fn range(&self) -> Option<&ChartRef> {
        match self {
            PivotSource::Range(r) => Some(r),
            PivotSource::Named(_) => None,
        }
    }
}

/// One pivot table of a sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct Pivot {
    /// Its name (`PivotTable1`), unique within its sheet.
    pub name: String,
    pub source: PivotSource,
    /// The table's body: the cells of XLSX `<location ref>`, filters excluded.
    pub location: CellRange,
    /// Rows above `location` taken by the report filters (one per filter plus a blank row; 0
    /// when it has none).
    pub page_rows: u32,
    /// The layout; `None` for a pivot of a file whose layout is not understood (it is kept as
    /// it is but cannot be refreshed).
    pub spec: Option<PivotSpec>,
    /// The source's field names, as last read.
    pub fields: Vec<String>,
}

/// Why a pivot cannot follow a row or column edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotLoss {
    /// Every cell of the pivot was deleted.
    Location,
    /// Rows or columns were inserted or deleted inside the pivot.
    Cut,
    /// The source's heading row, or all of its columns, was deleted.
    Source,
    /// Columns were inserted or deleted inside the source (its fields changed).
    SourceColumns,
}

impl PivotLoss {
    /// Why, in words, for the save warning.
    pub fn reason(self) -> &'static str {
        match self {
            PivotLoss::Location => "its cells were deleted",
            PivotLoss::Cut => "rows or columns were inserted or deleted inside it",
            PivotLoss::Source => "its source data was deleted",
            PivotLoss::SourceColumns => "columns were inserted or deleted in its source data",
        }
    }
}

/// What a row or column edit did to a pivot.
#[derive(Clone, Debug, PartialEq)]
pub enum PivotMove {
    Same,
    Moved(Box<Pivot>),
    Gone(PivotLoss),
}

impl Pivot {
    /// Every cell it occupies: the body and the filter rows above it.
    pub fn extent(&self) -> CellRange {
        CellRange {
            r0: self.location.r0.saturating_sub(u64::from(self.page_rows)),
            ..self.location
        }
    }

    /// The pivot after rows or columns of sheet `sheet` moved (`m`). `home` says whether the
    /// pivot itself is on that sheet (then its cells move); a range source on that sheet
    /// follows its rows.
    pub fn moved(&self, home: bool, sheet: &str, m: &dyn SpanMap) -> PivotMove {
        let mut p = self.clone();
        let mut changed = false;
        if home {
            let e = self.extent();
            let (Some((r0, r1)), Some((c0, c1))) = (m.rows(e.r0, e.r1), m.cols(e.c0, e.c1)) else {
                return PivotMove::Gone(PivotLoss::Location);
            };
            if r1 - r0 != e.r1 - e.r0 || c1 - c0 != e.c1 - e.c0 {
                return PivotMove::Gone(PivotLoss::Cut);
            }
            let top = r0 + u64::from(self.page_rows);
            if (top, c0) != (self.location.r0, self.location.c0) {
                changed = true;
                p.location = CellRange {
                    r0: top,
                    c0,
                    r1: top + self.location.rows() - 1,
                    c1: c0 + self.location.cols() - 1,
                };
            }
        }
        if let PivotSource::Range(r) = &self.source {
            if r.is_on(sheet) {
                let g = r.range;
                // The heading row must survive (it names the fields).
                let Some((h, _)) = m.rows(g.r0, g.r0) else {
                    return PivotMove::Gone(PivotLoss::Source);
                };
                let (Some((r0, r1)), Some((c0, c1))) = (m.rows(g.r0, g.r1), m.cols(g.c0, g.c1))
                else {
                    return PivotMove::Gone(PivotLoss::Source);
                };
                if c1 - c0 != g.c1 - g.c0 {
                    return PivotMove::Gone(PivotLoss::SourceColumns);
                }
                debug_assert_eq!(h, r0);
                let ng = CellRange { r0, c0, r1, c1 };
                if ng != g {
                    changed = true;
                    p.source = PivotSource::Range(ChartRef {
                        sheet: r.sheet.clone(),
                        range: ng,
                    });
                }
            }
        }
        if changed {
            PivotMove::Moved(Box::new(p))
        } else {
            PivotMove::Same
        }
    }

    /// Renames the sheet a range source reads.
    pub fn rename_sheet(&mut self, old: &str, new: &str) {
        if let PivotSource::Range(r) = &mut self.source {
            if r.is_on(old) {
                r.sheet = new.to_string();
            }
        }
    }

    /// Whether the pivot's cells overlap `r`.
    pub fn overlaps(&self, r: &CellRange) -> bool {
        let e = self.extent();
        e.r0 <= r.r1 && r.r0 <= e.r1 && e.c0 <= r.c1 && r.c0 <= e.c1
    }
}

/// Read access to the rows a pivot summarises, for a background thread (implemented by the
/// document over its sheets; may block on disk).
pub trait PivotRows: Send + Sync {
    /// Visits the rows of `range` on sheet `sheet` in order, each with the cells of columns
    /// `range.c0..=range.c1` (`cells.len() == range.cols()`); rows past the sheet's data are not
    /// visited. Checks `cancel` regularly. `Err` when the sheet does not exist.
    fn read_rows(
        &self,
        sheet: &str,
        range: CellRange,
        cancel: &Cancel,
        f: &mut dyn FnMut(u64, &[Raw<'_>]),
    ) -> Result<()>;
}

/// The distinct items of one field, in the pivot's order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotItems {
    /// Source column.
    pub field: u32,
    /// The items, sorted the way Excel sorts pivot items (numbers, text, logicals, errors,
    /// blank last); `Value::Empty` is the blank item.
    pub items: Vec<Value>,
    /// Per item: left out by a report filter.
    pub hidden: Vec<bool>,
}

/// How a computed pivot is laid out (what an XLSX pivot table definition describes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotLayout {
    /// The items of every field on an axis or filter, in the order the fields first appear
    /// in rows, columns, filters.
    pub items: Vec<PivotItems>,
    /// The row lines, in order: per row field the index of its item (into that field's
    /// [`PivotItems::items`]).
    pub row_tuples: Vec<Vec<u32>>,
    /// The column entries, the same way for the column fields.
    pub col_tuples: Vec<Vec<u32>>,
    /// Header rows at the top of the body.
    pub header_rows: u32,
    /// Columns of row labels at the left of the body.
    pub label_cols: u32,
    /// Source rows read (heading excluded).
    pub records: u64,
}

impl PivotLayout {
    /// The items of `field`, if it is on an axis or filter.
    pub fn items_of(&self, field: u32) -> Option<&PivotItems> {
        self.items.iter().find(|i| i.field == field)
    }
}

/// A computed pivot: its cells (body and filter rows) and their layout.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotOutput {
    /// Row-major cells: the filter rows (one per filter, then a blank row) and the body.
    pub cells: Vec<Vec<Value>>,
    /// Number of the filter rows at the top of `cells`.
    pub page_rows: u32,
    /// Width of the widest row of `cells`.
    pub width: u32,
    pub layout: PivotLayout,
    /// The source's field names (its heading row).
    pub fields: Vec<String>,
}

/// How an item is displayed and compared in filters: `(blank)` for a blank cell.
pub fn item_text(v: &Value) -> String {
    match v {
        Value::Empty => "(blank)".to_string(),
        Value::Number(x) => crate::table::header_number_text(*x),
        Value::Bool(true) => "TRUE".to_string(),
        Value::Bool(false) => "FALSE".to_string(),
        Value::Text(t) => t.to_string(),
        Value::Error(e) => e.as_str().to_string(),
        Value::Array(_) => String::new(),
    }
}

/// A unique pivot name (`PivotTable1`, `PivotTable2`, ...) not in `taken` (compared without
/// regard to case).
pub fn next_pivot_name<'a>(taken: impl Iterator<Item = &'a str> + Clone) -> String {
    (1u32..)
        .map(|i| format!("PivotTable{i}"))
        .find(|n| !taken.clone().any(|t| t.eq_ignore_ascii_case(n)))
        .unwrap_or_else(|| "PivotTable".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::Col;

    /// Insert (`n > 0`) or delete (`n < 0`) rows or columns at `at`.
    struct Edit {
        rows: bool,
        at: u64,
        n: i64,
    }

    impl Edit {
        fn span(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
            if self.n > 0 {
                let f = |x: u64| if x >= self.at { x + self.n as u64 } else { x };
                return Some((f(lo), f(hi)));
            }
            let n = (-self.n) as u64;
            let end = self.at + n;
            let f = |x: u64| if x >= end { x - n } else { x };
            let lo2 = if (self.at..end).contains(&lo) {
                end
            } else {
                lo
            };
            let hi2 = if (self.at..end).contains(&hi) {
                self.at.checked_sub(1)?
            } else {
                hi
            };
            if lo2 > hi2 {
                return None;
            }
            Some((f(lo2), f(hi2)))
        }
    }

    impl SpanMap for Edit {
        fn rows(&self, lo: u64, hi: u64) -> Option<(u64, u64)> {
            if self.rows {
                self.span(lo, hi)
            } else {
                Some((lo, hi))
            }
        }
        fn cols(&self, lo: Col, hi: Col) -> Option<(Col, Col)> {
            if self.rows {
                return Some((lo, hi));
            }
            let (a, b) = self.span(u64::from(lo), u64::from(hi))?;
            Some((a as Col, b as Col))
        }
    }

    fn range(r0: u64, c0: Col, r1: u64, c1: Col) -> CellRange {
        CellRange { r0, c0, r1, c1 }
    }

    fn pivot() -> Pivot {
        Pivot {
            name: "PivotTable1".into(),
            source: PivotSource::Range(ChartRef {
                sheet: "Data".into(),
                range: range(0, 0, 99, 3),
            }),
            location: range(4, 5, 10, 7),
            page_rows: 2,
            spec: Some(PivotSpec {
                rows: vec![0],
                cols: vec![],
                values: vec![PivotValue {
                    field: 3,
                    agg: PivotAgg::Sum,
                }],
                filters: vec![PivotFilter {
                    field: 1,
                    hidden: vec![],
                }],
            }),
            fields: vec!["a".into(), "b".into(), "c".into(), "d".into()],
        }
    }

    #[test]
    fn extent_includes_filters() {
        assert_eq!(pivot().extent(), range(2, 5, 10, 7));
        assert!(pivot().overlaps(&range(2, 7, 2, 7)));
        assert!(!pivot().overlaps(&range(11, 5, 12, 7)));
    }

    #[test]
    fn moves_with_rows_above_and_left() {
        let p = pivot();
        let m = Edit {
            rows: true,
            at: 0,
            n: 3,
        };
        let PivotMove::Moved(q) = p.moved(true, "Report", &m) else {
            panic!()
        };
        assert_eq!(q.location, range(7, 5, 13, 7));
        // The source is on another sheet: unchanged.
        assert_eq!(q.source, p.source);
        let m = Edit {
            rows: false,
            at: 1,
            n: -2,
        };
        let PivotMove::Moved(q) = p.moved(true, "Report", &m) else {
            panic!()
        };
        assert_eq!(q.location, range(4, 3, 10, 5));
        // Below or right of it: nothing moves.
        let m = Edit {
            rows: true,
            at: 11,
            n: 5,
        };
        assert_eq!(p.moved(true, "Report", &m), PivotMove::Same);
    }

    #[test]
    fn edits_inside_drop_it() {
        let p = pivot();
        for (rows, at, n, want) in [
            (true, 5, 1, PivotLoss::Cut),
            (true, 3, 1, PivotLoss::Cut),
            (false, 6, -1, PivotLoss::Cut),
            (true, 0, -20, PivotLoss::Location),
            (false, 5, -3, PivotLoss::Location),
        ] {
            assert_eq!(
                p.moved(true, "Report", &Edit { rows, at, n }),
                PivotMove::Gone(want),
                "{rows} {at} {n}"
            );
        }
    }

    #[test]
    fn source_follows_its_rows() {
        let p = pivot();
        let PivotMove::Moved(q) = p.moved(
            false,
            "DATA",
            &Edit {
                rows: true,
                at: 50,
                n: 10,
            },
        ) else {
            panic!()
        };
        assert_eq!(q.source.range().unwrap().range, range(0, 0, 109, 3));
        let PivotMove::Moved(q) = p.moved(
            false,
            "Data",
            &Edit {
                rows: true,
                at: 10,
                n: -5,
            },
        ) else {
            panic!()
        };
        assert_eq!(q.source.range().unwrap().range, range(0, 0, 94, 3));
        // The heading row deleted, columns of the source changed.
        assert_eq!(
            p.moved(
                false,
                "Data",
                &Edit {
                    rows: true,
                    at: 0,
                    n: -1
                }
            ),
            PivotMove::Gone(PivotLoss::Source)
        );
        assert_eq!(
            p.moved(
                false,
                "Data",
                &Edit {
                    rows: false,
                    at: 1,
                    n: 1
                }
            ),
            PivotMove::Gone(PivotLoss::SourceColumns)
        );
        // Columns inserted before the source move it.
        let PivotMove::Moved(q) = p.moved(
            false,
            "Data",
            &Edit {
                rows: false,
                at: 0,
                n: 2,
            },
        ) else {
            panic!()
        };
        assert_eq!(q.source.range().unwrap().range, range(0, 2, 99, 5));
    }

    #[test]
    fn named_sources_and_names() {
        let mut p = pivot();
        p.source = PivotSource::Named("Sales".into());
        assert_eq!(
            p.moved(
                false,
                "Data",
                &Edit {
                    rows: true,
                    at: 0,
                    n: -1
                }
            ),
            PivotMove::Same
        );
        let mut q = pivot();
        q.rename_sheet("data", "Data 2");
        assert_eq!(q.source.range().unwrap().sheet, "Data 2");
        assert_eq!(
            next_pivot_name(["pivottable1", "PivotTable3"].into_iter()),
            "PivotTable2"
        );
        assert_eq!(PivotAgg::Average.caption("Sales"), "Average of Sales");
        for a in PivotAgg::ALL {
            assert_eq!(PivotAgg::from_xlsx(a.xlsx()), Some(a));
        }
        assert!(pivot().spec.unwrap().fits(4));
        assert!(!pivot().spec.unwrap().fits(3));
    }
}
