//! Charts in the document: read from an XLSX, inserted from a selection, moved or removed by
//! row and column edits (undoable, and listed by `dropped_on_save` when a file chart goes),
//! read live from the cells, and saved.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, ChartKind, ChartRef, ChartValues, NoopNotifier, Notifier, Raw, SheetId,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, SaveFormat, SaveScope};

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/charts.xlsx")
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
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_loaded(doc: &Document, sheet: u32) {
    let g = doc.grid(SheetId(sheet));
    let start = Instant::now();
    while !g.shape().rows_exact {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn save(doc: &mut Document, out: &Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

/// Opens a copy of the chart fixture (saves may replace the opened file).
fn open_copy(dir: &Path) -> Document {
    let p = dir.join("charts.xlsx");
    std::fs::copy(fixture(), &p).unwrap();
    let doc = Document::open(&p, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc
}

fn values(doc: &Document, f: &str) -> Vec<String> {
    let r = doc.chart_reader();
    let mut out = Vec::new();
    r.read(&ChartRef::parse(f).unwrap(), &Cancel::new(), &mut |_, v| {
        out.push(match v {
            Raw::Number(x) => x.to_string(),
            Raw::Text(t) => t.to_string(),
            _ => String::new(),
        })
    })
    .unwrap();
    out
}

fn formula(doc: &Document, chart: usize, series: usize) -> String {
    doc.charts()[chart].chart.series[series]
        .val
        .as_ref()
        .unwrap()
        .formula
        .clone()
        .unwrap()
}

#[test]
fn the_files_charts_are_there_and_read_live_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let c = doc.charts();
    assert_eq!(c.len(), 3);
    assert_eq!(
        c.iter().map(|c| c.sheet.0).collect::<Vec<_>>(),
        vec![0, 0, 1]
    );
    assert!(c.iter().all(|c| c.from_file()));
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    assert_eq!(values(&doc, "Data!$B$2:$B$4"), vec!["120", "135", "150"]);
    assert_eq!(values(&doc, "'my summary'!$A$1"), vec!["Total"]);
    let r = doc.chart_reader();
    assert_eq!(r.len(&ChartRef::parse("Data!$B:$B").unwrap()), Some(11));
    assert_eq!(r.len(&ChartRef::parse("Nope!$B:$B").unwrap()), None);
    // Edits and formulas show in the next reader.
    doc.set_cell(SheetId(0), 1, 1, "=C2*10").unwrap();
    let start = Instant::now();
    while values(&doc, "Data!$B$2")[0] != "800" {
        doc.poll();
        assert!(start.elapsed() < Duration::from_secs(20), "recalc");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn insert_chart_from_a_selection_is_one_undo_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let g0 = doc.charts_generation();
    let sel = CellRange {
        r0: 0,
        c0: 0,
        r1: 10,
        c1: 2,
    };
    let i = doc.insert_chart(SheetId(0), ChartKind::Line, sel).unwrap();
    assert_eq!(i, 3);
    assert!(doc.is_dirty());
    assert_ne!(doc.charts_generation(), g0);
    let c = &doc.charts()[i].chart;
    assert_eq!(c.kind, ChartKind::Line);
    assert_eq!(c.series.len(), 2);
    let s = &c.series[1];
    assert_eq!(
        s.name.as_ref().unwrap().formula.as_deref(),
        Some("Data!$C$1")
    );
    assert_eq!(
        s.cat.as_ref().unwrap().formula.as_deref(),
        Some("Data!$A$2:$A$11")
    );
    assert_eq!(c.anchor.from.col, 4, "right of the selection");
    assert!(doc.undo());
    assert_eq!(doc.charts().len(), 3);
    assert!(doc.redo());
    assert_eq!(doc.charts().len(), 4);
    let moved = vg_core::ChartAnchor::cells(40, 1, 10, 6);
    doc.set_chart_anchor(i, moved).unwrap();
    assert_eq!(doc.charts()[i].chart.anchor, moved);
    assert!(doc.undo());
    assert_eq!(doc.charts()[i].chart.anchor.from.col, 4);
    assert!(doc.set_chart_anchor(99, moved).is_err());
    doc.delete_chart(0).unwrap();
    assert_eq!(doc.charts().len(), 3);
    assert!(doc.undo());
    assert!(doc.charts()[0].from_file());

    // Numbers only: no header, no labels; a scatter chart takes X from the first column.
    let nums = CellRange {
        r0: 1,
        c0: 1,
        r1: 10,
        c1: 2,
    };
    let i = doc
        .insert_chart(SheetId(0), ChartKind::Column, nums)
        .unwrap();
    let c = &doc.charts()[i].chart;
    assert_eq!(c.series.len(), 2);
    assert!(c.series[0].name.is_none() && c.series[0].cat.is_none());
    let i = doc
        .insert_chart(SheetId(0), ChartKind::Scatter, nums)
        .unwrap();
    let c = &doc.charts()[i].chart;
    assert_eq!(c.series.len(), 1);
    assert_eq!(
        c.series[0].cat.as_ref().unwrap().formula.as_deref(),
        Some("Data!$B$2:$B$11")
    );
    assert!(doc
        .insert_chart(SheetId(0), ChartKind::Other, nums)
        .is_err());
}

#[test]
fn row_and_column_edits_move_charts_and_saving_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    // Two rows inserted inside the data: the series grow, the charts below row 1 move down,
    // the pie on the other sheet follows the data.
    doc.insert_rows(SheetId(0), 3, 2).unwrap();
    assert_eq!(formula(&doc, 0, 0), "Data!$B$2:$B$13");
    assert_eq!(formula(&doc, 2, 0), "Data!$C$2:$C$13");
    assert_eq!(doc.charts()[0].chart.anchor.from.row, 1);
    assert_eq!(doc.charts()[0].chart.anchor.to.unwrap().row, 17);
    assert_eq!(doc.charts()[1].chart.anchor.from.row, 19);
    assert_eq!(doc.charts()[2].chart.anchor.from.row, 2, "another sheet");
    assert!(
        doc.dropped_on_save().is_empty(),
        "{:?}",
        doc.dropped_on_save()
    );
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let back = Document::open(&out, noop()).unwrap();
    assert_eq!(back.charts().len(), 3);
    for (a, b) in back.charts().iter().zip(doc.charts()) {
        assert_eq!(a.chart.anchor, b.chart.anchor);
        assert_eq!(
            a.chart
                .sources()
                .map(|s| s.formula.clone())
                .collect::<Vec<_>>(),
            b.chart
                .sources()
                .map(|s| s.formula.clone())
                .collect::<Vec<_>>()
        );
    }
    assert!(back.dropped_on_save().is_empty());
}

#[test]
fn charts_whose_data_or_cells_are_deleted_are_removed_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    // Column C holds the costs: the column chart (both series) and the pie lose data.
    doc.delete_cols(SheetId(0), 2, 1).unwrap();
    assert_eq!(doc.charts().len(), 1);
    assert_eq!(doc.charts()[0].chart.kind, ChartKind::Line);
    let d = doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|f| f == "1 chart on Data (the cells it plots were deleted)"),
        "{d:?}"
    );
    assert!(
        d.iter()
            .any(|f| f == "1 chart on My Summary (the cells it plots were deleted)"),
        "{d:?}"
    );
    assert!(doc.undo());
    assert_eq!(doc.charts().len(), 3);
    assert!(doc.dropped_on_save().is_empty());
    // Rows under the line chart (rows 18-32) deleted; the data stays.
    doc.delete_rows(SheetId(0), 12, 40).unwrap();
    assert_eq!(doc.charts().len(), 2);
    let d = doc.dropped_on_save();
    assert!(
        d.iter()
            .any(|f| f == "1 chart on Data (the cells under it were deleted)"),
        "{d:?}"
    );
    // The column chart lost the rows below row 12: it shrinks.
    assert_eq!(doc.charts()[0].chart.anchor.to.unwrap().row, 12);
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    let back = Document::open(&out, noop()).unwrap();
    assert_eq!(back.charts().len(), 2);
    assert!(doc
        .dropped_by_last_save()
        .iter()
        .any(|f| f.contains("cells under it")));
}

