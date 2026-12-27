//! Save As XLSX of a CSV: what the CSV reads as numbers is written as numbers that look the
//! same, everything whose digits would change stays text, and the document behaves the same
//! before the save, after it (it then shows the saved file) and in a fresh open of the file.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{
    Cancel, CellRange, CellWindow, ChartKind, ChartRef, ChartValues, CmpOp, NoopNotifier, PivotAgg,
    PivotSource, PivotSpec, PivotValue, Pred, Raw, SearchQuery, SheetId, SortKey, SortKind, Value,
};
use vg_doc::{DocEvent, Document, JobId, JobResult, PasteMode, PivotTarget, SaveFormat, SaveScope};

const S0: SheetId = SheetId(0);

fn wait(doc: &mut Document, what: &str, mut ready: impl FnMut(&mut Document) -> bool) {
    let start = Instant::now();
    while !ready(doc) {
        assert!(start.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn settle(doc: &mut Document) {
    wait(doc, "loading", |d| {
        d.poll();
        (0..d.sheets().len() as u32).all(|i| d.grid(SheetId(i)).shape().rows_exact)
            && d.source_formulas_ready()
            && !d.is_recalculating()
    });
}

fn open(p: &Path) -> Document {
    let mut doc = Document::open(p, Arc::new(NoopNotifier)).unwrap();
    settle(&mut doc);
    doc
}

fn open_csv(dir: &Path, text: &str) -> Document {
    let p = dir.join("data.csv");
    std::fs::write(&p, text).unwrap();
    open(&p)
}

fn wait_job(doc: &mut Document, id: JobId) {
    let mut result = None;
    wait(doc, "job", |d| {
        for e in d.poll() {
            if let DocEvent::JobDone { id: i, result: r } = e {
                if i == id {
                    result = Some(r);
                }
            }
        }
        result.is_some()
    });
    assert!(
        !matches!(result, Some(JobResult::Failed(_) | JobResult::Cancelled)),
        "{result:?}"
    );
}

fn save(doc: &mut Document, dir: &Path) -> PathBuf {
    let out = dir.join("out.xlsx");
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::WholeSheet);
    wait_job(doc, id);
    settle(doc);
    out
}

fn range(r0: u64, c0: u32, r1: u64, c1: u32) -> CellRange {
    CellRange { r0, c0, r1, c1 }
}

/// What the grid shows in a block.
fn shown(doc: &Document, sheet: u32, g: CellRange) -> Vec<Vec<String>> {
    let (rows, cols) = (g.r0..g.r1 + 1, g.c0..g.c1 + 1);
    let mut w = CellWindow::new(rows.clone(), cols.clone());
    doc.grid(SheetId(sheet))
        .fetch(rows.clone(), cols.clone(), &mut w);
    rows.map(|r| {
        cols.clone()
            .map(|c| w.get(r, c).map(|x| x.0.to_string()).unwrap_or_default())
            .collect()
    })
    .collect()
}

fn col(doc: &Document, c: u32, r0: u64, r1: u64) -> Vec<String> {
    shown(doc, 0, range(r0, c, r1, c)).concat()
}

fn part(path: &Path, name: &str) -> String {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut s = String::new();
    let mut f = z.by_name(name).unwrap_or_else(|_| panic!("no part {name}"));
    std::io::Read::read_to_string(&mut f, &mut s).unwrap();
    s
}

/// The `<c>` element of cell `at` (`B2`) without its address and style.
fn cell_xml(sheet: &str, at: &str) -> String {
    let i = sheet
        .find(&format!("<c r=\"{at}\""))
        .unwrap_or_else(|| panic!("no {at}"));
    let c = &sheet[i..i + sheet[i..].find("</c>").unwrap()];
    let (tag, body) = c.split_once('>').unwrap();
    let t = tag.find(" t=").map_or("", |i| &tag[i..]);
    format!("{t}>{body}")
}

/// What a chart plots of `c0:c0` rows `r0..=r1`.
fn plotted(doc: &Document, c: u32, r0: u64, r1: u64) -> Vec<Option<f64>> {
    let reader = doc.chart_reader();
    let r = ChartRef {
        sheet: doc.sheets()[0].name.clone(),
        range: range(r0, c, r1, c),
    };
    let mut out = Vec::new();
    reader
        .read(&r, &Cancel::new(), &mut |_, v| {
            out.push(match v {
                Raw::Number(n) => Some(*n),
                Raw::Text(t) => reader.text_number(t),
                _ => None,
            })
        })
        .unwrap();
    out
}

#[test]
fn the_reported_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "k,v\na,5\nb,7\nc,9\n");
    assert_eq!(doc.grid(S0).shape().rows, 3, "a header row and three rows");
    doc.set_cell(S0, 0, 3, "=SUM(B1:B3)").unwrap();
    doc.set_cell(S0, 1, 3, "=SUM(B:B)").unwrap();
    doc.set_cell(S0, 2, 3, "=B1+$B$2").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 3, 0, 2), ["21", "21", "12"]);
    let out = save(&mut doc, dir.path());

    let xml = part(&out, "xl/worksheets/sheet1.xml");
    assert_eq!(cell_xml(&xml, "B1"), " t=\"s\"><v>1</v>", "header");
    for (at, v) in [("B2", 5), ("B3", 7), ("B4", 9)] {
        assert_eq!(cell_xml(&xml, at), format!("><v>{v}</v>"));
    }
    // The rows moved down below the header, and the references with them.
    assert_eq!(cell_xml(&xml, "D2"), "><f>SUM(B2:B4)</f><v>21</v>");
    assert_eq!(cell_xml(&xml, "D3"), "><f>SUM(B:B)</f><v>21</v>");
    assert_eq!(cell_xml(&xml, "D4"), "><f>B2+$B$3</f><v>12</v>");

    // Both documents still calculate the same.
    for mut d in [doc, open(&out)] {
        assert_eq!(col(&d, 3, 1, 3), ["21", "21", "12"]);
        d.set_cell(S0, 1, 1, "6").unwrap();
        settle(&mut d);
        assert_eq!(col(&d, 3, 1, 3), ["22", "22", "13"]);
    }
}

