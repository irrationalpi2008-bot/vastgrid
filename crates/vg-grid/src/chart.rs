//! Charts, headless: loading a chart's series from the sheet ([`load_chart`], on a background
//! thread) and laying it out into paint primitives ([`layout_chart`], on the UI thread). The app
//! only maps [`Prim`]s to its painter.
//!
//! # Large series
//!
//! A series of millions of cells is never held whole. [`load_chart`] streams the cells and folds
//! them into at most [`BUCKETS`] buckets per series (count, sum, minimum and maximum with their
//! positions), all series of a chart bucketed alike so stacking lines up; a scatter series keeps
//! at most [`MAX_SCATTER`] evenly strided points. [`layout_chart`] then folds the buckets once
//! more into the plot's pixel columns, so its cost depends on the chart's width, never on the
//! data: lines keep each column's first, lowest, highest and last value (their envelope looks
//! as it would with every point drawn), bars show each column's extreme, stacked charts the
//! column's mean.
//!
//! # Combination charts
//!
//! The plot groups of a combination chart share the category axis; each is laid out on the
//! primary (left) or the secondary (right) value axis, areas first, then bars, lines and points.
//! X/Y points mixed with category groups are placed by their position, not by their X value.
use std::f64::consts::PI;
use vg_core::{
    Cancel, Chart, ChartGroup, ChartGrouping, ChartKind, ChartSource, ChartValues, CoreError,
    LegendPos, Raw, SeriesFill,
};

/// Most buckets a series is folded into (series up to twice as long are kept point by point).
pub const BUCKETS: usize = 2048;
/// Most points a scatter series keeps.
pub const MAX_SCATTER: usize = 65_536;

/// A run of consecutive points of a series, folded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bucket {
    /// Points that are numbers (blanks and errors are gaps).
    pub n: u32,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    /// Positions (point indices) of the first minimum and the first maximum.
    pub min_at: u64,
    pub max_at: u64,
    pub first: f64,
    pub last: f64,
    /// Positions of `first` and `last`.
    pub first_at: u64,
    pub last_at: u64,
}

impl Bucket {
    const EMPTY: Bucket = Bucket {
        n: 0,
        sum: 0.0,
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
        min_at: 0,
        max_at: 0,
        first: f64::NAN,
        last: f64::NAN,
        first_at: u64::MAX,
        last_at: 0,
    };

    /// Adds point `i`; the points may come in any order.
    fn add(&mut self, i: u64, v: f64) {
        self.n += 1;
        self.sum += v;
        if v < self.min || v == self.min && i < self.min_at {
            self.min = v;
            self.min_at = i;
        }
        if v > self.max || v == self.max && i < self.max_at {
            self.max = v;
            self.max_at = i;
        }
        if i < self.first_at {
            self.first = v;
            self.first_at = i;
        }
        if i >= self.last_at {
            self.last = v;
            self.last_at = i;
        }
    }

    /// Folds `o`, which comes after `self`, into it.
    fn merge(&mut self, o: &Bucket) {
        if o.n == 0 {
            return;
        }
        if self.n == 0 {
            *self = *o;
            return;
        }
        self.n += o.n;
        self.sum += o.sum;
        if o.min < self.min {
            self.min = o.min;
            self.min_at = o.min_at;
        }
        if o.max > self.max {
            self.max = o.max;
            self.max_at = o.max_at;
        }
        self.last = o.last;
        self.last_at = o.last_at;
    }

    /// Whether the minimum comes before the maximum.
    pub fn min_first(&self) -> bool {
        self.min_at <= self.max_at
    }

    /// Mean of the bucket's numbers (NaN when it has none).
    pub fn mean(&self) -> f64 {
        if self.n == 0 {
            f64::NAN
        } else {
            self.sum / f64::from(self.n)
        }
    }
}

/// The plotted data of one series.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeriesData {
    pub name: String,
    /// Number of cells the series reads.
    pub len: u64,
    /// The chart's buckets of this series (category charts).
    pub buckets: Vec<Bucket>,
    /// Points of a scatter series.
    pub xy: Vec<(f64, f64)>,
    /// All of its cells are in rows a filter hides: it is neither drawn nor in the legend.
    pub hidden: bool,
}

/// A chart's data, ready to be laid out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartData {
    pub title: Option<String>,
    /// Titles of the category, value and secondary value axes.
    pub axis_titles: [Option<String>; 3],
    /// Points of the longest series: every bucket of a category chart covers
    /// `len / buckets` of them.
    pub len: u64,
    /// Label of the first point of each bucket.
    pub labels: Vec<String>,
    pub series: Vec<SeriesData>,
}

/// The number a cell is plotted at.
fn raw_number(v: &Raw<'_>, src: &dyn ChartValues) -> Option<f64> {
    match v {
        Raw::Number(x) if x.is_finite() => Some(*x),
        // Excel plots text as zero; blanks, booleans and errors leave a gap.
        Raw::Text(t) => Some(src.text_number(t).unwrap_or(0.0)),
        _ => None,
    }
}

fn raw_text(v: &Raw<'_>) -> String {
    match v {
        Raw::Text(t) => t.to_string(),
        Raw::Number(x) => {
            let mut s = String::new();
            crate::format_number(*x, &mut s);
            s
        }
        Raw::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Raw::Error(e) => format!("{e:?}"),
        Raw::Empty => String::new(),
    }
}

