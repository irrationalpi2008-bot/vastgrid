//! Find & Replace panel (Ctrl+F / Ctrl+H): query fields, options and buttons. Pure UI state:
//! [`FindReplace::ui`] returns what the user asked for and the app performs it.
use crate::grid_view::MAC;
use crate::host::{FindLookIn, FindOptions, FindWithin};
use crate::keymap::{shortcut_label, Command};
use egui::{Button, Id, Key, Response, TextEdit};
use vg_core::SearchQuery;

/// What the user asked the panel to do this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum FindOutcome {
    None,
    /// The query changed (or Enter in the find field): (re)start the search.
    Search(SearchQuery),
    /// The find text was emptied: forget the hits and stop the running search.
    Cleared,
    Next,
    Prev,
    /// Replace the current hit, then move to the next one.
    ReplaceOne {
        query: SearchQuery,
        with: String,
    },
    ReplaceAll {
        query: SearchQuery,
        with: String,
    },
    Close,
}

/// Find & Replace panel state.
#[derive(Clone, Debug, Default)]
pub struct FindReplace {
    pub open: bool,
    /// Replace row shown (Ctrl+H) or only Find (Ctrl+F).
    pub replace_mode: bool,
    pub find: String,
    pub replace: String,
    pub match_case: bool,
    pub whole_cell: bool,
    /// "Within" and "Look in" (shown when `options_available`).
    pub options: FindOptions,
    /// The document honours `options`: the panel shows the option row.
    pub options_available: bool,
    /// Focus the find field on the next frame.
    pub focus: bool,
    /// Status text the app sets ("3 of 1,204", "No matches", "Replaced 12 cells").
    pub status: String,
    /// The document cannot replace: the replace row stays hidden and its toggle is disabled
    /// (with a tooltip saying why) instead of offering buttons that only report an error.
    pub replace_unavailable: bool,
}

/// Tooltip of the disabled "Replace mode" toggle when the document cannot replace.
pub const REPLACE_UNAVAILABLE: &str = "Replace is not available for this document yet";

/// Stable egui id of the "Find" text field (the app can focus or inspect it).
pub fn find_field_id() -> Id {
    Id::new("vastgrid-find")
}

/// Stable egui id of the "Replace with" text field.
pub fn replace_field_id() -> Id {
    Id::new("vastgrid-replace")
}

/// egui temp-memory key holding the query of the last `Search` outcome.
fn searched_id() -> Id {
    Id::new("vastgrid-find-searched")
}

impl FindReplace {
    /// The query for the current fields (`None` when the find text is empty).
    pub fn query(&self) -> Option<SearchQuery> {
        if self.find.is_empty() {
            return None;
        }
        Some(SearchQuery {
            needle: self.find.clone(),
            case_sensitive: self.match_case,
            whole_cell: self.whole_cell,
            col: None,
        })
    }

    /// Opens in find (`replace = false`) or replace mode and focuses the find field.
    pub fn show(&mut self, replace: bool) {
        self.open = true;
        self.replace_mode = replace;
        self.focus = true;
    }

    /// Draws the panel contents into `ui` (the app puts it in a top panel).
    ///
    /// Editing the find text or an option yields [`FindOutcome::Search`]; Enter / Shift+Enter in
    /// the find field (and the Next / Prev buttons) yield `Next` / `Prev`, or `Search` first when
    /// the query changed since the last `Search` (or the panel was just shown). Esc while a
    /// widget of the panel has focus yields `Close`.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> FindOutcome {
        let searched_key = searched_id();
        if self.focus {
            // Freshly (re)opened: the next Enter / Next starts a new search.
            ui.data_mut(|d| d.remove::<Option<SearchQuery>>(searched_key));
        }
        let last: Option<SearchQuery> = ui.data(|d| d.get_temp(searched_key)).flatten();
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        let shift = ui.input(|i| i.modifiers.shift);
        let enabled = !self.find.is_empty();
        if self.replace_unavailable {
            self.replace_mode = false;
        }

