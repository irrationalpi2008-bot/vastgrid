//! What of a pivot table's parts vastgrid understands: the table and cache definitions read into
//! a [`PivotSpec`]. A pivot that uses anything else (calculated fields and items, label and
//! value filters, collapsed or renamed items, several subtotals per field, ...) has no spec: it
//! is kept as it is, and neither changed nor refreshed, since a refresh would lose what is not
//! understood.
use crate::datefmt::iso8601_to_serial;
use crate::keep::Rect;
use crate::opc::{attr, truthy};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::sync::Arc;
use vg_core::{
    item_cmp, item_text, DateSystem, ErrorKind, PivotAgg, PivotBase, PivotDateUnit,
    PivotFieldOptions, PivotFilter, PivotForm, PivotGroup, PivotGroupBy, PivotShow, PivotSort,
    PivotSpec, PivotValue, StyleSheet, Value,
};

/// `baseItem` of "(previous)" and "(next)".
pub(crate) const BASE_PREVIOUS: u32 = 1_048_828;
pub(crate) const BASE_NEXT: u32 = 1_048_829;
/// The field number of "the values" in a reference (-2 as an unsigned number).
pub(crate) const VALUES_FIELD: u32 = 4_294_967_294;

/// The workbook's number formats and date system.
pub(crate) struct Formats<'a> {
    pub styles: &'a StyleSheet,
    pub date: DateSystem,
}

impl Formats<'_> {
    fn code(&self, id: u32) -> Option<String> {
        match self.styles.custom_code(id) {
            Some(c) => Some(c.to_string()),
            None => vg_numfmt::Format::builtin(id).map(str::to_string),
        }
    }
}

/// One `<item>` of a `<pivotField>` (the subtotal items are not kept).
struct FieldItem {
    /// Its number in the cache's list of items.
    x: Option<u32>,
    hidden: bool,
}

/// One `<pivotField>`.
struct Field {
    items: Vec<FieldItem>,
    compact: bool,
    outline: bool,
    subtotal: bool,
    subtotal_top: bool,
    /// `sortType`: descending?
    sorted: Option<bool>,
    /// The value field it is sorted by.
    sort_value: Option<usize>,
    /// It uses something not understood that matters on the rows, columns or filters.
    odd: bool,
}

/// One `<dataField>`.
struct Data {
    field: u32,
    name: Option<String>,
    agg: Option<String>,
    show: Option<String>,
    /// `x14:dataField pivotShowAs`.
    show14: Option<String>,
    base_field: i64,
    base_item: u32,
    fmt: Option<u32>,
}

/// What of a table definition the model needs.
#[derive(Default)]
pub(crate) struct TableDef {
    pub name: String,
    pub location: Option<Rect>,
    pub row_page_count: u32,
    rows: Vec<i64>,
    cols: Vec<i64>,
    data: Vec<Data>,
    pages: Vec<(u32, Option<u32>)>,
    fields: Vec<Field>,
    hide_row_totals: bool,
    hide_col_totals: bool,
    values_caption: Option<String>,
    /// The PivotTable style, when it is not one of Excel's own.
    pub custom_style: Option<String>,
    /// It uses something not understood.
    odd: bool,
}

/// An attribute whose value is `default` when missing.
fn flag(e: &BytesStart<'_>, key: &[u8], default: bool) -> bool {
    match attr(e, key) {
        None => default,
        v => truthy(v),
    }
}

/// Whether any of the (off by default) flags is on.
fn any(e: &BytesStart<'_>, keys: &[&[u8]]) -> bool {
    keys.iter().any(|k| flag(e, k, false))
}

/// Attributes of `<pivotField>` that ask for a particular summary as subtotal.
const OWN_SUBTOTALS: [&[u8]; 11] = [
    b"sumSubtotal",
    b"countASubtotal",
    b"avgSubtotal",
    b"maxSubtotal",
    b"minSubtotal",
    b"productSubtotal",
    b"countSubtotal",
    b"stdDevSubtotal",
    b"stdDevPSubtotal",
    b"varSubtotal",
    b"varPSubtotal",
];

