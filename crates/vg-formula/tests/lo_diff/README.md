# LibreOffice differential for the formula golden corpus

Excel is the spec; LibreOffice is only a cheap oracle that catches mistakes in golden
expectations and in the evaluator. Real Excel-authored fixtures (`testdata/excel/`) stay the
ground truth.

## Running

```bash
cargo run -p vg-formula --example dump_golden golden.tsv
/usr/bin/python3 crates/vg-formula/tests/lo_diff/run_lo_diff.py golden.tsv \
    --known testdata/formula/known-excel-diffs.toml --report lo_report.tsv
```

Requirements: `soffice` (LibreOffice 7.4+; tested with 24.2), the `uno` Python module
(`python3-uno`, use the system interpreter that ships it) and `openpyxl`.

`dump_golden` flattens every `testdata/formula/*.toml` case into one TSV row (id, file, line,
status, cell, formula, expected kind/value, typed inputs). The script then writes, per case, an
`.xlsx` with the sheets `Sheet1`, `Sheet2` and `My Sheet`, the inputs as typed cells and the
formula (Excel syntax) at the case's cell (default `J100`). LibreOffice opens it headless over UNO,
recalculates and the formula cell's result is compared with the expectation (numbers within
1e-9 relative; LibreOffice booleans are numbers, so TRUE/FALSE compare as 1/0).

Output: `lo_report.tsv` lists every disagreement, marked `known` when the case is listed in
`testdata/formula/known-excel-diffs.toml` and `NEW` otherwise. The exit status is 1 when there is
any `NEW` difference.

## Triage

A `NEW` difference means one of:

1. vastgrid (or the golden expectation) is wrong: fix it;
2. LibreOffice differs from Excel: add a `[[diff]]` entry with the reason to
   `known-excel-diffs.toml` (cite the documentation or behaviour that proves Excel's result);
3. unclear: mark the golden case `unverified` and add the diff entry with `reason = "unverified"`.

For the CI job (`conformance.yml`, Phase 2), run the two commands above in a container with
LibreOffice headless; about 2,000 cases take a few minutes.
