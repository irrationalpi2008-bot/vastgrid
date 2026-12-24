//! Cell formatting UI: the compact formatting toolbar and the Format Cells dialog (Ctrl+1).
//!
//! Both produce [`FormatAction`]s that the app applies to the selection through the
//! [`crate::host::DocumentHost`] formatting methods; nothing here touches a document.
use crate::grid_view::MAC;
use crate::host::{Border, BorderOp, CellFormat, MergeKind, StylePatch};
use crate::keymap::{shortcut_label, Command, FormatCmd};
use egui::{Color32, RichText, Ui};
use vg_core::{BorderStyle, HAlign, Underline, VAlign};

/// Number-format categories of the toolbar drop-down and of the dialog's Number tab.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NumFmtKind {
    General,
    Number,
    Currency,
    Accounting,
    Date,
    Time,
    Percentage,
    Fraction,
    Scientific,
    Text,
    Custom,
}

impl NumFmtKind {
    pub const ALL: [NumFmtKind; 11] = [
        NumFmtKind::General,
        NumFmtKind::Number,
        NumFmtKind::Currency,
        NumFmtKind::Accounting,
        NumFmtKind::Date,
        NumFmtKind::Time,
        NumFmtKind::Percentage,
        NumFmtKind::Fraction,
        NumFmtKind::Scientific,
        NumFmtKind::Text,
        NumFmtKind::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NumFmtKind::General => "General",
            NumFmtKind::Number => "Number",
            NumFmtKind::Currency => "Currency",
            NumFmtKind::Accounting => "Accounting",
            NumFmtKind::Date => "Date",
            NumFmtKind::Time => "Time",
            NumFmtKind::Percentage => "Percentage",
            NumFmtKind::Fraction => "Fraction",
            NumFmtKind::Scientific => "Scientific",
            NumFmtKind::Text => "Text",
            NumFmtKind::Custom => "Custom",
        }
    }

    /// Whether the category has a "decimal places" setting.
    pub fn has_decimals(self) -> bool {
        matches!(
            self,
            NumFmtKind::Number
                | NumFmtKind::Currency
                | NumFmtKind::Accounting
                | NumFmtKind::Percentage
                | NumFmtKind::Scientific
        )
    }

    /// The format code of the category (`None` for Custom, which has no fixed code).
    pub fn code(self, decimals: usize) -> Option<String> {
        let d = if decimals == 0 {
            String::new()
        } else {
            format!(".{}", "0".repeat(decimals))
        };
        let q = if decimals == 0 {
            String::new()
        } else {
            format!(".{}", "?".repeat(decimals))
        };
        Some(match self {
            NumFmtKind::General => "General".to_string(),
            NumFmtKind::Number => format!("#,##0{d}"),
            NumFmtKind::Currency => format!("\"$\"#,##0{d}"),
            NumFmtKind::Accounting => {
                format!("_(\"$\"* #,##0{d}_);_(\"$\"* \\(#,##0{d}\\);_(\"$\"* \"-\"{q}_);_(@_)")
            }
            NumFmtKind::Date => "m/d/yyyy".to_string(),
            NumFmtKind::Time => "h:mm:ss AM/PM".to_string(),
            NumFmtKind::Percentage => format!("0{d}%"),
            NumFmtKind::Fraction => "# ?/?".to_string(),
            NumFmtKind::Scientific => format!("0{d}E+00"),
            NumFmtKind::Text => "@".to_string(),
            NumFmtKind::Custom => return None,
        })
    }

    /// The category a format code belongs to (`None` = General), and its decimal places.
    pub fn detect(code: Option<&str>) -> (NumFmtKind, usize) {
        let Some(code) = code else {
            return (NumFmtKind::General, 2);
        };
        for k in NumFmtKind::ALL {
            for d in 0..=10 {
                if k.code(d).as_deref() == Some(code) {
                    return (k, if k.has_decimals() { d } else { 2 });
                }
                if !k.has_decimals() {
                    break;
                }
            }
        }
        (NumFmtKind::Custom, 2)
    }

    /// The category a number-format shortcut selects.
    pub fn of_shortcut(c: FormatCmd) -> Option<(NumFmtKind, usize)> {
        Some(match c {
            FormatCmd::General => (NumFmtKind::General, 2),
            FormatCmd::Number => (NumFmtKind::Number, 2),
            FormatCmd::Currency => (NumFmtKind::Currency, 2),
            FormatCmd::Percent => (NumFmtKind::Percentage, 0),
            FormatCmd::Scientific => (NumFmtKind::Scientific, 2),
            FormatCmd::Date => (NumFmtKind::Date, 2),
            FormatCmd::Time => (NumFmtKind::Time, 2),
            _ => return None,
        })
    }
}