        let mut lost_focus = false;
        let mut edited = false;
        let mut enter = false;
        let mut prev = false;
        let mut next = false;
        let mut replace_one = false;
        let mut replace_all = false;
        let mut close = false;
        let mut find_resp: Option<Response> = None;

        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                let label = ui.label("Find");
                let r = ui
                    .add(
                        TextEdit::singleline(&mut self.find)
                            .id(find_field_id())
                            .hint_text("Search all cells")
                            .desired_width(240.0),
                    )
                    .labelled_by(label.id);
                if self.focus {
                    r.request_focus();
                    self.focus = false;
                }
                edited |= r.changed();
                enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                lost_focus |= r.lost_focus();
                let c = ui.checkbox(&mut self.match_case, "Match case");
                edited |= c.changed();
                lost_focus |= c.lost_focus();
                let c = ui.checkbox(&mut self.whole_cell, "Entire cell");
                edited |= c.changed();
                lost_focus |= c.lost_focus();
                let b = ui
                    .add_enabled(enabled, Button::new("Prev"))
                    .on_hover_text("Previous match (Shift+Enter)");
                prev = b.clicked();
                lost_focus |= b.lost_focus();
                let b = ui
                    .add_enabled(enabled, Button::new("Next"))
                    .on_hover_text("Next match (Enter)");
                next = b.clicked();
                lost_focus |= b.lost_focus();
                if !self.status.is_empty() {
                    ui.label(&self.status);
                }
                let t = if self.replace_unavailable {
                    ui.add_enabled(false, egui::Button::new("Replace mode").selected(false))
                        .on_disabled_hover_text(REPLACE_UNAVAILABLE)
                } else {
                    ui.toggle_value(&mut self.replace_mode, "Replace mode")
                        .on_hover_text(format!(
                            "Show or hide the replace row ({})",
                            shortcut_label(Command::Replace, MAC).unwrap_or_default()
                        ))
                };
                lost_focus |= t.lost_focus();
                let c = ui.button("✕").on_hover_text("Close (Esc)");
                close = c.clicked();
                lost_focus |= c.lost_focus();
                find_resp = Some(r);
            });
            if self.options_available {
                ui.horizontal(|ui| {
                    ui.label("Within:");
                    for (v, text) in [
                        (FindWithin::Sheet, "Sheet"),
                        (FindWithin::Workbook, "Workbook"),
                    ] {
                        let r = ui.radio_value(&mut self.options.within, v, text);
                        edited |= r.changed();
                        lost_focus |= r.lost_focus();
                    }
                    ui.add_space(12.0);
                    ui.label("Look in:");
                    for (v, text) in [
                        (FindLookIn::Formulas, "Formulas"),
                        (FindLookIn::Values, "Values"),
                    ] {
                        let r = ui.radio_value(&mut self.options.look_in, v, text);
                        edited |= r.changed();
                        lost_focus |= r.lost_focus();
                    }
                });
            }
            if self.replace_mode {
                ui.horizontal(|ui| {
                    let label = ui.label("Replace with");
                    let r = ui
                        .add(
                            TextEdit::singleline(&mut self.replace)
                                .id(replace_field_id())
                                .desired_width(240.0),
                        )
                        .labelled_by(label.id);
                    lost_focus |= r.lost_focus();
                    let b = ui.add_enabled(enabled, Button::new("Replace"));
                    replace_one = b.clicked();
                    lost_focus |= b.lost_focus();
                    let b = ui.add_enabled(enabled, Button::new("Replace all"));
                    replace_all = b.clicked();
                    lost_focus |= b.lost_focus();
                });
            }
        });

        let query = self.query();
        let set_searched = |q: Option<SearchQuery>| {
            ui.data_mut(|d| d.insert_temp(searched_key, q));
        };

        if close || (esc && lost_focus) {
            return FindOutcome::Close;
        }
        if edited {
            set_searched(query.clone());
            return match query {
                Some(q) => FindOutcome::Search(q),
                None => FindOutcome::Cleared,
            };
        }
        let Some(query) = query else {
            return FindOutcome::None;
        };
        if replace_all {
            return FindOutcome::ReplaceAll {
                query,
                with: self.replace.clone(),
            };
        }
        if replace_one {
            return FindOutcome::ReplaceOne {
                query,
                with: self.replace.clone(),
            };
        }
        if enter || next || prev {
            if enter {
                // Keep the caret in the field so repeated Enter walks the hits.
                if let Some(r) = &find_resp {
                    r.request_focus();
                }
            }
            if last.as_ref() != Some(&query) {
                set_searched(Some(query.clone()));
                return FindOutcome::Search(query);
            }
            return if prev || (enter && shift) {
                FindOutcome::Prev
            } else {
                FindOutcome::Next
            };
        }
        FindOutcome::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_maps_fields() {
        let mut f = FindReplace::default();
        assert_eq!(f.query(), None);
        f.find = "abc".into();
        f.match_case = true;
        assert_eq!(
            f.query(),
            Some(SearchQuery {
                needle: "abc".into(),
                case_sensitive: true,
                whole_cell: false,
                col: None,
            })
        );
        f.match_case = false;
        f.whole_cell = true;
        let q = f.query().expect("non-empty");
        assert!(!q.case_sensitive && q.whole_cell);
    }

    #[test]
    fn options_default_to_sheet_and_formulas() {
        let f = FindReplace::default();
        assert_eq!(f.options.within, FindWithin::Sheet);
        assert_eq!(f.options.look_in, FindLookIn::Formulas);
        assert!(!f.options_available);
    }

    #[test]
    fn show_sets_mode_and_focus() {
        let mut f = FindReplace::default();
        f.show(true);
        assert!(f.open && f.replace_mode && f.focus);
        f.show(false);
        assert!(f.open && !f.replace_mode);
        assert_ne!(find_field_id(), replace_field_id());
    }
}
