//! Pivot tables in the document: read from an XLSX, inserted (on a new or an existing sheet)
//! from a range, a table or a CSV with headers, refreshed, moved or removed by row and column
//! edits (undoable, and listed by `dropped_on_save` when a file pivot goes), and saved.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    CellRange, CellRef, ChartRef, ChartValues, NoopNotifier, Notifier, PivotAgg, PivotBase,
    PivotDateUnit, PivotFieldOptions, PivotFilter, PivotForm, PivotOutput, PivotShow, PivotSort,
    PivotSource, PivotSpec, PivotValue, Raw, SheetId,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, PivotTarget, SaveFormat, SaveScope};

fn noop() -> Arc<dyn Notifier> {
    Arc::new(NoopNotifier)
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx/pivots.xlsx")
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
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn save(doc: &mut Document, out: &Path) {
    let id = doc.save(out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    let r = wait_job(doc, id);
    assert!(matches!(r, JobResult::Saved(_)), "{r:?}");
}

fn open(p: &Path) -> Document {
    let doc = Document::open(p, noop()).unwrap();
    for i in 0..doc.sheets().len() as u32 {
        wait_loaded(&doc, i);
    }
    doc
}

fn open_copy(dir: &Path) -> Document {
    let p = dir.join("pivots.xlsx");
    std::fs::copy(fixture(), &p).unwrap();
    open(&p)
}

/// Cell texts of `range` (`Sheet!A1:B2`), row by row.
fn cells(doc: &Document, range: &str) -> Vec<String> {
    let r = doc.chart_reader();
    let mut out = Vec::new();
    r.read(
        &ChartRef::parse(range).unwrap(),
        &vg_core::Cancel::new(),
        &mut |_, v| {
            out.push(match v {
                Raw::Number(x) => x.to_string(),
                Raw::Text(t) => t.to_string(),
                _ => String::new(),
            })
        },
    )
    .unwrap();
    out
}

fn compute(doc: &Document, src: &PivotSource, spec: &PivotSpec) -> PivotOutput {
    doc.start_pivot(src, spec).unwrap().wait().unwrap()
}

fn data_source(r1: u64) -> PivotSource {
    PivotSource::Range(ChartRef {
        sheet: "Data".into(),
        range: CellRange {
            r0: 0,
            c0: 0,
            r1,
            c1: 2,
        },
    })
}

fn by_region() -> PivotSpec {
    PivotSpec {
        rows: vec![0],
        cols: vec![],
        values: vec![PivotValue::new(2, PivotAgg::Sum)],
        filters: vec![],
        ..Default::default()
    }
}

fn range(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

#[test]
fn file_pivots_are_kept_on_save() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    assert_eq!(doc.pivots().len(), 2);
    assert!(doc
        .pivots()
        .iter()
        .all(|p| p.sheet == SheetId(1) && p.from_file()));
    assert!(doc.pivots()[0].refreshable());
    assert!(!doc.dropped_on_save().iter().any(|d| d.contains("pivot")));
    assert_eq!(
        doc.pivot_at(SheetId(1), CellRef { row: 0, col: 1 }),
        Some(0)
    );
    assert_eq!(
        doc.pivot_at(SheetId(1), CellRef { row: 4, col: 4 }),
        Some(1)
    );
    assert_eq!(
        doc.pivot_at(SheetId(1), CellRef { row: 1, col: 0 }),
        Some(0)
    );
    assert_eq!(doc.pivot_at(SheetId(1), CellRef { row: 7, col: 0 }), None);
    let out = dir.path().join("out.xlsx");
    save(&mut doc, &out);
    assert!(
        doc.dropped_by_last_save().is_empty(),
        "{:?}",
        doc.dropped_by_last_save()
    );
    let back = open(&out);
    assert_eq!(back.pivots().len(), 2);
    assert_eq!(back.pivots()[0].pivot, doc.pivots()[0].pivot);
    assert_eq!(
        cells(&back, "Report!A4:B7"),
        [
            "East",
            "40",
            "North",
            "5",
            "West",
            "60",
            "Grand Total",
            "105"
        ]
    );
}

#[test]
fn row_and_column_edits_move_pivots_and_sources() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    // Rows inserted inside the source grow it; rows above the pivots move them.
    doc.insert_rows(SheetId(0), 3, 2).unwrap();
    assert_eq!(doc.pivots()[0].pivot.source, data_source(7));
    doc.insert_rows(SheetId(1), 0, 1).unwrap();
    assert_eq!(doc.pivots()[0].pivot.location, range(3, 0, 7, 1));
    assert_eq!(doc.pivots()[1].pivot.location, range(3, 3, 6, 4));
    // A column inserted left of both moves them.
    doc.insert_cols(SheetId(1), 0, 1).unwrap();
    assert_eq!(doc.pivots()[0].pivot.location, range(3, 1, 7, 2));
    // Undo puts everything back, redo moves them again.
    assert!(doc.undo() && doc.undo() && doc.undo());
    assert_eq!(doc.pivots()[0].pivot.location, range(2, 0, 6, 1));
    assert_eq!(doc.pivots()[0].pivot.source, data_source(5));
    assert!(doc.redo() && doc.redo() && doc.redo());
    let out = dir.path().join("moved.xlsx");
    save(&mut doc, &out);
    let back = open(&out);
    assert_eq!(back.pivots()[0].pivot.location, range(3, 1, 7, 2));
    assert_eq!(back.pivots()[0].pivot.source, data_source(7));
    assert!(back.pivots()[0].from_file());
    assert_eq!(cells(&back, "Report!B5:C5"), ["East", "40"]);
}

#[test]
fn edits_through_a_pivot_drop_it_and_report_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let g = doc.pivots_generation();
    // A row deleted inside PivotTable1 (and PivotTable2).
    doc.delete_rows(SheetId(1), 4, 1).unwrap();
    assert!(doc.pivots().is_empty());
    assert!(doc.pivots_generation() > g);
    let d = doc.dropped_on_save();
    assert!(
        d.iter().any(|x| x == "pivot table 'PivotTable1' on Report (rows or columns were inserted or deleted inside it)"),
        "{d:?}"
    );
    let out = dir.path().join("cut.xlsx");
    save(&mut doc, &out);
    assert!(doc
        .dropped_by_last_save()
        .iter()
        .any(|x| x.contains("PivotTable2")));
    assert!(open(&out).pivots().is_empty());
    // The source's columns changed: dropped too.
    let mut doc = open_copy(dir.path());
    doc.insert_cols(SheetId(0), 1, 1).unwrap();
    assert!(doc.pivots().is_empty());
    assert!(doc
        .dropped_on_save()
        .iter()
        .any(|x| x.contains("columns were inserted or deleted in its source data")));
    assert!(doc.undo());
    assert_eq!(doc.pivots().len(), 2);
    assert!(!doc.dropped_on_save().iter().any(|x| x.contains("pivot")));
}