/// Visits a source's values, in any order: its cells as the sheet shows them (`hidden`: also
/// those in filtered-out rows), or the file's cached values when it is not a range.
fn visit(
    s: &ChartSource,
    hidden: bool,
    src: &dyn ChartValues,
    cancel: &Cancel,
    f: &mut dyn FnMut(u64, &Raw<'_>),
) -> vg_core::Result<()> {
    match &s.range {
        Some(r) => src.read_plotted(r, hidden, cancel, f),
        None => {
            for (i, v) in s.cache.iter().enumerate() {
                f(i as u64, &Raw::from(v));
            }
            Ok(())
        }
    }
}

fn source_len(s: &ChartSource, hidden: bool, src: &dyn ChartValues) -> u64 {
    match &s.range {
        Some(r) => src.plotted_len(r, hidden).unwrap_or(0),
        None => s.cache.len() as u64,
    }
}

/// The text of a name or title. A cell in a hidden row still gives it.
fn source_text(s: &ChartSource, src: &dyn ChartValues, cancel: &Cancel) -> String {
    let mut parts: Vec<(u64, String)> = Vec::new();
    let _ = visit(s, true, src, cancel, &mut |i, v| {
        if i < 16 {
            let t = raw_text(v);
            if !t.is_empty() {
                parts.push((i, t));
            }
        }
    });
    parts.sort_by_key(|p| p.0);
    let parts: Vec<String> = parts.into_iter().map(|p| p.1).collect();
    parts.join(" ")
}

/// Bucket of point `i` when `len` points are folded into `nb` buckets.
fn bucket_of(i: u64, len: u64, nb: usize) -> usize {
    if len as usize <= nb {
        i as usize
    } else {
        ((u128::from(i) * nb as u128) / u128::from(len)) as usize
    }
}

/// Number of buckets for `len` points.
pub fn bucket_count(len: u64) -> usize {
    if len <= 2 * BUCKETS as u64 {
        len as usize
    } else {
        BUCKETS
    }
}

/// Reads and folds the data of `chart` (see the module docs). Runs on a background thread;
/// `Err(Cancelled)` when `cancel` was set.
pub fn load_chart(
    chart: &Chart,
    src: &dyn ChartValues,
    cancel: &Cancel,
) -> vg_core::Result<ChartData> {
    let hidden = chart.plot_hidden;
    let text = |t: &Option<ChartSource>| {
        t.as_ref()
            .map(|t| source_text(t, src, cancel))
            .filter(|t| !t.is_empty())
    };
    let mut data = ChartData {
        title: text(&chart.title),
        axis_titles: [
            text(&chart.cat_title),
            text(&chart.val_title),
            text(&chart.val2_title),
        ],
        ..ChartData::default()
    };
    let len = chart
        .series
        .iter()
        .filter_map(|s| s.val.as_ref())
        .map(|v| source_len(v, hidden, src))
        .max()
        .unwrap_or(0);
    data.len = len;
    let nb = bucket_count(len);
    let scatter = chart.is_xy();
    for (k, s) in chart.series.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let name = s
            .name
            .as_ref()
            .map(|n| source_text(n, src, cancel))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Series{}", k + 1));
        let mut sd = SeriesData {
            name,
            ..SeriesData::default()
        };
        let Some(val) = &s.val else {
            data.series.push(sd);
            continue;
        };
        sd.len = source_len(val, hidden, src);
        sd.hidden = sd.len == 0
            && val
                .range
                .as_ref()
                .is_some_and(|r| src.len(r).is_some_and(|n| n > 0));
        if scatter {
            let stride = sd.len.div_ceil(MAX_SCATTER as u64).max(1);
            let kept = sd.len.div_ceil(stride) as usize;
            let mut xs = vec![f64::NAN; kept];
            match &s.cat {
                Some(c) => visit(c, hidden, src, cancel, &mut |i, v| {
                    if i % stride == 0 {
                        if let (Some(slot), Some(x)) =
                            (xs.get_mut((i / stride) as usize), raw_number(v, src))
                        {
                            *slot = x;
                        }
                    }
                })?,
                None => {
                    for (j, x) in xs.iter_mut().enumerate() {
                        *x = (j as u64 * stride + 1) as f64;
                    }
                }
            }
            let mut ys = vec![f64::NAN; kept];
            visit(val, hidden, src, cancel, &mut |i, v| {
                if i % stride == 0 {
                    if let (Some(slot), Some(y)) =
                        (ys.get_mut((i / stride) as usize), raw_number(v, src))
                    {
                        *slot = y;
                    }
                }
            })?;
            sd.xy = xs
                .into_iter()
                .zip(ys)
                .filter(|(x, y)| x.is_finite() && y.is_finite())
                .collect();
        } else {
            let mut b = vec![Bucket::EMPTY; nb];
            visit(val, hidden, src, cancel, &mut |i, v| {
                if let (Some(slot), Some(x)) =
                    (b.get_mut(bucket_of(i, len, nb)), raw_number(v, src))
                {
                    slot.add(i, x);
                }
            })?;
            sd.buckets = b;
        }
        data.series.push(sd);
    }
    // Category labels: the label of each bucket's first point.
    if !scatter {
        let mut labels = vec![String::new(); nb];
        let cat = chart.series.iter().find_map(|s| s.cat.as_ref());
        match cat {
            Some(c) => {
                let mut first = vec![u64::MAX; nb];
                visit(c, hidden, src, cancel, &mut |i, v| {
                    let b = bucket_of(i, len, nb);
                    if first.get(b).is_some_and(|f| i < *f) {
                        first[b] = i;
                        labels[b] = raw_text(v);
                    }
                })?;
            }
            None => {
                for (j, l) in labels.iter_mut().enumerate() {
                    let first = if len as usize <= nb {
                        j as u64
                    } else {
                        (j as u64 * len).div_ceil(nb as u64)
                    };
                    *l = (first + 1).to_string();
                }
            }
        }
        data.labels = labels;
    }
    Ok(data)
}

/// What a primitive is painted with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    /// The colour of series (or pie slice) `n` of the palette.
    Series(u16),
    /// A colour the file gives.
    Rgb([u8; 3]),
    Axis,
    Grid,
    Text,
    /// The chart area's background and border.
    Frame,
}

/// Horizontal alignment of a text: 0 left, 1 centre, 2 right of its point.
pub type Align = u8;

/// A paint primitive, in pixels from the chart's top-left corner.
#[derive(Clone, Debug, PartialEq)]
pub enum Prim {
    Rect {
        min: [f32; 2],
        max: [f32; 2],
        fill: Ink,
    },
    /// A polyline.
    Line {
        pts: Vec<[f32; 2]>,
        ink: Ink,
        width: f32,
    },
    /// A convex polygon, filled.
    Poly {
        pts: Vec<[f32; 2]>,
        fill: Ink,
    },
    Marker {
        at: [f32; 2],
        ink: Ink,
    },
    /// Text whose vertical centre is at `at.1`.
    Text {
        at: [f32; 2],
        text: String,
        align: Align,
        size: f32,
        ink: Ink,
    },
    /// Text read upwards (the title of a vertical axis), centred on `at`.
    VText {
        at: [f32; 2],
        text: String,
        size: f32,
        ink: Ink,
    },
}

/// A laid-out chart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub prims: Vec<Prim>,
}

/// Approximate width of `s` at font size `size` (no font access here).
fn text_w(s: &str, size: f32) -> f32 {
    s.chars().count() as f32 * size * 0.55
}

/// A "nice" step for about `ticks` intervals over `span`.
fn nice_step(span: f64, ticks: f64) -> f64 {
    if span.is_nan() || span <= 0.0 || !span.is_finite() {
        return 1.0;
    }
    let raw = span / ticks.max(1.0);
    let mag = 10f64.powf(raw.log10().floor());
    let f = raw / mag;
    let nice = if f <= 1.0 {
        1.0
    } else if f <= 2.0 {
        2.0
    } else if f <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * mag
}

/// Axis bounds and step covering `lo..=hi` (zero included when `zero`).
fn axis_range(mut lo: f64, mut hi: f64, zero: bool, ticks: f64) -> (f64, f64, f64) {
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0, 0.2);
    }
    if zero {
        lo = lo.min(0.0);
        hi = hi.max(0.0);
    }
    if hi - lo < 1e-300 {
        if hi == 0.0 {
            hi = 1.0;
        } else {
            let pad = hi.abs() * 0.1;
            lo -= pad;
            hi += pad;
            if zero {
                lo = lo.min(0.0);
                hi = hi.max(0.0);
            }
        }
    }
    let step = nice_step(hi - lo, ticks);
    let lo = (lo / step).floor() * step;
    let hi = (hi / step).ceil() * step;
    (lo, hi, step)
}

/// Tick label text.
pub fn tick_label(v: f64, step: f64) -> String {
    if v.abs() < step * 1e-9 {
        return "0".to_string();
    }
    let a = v.abs();
    if a >= 1e9 || (a < 1e-4 && a > 0.0) {
        return format!("{v:.1e}");
    }
    let decimals = if step >= 1.0 {
        0
    } else {
        (-step.log10().floor()) as usize
    };
    let s = format!("{v:.decimals$}");
    s
}

/// Pixel-column folding of buckets: for each of `cols` columns, the merge of the buckets that
/// fall in it (`None`: no bucket).
fn per_column(b: &[Bucket], cols: usize) -> Vec<Option<Bucket>> {
    if b.len() <= cols {
        return b.iter().map(|x| Some(*x)).collect();
    }
    let mut out: Vec<Option<Bucket>> = vec![None; cols];
    for (i, x) in b.iter().enumerate() {
        let c = i * cols / b.len();
        match &mut out[c] {
            Some(acc) => acc.merge(x),
            slot @ None => *slot = Some(*x),
        }
    }
    out
}

