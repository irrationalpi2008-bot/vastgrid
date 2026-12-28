//! Excel tables (`xl/tables/tableN.xml`, ListObjects): reading a table part into a
//! [`ListObject`], writing one back, and the file dialect of structured references.
//!
//! What is kept: the name (`displayName`, which formulas use), the range, header and totals
//! row counts, every column's name, calculated-column formula and totals-row function, label
//! and formula, the `dxf` ids of its column and table formatting (`dataDxfId`,
//! `headerRowDxfId`, `totalsRowDxfId` and the table-level border ids; the `<dxf>` styles they
//! name are kept with the conditional formats' ones, see `KeptParts::dxfs`), whether the table
//! has an AutoFilter with its filter and sort settings (`filterColumn`, `sortState`: kept as XML
//! text, attached to column indices that follow column edits), and its table style
//! (`tableStyleInfo`). What is not: filter settings with extensions (`extLst`) or that name a
//! column the table does not have, XML mappings and query tables (tables fed by a data
//! connection are not exposed at all); these are reported by `dropped_on_save`.
use crate::opc::{attr, truthy, xml_err, xml_reader};
use crate::shift::{restore_xlfn, skip_bracket, strip_xlfn};
use crate::util::{decode_text, decode_x_escapes, push_ooxml_text, push_xml_attr};
use quick_xml::events::{BytesStart, Event};
use std::io::Read;
use vg_core::{
    CellRange, FilterColumn, ListColumn, ListDxfs, ListFilter, ListObject, ListStyle, Result,
    SheetId, SortCondition, SortState,
};

/// The attributes of `e` except `skip`, unescaped, in file order. Namespace declarations and
/// prefixed attributes (extensions such as `xr:uid`) are left out: they would not be written
/// back with their prefix, and Excel treats them as optional.
fn attrs_except(e: &BytesStart, skip: &[&str]) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .filter_map(|a| {
            let key = a.key.as_ref();
            if key == b"xmlns" || key.contains(&b':') {
                return None;
            }
            let k = String::from_utf8_lossy(key).into_owned();
            let v = a.unescape_value().ok()?.into_owned();
            (!skip.contains(&k.as_str())).then_some((k, v))
        })
        .collect()
}

fn push_attrs(out: &mut Vec<u8>, attrs: &[(String, String)]) {
    for (k, v) in attrs {
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        out.push(b' ');
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b"=\"");
        push_xml_attr(out, v);
        out.push(b'"');
    }
}

/// Reads the children of the element just opened up to its end tag and returns them as XML
/// text; None when they hold an `extLst` (its namespaces would be lost) or are not well formed.
fn capture_children<R: Read>(
    x: &mut quick_xml::Reader<std::io::BufReader<R>>,
    main: Option<&str>,
) -> Result<Option<String>> {
    let mut w = quick_xml::Writer::new(Vec::new());
    let mut depth = 0usize;
    let mut buf = Vec::new();
    let mut ok = true;
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        // Elements are rewritten without the prefix of the main namespace (the output uses
        // it as the default one); elements of any other namespace make the setting
        // unsupported.
        let rewrite = |e: &BytesStart| -> Option<BytesStart<'static>> {
            let prefix = e
                .name()
                .prefix()
                .map(|p| String::from_utf8_lossy(p.as_ref()).into_owned());
            let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
            // A default namespace redeclared on an element makes it (and its children)
            // foreign.
            let redeclares = e.attributes().flatten().any(|a| a.key.as_ref() == b"xmlns");
            if prefix.as_deref() != main || local == "extLst" || redeclares {
                return None;
            }
            let mut out = BytesStart::new(local);
            for (k, v) in attrs_except(e, &[]) {
                out.push_attribute((k.as_str(), v.as_str()));
            }
            Some(out)
        };
        let out = match &ev {
            Event::Start(e) => {
                depth += 1;
                rewrite(e).map(Event::Start)
            }
            Event::Empty(e) => rewrite(e).map(Event::Empty),
            Event::End(e) => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                Some(Event::End(quick_xml::events::BytesEnd::new(local)))
            }
            Event::Eof => return Ok(None),
            other => Some(other.clone().into_owned()),
        };
        match out {
            Some(o) if ok => {
                if w.write_event(o).is_err() {
                    ok = false;
                }
            }
            Some(_) => {}
            None => ok = false,
        }
        buf.clear();
    }
    Ok(ok.then(|| String::from_utf8(w.into_inner()).ok()).flatten())
}

/// A table part as read: the table, or why it is not exposed.
pub(crate) enum ReadTable {
    Table {
        table: Box<ListObject>,
        /// Parts of it the writer will not keep ("filter settings").
        lost: Vec<&'static str>,
    },
    /// A table the writer cannot keep (a query table, an XML-mapped table, a broken part).
    Dropped(String),
}

/// Parses `A1:C9` (or a single cell) into a range.
pub(crate) fn parse_range(s: &str) -> Option<CellRange> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    let (r0, c0) = crate::util::parse_cell_ref(a.trim().as_bytes())?;
    let (r1, c1) = crate::util::parse_cell_ref(b.trim().as_bytes())?;
    Some(CellRange {
        r0: r0.min(r1),
        c0: c0.min(c1),
        r1: r0.max(r1),
        c1: c0.max(c1),
    })
}

/// A `dxfId` attribute value: the index of a `<dxf>`; None when absent or not a number.
fn dxf_id(v: Option<String>) -> Option<u32> {
    v.and_then(|v| v.trim().parse::<u32>().ok())
}

