//! Committed fixtures under testdata/xlsx/ (hand-made) and testdata/xlsx/excel/ (Excel-authored,
//! contributed by the maintainer; skipped while empty).
mod common;

use common::*;
use std::path::PathBuf;
use std::sync::Arc;
use vg_core::{
    Cancel, ColType, CoreError, DateSystem, ErrorKind, NoopNotifier, SheetFeed, SheetId,
    TableSource, Value, WorkbookSource,
};
use vg_xlsx::{
    open_workbook, write_workbook_report, ReadOptions, TableFeed, WriteBook, WriteOptions, XlsxBook,
};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx")
}

fn load(name: &str) -> XlsxBook {
    let b = open_workbook(
        &dir().join(name),
        &ReadOptions::default(),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    )
    .unwrap_or_else(|e| panic!("{name}: {e}"));
    b.wait_all().unwrap();
    b
}

#[test]
fn fixtures_are_small() {
    for e in std::fs::read_dir(dir()).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            assert!(e.metadata().unwrap().len() < 50 * 1024, "{:?}", e.path());
        }
    }
}

#[test]
fn cell_types_fixture() {
    let b = load("cell_types.xlsx");
    let s = b.sheets();
    assert_eq!(s.len(), 2);
    assert_eq!(
        (s[0].name.as_str(), s[0].hidden),
        ("Types & Formulas", false)
    );
    assert_eq!((s[1].name.as_str(), s[1].hidden), ("Secret", true));
    let t = b.sheet(0);
    assert_eq!((t.info().rows, t.info().cols), (6, 8));
    let row0 = &grid(&*t)[0];
    assert_eq!(
        row0[..6],
        [
            text("Header"),
            text("Rich text"),
            text("carriage\rreturn"),
            text("  spaces  "),
            text("Ünïcödé 😀 & <xml>"),
            text("Header"),
        ]
    );
    let row1 = &grid(&*t)[1];
    assert_eq!(
        row1[..6],
        [
            n(42.0),
            n(-0.0125),
            Value::Bool(true),
            Value::Error(ErrorKind::Ref),
            text("inline"),
            n(45351.25),
        ]
    );
    assert_eq!(grid(&*t)[2], vec![Value::Empty; 8], "row 3 is absent");
    assert_eq!(t.formula(3, 0).as_deref(), Some("SUM(A2,10)"));
    assert_eq!(t.formula(4, 1).as_deref(), Some("A3+$A$2"));
    assert_eq!(t.formula(5, 1).as_deref(), Some("A4+$A$2"));
    assert_eq!(t.formula(3, 2).as_deref(), Some("CONCAT(\"x\",A2)"));
    assert_eq!(t.formula(3, 3).as_deref(), Some("SORT(A2:A3)"));
    assert_eq!(cell(&*t, 3, 2), text("x42"));
    let st = b.styles();
    let x = st.xf(t.style(0, 0));
    assert!(x.bold && x.fill == Some([255, 255, 0]) && x.font_color == Some([0, 0, 255]));
    assert_eq!(x.halign, vg_core::HAlign::Right);
    assert_eq!(t.col_hint(6), ColType::Date);
    assert_eq!(
        t.col_hint(7),
        ColType::Number,
        "H2 (number format) and H6 (date) tie; the lower style id wins"
    );
    assert_eq!(
        st.custom_code(st.xf(t.style(1, 7)).numfmt_id),
        Some("#,##0.00\\ \"h\"")
    );
    let names = b.defined_names();
    assert_eq!(names[0].refers_to, "'Types & Formulas'!$A$1:$H$6");
    assert_eq!(names[2].scope, Some(SheetId(1)));
    assert_eq!(cell(&*b.sheet(1), 0, 0), text("Ünïcödé 😀 & <xml>"));
    // Its rich text is carried over (not listed as lost).
    assert!(!b
        .dropped_on_save()
        .iter()
        .any(|d| d.starts_with("rich text")));
    assert!(b.sheet(1).has_rich_text());
}

#[test]
fn date1904_fixture() {
    let b = load("date1904.xlsx");
    let p = b.props();
    assert_eq!(p.date_system, DateSystem::Y1904);
    assert!(p.manual_calc && p.iterate && !p.full_calc_on_load);
    let t = b.sheet(0);
    // 2024-01-15 is serial 45306 in the 1900 system and 45306 - 1462 in the 1904 system.
    assert_eq!(
        grid(&*t),
        vec![vec![n(0.0), n(0.0)], vec![n(43843.0), n(43844.0)]]
    );
    assert_eq!(t.col_hint(0), ColType::Date);
    assert_eq!(
        t.col_hint(1),
        ColType::Number,
        "t=\"d\" cells carry no date style"
    );
}

#[test]
fn dropped_fixture() {
    let b = load("dropped.xlsx");
    let d = b.dropped_on_save();
    for want in [
        "1 chart",
        "1 pivot table",
        "comments on Report",
        "sheet protection on Report",
    ] {
        assert!(d.iter().any(|f| f == want), "missing {want:?} in {d:?}");
    }
    // Merged cells, hidden columns and the filter are carried over by the writer.
    assert!(!d
        .iter()
        .any(|f| f.starts_with("hidden") || f.starts_with("autofilter")));
    assert!(!d.iter().any(|f| f.starts_with("merged cells")), "{d:?}");
    // Conditional formatting is carried over by the writer, so it is not reported as lost.
    assert!(!d.iter().any(|f| f.starts_with("conditional formatting")));
    assert!(b.kept_parts().has_cond_formats(0));
    // Data validation and hyperlinks are carried over too.
    assert!(!d.iter().any(|f| f.starts_with("data validation")), "{d:?}");
    assert!(!d.iter().any(|f| f.starts_with("hyperlinks")), "{d:?}");
    assert!(b.kept_parts().has_validations(0));
    assert!(b.kept_parts().has_hyperlinks(0));
}

