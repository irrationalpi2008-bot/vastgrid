//! Charts in the document: read from an XLSX, inserted from a selection, moved or removed by
//! row and column edits (undoable, and listed by `dropped_on_save` when a file chart goes),
//! read live from the cells, and saved.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, ChartKind, ChartRef, ChartValues, NoopNotifier, Notifier, Raw, SheetId,
    Value,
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

/// Makes a row edit as soon as the file (also one just saved, which is opened again) has finished
/// loading; until then they are refused, also when the row count is known already.
fn once_loaded(doc: &mut Document, edit: impl Fn(&mut Document) -> Result<(), vg_doc::DocError>) {
    let start = Instant::now();
    while let Err(e) = edit(doc) {
        let loading = e.to_string().contains("finished loading");
        assert!(loading && start.elapsed() < Duration::from_secs(30), "{e}");
        doc.poll();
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
    once_loaded(&mut doc, |d| d.insert_rows(SheetId(0), 3, 2));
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
    once_loaded(&mut doc, |d| d.delete_rows(SheetId(0), 12, 40));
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

fn part(path: &Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut s = String::new();
    let mut f = z.by_name(name).unwrap_or_else(|_| panic!("no part {name}"));
    std::io::Read::read_to_string(&mut f, &mut s).unwrap();
    s
}

fn open_combo(dir: &Path) -> Document {
    let p = dir.join("combo.xlsx");
    std::fs::copy(fixture().with_file_name("charts_combo.xlsx"), &p).unwrap();
    let doc = Document::open(&p, noop()).unwrap();
    wait_loaded(&doc, 0);
    wait_loaded(&doc, 1);
    doc
}

/// What a chart plots of `f`: the values by their place, and their number.
fn plotted(doc: &Document, f: &str, hidden: bool) -> Vec<String> {
    let r = doc.chart_reader();
    let at = ChartRef::parse(f).unwrap();
    let mut out = vec![String::new(); r.plotted_len(&at, hidden).unwrap() as usize];
    r.read_plotted(&at, hidden, &Cancel::new(), &mut |i, v| {
        assert!(out[i as usize].is_empty(), "{f}: place {i} twice");
        out[i as usize] = match v {
            Raw::Number(x) => x.to_string(),
            Raw::Text(t) => t.to_string(),
            _ => String::new(),
        }
    })
    .unwrap();
    out
}

fn sort_b(doc: &mut Document, descending: bool) {
    let id = doc.sort(
        SheetId(0),
        vec![vg_core::SortKey {
            col: 1,
            descending,
            kind: Default::default(),
        }],
    );
    assert!(matches!(wait_job(doc, id), JobResult::ViewChanged));
}

/// Shows the rows whose column B is at least `min`.
fn filter_b(doc: &mut Document, min: f64) {
    let id = doc.filter(
        SheetId(0),
        vg_core::Pred::Cmp(1, vg_core::CmpOp::Ge, Value::Number(min)),
    );
    assert!(matches!(wait_job(doc, id), JobResult::ViewChanged));
}

#[test]
fn charts_plot_what_a_filter_and_a_sort_show() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let (names, sales) = ("Data!$A$2:$A$11", "Data!$B$2:$B$11");
    let g0 = doc.views_generation();
    filter_b(&mut doc, 180.0);
    assert_ne!(doc.views_generation(), g0);
    assert_eq!(plotted(&doc, sales, false), ["190", "205", "180", "210"]);
    assert_eq!(plotted(&doc, names, false), ["Jun", "Jul", "Aug", "Oct"]);
    // Hidden rows too (plotVisOnly 0): all of them, in place.
    assert_eq!(plotted(&doc, sales, true), values(&doc, sales));
    // Several columns, a row, a hidden row.
    assert_eq!(
        plotted(&doc, "Data!$A$6:$B$8", false),
        ["Jun", "190", "Jul", "205"]
    );
    assert_eq!(plotted(&doc, "Data!$B$7:$C$7", false), ["190", "120"]);
    assert!(plotted(&doc, "Data!$B$2:$C$2", false).is_empty());
    assert_eq!(plotted(&doc, "Data!$B:$B", false).len(), 4);
    // Where rows are on screen.
    let shown = doc.shown_rows(SheetId(0));
    assert_eq!((shown.above(6), shown.above(1), shown.nth(1)), (0, 0, 7));
    // A filter and a sort: the rows shown, in the sort's order; hidden ones stay in place.
    sort_b(&mut doc, true);
    assert_eq!(plotted(&doc, sales, false), ["210", "205", "190", "180"]);
    assert_eq!(plotted(&doc, names, false), ["Oct", "Jul", "Jun", "Aug"]);
    let mut all = values(&doc, sales);
    for (i, v) in [(5, "210"), (6, "205"), (7, "190"), (9, "180")] {
        all[i] = v.to_string();
    }
    assert_eq!(plotted(&doc, sales, true), all);
    assert_eq!(plotted(&doc, "Data!$B$2:$B$8", false), ["205", "190"]);
    // The sort alone.
    doc.clear_view(SheetId(0));
    assert_eq!(plotted(&doc, sales, false), values(&doc, sales));
    sort_b(&mut doc, false);
    let sorted = plotted(&doc, sales, false);
    assert_eq!(sorted[..3], ["110", "120", "135"]);
    assert_eq!((sorted.len(), &*sorted[9]), (10, "210"));
    assert_eq!(plotted(&doc, sales, true), sorted);
    assert!(doc.shown_rows(SheetId(0)).all());
    // Formulas, pivots and other readers of the cells see them where they are.
    assert_eq!(values(&doc, sales)[0], "120");
    let sel = CellRange {
        r0: 0,
        c0: 0,
        r1: 3,
        c1: 1,
    };
    assert_eq!(doc.charted_range(SheetId(0), sel), None);
    doc.clear_view(SheetId(0));
    filter_b(&mut doc, 180.0);
    let r = doc.charted_range(SheetId(0), sel).unwrap();
    assert_eq!((r.r0, r.r1), (6, 10));
}

#[test]
fn a_filter_over_many_rows_reads_the_right_cells() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("many.csv");
    let mut s = String::from("k,v\n");
    for i in 0..60_000u64 {
        // Clusters, gaps longer than a read-through, and single rows.
        let keep = i % 1000 < 3 || i % 7001 == 0 || i > 59_990;
        s.push_str(&format!("{i},{}\n", if keep { i + 1000 } else { 0 }));
    }
    std::fs::write(&p, s).unwrap();
    let mut doc = Document::open(&p, noop()).unwrap();
    wait_loaded(&doc, 0);
    filter_b(&mut doc, 1.0);
    let rows = doc.grid(SheetId(0)).shape().rows;
    let f = format!("{}!$A$1:$B$60000", doc.sheets()[0].name);
    let got = plotted(&doc, &f, false);
    assert_eq!(got.len() as u64, rows * 2);
    assert!(rows > 180);
    let mut last = None;
    for pair in got.chunks(2) {
        let (k, v): (u64, u64) = (pair[0].parse().unwrap(), pair[1].parse().unwrap());
        assert_eq!(v, k + 1000);
        assert!(last < Some(k));
        last = Some(k);
    }
    sort_b(&mut doc, true);
    let mut down = plotted(&doc, &f, false);
    assert_eq!(down[0], "59999");
    let mut back: Vec<String> = Vec::new();
    while !down.is_empty() {
        back.extend(down.split_off(down.len() - 2));
    }
    assert_eq!(back, got);
}

