//! The parts of a new pivot, from its model and layout ([`vg_core::PivotLayout`]): a cache
//! definition with the fields, the items of the fields on an axis and the groups of grouped
//! ones, marked `refreshOnLoad` (its records part is empty), and a table definition whose items
//! match the cells written into the sheet.
use crate::pivot::{a1, esc, fits, FormatIds, NS_MAIN, NS_R};
use crate::pivot_carry::PivotCarry;
use crate::pivot_spec::{BASE_NEXT, BASE_PREVIOUS, VALUES_FIELD};
use crate::util::push_number;
use vg_core::{
    item_text, DateSystem, Pivot, PivotAgg, PivotBase, PivotForm, PivotGroupBy, PivotItems,
    PivotLayout, PivotLine, PivotLineKind, PivotShow, PivotSort, PivotSource, PivotSpec, Value,
};

const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

/// `<sharedItems>` of a field with items.
fn shared_items(items: &[Value]) -> String {
    let (mut text, mut num, mut blank, mut other, mut int) = (false, false, false, false, true);
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for v in items {
        match v {
            Value::Text(_) => text = true,
            Value::Number(x) => {
                num = true;
                int &= x.fract() == 0.0;
                lo = lo.min(*x);
                hi = hi.max(*x);
            }
            Value::Empty => blank = true,
            _ => other = true,
        }
    }
    let mut a = String::new();
    if !text && !other {
        if !blank {
            a.push_str(" containsSemiMixedTypes=\"0\"");
        }
        a.push_str(" containsString=\"0\"");
    }
    if [text, num, other].iter().filter(|x| **x).count() > 1 {
        a.push_str(" containsMixedTypes=\"1\"");
    }
    if num {
        a.push_str(" containsNumber=\"1\"");
        if int {
            a.push_str(" containsInteger=\"1\"");
        }
        let mut b = Vec::new();
        push_number(&mut b, lo);
        a.push_str(&format!(" minValue=\"{}\"", String::from_utf8_lossy(&b)));
        b.clear();
        push_number(&mut b, hi);
        a.push_str(&format!(" maxValue=\"{}\"", String::from_utf8_lossy(&b)));
    }
    if blank {
        a.push_str(" containsBlank=\"1\"");
    }
    let mut s = format!("<sharedItems{a} count=\"{}\">", items.len());
    for v in items {
        match v {
            Value::Text(t) => s.push_str(&format!("<s v=\"{}\"/>", esc(t))),
            Value::Number(x) => {
                let mut b = Vec::new();
                push_number(&mut b, *x);
                s.push_str(&format!("<n v=\"{}\"/>", String::from_utf8_lossy(&b)));
            }
            Value::Bool(b) => s.push_str(&format!("<b v=\"{}\"/>", u8::from(*b))),
            Value::Error(e) => s.push_str(&format!("<e v=\"{}\"/>", esc(e.as_str()))),
            Value::Empty | Value::Array(_) => s.push_str("<m/>"),
        }
    }
    s.push_str("</sharedItems>");
    s
}

/// A date as an XLSX `dateTime`.
fn iso(serial: f64, date: DateSystem) -> Option<String> {
    let (c, t) = vg_datetime::serial_to_civil(serial, date)?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        c.y, c.m, c.d, t.h, t.mi, t.s
    ))
}

fn num(x: f64) -> String {
    let mut b = Vec::new();
    push_number(&mut b, x);
    String::from_utf8_lossy(&b).into_owned()
}

