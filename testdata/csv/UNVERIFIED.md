# CSV cases not yet verified against Excel (`unverified`)

Behaviour chosen by vg-csv where no Excel-authored fixture exists yet. Each entry is covered by a
test; replace `unverified` with `verified (Excel <version>)` once checked against a real Excel save
or open, and fix the code if Excel differs.

## Writer (`write_csv`)

- `unverified` Leading/trailing space quoting: a field with a leading or trailing space is quoted
  (`" lead"`), per the WP1 brief. Excel's own "CSV" save may write such fields bare. Test:
  `quoting_matrix`, `lossless_text_round_trip`.
- `unverified` Numbers are written as the shortest round-trip text of the f64 (`0.1+0.2` ->
  `0.30000000000000004`, `f64::MAX` -> `1.7976931348623157E+308`), not as Excel's displayed
  (General, 15 significant digit) text. Numbers needing more than 15 significant digits therefore
  reopen as text-classified cells (`is_number` treats >15 significant digits as text). Test:
  `numbers_bools_errors`.
- `unverified` Magnitudes >= 1e15 are written as `d.dddE+NN` (`1E+15`, `9.007199254740992E+15`)
  and magnitudes below 1e-5 as `dE-NN` (`1E-07`), so a saved number never becomes a >15-digit
  digit string. Excel General shows `1E+15` for 1e15. Test: `numbers_bools_errors`.
- `unverified` Excel's "CSV (Comma delimited)" save writes the ANSI code page and "CSV UTF-8"
  writes UTF-8 with a BOM; vg-csv only writes UTF-8 (BOM optional). Windows-1252 and UTF-16
  inputs therefore save as UTF-8. Test: `encodings_save_as_utf8_and_round_trip`,
  `cp1252_saves_exact_utf8`.
- `unverified` Cells starting with `= + - @` are written verbatim (no quotes, no apostrophe), which
  matches Excel as far as known. Test: `quoting_matrix`.
- `unverified` (vg-csv specific, not an Excel rule) A first field of the file that starts with
  U+FEFF is quoted so it is not taken for a BOM on reopen; numbers, booleans and errors are quoted
  when their text contains an unusual delimiter (`-`, `.`, a digit, a letter). Tests:
  `leading_bom_char_in_first_cell_survives`,
  `typed_values_quoted_when_they_contain_the_delimiter`.
- `unverified` Ragged rows are written as wide as the feed yields them; Excel pads every row to
  the used range. Test: `ragged_empty_and_trailing_columns`.

## Reader

- `unverified` A first row made of decimal-comma numbers (`1,5;2,75`) is data, not a header.
  Test: `semicolon_decimal_comma_stays_verbatim`, `sniff::tests::headers`.
- `unverified` `col_hint` is not locale aware: in a `;` file with decimal commas, `-4,125` matches
  the thousands-group rule and is hinted as the number -4125 (a European reader means -4.125).
  Cells stay text either way; only the type hint is affected.

## Found while fuzzing (`crates/vg-csv/fuzz`)

- `unverified` A cell that starts with U+FEFF as the first field of a file saved without a BOM is
  quoted (see Writer above); the fuzz `roundtrip` target found the original data loss. Tests:
  `leading_zero_width_no_break_space_survives_round_trip` (tests/fuzz_regressions.rs),
  `leading_bom_char_in_first_cell_survives`.
