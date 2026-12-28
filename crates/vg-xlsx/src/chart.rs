//! Charts: reading the drawing and chart parts of a worksheet into the model
//! ([`vg_core::Chart`]), writing them back, and writing new ones.
//!
//! A chart of the opened file is carried over as its parts' bytes ([`FileChart`]): the anchor
//! element of the sheet's drawing, the chart part and the chart's style and colour parts. On
//! save only what moved or was edited is rewritten (the anchor's cells here, the chart part in
//! [`crate::chart_patch`]), so an unedited chart is written back byte for byte. New charts are
//! generated from the model. The chart part itself is read in [`crate::chart_model`].
//!
//! Only charts the model understands the placement of are kept: a two-cell or one-cell anchor
//! holding a `graphicFrame` of a classic DrawingML chart whose part has no relationships other
//! than its style and colours. Other charts (absolute anchors, `chartex` charts, charts with
//! embedded workbooks or user shapes) are dropped and reported; for the pictures and shapes of
//! the drawing see [`crate::shapes`].
use crate::chart_model::{parse_chart, Theme};
use crate::opc::Package;
use crate::shapes::{KeptDrawing, ObjectRel};
use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::name::ResolveResult;
use quick_xml::{NsReader, Reader, Writer};
use std::sync::Arc;
use vg_core::{
    AnchorMode, AnchorPoint, Chart, ChartAnchor, ChartGrouping, ChartKind, ChartSeries,
    ChartSource, LegendPos, SeriesFill, Value,
};

pub(crate) const NS_XDR: &str =
    "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
pub(crate) const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
pub(crate) const NS_C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
pub(crate) const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub(crate) const CT_DRAWING: &str = "application/vnd.openxmlformats-officedocument.drawing+xml";
pub(crate) const CT_CHART: &str =
    "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";

/// Largest drawing or chart part read.
const MAX_PART: u64 = 16 << 20;

/// A part a chart relates to that is carried over with it (its style or colours).
#[derive(Clone, Debug)]
pub struct ChartExtra {
    /// Relationship id and type, as in the chart's relationships.
    pub(crate) rid: String,
    pub(crate) rel_type: String,
    /// Content type of the part.
    pub(crate) content_type: String,
    /// File name without its number (`style`, `colors`) and extension (`.xml`).
    pub(crate) stem: String,
    pub(crate) ext: String,
    pub(crate) xml: Arc<[u8]>,
}

/// A chart of the opened file: its parts as they are in the file, and its model as read.
#[derive(Clone, Debug)]
pub struct FileChart {
    /// The drawing's root start tag (`<xdr:wsDr xmlns:xdr=...>`), shared by the charts of
    /// that drawing: the anchor's prefixes are declared there.
    pub(crate) root: Arc<[u8]>,
    /// The anchor element (`<xdr:twoCellAnchor>...</xdr:twoCellAnchor>`), verbatim.
    pub(crate) anchor: Arc<[u8]>,
    /// The id of the chart's relationship in the drawing (`<c:chart r:id>`).
    pub(crate) rid: String,
    /// `cNvPr id` of the frame (unique in a drawing).
    pub(crate) shape_id: u32,
    /// Its place among the anchors of the drawing (what comes later is drawn on top).
    pub(crate) order: usize,
    /// The chart part.
    pub(crate) xml: Arc<[u8]>,
    pub(crate) extras: Arc<[ChartExtra]>,
    /// The colours of the file's theme, and the theme part itself: a save writes it when the
    /// workbook has charts, whose colours may name it.
    pub(crate) theme: Arc<Theme>,
    pub(crate) theme_part: Option<Arc<[u8]>>,
    /// The chart as read (file coordinates).
    pub model: Chart,
}

/// One chart of a sheet as a save writes it: `model` says where it is and what it reads; a
/// chart from the opened file (`file`) keeps everything else of its parts.
#[derive(Clone, Debug)]
pub struct SheetChart {
    pub model: Chart,
    pub file: Option<Arc<FileChart>>,
}

impl SheetChart {
    /// A chart that was not in the file.
    pub fn new(model: Chart) -> SheetChart {
        SheetChart { model, file: None }
    }
}

/// The charts of one worksheet found when the file was opened.
#[derive(Clone, Debug, Default)]
pub(crate) struct SheetCharts {
    pub charts: Vec<Arc<FileChart>>,
    /// The drawing could not be read: nothing of it is kept.
    pub unreadable: bool,
}

fn local_attr(e: &BytesStart<'_>, local: &[u8]) -> Option<String> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| {
            let k = a.key.as_ref();
            k == local || (k.ends_with(local) && k.get(k.len() - local.len() - 1) == Some(&b':'))
        })
        .and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

/// The value of a prefixed `*:id` attribute (the `r:id` of `<c:chart>`).
fn rel_id(e: &BytesStart<'_>) -> Option<String> {
    e.attributes()
        .with_checks(false)
        .flatten()
        .find(|a| {
            let k = a.key.as_ref();
            k.ends_with(b":id") && !k.starts_with(b"xmlns")
        })
        .and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
}

/// One anchor of a drawing.
#[derive(Debug)]
pub(crate) struct DrawingAnchor {
    /// Byte range of the element in the drawing.
    pub raw: std::ops::Range<usize>,
    /// Relationship id of the chart it frames (classic DrawingML charts only).
    pub chart_rid: Option<String>,
    /// Where it sits (two-cell and one-cell anchors only).
    pub anchor: Option<ChartAnchor>,
    pub shape_id: u32,
    pub picture: bool,
    /// Placed on the sheet, not on cells (`absoluteAnchor`).
    pub absolute: bool,
    /// Highest `cNvPr id` in it.
    pub max_id: u32,
    /// Every relationship id in it, each once.
    pub rids: Vec<String>,
    /// Nothing in it, relationships aside, needs another part of the workbook.
    pub plain: bool,
}

/// Whether element `e` of an anchor depends on other parts of the workbook in ways that are not
/// carried over: a frame of something other than a picture, a control, or a reference to cells or
/// to another workbook's macro.
fn needs_more(name: &[u8], e: &BytesStart<'_>) -> bool {
    if matches!(
        name,
        b"graphicFrame" | b"contentPart" | b"cameraTool" | b"compatExt"
    ) {
        return true;
    }
    if !matches!(name, b"sp" | b"pic" | b"cxnSp") {
        return false;
    }
    local_attr(e, b"textlink").is_some_and(|t| !t.is_empty())
        || local_attr(e, b"macro").is_some_and(|m| m.contains('[') && !m.starts_with("[0]!"))
}

/// A parsed drawing part: its root start tag and its top-level anchors.
#[derive(Debug)]
pub(crate) struct Drawing {
    pub root: Vec<u8>,
    pub anchors: Vec<DrawingAnchor>,
}

fn parse_i64(s: &str) -> Option<i64> {
    s.trim().parse::<i64>().ok()
}

