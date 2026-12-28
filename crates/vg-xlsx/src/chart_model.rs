//! Reading a chart part into the model ([`vg_core::Chart`]): plot groups and their axes, series
//! with their colours, titles and legend. Theme colours are resolved through the workbook's
//! theme part ([`Theme`]).
use crate::xmltree::{El, Tree};
use std::sync::Arc;
use vg_core::{
    Chart, ChartAnchor, ChartGroup, ChartGrouping, ChartKind, ChartRef, ChartSeries, ChartSource,
    LegendPos, SeriesFill, Value,
};

/// Most cached points read per series (the rest are not needed: values are read from cells).
const MAX_CACHE: usize = 1 << 16;
/// Most coloured points read per series.
const MAX_POINTS: usize = 4096;

/// The colours of a workbook's theme that charts name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    /// dk1, lt1, dk2, lt2, accent1 to accent6, hlink, folHlink.
    colors: [[u8; 3]; 12],
}

const SLOTS: [&str; 12] = [
    "dk1", "lt1", "dk2", "lt2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6",
    "hlink", "folHlink",
];

impl Default for Theme {
    /// Office's own theme.
    fn default() -> Theme {
        Theme {
            colors: [
                [0, 0, 0],
                [0xFF, 0xFF, 0xFF],
                [0x44, 0x54, 0x6A],
                [0xE7, 0xE6, 0xE6],
                [0x44, 0x72, 0xC4],
                [0xED, 0x7D, 0x31],
                [0xA5, 0xA5, 0xA5],
                [0xFF, 0xC0, 0x00],
                [0x5B, 0x9B, 0xD5],
                [0x70, 0xAD, 0x47],
                [0x05, 0x63, 0xC1],
                [0x95, 0x4F, 0x72],
            ],
        }
    }
}

impl Theme {
    /// Reads a theme part; `None` when it is not one.
    pub fn parse(xml: &[u8]) -> Option<Theme> {
        let t = Tree::parse(xml)?;
        let scheme = t.path(Tree::ROOT, &["themeElements", "clrScheme"])?;
        let mut out = Theme::default();
        for (slot, name) in out.colors.iter_mut().zip(SLOTS) {
            if let Some(c) = t.child(scheme, name) {
                let own = Theme::default();
                if let Some(rgb) = t.children(c).next().and_then(|c| own.color(&t, c)) {
                    *slot = rgb;
                }
            }
        }
        Some(out)
    }

    /// The colour cell formats number `i`: the light and dark ones come in the other order.
    pub fn cell_color(&self, i: usize) -> Option<[u8; 3]> {
        let i = if i < 4 { i ^ 1 } else { i };
        self.colors.get(i).copied()
    }

    fn named(&self, name: &str) -> Option<[u8; 3]> {
        let slot = match name {
            "tx1" => "dk1",
            "bg1" => "lt1",
            "tx2" => "dk2",
            "bg2" => "lt2",
            n => n,
        };
        let i = SLOTS.iter().position(|s| *s == slot)?;
        Some(self.colors[i])
    }

    /// The automatic colour of series `idx`: the accents in turn, darker each round.
    fn auto(&self, idx: usize) -> [u8; 3] {
        let c = self.colors[4 + idx % 6];
        match idx / 6 {
            0 => c,
            _ => modify(c, &[("lumMod", 0.6)]),
        }
    }

    /// The colour a DrawingML colour element (`srgbClr`, `schemeClr` ...) names.
    fn color(&self, t: &Tree<'_>, e: El) -> Option<[u8; 3]> {
        let base = match t.name(e) {
            b"srgbClr" => hex(&t.attr(e, "val")?)?,
            b"sysClr" => match t.attr(e, "lastClr") {
                Some(h) => hex(&h)?,
                None if t.attr(e, "val")? == "window" => [255; 3],
                None => [0; 3],
            },
            b"schemeClr" => self.named(&t.attr(e, "val")?)?,
            b"prstClr" => match t.attr(e, "val")?.as_str() {
                "black" => [0; 3],
                "white" => [255; 3],
                "red" => [255, 0, 0],
                "green" => [0, 128, 0],
                "blue" => [0, 0, 255],
                "yellow" => [255, 255, 0],
                "orange" => [255, 165, 0],
                "gray" | "grey" => [128; 3],
                _ => return None,
            },
            _ => return None,
        };
        let mods: Vec<(String, f64)> = t
            .children(e)
            .filter_map(|m| {
                let v = t.attr(m, "val")?;
                let f = match v.strip_suffix('%') {
                    Some(p) => p.trim().parse::<f64>().ok()? / 100.0,
                    None => v.trim().parse::<f64>().ok()? / 100_000.0,
                };
                Some((String::from_utf8_lossy(t.name(m)).into_owned(), f))
            })
            .collect();
        let mods: Vec<(&str, f64)> = mods.iter().map(|(n, f)| (n.as_str(), *f)).collect();
        Some(modify(base, &mods))
    }

