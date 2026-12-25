//! What of a file's table definition stays when the pivot is changed or refreshed and its
//! definition is generated anew (`crate::pivot_write`): the options, style, alternative text and
//! cosmetic field settings as they are, the cell and pivot chart formats with their references
//! to items renumbered. What cannot stay valid is named in [`PivotCarry::lost`]: every element
//! and attribute of the two definitions is either carried over, written anew (the lists
//! below say which) or named there, so nothing goes away unsaid.
use crate::opc::{attr, truthy};
use crate::pivot::{esc, FilePivot, NS_MAIN};
use crate::pivot_spec::{parse_cache, parse_table, VALUES_FIELD};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use rustc_hash::FxHashMap;
use vg_core::{DateSystem, PivotLayout, PivotSpec, Value};

/// Extensions of a table definition that do not refer to its fields: Excel 2010's options (the
/// alternative text among them) and Excel 2016's defaults.
const KNOWN_EXT: [&str; 2] = [
    "{962EF5D1-5CA2-4C93-8EF4-DBF5C05439D2}",
    "{747A6164-185A-40DC-8AA5-F01512510D54}",
];

/// Attributes of the root that say how the pivot is laid out: written from the spec.
const LAYOUT_ATTRS: [&[u8]; 10] = [
    b"xmlns",
    b"name",
    b"cacheId",
    b"dataCaption",
    b"compact",
    b"compactData",
    b"outline",
    b"outlineData",
    b"rowGrandTotals",
    b"colGrandTotals",
];

/// Attributes of a `<pivotField>` written from the spec for a field on the rows or columns;
/// one that is elsewhere keeps the file's.
const PLACED_ATTRS: [&str; 5] = ["compact", "outline", "subtotalTop", "showAll", "sortType"];

/// Attributes of a `<pivotField>` always written anew.
const FIELD_ATTRS: [&str; 4] = [
    "axis",
    "dataField",
    "multipleItemSelectionAllowed",
    "numFmtId",
];

/// Attributes of a `<pivotField>` that change the cells in ways the layout does not know: kept
/// while the field is not on an axis or filter.
const EFFECT_ATTRS: [&str; 18] = [
    "name",
    "subtotalCaption",
    "insertBlankRow",
    "includeNewItemsInFilter",
    "autoShow",
    "measureFilter",
    "hiddenLevel",
    "sumSubtotal",
    "countASubtotal",
    "avgSubtotal",
    "maxSubtotal",
    "minSubtotal",
    "productSubtotal",
    "countSubtotal",
    "stdDevSubtotal",
    "stdDevPSubtotal",
    "varSubtotal",
    "varPSubtotal",
];

/// Attributes of the cache definition that describe its last refresh and its records.
const CACHE_ATTRS: [&str; 9] = [
    "xmlns",
    "xmlns:r",
    "refreshOnLoad",
    "refreshedBy",
    "refreshedDate",
    "refreshedDateIso",
    "recordCount",
    "invalid",
    "saveData",
];

/// Attributes of elements that are written anew from the spec: any other one is lost.
const REWRITTEN: [(&str, &[&str]); 7] = [
    (
        "location",
        &[
            "ref",
            "firstHeaderRow",
            "firstDataRow",
            "firstDataCol",
            "rowPageCount",
            "colPageCount",
        ],
    ),
    ("dataFields", &["count"]),
    (
        "dataField",
        &[
            "name",
            "fld",
            "subtotal",
            "showDataAs",
            "baseField",
            "baseItem",
            "numFmtId",
            "pivotShowAs",
        ],
    ),
    ("cacheSource", &["type"]),
    ("worksheetSource", &["ref", "sheet", "name"]),
    ("extLst", &[]),
    ("ext", &["uri"]),
];

/// Names what of `xml` is not in [`REWRITTEN`].
fn audit(xml: &[u8], lost: &mut Vec<String>) {
    let mut r = Reader::from_reader(xml);
    // Depth below an element already named as a whole.
    let mut skip = 0usize;
    loop {
        let (e, empty) = match r.read_event() {
            Ok(Event::Start(e)) => (e, false),
            Ok(Event::Empty(e)) => (e, true),
            Ok(Event::End(_)) => {
                skip = skip.saturating_sub(1);
                continue;
            }
            Ok(Event::Eof) | Err(_) => return,
            _ => continue,
        };
        if skip > 0 {
            skip += usize::from(!empty);
            continue;
        }
        let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
        match REWRITTEN.iter().find(|(n, _)| *n == name) {
            Some((_, known)) => {
                for (k, _) in list(&e) {
                    if !k.starts_with("xmlns") && !known.contains(&k.as_str()) {
                        lost.push(format!("setting '{k}' of '{name}'"));
                    }
                }
            }
            None => {
                lost.push(format!("element '{name}'"));
                skip = usize::from(!empty);
            }
        }
    }
}

