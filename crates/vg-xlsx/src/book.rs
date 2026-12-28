//! Workbook-level parts: workbook.xml (sheets, props, defined names), styles.xml and
//! sharedStrings.xml.
use crate::chart_model::Theme;
use crate::color::{parse_rgb, rgb_attrs, ColorRef, Palette};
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
    Border, BorderStyle, Borders, CellXf, CoreError, DateSystem, DefinedName, FontEffects, HAlign,
    KeptDiagonal, KeptEdge, KeptXf, Result, SheetId, StyleId, StyleSheet, Underline, VAlign,
    WorkbookProps, DEFAULT_FONT_HALF_PTS, MAX_CELL_CHARS,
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
    /// A second entry for format 0: what an empty cell has that the file gives this format
    /// although its row or column has another one (id 0 says that it has none of its own).
    pub own_default: StyleId,
    /// Per StyleId: does its number format display a date/time?
    pub is_date: Vec<bool>,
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
                xfs: vec![CellXf::default()],
                ..StyleSheet::default()
            }),
            xf_map: vec![0],
            own_default: 0,
            is_date: vec![false],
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
    color: Option<ColorRef>,
    underline: Underline,
    strike: bool,
    /// Size in half-points (`None` = no `<sz>`).
    size: Option<u16>,
    name: Option<Arc<str>>,
    effects: FontEffects,
}

/// The line styles of a border: what each is shown as, and its name.
const LINE_STYLES: [(BorderStyle, &str); 14] = [
    (BorderStyle::None, "none"),
    (BorderStyle::Thin, "thin"),
    (BorderStyle::Medium, "medium"),
    (BorderStyle::Dashed, "dashed"),
    (BorderStyle::Dotted, "dotted"),
    (BorderStyle::Thick, "thick"),
    (BorderStyle::Double, "double"),
    (BorderStyle::Hair, "hair"),
    (BorderStyle::Dashed, "mediumDashed"),
    (BorderStyle::Dashed, "dashDot"),
    (BorderStyle::Dashed, "mediumDashDot"),
    (BorderStyle::Dashed, "dashDotDot"),
    (BorderStyle::Dashed, "mediumDashDotDot"),
    (BorderStyle::Dashed, "slantDashDot"),
];

/// The name a line style is written with.
pub(crate) fn line_name(s: BorderStyle) -> &'static str {
    LINE_STYLES
        .iter()
        .find(|(b, _)| *b == s)
        .map_or("thin", |(_, n)| n)
}

/// One edge (or the diagonal) of a `<border>`: line style (an index into [`LINE_STYLES`], 0 =
/// none) and colour.
#[derive(Default, Clone)]
struct RawEdge {
    style: usize,
    color: Option<ColorRef>,
}

/// One `<border>`: left, right, top, bottom and the diagonal lines.
#[derive(Default, Clone)]
struct RawBorder {
    edges: [RawEdge; 5],
    up: bool,
    down: bool,
}

/// One `<fill>`.
#[derive(Default, Clone)]
struct Fill {
    /// `patternType`; empty for a gradient.
    pattern: String,
    /// Foreground and background of a pattern, or the first two colours of a gradient.
    fg: Option<ColorRef>,
    bg: Option<ColorRef>,
    gradient: bool,
    /// The element itself.
    xml: Option<Arc<str>>,
}

/// The line style named `s`, as an index into [`LINE_STYLES`]; an unknown one is a thin line.
fn line_style(s: &str) -> usize {
    LINE_STYLES.iter().position(|(_, n)| *n == s).unwrap_or(1)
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
    /// What only [`KeptXf`] has a place for (alignment and protection).
    kept: KeptXf,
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
    Colors,
    Other,
}

/// Most bytes of one `<fill>` that are kept (a gradient of a hundred stops has about ten thousand).
const MAX_FILL: usize = 64 << 10;
const FILL_STOP: &[&[u8]] = &[b"fill", b"fills", b"borders", b"cellXfs", b"dxfs"];