#[test]
fn insert_on_a_new_sheet_undo_redo_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let src = doc.pivot_source_for(SheetId(0), range(0, 0, 5, 2)).unwrap();
    assert_eq!(src, data_source(5));
    assert_eq!(
        doc.pivot_fields(&src).unwrap(),
        ["Region", "Product", "Sales"]
    );
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![PivotValue::new(2, PivotAgg::Average)],
        filters: vec![],
        ..Default::default()
    };
    let out = compute(&doc, &src, &spec);
    let i = doc
        .insert_pivot(src.clone(), spec.clone(), &out, PivotTarget::NewSheet)
        .unwrap();
    assert_eq!(doc.sheets().len(), 3);
    assert_eq!(doc.sheets()[2].name, "Sheet3");
    let p = &doc.pivots()[i];
    assert_eq!(p.sheet, SheetId(2));
    assert_eq!(p.pivot.name, "PivotTable1");
    assert_eq!(p.pivot.location, range(2, 0, 7, 3));
    assert_eq!(
        cells(&doc, "Sheet3!A3:D5"),
        [
            "Average of Sales",
            "Product",
            "",
            "",
            "Region",
            "A",
            "B",
            "Grand Total",
            "East",
            "10",
            "30",
            "20"
        ]
    );
    assert!(doc.undo());
    assert_eq!(doc.sheets().len(), 2);
    assert_eq!(doc.pivots().len(), 2);
    assert!(doc.redo());
    assert_eq!(doc.sheets().len(), 3);
    assert_eq!(cells(&doc, "Sheet3!A6:D6"), ["North", "5", "", "5"]);
    let path = dir.path().join("new.xlsx");
    save(&mut doc, &path);
    assert!(
        doc.dropped_by_last_save().is_empty(),
        "{:?}",
        doc.dropped_by_last_save()
    );
    let back = open(&path);
    assert_eq!(back.pivots().len(), 3);
    let q = back
        .pivots()
        .iter()
        .find(|p| p.sheet == SheetId(2))
        .unwrap();
    assert_eq!(q.pivot.spec.as_ref(), Some(&spec));
    assert_eq!(q.pivot.location, range(2, 0, 7, 3));
    assert_eq!(q.pivot.source, src);
    assert_eq!(
        cells(&back, "Sheet3!A8:D8"),
        ["Grand Total", "18.333333333333332", "25", "21"]
    );
}

#[test]
fn refresh_after_an_edit_and_change_layout() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    doc.set_cell(SheetId(0), 1, 2, "100").unwrap();
    let src = doc.pivots()[0].pivot.source.clone();
    let spec = doc.pivots()[0].pivot.spec.clone().unwrap();
    let out = compute(&doc, &src, &spec);
    assert_eq!(out.page_rows, 2);
    doc.update_pivot(0, spec.clone(), &out).unwrap();
    assert!(!doc.pivots()[0].from_file());
    assert_eq!(cells(&doc, "Report!A1:B1"), ["Product", "(All)"]);
    assert_eq!(cells(&doc, "Report!B4"), ["130"]);
    assert_eq!(cells(&doc, "Report!B7"), ["195"]);
    // A smaller layout clears the cells it no longer covers; a filter shows above it.
    let mut spec2 = by_region();
    spec2.filters = vec![PivotFilter {
        field: 1,
        hidden: vec!["B".into()],
    }];
    let out2 = compute(&doc, &src, &spec2);
    doc.update_pivot(0, spec2, &out2).unwrap();
    assert_eq!(cells(&doc, "Report!A1:B1"), ["Product", "A"]);
    assert_eq!(
        cells(&doc, "Report!A4:B7"),
        [
            "East",
            "100",
            "North",
            "5",
            "West",
            "40",
            "Grand Total",
            "145"
        ]
    );
    // An overlapping layout is refused.
    let wide = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![PivotValue::new(2, PivotAgg::Max)],
        filters: vec![],
        ..Default::default()
    };
    let out3 = compute(&doc, &src, &wide);
    assert!(doc.update_pivot(0, wide, &out3).is_err());
    assert!(doc.undo());
    assert_eq!(cells(&doc, "Report!B4"), ["130"]);
    assert!(doc.undo());
    assert!(doc.pivots()[0].from_file());
    assert_eq!(cells(&doc, "Report!B4"), ["40"]);
}