pub(crate) fn parse_table(xml: &[u8]) -> Option<TableDef> {
    let mut r = Reader::from_reader(xml);
    let mut t = TableDef::default();
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut root = false;
    // Inside `<autoSortScope>`: its references seen, all understood so far.
    let mut references = 0;
    loop {
        let ev = r.read_event().ok()?;
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(_) => {
                stack.pop();
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        let name = e.local_name().as_ref().to_vec();
        let parent = stack.last().map(Vec::as_slice).unwrap_or(b"");
        let in_scope = stack.iter().any(|s| s == b"autoSortScope");
        match name.as_slice() {
            b"pivotTableDefinition" if !root => {
                root = true;
                t.name = attr(e, b"name").unwrap_or_default();
                t.hide_row_totals = !flag(e, b"rowGrandTotals", true);
                t.hide_col_totals = !flag(e, b"colGrandTotals", true);
                t.values_caption = attr(e, b"dataCaption").filter(|c| c != "Values");
                t.odd = any(
                    e,
                    &[
                        b"mergeItem",
                        b"showError",
                        b"gridDropZones",
                        b"pageOverThenDown",
                        b"subtotalHiddenItems",
                    ],
                ) || !flag(e, b"showHeaders", true)
                    || !flag(e, b"showMissing", true)
                    || !flag(e, b"showItems", true)
                    || [
                        &b"missingCaption"[..],
                        b"errorCaption",
                        b"grandTotalCaption",
                        b"rowHeaderCaption",
                        b"colHeaderCaption",
                    ]
                    .iter()
                    .any(|k| attr(e, k).is_some_and(|v| !v.is_empty()))
                    || attr(e, b"pageWrap").is_some_and(|v| v != "0");
            }
            b"location" => {
                t.location = crate::util::parse_rect(attr(e, b"ref")?.as_bytes());
                t.row_page_count = attr(e, b"rowPageCount")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                t.odd |= attr(e, b"colPageCount")
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|n| n > 1);
            }
            b"pivotField" if parent == b"pivotFields" => t.fields.push(Field {
                items: Vec::new(),
                compact: flag(e, b"compact", true),
                outline: flag(e, b"outline", true),
                subtotal: flag(e, b"defaultSubtotal", true),
                subtotal_top: flag(e, b"subtotalTop", true),
                sorted: match attr(e, b"sortType").as_deref() {
                    Some("ascending") => Some(false),
                    Some("descending") => Some(true),
                    _ => None,
                },
                sort_value: None,
                odd: any(
                    e,
                    &[
                        b"insertBlankRow",
                        b"includeNewItemsInFilter",
                        b"autoShow",
                        b"measureFilter",
                        b"hiddenLevel",
                    ],
                ) || any(e, &OWN_SUBTOTALS)
                    || flag(e, b"showAll", true)
                    || attr(e, b"subtotalCaption").is_some()
                    || attr(e, b"name").is_some(),
            }),
            b"item" if parent == b"items" => {
                if let Some(f) = t.fields.last_mut() {
                    match attr(e, b"t").as_deref() {
                        None | Some("data") => f.items.push(FieldItem {
                            x: attr(e, b"x").and_then(|v| v.parse().ok()),
                            hidden: flag(e, b"h", false),
                        }),
                        Some("default") => {}
                        Some(_) => f.odd = true,
                    }
                    f.odd |=
                        !flag(e, b"sd", true) || flag(e, b"f", false) || attr(e, b"n").is_some();
                }
            }
            b"autoSortScope" => references = 0,
            b"reference" if in_scope => {
                references += 1;
                let values = attr(e, b"field").is_some_and(|f| f == VALUES_FIELD.to_string());
                if !values || references > 1 {
                    if let Some(f) = t.fields.last_mut() {
                        f.odd = true;
                    }
                }
            }
            b"x" if in_scope => {
                if let Some(f) = t.fields.last_mut() {
                    let v = attr(e, b"v").map_or(Some(0), |v| v.parse().ok());
                    f.odd |= f.sort_value.is_some() || v.is_none();
                    f.sort_value = v;
                }
            }
            b"field" if parent == b"rowFields" || parent == b"colFields" => {
                let x: i64 = attr(e, b"x")?.parse().ok()?;
                if parent == b"rowFields" {
                    t.rows.push(x);
                } else {
                    t.cols.push(x);
                }
            }
            b"dataField" if parent == b"dataFields" => t.data.push(Data {
                field: attr(e, b"fld")?.parse().ok()?,
                name: attr(e, b"name"),
                agg: attr(e, b"subtotal"),
                show: attr(e, b"showDataAs").filter(|v| v != "normal"),
                show14: None,
                base_field: attr(e, b"baseField")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(-1),
                base_item: attr(e, b"baseItem")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1_048_832),
                fmt: attr(e, b"numFmtId").and_then(|v| v.parse().ok()),
            }),
            // The extension of a data field (Excel 2010's additions to Show Values As).
            b"dataField" => {
                if let Some(d) = t.data.last_mut() {
                    d.show14 = attr(e, b"pivotShowAs");
                }
            }
            // The extension of a pivot field: labels repeated on every line.
            b"pivotField" => {
                if let Some(f) = t.fields.last_mut() {
                    f.odd |= flag(e, b"fillDownLabels", false);
                }
            }
            b"pageField" => t.pages.push((
                attr(e, b"fld")?.parse().ok()?,
                attr(e, b"item").and_then(|v| v.parse().ok()),
            )),
            b"pivotTableStyleInfo" => {
                t.custom_style = attr(e, b"name").filter(|n| !is_builtin_style(n));
            }
            b"filters"
            | b"calculatedMembers"
            | b"conditionalFormats"
            | b"pivotHierarchies"
            | b"rowHierarchiesUsage"
            | b"colHierarchiesUsage" => t.odd = true,
            _ => {}
        }
        if !empty {
            stack.push(name);
        }
    }
    root.then_some(t)
}

