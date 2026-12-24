//! Charts floating over the grid: each is anchored to cells, so it scrolls with the sheet.
//!
//! The UI thread never reads cells for a chart: [`ChartLayer::sync`] starts a background load
//! (`vg_grid::chart::load_chart`, which folds long series) whenever the charts or the data they
//! read change, and lays a chart out (`vg_grid::chart::layout_chart`) only when its data or its
//! size changed. A frame only paints the cached primitives of the charts in view, so its cost
//! depends on the charts' pixel sizes, never on the length of their data.
//!
//! A click on a chart selects it (Delete removes it, Esc deselects); charts are hidden while
//! the sheet is sorted or filtered (they plot cells by their place in the sheet).
use crate::grid_view::GridView;
use crate::host::DocumentHost;
use egui::{pos2, vec2, Align2, Color32, FontId, Id, Pos2, Rect, Sense, Shape, Stroke, Ui};
use std::sync::Arc;
use vg_core::{Chart, JobHandle, Notifier, EMU_PER_PX};
use vg_grid::chart::{layout_chart, load_chart, ChartData, Ink, Prim, Scene};
use vg_grid::{GridMetrics, Viewport};

/// Office's default series colours.
const SERIES: [[u8; 3]; 10] = [
    [0x44, 0x72, 0xC4],
    [0xED, 0x7D, 0x31],
    [0xA5, 0xA5, 0xA5],
    [0xFF, 0xC0, 0x00],
    [0x5B, 0x9B, 0xD5],
    [0x70, 0xAD, 0x47],
    [0x26, 0x44, 0x78],
    [0x9E, 0x48, 0x0E],
    [0x63, 0x63, 0x63],
    [0x99, 0x73, 0x00],
];

/// Colour of series `k` (the palette repeats, darker each round, as Office's does).
pub fn series_color(k: u16) -> Color32 {
    let [r, g, b] = SERIES[k as usize % SERIES.len()];
    let round = (k as usize / SERIES.len()) as f32;
    let f = 1.0 / (1.0 + 0.35 * round);
    Color32::from_rgb(
        (f32::from(r) * f) as u8,
        (f32::from(g) * f) as u8,
        (f32::from(b) * f) as u8,
    )
}

struct Item {
    /// Index in the document (for delete).
    index: usize,
    chart: Arc<Chart>,
    data: Option<Arc<ChartData>>,
    job: Option<JobHandle<ChartData>>,
    /// Layout for (width, height) in whole pixels.
    scene: Option<((u32, u32), Arc<Scene>)>,
}

/// The charts of the active sheet, their data and their layouts.
#[derive(Default)]
pub struct ChartLayer {
    charts_gen: Option<u64>,
    data_gen: Option<u64>,
    items: Vec<Item>,
    /// The selected chart (position in the active sheet's list).
    selected: Option<usize>,
    /// Screen rects of the charts painted last frame (for clicks), with their positions.
    shown: Vec<(usize, Rect)>,
    /// Charts not painted because a sort or filter is active.
    pub hidden_by_view: bool,
}

impl ChartLayer {
    /// Forgets everything (a new document).
    pub fn reset(&mut self) {
        for it in &self.items {
            if let Some(j) = &it.job {
                j.cancel();
            }
        }
        *self = ChartLayer::default();
    }

    /// Number of charts on the active sheet.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The selected chart's document index.
    pub fn selected_index(&self) -> Option<usize> {
        self.selected
            .and_then(|i| self.items.get(i))
            .map(|it| it.index)
    }

    pub fn deselect(&mut self) {
        self.selected = None;
    }

    /// Rows and columns the charts reach (one past their bottom-right cells), for scrolling.
    pub fn extent(&self) -> (u64, vg_core::Col) {
        self.items.iter().fold((0, 0), |(r, c), it| {
            let a = &it.chart.anchor;
            let (tr, tc) = a.to.map_or((a.from.row, a.from.col), |t| (t.row, t.col));
            (r.max(u64::from(tr) + 1), c.max(tc.saturating_add(1)))
        })
    }

    /// Whether every chart has its data (tests and status).
    pub fn loaded(&self) -> bool {
        self.items
            .iter()
            .all(|i| i.data.is_some() && i.job.is_none())
    }

