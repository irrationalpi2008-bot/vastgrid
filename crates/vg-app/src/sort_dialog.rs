//! Data > Sort... dialog: multi-level sort keys (column, order, kind) -> `Vec<SortKey>`.
use egui::{Button, ComboBox, Key};
use vg_core::{col_name, Col, SortKey, SortKind};

/// What the dialog asked for this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum SortOutcome {
    None,
    Apply(Vec<SortKey>),
    Cancel,
}

/// Sort dialog state (one row per level).
#[derive(Clone, Debug)]
pub struct SortDialog {
    levels: Vec<SortKey>,
    headers: Vec<String>,
    /// The level the Delete / Move buttons act on.
    selected: usize,
}

const KINDS: [(SortKind, &str); 4] = [
    (SortKind::Auto, "Auto"),
    (SortKind::Text, "Text"),
    (SortKind::Number, "Number"),
    (SortKind::Date, "Date"),
];

fn kind_label(k: SortKind) -> &'static str {
    KINDS
        .iter()
        .find(|(kk, _)| *kk == k)
        .map_or("Auto", |(_, l)| l)
}

fn order_label(descending: bool) -> &'static str {
    if descending {
        "Descending"
    } else {
        "Ascending"
    }
}

impl SortDialog {
    /// A dialog with one level on `col`; `headers` names the columns in the pickers.
    pub fn new(col: Col, headers: Vec<String>) -> Self {
        SortDialog {
            levels: vec![SortKey {
                col,
                descending: false,
                kind: SortKind::Auto,
            }],
            headers,
            selected: 0,
        }
    }

    /// The keys the dialog currently describes.
    pub fn keys(&self) -> Vec<SortKey> {
        self.levels.clone()
    }

    /// The levels in priority order ("Sort by" first, then each "Then by").
    pub fn levels(&self) -> &[SortKey] {
        &self.levels
    }

    /// The first column that appears in more than one level, if any (OK is disabled then).
    pub fn duplicate(&self) -> Option<Col> {
        self.levels.iter().enumerate().find_map(|(i, k)| {
            self.levels[..i]
                .iter()
                .any(|p| p.col == k.col)
                .then_some(k.col)
        })
    }

    /// Display name of a column: its header, or "Column B" when the header is empty/missing.
    fn name(&self, c: Col) -> String {
        match self.headers.get(c as usize) {
            Some(h) if !h.is_empty() => h.clone(),
            _ => format!("Column {}", col_name(c)),
        }
    }

    fn ncols(&self) -> Col {
        Col::try_from(self.headers.len()).unwrap_or(Col::MAX)
    }

    /// The first column not used by any level.
    fn unused_col(&self) -> Option<Col> {
        (0..self.ncols()).find(|c| self.levels.iter().all(|k| k.col != *c))
    }

    /// Appends a level on the first unused column (after the selected one) and selects it.
    fn add_level(&mut self) -> bool {
        let Some(col) = self.unused_col() else {
            return false;
        };
        let at = (self.selected + 1).min(self.levels.len());
        self.levels.insert(
            at,
            SortKey {
                col,
                descending: false,
                kind: SortKind::Auto,
            },
        );
        self.selected = at;
        true
    }

    /// Deletes the selected level (the last one is kept).
    fn delete_level(&mut self) -> bool {
        if self.levels.len() <= 1 {
            return false;
        }
        self.levels.remove(self.selected);
        self.selected = self.selected.min(self.levels.len() - 1);
        true
    }

    /// Moves the selected level up (`up`) or down one place.
    fn move_level(&mut self, up: bool) -> bool {
        let i = self.selected;
        let j = if up {
            match i.checked_sub(1) {
                Some(j) => j,
                None => return false,
            }
        } else if i + 1 < self.levels.len() {
            i + 1
        } else {
            return false;
        };
        self.levels.swap(i, j);
        self.selected = j;
        true
    }