/// The word of `words` that `v` is.
fn known(v: Option<String>, words: &[&'static str]) -> Option<&'static str> {
    let v = v?;
    words.iter().copied().find(|w| *w == v)
}

/// Feeds an event to a capture; what it captured once its element has ended.
fn captured(cap: &mut Option<RawCapture>, ev: &Event<'_>) -> Option<Vec<u8>> {
    match cap.as_mut()?.feed(ev) {
        Capture::More => None,
        Capture::Done => cap.take().filter(|c| !c.overflow).map(|c| c.out),
        Capture::Abort => {
            *cap = None;
            None
        }
    }
}

/// Whether a captured element can be written into a style sheet again: it holds only elements of
/// `names`. A capture has no prefixes, so what a newer format adds would be taken for the schema's.
fn holds_only(xml: &str, names: &[&str]) -> bool {
    xml.split('<').skip(1).all(|t| {
        let t = t.strip_prefix('/').unwrap_or(t);
        let end = t.find([' ', '/', '>']).unwrap_or(t.len());
        names.contains(&&t[..end])
    })
}

/// Whether the `patternType` of a captured fill, if it has one, is one of the schema's.
fn known_pattern(xml: &str) -> bool {
    let Some((_, v)) = xml.split_once(" patternType=\"") else {
        return true;
    };
    PATTERNS.contains(&v.split('"').next().unwrap_or(v))
}

const PATTERNS: &[&str] = &[
    "none",
    "solid",
    "mediumGray",
    "darkGray",
    "lightGray",
    "darkHorizontal",
    "darkVertical",
    "darkDown",
    "darkUp",
    "darkGrid",
    "darkTrellis",
    "lightHorizontal",
    "lightVertical",
    "lightDown",
    "lightUp",
    "lightGrid",
    "lightTrellis",
    "gray125",
    "gray0625",
];
const FILL_PARTS: &[&str] = &[
    "fill",
    "patternFill",
    "fgColor",
    "bgColor",
    "gradientFill",
    "stop",
    "color",
];
const COLORS_PARTS: &[&str] = &["colors", "indexedColors", "rgbColor", "mruColors", "color"];

impl Fill {
    /// The colour the fill is shown as, and its element when a save has to write that.
    fn shown(&self, p: &Palette) -> (Option<[u8; 3]>, Option<Arc<str>>) {
        let solid = self.pattern == "solid";
        let color = match (&self.fg, &self.bg) {
            (Some(fg), _) if solid => fg.solid(p),
            (Some(first), _) if self.gradient => first.solid(p),
            // Between the dots or lines of a pattern.
            (_, Some(bg)) if self.pattern != "none" && !solid => bg.resolve(p),
            _ => None,
        };
        let plain = match &self.fg {
            _ if self.pattern == "none" => true,
            Some(fg) => solid && fg.is_plain(),
            None => !solid && self.pattern.is_empty() && !self.gradient,
        };
        let kept = |x: &Arc<str>| p.theme_kept || !x.contains(" theme=");
        (color, self.xml.clone().filter(|x| !plain && kept(x)))
    }
}

type ShownBorder = (Borders, [Option<KeptEdge>; 4], Option<KeptDiagonal>);

impl RawBorder {
    /// The edges as shown, and what a save needs besides.
    fn shown(&self, p: &Palette) -> ShownBorder {
        let edge = |i: usize| {
            let e = &self.edges[i];
            let (style, name) = LINE_STYLES[e.style];
            let (color, attrs) = match &e.color {
                Some(c) if e.style != 0 => c.line(p),
                _ => (None, None),
            };
            let read_as = Border::new(style, color);
            let kept = (attrs.is_some() || line_name(style) != name).then_some(KeptEdge {
                read_as,
                style: name,
                color: attrs,
            });
            (read_as, kept)
        };
        let [(left, l), (right, r), (top, t), (bottom, b)] = [0, 1, 2, 3].map(edge);
        let d = &self.edges[4];
        let diagonal = (d.style != 0).then(|| KeptDiagonal {
            up: self.up,
            down: self.down,
            style: LINE_STYLES[d.style].1,
            color: d.color.as_ref().and_then(|c| {
                let (color, attrs) = c.line(p);
                attrs.or_else(|| color.map(|c| rgb_attrs(c).into()))
            }),
        });
        let edges = Borders {
            left,
            right,
            top,
            bottom,
        };
        (edges, [l, r, t, b], diagonal)
    }
}

fn on_flag(e: &BytesStart<'_>) -> bool {
    !matches!(
        attr(e, b"val").as_deref(),
        Some("0") | Some("false") | Some("none")
    )
}

/// Reads styles.xml. `theme` is the workbook's, `theme_part` its part when a save can write it.
pub(crate) fn read_styles<R: Read>(
    r: R,
    theme: &Theme,
    theme_part: Option<&Arc<[u8]>>,
) -> Result<Styles> {
    let mut x = xml_reader(r);
    let mut buf = Vec::new();
    let mut sect = Sect::None;
    let mut numfmts: Vec<(u32, Arc<str>)> = Vec::new();
    let mut fonts: Vec<Font> = Vec::new();
    let mut fills: Vec<Fill> = Vec::new();
    let mut fill_cap: Option<RawCapture> = None;
    let mut fill_bytes = 0usize;
    let mut palette = Palette {
        theme: theme.clone(),
        theme_kept: theme_part.is_some(),
        indexed: Vec::new(),
    };
    let mut colors: Option<Arc<[u8]>> = None;
    let mut colors_cap: Option<RawCapture> = None;
    let mut in_palette = false;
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
        if let Event::Start(e) | Event::Empty(e) = &ev {
            match (sect, e.local_name().as_ref()) {
                (Sect::Fills, b"fill") => fill_cap = Some(RawCapture::new(MAX_FILL, FILL_STOP)),
                (Sect::None, b"colors") => {
                    // Some old writers put the theme's colours there too, which Excel rejects.
                    colors_cap = Some(RawCapture::new(MAX_CF_BYTES, &[b"themeColors"]))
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
                    (Sect::None, b"colors") if start => sect = Sect::Colors,
                    (Sect::Colors, b"indexedColors") => in_palette = start,
                    // The palette has 64 entries.
                    (Sect::Colors, b"rgbColor") if in_palette && palette.indexed.len() < 64 => {
                        let c = attr(e, b"rgb").and_then(|v| parse_rgb(&v));
                        palette.indexed.push(c.unwrap_or_default());
                    }
                    (Sect::None, b"dxfs" | b"cellStyles" | b"extLst" | b"tableStyles") if start => {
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
                                b"color" => f.color = ColorRef::read(e),
                                b"u" => {
                                    let u = attr(e, b"val");
                                    f.effects.accounting_underline =
                                        u.as_deref().is_some_and(|u| u.ends_with("Accounting"));
                                    f.underline = match u.as_deref() {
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
                                    f.effects.vert_align =
                                        known(attr(e, b"val"), &["superscript", "subscript"])
                                }
                                b"outline" => f.effects.outline = on_flag(e),
                                b"shadow" => f.effects.shadow = on_flag(e),
                                _ => {}
                            }
                        }
                    }
                    (Sect::Fills, b"fill") => fills.push(Fill::default()),
                    (Sect::Fills, _) => {
                        if let Some(f) = fills.last_mut() {
                            match n {
                                b"patternFill" => {
                                    f.pattern =
                                        attr(e, b"patternType").unwrap_or_else(|| "none".into())
                                }
                                b"gradientFill" => f.gradient = true,
                                b"fgColor" => f.fg = ColorRef::read(e),
                                b"bgColor" => f.bg = ColorRef::read(e),
                                b"color" if f.fg.is_none() => f.fg = ColorRef::read(e),
                                b"color" if f.bg.is_none() => f.bg = ColorRef::read(e),
                                _ => {}
                            }
                        }
                    }
                    (Sect::Borders, b"border") => {
                        borders.push(RawBorder {
                            up: truthy(attr(e, b"diagonalUp")),
                            down: truthy(attr(e, b"diagonalDown")),
                            ..RawBorder::default()
                        });
                        cur_edge = None;
                    }
                    (
                        Sect::Borders,
                        b"left" | b"right" | b"top" | b"bottom" | b"start" | b"end" | b"diagonal",
                    ) => {
                        let st = attr(e, b"style").map_or(0, |s| line_style(&s));
                        let idx = match n {
                            b"left" | b"start" => 0,
                            b"right" | b"end" => 1,
                            b"top" => 2,
                            b"bottom" => 3,
                            _ => 4,
                        };
                        cur_edge = start.then_some(idx);
                        if let (true, Some(b)) = (st != 0, borders.last_mut()) {
                            let ed = &mut b.edges[idx];
                            // `start`/`end` never override an explicit left/right.
                            if ed.style == 0 || matches!(n, b"left" | b"right") {
                                *ed = RawEdge {
                                    style: st,
                                    color: None,
                                };
                            }
                        }
                    }
                    (Sect::Borders, b"color") => {
                        if let (Some(i), Some(b)) = (cur_edge, borders.last_mut()) {
                            b.edges[i].color = ColorRef::read(e);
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
                            let h = attr(e, b"horizontal");
                            xf.halign = match h.as_deref() {
                                Some("left") => HAlign::Left,
                                Some("center") | Some("centerContinuous") => HAlign::Center,
                                Some("right") => HAlign::Right,
                                _ => HAlign::General,
                            };
                            xf.wrap = truthy(attr(e, b"wrapText"));
                            let v = attr(e, b"vertical");
                            xf.valign = match v.as_deref() {
                                Some("top") | Some("justify") | Some("distributed") => VAlign::Top,
                                Some("center") => VAlign::Center,
                                _ => VAlign::Bottom,
                            };
                            xf.indent = attr(e, b"indent")
                                .and_then(|v| v.trim().parse::<u32>().ok())
                                .map_or(0, |v| v.min(255) as u8);
                            let k = &mut xf.kept;
                            k.halign =
                                known(h, &["fill", "justify", "centerContinuous", "distributed"])
                                    .map(|h| (xf.halign, h));
                            k.valign =
                                known(v, &["justify", "distributed"]).map(|v| (xf.valign, v));
                            let number = |k| {
                                attr(e, k)
                                    .and_then(|v| v.trim().parse::<u8>().ok())
                                    .unwrap_or(0)
                            };
                            // Degrees up to 180, or 255: one letter below the other.
                            k.rotation = Some(number(b"textRotation"))
                                .filter(|r| matches!(r, 0..=180 | 255))
                                .unwrap_or(0);
                            k.reading_order = Some(number(b"readingOrder"))
                                .filter(|o| *o < 3)
                                .unwrap_or(0);
                            k.shrink = truthy(attr(e, b"shrinkToFit"));
                            k.justify_last_line = truthy(attr(e, b"justifyLastLine"));
                        }
                    }
                    (Sect::CellXfs, b"protection") => {
                        if let Some(xf) = xfs.last_mut() {
                            xf.kept.unlocked = attr(e, b"locked").is_some_and(|v| !truthy(Some(v)));
                            xf.kept.formula_hidden = truthy(attr(e, b"hidden"));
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
        if let Some(out) = captured(&mut fill_cap, &ev) {
            fill_bytes += out.len();
            if let (true, Some(f)) = (fill_bytes <= MAX_CF_BYTES, fills.last_mut()) {
                f.xml = String::from_utf8(out)
                    .ok()
                    .filter(|x| holds_only(x, FILL_PARTS) && known_pattern(x))
                    .map(Arc::from);
            }
        }
        if let Some(out) = captured(&mut colors_cap, &ev) {
            colors = String::from_utf8(out)
                .ok()
                .filter(|x| holds_only(x, COLORS_PARTS))
                .map(|x| x.into_bytes().into());
        }
        buf.clear();
    }
    let mut st = build_styles(numfmts, fonts, fills, borders, style_xfs, xfs, &palette);
    let sheet = Arc::make_mut(&mut st.sheet);
    sheet.theme = theme_part.cloned();
    sheet.colors = colors;
    st.dxfs = dxfs;
    st.dxf_lossy = dxf_lossy;
    Ok(st)
}

fn build_styles(
    numfmts: Vec<(u32, Arc<str>)>,
    fonts: Vec<Font>,
    fills: Vec<Fill>,
    borders: Vec<RawBorder>,
    style_xfs: Vec<u32>,
    mut raw: Vec<RawXf>,
    palette: &Palette,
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
    let font_colors: Vec<_> = fonts
        .iter()
        .map(|f| f.color.as_ref().map_or((None, None), |c| c.line(palette)))
        .collect();
    let fills: Vec<_> = fills.iter().map(|f| f.shown(palette)).collect();
    let borders: Vec<_> = borders.iter().map(|b| b.shown(palette)).collect();
    for r in &raw {
        let font = fonts.get(r.font).cloned().unwrap_or_default();
        let (font_color, font_attrs) = font_colors.get(r.font).cloned().unwrap_or_default();
        let (fill, fill_xml) = fills.get(r.fill).cloned().unwrap_or_default();
        let (edges, kept_edges, diagonal) = borders.get(r.border).cloned().unwrap_or_default();
        let kept = KeptXf {
            font_color: font_attrs.map(|a| (font_color, a)),
            font_effects: font.effects,
            fill: fill_xml.map(|x| (fill, x)),
            edges: kept_edges,
            diagonal,
            ..r.kept.clone()
        };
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
            font_color,
            fill,
            underline: font.underline,
            strike: font.strike,
            font_size: font.size.filter(|&h| h != default_size).unwrap_or(0),
            font_name: font
                .name
                .filter(|n| default_font.name.as_deref() != Some(&**n)),
            borders: edges,
            valign: r.valign,
            indent: r.indent,
            kept: (kept != KeptXf::default()).then(|| Arc::new(kept)),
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
    // Without other formats no row or column has one.
    let mut own_default = 0;
    if xfs.len() > 1 {
        own_default = xfs.len() as StyleId;
        xfs.push(xfs[0].clone());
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
        ..StyleSheet::default()
    };
    let is_date = sheet
        .xfs
        .iter()
        .map(|x| numfmt_is_date(x.numfmt_id, sheet.custom_code(x.numfmt_id)))
        .collect();
    Styles {
        sheet: Arc::new(sheet),
        xf_map,
        own_default,
        is_date,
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
        let st = read_styles(xml.as_bytes(), &Theme::default(), None).unwrap();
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
        let st = read_styles(&xml[..], &Theme::default(), None).unwrap();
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
        // The last one is format 0 again (see `Styles::own_default`).
        assert_eq!(st.is_date, [false, true, false, true, true, false]);
        assert_eq!(st.sheet.custom_code(165), Some("0.000"));
        assert!(
            st.sheet.custom_code(200).is_none(),
            "dxf numFmts are not cell formats"
        );
    }

    #[test]
    fn only_what_the_schema_knows_is_kept_of_fills_and_colours() {
        let kept = |fill: &str| {
            let xml = format!(
                r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><fills count="1">{fill}</fills><cellXfs count="1"><xf fillId="0"/></cellXfs><colors><new/></colors></styleSheet>"#
            );
            let st = read_styles(xml.as_bytes(), &Theme::default(), None).unwrap();
            assert!(st.sheet.colors.is_none());
            assert_eq!(st.sheet.xfs.len(), 1, "one format: not a formatted book");
            st.sheet.xf(0).kept.is_some_and(|k| k.fill.is_some())
        };
        let pattern =
            r#"<patternFill patternType="darkDown"><fgColor rgb="FF010203"/></patternFill>"#;
        assert!(kept(&format!("<fill>{pattern}</fill>")));
        assert!(!kept(&format!(
            "<fill><mc:AlternateContent><mc:Fallback>{pattern}</mc:Fallback></mc:AlternateContent></fill>"
        )));
        assert!(!kept(&format!(
            "<fill>{}</fill>",
            pattern.replace("darkDown", "wavy")
        )));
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