/// Whether `name` is one of the styles every Excel has (`PivotStyleLight16`).
fn is_builtin_style(name: &str) -> bool {
    ["Light", "Medium", "Dark"].iter().any(|k| {
        name.strip_prefix("PivotStyle")
            .and_then(|n| n.strip_prefix(k))
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| (1..=28).contains(&n))
    })
}

impl TableDef {
    /// The items of field `id`, in the field's order (`None`: not known).
    pub fn item_values(&self, c: &CacheDef, id: u32) -> Vec<Option<Value>> {
        let (Some(f), Some(list)) = (self.fields.get(id as usize), cache_items(c, id as usize))
        else {
            return Vec::new();
        };
        f.items
            .iter()
            .map(|i| list.get(i.x? as usize).cloned())
            .collect()
    }
}

/// `<fieldGroup>` with its `<rangePr>`.
#[derive(Default)]
struct Grouping {
    base: Option<u32>,
    /// `None`: something not understood (hours, items grouped by hand, ...).
    by: Option<PivotGroupBy>,
    start: Option<f64>,
    end: Option<f64>,
    items: Vec<Value>,
}

/// One `<cacheField>`.
#[derive(Default)]
struct CacheField {
    name: String,
    shared: Vec<Value>,
    group: Option<Grouping>,
    /// A column of the source (not made by grouping or a formula).
    source: bool,
    formula: bool,
}

/// What of a cache definition the model needs.
#[derive(Default)]
pub(crate) struct CacheDef {
    pub kind: Option<String>,
    /// `worksheet` source: `ref`, `sheet`, `name`, external `r:id`.
    pub src_ref: Option<String>,
    pub src_sheet: Option<String>,
    pub src_name: Option<String>,
    pub src_external: bool,
    pub records_rid: Option<String>,
    fields: Vec<CacheField>,
    odd: bool,
}

impl CacheDef {
    /// The names of the source's columns.
    pub fn source_names(&self) -> Vec<String> {
        self.fields
            .iter()
            .filter(|f| f.source)
            .map(|f| f.name.clone())
            .collect()
    }
}