#[test]
fn chart_edits_undo_and_patch_the_files_part() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_combo(dir.path());
    let first = doc.charts()[0].chart.clone();
    assert_eq!(first.more.len(), 1);
    assert!(first.more[0].secondary);
    assert_eq!(
        first.series[0].fill,
        vg_core::SeriesFill::Rgb([0x15, 0x60, 0x82]),
        "accent 1 of the file's theme"
    );
    // Nothing edited: every chart part, the drawings and the theme are the file's.
    let out = dir.path().join("same.xlsx");
    save(&mut doc, &out);
    let src = fixture().with_file_name("charts_combo.xlsx");
    for name in [
        "xl/charts/chart1.xml",
        "xl/charts/chart2.xml",
        "xl/charts/chart3.xml",
        "xl/drawings/drawing1.xml",
        "xl/theme/theme1.xml",
    ] {
        assert_eq!(part(&src, name), part(&out, name), "{name}");
    }

    let mut c = first.clone();
    c.title = Some(vg_core::ChartSource::text("Edited"));
    c.val2_title = None;
    c.legend = false;
    c.series[1].val = Some(vg_core::ChartSource::of(
        ChartRef::parse("Data!$C$2:$C$6").unwrap(),
    ));
    doc.set_chart(0, c.clone()).unwrap();
    assert_eq!(doc.charts()[0].chart, c);
    assert!(doc.undo());
    assert_eq!(doc.charts()[0].chart, first);
    assert!(doc.redo());
    // An edit, then a row inserted into the data: both are in the file.
    once_loaded(&mut doc, |d| d.insert_rows(SheetId(0), 3, 1));
    let mut moved = first.anchor;
    moved.from.row = 12;
    moved.to.as_mut().unwrap().row = 30;
    doc.set_chart_anchor(0, moved).unwrap();
    let out = dir.path().join("edited.xlsx");
    save(&mut doc, &out);
    let x = part(&out, "xl/charts/chart1.xml");
    for want in [
        "<a:t>Edited</a:t>",
        "<c:f>Data!$B$2:$B$12</c:f>",
        "<c:f>Data!$C$2:$C$7</c:f>",
        "<a:t>Month</a:t>",
        "<a:lumMod val=\"75000\"/>",
        "<c:dPt><c:idx val=\"9\"/>",
        "c16:uniqueId",
        "<c:crosses val=\"max\"/>",
    ] {
        assert!(x.contains(want), "{want} in {x}");
    }
    assert!(!x.contains("Costs (EUR)") && !x.contains("<c:legend>"));
    let back = Document::open(&out, noop()).unwrap();
    let b = &back.charts()[0].chart;
    assert_eq!(b.anchor, moved);
    assert_eq!(b.more, first.more);
    assert_eq!(b.series[0].fill, first.series[0].fill);
    assert_eq!(formula(&back, 0, 1), "Data!$C$2:$C$7");
    assert!(back.dropped_on_save().is_empty());
    assert!(doc.dropped_by_last_save().is_empty());
}