struct Plot {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

/// What series `k` is painted with; `None` when it is invisible.
fn series_ink(chart: &Chart, k: usize) -> Option<Ink> {
    let s = chart.series.get(k)?;
    match s.fill {
        SeriesFill::Auto => Some(Ink::Series(s.color_no)),
        SeriesFill::Rgb(c) => Some(Ink::Rgb(c)),
        SeriesFill::None => None,
    }
}

/// The colour given to point `i` of series `k` alone.
fn point_ink(chart: &Chart, k: usize, i: usize) -> Option<Ink> {
    let p = &chart.series.get(k)?.point_fills;
    let at = p.binary_search_by_key(&(i as u32), |x| x.0).ok()?;
    Some(Ink::Rgb(p[at].1))
}

/// A legend entry: its text, and the colour of its key when it has one.
type LegendItem = (String, Option<Ink>);

const LEGEND_ROW: f32 = 16.0;
/// Room an axis title takes across its axis.
const TITLE_ROOM: f32 = 16.0;

/// Places the legend on its side of `b` (left, top, right, bottom) and takes its room off it.
fn legend_layout(items: &[LegendItem], pos: LegendPos, b: &mut Plot, p: &mut Vec<Prim>) {
    let (w, h) = (b.x1 - b.x0, b.y1 - b.y0);
    let mut item = |x: f32, y: f32, (name, key): &LegendItem| {
        if let Some(k) = key {
            p.push(Prim::Rect {
                min: [x, y + 4.0],
                max: [x + 8.0, y + 12.0],
                fill: *k,
            });
        }
        p.push(Prim::Text {
            at: [x + 12.0, y + 8.0],
            text: name.clone(),
            align: 0,
            size: 11.0,
            ink: Ink::Text,
        });
    };
    match pos {
        LegendPos::Left | LegendPos::Right => {
            let lw = items
                .iter()
                .map(|(s, _)| text_w(s, 11.0))
                .fold(0.0f32, f32::max)
                .min((w + 16.0) * 0.3)
                + 22.0;
            if w - lw <= 72.0 {
                return;
            }
            let x = if pos == LegendPos::Right {
                b.x1 -= lw;
                b.x1 + 8.0
            } else {
                b.x0 += lw;
                b.x0 - lw
            };
            let rows = ((h - 2.0) / LEGEND_ROW).max(0.0) as usize;
            for (i, it) in items.iter().take(rows).enumerate() {
                item(x, b.y0 + 2.0 + i as f32 * LEGEND_ROW, it);
            }
        }
        LegendPos::Top | LegendPos::Bottom => {
            // Rows of entries, each row centred; at most a third of the height.
            let most = ((h / 3.0) / LEGEND_ROW) as usize;
            let mut rows: Vec<(f32, Vec<&LegendItem>)> = Vec::new();
            for it in items {
                let iw = (text_w(&it.0, 11.0) + 24.0).min(w);
                let full = rows.len() == most;
                match rows.last_mut() {
                    Some(r) if r.0 + iw <= w => {
                        r.0 += iw;
                        r.1.push(it);
                    }
                    _ if full => break,
                    _ => rows.push((iw, vec![it])),
                }
            }
            let lh = rows.len() as f32 * LEGEND_ROW;
            let y0 = if pos == LegendPos::Top {
                b.y0 += lh;
                b.y0 - lh
            } else {
                b.y1 -= lh;
                b.y1
            };
            for (i, (rw, row)) in rows.iter().enumerate() {
                let mut x = b.x0 + (w - rw) / 2.0;
                for it in row {
                    item(x, y0 + i as f32 * LEGEND_ROW, it);
                    x += text_w(&it.0, 11.0) + 24.0;
                }
            }
        }
    }
}

/// Lays out `chart` with `data` in a `w` x `h` pixel box. The cost depends on the box's size
/// and the number of series, not on the length of the data.
pub fn layout_chart(chart: &Chart, data: &ChartData, w: f32, h: f32) -> Scene {
    let mut p = Vec::new();
    p.push(Prim::Rect {
        min: [0.0, 0.0],
        max: [w, h],
        fill: Ink::Frame,
    });
    if w < 24.0 || h < 24.0 {
        return Scene { prims: p };
    }
    let pad = 8.0;
    let mut b = Plot {
        x0: pad,
        y0: pad,
        x1: w - pad,
        y1: h - pad,
    };
    if let Some(t) = &data.title {
        p.push(Prim::Text {
            at: [w / 2.0, b.y0 + 9.0],
            text: t.clone(),
            align: 1,
            size: 14.0,
            ink: Ink::Text,
        });
        b.y0 += 24.0;
    }
    let pie = chart.kind == ChartKind::Pie;
    if chart.legend {
        let items: Vec<LegendItem> = if pie {
            data.labels
                .iter()
                .take(32)
                .enumerate()
                .map(|(i, l)| {
                    let own = point_ink(chart, 0, i);
                    (l.clone(), Some(own.unwrap_or(Ink::Series(i as u16))))
                })
                .collect()
        } else {
            data.series
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.hidden)
                .map(|(i, s)| (s.name.clone(), series_ink(chart, i)))
                .collect()
        };
        legend_layout(&items, chart.legend_pos, &mut b, &mut p);
    }
    if pie {
        pie_layout(chart, data, b.x0, b.y0, b.x1, b.y1, &mut p);
        return Scene { prims: p };
    }
    if chart.groups().all(|g| g.kind == ChartKind::Other) {
        p.push(Prim::Text {
            at: [w / 2.0, (b.y0 + b.y1) / 2.0],
            text: "Chart type not shown".into(),
            align: 1,
            size: 12.0,
            ink: Ink::Axis,
        });
        return Scene { prims: p };
    }
    // Axis titles: along the bottom and up the sides (the axes of a bar chart trade places).
    let horizontal = chart.kind == ChartKind::Bar;
    let [cat, val, val2] = &data.axis_titles;
    let (below, left) = if horizontal { (val, cat) } else { (cat, val) };
    if below.is_some() {
        b.y1 -= TITLE_ROOM;
    }
    if left.is_some() {
        b.x0 += TITLE_ROOM;
    }
    let far = val2.as_ref().filter(|_| chart.has_secondary());
    match (far, horizontal) {
        (Some(_), true) => b.y0 += TITLE_ROOM,
        (Some(_), false) => b.x1 -= TITLE_ROOM,
        _ => {}
    }
    let (mx, my) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
    let across = |t: &String, y: f32| Prim::Text {
        at: [mx, y],
        text: t.clone(),
        align: 1,
        size: 11.0,
        ink: Ink::Text,
    };
    let up = |t: &String, x: f32| Prim::VText {
        at: [x, my],
        text: t.clone(),
        size: 11.0,
        ink: Ink::Text,
    };
    p.extend(below.as_ref().map(|t| across(t, b.y1 + 9.0)));
    p.extend(left.as_ref().map(|t| up(t, b.x0 - 9.0)));
    p.extend(far.map(|t| {
        if horizontal {
            across(t, b.y0 - 9.0)
        } else {
            up(t, b.x1 + 9.0)
        }
    }));
    if chart.is_xy() {
        scatter_layout(chart, data, &b, &mut p);
    } else {
        category_layout(chart, data, &b, &mut p);
    }
    Scene { prims: p }
}

