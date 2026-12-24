//! Edit Links dialog (Data > Edit Links…): the workbooks the formulas link to, with
//! Update Values, Change Source… and Break Link. Nothing here updates by itself.
use crate::host::{LinkRow, LinkState};
use egui::Key;

/// What the dialog asked for this frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinksOutcome {
    None,
    Close,
    /// Refresh the cached values of this link (1-based index) from its file; the flag says
    /// the user confirmed contacting a network location.
    Update(usize, bool),
    /// Stop the update that is running.
    CancelUpdate,
    /// Pick another file for this link.
    ChangeSource(usize),
    /// Replace the formulas reading this link with their values.
    Break(usize),
    /// Drop the links nothing reads any more.
    RemoveUnused,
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
    /// Updating a network location waits for a second click.
    confirm_network: Option<usize>,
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
        // The counts are not part of a refreshed list: keep the ones already known.
        let old: Vec<(usize, Option<usize>)> =
            self.rows.iter().map(|r| (r.index, r.formulas)).collect();
        self.rows = rows;
        for r in &mut self.rows {
            if r.formulas.is_none() {
                r.formulas = old
                    .iter()
                    .find(|(i, _)| *i == r.index)
                    .and_then(|(_, f)| *f);
            }
        }
        if !self.rows.iter().any(|r| Some(r.index) == self.selected) {
            self.selected = self.rows.first().map(|r| r.index);
        }
        self.confirm_break = None;
        self.confirm_network = None;
    }

    /// Fills in how many formulas read each link (counted in the background).
    pub fn set_counts(&mut self, counts: &[usize]) {
        for r in &mut self.rows {
            r.formulas = counts.get(r.index.wrapping_sub(1)).copied();
        }
    }

    fn current(&self) -> Option<&LinkRow> {
        self.rows.iter().find(|r| Some(r.index) == self.selected)
    }

    /// Update needs a link whose file can be found (or a network location, which asks
    /// first), and no update already running.
    pub fn can_update(&self) -> bool {
        !self.updating
            && self
                .current()
                .is_some_and(|r| matches!(r.state, LinkState::Found | LinkState::Network))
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
        if let Some(r) = self.current() {
            ui.add_space(4.0);
            match &r.path {
                Some(p) => ui.label(format!("Will read: {p}")),
                None => ui.label("Will read: not a local file"),
            };
        }
        ui.add_space(6.0);
        let mut out = LinksOutcome::None;
        let sel = self.selected;
        let network = self
            .current()
            .is_some_and(|r| r.state == LinkState::Network);
        ui.horizontal(|ui| {
            let update = ui.add_enabled(self.can_update(), egui::Button::new("Update Values"));
            if update.clicked() {
                if let Some(i) = sel {
                    if network {
                        self.confirm_network = Some(i);
                    } else {
                        out = LinksOutcome::Update(i, false);
                    }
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
            let unused = ui
                .add_enabled(!self.rows.is_empty(), egui::Button::new("Remove Unused"))
                .on_hover_text("Drop the links no formula or defined name reads any more");
            if unused.clicked() {
                out = LinksOutcome::RemoveUnused;
            }
        });
        if let Some(i) = self.confirm_network.filter(|i| Some(*i) == sel) {
            ui.add_space(4.0);
            ui.label(
                "This link points at a network location. Reading it contacts that server, \
                 which may send your sign-in details to it. Only continue if you trust it.",
            );
            ui.horizontal(|ui| {
                if ui.button("Update anyway").clicked() {
                    out = LinksOutcome::Update(i, true);
                    self.confirm_network = None;
                }
                if ui.button("Don't update").clicked() {
                    self.confirm_network = None;
                }
            });
        }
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
                if ui.button("Cancel").clicked() {
                    out = LinksOutcome::CancelUpdate;
                }
            });
        }
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Update Values, Change Source and Remove Unused cannot be undone.")
                .weak(),
        );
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
            path: None,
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
        assert_eq!(LinkState::Network.label(), "Network path, not checked");
    }

    #[test]
    fn network_links_can_be_updated_after_asking_and_counts_arrive_later() {
        let mut d = LinksDialog::new(vec![
            row(1, LinkState::Network),
            row(2, LinkState::Unsupported),
        ]);
        assert!(d.can_update(), "the dialog asks before contacting it");
        d.selected = Some(2);
        assert!(!d.can_update());
        d.set_counts(&[7]);
        assert_eq!((d.rows[0].formulas, d.rows[1].formulas), (Some(7), None));
        // A refreshed list (after an update) keeps the counts already known.
        let mut fresh = vec![row(1, LinkState::Network), row(2, LinkState::Unsupported)];
        fresh.iter_mut().for_each(|r| r.formulas = None);
        d.refresh(fresh);
        assert_eq!(d.rows[0].formulas, Some(7));
    }
}
