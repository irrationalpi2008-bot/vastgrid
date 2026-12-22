//! Find & Replace panel (Ctrl+F / Ctrl+H): query fields, options and buttons. Pure UI state:
//! [`FindReplace::ui`] returns what the user asked for and the app performs it.
use vg_core::SearchQuery;

/// What the user asked the panel to do this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum FindOutcome {
    None,
    /// The query changed (or Enter in the find field): (re)start the search.
    Search(SearchQuery),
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
    /// Focus the find field on the next frame.
    pub focus: bool,
    /// Status text the app sets ("3 of 1,204", "No matches", "Replaced 12 cells").
    pub status: String,
}

impl FindReplace {
    /// The query for the current fields (`None` when the find text is empty).
    pub fn query(&self) -> Option<SearchQuery> {
        todo!()
    }

    /// Opens in find (`replace = false`) or replace mode and focuses the find field.
    pub fn show(&mut self, _replace: bool) {
        todo!()
    }

    /// Draws the panel contents into `ui` (the app puts it in a top panel).
    pub fn ui(&mut self, _ui: &mut egui::Ui) -> FindOutcome {
        todo!()
    }
}