#[test]
fn every_way_of_writing_a_number_looks_the_same_afterwards() {
    let numbers = [
        "5",
        "-5",
        "0",
        "3.25",
        "5.10",
        "0.0",
        "-0.00",
        ".5",
        "+5",
        "\"1,234\"",
        "\"-1,234.50\"",
        "12%",
        "12.50%",
        "$5",
        "\"$1,234.50\"",
        "-$3.00",
        "(5)",
        "\"($1,234)\"",
        "1.5E+10",
        "1E5",
        "123456789012",
        "123456789012345",
        "3.24159265358979",
    ];
    let texts = [
        "00123",
        "-007",
        "4111111111111111",
        "12345678901234567890",
        "0.12345678901234567",
        "12E3",
        "1E400",
        "2024-01-31",
        "1/2",
        "12:30",
        "TRUE",
        "abc",
        "\"1,23\"",
        "=1+1",
    ];
    let dir = tempfile::tempdir().unwrap();
    let rows: Vec<String> = numbers
        .iter()
        .chain(&texts)
        .map(|s| format!("x,{s}\n"))
        .collect();
    let mut doc = open_csv(dir.path(), &rows.concat());
    let last = rows.len() as u64 - 1;
    assert_eq!(doc.grid(S0).shape().rows, last + 1, "no header row");
    let before = col(&doc, 1, 0, last);
    let want: Vec<&str> = numbers
        .iter()
        .chain(&texts)
        .map(|s| s.trim_matches('"'))
        .collect();
    assert_eq!(before, want);
    for r in 0..=last {
        let f = format!("=ISNUMBER(B{})", r + 1);
        doc.set_cell(S0, r, 2, &f).unwrap();
    }
    settle(&mut doc);
    let is_number: Vec<String> = (0..=last)
        .map(|r| {
            if (r as usize) < numbers.len() {
                "TRUE"
            } else {
                "FALSE"
            }
            .to_string()
        })
        .collect();
    assert_eq!(col(&doc, 2, 0, last), is_number);
    let chart = plotted(&doc, 1, 0, numbers.len() as u64 - 1);

    let out = save(&mut doc, dir.path());
    let xml = part(&out, "xl/worksheets/sheet1.xml");
    for r in 0..=last {
        let c = cell_xml(&xml, &format!("B{}", r + 1));
        let text = r as usize >= numbers.len();
        assert_eq!(c.starts_with(" t=\"s\""), text, "{}: {c}", want[r as usize]);
    }
    // Only the number formats in use are written.
    let formats = part(&out, "xl/styles.xml").matches("<numFmt ").count();
    assert!((5..25).contains(&formats), "{formats} number formats");
    for mut d in [doc, open(&out)] {
        assert_eq!(col(&d, 1, 0, last), want);
        assert_eq!(plotted(&d, 1, 0, numbers.len() as u64 - 1), chart);
        // Calculated again from the cells of the file.
        for r in 0..=last {
            d.set_cell(S0, r, 3, &format!("=ISNUMBER(B{})", r + 1))
                .unwrap();
        }
        settle(&mut d);
        assert_eq!(col(&d, 3, 0, last), is_number);
    }
}

