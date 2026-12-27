//! The Edit Chart window: type, stacking, titles, legend and the ranges of the series. Its
//! fields are texts until Apply, which makes one undo step of all of them
//! (`DocumentHost::set_chart`).
use egui::{ComboBox, TextEdit, Ui};
use vg_core::{
    quote_sheet, Chart, ChartGrouping, ChartKind, ChartRef, ChartSeries, ChartSource, LegendPos,
    Value,
};

/// What the window asked for this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum ChartOutcome {
    None,
    Apply(Box<Chart>),
    Close,
}

/// The texts of one series.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeriesDraft {
    pub name: String,
    pub cat: String,
    pub val: String,
    /// Its position in the chart being edited; `None` for one added here.
    from: Option<usize>,
}

/// The window's state.
#[derive(Clone, Debug)]
pub struct ChartPanel {
    /// The chart's id in the document.
    pub index: usize,
    /// Name of the sheet a range without one is on.
    pub sheet: String,
    /// The chart as it is in the document.
    base: Chart,
    /// The type picked; `None` keeps a combination chart (or a type that is not drawn).
    pub kind: Option<ChartKind>,
    pub grouping: ChartGrouping,
    pub title: String,
    pub cat_title: String,
    pub val_title: String,
    pub val2_title: String,
    pub legend: Option<LegendPos>,
    pub series: Vec<SeriesDraft>,
    /// Why the last Apply was refused.
    pub error: Option<String>,
}

pub const KINDS: [(ChartKind, &str); 6] = [
    (ChartKind::Column, "Column"),
    (ChartKind::Bar, "Bar"),
    (ChartKind::Line, "Line"),
    (ChartKind::Area, "Area"),
    (ChartKind::Pie, "Pie"),
    (ChartKind::Scatter, "Scatter"),
];

