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
use std::cmp::Ordering;
use vg_datetime::DateSystem;

/// How the values of a value field are summarised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PivotAgg {
    /// Sum of the numbers (text and blanks are ignored).
    Sum,
    /// Number of non-blank cells (Excel's "Count", like `COUNTA`).
    Count,
    /// Mean of the numbers.
    Average,
    /// Largest number.
    Max,
    /// Smallest number.
    Min,
    /// Product of the numbers.
    Product,
    /// Number of numbers (Excel's "Count Numbers", like `COUNT`).
    CountNums,
    /// Sample standard deviation.
    StdDev,
    /// Population standard deviation.
    StdDevp,
    /// Sample variance.
    Var,
    /// Population variance.
    Varp,
}

impl PivotAgg {
    /// Every function, in Excel's menu order.
    pub const ALL: [PivotAgg; 11] = [
        PivotAgg::Sum,
        PivotAgg::Count,
        PivotAgg::Average,
        PivotAgg::Max,
        PivotAgg::Min,
        PivotAgg::Product,
        PivotAgg::CountNums,
        PivotAgg::StdDev,
        PivotAgg::StdDevp,
        PivotAgg::Var,
        PivotAgg::Varp,
    ];

    /// The name Excel lists (`Sum`, `Count Numbers`, ...).
    pub fn label(self) -> &'static str {
        match self {
            PivotAgg::Sum => "Sum",
            PivotAgg::Count => "Count",
            PivotAgg::Average => "Average",
            PivotAgg::Max => "Max",
            PivotAgg::Min => "Min",
            PivotAgg::Product => "Product",
            PivotAgg::CountNums => "Count Numbers",
            PivotAgg::StdDev => "StdDev",
            PivotAgg::StdDevp => "StdDevp",
            PivotAgg::Var => "Var",
            PivotAgg::Varp => "Varp",
        }
    }

    /// The `subtotal` attribute of a `<dataField>` (ST_DataConsolidateFunction).
    pub fn xlsx(self) -> &'static str {
        match self {
            PivotAgg::Sum => "sum",
            PivotAgg::Count => "count",
            PivotAgg::Average => "average",
            PivotAgg::Max => "max",
            PivotAgg::Min => "min",
            PivotAgg::Product => "product",
            PivotAgg::CountNums => "countNums",
            PivotAgg::StdDev => "stdDev",
            PivotAgg::StdDevp => "stdDevp",
            PivotAgg::Var => "var",
            PivotAgg::Varp => "varp",
        }
    }

    /// Reads a `subtotal` attribute; `None` for an unknown function.
    pub fn from_xlsx(s: &str) -> Option<PivotAgg> {
        PivotAgg::ALL.into_iter().find(|a| a.xlsx() == s)
    }

    /// The caption of a value field over the source field `field`: `Sum of Sales` (Excel
    /// says `Count of Sales` for Count Numbers too).
    pub fn caption(self, field: &str) -> String {
        let name = match self {
            PivotAgg::CountNums => "Count",
            a => a.label(),
        };
        format!("{name} of {field}")
    }
}

/// The item a "difference from" is taken from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PivotBase {
    /// The item before it.
    Previous,
    /// The item after it.
    Next,
    /// This item, as displayed (compared without regard to case).
    Item(String),
}

/// "Show values as": what a value field displays instead of the summary itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum PivotShow {
    /// The summary itself.
    #[default]
    Normal,
    PercentOfGrand,
    /// Percent of the row's grand total.
    PercentOfRow,
    /// Percent of the column's grand total.
    PercentOfCol,
    /// Difference from the value at another item of the field `field`.
    Difference {
        field: u32,
        base: PivotBase,
    },
    /// Running total along the items of `field`.
    RunningTotal {
        field: u32,
    },
    /// Rank among the items of `field` (1 = smallest, or largest when `descending`).
    Rank {
        field: u32,
        descending: bool,
    },
}

impl PivotShow {
    /// The base field, for those that have one.
    pub fn base_field(&self) -> Option<u32> {
        match self {
            PivotShow::Difference { field, .. }
            | PivotShow::RunningTotal { field }
            | PivotShow::Rank { field, .. } => Some(*field),
            _ => None,
        }
    }

    fn base_field_mut(&mut self) -> Option<&mut u32> {
        match self {
            PivotShow::Difference { field, .. }
            | PivotShow::RunningTotal { field }
            | PivotShow::Rank { field, .. } => Some(field),
            _ => None,
        }
    }