#[test]
fn text_cells_and_formats_of_the_user_win() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "x,1\nx,2\nx,3\nx,4\nx,5.10\n");
    doc.set_cell(S0, 0, 3, "=SUM(B1:B5)").unwrap();
    doc.set_cell(S0, 0, 2, "=SUM(A:A)").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 3, 0, 0), ["15.1"]);
    // Entered as text, formatted as text, given a number format, and bold.
    doc.set_cell(S0, 0, 1, "'1").unwrap();
    doc.set_numfmt(S0, range(1, 1, 1, 1), "@").unwrap();
    doc.set_numfmt(S0, range(2, 1, 2, 1), "0.00").unwrap();
    let bold = vg_doc::StylePatch {
        bold: Some(true),
        ..Default::default()
    };
    doc.set_style(S0, range(3, 1, 4, 1), &bold).unwrap();
    settle(&mut doc);
    let bars = [None, None, Some(3.0), Some(4.0), Some(5.1)];
    assert_eq!(plotted(&doc, 1, 0, 4), bars);
    let sum = ["12.1"];
    assert_eq!(col(&doc, 3, 0, 0), sum, "the formula left the texts out");
    let looks = ["1", "2", "3.00", "4", "5.10"];
    assert_eq!(col(&doc, 1, 0, 4), looks);

    let out = save(&mut doc, dir.path());
    let xml = part(&out, "xl/worksheets/sheet1.xml");
    let text: Vec<bool> = (1..=5)
        .map(|r| cell_xml(&xml, &format!("B{r}")).starts_with(" t=\"s\""))
        .collect();
    assert_eq!(text, [true, true, false, false, false]);
    let styles = part(&out, "xl/styles.xml");
    assert!(styles.contains("numFmtId=\"49\""), "{styles}");
    for d in [&doc, &open(&out)] {
        assert_eq!(col(d, 1, 0, 4), looks);
        assert_eq!(col(d, 3, 0, 0), sum);
        assert_eq!(plotted(d, 1, 0, 4), bars);
        let mut w = CellWindow::new(4..5, 1..2);
        d.grid(S0).fetch(4..5, 1..2, &mut w);
        assert!(w
            .get(4, 1)
            .unwrap()
            .1
            .flags
            .contains(vg_core::CellFlags::BOLD));
    }
}

#[test]
fn a_column_formatted_as_text_is_text_to_formulas() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "x,1\nx,2\n");
    doc.set_cell(S0, 0, 2, "=SUM(B1:B2)").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 2, 0, 0), ["3"]);
    doc.set_numfmt(S0, range(0, 1, 1_048_575, 1), "@").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 2, 0, 0), ["0"]);
    assert!(doc.undo());
    settle(&mut doc);
    assert_eq!(col(&doc, 2, 0, 0), ["3"]);
    doc.set_numfmt(S0, range(0, 1, 1_048_575, 1), "@").unwrap();
    settle(&mut doc);
    let out = save(&mut doc, dir.path());
    let xml = part(&out, "xl/worksheets/sheet1.xml");
    assert!(cell_xml(&xml, "B1").starts_with(" t=\"s\""));
    assert_eq!(col(&open(&out), 2, 0, 0), ["0"]);
}

#[test]
fn charts_sort_and_filter_before_and_after() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(
        dir.path(),
        "a,\"1,000\"\nb,5%\nc,$20\nd,007\ne,n/a\nf,-3.50\n",
    );
    doc.insert_chart(S0, ChartKind::Column, range(0, 0, 5, 1))
        .unwrap();
    let vals = [Some(1000.0), Some(0.05), Some(20.0), None, None, Some(-3.5)];
    let check = |d: &mut Document| {
        let c = d.charts()[0].chart.series[0].val.clone().unwrap();
        assert_eq!(c.range.unwrap().range, range(0, 1, 5, 1));
        assert_eq!(plotted(d, 1, 0, 5), vals);
        let id = d.sort(
            S0,
            vec![SortKey {
                col: 1,
                descending: false,
                kind: SortKind::Auto,
            }],
        );
        wait_job(d, id);
        assert_eq!(col(d, 0, 0, 5), ["f", "b", "d", "c", "a", "e"]);
        d.clear_view(S0);
        let id = d.filter(S0, Pred::Cmp(1, CmpOp::Gt, Value::Number(6.0)));
        wait_job(d, id);
        assert_eq!(col(d, 0, 0, 2), ["a", "c", "d"]);
        d.clear_view(S0);
    };
    check(&mut doc);
    let out = save(&mut doc, dir.path());
    check(&mut doc);
    check(&mut open(&out));
}