/// The attributes of `e` (full name, value), without revision ids.
fn list(e: &BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .filter(|a| !a.key.as_ref().starts_with(b"xr"))
        .map(|a| {
            let v = a
                .unescape_value()
                .map_or_else(|_| String::new(), |v| v.into_owned());
            (String::from_utf8_lossy(a.key.as_ref()).into_owned(), v)
        })
        .collect()
}

fn push(s: &mut String, k: &str, v: &str) {
    s.push_str(&format!(" {k}=\"{}\"", esc(v)));
}

/// What a field keeps: of its `<pivotField>` or `<cacheField>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FieldCarry {
    /// Attributes, each with a leading space.
    pub attrs: String,
    /// Those of [`PLACED_ATTRS`], for a field that is not on the rows or columns.
    pub layout: String,
    /// Whether it has a subtotal item.
    pub subtotal: bool,
    /// The code of its number format.
    pub num_fmt: Option<String>,
}

/// The parts of a replaced table definition that its successor keeps, as XML.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotCarry {
    /// The old definition could be read; without it the new one gets the usual options.
    pub(crate) read: bool,
    /// Root attributes, each with a leading space.
    pub(crate) root: String,
    /// Per field: of its `<pivotField>`.
    pub(crate) fields: Vec<FieldCarry>,
    /// Attributes of the cache definition, and per field: of its `<cacheField>`.
    pub(crate) cache: String,
    pub(crate) cache_fields: Vec<FieldCarry>,
    /// The cache is saved without records.
    pub(crate) no_records: bool,
    /// Per report filter field: attributes of its `<pageField>`.
    pub(crate) pages: Vec<(u32, String)>,
    /// `<formats>` and `<chartFormats>`.
    pub(crate) formats: String,
    pub(crate) chart_formats: String,
    /// `<pivotTableStyleInfo>`; `None`: the pivot had no style.
    pub(crate) style: Option<String>,
    /// `<extLst>`.
    pub(crate) ext: String,
    /// What does not stay, in words (`2 cell formats`).
    pub lost: Vec<String>,
}

/// The direct children of the root (local name, XML).
fn children(xml: &[u8]) -> Option<Vec<(Vec<u8>, &[u8])>> {
    let mut r = Reader::from_reader(xml);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut open: Option<(Vec<u8>, usize)> = None;
    loop {
        let at = r.buffer_position() as usize;
        match r.read_event().ok()? {
            Event::Start(e) => {
                if depth == 1 {
                    open = Some((e.local_name().as_ref().to_vec(), at));
                }
                depth += 1;
            }
            Event::Empty(e) if depth == 1 => out.push((
                e.local_name().as_ref().to_vec(),
                xml.get(at..r.buffer_position() as usize)?,
            )),
            Event::End(_) => {
                depth = depth.checked_sub(1)?;
                if depth == 1 {
                    let (name, from) = open.take()?;
                    out.push((name, xml.get(from..r.buffer_position() as usize)?));
                }
            }
            Event::Eof => return Some(out),
            _ => {}
        }
    }
}

/// The attributes of `e` that `keep` accepts (by full name), each with a leading space.
fn attrs(e: &BytesStart<'_>, keep: impl Fn(&[u8]) -> bool) -> String {
    let mut s = String::new();
    for a in e.attributes().with_checks(false).flatten() {
        if keep(a.key.as_ref()) {
            let v = a
                .unescape_value()
                .map_or_else(|_| String::new(), |v| v.into_owned());
            s.push_str(&format!(
                " {}=\"{}\"",
                String::from_utf8_lossy(a.key.as_ref()),
                esc(&v)
            ));
        }
    }
    s
}

