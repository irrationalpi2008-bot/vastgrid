//! External workbook links in an opened XLSX (`[1]Sheet1!A1`): formulas recalculate from the
//! cache the file holds for the linked workbook, show the linked file's name, accept it when
//! typed, survive structural edits untouched and are written back as they were stored.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, Col, NoopNotifier, SheetId};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn open(path: &Path) -> Document {
    Document::open(path, Arc::new(NoopNotifier)).unwrap()
}

fn text(doc: &Document, sheet: SheetId, row: u64, col: Col) -> String {
    let g = doc.grid(sheet);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

/// Polls the document until `cond` holds (panics after 30 s with `what`).
fn wait(doc: &mut Document, what: &str, mut cond: impl FnMut(&Document) -> bool) {
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() && cond(doc) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until `sheet!(row, col)` shows `want`.
fn expect(doc: &mut Document, sheet: SheetId, row: u64, col: Col, want: &str) {
    let mut last = String::new();
    let start = Instant::now();
    loop {
        doc.poll();
        if !doc.is_recalculating() {
            last = text(doc, sheet, row, col);
            if last == want {
                return;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "cell {sheet:?} ({row},{col}): want {want:?}, still {last:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Opens and waits until the stored formulas are registered (and anything that kicked off
/// has finished recalculating).
fn open_ready(path: &Path) -> Document {
    let mut doc = open(path);
    wait(&mut doc, "source formulas registered", |d| {
        d.source_formulas_ready()
    });
    // Let a recalculation that registration may have asked for start and finish.
    for _ in 0..5 {
        doc.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    wait(&mut doc, "settled", |_| true);
    doc
}

fn wait_job(doc: &mut Document, id: JobId) -> JobResult {
    let start = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    return result;
                }
            }
        }
        assert!(start.elapsed() < Duration::from_secs(60), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn save_xlsx(doc: &mut Document, path: &Path) {
    let id = doc.save(path, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

fn set(doc: &mut Document, sheet: SheetId, row: u64, col: Col, input: &str) {
    doc.set_cell(sheet, row, col, input).unwrap();
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/external_link.xlsx")
}

fn raw(path: &Path, name: &str) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let mut z = zip::ZipArchive::new(f).ok()?;
    let mut e = z.by_name(name).ok()?;
    let mut v = Vec::new();
    e.read_to_end(&mut v).ok()?;
    Some(v)
}

fn edit_text(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

#[test]
fn stored_external_formulas_show_cached_values_and_the_linked_file_name() {
    let doc = open_ready(&fixture());
    assert_eq!(text(&doc, S0, 0, 1), "20");
    assert_eq!(text(&doc, S0, 0, 2), "40");
    assert_eq!(text(&doc, S0, 1, 1), "30");
    // The formula bar shows the file, with its folder, as Excel does.
    assert_eq!(
        edit_text(&doc, 0, 1),
        "='C:\\data\\[Book2.xlsx]Sheet1'!A1*2"
    );
    assert_eq!(
        edit_text(&doc, 1, 0),
        "='C:\\data\\[Book2.xlsx]My Sheet'!A1&\"!\""
    );
    assert_eq!(edit_text(&doc, 0, 3), "='C:\\data\\Book2.xlsx'!Rate*A1");
    // They are registered with the engine, not left as unsupported.
    assert!(
        doc.formulas_not_recalculated().is_empty(),
        "{:?}",
        doc.formulas_not_recalculated()
    );
}

#[test]
fn external_formulas_recalculate_from_the_cache_when_local_cells_change() {
    let mut doc = open_ready(&fixture());
    // C1 = SUM(cache A1:B2) + A1 = (10+1+20+4) + 5; D1 = Rate(0.25) * A1.
    set(&mut doc, S0, 0, 0, "7");
    expect(&mut doc, S0, 0, 2, "42");
    expect(&mut doc, S0, 0, 3, "1.75");
    // B1 reads only the cache: unchanged by local edits.
    expect(&mut doc, S0, 0, 1, "20");
}

#[test]
fn typed_formulas_use_the_cache_and_accept_the_file_name_of_an_existing_link() {
    let mut doc = open_ready(&fixture());
    set(&mut doc, S0, 3, 0, "=[1]Sheet1!A2*3");
    expect(&mut doc, S0, 3, 0, "60");
    // As Excel shows it, with or without the folder.
    set(&mut doc, S0, 4, 0, "='C:\\data\\[Book2.xlsx]Sheet1'!A1+1");
    expect(&mut doc, S0, 4, 0, "11");
    set(&mut doc, S0, 5, 0, "=[book2.xlsx]Sheet1!B2*2");
    expect(&mut doc, S0, 5, 0, "8");
    // Stored as `[n]`, shown with the file name.
    assert_eq!(
        edit_text(&doc, 5, 0),
        "='C:\\data\\[Book2.xlsx]Sheet1'!B2*2"
    );
    // Typing never creates a link.
    assert!(doc.set_cell(S0, 6, 0, "=[Other.xlsx]Sheet1!A1").is_err());
    // A range, a name and an unknown sheet of the linked book.
    set(&mut doc, S0, 6, 0, "=SUM([1]Sheet1!A1:A3)");
    expect(&mut doc, S0, 6, 0, "30.25");
    set(&mut doc, S0, 7, 0, "=[1]Nope!A1");
    expect(&mut doc, S0, 7, 0, "#REF!");
}

#[test]
fn structural_edits_do_not_touch_external_references() {
    let mut doc = open_ready(&fixture());
    doc.insert_rows(S0, 0, 2).unwrap();
    wait(&mut doc, "inserted", |_| true);
    // The formulas moved down two rows; what they read in the other workbook did not.
    assert_eq!(
        edit_text(&doc, 2, 1),
        "='C:\\data\\[Book2.xlsx]Sheet1'!A1*2"
    );
    assert_eq!(
        edit_text(&doc, 2, 2),
        "=SUM('C:\\data\\[Book2.xlsx]Sheet1'!A1:B2)+A3"
    );
    doc.insert_cols(S0, 0, 1).unwrap();
    wait(&mut doc, "inserted", |_| true);
    assert_eq!(
        edit_text(&doc, 2, 2),
        "='C:\\data\\[Book2.xlsx]Sheet1'!A1*2"
    );
    set(&mut doc, S0, 2, 1, "9");
    expect(&mut doc, S0, 2, 3, "44");
}

#[test]
fn save_keeps_links_and_writes_formulas_back_as_stored() {
    let mut doc = open_ready(&fixture());
    set(&mut doc, S0, 0, 0, "7");
    set(&mut doc, S0, 3, 0, "=[Book2.xlsx]Sheet1!A2");
    expect(&mut doc, S0, 3, 0, "20");
    let dir = std::env::temp_dir().join(format!("vg-ext-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.xlsx");
    save_xlsx(&mut doc, &out);
    let src = fixture();
    for name in [
        "xl/externalLinks/externalLink1.xml",
        "xl/externalLinks/_rels/externalLink1.xml.rels",
    ] {
        assert_eq!(
            raw(&out, name),
            raw(&src, name),
            "{name} is carried over byte for byte"
        );
    }
    let sheet = String::from_utf8(raw(&out, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(sheet.contains("<f>[1]Sheet1!A1*2</f>"), "{sheet}");
    assert!(
        sheet.contains("<f>[1]Sheet1!A2</f>"),
        "typed file name saved as [1]: {sheet}"
    );
    let ct = String::from_utf8(raw(&out, "[Content_Types].xml").unwrap()).unwrap();
    assert!(ct.contains("/xl/externalLinks/externalLink1.xml"), "{ct}");
    let wb = String::from_utf8(raw(&out, "xl/workbook.xml").unwrap()).unwrap();
    assert!(wb.contains("<externalReference "), "{wb}");
    // Reopened: same cached values, still live.
    let mut again = open_ready(&out);
    assert_eq!(text(&again, S0, 0, 1), "20");
    set(&mut again, S0, 0, 0, "8");
    expect(&mut again, S0, 0, 3, "2");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_formula_bar_text_of_a_name_in_a_linked_file_reads_back() {
    let mut doc = open_ready(&fixture());
    let shown = edit_text(&doc, 0, 3);
    assert_eq!(shown, "='C:\\data\\Book2.xlsx'!Rate*A1");
    // Confirming it unchanged stores the same formula (it used to stop parsing).
    set(&mut doc, S0, 0, 3, &shown);
    expect(&mut doc, S0, 0, 3, "1.25");
    assert_eq!(edit_text(&doc, 0, 3), shown);
}

#[test]
fn paste_turns_file_names_into_link_numbers_or_refuses_the_whole_paste() {
    let mut doc = open_ready(&fixture());
    doc.paste_tsv(
        S0,
        (3, 0),
        "=[Book2.xlsx]Sheet1!A2\t=[book2.xlsx]Sheet1!A1+1",
    )
    .unwrap();
    expect(&mut doc, S0, 3, 0, "20");
    expect(&mut doc, S0, 3, 1, "11");
    let dir = std::env::temp_dir().join(format!("vg-ext-p-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.xlsx");
    save_xlsx(&mut doc, &out);
    let sheet = String::from_utf8(raw(&out, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(
        sheet.contains("<f>[1]Sheet1!A2</f>") && sheet.contains("<f>[1]Sheet1!A1+1</f>"),
        "{sheet}"
    );
    assert!(!sheet.contains("Book2.xlsx"), "{sheet}");
    std::fs::remove_dir_all(&dir).ok();
    // A file the workbook has no link to: nothing at all is pasted.
    let before = text(&doc, S0, 5, 0);
    let e = doc.paste_tsv(S0, (5, 0), "7\t=[Nope.xlsx]Sheet1!A1");
    assert!(e.is_err());
    assert_eq!(text(&doc, S0, 5, 0), before);
}

#[test]
fn text_formatted_cells_keep_what_was_typed() {
    let mut doc = open_ready(&fixture());
    let cell = vg_core::CellRange {
        r0: 3,
        c0: 0,
        r1: 3,
        c1: 0,
    };
    doc.set_numfmt(S0, cell, "@").unwrap();
    // No lookup, no error: the text stays as typed.
    doc.set_cell(S0, 3, 0, "=[Nope.xlsx]Sheet1!A1").unwrap();
    assert_eq!(edit_text(&doc, 3, 0), "=[Nope.xlsx]Sheet1!A1");
}