#[test]
fn an_exported_view_and_a_split_save_hold_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let text: String = (0..11)
        .map(|i| format!("{i},\"{i},500.00\",0{i}\n"))
        .collect();
    let mut doc = open_csv(dir.path(), &format!("id,amount,zip\n{text}"));
    let id = doc.filter(S0, Pred::Cmp(0, CmpOp::Ge, Value::Number(9.0)));
    wait_job(&mut doc, id);
    let view = dir.path().join("view.xlsx");
    let id = doc.save(&view, SaveFormat::Xlsx, SaveScope::CurrentView);
    wait_job(&mut doc, id);
    let xml = part(&view, "xl/worksheets/sheet1.xml");
    assert_eq!(cell_xml(&xml, "A3"), "><v>10</v>");
    assert_eq!(cell_xml(&xml, "B3"), "><v>10500</v>");
    assert!(cell_xml(&xml, "C3").starts_with(" t=\"s\""));
    doc.clear_view(S0);

    doc.set_xlsx_row_limit(5);
    let out = save(&mut doc, dir.path());
    assert_eq!(doc.sheets().len(), 3);
    let last = part(&out, "xl/worksheets/sheet3.xml");
    assert!(cell_xml(&last, "A1").starts_with(" t=\"s\""), "header");
    assert_eq!(cell_xml(&last, "A2"), "><v>8</v>");
    assert_eq!(cell_xml(&last, "B4"), "><v>10500</v>");
    // "0,500.00" has a leading zero.
    let first = part(&out, "xl/worksheets/sheet1.xml");
    assert!(cell_xml(&first, "B2").starts_with(" t=\"s\""));
    for d in [&doc, &open(&out)] {
        assert_eq!(
            shown(d, 2, range(3, 0, 3, 2)),
            [["10", "10,500.00", "010"]],
            "last row of the last part"
        );
    }
}

#[test]
fn a_pivot_on_a_csv_and_formulas_on_its_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(
        dir.path(),
        "city,amount\nOslo,\"1,000\"\nLima,$5\nOslo,2.50\nLima,0099\n",
    );
    let src = PivotSource::Range(ChartRef {
        sheet: doc.sheets()[0].name.clone(),
        range: range(0, 0, 4, 1),
    });
    let spec = PivotSpec {
        rows: vec![0],
        cols: vec![],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        ..Default::default()
    };
    let compute = |d: &Document| d.start_pivot(&src, &spec).unwrap().wait().unwrap().cells;
    let out = doc.start_pivot(&src, &spec).unwrap().wait().unwrap();
    doc.insert_pivot(src.clone(), spec.clone(), &out, PivotTarget::NewSheet)
        .unwrap();
    // A formula on the pivot's sheet reads the sheet that gets the header row.
    let name = doc.sheets()[0].name.clone();
    doc.set_cell(SheetId(1), 0, 5, &format!("=SUM({name}!B1:B3)"))
        .unwrap();
    settle(&mut doc);
    let cells = compute(&doc);
    assert_eq!(shown(&doc, 1, range(0, 5, 0, 5)), [["1007.5"]]);
    let path = save(&mut doc, dir.path());
    let xml = part(&path, "xl/worksheets/sheet2.xml");
    assert_eq!(
        cell_xml(&xml, "F1"),
        format!("><f>SUM({name}!B2:B4)</f><v>1007.5</v>")
    );
    for d in [&doc, &open(&path)] {
        assert_eq!(compute(d), cells, "a refresh gives the same");
        assert_eq!(shown(d, 1, range(0, 5, 0, 5)), [["1007.5"]]);
    }
}

#[test]
fn saving_as_csv_writes_the_text_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "x,\"1,234.50\"\ny,5.10\n");
    doc.set_cell(S0, 0, 0, "z").unwrap();
    let out = dir.path().join("out.csv");
    let f = SaveFormat::Csv {
        delimiter: b',',
        bom: false,
    };
    let id = doc.save(&out, f, SaveScope::WholeSheet);
    wait_job(&mut doc, id);
    let text = std::fs::read_to_string(&out).unwrap().replace('\r', "");
    assert_eq!(text, "z,\"1,234.50\"\ny,5.10\n");
}

fn summary(doc: &mut Document, g: CellRange) -> (u64, u64, f64) {
    let id = doc.selection_summary(S0, g);
    let mut out = None;
    wait(doc, "summary", |d| {
        for e in d.poll() {
            match e {
                DocEvent::JobDone {
                    id: i,
                    result: JobResult::Summary(s),
                } if i == id => out = Some((s.count, s.numeric, s.sum)),
                _ => {}
            }
        }
        out.is_some()
    });
    out.unwrap()
}

