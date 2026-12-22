//! Converts the golden corpus (testdata/formula/*.toml) into a tab-separated file that the
//! LibreOffice differential job (tests/lo_diff/run_lo_diff.py) turns into a spreadsheet.
//!
//! Usage: `cargo run -p vg-formula --example dump_golden [out.tsv]` (default: stdout).
//! Columns: id, file, line, status, cell, formula, expected_kind, expected, inputs.
//! `expected_kind` is num | text | bool | error | array (an Excel array constant); inputs are `KEY=kind:value` joined by U+001F.
#[path = "../tests/common/mod.rs"]
mod common;
use common::{load_all, to_value};
use std::io::Write;
use vg_core::Value;

fn enc(v: &Value) -> (&'static str, String) {
    match v {
        Value::Number(n) => ("num", format!("{n:?}")),
        Value::Text(s) => ("text", s.to_string()),
        Value::Bool(b) => ("bool", if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Error(e) => ("error", e.as_str().into()),
        _ => ("text", String::new()),
    }
}

fn clean(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn main() -> std::io::Result<()> {
    let out: Box<dyn Write> = match std::env::args().nth(1) {
        Some(p) => Box::new(std::fs::File::create(p)?),
        None => Box::new(std::io::stdout()),
    };
    let mut out = std::io::BufWriter::new(out);
    writeln!(
        out,
        "id\tfile\tline\tstatus\tcell\tformula\texpected_kind\texpected\tinputs"
    )?;
    for (i, c) in load_all().iter().enumerate() {
        let (k, e) = match &c.array {
            Some(a) => ("array", a.clone()),
            None => enc(&to_value(&c.expected)),
        };
        let inputs: Vec<String> = c
            .inputs
            .iter()
            .map(|(key, v)| {
                let (k, s) = enc(&to_value(v));
                format!("{key}={k}:{}", clean(&s))
            })
            .collect();
        writeln!(
            out,
            "{i}\t{}\t{}\t{}\t{}\t{}\t{k}\t{}\t{}",
            c.file,
            c.line,
            c.status,
            c.cell.as_deref().unwrap_or("J100"),
            clean(&c.formula),
            clean(&e),
            inputs.join("\u{1f}")
        )?;
    }
    out.flush()
}
