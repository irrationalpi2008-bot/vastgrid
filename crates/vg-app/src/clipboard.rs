//! Clipboard formats: the TSV that egui's text clipboard carries and the HTML table flavour
//! that Excel, LibreOffice and browsers exchange for multi-cell copies, behind a small
//! [`SystemClipboard`] trait (egui text today; arboard with HTML once issue #11 pins it).

/// HTML `<table>` document for clipboard TSV (Excel quoting as produced by
/// `vg_grid::selection_to_tsv`), with every cell HTML-escaped and in-cell newlines as `<br>`.
pub fn tsv_to_html(_tsv: &str) -> String {
    todo!()
}

/// TSV (Excel quoting) for the first `<table>` of an HTML clipboard fragment, honouring
/// `colspan`/`rowspan` (spanned slots stay empty), `<br>` as an in-cell newline and HTML
/// entities. `None` when the fragment holds no table.
pub fn html_to_tsv(_html: &str) -> Option<String> {
    todo!()
}

/// The platform clipboard as the app uses it.
pub trait SystemClipboard {
    /// Puts a copy on the clipboard: plain `tsv` and, where supported, the `html` flavour.
    fn put(&mut self, ctx: &egui::Context, tsv: &str, html: &str);
    /// The clipboard's HTML flavour converted to TSV, when the platform exposes one. Called
    /// when a paste arrives; `None` falls back to the pasted plain text.
    fn paste_html_as_tsv(&mut self) -> Option<String>;
}

/// Text-only clipboard through egui (`OutputCommand::CopyText`).
#[derive(Default)]
pub struct EguiClipboard;

impl SystemClipboard for EguiClipboard {
    fn put(&mut self, _ctx: &egui::Context, _tsv: &str, _html: &str) {
        todo!()
    }
    fn paste_html_as_tsv(&mut self) -> Option<String> {
        todo!()
    }
}
