# Interop validation harness

vastgrid's XLSX output has to open in other spreadsheet engines. This harness generates a corpus of
files through vastgrid's real save path (`Document::save`; the streaming writer for the
sources) and checks them with independent consumers: openpyxl and LibreOffice.

```
python3 scripts/interop/run.py                       # generate + validate everything
python3 scripts/interop/run.py --corpus /tmp/c       # keep the corpus for inspection
python3 scripts/interop/run.py --corpus /tmp/c --no-generate --only tables,names
python3 scripts/interop/run.py --big                 # also the 1,048,576-row sheet (+ sparse A1:XFD1048576 sheet) in LibreOffice
python3 scripts/interop/selftest.py /tmp/c           # the validators must reject deliberately broken packages
```

Requirements: `soffice` (LibreOffice; `apt install libreoffice-calc`), `pip install openpyxl`, a Rust
toolchain. Exit status is 1 when a finding is not listed in `known_issues.txt`.
Use `CARGO_BUILD_JOBS=2` on small machines; `--release` builds the Rust tools in release mode.

## Pieces

| file | role |
|---|---|
| `crates/vg-doc/examples/interop_corpus.rs` | generator: writes `*.xlsx` + `manifest.json` (expected values written by hand from Excel semantics, *not* read back from vastgrid) |
| `run.py` | driver and validators (a), (b), (c) |
| `structure.py` | validator (d): package / XML sanity checks, usable on its own (`python3 structure.py f.xlsx`) |
| `selftest.py` | negative tests for the validators |
| `known_issues.txt` | allow-list of accepted findings |

## Corpus (`interop_corpus`)

`scalars` (numbers incl. extremes, bools, all error kinds), `strings` (unicode, emoji, RTL, leading /
trailing / only whitespace, CRLF, tabs, XML specials, control characters, `_x0041_` look-alikes,
32,767-char string, duplicates), `dates_formats` (typed dates/times/percent, 12 number formats, formulas
returning dates), `formulas` (36 functions, error results), `shared_arrays` (shared formula groups,
legacy single- and multi-cell array formulas, dynamic arrays `SEQUENCE`/`SORT`), `implicit_intersection` (formulas that need array evaluation, stored as single-cell dynamic arrays; plain legacy formulas of a loaded file, evaluated with implicit intersection and written back unchanged), `names` (workbook /
sheet scoped names, constants, formula names), `tables` (Excel table + structured references),
`comments_cf` (comments and conditional formats kept from a loaded file), `comments_sorted` (that
file exported while sorted: each comment on the row it was written for), `sheets_edited` (sheets renamed, moved,
deleted and added, with the formulas, 3D span, scoped names, table and chart that refer to them), `x14_rules` (extended data
bar, icon set and list validation, and plain rules reading another sheet, after rows and columns were
inserted on both sheets: checked from the package itself, as openpyxl does not read worksheet
extensions, and kept by LibreOffice's re-save and vastgrid's re-save of that), `charts` (the
repository's chart fixture after rows were inserted into its data, plus a new chart of every kind
inserted from a selection: openpyxl must read every chart with its type and series formulas, and
LibreOffice's re-save, and vastgrid's re-save of that, must keep all of them with their types and ranges), `charts_edited`
(the combination chart fixture with ranges, titles, legend, anchor and a chart type edited and a series
added), `charts_types_a` to `_c` (its three charts changed to other types), `pivots` (the repository's pivot fixture after rows were added to its source
and one of its pivots was refreshed, a new pivot on a new sheet and a filtered one on an existing
sheet: openpyxl must read every pivot with its location and source range, LibreOffice must recalculate
the expected values, and its re-save, and vastgrid's re-save of that, must keep all of them), `pivot_layouts`, `pivot_years`, `pivot_months` and `pivot_bins` (new pivots with
outline and tabular subtotals, sorting, every new function, "show values as" and number formats, and dates and
numbers grouped: LibreOffice lays each one out again from the parts, so its cells must equal vastgrid's. One
file per kind of grouping and one value field per pivot, because LibreOffice has a single grouping per source range
and workbook, and mixes up three or more value fields over one column), `sheets` (12 sheets whose
names need quoting), `csv_numbers` (a CSV with a header row: its numbers in every notation are numeric
cells with their number format, digits that would be lost stay text, formulas follow their cells), `wide` (all 16,384 columns), `tall` (1,048,576 rows; `--big`), `zip64_resave`
(the repo's ZIP64 fixture, loaded and re-saved).

ZIP64: vastgrid only writes ZIP64 records past 4 GiB / 65,535 entries, which is not cheap to generate;
the case above only proves a ZIP64-bearing *input* round-trips. Real ZIP64 *output* is left to the unit
tests in `vg-xlsx` (`zipout.rs`).

## Validators

* **(a) openpyxl**: loads every file with warnings turned into findings (both `data_only` modes), then
  compares each manifest cell: value, formula text, number format, date-ness; plus tables, defined names,
  comments and conditional formats. openpyxl does not decode `_xHHHH_` escapes correctly, so a string cell that differs is
  also accepted when the text of the shared string *that cell references* (decoded per ECMA-376 18.4.6
  by `raw_texts`) equals the expected one.
* **(b) LibreOffice recalculation**: a copy of the file whose formula cells have their cached `<v>` removed is
  opened with a profile that always recalculates (`OOXMLRecalcMode=0`), then converted to xlsx (exact
  values, compared with the manifest) and to CSV per sheet (`soffice --convert-to csv:...,-1`; formatted
  numbers such as `50%` / dates are parsed back). Cells flagged `lo: false` in the manifest use functions
  LibreOffice lacks and are skipped.
* **(c) reload**: the original file is re-saved by LibreOffice (`--convert-to xlsx`), loaded and saved by vastgrid
  through `Document` (`interop_corpus --resave`, the real save path), and both results are compared with the
  manifest through openpyxl. A failed build of that tool aborts the run.
* **(d) structure** (`structure.py`): every part is well-formed; `[Content_Types].xml` covers every part and
  points at existing ones; relationships resolve; worksheet / workbook / styleSheet / table children appear
  in ECMA-376 order; sheet names are valid and unique, `sheetId` / relationship ids / table ids / table names /
  defined names are unique; rows and cells are sorted and inside the grid; shared string and style
  indices are in range; table ref width matches its columns and its header cells hold the column names;
  `count` attributes match; extended rules have an area and the two halves of an extended data bar name each
  other. It is not a full XSD validation: for that see
  `crates/vg-xlsx/tests/conformance/validate_xsd.sh`.

## CI

`.github/workflows/interop.yml` runs the harness on ubuntu (installs `libreoffice-calc` and `openpyxl`). It is
not part of the required checks (`continue-on-error`, `workflow_dispatch` + pull requests touching the
relevant paths + weekly) and uploads the corpus and the report as an artifact.

## Adding a case

Add a function to `interop_corpus.rs` that builds a source (`write_source`, `raw_xlsx` for hand-written
XML), edits it through `Document` (`set`, `numfmt`), saves with `save_doc` and pushes expectations
(`n`, `s`, `Ex::new(..)` with `.formula()`, `.fmt()`, `.date()`, `.no_lo()`), then register it in `main`.

## LibreOffice version differences

Ubuntu 24.04 ships LibreOffice 24.2, the CI runner (Ubuntu 26.04) 26.2. Known differences:

* A literal `#REF!` error cell (`<c t="e"><v>#REF!</v>`) comes back as `#NAME?` in 26.2 (24.2 keeps `#REF!`).
  The cell is valid OOXML, so `scalars.xlsx` marks it `lo: false`; openpyxl still checks it.