/// The first element of `xml`.
fn first(xml: &[u8]) -> Option<BytesStart<'_>> {
    let mut r = Reader::from_reader(xml);
    loop {
        match r.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) => return Some(e),
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// How references of the old definition are found in the new one.
struct Map {
    /// Rows, columns and filters have the same fields in the same form.
    same_axes: bool,
    /// Per (field, item) the new item; per ([`VALUES_FIELD`], value field) the new one.
    items: FxHashMap<(u32, u32), u32>,
}

/// A `<format>` or `<chartFormat>` with its references renumbered; `None` when it refers to
/// something that is not there any more, or in a way not understood.
fn renumber(xml: &[u8], map: &Map) -> Option<String> {
    let mut r = Reader::from_reader(xml);
    let mut w = Writer::new(Vec::with_capacity(xml.len()));
    loop {
        let ev = r.read_event().ok()?;
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::Eof => break,
            _ => {
                w.write_event(ev).ok()?;
                continue;
            }
        };
        match e.local_name().as_ref() {
            b"pivotArea" => {
                let placed = [&b"field"[..], b"axis", b"offset"]
                    .iter()
                    .any(|k| attr(e, k).is_some());
                if truthy(attr(e, b"cacheIndex")) || (placed && !map.same_axes) {
                    return None;
                }
            }
            b"reference" => {
                let field: u32 = match attr(e, b"field")?.as_str() {
                    "-2" => VALUES_FIELD,
                    f => f.parse().ok()?,
                };
                if truthy(attr(e, b"byPosition"))
                    || truthy(attr(e, b"relative"))
                    || (field != VALUES_FIELD && !map.same_axes)
                {
                    return None;
                }
                if !empty {
                    reference(&mut r, &mut w, e, field, map)?;
                    continue;
                }
            }
            _ => {}
        }
        w.write_event(ev).ok()?;
    }
    String::from_utf8(w.into_inner()).ok()
}

/// The `<reference>` that starts with `e`, with the items that are still there.
fn reference(
    r: &mut Reader<&[u8]>,
    w: &mut Writer<Vec<u8>>,
    e: &BytesStart<'_>,
    field: u32,
    map: &Map,
) -> Option<()> {
    let mut had = 0;
    let mut xs: Vec<u32> = Vec::new();
    loop {
        match r.read_event().ok()? {
            Event::Start(x) | Event::Empty(x) => {
                if x.local_name().as_ref() != b"x" {
                    return None;
                }
                had += 1;
                let v = attr(&x, b"v").map_or(Some(0), |v| v.parse().ok())?;
                xs.extend(map.items.get(&(field, v)));
            }
            Event::End(x) if x.local_name().as_ref() == b"reference" => break,
            Event::Eof => return None,
            _ => {}
        }
    }
    if had > 0 && xs.is_empty() {
        return None;
    }
    let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
    let prefix = name.strip_suffix("reference")?.to_string();
    let mut b = BytesStart::new(name);
    for a in e.attributes().with_checks(false).flatten() {
        if a.key.as_ref() != b"count" {
            b.push_attribute(a);
        }
    }
    b.push_attribute(("count", xs.len().to_string().as_str()));
    let end = b.to_end().into_owned();
    w.write_event(Event::Start(b.borrow())).ok()?;
    for x in xs {
        let mut b = BytesStart::new(format!("{prefix}x"));
        b.push_attribute(("v", x.to_string().as_str()));
        w.write_event(Event::Empty(b)).ok()?;
    }
    w.write_event(Event::End(end)).ok()
}

/// A `<formats>` or `<chartFormats>` element with the entries that stay valid, and the number
/// of those that do not.
fn formats(xml: &[u8], map: &Map) -> (String, usize) {
    let Some(list) = children(xml) else {
        return (String::new(), 1);
    };
    let kept: Vec<String> = list.iter().filter_map(|(_, x)| renumber(x, map)).collect();
    let lost = list.len() - kept.len();
    let name = first(xml).map(|e| String::from_utf8_lossy(e.name().as_ref()).into_owned());
    match name {
        Some(n) if !kept.is_empty() => (
            format!("<{n} count=\"{}\">{}</{n}>", kept.len(), kept.concat()),
            lost,
        ),
        _ => (String::new(), lost),
    }
}

impl FilePivot {
    /// What this pivot's definition leaves to the one generated for `spec` with the layout
    /// `layout` over a source with the fields `fields`.
    pub fn carry(
        &self,
        spec: &PivotSpec,
        layout: &PivotLayout,
        fields: &[String],
        date: DateSystem,
    ) -> PivotCarry {
        self.try_carry(spec, layout, fields, date)
            .unwrap_or_else(|| PivotCarry {
                lost: vec!["the options, style and formats".into()],
                ..Default::default()
            })
    }