/// The patch a toggle shortcut applies, given the active cell's format: it flips what the
/// active cell has (so every selected cell ends up the same).
pub fn toggle_patch(cmd: FormatCmd, active: &CellFormat) -> Option<StylePatch> {
    let x = &active.xf;
    Some(match cmd {
        FormatCmd::Bold => StylePatch {
            bold: Some(!x.bold),
            ..StylePatch::default()
        },
        FormatCmd::Italic => StylePatch {
            italic: Some(!x.italic),
            ..StylePatch::default()
        },
        FormatCmd::Underline => StylePatch {
            underline: Some(if x.underline == Underline::None {
                Underline::Single
            } else {
                Underline::None
            }),
            ..StylePatch::default()
        },
        FormatCmd::Strikethrough => StylePatch {
            strike: Some(!x.strike),
            ..StylePatch::default()
        },
        _ => return None,
    })
}

/// Colours of the toolbar palettes (Excel's standard row, then lighter and darker tints).
pub const PALETTE: [[u8; 3]; 30] = [
    [0, 0, 0],
    [68, 84, 106],
    [237, 125, 49],
    [165, 165, 165],
    [255, 192, 0],
    [91, 155, 213],
    [112, 173, 71],
    [192, 0, 0],
    [255, 0, 0],
    [255, 255, 0],
    [255, 255, 255],
    [214, 220, 229],
    [252, 228, 214],
    [237, 237, 237],
    [255, 242, 204],
    [221, 235, 247],
    [226, 239, 218],
    [255, 199, 206],
    [255, 153, 153],
    [255, 255, 153],
    [127, 127, 127],
    [31, 56, 100],
    [197, 90, 17],
    [89, 89, 89],
    [191, 143, 0],
    [46, 117, 182],
    [84, 130, 53],
    [128, 0, 0],
    [0, 176, 80],
    [0, 112, 192],
];

/// Font sizes of the size drop-down, in points.
pub const SIZES: [u16; 16] = [8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72];

/// What the toolbar or dialog asks the app to do to the selection.
#[derive(Clone, Debug, PartialEq)]
pub enum FormatAction {
    Patch(StylePatch),
    Borders(BorderOp, Border),
    Number(String),
    Merge(MergeKind),
    Unmerge,
    /// Format painter: copy the active cell's format, apply it with the next selection.
    Painter,
    ClearFormats,
    OpenDialog,
}

fn color32(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// A palette button grid; returns the clicked colour (`Some(None)` = "no colour").
fn palette(ui: &mut Ui, none_label: &str) -> Option<Option<[u8; 3]>> {
    let mut out = None;
    if ui.button(none_label).clicked() {
        out = Some(None);
        ui.close_menu();
    }
    egui::Grid::new("palette")
        .spacing([2.0, 2.0])
        .show(ui, |ui| {
            for (i, c) in PALETTE.iter().enumerate() {
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
                ui.painter().rect_filled(rect, 2.0, color32(*c));
                ui.painter().rect_stroke(
                    rect,
                    2.0,
                    egui::Stroke::new(1.0_f32, Color32::GRAY),
                    egui::StrokeKind::Inside,
                );
                if resp
                    .on_hover_text(format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]))
                    .clicked()
                {
                    out = Some(Some(*c));
                    ui.close_menu();
                }
                if i % 10 == 9 {
                    ui.end_row();
                }
            }
        });
    out
}

/// Tooltip text with the platform's shortcut: "Bold (Ctrl+B)", "Bold (Cmd+B)" on macOS.
fn hint(name: &str, cmd: FormatCmd) -> String {
    match shortcut_label(Command::Format(cmd), MAC) {
        Some(keys) => format!("{name} ({keys})"),
        None => name.to_owned(),
    }
}