    /// Whether it shows percentages.
    pub fn is_percent(&self) -> bool {
        matches!(
            self,
            PivotShow::PercentOfGrand | PivotShow::PercentOfRow | PivotShow::PercentOfCol
        )
    }
}

/// One value field: a source column, how it is summarised and how the summary is shown.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PivotValue {
    /// Source column, 0-based within the source range.
    pub field: u32,
    pub agg: PivotAgg,
    pub show: PivotShow,
    /// Its caption, when it is not the usual one (`Sum of Sales`).
    pub name: Option<String>,
    /// The number format code of its cells; `None`: General (`0.00%` for percentages).
    pub num_fmt: Option<String>,
}

impl PivotValue {
    /// The summary `agg` of `field`, shown as it is.
    pub fn new(field: u32, agg: PivotAgg) -> PivotValue {
        PivotValue {
            field,
            agg,
            show: PivotShow::Normal,
            name: None,
            num_fmt: None,
        }
    }

    /// The number format code its cells get, if any.
    pub fn format(&self) -> Option<&str> {
        match &self.num_fmt {
            Some(f) => Some(f),
            None => self.show.is_percent().then_some("0.00%"),
        }
    }
}

/// A report filter: rows whose item in `field` is one of `hidden` are left out.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PivotFilter {
    /// The field (see [`PivotSpec`]).
    pub field: u32,
    /// Items left out, as displayed (`(blank)` for blank cells); compared without regard to
    /// case, like Excel's items. Items that appear later are shown.
    pub hidden: Vec<String>,
}

/// How the row fields are laid out (Excel's Report Layout).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PivotForm {
    /// Every row field in one column, inner items indented below their outer item.
    Compact,
    /// A column per row field, inner items below their outer item.
    Outline,
    /// A column per row field, the first inner item on the line of its outer item.
    #[default]
    Tabular,
}

impl PivotForm {
    pub const ALL: [PivotForm; 3] = [PivotForm::Compact, PivotForm::Outline, PivotForm::Tabular];

    pub fn label(self) -> &'static str {
        match self {
            PivotForm::Compact => "Compact",
            PivotForm::Outline => "Outline",
            PivotForm::Tabular => "Tabular",
        }
    }
}

/// The order of a field's items.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum PivotSort {
    /// By label: numbers, text, logicals, errors, blank last.
    #[default]
    Ascending,
    /// By label, reversed (blank still last).
    Descending,
    /// By the grand total of value field `value` (index into [`PivotSpec::values`]), within
    /// the outer item.
    Value { value: usize, descending: bool },
    /// In this order (items as displayed); items not listed follow, ascending. What a file
    /// whose items were dragged into place has.
    Manual(Vec<String>),
}

/// Settings of a field on the rows or columns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PivotFieldOptions {
    pub field: u32,
    /// Whether its items get a subtotal (never shown for the innermost field).
    pub subtotal: bool,
    pub sort: PivotSort,
}

/// A calendar unit dates are grouped by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PivotDateUnit {
    Days,
    Months,
    Quarters,
    Years,
}

impl PivotDateUnit {
    /// Every unit, finest first.
    pub const ALL: [PivotDateUnit; 4] = [
        PivotDateUnit::Days,
        PivotDateUnit::Months,
        PivotDateUnit::Quarters,
        PivotDateUnit::Years,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PivotDateUnit::Days => "Days",
            PivotDateUnit::Months => "Months",
            PivotDateUnit::Quarters => "Quarters",
            PivotDateUnit::Years => "Years",
        }
    }

    /// The `groupBy` attribute of a `<rangePr>`.
    pub fn xlsx(self) -> &'static str {
        match self {
            PivotDateUnit::Days => "days",
            PivotDateUnit::Months => "months",
            PivotDateUnit::Quarters => "quarters",
            PivotDateUnit::Years => "years",
        }
    }

    pub fn from_xlsx(s: &str) -> Option<PivotDateUnit> {
        PivotDateUnit::ALL.into_iter().find(|u| u.xlsx() == s)
    }
}

/// What a group's items stand for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PivotGroupBy {
    /// Dates by calendar unit.
    Date(PivotDateUnit),
    /// Numbers in bins of this width (positive).
    Number(f64),
}