/// How a source is shown in its field: `=` and the reference, or the text itself.
fn show(s: &Option<ChartSource>) -> String {
    let Some(s) = s else { return String::new() };
    if let Some(f) = &s.formula {
        return format!("={f}");
    }
    let one = |v: &Value| match v {
        Value::Text(t) => t.to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    match &s.cache[..] {
        [v] => one(v),
        many => {
            let mut t: Vec<String> = many.iter().take(6).map(one).collect();
            if many.len() > 6 {
                t.push("…".into());
            }
            format!("{{{}}}", t.join(","))
        }
    }
}

/// The source a field describes. A text left as it was keeps `old` (also one that cannot be
/// typed: several areas, a name, values written into the chart). `text_ok`: anything that is not
/// a reference is a text (titles and names).
fn read(
    text: &str,
    old: &Option<ChartSource>,
    sheet: &str,
    text_ok: bool,
    what: &str,
) -> Result<Option<ChartSource>, String> {
    if *text == show(old) {
        return Ok(old.clone());
    }
    let t = text.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let formula = t.strip_prefix('=');
    if let (None, true) = (formula, text_ok) {
        return Ok(Some(ChartSource::text(t)));
    }
    let f = formula.unwrap_or(t).trim();
    let r = ChartRef::parse(f)
        .or_else(|| ChartRef::parse(&format!("{}!{f}", quote_sheet(sheet))))
        .ok_or_else(|| {
            format!(
                "{what}: \"{t}\" is not a range such as ={}!$B$2:$B$9",
                quote_sheet(sheet)
            )
        })?;
    Ok(Some(ChartSource::of(r)))
}

impl ChartPanel {
    pub fn new(index: usize, chart: Chart, sheet: String) -> ChartPanel {
        let single = chart.more.is_empty() && chart.kind != ChartKind::Other;
        ChartPanel {
            index,
            sheet,
            kind: single.then_some(chart.kind),
            grouping: chart.grouping,
            title: show(&chart.title),
            cat_title: show(&chart.cat_title),
            val_title: show(&chart.val_title),
            val2_title: show(&chart.val2_title),
            legend: chart.legend.then_some(chart.legend_pos),
            series: chart
                .series
                .iter()
                .enumerate()
                .map(|(i, s)| SeriesDraft {
                    name: show(&s.name),
                    cat: show(&s.cat),
                    val: show(&s.val),
                    from: Some(i),
                })
                .collect(),
            base: chart,
            error: None,
        }
    }

    /// Follows the document: the chart was moved (the texts stay), or changed by an undo or
    /// another edit (they are read again).
    pub fn follow(&mut self, now: &Chart) {
        self.base.anchor = now.anchor;
        if self.base != *now {
            *self = ChartPanel::new(self.index, now.clone(), std::mem::take(&mut self.sheet));
        }
    }

    /// The chart the fields describe.
    pub fn chart(&self) -> Result<Chart, String> {
        let mut c = self.base.clone();
        let src = |t: &str, old: &Option<ChartSource>, text_ok: bool, what: &str| {
            read(t, old, &self.sheet, text_ok, what)
        };
        // Series first: a type change then treats the ones added like the others.
        for (i, s) in c.series.iter_mut().enumerate() {
            if let Some(d) = self.series.iter().find(|d| d.from == Some(i)) {
                let n = format!("Series {}", i + 1);
                s.name = src(&d.name, &s.name, true, &n)?;
                s.cat = src(&d.cat, &s.cat, false, &n)?;
                s.val = src(&d.val, &s.val, false, &n)?;
            }
        }
        for i in (0..c.series.len()).rev() {
            if !self.series.iter().any(|d| d.from == Some(i)) {
                c.remove_series(i);
            }
        }
        for d in self.series.iter().filter(|d| d.from.is_none()) {
            c.add_series(ChartSeries {
                name: src(&d.name, &None, true, "New series")?,
                cat: src(&d.cat, &None, false, "New series")?,
                val: src(&d.val, &None, false, "New series")?,
                ..ChartSeries::default()
            });
        }
        if c.series.is_empty() {
            return Err("A chart needs at least one series".into());
        }
        if c.series.iter().any(|s| s.val.is_none()) {
            return Err("Every series needs a range of values".into());
        }
        c.title = src(&self.title, &self.base.title, true, "Title")?;
        if let Some(k) = self.kind {
            if k != c.kind || self.grouping != c.grouping || !c.more.is_empty() {
                c.set_type(k, self.grouping);
            }
        }
        if c.kind != ChartKind::Pie {
            let b = &self.base;
            c.cat_title = src(&self.cat_title, &b.cat_title, true, "Axis title")?;
            c.val_title = src(&self.val_title, &b.val_title, true, "Axis title")?;
            if c.has_secondary() {
                c.val2_title = src(&self.val2_title, &b.val2_title, true, "Axis title")?;
            }
        }
        c.legend = self.legend.is_some();
        if let Some(p) = self.legend {
            c.legend_pos = p;
        }
        Ok(c)
    }

    pub fn ui(&mut self, ui: &mut Ui) -> ChartOutcome {
        let mut out = ChartOutcome::None;
        egui::Grid::new("chart-fields")
            .num_columns(2)
            .show(ui, |ui| self.fields(ui));
        ui.separator();
        self.series_ui(ui);
        ui.separator();
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        ui.horizontal(|ui| {
            if ui.button("Apply").clicked() {
                match self.chart() {
                    Ok(c) => {
                        self.error = None;
                        out = ChartOutcome::Apply(Box::new(c));
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            if ui.button("Close").clicked() {
                out = ChartOutcome::Close;
            }
        });
        out
    }

    fn fields(&mut self, ui: &mut Ui) {
        ui.label("Chart type");
        let own = if self.base.kind == ChartKind::Other {
            "As in the file"
        } else {
            "Combination"
        };
        let label =
            |k: Option<ChartKind>| KINDS.iter().find(|x| Some(x.0) == k).map_or(own, |x| x.1);
        ComboBox::from_id_salt("chart-kind")
            .selected_text(label(self.kind))
            .show_ui(ui, |ui| {
                if !self.base.more.is_empty() || self.base.kind == ChartKind::Other {
                    ui.selectable_value(&mut self.kind, None, own);
                }
                for (k, text) in KINDS {
                    ui.selectable_value(&mut self.kind, Some(k), text);
                }
            });
        ui.end_row();
        let stacks = matches!(
            self.kind,
            Some(ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area)
        );
        if stacks {
            ui.label("Stacking");
            let bars = matches!(self.kind, Some(ChartKind::Column | ChartKind::Bar));
            let plain = if bars { "Side by side" } else { "Not stacked" };
            let names = [
                (ChartGrouping::Standard, plain),
                (ChartGrouping::Stacked, "Stacked"),
                (ChartGrouping::PercentStacked, "100% stacked"),
            ];
            let now = names.iter().find(|n| n.0 == self.grouping);
            ComboBox::from_id_salt("chart-grouping")
                .selected_text(now.map_or("", |n| n.1))
                .show_ui(ui, |ui| {
                    for (g, text) in names {
                        ui.selectable_value(&mut self.grouping, g, text);
                    }
                });
            ui.end_row();
        }
        let field = |ui: &mut Ui, label: &str, text: &mut String| {
            let l = ui.label(label);
            ui.add(TextEdit::singleline(text).desired_width(260.0))
                .labelled_by(l.id);
            ui.end_row();
        };
        field(ui, "Chart title", &mut self.title);
        if self.kind != Some(ChartKind::Pie) {
            let (cat, val) = match self.kind {
                Some(ChartKind::Scatter) => ("X axis title", "Y axis title"),
                _ => ("Category axis title", "Value axis title"),
            };
            field(ui, cat, &mut self.cat_title);
            field(ui, val, &mut self.val_title);
            if self.kind.is_none() && self.base.has_secondary() {
                field(ui, "Secondary axis title", &mut self.val2_title);
            }
        }
        ui.label("Legend");
        let sides = [
            (None, "None"),
            (Some(LegendPos::Right), "Right"),
            (Some(LegendPos::Left), "Left"),
            (Some(LegendPos::Top), "Top"),
            (Some(LegendPos::Bottom), "Bottom"),
        ];
        let now = sides.iter().find(|s| s.0 == self.legend);
        ComboBox::from_id_salt("chart-legend")
            .selected_text(now.map_or("", |s| s.1))
            .show_ui(ui, |ui| {
                for (p, text) in sides {
                    ui.selectable_value(&mut self.legend, p, text);
                }
            });
        ui.end_row();
    }

    fn series_ui(&mut self, ui: &mut Ui) {
        let xy = self.kind == Some(ChartKind::Scatter) || self.kind.is_none() && self.base.is_xy();
        let mut remove = None;
        egui::ScrollArea::vertical()
            .id_salt("chart-series")
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("chart-series-grid")
                    .num_columns(4)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.label(if xy { "X values" } else { "Categories" });
                        ui.label(if xy { "Y values" } else { "Values" });
                        ui.end_row();
                        let one = self.series.len() == 1;
                        for (i, s) in self.series.iter_mut().enumerate() {
                            for (what, text) in [
                                ("name", &mut s.name),
                                ("categories", &mut s.cat),
                                ("values", &mut s.val),
                            ] {
                                let r = ui.add_sized([130.0, 20.0], TextEdit::singleline(text));
                                r.widget_info(|| {
                                    let label = format!("Series {} {what}", i + 1);
                                    let mut w = egui::WidgetInfo::labeled(
                                        egui::WidgetType::TextEdit,
                                        true,
                                        label,
                                    );
                                    w.current_text_value = Some(text.clone());
                                    w
                                });
                            }
                            if ui.add_enabled(!one, egui::Button::new("Remove")).clicked() {
                                remove = Some(i);
                            }
                            ui.end_row();
                        }
                    });
            });
        if let Some(i) = remove {
            self.series.remove(i);
        }
        // What a series of a type that is not drawn looks like is not known.
        let known = self.kind.is_some() || self.base.kind != ChartKind::Other;
        if ui
            .add_enabled(known, egui::Button::new("Add series"))
            .clicked()
        {
            let cat = self.series.last().map(|s| s.cat.clone());
            self.series.push(SeriesDraft {
                cat: cat.unwrap_or_default(),
                ..SeriesDraft::default()
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vg_core::{CellRange, ChartAnchor, ChartGroup};

    fn chart() -> Chart {
        let r = CellRange {
            r0: 0,
            c0: 0,
            r1: 9,
            c1: 2,
        };
        Chart::from_range(
            ChartKind::Column,
            "My data",
            r,
            true,
            true,
            ChartAnchor::cells(0, 5, 10, 5),
        )
    }

    #[test]
    fn untouched_fields_change_nothing() {
        let mut c = chart();
        c.title = Some(ChartSource::text(" spaced "));
        // A source nobody could type: kept.
        c.series[1].val = Some(ChartSource {
            formula: Some("(A!$A$1,A!$A$3)".into()),
            range: None,
            cache: vec![Value::Number(1.0), Value::Number(2.0)].into(),
            edited: false,
        });
        c.series[0].cat = Some(ChartSource {
            formula: None,
            range: None,
            cache: (0..9).map(|i| Value::Number(i.into())).collect(),
            edited: false,
        });
        let p = ChartPanel::new(3, c.clone(), "My data".into());
        assert_eq!(p.series[1].val, "=(A!$A$1,A!$A$3)");
        assert_eq!(p.series[0].cat, "{0,1,2,3,4,5,…}");
        assert_eq!(p.chart().unwrap(), c);
    }

    #[test]
    fn fields_become_references_or_text() {
        let mut p = ChartPanel::new(0, chart(), "My data".into());
        p.title = "Sales 2024".into();
        p.val_title = "=B1".into();
        p.series[0].val = "c2:c5".into();
        p.series[1].name = "Plan".into();
        p.series[1].cat = String::new();
        p.legend = Some(LegendPos::Top);
        let c = p.chart().unwrap();
        assert_eq!(c.title, Some(ChartSource::text("Sales 2024")));
        let f = |s: &Option<ChartSource>| s.as_ref().unwrap().formula.clone().unwrap();
        assert_eq!(f(&c.val_title), "'My data'!$B$1");
        assert_eq!(f(&c.series[0].val), "'My data'!$C$2:$C$5");
        assert_eq!(c.series[1].name, Some(ChartSource::text("Plan")));
        assert!(c.series[1].cat.is_none());
        assert_eq!((c.legend, c.legend_pos), (true, LegendPos::Top));
        p.series[0].val = "nonsense".into();
        assert!(p.chart().unwrap_err().contains("nonsense"));
        p.series[0].val = String::new();
        assert!(p.chart().is_err());
        p.series.clear();
        assert!(p.chart().is_err());
    }

    #[test]
    fn series_come_and_go_and_types_change() {
        let mut c = chart();
        c.more = vec![ChartGroup {
            kind: ChartKind::Line,
            grouping: ChartGrouping::Standard,
            secondary: true,
        }];
        c.series[1].group = 1;
        c.val2_title = Some(ChartSource::text("right"));
        let mut p = ChartPanel::new(0, c, "S".into());
        assert_eq!(p.kind, None);
        p.series.push(SeriesDraft {
            val: "=S!A1:A9".into(),
            ..SeriesDraft::default()
        });
        let c = p.chart().unwrap();
        assert_eq!((c.series.len(), c.more.len()), (3, 1));
        assert_eq!(c.val2_title, Some(ChartSource::text("right")));
        p.series.remove(1);
        let c = p.chart().unwrap();
        assert_eq!((c.series.len(), c.more.len()), (2, 0));
        p.kind = Some(ChartKind::Pie);
        p.cat_title = "gone with the axes".into();
        let c = p.chart().unwrap();
        assert_eq!(c.kind, ChartKind::Pie);
        assert!(c.cat_title.is_none());
    }

    #[test]
    fn follows_the_document() {
        let mut p = ChartPanel::new(0, chart(), "S".into());
        p.title = "typed".into();
        let mut c = chart();
        c.anchor = ChartAnchor::cells(9, 9, 9, 9);
        p.follow(&c);
        assert_eq!(p.title, "typed", "only moved");
        assert_eq!(p.chart().unwrap().anchor, c.anchor);
        c.title = Some(ChartSource::text("undone"));
        p.follow(&c);
        assert_eq!(p.title, "undone");
    }
}
