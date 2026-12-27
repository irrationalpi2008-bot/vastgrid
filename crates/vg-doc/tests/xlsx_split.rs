//! Saving a sheet with more rows than a worksheet holds as several worksheets: the
//! confirmation text, the header repeated on every part, formulas, and reopening the result.
//! The row limit is lowered (`Document::set_xlsx_row_limit`) so the normal suite needs no
//! million-row fixtures; the `#[ignore]`d test at the end uses the real limit.
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{CellWindow, Col, NoopNotifier, SheetId, MAX_ROWS_XLSX};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn open(path: &Path) -> Document {
    let mut doc = Document::open(path, Arc::new(NoopNotifier)).unwrap();
    let start = Instant::now();
    while !doc.grid(S0).shape().rows_exact {
        doc.poll();
        assert!(start.elapsed() < Duration::from_secs(120), "load timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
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
        assert!(start.elapsed() < Duration::from_secs(600), "job timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn text(doc: &Document, sheet: SheetId, row: u64, col: Col) -> String {
    let g = doc.grid(sheet);
    let mut w = CellWindow::new(row..row + 1, col..col + 1);
    g.fetch(row..row + 1, col..col + 1, &mut w);
    w.get(row, col).map(|c| c.0.to_string()).unwrap_or_default()
}

fn names(doc: &Document) -> Vec<String> {
    doc.sheets().into_iter().map(|m| m.name).collect()
}

/// `id,name` plus `rows` data rows `i,n<i>` (a text header over numbers: read as a header).
fn write_csv(dir: &Path, file: &str, rows: u64, header: bool) -> std::path::PathBuf {
    use std::io::Write;
    let p = dir.join(file);
    let mut w = std::io::BufWriter::new(std::fs::File::create(&p).unwrap());
    if header {
        writeln!(w, "id,name").unwrap();
    }
    for i in 0..rows {
        writeln!(w, "{i},n{i}").unwrap();
    }
    w.flush().unwrap();
    p
}

/// Saves as XLSX; returns once the document has reopened the saved file and every sheet of it
/// has finished loading.
fn save_xlsx(doc: &mut Document, to: &Path) {
    let id = doc.save(to, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
    let want = vg_xlsx::list_sheets(to).unwrap().len();
    let start = Instant::now();
    loop {
        doc.poll();
        let n = doc.sheets().len();
        if n == want && (0..n).all(|i| doc.grid(SheetId(i as u32)).shape().rows_exact) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(600),
            "reopen timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn csv_with_header_splits_repeating_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "data.csv", 11, true);
    let mut doc = open(&csv);
    assert_eq!(doc.split_on_save(), Vec::<String>::new(), "11 rows fit");
    // Header + 4 data rows per worksheet: 11 data rows make 4, 4 and 3.
    doc.set_xlsx_row_limit(5);
    assert_eq!(
        doc.split_on_save(),
        vec!["data has 11 rows; it will be saved as 3 worksheets"]
    );
    let out = dir.path().join("out.xlsx");
    save_xlsx(&mut doc, &out);
    // The saved file is reopened: three sheets, not rejoined.
    assert_eq!(names(&doc), vec!["data", "data (2)", "data (3)"]);
    for (i, (rows, first)) in [(5u64, 0), (5, 4), (4, 8)].into_iter().enumerate() {
        let s = SheetId(i as u32);
        assert_eq!(doc.grid(s).shape().rows, rows, "part {i}");
        assert_eq!(text(&doc, s, 0, 0), "id", "header on part {i}");
        assert_eq!(text(&doc, s, 0, 1), "name");
        assert_eq!(text(&doc, s, 1, 0), first.to_string());
        assert_eq!(text(&doc, s, 1, 1), format!("n{first}"));
    }
    assert_eq!(
        text(&doc, SheetId(2), 3, 1),
        "n10",
        "last row of the last part"
    );
}

#[test]
fn csv_without_header_fills_every_row_of_each_part() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "plain.csv", 9, false);
    let mut doc = open(&csv);
    doc.set_xlsx_row_limit(4);
    assert_eq!(
        doc.split_on_save(),
        vec!["plain has 9 rows; it will be saved as 3 worksheets"]
    );
    save_xlsx(&mut doc, &dir.path().join("out.xlsx"));
    assert_eq!(names(&doc), vec!["plain", "plain (2)", "plain (3)"]);
    assert_eq!(doc.grid(SheetId(0)).shape().rows, 4);
    assert_eq!(doc.grid(SheetId(2)).shape().rows, 1);
    assert_eq!(text(&doc, SheetId(1), 0, 0), "4");
}

#[test]
fn confirmation_groups_thousands() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "big.csv", 3_200, false);
    let mut doc = open(&csv);
    doc.set_xlsx_row_limit(1_000);
    assert_eq!(
        doc.split_on_save(),
        vec!["big has 3,200 rows; it will be saved as 4 worksheets"]
    );
}

#[test]
fn formulas_on_a_split_sheet_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "f.csv", 9, false);
    let mut doc = open(&csv);
    doc.set_xlsx_row_limit(4);
    assert_eq!(doc.split_on_save().len(), 1, "plain data has no formulas");
    doc.set_cell(S0, 0, 2, "=A1+1").unwrap();
    let notes = doc.split_on_save();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[1].starts_with("f: formulas"), "{notes:?}");
    assert!(notes[1].contains("wrong"), "{notes:?}");
}

