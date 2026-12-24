//! Insert > PivotTable: the field list. Each field of the source goes to the rows, the columns
//! or the report filters (or nowhere), and can be summarised as a value (Sum, Count, Average,
//! Min, Max). Apply computes the pivot on a background thread and writes it; the panel stays
//! open so the layout can be changed and applied again. Report filters list the items the last
//! computation found, to be ticked or unticked.
use egui::{ComboBox, Ui};
use std::collections::HashMap;
use vg_core::{PivotAgg, PivotFilter, PivotSpec, PivotValue};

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
            running: None,
            error: None,
        }
    }

    fn name(&self, f: u32) -> String {
        match self.draft.fields.get(f as usize) {
            Some(n) if !n.trim().is_empty() => n.clone(),
            _ => format!("Column {}", vg_core::col_name(f)),
        }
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

    /// Moves field `f` to `area` (at the end of it).
    pub fn set_area(&mut self, f: u32, area: Area) {
        if self.area(f) == area {
            return;
        }
        self.spec.rows.retain(|&x| x != f);
        self.spec.cols.retain(|&x| x != f);
        self.spec.filters.retain(|x| x.field != f);
        match area {
            Area::None => {}
            Area::Rows => self.spec.rows.push(f),
            Area::Columns => self.spec.cols.push(f),
            Area::Filters => self.spec.filters.push(PivotFilter {
                field: f,
                hidden: Vec::new(),
            }),
        }
    }

    /// Adds field `f` as a value (Sum), or removes its value entries.
    pub fn set_value(&mut self, f: u32, on: bool) {
        if on {
            if !self.spec.values.iter().any(|v| v.field == f) {
                self.spec.values.push(PivotValue {
                    field: f,
                    agg: PivotAgg::Sum,
                });
            }
        } else {
            self.spec.values.retain(|v| v.field != f);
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
                        for f in 0..self.draft.fields.len() as u32 {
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
                            if ui.checkbox(&mut v, "Value").changed() {
                                self.set_value(f, v);
                            }
                            ui.end_row();
                        }
                    });
            });
        ui.separator();
        self.order_ui(ui, "Rows", Area::Rows);
        self.order_ui(ui, "Columns", Area::Columns);
        self.values_ui(ui);
        self.filters_ui(ui);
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

    /// The fields of rows or columns, with buttons to reorder them.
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
            });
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
        }
        if let Some((a, b)) = swap {
            self.spec.values.swap(a, b);
        }
        if let Some(i) = remove {
            self.spec.values.remove(i);
        }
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
    fn items_are_learned() {
        let mut p = panel();
        p.learn_items(&vg_core::PivotLayout {
            items: vec![vg_core::PivotItems {
                field: 1,
                items: vec![vg_core::Value::Number(2.0), vg_core::Value::Empty],
                hidden: vec![false, false],
            }],
            ..Default::default()
        });
        assert_eq!(p.items[&1], vec!["2", "(blank)"]);
    }
}