/// A button of the bar that can be "on".
fn toggle(ui: &mut Ui, text: RichText, on: bool, tip: &str) -> bool {
    ui.add(
        egui::Button::new(text)
            .selected(on)
            .min_size(egui::vec2(22.0, 0.0)),
    )
    .on_hover_text(tip)
    .clicked()
}

/// Toolbar state (what the colour buttons apply, the format painter, the dialog).
pub struct FormatUi {
    pub font_color: [u8; 3],
    pub fill_color: [u8; 3],
    pub border_style: BorderStyle,
    pub border_color: Option<[u8; 3]>,
    /// Format painter: the copied format (applied with the next selection).
    pub painter: Option<CellFormat>,
    pub dialog: Option<FormatDialog>,
    /// The toolbar's Custom number-format box.
    pub custom: String,
    pub custom_open: bool,
    pub custom_err: Option<String>,
}

impl Default for FormatUi {
    fn default() -> Self {
        FormatUi {
            font_color: [192, 0, 0],
            fill_color: [255, 255, 0],
            border_style: BorderStyle::Thin,
            border_color: None,
            painter: None,
            dialog: None,
            custom: String::new(),
            custom_open: false,
            custom_err: None,
        }
    }
}

impl FormatUi {
    /// Draws the toolbar for the active cell's format `fmt`; `merged`: the selection touches
    /// a merged cell. `check` validates a custom number-format code.
    pub fn bar(
        &mut self,
        ui: &mut Ui,
        fmt: &CellFormat,
        merged: bool,
        check: &dyn Fn(&str) -> Result<(), String>,
    ) -> Vec<FormatAction> {
        let mut out = Vec::new();
        let x = &fmt.xf;
        let patch = |p: StylePatch| FormatAction::Patch(p);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            // Number format.
            let (kind, decimals) = NumFmtKind::detect(fmt.numfmt.as_deref());
            egui::ComboBox::from_id_salt("fmt-numfmt")
                .width(96.0)
                .selected_text(kind.label())
                .show_ui(ui, |ui| {
                    for k in NumFmtKind::ALL {
                        if ui.selectable_label(k == kind, k.label()).clicked() {
                            match k.code(decimals) {
                                Some(code) => out.push(FormatAction::Number(code)),
                                None => {
                                    self.custom_open = true;
                                    self.custom = fmt.numfmt.clone().unwrap_or_default();
                                    self.custom_err = None;
                                }
                            }
                        }
                    }
                })
                .response
                .on_hover_text("Number format");
            // Font size.
            let size = (x.size_pt() * 2.0) as u16;
            egui::ComboBox::from_id_salt("fmt-size")
                .width(44.0)
                .selected_text(format!("{}", x.size_pt()))
                .show_ui(ui, |ui| {
                    for s in SIZES {
                        if ui.selectable_label(s * 2 == size, s.to_string()).clicked() {
                            out.push(patch(StylePatch {
                                font_size: Some(s * 2),
                                ..StylePatch::default()
                            }));
                        }
                    }
                })
                .response
                .on_hover_text("Font size");
            ui.separator();
            if toggle(
                ui,
                RichText::new("B").strong(),
                x.bold,
                &hint("Bold", FormatCmd::Bold),
            ) {
                out.push(patch(StylePatch {
                    bold: Some(!x.bold),
                    ..StylePatch::default()
                }));
            }
            if toggle(
                ui,
                RichText::new("I").italics(),
                x.italic,
                &hint("Italic", FormatCmd::Italic),
            ) {
                out.push(patch(StylePatch {
                    italic: Some(!x.italic),
                    ..StylePatch::default()
                }));
            }
            if toggle(
                ui,
                RichText::new("U").underline(),
                x.underline != Underline::None,
                &hint("Underline", FormatCmd::Underline),
            ) {
                out.push(patch(StylePatch {
                    underline: Some(if x.underline == Underline::None {
                        Underline::Single
                    } else {
                        Underline::None
                    }),
                    ..StylePatch::default()
                }));
            }
            if toggle(
                ui,
                RichText::new("S").strikethrough(),
                x.strike,
                &hint("Strikethrough", FormatCmd::Strikethrough),
            ) {
                out.push(patch(StylePatch {
                    strike: Some(!x.strike),
                    ..StylePatch::default()
                }));
            }
            ui.separator();
            // Font colour: apply the last colour, or pick another.
            let fc = self.font_color;
            if ui
                .add(egui::Button::new(
                    RichText::new("A").underline().color(color32(fc)),
                ))
                .on_hover_text("Font colour")
                .clicked()
            {
                out.push(patch(StylePatch {
                    font_color: Some(Some(fc)),
                    ..StylePatch::default()
                }));
            }
            ui.menu_button("▾", |ui| {
                ui.set_min_width(180.0);
                if let Some(c) = palette(ui, "Automatic") {
                    if let Some(c) = c {
                        self.font_color = c;
                    }
                    out.push(patch(StylePatch {
                        font_color: Some(c),
                        ..StylePatch::default()
                    }));
                }
            })
            .response
            .on_hover_text("Font colour options");
            // Fill colour.
            let fl = self.fill_color;
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 20.0), egui::Sense::click());
            if ui.is_rect_visible(rect) {
                ui.painter()
                    .rect_filled(rect.shrink2(egui::vec2(3.0, 4.0)), 2.0, color32(fl));
            }
            if resp.on_hover_text("Fill colour").clicked() {
                out.push(patch(StylePatch {
                    fill: Some(Some(fl)),
                    ..StylePatch::default()
                }));
            }
            ui.menu_button("▾", |ui| {
                ui.set_min_width(180.0);
                if let Some(c) = palette(ui, "No fill") {
                    if let Some(c) = c {
                        self.fill_color = c;
                    }
                    out.push(patch(StylePatch {
                        fill: Some(c),
                        ..StylePatch::default()
                    }));
                }
            })
            .response
            .on_hover_text("Fill colour options");
            ui.separator();
            // Borders.
            ui.menu_button("Borders", |ui| {
                let line = Border::new(self.border_style, self.border_color);
                for (label, op) in [
                    ("No border", BorderOp::None),
                    ("Outline", BorderOp::Outline),
                    ("All borders", BorderOp::All),
                    ("Inside borders", BorderOp::Inner),
                    ("Left border", BorderOp::Left),
                    ("Right border", BorderOp::Right),
                    ("Top border", BorderOp::Top),
                    ("Bottom border", BorderOp::Bottom),
                ] {
                    if ui.button(label).clicked() {
                        out.push(FormatAction::Borders(op, line));
                        ui.close_menu();
                    }
                }
                ui.separator();
                for (label, s) in [
                    ("Thin line", BorderStyle::Thin),
                    ("Medium line", BorderStyle::Medium),
                    ("Thick line", BorderStyle::Thick),
                    ("Dashed line", BorderStyle::Dashed),
                    ("Dotted line", BorderStyle::Dotted),
                    ("Double line", BorderStyle::Double),
                ] {
                    ui.radio_value(&mut self.border_style, s, label);
                }
                ui.separator();
                ui.menu_button("Line colour", |ui| {
                    if let Some(c) = palette(ui, "Automatic") {
                        self.border_color = c;
                    }
                });
            })
            .response
            .on_hover_text("Borders");
            ui.separator();
            // Alignment.
            for (label, tip, a) in [
                ("L", "Align left", HAlign::Left),
                ("C", "Centre", HAlign::Center),
                ("R", "Align right", HAlign::Right),
            ] {
                if toggle(ui, RichText::new(label), x.halign == a, tip) {
                    out.push(patch(StylePatch {
                        halign: Some(if x.halign == a { HAlign::General } else { a }),
                        ..StylePatch::default()
                    }));
                }
            }
            for (label, tip, a) in [
                ("Top", "Align top", VAlign::Top),
                ("Mid", "Align middle", VAlign::Center),
                ("Bot", "Align bottom", VAlign::Bottom),
            ] {
                if toggle(ui, RichText::new(label).small(), x.valign == a, tip) {
                    out.push(patch(StylePatch {
                        valign: Some(a),
                        ..StylePatch::default()
                    }));
                }
            }
            if toggle(ui, RichText::new("Wrap").small(), x.wrap, "Wrap text") {
                out.push(patch(StylePatch {
                    wrap: Some(!x.wrap),
                    ..StylePatch::default()
                }));
            }
            ui.menu_button(if merged { "Merge*" } else { "Merge" }, |ui| {
                for (label, a) in [
                    (
                        "Merge & Center",
                        FormatAction::Merge(MergeKind::MergeCenter),
                    ),
                    ("Merge Cells", FormatAction::Merge(MergeKind::Merge)),
                    ("Merge Across", FormatAction::Merge(MergeKind::Across)),
                    ("Unmerge Cells", FormatAction::Unmerge),
                ] {
                    if ui.button(label).clicked() {
                        out.push(a);
                        ui.close_menu();
                    }
                }
            })
            .response
            .on_hover_text("Merge cells");
            ui.separator();
            if toggle(
                ui,
                RichText::new("Paint").small(),
                self.painter.is_some(),
                "Format painter: click, then select the cells to format",
            ) {
                out.push(FormatAction::Painter);
            }
            if ui
                .small_button("Clear")
                .on_hover_text("Clear formats")
                .clicked()
            {
                out.push(FormatAction::ClearFormats);
            }
            if ui
                .small_button("More…")
                .on_hover_text(hint("Format Cells", FormatCmd::FormatCells))
                .clicked()
            {
                out.push(FormatAction::OpenDialog);
            }
        });
        // The Custom number-format box (validated before it applies).
        if self.custom_open {
            ui.horizontal(|ui| {
                ui.label("Custom format:");
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.custom)
                        .desired_width(220.0)
                        .hint_text("0.00;[Red]-0.00"),
                );
                let go = ui.button("Apply").clicked()
                    || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if go {
                    match check(&self.custom) {
                        Ok(()) => {
                            out.push(FormatAction::Number(self.custom.clone()));
                            self.custom_open = false;
                            self.custom_err = None;
                        }
                        Err(e) => self.custom_err = Some(e),
                    }
                }
                if ui.button("Cancel").clicked() {
                    self.custom_open = false;
                    self.custom_err = None;
                }
                if let Some(e) = &self.custom_err {
                    ui.colored_label(Color32::from_rgb(200, 40, 40), e);
                }
            });
        }
        out
    }
}