/// The contents of the cache field of a grouped field: what its column holds (for the field
/// that is a source column) and its groups.
fn grouped_field(
    spec: &PivotSpec,
    id: u32,
    items: &PivotItems,
    date: DateSystem,
) -> Option<String> {
    let g = spec.group(id)?;
    let r = items.group?;
    let mut s = String::new();
    let (range, holds) = match g.by {
        PivotGroupBy::Date(unit) => (
            format!(
                " groupBy=\"{}\" startDate=\"{}\" endDate=\"{}\"",
                unit.xlsx(),
                iso(r.start, date)?,
                iso(r.end, date)?
            ),
            format!(
                " containsNonDate=\"0\" containsDate=\"1\" containsString=\"0\" minDate=\"{}\" maxDate=\"{}\"",
                iso(r.min, date)?,
                iso(r.max, date)?
            ),
        ),
        PivotGroupBy::Number(w) => (
            format!(
                " startNum=\"{}\" endNum=\"{}\" groupInterval=\"{}\"",
                num(r.start),
                num(r.end),
                num(w)
            ),
            format!(
                " containsString=\"0\" containsNumber=\"1\"{} minValue=\"{}\" maxValue=\"{}\"",
                if r.integers { " containsInteger=\"1\"" } else { "" },
                num(r.min),
                num(r.max)
            ),
        ),
    };
    if id == g.field {
        let blank = if r.blanks {
            " containsBlank=\"1\""
        } else {
            " containsSemiMixedTypes=\"0\""
        };
        s.push_str(&format!("<sharedItems{blank}{holds}/>"));
    }
    // The fields made for the coarser units follow the source's columns.
    let last = spec
        .groups
        .iter()
        .filter(|x| x.field == g.field && x.id != g.field)
        .map(|x| x.id)
        .max();
    let par = match last {
        Some(p) if id == g.field => format!(" par=\"{p}\""),
        _ => String::new(),
    };
    s.push_str(&format!("<fieldGroup{par} base=\"{}\"><rangePr", g.field));
    if g.start.is_some() {
        s.push_str(" autoStart=\"0\"");
    }
    if g.end.is_some() {
        s.push_str(" autoEnd=\"0\"");
    }
    s.push_str(&format!(
        "{range}/><groupItems count=\"{}\">",
        items.items.len()
    ));
    let mut list: Vec<(u32, &Value)> = (0..items.items.len())
        .map(|k| (items.shared_index(k), &items.items[k]))
        .collect();
    list.sort_by_key(|x| x.0);
    for (_, v) in list {
        match v {
            Value::Empty => s.push_str("<m/>"),
            v => s.push_str(&format!("<s v=\"{}\"/>", esc(&item_text(v)))),
        }
    }
    s.push_str("</groupItems></fieldGroup>");
    Some(s)
}

/// The number of fields the pivot has: the source's columns and those made by grouping.
fn field_count(model: &Pivot, spec: &PivotSpec) -> usize {
    model.fields.len() + spec.groups.iter().filter(|g| g.id != g.field).count()
}

/// The cache definition of a new pivot (no records; refreshed when the file is opened).
pub(crate) fn new_cache(
    model: &Pivot,
    layout: &PivotLayout,
    carry: Option<&PivotCarry>,
    ids: &FormatIds<'_>,
) -> Option<String> {
    let date = ids.date;
    let carry = carry.filter(|c| c.read);
    let spec = model.spec.as_ref()?;
    let source = match &model.source {
        PivotSource::Range(r) if !fits(&r.range) => return None,
        PivotSource::Range(r) => format!(
            "<worksheetSource ref=\"{}\" sheet=\"{}\"/>",
            a1(&r.range),
            esc(&r.sheet)
        ),
        PivotSource::Named(n) => format!("<worksheetSource name=\"{}\"/>", esc(n)),
    };
    let n = field_count(model, spec);
    let mut fields = String::new();
    for i in 0..n as u32 {
        let group = spec.group(i);
        let items = match layout.items_of(i) {
            Some(it) if group.is_some() => grouped_field(spec, i, it, date)?,
            Some(it) => shared_items(&it.items),
            None if group.is_some() => return None,
            None => "<sharedItems/>".to_string(),
        };
        let fmt = match group.map(|g| g.by) {
            Some(PivotGroupBy::Date(_)) if (i as usize) < model.fields.len() => 14,
            _ => 0,
        };
        let kept = carry.and_then(|c| c.cache_fields.get(i as usize));
        let fmt = match kept.and_then(|k| k.num_fmt.as_deref()) {
            Some(code) => (ids.id)(code),
            None => fmt,
        };
        let attrs = kept.map_or("", |k| &k.attrs);
        let made = if (i as usize) < model.fields.len() {
            ""
        } else {
            " databaseField=\"0\""
        };
        fields.push_str(&format!(
            "<cacheField name=\"{}\" numFmtId=\"{fmt}\"{made}{attrs}>{items}</cacheField>",
            esc(spec.field_name(i, &model.fields))
        ));
    }
    let options = match carry {
        Some(c) => c.cache.as_str(),
        None => " createdVersion=\"6\" refreshedVersion=\"6\" minRefreshableVersion=\"3\"",
    };
    let records = if carry.is_some_and(|c| c.no_records) {
        " saveData=\"0\""
    } else {
        " r:id=\"rId1\" recordCount=\"0\""
    };
    Some(format!(
        "{XML_DECL}<pivotCacheDefinition xmlns=\"{NS_MAIN}\" xmlns:r=\"{NS_R}\" refreshOnLoad=\"1\"{records}{options}><cacheSource type=\"worksheet\">{source}</cacheSource><cacheFields count=\"{n}\">{fields}</cacheFields></pivotCacheDefinition>"
    ))
}

