//! Property test: random cell grids survive writer -> reader unchanged.
mod common;

use common::*;
use proptest::prelude::*;
use vg_core::{Cancel, ErrorKind, SheetFeed, StyleSheet, Value, WorkbookSource};
use vg_xlsx::{write_workbook, WriteBook, WriteOptions};

const ERRORS: [ErrorKind; 7] = [
    ErrorKind::Null,
    ErrorKind::Div0,
    ErrorKind::Value,
    ErrorKind::Ref,
    ErrorKind::Name,
    ErrorKind::Num,
    ErrorKind::NA,
];

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => Just(Value::Empty),
        3 => any::<f64>()
            .prop_filter("finite", |x| x.is_finite())
            .prop_map(|x| Value::Number(if x == 0.0 { 0.0 } else { x })),
        2 => (-1_000_000i64..1_000_000).prop_map(|i| Value::Number(i as f64)),
        1 => any::<bool>().prop_map(Value::Bool),
        1 => (0..ERRORS.len()).prop_map(|i| Value::Error(ERRORS[i])),
        3 => any::<String>().prop_map(|s| Value::Text(s.into())),
        2 => "[ _a-zA-Z0-9\\r\\n\\t&<>\"']{0,12}(_x00[0-9A-F]{2}_)?".prop_map(|s| Value::Text(s.into())),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn grid_roundtrip(rows in prop::collection::vec(prop::collection::vec(value(), 1..6), 1..12)) {
        let feed = MemFeed::values("P", rows.clone());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.xlsx");
        let st = StyleSheet::default();
        let feeds: [&dyn SheetFeed; 1] = [&feed];
        write_workbook(&p, &WriteBook { sheets: &feeds, styles: &st, names: &[], tables: &[], keep: None }, &WriteOptions::default(), &Cancel::new(), &|_| {}).unwrap();
        let b = open_all(std::fs::read(&p).unwrap());
        let t = b.sheet(0);
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                prop_assert_eq!(&cell(&*t, r as u64, c as u32), v, "r{} c{}", r, c);
            }
        }
        // Nothing beyond the written grid.
        let info = t.info();
        prop_assert!(info.rows <= rows.len() as u64);
    }
}