/// ` name="id"` for a differential format that the workbook has (`id < dxf_count`).
fn push_dxf(out: &mut Vec<u8>, name: &str, id: Option<u32>, dxf_count: usize) {
    if let Some(id) = id.filter(|&i| (i as usize) < dxf_count) {
        out.extend_from_slice(format!(" {name}=\"{id}\"").as_bytes());
    }
}

fn count(v: Option<String>, default: u32) -> u32 {
    v.and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default)
        .min(1)
}

/// Reads one table part of the sheet `sheet`.
pub(crate) fn read_table<R: Read>(r: R, sheet: SheetId) -> Result<ReadTable> {
    #[derive(PartialEq)]
    enum In {
        None,
        Calc,
        Totals,
    }
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut t = ListObject {
        name: String::new(),
        sheet,
        range: CellRange {
            r0: 0,
            c0: 0,
            r1: 0,
            c1: 0,
        },
        header_rows: 1,
        totals_rows: 0,
        columns: Vec::new(),
        auto_filter: false,
        filter: Default::default(),
        removed_columns: Vec::new(),
        style: None,
        dxfs: Default::default(),
    };
    let mut kind: Option<String> = None;
    let mut range_ok = false;
    let mut lost = Vec::new();
    let mut inside = In::None;
    let mut text = Vec::new();
    let mut main: Option<String> = None;
    let mut sort: Option<SortState> = None;
    let mut in_sort = false;
    let mut sort_bad = false;
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let start = matches!(ev, Event::Start(_));
                match e.local_name().as_ref() {
                    b"table" => {
                        main = e
                            .name()
                            .prefix()
                            .map(|p| String::from_utf8_lossy(p.as_ref()).into_owned());
                        t.name = attr(e, b"displayName")
                            .or_else(|| attr(e, b"name"))
                            .unwrap_or_default();
                        if let Some(r) = attr(e, b"ref").as_deref().and_then(parse_range) {
                            t.range = r;
                            range_ok = true;
                        }
                        t.header_rows = count(attr(e, b"headerRowCount"), 1);
                        t.totals_rows = count(attr(e, b"totalsRowCount"), 0);
                        kind = attr(e, b"tableType");
                        let d = |k: &[u8]| dxf_id(attr(e, k));
                        t.dxfs = ListDxfs {
                            header_row: d(b"headerRowDxfId"),
                            data: d(b"dataDxfId"),
                            totals_row: d(b"totalsRowDxfId"),
                            header_row_border: d(b"headerRowBorderDxfId"),
                            table_border: d(b"tableBorderDxfId"),
                            totals_row_border: d(b"totalsRowBorderDxfId"),
                        };
                    }
                    b"autoFilter" => t.auto_filter = true,
                    b"filterColumn" => {
                        let col = attr(e, b"colId").and_then(|v| v.trim().parse::<u32>().ok());
                        let xml = if start {
                            capture_children(&mut x, main.as_deref())?
                        } else {
                            Some(String::new())
                        };
                        match (col, xml) {
                            (Some(col), Some(xml)) => t.filter.columns.push(FilterColumn {
                                col,
                                attrs: attrs_except(e, &["colId"]),
                                xml,
                            }),
                            _ => lost.push("a filter setting (unsupported or malformed)"),
                        }
                    }
                    b"sortState" => {
                        sort = Some(SortState {
                            attrs: attrs_except(e, &["ref"]),
                            conditions: Vec::new(),
                        });
                        in_sort = start;
                    }
                    b"sortCondition" if in_sort || sort.is_some() => {
                        let c = attr(e, b"ref")
                            .as_deref()
                            .and_then(parse_range)
                            .and_then(|r| r.c0.checked_sub(t.range.c0));
                        match (c, sort.as_mut()) {
                            (Some(col), Some(s)) => s.conditions.push(SortCondition {
                                col,
                                attrs: attrs_except(e, &["ref"]),
                            }),
                            _ => sort_bad = true,
                        }
                    }
                    b"tableColumn" => t.columns.push(ListColumn {
                        name: decode_x_escapes(&attr(e, b"name").unwrap_or_default()).into_owned(),
                        formula: None,
                        totals_function: attr(e, b"totalsRowFunction"),
                        totals_label: attr(e, b"totalsRowLabel")
                            .map(|s| decode_x_escapes(&s).into_owned()),
                        totals_formula: None,
                        aliases: Vec::new(),
                        header_dxf: dxf_id(attr(e, b"headerRowDxfId")),
                        data_dxf: dxf_id(attr(e, b"dataDxfId")),
                        totals_dxf: dxf_id(attr(e, b"totalsRowDxfId")),
                    }),
                    b"calculatedColumnFormula" if start => {
                        inside = In::Calc;
                        text.clear();
                    }
                    b"totalsRowFormula" if start => {
                        inside = In::Totals;
                        text.clear();
                    }
                    b"xmlColumnPr" => kind = Some("xml".into()),
                    b"tableStyleInfo" => {
                        let flag = |k: &[u8]| truthy(attr(e, k));
                        t.style = Some(ListStyle {
                            name: attr(e, b"name"),
                            first_column: flag(b"showFirstColumn"),
                            last_column: flag(b"showLastColumn"),
                            row_stripes: flag(b"showRowStripes"),
                            column_stripes: flag(b"showColumnStripes"),
                        });
                    }
                    _ => {}
                }
            }
            Event::Text(ref s) if inside != In::None => {
                if text.len() < crate::book::MAX_TEXT_BYTES {
                    text.extend_from_slice(s.as_ref());
                }
            }
            Event::End(ref e) => match e.local_name().as_ref() {
                b"sortState" => in_sort = false,
                b"calculatedColumnFormula" | b"totalsRowFormula" => {
                    let f = strip_xlfn(decode_text(&text).trim());
                    if let Some(c) = t.columns.last_mut() {
                        match inside {
                            In::Calc => c.formula = Some(f),
                            In::Totals => c.totals_formula = Some(f),
                            In::None => {}
                        }
                    }
                    inside = In::None;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    let name = if t.name.is_empty() {
        "(unnamed)".to_string()
    } else {
        t.name.clone()
    };
    match kind.as_deref() {
        None | Some("worksheet") => {}
        Some("xml") => return Ok(ReadTable::Dropped(format!("XML-mapped table '{name}'"))),
        Some(_) => return Ok(ReadTable::Dropped(format!("query table '{name}'"))),
    }
    if !range_ok
        || t.name.is_empty()
        || t.columns.len() as u64 != t.range.cols() as u64
        || t.range.rows() <= (t.header_rows + t.totals_rows) as u64
    {
        return Ok(ReadTable::Dropped(format!(
            "Excel table '{name}' (its definition is invalid)"
        )));
    }
    // Settings of a column the table does not have cannot be kept.
    let n = t.columns.len() as u32;
    let before = t.filter.columns.len();
    t.filter.columns.retain(|f| f.col < n);
    if t.filter.columns.len() != before {
        lost.push("a filter setting (it names a missing column)");
    }
    if let Some(s) = sort {
        let fits = s.conditions.iter().all(|c| c.col < n);
        if sort_bad || !fits || s.conditions.is_empty() {
            lost.push("sort settings (unsupported or malformed)");
        } else {
            t.filter.sort = Some(s);
        }
    }
    Ok(ReadTable::Table {
        table: Box::new(t),
        lost,
    })
}

/// A1 text of a range.
fn push_range(out: &mut Vec<u8>, r: CellRange) {
    let cell = |out: &mut Vec<u8>, row: u64, col: u32| {
        crate::util::push_col_name(out, col);
        out.extend_from_slice(itoa::Buffer::new().format(row + 1).as_bytes());
    };
    cell(out, r.r0, r.c0);
    if (r.r0, r.c0) != (r.r1, r.c1) {
        out.push(b':');
        cell(out, r.r1, r.c1);
    }
}

/// `_xHHHH_`-escaped (control characters and line breaks, as Excel writes header names that
/// hold them) and XML-escaped attribute text.
fn push_name_attr(out: &mut Vec<u8>, s: &str) {
    let mut tmp = String::with_capacity(s.len());
    for (i, c) in s.char_indices() {
        if c.is_control() {
            tmp.push_str(&format!("_x{:04X}_", c as u32));
        } else if c == '_' && crate::util::escape_at(s.as_bytes(), i).is_some() {
            // An underscore that would read as the start of an escape.
            tmp.push_str("_x005F_");
        } else {
            tmp.push(c);
        }
    }
    push_xml_attr(out, &tmp);
}

/// A formula of the table (calculated column, totals row) in the file dialect.
fn push_formula(out: &mut Vec<u8>, f: &str, table: &str) {
    let f = f.strip_prefix('=').unwrap_or(f);
    let f = restore_xlfn(&strip_xlfn(f));
    push_ooxml_text(out, &file_structured(&f, Some(table)));
}

/// `<autoFilter>` over `f`, of which a sort sorts the rows `sorted`.
fn push_auto_filter(b: &mut Vec<u8>, f: CellRange, sorted: (u64, u64), settings: &ListFilter) {
    b.extend_from_slice(b"<autoFilter ref=\"");
    push_range(b, f);
    b.push(b'"');
    let n = f.cols();
    let cols: Vec<&FilterColumn> = settings.columns.iter().filter(|c| c.col < n).collect();
    let sort = settings
        .sort
        .as_ref()
        .filter(|s| !s.conditions.is_empty() && s.conditions.iter().all(|c| c.col < n));
    if cols.is_empty() && sort.is_none() {
        b.extend_from_slice(b"/>");
        return;
    }
    b.push(b'>');
    for c in cols {
        b.extend_from_slice(b"<filterColumn colId=\"");
        b.extend_from_slice(itoa::Buffer::new().format(c.col).as_bytes());
        b.push(b'"');
        push_attrs(b, &c.attrs);
        if c.xml.is_empty() {
            b.extend_from_slice(b"/>");
        } else {
            b.push(b'>');
            b.extend_from_slice(c.xml.as_bytes());
            b.extend_from_slice(b"</filterColumn>");
        }
    }
    if let Some(s) = sort {
        let area = CellRange {
            r0: sorted.0,
            r1: sorted.1,
            ..f
        };
        b.extend_from_slice(b"<sortState");
        push_attrs(b, &s.attrs);
        b.extend_from_slice(b" ref=\"");
        push_range(b, area);
        b.extend_from_slice(b"\">");
        for c in &s.conditions {
            let col = CellRange {
                c0: f.c0 + c.col,
                c1: f.c0 + c.col,
                ..area
            };
            b.extend_from_slice(b"<sortCondition");
            push_attrs(b, &c.attrs);
            b.extend_from_slice(b" ref=\"");
            push_range(b, col);
            b.extend_from_slice(b"\"/>");
        }
        b.extend_from_slice(b"</sortState>");
    }
    b.extend_from_slice(b"</autoFilter>");
}

/// Whether all elements of a captured `<autoFilter>` are the schema's: the capture took the
/// prefix off those of other namespaces too.
fn only_filter_elements(raw: &[u8]) -> bool {
    const KNOWN: [&[u8]; 13] = [
        b"autoFilter",
        b"filterColumn",
        b"filters",
        b"filter",
        b"dateGroupItem",
        b"top10",
        b"customFilters",
        b"customFilter",
        b"dynamicFilter",
        b"colorFilter",
        b"iconFilter",
        b"sortState",
        b"sortCondition",
    ];
    let mut x = xml_reader(raw);
    let mut buf = Vec::new();
    loop {
        match x.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) if !KNOWN.contains(&e.local_name().as_ref()) => {
                return false
            }
            Ok(Event::Eof) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        buf.clear();
    }
}

