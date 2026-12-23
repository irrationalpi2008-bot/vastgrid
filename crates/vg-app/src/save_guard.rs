//! Warnings about what a file cannot keep: the info bar shown when a file has finished
//! loading, and the dialog decision made before a save. Pure functions over the lists
//! `Document::dropped_on_save` and `Document::formulas_not_recalculated` return.

/// What vg-doc's "rows loaded" message says when a sheet stopped loading short of its file
/// (see `Document::dropped_on_save`): saving would silently lose the missing rows.
const ROW_LOSS_MARK: &str = "saving will lose rows";

/// What a CSV save says about formatting: a CSV file holds values only.
pub const CSV_FORMATTING_LOSS: &str = "formatting (fonts, colours, borders, alignment, number formats, merged cells): a CSV file holds values only";

/// Whether a `dropped_on_save` entry says that rows would be lost.
pub fn is_row_loss(entry: &str) -> bool {
    entry.contains(ROW_LOSS_MARK)
}

/// What to do before a save, given the features it would drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveAction {
    /// Nothing to warn about (or nothing known yet): save now.
    Proceed,
    /// Features other than rows would be dropped: ask "Save anyway / Cancel", then save.
    Confirm(Vec<String>),
    /// Rows would be lost, so a plain save fails: list `issues` and offer only "Save As…
    /// (rows will be lost)" to another file, or Cancel. Never offers the open file.
    RowLoss(Vec<String>),
}

/// The action for a save whose dropped features are `dropped` (`None`: not known without
/// waiting for the file to load, so the save goes ahead and reports afterwards).
pub fn save_action(dropped: Option<&[String]>) -> SaveAction {
    match dropped {
        None | Some([]) => SaveAction::Proceed,
        Some(d) if d.iter().any(|e| is_row_loss(e)) => SaveAction::RowLoss(d.to_vec()),
        Some(d) => SaveAction::Confirm(d.to_vec()),
    }
}

/// Lines of the yellow info bar shown when a file has finished loading; `None` when there is
/// nothing to say.
pub fn open_warning(dropped: &[String], not_recalculated: &[String]) -> Option<Vec<String>> {
    let mut lines = Vec::new();
    if !not_recalculated.is_empty() {
        lines.extend(not_recalculated.iter().cloned());
    }
    if !dropped.is_empty() {
        lines.push(format!(
            "Saving as Excel will not keep: {}.",
            dropped.join("; ")
        ));
    }
    (!lines.is_empty()).then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    const LOSS: &str = "Sheet1: 1,000 rows loaded; the file has more; saving will lose rows";

    #[test]
    fn row_loss_entry_is_recognised() {
        assert!(is_row_loss(LOSS));
        assert!(!is_row_loss("1 chart"));
    }

    #[test]
    fn nothing_dropped_saves_at_once() {
        assert_eq!(save_action(None), SaveAction::Proceed);
        assert_eq!(save_action(Some(&[])), SaveAction::Proceed);
    }

    #[test]
    fn other_features_ask_for_confirmation() {
        let d = s(&["1 chart", "2 pivot tables"]);
        assert_eq!(save_action(Some(&d)), SaveAction::Confirm(d.clone()));
    }

    #[test]
    fn row_loss_wins_and_lists_everything() {
        let d = s(&["1 chart", LOSS]);
        assert_eq!(save_action(Some(&d)), SaveAction::RowLoss(d.clone()));
    }

    #[test]
    fn info_bar_only_when_there_is_something_to_say() {
        assert_eq!(open_warning(&[], &[]), None);
        let w = open_warning(&s(&["1 chart"]), &[]).unwrap();
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("1 chart"));
        let w = open_warning(&[], &s(&["Sheet1: 3 formulas use defined names"])).unwrap();
        assert_eq!(w, s(&["Sheet1: 3 formulas use defined names"]));
        let w = open_warning(&s(&["1 chart"]), &s(&["x"])).unwrap();
        assert_eq!(w.len(), 2);
    }
}
