//! Charts floating over the grid: each is anchored to cells, so it scrolls with the sheet.
//!
//! The UI thread never reads cells for a chart: [`ChartLayer::sync`] starts a background load
//! (`vg_grid::chart::load_chart`, which folds long series) whenever the charts or the data they
//! read change, and lays a chart out (`vg_grid::chart::layout_chart`) only when its data or its
//! size changed. A frame only paints the cached primitives of the charts in view, so its cost
//! depends on the charts' pixel sizes, never on the length of their data.
//!
//! A click on a chart selects it (Delete removes it, Esc deselects). Dragging it moves it,
//! dragging a handle of the selected one resizes it; the document changes once, when the button
//! is released ([`ChartAction::Anchor`]). A double click, or the context menu, edits it.
//!
//! While the sheet is filtered a chart sits on the rows left (`crate::chart_place`) and plots
//! only those, unless the file says otherwise; under a sort it plots its cells in the order shown.
use crate::chart_place::{Grip, Place};
use crate::grid_view::GridView;
use crate::host::DocumentHost;
use egui::{
    pos2, vec2, Align2, Color32, FontId, Id, PointerButton, Pos2, Rect, Sense, Shape, Stroke, Ui,
};
use std::sync::Arc;
use vg_core::{Chart, ChartAnchor, JobHandle, Notifier, ShownRows};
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
    /// The chart's id in the document.
    index: usize,
    chart: Arc<Chart>,
    /// Where it is on the grid's rows.
    place: Place,
    data: Option<Arc<ChartData>>,
    job: Option<JobHandle<ChartData>>,
    /// Layout for (width, height) in whole pixels.
    scene: Option<((u32, u32), Arc<Scene>)>,
}

/// What the user did to a chart, named by its id.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChartAction {
    /// Moved or resized.
    Anchor(usize, ChartAnchor),
    Edit(usize),
    Delete(usize),
}

/// A chart being dragged.
struct Drag {
    /// Position in the active sheet's list.
    item: usize,
    grip: Grip,
    /// Where the pointer went down, and where the chart was then (scrolling moves it).
    from: Pos2,
    rect: Rect,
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
    drag: Option<Drag>,
    /// The rows the active sheet's filter leaves, as of `views_gen`.
    rows: Option<ShownRows>,
    views_gen: Option<u64>,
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

    /// The selected chart's id in the document.
    pub fn selected_index(&self) -> Option<usize> {
        self.selected
            .and_then(|i| self.items.get(i))
            .map(|it| it.index)
    }

    pub fn deselect(&mut self) {
        self.selected = None;
        self.drag = None;
    }

