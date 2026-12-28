//! Workbook-level parts: workbook.xml (sheets, props, defined names), styles.xml and
//! sharedStrings.xml.
use crate::datefmt::numfmt_is_date;
use crate::keep::{Capture, RawCapture, DXF_STOP, MAX_CF_BYTES};
use crate::opc::{attr, truthy, xml_err, xml_reader, Package, Rel};
use crate::shift::strip_xlfn;
use crate::util::{decode_text, utf16_len};
use quick_xml::events::{BytesStart, Event};
use rustc_hash::FxHashMap;
use std::io::Read;
use std::sync::Arc;
use vg_core::{
    Border, BorderStyle, Borders, CellXf, CoreError, DateSystem, DefinedName, HAlign, Result,
    SheetId, StyleId, StyleSheet, Underline, VAlign, WorkbookProps, DEFAULT_FONT_HALF_PTS,
    MAX_CELL_CHARS,
};

/// Text captured for one cell / shared string is capped (the rest is dropped with a warning).
pub(crate) const MAX_TEXT_BYTES: usize = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SheetKind {
    Work,
    Chart,
    Dialog,
    Macro,
}

#[derive(Clone, Debug)]
pub(crate) struct SheetEntry {
    pub name: String,
    pub hidden: bool,
    pub very_hidden: bool,
    pub part: Option<String>,
    pub kind: SheetKind,
}

pub(crate) struct Structure {
    /// The sheet the workbook opens on (`activeTab`).
    pub active: usize,
    pub sheets: Vec<SheetEntry>,
    pub props: WorkbookProps,
    pub names: Vec<DefinedName>,
    pub sst_part: Option<String>,
    pub styles_part: Option<String>,
    pub metadata_part: Option<String>,
    pub theme_part: Option<String>,
    /// `<externalReferences>`: the part of each external link in file order (the `n` of
    /// `[n]`); None when its relationship is missing.
    pub external_parts: Vec<Option<String>>,
}