fn sum_pivot(doc: &Document, rows: u64) -> Value {
    let src = PivotSource::Range(ChartRef {
        sheet: doc.sheets()[0].name.clone(),
        range: range(0, 0, rows, 1),
    });
    let spec = PivotSpec {
        rows: vec![0],
        values: vec![PivotValue::new(1, PivotAgg::Sum)],
        ..Default::default()
    };
    let out = doc.start_pivot(&src, &spec).unwrap().wait().unwrap();
    out.cells.last().unwrap().last().unwrap().clone()
}

#[test]
fn numbers_with_a_comma_stay_text_between_semicolons() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(
        dir.path(),
        "Artikel;Gewicht\nA;1,234\nB;2,5\nC;0,750\nD;12,125\nE;7\n",
    );
    doc.set_cell(S0, 0, 3, "=SUM(B1:B5)").unwrap();
    doc.set_cell(S0, 1, 3, "=COUNT(B1:B5)").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 3, 0, 1), ["7", "1"]);
    let bars = [None, None, None, None, Some(7.0)];
    assert_eq!(plotted(&doc, 1, 0, 4), bars);
    assert_eq!(sum_pivot(&doc, 5), Value::Number(7.0));
    assert_eq!(summary(&mut doc, range(0, 1, 4, 1)), (5, 1, 7.0));
    let shown = col(&doc, 1, 0, 4);
    let out = save(&mut doc, dir.path());
    let xml = part(&out, "xl/worksheets/sheet1.xml");
    for r in 2..=5 {
        assert!(cell_xml(&xml, &format!("B{r}")).starts_with(" t=\"s\""));
    }
    assert_eq!(cell_xml(&xml, "B6"), "><v>7</v>");
    assert_eq!(col(&doc, 1, 1, 5), shown);
    assert_eq!(plotted(&doc, 1, 1, 5), bars);
    assert_eq!(summary(&mut doc, range(1, 1, 5, 1)), (5, 1, 7.0));
}

#[test]
fn references_stay_on_the_worksheet() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "k,v\na,5\nb,7\nc,9\nd,1\ne,2\n");
    let formulas = [
        ("=SUM(B1:B1048576)", "SUM(B2:B1048576)", "24"),
        ("=B1048576", "#REF!", "0"),
        ("=SUM(B1048576:B1048580)", "SUM(#REF!)", "0"),
        ("=SUM($B$1:B1048575)", "SUM($B$2:B1048576)", "24"),
    ];
    for (r, (f, _, _)) in formulas.iter().enumerate() {
        doc.set_cell(S0, r as u64, 3, f).unwrap();
    }
    settle(&mut doc);
    for (r, (_, _, v)) in formulas.iter().enumerate() {
        assert_eq!(col(&doc, 3, r as u64, r as u64), [*v]);
    }
    // Two data rows per worksheet: what is on the first one is written the same way.
    for limit in [1_048_576, 3] {
        let mut doc = open(&dir.path().join("data.csv"));
        for (r, (f, _, _)) in formulas.iter().enumerate() {
            doc.set_cell(S0, r as u64, 3, f).unwrap();
        }
        settle(&mut doc);
        doc.set_xlsx_row_limit(limit);
        let out = save(&mut doc, dir.path());
        for (r, (_, want, _)) in formulas.iter().enumerate() {
            let (part_no, row) = match limit {
                3 => (r / 2 + 1, r % 2 + 2),
                _ => (1, r + 2),
            };
            let xml = part(&out, &format!("xl/worksheets/sheet{part_no}.xml"));
            let c = cell_xml(&xml, &format!("D{row}"));
            assert!(c.contains(&format!("<f>{want}</f>")), "{limit}: {c}");
        }
    }
}

