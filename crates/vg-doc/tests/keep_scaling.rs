//! The work of moving the rules of a workbook grows with the number of its sheets, not with its
//! square. Counted in bytes allocated, which does not depend on the machine's speed. One test per
//! binary: the counter is process-wide.
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{NoopNotifier, SheetId};
use vg_doc::Document;

struct Counting;
static BYTES: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// `n` sheets, each with 40 extended rules that read sheet S0.
fn write_book(path: &Path, n: usize) {
    let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let nr = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let pkg = "http://schemas.openxmlformats.org/package/2006";
    let x14 = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
    let xm = "http://schemas.microsoft.com/office/excel/2006/main";
    let ss = "application/vnd.openxmlformats-officedocument.spreadsheetml";
    let rules: String = (1..=40)
        .map(|i| format!(r#"<x14:conditionalFormatting xmlns:xm="{xm}"><x14:cfRule type="expression" priority="{i}"><xm:f>S0!$A$5&gt;{i}</xm:f></x14:cfRule><xm:sqref>A{i}</xm:sqref></x14:conditionalFormatting>"#))
        .collect();
    let sheet = format!(
        r#"<worksheet xmlns="{ns}"><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData><extLst><ext uri="{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}" xmlns:x14="{x14}"><x14:conditionalFormattings>{rules}</x14:conditionalFormattings></ext></extLst></worksheet>"#
    );
    let each = |f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
    let sheets = each(&|i| format!(r#"<sheet name="S{i}" sheetId="{0}" r:id="rId{0}"/>"#, i + 1));
    let rels = each(&|i| {
        format!(
            r#"<Relationship Id="rId{0}" Type="{nr}/worksheet" Target="worksheets/sheet{0}.xml"/>"#,
            i + 1
        )
    });
    let over = each(&|i| {
        format!(
            r#"<Override PartName="/xl/worksheets/sheet{}.xml" ContentType="{ss}.worksheet+xml"/>"#,
            i + 1
        )
    });
    let mut parts = vec![
        (
            "[Content_Types].xml".to_string(),
            format!(
                r#"<Types xmlns="{pkg}/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="{ss}.sheet.main+xml"/>{over}</Types>"#
            ),
        ),
        (
            "_rels/.rels".into(),
            format!(
                r#"<Relationships xmlns="{pkg}/relationships"><Relationship Id="rId1" Type="{nr}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/workbook.xml".into(),
            format!(
                r#"<workbook xmlns="{ns}" xmlns:r="{nr}"><sheets>{sheets}</sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels".into(),
            format!(r#"<Relationships xmlns="{pkg}/relationships">{rels}</Relationships>"#),
        ),
    ];
    parts.extend((1..=n).map(|i| (format!("xl/worksheets/sheet{i}.xml"), sheet.clone())));
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data) in parts {
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(data.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}

/// Bytes allocated by `dropped_on_save` after a row was inserted in the sheet all rules read.
fn cost(n: usize) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.xlsx");
    write_book(&path, n);
    let mut doc = Document::open(&path, Arc::new(NoopNotifier)).unwrap();
    let start = Instant::now();
    while !(0..n).all(|s| doc.grid(SheetId(s as u32)).shape().rows_exact) {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(2));
    }
    // Collects the kept parts, once.
    assert!(doc.dropped_on_save().is_empty());
    doc.insert_rows(SheetId(0), 0, 1).unwrap();
    let before = BYTES.load(Ordering::Relaxed);
    let t = Instant::now();
    assert!(doc.dropped_on_save().is_empty());
    let bytes = BYTES.load(Ordering::Relaxed) - before;
    eprintln!("{n} sheets: {bytes} bytes, {:?}", t.elapsed());
    bytes
}

#[test]
fn moving_rules_is_linear_in_the_number_of_sheets() {
    let (small, large) = (cost(10), cost(80));
    // 8 times the sheets: 8 times the work, not 64 times.
    assert!(
        large < small * 12,
        "{small} bytes for 10 sheets, {large} for 80"
    );
}