    /// Draws the dialog body into `ui` (the app wraps it in an `egui::Window`).
    ///
    /// Enter = OK and Esc = Cancel, except while a picker list is open (egui then uses the key
    /// to pick an item or close the list) and, for Enter, while one of the dialog's widgets has
    /// keyboard focus (egui presses that widget instead). OK stays disabled while a column is
    /// duplicated.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> SortOutcome {
        // Read before drawing: a picker closes itself on Esc/Enter during this frame without
        // consuming the key, so the state after drawing would no longer show it open.
        let popup = ui.memory(|m| m.any_popup_open());
        let mut focused = false;
        let ncols = self.ncols();
        let names: Vec<String> = (0..ncols).map(|c| self.name(c)).collect();
        egui::Grid::new("vastgrid-sort-levels")
            .num_columns(4)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                for i in 0..self.levels.len() {
                    let title = if i == 0 { "Sort by" } else { "Then by" };
                    let r = ui.selectable_label(self.selected == i, title);
                    focused |= r.has_focus();
                    if r.clicked() {
                        self.selected = i;
                    }
                    let cur = self.name(self.levels[i].col);
                    let key = &mut self.levels[i];
                    let mut touched = false;
                    let r = ComboBox::from_id_salt(("vastgrid-sort-col", i))
                        .width(160.0)
                        .selected_text(cur)
                        .show_ui(ui, |ui| {
                            for (c, n) in names.iter().enumerate() {
                                let c = c as Col;
                                touched |= ui.selectable_value(&mut key.col, c, n).changed();
                            }
                        });
                    focused |= r.response.has_focus();
                    let r = ComboBox::from_id_salt(("vastgrid-sort-order", i))
                        .selected_text(order_label(key.descending))
                        .show_ui(ui, |ui| {
                            for d in [false, true] {
                                touched |= ui
                                    .selectable_value(&mut key.descending, d, order_label(d))
                                    .changed();
                            }
                        });
                    focused |= r.response.has_focus();
                    let r = ComboBox::from_id_salt(("vastgrid-sort-kind", i))
                        .selected_text(kind_label(key.kind))
                        .show_ui(ui, |ui| {
                            for (k, l) in KINDS {
                                touched |= ui.selectable_value(&mut key.kind, k, l).changed();
                            }
                        });
                    focused |= r.response.has_focus();
                    if touched {
                        self.selected = i;
                    }
                    ui.end_row();
                }
            });
        let dup = self.duplicate();
        if let Some(c) = dup {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("{} is sorted more than once.", self.name(c)),
            );
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let can_add = self.unused_col().is_some();
            let r = ui.add_enabled(can_add, Button::new("Add level"));
            focused |= r.has_focus();
            if r.clicked() {
                self.add_level();
            }
            let n = self.levels.len();
            let r = ui.add_enabled(n > 1, Button::new("Delete level"));
            focused |= r.has_focus();
            if r.clicked() {
                self.delete_level();
            }
            let r = ui.add_enabled(self.selected > 0, Button::new("Move up"));
            focused |= r.has_focus();
            if r.clicked() {
                self.move_level(true);
            }
            let r = ui.add_enabled(self.selected + 1 < n, Button::new("Move down"));
            focused |= r.has_focus();
            if r.clicked() {
                self.move_level(false);
            }
        });
        ui.separator();
        let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        let mut out = SortOutcome::None;
        ui.horizontal(|ui| {
            let ok = ui.add_enabled(dup.is_none(), Button::new("OK"));
            let cancel = ui.button("Cancel");
            // A focused OK/Cancel is pressed by egui itself on Enter.
            focused |= ok.has_focus() || cancel.has_focus();
            if ok.clicked() || (enter && !popup && !focused && dup.is_none()) {
                out = SortOutcome::Apply(self.keys());
            }
            if cancel.clicked() || (esc && !popup) {
                out = SortOutcome::Cancel;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("H{i}")).collect()
    }

    #[test]
    fn new_has_one_ascending_level() {
        let d = SortDialog::new(2, hdr(4));
        assert_eq!(
            d.keys(),
            vec![SortKey {
                col: 2,
                descending: false,
                kind: SortKind::Auto
            }]
        );
        assert_eq!(d.levels(), &d.keys()[..]);
        assert_eq!(d.duplicate(), None);
    }

    #[test]
    fn add_delete_move_levels() {
        let mut d = SortDialog::new(1, hdr(3));
        assert!(d.add_level());
        assert!(d.add_level());
        let cols: Vec<Col> = d.levels().iter().map(|k| k.col).collect();
        assert_eq!(cols, vec![1, 0, 2]);
        // All three columns used: nothing left to add.
        assert!(!d.add_level());
        assert_eq!(d.selected, 2);
        assert!(d.move_level(true));
        assert_eq!(
            d.levels().iter().map(|k| k.col).collect::<Vec<_>>(),
            [1, 2, 0]
        );
        assert_eq!(d.selected, 1);
        assert!(d.move_level(true));
        assert!(!d.move_level(true));
        assert_eq!(d.levels()[0].col, 2);
        assert!(d.delete_level());
        assert!(d.delete_level());
        assert!(!d.delete_level());
        assert_eq!(d.levels().len(), 1);
        d.selected = 0;
        assert!(!d.move_level(false));
    }

    #[test]
    fn duplicates_and_names() {
        let mut d = SortDialog::new(0, vec!["Name".into(), String::new()]);
        d.add_level();
        assert_eq!(d.duplicate(), None);
        d.levels[1].col = 0;
        assert_eq!(d.duplicate(), Some(0));
        assert_eq!(d.name(0), "Name");
        assert_eq!(d.name(1), "Column B");
        assert_eq!(d.name(30), "Column AE");
        assert_eq!(kind_label(SortKind::Number), "Number");
    }
}
