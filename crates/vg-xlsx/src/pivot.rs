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
//! What a table definition says is read into a [`vg_core::PivotSpec`] by `crate::pivot_spec`;
//! new pivots are written from their model and layout by `crate::pivot_write`.
use crate::keep::Rect;
use crate::opc::Package;
use crate::pivot_carry::PivotCarry;
use crate::pivot_spec::{parse_cache, parse_table, spec_of, CacheDef, Formats};
use crate::pivot_write::{new_cache, new_table};
use crate::util::push_xml_attr;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vg_core::{CellRange, ChartRef, Pivot, PivotLayout, PivotSource};

pub(crate) const CT_PIVOT_TABLE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml";
pub(crate) const CT_PIVOT_CACHE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml";
pub(crate) const CT_PIVOT_RECORDS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheRecords+xml";
pub(crate) const NS_MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
pub(crate) const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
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
    /// Its style, when the file defines it (style definitions are not carried over).
    pub custom_style: Option<String>,
    /// The file's own number formats, by id.
    pub(crate) num_fmts: Vec<(u32, Arc<str>)>,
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
    /// What a pivot that replaces one of the file keeps of it ([`FilePivot::carry`]).
    pub carry: Option<Arc<PivotCarry>>,
}

impl SheetPivot {
    /// Whether it has cell formats that refer to the workbook's differential formats.
    pub(crate) fn uses_dxfs(&self) -> bool {
        let formats = |b: &[u8]| memchr::memmem::find(b, b"dxfId=").is_some();
        self.file.as_ref().is_some_and(|f| formats(&f.xml))
            || self
                .carry
                .as_ref()
                .is_some_and(|c| formats(c.formats.as_bytes()))
    }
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
    formats: &Formats<'_>,
    cap: &mut u64,
) -> SheetPivots {
    let mut out = SheetPivots::default();
    let rels = pkg.rels(sheet_part).unwrap_or_default();
    for rel in rels.iter().filter(|r| r.is("pivotTable") && !r.external) {
        match read_one(pkg, &rel.target, sheet_name, caches, formats, cap) {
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
    formats: &Formats<'_>,
    cap: &mut u64,
) -> Option<(Arc<FilePivotCache>, Arc<CacheFields>)> {
    let def = read_part(pkg, part, 16 << 20, cap)?;
    let c = parse_cache(&def, formats.date)?;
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
    formats: &Formats<'_>,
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
        let c = read_cache(pkg, &cache_part, sheet_name, formats, cap);
        caches.insert(cache_part.clone(), c);
    }
    let (cache, fields) = caches.get(&cache_part)?.clone()?;
    let location = rect_range(t.location?);
    let page_rows = if t.row_page_count > 0 {
        let above = location.r0.min(u64::from(u32::MAX)) as u32;
        t.row_page_count.saturating_add(1).min(above)
    } else {
        0
    };
    let mut spec = spec_of(&t, &fields.0, formats);
    let names = fields.0.source_names();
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
        custom_style: t.custom_style,
        num_fmts: formats.styles.custom_numfmts.clone(),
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
pub(crate) fn fits(r: &CellRange) -> bool {
    r.r1 < vg_core::MAX_ROWS_XLSX && r.c1 < vg_core::MAX_COLS_XLSX
}

/// A1 text of a range.
pub(crate) fn a1(r: &CellRange) -> String {
    Rect {
        r0: r.r0.min(u64::from(u32::MAX)) as u32,
        c0: r.c0,
        r1: r.r1.min(u64::from(u32::MAX)) as u32,
        c1: r.c1,
    }
    .to_a1()
}

pub(crate) fn esc(s: &str) -> String {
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

/// What the parts of new pivots take from the workbook being written.
pub(crate) struct FormatIds<'a> {
    /// The id a number format code has in the styles part.
    pub id: &'a dyn Fn(&str) -> u32,
    pub date: vg_core::DateSystem,
}

/// Builds the pivot parts: `sheets` gives, per worksheet part (number, first free relationship
/// number), its pivots; `ids` the workbook's number formats.
pub(crate) fn build_pivots(
    sheets: &[(usize, usize, &[SheetPivot])],
    ids: &FormatIds<'_>,
) -> PivotParts {
    let mut out = PivotParts::default();
    let mut cache_no: FxHashMap<*const FilePivotCache, usize> = FxHashMap::default();
    let mut table_no = 0usize;
    for (sheet, first_rid, pivots) in sheets {
        let mut rid = *first_rid;
        for p in pivots.iter() {
            let Some((table, no)) = out.one(p, &mut cache_no, ids) else {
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
        ids: &FormatIds<'_>,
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
                let carry = p.carry.as_deref();
                let def = new_cache(&p.model, layout, carry, ids)?.into_bytes();
                let table = new_table(&p.model, layout, carry, no, ids.id)?.into_bytes();
                self.caches = no;
                let records = (!carry.is_some_and(|c| c.no_records))
                    .then(|| (Some("rId1".to_string()), empty_records()));
                self.push_cache(no, def, records);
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
}