/// `<i>` elements of the row lines or column entries, each written `values` times (once per
/// value field, whose number is then the innermost item, when there are several): `r` repeats
/// the leading items of the previous one. Returns their number.
fn item_lines(lines: &[PivotLine], values: usize, out: &mut String) -> usize {
    let mut before: Vec<u32> = Vec::new();
    for l in lines {
        for k in 0..values {
            let mut t = l.items.clone();
            // The grand total has one item, which stands for none.
            if (values > 1 && l.kind != PivotLineKind::Subtotal) || t.is_empty() {
                t.push(k as u32);
            }
            let r = match l.kind {
                PivotLineKind::Grand => 0,
                _ => before.iter().zip(&t).take_while(|(a, b)| a == b).count(),
            };
            let r = r.min(t.len().saturating_sub(1));
            out.push_str("<i");
            match l.kind {
                PivotLineKind::Items => {}
                PivotLineKind::Subtotal => out.push_str(" t=\"default\""),
                PivotLineKind::Grand => out.push_str(" t=\"grand\""),
            }
            if r > 0 {
                out.push_str(&format!(" r=\"{r}\""));
            }
            if k > 0 {
                out.push_str(&format!(" i=\"{k}\""));
            }
            out.push('>');
            for x in &t[r..] {
                if *x == 0 {
                    out.push_str("<x/>");
                } else {
                    out.push_str(&format!("<x v=\"{x}\"/>"));
                }
            }
            out.push_str("</i>");
            before = t;
        }
    }
    lines.len() * values
}

/// The attributes and contents of the `<pivotField>` of field `id`.
fn pivot_field(
    spec: &PivotSpec,
    layout: &PivotLayout,
    carry: Option<&PivotCarry>,
    fmt_id: &dyn Fn(&str) -> u32,
    id: u32,
    s: &mut String,
) {
    let (row, col) = (spec.rows.contains(&id), spec.cols.contains(&id));
    let page = spec.filters.iter().any(|f| f.field == id);
    let axis = match (row, col, page) {
        (true, ..) => Some("axisRow"),
        (_, true, _) => Some("axisCol"),
        (_, _, true) => Some("axisPage"),
        _ => None,
    };
    s.push_str("<pivotField");
    if let Some(a) = axis {
        s.push_str(&format!(" axis=\"{a}\""));
    }
    let kept = carry.and_then(|c| c.fields.get(id as usize));
    if let Some(k) = kept {
        s.push_str(&k.attrs);
        if let Some(code) = &k.num_fmt {
            s.push_str(&format!(" numFmtId=\"{}\"", fmt_id(code)));
        }
    }
    if spec.values.iter().any(|v| v.field == id) {
        s.push_str(" dataField=\"1\"");
    }
    let items = layout
        .items_of(id)
        .filter(|it| axis.is_some() && !it.items.is_empty());
    if items.is_some_and(|it| it.hidden.contains(&true)) {
        s.push_str(" multipleItemSelectionAllowed=\"1\"");
    }
    let opt = spec.option(id);
    // Off the rows and columns, the settings of the file wait for the field to be placed.
    let unplaced = kept.filter(|_| !row && !col);
    let subtotal = unplaced.map_or(opt.subtotal, |k| k.subtotal);
    let mut by_value = None;
    if let Some(k) = unplaced {
        s.push_str(&k.layout);
    } else {
        if spec.form != PivotForm::Compact {
            s.push_str(" compact=\"0\"");
        }
        if spec.form == PivotForm::Tabular {
            s.push_str(" outline=\"0\"");
        } else if spec.subtotals_below {
            s.push_str(" subtotalTop=\"0\"");
        }
        s.push_str(" showAll=\"0\"");
        if row || col {
            match opt.sort {
                PivotSort::Ascending => s.push_str(" sortType=\"ascending\""),
                PivotSort::Descending => s.push_str(" sortType=\"descending\""),
                PivotSort::Value { value, descending } => {
                    by_value = Some(value);
                    s.push_str(if descending {
                        " sortType=\"descending\""
                    } else {
                        " sortType=\"ascending\""
                    });
                }
                PivotSort::Manual(_) => {}
            }
        }
        if !subtotal {
            s.push_str(" defaultSubtotal=\"0\"");
        }
    }
    let Some(it) = items else {
        s.push_str("/>");
        return;
    };
    s.push_str(&format!(
        "><items count=\"{}\">",
        it.items.len() + usize::from(subtotal)
    ));
    for (k, h) in it.hidden.iter().enumerate() {
        let h = if *h { " h=\"1\"" } else { "" };
        s.push_str(&format!("<item{h} x=\"{}\"/>", it.shared_index(k)));
    }
    if subtotal {
        s.push_str("<item t=\"default\"/>");
    }
    s.push_str("</items>");
    if let Some(v) = by_value {
        s.push_str(&format!("<autoSortScope><pivotArea dataOnly=\"0\" outline=\"0\" fieldPosition=\"0\"><references count=\"1\"><reference field=\"{VALUES_FIELD}\" count=\"1\" selected=\"0\"><x v=\"{v}\"/></reference></references></pivotArea></autoSortScope>"));
    }
    s.push_str("</pivotField>");
}

