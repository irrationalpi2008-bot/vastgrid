//! Deterministic mini-fuzz run in the normal test suite: corrupted packages and corrupted sheet
//! XML must yield errors, never panics or hangs. (The real fuzzer is `fuzz/`.)
mod common;

use common::*;
use std::sync::Arc;
use vg_core::{Cancel, NoopNotifier, WorkbookSource};
use vg_xlsx::{open_workbook_bytes, ReadOptions};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn exercise(bytes: Vec<u8>) {
    let opts = ReadOptions {
        max_cells: Some(1 << 16),
        ..Default::default()
    };
    if let Ok(b) = open_workbook_bytes(bytes, &opts, &Cancel::new(), Arc::new(NoopNotifier)) {
        let _ = b.wait_all();
        let _ = b.dropped_on_save();
        for i in 0..b.sheets().len() {
            let t = b.sheet(i);
            let info = t.info();
            t.read(0..info.rows.min(50), 0..info.cols.min(50), &mut |_, _| {})
                .unwrap();
            for r in 0..info.rows.min(10) {
                for c in 0..info.cols.min(10) {
                    let _ = (t.formula(r, c), t.style(r, c));
                }
            }
        }
    }
}

#[test]
fn corrupted_packages_do_not_panic() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/xlsx");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for f in [
        "cell_types.xlsx",
        "date1904.xlsx",
        "dropped.xlsx",
        "zip64.xlsx",
    ] {
        let orig = std::fs::read(dir.join(f)).unwrap();
        for _ in 0..60 {
            let mut b = orig.clone();
            match rng.below(3) {
                0 => {
                    for _ in 0..1 + rng.below(8) {
                        let i = rng.below(b.len());
                        b[i] ^= 1 << rng.below(8);
                    }
                }
                1 => b.truncate(rng.below(b.len())),
                _ => {
                    let i = rng.below(b.len());
                    let j = (i + rng.below(64)).min(b.len());
                    b.drain(i..j);
                }
            }
            exercise(b);
        }
    }
}

#[test]
fn corrupted_sheet_xml_does_not_panic() {
    let xml = sheet_xml(
        r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f t="shared" ref="B1:B3" si="0">A1+1</f><v>2</v></c><c r="C1" t="inlineStr"><is><r><t>x</t></r></is></c></row><row r="2"><c r="B2"><f t="shared" si="0"/><v>3</v></c><c r="D2" t="d"><v>2020-01-01</v></c><c r="E2" t="e"><v>#N/A</v></c></row>"#,
        r#"<mergeCells count="1"><mergeCell ref="A1:B1"/></mergeCells>"#,
    );
    let mut rng = Rng(42);
    let tokens = [
        "<",
        ">",
        "\"",
        "&",
        "&amp;",
        "_x0000_",
        "<c>",
        "</c>",
        "<v>",
        "</row>",
        "r=\"XFD9\"",
        "t=\"s\"",
        "<f t=\"shared\" si=\"9\"/>",
        "\u{0}",
        "é",
    ];
    for _ in 0..400 {
        let mut s = xml.clone().into_bytes();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(s.len());
            let t = tokens[rng.below(tokens.len())].as_bytes();
            if rng.below(2) == 0 {
                s.splice(i..i, t.iter().copied());
            } else {
                let j = (i + rng.below(8)).min(s.len());
                s.drain(i..j);
            }
        }
        let s = String::from_utf8_lossy(&s).into_owned();
        exercise(
            Book::new()
                .sheet("S", s)
                .sst(&["<si><t>a</t></si>"])
                .build(),
        );
    }
}