#[test]
fn insert_on_an_existing_sheet_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let src = data_source(5);
    let out = compute(&doc, &src, &by_region());
    // Over PivotTable2: refused.
    let at = PivotTarget::Cell(SheetId(1), CellRef { row: 4, col: 4 });
    assert!(doc
        .insert_pivot(src.clone(), by_region(), &out, at)
        .is_err());
    // A field on both rows and filters is refused.
    let mut bad = by_region();
    bad.filters.push(PivotFilter {
        field: 0,
        hidden: vec![],
    });
    assert!(doc.start_pivot(&src, &bad).is_err());
    let at = PivotTarget::Cell(SheetId(0), CellRef { row: 0, col: 5 });
    let i = doc.insert_pivot(src, by_region(), &out, at).unwrap();
    assert_eq!(doc.pivots()[i].pivot.name, "PivotTable1");
    assert_eq!(cells(&doc, "Data!F1:G1"), ["Region", "Sum of Sales"]);
    doc.delete_pivot(i).unwrap();
    assert_eq!(doc.pivots().len(), 2);
    assert_eq!(cells(&doc, "Data!F1:G1"), Vec::<String>::new());
    assert!(doc.undo());
    assert_eq!(doc.pivots().len(), 3);
}

#[test]
fn csv_with_headers_streams_and_saves() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("big.csv");
    let rows = 400_000u64;
    let mut text = String::from("city,kind,amount\n");
    let cities = ["Oslo", "Lima", "Pune", "Kyiv"];
    for r in 0..rows {
        text.push_str(&format!(
            "{},{},{}\n",
            cities[(r % 4) as usize],
            r % 3,
            r % 10
        ));
    }
    std::fs::write(&csv, text).unwrap();
    let mut doc = open(&csv);
    let src = doc.pivot_source_for(SheetId(0), range(5, 1, 5, 1)).unwrap();
    assert_eq!(
        src,
        PivotSource::Range(ChartRef {
            sheet: doc.sheets()[0].name.clone(),
            range: range(0, 0, rows, 2)
        })
    );
    assert_eq!(doc.pivot_fields(&src).unwrap(), ["city", "kind", "amount"]);
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![1],
        values: vec![PivotValue::new(2, PivotAgg::Sum)],
        filters: vec![],
        ..Default::default()
    };
    // Starting the job does not wait for the rows.
    let t = Instant::now();
    let job = doc.start_pivot(&src, &spec).unwrap();
    assert!(t.elapsed() < Duration::from_millis(500));
    let out = job.wait().unwrap();
    assert_eq!(out.layout.records, rows);
    let total: f64 = (0..rows).map(|r| (r % 10) as f64).sum();
    assert_eq!(out.cells.last().unwrap()[4], vg_core::Value::Number(total));
    doc.insert_pivot(src.clone(), spec.clone(), &out, PivotTarget::NewSheet)
        .unwrap();
    let path = dir.path().join("big.xlsx");
    save(&mut doc, &path);
    let back = open(&path);
    assert_eq!(back.pivots().len(), 1);
    assert_eq!(back.pivots()[0].pivot.source, src);
    assert_eq!(back.pivots()[0].pivot.spec.as_ref(), Some(&spec));
    // The pivot's cells were saved as numbers.
    assert_eq!(
        cells(&back, "Sheet2!A9:E9"),
        ["Grand Total", "600003", "599997", "600000", "1800000"]
    );
}

#[test]
fn table_sources_follow_the_table() {
    use vg_core::{
        Cancel, DateSystem, ListColumn, ListObject, MemTable, SheetFeed, StyleSheet, Value,
    };
    use vg_xlsx::{TableFeed, WriteBook, WriteOptions};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("table.xlsx");
    let t = |s: &str| Value::Text(s.into());
    let n = Value::Number;
    let col = |s: &str| ListColumn {
        name: s.into(),
        ..Default::default()
    };
    let table = ListObject {
        name: "Orders".into(),
        sheet: SheetId(0),
        range: range(0, 0, 4, 1),
        header_rows: 1,
        totals_rows: 0,
        columns: vec![col("Item"), col("Qty")],
        auto_filter: true,
        filter: Default::default(),
        removed_columns: Vec::new(),
        dxfs: Default::default(),
        style: None,
    };
    let mem = MemTable::from_rows(
        None,
        vec![
            vec![t("Item"), t("Qty")],
            vec![t("Fig"), n(2.0)],
            vec![t("Pear"), n(4.0)],
            vec![t("Fig"), n(10.0)],
            vec![t("Plum"), n(1.0)],
        ],
    );
    let feed = TableFeed::new(&mem, "Orders".to_string());
    let refs: Vec<&dyn SheetFeed> = vec![&feed];
    vg_xlsx::write_workbook(
        &path,
        &WriteBook {
            sheets: &refs,
            styles: &StyleSheet::default(),
            names: &[],
            tables: std::slice::from_ref(&table),
            keep: None,
        },
        &WriteOptions {
            full_calc_on_load: false,
            date_system: DateSystem::Y1900,
            split_over_limit: false,
            max_rows: vg_core::MAX_ROWS_XLSX,
            active: None,
        },
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    let mut doc = open(&path);
    // A cell of the table, or the whole table: the table by name.
    let src = doc.pivot_source_for(SheetId(0), range(2, 1, 2, 1)).unwrap();
    assert_eq!(src, PivotSource::Named("Orders".into()));
    assert_eq!(
        doc.pivot_source_for(SheetId(0), range(0, 0, 4, 1)).unwrap(),
        src
    );
    // Part of it: that range.
    assert!(matches!(
        doc.pivot_source_for(SheetId(0), range(0, 0, 2, 1)).unwrap(),
        PivotSource::Range(_)
    ));
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        filters: vec![],
        ..Default::default()
    };
    let out = compute(&doc, &src, &spec);
    doc.insert_pivot(
        src.clone(),
        spec.clone(),
        &out,
        PivotTarget::Cell(SheetId(0), CellRef { row: 0, col: 4 }),
    )
    .unwrap();
    assert_eq!(
        cells(&doc, "Orders!E2:F4"),
        ["Fig", "12", "Pear", "4", "Plum", "1"]
    );
    let saved = dir.path().join("table_pivot.xlsx");
    save(&mut doc, &saved);
    let back = open(&saved);
    assert_eq!(back.pivots()[0].pivot.source, src);
    let again = compute(&back, &src, &spec);
    assert_eq!(again.cells, out.cells);
}

