# Excel-authored fixtures

Drop real `.xlsx` files saved by Microsoft Excel here (each under 50 KB, no personal data).
`crates/vg-xlsx/tests/fixtures.rs` opens every file in this directory, checks that it loads
without errors, and round-trips it through the writer comparing values, formulas and the date
system. The test is skipped while the directory holds no workbooks.

These files are ground truth for Excel behaviour (see ARCHITECTURE.md section 7); the hand-made
fixtures one level up are built from `../src` by `../build_fixtures.py` and are not.