/// Charts removed from the document stay removed on save, however they went: deleted one by
/// one, or all taken by a column delete.
#[test]
fn removing_every_chart_saves_none() {
    for by_edit in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = open_copy(dir.path());
        if by_edit {
            // Columns B:C hold every series of the three charts.
            doc.delete_cols(SheetId(0), 1, 2).unwrap();
        } else {
            while !doc.charts().is_empty() {
                doc.delete_chart(0).unwrap();
            }
        }
        assert!(doc.charts().is_empty());
        let out = dir.path().join("out.xlsx");
        save(&mut doc, &out);
        let z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let parts: Vec<&str> = z
            .file_names()
            .filter(|n| n.contains("drawing") || n.contains("chart"))
            .collect();
        assert!(parts.is_empty(), "by_edit={by_edit}: {parts:?}");
        let back = Document::open(&out, noop()).unwrap();
        assert!(back.charts().is_empty());
        assert!(
            back.dropped_on_save().is_empty(),
            "{:?}",
            back.dropped_on_save()
        );
        if by_edit {
            assert_eq!(
                doc.dropped_by_last_save()
                    .iter()
                    .filter(|f| f.contains("the cells it plots were deleted"))
                    .count(),
                2,
                "{:?}",
                doc.dropped_by_last_save()
            );
        }
    }
}