    fn try_carry(
        &self,
        spec: &PivotSpec,
        layout: &PivotLayout,
        fields: &[String],
        date: DateSystem,
    ) -> Option<PivotCarry> {
        let t = parse_table(&self.xml)?;
        let c = parse_cache(&self.cache.def, date)?;
        let old = self.model.spec.as_ref()?;
        let root = first(&self.xml)?;
        // The elements carried over keep their prefix, which the root goes on declaring.
        let ns = match root.name().prefix() {
            None => b"xmlns".to_vec(),
            Some(p) => [b"xmlns:", p.as_ref()].concat(),
        };
        let main = root
            .attributes()
            .with_checks(false)
            .flatten()
            .any(|a| a.key.as_ref() == &ns[..] && &*a.value == NS_MAIN.as_bytes());
        if !main {
            return None;
        }
        let mut out = PivotCarry {
            read: true,
            root: attrs(&root, |k| !LAYOUT_ATTRS.contains(&k)),
            ..Default::default()
        };
        // Field numbers mean the same fields.
        let same_fields = self.model.fields == fields && old.groups == spec.groups;
        let pages = |s: &PivotSpec| s.filters.iter().map(|f| f.field).collect::<Vec<_>>();
        let mut map = Map {
            same_axes: same_fields
                && old.rows == spec.rows
                && old.cols == spec.cols
                && pages(old) == pages(spec)
                && old.form == spec.form
                && old.subtotals_below == spec.subtotals_below,
            items: FxHashMap::default(),
        };
        if same_fields {
            for (i, k) in same_values(old, spec, fields) {
                map.items.insert((VALUES_FIELD, i as u32), k as u32);
            }
            for it in &layout.items {
                let now: FxHashMap<(u8, String), u32> = (0u32..)
                    .zip(&it.items)
                    .map(|(k, v)| (item_key(v), k))
                    .collect();
                for (k, v) in (0u32..).zip(t.item_values(&c, it.field)) {
                    if let Some(&to) = v.and_then(|v| now.get(&item_key(&v))) {
                        map.items.insert((it.field, k), to);
                    }
                }
            }
        }
        let parts = children(&self.xml)?;
        for (name, xml) in &parts {
            match name.as_slice() {
                b"pivotFields" => {
                    for (i, (_, x)) in (0u32..).zip(children(xml)?) {
                        out.field(self, old, spec, fields, i, x)?;
                    }
                    if !same_fields {
                        out.fields.clear();
                    }
                }
                b"pageFields" => {
                    for (_, x) in children(xml)? {
                        let e = first(x)?;
                        let fld: u32 = attr(&e, b"fld")?.parse().ok()?;
                        let mut a = String::new();
                        for (k, v) in list(&e) {
                            match k.as_str() {
                                "fld" | "item" => {}
                                "hier" if v == "-1" => {}
                                "hier" => out.lost.push("setting 'hier' of 'pageField'".into()),
                                _ => push(&mut a, &k, &v),
                            }
                        }
                        if children(x).is_some_and(|c| !c.is_empty()) {
                            out.lost.push("the extension of a report filter".into());
                        }
                        if same_fields && pages(spec).contains(&fld) {
                            out.pages.push((fld, a));
                        } else if !a.is_empty() {
                            let n = old.field_name(fld, &self.model.fields);
                            out.lost
                                .push(format!("the settings of report filter '{n}'"));
                        }
                    }
                }
                // Written from the layout.
                b"rowFields" | b"rowItems" | b"colFields" | b"colItems" => {}
                b"formats" => {
                    let (s, lost) = formats(xml, &map);
                    out.formats = s;
                    out.lose(lost, "cell format");
                }
                b"chartFormats" => {
                    let (s, lost) = formats(xml, &map);
                    out.chart_formats = s;
                    out.lose(lost, "pivot chart format");
                }
                b"pivotTableStyleInfo" => {
                    out.style = Some(String::from_utf8_lossy(xml).into_owned());
                }
                b"extLst" => {
                    let mut kept = String::new();
                    let mut lost = 0;
                    for (_, x) in children(xml)? {
                        let uri = attr(&first(x)?, b"uri").unwrap_or_default();
                        if KNOWN_EXT.iter().any(|k| uri.eq_ignore_ascii_case(k)) {
                            kept.push_str(&String::from_utf8_lossy(x));
                        } else {
                            lost += 1;
                        }
                    }
                    let n = String::from_utf8_lossy(first(xml)?.name().as_ref()).into_owned();
                    if !kept.is_empty() {
                        out.ext = format!("<{n}>{kept}</{n}>");
                    }
                    out.lose(lost, "extension");
                }
                _ => audit(xml, &mut out.lost),
            }
        }
        out.cache_definition(self, old, same_fields)?;
        let mut seen = std::collections::HashSet::new();
        out.lost.retain(|l| seen.insert(l.clone()));
        Some(out)
    }

