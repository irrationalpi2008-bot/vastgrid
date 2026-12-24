//! Pivot tables: read from the worksheets' relationships when a file opens, carried over on
//! save, and generated for new pivots.
//!
//! A pivot table of a file is three parts: the table definition (`xl/pivotTables/`), the cache
//! definition it points at (`xl/pivotCache/pivotCacheDefinitionN.xml`, which names the source
//! and the fields) and, optionally, the cache records (a copy of the source). The workbook lists
//! the caches (`<pivotCaches>`), the worksheet points at its tables. Cache definitions and
//! records are kept byte for byte, except that the attributes saying what a cache reads
//! (`<worksheetSource ref sheet>`) are rewritten when rows or columns moved. Table definitions
//! are not byte-identical after a save: their `cacheId` is renumbered on every save (caches are
//! numbered 1.. in the order they are written), and `<location ref>` is rewritten when the table
//! moved. The relationships of the pivot parts, their part names and the workbook's
//! `<pivotCaches>` are regenerated. A cache whose source moved is marked
//! `refreshOnLoad` so its records are rebuilt by the application opening the file.
//!
//! New pivots are written from their model and layout ([`vg_core::PivotLayout`]): a cache
//! definition with the fields and the items of the fields on an axis, an empty records part,
//! `refreshOnLoad`, and a table definition in tabular form without subtotals that matches the
//! cells written into the sheet.
use crate::keep::Rect;
use crate::opc::{attr, truthy, Package};
use crate::util::{push_number, push_xml_attr};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{
    CellRange, ChartRef, Pivot, PivotAgg, PivotFilter, PivotLayout, PivotSource, PivotSpec,
    PivotValue, Value,
};

pub(crate) const CT_PIVOT_TABLE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml";
pub(crate) const CT_PIVOT_CACHE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml";
pub(crate) const CT_PIVOT_RECORDS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheRecords+xml";
const NS_MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// Largest records part kept (bigger caches are kept without records, refreshed on load).
const MAX_RECORDS: u64 = 16 << 20;

/// A pivot cache of the opened file: its definition and records, verbatim.
#[derive(Debug)]
pub struct FilePivotCache {
    /// The cache definition part.
    pub(crate) def: Arc<[u8]>,
    /// The records part, when kept.
    pub(crate) records: Option<Arc<[u8]>>,
    /// The id the definition's root gives its records relationship (`r:id`).
    pub(crate) records_rid: Option<String>,
    /// What it reads, as read.
    pub(crate) source: PivotSource,
}

/// A pivot table of the opened file.
#[derive(Debug)]
pub struct FilePivot {
    /// The table definition part.
    pub(crate) xml: Arc<[u8]>,
    /// Its cache (shared by the tables that use the same one).
    pub(crate) cache: Arc<FilePivotCache>,
    /// The pivot as read (file coordinates).
    pub model: Pivot,
}

/// One pivot of a sheet as a save writes it: `model` says where it is and what it reads; a
/// pivot of the opened file (`file`) keeps everything else of its parts, a new one is
/// generated from `layout`.
#[derive(Clone, Debug)]
pub struct SheetPivot {
    pub model: Pivot,
    pub file: Option<Arc<FilePivot>>,
    /// How a new pivot's cells are laid out; required when `file` is `None`.
    pub layout: Option<Arc<PivotLayout>>,
}

/// The pivot tables of one worksheet found when the file was opened.
#[derive(Default)]
pub(crate) struct SheetPivots {
    pub pivots: Vec<Arc<FilePivot>>,
    /// Pivot tables of the sheet that are not kept (unreadable, external source, ...).
    pub lost: usize,
}

/// Reads `part` within the remaining budget (`None`: missing, too large or over budget).
fn read_part(pkg: &mut Package, part: &str, limit: u64, cap: &mut u64) -> Option<Arc<[u8]>> {
    use std::io::Read as _;
    let (r, size) = pkg.open_part(part, None).ok()??;
    if size > limit || size > *cap {
        return None;
    }
    let mut v = Vec::with_capacity(size as usize);
    r.take(limit + 1).read_to_end(&mut v).ok()?;
    if v.len() as u64 > limit {
        return None;
    }
    *cap = cap.saturating_sub(v.len() as u64);
    Some(Arc::from(v))
}

