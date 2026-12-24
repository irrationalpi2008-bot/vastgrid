//! What of a file's table definition stays when the pivot is changed or refreshed and its
//! definition is generated anew (`crate::pivot_write`): the options, style, alternative text and
//! cosmetic field settings as they are, the cell and pivot chart formats with their references
//! to items renumbered. What cannot stay valid is named in [`PivotCarry::lost`].
use crate::opc::{attr, truthy};
use crate::pivot::{esc, FilePivot, NS_MAIN};
use crate::pivot_spec::{parse_cache, parse_table, VALUES_FIELD};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use rustc_hash::FxHashMap;
use vg_core::{item_text, DateSystem, PivotLayout, PivotSpec};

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

/// Attributes of a `<pivotField>` that change nothing about the cells.
const FIELD_ATTRS: [&[u8]; 6] = [
    b"dragToRow",
    b"dragToCol",
    b"dragToPage",
    b"dragToData",
    b"dragOff",
    b"showDropDowns",
];

/// The parts of a replaced table definition that its successor keeps, as XML.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PivotCarry {
    /// The old definition could be read; without it the new one gets the usual options.
    pub(crate) read: bool,
    /// Root attributes, each with a leading space.
    pub(crate) root: String,
    /// Per field: attributes of its `<pivotField>`.
    pub(crate) fields: Vec<String>,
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
            // A value field is the same one when it summarises the same column the same way.
            let mut free: Vec<bool> = vec![true; spec.values.len()];
            for (i, v) in old.values.iter().enumerate() {
                let to = spec
                    .values
                    .iter()
                    .enumerate()
                    .position(|(k, x)| free[k] && (x.field, x.agg) == (v.field, v.agg));
                if let Some(k) = to {
                    free[k] = false;
                    map.items.insert((VALUES_FIELD, i as u32), k as u32);
                }
            }
            for it in &layout.items {
                let now: FxHashMap<String, u32> = (0u32..)
                    .zip(&it.items)
                    .map(|(k, v)| (item_text(v).to_lowercase(), k))
                    .collect();
                for (k, name) in (0u32..).zip(t.item_texts(&c, it.field)) {
                    if let Some(&to) = name.and_then(|n| now.get(&n.to_lowercase())) {
                        map.items.insert((it.field, k), to);
                    }
                }
            }
        }
        let list = children(&self.xml)?;
        for (name, xml) in &list {
            match name.as_slice() {
                b"pivotFields" if same_fields => {
                    for (_, x) in children(xml)? {
                        let e = first(x)?;
                        let mut a = attrs(&e, |k| FIELD_ATTRS.contains(&k));
                        // Custom number formats are numbered anew on save.
                        if let Some(id) = attr(&e, b"numFmtId").and_then(|v| v.parse::<u32>().ok())
                        {
                            if id < 164 {
                                a.push_str(&format!(" numFmtId=\"{id}\""));
                            }
                        }
                        out.fields.push(a);
                    }
                }
                b"pageFields" if same_fields => {
                    for (_, x) in children(xml)? {
                        let e = first(x)?;
                        let a = attrs(&e, |k| k == b"cap" || k == b"name");
                        out.pages.push((attr(&e, b"fld")?.parse().ok()?, a));
                    }
                }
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
                _ => {}
            }
        }
        Some(out)
    }
}

impl PivotCarry {
    fn lose(&mut self, n: usize, what: &str) {
        if n > 0 {
            let s = if n == 1 { "" } else { "s" };
            self.lost.push(format!("{n} {what}{s}"));
        }
    }
}
