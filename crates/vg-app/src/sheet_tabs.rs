//! The sheet tabs above the status bar: click to switch, double-click to rename, drag to
//! reorder, right-click for a menu, + for a new sheet. Also the dialogs that ask before a sheet
//! with data is deleted and list the hidden sheets. The document does the work and the checks
//! ([`crate::host::SheetOp`]).
use crate::host::{SheetOp, SheetTab};
use egui::{Align2, Context, Key, RichText, Sense, Stroke, TextEdit, Ui};

/// A command on the sheets, as the menus have it: it acts on the active sheet.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SheetCmd {
    Insert,
    /// Opens the name in the tab for editing.
    Rename,
    /// A copy next to it.
    Duplicate,
    MoveLeft,
    MoveRight,
    Hide,
    /// Lists the hidden sheets.
    Unhide,
    /// Asks first when the sheet has data.
    Delete,
}

impl SheetCmd {
    /// Every command, in menu order.
    pub const ALL: [SheetCmd; 8] = [
        SheetCmd::Insert,
        SheetCmd::Rename,
        SheetCmd::Duplicate,
        SheetCmd::MoveLeft,
        SheetCmd::MoveRight,
        SheetCmd::Hide,
        SheetCmd::Unhide,
        SheetCmd::Delete,
    ];

    /// Menu label.
    pub fn label(self) -> &'static str {
        match self {
            SheetCmd::Insert => "Insert Sheet",
            SheetCmd::Rename => "Rename Sheet",
            SheetCmd::Duplicate => "Duplicate Sheet",
            SheetCmd::MoveLeft => "Move Sheet Left",
            SheetCmd::MoveRight => "Move Sheet Right",
            SheetCmd::Hide => "Hide Sheet",
            SheetCmd::Unhide => "Unhide Sheet…",
            SheetCmd::Delete => "Delete Sheet",
        }
    }

    /// Whether the command can run on the sheet `s` describes.
    pub fn enabled(self, s: &SheetsState) -> bool {
        s.editable
            && match self {
                SheetCmd::Insert | SheetCmd::Rename | SheetCmd::Duplicate => true,
                SheetCmd::MoveLeft => s.at > 0,
                SheetCmd::MoveRight => s.at + 1 < s.visible,
                SheetCmd::Hide | SheetCmd::Delete => s.visible > 1,
                SheetCmd::Unhide => s.hidden > 0,
            }
    }
}

/// What the enabled marks of the sheet commands depend on.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SheetsState {
    /// The document lets its sheets be changed.
    pub editable: bool,
    /// Tabs shown.
    pub visible: usize,
    /// Hidden sheets that can be shown again.
    pub hidden: usize,
    /// Position of the sheet among the tabs shown.
    pub at: usize,
}

/// What the user asked for in a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabEvent {
    Switch(u32),
    /// Run a command on this sheet.
    Cmd(SheetCmd, u32),
    Do(SheetOp),
}

/// A sheet name being typed in its tab.
struct Rename {
    id: u32,
    text: String,
    /// The field has not got the focus yet.
    focus: bool,
}

/// The state of the tab strip and its dialogs.
#[derive(Default)]
pub struct SheetTabs {
    rename: Option<Rename>,
    /// The tab being dragged.
    drag: Option<u32>,
    /// The sheet to delete, once confirmed.
    pub confirm_delete: Option<SheetTab>,
    /// The Unhide window is open.
    pub unhide: bool,
}

impl SheetTabs {
    /// A dialog of the strip is open.
    pub fn modal_open(&self) -> bool {
        self.confirm_delete.is_some() || self.unhide
    }

    /// Whether a tab's name is being edited.
    pub fn renaming(&self) -> bool {
        self.rename.is_some()
    }

    /// Opens the name of `tab` for editing.
    pub fn start_rename(&mut self, tab: &SheetTab) {
        self.rename = Some(Rename {
            id: tab.id,
            text: tab.name.clone(),
            focus: true,
        });
    }