    /// Whether a chart is being moved or resized.
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Stops a move or resize; the chart stays where it was.
    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    /// Rows and columns the charts reach (one past their bottom-right cells), for scrolling.
    pub fn extent(&self) -> (u64, vg_core::Col) {
        self.items.iter().fold((0, 0), |(r, c), it| {
            let (tr, tc) = it.place.extent();
            (r.max(tr), c.max(tc))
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
            let charts = host.charts();
            if !charts.is_empty() {
                self.views_gen = Some(host.views_generation());
                self.rows = Some(host.shown_rows());
            }
            let selected = self.selected.and_then(|i| old.get(i)).map(|it| it.index);
            self.drag = None;
            for (index, chart) in charts {
                let place = self.place(&chart.anchor);
                // A chart that was only moved keeps its data and layout (no flicker).
                let same = |o: &Item| {
                    let mut c = (*o.chart).clone();
                    c.anchor = chart.anchor;
                    c == chart
                };
                let mut item = match old.iter().position(same).map(|p| old.remove(p)) {
                    Some(it) => it,
                    None => Item {
                        index,
                        chart: Arc::new(chart.clone()),
                        place,
                        data: None,
                        job: None,
                        // An edited chart shows its old picture until its data is read again.
                        scene: old
                            .iter_mut()
                            .find(|o| o.index == index)
                            .and_then(|o| o.scene.take()),
                    },
                };
                item.index = index;
                item.place = place;
                item.chart = Arc::new(chart);
                self.items.push(item);
            }
            for o in old {
                if let Some(j) = o.job {
                    j.cancel();
                }
            }
            self.selected = selected.and_then(|n| self.items.iter().position(|i| i.index == n));
        }
        if self.items.is_empty() {
            return;
        }
        let vg = host.views_generation();
        if self.views_gen != Some(vg) {
            self.views_gen = Some(vg);
            self.rows = Some(host.shown_rows());
            self.drag = None;
            for i in 0..self.items.len() {
                self.items[i].place = self.place(&self.items[i].chart.anchor);
            }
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

    fn place(&self, a: &ChartAnchor) -> Place {
        match &self.rows {
            Some(r) => Place::of(a, r),
            None => Place::of(a, &ShownRows::new(None, 0)),
        }
    }

    /// Screen rect of `chart` on a grid drawn at `grid_rect`, while nothing is filtered.
    pub fn chart_rect(chart: &Chart, vp: &Viewport, m: &GridMetrics, grid_rect: Rect) -> Rect {
        Place::of(&chart.anchor, &ShownRows::new(None, 0)).rect(vp, m, grid_rect)
    }

    /// Screen rects of the charts painted last frame, by their id.
    pub fn shown_rects(&self) -> Vec<(usize, Rect)> {
        self.shown
            .iter()
            .filter_map(|(k, r)| Some((self.items.get(*k)?.index, *r)))
            .collect()
    }

    /// Paints the charts in view over the grid and handles the mouse on them. Call after the
    /// grid has been shown this frame. `can_edit`: whether charts can be moved.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        grid: &GridView,
        can_edit: bool,
        dark: bool,
    ) -> Option<ChartAction> {
        self.shown.clear();
        if self.items.is_empty() {
            return None;
        }
        let gr = grid.grid_rect;
        let m = &grid.metrics;
        let data_area = Rect::from_min_max(gr.min + vec2(m.gutter_w, m.header_h), gr.max);
        let mut action = self.finish_drag(ui, grid);
        let pressed = ui.input(|i| {
            i.pointer
                .any_pressed()
                .then(|| i.pointer.interact_pos())
                .flatten()
        });
        let mut hit = None;
        for k in 0..self.items.len() {
            let mut rect = self.items[k].place.rect(&grid.vp, m, gr);
            // Every row under it is hidden.
            if rect.height() < 1.0 {
                continue;
            }
            let moving = self.drag.as_ref().filter(|d| d.item == k);
            let resizing = moving.is_some_and(|d| !d.grip.is_move());
            if let (Some(to), false) = (self.dragged_to(ui, grid, k), resizing) {
                rect = self.place(&to).rect(&grid.vp, m, gr);
            }
            let vis = rect.intersect(data_area);
            if !vis.is_positive() {
                continue;
            }
            self.shown.push((k, rect));
            let resp = ui.interact(
                vis,
                Id::new(("vg-chart", self.items[k].index)),
                Sense::click_and_drag(),
            );
            let index = self.items[k].index;
            if resp.clicked() || resp.secondary_clicked() || resp.drag_started() {
                hit = Some(k);
            }
            if resp.double_clicked() && can_edit {
                action = Some(ChartAction::Edit(index));
            }
            if resp.drag_started_by(PointerButton::Primary) && can_edit {
                self.start_drag(ui, k, Grip::MOVE, rect);
            }
            if can_edit {
                resp.context_menu(|ui| {
                    if ui.button("Edit Chart…").clicked() {
                        action = Some(ChartAction::Edit(index));
                        ui.close_menu();
                    }
                    if ui.button("Delete Chart").clicked() {
                        action = Some(ChartAction::Delete(index));
                        ui.close_menu();
                    }
                });
            }
            let size = (rect.width().round() as u32, rect.height().round() as u32);
            let it = &mut self.items[k];
            let painter = ui.painter_at(vis);
            if let Some(d) = &it.data {
                if it.scene.as_ref().is_none_or(|s| s.0 != size) {
                    let s = layout_chart(&it.chart, d, size.0 as f32, size.1 as f32);
                    it.scene = Some((size, Arc::new(s)));
                }
            }
            match &it.scene {
                Some((at, s)) if *at == size => paint_scene(&painter, s, rect.min, dark),
                _ => {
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
                self.show_selection(ui, grid, k, rect, data_area, can_edit);
            }
        }
        match (hit, pressed) {
            (Some(k), _) => {
                self.selected = Some(k);
                // Its keys (Delete, Esc) are read while the grid has the focus.
                ui.memory_mut(|m| m.request_focus(GridView::id()));
            }
            (None, Some(p)) if self.drag.is_none() => {
                // A press beside every chart; the handles reach a little past the selected one.
                let near = |(k, r): &(usize, Rect)| {
                    let grow = if self.selected == Some(*k) {
                        HANDLE
                    } else {
                        0.0
                    };
                    r.expand(grow).contains(p)
                };
                let here = ui.ctx().layer_id_at(p).is_none_or(|l| l == ui.layer_id());
                if here && data_area.contains(p) && !self.shown.iter().any(near) {
                    self.selected = None
                }
            }
            _ => {}
        }
        action
    }

    /// The selected chart's border and handles, and the outline of one being resized.
    fn show_selection(
        &mut self,
        ui: &mut Ui,
        grid: &GridView,
        k: usize,
        rect: Rect,
        area: Rect,
        can_edit: bool,
    ) {
        let sel = ui.visuals().selection.stroke.color;
        let p = ui.painter_at(area);
        let border = |r: Rect| {
            p.rect_stroke(r, 0.0, Stroke::new(2.0_f32, sel), egui::StrokeKind::Inside);
        };
        border(rect);
        for (i, (grip, at)) in Grip::handles(rect).into_iter().enumerate() {
            p.rect_filled(Rect::from_center_size(at, vec2(7.0, 7.0)), 1.0, sel);
            let zone = Rect::from_center_size(at, vec2(HANDLE, HANDLE) * 2.0).intersect(area);
            if !can_edit || !zone.is_positive() {
                continue;
            }
            let r = ui
                .interact(
                    zone,
                    Id::new(("vg-chart-handle", i)),
                    Sense::click_and_drag(),
                )
                .on_hover_and_drag_cursor(grip.cursor());
            if r.drag_started_by(PointerButton::Primary) {
                self.start_drag(ui, k, grip, rect);
            }
        }
        if self.drag.as_ref().is_some_and(|d| !d.grip.is_move()) {
            if let Some(to) = self.dragged_to(ui, grid, k) {
                border(
                    self.place(&to)
                        .rect(&grid.vp, &grid.metrics, grid.grid_rect),
                );
            }
        }
    }

    fn start_drag(&mut self, ui: &Ui, item: usize, grip: Grip, rect: Rect) {
        self.selected = Some(item);
        self.drag = ui
            .input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()))
            .map(|from| Drag {
                item,
                grip,
                from,
                rect,
            });
    }

    /// The anchor chart `k` would get if it were let go now.
    fn dragged_to(&self, ui: &Ui, grid: &GridView, k: usize) -> Option<ChartAnchor> {
        let d = self.drag.as_ref().filter(|d| d.item == k)?;
        let rows = self.rows.as_ref()?;
        let pointer = ui.input(|i| i.pointer.latest_pos())?;
        let place = &self.items.get(k)?.place;
        // Wheel scrolling during the drag moved the sheet under the pointer.
        let now = place.rect(&grid.vp, &grid.metrics, grid.grid_rect);
        let by = (pointer - d.from) - (now.min - d.rect.min);
        Some(place.dragged(d.grip, by, &grid.metrics, rows))
    }

    /// Ends the drag when the button was released.
    fn finish_drag(&mut self, ui: &Ui, grid: &GridView) -> Option<ChartAction> {
        let k = self.drag.as_ref()?.item;
        if ui.input(|i| i.pointer.primary_down()) {
            return None;
        }
        let to = self.dragged_to(ui, grid, k);
        self.drag = None;
        let to = to.filter(|a| self.items.get(k).is_some_and(|i| *a != i.chart.anchor))?;
        // Drawn there from this frame on; the next one reads what the document says.
        let place = self.place(&to);
        self.charts_gen = None;
        let it = self.items.get_mut(k)?;
        it.place = place;
        Some(ChartAction::Anchor(it.index, to))
    }
}

/// How far from its centre a resize handle can be grabbed, in pixels.
const HANDLE: f32 = 6.0;

fn ink(i: Ink, dark: bool) -> Color32 {
    match (i, dark) {
        (Ink::Series(k), _) => series_color(k),
        (Ink::Rgb([r, g, b]), _) => Color32::from_rgb(r, g, b),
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
            Prim::VText {
                at,
                text,
                size,
                ink: i,
            } => {
                let color = ink(*i, dark);
                let g = p.layout_no_wrap(text.clone(), FontId::proportional(*size), color);
                // Turned a quarter to the left about its top-left corner, centred on `at`.
                let corner = pt(*at) + vec2(-g.size().y, g.size().x) / 2.0;
                p.add(
                    egui::epaint::TextShape::new(corner, g, color)
                        .with_angle(-std::f32::consts::FRAC_PI_2),
                );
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