/// A field whose items are groups of the values of a source column. Grouping dates by several
/// units makes several fields: the finest keeps the column's own field number, the others get
/// the numbers after the last source column.
#[derive(Clone, Debug, PartialEq)]
pub struct PivotGroup {
    /// The number the grouped field has in the spec: `field` itself, or one past the source's
    /// columns.
    pub id: u32,
    /// The source column.
    pub field: u32,
    pub by: PivotGroupBy,
    /// First value grouped (a date serial or a number); smaller ones share one item. `None`:
    /// the smallest value.
    pub start: Option<f64>,
    /// Last value grouped; `None`: the largest value.
    pub end: Option<f64>,
    /// Field name, for `id != field`.
    pub name: String,
}

/// How a pivot summarises its source. Fields are source columns, 0-based within the source
/// range, or the `id`s of [`Self::groups`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotSpec {
    /// Row fields, outermost first.
    pub rows: Vec<u32>,
    /// Column fields, outermost first.
    pub cols: Vec<u32>,
    pub values: Vec<PivotValue>,
    pub filters: Vec<PivotFilter>,
    pub form: PivotForm,
    /// Subtotals follow their group (always so in tabular form and for columns) instead of
    /// being on the line of the outer item.
    pub subtotals_below: bool,
    /// Settings of the fields that differ from the default (no subtotal, ascending).
    pub options: Vec<PivotFieldOptions>,
    /// Grouped fields, in `id` order.
    pub groups: Vec<PivotGroup>,
    /// The heading of the value fields beside the column fields' names; `None`: `Values`.
    pub values_caption: Option<String>,
    /// Leave out the grand totals of the rows (the last columns).
    pub hide_row_totals: bool,
    /// Leave out the grand totals of the columns (the last row).
    pub hide_col_totals: bool,
}