    /// The strip. `check` says what is wrong with a name typed for a sheet; `error` gets the
    /// message to show.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        tabs: &[SheetTab],
        active: u32,
        state: &SheetsState,
        check: &dyn Fn(u32, &str) -> Result<(), String>,
        error: &mut Option<String>,
    ) -> Vec<TabEvent> {
        let mut out = Vec::new();
        let ctx = ui.ctx().clone();
        crate::a11y::set_tab_list(&ctx, ui.id(), "Sheets");
        let mut rects = Vec::with_capacity(tabs.len());
        for (i, t) in tabs.iter().enumerate() {
            if self.rename.as_ref().is_some_and(|r| r.id == t.id) {
                let r = self.name_field(ui, t, check, error, &mut out);
                rects.push(r);
                continue;
            }
            let sense = if state.editable {
                Sense::click_and_drag()
            } else {
                Sense::click()
            };
            let r = ui
                .push_id(("sheet-tab", t.id), |ui| {
                    ui.selectable_label(t.id == active, &t.name)
                })
                .inner
                .interact(sense);
            crate::a11y::set_tab(&ctx, r.id, t.id == active);
            rects.push(r.rect);
            if r.clicked() || r.secondary_clicked() {
                out.push(TabEvent::Switch(t.id));
            }
            if !state.editable {
                continue;
            }
            if r.double_clicked() {
                self.start_rename(t);
            }
            if r.drag_started() {
                self.drag = Some(t.id);
            }
            let here = SheetsState { at: i, ..*state };
            r.context_menu(|ui| {
                for c in SheetCmd::ALL {
                    if matches!(c, SheetCmd::MoveLeft | SheetCmd::Hide | SheetCmd::Delete) {
                        ui.separator();
                    }
                    let b = ui.add_enabled(c.enabled(&here), egui::Button::new(c.label()));
                    if b.clicked() {
                        ui.close_menu();
                        out.push(TabEvent::Cmd(c, t.id));
                    }
                }
            });
        }
        if state.editable {
            let plus = ui.button("+").on_hover_text("Insert sheet");
            crate::a11y::set_label(&ctx, plus.id, "Insert sheet");
            if plus.clicked() {
                out.push(TabEvent::Cmd(SheetCmd::Insert, active));
            }
        }
        self.dragging(ui, tabs, &rects, &mut out);
        out
    }

    /// The tab whose name is being typed. Enter and leaving the field rename, Esc does not. A
    /// name that will not do keeps the field open after Enter.
    fn name_field(
        &mut self,
        ui: &mut Ui,
        t: &SheetTab,
        check: &dyn Fn(u32, &str) -> Result<(), String>,
        error: &mut Option<String>,
        out: &mut Vec<TabEvent>,
    ) -> egui::Rect {
        let Some(mut e) = self.rename.take() else {
            return egui::Rect::NOTHING;
        };
        let id = egui::Id::new("sheet-rename");
        let width = 24.0 + 8.0 * e.text.chars().count().clamp(6, 31) as f32;
        let r = ui.add(
            TextEdit::singleline(&mut e.text)
                .id(id)
                .desired_width(width),
        );
        crate::a11y::set_label(ui.ctx(), r.id, "Sheet name");
        if e.focus {
            // Repeat until it sticks; the whole name is selected, as in Excel.
            r.request_focus();
            r.scroll_to_me(None);
            let mut st = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            let all = egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(e.text.chars().count()),
            );
            st.cursor.set_char_range(Some(all));
            st.store(ui.ctx(), id);
            e.focus = !r.has_focus();
            self.rename = Some(e);
            return r.rect;
        }
        let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        if esc {
            return r.rect;
        }
        if !(enter || r.lost_focus()) {
            self.rename = Some(e);
            return r.rect;
        }
        if e.text != t.name {
            match check(t.id, &e.text) {
                Ok(()) => out.push(TabEvent::Do(SheetOp::Rename(t.id, e.text))),
                Err(why) => {
                    *error = Some(why);
                    if enter {
                        e.focus = true;
                        self.rename = Some(e);
                    }
                }
            }
        }
        r.rect
    }

    /// Marks where a dragged tab would go, and moves it there when it is dropped.
    fn dragging(
        &mut self,
        ui: &Ui,
        tabs: &[SheetTab],
        rects: &[egui::Rect],
        out: &mut Vec<TabEvent>,
    ) {
        let Some(id) = self.drag else { return };
        let (Some(from), Some(p)) = (
            tabs.iter().position(|t| t.id == id),
            ui.input(|i| i.pointer.latest_pos()),
        ) else {
            self.drag = None;
            return;
        };
        let to = drop_position(rects, from, p.x);
        if ui.input(|i| i.key_pressed(Key::Escape)) {
            self.drag = None;
            return;
        }
        if ui.input(|i| i.pointer.any_released()) {
            self.drag = None;
            if to != from {
                out.push(TabEvent::Do(SheetOp::Move(id, to)));
            }
            return;
        }
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        if to != from {
            if let Some(r) = rects.get(to) {
                let x = if to < from { r.left() } else { r.right() };
                let stroke = Stroke::new(2.0_f32, ui.visuals().selection.stroke.color);
                ui.painter().vline(x, r.y_range(), stroke);
            }
        }
        ui.ctx().request_repaint();
    }

    /// The question before a deletion, and the Unhide window. `hidden`: the sheets it lists.
    pub fn dialogs(&mut self, ctx: &Context, hidden: &[SheetTab]) -> Option<SheetOp> {
        let mut op = None;
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        if let Some(t) = &self.confirm_delete {
            let mut close = esc;
            egui::Modal::new(egui::Id::new("delete-sheet")).show(ctx, |ui| {
                ui.set_width(340.0);
                ui.heading(format!("Delete \"{}\"?", t.name));
                ui.label(
                    "The sheet has data. Everything on it is deleted, and formulas that refer to \
                     it become #REF!. Undo brings it back until the file is saved.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        op = Some(SheetOp::Delete(t.id));
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.confirm_delete = None;
            }
        }
        if self.unhide {
            let mut open = true;
            egui::Window::new("Unhide Sheet")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 80.0))
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(RichText::new("Show this sheet again:").weak());
                    for t in hidden {
                        if ui.button(&t.name).clicked() {
                            op = Some(SheetOp::Unhide(t.id));
                        }
                    }
                });
            self.unhide = open && !esc && op.is_none() && !hidden.is_empty();
        }
        op
    }
}