/// Locates and parses the workbook part. Rejects macro-enabled and binary workbooks.
pub(crate) fn read_structure(pkg: &mut Package) -> Result<Structure> {
    let root = pkg.rels("")?;
    let wb = root
        .iter()
        .find(|r| r.is("officeDocument") && !r.external)
        .map(|r| r.target.clone())
        .filter(|t| pkg.has(t))
        .or_else(|| {
            pkg.has("xl/workbook.xml")
                .then(|| "xl/workbook.xml".to_string())
        })
        .ok_or_else(|| CoreError::Parse("no workbook part found".into()))?;
    if let Some(ct) = pkg.content_type(&wb) {
        let ct = ct.to_ascii_lowercase();
        if ct.contains("macroenabled") {
            return Err(CoreError::Unsupported(
                "macro-enabled workbook (.xlsm/.xltm/.xlsb): VBA is not supported".into(),
            ));
        }
        if ct.contains("binary") {
            return Err(CoreError::Unsupported("binary workbook (.xlsb)".into()));
        }
    }
    let rels = pkg.rels(&wb)?;
    let by_id: FxHashMap<&str, &Rel> = rels.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut s = Structure {
        active: 0,
        sheets: Vec::new(),
        props: WorkbookProps::default(),
        names: Vec::new(),
        sst_part: rels
            .iter()
            .find(|r| r.is("sharedStrings") && !r.external)
            .map(|r| r.target.clone()),
        styles_part: rels
            .iter()
            .find(|r| r.is("styles") && !r.external)
            .map(|r| r.target.clone()),
        metadata_part: rels
            .iter()
            .find(|r| r.is("sheetMetadata") && !r.external)
            .map(|r| r.target.clone()),
        theme_part: rels
            .iter()
            .find(|r| r.is("theme") && !r.external)
            .map(|r| r.target.clone()),
        external_parts: Vec::new(),
    };
    let Some((r, _)) = pkg.open_part(&wb, None)? else {
        return Err(CoreError::Parse("workbook part missing".into()));
    };
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut name: Option<DefinedName> = None;
    let mut text = Vec::new();
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(ev, Event::Empty(_));
                match e.local_name().as_ref() {
                    b"workbookPr" => {
                        if truthy(attr(e, b"date1904")) {
                            s.props.date_system = DateSystem::Y1904;
                        }
                    }
                    b"workbookView" => {
                        if let Some(i) = attr(e, b"activeTab").and_then(|v| v.parse().ok()) {
                            s.active = i;
                        }
                    }
                    b"calcPr" => {
                        s.props.manual_calc = attr(e, b"calcMode").as_deref() == Some("manual");
                        s.props.iterate = truthy(attr(e, b"iterate"));
                        s.props.full_calc_on_load = truthy(attr(e, b"fullCalcOnLoad"));
                    }
                    b"externalReference" => {
                        let part = attr(e, b"id")
                            .as_deref()
                            .and_then(|id| by_id.get(id))
                            .filter(|r| r.is("externalLink") && !r.external)
                            .map(|r| r.target.clone());
                        if s.external_parts.len() < crate::external::MAX_LINKS + 1 {
                            s.external_parts.push(part);
                        }
                    }
                    b"sheet" => {
                        let rid = attr(e, b"id");
                        let rel = rid.as_deref().and_then(|id| by_id.get(id));
                        let kind = match rel {
                            Some(r) if r.is("chartsheet") => SheetKind::Chart,
                            Some(r) if r.is("dialogsheet") => SheetKind::Dialog,
                            Some(r) if r.is("xlMacrosheet") || r.is("xlIntlMacrosheet") => {
                                SheetKind::Macro
                            }
                            _ => SheetKind::Work,
                        };
                        let state = attr(e, b"state").unwrap_or_default();
                        s.sheets.push(SheetEntry {
                            name: attr(e, b"name")
                                .unwrap_or_else(|| format!("Sheet{}", s.sheets.len() + 1)),
                            hidden: state == "hidden" || state == "veryHidden",
                            very_hidden: state == "veryHidden",
                            part: rel.filter(|r| !r.external).map(|r| r.target.clone()),
                            kind,
                        });
                    }
                    b"definedName" => {
                        let dn = DefinedName {
                            name: attr(e, b"name").unwrap_or_default(),
                            refers_to: String::new(),
                            scope: attr(e, b"localSheetId")
                                .and_then(|v| v.parse::<u32>().ok())
                                .map(SheetId),
                            hidden: truthy(attr(e, b"hidden")),
                        };
                        if empty {
                            s.names.push(dn);
                        } else {
                            name = Some(dn);
                            text.clear();
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(ref t) if name.is_some() => {
                if text.len() < MAX_TEXT_BYTES {
                    text.extend_from_slice(t.as_ref());
                }
            }
            Event::End(ref e) if e.local_name().as_ref() == b"definedName" => {
                if let Some(mut dn) = name.take() {
                    dn.refers_to = strip_xlfn(&decode_text(&text));
                    s.names.push(dn);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(s)
}

/// Parsed styles: the deduplicated `StyleSheet` plus the raw-xf-index -> StyleId map.
pub(crate) struct Styles {
    pub sheet: Arc<StyleSheet>,
    pub xf_map: Vec<StyleId>,
    /// Per StyleId: does its number format display a date/time?
    pub is_date: Vec<bool>,
    pub features: Vec<String>,
    /// The `<dxf>` elements of `<dxfs>` (differential formats of conditional formats), in order,
    /// serialised without namespace prefixes and extensions.
    pub dxfs: Vec<Vec<u8>>,
    /// Some `<dxf>` was replaced by an empty placeholder (malformed, or over the size cap).
    pub dxf_lossy: bool,
}

impl Styles {
    pub fn empty() -> Styles {
        Styles {
            sheet: Arc::new(StyleSheet {
                custom_numfmts: Vec::new(),
                xfs: vec![CellXf::default()],
                default_font: None,
                live: None,
            }),
            xf_map: vec![0],
            is_date: vec![false],
            features: Vec::new(),
            dxfs: Vec::new(),
            dxf_lossy: false,
        }
    }

    #[inline]
    pub fn map(&self, raw: u32) -> StyleId {
        self.xf_map.get(raw as usize).copied().unwrap_or(0)
    }
}

#[derive(Default, Clone)]
struct Font {
    bold: bool,
    italic: bool,
    color: Option<[u8; 3]>,
    underline: Underline,
    strike: bool,
    /// Size in half-points (`None` = no `<sz>`).
    size: Option<u16>,
    name: Option<Arc<str>>,
    /// Superscript/subscript, outline or shadow: not carried by `CellXf`.
    effects: bool,
}

/// One `<border>`: the four edges plus whether a diagonal line is used.
#[derive(Default, Clone, Copy)]
struct RawBorder {
    edges: Borders,
    diagonal: bool,
}

fn border_style(s: &str) -> BorderStyle {
    match s {
        "none" => BorderStyle::None,
        "thin" => BorderStyle::Thin,
        "medium" => BorderStyle::Medium,
        "thick" => BorderStyle::Thick,
        "dotted" => BorderStyle::Dotted,
        "double" => BorderStyle::Double,
        "hair" => BorderStyle::Hair,
        // dashed, mediumDashed, dashDot, dashDotDot, slantDashDot, mediumDashDot, ...
        s if s.contains("ash") => BorderStyle::Dashed,
        _ => BorderStyle::Thin,
    }
}

fn edge_mut(b: &mut Borders, i: usize) -> &mut Border {
    match i {
        0 => &mut b.left,
        1 => &mut b.right,
        2 => &mut b.top,
        _ => &mut b.bottom,
    }
}

#[derive(Default, Clone)]
struct RawXf {
    numfmt: u32,
    font: usize,
    fill: usize,
    border: usize,
    xf_id: usize,
    apply_numfmt_off: bool,
    halign: HAlign,
    valign: VAlign,
    indent: u8,
    wrap: bool,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Sect {
    None,
    NumFmts,
    Fonts,
    Fills,
    Borders,
    StyleXfs,
    CellXfs,
    Other,
}

fn rgb(e: &BytesStart<'_>) -> Option<[u8; 3]> {
    let v = attr(e, b"rgb")?;
    // Byte-based: attribute values are arbitrary text and may hold multibyte characters.
    let b = v.as_bytes();
    let hex = if b.len() == 8 { &b[2..] } else { b };
    if hex.len() != 6 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let n = hex
        .iter()
        .fold(0u32, |n, &c| n << 4 | (c as char).to_digit(16).unwrap_or(0));
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn on_flag(e: &BytesStart<'_>) -> bool {
    !matches!(
        attr(e, b"val").as_deref(),
        Some("0") | Some("false") | Some("none")
    )
}

pub(crate) fn read_styles<R: Read>(r: R) -> Result<Styles> {
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut sect = Sect::None;
    let mut numfmts: Vec<(u32, Arc<str>)> = Vec::new();
    let mut fonts: Vec<Font> = Vec::new();
    let mut fills: Vec<Option<[u8; 3]>> = Vec::new();
    let mut fill_solid = false;
    let mut borders: Vec<RawBorder> = Vec::new();
    // Edge (0 left, 1 right, 2 top, 3 bottom, 4 diagonal) whose element is open.
    let mut cur_edge: Option<usize> = None;
    let mut style_xfs: Vec<u32> = Vec::new();
    let mut xfs: Vec<RawXf> = Vec::new();
    let mut dxfs: Vec<Vec<u8>> = Vec::new();
    let mut dxf_bytes = 0usize;
    let mut dxf_lossy = false;
    let mut in_dxfs = false;
    let mut dxf_cap: Option<RawCapture> = None;
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        if let Some(c) = dxf_cap.as_mut() {
            match c.feed(&ev) {
                Capture::More => {
                    buf.clear();
                    continue;
                }
                Capture::Done => {
                    let c = dxf_cap
                        .take()
                        .unwrap_or_else(|| RawCapture::new(0, DXF_STOP));
                    dxf_bytes += c.out.len();
                    // Over the cap: an empty placeholder keeps the later indices right.
                    dxfs.push(if c.overflow || dxf_bytes > MAX_CF_BYTES {
                        dxf_lossy = true;
                        b"<dxf/>".to_vec()
                    } else {
                        c.out
                    });
                    buf.clear();
                    continue;
                }
                Capture::Abort => {
                    // Malformed or truncated: an empty placeholder, then the event is handled
                    // as usual (at the end of the file that ends the loop).
                    dxf_cap = None;
                    dxf_lossy = true;
                    dxfs.push(b"<dxf/>".to_vec());
                }
            }
        }
        if in_dxfs {
            match &ev {
                Event::Start(e) if e.local_name().as_ref() == b"dxf" => {
                    let mut c = RawCapture::new(MAX_CF_BYTES, DXF_STOP);
                    c.feed(&ev);
                    dxf_cap = Some(c);
                    buf.clear();
                    continue;
                }
                Event::Empty(e) if e.local_name().as_ref() == b"dxf" => {
                    dxfs.push(b"<dxf/>".to_vec());
                    buf.clear();
                    continue;
                }
                _ => {}
            }
        }
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let start = matches!(ev, Event::Start(_));
                let ln = e.local_name();
                let n = ln.as_ref();
                match (sect, n) {
                    (_, b"numFmts") if start => sect = Sect::NumFmts,
                    (_, b"fonts") if start => sect = Sect::Fonts,
                    (_, b"fills") if start => sect = Sect::Fills,
                    (_, b"borders") if start => sect = Sect::Borders,
                    (_, b"cellStyleXfs") if start => sect = Sect::StyleXfs,
                    (_, b"cellXfs") if start => sect = Sect::CellXfs,
                    (
                        Sect::None,
                        b"dxfs" | b"cellStyles" | b"colors" | b"extLst" | b"tableStyles",
                    ) if start => {
                        in_dxfs = n == b"dxfs";
                        sect = Sect::Other
                    }
                    (Sect::NumFmts, b"numFmt") => {
                        if let (Some(id), Some(code)) = (
                            attr(e, b"numFmtId").and_then(|v| v.parse().ok()),
                            attr(e, b"formatCode"),
                        ) {
                            numfmts.retain(|(i, _)| *i != id);
                            numfmts.push((id, Arc::from(code)));
                        }
                    }
                    (Sect::Fonts, b"font") => fonts.push(Font::default()),
                    (Sect::Fonts, _) => {
                        if let Some(f) = fonts.last_mut() {
                            match n {
                                b"b" => f.bold = on_flag(e),
                                b"i" => f.italic = on_flag(e),
                                b"color" => f.color = rgb(e),
                                b"u" => {
                                    f.underline = match attr(e, b"val").as_deref() {
                                        None | Some("single") | Some("singleAccounting") => {
                                            Underline::Single
                                        }
                                        Some("double") | Some("doubleAccounting") => {
                                            Underline::Double
                                        }
                                        _ => Underline::None,
                                    }
                                }
                                b"strike" => f.strike = on_flag(e),
                                b"sz" => {
                                    f.size = attr(e, b"val")
                                        .and_then(|v| v.trim().parse::<f64>().ok())
                                        .filter(|v| v.is_finite() && *v > 0.0 && *v < 4096.0)
                                        .map(|v| (v * 2.0).round() as u16)
                                        .filter(|&h| h > 0);
                                }
                                b"name" => f.name = attr(e, b"val").map(|v| Arc::from(v.as_str())),
                                b"vertAlign" => {
                                    f.effects |= !matches!(
                                        attr(e, b"val").as_deref(),
                                        None | Some("baseline")
                                    )
                                }
                                b"outline" | b"shadow" => f.effects |= on_flag(e),
                                _ => {}
                            }
                        }
                    }
                    (Sect::Fills, b"fill") => {
                        fills.push(None);
                        fill_solid = false;
                    }
                    (Sect::Fills, b"patternFill") => {
                        fill_solid = attr(e, b"patternType").as_deref() == Some("solid");
                    }
                    (Sect::Fills, b"fgColor") => {
                        if fill_solid {
                            if let Some(f) = fills.last_mut() {
                                *f = rgb(e);
                            }
                        }
                    }
                    (Sect::Borders, b"border") => {
                        borders.push(RawBorder::default());
                        cur_edge = None;
                    }
                    (
                        Sect::Borders,
                        b"left" | b"right" | b"top" | b"bottom" | b"start" | b"end" | b"diagonal",
                    ) => {
                        let st = attr(e, b"style")
                            .map(|s| border_style(&s))
                            .unwrap_or(BorderStyle::None);
                        let idx = match n {
                            b"left" | b"start" => 0,
                            b"right" | b"end" => 1,
                            b"top" => 2,
                            b"bottom" => 3,
                            _ => 4,
                        };
                        cur_edge = start.then_some(idx);
                        if st != BorderStyle::None {
                            if let Some(b) = borders.last_mut() {
                                if idx == 4 {
                                    b.diagonal = true;
                                } else {
                                    let ed = edge_mut(&mut b.edges, idx);
                                    // `start`/`end` never override an explicit left/right.
                                    if ed.is_none() || matches!(n, b"left" | b"right") {
                                        *ed = Border::new(st, None);
                                    }
                                }
                            }
                        }
                    }
                    (Sect::Borders, b"color") => {
                        if let (Some(i), Some(b)) = (cur_edge, borders.last_mut()) {
                            if i < 4 {
                                let ed = edge_mut(&mut b.edges, i);
                                if !ed.is_none() {
                                    ed.color = rgb(e);
                                }
                            }
                        }
                    }
                    (Sect::StyleXfs, b"xf") => style_xfs.push(
                        attr(e, b"numFmtId")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0),
                    ),
                    (Sect::CellXfs, b"xf") => {
                        let num = |k: &[u8]| {
                            attr(e, k)
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(0)
                        };
                        let apply = attr(e, b"applyNumberFormat");
                        xfs.push(RawXf {
                            numfmt: num(b"numFmtId") as u32,
                            font: num(b"fontId"),
                            fill: num(b"fillId"),
                            border: num(b"borderId"),
                            xf_id: num(b"xfId"),
                            apply_numfmt_off: matches!(apply.as_deref(), Some("0") | Some("false")),
                            ..RawXf::default()
                        });
                    }
                    (Sect::CellXfs, b"alignment") => {
                        if let Some(xf) = xfs.last_mut() {
                            xf.halign = match attr(e, b"horizontal").as_deref() {
                                Some("left") => HAlign::Left,
                                Some("center") | Some("centerContinuous") => HAlign::Center,
                                Some("right") => HAlign::Right,
                                _ => HAlign::General,
                            };
                            xf.wrap = truthy(attr(e, b"wrapText"));
                            xf.valign = match attr(e, b"vertical").as_deref() {
                                Some("top") | Some("justify") | Some("distributed") => VAlign::Top,
                                Some("center") => VAlign::Center,
                                _ => VAlign::Bottom,
                            };
                            xf.indent = attr(e, b"indent")
                                .and_then(|v| v.trim().parse::<u32>().ok())
                                .map_or(0, |v| v.min(255) as u8);
                        }
                    }
                    _ => {}
                }
            }
            Event::End(ref e) => {
                let ln = e.local_name();
                match ln.as_ref() {
                    b"numFmts" | b"fonts" | b"fills" | b"borders" | b"cellStyleXfs"
                    | b"cellXfs" | b"dxfs" | b"cellStyles" | b"colors" | b"extLst"
                    | b"tableStyles" => {
                        in_dxfs = false;
                        sect = Sect::None
                    }
                    b"left" | b"right" | b"top" | b"bottom" | b"start" | b"end" | b"diagonal"
                        if sect == Sect::Borders =>
                    {
                        cur_edge = None
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    let mut st = build_styles(numfmts, fonts, fills, borders, style_xfs, xfs);
    st.dxfs = dxfs;
    st.dxf_lossy = dxf_lossy;
    Ok(st)
}

fn build_styles(
    numfmts: Vec<(u32, Arc<str>)>,
    fonts: Vec<Font>,
    fills: Vec<Option<[u8; 3]>>,
    borders: Vec<RawBorder>,
    style_xfs: Vec<u32>,
    mut raw: Vec<RawXf>,
) -> Styles {
    if raw.is_empty() {
        raw.push(RawXf::default());
    }
    let default_font = fonts.first().cloned().unwrap_or_default();
    // Sizes and names equal to the default font's are stored as "default" (0 / None).
    let default_size = default_font.size.unwrap_or(DEFAULT_FONT_HALF_PTS);
    let mut xfs: Vec<CellXf> = Vec::new();
    let mut dedupe: FxHashMap<CellXf, StyleId> = FxHashMap::default();
    let mut xf_map = Vec::with_capacity(raw.len());
    let (mut uses_diag, mut uses_effects) = (false, false);
    for r in &raw {
        let font = fonts.get(r.font).cloned().unwrap_or_default();
        let border = borders.get(r.border).copied().unwrap_or_default();
        uses_diag |= border.diagonal;
        uses_effects |= font.effects;
        let numfmt_id = if r.apply_numfmt_off {
            style_xfs.get(r.xf_id).copied().unwrap_or(0)
        } else {
            r.numfmt
        };
        let xf = CellXf {
            numfmt_id,
            bold: font.bold,
            italic: font.italic,
            halign: r.halign,
            wrap: r.wrap,
            font_color: font.color,
            fill: fills.get(r.fill).copied().flatten(),
            underline: font.underline,
            strike: font.strike,
            font_size: font.size.filter(|&h| h != default_size).unwrap_or(0),
            font_name: font
                .name
                .filter(|n| default_font.name.as_deref() != Some(&**n)),
            borders: border.edges,
            valign: r.valign,
            indent: r.indent,
        };
        let id = match dedupe.get(&xf) {
            Some(&id) => id,
            None => {
                let id = xfs.len() as StyleId;
                dedupe.insert(xf.clone(), id);
                xfs.push(xf);
                id
            }
        };
        xf_map.push(id);
    }
    let default_font = default_font.name.as_deref().map(|n| {
        (
            Arc::<str>::from(n),
            default_font.size.unwrap_or(DEFAULT_FONT_HALF_PTS),
        )
    });
    let default_font =
        default_font.filter(|(n, h)| &**n != "Calibri" || *h != DEFAULT_FONT_HALF_PTS);
    let sheet = StyleSheet {
        custom_numfmts: numfmts,
        xfs,
        default_font,
        live: None,
    };
    let is_date = sheet
        .xfs
        .iter()
        .map(|x| numfmt_is_date(x.numfmt_id, sheet.custom_code(x.numfmt_id)))
        .collect();
    let mut features = Vec::new();
    if uses_diag {
        features.push("diagonal borders".to_string());
    }
    if uses_effects {
        features.push("font superscript/subscript/outline/shadow".to_string());
    }
    Styles {
        sheet: Arc::new(sheet),
        xf_map,
        is_date,
        features,
        dxfs: Vec::new(),
        dxf_lossy: false,
    }
}

/// Diagnostic counters of one sharedStrings.xml read.
#[derive(Clone, Debug, Default)]
pub(crate) struct SstCounters {
    pub rich: usize,
    pub too_long: usize,
    pub truncated: usize,
}

/// Receives the shared strings in order (see [`crate::sst::BlockSink`]).
pub(crate) trait SstSink {
    /// Takes the next string. `Ok(false)` stops the read (the memory budget refused it).
    fn push(&mut self, s: &str) -> Result<bool>;
    /// Called just before [`SstSink::push`] for a string that has formatted runs: `runs` holds
    /// them (inner XML of the item), or None when they were too large or malformed to keep.
    fn rich(&mut self, _runs: Option<&str>) {}
}

/// Reads sharedStrings.xml and hands every string, in index order, to `sink` (rich-text runs
/// are concatenated, phonetic runs dropped). Stops at the first string the sink refuses.
pub(crate) fn read_sst<R: Read>(r: R, sink: &mut impl SstSink) -> Result<SstCounters> {
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut info = SstCounters::default();
    let mut text: Vec<u8> = Vec::new();
    let (mut in_si, mut in_t, mut rph, mut rich) = (false, false, 0u32, false);
    let mut runs = crate::rich::RunCollector::default();
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        if in_si && rph == 0 {
            runs.feed(&ev);
        }
        match ev {
            Event::Start(ref e) => match e.local_name().as_ref() {
                b"si" => {
                    in_si = true;
                    rich = false;
                    text.clear();
                    runs.reset();
                }
                b"rPh" => rph += 1,
                b"t" if in_si && rph == 0 => in_t = true,
                b"rPr" if in_si => rich = true,
                _ => {}
            },
            Event::Empty(ref e) => match e.local_name().as_ref() {
                b"si" => {
                    if !sink.push("")? {
                        break;
                    }
                }
                b"rPr" if in_si => rich = true,
                _ => {}
            },
            Event::Text(ref t) if in_t => {
                if text.len() + t.len() <= MAX_TEXT_BYTES {
                    text.extend_from_slice(t.as_ref());
                } else {
                    info.truncated += 1;
                }
            }
            Event::CData(ref t) if in_t => {
                let esc =
                    quick_xml::escape::escape(String::from_utf8_lossy(t.as_ref())).into_owned();
                if text.len() + esc.len() <= MAX_TEXT_BYTES {
                    text.extend_from_slice(esc.as_bytes());
                }
            }
            Event::End(ref e) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"rPh" => rph = rph.saturating_sub(1),
                b"si" => {
                    let s = decode_text(&text);
                    if utf16_len(&s) > MAX_CELL_CHARS {
                        info.too_long += 1;
                    }
                    info.rich += rich as usize;
                    if rich {
                        sink.rich(runs.runs());
                    }
                    if !sink.push(&s)? {
                        break;
                    }
                    in_si = false;
                    in_t = false;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(info)
}

/// Reads `xl/metadata.xml` minimally: which `cm` values (1-based `cellMetadata` block index)
/// point at a dynamic-array record (`XLDAPR` type -> `futureMetadata` block whose
/// `xda:dynamicArrayProperties` has `fDynamic="1"`). Index `cm - 1` of the result.
pub(crate) fn read_dynamic_cm<R: std::io::Read>(r: R) -> Result<Vec<bool>> {
    #[derive(PartialEq)]
    enum Sec {
        None,
        Types,
        Future(bool),
        Cell,
    }
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut types: Vec<String> = Vec::new();
    // fDynamic flag per `bk` of the XLDAPR futureMetadata.
    let mut fut: Vec<bool> = Vec::new();
    let mut cells: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut sec = Sec::None;
    loop {
        let ev = x.read_event_into(&mut buf).map_err(xml_err)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => match e.local_name().as_ref() {
                b"metadataTypes" => sec = Sec::Types,
                b"metadataType" if sec == Sec::Types => {
                    types.push(attr(e, b"name").unwrap_or_default());
                }
                b"futureMetadata" => {
                    sec = Sec::Future(attr(e, b"name").as_deref() == Some("XLDAPR"));
                }
                b"bk" => match sec {
                    Sec::Future(true) => fut.push(false),
                    Sec::Cell => cells.push(Vec::new()),
                    _ => {}
                },
                b"dynamicArrayProperties" => {
                    if let (Sec::Future(true), Some(l)) = (&sec, fut.last_mut()) {
                        *l = truthy(attr(e, b"fDynamic"));
                    }
                }
                b"cellMetadata" => sec = Sec::Cell,
                b"rc" if sec == Sec::Cell => {
                    let t = attr(e, b"t").and_then(|v| v.parse::<usize>().ok());
                    let v = attr(e, b"v").and_then(|v| v.parse::<usize>().ok());
                    if let (Some(t), Some(v), Some(b)) = (t, v, cells.last_mut()) {
                        b.push((t, v));
                    }
                }
                _ => {}
            },
            Event::End(ref e) => {
                if matches!(
                    e.local_name().as_ref(),
                    b"metadataTypes" | b"futureMetadata" | b"cellMetadata"
                ) {
                    sec = Sec::None;
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(cells
        .iter()
        .map(|b| {
            b.iter().any(|&(t, v)| {
                t >= 1
                    && types.get(t - 1).is_some_and(|n| n == "XLDAPR")
                    && fut.get(v).copied().unwrap_or(false)
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Budget;
    use crate::sst::{BlockSink, Lookup, SstTable};
    use crate::store::StringPool;

    #[test]
    fn rgb_never_panics_on_non_ascii() {
        let xml = "<styleSheet><fonts><font><color rgb=\"a\u{e9}\u{e9}\u{e9}x\"/></font>\
<font><color rgb=\"FF\u{e9}\u{e9}AB\"/></font><font><color rgb=\"FF12345G\"/></font>\
<font><color rgb=\"+1234567\"/></font><font><color rgb=\"FF00FF00\"/></font></fonts>\
<cellXfs><xf fontId=\"0\"/><xf fontId=\"4\"/></cellXfs></styleSheet>";
        let st = read_styles(xml.as_bytes()).unwrap();
        assert!(!st.sheet.xfs.is_empty());
    }

    #[test]
    fn styles_parse_and_dedupe() {
        let xml = br#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<numFmts count="2"><numFmt numFmtId="164" formatCode="dd/mm/yyyy"/><numFmt numFmtId="165" formatCode="0.000"/></numFmts>
<fonts><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="11"/><color rgb="FFFF0000"/><name val="Calibri"/></font><font><b val="0"/><i/><sz val="14"/><name val="Arial"/></font></fonts>
<fills><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill><fill><patternFill patternType="solid"><fgColor rgb="FF00FF00"/></patternFill></fill></fills>
<borders><border><left/><right/></border><border><left style="thin"/></border></borders>
<cellStyleXfs><xf numFmtId="0"/><xf numFmtId="14"/></cellStyleXfs>
<cellXfs>
<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
<xf numFmtId="164" fontId="1" fillId="2" borderId="0" xfId="0" applyNumberFormat="1"><alignment horizontal="center" wrapText="1"/></xf>
<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
<xf numFmtId="165" fontId="2" fillId="0" borderId="1" xfId="0"/>
<xf numFmtId="165" fontId="0" fillId="0" borderId="0" xfId="1" applyNumberFormat="0"/>
<xf numFmtId="22" fontId="0" fillId="0" borderId="0" xfId="0"/>
</cellXfs>
<dxfs><dxf><font><b/></font><numFmt numFmtId="200" formatCode="yyyy"/></dxf></dxfs>
</styleSheet>"#;
        let st = read_styles(&xml[..]).unwrap();
        assert_eq!(st.xf_map, vec![0, 1, 0, 2, 3, 4]);
        let x1 = st.sheet.xf(1);
        assert_eq!(x1.numfmt_id, 164);
        assert!(x1.bold && !x1.italic);
        assert_eq!(x1.font_color, Some([255, 0, 0]));
        assert_eq!(x1.fill, Some([0, 255, 0]));
        assert_eq!(x1.halign, HAlign::Center);
        assert!(x1.wrap);
        let x2 = st.sheet.xf(2);
        assert!(!x2.bold && x2.italic);
        // applyNumberFormat="0" falls back to the cell style's format (14 = date).
        assert_eq!(st.sheet.xf(3).numfmt_id, 14);
        assert_eq!(st.is_date, vec![false, true, false, true, true]);
        assert_eq!(st.sheet.custom_code(165), Some("0.000"));
        assert!(
            st.sheet.custom_code(200).is_none(),
            "dxf numFmts are not cell formats"
        );
        assert!(st.features.is_empty(), "{:?}", st.features);
    }

    #[test]
    fn sst_rich_runs_phonetic_and_escapes() {
        let xml = br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="4" uniqueCount="4">
<si><t>plain</t></si>
<si><r><t>bo</t></r><r><rPr><b/></rPr><t xml:space="preserve">ld </t></r><rPh sb="0" eb="1"><t>PHONETIC</t></rPh><phoneticPr fontId="1"/></si>
<si><t>line_x000D_break &amp; more</t></si>
<si/>
<si><t>plain</t></si>
</sst>"#;
        let pool = parking_lot::RwLock::new(StringPool::default());
        let budget = Budget::new(None);
        let table = SstTable::new();
        let cancel = vg_core::Cancel::new();
        let mut sink = BlockSink::new(&pool, &budget, &table, &cancel, &|| false);
        let info = read_sst(&xml[..], &mut sink).unwrap();
        sink.finish().unwrap();
        let mut cache = Vec::new();
        let ids: Vec<u32> = (0..5)
            .map(
                |i| match table.get(i, &mut cache, || cancel.is_cancelled()) {
                    Lookup::Id(id) => id,
                    _ => panic!("missing {i}"),
                },
            )
            .collect();
        let pool = pool.read();
        let got: Vec<&str> = ids.iter().map(|&i| pool.get(i)).collect();
        assert_eq!(
            got,
            vec!["plain", "bold ", "line\rbreak & more", "", "plain"]
        );
        assert_eq!(ids[0], ids[4], "deduplicated");
        assert_eq!(info.rich, 1);
    }
}