#[test]
fn text_filters_and_the_search_match_what_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(
        dir.path(),
        "k,v\na,\"1,000\"\nb,1000\nc,5.10\nd,\"2,500\"\ne,12%\n",
    );
    let found = |doc: &mut Document, needle: &str| {
        let id = doc.search(
            S0,
            SearchQuery {
                needle: needle.into(),
                case_sensitive: false,
                whole_cell: false,
                col: None,
            },
        );
        let mut n = 0;
        let mut done = false;
        wait(doc, "search", |d| {
            for e in d.poll() {
                match e {
                    DocEvent::SearchHits { id: i, hits, .. } if i == id => n += hits.len(),
                    DocEvent::JobDone { id: i, .. } if i == id => done = true,
                    _ => {}
                }
            }
            done
        });
        n
    };
    let contains = |s: &str| Pred::Contains {
        col: 1,
        needle: s.into(),
        case_sensitive: false,
    };
    let list = Pred::InList(1, vec!["1,000".into(), "5.10".into()]);
    let cases = [
        (contains(","), vec!["a", "d"]),
        (list, vec!["a", "c"]),
        (Pred::StartsWith(1, "1,".into()), vec!["a"]),
        (Pred::Wildcard(1, "*%".into()), vec!["e"]),
        (
            Pred::Cmp(1, CmpOp::Eq, Value::Number(1000.0)),
            vec!["a", "b"],
        ),
    ];
    // 1000 in the file is shown as `1,000` there: either spelling finds it.
    let saved = [
        (contains("1000"), vec!["a", "b"]),
        (Pred::StartsWith(1, "1000".into()), vec!["a", "b"]),
        (Pred::Wildcard(1, "*000".into()), vec!["a", "b"]),
        (contains("0.12"), vec!["e"]),
        (
            Pred::Not(Box::new(contains("1000"))),
            vec!["k", "c", "d", "e"],
        ),
        (
            Pred::Not(Box::new(contains("1,000"))),
            vec!["k", "b", "c", "d", "e"],
        ),
        (Pred::InList(1, vec!["1000".into()]), vec!["b"]),
    ];
    let check = |doc: &mut Document, xlsx: bool| {
        let more = saved.iter().filter(|_| xlsx);
        for (p, want) in cases.iter().chain(more) {
            let id = doc.filter(S0, p.clone());
            wait_job(doc, id);
            let rows = doc.grid(S0).shape().rows;
            assert_eq!(rows, want.len() as u64, "{p:?}");
            assert_eq!(col(doc, 0, 0, rows - 1), *want, "{p:?}");
        }
        doc.clear_view(S0);
        for (needle, n) in [
            ("1,000", 1),
            ("5.10", 1),
            ("1000", if xlsx { 2 } else { 1 }),
            ("2500", usize::from(xlsx)),
            ("12%", 1),
            ("zzz", 0),
        ] {
            assert_eq!(found(doc, needle), n, "{needle}");
        }
    };
    check(&mut doc, false);
    // A filter that is on stays on, with its rows.
    let id = doc.filter(S0, contains(","));
    wait_job(&mut doc, id);
    let out = save(&mut doc, dir.path());
    wait(&mut doc, "the filter runs again", |d| {
        d.poll();
        d.grid(S0).shape().rows == 2
    });
    assert_eq!(col(&doc, 1, 0, 1), ["1,000", "2,500"]);
    check(&mut doc, true);
    check(&mut open(&out), true);
}

#[test]
fn pivots_and_the_status_bar_count_what_formulas_do() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(
        dir.path(),
        "k,v\na,5\na,7\na,9\na,00123\na,12E3\na,4111111111111111\n",
    );
    doc.set_cell(S0, 0, 3, "=SUM(B1:B6)").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 3, 0, 0), ["21"]);
    assert_eq!(sum_pivot(&doc, 6), Value::Number(21.0));
    assert_eq!(summary(&mut doc, range(0, 1, 5, 1)), (6, 3, 21.0));
    doc.set_numfmt(S0, range(0, 1, 0, 1), "@").unwrap();
    settle(&mut doc);
    assert_eq!(col(&doc, 3, 0, 0), ["16"]);
    assert_eq!(sum_pivot(&doc, 6), Value::Number(16.0));
    assert_eq!(summary(&mut doc, range(0, 1, 5, 1)), (6, 2, 16.0));
    let stats = |doc: &mut Document| {
        let id = doc.column_stats(S0, 1);
        let mut out = None;
        wait(doc, "stats", |d| {
            for e in d.poll() {
                if let DocEvent::JobDone {
                    id: i,
                    result: JobResult::Stats(s),
                } = e
                {
                    if i == id {
                        out = Some((s.numeric, s.sum));
                    }
                }
            }
            out.is_some()
        });
        out.unwrap()
    };
    assert_eq!(stats(&mut doc), (2, 16.0));
    save(&mut doc, dir.path());
    assert_eq!(col(&doc, 3, 1, 1), ["16"]);
    assert_eq!(sum_pivot(&doc, 6), Value::Number(16.0));
    assert_eq!(summary(&mut doc, range(1, 1, 6, 1)), (6, 2, 16.0));
    assert_eq!(stats(&mut doc), (2, 16.0));
}