/// Types date, city, amount into Data!E1:G5 and returns that source.
fn dated(doc: &mut Document) -> PivotSource {
    let rows = [
        ["date", "city", "amount"],
        ["2023-11-05", "Oslo", "10"],
        ["2024-02-29", "Lima", "20"],
        ["1/15/2024", "Oslo", "30"],
        ["2024-02-01", "Oslo", "44"],
    ];
    for (r, row) in rows.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            doc.set_cell(SheetId(0), r as u64, 4 + c as u32, v).unwrap();
        }
    }
    PivotSource::Range(ChartRef {
        sheet: "Data".into(),
        range: range(0, 4, 4, 6),
    })
}

/// The dates of a CSV are text in the file: they are grouped as Excel would read them.
#[test]
fn csv_dates_are_grouped() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("dated.csv");
    std::fs::write(&csv, "date,n\n2023-11-05,10\n1/15/2024,30\n2024-02-01,44\n").unwrap();
    let doc = open(&csv);
    let src = doc.pivot_source_for(SheetId(0), range(0, 0, 0, 0)).unwrap();
    let mut spec = PivotSpec {
        rows: vec![0],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        ..Default::default()
    };
    let fields = doc.pivot_fields(&src).unwrap();
    spec.group_dates(0, &[PivotDateUnit::Years], None, None, &fields);
    let out = compute(&doc, &src, &spec);
    let body: Vec<String> = out.cells[1..3]
        .iter()
        .flatten()
        .map(vg_core::item_text)
        .collect();
    assert_eq!(body, ["2023", "10", "2024", "74"]);
}

fn opt(field: u32, subtotal: bool, sort: PivotSort) -> PivotFieldOptions {
    PivotFieldOptions {
        field,
        subtotal,
        sort,
    }
}

/// Every layout option, sort, grouping, function and "show values as" comes back from a saved
/// file, where the pivot can be changed and refreshed to the same cells.
#[test]
fn layouts_survive_a_save_and_stay_refreshable() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let src = dated(&mut doc);
    let fields = doc.pivot_fields(&src).unwrap();
    let base = |form, rows: Vec<u32>| PivotSpec {
        rows,
        values: vec![PivotValue::new(2, PivotAgg::Sum)],
        form,
        ..Default::default()
    };
    let by_value = PivotSort::Value {
        value: 0,
        descending: true,
    };
    let mut specs = Vec::new();
    // Dates by three units, subtotals, compact.
    let mut s = base(PivotForm::Compact, vec![0, 1]);
    s.set_option(opt(0, true, PivotSort::Ascending));
    s.group_dates(
        0,
        &[
            PivotDateUnit::Months,
            PivotDateUnit::Quarters,
            PivotDateUnit::Years,
        ],
        None,
        None,
        &fields,
    );
    specs.push(s);
    // Outline, subtotals below, sorted by value; every function.
    let mut s = base(PivotForm::Outline, vec![1, 2]);
    s.subtotals_below = true;
    s.set_option(opt(1, true, by_value.clone()));
    s.set_option(opt(2, false, PivotSort::Descending));
    s.values = PivotAgg::ALL.map(|a| PivotValue::new(2, a)).to_vec();
    s.values[3].num_fmt = Some("#,##0.00".into());
    s.values[4].num_fmt = Some("0.0\" kg\"".into());
    s.values[5].name = Some("P".into());
    specs.push(s);
    // Bins with given limits on the columns, years only (the days are not shown), no totals.
    let mut s = base(PivotForm::Tabular, vec![0]);
    s.group_dates(
        0,
        &[PivotDateUnit::Days, PivotDateUnit::Years],
        None,
        None,
        &fields,
    );
    s.rows = vec![3];
    s.cols = vec![2];
    s.group_numbers(2, 25.0, Some(0.0), Some(40.0), 3);
    s.hide_row_totals = true;
    s.hide_col_totals = true;
    specs.push(s);
    // Show values as, with a column subtotal and a manual order.
    let mut s = base(PivotForm::Compact, vec![]);
    s.cols = vec![1, 2];
    s.set_option(opt(
        1,
        true,
        PivotSort::Manual(vec!["Oslo".into(), "Lima".into()]),
    ));
    let shows = [
        PivotShow::PercentOfGrand,
        PivotShow::PercentOfRow,
        PivotShow::PercentOfCol,
        PivotShow::Difference {
            field: 1,
            base: PivotBase::Previous,
        },
        PivotShow::Difference {
            field: 2,
            base: PivotBase::Item("20".into()),
        },
        PivotShow::RunningTotal { field: 2 },
        PivotShow::Rank {
            field: 1,
            descending: true,
        },
    ];
    s.values = shows
        .map(|show| PivotValue {
            show,
            ..PivotValue::new(2, PivotAgg::Sum)
        })
        .to_vec();
    specs.push(s);
    let mut outs = Vec::new();
    for spec in &specs {
        let out = compute(&doc, &src, spec);
        doc.insert_pivot(src.clone(), spec.clone(), &out, PivotTarget::NewSheet)
            .unwrap();
        outs.push(out);
    }
    assert_eq!(
        cells(&doc, "Sheet3!A3:B14"),
        [
            "Row Labels",
            "Sum of amount",
            "2023",
            "10",
            "Qtr4",
            "10",
            "Nov",
            "10",
            "Oslo",
            "10",
            "2024",
            "94",
            "Qtr1",
            "94",
            "Jan",
            "30",
            "Oslo",
            "30",
            "Feb",
            "64",
            "Lima",
            "20",
            "Oslo",
            "44"
        ]
    );
    let path = dir.path().join("layouts.xlsx");
    save(&mut doc, &path);
    assert!(doc.dropped_by_last_save().is_empty());
    let mut back = open(&path);
    // After the two pivots of the fixture.
    assert_eq!(back.pivots().len(), 2 + specs.len());
    for (i, (spec, out)) in (2..).zip(specs.iter().zip(&outs)) {
        let p = back.pivots()[i].clone();
        assert_eq!(p.pivot.spec.as_ref(), Some(spec), "pivot {i}");
        assert_eq!(p.pivot.fields, fields);
        let again = compute(&back, &p.pivot.source, spec);
        assert_eq!(again.cells, out.cells, "pivot {i}");
        back.update_pivot(i, spec.clone(), &again).unwrap();
        assert!(!back.pivots()[i].from_file());
    }
}