fn pie_layout(
    chart: &Chart,
    data: &ChartData,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    p: &mut Vec<Prim>,
) {
    let Some(s) = data.series.first() else {
        return;
    };
    let vals: Vec<f64> = s
        .buckets
        .iter()
        .map(|b| if b.n > 0 { b.sum.abs() } else { 0.0 })
        .collect();
    let total: f64 = vals.iter().sum();
    if total <= 0.0 || !total.is_finite() {
        return;
    }
    let cx = (x0 + x1) / 2.0;
    let cy = (y0 + y1) / 2.0;
    let r = ((x1 - x0).min(y1 - y0) / 2.0 - 2.0).max(1.0);
    // Excel starts at 12 o'clock and goes clockwise.
    let mut a = -PI / 2.0;
    for (i, v) in vals.iter().enumerate() {
        let sweep = v / total * 2.0 * PI;
        if sweep <= 0.0 {
            continue;
        }
        let steps = ((sweep / (2.0 * PI) * 96.0).ceil() as usize).clamp(1, 96);
        // Convex pieces: a fan of at most a quarter turn each.
        let pieces = ((sweep / (PI / 2.0)).ceil() as usize).max(1);
        let per = steps.div_ceil(pieces).max(1);
        let mut k = 0;
        while k < steps {
            let end = (k + per).min(steps);
            let mut pts = vec![[cx, cy]];
            for j in k..=end {
                let t = a + sweep * j as f64 / steps as f64;
                pts.push([cx + r * t.cos() as f32, cy + r * t.sin() as f32]);
            }
            p.push(Prim::Poly {
                pts,
                fill: point_ink(chart, 0, i).unwrap_or(Ink::Series(i as u16)),
            });
            k = end;
        }
        a += sweep;
    }
}

/// A value axis: its bounds, step and tick labels.
struct ValueAxis {
    lo: f64,
    hi: f64,
    ticks: Vec<(f64, String)>,
}

impl ValueAxis {
    /// The axis covering `lo..=hi`, drawn `len` pixels long with a tick about every `every`.
    fn new(lo: f64, hi: f64, zero: bool, percent: bool, len: f32, every: f32) -> ValueAxis {
        let (lo, hi, step) = axis_range(lo, hi, zero, f64::from((len / every).max(2.0)));
        let mut ticks = Vec::new();
        let mut v = lo;
        while v <= hi + step * 1e-9 && ticks.len() < 200 {
            ticks.push((v, tick_label(v, step) + if percent { "%" } else { "" }));
            v += step;
        }
        ValueAxis { lo, hi, ticks }
    }

    /// Width of the widest tick label.
    fn width(&self) -> f32 {
        self.ticks
            .iter()
            .map(|(_, s)| text_w(s, 10.0))
            .fold(0.0f32, f32::max)
    }

    /// Where `v` is along the axis, 0 to 1.
    fn at(&self, v: f64) -> f32 {
        ((v - self.lo) / (self.hi - self.lo)) as f32
    }
}

fn tick_text(at: [f32; 2], text: &str, align: Align) -> Prim {
    Prim::Text {
        at,
        text: text.to_string(),
        align,
        size: 10.0,
        ink: Ink::Text,
    }
}

fn scatter_layout(chart: &Chart, data: &ChartData, b: &Plot, p: &mut Vec<Prim>) {
    let second = |k: usize| {
        chart
            .series
            .get(k)
            .is_some_and(|s| chart.group(s.group).secondary)
    };
    const NONE: (f64, f64) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut xr, mut yr) = (NONE, [NONE; 2]);
    let grow = |r: &mut (f64, f64), v: f64| *r = (r.0.min(v), r.1.max(v));
    for (k, s) in data.series.iter().enumerate() {
        for &(x, y) in &s.xy {
            grow(&mut xr, x);
            grow(&mut yr[usize::from(second(k))], y);
        }
    }
    let ya: Vec<ValueAxis> = yr[..1 + usize::from(chart.has_secondary())]
        .iter()
        .map(|r| ValueAxis::new(r.0, r.1, false, false, b.y1 - b.y0, 40.0))
        .collect();
    let xa = ValueAxis::new(xr.0, xr.1, false, false, b.x1 - b.x0, 80.0);
    let plot = Plot {
        x0: b.x0 + ya[0].width() + 6.0,
        y0: b.y0 + 4.0,
        x1: b.x1 - ya.get(1).map_or(0.0, |a| a.width() + 6.0),
        y1: b.y1 - 18.0,
    };
    let pw = (plot.x1 - plot.x0).max(1.0);
    let ph = (plot.y1 - plot.y0).max(1.0);
    for (v, s) in &ya[0].ticks {
        let y = plot.y1 - ya[0].at(*v) * ph;
        p.push(Prim::Line {
            pts: vec![[plot.x0, y], [plot.x1, y]],
            ink: Ink::Grid,
            width: 1.0,
        });
        p.push(tick_text([plot.x0 - 4.0, y], s, 2));
    }
    if let Some(a) = ya.get(1) {
        for (v, s) in &a.ticks {
            p.push(tick_text([plot.x1 + 4.0, plot.y1 - a.at(*v) * ph], s, 0));
        }
    }
    p.push(Prim::Line {
        pts: vec![[plot.x0, plot.y1], [plot.x1, plot.y1]],
        ink: Ink::Axis,
        width: 1.0,
    });
    for (v, s) in &xa.ticks {
        p.push(tick_text([plot.x0 + xa.at(*v) * pw, plot.y1 + 9.0], s, 1));
    }
    for (k, s) in data.series.iter().enumerate() {
        let Some(ink) = series_ink(chart, k) else {
            continue;
        };
        let ya = &ya[usize::from(second(k))];
        // One marker per occupied 3x3 pixel cell.
        let gw = (pw / 3.0).ceil() as usize + 1;
        let gh = (ph / 3.0).ceil() as usize + 1;
        let mut seen = vec![false; gw * gh];
        for &(x, y) in &s.xy {
            let (fx, fy) = (xa.at(x), ya.at(y));
            let cell = ((fy * ph / 3.0) as usize).min(gh - 1) * gw
                + ((fx * pw / 3.0) as usize).min(gw - 1);
            if !seen[cell] {
                seen[cell] = true;
                p.push(Prim::Marker {
                    at: [plot.x0 + fx * pw, plot.y1 - fy * ph],
                    ink,
                });
            }
        }
    }
}

/// A plot group being laid out: its series (with their numbers) folded into the slots.
struct GroupPlot {
    g: ChartGroup,
    series: Vec<(usize, Vec<Option<Bucket>>)>,
    /// Sum of the sizes in each slot (for 100% stacking).
    totals: Vec<f64>,
}

impl GroupPlot {
    fn stacked(&self) -> bool {
        self.g.grouping != ChartGrouping::Standard && self.g.kind != ChartKind::Scatter
    }

    fn percent(&self) -> bool {
        self.stacked() && self.g.grouping == ChartGrouping::PercentStacked
    }

    fn is_bar(&self) -> bool {
        matches!(self.g.kind, ChartKind::Column | ChartKind::Bar)
    }

    /// The value slot `c` stacks for a series whose mean there is `v`.
    fn stack_val(&self, c: usize, v: f64) -> f64 {
        match (self.percent(), self.totals[c]) {
            (false, _) => v,
            (true, t) if t > 0.0 => v / t * 100.0,
            _ => 0.0,
        }
    }

    /// Lowest and highest value plotted.
    fn range(&self) -> (f64, f64) {
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        if !self.stacked() {
            for b in self.series.iter().flat_map(|s| s.1.iter().flatten()) {
                if b.n > 0 {
                    lo = lo.min(b.min);
                    hi = hi.max(b.max);
                }
            }
            return (lo, hi);
        }
        // Bars stack what is below zero downwards; lines and areas add everything up.
        let split = self.is_bar();
        for c in 0..self.totals.len() {
            let (mut pos, mut neg) = (0.0f64, 0.0f64);
            for (_, s) in &self.series {
                let Some(b) = s.get(c).copied().flatten().filter(|b| b.n > 0) else {
                    continue;
                };
                let v = self.stack_val(c, b.mean());
                if v < 0.0 && split {
                    neg += v;
                } else {
                    pos += v;
                }
                lo = lo.min(neg).min(pos);
                hi = hi.max(pos);
            }
        }
        (lo, hi)
    }
}

/// Where categories and values are in the plot box.
struct Space {
    plot: Plot,
    horizontal: bool,
    slot_w: f32,
}