#[test]
fn zip64_fixture() {
    let b = load("zip64.xlsx");
    let t = b.sheet(0);
    assert_eq!((t.info().rows, t.info().cols), (1_048_576, 16_384));
    assert_eq!(cell(&*t, 0, 0), n(1.0));
    assert_eq!(cell(&*t, 1_048_575, 16_383), n(2.0));
    let bytes = b.sheet_table(0).memory_bytes();
    assert!(bytes < 2 << 20, "sparse store: {bytes}");
}

#[test]
fn macro_fixture_rejected() {
    let r = open_workbook(
        &dir().join("macro.xlsm"),
        &ReadOptions::default(),
        &Cancel::new(),
        Arc::new(NoopNotifier),
    );
    assert!(matches!(r, Err(CoreError::Unsupported(_))));
    assert!(matches!(
        vg_xlsx::list_sheets(&dir().join("macro.xlsm")),
        Err(CoreError::Unsupported(_))
    ));
}

/// Reader -> writer -> reader on a workbook: values, formulas, styles, names and date system.
fn roundtrip(b: &XlsxBook) -> XlsxBook {
    let metas = b.sheets();
    let tables: Vec<Arc<dyn TableSource>> = (0..metas.len()).map(|i| b.sheet(i)).collect();
    let feeds: Vec<TableFeed<'_>> = tables
        .iter()
        .zip(&metas)
        .map(|(t, m)| TableFeed::new(&**t, m.name.clone()))
        .collect();
    let refs: Vec<&dyn SheetFeed> = feeds.iter().map(|f| f as &dyn SheetFeed).collect();
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("rt.xlsx");
    let st = b.styles();
    let names = b.defined_names();
    let opts = WriteOptions {
        date_system: b.props().date_system,
        ..Default::default()
    };
    write_workbook_report(
        &p,
        &WriteBook {
            sheets: &refs,
            styles: &st,
            names: &names,
            tables: &[],
            keep: None,
        },
        &opts,
        &Cancel::new(),
        &|_| {},
    )
    .unwrap();
    open_all(std::fs::read(&p).unwrap())
}

fn assert_same(a: &XlsxBook, b: &XlsxBook, label: &str) {
    assert_eq!(a.sheets().len(), b.sheets().len(), "{label}");
    assert_eq!(a.props().date_system, b.props().date_system, "{label}");
    let (sa, sb) = (a.styles(), b.styles());
    for i in 0..a.sheets().len() {
        let (ta, tb) = (a.sheet(i), b.sheet(i));
        assert_eq!(grid(&*ta), grid(&*tb), "{label} sheet {i}");
        let info = ta.info();
        for r in 0..info.rows.min(2000) {
            for c in 0..info.cols.min(200) {
                assert_eq!(ta.formula(r, c), tb.formula(r, c), "{label} {i}!r{r}c{c}");
                let (xa, xb) = (sa.xf(ta.style(r, c)), sb.xf(tb.style(r, c)));
                assert_eq!(
                    (
                        xa.bold,
                        xa.italic,
                        xa.fill,
                        xa.font_color,
                        xa.halign,
                        xa.wrap
                    ),
                    (
                        xb.bold,
                        xb.italic,
                        xb.fill,
                        xb.font_color,
                        xb.halign,
                        xb.wrap
                    ),
                    "{label} {i}!r{r}c{c}"
                );
                let code = |s: &vg_core::StyleSheet, id: u32| {
                    s.custom_code(id)
                        .map(str::to_string)
                        .unwrap_or_else(|| id.to_string())
                };
                assert_eq!(
                    code(&sa, xa.numfmt_id),
                    code(&sb, xb.numfmt_id),
                    "{label} {i}!r{r}c{c}"
                );
            }
        }
    }
    let na: Vec<_> = a
        .defined_names()
        .into_iter()
        .map(|n| (n.name, n.refers_to, n.scope))
        .collect();
    let nb: Vec<_> = b
        .defined_names()
        .into_iter()
        .map(|n| (n.name, n.refers_to, n.scope))
        .collect();
    assert_eq!(na, nb, "{label}");
}

#[test]
fn handmade_fixtures_roundtrip() {
    for f in ["cell_types.xlsx", "date1904.xlsx", "dropped.xlsx"] {
        let a = load(f);
        let b = roundtrip(&a);
        assert_same(&a, &b, f);
    }
}

#[test]
fn excel_authored_fixtures() {
    let d = dir().join("excel");
    let files: Vec<PathBuf> = std::fs::read_dir(&d)
        .map(|it| {
            it.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("xlsx"))
                })
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        eprintln!("testdata/xlsx/excel/ has no workbooks yet: skipping");
        return;
    }
    for p in files {
        let label = p.display().to_string();
        let a = open_workbook(
            &p,
            &ReadOptions::default(),
            &Cancel::new(),
            Arc::new(NoopNotifier),
        )
        .unwrap_or_else(|e| panic!("{label}: {e}"));
        a.wait_all().unwrap_or_else(|e| panic!("{label}: {e}"));
        let b = roundtrip(&a);
        assert_same(&a, &b, &label);
    }
}