/// One `<pivotField>`: its items (`x`, hidden, type).
#[derive(Default)]
struct FieldItems {
    items: Vec<(Option<u32>, bool, bool)>,
}

/// What of a table definition the model needs.
#[derive(Default)]
struct TableDef {
    name: String,
    location: Option<Rect>,
    row_page_count: u32,
    rows: Vec<i64>,
    cols: Vec<i64>,
    data: Vec<(u32, Option<String>, bool)>,
    pages: Vec<(u32, Option<u32>)>,
    fields: Vec<FieldItems>,
}

fn parse_table(xml: &[u8]) -> Option<TableDef> {
    let mut r = Reader::from_reader(xml);
    let mut t = TableDef::default();
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut root = false;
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
        match name.as_slice() {
            b"pivotTableDefinition" => {
                root = true;
                t.name = attr(e, b"name").unwrap_or_default();
            }
            b"location" => {
                t.location = crate::util::parse_rect(attr(e, b"ref")?.as_bytes());
                t.row_page_count = attr(e, b"rowPageCount")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
            b"pivotField" => t.fields.push(FieldItems::default()),
            b"item" if parent == b"items" => {
                if let Some(f) = t.fields.last_mut() {
                    f.items.push((
                        attr(e, b"x").and_then(|v| v.parse().ok()),
                        truthy(attr(e, b"h")),
                        attr(e, b"t").is_some(),
                    ));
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
            b"dataField" => t.data.push((
                attr(e, b"fld")?.parse().ok()?,
                attr(e, b"subtotal"),
                attr(e, b"showDataAs").is_some_and(|v| v != "normal"),
            )),
            b"pageField" => t.pages.push((
                attr(e, b"fld")?.parse().ok()?,
                attr(e, b"item").and_then(|v| v.parse().ok()),
            )),
            _ => {}
        }
        if !empty {
            stack.push(name);
        }
    }
    root.then_some(t)
}

/// What of a cache definition the model needs.
#[derive(Default)]
struct CacheDef {
    /// `worksheet` source: (`ref`, `sheet`, `name`, external `r:id`).
    kind: Option<String>,
    src_ref: Option<String>,
    src_sheet: Option<String>,
    src_name: Option<String>,
    src_external: bool,
    /// Field names, shared items, and whether the field is calculated or grouped.
    fields: Vec<(String, Vec<Value>, bool)>,
    records_rid: Option<String>,
}

fn parse_cache(xml: &[u8]) -> Option<CacheDef> {
    let mut r = Reader::from_reader(xml);
    let mut c = CacheDef::default();
    let mut root = false;
    let mut in_shared = false;
    loop {
        let ev = r.read_event().ok()?;
        let (e, empty) = match &ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(e) => {
                if e.local_name().as_ref() == b"sharedItems" {
                    in_shared = false;
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match e.local_name().as_ref() {
            b"pivotCacheDefinition" => {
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
            b"cacheField" => c.fields.push((
                attr(e, b"name").unwrap_or_default(),
                Vec::new(),
                attr(e, b"formula").is_some()
                    || truthy(attr(e, b"databaseField").map(|v| {
                        if v == "0" {
                            "1".into()
                        } else {
                            "0".into()
                        }
                    })),
            )),
            b"fieldGroup" => {
                if let Some(f) = c.fields.last_mut() {
                    f.2 = true;
                }
            }
            b"sharedItems" => in_shared = !empty,
            k if in_shared => {
                let v = match k {
                    b"s" => Value::Text(Arc::from(attr(e, b"v").unwrap_or_default())),
                    b"n" => Value::Number(attr(e, b"v")?.parse().ok()?),
                    b"b" => Value::Bool(truthy(attr(e, b"v"))),
                    b"m" => Value::Empty,
                    b"e" => Value::Text(Arc::from(attr(e, b"v").unwrap_or_default())),
                    b"d" => Value::Text(Arc::from(attr(e, b"v").unwrap_or_default())),
                    _ => continue,
                };
                if let Some(f) = c.fields.last_mut() {
                    f.1.push(v);
                }
            }
            _ => {}
        }
    }
    root.then_some(c)
}

/// The layout of a file's pivot, when every part of it is understood.
fn spec_of(t: &TableDef, c: &CacheDef) -> Option<PivotSpec> {
    let n = c.fields.len();
    if c.fields.iter().any(|f| f.2) {
        return None;
    }
    let axis = |xs: &[i64]| -> Option<Vec<u32>> {
        xs.iter()
            .filter(|&&x| x != -2)
            .map(|&x| u32::try_from(x).ok().filter(|&x| (x as usize) < n))
            .collect()
    };
    let rows = axis(&t.rows)?;
    let cols = axis(&t.cols)?;
    let mut values = Vec::new();
    for (fld, sub, shown_as) in &t.data {
        if *shown_as || *fld as usize >= n {
            return None;
        }
        let agg = match sub {
            None => PivotAgg::Sum,
            Some(s) => PivotAgg::from_xlsx(s)?,
        };
        values.push(PivotValue { field: *fld, agg });
    }
    let mut filters = Vec::new();
    for (fld, item) in &t.pages {
        let f = *fld as usize;
        let shared = &c.fields.get(f)?.1;
        let items = &t.fields.get(f)?.items;
        let text =
            |x: Option<u32>| -> Option<String> { shared.get(x? as usize).map(vg_core::item_text) };
        let data_items = items.iter().filter(|i| !i.2);
        let hidden: Vec<String> = match item {
            Some(i) => {
                let keep = items.get(*i as usize).and_then(|it| text(it.0))?;
                data_items
                    .filter_map(|it| text(it.0))
                    .filter(|s| *s != keep)
                    .collect()
            }
            None => data_items
                .filter(|it| it.1)
                .filter_map(|it| text(it.0))
                .collect(),
        };
        filters.push(PivotFilter {
            field: *fld,
            hidden,
        });
    }
    Some(PivotSpec {
        rows,
        cols,
        values,
        filters,
    })
}

fn rect_range(r: Rect) -> CellRange {
    CellRange {
        r0: u64::from(r.r0),
        c0: r.c0,
        r1: u64::from(r.r1),
        c1: r.c1,
    }
}

/// Reads the pivot tables the worksheet `sheet_part` (named `sheet_name`) points at.
/// `caches` holds the cache definitions read so far (by part name; `None`: not kept), so
/// tables sharing a cache share it.
pub(crate) fn read_sheet_pivots(
    pkg: &mut Package,
    sheet_part: &str,
    sheet_name: &str,
    caches: &mut CacheMap,
    cap: &mut u64,
) -> SheetPivots {
    let mut out = SheetPivots::default();
    let rels = pkg.rels(sheet_part).unwrap_or_default();
    for rel in rels.iter().filter(|r| r.is("pivotTable") && !r.external) {
        match read_one(pkg, &rel.target, sheet_name, caches, cap) {
            Some(p) => out.pivots.push(Arc::new(p)),
            None => out.lost += 1,
        }
    }
    out
}

/// The caches read so far, by part name (`None`: not kept).
pub(crate) type CacheMap = FxHashMap<String, Option<(Arc<FilePivotCache>, Arc<CacheFields>)>>;

/// An element (local name) and the attributes to set (`Some`) or remove (`None`).
pub(crate) type ElementEdit<'a> = (&'a [u8], &'a [(&'a str, Option<&'a str>)]);

/// Field names and shared items of a cache, for building models.
pub(crate) struct CacheFields(CacheDef);

impl std::fmt::Debug for CacheFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CacheFields")
    }
}

fn read_cache(
    pkg: &mut Package,
    part: &str,
    sheet_name: &str,
    cap: &mut u64,
) -> Option<(Arc<FilePivotCache>, Arc<CacheFields>)> {
    let def = read_part(pkg, part, 16 << 20, cap)?;
    let c = parse_cache(&def)?;
    if c.kind.as_deref() != Some("worksheet") || c.src_external {
        return None;
    }
    let source = match (&c.src_ref, &c.src_name) {
        (Some(r), _) => PivotSource::Range(ChartRef {
            sheet: c
                .src_sheet
                .clone()
                .unwrap_or_else(|| sheet_name.to_string()),
            range: rect_range(crate::util::parse_rect(r.as_bytes())?),
        }),
        (None, Some(n)) => PivotSource::Named(n.clone()),
        (None, None) => return None,
    };
    let mut def = def;
    let mut records = None;
    if let Some(rid) = &c.records_rid {
        let rels = pkg.rels(part).unwrap_or_default();
        let target = rels
            .iter()
            .find(|r| &r.id == rid && !r.external)
            .map(|r| r.target.clone());
        records = target.and_then(|t| read_part(pkg, &t, MAX_RECORDS, cap));
        if records.is_none() {
            // Kept without its records: the application opening the file rebuilds them.
            def = Arc::from(edit_elements(
                &def,
                &[(
                    b"pivotCacheDefinition",
                    &[
                        ("id", None),
                        ("saveData", Some("0")),
                        ("refreshOnLoad", Some("1")),
                    ],
                )],
            )?);
        }
    }
    let records_rid = records.as_ref().and(c.records_rid.clone());
    Some((
        Arc::new(FilePivotCache {
            def,
            records,
            records_rid,
            source,
        }),
        Arc::new(CacheFields(c)),
    ))
}

fn read_one(
    pkg: &mut Package,
    part: &str,
    sheet_name: &str,
    caches: &mut CacheMap,
    cap: &mut u64,
) -> Option<FilePivot> {
    let xml = read_part(pkg, part, 16 << 20, cap)?;
    let t = parse_table(&xml)?;
    let rels = pkg.rels(part).ok()?;
    // A table refers to its cache only; anything else (external data) is not kept.
    if rels.iter().any(|r| !r.is("pivotCacheDefinition")) {
        return None;
    }
    let cache_part = rels.first()?.target.clone();
    if !caches.contains_key(&cache_part) {
        let c = read_cache(pkg, &cache_part, sheet_name, cap);
        caches.insert(cache_part.clone(), c);
    }
    let (cache, fields) = caches.get(&cache_part)?.clone()?;
    let location = rect_range(t.location?);
    let page_rows = if t.row_page_count > 0 {
        (t.row_page_count + 1).min(location.r0 as u32)
    } else {
        0
    };
    let mut spec = spec_of(&t, &fields.0);
    let names: Vec<String> = fields.0.fields.iter().map(|f| f.0.clone()).collect();
    if let (Some(_), PivotSource::Range(r)) = (&spec, &cache.source) {
        if r.range.cols() as usize != names.len() {
            spec = None;
        }
    }
    Some(FilePivot {
        xml,
        model: Pivot {
            name: t.name,
            source: cache.source.clone(),
            location,
            page_rows,
            spec,
            fields: names,
        },
        cache,
    })
}

/// `xml` with attributes of the first element of each given local name changed: `Some` sets
/// (or adds) the attribute, `None` removes it. Attributes are matched by local name.
pub(crate) fn edit_elements(xml: &[u8], edits: &[ElementEdit<'_>]) -> Option<Vec<u8>> {
    let mut r = Reader::from_reader(xml);
    let mut w = Writer::new(Vec::with_capacity(xml.len() + 64));
    let mut done = vec![false; edits.len()];
    let edit = |e: &BytesStart<'_>, attrs: &[(&str, Option<&str>)]| -> BytesStart<'static> {
        let mut b = BytesStart::new(String::from_utf8_lossy(e.name().as_ref()).into_owned());
        let mut seen = vec![false; attrs.len()];
        for a in e.attributes().with_checks(false).flatten() {
            let local = a.key.local_name();
            match attrs
                .iter()
                .position(|(k, _)| k.as_bytes() == local.as_ref())
            {
                Some(i) => {
                    seen[i] = true;
                    if let Some(v) = attrs[i].1 {
                        let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
                        b.push_attribute((key.as_str(), v));
                    }
                }
                None => b.push_attribute(a),
            }
        }
        for (i, (k, v)) in attrs.iter().enumerate() {
            if let (false, Some(v)) = (seen[i], v) {
                b.push_attribute((*k, *v));
            }
        }
        b
    };
    let find = |e: &BytesStart<'_>, done: &[bool]| {
        edits
            .iter()
            .enumerate()
            .position(|(i, x)| !done[i] && x.0 == e.local_name().as_ref())
    };
    loop {
        match r.read_event().ok()? {
            Event::Eof => break,
            Event::Start(e) => match find(&e, &done) {
                Some(i) => {
                    done[i] = true;
                    w.write_event(Event::Start(edit(&e, edits[i].1))).ok()?;
                }
                None => w.write_event(Event::Start(e)).ok()?,
            },
            Event::Empty(e) => match find(&e, &done) {
                Some(i) => {
                    done[i] = true;
                    w.write_event(Event::Empty(edit(&e, edits[i].1))).ok()?;
                }
                None => w.write_event(Event::Empty(e)).ok()?,
            },
            other => w.write_event(other).ok()?,
        }
    }
    Some(w.into_inner())
}

/// Whether a range fits a worksheet (a source of a sheet split on save may not).
fn fits(r: &CellRange) -> bool {
    r.r1 < vg_core::MAX_ROWS_XLSX && r.c1 < vg_core::MAX_COLS_XLSX
}

/// A1 text of a range.
fn a1(r: &CellRange) -> String {
    Rect {
        r0: r.r0.min(u64::from(u32::MAX)) as u32,
        c0: r.c0,
        r1: r.r1.min(u64::from(u32::MAX)) as u32,
        c1: r.c1,
    }
    .to_a1()
}

fn esc(s: &str) -> String {
    let mut v = Vec::new();
    push_xml_attr(&mut v, s);
    String::from_utf8(v).unwrap_or_default()
}

/// The parts of the pivots of a save.
#[derive(Default)]
pub(crate) struct PivotParts {
    /// (path, bytes).
    pub files: Vec<(String, Vec<u8>)>,
    /// Per sheet part number: its `<Relationship>` elements.
    pub sheet_rels: Vec<(usize, String)>,
    /// Number of cache definitions (numbered 1..=n; `cacheId` = number).
    pub caches: usize,
    /// (part name with leading `/`, content type).
    pub types: Vec<(String, &'static str)>,
    /// Pivots that could not be written, by name.
    pub failed: Vec<String>,
}

/// Builds the pivot parts: `sheets` gives, per worksheet part (number, first free relationship
/// number), its pivots.
pub(crate) fn build_pivots(sheets: &[(usize, usize, &[SheetPivot])]) -> PivotParts {
    let mut out = PivotParts::default();
    let mut cache_no: FxHashMap<*const FilePivotCache, usize> = FxHashMap::default();
    let mut table_no = 0usize;
    for (sheet, first_rid, pivots) in sheets {
        let mut rid = *first_rid;
        for p in pivots.iter() {
            let Some((table, no)) = out.one(p, &mut cache_no) else {
                out.failed.push(p.model.name.clone());
                continue;
            };
            table_no += 1;
            let t = table_no;
            out.files
                .push((format!("xl/pivotTables/pivotTable{t}.xml"), table));
            out.files.push((
                format!("xl/pivotTables/_rels/pivotTable{t}.xml.rels"),
                rels_xml(&format!(
                    "<Relationship Id=\"rId1\" Type=\"{NS_R}/pivotCacheDefinition\" Target=\"../pivotCache/pivotCacheDefinition{no}.xml\"/>"
                )),
            ));
            out.types
                .push((format!("/xl/pivotTables/pivotTable{t}.xml"), CT_PIVOT_TABLE));
            out.sheet_rels.push((
                *sheet,
                format!(
                    "<Relationship Id=\"rId{rid}\" Type=\"{NS_R}/pivotTable\" Target=\"../pivotTables/pivotTable{t}.xml\"/>"
                ),
            ));
            rid += 1;
        }
    }
    out
}

/// The empty records part of a new cache.
fn empty_records() -> Vec<u8> {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<pivotCacheRecords xmlns=\"{NS_MAIN}\" xmlns:r=\"{NS_R}\" count=\"0\"/>").into_bytes()
}

fn rels_xml(body: &str) -> Vec<u8> {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{body}</Relationships>").into_bytes()
}

impl PivotParts {
    /// The table part of `p` and the number of its cache (writing the cache when it is new).
    fn one(
        &mut self,
        p: &SheetPivot,
        cache_no: &mut FxHashMap<*const FilePivotCache, usize>,
    ) -> Option<(Vec<u8>, usize)> {
        match &p.file {
            Some(f) => {
                let key = Arc::as_ptr(&f.cache);
                if let Some(&no) = cache_no.get(&key) {
                    return Some((file_table(f, &p.model, no)?, no));
                }
                let no = self.caches + 1;
                let table = file_table(f, &p.model, no)?;
                let def = file_cache(f, &p.model)?;
                self.caches = no;
                cache_no.insert(key, no);
                let rec = f
                    .cache
                    .records
                    .as_ref()
                    .map(|r| (f.cache.records_rid.clone(), r.to_vec()));
                self.push_cache(no, def, rec);
                Some((table, no))
            }
            None => {
                let layout = p.layout.as_deref()?;
                let no = self.caches + 1;
                let def = new_cache(&p.model, layout)?.into_bytes();
                let table = new_table(&p.model, layout, no)?.into_bytes();
                self.caches = no;
                self.push_cache(no, def, Some((Some("rId1".to_string()), empty_records())));
                Some((table, no))
            }
        }
    }

    fn push_cache(&mut self, no: usize, def: Vec<u8>, records: Option<(Option<String>, Vec<u8>)>) {
        self.files
            .push((format!("xl/pivotCache/pivotCacheDefinition{no}.xml"), def));
        self.types.push((
            format!("/xl/pivotCache/pivotCacheDefinition{no}.xml"),
            CT_PIVOT_CACHE,
        ));
        if let Some((Some(rid), rec)) = records {
            self.files
                .push((format!("xl/pivotCache/pivotCacheRecords{no}.xml"), rec));
            self.types.push((
                format!("/xl/pivotCache/pivotCacheRecords{no}.xml"),
                CT_PIVOT_RECORDS,
            ));
            self.files.push((
                format!("xl/pivotCache/_rels/pivotCacheDefinition{no}.xml.rels"),
                rels_xml(&format!(
                    "<Relationship Id=\"{}\" Type=\"{NS_R}/pivotCacheRecords\" Target=\"pivotCacheRecords{no}.xml\"/>",
                    esc(&rid)
                )),
            ));
        }
    }
}

/// The table part of a file's pivot: its `cacheId` renumbered, its location moved.
fn file_table(f: &FilePivot, model: &Pivot, cache_id: usize) -> Option<Vec<u8>> {
    if !fits(&model.location) {
        return None;
    }
    let id = cache_id.to_string();
    let loc = a1(&model.location);
    let mut edits: Vec<ElementEdit<'_>> = Vec::new();
    let root = [("cacheId", Some(id.as_str()))];
    edits.push((b"pivotTableDefinition", &root));
    let at = [("ref", Some(loc.as_str()))];
    if model.location != f.model.location {
        edits.push((b"location", &at));
    }
    edit_elements(&f.xml, &edits)
}

/// The cache definition of a file's pivot, its source moved when it did.
fn file_cache(f: &FilePivot, model: &Pivot) -> Option<Vec<u8>> {
    match (&model.source, &f.cache.source) {
        (PivotSource::Range(now), _) if !fits(&now.range) => None,
        (PivotSource::Range(now), PivotSource::Range(was)) if now != was => {
            let r = a1(&now.range);
            edit_elements(
                &f.cache.def,
                &[
                    (b"pivotCacheDefinition", &[("refreshOnLoad", Some("1"))]),
                    (
                        b"worksheetSource",
                        &[
                            ("ref", Some(r.as_str())),
                            ("sheet", Some(now.sheet.as_str())),
                        ],
                    ),
                ],
            )
        }
        _ => Some(f.cache.def.to_vec()),
    }
}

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

/// The cache definition of a new pivot (no records; refreshed when the file is opened).
fn new_cache(model: &Pivot, layout: &PivotLayout) -> Option<String> {
    let source = match &model.source {
        PivotSource::Range(r) if !fits(&r.range) => return None,
        PivotSource::Range(r) => format!(
            "<worksheetSource ref=\"{}\" sheet=\"{}\"/>",
            a1(&r.range),
            esc(&r.sheet)
        ),
        PivotSource::Named(n) => format!("<worksheetSource name=\"{}\"/>", esc(n)),
    };
    let mut fields = String::new();
    for (i, name) in model.fields.iter().enumerate() {
        let items = match layout.items_of(i as u32) {
            Some(it) => shared_items(&it.items),
            None => "<sharedItems/>".to_string(),
        };
        fields.push_str(&format!(
            "<cacheField name=\"{}\" numFmtId=\"0\">{items}</cacheField>",
            esc(name)
        ));
    }
    Some(format!(
        "{XML_DECL}<pivotCacheDefinition xmlns=\"{NS_MAIN}\" xmlns:r=\"{NS_R}\" r:id=\"rId1\" refreshOnLoad=\"1\" createdVersion=\"6\" refreshedVersion=\"6\" minRefreshableVersion=\"3\" recordCount=\"0\"><cacheSource type=\"worksheet\">{source}</cacheSource><cacheFields count=\"{}\">{fields}</cacheFields></pivotCacheDefinition>",
        model.fields.len()
    ))
}

/// `<i>` elements for a list of tuples: `r` repeats the leading items of the previous one,
/// `data(j)` is the value field of line `j` (written when not 0).
fn item_lines(tuples: &[Vec<u32>], data: &dyn Fn(usize) -> usize, out: &mut String) {
    for (j, t) in tuples.iter().enumerate() {
        let r = if j == 0 {
            0
        } else {
            tuples[j - 1]
                .iter()
                .zip(t)
                .take_while(|(a, b)| a == b)
                .count()
        };
        let r = r.min(t.len().saturating_sub(1));
        out.push_str("<i");
        if r > 0 {
            out.push_str(&format!(" r=\"{r}\""));
        }
        let k = data(j);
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
    }
}

/// The table definition of a new pivot, in tabular form without subtotals (the layout of
/// the cells written into the sheet).
fn new_table(model: &Pivot, layout: &PivotLayout, cache_id: usize) -> Option<String> {
    let spec = model.spec.as_ref()?;
    if !fits(&model.location) {
        return None;
    }
    let nv = spec.values.len();
    let nc = spec.cols.len();
    let mut s = String::with_capacity(4096);
    s.push_str(XML_DECL);
    s.push_str(&format!(
        "<pivotTableDefinition xmlns=\"{NS_MAIN}\" name=\"{}\" cacheId=\"{cache_id}\" applyNumberFormats=\"0\" applyBorderFormats=\"0\" applyFontFormats=\"0\" applyPatternFormats=\"0\" applyAlignmentFormats=\"0\" applyWidthHeightFormats=\"1\" dataCaption=\"Values\" updatedVersion=\"6\" minRefreshableVersion=\"3\" useAutoFormatting=\"1\" itemPrintTitles=\"1\" createdVersion=\"6\" indent=\"0\" compact=\"0\" compactData=\"0\" outline=\"1\" outlineData=\"1\" multipleFieldFilters=\"0\">",
        esc(&model.name)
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
    // Fields.
    s.push_str(&format!("<pivotFields count=\"{}\">", model.fields.len()));
    for i in 0..model.fields.len() as u32 {
        let axis = if spec.rows.contains(&i) {
            Some("axisRow")
        } else if spec.cols.contains(&i) {
            Some("axisCol")
        } else if spec.filters.iter().any(|f| f.field == i) {
            Some("axisPage")
        } else {
            None
        };
        s.push_str("<pivotField");
        if let Some(a) = axis {
            s.push_str(&format!(" axis=\"{a}\""));
        }
        if spec.values.iter().any(|v| v.field == i) {
            s.push_str(" dataField=\"1\"");
        }
        let items = layout.items_of(i).filter(|_| axis.is_some());
        if items.is_some_and(|it| it.hidden.iter().filter(|h| **h).count() > 0) {
            s.push_str(" multipleItemSelectionAllowed=\"1\"");
        }
        s.push_str(" compact=\"0\" outline=\"0\" showAll=\"0\" defaultSubtotal=\"0\"");
        match items {
            Some(it) => {
                s.push_str(&format!("><items count=\"{}\">", it.items.len()));
                for (k, h) in it.hidden.iter().enumerate() {
                    if *h {
                        s.push_str(&format!("<item h=\"1\" x=\"{k}\"/>"));
                    } else {
                        s.push_str(&format!("<item x=\"{k}\"/>"));
                    }
                }
                s.push_str("</items></pivotField>");
            }
            None => s.push_str("/>"),
        }
    }
    s.push_str("</pivotFields>");
    // Rows.
    if !spec.rows.is_empty() {
        s.push_str(&format!("<rowFields count=\"{}\">", spec.rows.len()));
        for f in &spec.rows {
            s.push_str(&format!("<field x=\"{f}\"/>"));
        }
        s.push_str("</rowFields>");
        s.push_str(&format!(
            "<rowItems count=\"{}\">",
            layout.row_tuples.len() + 1
        ));
        item_lines(&layout.row_tuples, &|_| 0, &mut s);
        s.push_str("<i t=\"grand\"><x/></i></rowItems>");
    } else {
        s.push_str("<rowItems count=\"1\"><i/></rowItems>");
    }
    // Columns (the values are an extra, innermost column field when there are several).
    let mut col_fields: Vec<i64> = spec.cols.iter().map(|&c| i64::from(c)).collect();
    if nv > 1 {
        col_fields.push(-2);
    }
    if !col_fields.is_empty() {
        s.push_str(&format!("<colFields count=\"{}\">", col_fields.len()));
        for f in &col_fields {
            s.push_str(&format!("<field x=\"{f}\"/>"));
        }
        s.push_str("</colFields>");
    }
    let mut cols = String::new();
    let n = if nv > 1 {
        let all: Vec<Vec<u32>> = layout
            .col_tuples
            .iter()
            .flat_map(|t| {
                (0..nv as u32).map(move |k| {
                    let mut tk = t.clone();
                    tk.push(k);
                    tk
                })
            })
            .collect();
        item_lines(&all, &|j| j % nv, &mut cols);
        let mut m = all.len();
        if nc > 0 {
            for k in 0..nv {
                m += 1;
                if k == 0 {
                    cols.push_str("<i t=\"grand\"><x/></i>");
                } else {
                    cols.push_str(&format!("<i t=\"grand\" i=\"{k}\"><x v=\"{k}\"/></i>"));
                }
            }
        }
        m
    } else if nc > 0 {
        item_lines(&layout.col_tuples, &|_| 0, &mut cols);
        let mut m = layout.col_tuples.len();
        if nv == 1 {
            cols.push_str("<i t=\"grand\"><x/></i>");
            m += 1;
        }
        m
    } else {
        cols.push_str("<i/>");
        1
    };
    s.push_str(&format!("<colItems count=\"{n}\">{cols}</colItems>"));
    // Filters.
    if !spec.filters.is_empty() {
        s.push_str(&format!("<pageFields count=\"{}\">", spec.filters.len()));
        for f in &spec.filters {
            s.push_str(&format!("<pageField fld=\"{}\" hier=\"-1\"", f.field));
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
        for v in &spec.values {
            let name = model.fields.get(v.field as usize)?;
            s.push_str(&format!(
                "<dataField name=\"{}\" fld=\"{}\"",
                esc(&v.agg.caption(name)),
                v.field
            ));
            if v.agg != PivotAgg::Sum {
                s.push_str(&format!(" subtotal=\"{}\"", v.agg.xlsx()));
            }
            s.push_str(" baseField=\"0\" baseItem=\"0\"/>");
        }
        s.push_str("</dataFields>");
    }
    s.push_str("<pivotTableStyleInfo name=\"PivotStyleLight16\" showRowHeaders=\"1\" showColHeaders=\"1\" showRowStripes=\"0\" showColStripes=\"0\" showLastColumn=\"1\"/>");
    s.push_str("</pivotTableDefinition>");
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_elements_sets_adds_and_removes() {
        let xml = br#"<a xmlns:r="x" r:id="rId1" k="1"><b ref="A1"/><b ref="B2"></b><c>t &amp; u</c></a>"#;
        let out = edit_elements(
            xml,
            &[
                (b"a", &[("id", None), ("k", Some("2")), ("n", Some("<"))]),
                (b"b", &[("ref", Some("C3"))]),
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"<a xmlns:r="x" k="2" n="&lt;"><b ref="C3"/><b ref="B2"></b><c>t &amp; u</c></a>"#
        );
        assert!(edit_elements(b"<a><b></a>", &[]).is_none());
    }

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
        item_lines(&[vec![0, 0], vec![0, 1], vec![1, 0]], &|_| 0, &mut s);
        assert_eq!(
            s,
            "<i><x/><x/></i><i r=\"1\"><x v=\"1\"/></i><i><x v=\"1\"/><x/></i>"
        );
    }
}