/// The AutoFilter of a sheet itself (that of a table belongs to the table).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SheetFilter {
    /// The row of the filter buttons and those below it that are filtered.
    pub range: CellRange,
    pub settings: ListFilter,
}

/// Where lines are now, as [`crate::AxisRemap::rows`] says.
type Span<'a> = &'a dyn Fn(u32, u32) -> Option<(u32, u32)>;

impl SheetFilter {
    /// The place an element `<autoFilter>` is at.
    pub fn place(e: &BytesStart) -> Option<CellRange> {
        attr(e, b"ref").as_deref().and_then(parse_range)
    }

    /// How many columns it filters by (the settings of others only hide their buttons).
    pub fn criteria(&self) -> usize {
        let columns = &self.settings.columns;
        columns.iter().filter(|c| !c.xml.is_empty()).count()
    }

    /// Reads the element `<autoFilter>` that a [`crate::keep::RawCapture`] took. `Err`: it cannot
    /// be kept, with the place it is at if that can be read.
    pub fn read(raw: &[u8]) -> std::result::Result<SheetFilter, Option<CellRange>> {
        let mut x = xml_reader(raw);
        let mut buf = Vec::new();
        let mut range = None;
        let mut settings = ListFilter::default();
        loop {
            let ev = x.read_event_into(&mut buf).map_err(|_| range)?;
            let start = matches!(ev, Event::Start(_));
            match ev {
                Event::Start(ref e) | Event::Empty(ref e) => match e.local_name().as_ref() {
                    b"autoFilter" => {
                        range = SheetFilter::place(e);
                        if range.is_none() {
                            return Err(None);
                        }
                    }
                    b"filterColumn" => {
                        let col = attr(e, b"colId").and_then(|v| v.trim().parse::<u32>().ok());
                        let xml = if start {
                            capture_children(&mut x, None).map_err(|_| range)?
                        } else {
                            Some(String::new())
                        };
                        let (Some(col), Some(xml), Some(r)) = (col, xml, range) else {
                            return Err(range);
                        };
                        let attrs = attrs_except(e, &["colId"]);
                        // One that says nothing had what it says in an extension.
                        if col >= r.cols() || (xml.trim().is_empty() && attrs.is_empty()) {
                            return Err(range);
                        }
                        settings.columns.push(FilterColumn { col, attrs, xml });
                    }
                    b"sortState" => {
                        settings.sort = Some(SortState {
                            attrs: attrs_except(e, &["ref"]),
                            conditions: Vec::new(),
                        })
                    }
                    b"sortCondition" => {
                        let r = attr(e, b"ref").as_deref().and_then(parse_range);
                        if let (Some(s), Some(r), Some(all)) = (&mut settings.sort, r, range) {
                            s.conditions.push(SortCondition {
                                // (Past the last column when it is before the first.)
                                col: r.c0.checked_sub(all.c0).unwrap_or(u32::MAX),
                                attrs: attrs_except(e, &["ref"]),
                            });
                        }
                    }
                    _ => {}
                },
                Event::Eof => break,
                _ => {}
            }
            buf.clear();
        }
        let range = range.ok_or(None)?;
        if !only_filter_elements(raw) {
            return Err(Some(range));
        }
        // How the rows were sorted once changes nothing that is seen: no reason to give up.
        settings.sort = settings.sort.filter(|s| {
            !s.conditions.is_empty() && s.conditions.iter().all(|c| c.col < range.cols())
        });
        Ok(SheetFilter { range, settings })
    }