impl PivotSpec {
    /// Whether it shows anything (a row, column or value field).
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cols.is_empty() && self.values.is_empty()
    }

    /// Every field on an axis or filter.
    pub fn axis_fields(&self) -> impl Iterator<Item = u32> + '_ {
        self.rows
            .iter()
            .chain(&self.cols)
            .copied()
            .chain(self.filters.iter().map(|f| f.field))
    }

    /// Every source column it uses.
    pub fn fields(&self) -> impl Iterator<Item = u32> + '_ {
        self.axis_fields()
            .map(|f| self.source_col(f))
            .chain(self.values.iter().map(|v| v.field))
    }

    /// The group that field `id` is, if it is grouped.
    pub fn group(&self, id: u32) -> Option<&PivotGroup> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// The source column of field `id`.
    pub fn source_col(&self, id: u32) -> u32 {
        self.group(id).map_or(id, |g| g.field)
    }

    /// The settings of field `id`.
    pub fn option(&self, id: u32) -> PivotFieldOptions {
        self.options
            .iter()
            .find(|o| o.field == id)
            .cloned()
            .unwrap_or(PivotFieldOptions {
                field: id,
                ..Default::default()
            })
    }

    /// Changes the settings of the field `o.field`.
    pub fn set_option(&mut self, o: PivotFieldOptions) {
        self.options.retain(|x| x.field != o.field);
        let plain = PivotFieldOptions {
            field: o.field,
            ..Default::default()
        };
        if o != plain {
            self.options.push(o);
            self.options.sort_by_key(|x| x.field);
        }
    }

    /// Whether it is consistent for a source `width` columns wide: every field exists, group
    /// numbers past the source are consecutive, and each belongs to a grouped column.
    pub fn fits(&self, width: u32) -> bool {
        let known = |f: u32| f < width || self.group(f).is_some();
        let mut next = width;
        for g in &self.groups {
            if g.id != g.field {
                if g.id != next || self.group(g.field).is_none() {
                    return false;
                }
                next += 1;
            }
            let by_ok = match g.by {
                PivotGroupBy::Number(w) => w.is_finite() && w > 0.0 && g.id == g.field,
                PivotGroupBy::Date(_) => true,
            };
            if g.field >= width || !by_ok {
                return false;
            }
        }
        self.axis_fields().all(known)
            && self
                .values
                .iter()
                .all(|v| v.field < width && v.show.base_field().is_none_or(known))
            && self.options.iter().all(|o| {
                known(o.field)
                    && match o.sort {
                        PivotSort::Value { value, .. } => value < self.values.len(),
                        _ => true,
                    }
            })
    }

    /// The name of field `id`, given the source's field names.
    pub fn field_name<'a>(&'a self, id: u32, fields: &'a [String]) -> &'a str {
        match fields.get(id as usize) {
            Some(n) => n,
            None => self.group(id).map_or("", |g| &g.name),
        }
    }

    /// The captions of the value fields. They are unique and differ from the source's field
    /// names (Excel requires both): a second `Sum of Sales` is `Sum of Sales2`.
    pub fn captions(&self, fields: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(self.values.len());
        for v in &self.values {
            let base = match &v.name {
                Some(n) => n.clone(),
                None => v.agg.caption(self.field_name(v.field, fields)),
            };
            let low = base.to_lowercase();
            let taken = |n: &str| fields.iter().chain(&out).any(|o| o.to_lowercase() == n);
            let name = if taken(&low) {
                (2u32..)
                    .find(|i| !taken(&format!("{low}{i}")))
                    .map_or(base.clone(), |i| format!("{base}{i}"))
            } else {
                base
            };
            out.push(name);
        }
        out
    }

    /// Removes field `id` from the rows, columns and filters.
    pub fn remove_from_axes(&mut self, id: u32) {
        self.rows.retain(|&x| x != id);
        self.cols.retain(|&x| x != id);
        self.filters.retain(|x| x.field != id);
    }

    /// Removes value field `index` (a sort by it becomes ascending).
    pub fn remove_value(&mut self, index: usize) {
        if index >= self.values.len() {
            return;
        }
        self.values.remove(index);
        for o in &mut self.options {
            if let PivotSort::Value { value, .. } = &mut o.sort {
                if *value == index {
                    o.sort = PivotSort::Ascending;
                } else if *value > index {
                    *value -= 1;
                }
            }
        }
    }

    /// Swaps two value fields (sorts by them follow).
    pub fn swap_values(&mut self, a: usize, b: usize) {
        if a.max(b) >= self.values.len() {
            return;
        }
        self.values.swap(a, b);
        for o in &mut self.options {
            if let PivotSort::Value { value, .. } = &mut o.sort {
                if *value == a {
                    *value = b;
                } else if *value == b {
                    *value = a;
                }
            }
        }
    }

    /// Ungroups source column `field`: the fields made for its units go away.
    pub fn ungroup(&mut self, field: u32, width: u32) {
        let gone: Vec<u32> = self
            .groups
            .iter()
            .filter(|g| g.field == field && g.id != field)
            .map(|g| g.id)
            .collect();
        for &id in &gone {
            self.remove_from_axes(id);
            self.options.retain(|o| o.field != id);
        }
        for v in &mut self.values {
            if v.show.base_field().is_some_and(|f| gone.contains(&f)) {
                v.show = PivotShow::Normal;
            }
        }
        self.groups.retain(|g| g.field != field);
        // The labels change: hidden and dragged items no longer mean anything.
        self.forget_items(field);
        // Close the gaps in the numbers past the source's columns.
        let mut map: Vec<(u32, u32)> = Vec::new();
        let mut next = width;
        for g in &mut self.groups {
            if g.id != g.field {
                map.push((g.id, next));
                g.id = next;
                next += 1;
            }
        }
        let to = |f: &mut u32| {
            if let Some((_, n)) = map.iter().find(|(o, _)| o == f) {
                *f = *n;
            }
        };
        self.rows.iter_mut().for_each(to);
        self.cols.iter_mut().for_each(to);
        self.filters.iter_mut().for_each(|x| to(&mut x.field));
        self.options.iter_mut().for_each(|x| to(&mut x.field));
        for v in &mut self.values {
            if let Some(f) = v.show.base_field_mut() {
                to(f);
            }
        }
    }

    fn forget_items(&mut self, field: u32) {
        for f in &mut self.filters {
            if f.field == field {
                f.hidden.clear();
            }
        }
        for o in &mut self.options {
            if o.field == field && matches!(o.sort, PivotSort::Manual(_)) {
                o.sort = PivotSort::Ascending;
            }
        }
        for v in &mut self.values {
            if let PivotShow::Difference { field: f, base } = &mut v.show {
                if *f == field && matches!(base, PivotBase::Item(_)) {
                    *base = PivotBase::Previous;
                }
            }
        }
    }

    /// Groups source column `field` in bins of `width_of_bin` numbers.
    pub fn group_numbers(
        &mut self,
        field: u32,
        width_of_bin: f64,
        start: Option<f64>,
        end: Option<f64>,
        width: u32,
    ) {
        self.ungroup(field, width);
        self.groups.push(PivotGroup {
            id: field,
            field,
            by: PivotGroupBy::Number(width_of_bin),
            start,
            end,
            name: String::new(),
        });
        self.groups.sort_by_key(|g| g.id);
    }

    /// Groups the dates of source column `field` by `units`; the coarser units become fields
    /// of their own, placed before it where it is on the rows or columns, like Excel does.
    /// `fields` are the source's field names.
    pub fn group_dates(
        &mut self,
        field: u32,
        units: &[PivotDateUnit],
        start: Option<f64>,
        end: Option<f64>,
        fields: &[String],
    ) {
        let width = fields.len() as u32;
        self.ungroup(field, width);
        let mut units = units.to_vec();
        units.sort_unstable();
        units.dedup();
        let mut new = Vec::new();
        for (i, u) in units.iter().enumerate() {
            let id = if i == 0 {
                field
            } else {
                width + self.groups.iter().filter(|g| g.id != g.field).count() as u32
            };
            let name = if i == 0 {
                String::new()
            } else {
                let taken = |n: &str| {
                    fields
                        .iter()
                        .chain(self.groups.iter().map(|g| &g.name))
                        .any(|f| f.eq_ignore_ascii_case(n))
                };
                let base = u.label().to_string();
                if taken(&base) {
                    (2u32..)
                        .map(|k| format!("{base}{k}"))
                        .find(|n| !taken(n))
                        .unwrap_or(base)
                } else {
                    base
                }
            };
            self.groups.push(PivotGroup {
                id,
                field,
                by: PivotGroupBy::Date(*u),
                start,
                end,
                name,
            });
            if i > 0 {
                new.push(id);
            }
        }
        self.groups.sort_by_key(|g| g.id);
        let subtotal = self.option(field).subtotal;
        for axis in [&mut self.rows, &mut self.cols] {
            if let Some(at) = axis.iter().position(|&f| f == field) {
                // Coarsest first.
                axis.splice(at..at, new.iter().rev().copied());
            }
        }
        for id in new {
            self.set_option(PivotFieldOptions {
                field: id,
                subtotal,
                sort: PivotSort::Ascending,
            });
        }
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

    /// The date system of the source's dates.
    fn date_system(&self) -> DateSystem {
        DateSystem::Y1900
    }

    /// The date a text cell stands for, where the source's dates are text (a CSV).
    fn text_date(&self, _text: &str) -> Option<f64> {
        None
    }
}

