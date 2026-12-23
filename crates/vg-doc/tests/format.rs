//! Formatting end to end over the real backends: format in a document, save as XLSX, reopen,
//! and the CSV path ignores formats.
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Border, BorderStyle, CellRange, GridModel, HAlign, NoopNotifier, Notifier, SheetId, Underline,
    VAlign,
};
use vg_doc::{
    BorderOp, DocEvent, Document, JobResult, MergeKind, SaveFormat, SaveScope, StylePatch,
};

const S0: SheetId = SheetId(0);

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn rng(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

fn save(doc: &mut Document, path: &std::path::Path, f: SaveFormat) {
    let id = doc.save(path, f, SaveScope::WholeSheet);
    let t = Instant::now();
    loop {
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                    return;
                }
            }
        }
        assert!(t.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reopen(path: &std::path::Path) -> Document {
    let d = Document::open(path, noop()).unwrap();
    let g = d.grid(S0);
    let t = Instant::now();
    while !g.shape().rows_exact {
        assert!(t.elapsed().as_secs() < 30);
        std::thread::sleep(Duration::from_millis(5));
    }
    d
}

#[test]
fn formats_and_merges_survive_an_xlsx_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for r in 0..6 {
        for c in 0..4 {
            doc.set_cell(S0, r, c, &format!("{}", r * 10 + c as u64))
                .unwrap();
        }
    }
    let all = StylePatch {
        bold: Some(true),
        italic: Some(true),
        underline: Some(Underline::Single),
        strike: Some(true),
        font_size: Some(28),
        font_color: Some(Some([200, 10, 10])),
        fill: Some(Some([250, 250, 0])),
        halign: Some(HAlign::Right),
        valign: Some(VAlign::Center),
        wrap: Some(true),
        ..StylePatch::default()
    };
    doc.set_style(S0, rng(0, 0, 0, 1), &all).unwrap();
    doc.set_borders(
        S0,
        rng(2, 0, 3, 1),
        BorderOp::Outline,
        Border::new(BorderStyle::Thick, Some([0, 0, 255])),
    )
    .unwrap();
    doc.merge(S0, rng(4, 0, 5, 1), MergeKind::MergeCenter)
        .unwrap();
    // Whole column: written as a column style, read back for empty cells too.
    doc.set_style(
        S0,
        rng(0, 3, u64::MAX / 2, 3),
        &StylePatch {
            fill: Some(Some([1, 2, 3])),
            ..StylePatch::default()
        },
    )
    .unwrap();
    let out = dir.path().join("f.xlsx");
    save(&mut doc, &out, SaveFormat::Xlsx);

    let d2 = reopen(&out);
    let x = d2.cell_xf(S0, 0, 1);
    assert!(x.bold && x.italic && x.strike && x.wrap);
    assert_eq!(x.underline, Underline::Single);
    assert_eq!(x.font_size, 28);
    assert_eq!(x.font_color, Some([200, 10, 10]));
    assert_eq!(x.fill, Some([250, 250, 0]));
    assert_eq!((x.halign, x.valign), (HAlign::Right, VAlign::Center));
    let b = d2.cell_xf(S0, 2, 0).borders;
    assert_eq!(b.left, Border::new(BorderStyle::Thick, Some([0, 0, 255])));
    assert_eq!(b.top.style, BorderStyle::Thick);
    assert!(b.right.is_none());
    assert_eq!(d2.cell_xf(S0, 3, 1).borders.right.style, BorderStyle::Thick);
    assert_eq!(d2.merges(S0), vec![rng(4, 0, 5, 1)]);
    assert_eq!(d2.cell_xf(S0, 4, 0).halign, HAlign::Center);
    assert_eq!(d2.cell_xf(S0, 3, 3).fill, Some([1, 2, 3]));
    // Past the data: the column style applies to empty cells.
    assert_eq!(d2.cell_xf(S0, 40, 3).fill, Some([1, 2, 3]));
    assert_eq!(d2.cell_xf(S0, 40, 2).fill, None);
}

#[test]
fn csv_save_ignores_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    doc.set_cell(S0, 0, 0, "1").unwrap();
    doc.set_cell(S0, 0, 1, "2").unwrap();
    doc.set_style(
        S0,
        rng(0, 0, 0, 1),
        &StylePatch {
            bold: Some(true),
            ..StylePatch::default()
        },
    )
    .unwrap();
    doc.merge(S0, rng(0, 0, 0, 1), MergeKind::Merge).unwrap();
    let out = dir.path().join("f.csv");
    save(
        &mut doc,
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
    );
    let s = std::fs::read_to_string(&out).unwrap();
    assert!(s.contains('1'), "{s:?}");
    assert!(!s.contains("<"), "{s:?}");
}
