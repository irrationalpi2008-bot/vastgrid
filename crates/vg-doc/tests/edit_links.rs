//! Edit Links: list the links of an opened XLSX, update their cached values from the linked
//! file, re-point them and break them; what is saved and what is never touched.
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
    // A whole-workbook save re-opens the saved file as the document's new source, which loads
    // in the background; a view export is refused until it has. Wait for that condition.
    wait(doc, "re-opened source loaded", |d| {
        d.source_formulas_ready()
    });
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

/// The fixture re-zipped with `edit(name, bytes)` applied to every part, plus `extra` parts.
fn patched(
    dir: &Path,
    name: &str,
    edit: impl Fn(&str, Vec<u8>) -> Vec<u8>,
    extra: &[(&str, &str)],
) -> PathBuf {
    use std::io::Write;
    let mut z = zip::ZipArchive::new(std::fs::File::open(fixture()).unwrap()).unwrap();
    let out = dir.join(name);
    let mut w = zip::ZipWriter::new(std::fs::File::create(&out).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    for i in 0..z.len() {
        let mut e = z.by_index(i).unwrap();
        let n = e.name().to_string();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        w.start_file(&n, opts).unwrap();
        w.write_all(&edit(&n, v)).unwrap();
    }
    for (n, c) in extra {
        w.start_file(*n, opts).unwrap();
        w.write_all(c.as_bytes()).unwrap();
    }
    w.finish().unwrap();
    out
}

/// A workbook with the fixture's link pointing at the relative `Book2.xlsx`.
fn relative_fixture(dir: &Path) -> PathBuf {
    patched(
        dir,
        "main.xlsx",
        |n, v| {
            if n.ends_with("externalLink1.xml.rels") {
                String::from_utf8(v)
                    .unwrap()
                    .replace("file:///C:\\data\\Book2.xlsx", "Book2.xlsx")
                    .into_bytes()
            } else {
                v
            }
        },
        &[],
    )
}

/// The linked workbook: Sheet1 with A1=100, A2=200, B1=5, B2=6, A3=0.5 and the workbook name
/// `Rate` = Sheet1!$A$3.
fn linked_book(dir: &Path, name: &str) -> PathBuf {
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    for (r, c, v) in [
        (0, 0, "100"),
        (1, 0, "200"),
        (0, 1, "5"),
        (1, 1, "6"),
        (2, 0, "0.5"),
    ] {
        set(&mut doc, S0, r, c, v);
    }
    wait(&mut doc, "built", |_| true);
    let path = dir.join(name);
    save_xlsx(&mut doc, &path);
    // The writer has no API for names here: add the definition to the saved file.
    let named = dir.join(format!("named-{name}"));
    {
        use std::io::Write;
        let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut w = zip::ZipWriter::new(std::fs::File::create(&named).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for i in 0..z.len() {
            let mut e = z.by_index(i).unwrap();
            let n = e.name().to_string();
            let mut v = Vec::new();
            e.read_to_end(&mut v).unwrap();
            if n == "xl/workbook.xml" {
                v = String::from_utf8(v)
                    .unwrap()
                    .replace("<calcPr", "<definedNames><definedName name=\"Rate\">Sheet1!$A$3</definedName></definedNames><calcPr")
                    .into_bytes();
            }
            w.start_file(&n, opts).unwrap();
            w.write_all(&v).unwrap();
        }
        w.finish().unwrap();
    }
    std::fs::rename(&named, &path).unwrap();
    path
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vg-links-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&d).ok();
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn edit_text(doc: &Document, row: u64, col: Col) -> String {
    doc.grid(S0).edit_text(row, col)
}

fn sha(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[test]
fn links_are_listed_with_status_and_never_updated_on_open() {
    let dir = tmp("list");
    let main = relative_fixture(&dir);
    // The linked file is missing: not found.
    let doc = open_ready(&main);
    let l = doc.external_links();
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].index, l[0].file.as_str()), (1, "Book2.xlsx"));
    assert_eq!(l[0].status, vg_doc::LinkStatus::NotFound);
    assert_eq!(l[0].path.as_deref(), Some(dir.join("Book2.xlsx").as_path()));
    assert_eq!(
        l[0].formulas, None,
        "counting formulas is a separate, background step"
    );
    assert_eq!(doc.link_formula_counter().unwrap().run(), [5]);
    assert!(!l[0].changed);
    assert!(doc.links_notice().unwrap().contains("Edit Links"));
    drop(doc);
    // Present: found, and still nothing is read or recalculated when the workbook opens.
    let book2 = linked_book(&dir, "Book2.xlsx");
    let before = sha(&book2);
    let doc = open_ready(&main);
    assert_eq!(doc.external_links()[0].status, vg_doc::LinkStatus::Found);
    assert_eq!(
        text(&doc, S0, 0, 1),
        "20",
        "the cached value, not the file's"
    );
    // The absolute path of the fixture is a Windows path: unusable here, never opened.
    let doc = open_ready(&fixture());
    assert_eq!(doc.external_links()[0].status, vg_doc::LinkStatus::NotFound);
    assert_eq!(sha(&book2), before);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn update_values_reads_the_linked_file_and_recalculates() {
    let dir = tmp("update");
    let main = relative_fixture(&dir);
    let book2 = linked_book(&dir, "Book2.xlsx");
    let before = sha(&book2);
    let mut doc = open_ready(&main);
    let report = doc.update_link_values(1).unwrap();
    assert_eq!(report.missing_sheets, ["My Sheet"]);
    assert!(!report.truncated && report.cells >= 5, "{report:?}");
    // B1 = A1*2, C1 = SUM(A1:B2)+A1, D1 = Rate*A1 (Rate = Sheet1!$A$3), B2 = A1+A2.
    expect(&mut doc, S0, 0, 1, "200");
    expect(&mut doc, S0, 0, 2, "316");
    expect(&mut doc, S0, 0, 3, "2.5");
    expect(&mut doc, S0, 1, 1, "300");
    // A sheet the linked file lacks keeps its old cache.
    expect(&mut doc, S0, 1, 0, "hi!");
    assert!(doc.external_links()[0].changed);
    // The linked file is never written.
    assert_eq!(sha(&book2), before);
    // Saved with the new cache; reopened without the linked file the new values are the cache.
    let out = dir.join("saved.xlsx");
    save_xlsx(&mut doc, &out);
    std::fs::remove_file(&book2).unwrap();
    let mut again = open_ready(&out);
    assert_eq!(
        again.external_links()[0].status,
        vg_doc::LinkStatus::NotFound
    );
    assert!(!again.external_links()[0].changed);
    set(&mut again, S0, 0, 0, "1");
    expect(&mut again, S0, 0, 2, "312");
    expect(&mut again, S0, 0, 1, "200");
    // Same target (relative), new cache.
    let rels =
        String::from_utf8(raw(&out, "xl/externalLinks/_rels/externalLink1.xml.rels").unwrap())
            .unwrap();
    assert!(
        rels.contains("Target=\"Book2.xlsx\"") && rels.contains("External"),
        "{rels}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn update_values_from_a_csv_and_with_nothing_to_read() {
    let dir = tmp("csv");
    let main = patched(
        &dir,
        "main.xlsx",
        |n, v| {
            if n.ends_with("externalLink1.xml.rels") {
                String::from_utf8(v)
                    .unwrap()
                    .replace("file:///C:\\data\\Book2.xlsx", "Book2.csv")
                    .into_bytes()
            } else {
                v
            }
        },
        &[],
    );
    std::fs::write(dir.join("Book2.csv"), "h1,h2\n7,8\n9,10\n").unwrap();
    let mut doc = open_ready(&main);
    // A CSV is the one sheet whatever name the formulas use; its header row is row 1.
    let r = doc.update_link_values(1).unwrap();
    assert!(r.cells >= 4, "{r:?}");
    // A1 = "h1" now: text * 2 is #VALUE!.
    expect(&mut doc, S0, 0, 1, "#VALUE!");
    // A missing file is an error, not a silent no-op.
    std::fs::remove_file(dir.join("Book2.csv")).unwrap();
    assert!(doc.update_link_values(1).is_err());
    assert!(doc.update_link_values(2).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn change_source_repoints_the_link_and_saves_the_new_target() {
    let dir = tmp("repoint");
    let main = relative_fixture(&dir);
    let other = linked_book(&dir, "Other.xlsx");
    let mut doc = open_ready(&main);
    doc.change_link_source(1, &other).unwrap();
    let l = &doc.external_links()[0];
    assert_eq!(
        (l.file.as_str(), l.status, l.changed),
        ("Other.xlsx", vg_doc::LinkStatus::Found, true)
    );
    assert_eq!(
        edit_text(&doc, 0, 1),
        format!(
            "='{}{}[Other.xlsx]Sheet1'!A1*2",
            dir.display(),
            std::path::MAIN_SEPARATOR
        )
    );
    // Values stay until the user updates.
    assert_eq!(text(&doc, S0, 0, 1), "20");
    doc.update_link_values(1).unwrap();
    expect(&mut doc, S0, 0, 1, "200");
    let out = dir.join("saved.xlsx");
    save_xlsx(&mut doc, &out);
    let rels =
        String::from_utf8(raw(&out, "xl/externalLinks/_rels/externalLink1.xml.rels").unwrap())
            .unwrap();
    assert!(
        rels.contains("Other.xlsx") && !rels.contains("Book2"),
        "{rels}"
    );
    assert!(doc.change_link_source(3, &other).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn untouched_links_stay_byte_identical_when_another_is_updated() {
    let dir = tmp("two");
    let link2 = r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><externalBook r:id="rId1"><sheetNames><sheetName val="Data"/></sheetNames><sheetDataSet><sheetData sheetId="0"><row r="3"><cell r="C3"><v>5</v></cell></row></sheetData></sheetDataSet></externalBook></externalLink>"#;
    let rels2 = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLinkPath" Target="Other.xlsx" TargetMode="External"/></Relationships>"#;
    let main = patched(
        &dir,
        "main.xlsx",
        |n, v| {
            let t = |s: &str| {
                String::from_utf8(v.clone())
                    .unwrap()
                    .replace(s, "")
                    .into_bytes()
            };
            match n {
                "xl/externalLinks/_rels/externalLink1.xml.rels" => String::from_utf8(v)
                    .unwrap()
                    .replace("file:///C:\\data\\Book2.xlsx", "Book2.xlsx")
                    .into_bytes(),
                "xl/workbook.xml" => String::from_utf8(v)
                    .unwrap()
                    .replace("</externalReferences>", r#"<externalReference r:id="rId3"/></externalReferences><definedNames><definedName name="Other">[2]Data!$C$3</definedName></definedNames>"#)
                    .into_bytes(),
                "xl/_rels/workbook.xml.rels" => String::from_utf8(v)
                    .unwrap()
                    .replace("</Relationships>", r#"<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/externalLink" Target="externalLinks/externalLink2.xml"/></Relationships>"#)
                    .into_bytes(),
                "[Content_Types].xml" => String::from_utf8(v)
                    .unwrap()
                    .replace("</Types>", r#"<Override PartName="/xl/externalLinks/externalLink2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml"/></Types>"#)
                    .into_bytes(),
                _ => {
                    let _ = t;
                    v
                }
            }
        },
        &[
            ("xl/externalLinks/externalLink2.xml", link2),
            ("xl/externalLinks/_rels/externalLink2.xml.rels", rels2),
        ],
    );
    linked_book(&dir, "Book2.xlsx");
    let mut doc = open_ready(&main);
    assert_eq!(doc.external_links().len(), 2);
    // Link 2 is read by a defined name only, which is enough to keep it in the file.
    assert_eq!(doc.unused_links().unwrap(), Vec::<usize>::new());
    doc.update_link_values(1).unwrap();
    let out = dir.join("saved.xlsx");
    save_xlsx(&mut doc, &out);
    for name in [
        "xl/externalLinks/externalLink2.xml",
        "xl/externalLinks/_rels/externalLink2.xml.rels",
    ] {
        assert_eq!(raw(&out, name), raw(&main, name), "{name} untouched");
    }
    assert_ne!(
        raw(&out, "xl/externalLinks/externalLink1.xml"),
        raw(&main, "xl/externalLinks/externalLink1.xml"),
        "the updated link is rewritten"
    );
    // An export of just the current view still carries the links (formulas keep `[n]`).
    let view = dir.join("view.xlsx");
    let id = doc.save(&view, SaveFormat::Xlsx, SaveScope::CurrentView);
    let r = wait_job(&mut doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
    assert!(raw(&view, "xl/externalLinks/externalLink1.xml").is_some());
    assert_eq!(
        raw(&view, "xl/externalLinks/externalLink2.xml"),
        raw(&main, "xl/externalLinks/externalLink2.xml")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn break_link_replaces_formulas_with_values_in_one_undo_step() {
    let dir = tmp("break");
    let main = relative_fixture(&dir);
    let mut doc = open_ready(&main);
    let n = doc.break_link(1).unwrap();
    assert_eq!(n, 5);
    for (r, c, want) in [(0, 1, "20"), (0, 2, "40"), (0, 3, "1.25"), (1, 1, "30")] {
        assert_eq!(text(&doc, S0, r, c), want);
        assert_eq!(edit_text(&doc, r, c), want, "a constant now");
    }
    // Local cells stay formulas-free and the values no longer move with the link.
    set(&mut doc, S0, 0, 0, "9");
    wait(&mut doc, "settled", |_| true);
    assert_eq!(text(&doc, S0, 0, 2), "40");
    doc.undo();
    doc.undo();
    // One step undoes the break itself (the typed 9 is the other).
    assert!(
        edit_text(&doc, 0, 1).starts_with("=[Book2.xlsx]"),
        "{}",
        edit_text(&doc, 0, 1)
    );
    assert_eq!(edit_text(&doc, 0, 3), "=[Book2.xlsx]!Rate*A1");
    let mut doc = open_ready(&main);
    doc.break_link(1).unwrap();
    assert!(doc.undo());
    assert!(edit_text(&doc, 0, 1).starts_with("=[Book2.xlsx]"));
    assert!(edit_text(&doc, 1, 1).starts_with("=[Book2.xlsx]"));
    assert!(doc.redo());
    assert_eq!(edit_text(&doc, 0, 1), "20");
    // Saved: no formula reads the link any more.
    let out = dir.join("saved.xlsx");
    save_xlsx(&mut doc, &out);
    let sheet = String::from_utf8(raw(&out, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    assert!(!sheet.contains("[1]"), "{sheet}");
    wait(&mut doc, "formulas registered", |d| {
        d.source_formulas_ready()
    });
    // Nothing reads the link now, so the save left its parts out and the list is empty.
    assert!(raw(&out, "xl/externalLinks/externalLink1.xml").is_none());
    assert!(doc.external_links().is_empty());
    assert!(doc.break_link(1).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn link_paths_resolve_against_the_workbook_directory_and_never_escape_into_urls() {
    use vg_doc::resolve_link_path as r;
    let base = Path::new("/work/books");
    assert_eq!(
        r("Book2.xlsx", Some(base)).unwrap(),
        base.join("Book2.xlsx")
    );
    assert_eq!(
        r("../data/B.xlsx", Some(base)).unwrap(),
        base.join("../data/B.xlsx")
    );
    assert_eq!(
        r("file:///tmp/a%20b/B.xlsx", Some(base)).unwrap(),
        Path::new("/tmp/a b/B.xlsx")
    );
    if cfg!(not(windows)) {
        assert_eq!(
            r("sub\\B.xlsx", Some(base)).unwrap(),
            base.join("sub/B.xlsx")
        );
    }
    assert!(
        r("Book2.xlsx", None).is_none(),
        "relative without a workbook directory"
    );
    assert!(r("https://example.com/b.xlsx", Some(base)).is_none());
    assert!(r("ftp://h/b.xlsx", Some(base)).is_none());
    assert!(r("b\u{202E}.xlsx", Some(base)).is_none());
    assert!(r("b\u{0}.xlsx", Some(base)).is_none());
    assert!(r("", Some(base)).is_none());
}

#[test]
fn a_hostile_link_target_is_listed_but_never_opened() {
    let dir = tmp("hostile");
    let main = patched(
        &dir,
        "main.xlsx",
        |n, v| {
            if n.ends_with("externalLink1.xml.rels") {
                String::from_utf8(v)
                    .unwrap()
                    .replace(
                        "file:///C:\\data\\Book2.xlsx",
                        "https://example.com/Book2.xlsx",
                    )
                    .into_bytes()
            } else {
                v
            }
        },
        &[],
    );
    let mut doc = open_ready(&main);
    assert_eq!(
        doc.external_links()[0].status,
        vg_doc::LinkStatus::Unsupported
    );
    assert!(doc.update_link_values(1).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_name_the_linked_file_lacks_reads_ref_after_an_update() {
    let dir = tmp("noname");
    let main = relative_fixture(&dir);
    // Book2 without the `Rate` name.
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    set(&mut doc, S0, 0, 0, "100");
    wait(&mut doc, "built", |_| true);
    save_xlsx(&mut doc, &dir.join("Book2.xlsx"));
    let mut doc = open_ready(&main);
    let r = doc.update_link_values(1).unwrap();
    assert_eq!(r.missing_names, ["Rate"]);
    expect(&mut doc, S0, 0, 3, "#REF!");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn network_targets_are_not_looked_at_and_need_confirmation() {
    for target in [
        "\\\\fileserver\\share\\Book2.xlsx",
        "file://fileserver/share/Book2.xlsx",
    ] {
        let dir = tmp("net");
        let main = patched(
            &dir,
            "main.xlsx",
            |n, v| {
                if n.ends_with("externalLink1.xml.rels") {
                    String::from_utf8(v)
                        .unwrap()
                        .replace("file:///C:\\data\\Book2.xlsx", target)
                        .into_bytes()
                } else {
                    v
                }
            },
            &[],
        );
        let mut doc = open_ready(&main);
        let l = &doc.external_links()[0];
        assert_eq!(l.status, vg_doc::LinkStatus::Network, "{target}");
        assert!(
            l.path.is_some(),
            "the path is shown before anything is read"
        );
        assert!(vg_doc::is_network_target(target));
        // Refused until the user confirms; confirmed, it is attempted (and fails here).
        assert!(doc.plan_link_update(1).is_err());
        assert!(doc.update_link_values(1).is_err());
        let plan = doc.plan_link_update_confirmed(1).unwrap();
        assert!(plan.run(&vg_core::Cancel::new()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
    assert!(!vg_doc::is_network_target("file:///tmp/x.xlsx"));
    assert!(!vg_doc::is_network_target("file://localhost/tmp/x.xlsx"));
    assert!(!vg_doc::is_network_target("Book2.xlsx"));
}

#[test]
fn spoofing_characters_are_refused_after_percent_decoding_too() {
    use vg_doc::resolve_link_path as r;
    let base = Path::new("/work");
    for t in [
        "file:///tmp/a%E2%80%AEb.xlsx",
        "file:///tmp/a%00b.xlsx",
        "file:///tmp/a%0Ab.xlsx",
        "file://host/a%E2%80%AEb.xlsx",
        "file:///tmp/a%C2%85b.xlsx",
    ] {
        assert!(r(t, Some(base)).is_none(), "{t}");
    }
    assert!(r("file:///tmp/a%20b.xlsx", Some(base)).is_some());
}

#[cfg(unix)]
#[test]
fn a_fifo_is_never_opened() {
    let dir = tmp("fifo");
    let main = relative_fixture(&dir);
    let ok = std::process::Command::new("mkfifo")
        .arg(dir.join("Book2.xlsx"))
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return;
    }
    let mut doc = open_ready(&main);
    assert_eq!(doc.external_links()[0].status, vg_doc::LinkStatus::NotFound);
    // Would block for ever if the FIFO were opened.
    assert!(doc.plan_link_update(1).is_err());
    assert!(doc.update_link_values(1).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_cancelled_update_stops() {
    let dir = tmp("cancel");
    let main = relative_fixture(&dir);
    linked_book(&dir, "Book2.xlsx");
    let doc = open_ready(&main);
    let plan = doc.plan_link_update(1).unwrap();
    let c = vg_core::Cancel::new();
    c.cancel();
    assert!(matches!(
        plan.run(&c),
        Err(vg_doc::DocError::Core(vg_core::CoreError::Cancelled))
    ));
    // The workbook is unchanged.
    assert!(!doc.external_links()[0].changed);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn break_link_keeps_the_values_of_array_and_spill_results() {
    let dir = tmp("breakarray");
    let main = relative_fixture(&dir);
    let mut doc = open_ready(&main);
    // A 2x2 spill from the link's cache (10 1 / 20 4), doubled.
    set(&mut doc, S0, 5, 0, "=[1]Sheet1!A1:B2*2");
    expect(&mut doc, S0, 5, 0, "20");
    expect(&mut doc, S0, 6, 1, "8");
    assert_eq!(doc.break_link(1).unwrap(), 6);
    for (r, c, want) in [(5, 0, "20"), (5, 1, "2"), (6, 0, "40"), (6, 1, "8")] {
        assert_eq!(text(&doc, S0, r, c), want, "({r},{c})");
        assert_eq!(edit_text(&doc, r, c), want, "({r},{c}) is a constant");
    }
    wait(&mut doc, "settled", |_| true);
    assert_eq!(text(&doc, S0, 6, 1), "8", "still there after recalculation");
    // One step brings the formula (and its spill) back.
    assert!(doc.undo());
    assert!(edit_text(&doc, 5, 0).starts_with("=[Book2.xlsx]"));
    expect(&mut doc, S0, 6, 1, "8");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn every_spelling_of_a_network_location_is_one() {
    use vg_doc::{is_network_path, is_network_target, resolve_link_path as r};
    let base = Path::new("/work");
    for t in [
        "\\\\host\\s\\x.xlsx",
        "//host/s/x.xlsx",
        "file://host/s/x.xlsx",
        "file:///\\\\host\\s\\x.xlsx",
        "file:////host/s/x.xlsx",
        "\\/host/s/x.xlsx",
        "/\\host\\s\\x.xlsx",
        "file://localhost/\\\\host\\s\\x.xlsx",
        "\\\\?\\UNC\\host\\s\\x.xlsx",
        "\\\\.\\pipe\\x",
        "file:///%5C%5Chost%5Cs%5Cx.xlsx",
    ] {
        let p = r(t, Some(base)).unwrap_or_else(|| panic!("{t:?} did not resolve"));
        assert!(is_network_path(&p), "{t:?} resolved to {p:?}");
        assert!(is_network_target(t), "{t:?}");
    }
    for t in [
        "Book2.xlsx",
        "sub/Book2.xlsx",
        "/tmp/x.xlsx",
        "file:///tmp/x.xlsx",
        "file://localhost/tmp/x.xlsx",
        "C:\\data\\x.xlsx",
        "file:///C:\\data\\x.xlsx",
        "../x.xlsx",
    ] {
        assert!(!is_network_target(t), "{t:?}");
    }
}

#[test]
fn change_source_to_a_unc_path_still_needs_confirmation() {
    let dir = tmp("unc");
    let main = relative_fixture(&dir);
    let mut doc = open_ready(&main);
    doc.change_link_source(1, Path::new("\\\\host\\share\\Other.xlsx"))
        .unwrap();
    assert_eq!(doc.external_links()[0].status, vg_doc::LinkStatus::Network);
    assert!(doc.plan_link_update(1).is_err());
    assert!(doc.update_link_values(1).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_cut_short_update_keeps_the_cells_it_did_not_reach() {
    // The merge rule, on the data itself: fresh cells go over the old cache.
    let dir = tmp("trunc");
    let main = relative_fixture(&dir);
    linked_book(&dir, "Book2.xlsx");
    let mut doc = open_ready(&main);
    // A complete update first: the cache is the linked file's.
    doc.update_link_values(1).unwrap();
    expect(&mut doc, S0, 0, 1, "200");
    // An update whose deadline passed before it read anything keeps every old cell.
    let plan = doc.plan_link_update(1).unwrap();
    let c = vg_core::Cancel::new();
    let refresh = plan
        .run_with_deadline(&c, std::time::Duration::ZERO)
        .unwrap();
    assert!(refresh.report().truncated);
    doc.apply_link_update(refresh).unwrap();
    expect(&mut doc, S0, 0, 1, "200");
    expect(&mut doc, S0, 0, 2, "316");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn spilled_cells_show_the_linked_file_name_too() {
    let dir = tmp("spillshow");
    let main = relative_fixture(&dir);
    let mut doc = open_ready(&main);
    set(&mut doc, S0, 5, 0, "=[1]Sheet1!A1:B2*2");
    expect(&mut doc, S0, 6, 1, "8");
    // The formula bar of a spilled cell shows the anchor's formula, with the file name.
    assert_eq!(edit_text(&doc, 6, 1), "=[Book2.xlsx]Sheet1!A1:B2*2");
    assert_eq!(edit_text(&doc, 5, 0), "=[Book2.xlsx]Sheet1!A1:B2*2");
    std::fs::remove_dir_all(&dir).ok();
}