/// What the items of a grouped field cover, for the XLSX cache.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PivotGroupRange {
    /// First value grouped (given, or found in the data).
    pub start: f64,
    /// Last value grouped; for dates found in the data, the day after the last one.
    pub end: f64,
    /// Smallest and largest value in the data.
    pub min: f64,
    pub max: f64,
    /// Every value is a whole number.
    pub integers: bool,
    /// The column has blank cells.
    pub blanks: bool,
}

/// The items of one field, in the order they are shown (for a field sorted by value:
/// ascending; the lines have the order).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotItems {
    /// The field.
    pub field: u32,
    /// The items; `Value::Empty` is the blank item. A plain field has the distinct values of
    /// its column; a grouped one every group, used or not, with one for smaller and one for
    /// larger values than those grouped.
    pub items: Vec<Value>,
    /// Per item: left out by a report filter.
    pub hidden: Vec<bool>,
    /// For a grouped field: per item its number in the unsorted list of groups. Empty: the
    /// items are in that order.
    pub shared: Vec<u32>,
    pub group: Option<PivotGroupRange>,
}

impl PivotItems {
    /// The number of item `k` in the cache's list of items.
    pub fn shared_index(&self, k: usize) -> u32 {
        self.shared.get(k).copied().unwrap_or(k as u32)
    }
}

/// What a row line or column entry of a pivot shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PivotLineKind {
    /// Items: all fields of the axis, or (compact and outline form) the outer ones, on a line
    /// of their own with their subtotal if it is not below.
    Items,
    /// The subtotal of an outer item, after its inner items.
    Subtotal,
    Grand,
}

/// One row line, or one column entry (which has a column per value field).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PivotLine {
    pub kind: PivotLineKind,
    /// The item of each field of the axis from the outermost one, as indices into the field's
    /// [`PivotItems::items`]; fewer than fields for an outer item or a subtotal, none for the
    /// grand total.
    pub items: Vec<u32>,
}