#[test]
fn edits_that_make_no_chart_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let old = doc.charts()[0].chart.clone();
    let g = doc.charts_generation();
    let refused = |doc: &mut Document, f: &dyn Fn(&mut vg_core::Chart)| {
        let mut c = old.clone();
        f(&mut c);
        doc.set_chart(0, c).unwrap_err().to_string()
    };
    refused(&mut doc, &|c| c.series.clear());
    refused(&mut doc, &|c| c.series[0].val = None);
    refused(&mut doc, &|c| c.series.swap(0, 1));
    refused(&mut doc, &|c| c.kind = ChartKind::Other);
    let e = refused(&mut doc, &|c| {
        c.series[0].val = Some(vg_core::ChartSource::of(
            ChartRef::parse("Nope!$A$1").unwrap(),
        ))
    });
    assert!(e.contains("sheet"), "{e}");
    assert!(doc.set_chart(99, old.clone()).is_err());
    doc.set_chart(0, old).unwrap();
    assert_eq!(doc.charts_generation(), g);
    assert!(!doc.is_dirty());
}

#[test]
fn a_new_chart_is_edited_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let sel = CellRange {
        r0: 0,
        c0: 0,
        r1: 10,
        c1: 2,
    };
    let i = doc
        .insert_chart(SheetId(0), ChartKind::Column, sel)
        .unwrap();
    let mut c = doc.charts()[i].chart.clone();
    c.set_type(ChartKind::Bar, vg_core::ChartGrouping::Stacked);
    c.title = Some(vg_core::ChartSource::text("New"));
    c.cat_title = Some(vg_core::ChartSource::text("Month"));
    c.val_title = Some(vg_core::ChartSource::of(
        ChartRef::parse("Data!$B$1").unwrap(),
    ));
    c.legend_pos = vg_core::LegendPos::Bottom;
    c.remove_series(0);
    doc.set_chart(i, c).unwrap();
    let c = doc.charts()[i].chart.clone();
    // A title from a cell carries its text (LibreOffice shows that).
    let t = c.val_title.as_ref().unwrap();
    assert_eq!(t.cache[0], Value::Text("Sales".into()));
    let out = dir.path().join("new.xlsx");
    save(&mut doc, &out);
    let back = Document::open(&out, noop()).unwrap();
    // The other sheet's chart comes after it now.
    let mut b = back.charts()[2].chart.clone();
    b.series[0].file_id = None;
    // Colours are written out.
    b.series[0].fill = c.series[0].fill;
    b.series[0].color_no = c.series[0].color_no;
    assert_eq!(b, c);
}