/// Number formats of the value fields and the indents of compact form are cell formats; they
/// go away when the layout no longer asks for them.
#[test]
fn formats_follow_the_layout() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let src = data_source(5);
    let mut spec = PivotSpec {
        rows: vec![0, 1],
        values: vec![PivotValue::new(2, PivotAgg::Sum); 2],
        form: PivotForm::Compact,
        ..Default::default()
    };
    spec.values[0].num_fmt = Some("0.000".into());
    spec.values[1].show = PivotShow::PercentOfGrand;
    let mut bad = spec.clone();
    bad.values[0].num_fmt = Some("[Red".into());
    assert!(doc.start_pivot(&src, &bad).is_err());
    let out = compute(&doc, &src, &spec);
    let i = doc
        .insert_pivot(src.clone(), spec.clone(), &out, PivotTarget::NewSheet)
        .unwrap();
    let fmt = |d: &Document, r, c| {
        d.cell_numfmt(SheetId(2), r, c)
            .map(|f| f.to_string())
            .filter(|f| f != "General")
    };
    let indent = |d: &Document, r| d.cell_xf(SheetId(2), r, 0).indent;
    let check = |d: &Document| {
        assert_eq!(cells(d, "Sheet3!A5"), ["A"]);
        assert_eq!((indent(d, 3), indent(d, 4)), (0, 1));
        assert_eq!(fmt(d, 4, 1).as_deref(), Some("0.000"));
        assert_eq!(fmt(d, 4, 2).as_deref(), Some("0.00%"));
        assert_eq!(fmt(d, 2, 1), None);
    };
    check(&doc);
    let path = dir.path().join("formats.xlsx");
    save(&mut doc, &path);
    check(&open(&path));
    // The same change on the pivot as inserted and as read from the file.
    for mut d in [doc, open(&path)] {
        let mut plain = spec.clone();
        plain.form = PivotForm::Tabular;
        plain.values.truncate(1);
        plain.values[0].num_fmt = None;
        let out = compute(&d, &src, &plain);
        d.update_pivot(i, plain, &out).unwrap();
        for r in 2..9 {
            assert_eq!(indent(&d, r), 0, "row {r}");
            assert_eq!((fmt(&d, r, 1), fmt(&d, r, 2)), (None, None), "row {r}");
        }
        assert!(d.undo());
        check(&d);
    }
}

fn zip_part(p: &Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut s = String::new();
    std::io::Read::read_to_string(&mut z.by_name(name).unwrap(), &mut s).unwrap();
    s
}

/// The fixture with the definition of PivotTable1 changed by `f`.
fn fixture_with(dir: &Path, f: impl Fn(String) -> String) -> PathBuf {
    fixture_parts(dir, |n, t| match n {
        "xl/pivotTables/pivotTable1.xml" => f(t),
        _ => t,
    })
}

/// The fixture with its parts (name, text) changed by `f`.
fn fixture_parts(dir: &Path, f: impl Fn(&str, String) -> String) -> PathBuf {
    use std::io::Write as _;
    let mut z = zip::ZipArchive::new(std::fs::File::open(fixture()).unwrap()).unwrap();
    let names: Vec<String> = z.file_names().map(String::from).collect();
    drop(z.by_index(0));
    let p = dir.join("options.xlsx");
    let mut out = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
    for n in names {
        let mut text = zip_part(&fixture(), &n);
        if n == "xl/styles.xml" {
            text = text.replace(
                "</styleSheet>",
                "<dxfs count=\"1\"><dxf><font><b/></font></dxf></dxfs></styleSheet>",
            );
        }
        text = f(&n, text);
        out.start_file(n, zip::write::SimpleFileOptions::default())
            .unwrap();
        out.write_all(text.as_bytes()).unwrap();
    }
    out.finish().unwrap();
    p
}