/// The position a tab dragged from position `from` to `x` gets among the tabs at `rects`: it
/// passes a tab once it is over that one's middle.
fn drop_position(rects: &[egui::Rect], from: usize, x: f32) -> usize {
    let left = rects[..from].iter().filter(|r| r.center().x <= x).count();
    if left < from {
        return left;
    }
    let right = rects.iter().skip(from + 1).filter(|r| r.center().x < x);
    from + right.count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dragged_tab_passes_the_middle_of_others() {
        let rects: Vec<_> = (0..4)
            .map(|i| {
                let x = i as f32 * 100.0;
                egui::Rect::from_min_max(egui::pos2(x, 0.0), egui::pos2(x + 100.0, 20.0))
            })
            .collect();
        for (from, x, to) in [
            (1, 150.0, 1),
            (1, 60.0, 1),
            (1, 40.0, 0),
            (1, -50.0, 0),
            (1, 240.0, 1),
            (1, 260.0, 2),
            (1, 999.0, 3),
            (3, 120.0, 1),
            (0, 10.0, 0),
        ] {
            assert_eq!(drop_position(&rects, from, x), to, "{from} to {x}");
        }
    }

    #[test]
    fn commands_need_what_they_act_on() {
        let one = SheetsState {
            editable: true,
            visible: 1,
            hidden: 0,
            at: 0,
        };
        let on = |s: &SheetsState| -> Vec<SheetCmd> {
            SheetCmd::ALL.into_iter().filter(|c| c.enabled(s)).collect()
        };
        assert_eq!(
            on(&one),
            [SheetCmd::Insert, SheetCmd::Rename, SheetCmd::Duplicate]
        );
        assert!(on(&SheetsState::default()).is_empty());
        let mid = SheetsState {
            visible: 3,
            hidden: 1,
            at: 1,
            ..one
        };
        assert_eq!(on(&mid), SheetCmd::ALL);
        assert!(!SheetCmd::MoveRight.enabled(&SheetsState { at: 2, ..mid }));
        assert!(!SheetCmd::MoveLeft.enabled(&SheetsState { at: 0, ..mid }));
    }
}
