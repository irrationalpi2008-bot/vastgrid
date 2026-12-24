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
use std::f64::consts::PI;
use vg_core::{Cancel, Chart, ChartGrouping, ChartKind, ChartSource, ChartValues, CoreError, Raw};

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
    };

    fn add(&mut self, i: u64, v: f64) {
        if self.n == 0 {
            self.first = v;
        }
        self.n += 1;
        self.sum += v;
        if v < self.min {
            self.min = v;
            self.min_at = i;
        }
        if v > self.max {
            self.max = v;
            self.max_at = i;
        }
        self.last = v;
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
}

/// A chart's data, ready to be laid out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChartData {
    pub title: Option<String>,
    /// Points of the longest series: every bucket of a category chart covers
    /// `len / buckets` of them.
    pub len: u64,
    /// Label of the first point of each bucket.
    pub labels: Vec<String>,
    pub series: Vec<SeriesData>,
}

fn raw_number(v: &Raw<'_>) -> Option<f64> {
    match v {
        Raw::Number(x) if x.is_finite() => Some(*x),
        // Excel plots text as zero; blanks, booleans and errors leave a gap.
        Raw::Text(_) => Some(0.0),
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

/// Visits a source's values: its cells, or the file's cached values when it is not a range.
fn visit(
    s: &ChartSource,
    src: &dyn ChartValues,
    cancel: &Cancel,
    f: &mut dyn FnMut(u64, &Raw<'_>),
) -> vg_core::Result<()> {
    match &s.range {
        Some(r) => src.read(r, cancel, f),
        None => {
            for (i, v) in s.cache.iter().enumerate() {
                f(i as u64, &Raw::from(v));
            }
            Ok(())
        }
    }
}

fn source_len(s: &ChartSource, src: &dyn ChartValues) -> u64 {
    match &s.range {
        Some(r) => src.len(r).unwrap_or(0),
        None => s.cache.len() as u64,
    }
}

fn source_text(s: &ChartSource, src: &dyn ChartValues, cancel: &Cancel) -> String {
    let mut parts: Vec<String> = Vec::new();
    let _ = visit(s, src, cancel, &mut |i, v| {
        if i < 16 {
            let t = raw_text(v);
            if !t.is_empty() {
                parts.push(t);
            }
        }
    });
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
    let mut data = ChartData {
        title: chart
            .title
            .as_ref()
            .map(|t| source_text(t, src, cancel))
            .filter(|t| !t.is_empty()),
        ..ChartData::default()
    };
    let len = chart
        .series
        .iter()
        .filter_map(|s| s.val.as_ref())
        .map(|v| source_len(v, src))
        .max()
        .unwrap_or(0);
    data.len = len;
    let nb = bucket_count(len);
    let scatter = chart.kind == ChartKind::Scatter;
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
        sd.len = source_len(val, src);
        if scatter {
            let stride = sd.len.div_ceil(MAX_SCATTER as u64).max(1);
            let kept = sd.len.div_ceil(stride) as usize;
            let mut xs = vec![f64::NAN; kept];
            match &s.cat {
                Some(c) => visit(c, src, cancel, &mut |i, v| {
                    if i % stride == 0 {
                        if let (Some(slot), Some(x)) =
                            (xs.get_mut((i / stride) as usize), raw_number(v))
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
            visit(val, src, cancel, &mut |i, v| {
                if i % stride == 0 {
                    if let (Some(slot), Some(y)) =
                        (ys.get_mut((i / stride) as usize), raw_number(v))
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
            visit(val, src, cancel, &mut |i, v| {
                if let (Some(slot), Some(x)) = (b.get_mut(bucket_of(i, len, nb)), raw_number(v)) {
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
                let mut prev = usize::MAX;
                visit(c, src, cancel, &mut |i, v| {
                    let b = bucket_of(i, len, nb);
                    if b != prev {
                        prev = b;
                        if let Some(l) = labels.get_mut(b) {
                            *l = raw_text(v);
                        }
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
    let mut top = pad;
    if let Some(t) = &data.title {
        p.push(Prim::Text {
            at: [w / 2.0, top + 9.0],
            text: t.clone(),
            align: 1,
            size: 14.0,
            ink: Ink::Text,
        });
        top += 24.0;
    }
    let mut right = w - pad;
    let pie = chart.kind == ChartKind::Pie;
    let legend_items: Vec<(String, u16)> = if pie {
        data.labels
            .iter()
            .take(32)
            .enumerate()
            .map(|(i, l)| (l.clone(), i as u16))
            .collect()
    } else {
        data.series
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), i as u16))
            .collect()
    };
    if chart.legend && !legend_items.is_empty() {
        let lw = legend_items
            .iter()
            .map(|(s, _)| text_w(s, 11.0))
            .fold(0.0f32, f32::max)
            .min(w * 0.3)
            + 22.0;
        if w - lw > 80.0 {
            right -= lw;
            let mut y = top + 4.0;
            for (name, i) in &legend_items {
                if y + 14.0 > h - pad {
                    break;
                }
                p.push(Prim::Rect {
                    min: [right + 8.0, y + 2.0],
                    max: [right + 16.0, y + 10.0],
                    fill: Ink::Series(*i),
                });
                p.push(Prim::Text {
                    at: [right + 20.0, y + 6.0],
                    text: name.clone(),
                    align: 0,
                    size: 11.0,
                    ink: Ink::Text,
                });
                y += 16.0;
            }
        }
    }
    let bottom = h - pad;
    match chart.kind {
        ChartKind::Pie => pie_layout(data, pad, top, right, bottom, &mut p),
        ChartKind::Scatter => scatter_layout(data, pad, top, right, bottom, &mut p),
        ChartKind::Other => {
            p.push(Prim::Text {
                at: [w / 2.0, (top + bottom) / 2.0],
                text: "Chart type not shown".into(),
                align: 1,
                size: 12.0,
                ink: Ink::Axis,
            });
        }
        _ => category_layout(chart, data, pad, top, right, bottom, &mut p),
    }
    Scene { prims: p }
}

fn pie_layout(data: &ChartData, x0: f32, y0: f32, x1: f32, y1: f32, p: &mut Vec<Prim>) {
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
                fill: Ink::Series(i as u16),
            });
            k = end;
        }
        a += sweep;
    }
}

fn scatter_layout(data: &ChartData, x0: f32, y0: f32, x1: f32, y1: f32, p: &mut Vec<Prim>) {
    let (mut xl, mut xh, mut yl, mut yh) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for s in &data.series {
        for &(x, y) in &s.xy {
            xl = xl.min(x);
            xh = xh.max(x);
            yl = yl.min(y);
            yh = yh.max(y);
        }
    }
    let (ylo, yhi, ystep) = axis_range(yl, yh, false, ((y1 - y0) / 40.0).max(2.0) as f64);
    let (xlo, xhi, xstep) = axis_range(xl, xh, false, ((x1 - x0) / 80.0).max(2.0) as f64);
    let plot = axes(p, x0, y0, x1, y1, ylo, yhi, ystep);
    // X ticks.
    let mut v = xlo;
    let mut guard = 0;
    while v <= xhi + xstep * 1e-9 && guard < 200 {
        let x = plot.x0 + ((v - xlo) / (xhi - xlo)) as f32 * (plot.x1 - plot.x0);
        p.push(Prim::Text {
            at: [x, plot.y1 + 9.0],
            text: tick_label(v, xstep),
            align: 1,
            size: 10.0,
            ink: Ink::Text,
        });
        v += xstep;
        guard += 1;
    }
    let pw = (plot.x1 - plot.x0).max(1.0);
    let ph = (plot.y1 - plot.y0).max(1.0);
    for (k, s) in data.series.iter().enumerate() {
        // One marker per occupied 3x3 pixel cell.
        let gw = (pw / 3.0).ceil() as usize + 1;
        let gh = (ph / 3.0).ceil() as usize + 1;
        let mut seen = vec![false; gw * gh];
        for &(x, y) in &s.xy {
            let fx = ((x - xlo) / (xhi - xlo)) as f32;
            let fy = ((y - ylo) / (yhi - ylo)) as f32;
            let px = plot.x0 + fx * pw;
            let py = plot.y1 - fy * ph;
            let cell = ((fy * ph / 3.0) as usize).min(gh - 1) * gw
                + ((fx * pw / 3.0) as usize).min(gw - 1);
            if !seen[cell] {
                seen[cell] = true;
                p.push(Prim::Marker {
                    at: [px, py],
                    ink: Ink::Series(k as u16),
                });
            }
        }
    }
}

/// Draws the value axis (gridlines and labels on the left) and returns the plot box.
#[allow(clippy::too_many_arguments)]
fn axes(
    p: &mut Vec<Prim>,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    lo: f64,
    hi: f64,
    step: f64,
) -> Plot {
    let mut labels = Vec::new();
    let mut v = lo;
    let mut guard = 0;
    while v <= hi + step * 1e-9 && guard < 200 {
        labels.push((v, tick_label(v, step)));
        v += step;
        guard += 1;
    }
    let lw = labels
        .iter()
        .map(|(_, s)| text_w(s, 10.0))
        .fold(0.0f32, f32::max);
    let plot = Plot {
        x0: x0 + lw + 6.0,
        y0: y0 + 4.0,
        x1,
        y1: y1 - 18.0,
    };
    for (v, s) in labels {
        let y = plot.y1 - ((v - lo) / (hi - lo)) as f32 * (plot.y1 - plot.y0);
        p.push(Prim::Line {
            pts: vec![[plot.x0, y], [plot.x1, y]],
            ink: Ink::Grid,
            width: 1.0,
        });
        p.push(Prim::Text {
            at: [plot.x0 - 4.0, y],
            text: s,
            align: 2,
            size: 10.0,
            ink: Ink::Text,
        });
    }
    p.push(Prim::Line {
        pts: vec![[plot.x0, plot.y1], [plot.x1, plot.y1]],
        ink: Ink::Axis,
        width: 1.0,
    });
    plot
}

fn category_layout(
    chart: &Chart,
    data: &ChartData,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    p: &mut Vec<Prim>,
) {
    let horizontal = chart.kind == ChartKind::Bar;
    let stacked = chart.grouping != ChartGrouping::Standard;
    let percent = chart.grouping == ChartGrouping::PercentStacked;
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
    let along = if horizontal { y1 - y0 } else { x1 - x0 };
    let cols = (along.max(1.0) as usize).min(nb).max(1);
    let folded: Vec<Vec<Option<Bucket>>> = data
        .series
        .iter()
        .map(|s| per_column(&s.buckets, cols))
        .collect();
    let slots = folded.first().map_or(0, Vec::len).max(1);
    // Stacked values: the mean of each column, stacked on the earlier series.
    let mut base_pos = vec![0.0f64; slots];
    let mut base_neg = vec![0.0f64; slots];
    let totals: Vec<f64> = (0..slots)
        .map(|c| {
            folded
                .iter()
                .filter_map(|s| s.get(c).copied().flatten())
                .map(|b| b.mean())
                .filter(|v| v.is_finite())
                .map(f64::abs)
                .sum()
        })
        .collect();
    let stack_val = |c: usize, v: f64| -> f64 {
        if percent {
            if totals[c] > 0.0 {
                v / totals[c] * 100.0
            } else {
                0.0
            }
        } else {
            v
        }
    };
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    if stacked {
        let mut pos = vec![0.0f64; slots];
        let mut neg = vec![0.0f64; slots];
        for s in &folded {
            for (c, b) in s.iter().enumerate() {
                if let Some(v) = b.map(|b| b.mean()).filter(|v| v.is_finite()) {
                    let v = stack_val(c, v);
                    if v >= 0.0 {
                        pos[c] += v;
                    } else {
                        neg[c] += v;
                    }
                }
            }
        }
        for c in 0..slots {
            hi = hi.max(pos[c]);
            lo = lo.min(neg[c]);
        }
    } else {
        for s in &folded {
            for b in s.iter().flatten().filter(|b| b.n > 0) {
                lo = lo.min(b.min);
                hi = hi.max(b.max);
            }
        }
    }
    let bars = matches!(chart.kind, ChartKind::Column | ChartKind::Bar);
    let zero = bars || chart.kind == ChartKind::Area || stacked;
    let across = if horizontal { x1 - x0 } else { y1 - y0 };
    let (lo, hi, step) = axis_range(lo, hi, zero, (across / 40.0).max(2.0) as f64);
    // Value axis labels and gridlines.
    let mut labels = Vec::new();
    let mut v = lo;
    let mut guard = 0;
    while v <= hi + step * 1e-9 && guard < 200 {
        labels.push((v, tick_label(v, step) + if percent { "%" } else { "" }));
        v += step;
        guard += 1;
    }
    let cat_w = if horizontal {
        data.labels
            .iter()
            .take(512)
            .map(|l| text_w(l, 10.0))
            .fold(0.0f32, f32::max)
            .min((x1 - x0) * 0.3)
    } else {
        labels
            .iter()
            .map(|(_, s)| text_w(s, 10.0))
            .fold(0.0f32, f32::max)
    };
    let plot = Plot {
        x0: x0 + cat_w + 6.0,
        y0: y0 + 4.0,
        x1: x1 - 4.0,
        y1: y1 - 18.0,
    };
    if plot.x1 - plot.x0 < 8.0 || plot.y1 - plot.y0 < 8.0 {
        return;
    }
    // Value -> pixel along the value axis; category slot -> pixel range along the other.
    let vpos = |v: f64| -> f32 {
        let f = ((v - lo) / (hi - lo)) as f32;
        if horizontal {
            plot.x0 + f * (plot.x1 - plot.x0)
        } else {
            plot.y1 - f * (plot.y1 - plot.y0)
        }
    };
    let (c0, c1) = if horizontal {
        (plot.y0, plot.y1)
    } else {
        (plot.x0, plot.x1)
    };
    let slot_w = (c1 - c0) / slots as f32;
    // A bar chart's first category is at the bottom, as in Excel.
    let cpos = |c: usize, f: f32| -> f32 {
        if horizontal {
            c1 - (c as f32 + f) * slot_w
        } else {
            c0 + (c as f32 + f) * slot_w
        }
    };
    let pt = |cat: f32, val: f32| -> [f32; 2] {
        if horizontal {
            [val, cat]
        } else {
            [cat, val]
        }
    };
    for (v, s) in &labels {
        let at = vpos(*v);
        let (a, b) = if horizontal {
            ([at, plot.y0], [at, plot.y1])
        } else {
            ([plot.x0, at], [plot.x1, at])
        };
        p.push(Prim::Line {
            pts: vec![a, b],
            ink: Ink::Grid,
            width: 1.0,
        });
        p.push(if horizontal {
            Prim::Text {
                at: [at, plot.y1 + 9.0],
                text: s.clone(),
                align: 1,
                size: 10.0,
                ink: Ink::Text,
            }
        } else {
            Prim::Text {
                at: [plot.x0 - 4.0, at],
                text: s.clone(),
                align: 2,
                size: 10.0,
                ink: Ink::Text,
            }
        });
    }
    // Category labels, thinned to fit.
    let label_room = if horizontal { 14.0 } else { 56.0 };
    let every = ((label_room / slot_w).ceil() as usize).max(1);
    for c in (0..slots).step_by(every) {
        let bucket = c * nb / slots;
        let Some(text) = data.labels.get(bucket) else {
            continue;
        };
        let at = cpos(c, 0.5);
        p.push(if horizontal {
            Prim::Text {
                at: [plot.x0 - 4.0, at],
                text: text.clone(),
                align: 2,
                size: 10.0,
                ink: Ink::Text,
            }
        } else {
            Prim::Text {
                at: [at, plot.y1 + 9.0],
                text: text.clone(),
                align: 1,
                size: 10.0,
                ink: Ink::Text,
            }
        });
    }
    let zero_at = vpos(0.0f64.clamp(lo, hi));
    let ns = folded.len().max(1);
    match chart.kind {
        ChartKind::Column | ChartKind::Bar => {
            let group = slot_w * if slot_w >= 4.0 { 0.7 } else { 1.0 };
            let bw = if stacked { group } else { group / ns as f32 };
            for (k, s) in folded.iter().enumerate() {
                for (c, b) in s.iter().enumerate() {
                    let Some(b) = b.filter(|b| b.n > 0) else {
                        continue;
                    };
                    let start = cpos(c, 0.5)
                        + if horizontal {
                            group / 2.0
                        } else {
                            -group / 2.0
                        };
                    let off = if stacked { 0.0 } else { k as f32 * bw };
                    let (ca, cb) = if horizontal {
                        (start - off - bw, start - off)
                    } else {
                        (start + off, start + off + bw)
                    };
                    let (va, vb) = if stacked {
                        let v = stack_val(c, b.mean());
                        let base = if v >= 0.0 {
                            &mut base_pos
                        } else {
                            &mut base_neg
                        };
                        let from = base[c];
                        base[c] += v;
                        (vpos(from), vpos(base[c]))
                    } else {
                        // The column's extreme: its largest value, or its lowest when all are
                        // below zero.
                        let v = if b.max > 0.0 || b.min >= 0.0 {
                            b.max
                        } else {
                            b.min
                        };
                        (zero_at, vpos(v))
                    };
                    let (a, bb) = (pt(ca, va), pt(cb, vb));
                    p.push(Prim::Rect {
                        min: [a[0].min(bb[0]), a[1].min(bb[1])],
                        max: [
                            a[0].max(bb[0]).max(a[0].min(bb[0]) + 1.0),
                            a[1].max(bb[1]).max(a[1].min(bb[1]) + 1.0),
                        ],
                        fill: Ink::Series(k as u16),
                    });
                }
            }
        }
        ChartKind::Line | ChartKind::Area => {
            let area = chart.kind == ChartKind::Area;
            for (k, s) in folded.iter().enumerate() {
                let mut run: Vec<[f32; 2]> = Vec::new();
                let mut lower: Vec<[f32; 2]> = Vec::new();
                let flush =
                    |run: &mut Vec<[f32; 2]>, lower: &mut Vec<[f32; 2]>, p: &mut Vec<Prim>| {
                        if area {
                            for i in 1..run.len() {
                                p.push(Prim::Poly {
                                    pts: vec![lower[i - 1], run[i - 1], run[i], lower[i]],
                                    fill: Ink::Series(k as u16),
                                });
                            }
                        } else if run.len() > 1 {
                            p.push(Prim::Line {
                                pts: std::mem::take(run),
                                ink: Ink::Series(k as u16),
                                width: 2.0,
                            });
                        } else if run.len() == 1 {
                            p.push(Prim::Marker {
                                at: run[0],
                                ink: Ink::Series(k as u16),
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
                    let x = cpos(c, 0.5);
                    if stacked || area {
                        let v = if stacked {
                            stack_val(c, b.mean())
                        } else {
                            b.mean()
                        };
                        let base = if stacked { base_pos[c] } else { 0.0 };
                        if stacked {
                            base_pos[c] += v;
                        }
                        run.push(pt(x, vpos(base + v)));
                        lower.push(pt(x, vpos(base)));
                    } else if b.n == 1 || b.min == b.max {
                        run.push(pt(x, vpos(b.first)));
                    } else {
                        // The column's envelope in the order its values came.
                        let (m1, m2) = if b.min_first() {
                            (b.min, b.max)
                        } else {
                            (b.max, b.min)
                        };
                        for v in [b.first, m1, m2, b.last] {
                            run.push(pt(x, vpos(v)));
                        }
                    }
                }
                flush(&mut run, &mut lower, p);
            }
        }
        _ => {}
    }
    // The category axis line, at zero.
    let (a, b) = if horizontal {
        ([zero_at, plot.y0], [zero_at, plot.y1])
    } else {
        ([plot.x0, zero_at], [plot.x1, zero_at])
    };
    p.push(Prim::Line {
        pts: vec![a, b],
        ink: Ink::Axis,
        width: 1.0,
    });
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
                        Prim::Marker { at, .. } | Prim::Text { at, .. } => vec![*at],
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
