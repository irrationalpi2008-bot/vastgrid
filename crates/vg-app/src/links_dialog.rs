//! Edit Links dialog (Data > Edit Links…): the workbooks the formulas link to, with
//! Update Values, Change Source… and Break Link. Nothing here updates by itself.
use crate::host::{LinkRow, LinkState};
use egui::Key;

/// What the dialog asked for this frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinksOutcome {
    None,
    Close,
    /// Refresh the cached values of this link (1-based index) from its file.
    Update(usize),
    /// Pick another file for this link.
    ChangeSource(usize),
    /// Replace the formulas reading this link with their values.
    Break(usize),
}

/// Dialog state.
#[derive(Clone, Debug, Default)]
pub struct LinksDialog {
    pub rows: Vec<LinkRow>,
    /// The selected link's index (1-based).
    pub selected: Option<usize>,
    /// A background update is running: Update is off until it ends.
    pub updating: bool,
    /// Break Link waits for a second click.
    confirm_break: Option<usize>,
}

impl LinksDialog {
    pub fn new(rows: Vec<LinkRow>) -> LinksDialog {
        let selected = rows.first().map(|r| r.index);
        LinksDialog {
            rows,
            selected,
            ..LinksDialog::default()
        }
    }

    /// Replaces the list after a change (the selection stays when it still exists).
    pub fn refresh(&mut self, rows: Vec<LinkRow>) {
        self.rows = rows;
        if !self.rows.iter().any(|r| Some(r.index) == self.selected) {
            self.selected = self.rows.first().map(|r| r.index);
        }
        self.confirm_break = None;
    }

    fn current(&self) -> Option<&LinkRow> {
        self.rows.iter().find(|r| Some(r.index) == self.selected)
    }

    /// Update needs a link whose file can be found, and no update already running.
    pub fn can_update(&self) -> bool {
        !self.updating && self.current().is_some_and(|r| r.state == LinkState::Found)
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) -> LinksOutcome {
        ui.heading("Edit Links");
        ui.add_space(4.0);
        if self.rows.is_empty() {
            ui.label("This workbook has no links.");
        }
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("links-grid").striped(true).show(ui, |ui| {
                    ui.strong("Source");
                    ui.strong("Status");
                    ui.strong("Formulas");
                    ui.end_row();
                    for r in &self.rows {
                        let name = if r.changed {
                            format!("{} (changed)", r.file)
                        } else {
                            r.file.clone()
                        };
                        let sel = self.selected == Some(r.index);
                        if ui
                            .selectable_label(sel, name)
                            .on_hover_text(&r.target)
                            .clicked()
                        {
                            self.selected = Some(r.index);
                            self.confirm_break = None;
                        }
                        ui.label(r.state.label());
                        ui.label(r.formulas.map_or("…".to_string(), |n| n.to_string()));
                        ui.end_row();
                    }
                });
            });
        ui.add_space(6.0);
        let mut out = LinksOutcome::None;
        let sel = self.selected;
        ui.horizontal(|ui| {
            let update = ui.add_enabled(self.can_update(), egui::Button::new("Update Values"));
            if update.clicked() {
                if let Some(i) = sel {
                    out = LinksOutcome::Update(i);
                }
            }
            let change = ui.add_enabled(sel.is_some(), egui::Button::new("Change Source…"));
            if change.clicked() {
                if let Some(i) = sel {
                    out = LinksOutcome::ChangeSource(i);
                }
            }
            let brk = ui.add_enabled(sel.is_some(), egui::Button::new("Break Link…"));
            if brk.clicked() {
                self.confirm_break = sel;
            }
        });
        if let Some(i) = self.confirm_break.filter(|i| Some(*i) == sel) {
            ui.add_space(4.0);
            ui.label(
                "Breaking a link replaces the formulas that read it with their current \
                 values. You can undo it with Ctrl+Z.",
            );
            ui.horizontal(|ui| {
                if ui.button("Break Link").clicked() {
                    out = LinksOutcome::Break(i);
                }
                if ui.button("Keep Link").clicked() {
                    self.confirm_break = None;
                }
            });
        }
        if self.updating {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the linked file…");
            });
        }
        ui.add_space(6.0);
        if ui.button("Close").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
            out = LinksOutcome::Close;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(index: usize, state: LinkState) -> LinkRow {
        LinkRow {
            index,
            file: format!("Book{index}.xlsx"),
            target: String::new(),
            state,
            formulas: Some(1),
            changed: false,
        }
    }

    #[test]
    fn selects_the_first_link_and_only_updates_found_files() {
        let mut d = LinksDialog::new(vec![row(1, LinkState::NotFound), row(2, LinkState::Found)]);
        assert_eq!(d.selected, Some(1));
        assert!(!d.can_update(), "the file is not there");
        d.selected = Some(2);
        assert!(d.can_update());
        d.updating = true;
        assert!(!d.can_update(), "one update at a time");
        assert!(!LinksDialog::default().can_update());
    }

    #[test]
    fn refresh_keeps_or_repairs_the_selection() {
        let mut d = LinksDialog::new(vec![row(1, LinkState::Found), row(2, LinkState::Found)]);
        d.selected = Some(2);
        d.refresh(vec![row(1, LinkState::Found), row(2, LinkState::NotFound)]);
        assert_eq!(d.selected, Some(2));
        d.refresh(vec![row(1, LinkState::Found)]);
        assert_eq!(d.selected, Some(1));
        d.refresh(Vec::new());
        assert_eq!(d.selected, None);
    }

    #[test]
    fn states_have_labels() {
        assert_eq!(LinkState::Found.label(), "Found");
        assert_eq!(LinkState::NotFound.label(), "Not found");
        assert_eq!(LinkState::Unsupported.label(), "Not a local file");
    }
}