#[test]
fn a_formula_without_a_split_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "g.csv", 3, false);
    let mut doc = open(&csv);
    doc.set_cell(S0, 0, 2, "=A1+1").unwrap();
    assert!(doc.split_on_save().is_empty());
}

#[test]
fn splitting_off_fails_the_save_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "n.csv", 9, false);
    let mut doc = open(&csv);
    doc.set_xlsx_row_limit(4);
    doc.set_xlsx_split(false);
    assert!(doc.split_on_save().is_empty());
    let out = dir.path().join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    match wait_job(&mut doc, id) {
        JobResult::Failed(m) => assert!(m.contains("9 rows"), "{m}"),
        r => panic!("{r:?}"),
    }
    assert!(!out.exists());
}

#[test]
fn other_sheet_named_like_a_part_is_skipped_over() {
    // A workbook with sheets "S" and "S (2)": splitting "S" continues at "S (3)".
    let dir = tempfile::tempdir().unwrap();
    let csv = write_csv(dir.path(), "S.csv", 6, false);
    let mut doc = open(&csv);
    // 6 rows at limit 3 make "S", "S (2)"; saving that again at limit 2 splits each of them
    // again, "S" first: its second part must not take the name of the sheet "S (2)".
    let two = dir.path().join("two.xlsx");
    doc.set_xlsx_row_limit(3);
    save_xlsx(&mut doc, &two);
    assert_eq!(names(&doc), vec!["S", "S (2)"]);
    doc.set_xlsx_row_limit(2);
    // An unchanged workbook is copied as it is: edit a cell so the save writes it again.
    doc.set_cell(S0, 0, 0, "100").unwrap();
    let again = dir.path().join("again.xlsx");
    save_xlsx(&mut doc, &again);
    let n = names(&doc);
    let mut lower: Vec<String> = n.iter().map(|x| x.to_lowercase()).collect();
    lower.sort();
    lower.dedup();
    assert_eq!(lower.len(), n.len(), "unique names: {n:?}");
    assert!(n.iter().all(|x| x.chars().count() <= 31));
    assert_eq!(n[0], "S");
    assert_eq!(n[1], "S (3)", "{n:?}");
}

/// Resident set size of this process now, in KiB (Linux); 0 where unknown.
fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

/// A CSV with a header, `grp,name` and rows `i % 1000,n<i % 1000>`: both columns repeat 1,000
/// distinct texts. The XLSX writer's shared-string table keeps one entry per distinct string
/// (up to a fixed budget, whatever the splitting), so a column of unique texts would grow
/// memory by that budget; with repeating ones the memory measured is the streaming's.
fn write_big_csv(path: &Path, rows: u64) {
    use std::io::Write;
    let mut w = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    writeln!(w, "grp,name").unwrap();
    for i in 0..rows {
        writeln!(w, "{},n{}", i % 1000, i % 1000).unwrap();
    }
    w.flush().unwrap();
}

