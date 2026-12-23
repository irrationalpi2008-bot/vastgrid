//! External workbook links (`xl/externalLinks/externalLinkN.xml`): the target file and the
//! cached copy of the cells formulas such as `[1]Sheet1!A1` read.
//!
//! The parts are untrusted input. Reading is bounded (part size, links, sheets, names, cells)
//! and never touches the file system: the target is only kept as text to show. Whatever the
//! caps cut off simply is not in the cache (such cells read as empty). The raw parts and their
//! relationships are kept byte for byte ([`KeptExternalLink`]) and written back unchanged,
//! so the target, the cache and any attribute this reader ignores survive a save.
use crate::opc::{attr, xml_err, xml_reader, Package};
use crate::util::{decode_text, parse_cell_ref};
use quick_xml::events::Event;
use std::io::Read;
use std::sync::Arc;
use vg_core::{ErrorKind, ExternalBook, ExternalName, ExternalSheet, Value};

/// Largest external-link part (and relationships part) read.
pub(crate) const MAX_LINK_PART: u64 = 16 << 20;
/// All external-link parts together.
pub(crate) const MAX_LINK_TOTAL: u64 = 48 << 20;
/// Links read (`[n]` beyond this is `#REF!`).
pub(crate) const MAX_LINKS: usize = 512;
/// Sheets, names and cached cells kept per link.
const MAX_SHEETS: usize = 4096;
const MAX_NAMES: usize = 16_384;
const MAX_CELLS: usize = 4_000_000;
/// Longest text kept for a target, name or cached string.
const MAX_TEXT: usize = 1 << 16;

/// One external link as stored: the part and its relationships, verbatim.
#[derive(Clone, Debug)]
pub struct KeptExternalLink {
    /// `xl/externalLinks/externalLinkN.xml`.
    pub part: Arc<[u8]>,
    /// `xl/externalLinks/_rels/externalLinkN.xml.rels` (the link's target), if any.
    pub rels: Option<Arc<[u8]>>,
}

/// What [`read_links`] found.
#[derive(Default)]
pub(crate) struct Links {
    pub books: Vec<ExternalBook>,
    pub kept: Vec<KeptExternalLink>,
    pub warnings: Vec<String>,
}

fn read_bytes(pkg: &mut Package, part: &str, total: &mut u64) -> Option<Arc<[u8]>> {
    let (r, size) = pkg.open_part(part, None).ok()??;
    if size > MAX_LINK_PART || total.saturating_add(size) > MAX_LINK_TOTAL {
        return None;
    }
    let mut v = Vec::with_capacity(size as usize);
    r.take(MAX_LINK_PART + 1).read_to_end(&mut v).ok()?;
    if v.len() as u64 > MAX_LINK_PART {
        return None;
    }
    *total += v.len() as u64;
    Some(Arc::from(v))
}

/// Reads the links listed by `<externalReferences>` of the workbook, in order (the position is
/// the `n` of `[n]`). `parts[i]` is the part of the i-th reference (None: the relationship was
/// missing). A link that cannot be read keeps its position as an empty book, so the numbers of
/// the others stay right, and is not carried over.
pub(crate) fn read_links(pkg: &mut Package, parts: &[Option<String>]) -> Links {
    let mut out = Links::default();
    let mut total = 0u64;
    for (i, part) in parts.iter().enumerate() {
        if i >= MAX_LINKS {
            out.warnings.push(format!(
                "external links beyond the first {MAX_LINKS} were ignored"
            ));
            break;
        }
        let loaded = part.as_deref().and_then(|p| {
            let xml = read_bytes(pkg, p, &mut total)?;
            let rels_name = crate::opc::rels_path(p);
            let rels = read_bytes(pkg, &rels_name, &mut total);
            Some((xml, rels))
        });
        match loaded {
            Some((xml, mut rels)) => {
                // `<externalBook r:id>` must point at a relationship: a link without its
                // relationships part gets a placeholder one (an unknown target).
                if rels.is_none() && book_rid(&xml).is_some() {
                    out.warnings.push(format!(
                        "external link {} has no target; it is saved with a placeholder one",
                        i + 1
                    ));
                    rels = Some(Arc::from(PLACEHOLDER_RELS.as_bytes()));
                }
                let target = rels
                    .as_deref()
                    .map(|r| link_target(r, &xml))
                    .unwrap_or_default();
                let book = parse_link(&xml, target);
                out.books.push(book);
                out.kept.push(KeptExternalLink { part: xml, rels });
            }
            None => {
                out.warnings.push(format!(
                    "external link {} could not be read (missing or too large); it is saved \
                     as an empty link so the numbering of the others holds",
                    i + 1
                ));
                out.books.push(ExternalBook::default());
                // Keep the numbering: a schema-valid empty link stands in for it.
                out.kept.push(KeptExternalLink {
                    part: Arc::from(EMPTY_LINK.as_bytes()),
                    rels: Some(Arc::from(PLACEHOLDER_RELS.as_bytes())),
                });
            }
        }
    }
    out
}