#[test]
fn a_new_workbook_and_a_csv_save_their_charts() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(noop());
    for (r, (a, b)) in [("x", "y"), ("a", "10"), ("b", "20"), ("c", "15")]
        .iter()
        .enumerate()
    {
        doc.set_cell(SheetId(0), r as u64, 0, a).unwrap();
        doc.set_cell(SheetId(0), r as u64, 1, b).unwrap();
    }
    let sel = CellRange {
        r0: 0,
        c0: 0,
        r1: 3,
        c1: 1,
    };
    doc.insert_chart(SheetId(0), ChartKind::Pie, sel).unwrap();
    let out = dir.path().join("new.xlsx");
    save(&mut doc, &out);
    let back = Document::open(&out, noop()).unwrap();
    assert_eq!(back.charts().len(), 1);
    assert_eq!(back.charts()[0].chart.kind, ChartKind::Pie);
    assert_eq!(
        back.charts()[0].chart.series[0]
            .val
            .as_ref()
            .unwrap()
            .formula
            .as_deref(),
        Some("Sheet1!$B$2:$B$4")
    );

    // A CSV with a header row: its rows are one lower in the workbook.
    let csv = dir.path().join("sales.csv");
    std::fs::write(&csv, "Month,Sales\nJan,5\nFeb,7\nMar,9\n").unwrap();
    let mut doc = Document::open(&csv, noop()).unwrap();
    wait_loaded(&doc, 0);
    let header = doc.grid(SheetId(0)).shape().rows == 3;
    let data = CellRange {
        r0: 0,
        c0: 0,
        r1: 2,
        c1: 1,
    };
    doc.insert_chart(SheetId(0), ChartKind::Column, data)
        .unwrap();
    let before = doc.charts()[0].chart.clone();
    let out = dir.path().join("sales.xlsx");
    save(&mut doc, &out);
    let back = Document::open(&out, noop()).unwrap();
    let c = &back.charts()[0].chart;
    let shift = u32::from(header);
    assert_eq!(c.anchor.from.row, before.anchor.from.row + shift);
    let r = c.series[0].val.as_ref().unwrap().range.as_ref().unwrap();
    assert_eq!(
        r.range.r0,
        before.series[0]
            .val
            .as_ref()
            .unwrap()
            .range
            .as_ref()
            .unwrap()
            .range
            .r0
            + u64::from(shift)
    );
    assert!(
        back.dropped_on_save().is_empty(),
        "{:?}",
        back.dropped_on_save()
    );
    let vals = values(&back, &r.to_formula());
    assert_eq!(vals, vec!["5", "7", "9"]);
}