/// The dialog's tabs.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DialogTab {
    Number,
    Alignment,
    Font,
    Border,
    Fill,
}

/// What the dialog asked for this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum DialogOutcome {
    None,
    Apply(Vec<FormatAction>),
    Cancel,
}

/// The Format Cells dialog state: what the active cell had when it opened (`initial`) and
/// what the controls show now. Only what the user changed is applied.
pub struct FormatDialog {
    pub tab: DialogTab,
    pub initial: CellFormat,
    pub cur: CellFormat,
    pub kind: NumFmtKind,
    pub decimals: usize,
    pub custom: String,
    pub custom_err: Option<String>,
    pub merged: bool,
    pub merge: bool,
    pub border_op: Option<BorderOp>,
    pub border_style: BorderStyle,
    pub border_color: Option<[u8; 3]>,
    pub font_name: String,
}

impl FormatDialog {
    pub fn new(fmt: CellFormat, merged: bool, tab: DialogTab) -> FormatDialog {
        let (kind, decimals) = NumFmtKind::detect(fmt.numfmt.as_deref());
        FormatDialog {
            tab,
            initial: fmt.clone(),
            kind,
            decimals,
            custom: fmt.numfmt.clone().unwrap_or_default(),
            custom_err: None,
            merged,
            merge: merged,
            border_op: None,
            border_style: BorderStyle::Thin,
            border_color: None,
            font_name: fmt.xf.font_name.as_deref().unwrap_or_default().to_string(),
            cur: fmt,
        }
    }