    /// The code of number format `id` of the file.
    fn num_fmt(&self, id: u32) -> Option<String> {
        match self.num_fmts.iter().find(|(i, _)| *i == id) {
            Some((_, c)) => Some(c.to_string()),
            None => vg_numfmt::Format::builtin(id).map(str::to_string),
        }
    }
}

/// An item told apart by type as well as by text (the number 1 is not the text `1`).
fn item_key(v: &Value) -> (u8, String) {
    let class = match v {
        Value::Number(_) => 0,
        Value::Text(_) => 1,
        Value::Bool(_) => 2,
        Value::Error(_) => 3,
        Value::Empty | Value::Array(_) => 4,
    };
    (class, vg_core::item_text(v).to_lowercase())
}

/// The value fields of `old` that `new` still has: (number before, number now). They are the
/// same when they show the same summary of the same column (the caption tells doubles apart),
/// or summarise the same column under the same caption given by the user.
fn same_values(old: &PivotSpec, new: &PivotSpec, fields: &[String]) -> Vec<(usize, usize)> {
    let (was, now) = (old.captions(fields), new.captions(fields));
    let mut out: Vec<(usize, usize)> = Vec::new();
    for pass in 0..3 {
        for (i, a) in old.values.iter().enumerate() {
            if out.iter().any(|p| p.0 == i) {
                continue;
            }
            let shows = |k: usize| {
                let b = &new.values[k];
                (a.field, a.agg, &a.show) == (b.field, b.agg, &b.show)
            };
            let found = (0..new.values.len()).find(|&k| {
                !out.iter().any(|p| p.1 == k)
                    && match pass {
                        0 => shows(k) && was[i] == now[k],
                        1 => shows(k),
                        _ => {
                            a.field == new.values[k].field
                                && a.name.is_some()
                                && a.name == new.values[k].name
                        }
                    }
            });
            out.extend(found.map(|k| (i, k)));
        }
    }
    out
}

impl PivotCarry {
    /// The number format codes it uses.
    pub(crate) fn num_fmts(&self) -> impl Iterator<Item = &str> {
        self.fields
            .iter()
            .chain(&self.cache_fields)
            .filter_map(|f| f.num_fmt.as_deref())
    }

    /// Takes in the `<pivotField>` `xml` of field `id`.
    fn field(
        &mut self,
        file: &FilePivot,
        old: &PivotSpec,
        spec: &PivotSpec,
        fields: &[String],
        id: u32,
        xml: &[u8],
    ) -> Option<()> {
        let same = file.model.fields == fields && old.groups == spec.groups;
        let name = old.field_name(id, &file.model.fields).to_string();
        let on = |s: &PivotSpec| s.rows.contains(&id) || s.cols.contains(&id);
        let page = |s: &PivotSpec| s.filters.iter().any(|f| f.field == id);
        let e = first(xml)?;
        let mut f = FieldCarry {
            subtotal: true,
            ..Default::default()
        };
        for (k, v) in list(&e) {
            let key = k.as_str();
            let off = matches!(v.as_str(), "0" | "false" | "");
            if key == "numFmtId" {
                let id = v.parse().unwrap_or(0);
                f.num_fmt = if id == 0 { None } else { file.num_fmt(id) };
                if id != 0 && (f.num_fmt.is_none() || !same) {
                    self.lost
                        .push(format!("the number format of field '{name}'"));
                }
            } else if key == "defaultSubtotal" {
                f.subtotal = !off;
            } else if PLACED_ATTRS.contains(&key) {
                push(&mut f.layout, key, &v);
            } else if EFFECT_ATTRS.contains(&key) && (off || !same || on(spec) || page(spec)) {
                if !off {
                    self.lost.push(format!("setting '{key}' of field '{name}'"));
                }
            } else if !FIELD_ATTRS.contains(&key) {
                if !same {
                    self.lost.push(format!("setting '{key}' of field '{name}'"));
                }
                push(&mut f.attrs, key, &v);
            }
        }
        for (part, x) in children(xml)? {
            match part.as_slice() {
                b"items" => {
                    for (_, i) in children(x)? {
                        for (k, v) in list(&first(i)?) {
                            let usual = match k.as_str() {
                                "x" | "t" | "m" => true,
                                "h" => page(old) || v == "0",
                                "sd" | "e" => v != "0" && v != "false",
                                "f" | "s" | "c" | "d" => v == "0" || v == "false",
                                _ => false,
                            };
                            if !usual {
                                self.lost
                                    .push(format!("setting '{k}' of items of field '{name}'"));
                            }
                        }
                    }
                }
                b"autoSortScope" if on(old) => {}
                b"autoSortScope" => self.lost.push(format!("the sort order of field '{name}'")),
                p => self.lost.push(format!(
                    "element '{}' of field '{name}'",
                    String::from_utf8_lossy(p)
                )),
            }
        }
        self.fields.push(f);
        Some(())
    }

