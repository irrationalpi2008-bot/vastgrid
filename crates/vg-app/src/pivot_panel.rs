//! Insert > PivotTable: the field list. Each field of the source goes to the rows, the columns
//! or the report filters (or nowhere), and can be summarised as values: by which function, shown
//! how ("show values as") and in which number format. Row and column fields have a subtotal, a
//! sort order and, for dates and numbers, a grouping. Apply computes the pivot on a background
//! thread and writes it; the panel stays open so the layout can be changed and applied again.
//! Report filters list the items the last computation found, to be ticked or unticked.
use egui::{ComboBox, Ui};
use std::collections::HashMap;
use vg_core::{
    PivotAgg, PivotBase, PivotDateUnit, PivotFieldOptions, PivotFilter, PivotForm, PivotGroupBy,
    PivotShow, PivotSort, PivotSpec, PivotValue,
};

use crate::host::PivotDraft;

/// Where a field is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    None,
    Rows,
    Columns,
    Filters,
}

impl Area {
    const ALL: [Area; 4] = [Area::None, Area::Rows, Area::Columns, Area::Filters];

    fn label(self) -> &'static str {
        match self {
            Area::None => "—",
            Area::Rows => "Rows",
            Area::Columns => "Columns",
            Area::Filters => "Filters",
        }
    }
}

/// What the panel asked for this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum PivotOutcome {
    None,
    /// Compute and write this layout.
    Apply(PivotSpec),
    /// Stop the computation that is running.
    Stop,
    Close,
}

/// The field list's state.
#[derive(Clone, Debug)]
pub struct PivotPanel {
    pub draft: PivotDraft,
    /// The layout being edited.
    pub spec: PivotSpec,
    /// A new pivot goes on a new sheet (else at `at` of the active sheet).
    pub new_sheet: bool,
    /// The active cell when the panel opened (`A1` text for the destination label).
    pub at_text: String,
    /// Items of the fields, as last computed (for the filters).
    pub items: HashMap<u32, Vec<String>>,
    /// The bin width being typed for a field.
    bin_text: HashMap<u32, String>,
    /// A computation is running: its progress.
    pub running: Option<f32>,
    /// The last error.
    pub error: Option<String>,
}

impl PivotPanel {
    pub fn new(draft: PivotDraft, at_text: String) -> Self {
        PivotPanel {
            spec: draft.spec.clone(),
            draft,
            new_sheet: true,
            at_text,
            items: HashMap::new(),
            bin_text: HashMap::new(),
            running: None,
            error: None,
        }
    }

    fn name(&self, f: u32) -> String {
        match self.spec.field_name(f, &self.draft.fields) {
            n if !n.trim().is_empty() => n.to_string(),
            _ => format!("Column {}", vg_core::col_name(f)),
        }
    }

    /// Number of columns of the source.
    fn width(&self) -> u32 {
        self.draft.fields.len() as u32
    }

    /// The fields that can be placed: the source's columns and those made by grouping dates.
    fn placeable(&self) -> Vec<u32> {
        let made = self.spec.groups.iter().map(|g| g.id);
        (0..self.width())
            .chain(made.filter(|&id| id >= self.width()))
            .collect()
    }

    /// The area of field `f`.
    pub fn area(&self, f: u32) -> Area {
        if self.spec.rows.contains(&f) {
            Area::Rows
        } else if self.spec.cols.contains(&f) {
            Area::Columns
        } else if self.spec.filters.iter().any(|x| x.field == f) {
            Area::Filters
        } else {
            Area::None
        }
    }

    /// Moves field `f` to `area` (at the end of it). A field new to the rows or columns gets a
    /// subtotal, like in Excel (except in tabular form, whose lines it would double).
    pub fn set_area(&mut self, f: u32, area: Area) {
        let was = self.area(f);
        if was == area {
            return;
        }
        self.spec.remove_from_axes(f);
        match area {
            Area::None => {}
            Area::Rows => self.spec.rows.push(f),
            Area::Columns => self.spec.cols.push(f),
            Area::Filters => self.spec.filters.push(PivotFilter {
                field: f,
                hidden: Vec::new(),
            }),
        }
        let on_axis = |a| matches!(a, Area::Rows | Area::Columns);
        if on_axis(area) && !on_axis(was) {
            self.spec.set_option(PivotFieldOptions {
                field: f,
                subtotal: self.spec.form != PivotForm::Tabular,
                sort: PivotSort::Ascending,
            });
        }
    }