/// The `<dataField>` of value field `v`, captioned `name`.
fn data_field(
    spec: &PivotSpec,
    layout: &PivotLayout,
    v: usize,
    name: &str,
    fmt_id: &dyn Fn(&str) -> u32,
    s: &mut String,
) {
    let val = &spec.values[v];
    s.push_str(&format!(
        "<dataField name=\"{}\" fld=\"{}\"",
        esc(name),
        val.field
    ));
    if val.agg != PivotAgg::Sum {
        s.push_str(&format!(" subtotal=\"{}\"", val.agg.xlsx()));
    }
    let mut base_item = 0;
    let mut ext = "";
    let show = match &val.show {
        PivotShow::Normal => "",
        PivotShow::PercentOfGrand => "percentOfTotal",
        PivotShow::PercentOfRow => "percentOfRow",
        PivotShow::PercentOfCol => "percentOfCol",
        PivotShow::RunningTotal { .. } => "runTotal",
        PivotShow::Difference { field, base } => {
            base_item = match base {
                PivotBase::Previous => BASE_PREVIOUS,
                PivotBase::Next => BASE_NEXT,
                PivotBase::Item(t) => {
                    let low = t.to_lowercase();
                    let it = layout.items_of(*field);
                    it.and_then(|it| {
                        it.items
                            .iter()
                            .position(|i| item_text(i).to_lowercase() == low)
                            .map(|k| it.shared_index(k))
                    })
                    // An item that is not there now: all #N/A.
                    .unwrap_or_else(|| it.map_or(0, |it| it.items.len() as u32))
                }
            };
            "difference"
        }
        PivotShow::Rank { descending, .. } => {
            ext = if *descending {
                "rankDescending"
            } else {
                "rankAscending"
            };
            ""
        }
    };
    if !show.is_empty() {
        s.push_str(&format!(" showDataAs=\"{show}\""));
    }
    s.push_str(&format!(
        " baseField=\"{}\" baseItem=\"{base_item}\"",
        val.show.base_field().unwrap_or(0)
    ));
    if let Some(code) = val.format() {
        s.push_str(&format!(" numFmtId=\"{}\"", fmt_id(code)));
    }
    if ext.is_empty() {
        s.push_str("/>");
    } else {
        // Ranks are an Excel 2010 addition.
        s.push_str(&format!("><extLst><ext uri=\"{{E15A36E0-9728-4e99-A89B-3F7291B0FE68}}\" xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\"><x14:dataField pivotShowAs=\"{ext}\"/></ext></extLst></dataField>"));
    }
}