    /// Takes in the cache definition of `file`.
    fn cache_definition(
        &mut self,
        file: &FilePivot,
        old: &PivotSpec,
        same_fields: bool,
    ) -> Option<()> {
        let root = first(&file.cache.def)?;
        for (k, v) in list(&root) {
            let off = v == "0" || v == "false";
            match k.as_str() {
                "saveData" => self.no_records = off,
                // It would keep the application from filling the new cache.
                "enableRefresh" if off => {
                    self.lost
                        .push("setting 'enableRefresh' of the cache".into());
                }
                "enableRefresh" => {}
                k if CACHE_ATTRS.contains(&k) => {}
                // The relationship of the records.
                k if k.ends_with(":id") => {}
                _ => push(&mut self.cache, &k, &v),
            }
        }
        for (name, xml) in children(&file.cache.def)? {
            match name.as_slice() {
                b"cacheFields" => {
                    for (i, (_, x)) in (0u32..).zip(children(xml)?) {
                        let field = old.field_name(i, &file.model.fields).to_string();
                        let mut f = FieldCarry::default();
                        for (k, v) in list(&first(x)?) {
                            match k.as_str() {
                                "name" | "databaseField" => {}
                                "numFmtId" => {
                                    let id = v.parse().unwrap_or(0);
                                    f.num_fmt = if id == 0 { None } else { file.num_fmt(id) };
                                    if id != 0 && (f.num_fmt.is_none() || !same_fields) {
                                        self.lost
                                            .push(format!("the number format of field '{field}'"));
                                    }
                                }
                                _ => {
                                    if !same_fields {
                                        self.lost.push(format!("setting '{k}' of field '{field}'"));
                                    }
                                    push(&mut f.attrs, &k, &v);
                                }
                            }
                        }
                        for (part, _) in children(x)? {
                            if !matches!(part.as_slice(), b"sharedItems" | b"fieldGroup") {
                                self.lost.push(format!(
                                    "element '{}' of field '{field}'",
                                    String::from_utf8_lossy(&part)
                                ));
                            }
                        }
                        self.cache_fields.push(f);
                    }
                    if !same_fields {
                        self.cache_fields.clear();
                    }
                }
                b"extLst" => {
                    for (_, x) in children(xml)? {
                        // Excel gives every cache an id for slicers, which are not kept.
                        let only_id = children(x).is_some_and(|c| {
                            c.iter().all(|(_, d)| {
                                children(d).is_some_and(|c| c.is_empty())
                                    && first(d).is_some_and(|e| {
                                        list(&e).iter().all(|(k, _)| {
                                            k == "pivotCacheId" || k.starts_with("xmlns")
                                        })
                                    })
                            })
                        });
                        if !only_id {
                            self.lost.push("an extension of the cache".into());
                        }
                    }
                }
                _ => audit(xml, &mut self.lost),
            }
        }
        Some(())
    }

    fn lose(&mut self, n: usize, what: &str) {
        if n > 0 {
            let s = if n == 1 { "" } else { "s" };
            self.lost.push(format!("{n} {what}{s}"));
        }
    }
}