/// A changed or refreshed pivot of a file keeps its options, style, alternative text and
/// formats, these with their items renumbered; what cannot stay is named before the save.
#[test]
fn a_refresh_keeps_the_options_of_a_file_pivot() {
    let dir = tempfile::tempdir().unwrap();
    let area = |x: &str| {
        format!("<pivotArea dataOnly=\"0\" labelOnly=\"1\" fieldPosition=\"0\"><references count=\"1\"><reference field=\"0\" count=\"1\"><x v=\"{x}\"/></reference></references></pivotArea>")
    };
    let west = area("2");
    let all = "<format dxfId=\"0\"><pivotArea type=\"all\" dataOnly=\"0\" outline=\"0\" fieldPosition=\"0\"/></format>";
    let ext = "<extLst><ext uri=\"{962EF5D1-5CA2-4c93-8EF4-DBF5C05439D2}\" xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\"><x14:pivotTableDefinition altText=\"Sales &amp; more\" hideValuesRow=\"1\"/></ext></extLst>";
    let path = fixture_with(dir.path(), |t| {
        let t = t
            .replace("dataCaption=\"Values\"", "dataCaption=\"Figures\" enableDrill=\"0\"")
            .replace("useAutoFormatting=\"1\"", "useAutoFormatting=\"0\"")
            .replace("indent=\"0\"", "indent=\"3\" chartFormat=\"2\"")
            .replace("hier=\"-1\"/>", "hier=\"-1\" cap=\"Goods\"/>")
            .replace("PivotStyleLight16", "PivotStyleDark3")
            .replace("showRowStripes=\"0\"", "showRowStripes=\"1\"")
            .replace(
                "<pivotTableStyleInfo",
                &format!(
                    "<formats count=\"2\">{all}<format dxfId=\"0\">{west}</format></formats><chartFormats count=\"1\"><chartFormat chart=\"1\" format=\"0\" series=\"1\"><pivotArea type=\"data\" outline=\"0\" fieldPosition=\"0\"><references count=\"1\"><reference field=\"4294967294\" count=\"1\" selected=\"0\"><x v=\"0\"/></reference></references></pivotArea></chartFormat></chartFormats><pivotTableStyleInfo"
                ),
            );
        t.replace(
            "</pivotTableDefinition>",
            &format!("{ext}</pivotTableDefinition>"),
        )
    });
    let mut doc = open(&path);
    // A new region sorted before West moves it from item 2 to 3.
    doc.set_cell(SheetId(0), 1, 0, "South").unwrap();
    let src = doc.pivots()[0].pivot.source.clone();
    let spec = doc.pivots()[0].pivot.spec.clone().unwrap();
    let out = compute(&doc, &src, &spec);
    assert_eq!(cells(&doc, "Report!A6"), ["West"]);
    doc.update_pivot(0, spec.clone(), &out).unwrap();
    let d = doc.dropped_on_save();
    assert!(!d.iter().any(|x| x.contains("pivot")), "{d:?}");
    let saved = dir.path().join("kept.xlsx");
    save(&mut doc, &saved);
    let t = zip_part(&saved, "xl/pivotTables/pivotTable1.xml");
    let now = area(
        &out.layout
            .items_of(0)
            .unwrap()
            .items
            .iter()
            .position(|v| *v == vg_core::Value::Text("West".into()))
            .unwrap()
            .to_string(),
    );
    assert!(now.contains("v=\"3\""), "{now}");
    for want in [
        "dataCaption=\"Figures\"",
        "enableDrill=\"0\"",
        "useAutoFormatting=\"0\"",
        "indent=\"3\"",
        "chartFormat=\"2\"",
        "cap=\"Goods\"",
        "PivotStyleDark3",
        "showRowStripes=\"1\"",
        ext,
        all,
        "<chartFormats count=\"1\"><chartFormat chart=\"1\"",
    ] {
        assert!(t.contains(want), "{want}\n{t}");
    }
    assert!(
        t.contains("<reference field=\"0\" count=\"1\"><x v=\"3\"/>"),
        "{t}"
    );
    assert!(zip_part(&saved, "xl/styles.xml").contains("<dxfs count=\"1\">"));
    assert!(open(&saved).pivots()[0].refreshable());

    // Another layout: the format of West's label and the caption of the filter have lost their place.
    let mut doc = open(&path);
    let mut moved = spec.clone();
    moved.rows = vec![1];
    moved.filters = vec![];
    let out = compute(&doc, &src, &moved);
    doc.update_pivot(0, moved, &out).unwrap();
    let lost = "1 cell format of pivot table 'PivotTable1' on Report (it was changed or refreshed)";
    let d = doc.dropped_on_save();
    assert_eq!(
        d.iter().filter(|x| x.contains("pivot")).collect::<Vec<_>>(),
        ["the settings of report filter 'Product' of pivot table 'PivotTable1' on Report (it was changed or refreshed)", lost]
    );
    let saved = dir.path().join("moved.xlsx");
    save(&mut doc, &saved);
    assert!(doc.dropped_by_last_save().iter().any(|x| x == lost));
    let t = zip_part(&saved, "xl/pivotTables/pivotTable1.xml");
    assert!(
        t.contains(&format!("<formats count=\"1\">{all}</formats>")),
        "{t}"
    );
    // Undo in time brings it all back.
    let mut doc = open(&path);
    let out = compute(&doc, &src, &spec);
    doc.update_pivot(0, spec, &out).unwrap();
    assert!(doc.undo() && doc.pivots()[0].from_file());
}

/// The file's own style definitions are not kept: said so, refreshed or not.
#[test]
fn a_custom_style_is_named_before_it_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_with(dir.path(), |t| {
        t.replace("PivotStyleLight16", "House style")
    });
    let d = open(&path).dropped_on_save();
    assert!(
        d.iter()
            .any(|x| x
                == "the definition of style 'House style' of pivot table 'PivotTable1' on Report"),
        "{d:?}"
    );
}

