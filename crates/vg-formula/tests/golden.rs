//! Golden corpus: every case in testdata/formula/*.toml is evaluated through the parser and
//! evaluator against a MemTable-backed provider. All cases must match, except unverified cases
//! whose note says they depend on work owned by another package ("depends on").
mod common;
use common::*;
use vg_core::{CellRef, SheetId, Value};
use vg_formula::{eval_dynamic, eval_with, EvalEnv};

fn env(c: &Case) -> EvalEnv {
    let (sheet, at) = match &c.cell {
        Some(k) => split_key(k).unwrap_or_else(|| panic!("bad cell {k}")),
        None => (0, CellRef { row: 99, col: 9 }),
    };
    EvalEnv {
        sheet: SheetId(sheet as u32),
        at,
        now: Some(GOLDEN_NOW),
        rand: Some(0.5),
    }
}

fn run(c: &Case, reg: &vg_core::Registry) -> Value {
    let book = Book::new(&c.inputs);
    if c.array.is_some() {
        eval_dynamic(&c.formula, &book, reg, &env(c))
    } else {
        eval_with(&c.formula, &book, reg, &env(c))
    }
}

/// Does the result of case `c` match its expectation?
fn case_ok(c: &Case, got: &Value, reg: &vg_core::Registry) -> bool {
    match &c.array {
        Some(lit) => {
            let empty = Book::new(&[]);
            let want = eval_dynamic(lit, &empty, reg, &env(c));
            values_match(got, &want, c.tol)
        }
        None => matches(got, &c.expected, c.tol),
    }
}

#[test]
fn golden_corpus() {
    let reg = vg_fn::default_registry();
    let cases = load_all();
    assert!(cases.len() >= 1000, "only {} golden cases", cases.len());
    let mut fails = Vec::new();
    let mut deferred = 0;
    for c in &cases {
        let got = run(c, &reg);
        if !case_ok(c, &got, &reg) {
            let line = format!(
                "{}:{} [{}] ={}  got {:?}  want {:?}  {}",
                c.file, c.line, c.status, c.formula, got, c.expected, c.note
            );
            if c.status != "verified" && c.note.contains("depends on") {
                deferred += 1;
            } else {
                fails.push(line);
            }
        }
    }
    let verified = cases.iter().filter(|c| c.status == "verified").count();
    eprintln!(
        "golden: {} cases ({} verified), {} failing, {} deferred",
        cases.len(),
        verified,
        fails.len(),
        deferred
    );
    assert!(
        fails.is_empty(),
        "{} golden failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}