impl Space {
    /// Pixel of `f` (0 to 1) of the way along slot `c`. A bar chart's first category is at the
    /// bottom, as in Excel.
    fn cat(&self, c: usize, f: f32) -> f32 {
        let d = (c as f32 + f) * self.slot_w;
        if self.horizontal {
            self.plot.y1 - d
        } else {
            self.plot.x0 + d
        }
    }

    fn val(&self, a: &ValueAxis, v: f64) -> f32 {
        let f = a.at(v);
        if self.horizontal {
            self.plot.x0 + f * (self.plot.x1 - self.plot.x0)
        } else {
            self.plot.y1 - f * (self.plot.y1 - self.plot.y0)
        }
    }

    fn pt(&self, cat: f32, val: f32) -> [f32; 2] {
        if self.horizontal {
            [val, cat]
        } else {
            [cat, val]
        }
    }
}

fn category_layout(chart: &Chart, data: &ChartData, b: &Plot, p: &mut Vec<Prim>) {
    let horizontal = chart.kind == ChartKind::Bar;
    let nb = data
        .series
        .iter()
        .map(|s| s.buckets.len())
        .max()
        .unwrap_or(0);
    if nb == 0 {
        return;
    }
    // Columns of the category axis (pixels along it), and the data folded into them.
    let along = if horizontal { b.y1 - b.y0 } else { b.x1 - b.x0 };
    let slots = (along.max(1.0) as usize).min(nb).max(1);
    let mut groups: Vec<GroupPlot> = chart
        .groups()
        .enumerate()
        .filter(|(_, g)| !matches!(g.kind, ChartKind::Other | ChartKind::Pie))
        .map(|(i, g)| {
            let series: Vec<(usize, Vec<Option<Bucket>>)> = data
                .series
                .iter()
                .enumerate()
                .filter(|(k, s)| {
                    !s.hidden && chart.series.get(*k).map_or(0, |s| s.group) as usize == i
                })
                .map(|(k, s)| (k, per_column(&s.buckets, slots)))
                .collect();
            let mut totals = vec![0.0f64; slots];
            for (_, s) in &series {
                for (t, b) in totals.iter_mut().zip(s) {
                    let v = b.map_or(f64::NAN, |b| b.mean()).abs();
                    if v.is_finite() {
                        *t += v;
                    }
                }
            }
            GroupPlot { g, series, totals }
        })
        .collect();
    // Areas behind bars behind lines; the secondary axes' groups over the primary ones.
    groups.sort_by_key(|g| {
        let layer = match g.g.kind {
            ChartKind::Area => 0,
            ChartKind::Column | ChartKind::Bar => 1,
            ChartKind::Line => 2,
            _ => 3,
        };
        (g.g.secondary, layer)
    });
    let across = if horizontal { b.x1 - b.x0 } else { b.y1 - b.y0 };
    let axis = |secondary: bool| {
        let mut r = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut zero, mut percent) = (false, false);
        for g in groups.iter().filter(|g| g.g.secondary == secondary) {
            let (lo, hi) = g.range();
            r = (r.0.min(lo), r.1.max(hi));
            zero |= g.is_bar() || g.g.kind == ChartKind::Area || g.stacked();
            percent |= g.percent();
        }
        ValueAxis::new(r.0, r.1, zero, percent, across, 40.0)
    };
    let first = axis(false);
    let second = chart.has_secondary().then(|| axis(true));
    let cat_w = if horizontal {
        data.labels
            .iter()
            .take(512)
            .map(|l| text_w(l, 10.0))
            .fold(0.0f32, f32::max)
            .min((b.x1 - b.x0) * 0.3)
    } else {
        first.width()
    };
    // Room for the secondary axis' labels: right of the plot, or above a bar chart's.
    let (room_top, room_right) = match &second {
        Some(_) if horizontal => (14.0, 0.0),
        Some(a) => (0.0, a.width() + 2.0),
        None => (0.0, 0.0),
    };
    let plot = Plot {
        x0: b.x0 + cat_w + 6.0,
        y0: b.y0 + 4.0 + room_top,
        x1: b.x1 - 4.0 - room_right,
        y1: b.y1 - 18.0,
    };
    if plot.x1 - plot.x0 < 8.0 || plot.y1 - plot.y0 < 8.0 {
        return;
    }
    let len = if horizontal {
        plot.y1 - plot.y0
    } else {
        plot.x1 - plot.x0
    };
    let sp = Space {
        plot,
        horizontal,
        slot_w: len / slots as f32,
    };
    let plot = &sp.plot;
    for (v, s) in &first.ticks {
        let at = sp.val(&first, *v);
        let pts = if horizontal {
            vec![[at, plot.y0], [at, plot.y1]]
        } else {
            vec![[plot.x0, at], [plot.x1, at]]
        };
        p.push(Prim::Line {
            pts,
            ink: Ink::Grid,
            width: 1.0,
        });
        p.push(if horizontal {
            tick_text([at, plot.y1 + 9.0], s, 1)
        } else {
            tick_text([plot.x0 - 4.0, at], s, 2)
        });
    }
    if let Some(a) = &second {
        for (v, s) in &a.ticks {
            let at = sp.val(a, *v);
            p.push(if horizontal {
                tick_text([at, plot.y0 - 7.0], s, 1)
            } else {
                tick_text([plot.x1 + 4.0, at], s, 0)
            });
        }
    }
    // Category labels, thinned to fit.
    let label_room = if horizontal { 14.0 } else { 56.0 };
    let every = ((label_room / sp.slot_w).ceil() as usize).max(1);
    for c in (0..slots).step_by(every) {
        let Some(text) = data.labels.get(c * nb / slots) else {
            continue;
        };
        let at = sp.cat(c, 0.5);
        p.push(if horizontal {
            tick_text([plot.x0 - 4.0, at], text, 2)
        } else {
            tick_text([at, plot.y1 + 9.0], text, 1)
        });
    }
    for g in &groups {
        let axis = second.as_ref().filter(|_| g.g.secondary).unwrap_or(&first);
        if g.is_bar() {
            bars(chart, g, axis, &sp, slots == nb, p);
        } else {
            lines(chart, g, axis, &sp, p);
        }
    }
    // The category axis line, at zero.
    let zero_at = sp.val(&first, 0.0f64.clamp(first.lo, first.hi));
    let pts = if horizontal {
        vec![[zero_at, plot.y0], [zero_at, plot.y1]]
    } else {
        vec![[plot.x0, zero_at], [plot.x1, zero_at]]
    };
    p.push(Prim::Line {
        pts,
        ink: Ink::Axis,
        width: 1.0,
    });
}