/// A pivot with nothing to show can be written and saved: no list in its parts is empty.
#[test]
fn an_empty_pivot_saves() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_copy(dir.path());
    let src = data_source(5);
    let spec = PivotSpec {
        rows: vec![],
        cols: vec![1],
        form: PivotForm::Compact,
        filters: vec![PivotFilter {
            field: 0,
            hidden: ["East", "North", "West"].map(String::from).to_vec(),
        }],
        ..Default::default()
    };
    let out = compute(&doc, &src, &spec);
    doc.insert_pivot(src, spec.clone(), &out, PivotTarget::NewSheet)
        .unwrap();
    let p = dir.path().join("empty.xlsx");
    save(&mut doc, &p);
    let t = zip_part(&p, "xl/pivotTables/pivotTable3.xml");
    assert!(!t.contains("count=\"0\""), "{t}");
    let back = open(&p);
    assert_eq!(back.pivots()[2].pivot.spec.as_ref(), Some(&spec));
}

/// Refreshes PivotTable1 of `path` as `change` lays it out and saves it: the table and cache
/// definitions written, and the warnings about pivots.
fn refreshed(path: &Path, change: impl Fn(&mut PivotSpec)) -> (String, String, Vec<String>) {
    let mut doc = open(path);
    let p = doc.pivots()[0].pivot.clone();
    let mut spec = p.spec.expect("understood");
    change(&mut spec);
    let out = compute(&doc, &p.source, &spec);
    // Room for a wider table.
    while doc.pivots().len() > 1 {
        doc.delete_pivot(1).unwrap();
    }
    doc.update_pivot(0, spec, &out).unwrap();
    let lost = doc.dropped_on_save();
    let saved = path.with_file_name("refreshed.xlsx");
    save(&mut doc, &saved);
    (
        zip_part(&saved, "xl/pivotTables/pivotTable1.xml"),
        zip_part(&saved, "xl/pivotCache/pivotCacheDefinition1.xml"),
        lost.into_iter().filter(|l| l.contains("pivot")).collect(),
    )
}

/// Formats of value fields stay with the field that shows the same thing, not with another
/// summary of its column.
#[test]
fn value_formats_follow_their_value_field() {
    let dir = tempfile::tempdir().unwrap();
    let format = |dxf: u32, v: u32| {
        format!("<format dxfId=\"{dxf}\"><pivotArea outline=\"0\" fieldPosition=\"0\"><references count=\"1\"><reference field=\"4294967294\" count=\"1\" selected=\"0\"><x v=\"{v}\"/></reference></references></pivotArea></format>")
    };
    let path = fixture_with(dir.path(), |t| {
        t.replace(
            "<dataFields count=\"1\">",
            "<dataFields count=\"2\"><dataField name=\"Pct\" fld=\"2\" showDataAs=\"percentOfTotal\" baseField=\"0\" baseItem=\"0\" numFmtId=\"10\"/>",
        )
        .replace("<colItems", "<colFields count=\"1\"><field x=\"-2\"/></colFields><colItems")
        .replace(
            "<pivotTableStyleInfo",
            &format!("<formats count=\"2\">{}{}</formats><pivotTableStyleInfo", format(2, 0), format(0, 1)),
        )
    });
    let has = |t: &str, dxf: u32, v: u32| {
        let f = t.split(&format!("<format dxfId=\"{dxf}\">")).nth(1);
        let f = f.and_then(|f| f.split("</format>").next());
        f.expect("the format").contains(&format!("<x v=\"{v}\"/>"))
    };
    let (t, _, lost) = refreshed(&path, |s| s.swap_values(0, 1));
    assert!(has(&t, 2, 1) && has(&t, 0, 0), "{t}");
    assert!(lost.is_empty(), "{lost:?}");
    // Without the plain sum, its format goes too, and only it.
    let (t, _, lost) = refreshed(&path, |s| s.remove_value(1));
    assert!(has(&t, 2, 0) && !t.contains("<format dxfId=\"0\">"), "{t}");
    assert!(
        lost.len() == 1 && lost[0].starts_with("1 cell format of"),
        "{lost:?}"
    );
}