    /// Follows the host: reloads the chart list when it changed, starts loads when the data
    /// may have changed, and takes finished loads.
    pub fn sync(&mut self, host: &dyn DocumentHost, notify: &Arc<dyn Notifier>) {
        let g = host.charts_generation();
        if self.charts_gen != Some(g) {
            self.charts_gen = Some(g);
            let mut old = std::mem::take(&mut self.items);
            for (index, chart) in host.charts() {
                // An unchanged chart keeps its data and layout (no flicker on unrelated edits).
                let reuse = old
                    .iter()
                    .position(|o| *o.chart == chart)
                    .map(|p| old.swap_remove(p));
                self.items.push(match reuse {
                    Some(mut it) => {
                        it.index = index;
                        it
                    }
                    None => Item {
                        index,
                        chart: Arc::new(chart),
                        data: None,
                        job: None,
                        scene: None,
                    },
                });
            }
            for o in old {
                if let Some(j) = o.job {
                    j.cancel();
                }
            }
            if self.selected.is_some_and(|s| s >= self.items.len()) {
                self.selected = None;
            }
            self.data_gen = None;
        }
        if self.items.is_empty() {
            return;
        }
        let dg = host.data_generation();
        let stale: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                self.data_gen != Some(dg)
                    || (self.items[i].data.is_none() && self.items[i].job.is_none())
            })
            .collect();
        if !stale.is_empty() {
            if let Some(values) = host.chart_values() {
                for i in stale {
                    let it = &mut self.items[i];
                    if let Some(j) = it.job.take() {
                        j.cancel();
                    }
                    let chart = it.chart.clone();
                    let values = values.clone();
                    it.job = Some(JobHandle::spawn("vg-chart", notify.clone(), move |ctl| {
                        load_chart(&chart, &*values, ctl.cancel_token())
                    }));
                }
            }
            self.data_gen = Some(dg);
        }
        for it in &mut self.items {
            if let Some(r) = it.job.as_ref().and_then(|j| j.try_take()) {
                it.job = None;
                if let Ok(d) = r {
                    it.data = Some(Arc::new(d));
                    it.scene = None;
                }
            }
        }
    }

    /// Screen rect of `chart` on a grid drawn at `grid_rect`.
    pub fn chart_rect(chart: &Chart, vp: &Viewport, m: &GridMetrics, grid_rect: Rect) -> Rect {
        let emu = |v: i64| v as f32 / EMU_PER_PX as f32;
        let a = &chart.anchor;
        let x0 = vp.col_left(m, a.from.col) + emu(a.from.col_off);
        let y0 = vp.row_top(m, u64::from(a.from.row)) + emu(a.from.row_off);
        let (x1, y1) = match a.to {
            Some(t) => (
                vp.col_left(m, t.col) + emu(t.col_off),
                vp.row_top(m, u64::from(t.row)) + emu(t.row_off),
            ),
            None => (x0 + emu(a.ext.0), y0 + emu(a.ext.1)),
        };
        Rect::from_min_max(
            grid_rect.min + vec2(x0, y0),
            grid_rect.min + vec2(x1.max(x0 + 1.0), y1.max(y0 + 1.0)),
        )
    }

    /// Paints the charts in view over the grid and handles clicks on them. Call after the
    /// grid has been shown this frame.
    pub fn show(&mut self, ui: &mut Ui, grid: &GridView, view_active: bool, dark: bool) {
        self.shown.clear();
        self.hidden_by_view = view_active && !self.items.is_empty();
        if view_active || self.items.is_empty() {
            return;
        }
        let gr = grid.grid_rect;
        let m = &grid.metrics;
        let data_area = Rect::from_min_max(gr.min + vec2(m.gutter_w, m.header_h), gr.max);
        let pressed = ui.input(|i| {
            i.pointer
                .any_pressed()
                .then(|| i.pointer.interact_pos())
                .flatten()
        });
        let mut hit = None;
        for k in 0..self.items.len() {
            let rect = Self::chart_rect(&self.items[k].chart, &grid.vp, m, gr);
            let vis = rect.intersect(data_area);
            if !vis.is_positive() {
                continue;
            }
            self.shown.push((k, rect));
            let resp = ui.interact(vis, Id::new(("vg-chart", k)), Sense::click_and_drag());
            if resp.clicked() || resp.drag_started() {
                hit = Some(k);
            }
            let size = (rect.width().round() as u32, rect.height().round() as u32);
            let it = &mut self.items[k];
            let painter = ui.painter_at(vis);
            match &it.data {
                Some(d) => {
                    if it.scene.as_ref().is_none_or(|s| s.0 != size) {
                        let s = layout_chart(&it.chart, d, size.0 as f32, size.1 as f32);
                        it.scene = Some((size, Arc::new(s)));
                    }
                    if let Some((_, s)) = &it.scene {
                        paint_scene(&painter, s, rect.min, dark);
                    }
                }
                None => {
                    // Loading: an empty frame.
                    painter.rect(
                        rect,
                        0.0,
                        ink(Ink::Frame, dark),
                        Stroke::new(1.0_f32, ink(Ink::Axis, dark)),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            if self.selected == Some(k) {
                let sel = ui.visuals().selection.stroke.color;
                let p = ui.painter_at(data_area);
                p.rect_stroke(
                    rect,
                    0.0,
                    Stroke::new(2.0_f32, sel),
                    egui::StrokeKind::Inside,
                );
                for c in [
                    rect.left_top(),
                    rect.center_top(),
                    rect.right_top(),
                    rect.left_center(),
                    rect.right_center(),
                    rect.left_bottom(),
                    rect.center_bottom(),
                    rect.right_bottom(),
                ] {
                    p.rect_filled(Rect::from_center_size(c, vec2(7.0, 7.0)), 1.0, sel);
                }
            }
        }
        match (hit, pressed) {
            (Some(k), _) => self.selected = Some(k),
            (None, Some(p)) if !self.shown.iter().any(|(_, r)| r.contains(p)) => {
                self.selected = None
            }
            _ => {}
        }
    }
}

fn ink(i: Ink, dark: bool) -> Color32 {
    match (i, dark) {
        (Ink::Series(k), _) => series_color(k),
        (Ink::Frame, false) => Color32::WHITE,
        (Ink::Frame, true) => Color32::from_gray(0x24),
        (Ink::Axis, false) => Color32::from_gray(0x86),
        (Ink::Axis, true) => Color32::from_gray(0x90),
        (Ink::Grid, false) => Color32::from_gray(0xD9),
        (Ink::Grid, true) => Color32::from_gray(0x44),
        (Ink::Text, false) => Color32::from_gray(0x40),
        (Ink::Text, true) => Color32::from_gray(0xDD),
    }
}

/// Paints a laid-out chart with its top-left corner at `at`.
pub fn paint_scene(p: &egui::Painter, s: &Scene, at: Pos2, dark: bool) {
    let off = at.to_vec2();
    let pt = |q: [f32; 2]| pos2(q[0], q[1]) + off;
    for prim in &s.prims {
        match prim {
            Prim::Rect { min, max, fill } => {
                let r = Rect::from_min_max(pt(*min), pt(*max));
                if *fill == Ink::Frame {
                    p.rect(
                        r,
                        0.0,
                        ink(Ink::Frame, dark),
                        Stroke::new(1.0_f32, ink(Ink::Axis, dark)),
                        egui::StrokeKind::Inside,
                    );
                } else {
                    p.rect_filled(r, 0.0, ink(*fill, dark));
                }
            }
            Prim::Line { pts, ink: i, width } => {
                p.add(Shape::line(
                    pts.iter().map(|q| pt(*q)).collect(),
                    Stroke::new(*width, ink(*i, dark)),
                ));
            }
            Prim::Poly { pts, fill } => {
                p.add(Shape::convex_polygon(
                    pts.iter().map(|q| pt(*q)).collect(),
                    ink(*fill, dark),
                    Stroke::NONE,
                ));
            }
            Prim::Marker { at, ink: i } => {
                p.circle_filled(pt(*at), 2.5, ink(*i, dark));
            }
            Prim::Text {
                at,
                text,
                align,
                size,
                ink: i,
            } => {
                let a = match align {
                    0 => Align2::LEFT_CENTER,
                    1 => Align2::CENTER_CENTER,
                    _ => Align2::RIGHT_CENTER,
                };
                p.text(pt(*at), a, text, FontId::proportional(*size), ink(*i, dark));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::{CellRange, ChartAnchor, ChartKind};

    #[test]
    fn rects_follow_the_viewport() {
        let c = Chart::from_range(
            ChartKind::Column,
            "S",
            CellRange {
                r0: 0,
                c0: 0,
                r1: 3,
                c1: 1,
            },
            false,
            false,
            ChartAnchor::cells(10, 2, 5, 3),
        );
        let m = GridMetrics {
            row_h: 20.0,
            header_h: 26.0,
            gutter_w: 50.0,
            default_col_w: 100.0,
            ..GridMetrics::default()
        };
        let mut vp = Viewport::default();
        let g = Rect::from_min_size(pos2(5.0, 7.0), vec2(800.0, 600.0));
        let r = ChartLayer::chart_rect(&c, &vp, &m, g);
        assert_eq!(r.min, pos2(5.0 + 50.0 + 200.0, 7.0 + 26.0 + 200.0));
        assert_eq!(r.size(), vec2(300.0, 100.0));
        // Scrolled down 4 rows: it moves up with the cells.
        vp.first_row = 4;
        let r2 = ChartLayer::chart_rect(&c, &vp, &m, g);
        assert_eq!(r2.min.y, r.min.y - 80.0);
        assert_eq!(r2.size(), r.size());
    }

    #[test]
    fn palette_repeats_darker() {
        assert_eq!(series_color(0), Color32::from_rgb(0x44, 0x72, 0xC4));
        let a = series_color(10);
        assert!(a.r() < 0x44 && a.b() < 0xC4);
    }
}