/// The bars of group `g`. `points`: each slot is one point, which may have its own colour.
fn bars(chart: &Chart, g: &GroupPlot, a: &ValueAxis, sp: &Space, points: bool, p: &mut Vec<Prim>) {
    let stacked = g.stacked();
    let slots = g.totals.len();
    let (mut base_pos, mut base_neg) = (vec![0.0f64; slots], vec![0.0f64; slots]);
    let group = sp.slot_w * if sp.slot_w >= 4.0 { 0.7 } else { 1.0 };
    let bw = if stacked {
        group
    } else {
        group / g.series.len().max(1) as f32
    };
    let zero_at = sp.val(a, 0.0f64.clamp(a.lo, a.hi));
    // Slots run up the plot in a bar chart: so do the bars of a slot.
    let dir = if sp.horizontal { -1.0 } else { 1.0 };
    for (n, (k, s)) in g.series.iter().enumerate() {
        let ink = series_ink(chart, *k);
        for (c, b) in s.iter().enumerate() {
            let Some(b) = b.filter(|b| b.n > 0) else {
                continue;
            };
            let off = if stacked { 0.0 } else { n as f32 * bw };
            let ca = sp.cat(c, 0.5) + dir * (off - group / 2.0);
            let cb = ca + dir * bw;
            let (va, vb) = if stacked {
                let v = g.stack_val(c, b.mean());
                let base = if v >= 0.0 {
                    &mut base_pos
                } else {
                    &mut base_neg
                };
                let from = base[c];
                base[c] += v;
                (sp.val(a, from), sp.val(a, base[c]))
            } else {
                // The column's extreme: its largest value, or its lowest when all are
                // below zero.
                let v = if b.max > 0.0 || b.min >= 0.0 {
                    b.max
                } else {
                    b.min
                };
                (zero_at, sp.val(a, v))
            };
            let own = points.then(|| point_ink(chart, *k, c)).flatten();
            let Some(fill) = own.or(ink) else { continue };
            let (a, b) = (sp.pt(ca, va), sp.pt(cb, vb));
            p.push(Prim::Rect {
                min: [a[0].min(b[0]), a[1].min(b[1])],
                max: [
                    a[0].max(b[0]).max(a[0].min(b[0]) + 1.0),
                    a[1].max(b[1]).max(a[1].min(b[1]) + 1.0),
                ],
                fill,
            });
        }
    }
}