    /// The number-format code the Number tab currently describes.
    pub fn code(&self) -> String {
        if self.kind == NumFmtKind::Custom {
            self.custom.clone()
        } else {
            self.kind.code(self.decimals).unwrap_or_default()
        }
    }

    /// The actions that bring the selection to what the controls show: only what differs from
    /// the format the dialog opened with.
    pub fn actions(&self) -> Vec<FormatAction> {
        let (a, b) = (&self.initial.xf, &self.cur.xf);
        let mut p = StylePatch::default();
        macro_rules! diff {
            ($f:ident) => {
                if a.$f != b.$f {
                    p.$f = Some(b.$f.clone());
                }
            };
        }
        diff!(bold);
        diff!(italic);
        diff!(underline);
        diff!(strike);
        diff!(font_size);
        diff!(font_name);
        diff!(font_color);
        diff!(fill);
        diff!(halign);
        diff!(valign);
        diff!(wrap);
        diff!(indent);
        let mut out = Vec::new();
        if !p.is_empty() {
            out.push(FormatAction::Patch(p));
        }
        let code = self.code();
        let was = NumFmtKind::detect(self.initial.numfmt.as_deref());
        let now = (self.kind, self.decimals);
        if code
            != self
                .initial
                .numfmt
                .clone()
                .unwrap_or_else(|| "General".into())
            && (was != now || self.kind == NumFmtKind::Custom)
        {
            out.push(FormatAction::Number(code));
        }
        if let Some(op) = self.border_op {
            out.push(FormatAction::Borders(
                op,
                Border::new(self.border_style, self.border_color),
            ));
        }
        if self.merge != self.merged {
            out.push(if self.merge {
                FormatAction::Merge(MergeKind::Merge)
            } else {
                FormatAction::Unmerge
            });
        }
        out
    }