    /// The filter after rows and columns moved. `None`: the row of its buttons or all of its
    /// columns are gone. Settings of a deleted column go with it.
    pub fn remap(self, row: Span<'_>, col: Span<'_>) -> Option<SheetFilter> {
        let r = self.range;
        let (r0, _) = row(r.r0 as u32, r.r0 as u32)?;
        let (_, r1) = row(r.r0 as u32, r.r1 as u32)?;
        let (c0, c1) = col(r.c0, r.c1)?;
        let c1 = c1.min(vg_core::MAX_COLS_XLSX - 1);
        let r1 = r1.min(vg_core::MAX_ROWS_XLSX as u32 - 1);
        let place = |i: u32| col(r.c0 + i, r.c0 + i).map(|s| s.0 - c0);
        let mut settings = self.settings;
        settings.columns.retain_mut(|f| match place(f.col) {
            Some(i) => {
                f.col = i;
                true
            }
            None => false,
        });
        settings.sort = settings.sort.and_then(|mut s| {
            for c in &mut s.conditions {
                c.col = place(c.col)?;
            }
            Some(s)
        });
        Some(SheetFilter {
            range: CellRange {
                r0: u64::from(r0),
                c0,
                r1: u64::from(r1),
                c1,
            },
            settings,
        })
    }