/// The lines, areas or points of group `g`.
fn lines(chart: &Chart, g: &GroupPlot, a: &ValueAxis, sp: &Space, p: &mut Vec<Prim>) {
    let (area, points) = (g.g.kind == ChartKind::Area, g.g.kind == ChartKind::Scatter);
    let stacked = g.stacked();
    let mut stack = vec![0.0f64; g.totals.len()];
    for (k, s) in &g.series {
        let ink = series_ink(chart, *k);
        let mut run: Vec<[f32; 2]> = Vec::new();
        let mut lower: Vec<[f32; 2]> = Vec::new();
        let flush = |run: &mut Vec<[f32; 2]>, lower: &mut Vec<[f32; 2]>, p: &mut Vec<Prim>| {
            let Some(ink) = ink else {
                run.clear();
                lower.clear();
                return;
            };
            if area {
                for i in 1..run.len() {
                    p.push(Prim::Poly {
                        pts: vec![lower[i - 1], run[i - 1], run[i], lower[i]],
                        fill: ink,
                    });
                }
            } else if points || run.len() == 1 {
                p.extend(run.iter().map(|at| Prim::Marker { at: *at, ink }));
            } else if run.len() > 1 {
                p.push(Prim::Line {
                    pts: std::mem::take(run),
                    ink,
                    width: 2.0,
                });
            }
            run.clear();
            lower.clear();
        };
        for (c, b) in s.iter().enumerate() {
            let Some(b) = b.filter(|b| b.n > 0) else {
                // A gap (blank cells), except under a stack, which reads them as 0.
                if !stacked {
                    flush(&mut run, &mut lower, p);
                }
                continue;
            };
            let x = sp.cat(c, 0.5);
            let at = |v: f64| sp.pt(x, sp.val(a, v));
            if stacked || area {
                let v = if stacked {
                    g.stack_val(c, b.mean())
                } else {
                    b.mean()
                };
                let base = stack[c];
                if stacked {
                    stack[c] += v;
                }
                run.push(at(base + v));
                lower.push(at(base));
            } else if points {
                run.push(at(b.mean()));
            } else if b.n == 1 || b.min == b.max {
                run.push(at(b.first));
            } else {
                // The column's envelope in the order its values came.
                let (m1, m2) = if b.min_first() {
                    (b.min, b.max)
                } else {
                    (b.max, b.min)
                };
                run.extend([b.first, m1, m2, b.last].map(at));
            }
        }
        flush(&mut run, &mut lower, p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use vg_core::{CellRange, ChartAnchor, ChartRef, Value};

    /// Column `c` of a sheet "S" holds `f(row)` for `rows` rows; column 0 holds text labels.
    struct Gen {
        rows: u64,
        f: fn(u64, u32) -> f64,
    }

    impl ChartValues for Gen {
        fn len(&self, r: &ChartRef) -> Option<u64> {
            let rows = r.range.r1.min(self.rows - 1).saturating_sub(r.range.r0) + 1;
            Some(rows * u64::from(r.range.cols()))
        }
        fn read(
            &self,
            r: &ChartRef,
            cancel: &Cancel,
            f: &mut dyn FnMut(u64, &Raw<'_>),
        ) -> vg_core::Result<()> {
            let end = r.range.r1.min(self.rows - 1);
            for (i, row) in (r.range.r0..=end).enumerate() {
                if i % 65536 == 0 && cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if r.range.c0 == 0 {
                    f(i as u64, &Raw::Text(format!("r{row}").into()));
                } else {
                    f(i as u64, &Raw::Number((self.f)(row, r.range.c0)));
                }
            }
            Ok(())
        }
    }

    fn chart(kind: ChartKind, rows: u64, cols: u32) -> Chart {
        Chart::from_range(
            kind,
            "S",
            CellRange {
                r0: 0,
                c0: 0,
                r1: rows,
                c1: cols,
            },
            true,
            true,
            ChartAnchor::cells(0, 5, 15, 8),
        )
    }

    #[test]
    fn small_series_keep_every_point() {
        let src = Gen {
            rows: 11,
            f: |r, c| (r * u64::from(c)) as f64,
        };
        let c = chart(ChartKind::Column, 10, 2);
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        assert_eq!(d.len, 10);
        assert_eq!(d.series.len(), 2);
        assert_eq!(d.series[0].buckets.len(), 10);
        assert_eq!(d.series[1].buckets[3].sum, 8.0);
        assert_eq!(d.labels[0], "r1");
        assert_eq!(
            d.series[0].name, "0",
            "names read from the header row (numbers here)"
        );
    }

    #[test]
    fn long_series_are_bucketed_with_their_extremes() {
        let src = Gen {
            rows: 1_000_001,
            f: |r, _| if r == 777_777 { 1e6 } else { (r % 100) as f64 },
        };
        let c = chart(ChartKind::Line, 1_000_000, 1);
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        assert_eq!(d.len, 1_000_000);
        let b = &d.series[0].buckets;
        assert_eq!(b.len(), BUCKETS);
        let n: u64 = b.iter().map(|b| u64::from(b.n)).sum();
        assert_eq!(n, 1_000_000);
        assert_eq!(
            b.iter().map(|b| b.max).fold(0.0, f64::max),
            1e6,
            "spike kept"
        );
        assert_eq!(d.labels.len(), BUCKETS);
        // Laid out in a few hundred pixels: bounded number of points.
        let s = layout_chart(&c, &d, 600.0, 300.0);
        let pts: usize = s
            .prims
            .iter()
            .map(|p| match p {
                Prim::Line { pts, .. } => pts.len(),
                _ => 1,
            })
            .sum();
        assert!(pts < 4 * 600 + 400, "{pts}");
    }

    #[test]
    fn cancel_stops_loading() {
        let src = Gen {
            rows: 10_000_000,
            f: |r, _| r as f64,
        };
        let c = chart(ChartKind::Line, 9_999_999, 1);
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(matches!(
            load_chart(&c, &src, &cancel),
            Err(CoreError::Cancelled)
        ));
    }

    #[test]
    fn scatter_is_strided() {
        let src = Gen {
            rows: 500_001,
            f: |r, c| if c == 1 { r as f64 } else { (r as f64).sqrt() },
        };
        let mut c = chart(ChartKind::Scatter, 500_000, 2);
        c.series.truncate(1);
        c.series[0].cat = Some(ChartSource::of(ChartRef {
            sheet: "S".into(),
            range: CellRange {
                r0: 1,
                c0: 1,
                r1: 500_000,
                c1: 1,
            },
        }));
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        assert!(d.series[0].xy.len() <= MAX_SCATTER);
        assert!(d.series[0].xy.len() > MAX_SCATTER / 2);
        let s = layout_chart(&c, &d, 400.0, 300.0);
        let markers = s
            .prims
            .iter()
            .filter(|p| matches!(p, Prim::Marker { .. }))
            .count();
        assert!(markers > 10 && markers < 20_000, "{markers}");
    }

    fn count(s: &Scene, f: impl Fn(&Prim) -> bool) -> usize {
        s.prims.iter().filter(|p| f(p)).count()
    }

    #[test]
    fn every_kind_lays_out() {
        let src = Gen {
            rows: 13,
            f: |r, c| (r as f64 - 4.0) * f64::from(c),
        };
        for kind in [
            ChartKind::Column,
            ChartKind::Bar,
            ChartKind::Line,
            ChartKind::Area,
            ChartKind::Pie,
            ChartKind::Scatter,
            ChartKind::Other,
        ] {
            for g in [
                ChartGrouping::Standard,
                ChartGrouping::Stacked,
                ChartGrouping::PercentStacked,
            ] {
                let mut c = chart(kind, 12, 3);
                c.grouping = g;
                c.title = Some(ChartSource::text("T"));
                let d = load_chart(&c, &src, &Cancel::new()).unwrap();
                let s = layout_chart(&c, &d, 480.0, 300.0);
                for p in &s.prims {
                    let pts: Vec<[f32; 2]> = match p {
                        Prim::Rect { min, max, .. } => vec![*min, *max],
                        Prim::Line { pts, .. } | Prim::Poly { pts, .. } => pts.clone(),
                        Prim::Marker { at, .. }
                        | Prim::Text { at, .. }
                        | Prim::VText { at, .. } => vec![*at],
                    };
                    for q in pts {
                        assert!(q[0].is_finite() && q[1].is_finite(), "{kind:?} {g:?} {p:?}");
                        assert!(
                            (-1.0..=481.0).contains(&q[0]) && (-1.0..=301.0).contains(&q[1]),
                            "{kind:?} {g:?} {p:?}"
                        );
                    }
                }
                let marks = count(&s, |p| {
                    matches!(
                        p,
                        Prim::Rect {
                            fill: Ink::Series(_),
                            ..
                        } | Prim::Line {
                            ink: Ink::Series(_),
                            ..
                        } | Prim::Poly { .. }
                            | Prim::Marker { .. }
                    )
                });
                if kind != ChartKind::Other {
                    assert!(marks > 0, "{kind:?} {g:?}");
                }
                assert!(count(&s, |p| matches!(p, Prim::Text { text, .. } if text == "T")) == 1);
            }
        }
    }

    #[test]
    fn clustered_columns_sit_side_by_side_and_stacks_on_top() {
        let src = Gen {
            rows: 3,
            f: |_, c| f64::from(c) * 10.0,
        };
        let mut c = chart(ChartKind::Column, 2, 2);
        c.legend = false;
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        let rects = |s: &Scene| -> Vec<([f32; 2], [f32; 2], u16)> {
            s.prims
                .iter()
                .filter_map(|p| match p {
                    Prim::Rect {
                        min,
                        max,
                        fill: Ink::Series(k),
                    } => Some((*min, *max, *k)),
                    _ => None,
                })
                .collect()
        };
        let s = layout_chart(&c, &d, 400.0, 300.0);
        let r = rects(&s);
        assert_eq!(r.len(), 4);
        // Same category: series 1 right of series 0, twice as tall.
        assert!(r[0].1[0] <= r[2].0[0] + 0.01);
        let h = |x: &([f32; 2], [f32; 2], u16)| x.1[1] - x.0[1];
        assert!((h(&r[2]) / h(&r[0]) - 2.0).abs() < 0.05);
        c.grouping = ChartGrouping::Stacked;
        let r = rects(&layout_chart(&c, &d, 400.0, 300.0));
        // Stacked: series 1 sits on series 0.
        assert!((r[2].1[1] - r[0].0[1]).abs() < 0.01);
    }

    /// Every primitive inside the box.
    fn in_box(s: &Scene, w: f32, h: f32) {
        for p in &s.prims {
            let pts = match p {
                Prim::Rect { min, max, .. } => vec![*min, *max],
                Prim::Line { pts, .. } | Prim::Poly { pts, .. } => pts.clone(),
                Prim::Marker { at, .. } | Prim::Text { at, .. } | Prim::VText { at, .. } => {
                    vec![*at]
                }
            };
            for q in pts {
                assert!(
                    (-1.0..=w + 1.0).contains(&q[0]) && (-1.0..=h + 1.0).contains(&q[1]),
                    "{p:?}"
                );
            }
        }
    }

    /// Columns and a line on the secondary axis with values a thousand times larger.
    fn combo() -> (Chart, ChartData) {
        let src = Gen {
            rows: 6,
            f: |r, c| r as f64 * if c == 2 { 1000.0 } else { 1.0 },
        };
        let mut c = chart(ChartKind::Column, 5, 2);
        c.more = vec![ChartGroup {
            kind: ChartKind::Line,
            grouping: ChartGrouping::Standard,
            secondary: true,
        }];
        c.series[1].group = 1;
        c.series[0].fill = SeriesFill::Rgb([1, 2, 3]);
        c.series[0].point_fills = vec![(4, [9, 9, 9])];
        c.val_title = Some(ChartSource::text("units"));
        c.val2_title = Some(ChartSource::text("rate"));
        c.cat_title = Some(ChartSource::text("month"));
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        (c, d)
    }

    #[test]
    fn combination_charts_use_both_axes() {
        let (mut c, d) = combo();
        let s = layout_chart(&c, &d, 480.0, 300.0);
        in_box(&s, 480.0, 300.0);
        let bars: Vec<(f32, Ink)> = s
            .prims
            .iter()
            .filter_map(|p| match p {
                Prim::Rect { min, max, fill } if matches!(fill, Ink::Rgb(_)) && max[0] < 400.0 => {
                    Some((min[1], *fill))
                }
                _ => None,
            })
            .collect();
        assert_eq!(bars.len(), 5);
        assert_eq!(
            (bars[0].1, bars[4].1),
            (Ink::Rgb([1, 2, 3]), Ink::Rgb([9, 9, 9]))
        );
        let line = s.prims.iter().find_map(|p| match p {
            Prim::Line {
                pts,
                ink: Ink::Series(1),
                ..
            } => Some(pts),
            _ => None,
        });
        // 5000 on the right axis is as high as 5 on the left one.
        assert!((line.unwrap()[4][1] - bars[4].0).abs() < 0.5);
        let texts = |t: &str| count(&s, |p| matches!(p, Prim::Text { text, .. } if text == t));
        assert_eq!((texts("5000"), texts("month")), (1, 1));
        let up: Vec<&String> = s
            .prims
            .iter()
            .filter_map(|p| match p {
                Prim::VText { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(up, ["units", "rate"]);
        // Every mix of kinds and sizes lays out inside its box.
        for a in [
            ChartKind::Column,
            ChartKind::Bar,
            ChartKind::Area,
            ChartKind::Other,
        ] {
            for b in [ChartKind::Line, ChartKind::Scatter, ChartKind::Column] {
                for g in [ChartGrouping::Standard, ChartGrouping::PercentStacked] {
                    c.kind = a;
                    c.more[0].kind = b;
                    c.more[0].grouping = g;
                    for (w, h) in [(480.0, 300.0), (90.0, 60.0), (30.0, 30.0)] {
                        in_box(&layout_chart(&c, &d, w, h), w, h);
                    }
                }
            }
        }
    }

    #[test]
    fn invisible_series_stack_but_are_not_drawn() {
        let src = Gen {
            rows: 3,
            f: |_, _| 10.0,
        };
        let mut c = chart(ChartKind::Column, 2, 2);
        c.grouping = ChartGrouping::Stacked;
        c.legend = false;
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        let top = |s: &Scene| -> Vec<[f32; 2]> {
            s.prims
                .iter()
                .filter_map(|p| match p {
                    Prim::Rect {
                        min,
                        fill: Ink::Series(_),
                        ..
                    } => Some(*min),
                    _ => None,
                })
                .collect()
        };
        let all = top(&layout_chart(&c, &d, 300.0, 300.0));
        c.series[0].fill = SeriesFill::None;
        let some = top(&layout_chart(&c, &d, 300.0, 300.0));
        assert_eq!(some, all[2..]);
    }

    #[test]
    fn legends_on_every_side() {
        let (mut c, d) = combo();
        let mut sizes = Vec::new();
        for pos in [
            LegendPos::Right,
            LegendPos::Left,
            LegendPos::Top,
            LegendPos::Bottom,
        ] {
            c.legend_pos = pos;
            let s = layout_chart(&c, &d, 480.0, 300.0);
            in_box(&s, 480.0, 300.0);
            let at = s.prims.iter().find_map(|p| match p {
                Prim::Text { at, text, .. } if *text == d.series[1].name => Some(*at),
                _ => None,
            });
            sizes.push(at.unwrap());
        }
        assert!(sizes[0][0] > 400.0 && sizes[1][0] < 60.0);
        assert!(sizes[2][1] < 40.0 && sizes[3][1] > 270.0);
    }

    /// Rows of [`Gen`] as a filter leaves them: odd rows only, last first.
    struct Odd(Gen, bool);

    impl ChartValues for Odd {
        fn len(&self, r: &ChartRef) -> Option<u64> {
            self.0.len(r)
        }
        fn read(
            &self,
            r: &ChartRef,
            cancel: &Cancel,
            f: &mut dyn FnMut(u64, &Raw<'_>),
        ) -> vg_core::Result<()> {
            self.0.read(r, cancel, f)
        }
        fn plotted_len(&self, r: &ChartRef, hidden: bool) -> Option<u64> {
            match (hidden, self.1 && r.range.c0 == 2) {
                (false, true) => Some(0),
                (false, _) => Some(r.range.r1.div_ceil(2)),
                _ => self.len(r),
            }
        }
        fn read_plotted(
            &self,
            r: &ChartRef,
            hidden: bool,
            cancel: &Cancel,
            f: &mut dyn FnMut(u64, &Raw<'_>),
        ) -> vg_core::Result<()> {
            if hidden {
                return self.read(r, cancel, f);
            }
            if self.plotted_len(r, false) == Some(0) {
                return Ok(());
            }
            let mut got = Vec::new();
            self.read(r, cancel, &mut |i, v| {
                got.push((i + r.range.r0, v.to_value()))
            })?;
            for (row, v) in got.iter().rev().filter(|x| x.0 % 2 == 1) {
                f(row / 2, &Raw::from(v));
            }
            Ok(())
        }
    }

    #[test]
    fn hidden_rows_are_not_plotted_unless_asked() {
        let gen = || Gen {
            rows: 11,
            f: |r, c| (r * u64::from(c)) as f64,
        };
        let mut c = chart(ChartKind::Line, 10, 2);
        let d = load_chart(&c, &Odd(gen(), false), &Cancel::new()).unwrap();
        assert_eq!(d.len, 5);
        assert_eq!(d.labels, ["r1", "r3", "r5", "r7", "r9"]);
        assert_eq!(d.series[1].buckets[4].sum, 18.0);
        c.plot_hidden = true;
        let d = load_chart(&c, &Odd(gen(), false), &Cancel::new()).unwrap();
        assert_eq!(d, load_chart(&c, &gen(), &Cancel::new()).unwrap());
        // A series whose cells are all hidden leaves the chart and its legend.
        c.plot_hidden = false;
        let d = load_chart(&c, &Odd(gen(), true), &Cancel::new()).unwrap();
        assert!(d.series[1].hidden && !d.series[0].hidden);
        let s = layout_chart(&c, &d, 400.0, 300.0);
        assert_eq!(
            count(&s, |p| matches!(
                p,
                Prim::Rect {
                    fill: Ink::Series(_),
                    ..
                }
            )),
            1
        );
    }

    #[test]
    fn points_may_come_in_any_order() {
        let mut a = Bucket::EMPTY;
        let mut b = Bucket::EMPTY;
        let v = [(0, 4.0), (1, 9.0), (2, 1.0), (3, 9.0), (4, 1.0), (5, 2.0)];
        for (i, x) in v {
            a.add(i, x);
        }
        for k in [3, 5, 0, 4, 2, 1] {
            b.add(v[k].0, v[k].1);
        }
        assert_eq!(a, b);
        assert_eq!((a.first, a.last, a.min_at, a.max_at), (4.0, 2.0, 2, 1));
    }

    #[test]
    fn pie_slices_cover_the_circle() {
        let src = Gen {
            rows: 5,
            f: |r, _| r as f64,
        };
        let c = chart(ChartKind::Pie, 4, 1);
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        let s = layout_chart(&c, &d, 300.0, 300.0);
        let mut area = 0.0f64;
        for p in &s.prims {
            if let Prim::Poly { pts, .. } = p {
                for i in 1..pts.len() - 1 {
                    let (a, b, c) = (pts[0], pts[i], pts[i + 1]);
                    area += f64::from(
                        ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs(),
                    ) / 2.0;
                }
            }
        }
        let legend_w = text_w("r4", 11.0) + 22.0;
        let r = f64::from(((300.0 - 16.0 - legend_w).min(300.0 - 16.0)) / 2.0 - 2.0);
        assert!((area / (PI * r * r) - 1.0).abs() < 0.01, "{area}");
    }

    #[test]
    fn literal_values_use_the_cache() {
        let mut c = chart(ChartKind::Line, 3, 1);
        c.series[0].val = Some(ChartSource {
            formula: Some("[1]S!$B$2:$B$4".into()),
            range: None,
            cache: Arc::from(vec![Value::Number(1.0), Value::Empty, Value::Number(3.0)]),
            edited: false,
        });
        let src = Gen {
            rows: 1,
            f: |_, _| 0.0,
        };
        let d = load_chart(&c, &src, &Cancel::new()).unwrap();
        assert_eq!(d.len, 3);
        assert_eq!(d.series[0].buckets[1].n, 0);
        assert_eq!(d.series[0].buckets[2].sum, 3.0);
    }

    #[test]
    fn ticks() {
        assert_eq!(nice_step(97.0, 5.0), 20.0);
        assert_eq!(axis_range(3.0, 97.0, true, 5.0), (0.0, 100.0, 20.0));
        assert_eq!(tick_label(0.30000000000000004, 0.1), "0.3");
        assert_eq!(tick_label(2e10, 1e10), "2.0e10");
        let (lo, hi, _) = axis_range(5.0, 5.0, false, 5.0);
        assert!(lo < 5.0 && hi > 5.0);
    }

    #[test]
    fn bucket_merge_keeps_order_of_extremes() {
        let mut a = Bucket::EMPTY;
        for (i, v) in [5.0, 1.0, 3.0].into_iter().enumerate() {
            a.add(i as u64, v);
        }
        assert!(!a.min_first(), "5 (the maximum) comes first");
        let mut b = Bucket::EMPTY;
        for (i, v) in [9.0, 4.0].into_iter().enumerate() {
            b.add(3 + i as u64, v);
        }
        a.merge(&b);
        assert_eq!(
            (a.min, a.max, a.n, a.first, a.last),
            (1.0, 9.0, 5, 5.0, 4.0)
        );
        assert!(a.min_first(), "1 comes before 9");
    }
}