/// Reads a drawing part. `None` when it is not well-formed.
pub(crate) fn parse_drawing(xml: &[u8]) -> Option<Drawing> {
    let mut r = NsReader::from_reader(xml);
    let mut root: Option<Vec<u8>> = None;
    let mut anchors = Vec::new();
    let mut stack: Vec<Vec<u8>> = Vec::new();
    // State of the anchor being read.
    let mut cur: Option<DrawingAnchor> = None;
    let mut seen: rustc_hash::FxHashSet<String> = Default::default();
    let mut from = AnchorPoint::default();
    let mut to = AnchorPoint::default();
    let (mut has_from, mut has_to) = (false, false);
    // The anchor's cells are not usable (negative, past the sheet, not numbers): its chart is
    // not kept, the drawing's other anchors are.
    let mut bad = false;
    let mut ext = (0i64, 0i64);
    let mut mode = AnchorMode::TwoCell;
    let mut kind: &[u8] = b"";
    let mut chart_uri = false;
    loop {
        let pos = r.buffer_position() as usize;
        let ev = r.read_event().ok()?;
        match &ev {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(ev, Event::Empty(_));
                let ln = e.local_name().as_ref().to_vec();
                match stack.len() {
                    0 => {
                        if ln != b"wsDr" {
                            return None;
                        }
                        root = Some(xml[pos..r.buffer_position() as usize].to_vec());
                        if empty {
                            break;
                        }
                    }
                    1 => {
                        // A new top-level element: an anchor (or extension content).
                        cur = Some(DrawingAnchor {
                            raw: pos..pos,
                            chart_rid: None,
                            anchor: None,
                            shape_id: 0,
                            picture: false,
                            absolute: ln == b"absoluteAnchor",
                            max_id: 0,
                            rids: Vec::new(),
                            plain: true,
                        });
                        (has_from, has_to) = (false, false);
                        seen.clear();
                        bad = false;
                        from = AnchorPoint::default();
                        to = AnchorPoint::default();
                        ext = (0, 0);
                        chart_uri = false;
                        kind = match ln.as_slice() {
                            b"twoCellAnchor" => b"two",
                            b"oneCellAnchor" => b"one",
                            _ => b"",
                        };
                        mode = match local_attr(e, b"editAs").as_deref() {
                            Some("oneCell") => AnchorMode::OneCell,
                            Some("absolute") => AnchorMode::Absolute,
                            _ if kind == b"one" => AnchorMode::OneCell,
                            _ => AnchorMode::TwoCell,
                        };
                        if empty {
                            if let Some(mut a) = cur.take() {
                                a.raw = pos..r.buffer_position() as usize;
                                anchors.push(a);
                            }
                        }
                    }
                    _ => {
                        let parent = stack.last().map(Vec::as_slice).unwrap_or(b"");
                        if let Some(a) = cur.as_mut() {
                            a.plain &= !needs_more(&ln, e);
                            for at in e.attributes().with_checks(false).flatten() {
                                let ns = r.resolve_attribute(at.key).0;
                                if !matches!(ns, ResolveResult::Bound(n) if n.as_ref() == NS_R.as_bytes())
                                {
                                    continue;
                                }
                                let id = at.unescape_value().ok()?.into_owned();
                                // An empty id is how files say "none".
                                if !id.is_empty() && seen.insert(id.clone()) {
                                    a.rids.push(id);
                                }
                            }
                            if ln == b"cNvPr" {
                                let id = local_attr(e, b"id").and_then(|v| v.trim().parse().ok());
                                a.max_id = a.max_id.max(id.unwrap_or(0));
                            }
                            match ln.as_slice() {
                                b"from" if stack.len() == 2 => has_from = true,
                                b"to" if stack.len() == 2 => has_to = true,
                                b"ext" if stack.len() == 2 => {
                                    ext = (
                                        local_attr(e, b"cx")
                                            .and_then(|v| parse_i64(&v))
                                            .unwrap_or(0),
                                        local_attr(e, b"cy")
                                            .and_then(|v| parse_i64(&v))
                                            .unwrap_or(0),
                                    );
                                }
                                b"pic" => a.picture = true,
                                b"cNvPr" if a.shape_id == 0 => {
                                    a.shape_id = local_attr(e, b"id")
                                        .and_then(|v| v.trim().parse().ok())
                                        .unwrap_or(0);
                                }
                                b"graphicData" => {
                                    chart_uri = local_attr(e, b"uri").as_deref() == Some(NS_C);
                                }
                                b"chart"
                                    if chart_uri
                                        && parent == b"graphicData"
                                        && a.chart_rid.is_none() =>
                                {
                                    a.chart_rid = rel_id(e);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !empty {
                    stack.push(ln);
                }
            }
            Event::Text(t) => {
                if stack.len() == 4 {
                    let pt = match stack[2].as_slice() {
                        b"from" => Some(&mut from),
                        b"to" => Some(&mut to),
                        _ => None,
                    };
                    if let (Some(p), Ok(text)) = (pt, t.unescape()) {
                        let v = parse_i64(&text);
                        let cell = |max: u64| {
                            v.filter(|x| *x >= 0 && (*x as u64) <= max)
                                .and_then(|x| u32::try_from(x).ok())
                        };
                        let got = match stack[3].as_slice() {
                            // `to` may name the column / row just past the last one.
                            b"col" => cell(u64::from(vg_core::MAX_COLS_XLSX)).map(|c| p.col = c),
                            b"row" => cell(vg_core::MAX_ROWS_XLSX).map(|r| p.row = r),
                            b"colOff" => v.map(|o| p.col_off = o),
                            b"rowOff" => v.map(|o| p.row_off = o),
                            _ => Some(()),
                        };
                        bad |= got.is_none();
                    }
                }
            }
            Event::End(_) => {
                stack.pop();
                if stack.len() == 1 {
                    if let Some(mut a) = cur.take() {
                        a.raw = a.raw.start..r.buffer_position() as usize;
                        a.anchor = match kind {
                            _ if bad => None,
                            b"two" if has_from && has_to => Some(ChartAnchor {
                                from,
                                to: Some(to),
                                ext: (0, 0),
                                mode,
                            }),
                            b"one" if has_from => Some(ChartAnchor {
                                from,
                                to: None,
                                ext,
                                mode,
                            }),
                            _ => None,
                        };
                        anchors.push(a);
                    }
                }
                if stack.is_empty() {
                    break;
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
    Some(Drawing {
        root: root?,
        anchors,
    })
}

/// The anchor element `raw` with its cells set to `a` and, when given, its chart relationship to
/// `rid`. Unchanged values keep their bytes.
pub(crate) fn patch_anchor(raw: &[u8], a: &ChartAnchor, rid: Option<&str>) -> Option<Vec<u8>> {
    let mut r = Reader::from_reader(raw);
    let mut w = Writer::new(Vec::with_capacity(raw.len() + 32));
    let mut stack: Vec<Vec<u8>> = Vec::new();
    loop {
        let ev = r.read_event().ok()?;
        match &ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => {
                let ln = e.local_name().as_ref().to_vec();
                if let (b"chart", Some(rid), true) = (ln.as_slice(), rid, rel_id(e).is_some()) {
                    let mut b =
                        BytesStart::new(String::from_utf8_lossy(e.name().as_ref()).into_owned());
                    for at in e.attributes().with_checks(false).flatten() {
                        let k = at.key.as_ref();
                        if k.ends_with(b":id") && !k.starts_with(b"xmlns") {
                            let key = String::from_utf8_lossy(k).into_owned();
                            b.push_attribute((key.as_str(), rid));
                        } else {
                            b.push_attribute(at);
                        }
                    }
                    let out = if matches!(ev, Event::Empty(_)) {
                        Event::Empty(b)
                    } else {
                        Event::Start(b)
                    };
                    w.write_event(out).ok()?;
                } else {
                    w.write_event(ev.borrow()).ok()?;
                }
                if matches!(ev, Event::Start(_)) {
                    stack.push(ln);
                }
            }
            Event::End(_) => {
                stack.pop();
                w.write_event(ev.borrow()).ok()?;
            }
            Event::Text(t) if stack.len() == 3 => {
                let p = match stack[1].as_slice() {
                    b"from" => Some(a.from),
                    b"to" => a.to,
                    _ => None,
                };
                let new = p.and_then(|p| match stack[2].as_slice() {
                    b"col" => Some(i64::from(p.col)),
                    b"row" => Some(i64::from(p.row)),
                    b"colOff" => Some(p.col_off),
                    b"rowOff" => Some(p.row_off),
                    _ => None,
                });
                match new {
                    Some(v) if t.unescape().ok().and_then(|s| parse_i64(&s)) != Some(v) => {
                        w.write_event(Event::Text(BytesText::new(&v.to_string())))
                            .ok()?;
                    }
                    _ => w.write_event(ev.borrow()).ok()?,
                }
            }
            _ => w.write_event(ev.borrow()).ok()?,
        }
    }
    Some(w.into_inner())
}

/// Prefix (with its colon, or empty for the default namespace) that the root start tag binds
/// to `ns`.
pub(crate) fn prefix_for(root: &[u8], ns: &str) -> Option<String> {
    let mut r = Reader::from_reader(root);
    let Ok(Event::Start(e) | Event::Empty(e)) = r.read_event() else {
        return None;
    };
    for a in e.attributes().with_checks(false).flatten() {
        let k = a.key.as_ref();
        if a.value.as_ref() != ns.as_bytes() {
            continue;
        }
        if k == b"xmlns" {
            return Some(String::new());
        }
        if let Some(p) = k.strip_prefix(b"xmlns:") {
            return Some(format!("{}:", String::from_utf8_lossy(p)));
        }
    }
    None
}

/// The qualified name of the root element of a start tag.
fn root_name(root: &[u8]) -> String {
    let s = String::from_utf8_lossy(root);
    let s = s.trim_start_matches('<');
    s.split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("xdr:wsDr")
        .to_string()
}

fn point_xml(o: &mut String, x: &str, tag: &str, p: &AnchorPoint) {
    o.push_str(&format!(
        "<{x}{tag}><{x}col>{}</{x}col><{x}colOff>{}</{x}colOff><{x}row>{}</{x}row><{x}rowOff>{}</{x}rowOff></{x}{tag}>",
        p.col, p.col_off, p.row, p.row_off
    ));
}

/// A new anchor element framing the chart of relationship `rid`, written for a drawing whose
/// root binds the spreadsheet-drawing namespace to `x` (`xdr:`; `None`: not bound, declared on
/// the anchor).
fn new_anchor(a: &ChartAnchor, x: Option<&str>, id: u32, rid: &str) -> Vec<u8> {
    let (x, decl) = match x {
        Some(p) => (p.to_string(), String::new()),
        None => ("xdr:".to_string(), format!(" xmlns:xdr=\"{NS_XDR}\"")),
    };
    let mut o = String::with_capacity(900);
    let (tag, edit) = match (a.to, a.mode) {
        (Some(_), AnchorMode::TwoCell) => ("twoCellAnchor", ""),
        (Some(_), AnchorMode::OneCell) => ("twoCellAnchor", " editAs=\"oneCell\""),
        (Some(_), AnchorMode::Absolute) => ("twoCellAnchor", " editAs=\"absolute\""),
        (None, _) => ("oneCellAnchor", ""),
    };
    o.push_str(&format!("<{x}{tag}{decl}{edit}>"));
    point_xml(&mut o, &x, "from", &a.from);
    match a.to {
        Some(t) => point_xml(&mut o, &x, "to", &t),
        None => o.push_str(&format!(
            "<{x}ext cx=\"{}\" cy=\"{}\"/>",
            a.ext.0.max(0),
            a.ext.1.max(0)
        )),
    }
    o.push_str(&format!(
        "<{x}graphicFrame macro=\"\"><{x}nvGraphicFramePr><{x}cNvPr id=\"{id}\" name=\"Chart {id}\"/><{x}cNvGraphicFramePr/></{x}nvGraphicFramePr>\
<{x}xfrm><a:off xmlns:a=\"{NS_A}\" x=\"0\" y=\"0\"/><a:ext xmlns:a=\"{NS_A}\" cx=\"0\" cy=\"0\"/></{x}xfrm>\
<a:graphic xmlns:a=\"{NS_A}\"><a:graphicData uri=\"{NS_C}\"><c:chart xmlns:c=\"{NS_C}\" xmlns:r=\"{NS_R}\" r:id=\"{rid}\"/></a:graphicData></a:graphic>\
</{x}graphicFrame><{x}clientData/></{x}{tag}>"
    ));
    o.into_bytes()
}

/// A drawing part holding `charts`, each framed by the relationship of the same index in
/// `rids`. Charts of the opened file keep their anchor elements (moved where their model
/// moved) under their drawing's root; new ones get generated anchors. The pictures and shapes
/// `kept` (of the same drawing) stay in front of and behind the charts they were.
pub(crate) fn drawing_xml(
    charts: &[SheetChart],
    rids: &[String],
    kept: Option<&KeptDrawing>,
) -> Option<Vec<u8>> {
    let first_root = kept.map(|k| k.root.clone()).or_else(|| {
        charts
            .iter()
            .find_map(|c| c.file.as_ref().map(|f| f.root.clone()))
    });
    let root: Vec<u8> = first_root
        .as_ref()
        .map(|r| r.to_vec())
        .map(|mut r| {
            if r.ends_with(b"/>") {
                r.truncate(r.len() - 2);
                r.push(b'>');
            }
            r
        })
        .unwrap_or_else(|| {
            format!("<xdr:wsDr xmlns:xdr=\"{NS_XDR}\" xmlns:a=\"{NS_A}\">").into_bytes()
        });
    let x = prefix_for(&root, NS_XDR);
    let mut out = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#.to_vec();
    out.push(b'\n');
    out.extend_from_slice(&root);
    let mut next_id = charts
        .iter()
        .filter_map(|c| c.file.as_ref().map(|f| f.shape_id))
        .chain(kept.iter().flat_map(|k| &k.objects).map(|o| o.max_id))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut objects = kept.iter().flat_map(|k| &k.objects).peekable();
    for (c, rid) in charts.iter().zip(rids) {
        // New charts go on top.
        let order = c.file.as_ref().map(|f| f.order);
        while let Some(o) = objects.next_if(|o| order.is_none_or(|c| o.order < c)) {
            out.extend_from_slice(&o.xml()?);
        }
        match &c.file {
            // Anchors of the same drawing only: their prefixes are the root's.
            Some(f) if first_root.as_deref() == Some(&*f.root) => {
                if f.model.anchor == c.model.anchor && f.rid == *rid {
                    out.extend_from_slice(&f.anchor);
                } else {
                    out.extend_from_slice(&patch_anchor(&f.anchor, &c.model.anchor, Some(rid))?);
                }
            }
            _ => {
                next_id = next_id.saturating_add(1);
                out.extend_from_slice(&new_anchor(&c.model.anchor, x.as_deref(), next_id, rid));
            }
        }
    }
    for o in objects {
        out.extend_from_slice(&o.xml()?);
    }
    out.extend_from_slice(format!("</{}>", root_name(&root)).as_bytes());
    Some(out)
}

/// The chart part to write for `c`: the file's part with what changed rewritten, or a
/// generated one.
pub(crate) fn chart_part(c: &SheetChart) -> Option<Arc<[u8]>> {
    let Some(f) = &c.file else {
        return Some(Arc::from(chart_xml(&c.model)));
    };
    let same = Chart {
        anchor: f.model.anchor,
        ..c.model.clone()
    } == f.model;
    if same {
        return Some(f.xml.clone());
    }
    crate::chart_patch::patch_chart(&f.xml, &c.model, &f.theme).map(Arc::from)
}

/// Office's default series colours, written explicitly into new charts: a package without a
/// theme part (vastgrid writes none) would otherwise leave LibreOffice without fills.
const COLORS: [&str; 10] = [
    "4472C4", "ED7D31", "A5A5A5", "FFC000", "5B9BD5", "70AD47", "264478", "9E480E", "636363",
    "997300",
];

/// `<a:solidFill>` of palette colour `i`.
pub(crate) fn auto_fill(i: usize) -> String {
    let c = COLORS[i % COLORS.len()];
    format!("<a:solidFill><a:srgbClr val=\"{c}\"/></a:solidFill>")
}

/// The fill of series `i` of a chart.
pub(crate) fn fill_xml(fill: SeriesFill, i: usize) -> String {
    match fill {
        SeriesFill::Auto => auto_fill(i),
        SeriesFill::Rgb([r, g, b]) => {
            format!("<a:solidFill><a:srgbClr val=\"{r:02X}{g:02X}{b:02X}\"/></a:solidFill>")
        }
        SeriesFill::None => "<a:noFill/>".to_string(),
    }
}

/// Number of points `s` reads (its cells, or its literal values).
fn points(s: Option<&ChartSource>) -> usize {
    match s {
        Some(ChartSource { range: Some(r), .. }) => {
            (r.range.rows() * u64::from(r.range.cols())) as usize
        }
        Some(s) => s.cache.len(),
        None => 0,
    }
}

fn esc(s: &str) -> String {
    let mut v = Vec::new();
    crate::util::push_xml_text(&mut v, &crate::util::xml_chars(s));
    String::from_utf8(v).unwrap_or_default()
}

pub(crate) fn source_text(s: &ChartSource) -> Option<String> {
    match s.cache.first() {
        Some(Value::Text(t)) => Some(t.to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// `<c:tx>` of a series or title: a reference, or literal text. `rich` says it is a title's
/// (formatted text), with the text body properties to use.
pub(crate) fn tx_xml(s: &ChartSource, rich: Option<&str>) -> String {
    if let Some(f) = &s.formula {
        // The text it had: LibreOffice shows that rather than the cell for a title.
        let cache = source_text(s).map_or_else(String::new, |t| {
            format!(
                "<c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>{}</c:v></c:pt></c:strCache>",
                esc(&t)
            )
        });
        return format!(
            "<c:tx><c:strRef><c:f>{}</c:f>{cache}</c:strRef></c:tx>",
            esc(f)
        );
    }
    let t = esc(&source_text(s).unwrap_or_default());
    match rich {
        Some(body) => format!(
            "<c:tx><c:rich>{body}<a:lstStyle/><a:p><a:r><a:t>{t}</a:t></a:r></a:p></c:rich></c:tx>"
        ),
        None => format!("<c:tx><c:v>{t}</c:v></c:tx>"),
    }
}

/// Text body of a title: read upwards (a vertical axis) or across.
pub(crate) fn title_body(upright: bool) -> &'static str {
    if upright {
        "<a:bodyPr rot=\"-5400000\" vert=\"horz\"/>"
    } else {
        "<a:bodyPr/>"
    }
}

/// A `<c:title>` element.
pub(crate) fn title_xml(s: &ChartSource, upright: bool) -> String {
    format!(
        "<c:title>{}<c:overlay val=\"0\"/></c:title>",
        tx_xml(s, Some(title_body(upright)))
    )
}

pub(crate) fn data_xml(o: &mut String, tag: &str, s: &ChartSource, numeric: bool) {
    let Some(f) = &s.formula else {
        // Literal values.
        let n = s.cache.len();
        if numeric {
            o.push_str(&format!("<c:{tag}><c:numLit><c:ptCount val=\"{n}\"/>"));
            for (i, v) in s.cache.iter().enumerate() {
                if let Value::Number(x) = v {
                    o.push_str(&format!("<c:pt idx=\"{i}\"><c:v>{x}</c:v></c:pt>"));
                }
            }
            o.push_str(&format!("</c:numLit></c:{tag}>"));
        } else {
            o.push_str(&format!("<c:{tag}><c:strLit><c:ptCount val=\"{n}\"/>"));
            for (i, v) in s.cache.iter().enumerate() {
                let t = match v {
                    Value::Text(t) => t.to_string(),
                    Value::Number(x) => x.to_string(),
                    _ => continue,
                };
                o.push_str(&format!("<c:pt idx=\"{i}\"><c:v>{}</c:v></c:pt>", esc(&t)));
            }
            o.push_str(&format!("</c:strLit></c:{tag}>"));
        }
        return;
    };
    let r = if numeric { "numRef" } else { "strRef" };
    o.push_str(&format!(
        "<c:{tag}><c:{r}><c:f>{}</c:f></c:{r}></c:{tag}>",
        esc(f)
    ));
}

/// The start tag of a plot group and what comes before its series.
pub(crate) fn group_open(kind: ChartKind, grouping: ChartGrouping) -> String {
    let g = grouping_val(kind, grouping);
    match kind {
        ChartKind::Column | ChartKind::Bar | ChartKind::Other => format!(
            "<c:barChart><c:barDir val=\"{}\"/><c:grouping val=\"{g}\"/><c:varyColors val=\"0\"/>",
            if kind == ChartKind::Bar { "bar" } else { "col" }
        ),
        ChartKind::Line => {
            format!("<c:lineChart><c:grouping val=\"{g}\"/><c:varyColors val=\"0\"/>")
        }
        ChartKind::Area => {
            format!("<c:areaChart><c:grouping val=\"{g}\"/><c:varyColors val=\"0\"/>")
        }
        ChartKind::Pie => "<c:pieChart><c:varyColors val=\"1\"/>".to_string(),
        ChartKind::Scatter => {
            "<c:scatterChart><c:scatterStyle val=\"lineMarker\"/><c:varyColors val=\"0\"/>"
                .to_string()
        }
    }
}

/// The value of `<c:grouping>`.
pub(crate) fn grouping_val(kind: ChartKind, grouping: ChartGrouping) -> &'static str {
    match (grouping, kind) {
        (ChartGrouping::Stacked, _) => "stacked",
        (ChartGrouping::PercentStacked, _) => "percentStacked",
        (ChartGrouping::Standard, ChartKind::Column | ChartKind::Bar | ChartKind::Other) => {
            "clustered"
        }
        (ChartGrouping::Standard, _) => "standard",
    }
}

/// What follows a plot group's series, and its end tag. `ids` are its category and value axes.
pub(crate) fn group_close(kind: ChartKind, grouping: ChartGrouping, ids: (&str, &str)) -> String {
    let ax = format!("<c:axId val=\"{}\"/><c:axId val=\"{}\"/>", ids.0, ids.1);
    match kind {
        ChartKind::Column | ChartKind::Bar | ChartKind::Other => format!(
            "<c:gapWidth val=\"150\"/>{}{ax}</c:barChart>",
            if grouping == ChartGrouping::Standard {
                ""
            } else {
                "<c:overlap val=\"100\"/>"
            }
        ),
        ChartKind::Line => format!("<c:marker val=\"1\"/>{ax}</c:lineChart>"),
        ChartKind::Area => format!("{ax}</c:areaChart>"),
        ChartKind::Pie => "<c:firstSliceAng val=\"0\"/></c:pieChart>".to_string(),
        ChartKind::Scatter => format!("{ax}</c:scatterChart>"),
    }
}

/// Shape properties (and markers) of a series drawn with `fill` in a chart of `kind`.
pub(crate) fn series_style(kind: ChartKind, fill: &str) -> String {
    match kind {
        ChartKind::Line => format!(
            "<c:spPr><a:ln w=\"28575\" cap=\"rnd\">{fill}<a:round/></a:ln></c:spPr><c:marker><c:symbol val=\"none\"/></c:marker>"
        ),
        ChartKind::Scatter => format!(
            "<c:spPr><a:ln w=\"19050\" cap=\"rnd\"><a:noFill/><a:round/></a:ln></c:spPr><c:marker><c:symbol val=\"circle\"/><c:size val=\"5\"/><c:spPr>{fill}</c:spPr></c:marker>"
        ),
        ChartKind::Column | ChartKind::Bar | ChartKind::Other => {
            format!("<c:spPr>{fill}</c:spPr><c:invertIfNegative val=\"0\"/>")
        }
        ChartKind::Area => format!("<c:spPr>{fill}</c:spPr>"),
        ChartKind::Pie => "<c:spPr><a:ln w=\"19050\"><a:solidFill><a:srgbClr val=\"FFFFFF\"/></a:solidFill></a:ln></c:spPr>".to_string(),
    }
}

/// One colour per slice of a pie chart's series.
pub(crate) fn slices(val: Option<&ChartSource>) -> String {
    (0..points(val).min(255))
        .map(|p| {
            format!(
                "<c:dPt><c:idx val=\"{p}\"/><c:bubble3D val=\"0\"/><c:spPr>{}</c:spPr></c:dPt>",
                auto_fill(p)
            )
        })
        .collect()
}

/// A `<c:ser>` of a chart of `kind`, with index and order `i`.
pub(crate) fn ser_xml(kind: ChartKind, i: usize, s: &ChartSeries) -> String {
    let mut o = format!("<c:ser><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>");
    if let Some(n) = &s.name {
        o.push_str(&tx_xml(n, None));
    }
    o.push_str(&series_style(
        kind,
        &fill_xml(s.fill, usize::from(s.color_no)),
    ));
    if kind == ChartKind::Pie {
        o.push_str(&slices(s.val.as_ref()));
    }
    let (cat, val) = data_tags(kind);
    if let Some(x) = &s.cat {
        data_xml(&mut o, cat, x, kind == ChartKind::Scatter);
    }
    if let Some(v) = &s.val {
        data_xml(&mut o, val, v, true);
    }
    if matches!(kind, ChartKind::Line | ChartKind::Scatter) {
        o.push_str("<c:smooth val=\"0\"/>");
    }
    o.push_str("</c:ser>");
    o
}

/// The elements holding a series' categories and values.
pub(crate) fn data_tags(kind: ChartKind) -> (&'static str, &'static str) {
    if kind == ChartKind::Scatter {
        ("xVal", "yVal")
    } else {
        ("cat", "val")
    }
}

/// Positions (`axPos`) of the category and value axes.
pub(crate) fn axis_pos(kind: ChartKind) -> (&'static str, &'static str) {
    if kind == ChartKind::Bar {
        ("l", "b")
    } else {
        ("b", "l")
    }
}

/// `crossBetween` of the value axis.
pub(crate) fn cross_between(kind: ChartKind) -> &'static str {
    match kind {
        ChartKind::Scatter | ChartKind::Area | ChartKind::Line => "midCat",
        _ => "between",
    }
}

/// The axes of a chart of `kind` (none for a pie chart).
pub(crate) fn axes_xml(
    kind: ChartKind,
    ids: (&str, &str),
    cat_title: Option<&ChartSource>,
    val_title: Option<&ChartSource>,
) -> String {
    if kind == ChartKind::Pie {
        return String::new();
    }
    let scaling = "<c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:delete val=\"0\"/>";
    let ticks = "<c:numFmt formatCode=\"General\" sourceLinked=\"1\"/><c:majorTickMark val=\"out\"/><c:minorTickMark val=\"none\"/><c:tickLblPos val=\"nextTo\"/>";
    let (cat, val) = ids;
    let (cat_pos, val_pos) = axis_pos(kind);
    let bar = kind == ChartKind::Bar;
    let ct = cat_title.map_or_else(String::new, |t| title_xml(t, bar));
    let vt = val_title.map_or_else(String::new, |t| title_xml(t, !bar));
    let mut o = if kind == ChartKind::Scatter {
        format!("<c:valAx><c:axId val=\"{cat}\"/>{scaling}<c:axPos val=\"{cat_pos}\"/>{ct}{ticks}<c:crossAx val=\"{val}\"/><c:crosses val=\"autoZero\"/><c:crossBetween val=\"midCat\"/></c:valAx>")
    } else {
        format!("<c:catAx><c:axId val=\"{cat}\"/>{scaling}<c:axPos val=\"{cat_pos}\"/>{ct}{ticks}<c:crossAx val=\"{val}\"/><c:crosses val=\"autoZero\"/><c:auto val=\"1\"/><c:lblAlgn val=\"ctr\"/><c:lblOffset val=\"100\"/><c:noMultiLvlLbl val=\"0\"/></c:catAx>")
    };
    o.push_str(&format!("<c:valAx><c:axId val=\"{val}\"/>{scaling}<c:axPos val=\"{val_pos}\"/><c:majorGridlines/>{vt}{ticks}<c:crossAx val=\"{cat}\"/><c:crosses val=\"autoZero\"/><c:crossBetween val=\"{}\"/></c:valAx>", cross_between(kind)));
    o
}

/// The value of `<c:legendPos>`.
pub(crate) fn legend_val(p: LegendPos) -> &'static str {
    match p {
        LegendPos::Right => "r",
        LegendPos::Left => "l",
        LegendPos::Top => "t",
        LegendPos::Bottom => "b",
    }
}

pub(crate) fn legend_xml(p: LegendPos) -> String {
    format!(
        "<c:legend><c:legendPos val=\"{}\"/><c:overlay val=\"0\"/></c:legend>",
        legend_val(p)
    )
}

/// Axis ids of generated axes.
pub(crate) const AXES: (&str, &str) = ("500000001", "500000002");

/// A chart part for a new chart (written the way Excel writes a default chart of that type).
/// New charts have one plot group: combination charts only come from files, which are patched.
pub(crate) fn chart_xml(c: &Chart) -> Vec<u8> {
    let mut o = String::with_capacity(2048);
    o.push_str(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#);
    o.push('\n');
    o.push_str(&format!(
        "<c:chartSpace xmlns:c=\"{NS_C}\" xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\"><c:roundedCorners val=\"0\"/><c:chart>"
    ));
    match &c.title {
        Some(t) => {
            o.push_str(&title_xml(t, false));
            o.push_str("<c:autoTitleDeleted val=\"0\"/>");
        }
        None => o.push_str("<c:autoTitleDeleted val=\"1\"/>"),
    }
    o.push_str("<c:plotArea><c:layout/>");
    o.push_str(&group_open(c.kind, c.grouping));
    for (i, s) in c.series.iter().enumerate() {
        o.push_str(&ser_xml(c.kind, i, s));
    }
    o.push_str(&group_close(c.kind, c.grouping, AXES));
    o.push_str(&axes_xml(
        c.kind,
        AXES,
        c.cat_title.as_ref(),
        c.val_title.as_ref(),
    ));
    o.push_str("</c:plotArea>");
    if c.legend {
        o.push_str(&legend_xml(c.legend_pos));
    }
    o.push_str(&format!(
        "<c:plotVisOnly val=\"{}\"/><c:dispBlanksAs val=\"gap\"/></c:chart></c:chartSpace>",
        u8::from(!c.plot_hidden)
    ));
    o.into_bytes()
}

/// A chart part to write: its number (`xl/charts/chart{no}.xml`), bytes and related parts.
pub(crate) struct ChartOut {
    pub no: usize,
    pub xml: Arc<[u8]>,
    pub extras: Arc<[ChartExtra]>,
}

/// A sheet's drawing to write: the part, its relationships (id, chart number) and the charts.
pub(crate) struct DrawingOut {
    pub xml: Vec<u8>,
    pub rels: Vec<(String, usize)>,
    pub charts: Vec<ChartOut>,
    /// The relationships of its pictures and shapes.
    pub object_rels: Vec<ObjectRel>,
    /// The theme part of the file the charts and shapes came from.
    pub theme: Option<Arc<[u8]>>,
    /// Charts that could not be written (their parts did not parse again).
    pub failed: usize,
}

/// Everything a sheet with `charts` and the pictures and shapes `kept` writes, the charts
/// numbered from `first_no`. `None` when nothing can be written.
pub(crate) fn build_drawing(
    charts: &[SheetChart],
    kept: Option<&KeptDrawing>,
    first_no: usize,
) -> Option<DrawingOut> {
    let mut ok = Vec::new();
    let mut parts = Vec::new();
    let mut failed = 0;
    for c in charts {
        match chart_part(c) {
            Some(x) => {
                ok.push(c.clone());
                parts.push(x);
            }
            None => failed += 1,
        }
    }
    if ok.is_empty() && kept.is_none() {
        return None;
    }
    // Relationship ids: a file chart keeps its own (unless another chart took it), new charts
    // get the first free `rIdN`.
    let object_rels = kept.map(|k| k.used_rels()).unwrap_or_default();
    let mut used: rustc_hash::FxHashSet<String> =
        object_rels.iter().map(|r| r.id.clone()).collect();
    let mut rids: Vec<Option<String>> = ok
        .iter()
        .map(|c| {
            c.file
                .as_ref()
                .filter(|f| used.insert(f.rid.clone()))
                .map(|f| f.rid.clone())
        })
        .collect();
    let mut n = 1usize;
    for r in rids.iter_mut().filter(|r| r.is_none()) {
        while used.contains(&format!("rId{n}")) {
            n += 1;
        }
        let id = format!("rId{n}");
        used.insert(id.clone());
        *r = Some(id);
    }
    let rids: Vec<String> = rids.into_iter().map(Option::unwrap_or_default).collect();
    let xml = drawing_xml(&ok, &rids, kept)?;
    let charts: Vec<ChartOut> = ok
        .iter()
        .zip(parts)
        .enumerate()
        .map(|(i, (c, xml))| ChartOut {
            no: first_no + i,
            xml,
            extras: c
                .file
                .as_ref()
                .map_or_else(|| Arc::from(Vec::new()), |f| f.extras.clone()),
        })
        .collect();
    Some(DrawingOut {
        xml,
        theme: ok
            .iter()
            .find_map(|c| c.file.as_ref().and_then(|f| f.theme_part.clone()))
            .or_else(|| kept.and_then(|k| k.theme.clone())),
        object_rels,
        rels: rids.into_iter().zip(charts.iter().map(|c| c.no)).collect(),
        charts,
        failed,
    })
}

/// File name of related part `j` of chart `no` (`style3.xml`); unique within the chart.
pub(crate) fn extra_name(e: &ChartExtra, no: usize, j: usize, all: &[ChartExtra]) -> String {
    let dup = all[..j].iter().any(|o| o.stem == e.stem && o.ext == e.ext);
    if dup {
        format!("{}{no}_{j}{}", e.stem, e.ext)
    } else {
        format!("{}{no}{}", e.stem, e.ext)
    }
}

/// Budget of chart bytes read for one workbook.
pub(crate) struct ReadCap {
    pub left: u64,
}

pub(crate) fn read_part(pkg: &mut Package, part: &str, cap: &mut ReadCap) -> Option<Arc<[u8]>> {
    use std::io::Read as _;
    let (r, size) = pkg.open_part(part, None).ok()??;
    if size > MAX_PART || size > cap.left {
        return None;
    }
    let mut v = Vec::with_capacity(size as usize);
    r.take(MAX_PART + 1).read_to_end(&mut v).ok()?;
    if v.len() as u64 > MAX_PART {
        return None;
    }
    cap.left = cap.left.saturating_sub(v.len() as u64);
    Some(Arc::from(v))
}

/// The workbook's theme, read from its part: the colours, and the part itself when it can be
/// carried over (one that uses pictures cannot).
pub(crate) fn read_theme(
    pkg: &mut Package,
    part: Option<&str>,
    cap: &mut ReadCap,
) -> (Arc<Theme>, Option<Arc<[u8]>>) {
    let read = part.and_then(|p| {
        let xml = read_part(pkg, p, cap)?;
        let theme = Theme::parse(&xml)?;
        // Saved files are transitional: a part of a strict one does not belong in them.
        let strict = xml.windows(13).any(|w| w == b"purl.oclc.org");
        let alone = !strict && pkg.rels(p).is_ok_and(|r| r.is_empty());
        Some((Arc::new(theme), alone.then_some(xml)))
    });
    read.unwrap_or_default()
}

/// Charts of the worksheet whose drawing part is `drawing`.
pub(crate) fn read_sheet_charts(
    pkg: &mut Package,
    drawing: &str,
    theme: &(Arc<Theme>, Option<Arc<[u8]>>),
    cap: &mut ReadCap,
) -> SheetCharts {
    let mut out = SheetCharts::default();
    let Some(xml) = read_part(pkg, drawing, cap) else {
        out.unreadable = true;
        return out;
    };
    let Some(d) = parse_drawing(&xml) else {
        out.unreadable = true;
        return out;
    };
    let rels = pkg.rels(drawing).unwrap_or_default();
    let root: Arc<[u8]> = Arc::from(d.root);
    for (order, a) in d.anchors.iter().enumerate() {
        let chart = (|| {
            let rid = a.chart_rid.as_ref()?;
            // Grouped with a picture, say, or with a link: its other parts would be missing.
            if a.rids.iter().any(|r| r != rid) {
                return None;
            }
            let anchor = a.anchor?;
            let rel = rels
                .iter()
                .find(|r| &r.id == rid && !r.external && r.is("chart"))?;
            let part = rel.target.clone();
            if !pkg
                .content_type(&part)
                .is_some_and(|t| t.eq_ignore_ascii_case(CT_CHART))
            {
                return None;
            }
            let cxml = read_part(pkg, &part, cap)?;
            let model = parse_chart(&cxml, anchor, &theme.0)?;
            let mut extras = Vec::new();
            for cr in pkg.rels(&part).ok()? {
                if cr.external || !(cr.is("chartStyle") || cr.is("chartColorStyle")) {
                    // Embedded workbooks, user shapes, theme overrides, images: not carried.
                    return None;
                }
                let content_type = pkg.content_type(&cr.target)?.to_string();
                let file = cr.target.rsplit('/').next().unwrap_or("part.xml");
                let (base, ext) = match file.rfind('.') {
                    Some(i) => (&file[..i], &file[i..]),
                    None => (file, ""),
                };
                let stem = base.trim_end_matches(|c: char| c.is_ascii_digit());
                let stem = if stem.is_empty() { "part" } else { stem };
                extras.push(ChartExtra {
                    rid: cr.id.clone(),
                    rel_type: cr.typ.clone(),
                    content_type,
                    stem: stem.to_string(),
                    ext: ext.to_string(),
                    xml: read_part(pkg, &cr.target, cap)?,
                });
            }
            Some(Arc::new(FileChart {
                root: root.clone(),
                anchor: Arc::from(xml.get(a.raw.clone())?),
                rid: rid.clone(),
                shape_id: a.shape_id,
                order,
                xml: cxml,
                extras: Arc::from(extras),
                theme: theme.0.clone(),
                theme_part: theme.1.clone(),
                model,
            }))
        })();
        out.charts.extend(chart);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAWING: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><xdr:twoCellAnchor editAs="oneCell"><xdr:from><xdr:col>4</xdr:col><xdr:colOff>12700</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>11</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>16</xdr:row><xdr:rowOff>95250</xdr:rowOff></xdr:to><xdr:graphicFrame macro=""><xdr:nvGraphicFramePr><xdr:cNvPr id="2" name="Chart 1"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>20</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>22</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp macro="" textlink=""><xdr:nvSpPr><xdr:cNvPr id="3" name="Box"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#;

    const CHART: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><c:chart><c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>Sales &amp; costs</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea><c:barChart><c:barDir val="bar"/><c:grouping val="stacked"/><c:ser><c:idx val="0"/><c:order val="0"/><c:tx><c:strRef><c:f>Data!$B$1</c:f><c:strCache><c:ptCount val="1"/><c:pt idx="0"><c:v>Sales</c:v></c:pt></c:strCache></c:strRef></c:tx><c:cat><c:strRef><c:f>Data!$A$2:$A$4</c:f><c:strCache><c:ptCount val="3"/><c:pt idx="0"><c:v>a</c:v></c:pt><c:pt idx="2"><c:v>c</c:v></c:pt></c:strCache></c:strRef></c:cat><c:val><c:numRef><c:f>Data!$B$2:$B$4</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>1.5</c:v></c:pt><c:pt idx="1"><c:v>2</c:v></c:pt><c:pt idx="2"><c:v>3</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser><c:ser><c:idx val="1"/><c:order val="1"/><c:tx><c:v>Literal</c:v></c:tx><c:val><c:numLit><c:ptCount val="2"/><c:pt idx="1"><c:v>7</c:v></c:pt></c:numLit></c:val></c:ser><c:axId val="1"/><c:axId val="2"/></c:barChart><c:lineChart><c:ser><c:idx val="2"/></c:ser></c:lineChart><c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>Axis</a:t></a:r></a:p></c:rich></c:tx></c:title></c:catAx></c:plotArea><c:legend><c:legendPos val="r"/></c:legend></c:chart></c:chartSpace>"#;

    fn anchor() -> ChartAnchor {
        ChartAnchor::cells(0, 0, 1, 1)
    }

    #[test]
    fn drawing_anchors() {
        let d = parse_drawing(DRAWING.as_bytes()).unwrap();
        assert!(d.root.starts_with(b"<xdr:wsDr "));
        assert_eq!(d.anchors.len(), 2);
        let a = &d.anchors[0];
        assert_eq!(a.chart_rid.as_deref(), Some("rId1"));
        assert_eq!(a.shape_id, 2);
        let an = a.anchor.unwrap();
        assert_eq!(an.mode, AnchorMode::OneCell);
        assert_eq!((an.from.col, an.from.col_off, an.from.row), (4, 12700, 1));
        let to = an.to.unwrap();
        assert_eq!((to.col, to.row, to.row_off), (11, 16, 95250));
        let raw = &DRAWING.as_bytes()[a.raw.clone()];
        assert!(raw.starts_with(b"<xdr:twoCellAnchor editAs"));
        assert!(raw.ends_with(b"</xdr:twoCellAnchor>"));
        assert!(d.anchors[1].chart_rid.is_none());
        assert!(parse_drawing(b"<xdr:wsDr><xdr:twoCellAnchor></xdr:wsDr>").is_none());
        assert!(parse_drawing(b"<other/>").is_none());
    }

    #[test]
    fn chart_model() {
        let c = parse_chart(CHART.as_bytes(), anchor(), &Theme::default()).unwrap();
        assert_eq!(c.kind, ChartKind::Bar);
        assert_eq!(c.grouping, ChartGrouping::Stacked);
        assert!(c.legend);
        let t = c.title.as_ref().unwrap();
        assert_eq!(t.cache[0], Value::Text(Arc::from("Sales & costs")));
        assert_eq!(c.series.len(), 3, "the line group's series too");
        assert_eq!(c.more.len(), 1);
        assert_eq!(c.cat_title, Some(ChartSource::text("Axis")));
        let s = &c.series[0];
        assert_eq!(
            s.name.as_ref().unwrap().formula.as_deref(),
            Some("Data!$B$1")
        );
        let cat = s.cat.as_ref().unwrap();
        assert_eq!(cat.range.as_ref().unwrap().range.r1, 3);
        assert_eq!(cat.cache.len(), 3);
        assert_eq!(cat.cache[1], Value::Empty);
        let val = s.val.as_ref().unwrap();
        assert_eq!(val.cache[0], Value::Number(1.5));
        let lit = &c.series[1];
        assert_eq!(
            lit.name.as_ref().unwrap().cache[0],
            Value::Text(Arc::from("Literal"))
        );
        let v = lit.val.as_ref().unwrap();
        assert!(v.formula.is_none());
        assert_eq!(v.cache.to_vec(), vec![Value::Empty, Value::Number(7.0)]);
    }

    #[test]
    fn patches_only_what_moved() {
        let d = parse_drawing(DRAWING.as_bytes()).unwrap();
        let raw = &DRAWING.as_bytes()[d.anchors[0].raw.clone()];
        let mut a = d.anchors[0].anchor.unwrap();
        assert_eq!(patch_anchor(raw, &a, Some("rId1")).unwrap(), raw);
        a.from.row = 7;
        let p = String::from_utf8(patch_anchor(raw, &a, Some("rId9")).unwrap()).unwrap();
        assert!(
            p.contains("<xdr:row>7</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"),
            "{p}"
        );
        assert!(p.contains("<xdr:row>16</xdr:row>"), "{p}");
        assert!(p.contains(r#"r:id="rId9""#), "{p}");
    }

    #[test]
    fn new_chart_parts_read_back() {
        for kind in [
            ChartKind::Column,
            ChartKind::Bar,
            ChartKind::Line,
            ChartKind::Pie,
            ChartKind::Scatter,
            ChartKind::Area,
        ] {
            let mut c = Chart::from_range(
                kind,
                "My Data",
                vg_core::CellRange {
                    r0: 0,
                    c0: 0,
                    r1: 9,
                    c1: 2,
                },
                true,
                true,
                ChartAnchor::cells(1, 4, 15, 7),
            );
            c.title = Some(ChartSource::text("A & B\u{1}"));
            c.legend_pos = LegendPos::Bottom;
            c.plot_hidden = true;
            if kind != ChartKind::Pie {
                c.cat_title = Some(ChartSource::text("X"));
                c.val_title = Some(ChartSource::text("Y"));
            }
            let xml = chart_xml(&c);
            let back = parse_chart(&xml, c.anchor, &Theme::default()).unwrap();
            assert_eq!(back.kind, kind);
            assert_eq!(back.series.len(), c.series.len());
            assert_eq!(back.legend, c.legend);
            assert!(back.plot_hidden);
            assert_eq!(
                back.legend_pos,
                if c.legend {
                    c.legend_pos
                } else {
                    LegendPos::Right
                }
            );
            assert_eq!(
                (&back.cat_title, &back.val_title),
                (&c.cat_title, &c.val_title)
            );
            for (a, b) in back.sources().zip(c.sources()) {
                assert_eq!(a.formula, b.formula, "{kind:?}");
                assert_eq!(a.range, b.range);
            }
            assert_eq!(
                back.title.unwrap().cache[0],
                Value::Text(Arc::from("A & B"))
            );
            let sc = SheetChart::new(c.clone());
            let d = drawing_xml(&[sc], &["rId1".to_string()], None).unwrap();
            let pd = parse_drawing(&d).unwrap();
            assert_eq!(pd.anchors.len(), 1);
            assert_eq!(pd.anchors[0].anchor, Some(c.anchor));
            assert_eq!(pd.anchors[0].chart_rid.as_deref(), Some("rId1"));
        }
    }

    #[test]
    fn drawing_keeps_file_anchors_and_adds_new_ones() {
        let d = parse_drawing(DRAWING.as_bytes()).unwrap();
        let a = &d.anchors[0];
        let model = parse_chart(CHART.as_bytes(), a.anchor.unwrap(), &Theme::default()).unwrap();
        let f = Arc::new(FileChart {
            root: Arc::from(d.root.clone()),
            anchor: Arc::from(&DRAWING.as_bytes()[a.raw.clone()]),
            rid: "rId1".into(),
            shape_id: 2,
            order: 0,
            xml: Arc::from(CHART.as_bytes()),
            extras: Arc::from(Vec::new()),
            theme: Arc::default(),
            theme_part: None,
            model: model.clone(),
        });
        let kept = SheetChart {
            model: model.clone(),
            file: Some(f.clone()),
        };
        let new = SheetChart::new(Chart::from_range(
            ChartKind::Line,
            "S",
            vg_core::CellRange {
                r0: 0,
                c0: 0,
                r1: 3,
                c1: 0,
            },
            false,
            false,
            ChartAnchor::cells(30, 0, 5, 5),
        ));
        let out = drawing_xml(&[kept.clone(), new], &["rId1".into(), "rId2".into()], None).unwrap();
        let p = parse_drawing(&out).unwrap();
        assert_eq!(p.anchors.len(), 2);
        assert_eq!(&out[p.anchors[0].raw.clone()], &*f.anchor);
        assert_eq!(p.anchors[1].shape_id, 3);
        assert_eq!(p.anchors[1].anchor.unwrap().from.row, 30);
        assert!(String::from_utf8_lossy(&out).ends_with("</xdr:wsDr>"));
        // An unmoved chart keeps its part byte for byte.
        assert_eq!(&*chart_part(&kept).unwrap(), CHART.as_bytes());
    }
}