    pub fn write(&self, b: &mut Vec<u8>) {
        let r = self.range;
        push_auto_filter(b, r, ((r.r0 + 1).min(r.r1), r.r1), &self.settings);
    }

    pub fn size(&self) -> usize {
        self.settings.columns.iter().map(|c| c.xml.len() + 64).sum()
    }
}

/// The XML of table part number `id` for `t` (whose column names are final).
///
/// `dxf_count` is how many `<dxf>` formats the output's styles part has: the table's `dxfId`
/// attributes are written when they name one of them and dropped otherwise.
pub(crate) fn table_xml(t: &ListObject, id: usize, dxf_count: usize) -> Vec<u8> {
    let mut b = Vec::with_capacity(512 + 64 * t.columns.len());
    b.extend_from_slice(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<table xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" id=\"",
    );
    b.extend_from_slice(itoa::Buffer::new().format(id).as_bytes());
    for key in [&b"\" name=\""[..], b"\" displayName=\""] {
        b.extend_from_slice(key);
        push_xml_attr(&mut b, &t.name);
    }
    b.extend_from_slice(b"\" ref=\"");
    push_range(&mut b, t.range);
    b.push(b'"');
    if t.header_rows == 0 {
        b.extend_from_slice(b" headerRowCount=\"0\"");
    }
    if t.totals_rows > 0 {
        b.extend_from_slice(b" totalsRowCount=\"1\"");
    } else {
        b.extend_from_slice(b" totalsRowShown=\"0\"");
    }
    let d = &t.dxfs;
    for (name, v) in [
        ("headerRowDxfId", d.header_row),
        ("dataDxfId", d.data),
        ("totalsRowDxfId", d.totals_row),
        ("headerRowBorderDxfId", d.header_row_border),
        ("tableBorderDxfId", d.table_border),
        ("totalsRowBorderDxfId", d.totals_row_border),
    ] {
        push_dxf(&mut b, name, v, dxf_count);
    }
    b.push(b'>');
    if t.auto_filter && t.header_rows > 0 {
        let mut f = t.range;
        f.r1 -= t.totals_rows as u64;
        // The sorted area: the data rows (the header and totals row stay out).
        let sorted = t.data_rows().unwrap_or((f.r0, f.r1));
        push_auto_filter(&mut b, f, sorted, &t.filter);
    }
    b.extend_from_slice(b"<tableColumns count=\"");
    b.extend_from_slice(itoa::Buffer::new().format(t.columns.len()).as_bytes());
    b.extend_from_slice(b"\">");
    for (i, c) in t.columns.iter().enumerate() {
        b.extend_from_slice(b"<tableColumn id=\"");
        b.extend_from_slice(itoa::Buffer::new().format(i + 1).as_bytes());
        b.extend_from_slice(b"\" name=\"");
        push_name_attr(&mut b, &c.name);
        b.push(b'"');
        push_dxf(&mut b, "dataDxfId", c.data_dxf, dxf_count);
        if t.header_rows > 0 {
            push_dxf(&mut b, "headerRowDxfId", c.header_dxf, dxf_count);
        }
        if t.totals_rows > 0 {
            push_dxf(&mut b, "totalsRowDxfId", c.totals_dxf, dxf_count);
            if let Some(f) = &c.totals_function {
                b.extend_from_slice(b" totalsRowFunction=\"");
                push_xml_attr(&mut b, f);
                b.push(b'"');
            }
            if let Some(l) = &c.totals_label {
                b.extend_from_slice(b" totalsRowLabel=\"");
                push_name_attr(&mut b, l);
                b.push(b'"');
            }
        }
        let calc = c.formula.as_deref().filter(|f| !f.trim().is_empty());
        let totals = c
            .totals_formula
            .as_deref()
            .filter(|f| !f.trim().is_empty() && t.totals_rows > 0);
        if calc.is_none() && totals.is_none() {
            b.extend_from_slice(b"/>");
            continue;
        }
        b.push(b'>');
        if let Some(f) = calc {
            b.extend_from_slice(b"<calculatedColumnFormula>");
            push_formula(&mut b, f, &t.name);
            b.extend_from_slice(b"</calculatedColumnFormula>");
        }
        if let Some(f) = totals {
            b.extend_from_slice(b"<totalsRowFormula>");
            push_formula(&mut b, f, &t.name);
            b.extend_from_slice(b"</totalsRowFormula>");
        }
        b.extend_from_slice(b"</tableColumn>");
    }
    b.extend_from_slice(b"</tableColumns>");
    if let Some(s) = &t.style {
        b.extend_from_slice(b"<tableStyleInfo");
        if let Some(n) = &s.name {
            b.extend_from_slice(b" name=\"");
            push_xml_attr(&mut b, n);
            b.push(b'"');
        }
        for (k, v) in [
            ("showFirstColumn", s.first_column),
            ("showLastColumn", s.last_column),
            ("showRowStripes", s.row_stripes),
            ("showColumnStripes", s.column_stripes),
        ] {
            b.extend_from_slice(format!(" {k}=\"{}\"", v as u8).as_bytes());
        }
        b.extend_from_slice(b"/>");
    }
    b.extend_from_slice(b"</table>");
    b
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '\\')
}

