//! Paste Special dialog (Ctrl+Alt+V): choose what to paste, then OK / Cancel.
use crate::host::PasteKind;
use egui::Key;

/// What the dialog asked for this frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PasteSpecialOutcome {
    None,
    Paste(PasteKind),
    Cancel,
}

/// Dialog state.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PasteSpecialDialog {
    pub kind: PasteKind,
}

impl PasteSpecialDialog {
    /// Draws the dialog body (the app wraps it in a modal). Enter = OK unless a dialog widget
    /// has keyboard focus (egui presses a focused button itself); Esc = Cancel.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> PasteSpecialOutcome {
        ui.label("Paste");
        let mut focused = false;
        for kind in PasteKind::CHOICES {
            let r = ui.radio_value(&mut self.kind, kind, kind.label());
            focused |= r.has_focus();
        }
        ui.add_space(6.0);
        let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        let mut out = PasteSpecialOutcome::None;
        ui.horizontal(|ui| {
            let ok = ui.button("OK");
            let cancel = ui.button("Cancel");
            focused |= ok.has_focus() || cancel.has_focus();
            if ok.clicked() || (enter && !focused) {
                out = PasteSpecialOutcome::Paste(self.kind);
            }
            if cancel.clicked() || esc {
                out = PasteSpecialOutcome::Cancel;
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_on_all_and_lists_four_choices() {
        assert_eq!(PasteSpecialDialog::default().kind, PasteKind::All);
        let labels: Vec<_> = PasteKind::CHOICES.iter().map(|k| k.label()).collect();
        assert_eq!(labels, ["All", "Values", "Formulas", "Formats"]);
    }
}