fn parse_group(e: &BytesStart<'_>, date: DateSystem, g: &mut Grouping) {
    let num = |k: &[u8]| {
        let x = attr(e, k).and_then(|v| v.parse::<f64>().ok());
        x.filter(|x| x.is_finite())
    };
    let day = |k: &[u8]| attr(e, k).and_then(|v| iso8601_to_serial(&v, date));
    let interval = num(b"groupInterval").unwrap_or(1.0);
    let unit = attr(e, b"groupBy").unwrap_or_else(|| "range".into());
    let is_date = unit != "range";
    g.by = if is_date {
        PivotDateUnit::from_xlsx(&unit)
            .filter(|_| interval == 1.0)
            .map(PivotGroupBy::Date)
    } else {
        (interval > 0.0 && attr(e, b"startDate").is_none())
            .then_some(PivotGroupBy::Number(interval))
    };
    let (start, end) = if is_date {
        (day(b"startDate"), day(b"endDate"))
    } else {
        (num(b"startNum"), num(b"endNum"))
    };
    if !flag(e, b"autoStart", true) {
        g.start = start;
        g.by = g.by.filter(|_| start.is_some());
    }
    if !flag(e, b"autoEnd", true) {
        g.end = end;
        g.by = g.by.filter(|_| end.is_some());
    }
}