/// Whatever a definition holds is still there after a refresh, or named in the warning.
#[test]
fn nothing_of_a_definition_goes_away_unsaid() {
    let dir = tempfile::tempdir().unwrap();
    const TABLE: &str = "xl/pivotTables/pivotTable1.xml";
    const CACHE: &str = "xl/pivotCache/pivotCacheDefinition1.xml";
    let value = "<pivotField dataField=\"1\"";
    let sales = "<cacheField name=\"Sales\"";
    // (part, before what, inserted; what the warning says, or None when it is kept)
    let cases: &[(&str, &str, &str, Option<&str>)] = &[
        (TABLE, value, " insertPageBreak=\"1\"", None),
        (TABLE, value, " name=\"Turnover\"", None),
        (TABLE, value, " insertBlankRow=\"1\"", None),
        (TABLE, value, " subtotalTop=\"0\"", None),
        (TABLE, value, " avgSubtotal=\"1\"", None),
        (TABLE, value, " someday=\"1\"", None),
        (
            TABLE,
            "<pivotField axis=\"axisRow\"",
            " insertPageBreak=\"1\"",
            None,
        ),
        (
            TABLE,
            "<pivotField axis=\"axisRow\"",
            " dragOff=\"0\"",
            None,
        ),
        (
            TABLE,
            "<pivotTableDefinition",
            " fieldPrintTitles=\"1\"",
            None,
        ),
        (
            TABLE,
            "<location",
            " someday=\"1\"",
            Some("setting 'someday' of 'location'"),
        ),
        (
            TABLE,
            "<dataFields count=\"1\"><dataField",
            " someday=\"1\"",
            Some("setting 'someday' of 'dataField"),
        ),
        (
            CACHE,
            "<pivotCacheDefinition",
            " missingItemsLimit=\"0\"",
            None,
        ),
        (CACHE, "<pivotCacheDefinition", " saveData=\"0\"", None),
        (
            CACHE,
            "<pivotCacheDefinition",
            " enableRefresh=\"0\"",
            Some("'enableRefresh'"),
        ),
        (CACHE, sales, " caption=\"Turnover\"", None),
        (
            CACHE,
            "<worksheetSource",
            " someday=\"1\"",
            Some("setting 'someday' of 'worksheetSource'"),
        ),
    ];
    for (part, at, add, warn) in cases {
        let path = fixture_parts(dir.path(), |n, t| {
            if n != *part {
                return t;
            }
            assert!(t.contains(at), "{at}");
            t.replacen(at, &format!("{at}{add}"), 1)
        });
        let (t, c, lost) = refreshed(&path, |_| {});
        let xml = if *part == TABLE { &t } else { &c };
        match warn {
            None => assert!(
                xml.contains(add) && lost.is_empty(),
                "{add}: {lost:?}\n{xml}"
            ),
            Some(w) => assert!(lost.len() == 1 && lost[0].contains(w), "{add}: {lost:?}"),
        }
    }
    // Whole elements nobody knows.
    for (part, end, warn) in [
        (TABLE, "</pivotTableDefinition>", "element 'future'"),
        (CACHE, "</pivotCacheDefinition>", "element 'future'"),
        (CACHE, "</cacheField>", "element 'future' of field 'Region'"),
        (TABLE, "</pivotField>", "element 'future' of field 'Region'"),
    ] {
        let path = fixture_parts(dir.path(), |n, t| {
            if n == part {
                t.replacen(end, &format!("<future a=\"1\"><b/></future>{end}"), 1)
            } else {
                t
            }
        });
        let (_, _, lost) = refreshed(&path, |_| {});
        assert!(lost.len() == 1 && lost[0].starts_with(warn), "{lost:?}");
    }
    // Custom number formats keep their code under a new id.
    let path = fixture_parts(dir.path(), |n, t| {
        match n {
        TABLE => t.replace(value, &format!("{value} numFmtId=\"170\"")),
        CACHE => t.replace(&format!("{sales} numFmtId=\"0\""), &format!("{sales} numFmtId=\"170\"")),
        "xl/styles.xml" => t.replace(
            "<fonts",
            "<numFmts count=\"1\"><numFmt numFmtId=\"170\" formatCode=\"0.0&quot;t&quot;\"/></numFmts><fonts",
        ),
        _ => t,
    }
    });
    let (t, c, lost) = refreshed(&path, |_| {});
    let styles = zip_part(&path.with_file_name("refreshed.xlsx"), "xl/styles.xml");
    let at = styles
        .find("formatCode=\"0.0&quot;t&quot;\"")
        .expect("the format");
    let id = styles[..at].rsplit("numFmtId=").next().unwrap().trim();
    assert!(
        t.contains(&format!("numFmtId={id}")) && c.contains(&format!("numFmtId={id}")),
        "{id} {t} {c}"
    );
    assert!(lost.is_empty(), "{lost:?}");
    // The settings of a value-only field that change cells cannot follow it onto the rows.
    let path = fixture_with(dir.path(), |t| {
        t.replace(value, &format!("{value} insertBlankRow=\"1\""))
    });
    let (_, _, lost) = refreshed(&path, |s| s.rows = vec![2]);
    assert!(
        lost.iter()
            .any(|l| l.contains("'insertBlankRow' of field 'Sales'")),
        "{lost:?}"
    );
}

/// The number 1 and the text `1` are different items.
#[test]
fn item_formats_tell_types_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_parts(dir.path(), |n, t| {
        match n {
        "xl/pivotCache/pivotCacheDefinition1.xml" => t.replace(
            "<s v=\"East\"/><s v=\"West\"/>",
            "<n v=\"1\"/><s v=\"1\"/>",
        ),
        "xl/pivotTables/pivotTable1.xml" => t
            .replace("<item x=\"0\"/><item x=\"2\"/><item x=\"1\"/>", "<item x=\"0\"/><item x=\"1\"/><item x=\"2\"/>")
            .replace(
                "<pivotTableStyleInfo",
                &format!("<formats count=\"2\">{}</formats><pivotTableStyleInfo", [0, 1].map(|v| {
                    format!("<format dxfId=\"{v}\"><pivotArea fieldPosition=\"0\"><references count=\"1\"><reference field=\"0\" count=\"1\"><x v=\"{v}\"/></reference></references></pivotArea></format>")
                }).concat()),
            ),
        _ => t,
    }
    });
    let mut doc = open(&path);
    // Regions: a smaller number, the number 1, the text 1.
    for (r, v) in [(1, "0"), (2, "1"), (3, "'1"), (4, "'1"), (5, "1")] {
        doc.set_cell(SheetId(0), r, 0, v).unwrap();
    }
    let p = doc.pivots()[0].pivot.clone();
    let spec = p.spec.unwrap();
    let out = compute(&doc, &p.source, &spec);
    assert_eq!(out.layout.items_of(0).unwrap().items.len(), 3);
    doc.update_pivot(0, spec, &out).unwrap();
    let saved = dir.path().join("types.xlsx");
    save(&mut doc, &saved);
    let t = zip_part(&saved, "xl/pivotTables/pivotTable1.xml");
    for (dxf, v) in [(0, 1), (1, 2)] {
        let f = t
            .split(&format!("<format dxfId=\"{dxf}\">"))
            .nth(1)
            .expect("kept");
        assert!(
            f.split("</format>")
                .next()
                .unwrap()
                .contains(&format!("<x v=\"{v}\"/>")),
            "{t}"
        );
    }
}