/// The table definition of a new pivot (the layout of the cells written into the sheet).
/// `carry`: what it keeps of the definition it replaces. `fmt_id` gives the id of a number format code in the styles part.
pub(crate) fn new_table(
    model: &Pivot,
    layout: &PivotLayout,
    carry: Option<&PivotCarry>,
    cache_id: usize,
    fmt_id: &dyn Fn(&str) -> u32,
) -> Option<String> {
    let spec = model.spec.as_ref()?;
    let carry = carry.filter(|c| c.read);
    if !fits(&model.location) {
        return None;
    }
    let nv = spec.values.len();
    let nc = spec.cols.len();
    let mut s = String::with_capacity(4096);
    s.push_str(XML_DECL);
    let compact = if spec.form == PivotForm::Compact {
        ""
    } else {
        " compact=\"0\" compactData=\"0\""
    };
    let mut totals = String::new();
    if spec.hide_row_totals {
        totals.push_str(" rowGrandTotals=\"0\"");
    }
    if spec.hide_col_totals {
        totals.push_str(" colGrandTotals=\"0\"");
    }
    let options = match carry {
        Some(c) => c.root.as_str(),
        None => " applyNumberFormats=\"0\" applyBorderFormats=\"0\" applyFontFormats=\"0\" applyPatternFormats=\"0\" applyAlignmentFormats=\"0\" applyWidthHeightFormats=\"1\" updatedVersion=\"6\" minRefreshableVersion=\"3\" useAutoFormatting=\"1\" itemPrintTitles=\"1\" createdVersion=\"6\" indent=\"0\" multipleFieldFilters=\"0\"",
    };
    s.push_str(&format!(
        "<pivotTableDefinition xmlns=\"{NS_MAIN}\" name=\"{}\" cacheId=\"{cache_id}\" dataCaption=\"{}\"{options}{totals}{compact} outline=\"1\" outlineData=\"1\">",
        esc(&model.name),
        esc(spec.values_caption.as_deref().unwrap_or("Values"))
    ));
    let first_header = if nc == 0 && nv > 1 { 0 } else { 1 };
    s.push_str(&format!(
        "<location ref=\"{}\" firstHeaderRow=\"{first_header}\" firstDataRow=\"{}\" firstDataCol=\"{}\"",
        a1(&model.location),
        layout.header_rows,
        layout.label_cols
    ));
    if !spec.filters.is_empty() {
        s.push_str(&format!(
            " rowPageCount=\"{}\" colPageCount=\"1\"",
            spec.filters.len()
        ));
    }
    s.push_str("/>");
    let n = field_count(model, spec);
    s.push_str(&format!("<pivotFields count=\"{n}\">"));
    for i in 0..n as u32 {
        pivot_field(spec, layout, carry, fmt_id, i, &mut s);
    }
    s.push_str("</pivotFields>");
    // Rows.
    if !spec.rows.is_empty() {
        s.push_str(&format!("<rowFields count=\"{}\">", spec.rows.len()));
        for f in &spec.rows {
            s.push_str(&format!("<field x=\"{f}\"/>"));
        }
        s.push_str("</rowFields>");
        let mut rows = String::new();
        let n = item_lines(&layout.row_lines, 1, &mut rows);
        // Without lines (nothing shown, no totals) the list is left out: it cannot be empty.
        if n > 0 {
            s.push_str(&format!("<rowItems count=\"{n}\">{rows}</rowItems>"));
        }
    } else {
        s.push_str("<rowItems count=\"1\"><i/></rowItems>");
    }
    // Columns (the values are an extra, innermost column field when there are several).
    let mut col_fields: Vec<i64> = spec.cols.iter().map(|&c| i64::from(c)).collect();
    if nv > 1 {
        col_fields.push(-2);
    }
    let mut cols = String::new();
    let n = if col_fields.is_empty() {
        cols.push_str("<i/>");
        1
    } else {
        s.push_str(&format!("<colFields count=\"{}\">", col_fields.len()));
        for f in &col_fields {
            s.push_str(&format!("<field x=\"{f}\"/>"));
        }
        s.push_str("</colFields>");
        item_lines(&layout.col_lines, nv.max(1), &mut cols)
    };
    if n > 0 {
        s.push_str(&format!("<colItems count=\"{n}\">{cols}</colItems>"));
    }
    // Filters.
    if !spec.filters.is_empty() {
        s.push_str(&format!("<pageFields count=\"{}\">", spec.filters.len()));
        for f in &spec.filters {
            s.push_str(&format!("<pageField fld=\"{}\" hier=\"-1\"", f.field));
            let kept = carry.and_then(|c| c.pages.iter().find(|p| p.0 == f.field));
            if let Some((_, a)) = kept {
                s.push_str(a);
            }
            if let Some(it) = layout.items_of(f.field) {
                let shown: Vec<usize> = (0..it.hidden.len()).filter(|&k| !it.hidden[k]).collect();
                if shown.len() == 1 && it.hidden.len() > 1 {
                    s.push_str(&format!(" item=\"{}\"", shown[0]));
                }
            }
            s.push_str("/>");
        }
        s.push_str("</pageFields>");
    }
    if nv > 0 {
        s.push_str(&format!("<dataFields count=\"{nv}\">"));
        for (v, name) in spec.captions(&model.fields).iter().enumerate() {
            data_field(spec, layout, v, name, fmt_id, &mut s);
        }
        s.push_str("</dataFields>");
    }
    match carry {
        Some(c) => {
            s.push_str(&c.formats);
            s.push_str(&c.chart_formats);
            s.push_str(c.style.as_deref().unwrap_or(""));
            s.push_str(&c.ext);
        }
        None => s.push_str("<pivotTableStyleInfo name=\"PivotStyleLight16\" showRowHeaders=\"1\" showColHeaders=\"1\" showRowStripes=\"0\" showColStripes=\"0\" showLastColumn=\"1\"/>"),
    }
    s.push_str("</pivotTableDefinition>");
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_items_describe_their_types() {
        let n = |x: f64| Value::Number(x);
        let s = shared_items(&[n(1.0), n(3.5)]);
        assert!(s.starts_with("<sharedItems containsSemiMixedTypes=\"0\" containsString=\"0\" containsNumber=\"1\" minValue=\"1\" maxValue=\"3.5\" count=\"2\">"), "{s}");
        let s = shared_items(&[n(1.0), Value::Text("a".into()), Value::Empty]);
        assert!(
            s.starts_with("<sharedItems containsMixedTypes=\"1\" containsNumber=\"1\" containsInteger=\"1\" minValue=\"1\" maxValue=\"1\" containsBlank=\"1\" count=\"3\"><n v=\"1\"/><s v=\"a\"/><m/>"),
            "{s}"
        );
        assert_eq!(
            shared_items(&[Value::Text("x\"y".into())]),
            "<sharedItems count=\"1\"><s v=\"x&quot;y\"/></sharedItems>"
        );
    }

    #[test]
    fn item_lines_repeat_leading_items() {
        let mut s = String::new();
        let line = |kind, items: &[u32]| PivotLine {
            kind,
            items: items.to_vec(),
        };
        use PivotLineKind::*;
        let lines = [
            line(Items, &[0, 0]),
            line(Items, &[0, 1]),
            line(Subtotal, &[0]),
            line(Items, &[1, 0]),
            line(Grand, &[]),
        ];
        assert_eq!(item_lines(&lines, 1, &mut s), 5);
        assert_eq!(
            s,
            "<i><x/><x/></i><i r=\"1\"><x v=\"1\"/></i><i t=\"default\"><x/></i><i><x v=\"1\"/><x/></i><i t=\"grand\"><x/></i>"
        );
        s.clear();
        assert_eq!(item_lines(&lines[2..], 2, &mut s), 6);
        assert_eq!(
            s,
            "<i t=\"default\"><x/></i><i t=\"default\" i=\"1\"><x/></i><i><x v=\"1\"/><x/><x/></i><i r=\"2\" i=\"1\"><x v=\"1\"/></i><i t=\"grand\"><x/></i><i t=\"grand\" i=\"1\"><x v=\"1\"/></i>"
        );
    }
}