    /// The fill of a shape-properties element (`spPr`, or its `ln`).
    fn fill(&self, t: &Tree<'_>, sp: El) -> Option<SeriesFill> {
        for c in t.children(sp) {
            let color = match t.name(c) {
                b"noFill" => return Some(SeriesFill::None),
                b"solidFill" => t.children(c).next(),
                // The first stop, the pattern's foreground: one colour stands for them.
                b"gradFill" => t
                    .path(c, &["gsLst", "gs"])
                    .and_then(|g| t.children(g).next()),
                b"pattFill" => t.child(c, "fgClr").and_then(|g| t.children(g).next()),
                _ => continue,
            };
            return color.and_then(|c| self.color(t, c)).map(SeriesFill::Rgb);
        }
        None
    }
}

fn hex(s: &str) -> Option<[u8; 3]> {
    let v = u32::from_str_radix(s.trim(), 16).ok()?;
    (s.trim().len() == 6).then_some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// Applies DrawingML colour modifiers (luminance in HSL; shade and tint as a mix with black
/// and white).
fn modify(c: [u8; 3], mods: &[(&str, f64)]) -> [u8; 3] {
    let mut rgb = c.map(|x| f64::from(x) / 255.0);
    for (name, f) in mods {
        match *name {
            "lumMod" | "lumOff" => {
                let (h, s, l) = to_hsl(rgb);
                let l = if *name == "lumMod" { l * f } else { l + f };
                rgb = from_hsl(h, s, l.clamp(0.0, 1.0));
            }
            "shade" => rgb = rgb.map(|x| x * f),
            "tint" => rgb = rgb.map(|x| x * f + (1.0 - f)),
            _ => {}
        }
    }
    rgb.map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Applies the `tint` of a cell colour: towards black below 0, towards white above.
pub(crate) fn tinted(c: [u8; 3], tint: f64) -> [u8; 3] {
    if tint == 0.0 {
        return c;
    }
    let (h, s, l) = to_hsl(c.map(|x| f64::from(x) / 255.0));
    let l = if tint < 0.0 {
        l * (1.0 + tint)
    } else {
        l + (1.0 - l) * tint
    };
    from_hsl(h, s, l.clamp(0.0, 1.0)).map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn to_hsl([r, g, b]: [f64; 3]) -> (f64, f64, f64) {
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let l = (max + min) / 2.0;
    let d = max - min;
    if d <= 0.0 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h, s, l)
}

fn from_hsl(h: f64, s: f64, l: f64) -> [f64; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [r + m, g + m, b + m]
}

/// The kind a chart element is drawn as.
pub(crate) fn kind_of(t: &Tree<'_>, group: El) -> ChartKind {
    match t.name(group) {
        b"barChart" | b"bar3DChart" => match t.val(group, "barDir").as_deref() {
            Some("bar") => ChartKind::Bar,
            _ => ChartKind::Column,
        },
        b"lineChart" | b"line3DChart" => ChartKind::Line,
        b"pieChart" | b"pie3DChart" | b"doughnutChart" | b"ofPieChart" => ChartKind::Pie,
        b"scatterChart" | b"bubbleChart" => ChartKind::Scatter,
        b"areaChart" | b"area3DChart" => ChartKind::Area,
        _ => ChartKind::Other,
    }
}

/// Where the parts of a chart are in its tree.
pub(crate) struct Layout {
    /// `<c:chart>`.
    pub chart: El,
    /// `<c:plotArea>`.
    pub plot: Option<El>,
    /// The plot groups (`<c:barChart>` ...), the first one first.
    pub groups: Vec<El>,
    /// The axes (`<c:catAx>`, `<c:valAx>` ...).
    pub axes: Vec<El>,
    /// Every series with its group's index, in document order.
    pub series: Vec<(usize, El)>,
}

impl Layout {
    /// `None` when `t` is not a chart space.
    pub fn of(t: &Tree<'_>) -> Option<Layout> {
        if t.name(Tree::ROOT) != b"chartSpace" {
            return None;
        }
        let mut l = Layout {
            chart: Tree::ROOT,
            plot: None,
            groups: Vec::new(),
            axes: Vec::new(),
            series: Vec::new(),
        };
        let Some(chart) = t.child(Tree::ROOT, "chart") else {
            return Some(l);
        };
        l.chart = chart;
        l.plot = t.child(chart, "plotArea");
        for c in l.plot.iter().flat_map(|p| t.children(*p)) {
            if t.name(c).ends_with(b"Chart") {
                let g = l.groups.len();
                l.groups.push(c);
                l.series.extend(
                    t.children(c)
                        .filter(|s| t.name(*s) == b"ser")
                        .map(|s| (g, s)),
                );
            } else if t.name(c).ends_with(b"Ax") {
                l.axes.push(c);
            }
        }
        Some(l)
    }

    /// The axis ids group `g` is plotted on.
    pub fn axis_ids(&self, t: &Tree<'_>, g: usize) -> Vec<String> {
        self.groups.get(g).map_or_else(Vec::new, |&g| {
            t.children(g)
                .filter(|c| t.name(*c) == b"axId")
                .filter_map(|c| t.attr(c, "val"))
                .collect()
        })
    }

    pub fn axis(&self, t: &Tree<'_>, id: &str) -> Option<El> {
        self.axes
            .iter()
            .copied()
            .find(|&a| t.val(a, "axId").as_deref() == Some(id))
    }

    /// Whether group `g` is plotted on other axes than the first group.
    pub fn secondary(&self, t: &Tree<'_>, g: usize) -> bool {
        let (first, ids) = (self.axis_ids(t, 0), self.axis_ids(t, g));
        g > 0 && !first.is_empty() && !ids.is_empty() && !ids.iter().any(|i| first.contains(i))
    }

    /// The category (X) and value (Y) axis of group `g`.
    pub fn axes_of(&self, t: &Tree<'_>, g: usize) -> (Option<El>, Option<El>) {
        let ax: Vec<El> = self
            .axis_ids(t, g)
            .iter()
            .filter_map(|i| self.axis(t, i))
            .collect();
        let cat = ax
            .iter()
            .position(|&a| matches!(t.name(a), b"catAx" | b"dateAx"))
            .or((!ax.is_empty() && ax.iter().all(|&a| t.name(a) == b"valAx")).then_some(0));
        let val = (0..ax.len()).find(|&i| Some(i) != cat && t.name(ax[i]) == b"valAx");
        (cat.map(|i| ax[i]), val.map(|i| ax[i]))
    }

    /// The first group on the secondary axes.
    pub fn secondary_group(&self, t: &Tree<'_>) -> Option<usize> {
        (1..self.groups.len()).find(|&g| self.secondary(t, g))
    }
}

/// Cached (or literal) points: `ptCount` and `pt` elements.
fn points(t: &Tree<'_>, e: El, numeric: bool) -> Vec<Value> {
    let n: usize = t
        .val(e, "ptCount")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut out = vec![Value::Empty; n.min(MAX_CACHE)];
    for p in t.children(e).filter(|p| t.name(*p) == b"pt") {
        let Some(i) = t
            .attr(p, "idx")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|i| *i < MAX_CACHE)
        else {
            continue;
        };
        let Some(v) = t.child(p, "v") else { continue };
        let text = t.text(v);
        if out.len() <= i {
            out.resize(i + 1, Value::Empty);
        }
        out[i] = match text.trim().parse::<f64>() {
            Ok(x) if numeric => Value::Number(x),
            _ => Value::Text(Arc::from(text)),
        };
    }
    out
}

/// A data source element: `<c:cat>`, `<c:val>`, `<c:tx>` of a series ...
fn source(t: &Tree<'_>, e: El) -> Option<ChartSource> {
    for c in t.children(e) {
        let (numeric, cache) = match t.name(c) {
            b"numRef" => (true, t.child(c, "numCache")),
            b"strRef" => (false, t.child(c, "strCache")),
            b"numLit" => (true, Some(c)),
            b"strLit" => (false, Some(c)),
            // The innermost level labels the points.
            b"multiLvlStrRef" => (false, t.path(c, &["multiLvlStrCache", "lvl"])),
            b"v" => {
                return Some(ChartSource {
                    formula: None,
                    range: None,
                    cache: Arc::from(vec![Value::Text(Arc::from(t.text(c)))]),
                    edited: false,
                })
            }
            _ => continue,
        };
        let formula = t.child(c, "f").map(|f| t.text(f).trim().to_string());
        return Some(ChartSource {
            range: formula.as_deref().and_then(ChartRef::parse),
            formula,
            cache: Arc::from(cache.map_or_else(Vec::new, |k| points(t, k, numeric))),
            edited: false,
        });
    }
    None
}

/// The text of rich text: its runs, a space between paragraphs.
fn rich_text(t: &Tree<'_>, rich: El) -> String {
    let mut out = String::new();
    for p in t.children(rich).filter(|p| t.name(*p) == b"p") {
        if !out.is_empty() {
            out.push(' ');
        }
        for r in t.descendants(p).filter(|r| t.name(*r) == b"t") {
            out.push_str(&t.text(r));
        }
    }
    out
}

/// A `<c:title>`: its text or reference, `None` when it names neither (an automatic title).
fn title(t: &Tree<'_>, e: El) -> Option<ChartSource> {
    let tx = t.child(e, "tx")?;
    match t.child(tx, "rich") {
        Some(r) => Some(ChartSource::text(&rich_text(t, r))),
        None => source(t, tx),
    }
}

/// Colour of series `ser` as a chart of `kind` shows it.
fn series_fill(t: &Tree<'_>, ser: El, kind: ChartKind, theme: &Theme) -> Option<SeriesFill> {
    let sp = t.child(ser, "spPr");
    let line = sp
        .and_then(|s| t.child(s, "ln"))
        .and_then(|l| theme.fill(t, l));
    let marker = t.child(ser, "marker");
    let marks = marker.is_none_or(|m| t.val(m, "symbol").as_deref() != Some("none"));
    let mark = marker
        .and_then(|m| t.child(m, "spPr"))
        .and_then(|s| theme.fill(t, s));
    match kind {
        ChartKind::Line => match line {
            // Markers without a line, unless there are none either.
            Some(SeriesFill::None) if marks => mark.filter(|m| *m != SeriesFill::None),
            l => l,
        },
        ChartKind::Scatter => match (mark, line) {
            (Some(SeriesFill::Rgb(c)), _) if marks => Some(SeriesFill::Rgb(c)),
            (_, Some(SeriesFill::None)) if marks => None,
            (_, l) => l,
        },
        _ => sp.and_then(|s| theme.fill(t, s)),
    }
}

/// Reads the model of a chart part (everything but its anchor, which is `anchor`). `None` when
/// the part is not a well-formed chart space.
pub(crate) fn parse_chart(xml: &[u8], anchor: ChartAnchor, theme: &Theme) -> Option<Chart> {
    let t = Tree::parse(xml)?;
    let l = Layout::of(&t)?;
    let default_theme = *theme == Theme::default();
    let mut groups: Vec<ChartGroup> = l
        .groups
        .iter()
        .enumerate()
        .map(|(i, &g)| ChartGroup {
            kind: kind_of(&t, g),
            grouping: match t.val(g, "grouping").as_deref() {
                Some("stacked") => ChartGrouping::Stacked,
                Some("percentStacked") => ChartGrouping::PercentStacked,
                _ => ChartGrouping::Standard,
            },
            secondary: l.secondary(&t, i),
        })
        .collect();
    if groups.is_empty() {
        groups.push(ChartGroup {
            kind: ChartKind::Other,
            grouping: ChartGrouping::Standard,
            secondary: false,
        });
    }
    let mut series = Vec::with_capacity(l.series.len());
    for (k, &(g, s)) in l.series.iter().enumerate() {
        let kind = groups[g].kind;
        let first = |a: &str, b: &str| t.child(s, a).or_else(|| t.child(s, b));
        let idx = t
            .val(s, "idx")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(k);
        let fill = series_fill(&t, s, kind, theme).unwrap_or(if default_theme {
            SeriesFill::Auto
        } else {
            SeriesFill::Rgb(theme.auto(idx))
        });
        let mut point_fills: Vec<(u32, [u8; 3])> = t
            .children(s)
            .filter(|d| t.name(*d) == b"dPt")
            .take(MAX_POINTS)
            .filter_map(|d| {
                let i = t.val(d, "idx")?.trim().parse().ok()?;
                match theme.fill(&t, t.child(d, "spPr")?)? {
                    SeriesFill::Rgb(c) => Some((i, c)),
                    _ => None,
                }
            })
            .collect();
        point_fills.sort_by_key(|p| p.0);
        series.push(ChartSeries {
            group: g as u16,
            file_id: Some(k as u32),
            fill,
            color_no: idx.min(usize::from(u16::MAX) - 1) as u16,
            point_fills,
            name: t.child(s, "tx").and_then(|e| source(&t, e)),
            cat: first("cat", "xVal").and_then(|e| source(&t, e)),
            val: first("val", "yVal").and_then(|e| source(&t, e)),
        });
    }
    let title_of = |e: Option<El>| t.child(e?, "title").and_then(|x| title(&t, x));
    let (cat, val) = l.axes_of(&t, 0);
    let val2 = l.secondary_group(&t).and_then(|g| l.axes_of(&t, g).1);
    let chart_title = t.child(l.chart, "title").and_then(|e| {
        // A title without text shows the name of the only series.
        title(&t, e).or_else(|| match &series[..] {
            [one] if t.child(e, "tx").is_none() => one.name.clone(),
            _ => None,
        })
    });
    let legend = t.child(l.chart, "legend");
    Some(Chart {
        kind: groups[0].kind,
        grouping: groups[0].grouping,
        more: groups.split_off(1),
        title: chart_title,
        cat_title: title_of(cat),
        val_title: title_of(val),
        val2_title: title_of(val2),
        series,
        anchor,
        legend: legend.is_some(),
        legend_pos: match legend.and_then(|e| t.val(e, "legendPos")).as_deref() {
            Some("l") => LegendPos::Left,
            Some("t") => LegendPos::Top,
            Some("b") => LegendPos::Bottom,
            _ => LegendPos::Right,
        },
        plot_hidden: matches!(
            t.val(l.chart, "plotVisOnly").as_deref(),
            Some("0" | "false")
        ),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn anchor() -> ChartAnchor {
        ChartAnchor::cells(0, 0, 1, 1)
    }

    pub(crate) const COMBO: &str = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><c:chart><c:plotArea>
<c:barChart><c:barDir val="col"/><c:grouping val="clustered"/><c:ser><c:idx val="0"/><c:tx><c:strRef><c:f>S!$B$1</c:f></c:strRef></c:tx><c:spPr><a:solidFill><a:schemeClr val="accent2"><a:lumMod val="75000"/></a:schemeClr></a:solidFill></c:spPr><c:dPt><c:idx val="2"/><c:spPr><a:solidFill><a:srgbClr val="010203"/></a:solidFill></c:spPr></c:dPt><c:val><c:numRef><c:f>S!$B$2:$B$5</c:f></c:numRef></c:val></c:ser><c:axId val="1"/><c:axId val="2"/></c:barChart>
<c:lineChart><c:grouping val="standard"/><c:ser><c:idx val="1"/><c:spPr><a:ln><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln></c:spPr><c:val><c:numRef><c:f>S!$C$2:$C$5</c:f></c:numRef></c:val></c:ser><c:axId val="3"/><c:axId val="4"/></c:lineChart>
<c:catAx><c:axId val="1"/><c:title><c:tx><c:rich><a:p><a:r><a:t>Mon</a:t></a:r><a:r><a:t>th</a:t></a:r></a:p></c:rich></c:tx></c:title></c:catAx><c:valAx><c:axId val="2"/><c:title><c:tx><c:strRef><c:f>S!$B$1</c:f></c:strRef></c:tx></c:title></c:valAx><c:valAx><c:axId val="4"/><c:title><c:tx><c:rich><a:p><a:r><a:t>Rate</a:t></a:r></a:p></c:rich></c:tx></c:title></c:valAx><c:catAx><c:axId val="3"/><c:delete val="1"/></c:catAx></c:plotArea><c:legend><c:legendPos val="t"/></c:legend><c:plotVisOnly val="0"/></c:chart></c:chartSpace>"#;

    #[test]
    fn combination_charts() {
        let c = parse_chart(COMBO.as_bytes(), anchor(), &Theme::default()).unwrap();
        assert_eq!(c.kind, ChartKind::Column);
        assert_eq!(
            c.more,
            vec![ChartGroup {
                kind: ChartKind::Line,
                grouping: ChartGrouping::Standard,
                secondary: true
            }]
        );
        assert_eq!((c.series[0].group, c.series[1].group), (0, 1));
        // accent2 (ED7D31) at 75% luminance is Office's "darker 25%".
        assert_eq!(c.series[0].fill, SeriesFill::Rgb([0xC5, 0x5A, 0x11]));
        assert_eq!(c.series[0].point_fills, vec![(2, [1, 2, 3])]);
        assert_eq!(c.series[1].fill, SeriesFill::Rgb([255, 0, 0]));
        assert_eq!(c.cat_title, Some(ChartSource::text("Month")));
        assert_eq!(
            c.val_title.as_ref().unwrap().formula.as_deref(),
            Some("S!$B$1")
        );
        assert_eq!(c.val2_title, Some(ChartSource::text("Rate")));
        assert_eq!((c.legend, c.legend_pos), (true, LegendPos::Top));
        assert!(c.plot_hidden);
    }

    #[test]
    fn theme_colours() {
        let xml = r#"<a:theme xmlns:a="x"><a:themeElements><a:clrScheme name="x"><a:dk1><a:sysClr val="windowText" lastClr="111111"/></a:dk1><a:accent1><a:srgbClr val="00FF00"/></a:accent1></a:clrScheme></a:themeElements></a:theme>"#;
        let th = Theme::parse(xml.as_bytes()).unwrap();
        assert_eq!(th.named("tx1"), Some([0x11; 3]));
        assert_eq!(th.auto(0), [0, 255, 0]);
        assert_eq!(th.named("accent2"), Theme::default().named("accent2"));
        assert!(Theme::parse(b"<a:theme/>").is_none());
        // Automatic colours come from the file's theme.
        let x = COMBO
            .replace("<a:ln>", "<a:ln2>")
            .replace("</a:ln>", "</a:ln2>");
        let c = parse_chart(x.as_bytes(), anchor(), &th).unwrap();
        assert_eq!(c.series[1].fill, SeriesFill::Rgb(th.auto(1)));
        let c = parse_chart(x.as_bytes(), anchor(), &Theme::default()).unwrap();
        assert_eq!(c.series[1].fill, SeriesFill::Auto);
    }

    #[test]
    fn invisible_series_and_automatic_titles() {
        let x = COMBO
            .replace(
                r#"<a:solidFill><a:schemeClr val="accent2"><a:lumMod val="75000"/></a:schemeClr></a:solidFill>"#,
                "<a:noFill/>",
            )
            .replace("<c:plotArea>", "<c:title><c:overlay val=\"0\"/></c:title><c:plotArea>");
        let c = parse_chart(x.as_bytes(), anchor(), &Theme::default()).unwrap();
        assert_eq!(c.series[0].fill, SeriesFill::None);
        assert!(c.title.is_none(), "two series: no automatic title");
        let i = x.find("<c:lineChart>").unwrap();
        let j = x.find("</c:lineChart>").unwrap() + "</c:lineChart>".len();
        let one = format!("{}{}", &x[..i], &x[j..]);
        let c = parse_chart(one.as_bytes(), anchor(), &Theme::default()).unwrap();
        assert_eq!(c.title, c.series[0].name);
        assert!(c.title.is_some());
    }

    #[test]
    fn odd_charts_do_not_break() {
        let th = Theme::default();
        for x in [
            "<chartSpace/>",
            "<chartSpace><chart/></chartSpace>",
            "<chartSpace><chart><plotArea><barChart><ser/></barChart></plotArea></chart></chartSpace>",
            "<chartSpace><chart><plotArea><lineChart><ser><idx val=\"-3\"/><val><numRef/></val><dPt/></ser><axId/></lineChart><valAx/></plotArea><legend/></chart></chartSpace>",
            "<chartSpace><chart><plotArea><pieChart><ser><val><numLit><ptCount val=\"99999999999\"/><pt idx=\"70000\"><v>1</v></pt><pt><v/></pt></numLit></val></ser></pieChart></plotArea></chart></chartSpace>",
            "<chartSpace><chart><plotArea><barChart><ser><spPr><solidFill><srgbClr val=\"é12345\"/></solidFill></spPr></ser></barChart></plotArea></chart></chartSpace>",
        ] {
            let c = parse_chart(x.as_bytes(), anchor(), &th).unwrap_or_else(|| panic!("{x}"));
            assert!(c.series.iter().all(|s| usize::from(s.group) <= c.more.len()));
        }
        assert!(parse_chart(b"<c:other/>", anchor(), &th).is_none());
        assert!(parse_chart(b"<c:chartSpace><c:chart>", anchor(), &th).is_none());
    }
}