    /// Adds field `f` as a value (Sum), or removes its value entries.
    pub fn set_value(&mut self, f: u32, on: bool) {
        if on {
            if !self.spec.values.iter().any(|v| v.field == f) {
                self.spec.values.push(PivotValue::new(f, PivotAgg::Sum));
            }
        } else {
            while let Some(i) = self.spec.values.iter().position(|v| v.field == f) {
                self.spec.remove_value(i);
            }
        }
    }

    /// Remembers the items of the last computation.
    pub fn learn_items(&mut self, layout: &vg_core::PivotLayout) {
        for it in &layout.items {
            self.items
                .insert(it.field, it.items.iter().map(vg_core::item_text).collect());
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) -> PivotOutcome {
        let mut out = PivotOutcome::None;
        ui.label(format!("Source: {}", self.draft.source_text));
        if self.draft.existing.is_none() {
            ui.horizontal(|ui| {
                ui.label("Put it on");
                ui.radio_value(&mut self.new_sheet, true, "a new sheet");
                ui.radio_value(
                    &mut self.new_sheet,
                    false,
                    format!("this sheet at {}", self.at_text),
                );
            });
        }
        ui.separator();
        ui.label("Fields");
        egui::ScrollArea::vertical()
            .id_salt("pivot-fields")
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("pivot-field-grid")
                    .num_columns(3)
                    .striped(true)
                    .show(ui, |ui| {
                        for f in self.placeable() {
                            ui.label(self.name(f));
                            let mut area = self.area(f);
                            ComboBox::from_id_salt(("pivot-area", f))
                                .selected_text(area.label())
                                .show_ui(ui, |ui| {
                                    for a in Area::ALL {
                                        ui.selectable_value(&mut area, a, a.label());
                                    }
                                });
                            self.set_area(f, area);
                            let mut v = self.spec.values.iter().any(|x| x.field == f);
                            if f < self.width() && ui.checkbox(&mut v, "Value").changed() {
                                self.set_value(f, v);
                            }
                            ui.end_row();
                        }
                    });
            });
        ui.separator();
        // The settings of a wide layout scroll; the buttons below stay in view.
        egui::ScrollArea::vertical()
            .id_salt("pivot-settings")
            .max_height(300.0)
            .show(ui, |ui| {
                self.layout_ui(ui);
                self.order_ui(ui, "Rows", Area::Rows);
                self.order_ui(ui, "Columns", Area::Columns);
                self.values_ui(ui);
                self.filters_ui(ui);
            });
        ui.separator();
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        ui.horizontal(|ui| match self.running {
            Some(p) => {
                ui.add(
                    egui::ProgressBar::new(p)
                        .show_percentage()
                        .desired_width(160.0),
                );
                if ui.button("Stop").clicked() {
                    out = PivotOutcome::Stop;
                }
            }
            None => {
                let label = if self.draft.existing.is_some() {
                    "Apply"
                } else {
                    "Create"
                };
                if ui
                    .add_enabled(!self.spec.is_empty(), egui::Button::new(label))
                    .clicked()
                {
                    out = PivotOutcome::Apply(self.spec.clone());
                }
                if ui.button("Close").clicked() {
                    out = PivotOutcome::Close;
                }
            }
        });
        out
    }

    /// The report layout: its form, where subtotals go and which grand totals show.
    fn layout_ui(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("Layout");
            ComboBox::from_id_salt("pivot-form")
                .selected_text(self.spec.form.label())
                .show_ui(ui, |ui| {
                    for f in PivotForm::ALL {
                        ui.selectable_value(&mut self.spec.form, f, f.label());
                    }
                });
            ui.add_enabled(
                self.spec.form != PivotForm::Tabular,
                egui::Checkbox::new(&mut self.spec.subtotals_below, "Subtotals below"),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Grand totals");
            let mut rows = !self.spec.hide_row_totals;
            let mut cols = !self.spec.hide_col_totals;
            ui.checkbox(&mut rows, "for rows");
            ui.checkbox(&mut cols, "for columns");
            self.spec.hide_row_totals = !rows;
            self.spec.hide_col_totals = !cols;
        });
    }

    /// Subtotal, sort order and grouping of field `f` of the rows or columns.
    fn field_ui(&mut self, ui: &mut Ui, f: u32) {
        let mut o = self.spec.option(f);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.checkbox(&mut o.subtotal, "Subtotal");
            let captions = self.spec.captions(&self.draft.fields);
            let text = match &o.sort {
                PivotSort::Ascending => "A to Z".to_string(),
                PivotSort::Descending => "Z to A".to_string(),
                PivotSort::Manual(_) => "Manual".to_string(),
                PivotSort::Value { value, descending } => {
                    value_sort_text(captions.get(*value).map_or("", String::as_str), *descending)
                }
            };
            ComboBox::from_id_salt(("pivot-sort", f))
                .selected_text(text)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.sort, PivotSort::Ascending, "A to Z");
                    ui.selectable_value(&mut o.sort, PivotSort::Descending, "Z to A");
                    for (value, c) in captions.iter().enumerate() {
                        for descending in [true, false] {
                            ui.selectable_value(
                                &mut o.sort,
                                PivotSort::Value { value, descending },
                                value_sort_text(c, descending),
                            );
                        }
                    }
                });
        });
        self.spec.set_option(o);
        if f < self.width() {
            self.group_ui(ui, f);
        }
    }

    /// The grouping of source column `f`: date units, or bins of numbers.
    fn group_ui(&mut self, ui: &mut Ui, f: u32) {
        let units: Vec<PivotDateUnit> = self
            .spec
            .groups
            .iter()
            .filter(|g| g.field == f)
            .filter_map(|g| match g.by {
                PivotGroupBy::Date(u) => Some(u),
                PivotGroupBy::Number(_) => None,
            })
            .collect();
        let bin = match self.spec.group(f).map(|g| g.by) {
            Some(PivotGroupBy::Number(w)) => Some(w),
            _ => None,
        };
        // Limits of a file's grouping are kept while its units or bins change.
        let (start, end) = self
            .spec
            .group(f)
            .map_or((None, None), |g| (g.start, g.end));
        let text = match bin {
            Some(w) => format!("Group by {w}"),
            None if units.is_empty() => "Group…".to_string(),
            None => {
                let names: Vec<&str> = units.iter().rev().map(|u| u.label()).collect();
                format!("Group by {}", names.join(", "))
            }
        };
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.menu_button(text, |ui| {
                ui.label("Dates");
                for u in PivotDateUnit::ALL.into_iter().rev() {
                    let mut on = units.contains(&u);
                    if ui.checkbox(&mut on, u.label()).changed() {
                        self.toggle_unit(f, u, on);
                    }
                }
                ui.separator();
                ui.label("Numbers");
                ui.horizontal(|ui| {
                    let t = self
                        .bin_text
                        .entry(f)
                        .or_insert_with(|| bin.unwrap_or(10.0).to_string());
                    ui.label("By");
                    ui.add(egui::TextEdit::singleline(t).desired_width(60.0));
                    let w = t.trim().parse::<f64>().ok();
                    let w = w.filter(|w| w.is_finite() && *w > 0.0);
                    if ui
                        .add_enabled(w.is_some(), egui::Button::new("Group"))
                        .clicked()
                    {
                        let keep = if bin.is_some() {
                            (start, end)
                        } else {
                            (None, None)
                        };
                        let width = self.width();
                        if let Some(w) = w {
                            self.spec.group_numbers(f, w, keep.0, keep.1, width);
                        }
                        self.items.clear();
                        ui.close_menu();
                    }
                });
                ui.separator();
                if ui.button("Ungroup").clicked() {
                    self.spec.ungroup(f, self.draft.fields.len() as u32);
                    self.items.clear();
                    ui.close_menu();
                }
            });
        });
    }

    /// Adds or removes a unit the dates of column `f` are grouped by.
    pub fn toggle_unit(&mut self, f: u32, unit: PivotDateUnit, on: bool) {
        let dates =
            |g: &&vg_core::PivotGroup| g.field == f && matches!(g.by, PivotGroupBy::Date(_));
        let limits = self
            .spec
            .groups
            .iter()
            .find(dates)
            .map_or((None, None), |g| (g.start, g.end));
        let mut units: Vec<PivotDateUnit> = self
            .spec
            .groups
            .iter()
            .filter_map(|g| match g.by {
                PivotGroupBy::Date(u) if g.field == f => Some(u),
                _ => None,
            })
            .collect();
        units.retain(|&u| u != unit);
        if on {
            units.push(unit);
        }
        if units.is_empty() {
            self.spec.ungroup(f, self.draft.fields.len() as u32);
        } else {
            self.spec
                .group_dates(f, &units, limits.0, limits.1, &self.draft.fields);
        }
        // Items are listed by field number, and those change.
        self.items.clear();
    }

    /// The fields of rows or columns, with buttons to reorder them and their settings.
    fn order_ui(&mut self, ui: &mut Ui, title: &str, area: Area) {
        let list = match area {
            Area::Rows => self.spec.rows.clone(),
            _ => self.spec.cols.clone(),
        };
        if list.is_empty() {
            return;
        }
        ui.label(title);
        let mut swap = None;
        for (i, f) in list.iter().enumerate() {
            ui.push_id(("pivot-axis-field", f), |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("  {}", self.name(*f)));
                    if ui.add_enabled(i > 0, egui::Button::new("↑")).clicked() {
                        swap = Some((i - 1, i));
                    }
                    if ui
                        .add_enabled(i + 1 < list.len(), egui::Button::new("↓"))
                        .clicked()
                    {
                        swap = Some((i, i + 1));
                    }
                })
            });
            self.field_ui(ui, *f);
        }
        if let Some((a, b)) = swap {
            match area {
                Area::Rows => self.spec.rows.swap(a, b),
                _ => self.spec.cols.swap(a, b),
            }
        }
    }

    fn values_ui(&mut self, ui: &mut Ui) {
        if self.spec.values.is_empty() {
            return;
        }
        ui.label("Values");
        let mut remove = None;
        let mut swap = None;
        let n = self.spec.values.len();
        for i in 0..n {
            let field = self.spec.values[i].field;
            let name = self.name(field);
            ui.horizontal(|ui| {
                let v = &mut self.spec.values[i];
                ComboBox::from_id_salt(("pivot-agg", i))
                    .selected_text(v.agg.label())
                    .show_ui(ui, |ui| {
                        for a in PivotAgg::ALL {
                            ui.selectable_value(&mut v.agg, a, a.label());
                        }
                    });
                ui.label(format!("of {name}"));
                if ui.add_enabled(i > 0, egui::Button::new("↑")).clicked() {
                    swap = Some((i - 1, i));
                }
                if ui.add_enabled(i + 1 < n, egui::Button::new("↓")).clicked() {
                    swap = Some((i, i + 1));
                }
                if ui.button("✕").clicked() {
                    remove = Some(i);
                }
            });
            self.show_ui(ui, i);
        }
        if let Some((a, b)) = swap {
            self.spec.swap_values(a, b);
        }
        if let Some(i) = remove {
            self.spec.remove_value(i);
        }
        ui.menu_button("Add value…", |ui| {
            for f in 0..self.width() {
                if ui.button(self.name(f)).clicked() {
                    self.spec.values.push(PivotValue::new(f, PivotAgg::Sum));
                    ui.close_menu();
                }
            }
        });
    }

    /// How value `i` is shown, its base field and item, and its number format.
    fn show_ui(&mut self, ui: &mut Ui, i: usize) {
        let axis: Vec<u32> = self
            .spec
            .rows
            .iter()
            .chain(&self.spec.cols)
            .copied()
            .collect();
        let mut show = self.spec.values[i].show.clone();
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ComboBox::from_id_salt(("pivot-show", i))
                .selected_text(show_text(&show))
                .show_ui(ui, |ui| {
                    // Those along a field start with the first one of the table.
                    let first = show.base_field().or(axis.first().copied());
                    for s in shows(first) {
                        let on = std::mem::discriminant(&s) == std::mem::discriminant(&show)
                            && show_text(&s) == show_text(&show);
                        if ui.selectable_label(on, show_text(&s)).clicked() && !on {
                            show = s;
                        }
                    }
                });
            if let Some(mut f) = show.base_field() {
                ComboBox::from_id_salt(("pivot-base", i))
                    .selected_text(self.name(f))
                    .show_ui(ui, |ui| {
                        for &a in &axis {
                            ui.selectable_value(&mut f, a, self.name(a));
                        }
                    });
                if Some(f) != show.base_field() {
                    show = with_base_field(&show, f);
                }
            }
        });
        if let PivotShow::Difference { field, base } = &mut show {
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label("from");
                let text = match &*base {
                    PivotBase::Previous => "(previous)".to_string(),
                    PivotBase::Next => "(next)".to_string(),
                    PivotBase::Item(t) => t.clone(),
                };
                ComboBox::from_id_salt(("pivot-base-item", i))
                    .selected_text(text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(base, PivotBase::Previous, "(previous)");
                        ui.selectable_value(base, PivotBase::Next, "(next)");
                        for t in self.items.get(field).into_iter().flatten().take(MAX_LISTED) {
                            ui.selectable_value(base, PivotBase::Item(t.clone()), t);
                        }
                    });
            });
        }
        let v = &mut self.spec.values[i];
        v.show = show;
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label("Format");
            let mut code = v.num_fmt.clone().unwrap_or_default();
            let hint = v.format().unwrap_or("General").to_string();
            let edit = egui::TextEdit::singleline(&mut code)
                .id_salt(("pivot-format", i))
                .hint_text(hint)
                .desired_width(110.0);
            if ui.add(edit).changed() {
                v.num_fmt = (!code.trim().is_empty()).then_some(code);
            }
        });
    }

    fn filters_ui(&mut self, ui: &mut Ui) {
        if self.spec.filters.is_empty() {
            return;
        }
        ui.label("Filters");
        for k in 0..self.spec.filters.len() {
            let field = self.spec.filters[k].field;
            let name = self.name(field);
            let items = self.items.get(&field).cloned();
            egui::CollapsingHeader::new(name)
                .id_salt(("pivot-filter", field))
                .show(ui, |ui| match items {
                    None => {
                        ui.weak("Create or apply the PivotTable to list its items.");
                    }
                    Some(items) => {
                        let hidden = &mut self.spec.filters[k].hidden;
                        egui::ScrollArea::vertical()
                            .id_salt(("pivot-filter-items", field))
                            .max_height(140.0)
                            .show(ui, |ui| {
                                for it in items {
                                    let low = it.to_lowercase();
                                    let mut shown = !hidden.iter().any(|h| h.to_lowercase() == low);
                                    if ui.checkbox(&mut shown, &it).changed() {
                                        if shown {
                                            hidden.retain(|h| h.to_lowercase() != low);
                                        } else {
                                            hidden.push(it.clone());
                                        }
                                    }
                                }
                            });
                    }
                });
        }
    }
}

