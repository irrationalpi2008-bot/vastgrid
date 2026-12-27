//! The sheet tabs and the menus' sheet commands: +, rename in the tab, drag, the context menu,
//! the question before a deletion, Unhide, undo, and the warning before a CSV save.
mod common;

use common::keys::chord;
use common::{CpuRenderer, TexStore};
use egui::{pos2, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use vg_app::args::Args;
use vg_app::host::{SaveKind, SheetOp};
use vg_app::keymap::Command;
use vg_app::settings::{Settings, ThemeChoice};
use vg_app::{AppOptions, VastgridApp};

struct Ui {
    h: Harness<'static, VastgridApp>,
    tex: Rc<RefCell<TexStore>>,
    dir: tempfile::TempDir,
}

fn open(file: impl FnOnce(&Path) -> PathBuf) -> Ui {
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path());
    let tex = Rc::new(RefCell::new(TexStore::default()));
    let opts = AppOptions {
        args: Args {
            file: Some(path),
            demo: None,
        },
        settings: Settings {
            theme: ThemeChoice::Light,
            ..Settings::default()
        },
        settings_path: None,
    };
    let h = Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .with_pixels_per_point(1.0)
        .renderer(CpuRenderer(tex.clone()))
        .build_state(
            |ctx, app: &mut VastgridApp| app.ui(ctx),
            VastgridApp::new(opts),
        );
    let mut ui = Ui { h, tex, dir };
    common::wait::settle(&mut ui.h);
    ui
}

/// `data.csv` with two rows, and two more sheets.
fn three() -> Ui {
    let mut ui = open(|d| {
        let p = d.join("data.csv");
        std::fs::write(&p, "a,b\n1,2\n").unwrap();
        p
    });
    ui.press("Insert sheet");
    ui.press("Insert sheet");
    assert_eq!(ui.tabs(), ["data", "Sheet2", "Sheet3"]);
    ui
}

impl Ui {
    fn button(&mut self, p: Pos2, button: PointerButton, pressed: bool) {
        let input = self.h.input_mut();
        input.events.push(Event::PointerMoved(p));
        input.events.push(Event::PointerButton {
            pos: p,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        });
        self.h.step();
    }

    fn click(&mut self, p: Pos2, button: PointerButton) {
        self.button(p, button, true);
        self.button(p, button, false);
        self.h.step();
    }