#[test]
fn text_conditions_read_formats_of_every_kind() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = Document::new_empty(Arc::new(NoopNotifier));
    let cells = [
        ("5", "0\" kg\""),
        ("45000", "d-mmm-yyyy"),
        ("-7", "[Red](0.0)"),
        ("5", "General"),
    ];
    for (r, (v, code)) in cells.iter().enumerate() {
        let r = r as u64;
        doc.set_cell(S0, r, 0, v).unwrap();
        doc.set_numfmt(S0, range(r, 0, r, 0), code).unwrap();
    }
    let look = shown(&doc, 0, range(0, 0, 3, 0)).concat();
    assert_eq!(look[1], "15-Mar-2023");
    let mut doc = open(&save(&mut doc, dir.path()));
    let eq = |op, s: &str| Pred::Cmp(0, op, Value::Text(s.into()));
    let has = |s: &str| Pred::Contains {
        col: 0,
        needle: s.into(),
        case_sensitive: false,
    };
    for (p, want) in [
        (has("KG"), vec![0]),
        (has("mar"), vec![1]),
        (has("45000"), vec![1]),
        (has(".0"), vec![2]),
        (has("5"), vec![0, 1, 3]),
        (eq(CmpOp::Eq, "5 kg"), vec![0]),
    ] {
        let id = doc.filter(S0, p.clone());
        wait_job(&mut doc, id);
        let rows = doc.grid(S0).shape().rows;
        let want: Vec<&String> = want.iter().map(|&i: &usize| &look[i]).collect();
        assert_eq!(rows, want.len() as u64, "{p:?}");
        assert!(col(&doc, 0, 0, rows - 1).iter().eq(want), "{p:?}");
    }
    let id = doc.filter(
        S0,
        Pred::And(vec![Pred::Blank(0, false), eq(CmpOp::Ne, "5 kg")]),
    );
    wait_job(&mut doc, id);
    assert_eq!(col(&doc, 0, 0, 2), look[1..]);
}

#[test]
fn copying_and_filling_keep_what_is_text() {
    let dir = tempfile::tempdir().unwrap();
    let texts = ["1,234", "0,750", "12E3", "00123", "2,5"];
    let csv: String = texts.iter().map(|t| format!("x;{t}\n")).collect();
    let mut doc = open_csv(dir.path(), &format!("{csv}x;7\n"));
    let clip = doc.copy(S0, range(0, 1, 5, 1)).unwrap();
    doc.paste(S0, range(0, 3, 0, 3), &clip, PasteMode::All)
        .unwrap();
    // Ctrl+R into the next column.
    doc.fill_right(S0, range(0, 1, 5, 2)).unwrap();
    for (r, f) in [
        (0, "=COUNT(D1:D6)"),
        (1, "=COUNT(C1:C6)"),
        (2, "=SUM(C1:D6)"),
    ] {
        doc.set_cell(S0, r, 5, f).unwrap();
    }
    settle(&mut doc);
    let want = [&texts[..], &["7"]].concat();
    assert_eq!(col(&doc, 3, 0, 5), want);
    assert_eq!(col(&doc, 2, 0, 5), want);
    assert_eq!(col(&doc, 5, 0, 2), ["1", "1", "14"]);
}

/// Cells are ruled out by their digits before they are formatted: the result must be that of
/// formatting every one.
#[test]
fn no_shown_text_is_missed() {
    let codes = [
        "#,##0.00", "0.0", "0%", "0.00%", "$#,##0", "0", "#,##0,", "000-00", "0;(0)", "#.##",
    ];
    let dir = tempfile::tempdir().unwrap();
    let others = [
        "yyyy-mm-dd",
        "d mmm yy h:mm",
        "0.00E+00",
        "# ?/?",
        "[h]:mm",
        "0\"5\"",
    ];
    // Decimal formats alone, and mixed with formats that show other digits.
    for dates in [false, true] {
        let mut doc = Document::new_empty(Arc::new(NoopNotifier));
        let mut x = 88172645463325252u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let rows = 300u64;
        let mut raw = Vec::new();
        for r in 0..rows {
            let v = match next() % 5 {
                0 => format!("{}", next() % 100_000),
                1 => format!("{}.{}", next() % 1000, next() % 1_000_000),
                2 => format!("0.{:04}", next() % 10_000),
                3 => format!("{}.99{}", next() % 100, next() % 1000),
                _ => format!("-{}.5", next() % 10_000),
            };
            doc.set_cell(S0, r, 0, &v).unwrap();
            let code = match r {
                _ if dates && r % 3 == 0 => others[(next() % others.len() as u64) as usize],
                _ => codes[(next() % codes.len() as u64) as usize],
            };
            doc.set_numfmt(S0, range(r, 0, r, 0), code).unwrap();
            let n: f64 = v.parse().unwrap();
            raw.push(format!("{n}"));
        }
        let mut doc = open(&save(&mut doc, dir.path()));
        let look = col(&doc, 0, 0, rows - 1);
        for _ in 0..150 {
            let t = &look[(next() % rows) as usize];
            let chars: Vec<char> = t.chars().collect();
            let a = next() as usize % chars.len();
            let n = 1 + next() as usize % (chars.len() - a);
            let needle: String = chars[a..a + n].iter().collect();
            let hit = |s: &String| s.contains(&needle);
            let want = (0..rows as usize)
                .filter(|&r| hit(&raw[r]) || hit(&look[r]))
                .count();
            let p = Pred::Contains {
                col: 0,
                needle: needle.clone(),
                case_sensitive: true,
            };
            let id = doc.filter(S0, p);
            wait_job(&mut doc, id);
            assert_eq!(doc.grid(S0).shape().rows, want as u64, "{needle:?}");
        }
    }
}