/// Items listed at most to pick a base item from.
const MAX_LISTED: usize = 1000;

fn value_sort_text(caption: &str, descending: bool) -> String {
    let how = if descending {
        "largest first"
    } else {
        "smallest first"
    };
    format!("{caption}, {how}")
}

/// Excel's names of the "show values as" calculations.
fn show_text(s: &PivotShow) -> &'static str {
    match s {
        PivotShow::Normal => "No calculation",
        PivotShow::PercentOfGrand => "% of grand total",
        PivotShow::PercentOfRow => "% of row total",
        PivotShow::PercentOfCol => "% of column total",
        PivotShow::Difference { .. } => "Difference from",
        PivotShow::RunningTotal { .. } => "Running total in",
        PivotShow::Rank {
            descending: false, ..
        } => "Rank smallest to largest",
        PivotShow::Rank {
            descending: true, ..
        } => "Rank largest to smallest",
    }
}

/// The calculations to choose from; those along a field need one (`field`).
fn shows(field: Option<u32>) -> Vec<PivotShow> {
    let mut v = vec![
        PivotShow::Normal,
        PivotShow::PercentOfGrand,
        PivotShow::PercentOfRow,
        PivotShow::PercentOfCol,
    ];
    if let Some(field) = field {
        v.extend([
            PivotShow::Difference {
                field,
                base: PivotBase::Previous,
            },
            PivotShow::RunningTotal { field },
            PivotShow::Rank {
                field,
                descending: false,
            },
            PivotShow::Rank {
                field,
                descending: true,
            },
        ]);
    }
    v
}