    /// A click a frame: slower ones are two clicks.
    fn double_click(&mut self, p: Pos2) {
        for _ in 0..2 {
            let events = &mut self.h.input_mut().events;
            events.push(Event::PointerMoved(p));
            for pressed in [true, false] {
                events.push(Event::PointerButton {
                    pos: p,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            self.h.step();
        }
    }

    fn press(&mut self, label: &str) {
        self.h.get_by_label(label).click();
        self.h.run_steps(4);
    }

    fn tab(&self, name: &str) -> Pos2 {
        let b = self.h.get_by_label(name).raw_bounds().expect("bounds");
        pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
    }

    fn key(&mut self, k: Key) {
        self.h.press_key(k);
        self.h.run_steps(4);
    }

    fn undo(&mut self) {
        self.h
            .press_key_modifiers(chord(Key::Z, Command::Undo), Key::Z);
        self.h.run_steps(4);
    }

    fn menu(&mut self, menu: &str, item: &str) {
        self.h.get_all_by_label(menu).next().expect("menu").click();
        self.h.run_steps(2);
        self.press(item);
    }

    fn tabs(&self) -> Vec<String> {
        let h = self.h.state().host().unwrap();
        h.sheets().into_iter().map(|t| t.name).collect()
    }

    fn active(&self) -> String {
        let h = self.h.state().host().unwrap();
        let tabs = h.sheets();
        let t = tabs.iter().find(|t| t.id == h.active_sheet());
        t.expect("the active sheet has a tab").name.clone()
    }

    /// Replaces the name in the open tab field.
    fn type_name(&mut self, name: &str) {
        self.h.run_steps(3);
        assert!(self.h.state().tabs.renaming());
        self.h
            .input_mut()
            .events
            .push(Event::Text(name.to_string()));
        self.h.run_steps(2);
    }

    fn put(&mut self, text: &str) {
        let host = self.h.state_mut().host_mut().unwrap();
        host.set_cell(0, 0, text).unwrap();
        self.h.run_steps(2);
    }
}

#[test]
fn double_click_renames_in_the_tab() {
    let mut ui = three();
    assert_eq!(ui.active(), "Sheet3");
    let p = ui.tab("Sheet2");
    ui.double_click(p);
    assert_eq!(ui.active(), "Sheet2");
    ui.type_name("Costs");
    ui.key(Key::Enter);
    assert_eq!(ui.tabs(), ["data", "Costs", "Sheet3"]);
    assert!(!ui.h.state().tabs.renaming());

    // A name that will not do is refused with a message, and can be corrected.
    ui.menu("Format", "Rename Sheet");
    ui.type_name("a/b");
    ui.key(Key::Enter);
    assert!(ui.h.state().tabs.renaming());
    assert!(ui.h.state().toast_texts()[0].contains("cannot contain"));
    ui.type_name("DATA");
    ui.key(Key::Enter);
    let toasts = ui.h.state().toast_texts();
    assert!(toasts.iter().any(|t| t.contains("already")), "{toasts:?}");
    ui.key(Key::Escape);
    assert!(!ui.h.state().tabs.renaming());
    assert_eq!(ui.tabs(), ["data", "Costs", "Sheet3"]);
    ui.h.run_steps(4);
    ui.undo();
    assert_eq!(ui.tabs(), ["data", "Sheet2", "Sheet3"]);
}

#[test]
fn a_tab_is_dragged_to_its_new_place() {
    let mut ui = three();
    let (from, to) = (ui.tab("data"), ui.tab("Sheet3"));
    ui.button(from, PointerButton::Primary, true);
    for i in 1..=6 {
        let p = from + (to - from) * (i as f32 / 6.0) + egui::vec2(3.0, 0.0);
        ui.h.input_mut().events.push(Event::PointerMoved(p));
        ui.h.step();
    }
    assert_eq!(ui.tabs(), ["data", "Sheet2", "Sheet3"], "not dropped yet");
    ui.button(to + egui::vec2(3.0, 0.0), PointerButton::Primary, false);
    ui.h.run_steps(3);
    assert_eq!(ui.tabs(), ["Sheet2", "Sheet3", "data"]);
    ui.menu("Format", "Move Sheet Left");
    // The dragged sheet was not switched to: the active one moved.
    assert_eq!(ui.active(), "Sheet3");
    assert_eq!(ui.tabs(), ["Sheet3", "Sheet2", "data"]);
}

#[test]
fn deleting_asks_when_there_is_data() {
    let mut ui = three();
    // Empty: gone at once.
    ui.menu("Edit", "Delete Sheet");
    assert_eq!(ui.tabs(), ["data", "Sheet2"]);
    assert_eq!(ui.active(), "Sheet2");
    ui.put("7");
    let p = ui.tab("Sheet2");
    ui.click(p, PointerButton::Secondary);
    ui.h.run_steps(2);
    ui.press("Delete Sheet");
    assert_eq!(ui.tabs().len(), 2, "asked first");
    ui.press("Cancel");
    assert_eq!(ui.tabs().len(), 2);
    ui.menu("Edit", "Delete Sheet");
    ui.press("Delete");
    assert_eq!(ui.tabs(), ["data"]);
    assert_eq!(ui.active(), "data");
    // The last one stays: the item is off.
    ui.menu("Edit", "Delete Sheet");
    assert_eq!(ui.tabs(), ["data"]);
    ui.key(Key::Escape);
    ui.h.run_steps(4);
    let c = pos2(300.0, 250.0);
    ui.click(c, PointerButton::Primary);
    ui.undo();
    assert_eq!(ui.tabs(), ["data", "Sheet2"]);
    assert_eq!(ui.active(), "Sheet2", "undo shows what came back");
    let g = ui.h.state().host().unwrap().grid();
    assert_eq!(g.edit_text(0, 0), "7");
}

#[test]
fn hide_and_unhide() {
    let mut ui = three();
    ui.menu("Format", "Hide Sheet");
    assert_eq!(ui.tabs(), ["data", "Sheet2"]);
    assert_eq!(ui.active(), "Sheet2");
    ui.menu("Format", "Unhide Sheet…");
    ui.press("Sheet3");
    assert_eq!(ui.tabs(), ["data", "Sheet2", "Sheet3"]);
    assert_eq!(ui.active(), "Sheet3");
    assert!(!ui.h.state().tabs.unhide);
}

#[test]
fn a_csv_save_warns_about_the_other_sheets() {
    let ui = three();
    let lost = |ui: &Ui, k| ui.h.state().host().unwrap().dropped_before_save(k).unwrap();
    let l = lost(&ui, SaveKind::Csv);
    assert!(
        l.iter()
            .any(|x| x.contains("only \"Sheet3\"") && x.contains("\"data\"")),
        "{l:?}"
    );
    assert!(lost(&ui, SaveKind::Xlsx).is_empty());
}

#[test]
fn saving_after_moves_and_deletes_keeps_the_sheet_shown() {
    let mut ui = three();
    ui.put("last");
    let ids: Vec<u32> = {
        let h = ui.h.state().host().unwrap();
        h.sheets().iter().map(|t| t.id).collect()
    };
    let out = ui.dir.path().join("out.xlsx");
    let host = ui.h.state_mut().host_mut().unwrap();
    host.sheet_op(SheetOp::Delete(ids[1])).unwrap();
    host.sheet_op(SheetOp::Move(ids[2], 0)).unwrap();
    host.save(&out, SaveKind::Xlsx);
    common::wait::until(&mut ui.h, "the save", |a: &VastgridApp| {
        a.toast_texts().iter().any(|t| t.starts_with("Saved"))
    });
    common::wait::settle(&mut ui.h);
    assert_eq!(ui.tabs(), ["Sheet3", "data"]);
    assert_eq!(ui.active(), "Sheet3");
    // The grid reads the saved file's sheet, and edits reach it.
    ui.put("again");
    let svc = ui.h.state().service().unwrap().model();
    assert_eq!(svc.edit_text(0, 0), "again");
}

#[test]
fn duplicating_shows_the_copy() {
    let mut ui = three();
    ui.put("one");
    ui.menu("Format", "Duplicate Sheet");
    common::wait::settle(&mut ui.h);
    assert_eq!(ui.tabs(), ["data", "Sheet2", "Sheet3", "Sheet3 (2)"]);
    assert_eq!(ui.active(), "Sheet3 (2)");
    let cell = |ui: &Ui| ui.h.state().service().unwrap().model().edit_text(0, 0);
    assert_eq!(cell(&ui), "one");
    ui.put("two");
    assert_eq!(cell(&ui), "two");
    let host = ui.h.state_mut().host_mut().unwrap();
    let id = host.sheets()[2].id;
    assert!(host.set_active_sheet(id));
    ui.h.run_steps(2);
    let host = ui.h.state().host().unwrap();
    assert_eq!(host.active_sheet(), id);
    assert_eq!(cell(&ui), "one");
}

/// The question names a sheet by the id it had before the save.
#[test]
fn a_save_that_renumbers_the_sheets_closes_the_question() {
    let mut ui = three();
    ui.put("last");
    let id = ui.h.state().host().unwrap().active_sheet();
    let host = ui.h.state_mut().host_mut().unwrap();
    host.sheet_op(SheetOp::Move(id, 0)).unwrap();
    ui.h.run_steps(2);
    ui.menu("Edit", "Delete Sheet");
    assert!(ui.h.state().tabs.modal_open());
    let out = ui.dir.path().join("out.xlsx");
    let host = ui.h.state_mut().host_mut().unwrap();
    host.save(&out, SaveKind::Xlsx);
    common::wait::until(&mut ui.h, "the save", |a: &VastgridApp| {
        a.toast_texts().iter().any(|t| t.starts_with("Saved"))
    });
    common::wait::settle(&mut ui.h);
    assert!(!ui.h.state().tabs.modal_open());
    assert_eq!(ui.tabs(), ["Sheet3", "data", "Sheet2"]);
}

/// Writes the strip as a picture when `VG_SHEETS_PNG` names a file (to look at it).
#[test]
fn the_strip_can_be_drawn() {
    let mut ui = three();
    let p = ui.tab("Sheet2");
    ui.click(p, PointerButton::Secondary);
    ui.h.run_steps(3);
    let img = common::render(&ui.h, &ui.tex);
    if let Ok(f) = std::env::var("VG_SHEETS_PNG") {
        std::fs::write(f, common::encode_png(&img)).unwrap();
    }
}