/// How a computed pivot is laid out (what an XLSX pivot table definition describes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotLayout {
    /// The items of every field on an axis or filter, in the order the fields first appear
    /// in rows, columns, filters.
    pub items: Vec<PivotItems>,
    /// The lines below the header, in order.
    pub row_lines: Vec<PivotLine>,
    /// The column entries, in order.
    pub col_lines: Vec<PivotLine>,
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

/// Excel's order of pivot items.
pub fn item_cmp(a: &Value, b: &Value) -> Ordering {
    fn class(v: &Value) -> u8 {
        match v {
            Value::Number(_) => 0,
            Value::Text(_) => 1,
            Value::Bool(_) => 2,
            Value::Error(_) => 3,
            Value::Empty | Value::Array(_) => 4,
        }
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.total_cmp(y),
        (Value::Text(x), Value::Text(y)) => {
            let lx = x.to_lowercase();
            let ly = y.to_lowercase();
            lx.cmp(&ly).then_with(|| x.cmp(y))
        }
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Error(x), Value::Error(y)) => (*x as u8).cmp(&(*y as u8)),
        _ => class(a).cmp(&class(b)),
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
                values: vec![PivotValue::new(3, PivotAgg::Sum)],
                filters: vec![PivotFilter {
                    field: 1,
                    hidden: vec![],
                }],
                ..Default::default()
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

    fn names() -> Vec<String> {
        ["Date", "Qty", "years"].map(String::from).to_vec()
    }

    #[test]
    fn grouping_dates_adds_fields_and_ungrouping_renumbers() {
        use PivotDateUnit::*;
        let mut s = PivotSpec {
            rows: vec![1, 0],
            values: vec![PivotValue::new(1, PivotAgg::Sum)],
            ..Default::default()
        };
        s.group_dates(0, &[Years, Months, Quarters], None, None, &names());
        // Months keep the column's number; Years is taken by a column.
        assert_eq!(s.rows, vec![1, 4, 3, 0]);
        assert_eq!(s.field_name(4, &names()), "Years2");
        assert_eq!(s.field_name(3, &names()), "Quarters");
        assert_eq!(s.source_col(4), 0);
        assert!(s.fits(3));
        // A second grouped column gets the next numbers; they close up when the first goes.
        s.group_dates(2, &[Years, Days], None, None, &names());
        s.filters.push(PivotFilter {
            field: 5,
            hidden: vec![],
        });
        s.values[0].show = PivotShow::RunningTotal { field: 5 };
        assert!(s.fits(3));
        s.ungroup(0, 3);
        assert_eq!(s.rows, vec![1, 0]);
        assert_eq!(s.filters[0].field, 3);
        assert_eq!(s.values[0].show.base_field(), Some(3));
        assert!(s.fits(3), "{s:?}");
        s.ungroup(2, 3);
        assert!(s.filters.is_empty() && s.groups.is_empty());
        assert_eq!(s.values[0].show, PivotShow::Normal);
        s.group_numbers(1, 0.0, None, None, 3);
        assert!(!s.fits(3), "a bin needs a width");
    }

    #[test]
    fn captions_are_unique() {
        let mut s = PivotSpec {
            values: vec![PivotValue::new(1, PivotAgg::Sum); 3],
            ..Default::default()
        };
        s.values[2].name = Some("Total".into());
        s.values.push(PivotValue::new(1, PivotAgg::CountNums));
        assert_eq!(
            s.captions(&names()),
            ["Sum of Qty", "Sum of Qty2", "Total", "Count of Qty"]
        );
    }

    #[test]
    fn sorts_follow_their_value_field() {
        let sort = |value| PivotSort::Value {
            value,
            descending: true,
        };
        let mut s = PivotSpec {
            rows: vec![0],
            values: vec![PivotValue::new(1, PivotAgg::Sum); 3],
            ..Default::default()
        };
        s.set_option(PivotFieldOptions {
            field: 0,
            subtotal: false,
            sort: sort(2),
        });
        s.swap_values(1, 2);
        assert_eq!(s.option(0).sort, sort(1));
        s.remove_value(0);
        assert_eq!(s.option(0).sort, sort(0));
        assert!(s.fits(3));
        s.remove_value(0);
        assert_eq!(s.option(0).sort, PivotSort::Ascending);
    }
}