    /// Draws the dialog body (inside the app's modal). `check` validates custom codes.
    pub fn ui(&mut self, ui: &mut Ui, check: &dyn Fn(&str) -> Result<(), String>) -> DialogOutcome {
        ui.horizontal(|ui| {
            for (t, l) in [
                (DialogTab::Number, "Number"),
                (DialogTab::Alignment, "Alignment"),
                (DialogTab::Font, "Font"),
                (DialogTab::Border, "Border"),
                (DialogTab::Fill, "Fill"),
            ] {
                ui.selectable_value(&mut self.tab, t, l);
            }
        });
        ui.separator();
        match self.tab {
            DialogTab::Number => self.number_tab(ui),
            DialogTab::Alignment => self.alignment_tab(ui),
            DialogTab::Font => self.font_tab(ui),
            DialogTab::Border => self.border_tab(ui),
            DialogTab::Fill => self.fill_tab(ui),
        }
        ui.add_space(8.0);
        let mut out = DialogOutcome::None;
        let (enter, esc) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
            )
        });
        ui.horizontal(|ui| {
            let ok = ui.button("OK");
            let cancel = ui.button("Cancel");
            let typing =
                ui.memory(|m| m.focused().is_some()) && !ok.has_focus() && !cancel.has_focus();
            if ok.clicked() || (enter && !typing) {
                if self.kind == NumFmtKind::Custom {
                    if let Err(e) = check(&self.custom) {
                        self.custom_err = Some(e);
                        self.tab = DialogTab::Number;
                        return;
                    }
                }
                out = DialogOutcome::Apply(self.actions());
            }
            if cancel.clicked() || esc {
                out = DialogOutcome::Cancel;
            }
        });
        out
    }

    fn number_tab(&mut self, ui: &mut Ui) {
        ui.label("Category");
        for k in NumFmtKind::ALL {
            ui.radio_value(&mut self.kind, k, k.label());
        }
        if self.kind.has_decimals() {
            ui.horizontal(|ui| {
                ui.label("Decimal places");
                ui.add(egui::DragValue::new(&mut self.decimals).range(0..=10));
            });
        }
        if self.kind == NumFmtKind::Custom {
            ui.horizontal(|ui| {
                ui.label("Type");
                if ui.text_edit_singleline(&mut self.custom).changed() {
                    self.custom_err = None;
                }
            });
        }
        if let Some(e) = &self.custom_err {
            ui.colored_label(Color32::from_rgb(200, 40, 40), e);
        }
        if self.kind != NumFmtKind::Custom {
            ui.weak(format!("Code: {}", self.code()));
        }
    }

    fn alignment_tab(&mut self, ui: &mut Ui) {
        let x = &mut self.cur.xf;
        egui::Grid::new("fmt-align").num_columns(2).show(ui, |ui| {
            ui.label("Horizontal");
            egui::ComboBox::from_id_salt("fd-h")
                .selected_text(format!("{:?}", x.halign))
                .show_ui(ui, |ui| {
                    for a in [HAlign::General, HAlign::Left, HAlign::Center, HAlign::Right] {
                        ui.selectable_value(&mut x.halign, a, format!("{a:?}"));
                    }
                });
            ui.end_row();
            ui.label("Vertical");
            egui::ComboBox::from_id_salt("fd-v")
                .selected_text(format!("{:?}", x.valign))
                .show_ui(ui, |ui| {
                    for a in [VAlign::Top, VAlign::Center, VAlign::Bottom] {
                        ui.selectable_value(&mut x.valign, a, format!("{a:?}"));
                    }
                });
            ui.end_row();
            ui.label("Indent");
            let mut n = x.indent as u32;
            ui.add(egui::DragValue::new(&mut n).range(0..=15));
            x.indent = n as u8;
            ui.end_row();
        });
        ui.checkbox(&mut x.wrap, "Wrap text");
        ui.checkbox(&mut self.merge, "Merge cells");
    }

    fn font_tab(&mut self, ui: &mut Ui) {
        let x = &mut self.cur.xf;
        egui::Grid::new("fmt-font").num_columns(2).show(ui, |ui| {
            ui.label("Font");
            // Excel's limit for a font name is 31 characters.
            if ui
                .add(egui::TextEdit::singleline(&mut self.font_name).char_limit(31))
                .changed()
            {
                x.font_name = (!self.font_name.trim().is_empty())
                    .then(|| self.font_name.trim().to_string().into());
            }
            ui.end_row();
            ui.label("Size");
            let mut pt = x.size_pt();
            ui.add(egui::DragValue::new(&mut pt).range(1.0..=409.0).speed(0.5));
            let half = (pt * 2.0).round() as u16;
            x.font_size = if half == vg_core::DEFAULT_FONT_HALF_PTS {
                0
            } else {
                half
            };
            ui.end_row();
            ui.label("Underline");
            egui::ComboBox::from_id_salt("fd-u")
                .selected_text(format!("{:?}", x.underline))
                .show_ui(ui, |ui| {
                    for u in [Underline::None, Underline::Single, Underline::Double] {
                        ui.selectable_value(&mut x.underline, u, format!("{u:?}"));
                    }
                });
            ui.end_row();
            ui.label("Colour");
            ui.menu_button(
                RichText::new("■").color(x.font_color.map_or(Color32::BLACK, color32)),
                |ui| {
                    if let Some(c) = palette(ui, "Automatic") {
                        x.font_color = c;
                    }
                },
            );
            ui.end_row();
        });
        ui.checkbox(&mut x.bold, "Bold");
        ui.checkbox(&mut x.italic, "Italic");
        ui.checkbox(&mut x.strike, "Strikethrough");
    }

    fn border_tab(&mut self, ui: &mut Ui) {
        ui.label("Presets");
        ui.horizontal(|ui| {
            for (l, op) in [
                ("None", BorderOp::None),
                ("Outline", BorderOp::Outline),
                ("Inside", BorderOp::Inner),
                ("All", BorderOp::All),
            ] {
                ui.selectable_value(&mut self.border_op, Some(op), l);
            }
        });
        ui.horizontal(|ui| {
            for (l, op) in [
                ("Left", BorderOp::Left),
                ("Right", BorderOp::Right),
                ("Top", BorderOp::Top),
                ("Bottom", BorderOp::Bottom),
            ] {
                ui.selectable_value(&mut self.border_op, Some(op), l);
            }
        });
        ui.label("Line");
        ui.horizontal_wrapped(|ui| {
            for (l, s) in [
                ("Thin", BorderStyle::Thin),
                ("Medium", BorderStyle::Medium),
                ("Thick", BorderStyle::Thick),
                ("Dashed", BorderStyle::Dashed),
                ("Dotted", BorderStyle::Dotted),
                ("Double", BorderStyle::Double),
                ("Hair", BorderStyle::Hair),
            ] {
                ui.selectable_value(&mut self.border_style, s, l);
            }
        });
        ui.menu_button(
            RichText::new("Colour ■").color(self.border_color.map_or(Color32::BLACK, color32)),
            |ui| {
                if let Some(c) = palette(ui, "Automatic") {
                    self.border_color = c;
                }
            },
        );
    }

    fn fill_tab(&mut self, ui: &mut Ui) {
        let x = &mut self.cur.xf;
        ui.label("Background colour");
        if let Some(c) = palette(ui, "No colour") {
            x.fill = c;
        }
        ui.horizontal(|ui| {
            ui.label("Selected:");
            match x.fill {
                Some(c) => {
                    ui.label(RichText::new("■■■").color(color32(c)));
                }
                None => {
                    ui.label("none");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_round_trip_through_their_codes() {
        for k in NumFmtKind::ALL {
            let Some(code) = k.code(2) else { continue };
            let (back, d) = NumFmtKind::detect(Some(&code));
            assert_eq!(back, k, "{code}");
            if k.has_decimals() {
                assert_eq!(d, 2);
            }
        }
        assert_eq!(NumFmtKind::detect(None).0, NumFmtKind::General);
        assert_eq!(NumFmtKind::detect(Some("0.0")).0, NumFmtKind::Custom);
        assert_eq!(NumFmtKind::detect(Some("0%")), (NumFmtKind::Percentage, 0));
    }

    #[test]
    fn every_category_code_is_a_valid_format() {
        let doc = vg_doc::Document::new_empty(std::sync::Arc::new(vg_core::NoopNotifier));
        for k in NumFmtKind::ALL {
            for d in [0usize, 2, 5] {
                let Some(code) = k.code(d) else { continue };
                assert!(doc.check_numfmt(&code).is_ok(), "{} {d}: {code}", k.label());
            }
        }
    }

    #[test]
    fn toggles_flip_the_active_cells_state() {
        let mut f = CellFormat::default();
        let p = toggle_patch(FormatCmd::Bold, &f).unwrap();
        assert_eq!(p.bold, Some(true));
        f.xf.bold = true;
        assert_eq!(toggle_patch(FormatCmd::Bold, &f).unwrap().bold, Some(false));
        assert_eq!(
            toggle_patch(FormatCmd::Underline, &f).unwrap().underline,
            Some(Underline::Single)
        );
        f.xf.underline = Underline::Double;
        assert_eq!(
            toggle_patch(FormatCmd::Underline, &f).unwrap().underline,
            Some(Underline::None)
        );
        assert!(toggle_patch(FormatCmd::FormatCells, &f).is_none());
    }

    #[test]
    fn dialog_applies_only_what_changed() {
        let mut d = FormatDialog::new(CellFormat::default(), false, DialogTab::Number);
        assert!(d.actions().is_empty());
        d.cur.xf.bold = true;
        d.cur.xf.fill = Some([1, 2, 3]);
        d.kind = NumFmtKind::Percentage;
        d.decimals = 1;
        d.border_op = Some(BorderOp::Outline);
        d.merge = true;
        let a = d.actions();
        assert_eq!(a.len(), 4, "{a:?}");
        match &a[0] {
            FormatAction::Patch(p) => {
                assert_eq!(p.bold, Some(true));
                assert_eq!(p.fill, Some(Some([1, 2, 3])));
                assert!(p.italic.is_none(), "untouched attributes are not applied");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(a[1], FormatAction::Number("0.0%".into()));
        assert!(matches!(a[2], FormatAction::Borders(BorderOp::Outline, _)));
        assert_eq!(a[3], FormatAction::Merge(MergeKind::Merge));
    }

    #[test]
    fn shortcut_categories() {
        assert_eq!(
            NumFmtKind::of_shortcut(FormatCmd::Percent),
            Some((NumFmtKind::Percentage, 0))
        );
        assert_eq!(NumFmtKind::of_shortcut(FormatCmd::Bold), None);
    }
}