pub(crate) fn parse_cache(xml: &[u8], date: DateSystem) -> Option<CacheDef> {
    let mut r = Reader::from_reader(xml);
    let mut c = CacheDef::default();
    let mut root = false;
    // The list being read: 0 none, 1 the field's shared items, 2 its groups.
    let mut list = 0;
    loop {
        let ev = r.read_event().ok()?;
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(e) => {
                if matches!(e.local_name().as_ref(), b"sharedItems" | b"groupItems") {
                    list = 0;
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match e.local_name().as_ref() {
            b"pivotCacheDefinition" if !root => {
                root = true;
                c.records_rid = e
                    .attributes()
                    .with_checks(false)
                    .flatten()
                    .find(|a| a.key.local_name().as_ref() == b"id" && a.key.prefix().is_some())
                    .map(|a| String::from_utf8_lossy(&a.value).into_owned());
            }
            b"cacheSource" => c.kind = attr(e, b"type"),
            b"worksheetSource" => {
                c.src_ref = attr(e, b"ref");
                c.src_sheet = attr(e, b"sheet");
                c.src_name = attr(e, b"name");
                c.src_external = attr(e, b"id").is_some();
            }
            b"calculatedItems" | b"calculatedMembers" => c.odd = true,
            b"cacheField" => c.fields.push(CacheField {
                name: attr(e, b"name").unwrap_or_default(),
                source: flag(e, b"databaseField", true),
                formula: attr(e, b"formula").is_some(),
                ..Default::default()
            }),
            b"fieldGroup" => {
                if let Some(f) = c.fields.last_mut() {
                    f.group = Some(Grouping {
                        base: attr(e, b"base").and_then(|v| v.parse().ok()),
                        ..Default::default()
                    });
                }
            }
            b"rangePr" => {
                if let Some(g) = c.fields.last_mut().and_then(|f| f.group.as_mut()) {
                    parse_group(e, date, g);
                }
            }
            b"sharedItems" => list = u8::from(!empty),
            b"groupItems" => list = if empty { 0 } else { 2 },
            k if list > 0 => {
                let text = || Value::Text(Arc::from(attr(e, b"v").unwrap_or_default()));
                let v = match k {
                    b"s" => text(),
                    b"e" => attr(e, b"v")
                        .and_then(|v| ErrorKind::parse(&v))
                        .map_or_else(text, Value::Error),
                    b"n" => Value::Number(attr(e, b"v")?.parse().ok()?),
                    b"b" => Value::Bool(truthy(attr(e, b"v"))),
                    b"m" => Value::Empty,
                    b"d" => attr(e, b"v")
                        .and_then(|v| iso8601_to_serial(&v, date))
                        .map_or_else(text, Value::Number),
                    _ => continue,
                };
                if let Some(f) = c.fields.last_mut() {
                    match (list, &mut f.group) {
                        (2, Some(g)) => g.items.push(v),
                        _ => f.shared.push(v),
                    }
                }
            }
            _ => {}
        }
    }
    root.then_some(c)
}

/// The grouped fields. `None` when a field is calculated or grouped in a way not understood.
fn groups_of(c: &CacheDef) -> Option<Vec<PivotGroup>> {
    let n = c.fields.iter().filter(|f| f.source).count();
    let mut out = Vec::new();
    for (i, f) in c.fields.iter().enumerate() {
        // Fields made by grouping follow the source's columns.
        if f.formula || f.source != (i < n) {
            return None;
        }
        let Some(g) = &f.group else {
            if !f.source {
                return None;
            }
            continue;
        };
        let by = g.by?;
        // Groups are labelled in English: those of another language would change.
        let english = match by {
            PivotGroupBy::Date(PivotDateUnit::Months) => "Jan",
            PivotGroupBy::Date(PivotDateUnit::Quarters) => "Qtr1",
            PivotGroupBy::Date(PivotDateUnit::Days) => "1-Jan",
            _ => "",
        };
        if !english.is_empty() && g.items.get(1).map(item_text).as_deref() != Some(english) {
            return None;
        }
        out.push(PivotGroup {
            id: i as u32,
            field: g.base?,
            by,
            start: g.start,
            end: g.end,
            name: if f.source {
                String::new()
            } else {
                f.name.clone()
            },
        });
    }
    Some(out)
}

/// The cache's list of items of field `i`.
fn cache_items(c: &CacheDef, i: usize) -> Option<&[Value]> {
    let f = c.fields.get(i)?;
    Some(match &f.group {
        Some(g) => &g.items,
        None => &f.shared,
    })
}

fn sort_of(f: &Field, list: &[Value], grouped: bool) -> Option<PivotSort> {
    if let Some(value) = f.sort_value {
        return Some(PivotSort::Value {
            value,
            descending: f.sorted?,
        });
    }
    if let Some(desc) = f.sorted {
        return Some(if desc {
            PivotSort::Descending
        } else {
            PivotSort::Ascending
        });
    }
    // Placed by hand, unless the items are in order anyway.
    let xs: Vec<u32> = f.items.iter().map(|i| i.x).collect::<Option<_>>()?;
    let items: Vec<&Value> = xs
        .iter()
        .map(|&x| list.get(x as usize))
        .collect::<Option<_>>()?;
    let in_order = if grouped {
        xs.is_sorted()
    } else {
        items.is_sorted_by(|a, b| item_cmp(a, b).is_le())
    };
    Some(if in_order {
        PivotSort::Ascending
    } else {
        PivotSort::Manual(items.into_iter().map(item_text).collect())
    })
}

fn show_of(d: &Data, t: &TableDef, c: &CacheDef) -> Option<PivotShow> {
    let base = || -> Option<u32> {
        let f = u32::try_from(d.base_field).ok()?;
        ((f as usize) < c.fields.len()).then_some(f)
    };
    if let Some(s) = &d.show14 {
        return match s.as_str() {
            "rankAscending" | "rankDescending" => Some(PivotShow::Rank {
                field: base()?,
                descending: s == "rankDescending",
            }),
            _ => None,
        };
    }
    Some(match d.show.as_deref() {
        None => PivotShow::Normal,
        Some("percentOfTotal") => PivotShow::PercentOfGrand,
        Some("percentOfRow") => PivotShow::PercentOfRow,
        Some("percentOfCol") => PivotShow::PercentOfCol,
        Some("runTotal") => PivotShow::RunningTotal { field: base()? },
        Some("difference") => {
            let field = base()?;
            let base = match d.base_item {
                BASE_PREVIOUS => PivotBase::Previous,
                BASE_NEXT => PivotBase::Next,
                k => {
                    // Whether it counts the field's items or the cache's is not documented:
                    // only where both are the same.
                    let item = t.fields.get(field as usize)?.items.get(k as usize)?;
                    if item.x != Some(k) {
                        return None;
                    }
                    PivotBase::Item(item_text(cache_items(c, field as usize)?.get(k as usize)?))
                }
            };
            PivotShow::Difference { field, base }
        }
        Some(_) => return None,
    })
}

/// The layout of a file's pivot, when every part of it is understood.
pub(crate) fn spec_of(t: &TableDef, c: &CacheDef, formats: &Formats<'_>) -> Option<PivotSpec> {
    if t.odd || c.odd || t.fields.len() != c.fields.len() {
        return None;
    }
    let names = c.source_names();
    let groups = groups_of(c)?;
    let axis = |xs: &[i64]| -> Option<Vec<u32>> {
        xs.iter()
            .filter(|&&x| x != -2)
            .map(|&x| {
                u32::try_from(x)
                    .ok()
                    .filter(|&x| (x as usize) < c.fields.len())
            })
            .collect()
    };
    // Several value fields side by side, innermost on the columns.
    if t.data.len() > 1 && (t.rows.contains(&-2) || t.cols.last() != Some(&-2)) {
        return None;
    }
    let mut spec = PivotSpec {
        rows: axis(&t.rows)?,
        cols: axis(&t.cols)?,
        groups,
        hide_row_totals: t.hide_row_totals,
        hide_col_totals: t.hide_col_totals,
        values_caption: t.values_caption.clone(),
        ..Default::default()
    };
    // The form: of the row fields (of the column fields when there are none).
    let form = |f: u32| {
        let f = &t.fields[f as usize];
        match (f.outline, f.compact) {
            (false, _) => PivotForm::Tabular,
            (true, false) => PivotForm::Outline,
            (true, true) => PivotForm::Compact,
        }
    };
    let main = if spec.rows.is_empty() {
        &spec.cols
    } else {
        &spec.rows
    };
    if let Some(&first) = main.first() {
        spec.form = form(first);
        if main.iter().any(|&f| form(f) != spec.form) {
            return None;
        }
    }
    if spec.form != PivotForm::Tabular {
        let mut outer = spec
            .rows
            .iter()
            .take(spec.rows.len().saturating_sub(1))
            .map(|&f| &t.fields[f as usize])
            .filter(|f| f.subtotal)
            .map(|f| !f.subtotal_top);
        if let Some(below) = outer.next() {
            spec.subtotals_below = below;
            if outer.any(|b| b != below) {
                return None;
            }
        }
    }
    for &id in spec.rows.clone().iter().chain(&spec.cols.clone()) {
        let f = &t.fields[id as usize];
        if f.odd || f.items.iter().any(|i| i.hidden) {
            return None;
        }
        let grouped = spec.group(id).is_some();
        spec.set_option(PivotFieldOptions {
            field: id,
            subtotal: f.subtotal,
            sort: sort_of(f, cache_items(c, id as usize)?, grouped)?,
        });
    }
    for d in &t.data {
        let mut v = PivotValue::new(
            d.field,
            match &d.agg {
                None => PivotAgg::Sum,
                Some(s) => PivotAgg::from_xlsx(s)?,
            },
        );
        v.show = show_of(d, t, c)?;
        v.num_fmt = match d.fmt {
            None | Some(0) => None,
            Some(id) => Some(formats.code(id)?),
        };
        if v.show.is_percent() && v.num_fmt.as_deref() == Some("0.00%") {
            v.num_fmt = None;
        }
        spec.values.push(v);
        let usual = spec.captions(&names).pop();
        if let (Some(v), Some(name)) = (spec.values.last_mut(), &d.name) {
            if usual.as_ref() != Some(name) {
                v.name = Some(name.clone());
            }
        }
    }
    for (fld, item) in &t.pages {
        let f = t.fields.get(*fld as usize)?;
        if f.odd {
            return None;
        }
        let list = cache_items(c, *fld as usize)?;
        let text = |i: &FieldItem| -> Option<String> { list.get(i.x? as usize).map(item_text) };
        let hidden: Vec<String> = match item {
            Some(i) => {
                let keep = f.items.get(*i as usize).and_then(text)?;
                f.items
                    .iter()
                    .filter_map(text)
                    .filter(|s| *s != keep)
                    .collect()
            }
            None => f
                .items
                .iter()
                .filter(|i| i.hidden)
                .filter_map(text)
                .collect(),
        };
        spec.filters.push(PivotFilter {
            field: *fld,
            hidden,
        });
    }
    spec.fits(names.len() as u32).then_some(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pivot as Excel writes one (compact form, two row fields, values on the columns).
    const TABLE: &str = r#"<pivotTableDefinition name="P" cacheId="1" dataCaption="Values" indent="0" outline="1" outlineData="1"><location ref="A3:C9" firstHeaderRow="0" firstDataRow="1" firstDataCol="1"/><pivotFields count="5"><pivotField axis="axisRow" showAll="0"><items count="3"><item x="0"/><item x="1"/><item t="default"/></items></pivotField><pivotField numFmtId="14" showAll="0"><items count="15"><item x="0"/><item x="1"/><item t="default"/></items></pivotField><pivotField dataField="1" showAll="0"/><pivotField axis="axisRow" showAll="0" sortType="descending"><items count="3"><item x="1"/><item x="0"/><item t="default"/></items><autoSortScope><pivotArea dataOnly="0" outline="0" fieldPosition="0"><references count="1"><reference field="4294967294" count="1" selected="0"><x v="1"/></reference></references></pivotArea></autoSortScope></pivotField></pivotFields><rowFields count="2"><field x="3"/><field x="0"/></rowFields><rowItems count="1"><i t="grand"><x/></i></rowItems><colFields count="1"><field x="-2"/></colFields><colItems count="2"><i><x/></i><i i="1"><x v="1"/></i></colItems><dataFields count="2"><dataField name="Sum of Qty" fld="2" baseField="0" baseItem="0" numFmtId="4"/><dataField name="Change" fld="2" subtotal="stdDevp" showDataAs="difference" baseField="0" baseItem="1"/></dataFields></pivotTableDefinition>"#;
    const CACHE: &str = r#"<pivotCacheDefinition><cacheSource type="worksheet"><worksheetSource ref="A1:C9" sheet="Data"/></cacheSource><cacheFields count="4"><cacheField name="City" numFmtId="0"><sharedItems count="2"><s v="Lima"/><s v="Oslo"/></sharedItems></cacheField><cacheField name="Date" numFmtId="14"><sharedItems containsDate="1" count="1"><d v="2024-01-15T00:00:00"/></sharedItems><fieldGroup par="3" base="1"><rangePr groupBy="months" startDate="2024-01-15T00:00:00" endDate="2025-01-01T00:00:00"/><groupItems count="14"><s v="&lt;1/15/2024"/><s v="Jan"/></groupItems></fieldGroup></cacheField><cacheField name="Qty" numFmtId="0"><sharedItems containsNumber="1"/></cacheField><cacheField name="Years" numFmtId="0" databaseField="0"><fieldGroup base="1"><rangePr groupBy="years" startDate="2024-01-15T00:00:00" endDate="2025-01-01T00:00:00"/><groupItems count="3"><s v="&lt;1/15/2024"/><s v="2024"/><s v="&gt;1/1/2025"/></groupItems></fieldGroup></cacheField></cacheFields></pivotCacheDefinition>"#;

    fn read(table: &str, cache: &str) -> Option<PivotSpec> {
        let styles = StyleSheet::default();
        let formats = Formats {
            styles: &styles,
            date: DateSystem::Y1900,
        };
        let t = parse_table(table.as_bytes()).expect("a table");
        let c = parse_cache(cache.as_bytes(), DateSystem::Y1900).expect("a cache");
        spec_of(&t, &c, &formats)
    }

    #[test]
    fn an_excel_like_pivot_is_understood() {
        let s = read(TABLE, CACHE).expect("understood");
        assert_eq!((s.rows.clone(), s.cols.clone()), (vec![3, 0], vec![]));
        assert_eq!(s.form, PivotForm::Compact);
        assert_eq!(s.groups.len(), 2);
        assert_eq!(
            s.group(3).map(|g| (g.field, &g.name[..])),
            Some((1, "Years"))
        );
        assert_eq!(
            s.option(3).sort,
            PivotSort::Value {
                value: 1,
                descending: true
            }
        );
        assert!(s.option(0).subtotal);
        assert_eq!(s.values[0].name, None);
        assert_eq!(s.values[0].num_fmt.as_deref(), Some("#,##0.00"));
        assert_eq!(s.values[1].name.as_deref(), Some("Change"));
        assert_eq!(
            s.values[1].show,
            PivotShow::Difference {
                field: 0,
                base: PivotBase::Item("Oslo".into())
            }
        );
        // Items in another order than theirs were placed by hand.
        let t = TABLE.replace(
            r#"<item x="0"/><item x="1"/><item t="default"/></items></pivotField><pivotField numFmtId"#,
            r#"<item x="1"/><item x="0"/><item t="default"/></items></pivotField><pivotField numFmtId"#,
        );
        let t = t.replace(
            r#"baseField="0" baseItem="1""#,
            r#"baseField="0" baseItem="1048828""#,
        );
        assert_eq!(
            read(&t, CACHE).expect("understood").option(0).sort,
            PivotSort::Manual(vec!["Oslo".into(), "Lima".into()])
        );
    }

    /// Anything a refresh would lose or get wrong leaves the pivot as it is.
    #[test]
    fn unsupported_features_have_no_spec() {
        let table = |from: &str, to: &str| {
            assert!(TABLE.contains(from), "{from}");
            (TABLE.replacen(from, to, 1), CACHE.to_string())
        };
        let cache = |from: &str, to: &str| {
            assert!(CACHE.contains(from), "{from}");
            (TABLE.to_string(), CACHE.replacen(from, to, 1))
        };
        let row = r#"<pivotField axis="axisRow""#;
        for (t, c) in [
            table(r#"<item x="1"/>"#, r#"<item h="1" x="1"/>"#),
            table(r#"<item x="1"/>"#, r#"<item sd="0" x="1"/>"#),
            table(r#"<item x="1"/>"#, r#"<item n="Capital" x="1"/>"#),
            table(r#"<item t="default"/>"#, r#"<item t="sum"/>"#),
            table(row, &format!(r#"{row} insertBlankRow="1""#)),
            table(row, &format!(r#"{row} avgSubtotal="1""#)),
            table(row, &format!(r#"{row} name="Town""#)),
            table(row, &format!(r#"{row} autoShow="1""#)),
            table(row, &format!(r#"{row} outline="0""#)),
            table(r#"axis="axisRow" showAll="0""#, r#"axis="axisRow""#),
            table("dataCaption", r#"rowHeaderCaption="Where" dataCaption"#),
            table("dataCaption", r#"showMissing="0" dataCaption"#),
            table("<rowFields", "<filters/><rowFields"),
            table(r#"showDataAs="difference""#, r#"showDataAs="index""#),
            table(r#"field="4294967294""#, r#"field="2""#),
            table(
                r#"<field x="0"/></rowFields>"#,
                r#"<field x="0"/><field x="-2"/></rowFields>"#,
            ),
            cache(
                r#"databaseField="0""#,
                r#"databaseField="0" formula="Qty*2""#,
            ),
            cache(r#"groupBy="months""#, r#"groupBy="hours""#),
            cache(r#"groupBy="months""#, r#"groupBy="days" groupInterval="7""#),
            cache(r#"<s v="Jan"/>"#, r#"<s v="Januar"/>"#),
            cache("<cacheFields", "<calculatedItems/><cacheFields"),
        ] {
            assert_eq!(read(&t, &c), None, "{t}\n{c}");
        }
    }
}