/// A schema-valid link with no cached data (`r:id` and one sheet name are required) and the
/// relationships part it needs.
const EMPTY_LINK: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<externalLink xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><externalBook r:id=\"rId1\"><sheetNames><sheetName val=\"Sheet1\"/></sheetNames></externalBook></externalLink>";
const PLACEHOLDER_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath\" Target=\"unavailable.xlsx\" TargetMode=\"External\"/></Relationships>";

/// The `r:id` of the link's `<externalBook>`.
fn book_rid(link: &[u8]) -> Option<String> {
    let mut x = quick_xml::Reader::from_reader(link);
    let mut buf = Vec::new();
    loop {
        match x.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.local_name().as_ref() == b"externalBook" =>
            {
                return attr(&e, b"id");
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// The `Target` of the relationship the link's `<externalBook r:id>` names (the first
/// relationship when the id is missing).
fn link_target(rels: &[u8], link: &[u8]) -> String {
    let want = book_rid(link);
    let mut x = quick_xml::Reader::from_reader(rels);
    let mut buf = Vec::new();
    let mut first = None;
    loop {
        match x.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.local_name().as_ref() == b"Relationship" =>
            {
                let target = attr(&e, b"Target").unwrap_or_default();
                if want.is_some() && attr(&e, b"Id") == want {
                    return clip(target);
                }
                first.get_or_insert(target);
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    clip(first.unwrap_or_default())
}

fn clip(mut s: String) -> String {
    if s.len() > MAX_TEXT {
        let mut n = MAX_TEXT;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
    s
}

/// Parses the cached part of a link. Never fails: unreadable XML ends the read, keeping what
/// was found.
pub(crate) fn parse_link(xml: &[u8], target: String) -> ExternalBook {
    let mut book = ExternalBook {
        target,
        ..ExternalBook::default()
    };
    let mut x = xml_reader(xml);
    let mut buf = Vec::new();
    let mut cells = 0usize;
    // The sheet and cell being read.
    let mut sheet: Option<usize> = None;
    let mut cell: Option<(u64, u32, String)> = None;
    let mut in_v = false;
    let mut text = Vec::new();
    while let Ok(ev) = x.read_event_into(&mut buf).map_err(xml_err) {
        match &ev {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                b"sheetName" if book.sheets.len() < MAX_SHEETS => {
                    book.sheets.push(ExternalSheet {
                        name: clip(xdecode(attr(e, b"val").unwrap_or_default())),
                        cells: Vec::new(),
                    });
                }
                b"definedName" if book.names.len() < MAX_NAMES => {
                    if let Some(name) = attr(e, b"name") {
                        book.names.push(ExternalName {
                            name: clip(xdecode(name)),
                            sheet: attr(e, b"sheetId").and_then(|v| v.parse().ok()),
                            refers_to: clip(xdecode(
                                attr(e, b"refersTo")
                                    .unwrap_or_default()
                                    .trim_start_matches('=')
                                    .to_string(),
                            )),
                        });
                    }
                }
                b"sheetData" => {
                    sheet = attr(e, b"sheetId")
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|&i| i < book.sheets.len());
                }
                b"cell" if sheet.is_some() => {
                    let at = attr(e, b"r").and_then(|r| parse_cell_ref(r.as_bytes()));
                    cell = at.map(|(r, c)| (r, c, attr(e, b"t").unwrap_or_default()));
                    if matches!(ev, Event::Empty(_)) {
                        // `<cell r="A1"/>`: cached as blank.
                        cell = None;
                    }
                    text.clear();
                }
                b"v" if cell.is_some() => in_v = true,
                _ => {}
            },
            Event::Text(t) if in_v => {
                if text.len() < MAX_TEXT {
                    text.extend_from_slice(t.as_ref());
                }
            }
            Event::CData(t) if in_v => {
                if text.len() < MAX_TEXT {
                    text.extend_from_slice(t.as_ref());
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"v" => in_v = false,
                b"cell" => {
                    if let (Some((r, c, t)), Some(si)) = (cell.take(), sheet) {
                        if cells < MAX_CELLS {
                            if let Some(v) = cell_value(&t, &text) {
                                book.sheets[si].cells.push((r, c, v));
                                cells += 1;
                            }
                        }
                    }
                }
                b"sheetData" => sheet = None,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    // One value per address, the last one in the part (what `write_link` keeps too).
    for sh in &mut book.sheets {
        let mut m: rustc_hash::FxHashMap<(u64, u32), Value> = rustc_hash::FxHashMap::default();
        for (r, c, v) in sh.cells.drain(..) {
            m.insert((r, c), v);
        }
        sh.cells = m.into_iter().map(|((r, c), v)| (r, c, v)).collect();
        sh.cells.sort_by_key(|c| (c.0, c.1));
    }
    book
}

/// An attribute value with its `_xHHHH_` escapes decoded (names are written with them).
fn xdecode(s: String) -> String {
    crate::util::decode_x_escapes(&s).into_owned()
}

/// Serialises `book` as an external link part with its relationship (the target is written
/// as given, `TargetMode="External"`): used for a link whose target or cached values changed.
/// Cells are written sorted, in the schema's `sheetData` / `row` / `cell` form; a link that is
/// not rewritten keeps the bytes it was read from.
pub fn write_link(book: &ExternalBook) -> KeptExternalLink {
    use crate::util::{ooxml_escape, push_col_name, push_number, push_xml_attr, push_xml_text};
    let mut x: Vec<u8> = Vec::with_capacity(1024);
    x.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<externalLink xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><externalBook r:id=\"rId1\"><sheetNames>");
    // `<sheetNames>` needs at least one name.
    let names: Vec<&str> = if book.sheets.is_empty() {
        vec!["Sheet1"]
    } else {
        book.sheets.iter().map(|s| s.name.as_str()).collect()
    };
    for n in &names {
        x.extend_from_slice(b"<sheetName val=\"");
        push_xml_attr(&mut x, &ooxml_escape(n));
        x.extend_from_slice(b"\"/>");
    }
    x.extend_from_slice(b"</sheetNames>");
    if !book.names.is_empty() {
        x.extend_from_slice(b"<definedNames>");
        for n in &book.names {
            x.extend_from_slice(b"<definedName name=\"");
            push_xml_attr(&mut x, &ooxml_escape(&n.name));
            x.extend_from_slice(b"\" refersTo=\"");
            push_xml_attr(&mut x, &ooxml_escape(&format!("={}", n.refers_to)));
            x.push(b'"');
            if let Some(s) = n.sheet {
                x.extend_from_slice(format!(" sheetId=\"{s}\"").as_bytes());
            }
            x.extend_from_slice(b"/>");
        }
        x.extend_from_slice(b"</definedNames>");
    }
    if book.sheets.iter().any(|s| !s.cells.is_empty()) {
        x.extend_from_slice(b"<sheetDataSet>");
        for (i, sh) in book.sheets.iter().enumerate() {
            if sh.cells.is_empty() {
                continue;
            }
            let mut cells: Vec<&(u64, u32, Value)> = sh.cells.iter().collect();
            // One element per address, whatever the cache holds; the last one wins, as when
            // the part is read (the reversal keeps the order of equal addresses reversed).
            cells.reverse();
            cells.sort_by_key(|c| (c.0, c.1));
            cells.dedup_by_key(|c| (c.0, c.1));
            x.extend_from_slice(format!("<sheetData sheetId=\"{i}\">").as_bytes());
            let mut row = None;
            for (r, c, v) in cells {
                if row != Some(*r) {
                    if row.is_some() {
                        x.extend_from_slice(b"</row>");
                    }
                    x.extend_from_slice(format!("<row r=\"{}\">", r + 1).as_bytes());
                    row = Some(*r);
                }
                x.extend_from_slice(b"<cell r=\"");
                push_col_name(&mut x, *c);
                x.extend_from_slice((r + 1).to_string().as_bytes());
                x.push(b'"');
                match v {
                    Value::Number(n) => {
                        x.extend_from_slice(b"><v>");
                        if !push_number(&mut x, *n) {
                            x.push(b'0');
                        }
                    }
                    Value::Text(t) => {
                        x.extend_from_slice(b" t=\"str\"><v>");
                        push_xml_text(&mut x, &ooxml_escape(t));
                    }
                    Value::Bool(b) => {
                        x.extend_from_slice(if *b {
                            b" t=\"b\"><v>1"
                        } else {
                            b" t=\"b\"><v>0"
                        });
                    }
                    Value::Error(e) => {
                        x.extend_from_slice(b" t=\"e\"><v>");
                        x.extend_from_slice(e.as_str().as_bytes());
                    }
                    Value::Empty | Value::Array(_) => {
                        x.extend_from_slice(b"><v>");
                    }
                }
                x.extend_from_slice(b"</v></cell>");
            }
            if row.is_some() {
                x.extend_from_slice(b"</row>");
            }
            x.extend_from_slice(b"</sheetData>");
        }
        x.extend_from_slice(b"</sheetDataSet>");
    }
    x.extend_from_slice(b"</externalBook></externalLink>");
    let mut r: Vec<u8> = Vec::with_capacity(512);
    r.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath\" Target=\"");
    // A target with control characters is not a path anyone can have meant: the characters
    // would make the part invalid XML.
    let target: String = book
        .target
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect();
    push_xml_attr(&mut r, &target);
    r.extend_from_slice(b"\" TargetMode=\"External\"/></Relationships>");
    KeptExternalLink {
        part: Arc::from(x),
        rels: Some(Arc::from(r)),
    }
}

fn cell_value(t: &str, raw: &[u8]) -> Option<Value> {
    let s = decode_text(raw);
    Some(match t {
        "str" | "s" | "inlineStr" => Value::Text(Arc::from(s.as_str())),
        "b" => Value::Bool(s.trim() == "1" || s.trim().eq_ignore_ascii_case("true")),
        "e" => Value::Error(ErrorKind::parse(s.trim()).unwrap_or(ErrorKind::Value)),
        _ => {
            if s.trim().is_empty() {
                return None;
            }
            Value::Number(s.trim().parse::<f64>().ok().filter(|n| n.is_finite())?)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_links_are_valid_xml_whatever_the_cache_holds() {
        let b = ExternalBook {
            target: "file:///C:\\d\u{1}\\B.xlsx".into(),
            sheets: vec![ExternalSheet {
                name: "S\u{2}heet".into(),
                cells: vec![
                    (0, 0, Value::Text("a\u{1}b\u{1F}c_x0041_d".into())),
                    (0, 0, Value::Number(5.0)),
                    (1, 1, Value::Text("<&>\"".into())),
                ],
            }],
            names: vec![ExternalName {
                name: "N\u{3}".into(),
                sheet: None,
                refers_to: "Sheet1!$A$1\u{4}".into(),
            }],
        };
        let k = write_link(&b);
        for bytes in [&k.part[..], &k.rels.as_ref().unwrap()[..]] {
            assert!(
                !bytes
                    .iter()
                    .any(|&c| c < 0x20 && !matches!(c, b'\n' | b'\t' | b'\r')),
                "raw control character in the XML"
            );
            let mut x = quick_xml::Reader::from_reader(bytes);
            let mut buf = Vec::new();
            loop {
                match x.read_event_into(&mut buf) {
                    Ok(Event::Eof) => break,
                    Err(e) => panic!("not well-formed: {e}"),
                    _ => {}
                }
                buf.clear();
            }
        }
        // One element per address, and the text comes back as it was.
        let part = String::from_utf8(k.part.to_vec()).unwrap();
        assert_eq!(part.matches("r=\"A1\"").count(), 1, "{part}");
        let again = parse_link(&k.part, String::new());
        let cells = &again.sheets[0].cells;
        assert!(
            cells.contains(&(1, 1, Value::Text("<&>\"".into()))),
            "{cells:?}"
        );
        let text = "a\u{1}b\u{1F}c_x0041_d".to_string();
        let first = ExternalBook {
            sheets: vec![ExternalSheet {
                name: "S".into(),
                cells: vec![(0, 0, Value::Text(text.as_str().into()))],
            }],
            ..ExternalBook::default()
        };
        let back = parse_link(&write_link(&first).part, String::new());
        assert_eq!(
            back.sheets[0].cells,
            vec![(0, 0, Value::Text(text.as_str().into()))]
        );
    }

    #[test]
    fn names_with_escape_lookalikes_and_duplicates_round_trip() {
        let b = ExternalBook {
            target: "B.xlsx".into(),
            sheets: vec![ExternalSheet {
                name: "S_x0041_\u{2}".into(),
                cells: vec![
                    (0, 0, Value::Number(1.0)),
                    (3, 2, Value::Text("first".into())),
                    (0, 0, Value::Number(2.0)),
                    (3, 2, Value::Text("last".into())),
                ],
            }],
            names: vec![ExternalName {
                name: "N_x005F_x_x0041_\u{3}".into(),
                sheet: None,
                refers_to: "S_x0041_!$A$1".into(),
            }],
        };
        let back = parse_link(&write_link(&b).part, "B.xlsx".into());
        assert_eq!(back.sheets[0].name, "S_x0041_\u{2}");
        assert_eq!(back.names[0].name, "N_x005F_x_x0041_\u{3}");
        assert_eq!(back.names[0].refers_to, "S_x0041_!$A$1");
        // The last value of an address wins, when writing and when reading.
        assert_eq!(
            back.sheets[0].cells,
            vec![
                (0, 0, Value::Number(2.0)),
                (3, 2, Value::Text("last".into()))
            ]
        );
        let dup = br#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><externalBook><sheetNames><sheetName val="S"/></sheetNames><sheetDataSet><sheetData sheetId="0"><row r="1"><cell r="A1"><v>1</v></cell><cell r="A1"><v>2</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;
        assert_eq!(
            parse_link(dup, String::new()).sheets[0].cells,
            vec![(0, 0, Value::Number(2.0))]
        );
    }

    #[test]
    fn written_links_read_back() {
        let b = parse_link(LINK.as_bytes(), "file:///C:\\d\\Book2.xlsx".into());
        let k = write_link(&b);
        let target = link_target(k.rels.as_deref().unwrap(), &k.part);
        assert_eq!(target, "file:///C:\\d\\Book2.xlsx");
        let mut again = parse_link(&k.part, target);
        let mut b = b;
        for s in again.sheets.iter_mut().chain(b.sheets.iter_mut()) {
            s.cells.sort_by_key(|c| (c.0, c.1));
        }
        assert_eq!(again, b);
        // An empty book is still schema-valid.
        let e = write_link(&ExternalBook::default());
        let t = String::from_utf8(e.part.to_vec()).unwrap();
        assert!(
            t.contains("r:id=\"rId1\"") && t.contains("<sheetName val=\"Sheet1\"/>"),
            "{t}"
        );
    }

    const LINK: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<externalBook r:id="rId1"><sheetNames><sheetName val="Sheet1"/><sheetName val="My Sheet"/></sheetNames>
<definedNames><definedName name="Rate" refersTo="=Sheet1!$A$1"/><definedName name="Loc" refersTo="Sheet1!$B$1" sheetId="0"/></definedNames>
<sheetDataSet><sheetData sheetId="0"><row r="1"><cell r="A1"><v>10</v></cell><cell r="B1" t="str"><v>x &amp; y</v></cell><cell r="C1" t="b"><v>1</v></cell><cell r="D1" t="e"><v>#N/A</v></cell><cell r="E1"/></row></sheetData>
<sheetData sheetId="1" refreshError="1"><row r="2"><cell r="B2"><v>2.5</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;

    #[test]
    fn reads_names_sheets_and_cells() {
        let b = parse_link(LINK.as_bytes(), "file:///C:\\d\\Book2.xlsx".into());
        assert_eq!(b.file_name(), "Book2.xlsx");
        assert_eq!(b.dir(), "C:\\d\\");
        assert_eq!(b.sheets.len(), 2);
        assert_eq!(b.sheets[0].name, "Sheet1");
        assert_eq!(
            b.sheets[0].cells,
            vec![
                (0, 0, Value::Number(10.0)),
                (0, 1, Value::Text("x & y".into())),
                (0, 2, Value::Bool(true)),
                (0, 3, Value::Error(ErrorKind::NA)),
            ]
        );
        assert_eq!(b.sheets[1].cells, vec![(1, 1, Value::Number(2.5))]);
        assert_eq!(b.names.len(), 2);
        assert_eq!(b.names[0].refers_to, "Sheet1!$A$1");
        assert_eq!(b.names[0].sheet, None);
        assert_eq!(b.names[1].sheet, Some(0));
    }

    #[test]
    fn garbage_is_tolerated() {
        for junk in [
            "".to_string(),
            "<externalLink><externalBook><sheetDataSet><sheetData sheetId=\"99\"><cell r=\"A1\"><v>1</v>".to_string(),
            "\u{0}\u{1}<<<<".to_string(),
            LINK.replace("<v>10</v>", "<v>NaN</v>").replace("r=\"B1\"", "r=\"ZZZZZ99999999999\""),
        ] {
            let b = parse_link(junk.as_bytes(), String::new());
            assert!(b.sheets.iter().all(|s| s.cells.iter().all(|(_, _, v)| !matches!(v, Value::Number(n) if !n.is_finite()))));
        }
    }

    #[test]
    fn target_comes_from_the_relationship_the_book_names() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId9" Type="x" Target="other.xlsx" TargetMode="External"/><Relationship Id="rId1" Type="x" Target="file:///C:\d\Book2.xlsx" TargetMode="External"/></Relationships>"#;
        assert_eq!(
            link_target(rels, LINK.as_bytes()),
            "file:///C:\\d\\Book2.xlsx"
        );
        assert_eq!(link_target(b"", LINK.as_bytes()), "");
    }
}