/// The ids of the sheets are not their places in the file here: the header row still moves the
/// references into the CSV's sheet, and only that sheet's text is read by the CSV's rules.
#[test]
fn a_csv_whose_sheets_were_added_deleted_moved_and_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "city,amount\nOslo,\"1,000\"\nLima,$5\n");
    let gone = doc.add_sheet(None).unwrap();
    doc.set_cell(gone, 0, 0, "1").unwrap();
    let new = doc.add_sheet(None).unwrap();
    doc.set_cell(new, 0, 0, "=SUM(data!B1:B2)").unwrap();
    doc.set_cell(new, 1, 0, "'1,234").unwrap();
    doc.set_cell(new, 2, 0, "7").unwrap();
    doc.set_cell(S0, 0, 3, &format!("={}!A3+B1", doc.sheets()[2].name))
        .unwrap();
    doc.rename_sheet(S0, "It's data").unwrap();
    doc.move_sheet(new, 0).unwrap();
    doc.delete_sheet(gone).unwrap();
    doc.rename_sheet(new, "Sums").unwrap();
    settle(&mut doc);
    assert_eq!(
        shown(&doc, new.0, range(0, 0, 2, 0)).concat(),
        ["1005", "1,234", "7"]
    );
    assert_eq!(col(&doc, 3, 0, 0), ["1007"]);

    let path = save(&mut doc, dir.path());
    let sums = part(&path, "xl/worksheets/sheet1.xml");
    assert_eq!(
        cell_xml(&sums, "A1"),
        "><f>SUM('It''s data'!B2:B3)</f><v>1005</v>"
    );
    let data = part(&path, "xl/worksheets/sheet2.xml");
    assert_eq!(cell_xml(&data, "D2"), "><f>Sums!A3+B2</f><v>1007</v>");
    assert_eq!(cell_xml(&data, "B2"), "><v>1000</v>");
    for d in [&doc, &open(&path)] {
        let names: Vec<_> = d.sheets().iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, ["Sums", "It's data"]);
        assert_eq!(
            shown(d, 0, range(0, 0, 2, 0)).concat(),
            ["1005", "1,234", "7"]
        );
        // An XLSX has no header row of its own: the file's rows are the document's.
        assert_eq!(
            shown(d, 1, range(1, 1, 2, 3)),
            [["1,000", "", "1007"], ["$5", "", ""]]
        );
    }
}

/// A span of sheets names the same cells on each of them, and a header row moves those of one:
/// no reference reads both, so the file has the value.
#[test]
fn a_span_over_a_csv_with_a_header_is_saved_as_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = open_csv(dir.path(), "city,amount\nOslo,10\nLima,200\n");
    let last = doc.add_sheet(None).unwrap();
    doc.set_cell(last, 0, 1, "3").unwrap();
    let sum = doc.add_sheet(None).unwrap();
    let to = doc.sheets()[last.0 as usize].name.clone();
    let own = doc.sheets()[sum.0 as usize].name.clone();
    for (r, f) in [
        format!("=SUM(data:{to}!B1)"),
        format!("=SUM(data:{to}!B:B)"),
        format!("=SUM({to}:{own}!B1)"),
        "=SUM(data:data!B1)".into(),
    ]
    .iter()
    .enumerate()
    {
        doc.set_cell(sum, r as u64, 0, f).unwrap();
    }
    settle(&mut doc);
    let want = ["13", "213", "3", "10"];
    assert_eq!(shown(&doc, sum.0, range(0, 0, 3, 0)).concat(), want);
    let path = save(&mut doc, dir.path());
    let xml = part(&path, "xl/worksheets/sheet3.xml");
    assert_eq!(cell_xml(&xml, "A1"), "><v>13</v>");
    assert!(cell_xml(&xml, "A2").contains(&format!("<f>SUM(data:{to}!B:B)</f>")));
    assert!(cell_xml(&xml, "A3").contains(&format!("<f>SUM({to}:{own}!B1)</f>")));
    assert!(cell_xml(&xml, "A4").contains("!B2)</f>"));
    let lost = doc.dropped_by_last_save();
    assert!(
        lost.iter().any(|l| l.contains("as their values")),
        "{lost:?}"
    );
    assert_eq!(shown(&open(&path), 2, range(0, 0, 3, 0)).concat(), want);
}