/// Rewrites the structured references of `f` into the form Excel stores in files: `[@Col]`
/// becomes `[[#This Row],[Col]]` (`[@]` is `[#This Row]`), and an unqualified reference gets
/// the name `table` of the table holding the formula when there is one. Strings, quoted sheet
/// names, external-workbook prefixes (`[1]Sheet1!A1`) and LAMBDA optional parameters
/// (`LAMBDA(x, [y], ...)`, `_xlpm.` names) are left alone.
pub(crate) fn file_structured<'a>(f: &'a str, table: Option<&str>) -> std::borrow::Cow<'a, str> {
    if !f.contains('[') {
        return std::borrow::Cow::Borrowed(f);
    }
    let b = f.as_bytes();
    let mut out = String::with_capacity(f.len() + 16);
    // Per open parenthesis: whether it is the argument list of a LAMBDA.
    let mut calls: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' => {
                let name: String = out
                    .chars()
                    .rev()
                    .take_while(|&c| is_name_char(c))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let bare = name.rsplit('.').next().unwrap_or("");
                calls.push(bare.eq_ignore_ascii_case("LAMBDA"));
                out.push('(');
                i += 1;
            }
            b')' => {
                calls.pop();
                out.push(')');
                i += 1;
            }
            q @ (b'"' | b'\'') => {
                let mut j = i + 1;
                while j < b.len() {
                    if b[j] == q {
                        if b.get(j + 1) == Some(&q) {
                            j += 2;
                            continue;
                        }
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                let j = j.min(b.len());
                out.push_str(&f[i..j]);
                i = j;
            }
            b'[' => {
                let j = skip_bracket(b, i).min(b.len());
                let group = &f[i..j];
                let after = f[j..].chars().next();
                let qualified = out.chars().next_back().is_some_and(is_name_char);
                let external = after.is_some_and(|c| is_name_char(c) || c == '!');
                let body = &group[1..group.len().max(2) - 1];
                let plain = !body.is_empty() && body.chars().all(is_name_char);
                // A LAMBDA's optional parameter: a plain `[name]` argument followed by more
                // arguments (the last one is the body), or a `_xlpm.` name.
                let param = !qualified
                    && plain
                    && (body
                        .get(..6)
                        .is_some_and(|p| p.eq_ignore_ascii_case("_xlpm."))
                        || calls.last() == Some(&true) && f[j..].trim_start().starts_with(','));
                if external || param || !group.ends_with(']') {
                    out.push_str(group);
                    i = j;
                    continue;
                }
                if !qualified {
                    if let Some(t) = table {
                        out.push_str(t);
                    }
                }
                match body.strip_prefix('@') {
                    Some(rest) if rest.trim().is_empty() => out.push_str("[#This Row]"),
                    Some(rest) if rest.trim_start().starts_with('[') => {
                        out.push_str("[[#This Row],");
                        out.push_str(rest.trim_start());
                        out.push(']');
                    }
                    Some(rest) => {
                        out.push_str("[[#This Row],[");
                        out.push_str(rest);
                        out.push_str("]]");
                    }
                    None => out.push_str(group),
                }
                i = j;
            }
            _ => {
                let len = f[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&f[i..i + len]);
                i += len;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_row_and_unqualified_references_get_the_file_form() {
        let t = Some("Sales");
        for (src, want) in [
            ("[@Qty]*2", "Sales[[#This Row],[Qty]]*2"),
            ("Sales[@Qty]", "Sales[[#This Row],[Qty]]"),
            ("Other[@[Unit Price]]", "Other[[#This Row],[Unit Price]]"),
            ("[@[A]:[B]]", "Sales[[#This Row],[A]:[B]]"),
            ("COUNTA(Sales[@])", "COUNTA(Sales[#This Row])"),
            ("SUM([Qty])", "SUM(Sales[Qty])"),
            ("SUM(Sales[[#Data],[Qty]])", "SUM(Sales[[#Data],[Qty]])"),
            ("Sales[Price '[USD']]", "Sales[Price '[USD']]"),
            ("[@It''s]", "Sales[[#This Row],[It''s]]"),
            ("\"[@x]\"&[1]Sheet1!A1", "\"[@x]\"&[1]Sheet1!A1"),
            ("'[1]Sheet 1'!A1", "'[1]Sheet 1'!A1"),
            ("A1+1", "A1+1"),
        ] {
            assert_eq!(file_structured(src, t), want, "{src}");
        }
        // Outside every table an unqualified reference stays as it is (it is #REF!).
        assert_eq!(file_structured("[@Qty]", None), "[[#This Row],[Qty]]");
    }

    #[test]
    fn table_parts_parse() {
        let xml = r#"<?xml version="1.0"?>
<table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="3" name="Table3" displayName="Sales" ref="B2:D6" totalsRowCount="1">
<autoFilter ref="B2:D5"><filterColumn colId="0"><filters><filter val="a"/></filters></filterColumn></autoFilter>
<tableColumns count="3">
<tableColumn id="1" name="Item" totalsRowLabel="Total"/>
<tableColumn id="2" name="Qty_x000a_(units)" totalsRowFunction="sum"/>
<tableColumn id="3" name="Amount" totalsRowFunction="custom"><calculatedColumnFormula>Sales[[#This Row],[Qty_x000a_(units)]]*_xlfn.XLOOKUP(1,1,1)</calculatedColumnFormula><totalsRowFormula>SUBTOTAL(109,Sales[Amount])</totalsRowFormula></tableColumn>
</tableColumns>
<tableStyleInfo name="TableStyleMedium2" showFirstColumn="0" showLastColumn="0" showRowStripes="1" showColumnStripes="0"/>
</table>"#;
        let ReadTable::Table { table: t, lost } = read_table(xml.as_bytes(), SheetId(2)).unwrap()
        else {
            panic!("dropped")
        };
        assert_eq!(t.name, "Sales");
        assert_eq!(t.sheet, SheetId(2));
        assert_eq!(parse_range("B2:D6"), Some(t.range));
        assert_eq!((t.header_rows, t.totals_rows), (1, 1));
        assert!(t.auto_filter);
        assert!(lost.is_empty());
        assert_eq!(t.filter.columns.len(), 1);
        assert_eq!(t.filter.columns[0].col, 0);
        assert_eq!(
            t.filter.columns[0].xml,
            "<filters><filter val=\"a\"/></filters>"
        );
        assert_eq!(t.columns[1].name, "Qty\n(units)");
        assert_eq!(t.columns[0].totals_label.as_deref(), Some("Total"));
        assert_eq!(t.columns[1].totals_function.as_deref(), Some("sum"));
        assert_eq!(
            t.columns[2].formula.as_deref(),
            Some("Sales[[#This Row],[Qty\n(units)]]*XLOOKUP(1,1,1)")
        );
        assert_eq!(
            t.columns[2].totals_formula.as_deref(),
            Some("SUBTOTAL(109,Sales[Amount])")
        );
        let st = t.style.clone().unwrap();
        assert_eq!(st.name.as_deref(), Some("TableStyleMedium2"));
        assert!(st.row_stripes && !st.first_column);
        // Written back, it reads the same.
        let out = table_xml(&t, 7, 0);
        let ReadTable::Table { table: back, lost } = read_table(&out[..], SheetId(2)).unwrap()
        else {
            panic!("dropped")
        };
        assert_eq!(back, t);
        assert!(lost.is_empty());
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("id=\"7\""), "{s}");
        assert!(
            s.contains(
                "<autoFilter ref=\"B2:D5\"><filterColumn colId=\"0\"><filters><filter val=\"a\"/>\
                 </filters></filterColumn></autoFilter>"
            ),
            "{s}"
        );
        assert!(s.contains("_xlfn.XLOOKUP"), "{s}");
    }

    fn read(xml: &str) -> (Box<ListObject>, Vec<&'static str>) {
        match read_table(xml.as_bytes(), SheetId(0)).unwrap() {
            ReadTable::Table { table, lost } => (table, lost),
            ReadTable::Dropped(m) => panic!("dropped: {m}"),
        }
    }

    const FILTERED: &str = r#"<table xmlns="x" id="1" name="T" displayName="T" ref="B2:D6">
<autoFilter ref="B2:D6"><filterColumn colId="1" hiddenButton="1"><customFilters and="1"><customFilter operator="greaterThan" val="5"/></customFilters></filterColumn>
<filterColumn colId="2"><top10 val="3"/></filterColumn>
<sortState ref="B3:D6" caseSensitive="1"><sortCondition descending="1" ref="C3:C6"/></sortState></autoFilter>
<tableColumns count="3"><tableColumn id="1" name="a"/><tableColumn id="2" name="b"/><tableColumn id="3" name="c"/></tableColumns>
<tableStyleInfo name="TableStyleLight9" showFirstColumn="1" showLastColumn="1" showRowStripes="0" showColumnStripes="1"/></table>"#;

    #[test]
    fn filter_sort_and_style_round_trip() {
        let (t, lost) = read(FILTERED);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(t.filter.columns.len(), 2);
        assert_eq!(
            t.filter.columns[0].attrs,
            vec![("hiddenButton".into(), "1".into())]
        );
        let s = t.filter.sort.clone().unwrap();
        assert_eq!(s.conditions[0].col, 1);
        assert_eq!(s.attrs, vec![("caseSensitive".into(), "1".into())]);
        let out = table_xml(&t, 1, 0);
        let (back, lost) = read(std::str::from_utf8(&out).unwrap());
        assert!(lost.is_empty());
        assert_eq!(back, t);
        let xml = String::from_utf8(out).unwrap();
        assert!(
            xml.contains("<sortState caseSensitive=\"1\" ref=\"B3:D6\">"),
            "{xml}"
        );
        assert!(
            xml.contains("<sortCondition descending=\"1\" ref=\"C3:C6\"/>"),
            "{xml}"
        );
        assert!(xml.contains("showFirstColumn=\"1\" showLastColumn=\"1\" showRowStripes=\"0\" showColumnStripes=\"1\""), "{xml}");
    }

    /// Excel 365 writes `xmlns:xlrd2` on every sortState and `xr:uid` on filter columns: the
    /// extension attributes are left out, never written back with their prefix stripped.
    #[test]
    fn namespaced_attributes_are_not_mangled() {
        let xml = FILTERED
            .replace(
                "<sortState ref=",
                "<sortState xmlns:xlrd2=\"http://schemas.microsoft.com/office/spreadsheetml/2017/richdata2\" ref=",
            )
            .replace(
                "<filterColumn colId=\"1\"",
                "<filterColumn xmlns:xr=\"http://schemas.microsoft.com/office/spreadsheetml/2014/revision\" xr:uid=\"{X}\" colId=\"1\"",
            );
        let (t, lost) = read(&xml);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(
            t.filter.columns[0].attrs,
            vec![("hiddenButton".into(), "1".into())]
        );
        let out = String::from_utf8(table_xml(&t, 1, 0)).unwrap();
        for bad in ["xlrd2", "uid=", " xr=", "xmlns:"] {
            assert!(!out.contains(bad), "{bad}: {out}");
        }
        assert!(out.contains("<sortState caseSensitive=\"1\" ref="), "{out}");
        assert!(read_table(out.as_bytes(), SheetId(0)).is_ok());
    }

    /// A part written with a prefixed main namespace (`<x:table xmlns:x=...>`, as the OpenXML
    /// SDK does) gives well-formed filter XML back.
    #[test]
    fn prefixed_main_namespace_stays_well_formed() {
        let xml = r#"<x:table xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="T" displayName="T" ref="B2:D6">
<x:autoFilter ref="B2:D6"><x:filterColumn colId="0"><x:filters><x:filter val="a"/></x:filters></x:filterColumn>
<x:sortState ref="B3:D6"><x:sortCondition ref="B3:B6"/></x:sortState></x:autoFilter>
<x:tableColumns count="3"><x:tableColumn id="1" name="a"/><x:tableColumn id="2" name="b"/><x:tableColumn id="3" name="c"/></x:tableColumns></x:table>"#;
        let (t, lost) = read(xml);
        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(
            t.filter.columns[0].xml,
            "<filters><filter val=\"a\"/></filters>"
        );
        let out = String::from_utf8(table_xml(&t, 1, 0)).unwrap();
        assert!(!out.contains("x:"), "{out}");
        let (back, lost) = read(&out);
        assert!(lost.is_empty());
        assert_eq!(back.filter, t.filter);
        // Elements of another namespace inside a filter: dropped and reported.
        let foreign = xml.replace(
            "<x:filters><x:filter val=\"a\"/></x:filters>",
            "<q:thing xmlns:q=\"urn:q\"/>",
        );
        let (t, lost) = read(&foreign);
        assert!(t.filter.columns.is_empty());
        assert_eq!(lost.len(), 1);
    }

    #[test]
    fn redeclared_default_namespace_is_unsupported() {
        let xml = FILTERED.replace(
            "<top10 val=\"3\"/>",
            "<top10 xmlns=\"urn:foreign\" val=\"3\"/>",
        );
        let (t, lost) = read(&xml);
        assert_eq!(t.filter.columns.len(), 1);
        assert_eq!(lost.len(), 1);
    }

    #[test]
    fn unsupported_filter_parts_are_reported() {
        let ext = FILTERED.replace(
            "<top10 val=\"3\"/>",
            "<extLst><ext uri=\"u\"><x14:f xmlns:x14=\"y\"/></ext></extLst>",
        );
        let (t, lost) = read(&ext);
        assert_eq!(t.filter.columns.len(), 1);
        assert_eq!(lost.len(), 1);
        let missing = FILTERED.replace("colId=\"2\"", "colId=\"9\"");
        let (t, lost) = read(&missing);
        assert_eq!(t.filter.columns.len(), 1);
        assert_eq!(lost.len(), 1);
        let off = FILTERED.replace("ref=\"C3:C6\"", "ref=\"A3:A6\"");
        let (t, lost) = read(&off);
        assert!(t.filter.sort.is_none());
        assert_eq!(lost.len(), 1);
    }

    #[test]
    fn unusual_tables_are_dropped() {
        let q = r#"<table id="1" name="Q" displayName="Q" ref="A1:B3" tableType="queryTable"><tableColumns count="2"><tableColumn id="1" name="a"/><tableColumn id="2" name="b"/></tableColumns></table>"#;
        assert!(matches!(
            read_table(q.as_bytes(), SheetId(0)).unwrap(),
            ReadTable::Dropped(m) if m.contains("query table 'Q'")
        ));
        let bad = r#"<table id="1" name="T" displayName="T" ref="A1:C3"><tableColumns count="2"><tableColumn id="1" name="a"/><tableColumn id="2" name="b"/></tableColumns></table>"#;
        assert!(matches!(
            read_table(bad.as_bytes(), SheetId(0)).unwrap(),
            ReadTable::Dropped(_)
        ));
        let no_ref = r#"<table id="1" name="T" displayName="T"><tableColumns/></table>"#;
        assert!(matches!(
            read_table(no_ref.as_bytes(), SheetId(0)).unwrap(),
            ReadTable::Dropped(_)
        ));
    }
}

#[cfg(test)]
mod structured_ref_tests {
    use super::*;

    /// A LAMBDA optional parameter `[y]` in a formula inside a table is not a structured
    /// reference and must not be qualified with the table name on save.
    #[test]
    fn lambda_optional_parameter_inside_a_table_is_left_alone() {
        let t = Some("Sales");
        assert_eq!(
            file_structured("_xlfn.LAMBDA(_xlpm.x,[_xlpm.y],_xlpm.x)(1)", t),
            "_xlfn.LAMBDA(_xlpm.x,[_xlpm.y],_xlpm.x)(1)"
        );
        assert_eq!(
            file_structured("LAMBDA(x,[y],x)(1)", t),
            "LAMBDA(x,[y],x)(1)"
        );
        // The body of a LAMBDA (its last argument) is a formula like any other.
        assert_eq!(
            file_structured("LAMBDA(x, x+[Qty])(1)+SUM([Qty])", t),
            "LAMBDA(x, x+Sales[Qty])(1)+SUM(Sales[Qty])"
        );
    }
}