/// `show` along field `field` (a base item of another field makes no sense there).
fn with_base_field(show: &PivotShow, field: u32) -> PivotShow {
    match show {
        PivotShow::Difference { .. } => PivotShow::Difference {
            field,
            base: PivotBase::Previous,
        },
        PivotShow::RunningTotal { .. } => PivotShow::RunningTotal { field },
        PivotShow::Rank { descending, .. } => PivotShow::Rank {
            field,
            descending: *descending,
        },
        s => s.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> PivotPanel {
        PivotPanel::new(
            PivotDraft {
                source: vg_core::PivotSource::Named("T".into()),
                source_text: "T".into(),
                fields: vec!["a".into(), "b".into(), String::new()],
                existing: None,
                spec: PivotSpec::default(),
            },
            "A1".into(),
        )
    }

    #[test]
    fn fields_move_between_areas() {
        let mut p = panel();
        p.set_area(0, Area::Rows);
        p.set_area(1, Area::Columns);
        assert_eq!(p.spec.rows, vec![0]);
        p.set_area(0, Area::Filters);
        assert!(p.spec.rows.is_empty());
        assert_eq!(p.area(0), Area::Filters);
        p.set_area(0, Area::None);
        assert!(p.spec.filters.is_empty());
        p.set_value(1, true);
        p.set_value(1, true);
        assert_eq!(p.spec.values.len(), 1);
        assert_eq!(p.area(1), Area::Columns);
        p.set_value(1, false);
        assert!(p.spec.values.is_empty());
        assert_eq!(p.name(2), "Column C");
    }

    #[test]
    fn new_fields_get_subtotals_and_dates_group() {
        let mut p = panel();
        p.spec.form = PivotForm::Compact;
        p.set_area(0, Area::Rows);
        assert!(p.spec.option(0).subtotal);
        p.toggle_unit(0, PivotDateUnit::Months, true);
        p.toggle_unit(0, PivotDateUnit::Years, true);
        assert_eq!(p.spec.rows, vec![3, 0]);
        assert_eq!(p.name(3), "Years");
        assert_eq!(p.placeable(), vec![0, 1, 2, 3]);
        p.set_area(3, Area::Filters);
        assert_eq!(p.area(3), Area::Filters);
        p.toggle_unit(0, PivotDateUnit::Months, false);
        // Years alone are the column's own field.
        assert_eq!(p.placeable(), vec![0, 1, 2]);
        assert!(p.spec.fits(3));
        p.toggle_unit(0, PivotDateUnit::Years, false);
        assert!(p.spec.groups.is_empty());
    }

    #[test]
    fn base_field_choices() {
        assert_eq!(shows(None).len(), 4);
        let s = PivotShow::Difference {
            field: 1,
            base: PivotBase::Item("x".into()),
        };
        assert_eq!(with_base_field(&s, 1).base_field(), Some(1));
        assert_eq!(
            with_base_field(&s, 2),
            PivotShow::Difference {
                field: 2,
                base: PivotBase::Previous
            }
        );
    }

    #[test]
    fn items_are_learned() {
        let mut p = panel();
        p.learn_items(&vg_core::PivotLayout {
            items: vec![vg_core::PivotItems {
                field: 1,
                items: vec![vg_core::Value::Number(2.0), vg_core::Value::Empty],
                hidden: vec![false, false],
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(p.items[&1], vec!["2", "(blank)"]);
    }
}