/// Saves a generated CSV of `data` rows as XLSX and returns how far resident memory rose
/// while the writer ran, in MiB (sampled every few milliseconds until the finished file
/// appears; the document reopens it only when polled, so the reopen is not measured), the
/// saved path, and the document (reopened).
fn save_measured(dir: &Path, data: u64, xlsx: bool) -> (u64, std::path::PathBuf, Document) {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let csv = dir.join(format!("big{data}.csv"));
    write_big_csv(&csv, data);
    let mut doc = open(&csv);
    let out = dir.join(format!(
        "big{data}.{}",
        if xlsx { "xlsx" } else { "out.csv" }
    ));
    let format = if xlsx {
        SaveFormat::Xlsx
    } else {
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        }
    };
    if !xlsx {
        // An unchanged CSV saved as CSV is copied as a file; an edit makes it stream rows.
        doc.set_cell(S0, 1, 0, "0").unwrap();
    }
    let before = rss_kib();
    let peak = Arc::new(AtomicU64::new(before));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(rss_kib(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(3));
            }
        })
    };
    let id = doc.save(&out, format, SaveScope::WholeSheet);
    let start = Instant::now();
    while !out.exists() {
        assert!(start.elapsed() < Duration::from_secs(600), "save timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let grew = peak.load(Ordering::Relaxed).saturating_sub(before) / 1024;
    let r = wait_job(&mut doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
    let want = if xlsx {
        vg_xlsx::list_sheets(&out).unwrap().len()
    } else {
        1
    };
    let start = Instant::now();
    while doc.sheets().len() != want
        || !(0..want).all(|i| doc.grid(SheetId(i as u32)).shape().rows_exact)
    {
        doc.poll();
        assert!(
            start.elapsed() < Duration::from_secs(600),
            "reopen timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    (grew, out, doc)
}

/// Saves 2.5 million rows as XLSX with the real limit and checks the part sizes, then that
/// the XLSX writer's memory stays flat. The document's own cost of feeding a save (reading
/// the source, evaluating the overlay) is not the writer's, so the resident-memory growth of
/// the three-part XLSX save is compared with that of saving the same document as CSV, which
/// takes the same feed through the CSV writer: splitting adds no more than a small slack,
/// nowhere near a worksheet's worth of cells (a million rows). Reports all the numbers. Run with
/// `cargo test -p vg-doc --release --test xlsx_split -- --ignored --nocapture`.
#[test]
#[ignore = "writes ~5M rows; run in release: cargo test -p vg-doc --release --test xlsx_split -- --ignored"]
fn two_and_a_half_million_rows_split_into_three_with_flat_memory() {
    const DATA: u64 = 2_500_000;
    let dir = tempfile::tempdir().unwrap();
    let (csv, _, d0) = save_measured(dir.path(), DATA, false);
    drop(d0);
    let (one_part, _, d1) = save_measured(dir.path(), 1_000_000, true);
    assert_eq!(names(&d1), vec!["big1000000"]);
    drop(d1);
    let (split, out, doc) = save_measured(dir.path(), DATA, true);
    println!(
        "RSS growth while writing {DATA} rows: {csv} MiB as CSV, {split} MiB as XLSX in 3 \
         worksheets (1,000,000 rows in one worksheet: {one_part} MiB); xlsx {} MiB",
        std::fs::metadata(&out).unwrap().len() >> 20
    );
    assert!(
        split <= csv + 64,
        "writing 3 worksheets grew memory by {split} MiB, the same feed to CSV by {csv} MiB"
    );
    // A worksheet held in memory (a million rows of two cells) would be around 100 MiB.
    assert!(split < 50, "writing grew memory by {split} MiB");
    // Part sizes: the header on every part, then 1,048,575 data rows each; the last holds
    // the remainder. Reopened, the parts are three sheets (not rejoined).
    let cap = MAX_ROWS_XLSX - 1;
    assert_eq!(DATA.div_ceil(cap), 3);
    assert_eq!(
        names(&doc),
        vec!["big2500000", "big2500000 (2)", "big2500000 (3)"]
    );
    let sizes: Vec<u64> = (0..3).map(|i| doc.grid(SheetId(i)).shape().rows).collect();
    assert_eq!(
        sizes,
        vec![MAX_ROWS_XLSX, MAX_ROWS_XLSX, 1 + DATA - 2 * cap]
    );
    for i in 0..3 {
        assert_eq!(text(&doc, SheetId(i), 0, 0), "grp", "header on part {i}");
    }
    // Rows repeat every 1,000: the first data row of part 2 is row `cap`, the last row of the
    // last part is row `DATA - 1`.
    assert_eq!(text(&doc, SheetId(0), 1, 0), "0");
    assert_eq!(text(&doc, SheetId(1), 1, 0), (cap % 1000).to_string());
    assert_eq!(
        text(&doc, SheetId(2), sizes[2] - 1, 1),
        format!("n{}", (DATA - 1) % 1000)
    );
    // The CSV's numbers are numbers on every part, the last row included.
    let mut doc = doc;
    for i in 0..3 {
        let f = format!("=AND(ISNUMBER(A2),ISNUMBER(A{}))", sizes[i as usize]);
        doc.set_cell(SheetId(i), 0, 3, &f).unwrap();
        assert_eq!(text(&doc, SheetId(i), 0, 3), "TRUE", "part {i}");
    }
}
